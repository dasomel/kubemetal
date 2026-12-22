#!/usr/bin/env python3
"""Run the deterministic arms over cases/ and score them. Never contacts a cluster."""
import argparse
import hashlib
import json
import platform
import re
import subprocess
import tempfile
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

import crosscheck
import miniyaml
from corpus import Stack
from score import score_arm

HERE = Path(__file__).resolve().parent
REPO = HERE.parents[2]
KUBERNETES_VERSION = "1.35.0"  # k3s v1.35.0+k3s1, measured in ADR-0003
SCHEMA_CACHE = Path(tempfile.gettempdir()) / "k8s-validation-330-schemas"
KUBE_LINTER_SHA256 = "662277a6a267ba2cb1371b56539a371872ef142b196fa0d87195e4213773cdf8"  # v0.8.3 arm64
TIMEOUT = 90

# Repo tests that assert manifest content: (test name, Rust file, object whose source they read)
EXISTING = [
    ("seaweedfs_gomemlimit_stays_below_its_memory_limit", "modelhub.rs",
     ("Deployment", "seaweedfs"), "seaweedfs-deployment.yaml"),
    ("bridge_externalname_service_declares_no_ports", "provision.rs",
     ("Service", "mac-gpu-service"), "mac-gpu-bridge.yaml"),
    ("s3_placeholder_credentials_match_across_all_four_sources", "access.rs",
     ("Secret", "seaweedfs-s3-credentials"), "seaweedfs-s3-credentials.yaml"),
]
EXISTING_EXCLUDED = {
    "provision.rs kustomization_keeps_d13_secret_first_order / _excludes_non_stack_manifests":
        "read the repo's source kustomization.yaml, not the manifests being applied",
    "scripts/airgap/test_bundle_manifests.py": "builds its bundle from the repo tree",
    "colima.rs images_from_manifests_reads_real_manifests": "asserts image tags only; reads the repo tree",
    "make lint, scripts/k8s/test_*.sh": "no assertion over the stack manifests",
    "kubectl --dry-run=server": "needs a cluster; out of scope here",
}


def run(command, ok=(0,)):
    done = subprocess.run(command, capture_output=True, text=True, timeout=TIMEOUT)
    if done.returncode not in ok:
        raise RuntimeError(f"{command[0]} exited {done.returncode}: {done.stderr[-2000:]}")
    return done


def yaml_files(folder):
    return sorted(str(p) for p in Path(folder).glob("*.yaml"))


def finding(rule, kind, name, message, title=""):
    return {"rule": rule, "kind": kind, "name": name, "message": message, "title": title}


def kubeconform(folder, _):
    done = run(["kubeconform", "-strict", "-kubernetes-version", KUBERNETES_VERSION, "-output", "json",
                "-cache", str(SCHEMA_CACHE), *yaml_files(folder)], ok=(0, 1))
    return [finding(r["status"], r["kind"], r["name"], r["msg"])
            for r in json.loads(done.stdout)["resources"] or []]


def trivy(folder, _):
    """One document per file: trivy's line numbers drift in multi-document files, so a finding
    could otherwise be attributed to a neighbouring object."""
    with tempfile.TemporaryDirectory() as tmp:
        owners = {}
        for path in yaml_files(folder):
            lines = Path(path).read_text().split("\n")
            for number, (first, last, document) in enumerate(miniyaml.load_all("\n".join(lines))):
                name = f"{Path(path).stem}-{number:02d}.yaml"
                (Path(tmp) / name).write_text("\n".join(lines[first - 1 : last]) + "\n")
                owners[name] = document
        done = run(["trivy", "config", "--format", "json", "--quiet", "--skip-check-update",
                    "--skip-version-check", "--disable-telemetry", tmp])
    findings = []
    for result in json.loads(done.stdout).get("Results", []):
        owner = owners.get(result["Target"], {})
        for item in result.get("Misconfigurations", []):
            findings.append(finding(item["ID"], owner.get("kind", ""),
                                    owner.get("metadata", {}).get("name", ""),
                                    item["Message"], item["Title"]))
    return sorted(findings, key=lambda f: (f["kind"], f["name"], f["rule"], f["message"]))


def kube_linter(binary, *flags):
    def arm(folder, _):
        done = run([binary, "lint", "--format", "json", *flags, *yaml_files(folder)], ok=(0, 1))
        findings = []
        for report in json.loads(done.stdout)["Reports"] or []:
            obj = report["Object"]["K8sObject"]
            findings.append(finding(report["Check"], obj["GroupVersionKind"]["Kind"], obj["Name"],
                                    report["Diagnostic"]["Message"]))
        return findings
    return arm


def cross_resource(folder, _):
    documents = []
    for path in yaml_files(folder):
        documents += [d for _, _, d in miniyaml.load_all(Path(path).read_text())]
    return crosscheck.check([d for d in documents if "name" in d.get("metadata", {})])


def rust_test(source, name):
    """The repo's test function, verbatim."""
    text = (REPO / "src-tauri/src/commands" / source).read_text()
    found = re.search(rf"^    #\[test\]\n    fn {name}\(\) \{{\n.*?^    \}}\n", text, re.M | re.S)
    if not found:
        raise RuntimeError(f"{source}: test {name} not found; update EXISTING")
    return found.group(0)


def run_rust_test(test, source, manifest_name, document, work):
    """Compile one extracted test against the case's object instead of the source manifest."""
    k8s = work / "scripts/k8s"
    k8s.mkdir(parents=True, exist_ok=True)
    (k8s / manifest_name).write_text(document + "\n")
    code = rust_test(source, test).replace(
        f'include_str!("../../../scripts/k8s/{manifest_name}")', f'include_str!("{k8s / manifest_name}")')
    code = code.replace('include_str!("../../../', f'include_str!("{REPO}/')
    helper = f"fn repo_root() -> std::path::PathBuf {{ {json.dumps(str(work))}.into() }}\n"
    (work / "t.rs").write_text("#![allow(dead_code)]\n" + helper + code)
    run(["rustc", "--edition", "2021", "--test", str(work / "t.rs"), "-o", str(work / "t")])
    done = run([str(work / "t")], ok=(0, 101))
    if done.returncode == 0:
        return []
    panic = re.search(r"panicked at [^\n]*\n(.*?)\n(?:note:|\n)", done.stdout, re.S)
    if not panic:
        raise RuntimeError(f"{test}: failed without a panic message: {done.stdout[-1000:]}")
    return [panic.group(1).strip()]


def existing_checks(folder, baseline):
    stack = Stack((Path(folder) / "stack.yaml").read_text())
    findings, ran, baseline_findings = [], [], []
    ip_bridge = any("\nkind: EndpointSlice\n" in d for d in stack.docs)
    for test, source, (kind, name), manifest in EXISTING:
        document = stack.docs[stack._find(kind, name)]
        unchanged = document == baseline.docs[baseline._find(kind, name)]
        # render.sh rewrites the bridge for IP targets; the source file the test reads is unchanged.
        if unchanged or (ip_bridge and name == "mac-gpu-service"):
            continue
        ran.append(test)
        with tempfile.TemporaryDirectory() as tmp:
            findings += [finding(test, kind, name, m) for m in run_rust_test(
                test, source, manifest, document, Path(tmp).resolve())]
    return findings, ran


def run_arm(function, cases, baseline_dir, existing=False):
    result = {"cases": {}}
    baseline_stack = Stack((baseline_dir / "stack.yaml").read_text())
    if existing:
        # Every check must pass on the unmodified stack, else its failures mean nothing.
        with tempfile.TemporaryDirectory() as tmp:
            for test, source, (kind, name), manifest in EXISTING:
                document = baseline_stack.docs[baseline_stack._find(kind, name)]
                if run_rust_test(test, source, manifest, document, Path(tmp).resolve()):
                    raise RuntimeError(f"{test} fails on the unmodified stack")
        result["baseline_findings"] = []
        result["excluded_checks"] = EXISTING_EXCLUDED
    else:
        result["baseline_findings"] = function(baseline_dir, baseline_stack)
    for folder in cases:
        started = time.perf_counter()
        if existing:
            findings, ran = function(folder, baseline_stack)
            entry = {"status": "ran" if ran else "not_applicable", "checks": ran, "findings": findings}
            if not ran:
                entry["reason"] = "no repo test reads an object this case changes"
        else:
            entry = {"status": "ran", "findings": function(folder, baseline_stack)}
        entry["wall_seconds"] = round(time.perf_counter() - started, 3)
        result["cases"][folder.name] = entry
    return result


def version(command):
    return run(command).stdout.strip()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--kube-linter", help="path to a verified kube-linter v0.8.3 binary")
    parser.add_argument("--out", type=Path, default=HERE / "results")
    args = parser.parse_args()
    started = time.perf_counter()
    args.out.mkdir(parents=True, exist_ok=True)
    SCHEMA_CACHE.mkdir(exist_ok=True)
    cold_cache = not any(SCHEMA_CACHE.iterdir())
    key = json.loads((HERE / "answer-key.json").read_text())["cases"]
    cases = sorted((HERE / "cases").iterdir())
    arms = {
        "existing": (existing_checks, {
            "rustc": version(["rustc", "--version"]),
            "note": "wall time includes compiling each extracted test"}),
        "kubeconform": (kubeconform, {
            "kubeconform": version(["kubeconform", "-v"]), "kubernetes_schema": KUBERNETES_VERSION,
            "schema_source": "kubeconform default (yannh/kubernetes-json-schema)",
            "network": "needed to fill the schema cache", "cache_was_cold": cold_cache}),
        "trivy": (trivy, {
            "trivy": json.loads(version(["trivy", "version", "--format", "json"])),
            "network": "not used (--skip-check-update, cached check bundle)"}),
        "crosscheck": (cross_resource, {
            "python": platform.python_version(),
            "sha256": hashlib.sha256((HERE / "crosscheck.py").read_bytes()).hexdigest()}),
    }
    if args.kube_linter:
        digest = hashlib.sha256(Path(args.kube_linter).read_bytes()).hexdigest()
        if digest != KUBE_LINTER_SHA256:
            raise SystemExit(f"kube-linter digest {digest} is not the verified v0.8.3 binary")
        for name, flags in (("kube-linter", ()), ("kube-linter-all", ("--add-all-built-in",))):
            arms[name] = (kube_linter(args.kube_linter, *flags), {
                "kube-linter": version([args.kube_linter, "version"]), "sha256": digest,
                "flags": list(flags), "network": "not used"})
    with tempfile.TemporaryDirectory() as tmp:
        baseline = Path(tmp) / "baseline"
        baseline.mkdir()
        (baseline / "stack.yaml").write_text(Stack((HERE / "base.yaml").read_text()).text())

        def one(item):
            name, (function, versions) = item
            begun = time.perf_counter()
            result = run_arm(function, cases, baseline, existing=name == "existing")
            return name, {"arm": name, "tools": versions,
                          "arm_wall_seconds": round(time.perf_counter() - begun, 3), **result}

        with ThreadPoolExecutor(len(arms)) as pool:
            results = dict(pool.map(one, arms.items()))
    summary = {"total_wall_seconds": None, "arms": {}}
    for name, result in results.items():
        (args.out / f"{name}.json").write_text(json.dumps(result, indent=2) + "\n")
        times = [c["wall_seconds"] for c in result["cases"].values() if c["status"] == "ran"]
        summary["arms"][name] = {**score_arm(result, key), "arm_wall_seconds": result["arm_wall_seconds"],
                                 "case_wall_seconds_mean": round(sum(times) / len(times), 3),
                                 "case_wall_seconds_max": max(times)}
    if not args.kube_linter:
        summary["skipped"] = {"kube-linter": "no --kube-linter path given"}
        for stale in ("kube-linter.json", "kube-linter-all.json"):
            (args.out / stale).unlink(missing_ok=True)
    summary["total_wall_seconds"] = round(time.perf_counter() - started, 1)
    (args.out / "summary.json").write_text(json.dumps(summary, indent=2) + "\n")
    for name, scored in summary["arms"].items():
        noise = scored["noise"]
        print(f"{name:15} detected {scored['detected']:2} missed {scored['missed']:2} "
              f"n/a {scored['not_applicable']:2} | baseline {noise['baseline_findings']:3} "
              f"controls-new {noise['controls_new_total']:3} off-target {noise['off_target_new_on_defects']:3} "
              f"| {scored['arm_wall_seconds']}s")
    print(f"total {summary['total_wall_seconds']}s -> {args.out}")


if __name__ == "__main__":
    main()
