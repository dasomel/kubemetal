#!/usr/bin/env python3
"""Fail when the objects of the shipped Kubernetes stack do not fit together (D67).

  check_manifests.py                  the sources kustomization.yaml lists, and render.sh
  check_manifests.py FILE [FILE ...]  the files, as one set

Findings print as `RULE Kind/name: message`. Exit 1: findings. Exit 2: input the checker
cannot interpret, which is never a pass. Standard library only, no cluster, no network.
"""
import os
import shlex
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

import manifest_netpol
import manifest_rules
from manifest_fields import check_fields
from manifest_model import WORKLOADS, Set, objects_of
from manifest_yaml import YamlError, load_all

K8S = Path(__file__).resolve().parents[1] / "k8s"
# Makefile RENDER_FLAGS for managed colima, and an external target with an IP bridge (D26).
RENDERS = {
  "render colima": ["--namespace", "default", "--keep-bridge"],
  "render external": ["--namespace", "kubemetal", "--bridge-host", "192.0.2.10",
                      "--storage-class", "example-sc",
                      "--image-registry", "registry.example.invalid"],
}

def concatenate_shim(names):
  """Stands in for `kubectl kustomize` so render.sh's own bridge rewrite still runs."""
  files = " ".join(shlex.quote(name) for name in names)
  return f"""#!/bin/bash
[ "$1" = kustomize ] || exit 64
for f in {files}; do
  cat "$2/../base/$f" || exit 66
  printf '\\n---\\n'
done
"""


def check(sources):
  """(findings, errors, notes) for [(name, yaml text)] taken as one set."""
  result = Set()
  for name, text in sources:
    try:
      for document in load_all(text):
        for obj in objects_of(document):
          result.add(obj)
    except Exception as problem:
      result.cannot(name, problem)
  if not result.objects and not result.errors:
    result.errors.append("no objects to check")
  for obj in result.objects:
    result.guard(obj, lambda _, o: check_fields(o.data, o.kind), obj)
  for obj in result.objects:
    if obj.kind in WORKLOADS:
      result.guard(obj, manifest_rules.check_workload, obj)
  rules = {"Service": manifest_rules.check_service,
           "EndpointSlice": manifest_rules.check_slice,
           "ServiceAccount": manifest_rules.check_service_account,
           "NetworkPolicy": manifest_netpol.check_policy}
  for obj in result.objects:
    if obj.kind in rules:
      result.guard(obj, rules[obj.kind], obj)
  # Traffic is judged only over objects that could be read.
  if not result.errors:
    for pod in result.pods:
      result.guard(pod.owner, manifest_netpol.check_traffic, pod)
  return result.findings, result.errors, result.notes


def source_files(directory=K8S):
  documents = load_all((directory / "kustomization.yaml").read_text())
  extra = set(documents[0]) - {"apiVersion", "kind", "resources"}
  if len(documents) != 1 or extra:
    raise YamlError(f"kustomization.yaml transforms its resources ({sorted(extra)}); "
                    "the sources alone no longer describe the stack")
  return [directory / name for name in documents[0]["resources"]]


def render(arguments, path=None):
  with tempfile.TemporaryDirectory(prefix="kubemetal-manifests-") as temp:
    env = dict(os.environ, KUBECONFIG=str(Path(temp) / "kubeconfig"))
    if path is None:
      shim = Path(temp) / "kubectl"
      shim.write_text(concatenate_shim([f.name for f in source_files()]))
      shim.chmod(0o755)
      env["PATH"] = f"{temp}{os.pathsep}{env['PATH']}"
    done = subprocess.run(["bash", str(K8S / "render.sh"), *arguments], env=env,
                          capture_output=True, text=True, timeout=60)
  if done.returncode:
    raise YamlError(f"render.sh failed: {done.stderr.strip()}")
  return done.stdout


def shipped_sets():
  """Yield (label, sources) for everything the repository ships."""
  yield "sources", [(str(p), p.read_text()) for p in source_files()]
  kubectl = shutil.which("kubectl")
  if kubectl:
    for label, arguments in RENDERS.items():
      yield label, [(label, render(arguments, kubectl))]
    return
  print("NOT CHECKED: no kubectl, so kustomize's namespace, StorageClass, image and patch "
        "transforms did not run; only render.sh's IP bridge rewrite is checked",
        file=sys.stderr)
  label = "IP bridge without kustomize"
  yield label, [(label, render(["--namespace", "default", "--bridge-host", "192.0.2.10"]))]


def main(paths):
  findings, errors = [], []
  try:
    sets = ([(None, [(p, Path(p).read_text()) for p in paths])] if paths else shipped_sets())
    for label, sources in sets:
      found, failed, notes = check(sources)
      prefix = f"{label}: " if label else ""
      for line in found:
        print(line)
        if label:
          print(f"  ^ in {label}", file=sys.stderr)
      for note in notes:
        print(note, file=sys.stderr)
      findings += found
      errors += [prefix + e for e in failed]
  except Exception as problem:  # a crash would exit 1 and read as a finding
    errors.append(str(problem))
  for error in errors:
    print(f"cannot interpret: {error}", file=sys.stderr)
  if errors:
    return 2
  if findings:
    return 1
  print("manifest cross-check OK (StorageClass existence is not checkable from the set)",
        file=sys.stderr)
  return 0


if __name__ == "__main__":
  sys.exit(main(sys.argv[1:]))
