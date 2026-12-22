"""Workload, Service and reference rules (D67)."""
import ipaddress
import math
import re

from manifest_model import Pod, Unsupported, data_of, matches, only

PROBES = ("livenessProbe", "readinessProbe", "startupProbe")
PROBE_TIMING = ("initialDelaySeconds", "periodSeconds", "timeoutSeconds", "successThreshold",
                "failureThreshold", "terminationGracePeriodSeconds")
VOLUMES = ("emptyDir", "hostPath", "downwardAPI", "nfs", "csi", "ephemeral",
           "persistentVolumeClaim", "secret", "configMap", "projected")
# What every namespace of every cluster has without the set declaring it.
PROVIDED = {("ServiceAccount", "default"): (), ("ConfigMap", "kube-root-ca.crt"): ("ca.crt",)}
DNS_NAME = re.compile(r"(?=.{1,253}\.?$)([a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?\.)*"
                      r"[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?\.?")


def is_number(value):
  return type(value) is int and 1 <= value <= 65535


def valid_target(value):
  """IntOrString port: a number, or a name with a letter. "8080" in quotes is neither."""
  return is_number(value) or (isinstance(value, str) and re.search("[a-z]", value) is not None
                              and re.fullmatch("[a-z0-9-]{1,15}", value) is not None)


def check_labels(result, obj, labels):
  for key, value in (labels or {}).items():
    if not isinstance(value, str):
      result.report("field-type", obj, f"label {key} must be a string, got {value!r}")


def reference(result, obj, kind, name, key=None, optional=False):
  if optional:
    return
  target = result.get(kind, obj.namespace, name)
  provided = PROVIDED.get((kind, name))
  if target is None and provided is None:
    result.report("missing-reference", obj,
                  f"{kind} {name} is not declared in namespace {obj.namespace}")
    return
  keys = provided if target is None else data_of(target) if key is not None else ()
  if key is not None and key not in keys:
    result.report("missing-key", obj, f"{kind} {name} has no key {key}")


def check_volume(result, obj, volume):
  sources = [k for k in volume if k != "name"]
  only(sources, VOLUMES, f"volume {volume.get('name')}")
  for field, kind, name_field in (("secret", "Secret", "secretName"),
                                  ("configMap", "ConfigMap", "name")):
    if field in volume:
      source = volume[field]
      optional = source.get("optional", False)
      reference(result, obj, kind, source[name_field], optional=optional)
      for item in source.get("items") or []:
        if result.get(kind, obj.namespace, source[name_field]):
          reference(result, obj, kind, source[name_field], item["key"], optional)
  if "persistentVolumeClaim" in volume:
    reference(result, obj, "PersistentVolumeClaim", volume["persistentVolumeClaim"]["claimName"])
  secret_ref = (volume.get("csi") or {}).get("nodePublishSecretRef")
  if secret_ref:
    reference(result, obj, "Secret", secret_ref["name"])
  for source in (volume.get("projected") or {}).get("sources") or []:
    only(source, ("secret", "configMap", "downwardAPI", "serviceAccountToken",
                  "clusterTrustBundle"), "projected source")
    for field, kind in (("secret", "Secret"), ("configMap", "ConfigMap")):
      if field in source:
        part = source[field]
        optional = part.get("optional", False)
        reference(result, obj, kind, part["name"], optional=optional)
        for item in part.get("items") or []:
          if result.get(kind, obj.namespace, part["name"]):
            reference(result, obj, kind, part["name"], item["key"], optional)


def check_references(result, pod):
  obj = pod.owner
  account = pod.spec.get("serviceAccountName") or pod.spec.get("serviceAccount")
  if account:
    reference(result, obj, "ServiceAccount", account)
  for secret in pod.spec.get("imagePullSecrets") or []:
    reference(result, obj, "Secret", secret["name"])
  volumes = pod.spec.get("volumes") or []
  for volume in volumes:
    check_volume(result, obj, volume)
  mounted = {v["name"] for v in volumes}
  if obj.kind == "StatefulSet":
    mounted |= {t["metadata"]["name"] for t in obj.spec.get("volumeClaimTemplates") or []}
  for container in pod.all_containers:
    for mount in (container.get("volumeMounts") or []) + (container.get("volumeDevices") or []):
      if mount["name"] not in mounted:
        result.report("missing-reference", obj, f"volume {mount['name']} is not declared")
    for env in container.get("env") or []:
      source = env.get("valueFrom") or {}
      only(source, ("fieldRef", "resourceFieldRef", "secretKeyRef", "configMapKeyRef"),
           f"env {env.get('name')} valueFrom")
      for field, kind in (("secretKeyRef", "Secret"), ("configMapKeyRef", "ConfigMap")):
        if field in source:
          ref = source[field]
          reference(result, obj, kind, ref["name"], ref["key"], ref.get("optional", False))
    for env_from in container.get("envFrom") or []:
      only(env_from, ("prefix", "secretRef", "configMapRef"), "envFrom")
      for field, kind in (("secretRef", "Secret"), ("configMapRef", "ConfigMap")):
        if field in env_from:
          ref = env_from[field]
          reference(result, obj, kind, ref["name"], optional=ref.get("optional", False))


def check_probes(result, pod):
  for container in pod.all_containers:
    for kind in PROBES:
      probe = container.get(kind)
      if probe is None:
        continue
      where = f"container {container['name']} {kind}"
      if container not in pod.serving:
        result.report("probe-port", pod.owner,
                      f"{where} is not allowed on an init container that is not a sidecar")
        continue
      only(probe, PROBE_TIMING + ("httpGet", "tcpSocket", "grpc", "exec"), where)
      handlers = [h for h in ("httpGet", "tcpSocket", "grpc", "exec") if h in probe]
      if len(handlers) != 1:
        raise Unsupported(f"{where} needs exactly one handler, has {handlers}")
      if handlers == ["exec"]:
        continue
      action = probe[handlers[0]]
      port = action["port"]
      if not valid_target(port) or (handlers == ["grpc"] and not is_number(port)):
        result.report("port-type", pod.owner, f"{where} port {port!r} is not a port")
        continue
      ports = [p for p in container.get("ports") or [] if p.get("protocol", "TCP") == "TCP"]
      if isinstance(port, str):
        exposed = any(p.get("name") == port for p in ports)
      else:
        # action.host probes another address, not this container.
        exposed = (bool(action.get("host")) or not container.get("ports")
                   or any(p["containerPort"] == port for p in ports))
      if not exposed:
        result.report("probe-port", pod.owner, f"{where} port {port} is not exposed by it")


def check_selector(result, obj, pod):
  check_labels(result, obj, pod.labels)
  if obj.kind in ("Pod", "CronJob"):
    return
  selector = obj.spec.get("selector")
  if obj.kind == "ReplicationController":
    selector = {"matchLabels": selector} if selector else None
  if not selector:
    if obj.kind not in ("Job", "ReplicationController"):
      result.report("workload-selector", obj, "selector is missing or empty")
    return
  if not matches(selector, pod.labels):
    result.report("workload-selector", obj, "selector does not match the template labels")


def check_rollout(result, pod):
  obj = pod.owner
  if obj.kind not in ("Deployment", "StatefulSet", "DaemonSet", "ReplicaSet"):
    return
  replicas = obj.spec.get("replicas")
  replicas = 1 if replicas is None else replicas
  if type(replicas) is not int or replicas < 0:
    result.report("field-type", obj, f"replicas must be a number, got {replicas!r}")
    return
  exclusive = []
  for volume in pod.spec.get("volumes") or []:
    name = (volume.get("persistentVolumeClaim") or {}).get("claimName")
    claim = name and result.get("PersistentVolumeClaim", obj.namespace, name)
    if claim:
      modes = set(claim.spec["accessModes"])
      if modes <= {"ReadWriteOnce", "ReadWriteOncePod"}:
        exclusive.append(name)
  if not exclusive or (replicas == 0 and obj.kind != "DaemonSet"):
    return
  claims = ", ".join(exclusive)
  if obj.kind == "DaemonSet" or replicas > 1:
    result.report("rwo-volume", obj,
                  f"pods on different nodes cannot share ReadWriteOnce claim {claims}")
    return
  if obj.kind != "Deployment":
    return
  strategy = obj.spec.get("strategy") or {}
  kind = strategy.get("type") or "RollingUpdate"
  if kind == "Recreate":
    return
  if kind != "RollingUpdate":
    raise Unsupported(f"strategy type {kind}")
  rolling = strategy.get("rollingUpdate") or {}
  only(rolling, ("maxSurge", "maxUnavailable"), "rollingUpdate")
  surge = rolling.get("maxSurge")
  surge = "25%" if surge is None else surge
  if isinstance(surge, str) and re.fullmatch(r"\d+%", surge):
    surge = math.ceil(replicas * int(surge[:-1]) / 100)
  if type(surge) is not int:
    result.report("field-type", obj, f"maxSurge {surge!r} is neither a number nor a percentage")
  elif surge > 0:
    result.report("rwo-volume", obj,
                  f"RollingUpdate surges a second pod onto ReadWriteOnce claim {claims}; "
                  "use Recreate or maxSurge 0")


def check_workload(result, obj):
  pod = Pod(obj)
  for container in pod.all_containers:
    for port in container.get("ports") or []:
      if not is_number(port["containerPort"]):
        result.report("port-type", obj, f"containerPort {port['containerPort']!r} is not a number")
  result.pods.append(pod)
  check_selector(result, obj, pod)
  check_references(result, pod)
  check_probes(result, pod)
  check_rollout(result, pod)


def check_service_account(result, obj):
  for field in ("secrets", "imagePullSecrets"):
    for ref in obj.data.get(field) or []:
      reference(result, obj, "Secret", ref["name"])


def check_binding(result, obj):
  role = obj.data["roleRef"]
  if role["kind"] == "Role":
    reference(result, obj, "Role", role["name"])
  elif role["kind"] != "ClusterRole":
    raise Unsupported(f"roleRef kind {role['kind']}")
  # ClusterRoles may be the cluster's own (view, edit ...): their existence is not knowable.
  for subject in obj.data.get("subjects") or []:
    if subject["kind"] == "ServiceAccount":
      namespace = subject.get("namespace") or obj.namespace
      name = subject["name"]
      if name != "default" and not result.get("ServiceAccount", namespace, name):
        result.report("missing-reference", obj,
                      f"ServiceAccount {name} is not declared in namespace {namespace}")


def slices_of(result, service):
  return [s for s in result.of("EndpointSlice")
          if s.namespace == service.namespace
          and s.labels.get("kubernetes.io/service-name") == service.name]


def check_external_name(result, obj):
  name = obj.spec.get("externalName")
  text = str(name)
  try:
    ipaddress.ip_address(text.rstrip("."))
    result.report("externalname", obj, f"externalName {text} is an IP address, not a DNS name")
  except ValueError:
    if not (isinstance(name, str) and DNS_NAME.fullmatch(name)) or re.fullmatch(r"[\d.]+", text):
      result.report("externalname", obj, f"externalName {name!r} is not a DNS name")
  if obj.spec.get("ports"):
    result.report("externalname", obj, "an ExternalName Service declares no ports (D10)")


def check_service(result, obj):
  spec = obj.spec
  if spec.get("type") == "ExternalName":
    check_external_name(result, obj)
    return
  ports = spec.get("ports") or []
  for port in ports:
    if not is_number(port["port"]):
      result.report("port-type", obj, f"port {port['port']!r} is not a number")
      return
    if not valid_target(port.get("targetPort", port["port"])):
      result.report("port-type", obj, f"targetPort {port['targetPort']!r} is not a port")
      return
  selector = spec.get("selector")
  check_labels(result, obj, selector)
  if not selector:
    check_backends(result, obj, ports)
    return
  pods = [p for p in result.pods if p.namespace == obj.namespace
          and all(p.labels.get(k) == v for k, v in selector.items())]
  if not pods:
    result.report("service-selector", obj,
                  f"selector {selector} matches no pod in namespace {obj.namespace}")
  # A Job that shares the labels is not the server.
  for pod in [p for p in pods if p.owner.kind not in ("Job", "CronJob")] or pods:
    for port in ports:
      target = port.get("targetPort", port["port"])
      if pod.port_number(target, port.get("protocol", "TCP")) is None:
        result.report("service-target-port", obj,
                      f"targetPort {target} {port.get('protocol', 'TCP')} is not a port of {pod.owner}")


def check_backends(result, obj, ports):
  """A Service without a selector routes only to what EndpointSlices or Endpoints list."""
  slices = slices_of(result, obj)
  if not slices:
    if not result.get("Endpoints", obj.namespace, obj.name):
      result.report("endpointslice", obj, "no selector and no EndpointSlice for it")
    return
  # kube-proxy pairs Service and slice ports by name, not by number.
  offered = {(p.get("name") or "", p.get("protocol", "TCP"))
             for s in slices for p in s.data.get("ports") or []}
  for port in ports:
    if (port.get("name") or "", port.get("protocol", "TCP")) not in offered:
      result.report("endpointslice", obj,
                    f"no EndpointSlice port matches Service port {port.get('name') or port['port']}")


def check_slice(result, obj):
  service = obj.labels.get("kubernetes.io/service-name")
  if not service or not result.get("Service", obj.namespace, service):
    result.report("endpointslice", obj, f"belongs to no Service in the set ({service})")
  kind = obj.data.get("addressType")
  if kind not in ("IPv4", "IPv6", "FQDN"):
    raise Unsupported(f"addressType {kind}")
  addresses = [a for e in obj.data.get("endpoints") or [] for a in e["addresses"]]
  if not addresses:
    result.report("endpointslice", obj, "lists no address")
  for address in addresses:
    if kind == "FQDN":
      continue
    try:
      parsed = ipaddress.ip_address(str(address))
    except ValueError:
      parsed = None
    if parsed is None or f"IPv{parsed.version}" != kind or parsed.is_loopback or parsed.is_link_local:
      result.report("endpointslice", obj, f"{address} is not a usable {kind} address")
  for port in obj.data.get("ports") or []:
    if not is_number(port.get("port")):
      result.report("port-type", obj, f"port {port.get('port')!r} is not a number")
