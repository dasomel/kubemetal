"""NetworkPolicy rules and the traffic the manifests themselves imply (D67)."""
import ipaddress
import re

from manifest_model import Unsupported, data_of, matches, only
from manifest_rules import slices_of

DEFAULT_PORTS = {"http": 80, "ws": 80, "https": 443, "wss": 443, "redis": 6379,
                 "postgres": 5432, "postgresql": 5432, "mysql": 3306, "amqp": 5672}
URL = re.compile(r"\b([a-z][a-z0-9+.-]*)://((?:\$\([^)\s]*\)|[^\s'\"`/?#,;|<>()\\])+)", re.I)
VARIABLE = re.compile(r"\$(?:\(([A-Za-z_][A-Za-z0-9_.-]*)\)|\{([A-Za-z_][A-Za-z0-9_]*)\})")
# Convention of every cluster DNS add-on, k3s included.
DNS_LABELS = {"k8s-app": "kube-dns"}


def policies(result):
  return result.of("NetworkPolicy")


def types_of(policy):
  declared = policy.spec.get("policyTypes")
  # SetDefaults_NetworkPolicy (pkg/apis/networking/v1/defaults.go) goes by length: an empty
  # policyTypes is defaulted, and an empty `egress: []` adds no Egress.
  if not declared:
    return ["Ingress"] + (["Egress"] if policy.spec.get("egress") else [])
  only(declared, ("Ingress", "Egress"), "policyTypes")
  return declared


def check_policy(result, obj):
  types_of(obj)
  selector = obj.spec.get("podSelector") or {}
  selected = [p for p in result.pods
              if p.namespace == obj.namespace and matches(selector, p.labels)]
  for direction, peer_key in (("ingress", "from"), ("egress", "to")):
    for rule in obj.spec.get(direction) or []:
      for peer in rule.get(peer_key) or []:
        matches(peer.get("podSelector"), {})
        matches(peer.get("namespaceSelector"), {})
      for port in rule.get("ports") or []:
        if isinstance(port.get("port"), str) and not re.search("[a-z]", port["port"]):
          result.report("port-type", obj, f"port {port['port']!r} is a quoted number")
  if selector and not selected:
    result.report("netpol-selector", obj, f"podSelector selects no pod in {obj.namespace}")
  if not selected:
    return
  for rule in obj.spec.get("ingress") or []:
    for port in rule.get("ports") or []:
      number, protocol = port.get("port"), port.get("protocol", "TCP")
      if number is None:
        continue
      if isinstance(number, int) and "endPort" in port:
        found = any(not p.ports or any(number <= c["containerPort"] <= port["endPort"]
                                       for c in p.ports) for p in selected)
      else:
        found = any(p.port_number(number, protocol) is not None for p in selected)
      if not found:
        result.report("netpol-port", obj, f"ingress port {number} is not a port of any selected pod")


def port_allowed(rule, number, protocol, pod):
  """Whether the rule's ports include what arrives at `pod` (None: not a pod)."""
  if not rule.get("ports"):
    return True
  for port in rule["ports"]:
    if port.get("protocol", "TCP") != protocol:
      continue
    wanted = port.get("port")
    if wanted is None:
      return True
    if isinstance(wanted, str):
      if pod is not None and pod.port_number(wanted, protocol) == number:
        return True
    elif wanted <= number <= port.get("endPort", wanted):
      return True
  return False


def network(cidr):
  return ipaddress.ip_network(cidr, strict=False)


def block_contains(block, address):
  inside = address in network(block["cidr"])
  return inside and not any(address in network(c) for c in block.get("except") or [])


def any_address(block):
  return network(block["cidr"]).prefixlen == 0 and not block.get("except")


def namespace_matches(result, selector, namespace):
  """True, False or None when it depends on namespace labels the set does not declare."""
  labels = {"kubernetes.io/metadata.name": namespace}
  declared = result.get("Namespace", None, namespace)
  if declared:
    labels.update(declared.labels)
  else:
    keys = set((selector or {}).get("matchLabels") or {})
    keys |= {e["key"] for e in (selector or {}).get("matchExpressions") or []}
    if keys - set(labels):
      return None
  return matches(selector, labels)


def peer_is_pod(result, peer, pod, home):
  if "ipBlock" in peer:
    # Pod addresses are not in the manifests.
    return True if any_address(peer["ipBlock"]) else None
  if "namespaceSelector" in peer:
    found = namespace_matches(result, peer["namespaceSelector"], pod.namespace)
  else:
    found = pod.namespace == home
  if found is False or "podSelector" not in peer:
    return found
  return found if matches(peer["podSelector"], pod.labels) else False


def decide(result, pod, direction, number, protocol, target, peer_matches):
  """Policies selecting `pod` in `direction`: True allowed, False blocked, None unknown."""
  applying = [p for p in policies(result) if p.namespace == pod.namespace
              and direction in types_of(p) and matches(p.spec.get("podSelector"), pod.labels)]
  if not applying:
    return True, None
  answer = False
  peer_key = "from" if direction == "Ingress" else "to"
  for policy in applying:
    for rule in policy.spec.get(direction.lower()) or []:
      if not port_allowed(rule, number, protocol, target):
        continue
      peers = rule.get(peer_key)
      found = [True] if not peers else [peer_matches(peer, policy) for peer in peers]
      if True in found:
        return True, None
      if None in found:
        answer = None
  return answer, applying[0]


def require(result, pod, direction, number, protocol, target, peer_matches, rule, what):
  allowed, policy = decide(result, pod, direction, number, protocol, target, peer_matches)
  if allowed is None:
    result.skip(pod.owner, f"cannot tell whether {policy} {direction.lower()} allows {what}")
  elif not allowed:
    result.report(rule, policy, f"{direction.lower()} blocks {what}")


def texts(result, pod):
  """Every env value and argument a container of the pod starts with."""
  for container in pod.all_containers:
    declared = {}
    for env_from in container.get("envFrom") or []:
      for field, kind in (("configMapRef", "ConfigMap"), ("secretRef", "Secret")):
        ref = env_from.get(field)
        source = ref and result.get(kind, pod.namespace, ref["name"])
        if source:
          for key, value in data_of(source).items():
            declared[env_from.get("prefix", "") + key] = value or ""
    for item in container.get("env") or []:
      if "value" in item:
        declared[item["name"]] = str(item["value"])
      for field, kind in (("configMapKeyRef", "ConfigMap"), ("secretKeyRef", "Secret")):
        ref = (item.get("valueFrom") or {}).get(field)
        source = ref and result.get(kind, pod.namespace, ref["name"])
        if source:
          declared[item["name"]] = data_of(source).get(ref["key"]) or ""

    env = {}

    def expand(text):
      return VARIABLE.sub(lambda m: env.get(m[1] or m[2], m[0]), str(text))

    for name, value in declared.items():
      env[name] = expand(value)
    argv = (container.get("command") or []) + (container.get("args") or [])
    for value in list(env.values()) + argv:
      # A commented-out line of a startup script connects nowhere.
      yield re.sub(r"(?m)^\s*#.*$", "", expand(value))


def cluster_name(result, host, namespace):
  """(service, namespace) when the host is an in-cluster name, else None."""
  labels = host.split(".")
  if labels[-2:] == ["cluster", "local"]:
    labels = labels[:-2]
    if labels[-1:] != ["svc"]:
      return None
  if len(labels) == 1:
    return labels[0], namespace
  if labels[-1] == "svc" and len(labels) in (3, 4):
    return labels[-3], labels[-2]
  if len(labels) == 2:
    known = {o.namespace for o in result.objects} | {namespace}
    if result.get("Service", labels[1], labels[0]) or labels[1] in known:
      return labels[0], labels[1]
  return None


def address_of(result, pod, scheme, authority):
  """(host, port) of a URL authority, or None when it names nothing to connect to."""
  authority = authority.rsplit("@", 1)[-1].rstrip(".:")
  if authority.startswith("["):
    host, _, port = authority[1:].partition("]")
    port = port[1:]
  else:
    host, _, port = authority.partition(":")
  port = port or DEFAULT_PORTS.get(scheme.lower())
  if not host or port is None:
    return None  # s3://bucket and the like name no host to connect to
  if any(mark in f"{host}:{port}" for mark in "${%"):
    result.skip(pod.owner, f"the address in {scheme}://{authority} is filled in at run time")
    return None
  if not str(port).isdigit():
    result.skip(pod.owner, f"the port in {scheme}://{authority} is not a number")
    return None
  return host.lower().rstrip("."), int(port)


def references(result, pod):
  """(host, port) pairs the pod is configured to connect to."""
  names = []
  for service in result.of("Service"):
    base = f"{service.name}.{service.namespace}"
    names += [base, f"{base}.svc", f"{base}.svc.cluster.local"]
    if service.namespace == pod.namespace:
      names.append(service.name)
  bare = names and re.compile(r"(?<![\w.@/:$-])(" + "|".join(
    re.escape(n) for n in sorted(names, key=len, reverse=True)) + r"):(\d{1,5})(?![\w.-])")
  found = []
  for text in texts(result, pod):
    for scheme, authority in URL.findall(text):
      address = address_of(result, pod, scheme, authority)
      if address:
        found.append(address)
    if bare:
      found += [(m[1], int(m[2])) for m in bare.finditer(URL.sub(" ", text))]
  return sorted(set(found))


def literal_address(host):
  try:
    return ipaddress.ip_address(host)
  except ValueError:
    return None


def require_dns(result, pod):
  def to_dns(peer, policy):
    if "ipBlock" in peer:
      return True if any_address(peer["ipBlock"]) else None
    if "namespaceSelector" in peer:
      found = namespace_matches(result, peer["namespaceSelector"], "kube-system")
    else:
      found = policy.namespace == "kube-system"
    if found is False or "podSelector" not in peer:
      return found
    return found if matches(peer["podSelector"], DNS_LABELS) else False

  require(result, pod, "Egress", 53, "UDP", None, to_dns, "netpol-dns",
          f"DNS lookups of {pod.owner}")


def require_external(result, pod, port, what, maybe_pods=False):
  """A name outside the set: its address is unknown, so a narrower ipBlock is undecided.
  Pod and namespace selectors never admit it, unless the name may lead back to pods."""
  def to_outside(peer, policy):
    if "ipBlock" not in peer:
      return None if maybe_pods else False
    return True if any_address(peer["ipBlock"]) else None

  require(result, pod, "Egress", port, "TCP", None, to_outside, "netpol-egress", what)


def require_address(result, pod, address, port, what):
  require(result, pod, "Egress", port, "TCP", None,
          lambda peer, policy: "ipBlock" in peer and block_contains(peer["ipBlock"], address),
          "netpol-egress", what)


def require_service(result, pod, service, host, port):
  client = pod.owner
  spec = service.spec
  what = f"{client} -> {host} port {port}"
  if spec.get("type") == "ExternalName":
    alias = str(spec.get("externalName")).rstrip(".")
    require_external(result, pod, port, what, maybe_pods=alias.endswith(".cluster.local"))
    return
  headless = spec.get("clusterIP") == "None"
  entry = next((p for p in spec.get("ports") or [] if p["port"] == port), None)
  if entry is None and not headless:
    result.report("url-port", client, f"{host} port {port} is not a port of {service}")
    return
  target = entry.get("targetPort", entry["port"]) if entry and not headless else port
  if not spec.get("selector"):
    for part in slices_of(result, service):
      for backend in part.data.get("ports") or []:
        if entry and (backend.get("name") or "") != (entry.get("name") or ""):
          continue
        for address in (a for e in part.data["endpoints"] for a in e["addresses"]):
          require_address(result, pod, ipaddress.ip_address(address), backend["port"], what)
    return
  for server in result.pods:
    if server.namespace != service.namespace or server.owner is client:
      continue
    if any(server.labels.get(k) != v for k, v in spec["selector"].items()):
      continue
    number = server.port_number(target)
    if number is None:
      continue  # reported by the Service or url rules
    require(result, server, "Ingress", number, "TCP", server,
            lambda peer, policy: peer_is_pod(result, peer, pod, policy.namespace),
            "netpol-ingress", what)
    require(result, pod, "Egress", number, "TCP", server,
            lambda peer, policy: peer_is_pod(result, peer, server, policy.namespace),
            "netpol-egress", what)


def check_traffic(result, pod):
  for host, port in references(result, pod):
    what = f"{pod.owner} -> {host} port {port}"
    address = literal_address(host)
    # Only loopback and the unspecified address are the pod itself.
    if host == "localhost" or (address and (address.is_loopback or address.is_unspecified)):
      continue
    if address:
      service = next((s for s in result.of("Service") if s.spec.get("clusterIP") == host), None)
      if service:
        require_service(result, pod, service, host, port)
      else:
        require_address(result, pod, address, port, what)
      continue
    require_dns(result, pod)
    name = cluster_name(result, host, pod.namespace)
    if name == ("kubernetes", "default"):
      continue  # the API server Service exists in every cluster
    if name is None:
      require_external(result, pod, port, what)
      continue
    service = result.get("Service", name[1], name[0])
    if service is None:
      result.report("url-service", pod.owner,
                    f"{host} names no Service in namespace {name[1]}")
    else:
      require_service(result, pod, service, host, port)
