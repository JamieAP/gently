-- Track turn_id updates in trace_generations so incremental trace caches
-- invalidate when an out-of-order parent or hook repair assigns turn_id,
-- and project model_request spans with empty or NULL attrs_json via LEFT JOIN.

CREATE TRIGGER IF NOT EXISTS trace_generation_on_turn_id AFTER UPDATE OF turn_id ON spans
WHEN OLD.turn_id IS NOT NEW.turn_id
BEGIN
  INSERT INTO trace_generations (tenant_id, trace_id, generation) VALUES (NEW.tenant_id, NEW.trace_id, 1)
  ON CONFLICT(tenant_id, trace_id) DO UPDATE SET generation = generation + 1;
END;

DROP VIEW IF EXISTS usage_projection;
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
  FROM spans s
  LEFT JOIN json_each(COALESCE(s.attrs_json, '[]')) a ON 1=1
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

-- Backfill any pre-existing model_request rows with empty/NULL attrs_json.
UPDATE spans SET name = name
WHERE tenant_id IN (SELECT DISTINCT tenant_id FROM span_resources) AND name = 'model_request';
