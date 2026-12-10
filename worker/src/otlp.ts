import { ClientError } from "./http.js";
import type { Principal } from "./auth.js";

// OTLP/JSON types and span flattening.
// uint64 fields (traceId, spanId, parentSpanId, *UnixNano) are kept as strings
// throughout - never Number() them (JS precision loss on uint64).

export interface Row {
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
  attrs_json: string;
  resource_json: string;
  ingested_unix_nano: string;
}

interface OtlpKeyValue {
  key: string;
  value: { stringValue?: string; intValue?: string | number };
}

interface OtlpStatus {
  code?: number;
}

interface OtlpSpan {
  traceId: string;
  spanId: string;
  parentSpanId?: string;
  name: string;
  kind?: number;
  startTimeUnixNano: string;
  endTimeUnixNano?: string;
  attributes?: OtlpKeyValue[];
  status?: OtlpStatus;
}

interface OtlpScopeSpans {
  spans?: OtlpSpan[];
}

interface OtlpResource {
  attributes?: OtlpKeyValue[];
}

interface OtlpResourceSpans {
  resource?: OtlpResource;
  scopeSpans?: OtlpScopeSpans[];
}

interface OtlpRequest {
  resourceSpans?: OtlpResourceSpans[];
}

function attrString(attrs: OtlpKeyValue[] | undefined, key: string): string | null {
  if (!attrs) return null;
  for (const kv of attrs) {
    if (kv.key === key) {
      const sv = kv.value.stringValue;
      return typeof sv === "string" ? sv : null;
    }
  }
  return null;
}

const nonEmpty = (s: string | null) => (s === null || s === "" ? null : s);

const RAW_FIELDS = new Set([
  "prompt", "user", "user_prompt", "lastuserinput", "last_user_input", "assistant", "assistant_message", "assistantmessage", "last_assistant_message", "lastassistantmessage",
  "tool_input", "tool_response", "input", "output", "tool_output", "tool_result", "tool_error", "response", "result", "raw", "delta", "file_path", "toolcall",
  "session_title", "command_name",
  "compact_instructions", "compact_summary", "custom_instructions", "tool_calls", "error", "error_details", "hook_payload", "message.delta", "instruction_file",
]);

const SAFE_REASONS = new Set(["clear", "logout", "prompt_input_exit", "bypass_permissions_disabled", "other", "exit", "shutdown"]);
// At most 32 upserts, one resource insert and two ownership reads fit the Free
// plan's 50-query budget.
const MAX_INGEST_SPANS = 32;
const MAX_USAGE_TOKEN_COUNT = 1_000_000_000_000;
const SIGNED_DIGITS_RE = /^(?:0|-?[1-9][0-9]*)$/;

function validStartNanos(value: unknown): value is string {
  return typeof value === "string" && value.length >= 1 && value.length <= 128 && SIGNED_DIGITS_RE.test(value);
}

function validEndNanos(value: unknown): value is string {
  return typeof value === "string" && value.length >= 1 && SIGNED_DIGITS_RE.test(value);
}

function unprefixKey(key: string): string {
  let unprefixed = key.toLowerCase();
  while (unprefixed.startsWith("gently.") || unprefixed.startsWith("hook.")) {
    unprefixed = unprefixed.startsWith("gently.")
      ? unprefixed.slice("gently.".length)
      : unprefixed.slice("hook.".length);
  }
  return unprefixed;
}

function forbiddenRawKey(key: string): boolean {
  const lower = key.toLowerCase();
  if (lower.endsWith(".sha256")) return true;
  return RAW_FIELDS.has(unprefixKey(lower));
}

function validSpanIdString(value: unknown, maxLen = 256): value is string {
  return typeof value === "string" && value.length >= 1 && value.length <= maxLen && !/[\x00-\x1f\x7f-\x9f]/.test(value);
}

function validateAttrsArray(attrs: unknown, context: string): OtlpKeyValue[] {
  if (attrs === undefined) return [];
  if (!Array.isArray(attrs)) throw new ClientError(400, `Invalid ${context} attributes`);
  for (const kv of attrs) {
    if (!kv || typeof kv !== "object" || Array.isArray(kv) || typeof (kv as OtlpKeyValue).key !== "string" ||
        !(kv as OtlpKeyValue).value || typeof (kv as OtlpKeyValue).value !== "object" || Array.isArray((kv as OtlpKeyValue).value)) {
      throw new ClientError(400, `Invalid ${context} attribute entry`);
    }
    const { key, value } = kv as OtlpKeyValue;
    const valueRecord = value as Record<string, unknown>;
    if ("stringValue" in valueRecord && valueRecord.stringValue !== undefined && typeof valueRecord.stringValue !== "string") {
      throw new ClientError(400, `Invalid ${context} attribute stringValue`);
    }
    if (key.startsWith("gently.usage.") && key.endsWith("_tokens")) {
      const keys = Object.keys(valueRecord);
      const rawStr = valueRecord.stringValue;
      const parsed =
        keys.length === 1 && keys[0] === "stringValue" && typeof rawStr === "string" && /^[0-9]{1,15}$/.test(rawStr)
          ? Number(rawStr)
          : NaN;
      if (!Number.isSafeInteger(parsed) || parsed < 0 || parsed > MAX_USAGE_TOKEN_COUNT) {
        throw new ClientError(400, "Invalid usage token count");
      }
    }
  }
  return attrs as OtlpKeyValue[];
}

/** Guard against accidentally uploading the raw aliases captured by Gently.
 * This cannot classify arbitrary text: exported metadata remains visible to the collector.
 */
function validateMetadata(req: OtlpRequest): void {
  if (!req || typeof req !== "object" || Array.isArray(req) ||
      Object.keys(req).some(key => key !== "resourceSpans") ||
      (req.resourceSpans !== undefined && !Array.isArray(req.resourceSpans))) {
    throw new ClientError(400, "Invalid metadata envelope");
  }
  const visit = (value: unknown, depth: number): void => {
    if (depth > 64) throw new ClientError(400, "Invalid metadata envelope");
    if (Array.isArray(value)) {
      for (const child of value) visit(child, depth + 1);
    } else if (value && typeof value === "object") {
      const entries = Object.entries(value);
      const attrKeyEntry = entries.find(([k]) => k.toLowerCase() === "key");
      const attrValEntry = entries.find(([k]) => k.toLowerCase() === "value");
      if (attrKeyEntry && typeof attrKeyEntry[1] === "string" && unprefixKey(attrKeyEntry[1]) === "reason") {
        const rawVal = attrValEntry?.[1];
        const valObj =
          rawVal && typeof rawVal === "object" && !Array.isArray(rawVal)
            ? (rawVal as Record<string, unknown>)
            : null;
        const valKeys = valObj ? Object.keys(valObj) : [];
        const reason = valObj?.stringValue;
        if (valKeys.length !== 1 || valKeys[0] !== "stringValue" || typeof reason !== "string" || !SAFE_REASONS.has(reason)) {
          throw new ClientError(400, "Raw content cannot be uploaded as metadata");
        }
      }
      for (const [key, child] of entries) {
        if (unprefixKey(key) === "reason" && (typeof child !== "string" || !SAFE_REASONS.has(child))) {
          throw new ClientError(400, "Raw content cannot be uploaded as metadata");
        }
        if (forbiddenRawKey(key) || (key.toLowerCase() === "key" && typeof child === "string" && forbiddenRawKey(child))) {
          throw new ClientError(400, "Raw content cannot be uploaded as metadata");
        }
        visit(child, depth + 1);
      }
    }
  };
  visit(req, 0);
}

function verifyHostClaims(attrs: OtlpKeyValue[], principal: Principal): void {
  for (const [key, expected] of [["gently.tenant_id", principal.tenant_id], ["gently.device_id", principal.device_id]]) {
    const claims = attrs.filter(attribute => attribute.key === key);
    if (claims.length > 1 || (claims.length === 1 && claims[0].value?.stringValue !== expected)) {
      throw new ClientError(403, "Capture host claim differs from authenticated device");
    }
  }
}

export function flatten(req: OtlpRequest, principal: Principal): Row[] {
  validateMetadata(req);
  const rows: Row[] = [];
  const ingested_unix_nano = String(Date.now() * 1_000_000);

  for (const rs of req.resourceSpans ?? []) {
    if (!rs || typeof rs !== "object" || Array.isArray(rs)) throw new ClientError(400, "Invalid resourceSpans entry");
    if (rs.resource !== undefined && (!rs.resource || typeof rs.resource !== "object" || Array.isArray(rs.resource))) {
      throw new ClientError(400, "Invalid resource object");
    }
    if (rs.scopeSpans !== undefined && !Array.isArray(rs.scopeSpans)) {
      throw new ClientError(400, "Invalid scopeSpans array");
    }
    const resourceAttrs = validateAttrsArray(rs.resource?.attributes, "resource");
    verifyHostClaims(resourceAttrs, principal);
    const trustedResourceAttrs = [...resourceAttrs];
    for (const [key, value] of [["gently.tenant_id", principal.tenant_id], ["gently.device_id", principal.device_id]]) {
      if (!resourceAttrs.some(attribute => attribute.key === key)) trustedResourceAttrs.push({ key, value: { stringValue: value } });
    }
    const resource_json = JSON.stringify(trustedResourceAttrs);

    // session_id and harness are trace-scoped: they live on the OTLP resource,
    // not per span. Lift them once and apply to every span in this group.
    const resSessionId = attrString(resourceAttrs, "gently.session_id");
    const resHarness = attrString(resourceAttrs, "gently.harness");

    for (const ss of rs.scopeSpans ?? []) {
      if (!ss || typeof ss !== "object" || Array.isArray(ss)) throw new ClientError(400, "Invalid scopeSpans entry");
      if (ss.spans !== undefined && !Array.isArray(ss.spans)) throw new ClientError(400, "Invalid spans array");
      for (const span of ss.spans ?? []) {
        if (!span || typeof span !== "object" || Array.isArray(span)) throw new ClientError(400, "Invalid span object");
        if (rows.length >= MAX_INGEST_SPANS) {
          throw new ClientError(413, "Too many spans in metadata envelope");
        }
        if (!validSpanIdString(span.traceId) || !validSpanIdString(span.spanId)) {
          throw new ClientError(400, "Invalid span or trace ID");
        }
        if (span.parentSpanId !== undefined && span.parentSpanId !== null && !validSpanIdString(span.parentSpanId)) {
          throw new ClientError(400, "Invalid parentSpanId");
        }
        if (typeof span.name !== "string" || span.name.length === 0 || span.name.length > 512) {
          throw new ClientError(400, "Invalid span name");
        }
        if (!validStartNanos(span.startTimeUnixNano)) {
          throw new ClientError(400, "Invalid startTimeUnixNano");
        }
        if (span.endTimeUnixNano !== undefined && span.endTimeUnixNano !== null && !validEndNanos(span.endTimeUnixNano)) {
          throw new ClientError(400, "Invalid endTimeUnixNano");
        }
        if (span.kind !== undefined && (!Number.isSafeInteger(span.kind) || span.kind < 0 || span.kind > 10)) {
          throw new ClientError(400, "Invalid span kind");
        }
        if (span.status !== undefined) {
          if (!span.status || typeof span.status !== "object" || Array.isArray(span.status)) {
            throw new ClientError(400, "Invalid span status");
          }
          if (span.status.code !== undefined && (!Number.isSafeInteger(span.status.code) || span.status.code < 0 || span.status.code > 10)) {
            throw new ClientError(400, "Invalid span status code");
          }
        }
        const spanAttrs = validateAttrsArray(span.attributes, "span");
        verifyHostClaims(spanAttrs, principal);

        // Trace-scoped attrs come from the resource (with a span-level override
        // for robustness); tool_name/tool_use_id are genuinely per-span.
        const session_id = attrString(spanAttrs, "gently.session_id") ?? resSessionId;
        const harness = attrString(spanAttrs, "gently.harness") ?? resHarness;
        const tool_name = attrString(spanAttrs, "gently.tool_name");
        const tool_use_id = attrString(spanAttrs, "gently.tool_use_id");
        // Turn membership. gently.turn_id is the stamp the capture side writes
        // on every turn member; the rest are what older producers carried
        // (Claude tool/mark spans, hook receipts). An empty string is no id.
        const turn_id =
          nonEmpty(attrString(spanAttrs, "gently.turn_id")) ??
          nonEmpty(attrString(spanAttrs, "gently.prompt_id")) ??
          nonEmpty(attrString(spanAttrs, "gently.hook.prompt_id")) ??
          nonEmpty(attrString(spanAttrs, "gently.hook.turn_id"));
        if (turn_id !== null && turn_id.length > 256) {
          throw new ClientError(400, "Invalid turn_id");
        }

        // Remaining attributes (excluding lifted ones). The turn fallbacks are
        // documented receipt keys and stay in attrs_json.
        const gentlyKeys = new Set([
          "gently.session_id",
          "gently.harness",
          "gently.tool_name",
          "gently.tool_use_id",
          "gently.turn_id",
        ]);
        const remainingAttrs = spanAttrs.filter((kv) => !gentlyKeys.has(kv.key));
        const attrs_json = JSON.stringify(remainingAttrs);

        rows.push({
          span_id: span.spanId,
          trace_id: span.traceId,
          parent_span_id: span.parentSpanId ?? null,
          name: span.name,
          kind: span.kind ?? 0,
          // Keep as string - never Number()
          start_unix_nano: span.startTimeUnixNano,
          end_unix_nano: span.endTimeUnixNano ?? null,
          status: span.status?.code ?? 0,
          session_id,
          harness,
          tool_name,
          tool_use_id,
          turn_id,
          attrs_json,
          resource_json,
          ingested_unix_nano,
        });
      }
    }
  }

  return rows;
}
