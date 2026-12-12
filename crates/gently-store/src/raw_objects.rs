//! Immutable tenant-scoped ciphertext storage and the ciphertext upload queue.

use crate::{Result, Store, StoreError};
use gently_raw::RawObject;
use rusqlite::OptionalExtension;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RawObjectStats {
    pub objects: usize,
    pub bytes: u64,
    pub pending_objects: usize,
    pub pending_bytes: u64,
    pub delivered_objects: usize,
    pub delivered_bytes: u64,
    pub quarantined_objects: usize,
    pub quarantined_bytes: u64,
    pub last_rejection_status: Option<u16>,
}

impl Store {
    /// Retain a rejected ciphertext object outside the active upload queue.
    pub fn raw_object_quarantine(&self, tenant_id: &str, raw_ref: &str, status: u16) -> Result<()> {
        if !matches!(status, 400 | 409 | 413 | 422) {
            return Err(StoreError::InvalidRawObject);
        }
        let immediate_tx = if self.conn.is_autocommit() {
            Some(rusqlite::Transaction::new_unchecked(
                &self.conn,
                rusqlite::TransactionBehavior::Immediate,
            )?)
        } else {
            None
        };
        let prev: Option<(i64, Option<i64>, i64)> = self
            .conn
            .query_row(
                "SELECT synced, rejected_status, length(CAST(object_json AS BLOB))
                 FROM raw_objects WHERE tenant_id = ?1 AND raw_ref = ?2",
                rusqlite::params![tenant_id, raw_ref],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let updated = self.conn.execute(
            "UPDATE raw_objects SET rejected_status = ?3, rejected_unix_nano = strftime('%s','now') * 1000000000
             WHERE tenant_id = ?1 AND raw_ref = ?2 AND synced = 0",
            rusqlite::params![tenant_id, raw_ref, status],
        )?;
        if updated > 0 {
            if let Some((0, None, bytes)) = prev {
                self.bump_raw_stats(tenant_id, 0, 0, -1, -bytes, 0, 0, 1, bytes)?;
            }
        }
        if let Some(tx) = immediate_tx {
            tx.commit()?;
        }
        Ok(())
    }

    /// Explicitly retry retained ciphertext after correcting the collector.
    pub fn raw_objects_retry_quarantined(&self, tenant_id: &str) -> Result<usize> {
        let immediate_tx = if self.conn.is_autocommit() {
            Some(rusqlite::Transaction::new_unchecked(
                &self.conn,
                rusqlite::TransactionBehavior::Immediate,
            )?)
        } else {
            None
        };
        let (retrying_count, retrying_bytes): (i64, i64) = self.conn.query_row(
            "SELECT count(*), COALESCE(SUM(length(CAST(object_json AS BLOB))), 0)
             FROM raw_objects
             WHERE tenant_id = ?1 AND synced = 0 AND rejected_status IS NOT NULL",
            [tenant_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let updated = self.conn.execute(
            "UPDATE raw_objects SET rejected_status = NULL, rejected_unix_nano = NULL
             WHERE tenant_id = ?1 AND synced = 0 AND rejected_status IS NOT NULL",
            [tenant_id],
        )?;
        if retrying_count > 0 {
            self.bump_raw_stats(
                tenant_id,
                0,
                0,
                retrying_count,
                retrying_bytes,
                0,
                0,
                -retrying_count,
                -retrying_bytes,
            )?;
        }
        if let Some(tx) = immediate_tx {
            tx.commit()?;
        }
        Ok(updated)
    }

    /// Retain locally captured ciphertext until an exporter acknowledges it.
    pub fn raw_object_put(&self, object: &RawObject) -> Result<()> {
        self.insert_raw_object(object, false)
    }

    /// Store independently encrypted children and their manifest as one
    /// dependency group. The manifest remains queued until every chunk has
    /// been accepted by the collector, so span refs cannot become remotely
    /// visible while their event is incomplete.
    pub fn raw_object_put_chunked(&self, chunks: &[RawObject], manifest: &RawObject) -> Result<()> {
        if chunks.is_empty() || chunks.len() > 64 || manifest.context.raw_ref.is_empty() {
            return Err(StoreError::InvalidRawObject);
        }
        let mut seen_chunks = std::collections::HashSet::with_capacity(chunks.len());
        for chunk in chunks {
            if chunk.context.raw_ref.is_empty()
                || chunk.context.tenant_id != manifest.context.tenant_id
                || chunk.context.device_id != manifest.context.device_id
                || chunk.context.key_epoch != manifest.context.key_epoch
                || chunk.context.raw_ref == manifest.context.raw_ref
                || chunk.context.session_id != manifest.context.session_id
                || chunk.context.harness != manifest.context.harness
                || chunk.context.event != manifest.context.event
                || !seen_chunks.insert(chunk.context.raw_ref.as_str())
            {
                return Err(StoreError::InvalidRawObject);
            }
        }
        struct SavepointGuard<'a>(&'a rusqlite::Connection, bool);
        impl Drop for SavepointGuard<'_> {
            fn drop(&mut self) {
                if self.1 {
                    let _ = self.0.execute_batch(
                        "ROLLBACK TO SAVEPOINT raw_chunked_put; RELEASE SAVEPOINT raw_chunked_put",
                    );
                }
            }
        }
        let immediate_tx = if self.conn.is_autocommit() {
            Some(rusqlite::Transaction::new_unchecked(
                &self.conn,
                rusqlite::TransactionBehavior::Immediate,
            )?)
        } else {
            None
        };
        self.conn.execute_batch("SAVEPOINT raw_chunked_put")?;
        let mut guard = SavepointGuard(&self.conn, true);
        let manifest_existed = self
            .raw_object_get(&manifest.context.tenant_id, &manifest.context.raw_ref)?
            .is_some();
        for chunk in chunks {
            self.insert_raw_object(chunk, false)?;
        }
        self.insert_raw_object(manifest, false)?;
        let expected_refs: Vec<&str> = chunks.iter().map(|c| c.context.raw_ref.as_str()).collect();
        let mut dep_stmt = self.conn.prepare(
            "SELECT chunk_ref FROM raw_object_dependencies
             WHERE tenant_id = ?1 AND manifest_ref = ?2
             ORDER BY chunk_index ASC, chunk_ref ASC",
        )?;
        let existing_deps: Vec<String> = dep_stmt
            .query_map(
                rusqlite::params![manifest.context.tenant_id, manifest.context.raw_ref],
                |r| r.get(0),
            )?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        drop(dep_stmt);
        if manifest_existed {
            let matches = existing_deps.len() == expected_refs.len()
                && existing_deps
                    .iter()
                    .zip(expected_refs.iter())
                    .all(|(a, b)| a.as_str() == *b);
            if !matches {
                return Err(StoreError::RawObjectConflict);
            }
        } else {
            if !existing_deps.is_empty() {
                return Err(StoreError::RawObjectConflict);
            }
            for (index, chunk) in chunks.iter().enumerate() {
                self.conn.execute(
                    "INSERT INTO raw_object_dependencies (tenant_id, manifest_ref, chunk_ref, chunk_index)
                     VALUES (?1, ?2, ?3, ?4)",
                    rusqlite::params![
                        manifest.context.tenant_id,
                        manifest.context.raw_ref,
                        chunk.context.raw_ref,
                        index as i64
                    ],
                )?;
            }
        }
        guard.1 = false;
        self.conn
            .execute_batch("RELEASE SAVEPOINT raw_chunked_put")?;
        if let Some(tx) = immediate_tx {
            tx.commit()?;
        }
        Ok(())
    }

    /// Cache remotely fetched ciphertext without scheduling another upload.
    pub fn raw_object_cache(&self, object: &RawObject) -> Result<()> {
        self.insert_raw_object(object, true)
    }

    fn insert_raw_object(&self, object: &RawObject, synced: bool) -> Result<()> {
        object
            .validate()
            .map_err(|_| StoreError::InvalidRawObject)?;
        let json = serde_json::to_string(object).map_err(|_| StoreError::InvalidRawObject)?;
        if let Some(existing) =
            self.raw_object_get(&object.context.tenant_id, &object.context.raw_ref)?
        {
            return if existing == *object {
                Ok(())
            } else {
                Err(StoreError::RawObjectConflict)
            };
        }
        // Preserve every object until explicit deletion. A fixed total-store
        // budget would silently stop capture even after successful uploads.
        // Compute MAX(created_unix_nano) via two O(log N) B-tree right-edge
        // seeks on `raw_objects_pending (tenant_id, synced, created_unix_nano)`
        // instead of scanning all rows for `tenant_id`.
        let max_created: i64 = self.conn.query_row(
            "SELECT MAX(
               COALESCE((SELECT MAX(created_unix_nano) FROM raw_objects WHERE tenant_id = ?1 AND synced = 0), -1),
               COALESCE((SELECT MAX(created_unix_nano) FROM raw_objects WHERE tenant_id = ?1 AND synced = 1), -1)
             )",
            [&object.context.tenant_id],
            |r| r.get(0),
        )?;
        let next_min = if max_created >= 0 {
            max_created.saturating_add(1)
        } else {
            0
        };
        let inserted = self.conn.execute(
            "INSERT INTO raw_objects (tenant_id, raw_ref, object_json, created_unix_nano, synced)
             VALUES (?1, ?2, ?3,
                     MAX(strftime('%s','now') * 1000000000, ?4),
                     ?5)
             ON CONFLICT(tenant_id, raw_ref) DO NOTHING",
            rusqlite::params![
                object.context.tenant_id,
                object.context.raw_ref,
                json,
                next_min,
                synced
            ],
        )?;
        if inserted == 1 {
            let bytes = json.len() as i64;
            if synced {
                self.bump_raw_stats(&object.context.tenant_id, 1, bytes, 0, 0, 1, bytes, 0, 0)?;
            } else {
                self.bump_raw_stats(&object.context.tenant_id, 1, bytes, 1, bytes, 0, 0, 0, 0)?;
            }
            return Ok(());
        }
        match self.raw_object_get(&object.context.tenant_id, &object.context.raw_ref)? {
            Some(existing) if existing == *object => Ok(()),
            _ => Err(StoreError::RawObjectConflict),
        }
    }

    pub fn raw_object_get(&self, tenant_id: &str, raw_ref: &str) -> Result<Option<RawObject>> {
        let json: Option<String> = self
            .conn
            .query_row(
                "SELECT object_json FROM raw_objects WHERE tenant_id = ?1 AND raw_ref = ?2",
                rusqlite::params![tenant_id, raw_ref],
                |r| r.get(0),
            )
            .optional()?;
        json.map(|json| decode_object(&json, tenant_id, raw_ref))
            .transpose()
    }

    /// Read pending objects without consuming them; failed uploads retry these
    /// exact bytes and references.
    pub fn raw_objects_pending(&self, tenant_id: &str, limit: usize) -> Result<Vec<RawObject>> {
        let mut stmt = self.conn.prepare(
            "SELECT raw_ref, object_json FROM raw_objects AS object WHERE tenant_id = ?1 AND synced = 0 AND rejected_status IS NULL
             AND NOT EXISTS (
               SELECT 1 FROM raw_object_dependencies AS dependency
               LEFT JOIN raw_objects AS chunk
                 ON chunk.tenant_id = dependency.tenant_id AND chunk.raw_ref = dependency.chunk_ref
               WHERE dependency.tenant_id = object.tenant_id
                 AND dependency.manifest_ref = object.raw_ref
                 AND (chunk.raw_ref IS NULL OR chunk.synced = 0 OR chunk.rejected_status IS NOT NULL)
             )
             ORDER BY created_unix_nano, raw_ref LIMIT ?2",
        )?;
        let rows = stmt
            .query_map(
                rusqlite::params![tenant_id, i64::try_from(limit).unwrap_or(i64::MAX)],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        rows.into_iter()
            .map(|(raw_ref, json)| decode_object(&json, tenant_id, &raw_ref))
            .collect()
    }

    /// Acknowledge only the authenticated tenant's successfully uploaded refs.
    pub fn raw_objects_mark_synced(&self, tenant_id: &str, raw_refs: &[String]) -> Result<()> {
        let tx = rusqlite::Transaction::new_unchecked(
            &self.conn,
            rusqlite::TransactionBehavior::Immediate,
        )?;
        let mut d_pending_n = 0i64;
        let mut d_pending_b = 0i64;
        let mut d_delivered_n = 0i64;
        let mut d_delivered_b = 0i64;
        let mut d_quar_n = 0i64;
        let mut d_quar_b = 0i64;
        for raw_ref in raw_refs {
            let prev: Option<(i64, Option<i64>, i64)> = tx
                .query_row(
                    "SELECT synced, rejected_status, length(CAST(object_json AS BLOB))
                     FROM raw_objects WHERE tenant_id = ?1 AND raw_ref = ?2",
                    rusqlite::params![tenant_id, raw_ref],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?;
            tx.execute(
                "UPDATE raw_objects
                 SET synced = 1, rejected_status = NULL, rejected_unix_nano = NULL
                 WHERE tenant_id = ?1 AND raw_ref = ?2",
                rusqlite::params![tenant_id, raw_ref],
            )?;
            if let Some((0, rej, bytes)) = prev {
                d_delivered_n += 1;
                d_delivered_b += bytes;
                if rej.is_some() {
                    d_quar_n -= 1;
                    d_quar_b -= bytes;
                } else {
                    d_pending_n -= 1;
                    d_pending_b -= bytes;
                }
            }
        }
        if d_delivered_n > 0 {
            self.bump_raw_stats(
                tenant_id,
                0,
                0,
                d_pending_n,
                d_pending_b,
                d_delivered_n,
                d_delivered_b,
                d_quar_n,
                d_quar_b,
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn raw_objects_len(&self) -> Result<usize> {
        let count: i64 = self
            .conn
            .query_row("SELECT count(*) FROM raw_objects", [], |r| r.get(0))?;
        Ok(count as usize)
    }

    /// Encoded ciphertext object bytes; excludes SQLite page and WAL overhead.
    ///
    /// Served in O(1) from `raw_object_stats` once seeded, avoiding multi-GB
    /// overflow-page scans on `gently status`. On the first call for a tenant
    /// after upgrading an existing store, computes and caches the summary once.
    pub fn raw_objects_stats(&self, tenant_id: &str) -> Result<RawObjectStats> {
        let fetch_last_rejection = || -> Result<Option<u16>> {
            Ok(self
                .conn
                .query_row(
                    "SELECT rejected_status FROM raw_objects
                     WHERE tenant_id = ?1 AND synced = 0 AND rejected_status IS NOT NULL
                     ORDER BY rejected_unix_nano DESC, raw_ref DESC LIMIT 1",
                    [tenant_id],
                    |r| r.get(0),
                )
                .optional()?
                .flatten())
        };

        if let Some(mut stats) = self.read_cached_raw_stats(tenant_id)? {
            // Skip scanning pending rows when zero objects are quarantined.
            if stats.quarantined_objects > 0 {
                stats.last_rejection_status = fetch_last_rejection()?;
            }
            return Ok(stats);
        }

        // Seed the cached summary once (inside an immediate transaction when
        // autocommitting, so concurrent inserts cannot be double-counted).
        let immediate_tx = if self.conn.is_autocommit() {
            Some(rusqlite::Transaction::new_unchecked(
                &self.conn,
                rusqlite::TransactionBehavior::Immediate,
            )?)
        } else {
            None
        };
        if let Some(mut stats) = self.read_cached_raw_stats(tenant_id)? {
            if let Some(tx) = immediate_tx {
                tx.commit()?;
            }
            if stats.quarantined_objects > 0 {
                stats.last_rejection_status = fetch_last_rejection()?;
            }
            return Ok(stats);
        }
        let mut stats: RawObjectStats = self.conn.query_row(
            "SELECT count(*), COALESCE(SUM(length(CAST(object_json AS BLOB))), 0),
                    COALESCE(SUM(CASE WHEN synced = 0 AND rejected_status IS NULL THEN 1 ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN synced = 0 AND rejected_status IS NULL THEN length(CAST(object_json AS BLOB)) ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN synced = 1 THEN 1 ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN synced = 1 THEN length(CAST(object_json AS BLOB)) ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN rejected_status IS NOT NULL THEN 1 ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN rejected_status IS NOT NULL THEN length(CAST(object_json AS BLOB)) ELSE 0 END), 0)
             FROM raw_objects WHERE tenant_id = ?1",
            [tenant_id],
            |row| {
                Ok(RawObjectStats {
                    objects: row.get::<_, i64>(0)? as usize,
                    bytes: row.get::<_, i64>(1)? as u64,
                    pending_objects: row.get::<_, i64>(2)? as usize,
                    pending_bytes: row.get::<_, i64>(3)? as u64,
                    delivered_objects: row.get::<_, i64>(4)? as usize,
                    delivered_bytes: row.get::<_, i64>(5)? as u64,
                    quarantined_objects: row.get::<_, i64>(6)? as usize,
                    quarantined_bytes: row.get::<_, i64>(7)? as u64,
                    last_rejection_status: None,
                })
            },
        )?;
        // Only persist the cache row when this tenant already has data (or when
        // the table is seeded on demand) so read-only checks on unrelated
        // tenants do not create phantom rows.
        if stats.objects > 0 {
            self.conn.execute(
                "INSERT OR REPLACE INTO raw_object_stats (
                   tenant_id, objects, bytes, pending_objects, pending_bytes,
                   delivered_objects, delivered_bytes, quarantined_objects, quarantined_bytes
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                rusqlite::params![
                    tenant_id,
                    stats.objects as i64,
                    stats.bytes as i64,
                    stats.pending_objects as i64,
                    stats.pending_bytes as i64,
                    stats.delivered_objects as i64,
                    stats.delivered_bytes as i64,
                    stats.quarantined_objects as i64,
                    stats.quarantined_bytes as i64,
                ],
            )?;
        }
        if let Some(tx) = immediate_tx {
            tx.commit()?;
        }
        if stats.quarantined_objects > 0 {
            stats.last_rejection_status = fetch_last_rejection()?;
        }
        Ok(stats)
    }

    fn read_cached_raw_stats(&self, tenant_id: &str) -> Result<Option<RawObjectStats>> {
        Ok(self
            .conn
            .query_row(
                "SELECT objects, bytes, pending_objects, pending_bytes,
                        delivered_objects, delivered_bytes,
                        quarantined_objects, quarantined_bytes
                 FROM raw_object_stats WHERE tenant_id = ?1",
                [tenant_id],
                |row| {
                    Ok(RawObjectStats {
                        objects: row.get::<_, i64>(0)?.max(0) as usize,
                        bytes: row.get::<_, i64>(1)?.max(0) as u64,
                        pending_objects: row.get::<_, i64>(2)?.max(0) as usize,
                        pending_bytes: row.get::<_, i64>(3)?.max(0) as u64,
                        delivered_objects: row.get::<_, i64>(4)?.max(0) as usize,
                        delivered_bytes: row.get::<_, i64>(5)?.max(0) as u64,
                        quarantined_objects: row.get::<_, i64>(6)?.max(0) as usize,
                        quarantined_bytes: row.get::<_, i64>(7)?.max(0) as u64,
                        last_rejection_status: None,
                    })
                },
            )
            .optional()?)
    }

    /// Apply deltas to an already-seeded `raw_object_stats` row for `tenant_id`.
    /// If no row exists yet (pre-upgrade DB before first `gently status`), this
    /// is a no-op and the first `raw_objects_stats` call seeds the exact totals.
    #[allow(clippy::too_many_arguments)]
    fn bump_raw_stats(
        &self,
        tenant_id: &str,
        objects: i64,
        bytes: i64,
        pending_objects: i64,
        pending_bytes: i64,
        delivered_objects: i64,
        delivered_bytes: i64,
        quarantined_objects: i64,
        quarantined_bytes: i64,
    ) -> Result<()> {
        self.conn.execute(
            "UPDATE raw_object_stats
             SET objects = MAX(0, objects + ?2),
                 bytes = MAX(0, bytes + ?3),
                 pending_objects = MAX(0, pending_objects + ?4),
                 pending_bytes = MAX(0, pending_bytes + ?5),
                 delivered_objects = MAX(0, delivered_objects + ?6),
                 delivered_bytes = MAX(0, delivered_bytes + ?7),
                 quarantined_objects = MAX(0, quarantined_objects + ?8),
                 quarantined_bytes = MAX(0, quarantined_bytes + ?9)
             WHERE tenant_id = ?1",
            rusqlite::params![
                tenant_id,
                objects,
                bytes,
                pending_objects,
                pending_bytes,
                delivered_objects,
                delivered_bytes,
                quarantined_objects,
                quarantined_bytes,
            ],
        )?;
        Ok(())
    }
}

fn decode_object(json: &str, tenant_id: &str, raw_ref: &str) -> Result<RawObject> {
    let object: RawObject = serde_json::from_str(json).map_err(|_| StoreError::InvalidRawObject)?;
    object
        .validate()
        .map_err(|_| StoreError::InvalidRawObject)?;
    if object.context.tenant_id != tenant_id || object.context.raw_ref != raw_ref {
        return Err(StoreError::InvalidRawObject);
    }
    Ok(object)
}

#[cfg(test)]
mod tests {
    use crate::Store;
    use gently_raw::{
        Manifest, OwnerKey, RawContext, RawObject, Recipient, TrustPin, VerifiedManifest,
    };
    use std::collections::BTreeMap;

    fn object(tenant: &str, raw_ref: &str, value: &str) -> RawObject {
        let identity = gently_raw::generate_device_identity();
        let owner = OwnerKey::generate();
        let manifest = Manifest {
            version: 1,
            tenant_id: tenant.into(),
            key_epoch: 1,
            expires_unix_secs: 4_102_444_800,
            readers: vec![Recipient {
                device_id: "reader".into(),
                key_id: "key".into(),
                recipient: identity.to_public().to_string(),
            }],
        };
        let pin = TrustPin {
            tenant_id: tenant.into(),
            owner_verify_key_b64: owner.verification_key_b64(),
            min_epoch: 1,
            manifest_digest: gently_raw::manifest_digest(&manifest).unwrap(),
        };
        let verified =
            VerifiedManifest::verify(&gently_raw::sign_manifest(manifest, &owner).unwrap(), &pin)
                .unwrap();
        gently_raw::seal(
            &verified,
            RawContext {
                tenant_id: tenant.into(),
                device_id: "writer".into(),
                key_epoch: 1,
                raw_ref: raw_ref.into(),
                session_id: "session".into(),
                harness: "codex".into(),
                event: "UserPromptSubmit".into(),
            },
            BTreeMap::from([("gently.prompt".into(), value.into())]),
            BTreeMap::from([("gently.prompt".into(), vec!["0123456789abcdef".into()])]),
        )
        .unwrap()
    }

    #[test]
    fn rejected_ciphertext_is_retained_and_explicit_retry_is_tenant_scoped() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("state.db")).unwrap();
        let reference = "0123456789abcdef0123456789abcdef";
        let first = object("personal", reference, "private rejection canary");
        let other = object("other", reference, "other fixture");
        store.raw_object_put(&first).unwrap();
        store.raw_object_put(&other).unwrap();
        store
            .raw_object_quarantine("personal", reference, 409)
            .unwrap();
        let stats = store.raw_objects_stats("personal").unwrap();
        assert_eq!(stats.pending_objects, 0);
        assert_eq!(stats.quarantined_objects, 1);
        assert!(stats.quarantined_bytes > 0);
        assert_eq!(stats.last_rejection_status, Some(409));
        assert!(store
            .raw_objects_pending("personal", 10)
            .unwrap()
            .is_empty());
        assert_eq!(
            store.raw_object_get("personal", reference).unwrap(),
            Some(first.clone())
        );
        assert_eq!(store.raw_objects_pending("other", 10).unwrap(), vec![other]);
        assert_eq!(store.raw_objects_retry_quarantined("other").unwrap(), 0);
        assert_eq!(store.raw_objects_retry_quarantined("personal").unwrap(), 1);
        assert_eq!(
            store.raw_objects_pending("personal", 10).unwrap(),
            vec![first]
        );
        assert_eq!(
            store
                .raw_objects_stats("personal")
                .unwrap()
                .quarantined_objects,
            0
        );
    }

    #[test]
    fn raw_objects_are_tenant_scoped_immutable_and_ciphertext_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        let store = Store::open(&path).unwrap();
        let reference = "0123456789abcdef0123456789abcdef";
        let first = object("personal", reference, "private canary fixture");
        store.raw_object_put(&first).unwrap();
        store.raw_object_put(&first).unwrap();
        assert_eq!(store.raw_objects_len().unwrap(), 1);
        assert_eq!(
            store.raw_object_get("personal", reference).unwrap(),
            Some(first.clone())
        );
        assert!(store.raw_object_get("other", reference).unwrap().is_none());
        let conflict = object("personal", reference, "different fixture");
        assert!(store.raw_object_put(&conflict).is_err());
        store
            .raw_object_put(&object("other", reference, "other tenant fixture"))
            .unwrap();
        assert_eq!(store.raw_objects_len().unwrap(), 2);
        for suffix in ["", "-wal"] {
            let bytes = std::fs::read(format!("{}{suffix}", path.display())).unwrap();
            assert!(!bytes
                .windows(b"private canary fixture".len())
                .any(|w| w == b"private canary fixture"));
        }
    }

    #[test]
    fn ciphertext_upload_queue_retries_and_remote_cache_is_not_requeued() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("state.db")).unwrap();
        let first = object("personal", "00000000000000000000000000000001", "fixture");
        let cached = object(
            "personal",
            "00000000000000000000000000000002",
            "remote fixture",
        );
        store.raw_object_put(&first).unwrap();
        store.raw_object_cache(&cached).unwrap();
        assert_eq!(
            store.raw_objects_pending("personal", 10).unwrap(),
            vec![first.clone()]
        );
        assert_eq!(
            store.raw_objects_pending("personal", 10).unwrap(),
            vec![first.clone()]
        );
        store
            .raw_objects_mark_synced("other", std::slice::from_ref(&first.context.raw_ref))
            .unwrap();
        assert_eq!(store.raw_objects_pending("personal", 10).unwrap().len(), 1);
        store
            .raw_objects_mark_synced("personal", std::slice::from_ref(&first.context.raw_ref))
            .unwrap();
        assert!(store
            .raw_objects_pending("personal", 10)
            .unwrap()
            .is_empty());
        assert_eq!(
            store
                .raw_object_get("personal", &cached.context.raw_ref)
                .unwrap(),
            Some(cached)
        );
    }

    #[test]
    fn event_failure_rolls_back_ciphertext_and_spans_together() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("state.db")).unwrap();
        let object = object("personal", "00000000000000000000000000000001", "fixture");
        let result: crate::Result<()> = store.transaction(|store| {
            store.raw_object_put(&object)?;
            store.outbox_enqueue("synthetic envelope")?;
            Err(crate::StoreError::InvalidRawObject)
        });
        assert!(result.is_err());
        assert_eq!(store.raw_objects_len().unwrap(), 0);
        assert_eq!(store.outbox_len().unwrap(), 0);
    }

    #[test]
    fn capture_continues_past_the_old_total_byte_limit_without_evicting_ciphertext() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("state.db")).unwrap();
        let first = object(
            "personal",
            "00000000000000000000000000000001",
            "retained fixture",
        );
        // JSON whitespace preserves a valid, decryptable object while filling
        // the old total-store budget without generating hundreds of keys.
        let mut json = serde_json::to_string(&first).unwrap();
        json.extend(std::iter::repeat_n(' ', 64 * 1024 * 1024));
        store.conn.execute(
            "INSERT INTO raw_objects (tenant_id, raw_ref, object_json, created_unix_nano, synced) VALUES (?1, ?2, ?3, '1', 0)",
            rusqlite::params![first.context.tenant_id, first.context.raw_ref, json],
        ).unwrap();
        drop(json);
        let second = object(
            "personal",
            "00000000000000000000000000000002",
            "new fixture",
        );
        store.raw_object_put(&second).unwrap();
        assert_eq!(
            store
                .raw_object_get("personal", &first.context.raw_ref)
                .unwrap(),
            Some(first)
        );
        assert_eq!(
            store
                .raw_object_get("personal", &second.context.raw_ref)
                .unwrap(),
            Some(second)
        );
        let stats = store.raw_objects_stats("personal").unwrap();
        assert_eq!(stats.objects, 2);
        assert_eq!(stats.pending_objects, 2);
        assert!(stats.bytes > 64 * 1024 * 1024);
    }

    #[test]
    fn acknowledged_ciphertext_is_retained_and_stats_track_pending_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("state.db")).unwrap();
        let first = object(
            "personal",
            "00000000000000000000000000000001",
            "first fixture",
        );
        let bytes = serde_json::to_vec(&first).unwrap().len();
        store.raw_object_put(&first).unwrap();
        store.raw_object_put(&first).unwrap();
        assert_eq!(
            store
                .raw_object_get("personal", &first.context.raw_ref)
                .unwrap(),
            Some(first)
        );
        assert_eq!(store.raw_objects_len().unwrap(), 1);
        let stats = store.raw_objects_stats("personal").unwrap();
        assert_eq!(stats.objects, 1);
        assert_eq!(stats.pending_objects, 1);
        assert_eq!(stats.delivered_objects, 0);
        assert_eq!(stats.bytes, bytes as u64);
        assert_eq!(stats.pending_bytes, bytes as u64);
        store
            .raw_objects_mark_synced("personal", &["00000000000000000000000000000001".into()])
            .unwrap();
        let stats = store.raw_objects_stats("personal").unwrap();
        assert_eq!(stats.objects, 1);
        assert_eq!(stats.pending_objects, 0);
        assert_eq!(stats.delivered_objects, 1);
        assert_eq!(stats.delivered_bytes, bytes as u64);
        assert_eq!(stats.bytes, bytes as u64);
        assert_eq!(stats.pending_bytes, 0);
        assert_eq!(store.raw_objects_stats("other").unwrap().bytes, 0);
    }

    #[test]
    fn encrypted_manifest_waits_for_every_chunk_delivery() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("state.db")).unwrap();
        let chunk_ref = "11111111111111111111111111111111";
        let manifest_ref = "22222222222222222222222222222222";
        let chunk = object("personal", chunk_ref, "chunk fixture");
        let manifest = object("personal", manifest_ref, "manifest fixture");
        store
            .raw_object_put_chunked(std::slice::from_ref(&chunk), &manifest)
            .unwrap();
        assert_eq!(
            store.raw_objects_pending("personal", 10).unwrap(),
            vec![chunk.clone()]
        );
        store
            .raw_objects_mark_synced("personal", &[chunk_ref.into()])
            .unwrap();
        assert_eq!(
            store.raw_objects_pending("personal", 10).unwrap(),
            vec![manifest.clone()]
        );

        let rejected_chunk_ref = "33333333333333333333333333333333";
        let rejected_manifest_ref = "44444444444444444444444444444444";
        let rejected_chunk = object("personal", rejected_chunk_ref, "rejected chunk");
        let rejected_manifest = object("personal", rejected_manifest_ref, "blocked manifest");
        store
            .raw_object_put_chunked(&[rejected_chunk], &rejected_manifest)
            .unwrap();
        store
            .raw_object_quarantine("personal", rejected_chunk_ref, 413)
            .unwrap();
        let pending = store.raw_objects_pending("personal", 10).unwrap();
        assert!(pending.contains(&manifest));
        assert!(!pending.contains(&rejected_manifest));
    }

    #[test]
    fn failed_chunked_put_rolls_back_chunks_without_orphans() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("state.db")).unwrap();
        let c1_ref = "55555555555555555555555555555555";
        let m_ref = "66666666666666666666666666666666";
        let c1 = object("personal", c1_ref, "chunk 1");
        let c_conflict = object("personal", "77777777777777777777777777777777", "chunk 2");
        let manifest = object("personal", m_ref, "manifest");
        // Duplicate chunk ref rejected up front.
        assert!(matches!(
            store.raw_object_put_chunked(&[c1.clone(), c1.clone()], &manifest),
            Err(crate::StoreError::InvalidRawObject)
        ));
        assert_eq!(store.raw_objects_len().unwrap(), 0);

        // Pre-seed a conflicting object at c1_ref so c_conflict succeeds then c1 fails -> rollback c_conflict.
        let conflicting = object("personal", c1_ref, "different plaintext");
        store.raw_object_put(&conflicting).unwrap();
        assert!(matches!(
            store.raw_object_put_chunked(&[c_conflict.clone(), c1], &manifest),
            Err(crate::StoreError::RawObjectConflict)
        ));
        // Neither `c_conflict` nor `manifest` should remain orphaned in raw_objects.
        assert_eq!(
            store
                .raw_object_get("personal", &c_conflict.context.raw_ref)
                .unwrap(),
            None
        );
        assert_eq!(store.raw_object_get("personal", m_ref).unwrap(), None);
        assert_eq!(store.raw_objects_len().unwrap(), 1);
    }

    #[test]
    fn chunked_put_enforces_key_epoch_immutable_dependencies_and_mark_synced_clears_rejection() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("state.db")).unwrap();
        let c1_ref = "88888888888888888888888888888888";
        let c2_ref = "99999999999999999999999999999999";
        let m_ref = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let mut c1_bad_epoch = object("personal", c1_ref, "chunk 1");
        c1_bad_epoch.context.key_epoch = 2;
        let manifest = object("personal", m_ref, "manifest");
        assert!(matches!(
            store.raw_object_put_chunked(&[c1_bad_epoch], &manifest),
            Err(crate::StoreError::InvalidRawObject)
        ));

        let c1 = object("personal", c1_ref, "chunk 1");
        let c2 = object("personal", c2_ref, "chunk 2");
        store
            .raw_object_put_chunked(&[c1.clone(), c2.clone()], &manifest)
            .unwrap();
        // Idempotent exact replay succeeds.
        store
            .raw_object_put_chunked(&[c1.clone(), c2.clone()], &manifest)
            .unwrap();
        // Swapped order or subset/superset of existing manifest returns RawObjectConflict cleanly.
        assert!(matches!(
            store.raw_object_put_chunked(&[c2, c1.clone()], &manifest),
            Err(crate::StoreError::RawObjectConflict)
        ));
        assert!(matches!(
            store.raw_object_put_chunked(&[c1], &manifest),
            Err(crate::StoreError::RawObjectConflict)
        ));

        // raw_objects_mark_synced clears rejected_status & rejected_unix_nano.
        store
            .raw_object_quarantine("personal", c1_ref, 413)
            .unwrap();
        assert_eq!(
            store
                .raw_objects_stats("personal")
                .unwrap()
                .quarantined_objects,
            1
        );
        store
            .raw_objects_mark_synced("personal", &[c1_ref.to_string()])
            .unwrap();
        let stats = store.raw_objects_stats("personal").unwrap();
        assert_eq!(stats.quarantined_objects, 0);
        assert_eq!(stats.last_rejection_status, None);
    }

    #[test]
    fn raw_object_stats_cache_tracks_lifecycle_and_lazy_seeding() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("state.db")).unwrap();

        // Insert two objects BEFORE the cache row exists (simulating upgraded DB).
        let r1 = "11111111111111111111111111111111";
        let r2 = "22222222222222222222222222222222";
        let r3 = "33333333333333333333333333333333";
        store
            .raw_object_put(&object("personal", r1, "first"))
            .unwrap();
        store
            .raw_object_put(&object("personal", r2, "second"))
            .unwrap();

        // First stats call lazily seeds `raw_object_stats`.
        let s0 = store.raw_objects_stats("personal").unwrap();
        assert_eq!(s0.objects, 2);
        assert_eq!(s0.pending_objects, 2);
        assert_eq!(s0.delivered_objects, 0);
        assert_eq!(s0.quarantined_objects, 0);
        assert!(s0.bytes > 0);
        assert_eq!(s0.pending_bytes, s0.bytes);

        // Subsequent writes update the cached row incrementally without drift.
        store
            .raw_object_put(&object("personal", r3, "third-payload"))
            .unwrap();
        let s1 = store.raw_objects_stats("personal").unwrap();
        assert_eq!(s1.objects, 3);
        assert_eq!(s1.pending_objects, 3);
        assert!(s1.bytes > s0.bytes);

        // Quarantine r2, mark r1 synced, then retry quarantined -> verify exact counts/bytes.
        store.raw_object_quarantine("personal", r2, 413).unwrap();
        let s2 = store.raw_objects_stats("personal").unwrap();
        assert_eq!(s2.pending_objects, 2);
        assert_eq!(s2.quarantined_objects, 1);
        assert_eq!(s2.delivered_objects, 0);
        assert_eq!(s2.last_rejection_status, Some(413));
        assert_eq!(
            s2.pending_bytes + s2.quarantined_bytes + s2.delivered_bytes,
            s2.bytes
        );

        store
            .raw_objects_mark_synced("personal", &[r1.to_string()])
            .unwrap();
        let s3 = store.raw_objects_stats("personal").unwrap();
        assert_eq!(s3.pending_objects, 1);
        assert_eq!(s3.delivered_objects, 1);
        assert_eq!(s3.quarantined_objects, 1);
        assert_eq!(
            s3.pending_bytes + s3.quarantined_bytes + s3.delivered_bytes,
            s3.bytes
        );

        assert_eq!(store.raw_objects_retry_quarantined("personal").unwrap(), 1);
        let s4 = store.raw_objects_stats("personal").unwrap();
        assert_eq!(s4.pending_objects, 2);
        assert_eq!(s4.delivered_objects, 1);
        assert_eq!(s4.quarantined_objects, 0);
        assert_eq!(s4.last_rejection_status, None);
        assert_eq!(
            s4.pending_bytes + s4.quarantined_bytes + s4.delivered_bytes,
            s4.bytes
        );
    }
}
