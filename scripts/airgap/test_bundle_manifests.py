"""#352: the bundle carries exactly what `render.sh` renders for `make provision`.

The downloader runs for real; every network or daemon tool is a failing shim, so it
exits 1 on images and charts but still runs its manifest step. CI's macOS runner is not
assumed to have kubectl: a fixture `kubectl kustomize` concatenates the base
kustomization resources so render.sh itself still runs. The test with a real kubectl
reports itself as skipped when there is none.
"""

import http.server
import json
import os
import re
import shutil
import subprocess
import tempfile
import threading
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
K8S = ROOT / "scripts/k8s"
DOWNLOADER = ROOT / "scripts/airgap/download_airgap_bundle.sh"
BUNDLED = "kubemetal-stack.yaml"
# The managed colima target: Makefile RENDER_FLAGS and DeployTarget::render_args.
RENDER_ARGS = ["--namespace", "default", "--keep-bridge"]
REAL_KUBECTL = shutil.which("kubectl")

FIXTURE_KUSTOMIZE = """#!/bin/bash
[ "$1" = kustomize ] || exit 64
grep -qx 'namespace: default' "$2/kustomization.yaml" || exit 65
base="$2/../base"
sed -n 's/^  - \\([^ ]*\\.yaml\\)$/\\1/p' "$base/kustomization.yaml" | while read -r f; do
  cat "$base/$f"; printf '\\n---\\n'
done
"""


def objects(text):
    found = []
    for doc in re.split(r"^---\s*$", text, flags=re.M):
        kind = re.search(r"^kind:\s*(\S+)", doc, flags=re.M)
        if not kind:
            continue
        metadata = re.split(r"^metadata:\s*$", doc, flags=re.M)[1]
        name = re.search(r"^  name:\s*(\S+)", metadata, flags=re.M)
        found.append(f"{kind[1]}/{name[1]}")
    return sorted(found)


def stack_objects():
    listed = re.findall(
        r"^  - (\S+\.yaml)$", (K8S / "kustomization.yaml").read_text(), flags=re.M
    )
    return objects("\n---\n".join((K8S / name).read_text() for name in listed))


class BundleManifestTest(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory(prefix="kubemetal-airgap-manifests-")
        self.addCleanup(temp.cleanup)
        self.tmp = Path(temp.name)
        self.shims = self.tmp / "bin"
        self.shims.mkdir()
        self.manifests = self.tmp / "bundle/manifests"
        self.manifests.mkdir(parents=True)
        # An old-format bundle and an interrupted render must both be cleared.
        self.stale = ("kustomization.yaml", "security-agent.yaml", BUNDLED + ".part")
        for stale in self.stale:
            (self.manifests / stale).write_text("stale\n")
        for tool in ("curl", "helm", "docker", "syft"):
            self.shim(tool, "#!/bin/bash\nexit 1\n")

    def shim(self, name, body):
        path = self.shims / name
        path.write_text(body)
        path.chmod(0o755)

    def env(self, path_tail="/usr/bin:/bin:/usr/sbin:/sbin"):
        return {
            "PATH": f"{self.shims}:{path_tail}",
            "HOME": str(self.tmp),
            "TMPDIR": str(self.tmp),
            "KUBECONFIG": str(self.tmp / "kubeconfig"),
            "AIRGAP_DIR": str(self.tmp / "bundle"),
        }

    def download(self, **env):
        return subprocess.run(
            ["/bin/bash", str(DOWNLOADER)],
            env=self.env(**env),
            capture_output=True,
            text=True,
            timeout=120,
        )

    def files(self):
        return sorted(p.name for p in self.manifests.iterdir())

    def assert_stack_only(self, result):
        self.assertEqual(self.files(), [BUNDLED], result.stderr)
        bundled = objects((self.manifests / BUNDLED).read_text())
        self.assertEqual(bundled, stack_objects())
        for excluded in ("Kustomization/", "e2e-broken-nginx", "security-agent"):
            self.assertFalse([o for o in bundled if excluded in o], bundled)
        return bundled

    def test_bundle_holds_only_the_rendered_stack(self):
        self.shim("kubectl", FIXTURE_KUSTOMIZE)
        self.assert_stack_only(self.download())

    def test_render_failure_leaves_no_partial_manifest(self):
        self.shim("kubectl", "#!/bin/bash\necho 'kind: Secret'\nexit 1\n")
        (self.manifests / BUNDLED).write_text("previous good stack\n")
        result = self.download()
        self.assertNotEqual(result.returncode, 0)
        self.assertRegex(result.stderr, r"(?m)실패 항목.* manifests( |$)")
        self.assertNotIn(BUNDLED + ".part", self.files())
        # The bundle that was there still installs.
        self.assertEqual(
            (self.manifests / BUNDLED).read_text(), "previous good stack\n"
        )

    def test_missing_kubectl_stops_before_anything_changes(self):
        before = self.files()
        result = self.download()
        self.assertNotEqual(result.returncode, 0)
        self.assertRegex(result.stderr, "찾을 수 없습니다: kubectl")
        self.assertNotIn("실패 항목", result.stderr)
        self.assertEqual(self.files(), before)

    @unittest.skipUnless(
        REAL_KUBECTL, "NOT VERIFIED: no kubectl, real kustomize and apply did not run"
    )
    def test_real_kubectl_applies_the_same_objects_as_provision(self):
        self.shim("kubectl", f'#!/bin/bash\nexec "{REAL_KUBECTL}" "$@"\n')
        bundled = self.assert_stack_only(self.download())
        rendered = subprocess.run(
            ["/bin/bash", str(K8S / "render.sh"), *RENDER_ARGS],
            env=self.env(),
            capture_output=True,
            text=True,
            check=True,
        ).stdout
        self.assertEqual((self.manifests / BUNDLED).read_text(), rendered)
        # The flags are copied in the downloader: hold them to the Makefile's defaults.
        provisioned = subprocess.run(
            ["make", "-s", "-C", str(ROOT), "render"],
            env=self.env(),
            capture_output=True,
            text=True,
            check=True,
        ).stdout
        self.assertEqual(rendered, provisioned)

        created = []
        server = stub_apiserver(created)
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        kubeconfig = self.tmp / "kubeconfig"
        kubeconfig.write_text(json.dumps(stub_kubeconfig(server.server_address[1])))
        applied = subprocess.run(
            [REAL_KUBECTL, "--kubeconfig", str(kubeconfig), "--context", "stub"]
            + ["apply", "--validate=false", "-f", str(self.manifests / BUNDLED)],
            env=self.env(),
            capture_output=True,
            text=True,
            timeout=60,
        )
        self.assertEqual(applied.returncode, 0, applied.stderr)
        self.assertEqual(sorted(created), bundled)


# Minimal discovery and create API on loopback: records what `kubectl apply` sends.
KINDS = {
    "v1": ["Secret", "Service", "PersistentVolumeClaim"],
    "apps/v1": ["Deployment"],
    "networking.k8s.io/v1": ["NetworkPolicy"],
}


def stub_kubeconfig(port):
    return {
        "apiVersion": "v1",
        "kind": "Config",
        "clusters": [{"name": "c", "cluster": {"server": f"http://127.0.0.1:{port}"}}],
        "users": [{"name": "u", "user": {}}],
        "contexts": [{"name": "stub", "context": {"cluster": "c", "user": "u"}}],
        "current-context": "stub",
    }


def stub_apiserver(created):
    groups = [
        {"name": g.split("/")[0], "versions": [v], "preferredVersion": v}
        for g in KINDS
        if "/" in g
        for v in [{"groupVersion": g, "version": g.split("/")[1]}]
    ]

    class Handler(http.server.BaseHTTPRequestHandler):
        def reply(self, code, body):
            data = json.dumps(body).encode()
            self.send_response(code)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)

        def do_GET(self):
            path = self.path.split("?")[0]
            group = re.sub("^/apis?/", "", path)
            if path == "/api":
                self.reply(200, {"kind": "APIVersions", "versions": ["v1"]})
            elif path == "/apis":
                self.reply(200, {"kind": "APIGroupList", "groups": groups})
            elif group in KINDS:
                resources = [
                    {
                        "name": "networkpolicies"
                        if kind == "NetworkPolicy"
                        else kind.lower() + "s",
                        "namespaced": True,
                        "kind": kind,
                        "verbs": ["get", "create", "patch"],
                    }
                    for kind in KINDS[group]
                ]
                body = {"kind": "APIResourceList", "groupVersion": group}
                self.reply(200, {**body, "resources": resources})
            else:
                self.reply(404, {"kind": "Status", "reason": "NotFound", "code": 404})

        def do_POST(self):
            obj = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            created.append(f"{obj['kind']}/{obj['metadata']['name']}")
            self.reply(201, obj)

        def log_message(self, *args):
            pass

    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    return server


if __name__ == "__main__":
    unittest.main()
