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

  it("op=search_metadata searches across all traces, excludes plumbing by default, and never exposes non-allowlisted fields", async () => {
    const ingestRes = await postTraces({
      resourceSpans: [
        {
          resource: {
            attributes: [
              { key: "service.name", value: { stringValue: "gently" } },
              { key: "gently.session_id", value: { stringValue: "sess-acme" } },
              { key: "gently.harness", value: { stringValue: "claude-code" } },
              { key: "gently.cwd", value: { stringValue: "/workspace/acme-demo" } },
            ],
          },
          scopeSpans: [
            {
              spans: [
                {
                  traceId: "44444444444444444444444444444444",
                  spanId: "4444444444444001",
                  name: "mcp__acme__chat_read",
                  kind: 3,
                  startTimeUnixNano: "1700000400000000000",
                  endTimeUnixNano: "1700000401000000000",
                  attributes: [
                    { key: "gently.tool_name", value: { stringValue: "mcp__acme__chat_read" } },
                    { key: "gently.mcp_server", value: { stringValue: "acme" } },
                    { key: "gently.error_type", value: { stringValue: "rate_limit" } },
                    { key: "gently.custom_nonallowlisted", value: { stringValue: "secret-raw-phrase-must-never-match" } },
                  ],
                  status: { code: 2 },
                },
                {
                  traceId: "44444444444444444444444444444444",
                  spanId: "4444444444444002",
                  name: "hook:PreToolUse",
                  kind: 1,
                  startTimeUnixNano: "1700000400000000001",
                  endTimeUnixNano: "1700000400000000001",
                  attributes: [
                    { key: "gently.mcp_server", value: { stringValue: "acme" } },
                  ],
                  status: { code: 0 },
                },
              ],
            },
          ],
        },
      ],
    });
    expect(ingestRes.status).toBe(200);

    // Excludes hook:PreToolUse by default and finds MCP tool across traces.
    const r1 = await query("op=search_metadata&query=mcp__acme__chat_read");
    expect(r1.status).toBe(200);
    const j1 = await r1.json() as { source: string; match_count: number; matches: Array<Record<string, unknown>> };
    expect(j1.source).toBe("collector_metadata");
    expect(j1.match_count).toBe(1);
    expect(j1.matches[0].span_id).toBe("4444444444444001");
    expect(j1.matches[0].tool_category).toBe("mcp");
    expect(j1.matches[0].cwd).toBe("/workspace/acme-demo");

    // Matches allowlisted attributes and cwd, excludes plumbing unless include_hooks=true.
    const r2 = await query("op=search_metadata&query=acme-demo+rate_limit");
    const j2 = await r2.json() as { match_count: number };
    expect(j2.match_count).toBe(1);

    const rHooks = await query("op=search_metadata&query=acme&include_hooks=true");
    const jHooks = await rHooks.json() as { match_count: number };
    expect(jHooks.match_count).toBe(2);

    // Category term matching works (`mcp` matches mcp__acme__chat_read, `shell` matches Bash).
    const rCat = await query("op=search_metadata&query=shell&status=2");
    const jCat = await rCat.json() as { match_count: number; matches: Array<Record<string, unknown>> };
    expect(jCat.match_count).toBe(1);
    expect(jCat.matches[0].tool_name).toBe("Bash");

    // Non-allowlisted raw attributes never match or appear in snippets.
    const rSecret = await query("op=search_metadata&query=secret-raw-phrase-must-never-match");
    const jSecret = await rSecret.json() as { match_count: number };
    expect(jSecret.match_count).toBe(0);
    expect(String(j1.matches[0].snippet)).not.toContain("secret-raw-phrase");

    // Supports status=error string normalization, name wildcard, and order.
    const rStatusName = await query("op=search_metadata&query=acme&status=error&name=mcp__*&order=start_asc");
    const jStatusName = await rStatusName.json() as { match_count: number };
    expect(jStatusName.match_count).toBe(1);
    const rBadStatus = await query("op=search_metadata&query=acme&status=bogus");
    expect(rBadStatus.status).toBe(400);

    // op=spans normalizes status strings and rejects bogus values.
    const spErr = await query("op=spans&status=error&name=mcp__*");
    expect(spErr.status).toBe(200);
    expect((await spErr.json() as Array<unknown>).length).toBe(1);
    const spBad = await query("op=spans&status=bogus");
    expect(spBad.status).toBe(400);
  });

  it("preserves open-side prompt attributes on turn:* when a re-entrant Stop overwrites it", async () => {
    const turnSpanBase = {
      traceId: "55555555555555555555555555555555",
      spanId: "5555555555555001",
      name: "turn:1",
      kind: 1,
      startTimeUnixNano: "1700000500000000000",
    };
    const r1 = await postTraces({
      resourceSpans: [
        {
          resource: {
            attributes: [
              { key: "service.name", value: { stringValue: "gently" } },
              { key: "gently.session_id", value: { stringValue: "sess-reentrant" } },
              { key: "gently.harness", value: { stringValue: "claude-code" } },
            ],
          },
          scopeSpans: [
            {
              spans: [
                {
                  ...turnSpanBase,
                  endTimeUnixNano: "1700000501000000000",
                  status: { code: 1 },
                  attributes: [
                    { key: "gently.turn_id", value: { stringValue: "t-reentrant" } },
                    { key: "gently.prompt.bytes", value: { stringValue: "42" } },
                    { key: "gently.prompt.raw_ref", value: { stringValue: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" } },
                    { key: "gently.initial_num_steps", value: { stringValue: "10" } },
                    { key: "gently.assistant.bytes", value: { stringValue: "100" } },
                  ],
                },
              ],
            },
          ],
        },
      ],
    });
    expect(r1.status).toBe(200);

    // Re-entrant Stop arrives with a newer endpoint and omits open-side prompt attributes.
    const r2 = await postTraces({
      resourceSpans: [
        {
          resource: {
            attributes: [
              { key: "service.name", value: { stringValue: "gently" } },
              { key: "gently.session_id", value: { stringValue: "sess-reentrant" } },
              { key: "gently.harness", value: { stringValue: "claude-code" } },
            ],
          },
          scopeSpans: [
            {
              spans: [
                {
                  ...turnSpanBase,
                  endTimeUnixNano: "1700000502000000000",
                  status: { code: 1 },
                  attributes: [
                    { key: "gently.turn_id", value: { stringValue: "t-reentrant" } },
                    { key: "gently.assistant.bytes", value: { stringValue: "200" } },
                  ],
                },
              ],
            },
          ],
        },
      ],
    });
    expect(r2.status).toBe(200);

    const rows = await (await query("op=spans&trace_id=55555555555555555555555555555555&name=turn:1")).json() as Array<{ attrs_json: string }>;
    expect(rows).toHaveLength(1);
    const attrs = JSON.parse(rows[0].attrs_json) as Array<{ key: string; value: { stringValue: string } }>;
    const byKey = new Map(attrs.map(a => [a.key, a.value.stringValue]));
    expect(byKey.get("gently.prompt.bytes")).toBe("42");
    expect(byKey.get("gently.prompt.raw_ref")).toBe("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
    expect(byKey.get("gently.initial_num_steps")).toBe("10");
    expect(byKey.get("gently.assistant.bytes")).toBe("200");
  });

  it("handles 8 query terms + cwd + multi tool_category without exceeding D1 param limit", async () => {
    const r = await query(
      "op=search_metadata&query=t1+t2+t3+t4+t5+t6+t7+t8&cwd=acme&tool_category=shell,file_read,file_write,subagent",
    );
    expect(r.status).toBe(200);
    const body = await r.json() as { scope: string; matches: Array<unknown> };
    expect(body.scope).toBe("span_metadata_only");
  });

  it("handles trace-wide since, numeric timestamps, backslash cwd, Unicode terms, and session/harness coalescing", async () => {
    // Trace spans 999999999999999999 (18 digits, turn1 error) and 1796900000000000000 (19 digits, turn2 ok)
    // in a Windows backslash cwd with non-ASCII uppercase CAFÉ in span name.
    const tId = "99999999999999999999999999999999";
    expect((await postTraces({
      resourceSpans: [{
        resource: {
          attributes: [
            { key: "service.name", value: { stringValue: "gently" } },
            { key: "gently.session_id", value: { stringValue: "sess-win" } },
            { key: "gently.harness", value: { stringValue: "codex" } },
            { key: "gently.cwd", value: { stringValue: "C:\\Users\\alice" } },
          ],
        },
        scopeSpans: [{
          spans: [
            {
              traceId: tId, spanId: "w1", name: "CAFÉ_turn1", kind: 1,
              startTimeUnixNano: "999999999999999999", endTimeUnixNano: "999999999999999999",
              attributes: [{ key: "gently.tool_name", value: { stringValue: "Bash" } }, { key: "gently.turn_id", value: { stringValue: "wt-1" } }],
              status: { code: 2 },
            },
            {
              traceId: tId, spanId: "w2", name: "turn:2", kind: 1,
              startTimeUnixNano: "1796900000000000000", endTimeUnixNano: "1796900000000000000",
              attributes: [{ key: "gently.turn_id", value: { stringValue: "wt-2" } }],
              status: { code: 1 },
            },
          ],
        }],
      }],
    })).status).toBe(200);

    // Report w2 again WITHOUT session_id/harness -> must coalesce existing values instead of clearing them.
    expect((await postTraces({
      resourceSpans: [{
        resource: { attributes: [{ key: "service.name", value: { stringValue: "gently" } }] },
        scopeSpans: [{
          spans: [{
            traceId: tId, spanId: "w2", name: "turn:2", kind: 1,
            startTimeUnixNano: "1796900000000000000", endTimeUnixNano: "1796900000000000001",
            attributes: [], status: { code: 1 },
          }],
        }],
      }],
    })).status).toBe(200);

    // since=1796900000000000000 hits w2 -> traces() still reports trace-wide start (18 digits!), 2 spans, error_count=1.
    const tr = await (await query(`op=traces&session_id=sess-win&since=1796900000000000000`)).json() as Array<Record<string, unknown>>;
    expect(tr).toHaveLength(1);
    expect(tr[0].start).toBe("999999999999999999");
    expect(tr[0].span_count).toBe(2);
    expect(tr[0].error_count).toBe(1);
    expect(tr[0].turn_count).toBe(2);

    // Numeric comparison: since=999999999999999999 (18 digits) finds w2 (19 digits) in spans.
    const sp = await (await query(`op=spans&trace_id=${tId}&since=999999999999999999&order=start_asc`)).json() as Array<Record<string, unknown>>;
    expect(sp.map(s => s.span_id)).toEqual(["w1", "w2"]);
    expect(sp[1].session_id).toBe("sess-win");
    expect(sp[1].harness).toBe("codex");

    // Windows backslash cwd + exact non-ASCII uppercase CAFÉ search.
    const metaWin = await (await query(`op=search_metadata&query=${encodeURIComponent("C:\\Users CAFÉ")}`)).json() as { match_count: number; matches: Array<{ span_id: string }> };
    expect(metaWin.match_count).toBe(1);
    expect(metaWin.matches[0].span_id).toBe("w1");

    // Reject out-of-range timestamp query params cleanly.
    expect((await query("op=traces&since=18446744073709551616")).status).toBe(400);
    expect((await query("op=traces&since=not-a-timestamp")).status).toBe(400);
  });
});
