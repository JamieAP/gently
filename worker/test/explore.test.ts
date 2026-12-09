import { env, SELF } from "cloudflare:test";
import { describe, it, expect, beforeEach } from "vitest";
import { traces as queryTraces, type Env } from "../src/d1";
import { resetDatabase } from "./reset";

const BEARER = "Bearer test-token-secret";

function postTraces(body: unknown) {
  return SELF.fetch("https://example.test/v1/traces?tenant_id=personal", {
    method: "POST",
    headers: { Authorization: BEARER, "Content-Type": "application/json" },
    body: JSON.stringify(body),
  });
}

function query(qs: string) {
  return SELF.fetch(`https://example.test/v1/query?tenant_id=personal&${qs}`, {
    headers: { Authorization: BEARER },
  });
}

describe("enriched traces & span exploration filters", () => {
  beforeEach(async () => {
    const e = env as unknown as Env;
    await resetDatabase(e.DB);

    const payload = {
      resourceSpans: [
        {
          resource: {
            attributes: [
              { key: "service.name", value: { stringValue: "gently" } },
              { key: "gently.session_id", value: { stringValue: "sess-gently" } },
              { key: "gently.harness", value: { stringValue: "claude-code" } },
              { key: "gently.cwd", value: { stringValue: "/workspace/gently-app" } },
            ],
          },
          scopeSpans: [
            {
              spans: [
                {
                  traceId: "11111111111111111111111111111111",
                  spanId: "1111111111111001",
                  name: "turn:1",
                  kind: 0,
                  startTimeUnixNano: "1700000100000000000",
                  endTimeUnixNano: "1700000110000000000",
                  attributes: [{ key: "gently.turn_id", value: { stringValue: "t1" } }],
                  status: { code: 0 },
                },
                {
                  traceId: "11111111111111111111111111111111",
                  spanId: "1111111111111002",
                  parentSpanId: "1111111111111001",
                  name: "tool:Bash",
                  kind: 1,
                  startTimeUnixNano: "1700000101000000000",
                  endTimeUnixNano: "1700000102000000000",
                  attributes: [
                    { key: "gently.tool_name", value: { stringValue: "Bash" } },
                    { key: "gently.event", value: { stringValue: "PostToolUseFailure" } },
                    { key: "gently.turn_id", value: { stringValue: "t1" } },
                  ],
                  status: { code: 2 },
                },
                {
                  traceId: "11111111111111111111111111111111",
                  spanId: "1111111111111003",
                  parentSpanId: "1111111111111001",
                  name: "agent:research",
                  kind: 1,
                  startTimeUnixNano: "1700000103000000000",
                  endTimeUnixNano: "1700000108000000000",
                  attributes: [
                    { key: "gently.agent_id", value: { stringValue: "ag-1" } },
                    { key: "gently.turn_id", value: { stringValue: "t1" } },
                  ],
                  status: { code: 0 },
                },
                {
                  traceId: "11111111111111111111111111111111",
                  spanId: "1111111111111004",
                  parentSpanId: "1111111111111001",
                  name: "model_request",
                  kind: 1,
                  startTimeUnixNano: "1700000104000000000",
                  endTimeUnixNano: "1700000105000000000",
                  attributes: [
                    { key: "gently.model", value: { stringValue: "claude-opus-4-6" } },
                    { key: "gently.turn_id", value: { stringValue: "t1" } },
                    { key: "gently.usage.input_tokens", value: { stringValue: "100" } },
                    { key: "gently.usage.output_tokens", value: { stringValue: "50" } },
                  ],
                  status: { code: 0 },
                },
                {
                  traceId: "11111111111111111111111111111111",
                  spanId: "1111111111111005",
                  name: "turn:2",
                  kind: 0,
                  startTimeUnixNano: "1700000112000000000",
                  endTimeUnixNano: "1700000120000000000",
                  attributes: [{ key: "gently.turn_id", value: { stringValue: "t2" } }],
                  status: { code: 0 },
                },
              ],
            },
          ],
        },
        {
          resource: {
            attributes: [
              { key: "service.name", value: { stringValue: "gently" } },
              { key: "gently.session_id", value: { stringValue: "sess-other" } },
              { key: "gently.harness", value: { stringValue: "antigravity" } },
              { key: "gently.cwd", value: { stringValue: "/workspace/payments-api" } },
            ],
          },
          scopeSpans: [
            {
              spans: [
                {
                  traceId: "22222222222222222222222222222222",
                  spanId: "2222222222222001",
                  name: "turn:1",
                  kind: 0,
                  startTimeUnixNano: "1700000200000000000",
                  endTimeUnixNano: "1700000205000000000",
                  attributes: [
                    { key: "gently.turn_id", value: { stringValue: "ag-t1" } },
                    { key: "gently.model", value: { stringValue: "gemini-3-pro" } },
                  ],
                  status: { code: 0 },
                },
                {
                  traceId: "22222222222222222222222222222222",
                  spanId: "2222222222222002",
                  parentSpanId: "2222222222222001",
                  name: "tool:run_command",
                  kind: 1,
                  startTimeUnixNano: "1700000201000000000",
                  endTimeUnixNano: "1700000202000000000",
                  attributes: [
                    { key: "gently.tool_name", value: { stringValue: "run_command" } },
                    { key: "gently.turn_id", value: { stringValue: "ag-t1" } },
                  ],
                  status: { code: 0 },
                },
                {
                  traceId: "22222222222222222222222222222222",
                  spanId: "2222222222222003",
                  parentSpanId: "2222222222222001",
                  name: "tool:edit_file",
                  kind: 1,
                  startTimeUnixNano: "1700000202500000000",
                  endTimeUnixNano: "1700000203000000000",
                  attributes: [
                    { key: "gently.tool_name", value: { stringValue: "edit_file" } },
                    { key: "gently.turn_id", value: { stringValue: "ag-t1" } },
                  ],
                  status: { code: 0 },
                },
                {
                  traceId: "22222222222222222222222222222222",
                  spanId: "2222222222222004",
                  parentSpanId: "2222222222222001",
                  name: "tool:mcp__gently__sessions",
                  kind: 1,
                  startTimeUnixNano: "1700000203500000000",
                  endTimeUnixNano: "1700000204000000000",
                  attributes: [
                    { key: "gently.tool_name", value: { stringValue: "mcp__gently__sessions" } },
                    { key: "gently.turn_id", value: { stringValue: "ag-t1" } },
                  ],
                  status: { code: 0 },
                },
              ],
            },
          ],
        },
      ],
    };

    const res = await postTraces(payload);
    expect(res.status).toBe(200);
  });

  it("returns enriched TraceSummary fields and supports cwd, model, has_errors, min_turns, and offset filters", async () => {
    const all = await (await query("op=traces")).json() as Array<Record<string, unknown>>;
    expect(all).toHaveLength(2);

    const ag = all.find(t => t.session_id === "sess-other")!;
    expect(ag.cwd).toBe("/workspace/payments-api");
    expect(ag.models).toEqual(["gemini-3-pro"]);
    expect(ag.tool_count).toBe(3);
    expect(ag.subagent_count).toBe(0);
    expect(ag.duration_ms).toBe(5000);
    expect(typeof ag.device_id).toBe("string");

    const claude = all.find(t => t.session_id === "sess-gently")!;
    expect(claude.cwd).toBe("/workspace/gently-app");
    expect(claude.models).toEqual(["claude-opus-4-6"]);
    expect(claude.tool_count).toBe(1);
    expect(claude.error_count).toBe(1);
    expect(claude.turn_count).toBe(2);
    expect(claude.subagent_count).toBe(1);
    expect(claude.duration_ms).toBe(20000);

    // cwd substring filter (case-insensitive) does not false-match service.name=gently on sess-other
    const byCwd = await (await query("op=traces&cwd=GENTLY-APP")).json() as Array<Record<string, unknown>>;
    expect(byCwd.map(t => t.session_id)).toEqual(["sess-gently"]);

    // model substring filter works for both usage_calls and span attrs
    const byGemini = await (await query("op=traces&model=gemini")).json() as Array<Record<string, unknown>>;
    expect(byGemini.map(t => t.session_id)).toEqual(["sess-other"]);

    // has_errors filter
    const errored = await (await query("op=traces&has_errors=true")).json() as Array<Record<string, unknown>>;
    expect(errored.map(t => t.session_id)).toEqual(["sess-gently"]);
    const clean = await (await query("op=traces&has_errors=false")).json() as Array<Record<string, unknown>>;
    expect(clean.map(t => t.session_id)).toEqual(["sess-other"]);

    // min_turns filter
    const multiTurn = await (await query("op=traces&min_turns=2")).json() as Array<Record<string, unknown>>;
    expect(multiTurn.map(t => t.session_id)).toEqual(["sess-gently"]);

    // offset pagination
    const page2 = await (await query("op=traces&limit=1&offset=1")).json() as Array<Record<string, unknown>>;
    expect(page2).toHaveLength(1);
    expect(page2[0].session_id).not.toBe(all[0].session_id);

    // validation rejects invalid params
    expect((await query("op=traces&has_errors=maybe")).status).toBe(400);
    expect((await query("op=traces&offset=-1")).status).toBe(400);
    expect((await query("op=traces&min_turns=abc")).status).toBe(400);
  });

  it("supports tool_category, comma lists, wildcards, and offset on op=spans", async () => {
    const shells = await (await query("op=spans&tool_category=shell")).json() as Array<Record<string, unknown>>;
    expect(shells.map(s => s.tool_name).sort()).toEqual(["Bash", "run_command"]);

    const writesAndMcp = await (await query("op=spans&tool_category=file_write,mcp")).json() as Array<Record<string, unknown>>;
    expect(writesAndMcp.map(s => s.tool_name).sort()).toEqual(["edit_file", "mcp__gently__sessions"]);

    const commaTools = await (await query("op=spans&tool_name=Bash,edit_file")).json() as Array<Record<string, unknown>>;
    expect(commaTools.map(s => s.tool_name).sort()).toEqual(["Bash", "edit_file"]);

    const wildcardTools = await (await query("op=spans&tool_name=*edit*,mcp__*")).json() as Array<Record<string, unknown>>;
    expect(wildcardTools.map(s => s.tool_name).sort()).toEqual(["edit_file", "mcp__gently__sessions"]);

    const turnSpans = await (await query("op=spans&name=turn:*")).json() as Array<Record<string, unknown>>;
    expect(turnSpans).toHaveLength(3);

    const pagedSpans = await (await query("op=spans&name=turn:*&limit=2&offset=2")).json() as Array<Record<string, unknown>>;
    expect(pagedSpans).toHaveLength(1);

    expect((await query("op=spans&tool_category=nonexistent")).status).toBe(400);
    expect((await query("op=spans&offset=bad")).status).toBe(400);
  });

  it("keeps op=traces cwd and model filters linear in trace size (no O(N^2) per-span scan)", async () => {
    const e = env as unknown as Env;
    // Seed a 200-span non-matching trace: an O(N^2) per-span EXISTS would read
    // >40,000 rows and re-run json_each on every pair.
    const bigTraceId = "33333333333333333333333333333333";
    const bigSpans = Array.from({ length: 200 }, (_, i) => ({
      traceId: bigTraceId,
      spanId: `333333333333${i.toString(16).padStart(4, "0")}`,
      name: "tool:Read",
      kind: 1,
      startTimeUnixNano: String(1700000300000000000n + BigInt(i) * 1000n),
      endTimeUnixNano: String(1700000300000000500n + BigInt(i) * 1000n),
      attributes: [
        { key: "gently.tool_name", value: { stringValue: "Read" } },
        { key: "gently.turn_id", value: { stringValue: "big-t1" } },
      ],
      status: { code: 0 },
    }));
    for (let offset = 0; offset < bigSpans.length; offset += 25) {
      const ingestRes = await postTraces({
        resourceSpans: [
          {
            resource: {
              attributes: [
                { key: "service.name", value: { stringValue: "gently" } },
                { key: "gently.session_id", value: { stringValue: "sess-big" } },
                { key: "gently.harness", value: { stringValue: "antigravity" } },
                { key: "gently.cwd", value: { stringValue: "/workspace/unrelated-monorepo" } },
              ],
            },
            scopeSpans: [{ spans: bigSpans.slice(offset, offset + 25) }],
          },
        ],
      });
      expect(ingestRes.status).toBe(200);
    }

    function counted(db: D1Database) {
      const stats = { rowsRead: 0 };
      const wrap = (stmt: D1PreparedStatement): D1PreparedStatement =>
        new Proxy(stmt, {
          get(target, prop) {
            if (prop === "bind") return (...values: unknown[]) => wrap(target.bind(...values));
            if (prop === "all") {
              return async () => {
                const res = await target.all();
                stats.rowsRead += res.meta.rows_read;
                return res;
              };
            }
            const value = Reflect.get(target, prop, target);
            return typeof value === "function" ? value.bind(target) : value;
          },
        });
      const proxy = new Proxy(db, {
        get(target, prop) {
          if (prop === "prepare") return (sql: string) => wrap(target.prepare(sql));
          const value = Reflect.get(target, prop, target);
          return typeof value === "function" ? value.bind(target) : value;
        },
      });
      return { env: { ...e, DB: proxy } as Env, stats };
    }

    const cwdCount = counted(e.DB);
    const cwdRows = await queryTraces(cwdCount.env, "personal", { cwd: "gently-app" });
    expect(cwdRows.map(t => t.session_id)).toEqual(["sess-gently"]);
    expect(cwdCount.stats.rowsRead).toBeLessThan(2000);

    const modelCount = counted(e.DB);
    const modelRows = await queryTraces(modelCount.env, "personal", { model: "claude-opus" });
    expect(modelRows.map(t => t.session_id)).toEqual(["sess-gently"]);
    expect(modelCount.stats.rowsRead).toBeLessThan(2000);
  });
});
