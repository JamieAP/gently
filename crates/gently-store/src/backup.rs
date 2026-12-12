//! Consistent SQLite backups; raw objects remain opaque ciphertext.
use crate::{private_fs, Result, Store, StoreError, SCHEMA_VERSION};
use rusqlite::{
    backup::{Backup, StepResult},
    Connection, OpenFlags,
};
use std::path::{Path, PathBuf};

impl Store {
    pub fn backup(&self, destination: &Path, tenant: &str, device: &str) -> Result<()> {
        validate_encrypted_schema(&self.conn, false)?;
        publish_database(destination, |temporary| {
            let copy = snapshot(&self.conn, temporary)?;
            copy.pragma_update(None, "journal_mode", "DELETE")?;
            copy.execute_batch(
                "CREATE TABLE IF NOT EXISTS backup_metadata (
                id INTEGER PRIMARY KEY CHECK(id = 1), version INTEGER NOT NULL,
                tenant_id TEXT NOT NULL, device_id TEXT NOT NULL);",
            )?;
            copy.execute(
                "INSERT INTO backup_metadata VALUES (1, 1, ?1, ?2)
                ON CONFLICT(id) DO UPDATE SET version=1, tenant_id=?1, device_id=?2",
                [tenant, device],
            )?;
            Ok(())
        })
    }

    /// Restore only a pinned backup, into a path that does not exist. Publishing
    /// uses exclusive hard-link creation so a concurrent new DB is never replaced.
    pub fn restore_backup(
        source: &Path,
        destination: &Path,
        tenant: &str,
        device: &str,
    ) -> Result<()> {
        for path in sqlite_paths(source) {
            private_fs::verify_private_readonly(&path)?;
        }
        let source = Connection::open_with_flags(source, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        crate::harden_connection(&source)?;
        validate_encrypted_schema(&source, true)?;
        let namespace = source
            .query_row(
                "SELECT version, tenant_id, device_id FROM backup_metadata WHERE id=1",
                [],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                },
            )
            .map_err(|_| StoreError::InvalidBackup)?;
        if namespace.0 != 1 {
            return Err(StoreError::InvalidBackup);
        }
        if namespace.1 != tenant || namespace.2 != device {
            return Err(StoreError::BackupNamespace);
        }
        let integrity: String = source.query_row("PRAGMA quick_check", [], |row| row.get(0))?;
        if integrity != "ok" {
            return Err(StoreError::InvalidBackup);
        }
        publish_database(destination, |temporary| {
            let copy = snapshot(&source, temporary)?;
            copy.pragma_update(None, "journal_mode", "DELETE")?;
            Ok(())
        })
    }
}

// One step holds a single read snapshot. Incremental steps can restart forever
// when another connection commits between them. Busy locks fail for a retry.
fn snapshot(source: &Connection, destination: &Path) -> Result<Connection> {
    let mut copy = Connection::open(destination)?;
    crate::harden_connection(&copy)?;
    copy.busy_timeout(std::time::Duration::from_secs(2))?;
    {
        let backup = Backup::new(source, &mut copy)?;
        if backup.step(-1)? != StepResult::Done {
            return Err(StoreError::BackupBusy);
        }
    }
    Ok(copy)
}

fn validate_encrypted_schema(connection: &Connection, require_backup_metadata: bool) -> Result<()> {
    let no_executable_objects: bool = connection.query_row(
        "SELECT NOT EXISTS(SELECT 1 FROM sqlite_master WHERE type NOT IN ('table', 'index'))
         AND NOT EXISTS(SELECT 1 FROM pragma_table_list WHERE schema = 'main' AND type = 'virtual')
         AND NOT EXISTS(
           SELECT 1 FROM sqlite_master t
           JOIN pragma_table_xinfo(t.name) c
           WHERE t.type = 'table' AND c.hidden IN (2, 3)
         )
         AND NOT EXISTS(
           SELECT 1 FROM sqlite_master t
           JOIN pragma_index_list(t.name) idx
           WHERE t.type = 'table' AND idx.partial != 0
         )
         AND NOT EXISTS(
           SELECT 1 FROM sqlite_master m
           WHERE m.type = 'index'
             AND EXISTS(SELECT 1 FROM pragma_index_xinfo(m.name) WHERE cid = -2)
         )
         AND NOT EXISTS(
           SELECT 1 FROM sqlite_master
           WHERE type = 'index' AND name LIKE 'sqlite_autoindex_%' AND sql IS NOT NULL
         )
         AND (?1 = 0 OR EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'backup_metadata'))
         AND (?1 = 0 OR (
           NOT EXISTS(
             SELECT 1 FROM sqlite_master
             WHERE type = 'table'
               AND name NOT IN (
                 'open_spans', 'outbox', 'counters', 'turn_ordinals', 'quarantine',
                 'raw_objects', 'raw_object_dependencies', 'raw_object_stats',
                 'capture_health', 'turn_starts',
                 'transcript_cursors', 'usage_backfill', 'health',
                 'semantic_shards', 'semantic_shard_spans', 'semantic_watermarks',
                 'backup_metadata', 'sqlite_sequence'
               )
           )
           AND NOT EXISTS(
             SELECT 1 FROM sqlite_master
             WHERE type = 'index'
               AND name NOT LIKE 'sqlite_autoindex_%'
               AND name NOT IN (
                 'raw_objects_pending', 'turn_starts_by_time', 'transcript_cursors_session',
                 'semantic_shards_lookup', 'semantic_shard_spans_by_shard'
               )
           )
         ))",
        [i64::from(require_backup_metadata)],
        |row| row.get(0),
    )?;
    if !no_executable_objects {
        return Err(StoreError::InvalidBackup);
    }

    // Verify column DEFAULT clauses use literals only (no DEFAULT(expr) variants).
    let mut dflt_stmt = connection.prepare(
        "SELECT c.dflt_value
         FROM sqlite_master t
         JOIN pragma_table_xinfo(t.name) c
         WHERE t.type = 'table' AND c.dflt_value IS NOT NULL",
    )?;
    let dflt_rows = dflt_stmt.query_map([], |row| row.get::<_, String>(0))?;
    for dflt in dflt_rows {
        if !is_safe_literal_default(&dflt?) {
            return Err(StoreError::InvalidBackup);
        }
    }

    // Reject SQL comments and arbitrary CHECK(...) constraints on tables.
    let mut ddl_stmt =
        connection.prepare("SELECT name, sql FROM sqlite_master WHERE type = 'table'")?;
    let ddl_rows = ddl_stmt.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
    })?;
    for row in ddl_rows {
        let (name, sql_opt) = row?;
        let Some(sql) = sql_opt else {
            return Err(StoreError::InvalidBackup);
        };
        if sql.contains("--") || sql.contains("/*") {
            return Err(StoreError::InvalidBackup);
        }
        let compact: String = sql
            .chars()
            .filter(|c| !c.is_ascii_whitespace())
            .map(|c| c.to_ascii_uppercase())
            .collect();
        let has_disallowed_check = if name == "health" || name == "backup_metadata" {
            compact.replacen("CHECK(ID=1)", "", 1).contains("CHECK(")
        } else {
            compact.contains("CHECK(")
        };
        if has_disallowed_check {
            return Err(StoreError::InvalidBackup);
        }
    }
    let version: i64 = connection.pragma_query_value(None, "user_version", |row| row.get(0))?;
    let valid: bool = match version {
        2 => connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='raw_objects')
            AND NOT EXISTS(SELECT 1 FROM sqlite_master WHERE name='raw_values')",
            [],
            |row| row.get(0),
        )?,
        3 => connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='raw_objects')
            AND EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='semantic_shards')
            AND EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='semantic_shard_spans')
            AND NOT EXISTS(SELECT 1 FROM sqlite_master WHERE name='raw_values')",
            [],
            |row| row.get(0),
        )?,
        4 | SCHEMA_VERSION => connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='raw_objects')
            AND EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='semantic_shards')
            AND EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='semantic_shard_spans')
            AND EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='semantic_watermarks')
            AND NOT EXISTS(SELECT 1 FROM sqlite_master WHERE name='raw_values')",
            [],
            |row| row.get(0),
        )?,
        _ => false,
    };
    if valid {
        Ok(())
    } else {
        Err(StoreError::InvalidBackup)
    }
}

fn is_safe_literal_default(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.eq_ignore_ascii_case("NULL") {
        return true;
    }
    let digits = trimmed
        .strip_prefix('-')
        .or_else(|| trimmed.strip_prefix('+'))
        .unwrap_or(trimmed);
    if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
        return true;
    }
    if trimmed.len() >= 2 && trimmed.starts_with('\'') && trimmed.ends_with('\'') {
        let inner = &trimmed[1..trimmed.len() - 1];
        let mut bytes = inner.as_bytes();
        while let Some(pos) = bytes.iter().position(|&b| b == b'\'') {
            if pos + 1 >= bytes.len() || bytes[pos + 1] != b'\'' {
                return false;
            }
            bytes = &bytes[pos + 2..];
        }
        return true;
    }
    false
}

const TEMPORARY_PREFIX: &str = ".gently-recovery-";
const SQLITE_SUFFIXES: [&str; 4] = ["", "-wal", "-shm", "-journal"];

fn directory_of(destination: &Path) -> &Path {
    destination
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

/// A file beside a backup destination that is named like the private partial
/// copy an interrupted backup leaves behind.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Leftover {
    /// Exact temporary name, and a regular single-link owner-only file owned
    /// by this user: only this tool creates such a file.
    Ours(PathBuf),
    /// Shares the prefix but cannot be proven ours; it is only ever reported.
    Unverified(PathBuf),
}

#[derive(Debug, PartialEq, Eq)]
enum TemporaryName {
    Unrelated,
    Exact,
    Prefixed,
}

/// `.gently-recovery-<32 lowercase hex>.db` plus an optional SQLite sidecar.
fn temporary_name(name: &str) -> TemporaryName {
    let Some(rest) = name.strip_prefix(TEMPORARY_PREFIX) else {
        return TemporaryName::Unrelated;
    };
    let exact = rest.split_once(".db").is_some_and(|(id, suffix)| {
        id.len() == 32
            && id
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
            && SQLITE_SUFFIXES.contains(&suffix)
    });
    match exact {
        true => TemporaryName::Exact,
        false => TemporaryName::Prefixed,
    }
}

fn private_regular_file(path: &Path) -> Result<bool> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    #[cfg(unix)]
    let private = {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        metadata.uid() == unsafe { libc::geteuid() }
            && metadata.nlink() == 1
            && metadata.permissions().mode() & 0o077 == 0
    };
    // Ownership cannot be proven here, so nothing is ever classed as ours.
    #[cfg(not(unix))]
    let private = false;
    Ok(metadata.file_type().is_file() && private)
}

/// List interrupted-backup temporaries beside `destination`. Read-only; a
/// missing directory has none.
pub fn recovery_leftovers(destination: &Path) -> Result<Vec<Leftover>> {
    let directory = directory_of(destination);
    let entries = match std::fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let mut leftovers = Vec::new();
    for entry in entries {
        let entry = entry?;
        let path = directory.join(entry.file_name());
        match temporary_name(&entry.file_name().to_string_lossy()) {
            TemporaryName::Unrelated => (),
            TemporaryName::Exact if private_regular_file(&path)? => {
                leftovers.push(Leftover::Ours(path))
            }
            TemporaryName::Exact | TemporaryName::Prefixed => {
                leftovers.push(Leftover::Unverified(path))
            }
        }
    }
    leftovers.sort();
    Ok(leftovers)
}

/// Remove only leftovers proven ours, re-checking each just before unlinking.
/// Returns how many were removed; unverified entries are never touched.
pub fn remove_recovery_leftovers(leftovers: &[Leftover]) -> Result<usize> {
    let mut removed = 0;
    for leftover in leftovers {
        let Leftover::Ours(path) = leftover else {
            continue;
        };
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        if temporary_name(&name) != TemporaryName::Exact || !private_regular_file(path)? {
            continue;
        }
        match std::fs::remove_file(path) {
            Ok(()) => removed += 1,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
            Err(error) => return Err(error.into()),
        }
    }
    Ok(removed)
}

fn publish_database(destination: &Path, write: impl FnOnce(&Path) -> Result<()>) -> Result<()> {
    require_missing_database(destination)?;
    let parent = directory_of(destination);
    let temporary = parent.join(format!(
        "{TEMPORARY_PREFIX}{}.db",
        gently_raw::new_raw_ref()
    ));
    let file = private_fs::create_private_file(&temporary)?;
    // Keep the precreated private handle open until SQLite finishes. Failure
    // removes only this operation's newly created temporary files.
    let outcome = write(&temporary).and_then(|()| {
        file.sync_all()?;
        require_missing_database(destination)?;
        std::fs::hard_link(&temporary, destination)?;
        Ok(())
    });
    drop(file);
    for path in sqlite_paths(&temporary) {
        let _ = std::fs::remove_file(path);
    }
    outcome?;
    private_fs::harden_existing_file(destination)?;
    #[cfg(unix)]
    std::fs::File::open(parent)?.sync_all()?;
    Ok(())
}

fn sqlite_paths(path: &Path) -> Vec<PathBuf> {
    SQLITE_SUFFIXES
        .into_iter()
        .map(|suffix| {
            let mut name = path.as_os_str().to_os_string();
            name.push(suffix);
            PathBuf::from(name)
        })
        .collect()
}

fn require_missing_database(path: &Path) -> Result<()> {
    for candidate in sqlite_paths(path) {
        match std::fs::symlink_metadata(candidate) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
            Err(error) => return Err(error.into()),
            Ok(_) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    "database destination or sidecar already exists",
                )
                .into())
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn backup_completes_during_continuous_writes_from_another_connection() {
        use std::{
            sync::{
                atomic::{AtomicBool, Ordering},
                Arc,
            },
            time::{Duration, Instant},
        };
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source.db");
        let store = Store::open(&source).unwrap();
        store.conn.execute_batch("CREATE TABLE synthetic_backup_fixture (id INTEGER PRIMARY KEY, payload BLOB); WITH RECURSIVE ids(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM ids WHERE n<1024) INSERT INTO synthetic_backup_fixture SELECT n, zeroblob(16384) FROM ids;").unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let (ready, started) = std::sync::mpsc::channel();
        let writer = std::thread::spawn(move || {
            let writer = Connection::open(source).unwrap();
            writer.busy_timeout(Duration::from_secs(1)).unwrap();
            writer.execute("INSERT INTO outbox(span_json, created_unix_nano, attempts) VALUES ('synthetic concurrent write', 1, 0)", []).unwrap();
            ready.send(()).unwrap();
            let deadline = Instant::now() + Duration::from_secs(4);
            while !stopped.load(Ordering::Relaxed) && Instant::now() < deadline {
                writer
                    .execute(
                        "UPDATE outbox SET created_unix_nano=created_unix_nano+1",
                        [],
                    )
                    .unwrap();
            }
        });
        started.recv_timeout(Duration::from_secs(2)).unwrap();
        let began = Instant::now();
        let backup = dir.path().join("backup.db");
        let result = store.backup(&backup, "synthetic", "writer");
        let elapsed = began.elapsed();
        stop.store(true, Ordering::Relaxed);
        writer.join().unwrap();
        result.unwrap();
        assert!(
            elapsed < Duration::from_secs(2),
            "backup did not finish while writer remained active"
        );
        let copy = Connection::open(backup).unwrap();
        assert_eq!(
            copy.query_row("SELECT COUNT(*) FROM synthetic_backup_fixture", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap(),
            1024
        );
        assert_eq!(
            copy.query_row("PRAGMA quick_check", [], |row| row.get::<_, String>(0))
                .unwrap(),
            "ok"
        );
    }

    #[test]
    fn busy_snapshot_fails_for_retry_without_publishing_or_leaving_temporaries() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("source.db")).unwrap();
        // SQLite refuses to snapshot a source that is mid-write.
        store.conn.execute_batch("BEGIN IMMEDIATE").unwrap();
        let backup = dir.path().join("backup.db");
        assert!(matches!(
            store.backup(&backup, "synthetic", "synthetic"),
            Err(StoreError::BackupBusy)
        ));
        for path in sqlite_paths(&backup) {
            assert!(std::fs::symlink_metadata(path).is_err());
        }
        assert_eq!(recovery_leftovers(&backup).unwrap(), Vec::new());
        store.conn.execute_batch("ROLLBACK").unwrap();
        store.backup(&backup, "synthetic", "synthetic").unwrap();
    }

    #[test]
    fn temporary_names_match_only_the_exact_private_pattern() {
        let id = "0123456789abcdef0123456789abcdef";
        for suffix in SQLITE_SUFFIXES {
            assert_eq!(
                temporary_name(&format!(".gently-recovery-{id}.db{suffix}")),
                TemporaryName::Exact
            );
        }
        for prefixed in [
            ".gently-recovery-notes.txt".to_string(),
            format!(".gently-recovery-{}.db", id.to_uppercase()),
            format!(".gently-recovery-{id}0.db"),
            format!(".gently-recovery-{id}.db-other"),
            format!(".gently-recovery-{id}.db.bak"),
        ] {
            assert_eq!(temporary_name(&prefixed), TemporaryName::Prefixed);
        }
        for unrelated in ["backup.db", "gently-recovery-x.db", ".gently-state.db"] {
            assert_eq!(temporary_name(unrelated), TemporaryName::Unrelated);
        }
    }

    #[cfg(unix)]
    #[test]
    fn leftovers_report_lookalikes_and_remove_only_exact_private_temporaries() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let destination = dir.path().join("backup.db");
        let named = |id: char, suffix: &str| {
            dir.path().join(format!(
                ".gently-recovery-{}.db{suffix}",
                id.to_string().repeat(32)
            ))
        };
        let write = |path: &Path, mode: u32| {
            std::fs::write(path, b"synthetic partial copy").unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        let ours = [named('a', ""), named('a', "-journal")];
        for path in &ours {
            write(path, 0o600);
        }
        let readable = named('b', "");
        write(&readable, 0o644);
        let target = elsewhere.path().join("user-file");
        write(&target, 0o600);
        let symlinked = named('c', "");
        std::os::unix::fs::symlink(&target, &symlinked).unwrap();
        let hard_linked = named('d', "-wal");
        std::fs::hard_link(&target, &hard_linked).unwrap();
        let prefixed = dir.path().join(".gently-recovery-notes.txt");
        write(&prefixed, 0o600);
        let unrelated = dir.path().join("keep.db");
        write(&unrelated, 0o600);

        let leftovers = recovery_leftovers(&destination).unwrap();
        let mut expected = vec![
            Leftover::Ours(ours[0].clone()),
            Leftover::Ours(ours[1].clone()),
            Leftover::Unverified(readable.clone()),
            Leftover::Unverified(symlinked.clone()),
            Leftover::Unverified(hard_linked.clone()),
            Leftover::Unverified(prefixed.clone()),
        ];
        expected.sort();
        assert_eq!(leftovers, expected);

        assert_eq!(remove_recovery_leftovers(&leftovers).unwrap(), 2);
        for path in &ours {
            assert!(std::fs::symlink_metadata(path).is_err());
        }
        for kept in [&readable, &symlinked, &hard_linked, &prefixed, &unrelated] {
            assert!(std::fs::symlink_metadata(kept).is_ok());
        }
        assert_eq!(std::fs::read(&target).unwrap(), b"synthetic partial copy");
        assert!(recovery_leftovers(&dir.path().join("missing/backup.db"))
            .unwrap()
            .is_empty());
    }

    #[test]
    fn live_wal_backup_preserves_queue_quarantine_and_open_state() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source.db");
        let store = Store::open(&source).unwrap();
        store
            .conn
            .pragma_update(None, "wal_autocheckpoint", 0)
            .unwrap();
        store.outbox_enqueue("synthetic metadata one").unwrap();
        store.outbox_enqueue("synthetic metadata two").unwrap();
        let id = store.outbox_take_batch(1).unwrap()[0].0;
        store
            .outbox_quarantine(&[id], crate::QuarantineReason::InvalidJson)
            .unwrap();
        store.next_turn_index("synthetic-session").unwrap();
        let backup = dir.path().join("backup.db");
        store
            .backup(&backup, "synthetic-tenant", "synthetic-device")
            .unwrap();
        let restored = dir.path().join("restored.db");
        Store::restore_backup(&backup, &restored, "synthetic-tenant", "synthetic-device").unwrap();
        let recovered = Store::open(&restored).unwrap();
        assert_eq!(recovered.outbox_len().unwrap(), 1);
        assert_eq!(recovered.quarantine_len().unwrap(), 1);
        assert_eq!(
            recovered.quarantine_summaries(0, 10).unwrap()[0].reason,
            Some(crate::QuarantineReason::InvalidJson)
        );
        assert_eq!(recovered.next_turn_index("synthetic-session").unwrap(), 2);
        assert!(
            Store::restore_backup(&backup, &restored, "synthetic-tenant", "synthetic-device")
                .is_err()
        );
        assert_eq!(recovered.outbox_len().unwrap(), 1);
        assert!(matches!(
            Store::restore_backup(
                &backup,
                &dir.path().join("wrong.db"),
                "other",
                "synthetic-device"
            ),
            Err(StoreError::BackupNamespace)
        ));
        assert!(!dir.path().join("wrong.db").exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(backup).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }
    #[test]
    fn rejects_plaintext_schema_and_existing_destination() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source.db");
        let store = Store::open(&source).unwrap();
        let dest = dir.path().join("retained.db");
        std::fs::write(&dest, b"synthetic existing artifact").unwrap();
        assert!(store.backup(&dest, "synthetic", "synthetic").is_err());
        assert_eq!(
            std::fs::read(&dest).unwrap(),
            b"synthetic existing artifact"
        );
        store
            .conn
            .execute_batch("CREATE TABLE raw_values (plaintext TEXT)")
            .unwrap();
        assert!(matches!(
            store.backup(&dir.path().join("refused.db"), "synthetic", "synthetic"),
            Err(StoreError::InvalidBackup)
        ));
        assert!(!dir.path().join("refused.db").exists());
    }
    #[test]
    fn publication_refuses_orphan_sidecars_and_preserves_them() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("source.db")).unwrap();
        let backup = dir.path().join("backup.db");
        store.backup(&backup, "synthetic", "synthetic").unwrap();
        for suffix in ["-wal", "-shm", "-journal"] {
            let dest = dir.path().join(format!("dest{suffix}.db"));
            let sidecar = PathBuf::from(format!("{}{suffix}", dest.display()));
            std::fs::write(&sidecar, b"synthetic orphan sidecar").unwrap();
            assert!(store.backup(&dest, "synthetic", "synthetic").is_err());
            assert!(Store::restore_backup(&backup, &dest, "synthetic", "synthetic").is_err());
            assert!(!dest.exists());
            assert_eq!(std::fs::read(sidecar).unwrap(), b"synthetic orphan sidecar");
        }
        #[cfg(unix)]
        {
            let dest = dir.path().join("dangling.db");
            let sidecar = dir.path().join("dangling.db-journal");
            std::os::unix::fs::symlink(dir.path().join("missing"), &sidecar).unwrap();
            assert!(Store::restore_backup(&backup, &dest, "synthetic", "synthetic").is_err());
            assert!(!dest.exists());
            assert!(std::fs::symlink_metadata(sidecar)
                .unwrap()
                .file_type()
                .is_symlink());
        }
    }
    #[test]
    fn backup_retains_opaque_raw_objects_and_reader_can_decrypt_after_restore() {
        use gently_raw::{
            Manifest, OwnerKey, RawContext, ReaderIdentities, Recipient, TrustPin, VerifiedManifest,
        };
        use std::collections::BTreeMap;
        let identity = gently_raw::generate_device_identity();
        let owner = OwnerKey::generate();
        let manifest = Manifest {
            version: 1,
            tenant_id: "synthetic".into(),
            key_epoch: 1,
            expires_unix_secs: 4_102_444_800,
            readers: vec![Recipient {
                device_id: "reader".into(),
                key_id: "key".into(),
                recipient: identity.to_public().to_string(),
            }],
        };
        let pin = TrustPin {
            tenant_id: "synthetic".into(),
            owner_verify_key_b64: owner.verification_key_b64(),
            min_epoch: 1,
            manifest_digest: gently_raw::manifest_digest(&manifest).unwrap(),
        };
        let verified =
            VerifiedManifest::verify(&gently_raw::sign_manifest(manifest, &owner).unwrap(), &pin)
                .unwrap();
        let context = RawContext {
            tenant_id: "synthetic".into(),
            device_id: "writer".into(),
            key_epoch: 1,
            raw_ref: "0123456789abcdef0123456789abcdef".into(),
            session_id: "synthetic-session".into(),
            harness: "codex".into(),
            event: "UserPromptSubmit".into(),
        };
        let canary = "synthetic-backup-raw-canary";
        let object = gently_raw::seal(
            &verified,
            context.clone(),
            BTreeMap::from([("gently.prompt".into(), canary.into())]),
            BTreeMap::from([("gently.prompt".into(), vec!["0123456789abcdef".into()])]),
        )
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("source.db")).unwrap();
        store.raw_object_put(&object).unwrap();
        store
            .raw_object_quarantine("synthetic", &context.raw_ref, 409)
            .unwrap();
        let (shard, shard_spans) = (
            crate::SemanticShardRecord {
                tenant_id: "synthetic".into(),
                shard_id: "00112233445566778899aabbccddeeff".into(),
                model_id: "qwen3-embed-0.6b".into(),
                dim: 1024,
                key_epoch: 1,
                span_count: 1,
                min_start_unix_nano: 10,
                max_start_unix_nano: 10,
                sealed_blob: gently_raw::seal_blob(&verified, b"synthetic-shard-payload").unwrap(),
                created_unix_nano: 10,
                updated_unix_nano: 10,
            },
            vec![("0123456789abcdef".into(), context.raw_ref.clone())],
        );
        store.semantic_shard_put(&shard, &shard_spans).unwrap();
        let backup = dir.path().join("backup.db");
        store.backup(&backup, "synthetic", "writer").unwrap();
        assert!(!std::fs::read(&backup)
            .unwrap()
            .windows(canary.len())
            .any(|bytes| bytes == canary.as_bytes()));
        let dest = dir.path().join("restored.db");
        Store::restore_backup(&backup, &dest, "synthetic", "writer").unwrap();
        let restored = Store::open(&dest).unwrap();
        assert_eq!(
            restored.semantic_shard_stats("synthetic").unwrap().shards,
            1
        );
        let recovered = restored
            .raw_object_get("synthetic", &context.raw_ref)
            .unwrap()
            .unwrap();
        assert_eq!(recovered, object);
        assert_eq!(
            restored
                .raw_objects_stats("synthetic")
                .unwrap()
                .quarantined_objects,
            1
        );
        let raw = gently_raw::open(
            &recovered,
            &context,
            &ReaderIdentities::from_native(vec![identity]),
        )
        .unwrap();
        assert_eq!(raw.fields["gently.prompt"], canary);
    }

    #[test]
    fn restore_rejects_triggers_views_and_missing_backup_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("source.db")).unwrap();
        let backup = dir.path().join("backup.db");
        store.backup(&backup, "synthetic", "writer").unwrap();

        let with_trigger = dir.path().join("trigger.db");
        std::fs::copy(&backup, &with_trigger).unwrap();
        Connection::open(&with_trigger)
            .unwrap()
            .execute_batch("CREATE TRIGGER evil AFTER DELETE ON outbox BEGIN SELECT 1; END;")
            .unwrap();
        assert!(matches!(
            Store::restore_backup(
                &with_trigger,
                &dir.path().join("out1.db"),
                "synthetic",
                "writer"
            ),
            Err(StoreError::InvalidBackup)
        ));

        let with_view = dir.path().join("view.db");
        std::fs::copy(&backup, &with_view).unwrap();
        Connection::open(&with_view)
            .unwrap()
            .execute_batch("CREATE VIEW sneaky AS SELECT 1;")
            .unwrap();
        assert!(matches!(
            Store::restore_backup(
                &with_view,
                &dir.path().join("out2.db"),
                "synthetic",
                "writer"
            ),
            Err(StoreError::InvalidBackup)
        ));

        let no_meta = dir.path().join("nometa.db");
        std::fs::copy(&backup, &no_meta).unwrap();
        Connection::open(&no_meta)
            .unwrap()
            .execute_batch("DROP TABLE backup_metadata;")
            .unwrap();
        assert!(matches!(
            Store::restore_backup(&no_meta, &dir.path().join("out3.db"), "synthetic", "writer"),
            Err(StoreError::InvalidBackup)
        ));

        // Whitespace-padded CREATE  VIRTUAL TABLE must be caught via pragma_table_list.
        let with_virtual = dir.path().join("virtual.db");
        std::fs::copy(&backup, &with_virtual).unwrap();
        let vconn = Connection::open(&with_virtual).unwrap();
        vconn.execute_batch("PRAGMA writable_schema = ON; INSERT INTO sqlite_master(type, name, tbl_name, rootpage, sql) VALUES ('table', 'v_rtree', 'v_rtree', 0, 'CREATE  VIRTUAL TABLE v_rtree USING rtree(id, minX, maxX)'); PRAGMA writable_schema = OFF;").unwrap();
        drop(vconn);
        assert!(matches!(
            Store::restore_backup(
                &with_virtual,
                &dir.path().join("out4.db"),
                "synthetic",
                "writer"
            ),
            Err(StoreError::InvalidBackup)
        ));

        // Expression indexes and unexpected tables must be rejected.
        let with_expr = dir.path().join("expr.db");
        std::fs::copy(&backup, &with_expr).unwrap();
        Connection::open(&with_expr)
            .unwrap()
            .execute_batch("CREATE INDEX evil_expr ON outbox(hex(zeroblob(16)));")
            .unwrap();
        assert!(matches!(
            Store::restore_backup(
                &with_expr,
                &dir.path().join("out5.db"),
                "synthetic",
                "writer"
            ),
            Err(StoreError::InvalidBackup)
        ));

        let with_extra_table = dir.path().join("extra.db");
        std::fs::copy(&backup, &with_extra_table).unwrap();
        Connection::open(&with_extra_table)
            .unwrap()
            .execute_batch("CREATE TABLE sneaky_extra (x TEXT);")
            .unwrap();
        assert!(matches!(
            Store::restore_backup(
                &with_extra_table,
                &dir.path().join("out6.db"),
                "synthetic",
                "writer"
            ),
            Err(StoreError::InvalidBackup)
        ));

        // Owner-read-only 0400 backup restores cleanly without mutating backup permissions.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let ro_backup = dir.path().join("ro-backup.db");
            std::fs::copy(&backup, &ro_backup).unwrap();
            std::fs::set_permissions(&ro_backup, std::fs::Permissions::from_mode(0o400)).unwrap();
            let ro_dest = dir.path().join("ro-restored.db");
            Store::restore_backup(&ro_backup, &ro_dest, "synthetic", "writer").unwrap();
            assert_eq!(
                std::fs::metadata(&ro_backup).unwrap().permissions().mode() & 0o777,
                0o400
            );
        }

        // DDL bypass regressions (generated without keyword, DEFAULT\t/(/**/), extra CHECK, partial WHERE without spaces, spoofed sqlite_autoindex).
        for (idx, sql) in [
            "ALTER TABLE outbox ADD COLUMN gen_col TEXT AS ('evil') VIRTUAL;",
            "ALTER TABLE outbox ADD COLUMN def_tab TEXT DEFAULT\t(hex(zeroblob(4)));",
            "ALTER TABLE outbox ADD COLUMN def_cmt TEXT DEFAULT/*c*/(hex(zeroblob(4)));",
            "CREATE INDEX raw_objects_pending_bad ON raw_objects(tenant_id)WHERE(tenant_id!='');",
        ]
        .into_iter()
        .enumerate()
        {
            let bad = dir.path().join(format!("ddl-bypass-{idx}.db"));
            std::fs::copy(&backup, &bad).unwrap();
            let c = Connection::open(&bad).unwrap();
            if idx == 3 {
                c.execute_batch("DROP INDEX IF EXISTS raw_objects_pending; CREATE INDEX raw_objects_pending ON raw_objects(tenant_id)WHERE(tenant_id!='');").unwrap();
            } else {
                c.execute_batch(sql).unwrap();
            }
            drop(c);
            assert!(
                matches!(
                    Store::restore_backup(
                        &bad,
                        &dir.path().join(format!("out-bypass-{idx}.db")),
                        "synthetic",
                        "writer"
                    ),
                    Err(StoreError::InvalidBackup)
                ),
                "expected InvalidBackup for {sql}"
            );
        }

        let extra_check = dir.path().join("extra-check.db");
        std::fs::copy(&backup, &extra_check).unwrap();
        let c = Connection::open(&extra_check).unwrap();
        c.execute_batch(
            "PRAGMA writable_schema = ON;
             UPDATE sqlite_master
             SET sql = 'CREATE TABLE backup_metadata (id INTEGER PRIMARY KEY CHECK(id = 1) CHECK(hex(zeroblob(4)) != ''''), version INTEGER NOT NULL, tenant_id TEXT NOT NULL, device_id TEXT NOT NULL)'
             WHERE type = 'table' AND name = 'backup_metadata';
             PRAGMA writable_schema = OFF;",
        )
        .unwrap();
        drop(c);
        assert!(matches!(
            Store::restore_backup(
                &extra_check,
                &dir.path().join("out-extra-check.db"),
                "synthetic",
                "writer"
            ),
            Err(StoreError::InvalidBackup)
        ));

        let spoofed_auto = dir.path().join("spoofed-autoindex.db");
        std::fs::copy(&backup, &spoofed_auto).unwrap();
        let c = Connection::open(&spoofed_auto).unwrap();
        c.execute_batch(
            "PRAGMA writable_schema = ON;
             INSERT INTO sqlite_master(type, name, tbl_name, rootpage, sql)
             VALUES ('index', 'sqlite_autoindex_evil_1', 'outbox', 0, 'CREATE INDEX sqlite_autoindex_evil_1 ON outbox(id)');
             PRAGMA writable_schema = OFF;",
        )
        .unwrap();
        drop(c);
        assert!(matches!(
            Store::restore_backup(
                &spoofed_auto,
                &dir.path().join("out-spoofed-auto.db"),
                "synthetic",
                "writer"
            ),
            Err(StoreError::InvalidBackup)
        ));
    }
}
