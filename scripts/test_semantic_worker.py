import base64
from dataclasses import dataclass
import importlib.util
import json
import os
from pathlib import Path
import socket
import stat
import struct
import tempfile
import threading
import unittest

REPO = Path(__file__).resolve().parents[1]
SPEC = importlib.util.spec_from_file_location(
    "gently_semantic_worker",
    REPO / "scripts" / "gently-semantic-worker.py",
)
worker = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(worker)


@dataclass
class _MockSpec:
    served_id: str
    model_ref: str
    role: str


class _MockRegistry:
    def __init__(self, fail_message=None):
        self.idle_timeout_s = 900.0
        self.fail_message = fail_message

    def descriptors(self):
        return [
            {
                "id": worker.DEFAULT_EMBED_ID,
                "role": "embedding",
                "model_ref": worker.DEFAULT_EMBED_MODEL,
                "loaded": True,
                "resolved": self.fail_message is None,
            },
            {
                "id": worker.DEFAULT_RERANK_ID,
                "role": "rerank",
                "model_ref": worker.DEFAULT_RERANK_MODEL,
                "loaded": False,
                "resolved": self.fail_message is None,
            },
        ]

    def embed(self, texts, *, model=None, instruction=None):
        if self.fail_message:
            raise RuntimeError(f"{self.fail_message}: secret-input-must-not-echo")
        vectors = []
        for idx, text in enumerate(texts):
            v = [0.0] * 4
            v[idx % 4] = 1.0
            if "canary" in text:
                v[0] = 2.0
            norm = sum(x * x for x in v) ** 0.5
            vectors.append([x / norm for x in v])
        return (
            vectors,
            _MockSpec(model or worker.DEFAULT_EMBED_ID, worker.DEFAULT_EMBED_MODEL, "embedding"),
            sum(len(t.split()) for t in texts),
        )

    def rerank(self, query, documents, *, model=None, instruction=None):
        if self.fail_message:
            raise RuntimeError(self.fail_message)
        scores = [0.91 if "canary" in d else 0.04 for d in documents]
        return (
            scores,
            _MockSpec(model or worker.DEFAULT_RERANK_ID, worker.DEFAULT_RERANK_MODEL, "rerank"),
            len(query.split()) + sum(len(d.split()) for d in documents),
        )


def _uds_call(sock_path: Path, payload: bytes) -> dict:
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as client:
        client.connect(str(sock_path))
        try:
            client.sendall(payload)
            client.shutdown(socket.SHUT_WR)
        except OSError:
            pass
        buf = b""
        while b"\n" not in buf:
            try:
                chunk = client.recv(65536)
            except ConnectionResetError:
                if b"\n" in buf:
                    break
                raise
            if not chunk:
                break
            buf += chunk
        line = buf.split(b"\n", 1)[0]
        return json.loads(line.decode("utf-8"))


class SemanticWorkerTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.sock_dir = self.root / "sockdir"
        self.sock_path = self.sock_dir / "semantic.sock"
        self.service = worker.SemanticService(_MockRegistry(), default_dim=4)
        self.server = worker.create_server(self.sock_path, self.service)
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()
        self.addCleanup(self._stop_server)

    def _stop_server(self):
        self.server.shutdown()
        self.server.server_close()

    def test_socket_permissions_and_health(self):
        self.assertEqual(stat.S_IMODE(self.sock_dir.stat().st_mode), 0o700)
        self.assertEqual(stat.S_IMODE(self.sock_path.stat().st_mode), 0o600)
        health = worker.check_socket(self.sock_path)
        self.assertTrue(health["ok"])
        self.assertEqual(health["dim"], 4)
        self.assertTrue(health["embed_resolved"])
        self.assertTrue(health["rerank_resolved"])

    def test_refuses_symlink_and_regular_file_at_socket_path(self):
        symlink = self.root / "sym.sock"
        target = self.root / "target"
        target.write_text("do-not-delete")
        symlink.symlink_to(target)
        with self.assertRaises(RuntimeError):
            worker.refuse_unsafe_socket_path(symlink)
        self.assertEqual(target.read_text(), "do-not-delete")

        regular = self.root / "regular.sock"
        regular.write_text("keep-me")
        with self.assertRaises(RuntimeError):
            worker.refuse_unsafe_socket_path(regular)
        self.assertEqual(regular.read_text(), "keep-me")

    def test_embed_and_rerank_pack_f32_accurately(self):
        resp = _uds_call(
            self.sock_path,
            json.dumps(
                {"op": "embed", "texts": ["alpha canary", "beta"], "instruction": "inst"}
            ).encode()
            + b"\n",
        )
        self.assertTrue(resp["ok"])
        self.assertEqual(resp["dim"], 4)
        self.assertEqual(resp["count"], 2)
        raw_bytes = base64.b64decode(resp["vectors_f32_b64"])
        floats = struct.unpack("<8f", raw_bytes)
        norm0 = sum(x * x for x in floats[:4]) ** 0.5
        self.assertAlmostEqual(norm0, 1.0, places=5)
        self.assertAlmostEqual(floats[5], 1.0, places=5)

        rerank = _uds_call(
            self.sock_path,
            json.dumps({"op": "rerank", "query": "find", "documents": ["has canary", "noise"]}).encode()
            + b"\n",
        )
        self.assertTrue(rerank["ok"])
        self.assertAlmostEqual(rerank["scores"][0], 0.91, places=4)
        self.assertAlmostEqual(rerank["scores"][1], 0.04, places=4)

    def test_errors_are_structured_and_missing_checkpoint_gives_pull_hint(self):
        oversize = b"{" + b"a" * (worker.MAX_REQUEST_BYTES + 10) + b"}\n"
        resp = _uds_call(self.sock_path, oversize)
        self.assertFalse(resp["ok"])
        self.assertIn("exceeds", resp["error"])

        secret = "SUPER_SECRET_USER_PROMPT"
        missing_service = worker.SemanticService(
            _MockRegistry(fail_message="Model mlx-community/Qwen3-Embedding-0.6B-4bit-DWQ is not cached")
        )
        err_resp = missing_service.handle_request({"op": "embed", "texts": [secret]})
        self.assertFalse(err_resp["ok"])
        self.assertIn("mtplx pull", err_resp["error"])
        self.assertNotIn(secret, err_resp["error"])

        empty_exc_service = worker.SemanticService(_MockRegistry(fail_message=""))
        # Force RuntimeError() with empty string by calling _safe_error directly
        safe_empty = worker._safe_error(RuntimeError())
        self.assertEqual(safe_empty, "retrieval backend error (RuntimeError)")

        # Non-cached generic error must NOT echo raw exception details (like secret input)
        generic_err_service = worker.SemanticService(_MockRegistry(fail_message="tokenizer failure"))
        generic_resp = generic_err_service.handle_request({"op": "embed", "texts": [secret]})
        self.assertFalse(generic_resp["ok"])
        self.assertNotIn(secret, generic_resp["error"])
        self.assertNotIn("secret-input-must-not-echo", generic_resp["error"])

    def test_text_char_limit_accepts_full_docs_up_to_limit_and_rejects_oversize(self):
        service = worker.SemanticService(_MockRegistry(), default_dim=4)
        ok_resp = service.handle_request({"op": "embed", "texts": ["x" * worker.MAX_TEXT_CHARS]})
        self.assertTrue(ok_resp["ok"])
        too_long = service.handle_request({"op": "embed", "texts": ["x" * (worker.MAX_TEXT_CHARS + 1)]})
        self.assertFalse(too_long["ok"])
        self.assertIn("65536", too_long["error"])

        rr_ok = service.handle_request({
            "op": "rerank",
            "query": "test",
            "documents": ["d" * worker.MAX_TEXT_CHARS],
        })
        self.assertTrue(rr_ok["ok"])
        rr_long = service.handle_request({
            "op": "rerank",
            "query": "test",
            "documents": ["d" * (worker.MAX_TEXT_CHARS + 1)],
        })
        self.assertFalse(rr_long["ok"])

    def test_idle_reaper_calls_unload_idle_and_socket_checks_enforce_exact_modes(self):
        unloaded = threading.Event()

        class _IdleRegistry(_MockRegistry):
            def unload_idle(self):
                unloaded.set()

        idle_service = worker.SemanticService(_IdleRegistry(), default_dim=4)
        stop_event = threading.Event()
        thread = worker.start_idle_reaper(idle_service, stop_event, 2.0)
        self.assertIsNotNone(thread)
        self.assertTrue(unloaded.wait(timeout=3.0))
        stop_event.set()
        thread.join(timeout=2.0)

        # Socket permissions check must reject group/world readable sockets and wrong parent dir perms.
        os.chmod(self.sock_path, 0o644)
        try:
            with self.assertRaises(RuntimeError):
                worker.check_socket(self.sock_path)
        finally:
            os.chmod(self.sock_path, 0o600)

    def test_idle_timeout_and_broken_pipe_disconnect_do_not_crash_server(self):
        # Connect without sending anything and immediately close / timeout, then ensure
        # the server continues answering health checks cleanly.
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as s:
            s.connect(str(self.sock_path))
            s.sendall(b'{"op":"health"}')  # no newline -> EOF on close
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as s2:
            s2.connect(str(self.sock_path))
            s2.sendall(b'{"op":"health"}\n')
        health = worker.check_socket(self.sock_path)
        self.assertTrue(health["ok"])

        # Health returns cached descriptors even while _op_lock is held by an active inference call.
        self.assertTrue(self.service._op_lock.acquire(timeout=1.0))
        try:
            fast_health = worker.check_socket(self.sock_path, timeout=1.0)
            self.assertTrue(fast_health["ok"])
        finally:
            self.service._op_lock.release()

    def test_op_health_handles_descriptor_exceptions_without_leaking_lock(self):
        class _FailingDescRegistry(_MockRegistry):
            def descriptors(self):
                raise RuntimeError("descriptor probe failed")

        failing = worker.SemanticService(_FailingDescRegistry(), default_dim=4)
        resp = failing.handle_request({"op": "health"})
        self.assertFalse(resp["ok"])
        self.assertIn("health check failed", resp["error"])
        # Lock must be released in finally even on exception.
        acquired = failing._op_lock.acquire(blocking=False)
        self.assertTrue(acquired)
        failing._op_lock.release()

    def test_trim_mlx_cache_and_sequential_rerank_batches(self):
        # _trim_mlx_cache_if_large() is a safe no-op even when mlx is absent.
        worker._trim_mlx_cache_if_large()

        scores = []
        for batch in (
            ["has canary alpha", "noise one", "noise two", "noise three"],
            ["has canary beta", "noise four"],
        ):
            rr = _uds_call(
                self.sock_path,
                json.dumps({"op": "rerank", "query": "find", "documents": batch}).encode() + b"\n",
            )
            self.assertTrue(rr["ok"])
            scores.extend(rr["scores"])
        self.assertEqual(len(scores), 6)
        self.assertAlmostEqual(scores[0], 0.91, places=4)
        self.assertAlmostEqual(scores[4], 0.91, places=4)
        self.assertAlmostEqual(scores[5], 0.04, places=4)

    def test_replace_lock_refuses_to_signal_unrelated_pid(self):
        import fcntl
        import subprocess
        from unittest import mock

        lock_path = self.root / "worker.lock"
        # Hold flock with an unrelated child PID (current parent/dummy sleep) and ensure os.kill is not called.
        proc = subprocess.Popen(["sleep", "5"])
        try:
            with open(lock_path, "w+") as f:
                fcntl.flock(f.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
                f.write(f"{proc.pid}\n")
                f.flush()
                with mock.patch("os.kill") as mocked_kill:
                    with self.assertRaises(RuntimeError) as ctx:
                        worker.acquire_worker_lock(lock_path, replace=True)
                    self.assertIn("refusing --replace", str(ctx.exception))
                    mocked_kill.assert_not_called()
        finally:
            proc.terminate()
            proc.wait(timeout=2)

    def test_empty_line_flood_and_peer_uid_and_pid_identity_checks(self):
        from unittest import mock

        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as s:
            s.settimeout(2.0)
            s.connect(str(self.sock_path))
            s.sendall(b"\n" * 10)
            self.assertEqual(s.recv(1024), b"")

        health = worker.check_socket(self.sock_path)
        self.assertTrue(health["ok"])

        with mock.patch.object(worker, "_peer_uid_matches", return_value=False):
            with self.assertRaises(RuntimeError) as ctx:
                worker.check_socket(self.sock_path)
            self.assertIn("Unsafe semantic socket peer UID", str(ctx.exception))

        euid = os.geteuid()
        with mock.patch("pathlib.Path.exists", return_value=False):
            with mock.patch("subprocess.run", return_value=mock.Mock(returncode=0, stdout=f"{euid} grep gently-semantic-worker.py\n")):
                self.assertFalse(worker._pid_is_semantic_worker(12345))
            with mock.patch("subprocess.run", return_value=mock.Mock(returncode=0, stdout=f"{euid} grep /usr/bin/python3 gently-semantic-worker.py\n")):
                self.assertFalse(worker._pid_is_semantic_worker(12345))
            with mock.patch("subprocess.run", return_value=mock.Mock(returncode=0, stdout=f"{euid} python3 -c gently-semantic-worker.py\n")):
                self.assertFalse(worker._pid_is_semantic_worker(12345))
            with mock.patch("subprocess.run", return_value=mock.Mock(returncode=0, stdout=f"{euid} python3 -u -c gently-semantic-worker.py\n")):
                self.assertFalse(worker._pid_is_semantic_worker(12345))
            with mock.patch("subprocess.run", return_value=mock.Mock(returncode=0, stdout=f"{euid} python3 other.py gently-semantic-worker.py\n")):
                self.assertFalse(worker._pid_is_semantic_worker(12345))
            with mock.patch("subprocess.run", return_value=mock.Mock(returncode=0, stdout=f"{euid} python3 other.py /repo/scripts/gently-semantic-worker.py\n")):
                self.assertFalse(worker._pid_is_semantic_worker(12345))
            with mock.patch("subprocess.run", return_value=mock.Mock(returncode=0, stdout=f"{euid} python3 -um unittest /repo/scripts/gently-semantic-worker.py\n")):
                self.assertFalse(worker._pid_is_semantic_worker(12345))
            with mock.patch("subprocess.run", return_value=mock.Mock(returncode=0, stdout=f"{euid} python3 /usr/local/bin/pytest /repo/scripts/gently-semantic-worker.py\n")):
                self.assertFalse(worker._pid_is_semantic_worker(12345))
            with mock.patch("subprocess.run", return_value=mock.Mock(returncode=0, stdout=f"{euid + 1} python3 /repo/scripts/gently-semantic-worker.py\n")):
                self.assertFalse(worker._pid_is_semantic_worker(12345))
            with mock.patch("subprocess.run", return_value=mock.Mock(returncode=0, stdout=f"{euid} /usr/bin/python3 -u /tmp/repo with spaces/scripts/gently-semantic-worker.py --idle-timeout 900\n")):
                self.assertTrue(worker._pid_is_semantic_worker(12345))

        class _SecretErrRegistry(_MockRegistry):
            def descriptors(self):
                raise RuntimeError("secret-internal-path-must-not-leak")

        bad_health = worker.SemanticService(_SecretErrRegistry(), default_dim=4).handle_request({"op": "health"})
        self.assertFalse(bad_health["ok"])
        self.assertEqual(bad_health["error"], "health check failed (RuntimeError)")

        # Slow-loris 1-byte dribble must trip cumulative line deadline, AND valid persistent
        # connections reset their deadline between requests.
        import time
        with mock.patch.object(worker, "SOCKET_IO_TIMEOUT_S", 0.35):
            with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as slow:
                slow.settimeout(2.0)
                slow.connect(str(self.sock_path))
                closed = False
                for _ in range(8):
                    try:
                        slow.sendall(b"{")
                    except OSError:
                        closed = True
                        break
                    time.sleep(0.12)
                if not closed:
                    self.assertEqual(slow.recv(1024), b"")

            with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as reuse:
                reuse.settimeout(2.0)
                reuse.connect(str(self.sock_path))
                reuse.sendall(b'{"op":"health"}\n')
                first = reuse.makefile("rb").readline()
                self.assertTrue(json.loads(first)["ok"])
                time.sleep(0.45)  # exceed 0.35s total connection wall time, but wait before 2nd req?
                # Above waits 0.45s BEFORE req 2 -> deadline expired -> closed cleanly; now verify after slow handling:

        class _SlowFirstRegistry(_MockRegistry):
            def descriptors(self):
                time.sleep(0.4)
                return super().descriptors()

        slow_sock = self.root / "slow-reuse.sock"
        srv = worker.create_server(slow_sock, worker.SemanticService(_SlowFirstRegistry(), default_dim=4))
        t = threading.Thread(target=srv.serve_forever, daemon=True)
        t.start()
        try:
            with mock.patch.object(worker, "SOCKET_IO_TIMEOUT_S", 0.25):
                with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as persist:
                    persist.settimeout(2.0)
                    persist.connect(str(slow_sock))
                    rfile = persist.makefile("rb")
                    persist.sendall(b'{"op":"health"}\n')
                    r1 = json.loads(rfile.readline())
                    self.assertTrue(r1["ok"])
                    # Request 1 took 0.4s (> 0.25s); deadline was reset so Request 2 still succeeds!
                    persist.sendall(b'{"op":"health"}\n')
                    r2 = json.loads(rfile.readline())
                    self.assertTrue(r2["ok"])
        finally:
            srv.shutdown()
            srv.server_close()
            t.join(timeout=2)


if __name__ == "__main__":
    unittest.main()
