"""capture-completeness tests; the database is built from the repo's real schema
and migrations and holds only synthetic spans."""
from datetime import datetime, timezone
import json
from pathlib import Path
import sqlite3
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parent.parent
SCRIPT = Path(__file__).with_name("capture-completeness.py")
EXCLUDED_CWD = "/work/Scratch-Project"
KEPT_CWD = "/work/alpha"


def nanos(year, month, day, hour=12, seconds=0):
    moment = datetime(year, month, day, hour, 0, seconds, tzinfo=timezone.utc)
    return int(moment.timestamp()) * 1_000_000_000


def resource(cwd, transcript=None):
    attrs = [{"key": "gently.cwd", "value": {"stringValue": cwd}}]
    if transcript:
        attrs.append({"key": "gently.transcript_path", "value": {"stringValue": transcript}})
    return json.dumps(attrs)


def build_database(path):
    conn = sqlite3.connect(path)
    conn.executescript((ROOT / "worker" / "schema.sql").read_text())
    for migration in sorted((ROOT / "worker" / "migrations").glob("*.sql")):
        conn.executescript(migration.read_text())
    return conn


class Fixture:
    """Inserts synthetic spans; resources go inline or through span_resources."""

    def __init__(self, conn):
        self.conn = conn
        self.count = 0

    def resource_id(self, cwd):
        self.conn.execute("INSERT OR IGNORE INTO span_resources (tenant_id, device_id, resource_json) "
                          "VALUES ('t', 'd', ?)", (resource(cwd),))
        return self.conn.execute("SELECT id FROM span_resources WHERE resource_json = ?",
                                 (resource(cwd),)).fetchone()[0]

    def add(self, name, start, harness="claude-code", end=None, status=0, kind=3, tool="Bash",
            turn_col=None, cwd=KEPT_CWD, inline=None, **attrs):
        self.count += 1
        end = start if end is None else end
        attributes = [{"key": f"gently.{key}", "value": {"stringValue": value}} for key, value in attrs.items()]
        resource_id = None if inline else self.resource_id(cwd)
        self.conn.execute(
            "INSERT INTO spans (tenant_id, span_id, source_device_id, trace_id, name, kind, start_unix_nano, "
            "end_unix_nano, status, harness, tool_name, turn_id, attrs_json, resource_json, resource_id, "
            "ingested_unix_nano) VALUES ('t', ?, 'd', 'trace', ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, '0')",
            (f"span{self.count}", name, kind, str(start), str(end), status, harness, tool, turn_col,
             json.dumps(attributes), inline, resource_id))


def populate(conn):
    f = Fixture(conn)
    week1, week2, week3 = nanos(2026, 11, 10), nanos(2026, 11, 17), nanos(2026, 11, 30)
    # Claude tools: closed ok, open, settled not_executed, state-less zero width (open).
    f.add("tool:Bash", week1, end=week1 + 5_000_000, status=1, tool_state="closed", event="PostToolUse")
    f.add("tool:Read", week1, tool="Read", tool_state="open", event="PreToolUse")
    f.add("tool:Edit", week1, tool="Edit", status=2, tool_state="closed", settled_by="PostToolBatch",
          error_type="not_executed", event="PostToolUse")
    f.add("tool:Grep", week1, tool="Grep", event="PreToolUse")
    f.add("tool:Bash", week3, end=week3 + 1_000_000, status=1, tool_state="closed", event="PostToolUse")
    # A permission marker that carries a tool_name is not an execution.
    f.add("permission:Bash", week1, status=2, event="PermissionDenied", error_type="permission_denied")
    # Claude agents: phantom without type, phantom with type, a real one.
    f.add("agent:aa", week1, kind=1, tool=None, event="SubagentStop")
    f.add("agent:bb", week1, kind=1, tool=None, event="SubagentStop", agent_type="explore")
    f.add("agent:cc", week1, end=week1 + 9_000_000, kind=1, tool=None, event="SubagentStop", agent_type="explore")
    # Codex tools: no agent_id and no turn; fully attributed; turn from an attribute only.
    f.add("tool:shell", week1, harness="codex", end=week1 + 2_000_000, status=2, tool_state="closed",
          settled_by="Stop", error_type="no_result", agent_type="worker")
    f.add("tool:shell", week1, harness="codex", end=week1 + 2_000_000, status=1, tool_state="closed",
          turn_col="turn-1", agent_type="worker", agent_id="agent-1")
    f.add("tool:shell", week2, harness="codex", end=week2 + 2_000_000, status=1, tool_state="closed", turn_id="turn-2")
    # Spans whose cwd or transcript path contains the excluded substring.
    f.add("tool:Bash", week1, tool_state="open", cwd=EXCLUDED_CWD)
    f.add("tool:Bash", week1, end=week1 + 1_000_000, status=1, tool_state="closed",
          inline=resource(KEPT_CWD, EXCLUDED_CWD.upper() + "/session.jsonl"))
    # Outside the 2026-11 window.
    f.add("tool:Bash", nanos(2026, 10, 20), tool_state="open")
    f.add("tool:shell", nanos(2026, 12, 2), harness="codex", end=nanos(2026, 12, 2) + 1, status=1, tool_state="closed")
    conn.commit()


class CaptureCompletenessTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.dir = tempfile.TemporaryDirectory()
        cls.db = Path(cls.dir.name) / "collector.sqlite"
        conn = build_database(cls.db)
        populate(conn)
        conn.close()

    @classmethod
    def tearDownClass(cls):
        cls.dir.cleanup()

    def run_script(self, *args, expect=0):
        done = subprocess.run([sys.executable, str(SCRIPT), str(self.db), *args],
                              capture_output=True, text=True)
        self.assertEqual(done.returncode, expect, done.stderr)
        return done

    def report(self, *args):
        return json.loads(self.run_script("--json", *args).stdout)

    WINDOW = ("--since", "2026-11-01", "--until", "2026-11-30")

    def test_json_numbers_with_exclusion(self):
        report = self.report(*self.WINDOW, "--exclude-cwd", "scratch-PROJECT")
        self.assertEqual(report["window"], {"since": "2026-11-01", "until": "2026-11-30"})
        self.assertEqual(report["excluded_spans"], 2)
        claude, codex = report["harnesses"]["claude-code"], report["harnesses"]["codex"]
        self.assertEqual(claude["tool_executions"], 5)
        self.assertEqual(claude["open"], {"count": 2, "share": 0.4})
        self.assertEqual(claude["errors"], {"count": 1, "share": 0.2})
        self.assertEqual(claude["error_types"], {"permission_denied": 0, "not_executed": 1,
                                                 "no_result": 0, "other": 0, "none": 4})
        self.assertEqual(claude["settled_by"], {"PostToolBatch": 1})
        self.assertEqual(claude["agent_spans"], {"total": 3, "phantom": 2, "phantom_without_agent_type": 1,
                                                 "phantom_with_agent_type": 1})
        self.assertIsNone(claude["codex_gaps"])
        self.assertEqual(claude["weekly"], [
            {"week": "2026-11-09", "tool_executions": 4, "open": 2, "open_share": 0.5, "errors": 1, "error_share": 0.25},
            {"week": "2026-11-30", "tool_executions": 1, "open": 0, "open_share": 0.0, "errors": 0, "error_share": 0.0},
        ])
        self.assertEqual(codex["tool_executions"], 3)
        self.assertEqual(codex["open"], {"count": 0, "share": 0.0})
        self.assertEqual(codex["errors"], {"count": 1, "share": 0.3333})
        self.assertEqual(codex["error_types"]["no_result"], 1)
        self.assertEqual(codex["settled_by"], {"Stop": 1})
        self.assertEqual(codex["agent_spans"]["total"], 0)
        self.assertEqual(codex["codex_gaps"], {"missing_agent_id": 1, "missing_turn_id": 1})
        self.assertEqual([w["week"] for w in codex["weekly"]], ["2026-11-09", "2026-11-16"])

    def test_without_exclusion_counts_the_excluded_cwd(self):
        report = self.report(*self.WINDOW)
        self.assertEqual(report["excluded_spans"], 0)
        claude = report["harnesses"]["claude-code"]
        self.assertEqual(claude["tool_executions"], 7)
        self.assertEqual(claude["open"]["count"], 3)

    def test_exclusion_matches_a_transcript_path_alone(self):
        report = self.report(*self.WINDOW, "--exclude-cwd", "session.jsonl")
        self.assertEqual(report["excluded_spans"], 1)
        self.assertEqual(report["harnesses"]["claude-code"]["tool_executions"], 6)

    def test_window_bounds_are_inclusive_utc_days(self):
        everything = self.report()["harnesses"]
        self.assertEqual(everything["claude-code"]["tool_executions"], 8)
        self.assertEqual(everything["codex"]["tool_executions"], 4)
        december = self.report("--since", "2026-12-01")["harnesses"]
        self.assertEqual(december["claude-code"]["tool_executions"], 0)
        self.assertEqual(december["codex"]["tool_executions"], 1)
        last_day = self.report("--since", "2026-11-30", "--until", "2026-11-30")["harnesses"]
        self.assertEqual(last_day["claude-code"]["tool_executions"], 1)

    def test_text_output(self):
        out = self.run_script(*self.WINDOW, "--exclude-cwd", "scratch-project").stdout
        self.assertIn("Capture completeness, start time 2026-11-01 .. 2026-11-30 (UTC)", out)
        self.assertIn("Excluded 2 spans", out)
        self.assertIn("claude-code      5     2  40.0%       1   20.0%", out)
        self.assertIn("codex            3     0   0.0%       1   33.3%", out)
        self.assertIn("claude-code  PostToolBatch      1", out)
        self.assertIn("agent_type without agent_id", out)
        self.assertIn("claude-code  2026-11-09      4  50.0%   25.0%", out)

    def test_database_is_never_modified(self):
        before = (self.db.read_bytes(), self.db.stat().st_mtime_ns)
        self.run_script(*self.WINDOW)
        self.run_script("--json")
        self.assertEqual((self.db.read_bytes(), self.db.stat().st_mtime_ns), before)
        self.assertEqual(sorted(p.name for p in self.db.parent.iterdir()), [self.db.name])

    def test_unreadable_databases_exit_2(self):
        with tempfile.TemporaryDirectory() as tmp:
            missing = Path(tmp) / "absent.sqlite"
            garbage = Path(tmp) / "garbage.sqlite"
            garbage.write_text("not a database" * 100)
            empty = Path(tmp) / "empty.sqlite"
            sqlite3.connect(empty).close()
            for path, message in ((missing, "not a readable file"), (garbage, "cannot read"), (empty, "no spans table")):
                done = subprocess.run([sys.executable, str(SCRIPT), str(path)], capture_output=True, text=True)
                self.assertEqual(done.returncode, 2)
                self.assertIn(message, done.stderr)
                self.assertEqual(done.stdout, "")

    def test_since_after_until_is_a_usage_error(self):
        done = subprocess.run([sys.executable, str(SCRIPT), str(self.db), "--since", "2026-12-01",
                               "--until", "2026-11-01"], capture_output=True, text=True)
        self.assertEqual(done.returncode, 2)

    def test_percent_encodes_uri_metacharacters_in_db_path(self):
        import shutil
        with tempfile.TemporaryDirectory() as tmp:
            tricky = Path(tmp) / "col?x=1#frag.sqlite"
            shutil.copy2(self.db, tricky)
            done = subprocess.run(
                [sys.executable, str(SCRIPT), str(tricky), "--json"],
                capture_output=True,
                text=True,
            )
            self.assertEqual(done.returncode, 0, done.stderr)
            report = json.loads(done.stdout)
            self.assertIn("claude-code", report["harnesses"])

    def test_week_of_bounds_and_open_read_only_closes_on_schema_error(self):
        import importlib.util
        from unittest import mock

        spec = importlib.util.spec_from_file_location("capture_completeness", SCRIPT)
        mod = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(mod)

        self.assertEqual(mod.week_of(None), "unknown")
        self.assertEqual(mod.week_of(True), "unknown")
        self.assertEqual(mod.week_of(10**30), "unknown")
        self.assertEqual(mod.week_of(-10**30), "unknown")

        with tempfile.TemporaryDirectory() as tmp:
            empty = Path(tmp) / "empty.sqlite"
            sqlite3.connect(empty).close()
            closed = []
            real_connect = sqlite3.connect

            class ConnProxy:
                def __init__(self, inner):
                    self._inner = inner

                def execute(self, *args, **kwargs):
                    return self._inner.execute(*args, **kwargs)

                def close(self):
                    closed.append(True)
                    return self._inner.close()

            with mock.patch.object(mod.sqlite3, "connect", side_effect=lambda *a, **k: ConnProxy(real_connect(*a, **k))):
                with self.assertRaises(mod.ReadFailure):
                    mod.open_read_only(empty)
            self.assertEqual(closed, [True])

        # Empty-string end_unix_nano is classified as zero_width / open.
        sp = mod.Span(("claude-code", "Bash", 3, 1, "1700000000000000000", "", "Bash", "t1", "[]", "[]"))
        self.assertTrue(sp.zero_width)

        # Out-of-int64 date range exits 2 cleanly without OverflowError traceback.
        bad_date = subprocess.run(
            [sys.executable, str(SCRIPT), str(self.db), "--until", "2300-01-01"],
            capture_output=True,
            text=True,
        )
        self.assertEqual(bad_date.returncode, 2)
        self.assertIn("bounds", bad_date.stderr)


if __name__ == "__main__":
    unittest.main()
