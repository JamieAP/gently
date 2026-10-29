# Turn-Indexed Queries Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task, or drive it via a Workflow script for hands-off background execution (transform the plan with `writing-workflows` first to derive conflict-safe dispatch waves). Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Make the turn (one user prompt and everything it caused) a first-class, indexed query unit so multi-day sessions can be listed and read turn by turn from the CLI and MCP, with cursor paging exposed and raw-value decryption requested per call instead of per process.

**Architecture:** Capture stamps `gently.turn_id` on every span that belongs to a turn and `gently.turn_ordinal` on turn spans. The collector lifts `gently.turn_id` to an indexed `spans.turn_id` column (migration 0002 with an attribute/tree backfill), adds `op=turns`, a `turn_id` filter on `spans`/`stats`/paged `trace`, and `turn_count` on trace summaries. The Rust client gains a per-call `RawMode`, a public `TracePage` API, `turns()`/`turn()`, and new MCP tools (`list_turns`, `get_turn`, `get_trace_page`) plus `gently turns` and `gently trace --turn`.

**Tech Stack:** Rust (clap, serde, anyhow, tokio, comfy_table), Cloudflare Worker TypeScript + D1 SQLite (vitest + miniflare), SQL migrations via wrangler.

---

## Context

`gently traces|trace|spans|stats` and the gently MCP tools were tested on 2026-10-29 against large multi-day sessions. Findings that drive this plan:

- One trace is one harness session. Long multi-day sessions can hold tens or hundreds of thousands of spans across hundreds of prompts, well above single-page or raw-budget limits.
- `get_trace` on anything over ~1,600 spans fails with `raw resolution exceeds the 8 MiB budget; narrow your query`, and nothing can narrow it: raw resolution is a process-wide flag (`GENTLY_RESOLVE_RAW_VALUES=1` from `gently init --resolve-raw-values`) that switches whole-trace assembly to an 8 MiB budget before any raw object is fetched. A span is ~2.5 KB without raw values, ~5 KB with; `hook_payload` duplicates `tool_input`/`tool_response`.
- The collector already pages `op=trace` (100 rows, cursor), but the client hides it and the hard client cap is 100,000 rows.
- Both harnesses already emit a `turn:N` span per turn (Claude: keyed by the hook `prompt_id`; Codex: by `turn_id`) that parents tool spans. Hook receipts (`hook:*`, `MessageDisplay`, ...) parent to the session root but carry `gently.hook.prompt_id` / `gently.hook.turn_id`. Claude tool/mark spans and root turn spans carry `gently.prompt_id`. Codex tool spans and lazily inferred turn spans (`TurnInferred`) carry no turn attribute at all.
- `spans` has no turn column; `prompt_id` lives only in `attrs_json`, so "show me turn 212" is not expressible.

Intended outcome: `gently turns <trace>` lists turns with counts; `gently trace <trace> --turn 212` reads one turn (a few hundred spans); `get_turn`/`list_turns` do the same over MCP; raw values are returned only when a call asks with `raw=1`/`--raw`; nothing is ever deleted (see memory: never delete traces).

**Decision flagged for the owner:** raw resolution defaults to *off* for every call, including `search_spans`, even when the reader is enabled. The config flag becomes the permission, the per-call flag the request. This changes what an existing MCP registration returns by default. Rationale in Task K4.

## Compatibility contract (both sides implement exactly this)

| Item | Contract |
|---|---|
| Span row | gains `turn_id: string \| null` (public field, after `tool_use_id`). |
| Trace summary | gains `turn_count: number` (`COUNT(DISTINCT turn_id)`). |
| `op=spans`, `op=stats` | optional exact `turn_id`; `op=stats` also optional `trace_id`. |
| `op=turns&trace_id=` | required `trace_id`; optional `since`, `until` (on the turn's aggregated start), `limit` (default and cap 1000), `order` (`start_asc` default, `start_desc`). Rows: `turn_id, turn_span_id, name, parent_span_id, ordinal, start, end, span_count, tool_count, error_count, prompt_bytes`. |
| `op=trace&page=1&turn_id=` | every returned row has `turn_id == requested`; cursor carries `turn` and must agree with the request (400 otherwise); unpaged `op=trace&turn_id=` is 400. |
| Ingest precedence for `turn_id` | `gently.turn_id` > `gently.prompt_id` > `gently.hook.prompt_id` > `gently.hook.turn_id` (corrected after the first live run: older `hook:MessageDisplay` receipts carry both, and Claude's turn is its prompt id; migration 0003 re-tags rows the first order got wrong); empty string is no id; only `gently.turn_id` is stripped from `attrs_json`. |
| Old collector + new client | `op=turns` is 404 (loud); `op=trace&turn_id` returns untagged rows which the client rejects with `TurnsUnsupported`. |
| Old broker + new client | unknown op/param is rejected; the client's legacy fallback applies only to the bare first-page request. |

## File map

Collector (`worker/`):
- Create `migrations/0002_turn_id.sql`: column, two indexes, three backfill UPDATEs.
- Modify `src/otlp.ts`: `Row.turn_id`, lift with precedence, strip `gently.turn_id`.
- Modify `src/d1.ts`: INSERT/pick/bind (`?19`), `SPAN_COLUMNS`, `SpanRow`, `spans()` filter, new `turns()`/`turnsSql`/`TurnSummary`, `tracePageSql(afterCursor, turnScoped)`, cursor `turn`, `traceSlice`/`tracePage` turn param, `stats(params)`, `traces()` `turn_count`.
- Modify `src/index.ts`: route `turns`, pass `turn_id` to `spans`/`stats`/`tracePage`, 400 for unpaged `turn_id`.
- Modify `test/worker.test.ts`, `test/security.test.ts`; docs `docs/reference/worker.md`.

Capture (`crates/gently-harness`, `crates/gently-cli/src/cmd_hook.rs`):
- `apply.rs`: `TurnRef`, `turn_attrs`, ordinal on turn spans, stamp loop; `lib.rs`: `SpanOp::belongs_to_turn`; `cmd_hook.rs` receipt stamp.

Client (`crates/gently-cli`):
- `src/query_client.rs`: `RawMode`, `TracePage` pub, `PageRequest`, `trace_page`/`turn`/`turns`, filters, `QueryFailure::{RawNotEnabled, TurnsUnsupported}`.
- `src/query_broker.rs`: allowlists + `validate_read_query`.
- `src/cmd_mcp.rs`: tools `list_turns`, `get_turn`, `get_trace_page`; `raw`/`turn_id` args.
- `src/main.rs`, `src/cmd_query.rs`: `gently turns`, `trace --turn/--cursor/--page-limit/--raw`, flag docs, `render_tree`.
- Tests: `tests/trace_pages.rs`, `tests/mcp.rs`, `tests/query_broker.rs`, `tests/hook.rs`.

Build/test commands (offline sandbox procedure):

```sh
# once
CARGO_HOME=$TMPDIR/cargo-home cargo fetch          # needs index.crates.io, static.crates.io
# rust
CARGO_HOME=$TMPDIR/cargo-home cargo test --offline -p gently-harness
CARGO_HOME=$TMPDIR/cargo-home cargo test --offline -p gently-cli --bin gently
CARGO_HOME=$TMPDIR/cargo-home cargo test --offline -p gently-cli --test trace_pages   # binds 127.0.0.1: outside sandbox
# worker
cd worker && npm test && npm run typecheck
```

Every commit needs `GENTLY_PUBLIC_REPO_SANITY=1` in the environment (pre-commit scan). Tests that bind ports or Unix sockets pass only outside the sandbox.

---

## Part C: Collector

### Task C1: Migration 0002 with backfill

**Files:**
- Create: `worker/migrations/0002_turn_id.sql`
- Test: `worker/test/worker.test.ts` (in `describe("span resources")`, next to the 0001 test at ~1180)

Why the column and its indexes both live in the migration: `schema.sql` is re-applied before `migrations apply` on every start (`scripts/collector-supervise.py:91-104`) and by `worker/test/reset.ts`; an index on `turn_id` in `schema.sql` would fail with `no such column` on an un-migrated database. Precedent: `resource_id` exists only in 0001.

- [ ] **Step 1: Write the failing migration test**

```ts
it("backfills turn_id from attributes, children and parents on migrate", async () => {
  await resetDatabase(env.DB, { migrated: false });
  const ins = (span: string, parent: string | null, name: string, attrs: unknown[]) =>
    env.DB.prepare(
      `INSERT INTO spans (tenant_id, span_id, source_device_id, trace_id, parent_span_id, name, kind,
         start_unix_nano, status, attrs_json, resource_json, ingested_unix_nano)
       VALUES ('personal', ?1, 'mac-main', 'tr', ?2, ?3, 1, '1700000000000000000', 0, ?4, '[]', '0')`,
    ).bind(span, parent, name, JSON.stringify(attrs)).run();
  const kv = (key: string, v: string) => ({ key, value: { stringValue: v } });
  await ins("r000000000000000", null, "session", []);
  await ins("t100000000000000", "r000000000000000", "turn:1", []);
  await ins("a100000000000000", "t100000000000000", "Bash", [kv("gently.prompt_id", "p1")]);
  await ins("h100000000000000", "r000000000000000", "hook:PreToolUse", [kv("gently.hook.prompt_id", "p1")]);
  await ins("t200000000000000", "r000000000000000", "turn:2", []);
  await ins("c200000000000000", "t200000000000000", "Bash", []);
  await ins("h200000000000000", "r000000000000000", "hook:Stop", [kv("gently.hook.turn_id", "x2")]);
  await ins("b000000000000000", "r000000000000000", "Read", [kv("gently.turn_id", "new"), kv("gently.prompt_id", "old")]);
  await applyMigrations(env.DB);
  const got = Object.fromEntries(
    (await env.DB.prepare("SELECT span_id, turn_id FROM spans").all<{ span_id: string; turn_id: string | null }>()).results
      .map((r) => [r.span_id, r.turn_id]),
  );
  expect(got).toEqual({
    r000000000000000: null, t100000000000000: "p1", a100000000000000: "p1", h100000000000000: "p1",
    t200000000000000: null, c200000000000000: null, h200000000000000: "x2", b000000000000000: "new",
  });
  const idx = await env.DB.prepare(
    "SELECT name FROM sqlite_master WHERE name IN ('idx_spans_turn_start','idx_spans_trace_turn_position')",
  ).all();
  expect(idx.results).toHaveLength(2);
  const gens = await env.DB.prepare("SELECT COUNT(*) AS n FROM trace_generations").first<{ n: number }>();
  expect(gens?.n).toBe(0); // the backfill UPDATE touches only turn_id, so no generation trigger fires
});
```

- [ ] **Step 2: Run it, expect failure** (`no such column: turn_id`)

```sh
cd worker && npx vitest run test/worker.test.ts -t "backfills turn_id"
```

- [ ] **Step 3: Write the migration**

```sql
-- Turn membership. Spans carry gently.turn_id from the capture side (older CLIs:
-- gently.prompt_id on Claude tool/mark spans, gently.hook.turn_id /
-- gently.hook.prompt_id on hook receipts). Ingest lifts it to spans.turn_id
-- (worker/src/otlp.ts). SQLite cannot add a column idempotently, so this runs
-- once; the indexes live here too because schema.sql is re-applied before
-- migrations on every start and would fail on an un-migrated database.
-- Local D1 only today. On a remote D1 the backfill UPDATEs may exceed the 30 s
-- statement limit on very large tables; chunk them by rowid before deploying.
ALTER TABLE spans ADD COLUMN turn_id TEXT;

CREATE INDEX IF NOT EXISTS idx_spans_turn_start ON spans(tenant_id, turn_id, start_unix_nano);

-- Trailing key must stay structurally identical to `position` in worker/src/d1.ts
-- and to idx_spans_trace_position in schema.sql.
CREATE INDEX IF NOT EXISTS idx_spans_trace_turn_position ON spans(tenant_id, trace_id, turn_id,
  (printf('%09d', length(start_unix_nano)) || ':' || start_unix_nano || ':' || span_id));

-- (a) rows that already carry a turn attribute; precedence mirrors ingest.
UPDATE spans SET turn_id = (
  SELECT json_extract(a.value, '$.value.stringValue') FROM json_each(spans.attrs_json) a
  WHERE json_extract(a.value, '$.key') IN ('gently.turn_id', 'gently.prompt_id', 'gently.hook.turn_id', 'gently.hook.prompt_id')
    AND json_extract(a.value, '$.value.stringValue') IS NOT NULL
    AND json_extract(a.value, '$.value.stringValue') <> ''
  ORDER BY CASE json_extract(a.value, '$.key')
    WHEN 'gently.turn_id' THEN 0 WHEN 'gently.prompt_id' THEN 1
    WHEN 'gently.hook.turn_id' THEN 2 ELSE 3 END
  LIMIT 1)
WHERE turn_id IS NULL AND attrs_json IS NOT NULL
  AND (attrs_json LIKE '%turn\_id%' ESCAPE '\' OR attrs_json LIKE '%prompt\_id%' ESCAPE '\');

-- (b) a turn span takes the most frequent turn of its tagged children.
UPDATE spans SET turn_id = (
  SELECT c.turn_id FROM spans c
  WHERE c.tenant_id = spans.tenant_id AND c.trace_id = spans.trace_id
    AND c.parent_span_id = spans.span_id AND c.turn_id IS NOT NULL
  GROUP BY c.turn_id ORDER BY COUNT(*) DESC, c.turn_id LIMIT 1)
WHERE turn_id IS NULL AND name LIKE 'turn:%'
  AND EXISTS (SELECT 1 FROM spans c
    WHERE c.tenant_id = spans.tenant_id AND c.trace_id = spans.trace_id
      AND c.parent_span_id = spans.span_id AND c.turn_id IS NOT NULL);

-- (c) direct children of a tagged turn span inherit it (Codex tools carry no attr).
UPDATE spans SET turn_id = (
  SELECT p.turn_id FROM spans p
  WHERE p.tenant_id = spans.tenant_id AND p.span_id = spans.parent_span_id
    AND p.name LIKE 'turn:%' AND p.turn_id IS NOT NULL)
WHERE turn_id IS NULL AND parent_span_id IS NOT NULL
  AND EXISTS (SELECT 1 FROM spans p
    WHERE p.tenant_id = spans.tenant_id AND p.span_id = spans.parent_span_id
      AND p.name LIKE 'turn:%' AND p.turn_id IS NOT NULL);
```

Statement splitting in `worker/test/schema.ts` is on a trailing `;` at end of line, so keep each statement's `;` at a line end and none mid-statement.

What stays NULL: session roots, `agent:` spans, receipts without an id, and historical Codex turn spans plus their tools (no tagged child to learn from). Codex hook receipts are tagged by (a), so `op=turns` lists those turns with `turn_span_id: null`. Task B1 recovers the rest.

- [ ] **Step 4: Run the test, expect pass; run the whole worker suite**
- [ ] **Step 5: Commit** `feat(worker): add spans.turn_id with indexes and attribute/tree backfill`

### Task C2: Ingest lifts `gently.turn_id`

**Files:**
- Modify: `worker/src/otlp.ts:8-24` (Row), `:64-73` (helpers), `:137-204` (flatten), `:172-177` (gentlyKeys)
- Modify: `worker/src/d1.ts:16-19` (SPAN_COLUMNS), `:144-150` (INSERT), `:163-174` (pick), `:176-196` (bind), `:305-325` (SpanRow)
- Test: `worker/test/worker.test.ts` (fixture at 21-68, compactness test 196-209), `worker/test/security.test.ts:303-313`

- [ ] **Step 1: Extend the fixture and write failing tests**

In `makeOtlpFixture()` keep `SPAN_ID_1` and `SPAN_ID_2` as they are, add attrs, and add a third span:

```ts
// SPAN_ID_1 attributes: append
{ key: "gently.turn_id", value: { stringValue: "turn-abc" } },
// SPAN_ID_2 (turn:1) attributes: replace [] with
[{ key: "gently.turn_id", value: { stringValue: "turn-abc" } },
 { key: "gently.turn_ordinal", value: { stringValue: "1" } }],
// new third span
{
  traceId: TRACE_ID, spanId: SPAN_ID_3, parentSpanId: PARENT_SPAN_ID, name: "hook:UserPromptSubmit", kind: 1,
  startTimeUnixNano: "1700000002500000000", endTimeUnixNano: "1700000002500000000",
  attributes: [
    { key: "gently.hook.prompt_id", value: { stringValue: "turn-abc" } },
    { key: "gently.prompt.bytes", value: { stringValue: "42" } },
    { key: "gently.event", value: { stringValue: "UserPromptSubmit" } },
  ],
  status: { code: 0 },
},
```
with `const SPAN_ID_3 = "aabbccddeeff0033";`. Grep `toHaveLength(2)`, `SPAN_ID_2` and the `op=spans` expectation at ~812 and update counts to include the third span (start order is `SPAN_ID_1`, `SPAN_ID_3`, `SPAN_ID_2`).

```ts
describe("turn ids", () => {
  it("lifts gently.turn_id to turn_id, strips it from attrs_json, keeps hook fallbacks", async () => {
    const rows = (await env.DB.prepare("SELECT span_id, turn_id, attrs_json FROM spans ORDER BY span_id")
      .all<{ span_id: string; turn_id: string | null; attrs_json: string }>()).results;
    for (const r of rows) expect(r.turn_id).toBe("turn-abc");
    expect(rows.find((r) => r.span_id === SPAN_ID_1)!.attrs_json).not.toContain("gently.turn_id");
    expect(rows.find((r) => r.span_id === SPAN_ID_3)!.attrs_json).toContain("gently.hook.prompt_id");
  });
  it("prefers gently.turn_id over gently.prompt_id and ignores empty ids", () => {
    const span = (attrs: Array<[string, string]>) => ({
      traceId: TRACE_ID, spanId: SPAN_ID_1, name: "x", kind: 1, startTimeUnixNano: "1", status: { code: 0 },
      attributes: attrs.map(([key, v]) => ({ key, value: { stringValue: v } })),
    });
    const req = (attrs: Array<[string, string]>) => ({ resourceSpans: [{ resource: { attributes: [] }, scopeSpans: [{ spans: [span(attrs)] }] }] });
    const principal = { tenant_id: "personal", device_id: "mac-main", capabilities: ["ingest" as const] };
    expect(flatten(req([["gently.turn_id", "t1"], ["gently.prompt_id", "p1"]]), principal)[0].turn_id).toBe("t1");
    expect(flatten(req([["gently.turn_id", ""], ["gently.hook.turn_id", "h1"]]), principal)[0].turn_id).toBe("h1");
    expect(flatten(req([["gently.turn_id", ""]]), principal)[0].turn_id).toBeNull();
  });
});
```
Import `flatten` from `../src/otlp.js`; check the existing `Principal` shape in `worker/src/auth.ts` and adjust the literal. In `security.test.ts:303-313` add `expect(rows[0]).toHaveProperty("turn_id")` inside the loop. Update the compactness test's `toHaveLength(2)` to `3`.

- [ ] **Step 2: Run, expect failures** (`turn_id` undefined / null)

- [ ] **Step 3: Implement**

`otlp.ts`:
```ts
// Row: after tool_use_id
turn_id: string | null;
// after attrString()
const nonEmpty = (s: string | null) => (s === null || s === "" ? null : s);
// in flatten(), after tool_use_id is computed
const turn_id =
  nonEmpty(attrString(spanAttrs, "gently.turn_id")) ??
  nonEmpty(attrString(spanAttrs, "gently.prompt_id")) ??
  nonEmpty(attrString(spanAttrs, "gently.hook.turn_id")) ??
  nonEmpty(attrString(spanAttrs, "gently.hook.prompt_id"));
// gentlyKeys: add "gently.turn_id" only (the fallbacks are documented receipt keys and stay)
// Row literal: add turn_id,
```
`d1.ts`: `SPAN_COLUMNS` insert `"turn_id"` after `"tool_use_id"`; INSERT column list add `turn_id` after `tool_use_id` and VALUES add `?19` in that position (leave `?15..?18` untouched); `pick("turn_id")` after `pick("tool_use_id")`; `.bind(..., toolReportQuality(r), r.turn_id)`; `SpanRow` add `turn_id: string | null;`.

- [ ] **Step 4: Run suite + typecheck, expect pass**
- [ ] **Step 5: Commit** `feat(worker): lift gently.turn_id into spans.turn_id`

### Task C3: `op=spans` turn filter and `op=traces` turn_count

**Files:** `worker/src/d1.ts:247-303` (traces), `:505-574` (spans); `worker/src/index.ts:96-131`; tests.

- [ ] **Step 1: Failing tests**

```ts
it("op=spans filters by turn_id", async () => {
  const res = await SELF.fetch(`https://x/v1/query?tenant_id=personal&op=spans&turn_id=turn-abc&order=start_asc`, { headers: { Authorization: BEARER } });
  const rows = await res.json<Array<{ span_id: string; turn_id: string }>>();
  expect(rows.map((r) => r.span_id)).toEqual([SPAN_ID_1, SPAN_ID_3, SPAN_ID_2]);
  expect(rows.every((r) => r.turn_id === "turn-abc")).toBe(true);
  const none = await SELF.fetch(`https://x/v1/query?tenant_id=personal&op=spans&turn_id=none`, { headers: { Authorization: BEARER } });
  expect(await none.json()).toEqual([]);
});
it("op=traces reports turn_count", async () => {
  const res = await SELF.fetch(`https://x/v1/query?tenant_id=personal&op=traces`, { headers: { Authorization: BEARER } });
  expect((await res.json<Array<{ turn_count: number }>>())[0].turn_count).toBe(1);
});
```

- [ ] **Step 2: Run, expect failure**
- [ ] **Step 3: Implement**

`spans()`: add `turn_id?: string | null` to params and after the `tool_name` block:
```ts
if (params.turn_id) { conditions.push("turn_id = ?"); bindings.push(params.turn_id); }
```
`traces()`: add `COUNT(DISTINCT turn_id) AS turn_count` to the SELECT and `turn_count: number` to `TraceSummary`. `index.ts`: pass `turn_id: url.searchParams.get("turn_id")` into the `spans` call.

- [ ] **Step 4: Run, pass**
- [ ] **Step 5: Commit** `feat(worker): turn_id filter on op=spans and turn_count on op=traces`

### Task C4: `op=turns`

**Files:** `worker/src/d1.ts` (after `traces()`), `worker/src/index.ts` (after the `spans` block), tests.

- [ ] **Step 1: Failing tests**

```ts
describe("op=turns", () => {
  const q = (qs: string) => SELF.fetch(`https://x/v1/query?tenant_id=personal&op=turns${qs}`, { headers: { Authorization: BEARER } });
  it("summarises one row per turn in a trace", async () => {
    const rows = await (await q(`&trace_id=${TRACE_ID}`)).json<any[]>();
    expect(rows).toEqual([{
      turn_id: "turn-abc", turn_span_id: SPAN_ID_2, name: "turn:1", parent_span_id: null, ordinal: 1,
      start: "1700000000000000000", end: "1700000004000000000",
      span_count: 3, tool_count: 1, error_count: 0, prompt_bytes: 42,
    }]);
    await env.DB.prepare("UPDATE spans SET status = 2 WHERE span_id = ?").bind(SPAN_ID_1).run();
    expect((await (await q(`&trace_id=${TRACE_ID}`)).json<any[]>())[0].error_count).toBe(1);
  });
  it("lists a turn known only from hook receipts with a null turn span", async () => {
    await env.DB.prepare(`INSERT INTO spans (tenant_id, span_id, source_device_id, trace_id, name, kind, start_unix_nano, status, attrs_json, ingested_unix_nano, turn_id)
      VALUES ('personal','h000000000000001','mac-main','tr2','hook:UserPromptSubmit',1,'1',0,'[]','0','only-receipt')`).run();
    const rows = await (await q(`&trace_id=tr2`)).json<any[]>();
    expect(rows).toMatchObject([{ turn_id: "only-receipt", turn_span_id: null, name: null, ordinal: null, span_count: 1 }]);
  });
  it("parses ordinal from the name when gently.turn_ordinal is absent and repeats ordinals across agent scopes", async () => {
    // two turn:2 spans, different turn_ids, one parented to an agent span; expect two rows, both ordinal 2, distinct parent_span_id
  });
  it("applies since/until, limit and order", async () => { /* three turns; since = second start → 2 rows; limit=1&order=start_desc → the last */ });
  it("requires trace_id", async () => { expect((await q("")).status).toBe(400); });
});
```
Fill in the two sketched tests with explicit INSERTs in the shape used in Task C1.

- [ ] **Step 2: Run, expect 404**
- [ ] **Step 3: Implement**

```ts
export interface TurnSummary {
  turn_id: string; turn_span_id: string | null; name: string | null; parent_span_id: string | null;
  ordinal: number | null; start: string; end: string;
  span_count: number; tool_count: number; error_count: number; prompt_bytes: number | null;
}

export function turnsSql(bounds: { since: boolean; until: boolean }, direction: "ASC" | "DESC"): string {
  return `
  WITH turn AS MATERIALIZED (
    SELECT turn_id,
           MIN(start_unix_nano) AS start,
           MAX(COALESCE(end_unix_nano, start_unix_nano)) AS end,
           COUNT(*) AS span_count,
           SUM(${TOOL_EXECUTION}) AS tool_count,
           SUM(status = 2 AND (${TOOL_EXECUTION})) AS error_count,
           MAX(CASE WHEN name = 'hook:UserPromptSubmit' OR name LIKE 'turn:%' THEN
             (SELECT CAST(json_extract(a.value, '$.value.stringValue') AS INTEGER) FROM json_each(attrs_json) a
              WHERE json_extract(a.value, '$.key') = 'gently.prompt.bytes') END) AS prompt_bytes
    FROM spans WHERE tenant_id = ?1 AND trace_id = ?2 AND turn_id IS NOT NULL
    GROUP BY turn_id
  ), head AS MATERIALIZED (
    -- One turn:N row per turn_id. A single MIN() aggregate makes SQLite take the
    -- bare columns from the minimum row; do not add a second aggregate here.
    SELECT turn_id, span_id, name, parent_span_id, attrs_json, MIN(${POSITION}) AS first
    FROM spans WHERE tenant_id = ?1 AND trace_id = ?2 AND turn_id IS NOT NULL AND name LIKE 'turn:%'
    GROUP BY turn_id
  )
  SELECT turn.turn_id, head.span_id AS turn_span_id, head.name, head.parent_span_id,
         COALESCE(
           (SELECT CAST(json_extract(a.value, '$.value.stringValue') AS INTEGER) FROM json_each(head.attrs_json) a
            WHERE json_extract(a.value, '$.key') = 'gently.turn_ordinal'),
           CASE WHEN head.name LIKE 'turn:%' AND substr(head.name, 6) GLOB '[0-9]*' THEN CAST(substr(head.name, 6) AS INTEGER) END
         ) AS ordinal,
         turn.start, turn.end, turn.span_count, turn.tool_count, turn.error_count, turn.prompt_bytes
  FROM turn LEFT JOIN head ON head.turn_id = turn.turn_id
  WHERE 1 = 1 ${bounds.since ? "AND turn.start >= ?3" : ""} ${bounds.until ? "AND turn.start <= ?4" : ""}
  ORDER BY turn.start ${direction}
  LIMIT ?5`;
}

export async function turns(env: Env, tenantId: string, params: {
  trace_id?: string | null; since?: string | null; until?: string | null; limit?: string | null; order?: string | null;
}): Promise<TurnSummary[]> {
  const traceId = requireTraceId(params.trace_id ?? "");
  const direction = startOrder(params.order, START_ASC) as "ASC" | "DESC";
  const sql = turnsSql({ since: !!params.since, until: !!params.until }, direction);
  const res = await env.DB.prepare(sql)
    .bind(tenantId, traceId, params.since ?? null, params.until ?? null, clampLimit(params.limit ?? null, MAX_LIMIT))
    .all<TurnSummary>();
  return res.results;
}
```
`POSITION` is the existing position expression constant (d1.ts ~349). Route in `index.ts`:
```ts
if (op === "turns") {
  return jsonResponse(await turns(env, tenantId, {
    trace_id: url.searchParams.get("trace_id"), since: url.searchParams.get("since"),
    until: url.searchParams.get("until"), limit: url.searchParams.get("limit"), order: url.searchParams.get("order"),
  }));
}
```
Add an EXPLAIN test in `describe("trace page cost")`: `plans op=turns as an ordered index scan with one final sort` asserting `idx_spans_trace_turn_position` appears and there is no `TEMP B-TREE FOR GROUP BY`.

- [ ] **Step 4: Run, pass**
- [ ] **Step 5: Commit** `feat(worker): op=turns lists the turns of a trace`

### Task C5: Turn-scoped trace pages

**Files:** `worker/src/d1.ts:367-415` (tracePageSql), `:419-440` (cursor), `:455-489` (tracePage/traceSlice); `worker/src/index.ts:106-114`; tests in `describe("bounded trace pages")` and `describe("trace page cost")`.

- [ ] **Step 1: Failing tests**

Extend the page seed helper (~844-854) to accept a `turn_id` per row. Tests:
- `pages one turn of a trace and rejects cursors across turns`: seed t1/t2 rows; `readAll("&turn_id=t1&limit=3")` returns exactly the t1 rows in position order with `complete: true`; a scoped cursor used without `turn_id`, or with `turn_id=t2`, is 400 `Invalid trace cursor`; an unscoped cursor with `turn_id=t1` is 400; `turn_id=` empty is 400; unpaged `op=trace&turn_id=t1` is 400 `turn_id requires page=1`; the decoded scoped cursor's key set is `["generation","span","start","tenant","trace","turn","v"]`.
- `plans a turn-scoped page as a seek on the turn position index`: for `afterCursor` in `[false, true]`, `EXPLAIN QUERY PLAN ${tracePageSql(afterCursor, true)}` bound with 7 values shows `SEARCH spans USING INDEX idx_spans_trace_turn_position (tenant_id=? AND trace_id=? AND turn_id=?...)` and the only `TEMP B-TREE` is the final `ORDER BY`.
- `reads a turn in rows_read proportional to the turn, not the trace`: seed 2000 rows stamped `turn_id = 'turn-' || (i / 10)`, page through turn 150 with the counted D1 proxy (pattern at 1021-1046), expect `rowsRead < 200`.

- [ ] **Step 2: Run, expect failure**
- [ ] **Step 3: Implement**

- `tracePageSql(afterCursor: boolean, turnScoped = false)`: in the `candidate` CTE add `${turnScoped ? "AND turn_id = ?7" : ""}` right after `trace_id = ?2`. `agg` and `child_bounds` stay trace-wide.
- `traceSlice(env, tenantId, traceId, cursor, budget, turnId: string | null)`: bind 7 values (`turnId` last) and call `tracePageSql(cursor !== null, turnId !== null)`.
- Cursor: add `turn?: string` to the cursor type; `encodeCursor` includes `turn` only when scoped; `decodeCursor(raw, tenant, trace, turn: string | null)` rebuilds field by field and throws when `(cursor.turn ?? null) !== turn`.
- `tracePage(env, tenantId, traceId, cursorRaw, limitRaw, turnIdRaw: string | null)`: `if (turnIdRaw !== null && (turnIdRaw.length === 0 || turnIdRaw.length > 256)) throw new ClientError(400, "Invalid turn_id")`.
- `index.ts`: read `turn_id`; pass to `tracePage` when `page=1`; when unpaged and `turn_id` present, `throw new ClientError(400, "turn_id requires page=1")`.

Accepted trade-off: generations are trace-wide, so a scoped page read gets 409 on any out-of-position insert anywhere in the trace. Document.

- [ ] **Step 4: Run, pass**
- [ ] **Step 5: Commit** `feat(worker): turn-scoped cursor pages for op=trace`

### Task C6: `op=stats` scope

**Files:** `worker/src/d1.ts:584-613`, `worker/src/index.ts:133-136`, tests.

- [ ] **Step 1: Failing test** `op=stats accepts trace_id and turn_id filters`: `&turn_id=turn-abc` returns Bash `span_count: 1`; `&trace_id=other` returns `[]`; a 300-char `trace_id` is 400.
- [ ] **Step 2: Run, fail**
- [ ] **Step 3: Implement** `stats(env, tenantId, params: { trace_id?: string | null; turn_id?: string | null } = {})` with `conditions = ["tenant_id = ?", "(" + TOOL_EXECUTION + ")"]` and the two optional pushes; validate `trace_id` with `requireTraceId` only when present. Route the two params.
- [ ] **Step 4: Run, pass**
- [ ] **Step 5: Commit** `feat(worker): trace_id and turn_id filters on op=stats`

### Task C7: Collector docs

**Files:** `docs/reference/worker.md:101-153`

- [ ] Query parameter table: `trace` row gains `turn_id` (paged only); `spans` gains `turn_id`; new `turns` row; `stats` gains `trace_id`, `turn_id`.
- [ ] Response fields table: trace summary `turn_count`; span row `turn_id` after `tool_use_id`; new turn summary row listing the eleven fields.
- [ ] Paragraph after the lifting rules: precedence list; only `gently.turn_id` is removed from `attrs_json`; `turn_span_id`/`name`/`ordinal` are null for receipt-only turns; migration 0002 backfill and what stays untagged.
- [ ] Commit `docs(worker): document turn queries`

---

## Part K: Capture and client

### Task K1: Capture stamps `gently.turn_id` and `gently.turn_ordinal`

**Files:**
- Modify: `crates/gently-harness/src/apply.rs:331-357` (resolve_turn), `:360-395` (ensure_turn_span), `:74-106` (OpenTurn/CloseTurn), op loop `:43-320`
- Modify: `crates/gently-harness/src/lib.rs` (after `observation_attrs`, ~127)
- Modify: `crates/gently-cli/src/cmd_hook.rs` (`hook_receipt`, after the rename loop ~338)
- Test: `apply.rs` `mod tests`, `crates/gently-cli/tests/hook.rs:514`, `crates/gently-cli/src/query_client.rs` `documented_reason_enums_lengths_and_refs_remain_public_metadata` (~1194)

- [ ] **Step 1: Failing tests in `apply.rs`**

```rust
#[test]
fn turn_members_carry_turn_id_and_turn_spans_carry_ordinal() {
    let s = store();
    let h = ClaudeAdapter;
    let prompt = apply(&s, &h.parse(&json!({"hook_event_name":"UserPromptSubmit","session_id":"s","prompt_id":"p1"})).unwrap(), 100).unwrap();
    let turn = prompt.iter().find(|x| x.name == "turn:1").unwrap();
    assert!(turn.attributes.contains(&("gently.turn_id".into(), "p1".into())));
    assert!(turn.attributes.contains(&("gently.turn_ordinal".into(), "1".into())));
    let pre = apply(&s, &h.parse(&json!({"hook_event_name":"PreToolUse","session_id":"s","prompt_id":"p1","tool_name":"Bash","tool_use_id":"t1"})).unwrap(), 200).unwrap();
    let tool = pre.iter().find(|x| x.name == "Bash").unwrap();
    assert!(tool.attributes.contains(&("gently.turn_id".into(), "p1".into())));
    assert!(!tool.attributes.iter().any(|(k, _)| k == "gently.turn_ordinal"));
    let second = apply(&s, &h.parse(&json!({"hook_event_name":"UserPromptSubmit","session_id":"s","prompt_id":"p2"})).unwrap(), 300).unwrap();
    assert!(second.iter().any(|x| x.attributes.contains(&("gently.turn_ordinal".into(), "2".into()))));
}
#[test]
fn session_and_context_spans_are_not_stamped_with_a_turn() {
    let s = store();
    let h = ClaudeAdapter;
    for ev in ["SessionStart", "Notification"] {
        let out = apply(&s, &h.parse(&json!({"hook_event_name":ev,"session_id":"s","prompt_id":"p1"})).unwrap(), 100).unwrap();
        assert!(out.iter().all(|x| !x.attributes.iter().any(|(k, _)| k == "gently.turn_id")), "{ev}");
    }
}
#[test]
fn counter_turns_carry_ordinal_without_turn_id() {
    let s = store();
    let out = apply(&s, &ClaudeAdapter.parse(&json!({"hook_event_name":"UserPromptSubmit","session_id":"s"})).unwrap(), 100).unwrap();
    let turn = out.iter().find(|x| x.name == "turn:1").unwrap();
    assert!(turn.attributes.contains(&("gently.turn_ordinal".into(), "1".into())));
    assert!(!turn.attributes.iter().any(|(k, _)| k == "gently.turn_id"));
}
```
Use the existing test helpers in that module (`store()`, adapter names) as they are actually named. Extend `codex_tool_in_auto_turn_without_prompt_synthesizes_turn_span`, `codex_turns_keyed_by_turn_id_survive_out_of_order_stop`, `child_turns_and_same_id_tools_are_isolated_from_root` with the attribute assertions listed in the design, and add `"prompt_id":"p"` to all events in `paired_tool_span_has_unique_attribute_keys`.

- [ ] **Step 2: Run** `cargo test --offline -p gently-harness`, expect failures.

- [ ] **Step 3: Implement**

```rust
// apply.rs, replacing resolve_turn
struct TurnRef { key: String, name: String, ordinal: u64, first_sight: bool }

fn resolve_turn(store: &Store, session: &str, turn_id: Option<&str>, opening: bool)
    -> Result<TurnRef, gently_store::StoreError> {
    let (ordinal, first_sight, key) = match turn_id {
        Some(tid) => { let (o, f) = store.turn_ordinal(session, tid)?; (o, f, format!("turn:{tid}")) }
        None => {
            let (n, f) = if opening { (store.next_turn_index(session)?, false) } else { store.observe_current_turn(session)? };
            (n, f, turn_key(n))
        }
    };
    Ok(TurnRef { key, name: turn_key(ordinal), ordinal, first_sight })
}

fn turn_attrs(turn_id: Option<&str>, ordinal: Option<u64>) -> Attrs {
    let mut attrs = Attrs::new();
    if let Some(tid) = turn_id { attrs.push(("gently.turn_id".into(), tid.into())); }
    if let Some(o) = ordinal { attrs.push(("gently.turn_ordinal".into(), o.to_string())); }
    attrs
}
```
- Change `ensure_turn_span` to take `turn: &TurnRef` instead of key/name/first_sight and merge `turn_attrs(None, Some(turn.ordinal))` into its `TurnInferred` attrs. Update the seven call sites.
- `OpenTurn`/`CloseTurn`: pass `&merge_attrs(attrs.clone(), &turn_attrs(None, Some(turn.ordinal)))`.
- Stamp loop around the `match op` in `apply()`:
```rust
let turn_stamp = turn_attrs(parsed.turn_id.as_deref(), None);
for op in &parsed.ops {
    let before = emitted.len();
    match op { /* unchanged arms */ }
    if op.belongs_to_turn() {
        for span in &mut emitted[before..] {
            span.attributes = merge_attrs(std::mem::take(&mut span.attributes), &turn_stamp);
        }
    }
}
```
- `lib.rs`: `pub fn belongs_to_turn(&self) -> bool { !matches!(self, Self::OpenSession { .. } | Self::CloseSession { .. } | Self::MarkContext { .. }) }`.
- `cmd_hook.rs` `hook_receipt`, after the rename loop: `if let Some(tid) = parsed.turn_id.as_deref() { attrs.push(("gently.turn_id".into(), tid.into())); }`.
- Fix the stale comment above `resolve_turn` (Claude now takes the id path whenever `prompt_id` is present).

- [ ] **Step 4: Run harness tests and `tests/hook.rs`, pass**
- [ ] **Step 5: Docs** `docs/reference/otel-format.md` span attribute list (~83-125): `gently.turn_id` on every turn member, `gently.turn_ordinal` on turn spans; counter turns (Claude < 2.1.196) carry only the ordinal.
- [ ] **Step 6: Commit** `feat(capture): stamp turn members with gently.turn_id and turn spans with their ordinal`

### Task K2: Client types, filters, and `RawMode`

**Files:** `crates/gently-cli/src/query_client.rs:16-26, 29-62, 103-108, 124-148, 248-281`; struct literals at `src/local_raw.rs:505` and `src/waterfall.rs:290`.

- [ ] **Step 1: Add types**

```rust
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RawMode { #[default] Metadata, Resolve }

// TraceSummary: #[serde(default)] pub turn_count: Option<i64>,
// SpanRow (after tool_use_id): #[serde(default)] pub turn_id: Option<String>,
// SpanFilters: pub turn_id: Option<String>,

#[derive(Clone, Debug, Default)]
pub struct TurnFilters { pub since: Option<String>, pub until: Option<String>, pub limit: Option<u32>, pub order: Option<String> }
#[derive(Clone, Debug, Default)]
pub struct StatsFilters { pub trace_id: Option<String>, pub turn_id: Option<String> }

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TurnSummary {
    pub turn_id: String,
    #[serde(default)] pub turn_span_id: Option<String>,
    #[serde(default)] pub name: Option<String>,
    #[serde(default)] pub parent_span_id: Option<String>,
    #[serde(default)] pub ordinal: Option<i64>,
    #[serde(default)] pub start: Option<String>,
    #[serde(default)] pub end: Option<String>,
    pub span_count: i64,
    #[serde(default)] pub tool_count: Option<i64>,
    #[serde(default)] pub error_count: Option<i64>,
    #[serde(default)] pub prompt_bytes: Option<i64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TracePage { pub rows: Vec<SpanRow>, pub next_cursor: Option<String>, pub complete: bool }
```
New `QueryFailure` variants:
- `RawNotEnabled`: `"raw values were requested but this reader is not enabled for raw resolution; run gently init --resolve-raw-values and configure a reader identity"`
- `TurnsUnsupported`: `"collector returned rows outside the requested turn; it predates turn-scoped reads, upgrade the collector"`
Reword `TraceRawBudget` to `"trace exceeds the 8 MiB raw-resolution budget; read it without raw values (omit raw=1 / --raw) or one turn at a time (list_turns, get_turn)"` and `TraceTooLarge` to mention `get_turn`, `gently trace --turn`, and cursor pages.

- [ ] **Step 2: `spans()` adds `turn_id` param after `trace_id`; `stats(&StatsFilters)` builds `op=stats[&trace_id][&turn_id]`; `turns(trace_id, &TurnFilters)` builds `op=turns&trace_id[&since][&until][&limit][&order]`.** Update `local_raw.rs`/`waterfall.rs` literals with `turn_id: None`. Update callers of `stats()` to pass `&StatsFilters::default()`.
- [ ] **Step 3: Extend `documented_reason_enums_lengths_and_refs_remain_public_metadata` with `gently.turn_id` and `gently.turn_ordinal` rows; add to `fixed_tool_failures_do_not_echo_error_chains` (cmd_mcp.rs ~725) and `trace_assembly_limits_reach_the_client_by_name` (~899) the two new variants.**
- [ ] **Step 4: `cargo test --offline -p gently-cli --bin gently`, pass**
- [ ] **Step 5: Commit** `feat(cli): turn fields, filters and RawMode types`

### Task K3: Broker allowlist

**Files:** `crates/gently-cli/src/query_broker.rs:274-303`; `relay_tests`; `tests/query_broker.rs`.

- [ ] **Step 1: Failing unit test**
```rust
#[test]
fn turn_queries_are_read_only_and_turn_id_is_an_accepted_parameter() {
    let p = |v: &[(&str, &str)]| v.iter().map(|(k, x)| (k.to_string(), x.to_string())).collect::<Vec<_>>();
    assert!(validate_read_query(&p(&[("op","turns"),("trace_id","t"),("turn_id","x"),("limit","5")])).is_ok());
    assert!(validate_read_query(&p(&[("op","turns"),("tenant_id","other")])).unwrap_err().to_string().contains("unsupported query parameter"));
    assert!(validate_read_query(&p(&[("op","write")])).unwrap_err().to_string().contains("not read-only"));
}
```
- [ ] **Step 2: Implement** `fn validate_read_query(params: &[(String, String)]) -> Result<()>` extracted from `forward()`, with `"traces" | "trace" | "turns" | "spans" | "stats"` and `"turn_id"` added to the param list.
- [ ] **Step 3: Integration test** `tokenless_turn_listing_relays_through_the_unlocked_watcher` (copy the pattern at `tests/query_broker.rs:106-210`; fake collector asserts `GET /v1/query?tenant_id=personal&op=turns&trace_id=t`, replies `[]`; run `gently turns t --json` → `[]`). Runs outside the sandbox.
- [ ] **Step 4: Commit** `feat(broker): allow op=turns and turn_id`

### Task K4: Per-call `RawMode` and public trace pages

**Files:** `crates/gently-cli/src/query_client.rs:455-530, 576-588`; `raw_guard_tests`; `tests/trace_pages.rs`; minimal caller updates in `cmd_query.rs` and `cmd_mcp.rs` (pass `RawMode::Metadata` for now).

Rule: config `resolve_raw_values` is the permission, `RawMode` is the request, default `Metadata` everywhere. Requesting `Resolve` without permission fails with `RawNotEnabled` before any fetch. `whoami` and `span_attr_keys` therefore never decrypt.

- [ ] **Step 1: Failing unit tests**
```rust
#[test] fn scoped_page_requests_have_no_legacy_equivalent() {
    assert!(PageRequest { trace_id: "t", turn_id: None, cursor: None, limit: None }.has_legacy_equivalent());
    assert!(!PageRequest { trace_id: "t", turn_id: Some("x"), cursor: None, limit: None }.has_legacy_equivalent());
    assert!(!PageRequest { trace_id: "t", turn_id: None, cursor: None, limit: Some(10) }.has_legacy_equivalent());
    assert!(!PageRequest { trace_id: "t", turn_id: None, cursor: Some("c"), limit: None }.has_legacy_equivalent());
}
#[test] fn assembly_rejects_rows_outside_the_requested_turn() { /* TraceAssembly scoped to "t1": a row with turn_id None → TurnsUnsupported; Some("t2") → TurnsUnsupported */ }
#[test] fn raw_request_without_permission_is_refused_before_any_fetch() {
    let c = client(); // resolve_raw_values: false
    assert!(c.check_raw(RawMode::Resolve).unwrap_err().to_string().contains("not enabled for raw resolution"));
    assert!(c.check_raw(RawMode::Metadata).is_ok());
}
#[test] fn page_limit_is_validated_locally() { /* fetch_trace_page with limit 0 and 101 errors "between 1 and 100" without I/O (fixture URL is .invalid) */ }
#[test] fn single_page_shape_is_validated_like_assembly() { /* TracePage{complete:true,next_cursor:Some} .next() → "inconsistent trace pagination response" */ }
```
Extend `raw_resolution_bounds_trace_assembly_at_its_own_budget` so the budget is keyed on `RawMode::Resolve`, not the config flag.

- [ ] **Step 2: Implement**

```rust
#[derive(Clone, Copy, Debug)]
struct PageRequest<'a> { trace_id: &'a str, turn_id: Option<&'a str>, cursor: Option<&'a str>, limit: Option<u32> }
impl PageRequest<'_> {
    fn has_legacy_equivalent(&self) -> bool { self.cursor.is_none() && self.turn_id.is_none() && self.limit.is_none() }
}
pub const MAX_PAGE_LIMIT: u32 = 100;

impl TracePage {
    fn next(&self) -> Result<TraceNext> { /* the shape match moved out of TraceAssembly::accept */ }
}

impl QueryClient {
    fn check_raw(&self, raw: RawMode) -> Result<()> {
        anyhow::ensure!(raw == RawMode::Metadata || self.resolve_raw_values, QueryFailure::RawNotEnabled);
        Ok(())
    }
    fn trace_assembly<'a>(&self, trace_id: &'a str, turn_id: Option<&'a str>, raw: RawMode) -> TraceAssembly<'a> { /* 8 MiB only when raw == Resolve */ }

    async fn fetch_trace_page(&self, req: PageRequest<'_>) -> Result<TracePage> {
        anyhow::ensure!(req.limit.map_or(true, |l| (1..=MAX_PAGE_LIMIT).contains(&l)), "page limit must be between 1 and {MAX_PAGE_LIMIT}");
        // params: op=trace, trace_id, page=1 [, turn_id] [, cursor] [, limit]  (order matters for request-line tests)
        // on UnsupportedQueryParameter: legacy fallback only if req.has_legacy_equivalent(); else
        //   Err(e).context("the local query watcher predates turn-scoped and bounded trace pages; restart gently export --watch --serve-queries after upgrading")
        // TraceResponse::Legacy accepted only when has_legacy_equivalent()
        // if let Some(tid) = req.turn_id { ensure!(page.rows.iter().all(|r| r.turn_id.as_deref() == Some(tid)), QueryFailure::TurnsUnsupported) }
    }

    async fn assemble(&self, trace_id: &str, turn_id: Option<&str>, raw: RawMode) -> Result<Vec<SpanRow>> {
        self.check_raw(raw)?;
        /* existing 3-attempt TraceChanged loop over read_trace(trace_id, turn_id, raw) */
        self.resolve_raw_values(&mut rows, raw).await?;
        Ok(rows)
    }
    pub async fn trace(&self, trace_id: &str, raw: RawMode) -> Result<Vec<SpanRow>> { self.assemble(trace_id, None, raw).await }
    pub async fn turn(&self, trace_id: &str, turn_id: &str, raw: RawMode) -> Result<Vec<SpanRow>> { self.assemble(trace_id, Some(turn_id), raw).await }
    pub async fn trace_page(&self, trace_id: &str, turn_id: Option<&str>, cursor: Option<&str>, limit: Option<u32>, raw: RawMode) -> Result<TracePage> {
        self.check_raw(raw)?;
        let mut page = self.fetch_trace_page(PageRequest { trace_id, turn_id, cursor, limit }).await?;
        page.next()?;
        anyhow::ensure!(page.rows.iter().all(|r| r.trace_id == trace_id), "collector returned a different trace");
        self.resolve_raw_values(&mut page.rows, raw).await?;
        Ok(page)
    }
    pub async fn spans(&self, f: &SpanFilters, raw: RawMode) -> Result<Vec<SpanRow>> { /* check_raw, query, resolve by raw */ }
    async fn resolve_raw_values(&self, rows: &mut [SpanRow], raw: RawMode) -> Result<()> {
        if raw == RawMode::Metadata { return Ok(()); }
        /* unchanged */
    }
}
```
`TracePage` becomes the public struct from K2; delete the private one. `whoami` and `span_attr_keys` call `spans(.., RawMode::Metadata)`.

- [ ] **Step 3: Integration tests in `tests/trace_pages.rs`** (generalise `trace_with` into `run_with(args, responses)`; add `turn_row(id, turn)`):
  - `turn_scoped_read_sends_turn_id_and_never_a_limit`: `trace synthetic --turn t1 --json` → request contains `op=trace&trace_id=synthetic&page=1&turn_id=t1`, no `limit=`.
  - `turn_scoped_read_rejects_rows_the_collector_did_not_scope`: rows without `turn_id` → "predates turn-scoped reads", exactly 1 request.
  - `single_page_read_sends_cursor_and_limit_and_prints_the_envelope`: `--cursor c1 --page-limit 5 --json` → `page=1&cursor=c1&limit=5`; stdout has `rows`, `next_cursor`, `complete`; 1 request.
  - `single_page_read_does_not_retry_on_trace_changed`: 409 → failure, 1 request.
  - `raw_flag_without_permission_fails_before_querying`: `--raw` without the env var → stderr "not enabled for raw resolution", 0 requests.
  - Extend `old_watcher_parameter_rejection_retries_legacy_once_without_retrying_other_failures`: `--turn t1` + "unsupported query parameter" → no legacy retry, 1 broker request.
  (These CLI flags land in K7; write the tests now behind the K7 flag names and keep them `#[ignore]` until K7, or land K4 and K7 together. Preferred: land K4 with unit tests only, add these in K7.)
- [ ] **Step 4: Run, pass; commit** `feat(cli): per-call raw mode and public trace pages`

### Task K5: Turns API wiring in the client

Covered by K2 (`turns()`); verify with a unit test that the param list is `op=turns&trace_id=...` in order and that `TurnSummary` deserializes the collector row including `prompt_bytes`. Commit with K2 if trivial.

### Task K6: MCP tools

**Files:** `crates/gently-cli/src/cmd_mcp.rs:411-482, 501-554, 585-673`; `schema_tests`; `tests/mcp.rs`; `docs/guides/querying-and-mcp.md`.

- [ ] **Step 1: Failing tests**
  - `tests/mcp.rs::mcp_initialize_and_tools_list`: names include `get_trace_page`, `list_turns`, `get_turn`; `get_turn.required == ["trace_id","turn_id"]`; `search_spans` has `turn_id` and `raw`.
  - `tests/mcp.rs::negotiation_ping_protocol_errors_and_tool_execution_errors`: `get_turn` without `turn_id` → `-32602`; `get_trace` with `raw: 1` and no `GENTLY_RESOLVE_RAW_VALUES` → `isError: true` with "not enabled for raw resolution".
  - unit `raw_argument_defaults_to_metadata`; `response_fields_cover_every_tool_except_response_fields_itself` (every spec name is a key of `response_fields()` and in its enum); extend `shipped_schemas_use_supported_types_and_enforce_their_own_bounds` with `raw: 2` rejected, `get_trace_page` with `turn_id` → "Unknown tool argument", `get_turn limit: 101` rejected.

- [ ] **Step 2: Implement specs** (all `raw` arguments are `integer` 0/1 because the validator supports only string/integer):

```json
{"name":"get_trace","description":"Get all spans for a trace id (for tree reconstruction). Large sessions: use list_turns then get_turn instead. raw=1 decrypts raw values when this reader is enabled for them (default metadata only). Results over 8 MiB of text are refused; use jq to select fields.",
 "inputSchema":{"type":"object","additionalProperties":false,"required":["trace_id"],"properties":{"trace_id":{"type":"string"},"raw":{"type":"integer","minimum":0,"maximum":1,"description":"1 to decrypt raw prompt/tool values (reader must be enabled); default 0"},"jq":{"type":"string","description":"local jq filter applied to this tool's JSON result before returning"}}}}
{"name":"get_trace_page","description":"One bounded page (1-100 rows) of a trace, oldest first. Returns {rows, next_cursor, complete}; pass next_cursor back until complete is true. A 'trace changed' error means restart without a cursor.",
 "inputSchema":{"type":"object","additionalProperties":false,"required":["trace_id"],"properties":{"trace_id":{"type":"string"},"cursor":{"type":"string","description":"next_cursor from the previous page"},"limit":{"type":"integer","minimum":1,"maximum":100,"description":"rows per page (default 100)"},"raw":{"type":"integer","minimum":0,"maximum":1,"description":"1 to decrypt raw values; default 0"},"jq":{"type":"string","description":"local jq filter applied to this tool's JSON result before returning"}}}}
{"name":"list_turns","description":"List the turns (user prompts) of one trace with span/tool/error counts and bounds, oldest first by default. Use get_turn with a turn_id to read one turn.",
 "inputSchema":{"type":"object","additionalProperties":false,"required":["trace_id"],"properties":{"trace_id":{"type":"string"},"since":{"type":"string","description":"minimum turn start_unix_nano (decimal nanoseconds)"},"until":{"type":"string","description":"maximum turn start_unix_nano (decimal nanoseconds)"},"limit":{"type":"integer","minimum":1,"maximum":1000,"description":"max turns"},"order":{"type":"string","enum":["start_asc","start_desc"],"description":"sort order"},"jq":{"type":"string","description":"local jq filter applied to this tool's JSON result before returning"}}}}
{"name":"get_turn","description":"Spans of one turn (its turn span, tools, marks, subagents and hook receipts) as a bounded page: {rows, next_cursor, complete}. Most turns fit in one page; pass next_cursor back while complete is false.",
 "inputSchema":{"type":"object","additionalProperties":false,"required":["trace_id","turn_id"],"properties":{"trace_id":{"type":"string"},"turn_id":{"type":"string","description":"turn_id from list_turns (the harness prompt/turn id)"},"cursor":{"type":"string"},"limit":{"type":"integer","minimum":1,"maximum":100},"raw":{"type":"integer","minimum":0,"maximum":1,"description":"1 to decrypt raw values; default 0"},"jq":{"type":"string","description":"local jq filter applied to this tool's JSON result before returning"}}}}
```
`search_spans` and `span_attr_keys` gain `turn_id`; `search_spans` gains `raw`; `trace_stats` gains `trace_id`, `turn_id`. `response_fields` enum gains the three names; entries: `get_trace`/`search_spans` append `turn_id`, `effective_start_unix_nano`, `effective_end_unix_nano`; `list_traces`/`sessions` append `turn_count`; `get_trace_page`/`get_turn` fields `["rows","next_cursor","complete"]`; `list_turns` lists the eleven turn fields.

- [ ] **Step 3: Dispatch**
```rust
fn raw_arg(args: &Value) -> RawMode { if args.get("raw").and_then(Value::as_f64) == Some(1.0) { RawMode::Resolve } else { RawMode::Metadata } }
fn limit_arg(args: &Value) -> Option<u32> { args.get("limit").and_then(Value::as_f64).map(|v| v as u32) }
fn span_filters(args: &Value) -> SpanFilters { /* the 11 existing fields + turn_id; replaces the two copies at 439-451 / 457-469 */ }

"get_trace" => to_value(rt.block_on(client.trace(&trace_id, raw_arg(&args)))?)?,
"get_trace_page" | "get_turn" => {
    let page = rt.block_on(client.trace_page(&trace_id, str_arg(&args, "turn_id").as_deref(), str_arg(&args, "cursor").as_deref(), limit_arg(&args), raw_arg(&args)))?;
    to_value(page)?
}
"list_turns" => to_value(rt.block_on(client.turns(&trace_id, &TurnFilters { since: str_arg(&args,"since"), until: str_arg(&args,"until"), limit: limit_arg(&args), order: str_arg(&args,"order") }))?)?,
"search_spans" => to_value(rt.block_on(client.spans(&span_filters(&args), raw_arg(&args)))?)?,
"trace_stats" => to_value(rt.block_on(client.stats(&StatsFilters { trace_id: str_arg(&args,"trace_id"), turn_id: str_arg(&args,"turn_id") }))?)?,
"span_attr_keys" => { let rows = rt.block_on(client.spans(&span_filters(&args), RawMode::Metadata))?; span_attr_keys(&rows) }
```
Append "… or read one turn with get_turn" to `ToolFailure::ResultTooLarge`.

- [ ] **Step 4: Docs** `docs/guides/querying-and-mcp.md`: tool table rows for the three tools; "Raw values" section rewritten as permission (init flag) versus request (`raw: 1`); a "Read a long session turn by turn" recipe (`list_traces` → `list_turns` → `get_turn`).
- [ ] **Step 5: Run `--bin gently` and `--test mcp`, pass; commit** `feat(mcp): list_turns, get_turn, get_trace_page and per-call raw`

### Task K7: CLI commands, flag help, tree ergonomics

**Files:** `crates/gently-cli/src/main.rs:152-219, 288-352`; `src/cmd_query.rs`; `tests/trace_pages.rs`; `docs/reference/cli.md`.

- [ ] **Step 1: Failing tests** (the `tests/trace_pages.rs` list from K4 Step 3, plus):
  - `ordinal_turn_selector_resolves_through_the_turns_op`: `trace synthetic --turn 2 --json`; responses: `op=turns` → `[{"turn_id":"a","ordinal":1,"span_count":1},{"turn_id":"b","ordinal":2,"span_count":1}]`, then a page; assert request 0 starts `GET /v1/query?tenant_id=personal&op=turns&trace_id=synthetic` and request 1 contains `turn_id=b`.
  - `turns_command_lists_turns_as_a_table_and_json`: table header contains `ordinal`, `turn_id`; `--json --limit 5 --order start_asc` → `op=turns&trace_id=synthetic&limit=5&order=start_asc`.
  - `stats_scoped_to_a_trace_and_turn` → `op=stats&trace_id=synthetic&turn_id=t1`; `spans_filtered_by_turn_id` → `op=spans&turn_id=t1`.
  - unit tests in `cmd_query.rs` `mod tree_tests`: `tree_rows_show_span_prefix_and_offset_from_the_earliest_start`, `tree_tolerates_unparsable_timestamps`, `select_turn_maps_ordinals_and_passes_ids_through`, `select_turn_reports_a_missing_ordinal`, `turns_table_has_the_documented_columns_and_dashes_for_missing_bounds`.
  - `tests/waterfall.rs:107` must keep asserting the exact line `op=trace&trace_id=trace&page=1 ` (no limit sent on assembled reads).

- [ ] **Step 2: Command enum** (every flag gets a doc comment; `kind` codes from `gently_core::SpanKind::as_otlp`: 1 internal, 3 client):

```rust
/// List the turns (user prompts) of one trace with span, tool and error counts.
Turns {
    /// Trace id from `gently traces`.
    trace_id: String,
    /// Earliest turn start, as a decimal Unix timestamp in nanoseconds.
    #[arg(long)] since: Option<String>,
    /// Latest turn start, as a decimal Unix timestamp in nanoseconds.
    #[arg(long)] until: Option<String>,
    /// Maximum number of turns to return.
    #[arg(long)] limit: Option<u32>,
    /// Sort order: start_asc (default) or start_desc.
    #[arg(long)] order: Option<String>,
    /// Print the collector rows as JSON instead of a table.
    #[arg(long)] json: bool,
},
/// Show one trace, or one turn of it, as a span tree, JSON, or a timing waterfall.
Trace {
    /// Trace id from `gently traces`.
    trace_id: String,
    /// Read one turn only: its ordinal from `gently turns` (e.g. `3`) or its turn id.
    #[arg(long)] turn: Option<String>,
    /// Read a single page starting at this cursor (a previous page's next_cursor). Requires --json.
    #[arg(long, requires = "json", conflicts_with = "waterfall")] cursor: Option<String>,
    /// Read a single page of at most N rows (1..=100) and print {rows,next_cursor,complete}. Requires --json.
    #[arg(long, requires = "json", conflicts_with = "waterfall", value_parser = clap::value_parser!(u32).range(1..=100))] page_limit: Option<u32>,
    /// Decrypt raw prompt/tool values into attrs_json (requires an enabled reader).
    #[arg(long)] raw: bool,
    /// Print the span rows as JSON instead of a tree.
    #[arg(long, conflicts_with = "waterfall")] json: bool,
    /// Render a timing waterfall and trace integrity checks.
    #[arg(long)] waterfall: bool,
},
```
`Traces` flags: `--limit` max rows; `--harness` `claude-code`/`codex`; `--session-id` exact; `--since`/`--until` decimal Unix nanoseconds; `--order` `start_desc` (default), `start_asc`, `last_activity`, `last_activity_desc`, `last_activity_asc`. `Spans` gains `--turn-id`, `--raw`, and docs: `--status` 0 unset/1 ok/2 error; `--kind` 1 internal (session/turn/agent), 3 client (tool); `--order` `start_desc`/`start_asc`. `Stats` gains `--trace-id` and `--turn-id` (`requires = "trace_id"`).

- [ ] **Step 3: `cmd_query.rs`**

```rust
pub struct TraceRequest { pub trace_id: String, pub turn: Option<String>, pub cursor: Option<String>, pub page_limit: Option<u32>, pub raw: RawMode }

pub fn trace(req: TraceRequest, fmt: TraceFormat) -> Result<()> {
    let cfg = Config::load()?; let client = QueryClient::new(&cfg)?; let rt = runtime()?;
    let turn_id = match &req.turn { Some(sel) => Some(rt.block_on(resolve_turn_id(&client, &req.trace_id, sel))?), None => None };
    if req.cursor.is_some() || req.page_limit.is_some() {
        let page = rt.block_on(client.trace_page(&req.trace_id, turn_id.as_deref(), req.cursor.as_deref(), req.page_limit, req.raw))?;
        println!("{}", serde_json::to_string_pretty(&page)?);
        return Ok(());
    }
    let rows = match &turn_id {
        Some(tid) => rt.block_on(client.turn(&req.trace_id, tid, req.raw))?,
        None => rt.block_on(client.trace(&req.trace_id, req.raw))?,
    };
    match fmt {
        TraceFormat::Json => println!("{}", serde_json::to_string_pretty(&rows)?),
        TraceFormat::Tree => print!("{}", render_tree(&rows)),
        TraceFormat::Waterfall => print!("{}", crate::waterfall::render(&rows)?),
    }
    Ok(())
}

/// A decimal selector is an ordinal (harness ids are never purely numeric).
async fn resolve_turn_id(client: &QueryClient, trace_id: &str, selector: &str) -> Result<String> {
    if selector.parse::<u64>().is_err() { return Ok(selector.to_string()); }
    select_turn(selector, &client.turns(trace_id, &TurnFilters::default()).await?)
}
fn select_turn(selector: &str, turns: &[TurnSummary]) -> Result<String> {
    let Ok(ordinal) = selector.parse::<i64>() else { return Ok(selector.into()) };
    // Ordinals repeat across subagent scopes; take the first match in collector order
    // (start ascending). `--turn <turn_id>` is the unambiguous form.
    turns.iter().find(|t| t.ordinal == Some(ordinal)).map(|t| t.turn_id.clone())
        .with_context(|| format!("trace has no turn with ordinal {ordinal}; run gently turns <trace_id>"))
}
```
`turns(trace_id, filters, fmt)` renders header `["ordinal","turn_id","start","duration","spans","tools","errors"]` via `render_turns(&[TurnSummary]) -> Table`; `duration` from a shared `duration_label(start, end)` (refactor `span_duration_ms`); `-` for missing bounds. `traces` table gains a `turns` column after `spans`. `render_tree(rows) -> String` replaces `print_tree`: origin = min parsable start; each line `{indent}{span_id[..8]} +{offset:>9} {name} [{status}] {duration}{ (tool)}` with offset `{:.1}ms` from origin or `-`.

- [ ] **Step 4: Docs** `docs/reference/cli.md`: `gently turns` section; `gently trace` flags; `gently spans --turn-id/--raw`; `gently stats` scope; traces `turns` column; note that `--turn <turn_id>` is the unambiguous form.
- [ ] **Step 5: Run `--bin gently`, `--test trace_pages` (outside sandbox), `--test waterfall`; pass; commit** `feat(cli): gently turns, trace --turn, paging and raw flags, flag help`

### Task K8: Compatibility docs

**Files:** `docs/reference/compatibility.md`, `docs/guides/querying-and-mcp.md`.

- [ ] Add the matrix: new client + old collector (`op=turns` 404; `turn_id` page rejected by `TurnsUnsupported`; `spans`/`stats` `turn_id` silently unscoped on an old collector, so check `turn_count` presence in `traces` first); new client + old broker (scoped reads fail with the restart hint); old client + new collector (extra fields ignored); counter turns (Claude < 2.1.196) have no `turn_id`.
- [ ] Release note: MCP registrations with `GENTLY_RESOLVE_RAW_VALUES=1` now return metadata unless the call passes `raw: 1`.
- [ ] Commit `docs: turn-by-turn reading and compatibility matrix`

---

## Part B (optional, after C1): recover historical Codex turn spans

**Files:** Create `crates/gently-cli/examples/backfill_codex_turns.rs` (rusqlite and blake3 are workspace deps; `gently_core::SpanId::derive` is public).

Codex turn spans and their tools written before K1 carry no turn attribute, so C1 leaves them NULL. Their ids are deterministic: `SpanId::derive(session_id, "turn:{turn_id}")`. For every distinct `(session_id, turn_id)` among tagged `hook:*` receipts in a Codex trace, compute the id and tag the matching `turn:N` row, then re-run backfill step (c) for its children. Subagent turns use an agent scope string instead of the session id and are not recovered.

- [ ] Example reads the D1 file path from argv (`worker/.wrangler/state/v3/d1/miniflare-D1DatabaseObject/<hash>.sqlite`), requires the collector to be stopped (SQLite lock), runs in one transaction, prints counts, never deletes rows.
- [ ] Test: unit test on a temp SQLite with the C1 fixture rows in Codex shape (turn span untagged, receipt with `gently.hook.turn_id`), asserting the turn span and its child get tagged.
- [ ] Run once against the local store; verify with `gently turns <codex trace>` that `turn_span_id` is populated.

---

## Verification (end to end)

1. Build and install the CLI; restart the collector (`scripts/collector-local` via the user's secrets wrapper) so `apply_schema` runs migration 0002. Confirm in `wrangler d1 migrations list` or by `SELECT name FROM sqlite_master WHERE name='idx_spans_trace_turn_position'`.
2. `gently traces --limit 5` shows a `turns` column.
3. `gently turns <largest trace>` lists ~344 rows with ordinals, spans, tools, errors; `--order start_desc --limit 3` works.
4. `gently trace <largest trace> --turn 200` returns a few hundred rows as a tree with span-id prefixes and offsets; `--waterfall` renders; `--turn <turn_id>` gives the same rows.
5. `gently trace <largest trace> --page-limit 50 --json --cursor <next_cursor>` pages; a scoped cursor reused unscoped fails with 400 text.
6. `gently spans --turn-id <id> --limit 5`, `gently stats --trace-id <t> --turn-id <id>` scope correctly.
7. MCP: `list_turns`, `get_turn` (first page `complete: true` for a normal turn), `get_trace_page` cursor loop, `search_spans` with `raw: 1` shows decrypted `gently.tool_input` while `raw` omitted does not; `get_trace` on the 127k trace still fails but the message now names `get_turn`.
8. New hook events show `gently.turn_id` via `span_attr_keys`; `hook:PreToolUse` rows carry both `gently.turn_id` and `gently.hook.prompt_id`.
9. Worker: `npm test`, `npm run typecheck`. Rust: full `cargo test` outside the sandbox (port-binding tests).

## Known gaps (deliberate)

- Resource JSON is still inlined per row in responses; deduplicating it is a separate page-envelope change (~16% of page bytes).
- `op=stats`/`op=spans` with `turn_id` against an old collector are silently unscoped.
- Turn-scoped pages share the trace-wide generation, so a live session can 409 a read of an old turn; retry.
- `--turn <ordinal>` picks the first match when ordinals repeat across subagent scopes.
