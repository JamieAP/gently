/** Runtime admission only. Raw decryption keys never belong in Worker bindings. */
export type Capability = "ingest" | "read";
export interface Principal {
  tenant_id: string;
  device_id: string;
  capabilities: Capability[];
}
interface Host extends Principal { token: string; expires_unix_secs?: number }
interface CompiledHost extends Principal { tokenDigest: Uint8Array; expires_unix_secs?: number }

export const ID_PATTERN = /^[A-Za-z0-9_-]{1,64}$/;
const MIN_TOKEN_LEN = 12;
const MAX_TOKEN_LEN = 4096;
const MAX_HOST_CACHE_ENTRIES = 16;
const encoder = new TextEncoder();
const hostCache = new Map<string, CompiledHost[] | null>();

async function sha256Bytes(text: string): Promise<Uint8Array> {
  const digest = await crypto.subtle.digest("SHA-256", encoder.encode(text));
  return new Uint8Array(digest);
}

async function configuredHosts(configuration: string): Promise<CompiledHost[] | null> {
  if (hostCache.has(configuration)) {
    return hostCache.get(configuration) ?? null;
  }
  let compiled: CompiledHost[] | null = null;
  try {
    const value: unknown = JSON.parse(configuration);
    if (Array.isArray(value) && value.length > 0) {
      const tokens = new Set<string>();
      const validHosts: Host[] = [];
      let ok = true;
      for (const entry of value) {
        if (!entry || typeof entry !== "object" || Array.isArray(entry)) { ok = false; break; }
        if (Object.keys(entry).some(key => !["token", "tenant_id", "device_id", "capabilities", "expires_unix_secs"].includes(key))) { ok = false; break; }
        if (entry.expires_unix_secs !== undefined && (!Number.isSafeInteger(entry.expires_unix_secs) || entry.expires_unix_secs <= 0)) { ok = false; break; }
        if (typeof entry.token !== "string" || entry.token.length < MIN_TOKEN_LEN || entry.token.length > MAX_TOKEN_LEN || tokens.has(entry.token)) { ok = false; break; }
        if (typeof entry.tenant_id !== "string" || !ID_PATTERN.test(entry.tenant_id)) { ok = false; break; }
        if (typeof entry.device_id !== "string" || !ID_PATTERN.test(entry.device_id)) { ok = false; break; }
        if (!Array.isArray(entry.capabilities) || entry.capabilities.length === 0 ||
            entry.capabilities.some((capability: unknown) => capability !== "ingest" && capability !== "read")) { ok = false; break; }
        tokens.add(entry.token);
        validHosts.push(entry as Host);
      }
      if (ok) {
        compiled = await Promise.all(validHosts.map(async host => ({
          tenant_id: host.tenant_id,
          device_id: host.device_id,
          capabilities: host.capabilities,
          expires_unix_secs: host.expires_unix_secs,
          tokenDigest: await sha256Bytes(host.token),
        })));
      }
    }
  } catch {
    compiled = null;
  }
  if (hostCache.size >= MAX_HOST_CACHE_ENTRIES) hostCache.clear();
  hostCache.set(configuration, compiled);
  return compiled;
}

export async function authenticate(request: Request, configuration: string, requireExpiry = false): Promise<Principal | null> {
  const authorization = request.headers.get("Authorization");
  if (!authorization?.startsWith("Bearer ")) return null;
  const token = authorization.slice("Bearer ".length);
  if (token.length < MIN_TOKEN_LEN || token.length > MAX_TOKEN_LEN) return null;
  const hosts = await configuredHosts(configuration);
  if (!hosts) return null;
  const actualDigest = await sha256Bytes(token);
  const nowSecs = Math.floor(Date.now() / 1000);
  let matchingHost: CompiledHost | undefined;
  for (const host of hosts) {
    const valid = host.expires_unix_secs === undefined ? !requireExpiry : host.expires_unix_secs > nowSecs;
    const matched = crypto.subtle.timingSafeEqual(actualDigest, host.tokenDigest);
    if (matched && valid) matchingHost = host;
  }
  if (!matchingHost) return null;
  return {
    tenant_id: matchingHost.tenant_id,
    device_id: matchingHost.device_id,
    capabilities: matchingHost.capabilities,
  };
}
