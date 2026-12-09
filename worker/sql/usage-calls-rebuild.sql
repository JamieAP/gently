-- Rebuild usage_calls (migration 0004) so it equals the usage_projection view
-- over the stored model_request spans, for every tenant. Idempotent: on a
-- database with no drift it changes nothing, and a re-run after a partial run
-- finishes the job. Check first with usage-calls-check.sql.
--
--   npx wrangler d1 execute gently --local --file sql/usage-calls-rebuild.sql
--
-- Two statements, run as one batch. The table is never emptied, so a rollup
-- running meanwhile sees the old rows or the repaired ones, never a half-built
-- table, and ingest keeps maintaining it through the spans triggers.
-- 1. Delete rows whose span is not projected: orphans, and rows of a tenant
--    with no spans.
-- 2. Insert every projected row that is absent or differs, replacing the stale
--    row of the same span.
DELETE FROM usage_calls
WHERE (tenant_id, span_id) NOT IN (SELECT tenant_id, span_id FROM usage_projection);
INSERT OR REPLACE INTO usage_calls
SELECT * FROM usage_projection EXCEPT SELECT * FROM usage_calls;
