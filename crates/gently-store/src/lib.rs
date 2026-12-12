//! Local durable state for the hook pipeline: a single SQLite database
//! (`~/.gently/state.db`) holding lifecycle state, telemetry envelopes and
//! opaque encrypted raw objects. Raw plaintext is never a database value.
//!
//! - `open_spans`: spans awaiting their closing hook event (a turn awaiting
//!   `Stop`, a tool call awaiting `PostToolUse`), and
//! - `outbox`: completed OTLP span JSON awaiting export to the collector.
//!
//! WAL mode + a busy timeout let the many short-lived hook processes (including
//! parallel tool calls and subagents) write concurrently without "database is
//! locked" errors. A down collector simply means the outbox grows and the next
//! exporter run retries - the durability that makes the pipeline self-healing.

mod backup;
mod health;
mod open_spans;
mod outbox;
pub mod private_fs;
mod quarantine;
mod raw_objects;
mod semantic_shards;
mod space;
mod transcripts;

pub use backup::{recovery_leftovers, remove_recovery_leftovers, Leftover};
pub use health::{CaptureHealth, CaptureOutcome, Health};
pub use open_spans::{OpenSpan, OpenTools};
pub use quarantine::{QuarantineReason, QuarantineSummary};
pub use raw_objects::RawObjectStats;
pub use semantic_shards::{
    SemanticModelStats, SemanticShardRecord, SemanticShardStats, SemanticWatermark,
    DEFAULT_PARTIAL_SHARD_MAX_SEALED_BYTES,
};
pub use space::{AutoVacuum, StorageStats};
pub use transcripts::TranscriptCursor;

use std::path::Path;

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("private state file: {0}")]
    Io(#[from] std::io::Error),
    #[error("sqlite: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("incompatible development state schema; stop Gently and explicitly reset its state database before continuing")]
    IncompatibleSchema,
    #[error("invalid or incompatible encrypted-state backup")]
    InvalidBackup,
    #[error("backup tenant/device differs from the configured local namespace")]
    BackupNamespace,
    #[error("backup could not acquire a consistent snapshot; pause writers and retry")]
    BackupBusy,
    #[error("invalid encrypted raw object")]
    InvalidRawObject,
    #[error("encrypted raw reference already names a different object")]
    RawObjectConflict,
    #[error("encrypted raw store byte budget reached; existing ciphertext is retained")]
    RawCapacity,
}

pub type Result<T> = std::result::Result<T, StoreError>;

/// Handle to the local state database. Cheap to open per process.
pub struct Store {
    conn: rusqlite::Connection,
}

impl Store {
    /// Open (creating if needed) the state db at `path`, enabling WAL and the
    /// busy timeout, and ensuring the schema exists.
    pub fn open(path: &Path) -> Result<Self> {
        // Precreate and harden the database before SQLite creates WAL sidecars.
        // Do not change the caller's parent directory (it may be a shared /tmp).
        private_fs::prepare_sqlite_file(path)?;
        let sidecars: Vec<std::path::PathBuf> = ["-wal", "-shm", "-journal"]
            .iter()
            .map(|suffix| {
                let mut name = path.as_os_str().to_os_string();
                name.push(suffix);
                std::path::PathBuf::from(name)
            })
            .collect();
        for sidecar in &sidecars {
            private_fs::harden_existing_file(sidecar)?;
        }
        let conn = rusqlite::Connection::open(path)?;
        harden_connection(&conn)?;
        conn.pragma_update(None, "busy_timeout", 5000)?;
        let has_legacy_plaintext: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name = 'raw_values')",
            [],
            |r| r.get(0),
        )?;
        if has_legacy_plaintext {
            return Err(StoreError::IncompatibleSchema);
        }
        let version: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
        let tables: i64 = conn.query_row(
            "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
            [],
            |r| r.get(0),
        )?;
        let has_raw_objects: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'raw_objects')",
            [],
            |r| r.get(0),
        )?;
        let has_v5_schema: bool = conn.query_row(
            "SELECT count(*) = 16
                AND EXISTS(SELECT 1 FROM pragma_table_info('semantic_watermarks') WHERE name = 'scope')
             FROM sqlite_master
             WHERE type = 'table'
               AND name IN (
                 'open_spans', 'outbox', 'counters', 'turn_ordinals', 'quarantine',
                 'raw_objects', 'raw_object_dependencies', 'raw_object_stats',
                 'capture_health', 'turn_starts',
                 'transcript_cursors', 'usage_backfill', 'health',
                 'semantic_shards', 'semantic_shard_spans', 'semantic_watermarks'
               )",
            [],
            |r| r.get(0),
        )?;
        let fresh = version == 0 && tables == 0;
        let migrates_legacy = matches!(version, 2..=4) && has_raw_objects;
        if version != SCHEMA_VERSION && !fresh && !migrates_legacy {
            return Err(StoreError::IncompatibleSchema);
        }
        if fresh {
            // Only takes effect before the first table exists. Existing files
            // keep their mode until an explicit `gently state compact`, since
            // converting needs a full VACUUM that must not run on a hook path.
            conn.pragma_update(None, "auto_vacuum", 2)?;
        }
        let journal_mode: String = conn.pragma_query_value(None, "journal_mode", |r| r.get(0))?;
        if !journal_mode.eq_ignore_ascii_case("WAL") {
            conn.pragma_update(None, "journal_mode", "WAL")?;
        }
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        if !(version == SCHEMA_VERSION && has_v5_schema) {
            let tx = rusqlite::Transaction::new_unchecked(
                &conn,
                rusqlite::TransactionBehavior::Immediate,
            )?;
            let tx_legacy: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name = 'raw_values')",
                [],
                |r| r.get(0),
            )?;
            if tx_legacy {
                return Err(StoreError::IncompatibleSchema);
            }
            let tx_ver: i64 = tx.pragma_query_value(None, "user_version", |r| r.get(0))?;
            let tx_tables: i64 = tx.query_row(
                "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
                [],
                |r| r.get(0),
            )?;
            let tx_raw: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'raw_objects')",
                [],
                |r| r.get(0),
            )?;
            if tx_ver != SCHEMA_VERSION
                && !(tx_ver == 0 && tx_tables == 0)
                && !(matches!(tx_ver, 2..=4) && tx_raw)
            {
                return Err(StoreError::IncompatibleSchema);
            }
            if tx_ver == 3 {
                // v4 replaces GSV1 truncated/header-prefixed shards with pure full-doc GSV2 shards.
                // v4 -> v5 preserves GSV2 shards untouched.
                let has_spans: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='semantic_shard_spans')",
                    [],
                    |r| r.get(0),
                )?;
                if has_spans {
                    tx.execute("DELETE FROM semantic_shard_spans", [])?;
                }
                let has_shards: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='semantic_shards')",
                    [],
                    |r| r.get(0),
                )?;
                if has_shards {
                    tx.execute("DELETE FROM semantic_shards", [])?;
                }
                let has_wm: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='semantic_watermarks')",
                    [],
                    |r| r.get(0),
                )?;
                if has_wm {
                    tx.execute("DELETE FROM semantic_watermarks", [])?;
                }
            }
            // v5 adds `scope` to semantic_watermarks primary key while preserving v4 GSV2 shards.
            let wm_exists: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='semantic_watermarks')",
                [],
                |r| r.get(0),
            )?;
            if wm_exists {
                let has_scope: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM pragma_table_info('semantic_watermarks') WHERE name = 'scope')",
                    [],
                    |r| r.get(0),
                )?;
                if !has_scope {
                    tx.execute_batch(
                        "CREATE TABLE semantic_watermarks_v5 (
                           tenant_id TEXT NOT NULL,
                           model_id TEXT NOT NULL,
                           dim INTEGER NOT NULL,
                           scope TEXT NOT NULL DEFAULT 'canonical',
                           last_indexed_start_unix_nano INTEGER NOT NULL,
                           oldest_indexed_start_unix_nano INTEGER NOT NULL,
                           indexed_docs INTEGER NOT NULL DEFAULT 0,
                           updated_unix_nano INTEGER NOT NULL,
                           PRIMARY KEY (tenant_id, model_id, dim, scope)
                         );
                         INSERT INTO semantic_watermarks_v5 (
                           tenant_id, model_id, dim, scope, last_indexed_start_unix_nano,
                           oldest_indexed_start_unix_nano, indexed_docs, updated_unix_nano
                         )
                         SELECT tenant_id, model_id, dim, 'canonical', last_indexed_start_unix_nano,
                                oldest_indexed_start_unix_nano, indexed_docs, updated_unix_nano
                         FROM semantic_watermarks;
                         DROP TABLE semantic_watermarks;
                         ALTER TABLE semantic_watermarks_v5 RENAME TO semantic_watermarks;",
                    )?;
                }
            }
            tx.execute_batch(SCHEMA)?;
            tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
            tx.commit()?;
        }
        for sidecar in &sidecars {
            private_fs::harden_existing_file(sidecar)?;
        }
        Ok(Self { conn })
    }

    /// Commit an event's lifecycle changes, encrypted raw object and telemetry
    /// envelope together. Any failure rolls every write back.
    pub fn transaction<T, E>(
        &self,
        f: impl FnOnce(&Self) -> std::result::Result<T, E>,
    ) -> std::result::Result<T, E>
    where
        E: From<StoreError>,
    {
        let tx = rusqlite::Transaction::new_unchecked(
            &self.conn,
            rusqlite::TransactionBehavior::Immediate,
        )
        .map_err(StoreError::from)?;
        let result = f(self)?;
        tx.commit().map_err(StoreError::from)?;
        Ok(result)
    }

    /// Pending span identities and attributes, used to authenticate raw fields
    /// captured at an opening event to the span later completed by a close.
    pub fn open_span_attributes(&self) -> Result<Vec<(String, String)>> {
        let mut stmt = self
            .conn
            .prepare("SELECT span_id, attrs_json FROM open_spans")?;
        let rows = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Limit encryption binding work to the opening spans bearing this random
    /// ref, instead of deserializing every live session on each hook.
    pub fn open_span_attributes_with_reference(
        &self,
        raw_ref: &str,
    ) -> Result<Vec<(String, String)>> {
        let mut stmt = self.conn.prepare(
            "SELECT span_id, attrs_json FROM open_spans WHERE instr(attrs_json, ?1) > 0",
        )?;
        let rows = stmt
            .query_map([raw_ref], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }
}

fn harden_connection(conn: &rusqlite::Connection) -> Result<()> {
    conn.pragma_update(None, "trusted_schema", "OFF")?;
    conn.set_db_config(rusqlite::config::DbConfig::SQLITE_DBCONFIG_DEFENSIVE, true)?;
    Ok(())
}

const SCHEMA_VERSION: i64 = 5;

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS open_spans (
  session_id TEXT NOT NULL,
  logical_key TEXT NOT NULL,
  span_id TEXT NOT NULL,
  parent_span_id TEXT,
  name TEXT NOT NULL,
  kind INTEGER NOT NULL,
  start_unix_nano INTEGER NOT NULL,
  attrs_json TEXT NOT NULL,
  PRIMARY KEY (session_id, logical_key)
);
CREATE TABLE IF NOT EXISTS outbox (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  span_json TEXT NOT NULL,
  created_unix_nano INTEGER NOT NULL,
  attempts INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS counters (
  session_id TEXT PRIMARY KEY,
  turn_index INTEGER NOT NULL DEFAULT 0,
  current_turn INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS turn_ordinals (
  session_id TEXT NOT NULL,
  turn_id TEXT NOT NULL,
  ordinal INTEGER NOT NULL,
  PRIMARY KEY (session_id, turn_id)
);
CREATE TABLE IF NOT EXISTS quarantine (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  span_json TEXT NOT NULL,
  reason TEXT NOT NULL,
  quarantined_unix_nano INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS raw_objects (
  tenant_id TEXT NOT NULL,
  raw_ref TEXT NOT NULL,
  object_json TEXT NOT NULL,
  created_unix_nano INTEGER NOT NULL,
  synced INTEGER NOT NULL DEFAULT 0,
  rejected_status INTEGER,
  rejected_unix_nano INTEGER,
  PRIMARY KEY (tenant_id, raw_ref)
);
CREATE INDEX IF NOT EXISTS raw_objects_pending ON raw_objects (tenant_id, synced, created_unix_nano);
CREATE TABLE IF NOT EXISTS raw_object_dependencies (
  tenant_id TEXT NOT NULL,
  manifest_ref TEXT NOT NULL,
  chunk_ref TEXT NOT NULL,
  chunk_index INTEGER NOT NULL,
  PRIMARY KEY (tenant_id, manifest_ref, chunk_ref),
  UNIQUE (tenant_id, manifest_ref, chunk_index)
);
CREATE TABLE IF NOT EXISTS raw_object_stats (
  tenant_id TEXT PRIMARY KEY,
  objects INTEGER NOT NULL DEFAULT 0,
  bytes INTEGER NOT NULL DEFAULT 0,
  pending_objects INTEGER NOT NULL DEFAULT 0,
  pending_bytes INTEGER NOT NULL DEFAULT 0,
  delivered_objects INTEGER NOT NULL DEFAULT 0,
  delivered_bytes INTEGER NOT NULL DEFAULT 0,
  quarantined_objects INTEGER NOT NULL DEFAULT 0,
  quarantined_bytes INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS capture_health (
  outcome TEXT PRIMARY KEY,
  count INTEGER NOT NULL,
  last_unix_nano INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS turn_starts (
  session_id TEXT NOT NULL,
  turn_id TEXT NOT NULL,
  start_unix_nano INTEGER NOT NULL,
  PRIMARY KEY (session_id, turn_id)
);
CREATE INDEX IF NOT EXISTS turn_starts_by_time ON turn_starts (session_id, start_unix_nano);
CREATE TABLE IF NOT EXISTS transcript_cursors (
  path TEXT PRIMARY KEY,
  session_id TEXT NOT NULL,
  agent_id TEXT,
  agent_type TEXT,
  file_id TEXT,
  offset INTEGER NOT NULL,
  updated_unix_nano INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS transcript_cursors_session ON transcript_cursors (session_id);
CREATE TABLE IF NOT EXISTS usage_backfill (
  span_id TEXT PRIMARY KEY,
  queued_unix_nano INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS health (
  id INTEGER PRIMARY KEY CHECK (id = 1),
  last_attempt_unix_nano INTEGER,
  last_ok_unix_nano INTEGER,
  last_error TEXT,
  consecutive_failures INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS semantic_shards (
  tenant_id TEXT NOT NULL,
  shard_id TEXT NOT NULL,
  model_id TEXT NOT NULL,
  dim INTEGER NOT NULL,
  key_epoch INTEGER NOT NULL,
  span_count INTEGER NOT NULL,
  min_start_unix_nano INTEGER NOT NULL,
  max_start_unix_nano INTEGER NOT NULL,
  sealed_blob BLOB NOT NULL,
  created_unix_nano INTEGER NOT NULL,
  updated_unix_nano INTEGER NOT NULL,
  PRIMARY KEY (tenant_id, shard_id)
);
CREATE INDEX IF NOT EXISTS semantic_shards_lookup
  ON semantic_shards (tenant_id, model_id, dim, max_start_unix_nano DESC);
CREATE TABLE IF NOT EXISTS semantic_shard_spans (
  tenant_id TEXT NOT NULL,
  model_id TEXT NOT NULL,
  dim INTEGER NOT NULL,
  span_id TEXT NOT NULL,
  shard_id TEXT NOT NULL,
  raw_refs_key TEXT NOT NULL,
  PRIMARY KEY (tenant_id, model_id, dim, span_id)
);
CREATE INDEX IF NOT EXISTS semantic_shard_spans_by_shard
  ON semantic_shard_spans (tenant_id, shard_id);
CREATE TABLE IF NOT EXISTS semantic_watermarks (
  tenant_id TEXT NOT NULL,
  model_id TEXT NOT NULL,
  dim INTEGER NOT NULL,
  scope TEXT NOT NULL DEFAULT 'canonical',
  last_indexed_start_unix_nano INTEGER NOT NULL,
  oldest_indexed_start_unix_nano INTEGER NOT NULL,
  indexed_docs INTEGER NOT NULL DEFAULT 0,
  updated_unix_nano INTEGER NOT NULL,
  PRIMARY KEY (tenant_id, model_id, dim, scope)
);
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_panic_rolls_back_all_tables_and_connection_can_commit_again() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("state.db")).unwrap();
        let span = OpenSpan {
            session_id: "s".into(),
            logical_key: "tool:u".into(),
            span_id: "abcd".into(),
            parent_span_id: None,
            name: "Bash".into(),
            kind: 3,
            start_unix_nano: 42,
            attrs_json: "[]".into(),
        };
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _: Result<()> = store.transaction(|s| {
                s.next_turn_index("s")?;
                s.turn_ordinal("s", "t")?;
                s.open_span(&span)?;
                s.outbox_enqueue("{}")?;
                panic!("fixture capture panic");
            });
        }));
        assert!(panicked.is_err());
        assert_eq!(store.outbox_len().unwrap(), 0);
        assert_eq!(store.current_turn("s").unwrap(), 0);
        assert!(store.peek_open("s", "tool:u").unwrap().is_none());
        store
            .transaction(|s| -> Result<()> {
                assert_eq!(s.next_turn_index("s")?, 1);
                assert_eq!(s.turn_ordinal("s", "t")?, (1, true));
                s.open_span(&span)?;
                s.outbox_enqueue("{}")
            })
            .unwrap();
        assert_eq!(store.outbox_len().unwrap(), 1);
        assert_eq!(store.peek_open("s", "tool:u").unwrap(), Some(span));
    }

    #[test]
    fn concurrent_transactions_keep_each_counter_with_its_envelope() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        Store::open(&path).unwrap();
        let writers: Vec<_> = (0..8)
            .map(|_| {
                let path = path.clone();
                std::thread::spawn(move || {
                    let store = Store::open(&path).unwrap();
                    for _ in 0..50 {
                        store
                            .transaction(|s| -> Result<()> {
                                let turn = s.next_turn_index("shared")?;
                                std::thread::yield_now();
                                assert_eq!(s.current_turn("shared")?, turn);
                                s.outbox_enqueue(&turn.to_string())
                            })
                            .unwrap();
                    }
                })
            })
            .collect();
        for writer in writers {
            writer.join().unwrap();
        }
        let store = Store::open(&path).unwrap();
        let turns: Vec<u64> = store
            .outbox_take_batch(500)
            .unwrap()
            .iter()
            .map(|(_, json)| json.parse().unwrap())
            .collect();
        assert_eq!(turns, (1..=400).collect::<Vec<_>>());
    }

    #[test]
    fn legacy_plaintext_schema_requires_an_explicit_reset() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch("CREATE TABLE raw_values (sha256 TEXT PRIMARY KEY, value TEXT, created_unix_nano INTEGER);").unwrap();
        drop(conn);
        assert!(
            Store::open(&path).is_err(),
            "a plaintext development schema must not be silently reused"
        );
    }

    #[test]
    fn v2_encrypted_store_migrates_in_place_to_v3_and_rejects_v1() {
        let dir = tempfile::tempdir().unwrap();
        let v2_path = dir.path().join("v2.db");
        let conn = rusqlite::Connection::open(&v2_path).unwrap();
        conn.execute_batch(
            "PRAGMA user_version = 2;
             CREATE TABLE outbox (id INTEGER PRIMARY KEY AUTOINCREMENT, span_json TEXT NOT NULL, created_unix_nano INTEGER NOT NULL, attempts INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE raw_objects (tenant_id TEXT NOT NULL, raw_ref TEXT NOT NULL, object_json TEXT NOT NULL, created_unix_nano INTEGER NOT NULL, synced INTEGER NOT NULL DEFAULT 0, rejected_status INTEGER, rejected_unix_nano INTEGER, PRIMARY KEY (tenant_id, raw_ref));
             INSERT INTO outbox (span_json, created_unix_nano) VALUES ('{\"ok\":true}', 42);",
        )
        .unwrap();
        drop(conn);

        let migrated = Store::open(&v2_path).unwrap();
        assert_eq!(migrated.outbox_len().unwrap(), 1);
        assert_eq!(migrated.semantic_shard_stats("personal").unwrap().shards, 0);
        let ver: i64 = migrated
            .conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(ver, SCHEMA_VERSION);

        let v1_path = dir.path().join("v1.db");
        let conn = rusqlite::Connection::open(&v1_path).unwrap();
        conn.execute_batch(
            "PRAGMA user_version = 1; CREATE TABLE outbox (id INTEGER PRIMARY KEY);",
        )
        .unwrap();
        drop(conn);
        assert!(matches!(
            Store::open(&v1_path),
            Err(StoreError::IncompatibleSchema)
        ));

        // v3 store migrates cleanly to v4, dropping stale v3 shards while preserving raw_objects.
        let v3_path = dir.path().join("v3.db");
        let conn = rusqlite::Connection::open(&v3_path).unwrap();
        conn.execute_batch(
            "PRAGMA user_version = 3;
             CREATE TABLE raw_objects (tenant_id TEXT NOT NULL, raw_ref TEXT NOT NULL, object_json TEXT NOT NULL, created_unix_nano INTEGER NOT NULL, synced INTEGER NOT NULL DEFAULT 0, rejected_status INTEGER, rejected_unix_nano INTEGER, PRIMARY KEY (tenant_id, raw_ref));
             CREATE TABLE semantic_shards (tenant_id TEXT NOT NULL, shard_id TEXT NOT NULL, model_id TEXT NOT NULL, dim INTEGER NOT NULL, key_epoch INTEGER NOT NULL, span_count INTEGER NOT NULL, min_start_unix_nano INTEGER NOT NULL, max_start_unix_nano INTEGER NOT NULL, sealed_blob BLOB NOT NULL, created_unix_nano INTEGER NOT NULL, updated_unix_nano INTEGER NOT NULL, PRIMARY KEY (tenant_id, shard_id));
             CREATE TABLE semantic_shard_spans (tenant_id TEXT NOT NULL, model_id TEXT NOT NULL, dim INTEGER NOT NULL, span_id TEXT NOT NULL, shard_id TEXT NOT NULL, raw_refs_key TEXT NOT NULL, PRIMARY KEY (tenant_id, model_id, dim, span_id));
             INSERT INTO raw_objects (tenant_id, raw_ref, object_json, created_unix_nano) VALUES ('personal', 'ref1', '{}', 100);
             INSERT INTO semantic_shards VALUES ('personal', 'old-sh', 'm', 1024, 1, 1, 10, 20, X'00', 10, 20);
             INSERT INTO semantic_shard_spans VALUES ('personal', 'm', 1024, 'sp1', 'old-sh', 'rk1');",
        )
        .unwrap();
        drop(conn);

        let v4 = Store::open(&v3_path).unwrap();
        assert_eq!(v4.raw_objects_len().unwrap(), 1);
        assert_eq!(v4.semantic_shard_stats("personal").unwrap().shards, 0);
        assert_eq!(
            v4.semantic_watermark_get("personal", "m", 1024, "canonical")
                .unwrap(),
            None
        );
        let ver4: i64 = v4
            .conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(ver4, SCHEMA_VERSION);
    }

    #[test]
    fn v4_store_migrates_to_v5_preserving_shards_and_scoping_watermarks() {
        let dir = tempfile::tempdir().unwrap();
        let v4_path = dir.path().join("state-v4.db");
        let conn = rusqlite::Connection::open(&v4_path).unwrap();
        conn.execute_batch(
            "PRAGMA user_version = 4;
             CREATE TABLE raw_objects (
               tenant_id TEXT NOT NULL, raw_ref TEXT NOT NULL, object_json TEXT NOT NULL,
               created_unix_nano INTEGER NOT NULL, synced INTEGER NOT NULL DEFAULT 0,
               rejected_status INTEGER, PRIMARY KEY (tenant_id, raw_ref)
             );
             CREATE TABLE semantic_shards (
               tenant_id TEXT NOT NULL, shard_id TEXT NOT NULL, model_id TEXT NOT NULL,
               dim INTEGER NOT NULL, key_epoch INTEGER NOT NULL, span_count INTEGER NOT NULL,
               min_start_unix_nano INTEGER NOT NULL, max_start_unix_nano INTEGER NOT NULL,
               sealed_blob BLOB NOT NULL, created_unix_nano INTEGER NOT NULL,
               updated_unix_nano INTEGER NOT NULL, PRIMARY KEY (tenant_id, shard_id)
             );
             CREATE TABLE semantic_shard_spans (
               tenant_id TEXT NOT NULL, model_id TEXT NOT NULL, dim INTEGER NOT NULL,
               span_id TEXT NOT NULL, shard_id TEXT NOT NULL, raw_refs_key TEXT NOT NULL,
               PRIMARY KEY (tenant_id, model_id, dim, span_id)
             );
             CREATE TABLE semantic_watermarks (
               tenant_id TEXT NOT NULL, model_id TEXT NOT NULL, dim INTEGER NOT NULL,
               last_indexed_start_unix_nano INTEGER NOT NULL,
               oldest_indexed_start_unix_nano INTEGER NOT NULL,
               indexed_docs INTEGER NOT NULL DEFAULT 0, updated_unix_nano INTEGER NOT NULL,
               PRIMARY KEY (tenant_id, model_id, dim)
             );
             INSERT INTO semantic_shards VALUES ('personal', 'gsv2-sh', 'm', 1024, 1, 1, 100, 200, X'01', 100, 200);
             INSERT INTO semantic_shard_spans VALUES ('personal', 'm', 1024, 'sp1', 'gsv2-sh', 'rk1');
             INSERT INTO semantic_watermarks VALUES ('personal', 'm', 1024, 200, 100, 1, 300);",
        )
        .unwrap();
        drop(conn);

        let v5 = Store::open(&v4_path).unwrap();
        assert_eq!(v5.semantic_shard_stats("personal").unwrap().shards, 1);
        assert_eq!(
            v5.semantic_span_lookup("personal", "m", 1024, &["sp1"])
                .unwrap()
                .get("sp1")
                .map(|v| v.0.as_str()),
            Some("gsv2-sh")
        );
        let wm = v5
            .semantic_watermark_get("personal", "m", 1024, "canonical")
            .unwrap()
            .expect("v4 watermark preserved as canonical");
        assert_eq!(wm.scope, "canonical");
        assert_eq!(wm.last_indexed_start_unix_nano, 200);
        assert_eq!(
            v5.semantic_watermark_get("personal", "m", 1024, "all")
                .unwrap(),
            None
        );
        let ver5: i64 = v5
            .conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(ver5, SCHEMA_VERSION);
    }

    #[test]
    fn failed_event_transaction_rolls_back_lifecycle_and_outbox() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("state.db")).unwrap();
        let result: Result<()> = store.transaction(|store| {
            store.next_turn_index("fixture")?;
            store.outbox_enqueue("synthetic envelope")?;
            Err(StoreError::InvalidRawObject)
        });
        assert!(result.is_err());
        assert_eq!(store.current_turn("fixture").unwrap(), 0);
        assert_eq!(store.outbox_len().unwrap(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn database_path_does_not_follow_a_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("unrelated.db");
        let _existing = Store::open(&target).unwrap();
        let link = dir.path().join("state.db");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(Store::open(&link).is_err(), "state path followed a symlink");
    }

    #[cfg(unix)]
    #[test]
    fn database_and_wal_sidecars_are_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        let store = Store::open(&path).unwrap();
        for suffix in ["", "-wal", "-shm"] {
            let file = std::path::PathBuf::from(format!("{}{suffix}", path.display()));
            if file.exists() {
                std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o644)).unwrap();
            }
        }
        let reopened = Store::open(&path).unwrap();
        reopened.outbox_enqueue("synthetic envelope").unwrap();
        for suffix in ["", "-wal", "-shm"] {
            let file = std::path::PathBuf::from(format!("{}{suffix}", path.display()));
            assert_eq!(
                std::fs::metadata(file).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        drop(store);
    }

    #[test]
    fn concurrent_writers_do_not_lock_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        Store::open(&path).unwrap();
        let handles: Vec<_> = (0..8)
            .map(|i| {
                let p = path.clone();
                std::thread::spawn(move || {
                    let s = Store::open(&p).unwrap();
                    for j in 0..50 {
                        s.outbox_enqueue(&format!("{{\"n\":\"{i}_{j}\"}}")).unwrap();
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        let s = Store::open(&path).unwrap();
        assert_eq!(s.outbox_len().unwrap(), 400);
    }
}
