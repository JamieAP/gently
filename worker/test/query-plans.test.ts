import { env } from "cloudflare:test";
import { beforeAll, describe, expect, it } from "vitest";
import { traces, trace, tracePage, turns, spans, searchMetadata, stats } from "../src/d1";
import { usage } from "../src/usage";
import { rawObject } from "../src/raw-values";
import { resetDatabase } from "./reset";

interface CapturedSql {
  sql: string;
  bindings: unknown[];
}

// Proxy over env.DB that records every SQL statement prepared and bound by the
// real Worker query handlers, then evaluates EXPLAIN QUERY PLAN against D1.
function makeRecordingEnv(log: CapturedSql[]) {
  const realDb = env.DB;
  const wrapStmt = (stmt: D1PreparedStatement, sql: string, bindings: unknown[] = []): D1PreparedStatement =>
    new Proxy(stmt, {
      get(target, prop) {
        if (prop === "bind") {
          return (...args: unknown[]) => wrapStmt(target.bind(...args), sql, args);
        }
        if (prop === "all" || prop === "first" || prop === "run") {
          return (...args: unknown[]) => {
            log.push({ sql, bindings });
            return (target[prop] as (...a: unknown[]) => unknown)(...args);
          };
        }
        if (prop === "__captured") return { sql, bindings };
        const val = Reflect.get(target, prop, target);
        return typeof val === "function" ? val.bind(target) : val;
      },
    });
  const proxyDb = new Proxy(realDb, {
    get(target, prop) {
      if (prop === "prepare") {
        return (sql: string) => wrapStmt(target.prepare(sql), sql);
      }
      if (prop === "batch") {
        return (stmts: D1PreparedStatement[]) => {
          for (const s of stmts) {
            const cap = (s as unknown as { __captured?: CapturedSql }).__captured;
            if (cap) log.push(cap);
          }
          return target.batch(stmts);
        };
      }
      const val = Reflect.get(target, prop, target);
      return typeof val === "function" ? val.bind(target) : val;
    },
  });
  return { ...env, DB: proxyDb };
}

async function explainAll(run: (recordingEnv: typeof env) => Promise<unknown>): Promise<string[]> {
  const log: CapturedSql[] = [];
  const recEnv = makeRecordingEnv(log);
  await run(recEnv);
  expect(log.length).toBeGreaterThan(0);
  const details: string[] = [];
  for (const { sql, bindings } of log) {
    const plan = await env.DB.prepare(`EXPLAIN QUERY PLAN ${sql}`).bind(...bindings).all<{ detail: string }>();
    details.push(...plan.results.map((r) => r.detail));
  }
  return details;
}

const TENANT = "personal";
const TRACE_ID = "a1".repeat(16);
const SESSION_ID = "sess-plan-fuzz-1";
const TURN_ID = "turn:1";
const SINCE = "1797000000000000000";
const UNTIL = "1797100000000000000";
const RAW_REF = "0123456789abcdef0123456789abcdef";

describe("query plan fuzz audit across all endpoints", () => {
  beforeAll(async () => {
    await resetDatabase(env.DB);
  });

  it("never full-scans spans, usage_calls, or raw_values on any endpoint", async () => {
    const allCases: Array<[string, (e: typeof env) => Promise<unknown>]> = [
      ["traces:default", (e) => traces(e, TENANT, {})],
      ["traces:session_id", (e) => traces(e, TENANT, { session_id: SESSION_ID })],
      ["traces:harness", (e) => traces(e, TENANT, { harness: "codex" })],
      ["traces:since", (e) => traces(e, TENANT, { since: SINCE })],
      ["traces:until", (e) => traces(e, TENANT, { until: UNTIL })],
      ["traces:has_errors=true", (e) => traces(e, TENANT, { has_errors: "true" })],
      ["traces:all", (e) => traces(e, TENANT, { session_id: SESSION_ID, harness: "codex", cwd: "repo", model: "gpt", has_errors: "true", min_turns: "2", since: SINCE, until: UNTIL, order: "last_activity_desc" })],
      ["trace:unpaged", (e) => trace(e, TENANT, TRACE_ID)],
      ["trace:page1", (e) => tracePage(e, TENANT, TRACE_ID, null, "50", null)],
      ["trace:page1+turn", (e) => tracePage(e, TENANT, TRACE_ID, null, "50", TURN_ID)],
      ["turns:default", (e) => turns(e, TENANT, { trace_id: TRACE_ID })],
      ["turns:since+until", (e) => turns(e, TENANT, { trace_id: TRACE_ID, since: SINCE, until: UNTIL, order: "start_desc" })],
      ["spans:default", (e) => spans(e, TENANT, {})],
      ["spans:trace_id", (e) => spans(e, TENANT, { trace_id: TRACE_ID })],
      ["spans:trace_id+turn_id", (e) => spans(e, TENANT, { trace_id: TRACE_ID, turn_id: TURN_ID })],
      ["spans:trace_id+status", (e) => spans(e, TENANT, { trace_id: TRACE_ID, status: "error" })],
      ["spans:session_id", (e) => spans(e, TENANT, { session_id: SESSION_ID })],
      ["spans:session_id+tool_name", (e) => spans(e, TENANT, { session_id: SESSION_ID, tool_name: "Bash" })],
      ["spans:harness", (e) => spans(e, TENANT, { harness: "codex" })],
      ["spans:tool_name", (e) => spans(e, TENANT, { tool_name: "Bash" })],
      ["spans:name", (e) => spans(e, TENANT, { name: "model_request" })],
      ["spans:status", (e) => spans(e, TENANT, { status: "error" })],
      ["spans:kind", (e) => spans(e, TENANT, { kind: "3" })],
      ["spans:since+until", (e) => spans(e, TENANT, { since: SINCE, until: UNTIL })],
      ["search:trace_id", (e) => searchMetadata(e, TENANT, { query: "bash", trace_id: TRACE_ID })],
      ["search:trace_id+turn_id", (e) => searchMetadata(e, TENANT, { query: "bash", trace_id: TRACE_ID, turn_id: TURN_ID })],
      ["search:session_id", (e) => searchMetadata(e, TENANT, { query: "bash", session_id: SESSION_ID })],
      ["search:session_id+tool_name", (e) => searchMetadata(e, TENANT, { query: "err", session_id: SESSION_ID, tool_name: "Bash" })],
      ["search:harness", (e) => searchMetadata(e, TENANT, { query: "bash", harness: "codex" })],
      ["search:status", (e) => searchMetadata(e, TENANT, { query: "timeout", status: "error" })],
      ["search:since", (e) => searchMetadata(e, TENANT, { query: "bash", since: SINCE })],
      ["stats:global", (e) => stats(e, TENANT, {})],
      ["stats:trace_id", (e) => stats(e, TENANT, { trace_id: TRACE_ID })],
      ["stats:turn_id", (e) => stats(e, TENANT, { turn_id: TURN_ID })],
      ["stats:trace_id+turn_id", (e) => stats(e, TENANT, { trace_id: TRACE_ID, turn_id: TURN_ID })],
      ["usage:default", (e) => usage(e, TENANT, {})],
      ["usage:since+until", (e) => usage(e, TENANT, { since: SINCE, until: UNTIL })],
      ["usage:session_id", (e) => usage(e, TENANT, { session_id: SESSION_ID })],
      ["usage:trace_id+turn_id", (e) => usage(e, TENANT, { trace_id: TRACE_ID, turn_id: TURN_ID })],
      ["raw:get", (e) => rawObject(e, TENANT, RAW_REF)],
    ];

    for (const [name, fn] of allCases) {
      const details = await explainAll(fn);
      const joined = details.join("\n");
      expect(joined, `${name} must not full-scan core tables:\n${joined}`).not.toMatch(/\bSCAN (spans|usage_calls|raw_values)\b/);
    }
  });

  it("reads compact trace_summaries in op=traces without scanning spans", async () => {
    const cases: Array<[string, Parameters<typeof traces>[2], RegExp, boolean]> = [
      ["default", {}, /SEARCH t USING INDEX idx_trace_summaries_start \(tenant_id=\?\)/, false],
      ["last_activity", { order: "last_activity_desc" }, /SEARCH t USING INDEX idx_trace_summaries_last_activity \(tenant_id=\?\)/, false],
      ["session_id", { session_id: SESSION_ID }, /idx_trace_summaries_session \(tenant_id=\? AND session_id=\?\)/, false],
      ["session_id+harness+since", { session_id: SESSION_ID, harness: "codex", since: SINCE }, /idx_trace_summaries_session \(tenant_id=\? AND session_id=\?\)/, false],
      ["harness", { harness: "codex" }, /idx_trace_summaries_harness \(tenant_id=\? AND harness=\?\)/, false],
      ["since", { since: SINCE }, /idx_trace_summaries_(?:max_start|start) \(tenant_id=\?/, false],
      ["has_errors=true", { has_errors: "true" }, /idx_trace_summaries_start \(tenant_id=\?\)/, false],
      ["since+until", { since: SINCE, until: UNTIL }, /idx_spans_trace_start_key \(tenant_id=\? AND trace_id=\?/, true],
    ];
    for (const [label, params, expectedIndex, mayTouchSpans] of cases) {
      const details = await explainAll((e) => traces(e, TENANT, params));
      const joined = details.join("\n");
      expect(joined, `traces:${label}:\n${joined}`).toMatch(expectedIndex);
      if (!mayTouchSpans) {
        expect(joined, `traces:${label} must not touch spans:\n${joined}`).not.toMatch(/\bspans\b/);
      }
    }
  });

  it("seeks trace_id / session_id indexes in op=spans and op=search_metadata without temp sort or cross-trace scans", async () => {
    const spanCases: Array<[string, Parameters<typeof spans>[2], string]> = [
      ["trace_id", { trace_id: TRACE_ID }, "idx_spans_trace_start_key (tenant_id=? AND trace_id=?)"],
      ["trace_id+turn_id", { trace_id: TRACE_ID, turn_id: TURN_ID }, "idx_spans_trace_start_key (tenant_id=? AND trace_id=?)"],
      ["trace_id+status", { trace_id: TRACE_ID, status: "error" }, "idx_spans_trace_start_key (tenant_id=? AND trace_id=?)"],
      ["trace_id+tool_name", { trace_id: TRACE_ID, tool_name: "Bash" }, "idx_spans_trace_start_key (tenant_id=? AND trace_id=?)"],
      ["session_id+tool_name", { session_id: SESSION_ID, tool_name: "Bash" }, "idx_spans_session_start_key (tenant_id=? AND session_id=?)"],
      ["session_id+status", { session_id: SESSION_ID, status: "error" }, "idx_spans_session_start_key (tenant_id=? AND session_id=?)"],
    ];
    for (const [label, params, expectedIndex] of spanCases) {
      const details = await explainAll((e) => spans(e, TENANT, params));
      const joined = details.join("\n");
      expect(joined, `spans:${label}:\n${joined}`).toContain(expectedIndex);
      expect(joined, `spans:${label} must not use TEMP B-TREE FOR ORDER BY:\n${joined}`).not.toContain("TEMP B-TREE FOR ORDER BY");
    }

    const searchCases: Array<[string, Parameters<typeof searchMetadata>[2], string]> = [
      ["trace_id", { query: "bash", trace_id: TRACE_ID }, "idx_spans_trace_start_key (tenant_id=? AND trace_id=?)"],
      ["trace_id+turn_id", { query: "bash", trace_id: TRACE_ID, turn_id: TURN_ID }, "idx_spans_trace_start_key (tenant_id=? AND trace_id=?)"],
      ["session_id+tool_name", { query: "bash", session_id: SESSION_ID, tool_name: "Bash" }, "idx_spans_session_start_key (tenant_id=? AND session_id=?)"],
    ];
    for (const [label, params, expectedIndex] of searchCases) {
      const details = await explainAll((e) => searchMetadata(e, TENANT, params));
      const joined = details.join("\n");
      expect(joined, `search:${label}:\n${joined}`).toContain(expectedIndex);
    }
  });

  it("serves global op=stats from tool_stats_summary and seeks trace_id/turn_id when scoped", async () => {
    const globalPlan = (await explainAll((e) => stats(e, TENANT, {}))).join("\n");
    expect(globalPlan).toContain("idx_tool_stats_summary_count (tenant_id=? AND span_count>?)");
    expect(globalPlan).not.toMatch(/\bspans\b/);

    const tracePlan = (await explainAll((e) => stats(e, TENANT, { trace_id: TRACE_ID }))).join("\n");
    expect(tracePlan).toContain("tenant_id=? AND trace_id=?");
    expect(tracePlan).not.toContain("idx_spans_tool_start");

    const turnPlan = (await explainAll((e) => stats(e, TENANT, { turn_id: TURN_ID }))).join("\n");
    expect(turnPlan).toContain("tenant_id=? AND turn_id=?");
    expect(turnPlan).not.toContain("idx_spans_tool_start");

    const bothPlan = (await explainAll((e) => stats(e, TENANT, { trace_id: TRACE_ID, turn_id: TURN_ID }))).join("\n");
    expect(bothPlan).toContain("tenant_id=? AND trace_id=? AND turn_id=?");
    expect(bothPlan).not.toContain("idx_spans_tool_start");
  });

  it("keeps trace_summaries and tool_stats_summary in parity across INSERT, UPDATE, and DELETE", async () => {
    const tid = "b2".repeat(16);
    await env.DB.prepare(
      `INSERT INTO spans (tenant_id, span_id, source_device_id, trace_id, name, kind, start_unix_nano, end_unix_nano, status, session_id, harness, tool_name, turn_id, attrs_json, resource_json, ingested_unix_nano)
       VALUES (?, ?, 'mac', ?, 'Bash', 3, '1700000000000000000', '1700000000000000000', 0, 'sess-parity', 'claude-code', 'Bash', 'turn:1', ?, ?, '1700000000000000000')`,
    ).bind(
      TENANT, "b200000000000001", tid,
      JSON.stringify([{ key: "gently.tool_state", value: { stringValue: "open" } }, { key: "gently.model", value: { stringValue: "claude-opus-4-6" } }]),
      JSON.stringify([{ key: "gently.cwd", value: { stringValue: "/work/parity" } }]),
    ).run();

    // Open tool has span_count=1, avg_duration_ms=null.
    let globalStats = await stats(env, TENANT, {});
    expect(globalStats.find(r => r.tool_name === "Bash")).toEqual({ tool_name: "Bash", span_count: 1, error_count: 0, avg_duration_ms: null });

    // Finalize the tool with duration 250ms and status=2 (error) + second turn span.
    await env.DB.prepare(
      `UPDATE spans SET end_unix_nano = '1700000000250000000', status = 2, attrs_json = ? WHERE tenant_id = ? AND span_id = ?`,
    ).bind(
      JSON.stringify([{ key: "gently.tool_state", value: { stringValue: "closed" } }, { key: "gently.model", value: { stringValue: "claude-opus-4-6" } }]),
      TENANT, "b200000000000001",
    ).run();
    globalStats = await stats(env, TENANT, {});
    const bashStat = globalStats.find(r => r.tool_name === "Bash")!;
    expect(bashStat).toMatchObject({ tool_name: "Bash", span_count: 1, error_count: 1 });
    expect(bashStat.avg_duration_ms).toBeCloseTo(250, 2);

    let traceRows = await traces(env, TENANT, { session_id: "sess-parity" });
    expect(traceRows).toHaveLength(1);
    expect(traceRows[0]).toMatchObject({
      trace_id: tid,
      cwd: "/work/parity",
      models: ["claude-opus-4-6"],
      span_count: 1,
      tool_count: 1,
      error_count: 1,
      turn_count: 1,
    });
    expect(traceRows[0].duration_ms).toBeCloseTo(250, 2);

    // Delete the span -> both projections drop the row cleanly.
    await env.DB.prepare("DELETE FROM spans WHERE tenant_id = ? AND span_id = ?").bind(TENANT, "b200000000000001").run();
    expect(await traces(env, TENANT, { session_id: "sess-parity" })).toEqual([]);
    expect((await stats(env, TENANT, {})).find(r => r.tool_name === "Bash")).toBeUndefined();
  });

  it("seeks trace/turn/position indexes in op=trace, op=turns, and raw_values PK in GET /v1/raw-values", async () => {
    const pagePlan = (await explainAll((e) => tracePage(e, TENANT, TRACE_ID, null, "50", TURN_ID))).join("\n");
    expect(pagePlan).toContain("idx_spans_trace_turn_position (tenant_id=? AND trace_id=? AND turn_id=?)");
    expect(pagePlan).not.toMatch(/\(tenant_id=\?\)/);

    const turnsPlan = (await explainAll((e) => turns(e, TENANT, { trace_id: TRACE_ID }))).join("\n");
    expect(turnsPlan).toContain("idx_spans_trace_turn_position (tenant_id=? AND trace_id=? AND turn_id>?)");
    expect(turnsPlan).not.toMatch(/\(tenant_id=\?\)/);

    const rawPlan = (await explainAll((e) => rawObject(e, TENANT, RAW_REF))).join("\n");
    expect(rawPlan).toContain("sqlite_autoindex_raw_values_1 (tenant_id=? AND raw_ref=?)");
  });
});
