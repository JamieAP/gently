-- Trigger-maintained narrow projections for op=traces and global op=stats.
-- Follows the same projection model as 0004_usage_calls.sql: `spans` remains
-- the source of truth, and triggers keep these compact summary tables in sync
-- so `op=traces` and `op=stats` never scan hundreds of thousands of wide rows.

CREATE TABLE IF NOT EXISTS tool_stats_summary (
  tenant_id TEXT NOT NULL,
  tool_name TEXT NOT NULL,
  span_count INTEGER NOT NULL,
  error_count INTEGER NOT NULL,
  duration_sum_ms REAL NOT NULL,
  duration_count INTEGER NOT NULL,
  PRIMARY KEY (tenant_id, tool_name)
);
CREATE INDEX IF NOT EXISTS idx_tool_stats_summary_count
  ON tool_stats_summary(tenant_id, span_count DESC, tool_name);

CREATE TABLE IF NOT EXISTS trace_summaries (
  tenant_id TEXT NOT NULL,
  trace_id TEXT NOT NULL,
  session_id TEXT,
  harness TEXT,
  device_id TEXT,
  cwd TEXT,
  min_start_key TEXT NOT NULL,
  max_start_key TEXT NOT NULL,
  start_unix_nano TEXT NOT NULL,
  last_activity_key TEXT NOT NULL,
  last_activity_unix_nano TEXT NOT NULL,
  span_count INTEGER NOT NULL,
  tool_count INTEGER NOT NULL,
  error_count INTEGER NOT NULL,
  turn_count INTEGER NOT NULL,
  subagent_count INTEGER NOT NULL,
  PRIMARY KEY (tenant_id, trace_id)
);
CREATE INDEX IF NOT EXISTS idx_trace_summaries_start
  ON trace_summaries(tenant_id, min_start_key);
CREATE INDEX IF NOT EXISTS idx_trace_summaries_last_activity
  ON trace_summaries(tenant_id, last_activity_key);
CREATE INDEX IF NOT EXISTS idx_trace_summaries_max_start
  ON trace_summaries(tenant_id, max_start_key);
CREATE INDEX IF NOT EXISTS idx_trace_summaries_session
  ON trace_summaries(tenant_id, session_id);
CREATE INDEX IF NOT EXISTS idx_trace_summaries_harness
  ON trace_summaries(tenant_id, harness, min_start_key);

CREATE TABLE IF NOT EXISTS trace_turns (
  tenant_id TEXT NOT NULL,
  trace_id TEXT NOT NULL,
  turn_id TEXT NOT NULL,
  span_count INTEGER NOT NULL,
  PRIMARY KEY (tenant_id, trace_id, turn_id)
);

CREATE TABLE IF NOT EXISTS trace_models (
  tenant_id TEXT NOT NULL,
  trace_id TEXT NOT NULL,
  model TEXT NOT NULL,
  span_count INTEGER NOT NULL,
  PRIMARY KEY (tenant_id, trace_id, model)
);
CREATE INDEX IF NOT EXISTS idx_trace_models_model
  ON trace_models(tenant_id, model, trace_id);

-- Backfill existing spans into tool_stats_summary, trace_turns, trace_models, and trace_summaries.
INSERT OR REPLACE INTO tool_stats_summary (tenant_id, tool_name, span_count, error_count, duration_sum_ms, duration_count)
SELECT
  tenant_id,
  tool_name,
  COUNT(*) AS span_count,
  SUM(status = 2) AS error_count,
  COALESCE(SUM(CASE
    WHEN end_unix_nano IS NOT NULL AND NOT (
      COALESCE(attrs_json, '') LIKE '%gently.tool_state%' AND COALESCE(attrs_json, '') LIKE '%open%' AND EXISTS (
        SELECT 1 FROM json_each(COALESCE(attrs_json, '[]')) a
        WHERE json_extract(a.value, '$.key') = 'gently.tool_state'
          AND json_extract(a.value, '$.value.stringValue') = 'open'
      ) AND NOT EXISTS (
        SELECT 1 FROM json_each(COALESCE(attrs_json, '[]')) a
        WHERE (json_extract(a.value, '$.key') = 'gently.tool_state'
          AND json_extract(a.value, '$.value.stringValue') = 'closed')
          OR (json_extract(a.value, '$.key') = 'gently.event'
            AND json_extract(a.value, '$.value.stringValue') IN ('PostToolUse', 'PostToolUseFailure'))
      )
    ) THEN (CAST(end_unix_nano AS REAL) - CAST(start_unix_nano AS REAL)) / 1e6
    ELSE NULL
  END), 0.0) AS duration_sum_ms,
  SUM(CASE
    WHEN end_unix_nano IS NOT NULL AND NOT (
      COALESCE(attrs_json, '') LIKE '%gently.tool_state%' AND COALESCE(attrs_json, '') LIKE '%open%' AND EXISTS (
        SELECT 1 FROM json_each(COALESCE(attrs_json, '[]')) a
        WHERE json_extract(a.value, '$.key') = 'gently.tool_state'
          AND json_extract(a.value, '$.value.stringValue') = 'open'
      ) AND NOT EXISTS (
        SELECT 1 FROM json_each(COALESCE(attrs_json, '[]')) a
        WHERE (json_extract(a.value, '$.key') = 'gently.tool_state'
          AND json_extract(a.value, '$.value.stringValue') = 'closed')
          OR (json_extract(a.value, '$.key') = 'gently.event'
            AND json_extract(a.value, '$.value.stringValue') IN ('PostToolUse', 'PostToolUseFailure'))
      )
    ) THEN 1 ELSE 0
  END) AS duration_count
FROM spans
WHERE tool_name IS NOT NULL
  AND NOT (
    COALESCE(attrs_json, '') LIKE '%Permission%' AND EXISTS (
      SELECT 1 FROM json_each(COALESCE(attrs_json, '[]')) a
      WHERE json_extract(a.value, '$.key') = 'gently.event'
        AND json_extract(a.value, '$.value.stringValue') IN ('PermissionRequest', 'PermissionDenied')
    )
  )
GROUP BY tenant_id, tool_name;

INSERT OR REPLACE INTO trace_turns (tenant_id, trace_id, turn_id, span_count)
SELECT tenant_id, trace_id, turn_id, COUNT(*)
FROM spans
WHERE turn_id IS NOT NULL
GROUP BY tenant_id, trace_id, turn_id;

INSERT OR REPLACE INTO trace_models (tenant_id, trace_id, model, span_count)
SELECT
  s.tenant_id,
  s.trace_id,
  json_extract(a.value, '$.value.stringValue') AS model,
  COUNT(*) AS span_count
FROM spans s, json_each(s.attrs_json) a
WHERE s.attrs_json LIKE '%gently.model%'
  AND json_extract(a.value, '$.key') = 'gently.model'
  AND NULLIF(json_extract(a.value, '$.value.stringValue'), '') IS NOT NULL
GROUP BY s.tenant_id, s.trace_id, model;

INSERT OR REPLACE INTO trace_summaries (
  tenant_id, trace_id, session_id, harness, device_id, cwd,
  min_start_key, max_start_key, start_unix_nano,
  last_activity_key, last_activity_unix_nano,
  span_count, tool_count, error_count, turn_count, subagent_count
)
WITH agg AS (
  SELECT
    tenant_id,
    trace_id,
    MAX(session_id) AS session_id,
    MAX(harness) AS harness,
    MIN(source_device_id) AS device_id,
    MIN(CASE WHEN substr(start_unix_nano, 1, 1) = '-' THEN '0:' || printf('%09d', 999999999 - length(start_unix_nano)) || ':' || replace(replace(replace(replace(replace(replace(replace(replace(replace(replace(start_unix_nano,'0','z'),'1','y'),'2','x'),'3','w'),'4','v'),'5','u'),'6','t'),'7','s'),'8','r'),'9','q') ELSE '1:' || printf('%09d', length(start_unix_nano)) || ':' || start_unix_nano END) AS min_start_key,
    MAX(CASE WHEN substr(start_unix_nano, 1, 1) = '-' THEN '0:' || printf('%09d', 999999999 - length(start_unix_nano)) || ':' || replace(replace(replace(replace(replace(replace(replace(replace(replace(replace(start_unix_nano,'0','z'),'1','y'),'2','x'),'3','w'),'4','v'),'5','u'),'6','t'),'7','s'),'8','r'),'9','q') ELSE '1:' || printf('%09d', length(start_unix_nano)) || ':' || start_unix_nano END) AS max_start_key,
    MAX(CASE WHEN substr(COALESCE(NULLIF(end_unix_nano, ''), start_unix_nano), 1, 1) = '-' THEN '0:' || printf('%09d', 999999999 - length(COALESCE(NULLIF(end_unix_nano, ''), start_unix_nano))) || ':' || replace(replace(replace(replace(replace(replace(replace(replace(replace(replace(COALESCE(NULLIF(end_unix_nano, ''), start_unix_nano),'0','z'),'1','y'),'2','x'),'3','w'),'4','v'),'5','u'),'6','t'),'7','s'),'8','r'),'9','q') ELSE '1:' || printf('%09d', length(COALESCE(NULLIF(end_unix_nano, ''), start_unix_nano))) || ':' || COALESCE(NULLIF(end_unix_nano, ''), start_unix_nano) END) AS last_activity_key,
    COUNT(*) AS span_count,
    SUM(tool_name IS NOT NULL AND NOT (
      COALESCE(attrs_json, '') LIKE '%Permission%' AND EXISTS (
        SELECT 1 FROM json_each(COALESCE(attrs_json, '[]')) a
        WHERE json_extract(a.value, '$.key') = 'gently.event'
          AND json_extract(a.value, '$.value.stringValue') IN ('PermissionRequest', 'PermissionDenied')
      )
    )) AS tool_count,
    SUM(status = 2 AND tool_name IS NOT NULL AND NOT (
      COALESCE(attrs_json, '') LIKE '%Permission%' AND EXISTS (
        SELECT 1 FROM json_each(COALESCE(attrs_json, '[]')) a
        WHERE json_extract(a.value, '$.key') = 'gently.event'
          AND json_extract(a.value, '$.value.stringValue') IN ('PermissionRequest', 'PermissionDenied')
      )
    )) AS error_count,
    COUNT(DISTINCT turn_id) AS turn_count,
    SUM(name LIKE 'agent:%') AS subagent_count
  FROM spans
  GROUP BY tenant_id, trace_id
)
SELECT
  agg.tenant_id,
  agg.trace_id,
  agg.session_id,
  agg.harness,
  agg.device_id,
  (SELECT json_extract(a.value, '$.value.stringValue')
   FROM (
     SELECT DISTINCT cs.resource_id, cs.source_device_id, cs.resource_json
     FROM spans cs
     WHERE cs.tenant_id = agg.tenant_id AND cs.trace_id = agg.trace_id
   ) d
   LEFT JOIN span_resources cr
     ON cr.id = d.resource_id AND cr.tenant_id = agg.tenant_id AND cr.device_id = d.source_device_id
   JOIN json_each(COALESCE(d.resource_json, cr.resource_json)) a
   WHERE COALESCE(d.resource_json, cr.resource_json) LIKE '%gently.cwd%'
     AND json_extract(a.value, '$.key') = 'gently.cwd'
     AND NULLIF(json_extract(a.value, '$.value.stringValue'), '') IS NOT NULL
   LIMIT 1) AS cwd,
  agg.min_start_key,
  agg.max_start_key,
  replace(replace(replace(replace(replace(replace(replace(replace(replace(replace(SUBSTR(agg.min_start_key, 13),'z','0'),'y','1'),'x','2'),'w','3'),'v','4'),'u','5'),'t','6'),'s','7'),'r','8'),'q','9') AS start_unix_nano,
  agg.last_activity_key,
  replace(replace(replace(replace(replace(replace(replace(replace(replace(replace(SUBSTR(agg.last_activity_key, 13),'z','0'),'y','1'),'x','2'),'w','3'),'v','4'),'u','5'),'t','6'),'s','7'),'r','8'),'q','9') AS last_activity_unix_nano,
  agg.span_count,
  agg.tool_count,
  agg.error_count,
  agg.turn_count,
  agg.subagent_count
FROM agg;

-- --- tool_stats_summary triggers ---

CREATE TRIGGER IF NOT EXISTS tool_stats_on_insert AFTER INSERT ON spans
WHEN NEW.tool_name IS NOT NULL
  AND NOT (
    COALESCE(NEW.attrs_json, '') LIKE '%Permission%' AND EXISTS (
      SELECT 1 FROM json_each(COALESCE(NEW.attrs_json, '[]')) a
      WHERE json_extract(a.value, '$.key') = 'gently.event'
        AND json_extract(a.value, '$.value.stringValue') IN ('PermissionRequest', 'PermissionDenied')
    )
  )
BEGIN
  INSERT INTO tool_stats_summary (tenant_id, tool_name, span_count, error_count, duration_sum_ms, duration_count)
  VALUES (
    NEW.tenant_id,
    NEW.tool_name,
    1,
    CASE WHEN NEW.status = 2 THEN 1 ELSE 0 END,
    CASE
      WHEN NEW.end_unix_nano IS NOT NULL AND NOT (
        COALESCE(NEW.attrs_json, '') LIKE '%gently.tool_state%' AND COALESCE(NEW.attrs_json, '') LIKE '%open%' AND EXISTS (
          SELECT 1 FROM json_each(COALESCE(NEW.attrs_json, '[]')) a
          WHERE json_extract(a.value, '$.key') = 'gently.tool_state'
            AND json_extract(a.value, '$.value.stringValue') = 'open'
        ) AND NOT EXISTS (
          SELECT 1 FROM json_each(COALESCE(NEW.attrs_json, '[]')) a
          WHERE (json_extract(a.value, '$.key') = 'gently.tool_state'
            AND json_extract(a.value, '$.value.stringValue') = 'closed')
            OR (json_extract(a.value, '$.key') = 'gently.event'
              AND json_extract(a.value, '$.value.stringValue') IN ('PostToolUse', 'PostToolUseFailure'))
        )
      ) THEN (CAST(NEW.end_unix_nano AS REAL) - CAST(NEW.start_unix_nano AS REAL)) / 1e6
      ELSE 0.0
    END,
    CASE
      WHEN NEW.end_unix_nano IS NOT NULL AND NOT (
        COALESCE(NEW.attrs_json, '') LIKE '%gently.tool_state%' AND COALESCE(NEW.attrs_json, '') LIKE '%open%' AND EXISTS (
          SELECT 1 FROM json_each(COALESCE(NEW.attrs_json, '[]')) a
          WHERE json_extract(a.value, '$.key') = 'gently.tool_state'
            AND json_extract(a.value, '$.value.stringValue') = 'open'
        ) AND NOT EXISTS (
          SELECT 1 FROM json_each(COALESCE(NEW.attrs_json, '[]')) a
          WHERE (json_extract(a.value, '$.key') = 'gently.tool_state'
            AND json_extract(a.value, '$.value.stringValue') = 'closed')
            OR (json_extract(a.value, '$.key') = 'gently.event'
              AND json_extract(a.value, '$.value.stringValue') IN ('PostToolUse', 'PostToolUseFailure'))
        )
      ) THEN 1 ELSE 0
    END
  )
  ON CONFLICT (tenant_id, tool_name) DO UPDATE SET
    span_count = span_count + excluded.span_count,
    error_count = error_count + excluded.error_count,
    duration_sum_ms = duration_sum_ms + excluded.duration_sum_ms,
    duration_count = duration_count + excluded.duration_count;
END;

CREATE TRIGGER IF NOT EXISTS tool_stats_on_update_sub AFTER UPDATE ON spans
WHEN OLD.tool_name IS NOT NULL
  AND NOT (
    COALESCE(OLD.attrs_json, '') LIKE '%Permission%' AND EXISTS (
      SELECT 1 FROM json_each(COALESCE(OLD.attrs_json, '[]')) a
      WHERE json_extract(a.value, '$.key') = 'gently.event'
        AND json_extract(a.value, '$.value.stringValue') IN ('PermissionRequest', 'PermissionDenied')
    )
  )
BEGIN
  UPDATE tool_stats_summary
  SET
    span_count = span_count - 1,
    error_count = error_count - CASE WHEN OLD.status = 2 THEN 1 ELSE 0 END,
    duration_sum_ms = duration_sum_ms - CASE
      WHEN OLD.end_unix_nano IS NOT NULL AND NOT (
        COALESCE(OLD.attrs_json, '') LIKE '%gently.tool_state%' AND COALESCE(OLD.attrs_json, '') LIKE '%open%' AND EXISTS (
          SELECT 1 FROM json_each(COALESCE(OLD.attrs_json, '[]')) a
          WHERE json_extract(a.value, '$.key') = 'gently.tool_state'
            AND json_extract(a.value, '$.value.stringValue') = 'open'
        ) AND NOT EXISTS (
          SELECT 1 FROM json_each(COALESCE(OLD.attrs_json, '[]')) a
          WHERE (json_extract(a.value, '$.key') = 'gently.tool_state'
            AND json_extract(a.value, '$.value.stringValue') = 'closed')
            OR (json_extract(a.value, '$.key') = 'gently.event'
              AND json_extract(a.value, '$.value.stringValue') IN ('PostToolUse', 'PostToolUseFailure'))
        )
      ) THEN (CAST(OLD.end_unix_nano AS REAL) - CAST(OLD.start_unix_nano AS REAL)) / 1e6
      ELSE 0.0
    END,
    duration_count = duration_count - CASE
      WHEN OLD.end_unix_nano IS NOT NULL AND NOT (
        COALESCE(OLD.attrs_json, '') LIKE '%gently.tool_state%' AND COALESCE(OLD.attrs_json, '') LIKE '%open%' AND EXISTS (
          SELECT 1 FROM json_each(COALESCE(OLD.attrs_json, '[]')) a
          WHERE json_extract(a.value, '$.key') = 'gently.tool_state'
            AND json_extract(a.value, '$.value.stringValue') = 'open'
        ) AND NOT EXISTS (
          SELECT 1 FROM json_each(COALESCE(OLD.attrs_json, '[]')) a
          WHERE (json_extract(a.value, '$.key') = 'gently.tool_state'
            AND json_extract(a.value, '$.value.stringValue') = 'closed')
            OR (json_extract(a.value, '$.key') = 'gently.event'
              AND json_extract(a.value, '$.value.stringValue') IN ('PostToolUse', 'PostToolUseFailure'))
        )
      ) THEN 1 ELSE 0
    END
  WHERE tenant_id = OLD.tenant_id AND tool_name = OLD.tool_name;
  DELETE FROM tool_stats_summary WHERE tenant_id = OLD.tenant_id AND tool_name = OLD.tool_name AND span_count <= 0;
END;

CREATE TRIGGER IF NOT EXISTS tool_stats_on_update_add AFTER UPDATE ON spans
WHEN NEW.tool_name IS NOT NULL
  AND NOT (
    COALESCE(NEW.attrs_json, '') LIKE '%Permission%' AND EXISTS (
      SELECT 1 FROM json_each(COALESCE(NEW.attrs_json, '[]')) a
      WHERE json_extract(a.value, '$.key') = 'gently.event'
        AND json_extract(a.value, '$.value.stringValue') IN ('PermissionRequest', 'PermissionDenied')
    )
  )
BEGIN
  INSERT INTO tool_stats_summary (tenant_id, tool_name, span_count, error_count, duration_sum_ms, duration_count)
  VALUES (
    NEW.tenant_id,
    NEW.tool_name,
    1,
    CASE WHEN NEW.status = 2 THEN 1 ELSE 0 END,
    CASE
      WHEN NEW.end_unix_nano IS NOT NULL AND NOT (
        COALESCE(NEW.attrs_json, '') LIKE '%gently.tool_state%' AND COALESCE(NEW.attrs_json, '') LIKE '%open%' AND EXISTS (
          SELECT 1 FROM json_each(COALESCE(NEW.attrs_json, '[]')) a
          WHERE json_extract(a.value, '$.key') = 'gently.tool_state'
            AND json_extract(a.value, '$.value.stringValue') = 'open'
        ) AND NOT EXISTS (
          SELECT 1 FROM json_each(COALESCE(NEW.attrs_json, '[]')) a
          WHERE (json_extract(a.value, '$.key') = 'gently.tool_state'
            AND json_extract(a.value, '$.value.stringValue') = 'closed')
            OR (json_extract(a.value, '$.key') = 'gently.event'
              AND json_extract(a.value, '$.value.stringValue') IN ('PostToolUse', 'PostToolUseFailure'))
        )
      ) THEN (CAST(NEW.end_unix_nano AS REAL) - CAST(NEW.start_unix_nano AS REAL)) / 1e6
      ELSE 0.0
    END,
    CASE
      WHEN NEW.end_unix_nano IS NOT NULL AND NOT (
        COALESCE(NEW.attrs_json, '') LIKE '%gently.tool_state%' AND COALESCE(NEW.attrs_json, '') LIKE '%open%' AND EXISTS (
          SELECT 1 FROM json_each(COALESCE(NEW.attrs_json, '[]')) a
          WHERE json_extract(a.value, '$.key') = 'gently.tool_state'
            AND json_extract(a.value, '$.value.stringValue') = 'open'
        ) AND NOT EXISTS (
          SELECT 1 FROM json_each(COALESCE(NEW.attrs_json, '[]')) a
          WHERE (json_extract(a.value, '$.key') = 'gently.tool_state'
            AND json_extract(a.value, '$.value.stringValue') = 'closed')
            OR (json_extract(a.value, '$.key') = 'gently.event'
              AND json_extract(a.value, '$.value.stringValue') IN ('PostToolUse', 'PostToolUseFailure'))
        )
      ) THEN 1 ELSE 0
    END
  )
  ON CONFLICT (tenant_id, tool_name) DO UPDATE SET
    span_count = span_count + excluded.span_count,
    error_count = error_count + excluded.error_count,
    duration_sum_ms = duration_sum_ms + excluded.duration_sum_ms,
    duration_count = duration_count + excluded.duration_count;
END;

CREATE TRIGGER IF NOT EXISTS tool_stats_on_delete AFTER DELETE ON spans
WHEN OLD.tool_name IS NOT NULL
  AND NOT (
    COALESCE(OLD.attrs_json, '') LIKE '%Permission%' AND EXISTS (
      SELECT 1 FROM json_each(COALESCE(OLD.attrs_json, '[]')) a
      WHERE json_extract(a.value, '$.key') = 'gently.event'
        AND json_extract(a.value, '$.value.stringValue') IN ('PermissionRequest', 'PermissionDenied')
    )
  )
BEGIN
  UPDATE tool_stats_summary
  SET
    span_count = span_count - 1,
    error_count = error_count - CASE WHEN OLD.status = 2 THEN 1 ELSE 0 END,
    duration_sum_ms = duration_sum_ms - CASE
      WHEN OLD.end_unix_nano IS NOT NULL AND NOT (
        COALESCE(OLD.attrs_json, '') LIKE '%gently.tool_state%' AND COALESCE(OLD.attrs_json, '') LIKE '%open%' AND EXISTS (
          SELECT 1 FROM json_each(COALESCE(OLD.attrs_json, '[]')) a
          WHERE json_extract(a.value, '$.key') = 'gently.tool_state'
            AND json_extract(a.value, '$.value.stringValue') = 'open'
        ) AND NOT EXISTS (
          SELECT 1 FROM json_each(COALESCE(OLD.attrs_json, '[]')) a
          WHERE (json_extract(a.value, '$.key') = 'gently.tool_state'
            AND json_extract(a.value, '$.value.stringValue') = 'closed')
            OR (json_extract(a.value, '$.key') = 'gently.event'
              AND json_extract(a.value, '$.value.stringValue') IN ('PostToolUse', 'PostToolUseFailure'))
        )
      ) THEN (CAST(OLD.end_unix_nano AS REAL) - CAST(OLD.start_unix_nano AS REAL)) / 1e6
      ELSE 0.0
    END,
    duration_count = duration_count - CASE
      WHEN OLD.end_unix_nano IS NOT NULL AND NOT (
        COALESCE(OLD.attrs_json, '') LIKE '%gently.tool_state%' AND COALESCE(OLD.attrs_json, '') LIKE '%open%' AND EXISTS (
          SELECT 1 FROM json_each(COALESCE(OLD.attrs_json, '[]')) a
          WHERE json_extract(a.value, '$.key') = 'gently.tool_state'
            AND json_extract(a.value, '$.value.stringValue') = 'open'
        ) AND NOT EXISTS (
          SELECT 1 FROM json_each(COALESCE(OLD.attrs_json, '[]')) a
          WHERE (json_extract(a.value, '$.key') = 'gently.tool_state'
            AND json_extract(a.value, '$.value.stringValue') = 'closed')
            OR (json_extract(a.value, '$.key') = 'gently.event'
              AND json_extract(a.value, '$.value.stringValue') IN ('PostToolUse', 'PostToolUseFailure'))
        )
      ) THEN 1 ELSE 0
    END
  WHERE tenant_id = OLD.tenant_id AND tool_name = OLD.tool_name;
  DELETE FROM tool_stats_summary WHERE tenant_id = OLD.tenant_id AND tool_name = OLD.tool_name AND span_count <= 0;
END;

-- --- trace_models triggers ---

CREATE TRIGGER IF NOT EXISTS trace_models_on_insert AFTER INSERT ON spans
WHEN COALESCE(NEW.attrs_json, '') LIKE '%gently.model%'
BEGIN
  INSERT INTO trace_models (tenant_id, trace_id, model, span_count)
  SELECT NEW.tenant_id, NEW.trace_id, json_extract(a.value, '$.value.stringValue') AS model, COUNT(*)
  FROM json_each(NEW.attrs_json) a
  WHERE json_extract(a.value, '$.key') = 'gently.model'
    AND NULLIF(json_extract(a.value, '$.value.stringValue'), '') IS NOT NULL
  GROUP BY model
  ON CONFLICT (tenant_id, trace_id, model) DO UPDATE SET span_count = span_count + excluded.span_count;
END;

CREATE TRIGGER IF NOT EXISTS trace_models_on_update_sub AFTER UPDATE ON spans
WHEN OLD.attrs_json IS NOT NEW.attrs_json AND COALESCE(OLD.attrs_json, '') LIKE '%gently.model%'
BEGIN
  UPDATE trace_models
  SET span_count = span_count - (
    SELECT COUNT(*) FROM json_each(OLD.attrs_json) a
    WHERE json_extract(a.value, '$.key') = 'gently.model'
      AND json_extract(a.value, '$.value.stringValue') = trace_models.model
  )
  WHERE tenant_id = OLD.tenant_id AND trace_id = OLD.trace_id
    AND model IN (
      SELECT json_extract(a.value, '$.value.stringValue') FROM json_each(OLD.attrs_json) a
      WHERE json_extract(a.value, '$.key') = 'gently.model'
        AND NULLIF(json_extract(a.value, '$.value.stringValue'), '') IS NOT NULL
    );
  DELETE FROM trace_models WHERE tenant_id = OLD.tenant_id AND trace_id = OLD.trace_id AND span_count <= 0;
END;

CREATE TRIGGER IF NOT EXISTS trace_models_on_update_add AFTER UPDATE ON spans
WHEN OLD.attrs_json IS NOT NEW.attrs_json AND COALESCE(NEW.attrs_json, '') LIKE '%gently.model%'
BEGIN
  INSERT INTO trace_models (tenant_id, trace_id, model, span_count)
  SELECT NEW.tenant_id, NEW.trace_id, json_extract(a.value, '$.value.stringValue') AS model, COUNT(*)
  FROM json_each(NEW.attrs_json) a
  WHERE json_extract(a.value, '$.key') = 'gently.model'
    AND NULLIF(json_extract(a.value, '$.value.stringValue'), '') IS NOT NULL
  GROUP BY model
  ON CONFLICT (tenant_id, trace_id, model) DO UPDATE SET span_count = span_count + excluded.span_count;
END;

CREATE TRIGGER IF NOT EXISTS trace_models_on_delete AFTER DELETE ON spans
WHEN COALESCE(OLD.attrs_json, '') LIKE '%gently.model%'
BEGIN
  UPDATE trace_models
  SET span_count = span_count - (
    SELECT COUNT(*) FROM json_each(OLD.attrs_json) a
    WHERE json_extract(a.value, '$.key') = 'gently.model'
      AND json_extract(a.value, '$.value.stringValue') = trace_models.model
  )
  WHERE tenant_id = OLD.tenant_id AND trace_id = OLD.trace_id
    AND model IN (
      SELECT json_extract(a.value, '$.value.stringValue') FROM json_each(OLD.attrs_json) a
      WHERE json_extract(a.value, '$.key') = 'gently.model'
        AND NULLIF(json_extract(a.value, '$.value.stringValue'), '') IS NOT NULL
    );
  DELETE FROM trace_models WHERE tenant_id = OLD.tenant_id AND trace_id = OLD.trace_id AND span_count <= 0;
END;

-- --- trace_turns & trace_summaries triggers ---

CREATE TRIGGER IF NOT EXISTS trace_summaries_on_insert AFTER INSERT ON spans
BEGIN
  INSERT INTO trace_turns (tenant_id, trace_id, turn_id, span_count)
  SELECT NEW.tenant_id, NEW.trace_id, NEW.turn_id, 1
  WHERE NEW.turn_id IS NOT NULL
  ON CONFLICT (tenant_id, trace_id, turn_id) DO UPDATE SET span_count = span_count + 1;

  INSERT INTO trace_summaries (
    tenant_id, trace_id, session_id, harness, device_id, cwd,
    min_start_key, max_start_key, start_unix_nano,
    last_activity_key, last_activity_unix_nano,
    span_count, tool_count, error_count, turn_count, subagent_count
  )
  VALUES (
    NEW.tenant_id,
    NEW.trace_id,
    NEW.session_id,
    NEW.harness,
    NEW.source_device_id,
    NULL,
    CASE WHEN substr(NEW.start_unix_nano, 1, 1) = '-' THEN '0:' || printf('%09d', 999999999 - length(NEW.start_unix_nano)) || ':' || replace(replace(replace(replace(replace(replace(replace(replace(replace(replace(NEW.start_unix_nano,'0','z'),'1','y'),'2','x'),'3','w'),'4','v'),'5','u'),'6','t'),'7','s'),'8','r'),'9','q') ELSE '1:' || printf('%09d', length(NEW.start_unix_nano)) || ':' || NEW.start_unix_nano END,
    CASE WHEN substr(NEW.start_unix_nano, 1, 1) = '-' THEN '0:' || printf('%09d', 999999999 - length(NEW.start_unix_nano)) || ':' || replace(replace(replace(replace(replace(replace(replace(replace(replace(replace(NEW.start_unix_nano,'0','z'),'1','y'),'2','x'),'3','w'),'4','v'),'5','u'),'6','t'),'7','s'),'8','r'),'9','q') ELSE '1:' || printf('%09d', length(NEW.start_unix_nano)) || ':' || NEW.start_unix_nano END,
    NEW.start_unix_nano,
    CASE WHEN substr(COALESCE(NULLIF(NEW.end_unix_nano, ''), NEW.start_unix_nano), 1, 1) = '-' THEN '0:' || printf('%09d', 999999999 - length(COALESCE(NULLIF(NEW.end_unix_nano, ''), NEW.start_unix_nano))) || ':' || replace(replace(replace(replace(replace(replace(replace(replace(replace(replace(COALESCE(NULLIF(NEW.end_unix_nano, ''), NEW.start_unix_nano),'0','z'),'1','y'),'2','x'),'3','w'),'4','v'),'5','u'),'6','t'),'7','s'),'8','r'),'9','q') ELSE '1:' || printf('%09d', length(COALESCE(NULLIF(NEW.end_unix_nano, ''), NEW.start_unix_nano))) || ':' || COALESCE(NULLIF(NEW.end_unix_nano, ''), NEW.start_unix_nano) END,
    COALESCE(NULLIF(NEW.end_unix_nano, ''), NEW.start_unix_nano),
    1,
    CASE WHEN NEW.tool_name IS NOT NULL AND NOT (
      COALESCE(NEW.attrs_json, '') LIKE '%Permission%' AND EXISTS (
        SELECT 1 FROM json_each(COALESCE(NEW.attrs_json, '[]')) a
        WHERE json_extract(a.value, '$.key') = 'gently.event'
          AND json_extract(a.value, '$.value.stringValue') IN ('PermissionRequest', 'PermissionDenied')
      )
    ) THEN 1 ELSE 0 END,
    CASE WHEN NEW.status = 2 AND NEW.tool_name IS NOT NULL AND NOT (
      COALESCE(NEW.attrs_json, '') LIKE '%Permission%' AND EXISTS (
        SELECT 1 FROM json_each(COALESCE(NEW.attrs_json, '[]')) a
        WHERE json_extract(a.value, '$.key') = 'gently.event'
          AND json_extract(a.value, '$.value.stringValue') IN ('PermissionRequest', 'PermissionDenied')
      )
    ) THEN 1 ELSE 0 END,
    CASE WHEN NEW.turn_id IS NOT NULL THEN 1 ELSE 0 END,
    CASE WHEN NEW.name LIKE 'agent:%' THEN 1 ELSE 0 END
  )
  ON CONFLICT (tenant_id, trace_id) DO UPDATE SET
    session_id = CASE WHEN trace_summaries.session_id IS NULL THEN excluded.session_id WHEN excluded.session_id IS NULL THEN trace_summaries.session_id WHEN excluded.session_id > trace_summaries.session_id THEN excluded.session_id ELSE trace_summaries.session_id END,
    harness = CASE WHEN trace_summaries.harness IS NULL THEN excluded.harness WHEN excluded.harness IS NULL THEN trace_summaries.harness WHEN excluded.harness > trace_summaries.harness THEN excluded.harness ELSE trace_summaries.harness END,
    device_id = CASE WHEN trace_summaries.device_id IS NULL THEN excluded.device_id WHEN excluded.device_id IS NULL THEN trace_summaries.device_id WHEN excluded.device_id < trace_summaries.device_id THEN excluded.device_id ELSE trace_summaries.device_id END,
    min_start_key = CASE WHEN excluded.min_start_key < trace_summaries.min_start_key THEN excluded.min_start_key ELSE trace_summaries.min_start_key END,
    start_unix_nano = CASE WHEN excluded.min_start_key < trace_summaries.min_start_key THEN excluded.start_unix_nano ELSE trace_summaries.start_unix_nano END,
    max_start_key = CASE WHEN excluded.max_start_key > trace_summaries.max_start_key THEN excluded.max_start_key ELSE trace_summaries.max_start_key END,
    last_activity_key = CASE WHEN excluded.last_activity_key > trace_summaries.last_activity_key THEN excluded.last_activity_key ELSE trace_summaries.last_activity_key END,
    last_activity_unix_nano = CASE WHEN excluded.last_activity_key > trace_summaries.last_activity_key THEN excluded.last_activity_unix_nano ELSE trace_summaries.last_activity_unix_nano END,
    span_count = trace_summaries.span_count + 1,
    tool_count = trace_summaries.tool_count + excluded.tool_count,
    error_count = trace_summaries.error_count + excluded.error_count,
    turn_count = (SELECT COUNT(*) FROM trace_turns WHERE tenant_id = NEW.tenant_id AND trace_id = NEW.trace_id),
    subagent_count = trace_summaries.subagent_count + excluded.subagent_count;

  UPDATE trace_summaries
  SET cwd = (
    SELECT json_extract(a.value, '$.value.stringValue')
    FROM json_each(COALESCE(
      NEW.resource_json,
      (SELECT sr.resource_json FROM span_resources sr
       WHERE sr.id = NEW.resource_id AND sr.tenant_id = NEW.tenant_id AND sr.device_id = NEW.source_device_id),
      '[]'
    )) a
    WHERE json_extract(a.value, '$.key') = 'gently.cwd'
      AND NULLIF(json_extract(a.value, '$.value.stringValue'), '') IS NOT NULL
    LIMIT 1
  )
  WHERE tenant_id = NEW.tenant_id AND trace_id = NEW.trace_id AND cwd IS NULL;
END;

CREATE TRIGGER IF NOT EXISTS trace_summaries_on_update AFTER UPDATE ON spans
BEGIN
  UPDATE trace_turns
  SET span_count = span_count - 1
  WHERE OLD.turn_id IS NOT NULL AND OLD.turn_id IS NOT NEW.turn_id
    AND tenant_id = OLD.tenant_id AND trace_id = OLD.trace_id AND turn_id = OLD.turn_id;
  DELETE FROM trace_turns
  WHERE OLD.turn_id IS NOT NULL AND OLD.turn_id IS NOT NEW.turn_id
    AND tenant_id = OLD.tenant_id AND trace_id = OLD.trace_id AND turn_id = OLD.turn_id AND span_count <= 0;

  INSERT INTO trace_turns (tenant_id, trace_id, turn_id, span_count)
  SELECT NEW.tenant_id, NEW.trace_id, NEW.turn_id, 1
  WHERE NEW.turn_id IS NOT NULL AND OLD.turn_id IS NOT NEW.turn_id
  ON CONFLICT (tenant_id, trace_id, turn_id) DO UPDATE SET span_count = span_count + 1;

  UPDATE trace_summaries
  SET
    session_id = CASE WHEN session_id IS NULL THEN NEW.session_id WHEN NEW.session_id IS NULL THEN session_id WHEN NEW.session_id > session_id THEN NEW.session_id ELSE session_id END,
    harness = CASE WHEN harness IS NULL THEN NEW.harness WHEN NEW.harness IS NULL THEN harness WHEN NEW.harness > harness THEN NEW.harness ELSE harness END,
    device_id = CASE WHEN device_id IS NULL THEN NEW.source_device_id WHEN NEW.source_device_id IS NULL THEN device_id WHEN NEW.source_device_id < device_id THEN NEW.source_device_id ELSE device_id END,
    min_start_key = CASE
      WHEN (CASE WHEN substr(NEW.start_unix_nano, 1, 1) = '-' THEN '0:' || printf('%09d', 999999999 - length(NEW.start_unix_nano)) || ':' || replace(replace(replace(replace(replace(replace(replace(replace(replace(replace(NEW.start_unix_nano,'0','z'),'1','y'),'2','x'),'3','w'),'4','v'),'5','u'),'6','t'),'7','s'),'8','r'),'9','q') ELSE '1:' || printf('%09d', length(NEW.start_unix_nano)) || ':' || NEW.start_unix_nano END) < min_start_key
      THEN (CASE WHEN substr(NEW.start_unix_nano, 1, 1) = '-' THEN '0:' || printf('%09d', 999999999 - length(NEW.start_unix_nano)) || ':' || replace(replace(replace(replace(replace(replace(replace(replace(replace(replace(NEW.start_unix_nano,'0','z'),'1','y'),'2','x'),'3','w'),'4','v'),'5','u'),'6','t'),'7','s'),'8','r'),'9','q') ELSE '1:' || printf('%09d', length(NEW.start_unix_nano)) || ':' || NEW.start_unix_nano END)
      ELSE min_start_key
    END,
    start_unix_nano = CASE
      WHEN (CASE WHEN substr(NEW.start_unix_nano, 1, 1) = '-' THEN '0:' || printf('%09d', 999999999 - length(NEW.start_unix_nano)) || ':' || replace(replace(replace(replace(replace(replace(replace(replace(replace(replace(NEW.start_unix_nano,'0','z'),'1','y'),'2','x'),'3','w'),'4','v'),'5','u'),'6','t'),'7','s'),'8','r'),'9','q') ELSE '1:' || printf('%09d', length(NEW.start_unix_nano)) || ':' || NEW.start_unix_nano END) < min_start_key
      THEN NEW.start_unix_nano
      ELSE start_unix_nano
    END,
    max_start_key = CASE
      WHEN (CASE WHEN substr(NEW.start_unix_nano, 1, 1) = '-' THEN '0:' || printf('%09d', 999999999 - length(NEW.start_unix_nano)) || ':' || replace(replace(replace(replace(replace(replace(replace(replace(replace(replace(NEW.start_unix_nano,'0','z'),'1','y'),'2','x'),'3','w'),'4','v'),'5','u'),'6','t'),'7','s'),'8','r'),'9','q') ELSE '1:' || printf('%09d', length(NEW.start_unix_nano)) || ':' || NEW.start_unix_nano END) > max_start_key
      THEN (CASE WHEN substr(NEW.start_unix_nano, 1, 1) = '-' THEN '0:' || printf('%09d', 999999999 - length(NEW.start_unix_nano)) || ':' || replace(replace(replace(replace(replace(replace(replace(replace(replace(replace(NEW.start_unix_nano,'0','z'),'1','y'),'2','x'),'3','w'),'4','v'),'5','u'),'6','t'),'7','s'),'8','r'),'9','q') ELSE '1:' || printf('%09d', length(NEW.start_unix_nano)) || ':' || NEW.start_unix_nano END)
      ELSE max_start_key
    END,
    last_activity_key = CASE
      WHEN (CASE WHEN substr(COALESCE(NULLIF(NEW.end_unix_nano, ''), NEW.start_unix_nano), 1, 1) = '-' THEN '0:' || printf('%09d', 999999999 - length(COALESCE(NULLIF(NEW.end_unix_nano, ''), NEW.start_unix_nano))) || ':' || replace(replace(replace(replace(replace(replace(replace(replace(replace(replace(COALESCE(NULLIF(NEW.end_unix_nano, ''), NEW.start_unix_nano),'0','z'),'1','y'),'2','x'),'3','w'),'4','v'),'5','u'),'6','t'),'7','s'),'8','r'),'9','q') ELSE '1:' || printf('%09d', length(COALESCE(NULLIF(NEW.end_unix_nano, ''), NEW.start_unix_nano))) || ':' || COALESCE(NULLIF(NEW.end_unix_nano, ''), NEW.start_unix_nano) END) > last_activity_key
      THEN (CASE WHEN substr(COALESCE(NULLIF(NEW.end_unix_nano, ''), NEW.start_unix_nano), 1, 1) = '-' THEN '0:' || printf('%09d', 999999999 - length(COALESCE(NULLIF(NEW.end_unix_nano, ''), NEW.start_unix_nano))) || ':' || replace(replace(replace(replace(replace(replace(replace(replace(replace(replace(COALESCE(NULLIF(NEW.end_unix_nano, ''), NEW.start_unix_nano),'0','z'),'1','y'),'2','x'),'3','w'),'4','v'),'5','u'),'6','t'),'7','s'),'8','r'),'9','q') ELSE '1:' || printf('%09d', length(COALESCE(NULLIF(NEW.end_unix_nano, ''), NEW.start_unix_nano))) || ':' || COALESCE(NULLIF(NEW.end_unix_nano, ''), NEW.start_unix_nano) END)
      ELSE last_activity_key
    END,
    last_activity_unix_nano = CASE
      WHEN (CASE WHEN substr(COALESCE(NULLIF(NEW.end_unix_nano, ''), NEW.start_unix_nano), 1, 1) = '-' THEN '0:' || printf('%09d', 999999999 - length(COALESCE(NULLIF(NEW.end_unix_nano, ''), NEW.start_unix_nano))) || ':' || replace(replace(replace(replace(replace(replace(replace(replace(replace(replace(COALESCE(NULLIF(NEW.end_unix_nano, ''), NEW.start_unix_nano),'0','z'),'1','y'),'2','x'),'3','w'),'4','v'),'5','u'),'6','t'),'7','s'),'8','r'),'9','q') ELSE '1:' || printf('%09d', length(COALESCE(NULLIF(NEW.end_unix_nano, ''), NEW.start_unix_nano))) || ':' || COALESCE(NULLIF(NEW.end_unix_nano, ''), NEW.start_unix_nano) END) > last_activity_key
      THEN COALESCE(NULLIF(NEW.end_unix_nano, ''), NEW.start_unix_nano)
      ELSE last_activity_unix_nano
    END,
    tool_count = tool_count
      + CASE WHEN NEW.tool_name IS NOT NULL AND NOT (
          COALESCE(NEW.attrs_json, '') LIKE '%Permission%' AND EXISTS (
            SELECT 1 FROM json_each(COALESCE(NEW.attrs_json, '[]')) a
            WHERE json_extract(a.value, '$.key') = 'gently.event'
              AND json_extract(a.value, '$.value.stringValue') IN ('PermissionRequest', 'PermissionDenied')
          )
        ) THEN 1 ELSE 0 END
      - CASE WHEN OLD.tool_name IS NOT NULL AND NOT (
          COALESCE(OLD.attrs_json, '') LIKE '%Permission%' AND EXISTS (
            SELECT 1 FROM json_each(COALESCE(OLD.attrs_json, '[]')) a
            WHERE json_extract(a.value, '$.key') = 'gently.event'
              AND json_extract(a.value, '$.value.stringValue') IN ('PermissionRequest', 'PermissionDenied')
          )
        ) THEN 1 ELSE 0 END,
    error_count = error_count
      + CASE WHEN NEW.status = 2 AND NEW.tool_name IS NOT NULL AND NOT (
          COALESCE(NEW.attrs_json, '') LIKE '%Permission%' AND EXISTS (
            SELECT 1 FROM json_each(COALESCE(NEW.attrs_json, '[]')) a
            WHERE json_extract(a.value, '$.key') = 'gently.event'
              AND json_extract(a.value, '$.value.stringValue') IN ('PermissionRequest', 'PermissionDenied')
          )
        ) THEN 1 ELSE 0 END
      - CASE WHEN OLD.status = 2 AND OLD.tool_name IS NOT NULL AND NOT (
          COALESCE(OLD.attrs_json, '') LIKE '%Permission%' AND EXISTS (
            SELECT 1 FROM json_each(COALESCE(OLD.attrs_json, '[]')) a
            WHERE json_extract(a.value, '$.key') = 'gently.event'
              AND json_extract(a.value, '$.value.stringValue') IN ('PermissionRequest', 'PermissionDenied')
          )
        ) THEN 1 ELSE 0 END,
    turn_count = CASE
      WHEN OLD.turn_id IS NOT NEW.turn_id
      THEN (SELECT COUNT(*) FROM trace_turns WHERE tenant_id = NEW.tenant_id AND trace_id = NEW.trace_id)
      ELSE turn_count
    END,
    subagent_count = subagent_count
      + CASE WHEN NEW.name LIKE 'agent:%' THEN 1 ELSE 0 END
      - CASE WHEN OLD.name LIKE 'agent:%' THEN 1 ELSE 0 END
  WHERE tenant_id = NEW.tenant_id AND trace_id = NEW.trace_id;

  -- If an out-of-band UPDATE shrank the trace's min/max start or end, recompute bounds via index seek.
  UPDATE trace_summaries
  SET
    min_start_key = (SELECT CASE WHEN substr(start_unix_nano, 1, 1) = '-' THEN '0:' || printf('%09d', 999999999 - length(start_unix_nano)) || ':' || replace(replace(replace(replace(replace(replace(replace(replace(replace(replace(start_unix_nano,'0','z'),'1','y'),'2','x'),'3','w'),'4','v'),'5','u'),'6','t'),'7','s'),'8','r'),'9','q') ELSE '1:' || printf('%09d', length(start_unix_nano)) || ':' || start_unix_nano END FROM spans WHERE tenant_id = NEW.tenant_id AND trace_id = NEW.trace_id ORDER BY (CASE WHEN substr(start_unix_nano, 1, 1) = '-' THEN '0:' || printf('%09d', 999999999 - length(start_unix_nano)) || ':' || replace(replace(replace(replace(replace(replace(replace(replace(replace(replace(start_unix_nano,'0','z'),'1','y'),'2','x'),'3','w'),'4','v'),'5','u'),'6','t'),'7','s'),'8','r'),'9','q') ELSE '1:' || printf('%09d', length(start_unix_nano)) || ':' || start_unix_nano END) ASC LIMIT 1),
    start_unix_nano = (SELECT start_unix_nano FROM spans WHERE tenant_id = NEW.tenant_id AND trace_id = NEW.trace_id ORDER BY (CASE WHEN substr(start_unix_nano, 1, 1) = '-' THEN '0:' || printf('%09d', 999999999 - length(start_unix_nano)) || ':' || replace(replace(replace(replace(replace(replace(replace(replace(replace(replace(start_unix_nano,'0','z'),'1','y'),'2','x'),'3','w'),'4','v'),'5','u'),'6','t'),'7','s'),'8','r'),'9','q') ELSE '1:' || printf('%09d', length(start_unix_nano)) || ':' || start_unix_nano END) ASC LIMIT 1),
    max_start_key = (SELECT CASE WHEN substr(start_unix_nano, 1, 1) = '-' THEN '0:' || printf('%09d', 999999999 - length(start_unix_nano)) || ':' || replace(replace(replace(replace(replace(replace(replace(replace(replace(replace(start_unix_nano,'0','z'),'1','y'),'2','x'),'3','w'),'4','v'),'5','u'),'6','t'),'7','s'),'8','r'),'9','q') ELSE '1:' || printf('%09d', length(start_unix_nano)) || ':' || start_unix_nano END FROM spans WHERE tenant_id = NEW.tenant_id AND trace_id = NEW.trace_id ORDER BY (CASE WHEN substr(start_unix_nano, 1, 1) = '-' THEN '0:' || printf('%09d', 999999999 - length(start_unix_nano)) || ':' || replace(replace(replace(replace(replace(replace(replace(replace(replace(replace(start_unix_nano,'0','z'),'1','y'),'2','x'),'3','w'),'4','v'),'5','u'),'6','t'),'7','s'),'8','r'),'9','q') ELSE '1:' || printf('%09d', length(start_unix_nano)) || ':' || start_unix_nano END) DESC LIMIT 1)
  WHERE OLD.start_unix_nano IS NOT NEW.start_unix_nano
    AND tenant_id = NEW.tenant_id AND trace_id = NEW.trace_id
    AND (OLD.start_unix_nano = start_unix_nano
         OR (CASE WHEN substr(OLD.start_unix_nano, 1, 1) = '-' THEN '0:' || printf('%09d', 999999999 - length(OLD.start_unix_nano)) || ':' || replace(replace(replace(replace(replace(replace(replace(replace(replace(replace(OLD.start_unix_nano,'0','z'),'1','y'),'2','x'),'3','w'),'4','v'),'5','u'),'6','t'),'7','s'),'8','r'),'9','q') ELSE '1:' || printf('%09d', length(OLD.start_unix_nano)) || ':' || OLD.start_unix_nano END) = max_start_key);

  UPDATE trace_summaries
  SET
    last_activity_key = (SELECT MAX(CASE WHEN substr(COALESCE(NULLIF(end_unix_nano, ''), start_unix_nano), 1, 1) = '-' THEN '0:' || printf('%09d', 999999999 - length(COALESCE(NULLIF(end_unix_nano, ''), start_unix_nano))) || ':' || replace(replace(replace(replace(replace(replace(replace(replace(replace(replace(COALESCE(NULLIF(end_unix_nano, ''), start_unix_nano),'0','z'),'1','y'),'2','x'),'3','w'),'4','v'),'5','u'),'6','t'),'7','s'),'8','r'),'9','q') ELSE '1:' || printf('%09d', length(COALESCE(NULLIF(end_unix_nano, ''), start_unix_nano))) || ':' || COALESCE(NULLIF(end_unix_nano, ''), start_unix_nano) END) FROM spans WHERE tenant_id = NEW.tenant_id AND trace_id = NEW.trace_id),
    last_activity_unix_nano = replace(replace(replace(replace(replace(replace(replace(replace(replace(replace(SUBSTR((SELECT MAX(CASE WHEN substr(COALESCE(NULLIF(end_unix_nano, ''), start_unix_nano), 1, 1) = '-' THEN '0:' || printf('%09d', 999999999 - length(COALESCE(NULLIF(end_unix_nano, ''), start_unix_nano))) || ':' || replace(replace(replace(replace(replace(replace(replace(replace(replace(replace(COALESCE(NULLIF(end_unix_nano, ''), start_unix_nano),'0','z'),'1','y'),'2','x'),'3','w'),'4','v'),'5','u'),'6','t'),'7','s'),'8','r'),'9','q') ELSE '1:' || printf('%09d', length(COALESCE(NULLIF(end_unix_nano, ''), start_unix_nano))) || ':' || COALESCE(NULLIF(end_unix_nano, ''), start_unix_nano) END) FROM spans WHERE tenant_id = NEW.tenant_id AND trace_id = NEW.trace_id), 13),'z','0'),'y','1'),'x','2'),'w','3'),'v','4'),'u','5'),'t','6'),'s','7'),'r','8'),'q','9')
  WHERE COALESCE(NULLIF(OLD.end_unix_nano, ''), OLD.start_unix_nano) IS NOT COALESCE(NULLIF(NEW.end_unix_nano, ''), NEW.start_unix_nano)
    AND tenant_id = NEW.tenant_id AND trace_id = NEW.trace_id
    AND COALESCE(NULLIF(OLD.end_unix_nano, ''), OLD.start_unix_nano) = last_activity_unix_nano;

  UPDATE trace_summaries
  SET cwd = (
    SELECT json_extract(a.value, '$.value.stringValue')
    FROM json_each(COALESCE(
      NEW.resource_json,
      (SELECT sr.resource_json FROM span_resources sr
       WHERE sr.id = NEW.resource_id AND sr.tenant_id = NEW.tenant_id AND sr.device_id = NEW.source_device_id),
      '[]'
    )) a
    WHERE json_extract(a.value, '$.key') = 'gently.cwd'
      AND NULLIF(json_extract(a.value, '$.value.stringValue'), '') IS NOT NULL
    LIMIT 1
  )
  WHERE tenant_id = NEW.tenant_id AND trace_id = NEW.trace_id AND cwd IS NULL;
END;

CREATE TRIGGER IF NOT EXISTS trace_summaries_on_delete AFTER DELETE ON spans
BEGIN
  UPDATE trace_turns
  SET span_count = span_count - 1
  WHERE OLD.turn_id IS NOT NULL
    AND tenant_id = OLD.tenant_id AND trace_id = OLD.trace_id AND turn_id = OLD.turn_id;
  DELETE FROM trace_turns
  WHERE OLD.turn_id IS NOT NULL
    AND tenant_id = OLD.tenant_id AND trace_id = OLD.trace_id AND turn_id = OLD.turn_id AND span_count <= 0;

  UPDATE trace_summaries
  SET
    span_count = span_count - 1,
    tool_count = tool_count - CASE WHEN OLD.tool_name IS NOT NULL AND NOT (
      COALESCE(OLD.attrs_json, '') LIKE '%Permission%' AND EXISTS (
        SELECT 1 FROM json_each(COALESCE(OLD.attrs_json, '[]')) a
        WHERE json_extract(a.value, '$.key') = 'gently.event'
          AND json_extract(a.value, '$.value.stringValue') IN ('PermissionRequest', 'PermissionDenied')
      )
    ) THEN 1 ELSE 0 END,
    error_count = error_count - CASE WHEN OLD.status = 2 AND OLD.tool_name IS NOT NULL AND NOT (
      COALESCE(OLD.attrs_json, '') LIKE '%Permission%' AND EXISTS (
        SELECT 1 FROM json_each(COALESCE(OLD.attrs_json, '[]')) a
        WHERE json_extract(a.value, '$.key') = 'gently.event'
          AND json_extract(a.value, '$.value.stringValue') IN ('PermissionRequest', 'PermissionDenied')
      )
    ) THEN 1 ELSE 0 END,
    turn_count = (SELECT COUNT(*) FROM trace_turns WHERE tenant_id = OLD.tenant_id AND trace_id = OLD.trace_id),
    subagent_count = subagent_count - CASE WHEN OLD.name LIKE 'agent:%' THEN 1 ELSE 0 END
  WHERE tenant_id = OLD.tenant_id AND trace_id = OLD.trace_id;

  DELETE FROM trace_summaries WHERE tenant_id = OLD.tenant_id AND trace_id = OLD.trace_id AND span_count <= 0;

  UPDATE trace_summaries
  SET
    session_id = (SELECT MAX(session_id) FROM spans WHERE tenant_id = OLD.tenant_id AND trace_id = OLD.trace_id),
    harness = (SELECT MAX(harness) FROM spans WHERE tenant_id = OLD.tenant_id AND trace_id = OLD.trace_id),
    device_id = (SELECT MIN(source_device_id) FROM spans WHERE tenant_id = OLD.tenant_id AND trace_id = OLD.trace_id),
    min_start_key = (SELECT CASE WHEN substr(start_unix_nano, 1, 1) = '-' THEN '0:' || printf('%09d', 999999999 - length(start_unix_nano)) || ':' || replace(replace(replace(replace(replace(replace(replace(replace(replace(replace(start_unix_nano,'0','z'),'1','y'),'2','x'),'3','w'),'4','v'),'5','u'),'6','t'),'7','s'),'8','r'),'9','q') ELSE '1:' || printf('%09d', length(start_unix_nano)) || ':' || start_unix_nano END FROM spans WHERE tenant_id = OLD.tenant_id AND trace_id = OLD.trace_id ORDER BY (CASE WHEN substr(start_unix_nano, 1, 1) = '-' THEN '0:' || printf('%09d', 999999999 - length(start_unix_nano)) || ':' || replace(replace(replace(replace(replace(replace(replace(replace(replace(replace(start_unix_nano,'0','z'),'1','y'),'2','x'),'3','w'),'4','v'),'5','u'),'6','t'),'7','s'),'8','r'),'9','q') ELSE '1:' || printf('%09d', length(start_unix_nano)) || ':' || start_unix_nano END) ASC LIMIT 1),
    start_unix_nano = (SELECT start_unix_nano FROM spans WHERE tenant_id = OLD.tenant_id AND trace_id = OLD.trace_id ORDER BY (CASE WHEN substr(start_unix_nano, 1, 1) = '-' THEN '0:' || printf('%09d', 999999999 - length(start_unix_nano)) || ':' || replace(replace(replace(replace(replace(replace(replace(replace(replace(replace(start_unix_nano,'0','z'),'1','y'),'2','x'),'3','w'),'4','v'),'5','u'),'6','t'),'7','s'),'8','r'),'9','q') ELSE '1:' || printf('%09d', length(start_unix_nano)) || ':' || start_unix_nano END) ASC LIMIT 1),
    max_start_key = (SELECT CASE WHEN substr(start_unix_nano, 1, 1) = '-' THEN '0:' || printf('%09d', 999999999 - length(start_unix_nano)) || ':' || replace(replace(replace(replace(replace(replace(replace(replace(replace(replace(start_unix_nano,'0','z'),'1','y'),'2','x'),'3','w'),'4','v'),'5','u'),'6','t'),'7','s'),'8','r'),'9','q') ELSE '1:' || printf('%09d', length(start_unix_nano)) || ':' || start_unix_nano END FROM spans WHERE tenant_id = OLD.tenant_id AND trace_id = OLD.trace_id ORDER BY (CASE WHEN substr(start_unix_nano, 1, 1) = '-' THEN '0:' || printf('%09d', 999999999 - length(start_unix_nano)) || ':' || replace(replace(replace(replace(replace(replace(replace(replace(replace(replace(start_unix_nano,'0','z'),'1','y'),'2','x'),'3','w'),'4','v'),'5','u'),'6','t'),'7','s'),'8','r'),'9','q') ELSE '1:' || printf('%09d', length(start_unix_nano)) || ':' || start_unix_nano END) DESC LIMIT 1),
    last_activity_key = (SELECT MAX(CASE WHEN substr(COALESCE(NULLIF(end_unix_nano, ''), start_unix_nano), 1, 1) = '-' THEN '0:' || printf('%09d', 999999999 - length(COALESCE(NULLIF(end_unix_nano, ''), start_unix_nano))) || ':' || replace(replace(replace(replace(replace(replace(replace(replace(replace(replace(COALESCE(NULLIF(end_unix_nano, ''), start_unix_nano),'0','z'),'1','y'),'2','x'),'3','w'),'4','v'),'5','u'),'6','t'),'7','s'),'8','r'),'9','q') ELSE '1:' || printf('%09d', length(COALESCE(NULLIF(end_unix_nano, ''), start_unix_nano))) || ':' || COALESCE(NULLIF(end_unix_nano, ''), start_unix_nano) END) FROM spans WHERE tenant_id = OLD.tenant_id AND trace_id = OLD.trace_id),
    last_activity_unix_nano = replace(replace(replace(replace(replace(replace(replace(replace(replace(replace(SUBSTR((SELECT MAX(CASE WHEN substr(COALESCE(NULLIF(end_unix_nano, ''), start_unix_nano), 1, 1) = '-' THEN '0:' || printf('%09d', 999999999 - length(COALESCE(NULLIF(end_unix_nano, ''), start_unix_nano))) || ':' || replace(replace(replace(replace(replace(replace(replace(replace(replace(replace(COALESCE(NULLIF(end_unix_nano, ''), start_unix_nano),'0','z'),'1','y'),'2','x'),'3','w'),'4','v'),'5','u'),'6','t'),'7','s'),'8','r'),'9','q') ELSE '1:' || printf('%09d', length(COALESCE(NULLIF(end_unix_nano, ''), start_unix_nano))) || ':' || COALESCE(NULLIF(end_unix_nano, ''), start_unix_nano) END) FROM spans WHERE tenant_id = OLD.tenant_id AND trace_id = OLD.trace_id), 13),'z','0'),'y','1'),'x','2'),'w','3'),'v','4'),'u','5'),'t','6'),'s','7'),'r','8'),'q','9')
  WHERE tenant_id = OLD.tenant_id AND trace_id = OLD.trace_id;
END;
