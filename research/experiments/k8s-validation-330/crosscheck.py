"""References between objects that single-object schema and policy checks cannot follow.

Each rule comes from the Kubernetes documentation on that object. Assumes a self-contained
manifest set: a referenced object that is not in the set is reported as missing.
"""
import ipaddress
import json
import re

# What the target cluster provides by itself (k3s ships the local-path StorageClass).
STORAGE_CLASSES = {"local-path"}


def kind_of(objects, kind, namespace):
    return {o["metadata"]["name"]: o for o in objects
            if o.get("kind") == kind and o["metadata"].get("namespace", "default") == namespace}


def selects(selector, labels):
    """matchLabels semantics; an empty selector selects everything."""
    return all(labels.get(k) == v for k, v in (selector or {}).items())


def check(objects):
    findings = []

    def report(rule, obj, message):
        findings.append({"rule": rule, "kind": obj["kind"], "name": obj["metadata"]["name"],
                         "message": message})

    workloads = [o for o in objects if o.get("kind") in ("Deployment", "StatefulSet", "DaemonSet")]
    for obj in objects:
        ns = obj["metadata"].get("namespace", "default")
        spec = obj.get("spec") or {}
        pods = [(w, w["spec"]["template"]) for w in workloads
                if w["metadata"].get("namespace", "default") == ns]
        if obj in workloads:
            check_workload(obj, spec, ns, objects, report)
        elif obj["kind"] == "PersistentVolumeClaim":
            wanted = spec.get("storageClassName")
            if wanted and wanted not in STORAGE_CLASSES | {
                    o["metadata"]["name"] for o in objects if o.get("kind") == "StorageClass"}:
                report("storageclass-missing", obj, f"StorageClass {wanted} does not exist")
        elif obj["kind"] == "Service":
            check_service(obj, spec, pods, report)
        elif obj["kind"] == "NetworkPolicy":
            selector = (spec.get("podSelector") or {}).get("matchLabels")
            if selector and not any(selects(selector, p["metadata"]["labels"]) for _, p in pods):
                report("netpol-selects-nothing", obj, f"podSelector {selector} matches no pods")
        elif obj["kind"] in ("RoleBinding", "ClusterRoleBinding"):
            ref = obj["roleRef"]
            roles = [o for o in objects if o.get("kind") == ref["kind"]
                     and o["metadata"]["name"] == ref["name"]]
            if not roles and ref["name"] not in ("admin", "edit", "view", "cluster-admin"):
                report("roleref-missing", obj, f"{ref['kind']} {ref['name']} not found")
    check_connections(objects, workloads, report)
    return findings


def check_workload(obj, spec, ns, objects, report):
    pod = spec["template"]["spec"]
    secrets, claims = kind_of(objects, "Secret", ns), kind_of(objects, "PersistentVolumeClaim", ns)
    account = pod.get("serviceAccountName")
    if account and account != "default" and account not in kind_of(objects, "ServiceAccount", ns):
        report("serviceaccount-missing", obj, f"ServiceAccount {account} not found")
    containers = pod.get("containers", []) + pod.get("initContainers", [])
    for env in (e for c in containers for e in c.get("env") or []):
        ref = (env.get("valueFrom") or {}).get("secretKeyRef")
        if ref and not ref.get("optional"):
            secret = secrets.get(ref["name"])
            if not secret:
                report("secret-missing", obj, f"Secret {ref['name']} not found")
            elif ref["key"] not in {**secret.get("data", {}), **secret.get("stringData", {})}:
                report("secret-key-missing", obj, f"Secret {ref['name']} is missing key {ref['key']}")
    ports = [p for c in pod.get("containers", []) for p in c.get("ports") or []]
    known = {p.get("containerPort") for p in ports} | {p.get("name") for p in ports}
    for container in pod.get("containers", []):
        for probe in ("readinessProbe", "livenessProbe", "startupProbe"):
            action = (container.get(probe) or {})
            port = (action.get("httpGet") or action.get("tcpSocket") or {}).get("port")
            if port is not None and ports and port not in known:
                report("probe-port", obj, f"{probe} port {port} is not a declared container port")
    for volume in pod.get("volumes") or []:
        name = (volume.get("persistentVolumeClaim") or {}).get("claimName")
        if not name:
            continue
        if name not in claims:
            report("claim-missing", obj, f"PersistentVolumeClaim {name} not found")
        elif (obj["kind"] == "Deployment"
              and "ReadWriteOnce" in claims[name]["spec"]["accessModes"]
              and (spec.get("strategy") or {}).get("type", "RollingUpdate") == "RollingUpdate"):
            report("rollingupdate-rwo", obj, f"RollingUpdate with ReadWriteOnce claim {name}")


def check_service(obj, spec, pods, report):
    if spec.get("type") == "ExternalName":
        try:
            ipaddress.ip_address(spec["externalName"])
            report("externalname-ip", obj, "externalName is an IP address, not a DNS name")
        except ValueError:
            pass
        if spec.get("ports"):
            report("externalname-ports", obj, "ports have no effect on an ExternalName Service")
        return
    if not spec.get("selector"):
        return
    matched = [p for _, p in pods if selects(spec["selector"], p["metadata"]["labels"])]
    if not matched:
        report("service-selects-nothing", obj, f"selector {spec['selector']} matches no pods")
        return
    declared = [x for p in matched for c in p["spec"]["containers"] for x in c.get("ports") or []]
    known = {x.get("containerPort") for x in declared} | {x.get("name") for x in declared}
    for port in spec.get("ports", []):
        target = port.get("targetPort", port["port"])
        if declared and target not in known:
            report("service-targetport", obj, f"targetPort {target} is not a declared container port")


def check_connections(objects, workloads, report):
    """A pod configured with http://<service>:<port> needs ingress to be allowed there."""
    for client in workloads:
        ns = client["metadata"].get("namespace", "default")
        source = client["spec"]["template"]
        services = kind_of(objects, "Service", ns)
        text = json.dumps(source["spec"])
        for host, port in sorted(set(re.findall(r"https?://([a-z0-9-]+):(\d+)", text))):
            selector = (services.get(host, {}).get("spec") or {}).get("selector")
            if not selector:
                continue
            for server in workloads:
                labels = server["spec"]["template"]["metadata"]["labels"]
                if server is client or not selects(selector, labels):
                    continue
                for direction, pod, peer, key in (("Ingress", labels, source, "from"),
                                                  ("Egress", source["metadata"]["labels"],
                                                   server["spec"]["template"], "to")):
                    policies = [p for p in kind_of(objects, "NetworkPolicy", ns).values()
                                if direction in p["spec"].get("policyTypes", ["Ingress"])
                                and selects(p["spec"]["podSelector"].get("matchLabels"), pod)]
                    rules = [r for p in policies for r in p["spec"].get(direction.lower()) or []]
                    if policies and not any(
                            allows(r, key, peer["metadata"]["labels"], int(port)) for r in rules):
                        report("netpol-blocks-dependency", policies[0],
                               f"{direction} blocks {client['metadata']['name']} -> {host} port {port}")


def allows(rule, key, peer_labels, port):
    peers = rule.get(key)
    peer_ok = not peers or any(
        "ipBlock" not in p and "namespaceSelector" not in p
        and selects((p.get("podSelector") or {}).get("matchLabels"), peer_labels) for p in peers)
    return peer_ok and (not rule.get("ports") or any(p.get("port") == port for p in rule["ports"]))
