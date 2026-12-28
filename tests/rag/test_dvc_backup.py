"""DVC backup truth (#386): a stand-in dvc for step/error logic, the real dvc for round trips."""
import argparse
import contextlib
import fcntl
import hashlib
import stat
import time
import io
import json
import os
from pathlib import Path
import shutil
import signal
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
    if os.environ.get("FAKE_DVC_HANG") == step:
        import subprocess, time
        child = subprocess.Popen(["/bin/sleep", "60"])
        Path(os.environ["FAKE_DVC_PIDS"]).write_text("%d %d" % (os.getpid(), child.pid))
        time.sleep(60)
    if os.environ.get("FAKE_DVC_CHURN") == step or os.environ.get("FAKE_DVC_GROW") == step:
        import time
        cache = Path(".dvc/cache/files/md5/ab")
        cache.mkdir(parents=True, exist_ok=True)
        for n in range(16):
            if os.environ.get("FAKE_DVC_GROW") == step:
                (cache / ("object%d" % n)).write_text("")
            else:
                (cache / ("part%d.tmp" % n)).write_text("")
            time.sleep(0.25)
    if os.environ.get("FAKE_DVC_SLOW") == step:
        import time
        for _ in range(8):
            print("working", flush=True)
            time.sleep(0.25)
    if os.environ.get("FAKE_DVC_FAIL") == step:
        sys.exit("boom in " + step + " key=s3cr3t-Value-386")
    with open(os.environ["FAKE_DVC_LOG"] + ".env", "a") as log:
        log.write("".join(k + "=" + v + "\\n" for k, v in os.environ.items()))
    if os.environ.get("FAKE_DVC_SPIN") == step:  # busy and never done, like a lock retried forever
        import time
        end = time.monotonic() + 30  # bounded only so that a broken limit cannot leave it behind
        while time.monotonic() < end:
            pass
    if os.environ.get("FAKE_DVC_SILENT") == step:  # says nothing, like md5 of a large file
        import time
        time.sleep(5)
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
"""


INGEST_EXTRA = []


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
        env = {"HOME": str(self.tmp), "FAKE_DVC_LOG": str(self.log),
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

    def check_remote(self, repo_dir, dvc_file, manifest_file, env, secrets):
        if os.environ.get("FAKE_VERIFY") == "fail":
            raise dvc_backup.BackupError("remote verification", "object x is still missing")
        self.verified.append(json.loads(manifest_file.read_text()))
        root_dvc = repo_dir / (dvc_file.name)
        self.described_before_verification = root_dvc.read_bytes() if root_dvc.exists() else None
        self.modes_during_backup = {stat.S_IMODE(p.lstat().st_mode) & 0o077
                                    for p in (repo_dir / ".km-staging").rglob("*")}
        uploaded = int(os.environ.get("FAKE_UPLOADED", 3))
        return {"objects": 3, "uploaded": uploaded, "replaced": int(os.environ.get("FAKE_REPLACED", 0))}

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
        for step in ("init", "remote add", "remote modify", "add"):
            with self.subTest(step=step), patch.dict(os.environ, {"FAKE_DVC_FAIL": step}):
                shutil.rmtree(self.tmp / ".kubemetal", ignore_errors=True)
                code, result = self.commit()
                self.assertEqual((code, result["status"]), (1, "error"))
                self.assertIn(f"failed at dvc {step}", result["error"])
                self.assertIn(f"boom in {step}", result["error"])
                self.assertNotIn(SECRET, result["error"])

    def test_directory_success_says_what_was_verified(self):
        code, result = self.commit()
        self.assertEqual((code, result["status"]), (0, "ok"), result)
        self.assertIn("uploaded 3 objects; content verified on the remote: 2 files, 7 bytes", result["message"])
        self.assertEqual([sorted(m) for m in self.verified], [["t.lance/a file", "x.json"]])
        self.assertNotIn("tag", result["message"].lower())

    def test_nothing_to_upload_is_not_a_new_backup(self):
        with patch.dict(os.environ, {"FAKE_UPLOADED": "0"}):
            code, result = self.commit()
        self.assertEqual(code, 0, result)
        self.assertIn("nothing new to upload", result["message"])
        self.assertNotIn("uploaded", result["message"])

    def test_replaced_damaged_objects_are_told(self):
        with patch.dict(os.environ, {"FAKE_REPLACED": "2"}):
            code, result = self.commit()
        self.assertIn("2 damaged objects on the remote replaced", result["message"])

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

    def test_dvc_commands_are_not_given_the_credentials(self):
        self.assertEqual(self.commit()[0], 0)
        seen = Path(f"{self.log}.env").read_text()
        self.assertNotIn(SECRET, seen)
        self.assertNotIn("AKID386", seen)

    def test_url_with_credentials_is_refused_without_echo(self):
        code, result = self.commit(url=f"http://u:{SECRET}@127.0.0.1:1")
        self.assertEqual(code, 1)
        self.assertNotIn(SECRET, result["error"])
        self.assertFalse(self.log.exists())

    def test_failures_keep_the_last_verified_description(self):
        self.assertEqual(self.commit()[0], 0)
        kept = [(self.repo() / n).read_bytes() for n in ("lance db.dvc", ".kubemetal-backup.json")]
        (self.data / "new").write_text("more")
        for env in ({"FAKE_DVC_FAIL": "add"}, {"FAKE_VERIFY": "fail"}):
            with self.subTest(env=env), patch.dict(os.environ, env):
                self.assertEqual(self.commit()[0], 1)
                self.assertEqual(
                    [(self.repo() / n).read_bytes() for n in ("lance db.dvc", ".kubemetal-backup.json")], kept)
        self.assertFalse((self.repo() / ".km-staging").exists(), "staged copy left behind")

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
        for data, cause in ((empty, "no files"), (self.tmp, "contains the backup directory"),
                            (self.tmp / "absent", "does not exist")):
            with self.subTest(cause=cause):
                code, result = self.commit(data)
                self.assertEqual(code, 1)
                self.assertIn(cause, result["error"])

    # --- permissions ---------------------------------------------------------------

    def others_bits(self):
        root = self.tmp / ".kubemetal" / "dvc-backup"
        return {str(p): stat.S_IMODE(p.lstat().st_mode) for p in [root, *root.rglob("*")]
                if stat.S_IMODE(p.lstat().st_mode) & 0o077}

    def test_backup_directory_is_owner_only_and_an_open_one_is_tightened(self):
        (self.data / "x.json").chmod(0o600)
        root = self.tmp / ".kubemetal" / "dvc-backup"
        old = self.repo()
        old.mkdir(parents=True)
        for path in (root, old):
            path.chmod(0o755)
        (old / ".lock").write_text("")
        (old / ".lock").chmod(0o644)
        self.assertEqual(self.commit()[0], 0)
        self.assertEqual(self.modes_during_backup, {0})
        self.assertEqual(stat.S_IMODE(root.stat().st_mode), 0o700)
        self.assertEqual(self.others_bits(), {})
        self.assertEqual(stat.S_IMODE((self.data / "x.json").stat().st_mode), 0o600)

    # --- symlinks ------------------------------------------------------------------

    def test_links_leaving_the_data_are_not_backed_up(self):
        outside = self.tmp / "secrets"
        outside.mkdir()
        (outside / "key").write_text("PRIVATE")
        (self.data / "out file").symlink_to(outside / "key")
        (self.data / "out dir").symlink_to(outside)
        (self.data / "dangling").symlink_to(self.data / "nowhere")
        (self.data / "loop").symlink_to(self.data / "loop")
        (self.data / "t.lance" / "up").symlink_to(self.data)
        (self.data / ".dvc").mkdir()
        (self.data / ".dvc" / "config").write_text("secret")
        (self.data / "metadata").symlink_to(self.data / ".dvc" / "config")
        os.mkfifo(self.data / "pipe")
        (self.data / "in file").symlink_to(self.data / "x.json")
        (self.data / "in dir").symlink_to(self.data / "t.lance")
        code, result = self.commit()
        self.assertEqual(code, 0, result)
        self.assertEqual(sorted(self.verified[0]),
                         ["in dir/a file", "in file", "t.lance/a file", "x.json"])
        record = json.loads((self.repo() / ".kubemetal-backup.json").read_text())
        why = {s["path"]: s["reason"] for s in record["skipped"]}
        self.assertEqual(why, {
            ".dvc": "DVC/Git metadata", "dangling": "broken link", "loop": "looping link",
            "metadata": "link to DVC/Git metadata", "out dir": "link to outside the data folder",
            "out file": "link to outside the data folder", "pipe": "not a regular file",
            "t.lance/up": "looping link", "in dir/up": "looping link"})

    def test_data_path_linking_outside_home_is_refused(self):
        with patch.dict(os.environ, {"HOME": str(self.tmp / "home")}):
            (self.tmp / "home").mkdir()
            (self.tmp / "home" / "link").symlink_to(self.data)
            code, result = self.commit(self.tmp / "home" / "link")
        self.assertEqual(code, 1)
        self.assertIn("only data under the home directory", result["error"])

    def test_link_swapped_in_during_the_copy_is_not_followed(self):
        outside = self.tmp / "secrets"
        outside.mkdir()
        (outside / "a file").write_text("PRIVATE")
        real_scan = dvc_backup._scan
        for swap in ("file", "parent"):
            with self.subTest(swap=swap):
                def scan_then_swap(source):
                    result = real_scan(source)
                    if swap == "file":
                        (self.data / "x.json").unlink()
                        (self.data / "x.json").symlink_to(outside / "a file")
                    else:
                        shutil.rmtree(self.data / "t.lance")
                        (self.data / "t.lance").symlink_to(outside)
                    return result
                with patch.object(dvc_backup, "_scan", scan_then_swap):
                    code, result = self.commit()
                self.assertEqual(code, 1, result)
                self.assertIn("failed at copying the data", result["error"])
                # Refused where the file is opened, not only by the later comparison.
                self.assertIn("symbolic links" if swap == "file" else "changed to something outside",
                              result["error"])
                self.assertEqual(self.verified, [])

    # --- staged copy ---------------------------------------------------------------

    @unittest.skipUnless(hasattr(os, "chflags"), "macOS file flags")
    def test_locked_file_and_read_only_folder_do_not_block_later_backups(self):
        locked, folder = self.data / "x.json", self.data / "t.lance"
        os.chflags(locked, stat.UF_IMMUTABLE)
        folder.chmod(0o555)
        try:
            for _ in range(2):
                code, result = self.commit()
                self.assertEqual(code, 0, result)
            self.assertTrue(locked.stat().st_flags & stat.UF_IMMUTABLE)
            self.assertEqual(stat.S_IMODE(folder.stat().st_mode), 0o555)
            self.assertFalse((self.repo() / ".km-staging").exists())
            # A copy that an interrupted run left behind.
            left = self.repo() / ".km-staging" / "d"
            left.mkdir(parents=True)
            (left / "f").write_text("f")
            os.chflags(left / "f", stat.UF_IMMUTABLE)
            os.chflags(left, stat.UF_IMMUTABLE)
            left.parent.chmod(0o500)
            self.assertEqual(self.commit()[0], 0)
        finally:
            os.chflags(locked, 0)
            folder.chmod(0o755)

    def test_data_changing_during_the_copy_fails(self):
        real_copy = dvc_backup._copy
        for change in ("rewrite", "add", "remove", "rewrite, same size and time"):
            with self.subTest(change=change):
                (self.data / "x.json").write_text("{}")
                def copy_then_change(path, target, root):
                    real_copy(path, target, root)
                    if change == "rewrite":
                        (self.data / "x.json").write_text("changed")
                    elif change == "rewrite, same size and time":
                        before = os.stat(self.data / "x.json")
                        (self.data / "x.json").write_text("[]")
                        os.utime(self.data / "x.json", ns=(before.st_atime_ns, before.st_mtime_ns))
                    elif change == "add":
                        (self.data / "late").write_text("late")
                    else:
                        (self.data / "x.json").unlink(missing_ok=True)
                with patch.object(dvc_backup, "_copy", copy_then_change):
                    code, result = self.commit()
                self.assertEqual(code, 1, result)
                self.assertIn("copying the data", result["error"])
                if change == "rewrite, same size and time":
                    self.assertIn("metadata such as a tag, attribute or hard link", result["error"])
                self.assertEqual(self.verified, [])
                (self.data / "late").unlink(missing_ok=True)

    # --- what the message leaves out ------------------------------------------------

    def test_message_counts_what_is_not_in_the_backup(self):
        for n in range(7):
            (self.data / f"empty{n}").mkdir()
        code, result = self.commit()
        self.assertIn("NOT in the backup, 7 entries: empty0/ (folder without files), ", result["message"])
        self.assertIn("and 2 more", result["message"])
        record = json.loads((self.repo() / ".kubemetal-backup.json").read_text())
        self.assertEqual(len(record["skipped"]), 7)

    # --- timeouts and the lock -------------------------------------------------------

    def alive(self, pid):
        state = subprocess.run(["ps", "-o", "stat=", "-p", str(pid)], capture_output=True, text=True)
        return state.stdout.strip()[:1] not in ("", "Z")

    def test_step_without_progress_is_stopped_with_its_children(self):
        env = {"FAKE_DVC_HANG": "add", "FAKE_DVC_PIDS": str(self.tmp / "pids"),
               "KUBEMETAL_DVC_STALL_SECONDS": "2"}
        started = time.monotonic()
        with patch.dict(os.environ, env):
            code, result = self.commit()
        self.assertLess(time.monotonic() - started, 30)
        self.assertEqual(code, 1)
        self.assertIn("failed at dvc add: no progress for 2 seconds", result["error"])
        time.sleep(0.5)
        for pid in (self.tmp / "pids").read_text().split():
            self.assertFalse(self.alive(pid), pid)

    def test_slow_step_that_makes_progress_is_not_stopped(self):
        with patch.dict(os.environ, {"FAKE_DVC_SLOW": "add", "KUBEMETAL_DVC_STALL_SECONDS": "1"}):
            code, result = self.commit()
        self.assertEqual(code, 0, result)

    def test_step_that_spins_on_the_cpu_is_stopped(self):
        started = time.monotonic()
        with patch.dict(os.environ, {"FAKE_DVC_SPIN": "add", "KUBEMETAL_DVC_STALL_SECONDS": "2"}):
            code, result = self.commit()
        self.assertLess(time.monotonic() - started, 20)
        self.assertEqual(code, 1, result)
        self.assertIn("failed at dvc add: no progress for 2 seconds", result["error"])

    def test_add_may_be_silent_for_as_long_as_hashing_its_data_takes(self):
        with open(self.data / "large", "wb") as stream:
            stream.truncate(160 << 20)  # 8 s more at 20 MB/s, sparse so that it costs no disk
        with patch.dict(os.environ, {"FAKE_DVC_SILENT": "add", "KUBEMETAL_DVC_STALL_SECONDS": "2"}):
            code, result = self.commit()
        self.assertEqual(code, 0, result)

    def test_new_cache_objects_count_as_progress_and_temporary_files_do_not(self):
        env = {"KUBEMETAL_DVC_STALL_SECONDS": "2"}
        with patch.dict(os.environ, env, FAKE_DVC_CHURN="add"):
            code, result = self.commit()
        self.assertIn("no progress for 2 seconds", result.get("error", ""), result)
        shutil.rmtree(self.tmp / ".kubemetal")
        with patch.dict(os.environ, env, FAKE_DVC_GROW="add"):
            code, result = self.commit()
        self.assertEqual(code, 0, result)

    def test_second_backup_of_the_same_data_is_told_why_it_cannot_run(self):
        self.assertEqual(self.commit()[0], 0)
        with open(self.repo() / ".lock") as held:
            fcntl.flock(held, fcntl.LOCK_EX)
            code, result = self.commit()
        self.assertEqual(code, 1)
        self.assertIn("another backup of this data is still running", result["error"])

    # --- every failure is a BackupError -----------------------------------------------

    def test_unexpected_errors_are_reported_not_raised(self):
        code, result = self.commit(url="http://[")
        self.assertEqual(code, 1)
        self.assertIn("failed at remote setup: ValueError", result["error"])
        real_replace = os.replace
        self.assertEqual(self.commit()[0], 0)
        kept = (self.repo() / "lance db.dvc").read_bytes()
        (self.data / "new").write_text("more")
        def full_disk(src, dst):
            raise OSError(28, "No space left on device")
        with patch.object(dvc_backup.os, "replace", full_disk):
            code, result = self.commit()
        self.assertEqual(code, 1)
        self.assertIn("failed at recording the backup: OSError", result["error"])
        self.assertEqual((self.repo() / "lance db.dvc").read_bytes(), kept)

    def test_failed_cleanup_does_not_replace_the_result(self):
        def broken(path):
            if path.name == ".km-staging" and path.exists():
                raise OSError("cannot delete")
        with patch.object(dvc_backup, "_remove", broken), contextlib.redirect_stderr(io.StringIO()):
            code, result = self.commit()
        self.assertEqual(code, 0, result)

    def test_dvc_description_is_written_only_after_verification(self):
        self.assertEqual(self.commit()[0], 0)
        self.assertIsNone(self.described_before_verification)
        first = (self.repo() / "lance db.dvc").read_bytes()
        (self.data / "new").write_text("more")
        self.assertEqual(self.commit()[0], 0)
        self.assertEqual(self.described_before_verification, first)
        self.assertNotEqual((self.repo() / "lance db.dvc").read_bytes(), first)

    # --- names and secrets -------------------------------------------------------------

    def test_awkward_and_reserved_names(self):
        for name in ("-x", "a:b"):
            with self.subTest(name=name):
                data = self.tmp / name
                data.write_text("v")
                self.assertEqual(self.commit(data)[0], 0)
        for name in (".km-staging", "my.dvc", ".lock"):
            with self.subTest(name=name):
                data = self.tmp / name
                data.write_text("v")
                code, result = self.commit(data)
                self.assertIn("is used by the backup itself", result.get("error", ""))

    def test_secrets_are_scrubbed_next_to_anything_and_app_paths_are_not(self):
        text = dvc_backup._scrub(
            "/u/.kubemetal/x key=kubemetal/dvc a-kubemetal-local-b s3cr3t-Value-386/",
            ["kubemetal-local", "kubemetal", SECRET])
        self.assertEqual(text, "/u/.kubemetal/x key=***/dvc a-***-b ***/")
        long = "x" * 100 + SECRET + "y" * 1995
        with self.assertRaises(dvc_backup.BackupError) as caught:
            dvc_backup._run("s", [sys.executable, "-c", f"raise SystemExit({long!r})"], self.tmp,
                            dict(os.environ), 30, [SECRET])
        self.assertNotIn(SECRET[-5:], str(caught.exception))

    def ingest_node(self):
        source = self.tmp / "docs"
        source.mkdir(exist_ok=True)
        (source / "a.md").write_text("# Title\nbackup me")
        argv = ["ingest_host.py", "--source-type", "local", "--source-path", str(source),
                "--collection", "c", "--db-path", str(self.tmp / "db"), "--dvc-backup",
                "--overwrite-existing", *INGEST_EXTRA]
        out = io.StringIO()
        # No LanceDB/embedding model: the script's JSON fallback store is what gets backed up.
        with patch.object(sys, "argv", argv), patch.dict(sys.modules, {"lancedb": None}), \
                contextlib.redirect_stdout(out):
            ingest_host.main()
        flow = json.loads(out.getvalue())
        return flow, next(n for n in flow["dag_nodes"] if n["node_id"] == "dvc_backup")

    def test_ingest_reports_backup_failure_apart_from_the_ingest_result(self):
        for step in ("init", "add", "upload"):
            env = {"FAKE_VERIFY": "fail"} if step == "upload" else {"FAKE_DVC_FAIL": step}
            with self.subTest(step=step), patch.dict(os.environ, env):
                shutil.rmtree(self.tmp / ".kubemetal", ignore_errors=True)
                flow, node = self.ingest_node()
                self.assertEqual(flow["status"], "ok")
                self.assertEqual((node["status"], node["items_processed"]), ("failed", 0), node)
                self.assertFalse(flow["dvc_backed_up"])
                self.assertIn("failed at remote verification" if step == "upload"
                              else f"failed at dvc {step}", node["details"])
                self.assertNotIn(SECRET, json.dumps(flow))

    def test_ingest_does_not_back_up_a_table_that_links_out_of_the_store(self):
        outside = self.tmp / "secrets"
        outside.mkdir()
        (outside / "key").write_text("PRIVATE")
        (self.tmp / "db").mkdir()
        (self.tmp / "db" / "c.lance").symlink_to(outside)
        flow, node = self.ingest_node()
        self.assertEqual(node["status"], "failed", node)
        self.assertIn("is a link to outside", node["details"])
        self.assertEqual(self.verified, [])

    def test_ingest_keeps_its_result_when_the_url_is_broken(self):
        with patch.object(sys.modules[__name__], "INGEST_EXTRA", ["--remote-url", "http://["]):
            flow, node = self.ingest_node()
        self.assertEqual((flow["status"], node["status"]), ("ok", "failed"), node)

    def test_ingest_backup_success(self):
        flow, node = self.ingest_node()
        self.assertEqual(node["status"], "completed", node)
        self.assertTrue(flow["dvc_backed_up"])
        self.assertIn("content verified on the remote", node["details"])


def find_real_dvc():
    """(python, dvc) with S3 support, or (None, reason). Looked up before tests change HOME."""
    named = os.environ.get("KUBEMETAL_TEST_DVC")  # when set, no other dvc stands in for it
    candidates = [named] if named else [str(Path.home() / ".kubemetal/venv/bin/dvc"), shutil.which("dvc")]
    for dvc in filter(None, candidates):
        python = Path(dvc).parent / "python"
        if Path(dvc).is_file() and python.is_file() and subprocess.run(
                [str(python), "-B", "-c", "import dvc, dvc_s3"], capture_output=True).returncode == 0:
            return str(python), dvc
    return None, "real dvc with dvc_s3 not found (set KUBEMETAL_TEST_DVC=<venv>/bin/dvc)"


REAL_PYTHON, REAL_DVC = find_real_dvc()
if REAL_PYTHON is None and os.environ.get("KUBEMETAL_REQUIRE_DVC") == "1":
    raise RuntimeError(f"KUBEMETAL_REQUIRE_DVC=1 and the real dvc tests cannot run: {REAL_DVC}")
if REAL_PYTHON is None:
    print(f"NOTE: the DVC round-trip and content-corruption tests are SKIPPED, {REAL_DVC}. "
          "This run does not show that a backup can be restored.", file=sys.stderr)


@unittest.skipIf(REAL_PYTHON is None, str(REAL_DVC))
class RealDvcRoundTripTest(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.tmp = Path(tmp.name).resolve()
        self.stub = S3Stub()
        self.addCleanup(self.stub.close)
        self.env = {k: v for k, v in os.environ.items() if not k.startswith(("AWS_", "DVC_", "XDG_"))}
        self.env.update(HOME=str(self.tmp), PYTHONDONTWRITEBYTECODE="1", DVC_NO_ANALYTICS="1",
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
        repo = next((self.tmp / ".kubemetal/dvc-backup").glob(f"{data.name}-*"))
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
        data.write_bytes(os.urandom(20_000_000))
        before = tree(data)
        self.assertEqual(self.commit(data)["status"], "ok")
        self.assertGreater(self.stub.multiparts, 0)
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
        self.assertIn("failed at upload and verification: PermissionError: denied", result["error"])

    def test_remote_that_accepts_uploads_and_keeps_nothing_fails(self):
        self.stub.drop_puts = True
        result = self.commit(self.directory())
        self.assertEqual(result["status"], "error", result)
        self.assertIn("remote verification: object ", result["error"])
        self.assertIn("still missing or different", result["error"])

    def test_refused_upload_fails(self):
        self.stub.fail_puts = True
        result = self.commit(self.directory())
        self.assertEqual(result["status"], "error", result)
        self.assertIn("failed at upload and verification", result["error"])

    def damage(self, key):
        """Other bytes, same size."""
        data = self.stub.objects[key]
        self.stub.objects[key] = data.replace(b"a", b"b") if key.endswith(".dir") else bytes(len(data))
        self.assertNotEqual(self.stub.objects[key], data)
        self.assertEqual(len(self.stub.objects[key]), len(data))

    def test_damaged_remote_object_of_the_same_size_is_replaced(self):
        data = self.directory()
        self.assertEqual(self.commit(data)["status"], "ok")
        good = dict(self.stub.objects)
        for wanted_dir in (False, True):
            with self.subTest(listing=wanted_dir):
                key = max((k for k in good if k.endswith(".dir") == wanted_dir), key=lambda k: len(good[k]))
                self.damage(key)
                result = self.commit(data)
                self.assertIn("1 damaged objects on the remote replaced", result.get("message", ""), result)
                self.assertEqual(self.stub.objects, good)
                self.assertEqual(self.restore(data), contents(data))

    def cache_object(self, size):
        repo = next((self.tmp / ".kubemetal/dvc-backup").glob("lance db-*"))
        return next(p for p in (repo / ".dvc/cache").rglob("*") if p.is_file() and p.stat().st_size == size)

    def damage_cache(self, how, path=None):
        path = path or self.cache_object(300_000)
        path.chmod(0o600)
        if how == "truncate":
            with open(path, "r+b") as stream:
                stream.truncate(5)
        else:
            path.write_bytes(path.read_bytes().replace(b"a", b"b") if path.name.endswith(".dir")
                             else bytes(path.stat().st_size))
        path.chmod(0o444)  # DVC's "protected" mode: it trusts such an object without reading it

    def test_damaged_cache_object_is_made_again_from_the_data(self):
        data = self.directory()
        self.assertEqual(self.commit(data)["status"], "ok")
        good = dict(self.stub.objects)
        big = max(good, key=lambda k: len(good[k]))
        listing = next(k for k in good if k.endswith(".dir"))
        for key, how in ((big, "truncate"), (big, "overwrite"), (listing, "overwrite")):
            for lost in (True, False):
                with self.subTest(key=key[-8:], how=how, remote_lost=lost):
                    repo = next((self.tmp / ".kubemetal/dvc-backup").glob("lance db-*"))
                    md5 = key.split("files/md5/")[1].replace("/", "")
                    self.damage_cache(how, repo / ".dvc/cache/files/md5" / md5[:2] / md5[2:])
                    if lost:
                        del self.stub.objects[key]
                    result = self.commit(data)
                    self.assertEqual(result["status"], "ok", result)
                    self.assertEqual(self.stub.objects, good)
                    self.assertEqual(self.restore(data), contents(data))

    def test_upload_step_does_not_trust_a_damaged_cache_object(self):
        data = self.directory()
        self.assertEqual(self.commit(data)["status"], "ok")
        repo = next((self.tmp / ".kubemetal/dvc-backup").glob("lance db-*"))
        manifest = self.tmp / "manifest.json"
        manifest.write_text(json.dumps({rel: hashlib.md5(body).hexdigest()
                                        for rel, body in contents(data).items()}))
        self.damage_cache("overwrite")
        env = dict(self.env, AWS_ACCESS_KEY_ID="AKID386", AWS_SECRET_ACCESS_KEY=SECRET)
        run = subprocess.run([REAL_PYTHON, str(REPO / "scripts/rag/dvc_backup.py"), str(repo),
                              str(repo / "lance db.dvc"), str(manifest)],
                             env=env, capture_output=True, text=True, timeout=60)
        self.assertIn("missing or damaged", run.stdout, run.stderr)

    def test_upload_step_refuses_a_listing_that_is_not_the_copied_data(self):
        data = self.directory()
        self.assertEqual(self.commit(data)["status"], "ok")
        repo = next((self.tmp / ".kubemetal/dvc-backup").glob("lance db-*"))
        manifest = self.tmp / "manifest.json"
        manifest.write_text(json.dumps({"x.json": "0" * 32}))
        env = dict(self.env, AWS_ACCESS_KEY_ID="AKID386", AWS_SECRET_ACCESS_KEY=SECRET)
        run = subprocess.run([REAL_PYTHON, str(REPO / "scripts/rag/dvc_backup.py"), str(repo),
                              str(repo / "lance db.dvc"), str(manifest)],
                             env=env, capture_output=True, text=True, timeout=60)
        self.assertEqual(run.returncode, 0, run.stderr)
        self.assertIn("something else than the copied data", run.stdout)

    def test_remote_that_never_answers_is_given_up(self):
        self.env["KUBEMETAL_DVC_STALL_SECONDS"] = "8"
        self.stub.hang.set()
        started = time.monotonic()
        result = self.commit(self.directory())
        self.assertLess(time.monotonic() - started, 60)
        self.assertIn("upload and verification: no progress for 8 seconds", result.get("error", ""), result)
        left = subprocess.run(["ps", "-axo", "command="], capture_output=True, text=True).stdout
        self.assertNotIn(str(self.tmp), left)

    def upload_pids(self):
        """Upload children of this test's backups."""
        listed = subprocess.run(["ps", "-axo", "pid=,command="], capture_output=True, text=True).stdout
        return [int(line.split()[0]) for line in listed.splitlines()
                if "dvc_backup.py" in line and str(self.tmp) in line]

    def wait_for(self, found, seconds):
        end = time.monotonic() + seconds
        while time.monotonic() < end:
            if found():
                return True
            time.sleep(0.2)
        return False

    def kill_uploads(self):
        for pid in self.upload_pids():
            with contextlib.suppress(ProcessLookupError):
                os.kill(pid, signal.SIGKILL)

    def test_upload_ends_when_its_parent_is_killed_and_the_remote_is_silent(self):
        self.stub.hang.set()
        self.addCleanup(self.kill_uploads)
        parent = subprocess.Popen(
            [REAL_PYTHON, str(REPO / "scripts/rag/rag_host.py"), "dvc-commit", "--data-dir",
             str(self.directory()), "--remote-url", self.stub.url, "--bucket", "dvc-repo"],
            env=self.env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        self.addCleanup(parent.wait)
        self.addCleanup(parent.kill)
        self.assertTrue(self.wait_for(self.upload_pids, 60), "the upload never started")
        time.sleep(3)  # let it get as far as waiting for the remote
        self.assertTrue(self.upload_pids())
        parent.kill()
        self.assertTrue(self.wait_for(lambda: not self.upload_pids(), 10), "the upload outlived its parent")

    def test_upload_whose_parent_was_already_gone_ends(self):
        data = self.directory()
        self.assertEqual(self.commit(data)["status"], "ok")
        repo = next((self.tmp / ".kubemetal/dvc-backup").glob("lance db-*"))
        manifest = self.tmp / "manifest.json"
        manifest.write_text(json.dumps({rel: hashlib.md5(body).hexdigest()
                                        for rel, body in contents(data).items()}))
        gone = subprocess.Popen(["/usr/bin/true"])
        gone.wait()
        self.stub.hang.set()
        env = dict(self.env, AWS_ACCESS_KEY_ID="AKID386", AWS_SECRET_ACCESS_KEY=SECRET)
        run = subprocess.run([REAL_PYTHON, str(REPO / "scripts/rag/dvc_backup.py"), str(repo),
                              str(repo / "lance db.dvc"), str(manifest), str(gone.pid)],
                             env=env, capture_output=True, text=True, timeout=30)
        self.assertEqual(run.returncode, 1, run.stdout)

    def customized(self, code):
        """Environment in which every Python process runs ``code`` as it starts."""
        place = Path(tempfile.mkdtemp(dir=self.tmp))
        (place / "sitecustomize.py").write_text(textwrap.dedent(code))
        return {"PYTHONPATH": str(place)}

    def test_hashing_a_large_object_counts_as_progress(self):
        data = self.tmp / "large"
        data.write_bytes(os.urandom(12 << 20))
        self.assertEqual(self.commit(data)["status"], "ok")
        repo = next((self.tmp / ".kubemetal/dvc-backup").glob("large-*"))
        manifest = self.tmp / "manifest.json"
        manifest.write_text(json.dumps({"": hashlib.md5(data.read_bytes()).hexdigest()}))
        slow = self.customized("""
            import hashlib, time
            real = hashlib.md5
            class Slow:  # 0.7 s for each MiB, so 8 s for this object against a limit of 6
                def __init__(self, *args, **kwargs):
                    self.digest = real(*args, **kwargs)
                def update(self, data):
                    if len(data) >= 1 << 20:
                        time.sleep(0.7)
                    self.digest.update(data)
                def __getattr__(self, name):
                    return getattr(self.digest, name)
            hashlib.md5 = Slow
            """)
        env = dict(self.env, AWS_ACCESS_KEY_ID="AKID386", AWS_SECRET_ACCESS_KEY=SECRET,
                   KUBEMETAL_DVC_STALL_SECONDS="6", **slow)
        probe = ("import sys, os, json; from pathlib import Path; sys.path.insert(0, sys.argv[1]); "
                 "import dvc_backup; print(json.dumps(dvc_backup.check_remote("
                 "*map(Path, sys.argv[2:5]), dict(os.environ), [])))")
        run = subprocess.run([REAL_PYTHON, "-c", probe, str(REPO / "scripts/rag"), str(repo),
                              str(repo / "large.dvc"), str(manifest)],
                             env=env, capture_output=True, text=True, timeout=120)
        self.assertEqual(run.returncode, 0, run.stderr)
        self.assertEqual(json.loads(run.stdout)["objects"], 1)

    def test_one_request_is_finished_before_the_concurrent_ones_start(self):
        # s3fs 2026.4.0 builds another client, about 13 MB, for each request made while the
        # newest one has not sent anything: 9 to over 100 of them when eight threads start at once.
        data = self.tmp / "many small"
        data.mkdir()
        for n in range(40):
            (data / f"f{n}").write_text(str(n))
        self.stub.delay = 0.2
        log = self.tmp / "clients.log"
        self.env.update(self.customized(f"""
            import sys
            if any("dvc_backup.py" in arg for arg in sys.orig_argv):
                from aiobotocore.session import AioSession
                create = AioSession.create_client
                def counted(self, *args, **kwargs):
                    with open({str(log)!r}, "a") as out:
                        out.write("client\\n")
                    return create(self, *args, **kwargs)
                AioSession.create_client = counted
            """))
        self.assertEqual(self.commit(data)["status"], "ok")
        self.assertEqual(self.stub.events[:2], ["start", "end"])
        # The one made when the filesystem connects and the one made at its first request.
        self.assertIn(len(log.read_text().split()), (1, 2))

    def test_credentials_without_list_or_head_permission_still_back_up(self):
        data = self.directory()
        for denied in ("LIST", "HEAD"):
            with self.subTest(denied=denied):
                self.stub.objects.clear()
                self.stub.denied = {denied}
                result = self.commit(data)
                self.assertEqual(result["status"], "ok", result)
                self.assertEqual(self.stub.refused, [], "asked for something the backup does not need")

    def test_missing_bucket_fails_with_its_cause(self):
        self.stub.no_bucket = True
        result = self.commit(self.directory())
        self.assertEqual(result["status"], "error", result)
        self.assertIn("failed at upload and verification", result["error"])
        self.assertIn("bucket", result["error"].lower())
        self.assertEqual(self.stub.objects, {})

    def test_links_and_awkward_names_round_trip(self):
        data = self.tmp / "a:b"
        data.mkdir()
        (data / "-x").write_text("dash")
        (data / "link").symlink_to(data / "-x")
        (self.tmp / "private").write_text("PRIVATE")
        (data / "out").symlink_to(self.tmp / "private")
        self.assertEqual(self.commit(data)["status"], "ok")
        self.assertEqual(self.restore(data), {"-x": b"dash", "link": b"dash"})
        self.assertNotIn(b"PRIVATE", self.stub.objects.values())

    def peak_mb(self, data):
        """Peak memory of the largest process of one backup."""
        probe = ("import resource,subprocess,sys; subprocess.run(sys.argv[1:], check=True, capture_output=True); "
                 "print(resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss)")
        run = subprocess.run(
            [REAL_PYTHON, "-c", probe, REAL_PYTHON, str(REPO / "scripts/rag/rag_host.py"), "dvc-commit",
             "--data-dir", str(data), "--remote-url", self.stub.url, "--bucket", "dvc-repo"],
            env=self.env, capture_output=True, text=True, timeout=300)
        return int(run.stdout) / (1e6 if sys.platform == "darwin" else 1e3)  # bytes on macOS, KiB elsewhere

    def test_memory_does_not_grow_with_the_number_of_files(self):
        data = self.tmp / "many"
        data.mkdir()
        for n in range(600):
            (data / f"f{n}").write_bytes(os.urandom(1024))
        # About 130 MB. A new S3 client per request took 1.7 GB here, and 9.6 GB with fs.open().
        self.assertLess(self.peak_mb(data), 700)

    def test_memory_does_not_grow_with_the_size_of_a_file(self):
        data = self.tmp / "large"
        with open(data, "wb") as stream:
            for _ in range(384):
                stream.write(os.urandom(1 << 20))
        self.assertLess(self.peak_mb(data), 350)  # downloading the parts in parallel buffered the file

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
