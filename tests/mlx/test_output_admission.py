import io
import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import Mock, patch

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "scripts/mlx"))
import finetune_wrapper

WRAPPER = Path(finetune_wrapper.__file__)
# Real Python entrypoint with both external boundaries stubbed, including mutations
# that bypass admission. No MLX import, training, HTTP, or real HOME writes.
BOOTSTRAP = """
import io, sys
from unittest.mock import Mock
sys.path.insert(0, sys.argv.pop(1))
import finetune_wrapper as wrapper
wrapper.MlflowReporter = Mock()
wrapper.subprocess.Popen = Mock(return_value=Mock(
    stdout=io.StringIO(''), stderr=io.StringIO(''), returncode=0))
sys.exit(wrapper.main())
"""
ARGS = ["--model", "stub", "--data", "stub", "--iters", "1", "--batch-size", "1",
        "--learning-rate", "0.001", "--adapter-name", "unused"]


class OutputAdmissionTests(unittest.TestCase):
    def test_output_dir_is_required(self):
        with tempfile.TemporaryDirectory() as temp:
            result = subprocess.run([sys.executable, str(WRAPPER), *ARGS], cwd=temp,
                                    capture_output=True, text=True)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("--output-dir", result.stderr)
            self.assertIn("the following arguments are required: --output-dir", result.stderr)
            self.assertEqual(list(Path(temp).iterdir()), [])
            self.assertEqual(result.stdout, "")

    def test_legacy_direct_output_flag_is_rejected(self):
        # D47: the direct-write bypass is gone; an old caller must fail at argparse.
        with tempfile.TemporaryDirectory() as temp:
            out = Path(temp) / "out"
            out.mkdir()
            env = {**os.environ, "HOME": temp}
            result = subprocess.run([sys.executable, str(WRAPPER), *ARGS, "--output-dir", str(out),
                                     "--legacy-direct-output"], cwd=temp, env=env,
                                    capture_output=True, text=True)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("unrecognized arguments", result.stderr)
            self.assertEqual(result.stdout, "")
            self.assertEqual([p.name for p in Path(temp).iterdir()], ["out"])
            self.assertEqual(list(out.iterdir()), [])

    def test_invalid_output_emits_error_without_any_write(self):
        for kind in ["missing", "file", "symlink", "symlink-slash", "nonempty"]:
            with self.subTest(kind=kind), tempfile.TemporaryDirectory() as temp:
                root = Path(temp)
                out = root / "out"
                if kind == "file":
                    out.write_bytes(b"keep")
                elif kind.startswith("symlink"):
                    target = root / "target"
                    target.mkdir()
                    out.symlink_to(target, target_is_directory=True)
                elif kind == "nonempty":
                    out.mkdir()
                    (out / "sentinel").write_bytes(b"keep")
                def snapshot():
                    return {str(p.relative_to(root)): (p.lstat().st_mode, p.lstat().st_mtime_ns,
                            p.read_bytes() if p.is_file() else None)
                            for p in root.rglob("*")}
                before = snapshot()
                result = subprocess.run([sys.executable, "-c", BOOTSTRAP, str(WRAPPER.parent), *ARGS,
                                         "--output-dir", str(out) + ("/" if kind == "symlink-slash" else "")],
                                        cwd=temp, capture_output=True, text=True, timeout=10)
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual([e["type"] for e in map(json.loads, result.stdout.splitlines())], ["error"])
                self.assertEqual(snapshot(), before)

    def test_runtime_output_flag_mapping(self):
        for runtime, output_flag in [("mlx-lm", "--adapter-path"), ("mlx-vlm", "--output-path")]:
            with self.subTest(runtime=runtime), tempfile.TemporaryDirectory() as temp:
                out = Path(temp) / "out"
                out.mkdir()
                reporter = Mock()
                child = Mock(stdout=io.StringIO(""), stderr=io.StringIO(""), returncode=0)
                child.poll.return_value = 0
                stdout = io.StringIO()
                with patch.object(sys, "argv", [str(WRAPPER), *ARGS, "--runtime", runtime, "--output-dir", str(out)]), \
                        patch.object(finetune_wrapper, "MlflowReporter", return_value=reporter), \
                        patch.object(finetune_wrapper.subprocess, "Popen", return_value=child) as spawn, \
                        patch.object(finetune_wrapper, "vlm_train_unavailable", return_value=None), \
                        patch.object(sys, "stdout", stdout):
                    self.assertEqual(finetune_wrapper.main(), 0)
                cmd = spawn.call_args.args[0]
                self.assertEqual(cmd[cmd.index(output_flag) + 1], str(out))
                if runtime == "mlx-vlm":
                    self.assertNotIn("--adapter-path", cmd)
                # The stubbed mlx_vlm.train writes no progress file, so the wrapper also warns
                # that no end record arrived; the last event is still the done event.
                self.assertEqual(json.loads(stdout.getvalue().splitlines()[-1]),
                                 {"type": "done", "adapter_path": str(out), "last_loss": None})
                self.assertEqual(list(out.iterdir()), [])

    def test_vlm_training_reports_a_missing_trainer_before_any_run_or_spawn(self):
        # mlx-vlm 0.8.1 replaced mlx_vlm.lora with mlx_vlm.train (measured 2026-11-30). A
        # package without a train.py that offers --progress-file (an mlx-vlm older than 0.8)
        # must produce one clear error, no MLflow run and no child process.
        with tempfile.TemporaryDirectory() as temp:
            package = Path(temp) / "pkg"
            package.mkdir()
            (package / "lora.py").write_text("")
            out = Path(temp) / "out"
            out.mkdir()
            spec = Mock(submodule_search_locations=[str(package)])
            stdout = io.StringIO()
            argv = [str(WRAPPER), *ARGS, "--runtime", "mlx-vlm", "--output-dir", str(out)]
            with patch.object(sys, "argv", argv), patch.object(sys, "stdout", stdout), \
                    patch.object(finetune_wrapper.importlib.util, "find_spec", return_value=spec), \
                    patch.object(finetune_wrapper.importlib.metadata, "version", return_value="0.6.7"), \
                    patch.object(finetune_wrapper, "MlflowReporter") as reporter, \
                    patch.object(finetune_wrapper.subprocess, "Popen") as spawn:
                self.assertEqual(finetune_wrapper.main(), 2)
                event = json.loads(stdout.getvalue())
                self.assertEqual(event["type"], "error")
                self.assertIn("mlx-vlm 0.6.7 has no mlx_vlm.train", event["message"])
                self.assertIn("0.8 or newer", event["message"])
                reporter.assert_not_called()
                spawn.assert_not_called()
                # A train.py without --progress-file is still too old.
                (package / "train.py").write_text("def main(): pass\n")
                self.assertIsNotNone(finetune_wrapper.vlm_train_unavailable())
                (package / "train.py").write_text('parser.add_argument("--progress-file")\n')
                self.assertIsNone(finetune_wrapper.vlm_train_unavailable())
            with patch.object(finetune_wrapper.importlib.util, "find_spec", return_value=None):
                self.assertIn("not installed", finetune_wrapper.vlm_train_unavailable())

if __name__ == "__main__":
    unittest.main()
