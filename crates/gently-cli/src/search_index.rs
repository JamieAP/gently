//! Optional, strictly local, owner-only (`0600`) SQLite FTS5 search index
//! (`<state_dir>/search.db`). Never synced to the collector and never created
//! automatically; populated only when the owner runs `gently index`.

use crate::explore::{
    extract_searchable_text, extract_span_files, format_iso_utc, now_unix_nanos, tool_category,
    ContentSearchRequest,
};
use crate::query_client::{QueryClient, RawMode, SpanRow, TraceFilters};
use anyhow::{Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

const SEARCH_DB_FILE: &str = "search.db";

pub fn db_path(state_dir: &Path) -> PathBuf {
    state_dir.join(SEARCH_DB_FILE)
}

pub fn exists(state_dir: &Path) -> bool {
    let path = db_path(state_dir);
    std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_file())
}

fn open_connection(state_dir: &Path, create: bool) -> Result<Connection> {
    let path = db_path(state_dir);
    if !create && !exists(state_dir) {
        anyhow::bail!("local search index does not exist; run `gently index` to build it");
    }
    if create {
        std::fs::create_dir_all(state_dir)?;
    }
    // Never follow symlinks or hardlinks on a local plaintext index.
    if let Ok(meta) = std::fs::symlink_metadata(&path) {
        anyhow::ensure!(
            meta.is_file() && !meta.file_type().is_symlink(),
            "search.db must be a regular file"
        );
    }
    #[cfg(unix)]
    if create && !path.exists() {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&path)?;
    }
    let conn = Connection::open(&path).context("open local search index")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    if create {
        init_schema(&conn)?;
    }
    Ok(conn)
}

fn init_schema(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         CREATE TABLE IF NOT EXISTS indexed_spans (
           rowid INTEGER PRIMARY KEY AUTOINCREMENT,
           tenant_id TEXT NOT NULL,
           span_id TEXT NOT NULL,
           trace_id TEXT NOT NULL,
           session_id TEXT,
           turn_id TEXT,
           harness TEXT,
           cwd TEXT,
           name TEXT NOT NULL,
           tool_name TEXT,
           tool_category TEXT,
           status INTEGER NOT NULL,
           start_unix_nano TEXT NOT NULL,
           start_iso TEXT,
           touched_files TEXT NOT NULL DEFAULT '',
           content_text TEXT NOT NULL DEFAULT '',
           UNIQUE(tenant_id, span_id)
         );
         CREATE INDEX IF NOT EXISTS idx_indexed_spans_tenant_trace
           ON indexed_spans(tenant_id, trace_id);
         CREATE INDEX IF NOT EXISTS idx_indexed_spans_tenant_start
           ON indexed_spans(tenant_id, start_unix_nano);
         CREATE VIRTUAL TABLE IF NOT EXISTS spans_fts USING fts5(
           content_text,
           touched_files,
           tool_name,
           cwd,
           content='indexed_spans',
           content_rowid='rowid',
           tokenize='unicode61'
         );
         CREATE TRIGGER IF NOT EXISTS indexed_spans_ai AFTER INSERT ON indexed_spans BEGIN
           INSERT INTO spans_fts(rowid, content_text, touched_files, tool_name, cwd)
           VALUES (new.rowid, new.content_text, new.touched_files, COALESCE(new.tool_name, ''), COALESCE(new.cwd, ''));
         END;
         CREATE TRIGGER IF NOT EXISTS indexed_spans_ad AFTER DELETE ON indexed_spans BEGIN
           INSERT INTO spans_fts(spans_fts, rowid, content_text, touched_files, tool_name, cwd)
           VALUES ('delete', old.rowid, old.content_text, old.touched_files, COALESCE(old.tool_name, ''), COALESCE(old.cwd, ''));
         END;
         CREATE TRIGGER IF NOT EXISTS indexed_spans_au AFTER UPDATE ON indexed_spans BEGIN
           INSERT INTO spans_fts(spans_fts, rowid, content_text, touched_files, tool_name, cwd)
           VALUES ('delete', old.rowid, old.content_text, old.touched_files, COALESCE(old.tool_name, ''), COALESCE(old.cwd, ''));
           INSERT INTO spans_fts(rowid, content_text, touched_files, tool_name, cwd)
           VALUES (new.rowid, new.content_text, new.touched_files, COALESCE(new.tool_name, ''), COALESCE(new.cwd, ''));
         END;
         CREATE TABLE IF NOT EXISTS index_meta (
           key TEXT PRIMARY KEY,
           value TEXT NOT NULL
         );",
    )?;
    Ok(())
}

pub struct IndexOptions {
    pub harness: Option<String>,
    pub cwd: Option<String>,
    pub since: Option<String>,
    pub until: Option<String>,
    pub limit: u32,
    pub rebuild: bool,
}

pub struct IndexSummary {
    pub traces_indexed: usize,
    pub spans_indexed: usize,
    pub total_spans: i64,
    pub total_traces: i64,
    pub db_path: PathBuf,
}

pub async fn index_sessions(
    client: &QueryClient,
    state_dir: &Path,
    tenant_id: &str,
    opts: &IndexOptions,
) -> Result<IndexSummary> {
    if opts.rebuild {
        clear(state_dir)?;
    }
    let traces = client
        .traces(&TraceFilters {
            limit: Some(opts.limit.clamp(1, 1000)),
            harness: opts.harness.clone(),
            cwd: opts.cwd.clone(),
            since: opts.since.clone(),
            until: opts.until.clone(),
            order: Some("last_activity_desc".into()),
            ..Default::default()
        })
        .await?;

    let mut conn = open_connection(state_dir, true)?;
    let mut traces_indexed = 0usize;
    let mut spans_indexed = 0usize;

    for trace in &traces {
        let rows = match client.trace(&trace.trace_id, RawMode::Resolve).await {
            Ok(rows) => rows,
            Err(err) => {
                // Propagate permission/reader errors immediately instead of silently skipping.
                if err
                    .downcast_ref::<crate::query_client::QueryFailure>()
                    .is_some()
                {
                    return Err(err);
                }
                continue;
            }
        };
        let tx = conn.transaction()?;
        for row in &rows {
            if upsert_span(&tx, tenant_id, trace.cwd.as_deref(), row)? {
                spans_indexed += 1;
            }
        }
        tx.commit()?;
        traces_indexed += 1;
    }

    let now = now_unix_nanos().to_string();
    conn.execute(
        "INSERT INTO index_meta(key, value) VALUES ('last_indexed_unix_nano', ?1)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![now],
    )?;

    let (total_spans, total_traces) = counts(&conn, tenant_id)?;
    Ok(IndexSummary {
        traces_indexed,
        spans_indexed,
        total_spans,
        total_traces,
        db_path: db_path(state_dir),
    })
}

fn upsert_span(
    conn: &Connection,
    tenant_id: &str,
    trace_cwd: Option<&str>,
    row: &SpanRow,
) -> Result<bool> {
    let content = extract_searchable_text(row);
    let files: Vec<String> = extract_span_files(row)
        .into_iter()
        .map(|(p, _, _)| p)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let touched_files = files.join("\n");
    if content.is_empty() && touched_files.is_empty() {
        return Ok(false);
    }
    let cwd = row
        .resource_attr("gently.cwd")
        .or_else(|| trace_cwd.map(str::to_string));
    let category = row.tool_name.as_deref().map(tool_category);
    let start_iso = format_iso_utc(&row.start_unix_nano);

    conn.execute(
        "INSERT INTO indexed_spans (
           tenant_id, span_id, trace_id, session_id, turn_id, harness, cwd,
           name, tool_name, tool_category, status, start_unix_nano, start_iso,
           touched_files, content_text
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)
         ON CONFLICT(tenant_id, span_id) DO UPDATE SET
           session_id = excluded.session_id,
           turn_id = excluded.turn_id,
           harness = excluded.harness,
           cwd = COALESCE(excluded.cwd, indexed_spans.cwd),
           name = excluded.name,
           tool_name = excluded.tool_name,
           tool_category = excluded.tool_category,
           status = excluded.status,
           start_unix_nano = excluded.start_unix_nano,
           start_iso = excluded.start_iso,
           touched_files = excluded.touched_files,
           content_text = excluded.content_text",
        params![
            tenant_id,
            row.span_id,
            row.trace_id,
            row.session_id,
            row.turn_id,
            row.harness,
            cwd,
            row.name,
            row.tool_name,
            category,
            row.status,
            row.start_unix_nano,
            start_iso,
            touched_files,
            content,
        ],
    )?;
    Ok(true)
}

fn counts(conn: &Connection, tenant_id: &str) -> Result<(i64, i64)> {
    let total_spans: i64 = conn.query_row(
        "SELECT COUNT(*) FROM indexed_spans WHERE tenant_id = ?1",
        params![tenant_id],
        |r| r.get(0),
    )?;
    let total_traces: i64 = conn.query_row(
        "SELECT COUNT(DISTINCT trace_id) FROM indexed_spans WHERE tenant_id = ?1",
        params![tenant_id],
        |r| r.get(0),
    )?;
    Ok((total_spans, total_traces))
}

pub fn status(state_dir: &Path, tenant_id: &str) -> Result<Value> {
    let path = db_path(state_dir);
    if !exists(state_dir) {
        return Ok(json!({
            "exists": false,
            "path": path.display().to_string(),
        }));
    }
    let conn = open_connection(state_dir, false)?;
    let (total_spans, total_traces) = counts(&conn, tenant_id)?;
    let last_indexed: Option<String> = conn
        .query_row(
            "SELECT value FROM index_meta WHERE key = 'last_indexed_unix_nano'",
            [],
            |r| r.get(0),
        )
        .optional()?;
    let bytes = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
    Ok(json!({
        "exists": true,
        "path": path.display().to_string(),
        "bytes": bytes,
        "spans": total_spans,
        "traces": total_traces,
        "last_indexed_iso": last_indexed.as_deref().and_then(format_iso_utc),
    }))
}

pub fn clear(state_dir: &Path) -> Result<()> {
    for suffix in ["", "-wal", "-shm"] {
        let p = state_dir.join(format!("{SEARCH_DB_FILE}{suffix}"));
        if std::fs::symlink_metadata(&p).is_ok() {
            let _ = std::fs::remove_file(&p);
        }
    }
    Ok(())
}

/// Convert arbitrary user query text into a safe SQLite FTS5 MATCH expression.
/// Each whitespace-separated token is quoted (escaping internal quotes); a
/// trailing `*` enables prefix matching (`token*`).
pub fn sanitize_fts_query(raw: &str) -> Option<String> {
    let mut terms = Vec::new();
    for token in raw.split_whitespace().take(16) {
        let prefix = token.ends_with('*') && token.len() > 1;
        let core = if prefix {
            &token[..token.len() - 1]
        } else {
            token
        };
        let cleaned = core.replace('"', "");
        if cleaned.is_empty() {
            continue;
        }
        if prefix {
            terms.push(format!("\"{cleaned}\"*"));
        } else {
            terms.push(format!("\"{cleaned}\""));
        }
    }
    if terms.is_empty() {
        None
    } else {
        Some(terms.join(" "))
    }
}

pub fn search_fts(state_dir: &Path, tenant_id: &str, req: &ContentSearchRequest) -> Result<Value> {
    let fts_expr =
        sanitize_fts_query(&req.query).ok_or(crate::explore::ExploreError::EmptyQuery)?;
    let conn = open_connection(state_dir, false)?;

    let mut clauses = vec![
        "s.tenant_id = ?1".to_string(),
        "spans_fts MATCH ?2".to_string(),
    ];
    let mut bindings: Vec<rusqlite::types::Value> = vec![
        rusqlite::types::Value::Text(tenant_id.to_string()),
        rusqlite::types::Value::Text(fts_expr),
    ];

    let mut push_eq = |col: &str, val: Option<&str>| {
        if let Some(v) = val.filter(|s| !s.is_empty()) {
            bindings.push(rusqlite::types::Value::Text(v.to_string()));
            clauses.push(format!("s.{col} = ?{}", bindings.len()));
        }
    };
    push_eq("trace_id", req.trace_id.as_deref());
    push_eq("session_id", req.session_id.as_deref());
    push_eq("harness", req.harness.as_deref());
    if let Some(cwd) = req.cwd.as_deref().filter(|s| !s.is_empty()) {
        bindings.push(rusqlite::types::Value::Text(cwd.to_lowercase()));
        clauses.push(format!(
            "INSTR(LOWER(COALESCE(s.cwd, '')), ?{}) > 0",
            bindings.len()
        ));
    }
    if let Some(tool) = req.tool_name.as_deref().filter(|s| !s.is_empty()) {
        let terms: Vec<_> = tool
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .take(16)
            .collect();
        if !terms.is_empty() {
            let mut sub = Vec::new();
            for term in terms {
                if term.contains('*') {
                    let escaped = term
                        .replace('\\', "\\\\")
                        .replace('%', "\\%")
                        .replace('_', "\\_")
                        .replace('*', "%")
                        .to_lowercase();
                    bindings.push(rusqlite::types::Value::Text(escaped));
                    sub.push(format!(
                        "LOWER(COALESCE(s.tool_name, '')) LIKE ?{} ESCAPE '\\'",
                        bindings.len()
                    ));
                } else {
                    bindings.push(rusqlite::types::Value::Text(term.to_lowercase()));
                    sub.push(format!(
                        "LOWER(COALESCE(s.tool_name, '')) = ?{}",
                        bindings.len()
                    ));
                }
            }
            clauses.push(format!("({})", sub.join(" OR ")));
        }
    }
    if let Some(cat) = req.tool_category.as_deref().filter(|s| !s.is_empty()) {
        let cats: Vec<_> = cat
            .split(',')
            .map(|c| c.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .take(8)
            .collect();
        if !cats.is_empty() {
            let mut placeholders = Vec::new();
            for c in cats {
                bindings.push(rusqlite::types::Value::Text(c));
                placeholders.push(format!("?{}", bindings.len()));
            }
            clauses.push(format!("s.tool_category IN ({})", placeholders.join(", ")));
        }
    }
    if let Some(status) = req.status.as_deref().and_then(|s| s.parse::<i64>().ok()) {
        bindings.push(rusqlite::types::Value::Integer(status));
        clauses.push(format!("s.status = ?{}", bindings.len()));
    }
    if let Some(since) = req.since.as_deref().filter(|s| !s.is_empty()) {
        bindings.push(rusqlite::types::Value::Text(since.to_string()));
        clauses.push(format!("s.start_unix_nano >= ?{}", bindings.len()));
    }
    if let Some(until) = req.until.as_deref().filter(|s| !s.is_empty()) {
        bindings.push(rusqlite::types::Value::Text(until.to_string()));
        clauses.push(format!("s.start_unix_nano <= ?{}", bindings.len()));
    }

    bindings.push(rusqlite::types::Value::Integer(req.limit as i64));
    let limit_idx = bindings.len();

    let sql = format!(
        "SELECT s.trace_id, s.session_id, s.turn_id, s.span_id, s.harness,
                s.name, s.tool_name, s.tool_category, s.cwd, s.start_iso,
                s.touched_files,
                snippet(spans_fts, 0, '[', ']', '…', 24) AS content_snippet,
                snippet(spans_fts, 1, '[', ']', '…', 16) AS file_snippet,
                bm25(spans_fts) AS rank
         FROM spans_fts
         JOIN indexed_spans s ON s.rowid = spans_fts.rowid
         WHERE {}
         ORDER BY rank ASC, s.start_unix_nano DESC
         LIMIT ?{}",
        clauses.join(" AND "),
        limit_idx
    );

    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query(rusqlite::params_from_iter(bindings.iter()))?;
    let mut matches = Vec::new();
    while let Some(r) = rows.next()? {
        let content_snip: String = r.get(11)?;
        let file_snip: String = r.get(12)?;
        let (field, snippet) = if content_snip.contains('[') || file_snip.is_empty() {
            ("content", content_snip)
        } else {
            ("touched_files", file_snip)
        };
        let touched_raw: String = r.get(10)?;
        let touched: Vec<&str> = touched_raw.lines().filter(|l| !l.is_empty()).collect();
        let mut item = json!({
            "trace_id": r.get::<_, String>(0)?,
            "session_id": r.get::<_, Option<String>>(1)?,
            "turn_id": r.get::<_, Option<String>>(2)?,
            "span_id": r.get::<_, String>(3)?,
            "harness": r.get::<_, Option<String>>(4)?,
            "name": r.get::<_, String>(5)?,
            "tool_name": r.get::<_, Option<String>>(6)?,
            "tool_category": r.get::<_, Option<String>>(7)?,
            "cwd": r.get::<_, Option<String>>(8)?,
            "start_iso": r.get::<_, Option<String>>(9)?,
            "field": field,
            "snippet": snippet.replace(['\n', '\r', '\t'], " "),
            "rank": r.get::<_, f64>(13)?,
        });
        if !touched.is_empty() {
            item["touched_files"] = json!(touched);
        }
        matches.push(item);
    }

    let last_indexed: Option<String> = conn
        .query_row(
            "SELECT value FROM index_meta WHERE key = 'last_indexed_unix_nano'",
            [],
            |r| r.get(0),
        )
        .optional()?;
    let (total_spans, total_traces) = counts(&conn, tenant_id)?;

    Ok(json!({
        "source": "local_fts_index",
        "query": req.query,
        "index_spans": total_spans,
        "index_traces": total_traces,
        "last_indexed_iso": last_indexed.as_deref().and_then(format_iso_utc),
        "match_count": matches.len(),
        "matches": matches,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_span(
        span_id: &str,
        trace_id: &str,
        tool: &str,
        input: &str,
        output: &str,
    ) -> SpanRow {
        SpanRow {
            span_id: span_id.into(),
            trace_id: trace_id.into(),
            parent_span_id: None,
            name: format!("tool:{tool}"),
            kind: 1,
            start_unix_nano: "1700000100000000000".into(),
            end_unix_nano: Some("1700000101000000000".into()),
            status: 0,
            session_id: Some("sess-1".into()),
            harness: Some("antigravity".into()),
            tool_name: Some(tool.into()),
            tool_use_id: None,
            turn_id: Some("turn-1".into()),
            resource_json: Some(
                r#"[{"key":"gently.cwd","value":{"stringValue":"/workspace/gently"}}]"#.into(),
            ),
            attrs_json: Some(
                json!([
                    {"key": "gently.tool_input", "value": {"stringValue": input}},
                    {"key": "gently.tool_output", "value": {"stringValue": output}}
                ])
                .to_string(),
            ),
            effective_start_unix_nano: None,
            effective_end_unix_nano: None,
        }
    }

    #[test]
    fn fts_index_ranks_matches_filters_metadata_and_isolates_tenants() {
        let dir = tempfile::tempdir().unwrap();
        let conn = open_connection(dir.path(), true).unwrap();
        let s1 = sample_span(
            "sp-1",
            "tr-1",
            "edit_file",
            r#"{"Path":"/workspace/gently/src/json_fidelity.rs"}"#,
            "Replaced RawValue with RFC 8259 parser to fix RUSTSEC-2026-0620",
        );
        let s2 = sample_span(
            "sp-2",
            "tr-2",
            "run_command",
            r#"{"CommandLine":"wrangler deploy"}"#,
            "Deployed worker to Cloudflare D1",
        );
        assert!(upsert_span(&conn, "personal", Some("/workspace/gently"), &s1).unwrap());
        assert!(upsert_span(&conn, "personal", Some("/workspace/gently"), &s2).unwrap());
        assert!(upsert_span(&conn, "other-tenant", Some("/workspace/gently"), &s1).unwrap());
        drop(conn);

        // Special characters like hyphens and slashes work cleanly in FTS5
        let res = search_fts(
            dir.path(),
            "personal",
            &ContentSearchRequest {
                query: "RUSTSEC-2026-0620".into(),
                regex: false,
                case_sensitive: false,
                trace_id: None,
                session_id: None,
                harness: None,
                cwd: Some("gently".into()),
                tool_name: None,
                tool_category: Some("file_write".into()),
                status: None,
                since: None,
                until: None,
                limit: 10,
                max_spans: 100,
            },
        )
        .unwrap();
        assert_eq!(res["match_count"], 1);
        assert_eq!(res["matches"][0]["span_id"], "sp-1");
        assert_eq!(res["matches"][0]["source"], Value::Null);
        assert_eq!(res["source"], "local_fts_index");

        // Search by touched file path
        let by_file = search_fts(
            dir.path(),
            "personal",
            &ContentSearchRequest {
                query: "json_fidelity.rs".into(),
                regex: false,
                case_sensitive: false,
                trace_id: None,
                session_id: None,
                harness: None,
                cwd: None,
                tool_name: None,
                tool_category: None,
                status: None,
                since: None,
                until: None,
                limit: 10,
                max_spans: 100,
            },
        )
        .unwrap();
        assert_eq!(by_file["match_count"], 1);
        assert_eq!(by_file["matches"][0]["span_id"], "sp-1");

        // Tenant isolation
        let other = search_fts(
            dir.path(),
            "empty-tenant",
            &ContentSearchRequest {
                query: "wrangler".into(),
                regex: false,
                case_sensitive: false,
                trace_id: None,
                session_id: None,
                harness: None,
                cwd: None,
                tool_name: None,
                tool_category: None,
                status: None,
                since: None,
                until: None,
                limit: 10,
                max_spans: 100,
            },
        )
        .unwrap();
        assert_eq!(other["match_count"], 0);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(db_path(dir.path()))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }
    }
}
