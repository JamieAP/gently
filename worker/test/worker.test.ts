import { env, SELF } from "cloudflare:test";
import { describe, it, expect, beforeEach } from "vitest";
import worker from "../src/index";
import type { Env } from "../src/d1";
import type { Principal } from "../src/auth";
import { insertSpans, tracePage, tracePageSql, turnsSql } from "../src/d1";
import { flatten } from "../src/otlp";
import { applyMigration, applyMigrations, applySchema } from "./schema";
import { resetDatabase } from "./reset";

const BEARER = "Bearer test-token-secret";

// Fixed test fixture data. Start order is SPAN_ID_1, SPAN_ID_3, SPAN_ID_2; all
// three belong to the turn "turn-abc".
const TRACE_ID = "aabbccddeeff00112233445566778899";
const SPAN_ID_1 = "aabbccddeeff0011";
const SPAN_ID_2 = "aabbccddeeff0022";
const SPAN_ID_3 = "aabbccddeeff0033";
const PARENT_SPAN_ID = "aabbccddeeff0000";
const ACTIVE_TRACE_ID = "bbccddee00112233445566778899aabb";
const ACTIVE_SPAN_ID = "bbccddee00112233";

function makeOtlpFixture() {
  return {
    resourceSpans: [
      {
        resource: {
          // session_id + harness are trace-scoped: they live on the resource,
          // exactly as the Rust encoder emits them.
          attributes: [
            { key: "service.name", value: { stringValue: "gently" } },
            { key: "gently.session_id", value: { stringValue: "sess-abc" } },
            { key: "gently.harness", value: { stringValue: "claude-code" } },
          ],
        },
        scopeSpans: [
          {
            spans: [
              {
                traceId: TRACE_ID,
                spanId: SPAN_ID_1,
                parentSpanId: PARENT_SPAN_ID,
                name: "tool:bash",
                kind: 1,
                startTimeUnixNano: "1700000000000000000",
                endTimeUnixNano: "1700000001000000000",
                attributes: [
                  { key: "gently.tool_name", value: { stringValue: "Bash" } },
                  { key: "gently.tool_use_id", value: { stringValue: "tu_001" } },
                  { key: "gently.event", value: { stringValue: "PostToolUse" } },
                  { key: "gently.turn_id", value: { stringValue: "turn-abc" } },
                ],
                status: { code: 0 },
              },
              {
                traceId: TRACE_ID,
                spanId: SPAN_ID_2,
                name: "turn:1",
                kind: 0,
                startTimeUnixNano: "1700000003000000000",
                endTimeUnixNano: "1700000004000000000",
                attributes: [
                  { key: "gently.turn_id", value: { stringValue: "turn-abc" } },
                  { key: "gently.turn_ordinal", value: { stringValue: "1" } },
                ],
                status: { code: 2 },
              },
              {
                traceId: TRACE_ID,
                spanId: SPAN_ID_3,
                parentSpanId: PARENT_SPAN_ID,
                name: "hook:UserPromptSubmit",
                kind: 1,
                startTimeUnixNano: "1700000002500000000",
                endTimeUnixNano: "1700000002500000000",
                attributes: [
                  { key: "gently.hook.prompt_id", value: { stringValue: "turn-abc" } },
                  { key: "gently.prompt.bytes", value: { stringValue: "42" } },
                  { key: "gently.event", value: { stringValue: "UserPromptSubmit" } },
                ],
                status: { code: 0 },
              },
            ],
          },
        ],
      },
    ],
  };
}

function makeSingleSpanTrace(
  traceId: string,
  spanId: string,
  sessionId: string,
  start: string,
  end: string,
) {
  return {
    resourceSpans: [
      {
        resource: {
          attributes: [
            { key: "service.name", value: { stringValue: "gently" } },
            { key: "gently.session_id", value: { stringValue: sessionId } },
            { key: "gently.harness", value: { stringValue: "codex" } },
          ],
        },
        scopeSpans: [
          {
            spans: [
              {
                traceId,
                spanId,
                name: "turn:active",
                kind: 1,
                startTimeUnixNano: start,
                endTimeUnixNano: end,
                attributes: [],
                status: { code: 1 },
              },
            ],
          },
        ],
      },
    ],
  };
}

beforeEach(async () => {
  // Vitest 4 isolates storage per file. Reset every test explicitly so data and
  // authorization assertions do not depend on execution order.
  await resetDatabase(env.DB);

  // Seed a fresh baseline for every test; POST fixtures use these same IDs.
  await SELF.fetch("https://x/v1/traces?tenant_id=personal", {
    method: "POST",
    headers: { Authorization: BEARER, "Content-Type": "application/json" },
    body: JSON.stringify(makeOtlpFixture()),
  });
});

describe("POST /v1/traces?tenant_id=personal", () => {
  it("accepts a valid OTLP payload with correct bearer and inserts spans", async () => {
    const res = await SELF.fetch("https://x/v1/traces?tenant_id=personal", {
      method: "POST",
      headers: {
        Authorization: BEARER,
        "Content-Type": "application/json",
      },
      body: JSON.stringify(makeOtlpFixture()),
    });

    expect(res.status).toBe(200);
    const body = await res.json<{ partialSuccess: Record<string, unknown>; httpProtocol: string }>();
    expect(body).toEqual({ partialSuccess: {}, httpProtocol: "unknown" });

    const countResult = await env.DB.prepare("SELECT COUNT(*) AS n FROM spans").first<{
      n: number;
    }>();
    expect(countResult?.n).toBe(3);
  });

  it("re-posting identical spans is idempotent (INSERT OR REPLACE)", async () => {
    await SELF.fetch("https://x/v1/traces?tenant_id=personal", {
      method: "POST",
      headers: {
        Authorization: BEARER,
        "Content-Type": "application/json",
      },
      body: JSON.stringify(makeOtlpFixture()),
    });

    const countResult = await env.DB.prepare("SELECT COUNT(*) AS n FROM spans").first<{
      n: number;
    }>();
    expect(countResult?.n).toBe(3);
  });

  it("rejects with 401 when Authorization header is missing", async () => {
    const res = await SELF.fetch("https://x/v1/traces?tenant_id=personal", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(makeOtlpFixture()),
    });

    expect(res.status).toBe(401);
    expect(res.headers.get("Cache-Control")).toBe("no-store");
    expect(res.headers.get("X-Content-Type-Options")).toBe("nosniff");
  });

  it("rejects with 401 when bearer token is wrong", async () => {
    const res = await SELF.fetch("https://x/v1/traces?tenant_id=personal", {
      method: "POST",
      headers: {
        Authorization: "Bearer wrong-token",
        "Content-Type": "application/json",
      },
      body: JSON.stringify(makeOtlpFixture()),
    });

    expect(res.status).toBe(401);
  });

  it("rejects even Bearer blank when Worker host secret is empty", async () => {
    const res = await worker.fetch(
      new Request("https://x/v1/query?tenant_id=personal&op=traces", {
        headers: { Authorization: "Bearer " },
      }),
      { DB: env.DB, GENTLY_HOSTS: "" } satisfies Env,
    );

    expect(res.status).toBe(401);
  });
});

describe("idempotent-monotonic ingest", () => {
  it("keeps merge statements compact for batched backlog drains", async () => {
    const queries: string[] = [];
    const db = {
      prepare(query: string) { queries.push(query); return env.DB.prepare(query); },
      batch: env.DB.batch.bind(env.DB),
    } as D1Database;
    await insertSpans({...env, DB: db}, "personal", "mac-main", flatten(makeOtlpFixture(), {tenant_id:"personal", device_id:"mac-main", capabilities:["ingest", "read"]}));
    const upserts = queries.filter(query => query.includes("INSERT INTO spans"));
    expect(upserts).toHaveLength(3);
    for (const query of upserts) {
      expect(new TextEncoder().encode(query).length).toBeLessThan(10_000);
      expect(query.match(/json_each/g)?.length ?? 0).toBeLessThanOrEqual(12);
    }
  });
  function spanPayload(
    spanId: string,
    traceId: string,
    start: string,
    end: string,
    statusCode: number,
    event: string,
    parentSpanId?: string,
  ) {
    return {
      resourceSpans: [
        {
          resource: { attributes: [{ key: "gently.harness", value: { stringValue: "codex" } }] },
          scopeSpans: [
            {
              spans: [
                {
                  traceId, spanId, parentSpanId,
                  name: "turn:1", kind: 1,
                  startTimeUnixNano: start, endTimeUnixNano: end,
                  attributes: [{ key: "gently.event", value: { stringValue: event } }],
                  status: { code: statusCode },
                },
              ],
            },
          ],
        },
      ],
    };
  }
  const post = (body: unknown) =>
    SELF.fetch("https://x/v1/traces?tenant_id=personal", {
      method: "POST",
      headers: { Authorization: BEARER, "Content-Type": "application/json" },
      body: JSON.stringify(body),
    });
  const readSpan = (id: string) =>
    env.DB.prepare(
      "SELECT start_unix_nano, end_unix_nano, status, attrs_json FROM spans WHERE span_id = ?",
    )
      .bind(id)
      .first<{ start_unix_nano: string; end_unix_nano: string; status: number; attrs_json: string }>();

  it("a later-delivered provisional report cannot revert a finalized span", async () => {
    const S = "1111111111111111";
    const T = "11111111111111111111111111111111";
    // finalized first ...
    await post(spanPayload(S, T, "1700000000000000000", "1700000005000000000", 1, "PostToolUse"));
    // ... then a stale/retried provisional (end == start, unset status) arrives LATE
    await post(spanPayload(S, T, "1700000000000000000", "1700000000000000000", 0, "PreToolUse"));
    const row = await readSpan(S);
    expect(row?.end_unix_nano).toBe("1700000005000000000"); // latest end kept, not reverted
    expect(row?.status).toBe(1); // content from the finalized (latest-ending) report
    expect(row?.attrs_json).toContain("PostToolUse");
    expect(row?.attrs_json).not.toContain("PreToolUse");
  });

  it("delayed turn:* open arriving after Stop close preserves open-side prompt attrs", async () => {
    const S = "1111111111111199";
    const T = "11111111111111111111111111111199";
    const stopClose = spanPayload(S, T, "1700000000000000000", "1700000005000000000", 1, "Stop");
    stopClose.resourceSpans[0].scopeSpans[0].spans[0].attributes.push(
      { key: "gently.assistant.bytes", value: { stringValue: "120" } },
    );
    await post(stopClose);
    const delayedOpen = spanPayload(S, T, "1700000000000000000", "1700000000000000000", 0, "UserPromptSubmit");
    delayedOpen.resourceSpans[0].scopeSpans[0].spans[0].attributes.push(
      { key: "gently.prompt.bytes", value: { stringValue: "55" } },
      { key: "gently.prompt.raw_ref", value: { stringValue: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb" } },
    );
    expect((await post(delayedOpen)).status).toBe(200);
    const row = await readSpan(S);
    expect(row?.end_unix_nano).toBe("1700000005000000000");
    expect(row?.status).toBe(1);
    expect(row?.attrs_json).toContain("Stop");
    expect(row?.attrs_json).not.toContain("UserPromptSubmit");
    expect(row?.attrs_json).toContain("gently.prompt.raw_ref");
    expect(row?.attrs_json).toContain("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
    expect(row?.attrs_json).toContain("gently.assistant.bytes");
  });

  it("a resume re-emit keeps the earliest start (session origin) and latest end", async () => {
    const S = "2222222222222222";
    const T = "22222222222222222222222222222222";
    // original open at the session origin ...
    await post(spanPayload(S, T, "1700000100000000000", "1700000100000000000", 0, "SessionStart"));
    // ... then a resume re-emits the SAME root much later (the bug: start shoved forward)
    await post(spanPayload(S, T, "1700009999000000000", "1700009999000000000", 0, "SessionStart"));
    const row = await readSpan(S);
    expect(row?.start_unix_nano).toBe("1700000100000000000"); // earliest origin preserved
    expect(row?.end_unix_nano).toBe("1700009999000000000"); // latest activity
  });

  it("runtime tool duration survives provisional delivery and replay in either order", async () => {
    const T = "33333333333333333333333333333333";
    const toolPayload = (id: string, closed: boolean) => {
      const body = spanPayload(id, T, closed ? "1700000000200000000" : "1700000000000000000",
        closed ? "1700000000300000000" : "1700000000000000000", closed ? 2 : 0,
        closed ? "PostToolUseFailure" : "PreToolUse");
      const span = body.resourceSpans[0].scopeSpans[0].spans[0];
      span.name = "TimedTool";
      span.kind = 3;
      span.attributes.push({key: "gently.tool_name", value: {stringValue: "TimedTool"}},
        {key: "gently.tool_state", value: {stringValue: closed ? "closed" : "open"}});
      if (closed) span.attributes.push({key: "gently.tool_duration_ms", value: {stringValue: "100"}});
      return body;
    };
    for (const [id, order] of [["3333333333333301", [false, true, false]], ["3333333333333302", [true, false, true]]] as const) {
      for (const closed of order) expect((await post(toolPayload(id, closed))).status).toBe(200);
      const row = await readSpan(id);
      expect(row?.start_unix_nano).toBe("1700000000200000000");
      expect(row?.end_unix_nano).toBe("1700000000300000000");
      expect(row?.status).toBe(2);
      expect(row?.attrs_json).toContain("closed");
    }
    const res = await SELF.fetch("https://x/v1/query?tenant_id=personal&op=stats", {headers: {Authorization: BEARER}});
    const rows = await res.json<Array<{tool_name: string; span_count: number; avg_duration_ms: number}>>();
    expect(rows.find(r => r.tool_name === "TimedTool")).toMatchObject({span_count: 2, avg_duration_ms: 100});
  });

  it("unfinished tool invocations count once but do not dilute completed duration averages", async () => {
    const T = "44444444444444444444444444444444";
    const toolPayload = (id: string, closed: boolean) => {
      const body = spanPayload(id, T, "1700000000000000000",
        closed ? "1700000000100000000" : "1700000000000000000", 0,
        closed ? "PostToolUse" : "PreToolUse");
      const span = body.resourceSpans[0].scopeSpans[0].spans[0];
      span.name = "OpaqueTool";
      span.kind = 3;
      span.attributes.push({key: "gently.tool_name", value: {stringValue: "OpaqueTool"}},
        {key: "gently.tool_state", value: {stringValue: closed ? "closed" : "open"}});
      return body;
    };
    await post(toolPayload("4444444444444401", false));
    await post(toolPayload("4444444444444401", false));
    let res = await SELF.fetch("https://x/v1/query?tenant_id=personal&op=stats", {headers: {Authorization: BEARER}});
    let rows = await res.json<Array<{tool_name: string; span_count: number; avg_duration_ms: number | null}>>();
    expect(rows.find(r => r.tool_name === "OpaqueTool")).toMatchObject({span_count: 1, avg_duration_ms: null});
    await post(toolPayload("4444444444444402", true));
    res = await SELF.fetch("https://x/v1/query?tenant_id=personal&op=stats", {headers: {Authorization: BEARER}});
    rows = await res.json();
    expect(rows.find(r => r.tool_name === "OpaqueTool")).toMatchObject({span_count: 2, avg_duration_ms: 100});
  });

  it("a delayed open can recover a missing tool start without reverting completion", async () => {
    const id = "5555555555555501";
    const T = "55555555555555555555555555555555";
    const body = (closed: boolean) => {
      const payload = spanPayload(id, T, closed ? "1700000000200000000" : "1700000000000000000",
        closed ? "1700000000200000000" : "1700000000000000000", 0,
        closed ? "PostToolUse" : "PreToolUse");
      const span = payload.resourceSpans[0].scopeSpans[0].spans[0];
      span.name = "DelayedTool";
      span.kind = 3;
      span.attributes.push({key: "gently.tool_name", value: {stringValue: "DelayedTool"}},
        {key: "gently.tool_state", value: {stringValue: closed ? "closed" : "open"}});
      return payload;
    };
    await post(body(true));
    await post(body(false));
    const row = await readSpan(id);
    expect(row?.start_unix_nano).toBe("1700000000000000000");
    expect(row?.end_unix_nano).toBe("1700000000200000000");
    expect(row?.attrs_json).toContain("closed");
  });

  it("classifies duplicated imported tool attributes consistently on insert and replay", async () => {
    const id = "6666666666666601";
    const T = "66666666666666666666666666666666";
    const open = spanPayload(id, T, "1700000000000000000", "1700000000000000000", 0, "PreToolUse");
    const closed = spanPayload(id, T, "1700000000200000000", "1700000000300000000", 2, "PostToolUseFailure");
    for (const payload of [open, closed]) {
      const span = payload.resourceSpans[0].scopeSpans[0].spans[0];
      span.name = "ImportedTool";
      span.kind = 3;
      span.attributes.push({key: "gently.tool_name", value: {stringValue: "ImportedTool"}},
        {key: "gently.tool_state", value: {stringValue: payload === open ? "open" : "closed"}});
    }
    const attrs = closed.resourceSpans[0].scopeSpans[0].spans[0].attributes;
    attrs.unshift({key: "gently.event", value: {stringValue: "PreToolUse"}},
      {key: "gently.tool_state", value: {stringValue: "open"}});
    attrs.push({key: "gently.tool_duration_ms", value: {stringValue: "100"}});
    await post(open);
    await post(closed);
    await post(open);
    const row = await readSpan(id);
    expect(row?.start_unix_nano).toBe("1700000000200000000");
    expect(row?.end_unix_nano).toBe("1700000000300000000");
    expect(row?.status).toBe(2);
    const res = await SELF.fetch("https://x/v1/query?tenant_id=personal&op=stats", {headers: {Authorization: BEARER}});
    const rows = await res.json<Array<{tool_name: string; avg_duration_ms: number | null}>>();
    expect(rows.find(r => r.tool_name === "ImportedTool")?.avg_duration_ms).toBe(100);
  });
});

describe("GET /v1/query", () => {
  it("legacy permission markers remain queryable without inflating tool counts or failures", async () => {
    const T = "77777777777777777777777777777777";
    const common = {traceId:T, name:"LegacyRollupTool", kind:3,
      startTimeUnixNano:"1700000000000000000", endTimeUnixNano:"1700000000100000000"};
    const toolAttrs = [{key:"gently.tool_name",value:{stringValue:"LegacyRollupTool"}},
      {key:"gently.tool_use_id",value:{stringValue:"legacy-call"}}];
    const report = (id: string, event: string, status: number, marker: boolean) => ({
      ...common, spanId:id, name:marker ? event : common.name, kind:marker ? 1 : 3,
      endTimeUnixNano:marker ? common.startTimeUnixNano : common.endTimeUnixNano,
      status:{code:status}, attributes:[...toolAttrs,{key:"gently.event",value:{stringValue:event}}],
    });
    const ingest = await SELF.fetch("https://x/v1/traces?tenant_id=personal", {method:"POST",
      headers:{Authorization:BEARER,"Content-Type":"application/json"},
      body:JSON.stringify({resourceSpans:[{resource:{attributes:[{key:"gently.session_id",value:{stringValue:"legacy-permissions"}}]},scopeSpans:[{spans:[
        report("7777777777777701","PostToolUseFailure",2,false),
        report("7777777777777702","PermissionRequest",0,true),
        report("7777777777777703","PermissionDenied",2,true),
      ]}]}]}),
    });
    expect(ingest.status).toBe(200);
    const statsRes = await SELF.fetch("https://x/v1/query?tenant_id=personal&op=stats",{headers:{Authorization:BEARER}});
    const groups = await statsRes.json<Array<{tool_name:string;span_count:number;error_count:number;avg_duration_ms:number}>>();
    expect(groups.find(r => r.tool_name === "LegacyRollupTool")).toMatchObject({span_count:1,error_count:1,avg_duration_ms:100});
    const tracesRes = await SELF.fetch("https://x/v1/query?tenant_id=personal&op=traces&session_id=legacy-permissions",{headers:{Authorization:BEARER}});
    const traces = await tracesRes.json<Array<{span_count:number;error_count:number}>>();
    expect(traces).toHaveLength(1);
    expect(traces[0]).toMatchObject({span_count:3,error_count:1});
    const traceRes = await SELF.fetch(`https://x/v1/query?tenant_id=personal&op=trace&trace_id=${T}`,{headers:{Authorization:BEARER}});
    const rows = await traceRes.json<Array<{name:string}>>();
    expect(rows.map(r => r.name)).toEqual(expect.arrayContaining(["PermissionRequest","PermissionDenied","LegacyRollupTool"]));
  });

  it("op=trace returns spans for a trace ordered by start", async () => {
    const res = await SELF.fetch(
      `https://x/v1/query?tenant_id=personal&op=trace&trace_id=${TRACE_ID}`,
      {
        headers: { Authorization: BEARER },
      },
    );

    expect(res.status).toBe(200);
    expect(res.headers.get("Cache-Control")).toBe("no-store");
    expect(res.headers.get("X-Content-Type-Options")).toBe("nosniff");
    const rows = await res.json<Array<{ span_id: string; trace_id: string }>>();
    expect(rows.length).toBe(3);
    const spanIds = rows.map((r) => r.span_id);
    expect(spanIds).toContain(SPAN_ID_1);
    expect(spanIds).toContain(SPAN_ID_2);
    expect(spanIds).toContain(SPAN_ID_3);
  });

  it("op=trace derives effective_end from descendants for a provisional parent", async () => {
    // A Codex-style session root that never closed (end == start), with a child
    // tool that ran later. The stored root width is zero; the derived effective
    // end must reach the child's end. nanos exceed 2^53 - assert as strings.
    const EFF_TRACE = "ddeeff00112233445566778899aabbcc";
    const ROOT = "ddeeff0011223300";
    const CHILD = "ddeeff0011223311";
    const ROOT_START = "1700000100000000000";
    const CHILD_END = "1700000900000000000";
    await SELF.fetch("https://x/v1/traces?tenant_id=personal", {
      method: "POST",
      headers: { Authorization: BEARER, "Content-Type": "application/json" },
      body: JSON.stringify({
        resourceSpans: [
          {
            resource: {
              attributes: [
                { key: "gently.session_id", value: { stringValue: "sess-eff" } },
                { key: "gently.harness", value: { stringValue: "codex" } },
              ],
            },
            scopeSpans: [
              {
                spans: [
                  {
                    traceId: EFF_TRACE,
                    spanId: ROOT,
                    name: "session",
                    kind: 1,
                    startTimeUnixNano: ROOT_START,
                    endTimeUnixNano: ROOT_START, // provisional: never finalized
                    status: { code: 0 },
                  },
                  {
                    traceId: EFF_TRACE,
                    spanId: CHILD,
                    parentSpanId: ROOT,
                    name: "Bash",
                    kind: 3,
                    startTimeUnixNano: "1700000200000000000",
                    endTimeUnixNano: CHILD_END,
                    attributes: [{ key: "gently.tool_name", value: { stringValue: "Bash" } }],
                    status: { code: 1 },
                  },
                ],
              },
            ],
          },
        ],
      }),
    });

    const res = await SELF.fetch(`https://x/v1/query?tenant_id=personal&op=trace&trace_id=${EFF_TRACE}`, {
      headers: { Authorization: BEARER },
    });
    expect(res.status).toBe(200);
    const rows = await res.json<
      Array<{ span_id: string; end_unix_nano: string | null; effective_end_unix_nano: string }>
    >();
    const root = rows.find((r) => r.span_id === ROOT)!;
    const child = rows.find((r) => r.span_id === CHILD)!;
    // Root's stored end is still provisional, but its derived end reaches the child.
    expect(root.end_unix_nano).toBe(ROOT_START);
    expect(root.effective_end_unix_nano).toBe(CHILD_END);
    // A finalized leaf is unaffected: its effective end is its own end.
    expect(child.effective_end_unix_nano).toBe(CHILD_END);
  });

  it("op=trace leaves a finalized parent's end untouched (no provisional recursion)", async () => {
    // A finalized parent (end > start) that ends AFTER its child must keep its
    // own end - it is NOT anchored, so the recursion never runs for it. This
    // guards the fix that anchors recursion only on provisional spans.
    const FT = "eeff00112233445566778899aabbccdd";
    const P = "eeff001122334400";
    const C = "eeff001122334411";
    const P_END = "1700001000000000000"; // parent ends last
    await SELF.fetch("https://x/v1/traces?tenant_id=personal", {
      method: "POST",
      headers: { Authorization: BEARER, "Content-Type": "application/json" },
      body: JSON.stringify({
        resourceSpans: [
          {
            resource: { attributes: [{ key: "gently.harness", value: { stringValue: "claude-code" } }] },
            scopeSpans: [
              {
                spans: [
                  {
                    traceId: FT, spanId: P, name: "session", kind: 1,
                    startTimeUnixNano: "1700000500000000000", endTimeUnixNano: P_END,
                    status: { code: 1 },
                  },
                  {
                    traceId: FT, spanId: C, parentSpanId: P, name: "turn:1", kind: 1,
                    startTimeUnixNano: "1700000600000000000", endTimeUnixNano: "1700000700000000000",
                    status: { code: 1 },
                  },
                ],
              },
            ],
          },
        ],
      }),
    });
    const res = await SELF.fetch(`https://x/v1/query?tenant_id=personal&op=trace&trace_id=${FT}`, {
      headers: { Authorization: BEARER },
    });
    const rows = await res.json<Array<{ span_id: string; effective_end_unix_nano: string }>>();
    const parent = rows.find((r) => r.span_id === P)!;
    expect(parent.effective_end_unix_nano).toBe(P_END); // own end, not the child's earlier end
  });

  it("op=trace derives a provisional non-root turn from its direct children", async () => {
    // A finalized session root, a provisional (interrupted) turn under it, and a
    // finalized tool under the turn. The turn must take its child's end.
    const FT = "ff00112233445566778899aabbccddee";
    const ROOT = "ff0011223344aa00";
    const TURN = "ff0011223344aa11"; // provisional: end == start
    const TOOL = "ff0011223344aa22";
    const TURN_START = "1700002000000000000";
    const TOOL_END = "1700002800000000000";
    await SELF.fetch("https://x/v1/traces?tenant_id=personal", {
      method: "POST",
      headers: { Authorization: BEARER, "Content-Type": "application/json" },
      body: JSON.stringify({
        resourceSpans: [
          {
            resource: { attributes: [{ key: "gently.harness", value: { stringValue: "codex" } }] },
            scopeSpans: [
              {
                spans: [
                  { traceId: FT, spanId: ROOT, name: "session", kind: 1, startTimeUnixNano: "1700002000000000000", endTimeUnixNano: "1700003000000000000", status: { code: 1 } },
                  { traceId: FT, spanId: TURN, parentSpanId: ROOT, name: "turn:1", kind: 1, startTimeUnixNano: TURN_START, endTimeUnixNano: TURN_START, status: { code: 0 } },
                  { traceId: FT, spanId: TOOL, parentSpanId: TURN, name: "Bash", kind: 3, startTimeUnixNano: "1700002100000000000", endTimeUnixNano: TOOL_END, status: { code: 1 } },
                ],
              },
            ],
          },
        ],
      }),
    });
    const res = await SELF.fetch(`https://x/v1/query?tenant_id=personal&op=trace&trace_id=${FT}`, {
      headers: { Authorization: BEARER },
    });
    const rows = await res.json<Array<{ span_id: string; effective_end_unix_nano: string }>>();
    const turn = rows.find((r) => r.span_id === TURN)!;
    expect(turn.effective_end_unix_nano).toBe(TOOL_END); // reaches its tool child, not stuck at start
  });

  it("op=trace derives effective_start when a turn opens AFTER its own children", async () => {
    // The Codex shape: a tool keyed to a turn starts before that turn's span
    // (UserPromptSubmit/Stop land late). The turn's effective_start must reach
    // back to its earliest child so the child nests within it.
    const FT = "00112233445566778899aabbccddeeff";
    const ROOT = "00112233445566aa";
    const TURN = "00112233445566bb"; // opens late
    const TOOL = "00112233445566cc"; // starts before the turn
    const TOOL_START = "1700004000000000000";
    const TURN_START = "1700004500000000000"; // 500s AFTER its tool
    await SELF.fetch("https://x/v1/traces?tenant_id=personal", {
      method: "POST",
      headers: { Authorization: BEARER, "Content-Type": "application/json" },
      body: JSON.stringify({
        resourceSpans: [
          {
            resource: { attributes: [{ key: "gently.harness", value: { stringValue: "codex" } }] },
            scopeSpans: [
              {
                spans: [
                  { traceId: FT, spanId: ROOT, name: "session", kind: 1, startTimeUnixNano: "1700004000000000000", endTimeUnixNano: "1700004000000000000", status: { code: 0 } },
                  { traceId: FT, spanId: TURN, parentSpanId: ROOT, name: "turn:6", kind: 1, startTimeUnixNano: TURN_START, endTimeUnixNano: "1700004600000000000", status: { code: 1 } },
                  { traceId: FT, spanId: TOOL, parentSpanId: TURN, name: "Bash", kind: 3, startTimeUnixNano: TOOL_START, endTimeUnixNano: "1700004550000000000", status: { code: 1 } },
                ],
              },
            ],
          },
        ],
      }),
    });
    const res = await SELF.fetch(`https://x/v1/query?tenant_id=personal&op=trace&trace_id=${FT}`, {
      headers: { Authorization: BEARER },
    });
    const rows = await res.json<Array<{ span_id: string; effective_start_unix_nano: string }>>();
    const turn = rows.find((r) => r.span_id === TURN)!;
    const root = rows.find((r) => r.span_id === ROOT)!;
    expect(turn.effective_start_unix_nano).toBe(TOOL_START); // reaches back to its earliest child
    expect(root.effective_start_unix_nano).toBe(TOOL_START); // session root = trace min
  });

  it("a resumed session root (end != start) still spans the whole trace", async () => {
    // Monotonic ingest sets a resumed root's end to the latest SessionStart, so
    // end != start even though it never truly closed. effective_end must still be
    // the trace max (a child ending later), not the stale stored end.
    const FT = "aa00112233445566778899aabbccddff";
    const ROOT = "aa001122334455a0";
    const TOOL = "aa001122334455a1";
    const ROOT_START = "1700005000000000000";
    const ROOT_STORED_END = "1700005100000000000"; // last SessionStart (looks "finalized")
    const TOOL_END = "1700005900000000000"; // a child ran well past the root's stored end
    await SELF.fetch("https://x/v1/traces?tenant_id=personal", {
      method: "POST",
      headers: { Authorization: BEARER, "Content-Type": "application/json" },
      body: JSON.stringify({
        resourceSpans: [
          {
            resource: { attributes: [{ key: "gently.harness", value: { stringValue: "codex" } }] },
            scopeSpans: [
              {
                spans: [
                  { traceId: FT, spanId: ROOT, name: "session", kind: 1, startTimeUnixNano: ROOT_START, endTimeUnixNano: ROOT_STORED_END, status: { code: 0 } },
                  { traceId: FT, spanId: TOOL, parentSpanId: ROOT, name: "Bash", kind: 3, startTimeUnixNano: "1700005200000000000", endTimeUnixNano: TOOL_END, status: { code: 1 } },
                ],
              },
            ],
          },
        ],
      }),
    });
    const res = await SELF.fetch(`https://x/v1/query?tenant_id=personal&op=trace&trace_id=${FT}`, {
      headers: { Authorization: BEARER },
    });
    const rows = await res.json<Array<{ span_id: string; effective_end_unix_nano: string }>>();
    const root = rows.find((r) => r.span_id === ROOT)!;
    expect(root.effective_end_unix_nano).toBe(TOOL_END); // trace max, not the stale stored end
  });

  it("op=traces returns aggregated trace with correct span_count", async () => {
    const res = await SELF.fetch("https://x/v1/query?tenant_id=personal&op=traces", {
      headers: { Authorization: BEARER },
    });

    expect(res.status).toBe(200);
    const rows = await res.json<
      Array<{ trace_id: string; span_count: number; error_count: number }>
    >();

    const found = rows.find((r) => r.trace_id === TRACE_ID) as
      | { trace_id: string; span_count: number; error_count: number; session_id?: string; harness?: string }
      | undefined;
    expect(found).toBeDefined();
    expect(found?.span_count).toBe(3);
    // trace-scoped attrs lifted from the resource, not the span
    expect(found?.session_id).toBe("sess-abc");
    expect(found?.harness).toBe("claude-code");
    // The only status=2 span here is the turn (a StopFailure), which has no
    // tool_name - error_count counts failed TOOL calls only, so it is 0.
    expect(found?.error_count).toBe(0);
  });

  it("op=traces error_count counts failed tool calls, not StopFailure turns", async () => {
    // A turn that aborts (StopFailure) and a tool call that fails both carry
    // status=2. Only the tool failure is an "error" for the summary count.
    const traceId = "cccccccccccccccccccccccccccccccc";
    const sess = "sess-errcount";
    const fixture = {
      resourceSpans: [
        {
          resource: {
            attributes: [
              { key: "service.name", value: { stringValue: "gently" } },
              { key: "gently.session_id", value: { stringValue: sess } },
              { key: "gently.harness", value: { stringValue: "claude-code" } },
            ],
          },
          scopeSpans: [
            {
              spans: [
                {
                  traceId,
                  spanId: "c0000000000000a1",
                  name: "tool:bash",
                  kind: 1,
                  startTimeUnixNano: "1700000010000000000",
                  endTimeUnixNano: "1700000011000000000",
                  attributes: [
                    { key: "gently.tool_name", value: { stringValue: "Bash" } },
                  ],
                  status: { code: 2 }, // failed tool call → counts
                },
                {
                  traceId,
                  spanId: "c0000000000000a2",
                  name: "turn:7",
                  kind: 0,
                  startTimeUnixNano: "1700000012000000000",
                  endTimeUnixNano: "1700000013000000000",
                  attributes: [],
                  status: { code: 2 }, // StopFailure turn → must NOT count
                },
              ],
            },
          ],
        },
      ],
    };

    await SELF.fetch("https://x/v1/traces?tenant_id=personal", {
      method: "POST",
      headers: { Authorization: BEARER, "Content-Type": "application/json" },
      body: JSON.stringify(fixture),
    });

    const res = await SELF.fetch(`https://x/v1/query?tenant_id=personal&op=traces&session_id=${sess}`, {
      headers: { Authorization: BEARER },
    });
    expect(res.status).toBe(200);
    const rows = await res.json<Array<{ trace_id: string; error_count: number }>>();
    const found = rows.find((r) => r.trace_id === traceId);
    expect(found?.error_count).toBe(1);
  });

  it("op=traces filters by session_id and orders by start ascending", async () => {
    const res = await SELF.fetch(
      "https://x/v1/query?tenant_id=personal&op=traces&session_id=sess-abc&order=start_asc",
      {
        headers: { Authorization: BEARER },
      },
    );

    expect(res.status).toBe(200);
    const rows = await res.json<Array<{ trace_id: string; session_id: string }>>();
    expect(rows).toEqual(
      expect.arrayContaining([
        expect.objectContaining({ trace_id: TRACE_ID, session_id: "sess-abc" }),
      ]),
    );
  });

  it("op=traces supports last_activity ordering", async () => {
    await SELF.fetch("https://x/v1/traces?tenant_id=personal", {
      method: "POST",
      headers: { Authorization: BEARER, "Content-Type": "application/json" },
      body: JSON.stringify(
        makeSingleSpanTrace(
          ACTIVE_TRACE_ID,
          ACTIVE_SPAN_ID,
          "sess-active",
          "1699999990000000000",
          "1700000010000000000",
        ),
      ),
    });

    const res = await SELF.fetch("https://x/v1/query?tenant_id=personal&op=traces&order=last_activity&limit=1", {
      headers: { Authorization: BEARER },
    });

    expect(res.status).toBe(200);
    const rows = await res.json<Array<{ trace_id: string; last_activity: string }>>();
    expect(rows).toEqual([
      expect.objectContaining({
        trace_id: ACTIVE_TRACE_ID,
        last_activity: "1700000010000000000",
      }),
    ]);
  });

  it("op=spans returns filtered spans by trace_id", async () => {
    const res = await SELF.fetch(
      `https://x/v1/query?tenant_id=personal&op=spans&trace_id=${TRACE_ID}`,
      {
        headers: { Authorization: BEARER },
      },
    );

    expect(res.status).toBe(200);
    const rows = await res.json<Array<{ span_id: string }>>();
    expect(rows.length).toBe(3);
  });

  it("op=spans supports indexed filters and explicit order", async () => {
    const res = await SELF.fetch(
      `https://x/v1/query?tenant_id=personal&op=spans&trace_id=${TRACE_ID}&session_id=sess-abc&harness=claude-code&order=start_asc`,
      {
        headers: { Authorization: BEARER },
      },
    );

    expect(res.status).toBe(200);
    const rows = await res.json<Array<{ span_id: string }>>();
    expect(rows.map((r) => r.span_id)).toEqual([SPAN_ID_1, SPAN_ID_3, SPAN_ID_2]);

    const statusRes = await SELF.fetch("https://x/v1/query?tenant_id=personal&op=spans&status=2&kind=0&name=turn:1", {
      headers: { Authorization: BEARER },
    });
    expect(statusRes.status).toBe(200);
    const statusRows = await statusRes.json<Array<{ span_id: string }>>();
    expect(statusRows.map((r) => r.span_id)).toEqual([SPAN_ID_2]);
  });

  it("op=stats returns per-tool stats", async () => {
    const res = await SELF.fetch("https://x/v1/query?tenant_id=personal&op=stats", {
      headers: { Authorization: BEARER },
    });

    expect(res.status).toBe(200);
    const rows = await res.json<Array<{ tool_name: string; span_count: number }>>();
    const bashStat = rows.find((r) => r.tool_name === "Bash");
    expect(bashStat).toBeDefined();
    expect(bashStat?.span_count).toBe(1);
  });

  it("op=stats accepts trace_id and turn_id filters", async () => {
    const q = (qs: string) => SELF.fetch(`https://x/v1/query?tenant_id=personal&op=stats${qs}`, { headers: { Authorization: BEARER } });
    const scoped = await (await q("&turn_id=turn-abc")).json<Array<{ tool_name: string; span_count: number }>>();
    expect(scoped).toEqual([expect.objectContaining({ tool_name: "Bash", span_count: 1 })]);
    const byTrace = await (await q(`&trace_id=${TRACE_ID}&turn_id=turn-abc`)).json<Array<{ tool_name: string }>>();
    expect(byTrace.map((r) => r.tool_name)).toEqual(["Bash"]);
    expect(await (await q("&trace_id=other")).json()).toEqual([]);
    expect(await (await q("&turn_id=other")).json()).toEqual([]);
    const tooLong = await q(`&trace_id=${"a".repeat(300)}`);
    expect(tooLong.status).toBe(400);
    expect(await tooLong.json()).toEqual({ error: "Invalid trace_id" });
  });

  it("op=spans filters by turn_id", async () => {
    const res = await SELF.fetch(`https://x/v1/query?tenant_id=personal&op=spans&turn_id=turn-abc&order=start_asc`, { headers: { Authorization: BEARER } });
    expect(res.status).toBe(200);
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

  it("unknown op returns 404", async () => {
    const res = await SELF.fetch("https://x/v1/query?tenant_id=personal&op=unknown", {
      headers: { Authorization: BEARER },
    });
    expect(res.status).toBe(404);
  });
});

describe("turn ids", () => {
  it("lifts gently.turn_id to turn_id, strips it from attrs_json, keeps hook fallbacks", async () => {
    const rows = (await env.DB.prepare("SELECT span_id, turn_id, attrs_json FROM spans ORDER BY span_id")
      .all<{ span_id: string; turn_id: string | null; attrs_json: string }>()).results;
    expect(rows).toHaveLength(3);
    for (const r of rows) expect(r.turn_id).toBe("turn-abc");
    expect(rows.find((r) => r.span_id === SPAN_ID_1)!.attrs_json).not.toContain("gently.turn_id");
    expect(rows.find((r) => r.span_id === SPAN_ID_2)!.attrs_json).toContain("gently.turn_ordinal");
    expect(rows.find((r) => r.span_id === SPAN_ID_3)!.attrs_json).toContain("gently.hook.prompt_id");
    // The column is a public query field, after tool_use_id.
    const res = await SELF.fetch(`https://x/v1/query?tenant_id=personal&op=trace&trace_id=${TRACE_ID}`, { headers: { Authorization: BEARER } });
    const keys = Object.keys((await res.json<Array<Record<string, unknown>>>())[0]);
    expect(keys.indexOf("turn_id")).toBe(keys.indexOf("tool_use_id") + 1);
  });

  it("prefers gently.turn_id over gently.prompt_id and ignores empty ids", () => {
    const span = (attrs: Array<[string, string]>) => ({
      traceId: TRACE_ID, spanId: SPAN_ID_1, name: "x", kind: 1, startTimeUnixNano: "1", status: { code: 0 },
      attributes: attrs.map(([key, v]) => ({ key, value: { stringValue: v } })),
    });
    const req = (attrs: Array<[string, string]>) => ({ resourceSpans: [{ resource: { attributes: [] }, scopeSpans: [{ spans: [span(attrs)] }] }] });
    const principal: Principal = { tenant_id: "personal", device_id: "mac-main", capabilities: ["ingest"] };
    expect(flatten(req([["gently.turn_id", "t1"], ["gently.prompt_id", "p1"]]), principal)[0].turn_id).toBe("t1");
    expect(flatten(req([["gently.prompt_id", "p1"], ["gently.hook.turn_id", "h1"]]), principal)[0].turn_id).toBe("p1");
    expect(flatten(req([["gently.turn_id", ""], ["gently.hook.turn_id", "h1"]]), principal)[0].turn_id).toBe("h1");
    expect(flatten(req([["gently.hook.turn_id", ""], ["gently.hook.prompt_id", "hp1"]]), principal)[0].turn_id).toBe("hp1");
    // Claude's turn is its prompt id; a receipt that also carries the message turn id keeps the prompt id.
    expect(flatten(req([["gently.hook.turn_id", "message-turn"], ["gently.hook.prompt_id", "hp1"]]), principal)[0].turn_id).toBe("hp1");
    expect(flatten(req([["gently.turn_id", ""]]), principal)[0].turn_id).toBeNull();
    expect(flatten(req([]), principal)[0].turn_id).toBeNull();
  });
});

describe("op=turns", () => {
  const q = (qs: string) => SELF.fetch(`https://x/v1/query?tenant_id=personal&op=turns${qs}`, { headers: { Authorization: BEARER } });
  // Direct rows in the stored shape, as the C1 migration test writes them.
  const ins = (trace: string, span: string, parent: string | null, name: string, start: string, end: string | null, turn: string | null, attrs: unknown[] = []) =>
    env.DB.prepare(
      `INSERT INTO spans (tenant_id, span_id, source_device_id, trace_id, parent_span_id, name, kind,
         start_unix_nano, end_unix_nano, status, attrs_json, resource_json, ingested_unix_nano, turn_id)
       VALUES ('personal', ?1, 'mac-main', ?2, ?3, ?4, 1, ?5, ?6, 0, ?7, '[]', '0', ?8)`,
    ).bind(span, trace, parent, name, start, end, JSON.stringify(attrs), turn).run();
  type Turn = {
    turn_id: string; turn_span_id: string | null; name: string | null; parent_span_id: string | null; ordinal: number | null;
    start: string; end: string; span_count: number; tool_count: number; error_count: number; prompt_bytes: number | null;
    usage: unknown;
  };

  it("summarises one row per turn in a trace", async () => {
    const res = await q(`&trace_id=${TRACE_ID}`);
    expect(res.status).toBe(200);
    const rows = await res.json<Turn[]>();
    expect(rows).toEqual([{
      turn_id: "turn-abc", turn_span_id: SPAN_ID_2, name: "turn:1", parent_span_id: null, ordinal: 1,
      start: "1700000000000000000", end: "1700000004000000000",
      span_count: 3, tool_count: 1, error_count: 0, prompt_bytes: 42, usage: null,
    }]);
    await env.DB.prepare("UPDATE spans SET status = 2 WHERE span_id = ?").bind(SPAN_ID_1).run();
    expect((await (await q(`&trace_id=${TRACE_ID}`)).json<Turn[]>())[0].error_count).toBe(1);
  });

  it("lists a turn known only from hook receipts with a null turn span", async () => {
    await env.DB.prepare(`INSERT INTO spans (tenant_id, span_id, source_device_id, trace_id, name, kind, start_unix_nano, status, attrs_json, ingested_unix_nano, turn_id)
      VALUES ('personal','h000000000000001','mac-main','tr2','hook:UserPromptSubmit',1,'1',0,'[]','0','only-receipt')`).run();
    const rows = await (await q(`&trace_id=tr2`)).json<Turn[]>();
    expect(rows).toMatchObject([{ turn_id: "only-receipt", turn_span_id: null, name: null, parent_span_id: null, ordinal: null, span_count: 1, prompt_bytes: null }]);
  });

  it("parses ordinal from the name when gently.turn_ordinal is absent and repeats ordinals across agent scopes", async () => {
    // A root turn:2 and a subagent's turn:2 (parented to an agent span) share
    // the ordinal but not the turn id; neither carries gently.turn_ordinal.
    await ins("tr3", "r300000000000000", null, "session", "1700000000000000000", null, null);
    await ins("tr3", "g300000000000000", "r300000000000000", "agent:sub", "1700000000000000000", null, null);
    await ins("tr3", "t310000000000000", "r300000000000000", "turn:2", "1700000000000000000", "1700000000000000100", "root-2");
    await ins("tr3", "a310000000000000", "t310000000000000", "Bash", "1700000000000000010", "1700000000000000020", "root-2");
    await ins("tr3", "t320000000000000", "g300000000000000", "turn:2", "1700000000000000050", "1700000000000000080", "sub-2");
    await ins("tr3", "t330000000000000", "r300000000000000", "turn:x", "1700000000000000200", "1700000000000000210", "unparsable");
    const rows = await (await q(`&trace_id=tr3`)).json<Turn[]>();
    expect(rows).toEqual([
      {
        turn_id: "root-2", turn_span_id: "t310000000000000", name: "turn:2", parent_span_id: "r300000000000000", ordinal: 2,
        start: "1700000000000000000", end: "1700000000000000100", span_count: 2, tool_count: 0, error_count: 0, prompt_bytes: null, usage: null,
      },
      {
        turn_id: "sub-2", turn_span_id: "t320000000000000", name: "turn:2", parent_span_id: "g300000000000000", ordinal: 2,
        start: "1700000000000000050", end: "1700000000000000080", span_count: 1, tool_count: 0, error_count: 0, prompt_bytes: null, usage: null,
      },
      {
        turn_id: "unparsable", turn_span_id: "t330000000000000", name: "turn:x", parent_span_id: "r300000000000000", ordinal: null,
        start: "1700000000000000200", end: "1700000000000000210", span_count: 1, tool_count: 0, error_count: 0, prompt_bytes: null, usage: null,
      },
    ]);
    // An explicit gently.turn_ordinal outranks the name.
    await ins("tr3", "t340000000000000", "r300000000000000", "turn:9", "1700000000000000300", null, "explicit",
      [{ key: "gently.turn_ordinal", value: { stringValue: "4" } }]);
    expect((await (await q(`&trace_id=tr3`)).json<Turn[]>()).at(-1)).toMatchObject({ turn_id: "explicit", ordinal: 4 });
  });

  it("applies since/until, limit and order", async () => {
    // Three turns; a tool in turn "b" starts before b's turn span, so the
    // bound applies to the turn's aggregated start, not the turn span's.
    await ins("tr4", "t400000000000000", null, "turn:1", "1700000000000000000", "1700000000000000500", "a");
    await ins("tr4", "t410000000000000", null, "turn:2", "1700000000000001500", "1700000000000002000", "b");
    await ins("tr4", "a410000000000000", "t410000000000000", "Bash", "1700000000000001000", "1700000000000001200", "b");
    await ins("tr4", "t420000000000000", null, "turn:3", "1700000000000003000", "1700000000000003500", "c");
    const ids = async (qs: string) => (await (await q(`&trace_id=tr4${qs}`)).json<Turn[]>()).map((r) => r.turn_id);
    expect(await ids("")).toEqual(["a", "b", "c"]);
    expect(await ids("&since=1700000000000001000")).toEqual(["b", "c"]);
    expect(await ids("&since=1700000000000001001")).toEqual(["c"]);
    expect(await ids("&until=1700000000000001000")).toEqual(["a", "b"]);
    expect(await ids("&since=1700000000000001000&until=1700000000000001000")).toEqual(["b"]);
    expect(await ids("&limit=1&order=start_desc")).toEqual(["c"]);
    expect(await ids("&limit=2")).toEqual(["a", "b"]);
    expect(await ids("&order=start_desc")).toEqual(["c", "b", "a"]);
    expect(await ids("&limit=0")).toEqual(["a", "b", "c"]);
    const row = (await (await q("&trace_id=tr4&since=1700000000000001000&limit=1")).json<Turn[]>())[0];
    expect(row).toMatchObject({ turn_id: "b", start: "1700000000000001000", end: "1700000000000002000", span_count: 2 });
  });

  it("requires trace_id", async () => {
    expect((await q("")).status).toBe(400);
    expect((await q("&trace_id=")).status).toBe(400);
    expect((await q(`&trace_id=${"a".repeat(300)}`)).status).toBe(400);
  });

  it("returns an empty list for an absent trace and stays tenant-scoped", async () => {
    expect(await (await q("&trace_id=absent")).json()).toEqual([]);
    const other = await SELF.fetch(`https://x/v1/query?tenant_id=other&op=turns&trace_id=${TRACE_ID}`, { headers: { Authorization: "Bearer other-tenant-token" } });
    expect(other.status).toBe(200);
    expect(await other.json()).toEqual([]);
  });
});


describe("bounded trace pages", () => {
  const T = "9876543210abcdef9876543210abcdef";
  async function seed(count: number, turnOf: (i: number) => string | null = () => null) {
    const rows = Array.from({length: count}, (_, i) => ({
      tenant_id: "personal", device_id: "mac-main", trace_id: T,
      span_id: i.toString(16).padStart(16, "0"), parent_span_id: i ? "0000000000000000" : null,
      name: "synthetic", kind: 1, start_unix_nano: "1700000000000000000",
      end_unix_nano: String(1700000000000000000n + BigInt(i)), status: 0,
      session_id: "synthetic", harness: "codex", tool_name: null, tool_use_id: null, turn_id: turnOf(i),
      attrs_json: "[]", resource_json: "[]", ingested_unix_nano: "1700000000000000000"
    }));
    for (let i = 0; i < count; i += 32) await insertSpans(env, "personal", "mac-main", rows.slice(i, i + 32));
  }
  const decode = (cursor: string) => JSON.parse(atob(cursor.replace(/-/g, "+").replace(/_/g, "/"))) as Record<string, unknown>;
  const get = (extra = "") => SELF.fetch(`https://x/v1/query?tenant_id=personal&op=trace&trace_id=${T}&page=1${extra}`, {headers: {Authorization: BEARER}});
  const legacy = () => SELF.fetch(`https://x/v1/query?tenant_id=personal&op=trace&trace_id=${T}`, {headers: {Authorization: BEARER}});
  const ingest = async (body: unknown) => {
    const response = await SELF.fetch("https://x/v1/traces?tenant_id=personal", {method: "POST", headers: {Authorization: BEARER, "Content-Type": "application/json"}, body: JSON.stringify(body)});
    expect(response.status).toBe(200);
  };
  const span = (id: string, start: string) => makeSingleSpanTrace(T, id.padStart(16, "0"), "synthetic", start, start);
  type Page = {rows: Array<{span_id: string; start_unix_nano: string; effective_end_unix_nano: string}>; next_cursor: string | null; complete: boolean};
  async function readAll(extra = ""): Promise<{pages: string[][]; bytes: number[]}> {
    const pages: string[][] = []; const bytes: number[] = []; let cursor: string | null = null;
    do {
      const response = await get(`${extra}${cursor ? `&cursor=${cursor}` : ""}`);
      expect(response.status).toBe(200);
      const text = await response.text();
      const page = JSON.parse(text) as Page;
      pages.push(page.rows.map(row => row.span_id)); bytes.push(new TextEncoder().encode(text).byteLength);
      expect(page.complete).toBe(page.next_cursor === null);
      cursor = page.next_cursor;
    } while (cursor);
    return {pages, bytes};
  }

  it("reconstructs a long trace with timestamp ties and trace-wide root bounds", async () => {
    await seed(205);
    let cursor: string | null = null; const ids: string[] = [];
    for (let page = 0; page < 3; page++) {
      const res = await get(cursor ? `&cursor=${cursor}` : ""); expect(res.status).toBe(200);
      const body = await res.json() as Page;
      if (page === 0) expect(body.rows[0].effective_end_unix_nano).toBe("1700000000000000204");
      ids.push(...body.rows.map(row => row.span_id)); cursor = body.next_cursor;
      expect(body.complete).toBe(page === 2);
    }
    expect(ids).toHaveLength(205); expect(new Set(ids).size).toBe(205); expect(ids).toEqual([...ids].sort());
    // Unpaged clients keep their previous allowance: a complete array up to 10,000 rows / 8 MiB.
    const old = await legacy(); expect(old.status).toBe(200);
    expect((await old.json() as unknown[]).length).toBe(205);
  });

  it("orders by numeric time where text order differs", async () => {
    await ingest(span("b", "10")); await ingest(span("a", "9"));
    expect((await readAll("&limit=1")).pages).toEqual([["000000000000000a"], ["000000000000000b"]]);
  });

  it("orders and preserves full-range unsigned timestamps", async () => {
    const times = ["1", "99", "100", "9223372036854775807", "9223372036854775808", "18446744073709551615"];
    for (const [i, start] of times.entries()) await ingest(span(String(times.length - i), start));
    const found: string[] = []; let cursor: string | null = null;
    do {
      const page = await (await get(`&limit=1${cursor ? `&cursor=${cursor}` : ""}`)).json() as Page;
      expect(page.rows[0].effective_end_unix_nano).toBe(times.at(-1));
      found.push(page.rows[0].start_unix_nano); cursor = page.next_cursor;
    } while (cursor);
    expect(found).toEqual(times);
  });

  it("returns noncanonical starts, including negative ones, without a sentinel", async () => {
    await ingest(span("1", "-5")); await ingest(span("2", "1700000000000000000"));
    const response = await get(); expect(response.status).toBe(200);
    const page = await response.json() as Page;
    expect(page.complete).toBe(true);
    expect(page.rows.map(row => row.start_unix_nano).sort()).toEqual(["-5", "1700000000000000000"]);
    expect((await (await legacy()).json() as unknown[]).length).toBe(2);
  });

  it("returns the largest row ingest accepts on its own page", async () => {
    // Quotes double once on ingest and again in the response, so this ~1 MiB
    // request is the worst case: its row alone exceeds the 2 MiB page budget.
    const big = span("2", "2");
    const attribute = {key: "note", value: {stringValue: ""}};
    (big.resourceSpans[0].scopeSpans[0].spans[0] as {attributes: unknown[]}).attributes = [attribute];
    attribute.value.stringValue = "\"".repeat((1024 * 1024 - JSON.stringify(big).length) / 2 - 1);
    expect(new TextEncoder().encode(JSON.stringify(big)).byteLength).toBeLessThanOrEqual(1024 * 1024);
    await ingest(span("1", "1")); await ingest(big); await ingest(span("3", "3"));
    const {pages, bytes} = await readAll();
    expect(pages).toEqual([["0000000000000001"], ["0000000000000002"], ["0000000000000003"]]);
    expect(bytes[1]).toBeGreaterThan(2 * 1024 * 1024);
    expect(bytes[1]).toBeLessThan(8 * 1024 * 1024);
    expect((await (await legacy()).json() as unknown[]).length).toBe(3);
  });

  it("rejects a row beyond the lone-row budget without returning its payload", async () => {
    await seed(1);
    // Only a direct write can store this; ingest bounds requests to 1 MiB.
    await env.DB.prepare("UPDATE spans SET attrs_json = ? WHERE tenant_id = ? AND trace_id = ?").bind("synthetic-canary" + "\u0001".repeat(1_500_000), "personal", T).run();
    for (const response of [await get(), await legacy()]) {
      expect(response.status).toBe(413);
      expect(await response.text()).not.toContain("synthetic-canary");
    }
  });

  it("keeps pages within 2 MiB when roots carry long trace-wide bounds", async () => {
    await seed(100);
    await env.DB.prepare("UPDATE spans SET parent_span_id = NULL WHERE tenant_id = 'personal' AND trace_id = ?").bind(T).run();
    const longEnd = "9".repeat(400 * 1024);
    const child = makeSingleSpanTrace(T, "ffffffffffffffff", "synthetic", "2", longEnd);
    Object.assign(child.resourceSpans[0].scopeSpans[0].spans[0], {parentSpanId: "0000000000000000"});
    await ingest(child);
    const {pages, bytes} = await readAll();
    expect(pages.flat()).toHaveLength(101);
    expect(Math.max(...bytes)).toBeLessThanOrEqual(2 * 1024 * 1024);
  });

  it("returns 409 when a span moves before the cursor between pages", async () => {
    // The reviewer's scenario: a@10, b@20, c@30; page 1; c re-ingested at 5.
    for (const [id, start] of [["a", "10"], ["b", "20"], ["c", "30"]]) await ingest(span(id, start));
    const first = await (await get("&limit=1")).json() as Page;
    expect(first.rows.map(row => row.span_id)).toEqual(["000000000000000a"]);
    await ingest(span("c", "5"));
    const next = await get(`&limit=1&cursor=${first.next_cursor}`);
    expect(next.status).toBe(409);
    expect(await next.json()).toEqual({error: "Trace changed during pagination; repeat the query"});
  });

  it("returns 409 for a late early parent or a deletion between pages", async () => {
    for (const [id, start] of [["a", "10"], ["b", "20"], ["c", "30"]]) await ingest(span(id, start));
    for (const mutate of [
      () => ingest(span("e", "5")),
      () => env.DB.prepare("DELETE FROM spans WHERE tenant_id = 'personal' AND span_id = '000000000000000c'").run(),
    ]) {
      const first = await (await get("&limit=1")).json() as Page;
      await mutate();
      expect((await get(`&limit=1&cursor=${first.next_cursor}`)).status).toBe(409);
    }
  });

  it("keeps reading through appends and same-position merges", async () => {
    for (const [id, start] of [["a", "10"], ["b", "20"]]) await ingest(span(id, start));
    const first = await (await get("&limit=1")).json() as Page;
    await ingest(span("b", "20")); await ingest(span("a", "10")); await ingest(span("d", "40"));
    const generation = await env.DB.prepare("SELECT generation FROM trace_generations WHERE tenant_id = 'personal' AND trace_id = ?").bind(T).first();
    expect(generation).toBeNull();
    let cursor = first.next_cursor; const ids = first.rows.map(row => row.span_id);
    while (cursor) {
      const page = await (await get(`&limit=1&cursor=${cursor}`)).json() as Page;
      ids.push(...page.rows.map(row => row.span_id)); cursor = page.next_cursor;
    }
    expect(ids).toEqual(["000000000000000a", "000000000000000b", "000000000000000d"]);
  });

  it("rejects malformed, forged and cross-context cursors and invalid limits", async () => {
    await seed(3);
    for (const extra of ["&cursor=invalid", "&limit=0", "&limit=101", "&limit=2garbage"]) expect((await get(extra)).status).toBe(400);
    const page = await (await get("&limit=1")).json() as {next_cursor: string};
    const otherTrace = await SELF.fetch(`https://x/v1/query?tenant_id=personal&op=trace&trace_id=${TRACE_ID}&page=1&cursor=${page.next_cursor}`, {headers:{Authorization:BEARER}});
    expect(otherTrace.status).toBe(400);
    const decoded = JSON.parse(atob(page.next_cursor.replace(/-/g, "+").replace(/_/g, "/")));
    const encode = (cursor: unknown) => btoa(JSON.stringify(cursor)).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
    for (const forged of [{...decoded, tenant: "other"}, {...decoded, start: "abc"}, {...decoded, generation: "x"}, {...decoded, span: "missing"}]) {
      const response = await get(`&cursor=${encode(forged)}`);
      expect(response.status).toBe(400);
      expect(await response.json()).toEqual({error: "Invalid trace cursor"});
    }
    // Unknown fields are accepted but never copied into the next cursor.
    const next = await (await get(`&limit=1&cursor=${encode({...decoded, injected: "x".repeat(64)})}`)).json() as {next_cursor: string};
    expect(Object.keys(JSON.parse(atob(next.next_cursor.replace(/-/g, "+").replace(/_/g, "/")))).sort())
      .toEqual(["generation", "span", "start", "tenant", "trace", "v"]);
  });

  it("returns an empty complete page for an absent trace", async () => {
    const response = await get(); expect(response.status).toBe(200);
    expect(await response.json()).toEqual({rows: [], next_cursor: null, complete: true});
  });

  it("pages one turn of a trace and rejects cursors across turns", async () => {
    // Row 0 is the untagged root; odd rows belong to t1, even rows to t2.
    await seed(9, i => i === 0 ? null : i % 2 ? "t1" : "t2");
    const t1 = ["0000000000000001", "0000000000000003", "0000000000000005", "0000000000000007"];
    const {pages} = await readAll("&turn_id=t1&limit=3");
    expect(pages).toEqual([t1.slice(0, 3), t1.slice(3)]);
    const first = await (await get("&turn_id=t1&limit=3")).json() as
      {rows: Array<{span_id: string; turn_id: string; effective_end_unix_nano: string}>; next_cursor: string | null; complete: boolean};
    expect(first.complete).toBe(false);
    expect(first.rows.every(row => row.turn_id === "t1")).toBe(true);
    // Bounds stay trace-wide: this child keeps its own end, as in a whole-trace read.
    expect(first.rows[0].effective_end_unix_nano).toBe("1700000000000000001");
    expect(Object.keys(decode(first.next_cursor!)).sort()).toEqual(["generation", "span", "start", "tenant", "trace", "turn", "v"]);
    expect(decode(first.next_cursor!).turn).toBe("t1");
    // A scoped cursor is valid only for its own turn.
    for (const extra of ["", "&turn_id=t2"]) {
      const response = await get(`${extra}&cursor=${first.next_cursor}`);
      expect(response.status).toBe(400);
      expect(await response.json()).toEqual({error: "Invalid trace cursor"});
    }
    // An unscoped cursor does not continue a scoped read.
    const unscoped = await (await get("&limit=3")).json() as Page;
    expect(unscoped.next_cursor).not.toBeNull();
    expect(Object.keys(decode(unscoped.next_cursor!)).sort()).toEqual(["generation", "span", "start", "tenant", "trace", "v"]);
    const crossed = await get(`&turn_id=t1&cursor=${unscoped.next_cursor}`);
    expect(crossed.status).toBe(400);
    expect(await crossed.json()).toEqual({error: "Invalid trace cursor"});
    // Scope validation: empty, oversized, and the unpaged form.
    const empty = await get("&turn_id=");
    expect(empty.status).toBe(400);
    expect(await empty.json()).toEqual({error: "Invalid turn_id"});
    expect((await get(`&turn_id=${"t".repeat(257)}`)).status).toBe(400);
    const unpaged = await SELF.fetch(`https://x/v1/query?tenant_id=personal&op=trace&trace_id=${T}&turn_id=t1`, {headers: {Authorization: BEARER}});
    expect(unpaged.status).toBe(400);
    expect(await unpaged.json()).toEqual({error: "turn_id requires page=1"});
    // A turn with no rows is an empty complete page; the whole trace still reads every row.
    expect(await (await get("&turn_id=t3")).json()).toEqual({rows: [], next_cursor: null, complete: true});
    expect((await readAll()).pages.flat()).toHaveLength(9);
  });

  it("returns 409 to a scoped page when the trace changes anywhere", async () => {
    // Generations are trace-wide: an out-of-position insert in another turn
    // restarts a scoped read too.
    for (const [id, start] of [["a", "10"], ["b", "20"], ["c", "30"]]) await ingest(span(id, start));
    await env.DB.prepare("UPDATE spans SET turn_id = 't1' WHERE tenant_id = 'personal' AND trace_id = ?").bind(T).run();
    const first = await (await get("&turn_id=t1&limit=1")).json() as Page;
    expect(first.rows.map(row => row.span_id)).toEqual(["000000000000000a"]);
    await ingest(span("e", "5"));
    const next = await get(`&turn_id=t1&limit=1&cursor=${first.next_cursor}`);
    expect(next.status).toBe(409);
  });
});

describe("trace page cost", () => {
  // Count D1 rows_read for every statement and batch a page read issues.
  function counted(db: D1Database) {
    const stats = {rowsRead: 0};
    const real = new WeakMap<object, D1PreparedStatement>();
    const add = (result: D1Result) => { stats.rowsRead += result.meta.rows_read; };
    const wrap = (statement: D1PreparedStatement): D1PreparedStatement => {
      const proxy = new Proxy(statement, {get(target, prop) {
        if (prop === "bind") return (...values: unknown[]) => wrap(target.bind(...values));
        if (prop === "all") return async () => { const result = await target.all(); add(result); return result; };
        const value = Reflect.get(target, prop, target);
        return typeof value === "function" ? value.bind(target) : value;
      }});
      real.set(proxy, statement);
      return proxy;
    };
    const proxy = new Proxy(db, {get(target, prop) {
      if (prop === "prepare") return (sql: string) => wrap(target.prepare(sql));
      if (prop === "batch") return async (statements: D1PreparedStatement[]) => {
        const results = await target.batch(statements.map(statement => real.get(statement) ?? statement));
        results.forEach(add);
        return results;
      };
      const value = Reflect.get(target, prop, target);
      return typeof value === "function" ? value.bind(target) : value;
    }});
    return {db: proxy as D1Database, stats};
  }
  // A session root, turns under it, and tools under each turn. With `turns`,
  // every row but the root is stamped `turn-<i / 10>`, one turn per ten rows.
  async function seed(trace: string, count: number, turns = false) {
    const insert = env.DB.prepare(`INSERT INTO spans (tenant_id, span_id, source_device_id, trace_id, parent_span_id, name, kind,
      start_unix_nano, end_unix_nano, status, attrs_json, resource_json, ingested_unix_nano, turn_id)
      VALUES ('personal', ?, 'mac-main', ?, ?, 'synthetic', 1, ?, ?, 0, '[]', '[]', '1', ?)`);
    const id = (i: number) => `${trace}-${String(i).padStart(6, "0")}`;
    const statements = Array.from({length: count}, (_, i) => {
      const parent = i === 0 ? null : i % 10 === 1 ? id(0) : id(i - ((i - 1) % 10));
      const start = 1700000000000000000n + BigInt(i) * 1000n;
      const turn = turns && i > 0 ? `turn-${Math.floor(i / 10)}` : null;
      return insert.bind(id(i), trace, parent, String(start), String(start + 500n), turn);
    });
    for (let offset = 0; offset < statements.length; offset += 200) await env.DB.batch(statements.slice(offset, offset + 200));
  }
  async function fullRead(trace: string, turnId: string | null = null) {
    const {db, stats} = counted(env.DB);
    const counting = {...(env as unknown as Env), DB: db};
    let cursor: string | null = null; let rows = 0; const perPage: number[] = [];
    do {
      const before = stats.rowsRead;
      const page = await tracePage(counting, "personal", trace, cursor, null, turnId);
      perPage.push(stats.rowsRead - before); rows += page.rows.length; cursor = page.next_cursor;
    } while (cursor);
    return {rows, total: stats.rowsRead, perPage};
  }

  it("reads a whole trace in rows_read linear in its size", async () => {
    await seed("cost-1000", 1000); await seed("cost-2000", 2000);
    const small = await fullRead("cost-1000"); const large = await fullRead("cost-2000");
    expect(small.rows).toBe(1000); expect(large.rows).toBe(2000);
    // Before the position index each page re-read the whole trace: 59,150 vs
    // 220,239 rows_read for these fixtures. Each page now costs the same.
    expect(large.total).toBeLessThan(2.2 * small.total);
    expect(Math.max(...large.perPage)).toBeLessThan(2000);
    expect(large.perPage.at(-1)!).toBeLessThan(2 * small.perPage.at(-1)! + 100);
  });

  it("plans a page as an index seek with no sort of the trace", async () => {
    for (const afterCursor of [false, true]) {
      const plan = await env.DB.prepare(`EXPLAIN QUERY PLAN ${tracePageSql(afterCursor)}`)
        .bind("personal", "t", "1", "s", 100, 1024).all<{id: number; parent: number; detail: string}>();
      const details = plan.results.map(row => row.detail);
      expect(details).toContain(`SEARCH spans USING INDEX idx_spans_trace_position (tenant_id=? AND trace_id=?${afterCursor ? " AND <expr>>?" : ""})`);
      expect(details).toContain("SEARCH spans USING INDEX idx_spans_trace_end (tenant_id=? AND trace_id=?)");
      expect(details).toContain("SEARCH spans USING INDEX idx_spans_trace_parent (tenant_id=? AND trace_id=? AND parent_span_id=?)");
      // The only sort is the final ordering of the page's own (at most 100) rows.
      expect(plan.results.filter(row => row.detail.includes("TEMP B-TREE"))).toEqual([
        expect.objectContaining({parent: 0, detail: "USE TEMP B-TREE FOR ORDER BY"}),
      ]);
    }
  });

  it("plans a turn-scoped page as a seek on the turn position index", async () => {
    for (const afterCursor of [false, true]) {
      const plan = await env.DB.prepare(`EXPLAIN QUERY PLAN ${tracePageSql(afterCursor, true)}`)
        .bind("personal", "t", "1", "s", 100, 1024, "x").all<{id: number; parent: number; detail: string}>();
      const details = plan.results.map(row => row.detail);
      expect(details).toContain(`SEARCH spans USING INDEX idx_spans_trace_turn_position (tenant_id=? AND trace_id=? AND turn_id=?${afterCursor ? " AND <expr>>?" : ""})`);
      expect(details).toContain("SEARCH spans USING INDEX idx_spans_trace_parent (tenant_id=? AND trace_id=? AND parent_span_id=?)");
      expect(plan.results.filter(row => row.detail.includes("TEMP B-TREE"))).toEqual([
        expect.objectContaining({parent: 0, detail: "USE TEMP B-TREE FOR ORDER BY"}),
      ]);
    }
  });

  it("reads a turn in rows_read proportional to the turn, not the trace", async () => {
    await seed("cost-turns", 2000, true);
    const turn = await fullRead("cost-turns", "turn-150");
    expect(turn.rows).toBe(10);
    expect(turn.perPage).toHaveLength(1);
    expect(turn.total).toBeLessThan(200);
  });

  it("plans op=turns as an ordered index scan with one final sort", async () => {
    for (const [bounds, direction] of [[{since: false, until: false}, "ASC"], [{since: true, until: true}, "DESC"]] as const) {
      const plan = await env.DB.prepare(`EXPLAIN QUERY PLAN ${turnsSql(bounds, direction)}`)
        .bind("personal", "t", "1", "2", 1000).all<{id: number; parent: number; detail: string}>();
      const details = plan.results.map(row => row.detail);
      // The grouped CTEs walk the trace in turn_id order under the index, so
      // neither GROUP BY sorts; the only sort orders one row per turn.
      expect(details).toContain("SEARCH spans USING INDEX idx_spans_trace_turn_position (tenant_id=? AND trace_id=? AND turn_id>?)");
      expect(details.some(detail => detail.includes("TEMP B-TREE FOR GROUP BY"))).toBe(false);
      expect(plan.results.filter(row => row.detail.includes("TEMP B-TREE"))).toEqual([
        expect.objectContaining({parent: 0, detail: "USE TEMP B-TREE FOR ORDER BY"}),
      ]);
    }
  });

  it("applies schema.sql again without error", async () => {
    await applySchema(env.DB);
  });
});


describe("trace continuation compatibility", () => {
  it("continues accepted uppercase IDs, unicode legacy IDs and uint64 timestamps", async () => {
    const T = "ABCDEF0123456789ABCDEF0123456789";
    const ids = ["ABCDEF012345678A", "ABCDEF012345678B", "legacy-µ"];
    for (const spanId of ids) {
      const body = makeSingleSpanTrace(T, spanId, "synthetic-uppercase", "18446744073709551615", "18446744073709551615");
      const post = await SELF.fetch("https://x/v1/traces?tenant_id=personal",{method:"POST",headers:{Authorization:BEARER,"Content-Type":"application/json"},body:JSON.stringify(body)});
      expect(post.status).toBe(200);
    }
    let cursor: string | null = null; const found: string[] = [];
    for (let i=0; i<3; i++) {
      const response = await SELF.fetch(`https://x/v1/query?tenant_id=personal&op=trace&trace_id=${T}&page=1&limit=1${cursor ? `&cursor=${cursor}` : ""}`,{headers:{Authorization:BEARER}});
      expect(response.status).toBe(200);
      const page = await response.json() as {rows:Array<{span_id:string}>;next_cursor:string|null};
      found.push(page.rows[0].span_id); cursor=page.next_cursor;
    }
    expect(found).toEqual(ids); expect(cursor).toBeNull();
  });
});

describe("span resources", () => {
  const MAC: Principal = {tenant_id: "personal", device_id: "mac-main", capabilities: ["ingest", "read"]};
  const query = async (params: string, token = BEARER) => (await SELF.fetch(
    `https://x/v1/query?tenant_id=personal&${params}`, {headers: {Authorization: token}})).json();
  const resourceRows = () => env.DB.prepare(
    "SELECT id, tenant_id, device_id, resource_json FROM span_resources ORDER BY id",
  ).all<{id: number; tenant_id: string; device_id: string; resource_json: string}>();
  function fixture(traceId: string, spanIds: string[], resource: Array<{key: string; value: {stringValue: string}}>) {
    return {resourceSpans: [{resource: {attributes: resource}, scopeSpans: [{spans: spanIds.map((spanId, i) => ({
      traceId, spanId, name: `turn:${i}`, kind: 1, status: {code: 0},
      startTimeUnixNano: String(1700000000000000000n + BigInt(i)), endTimeUnixNano: String(1700000000000000500n + BigInt(i)),
      attributes: [],
    }))}]}]};
  }
  const post = (body: unknown, token = BEARER, tenant = "personal") => SELF.fetch(
    `https://x/v1/traces?tenant_id=${tenant}`,
    {method: "POST", headers: {Authorization: token, "Content-Type": "application/json"}, body: JSON.stringify(body)});

  it("stores each resource once and returns it unchanged on every read path", async () => {
    const expected = flatten(makeOtlpFixture(), MAC)[0].resource_json;
    expect((await post(makeOtlpFixture())).status).toBe(200);
    const {results} = await resourceRows();
    expect(results).toEqual([{id: results[0].id, tenant_id: "personal", device_id: "mac-main", resource_json: expected}]);
    const stored = await env.DB.prepare("SELECT resource_json, resource_id FROM spans WHERE trace_id = ?")
      .bind(TRACE_ID).all<{resource_json: string | null; resource_id: number}>();
    expect(stored.results).toEqual([
      {resource_json: null, resource_id: results[0].id}, {resource_json: null, resource_id: results[0].id},
      {resource_json: null, resource_id: results[0].id},
    ]);
    const spans = await query(`op=spans&trace_id=${TRACE_ID}`) as Array<{resource_json: string}>;
    const legacy = await query(`op=trace&trace_id=${TRACE_ID}`) as Array<{resource_json: string}>;
    const page = await query(`op=trace&trace_id=${TRACE_ID}&page=1`) as {rows: Array<{resource_json: string}>};
    for (const rows of [spans, legacy, page.rows]) {
      expect(rows.map(row => row.resource_json)).toEqual([expected, expected, expected]);
    }
  });

  it("keeps resources apart per capture device and tenant", async () => {
    const resource = [{key: "service.name", value: {stringValue: "gently"}}];
    expect((await post(fixture("c1".repeat(16), ["c1".repeat(8)], resource), "Bearer ingest-only-token")).status).toBe(200);
    expect((await post(fixture("d1".repeat(16), ["d1".repeat(8)], resource), "Bearer other-tenant-token", "other")).status).toBe(200);
    const {results} = await resourceRows();
    expect(results.map(row => [row.tenant_id, row.device_id])).toEqual([
      ["personal", "mac-main"], ["personal", "linux-capture"], ["other", "linux-other"],
    ]);
    const capture = await query(`op=spans&trace_id=${"c1".repeat(16)}`) as Array<{resource_json: string}>;
    expect(capture[0].resource_json).toContain("linux-capture");
    expect(capture[0].resource_json).not.toContain("mac-main");
    // A reference to another tenant's or device's resource resolves to nothing.
    for (const foreign of results.filter(row => row.device_id !== "mac-main")) {
      await env.DB.prepare("UPDATE spans SET resource_id = ? WHERE span_id = ?").bind(foreign.id, SPAN_ID_1).run();
      const rows = await query(`op=spans&trace_id=${TRACE_ID}`) as Array<{span_id: string; resource_json: string | null}>;
      expect(rows.find(row => row.span_id === SPAN_ID_1)?.resource_json).toBeNull();
      expect(JSON.stringify(rows)).not.toContain(foreign.device_id);
    }
  });

  it("migrates inline resources from an earlier release to references", async () => {
    await resetDatabase(env.DB, {migrated: false});
    const insert = env.DB.prepare(`INSERT INTO spans (tenant_id, span_id, source_device_id, trace_id, name, kind,
      start_unix_nano, status, attrs_json, resource_json, ingested_unix_nano)
      VALUES (?, ?, ?, 'e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1', 'synthetic', 1, ?, 0, '[]', ?, '1')`);
    const earlier = [
      ["personal", "e1".repeat(8), "mac-main", "1", '[{"key":"r","value":{"stringValue":"a"}}]'],
      ["personal", "e2".repeat(8), "mac-main", "2", '[{"key":"r","value":{"stringValue":"a"}}]'],
      ["personal", "e3".repeat(8), "mac-main", "3", '[{"key":"r","value":{"stringValue":"b"}}]'],
      ["other", "e4".repeat(8), "linux-other", "4", '[{"key":"r","value":{"stringValue":"a"}}]'],
    ];
    await env.DB.batch(earlier.map(row => insert.bind(...row)));
    await applyMigrations(env.DB);
    const migrated = (await resourceRows()).results.map(row => [row.tenant_id, row.device_id, row.resource_json]);
    expect(migrated).toHaveLength(3);
    expect(migrated).toEqual(expect.arrayContaining([
      ["personal", "mac-main", earlier[0][4]], ["personal", "mac-main", earlier[2][4]], ["other", "linux-other", earlier[3][4]],
    ]));
    const inline = await env.DB.prepare("SELECT COUNT(*) AS n FROM spans WHERE resource_json IS NOT NULL OR resource_id IS NULL")
      .first<{n: number}>();
    expect(inline?.n).toBe(0);
    const rows = await query("op=spans&order=start_asc") as Array<{span_id: string; resource_json: string}>;
    expect(rows.map(row => [row.span_id, row.resource_json])).toEqual(earlier.slice(0, 3).map(row => [row[1], row[4]]));
  });

  it("re-tags receipts that carry both hook keys from the prompt id, idempotently", async () => {
    const kv = (key: string, v: string) => ({ key, value: { stringValue: v } });
    const ins = (span: string, name: string, turn: string | null, attrs: unknown[]) =>
      env.DB.prepare(
        `INSERT INTO spans (tenant_id, span_id, source_device_id, trace_id, parent_span_id, name, kind,
           start_unix_nano, status, attrs_json, resource_json, ingested_unix_nano, turn_id)
         VALUES ('personal', ?1, 'mac-main', 'tr3', 'r300000000000000', ?2, 1, '1700000000000000000', 0, ?3, '[]', '0', ?4)`,
      ).bind(span, name, JSON.stringify(attrs), turn).run();
    // As the first backfill order left them: the message turn id won over the prompt id.
    await ins("w100000000000000", "hook:MessageDisplay", "message-turn", [kv("gently.hook.turn_id", "message-turn"), kv("gently.hook.prompt_id", "p1")]);
    await ins("o100000000000000", "Bash", "own", [kv("gently.prompt_id", "own"), kv("gently.hook.turn_id", "message-turn"), kv("gently.hook.prompt_id", "p1")]);
    await ins("x100000000000000", "hook:Stop", "x2", [kv("gently.hook.turn_id", "x2")]);
    await ins("e100000000000000", "hook:Stop", "e-wrong", [kv("gently.hook.turn_id", "e-wrong"), kv("gently.hook.prompt_id", "")]);
    // 0003 predates 0005's trace_generation_on_turn_id trigger; drop that trigger while testing 0003 in isolation.
    await env.DB.exec("DROP TRIGGER IF EXISTS trace_generation_on_turn_id");
    const before = await env.DB.prepare("SELECT COUNT(*) AS n, COALESCE(SUM(generation), 0) AS g FROM trace_generations").first<{ n: number; g: number }>();
    const read = async () => Object.fromEntries(
      (await env.DB.prepare("SELECT span_id, turn_id FROM spans WHERE trace_id = 'tr3'").all<{ span_id: string; turn_id: string | null }>()).results
        .map((r) => [r.span_id, r.turn_id]),
    );
    await applyMigration(env.DB, "0003_turn_id_hook_prompt.sql");
    const expected = { w100000000000000: "p1", o100000000000000: "own", x100000000000000: "x2", e100000000000000: "e-wrong" };
    expect(await read()).toEqual(expected);
    await applyMigration(env.DB, "0003_turn_id_hook_prompt.sql");
    expect(await read()).toEqual(expected);
    const after = await env.DB.prepare("SELECT COUNT(*) AS n, COALESCE(SUM(generation), 0) AS g FROM trace_generations").first<{ n: number; g: number }>();
    expect(after).toEqual(before);
  });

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
    await ins("m100000000000000", "r000000000000000", "hook:MessageDisplay", [kv("gently.hook.turn_id", "message-turn"), kv("gently.hook.prompt_id", "p1")]);
    const generations = () => env.DB.prepare("SELECT COUNT(*) AS n, COALESCE(SUM(generation), 0) AS total FROM trace_generations")
      .first<{ n: number; total: number }>();
    const before = await generations();
    await applyMigrations(env.DB);
    const got = Object.fromEntries(
      (await env.DB.prepare("SELECT span_id, turn_id FROM spans").all<{ span_id: string; turn_id: string | null }>()).results
        .map((r) => [r.span_id, r.turn_id]),
    );
    expect(got).toEqual({
      r000000000000000: null, t100000000000000: "p1", a100000000000000: "p1", h100000000000000: "p1",
      t200000000000000: null, c200000000000000: null, h200000000000000: "x2", b000000000000000: "new",
      m100000000000000: "p1",
    });
    const idx = await env.DB.prepare(
      "SELECT name FROM sqlite_master WHERE name IN ('idx_spans_turn_start','idx_spans_trace_turn_position')",
    ).all();
    expect(idx.results).toHaveLength(2);
    // The backfill UPDATEs touch only turn_id, so no generation trigger fires.
    expect(await generations()).toEqual(before);
    // The migrated database serves turn queries and the attribute rows read back unchanged.
    const turns = await (await SELF.fetch("https://x/v1/query?tenant_id=personal&op=turns&trace_id=tr", { headers: { Authorization: BEARER } }))
      .json<Array<{ turn_id: string; turn_span_id: string | null; span_count: number }>>();
    // Every row shares one start here, and ties carry no secondary order.
    expect([...turns].sort((a, b) => a.turn_id.localeCompare(b.turn_id))).toMatchObject([
      { turn_id: "new", turn_span_id: null, span_count: 1 },
      { turn_id: "p1", turn_span_id: "t100000000000000", span_count: 4 },
      { turn_id: "x2", turn_span_id: null, span_count: 1 },
    ]);
    const read = await env.DB.prepare("SELECT attrs_json FROM spans WHERE span_id = 'b000000000000000'").first<{ attrs_json: string }>();
    expect(read?.attrs_json).toContain("gently.turn_id");
  });

  it("replaces an inline resource when a newer report of the span arrives", async () => {
    await env.DB.prepare("UPDATE spans SET resource_json = '[]', resource_id = NULL, end_unix_nano = start_unix_nano WHERE span_id = ?")
      .bind(SPAN_ID_2).run();
    expect((await post(makeOtlpFixture())).status).toBe(200);
    const row = await env.DB.prepare("SELECT resource_json, resource_id FROM spans WHERE span_id = ?")
      .bind(SPAN_ID_2).first<{resource_json: string | null; resource_id: number | null}>();
    expect(row).toEqual({resource_json: null, resource_id: (await resourceRows()).results[0].id});
  });

  it("stays within the Free-plan query budget when every span has its own resource", async () => {
    let statements = 0;
    const db = new Proxy(env.DB, {get(target, prop) {
      if (prop === "batch") return (batch: D1PreparedStatement[]) => { statements += batch.length; return target.batch(batch); };
      const value = Reflect.get(target, prop, target);
      return typeof value === "function" ? value.bind(target) : value;
    }});
    const body = {resourceSpans: Array.from({length: 32}, (_, i) =>
      fixture("f1".repeat(16), [`f1f1f1f1f1f1${String(i).padStart(4, "0")}`], [{key: "service.name", value: {stringValue: `s${i}`}}])
        .resourceSpans[0])};
    await insertSpans({...env, DB: db}, "personal", "mac-main", flatten(body, MAC));
    expect(statements).toBeLessThanOrEqual(50);
    expect((await resourceRows()).results).toHaveLength(33);
  });

  it("fills turn_id on out-of-order updates, bumps generation on turn_id change, enforces turn_id on cursor, and picks non-null session_id/harness", async () => {
    const traceId = "e2".repeat(16);
    // Insert newer span with NULL turn_id and NULL session_id/harness first, then older span carrying them.
    const newer = {
      resourceSpans: [{
        resource: { attributes: [] },
        scopeSpans: [{ spans: [{
          traceId, spanId: "e200000000000001", name: "root", kind: 1,
          startTimeUnixNano: "1700000000000000200", endTimeUnixNano: "1700000000000000300", attributes: [],
        }] }],
      }],
    };
    const olderWithTurn = fixture(traceId, ["e200000000000001", "e200000000000002"], [
      { key: "gently.session_id", value: { stringValue: "sess-coalesce" } },
      { key: "gently.harness", value: { stringValue: "codex" } },
    ]);
    const spansArr = olderWithTurn.resourceSpans[0].scopeSpans[0].spans as Array<{ startTimeUnixNano: string; attributes: unknown[] }>;
    spansArr[0].startTimeUnixNano = "1700000000000000100";
    spansArr[0].attributes = [{ key: "gently.turn_id", value: { stringValue: "turn-a" } }];
    spansArr[1].attributes = [{ key: "gently.turn_id", value: { stringValue: "turn-b" } }];

    await post(newer);
    const genBefore = await env.DB.prepare("SELECT generation FROM trace_generations WHERE trace_id = ?").bind(traceId).first<{ generation: number }>();
    await post(olderWithTurn);
    const span1 = await env.DB.prepare("SELECT turn_id FROM spans WHERE span_id = 'e200000000000001'").first<{ turn_id: string | null }>();
    expect(span1?.turn_id).toBe("turn-a");
    const genAfter = await env.DB.prepare("SELECT generation FROM trace_generations WHERE trace_id = ?").bind(traceId).first<{ generation: number }>();
    expect((genAfter?.generation ?? 0)).toBeGreaterThan(genBefore?.generation ?? 0);

    const traces = await query("op=traces&order=start_asc") as Array<{ trace_id: string; session_id: string | null; harness: string | null }>;
    const row = traces.find((t) => t.trace_id === traceId);
    expect(row?.session_id).toBe("sess-coalesce");
    expect(row?.harness).toBe("codex");

    // Cursor referencing span in turn-a must be rejected when querying turn_id=turn-b.
    const page1 = await SELF.fetch(
      `https://x/v1/query?tenant_id=personal&op=trace&page=1&trace_id=${traceId}&turn_id=turn-a&limit=1`,
      { headers: { Authorization: BEARER } },
    );
    expect(page1.status).toBe(200);
    // Construct a base64url cursor bound to turn-b that points at e200000000000001 (which belongs to turn-a).
    const craftedCursor = btoa(JSON.stringify({
      v: 1,
      tenant: "personal",
      trace: traceId,
      turn: "turn-b",
      generation: String(genAfter!.generation),
      start: "1700000000000000100",
      span: "e200000000000001",
    })).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
    const wrongTurn = await SELF.fetch(
      `https://x/v1/query?tenant_id=personal&op=trace&page=1&trace_id=${traceId}&turn_id=turn-b&cursor=${craftedCursor}`,
      { headers: { Authorization: BEARER } },
    );
    expect(wrongTurn.status).toBe(400);
  });

  it("uses start_key index without temp B-tree and orders negatives + leading-zero since bounds accurately", async () => {
    const startExpr = "(CASE WHEN substr(start_unix_nano, 1, 1) = '-' THEN '0:' || printf('%09d', 999999999 - length(start_unix_nano)) || ':' || replace(replace(replace(replace(replace(replace(replace(replace(replace(replace(start_unix_nano,'0','z'),'1','y'),'2','x'),'3','w'),'4','v'),'5','u'),'6','t'),'7','s'),'8','r'),'9','q') ELSE '1:' || printf('%09d', length(start_unix_nano)) || ':' || start_unix_nano END)";
    const plan = await env.DB.prepare(
      `EXPLAIN QUERY PLAN SELECT span_id FROM spans WHERE tenant_id = ? AND ${startExpr} >= ? ORDER BY ${startExpr} DESC LIMIT 50`,
    )
      .bind("personal", "1:000000001:1")
      .all<{ detail: string }>();
    const details = plan.results.map(r => r.detail).join("\n");
    expect(details).toContain("SEARCH spans USING INDEX idx_spans_start_key");
    expect(details).not.toContain("TEMP B-TREE");

    const traceId = "e3".repeat(16);
    const tsList = ["-10000000000000000000", "-19", "-11", "-9", "-5", "-1", "0", "1", "1796900000000000000"];
    const batch = fixture(
      traceId,
      tsList.map((_, i) => `e30000000000000${i}`),
      [],
    );
    const spansArr = batch.resourceSpans[0].scopeSpans[0].spans as Array<{ startTimeUnixNano: string; endTimeUnixNano: string }>;
    tsList.forEach((ts, i) => {
      spansArr[i].startTimeUnixNano = ts;
      spansArr[i].endTimeUnixNano = ts;
    });
    await post(batch);

    const asc = await query(`op=spans&trace_id=${traceId}&order=start_asc`) as Array<{ start_unix_nano: string }>;
    expect(asc.map(r => r.start_unix_nano)).toEqual(tsList);

    // Leading-zero `since=00000000000000000001` canonicalizes to `"1"`, keeping `"1"` and `"1796900000000000000"` and excluding negatives.
    const filtered = await query(`op=spans&trace_id=${traceId}&since=00000000000000000001&order=start_asc`) as Array<{ start_unix_nano: string }>;
    expect(filtered.map(r => r.start_unix_nano)).toEqual(["1", "1796900000000000000"]);

    const tracesList = await query("op=traces&order=start_asc") as Array<{ trace_id: string; start: string; last_activity: string }>;
    const summary = tracesList.find(t => t.trace_id === traceId)!;
    expect(summary.start).toBe("-10000000000000000000");
    expect(summary.last_activity).toBe("1796900000000000000");

    const negTraceId = "e4".repeat(16);
    const negTsList = ["-9", "-5", "-1"];
    const negBatch = fixture(
      negTraceId,
      negTsList.map((_, i) => `e40000000000000${i}`),
      [],
    );
    const negSpansArr = negBatch.resourceSpans[0].scopeSpans[0].spans as Array<{ startTimeUnixNano: string; endTimeUnixNano: string }>;
    negTsList.forEach((ts, i) => {
      negSpansArr[i].startTimeUnixNano = ts;
      negSpansArr[i].endTimeUnixNano = ts;
    });
    await post(negBatch);

    const negAsc = await query(`op=spans&trace_id=${negTraceId}&order=start_asc`) as Array<{ start_unix_nano: string }>;
    expect(negAsc.map(r => r.start_unix_nano)).toEqual(negTsList);

    const negTracesList = await query("op=traces&order=start_asc") as Array<{ trace_id: string; start: string; last_activity: string }>;
    const negSummary = negTracesList.find(t => t.trace_id === negTraceId)!;
    expect(negSummary.start).toBe("-9");
    expect(negSummary.last_activity).toBe("-1");
  });

  it("seeks session_id and trace_id indexes in op=traces candidate_traces without full-tenant span scans", async () => {
    const plan = await env.DB.prepare(`
      EXPLAIN QUERY PLAN
      WITH candidate_traces AS MATERIALIZED (
        SELECT DISTINCT +trace_id AS trace_id
        FROM spans
        WHERE tenant_id = ? AND session_id = ?
      ),
      grouped AS MATERIALIZED (
        SELECT ct.trace_id AS trace_id, COUNT(*) AS span_count
        FROM candidate_traces ct CROSS JOIN spans s ON s.trace_id = ct.trace_id
        WHERE s.tenant_id = ?
        GROUP BY ct.trace_id
      )
      SELECT * FROM grouped
    `).bind("personal", "sess-seek", "personal").all<{ detail: string }>();
    const details = plan.results.map(r => r.detail).join("\n");
    expect(details).toContain("SEARCH spans USING INDEX idx_spans_session_start");
    expect(details).toContain("tenant_id=? AND session_id=?");
    expect(details).toContain("tenant_id=? AND trace_id=?");
    expect(details).not.toContain("(tenant_id=?)");
  });
});
