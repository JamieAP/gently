-- Expression index on (tenant_id, turn_id, nanoKey(start_unix_nano))
-- matching worker/src/d1.ts for turn-scoped start queries.
CREATE INDEX IF NOT EXISTS idx_spans_turn_start_key ON spans(tenant_id, turn_id,
  (CASE WHEN substr(start_unix_nano, 1, 1) = '-' THEN '0:' || printf('%09d', 999999999 - length(start_unix_nano)) || ':' || replace(replace(replace(replace(replace(replace(replace(replace(replace(replace(start_unix_nano,'0','z'),'1','y'),'2','x'),'3','w'),'4','v'),'5','u'),'6','t'),'7','s'),'8','r'),'9','q') ELSE '1:' || printf('%09d', length(start_unix_nano)) || ':' || start_unix_nano END));
