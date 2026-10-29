-- Correct turn membership for hook receipts that carry both correlation keys.
-- Claude Code's turn is its prompt id; some receipts (older hook:MessageDisplay
-- rows) also carry the message turn id as gently.hook.turn_id, and an earlier
-- backfill let that key win. Re-tag such rows from gently.hook.prompt_id. Rows
-- with a lifted gently.turn_id or a span-level gently.prompt_id are untouched,
-- and Codex receipts carry only gently.hook.turn_id, so they are unaffected.
-- Touches only turn_id, so trace generations do not advance. Idempotent.
UPDATE spans SET turn_id = (
  SELECT json_extract(a.value, '$.value.stringValue') FROM json_each(spans.attrs_json) a
  WHERE json_extract(a.value, '$.key') = 'gently.hook.prompt_id'
    AND json_extract(a.value, '$.value.stringValue') IS NOT NULL
    AND json_extract(a.value, '$.value.stringValue') <> ''
  LIMIT 1)
WHERE attrs_json IS NOT NULL
  AND attrs_json LIKE '%gently.hook.prompt\_id%' ESCAPE '\'
  AND EXISTS (
    SELECT 1 FROM json_each(spans.attrs_json) a
    WHERE json_extract(a.value, '$.key') = 'gently.hook.prompt_id'
      AND json_extract(a.value, '$.value.stringValue') IS NOT NULL
      AND json_extract(a.value, '$.value.stringValue') <> '')
  AND NOT EXISTS (
    SELECT 1 FROM json_each(spans.attrs_json) a
    WHERE json_extract(a.value, '$.key') IN ('gently.turn_id', 'gently.prompt_id')
      AND json_extract(a.value, '$.value.stringValue') IS NOT NULL
      AND json_extract(a.value, '$.value.stringValue') <> '')
  AND turn_id IS NOT (
    SELECT json_extract(a.value, '$.value.stringValue') FROM json_each(spans.attrs_json) a
    WHERE json_extract(a.value, '$.key') = 'gently.hook.prompt_id'
      AND json_extract(a.value, '$.value.stringValue') IS NOT NULL
      AND json_extract(a.value, '$.value.stringValue') <> ''
    LIMIT 1);
