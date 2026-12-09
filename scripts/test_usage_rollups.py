"""Token usage end to end: real `gently hook` capture of invented Claude
transcripts and Codex PostModelRequest payloads, real `gently export` into a
real Wrangler/workerd/D1 collector with this tree's schema and migrations, then
`gently usage`, `gently turns` and the MCP `token_usage` tool against it.

Needs a built target/debug/gently, Node, and `npm ci` in worker/; skipped
otherwise. Uses a temporary HOME, state and D1 only. Every value is invented."""

import json
import os
from pathlib import Path
import shutil
import signal
import socket
import subprocess
import tempfile
import time
import unittest
import urllib.error
import urllib.request

REPO = Path(__file__).resolve().parents[1]
BINARY = REPO / "target/debug/gently"
WRANGLER = REPO / "worker/node_modules/wrangler/bin/wrangler.js"
NODE = shutil.which("node")
INGEST, READ = "invented-usage-ingest", "invented-usage-read"
STAMP = "2026-11-30T12:00:{:02d}.000Z"


def transcript_line(message_id, model, input_tokens, read, write_1h, output, second):
    """A Claude Code 2.1.332 assistant line; content is invented."""
    return json.dumps({
        "type": "assistant", "timestamp": STAMP.format(second), "requestId": "req_" + message_id,
        "sessionId": "e2e-claude", "uuid": "u-" + message_id,
        "message": {"model": model, "id": message_id, "role": "assistant",
                    "content": [{"type": "text", "text": "invented reply"}], "stop_reason": "end_turn",
                    "usage": {"input_tokens": input_tokens, "output_tokens": output,
                              "cache_read_input_tokens": read, "cache_creation_input_tokens": write_1h,
                              "cache_creation": {"ephemeral_5m_input_tokens": 0,
                                                 "ephemeral_1h_input_tokens": write_1h}}},
    })


def codex_request(request_id, input_tokens, cached, output, reasoning):
    """A Codex 0.172.0 PostModelRequest input; values invented."""
    return {"hook_event_name": "PostModelRequest", "kind": "sampling", "request_id": request_id,
            "attempt_number": 1, "session_id": "e2e-codex", "thread_id": "e2e-codex", "turn_id": "codex-turn-1",
            "cwd": "/invented/beta", "transcript_path": None, "model": "model-codex", "status": "completed",
            "error": None, "response_id": "resp-" + request_id,
            "token_usage": {"input_tokens": input_tokens, "cached_input_tokens": cached,
                            "cache_write_input_tokens": 0, "output_tokens": output,
                            "reasoning_output_tokens": reasoning, "total_tokens": input_tokens + output}}


@unittest.skipUnless(BINARY.is_file() and NODE and WRANGLER.is_file(),
                     "needs target/debug/gently, Node and worker/node_modules")
class UsageRollupsEndToEnd(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.temporary = tempfile.TemporaryDirectory(prefix="gently-usage-e2e-")
        cls.root = Path(cls.temporary.name)
        home = cls.root / "home"
        home.mkdir()
        cls.env = {"HOME": str(home), "PATH": os.pathsep.join([str(Path(NODE).parent), "/usr/bin", "/bin"]),
                   "WRANGLER_SEND_METRICS": "false", "WRANGLER_WRITE_LOGS": "false", "WRANGLER_LOG": "error",
                   "NO_COLOR": "1"}
        hosts = [{"token": INGEST, "tenant_id": "lab", "device_id": "capture", "capabilities": ["ingest"]},
                 {"token": READ, "tenant_id": "lab", "device_id": "reader", "capabilities": ["read"]}]
        worker_env = {**cls.env, "GENTLY_HOSTS": json.dumps(hosts)}
        d1 = ["--local", "--config", str(REPO / "worker/wrangler.local.toml"), "--persist-to", str(cls.root / "d1")]
        cls.run_ok([NODE, WRANGLER, "d1", "execute", "gently", *d1, "--file", str(REPO / "worker/schema.sql")],
                   worker_env, REPO / "worker")
        cls.run_ok([NODE, WRANGLER, "d1", "migrations", "apply", "gently", *d1], worker_env, REPO / "worker")
        with socket.socket() as sock:
            sock.bind(("127.0.0.1", 0))
            port = sock.getsockname()[1]
        cls.base = "http://127.0.0.1:" + str(port)
        cls.log = (cls.root / "worker.log").open("wb")
        cls.worker = subprocess.Popen(
            [NODE, str(WRANGLER), "dev", "--config", str(REPO / "worker/wrangler.local.toml"), "--local",
             "--ip", "127.0.0.1", "--port", str(port), "--inspector-port", "0", "--persist-to",
             str(cls.root / "d1"), "--env-file", "/dev/null"],
            env=worker_env, cwd=REPO / "worker", stdout=cls.log, stderr=cls.log, start_new_session=True)
        deadline = time.monotonic() + 60
        while not cls.ready():
            if cls.worker.poll() is not None or time.monotonic() > deadline:
                cls.tearDownClass()
                raise RuntimeError("Wrangler did not become ready")
            time.sleep(0.2)
        cls.state = cls.root / "state"
        cls.state.mkdir()
        (cls.state / "config.toml").write_text(
            f'collector_url = "{cls.base}"\nprefer_quic = false\ntenant_id = "lab"\n'
            'device_id = "capture"\nexport_timeout_secs = 5\nquery_timeout_secs = 10\n')
        # Claude transcript usage is read only once the owner opts in.
        cls.gently_env = {**cls.env, "GENTLY_STATE_DIR": str(cls.state), "GENTLY_CAPTURE_RAW_VALUES": "0",
                          "GENTLY_CAPTURE_USAGE": "1"}

    @classmethod
    def tearDownClass(cls):
        for sig in (signal.SIGTERM, signal.SIGKILL):
            try:
                os.killpg(cls.worker.pid, sig)
                cls.worker.wait(timeout=5)
                break
            except (ProcessLookupError, subprocess.TimeoutExpired):
                continue
        cls.log.close()
        cls.temporary.cleanup()

    @classmethod
    def ready(cls):
        request = urllib.request.Request(cls.base + "/v1/query?tenant_id=lab&op=traces",
                                         headers={"Authorization": "Bearer " + READ})
        try:
            with urllib.request.urlopen(request, timeout=2) as response:
                return response.status == 200
        except (OSError, urllib.error.URLError):
            return False

    @staticmethod
    def run_ok(args, env, cwd=REPO, stdin=None):
        result = subprocess.run([str(a) for a in args], env=env, cwd=cwd, input=stdin,
                                capture_output=True, timeout=120)
        if result.returncode != 0:
            raise AssertionError(f"{Path(str(args[0])).name} {args[1:3]} exited {result.returncode}: "
                                 f"{result.stderr.decode(errors='replace')[-2000:]}")
        return result.stdout.decode()

    def gently(self, *args, token=READ, stdin=None):
        return self.run_ok([BINARY, *args], {**self.gently_env, "GENTLY_TOKEN": token}, stdin=stdin)

    def hook(self, harness, payload):
        self.run_ok([BINARY, "hook", "--harness", harness], self.gently_env, stdin=json.dumps(payload).encode())

    def usage(self, *args):
        return json.loads(self.gently("usage", "--json", *args))

    def mcp(self, arguments):
        requests = [
            {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
                "protocolVersion": "2025-06-18", "capabilities": {},
                "clientInfo": {"name": "invented-e2e", "version": "1"}}},
            {"jsonrpc": "2.0", "method": "notifications/initialized"},
            {"jsonrpc": "2.0", "id": 2, "method": "tools/call",
             "params": {"name": "token_usage", "arguments": arguments}},
        ]
        output = self.gently("mcp", stdin="".join(json.dumps(r) + "\n" for r in requests).encode())
        result = json.loads(output.splitlines()[-1])["result"]
        self.assertFalse(result["isError"], result)
        return result["content"][0]["text"]

    def test_usage_end_to_end(self):
        # Before any capture: no data is said so, not shown as zeros.
        empty = self.usage()
        self.assertFalse(empty["recorded"])
        self.assertIn("No token usage has been recorded", empty["note"])
        self.assertIn("No token usage has been recorded", self.gently("usage"))

        main, child = self.root / "e2e-main.jsonl", self.root / "e2e-agent.jsonl"
        main.write_text("\n".join([
            transcript_line("msg_m1", "model-claude", 3, 150_000, 2_000, 40, 1),
            transcript_line("msg_m1", "model-claude", 3, 150_000, 2_000, 41, 2),
            transcript_line("msg_m2", "model-claude", 5, 250_000, 0, 60, 3),
        ]) + "\n")
        child.write_text(transcript_line("msg_c1", "model-claude-small", 7, 20_000, 0, 9, 4) + "\n")
        common = {"session_id": "e2e-claude", "cwd": "/invented/alpha"}
        self.hook("claude", {"hook_event_name": "UserPromptSubmit", "prompt_id": "p1", **common})
        self.hook("claude", {"hook_event_name": "SubagentStart", "prompt_id": "p1", "agent_id": "a1",
                             "agent_type": "Explore", **common})
        self.hook("claude", {"hook_event_name": "SubagentStop", "prompt_id": "p1", "agent_id": "a1",
                             "agent_type": "Explore", "agent_transcript_path": str(child),
                             "stop_hook_active": False, **common})
        self.hook("claude", {"hook_event_name": "Stop", "prompt_id": "p1", "transcript_path": str(main),
                             "stop_hook_active": False, **common})
        for request in [codex_request("q1", 1_200, 1_000, 80, 30), codex_request("q2", 300, 0, 10, 0)]:
            self.hook("codex", request)
        # A retried hook re-reports q1: it must not count twice.
        self.hook("codex", codex_request("q1", 1_200, 1_000, 80, 30))
        self.gently("export", token=INGEST)
        # Re-delivery of everything already stored changes nothing.
        self.hook("claude", {"hook_event_name": "Stop", "prompt_id": "p1", "transcript_path": str(main),
                             "stop_hook_active": False, **common})
        self.gently("export", token=INGEST)

        by_model = self.usage("--by", "model", "--order", "key")
        self.assertTrue(by_model["recorded"])
        self.assertEqual([(g["model"], g["calls"]) for g in by_model["groups"]],
                         [("model-claude", 2), ("model-claude-small", 1), ("model-codex", 2)])
        claude = by_model["groups"][0]
        self.assertEqual((claude["input_tokens"], claude["cache_read_tokens"], claude["cache_write_tokens"],
                          claude["cache_write_1h_tokens"], claude["output_tokens"]), (8, 400_000, 2_000, 2_000, 101))
        self.assertEqual((claude["calls_over_100k"], claude["calls_over_200k"], claude["prompt_tokens_max"]),
                         (2, 1, 250_005))
        codex = by_model["groups"][2]
        # Codex input includes cached input: 1,200 - 1,000 + 300 uncached.
        self.assertEqual((codex["input_tokens"], codex["cache_read_tokens"], codex["output_tokens"],
                          codex["reasoning_tokens"]), (500, 1_000, 90, 30))
        self.assertEqual(by_model["totals"]["calls"], 5)

        agents = self.usage("--by", "agent_type", "--order", "key")
        self.assertEqual([(g["agent_type"], g["calls"]) for g in agents["groups"]], [("Explore", 1), ("main", 4)])
        self.assertEqual(self.usage("--agent", "subagent")["totals"]["calls"], 1)
        sessions = self.usage("--by", "session,cwd", "--order", "cache_read", "--limit", "1")
        self.assertEqual(sessions["groups"][0]["session_id"], "e2e-claude")
        self.assertEqual(sessions["groups"][0]["cwd"], "/invented/alpha")
        self.assertTrue(sessions["truncated"])
        days = self.usage("--by", "day", "--harness", "claude-code")
        self.assertEqual([g["day"] for g in days["groups"]], ["2026-11-30"])

        # Weighted by the owner's own price table, folded back to sessions.
        prices = self.root / "prices.json"
        prices.write_text(json.dumps({"usd_per_million_tokens": {
            "model-claude*": {"input": 3, "cache_read": 0.3, "cache_write_5m": 3.75, "cache_write_1h": 6, "output": 15},
            "model-codex": {"input": 1, "cache_read": 0.1, "cache_write_5m": 1, "cache_write_1h": 1, "output": 8}}}))
        priced = self.usage("--by", "session", "--order", "cost", "--prices", prices)
        self.assertEqual(priced["pricing"], {"source": "configured", "unpriced_models": [], "unpriced_calls": 0})
        self.assertEqual([g["session_id"] for g in priced["groups"]], ["e2e-claude", "e2e-codex"])
        claude_usd = (8 * 3 + 7 * 3 + 400_000 * 0.3 + 20_000 * 0.3 + 2_000 * 6 + 101 * 15 + 9 * 15) / 1e6
        self.assertAlmostEqual(priced["groups"][0]["estimated_usd"], claude_usd, places=9)
        self.assertAlmostEqual(priced["totals"]["estimated_usd"],
                               claude_usd + (500 * 1 + 1_000 * 0.1 + 90 * 8) / 1e6, places=9)
        table = self.gently("usage", "--by", "model", "--prices", prices)
        self.assertIn("Estimated USD (configured prices)", table)
        self.assertIn("cache read 421.0k", table)

        # Per-turn usage on turns, and the MCP tool with a jq filter.
        traces = json.loads(self.gently("traces", "--json", "--harness", "codex"))
        self.assertEqual(traces[0]["usage"]["calls"], 2)
        turns = json.loads(self.gently("turns", traces[0]["trace_id"], "--json"))
        self.assertEqual([(t["turn_id"], t["usage"]["calls"]) for t in turns if t["usage"]], [("codex-turn-1", 2)])
        text = self.mcp({"group_by": "harness", "order": "key", "jq": ".groups | map({harness, calls})"})
        self.assertEqual(json.loads(text), [{"harness": "claude-code", "calls": 3}, {"harness": "codex", "calls": 2}])
        default = json.loads(self.mcp({}))
        self.assertLess(len(json.dumps(default)), 8_000)
        self.assertNotIn("estimated_usd", default["totals"])


if __name__ == "__main__":
    unittest.main()
