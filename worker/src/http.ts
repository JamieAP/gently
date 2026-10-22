export const MAX_REQUEST_BYTES = 1024 * 1024;

export class ClientError extends Error {
  constructor(public readonly status: number, message: string) { super(message); }
}

export function jsonResponse(data: unknown, status = 200): Response {
  return new Response(JSON.stringify(data), {
    status,
    headers: {
      "Content-Type": "application/json",
      "Cache-Control": "no-store",
      "X-Content-Type-Options": "nosniff",
      "Strict-Transport-Security": "max-age=31536000",
    },
  });
}

const UTC_DAY_MS = 86_400_000;

/** D1 refuses work once a plan limit is reached. That is an outage of the
 * collector's storage, not a fault in the request: say so, and say when a daily
 * limit resets, so clients keep their rows queued and back off. */
export function storageLimitResponse(error: unknown, nowMs = Date.now()): Response | null {
  const message = error instanceof Error ? error.message : String(error);
  if (/daily row (read|write) limit/i.test(message)) {
    const response = jsonResponse({ error: "Collector storage daily limit reached; retry after 00:00 UTC" }, 503);
    response.headers.set("Retry-After", String(Math.ceil((UTC_DAY_MS - nowMs % UTC_DAY_MS) / 1000)));
    return response;
  }
  if (/maximum (db|database) size/i.test(message)) {
    return jsonResponse({ error: "Collector storage is full" }, 507);
  }
  return null;
}

/** Bound bytes while reading; Content-Length alone cannot bound streamed bodies. */
export async function readJson(request: Request): Promise<unknown> {
  const contentLength = request.headers.get("Content-Length");
  if (contentLength && Number(contentLength) > MAX_REQUEST_BYTES) {
    throw new ClientError(413, "Request too large");
  }
  if (!request.body) throw new ClientError(400, "Invalid JSON");
  const reader = request.body.getReader();
  const chunks: Uint8Array[] = [];
  let total = 0;
  try {
    while (true) {
      const { done, value } = await reader.read();
      if (done) break;
      total += value.byteLength;
      if (total > MAX_REQUEST_BYTES) {
        await reader.cancel();
        throw new ClientError(413, "Request too large");
      }
      chunks.push(value);
    }
    const bytes = new Uint8Array(total);
    let offset = 0;
    for (const chunk of chunks) { bytes.set(chunk, offset); offset += chunk.byteLength; }
    return JSON.parse(new TextDecoder("utf-8", { fatal: true, ignoreBOM: false }).decode(bytes));
  } catch (error) {
    if (error instanceof ClientError) throw error;
    throw new ClientError(400, "Invalid JSON");
  } finally {
    reader.releaseLock();
  }
}
