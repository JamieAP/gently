# Collector and Worker

The included collector is a TypeScript Cloudflare Worker backed by D1. It can run
locally through Wrangler or be deployed to Cloudflare. CLI and MCP queries read
this collector, rather than the local outbox.

## Authentication

Every route requires `Authorization: Bearer <token>` and exactly one
`tenant_id` query parameter. The Worker's `GENTLY_HOSTS` secret is a JSON array
of `{token, tenant_id, device_id, capabilities, expires_unix_secs?}` records; no shared
`GENTLY_TOKEN` server fallback is supported. A missing, invalid or ambiguous
credential/configuration returns `401`; a missing/invalid tenant returns `400`;
a different tenant or missing capability returns `403`.

`ingest` permits metadata/ciphertext writes; `read` permits metadata/ciphertext
queries. Tenant ownership comes from the authenticated principal, and every
D1 operation is tenant scoped. Capture device claims are authenticated as
well: missing resource namespace/device attributes are injected from the
principal; conflicting or duplicate resource/span claims are rejected.

Responses use `Cache-Control: no-store`, `X-Content-Type-Options: nosniff` and
`Strict-Transport-Security`. Non-loopback HTTP is rejected before authentication,
without redirecting credentials. Clients must still use HTTPS: rejecting a request
cannot undo a credential already sent over plaintext HTTP.

Cloud host records should include `expires_unix_secs` (Unix seconds); expired
credentials are rejected. Set `REQUIRE_CREDENTIAL_EXPIRY=true` to require expiry
on every matched credential. Legacy records without expiry remain available for
local development when that flag is absent. Provision separate `ingest` and `read`
credentials and rotate before expiry. Expiry does not erase queued captures.

Configure `AUTH_RATE_LIMITER`, `INGEST_RATE_LIMITER` and `READ_RATE_LIMITER` bindings,
then set `REQUIRE_RATE_LIMITS=true` for fail-closed cloud admission. The deployment
examples use 30 invalid-auth requests, 600 ingest requests and 120 reads per minute.
Invalid authentication is bucketed by Cloudflare's connecting IP; authenticated
traffic is bucketed by tenant/device and is independent of the invalid-auth bucket.
Keys never contain credentials. Throttled requests return 429 with Retry-After;
the exporter retains their queued data and retries. Limiter errors return 503.
These are approximate per-location application limits, not a pre-Worker quota
shield or a replacement for a separately configured Access/WAF perimeter.
There is no automatic account provisioning or retention.
See [security and privacy](../concepts/security-and-privacy.md).

## Endpoints

Every path below also requires `tenant_id=TENANT` in its query string.

| Method and path | Capability | Purpose |
| --- | --- | --- |
| `POST /v1/traces` | ingest | Flatten metadata OTLP/JSON and merge spans |
| `GET /v1/query?op=traces` | read | Trace/session summaries |
| `GET /v1/query?op=trace&trace_id=TRACE_ID` | read | One trace, with effective bounds; add `page=1` (and `cursor`, `limit`) for [bounded pages](#bounded-full-trace-queries) |
| `GET /v1/query?op=turns&trace_id=TRACE_ID` | read | Turn summaries for one trace |
| `GET /v1/query?op=spans` | read | Limited, filtered span search |
| `GET /v1/query?op=search_metadata` | read | Full-history public span-metadata keyword search (excluding plumbing by default) |
| `GET /v1/query?op=stats` | read | Tenant-wide tool rollups |
| `GET /v1/query?op=usage` | read | [Token usage rollups](#token-usage-rollups) per API response |
| `POST /v1/raw-values` | ingest | Store an immutable encrypted raw object |
| `GET /v1/raw-values/RAW_REF` | read | Fetch that tenant's opaque ciphertext object |
| `GET /v1/whoami` | authenticated | Protocol probe for the request |

Successful ingest returns:

```json
{"partialSuccess":{},"httpProtocol":"HTTP/3"}
```

`httpProtocol` comes from request metadata and can be `"unknown"` in environments
without it. `/v1/whoami` returns only that field. It does not identify a user or
session and is unrelated to `gently whoami --pane`.

Unsupported methods, paths and query operations return `404` after auth and
tenant checks. Invalid JSON or guarded payloads return a safe `400`; actual
request bytes over 1 MiB or metadata requests over 32 span reports return
`413`. The span limit bounds upserts and ownership checks within D1's Free-plan
[per-invocation query budget](https://developers.cloudflare.com/d1/platform/limits/).
Other unhandled shape/database errors
return a generic `500`. Empty span envelopes can succeed; the handler does not
validate every OTLP feature or return detailed rejected-span counts.

### Example query

With the collector URL configured and a token supplied to the process:

```sh
gently traces --harness codex --limit 5 --order last_activity --json
```

The CLI reads `GENTLY_TOKEN` from its environment and adds the bearer header.
For a custom client, the corresponding request is:

```http
GET /v1/query?tenant_id=personal&op=traces&harness=codex&limit=5&order=last_activity HTTP/1.1
Authorization: Bearer <token supplied by the client>
```

Read credentials inside the client rather than expanding them into command
arguments. Use the [CLI](cli.md) for tables and waterfalls, or
[MCP](../guides/querying-and-mcp.md) for agent queries.

## Query parameters

| Operation | Parameters |
| --- | --- |
| `traces` | `session_id`, `harness`, `device_id`, `cwd`, `model`, `has_errors`, `min_turns`, `since`, `until`, `limit`, `offset`, `order` |
| `trace` | `trace_id`; with `page=1`, also `cursor`, `limit` (1–100) and `turn_id` (paged only) |
| `turns` | `trace_id` (required), `since`, `until`, `limit`, `order` |
| `spans` | `trace_id`, `session_id`, `harness`, `tool_name`, `tool_category`, `turn_id`, `name`, `status`, `kind`, `since`, `until`, `limit`, `offset`, `order` |
| `search_metadata` | `query` (required), `trace_id`, `turn_id`, `session_id`, `harness`, `cwd`, `tool_name`, `tool_category`, `name`, `status`, `kind`, `since`, `until`, `include_hooks`, `limit` (1–100, default 20), `offset`, `order` |
| `stats` | `trace_id`, `turn_id` |
| `usage` | `group_by`, `since`, `until`, `harness`, `session_id`, `trace_id`, `turn_id`, `model`, `agent`, `cwd`, `order`, `limit` |

`session_id`, `harness`, `trace_id`, `turn_id`, and `device_id` match exact values; `tool_name` and `name` accept exact names, comma-separated lists, or `*` wildcards; and `cwd` and `model` on `traces`, and `cwd` on `search_metadata`, match case-insensitive substrings. `since` and `until` are inclusive bounds on raw span start, supplied as decimal Unix nanosecond strings. In `traces`, filtering happens before grouping: summaries then count and bound only matching spans. Start filters and sorting compare stored text, so differing digit lengths or leading zeros can produce ordering that differs from numeric time. Use the canonical decimal timestamps emitted by Gently's hooks.

`traces` and `spans` default to 50 rows and cap a requested limit at 1,000; `search_metadata` defaults to 20 and caps at 100. `traces`, `spans`, and `search_metadata` accept `offset` (`0` to `10,000`). Missing, non-numeric, or non-positive limits use the default. For `trace`, `limit` is strict and applies only to paged reads (`page=1`); an unpaged `trace` query ignores it. `turns` defaults to and caps at 1,000 rows, enough for any session seen so far; its `since` and `until` bound the turn's aggregated start (the earliest member, which can precede the turn span).

Trace ordering accepts `start_desc` (default), `start_asc`, `last_activity`,
`last_activity_desc`, and `last_activity_asc`. `last_activity` is an alias for
descending activity. `spans` and `search_metadata` accept `start_desc` (default) and `start_asc`; `turns` accepts the same two with `start_asc` as the default. Unknown order values fall back to the default; ties have no explicit secondary sort key. `status` accepts `0`/`unset`, `1`/`ok`, or `2`/`error` (invalid non-empty `status` values return `400`). `kind` uses decimal codes and ignores unparseable values.

A turn is read as bounded pages only: `op=trace&page=1&turn_id=` returns rows
whose `turn_id` equals the request, in trace position order, and its cursor
carries the turn. A cursor used with a different `turn_id`, or without one, is
`400 Invalid trace cursor`, as is an unscoped cursor used with a `turn_id`.
An unpaged `trace` query with `turn_id` is `400 turn_id requires page=1`, and
an empty or over-long (more than 256 characters) `turn_id` is `400`. Trace
generations are trace-wide, so a scoped page sequence gets `409` on an
out-of-position insert anywhere in its trace, not only within its turn; repeat
the read without a cursor. On a collector that predates turn columns, a
`turn_id` filter on `spans` or `stats` is silently ignored; check for
`turn_count` on a trace summary first.

## Query response fields

Queries return JSON arrays. Nanosecond timestamps are decimal strings and IDs
are hex strings in normal Gently-generated rows. Keep timestamps as strings
through JavaScript clients.

| Result | Fields |
| --- | --- |
| Trace summary | `trace_id`, `session_id`, `harness`, `device_id`, `cwd`, `models`, `start`, `last_activity`, `duration_ms`, `span_count`, `tool_count`, `error_count`, `turn_count`, `subagent_count`, `usage` |
| Span row | `span_id`, `trace_id`, `parent_span_id`, `name`, `kind`, `start_unix_nano`, `end_unix_nano`, `status`, `session_id`, `harness`, `tool_name`, `tool_use_id`, `turn_id`, `attrs_json`, `resource_json`, `ingested_unix_nano` |
| Metadata search (an object) | `indexed`, `scope`, `source`, `query`, `match_count`, `matches[]` |
| Single-trace additions | `effective_start_unix_nano`, `effective_end_unix_nano` |
| Turn summary | `turn_id`, `turn_span_id`, `name`, `parent_span_id`, `ordinal`, `start`, `end`, `span_count`, `tool_count`, `error_count`, `prompt_bytes`, `usage` |
| Tool stats | `tool_name`, `span_count`, `error_count`, `avg_duration_ms` |
| Usage rollup (an object) | `group_by`, `groups`, `totals`, `truncated`, `recorded`; see [token usage rollups](#token-usage-rollups) |

A trace's or turn's `usage` is `null` when no API usage was recorded for it,
else `{calls, input_tokens, cache_read_tokens, cache_write_tokens,
output_tokens, reasoning_tokens, prompt_tokens_max}` with the meanings below.
An older Worker omits the field.

Optional context and end fields can be null. `attrs_json` and `resource_json`
are strings encoding OTLP key/value arrays, not embedded JSON arrays. The Worker
lifts session and harness fields from resource attributes, with span overrides
when supplied. It lifts tool name and tool-use ID from span attributes. Lifted
span keys are removed from `attrs_json`; resource attributes remain intact.

A span's `turn_id` is the id of the turn (one user prompt and everything it
caused) the span belongs to. Ingest takes the first non-empty of
`gently.turn_id`, `gently.prompt_id`, `gently.hook.prompt_id` and
`gently.hook.turn_id`, in that order (Claude Code's turn is its prompt id, and
some receipts also carry the message turn id); an empty string is no id. Only
`gently.turn_id` is removed from `attrs_json`; the fallbacks are documented
receipt and tool attributes and stay. `turn_count` on a trace summary is the
number of distinct turn ids among the matching spans.

`op=turns` returns one row per distinct `turn_id` in a trace, ascending by
`start` unless `order=start_desc`. `start` and `end` are the earliest start and
latest end-or-start over every span of the turn; `span_count` counts them all,
`tool_count` and `error_count` count tool executions and failed tool executions
by the same rule as the trace summary. `turn_span_id`, `name` and
`parent_span_id` describe the turn's `turn:N` span, chosen as the earliest in
position order when a turn has more than one; `ordinal` is its
`gently.turn_ordinal` attribute, or the number parsed from `turn:N` when the
attribute is absent. Ordinals repeat across agent scopes: a subagent's `turn:2`
and the root's `turn:2` are different turns with different ids, told apart by
`parent_span_id`. `prompt_bytes` is `gently.prompt.bytes` from the turn's
`hook:UserPromptSubmit` receipt or turn span. All four of `turn_span_id`,
`name`, `parent_span_id` and `ordinal` are null for a turn known only from hook
receipts, which is how historical Codex turns appear (see the migration note
under [D1 schema](#d1-schema-workerschemasql)). `trace_id` is required.

Trace `error_count` counts status-2 spans with a non-null `tool_name`, excluding
failed turns, roots and historical permission markers. Tool statistics also
exclude `PermissionRequest` and `PermissionDenied` observations. Their average
uses raw start/end values for rows with an end, excluding tools marked
`gently.tool_state = "open"`, not effective bounds; it is a
floating-point mean, not a percentile or exact nanosecond calculation. A missing
mean is null. `last_activity` is maximum raw end, falling back to start for a row
without an end, rather than last ingestion time.

The typed CLI/MCP rows omit `ingested_unix_nano`. Their span type includes
optional effective fields, serialized as null when absent from a span search.

### Effective bounds

`op=trace` calculates display bounds without changing stored raw timestamps:

- A row with no parent uses the minimum start and maximum end-or-start across
  the entire trace.
- Another row's effective start is the minimum of its own start and its direct
  children's starts.
- If that row has a stored end different from its start, it keeps that end.
  Otherwise, its effective end is the maximum direct-child end-or-start, or its
  own start when it has no children.

This calculation is one level deep, not a recursive envelope of arbitrary
nested descendants. `op=spans` does not calculate effective bounds. See the
[trace model](../concepts/trace-model.md#effective-bounds) for rendering context.

## Ingest and repeated span updates

Gently can report the same span on open, close, and session resume. The Worker
uses `(tenant_id, span_id)` as the primary key and preserves the earliest reported start and
latest reported end-or-start. Status, name, parent, and attribute fields come
from the report whose end-or-start is latest. Equal ending timestamps favor
the incoming report, so conflicting metadata at a tie depends on delivery order.
Four rules stop a later report degrading what is stored: a report never
clears a stored `turn_id`; a `model_request` report without `gently.agent_id`
or `gently.agent_type` keeps the stored ones, and usage counts retain whichever
report has the larger `output_tokens` across both live and backfill reports; a
`turn:*` merge keeps open-side prompt and trigger attributes
(`gently.prompt*`, `gently.turn_trigger`, `gently.prompt_id`,
`gently.initial_num_steps`, `gently.turn_id`) across open/close updates; and a
`model_request` marked `gently.usage.copied = "true"` (a response read from
another session's transcript, such as a fork) is stored only when nothing is
stored for that span, never replacing a row.
Changing a span's trace ID returns `409`, including conflicts within a single
request; repeated reports for the same logical span remain valid. Each row has an authoritative immutable
`source_device_id` from authentication. A different device cannot update that
span, even within the same tenant (`409`); moving capture to another device
requires a fresh span ID. Cross-device parent links within a tenant are allowed.
Guarded upserts prevent an ownership race from overwriting another host's row.

Known raw-content aliases and all `.sha256` attributes are rejected rather than
persisted in metadata. Byte lengths and random `.raw_ref` pointers are allowed.
This prevents accidental uploads from old Gently producers; arbitrary external
metadata strings cannot be proven free of private content.

Timestamp strings preserve the received representation, but merge comparisons
and effective bounds cast them to SQLite signed integers. The implementation
assumes values within that range; it does not validate every incoming OTLP
field or support arbitrary unsigned-64 timestamp comparisons correctly.

The ingest log records the request protocol and span count, not payload content.
The response's empty `partialSuccess` object does not report rejected-span counts.

## D1 schema (`worker/schema.sql`)

The `spans` table keys rows by `(tenant_id, span_id)` and stores immutable
capture-device ownership. Indexes start with tenant and cover trace, session,
start, tool and common filters. Queries use explicit metadata projections;
internal storage columns and raw ciphertext are not automatically included.
Expression indexes on trace position, trace end and parent serve paged trace
reads. `trace_generations` holds a per-trace counter that triggers on `spans`
advance (see [bounded full-trace queries](#bounded-full-trace-queries)). These
statements are idempotent, so reapplying `schema.sql` to an existing database
adds them without touching stored rows.

Each distinct resource is stored once in `span_resources`, keyed by tenant and
capture device, and spans reference it through `resource_id`. Query responses
still return the full `resource_json`. A span resolves its reference only
within its own tenant and device, so a reference can never return another
tenant's or device's resource, and no device's writes depend on what another
has stored. Rows written by an earlier Worker keep an inline copy and read the
same. SQLite cannot add a column idempotently, so `resource_id` comes from
`worker/migrations/0001_span_resources.sql`, which Wrangler applies once and
records in `d1_migrations`. Apply migrations after `schema.sql`:

```sh
npx wrangler d1 execute gently --remote --file schema.sql
npx wrangler d1 migrations apply gently --remote
```

The migration moves existing inline resources to references. Run it and deploy
the Worker back to back: this release's Worker cannot write to a database
without the migration, and an earlier Worker returns a null `resource_json`
for moved rows. `schema.sql` also drops `idx_spans_trace`, `idx_spans_session`
and `idx_spans_tool`; the `*_start` indexes that begin with the same columns
serve those lookups.

`spans.turn_id` and its two indexes (`idx_spans_turn_start` and
`idx_spans_trace_turn_position`, whose trailing key is the trace position
expression) come from `worker/migrations/0002_turn_id.sql`. The indexes live in
the migration rather than `schema.sql` because `schema.sql` is re-applied
before migrations on every start and an index on `turn_id` would fail on a
database not yet migrated. The migration backfills existing rows in three
passes: rows carrying a turn attribute take it with the ingest precedence; a
`turn:N` span takes the most frequent turn of its tagged children; direct
children of a tagged turn span inherit it. Session roots, `agent:` spans,
receipts without an id, and Codex turn spans written before the capture side
stamped `gently.turn_id` (plus their tools) stay untagged; the Codex hook
receipts are tagged, so `op=turns` lists those turns with a null
`turn_span_id`. `0003_turn_id_hook_prompt.sql` re-tags receipts that carry both
`gently.hook.prompt_id` and `gently.hook.turn_id` (older `hook:MessageDisplay`
rows) from the prompt id, which is Claude Code's turn; it is idempotent and
touches nothing else. Both backfills change only `turn_id`, so no trace
generation advances. On a remote D1 with a very large table, chunk the backfill UPDATEs by
rowid before applying: each must finish within the 30 s statement limit.

`usage_calls`, the `usage_projection` and `usage_counted` views and three
triggers on `spans` come from `worker/migrations/0004_usage_calls.sql`; see
[token usage rollups](#token-usage-rollups). Its backfill reads
`model_request` rows through `idx_spans_name_start` only, so its cost is
proportional to usage spans already stored, not to the table: on a database
with no usage spans it is a few index seeks.

`raw_values` keys immutable envelopes by `(tenant_id, raw_ref)`, with capture
device, key epoch and creation time. D1 stores bounded ciphertext directly;
no R2 bucket or decryption broker is provisioned. Databases from early development
builds, before the tenant/encrypted schema, are not migrated: initialize a fresh
database after an explicit reset of that disposable state. See [schema.sql](https://github.com/JamieAP/gently/blob/main/worker/schema.sql).

## Token usage rollups

Every `model_request` span (one API response, captured from Claude Code
transcripts and Codex `PostModelRequest`) is projected into `usage_calls`, one
narrow row of counts. Triggers on `spans` maintain the projection on insert,
merge and delete, so it always equals the projection of the stored spans,
whichever Worker version wrote them and however the spans were split into
envelopes, reordered or re-delivered. A re-reported span replaces its row.

Rollups read `usage_counted`, which keeps one row per API response,
identified by `gently.message.id` (Claude), `gently.response_id` (Codex), else
`gently.request_id` and `gently.attempt`. A response recorded under two span ids
(a transcript copied into a forked or resumed session) counts once, under the
lowest span id. This does not depend on how span ids are derived.

Token types stay apart, normalised in one place, the `usage_projection` view:

| Field | Claude Code | Codex |
| --- | --- | --- |
| `input_tokens` (uncached) | `input_tokens` | `input_tokens` − `cached_input_tokens` − `cache_write_input_tokens` (Codex input includes both) |
| `cache_read_tokens` | `cache_read_input_tokens` | `cached_input_tokens` |
| `cache_write_tokens` | `cache_creation_input_tokens` | `cache_write_input_tokens` |
| `cache_write_5m_tokens`, `cache_write_1h_tokens` | the TTL split of cache writes | 0 (no TTL reported) |
| `output_tokens` | `output_tokens` (includes thinking) | `output_tokens` (includes reasoning) |
| `reasoning_tokens` | `output_tokens_details.thinking_tokens` | `reasoning_output_tokens` |
| `prompt_tokens` | input + cache read + cache write: what the call sent | same |

The convention is told by `gently.usage.source`: `hook` (Codex's own report)
uses the inclusive one, anything else (`transcript`, Claude) does not. A missing
cached or cache-write count is 0, so a Codex report without
`cached_input_tokens` is still normalised, and uncached input never goes below
0. A span with no source falls back to the key names: one carrying
`gently.usage.cached_input_tokens` is inclusive. `reasoning_tokens` is part of
`output_tokens`; never add the two.

`op=usage` parameters:

| Parameter | Meaning |
| --- | --- |
| `group_by` | Comma-separated, up to four of `harness`, `model`, `session` (returns `trace_id`, `session_id`), `turn` (`trace_id`, `turn_id`), `agent_type` (`main` for the main agent, `unknown` for a subagent whose type was not known), `agent` (`agent_id`, `agent_type`), `cwd`, `day`, `week` (the UTC Monday). Default `model`. |
| `since`, `until` | Inclusive bounds on the call's time, decimal Unix nanoseconds. |
| `harness`, `session_id`, `trace_id`, `turn_id`, `model`, `cwd` | Exact filters. |
| `agent` | `main` or `subagent`. |
| `order` | `tokens` (prompt + output, default), `calls`, `input`, `cache_read`, `cache_write`, `output`, `reasoning`, `prompt_max`, `over_200k`, all descending, or `key` (ascending by the group columns). Ties order by the group columns. |
| `limit` | Groups returned, 1–1,000, default 50. |

The response is one object: `group_by`; `groups`, each with its group columns
and the metrics; `totals`, the same metrics over every matching call (not only
the returned groups); `truncated`, whether more groups matched than `limit`;
and `recorded`, whether the tenant has any usage at all. `recorded: false`
means nothing was ever captured, so zero totals are not a measurement. Metrics:
`calls`, `reported_calls` (calls that carried usage; a failed Codex request
may not), `error_calls`, the token fields above, `prompt_tokens_max`,
`calls_over_100k`, `calls_over_200k`, `calls_over_500k` (calls whose prompt
exceeded each size), and `first` and `last` (decimal nanosecond strings).
A turn group with a null `turn_id` holds calls that carry no turn. Invalid
parameters return `400`; a Worker without the operation returns `404`.

Prices never reach the collector. Weighting is done by the client from the
owner's own table; see [`gently usage`](cli.md#gently-usage).

Cost: each usage span costs about 60 µs more to store (the trigger's
projection) and other spans nothing measurable. `usage_calls` and its indexes
take about 350 bytes per call. Queries read `usage_calls` through an index on
time, session, or trace and turn, never `spans`; a week of calls or one session
is milliseconds, and a rollup over 1.1 million calls with no filter about one
second on a laptop (see the S8 entry of the
[capture-completeness plan](../plans/2026-11-30-capture-completeness.md)).

### Check and rebuild `usage_calls`

`usage_calls` is a projection of the stored spans, never a source of truth. The
triggers keep it equal, but nothing else would notice if it drifted (a trigger
dropped by a hand-edited database, rows written or deleted by an operator, a
restore that copied one table without the other). Two read-and-repair scripts
live in `worker/sql/`:

- `usage-calls-check.sql` is read-only. It returns one row per drifted span, as
  `problem`, `tenant_id`, `span_id`, in that order, and no rows when there is
  no drift. `missing`: a projected span with no `usage_calls` row, so its usage
  is not counted. `orphan`: a `usage_calls` row with no projected span, so it
  counts usage that never happened. `differs`: the row exists but a column
  differs from the projection.
- `usage-calls-rebuild.sql` makes `usage_calls` exactly equal to the
  projection for every tenant, in one batch of two statements: delete the rows
  whose span is not projected, then insert every projected row that is absent
  or differs. The table is never emptied, so a rollup running meanwhile never
  sees a half-built table; it is idempotent, and a clean database is unchanged.

From `worker/`, against the local database:

```sh
npx wrangler d1 execute gently --local --file sql/usage-calls-check.sql
npx wrangler d1 execute gently --local --file sql/usage-calls-rebuild.sql
npx wrangler d1 execute gently --local --file sql/usage-calls-check.sql
```

Use `--remote` in place of `--local` for a deployed database. Check, rebuild
only if rows came back, then check again; the second check returns an empty
`results`. Both read the projection of every usage span (about 50 µs each), so
run them in a quiet period on a large database.

## Encrypted raw object contract

An upload has exactly this shape (ciphertext and IDs here are placeholders):

```json
{
  "version": 1,
  "context": {
    "tenant_id": "personal",
    "device_id": "mac-main",
    "key_epoch": 1,
    "raw_ref": "0123456789abcdef0123456789abcdef",
    "session_id": "example-session",
    "harness": "codex",
    "event": "UserPromptSubmit"
  },
  "ciphertext_b64": "STANDARD_BASE64_OF_BINARY_AGE_V1_CIPHERTEXT"
}
```

Extra envelope/context properties are rejected. Tenant/device must match the
upload principal. Namespace IDs use 1–64 ASCII letters, digits, dashes or
underscores. References are 32 lowercase hex characters; key epochs are
positive safe integers. Session/harness/event are nonempty strings up to 256
UTF-8 bytes without control characters. Ciphertext must be canonical standard
base64 and decode to at most 512 KiB. The Worker parses age v1 recipient
stanzas, canonical header MAC framing and a minimum nonce/tag body; password
recipients and incomplete/prefix-only headers are rejected. This
[age format guard](https://c2sp.org/age@v1.1.0) cannot authenticate the header
MAC or encrypted payload, or prove that arbitrary client content is secret.

Successful upload returns `200 {"raw_ref":"..."}`. Retrying an identical
normalized envelope succeeds; different content/context for an existing ref
returns `409`. Fetch returns the exact envelope or `404` within the authorized
tenant. Another tenant cannot select that object's namespace. No plaintext raw
field or decryption endpoint is supported.

Enrolled clients encrypt/authenticate an inner payload containing context,
fields and owning span IDs. Readers verify those bindings locally. Recipient
manifests are signed, but raw objects carry no writer signature or complete
replay/provenance protocol. See
[raw enrollment](../guides/encrypted-raw-values.md).

## Deploy and operate

Follow the [quick start](../getting-started/quickstart.md) for Cloudflare setup,
or [local setup](../getting-started/local-collector.md) for a localhost Worker and local D1.
The `DB` binding and database ID live in `worker/wrangler.toml`; `GENTLY_HOSTS`
is supplied separately. Avoid committing tokens to source or configuration.

For development from the checkout:

```sh
cd worker
npm ci --ignore-scripts
npm test
npm run typecheck
```

There is no token provisioning endpoint; `traces`, `spans`, and `search_metadata`
paginate via `offset` (`0..=10,000`). Database maintenance and credential rotation are operator responsibilities. The [configuration guide](../getting-started/configuration.md)
describes exporter limits independently of database retention.

### Optional scheduled D1 backups

Use the separate `worker/wrangler.backup.toml` deployment for full SQL snapshots
in private R2. This follows [Cloudflare's D1 backup Workflow example](https://developers.cloudflare.com/workflows/examples/backup-d1/).
The collector itself keeps its existing D1 schema, ingest, raw-value storage and
query behavior. There is no trace archive journal, transparent restore path or
automatic row deletion.

Copy the backup deployment template to an ignored operator configuration, fill
in the account/database identifiers and private bucket name, and provision
`D1_REST_API_TOKEN` as a Worker secret through your approved secret provider.
Use the narrowest Cloudflare API permission and account scope that supports D1
export; do not reuse collector host credentials or an interactive OAuth token.
The backup Worker has no D1 SQL binding, public route, workers.dev endpoint or
preview URL. Do not enable public bucket access or diagnostic body/header logging.

The template schedules one Workflow daily at **03:00 UTC**. Each run starts a
full D1 export, checkpoints its bookmark, then polls until the SQL dump is ready
and streams it to R2. Workflows retries failed steps; the download URL and API
credential are never returned as step outputs or included in error messages.
An upload is checked against its R2 metadata and Content-Length when supplied.
A separate `.complete.json` marker records the object key, bytes and ETag only
after that check succeeds. A partial object without a completion marker is not
a confirmed backup. This transport check is not a restore test.

Backups contain plaintext trace metadata and opaque encrypted raw envelopes,
just like D1; the SQL dump is not separately end-to-end encrypted. Keep the bucket
private. No backup expiration is configured. Whole-database snapshots overlap and
consume storage, and exports may affect database availability: check Cloudflare's
[export limitations](https://developers.cloudflare.com/d1/best-practices/import-export-data/).
Monitor failed/missed Workflow runs, completed backup age, R2 usage and D1 quotas.

Before relying on backups, download a completed snapshot into protected local
storage, import it into a **disposable** database and verify integrity, schema,
representative row counts and ciphertext retrieval. Do not import into the live
collector database as a test. Recovery is an operator-run database restore, not
an online query over old trace objects.

**Backups do not free D1 storage.** The earlier 30-day searchable-history target
is not enforced by this backup-only deployment. Any future pruning needs a
separately reviewed, verified-backup-covered retention procedure; no existing
records are deleted by this change. Local capture routing and limits are unchanged.
R2 account activation and the export credential are required before rollout.

## Source

[Routing and auth](https://github.com/JamieAP/gently/blob/main/worker/src/index.ts),
[OTLP flattening](https://github.com/JamieAP/gently/blob/main/worker/src/otlp.ts), and
[database operations](https://github.com/JamieAP/gently/blob/main/worker/src/d1.ts) define this API.

## Bounded full-trace queries

Request `op=trace&trace_id=TRACE_ID&page=1` to read a trace in pages. Each page
is `{"rows":[…],"next_cursor":…,"complete":…}`. Pass `cursor=NEXT_CURSOR` with
`page=1` for the next page, until `complete` is true and `next_cursor` is null.
`limit` sets the rows per page, from 1 to 100 (default 100). Other values return
400. `limit`, `cursor` and `turn_id` only apply with `page=1`; with `turn_id`
the page sequence covers one turn of the trace (see
[query parameters](#query-parameters)).

Rows come in order of start time, then span ID. Canonical unsigned decimal
timestamps sort numerically over the whole u64 range. Any other stored start
string is still returned, in a fixed place in that order. A page is an index
seek: it reads its own rows, their direct children and two index entries for
the trace-wide root bounds. Reading a whole trace therefore costs D1 work in
proportion to its size.

A page holds at most 2 MiB of JSON. A row too large to share a page is returned
on a page of its own, up to 8 MiB. Every row that ingest accepts (at most 1 MiB
per request) fits. A stored row beyond that returns 413 rather than a partial
page. A cursor names the last row returned. It is checked against the
authenticated tenant, the trace and that row's stored position; it is a
position, not a credential. Malformed or forged cursors return 400.

Paging is a live view with one guarantee: `complete: true` never hides a row
that was stored for the whole read. Each cursor carries the trace's generation.
Triggers advance it when a write could move a row behind a reader: an insert
before the trace's last position (such as a late parent), a changed start time,
or a delete. A page that sees a different generation returns 409. Repeat the
whole read; the CLI does this up to three times. Appends at the end of a trace
and merges that keep a start time do not advance the generation. They appear in
the read if they land after the cursor.

Without `page=1`, the query returns a complete JSON array of up to 10,000 rows
and 8 MiB, the limits older clients accept. A larger trace returns 413
`Trace requires cursor pagination (page=1)`. The CLI, waterfall and MCP read
pages and assemble up to 100,000 rows or 32 MiB of row JSON. With raw-value
resolution enabled the limit is 8 MiB, the raw-resolution budget. The read
stops at that point instead of fetching every page first. The CLI shows the
Worker's reason for a 400 or 413.

### Rollout order

1. Reapply `worker/schema.sql` to the D1 database. It adds three indexes, the
   `trace_generations` table and its triggers. Every statement is idempotent,
   and existing traces need no backfill: they start at generation 0. Then
   apply migrations: `0002_turn_id.sql` adds `spans.turn_id`, its indexes and
   the turn backfill that `op=turns` and turn-scoped pages need, and
   `0003_turn_id_hook_prompt.sql` corrects receipts carrying both hook keys.
   **Large remote D1 databases:** `0002_turn_id.sql`'s backfill `UPDATE`s scan
   existing rows in a single statement, which works cleanly on local D1 and
   small remote databases, but may hit Cloudflare D1's remote statement timeout
   on very large tables. On a large remote D1, add the column and indexes
   first, run the backfill `UPDATE`s in bounded `rowid` batches, and verify
   before deploying the new Worker.
2. Deploy the Worker. Unpaged queries from older CLIs and watchers keep working
   for traces up to 10,000 rows and 8 MiB.
3. Upgrade the CLI, then restart `gently export --watch --serve-queries`. A
   watcher started before this version rejects `page`. Until it restarts, the
   new CLI falls back to the unpaged query through it, within those limits.
