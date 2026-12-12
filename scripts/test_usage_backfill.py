"""`gently usage backfill` end to end: invented Claude transcripts and Codex
rollouts on disk, the real `gently hook` and `gently usage backfill` into
temporary stores, `gently export` into a real Wrangler/workerd/D1 collector
with this tree's schema and migrations, and assertions on the stored spans
and the collector's `usage_counted` view.

Needs a built target/debug/gently, Node, and `npm ci` in worker/; skipped
otherwise. Uses a temporary HOME, states, D1 and harness directories only.
Every value is invented."""

from datetime import datetime, timedelta, timezone
import json
import os
from pathlib import Path
import shutil
import signal
import socket
import sqlite3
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
ZSTD = shutil.which("zstd")
INGEST, READ = "invented-backfill-ingest", "invented-backfill-read"
CONTENT = "invented private reply"

try:
    from compression import zstd as zstd_module
except ImportError:
    zstd_module = None


def stamp(moment):
    return moment.strftime("%Y-%m-%dT%H:%M:%S.") + f"{moment.microsecond // 1000:03d}Z"


def claude_line(session, message_id, at, cwd, output=10, agent=None, read=1_000, write_5m=0, write_1h=0):
    """A Claude Code 2.1.332 assistant line."""
    line = {"type": "assistant", "timestamp": stamp(at), "requestId": "req_" + message_id, "sessionId": session,
            "cwd": cwd, "isSidechain": bool(agent), "uuid": f"u-{message_id}-{output}",
            "message": {"model": "model-claude", "id": message_id, "role": "assistant",
                        "content": [{"type": "text", "text": CONTENT}], "stop_reason": "end_turn",
                        "usage": {"input_tokens": 3, "output_tokens": output, "cache_read_input_tokens": read,
                                  "cache_creation_input_tokens": write_5m + write_1h,
                                  "cache_creation": {"ephemeral_5m_input_tokens": write_5m,
                                                     "ephemeral_1h_input_tokens": write_1h},
                                  "output_tokens_details": {"thinking_tokens": 2}}}}
    if agent:
        line["agentId"] = agent
    return json.dumps(line) + "\n"


def usage(input_tokens, cached, output=7, reasoning=3):
    return {"input_tokens": input_tokens, "cached_input_tokens": cached, "cache_write_input_tokens": 0,
            "output_tokens": output, "reasoning_output_tokens": reasoning, "total_tokens": input_tokens + output}


def codex_hook(session, response_id, counts, turn="bf-turn-1", thread=None, agent_type=None):
    """A Codex 0.172.0 PostModelRequest input."""
    payload = {"hook_event_name": "PostModelRequest", "kind": "sampling", "request_id": "req-" + response_id,
               "attempt_number": 1, "session_id": session, "thread_id": thread or session, "turn_id": turn,
               "cwd": "/invented/codex", "transcript_path": None, "model": "model-codex", "status": "completed",
               "error": None, "response_id": response_id, "token_usage": counts}
    if thread:
        payload.update(agent_id=thread, agent_type=agent_type)
    return payload


def rollout_meta(thread, session, source, at, cwd="/invented/codex"):
    return {"timestamp": stamp(at), "type": "session_meta",
            "payload": {"id": thread, "session_id": session, "cwd": cwd, "source": source,
                        "base_instructions": {"text": CONTENT}}}


def rollout_turn(turn, at, model="model-codex", effort="high", cwd="/invented/codex"):
    return {"timestamp": stamp(at), "type": "turn_context",
            "payload": {"turn_id": turn, "cwd": cwd, "model": model, "effort": effort,
                        "collaboration_mode": {"settings": {"developer_instructions": CONTENT}}}}


def rollout_record(thread, session, turn, response_id, counts, at):
    return {"timestamp": stamp(at), "type": "token_usage_record",
            "payload": {"thread_id": thread, "turn_id": turn, "session_id": session, "response_id": response_id,
                        "usage": counts, "turn_token_usage": counts, "thread_token_usage": counts}}


def token_count(total, last, at):
    """A running total, as forked and guardian threads inherit it: never usage."""
    return {"timestamp": stamp(at), "type": "event_msg",
            "payload": {"type": "token_count", "info": {"total_token_usage": total, "last_token_usage": last}}}


def write_rollout(path, lines, compress=False):
    text = "".join(json.dumps(line) + "\n" for line in lines).encode()
    path.parent.mkdir(parents=True, exist_ok=True)
    if not compress:
        path.write_bytes(text)
        return path
    target = path.with_name(path.name + ".zst")
    if zstd_module:
        target.write_bytes(zstd_module.compress(text))
    else:
        subprocess.run([ZSTD, "-q", "-o", str(target)], input=text, check=True)
    return target


def store_path(state):
    """The local store of the configured tenant and device."""
    return state / "tenants" / "lab" / "devices" / "capture" / "state.db"


@unittest.skipUnless(BINARY.is_file() and NODE and WRANGLER.is_file(),
                     "needs target/debug/gently, Node and worker/node_modules")
class UsageBackfillEndToEnd(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.temporary = tempfile.TemporaryDirectory(prefix="gently-usage-backfill-")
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
        cls.db = next(path for path in (cls.root / "d1").rglob("*.sqlite")
                      if "D1DatabaseObject" in str(path) and path.name != "metadata.sqlite")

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
                                capture_output=True, timeout=180)
        if result.returncode != 0:
            raise AssertionError(f"{Path(str(args[0])).name} {args[1:3]} exited {result.returncode}: "
                                 f"{result.stderr.decode(errors='replace')[-2000:]}")
        return result.stdout.decode()

    # --- Fixtures -------------------------------------------------------------

    def setUp(self):
        self.case = Path(tempfile.mkdtemp(prefix=self._testMethodName[:40] + "-", dir=self.root))
        self.claude = self.case / "claude"
        self.codex = self.case / "codex"
        self.gemini = self.case / "gemini"
        (self.claude / "projects").mkdir(parents=True)
        (self.codex / "sessions").mkdir(parents=True)
        (self.gemini / "antigravity-cli" / "brain").mkdir(parents=True)

    def state(self, name="state"):
        """A fresh local store: another run of the same device."""
        state = self.case / name
        state.mkdir(mode=0o700)
        (state / "config.toml").write_text(
            f'collector_url = "{self.base}"\nprefer_quic = false\ntenant_id = "lab"\n'
            'device_id = "capture"\nexport_timeout_secs = 10\nquery_timeout_secs = 10\n')
        return state

    def gently_env(self, state, token=None):
        env = {**self.env, "GENTLY_STATE_DIR": str(state), "GENTLY_CAPTURE_RAW_VALUES": "0",
               "GENTLY_CAPTURE_USAGE": "1"}
        if token:
            env["GENTLY_TOKEN"] = token
        return env

    def hook(self, state, harness, payload):
        self.run_ok([BINARY, "hook", "--harness", harness], self.gently_env(state),
                    stdin=json.dumps(payload).encode())

    def export(self, state):
        self.run_ok([BINARY, "export"], self.gently_env(state, INGEST))
        self.assertEqual(self.outbox(state), [])

    def backfill(self, state, *args, check=True):
        command = [str(BINARY), "usage", "backfill", "--json", "--claude-dir", str(self.claude),
                   "--codex-home", str(self.codex), "--gemini-dir", str(self.gemini), *args]
        done = subprocess.run(command, env=self.gently_env(state), capture_output=True, timeout=180)
        if check:
            self.assertIn(done.returncode, (0, 3), done.stderr.decode(errors="replace"))
        report = json.loads(done.stdout) if done.stdout.strip() else None
        self.assertNotIn(CONTENT, done.stdout.decode() + done.stderr.decode())
        return done.returncode, report

    def project(self, name):
        path = self.claude / "projects" / name
        path.mkdir(parents=True, exist_ok=True)
        return path

    def subagent(self, project, session, agent, agent_type, lines, workflow=None):
        folder = project / session / "subagents"
        if workflow:
            folder = folder / "workflows" / workflow
        folder.mkdir(parents=True, exist_ok=True)
        (folder / f"agent-{agent}.meta.json").write_text(json.dumps(
            {"agentType": agent_type, "description": CONTENT, "toolUseId": "toolu_invented"}))
        path = folder / f"agent-{agent}.jsonl"
        path.write_text("".join(lines))
        return path

    # --- Reading results ------------------------------------------------------

    @staticmethod
    def outbox(state):
        conn = sqlite3.connect(f"file:{store_path(state)}?mode=ro", uri=True)
        try:
            return [row[0] for row in conn.execute("SELECT span_json FROM outbox ORDER BY id")]
        finally:
            conn.close()

    def query(self, sql, *params):
        conn = sqlite3.connect(f"file:{self.db}?mode=ro", uri=True)
        conn.row_factory = sqlite3.Row
        try:
            return [dict(row) for row in conn.execute(sql, params)]
        finally:
            conn.close()

    def counted(self, session):
        return {row["call_key"]: row for row in self.query(
            "SELECT * FROM usage_counted WHERE session_id = ? ORDER BY call_key", session)}

    def spans(self, session):
        """model_request spans of a session, by their response key, with attrs as a dict."""
        found = {}
        for row in self.query("SELECT span_id, parent_span_id, turn_id, attrs_json, start_unix_nano "
                              "FROM spans WHERE name = 'model_request' AND session_id = ?", session):
            attrs = {a["key"]: a["value"].get("stringValue") for a in json.loads(row["attrs_json"])}
            key = attrs.get("gently.message.id") or attrs.get("gently.response_id")
            found.setdefault(key, []).append({**row, "attrs": attrs})
        return found

    @staticmethod
    def harness(report, name):
        return next(h for h in report["harnesses"] if h["harness"] == name)

    # --- Claude ---------------------------------------------------------------

    def test_claude_live_then_backfill_keeps_the_live_attribution(self):
        live = self.state("live")
        session, cwd = "bf-claude-live", "/invented/live"
        project = self.project("-invented-live")
        main = project / f"{session}.jsonl"
        self.hook(live, "claude", {"hook_event_name": "UserPromptSubmit", "prompt_id": "p1",
                                   "session_id": session, "cwd": cwd})
        at = datetime.now(timezone.utc) + timedelta(seconds=1)
        main.write_text(claude_line(session, "msg_l1", at, cwd, output=5)
                        + claude_line(session, "msg_l1", at + timedelta(seconds=1), cwd, output=9)
                        + claude_line(session, "msg_l2", at + timedelta(seconds=2), cwd))
        child = self.subagent(project, session, "bfa1", "Explore",
                              [claude_line(session, "msg_l3", at + timedelta(seconds=3), cwd, agent="bfa1")])
        common = {"session_id": session, "cwd": cwd, "prompt_id": "p1"}
        self.hook(live, "claude", {"hook_event_name": "SubagentStart", "agent_id": "bfa1",
                                   "agent_type": "Explore", **common})
        self.hook(live, "claude", {"hook_event_name": "SubagentStop", "agent_id": "bfa1", "agent_type": "Explore",
                                   "agent_transcript_path": str(child), "stop_hook_active": False, **common})
        self.hook(live, "claude", {"hook_event_name": "Stop", "transcript_path": str(main),
                                   "stop_hook_active": False, **common})
        self.export(live)
        before = self.spans(session)

        # The same store already read both transcripts: nothing to queue.
        code, report = self.backfill(live)
        self.assertEqual(code, 3)
        claude = self.harness(report, "claude-code")
        self.assertEqual((claude["responses"]["found"], claude["responses"]["already_recorded"]), (3, 3))
        self.assertEqual(self.outbox(live), [])

        # Another store sends every response again, as backfilled originals.
        code, report = self.backfill(self.state("other"))
        self.assertEqual(code, 0)
        self.export(self.case / "other")
        after = self.spans(session)
        self.assertEqual(after, before)
        self.assertEqual(set(after), {"msg_l1", "msg_l2", "msg_l3"})
        for key, (span,) in after.items():
            self.assertIsNotNone(span["turn_id"], key)
            self.assertNotIn("gently.usage.backfill", span["attrs"])
        self.assertEqual(after["msg_l1"][0]["attrs"]["gently.usage.output_tokens"], "9")
        self.assertEqual(after["msg_l3"][0]["attrs"]["gently.agent_type"], "Explore")
        self.assertEqual(len(self.counted(session)), 3)

    def test_claude_backfill_then_live_replaces_it_and_continues_from_the_cursor(self):
        state = self.state()
        session, cwd = "bf-claude-later", "/invented/later"
        project = self.project("-invented-later")
        main = project / f"{session}.jsonl"
        at = datetime.now(timezone.utc) - timedelta(minutes=5)
        main.write_text(claude_line(session, "msg_b1", at, cwd))
        child = self.subagent(project, session, "bfb1", "Plan",
                              [claude_line(session, "msg_b2", at + timedelta(seconds=1), cwd, agent="bfb1")])
        code, report = self.backfill(state)
        self.assertEqual(code, 0)
        self.assertEqual(self.harness(report, "claude-code")["responses"]["to_record"], 2)
        self.export(state)
        stored = self.spans(session)
        self.assertEqual(stored["msg_b1"][0]["attrs"]["gently.usage.backfill"], "original")
        self.assertEqual(stored["msg_b2"][0]["attrs"]["gently.agent_id"], "bfb1")
        self.assertEqual(stored["msg_b2"][0]["attrs"]["gently.agent_type"], "Plan")
        self.assertIsNone(stored["msg_b1"][0]["turn_id"], "no turn was ever recorded for it")

        # The session continues live: its subagent stops (read from the start,
        # replacing the backfill) and a new response follows the cursor.
        common = {"session_id": session, "cwd": cwd, "prompt_id": "p9"}
        self.hook(state, "claude", {"hook_event_name": "UserPromptSubmit", **common})
        later = datetime.now(timezone.utc) + timedelta(seconds=1)
        with main.open("a") as stream:
            stream.write(claude_line(session, "msg_b3", later, cwd))
        self.hook(state, "claude", {"hook_event_name": "SubagentStop", "agent_id": "bfb1", "agent_type": "Plan",
                                    "agent_transcript_path": str(child), "stop_hook_active": False, **common})
        self.hook(state, "claude", {"hook_event_name": "Stop", "transcript_path": str(main),
                                    "stop_hook_active": False, **common})
        queued = [span for row in self.outbox(state) for rs in json.loads(row)["resourceSpans"]
                  for ss in rs["scopeSpans"] for span in ss["spans"] if span["name"] == "model_request"]
        keys = sorted(next(a["value"]["stringValue"] for a in span["attributes"] if a["key"] == "gently.message.id")
                      for span in queued)
        self.assertEqual(keys, ["msg_b2", "msg_b3"], "the backfilled main lines are not read again")
        self.export(state)
        stored = self.spans(session)
        self.assertEqual({key: len(spans) for key, spans in stored.items()}, {"msg_b1": 1, "msg_b2": 1, "msg_b3": 1})
        self.assertNotIn("gently.usage.backfill", stored["msg_b2"][0]["attrs"], "live replaced the backfill")
        self.assertEqual(stored["msg_b2"][0]["attrs"]["gently.agent_type"], "Plan")
        self.assertIsNotNone(stored["msg_b3"][0]["turn_id"])
        self.assertEqual(len(self.counted(session)), 3)

    def test_forks_copies_subagents_and_workflow_agents(self):
        original, fork, gone = "bf-orig", "bf-a-fork", "bf-gone"
        project = self.project("-invented-fork")
        at = datetime.now(timezone.utc) - timedelta(hours=1)
        (project / f"{original}.jsonl").write_text(
            claude_line(original, "msg_o1", at, "/invented/orig")
            + claude_line(original, "msg_o2", at + timedelta(seconds=1), "/invented/orig", output=20))
        # The fork sorts first and copies the original's lines, keeping their
        # sessionId, plus one of a session whose transcript is gone.
        (project / f"{fork}.jsonl").write_text(
            claude_line(original, "msg_o1", at, "/invented/orig")
            + claude_line(original, "msg_o2", at + timedelta(seconds=1), "/invented/orig", output=20)
            + claude_line(gone, "msg_g1", at - timedelta(days=1), "/invented/gone")
            + claude_line(fork, "msg_f1", at + timedelta(minutes=1), "/invented/fork"))
        self.subagent(project, original, "bfa", "Explore",
                      [claude_line(original, "msg_a1", at + timedelta(seconds=2), "/invented/orig", agent="bfa",
                                   write_5m=300)])
        self.subagent(project, original, "bfw", "workflow-subagent",
                      [claude_line(original, "msg_w1", at + timedelta(seconds=3), "/invented/orig", agent="bfw")],
                      workflow="wf_invented")
        (project / original / "subagents" / "workflows" / "wf_invented" / "journal.jsonl").write_text(
            json.dumps({"type": "launch", "text": CONTENT}) + "\n")
        state = self.state()
        code, report = self.backfill(state)
        self.assertEqual(code, 0)
        claude = self.harness(report, "claude-code")
        self.assertEqual(claude["files"]["read"], 4)
        self.assertEqual(claude["responses"]["found"], 6)
        self.assertEqual(claude["responses"]["duplicate_copies"], 2)
        self.export(state)

        stored = self.spans(original)
        self.assertEqual({key: len(spans) for key, spans in stored.items()},
                         {"msg_o1": 1, "msg_o2": 1, "msg_a1": 1, "msg_w1": 1})
        self.assertEqual(stored["msg_o2"][0]["attrs"]["gently.usage.backfill"], "original")
        self.assertNotIn("gently.agent_id", stored["msg_o1"][0]["attrs"])
        self.assertEqual((stored["msg_a1"][0]["attrs"]["gently.agent_id"],
                          stored["msg_a1"][0]["attrs"]["gently.agent_type"]), ("bfa", "Explore"))
        self.assertEqual((stored["msg_w1"][0]["attrs"]["gently.agent_id"],
                          stored["msg_w1"][0]["attrs"]["gently.agent_type"]), ("bfw", "workflow-subagent"))
        cwds = {row["call_key"]: row["cwd"] for row in self.counted(original).values()}
        self.assertEqual(cwds["message:msg_o1"], "/invented/orig")
        (copy,) = self.spans(gone)["msg_g1"]
        self.assertEqual((copy["attrs"]["gently.usage.copied"], copy["attrs"]["gently.usage.backfill"]),
                         ("true", "copy"))
        self.assertEqual(set(self.counted(fork)), {"message:msg_f1"})
        self.assertEqual(self.counted(original)["message:msg_a1"]["cache_write_5m_tokens"], 300)

    # --- Codex ----------------------------------------------------------------

    def test_codex_live_and_backfill_in_both_orders_are_one_response(self):
        session = "bf-codex-orders"
        now = datetime.now(timezone.utc)
        first, second = usage(1_200, 1_000), usage(300, 0)
        live = self.state("live")
        self.hook(live, "codex", codex_hook(session, "resp-before", first))
        self.export(live)
        # Codex's record of the second response is stamped an hour after the
        # hook: only the rank lets the later live report replace it.
        write_rollout(self.codex / "sessions" / "2026" / "11" / "02" / f"rollout-invented-{session}.jsonl", [
            rollout_meta(session, session, "cli", now),
            rollout_turn("bf-turn-1", now),
            rollout_record(session, session, "bf-turn-1", "resp-before", first, now),
            rollout_record(session, session, "bf-turn-1", "resp-after", second, now + timedelta(hours=1)),
        ])
        backfill = self.state("backfill")
        code, report = self.backfill(backfill)
        self.assertEqual((code, self.harness(report, "codex")["responses"]["to_record"]), (0, 2))
        self.export(backfill)
        self.assertEqual(self.spans(session)["resp-after"][0]["attrs"]["gently.usage.backfill"], "original")
        self.hook(live, "codex", codex_hook(session, "resp-after", second))
        self.export(live)

        stored = self.spans(session)
        self.assertEqual({key: len(spans) for key, spans in stored.items()}, {"resp-before": 1, "resp-after": 1})
        for key, (span,) in stored.items():
            self.assertEqual(span["attrs"]["gently.event"], "PostModelRequest", key)
            self.assertNotIn("gently.usage.backfill", span["attrs"])
            self.assertEqual(span["turn_id"], "bf-turn-1")
        counted = self.counted(session)
        self.assertEqual(len(counted), 2)
        self.assertEqual(counted["response:resp-before"]["input_tokens"], 200)
        self.assertEqual(counted["response:resp-before"]["cache_read_tokens"], 1_000)

    def test_codex_forked_guardian_compaction_and_zstd_rollouts(self):
        if not (zstd_module or ZSTD):
            self.skipTest("needs Python 3.14 compression.zstd or the zstd tool")
        root, child, review = "bf-cx-root", "bf-cx-child", "bf-cx-review"
        at = datetime.now(timezone.utc) - timedelta(hours=2)
        day = self.codex / "sessions" / "2026" / "11" / "03"
        parent_total = usage(5_000_000, 4_000_000, 90_000, 40_000)
        write_rollout(day / f"rollout-invented-{root}.jsonl", [
            rollout_meta(root, root, "vscode", at),
            rollout_turn("bf-t1", at, model="model-main", effort="xhigh"),
            rollout_record(root, root, "bf-t1", "resp-p1", usage(1_000, 800), at),
            token_count(usage(1_000, 800), usage(1_000, 800), at),
            token_count(usage(1_000, 800), usage(1_000, 800), at),
            rollout_record(root, root, "bf-t1", "resp-c1", usage(2_000, 0, 500, 0), at + timedelta(seconds=5)),
            {"timestamp": stamp(at), "type": "compacted",
             "payload": {"message": CONTENT, "compaction_response_id": "resp-c1"}},
        ])
        # A forked child repeats its parent's session_meta and starts its
        # running total at the parent's: only its own record is usage.
        write_rollout(day / f"rollout-invented-{child}.jsonl", [
            rollout_meta(child, root, {"subagent": {"thread_spawn": {"parent_thread_id": root, "depth": 1,
                                                                      "agent_role": None}}}, at),
            rollout_meta(root, root, "vscode", at),
            token_count(parent_total, usage(1_000, 800), at),
            rollout_turn("bf-t2", at, model="model-child", effort="low"),
            rollout_record(child, root, "bf-t2", "resp-k1", usage(400, 100), at + timedelta(seconds=9)),
            token_count(usage(5_000_400, 4_000_100), usage(400, 100), at),
        ], compress=True)
        write_rollout(self.codex / "archived_sessions" / f"rollout-invented-{review}.jsonl", [
            rollout_meta(review, root, {"subagent": {"other": "guardian"}}, at),
            rollout_turn("bf-t3", at, model="model-review", effort="low"),
            rollout_record(review, root, "bf-t3", "resp-g1", usage(50, 0), at + timedelta(seconds=12)),
        ], compress=True)
        state = self.state()
        code, report = self.backfill(state)
        self.assertEqual(code, 0)
        codex = self.harness(report, "codex")
        self.assertEqual((codex["files"]["read"], codex["responses"]["found"], codex["sessions"]), (3, 4, 1))
        self.assertEqual(codex["tokens"]["input"], 200 + 2_000 + 300 + 50)
        self.export(state)
        stored = {key: spans[0]["attrs"] for key, spans in self.spans(root).items()}
        self.assertEqual(set(stored), {"resp-p1", "resp-c1", "resp-k1", "resp-g1"})
        self.assertEqual((stored["resp-p1"]["gently.model"], stored["resp-p1"]["gently.effort"]),
                         ("model-main", "xhigh"))
        self.assertNotIn("gently.agent_id", stored["resp-p1"])
        self.assertEqual(stored["resp-c1"]["gently.request_kind"], "compaction")
        self.assertEqual((stored["resp-k1"]["gently.agent_id"], stored["resp-k1"]["gently.agent_type"]),
                         (child, "default"))
        self.assertEqual((stored["resp-g1"]["gently.agent_id"], stored["resp-g1"]["gently.agent_type"]),
                         (review, "guardian"))
        counted = self.counted(root)
        self.assertEqual(sum(row["input_tokens"] for row in counted.values()), 2_550)
        self.assertEqual(sum(row["output_tokens"] for row in counted.values()), 7 + 500 + 7 + 7)
        self.assertEqual({row["turn_id"] for row in counted.values()}, {"bf-t1", "bf-t2", "bf-t3"})

    def test_a_forked_codex_threads_copy_of_its_parents_record_is_not_the_original(self):
        root, parent, fork = "bf-cx-fam", "bf-cx-parent", "bf-cx-fork"
        at = datetime.now(timezone.utc) - timedelta(hours=4)
        spawned = {"subagent": {"thread_spawn": {"parent_thread_id": root, "depth": 1, "agent_role": "explorer"}}}
        parent_record = rollout_record(parent, root, "bf-tp", "resp-parent", usage(600, 100), at)
        # The parent is archived; its fork, listed first under sessions/,
        # repeats the parent's record in its copied history.
        write_rollout(self.codex / "archived_sessions" / f"rollout-invented-{parent}.jsonl", [
            rollout_meta(parent, root, spawned, at), rollout_turn("bf-tp", at), parent_record])
        write_rollout(self.codex / "sessions" / "2026" / "11" / "07" / f"rollout-invented-{fork}.jsonl", [
            rollout_meta(fork, root, {"subagent": {"thread_spawn": {"parent_thread_id": parent, "depth": 2,
                                                                     "agent_role": None}}}, at),
            rollout_meta(parent, root, spawned, at), rollout_turn("bf-tp", at), parent_record,
            rollout_turn("bf-tf", at), rollout_record(fork, root, "bf-tf", "resp-fork", usage(50, 0), at)])
        state = self.state()
        code, report = self.backfill(state, "--harness", "codex")
        self.assertEqual((code, self.harness(report, "codex")["responses"]["found"]), (0, 2))
        self.export(state)
        stored = {key: spans[0]["attrs"] for key, spans in self.spans(root).items()}
        self.assertEqual((stored["resp-parent"]["gently.agent_id"], stored["resp-parent"]["gently.agent_type"],
                          stored["resp-parent"]["gently.usage.backfill"]), (parent, "explorer", "original"))
        self.assertEqual((stored["resp-fork"]["gently.agent_id"], stored["resp-fork"]["gently.agent_type"]),
                         (fork, "default"))

    def test_dry_run_totals_equal_the_collectors_for_awkward_codex_counts(self):
        session = "bf-cx-shapes"
        at = datetime.now(timezone.utc) - timedelta(hours=3)
        shapes = [
            {"input_tokens": 1_000, "cached_input_tokens": None, "cache_write_input_tokens": 200,
             "output_tokens": 5, "reasoning_output_tokens": 1, "total_tokens": 1_005},
            {"input_tokens": 900, "cache_write_input_tokens": 100, "output_tokens": 4, "total_tokens": 904},
            {"input_tokens": 800, "cached_input_tokens": 0, "cache_write_input_tokens": 0, "output_tokens": 3,
             "reasoning_output_tokens": 0, "total_tokens": 803},
            usage(700, 300),
        ]
        write_rollout(self.codex / "sessions" / "2026" / "11" / "06" / f"rollout-invented-{session}.jsonl", [
            rollout_meta(session, session, "cli", at),
            *[rollout_record(session, session, "t", f"resp-s{n}", counts, at + timedelta(seconds=n))
              for n, counts in enumerate(shapes)]])
        state = self.state()
        _, dry = self.backfill(state, "--dry-run", "--harness", "codex")
        expected = self.harness(dry, "codex")["tokens"]
        self.backfill(state, "--harness", "codex")
        self.export(state)
        totals = json.loads(self.run_ok([BINARY, "usage", "--json", "--session-id", session],
                                        self.gently_env(state, READ)))["totals"]
        self.assertEqual(totals["calls"], len(shapes))
        self.assertEqual(
            {name: totals[name + "_tokens"] for name in ("input", "cache_read", "cache_write", "output", "reasoning")},
            {name: expected[name] for name in ("input", "cache_read", "cache_write", "output", "reasoning")})

    # --- Exclusion, window, dry run ---------------------------------------------

    def test_excluded_directories_are_never_opened_and_rows_drop_by_cwd(self):
        # Claude names a project folder after its cwd with every character
        # that is not a letter or digit turned into "-".
        cwd = "/invented/Locked-Client.Co"
        project = self.project("-invented-Locked-Client-Co")
        locked = project / "bf-locked.jsonl"
        locked.write_text(claude_line("bf-locked", "msg_x1", datetime.now(timezone.utc), cwd))
        child = self.subagent(project, "bf-locked", "bfx", "Explore",
                              [claude_line("bf-locked", "msg_x2", datetime.now(timezone.utc), cwd, agent="bfx")])
        for path in (locked, child):
            path.chmod(0)
            self.addCleanup(path.chmod, 0o600)
        if os.access(locked, os.R_OK):
            self.skipTest("file permissions are not enforced for this user")
        at = datetime.now(timezone.utc) - timedelta(hours=1)
        (self.project("-invented-open") / "bf-open.jsonl").write_text(
            claude_line("bf-open", "msg_k1", at, "/invented/open")
            + claude_line("bf-open", "msg_k2", at, "/invented/locked-client.co/sub"))
        state = self.state()

        code, report = self.backfill(state, "--dry-run", "--harness", "claude", check=False)
        self.assertEqual(code, 2, "without the exclusion the locked transcripts are opened and fail")
        self.assertEqual(self.harness(report, "claude-code")["files"]["unreadable"], 2)
        for value in (cwd, cwd.upper(), "locked-client.co", "Client.CO", "-invented-locked-client-co"):
            code, report = self.backfill(state, "--dry-run", "--harness", "claude", f"--exclude-cwd={value}",
                                         "--exclude-cwd", "nothing")
            self.assertEqual(code, 0, value)
            claude = self.harness(report, "claude-code")
            self.assertEqual((claude["files"]["unreadable"], claude["files"]["pruned"]), (0, 1), value)
            self.assertEqual((claude["responses"]["found"], claude["responses"]["dropped_by_exclude_cwd"]),
                             (1, 1), value)
        self.assertEqual(self.outbox(state), [])

    def test_an_excluded_rollout_is_read_to_its_first_line_only_and_never_counted(self):
        if not (zstd_module or ZSTD):
            self.skipTest("needs Python 3.14 compression.zstd or the zstd tool")
        at = datetime.now(timezone.utc) - timedelta(hours=1)
        day = self.codex / "sessions" / "2026" / "11" / "04"
        kept = write_rollout(day / "rollout-invented-bf-cx-kept.jsonl", [
            rollout_meta("bf-cx-kept", "bf-cx-kept", "cli", at),
            rollout_record("bf-cx-kept", "bf-cx-kept", "t", "resp-k1", usage(10, 0), at)])
        state = self.state()
        _, before = self.backfill(state, "--dry-run", "--harness", "codex", "--exclude-cwd", "Locked-Client")
        # An excluded thread's first line in one zstd frame, then a frame that
        # is not zstd at all: reading past the first line would fail.
        first = write_rollout(self.case / "first.jsonl", [
            rollout_meta("bf-cx-locked", "bf-cx-locked", "cli", at, cwd="/invented/locked-client")], compress=True)
        locked = day / "rollout-invented-bf-cx-locked.jsonl.zst"
        locked.write_bytes(first.read_bytes() + b"\x28\xb5\x2f\xfd not a frame " + b"\xff" * 64)
        code, after = self.backfill(state, "--dry-run", "--harness", "codex", "--exclude-cwd", "Locked-Client")
        self.assertEqual(code, 0)
        self.assertEqual(after, before, "nothing from the excluded rollout is counted")
        self.assertNotIn("bf-cx-locked", json.dumps(after))
        code, _ = self.backfill(state, "--dry-run", "--harness", "codex", check=False)
        self.assertEqual(code, 2, "without the exclusion the whole rollout is read and its bad frame fails")
        self.assertTrue(kept.exists())

    def test_dry_run_writes_nothing_and_the_window_and_harness_narrow_it(self):
        old, new = datetime(2026, 10, 1, tzinfo=timezone.utc), datetime(2026, 11, 1, tzinfo=timezone.utc)
        (self.project("-invented-window") / "bf-window.jsonl").write_text(
            claude_line("bf-window", "msg_old", old, "/invented/w")
            + claude_line("bf-window", "msg_new", new, "/invented/w"))
        write_rollout(self.codex / "sessions" / "2026" / "11" / "05" / "rollout-invented-bf-cx-window.jsonl", [
            rollout_meta("bf-cx-window", "bf-cx-window", "cli", old),
            rollout_record("bf-cx-window", "bf-cx-window", "t", "resp-w1", usage(10, 5), new)])
        state = self.state()
        code, report = self.backfill(state, "--dry-run", "--since", "2026-10-15", "--until", "2026-11-01T00:00:01Z")
        self.assertEqual(code, 0)
        self.assertTrue(report["dry_run"])
        claude = self.harness(report, "claude-code")
        self.assertEqual((claude["responses"]["found"], claude["responses"]["outside_window"]), (1, 1))
        self.assertEqual(claude["by_session"][0]["session_id"], "bf-window")
        self.assertEqual(self.outbox(state), [])
        conn = sqlite3.connect(f"file:{store_path(state)}?mode=ro", uri=True)
        self.assertEqual(conn.execute("SELECT COUNT(*) FROM usage_backfill").fetchone()[0], 0)
        self.assertEqual(conn.execute("SELECT COUNT(*) FROM transcript_cursors").fetchone()[0], 0)
        conn.close()
        code, report = self.backfill(state, "--dry-run", "--harness", "codex")
        self.assertEqual([h["harness"] for h in report["harnesses"]], ["codex"])
        text = subprocess.run([str(BINARY), "usage", "backfill", "--dry-run", "--claude-dir", str(self.claude),
                               "--codex-home", str(self.codex)], env=self.gently_env(state),
                              capture_output=True, text=True, timeout=60)
        self.assertEqual(text.returncode, 0)
        self.assertIn("Dry run: nothing was written.", text.stdout)
        self.assertIn("would record", text.stdout)
        self.assertNotIn("/invented/w", text.stdout + text.stderr)

    # --- Volume, interruption, idempotency --------------------------------------

    def test_interrupted_run_resumes_reruns_queue_nothing_and_rows_stay_small(self):
        session, total = "bf-many", 3_000
        at = datetime.now(timezone.utc) - timedelta(days=1)
        (self.project("-invented-many") / f"{session}.jsonl").write_text("".join(
            claude_line(session, f"msg_{n:05d}", at + timedelta(seconds=n), "/invented/many", output=n)
            for n in range(total)))
        state = self.state()
        command = [str(BINARY), "usage", "backfill", "--claude-dir", str(self.claude), "--codex-home",
                   str(self.codex)]
        running = subprocess.Popen(command, env=self.gently_env(state), stdout=subprocess.DEVNULL,
                                   stderr=subprocess.DEVNULL)
        queued = 0
        deadline = time.monotonic() + 60
        while queued == 0 and time.monotonic() < deadline:
            try:
                conn = sqlite3.connect(f"file:{store_path(state)}?mode=ro", uri=True)
                queued = conn.execute("SELECT COUNT(*) FROM usage_backfill").fetchone()[0]
                conn.close()
            except sqlite3.Error:
                pass
            time.sleep(0.005)
        running.kill()
        running.wait()
        self.assertGreater(queued, 0)
        interrupted = self.outbox(state)
        self.assertLess(sum(len(json.loads(r)["resourceSpans"][0]["scopeSpans"][0]["spans"]) for r in interrupted),
                        total, "killed before it finished")

        code, report = self.backfill(state)
        self.assertEqual(code, 0)
        rows = self.outbox(state)
        sizes = [len(json.loads(row)["resourceSpans"][0]["scopeSpans"][0]["spans"]) for row in rows]
        self.assertEqual(sum(sizes), total, "every response queued exactly once across both runs")
        self.assertLessEqual(max(sizes), 32)
        self.assertLess(max(len(row.encode()) for row in rows), 768 * 1024)
        claude = self.harness(report, "claude-code")
        self.assertEqual(claude["responses"]["already_recorded"] + claude["responses"]["queued"], total)

        code, report = self.backfill(state)
        self.assertEqual(code, 3)
        self.assertEqual(self.harness(report, "claude-code")["responses"]["already_recorded"], total)
        self.assertEqual(self.outbox(state), rows)
        self.export(state)
        counted = self.counted(session)
        self.assertEqual(len(counted), total)
        self.assertEqual(sum(row["output_tokens"] for row in counted.values()), sum(range(total)))

    # --- Antigravity ----------------------------------------------------------

    def write_ag_transcript(self, conv_id, lines):
        path = self.gemini / "antigravity-cli" / "brain" / conv_id / ".system_generated" / "logs" / "transcript.jsonl"
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text("".join(json.dumps(line) + "\n" for line in lines))
        return path

    def write_ag_summaries(self, rows):
        db = self.gemini / "antigravity-cli" / "conversation_summaries.db"
        conn = sqlite3.connect(db)
        conn.execute(
            "CREATE TABLE IF NOT EXISTS conversation_summaries ("
            "conversation_id TEXT PRIMARY KEY, parent_conversation_id TEXT NOT NULL DEFAULT '', "
            "agent_name TEXT NOT NULL DEFAULT '', workspace_uris TEXT NOT NULL DEFAULT '')"
        )
        conn.executemany(
            "INSERT OR REPLACE INTO conversation_summaries "
            "(conversation_id, parent_conversation_id, agent_name, workspace_uris) VALUES (?, ?, ?, ?)",
            rows,
        )
        conn.commit()
        conn.close()

    def test_antigravity_backfill_subagents_checkpoints_exclusions_and_live_convergence(self):
        at = datetime.now(timezone.utc) - timedelta(hours=1)
        iso = lambda dt: dt.strftime("%Y-%m-%dT%H:%M:%SZ")
        root_id, child_id, excl_id = "bf-ag-root", "bf-ag-child", "bf-ag-excl"
        root_path = self.write_ag_transcript(root_id, [
            {"step_index": 0, "type": "USER_INPUT", "created_at": iso(at), "content": CONTENT},
            {"step_index": 1, "type": "PLANNER_RESPONSE", "status": "DONE", "created_at": iso(at + timedelta(seconds=1)),
             "model": "gemini-4-neon-high", "input_tokens": 12_000, "cache_read_tokens": 0, "output_tokens": 250,
             "content": CONTENT, "thinking": CONTENT},
            {"step_index": 4, "type": "CHECKPOINT", "status": "DONE", "created_at": iso(at + timedelta(seconds=2)),
             "input_tokens": 3_000, "cache_read_tokens": 12_250, "output_tokens": 600, "content": CONTENT},
        ])
        self.write_ag_transcript(child_id, [
            {"step_index": 1, "type": "PLANNER_RESPONSE", "status": "DONE", "created_at": iso(at + timedelta(seconds=3)),
             "model": "gemini-flash-worker-agy", "input_tokens": 400, "cache_read_tokens": 1_000, "output_tokens": 80,
             "content": CONTENT},
        ])
        self.write_ag_transcript(excl_id, [
            {"step_index": 1, "type": "PLANNER_RESPONSE", "status": "DONE", "created_at": iso(at + timedelta(seconds=4)),
             "model": "gemini-4-neon-high", "input_tokens": 99, "cache_read_tokens": 0, "output_tokens": 11,
             "content": CONTENT},
        ])
        self.write_ag_summaries([
            (root_id, "", "", json.dumps(["file:///invented/ag-alpha"])),
            (child_id, root_id, "research", json.dumps(["file:///invented/ag-alpha"])),
            (excl_id, "", "", json.dumps(["file:///invented/Secret-Client"])),
        ])

        # Backfill first (excluding Secret-Client).
        state = self.state("ag-backfill")
        code, report = self.backfill(state, "--harness", "antigravity", "--exclude-cwd", "secret-client")
        self.assertEqual(code, 0)
        ag = self.harness(report, "antigravity")
        self.assertEqual(ag["files"]["pruned"], 1)
        self.assertEqual(ag["responses"]["found"], 3)
        self.assertEqual(ag["responses"]["queued"], 3)
        self.assertEqual(ag["tokens"], {
            "input": 15_400, "cache_read": 13_250, "cache_write": 0,
            "cache_write_5m": 0, "cache_write_1h": 0, "output": 930, "reasoning": 0,
        })
        self.export(state)
        counted = self.counted(root_id)
        self.assertEqual(len(counted), 3)
        self.assertEqual(self.counted(excl_id), {})
        by_key = {row["call_key"]: row for row in counted.values()}
        root_call = by_key[f"response:ag:{root_id}:1"]
        cp_call = by_key[f"response:ag:{root_id}:4"]
        child_call = by_key[f"response:ag:{child_id}:1"]
        self.assertEqual((root_call["harness"], root_call["model"], root_call["input_tokens"],
                          root_call["cache_read_tokens"], root_call["output_tokens"], root_call["prompt_tokens"]),
                         ("antigravity", "gemini-4-neon-high", 12_000, 0, 250, 12_000))
        self.assertEqual((cp_call["model"], cp_call["input_tokens"], cp_call["cache_read_tokens"],
                          cp_call["output_tokens"], cp_call["prompt_tokens"]),
                         ("gemini-4-neon-high", 3_000, 12_250, 600, 15_250))
        self.assertEqual((child_call["agent_id"], child_call["agent_type"], child_call["cwd"],
                          child_call["input_tokens"], child_call["cache_read_tokens"], child_call["prompt_tokens"]),
                         (child_id, "research", "/invented/ag-alpha", 400, 1_000, 1_400))

        # Re-running backfill queues nothing.
        code, report = self.backfill(state, "--harness", "antigravity", "--exclude-cwd", "secret-client")
        self.assertEqual(code, 3)

        # Live capture of the same root conversation (on a fresh device store with a live turn)
        # upgrades the stored backfill span to carry its live turn_id without duplicating counts.
        live = self.state("ag-live")
        live_at = datetime.now(timezone.utc) + timedelta(seconds=1)
        live_root = "bf-ag-live"
        live_path = self.write_ag_transcript(live_root, [
            {"step_index": 1, "type": "PLANNER_RESPONSE", "status": "DONE", "created_at": iso(live_at),
             "model": "gemini-4-neon-high", "input_tokens": 500, "cache_read_tokens": 200, "output_tokens": 40,
             "content": CONTENT},
        ])
        self.write_ag_summaries([(live_root, "", "", json.dumps(["file:///invented/ag-live"]))])
        # Backfill before live hook:
        code, _ = self.backfill(live, "--harness", "antigravity", "--exclude-cwd", "secret-client")
        self.assertEqual(code, 0)
        self.export(live)
        before = next(iter(self.counted(live_root).values()))
        self.assertIsNone(before["turn_id"])

        # Now live hook on a separate device store captures the same response with a real turn:
        live2 = self.state("ag-live-2")
        self.hook(live2, "antigravity", {"hookEventName": "PreInvocation", "conversationId": live_root,
                                         "rootConversationId": live_root, "invocationNum": 0,
                                         "cwd": "/invented/ag-live", "transcriptPath": str(live_path),
                                         "modelName": "gemini-4-neon-high"})
        self.hook(live2, "antigravity", {"hookEventName": "Stop", "conversationId": live_root,
                                         "rootConversationId": live_root, "cwd": "/invented/ag-live",
                                         "transcriptPath": str(live_path), "terminationReason": "NO_TOOL_CALL",
                                         "modelName": "gemini-4-neon-high"})
        self.export(live2)
        after_rows = self.counted(live_root)
        self.assertEqual(len(after_rows), 1, "live + backfill must converge to one counted response")
        after = next(iter(after_rows.values()))
        self.assertEqual(after["turn_id"], "turn:1")
        self.assertEqual((after["input_tokens"], after["cache_read_tokens"], after["output_tokens"]), (500, 200, 40))
        self.assertTrue(root_path.exists())


if __name__ == "__main__":
    unittest.main()
