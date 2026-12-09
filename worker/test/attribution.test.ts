import { env, SELF } from "cloudflare:test";
import { describe, it, expect, beforeEach } from "vitest";
import { resetDatabase } from "./reset";

// A later report of a stored span must never degrade its attribution: a
// response copied into a forked session's transcript, or a late block of a
// message read after its agent closed. Every value below is invented.
const BEARER = "Bearer test-token-secret";
const TRACE = "a1000000000000000000000000000001";
const SPAN = "a100000000000001";
const START = "1793577600000000000";

type Attrs = Record<string, string>;
interface Report { cwd: string; session: string; parent?: string; turn?: string; attrs: Attrs; span?: string; start?: string }

async function ingest(r: Report) {
  const kv = (attrs: Attrs) => Object.entries(attrs).map(([key, value]) => ({ key, value: { stringValue: value } }));
  const body = {
    resourceSpans: [{
      resource: { attributes: kv({ "service.name": "gently", "gently.session_id": r.session, "gently.harness": "claude-code", "gently.cwd": r.cwd }) },
      scopeSpans: [{ spans: [{
        traceId: TRACE, spanId: r.span ?? SPAN, parentSpanId: r.parent, name: "model_request", kind: 3,
        startTimeUnixNano: r.start ?? START, endTimeUnixNano: r.start ?? START,
        attributes: kv({ ...r.attrs, ...(r.turn ? { "gently.turn_id": r.turn } : {}) }),
        status: { code: 1 },
      }] }],
    }],
  };
  const response = await SELF.fetch("https://x/v1/traces?tenant_id=personal", {
    method: "POST", headers: { Authorization: BEARER, "Content-Type": "application/json" }, body: JSON.stringify(body),
  });
  expect(response.status).toBe(200);
}

const usage = (output: string, extra: Attrs = {}): Attrs => ({
  "gently.event": "TranscriptUsage", "gently.model": "model-a", "gently.usage.source": "transcript",
  "gently.message.id": "msg_1", "gently.usage.input_tokens": "3", "gently.usage.output_tokens": output, ...extra,
});

async function stored(span = SPAN) {
  return env.DB.prepare(`SELECT s.turn_id, s.parent_span_id, s.attrs_json, r.resource_json
    FROM spans s LEFT JOIN span_resources r ON r.id = s.resource_id WHERE s.span_id = ?`)
    .bind(span).first<{ turn_id: string | null; parent_span_id: string; attrs_json: string; resource_json: string }>();
}

const attr = (row: { attrs_json: string } | null, key: string) =>
  (JSON.parse(row?.attrs_json ?? "[]") as Array<{ key: string; value: { stringValue?: string } }>)
    .find(a => a.key === key)?.value.stringValue;

const ORIGINAL: Report = {
  cwd: "/work/original", session: "session-a", parent: "aa000000000000a1", turn: "pa1",
  attrs: usage("150", { "gently.agent_id": "agent-x", "gently.agent_type": "Explore" }),
};

beforeEach(async () => {
  await resetDatabase(env.DB);
});

describe("re-reports of a stored usage span", () => {
  it("a forked session's copy never displaces the original", async () => {
    await ingest(ORIGINAL);
    await ingest({ cwd: "/work/fork", session: "session-a", parent: "aa000000000000ff",
      attrs: usage("150", { "gently.usage.copied": "true" }) });
    const row = await stored();
    expect(row?.turn_id).toBe("pa1");
    expect(row?.parent_span_id).toBe("aa000000000000a1");
    expect(row?.resource_json).toContain("/work/original");
    expect(attr(row, "gently.agent_type")).toBe("Explore");
    const calls = await env.DB.prepare("SELECT turn_id, agent_type, cwd FROM usage_calls").all();
    expect(calls.results).toEqual([{ turn_id: "pa1", agent_type: "Explore", cwd: "/work/original" }]);
  });

  it("records a copy once when the original session was never captured", async () => {
    const copy = { cwd: "/work/fork", session: "never-captured", parent: "aa000000000000ff",
      attrs: usage("90", { "gently.usage.copied": "true" }) };
    await ingest(copy);
    await ingest(copy);
    const row = await stored();
    expect(attr(row, "gently.usage.output_tokens")).toBe("90");
    const n = await env.DB.prepare("SELECT COUNT(*) AS n FROM usage_calls").first<{ n: number }>();
    expect(n?.n).toBe(1);
  });

  it("a newer report without a turn or agent keeps them and updates the counts", async () => {
    await ingest(ORIGINAL);
    await ingest({ cwd: "/work/original", session: "session-a", parent: "aa000000000000a1",
      attrs: usage("160", { "gently.agent_id": "agent-x" }) });
    const row = await stored();
    expect(row?.turn_id).toBe("pa1");
    expect(attr(row, "gently.agent_type")).toBe("Explore");
    expect(attr(row, "gently.usage.output_tokens")).toBe("160");
    await ingest({ cwd: "/work/original", session: "session-a", parent: "aa000000000000a1", attrs: usage("170") });
    const again = await stored();
    expect(attr(again, "gently.agent_id")).toBe("agent-x");
    expect(attr(again, "gently.agent_type")).toBe("Explore");
    expect(attr(again, "gently.usage.output_tokens")).toBe("170");
  });

  it("a newer report may still set or change a turn", async () => {
    await ingest({ ...ORIGINAL, turn: undefined });
    await ingest({ ...ORIGINAL, turn: "pa2" });
    expect((await stored())?.turn_id).toBe("pa2");
  });
});

// `gently usage backfill` reads usage already on disk. Its reports carry
// gently.usage.copied (so an older collector never lets them displace) and
// gently.usage.backfill: "original" when read from the response's own
// session, "copy" when read from another session's transcript.
describe("backfilled usage reports", () => {
  const backfilled = (output: string, kind: "original" | "copy", extra: Attrs = {}): Attrs =>
    usage(output, { "gently.usage.copied": "true", "gently.usage.backfill": kind, ...extra });
  const BACKFILL: Report = {
    cwd: "/work/original", session: "session-a", parent: "aa000000000000b1", turn: "pa1", start: "1793577600000000500",
    attrs: backfilled("150", "original", { "gently.agent_id": "agent-x" }),
  };
  const count = async () => (await env.DB.prepare("SELECT COUNT(*) AS n FROM usage_calls").first<{ n: number }>())?.n;

  it("never displace a live report, in either order, with live attribution and times kept", async () => {
    for (const order of [[ORIGINAL, BACKFILL], [BACKFILL, ORIGINAL]]) {
      await resetDatabase(env.DB);
      for (const report of order) await ingest(report);
      await ingest(BACKFILL);
      const row = await stored();
      expect(row?.parent_span_id).toBe("aa000000000000a1");
      expect(row?.turn_id).toBe("pa1");
      expect(attr(row, "gently.agent_type")).toBe("Explore");
      expect(attr(row, "gently.usage.copied")).toBeUndefined();
      expect(attr(row, "gently.usage.backfill")).toBeUndefined();
      const times = await env.DB.prepare("SELECT start_unix_nano AS s, end_unix_nano AS e FROM spans").first();
      expect(times).toEqual({ s: START, e: START });
      expect(await count()).toBe(1);
    }
  });

  it("a live report replaces a backfill even when its time is earlier", async () => {
    await ingest(BACKFILL);
    await ingest({ ...ORIGINAL, start: "1793577599000000000" });
    const row = await stored();
    expect(row?.parent_span_id).toBe("aa000000000000a1");
    expect(attr(row, "gently.usage.backfill")).toBeUndefined();
    const times = await env.DB.prepare("SELECT start_unix_nano AS s, end_unix_nano AS e FROM spans").first();
    expect(times).toEqual({ s: "1793577599000000000", e: "1793577599000000000" });
  });

  it("a backfilled original replaces a copy, and no copy replaces it", async () => {
    const copy: Report = { cwd: "/work/fork", session: "session-a", parent: "aa000000000000ff",
      attrs: backfilled("150", "copy") };
    await ingest(copy);
    await ingest(BACKFILL);
    await ingest(copy);
    await ingest({ ...copy, attrs: usage("150", { "gently.usage.copied": "true" }) });
    const row = await stored();
    expect(row?.parent_span_id).toBe("aa000000000000b1");
    expect(row?.turn_id).toBe("pa1");
    expect(row?.resource_json).toContain("/work/original");
    expect(attr(row, "gently.agent_id")).toBe("agent-x");
    expect(attr(row, "gently.usage.backfill")).toBe("original");
    expect(await count()).toBe(1);
  });

  it("a re-run of the same backfill changes nothing", async () => {
    await ingest(BACKFILL);
    const before = await env.DB.prepare("SELECT * FROM spans").all();
    await ingest({ ...BACKFILL, parent: "aa000000000000c1", turn: "pa9", start: "1793577600000000900" });
    expect((await env.DB.prepare("SELECT * FROM spans").all()).results).toEqual(before.results);
  });

  it("keeps the most complete counts whichever report arrives last", async () => {
    // Claude writes one line per content block; output only grows, so the
    // report with the larger output is the more complete one.
    const partial = { ...BACKFILL, attrs: backfilled("1", "original", { "gently.agent_id": "agent-x" }) };
    const final = { ...BACKFILL, attrs: backfilled("900", "original", { "gently.agent_id": "agent-x" }) };
    for (const order of [[partial, final], [final, partial]]) {
      await resetDatabase(env.DB);
      for (const report of order) await ingest(report);
      expect(attr(await stored(), "gently.usage.output_tokens")).toBe("900");
      const calls = await env.DB.prepare("SELECT output_tokens FROM usage_calls").all();
      expect(calls.results).toEqual([{ output_tokens: 900 }]);
    }
  });

  it("takes a backfill's final counts under a partial live report's attribution, in either order", async () => {
    const live = { ...ORIGINAL, attrs: usage("5", { "gently.agent_id": "agent-x", "gently.agent_type": "Explore" }) };
    const final = { ...BACKFILL, attrs: backfilled("900", "original") };
    for (const order of [[live, final], [final, live]]) {
      await resetDatabase(env.DB);
      for (const report of order) await ingest(report);
      const row = await stored();
      expect(attr(row, "gently.usage.output_tokens")).toBe("900");
      expect(row?.parent_span_id).toBe("aa000000000000a1");
      expect(row?.turn_id).toBe("pa1");
      expect(attr(row, "gently.agent_type")).toBe("Explore");
      expect(attr(row, "gently.usage.backfill")).toBeUndefined();
      // A re-delivery with nothing new changes nothing.
      const before = await env.DB.prepare("SELECT * FROM spans").all();
      await ingest(order[1]);
      await ingest(order[0]);
      const after = await env.DB.prepare("SELECT * FROM spans").all();
      expect(after.results.map(r => ({ ...r, ingested_unix_nano: 0 })))
        .toEqual(before.results.map(r => ({ ...r, ingested_unix_nano: 0 })));
    }
  });
});
