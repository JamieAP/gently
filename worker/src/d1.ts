import type { Row } from "./otlp.js";
import { ClientError } from "./http.js";
import { parseUsageSummary, usageSummary, type UsageSummary } from "./usage.js";

export interface Env {
  DB: D1Database;
  GENTLY_HOSTS: string;
  REQUIRE_CREDENTIAL_EXPIRY?: string;
  REQUIRE_RATE_LIMITS?: string;
  AUTH_RATE_LIMITER?: RateLimit;
  INGEST_RATE_LIMITER?: RateLimit;
  READ_RATE_LIMITER?: RateLimit;
}

// Deliberately project the public metadata fields. New storage columns must not
// silently become query response fields.
const SPAN_COLUMNS = [
  "span_id", "trace_id", "parent_span_id", "name", "kind", "start_unix_nano", "end_unix_nano",
  "status", "session_id", "harness", "tool_name", "tool_use_id", "turn_id", "attrs_json", "resource_json", "ingested_unix_nano",
];

// A span's resource JSON: its inline copy (rows written before references), or
// the referenced span_resources row. The lookup is bound to the span's own
// tenant and capture device, so no reference can reach another's resource.
const resource = (span: string) => `COALESCE(${span}.resource_json, (SELECT r.resource_json FROM span_resources r
  WHERE r.id = ${span}.resource_id AND r.tenant_id = ${span}.tenant_id AND r.device_id = ${span}.source_device_id))`;
const spanColumn = (span: string, column: string) =>
  column === "resource_json" ? resource(span) : `${span}.${column}`;
const projection = (span: string) =>
  SPAN_COLUMNS.map(column => `${spanColumn(span, column)} AS ${column}`).join(", ");

const DEFAULT_LIMIT = 50;
const MAX_LIMIT = 1000;
const MAX_OFFSET = 10_000;
const MAX_FILTER_TERMS = 16;
const MAX_FILTER_LEN = 256;
const START_ASC = "start_asc";
const START_DESC = "start_desc";
const LAST_ACTIVITY = "last_activity";
const LAST_ACTIVITY_ASC = "last_activity_asc";
const LAST_ACTIVITY_DESC = "last_activity_desc";

export const TOOL_CATEGORIES: Record<string, readonly string[]> = {
  shell: ["Bash", "exec_command", "shell", "shell_command", "run_command", "command_status", "send_command_input"],
  file_read: ["Read", "read_file", "view_file", "view_file_outline", "view_code_item", "NotebookRead", "list_dir"],
  file_write: [
    "Edit", "Write", "MultiEdit", "NotebookEdit", "apply_patch", "edit_file", "write_file",
    "write_to_file", "replace_file_content", "multi_replace_file_content",
  ],
  search: ["Grep", "Glob", "find_by_name", "grep_search", "LS"],
  subagent: ["Agent", "Task", "invoke_subagent", "spawn_agent", "send_message", "wait", "swarm"],
  web: ["WebFetch", "WebSearch", "search_web", "read_url_content"],
  mcp: ["call_mcp_tool"],
};

function clampLimit(raw: string | null, def = DEFAULT_LIMIT): number {
  if (!raw) return def;
  const n = parseInt(raw, 10);
  if (isNaN(n) || n < 1) return def;
  return Math.min(n, MAX_LIMIT);
}

function clampOffset(raw: string | null | undefined): number {
  if (raw === null || raw === undefined || raw === "") return 0;
  if (!/^[0-9]{1,5}$/.test(raw)) throw new ClientError(400, "Invalid offset");
  return Math.min(Number(raw), MAX_OFFSET);
}

function boolFilter(name: string, raw: string | null | undefined): boolean | null {
  if (raw === null || raw === undefined || raw === "") return null;
  if (raw === "true" || raw === "1") return true;
  if (raw === "false" || raw === "0") return false;
  throw new ClientError(400, `Invalid ${name}: expected true or false`);
}

function nonNegativeIntFilter(name: string, raw: string | null | undefined): number | null {
  if (raw === null || raw === undefined || raw === "") return null;
  if (!/^[0-9]{1,6}$/.test(raw)) throw new ClientError(400, `Invalid ${name}`);
  return Number(raw);
}

const NANOS_RE = /^[0-9]{1,20}$/;
const MAX_U64_NANOS = 18_446_744_073_709_551_615n;

function validateNanos(name: string, raw: string | null | undefined): string | null {
  if (raw === null || raw === undefined || raw === "") return null;
  if (!NANOS_RE.test(raw) || BigInt(raw) > MAX_U64_NANOS) {
    throw new ClientError(400, `Invalid ${name}`);
  }
  return BigInt(raw).toString();
}

const invertNegativeDigits = (expr: string) =>
  `replace(replace(replace(replace(replace(replace(replace(replace(replace(replace(${expr},'0','z'),'1','y'),'2','x'),'3','w'),'4','v'),'5','u'),'6','t'),'7','s'),'8','r'),'9','q')`;
const restoreNegativeDigits = (expr: string) =>
  `replace(replace(replace(replace(replace(replace(replace(replace(replace(replace(${expr},'z','0'),'y','1'),'x','2'),'w','3'),'v','4'),'u','5'),'t','6'),'s','7'),'r','8'),'q','9')`;
const nanoKey = (expr: string) =>
  `(CASE WHEN substr(${expr}, 1, 1) = '-' THEN '0:' || printf('%09d', 999999999 - length(${expr})) || ':' || ${invertNegativeDigits(expr)} ELSE '1:' || printf('%09d', length(${expr})) || ':' || ${expr} END)`;
const unwrapNanoKey = (keyExpr: string) => restoreNegativeDigits(`SUBSTR(${keyExpr}, 13)`);
const nanoKeyLiteral = (canonicalUnsigned: string): string =>
  `1:${String(canonicalUnsigned.length).padStart(9, "0")}:${canonicalUnsigned}`;
const asciiLower = (value: string): string => value.replace(/[A-Z]/g, ch => ch.toLowerCase());
const needsRawJsonEscape = (value: string): boolean => /[\\"\u0000-\u001f]/.test(value);

function escapeLikePattern(term: string): string {
  return term.replace(/[\\%_]/g, "\\$&").replace(/\*/g, "%");
}

function buildPatternFilter(
  column: "tool_name" | "name",
  raw: string,
  bindings: (string | number)[],
  suppressIndex = false,
): string {
  if (raw.length > MAX_FILTER_LEN) throw new ClientError(400, `Invalid ${column}`);
  if (!raw.includes(",") && !raw.includes("*")) {
    bindings.push(raw);
    return `${suppressIndex ? "+" : ""}${column} = ?`;
  }
  const terms = raw.split(",").map(t => t.trim()).filter(Boolean);
  if (terms.length === 0 || terms.length > MAX_FILTER_TERMS) {
    throw new ClientError(400, `Invalid ${column}`);
  }
  const parts: string[] = [];
  for (const term of terms) {
    if (term.includes("*")) {
      parts.push(`LOWER(${column}) LIKE LOWER(?) ESCAPE '\\'`);
      bindings.push(escapeLikePattern(term));
    } else {
      parts.push(`LOWER(${column}) = LOWER(?)`);
      bindings.push(term);
    }
  }
  return `(${parts.join(" OR ")})`;
}

function buildToolCategoryFilter(raw: string): string {
  const categories = [...new Set(raw.split(",").map(c => c.trim().toLowerCase()).filter(Boolean))];
  if (categories.length === 0 || categories.length > 8) {
    throw new ClientError(400, "Invalid tool_category");
  }
  const parts: string[] = [];
  for (const category of categories) {
    if (!Object.hasOwn(TOOL_CATEGORIES, category)) {
      throw new ClientError(400, `Invalid tool_category: expected one of ${Object.keys(TOOL_CATEGORIES).join(", ")}`);
    }
    const names = TOOL_CATEGORIES[category];
    if (category === "mcp") {
      parts.push("(LOWER(tool_name) LIKE 'mcp\\_%' ESCAPE '\\' OR LOWER(tool_name) = 'call_mcp_tool')");
    } else {
      const literals = names.map(name => `'${name.toLowerCase()}'`).join(", ");
      parts.push(`LOWER(tool_name) IN (${literals})`);
    }
  }
  return `(${parts.join(" OR ")})`;
}

function startOrder(raw: string | null | undefined, def = START_DESC): string {
  if (raw === START_ASC) return "ASC";
  if (raw === START_DESC) return "DESC";
  return def === START_ASC ? "ASC" : "DESC";
}

function traceOrder(raw: string | null | undefined): { column: string; direction: string } {
  switch (raw) {
    case START_ASC:
      return { column: "start", direction: "ASC" };
    case LAST_ACTIVITY:
    case LAST_ACTIVITY_DESC:
      return { column: "last_activity", direction: "DESC" };
    case LAST_ACTIVITY_ASC:
      return { column: "last_activity", direction: "ASC" };
    default:
      return { column: "start", direction: "DESC" };
  }
}

function intFilter(raw: string | null | undefined): number | null {
  if (raw === null || raw === undefined || raw === "") return null;
  const n = parseInt(raw, 10);
  return Number.isFinite(n) ? n : null;
}

function statusFilter(raw: string | null | undefined): number | null {
  if (raw === null || raw === undefined) return null;
  const normalized = raw.trim().toLowerCase();
  if (normalized === "") return null;
  if (normalized === "0" || normalized === "unset") return 0;
  if (normalized === "1" || normalized === "ok") return 1;
  if (normalized === "2" || normalized === "error") return 2;
  throw new ClientError(400, "Invalid status: expected 0/unset, 1/ok, or 2/error");
}

export async function insertSpans(env: Env, tenantId: string, deviceId: string, rows: Row[]): Promise<void> {
  if (rows.length === 0) return;
  const expectedTraces = new Map<string, string>();
  for (const row of rows) {
    const previousTrace = expectedTraces.get(row.span_id);
    if (previousTrace !== undefined && previousTrace !== row.trace_id) {
      throw new ClientError(409, "Span belongs to another trace");
    }
    expectedTraces.set(row.span_id, row.trace_id);
  }
  // Repeated lifecycle reports share an ID. Read ownership once per unique ID,
  // using one tenant binding plus at most 99 IDs per D1 statement.
  const ids = [...expectedTraces.keys()];
  const ownershipStatements = () => {
    const statements: D1PreparedStatement[] = [];
    for (let offset = 0; offset < ids.length; offset += 99) {
      const chunk = ids.slice(offset, offset + 99);
      statements.push(env.DB.prepare(
        `SELECT span_id, source_device_id, trace_id FROM spans WHERE tenant_id = ? AND span_id IN (${chunk.map(() => "?").join(",")})`,
      ).bind(tenantId, ...chunk));
    }
    return statements;
  };
  type Owner = { span_id: string; source_device_id: string; trace_id: string };
  const owners = await env.DB.batch<Owner>(ownershipStatements());
  const conflicts = (owner: Owner) => owner.source_device_id !== deviceId || owner.trace_id !== expectedTraces.get(owner.span_id);
  if (owners.some(result => result.results.some(conflicts))) {
    throw new ClientError(409, "Span belongs to another capture device or trace");
  }

  // Idempotent-monotonic upsert. The hook layer is a distributed, retrying,
  // multi-process emitter with no delivery-order guarantee: the same span_id is
  // reported provisionally on open, again on close, and (for the session root)
  // again on every resume. `INSERT OR REPLACE` let the last-delivered report win
  // — so a retried provisional could revert a finalized span, and a resume could
  // shove the session root's start forward past its own history.
  // Lifecycle extents keep earliest start/latest end. Tool completion outranks
  // a provisional open, and a runtime-reported duration outranks inferred
  // hook-pair timing: keep that report's start AND end together. This prevents
  // pre-hook overhead from expanding a precise tool duration on merge.
  // Equal-quality reports pick content by latest end; ties favour the newcomer.
  // Replays and out-of-order delivery otherwise converge. nanos are CAST to
  // INTEGER (< 2^63) only for comparison; the stored value stays the TEXT we got.
  // Only fixed SQL aliases and attribute literals below may reach this helper;
  // never pass request-derived strings here. User filters are bound separately.
  const hasAttr = (prefix: string, key: string, value?: string) =>
    `EXISTS (SELECT 1 FROM json_each(${prefix}attrs_json) a WHERE
      json_extract(a.value, '$.key') = '${key}'${value === undefined ? "" :
      ` AND json_extract(a.value, '$.value.stringValue') = '${value}'`})`;
  const quality = (prefix: string) => `(CASE
    WHEN ${prefix}tool_name IS NULL THEN 0
    WHEN ${hasAttr(prefix, "gently.tool_state", "closed")}
      OR ${hasAttr(prefix, "gently.event", "PostToolUse")}
      OR ${hasAttr(prefix, "gently.event", "PostToolUseFailure")}
    THEN CASE WHEN ${hasAttr(prefix, "gently.tool_duration_ms")} THEN 2 ELSE 1 END
    ELSE 0 END)`;
  // Usage reports rank by how much they can know: a live report (2) over a
  // backfilled original read from its own session's transcript or rollout
  // (1) over a copy (0: a response copied into another session's transcript,
  // live or backfilled). Every lower-ranked report also carries
  // gently.usage.copied, which collectors before ranks treat as "record only
  // when nothing is stored", so none of them can displace a stored report.
  const usageRank = (attrs: string) => `(CASE
    WHEN NOT EXISTS (SELECT 1 FROM json_each(${attrs}) c WHERE json_extract(c.value, '$.key') = 'gently.usage.copied'
      AND json_extract(c.value, '$.value.stringValue') = 'true') THEN 2
    WHEN EXISTS (SELECT 1 FROM json_each(${attrs}) b WHERE json_extract(b.value, '$.key') = 'gently.usage.backfill'
      AND json_extract(b.value, '$.value.stringValue') = 'original') THEN 1
    ELSE 0 END)`;
  const incomingQuality = "(SELECT incoming_quality FROM decision)";
  // When rank decides, times never blend: the kept report's stand.
  const rankDecides = "(SELECT rank_decides FROM decision)";
  const storedQuality = "(SELECT stored_quality FROM decision)";
  const newer = "(SELECT prefer_incoming FROM decision)";
  const pick = (col: string) => `${col} = CASE WHEN ${newer} THEN excluded.${col} ELSE ${col} END`;
  // A later report never degrades what is stored: a turn id is never cleared,
  // a usage report that omits the executing agent keeps the stored one (a late
  // block read after its agent closed), and usage counts keep whichever report
  // has the larger output_tokens (Claude writes one line per content block, so
  // a partial live read can be followed by a final backfill or vice versa)
  // without ever degrading attribution.
  const KEPT_USAGE_KEYS = "('gently.agent_id', 'gently.agent_type')";
  const KEPT_TURN_OPEN_KEYS =
    "('gently.prompt', 'gently.prompt.bytes', 'gently.prompt.raw_ref', 'gently.prompt.sha256', 'gently.prompt.key_epoch', 'gently.initial_num_steps', 'gently.turn_trigger', 'gently.prompt_id', 'gently.turn_id')";
  const isUsageCountKey = (alias: string) =>
    `(json_extract(${alias}.value, '$.key') LIKE 'gently.usage.%' AND json_extract(${alias}.value, '$.key') NOT IN ('gently.usage.copied', 'gently.usage.backfill'))`;
  const incomingMoreComplete = "(SELECT incoming_more_complete FROM decision)";
  const countsFromOther =
    `(CASE WHEN ${newer} THEN (SELECT stored_more_complete FROM decision) ELSE ${incomingMoreComplete} END)`;
  const mergedAttrs = `CASE WHEN (excluded.name = 'model_request' AND (${newer} OR ${incomingMoreComplete}))
      OR (excluded.name LIKE 'turn:%' AND ((${newer} AND spans.attrs_json IS NOT NULL) OR (NOT ${newer} AND excluded.attrs_json IS NOT NULL))) THEN (
      SELECT json_group_array(json(v)) FROM (
        SELECT a.value AS v FROM json_each(CASE WHEN ${newer} THEN COALESCE(excluded.attrs_json, '[]') ELSE COALESCE(spans.attrs_json, '[]') END) a
        WHERE NOT (excluded.name = 'model_request' AND ${countsFromOther} AND ${isUsageCountKey("a")})
        UNION ALL
        SELECT o.value FROM json_each(CASE WHEN ${newer} THEN COALESCE(spans.attrs_json, '[]') ELSE COALESCE(excluded.attrs_json, '[]') END) o
        WHERE (excluded.name = 'model_request' AND ${countsFromOther} AND ${isUsageCountKey("o")})
          OR (((${newer} AND excluded.name = 'model_request' AND json_extract(o.value, '$.key') IN ${KEPT_USAGE_KEYS})
              OR (excluded.name LIKE 'turn:%' AND json_extract(o.value, '$.key') IN ${KEPT_TURN_OPEN_KEYS}))
            AND NOT EXISTS (SELECT 1 FROM json_each(CASE WHEN ${newer} THEN COALESCE(excluded.attrs_json, '[]') ELSE COALESCE(spans.attrs_json, '[]') END) n
              WHERE json_extract(n.value, '$.key') = json_extract(o.value, '$.key')))))
    ELSE CASE WHEN ${newer} THEN excluded.attrs_json ELSE spans.attrs_json END END`;
  // Materialize the previous report and merge decision once, before mutation.
  // Re-expanding JSON predicates for every column makes batch SQL unnecessarily
  // large and repeatedly scans the same attribute array.
  const sql = `WITH previous AS MATERIALIZED (
         SELECT ${quality("spans.")} AS quality,
           COALESCE(end_unix_nano, start_unix_nano) AS endpoint,
           CASE WHEN name = 'model_request' THEN ${usageRank("spans.attrs_json")} ELSE 2 END AS rank,
           CASE WHEN name = 'model_request' THEN COALESCE((
             SELECT CAST(json_extract(a.value, '$.value.stringValue') AS INTEGER)
             FROM json_each(spans.attrs_json) a
             WHERE json_extract(a.value, '$.key') = 'gently.usage.output_tokens'
             LIMIT 1), -1) ELSE -1 END AS output_tokens
         FROM spans WHERE tenant_id = ?1 AND span_id = ?2
       ), decision AS MATERIALIZED (
         SELECT ?18 AS incoming_quality, COALESCE(MAX(quality), 0) AS stored_quality,
           (?20 != COALESCE(MAX(rank), ?20) OR ?20 < 2) AS rank_decides,
           (?21 > COALESCE(MAX(output_tokens), -1)) AS incoming_more_complete,
           (COALESCE(MAX(output_tokens), -1) > ?21) AS stored_more_complete,
           -- A lower-ranked usage report records a call only when nothing
           -- better is stored: a copy carries no turn, a session root parent
           -- and the fork's resource; a backfill knows no live turn span or
           -- pane. A higher-ranked one always replaces it. Equal ranks below
           -- live keep the first report, so a re-run changes nothing.
           CASE
             WHEN COUNT(*) = 0 THEN 1
             WHEN ?20 > MAX(rank) THEN 1
             WHEN ?20 < MAX(rank) OR ?20 < 2 THEN 0
             ELSE (?18 > COALESCE(MAX(quality), 0) OR
               (?18 = COALESCE(MAX(quality), 0) AND
                 CAST(COALESCE(?9, ?8) AS INTEGER) >= CAST(MAX(endpoint) AS INTEGER)))
           END AS prefer_incoming
         FROM previous
       )
       INSERT INTO spans
        (tenant_id, span_id, source_device_id, trace_id, parent_span_id, name, kind,
         start_unix_nano, end_unix_nano, status,
         session_id, harness, tool_name, tool_use_id, turn_id,
         attrs_json, resource_json, resource_id, ingested_unix_nano)
       VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?19, ?15, NULL,
         (SELECT id FROM span_resources WHERE tenant_id = ?1 AND device_id = ?3 AND resource_json = ?16), ?17)
       ON CONFLICT(tenant_id, span_id) DO UPDATE SET
         start_unix_nano = CASE
           WHEN ${rankDecides} OR ${incomingQuality} = 2 OR ${storedQuality} = 2
           THEN CASE WHEN ${newer} THEN excluded.start_unix_nano ELSE spans.start_unix_nano END
           WHEN CAST(excluded.start_unix_nano AS INTEGER) < CAST(start_unix_nano AS INTEGER)
           THEN excluded.start_unix_nano ELSE start_unix_nano END,
         end_unix_nano = CASE
           WHEN ${rankDecides} OR ${incomingQuality} != ${storedQuality} OR ${incomingQuality} = 2
           THEN CASE WHEN ${newer} THEN excluded.end_unix_nano ELSE spans.end_unix_nano END
           WHEN CAST(COALESCE(excluded.end_unix_nano, excluded.start_unix_nano) AS INTEGER)
              > CAST(COALESCE(end_unix_nano, start_unix_nano) AS INTEGER)
           THEN excluded.end_unix_nano ELSE end_unix_nano END,
         ${pick("status")},
         ${pick("name")},
         ${pick("kind")},
         ${pick("parent_span_id")},
         session_id = CASE WHEN ${newer} THEN COALESCE(excluded.session_id, session_id) ELSE COALESCE(session_id, excluded.session_id) END,
         harness = CASE WHEN ${newer} THEN COALESCE(excluded.harness, harness) ELSE COALESCE(harness, excluded.harness) END,
         ${pick("tool_name")},
         ${pick("tool_use_id")},
         turn_id = CASE WHEN ${newer} THEN COALESCE(excluded.turn_id, turn_id) ELSE COALESCE(turn_id, excluded.turn_id) END,
         attrs_json = ${mergedAttrs},
         ${pick("resource_json")},
         ${pick("resource_id")},
         ${pick("ingested_unix_nano")}
         WHERE source_device_id = excluded.source_device_id AND trace_id = excluded.trace_id`;
  const stmts = rows.map((r) =>
    env.DB.prepare(sql).bind(
      tenantId,
      r.span_id,
      deviceId,
      r.trace_id,
      r.parent_span_id,
      r.name,
      r.kind,
      r.start_unix_nano,
      r.end_unix_nano,
      r.status,
      r.session_id,
      r.harness,
      r.tool_name,
      r.tool_use_id,
      r.attrs_json,
      r.resource_json,
      r.ingested_unix_nano,
      toolReportQuality(r),
      r.turn_id,
      usageReportRank(r),
      usageOutputTokens(r),
    ),
  );

  // One statement stores every distinct resource in the request, ahead of the
  // upserts in the same transaction, so a request stays within D1's Free-plan
  // query budget however its spans divide between resources.
  const resources = [...new Set(rows.map(r => r.resource_json))];
  const storeResources = env.DB.prepare(
    `INSERT INTO span_resources (tenant_id, device_id, resource_json)
     VALUES ${resources.map((_, i) => `(?1, ?2, ?${i + 3})`).join(", ")}
     ON CONFLICT (tenant_id, device_id, resource_json) DO NOTHING`,
  ).bind(tenantId, deviceId, ...resources);

  await env.DB.batch([storeResources, ...stmts]);
  // A competing device may claim an absent ID after preflight. The guarded
  // upsert cannot overwrite it, and verification reports the conflict safely.
  const storedOwners = await env.DB.batch<Owner>(ownershipStatements());
  const stored = storedOwners.flatMap(result => result.results);
  if (stored.length !== ids.length || stored.some(conflicts)) {
    throw new ClientError(409, "Span belongs to another capture device or trace");
  }
}

/** The rank `usageRank` gives a stored row, for the incoming report. */
function usageReportRank(row: Row): number {
  if (row.name !== "model_request") return 2;
  const attrs = JSON.parse(row.attrs_json) as Array<{key: string; value?: {stringValue?: string}}>;
  const has = (key: string, value: string) => attrs.some(a => a.key === key && a.value?.stringValue === value);
  if (!has("gently.usage.copied", "true")) return 2;
  return has("gently.usage.backfill", "original") ? 1 : 0;
}

/** Reported output_tokens on an incoming model_request span, or -1 if absent. */
function usageOutputTokens(row: Row): number {
  if (row.name !== "model_request") return -1;
  const attrs = JSON.parse(row.attrs_json) as Array<{key: string; value?: {stringValue?: string}}>;
  const raw = attrs.find(a => a.key === "gently.usage.output_tokens")?.value?.stringValue;
  if (raw === undefined) return -1;
  const n = Number.parseInt(raw, 10);
  return Number.isFinite(n) ? n : -1;
}

function toolReportQuality(row: Row): number {
  if (row.tool_name === null) return 0;
  const attrs = JSON.parse(row.attrs_json) as Array<{key: string; value?: {stringValue?: string}}>;
  const has = (key: string, value: string) => attrs.some(a => a.key === key && a.value?.stringValue === value);
  const closed = has("gently.tool_state", "closed") ||
    has("gently.event", "PostToolUse") || has("gently.event", "PostToolUseFailure");
  if (!closed) return 0;
  return attrs.some(a => a.key === "gently.tool_duration_ms") ? 2 : 1;
}

export interface TraceSummary {
  trace_id: string;
  session_id: string | null;
  harness: string | null;
  device_id: string | null;
  cwd: string | null;
  models: string[];
  start: string;
  last_activity: string;
  duration_ms: number | null;
  span_count: number;
  tool_count: number;
  error_count: number;
  turn_count: number;
  subagent_count: number;
  // Token usage of the trace's model_request spans; null when none.
  usage: UsageSummary | null;
}

// Older producers lifted tool_name onto permission markers. Keep those rows
// visible in traces/searches, but do not treat observations as tool executions.
// Pre-filter with LIKE before invoking json_each so 99%+ of tool spans skip JSON parsing.
const TOOL_EXECUTION = `tool_name IS NOT NULL AND NOT (
  attrs_json LIKE '%Permission%' AND EXISTS (
    SELECT 1 FROM json_each(attrs_json) a
    WHERE json_extract(a.value, '$.key') = 'gently.event'
      AND json_extract(a.value, '$.value.stringValue') IN ('PermissionRequest', 'PermissionDenied')
  )
)`;

const TRACE_CWD = (tenantBinding: string, traceCol: string) => `COALESCE(
  (SELECT json_extract(a.value, '$.value.stringValue')
   FROM (
     SELECT DISTINCT cs.resource_id, cs.source_device_id, cs.resource_json
     FROM spans cs
     WHERE cs.tenant_id = ${tenantBinding} AND cs.trace_id = ${traceCol}
   ) d
   LEFT JOIN span_resources cr
     ON cr.id = d.resource_id AND cr.tenant_id = ${tenantBinding} AND cr.device_id = d.source_device_id
   JOIN json_each(COALESCE(d.resource_json, cr.resource_json)) a
   WHERE COALESCE(d.resource_json, cr.resource_json) LIKE '%gently.cwd%'
     AND json_extract(a.value, '$.key') = 'gently.cwd'
     AND NULLIF(json_extract(a.value, '$.value.stringValue'), '') IS NOT NULL
   LIMIT 1),
  (SELECT u.cwd FROM usage_counted u
   WHERE u.tenant_id = ${tenantBinding} AND u.trace_id = ${traceCol} AND NULLIF(u.cwd, '') IS NOT NULL
   LIMIT 1)
)`;

const TRACE_MODELS = (tenantBinding: string, traceCol: string) => `(
  SELECT json_group_array(model) FROM (
    SELECT DISTINCT model FROM (
      SELECT u.model AS model FROM usage_counted u
      WHERE u.tenant_id = ${tenantBinding} AND u.trace_id = ${traceCol} AND NULLIF(u.model, '') IS NOT NULL
      UNION
      SELECT json_extract(a.value, '$.value.stringValue') AS model
      FROM spans ms, json_each(ms.attrs_json) a
      WHERE ms.tenant_id = ${tenantBinding} AND ms.trace_id = ${traceCol}
        AND ms.attrs_json LIKE '%gently.model%'
        AND json_extract(a.value, '$.key') = 'gently.model'
        AND NULLIF(json_extract(a.value, '$.value.stringValue'), '') IS NOT NULL
    )
    ORDER BY model
  )
)`;

export async function traces(
  env: Env,
  tenantId: string,
  params: {
    limit?: string | null;
    offset?: string | null;
    harness?: string | null;
    session_id?: string | null;
    device_id?: string | null;
    cwd?: string | null;
    model?: string | null;
    has_errors?: string | null;
    min_turns?: string | null;
    since?: string | null;
    until?: string | null;
    order?: string | null;
  },
): Promise<TraceSummary[]> {
  const limit = clampLimit(params.limit ?? null);
  const offset = clampOffset(params.offset);
  const hasErrors = boolFilter("has_errors", params.has_errors);
  const minTurns = nonNegativeIntFilter("min_turns", params.min_turns);
  const since = validateNanos("since", params.since);
  const until = validateNanos("until", params.until);
  const candidateConditions: string[] = [];
  const candidateBindings: (string | number)[] = [];

  if (since) {
    candidateConditions.push(`${nanoKey("start_unix_nano")} >= ?`);
    candidateBindings.push(nanoKeyLiteral(since));
  }
  if (params.harness) {
    // When session_id is also set, keep SQLite on idx_spans_session_start_key.
    candidateConditions.push(`${params.session_id ? "+" : ""}harness = ?`);
    candidateBindings.push(params.harness);
  }
  if (params.session_id) {
    candidateConditions.push("session_id = ?");
    candidateBindings.push(params.session_id);
  }
  if (params.device_id) {
    candidateConditions.push(`${params.session_id ? "+" : ""}source_device_id = ?`);
    candidateBindings.push(params.device_id);
  }
  if (until) {
    candidateConditions.push(`${nanoKey("start_unix_nano")} <= ?`);
    candidateBindings.push(nanoKeyLiteral(until));
  }
  if (hasErrors === true && !params.session_id) {
    // Narrow candidate traces to traces with at least one status=2 tool span
    // via idx_spans_status_start_key instead of scanning all tenant spans.
    candidateConditions.push(`${params.harness ? "+" : ""}status = 2 AND +tool_name IS NOT NULL`);
  }

  // Evaluate candidate trace membership, cwd and model predicates on the
  // full trace so partial-span filters do not truncate trace-wide aggregates.
  const ctes: string[] = [];
  const cteBindings: (string | number)[] = [];
  const traceConditions: string[] = [];
  const traceBindings: (string | number)[] = [];
  const hasCandidateFilter = candidateConditions.length > 0;
  if (hasCandidateFilter) {
    // Unary `+trace_id` preserves TEXT value/type verbatim while preventing
    // SQLite from scanning all rows of `spans` in `idx_spans_trace_end` order
    // just to avoid a temp B-tree for DISTINCT instead of seeking session/harness/start.
    ctes.push(`candidate_traces AS MATERIALIZED (
      SELECT DISTINCT +trace_id AS trace_id
      FROM spans
      WHERE ${["tenant_id = ?", ...candidateConditions].join(" AND ")}
    )`);
    cteBindings.push(tenantId, ...candidateBindings);
  }
  if (params.cwd) {
    if (params.cwd.length > MAX_FILTER_LEN) throw new ClientError(400, "Invalid cwd");
    const cwdLower = asciiLower(params.cwd);
    const cwdPreFilter = needsRawJsonEscape(cwdLower) ? "" : "AND INSTR(LOWER(resource_json), ?) > 0";
    const csPreFilter = needsRawJsonEscape(cwdLower) ? "" : "AND INSTR(LOWER(cs.resource_json), ?) > 0";
    ctes.push(`matched_resources AS MATERIALIZED (
      SELECT id, device_id
      FROM span_resources
      WHERE tenant_id = ?
        ${cwdPreFilter}
        AND EXISTS (
          SELECT 1 FROM json_each(resource_json) a
          WHERE json_extract(a.value, '$.key') = 'gently.cwd'
            AND INSTR(LOWER(COALESCE(json_extract(a.value, '$.value.stringValue'), '')), ?) > 0
        )
    )`);
    cteBindings.push(tenantId);
    if (!needsRawJsonEscape(cwdLower)) cteBindings.push(cwdLower);
    cteBindings.push(cwdLower);
    traceConditions.push(`(
      EXISTS (
        SELECT 1 FROM spans cs
        WHERE cs.tenant_id = ? AND cs.trace_id = grouped.trace_id
          AND (
            (cs.resource_id IS NOT NULL AND EXISTS (
              SELECT 1 FROM matched_resources mr
              WHERE mr.id = cs.resource_id AND mr.device_id = cs.source_device_id
            ))
            OR (cs.resource_json IS NOT NULL
                ${csPreFilter}
                AND EXISTS (
                  SELECT 1 FROM json_each(cs.resource_json) a
                  WHERE json_extract(a.value, '$.key') = 'gently.cwd'
                    AND INSTR(LOWER(COALESCE(json_extract(a.value, '$.value.stringValue'), '')), ?) > 0
                ))
          )
      )
      OR EXISTS (
        SELECT 1 FROM usage_counted u
        WHERE u.tenant_id = ? AND u.trace_id = grouped.trace_id
          AND INSTR(LOWER(COALESCE(u.cwd, '')), ?) > 0
      )
    )`);
    traceBindings.push(tenantId);
    if (!needsRawJsonEscape(cwdLower)) traceBindings.push(cwdLower);
    traceBindings.push(cwdLower, tenantId, cwdLower);
  }
  if (params.model) {
    if (params.model.length > MAX_FILTER_LEN) throw new ClientError(400, "Invalid model");
    const modelLower = asciiLower(params.model);
    traceConditions.push(`(
      EXISTS (
        SELECT 1 FROM usage_counted u
        WHERE u.tenant_id = ? AND u.trace_id = grouped.trace_id
          AND INSTR(LOWER(COALESCE(u.model, '')), ?) > 0
      )
      OR EXISTS (
        SELECT 1 FROM spans ms
        WHERE ms.tenant_id = ? AND ms.trace_id = grouped.trace_id
          AND ms.attrs_json LIKE '%gently.model%'
          AND EXISTS (
            SELECT 1 FROM json_each(ms.attrs_json) a
            WHERE json_extract(a.value, '$.key') = 'gently.model'
              AND INSTR(LOWER(COALESCE(json_extract(a.value, '$.value.stringValue'), '')), ?) > 0
          )
      )
    )`);
    traceBindings.push(tenantId, modelLower, tenantId, modelLower);
  }

  const havingParts: string[] = [];
  const havingBindings: (string | number)[] = [];
  if (hasErrors === true) {
    havingParts.push(`SUM(status = 2 AND (${TOOL_EXECUTION})) > 0`);
  } else if (hasErrors === false) {
    havingParts.push(`SUM(status = 2 AND (${TOOL_EXECUTION})) = 0`);
  }
  if (minTurns !== null) {
    havingParts.push("COUNT(DISTINCT turn_id) >= ?");
    havingBindings.push(minTurns);
  }

  const having = havingParts.length > 0 ? `HAVING ${havingParts.join(" AND ")}` : "";
  const traceWhere = traceConditions.length > 0 ? `WHERE ${traceConditions.join(" AND ")}` : "";
  const order = traceOrder(params.order);
  // CROSS JOIN forces the small `candidate_traces` CTE to drive the outer loop
  // so `s` seeks `(tenant_id, trace_id)` instead of scanning all tenant spans
  // in `idx_spans_trace_end` order to avoid a temp B-tree for GROUP BY.
  const groupedSource = hasCandidateFilter
    ? "FROM candidate_traces ct CROSS JOIN spans s ON s.trace_id = ct.trace_id WHERE s.tenant_id = ? GROUP BY ct.trace_id"
    : "FROM spans WHERE tenant_id = ? GROUP BY trace_id";

  ctes.push(`grouped AS MATERIALIZED (
     SELECT ${hasCandidateFilter ? "ct.trace_id" : "trace_id"} AS trace_id, MAX(session_id) AS session_id, MAX(harness) AS harness,
            MIN(source_device_id) AS device_id,
            ${unwrapNanoKey(`MIN(${nanoKey("start_unix_nano")})`)} AS start,
            ${unwrapNanoKey(`MAX(${nanoKey("COALESCE(NULLIF(end_unix_nano, ''), start_unix_nano)")})`)} AS last_activity,
            COUNT(*) AS span_count,
            SUM(${TOOL_EXECUTION}) AS tool_count,
            -- error_count is failed TOOL calls only. Turn spans carry status=2 on
            -- StopFailure (an aborted/interrupted turn - common in long autonomous
            -- loops) and the session root can too; counting those would drown the
            -- tool-failure signal. The status stays on those spans for rendering;
            -- it just doesn't count here. tool_name IS NOT NULL ⇒ it's a tool span.
            SUM(status = 2 AND (${TOOL_EXECUTION})) AS error_count,
            COUNT(DISTINCT turn_id) AS turn_count,
            SUM(name LIKE 'agent:%') AS subagent_count
     ${groupedSource}
     ${having}
  )`);
  ctes.push(`page AS MATERIALIZED (
     SELECT * FROM grouped
     ${traceWhere}
     ORDER BY ${nanoKey(order.column)} ${order.direction}
     LIMIT ? OFFSET ?
  )`);

  // Usage, cwd and models are looked up per returned trace only, after the limit.
  const stmt = env.DB.prepare(
    `WITH ${ctes.join(",\n")}
     SELECT page.*,
            ${TRACE_CWD("?", "page.trace_id")} AS cwd,
            ${TRACE_MODELS("?", "page.trace_id")} AS models,
            (CAST(page.last_activity AS REAL) - CAST(page.start AS REAL)) / 1e6 AS duration_ms,
            ${usageSummary("u.tenant_id = ? AND u.trace_id = page.trace_id")} AS usage
     FROM page
     ORDER BY ${nanoKey(`page.${order.column}`)} ${order.direction}`,
  ).bind(
    ...cteBindings,
    tenantId,
    ...havingBindings,
    ...traceBindings,
    limit,
    offset,
    tenantId, tenantId, tenantId, // TRACE_CWD (3)
    tenantId, tenantId,           // TRACE_MODELS (2)
    tenantId,                     // usageSummary (1)
  );

  const result = await stmt.all<TraceSummary & { models?: string | string[] }>();
  return result.results.map(row => ({
    ...parseUsageSummary(row),
    models: typeof row.models === "string" ? JSON.parse(row.models) : (Array.isArray(row.models) ? row.models : []),
  }));
}

// One turn of a trace: a user prompt and everything it caused. `turn_span_id`,
// `name`, `parent_span_id` and `ordinal` come from the turn:N span and are null
// for a turn known only from hook receipts (historical Codex turns, see
// migrations/0002). Bounds and counts aggregate every tagged member.
export interface TurnSummary {
  turn_id: string;
  turn_span_id: string | null;
  name: string | null;
  parent_span_id: string | null;
  ordinal: number | null;
  start: string;
  end: string;
  span_count: number;
  tool_count: number;
  error_count: number;
  prompt_bytes: number | null;
  // Token usage of the turn's model_request spans; null when none.
  usage: UsageSummary | null;
}

// Both CTEs group by turn_id under the (tenant_id, trace_id, turn_id, position)
// index, so each is an ordered scan of the trace with no GROUP BY sort; the only
// sort is the final ORDER BY over one row per turn.
export function turnsSql(bounds: { since: boolean; until: boolean }, direction: "ASC" | "DESC"): string {
  return `
  WITH turn AS MATERIALIZED (
    SELECT turn_id,
           ${unwrapNanoKey(`MIN(${nanoKey("start_unix_nano")})`)} AS start,
           ${unwrapNanoKey(`MAX(${nanoKey("COALESCE(NULLIF(end_unix_nano, ''), start_unix_nano)")})`)} AS end,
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
         turn.start, turn.end, turn.span_count, turn.tool_count, turn.error_count, turn.prompt_bytes,
         ${usageSummary("u.tenant_id = ?1 AND u.trace_id = ?2 AND u.turn_id = turn.turn_id")} AS usage
  FROM turn LEFT JOIN head ON head.turn_id = turn.turn_id
  WHERE 1 = 1 ${bounds.since ? `AND ${nanoKey("turn.start")} >= ?3` : ""} ${bounds.until ? `AND ${nanoKey("turn.start")} <= ?4` : ""}
  ORDER BY ${nanoKey("turn.start")} ${direction}
  LIMIT ?5`;
}

export async function turns(
  env: Env,
  tenantId: string,
  params: {
    trace_id?: string | null;
    since?: string | null;
    until?: string | null;
    limit?: string | null;
    order?: string | null;
  },
): Promise<TurnSummary[]> {
  const traceId = params.trace_id ?? "";
  requireTraceId(traceId);
  const since = validateNanos("since", params.since);
  const until = validateNanos("until", params.until);
  const direction = startOrder(params.order, START_ASC) as "ASC" | "DESC";
  const sql = turnsSql({ since: !!since, until: !!until }, direction);
  const res = await env.DB.prepare(sql)
    .bind(
      tenantId,
      traceId,
      since ? nanoKeyLiteral(since) : null,
      until ? nanoKeyLiteral(until) : null,
      clampLimit(params.limit ?? null, MAX_LIMIT),
    )
    .all<TurnSummary>();
  return res.results.map(parseUsageSummary);
}

export interface SpanRow {
  span_id: string;
  trace_id: string;
  parent_span_id: string | null;
  name: string;
  kind: number;
  start_unix_nano: string;
  end_unix_nano: string | null;
  status: number;
  session_id: string | null;
  harness: string | null;
  tool_name: string | null;
  tool_use_id: string | null;
  turn_id: string | null;
  attrs_json: string | null;
  resource_json: string | null;
  ingested_unix_nano: string;
  // Derived display bounds from the observations selected by `trace()`.
  // Their aggregation is not proof of complete capture or actual completion.
  effective_start_unix_nano: string;
  effective_end_unix_nano: string;
}


export interface TracePage { rows: SpanRow[]; next_cursor: string | null; complete: boolean }

// Page budgets, in response bytes. A page holds up to `rows` rows within `bytes`;
// a row too large to share a page comes back alone, up to `loneRowBytes`. Ingest
// accepts at most 1 MiB per request, so every stored row fits on some page.
interface Budget { rows: number; bytes: number; loneRowBytes: number }
const PAGE_ROWS = 100;
// Room for `{"rows":[…],"next_cursor":"<at most 4096 chars>","complete":false}`.
const PAGE_ENVELOPE = 4096 + 64;
const pageBudget = (rows: number): Budget => ({
  rows, bytes: 2 * 1024 * 1024 - PAGE_ENVELOPE, loneRowBytes: 8 * 1024 * 1024 - PAGE_ENVELOPE,
});
// Unpaged callers predate pagination and accept responses of up to 8 MiB.
const LEGACY: Budget = { rows: 10_000, bytes: 8 * 1024 * 1024, loneRowBytes: 8 * 1024 * 1024 };

// Rows are read in position order, (length(start), start, span_id), folded into
// one TEXT key so that an expression index serves both the keyset seek and the
// ORDER BY. For canonical unsigned decimal nanos this is numeric order across
// the whole u64 range; other stored strings still get one deterministic place,
// so no row is skipped. These must stay structurally identical to the
// idx_spans_trace_position and idx_spans_trace_end expressions in schema.sql.
const position = (start: string, span: string) =>
  `(printf('%09d', length(${start})) || ':' || ${start} || ':' || ${span})`;
const POSITION = position("start_unix_nano", "span_id");
const END = "COALESCE(end_unix_nano, start_unix_nano)";
const END_POSITION = `(printf('%09d', length(${END})) || ':' || ${END})`;
// Stored bytes never exceed a row's JSON size, so admitting rows by stored bytes
// cannot exclude a row that fits; the exact JSON size is checked afterwards.
const STORED_BYTES = SPAN_COLUMNS
  .map(column => `length(CAST(COALESCE(${spanColumn("spans", column)}, '') AS BLOB))`).join(" + ");

// Derived display bounds: parentless records use the trace's first start and
// last end in position order (exact for canonical u64 text); other records use
// own/direct-child minimum start and retain non-provisional ends, otherwise
// using direct-child maximum end or their own start. A page reads only its own
// rows and their direct children; the trace-wide bounds are two index seeks.
// Parentless rows carry those bounds, so admission counts them as row bytes.
// These observations do not prove capture completeness or actual completion.
// Raw bounds remain unchanged; TEXT avoids JS integer rounding.
// A turn-scoped page (?7) narrows only the candidate rows: parentless display
// bounds and child bounds stay trace-wide, so a row reads the same whether it
// was reached through its turn or through the whole trace.
export function tracePageSql(afterCursor: boolean, turnScoped = false): string {
  return `WITH agg AS MATERIALIZED (
       SELECT (SELECT start_unix_nano FROM spans WHERE tenant_id = ?1 AND trace_id = ?2
               ORDER BY ${POSITION} LIMIT 1) AS trace_min,
              (SELECT ${END} FROM spans WHERE tenant_id = ?1 AND trace_id = ?2
               ORDER BY ${END_POSITION} DESC LIMIT 1) AS trace_max
     ), candidate AS MATERIALIZED (
       SELECT span_id, ${POSITION} AS position,
              ${STORED_BYTES} + CASE WHEN parent_span_id IS NULL
                THEN length(CAST(agg.trace_min AS BLOB)) + length(CAST(agg.trace_max AS BLOB)) ELSE 0 END AS stored_bytes
       FROM spans CROSS JOIN agg WHERE tenant_id = ?1 AND trace_id = ?2 ${turnScoped ? "AND turn_id = ?7" : ""}
         ${afterCursor ? `AND ${POSITION} > ${position("?3", "?4")}` : ""}
       ORDER BY ${POSITION} LIMIT ?5 + 1
     ), ranked AS MATERIALIZED (
       SELECT span_id, position, ROW_NUMBER() OVER w AS rn, SUM(stored_bytes) OVER w AS bytes
       FROM candidate WINDOW w AS (ORDER BY position)
     ), page AS MATERIALIZED (
       SELECT span_id, position FROM ranked WHERE rn <= ?5 AND (rn = 1 OR bytes <= ?6)
     ), child_bounds AS MATERIALIZED (
       SELECT parent_span_id AS pid,
              MAX(CAST(${END} AS INTEGER)) AS cmax,
              MIN(CAST(start_unix_nano AS INTEGER)) AS cmin
       FROM spans
       WHERE tenant_id = ?1 AND trace_id = ?2 AND parent_span_id IN (SELECT span_id FROM page)
       GROUP BY parent_span_id
     )
     SELECT ${projection("s")},
            CAST(CASE
              WHEN s.parent_span_id IS NULL THEN agg.trace_min
              ELSE MIN(CAST(s.start_unix_nano AS INTEGER),
                       COALESCE(cb.cmin, CAST(s.start_unix_nano AS INTEGER)))
            END AS TEXT) AS effective_start_unix_nano,
            CAST(CASE
              -- Parentless display bounds use the whole recorded trace, even
              -- when the stored endpoint is non-provisional. A resumed root's
              -- latest SessionStart can extend that stored endpoint without a
              -- closing hook. The aggregate is an observation, not proof of
              -- actual completion; this case precedes the finalized check.
              WHEN s.parent_span_id IS NULL
                THEN agg.trace_max
              WHEN s.end_unix_nano IS NOT NULL AND s.end_unix_nano <> s.start_unix_nano
                THEN CAST(s.end_unix_nano AS INTEGER)
              ELSE COALESCE(cb.cmax, CAST(s.start_unix_nano AS INTEGER))
            END AS TEXT) AS effective_end_unix_nano,
            (SELECT COUNT(*) FROM candidate) AS candidates
     FROM page JOIN spans s ON s.tenant_id = ?1 AND s.span_id = page.span_id
     CROSS JOIN agg LEFT JOIN child_bounds cb ON cb.pid = s.span_id
     ORDER BY page.position`;
}

// A cursor names the last row returned and the trace generation the read began
// at. Its fields are positions, not credentials: every query stays tenant-scoped.
// A turn-scoped read carries its turn, and the cursor is valid only for the
// same scope: a page sequence never crosses from one turn into another or into
// the whole trace.
interface TraceCursor { v: 1; tenant: string; trace: string; generation: string; start: string; span: string; turn?: string }

function decodeCursor(raw: string | null, tenant: string, trace: string, turn: string | null): TraceCursor | null {
  if (!raw) return null;
  try {
    if (raw.length > 4096 || !/^[A-Za-z0-9_-]+$/.test(raw)) throw new Error();
    const cursor = JSON.parse(new TextDecoder("utf-8", {fatal:true,ignoreBOM:false}).decode(Uint8Array.from(atob(raw.replace(/-/g, "+").replace(/_/g, "/")), c => c.charCodeAt(0))));
    if (cursor?.v !== 1 || cursor.tenant !== tenant || cursor.trace !== trace
        || typeof cursor.generation !== "string" || !/^[0-9]{1,19}$/.test(cursor.generation)
        || typeof cursor.start !== "string" || cursor.start.length > 128
        || typeof cursor.span !== "string" || cursor.span.length === 0 || cursor.span.length > 256
        || (cursor.turn !== undefined && typeof cursor.turn !== "string")
        || (cursor.turn ?? null) !== turn) throw new Error();
    // Rebuild rather than spread: unknown fields never reach the next cursor.
    const rebuilt: TraceCursor = { v: 1, tenant, trace, generation: cursor.generation, start: cursor.start, span: cursor.span };
    if (turn !== null) rebuilt.turn = turn;
    return rebuilt;
  } catch { throw new ClientError(400, "Invalid trace cursor"); }
}
function encodeCursor(cursor: TraceCursor): string {
  if (!cursor.span || cursor.span.length > 256 || cursor.start.length > 128)
    throw new ClientError(413, "Stored trace position exceeds the continuation budget");
  const encoded = btoa(String.fromCharCode(...new TextEncoder().encode(JSON.stringify(cursor)))).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
  if (encoded.length > 4096) throw new ClientError(413, "Trace cursor exceeds the bounded continuation budget");
  return encoded;
}

function requireTraceId(traceId: string): void {
  if (!traceId || traceId.length > 256) throw new ClientError(400, "Invalid trace_id");
}

// Legacy callers receive a complete bounded trace or an explicit error; never a
// silently truncated array. New clients request page=1 and follow next_cursor.
export async function trace(env: Env, tenantId: string, traceId: string): Promise<SpanRow[]> {
  requireTraceId(traceId);
  const slice = await traceSlice(env, tenantId, traceId, null, LEGACY, null);
  if (slice.more) throw new ClientError(413, "Trace requires cursor pagination (page=1)");
  return slice.rows;
}

// A turn-scoped page (turnIdRaw) returns only rows of that turn, in trace
// position order. Generations are trace-wide, so a scoped read sees 409 on an
// out-of-position insert anywhere in its trace, not only within its turn.
export async function tracePage(env: Env, tenantId: string, traceId: string, cursorRaw: string | null, limitRaw: string | null, turnIdRaw: string | null = null): Promise<TracePage> {
  requireTraceId(traceId);
  if (turnIdRaw !== null && (turnIdRaw.length === 0 || turnIdRaw.length > 256)) throw new ClientError(400, "Invalid turn_id");
  const cursor = decodeCursor(cursorRaw, tenantId, traceId, turnIdRaw);
  if (limitRaw !== null && !/^(?:[1-9]|[1-9][0-9]|100)$/.test(limitRaw)) throw new ClientError(400, "Invalid page limit");
  const slice = await traceSlice(env, tenantId, traceId, cursor, pageBudget(limitRaw === null ? PAGE_ROWS : Number(limitRaw)), turnIdRaw);
  const last = slice.rows.at(-1);
  const next = slice.more && last
    ? encodeCursor({
      v: 1, tenant: tenantId, trace: traceId, generation: slice.generation, start: last.start_unix_nano, span: last.span_id,
      ...(turnIdRaw === null ? {} : { turn: turnIdRaw }),
    })
    : null;
  return { rows: slice.rows, next_cursor: next, complete: next === null };
}

interface TraceSlice { rows: SpanRow[]; more: boolean; generation: string }

// One page read. The generation and the page come from one D1 batch, which is
// one transaction, so they describe the same state of the trace.
async function traceSlice(env: Env, tenantId: string, traceId: string, cursor: TraceCursor | null, budget: Budget, turnId: string | null): Promise<TraceSlice> {
  const state = env.DB.prepare(
    `SELECT CAST(COALESCE((SELECT generation FROM trace_generations WHERE tenant_id = ?1 AND trace_id = ?2), 0) AS TEXT) AS generation,
            (SELECT start_unix_nano FROM spans WHERE tenant_id = ?1 AND trace_id = ?2 AND span_id = ?3 AND (?4 IS NULL OR turn_id = ?4)) AS cursor_start`,
  ).bind(tenantId, traceId, cursor?.span ?? null, turnId);
  // ?7 exists only in the turn-scoped statement; D1 checks the binding count.
  const page = env.DB.prepare(tracePageSql(cursor !== null, turnId !== null))
    .bind(tenantId, traceId, cursor?.start ?? null, cursor?.span ?? null, budget.rows, budget.bytes, ...(turnId === null ? [] : [turnId]));
  const [stateResult, pageResult] = await env.DB.batch<Record<string, unknown>>([state, page]);
  const { generation, cursor_start } = stateResult.results[0] as { generation: string; cursor_start: string | null };
  if (cursor && cursor.generation !== generation) {
    throw new ClientError(409, "Trace changed during pagination; repeat the query");
  }
  // An unchanged generation means the cursor's row has not moved, so a
  // different stored start can only be a forged position.
  if (cursor && cursor.start !== cursor_start) throw new ClientError(400, "Invalid trace cursor");
  const fetched = pageResult.results as unknown as (SpanRow & { candidates: number })[];
  const rows = fitRows(fetched.map(({ candidates: _, ...row }) => row), budget);
  return { rows, more: (fetched[0]?.candidates ?? 0) > rows.length, generation };
}

// The longest prefix whose JSON array fits the budget, or a lone oversized row.
function fitRows(rows: SpanRow[], budget: Budget): SpanRow[] {
  const encoder = new TextEncoder();
  let bytes = 2;
  for (const [index, row] of rows.entries()) {
    bytes += encoder.encode(JSON.stringify(row)).byteLength + (index > 0 ? 1 : 0);
    if (bytes <= budget.bytes) continue;
    if (index > 0) return rows.slice(0, index);
    if (bytes > budget.loneRowBytes) throw new ClientError(413, "A trace row exceeds the bounded page budget");
    return rows.slice(0, 1);
  }
  return rows;
}

export async function spans(
  env: Env,
  tenantId: string,
  params: {
    trace_id?: string | null;
    session_id?: string | null;
    harness?: string | null;
    tool_name?: string | null;
    tool_category?: string | null;
    turn_id?: string | null;
    name?: string | null;
    status?: string | null;
    kind?: string | null;
    since?: string | null;
    until?: string | null;
    limit?: string | null;
    offset?: string | null;
    order?: string | null;
  },
): Promise<SpanRow[]> {
  const limit = clampLimit(params.limit ?? null);
  const offset = clampOffset(params.offset);
  const conditions: string[] = ["tenant_id = ?"];
  const bindings: (string | number)[] = [tenantId];

  // Enforce index selectivity: a trace_id or session_id filter narrows to a
  // single trace/session, whereas status/tool_name/turn_id/harness/kind/name
  // match across the entire tenant. Prefixing lower-selectivity columns with
  // SQLite's unary `+` no-op keeps the planner on idx_spans_trace_start_key or
  // idx_spans_session_start_key.
  const hasTrace = Boolean(params.trace_id);
  const hasScope = hasTrace || Boolean(params.session_id);

  if (params.trace_id) {
    conditions.push("trace_id = ?");
    bindings.push(params.trace_id);
  }
  if (params.session_id) {
    conditions.push(`${hasTrace ? "+" : ""}session_id = ?`);
    bindings.push(params.session_id);
  }
  if (params.harness) {
    conditions.push(`${hasScope ? "+" : ""}harness = ?`);
    bindings.push(params.harness);
  }
  if (params.tool_name) {
    conditions.push(buildPatternFilter("tool_name", params.tool_name, bindings, hasScope));
  }
  if (params.tool_category) {
    conditions.push(buildToolCategoryFilter(params.tool_category));
  }
  if (params.turn_id) {
    conditions.push(`${hasScope ? "+" : ""}turn_id = ?`);
    bindings.push(params.turn_id);
  }
  if (params.name) {
    conditions.push(buildPatternFilter("name", params.name, bindings, hasScope));
  }
  const status = statusFilter(params.status);
  if (status !== null) {
    conditions.push(`${hasScope ? "+" : ""}status = ?`);
    bindings.push(status);
  }
  const kind = intFilter(params.kind);
  if (kind !== null) {
    conditions.push(`${hasScope ? "+" : ""}kind = ?`);
    bindings.push(kind);
  }
  const since = validateNanos("since", params.since);
  const until = validateNanos("until", params.until);
  if (since) {
    conditions.push(`${nanoKey("start_unix_nano")} >= ?`);
    bindings.push(nanoKeyLiteral(since));
  }
  if (until) {
    conditions.push(`${nanoKey("start_unix_nano")} <= ?`);
    bindings.push(nanoKeyLiteral(until));
  }

  const where = conditions.length > 0 ? `WHERE ${conditions.join(" AND ")}` : "";
  const direction = startOrder(params.order, START_DESC);

  const result = await env.DB.prepare(
    `SELECT ${projection("spans")} FROM spans ${where} ORDER BY ${nanoKey("start_unix_nano")} ${direction} LIMIT ? OFFSET ?`,
  )
    .bind(...bindings, limit, offset)
    .all<SpanRow>();
  return fitRows(result.results, LEGACY);
}

export interface MetadataSearchMatch {
  trace_id: string;
  session_id: string | null;
  turn_id: string | null;
  span_id: string;
  harness: string | null;
  name: string;
  tool_name: string | null;
  tool_category: string | null;
  status: string;
  status_code: number;
  cwd: string | null;
  start_iso: string | null;
  snippet: string;
}

export interface MetadataSearchResponse {
  indexed: boolean;
  scope: "span_metadata_only";
  source: "collector_metadata";
  query: string;
  match_count: number;
  matches: MetadataSearchMatch[];
}

const TELEMETRY_PLUMBING_NAMES = [
  "PreInvocation",
  "PostInvocation",
  "PostToolBatch",
  "model_request",
  "MessageDisplay",
  "CwdChanged",
  "Notification",
] as const;

const PUBLIC_META_ATTR_KEYS = [
  "gently.model",
  "gently.error_type",
  "gently.mcp_server",
  "gently.agent_type",
  "gently.agent_id",
  "gently.event",
  "gently.termination_reason",
  "gently.settled_by",
  "gently.source",
  "gently.trigger",
  "gently.permission_mode",
  "gently.effort",
  "gently.turn_trigger",
] as const;

const PUBLIC_META_REASON_ENUMS = [
  "clear",
  "logout",
  "prompt_input_exit",
  "bypass_permissions_disabled",
  "other",
  "exit",
  "shutdown",
] as const;

const PUBLIC_META_ATTR_SET = new Set<string>(PUBLIC_META_ATTR_KEYS);
const PUBLIC_META_REASON_SET = new Set<string>(PUBLIC_META_REASON_ENUMS);

function statusLabel(code: number): string {
  if (code === 1) return "ok";
  if (code === 2) return "error";
  return "unset";
}

function toolCategoryOf(toolName: string | null): string | null {
  if (!toolName) return null;
  const lower = toolName.toLowerCase();
  if (lower.startsWith("mcp_") || lower === "call_mcp_tool") return "mcp";
  for (const [category, names] of Object.entries(TOOL_CATEGORIES)) {
    if (names.some(n => n.toLowerCase() === lower)) return category;
  }
  return "other";
}

function formatIsoUtc(nanos: string): string | null {
  if (!/^[0-9]{1,20}$/.test(nanos)) return null;
  const ms = Number(BigInt(nanos) / 1_000_000n);
  if (!Number.isFinite(ms)) return null;
  const d = new Date(ms);
  return Number.isNaN(d.getTime()) ? null : d.toISOString();
}

function parseJsonKv(raw: string | null): Array<{ key: string; value?: { stringValue?: string } }> {
  if (!raw) return [];
  try {
    const parsed = JSON.parse(raw);
    return Array.isArray(parsed) ? parsed : [];
  } catch {
    return [];
  }
}

function formatMetadataSnippet(row: SpanRow, cwd: string | null): string {
  const parts: string[] = [];
  const push = (v: string | null | undefined) => {
    if (v && v.length > 0) parts.push(v);
  };
  push(row.name);
  if (row.tool_name) {
    push(row.tool_name);
    push(toolCategoryOf(row.tool_name));
  }
  push(cwd);
  push(row.harness);
  push(row.session_id);
  push(row.turn_id);
  push(statusLabel(row.status));
  for (const item of parseJsonKv(row.attrs_json)) {
    const key = item?.key;
    const val = item?.value?.stringValue;
    if (!key || !val) continue;
    if (PUBLIC_META_ATTR_SET.has(key) || (key === "gently.reason" && PUBLIC_META_REASON_SET.has(val))) {
      parts.push(val);
    }
  }
  const joined = parts.join(" ");
  return joined.length > 240 ? `${joined.slice(0, 239)}\u2026` : joined;
}

function extractCwd(resourceJson: string | null): string | null {
  for (const item of parseJsonKv(resourceJson)) {
    if (item?.key === "gently.cwd" && typeof item?.value?.stringValue === "string" && item.value.stringValue.length > 0) {
      return item.value.stringValue;
    }
  }
  return null;
}

export async function searchMetadata(
  env: Env,
  tenantId: string,
  params: {
    query?: string | null;
    trace_id?: string | null;
    turn_id?: string | null;
    session_id?: string | null;
    harness?: string | null;
    cwd?: string | null;
    tool_name?: string | null;
    tool_category?: string | null;
    name?: string | null;
    status?: string | null;
    kind?: string | null;
    since?: string | null;
    until?: string | null;
    include_hooks?: string | null;
    limit?: string | null;
    offset?: string | null;
    order?: string | null;
  },
): Promise<MetadataSearchResponse> {
  const rawQuery = (params.query ?? "").trim();
  if (!rawQuery || rawQuery.length > MAX_FILTER_LEN) {
    throw new ClientError(400, "Invalid search query");
  }
  const rawTerms = asciiLower(rawQuery).split(/\s+/).filter(Boolean);
  const terms = [...new Set(rawTerms)].slice(0, 8);
  const includeHooks = boolFilter("include_hooks", params.include_hooks) === true;
  const limit = Math.min(clampLimit(params.limit ?? null, 20), 100);
  const offset = clampOffset(params.offset);

  const ctes: string[] = [];
  const bindings: (string | number)[] = [];
  const bind = (val: string | number): string => {
    bindings.push(val);
    return `?${bindings.length}`;
  };
  const renumber = (expr: string, vals: (string | number)[]): string => {
    let i = 0;
    return expr.replace(/\?/g, () => bind(vals[i++]));
  };
  const tenantParam = bind(tenantId);
  const conditions: string[] = [`spans.tenant_id = ${tenantParam}`];

  if (!includeHooks) {
    const plumbing = TELEMETRY_PLUMBING_NAMES.map(n => `'${n}'`).join(", ");
    conditions.push(`spans.name NOT LIKE 'hook:%' AND spans.name NOT IN (${plumbing})`);
  }
  const hasTrace = Boolean(params.trace_id);
  const hasScope = hasTrace || Boolean(params.session_id);
  if (params.trace_id) {
    conditions.push(`spans.trace_id = ${bind(params.trace_id)}`);
  }
  if (params.turn_id) {
    conditions.push(`${hasScope ? "+" : ""}spans.turn_id = ${bind(params.turn_id)}`);
  }
  if (params.session_id) {
    conditions.push(`${hasTrace ? "+" : ""}spans.session_id = ${bind(params.session_id)}`);
  }
  if (params.harness) {
    conditions.push(`${hasScope ? "+" : ""}spans.harness = ${bind(params.harness)}`);
  }
  if (params.tool_name) {
    const sub: (string | number)[] = [];
    const expr = buildPatternFilter("tool_name", params.tool_name, sub, hasScope).replace(/\btool_name\b/g, "spans.tool_name");
    conditions.push(renumber(expr, sub));
  }
  if (params.tool_category) {
    conditions.push(buildToolCategoryFilter(params.tool_category).replace(/\btool_name\b/g, "spans.tool_name"));
  }
  if (params.name) {
    const sub: (string | number)[] = [];
    const expr = buildPatternFilter("name", params.name, sub, hasScope).replace(/\bname\b/g, "spans.name");
    conditions.push(renumber(expr, sub));
  }
  const normalizedStatus = statusFilter(params.status);
  if (normalizedStatus !== null) {
    conditions.push(`${hasScope ? "+" : ""}spans.status = ${bind(normalizedStatus)}`);
  }
  const kind = intFilter(params.kind);
  if (kind !== null) {
    conditions.push(`${hasScope ? "+" : ""}spans.kind = ${bind(kind)}`);
  }
  const since = validateNanos("since", params.since);
  const until = validateNanos("until", params.until);
  if (since) {
    conditions.push(`${nanoKey("spans.start_unix_nano")} >= ${bind(nanoKeyLiteral(since))}`);
  }
  if (until) {
    conditions.push(`${nanoKey("spans.start_unix_nano")} <= ${bind(nanoKeyLiteral(until))}`);
  }
  if (params.cwd) {
    if (params.cwd.length > MAX_FILTER_LEN) throw new ClientError(400, "Invalid cwd");
    const cwdLower = asciiLower(params.cwd);
    const cwdParam = bind(cwdLower);
    const cwdRawPre = needsRawJsonEscape(cwdLower) ? "" : `AND INSTR(LOWER(resource_json), ${cwdParam}) > 0`;
    const cwdSpanPre = needsRawJsonEscape(cwdLower) ? "" : `AND INSTR(LOWER(spans.resource_json), ${cwdParam}) > 0`;
    ctes.push(`matched_resources AS MATERIALIZED (
      SELECT id, device_id
      FROM span_resources
      WHERE tenant_id = ${tenantParam}
        ${cwdRawPre}
        AND EXISTS (
          SELECT 1 FROM json_each(resource_json) a
          WHERE json_extract(a.value, '$.key') = 'gently.cwd'
            AND INSTR(LOWER(COALESCE(json_extract(a.value, '$.value.stringValue'), '')), ${cwdParam}) > 0
        )
    )`);
    conditions.push(`(
      (spans.resource_id IS NOT NULL AND EXISTS (
        SELECT 1 FROM matched_resources mr
        WHERE mr.id = spans.resource_id AND mr.device_id = spans.source_device_id
      ))
      OR (spans.resource_json IS NOT NULL
          ${cwdSpanPre}
          AND EXISTS (
            SELECT 1 FROM json_each(spans.resource_json) a
            WHERE json_extract(a.value, '$.key') = 'gently.cwd'
              AND INSTR(LOWER(COALESCE(json_extract(a.value, '$.value.stringValue'), '')), ${cwdParam}) > 0
          ))
    )`);
  }

  const publicKeySql = PUBLIC_META_ATTR_KEYS.map(k => `'${k}'`).join(", ");
  const reasonEnumSql = PUBLIC_META_REASON_ENUMS.map(v => `'${v}'`).join(", ");
  const direction = startOrder(params.order, START_DESC);

  for (let termIdx = 0; termIdx < terms.length; termIdx++) {
    const term = terms[termIdx];
    const termParam = bind(term);
    const rawPre = (col: string) =>
      needsRawJsonEscape(term) ? "" : `AND INSTR(LOWER(${col}), ${termParam}) > 0`;
    ctes.push(`term_res_${termIdx} AS MATERIALIZED (
      SELECT id, device_id
      FROM span_resources
      WHERE tenant_id = ${tenantParam}
        ${rawPre("resource_json")}
        AND EXISTS (
          SELECT 1 FROM json_each(resource_json) a
          WHERE json_extract(a.value, '$.key') = 'gently.cwd'
            AND INSTR(LOWER(COALESCE(json_extract(a.value, '$.value.stringValue'), '')), ${termParam}) > 0
        )
    )`);
    const colHaystack = "LOWER(spans.name || ' ' || COALESCE(spans.tool_name, '') || ' ' || COALESCE(spans.harness, '') || ' ' || COALESCE(spans.session_id, '') || ' ' || spans.trace_id || ' ' || COALESCE(spans.turn_id, '') || ' ' || CASE spans.status WHEN 1 THEN 'ok' WHEN 2 THEN 'error' ELSE 'unset' END)";
    const attrPreFilter = needsRawJsonEscape(term)
      ? ""
      : `INSTR(LOWER(COALESCE(spans.attrs_json, '')), ${termParam}) > 0 AND `;
    const termBranches: string[] = [
      `INSTR(${colHaystack}, ${termParam}) > 0`,
      `(spans.resource_id IS NOT NULL AND EXISTS (
        SELECT 1 FROM term_res_${termIdx} tr
        WHERE tr.id = spans.resource_id AND tr.device_id = spans.source_device_id
      ))`,
      `(spans.resource_json IS NOT NULL
        ${rawPre("spans.resource_json")}
        AND EXISTS (
          SELECT 1 FROM json_each(spans.resource_json) a
          WHERE json_extract(a.value, '$.key') = 'gently.cwd'
            AND INSTR(LOWER(COALESCE(json_extract(a.value, '$.value.stringValue'), '')), ${termParam}) > 0
        ))`,
      `(${attrPreFilter}EXISTS (
        SELECT 1 FROM json_each(spans.attrs_json) a
        WHERE (
          json_extract(a.value, '$.key') IN (${publicKeySql})
          OR (json_extract(a.value, '$.key') = 'gently.reason'
              AND json_extract(a.value, '$.value.stringValue') IN (${reasonEnumSql}))
        )
        AND INSTR(LOWER(COALESCE(json_extract(a.value, '$.value.stringValue'), '')), ${termParam}) > 0
      ))`,
    ];

    for (const [category, names] of Object.entries(TOOL_CATEGORIES)) {
      if (!category.includes(term)) continue;
      if (category === "mcp") {
        termBranches.push("(LOWER(spans.tool_name) LIKE 'mcp\\_%' ESCAPE '\\' OR LOWER(spans.tool_name) = 'call_mcp_tool')");
      } else {
        const lits = names.map(n => `'${n.toLowerCase()}'`).join(", ");
        termBranches.push(`LOWER(COALESCE(spans.tool_name, '')) IN (${lits})`);
      }
    }
    conditions.push(`(${termBranches.join(" OR ")})`);
  }

  const limitParam = bind(limit);
  const offsetParam = bind(offset);
  ctes.push(`matched_page AS MATERIALIZED (
    SELECT spans.span_id, spans.start_unix_nano
    FROM spans
    WHERE ${conditions.join(" AND ")}
    ORDER BY ${nanoKey("spans.start_unix_nano")} ${direction}
    LIMIT ${limitParam} OFFSET ${offsetParam}
  )`);
  const sql = `WITH ${ctes.join(",\n")}
    SELECT ${projection("s")}
    FROM matched_page mp
    JOIN spans s ON s.tenant_id = ${tenantParam} AND s.span_id = mp.span_id
    ORDER BY ${nanoKey("mp.start_unix_nano")} ${direction}`;
  const result = await env.DB.prepare(sql)
    .bind(...bindings)
    .all<SpanRow>();

  const matches: MetadataSearchMatch[] = result.results.map(row => {
    const cwd = extractCwd(row.resource_json);
    return {
      trace_id: row.trace_id,
      session_id: row.session_id,
      turn_id: row.turn_id,
      span_id: row.span_id,
      harness: row.harness,
      name: row.name,
      tool_name: row.tool_name,
      tool_category: toolCategoryOf(row.tool_name),
      status: statusLabel(row.status),
      status_code: row.status,
      cwd,
      start_iso: formatIsoUtc(row.start_unix_nano),
      snippet: formatMetadataSnippet(row, cwd),
    };
  });

  return {
    indexed: true,
    scope: "span_metadata_only",
    source: "collector_metadata",
    query: rawQuery,
    match_count: matches.length,
    matches,
  };
}

export interface ToolStat {
  tool_name: string;
  span_count: number;
  error_count: number;
  avg_duration_ms: number | null;
  // p50/p95 not available in SQLite; see follow-up for approximation
}

export async function stats(
  env: Env,
  tenantId: string,
  params: { trace_id?: string | null; turn_id?: string | null } = {},
): Promise<ToolStat[]> {
  const scoped = Boolean(params.trace_id || params.turn_id);
  const toolFilter = scoped ? TOOL_EXECUTION.replace("tool_name IS NOT NULL", "+tool_name IS NOT NULL") : TOOL_EXECUTION;
  const conditions: string[] = ["tenant_id = ?", `(${toolFilter})`];
  const bindings: string[] = [tenantId];
  if (params.trace_id) {
    requireTraceId(params.trace_id);
    conditions.push("trace_id = ?");
    bindings.push(params.trace_id);
  }
  if (params.turn_id) {
    conditions.push("turn_id = ?");
    bindings.push(params.turn_id);
  }
  const result = await env.DB.prepare(
    `SELECT
       tool_name,
       COUNT(*) AS span_count,
       SUM(status = 2) AS error_count,
       AVG(
         CASE
           WHEN end_unix_nano IS NOT NULL AND NOT (
             attrs_json LIKE '%gently.tool_state%' AND attrs_json LIKE '%open%' AND EXISTS (
               SELECT 1 FROM json_each(attrs_json) a
               WHERE json_extract(a.value, '$.key') = 'gently.tool_state'
                 AND json_extract(a.value, '$.value.stringValue') = 'open'
             ) AND NOT EXISTS (
               SELECT 1 FROM json_each(attrs_json) a
               WHERE (json_extract(a.value, '$.key') = 'gently.tool_state'
                 AND json_extract(a.value, '$.value.stringValue') = 'closed')
                 OR (json_extract(a.value, '$.key') = 'gently.event'
                   AND json_extract(a.value, '$.value.stringValue') IN ('PostToolUse', 'PostToolUseFailure'))
             )
           )
           THEN (CAST(end_unix_nano AS REAL) - CAST(start_unix_nano AS REAL)) / 1e6
           ELSE NULL
         END
       ) AS avg_duration_ms
     FROM spans
     WHERE ${conditions.join(" AND ")}
     GROUP BY ${scoped ? "+tool_name" : "tool_name"}
     ORDER BY span_count DESC`,
  ).bind(...bindings).all<ToolStat>();
  return result.results;
}
