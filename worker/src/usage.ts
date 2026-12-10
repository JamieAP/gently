import type { Env } from "./d1.js";
import { ClientError } from "./http.js";

// Token usage rollups over usage_counted (migrations/0004): one row per API
// response from the narrow projection of model_request spans. Token types stay separate; the collector
// never prices anything. Every query is tenant-scoped and reads usage_calls
// only, never spans.

// A dimension is a named list of output columns and the SQL that groups by
// them. Only these fixed expressions reach SQL; filters are bound.
interface Dimension { columns: Array<[name: string, sql: string]> }

const AGENT_TYPE = "CASE WHEN agent_id IS NULL THEN 'main' ELSE COALESCE(NULLIF(agent_type, ''), 'unknown') END";
const SECONDS = "(at_unix_nano / 1000000000)";

export const DIMENSIONS: Record<string, Dimension> = {
  harness: { columns: [["harness", "harness"]] },
  model: { columns: [["model", "model"]] },
  session: { columns: [["trace_id", "trace_id"], ["session_id", "session_id"]] },
  turn: { columns: [["trace_id", "trace_id"], ["turn_id", "turn_id"]] },
  agent_type: { columns: [["agent_type", AGENT_TYPE]] },
  agent: { columns: [["agent_id", "agent_id"], ["agent_type", AGENT_TYPE]] },
  cwd: { columns: [["cwd", "cwd"]] },
  day: { columns: [["day", `date(${SECONDS}, 'unixepoch')`]] },
  // The Monday (UTC) that starts the call's week.
  week: { columns: [["week", `date(${SECONDS}, 'unixepoch', 'weekday 0', '-6 days')`]] },
};

// Prompt-size buckets: calls whose prompt (input + cache read + cache write)
// exceeded each threshold. Long context is priced and cached differently.
export const PROMPT_THRESHOLDS = [100_000, 200_000, 500_000] as const;

const METRICS = `COUNT(*) AS calls,
  SUM(reported) AS reported_calls,
  SUM(status = 2) AS error_calls,
  SUM(input_tokens) AS input_tokens,
  SUM(cache_read_tokens) AS cache_read_tokens,
  SUM(cache_write_tokens) AS cache_write_tokens,
  SUM(cache_write_5m_tokens) AS cache_write_5m_tokens,
  SUM(cache_write_1h_tokens) AS cache_write_1h_tokens,
  SUM(output_tokens) AS output_tokens,
  SUM(reasoning_tokens) AS reasoning_tokens,
  SUM(prompt_tokens) AS prompt_tokens,
  MAX(prompt_tokens) AS prompt_tokens_max,
  ${PROMPT_THRESHOLDS.map(n => `SUM(prompt_tokens > ${n}) AS calls_over_${n / 1000}k`).join(",\n  ")},
  CAST(MIN(at_unix_nano) AS TEXT) AS first,
  CAST(MAX(at_unix_nano) AS TEXT) AS last`;

// Sort keys, all descending except `key`, which orders by the group columns
// (oldest day/week first) for timelines.
const ORDERS: Record<string, string> = {
  tokens: "prompt_tokens + output_tokens DESC",
  calls: "calls DESC",
  input: "input_tokens DESC",
  cache_read: "cache_read_tokens DESC",
  cache_write: "cache_write_tokens DESC",
  output: "output_tokens DESC",
  reasoning: "reasoning_tokens DESC",
  prompt_max: "prompt_tokens_max DESC",
  over_200k: "calls_over_200k DESC",
};

const DEFAULT_LIMIT = 50;
const MAX_LIMIT = 1000;
const MAX_DIMENSIONS = 4;
const NANOS = /^[0-9]{1,19}$/;

export interface UsageParams {
  group_by?: string | null;
  since?: string | null;
  until?: string | null;
  harness?: string | null;
  session_id?: string | null;
  trace_id?: string | null;
  turn_id?: string | null;
  model?: string | null;
  agent?: string | null;
  cwd?: string | null;
  order?: string | null;
  limit?: string | null;
}

/** A validated usage query: what to group by, which calls, in which order. */
export interface UsageQuery {
  dimensions: string[];
  where: string[];
  bindings: Array<string | number>;
  order: string;
  limit: number;
}

function filterValue(name: string, raw: string | null | undefined): string | null {
  if (raw === null || raw === undefined || raw === "") return null;
  if (raw.length > 4096) throw new ClientError(400, `Invalid ${name}`);
  return raw;
}

// Decimal Unix nanoseconds. They exceed 2^53, so they are bound as text and
// cast back to INTEGER in SQL rather than rounded through a JS number.
function nanos(name: string, raw: string | null | undefined): string | null {
  const value = filterValue(name, raw);
  if (value === null) return null;
  if (!NANOS.test(value) || BigInt(value) > 9_223_372_036_854_775_807n) throw new ClientError(400, `Invalid ${name}`);
  return value;
}

export function parseUsageQuery(tenantId: string, params: UsageParams): UsageQuery {
  const dimensions = (filterValue("group_by", params.group_by) ?? "model").split(",").map(d => d.trim());
  if (dimensions.length > MAX_DIMENSIONS || dimensions.some(d => !Object.hasOwn(DIMENSIONS, d)) || new Set(dimensions).size !== dimensions.length)
    throw new ClientError(400, `Invalid group_by: up to ${MAX_DIMENSIONS} of ${Object.keys(DIMENSIONS).join(", ")}`);
  const where = ["tenant_id = ?"];
  const bindings: Array<string | number> = [tenantId];
  const bound = (clause: string, value: string | number) => { where.push(clause); bindings.push(value); };
  for (const [name, clause] of [["since", ">="], ["until", "<="]] as const) {
    const value = nanos(name, params[name]);
    if (value !== null) bound(`at_unix_nano ${clause} CAST(? AS INTEGER)`, value);
  }
  for (const column of ["harness", "session_id", "trace_id", "turn_id", "model", "cwd"] as const) {
    const value = filterValue(column, params[column]);
    if (value !== null) bound(`${column} = ?`, value);
  }
  switch (filterValue("agent", params.agent)) {
    case null: break;
    case "main": where.push("agent_id IS NULL"); break;
    case "subagent": where.push("agent_id IS NOT NULL"); break;
    default: throw new ClientError(400, "Invalid agent: main or subagent");
  }
  const orderName = filterValue("order", params.order) ?? "tokens";
  const keyOrder = dimensions.flatMap(d => DIMENSIONS[d].columns.map(([name]) => `${name} ASC`)).join(", ");
  const order = orderName === "key" ? keyOrder : (Object.hasOwn(ORDERS, orderName) ? `${ORDERS[orderName]}, ${keyOrder}` : "");
  if (!order) throw new ClientError(400, `Invalid order: key or one of ${Object.keys(ORDERS).join(", ")}`);
  const limitRaw = filterValue("limit", params.limit);
  if (limitRaw !== null && !/^[0-9]{1,4}$/.test(limitRaw)) throw new ClientError(400, "Invalid limit");
  const limit = limitRaw === null ? DEFAULT_LIMIT : Math.min(Math.max(Number(limitRaw), 1), MAX_LIMIT);
  return { dimensions, where, bindings, order, limit };
}

export function usageSql(query: UsageQuery): { groups: string; totals: string } {
  const columns = query.dimensions.flatMap(d => DIMENSIONS[d].columns);
  // Two dimensions can share a column (session and turn both carry trace_id).
  const unique = [...new Map(columns.map(([name, sql]) => [name, sql])).entries()];
  const select = unique.map(([name, sql]) => `${sql} AS ${name}`).join(", ");
  // Group by the expressions, not their names: SQLite resolves a GROUP BY
  // name to a same-named column (agent_type) before an output alias.
  const group = unique.map(([, sql]) => sql).join(", ");
  const where = query.where.join(" AND ");
  return {
    // One row past the limit tells the caller the list was truncated.
    groups: `SELECT ${select}, ${METRICS} FROM usage_counted WHERE ${where} GROUP BY ${group} ORDER BY ${query.order} LIMIT ? + 1`,
    totals: `SELECT ${METRICS} FROM usage_counted WHERE ${where}`,
  };
}

export interface UsageResponse {
  group_by: string[];
  groups: Array<Record<string, unknown>>;
  totals: Record<string, unknown>;
  // More groups matched than `limit` returned.
  truncated: boolean;
  // Whether this tenant has any usage at all. False means nothing was ever
  // captured (capture off, or harnesses not re-initialised), so zero totals
  // are not a measurement.
  recorded: boolean;
}

export async function usage(env: Env, tenantId: string, params: UsageParams): Promise<UsageResponse> {
  const query = parseUsageQuery(tenantId, params);
  const sql = usageSql(query);
  // One batch is one transaction: groups and totals describe the same state.
  const [groups, totals, recorded] = await env.DB.batch<Record<string, unknown>>([
    env.DB.prepare(sql.groups).bind(...query.bindings, query.limit),
    env.DB.prepare(sql.totals).bind(...query.bindings),
    env.DB.prepare("SELECT EXISTS (SELECT 1 FROM usage_calls WHERE tenant_id = ?) AS recorded").bind(tenantId),
  ]);
  return {
    group_by: query.dimensions,
    groups: groups.results.slice(0, query.limit),
    totals: zeroed(totals.results[0]),
    truncated: groups.results.length > query.limit,
    recorded: recorded.results[0]?.recorded === 1,
  };
}

// SUM over no rows is NULL; an empty selection reports zeros.
function zeroed(row: Record<string, unknown>): Record<string, unknown> {
  return Object.fromEntries(Object.entries(row).map(([k, v]) => [k, v === null && k !== "first" && k !== "last" && k !== "prompt_tokens_max" ? 0 : v]));
}

// Per-turn and per-trace usage summaries for op=turns and op=traces: a JSON
// object, or NULL when no model_request span was recorded. `scope` is a fixed
// SQL condition over usage_calls u.
export const usageSummary = (scope: string) => `(SELECT CASE WHEN COUNT(*) = 0 THEN NULL ELSE json_object(
    'calls', COUNT(*),
    'input_tokens', SUM(u.input_tokens),
    'cache_read_tokens', SUM(u.cache_read_tokens),
    'cache_write_tokens', SUM(u.cache_write_tokens),
    'output_tokens', SUM(u.output_tokens),
    'reasoning_tokens', SUM(u.reasoning_tokens),
    'prompt_tokens_max', MAX(u.prompt_tokens)) END
  FROM usage_counted u WHERE ${scope})`;

export function parseUsageSummary<T extends { usage?: unknown }>(row: T): T {
  return { ...row, usage: typeof row.usage === "string" ? JSON.parse(row.usage) : null };
}

export interface UsageSummary {
  calls: number;
  input_tokens: number;
  cache_read_tokens: number;
  cache_write_tokens: number;
  output_tokens: number;
  reasoning_tokens: number;
  prompt_tokens_max: number;
}
