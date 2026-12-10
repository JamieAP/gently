#!/usr/bin/env python3
"""Measure capture completeness from a collector database, read-only.

    python3 scripts/capture-completeness.py DB [--since YYYY-MM-DD]
        [--until YYYY-MM-DD] [--exclude-cwd SUBSTR ...] [--json]

DB is a collector SQLite file. It is opened with `mode=ro` (falling back to
`immutable=1`, with a warning on stderr, when locking or WAL state refuses a
read-only open) and is never written. The window filters on a span's start
time in UTC days; --since and --until are both inclusive. --exclude-cwd drops,
before any counting, every span whose working directory or transcript path
contains SUBSTR (case-insensitive). Those come from the `gently.cwd` and
`gently.transcript_path` resource attributes (inline or through
span_resources) and the span's own transcript path attributes.

A tool execution is a kind 3 span with a tool_name that is not a
PermissionRequest or PermissionDenied marker (the worker's TOOL_EXECUTION).
A tool span is open when `gently.tool_state` is `open`, or when it has no
tool_state and ends where it starts with unset status.

Exit status is 0 on success and 2 when the database cannot be read or has no
spans table.

JSON output (`--json`) is one object with these keys:

    window            {"since": "YYYY-MM-DD" | null, "until": "YYYY-MM-DD" | null}
    exclude_cwd       the substrings given
    excluded_spans    spans dropped by --exclude-cwd
    harnesses         object keyed by harness (always claude-code and codex,
                      plus any other harness found; "unknown" when null), each:
      tool_executions     count
      open                {"count", "share"}  share is null when there are none
      errors              {"count", "share"}  status 2
      error_types         {"permission_denied", "not_executed", "no_result",
                           "other", "none"}  by gently.error_type; sums to
                           tool_executions
      settled_by          {gently.settled_by value: count}
      agent_spans         {"total", "phantom", "phantom_without_agent_type",
                           "phantom_with_agent_type"}  phantom = SubagentStop,
                           zero width
      codex_gaps          null, except for codex: {"missing_agent_id",
                           "missing_turn_id"}  tool executions carrying an
                           agent_type but no agent_id, and with neither a
                           turn_id column nor a gently.turn_id attribute
      weekly              list of {"week" (Monday, UTC), "tool_executions",
                           "open", "open_share", "errors", "error_share"}
"""

import argparse
from collections import Counter
from datetime import date, datetime, timedelta, timezone
import json
from pathlib import Path
import sqlite3
import sys
import urllib.parse

MARKER_EVENTS = {"PermissionRequest", "PermissionDenied"}
ERROR_TYPES = ("permission_denied", "not_executed", "no_result")
KNOWN_HARNESSES = ("claude-code", "codex")
TRANSCRIPT_KEYS = ("gently.transcript_path", "gently.agent_transcript_path")
NANOS_PER_DAY = 86_400 * 1_000_000_000


class ReadFailure(Exception):
    pass


# --- Parsing ---------------------------------------------------------------

def parse_attrs(text):
    """Return {key: str} for an OTLP KeyValue array; the first key wins."""
    try:
        items = json.loads(text) if text else []
    except ValueError:
        return {}
    if isinstance(items, dict):
        items = items.get("attributes", [])
    found = {}
    for item in items if isinstance(items, list) else []:
        if not isinstance(item, dict) or not isinstance(item.get("key"), str):
            continue
        value = item.get("value")
        if isinstance(value, dict):
            value = next(iter(value.values()), None)
        if value is not None:
            found.setdefault(item["key"], str(value))
    return found


INT64_MIN = -(2**63)
INT64_MAX = 2**63 - 1


def day_start_nanos(day):
    moment = datetime(day.year, day.month, day.day, tzinfo=timezone.utc)
    return int(moment.timestamp()) * 1_000_000_000


def window_bounds(since, until):
    """Return the [low, high) nanosecond bounds; either may be None."""
    low = day_start_nanos(since) if since else None
    high = day_start_nanos(until) + NANOS_PER_DAY if until else None
    for bound in (low, high):
        if bound is not None and not (INT64_MIN <= bound <= INT64_MAX):
            raise ReadFailure("date range is outside supported SQLite nanosecond bounds (1677..2262)")
    return low, high


def week_of(start_nanos):
    """Return the Monday (YYYY-MM-DD, UTC) of the ISO week holding a start time."""
    if start_nanos is None or isinstance(start_nanos, bool) or not isinstance(start_nanos, int):
        return "unknown"
    try:
        day = datetime.fromtimestamp(start_nanos // 1_000_000_000, tz=timezone.utc).date()
    except (OverflowError, OSError, ValueError):
        return "unknown"
    return (day - timedelta(days=day.weekday())).isoformat()


def as_int(text):
    try:
        return int(text)
    except (TypeError, ValueError):
        return None


class Span:
    """The few fields of one spans row the measurements need."""

    def __init__(self, row):
        (self.harness, self.name, self.kind, self.status, self.start, self.end,
         self.tool_name, self.turn_id, attrs_json, resource_json) = row
        self.attrs = parse_attrs(attrs_json)
        self.resource = parse_attrs(resource_json)
        self.start_nanos = as_int(self.start)
        end_nanos = as_int(self.end)
        # A span with no end yet is as unfinished as one that ends at its start.
        self.zero_width = end_nanos is None or end_nanos == self.start_nanos

    def attr(self, key):
        return self.attrs.get(key, "")

    @property
    def event(self):
        return self.attr("gently.event")

    def locations(self):
        """Lowercased working directories and transcript paths of this span."""
        values = [self.resource.get("gently.cwd", ""), self.attr("gently.cwd"),
                  self.resource.get("gently.transcript_path", "")]
        values += [self.attr(key) for key in TRANSCRIPT_KEYS]
        return [value.lower() for value in values if value]


# --- Classification --------------------------------------------------------

def is_tool_execution(span):
    return span.kind == 3 and span.tool_name is not None and span.event not in MARKER_EVENTS


def is_agent_span(span):
    return span.name.lower().startswith("agent:")


def is_open(span):
    state = span.attr("gently.tool_state")
    if state:
        return state == "open"
    return span.zero_width and span.status == 0


def is_excluded(span, needles):
    return any(needle in location for needle in needles for location in span.locations())


def error_type(span):
    value = span.attr("gently.error_type")
    if not value:
        return "none"
    return value if value in ERROR_TYPES else "other"


def is_phantom(span):
    return is_agent_span(span) and span.event == "SubagentStop" and span.zero_width


def missing_agent_id(span):
    return bool(span.attr("gently.agent_type")) and not span.attr("gently.agent_id")


def missing_turn_id(span):
    return not span.turn_id and not span.attr("gently.turn_id")


# --- Tallying --------------------------------------------------------------

def share(count, total):
    return round(count / total, 4) if total else None


class Tally:
    def __init__(self):
        self.tools = self.open = self.errors = 0
        self.error_types = Counter({name: 0 for name in (*ERROR_TYPES, "other", "none")})
        self.settled_by = Counter()
        self.agents = self.phantom = self.phantom_typed = 0
        self.agent_gap = self.turn_gap = 0
        self.weeks = {}

    def add_tool(self, span):
        opened, errored = is_open(span), span.status == 2
        self.tools += 1
        self.open += opened
        self.errors += errored
        self.error_types[error_type(span)] += 1
        if span.attr("gently.settled_by"):
            self.settled_by[span.attr("gently.settled_by")] += 1
        self.agent_gap += missing_agent_id(span)
        self.turn_gap += missing_turn_id(span)
        week = self.weeks.setdefault(week_of(span.start_nanos), [0, 0, 0])
        week[0] += 1
        week[1] += opened
        week[2] += errored

    def add_agent(self, span):
        self.agents += 1
        if is_phantom(span):
            self.phantom += 1
            self.phantom_typed += bool(span.attr("gently.agent_type"))

    def report(self, harness):
        return {
            "tool_executions": self.tools,
            "open": {"count": self.open, "share": share(self.open, self.tools)},
            "errors": {"count": self.errors, "share": share(self.errors, self.tools)},
            "error_types": dict(self.error_types),
            "settled_by": dict(sorted(self.settled_by.items())),
            "agent_spans": {
                "total": self.agents,
                "phantom": self.phantom,
                "phantom_without_agent_type": self.phantom - self.phantom_typed,
                "phantom_with_agent_type": self.phantom_typed,
            },
            "codex_gaps": {"missing_agent_id": self.agent_gap, "missing_turn_id": self.turn_gap}
            if harness == "codex" else None,
            "weekly": [
                {"week": week, "tool_executions": total, "open": opened,
                 "open_share": share(opened, total), "errors": errored,
                 "error_share": share(errored, total)}
                for week, (total, opened, errored) in sorted(self.weeks.items())
            ],
        }


def measure(spans, needles):
    """Return (per-harness reports, excluded span count) for iterable spans."""
    tallies = {name: Tally() for name in KNOWN_HARNESSES}
    excluded = 0
    for span in spans:
        if needles and is_excluded(span, needles):
            excluded += 1
            continue
        tally = tallies.setdefault(span.harness or "unknown", Tally())
        if is_tool_execution(span):
            tally.add_tool(span)
        if is_agent_span(span):
            tally.add_agent(span)
    return {name: tallies[name].report(name) for name in sorted(tallies)}, excluded


# --- Reading ---------------------------------------------------------------

def build_query(columns, tables, low, high):
    """Return (sql, params) selecting the candidate spans, resource resolved."""
    turn = "s.turn_id" if "turn_id" in columns else "NULL"
    if "resource_id" in columns and "span_resources" in tables:
        resource = "COALESCE(s.resource_json, r.resource_json)"
        join = ("LEFT JOIN span_resources r ON r.id = s.resource_id "
                "AND r.tenant_id = s.tenant_id AND r.device_id = s.source_device_id")
    else:
        resource, join = "s.resource_json", ""
    where = ["((s.kind = 3 AND s.tool_name IS NOT NULL) OR s.name LIKE 'agent:%')"]
    params = []
    if low is not None:
        where.append("CAST(s.start_unix_nano AS INTEGER) >= ?")
        params.append(low)
    if high is not None:
        where.append("CAST(s.start_unix_nano AS INTEGER) < ?")
        params.append(high)
    sql = (f"SELECT s.harness, s.name, s.kind, s.status, s.start_unix_nano, s.end_unix_nano, "
           f"s.tool_name, {turn}, s.attrs_json, {resource} FROM spans s {join} "
           f"WHERE {' AND '.join(where)}")
    return sql, params


def schema_of(conn):
    tables = {row[0] for row in conn.execute("SELECT name FROM sqlite_master WHERE type = 'table'")}
    if "spans" not in tables:
        raise ReadFailure("the database has no spans table")
    return {row[1] for row in conn.execute("PRAGMA table_info(spans)")}, tables


def open_read_only(path):
    """Open path read-only, retrying immutable when a read-only open is refused."""
    if not Path(path).is_file():
        raise ReadFailure(f"{path} is not a readable file")
    quoted = urllib.parse.quote(Path(path).resolve().as_posix(), safe="/:")
    last = None
    for mode, warning in (("mode=ro", None),
                          ("immutable=1", "warning: read-only open failed (WAL or locking); "
                                          "reading as immutable, so recent writes may be missed")):
        conn = None
        try:
            conn = sqlite3.connect(f"file:{quoted}?{mode}", uri=True)
            conn.execute("PRAGMA trusted_schema = OFF")
            schema_of(conn)
        except sqlite3.DatabaseError as error:
            if conn is not None:
                conn.close()
            last = error
            continue
        except ReadFailure:
            if conn is not None:
                conn.close()
            raise
        if warning:
            print(warning, file=sys.stderr)
        return conn
    raise ReadFailure(f"cannot read {path} as a SQLite database: {last}")


def read_spans(conn, low, high):
    columns, tables = schema_of(conn)
    sql, params = build_query(columns, tables, low, high)
    for row in conn.execute(sql, params):
        yield Span(row)


def collect(path, since, until, needles):
    conn = open_read_only(path)
    try:
        harnesses, excluded = measure(read_spans(conn, *window_bounds(since, until)), needles)
    except sqlite3.DatabaseError as error:
        raise ReadFailure(f"cannot read {path}: {error}")
    finally:
        conn.close()
    return {
        "window": {"since": since.isoformat() if since else None,
                   "until": until.isoformat() if until else None},
        "exclude_cwd": list(needles),
        "excluded_spans": excluded,
        "harnesses": harnesses,
    }


# --- Formatting ------------------------------------------------------------

def percent(value):
    return "-" if value is None else f"{value * 100:.1f}%"


def table(header, rows):
    widths = [max(len(str(cell)) for cell in column) for column in zip(header, *rows)]
    lines = ["  ".join(str(cell).ljust(width) if index == 0 else str(cell).rjust(width)
                       for index, (cell, width) in enumerate(zip(row, widths))).rstrip()
             for row in (header, *rows)]
    return "\n".join(lines)


def format_text(report):
    window, harnesses = report["window"], report["harnesses"]
    span = f"{window['since'] or 'start'} .. {window['until'] or 'now'}"
    out = [f"Capture completeness, start time {span} (UTC)"]
    if report["exclude_cwd"]:
        out.append(f"Excluded {report['excluded_spans']} spans matching cwd/transcript: "
                   + ", ".join(report["exclude_cwd"]))
    sections = [
        ("Tool executions", ["harness", "tools", "open", "open%", "errors", "error%"],
         lambda h, r: [h, r["tool_executions"], r["open"]["count"], percent(r["open"]["share"]),
                       r["errors"]["count"], percent(r["errors"]["share"])]),
        ("Tool spans by gently.error_type",
         ["harness", *ERROR_TYPES, "other", "none"],
         lambda h, r: [h, *(r["error_types"][k] for k in (*ERROR_TYPES, "other", "none"))]),
        ("Agent spans", ["harness", "total", "phantom", "no agent_type", "with agent_type"],
         lambda h, r: [h, r["agent_spans"]["total"], r["agent_spans"]["phantom"],
                       r["agent_spans"]["phantom_without_agent_type"],
                       r["agent_spans"]["phantom_with_agent_type"]]),
    ]
    for title, header, row in sections:
        out += ["", title, table(header, [row(h, r) for h, r in harnesses.items()])]
    settled = [[h, key, count] for h, r in harnesses.items() for key, count in r["settled_by"].items()]
    out += ["", "Settled tool spans by gently.settled_by",
            table(["harness", "settled_by", "spans"], settled) if settled else "none"]
    gaps = harnesses.get("codex", {}).get("codex_gaps")
    if gaps:
        out += ["", "Codex tool executions with a gap",
                table(["gap", "spans"], [["agent_type without agent_id", gaps["missing_agent_id"]],
                                         ["no turn_id", gaps["missing_turn_id"]]])]
    weekly = [[h, w["week"], w["tool_executions"], percent(w["open_share"]), percent(w["error_share"])]
              for h, r in harnesses.items() for w in r["weekly"]]
    out += ["", "Per week (Monday, UTC)",
            table(["harness", "week", "tools", "open%", "error%"], weekly) if weekly else "none"]
    return "\n".join(out)


# --- Command line ----------------------------------------------------------

def iso_date(text):
    try:
        return date.fromisoformat(text)
    except ValueError:
        raise argparse.ArgumentTypeError(f"{text!r} is not a YYYY-MM-DD date")


def parse_args(argv):
    parser = argparse.ArgumentParser(description="Measure capture completeness from a collector database (read-only).")
    parser.add_argument("db", help="collector SQLite database file")
    parser.add_argument("--since", type=iso_date, metavar="YYYY-MM-DD", help="first UTC day to include")
    parser.add_argument("--until", type=iso_date, metavar="YYYY-MM-DD", help="last UTC day to include")
    parser.add_argument("--exclude-cwd", action="append", default=[], metavar="SUBSTR",
                        help="drop spans whose cwd or transcript path contains SUBSTR (case-insensitive; repeatable)")
    parser.add_argument("--json", action="store_true", help="print one JSON object instead of tables")
    args = parser.parse_args(argv)
    if args.since and args.until and args.since > args.until:
        parser.error("--since is after --until")
    return args


def main(argv=None):
    args = parse_args(argv)
    needles = [needle.lower() for needle in args.exclude_cwd if needle]
    try:
        report = collect(args.db, args.since, args.until, needles)
    except ReadFailure as failure:
        print(f"capture-completeness: {failure}", file=sys.stderr)
        return 2
    print(json.dumps(report, indent=2, sort_keys=True) if args.json else format_text(report))
    return 0


if __name__ == "__main__":
    sys.exit(main())
