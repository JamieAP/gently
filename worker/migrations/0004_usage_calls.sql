-- Token usage rollups (op=usage, worker/src/d1.ts). One narrow row per
-- model_request span, so "where did the tokens go" aggregates a table of
-- counts instead of re-parsing span attributes across the whole spans table.
--
-- usage_calls is a projection, never a source of truth: the triggers below
-- keep it equal to usage_projection over the stored spans rows, whichever
-- Worker version wrote them, however the spans were split into envelopes,
-- ordered or re-delivered. A re-report of a span (transcript re-read, retried
-- hook, merge) replaces its row. Deleting a span deletes its row.
--
-- Rollups count API responses, not spans: usage_counted keeps one row per
-- (tenant_id, call_key), the response's own identity (Claude message id,
-- Codex response id, else request id and attempt), so the same response
-- recorded under two span ids (a transcript copied into a forked or resumed
-- session) is counted once, with the lowest span id. This holds whatever id
-- scheme the capture side uses.
--
-- usage_projection is the one place token types are normalised:
--   input_tokens        uncached input. Claude reports it apart from cache
--                       reads and writes; Codex reports input_tokens
--                       INCLUDING cached_input_tokens and
--                       cache_write_input_tokens, so both are subtracted.
--                       The convention is told by gently.usage.source: 'hook'
--                       (Codex's own report) is inclusive, anything else
--                       ('transcript', Claude) is not. A missing cached or
--                       cache-write count is 0, so a Codex report without
--                       cached_input_tokens is still normalised. A span with no
--                       source falls back to the key names: one carrying
--                       gently.usage.cached_input_tokens is inclusive.
--   cache_read_tokens   cache_read_input_tokens (Claude) / cached_input_tokens (Codex)
--   cache_write_tokens  cache_creation_input_tokens (Claude) / cache_write_input_tokens (Codex)
--   cache_write_5m_tokens, cache_write_1h_tokens
--                       Claude's split of cache_write_tokens by TTL; Codex has none.
--   output_tokens       all output, INCLUDING reasoning/thinking
--   reasoning_tokens    the reasoning/thinking part of output_tokens (never add the two)
--   prompt_tokens       input + cache read + cache write: what one call sent
--   reported            1 when the span carried any usage (a failed Codex
--                       request can carry none)
-- Prices never reach the collector; weighting is client-side.
-- Views and triggers reference spans.turn_id (0002), so they live here rather
-- than in schema.sql, which is re-applied before migrations on every start.
CREATE TABLE IF NOT EXISTS usage_calls (
  tenant_id TEXT NOT NULL,
  span_id TEXT NOT NULL,
  trace_id TEXT NOT NULL,
  session_id TEXT,
  turn_id TEXT,
  harness TEXT,
  model TEXT,
  agent_id TEXT,
  agent_type TEXT,
  cwd TEXT,
  source TEXT,
  call_key TEXT NOT NULL,
  at_unix_nano INTEGER NOT NULL,
  status INTEGER NOT NULL,
  reported INTEGER NOT NULL,
  input_tokens INTEGER NOT NULL,
  cache_read_tokens INTEGER NOT NULL,
  cache_write_tokens INTEGER NOT NULL,
  cache_write_5m_tokens INTEGER NOT NULL,
  cache_write_1h_tokens INTEGER NOT NULL,
  output_tokens INTEGER NOT NULL,
  reasoning_tokens INTEGER NOT NULL,
  prompt_tokens INTEGER NOT NULL,
  PRIMARY KEY (tenant_id, span_id)
);
CREATE INDEX IF NOT EXISTS idx_usage_calls_at ON usage_calls(tenant_id, at_unix_nano);
CREATE INDEX IF NOT EXISTS idx_usage_calls_session_at ON usage_calls(tenant_id, session_id, at_unix_nano);
CREATE INDEX IF NOT EXISTS idx_usage_calls_trace_turn ON usage_calls(tenant_id, trace_id, turn_id);
CREATE INDEX IF NOT EXISTS idx_usage_calls_call_key ON usage_calls(tenant_id, call_key, span_id);

CREATE VIEW IF NOT EXISTS usage_projection AS
WITH attrs AS (
  SELECT s.tenant_id, s.span_id,
    MAX(CASE json_extract(a.value, '$.key') WHEN 'gently.model' THEN json_extract(a.value, '$.value.stringValue') END) AS model,
    MAX(CASE json_extract(a.value, '$.key') WHEN 'gently.agent_id' THEN json_extract(a.value, '$.value.stringValue') END) AS agent_id,
    MAX(CASE json_extract(a.value, '$.key') WHEN 'gently.agent_type' THEN json_extract(a.value, '$.value.stringValue') END) AS agent_type,
    MAX(CASE json_extract(a.value, '$.key') WHEN 'gently.usage.source' THEN json_extract(a.value, '$.value.stringValue') END) AS source,
    MAX(CASE json_extract(a.value, '$.key') WHEN 'gently.message.id' THEN json_extract(a.value, '$.value.stringValue') END) AS message_id,
    MAX(CASE json_extract(a.value, '$.key') WHEN 'gently.response_id' THEN json_extract(a.value, '$.value.stringValue') END) AS response_id,
    MAX(CASE json_extract(a.value, '$.key') WHEN 'gently.request_id' THEN json_extract(a.value, '$.value.stringValue') END) AS request_id,
    MAX(CASE json_extract(a.value, '$.key') WHEN 'gently.attempt' THEN json_extract(a.value, '$.value.stringValue') END) AS attempt,
    MAX(json_extract(a.value, '$.key') LIKE 'gently.usage.%\_tokens' ESCAPE '\') AS reported,
    MAX(json_extract(a.value, '$.key') = 'gently.usage.cached_input_tokens') AS has_cached_key,
    MAX(CASE json_extract(a.value, '$.key') WHEN 'gently.usage.input_tokens' THEN CAST(json_extract(a.value, '$.value.stringValue') AS INTEGER) END) AS input,
    MAX(CASE json_extract(a.value, '$.key') WHEN 'gently.usage.cache_read_input_tokens' THEN CAST(json_extract(a.value, '$.value.stringValue') AS INTEGER) END) AS claude_cache_read,
    MAX(CASE json_extract(a.value, '$.key') WHEN 'gently.usage.cached_input_tokens' THEN CAST(json_extract(a.value, '$.value.stringValue') AS INTEGER) END) AS codex_cache_read,
    MAX(CASE json_extract(a.value, '$.key') WHEN 'gently.usage.cache_creation_input_tokens' THEN CAST(json_extract(a.value, '$.value.stringValue') AS INTEGER) END) AS claude_cache_write,
    MAX(CASE json_extract(a.value, '$.key') WHEN 'gently.usage.cache_write_input_tokens' THEN CAST(json_extract(a.value, '$.value.stringValue') AS INTEGER) END) AS codex_cache_write,
    MAX(CASE json_extract(a.value, '$.key') WHEN 'gently.usage.cache_creation_5m_input_tokens' THEN CAST(json_extract(a.value, '$.value.stringValue') AS INTEGER) END) AS cache_write_5m,
    MAX(CASE json_extract(a.value, '$.key') WHEN 'gently.usage.cache_creation_1h_input_tokens' THEN CAST(json_extract(a.value, '$.value.stringValue') AS INTEGER) END) AS cache_write_1h,
    MAX(CASE json_extract(a.value, '$.key') WHEN 'gently.usage.output_tokens' THEN CAST(json_extract(a.value, '$.value.stringValue') AS INTEGER) END) AS output,
    MAX(CASE json_extract(a.value, '$.key') WHEN 'gently.usage.reasoning_output_tokens' THEN CAST(json_extract(a.value, '$.value.stringValue') AS INTEGER) END) AS codex_reasoning,
    MAX(CASE json_extract(a.value, '$.key') WHEN 'gently.usage.thinking_tokens' THEN CAST(json_extract(a.value, '$.value.stringValue') AS INTEGER) END) AS claude_thinking
  FROM spans s, json_each(COALESCE(s.attrs_json, '[]')) a
  WHERE s.name = 'model_request'
  GROUP BY s.tenant_id, s.span_id
), counts AS (
  SELECT tenant_id, span_id, model, agent_id, agent_type, source, COALESCE(reported, 0) AS reported,
    COALESCE('message:' || NULLIF(message_id, ''), 'response:' || NULLIF(response_id, ''),
      'request:' || NULLIF(request_id, '') || ':' || COALESCE(attempt, '1'), 'span:' || span_id) AS call_key,
    COALESCE(claude_cache_read, codex_cache_read, 0) AS cache_read,
    COALESCE(claude_cache_write, codex_cache_write, 0) AS cache_write,
    COALESCE(cache_write_5m, 0) AS cache_write_5m,
    COALESCE(cache_write_1h, 0) AS cache_write_1h,
    CASE WHEN source = 'hook' OR (source IS NULL AND has_cached_key)
      THEN MAX(COALESCE(input, 0) - COALESCE(codex_cache_read, 0) - COALESCE(codex_cache_write, 0), 0)
      ELSE COALESCE(input, 0) END AS input,
    COALESCE(output, 0) AS output,
    COALESCE(codex_reasoning, claude_thinking, 0) AS reasoning
  FROM attrs
)
SELECT s.tenant_id, s.span_id, s.trace_id, s.session_id, s.turn_id, s.harness,
  c.model, c.agent_id, c.agent_type,
  (SELECT json_extract(r.value, '$.value.stringValue') FROM json_each(COALESCE(s.resource_json,
     (SELECT sr.resource_json FROM span_resources sr
      WHERE sr.id = s.resource_id AND sr.tenant_id = s.tenant_id AND sr.device_id = s.source_device_id), '[]')) r
   WHERE json_extract(r.value, '$.key') = 'gently.cwd') AS cwd,
  c.source, c.call_key, CAST(s.start_unix_nano AS INTEGER) AS at_unix_nano, s.status, c.reported,
  c.input AS input_tokens, c.cache_read AS cache_read_tokens, c.cache_write AS cache_write_tokens,
  c.cache_write_5m AS cache_write_5m_tokens, c.cache_write_1h AS cache_write_1h_tokens,
  c.output AS output_tokens, c.reasoning AS reasoning_tokens,
  c.input + c.cache_read + c.cache_write AS prompt_tokens
FROM counts c JOIN spans s ON s.tenant_id = c.tenant_id AND s.span_id = c.span_id;

CREATE VIEW IF NOT EXISTS usage_counted AS
SELECT * FROM usage_calls u
WHERE NOT EXISTS (SELECT 1 FROM usage_calls d
  WHERE d.tenant_id = u.tenant_id AND d.call_key = u.call_key AND d.span_id < u.span_id);

CREATE TRIGGER IF NOT EXISTS usage_calls_on_insert AFTER INSERT ON spans
WHEN NEW.name = 'model_request'
BEGIN
  INSERT OR REPLACE INTO usage_calls SELECT * FROM usage_projection
    WHERE tenant_id = NEW.tenant_id AND span_id = NEW.span_id;
END;
CREATE TRIGGER IF NOT EXISTS usage_calls_on_update AFTER UPDATE ON spans
WHEN NEW.name = 'model_request' OR OLD.name = 'model_request'
BEGIN
  DELETE FROM usage_calls WHERE tenant_id = OLD.tenant_id AND span_id = OLD.span_id;
  INSERT OR REPLACE INTO usage_calls SELECT * FROM usage_projection
    WHERE tenant_id = NEW.tenant_id AND span_id = NEW.span_id;
END;
CREATE TRIGGER IF NOT EXISTS usage_calls_on_delete AFTER DELETE ON spans
WHEN OLD.name = 'model_request'
BEGIN
  DELETE FROM usage_calls WHERE tenant_id = OLD.tenant_id AND span_id = OLD.span_id;
END;

-- Spans an earlier Worker stored before this migration: a no-op write that
-- fires usage_calls_on_update once per model_request row, so the backfill is
-- the trigger's own projection. Seeks idx_spans_name_start per tenant (every
-- tenant with spans has a span_resources row since 0001), so it reads usage
-- spans only, never the whole table; idempotent, so a re-run is safe. It moves
-- no start time, so trace generations do not advance.
UPDATE spans SET name = name
WHERE tenant_id IN (SELECT DISTINCT tenant_id FROM span_resources) AND name = 'model_request';
