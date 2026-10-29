-- Turn membership. Spans carry gently.turn_id from the capture side (older CLIs:
-- gently.prompt_id on Claude tool/mark spans, gently.hook.prompt_id /
-- gently.hook.turn_id on hook receipts; Claude's turn is its prompt id, so a
-- receipt carrying both keys takes the prompt id). Ingest lifts it to spans.turn_id
-- (worker/src/otlp.ts). SQLite cannot add a column idempotently, so this runs
-- once; the indexes live here too because schema.sql is re-applied before
-- migrations on every start and would fail on an un-migrated database.
-- Local D1 only today. On a remote D1 the backfill UPDATEs may exceed the 30 s
-- statement limit on very large tables; chunk them by rowid before deploying.
ALTER TABLE spans ADD COLUMN turn_id TEXT;

CREATE INDEX IF NOT EXISTS idx_spans_turn_start ON spans(tenant_id, turn_id, start_unix_nano);

-- Trailing key must stay structurally identical to `position` in worker/src/d1.ts
-- and to idx_spans_trace_position in schema.sql.
CREATE INDEX IF NOT EXISTS idx_spans_trace_turn_position ON spans(tenant_id, trace_id, turn_id,
  (printf('%09d', length(start_unix_nano)) || ':' || start_unix_nano || ':' || span_id));

-- (a) rows that already carry a turn attribute; precedence mirrors ingest.
UPDATE spans SET turn_id = (
  SELECT json_extract(a.value, '$.value.stringValue') FROM json_each(spans.attrs_json) a
  WHERE json_extract(a.value, '$.key') IN ('gently.turn_id', 'gently.prompt_id', 'gently.hook.turn_id', 'gently.hook.prompt_id')
    AND json_extract(a.value, '$.value.stringValue') IS NOT NULL
    AND json_extract(a.value, '$.value.stringValue') <> ''
  ORDER BY CASE json_extract(a.value, '$.key')
    WHEN 'gently.turn_id' THEN 0 WHEN 'gently.prompt_id' THEN 1
    WHEN 'gently.hook.prompt_id' THEN 2 ELSE 3 END
  LIMIT 1)
WHERE turn_id IS NULL AND attrs_json IS NOT NULL
  AND (attrs_json LIKE '%turn\_id%' ESCAPE '\' OR attrs_json LIKE '%prompt\_id%' ESCAPE '\');

-- (b) a turn span takes the most frequent turn of its tagged children.
UPDATE spans SET turn_id = (
  SELECT c.turn_id FROM spans c
  WHERE c.tenant_id = spans.tenant_id AND c.trace_id = spans.trace_id
    AND c.parent_span_id = spans.span_id AND c.turn_id IS NOT NULL
  GROUP BY c.turn_id ORDER BY COUNT(*) DESC, c.turn_id LIMIT 1)
WHERE turn_id IS NULL AND name LIKE 'turn:%'
  AND EXISTS (SELECT 1 FROM spans c
    WHERE c.tenant_id = spans.tenant_id AND c.trace_id = spans.trace_id
      AND c.parent_span_id = spans.span_id AND c.turn_id IS NOT NULL);

-- (c) direct children of a tagged turn span inherit it (Codex tools carry no attr).
UPDATE spans SET turn_id = (
  SELECT p.turn_id FROM spans p
  WHERE p.tenant_id = spans.tenant_id AND p.span_id = spans.parent_span_id
    AND p.name LIKE 'turn:%' AND p.turn_id IS NOT NULL)
WHERE turn_id IS NULL AND parent_span_id IS NOT NULL
  AND EXISTS (SELECT 1 FROM spans p
    WHERE p.tenant_id = spans.tenant_id AND p.span_id = spans.parent_span_id
      AND p.name LIKE 'turn:%' AND p.turn_id IS NOT NULL);
