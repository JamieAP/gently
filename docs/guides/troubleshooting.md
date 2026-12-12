# Troubleshooting

Start with local health, then test a collector query from an authenticated
process. These checks distinguish missing capture, queued export and query
authentication problems.

```sh
gently --version
gently status
```

`status` uses the local state directory. It does not contact the collector or
need a token. Do not print tokens or process environments when diagnosing
authentication.

## Read the health fields

| Field | What to look for |
| --- | --- |
| `capture_degraded`, `last_capture`, `last_capture_outcome` | Check whether hooks stored encrypted content, metadata only, or encountered a fixed capture-failure category. A recent hook timestamp alone does not prove delivery. |
| `capture_<outcome>` | Cumulative counts per fixed category. `policy_unavailable`, `policy_expired`, `oversized`, `raw_capacity`, `seal_failed` and `raw_store_failed` kept metadata but dropped ciphertext; `invalid_hook` and `capture_failed` lost the event. See [`gently status`](../reference/cli.md#gently-status---json---check). |
| `recipient_policy`, `policy_expires_unix_secs` | Signed policy is checked without unlocking a reader. Renewal is needed when expired; `expiring_soon` means at most seven days remain. |
| `export_state` | The first row. `idle` means nothing is queued, `flowing` means spans are queued but export is keeping up, and `STALLED: ...` means the oldest queued span is more than an hour old and no export has succeeded within the last hour. See [Export stalled](#export-stalled). |
| `pending (outbox)` | A growing count means events are queued faster than they are delivered, or export is unavailable. |
| `last_success` | A recent value proves some export succeeded; `never` means this state database has no successful export recorded. |
| `last_export` | Time since an export attempt, including failures. |
| `last_error` | The latest recorded exporter failure. |
| `consecutive_failures` | Repeated failures require checking the error and collector configuration. |
| `quarantined` | Envelopes rejected or malformed during export; they are no longer in the active queue. |
| `raw_bytes`, `raw_budget_bytes` | Encoded ciphertext storage use and `unlimited` total retention (`budget_bytes: null` in JSON); SQLite overhead is additional. Check available disk space if writes fail. |
| `raw_pending`, `raw_pending_bytes` | Ciphertext objects and bytes not yet acknowledged by the collector. |
| `raw_delivered`, `raw_delivered_bytes` | Ciphertext objects and bytes the collector has acknowledged; they stay retained locally. `raw_objects` equals delivered plus pending plus quarantined. |

Counts refer to envelopes, not spans. A zero pending count alone does not prove
capture is working: generate a new tool-using task and confirm that a trace
appears in the collector.

## Common symptoms

| Symptom | Check and action |
| --- | --- |
| `gently` or `--waterfall` is not found | Install or update from the repository with `cargo install --path crates/gently-cli --locked`; check `PATH` and `gently --version`. |
| No new local activity | Run `gently init` for the intended agent, restart it, and make sure it uses the installed hooks. Review/trust Codex hooks inside Codex. |
| `export_state` is `STALLED` | See [Export stalled](#export-stalled). |
| Queue grows, with no export attempts | Tokenless hooks only queue. Start a token-bearing export watcher or use the local collector launcher. |
| `collector_url is not configured` | Set the base URL in the active state directory's config, or supply `GENTLY_COLLECTOR_URL`. |
| `token is not configured` | Export needs a token supplied through your secret manager. Unix CLI/MCP queries can use an unlocked watcher with `--serve-queries`, provided the state directory and collector URL match. |
| Export or query returns `401`/`403` | Confirm the process and collector use the same token without displaying it. Export stops on rejection and retains the queue; correct the token and restart the watcher. |
| A query fails with "No local query watcher answered" | Start the local collector launcher (`./scripts/collector-local`) or `gently service unlock`, then confirm `gently status` shows `export_state` as `flowing` or `idle`. |
| Local connection refused | Start `./scripts/collector-local` and leave its terminal open. Check that the configured URL is `http://127.0.0.1:8787`. |
| Raw retention is missing | Check `recipient_policy` and `last_capture_outcome` in `gently status`. `unavailable` or `policy_unavailable` means verify capture opt-in, signed manifest, owner pin, minimum epoch and exact policy digest; `expired` or `policy_expired` means enroll a refreshed policy. `raw_capacity` is historical from releases with the 64 MiB total limit; upgrade the CLI. `oversized` means the content is over the per-object limit and `raw_store_failed` points at local storage. Metadata continues in each case. |
| Raw resolution fails | Check the enrolled reader identity, tenant read credential and object availability. Software unlocking requires an attached private terminal; reject wrong-key or binding errors. |
| Span ownership conflict (`409`) | A different device or trace owns that span ID. Use fresh capture IDs for a new device/trace; do not spoof its owner. |
| Incompatible development state | Stop Gently and explicitly reset disposable old application state and sidecars; preserve the credential vault. |
| Cloudflare database errors | Replace `REPLACE_AFTER_CREATE` with the created D1 ID, execute `schema.sql` and apply `worker/migrations` against the intended local or remote database. |
| Trace reads return `500` while listing and span search work | The D1 schema predates paged trace reads. Reapply `schema.sql` to that database; see the [rollout order](../reference/worker.md#rollout-order). The local launcher does this on each start. |
| Quarantine count increases | Run `gently quarantine list` for each row's category and collector HTTP status, then check payload/schema compatibility or collector limits. Fixing the cause does not replay envelopes automatically; requeue each with `gently quarantine retry --id ID`. |
| Export works but queries are empty | Check the target URL, query filters and state directory. Queries read the collector, not the local outbox. Generate fresh activity and list unfiltered traces. |
| MCP is absent or fails | Re-run init and restart the client. Check registration and provide a token or start the watcher with `--serve-queries` on Unix. |
| Codex capture is duplicated or labeled `claude-code` | Check both `~/.codex/hooks.json` and inline TOML hooks. Run `gently init --codex` to remove covered legacy Gently handlers, then restart Codex. Custom registrations should invoke `gently hook --harness codex`. |
| The local launcher stops both services | Its exit diagnostic identifies the exporter or collector and exit status or signal. Check that cause before restarting; queued hooks remain available for a later drain. |

For retry and queue behavior, see [Reliability](../concepts/reliability.md).
For settings and file locations, see [Configuration](../getting-started/configuration.md).

## Export stalled

Hooks keep queuing spans locally when nothing exports them: the collector or the
exporter may have stopped, with no error in the agent. `gently status` classifies
the local queue as one of four states, shown first as `export_state` (and as
`export.state` in `--json`):

| State | Meaning |
| --- | --- |
| `idle` | Nothing is queued. |
| `flowing` | Spans are queued, but the oldest is under an hour old or an export succeeded within the last hour. |
| `stalled` | Spans are queued, the oldest has waited more than an hour, and the last successful export (if any) is also more than an hour old. |
| `rejecting` | Export is not stalled, but the collector refused envelopes, which sit in quarantine undelivered. Inspect them with `gently quarantine list`; retry with `gently quarantine retry --id N` once the cause is fixed. |

A stalled queue reports how many spans are waiting, since when, and when export
last succeeded, for example `STALLED: 12345 spans queued since 21d ago; last
successful export 21d ago`. No captured data is lost: the queue is retained until
it is delivered. To recover, start the local collector launcher
(`./scripts/collector-local`) or an unlocked exporter (`gently service unlock`, or
a token-bearing `gently export --watch`), then run `gently status` until
`export_state` reads `flowing` or `idle`.

Check for a stall without reading the table, from a login item, cron entry or
other scheduler you already run (Gently adds no daemon):

```sh
gently status --check
```

It prints nothing and exits 0 when export is idle or flowing. When stalled it
prints the summary to stderr and exits 3; when rejecting, it exits 4. Other
failures, such as invalid configuration, exit 1.

Hooks also warn you directly. When a session starts and the queue has been
stalled for longer than `stale_export_warning_hours` (default 6), the
`SessionStart` hook prints one `systemMessage` line that Claude Code and Codex
show to you, not to the model (Antigravity `SessionStart` stays strictly silent
because Antigravity parses hook stdout as protojson; use `gently status` or
`gently status --check` there). It also warns when the collector rejected an
envelope within that many hours. No other hook event prints anything; headless
`claude -p` text and JSON output and `codex exec --json` do not include it. Set
`stale_export_warning_hours = 0` in `config.toml` (or
`GENTLY_STALE_EXPORT_WARNING_HOURS=0`) to disable the warning; the
`gently status` row and `--check` remain. See
[Configuration](../getting-started/configuration.md#file-settings).

## Desktop capture and MCP

Desktop hooks can record without inheriting a token. A foreground-unlocked
watcher can export those records and, with `--serve-queries` on Unix, serve
read-only queries for tokenless desktop MCP clients. Restart older watchers
and ensure both processes use the same state directory and collector URL.
A stale socket is recovered when the watcher restarts; a non-socket path is
refused. Verify actual queries as well as export health.

For Claude Code, inspect the registration with `claude mcp get gently` after
restarting the client. For Codex, check the installed hook and MCP entries in its
configuration and trust the hooks via `/hooks` inside Codex. For Antigravity,
check the registration with `agy mcp list`. None of these checks should require
pasting a credential into a config or conversation.

## Waterfall reports failed integrity checks

The checks describe the spans returned by the collector. A partial capture,
missing parent or unclosed session can affect the results. They do not prove
that every event was captured, and an unset status (`·`) is not a failure.

Try an unfiltered `gently trace TRACE_ID --json` and inspect the recorded span
IDs, parent IDs and bounds. The renderer prefers effective bounds when present
and allows 2 ms of clock slack for nesting. Duplicate span IDs, parent cycles,
malformed timestamps and empty input return an error rather than a chart.
See [Trace model](../concepts/trace-model.md) and
[Querying and MCP](querying-and-mcp.md).

## Measure capture completeness

To re-measure capture gaps from a collector database, run the read-only audit
script on a copy or a local collector file:

```sh
python3 scripts/capture-completeness.py DB --since 2026-11-01 --exclude-cwd scratch --json
```

The database is opened read-only and never written; if SQLite refuses a
read-only open because of WAL or locking, the script reads it as immutable and
warns on stderr. `--since` and `--until` are inclusive UTC days on span start
time. `--exclude-cwd SUBSTR` (repeatable, case-insensitive) drops spans whose
working directory or transcript path contains the substring before anything is
counted. Without `--json` it prints compact tables per harness:

| Number | Meaning |
| --- | --- |
| Tool executions | Tool spans, excluding `PermissionRequest` and `PermissionDenied` markers. |
| Open | Tool spans still `gently.tool_state = "open"`, or with no state and zero width and unset status. They never got a result hook and were never [settled](../concepts/trace-model.md#settled-tools). |
| Errors, `gently.error_type` | Tool spans with error status, and every tool span counted by `permission_denied`, `not_executed`, `no_result`, other or none. |
| `gently.settled_by` | Tool spans closed without a result hook, by the event that closed them. |
| Agent spans, phantom | `agent:` spans, and those that are a zero-width `SubagentStop` with and without an `agent_type`. |
| Codex gaps | Codex tool spans with an `agent_type` but no `agent_id`, and with no turn ID at all. |
| Per week | Open and error share of tool executions for each Monday-start UTC week, to show regressions over time. |

Spans captured before the settling change keep their open state, so use
`--since` to compare only newer capture. The script exits 2 with a message when
the file is unreadable or has no `spans` table.

## Verify token usage capture

After installing (and, for Claude and Antigravity, turning on `capture_usage`),
check that every API response the harnesses wrote to disk reached the
collector, token for token:

```sh
python3 scripts/usage-completeness.py --query --since 2026-12-01T09:00:00Z --exclude-cwd client-project
# or against a collector database file instead of the query path:
python3 scripts/usage-completeness.py DB --since 2026-12-01T09:00:00Z
```

Use the time you reran `gently init` (and restarted the clients) as `--since`.
The ground truth is each Codex rollout's `token_usage_record` lines (one per
API response, keyed by `response_id`; plain or zstd `.jsonl.zst`), each Claude
Code transcript's assistant lines (deduplicated by `message.id` with the last
line's usage, credited to the `sessionId` on that line), and each Antigravity
transcript's `PLANNER_RESPONSE` and `CHECKPOINT` lines (keyed by
`ag:<conv>:<step_index>`, with parent/subagent lineage and workspace cwd read
from `conversation_summaries.db`). Gently's side is
its `model_request` spans, read with `gently spans` (`--query`, using the same
token or local query watcher as the CLI) or from the collector SQLite file
opened read-only. Everything is opened read-only; only ids and counts are
printed, never prompt, reply or tool content.

The window ends `--settle-minutes` (default 30) before now unless `--until` is
given, because Claude usage is read when a turn ends and arrives at the next
export. Only files modified since `--since` are opened. `--exclude-cwd`
(repeatable, case-insensitive) drops sessions whose working directory or
transcript path contains the substring on both sides, and a matching Claude
project directory is never opened. Nothing is excluded unless you pass a
value. `--codex-home`, `--claude-dir`, and `--gemini-dir` default to
`CODEX_HOME` / `CLAUDE_CONFIG_DIR` or `~/.codex` / `~/.claude` / `~/.gemini`.

Per harness it prints responses matched, missing (on disk, not recorded) and
extra (recorded, never on disk), token totals and deltas by type, responses
whose counts differ, the share of matched responses with a turn ID, and how
many subagent responses carry their agent ID, with the sessions that differ.

| Verdict | Threshold (capture-completeness plan, S6 and S7) |
| --- | --- |
| Missing, extra, differing counts | 0 for all harnesses. Codex compaction requests are listed as extra but do not fail. |
| Turn ID on matched responses | Codex 100%; Claude and Antigravity ≥ 99% (a session resumed across the upgrade has responses older than any turn Gently saw). |
| Subagent attribution | Claude and Antigravity 100%, and no main-thread response with an agent ID; Codex reported only (it sends `agent_id` for thread-spawned subagents only). |

Exit status is 0 for PASS, 1 for FAIL, 2 when an input cannot be read and 3
when there is no usage to compare in the window. A FAIL with no Claude usage
recorded at all usually means `capture_usage` is off or the exporter is not
running.

### Verify a backfill

[`gently usage backfill`](../reference/cli.md#gently-usage-backfill) records
usage already on disk. Run the dry run first, then the real run, wait until
`gently status` shows the backlog drained, then verify with `--backfill`:

```sh
gently usage backfill --dry-run --exclude-cwd client-project
gently usage backfill --exclude-cwd client-project
python3 scripts/usage-completeness.py --query --since 2026-09-01 --backfill --exclude-cwd client-project
```

Pass the same `--exclude-cwd` values to both commands. `--backfill` tells the
check that the window may hold backfilled usage. A Claude response of a session
Gently never traced has no turn id, so the Claude turn-id share is reported but
not required; every other threshold is as above, and each harness also reports
how many matched responses a backfill recorded. Exit 0 is PASS.

Read the dry run per harness. `files` counts those read, not modified since
`--since`, skipped unopened and unreadable. `responses` is
counted once per API response, as the collector counts, beside the span count
(a copied response is two spans and one response). `already recorded` is what
live capture or an earlier run holds, and `would record` is the rest. `left
out` is what `--exclude-cwd` and `--since`/`--until` removed, and `duplicate
copies` the extra copies of one response that were not queued. The token totals
use the same split as `gently usage`.

| Exit | What to do |
| --- | --- |
| 0 | Done. Wait for the export backlog to drain, then verify. |
| 2 | Some files were unreadable (the count is in the summary); the rest are recorded. Fix the permissions or the file and run again. Nothing is recorded twice. |
| 3 | Nothing to do: every response found is already recorded, as after a re-run. |

Against an independent audit of the same files, two differences are expected.
A response still streaming when the snapshot was taken is windowed by its last
line, so it falls outside a window that ends at the snapshot. A resumed or
continued Claude session rewrites `sessionId` on the lines it copies, so the
response is credited to one session of the pair in Gently (the collector counts
the lowest span id) and may be to the other in the audit; the totals are the
same. Codex rows an audit synthesises from `token_count` events are not
responses and are not recorded.

## Diagnose an adapter with raw payloads

Use a synthetic reproduction first. Selected raw fields can contain prompts,
source material and credentials. If real fields are necessary, enroll readers
and explicitly enable encrypted raw capture with valid signed policy. The old
plaintext full-payload debug capture has been removed. Gently does not generate
environment snapshots.

Disable capture after diagnosis and review stored values and files before
sharing them. Turning capture off does not remove existing data. See
[Security and privacy](../concepts/security-and-privacy.md) and
[Harness hooks](../reference/hooks.md).

For a bug report, include versions, the agent, expected behavior, observed
behavior and a minimal invented payload. Do not attach your state database,
real tokens or unreviewed raw output. See
[Contributing](https://github.com/JamieAP/gently/blob/main/CONTRIBUTING.md).
