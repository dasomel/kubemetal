#!/usr/bin/env python3
"""KubeMetal MLX LoRA 파인튜닝 래퍼 (mlx-lm | mlx-vlm, D29).

mlx-lm: `python -m mlx_lm lora --train ...`를 서브프로세스로 실행하며 stdout의
"Iter N: Train loss X, ..." 라인을 파싱한다.
mlx-vlm: `python -m mlx_vlm.train ...`(mlx-vlm 0.8+, `mlx_vlm.lora`는 0.8.1에서 제거됨)을
실행하고, 학습기가 `--progress-file`에 쓰는 JSON 라인(`{"event": "train", "iteration": N,
"train_loss": X, ...}`)을 읽는다 — tqdm 출력은 파싱하지 않는다.
두 경우 모두 같은 JSON 이벤트(`{"type": "progress", ...}` 등)를 stdout으로 재출력하고
(러스트가 stdout을 읽는다), MLflow REST API(urllib, mlflow 패키지 미설치 가정)로
experiment/run/메트릭을 기록한다. 표준 라이브러리만 사용한다.

mlx_vlm.train 실측(2026-11-30, mlx-vlm 0.8.1 / SmolVLM-256M-Instruct-bf16):
- 출력은 `--output-path <dir>` → `<dir>/adapters.safetensors` + `adapter_config.json`.
  `--adapter-path`는 여전히 **재개(resume) 입력**(`--resume-adapter-file`의 별칭)이다.
- 데이터: `--data <dir>`는 `<split>.jsonl`(train 필수, valid/validation은 있으면 검증에
  사용) 로컬 폴더다. `--dataset`은 이제 Hugging Face dataset id 전용이다. 이미지 상대경로는
  데이터 폴더 기준으로 해석된다.
- `--steps-per-save`(기본 100)마다 `000NNNN_adapters.safetensors` 사본을 남긴다. VLM은
  재개를 지원하지 않으므로(D49) 래퍼가 iters+1로 넘겨 사본을 만들지 않는다.
- adapter_config.json에는 여전히 `model` 키가 없다 — 서빙 시 베이스 모델을 명시해야 한다.

MLflow 접근 실패는 학습을 막지 않고 "warning" 이벤트만 내보낸다. MLflow REST 클라이언트
자체는 `mlflow_reporter.py`(Phase 4b에서 `host_runner.py`의 evaluate_flow와 공유하도록
분리)의 `MlflowReporter`를 재사용한다.
"""
import argparse
import importlib.metadata
import importlib.util
import json
import math
import os
import re
import shutil
import signal
import stat
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from typing import Optional

from mlflow_reporter import MlflowReporter

# mlx-lm stdout 실측 라인(--steps-per-report 1):
#   "Iter 1: Train loss 4.650, Learning Rate 1.000e-05, ..."
# (mlx-vlm 0.6.7의 mlx_vlm.lora도 같은 포맷에 ANSI 색을 입혔다 — 0.8.1의 mlx_vlm.train은
# 이 라인을 내지 않으므로 VLM 진행은 progress 파일에서 읽는다.)
ITER_RE = re.compile(r"^Iter (\d+): Train loss ([0-9.eE+\-]+)")
CHECKPOINT_RE = re.compile(r"^Iter (\d+): Saved adapter weights to ")
ANSI_RE = re.compile(r"\x1b\[[0-9;]*m")


def strip_ansi(text: str) -> str:
    return ANSI_RE.sub("", text)

EXPERIMENT_NAME = "kubemetal-finetune"


def parse_args() -> argparse.Namespace:
    p = argparse.ArgumentParser(description="KubeMetal MLX LoRA 파인튜닝 래퍼")
    p.add_argument("--model", required=True)
    p.add_argument("--data", required=True)
    p.add_argument("--iters", type=int, required=True)
    p.add_argument("--batch-size", type=int, required=True)
    p.add_argument("--learning-rate", type=float, required=True)
    p.add_argument("--adapter-name", required=True)
    # D45/D47: the Rust staging lifecycle is the only output path; no direct-write mode.
    p.add_argument("--output-dir", required=True)
    p.add_argument("--runtime", choices=["mlx-lm", "mlx-vlm"], default="mlx-lm")
    # 기본값은 앱 없이 단독 실행할 때만 쓰인다 — 앱은 실제 배정된 포트를 명시로 넘긴다.
    # `localhost`가 아니라 `127.0.0.1`이다(D1): macOS에서 localhost는 ::1로도 풀려
    # 와일드카드로 바인딩한 남의 프로세스와 만난다(mistakes-log 2026-07-21).
    p.add_argument("--mlflow-uri", default="http://127.0.0.1:5001")
    p.add_argument("--train-vision", action="store_true")
    p.add_argument("--save-every", type=int, default=100)
    p.add_argument("--resume-adapter-file")
    return p.parse_args()


def vlm_train_unavailable() -> Optional[str]:
    """Why `python -m mlx_vlm.train --progress-file` cannot run in this venv, or None.

    Measured 2026-11-30 on mlx-vlm 0.8.1: the trainer is `mlx_vlm.train` (`mlx_vlm.lora` is
    gone) and it writes structured progress to `--progress-file`. An older mlx-vlm that has
    no such trainer is refused here, before an MLflow run is opened, instead of failing
    later with a bare `No module named ...`. Only `mlx_vlm.train` is supported — the
    `mlx_vlm.lora` contract (0.6.7) is not kept alive next to it. The source is read as
    text; `find_spec` on the top-level name does not import the package.
    """
    spec = importlib.util.find_spec("mlx_vlm")
    if spec is None:
        return "mlx-vlm is not installed in the MLX environment"
    for location in spec.submodule_search_locations or []:
        try:
            source = (Path(location) / "train.py").read_text(encoding="utf-8")
        except OSError:
            continue
        if "--progress-file" in source:
            return None
    try:
        version = importlib.metadata.version("mlx-vlm")
    except importlib.metadata.PackageNotFoundError:
        version = "unknown"
    return (
        f"mlx-vlm {version} has no mlx_vlm.train with --progress-file; VLM fine-tuning needs "
        "mlx-vlm 0.8 or newer. Upgrade or rebuild the MLX environment. Text fine-tuning "
        "(mlx-lm) and VLM serving are not affected."
    )


def vlm_train_command(args: argparse.Namespace, adapter_path: Path, progress_file: Path) -> list:
    """argv for `mlx_vlm.train` (mlx-vlm 0.8.1 flag names, checked against its parser)."""
    cmd = [
        sys.executable,
        "-u",
        "-m",
        "mlx_vlm.train",
        "--model", args.model,
        # 0.8.1: --data is a local folder of <split>.jsonl; --dataset is a Hub id only.
        "--data", args.data,
        "--iters", str(args.iters),
        "--batch-size", str(args.batch_size),
        "--learning-rate", str(args.learning_rate),
        # --adapter-path is resume input in mlx_vlm. Output is --output-path.
        "--output-path", str(adapter_path),
        "--steps-per-report", "1",
        # No numbered checkpoint copies: VLM resume is unsupported (D49), so they would
        # only multiply the adapter's size in the staged output.
        "--steps-per-save", str(args.iters + 1),
        "--progress-file", str(progress_file),
    ]
    if args.train_vision:
        cmd.append("--train-vision")
    return cmd


class ProgressFileReader:
    """Incrementally reads complete JSON lines that mlx_vlm.train appends to its progress file."""

    def __init__(self, path: Path):
        self.path = path
        self.offset = 0
        self.pending = b""

    def read_new(self) -> list:
        try:
            with open(self.path, "rb") as file:
                file.seek(self.offset)
                chunk = file.read()
        except FileNotFoundError:
            return []
        self.offset += len(chunk)
        data = self.pending + chunk
        *lines, self.pending = data.split(b"\n")
        records = []
        for line in lines:
            try:
                record = json.loads(line)
            except ValueError:
                continue
            if isinstance(record, dict):
                records.append(record)
        return records


def finite_number(value) -> Optional[float]:
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        return None
    return float(value) if math.isfinite(value) else None


TQDM_LINE_RE = re.compile(r"^Training:\s")

# Stop = SIGTERM to the training process group (D17); SIGINT is a terminal Ctrl-C.
TERMINATION_SIGNALS = (signal.SIGTERM, signal.SIGINT)
# Upper bound on waiting for the trainer after forwarding the stop signal. The app
# re-checks the group 1 s after SIGTERM and SIGKILLs a verified survivor, so this only
# matters when a signal reached the wrapper alone; a trainer on the default action
# exits in milliseconds.
CHILD_STOP_GRACE_SECONDS = 0.5


class Terminated(BaseException):
    """A termination signal arrived; unwinds through `finally` so the temp dir is removed.

    BaseException, like KeyboardInterrupt, so no `except Exception` swallows a stop.
    """

    def __init__(self, signum: int):
        super().__init__(signum)
        self.signum = signum


def _raise_terminated(signum, _frame):
    # Further stop signals during cleanup are ignored; `die_by_signal` restores the
    # default action, and the app's SIGKILL fallback still applies.
    for sig in TERMINATION_SIGNALS:
        signal.signal(sig, signal.SIG_IGN)
    raise Terminated(signum)


def die_by_signal(signum: int) -> None:
    """End the process the way the default action would, after cleanup has run.

    The parent then sees the same wait status as before the handler existed (killed by
    SIGTERM/SIGINT), not an exit code, so nothing that reads the status changes.
    """
    signal.signal(signum, signal.SIG_DFL)
    signal.pthread_sigmask(signal.SIG_UNBLOCK, [signum])
    os.kill(os.getpid(), signum)
    # Not reached; a signal that could not be delivered still must not look like success.
    os._exit(128 + signum)


def stop_child(proc, signum: int) -> None:
    """Forward the stop to the trainer (a no-op when the group signal already ended it)."""
    if proc is None or proc.poll() is not None:
        return
    try:
        proc.send_signal(signum)
        proc.wait(timeout=CHILD_STOP_GRACE_SECONDS)
    except (OSError, subprocess.TimeoutExpired):
        pass


def child_error_tail(stderr_text: str) -> str:
    """Last 4000 chars of the child's stderr without tqdm bar redraws."""
    lines = [strip_ansi(line) for line in re.split(r"[\r\n]", stderr_text)]
    kept = [line for line in lines if line.strip() and not TQDM_LINE_RE.match(line)]
    return "\n".join(kept)[-4000:]


def run_vlm_training(args, adapter_path: Path, reporter, poll_seconds: float = 0.5) -> int:
    """Run mlx_vlm.train and turn its progress-file records into wrapper events.

    The progress file and the child's logs live in a private temp dir, never in the staged
    output dir (Rust refuses anything but regular adapter files there, D45). The child's
    stdout/stderr go to files, not pipes: tqdm redraws on stderr every report and an
    unread pipe would block training.

    A stop signal (SIGTERM/SIGINT) raises `Terminated` here so the temp dir is removed
    before the process dies by that signal (`die_by_signal` in `__main__`). The default
    action would skip `finally` and leave `$TMPDIR/kubemetal-vlm-train-*` behind. A handled
    SIGTERM is held while the process is SIGSTOPped (paused), unlike the default action,
    so the app follows its group SIGTERM with SIGCONT (`terminate_pid`).
    """
    previous = {sig: signal.signal(sig, _raise_terminated) for sig in TERMINATION_SIGNALS}
    work: Optional[Path] = None
    proc = None
    try:
        work = Path(tempfile.mkdtemp(prefix="kubemetal-vlm-train-"))
        progress_file = work / "progress.jsonl"
        reader = ProgressFileReader(progress_file)
        last_loss: Optional[float] = None
        ended = False

        def drain() -> None:
            nonlocal last_loss, ended
            for record in reader.read_new():
                event = record.get("event")
                if event == "train":
                    iteration = record.get("iteration")
                    loss = finite_number(record.get("train_loss"))
                    if isinstance(iteration, int) and loss is not None:
                        last_loss = loss
                        emit({"type": "progress", "iter": iteration, "train_loss": loss})
                        reporter.log_metric("train_loss", loss, step=iteration)
                elif event == "validation":
                    iteration = record.get("iteration")
                    loss = finite_number(record.get("val_loss"))
                    if isinstance(iteration, int) and loss is not None:
                        reporter.log_metric("val_loss", loss, step=iteration)
                elif event == "end":
                    ended = True

        with open(work / "stdout.log", "wb") as out, open(work / "stderr.log", "wb") as err:
            proc = subprocess.Popen(vlm_train_command(args, adapter_path, progress_file),
                                    stdout=out, stderr=err)
            while proc.poll() is None:
                drain()
                time.sleep(poll_seconds)
        drain()
        stderr_text = (work / "stderr.log").read_text(encoding="utf-8", errors="replace")

        if proc.returncode != 0:
            reporter.end_run("FAILED")
            message = child_error_tail(stderr_text) or f"mlx_vlm.train exited with {proc.returncode}"
            emit({"type": "error", "message": message})
            return proc.returncode
        if not ended:
            # Exit 0 without the trainer's own end record: say so rather than imply it.
            emit({"type": "warning",
                  "message": "mlx_vlm.train exited 0 but wrote no end record to its progress file"})
        reporter.end_run("FINISHED")
        emit({"type": "done", "adapter_path": str(adapter_path), "last_loss": last_loss})
        return 0
    except Terminated as stop:
        stop_child(proc, stop.signum)
        raise
    finally:
        # A stop arriving during cleanup stays pending until the dir is gone, then takes
        # the restored (default) action.
        signal.pthread_sigmask(signal.SIG_BLOCK, TERMINATION_SIGNALS)
        try:
            if work is not None:
                shutil.rmtree(work, ignore_errors=True)
            for sig, handler in previous.items():
                signal.signal(sig, handler)
        finally:
            signal.pthread_sigmask(signal.SIG_UNBLOCK, TERMINATION_SIGNALS)


def emit(event: dict) -> None:
    """러스트가 읽는 표준 출력 채널로 JSON 한 줄을 내보낸다."""
    print(json.dumps(event), flush=True)


def main() -> int:
    args = parse_args()

    if args.runtime == "mlx-lm" and args.train_vision:
        emit({"type": "error", "message": "--train-vision은 mlx-vlm 런타임 전용입니다"})
        return 2

    if args.save_every < 1 or (args.runtime == "mlx-vlm" and args.resume_adapter_file):
        emit({"type": "error", "message": "Invalid checkpoint interval or unsupported mlx-vlm resume"})
        return 2

    if args.runtime == "mlx-vlm":
        missing = vlm_train_unavailable()
        if missing:
            emit({"type": "error", "message": missing})
            return 2

    adapter_path = Path(args.output_dir)
    try:
        # D45: Rust owns staging creation; no fallback or writes before admission.
        # Rebuilding strips trailing slashes so lstat cannot follow a leaf symlink.
        metadata = adapter_path.lstat()
        if not stat.S_ISDIR(metadata.st_mode) or stat.S_ISLNK(metadata.st_mode):
            raise ValueError("output-dir must be a real directory, not a symlink")
        if any(adapter_path.iterdir()):
            raise ValueError("output-dir must be empty")
    except (OSError, ValueError) as error:
        emit({"type": "error", "message": str(error)})
        return 2

    reporter = MlflowReporter(
        args.mlflow_uri,
        EXPERIMENT_NAME,
        warn=lambda message: emit({"type": "warning", "message": message}),
    )
    experiment_id = reporter.get_or_create_experiment()
    # GitHub #13: run_id를 러스트에 즉시 보고한다 — start_run 내부에서 run 생성 응답을
    # 받는 즉시 콜백으로 emit하여, 후속 log-batch(네트워크 지연/타임아웃 가능성) 도중
    # 프로세스가 시그널로 종료되더라도 러스트가 run_id를 이미 알고 수렴할 수 있게 한다.
    # MLflow가 꺼져 있거나 start_run이 실패하면 run_id가 없으므로 콜백이 불리지 않는다(D22).
    reporter.start_run(
        experiment_id,
        {
            "model": args.model,
            "data": args.data,
            "iters": args.iters,
            "batch_size": args.batch_size,
            "learning_rate": args.learning_rate,
            "adapter_name": args.adapter_name,
            "runtime": args.runtime,
            "train_vision": args.train_vision,
        },
        on_run_started=lambda run_id: emit({"type": "mlflow_run_started", "run_id": run_id}),
    )

    if args.runtime == "mlx-vlm":
        return run_vlm_training(args, adapter_path, reporter)

    cmd = [
        sys.executable,
        "-u",
        "-m",
        "mlx_lm",
        "lora",
        "--model", args.model,
        "--train",
        "--data", args.data,
        "--iters", str(args.iters),
        "--batch-size", str(args.batch_size),
        "--learning-rate", str(args.learning_rate),
        "--adapter-path", str(adapter_path),
        "--steps-per-report", "1",
    ]

    if args.runtime == "mlx-lm":
        cmd.extend(["--save-every", str(args.save_every)])
        if args.resume_adapter_file:
            cmd.extend(["--resume-adapter-file", args.resume_adapter_file])

    proc = subprocess.Popen(
        cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, bufsize=1
    )

    last_loss: Optional[float] = None
    assert proc.stdout is not None
    for line in proc.stdout:
        line = strip_ansi(line.rstrip("\n"))
        if not line:
            continue
        # D49: observe the save-completed line, never infer saving from progress.
        # Cost: version-specific log format; unknown logs yield no recovery claim.
        checkpoint = CHECKPOINT_RE.match(line) if args.runtime == "mlx-lm" else None
        if checkpoint:
            step = int(checkpoint.group(1))
            path = adapter_path / f"{step:07d}_adapters.safetensors"
            if path.is_file() and not path.is_symlink() and path.stat().st_size:
                emit({"type": "checkpoint", "iter": step})
        match = ITER_RE.match(line)
        if match:
            iter_num = int(match.group(1))
            train_loss = float(match.group(2))
            last_loss = train_loss
            emit({"type": "progress", "iter": iter_num, "train_loss": train_loss})
            reporter.log_metric("train_loss", train_loss, step=iter_num)

    proc.wait()
    stderr_text = proc.stderr.read() if proc.stderr else ""

    if proc.returncode != 0:
        reporter.end_run("FAILED")
        message = stderr_text.strip()[-4000:] or f"mlx_lm lora exited with {proc.returncode}"
        emit({"type": "error", "message": message})
        return proc.returncode

    reporter.end_run("FINISHED")
    emit({"type": "done", "adapter_path": str(adapter_path), "last_loss": last_loss})
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except Terminated as stopped:
        sys.stdout.flush()
        die_by_signal(stopped.signum)
