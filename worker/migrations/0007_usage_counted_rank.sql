-- Prefer attributed usage spans when the same response (call_key) exists under
-- multiple span_ids (e.g. a copied transcript or backfill alongside a live
-- turn/subagent-attributed span). Ranks candidates strictly by:
--   1. turn_id IS NOT NULL
--   2. agent_id IS NOT NULL
--   3. higher output_tokens
--   4. lowest span_id (deterministic tie-breaker)
-- Still seeks idx_usage_calls_call_key (tenant_id, call_key) per row.
DROP VIEW IF EXISTS usage_counted;
CREATE VIEW usage_counted AS
SELECT * FROM usage_calls u
WHERE NOT EXISTS (
  SELECT 1 FROM usage_calls d
  WHERE d.tenant_id = u.tenant_id
    AND d.call_key = u.call_key
    AND d.span_id != u.span_id
    AND (
      (d.turn_id IS NOT NULL, d.agent_id IS NOT NULL, d.output_tokens)
        > (u.turn_id IS NOT NULL, u.agent_id IS NOT NULL, u.output_tokens)
      OR (
        (d.turn_id IS NOT NULL, d.agent_id IS NOT NULL, d.output_tokens)
          = (u.turn_id IS NOT NULL, u.agent_id IS NOT NULL, u.output_tokens)
        AND d.span_id < u.span_id
      )
    )
);
