"""DVC backup of a file or directory to an S3 remote, shared by rag_host.py and ingest_host.py.

The data is never tracked in place. It is cloned (APFS clonefile) into a repository of its
own under ~/.kubemetal/dvc-backup, so DVC cannot relink, chmod or add files next to the
originals, and ``<name>.dvc`` there describes the last backup that was verified on the remote.
"""

import ctypes
import fcntl
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import time
from pathlib import Path
from urllib.parse import urlsplit

REMOTE_NAME = "seaweedfs"
MARKER = ".kubemetal-backup.json"
# DVC skips these on its own or reads them as its own metadata: copying them would either
# silently drop files from the backup or hide some (.dvcignore).
_SKIP_DIRS = {".dvc", ".git", ".hg"}


class BackupError(Exception):
    def __init__(self, step: str, cause: str):
        super().__init__(f"DVC backup failed at {step}: {cause}")


def get_dvc_bin() -> str:
    """Find dvc next to the current Python, else on PATH."""
    venv_bin = Path(sys.executable).parent / "dvc"
    if venv_bin.is_file():
        return str(venv_bin)
    return shutil.which("dvc") or "dvc"


def backup_root() -> Path:
    return Path.home() / ".kubemetal" / "dvc-backup"


def repo_dir_for(source: Path) -> Path:
    digest = hashlib.sha256(str(source).encode("utf-8")).hexdigest()[:8]
    return backup_root() / f"{source.name}-{digest}"


def _scrub(text: str, secrets) -> str:
    for secret in secrets:
        # Whole tokens only: the default access key "kubemetal" is also part of ~/.kubemetal.
        text = re.sub(rf"(?<![\w./-]){re.escape(secret)}(?![\w/-])", "***", text)
    return text


def _clone(src: str, dst: str) -> str:
    """copytree copy_function: an APFS clone costs no space; fall back to a byte copy."""
    try:
        if ctypes.CDLL(None).clonefile(os.fsencode(src), os.fsencode(dst), 0) == 0:
            return dst
    except AttributeError:
        pass
    return shutil.copy2(src, dst)


def _stage(source: Path, staged: Path):
    """Clone ``source`` to ``staged``; return (files, bytes, skipped relative paths)."""
    skipped = []

    def ignore(directory, names):
        out = []
        for name in names:
            is_dir = os.path.isdir(os.path.join(directory, name))
            if (is_dir and name in _SKIP_DIRS) or (
                not is_dir and (name == ".dvcignore" or name.endswith(".dvc"))
            ):
                out.append(name)
                skipped.append(os.path.relpath(os.path.join(directory, name), source))
        return out

    if source.is_dir():
        shutil.copytree(source, staged, copy_function=_clone, ignore=ignore)
        files = [p for p in staged.rglob("*") if p.is_file()]
    else:
        _clone(str(source), str(staged))
        files = [staged]
    return len(files), sum(p.stat().st_size for p in files), sorted(skipped)


def _remove(path: Path):
    if path.is_dir():
        shutil.rmtree(path)
    elif path.exists():
        path.unlink()


def _dvc_fields(dvc_file: Path) -> dict:
    return dict(re.findall(r"^[\s-]*(md5|size|nfiles):\s*(\S+)\s*$", dvc_file.read_text(), re.M))


def check_remote(repo_dir: Path, remote: str, dvc_file: Path):
    """Return (objects checked, objects that had to be re-uploaded).

    ``dvc push`` and ``dvc status -c`` assume that a directory's files are on the remote
    whenever its ``.dir`` listing is, so "up to date" is not proof. Ask the remote about
    every object, upload what is missing or short from the cache, and ask again.
    """
    from dvc.repo import Repo
    from dvc_data.hashfile.hash_info import HashInfo
    from dvc_data.hashfile.tree import Tree

    with Repo(str(repo_dir)) as repo:
        odb = repo.cloud.get_remote_odb(remote, hash_name="md5")
        cache = repo.cache.local
        oid = _dvc_fields(dvc_file)["md5"]
        oids = [oid]
        if oid.endswith(".dir"):
            # The listing goes last: it is what makes DVC believe the rest is there.
            oids = sorted({h.value for _, _, h in Tree.load(cache, HashInfo("md5", oid))}) + [oid]

        def missing(candidates):
            out = []
            for item in candidates:
                try:
                    size = odb.fs.info(odb.oid_to_path(item))["size"]
                except FileNotFoundError:
                    size = None
                if size != os.path.getsize(cache.oid_to_path(item)):
                    out.append(item)
            return out

        absent = missing(oids)
        for item in absent:
            odb.fs.put_file(cache.oid_to_path(item), odb.oid_to_path(item))
        if absent:
            getattr(odb.fs.fs, "invalidate_cache", lambda: None)()
            still = missing(absent)
            if still:
                raise BackupError("remote verification", f"the remote lacks {len(still)} of {len(oids)} objects")
        return len(oids), len(absent)


def backup(source, remote_url: str, bucket: str, access_key: str, secret_key: str,
           dvc_bin: str = None, verify=None) -> dict:
    """Back up ``source`` and return what was verified, or raise BackupError."""
    source = Path(source).expanduser().resolve()
    dvc_bin = dvc_bin or get_dvc_bin()
    secrets = [s for s in (secret_key, access_key) if s]

    if not source.exists():
        raise BackupError("source check", f"the data path does not exist: {source}")
    url = urlsplit(remote_url)
    if url.username or url.password:
        raise BackupError("remote setup", "the remote URL must not contain credentials")
    repo_dir = repo_dir_for(source)
    if repo_dir.is_relative_to(source):
        raise BackupError("source check", f"{source} contains the backup directory {backup_root()}")

    # Credentials travel in the environment only: never on a command line, never in a config file.
    env = {k: v for k, v in os.environ.items() if k not in ("AWS_SESSION_TOKEN", "AWS_PROFILE")}
    env["AWS_ACCESS_KEY_ID"] = access_key
    env["AWS_SECRET_ACCESS_KEY"] = secret_key

    def dvc(step, *args):
        try:
            res = subprocess.run([dvc_bin, *args], cwd=repo_dir, env=env, capture_output=True, text=True)
        except OSError as e:
            raise BackupError(step, f"cannot run {dvc_bin}: {e}")
        if res.returncode != 0:
            output = (res.stderr.strip() or res.stdout.strip() or "no output")[-2000:]
            raise BackupError(step, f"exit code {res.returncode}: {_scrub(output, secrets)}")
        return res.stdout + res.stderr

    name = source.name
    step = "preparing the backup directory"
    lock = None
    staged = dvc_file = None
    previous = None
    verified = False
    try:
        repo_dir.mkdir(parents=True, exist_ok=True)
        lock = open(repo_dir / ".lock", "a")
        fcntl.flock(lock, fcntl.LOCK_EX)

        step = "copying the data"
        staged = repo_dir / name
        _remove(staged)
        files, size, skipped = _stage(source, staged)
        if files == 0:
            raise BackupError(step, f"there are no files to back up in {source}")

        if not (repo_dir / ".dvc" / "config").is_file():
            dvc("dvc init", "init", "--no-scm", "-f")
        dvc("dvc remote add", "remote", "add", "-f", "-d", REMOTE_NAME, f"s3://{bucket}")
        dvc("dvc remote modify", "remote", "modify", REMOTE_NAME, "endpointurl", remote_url)
        dvc("dvc remote modify", "remote", "modify", REMOTE_NAME, "use_ssl",
            "true" if url.scheme == "https" else "false")

        step = "dvc add"
        dvc_file = repo_dir / f"{name}.dvc"
        previous = dvc_file.read_bytes() if dvc_file.is_file() else None
        dvc(step, "add", name)
        fields = _dvc_fields(dvc_file)
        tracked = (int(fields.get("nfiles", 1)), int(fields.get("size", -1)))
        if "md5" not in fields or tracked != (files, size):
            raise BackupError(step, f"DVC tracked {tracked[0]} files/{tracked[1]} bytes of {files}/{size}")

        step = "dvc push"
        output = dvc(step, "push", "-r", REMOTE_NAME, dvc_file.name)
        pushed = re.search(r"(\d+) files? pushed", output)
        if not pushed and "Everything is up to date" not in output:
            raise BackupError(step, f"unexpected output: {_scrub(output.strip()[-500:], secrets)}")
        uploaded = int(pushed.group(1)) if pushed else 0

        step = "remote verification"
        os.environ.update({k: env[k] for k in ("AWS_ACCESS_KEY_ID", "AWS_SECRET_ACCESS_KEY")})
        _, repaired = (verify or check_remote)(repo_dir, REMOTE_NAME, dvc_file)
        verified = True

        step = "recording the backup"
        result = {
            "source": str(source), "repo_dir": str(repo_dir), "s3_uri": f"s3://{bucket}",
            "remote_url": remote_url, "files": files, "bytes": size,
            "uploaded": uploaded + repaired, "skipped": skipped,
            "verified_at": time.strftime("%Y-%m-%dT%H:%M:%S%z"),
        }
        tmp = repo_dir / f"{MARKER}.tmp"
        tmp.write_text(json.dumps(result, ensure_ascii=False), encoding="utf-8")
        os.replace(tmp, repo_dir / MARKER)
        return result
    except BackupError:
        raise
    except Exception as e:
        raise BackupError(step, _scrub(f"{type(e).__name__}: {e}", secrets))
    finally:
        # <name>.dvc must keep describing a backup that exists on the remote.
        if dvc_file is not None and not verified:
            if previous is not None:
                dvc_file.write_bytes(previous)
            else:
                _remove(dvc_file)
        if staged is not None:
            shutil.rmtree(staged, ignore_errors=True) if staged.is_dir() else staged.unlink(missing_ok=True)
        if lock is not None:
            lock.close()


def describe(result: dict) -> str:
    head = (f"DVC backup uploaded {result['uploaded']} objects" if result["uploaded"]
            else "DVC backup had nothing new to upload")
    text = (f"{head}; verified on the remote: {result['files']} files, {result['bytes']} bytes "
            f"of {result['source']} -> {result['s3_uri']} ({result['remote_url']}). "
            f"Restore from: {result['repo_dir']}")
    skipped = result["skipped"]
    if skipped:
        shown = ", ".join(skipped[:5]) + (f" and {len(skipped) - 5} more" if len(skipped) > 5 else "")
        text += f". Not included (DVC/Git metadata): {shown}"
    if ".dvc" in skipped:
        text += (". The older .dvc folder in the data directory was left as it is; "
                 "its config may hold the S3 secret in plain text")
    return text
