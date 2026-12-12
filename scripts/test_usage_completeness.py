"""usage-completeness end to end: invented Claude transcripts and Codex rollouts
on disk, the same responses captured by the real `gently hook` and exported by
`gently export` into a real Wrangler/workerd/D1 collector with this tree's
schema and migrations, then the script against that D1 file and through
`gently spans`.

Needs a built target/debug/gently, Node, and `npm ci` in worker/; skipped
otherwise. Uses a temporary HOME, state, D1 and harness directories only.
Every value is invented."""

from datetime import datetime, timedelta, timezone
import hashlib
import json
import os
from pathlib import Path
import shutil
import signal
import socket
import sqlite3
import subprocess
import sys
import tempfile
import time
import unittest
import urllib.error
import urllib.request

REPO = Path(__file__).resolve().parents[1]
SCRIPT = Path(__file__).with_name("usage-completeness.py")
BINARY = REPO / "target/debug/gently"
WRANGLER = REPO / "worker/node_modules/wrangler/bin/wrangler.js"
NODE = shutil.which("node")
INGEST, READ = "invented-completeness-ingest", "invented-completeness-read"
CONTENT = "invented private reply"
ALPHA, EXCLUDED, BETA = "/invented/alpha", "/invented/Excluded-Project", "/invented/beta"

try:
    from compression import zstd
except ImportError:
    zstd = None


def stamp(moment):
    return moment.strftime("%Y-%m-%dT%H:%M:%S.") + f"{moment.microsecond // 1000:03d}Z"


def claude_line(session, message_id, at, cwd, input_tokens, read, write_5m, output, agent=None, thinking=0):
    """A Claude Code 2.1.332 assistant line."""
    line = {"type": "assistant", "timestamp": stamp(at), "requestId": "req_" + message_id, "sessionId": session,
            "cwd": cwd, "uuid": "u-" + message_id + "-" + str(output),
            "message": {"model": "model-claude", "id": message_id, "role": "assistant",
                        "content": [{"type": "text", "text": CONTENT}], "stop_reason": "end_turn",
                        "usage": {"input_tokens": input_tokens, "output_tokens": output,
                                  "cache_read_input_tokens": read, "cache_creation_input_tokens": write_5m,
                                  "cache_creation": {"ephemeral_5m_input_tokens": write_5m,
                                                     "ephemeral_1h_input_tokens": 0},
                                  "output_tokens_details": {"thinking_tokens": thinking}}}}
    if agent:
        line.update(agentId=agent, isSidechain=True)
    return json.dumps(line)


def codex_usage(request_id, input_tokens, cached, output, reasoning):
    return {"input_tokens": input_tokens, "cached_input_tokens": cached, "cache_write_input_tokens": 0,
            "output_tokens": output, "reasoning_output_tokens": reasoning, "total_tokens": input_tokens + output}


def codex_hook(session, cwd, request_id, usage):
    """A Codex 0.172.0 PostModelRequest input."""
    return {"hook_event_name": "PostModelRequest", "kind": "sampling", "request_id": request_id,
            "attempt_number": 1, "session_id": session, "thread_id": session, "turn_id": session + "-turn-1",
            "cwd": cwd, "transcript_path": None, "model": "model-codex", "status": "completed", "error": None,
            "response_id": "resp-" + request_id, "token_usage": usage}


def rollout(session, cwd, records, at):
    """Rollout lines: session_meta, one invented message, token_usage_record per response."""
    lines = [{"timestamp": stamp(at), "type": "session_meta",
              "payload": {"id": session, "session_id": session, "cwd": cwd, "base_instructions": CONTENT}},
             {"timestamp": stamp(at), "type": "response_item",
              "payload": {"type": "message", "content": [{"type": "output_text", "text": CONTENT}]}}]
    for offset, (request_id, usage) in enumerate(records, 1):
        lines.append({"timestamp": stamp(at + timedelta(seconds=offset)), "ordinal": offset,
                      "type": "token_usage_record",
                      "payload": {"thread_id": session, "turn_id": session + "-turn-1", "session_id": session,
                                  "root_turn_id": session + "-turn-1", "response_id": "resp-" + request_id,
                                  "usage": usage, "turn_token_usage": usage, "thread_token_usage": usage}})
    return "".join(json.dumps(line) + "\n" for line in lines)


def ag_stamp(moment):
    return moment.strftime("%Y-%m-%dT%H:%M:%SZ")


def ag_planner(step, at, input_tokens, cache_read, output_tokens, model="gemini-4-neon-high", status="DONE"):
    return json.dumps({
        "step_index": step, "source": "MODEL", "type": "PLANNER_RESPONSE", "status": status,
        "created_at": ag_stamp(at), "model": model, "input_tokens": input_tokens,
        "cache_read_tokens": cache_read, "output_tokens": output_tokens,
        "content": CONTENT, "thinking": CONTENT,
    })


def ag_checkpoint(step, at, input_tokens, cache_read, output_tokens):
    return json.dumps({
        "step_index": step, "source": "SYSTEM", "type": "CHECKPOINT", "status": "DONE",
        "created_at": ag_stamp(at), "input_tokens": input_tokens,
        "cache_read_tokens": cache_read, "output_tokens": output_tokens,
        "content": CONTENT,
    })


def write_ag_summaries(surface, rows):
    db = surface / "conversation_summaries.db"
    conn = sqlite3.connect(db)
    conn.execute(
        "CREATE TABLE conversation_summaries ("
        "conversation_id TEXT PRIMARY KEY, parent_conversation_id TEXT NOT NULL DEFAULT '', "
        "agent_name TEXT NOT NULL DEFAULT '', workspace_uris TEXT NOT NULL DEFAULT '')"
    )
    conn.executemany(
        "INSERT INTO conversation_summaries (conversation_id, parent_conversation_id, agent_name, workspace_uris) "
        "VALUES (?, ?, ?, ?)",
        rows,
    )
    conn.commit()
    conn.close()


@unittest.skipUnless(BINARY.is_file() and NODE and WRANGLER.is_file(),
                     "needs target/debug/gently, Node and worker/node_modules")
class UsageCompletenessEndToEnd(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.temporary = tempfile.TemporaryDirectory(prefix="gently-usage-completeness-")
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
        cls.gently_env = {**cls.env, "GENTLY_STATE_DIR": str(cls.state), "GENTLY_CAPTURE_RAW_VALUES": "0",
                          "GENTLY_CAPTURE_USAGE": "1"}
        cls.since = datetime.now(timezone.utc) - timedelta(minutes=5)
        cls.capture()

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

    @classmethod
    def hook(cls, harness, payload):
        cls.run_ok([BINARY, "hook", "--harness", harness], cls.gently_env, stdin=json.dumps(payload).encode())

    @classmethod
    def capture(cls):
        """Write the harnesses' own records and drive the same responses through the hooks."""
        claude = cls.root / "claude"
        alpha = claude / "projects" / "-invented-alpha"
        excluded = claude / "projects" / "-invented-Excluded-Project"
        (alpha / "inv-claude-1" / "subagents").mkdir(parents=True)
        excluded.mkdir(parents=True)
        main, child = alpha / "inv-claude-1.jsonl", alpha / "inv-claude-1" / "subagents" / "agent-inv1.jsonl"
        fork, other = alpha / "inv-claude-2.jsonl", excluded / "inv-claude-3.jsonl"

        cls.hook("claude", {"hook_event_name": "UserPromptSubmit", "prompt_id": "p1",
                            "session_id": "inv-claude-1", "cwd": ALPHA})
        at = datetime.now(timezone.utc) + timedelta(seconds=1)
        # One response written as two lines; the second carries the final usage.
        main_lines = [claude_line("inv-claude-1", "msg_a", at, ALPHA, 3, 1_000, 200, 10),
                      claude_line("inv-claude-1", "msg_a", at + timedelta(seconds=1), ALPHA, 3, 1_000, 200, 12),
                      claude_line("inv-claude-1", "msg_b", at + timedelta(seconds=2), ALPHA, 5, 1_200, 0, 30,
                                  thinking=7)]
        main.write_text("\n".join(main_lines) + "\n")
        child.write_text(claude_line("inv-claude-1", "msg_c", at + timedelta(seconds=3), ALPHA, 2, 0, 900, 4,
                                     agent="inv1") + "\n")
        common = {"session_id": "inv-claude-1", "cwd": ALPHA, "prompt_id": "p1"}
        cls.hook("claude", {"hook_event_name": "SubagentStart", "agent_id": "inv1", "agent_type": "Explore",
                            **common})
        cls.hook("claude", {"hook_event_name": "SubagentStop", "agent_id": "inv1", "agent_type": "Explore",
                            "agent_transcript_path": str(child), "stop_hook_active": False, **common})
        cls.hook("claude", {"hook_event_name": "Stop", "transcript_path": str(main), "stop_hook_active": False,
                            **common})

        # A fork copies the parent's lines, keeping their sessionId, then continues.
        cls.hook("claude", {"hook_event_name": "UserPromptSubmit", "prompt_id": "p2",
                            "session_id": "inv-claude-2", "cwd": ALPHA})
        later = datetime.now(timezone.utc) + timedelta(seconds=1)
        fork.write_text("\n".join([*main_lines,
                                   claude_line("inv-claude-2", "msg_d", later, ALPHA, 4, 1_300, 50, 20)]) + "\n")
        cls.hook("claude", {"hook_event_name": "Stop", "transcript_path": str(fork), "stop_hook_active": False,
                            "session_id": "inv-claude-2", "cwd": ALPHA, "prompt_id": "p2"})

        # A session in an excluded cwd, captured too: both sides must ignore it.
        cls.hook("claude", {"hook_event_name": "UserPromptSubmit", "prompt_id": "p3",
                            "session_id": "inv-claude-3", "cwd": EXCLUDED})
        other.write_text(claude_line("inv-claude-3", "msg_x", datetime.now(timezone.utc) + timedelta(seconds=1),
                                     EXCLUDED, 1, 1, 1, 1) + "\n")
        cls.hook("claude", {"hook_event_name": "Stop", "transcript_path": str(other), "stop_hook_active": False,
                            "session_id": "inv-claude-3", "cwd": EXCLUDED, "prompt_id": "p3"})

        first, second = codex_usage("q1", 1_200, 1_000, 80, 30), codex_usage("q2", 300, 0, 10, 0)
        for request_id, usage in (("q1", first), ("q2", second)):
            cls.hook("codex", codex_hook("inv-codex-1", BETA, request_id, usage))
        cls.hook("codex", codex_hook("inv-codex-9", EXCLUDED, "q9", second))

        # Antigravity root conversation + subagent + checkpoint + excluded conversation.
        gemini = cls.root / "gemini"
        surface = gemini / "antigravity-cli"
        ag_root = surface / "brain" / "inv-ag-1" / ".system_generated" / "logs" / "transcript.jsonl"
        ag_child = surface / "brain" / "inv-ag-child" / ".system_generated" / "logs" / "transcript.jsonl"
        ag_excl = surface / "brain" / "inv-ag-9" / ".system_generated" / "logs" / "transcript.jsonl"
        for p in (ag_root, ag_child, ag_excl):
            p.parent.mkdir(parents=True)
        write_ag_summaries(surface, [
            ("inv-ag-1", "", "", json.dumps([f"file://{ALPHA}"])),
            ("inv-ag-child", "inv-ag-1", "research", json.dumps([f"file://{ALPHA}"])),
            ("inv-ag-9", "", "", json.dumps([f"file://{EXCLUDED}"])),
        ])
        cls.hook("antigravity", {"hookEventName": "PreInvocation", "conversationId": "inv-ag-1",
                                 "rootConversationId": "inv-ag-1", "invocationNum": 0,
                                 "cwd": ALPHA, "transcriptPath": str(ag_root), "modelName": "gemini-4-neon-high"})
        cls.hook("antigravity", {"hookEventName": "PreInvocation", "conversationId": "inv-ag-child",
                                 "rootConversationId": "inv-ag-1", "invocationNum": 0,
                                 "cwd": ALPHA, "transcriptPath": str(ag_child), "modelName": "gemini-flash-worker-agy"})
        ag_at = datetime.now(timezone.utc) + timedelta(seconds=1)
        ag_root.write_text("\n".join([
            ag_planner(1, ag_at, 1_000, 0, 200),
            ag_checkpoint(2, ag_at + timedelta(seconds=1), 500, 1_200, 100),
        ]) + "\n")
        ag_child.write_text(ag_planner(1, ag_at + timedelta(seconds=2), 300, 100, 50,
                                       model="gemini-flash-worker-agy") + "\n")
        cls.hook("antigravity", {"hookEventName": "Stop", "conversationId": "inv-ag-child",
                                 "rootConversationId": "inv-ag-1", "cwd": ALPHA,
                                 "transcriptPath": str(ag_child), "terminationReason": "NO_TOOL_CALL"})
        cls.hook("antigravity", {"hookEventName": "Stop", "conversationId": "inv-ag-1",
                                 "rootConversationId": "inv-ag-1", "cwd": ALPHA,
                                 "transcriptPath": str(ag_root), "terminationReason": "NO_TOOL_CALL"})
        cls.hook("antigravity", {"hookEventName": "PreInvocation", "conversationId": "inv-ag-9",
                                 "rootConversationId": "inv-ag-9", "invocationNum": 0,
                                 "cwd": EXCLUDED, "transcriptPath": str(ag_excl), "modelName": "gemini-4-neon-high"})
        ag_excl.write_text(ag_planner(1, ag_at + timedelta(seconds=3), 10, 0, 5) + "\n")
        cls.hook("antigravity", {"hookEventName": "Stop", "conversationId": "inv-ag-9",
                                 "rootConversationId": "inv-ag-9", "cwd": EXCLUDED,
                                 "transcriptPath": str(ag_excl), "terminationReason": "NO_TOOL_CALL"})

        cls.run_ok([BINARY, "export"], {**cls.gently_env, "GENTLY_TOKEN": INGEST})

        now = datetime.now(timezone.utc)
        complete, gap = cls.root / "codex-complete", cls.root / "codex-gap"
        for home, records in ((complete, [("q1", first), ("q2", second)]),
                              (gap, [("q1", first), ("q2", second), ("q3", codex_usage("q3", 50, 0, 5, 0))])):
            day = home / "sessions" / now.strftime("%Y/%m/%d")
            day.mkdir(parents=True)
            text = rollout("inv-codex-1", BETA, records, now)
            path = day / "rollout-invented-inv-codex-1.jsonl"
            if zstd:
                (path.parent / (path.name + ".zst")).write_bytes(zstd.compress(text.encode()))
            else:
                path.write_text(text)
            (day / "rollout-invented-inv-codex-9.jsonl").write_text(
                rollout("inv-codex-9", EXCLUDED, [("q9", second)], now))
        cls.claude_dir = claude
        cls.gemini_dir = gemini
        cls.until = datetime.now(timezone.utc) + timedelta(minutes=5)
        cls.db = next(path for path in (cls.root / "d1").rglob("*.sqlite")
                      if "D1DatabaseObject" in str(path) and path.name != "metadata.sqlite")

    def script(self, *args, codex="codex-complete", query=False, exclude=("excluded-project",), claude=None, gemini=None):
        source = ["--query", "--gently", str(BINARY)] if query else [str(self.db)]
        command = [sys.executable, str(SCRIPT), *source, "--since", stamp(self.since), "--until", stamp(self.until),
                   *[arg for value in exclude for arg in ("--exclude-cwd", value)],
                   "--codex-home", str(self.root / codex), "--claude-dir", str(claude or self.claude_dir),
                   "--gemini-dir", str(gemini or self.gemini_dir), *args]
        env = {**self.gently_env, "GENTLY_TOKEN": READ}
        return subprocess.run(command, env=env, capture_output=True, text=True, timeout=120)

    def report(self, **kwargs):
        done = self.script("--json", **kwargs)
        self.assertIn(done.returncode, (0, 1), done.stderr)
        return done.returncode, json.loads(done.stdout)

    def test_complete_capture_passes(self):
        code, report = self.report()
        self.assertEqual((code, report["verdict"]), (0, "PASS"), report)
        self.assertEqual(report["exclude_cwd"], ["excluded-project"])
        self.assertEqual(report["excluded_sessions"], 2)
        codex, claude, ag = (report["harnesses"]["codex"], report["harnesses"]["claude-code"],
                             report["harnesses"]["antigravity"])
        self.assertEqual(codex["responses"], {"truth": 2, "matched": 2, "missing": 0, "extra": 0,
                                              "extra_by_kind": {}, "truth_without_response_id": 0,
                                              "backfilled": 0})
        self.assertEqual({name: row["truth"] for name, row in codex["tokens"].items()},
                         {"input": 1_500, "cached_input": 1_000, "cache_write_input": 0, "output": 90,
                          "reasoning_output": 30})
        self.assertEqual(codex["turn_id"]["share"], 1.0)
        # msg_a counts once with its final usage, though written twice and copied by the fork.
        self.assertEqual(claude["responses"]["truth"], 4)
        self.assertEqual(claude["responses"]["matched"], 4)
        self.assertEqual(claude["tokens"]["output"], {"truth": 66, "gently": 66, "delta": 0,
                                                      "mismatched_responses": 0})
        self.assertEqual(claude["tokens"]["cache_creation_5m"]["truth"], 1_150)
        self.assertEqual(claude["tokens"]["thinking"]["gently"], 7)
        self.assertEqual(claude["turn_id"]["share"], 1.0)
        self.assertEqual((claude["agents"]["subagent_responses"], claude["agents"]["attributed"],
                          claude["agents"]["main_responses_with_agent_id"]), (1, 1, 0))
        self.assertEqual(claude["sessions"], {"total": 2, "with_differences": {}})
        self.assertEqual(ag["verdict"], "PASS", ag)
        self.assertEqual((ag["responses"]["truth"], ag["responses"]["matched"]), (3, 3))
        self.assertEqual({name: row["truth"] for name, row in ag["tokens"].items()},
                         {"input": 1_800, "cache_read": 1_300, "output": 350})
        self.assertEqual(ag["turn_id"]["share"], 1.0)
        self.assertEqual((ag["agents"]["subagent_responses"], ag["agents"]["attributed"],
                          ag["agents"]["main_responses_with_agent_id"]), (1, 1, 0))
        self.assertEqual(ag["sessions"], {"total": 1, "with_differences": {}})
        if zstd:
            self.assertEqual(report["files"]["codex:read"], 1)
            self.assertEqual(report["files"]["codex:excluded"], 1)

    def test_nothing_is_excluded_unless_asked(self):
        code, report = self.report(exclude=())
        self.assertEqual((code, report["verdict"]), (0, "PASS"), report)
        self.assertEqual((report["exclude_cwd"], report["excluded_sessions"]), ([], 0))
        # The sessions the other tests exclude are now counted on both sides.
        self.assertEqual(report["harnesses"]["codex"]["responses"]["truth"], 3)
        self.assertEqual(report["harnesses"]["claude-code"]["responses"]["truth"], 5)
        self.assertEqual(report["harnesses"]["claude-code"]["sessions"]["total"], 3)
        self.assertEqual(report["harnesses"]["antigravity"]["responses"]["truth"], 4)
        self.assertEqual(report["harnesses"]["antigravity"]["sessions"]["total"], 2)
        self.assertNotIn("codex:excluded", report["files"])

    def test_every_value_excludes_case_insensitively_and_is_never_opened(self):
        # One project folder holds an unreadable transcript: opening it is an error.
        locked = self.root / "claude-locked"
        transcript = locked / "projects" / "-invented-Locked-Client" / "inv-claude-4.jsonl"
        transcript.parent.mkdir(parents=True)
        transcript.write_text(claude_line("inv-claude-4", "msg_y", datetime.now(timezone.utc),
                                          "/invented/Locked-Client", 1, 1, 1, 1) + "\n")
        transcript.chmod(0)
        self.addCleanup(transcript.chmod, 0o600)
        if os.access(transcript, os.R_OK):
            self.skipTest("file permissions are not enforced for this user")

        opened = self.script("--json", exclude=("excluded-project",), claude=locked)
        self.assertEqual(opened.returncode, 2, opened.stdout)
        self.assertIn("cannot read", opened.stderr)

        done = self.script("--json", exclude=("LOCKED-CLIENT", "Excluded-PROJECT"), claude=locked)
        self.assertIn(done.returncode, (0, 1), done.stderr)
        report = json.loads(done.stdout)
        self.assertEqual(report["exclude_cwd"], ["excluded-project", "locked-client"])
        # The excluded Codex rollout and Antigravity session are dropped by cwd; the locked folder was skipped unopened.
        self.assertEqual(report["excluded_sessions"], 2)
        self.assertEqual(report["harnesses"]["codex"]["verdict"], "PASS")

    def test_a_missing_response_fails(self):
        code, report = self.report(codex="codex-gap")
        self.assertEqual((code, report["verdict"]), (1, "FAIL"))
        codex = report["harnesses"]["codex"]
        self.assertEqual((codex["responses"]["truth"], codex["responses"]["matched"],
                          codex["responses"]["missing"]), (3, 2, 1))
        self.assertEqual(codex["tokens"]["input"]["delta"], -50)
        self.assertEqual(codex["sessions"]["with_differences"],
                         {"inv-codex-1": {"truth": 3, "matched": 2, "missing": 1, "extra": 0, "mismatched": 0}})
        self.assertEqual(codex["reasons"], ["1 responses missing"])
        self.assertEqual(report["harnesses"]["claude-code"]["verdict"], "PASS")

    def test_query_endpoint_reads_the_same_spans(self):
        _, from_db = self.report()
        _, from_query = self.report(query=True)
        self.assertEqual(from_query["source"], "query")
        self.assertEqual(from_query["harnesses"], from_db["harnesses"])

    def test_text_names_the_verdict_and_never_content(self):
        done = self.script(codex="codex-gap")
        self.assertEqual(done.returncode, 1, done.stderr)
        self.assertIn("codex: FAIL", done.stdout)
        self.assertIn("claude-code: PASS", done.stdout)
        self.assertIn("antigravity: PASS", done.stdout)
        self.assertIn("Verdict: FAIL", done.stdout)
        self.assertNotIn(CONTENT, done.stdout + done.stderr)
        self.assertNotIn("invented/beta", done.stdout + done.stderr)

    def test_inputs_are_never_modified(self):
        files = [self.db, *self.claude_dir.rglob("*.jsonl"), *(self.root / "codex-gap").rglob("rollout-*")]
        before = {path: (path.stat().st_mtime_ns, hashlib.sha256(path.read_bytes()).hexdigest()) for path in files}
        self.script(codex="codex-gap")
        after = {path: (path.stat().st_mtime_ns, hashlib.sha256(path.read_bytes()).hexdigest()) for path in files}
        self.assertEqual(before, after)

    def test_unreadable_database_exits_2(self):
        done = subprocess.run([sys.executable, str(SCRIPT), str(self.root / "absent.sqlite"), "--since", "2026-01-01",
                               "--codex-home", str(self.root / "codex-gap"), "--claude-dir", str(self.claude_dir)],
                              capture_output=True, text=True, timeout=60)
        self.assertEqual(done.returncode, 2)
        self.assertIn("usage-completeness:", done.stderr)


if __name__ == "__main__":
    unittest.main()
