"""DVC backup truth (#386): a stand-in dvc for step/error logic, the real dvc for round trips."""
import argparse
import contextlib
import io
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import textwrap
import unittest
from unittest.mock import patch

REPO = Path(__file__).resolve().parents[2]
sys.path[:0] = [str(REPO / "scripts" / "rag"), str(REPO / "scripts" / "data"), str(Path(__file__).parent)]
import ingest_host
import rag_host
from s3_stub import S3Stub

try:
    import dvc_backup
except ImportError:  # keeps the behavior tests runnable against the pre-#386 scripts
    dvc_backup = None

SECRET = "s3cr3t-Value-386"

# Records every call; FAKE_DVC_FAIL names the step ("init", "add", "push", "remote add", ...).
STAND_IN = """
    import hashlib, os, sys
    from pathlib import Path
    args = sys.argv[1:]
    with open(os.environ["FAKE_DVC_LOG"], "a") as log:
        log.write(" ".join(args) + "\\n")
    step = " ".join(args[:2]) if args[0] == "remote" else args[0]
    if os.environ.get("FAKE_DVC_FAIL") == step:
        sys.exit("boom in " + step + " key=" + os.environ.get("AWS_SECRET_ACCESS_KEY", ""))
    if args[0] == "init":
        Path(".dvc").mkdir(exist_ok=True)
        Path(".dvc/config").write_text("[core]\\n    no_scm = True\\n")
    elif args[0] == "add":
        target = Path(args[1])
        files = [p for p in target.rglob("*") if p.is_file()] if target.is_dir() else [target]
        data = b"".join(p.read_bytes() for p in sorted(files))
        count = "  nfiles: %d\\n" % len(files) if target.is_dir() else ""
        Path(args[1] + ".dvc").write_text("outs:\\n- md5: %s\\n  size: %d\\n%s  path: %s\\n"
            % (hashlib.md5(data).hexdigest(), len(data) - int(os.environ.get("FAKE_DVC_SHORT", 0)),
               count, target.name))
    elif args[0] == "push":
        print(os.environ.get("FAKE_DVC_PUSH", "2 files pushed"))
"""


def tree(path):
    """{relative path: (bytes, inode, mode, mtime_ns, is symlink)} of a file or directory."""
    items = [path] if path.is_file() else sorted(path.rglob("*"))
    return {str(p.relative_to(path)): (p.read_bytes() if p.is_file() else None, p.lstat().st_ino,
                                       p.lstat().st_mode, p.lstat().st_mtime_ns, p.is_symlink())
            for p in items}


def contents(path):
    if path.is_file():
        return path.read_bytes()
    return {str(p.relative_to(path)): p.read_bytes() for p in path.rglob("*") if p.is_file()}


class StandInTest(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.tmp = Path(tmp.name).resolve()
        self.data = self.tmp / "my data" / "lance db"
        (self.data / "t.lance").mkdir(parents=True)
        (self.data / "t.lance" / "a file").write_text("alpha")
        (self.data / "x.json").write_text("{}")
        fake = self.tmp / "dvc"
        fake.write_text(f"#!{sys.executable}\n" + textwrap.dedent(STAND_IN))
        fake.chmod(0o755)
        self.log = self.tmp / "calls.log"
        self.verified = []
        env = {"HOME": str(self.tmp / "home"), "FAKE_DVC_LOG": str(self.log),
               "KUBEMETAL_S3_ACCESS_KEY": "AKID386", "KUBEMETAL_S3_SECRET_KEY": SECRET}
        patches = [patch.dict(os.environ, env)]
        for module in (rag_host, ingest_host, dvc_backup):
            if module is not None and hasattr(module, "get_dvc_bin"):
                patches.append(patch.object(module, "get_dvc_bin", lambda: str(fake)))
        if dvc_backup is not None:
            patches.append(patch.object(dvc_backup, "check_remote", self.check_remote))
        for p in patches:
            p.start()
            self.addCleanup(p.stop)

    def check_remote(self, repo_dir, remote, dvc_file):
        if os.environ.get("FAKE_VERIFY") == "fail":
            raise dvc_backup.BackupError("remote verification", "the remote lacks 1 of 3 objects")
        self.verified.append(dvc_file.name)
        return 3, 0

    def commit(self, data=None, url="http://127.0.0.1:1"):
        args = argparse.Namespace(data_dir=str(data or self.data), remote_url=url,
                                  bucket="dvc-repo", message="m")
        out, code = io.StringIO(), 0
        with contextlib.redirect_stdout(out):
            try:
                rag_host.cmd_dvc_commit(args)
            except SystemExit as e:
                code = e.code
        return code, json.loads(out.getvalue())

    def repo(self):
        return dvc_backup.repo_dir_for(self.data)

    def test_every_failing_step_is_reported_with_its_cause(self):
        for step in ("init", "remote add", "remote modify", "add", "push"):
            with self.subTest(step=step), patch.dict(os.environ, {"FAKE_DVC_FAIL": step}):
                shutil.rmtree(self.tmp / "home", ignore_errors=True)
                code, result = self.commit()
                self.assertEqual((code, result["status"]), (1, "error"))
                self.assertIn(f"failed at dvc {step}", result["error"])
                self.assertIn(f"boom in {step}", result["error"])
                self.assertNotIn(SECRET, result["error"])

    def test_directory_success_says_what_was_verified(self):
        code, result = self.commit()
        self.assertEqual((code, result["status"]), (0, "ok"), result)
        self.assertIn("uploaded 2 objects; verified on the remote: 2 files, 7 bytes", result["message"])
        self.assertEqual(self.verified, ["lance db.dvc"])
        self.assertNotIn("tag", result["message"].lower())

    def test_nothing_to_upload_is_not_a_new_backup(self):
        with patch.dict(os.environ, {"FAKE_DVC_PUSH": "Everything is up to date."}):
            code, result = self.commit()
        self.assertEqual(code, 0, result)
        self.assertIn("nothing new to upload", result["message"])
        self.assertNotIn("uploaded", result["message"])

    def test_unknown_push_output_is_not_success(self):
        with patch.dict(os.environ, {"FAKE_DVC_PUSH": "?"}):
            code, result = self.commit()
        self.assertEqual(code, 1)
        self.assertIn("unexpected output", result["error"])

    def test_data_dvc_left_out_is_not_success(self):
        with patch.dict(os.environ, {"FAKE_DVC_SHORT": "1"}):
            code, result = self.commit()
        self.assertEqual(code, 1)
        self.assertIn("failed at dvc add: DVC tracked 2 files/6 bytes of 2/7", result["error"])

    def test_single_file(self):
        code, result = self.commit(self.data / "t.lance" / "a file")
        self.assertEqual(code, 0, result)
        self.assertIn("1 files, 5 bytes", result["message"])

    def test_secret_is_on_no_command_line_in_no_file_and_no_message(self):
        code, result = self.commit()
        self.assertEqual(code, 0, result)
        calls = self.log.read_text()
        for secret in (SECRET, "AKID386"):
            self.assertNotIn(secret, calls)
            self.assertNotIn(secret, result["message"])

    def test_url_with_credentials_is_refused_without_echo(self):
        code, result = self.commit(url=f"http://u:{SECRET}@127.0.0.1:1")
        self.assertEqual(code, 1)
        self.assertNotIn(SECRET, result["error"])
        self.assertFalse(self.log.exists())

    def test_failures_keep_the_last_verified_description(self):
        self.assertEqual(self.commit()[0], 0)
        kept = [(self.repo() / n).read_bytes() for n in ("lance db.dvc", ".kubemetal-backup.json")]
        (self.data / "new").write_text("more")
        for env in ({"FAKE_DVC_FAIL": "push"}, {"FAKE_VERIFY": "fail"}):
            with self.subTest(env=env), patch.dict(os.environ, env):
                self.assertEqual(self.commit()[0], 1)
                self.assertEqual(
                    [(self.repo() / n).read_bytes() for n in ("lance db.dvc", ".kubemetal-backup.json")], kept)
        self.assertFalse((self.repo() / "lance db").exists(), "staged copy left behind")

    def test_first_backup_that_fails_leaves_no_description(self):
        with patch.dict(os.environ, {"FAKE_VERIFY": "fail"}):
            code, result = self.commit()
        self.assertEqual(code, 1)
        self.assertIn("remote verification", result["error"])
        self.assertFalse((self.repo() / "lance db.dvc").exists())
        self.assertFalse((self.repo() / ".kubemetal-backup.json").exists())

    def test_old_repository_in_the_data_directory_is_left_alone(self):
        (self.data / ".dvc" / "cache").mkdir(parents=True)
        (self.data / ".dvc" / "config").write_text(f"secret_access_key = {SECRET}\n")
        (self.data / ".dvc" / "cache" / "old").write_text("old object")
        (self.data / ".dvcignore").write_text("*\n")
        (self.data / "t.lance.dvc").write_text("outs:\n- path: t.lance\n")
        before = tree(self.data)
        code, result = self.commit()
        self.assertEqual(code, 0, result)
        self.assertEqual(tree(self.data), before)
        self.assertIn("2 files, 7 bytes", result["message"])
        self.assertIn("older .dvc folder", result["message"])
        self.assertNotIn(SECRET, result["message"])

    def test_originals_are_untouched(self):
        before = tree(self.data)
        self.assertEqual(self.commit()[0], 0)
        self.assertEqual(tree(self.data), before)

    def test_data_containing_the_backup_directory_and_empty_data_are_refused(self):
        empty = self.tmp / "empty"
        empty.mkdir()
        (self.tmp / "home").mkdir()
        for data, cause in ((empty, "no files"), (self.tmp / "home", "contains the backup directory"),
                            (self.tmp / "absent", "does not exist")):
            with self.subTest(cause=cause):
                code, result = self.commit(data)
                self.assertEqual(code, 1)
                self.assertIn(cause, result["error"])

    def ingest_node(self):
        source = self.tmp / "docs"
        source.mkdir(exist_ok=True)
        (source / "a.md").write_text("# Title\nbackup me")
        argv = ["ingest_host.py", "--source-type", "local", "--source-path", str(source),
                "--collection", "c", "--db-path", str(self.tmp / "db"), "--dvc-backup",
                "--overwrite-existing"]
        out = io.StringIO()
        # No LanceDB/embedding model: the script's JSON fallback store is what gets backed up.
        with patch.object(sys, "argv", argv), patch.dict(sys.modules, {"lancedb": None}), \
                contextlib.redirect_stdout(out):
            ingest_host.main()
        flow = json.loads(out.getvalue())
        return flow, next(n for n in flow["dag_nodes"] if n["node_id"] == "dvc_backup")

    def test_ingest_reports_backup_failure_apart_from_the_ingest_result(self):
        for step in ("init", "add", "push"):
            with self.subTest(step=step), patch.dict(os.environ, {"FAKE_DVC_FAIL": step}):
                shutil.rmtree(self.tmp / "home", ignore_errors=True)
                flow, node = self.ingest_node()
                self.assertEqual(flow["status"], "ok")
                self.assertEqual((node["status"], node["items_processed"]), ("failed", 0), node)
                self.assertFalse(flow["dvc_backed_up"])
                self.assertIn(f"failed at dvc {step}", node["details"])
                self.assertNotIn(SECRET, json.dumps(flow))

    def test_ingest_backup_success(self):
        flow, node = self.ingest_node()
        self.assertEqual(node["status"], "completed", node)
        self.assertTrue(flow["dvc_backed_up"])
        self.assertIn("verified on the remote", node["details"])


def find_real_dvc():
    """(python, dvc) with S3 support, or (None, reason). Looked up before tests change HOME."""
    candidates = [os.environ.get("KUBEMETAL_TEST_DVC"),
                  str(Path.home() / ".kubemetal/venv/bin/dvc"), shutil.which("dvc")]
    for dvc in filter(None, candidates):
        python = Path(dvc).parent / "python"
        if Path(dvc).is_file() and python.is_file() and subprocess.run(
                [str(python), "-B", "-c", "import dvc, dvc_s3"], capture_output=True).returncode == 0:
            return str(python), dvc
    return None, "real dvc with dvc_s3 not found (set KUBEMETAL_TEST_DVC=<venv>/bin/dvc)"


REAL_PYTHON, REAL_DVC = find_real_dvc()


@unittest.skipIf(REAL_PYTHON is None, str(REAL_DVC))
class RealDvcRoundTripTest(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.tmp = Path(tmp.name).resolve()
        self.stub = S3Stub()
        self.addCleanup(self.stub.close)
        self.env = {k: v for k, v in os.environ.items() if not k.startswith(("AWS_", "DVC_", "XDG_"))}
        self.env.update(HOME=str(self.tmp / "home"), PYTHONDONTWRITEBYTECODE="1", DVC_NO_ANALYTICS="1",
                        DVC_GLOBAL_CONFIG_DIR=str(self.tmp / "global"),
                        DVC_SYSTEM_CONFIG_DIR=str(self.tmp / "system"),
                        DVC_SITE_CACHE_DIR=str(self.tmp / "site"),
                        KUBEMETAL_S3_ACCESS_KEY="AKID386", KUBEMETAL_S3_SECRET_KEY=SECRET)

    def commit(self, data):
        run = subprocess.run(
            [REAL_PYTHON, str(REPO / "scripts/rag/rag_host.py"), "dvc-commit", "--data-dir", str(data),
             "--remote-url", self.stub.url, "--bucket", "dvc-repo"],
            env=self.env, capture_output=True, text=True, timeout=180)
        self.assertNotIn(SECRET, run.stdout + run.stderr)
        result = json.loads(run.stdout)
        self.assertEqual(run.returncode == 0, result["status"] == "ok", run.stderr)
        return result

    def restore(self, data):
        """Pull into an empty repository that has only the .dvc file and the remote config."""
        repo = next((self.tmp / "home/.kubemetal/dvc-backup").glob(f"{data.name}-*"))
        place = Path(tempfile.mkdtemp(dir=self.tmp))
        (place / ".dvc").mkdir()
        shutil.copy(repo / ".dvc/config", place / ".dvc/config")
        shutil.copy(repo / f"{data.name}.dvc", place)
        self.assertNotIn(SECRET, (place / ".dvc/config").read_text())
        env = dict(self.env, AWS_ACCESS_KEY_ID="AKID386", AWS_SECRET_ACCESS_KEY=SECRET)
        run = subprocess.run([REAL_DVC, "pull"], cwd=place, env=env, capture_output=True, text=True,
                             timeout=180)
        self.assertEqual(run.returncode, 0, run.stderr)
        return contents(place / data.name)

    def directory(self):
        data = self.tmp / "my data" / "lance db"
        (data / "t.lance" / "data").mkdir(parents=True)
        (data / "t.lance" / "data" / "a file").write_bytes(os.urandom(300_000))
        (data / "t.lance" / "empty").write_bytes(b"")
        (data / "x.json").write_text("{}")
        return data

    def test_directory_round_trip_and_originals_untouched(self):
        data = self.directory()
        before = tree(data)
        first = self.commit(data)
        self.assertIn("uploaded", first.get("message", ""), first)
        self.assertEqual(tree(data), before)
        self.assertEqual(self.restore(data), contents(data))
        self.assertIn("nothing new to upload", self.commit(data)["message"])
        (data / "added").write_text("second version")
        self.assertIn("uploaded", self.commit(data)["message"])
        self.assertEqual(self.restore(data), contents(data))

    def test_single_file_round_trip(self):
        data = self.tmp / "one file.bin"
        data.write_bytes(os.urandom(12_000_000))  # multipart upload
        before = tree(data)
        self.assertEqual(self.commit(data)["status"], "ok")
        self.assertEqual(tree(data), before)
        self.assertEqual(self.restore(data), data.read_bytes())

    def test_lost_remote_object_is_uploaded_again(self):
        # dvc push alone says "Everything is up to date" here.
        data = self.directory()
        self.assertEqual(self.commit(data)["status"], "ok")
        del self.stub.objects[next(k for k in self.stub.objects if not k.endswith(".dir"))]
        self.assertIn("uploaded 1 objects", self.commit(data)["message"])
        self.assertEqual(self.restore(data), contents(data))

    def test_lost_object_that_cannot_be_uploaded_fails(self):
        data = self.directory()
        self.assertEqual(self.commit(data)["status"], "ok")
        del self.stub.objects[next(k for k in self.stub.objects if not k.endswith(".dir"))]
        self.stub.fail_puts = True
        result = self.commit(data)
        self.assertEqual(result["status"], "error", result)
        self.assertIn("remote verification", result["error"])

    def test_remote_that_accepts_uploads_and_keeps_nothing_fails(self):
        self.stub.drop_puts = True
        result = self.commit(self.directory())
        self.assertEqual(result["status"], "error", result)
        self.assertIn("remote verification: the remote lacks", result["error"])

    def test_refused_upload_fails(self):
        self.stub.fail_puts = True
        result = self.commit(self.directory())
        self.assertEqual(result["status"], "error", result)
        self.assertIn("failed at dvc push", result["error"])

    def test_old_repository_made_by_the_previous_code(self):
        data = self.directory()
        for args in (["init", "--no-scm"], ["add", "t.lance"]):
            subprocess.run([REAL_DVC, *args], cwd=data, env=self.env, check=True, capture_output=True)
        before = tree(data)
        self.assertEqual(self.commit(data)["status"], "ok")
        self.assertEqual(tree(data), before)
        self.assertEqual(sorted(self.restore(data)), ["t.lance/data/a file", "t.lance/empty", "x.json"])


if __name__ == "__main__":
    unittest.main()
