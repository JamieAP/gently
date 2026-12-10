# Querying and MCP

CLI queries and MCP tools read the same collector API. They require a configured
collector URL plus either an inherited read token (`GENTLY_TOKEN`) or, on Unix,
an unlocked local query watcher (`gently export --watch --serve-queries`,
`./scripts/collector-local`, or `gently service unlock`) serving read-only
queries over its owner-only `query.sock` without exposing the bearer token. See
[configuration](../getting-started/configuration.md) and
[local setup](../getting-started/local-collector.md).

`gently status` is a local health check. `gently waterfall` only reads stdin.
Neither needs a collector token.

## Find a session and inspect its tools

```sh
gently traces --harness codex --limit 5 --order last_activity
gently trace TRACE_ID --waterfall
gently spans --trace-id TRACE_ID --tool-name Bash --order start_asc
gently spans --trace-id TRACE_ID --status 2 --kind 3 --json
```

Replace `TRACE_ID` with an ID from the first command. Use `--harness claude-code`
for Claude Code or `--harness antigravity` for Antigravity captures. The last command selects error-status tool/client
spans. A failed or interrupted turn can also have status `2`, so a status filter
alone does not mean tool failure.

`gently trace TRACE_ID` shows a span tree by default. Add `--turn <ordinal|id>`
to read one turn, `--json` for the span-row array, or `--waterfall` for a chart
(`--json` and `--waterfall` cannot be combined). `gently stats` summarizes
recorded tool spans globally or scoped with `--trace-id` and `--turn-id`.
See the [CLI reference](../reference/cli.md) for every command and flag.

## Filters, limits, and ordering

| Query | Default | Supported ordering |
| --- | --- | --- |
| Trace list (`traces` / `list_traces`) | 50 summaries, newest start first | `start_desc`, `start_asc`, `last_activity`, `last_activity_desc`, `last_activity_asc` |
| Turn list (`turns` / `list_turns`) | 1,000 turns, oldest start first | `start_asc`, `start_desc` |
| Span search (`spans` / `search_spans`) | 50 spans, newest start first | `start_desc`, `start_asc` |
| Trace / turn pages (`get_trace_page` / `get_turn`) | 100 rows per cursor page, trace position order | Fixed order (cursor-paginated) |
| Single trace (`trace` / `get_trace`) | All rows assembled across pages | Fixed order |
| Tool stats (`stats` / `trace_stats`) | All tool groups, largest span count first | Fixed order |
| Token usage (`usage` / `token_usage`) | 20 groups, largest `total_tokens` first | `tokens`, `calls`, `input`, `cache_read`, `cache_write`, `output`, `reasoning`, `prompt_max`, `over_200k`, `key`, `cost` |

CLI trace-list, turn-list, and span-search limits cap at 1,000 (`search_spans(query=...)` and `search_content` cap at 100). Missing or non-positive CLI limits use the default. MCP accepts only schema-valid integer limits from 1 to 1,000 (1 to 100 for paged trace/turn reads and `search_content`); out-of-range values produce `-32602`. Trace and turn reads support cursor pagination (`--cursor` / `--page-limit`, `get_trace_page`, `get_turn`); trace lists, span searches, and metadata searches also accept `offset` (`0..=10,000`).

Exact text filters (`harness`, `session_id`, `trace_id`, `turn_id`) match exact values; `tool_name` and `name` accept exact names, comma-separated lists, or `*` wildcards; and `cwd`/`model` use case-insensitive substring matching. CLI flags and MCP tools accept Unix nanoseconds, relative windows (`--last`/`last`, e.g., `2h`, `7d`), or ISO-8601 dates/timestamps for `since` and `until` (direct Worker queries expect decimal Unix nanosecond strings). For trace summaries, these filters select span rows **before** grouping by trace: counts and bounds then describe only matching rows, not necessarily the entire session. `last_activity` is the greatest raw end, or start for a row without an end, among those rows; it is not ingestion time.

Start filtering and ordering use the stored timestamp text. Use the canonical,
equal-length decimal timestamps produced by the hooks; values with different
digit lengths or leading zeros do not have reliable numeric ordering here.

CLI flags and MCP tools normalize `status` (`0`/`unset`, `1`/`ok`, `2`/`error`), and `kind` accepts OTLP codes (`1` internal, `3` tool/client). Direct Worker `op=spans` and `op=search_metadata` normalize `status` (`0`/`unset`, `1`/`ok`, `2`/`error`) and reject invalid status values with HTTP 400. Unknown CLI/direct-Worker ordering values fall back to descending start order; MCP rejects ordering values outside its advertised enum with `-32602`.

## Read attributes from JSON

CLI and MCP span rows include names, IDs, status, times, tool metadata, and two
JSON-encoded strings: `attrs_json` and `resource_json`. Decode these strings as
JSON arrays to inspect OTLP key/value attributes. A null field means no array was
provided. For example, a decoded attribute can look like:

```json
{"key":"gently.event","value":{"stringValue":"PreToolUse"}}
```

`gently trace --json` includes effective bounds derived by the collector. Span
searches do not derive them, so the CLI/MCP fields are null on those rows. The
[Worker reference](../reference/worker.md#query-response-fields) describes the
wire rows and how they differ from the typed CLI/MCP results.

## Waterfall

```sh
gently trace TRACE_ID --waterfall
gently trace TRACE_ID --json > trace.json
gently waterfall < trace.json
```

The saved-file renderer is native to the Rust binary and does not load local
configuration. The chart uses effective bounds when present, raw bounds as a
fallback, and raw start times to order roots and siblings. Unicode labels stay
aligned; clipped labels end in an ellipsis. The legend identifies `✓` OK, `·`
unset, `✗` error, and `?` unknown.

The report checks roots, parent links, negative raw durations, and nesting with
2 ms of slack. A provisional or unclosed parent has no enforced upper bound.
These checks are diagnostics, not a completeness test for capture. Failed
checks do not make the command fail; invalid JSON or timestamps, an empty array,
duplicate span IDs, and parent cycles do.

## Register MCP with an agent

```sh
gently init --claude
# Or:
gently init --codex
# Or:
gently init --antigravity
```

Restart the agent to load its registration. Claude Code registration can be
checked with `claude mcp get gently`, and Antigravity registration with
`agy mcp list`. Codex hooks also need to be trusted through
`/hooks` inside Codex.

The MCP server uses stdio and read-only tools. It needs either collector
credentials or, on Unix, an unlocked `gently export --watch --serve-queries`
using the same state directory, tenant, device and collector URL. Tokenless desktop clients
automatically delegate queries through the private socket. Restart older
watchers to enable this; the bundled local launchers pass the flag.

| Tool | Arguments | Result |
| --- | --- | --- |
| `list_traces` | `limit?`, `offset?`, `harness?`, `session_id?`, `device_id?`, `cwd?`, `model?`, `has_errors?`, `min_turns?`, `last?`, `since?`, `until?`, `order?`, `jq?` | Trace summaries with `cwd`, `models`, `duration_ms`, counts, and usage |
| `sessions` | Same as `list_traces` | Alias for `list_traces` |
| `session_overview` | `trace_id?` / `session_id?`, `raw?`, `jq?` | Single-call digest: metadata, usage, top tools, subagents, errors, and per-turn summaries |
| `get_waterfall` | `trace_id?` / `session_id?`, `turn_id?`, `ordinal?` | Plain ASCII execution waterfall with latencies and integrity summary |
| `get_trace` | `trace_id?` / `session_id?`, `view?` (`otlp` \| `compact`), `raw?`, `jq?` | All rows for one trace, read in bounded pages; large sessions: use `session_overview`, `list_turns`, and `get_turn` |
| `get_trace_page` | `trace_id?` / `session_id?`, `cursor?`, `limit?` (1-100), `view?`, `raw?`, `jq?` | One page `{rows, next_cursor, complete}` |
| `list_turns` | `trace_id?` / `session_id?`, `last?`, `since?`, `until?`, `limit?` (1-1000), `order?`, `jq?` | Turns with span, tool and error counts |
| `get_turn` | `trace_id?` / `session_id?`, `turn_id?` / `ordinal?`, `cursor?`, `limit?` (1-100), `view?`, `raw?`, `jq?` | One turn as a page `{rows, next_cursor, complete}` (`ordinal` accepts `1..N` or negative like `-1` for latest) |
| `search_spans` | `query?`, `trace_id?`, `turn_id?`, `session_id?`, `harness?`, `cwd?`, `tool_name?` (exact, comma list, or `*` wildcard), `tool_category?`, `name?`, `status?`, `kind?`, `include_hooks?`, `last?`, `since?`, `until?`, `limit?`, `offset?`, `order?`, `view?`, `raw?`, `jq?` | Matching span rows (or direct collector/D1 public span-metadata matches when `query` is set, excluding `hook:*` plumbing by default; cannot combine `query` with `raw=1`) |
| `list_errors` | `trace_id?`, `turn_id?`, `session_id?`, `harness?`, `tool_name?`, `tool_category?`, `last?`, `since?`, `until?`, `limit?` (1-200), `raw?`, `jq?` | Failure-first `status=2` spans with decoded fields and truncated previews when `raw=1` |
| `get_span_context` | `trace_id?` / `session_id?`, `span_id`, `window?` (0-20, default 3), `raw?`, `jq?` | Target span with ancestor chain and neighboring spans in compact decoded form |
| `list_subagents` | `trace_id?` / `session_id?`, `jq?` | Subagents in a trace with type, status, duration, and span/tool/error counts |
| `files_touched` | `trace_id?` / `session_id?`, `turn_id?`, `ordinal?`, `jq?` | File paths read, written, or searched (extracted locally from decrypted tool inputs) |
| `search_content` | `query?`, `queries?` (`1–20`), `mode?`, `regex?`, `case_sensitive?`, `rerank?`, `shards_only?`, `index_new?`, `trace_id?`, `session_id?`, `harness?`, `cwd?`, `tool_name?`, `tool_category?`, `status?`, `last?`, `since?`, `until?`, `limit?`, `max_spans?`, `jq?` | Bounded live local decryption (`literal`/`regex`) or MTPLX `0.6B` semantic search (`mode="semantic"`) + `GSV2` age-sealed shards (`shards_only=true`) in RAM (single Touch ID batch for `query` or `queries=[...]`) |
| `compare_turns` | `trace_id?` / `session_id?`, `turn_a`, `turn_b`, `jq?` | Side-by-side duration, tool, error, and token diff between two turns (by `turn_id` or ordinal) |
| `trace_stats` | `trace_id?` / `session_id?`, `turn_id?`, `jq?` | Per-tool counts, errors, and mean duration |
| `token_usage` | `group_by?`, `last_days?`, `last?`, `since?`, `until?`, `harness?`, `session_id?`, `trace_id?`, `turn_id?`, `model?`, `agent?`, `cwd?`, `order?`, `limit?` (1-1000, default 20), `jq?` | Token usage rollup `{group_by, groups, totals, truncated, recorded, pricing?, note?}` |
| `response_fields` | `tool?`, `jq?` | Common response fields and filter examples |
| `span_attr_keys` | Same filters as `search_spans` (except `query`, `cwd`, `include_hooks`, `view`, `raw`), plus `jq?` | `span_attrs`, `resource_attrs`, and `spans_scanned` |

### Local content search and direct collector metadata search

`gently search` and MCP `search_content` search decrypted prompts, replies, tool inputs/outputs, errors, and touched file paths **strictly in local RAM** via bounded live decryption (requiring `resolve_raw_values` permission and an enabled reader identity; one batch unwrap prompt per call — including `queries=[...]` batches; zero plaintext is cached in any index or written to disk, and the cloud collector never sees search terms or plaintext).

- **Raw content search (`gently search` / MCP `search_content`):** narrows candidate non-hook spans by metadata filters and decrypts up to `max_spans` spans in memory as one batch (or runs `1–20` `queries=[...]` against one decrypt pass), returning bounded snippets.
- **Local semantic search + age-sealed vector shards (`gently search --semantic` / MCP `search_content(mode="semantic")` / `gently semantic eval`):** embeds queries and full cleaned documents (`clean_semantic_text` strips ANSI and harness wrapper XML tags without truncating prompts or assistant replies on disk, applying only a 60k-char safety ceiling in sealed `GSV2` shards; note `mtplx.retrieval`'s 0.6B checkpoints embed/rerank within their 8,192-token window) via a standalone local MTPLX `0.6B` worker (`./scripts/semantic-local` over an owner-only `0600` Unix socket `~/.gently/semantic.sock`, or loopback `GENTLY_SEMANTIC_URL`). `Qwen3-Embedding-0.6B-4bit-DWQ` scores dense cosine similarity and `Qwen3-Reranker-0.6B-4bit` (`top-20` full-doc rerank with `QUERY_INSTRUCTION` and soft per-trace diversity `<=3` across unfiltered sessions) sets `low_confidence: true` when `max_rerank_prob < 0.5`. Telemetry plumbing (`hook:*`, `PreInvocation`, `PostInvocation`, `PostToolBatch`, `model_request`, `MessageDisplay`, `CwdChanged`, `Notification`, `session`) and trivial `<16`-char fragments are excluded before indexing. `gently semantic index` defaults to `--scope canonical` (`turn:*` + `status=2`, alongside `turns` and non-plumbing `all`), omits `--max-spans` by default for incremental full-history backfill tracked with a 24h closed-turn lookback via `semantic_watermarks` (`gently-store` v4), and seals `<=512`-doc (and `<4 MiB`) `GSV2` `fp16` shards into `state.db` (`gently semantic status|compact|clear|eval`). `gently semantic eval <SUITE_JSON>` evaluates a benchmark suite in one Touch ID prompt and omits plaintext snippets by default (`--include-snippets` to inspect). Initial `gently semantic index` runs with a local reader unwrap up to `25,000` `age` header stanzas in one hardware-reader session while streaming payloads (and assembling >256 KiB chunked raw objects cleanly) and zeroizing keys in `512`-doc chunks (keeping `MAX_BATCH_OBJECTS = 1024` on query paths and zero cross-call key caching). Hybrid queries combine all time-overlapping sealed shards with unindexed canonical turns/errors at or above the watermark in a single Touch ID prompt (`index_new` defaults to `false` in MCP so calls stay read-only unless `index_new=true` is opted in; if an optional unindexed live delta exceeds the query `RawBudget`, a single fallback prompt decrypts sealed shards only). Zero plaintext or unencrypted embeddings ever touch disk or sit in broker RAM.
- **Direct public span-metadata search (`gently search --metadata` / MCP `search_spans(query=...)`):** queries the collector/D1 `op=search_metadata` endpoint directly across 100% of stored traces without raw decryption or any persistent broker index (default-excluding `hook:*` and lifecycle plumbing). Searchable attributes are restricted to allowlisted public metadata (`name`, `tool_name`, `tool_category`, `cwd`, `harness`, `session_id`, `turn_id`, `status`, `model`, `error_type`, `mcp_server`, `agent_type`, `event`, plus safe close reason enums). When talking to an un-upgraded collector (`QueryNotFound`) or older query watcher (`UnsupportedQueryOperation`), the client automatically falls back to bounded local metadata matching.
- **Unified harness projection:** Claude Code, Codex, and Antigravity normalize prompts, replies, subagent turns (`gently.agent_id` on inferred subagent turns), and receipt refs consistently — when `capture_raw_values = true`, Antigravity extracts `gently.assistant` from bounded tail reads of its transcript JSONL (`transcriptPath`) and suppresses stale `lastUserInput` on reactive `SYSTEM_MESSAGE` wakeups; all harnesses omit duplicate semantic `.raw_ref` fields already carried on canonical turns or open tool spans.

### Self-documented workflows

`gently mcp` documents its own recommended usage in the MCP `initialize` result's `instructions` field, so no standalone skill file is needed. Antigravity materializes it as `instructions.md` next to the tool schemas; Claude Code and Codex inject it into the session's MCP context. It covers context-hygiene rules (metadata first, `view="compact"`, `jq` projections, session-id and ordinal selectors), when to delegate broad multi-session exploration to a lightweight subagent (Gently does no server-side model sampling), and five workflow patterns: understand a session, debug failures, fuzzy cross-session lookup, change archaeology, and latency/token profiling. The same hints appear in the descriptions of `list_traces`, `session_overview`, `get_trace`, and `search_content`.

`response_fields` does not fetch collector data, although server startup still
requires credentials or a local query socket. `span_attr_keys` inspects only the returned search window;
it is not an inventory of every attribute ever captured. When the harness emits
tool hooks for MCP calls, a Gently query can itself appear as a tool span.

### Read a long session turn by turn

One trace is one harness session and can hold over a hundred thousand spans, far
beyond what `get_trace` can return. Read it turn by turn instead:

1. `list_traces` and pick a `trace_id` (`turn_count` shows how many turns it has).
2. `list_turns` with that `trace_id` for `turn_id`, ordinal, counts and bounds.
3. `get_turn` with `trace_id` and `turn_id`. Most turns fit in one page; while
   `complete` is false, pass `next_cursor` back as `cursor`. A "trace changed"
   error means restart without a cursor.

`get_trace_page` pages the whole trace the same way. `search_spans` and
`trace_stats` also accept `turn_id`.

### Example tool calls

These JSON objects are the `params` of MCP `tools/call` requests. First select
recent sessions and keep only the fields needed to choose a trace:

```json
{
  "name": "list_traces",
  "arguments": {
    "harness": "codex",
    "limit": 5,
    "order": "last_activity",
    "jq": "map({trace_id, session_id, last_activity})"
  }
}
```

Then inspect failed tool spans in the selected trace:

```json
{
  "name": "search_spans",
  "arguments": {
    "trace_id": "TRACE_ID",
    "status": "2",
    "kind": "3",
    "limit": 100,
    "order": "start_asc",
    "jq": "map({name, tool_name, start_unix_nano})"
  }
}
```

Ask where the tokens went this week, by session, keeping only what matters:

```json
{
  "name": "token_usage",
  "arguments": {
    "group_by": "session",
    "last_days": 7,
    "order": "cache_read",
    "limit": 5,
    "jq": "{totals: .totals | {calls, input_tokens, cache_read_tokens, cache_write_tokens, output_tokens, calls_over_200k}, top: .groups | map({session_id, calls, cache_read_tokens, prompt_tokens_max})}"
  }
}
```

`token_usage` takes the same dimensions, filters and orders as
[`gently usage`](../reference/cli.md#gently-usage) and uses the owner's
`usage-prices.json`, if present, for `estimated_usd`; agents cannot pass prices.
A group or total that includes a model the price table does not cover has
`estimated_usd: null`, never a partial figure; `unpriced_calls` and
`unpriced_tokens` say how much it left out, and `order: "cost"` sorts those
groups last.
A `note` explains a report whose zeros are not data. `list_traces`, `sessions`
and `list_turns` rows carry a small `usage` summary, `null` when none was
recorded.

A tool result is at most 8 MiB of text, after `jq`. A larger result returns an
error; select fields with `jq`, or use `search_spans` with `trace_id` and `limit`.

Use `response_fields` with `{"tool":"get_trace"}` to discover common row fields,
or `span_attr_keys` with `{"trace_id":"TRACE_ID","limit":1000}` to inspect
available attribute names.

### Local `jq` filters

The `jq` argument is evaluated by the embedded Rust `jaq` implementation after
the response is fetched and after optional reader-side raw-value resolution. It is
never sent to the Worker and does not reduce the collector query's row limit.
It needs no installed `jq` executable and is not a shell command. Environment
access through `env` is unavailable; full compatibility with every standalone
`jq` feature is not promised.

No filter or a blank filter returns the payload unchanged. Zero emitted values
become `[]`; one becomes that JSON value; multiple become a JSON array. MCP wraps
the resulting compact JSON text in a `content` block. Filter parse,
compile, or execution errors return a tool-call error.

## Raw values

Normal exports contain metadata and byte lengths, with optional random
`.raw_ref` pointers. Capture, ciphertext cloud sync and reader resolution are
separate opt-ins, disabled by default. No public raw-content hashes are emitted.

Permission and request are separate. The configuration setting
(`resolve_raw_values`/`GENTLY_RESOLVE_RAW_VALUES`, or the MCP registration's
`--resolve-raw-values`) is the permission. Every call must also request raw
values: `raw: 1` on `session_overview`, `get_trace`, `get_trace_page`, `get_turn`,
`list_errors`, `get_span_context`, and `search_spans`, or `--raw` on `gently trace`
and `gently spans`. Without it nothing is decrypted,
including on an enabled reader; `span_attr_keys` and `whoami` never decrypt.
Requesting raw values without permission fails with "not enabled for raw
resolution" before any query. A whole-trace raw read stops at 8 MiB of assembled
text; read one turn instead.

Follow [encrypted raw enrollment](encrypted-raw-values.md) before enabling
`capture_raw_values` on hooks. Capture uses only signed, locally pinned public
recipient policy. Exporters can sync ciphertext without a reader identity.

An enrolled reader sets `resolve_raw_values = true` or
`GENTLY_RESOLVE_RAW_VALUES=1` and `raw_identity`/`GENTLY_RAW_IDENTITY`. It uses
local ciphertext first, fetching absent objects through the tenant-authorized
collector when necessary. Resolution explicitly unlocks the identity, verifies
encrypted context and field-to-span bindings, and adds raw attributes only to
the in-memory result. It does not enable capture or cloud sync.

Software identities unlocked directly by a CLI/MCP process need an attached
private terminal for passphrase entry; no passphrase environment variable is
provided. For a GUI MCP process without a terminal, either use an enrolled Mac
hardware reader or delegate raw resolution to the serving exporter by handing it
an identity via `GENTLY_BROKER_IDENTITY` or `GENTLY_READER_IDENTITY` (see
[encrypted raw values](encrypted-raw-values.md#vault-held-software-reader-for-the-serving-exporter)).

Install MCP with `--resolve-raw-values` to set its registration opt-in.
Reinstalling without that flag removes the registration setting; independent
configuration/environment settings can still enable it. Decrypted output can
enter the calling agent's model-provider context. Retained ciphertext remains
after capture is disabled, and new readers cannot automatically decrypt older
objects. See [security and privacy](../concepts/security-and-privacy.md).

### Compatibility with older collectors

See the [compatibility matrix](../reference/compatibility.md#turn-queries).
Release note: MCP registrations with `GENTLY_RESOLVE_RAW_VALUES=1` now return
metadata only unless the call passes `raw: 1`.

## MCP protocol contract

The stdio server implements MCP `2025-06-18`. It returns that supported version
when a client proposes another version; clients must accept it or disconnect.
After `initialize`, send `notifications/initialized` before tool requests. `ping`
works during initialization. Tool argument errors use JSON-RPC `-32602`; collector
or tool execution failures return content with `isError: true`. Fixed messages
distinguish invalid jq filters, raw-resolution budget limits, unavailable
readers, readers that cannot decrypt (a prompt not approved within 60 seconds,
or a reader not enrolled for older objects), watcher failures and collector
errors relayed by a healthy watcher, without exposing the underlying error
chain.
Messages are newline-delimited and limited to 1 MiB per input frame. Malformed or
oversized frames receive a parse error (`-32700`) and are drained before reading
the next frame. Well-formed JSON with an invalid RPC envelope receives
`-32600`. Notifications and client responses (the server sends no requests)
receive no reply. Error messages omit private payloads, URLs and filter source.

See the [MCP lifecycle](https://modelcontextprotocol.io/specification/2025-06-18/basic/lifecycle)
and [tool error contract](https://modelcontextprotocol.io/specification/2025-06-18/server/tools).
