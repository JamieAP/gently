#!/usr/bin/env python3
"""Keep the collector and authenticated exporter alive as one foreground job."""
import fcntl
import json
import os
import re
import resource
import signal
import stat
import subprocess
import sys
import time
from pathlib import Path


def private_collector_state(repo):
    """Protect local D1 metadata as well as ciphertext, without opening DB FDs."""
    root = Path(repo) / "worker" / ".wrangler"
    root.mkdir(mode=0o700, exist_ok=True)

    def harden(path):
        metadata = path.lstat()
        directory = stat.S_ISDIR(metadata.st_mode)
        if metadata.st_uid != os.geteuid() or not (directory or stat.S_ISREG(metadata.st_mode)) or \
                not directory and metadata.st_nlink != 1:
            raise RuntimeError("Local collector state must contain only owned, unlinked regular files and directories.")
        # Path-based chmod does not close another SQLite descriptor and therefore
        # cannot discard the process's POSIX database locks.
        mode = 0o700 if directory else 0o600
        if sys.platform == "linux":
            # Older glibc rejects no-follow chmod. O_PATH pins the inode without
            # creating a regular descriptor whose close would release SQLite locks.
            descriptor = os.open(path, os.O_PATH | os.O_NOFOLLOW | os.O_CLOEXEC)
            try:
                pinned = os.fstat(descriptor)
                if pinned.st_dev != metadata.st_dev or pinned.st_ino != metadata.st_ino:
                    raise RuntimeError("Local collector state changed during permission hardening.")
                os.chmod(f"/proc/self/fd/{descriptor}", mode)
            finally:
                os.close(descriptor)
        else:
            os.chmod(path, mode, follow_symlinks=False)

    harden(root)
    for directory, directories, files in os.walk(root, followlinks=False):
        for name in directories + files:
            harden(Path(directory) / name)


def public_setup(gently, check=False):
    """Resolve public CLI configuration without supplying the credential."""
    config_env = dict(os.environ)
    for var in (
        "GENTLY_TOKEN",
        "GENTLY_READ_TOKEN",
        "GENTLY_READER_IDENTITY",
        "GENTLY_BROKER_IDENTITY",
        "GENTLY_RAW_IDENTITY",
        "GENTLY_HOSTS",
    ):
        config_env.pop(var, None)
    try:
        result = subprocess.run([gently, "config", "--json"], env=config_env,
            stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True, timeout=10)
        if result.returncode != 0:
            raise ValueError()
        value = json.loads(result.stdout)
        if set(value) != {"collector_url", "state_dir", "tenant_id", "device_id"} or \
                any(not isinstance(item, str) for item in value.values()) or \
                not Path(value["state_dir"]).is_absolute() or \
                any(not re.fullmatch(r"[A-Za-z0-9_-]{1,64}", value[field]) for field in ["tenant_id", "device_id"]):
            raise ValueError()
        if check:
            checked = subprocess.run([gently, "config", "--check"], env=config_env,
                stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=10)
            if checked.returncode != 0:
                raise ValueError()
        return value
    except (OSError, subprocess.TimeoutExpired, ValueError, TypeError, KeyError):
        raise RuntimeError("Cannot validate Gently setup; run gently config --json and gently config --check for details.") from None


def local_d1(node, worker, environment, command, *options, should_stop=lambda: False):
    """Run one local Wrangler D1 command to completion. Returns its exit code,
    or None when it does not finish in time or stop is requested."""
    child = subprocess.Popen([
        node, str(worker / "node_modules/wrangler/bin/wrangler.js"), "d1", *command, "gently",
        "--local", "--config", "wrangler.local.toml", "--persist-to", ".wrangler/state", *options,
    ], cwd=worker, env=environment, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL, start_new_session=True)
    try:
        deadline = time.monotonic() + 120
        while time.monotonic() < deadline:
            if should_stop():
                return None
            code = child.poll()
            if code is not None:
                return code
            time.sleep(0.1)
        return None
    finally:
        # The local runtime must release the database before the Worker opens it.
        stop_children([child])


def apply_schema(node, repo, environment, should_stop=lambda: False):
    """Reapply the idempotent D1 schema, then apply any migration not yet
    recorded, so state from an earlier release matches the current Worker."""
    schema_env = dict(environment)
    schema_env.pop("GENTLY_TOKEN", None)
    schema_env.pop("GENTLY_READ_TOKEN", None)
    schema_env.pop("GENTLY_RAW_IDENTITY", None)
    schema_env.pop("GENTLY_HOSTS", None)
    worker = repo / "worker"
    if local_d1(node, worker, schema_env, ["execute"], "--file", "schema.sql", should_stop=should_stop) != 0:
        raise RuntimeError("Cannot apply worker/schema.sql to local D1; in worker, run "
            "npx wrangler d1 execute gently --local --config wrangler.local.toml --file schema.sql for details.")
    if local_d1(node, worker, schema_env, ["migrations", "apply"], should_stop=should_stop) != 0:
        raise RuntimeError("Cannot apply worker/migrations to local D1; in worker, run "
            "npx wrangler d1 migrations apply gently --local --config wrangler.local.toml for details.")


def local_environment(setup):
    environment = dict(os.environ)
    # The local Worker enrolls the local token, not a cloud reader credential.
    environment.pop("GENTLY_READ_TOKEN", None)
    for field in ["tenant_id", "device_id", "state_dir"]:
        environment["GENTLY_" + field.upper()] = setup[field]
    environment["GENTLY_COLLECTOR_URL"] = "http://127.0.0.1:8787"
    return environment


def broker_identity_descriptor():
    """Open the optional reader identity the serving exporter unlocks for socket
    clients. Returns a descriptor the exporter inherits, or None. The path never
    reaches the exporter's command line or environment, only its descriptor."""
    configured = os.environ.get("GENTLY_BROKER_IDENTITY")
    if configured is None:
        return None
    path = Path(configured)
    try:
        if not path.is_absolute():
            raise ValueError()
        metadata = path.lstat()
        if not stat.S_ISREG(metadata.st_mode) or metadata.st_uid != os.geteuid() or \
                metadata.st_mode & 0o077 or metadata.st_nlink != 1:
            raise ValueError()
        descriptor = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_CLOEXEC)
        if descriptor < 3:
            duped = fcntl.fcntl(descriptor, fcntl.F_DUPFD_CLOEXEC, 3)
            os.close(descriptor)
            descriptor = duped
    except (OSError, ValueError):
        raise RuntimeError("GENTLY_BROKER_IDENTITY must name an absolute, owner-only (0600) regular "
            "reader identity file; the serving exporter inherits it as a private descriptor.") from None
    opened = os.fstat(descriptor)
    if opened.st_dev != metadata.st_dev or opened.st_ino != metadata.st_ino:
        os.close(descriptor)
        raise RuntimeError("Broker identity file changed while it was being opened.")
    return descriptor


def vault_identity_descriptor():
    """A reader identity injected by the secret provider as GENTLY_READER_IDENTITY
    (a native age identity line). It is moved out of this process environment
    into a pipe the serving exporter inherits, so no child sees it as a
    variable and no file is written."""
    value = os.environ.pop("GENTLY_READER_IDENTITY", None)
    if value is None:
        return None
    if "GENTLY_BROKER_IDENTITY" in os.environ:
        raise RuntimeError("Set either GENTLY_READER_IDENTITY or GENTLY_BROKER_IDENTITY, not both.")
    value = value.strip()
    if not value or "\x00" in value:
        raise RuntimeError("GENTLY_READER_IDENTITY must hold a reader identity of at most 16 KiB.")
    data = value.encode("utf-8") + b"\n"
    if len(data) > 16384:
        raise RuntimeError("GENTLY_READER_IDENTITY must hold a reader identity of at most 16 KiB.")
    read_end, write_end = os.pipe()
    write_open = True
    try:
        if read_end < 3:
            duped = fcntl.fcntl(read_end, fcntl.F_DUPFD_CLOEXEC, 3)
            os.close(read_end)
            read_end = duped
        view = memoryview(data)
        while view:
            written = os.write(write_end, view)
            if written <= 0:
                raise RuntimeError("Failed writing reader identity pipe.")
            view = view[written:]
    except Exception:
        os.close(read_end)
        if write_open:
            os.close(write_end)
        raise
    os.close(write_end)
    return read_end


def identity_descriptor():
    descriptor = vault_identity_descriptor()
    return broker_identity_descriptor() if descriptor is None else descriptor


def exporter_command(gently, identity_fd):
    command = [gently, "export", "--watch", "--serve-queries", "--preserve-backlog"]
    if identity_fd is not None:
        command += ["--identity-fd", str(identity_fd)]
    return command


def signal_group(child, value):
    try:
        os.killpg(child.pid, value)
    except (ProcessLookupError, PermissionError):
        pass


def _argv_is_python_script(args, script_name):
    if not args or not Path(args[0]).name.lower().startswith("python"):
        return False
    i = 1
    while i < len(args):
        arg = args[i]
        if arg == "--":
            i += 1
            break
        if arg in ("-c", "-m"):
            return False
        if arg == "--check-hash-based-pycs":
            i += 2
            continue
        if arg.startswith("--"):
            i += 1
            continue
        if arg.startswith("-") and len(arg) > 1:
            consume_next = False
            for idx, ch in enumerate(arg[1:]):
                if ch in ("c", "m"):
                    return False
                if ch in ("W", "X"):
                    if idx + 1 == len(arg) - 1:
                        consume_next = True
                    break
            i += 2 if consume_next else 1
            continue
        return Path(arg).name == script_name
    return i < len(args) and Path(args[i]).name == script_name


def _darwin_proc_args(pid):
    if sys.platform != "darwin":
        return None
    try:
        import ctypes
        import ctypes.util
        import struct

        libc_path = ctypes.util.find_library("c")
        if not libc_path:
            return None
        libc = ctypes.CDLL(libc_path, use_errno=True)
        mib = (ctypes.c_int * 3)(1, 49, pid)  # CTL_KERN=1, KERN_PROCARGS2=49
        size = ctypes.c_size_t(0)
        if libc.sysctl(mib, 3, None, ctypes.byref(size), None, 0) != 0 or size.value < 4:
            return None
        buf = ctypes.create_string_buffer(size.value)
        if libc.sysctl(mib, 3, buf, ctypes.byref(size), None, 0) != 0:
            return None
        raw = buf.raw[:size.value]
        argc = struct.unpack("<i", raw[:4])[0]
        if argc <= 0 or argc > 4096:
            return None
        end = raw.find(b"\0", 4)
        if end < 0:
            return None
        pos = end
        while pos < len(raw) and raw[pos] == 0:
            pos += 1
        args = []
        for _ in range(argc):
            nxt = raw.find(b"\0", pos)
            if nxt < 0:
                break
            args.append(raw[pos:nxt].decode("utf-8", errors="ignore"))
            pos = nxt + 1
        return args or None
    except Exception:
        return None


def _pid_is_collector_supervisor(pid):
    euid = os.geteuid()
    proc_status = Path(f"/proc/{pid}/status")
    proc_cmdline = Path(f"/proc/{pid}/cmdline")
    if proc_status.exists() and proc_cmdline.exists():
        try:
            uid_match = False
            for line in proc_status.read_text(encoding="utf-8", errors="ignore").splitlines():
                if line.startswith("Uid:"):
                    parts = line.split()[1:]
                    uid_match = len(parts) >= 2 and int(parts[1]) == euid
                    break
            if not uid_match:
                return False
            args = [part for part in proc_cmdline.read_bytes().decode("utf-8", errors="ignore").split("\0") if part]
            return _argv_is_python_script(args, "collector-supervise.py")
        except (OSError, ValueError):
            return False
    try:
        out = subprocess.run(
            ["ps", "-p", str(pid), "-o", "uid=,command="],
            capture_output=True,
            text=True,
            timeout=2.0,
        )
        if out.returncode != 0:
            return False
        stripped = out.stdout.strip()
        if not stripped:
            return False
        parts = stripped.split(None, 1)
        if len(parts) != 2 or int(parts[0]) != euid:
            return False
        darwin_args = _darwin_proc_args(pid)
        if darwin_args is not None:
            return _argv_is_python_script(darwin_args, "collector-supervise.py")
        cmd = parts[1]
        exe_match = re.match(r"^(?:[^\s]*[/\\])?python[^\s]*\s+(.*)$", cmd, re.IGNORECASE)
        if not exe_match:
            return False
        rest = exe_match.group(1).lstrip()
        while rest.startswith("-"):
            tokens = rest.split(None, 1)
            tok = tokens[0]
            tail = tokens[1].lstrip() if len(tokens) > 1 else ""
            if tok == "--":
                rest = tail
                break
            if tok == "--check-hash-based-pycs":
                rest_tokens = rest.split(None, 2)
                if len(rest_tokens) < 3:
                    return False
                rest = rest_tokens[2].lstrip()
                continue
            if tok.startswith("--"):
                rest = tail
                continue
            consume_next = False
            for idx, ch in enumerate(tok[1:]):
                if ch in ("c", "m"):
                    return False
                if ch in ("W", "X"):
                    if idx + 1 == len(tok) - 1:
                        consume_next = True
                    break
            if consume_next:
                rest_tokens = rest.split(None, 2)
                if len(rest_tokens) < 3:
                    return False
                rest = rest_tokens[2].lstrip()
            else:
                rest = tail
        m = re.match(r"^(?:(?P<prefix>[^\n]*?)[/\\])?collector-supervise\.py(?:\s|$)", rest)
        if not m:
            return False
        prefix = m.group("prefix") or ""
        if re.search(r"\.(?:py|pyc|pyo|sh)\s", prefix, re.IGNORECASE):
            return False
        if re.search(r"\s[/\\]", prefix):
            return False
        return True
    except (OSError, subprocess.TimeoutExpired, ValueError):
        return False


def group_alive(child):
    try:
        os.killpg(child.pid, 0)
        return True
    except ProcessLookupError:
        return False
    except PermissionError:
        # macOS can report EPERM while a signaled group is exiting, before its
        # direct child can be reaped. Keep waiting rather than abort cleanup.
        return True


def stop_children(children):
    # An exited parent can still have live descendants holding ports or pipes.
    for child in children:
        signal_group(child, signal.SIGTERM)
    deadline = time.monotonic() + 5
    while time.monotonic() < deadline:
        for child in children:
            child.poll()
        if not any(group_alive(child) for child in children):
            break
        time.sleep(0.05)
    for child in children:
        if group_alive(child):
            signal_group(child, signal.SIGKILL)
        child.wait()


def acquire_supervisor_lock(setup, replace=False):
    """Hold an exclusive flock on a private per-tenant/device lock file.
    With replace=True, gracefully SIGTERM the lock-holding supervisor and wait
    for it to tear down its children before acquiring the lock."""
    state_root = Path(setup["state_dir"])
    cur = state_root
    for segment in ("tenants", setup["tenant_id"], "devices", setup["device_id"]):
        cur = cur / segment
        if cur.exists() or cur.is_symlink():
            meta = cur.lstat()
            if stat.S_ISLNK(meta.st_mode) or not stat.S_ISDIR(meta.st_mode) or meta.st_uid != os.geteuid():
                raise RuntimeError("Local collector runtime directory must be an owned non-symlink directory.")
    runtime_dir = cur
    runtime_dir.mkdir(parents=True, exist_ok=True)
    dir_flags = os.O_RDONLY | os.O_CLOEXEC
    for attr in ("O_DIRECTORY", "O_NOFOLLOW"):
        dir_flags |= getattr(os, attr, 0)
    try:
        dfd = os.open(runtime_dir, dir_flags)
    except OSError:
        raise RuntimeError("Local collector runtime directory must be a non-symlink directory.") from None
    try:
        dir_meta = os.fstat(dfd)
        if not stat.S_ISDIR(dir_meta.st_mode) or dir_meta.st_uid != os.geteuid():
            raise RuntimeError("Local collector runtime directory must be an owned directory.")
        os.fchmod(dfd, 0o700)
    finally:
        os.close(dfd)
    lock_path = runtime_dir / "collector.lock"
    flags = os.O_CREAT | os.O_RDWR | os.O_CLOEXEC
    if hasattr(os, "O_NOFOLLOW"):
        flags |= os.O_NOFOLLOW
    try:
        fd = os.open(lock_path, flags, 0o600)
    except OSError:
        raise RuntimeError("Local collector lock path must be a private regular file.") from None
    try:
        metadata = os.fstat(fd)
        if not stat.S_ISREG(metadata.st_mode) or metadata.st_uid != os.geteuid() or metadata.st_nlink != 1:
            raise RuntimeError("Local collector lock path must be an owned, unlinked regular file.")
        os.fchmod(fd, 0o600)
        try:
            fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            if not replace:
                raise RuntimeError(
                    "Another local collector supervisor is already running for this tenant and device; "
                    "stop it first or re-run with --replace."
                ) from None
            signaled_pid = None
            deadline = time.monotonic() + 10.0
            while True:
                try:
                    os.lseek(fd, 0, os.SEEK_SET)
                    raw = os.read(fd, 64).decode("ascii", errors="ignore").strip()
                except OSError:
                    raw = ""
                if raw.isdigit():
                    pid = int(raw)
                    if pid > 1 and pid != os.getpid() and pid != signaled_pid:
                        if not _pid_is_collector_supervisor(pid):
                            raise RuntimeError(
                                "Lock file PID does not match a running collector supervisor; refusing --replace."
                            )
                        try:
                            os.kill(pid, signal.SIGTERM)
                            signaled_pid = pid
                        except PermissionError:
                            signaled_pid = pid
                        except ProcessLookupError:
                            pass
                try:
                    fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
                    break
                except BlockingIOError:
                    if time.monotonic() >= deadline:
                        raise RuntimeError(
                            "Timed out waiting for the previous local collector supervisor to exit."
                        ) from None
                    time.sleep(0.05)
        os.ftruncate(fd, 0)
        os.lseek(fd, 0, os.SEEK_SET)
        os.write(fd, f"{os.getpid()}\n".encode("ascii"))
        return fd
    except Exception:
        os.close(fd)
        raise


def main():
    os.umask(0o077)
    try:
        resource.setrlimit(resource.RLIMIT_CORE, (0, 0))
    except (ValueError, OSError):
        pass
    if sys.argv[1] == "--check":
        public_setup(sys.argv[2], check=True)
        return 0
    if sys.argv[1] == "--export-only":
        gently = sys.argv[2]
        identity_fd = identity_descriptor()
        environment = local_environment(public_setup(gently))
        if identity_fd is not None:
            os.set_inheritable(identity_fd, True)
        environment.pop("GENTLY_BROKER_IDENTITY", None)
        environment.pop("GENTLY_RAW_IDENTITY", None)
        environment.pop("GENTLY_HOSTS", None)
        os.execvpe(gently, exporter_command(gently, identity_fd), environment)
    args = sys.argv[1:]
    replace = False
    if args and args[0] == "--replace":
        replace = True
        args = args[1:]
    node, gently, repo = args
    repo = Path(repo)
    private_collector_state(repo)
    identity_fd = None
    lock_fd = None
    children = []
    stopping = False
    try:
        # Resolve the identity before any child (including `gently config`) runs.
        identity_fd = identity_descriptor()
        setup = public_setup(gently)
        lock_fd = acquire_supervisor_lock(setup, replace=replace)

        def stop(_signal, _frame):
            nonlocal stopping
            stopping = True

        signal.signal(signal.SIGINT, stop)
        signal.signal(signal.SIGTERM, stop)
        if hasattr(signal, "SIGHUP"):
            signal.signal(signal.SIGHUP, stop)
        environment = local_environment(setup)
        environment.pop("GENTLY_BROKER_IDENTITY", None)
        environment.pop("GENTLY_RAW_IDENTITY", None)
        environment.pop("GENTLY_HOSTS", None)
        apply_schema(node, repo, environment, should_stop=lambda: stopping)
        if stopping:
            return 0
        # Only the Worker receives this server credential map. No secret files or
        # command arguments are created; Wrangler disk diagnostics remain disabled.
        worker_env = dict(environment)
        token = worker_env.pop("GENTLY_TOKEN")
        worker_env.pop("GENTLY_RAW_IDENTITY", None)
        worker_env["GENTLY_HOSTS"] = json.dumps([{
            "token": token,
            "tenant_id": worker_env["GENTLY_TENANT_ID"],
            "device_id": worker_env["GENTLY_DEVICE_ID"],
            "capabilities": ["ingest", "read"],
        }])
        children.append(subprocess.Popen(exporter_command(gently, identity_fd), cwd=repo, env=environment,
            start_new_session=True, pass_fds=() if identity_fd is None else (identity_fd,)))
        if identity_fd is not None:
            os.close(identity_fd)
            identity_fd = None
        children.append(subprocess.Popen([
            node, str(repo / "worker/scripts/collector-local.mjs"),
        ], cwd=repo / "worker", env=worker_env, start_new_session=True))
        print("Gently collector and persistent exporter started.", flush=True)
        while not stopping:
            for name, child in zip(("exporter", "collector"), children):
                code = child.poll()
                if code is not None:
                    if code < 0:
                        number = -code
                        try:
                            label = signal.Signals(number).name
                        except ValueError:
                            label = "unknown"
                        reason = f"after signal {label} ({number})"
                        exit_code = 128 + number
                    else:
                        reason = f"with status {code}"
                        exit_code = code
                    print(f"Gently {name} exited {reason}; stopping its companion.",
                          file=sys.stderr, flush=True)
                    return exit_code
            time.sleep(0.25)
        return 0
    finally:
        if identity_fd is not None:
            try:
                os.close(identity_fd)
            except OSError:
                pass
        stop_children(children)
        if lock_fd is not None:
            try:
                os.ftruncate(lock_fd, 0)
            except OSError:
                pass
            os.close(lock_fd)


if __name__ == "__main__":
    try:
        sys.exit(main())
    except RuntimeError as error:
        print(str(error), file=sys.stderr)
        sys.exit(1)
