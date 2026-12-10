import { flatten } from "./otlp.js";
import { insertSpans, traces, trace, tracePage, turns, spans, stats, searchMetadata } from "./d1.js";
import type { Env } from "./d1.js";
import { authenticate, ID_PATTERN } from "./auth.js";
import { ClientError, jsonResponse, readJson, storageLimitResponse } from "./http.js";
import { insertRawObject, rawObject, validateRawObject } from "./raw-values.js";
import { usage } from "./usage.js";

export type { Env };

async function limited(binding: RateLimit | undefined, key: string): Promise<Response | null> {
  if (!binding) return null;
  try {
    if ((await binding.limit({ key })).success) return null;
    const response = jsonResponse({ error: "Rate limit exceeded; retry later" }, 429);
    response.headers.set("Retry-After", "60");
    return response;
  } catch { return jsonResponse({ error: "Admission service unavailable" }, 503); }
}

function secureTransport(url: URL): boolean {
  return url.protocol === "https:" || (url.protocol === "http:" &&
    ["localhost", "127.0.0.1", "[::1]"].includes(url.hostname));
}

export default {
  async fetch(req: Request, env: Env): Promise<Response> {
    try {
      const url = new URL(req.url);
      // Do not authenticate, read a body, or redirect bearer credentials on HTTP.
      if (!secureTransport(url)) return jsonResponse({ error: "HTTPS is required" }, 403);
      if (env.REQUIRE_RATE_LIMITS === "true" && (!env.AUTH_RATE_LIMITER || !env.INGEST_RATE_LIMITER || !env.READ_RATE_LIMITER))
        return jsonResponse({ error: "Admission service unavailable" }, 503);
      const principal = await authenticate(req, env.GENTLY_HOSTS, env.REQUIRE_CREDENTIAL_EXPIRY === "true");
      if (!principal) {
        // Invalid credentials share an IP bucket; valid traffic bypasses this
        // bucket so an attacker behind the same NAT cannot block authentication.
        const denied = await limited(env.AUTH_RATE_LIMITER, `invalid:${req.headers.get("CF-Connecting-IP") ?? "unknown"}`);
        return denied ?? jsonResponse({ error: "Unauthorized" }, 401);
      }
      const pathname = url.pathname;
      const requestedTenant = url.searchParams.get("tenant_id");
      if (!requestedTenant || !ID_PATTERN.test(requestedTenant) || url.searchParams.getAll("tenant_id").length !== 1) {
        throw new ClientError(400, "A valid tenant_id is required");
      }
      if (requestedTenant !== principal.tenant_id) throw new ClientError(403, "Forbidden");
      const tenantId = principal.tenant_id;
      const requireCapability = (capability: "ingest" | "read") => {
        if (!principal.capabilities.includes(capability)) throw new ClientError(403, "Forbidden");
      };
      const ingestRoute = req.method === "POST" && ["/v1/traces", "/v1/raw-values"].includes(pathname);
      const readRoute = req.method === "GET" && (pathname === "/v1/query" || pathname.startsWith("/v1/raw-values/"));
      if (ingestRoute) requireCapability("ingest");
      if (readRoute) requireCapability("read");
      // A writer must not exhaust a reader's bucket with forbidden read probes,
      // nor a reader exhaust ingestion by submitting forbidden writes.
      const admission = await limited(ingestRoute || !principal.capabilities.includes("read") ? env.INGEST_RATE_LIMITER : env.READ_RATE_LIMITER,
        `${principal.tenant_id}:${principal.device_id}`);
      if (admission) return admission;

      if (req.method === "POST" && pathname === "/v1/raw-values") {
        requireCapability("ingest");
        const object = validateRawObject(await readJson(req), principal);
        await insertRawObject(env, object);
        return jsonResponse({ raw_ref: object.context.raw_ref });
      }
      if (req.method === "GET" && pathname.startsWith("/v1/raw-values/")) {
        requireCapability("read");
        const object = await rawObject(env, tenantId, pathname.slice("/v1/raw-values/".length));
        return object ? jsonResponse(object) : jsonResponse({ error: "Not found" }, 404);
      }

      if (req.method === "POST" && pathname === "/v1/traces") {
        requireCapability("ingest");
        const body = await readJson(req);
        const rows = flatten(body as Parameters<typeof flatten>[0], principal);
        await insertSpans(env, tenantId, principal.device_id, rows);
        // Log the negotiated wire protocol (HTTP/3 when QUIC is used) so the
        // transport can be confirmed end-to-end via `wrangler tail`. Also echoed
        // in the response for direct probes.
        const httpProtocol = req.cf?.httpProtocol ?? "unknown";
        console.log(JSON.stringify({ ev: "ingest", httpProtocol, spans: rows.length }));
        return jsonResponse({ partialSuccess: {}, httpProtocol });
      }

      // Lightweight probe: returns the negotiated protocol for this request.
      if (req.method === "GET" && pathname === "/v1/whoami") {
        return jsonResponse({ httpProtocol: req.cf?.httpProtocol ?? "unknown" });
      }

      if (req.method === "GET" && pathname === "/v1/query") {
        requireCapability("read");
        const op = url.searchParams.get("op");

        if (op === "traces") {
          const result = await traces(env, tenantId, {
            limit: url.searchParams.get("limit"),
            offset: url.searchParams.get("offset"),
            harness: url.searchParams.get("harness"),
            session_id: url.searchParams.get("session_id"),
            device_id: url.searchParams.get("device_id"),
            cwd: url.searchParams.get("cwd"),
            model: url.searchParams.get("model"),
            has_errors: url.searchParams.get("has_errors"),
            min_turns: url.searchParams.get("min_turns"),
            since: url.searchParams.get("since"),
            until: url.searchParams.get("until"),
            order: url.searchParams.get("order"),
          });
          return jsonResponse(result);
        }

        if (op === "trace") {
          const trace_id = url.searchParams.get("trace_id") ?? "";
          const page = url.searchParams.get("page");
          const turn_id = url.searchParams.get("turn_id");
          if (page !== null && page !== "1") throw new ClientError(400, "Invalid page mode");
          // A turn is read as bounded pages only; the unpaged form stays what
          // legacy callers already get: the whole trace or 413.
          if (page === null && turn_id !== null) throw new ClientError(400, "turn_id requires page=1");
          const result = page === "1"
            ? await tracePage(env, tenantId, trace_id, url.searchParams.get("cursor"), url.searchParams.get("limit"), turn_id)
            : await trace(env, tenantId, trace_id);
          return jsonResponse(result);
        }

        if (op === "turns") {
          const result = await turns(env, tenantId, {
            trace_id: url.searchParams.get("trace_id"),
            since: url.searchParams.get("since"),
            until: url.searchParams.get("until"),
            limit: url.searchParams.get("limit"),
            order: url.searchParams.get("order"),
          });
          return jsonResponse(result);
        }

        if (op === "spans") {
          const result = await spans(env, tenantId, {
            trace_id: url.searchParams.get("trace_id"),
            session_id: url.searchParams.get("session_id"),
            harness: url.searchParams.get("harness"),
            tool_name: url.searchParams.get("tool_name"),
            tool_category: url.searchParams.get("tool_category"),
            turn_id: url.searchParams.get("turn_id"),
            name: url.searchParams.get("name"),
            status: url.searchParams.get("status"),
            kind: url.searchParams.get("kind"),
            since: url.searchParams.get("since"),
            until: url.searchParams.get("until"),
            limit: url.searchParams.get("limit"),
            offset: url.searchParams.get("offset"),
            order: url.searchParams.get("order"),
          });
          return jsonResponse(result);
        }

        if (op === "search_metadata") {
          const result = await searchMetadata(env, tenantId, {
            query: url.searchParams.get("query"),
            trace_id: url.searchParams.get("trace_id"),
            turn_id: url.searchParams.get("turn_id"),
            session_id: url.searchParams.get("session_id"),
            harness: url.searchParams.get("harness"),
            cwd: url.searchParams.get("cwd"),
            tool_name: url.searchParams.get("tool_name"),
            tool_category: url.searchParams.get("tool_category"),
            name: url.searchParams.get("name"),
            status: url.searchParams.get("status"),
            kind: url.searchParams.get("kind"),
            since: url.searchParams.get("since"),
            until: url.searchParams.get("until"),
            include_hooks: url.searchParams.get("include_hooks"),
            limit: url.searchParams.get("limit"),
            offset: url.searchParams.get("offset"),
            order: url.searchParams.get("order"),
          });
          return jsonResponse(result);
        }

        if (op === "stats") {
          const result = await stats(env, tenantId, {
            trace_id: url.searchParams.get("trace_id"),
            turn_id: url.searchParams.get("turn_id"),
          });
          return jsonResponse(result);
        }

        if (op === "usage") {
          const param = (name: string) => url.searchParams.get(name);
          const result = await usage(env, tenantId, {
            group_by: param("group_by"), since: param("since"), until: param("until"),
            harness: param("harness"), session_id: param("session_id"), trace_id: param("trace_id"),
            turn_id: param("turn_id"), model: param("model"), agent: param("agent"), cwd: param("cwd"),
            order: param("order"), limit: param("limit"),
          });
          return jsonResponse(result);
        }

        return jsonResponse({ error: "Not found" }, 404);
      }

      return jsonResponse({ error: "Not found" }, 404);
    } catch (error) {
      if (error instanceof ClientError) return jsonResponse({ error: error.message }, error.status);
      // The response stays generic. Workers Logs are off in production (URLs
      // carry IDs), so this line reaches only an operator's `wrangler tail`.
      const detail = error instanceof Error ? `${error.name}: ${error.message}` : "non-Error thrown";
      console.error(JSON.stringify({ ev: "error", detail: detail.slice(0, 300) }));
      return storageLimitResponse(error) ?? jsonResponse({ error: "Internal server error" }, 500);
    }
  },
};
