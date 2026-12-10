#!/usr/bin/env python3
"""Standalone owner-only Unix-socket retrieval worker wrapping MTPLX 0.6B models.

Security invariants:
- Listens on an owner-only (`0600`) Unix domain socket inside an `0700` owned dir.
- Sets `umask 0o077` and `RLIMIT_CORE = (0, 0)` on startup so decrypted snippets
  held briefly in RAM are never core-dumped.
- Never logs request payloads, snippets, queries, or embedding vectors.
- Hardcodes `trust_remote_code=False` in `mtplx.retrieval.RetrievalRegistry`.
"""

from __future__ import annotations

import argparse
from array import array
import base64
import ctypes
import ctypes.util
import fcntl
import json
import math
import os
from pathlib import Path
import re
import resource
import signal
import socket
import socketserver
import stat
import struct
import sys
import threading
import time
from typing import Any

DEFAULT_EMBED_MODEL = "mlx-community/Qwen3-Embedding-0.6B-4bit-DWQ"
DEFAULT_RERANK_MODEL = "mlx-community/Qwen3-Reranker-0.6B-4bit"
DEFAULT_EMBED_ID = "qwen3-embed-0.6b"
DEFAULT_RERANK_ID = "qwen3-rerank-0.6b"
DEFAULT_DIM = 1024
DEFAULT_IDLE_TIMEOUT = 900.0
MAX_REQUEST_BYTES = 16 * 1024 * 1024
MAX_EMBED_ITEMS = 1024
MAX_RERANK_ITEMS = 128
MAX_TEXT_CHARS = 65536
MAX_CONCURRENT_CONNS = 16
SOCKET_IO_TIMEOUT_S = 15.0
MLX_CACHE_TRIM_BYTES = 2 * 1024 * 1024 * 1024


def _trim_mlx_cache_if_large(limit_bytes: int = MLX_CACHE_TRIM_BYTES) -> None:
    try:
        import mlx.core as mx

        if mx.get_cache_memory() > limit_bytes:
            mx.clear_cache()
    except Exception:
        pass

PULL_HINT = (
    f"mtplx pull {DEFAULT_EMBED_MODEL} && mtplx pull {DEFAULT_RERANK_MODEL}"
)

_LIBC: ctypes.CDLL | None = None
if sys.platform == "darwin":
    try:
        _LIBC = ctypes.CDLL(ctypes.util.find_library("c") or "libSystem.B.dylib")
    except OSError:
        _LIBC = None


def default_socket_path() -> Path:
    if env := os.environ.get("GENTLY_SEMANTIC_SOCKET"):
        return Path(env)
    state_dir = Path(os.environ.get("GENTLY_STATE_DIR") or (Path.home() / ".gently"))
    return state_dir / "semantic.sock"


def collect_search_dirs(extra: list[str] | None = None) -> tuple[Path, ...]:
    candidates: list[Path] = []
    for raw in extra or []:
        if raw:
            candidates.append(Path(raw).expanduser())
    for env_key in ("MTPLX_MODEL_DIR", "HF_HUB_CACHE", "HF_HOME"):
        if val := os.environ.get(env_key):
            p = Path(val).expanduser()
            candidates.append(p)
            candidates.append(p / "hub")
    home = Path.home()
    candidates.extend(
        [
            home / ".mtplx" / "models",
            home / ".cache" / "huggingface-mtplx",
            home / ".cache" / "huggingface-mtplx" / "hub",
            home / ".cache" / "huggingface",
            home / ".cache" / "huggingface" / "hub",
        ]
    )
    seen: set[Path] = set()
    roots: list[Path] = []
    for candidate in candidates:
        try:
            if candidate.is_dir():
                resolved = candidate.resolve()
                if resolved not in seen:
                    seen.add(resolved)
                    roots.append(resolved)
        except OSError:
            continue
    return tuple(roots)


def build_default_registry(
    *,
    embed_model: str = DEFAULT_EMBED_MODEL,
    rerank_model: str = DEFAULT_RERANK_MODEL,
    idle_timeout_s: float = DEFAULT_IDLE_TIMEOUT,
    search_dirs: tuple[Path, ...] | None = None,
) -> Any:
    import mtplx.retrieval as retrieval

    registry = retrieval.RetrievalRegistry(
        max_resident=2,
        idle_timeout_s=idle_timeout_s,
        trust_remote_code=False,
        search_dirs=search_dirs if search_dirs is not None else collect_search_dirs(),
    )
    registry.register(
        retrieval.RetrievalSpec(
            served_id=DEFAULT_EMBED_ID,
            model_ref=embed_model,
            role="embedding",
        )
    )
    registry.register(
        retrieval.RetrievalSpec(
            served_id=DEFAULT_RERANK_ID,
            model_ref=rerank_model,
            role="rerank",
        )
    )
    return registry


def pack_f32_le_b64(vectors: list[list[float]]) -> str:
    flat = array("f")
    for vec in vectors:
        for raw in vec:
            val = float(raw)
            if not math.isfinite(val):
                raise ValueError("non-finite embedding element")
            flat.append(val)
    if sys.byteorder != "little":
        flat.byteswap()
    return base64.b64encode(flat.tobytes()).decode("ascii")


class SemanticService:
    """Thread-safe protocol handler around a RetrievalRegistry."""

    def __init__(
        self,
        registry: Any,
        *,
        embed_id: str = DEFAULT_EMBED_ID,
        rerank_id: str = DEFAULT_RERANK_ID,
        embed_model: str = DEFAULT_EMBED_MODEL,
        rerank_model: str = DEFAULT_RERANK_MODEL,
        default_dim: int = DEFAULT_DIM,
    ) -> None:
        self.registry = registry
        self.embed_id = embed_id
        self.rerank_id = rerank_id
        self.embed_model = embed_model
        self.rerank_model = rerank_model
        self.default_dim = default_dim
        self._op_lock = threading.Lock()
        self._meta_lock = threading.Lock()
        try:
            self._cached_descriptors: list[dict[str, Any]] = [
                dict(d) for d in self.registry.descriptors()
            ]
        except Exception:
            self._cached_descriptors = []

    def _refresh_descriptors(self) -> list[dict[str, Any]]:
        descriptors = [dict(d) for d in self.registry.descriptors()]
        with self._meta_lock:
            self._cached_descriptors = descriptors
        return descriptors

    def handle_request(self, payload: dict[str, Any]) -> dict[str, Any]:
        if not isinstance(payload, dict):
            return {"ok": False, "error": "request must be a JSON object"}
        op = payload.get("op")
        if op == "health":
            return self._op_health()
        if op == "embed":
            return self._op_embed(payload)
        if op == "rerank":
            return self._op_rerank(payload)
        return {"ok": False, "error": "unsupported operation"}

    def _op_health(self) -> dict[str, Any]:
        if self._op_lock.acquire(blocking=False):
            try:
                try:
                    descriptors = self._refresh_descriptors()
                except Exception as exc:
                    print(
                        f"gently-semantic-worker: health failed ({exc.__class__.__name__})",
                        file=sys.stderr,
                        flush=True,
                    )
                    return {"ok": False, "error": f"health check failed ({exc.__class__.__name__})"}
            finally:
                self._op_lock.release()
        else:
            with self._meta_lock:
                descriptors = [dict(d) for d in self._cached_descriptors]
        loaded: dict[str, bool] = {}
        embed_resolved = False
        rerank_resolved = False
        for desc in descriptors:
            sid = str(desc.get("id", ""))
            if sid:
                loaded[sid] = bool(desc.get("loaded", False))
            if sid == self.embed_id:
                embed_resolved = bool(desc.get("resolved", False))
            elif sid == self.rerank_id:
                rerank_resolved = bool(desc.get("resolved", False))
        resp: dict[str, Any] = {
            "ok": True,
            "embed_model": self.embed_model,
            "embed_id": self.embed_id,
            "rerank_model": self.rerank_model,
            "rerank_id": self.rerank_id,
            "dim": self.default_dim,
            "idle_timeout_s": float(getattr(self.registry, "idle_timeout_s", 0.0)),
            "embed_resolved": embed_resolved,
            "rerank_resolved": rerank_resolved,
            "loaded": loaded,
            "models": descriptors,
        }
        if not (embed_resolved and rerank_resolved):
            resp["pull_hint"] = PULL_HINT
        return resp

    def _op_embed(self, payload: dict[str, Any]) -> dict[str, Any]:
        texts = payload.get("texts")
        if not isinstance(texts, list) or not texts or len(texts) > MAX_EMBED_ITEMS:
            return {
                "ok": False,
                "error": f"texts must be a non-empty list of at most {MAX_EMBED_ITEMS} strings",
            }
        if not all(isinstance(t, str) and len(t) <= MAX_TEXT_CHARS for t in texts):
            return {
                "ok": False,
                "error": f"all texts entries must be strings of at most {MAX_TEXT_CHARS} chars",
            }
        instruction = payload.get("instruction")
        if instruction is not None and (
            not isinstance(instruction, str) or len(instruction) > MAX_TEXT_CHARS
        ):
            return {"ok": False, "error": "instruction must be a bounded string or null"}
        try:
            with self._op_lock:
                vectors, spec, tokens = self.registry.embed(
                    texts,
                    model=self.embed_id,
                    instruction=instruction,
                )
                self._refresh_descriptors()
                _trim_mlx_cache_if_large()
        except Exception as err:
            print(
                f"gently-semantic-worker: embed failed ({err.__class__.__name__})",
                file=sys.stderr,
                flush=True,
            )
            return {"ok": False, "error": _safe_error(err)}
        dim = len(vectors[0]) if vectors else self.default_dim
        if dim <= 0 or any(len(v) != dim for v in vectors):
            return {"ok": False, "error": "embedding dimension mismatch across batch"}
        try:
            vectors_b64 = pack_f32_le_b64(vectors)
        except ValueError:
            return {"ok": False, "error": "non-finite embedding vector element"}
        return {
            "ok": True,
            "model_id": str(getattr(spec, "model_ref", self.embed_model)),
            "served_id": str(getattr(spec, "served_id", self.embed_id)),
            "dim": int(dim),
            "count": len(vectors),
            "tokens": int(tokens),
            "vectors_f32_b64": vectors_b64,
        }

    def _op_rerank(self, payload: dict[str, Any]) -> dict[str, Any]:
        query = payload.get("query")
        documents = payload.get("documents")
        if not isinstance(query, str) or not query.strip() or len(query) > MAX_TEXT_CHARS:
            return {
                "ok": False,
                "error": f"query must be a non-empty string of at most {MAX_TEXT_CHARS} chars",
            }
        if (
            not isinstance(documents, list)
            or not documents
            or len(documents) > MAX_RERANK_ITEMS
        ):
            return {
                "ok": False,
                "error": f"documents must be a non-empty list of at most {MAX_RERANK_ITEMS} strings",
            }
        if not all(isinstance(d, str) and len(d) <= MAX_TEXT_CHARS for d in documents):
            return {
                "ok": False,
                "error": f"all documents entries must be strings of at most {MAX_TEXT_CHARS} chars",
            }
        instruction = payload.get("instruction")
        if instruction is not None and (
            not isinstance(instruction, str) or len(instruction) > MAX_TEXT_CHARS
        ):
            return {"ok": False, "error": "instruction must be a bounded string or null"}
        try:
            with self._op_lock:
                scores, spec, tokens = self.registry.rerank(
                    query,
                    documents,
                    model=self.rerank_id,
                    instruction=instruction,
                )
                self._refresh_descriptors()
                _trim_mlx_cache_if_large()
        except Exception as err:
            print(
                f"gently-semantic-worker: rerank failed ({err.__class__.__name__})",
                file=sys.stderr,
                flush=True,
            )
            return {"ok": False, "error": _safe_error(err)}
        clean_scores: list[float] = []
        for s in scores:
            f = float(s)
            if not math.isfinite(f):
                return {"ok": False, "error": "non-finite rerank score"}
            clean_scores.append(f)
        return {
            "ok": True,
            "model_id": str(getattr(spec, "model_ref", self.rerank_model)),
            "served_id": str(getattr(spec, "served_id", self.rerank_id)),
            "tokens": int(tokens),
            "scores": clean_scores,
        }


def _safe_error(err: Exception) -> str:
    msg = str(err)
    if "is not cached" in msg or "is not available" in msg:
        return f"retrieval model checkpoint is not cached; run `{PULL_HINT}`"
    return f"retrieval backend error ({err.__class__.__name__})"


def ensure_owner_dir(directory: Path) -> None:
    if directory.is_symlink():
        raise RuntimeError(f"Socket parent must be a real directory: {directory}")
    directory.mkdir(parents=True, exist_ok=True)
    flags = os.O_RDONLY | os.O_CLOEXEC
    for attr in ("O_DIRECTORY", "O_NOFOLLOW"):
        flags |= getattr(os, attr, 0)
    try:
        dfd = os.open(directory, flags)
    except OSError:
        raise RuntimeError(f"Socket parent must be a real directory: {directory}") from None
    try:
        meta = os.fstat(dfd)
        if not stat.S_ISDIR(meta.st_mode):
            raise RuntimeError(f"Socket parent must be a real directory: {directory}")
        if meta.st_uid != os.geteuid():
            raise RuntimeError(f"Socket parent must be owned by current user: {directory}")
        os.fchmod(dfd, 0o700)
    finally:
        os.close(dfd)


def refuse_unsafe_socket_path(socket_path: Path) -> None:
    try:
        meta = socket_path.lstat()
    except FileNotFoundError:
        return
    if stat.S_ISLNK(meta.st_mode) or not stat.S_ISSOCK(meta.st_mode):
        raise RuntimeError(
            f"Refusing non-socket path at semantic socket location: {socket_path}"
        )
    if meta.st_uid != os.geteuid():
        raise RuntimeError(f"Semantic socket is not owned by current user: {socket_path}")
    socket_path.unlink()


def _argv_is_python_script(args: list[str], script_name: str) -> bool:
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


def _darwin_proc_args(pid: int) -> list[str] | None:
    if sys.platform != "darwin":
        return None
    try:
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
        args: list[str] = []
        for _ in range(argc):
            nxt = raw.find(b"\0", pos)
            if nxt < 0:
                break
            args.append(raw[pos:nxt].decode("utf-8", errors="ignore"))
            pos = nxt + 1
        return args or None
    except Exception:
        return None


def _pid_is_semantic_worker(pid: int) -> bool:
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
            return _argv_is_python_script(args, "gently-semantic-worker.py")
        except (OSError, ValueError):
            return False
    try:
        import subprocess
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
            return _argv_is_python_script(darwin_args, "gently-semantic-worker.py")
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
        m = re.match(r"^(?:(?P<prefix>[^\n]*?)[/\\])?gently-semantic-worker\.py(?:\s|$)", rest)
        if not m:
            return False
        prefix = m.group("prefix") or ""
        if re.search(r"\.(?:py|pyc|pyo|sh)\s", prefix, re.IGNORECASE):
            return False
        if re.search(r"\s[/\\]", prefix):
            return False
        return True
    except Exception:
        return False


def acquire_worker_lock(lock_path: Path, replace: bool = False) -> int:
    flags = os.O_CREAT | os.O_RDWR | os.O_CLOEXEC
    if hasattr(os, "O_NOFOLLOW"):
        flags |= os.O_NOFOLLOW
    try:
        fd = os.open(lock_path, flags, 0o600)
    except OSError:
        raise RuntimeError("Semantic worker lock path must be a private regular file.") from None
    try:
        meta = os.fstat(fd)
        if not stat.S_ISREG(meta.st_mode) or meta.st_uid != os.geteuid() or meta.st_nlink != 1:
            raise RuntimeError("Semantic worker lock path must be an owned regular file.")
        os.fchmod(fd, 0o600)
        try:
            fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            if not replace:
                raise RuntimeError(
                    "Another gently semantic worker is already running; stop it or pass --replace."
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
                        if not _pid_is_semantic_worker(pid):
                            raise RuntimeError(
                                "Lock file PID does not match a running gently semantic worker; refusing --replace."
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
                            "Timed out waiting for previous semantic worker to exit."
                        ) from None
                    time.sleep(0.05)
        os.lseek(fd, 0, os.SEEK_SET)
        os.ftruncate(fd, 0)
        os.write(fd, f"{os.getpid()}\n".encode("ascii"))
        return fd
    except Exception:
        os.close(fd)
        raise


def _peer_uid_matches(sock: socket.socket) -> bool:
    euid = os.geteuid()
    if sys.platform == "darwin":
        if _LIBC is None:
            return False
        try:
            uid = ctypes.c_uint32()
            gid = ctypes.c_uint32()
            if _LIBC.getpeereid(sock.fileno(), ctypes.byref(uid), ctypes.byref(gid)) == 0:
                return uid.value == euid
            return False
        except Exception:
            return False
    if hasattr(socket, "SO_PEERCRED"):
        try:
            raw = sock.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, struct.calcsize("iII"))
            _pid, uid, _gid = struct.unpack("iII", raw)
            return uid == euid
        except OSError:
            return False
    return False


class _UdsServer(socketserver.ThreadingMixIn, socketserver.UnixStreamServer):
    daemon_threads = True
    allow_reuse_address = True

    def __init__(self, server_address: str, handler_cls: type[socketserver.BaseRequestHandler], service: SemanticService) -> None:
        self.service = service
        self._conn_sem = threading.BoundedSemaphore(MAX_CONCURRENT_CONNS)
        super().__init__(server_address, handler_cls)

    def verify_request(self, request: Any, client_address: Any) -> bool:
        return _peer_uid_matches(request)

    def process_request(self, request: Any, client_address: Any) -> None:
        if not self._conn_sem.acquire(timeout=0.05):
            self.shutdown_request(request)
            return
        try:
            super().process_request(request, client_address)
        except Exception:
            self._conn_sem.release()
            raise

    def process_request_thread(self, request: Any, client_address: Any) -> None:
        try:
            super().process_request_thread(request, client_address)
        finally:
            self._conn_sem.release()


class _LineJsonHandler(socketserver.BaseRequestHandler):
    def handle(self) -> None:
        server: _UdsServer = self.server  # type: ignore[assignment]
        buf = bytearray()
        line_deadline = time.monotonic() + SOCKET_IO_TIMEOUT_S
        empty_lines = 0
        invalid_lines = 0
        while True:
            raw: bytes | None = None
            while True:
                nl = buf.find(b"\n")
                if nl >= 0:
                    if nl + 1 > MAX_REQUEST_BYTES:
                        self._safe_send_json({"ok": False, "error": "request exceeds 16 MiB limit"})
                        return
                    raw = bytes(buf[:nl + 1])
                    del buf[:nl + 1]
                    break
                if len(buf) > MAX_REQUEST_BYTES:
                    self._safe_send_json({"ok": False, "error": "request exceeds 16 MiB limit"})
                    return
                remaining = line_deadline - time.monotonic()
                if remaining <= 0:
                    return
                try:
                    self.request.settimeout(remaining)
                    chunk = self.request.recv(min(65536, MAX_REQUEST_BYTES + 1 - len(buf)))
                except (TimeoutError, BrokenPipeError, ConnectionResetError, OSError):
                    return
                if not chunk:
                    return
                buf.extend(chunk)
            if raw is None:
                return
            line = raw.strip()
            if not line:
                empty_lines += 1
                if empty_lines > 8:
                    return
                continue
            try:
                req = json.loads(line.decode("utf-8"))
            except Exception:
                invalid_lines += 1
                if not self._safe_send_json({"ok": False, "error": "invalid UTF-8 JSON request"}):
                    return
                if invalid_lines > 8:
                    return
                continue
            empty_lines = 0
            invalid_lines = 0
            resp = server.service.handle_request(req)
            if not self._safe_send_json(resp):
                return
            line_deadline = time.monotonic() + SOCKET_IO_TIMEOUT_S

    def _safe_send_json(self, resp: dict[str, Any]) -> bool:
        try:
            self.request.settimeout(SOCKET_IO_TIMEOUT_S)
            self._send_json(resp)
            return True
        except (TimeoutError, BrokenPipeError, ConnectionResetError, OSError):
            return False

    def _send_json(self, resp: dict[str, Any]) -> None:
        encoded = (json.dumps(resp, separators=(",", ":"), allow_nan=False) + "\n").encode("utf-8")
        self.request.sendall(encoded)


def check_socket(socket_path: Path, timeout: float = 5.0) -> dict[str, Any]:
    parent_meta = socket_path.parent.lstat()
    if (
        stat.S_ISLNK(parent_meta.st_mode)
        or not stat.S_ISDIR(parent_meta.st_mode)
        or parent_meta.st_uid != os.geteuid()
        or stat.S_IMODE(parent_meta.st_mode) != 0o700
    ):
        raise RuntimeError(f"Socket parent must be owned 0700 directory: {socket_path.parent}")
    meta = socket_path.lstat()
    if stat.S_ISLNK(meta.st_mode) or not stat.S_ISSOCK(meta.st_mode):
        raise RuntimeError(f"Not a Unix socket: {socket_path}")
    if meta.st_uid != os.geteuid() or stat.S_IMODE(meta.st_mode) != 0o600:
        raise RuntimeError(f"Socket permissions are not owner-only 0600: {socket_path}")
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as sock:
        sock.settimeout(timeout)
        sock.connect(str(socket_path))
        if not _peer_uid_matches(sock):
            raise RuntimeError(f"Unsafe semantic socket peer UID: {socket_path}")
        sock.sendall(b'{"op":"health"}\n')
        chunks: list[bytes] = []
        total = 0
        while True:
            chunk = sock.recv(65536)
            if not chunk:
                break
            total += len(chunk)
            if total > MAX_REQUEST_BYTES:
                raise RuntimeError("Socket health response exceeded size limit")
            chunks.append(chunk)
            if b"\n" in chunk:
                break
        line = b"".join(chunks).split(b"\n", 1)[0]
        return json.loads(line.decode("utf-8"))


def create_server(socket_path: Path, service: SemanticService) -> _UdsServer:
    ensure_owner_dir(socket_path.parent)
    refuse_unsafe_socket_path(socket_path)
    old_umask = os.umask(0o177)
    try:
        server = _UdsServer(str(socket_path), _LineJsonHandler, service)
        os.chmod(socket_path, 0o600)
        return server
    finally:
        os.umask(old_umask)


def start_idle_reaper(
    service: SemanticService,
    stop_event: threading.Event,
    idle_timeout_s: float,
) -> threading.Thread | None:
    if idle_timeout_s <= 0:
        return None
    interval = min(30.0, max(1.0, idle_timeout_s / 2.0))

    def _run() -> None:
        while not stop_event.wait(interval):
            try:
                with service._op_lock:
                    unload_idle = getattr(service.registry, "unload_idle", None)
                    if callable(unload_idle):
                        unload_idle()
                        service._refresh_descriptors()
            except Exception:
                pass

    thread = threading.Thread(target=_run, name="gently-semantic-reaper", daemon=True)
    thread.start()
    return thread


def main(argv: list[str] | None = None) -> int:
    os.umask(0o077)
    try:
        resource.setrlimit(resource.RLIMIT_CORE, (0, 0))
    except (ValueError, OSError):
        pass

    parser = argparse.ArgumentParser(description="Gently local MTPLX semantic retrieval worker")
    parser.add_argument("--socket", type=Path, default=default_socket_path())
    parser.add_argument("--embed-model", default=DEFAULT_EMBED_MODEL)
    parser.add_argument("--rerank-model", default=DEFAULT_RERANK_MODEL)
    parser.add_argument("--idle-timeout", type=float, default=DEFAULT_IDLE_TIMEOUT)
    parser.add_argument("--search-dir", action="append", default=[])
    parser.add_argument("--replace", action="store_true")
    parser.add_argument("--check", action="store_true")
    args = parser.parse_args(argv)

    if args.check:
        try:
            health = check_socket(args.socket)
        except Exception as err:
            print(f"gently semantic worker check failed: {err}", file=sys.stderr)
            return 1
        print(json.dumps(health, indent=2))
        return 0 if health.get("ok") else 1

    ensure_owner_dir(args.socket.parent)
    lock_path = args.socket.parent / f"{args.socket.name}.lock"
    lock_fd = acquire_worker_lock(lock_path, replace=args.replace)

    try:
        search_dirs = collect_search_dirs(args.search_dir)
        registry = build_default_registry(
            embed_model=args.embed_model,
            rerank_model=args.rerank_model,
            idle_timeout_s=args.idle_timeout,
            search_dirs=search_dirs,
        )
        service = SemanticService(
            registry,
            embed_model=args.embed_model,
            rerank_model=args.rerank_model,
        )
        server = create_server(args.socket, service)
    except Exception:
        os.close(lock_fd)
        raise

    bound_inode = args.socket.lstat().st_ino
    stop_event = threading.Event()
    start_idle_reaper(service, stop_event, args.idle_timeout)

    def _on_signal(signum: int, _frame: Any) -> None:
        stop_event.set()
        threading.Thread(target=server.shutdown, daemon=True).start()
        try:
            os.write(
                2,
                f"gently-semantic-worker: received signal {signum}, shutting down\n".encode("ascii", errors="ignore"),
            )
        except OSError:
            pass

    signal.signal(signal.SIGINT, _on_signal)
    signal.signal(signal.SIGTERM, _on_signal)
    if hasattr(signal, "SIGHUP"):
        signal.signal(signal.SIGHUP, _on_signal)

    print(
        f"gently-semantic-worker: listening pid={os.getpid()} socket={args.socket}",
        file=sys.stderr,
        flush=True,
    )

    try:
        server.serve_forever()
    finally:
        stop_event.set()
        server.server_close()
        with service._op_lock:
            unload_all = getattr(service.registry, "unload_all", None)
            if callable(unload_all):
                try:
                    unload_all()
                except Exception:
                    pass
        try:
            meta = args.socket.lstat()
            if stat.S_ISSOCK(meta.st_mode) and meta.st_ino == bound_inode:
                args.socket.unlink()
        except OSError:
            pass
        os.close(lock_fd)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
