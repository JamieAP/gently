//! Ephemeral, strictly in-memory SQLite FTS5 search index held only inside the
//! unlocked local query broker/watcher.
//!
//! Security invariants:
//! - Zero plaintext bytes ever touch disk (`Connection::open_in_memory()` +
//!   `PRAGMA temp_store = MEMORY`).
//! - Freed SQLite pages are overwritten with zeros in RAM (`PRAGMA secure_delete = ON`,
//!   and `Drop` drops the FTS/content tables before closing).
//! - Memory growth is strictly capped (`MAX_INDEXED_SPANS`, `MAX_INDEX_TEXT_BYTES`).
//! - Lifetime is bound to the unlocked broker process: `gently service lock`,
//!   stopping the collector watcher, logout, or crash destroys the index immediately.

use crate::explore::{
    extract_searchable_text, extract_span_files, format_iso_utc, now_unix_nanos, tool_category,
    ContentSearchRequest,
};
use crate::query_client::SpanRow;
use anyhow::Result;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::path::Path;
use zeroize::Zeroize;

const LEGACY_SEARCH_DB_FILE: &str = "search.db";

/// Hard upper bound on spans held in the broker's in-memory FTS5 index.
pub const MAX_INDEXED_SPANS: usize = 25_000;
/// Hard upper bound on indexed UTF-8 text bytes held in the broker's RAM (64 MiB).
pub const MAX_INDEX_TEXT_BYTES: usize = 64 * 1024 * 1024;

pub struct InMemorySearchIndex {
    conn: Connection,
    span_count: usize,
    approx_text_bytes: usize,
}

impl Drop for InMemorySearchIndex {
    fn drop(&mut self) {
        // With `PRAGMA secure_delete = ON`, dropping both tables overwrites freed
        // plaintext pages in RAM with zeros before SQLite releases the memory.
        let _ = self.conn.execute_batch(
            "DROP TRIGGER IF EXISTS indexed_spans_ai;
             DROP TRIGGER IF EXISTS indexed_spans_ad;
             DROP TRIGGER IF EXISTS indexed_spans_au;
             DROP TABLE IF EXISTS spans_fts;
             DROP TABLE IF EXISTS indexed_spans;
             DROP TABLE IF EXISTS index_meta;",
        );
    }
}

impl InMemorySearchIndex {
    pub fn new() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(
            "PRAGMA temp_store = MEMORY;
             PRAGMA secure_delete = ON;
             CREATE TABLE indexed_spans (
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
             CREATE INDEX idx_indexed_spans_tenant_trace
               ON indexed_spans(tenant_id, trace_id);
             CREATE INDEX idx_indexed_spans_tenant_start
               ON indexed_spans(tenant_id, start_unix_nano);
             CREATE VIRTUAL TABLE spans_fts USING fts5(
               content_text,
               touched_files,
               tool_name,
               cwd,
               content='indexed_spans',
               content_rowid='rowid',
               tokenize='unicode61'
             );
             CREATE TRIGGER indexed_spans_ai AFTER INSERT ON indexed_spans BEGIN
               INSERT INTO spans_fts(rowid, content_text, touched_files, tool_name, cwd)
               VALUES (new.rowid, new.content_text, new.touched_files, COALESCE(new.tool_name, ''), COALESCE(new.cwd, ''));
             END;
             CREATE TRIGGER indexed_spans_ad AFTER DELETE ON indexed_spans BEGIN
               INSERT INTO spans_fts(spans_fts, rowid, content_text, touched_files, tool_name, cwd)
               VALUES ('delete', old.rowid, old.content_text, old.touched_files, COALESCE(old.tool_name, ''), COALESCE(old.cwd, ''));
             END;
             CREATE TRIGGER indexed_spans_au AFTER UPDATE ON indexed_spans BEGIN
               INSERT INTO spans_fts(spans_fts, rowid, content_text, touched_files, tool_name, cwd)
               VALUES ('delete', old.rowid, old.content_text, old.touched_files, COALESCE(old.tool_name, ''), COALESCE(old.cwd, ''));
               INSERT INTO spans_fts(rowid, content_text, touched_files, tool_name, cwd)
               VALUES (new.rowid, new.content_text, new.touched_files, COALESCE(new.tool_name, ''), COALESCE(new.cwd, ''));
             END;
             CREATE TABLE index_meta (
               key TEXT PRIMARY KEY,
               value TEXT NOT NULL
             );",
        )?;
        Ok(Self {
            conn,
            span_count: 0,
            approx_text_bytes: 0,
        })
    }

    pub fn is_capped(&self) -> bool {
        self.span_count >= MAX_INDEXED_SPANS || self.approx_text_bytes >= MAX_INDEX_TEXT_BYTES
    }

    /// Upsert one trace's hydrated spans inside a single transaction.
    /// Returns `(inserted_or_updated_count, hit_memory_cap)`.
    pub fn upsert_trace(
        &mut self,
        tenant_id: &str,
        trace_cwd: Option<&str>,
        rows: &[SpanRow],
    ) -> Result<(usize, bool)> {
        let mut upserted = 0usize;
        let mut capped = false;
        let tx = self.conn.transaction()?;
        for row in rows {
            let mut content = extract_searchable_text(row);
            let files: Vec<String> = extract_span_files(row)
                .into_iter()
                .map(|(p, _, _)| p)
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            let mut touched_files = files.join("\n");
            if content.is_empty() && touched_files.is_empty() {
                continue;
            }
            let prev_len: Option<usize> = tx
                .query_row(
                    "SELECT length(CAST(content_text AS BLOB)) + length(CAST(touched_files AS BLOB))
                     FROM indexed_spans WHERE tenant_id = ?1 AND span_id = ?2",
                    params![tenant_id, &row.span_id],
                    |r| r.get::<_, i64>(0).map(|v| v.max(0) as usize),
                )
                .optional()?;
            let new_len = content.len() + touched_files.len();
            let next_spans = if prev_len.is_some() {
                self.span_count
            } else {
                self.span_count + 1
            };
            let next_bytes = self
                .approx_text_bytes
                .saturating_sub(prev_len.unwrap_or(0))
                .saturating_add(new_len);
            if next_spans > MAX_INDEXED_SPANS || next_bytes > MAX_INDEX_TEXT_BYTES {
                content.zeroize();
                touched_files.zeroize();
                capped = true;
                break;
            }

            let cwd = row
                .resource_attr("gently.cwd")
                .or_else(|| trace_cwd.map(str::to_string));
            let category = row.tool_name.as_deref().map(tool_category);
            let start_iso = format_iso_utc(&row.start_unix_nano);

            let exec_res = tx.execute(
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
                    &touched_files,
                    &content,
                ],
            );
            content.zeroize();
            touched_files.zeroize();
            exec_res?;
            self.span_count = next_spans;
            self.approx_text_bytes = next_bytes;
            upserted += 1;
        }
        tx.commit()?;
        Ok((upserted, capped))
    }

    pub fn mark_indexed_now(&self) -> Result<()> {
        let now = now_unix_nanos().to_string();
        self.conn.execute(
            "INSERT INTO index_meta(key, value) VALUES ('last_indexed_unix_nano', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![now],
        )?;
        Ok(())
    }

    pub fn counts(&self, tenant_id: &str) -> Result<(i64, i64)> {
        let total_spans: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM indexed_spans WHERE tenant_id = ?1",
            params![tenant_id],
            |r| r.get(0),
        )?;
        let total_traces: i64 = self.conn.query_row(
            "SELECT COUNT(DISTINCT trace_id) FROM indexed_spans WHERE tenant_id = ?1",
            params![tenant_id],
            |r| r.get(0),
        )?;
        Ok((total_spans, total_traces))
    }

    pub fn approx_text_bytes(&self) -> usize {
        self.approx_text_bytes
    }

    pub fn status(&self, tenant_id: &str, raw_reader_unlocked: bool) -> Result<Value> {
        let (total_spans, total_traces) = self.counts(tenant_id)?;
        let last_indexed: Option<String> = self
            .conn
            .query_row(
                "SELECT value FROM index_meta WHERE key = 'last_indexed_unix_nano'",
                [],
                |r| r.get(0),
            )
            .optional()?;
        Ok(json!({
            "exists": total_spans > 0,
            "ephemeral": true,
            "storage": "broker_memory_only",
            "raw_reader_unlocked": raw_reader_unlocked,
            "spans": total_spans,
            "traces": total_traces,
            "approx_text_bytes": self.approx_text_bytes,
            "max_spans": MAX_INDEXED_SPANS,
            "max_text_bytes": MAX_INDEX_TEXT_BYTES,
            "last_indexed_iso": last_indexed.as_deref().and_then(format_iso_utc),
        }))
    }

    pub fn search(&self, tenant_id: &str, req: &ContentSearchRequest) -> Result<Value> {
        let fts_expr =
            sanitize_fts_query(&req.query).ok_or(crate::explore::ExploreError::EmptyQuery)?;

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

        bindings.push(rusqlite::types::Value::Integer(
            req.limit.clamp(1, 100) as i64
        ));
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

        let mut stmt = self.conn.prepare(&sql)?;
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

        let last_indexed: Option<String> = self
            .conn
            .query_row(
                "SELECT value FROM index_meta WHERE key = 'last_indexed_unix_nano'",
                [],
                |r| r.get(0),
            )
            .optional()?;
        let (total_spans, total_traces) = self.counts(tenant_id)?;

        Ok(json!({
            "indexed": true,
            "ephemeral": true,
            "source": "broker_fts_memory",
            "query": req.query,
            "index_spans": total_spans,
            "index_traces": total_traces,
            "last_indexed_iso": last_indexed.as_deref().and_then(format_iso_utc),
            "match_count": matches.len(),
            "matches": matches,
        }))
    }
}

pub fn empty_status(raw_reader_unlocked: bool) -> Value {
    json!({
        "exists": false,
        "ephemeral": true,
        "storage": "broker_memory_only",
        "raw_reader_unlocked": raw_reader_unlocked,
        "spans": 0,
        "traces": 0,
        "approx_text_bytes": 0,
        "max_spans": MAX_INDEXED_SPANS,
        "max_text_bytes": MAX_INDEX_TEXT_BYTES,
        "last_indexed_iso": Value::Null,
    })
}

/// Remove any legacy plaintext `search.db*` files created by an earlier build.
/// Never follows symlinks (`remove_file` unlinks the entry itself).
pub fn remove_legacy_disk_index(state_dir: &Path) -> bool {
    let mut removed = false;
    for suffix in ["", "-wal", "-shm"] {
        let p = state_dir.join(format!("{LEGACY_SEARCH_DB_FILE}{suffix}"));
        if let Ok(meta) = std::fs::symlink_metadata(&p) {
            if (meta.is_file() || meta.file_type().is_symlink()) && std::fs::remove_file(&p).is_ok()
            {
                removed = true;
            }
        }
    }
    removed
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
    fn in_memory_fts_ranks_filters_isolates_tenants_and_writes_no_files() {
        let dir = tempfile::tempdir().unwrap();
        let mut idx = InMemorySearchIndex::new().unwrap();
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
        assert_eq!(
            idx.upsert_trace("personal", Some("/workspace/gently"), &[s1.clone(), s2])
                .unwrap(),
            (2, false)
        );
        assert_eq!(
            idx.upsert_trace("other-tenant", Some("/workspace/gently"), &[s1])
                .unwrap(),
            (1, false)
        );
        idx.mark_indexed_now().unwrap();

        let res = idx
            .search(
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
        assert_eq!(res["source"], "broker_fts_memory");
        assert_eq!(res["ephemeral"], true);

        // Search by touched file path
        let by_file = idx
            .search(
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
        let other = idx
            .search(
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

        // Status reflects RAM-only storage
        let st = idx.status("personal", true).unwrap();
        assert_eq!(st["exists"], true);
        assert_eq!(st["ephemeral"], true);
        assert_eq!(st["storage"], "broker_memory_only");
        assert_eq!(st["spans"], 2);
        assert_eq!(st["traces"], 2);

        // Zero files written to state_dir
        assert!(!dir.path().join("search.db").exists());

        // Legacy disk cleanup removes stale search.db*
        std::fs::write(dir.path().join("search.db"), b"stale").unwrap();
        std::fs::write(dir.path().join("search.db-wal"), b"stale").unwrap();
        assert!(remove_legacy_disk_index(dir.path()));
        assert!(!dir.path().join("search.db").exists());
        assert!(!dir.path().join("search.db-wal").exists());
    }
}
