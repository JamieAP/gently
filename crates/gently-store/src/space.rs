//! Space reclamation that never deletes a row: return free pages to the
//! filesystem and report file usage. Gently does not delete captured data.

use crate::{Result, Store};

/// How SQLite returns freed pages to the filesystem.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutoVacuum {
    /// Legacy database: freed pages stay in the file until a full `VACUUM`.
    None,
    /// Freed pages are released by `PRAGMA incremental_vacuum`.
    Incremental,
    /// Not used by Gently, reported rather than hidden.
    Full,
}

impl AutoVacuum {
    pub fn label(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Incremental => "incremental",
            Self::Full => "full",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StorageStats {
    pub file_bytes: u64,
    pub free_bytes: u64,
    pub auto_vacuum: AutoVacuum,
}

impl Store {
    /// Release at most `pages` free pages (rows are untouched). A no-op unless auto_vacuum is
    /// incremental, so it is safe to call on legacy databases.
    pub fn incremental_vacuum(&self, pages: u32) -> Result<()> {
        // Run to completion so the statement is finalised and the lock released.
        let mut stmt = self
            .conn
            .prepare(&format!("PRAGMA incremental_vacuum({pages})"))?;
        let mut rows = stmt.query([])?;
        while rows.next()?.is_some() {}
        Ok(())
    }

    pub fn storage_stats(&self) -> Result<StorageStats> {
        let page_size: i64 = self
            .conn
            .pragma_query_value(None, "page_size", |r| r.get(0))?;
        let pages: i64 = self
            .conn
            .pragma_query_value(None, "page_count", |r| r.get(0))?;
        let free: i64 = self
            .conn
            .pragma_query_value(None, "freelist_count", |r| r.get(0))?;
        Ok(StorageStats {
            file_bytes: (page_size.max(0) as u64).saturating_mul(pages.max(0) as u64),
            free_bytes: (page_size.max(0) as u64).saturating_mul(free.max(0) as u64),
            auto_vacuum: self.auto_vacuum()?,
        })
    }

    pub fn auto_vacuum(&self) -> Result<AutoVacuum> {
        let mode: i64 = self
            .conn
            .pragma_query_value(None, "auto_vacuum", |r| r.get(0))?;
        Ok(match mode {
            1 => AutoVacuum::Full,
            2 => AutoVacuum::Incremental,
            _ => AutoVacuum::None,
        })
    }

    /// Rebuild the file, converting a legacy database to incremental
    /// auto_vacuum. Holds the write lock for the whole rewrite and needs free
    /// disk roughly the size of the database: explicit maintenance only.
    pub fn compact(&self) -> Result<()> {
        self.conn.pragma_update(None, "auto_vacuum", 2)?;
        self.conn.execute_batch("VACUUM")?;
        self.conn
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn insert(store: &Store, raw_ref: &str, created: i64, synced: i64, rejected: Option<i64>) {
        store
            .conn
            .execute(
                "INSERT INTO raw_objects (tenant_id, raw_ref, object_json, created_unix_nano, synced, rejected_status)
                 VALUES ('t', ?1, ?2, ?3, ?4, ?5)",
                rusqlite::params![raw_ref, "x".repeat(4096), created, synced, rejected],
            )
            .unwrap();
    }

    fn refs(store: &Store) -> Vec<String> {
        let mut stmt = store
            .conn
            .prepare("SELECT raw_ref FROM raw_objects ORDER BY raw_ref")
            .unwrap();
        stmt.query_map([], |r| r.get(0))
            .unwrap()
            .collect::<std::result::Result<_, _>>()
            .unwrap()
    }

    // Gently never deletes rows itself; free pages here stand in for those left
    // by an explicit operator reset. Keep one row to prove reclaim preserves data.
    fn free_pages(store: &Store) {
        insert(store, "keep", 10, 0, None);
        store
            .conn
            .execute("DELETE FROM raw_objects WHERE raw_ref <> 'keep'", [])
            .unwrap();
    }

    fn open() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("state.db")).unwrap();
        (dir, store)
    }

    #[test]
    fn new_databases_are_incremental_and_vacuum_returns_free_pages_and_keeps_every_row() {
        let (_dir, store) = open();
        assert_eq!(store.auto_vacuum().unwrap(), AutoVacuum::Incremental);
        for i in 0..200 {
            insert(&store, &format!("r{i:03}"), 10, 1, None);
        }
        let full = store.storage_stats().unwrap().file_bytes;
        free_pages(&store);
        assert!(store.storage_stats().unwrap().free_bytes > 0);
        store.incremental_vacuum(10_000).unwrap();
        let after = store.storage_stats().unwrap();
        assert_eq!(
            after.free_bytes, 0,
            "bounded vacuum should cover this fixture"
        );
        assert!(after.file_bytes < full / 2);
        assert_eq!(refs(&store), ["keep"]);
    }

    #[test]
    fn legacy_database_is_converted_only_by_explicit_compact() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        // A pre-change database: tables exist, auto_vacuum was never set.
        let legacy = rusqlite::Connection::open(&path).unwrap();
        legacy.pragma_update(None, "auto_vacuum", 0).unwrap();
        legacy.execute_batch(crate::SCHEMA).unwrap();
        legacy
            .pragma_update(None, "user_version", crate::SCHEMA_VERSION)
            .unwrap();
        drop(legacy);

        let store = Store::open(&path).unwrap();
        assert_eq!(store.auto_vacuum().unwrap(), AutoVacuum::None);
        for i in 0..200 {
            insert(&store, &format!("r{i:03}"), 10, 1, None);
        }
        free_pages(&store);
        store.incremental_vacuum(10_000).unwrap();
        assert!(
            store.storage_stats().unwrap().free_bytes > 0,
            "incremental vacuum is a no-op on legacy files"
        );

        store.compact().unwrap();
        let stats = store.storage_stats().unwrap();
        assert_eq!(stats.auto_vacuum, AutoVacuum::Incremental);
        assert_eq!(stats.free_bytes, 0);
        assert_eq!(refs(&store), ["keep"], "compact must not drop rows");
        let reopened = Store::open(&path).unwrap();
        assert_eq!(reopened.auto_vacuum().unwrap(), AutoVacuum::Incremental);
    }
}
