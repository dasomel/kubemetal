"""#345 (D66): `evaluate_flow` evaluates the served model or fails. CI has no prefect, so a
stand-in module is installed before host_runner is imported; ps, lsof and lm_eval are faked."""

import importlib.util
import json
import logging
import subprocess
import sys
import types
import unittest
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]


def _load_host_runner():
    fake = types.ModuleType("prefect")
    fake.flow = lambda **_kwargs: lambda fn: fn
    fake.get_run_logger = lambda: logging.getLogger("fake-prefect")
    fake.serve = lambda *_deployments: None
    spec = importlib.util.spec_from_file_location(
        "host_runner_under_test", ROOT / "scripts" / "prefect" / "host_runner.py"
    )
    module = importlib.util.module_from_spec(spec)
    # No bytecode: scripts/prefect/__pycache__ holds a tracked file.
    with mock.patch.dict(sys.modules, {"prefect": fake}), mock.patch.object(
        sys, "dont_write_bytecode", True
    ):
        spec.loader.exec_module(module)
    return module


host_runner = _load_host_runner()

PID = 4242
PORT = 8241
MODEL = "/Users/me/.kubemetal/models/org__model-4bit"
ADAPTER = "/Users/me/.kubemetal/adapters/mine"
STARTED = "Wed Dec 23 01:45:52 2026"


def server_line(model=MODEL, port=PORT, adapter=None, started=STARTED):
    if adapter:
        head = "/venv/Python /app/scripts/mlx/serve_mlx_lm.py --host 127.0.0.1"
        tail = f" --adapter-path {adapter}"
    else:
        head, tail = "/venv/Python -m mlx_lm server --host 127.0.0.1", ""
    return f"{started}     {head} --model {model} --port {port}{tail}\n"


class FakeHost:
    """Stands in for `subprocess.run`: ps, lsof and lm_eval."""

    def __init__(self, ps=None, listening=True, exit_code=0, results=None):
        self.ps = server_line() if ps is None else ps
        self.ps_after = None
        self.listening = listening
        self.address = "127.0.0.1"
        self.exit_code = exit_code
        self.results = (
            {"gsm8k": {"exact_match,strict-match": 0.5}} if results is None else results
        )
        self.lm_eval_argv = None
        self.probes = {}

    def __call__(self, cmd, **kwargs):
        self.probes[Path(cmd[0]).name] = (cmd, kwargs)
        done = lambda code, out="": subprocess.CompletedProcess(cmd, code, out, "")
        if cmd[0].endswith("/ps"):
            line = self.ps
            if self.lm_eval_argv is not None and self.ps_after is not None:
                line = self.ps_after
            return done(0 if line else 1, line)
        if cmd[0].endswith("/lsof"):
            if not self.listening:
                return done(1)
            return done(0, f"p{PID}\nn{self.address}:{PORT}\n")
        self.lm_eval_argv = cmd
        out = Path(cmd[cmd.index("--output_path") + 1]) / "results_1.json"
        out.write_text(json.dumps({"results": self.results}))
        return done(self.exit_code)


class EvaluateFlowTests(unittest.TestCase):
    def setUp(self):
        self.reporter = mock.MagicMock()
        self.reporter.return_value.run_id = "run-1"

    def evaluate(self, host, **overrides):
        params = {
            "model": MODEL,
            "serving_pid": PID,
            "serving_url": f"http://127.0.0.1:{PORT}/v1",
            "limit": 1,
        }
        params.update(overrides)
        with (
            mock.patch.object(host_runner.subprocess, "run", host),
            mock.patch.object(host_runner, "MlflowReporter", self.reporter),
        ):
            return host_runner.evaluate_flow(**params)

    def model_args(self, host):
        return json.loads(host.lm_eval_argv[host.lm_eval_argv.index("--model_args") + 1])

    def logged_params(self):
        return self.reporter.return_value.start_run.call_args[0][1]

    def assert_refused(self, host, pattern, **overrides):
        with self.assertRaisesRegex((RuntimeError, ValueError), pattern):
            self.evaluate(host, **overrides)
        self.assertIsNone(host.lm_eval_argv)
        self.reporter.assert_not_called()

    def test_lm_eval_requests_the_served_path_and_never_asks_for_the_model_list(self):
        host = FakeHost()
        with mock.patch("urllib.request.urlopen", side_effect=AssertionError("/models")):
            result = self.evaluate(host)
        self.assertEqual(self.model_args(host)["model"], MODEL)
        self.assertEqual(
            self.model_args(host)["base_url"], f"http://127.0.0.1:{PORT}/v1/completions"
        )
        self.assertEqual(result["metrics"], {"gsm8k/exact_match/strict-match": 0.5})

    def test_mlflow_params_identify_what_was_evaluated(self):
        self.evaluate(FakeHost())
        params = self.logged_params()
        self.assertEqual(params["model"], MODEL)
        self.assertEqual(params["adapter_path"], "none")
        self.assertEqual(params["serving_pid"], PID)
        self.assertEqual(params["serving_started"], STARTED)

    def test_adapter_is_required_in_the_process_and_recorded(self):
        host = FakeHost(ps=server_line(adapter=ADAPTER))
        self.evaluate(host, adapter_path=ADAPTER)
        self.assertEqual(self.logged_params()["adapter_path"], ADAPTER)

    def test_missing_process_is_refused(self):
        self.assert_refused(FakeHost(ps=""), "not running")

    def test_model_and_serving_pid_have_no_defaults(self):
        for missing in ("model", "serving_pid", "serving_url"):
            params = {"model": MODEL, "serving_pid": PID, "serving_url": "x"}
            del params[missing]
            with self.assertRaises(TypeError):
                host_runner.evaluate_flow(**params)

    def test_another_model_port_or_adapter_is_refused(self):
        for line, overrides in [
            (server_line(model=MODEL + "-other"), {}),
            (server_line(model="/x" + MODEL), {}),
            (server_line(port=PORT + 1), {}),
            (server_line(port=PORT * 10), {}),
            (server_line(adapter=ADAPTER), {}),
            (server_line(), {"adapter_path": ADAPTER}),
            (server_line(adapter=ADAPTER + "-v2"), {"adapter_path": ADAPTER}),
            (server_line(adapter=ADAPTER), {"adapter_path": ADAPTER + "-v2"}),
            (f"{STARTED} /bin/sleep --model {MODEL} --port {PORT}\n", {}),
        ]:
            with self.subTest(line=line, overrides=overrides):
                self.assert_refused(FakeHost(ps=line), "does not match|not an MLX", **overrides)

    def test_a_process_not_listening_on_the_port_is_refused(self):
        self.assert_refused(FakeHost(listening=False), "not listening")

        exposed = FakeHost()
        exposed.address = "*"
        self.assert_refused(exposed, "not listening")

    def test_a_plain_server_with_an_adapter_flag_is_refused(self):
        # #344: `-m mlx_lm server --adapter-path` answers with the base model.
        line = server_line().rstrip("\n") + f" --adapter-path {ADAPTER}\n"
        self.assert_refused(FakeHost(ps=line), "adapter does not match", adapter_path=ADAPTER)

    def test_probes_ask_for_exactly_this_process_in_full(self):
        host = FakeHost()
        self.evaluate(host)
        ps, options = host.probes["ps"]
        self.assertEqual(ps[1:], ["-ww", "-p", str(PID), "-o", "lstart=,command="])
        # Under the C locale ps escapes non-ASCII paths; a strict decode error quotes argv.
        self.assertEqual(options["env"]["LC_ALL"], "en_US.UTF-8")
        self.assertEqual((options["encoding"], options["errors"]), ("utf-8", "replace"))
        lsof, _ = host.probes["lsof"]
        # Without -a, lsof ORs its filters and any listener on the port would do.
        self.assertIn("-a", lsof)
        self.assertEqual(lsof[lsof.index("-p") + 1], str(PID))
        self.assertIn(f"-iTCP:{PORT}", lsof)
        self.assertIn("-sTCP:LISTEN", lsof)

    def test_a_failed_or_empty_lm_eval_run_records_nothing(self):
        for host, reason in (
            (FakeHost(exit_code=1), "exited with 1"),
            (FakeHost(results={}), "no metrics"),
            (FakeHost(results={"gsm8k": {"alias": "gsm8k"}}), "no metrics"),
        ):
            with self.subTest(reason=reason, results=host.results):
                with self.assertRaisesRegex(RuntimeError, reason):
                    self.evaluate(host)
                self.reporter.assert_not_called()

    def test_a_url_that_is_not_the_local_server_is_refused(self):
        self.assert_refused(FakeHost(), "serving_url", serving_url="http://10.0.0.1:8241/v1")

    def test_a_process_changed_mid_run_records_nothing(self):
        for after in (
            "",
            server_line(started="Wed Dec 23 01:50:00 2026"),
            server_line(model=MODEL + "-other"),
        ):
            with self.subTest(after=after):
                host = FakeHost()
                host.ps_after = after
                with self.assertRaises(RuntimeError):
                    self.evaluate(host)
                self.assertIsNotNone(host.lm_eval_argv)
                self.reporter.assert_not_called()

    def test_the_observed_command_line_never_reaches_errors_or_logs(self):
        # serving_pid can be set from the Prefect UI, so ps may show any process's argv.
        secret = "sk-SECRET-token"
        other = f"{STARTED} /usr/bin/thing --api-key {secret}\n"
        leaky = server_line().rstrip("\n") + f" --api-key {secret}\n"
        cases = [
            (other, None, "not an MLX server"),
            (server_line(port=PORT + 1, model=secret), None, "port does not match"),
            (server_line(model=secret), None, "model does not match"),
            (server_line(adapter=secret), None, "adapter does not match"),
            (leaky, None, "port does not match"),
            (server_line(), other, "not an MLX server"),
            (server_line(), server_line(started=secret.ljust(24)), "changed during"),
        ]
        for before, after, reason in cases:
            with self.subTest(before=before, after=after):
                host = FakeHost(ps=before)
                host.ps_after = after
                records = []
                handler = logging.Handler()
                handler.emit = lambda record: records.append(record.getMessage())
                logger = logging.getLogger("fake-prefect")
                logger.addHandler(handler)
                logger.setLevel(logging.INFO)
                try:
                    with self.assertRaisesRegex(RuntimeError, reason) as caught:
                        self.evaluate(host)
                finally:
                    logger.removeHandler(handler)
                self.assertNotIn(secret, str(caught.exception))
                self.assertNotIn(secret, "\n".join(records))
                self.reporter.assert_not_called()

    def test_paths_with_spaces_commas_and_equals_reach_lm_eval_unchanged(self):
        model = "/Users/me/My Models/a,b=c"
        adapter = "/Users/me/My Adapters/d,e=f"
        host = FakeHost(ps=server_line(model=model, adapter=adapter))
        self.evaluate(host, model=model, adapter_path=adapter)
        self.assertEqual(self.model_args(host)["model"], model)
        self.assertIsInstance(self.model_args(host)["num_concurrent"], int)


if __name__ == "__main__":
    unittest.main()
