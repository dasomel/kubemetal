"""D65 launcher tests. A fake `mlx_lm.server` stands in: CI has no mlx."""

import argparse
import importlib.util
import os
import sys
import tempfile
import types
import unittest
from pathlib import Path
from unittest import mock

SCRIPT = Path(__file__).resolve().parents[2] / "scripts" / "mlx" / "serve_mlx_lm.py"
MODEL = "/models/base"
ADAPTER = "/adapters/mine"
OTHER = "/adapters/other"


def load_launcher():
    spec = importlib.util.spec_from_file_location("serve_mlx_lm", SCRIPT)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def fake_server(order):
    """`order` is the upstream lookup order: "0.31.3" or "0.32.2"."""

    class ModelProvider:
        def __init__(self, cli_args):
            self.cli_args = cli_args
            self.model_key = None
            self._model_map = {"default_model": cli_args.model}
            self._adapter_map = {"default_model": cli_args.adapter_path}
            self.loads = []

        def _load(self, model_path, adapter_path=None, draft_model_path=None):
            self.loads.append(adapter_path)
            self.model_key = (model_path, adapter_path, draft_model_path)

        def load(self, model_path, adapter_path=None, draft_model_path=None):
            if order == "0.32.2":
                adapter_path = self._adapter_map.get(model_path, adapter_path)
                model_path = self._model_map.get(model_path, model_path)
            else:
                model_path = self._model_map.get(model_path, model_path)
                adapter_path = self._adapter_map.get(model_path, adapter_path)
            key = (model_path, adapter_path, draft_model_path)
            if self.model_key != key:
                self._load(*key)
            return "model", "tokenizer"

    class ResponseGenerator:
        def _generate(self):
            self.model_provider.load("default_model")

    return types.SimpleNamespace(
        ModelProvider=ModelProvider,
        ResponseGenerator=ResponseGenerator,
        main=lambda: None,
    )


def provider(order, adapter=ADAPTER):
    server = fake_server(order)
    load_launcher().install(server)
    return server.ModelProvider(argparse.Namespace(model=MODEL, adapter_path=adapter))


def served(p, *request):
    p.load(*request)
    return p.model_key[:2]


class LauncherTest(unittest.TestCase):
    def test_omitted_model_and_exact_path_get_the_cli_adapter(self):
        for order in ("0.31.3", "0.32.2"):
            for name in ("default_model", MODEL):
                with self.subTest(order=order, model=name):
                    self.assertEqual(served(provider(order), name), (MODEL, ADAPTER))

    def test_explicit_adapters_are_preserved_for_the_exact_path(self):
        for order in ("0.31.3", "0.32.2"):
            with self.subTest(order=order):
                self.assertEqual(served(provider(order), MODEL, OTHER), (MODEL, OTHER))

    def test_explicit_adapters_with_omitted_model_keep_upstream_behaviour(self):
        # 0.31.3 honours them; 0.32.2 itself replaces them with the CLI adapter.
        for order, expected in (("0.31.3", OTHER), ("0.32.2", ADAPTER)):
            with self.subTest(order=order):
                p = provider(order)
                self.assertEqual(served(p, "default_model", OTHER), (MODEL, expected))

    def test_another_model_gets_no_adapter(self):
        for order in ("0.31.3", "0.32.2"):
            with self.subTest(order=order):
                self.assertEqual(
                    served(provider(order), "/models/else"), ("/models/else", None)
                )

    def test_other_spellings_of_the_served_path_get_the_adapter(self):
        with tempfile.TemporaryDirectory() as tmp:
            real, link = os.path.join(tmp, "real"), os.path.join(tmp, "link")
            os.mkdir(real)
            os.symlink(real, link)
            for order in ("0.31.3", "0.32.2"):
                for name in (link + "/", os.path.realpath(link)):
                    with self.subTest(order=order, model=name):
                        server = fake_server(order)
                        load_launcher().install(server)
                        p = server.ModelProvider(
                            argparse.Namespace(model=link, adapter_path=ADAPTER)
                        )
                        self.assertEqual(served(p, name), (name, ADAPTER))

    def test_a_request_that_is_not_a_path_never_matches(self):
        # No `--model` at all, and a client-sent NUL byte: neither may raise here.
        for model, name in ((None, "/models/else"), (MODEL, "bad\0name")):
            with self.subTest(model=model):
                server = fake_server("0.32.2")
                load_launcher().install(server)
                p = server.ModelProvider(
                    argparse.Namespace(model=model, adapter_path=ADAPTER)
                )
                self.assertEqual(served(p, name), (name, None))

    def test_load_passes_the_draft_model_and_result_through(self):
        p = provider("0.31.3")
        self.assertEqual(p.load(MODEL, None, "/models/draft"), ("model", "tokenizer"))
        self.assertEqual(p.model_key, (MODEL, ADAPTER, "/models/draft"))

    def test_main_serves_through_the_wrapped_provider(self):
        for order in ("0.31.3", "0.32.2"):
            with self.subTest(order=order):
                server = fake_server(order)
                keys = []

                def upstream_main(server=server, keys=keys):
                    p = server.ModelProvider(
                        argparse.Namespace(model=MODEL, adapter_path=ADAPTER)
                    )
                    keys.append(served(p, MODEL))

                server.main = upstream_main
                package = types.SimpleNamespace(server=server)
                with mock.patch.dict(
                    sys.modules, {"mlx_lm": package, "mlx_lm.server": server}
                ):
                    load_launcher().main()
                self.assertEqual(keys, [(MODEL, ADAPTER)])

    def test_without_a_cli_adapter_nothing_is_added(self):
        for order in ("0.31.3", "0.32.2"):
            for name in ("default_model", MODEL):
                with self.subTest(order=order, model=name):
                    p = provider(order, adapter=None)
                    self.assertEqual(served(p, name), (MODEL, None))

    def test_switching_between_requests_reloads_the_right_adapter(self):
        p = provider("0.31.3")
        for request, expected in (((MODEL, OTHER), OTHER), ((MODEL,), ADAPTER)):
            self.assertEqual(served(p, *request), (MODEL, expected))

    def test_a_load_that_dropped_the_adapter_raises(self):
        server = fake_server("0.31.3")

        def dropping(self, model_path, adapter_path=None, draft_model_path=None):
            self.model_key = (model_path, None, draft_model_path)

        server.ModelProvider._load = dropping
        load_launcher().install(server)
        p = server.ModelProvider(
            argparse.Namespace(model=MODEL, adapter_path=ADAPTER)
        )
        for _ in range(2):  # the cached base model is refused as well
            with self.assertRaisesRegex(RuntimeError, "adapter"):
                p.load("default_model")

    def test_missing_upstream_shape_refuses_to_start(self):
        def no_load(server):
            del server.ModelProvider.load

        def other_signature(server):
            server.ModelProvider.load = lambda self, name: None

        def no_generator(server):
            del server.ResponseGenerator

        def generator_bypasses_load(server):
            server.ResponseGenerator._generate = lambda self: None

        def no_main(server):
            del server.main

        for breaker in (
            no_load,
            other_signature,
            no_generator,
            generator_bypasses_load,
            no_main,
        ):
            with self.subTest(breaker.__name__):
                server = fake_server("0.32.2")
                breaker(server)
                with self.assertRaisesRegex(SystemExit, "Refusing to serve"):
                    load_launcher().install(server)

    def test_missing_provider_state_refuses_to_start(self):
        for attribute in ("cli_args", "_model_map", "model_key"):
            with self.subTest(attribute):
                server = fake_server("0.32.2")
                init = server.ModelProvider.__init__

                def stripped(self, cli_args, _init=init, _name=attribute):
                    _init(self, cli_args)
                    delattr(self, _name)

                server.ModelProvider.__init__ = stripped
                load_launcher().install(server)
                with self.assertRaisesRegex(SystemExit, "Refusing to serve"):
                    server.ModelProvider(
                        argparse.Namespace(model=MODEL, adapter_path=ADAPTER)
                    )


if __name__ == "__main__":
    unittest.main()
