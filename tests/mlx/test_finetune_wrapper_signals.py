"""Stop signals against the real wrapper process (no MLX): the temp dir goes away and the
wait status stays what the default action gave before the handler existed.

The trainer is a stand-in `mlx_vlm.train` module on PYTHONPATH that writes progress
records until it is signalled. Each case starts the wrapper as its own process-group
leader and signals the group, as the app does (D17).
"""
import json
import os
import selectors
import signal
import socket
import subprocess
import sys
import tempfile
import textwrap
import time
import unittest
from pathlib import Path

WRAPPER = Path(__file__).resolve().parents[2] / "scripts" / "mlx" / "finetune_wrapper.py"

FAKE_TRAIN = textwrap.dedent('''
    """Stand-in for mlx_vlm.train: accepts --progress-file and writes one record per tick."""
    import json, sys, time
    argv = sys.argv
    progress = argv[argv.index("--progress-file") + 1]
    iters = int(argv[argv.index("--iters") + 1])
    with open(progress, "a") as f:
        for i in range(1, iters + 1):
            f.write(json.dumps({"event": "train", "iteration": i, "train_loss": 1.0 / i}) + "\\n")
            f.flush()
            time.sleep(0.05)
        f.write(json.dumps({"event": "end", "iteration": iters}) + "\\n")
''')


def closed_port() -> int:
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


class WrapperSignalTests(unittest.TestCase):
    def setUp(self):
        self.base = Path(tempfile.mkdtemp(prefix="wrapper-signal-test-"))
        self.tmp = self.base / "tmp"
        self.tmp.mkdir()
        pkg = self.base / "lib" / "mlx_vlm"
        pkg.mkdir(parents=True)
        (pkg / "__init__.py").write_text("")
        (pkg / "train.py").write_text(FAKE_TRAIN)
        (self.base / "out").mkdir()
        (self.base / "data").mkdir()
        self.proc = None

    def tearDown(self):
        if self.proc is not None and self.proc.poll() is None:
            os.killpg(self.proc.pid, signal.SIGKILL)
            self.proc.wait()
        subprocess.run(["rm", "-rf", str(self.base)], check=False)

    def start(self, iters):
        env = dict(os.environ, TMPDIR=str(self.tmp), PYTHONPATH=str(self.base / "lib"))
        self.proc = subprocess.Popen(
            [sys.executable, "-u", str(WRAPPER), "--model", "m", "--data", str(self.base / "data"),
             "--iters", str(iters), "--batch-size", "1", "--learning-rate", "0.0001",
             "--adapter-name", "a", "--runtime", "mlx-vlm",
             "--mlflow-uri", f"http://127.0.0.1:{closed_port()}",
             "--output-dir", str(self.base / "out")],
            stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, env=env, process_group=0)
        self.selector = selectors.DefaultSelector()
        self.selector.register(self.proc.stdout, selectors.EVENT_READ)

    def next_event(self, timeout=20.0):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            if self.selector.select(deadline - time.monotonic()):
                line = self.proc.stdout.readline()
                if not line:
                    self.fail("wrapper closed stdout before the expected event")
                return json.loads(line)
        self.fail("no event from the wrapper in time")

    def wait_for_progress(self):
        while self.next_event()["type"] != "progress":
            pass
        self.assertEqual(len(self.temp_dirs()), 1, "the wrapper's private dir exists while training")

    def temp_dirs(self):
        return sorted(self.tmp.glob("kubemetal-vlm-train-*"))

    def assert_stopped_by(self, signum):
        self.assertEqual(self.proc.wait(timeout=10), -signum, "same wait status as the default action")
        self.assertEqual(self.temp_dirs(), [], "temp dir removed on stop")
        self.assertEqual(list((self.base / "out").iterdir()), [])
        # The trainer got the same group signal; nothing of the group remains.
        with self.assertRaises(ProcessLookupError):
            os.killpg(self.proc.pid, 0)

    def test_sigterm_to_the_group_removes_the_temp_dir_and_dies_by_sigterm(self):
        self.start(iters=10_000)
        self.wait_for_progress()
        os.killpg(self.proc.pid, signal.SIGTERM)
        self.assert_stopped_by(signal.SIGTERM)

    def test_sigint_is_handled_the_same_way(self):
        self.start(iters=10_000)
        self.wait_for_progress()
        os.killpg(self.proc.pid, signal.SIGINT)
        self.assert_stopped_by(signal.SIGINT)

    def test_sigterm_to_the_wrapper_alone_also_stops_the_trainer(self):
        self.start(iters=10_000)
        self.wait_for_progress()
        os.kill(self.proc.pid, signal.SIGTERM)
        self.assert_stopped_by(signal.SIGTERM)

    def test_stop_while_paused_completes_once_the_group_is_continued(self):
        # The app's stop: SIGTERM to the group, then SIGCONT (terminate_pid).
        self.start(iters=10_000)
        self.wait_for_progress()
        os.killpg(self.proc.pid, signal.SIGSTOP)
        os.killpg(self.proc.pid, signal.SIGTERM)
        os.killpg(self.proc.pid, signal.SIGCONT)
        self.assert_stopped_by(signal.SIGTERM)

    def test_pause_and_resume_still_run_to_completion(self):
        self.start(iters=20)
        self.wait_for_progress()
        os.killpg(self.proc.pid, signal.SIGSTOP)
        os.killpg(self.proc.pid, signal.SIGCONT)
        events = []
        while not events or events[-1]["type"] not in ("done", "error"):
            events.append(self.next_event())
        self.assertEqual(events[-1]["type"], "done")
        self.assertEqual(self.proc.wait(timeout=10), 0)
        self.assertEqual(self.temp_dirs(), [])


if __name__ == "__main__":
    unittest.main()
