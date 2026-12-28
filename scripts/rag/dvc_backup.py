"""DVC backup of a file or directory to an S3 remote, shared by rag_host.py and ingest_host.py.

The data is never tracked in place. It is cloned (APFS clonefile) into a repository of its
own under ~/.kubemetal/dvc-backup (owner only), so DVC cannot relink, chmod or add files next
to the originals. ``<name>.dvc`` and the record there are written only after the content of
every object on the remote was read back and matched.
"""

import ctypes
import errno
import fcntl
import hashlib
import json
import os
import re
import shutil
import signal
import stat
import subprocess
import sys
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from datetime import datetime
from pathlib import Path
from urllib.parse import urlsplit

REMOTE_NAME = "seaweedfs"
MARKER = ".kubemetal-backup.json"
STAGING = ".km-staging"
# DVC skips these on its own or reads them as its own metadata: copying them would either
# silently drop files from the backup or hide some (.dvcignore).
_SKIP_DIRS = {".dvc", ".git", ".hg"}
_RESERVED = {".dvc", ".dvcignore", ".lock", MARKER, STAGING}
_CHUNK = 1 << 20
_PART = 8 << 20
# Seconds without progress before a step is stopped; there is no limit on the total time.
_DVC_STALL = 600
_TRANSFER_STALL = 120
# Bytes per second. `dvc add` hashes everything before its first cache object appears and says
# nothing meanwhile (measured), so it may be silent for this much longer. md5 does about 600 MB/s
# here; the margin is for a busy or slow machine. CPU time is no sign of life: a lock that is
# retried forever on a full disk uses it too.
_HASH_RATE = 20_000_000


class BackupError(Exception):
    def __init__(self, step: str, cause: str):
        self.step, self.cause = step, cause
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
    """Replace every occurrence, except inside the app's own directory name."""
    pieces = text.split("/.kubemetal")
    for secret in secrets:
        pieces = [piece.replace(secret, "***") for piece in pieces]
    return "/.kubemetal".join(pieces)


def _md5(path, tick=lambda: None) -> str:
    digest = hashlib.md5()
    with open(path, "rb") as stream:
        for chunk in iter(lambda: stream.read(_CHUNK), b""):
            digest.update(chunk)
            tick()
    return digest.hexdigest()


def _end_with(parent: int):
    """End this process when ``parent`` is gone: it holds the credentials, and a silent remote
    would keep it waiting with nobody left to stop it. Also right if the parent is gone already."""
    def watch():
        while os.getppid() == parent:
            time.sleep(1)
        os._exit(1)

    threading.Thread(target=watch, daemon=True).start()


def _real(path) -> str:
    """The on-disk path of what ``path`` opens, links followed."""
    if sys.platform != "darwin":
        return os.path.realpath(path)
    fd = os.open(path, os.O_RDONLY | os.O_NONBLOCK)
    try:
        return _fd_path(fd)
    finally:
        os.close(fd)


def _fd_path(fd) -> str:
    return os.fsdecode(fcntl.fcntl(fd, 50, b"\0" * 1024).split(b"\0", 1)[0])  # F_GETPATH


def _inside(path: str, root: str) -> bool:
    return path == root or path.startswith(root + os.sep)


def _is_metadata(name: str) -> bool:
    return name == ".dvcignore" or name.endswith(".dvc")


def _scan(source: Path):
    """Return ({relative path: (path, identity)}, [(relative path, why it is left out)])."""
    files, skipped = {}, []
    root = _real(source)

    def add(path, rel, info):
        # st_ctime_ns: a rewrite that puts size and mtime back still moves it, a read or clone does not.
        files[rel] = (path, (info.st_ino, info.st_size, info.st_mtime_ns, info.st_ctime_ns))

    if not source.is_dir():
        add(str(source), "", os.stat(source))
        return files, skipped

    def walk(directory, rel, ancestors):
        before = len(files)
        with os.scandir(directory) as entries:
            entries = sorted(entries, key=lambda e: e.name)
        for entry in entries:
            name = f"{rel}{entry.name}"
            path = entry.path
            try:
                info = os.stat(path)
                if entry.is_symlink():
                    if stat.S_ISREG(info.st_mode) or stat.S_ISDIR(info.st_mode):
                        path = _real(path)
                    if not _inside(path, root):
                        skipped.append((name, "link to outside the data folder"))
                        continue
                    parts = Path(path[len(root):]).parts
                    if _SKIP_DIRS.intersection(parts) or _is_metadata(Path(path).name):
                        skipped.append((name, "link to DVC/Git metadata"))
                        continue
            except OSError as e:
                if not entry.is_symlink():
                    raise
                why = "looping link" if e.errno == errno.ELOOP else "broken link"
                skipped.append((name, why))
                continue
            if stat.S_ISDIR(info.st_mode):
                if entry.name in _SKIP_DIRS:
                    skipped.append((name, "DVC/Git metadata"))
                elif (info.st_dev, info.st_ino) in ancestors:
                    skipped.append((name, "looping link"))
                else:
                    walk(path, f"{name}/", ancestors | {(info.st_dev, info.st_ino)})
            elif not stat.S_ISREG(info.st_mode):
                skipped.append((name, "not a regular file"))
            elif _is_metadata(entry.name):
                skipped.append((name, "DVC/Git metadata"))
            else:
                add(path, name, info)
        if rel and len(files) == before:
            skipped.append((rel, "folder without files"))

    info = os.stat(source)
    walk(str(source), "", {(info.st_dev, info.st_ino)})
    return files, skipped


def _copy(path: str, target: Path, root: str):
    """Copy one file without following a link swapped in since the scan."""
    fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    try:
        opened = _fd_path(fd) if sys.platform == "darwin" else os.path.realpath(path)
        if not _inside(opened, root) or not stat.S_ISREG(os.fstat(fd).st_mode):
            raise BackupError("copying the data", f"{path} changed to something outside the data while copying")
        clone = getattr(ctypes.CDLL(None), "fclonefileat", None)
        # An APFS clone costs no space; -2 is AT_FDCWD.
        if clone is None or clone(fd, -2, os.fsencode(target), 0) != 0:
            with os.fdopen(os.dup(fd), "rb") as src, open(target, "wb") as dst:
                shutil.copyfileobj(src, dst, _CHUNK)
    finally:
        os.close(fd)
    _unlock(target, 0o600)  # a clone inherits the Finder lock and the mode


def _stage(source: Path, staged: Path):
    """Copy ``source`` to ``staged``; return ({relative path: md5}, bytes, skipped)."""
    files, skipped = _scan(source)
    root = _real(source)
    manifest, size = {}, 0
    for rel, (path, _) in files.items():
        target = staged / rel if rel else staged
        target.parent.mkdir(parents=True, exist_ok=True)
        try:
            _copy(path, target, root)
        except FileNotFoundError:
            raise BackupError("copying the data", f"{path} disappeared while copying; run the backup again")
        manifest[rel] = _md5(target)
        size += target.stat().st_size
    after = _scan(source)[0]
    changed = sorted(rel or source.name for rel in set(files) | set(after)
                     if files.get(rel, (None, None))[1] != after.get(rel, (None, None))[1])
    if changed:
        raise BackupError("copying the data", f"{len(changed)} files changed while being copied "
                          f"({', '.join(changed[:5])}); a change of metadata such as a tag, attribute or hard "
                          "link counts too. Run the backup again when nothing is writing to the data")
    return manifest, size, skipped


def _unlock(path, mode):
    if hasattr(os, "chflags"):
        os.chflags(path, 0, follow_symlinks=False)
    os.chmod(path, mode)


def _remove(path: Path):
    """Delete something inside the backup directory, whatever flags or modes it carries."""
    if path.is_dir() and not path.is_symlink():
        _unlock(path, 0o700)
        for directory, dirs, names in os.walk(path):
            for name in dirs + names:
                item = os.path.join(directory, name)
                if not os.path.islink(item):
                    _unlock(item, 0o700 if name in dirs else 0o600)
        shutil.rmtree(path)
    else:
        path.unlink(missing_ok=True)


def _owner_only(path: Path):
    for directory, dirs, names in os.walk(path):
        for item in [directory] + [os.path.join(directory, n) for n in names]:
            mode = os.lstat(item).st_mode
            if not stat.S_ISLNK(mode) and stat.S_IMODE(mode) & 0o077:
                os.chmod(item, stat.S_IMODE(mode) & 0o700)


def _dvc_fields(dvc_file: Path) -> dict:
    return dict(re.findall(r"^[\s-]*(md5|size|nfiles):\s*(\S+)\s*$", dvc_file.read_text(), re.M))


def _cache_path(repo_dir: Path, oid: str) -> Path:
    return repo_dir / ".dvc" / "cache" / "files" / "md5" / oid[:2] / oid[2:]


def _drop_damaged_cache(repo_dir: Path, manifest: dict):
    """``dvc add`` keeps an object it already has and may write its bytes back over the copy,
    so remove every damaged one first; it is then made again from the data."""
    cached = [(md5, _cache_path(repo_dir, md5)) for md5 in set(manifest.values())]
    cached += [(path.parent.name + path.name[:-4], path)
               for path in (repo_dir / ".dvc" / "cache").glob("files/md5/*/*.dir")]
    for md5, path in cached:
        if path.is_file() and _md5(path) != md5:
            path.unlink()


def _run(step: str, argv, cwd: Path, env: dict, stall: float, secrets, progress=lambda: None,
         extra: float = 0) -> str:
    """Run a step, stopping it when neither its output nor ``progress()`` moves for
    ``stall`` + ``extra`` s. KUBEMETAL_DVC_STALL_SECONDS replaces ``stall`` only."""
    stall = float(env.get("KUBEMETAL_DVC_STALL_SECONDS", stall)) + extra
    try:
        proc = subprocess.Popen(argv, cwd=cwd, env=env, stdout=subprocess.PIPE,
                                stderr=subprocess.PIPE, start_new_session=True)
    except OSError as e:
        raise BackupError(step, f"cannot run {argv[0]}: {e}")
    output = {proc.stdout: bytearray(), proc.stderr: bytearray()}
    moved = [time.monotonic()]

    def read(pipe):
        for chunk in iter(lambda: pipe.read1(65536), b""):
            output[pipe] += chunk
            moved[0] = time.monotonic()

    readers = [threading.Thread(target=read, args=(pipe,), daemon=True) for pipe in output]
    for reader in readers:
        reader.start()
    seen = progress()
    try:
        while True:
            try:
                proc.wait(timeout=min(2.0, stall / 4))
                break
            except subprocess.TimeoutExpired:
                now = progress()
                if now != seen:
                    seen, moved[0] = now, time.monotonic()
                if time.monotonic() - moved[0] > stall:
                    raise BackupError(step, f"no progress for {stall:.0f} seconds, so the step was stopped")
    finally:
        if proc.poll() is None:
            os.killpg(proc.pid, signal.SIGKILL)
            proc.wait()
        for reader, pipe in zip(readers, output):
            reader.join(timeout=5)
            pipe.close()
    out, err = (output[p].decode("utf-8", "replace") for p in (proc.stdout, proc.stderr))
    if proc.returncode != 0:
        # Scrub before cutting: a cut must not leave part of a secret behind.
        text = _scrub(err.strip() or out.strip() or "no output", secrets)[-2000:]
        raise BackupError(step, f"exit code {proc.returncode}: {text}")
    return out


def check_remote(repo_dir: Path, dvc_file: Path, manifest_file: Path, env: dict, secrets):
    """Upload what the remote lacks and compare the content of every object with its MD5.

    Returns {"objects": n, "uploaded": n, "replaced": n}. Runs in a child process so a remote
    that stops answering can be stopped together with it.
    """
    out = _run("upload and verification",
               [sys.executable, str(Path(__file__).resolve()), str(repo_dir), str(dvc_file), str(manifest_file),
                str(os.getpid())],
               repo_dir, env, _TRANSFER_STALL, secrets)
    result = json.loads(out.strip().splitlines()[-1])
    if "cause" in result:
        raise BackupError(result["step"], _scrub(result["cause"], secrets))
    return result


def _transfer(repo_dir: Path, dvc_file: Path, manifest_file: Path) -> dict:
    """Body of the child process of ``check_remote``. A dot on stdout means progress."""
    from dvc.repo import Repo
    from fsspec.callbacks import Callback

    def dot():
        print(".", flush=True)

    class Dots(Callback):
        def relative_update(self, inc=1):
            dot()

    def checked_cache(oid):
        path = _cache_path(repo_dir, oid)
        if not path.is_file() or _md5(path, dot) != oid.removesuffix(".dir"):
            raise BackupError("cache check", f"the local copy of object {oid} is missing or damaged")
        dot()
        return path

    manifest = json.loads(manifest_file.read_text(encoding="utf-8"))
    oid = _dvc_fields(dvc_file)["md5"]
    if oid.endswith(".dir"):
        listing = json.loads(checked_cache(oid).read_bytes())
        tracked = {item["relpath"]: item["md5"] for item in listing}
    else:
        tracked = {"": oid}
    if tracked != manifest:
        raise BackupError("dvc add", "DVC tracked something else than the copied data")
    paths = {md5: checked_cache(md5) for md5 in set(manifest.values())}
    scratch = manifest_file.parent / "read-back"
    scratch.mkdir(exist_ok=True)

    with Repo(str(repo_dir)) as repo:
        odb = repo.cloud.get_remote_odb(REMOTE_NAME, hash_name="md5")
        fs = odb.fs.fs

        def state(item):
            """None, "missing" or "damaged": read the whole remote object back and hash it."""
            # Through a file, chunk by chunk, so a large object is never held in memory.
            probe = scratch / item
            try:
                fs.get_file(odb.oid_to_path(item), str(probe), callback=Dots(), max_concurrency=1)
                dot()
                return None if _md5(probe, dot) == item.removesuffix(".dir") else "damaged"
            except FileNotFoundError:
                return "missing"
            finally:
                probe.unlink(missing_ok=True)

        def ensure(item, path):
            found = state(item)
            if found:
                fs.put_file(str(path), odb.oid_to_path(item), callback=Dots(), chunksize=_PART,
                            max_concurrency=1)
                fs.invalidate_cache()
                if state(item):
                    raise BackupError("remote verification",
                                      f"object {item} is still missing or different after uploading it")
            return found

        # The first object alone, then the threads. s3fs 2026.4.0 takes a client that has not sent
        # anything for a closed one and builds another, so concurrent first calls kept doing that
        # (measured over 600 files: 9 to 30 clients and more, 225 MB to 1.7 GB). This is the GET
        # that is needed anyway: a request of its own could need rights the backup does not.
        first, *rest = paths.items()
        found = [ensure(*first)]
        with ThreadPoolExecutor(8) as pool:
            found += pool.map(lambda pair: ensure(*pair), rest)
        # The listing goes last: DVC takes it to mean that every file is there.
        if oid.endswith(".dir"):
            found.append(ensure(oid, checked_cache(oid)))
    return {"objects": len(found), "uploaded": sum(map(bool, found)), "replaced": found.count("damaged")}


def backup(source, remote_url: str, bucket: str, access_key: str, secret_key: str,
           dvc_bin: str = None) -> dict:
    """Back up ``source`` and return what was verified, or raise BackupError."""
    secrets = [s for s in (secret_key, access_key) if s]
    step = ["source check"]
    umask = os.umask(0o077)
    try:
        return _backup(step, secrets, source, remote_url, bucket, access_key, secret_key,
                       dvc_bin or get_dvc_bin())
    except BackupError:
        raise
    except Exception as e:
        raise BackupError(step[0], _scrub(f"{type(e).__name__}: {e}", secrets))
    finally:
        os.umask(umask)


def _backup(step, secrets, source, remote_url, bucket, access_key, secret_key, dvc_bin) -> dict:
    source = Path(source).expanduser()
    if not source.exists():
        raise BackupError(step[0], f"the data path does not exist: {source}")
    source = Path(_real(source))
    home = _real(Path.home()) if Path.home().is_dir() else str(Path.home().resolve())
    # The same boundary as validate_home_subpath, for a data path that is itself a link.
    if not _inside(str(source), home):
        raise BackupError(step[0], f"only data under the home directory can be backed up, not {source}")
    if source.name in _RESERVED or source.name.endswith(".dvc"):
        raise BackupError(step[0], f"the name {source.name} is used by the backup itself")
    repo_dir = repo_dir_for(source)
    if _inside(str(repo_dir.resolve()), str(source)):
        raise BackupError(step[0], f"{source} contains the backup directory {backup_root()}")
    step[0] = "remote setup"
    url = urlsplit(remote_url)
    if url.username or url.password:
        raise BackupError(step[0], "the remote URL must not contain credentials")

    # Credentials travel in the environment only: never on a command line, never in a config file.
    # Only the upload gets them: the dvc commands never reach the remote, and one of them can
    # outlive this process.
    local = {k: v for k, v in os.environ.items()
             if not k.startswith("KUBEMETAL_S3_")
             and k not in ("AWS_ACCESS_KEY_ID", "AWS_SECRET_ACCESS_KEY", "AWS_SESSION_TOKEN", "AWS_PROFILE")}
    local.update(DVC_NO_ANALYTICS="1", PYTHONDONTWRITEBYTECODE="1")
    env = dict(local, AWS_ACCESS_KEY_ID=access_key, AWS_SECRET_ACCESS_KEY=secret_key)

    def cached():
        # Finished objects only: temporary files come and go while nothing gets done.
        return sum(not name.endswith(".tmp") and not name.startswith("._")
                   for _, _, names in os.walk(repo_dir / ".dvc" / "cache") for name in names)

    def dvc(name, *args, hashing=0):
        step[0] = name
        return _run(name, [dvc_bin, *args], repo_dir, local, _DVC_STALL, secrets, cached,
                    hashing / _HASH_RATE)

    step[0] = "preparing the backup directory"
    repo_dir.mkdir(parents=True, exist_ok=True)
    os.chmod(backup_root(), 0o700)
    os.chmod(repo_dir, 0o700)
    with open(repo_dir / ".lock", "a") as lock:
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            raise BackupError(step[0], "another backup of this data is still running; "
                              "run this one again after it has finished")
        staging = repo_dir / STAGING
        try:
            step[0] = "copying the data"
            _remove(staging)
            staging.mkdir()
            manifest, size, skipped = _stage(source, staging / source.name)
            if not manifest:
                raise BackupError(step[0], f"there are no files to back up in {source}")

            if not (repo_dir / ".dvc" / "config").is_file():
                dvc("dvc init", "init", "--no-scm", "-f")
            dvc("dvc remote add", "remote", "add", "-f", "-d", REMOTE_NAME, f"s3://{bucket}")
            for key, value in (("endpointurl", remote_url),
                               ("use_ssl", "true" if url.scheme == "https" else "false"),
                               ("connect_timeout", "10"), ("read_timeout", "60")):
                dvc("dvc remote modify", "remote", "modify", REMOTE_NAME, key, value)

            step[0] = "cache check"
            _drop_damaged_cache(repo_dir, manifest)
            dvc("dvc add", "add", f"{STAGING}/{source.name}", hashing=size)
            added = staging / f"{source.name}.dvc"
            fields = _dvc_fields(added)
            tracked = (int(fields.get("nfiles", 1)), int(fields.get("size", -1)))
            if "md5" not in fields or tracked != (len(manifest), size):
                raise BackupError(step[0], f"DVC tracked {tracked[0]} files/{tracked[1]} bytes "
                                  f"of {len(manifest)}/{size}")

            step[0] = "upload and verification"
            manifest_file = staging / "manifest.json"
            manifest_file.write_text(json.dumps(manifest), encoding="utf-8")
            sent = check_remote(repo_dir, added, manifest_file, env, secrets)

            step[0] = "recording the backup"
            _owner_only(repo_dir)
            result = {
                "source": str(source), "repo_dir": str(repo_dir), "s3_uri": f"s3://{bucket}",
                "remote_url": remote_url, "files": len(manifest), "bytes": size,
                "uploaded": sent["uploaded"], "replaced": sent["replaced"],
                "skipped": [{"path": path, "reason": reason} for path, reason in skipped],
                "verified_at": datetime.now().astimezone().isoformat(timespec="seconds"),
            }
            # Written last and atomically: <name>.dvc only ever describes a verified backup.
            os.replace(added, repo_dir / f"{source.name}.dvc")
            tmp = repo_dir / f"{MARKER}.tmp"
            tmp.write_text(json.dumps(result, ensure_ascii=False), encoding="utf-8")
            os.replace(tmp, repo_dir / MARKER)
            return result
        finally:
            # Cleanup must not replace the result or the error that is already on its way.
            for tidy, path in ((_remove, staging), (_owner_only, repo_dir)):
                try:
                    tidy(path)
                except OSError as e:
                    print(f"DVC backup cleanup: {e}", file=sys.stderr)


def describe(result: dict) -> str:
    head = (f"DVC backup uploaded {result['uploaded']} objects" if result["uploaded"]
            else "DVC backup had nothing new to upload")
    if result["replaced"]:
        head += f" ({result['replaced']} damaged objects on the remote replaced)"
    text = (f"{head}; content verified on the remote: {result['files']} files, {result['bytes']} bytes "
            f"of {result['source']} -> {result['s3_uri']} ({result['remote_url']}). "
            f"Restore from: {result['repo_dir']}")
    skipped = result["skipped"]
    if skipped:
        shown = ", ".join(f"{s['path']} ({s['reason']})" for s in skipped[:5])
        if len(skipped) > 5:
            shown += f" and {len(skipped) - 5} more"
        text += (f". NOT in the backup, {len(skipped)} entries: {shown}. "
                 f"Full list: {result['repo_dir']}/{MARKER}")
    if any(s["path"] == ".dvc" for s in skipped):
        text += (". The older .dvc folder in the data directory was left as it is; "
                 "its config may hold the S3 secret in plain text")
    return text


if __name__ == "__main__":
    if len(sys.argv) > 4:
        _end_with(int(sys.argv[4]))
    try:
        outcome = _transfer(*map(Path, sys.argv[1:4]))
    except BackupError as e:
        outcome = {"step": e.step, "cause": e.cause}
    except Exception as e:
        outcome = {"step": "upload and verification", "cause": f"{type(e).__name__}: {e}"}
    print(json.dumps(outcome))
