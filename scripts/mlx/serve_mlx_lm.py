"""`mlx_lm server` with `--adapter-path` applied to requests that name the model (D65, #344).

Upstream `ModelProvider.load` files the CLI adapter under "default_model" only: mlx-lm
0.31.3 then loses it for every request, 0.32.2 for requests whose `model` is the `--model`
path. Both answer with the base model and report nothing. Takes the same flags as
`mlx_lm server`. Remove once upstream applies the adapter to path requests.
"""

import inspect
import os


def _refuse(reason):
    raise SystemExit(
        f"KubeMetal: {reason}. This mlx-lm version cannot be shown to apply the adapter. "
        "Refusing to serve."
    )


def _same_model(requested, served):
    """`/v1/models` reports the resolved path, so a symlinked `--model` has two spellings."""
    if requested == served:
        return True
    try:
        return os.path.samefile(requested, served)
    except (OSError, TypeError, ValueError):  # not two existing paths, e.g. a repo id
        return False


def install(server):
    """Wrap `server.ModelProvider`, exiting if it lacks the shape the wrapper relies on."""
    provider = getattr(server, "ModelProvider", None)
    if not callable(getattr(server, "main", None)):
        _refuse("mlx_lm.server.main is missing")
    load = getattr(provider, "load", None)
    if not callable(load) or list(inspect.signature(load).parameters)[:4] != [
        "self",
        "model_path",
        "adapter_path",
        "draft_model_path",
    ]:
        _refuse("ModelProvider.load is missing or has another signature")
    generate = getattr(getattr(server, "ResponseGenerator", None), "_generate", None)
    names = getattr(getattr(generate, "__code__", None), "co_names", ())
    if not {"model_provider", "load"} <= set(names):
        _refuse("the generation thread no longer loads through ModelProvider.load")
    init = provider.__init__

    def checked_init(self, *args, **kwargs):
        init(self, *args, **kwargs)
        cli = getattr(self, "cli_args", None)
        if not (
            hasattr(cli, "model")
            and hasattr(cli, "adapter_path")
            and isinstance(getattr(self, "_model_map", None), dict)
            and hasattr(self, "model_key")
        ):
            _refuse("ModelProvider lacks cli_args, _model_map or model_key")

    def load_with_cli_adapter(
        self, model_path, adapter_path=None, draft_model_path=None
    ):
        cli = self.cli_args
        use_cli = (
            cli.adapter_path is not None
            and adapter_path is None
            and _same_model(self._model_map.get(model_path, model_path), cli.model)
        )
        if use_cli:
            adapter_path = cli.adapter_path
        result = load(self, model_path, adapter_path, draft_model_path)
        # The default load runs on the generation thread, so this surfaces to the app
        # as that thread's traceback (GenerationThreadWatch).
        if use_cli and (self.model_key or (None, None))[1] != cli.adapter_path:
            raise RuntimeError(
                "KubeMetal: mlx-lm loaded the model without the adapter "
                f"{cli.adapter_path}"
            )
        return result

    provider.__init__ = checked_init
    provider.load = load_with_cli_adapter


def main():
    from mlx_lm import server

    install(server)
    server.main()


if __name__ == "__main__":
    main()
