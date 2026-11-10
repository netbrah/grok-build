#!/usr/bin/env python3
"""Start or reuse one authenticated Cognee HTTP server for this host user.

Cold starts and authenticated probes share one deadline. The server inherits
its writer lock so an interrupted launcher cannot create a second store writer.
Only the loopback base URL reaches stdout; credentials remain in private files.
"""

from __future__ import annotations

import argparse
import fcntl
import hashlib
import json
import math
import os
import secrets
import stat
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path


KEY_MIN_BYTES = 32
KEY_LIMIT = 4096
READY_LIMIT = 64 * 1024
LEGACY_EXISTING_SHA256 = "87d68c608f49e422fbbc6d5a54da288071ccbd77c3dbd74b30345179e54b2518"
MANAGED_RELEASES_ROOT = Path("/x/eng/apex/fleet/extensions/cognee/releases")


class SupervisorError(RuntimeError):
    pass


def _fsync_dir(path: Path) -> None:
    descriptor = os.open(path, os.O_RDONLY | os.O_DIRECTORY | os.O_CLOEXEC)
    try:
        os.fsync(descriptor)
    finally:
        os.close(descriptor)


def _private_directory(path: Path) -> None:
    for directory in (*reversed(path.parents), path):
        try:
            metadata = directory.lstat()
        except FileNotFoundError:
            directory.mkdir(mode=0o700, exist_ok=True)
            metadata = directory.lstat()
        if not stat.S_ISDIR(metadata.st_mode):
            raise SupervisorError("runtime path has a non-directory or symlink component")
        shared_tmp = (
            directory != path
            and directory in (Path("/var/tmp"), Path("/tmp"))
            and metadata.st_uid == 0
            and metadata.st_mode & stat.S_ISVTX
        )
        if metadata.st_mode & 0o022 and not shared_tmp:
            raise SupervisorError("runtime directory is writable by another user")
        if directory == path:
            if metadata.st_uid != os.geteuid():
                raise SupervisorError("runtime directory is owned by another user")
            if stat.S_IMODE(metadata.st_mode) != 0o700:
                directory.chmod(0o700)


def _regular_private_file(path: Path) -> os.stat_result:
    metadata = path.lstat()
    if not stat.S_ISREG(metadata.st_mode) or metadata.st_nlink != 1:
        raise SupervisorError("expected a single-link regular private file")
    if metadata.st_uid != os.geteuid() or stat.S_IMODE(metadata.st_mode) & 0o077:
        raise SupervisorError("unsafe private file owner or permissions")
    return metadata


def _read_private(path: Path, limit: int) -> bytes:
    metadata = _regular_private_file(path)
    descriptor = os.open(path, os.O_RDONLY | os.O_CLOEXEC | os.O_NOFOLLOW)
    with os.fdopen(descriptor, "rb") as stream:
        opened = os.fstat(stream.fileno())
        if (metadata.st_dev, metadata.st_ino) != (opened.st_dev, opened.st_ino):
            raise SupervisorError("private file changed while opening")
        raw = stream.read(limit + 1)
    if len(raw) > limit:
        raise SupervisorError("private file exceeds size limit")
    return raw


def _read_key(path: Path) -> str:
    token = _read_private(path, KEY_LIMIT).decode("ascii").rstrip("\r\n")
    if len(token) < KEY_MIN_BYTES or any(char.isspace() for char in token):
        raise SupervisorError("invalid API key file")
    return token


def _existing_key(path: Path) -> str:
    try:
        return _read_key(path)
    except FileNotFoundError:
        return ""
    except (SupervisorError, UnicodeError):
        _regular_private_file(path)
        return ""


def _ensure_key(path: Path, *, repair_invalid: bool = False) -> str:
    """Publish a complete local key while the caller holds the bootstrap lock."""
    existing = _existing_key(path)
    if existing:
        return existing
    if not repair_invalid and path.exists():
        return _read_key(path)
    temporary = None
    try:
        with tempfile.NamedTemporaryFile("w", dir=path.parent, encoding="ascii", delete=False) as stream:
            temporary = Path(stream.name)
            os.fchmod(stream.fileno(), 0o600)
            stream.write(secrets.token_urlsafe(48) + "\n")
            stream.flush()
            os.fsync(stream.fileno())
        existing = _existing_key(path)
        if existing:
            return existing
        if not repair_invalid and path.exists():
            return _read_key(path)
        os.replace(temporary, path)
        temporary = None
        _fsync_dir(path.parent)
    finally:
        if temporary is not None:
            temporary.unlink()
    return _read_key(path)


def _process_start_id(pid: int) -> str:
    stat_text = Path(f"/proc/{pid}/stat").read_text(encoding="ascii")
    _command, fields = stat_text.rsplit(")", 1)
    start_ticks = fields.split()[19]
    boot_id = Path("/proc/sys/kernel/random/boot_id").read_text(encoding="ascii").strip()
    return f"{boot_id}:{start_ticks}"


def _process_owner(pid: int) -> int:
    for line in Path(f"/proc/{pid}/status").read_text(encoding="ascii").splitlines():
        if line.startswith("Uid:"):
            return int(line.split()[1])
    raise SupervisorError("process has no Uid record")


def _validated_url(value: object) -> str:
    parsed = urllib.parse.urlsplit(str(value or ""))
    if (
        parsed.scheme != "http"
        or parsed.hostname != "127.0.0.1"
        or parsed.username is not None
        or parsed.password is not None
        or parsed.path not in ("", "/")
        or parsed.query
        or parsed.fragment
        or parsed.port is None
        or parsed.port <= 0
    ):
        raise SupervisorError("ready record contains a non-loopback or malformed URL")
    return f"http://127.0.0.1:{parsed.port}"


def _read_ready(path: Path) -> dict:
    document = json.loads(_read_private(path, READY_LIMIT))
    if not isinstance(document, dict) or document.get("schema_version") != 1:
        raise SupervisorError("unsupported ready record")
    return document


def _identity(document: dict) -> tuple[int, str, str]:
    pid = int(document.get("pid", 0))
    if pid <= 1 or _process_owner(pid) != os.geteuid():
        raise SupervisorError("ready process is absent or owned by another user")
    if _process_start_id(pid) != document.get("process_start_id"):
        raise SupervisorError("ready process start identity does not match")
    executable = document.get("executable")
    if not isinstance(executable, dict):
        raise SupervisorError("ready record has no executable identity")
    recorded_path = str(Path(str(executable.get("path", ""))).resolve(strict=True))
    running_path = str(Path(os.readlink(f"/proc/{pid}/exe")).resolve(strict=True))
    if recorded_path != running_path:
        raise SupervisorError("ready executable does not match the running process")
    return pid, running_path, str(executable.get("sha256", ""))


class _NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None


def _probe(url: str, key: str, timeout: float = 1.5) -> bool:
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}), _NoRedirect())
    try:
        with opener.open(f"{url}/health", timeout=timeout / 2) as response:
            if response.status != 200:
                return False
        request = urllib.request.Request(f"{url}/api/v1/settings", headers={"X-Api-Key": key})
        with opener.open(request, timeout=timeout / 2) as response:
            return response.status == 200
    except (OSError, urllib.error.URLError, TimeoutError):
        return False


def _process_digest(pid: int, *, deadline: float | None = None) -> str:
    digest = hashlib.sha256()
    with Path(f"/proc/{pid}/exe").open("rb") as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            if deadline is not None and time.monotonic() >= deadline:
                raise SupervisorError("binary verification deadline expired")
            digest.update(chunk)
    return digest.hexdigest()


def _matches_release(
    document: dict, binary: Path, expected_sha256: str,
    *, allow_legacy_existing: bool = False, deadline: float | None = None,
) -> tuple[int, str]:
    pid, running_path, running_sha256 = _identity(document)
    running_sha256 = running_sha256.lower()
    legacy = allow_legacy_existing and running_sha256 == LEGACY_EXISTING_SHA256
    if not expected_sha256 or (running_sha256 != expected_sha256.lower() and not legacy):
        raise SupervisorError("running server binary digest does not match the release")
    if running_path != str(binary) or legacy:
        running = Path(running_path)
        releases = binary.parent.parent.parent
        if binary.parent.name != "bin" or running.parent.name != "bin" or running.name != binary.name:
            raise SupervisorError("running server is outside compatible managed releases")
        try:
            relative = running.relative_to(releases)
        except ValueError as error:
            raise SupervisorError("running server is outside compatible managed releases") from error
        if len(relative.parts) != 3 or (legacy and (
            releases != MANAGED_RELEASES_ROOT or binary.name != "cognee-http-server"
        )):
            raise SupervisorError("running server is outside immutable managed releases")
        if _process_digest(pid, deadline=deadline) != running_sha256:
            raise SupervisorError("compatible server binary digest could not be verified")
        _identity(document)
    return pid, _validated_url(document.get("url"))


def _process_runtime_matches(pid: int, runtime_dir: Path) -> bool:
    target = os.fsencode(runtime_dir / "ready.json")
    with Path(f"/proc/{pid}/cmdline").open("rb") as stream:
        args = stream.read(READY_LIMIT).split(b"\0")
    for index, arg in enumerate(args[:-1]):
        if arg == b"--ready-file":
            return args[index + 1] == target
    with Path(f"/proc/{pid}/environ").open("rb") as stream:
        environment = stream.read(READY_LIMIT).split(b"\0")
    return b"COGNEE_HTTP_READY_FILE=" + target in environment


def _runtime_writer_present(runtime_dir: Path, binary: Path, *, deadline: float | None = None) -> bool:
    if deadline is None:
        deadline = time.monotonic() + 8
    for proc in Path("/proc").iterdir():
        if time.monotonic() >= deadline:
            raise SupervisorError("runtime writer scan deadline expired")
        if not proc.name.isdecimal():
            continue
        try:
            if proc.stat().st_uid != os.geteuid():
                continue
            with (proc / "comm").open("rb") as stream:
                command = stream.read(32).rstrip(b"\n")
            if command != os.fsencode(binary.name[:15]):
                continue
            executable = os.readlink(proc / "exe").removesuffix(" (deleted)")
            if Path(executable).name != binary.name:
                continue
            if _process_runtime_matches(int(proc.name), runtime_dir):
                return True
        except (FileNotFoundError, ProcessLookupError):
            continue
    return False


def _write_ready(path: Path, document: dict) -> None:
    try:
        _regular_private_file(path)
    except FileNotFoundError:
        pass
    record = {name: document[name] for name in ("schema_version", "pid", "process_start_id", "executable", "url")}
    temporary = None
    try:
        with tempfile.NamedTemporaryFile("w", dir=path.parent, encoding="utf-8", delete=False) as stream:
            temporary = Path(stream.name)
            os.fchmod(stream.fileno(), 0o600)
            json.dump(record, stream)
            stream.flush()
            os.fsync(stream.fileno())
        os.replace(temporary, path)
        temporary = None
        _fsync_dir(path.parent)
    finally:
        if temporary is not None:
            temporary.unlink()


def _existing_server(binary: Path, runtime_dir: Path, expected_sha256: str, key: str, deadline: float) -> str | None:
    ready_path = runtime_dir / "ready.json"
    backup_path = runtime_dir / "ready-backup.json"
    for path in (ready_path, backup_path):
        try:
            document = _read_ready(path)
            pid, url = _matches_release(
                document, binary, expected_sha256, allow_legacy_existing=True, deadline=deadline,
            )
            if not _process_runtime_matches(pid, runtime_dir):
                continue
            remaining = deadline - time.monotonic()
            if remaining <= 0 or not _probe(url, key, timeout=min(1.5, remaining)):
                continue
            try:
                if path == backup_path:
                    _write_ready(ready_path, document)
                else:
                    try:
                        backup = _read_ready(backup_path)
                    except (OSError, ValueError, SupervisorError):
                        backup = None
                    record = {name: document[name] for name in ("schema_version", "pid", "process_start_id", "executable", "url")}
                    if backup != record:
                        _write_ready(backup_path, document)
            except (OSError, SupervisorError):
                return url  # Cache repair must not disable a validated live store.
            return url
        except (OSError, ValueError, SupervisorError):
            continue
    return None


def _open_log(path: Path):
    def check(candidate: Path) -> os.stat_result:
        metadata = candidate.lstat()
        if not stat.S_ISREG(metadata.st_mode) or metadata.st_uid != os.geteuid() or metadata.st_nlink != 1:
            raise SupervisorError("unsafe server log path")
        return metadata

    try:
        if check(path).st_size > 10 * 1024 * 1024:
            rotated = path.with_suffix(path.suffix + ".1")
            if rotated.exists() or rotated.is_symlink():
                check(rotated)
            os.replace(path, rotated)
    except FileNotFoundError:
        pass
    descriptor = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_APPEND | os.O_CLOEXEC | os.O_NOFOLLOW, 0o600)
    try:
        check(path)
        os.fchmod(descriptor, 0o600)
        return os.fdopen(descriptor, "ab", buffering=0)
    except Exception:
        os.close(descriptor)
        raise


def ensure_server(binary: Path, runtime_dir: Path, expected_sha256: str, timeout: float) -> str:
    if not math.isfinite(timeout) or not 0 < timeout <= 90:
        raise SupervisorError("timeout must be finite and between zero and 90 seconds")
    deadline = time.monotonic() + timeout
    binary = binary.resolve(strict=True)
    runtime_dir = runtime_dir.absolute()
    if not binary.is_file() or not os.access(binary, os.X_OK):
        raise SupervisorError("server binary is not executable")
    if len(expected_sha256) != 64 or any(c not in "0123456789abcdefABCDEF" for c in expected_sha256):
        raise SupervisorError("release binary digest is invalid")
    _private_directory(runtime_dir)
    key_path = runtime_dir / "http-api.key"
    ready_path = runtime_dir / "ready.json"
    lock_path = runtime_dir / "bootstrap.lock"
    lock_fd = os.open(lock_path, os.O_RDWR | os.O_CREAT | os.O_CLOEXEC | os.O_NOFOLLOW, 0o600)
    child = None
    published = False
    try:
        _regular_private_file(lock_path)
        while time.monotonic() < deadline:
            key = _existing_key(key_path)
            if key:
                url = _existing_server(binary, runtime_dir, expected_sha256, key, deadline)
                if url:
                    return url
            try:
                fcntl.flock(lock_fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
                break
            except BlockingIOError:
                time.sleep(min(0.05, max(0, deadline - time.monotonic())))
        else:
            raise SupervisorError("bootstrap deadline expired")

        key = _existing_key(key_path)
        if not key:
            if _runtime_writer_present(runtime_dir, binary, deadline=deadline):
                raise SupervisorError("live runtime writer has no valid local key; refusing key rotation")
            key = _ensure_key(key_path, repair_invalid=True)
        url = _existing_server(binary, runtime_dir, expected_sha256, key, deadline)
        if url:
            return url
        if _runtime_writer_present(runtime_dir, binary, deadline=deadline):
            raise SupervisorError("live runtime writer has no authenticated readiness; refusing a second writer")
        for path in (ready_path, runtime_dir / "ready-backup.json"):
            try:
                _regular_private_file(path)
                path.unlink()
            except FileNotFoundError:
                pass
        for name in ("plugin-state", "plugin-runtime", "data", "system", "cache", "system/sessions"):
            _private_directory(runtime_dir / name)
        if time.monotonic() >= deadline:
            raise SupervisorError("bootstrap deadline expired")
        with _open_log(runtime_dir / "server.log") as log:
            child = subprocess.Popen(
                [str(binary), "--api-key-file", str(key_path), "--ready-file", str(ready_path),
                 "--host", "127.0.0.1", "--port", "0", "--env", "prod"],
                stdin=subprocess.DEVNULL, stdout=log, stderr=subprocess.STDOUT,
                start_new_session=True, close_fds=True, pass_fds=(lock_fd,),
            )
        while time.monotonic() < deadline:
            if child.poll() is not None:
                raise SupervisorError("server exited during startup")
            try:
                current = _read_ready(ready_path)
                pid, url = _matches_release(current, binary, expected_sha256)
                if pid != child.pid:
                    raise SupervisorError("ready record belongs to an unexpected process")
                published = True
                remaining = deadline - time.monotonic()
                if remaining > 0 and _probe(url, key, timeout=min(1.5, remaining)):
                    _write_ready(runtime_dir / "ready-backup.json", current)
                    return url
            except (OSError, ValueError, SupervisorError):
                pass
            time.sleep(min(0.05, max(0, deadline - time.monotonic())))
        raise SupervisorError("server startup deadline expired")
    finally:
        if child is not None and child.poll() is None and not published:
            try:
                pid, _url = _matches_release(_read_ready(ready_path), binary, expected_sha256)
                published = pid == child.pid
            except (OSError, ValueError, SupervisorError):
                pass
            if not published:
                child.terminate()
                try:
                    child.wait(timeout=1)
                except subprocess.TimeoutExpired:
                    child.kill()
                    child.wait(timeout=1)
        os.close(lock_fd)


def _arguments() -> argparse.Namespace:
    parser = argparse.ArgumentParser()
    parser.add_argument("--binary", required=True, type=Path)
    parser.add_argument("--runtime-dir", required=True, type=Path)
    parser.add_argument("--expected-sha256", required=True)
    parser.add_argument("--timeout", type=float, default=8.0)
    return parser.parse_args()


def main() -> int:
    args = _arguments()
    try:
        url = ensure_server(args.binary, args.runtime_dir, args.expected_sha256.strip(), args.timeout)
    except Exception as error:
        print(f"apex: Cognee managed server unavailable ({type(error).__name__})", file=sys.stderr)
        return 1
    print(url)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
