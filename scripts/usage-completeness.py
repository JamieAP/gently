#!/usr/bin/env python3
"""Compare the token usage Gently recorded with the harnesses' own records, read-only.

    python3 scripts/usage-completeness.py (DB | --query) --since WHEN
        [--until WHEN] [--settle-minutes N] [--exclude-cwd SUBSTR ...]
        [--codex-home DIR] [--claude-dir DIR] [--gemini-dir DIR]
        [--gently BIN] [--backfill] [--json]

Gently's side is the `model_request` spans of a collector: either DB, a
collector SQLite file opened with `mode=ro` (as capture-completeness.py does),
or, with --query, the collector behind `gently spans --name model_request
--json` (the same token or local query watcher the CLI uses).

The ground truth is what the harnesses wrote to disk, opened read-only:
  - Codex: every `token_usage_record` line of the rollouts under
    CODEX_HOME/sessions and CODEX_HOME/archived_sessions (`.jsonl` or zstd
    `.jsonl.zst`), one per API response, keyed by `response_id`. A rollout is
    excluded when its `session_meta` cwd matches --exclude-cwd.
  - Claude Code: every assistant line with a `message.id` and a `usage`
    object under CLAUDE_DIR/projects (main and subagent transcripts). One API
    response is written as several lines sharing `message.id`; the last line
    wins, is credited to that line's own `sessionId` and is windowed by its
    timestamp, as the capture does. `<synthetic>` messages are not responses.
    A project directory whose path matches --exclude-cwd is never opened; a
    line whose cwd matches is dropped with its session.
  - Antigravity: every `PLANNER_RESPONSE` and `CHECKPOINT` line carrying token
    counts in `GEMINI_DIR/<surface>/brain/<conv>/.system_generated/logs/transcript.jsonl`,
    keyed by `ag:<conv>:<step_index>`, with parent/subagent lineage and
    workspace cwd loaded read-only from `conversation_summaries.db`.

WHEN is YYYY-MM-DD (UTC midnight) or an ISO 8601 time (UTC when no offset is
given). The window is [--since, --until); --until defaults to now minus
--settle-minutes (30), because Claude usage is read at the end of each turn
and reaches the collector only on the next export. Only files modified at or
after --since are opened. --exclude-cwd is repeatable and matches
case-insensitively; nothing is excluded unless a value is given.

Per harness it reports API responses matched / missing / extra (Gently spans
in the window whose response the harness never recorded), token totals and
deltas by type, mismatching matched responses, the share of matched responses
with a turn id and the agent attribution of subagent responses, and a verdict
against the thresholds below (stated in the capture-completeness plan, S6 and
S7 acceptance). Nothing from prompts, replies or tool data is read into the
report: only ids, timestamps, the cwd used for exclusion and counts.

With --backfill the window may hold usage recorded by `gently usage backfill`:
a Claude response of a session Gently never traced has no turn id, so the
Claude turn-id share is reported, not required. Everything else is checked
as for live capture, and each harness reports how many matched responses
were recorded by a backfill.

Exit status: 0 PASS, 1 FAIL, 2 when an input cannot be read, 3 when neither
harness has any usage to compare in the window.
"""

import argparse
from collections import Counter, defaultdict
from datetime import date, datetime, timedelta, timezone
import importlib.util
import io
from itertools import takewhile
import json
import os
from pathlib import Path
import sqlite3
import subprocess
import sys
from urllib.parse import quote, unquote

_spec = importlib.util.spec_from_file_location(
    "capture_completeness", Path(__file__).with_name("capture-completeness.py"))
capture = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(capture)
ReadFailure, parse_attrs, open_read_only = capture.ReadFailure, capture.parse_attrs, capture.open_read_only

DEFAULT_EXCLUDE = ()
CODEX, CLAUDE, ANTIGRAVITY = "codex", "claude-code", "antigravity"
# Plan S6/S7: spans equal the harness's responses, token for token.
MAX_MISSING = 0
MAX_EXTRA = 0
MAX_TOKEN_MISMATCHES = 0
# Every Codex PostModelRequest carries turn_id. Claude/Antigravity lines older
# than every turn Gently saw (a session resumed across the upgrade) carry none.
MIN_TURN_SHARE = {CODEX: 1.0, CLAUDE: 0.99, ANTIGRAVITY: 0.99}
# Claude and Antigravity subagent responses carry their agent id. Codex
# sends agent_id only for thread-spawned subagents, so it is reported only.
MIN_SUBAGENT_ATTRIBUTION = {CLAUDE: 1.0, ANTIGRAVITY: 1.0}
TOKENS = {
    CODEX: (("input", "input_tokens"), ("cached_input", "cached_input_tokens"),
            ("cache_write_input", "cache_write_input_tokens"), ("output", "output_tokens"),
            ("reasoning_output", "reasoning_output_tokens")),
    CLAUDE: (("input", "input_tokens"), ("output", "output_tokens"),
             ("cache_read", "cache_read_input_tokens"), ("cache_creation", "cache_creation_input_tokens"),
             ("cache_creation_5m", "cache_creation_5m_input_tokens"),
             ("cache_creation_1h", "cache_creation_1h_input_tokens"), ("thinking", "thinking_tokens")),
    ANTIGRAVITY: (("input", "input_tokens"), ("cache_read", "cache_read_input_tokens"),
                  ("output", "output_tokens")),
}
CLAUDE_USAGE_PATHS = {
    "input": ("input_tokens",), "output": ("output_tokens",), "cache_read": ("cache_read_input_tokens",),
    "cache_creation": ("cache_creation_input_tokens",),
    "cache_creation_5m": ("cache_creation", "ephemeral_5m_input_tokens"),
    "cache_creation_1h": ("cache_creation", "ephemeral_1h_input_tokens"),
    "thinking": ("output_tokens_details", "thinking_tokens"),
}
QUERY_PAGE = 1_000
SPAN_MARGIN_NANOS = 10 * 60 * 1_000_000_000


# --- Records ---------------------------------------------------------------

class Response:
    """One API response, from either side."""

    def __init__(self, harness, key, session, at, tokens, turn=None, agent=None, kind=None, cwd="",
                 backfilled=False):
        self.harness, self.key, self.session, self.at = harness, key, session, at
        self.tokens, self.turn, self.agent, self.kind, self.cwd = tokens, turn, agent, kind, cwd
        self.backfilled = backfilled


def iso_nanos(text):
    """Nanoseconds of an RFC 3339 UTC timestamp, or None."""
    if not isinstance(text, str):
        return None
    try:
        moment = datetime.fromisoformat(text.replace("Z", "+00:00"))
    except ValueError:
        return None
    if moment.tzinfo is None:
        moment = moment.replace(tzinfo=timezone.utc)
    whole = int(moment.replace(microsecond=0).timestamp())
    digits = "".join(takewhile(str.isdigit, text.partition(".")[2]))[:9]
    return whole * 1_000_000_000 + int(digits.ljust(9, "0"))


def count(value):
    return value if isinstance(value, int) and not isinstance(value, bool) and value >= 0 else 0


def dig(value, path):
    for field in path:
        value = value.get(field) if isinstance(value, dict) else None
    return value


def matches(text, needles):
    text = (text or "").lower()
    return any(needle in text for needle in needles)


class Truth:
    """Responses read from disk, first record per key, plus what was excluded."""

    def __init__(self):
        self.responses = {CODEX: {}, CLAUDE: {}, ANTIGRAVITY: {}}
        # Every agent (None: the main thread) whose transcript holds a Claude
        # response: a resumed agent or a fork repeats lines under its own id.
        self.agents = defaultdict(set)
        self.excluded_sessions, self.excluded_keys = set(), set()
        self.files = Counter()
        self.unkeyed = Counter()

    def add(self, response, keep_last):
        found = self.responses[response.harness]
        if keep_last or response.key not in found:
            found[response.key] = response


# --- Codex rollouts --------------------------------------------------------

def open_text(path):
    """A text stream over a rollout, decompressing zstd with the standard library
    when it has it (Python 3.14+) and the zstd tool otherwise."""
    if path.suffix != ".zst":
        return open(path, encoding="utf-8", errors="replace")
    try:
        from compression import zstd
    except ImportError:
        try:
            done = subprocess.run(["zstd", "-dcq", "--", str(path)], capture_output=True, check=True)
        except (OSError, subprocess.CalledProcessError) as error:
            raise ReadFailure(f"cannot decompress {path}: {error}")
        return io.StringIO(done.stdout.decode("utf-8", "replace"))
    return zstd.open(path, "rt", encoding="utf-8", errors="replace")


def json_lines(stream, wanted):
    """Parsed lines containing any of the wanted substrings; a torn line is skipped."""
    for line in stream:
        if any(marker in line for marker in wanted):
            try:
                yield json.loads(line)
            except ValueError:
                continue


def modified_since(path, low):
    try:
        return path.stat().st_mtime_ns >= low
    except OSError:
        return False


def rollout_paths(codex_home, low):
    for folder in ("sessions", "archived_sessions"):
        root = codex_home / folder
        if root.is_dir():
            for path in sorted(root.rglob("rollout-*.jsonl*")):
                if path.name.endswith((".jsonl", ".jsonl.zst")) and modified_since(path, low):
                    yield path


def read_rollout(path, low, high, needles, truth):
    with open_text(path) as stream:
        meta = None
        for record in json_lines(stream, ('"session_meta"', '"token_usage_record"')):
            kind, payload = record.get("type"), record.get("payload")
            if not isinstance(payload, dict):
                continue
            if kind == "session_meta" and meta is None:
                meta = payload
                if matches(payload.get("cwd"), needles):
                    truth.excluded_sessions.add(payload.get("session_id") or payload.get("id"))
                    return "excluded"
            elif kind == "token_usage_record":
                at = iso_nanos(record.get("timestamp"))
                if at is None or not low <= at < high:
                    continue
                key = payload.get("response_id")
                if not isinstance(key, str) or not key:
                    truth.unkeyed[CODEX] += 1
                    continue
                usage = payload.get("usage") if isinstance(payload.get("usage"), dict) else {}
                tokens = {name: count(usage.get(field)) for name, field in TOKENS[CODEX]}
                session = payload.get("session_id") or (meta or {}).get("id")
                truth.add(Response(CODEX, key, session, at, tokens, turn=payload.get("turn_id"),
                                   agent=payload.get("thread_id") if payload.get("thread_id") != session else None),
                          keep_last=False)
    return "read"


# --- Claude transcripts ----------------------------------------------------

def transcript_paths(claude_dir, low, needles):
    root = claude_dir / "projects"
    if not root.is_dir():
        return
    for folder, children, files in os.walk(root):
        # A directory whose path names an excluded cwd is never opened.
        children[:] = sorted(child for child in children
                             if not matches(os.path.join(folder, child), needles))
        for name in sorted(files):
            path = Path(folder) / name
            if name.endswith(".jsonl") and not matches(str(path), needles) and modified_since(path, low):
                yield path


def is_response_model(model):
    return isinstance(model, str) and model and not model.startswith("<")


def read_transcript(path, low, high, needles, truth):
    with open(path, encoding="utf-8", errors="replace") as stream:
        for line in json_lines(stream, ('"usage"',)):
            message = line.get("message")
            if line.get("type") != "assistant" or not isinstance(message, dict):
                continue
            key, usage = message.get("id"), message.get("usage")
            if not isinstance(key, str) or not key or not isinstance(usage, dict):
                continue
            if not is_response_model(message.get("model")):
                continue
            if matches(line.get("cwd"), needles):
                truth.excluded_sessions.add(line.get("sessionId"))
                truth.excluded_keys.add(key)
                continue
            at = iso_nanos(line.get("timestamp"))
            if at is None:
                continue
            tokens = {name: count(dig(usage, CLAUDE_USAGE_PATHS[name])) for name, _ in TOKENS[CLAUDE]}
            response = Response(CLAUDE, key, line.get("sessionId"), at, tokens, agent=line.get("agentId"))
            truth.agents[key].add(line.get("agentId"))
            # Later lines of one response carry its final usage; window by that line.
            if low <= at < high:
                truth.add(response, keep_last=True)
            else:
                truth.responses[CLAUDE].pop(key, None)
    return "read"


# --- Antigravity transcripts -----------------------------------------------

def decode_file_uri(uri):
    if not isinstance(uri, str) or not uri.startswith("file://"):
        return None
    rest = uri[len("file://"):]
    if rest.startswith("localhost"):
        rest = rest[len("localhost"):]
    return unquote(rest) if rest else None


def antigravity_surfaces(gemini_dir):
    if not gemini_dir or not gemini_dir.is_dir():
        return []
    if (gemini_dir / "brain").is_dir():
        return [gemini_dir]
    return [gemini_dir / name for name in ("antigravity-cli", "antigravity", "antigravity-ide")
            if (gemini_dir / name / "brain").is_dir()]


def load_antigravity_summaries(surface):
    db_path = surface / "conversation_summaries.db"
    if not db_path.is_file() or db_path.is_symlink():
        return {}
    quoted = quote(db_path.resolve().as_posix(), safe="/:")
    rows = None
    for mode in ("mode=ro", "immutable=1"):
        conn = None
        try:
            conn = sqlite3.connect(f"file:{quoted}?{mode}", uri=True)
            conn.execute("PRAGMA query_only = ON")
            conn.execute("PRAGMA trusted_schema = OFF")
            rows = list(conn.execute(
                "SELECT conversation_id, parent_conversation_id, agent_name, workspace_uris FROM conversation_summaries"))
            break
        except sqlite3.DatabaseError:
            continue
        finally:
            if conn is not None:
                conn.close()
    if rows is None:
        return {}
    summaries = {}
    for conv_id, parent_id, agent_name, workspace_uris in rows:
        cwds = []
        if isinstance(workspace_uris, str) and workspace_uris:
            try:
                parsed = json.loads(workspace_uris)
            except ValueError:
                parsed = []
            if isinstance(parsed, list):
                cwds = [p for u in parsed if (p := decode_file_uri(u))]
        summaries[conv_id] = (parent_id or None, agent_name or None, cwds)
    return summaries


def resolve_antigravity_lineage(conv_id, summaries):
    cur = conv_id
    seen = {conv_id}
    cwds = list((summaries.get(cur) or (None, None, []))[2])
    for _ in range(32):
        parent = (summaries.get(cur) or (None, None, []))[0]
        if not parent or parent in seen:
            break
        seen.add(parent)
        cur = parent
        for cwd in (summaries.get(cur) or (None, None, []))[2]:
            if cwd not in cwds:
                cwds.append(cwd)
    root = cur
    agent_name = (summaries.get(conv_id) or (None, None, []))[1]
    return root, agent_name, cwds


def read_antigravity_surface(surface, low, high, needles, truth):
    if matches(str(surface), needles):
        return
    brain = surface / "brain"
    if matches(str(brain), needles) or not brain.is_dir():
        return
    summaries = load_antigravity_summaries(surface)
    for conv_dir in sorted(brain.iterdir()):
        if not conv_dir.is_dir() or conv_dir.is_symlink():
            continue
        conv_id = conv_dir.name
        path = conv_dir / ".system_generated" / "logs" / "transcript.jsonl"
        if matches(str(path), needles) or not path.is_file() or path.is_symlink():
            continue
        root_id, agent_name, cwds = resolve_antigravity_lineage(conv_id, summaries)
        if any(matches(cwd, needles) for cwd in cwds):
            truth.excluded_sessions.add(root_id)
            truth.files[(ANTIGRAVITY, "excluded")] += 1
            continue
        if not modified_since(path, low):
            continue
        try:
            with open(path, encoding="utf-8", errors="replace") as stream:
                for line in json_lines(stream, ('"PLANNER_RESPONSE"', '"CHECKPOINT"')):
                    kind = line.get("type")
                    if kind not in ("PLANNER_RESPONSE", "CHECKPOINT"):
                        continue
                    step_index = line.get("step_index")
                    if not isinstance(step_index, int) or isinstance(step_index, bool) or step_index < 0:
                        continue
                    if kind == "PLANNER_RESPONSE" and not is_response_model(line.get("model")):
                        continue
                    if not any(isinstance(line.get(k), int) and not isinstance(line.get(k), bool)
                               for k in ("input_tokens", "cache_read_tokens", "output_tokens")):
                        continue
                    at = iso_nanos(line.get("created_at"))
                    if at is None:
                        continue
                    key = f"ag:{conv_id}:{step_index}"
                    tokens = {
                        "input": count(line.get("input_tokens")),
                        "cache_read": count(line.get("cache_read_tokens")),
                        "output": count(line.get("output_tokens")),
                    }
                    agent = conv_id if conv_id != root_id else None
                    # Some Antigravity subagents have `agent_name` set while
                    # `parent_conversation_id` is empty in summaries.db; live
                    # hooks still carry their `rootConversationId` and attribute
                    # them under `agent_id = conv_id`.
                    if agent:
                        truth.agents[key].add(agent)
                    elif agent_name:
                        truth.agents[key].update((None, conv_id))
                    response = Response(ANTIGRAVITY, key, root_id, at, tokens, agent=agent,
                                        cwd=cwds[0] if cwds else "")
                    if low <= at < high:
                        truth.add(response, keep_last=True)
                    else:
                        truth.responses[ANTIGRAVITY].pop(key, None)
        except OSError as error:
            raise ReadFailure(f"cannot read {path}: {error}")
        truth.files[(ANTIGRAVITY, "read")] += 1


def read_truth(codex_home, claude_dir, gemini_dir, low, high, needles):
    truth = Truth()
    for paths, reader, label in ((rollout_paths(codex_home, low), read_rollout, CODEX),
                                 (transcript_paths(claude_dir, low, needles), read_transcript, CLAUDE)):
        for path in paths:
            try:
                outcome = reader(path, low, high, needles, truth)
            except (OSError, ReadFailure) as error:
                raise ReadFailure(f"cannot read {path}: {error}")
            truth.files[(label, outcome)] += 1
    for surface in antigravity_surfaces(gemini_dir):
        read_antigravity_surface(surface, low, high, needles, truth)
    return truth


# --- Gently spans ----------------------------------------------------------

def span_response(row, index):
    """A Response from a model_request span row, or None when it reports no usage."""
    harness, session, start, turn_column, attrs_json, resource_json = row
    attrs, resource = parse_attrs(attrs_json), parse_attrs(resource_json)
    if not any(key.startswith("gently.usage.") and key != "gently.usage.source" for key in attrs):
        return None
    key = attrs.get("gently.message.id") if harness == CLAUDE else attrs.get("gently.response_id")
    if not key:
        key = f"span-without-response-id:{index}"
    tokens = {name: capture.as_int(attrs.get("gently.usage." + field)) or 0
              for name, field in TOKENS.get(harness, ())}
    return Response(harness, key, session, capture.as_int(start) or 0, tokens,
                    turn=turn_column or attrs.get("gently.turn_id"), agent=attrs.get("gently.agent_id"),
                    kind=attrs.get("gently.request_kind"),
                    cwd=resource.get("gently.cwd") or attrs.get("gently.cwd") or "",
                    backfilled=bool(attrs.get("gently.usage.backfill")))


def db_rows(path, low, high):
    conn = open_read_only(path)
    try:
        columns, tables = capture.schema_of(conn)
        turn = "s.turn_id" if "turn_id" in columns else "NULL"
        if "resource_id" in columns and "span_resources" in tables:
            resource = "COALESCE(s.resource_json, r.resource_json)"
            join = ("LEFT JOIN span_resources r ON r.id = s.resource_id "
                    "AND r.tenant_id = s.tenant_id AND r.device_id = s.source_device_id")
        else:
            resource, join = "s.resource_json", ""
        sql = (f"SELECT s.harness, s.session_id, s.start_unix_nano, {turn}, s.attrs_json, {resource} "
               f"FROM spans s {join} WHERE s.name = 'model_request' "
               f"AND CAST(s.start_unix_nano AS INTEGER) >= ? AND CAST(s.start_unix_nano AS INTEGER) < ? "
               f"ORDER BY s.span_id")
        return list(conn.execute(sql, (low - SPAN_MARGIN_NANOS, high + SPAN_MARGIN_NANOS)))
    except sqlite3.DatabaseError as error:
        raise ReadFailure(f"cannot read {path}: {error}")
    finally:
        conn.close()


def query_rows(gently, low, high):
    """Page `gently spans` by start time; rows sharing a start are deduplicated."""
    rows, seen, since = [], set(), low - SPAN_MARGIN_NANOS
    until = high + SPAN_MARGIN_NANOS
    while True:
        command = [gently, "spans", "--name", "model_request", "--since", str(since), "--until", str(until),
                   "--order", "start_asc", "--limit", str(QUERY_PAGE), "--json"]
        try:
            done = subprocess.run(command, capture_output=True, timeout=120)
        except (OSError, subprocess.TimeoutExpired) as error:
            raise ReadFailure(f"cannot run {gently} spans: {error}")
        if done.returncode != 0:
            raise ReadFailure(f"{gently} spans exited {done.returncode}: "
                              + done.stderr.decode(errors="replace").strip()[-500:])
        try:
            page = json.loads(done.stdout or b"[]")
        except ValueError:
            raise ReadFailure(f"{gently} spans did not print JSON")
        fresh = [row for row in page if row.get("span_id") not in seen]
        for row in fresh:
            seen.add(row.get("span_id"))
            rows.append((row.get("harness"), row.get("session_id"), row.get("start_unix_nano"),
                         row.get("turn_id"), row.get("attrs_json"), row.get("resource_json")))
        if len(page) < QUERY_PAGE:
            return rows
        last = capture.as_int(page[-1].get("start_unix_nano"))
        if not fresh or last is None:
            raise ReadFailure(f"more than {QUERY_PAGE} model_request spans share one start time; use the DB")
        since = last


def read_gently(rows, truth, needles):
    """Keyed spans per harness (lowest-sorted row first per key, as the collector counts).
    A Claude line is excluded by its own cwd, so only its response is left
    out; a Codex rollout by its thread's, so its whole session is."""
    spans = {CODEX: {}, CLAUDE: {}, ANTIGRAVITY: {}}
    for index, row in enumerate(rows):
        response = span_response(row, index)
        if response is None or response.harness not in spans:
            continue
        session_excluded = response.harness in (CODEX, ANTIGRAVITY) and response.session in truth.excluded_sessions
        # A response with a copy outside the excluded cwd is still compared.
        key_excluded = response.key in truth.excluded_keys and response.key not in truth.responses[response.harness]
        if matches(response.cwd, needles) or session_excluded or key_excluded:
            continue
        spans[response.harness].setdefault(response.key, response)
    return spans


# --- Comparison ------------------------------------------------------------

def share(part, whole):
    return round(part / whole, 4) if whole else None


def compare(harness, truth, spans, low, high, unkeyed, backfill=False, agents=None):
    expected, recorded = truth, spans
    names = [name for name, _ in TOKENS[harness]]
    tokens = {name: {"truth": 0, "gently": 0, "delta": 0, "mismatched_responses": 0} for name in names}
    sessions = defaultdict(lambda: {"truth": 0, "matched": 0, "missing": 0, "extra": 0, "mismatched": 0})
    matched = missing = mismatched = with_turn = backfilled = 0
    subagents = attributed = main_with_agent = 0
    for key, response in expected.items():
        session = sessions[response.session or "unknown"]
        session["truth"] += 1
        for name in names:
            tokens[name]["truth"] += response.tokens[name]
        span = recorded.get(key)
        if span is None:
            missing += 1
            session["missing"] += 1
            continue
        matched += 1
        session["matched"] += 1
        differs = False
        for name in names:
            tokens[name]["gently"] += span.tokens[name]
            if span.tokens[name] != response.tokens[name]:
                tokens[name]["mismatched_responses"] += 1
                differs = True
        mismatched += differs
        session["mismatched"] += differs
        with_turn += bool(span.turn)
        backfilled += span.backfilled
        # Any agent whose transcript holds the response may be credited with it.
        writers = (agents or {}).get(key) or {response.agent}
        if response.agent:
            subagents += 1
            attributed += span.agent in writers if harness in (CLAUDE, ANTIGRAVITY) else bool(span.agent)
        else:
            main_with_agent += bool(span.agent) and harness in (CLAUDE, ANTIGRAVITY) and span.agent not in writers
    extra = Counter()
    for key, span in recorded.items():
        if key not in expected and low <= span.at < high:
            extra[span.kind or "response"] += 1
            sessions[span.session or "unknown"]["extra"] += 1
            for name in names:
                tokens[name]["gently"] += span.tokens[name]
    for row in tokens.values():
        row["delta"] = row["gently"] - row["truth"]
    # Compaction requests are API calls Codex may not record per response; listed, not failed.
    # The hook names them foreground_ or background_compaction, a backfill compaction.
    failing_extra = sum(n for kind, n in extra.items() if not kind.endswith("compaction"))
    # A backfilled Claude or Antigravity session Gently never traced has no turns to stamp.
    turn_threshold = None if backfill and harness in (CLAUDE, ANTIGRAVITY) else MIN_TURN_SHARE[harness]
    report = {
        "responses": {"truth": len(expected), "matched": matched, "missing": missing,
                      "extra": sum(extra.values()), "extra_by_kind": dict(sorted(extra.items())),
                      "truth_without_response_id": unkeyed, "backfilled": backfilled},
        "tokens": tokens,
        "mismatched_responses": mismatched,
        "turn_id": {"matched_with_turn_id": with_turn, "share": share(with_turn, matched),
                    "threshold": turn_threshold},
        "agents": {"subagent_responses": subagents, "attributed": attributed,
                   "share": share(attributed, subagents),
                   "threshold": MIN_SUBAGENT_ATTRIBUTION.get(harness),
                   "main_responses_with_agent_id": main_with_agent},
        "sessions": {"total": len(sessions),
                     "with_differences": {name: row for name, row in sorted(sessions.items())
                                          if row["missing"] or row["extra"] or row["mismatched"]}},
    }
    report["verdict"], report["reasons"] = verdict(harness, report, failing_extra)
    return report


def verdict(harness, report, failing_extra):
    responses = report["responses"]
    if not responses["truth"] and not responses["extra"]:
        return "NO DATA", []
    reasons = []
    if responses["missing"] + responses["truth_without_response_id"] > MAX_MISSING:
        reasons.append(f"{responses['missing'] + responses['truth_without_response_id']} responses missing")
        if responses["matched"] == 0 and harness in (CLAUDE, ANTIGRAVITY):
            flag = "--claude" if harness == CLAUDE else "--antigravity"
            reasons.append(f"no {harness} usage recorded at all: is capture_usage = true "
                           f"(gently init {flag}) and is the exporter running?")
    if failing_extra > MAX_EXTRA:
        reasons.append(f"{failing_extra} recorded responses the harness never wrote")
    if report["mismatched_responses"] > MAX_TOKEN_MISMATCHES:
        reasons.append(f"{report['mismatched_responses']} matched responses with different token counts")
    turn = report["turn_id"]
    if turn["share"] is not None and turn["threshold"] is not None and turn["share"] < turn["threshold"]:
        reasons.append(f"turn id on {turn['share'] * 100:.1f}% of matched responses "
                       f"(threshold {turn['threshold'] * 100:.0f}%)")
    agents = report["agents"]
    if agents["threshold"] is not None and agents["share"] is not None and agents["share"] < agents["threshold"]:
        reasons.append(f"subagent attribution {agents['share'] * 100:.1f}% "
                       f"(threshold {agents['threshold'] * 100:.0f}%)")
    if agents["threshold"] is not None and agents["main_responses_with_agent_id"]:
        reasons.append(f"{agents['main_responses_with_agent_id']} main-thread responses carry an agent id")
    return ("FAIL" if reasons else "PASS"), reasons


def collect(args, needles, low, high):
    truth = read_truth(args.codex_home, args.claude_dir, args.gemini_dir, low, high, needles)
    rows = query_rows(args.gently, low, high) if args.query else db_rows(args.db, low, high)
    spans = read_gently(rows, truth, needles)
    harnesses = {harness: compare(harness, truth.responses[harness], spans[harness], low, high,
                                  truth.unkeyed[harness], backfill=args.backfill,
                                  agents=truth.agents if harness in (CLAUDE, ANTIGRAVITY) else None)
                 for harness in (CODEX, CLAUDE, ANTIGRAVITY)}
    verdicts = {report["verdict"] for report in harnesses.values()}
    overall = "FAIL" if "FAIL" in verdicts else "PASS" if "PASS" in verdicts else "NO DATA"
    return {
        "window": {"since": nanos_iso(low), "until": nanos_iso(high)},
        "exclude_cwd": list(needles),
        "excluded_sessions": len(truth.excluded_sessions - {None}),
        "files": {f"{harness}:{outcome}": n for (harness, outcome), n in sorted(truth.files.items())},
        "source": "query" if args.query else "db",
        "backfill": args.backfill,
        "harnesses": harnesses,
        "verdict": overall,
    }


# --- Formatting ------------------------------------------------------------

def nanos_iso(nanos):
    return datetime.fromtimestamp(nanos // 1_000_000_000, tz=timezone.utc).isoformat().replace("+00:00", "Z")


def percent(value):
    return "-" if value is None else f"{value * 100:.1f}%"


def indent(text):
    return "\n".join("  " + line for line in text.splitlines())


def format_text(report):
    window = report["window"]
    out = [f"Usage completeness, {window['since']} .. {window['until']} (UTC), gently from {report['source']}",
           f"Excluded cwd/transcript substrings: {', '.join(report['exclude_cwd']) or 'none'} "
           f"({report['excluded_sessions']} sessions)"]
    for harness, r in report["harnesses"].items():
        responses, turn, agents = r["responses"], r["turn_id"], r["agents"]
        out += ["", f"{harness}: {r['verdict']}",
                f"  responses  truth {responses['truth']}  matched {responses['matched']}  "
                f"missing {responses['missing']}  extra {responses['extra']}"
                + (f" {responses['extra_by_kind']}" if responses["extra"] else "")
                + (f"  without response id {responses['truth_without_response_id']}"
                   if responses["truth_without_response_id"] else "")
                + (f"  backfilled {responses['backfilled']}" if responses["backfilled"] else ""),
                f"  turn id    {percent(turn['share'])} of matched "
                + (f"(threshold {percent(turn['threshold'])})" if turn["threshold"] is not None
                   else "(reported only: backfill)"),
                f"  subagents  {agents['attributed']}/{agents['subagent_responses']} attributed"
                + (f" (threshold {percent(agents['threshold'])})" if agents["threshold"] is not None
                   else " (reported only)")
                + (f", {agents['main_responses_with_agent_id']} main-thread with an agent id"
                   if agents["main_responses_with_agent_id"] else ""),
                indent(capture.table(["tokens", "truth", "gently", "delta", "mismatched"],
                                     [[name, row["truth"], row["gently"], row["delta"], row["mismatched_responses"]]
                                      for name, row in r["tokens"].items()]))]
        differing = r["sessions"]["with_differences"]
        out.append(f"  sessions   {r['sessions']['total']}, {len(differing)} with differences")
        if differing:
            rows = [[name, row["truth"], row["matched"], row["missing"], row["extra"], row["mismatched"]]
                    for name, row in sorted(differing.items(), key=lambda item: -item[1]["missing"])[:20]]
            out.append(indent(capture.table(["session", "truth", "matched", "missing", "extra", "mismatched"],
                                            rows)))
        out += [f"  - {reason}" for reason in r["reasons"]]
    out += ["", f"Verdict: {report['verdict']}"]
    return "\n".join(out)


# --- Command line ----------------------------------------------------------

def moment(text):
    """YYYY-MM-DD or ISO 8601 as UTC nanoseconds."""
    try:
        day = date.fromisoformat(text)
        parsed = datetime(day.year, day.month, day.day, tzinfo=timezone.utc)
    except ValueError:
        try:
            parsed = datetime.fromisoformat(text.replace("Z", "+00:00"))
        except ValueError:
            raise argparse.ArgumentTypeError(f"{text!r} is not a date or ISO 8601 time")
        if parsed.tzinfo is None:
            parsed = parsed.replace(tzinfo=timezone.utc)
    return int(parsed.timestamp() * 1_000_000) * 1_000


def parse_args(argv):
    home = Path.home()
    parser = argparse.ArgumentParser(
        description="Compare Gently's recorded token usage with Codex rollouts and Claude transcripts (read-only).")
    parser.add_argument("db", nargs="?", help="collector SQLite database file")
    parser.add_argument("--query", action="store_true",
                        help="read spans through `gently spans` (token or local query watcher) instead of DB")
    parser.add_argument("--since", type=moment, required=True, metavar="WHEN",
                        help="window start: YYYY-MM-DD or ISO 8601 time, e.g. the install time")
    parser.add_argument("--until", type=moment, metavar="WHEN", help="window end (exclusive)")
    parser.add_argument("--settle-minutes", type=int, default=30,
                        help="default --until is now minus this many minutes (default 30)")
    parser.add_argument("--exclude-cwd", action="append", default=[], metavar="SUBSTR",
                        help="exclude sessions whose cwd or transcript path contains SUBSTR "
                             "(case-insensitive; repeatable; nothing is excluded by default)")
    parser.add_argument("--codex-home", type=Path,
                        default=Path(os.environ.get("CODEX_HOME") or home / ".codex"))
    parser.add_argument("--claude-dir", type=Path,
                        default=Path(os.environ.get("CLAUDE_CONFIG_DIR") or home / ".claude"))
    parser.add_argument("--gemini-dir", type=Path, default=home / ".gemini")
    parser.add_argument("--gently", default="gently", help="gently executable for --query")
    parser.add_argument("--backfill", action="store_true",
                        help="the window includes usage recorded by `gently usage backfill`: "
                             "the Claude turn-id share is reported, not required")
    parser.add_argument("--json", action="store_true", help="print one JSON object instead of tables")
    args = parser.parse_args(argv)
    if bool(args.db) == args.query:
        parser.error("give a collector DB path or --query, not both")
    if args.until is None:
        now = datetime.now(timezone.utc) - timedelta(minutes=args.settle_minutes)
        args.until = int(now.timestamp() * 1_000_000) * 1_000
    if args.since >= args.until:
        parser.error("--since is not before --until")
    return args


def main(argv=None):
    args = parse_args(argv)
    needles = sorted({needle.lower() for needle in (*DEFAULT_EXCLUDE, *args.exclude_cwd) if needle})
    try:
        report = collect(args, needles, args.since, args.until)
    except ReadFailure as failure:
        print(f"usage-completeness: {failure}", file=sys.stderr)
        return 2
    print(json.dumps(report, indent=2, sort_keys=True) if args.json else format_text(report))
    return {"PASS": 0, "FAIL": 1}.get(report["verdict"], 3)


if __name__ == "__main__":
    sys.exit(main())
