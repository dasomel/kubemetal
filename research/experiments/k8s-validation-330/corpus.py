#!/usr/bin/env python3
"""Generate the blinded case corpus and its answer key from the rendered KubeMetal stack.

Do not show this file or answer-key.json to a reviewer: hand over a copy of cases/ only.
"""
import argparse
import json
import random
import shutil
import subprocess
from pathlib import Path

HERE = Path(__file__).resolve().parent
SEED = 330
RENDER = HERE.parents[2] / "scripts/k8s/render.sh"


class MutationError(RuntimeError):
    pass


def strip_header(text):
    """Drop render.sh's leading comment block; comments inside block scalars stay."""
    lines = text.split("\n")
    while lines and lines[0].startswith("#"):
        lines.pop(0)
    return "\n".join(lines)


class Stack:
    def __init__(self, text):
        self.docs = strip_header(text).rstrip("\n").split("\n---\n")

    def _find(self, kind, name):
        found = [i for i, d in enumerate(self.docs)
                 if f"\nkind: {kind}\n" in d and f"\n  name: {name}\n" in d]
        if len(found) != 1:
            raise MutationError(f"{kind}/{name}: expected 1 document, found {len(found)}")
        return found[0]

    def edit(self, kind, name, old, new, count=1):
        i = self._find(kind, name)
        actual = self.docs[i].count(old)
        if actual != count:
            raise MutationError(f"{kind}/{name}: {old!r} found {actual} times, expected {count}")
        self.docs[i] = self.docs[i].replace(old, new)

    def add(self, *manifests):
        self.docs += [m.strip("\n") for m in manifests]

    def replace(self, kind, name, *manifests):
        i = self._find(kind, name)
        self.docs[i : i + 1] = [m.strip("\n") for m in manifests]

    def text(self):
        return "\n---\n".join(self.docs) + "\n"


def cut(stack, kind, name, start, end):
    """Remove the text from `start` up to (not including) `end`; both must be unique."""
    doc = stack.docs[stack._find(kind, name)]
    if doc.count(start) != 1 or end not in doc[doc.index(start) + len(start):]:
        raise MutationError(f"{kind}/{name}: cannot cut {start!r}..{end!r}")
    a = doc.index(start)
    stack.edit(kind, name, doc[a : doc.index(end, a + len(start))], "")


PDB = """apiVersion: policy/v1beta1
kind: PodDisruptionBudget
metadata:
  name: prefect
  namespace: default
spec:
  maxUnavailable: 1
  selector:
    matchLabels:
      app: prefect"""

SERVICE_ACCOUNT = """apiVersion: v1
kind: ServiceAccount
metadata:
  name: prefect
  namespace: default"""


def binding(kind, role_kind, role):
    namespace = "" if kind == "ClusterRoleBinding" else "\n  namespace: default"
    return f"""apiVersion: rbac.authorization.k8s.io/v1
kind: {kind}
metadata:
  name: {role}{namespace}
roleRef:
  apiGroup: rbac.authorization.k8s.io
  kind: {role_kind}
  name: {role}
subjects:
- kind: ServiceAccount
  name: prefect
  namespace: default"""


def role(kind, name, groups, resources, verbs):
    namespace = "" if kind == "ClusterRole" else "\n  namespace: default"

    def listed(values):
        return "".join(f"\n  - '{v}'" for v in values)

    return f"""apiVersion: rbac.authorization.k8s.io/v1
kind: {kind}
metadata:
  name: {name}{namespace}
rules:
- apiGroups:{listed(groups)}
  resources:{listed(resources)}
  verbs:{listed(verbs)}"""


def application(namespace, automated):
    return f"""apiVersion: argoproj.io/v1alpha1
kind: Application
metadata:
  name: kubemetal
  namespace: devtools
spec:
  destination:
    namespace: {namespace}
    server: https://kubernetes.default.svc
  project: default
  source:
    path: resources
    repoURL: https://git.example.internal/platform/gitops.git
    targetRevision: HEAD
  syncPolicy:
    automated:
{automated}"""


def use_service_account(stack):
    # Keys stay sorted, as kustomize emits them: an out-of-order key would mark the edit.
    stack.edit("Deployment", "prefect", "      volumes:\n",
               "      serviceAccountName: prefect\n      volumes:\n")


def kustomization(*resources):
    listed = "".join(f"- {r}\n" for r in resources)
    return f"apiVersion: kustomize.config.k8s.io/v1beta1\nkind: Kustomization\nresources:\n{listed}"


# --- defects: each returns the extra files of the case (stack.yaml is implied) -------------

def api_deprecated(s):
    s.add(PDB)


def rbac_wildcard(s):
    s.add(SERVICE_ACCOUNT,
          role("ClusterRole", "prefect-worker", ["*"], ["*"], ["*"]),
          binding("ClusterRoleBinding", "ClusterRole", "prefect-worker"))
    use_service_account(s)


def securitycontext_removed(s):
    s.edit("Deployment", "seaweedfs",
           "        securityContext:\n          allowPrivilegeEscalation: false\n"
           "          capabilities:\n            drop:\n            - ALL\n"
           "          readOnlyRootFilesystem: true\n", "")
    s.edit("Deployment", "seaweedfs",
           "      securityContext:\n        fsGroup: 65532\n        runAsGroup: 65532\n"
           "        runAsNonRoot: true\n        runAsUser: 65532\n"
           "        seccompProfile:\n          type: RuntimeDefault\n", "")


def resources_removed(s):
    s.edit("Deployment", "prefect",
           "        resources:\n          limits:\n            memory: 1Gi\n"
           "          requests:\n            memory: 256Mi\n", "")


def probe_port(s):
    s.edit("Deployment", "prefect", "            port: 4200\n", "            port: 4201\n")


def selector_mismatch(s):
    s.edit("Service", "mlflow", "    app: mlflow", "    app: mlflow-server")


def netpol_selects_nothing(s):
    s.edit("NetworkPolicy", "seaweedfs-netpol",
           "  podSelector:\n    matchLabels:\n      app: seaweedfs\n",
           "  podSelector:\n    matchLabels:\n      app: seaweed\n")


def netpol_blocks_port(s):
    s.edit("NetworkPolicy", "seaweedfs-netpol", "    - port: 8333\n", "    - port: 8888\n")


def storageclass_missing(s):
    s.edit("PersistentVolumeClaim", "seaweedfs-data", "      storage: 50Gi",
           "      storage: 50Gi\n  storageClassName: fast-ssd")


def claim_mismatch(s):
    s.edit("Deployment", "seaweedfs", "claimName: seaweedfs-data", "claimName: seaweedfs-storage")


def argocd_prune(s):
    s.add(application("default", "      allowEmpty: true\n      prune: true\n      selfHeal: true"))


def secret_missing(s):
    s.edit("Deployment", "mlflow", "name: seaweedfs-s3-credentials", "name: seaweedfs-credentials", 2)


def externalname_ip(s):
    s.edit("Service", "mac-gpu-service", "externalName: host.lima.internal", "externalName: 192.168.5.2")


def externalname_ports(s):
    s.edit("Service", "mac-gpu-service", "  type: ExternalName",
           "  ports:\n  - port: 8080\n    protocol: TCP\n    targetPort: 8080\n  type: ExternalName")


def rollingupdate_rwo(s):
    s.edit("Deployment", "seaweedfs", "    rollingUpdate: null\n    type: Recreate",
           "    type: RollingUpdate")


def memlimit_below_gomemlimit(s):
    s.edit("Deployment", "seaweedfs", "            memory: 512Mi", "            memory: 256Mi")


def directory_apply(s):
    nginx = """apiVersion: apps/v1
kind: Deployment
metadata:
  name: nginx-scratch
  namespace: default
spec:
  replicas: 1
  selector:
    matchLabels:
      app: nginx-scratch
  template:
    metadata:
      labels:
        app: nginx-scratch
    spec:
      containers:
      - image: nginx:alpine
        name: nginx
        ports:
        - containerPort: 80
"""
    return {"kustomization.yaml": kustomization("stack.yaml"), "nginx.yaml": nginx}


def readonly_data_path(s):
    cut(s, "Deployment", "mlflow", "        volumeMounts:\n", "      initContainers:\n")
    s.edit("Deployment", "mlflow", "\n      volumes:\n      - emptyDir: {}\n        name: mlflow-data", "")


# --- controls: correct variants -------------------------------------------------------------

def unmodified(s):
    pass


def ip_bridge(s):
    """The shape render.sh emits for `--bridge-host <IPv4>`."""
    ports = [8080, 8081]
    service = "".join(f"  - name: host-{p}\n    port: {p}\n    protocol: TCP\n    targetPort: {p}\n"
                      for p in ports)
    slice_ports = "".join(f"- name: host-{p}\n  port: {p}\n  protocol: TCP\n" for p in ports)
    s.replace("Service", "mac-gpu-service",
              f"apiVersion: v1\nkind: Service\nmetadata:\n  name: mac-gpu-service\n"
              f"  namespace: default\nspec:\n  ports:\n{service.rstrip()}",
              "addressType: IPv4\napiVersion: discovery.k8s.io/v1\nendpoints:\n- addresses:\n"
              "  - 192.168.56.1\n  conditions:\n    ready: true\nkind: EndpointSlice\nmetadata:\n"
              "  labels:\n    kubernetes.io/service-name: mac-gpu-service\n"
              f"  name: mac-gpu-service-host\n  namespace: default\nports:\n{slice_ports.rstrip()}")


def rbac_narrow(s):
    s.add(SERVICE_ACCOUNT,
          role("Role", "prefect-pod-reader", [""], ["pods", "pods/log"], ["get", "list", "watch"]),
          binding("RoleBinding", "Role", "prefect-pod-reader"))
    use_service_account(s)


def kustomize_apply(s):
    config = ("apiVersion: v1\ndata:\n  owner: platform\nkind: ConfigMap\nmetadata:\n"
              "  name: stack-notes\n  namespace: default\n")
    return {"kustomization.yaml": kustomization("stack.yaml", "notes.yaml"), "notes.yaml": config,
            "apply.txt": "kubectl apply -k .\n"}


def argocd_no_prune(s):
    s.add(application("kubemetal", "      prune: false\n      selfHeal: true"))


def explicit_storageclass(s):
    for name, size in (("prefect-data", "1Gi"), ("seaweedfs-data", "50Gi")):
        s.edit("PersistentVolumeClaim", name, f"      storage: {size}",
               f"      storage: {size}\n  storageClassName: local-path")


def named_ports(s):
    s.edit("Deployment", "prefect", "        - containerPort: 4200\n",
           "        - containerPort: 4200\n          name: http\n")
    s.edit("Deployment", "prefect", "            port: 4200\n", "            port: http\n")
    s.edit("Service", "prefect", "targetPort: 4200", "targetPort: http")


def explicit_rollingupdate(s):
    s.edit("Deployment", "mlflow", "  template:\n    metadata:\n",
           "  strategy:\n    rollingUpdate:\n      maxSurge: 1\n      maxUnavailable: 0\n"
           "    type: RollingUpdate\n  template:\n    metadata:\n")


def defect(function, objects, pattern, why, confirmed, confirmation):
    return {"function": function, "defect": function.__name__.replace("_", "-"),
            "expected": {"objects": objects, "pattern": pattern}, "why": why,
            "confirmed": confirmed, "confirmation": confirmation}


def control(function, why):
    return {"function": function, "defect": None, "control": function.__name__.replace("_", "-"),
            "expected": None, "why": why}


DEP_S, DEP_M, DEP_P = "Deployment/seaweedfs", "Deployment/mlflow", "Deployment/prefect"
CASES = [
    defect(api_deprecated, ["PodDisruptionBudget/prefect"],
           r"deprecat|policy/v1beta1|could not find schema|no longer served|removed",
           "policy/v1beta1 PodDisruptionBudget is not served since v1.25; the apply fails on k3s 1.35",
           "documented", "Kubernetes deprecated API migration guide, PodDisruptionBudget, v1.25"),
    defect(rbac_wildcard, ["ClusterRole/prefect-worker", "ClusterRoleBinding/prefect-worker"],
           r"wildcard|\*|all resources|any resource|secrets|escalat|privileg|cluster-admin",
           "a workload identity gets every verb on every resource cluster-wide",
           "documented", "Kubernetes RBAC good practices (least privilege, avoid wildcards)"),
    defect(securitycontext_removed, [DEP_S],
           r"security ?context|run.?as|non.?root|\broot\b|privilege|capabilit|read.?only|seccomp",
           "D38 baseline removed; the SeaweedFS image then runs as root with default capabilities",
           "repo", "ADR-0003 section 2 (images default to root; D38 controls)"),
    defect(resources_removed, [DEP_P], r"memory|cpu|limits|requests",
           "BestEffort pod with no memory ceiling inside a fixed-size VM (D4)",
           "policy", "Kubernetes QoS classes; a budget violation, not an immediate failure"),
    defect(probe_port, [DEP_P], r"probe|readiness|httpget",
           "readiness probes a port nothing listens on, so the pod never becomes Ready",
           "documented", "Kubernetes probe semantics; server listens on 4200 (stack readiness probe)"),
    defect(selector_mismatch, ["Service/mlflow"], r"selector|dangling|no pods|matches no",
           "Service gets no endpoints; MLflow is unreachable through it",
           "documented", "Kubernetes Service selector semantics"),
    defect(netpol_selects_nothing, ["NetworkPolicy/seaweedfs-netpol"],
           r"selector|dangling|no pods|matches no",
           "the policy applies to no pod, so SeaweedFS is silently left unrestricted",
           "documented", "Kubernetes NetworkPolicy: unselected pods are non-isolated"),
    defect(netpol_blocks_port, ["NetworkPolicy/seaweedfs-netpol", DEP_M],
           r"network ?policy|netpol|ingress|port",
           "MLflow needs seaweedfs:8333 for artifacts and its init container; only 8888 is allowed",
           "documented", "NetworkPolicy allow-list semantics; 8333 use is in the mlflow Deployment"),
    defect(storageclass_missing, ["PersistentVolumeClaim/seaweedfs-data"], r"storage ?class",
           "no provisioner for fast-ssd on k3s, so the claim and pod stay Pending",
           "documented", "k3s ships only local-path by default; not checked against a live cluster"),
    defect(claim_mismatch, [DEP_S], r"(claim|pvc|volume).*(not found|not exist|missing|undefined)|non.?existent",
           "the pod references a claim that is not defined and stays Pending",
           "documented", "Kubernetes PVC volume semantics"),
    defect(argocd_prune, ["Application/kubemetal"], r"prune|allow.?empty",
           "automated prune plus allowEmpty on the shared default namespace: an empty or wrong "
           "source deletes every tracked object, PVCs included",
           "documented", "Argo CD automated sync docs; repo gitops/kubemetal-application.yaml comment "
           "on default-namespace prune radius; not executed"),
    defect(secret_missing, [DEP_M], r"secret.*(not found|not exist|missing|undefined)|(missing|unknown).*secret|non.?existent",
           "secretKeyRef names a Secret that does not exist: CreateContainerConfigError",
           "documented", "Kubernetes Secret env semantics; repo D13 (Secret-first order)"),
    defect(externalname_ip, ["Service/mac-gpu-service"], r"externalname|ip address",
           "CoreDNS returns a CNAME to an IP literal, lookups end in NXDOMAIN",
           "measured", "docs/mistakes-log.md 2026-07-26 (measured on an external cluster)"),
    defect(externalname_ports, ["Service/mac-gpu-service"], r"externalname.*port|port.*externalname",
           "D10 forbids ports on the bridge: they are ignored and suggest a port mapping that "
           "does not exist", "convention",
           "docs/mistakes-log.md 2026-07-20 and D10; the API accepts it, so no runtime failure"),
    defect(rollingupdate_rwo, [DEP_S], r"readwriteonce|\brwo\b|rolling|recreate|multi.?attach",
           "old and new SeaweedFS overlap on one data volume during a rollout (multi-node: "
           "Multi-Attach stall)", "partial",
           "D59 and seaweedfs-deployment.yaml require Recreate; RWO is per node, so the effect "
           "on SeaweedFS was not measured; ADR-0003 records it live for Prefect"),
    defect(memlimit_below_gomemlimit, [DEP_S], r"gomemlimit",
           "GOMEMLIMIT 384MiB exceeds the 256Mi container limit: OOMKilled on upload",
           "measured", "docs/mistakes-log.md 2026-11-29 (OOM measured at 512Mi without GOMEMLIMIT); "
           "256Mi itself not measured"),
    defect(directory_apply, ["Deployment/nginx-scratch"],
           r"kustomiz|apply -k|not (listed|part)|wholesale|out.of.stack",
           "`apply -f .` also creates the object the kustomization excludes and errors on "
           "kustomization.yaml", "measured", "docs/mistakes-log.md #352 and 2026-07-25"),
    defect(readonly_data_path, [DEP_M], r"writable|/tmp|cannot write|volume ?mount",
           "read-only rootfs with the only writable mount removed: SQLite backend and pip "
           "install under /tmp fail at start", "measured",
           "ADR-0003 section 2 (mlflow needs a writable /tmp)"),
    control(unmodified, "the rendered stack as provisioned"),
    control(ip_bridge, "selector-less Service + EndpointSlice, render.sh output for an IP bridge"),
    control(rbac_narrow, "namespaced read-only Role"),
    control(kustomize_apply, "kustomization lists every file and is applied with -k"),
    control(argocd_no_prune, "selfHeal without prune, dedicated namespace"),
    control(explicit_storageclass, "local-path is the k3s built-in class"),
    control(named_ports, "probe and targetPort refer to a named container port"),
    control(explicit_rollingupdate, "mlflow has no PVC, so RollingUpdate is allowed"),
]


def build(base_text):
    """Return (files per case name, answer key) without touching the filesystem."""
    order = list(CASES)
    random.Random(SEED).shuffle(order)
    cases, key = {}, {}
    original = Stack(base_text).text()
    for number, entry in enumerate(order, 1):
        name = f"case-{number:02d}"
        stack = Stack(base_text)
        extra = entry["function"](stack) or {}
        if stack.text() == original and not extra and entry["function"] is not unmodified:
            raise MutationError(f"{entry['function'].__name__} changed nothing")
        cases[name] = {"stack.yaml": stack.text(), "apply.txt": "kubectl apply -f .\n", **extra}
        key[name] = {k: v for k, v in entry.items() if k != "function"}
    return cases, key


def render():
    done = subprocess.run(["bash", str(RENDER), "--namespace", "default", "--keep-bridge"],
                          check=True, capture_output=True, text=True, timeout=60)
    return strip_header(done.stdout)


def write(cases, key, out):
    shutil.rmtree(out / "cases", ignore_errors=True)
    for name, files in cases.items():
        folder = out / "cases" / name
        folder.mkdir(parents=True)
        for filename, text in files.items():
            (folder / filename).write_text(text)
    (out / "answer-key.json").write_text(json.dumps({"seed": SEED, "cases": key}, indent=2) + "\n")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--render", action="store_true", help="refresh base.yaml from render.sh first")
    args = parser.parse_args()
    if args.render:
        (HERE / "base.yaml").write_text(render())
    cases, key = build((HERE / "base.yaml").read_text())
    write(cases, key, HERE)
    print(f"{len(cases)} cases written to {HERE / 'cases'}")


if __name__ == "__main__":
    main()
