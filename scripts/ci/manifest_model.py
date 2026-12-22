"""Objects of one rendered set and the Kubernetes semantics the rules share (D67)."""
import base64

WORKLOADS = ("Deployment", "StatefulSet", "DaemonSet", "ReplicaSet", "ReplicationController",
             "Job", "CronJob", "Pod")
# A kind outside this table may carry references nothing here follows, so it is an error.
API_VERSIONS = {
  "v1": ("Pod", "Service", "Secret", "ConfigMap", "PersistentVolumeClaim", "ServiceAccount",
         "Namespace", "ReplicationController"),
  "apps/v1": ("Deployment", "StatefulSet", "DaemonSet", "ReplicaSet"),
  "batch/v1": ("Job", "CronJob"),
  "networking.k8s.io/v1": ("NetworkPolicy",),
  "discovery.k8s.io/v1": ("EndpointSlice",),
  "storage.k8s.io/v1": ("StorageClass",),
}
CLUSTER_SCOPED = ("Namespace", "StorageClass")


class Unsupported(ValueError):
  """The checker cannot tell; never treated as a pass."""


def only(mapping, allowed, where):
  unknown = sorted(set(mapping) - set(allowed))
  if unknown:
    raise Unsupported(f"unknown field(s) in {where}: {', '.join(unknown)}")


class Obj:
  def __init__(self, data):
    if not isinstance(data, dict) or not isinstance(data.get("kind"), str):
      raise Unsupported("document without a kind")
    self.data = data
    self.kind = data["kind"]
    metadata = data.get("metadata") or {}
    self.name = metadata.get("name")
    if self.kind not in API_VERSIONS.get(data.get("apiVersion"), ()):
      raise Unsupported(f"unknown kind {data.get('apiVersion')} {self.kind}/{self.name}")
    if not isinstance(self.name, str):
      raise Unsupported(f"{self.kind} without metadata.name")
    # A missing namespace is where `kubectl apply` puts it without -n: default.
    self.namespace = None if self.kind in CLUSTER_SCOPED else metadata.get("namespace") or "default"
    self.labels = metadata.get("labels") or {}
    self.spec = data.get("spec") or {}

  def __str__(self):
    return f"{self.kind}/{self.name}"


def objects_of(document):
  """Flatten `kind: List` and typed lists."""
  kind = document.get("kind") if isinstance(document, dict) else None
  if isinstance(kind, str) and kind.endswith("List") and "items" in document:
    for item in document["items"] or []:
      yield from objects_of(item)
  else:
    yield Obj(document)


class Pod:
  """The pod a workload creates."""

  def __init__(self, owner):
    self.owner = owner
    self.namespace = owner.namespace
    if owner.kind == "Pod":
      template = owner.data
    elif owner.kind == "CronJob":
      template = owner.spec["jobTemplate"]["spec"]["template"]
    else:
      template = owner.spec["template"]
    self.labels = (template.get("metadata") or {}).get("labels") or {}
    self.spec = template["spec"]
    self.containers = self.spec["containers"]
    self.init = self.spec.get("initContainers") or []
    self.all_containers = self.containers + self.init + (self.spec.get("ephemeralContainers") or [])
    # Sidecars (restartable init containers) keep serving, like regular containers.
    self.serving = self.containers + [c for c in self.init if c.get("restartPolicy") == "Always"]
    self.ports = [p for c in self.serving for p in c.get("ports") or []]

  def port_number(self, port, protocol="TCP"):
    """Number a numeric or named target reaches on this pod, or None."""
    if isinstance(port, int):
      declared = {(p["containerPort"], p.get("protocol", "TCP")) for p in self.ports}
      return port if not declared or (port, protocol) in declared else None
    return next((p["containerPort"] for p in self.ports
                 if p.get("name") == port and p.get("protocol", "TCP") == protocol), None)


def matches(selector, labels):
  """LabelSelector semantics; an empty selector matches everything."""
  selector = selector or {}
  only(selector, ("matchLabels", "matchExpressions"), "selector")
  if any(labels.get(k) != v for k, v in (selector.get("matchLabels") or {}).items()):
    return False
  result = True
  for expression in selector.get("matchExpressions") or []:
    only(expression, ("key", "operator", "values"), "matchExpressions")
    key, operator = expression["key"], expression["operator"]
    values = expression.get("values") or []
    if operator in ("In", "NotIn") and values:
      held = key in labels and labels[key] in values
      result &= held if operator == "In" else not held
    elif operator in ("Exists", "DoesNotExist") and not values:
      result &= (key in labels) == (operator == "Exists")
    else:
      raise Unsupported(f"selector operator {operator} with values {values}")
  return result


def data_of(obj):
  """Key to text value of a Secret or ConfigMap; binary values that are not text stay None."""
  result = {}
  for field, encoded in (("data", obj.kind == "Secret"), ("binaryData", True),
                         ("stringData", False), ):
    for key, value in (obj.data.get(field) or {}).items():
      if encoded:
        try:
          value = base64.b64decode(str(value), validate=True).decode()
        except ValueError:
          value = None
      result[key] = value
  return result


class Set:
  def __init__(self):
    self.objects = []
    self.pods = []
    self.findings = []
    self.errors = []
    self.notes = []
    self.index = {}

  def report(self, rule, obj, message):
    line = f"{rule} {obj}: {message}"
    if line not in self.findings:
      self.findings.append(line)

  def skip(self, where, reason):
    """The answer depends on something outside the set: said out loud, not a failure."""
    line = f"NOT CHECKED: {where}: {reason}"
    if line not in self.notes:
      self.notes.append(line)

  def cannot(self, where, problem):
    if isinstance(problem, Unsupported):
      detail = str(problem)
    else:
      detail = f"unexpected shape ({type(problem).__name__}: {problem})"
    self.errors.append(f"{where}: {detail}")

  def guard(self, where, function, *args):
    try:
      function(self, *args)
    except Exception as problem:  # a crash would exit 1 and read as a finding
      self.cannot(where, problem)

  def add(self, obj):
    key = (obj.kind, obj.namespace, obj.name)
    if key in self.index:
      self.report("duplicate", obj, "declared twice; the later one replaces the earlier")
    self.index[key] = obj
    self.objects.append(obj)

  def get(self, kind, namespace, name):
    return self.index.get((kind, namespace, name))

  def of(self, kind):
    return [o for o in self.objects if o.kind == kind]
