-- Read-only drift check for usage_calls (migration 0004).
--
-- usage_calls is a projection: triggers keep it equal to the usage_projection
-- view over the stored model_request spans. This reports every place where it
-- is not, one row per span: problem, tenant_id, span_id. No rows means no drift.
--   missing  a projected span with no usage_calls row (its usage is not counted)
--   orphan   a usage_calls row with no projected span (usage that never happened)
--   differs  both exist, but some column of the row differs from the projection
-- The fix for all three is usage-calls-rebuild.sql.
--
--   npx wrangler d1 execute gently --local --file sql/usage-calls-check.sql
--
-- Compares whole rows (EXCEPT treats NULLs as equal), so a clean database costs
-- one pass over usage_calls and the projection of every usage span. Run it in a
-- quiet period on a large database.
WITH stale AS (
  SELECT * FROM usage_calls EXCEPT SELECT * FROM usage_projection
), absent AS (
  SELECT * FROM usage_projection EXCEPT SELECT * FROM usage_calls
)
SELECT 'orphan' AS problem, tenant_id, span_id FROM stale s
WHERE NOT EXISTS (SELECT 1 FROM usage_projection p WHERE p.tenant_id = s.tenant_id AND p.span_id = s.span_id)
UNION ALL
SELECT 'missing', tenant_id, span_id FROM absent a
WHERE NOT EXISTS (SELECT 1 FROM usage_calls u WHERE u.tenant_id = a.tenant_id AND u.span_id = a.span_id)
UNION ALL
SELECT 'differs', tenant_id, span_id FROM absent a
WHERE EXISTS (SELECT 1 FROM usage_calls u WHERE u.tenant_id = a.tenant_id AND u.span_id = a.span_id)
ORDER BY 1, 2, 3;
