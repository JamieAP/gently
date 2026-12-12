import { env, SELF } from "cloudflare:test";
import { describe, it, expect, beforeEach } from "vitest";
import { parseUsageQuery, usageSql } from "../src/usage";
import { applyMigration, sqlStatements } from "./schema";
import checkSql from "../sql/usage-calls-check.sql?raw";
import rebuildSql from "../sql/usage-calls-rebuild.sql?raw";
import { resetDatabase } from "./reset";

// Every value below is invented: sessions, paths, models and token counts.
const BEARER = "Bearer test-token-secret";
const OTHER_BEARER = "Bearer other-tenant-token";
const DAY = 86_400_000_000_000n;
// 2026-11-02 00:00:00 UTC, a Monday.
const MONDAY = 1_793_577_600_000_000_000n;
const at = (days: number, seconds = 0) => String(MONDAY + BigInt(days) * DAY + BigInt(seconds) * 1_000_000_000n);

type Attrs = Record<string, string | number>;
interface Call { span: string; start: string; attrs: Attrs; turn?: string; parent?: string; status?: number }
interface Session { trace: string; session: string; harness: "claude-code" | "codex"; cwd: string; calls: Call[] }

function otlp(s: Session) {
  const kv = (attrs: Attrs) => Object.entries(attrs).map(([key, value]) => ({ key, value: { stringValue: String(value) } }));
  return {
    resourceSpans: [{
      resource: { attributes: kv({ "service.name": "gently", "gently.session_id": s.session, "gently.harness": s.harness, "gently.cwd": s.cwd }) },
      scopeSpans: [{ spans: s.calls.map(c => ({
        traceId: s.trace, spanId: c.span, parentSpanId: c.parent, name: "model_request", kind: 3,
        startTimeUnixNano: c.start, endTimeUnixNano: c.start,
        attributes: kv({ ...c.attrs, ...(c.turn ? { "gently.turn_id": c.turn } : {}) }),
        status: { code: c.status ?? 1 },
      })) }],
    }],
  };
}

async function ingest(s: Session, bearer = BEARER, tenant = "personal") {
  const response = await SELF.fetch(`https://x/v1/traces?tenant_id=${tenant}`, {
    method: "POST", headers: { Authorization: bearer, "Content-Type": "application/json" }, body: JSON.stringify(otlp(s)),
  });
  expect(response.status).toBe(200);
}

async function query(params: Record<string, string>, bearer = BEARER, tenant = "personal") {
  const search = new URLSearchParams({ tenant_id: tenant, ...params });
  return SELF.fetch(`https://x/v1/query?${search}`, { headers: { Authorization: bearer } });
}

async function usage(params: Record<string, string> = {}) {
  const response = await query({ op: "usage", ...params });
  expect(response.status).toBe(200);
  return response.json() as Promise<{ group_by: string[]; groups: Array<Record<string, unknown>>; totals: Record<string, unknown>; truncated: boolean; recorded: boolean }>;
}

// Claude transcript usage: input excludes cache reads and writes.
const claude = (model: string, input: number, read: number, write5m: number, write1h: number, output: number, extra: Attrs = {}): Attrs => ({
  "gently.event": "TranscriptUsage", "gently.model": model, "gently.usage.source": "transcript",
  "gently.usage.input_tokens": input, "gently.usage.cache_read_input_tokens": read,
  "gently.usage.cache_creation_input_tokens": write5m + write1h,
  "gently.usage.cache_creation_5m_input_tokens": write5m, "gently.usage.cache_creation_1h_input_tokens": write1h,
  "gently.usage.output_tokens": output, ...extra,
});
// Codex PostModelRequest usage: input INCLUDES cached and cache-write input.
const codex = (model: string, input: number, cached: number, written: number, output: number, reasoning: number, extra: Attrs = {}): Attrs => ({
  "gently.event": "PostModelRequest", "gently.model": model, "gently.usage.source": "hook",
  "gently.usage.input_tokens": input, "gently.usage.cached_input_tokens": cached,
  "gently.usage.cache_write_input_tokens": written, "gently.usage.output_tokens": output,
  "gently.usage.reasoning_output_tokens": reasoning, "gently.usage.total_tokens": input + output, ...extra,
});

const CLAUDE: Session = {
  trace: "c1000000000000000000000000000001", session: "claude-session-1", harness: "claude-code", cwd: "/work/alpha",
  calls: [
    { span: "c100000000000001", start: at(0, 10), turn: "prompt-1", attrs: claude("model-a", 3, 120_000, 0, 500, 40, { "gently.usage.thinking_tokens": 10 }) },
    { span: "c100000000000002", start: at(0, 20), turn: "prompt-1", attrs: claude("model-a", 5, 230_000, 1_000, 0, 60) },
    { span: "c100000000000003", start: at(1, 30), turn: "prompt-2", attrs: claude("model-b", 7, 20_000, 0, 0, 9, { "gently.agent_id": "agent-x", "gently.agent_type": "Explore" }) },
    { span: "c100000000000004", start: at(1, 40), turn: "prompt-2", attrs: claude("model-b", 1, 600_000, 0, 0, 2, { "gently.agent_id": "agent-y" }) },
  ],
};
const CODEX: Session = {
  trace: "d2000000000000000000000000000002", session: "codex-session-2", harness: "codex", cwd: "/work/beta",
  calls: [
    { span: "d200000000000001", start: at(7, 5), turn: "turn-1", attrs: codex("model-c", 1_200, 1_000, 100, 80, 30) },
    { span: "d200000000000002", start: at(7, 6), turn: "turn-1", attrs: { "gently.event": "PostModelRequest", "gently.model": "model-c", "gently.request_status": "failed" }, status: 2 },
  ],
};

beforeEach(async () => {
  await resetDatabase(env.DB);
  await ingest(CLAUDE);
  await ingest(CODEX);
});

describe("usage_calls projection", () => {
  it("normalises Claude and Codex token types into one shape", async () => {
    const rows = await env.DB.prepare("SELECT * FROM usage_calls ORDER BY span_id").all<Record<string, unknown>>();
    const byId = Object.fromEntries(rows.results.map(r => [r.span_id, r]));
    expect(byId["c100000000000001"]).toMatchObject({
      harness: "claude-code", model: "model-a", cwd: "/work/alpha", session_id: "claude-session-1", turn_id: "prompt-1",
      agent_id: null, source: "transcript", reported: 1, input_tokens: 3, cache_read_tokens: 120_000,
      cache_write_tokens: 500, cache_write_5m_tokens: 0, cache_write_1h_tokens: 500, output_tokens: 40,
      reasoning_tokens: 10, prompt_tokens: 120_503,
    });
    // Codex: uncached input is input minus cached minus cache-write input.
    expect(byId["d200000000000001"]).toMatchObject({
      harness: "codex", model: "model-c", source: "hook", input_tokens: 100, cache_read_tokens: 1_000,
      cache_write_tokens: 100, cache_write_5m_tokens: 0, cache_write_1h_tokens: 0, output_tokens: 80,
      reasoning_tokens: 30, prompt_tokens: 1_200,
    });
    expect(byId["d200000000000002"]).toMatchObject({ reported: 0, status: 2, prompt_tokens: 0 });
    expect(byId["c100000000000003"]).toMatchObject({ agent_id: "agent-x", agent_type: "Explore" });
    expect(rows.results).toHaveLength(6);
  });

  it("normalises Codex input by its source, not by which cache keys it happened to carry", async () => {
    // Codex input includes cache-write input even when no cached_input_tokens
    // key was sent (absent) or it was sent as zero.
    const bare = (extra: Attrs): Attrs => ({ "gently.event": "PostModelRequest", "gently.model": "model-c", "gently.usage.source": "hook",
      "gently.usage.input_tokens": 1_000, "gently.usage.output_tokens": 10, ...extra });
    const { "gently.usage.cached_input_tokens": _cached, ...noCached } = codex("model-c", 1_000, 0, 100, 10, 0);
    await ingest({ ...CODEX, trace: "d3000000000000000000000000000003", session: "codex-session-3", calls: [
      { span: "d300000000000001", start: at(8, 1), attrs: noCached },
      { span: "d300000000000002", start: at(8, 2), attrs: codex("model-c", 1_000, 0, 100, 10, 0) },
      { span: "d300000000000003", start: at(8, 3), attrs: bare({}) },
      { span: "d300000000000004", start: at(8, 4), attrs: bare({ "gently.usage.cached_input_tokens": 300 }) },
      { span: "d300000000000005", start: at(8, 5), attrs: bare({ "gently.usage.cache_write_input_tokens": 5_000 }) },
    ] });
    const rows = await env.DB.prepare("SELECT span_id, input_tokens, cache_read_tokens, cache_write_tokens, prompt_tokens FROM usage_calls WHERE span_id LIKE 'd30%' ORDER BY span_id")
      .all<Record<string, number>>();
    expect(rows.results.map(r => [r.span_id, r.input_tokens, r.cache_read_tokens, r.cache_write_tokens])).toEqual([
      ["d300000000000001", 900, 0, 100],
      ["d300000000000002", 900, 0, 100],
      ["d300000000000003", 1_000, 0, 0],
      ["d300000000000004", 700, 300, 0],
      ["d300000000000005", 0, 0, 5_000],
    ]);
  });

  it("keeps the key-presence convention for spans that carry no usage source", async () => {
    const unsourced = (attrs: Attrs): Attrs => { const { "gently.usage.source": _source, ...rest } = attrs; return rest; };
    await ingest({ ...CODEX, trace: "d4000000000000000000000000000004", session: "codex-session-4", calls: [
      { span: "d400000000000001", start: at(8, 1), attrs: unsourced(codex("model-c", 1_200, 1_000, 100, 80, 30)) },
      { span: "d400000000000002", start: at(8, 2), attrs: unsourced(claude("model-a", 3, 120_000, 0, 500, 40)) },
    ] });
    const rows = await env.DB.prepare("SELECT span_id, input_tokens FROM usage_calls WHERE span_id LIKE 'd40%' ORDER BY span_id").all<Record<string, number>>();
    expect(rows.results.map(r => [r.span_id, r.input_tokens])).toEqual([["d400000000000001", 100], ["d400000000000002", 3]]);
  });

  it("counts a re-reported call once, with its latest report", async () => {
    await ingest(CLAUDE);
    const updated = { ...CLAUDE, calls: [{ ...CLAUDE.calls[0], attrs: claude("model-a", 3, 120_000, 0, 500, 45) }] };
    await ingest(updated);
    await ingest(updated);
    const { totals } = await usage({ group_by: "model" });
    expect(totals).toMatchObject({ calls: 6, output_tokens: 45 + 60 + 9 + 2 + 80 });
    const count = await env.DB.prepare("SELECT COUNT(*) AS n FROM usage_calls WHERE span_id = 'c100000000000001'").first<{ n: number }>();
    expect(count?.n).toBe(1);
  });

  it("stays equal to the projection of stored spans, and follows deletes and renames", async () => {
    const differs = () => env.DB.prepare(`SELECT COUNT(*) AS n FROM (
      SELECT * FROM usage_calls EXCEPT SELECT * FROM usage_projection
      UNION ALL SELECT * FROM usage_projection EXCEPT SELECT * FROM usage_calls)`).first<{ n: number }>();
    expect((await differs())?.n).toBe(0);
    await env.DB.prepare("DELETE FROM spans WHERE span_id = 'c100000000000002'").run();
    await env.DB.prepare("UPDATE spans SET name = 'not_a_request' WHERE span_id = 'c100000000000003'").run();
    expect((await differs())?.n).toBe(0);
    const { totals } = await usage();
    expect(totals.calls).toBe(4);
  });

  it("counts one API response once even when two sessions recorded it under different span ids", async () => {
    // A transcript copied into a forked session repeats the original message
    // ids; whatever the capture-side id scheme, the response counts once.
    const fork: Session = { ...CLAUDE, trace: "f4000000000000000000000000000004", session: "claude-fork-4",
      calls: CLAUDE.calls.slice(0, 2).map((c, i) => ({ ...c, span: `f40000000000000${i + 1}`,
        attrs: { ...c.attrs, "gently.message.id": `msg-${i + 1}` } })) };
    const original: Session = { ...CLAUDE, calls: CLAUDE.calls.map((c, i) =>
      i < 2 ? { ...c, attrs: { ...c.attrs, "gently.message.id": `msg-${i + 1}` } } : c) };
    await ingest(original);
    await ingest(fork);
    const { totals } = await usage();
    expect(totals).toMatchObject({ calls: 6, cache_read_tokens: 971_000 });
    const bySession = await usage({ group_by: "session", order: "key" });
    expect(bySession.groups.map(g => [g.session_id, g.calls])).toEqual([["claude-session-1", 4], ["codex-session-2", 2]]);
    // A Codex response is identified by its response id across reports too.
    const codexTwice: Session = { ...CODEX, trace: "f5000000000000000000000000000005", session: "codex-copy-5",
      calls: [{ ...CODEX.calls[0], span: "f500000000000001", attrs: { ...CODEX.calls[0].attrs, "gently.response_id": "resp-1" } }] };
    await ingest({ ...CODEX, calls: [{ ...CODEX.calls[0], attrs: { ...CODEX.calls[0].attrs, "gently.response_id": "resp-1" } }] });
    await ingest(codexTwice);
    expect((await usage({ harness: "codex" })).totals).toMatchObject({ calls: 2, input_tokens: 100 });
  });

  it("is the same however calls are split into envelopes, ordered or re-delivered", async () => {
    const whole = await usage({ group_by: "turn", order: "key" });
    await resetDatabase(env.DB);
    const pieces = [...CLAUDE.calls.map(c => ({ ...CLAUDE, calls: [c] })), ...CODEX.calls.map(c => ({ ...CODEX, calls: [c] }))];
    for (const piece of [...pieces].reverse()) await ingest(piece);
    for (const piece of pieces) await ingest(piece);
    expect(await usage({ group_by: "turn", order: "key" })).toEqual(whole);
  });

  it("buckets calls without a turn id under a null turn", async () => {
    await ingest({ ...CODEX, calls: [{ span: "d200000000000003", start: at(7, 9), attrs: codex("model-c", 10, 0, 0, 1, 0) }] });
    const turns = await usage({ group_by: "turn", order: "key", trace_id: CODEX.trace });
    expect(turns.groups.map(g => [g.turn_id, g.calls])).toEqual([[null, 1], ["turn-1", 2]]);
  });

  it("says whether any usage was ever recorded", async () => {
    expect((await usage()).recorded).toBe(true);
    expect((await usage({ session_id: "absent" })).recorded).toBe(true);
    await resetDatabase(env.DB);
    const empty = await usage();
    expect(empty).toMatchObject({ recorded: false, groups: [], truncated: false, totals: { calls: 0 } });
  });

  it("does not project spans of any other name", async () => {
    const body = otlp({ ...CODEX, calls: [{ ...CODEX.calls[0], span: "d2000000000000ff" }] });
    body.resourceSpans[0].scopeSpans[0].spans[0].name = "hook:PostModelRequest";
    await SELF.fetch("https://x/v1/traces?tenant_id=personal", {
      method: "POST", headers: { Authorization: BEARER, "Content-Type": "application/json" }, body: JSON.stringify(body) });
    const rows = await env.DB.prepare("SELECT COUNT(*) AS n FROM usage_calls WHERE span_id = 'd2000000000000ff'").first<{ n: number }>();
    expect(rows?.n).toBe(0);
    expect((await usage()).totals.calls).toBe(6);
  });

  it("backfills spans stored before the migration, idempotently", async () => {
    // A database where an earlier Worker stored usage spans with no projection.
    for (const name of ["usage_calls_on_insert", "usage_calls_on_update", "usage_calls_on_delete"])
      await env.DB.prepare(`DROP TRIGGER ${name}`).run();
    await env.DB.prepare("DROP VIEW usage_projection").run();
    await env.DB.prepare("DROP TABLE usage_calls").run();
    await applyMigration(env.DB, "0004_usage_calls.sql");
    expect((await usage()).totals.calls).toBe(6);
    await applyMigration(env.DB, "0004_usage_calls.sql");
    expect((await usage()).totals.calls).toBe(6);
    // The backfill touches no trace generation (no start time moves).
    const generations = await env.DB.prepare("SELECT COUNT(*) AS n FROM trace_generations").first<{ n: number }>();
    expect(generations?.n).toBe(0);
  });
});

describe("usage_calls drift check and rebuild", () => {
  const snapshot = async () =>
    (await env.DB.prepare("SELECT * FROM usage_calls ORDER BY tenant_id, span_id").all<Record<string, unknown>>()).results;
  const check = async () =>
    (await env.DB.prepare(checkSql).all<{ problem: string; tenant_id: string; span_id: string }>()).results
      .map(r => [r.problem, r.tenant_id, r.span_id]);
  const rebuild = () => env.DB.batch(sqlStatements(rebuildSql, "usage-calls-rebuild.sql").map(s => env.DB.prepare(s)));

  beforeEach(async () => {
    // A second tenant, so the repair is checked across tenants.
    await ingest({ ...CODEX, trace: "e3000000000000000000000000000003", calls: [{ ...CODEX.calls[0], span: "e300000000000001" }] },
      OTHER_BEARER, "other");
  });

  it("reports nothing while the triggers keep usage_calls equal to the projection", async () => {
    expect(await check()).toEqual([]);
  });

  it("reports missing rows, orphans and drifted columns, and the rebuild repairs them", async () => {
    const before = await snapshot();
    expect(before).toHaveLength(7);
    await env.DB.batch([
      // A projected span with no row.
      env.DB.prepare("DELETE FROM usage_calls WHERE span_id = 'c100000000000001'"),
      // Rows with no projected span, in a tenant that has spans and in one that has none.
      env.DB.prepare("INSERT INTO usage_calls SELECT tenant_id, 'ffffffffffffff01', trace_id, session_id, turn_id, harness, model, agent_id, agent_type, cwd, source, 'span:ffffffffffffff01', at_unix_nano, status, reported, input_tokens, cache_read_tokens, cache_write_tokens, cache_write_5m_tokens, cache_write_1h_tokens, output_tokens, reasoning_tokens, prompt_tokens FROM usage_calls WHERE span_id = 'c100000000000002'"),
      env.DB.prepare("INSERT INTO usage_calls SELECT 'ghost', span_id, trace_id, session_id, turn_id, harness, model, agent_id, agent_type, cwd, source, call_key, at_unix_nano, status, reported, input_tokens, cache_read_tokens, cache_write_tokens, cache_write_5m_tokens, cache_write_1h_tokens, output_tokens, reasoning_tokens, prompt_tokens FROM usage_calls WHERE span_id = 'c100000000000002'"),
      // Rows whose columns differ from the projection, including a NULL turned non-NULL.
      env.DB.prepare("UPDATE usage_calls SET output_tokens = output_tokens + 5 WHERE span_id = 'c100000000000003'"),
      env.DB.prepare("UPDATE usage_calls SET agent_id = 'stale' WHERE span_id = 'c100000000000002'"),
      env.DB.prepare("UPDATE usage_calls SET model = 'other-model' WHERE tenant_id = 'other'"),
    ]);
    expect(await check()).toEqual([
      ["differs", "other", "e300000000000001"],
      ["differs", "personal", "c100000000000002"],
      ["differs", "personal", "c100000000000003"],
      ["missing", "personal", "c100000000000001"],
      ["orphan", "ghost", "c100000000000002"],
      ["orphan", "personal", "ffffffffffffff01"],
    ]);

    await rebuild();
    expect(await check()).toEqual([]);
    expect(await snapshot()).toEqual(before);
    // Idempotent: a second run changes nothing.
    await rebuild();
    expect(await check()).toEqual([]);
    expect(await snapshot()).toEqual(before);
    expect((await usage()).totals.calls).toBe(6);
  });

  it("rebuilds an empty usage_calls from the stored spans", async () => {
    const before = await snapshot();
    await env.DB.prepare("DELETE FROM usage_calls").run();
    expect((await check()).map(r => r[0])).toEqual(Array(7).fill("missing"));
    await rebuild();
    expect(await snapshot()).toEqual(before);
  });
});

describe("op=usage", () => {
  it("groups by model with every token type kept apart, and totals", async () => {
    const result = await usage({ group_by: "model" });
    expect(result.group_by).toEqual(["model"]);
    expect(result.truncated).toBe(false);
    expect(result.groups.map(g => g.model)).toEqual(["model-b", "model-a", "model-c"]);
    expect(result.groups[1]).toMatchObject({
      calls: 2, reported_calls: 2, error_calls: 0, input_tokens: 8, cache_read_tokens: 350_000,
      cache_write_tokens: 1_500, cache_write_5m_tokens: 1_000, cache_write_1h_tokens: 500,
      output_tokens: 100, reasoning_tokens: 10, prompt_tokens: 351_508, prompt_tokens_max: 231_005,
      calls_over_100k: 2, calls_over_200k: 1, calls_over_500k: 0,
      first: at(0, 10), last: at(0, 20),
    });
    expect(result.totals).toMatchObject({
      calls: 6, reported_calls: 5, error_calls: 1, input_tokens: 116, cache_read_tokens: 971_000,
      cache_write_tokens: 1_600, output_tokens: 191, reasoning_tokens: 40,
      calls_over_100k: 3, calls_over_200k: 2, calls_over_500k: 1, prompt_tokens_max: 600_001,
    });
  });

  it("groups by harness, session, turn, agent type, agent, cwd, day and week", async () => {
    const keys = async (group_by: string, order = "key") =>
      (await usage({ group_by, order })).groups.map(g => Object.fromEntries(Object.entries(g).filter(([k]) =>
        ["harness", "trace_id", "session_id", "turn_id", "agent_type", "agent_id", "cwd", "day", "week"].includes(k))));
    expect(await keys("harness")).toEqual([{ harness: "claude-code" }, { harness: "codex" }]);
    expect(await keys("session")).toEqual([
      { trace_id: CLAUDE.trace, session_id: "claude-session-1" }, { trace_id: CODEX.trace, session_id: "codex-session-2" }]);
    expect(await keys("turn")).toEqual([
      { trace_id: CLAUDE.trace, turn_id: "prompt-1" }, { trace_id: CLAUDE.trace, turn_id: "prompt-2" },
      { trace_id: CODEX.trace, turn_id: "turn-1" }]);
    expect(await keys("agent_type")).toEqual([{ agent_type: "Explore" }, { agent_type: "main" }, { agent_type: "unknown" }]);
    expect(await keys("agent")).toEqual([
      { agent_id: null, agent_type: "main" }, { agent_id: "agent-x", agent_type: "Explore" }, { agent_id: "agent-y", agent_type: "unknown" }]);
    expect(await keys("cwd")).toEqual([{ cwd: "/work/alpha" }, { cwd: "/work/beta" }]);
    expect(await keys("day")).toEqual([{ day: "2026-11-02" }, { day: "2026-11-03" }, { day: "2026-11-09" }]);
    expect(await keys("week")).toEqual([{ week: "2026-11-02" }, { week: "2026-11-09" }]);
    expect(await keys("harness,model")).toEqual([{ harness: "claude-code" }, { harness: "claude-code" }, { harness: "codex" }]);
    // Session and turn share trace_id: one column, both keys.
    expect(await keys("session,turn")).toHaveLength(3);
  });

  it("filters by time, harness, session, trace, turn, model, agent and cwd", async () => {
    const calls = async (params: Record<string, string>) => (await usage({ group_by: "harness", ...params })).totals.calls;
    expect(await calls({ since: at(1), until: at(2) })).toBe(2);
    expect(await calls({ since: at(7, 6) })).toBe(1);
    expect(await calls({ harness: "codex" })).toBe(2);
    expect(await calls({ session_id: "claude-session-1" })).toBe(4);
    expect(await calls({ trace_id: CODEX.trace, turn_id: "turn-1" })).toBe(2);
    expect(await calls({ model: "model-b" })).toBe(2);
    expect(await calls({ agent: "main" })).toBe(4);
    expect(await calls({ agent: "subagent" })).toBe(2);
    expect(await calls({ cwd: "/work/beta" })).toBe(2);
    expect(await calls({ session_id: "absent" })).toBe(0);
    expect((await usage({ session_id: "absent" })).totals).toMatchObject({ calls: 0, input_tokens: 0, first: null });
  });

  it("returns the top N by the requested order and says when it truncated", async () => {
    const top = await usage({ group_by: "turn", order: "cache_read", limit: "1" });
    expect(top.groups).toHaveLength(1);
    expect(top.groups[0]).toMatchObject({ turn_id: "prompt-2", cache_read_tokens: 620_000 });
    expect(top.truncated).toBe(true);
    // Totals cover every matching call, not just the returned groups.
    expect(top.totals.calls).toBe(6);
    const bigCalls = await usage({ group_by: "session", order: "over_200k" });
    expect(bigCalls.groups[0]).toMatchObject({ session_id: "claude-session-1", calls_over_200k: 2 });
  });

  it("stays tenant-scoped", async () => {
    await ingest({ ...CODEX, trace: "e3000000000000000000000000000003", calls: [{ ...CODEX.calls[0], span: "e300000000000001" }] },
      OTHER_BEARER, "other");
    expect((await usage()).totals.calls).toBe(6);
    const other = await (await query({ op: "usage" }, OTHER_BEARER, "other")).json() as { totals: { calls: number } };
    expect(other.totals.calls).toBe(1);
  });

  it("rejects invalid arguments with 400", async () => {
    for (const params of <Array<Record<string, string>>>[
      { group_by: "price" }, { group_by: "toString" }, { group_by: "constructor" },
      { group_by: "model,model" }, { group_by: "model,harness,day,week,cwd" },
      { order: "cost" }, { order: "toString" }, { order: "__proto__" },
      { agent: "robot" }, { since: "yesterday" }, { until: "-1" },
      { since: "99999999999999999999" }, { limit: "lots" },
    ]) {
      const response = await query({ op: "usage", ...params });
      expect(response.status, JSON.stringify(params)).toBe(400);
    }
  });

  it("requires the read capability", async () => {
    const response = await SELF.fetch("https://x/v1/query?tenant_id=personal&op=usage", { headers: { Authorization: "Bearer ingest-only-token" } });
    expect(response.status).toBe(403);
  });
});

describe("usage summaries on turns and traces", () => {
  it("adds per-turn usage to op=turns, null for a turn with none", async () => {
    await SELF.fetch("https://x/v1/traces?tenant_id=personal", {
      method: "POST", headers: { Authorization: BEARER, "Content-Type": "application/json" },
      body: JSON.stringify({ resourceSpans: [{ resource: { attributes: [{ key: "gently.session_id", value: { stringValue: "claude-session-1" } }] },
        scopeSpans: [{ spans: [{ traceId: CLAUDE.trace, spanId: "c1000000000000f3", name: "turn:3", kind: 1,
          startTimeUnixNano: at(2), attributes: [{ key: "gently.turn_id", value: { stringValue: "prompt-3" } }] }] }] }] }),
    });
    const response = await query({ op: "turns", trace_id: CLAUDE.trace });
    const turns = await response.json() as Array<{ turn_id: string; usage: Record<string, number> | null }>;
    expect(turns.find(t => t.turn_id === "prompt-2")?.usage).toEqual({
      calls: 2, input_tokens: 8, cache_read_tokens: 620_000, cache_write_tokens: 0,
      output_tokens: 11, reasoning_tokens: 0, prompt_tokens_max: 600_001,
    });
    expect(turns.find(t => t.turn_id === "prompt-3")?.usage).toBeNull();
  });

  it("adds per-trace usage to op=traces without changing order or limit", async () => {
    const response = await query({ op: "traces", order: "start_asc" });
    const traces = await response.json() as Array<{ trace_id: string; usage: Record<string, number> | null }>;
    const byTrace = Object.fromEntries(traces.map(t => [t.trace_id, t.usage]));
    expect(byTrace[CLAUDE.trace]).toMatchObject({ calls: 4, cache_read_tokens: 970_000 });
    expect(byTrace[CODEX.trace]).toMatchObject({ calls: 2, input_tokens: 100 });
    expect(traces.map(t => t.trace_id)).toEqual([CLAUDE.trace, CODEX.trace]);
    const limited = await (await query({ op: "traces", order: "start_desc", limit: "1" })).json() as Array<{ trace_id: string }>;
    expect(limited.map(t => t.trace_id)).toEqual([CODEX.trace]);
  });
});

describe("usage query cost", () => {
  async function plan(sql: string, bindings: unknown[]) {
    const rows = await env.DB.prepare(`EXPLAIN QUERY PLAN ${sql}`).bind(...bindings).all<{ detail: string }>();
    return rows.results.map(r => r.detail);
  }

  it("reads usage_calls through an index and never touches spans", async () => {
    const cases: Array<[Record<string, string>, string]> = [
      [{ since: at(0), until: at(3) }, "idx_usage_calls_at (tenant_id=? AND at_unix_nano>? AND at_unix_nano<?)"],
      [{ session_id: "s" }, "idx_usage_calls_session_at (tenant_id=? AND session_id=?)"],
      [{ trace_id: "t", turn_id: "u" }, "idx_usage_calls_trace_turn (tenant_id=? AND trace_id=? AND turn_id=?)"],
    ];
    for (const [params, index] of cases) {
      const query = parseUsageQuery("personal", { group_by: "model", ...params });
      const sql = usageSql(query);
      for (const [text, extra] of [[sql.groups, [query.limit]], [sql.totals, []]] as const) {
        const details = await plan(text, [...query.bindings, ...extra]);
        expect(details.some(d => d.includes(index)), `${JSON.stringify(params)}: ${details}`).toBe(true);
        expect(details.join("\n")).not.toMatch(/\bspans\b/);
        // The once-per-response check is an index seek per call, not a scan.
        expect(details.some(d => d.includes("idx_usage_calls_call_key (tenant_id=? AND call_key=?)")), `${details}`).toBe(true);
      }
    }
  });

  it("projects one span by its key, and backfills through the name index", async () => {
    const projection = await plan("SELECT * FROM usage_projection WHERE tenant_id = ? AND span_id = ?", ["personal", "x"]);
    expect(projection.filter(d => /^SCAN s\b|SCAN spans/.test(d))).toEqual([]);
    expect(projection.some(d => d.includes("SEARCH s USING INDEX sqlite_autoindex_spans_1 (tenant_id=? AND span_id=?)"))).toBe(true);
    const backfill = await plan(
      "UPDATE spans SET name = name WHERE tenant_id IN (SELECT DISTINCT tenant_id FROM span_resources) AND name = 'model_request'", []);
    expect(backfill).toContain("SEARCH spans USING COVERING INDEX idx_spans_name_start (tenant_id=? AND name=?)");
  });

  it("projects model_request spans with empty attrs_json via LEFT JOIN", async () => {
    const resp = await SELF.fetch("https://x/v1/traces?tenant_id=personal", {
      method: "POST",
      headers: { Authorization: BEARER, "Content-Type": "application/json" },
      body: JSON.stringify({
        resourceSpans: [{
          resource: { attributes: [{ key: "service.name", value: { stringValue: "gently" } }, { key: "gently.session_id", value: { stringValue: "empty-attrs-session" } }] },
          scopeSpans: [{ spans: [{
            traceId: "ee".repeat(16),
            spanId: "ee00000000000001",
            name: "model_request",
            kind: 3,
            startTimeUnixNano: at(0),
            endTimeUnixNano: at(0),
            attributes: [],
          }] }],
        }],
      }),
    });
    expect(resp.status).toBe(200);
    const projected = await env.DB.prepare("SELECT span_id, input_tokens, output_tokens FROM usage_calls WHERE span_id = 'ee00000000000001'")
      .first<{ span_id: string; input_tokens: number; output_tokens: number }>();
    expect(projected).toEqual({ span_id: "ee00000000000001", input_tokens: 0, output_tokens: 0 });
  });

  it("prefers turn/agent-attributed duplicate spans over a lexicographically smaller unattributed span_id", async () => {
    const sharedResponse = "resp-shared-1";
    await ingest({
      trace: "f1000000000000000000000000000001",
      session: "dedup-backfill",
      harness: "claude-code",
      cwd: "/work/gamma",
      calls: [
        // Lexicographically smallest span_id, but unattributed (no turn_id, no agent_id).
        { span: "0000000000000001", start: at(2, 1), attrs: claude("model-a", 10, 0, 0, 0, 50, { "gently.response_id": sharedResponse }) },
        // Larger span_id, carries both turn_id and agent_id.
        { span: "ffffffffffffffff", start: at(2, 1), turn: "turn-1", attrs: claude("model-a", 10, 0, 0, 0, 50, { "gently.response_id": sharedResponse, "gently.agent_id": "ag-1", "gently.agent_type": "Explore" }) },
      ],
    });
    const rows = await env.DB.prepare(
      "SELECT span_id, turn_id, agent_id, output_tokens FROM usage_counted WHERE call_key = ?",
    ).bind(`response:${sharedResponse}`).all<{ span_id: string; turn_id: string | null; agent_id: string | null; output_tokens: number }>();
    expect(rows.results).toEqual([
      { span_id: "ffffffffffffffff", turn_id: "turn-1", agent_id: "ag-1", output_tokens: 50 },
    ]);
  });
});
