//! Encrypted semantic vector shard storage (`semantic_shards` &
//! `semantic_shard_spans`).
//!
//! Plaintext documents and embedding vectors never touch SQLite columns: only
//! coarse time bounds, model/dimension tags, public span IDs, sorted
//! `{field}.raw_ref` freshness keys, and opaque `age`-sealed `GSV2` blobs live
//! here.

use crate::{Result, Store, StoreError};
use rusqlite::{params, OptionalExtension, Row};
use std::collections::{HashMap, HashSet};

const PARTIAL_SHARD_THRESHOLD: i64 = 512;
// build_dynamic_shards uses a conservative 2x JSON-escape estimate over cleaned docs,
// so byte-full shards seal at ~2.1-2.7 MB. 2,000,000 separates full shards from partial ones.
pub const DEFAULT_PARTIAL_SHARD_MAX_SEALED_BYTES: usize = 2_000_000;
const SQL_PARAM_CHUNK: usize = 400;

fn int_col<T>(value: i64, col: usize) -> rusqlite::Result<T>
where
    T: TryFrom<i64>,
    <T as TryFrom<i64>>::Error: std::error::Error + Send + Sync + 'static,
{
    T::try_from(value).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(col, rusqlite::types::Type::Integer, Box::new(e))
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SemanticShardRecord {
    pub tenant_id: String,
    pub shard_id: String,
    pub model_id: String,
    pub dim: u32,
    pub key_epoch: u64,
    pub span_count: usize,
    pub min_start_unix_nano: i64,
    pub max_start_unix_nano: i64,
    pub sealed_blob: Vec<u8>,
    pub created_unix_nano: i64,
    pub updated_unix_nano: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SemanticModelStats {
    pub model_id: String,
    pub dim: u32,
    pub shards: usize,
    pub partial_shards: usize,
    pub spans: usize,
    pub bytes: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SemanticShardStats {
    pub shards: usize,
    pub partial_shards: usize,
    pub covered_spans: usize,
    pub sealed_bytes: u64,
    pub models: Vec<SemanticModelStats>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SemanticWatermark {
    pub tenant_id: String,
    pub model_id: String,
    pub dim: u32,
    pub scope: String,
    pub last_indexed_start_unix_nano: i64,
    pub oldest_indexed_start_unix_nano: i64,
    pub indexed_docs: usize,
    pub updated_unix_nano: i64,
}

fn watermark_from_row(r: &Row<'_>) -> rusqlite::Result<SemanticWatermark> {
    let dim_val: i64 = r.get(2)?;
    let docs_val: i64 = r.get(6)?;
    Ok(SemanticWatermark {
        tenant_id: r.get(0)?,
        model_id: r.get(1)?,
        dim: int_col(dim_val, 2)?,
        scope: r.get(3)?,
        last_indexed_start_unix_nano: r.get(4)?,
        oldest_indexed_start_unix_nano: r.get(5)?,
        indexed_docs: int_col(docs_val, 6)?,
        updated_unix_nano: r.get(7)?,
    })
}

fn shard_from_row(row: &Row<'_>) -> rusqlite::Result<SemanticShardRecord> {
    let dim: i64 = row.get(3)?;
    let key_epoch: i64 = row.get(4)?;
    let span_count: i64 = row.get(5)?;
    Ok(SemanticShardRecord {
        tenant_id: row.get(0)?,
        shard_id: row.get(1)?,
        model_id: row.get(2)?,
        dim: int_col(dim, 3)?,
        key_epoch: int_col(key_epoch, 4)?,
        span_count: int_col(span_count, 5)?,
        min_start_unix_nano: row.get(6)?,
        max_start_unix_nano: row.get(7)?,
        sealed_blob: row.get(8)?,
        created_unix_nano: row.get(9)?,
        updated_unix_nano: row.get(10)?,
    })
}

fn insert_shard_with_spans(
    conn: &rusqlite::Connection,
    shard: &SemanticShardRecord,
    spans: &[(String, String)],
    preserve_newer_conflicts: bool,
    force_update_span_ids: Option<&HashSet<String>>,
) -> Result<()> {
    if shard.tenant_id.is_empty()
        || shard.shard_id.is_empty()
        || shard.model_id.is_empty()
        || shard.dim == 0
        || shard.key_epoch == 0
        || shard.min_start_unix_nano > shard.max_start_unix_nano
        || gently_raw::validate_sealed_blob_ciphertext(&shard.sealed_blob).is_err()
        || spans.is_empty()
        || spans.len() != shard.span_count
    {
        return Err(StoreError::InvalidRawObject);
    }
    let mut seen_spans = HashSet::with_capacity(spans.len());
    for (span_id, _) in spans {
        if span_id.is_empty() || !seen_spans.insert(span_id.as_str()) {
            return Err(StoreError::InvalidRawObject);
        }
    }
    conn.execute(
        "DELETE FROM semantic_shard_spans WHERE tenant_id = ?1 AND shard_id = ?2",
        params![shard.tenant_id, shard.shard_id],
    )?;
    conn.execute(
        "INSERT INTO semantic_shards (
           tenant_id, shard_id, model_id, dim, key_epoch, span_count,
           min_start_unix_nano, max_start_unix_nano, sealed_blob,
           created_unix_nano, updated_unix_nano
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
         ON CONFLICT(tenant_id, shard_id) DO UPDATE SET
           model_id = excluded.model_id,
           dim = excluded.dim,
           key_epoch = excluded.key_epoch,
           span_count = excluded.span_count,
           min_start_unix_nano = excluded.min_start_unix_nano,
           max_start_unix_nano = excluded.max_start_unix_nano,
           sealed_blob = excluded.sealed_blob,
           updated_unix_nano = excluded.updated_unix_nano",
        params![
            shard.tenant_id,
            shard.shard_id,
            shard.model_id,
            i64::from(shard.dim),
            i64::try_from(shard.key_epoch).map_err(|_| StoreError::InvalidRawObject)?,
            i64::try_from(shard.span_count).map_err(|_| StoreError::InvalidRawObject)?,
            shard.min_start_unix_nano,
            shard.max_start_unix_nano,
            shard.sealed_blob,
            shard.created_unix_nano,
            shard.updated_unix_nano,
        ],
    )?;
    let upsert_sql = "INSERT INTO semantic_shard_spans (
           tenant_id, model_id, dim, span_id, shard_id, raw_refs_key
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT(tenant_id, model_id, dim, span_id) DO UPDATE SET
           shard_id = excluded.shard_id,
           raw_refs_key = excluded.raw_refs_key";
    let ignore_sql = "INSERT INTO semantic_shard_spans (
           tenant_id, model_id, dim, span_id, shard_id, raw_refs_key
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT(tenant_id, model_id, dim, span_id) DO NOTHING";
    let mut upsert_stmt =
        if !preserve_newer_conflicts || force_update_span_ids.is_some_and(|s| !s.is_empty()) {
            Some(conn.prepare(upsert_sql)?)
        } else {
            None
        };
    let mut ignore_stmt = if preserve_newer_conflicts {
        Some(conn.prepare(ignore_sql)?)
    } else {
        None
    };
    for (span_id, raw_refs_key) in spans {
        let use_upsert = !preserve_newer_conflicts
            || force_update_span_ids.is_some_and(|set| set.contains(span_id));
        let stmt = if use_upsert {
            upsert_stmt
                .as_mut()
                .expect("upsert statement prepared for forced updates")
        } else {
            ignore_stmt
                .as_mut()
                .expect("ignore statement prepared when preserving newer conflicts")
        };
        stmt.execute(params![
            shard.tenant_id,
            shard.model_id,
            i64::from(shard.dim),
            span_id,
            shard.shard_id,
            raw_refs_key,
        ])?;
    }
    Ok(())
}

fn prune_zombie_shards(conn: &rusqlite::Connection, tenant_id: &str) -> Result<()> {
    // Reconcile `span_count` for any shard that lost spans when a newer shard
    // claimed them via `ON CONFLICT(tenant_id, model_id, dim, span_id) DO UPDATE`.
    conn.execute(
        "UPDATE semantic_shards
         SET span_count = (
               SELECT COUNT(*) FROM semantic_shard_spans s
               WHERE s.tenant_id = semantic_shards.tenant_id
                 AND s.shard_id = semantic_shards.shard_id
             )
         WHERE tenant_id = ?1
           AND span_count != (
               SELECT COUNT(*) FROM semantic_shard_spans s
               WHERE s.tenant_id = semantic_shards.tenant_id
                 AND s.shard_id = semantic_shards.shard_id
             )",
        params![tenant_id],
    )?;
    conn.execute(
        "DELETE FROM semantic_shards
         WHERE tenant_id = ?1
           AND NOT EXISTS (
               SELECT 1 FROM semantic_shard_spans s
               WHERE s.tenant_id = semantic_shards.tenant_id
                 AND s.shard_id = semantic_shards.shard_id
           )",
        params![tenant_id],
    )?;
    Ok(())
}

impl Store {
    /// Persist an age-sealed vector shard together with its span-level freshness keys.
    pub fn semantic_shard_put(
        &self,
        shard: &SemanticShardRecord,
        spans: &[(String, String)],
    ) -> Result<()> {
        self.transaction(|s| -> Result<()> {
            insert_shard_with_spans(&s.conn, shard, spans, false, None)?;
            prune_zombie_shards(&s.conn, &shard.tenant_id)
        })
    }

    /// List partial sealed shards (`span_count < max_span_count` and
    /// `length(sealed_blob) < max_sealed_bytes`) for `(tenant_id, model_id, dim)`.
    pub fn semantic_shards_list_partial(
        &self,
        tenant_id: &str,
        model_id: &str,
        dim: u32,
        max_span_count: usize,
        max_sealed_bytes: usize,
        limit: usize,
    ) -> Result<Vec<SemanticShardRecord>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let mut stmt = self.conn.prepare(
            "SELECT tenant_id, shard_id, model_id, dim, key_epoch, span_count,
                    min_start_unix_nano, max_start_unix_nano, sealed_blob,
                    created_unix_nano, updated_unix_nano
             FROM semantic_shards
             WHERE tenant_id = ?1
               AND model_id = ?2
               AND dim = ?3
               AND span_count < ?4
               AND length(sealed_blob) < ?5
             ORDER BY max_start_unix_nano DESC, updated_unix_nano DESC
             LIMIT ?6",
        )?;
        let rows = stmt
            .query_map(
                params![
                    tenant_id,
                    model_id,
                    i64::from(dim),
                    i64::try_from(max_span_count).unwrap_or(i64::MAX),
                    i64::try_from(max_sealed_bytes).unwrap_or(i64::MAX),
                    i64::try_from(limit).unwrap_or(i64::MAX),
                ],
                shard_from_row,
            )?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// List sealed shards matching `(tenant_id, model_id, dim)` whose `[min, max]`
    /// timestamp interval overlaps the optional `[since_nano, until_nano]` window.
    pub fn semantic_shards_list(
        &self,
        tenant_id: &str,
        model_id: &str,
        dim: u32,
        since_nano: Option<i64>,
        until_nano: Option<i64>,
        limit: usize,
    ) -> Result<Vec<SemanticShardRecord>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let mut stmt = self.conn.prepare(
            "SELECT tenant_id, shard_id, model_id, dim, key_epoch, span_count,
                    min_start_unix_nano, max_start_unix_nano, sealed_blob,
                    created_unix_nano, updated_unix_nano
             FROM semantic_shards
             WHERE tenant_id = ?1
               AND model_id = ?2
               AND dim = ?3
               AND (?4 IS NULL OR max_start_unix_nano >= ?4)
               AND (?5 IS NULL OR min_start_unix_nano <= ?5)
             ORDER BY max_start_unix_nano DESC, updated_unix_nano DESC
             LIMIT ?6",
        )?;
        let rows = stmt
            .query_map(
                params![
                    tenant_id,
                    model_id,
                    i64::from(dim),
                    since_nano,
                    until_nano,
                    i64::try_from(limit).unwrap_or(i64::MAX),
                ],
                shard_from_row,
            )?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Fetch specific sealed shards by `shard_id` for a tenant.
    pub fn semantic_shards_by_ids(
        &self,
        tenant_id: &str,
        shard_ids: &[String],
    ) -> Result<Vec<SemanticShardRecord>> {
        if shard_ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut seen = HashSet::with_capacity(shard_ids.len());
        let unique: Vec<&str> = shard_ids
            .iter()
            .map(String::as_str)
            .filter(|id| seen.insert(*id))
            .collect();
        let tx = rusqlite::Transaction::new_unchecked(
            &self.conn,
            rusqlite::TransactionBehavior::Deferred,
        )?;
        let mut out = Vec::new();
        for chunk in unique.chunks(SQL_PARAM_CHUNK) {
            let placeholders = (0..chunk.len())
                .map(|i| format!("?{}", i + 2))
                .collect::<Vec<_>>()
                .join(", ");
            let sql = format!(
                "SELECT tenant_id, shard_id, model_id, dim, key_epoch, span_count,
                        min_start_unix_nano, max_start_unix_nano, sealed_blob,
                        created_unix_nano, updated_unix_nano
                 FROM semantic_shards
                 WHERE tenant_id = ?1 AND shard_id IN ({placeholders})"
            );
            let mut stmt = tx.prepare(&sql)?;
            let mut bind_params: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(chunk.len() + 1);
            bind_params.push(&tenant_id);
            for id in chunk {
                bind_params.push(id);
            }
            let rows = stmt
                .query_map(rusqlite::params_from_iter(bind_params), shard_from_row)?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            out.extend(rows);
        }
        tx.commit()?;
        Ok(out)
    }

    /// Return `span_id -> (shard_id, raw_refs_key)` for candidate spans already covered
    /// under `(tenant_id, model_id, dim)`.
    pub fn semantic_span_lookup(
        &self,
        tenant_id: &str,
        model_id: &str,
        dim: u32,
        span_ids: &[&str],
    ) -> Result<HashMap<String, (String, String)>> {
        let mut out = HashMap::new();
        if span_ids.is_empty() {
            return Ok(out);
        }
        let dim_i64 = i64::from(dim);
        let tx = rusqlite::Transaction::new_unchecked(
            &self.conn,
            rusqlite::TransactionBehavior::Deferred,
        )?;
        for chunk in span_ids.chunks(SQL_PARAM_CHUNK) {
            let placeholders = (0..chunk.len())
                .map(|i| format!("?{}", i + 4))
                .collect::<Vec<_>>()
                .join(", ");
            let sql = format!(
                "SELECT span_id, shard_id, raw_refs_key
                 FROM semantic_shard_spans
                 WHERE tenant_id = ?1 AND model_id = ?2 AND dim = ?3
                   AND span_id IN ({placeholders})"
            );
            let mut stmt = tx.prepare(&sql)?;
            let mut bind_params: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(chunk.len() + 3);
            bind_params.push(&tenant_id);
            bind_params.push(&model_id);
            bind_params.push(&dim_i64);
            for sid in chunk {
                bind_params.push(sid);
            }
            let mut rows = stmt.query(rusqlite::params_from_iter(bind_params))?;
            while let Some(row) = rows.next()? {
                let span_id: String = row.get(0)?;
                let shard_id: String = row.get(1)?;
                let raw_refs_key: String = row.get(2)?;
                out.insert(span_id, (shard_id, raw_refs_key));
            }
        }
        tx.commit()?;
        Ok(out)
    }

    /// Atomically replace a set of sealed shards (typically partial shards during
    /// compaction) with newly packed dense shards.
    pub fn semantic_shards_replace(
        &self,
        tenant_id: &str,
        old_shard_ids: &[String],
        new_shards: &[(SemanticShardRecord, Vec<(String, String)>)],
    ) -> Result<()> {
        let empty = HashSet::new();
        self.semantic_shards_replace_with_updates(tenant_id, old_shard_ids, new_shards, &empty)
    }

    /// Atomically replace `old_shard_ids` with `new_shards`. Spans listed in
    /// `force_update_span_ids` overwrite any older non-partial shard pointer,
    /// while carried-over compacted spans preserve newer concurrent writes.
    pub fn semantic_shards_replace_with_updates(
        &self,
        tenant_id: &str,
        old_shard_ids: &[String],
        new_shards: &[(SemanticShardRecord, Vec<(String, String)>)],
        force_update_span_ids: &HashSet<String>,
    ) -> Result<()> {
        self.transaction(|s| -> Result<()> {
            for shard_id in old_shard_ids {
                s.conn.execute(
                    "DELETE FROM semantic_shard_spans WHERE tenant_id = ?1 AND shard_id = ?2",
                    params![tenant_id, shard_id],
                )?;
                s.conn.execute(
                    "DELETE FROM semantic_shards WHERE tenant_id = ?1 AND shard_id = ?2",
                    params![tenant_id, shard_id],
                )?;
            }
            for (shard, spans) in new_shards {
                if shard.tenant_id != tenant_id {
                    return Err(StoreError::InvalidRawObject);
                }
                insert_shard_with_spans(&s.conn, shard, spans, true, Some(force_update_span_ids))?;
            }
            prune_zombie_shards(&s.conn, tenant_id)
        })
    }

    /// Atomically replace all sealed shards for `(tenant_id, model_id, dim)`.
    pub fn semantic_shards_replace_all_for_model(
        &self,
        tenant_id: &str,
        model_id: &str,
        dim: u32,
        new_shards: &[(SemanticShardRecord, Vec<(String, String)>)],
    ) -> Result<()> {
        self.transaction(|s| -> Result<()> {
            let dim_i64 = i64::from(dim);
            s.conn.execute(
                "DELETE FROM semantic_shard_spans
                 WHERE tenant_id = ?1 AND model_id = ?2 AND dim = ?3",
                params![tenant_id, model_id, dim_i64],
            )?;
            s.conn.execute(
                "DELETE FROM semantic_shards
                 WHERE tenant_id = ?1 AND model_id = ?2 AND dim = ?3",
                params![tenant_id, model_id, dim_i64],
            )?;
            for (shard, spans) in new_shards {
                if shard.tenant_id != tenant_id || shard.model_id != model_id || shard.dim != dim {
                    return Err(StoreError::InvalidRawObject);
                }
                insert_shard_with_spans(&s.conn, shard, spans, false, None)?;
            }
            prune_zombie_shards(&s.conn, tenant_id)
        })
    }

    /// Remove shards belonging to models or dimensions other than the active one.
    pub fn semantic_shards_prune_other_models(
        &self,
        tenant_id: &str,
        keep_model_id: &str,
        keep_dim: u32,
    ) -> Result<usize> {
        self.transaction(|s| -> Result<usize> {
            let keep_dim_i64 = i64::from(keep_dim);
            s.conn.execute(
                "DELETE FROM semantic_watermarks
                 WHERE tenant_id = ?1 AND (model_id != ?2 OR dim != ?3)",
                params![tenant_id, keep_model_id, keep_dim_i64],
            )?;
            s.conn.execute(
                "DELETE FROM semantic_shard_spans
                 WHERE tenant_id = ?1 AND (model_id != ?2 OR dim != ?3)",
                params![tenant_id, keep_model_id, keep_dim_i64],
            )?;
            let removed = s.conn.execute(
                "DELETE FROM semantic_shards
                 WHERE tenant_id = ?1 AND (model_id != ?2 OR dim != ?3)",
                params![tenant_id, keep_model_id, keep_dim_i64],
            )?;
            Ok(removed)
        })
    }

    /// Delete every semantic shard, span index row, and watermark for `tenant_id`.
    pub fn semantic_shards_clear(&self, tenant_id: &str) -> Result<usize> {
        self.transaction(|s| -> Result<usize> {
            s.conn.execute(
                "DELETE FROM semantic_watermarks WHERE tenant_id = ?1",
                params![tenant_id],
            )?;
            s.conn.execute(
                "DELETE FROM semantic_shard_spans WHERE tenant_id = ?1",
                params![tenant_id],
            )?;
            let removed = s.conn.execute(
                "DELETE FROM semantic_shards WHERE tenant_id = ?1",
                params![tenant_id],
            )?;
            Ok(removed)
        })
    }

    /// Count sealed shards for `(tenant_id, model_id, dim)`.
    pub fn semantic_shards_count(
        &self,
        tenant_id: &str,
        model_id: &str,
        dim: u32,
    ) -> Result<usize> {
        let count: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM semantic_shards
             WHERE tenant_id = ?1 AND model_id = ?2 AND dim = ?3",
            params![tenant_id, model_id, i64::from(dim)],
            |r| r.get(0),
        )?;
        usize::try_from(count).map_err(|_| StoreError::InvalidRawObject)
    }

    /// Count sealed shards overlapping `[since_nano, until_nano]` without reading blobs.
    pub fn semantic_shards_count_overlapping(
        &self,
        tenant_id: &str,
        model_id: &str,
        dim: u32,
        since_nano: Option<i64>,
        until_nano: Option<i64>,
    ) -> Result<usize> {
        let count: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM semantic_shards
             WHERE tenant_id = ?1
               AND model_id = ?2
               AND dim = ?3
               AND (?4 IS NULL OR max_start_unix_nano >= ?4)
               AND (?5 IS NULL OR min_start_unix_nano <= ?5)",
            params![tenant_id, model_id, i64::from(dim), since_nano, until_nano],
            |r| r.get(0),
        )?;
        usize::try_from(count).map_err(|_| StoreError::InvalidRawObject)
    }

    /// Aggregate `(min_start, max_start, unique_spans, shard_count)` across all
    /// sealed shards for `(tenant_id, model_id, dim)` without loading `sealed_blob`.
    pub fn semantic_shards_bounds_and_count(
        &self,
        tenant_id: &str,
        model_id: &str,
        dim: u32,
    ) -> Result<Option<(i64, i64, usize, usize)>> {
        let tx = rusqlite::Transaction::new_unchecked(
            &self.conn,
            rusqlite::TransactionBehavior::Deferred,
        )?;
        let dim_i64 = i64::from(dim);
        let row = tx.query_row(
            "SELECT MIN(min_start_unix_nano), MAX(max_start_unix_nano), COUNT(*)
             FROM semantic_shards
             WHERE tenant_id = ?1 AND model_id = ?2 AND dim = ?3",
            params![tenant_id, model_id, dim_i64],
            |r| {
                let min_s: Option<i64> = r.get(0)?;
                let max_s: Option<i64> = r.get(1)?;
                let cnt: i64 = r.get(2)?;
                Ok((min_s, max_s, cnt))
            },
        )?;
        let out = match (row.0, row.1) {
            (Some(min_s), Some(max_s)) if row.2 > 0 => {
                let unique_spans: i64 = tx.query_row(
                    "SELECT COUNT(*)
                     FROM semantic_shard_spans
                     WHERE tenant_id = ?1 AND model_id = ?2 AND dim = ?3",
                    params![tenant_id, model_id, dim_i64],
                    |r| r.get(0),
                )?;
                Some((
                    min_s,
                    max_s,
                    usize::try_from(unique_spans).map_err(|_| StoreError::InvalidRawObject)?,
                    usize::try_from(row.2).map_err(|_| StoreError::InvalidRawObject)?,
                ))
            }
            _ => None,
        };
        tx.commit()?;
        Ok(out)
    }

    /// Fetch the indexing watermark for `(tenant_id, model_id, dim, scope)` if recorded.
    pub fn semantic_watermark_get(
        &self,
        tenant_id: &str,
        model_id: &str,
        dim: u32,
        scope: &str,
    ) -> Result<Option<SemanticWatermark>> {
        self.conn
            .query_row(
                "SELECT tenant_id, model_id, dim, scope, last_indexed_start_unix_nano,
                        oldest_indexed_start_unix_nano, indexed_docs, updated_unix_nano
                 FROM semantic_watermarks
                 WHERE tenant_id = ?1 AND model_id = ?2 AND dim = ?3 AND scope = ?4",
                params![tenant_id, model_id, i64::from(dim), scope],
                watermark_from_row,
            )
            .optional()
            .map_err(Into::into)
    }

    /// List all recorded scope watermarks for `(tenant_id, model_id, dim)`.
    pub fn semantic_watermarks_list(
        &self,
        tenant_id: &str,
        model_id: &str,
        dim: u32,
    ) -> Result<Vec<SemanticWatermark>> {
        let mut stmt = self.conn.prepare(
            "SELECT tenant_id, model_id, dim, scope, last_indexed_start_unix_nano,
                    oldest_indexed_start_unix_nano, indexed_docs, updated_unix_nano
             FROM semantic_watermarks
             WHERE tenant_id = ?1 AND model_id = ?2 AND dim = ?3
             ORDER BY scope ASC",
        )?;
        let rows = stmt
            .query_map(
                params![tenant_id, model_id, i64::from(dim)],
                watermark_from_row,
            )?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Monotonically advance/widen the indexing watermark for `(tenant_id, model_id, dim, scope)`.
    pub fn semantic_watermark_upsert(&self, wm: &SemanticWatermark) -> Result<()> {
        if wm.tenant_id.is_empty()
            || wm.model_id.is_empty()
            || wm.dim == 0
            || wm.scope.is_empty()
            || wm.oldest_indexed_start_unix_nano > wm.last_indexed_start_unix_nano
        {
            return Err(StoreError::InvalidRawObject);
        }
        let indexed_docs =
            i64::try_from(wm.indexed_docs).map_err(|_| StoreError::InvalidRawObject)?;
        self.conn.execute(
            "INSERT INTO semantic_watermarks (
               tenant_id, model_id, dim, scope, last_indexed_start_unix_nano,
               oldest_indexed_start_unix_nano, indexed_docs, updated_unix_nano
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(tenant_id, model_id, dim, scope) DO UPDATE SET
               last_indexed_start_unix_nano = CASE
                 WHEN excluded.indexed_docs = 0 THEN semantic_watermarks.last_indexed_start_unix_nano
                 ELSE MAX(semantic_watermarks.last_indexed_start_unix_nano, excluded.last_indexed_start_unix_nano)
               END,
               oldest_indexed_start_unix_nano = CASE
                 WHEN excluded.indexed_docs = 0 THEN semantic_watermarks.oldest_indexed_start_unix_nano
                 WHEN semantic_watermarks.indexed_docs = 0 THEN excluded.oldest_indexed_start_unix_nano
                 ELSE MIN(semantic_watermarks.oldest_indexed_start_unix_nano, excluded.oldest_indexed_start_unix_nano)
               END,
               indexed_docs = CASE
                 WHEN excluded.indexed_docs = 0 THEN semantic_watermarks.indexed_docs
                 ELSE MAX(semantic_watermarks.indexed_docs, excluded.indexed_docs)
               END,
               updated_unix_nano = MAX(semantic_watermarks.updated_unix_nano, excluded.updated_unix_nano)",
            params![
                wm.tenant_id,
                wm.model_id,
                i64::from(wm.dim),
                wm.scope,
                wm.last_indexed_start_unix_nano,
                wm.oldest_indexed_start_unix_nano,
                indexed_docs,
                wm.updated_unix_nano,
            ],
        )?;
        Ok(())
    }

    /// Replace the watermark for `(tenant_id, model_id, dim, scope)` with exact bounds
    /// (used after `--rebuild` or compaction so stale bounds are not retained).
    pub fn semantic_watermark_set(&self, wm: &SemanticWatermark) -> Result<()> {
        if wm.tenant_id.is_empty()
            || wm.model_id.is_empty()
            || wm.dim == 0
            || wm.scope.is_empty()
            || wm.oldest_indexed_start_unix_nano > wm.last_indexed_start_unix_nano
        {
            return Err(StoreError::InvalidRawObject);
        }
        let indexed_docs =
            i64::try_from(wm.indexed_docs).map_err(|_| StoreError::InvalidRawObject)?;
        self.conn.execute(
            "INSERT OR REPLACE INTO semantic_watermarks (
               tenant_id, model_id, dim, scope, last_indexed_start_unix_nano,
               oldest_indexed_start_unix_nano, indexed_docs, updated_unix_nano
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                wm.tenant_id,
                wm.model_id,
                i64::from(wm.dim),
                wm.scope,
                wm.last_indexed_start_unix_nano,
                wm.oldest_indexed_start_unix_nano,
                indexed_docs,
                wm.updated_unix_nano,
            ],
        )?;
        Ok(())
    }

    /// Delete the watermark row for `(tenant_id, model_id, dim, scope)`.
    pub fn semantic_watermark_delete(
        &self,
        tenant_id: &str,
        model_id: &str,
        dim: u32,
        scope: &str,
    ) -> Result<()> {
        self.conn.execute(
            "DELETE FROM semantic_watermarks
             WHERE tenant_id = ?1 AND model_id = ?2 AND dim = ?3 AND scope = ?4",
            params![tenant_id, model_id, i64::from(dim), scope],
        )?;
        Ok(())
    }

    /// Delete all scope watermark rows for `(tenant_id, model_id, dim)`.
    pub fn semantic_watermark_delete_all(
        &self,
        tenant_id: &str,
        model_id: &str,
        dim: u32,
    ) -> Result<()> {
        self.conn.execute(
            "DELETE FROM semantic_watermarks
             WHERE tenant_id = ?1 AND model_id = ?2 AND dim = ?3",
            params![tenant_id, model_id, i64::from(dim)],
        )?;
        Ok(())
    }

    /// Return public aggregate counts and sizes for `tenant_id`'s sealed shards.
    pub fn semantic_shard_stats(&self, tenant_id: &str) -> Result<SemanticShardStats> {
        let tx = rusqlite::Transaction::new_unchecked(
            &self.conn,
            rusqlite::TransactionBehavior::Deferred,
        )?;
        let mut stats = SemanticShardStats::default();
        let rows = {
            let mut stmt = tx.prepare(
                "SELECT s.model_id,
                        s.dim,
                        COUNT(*) AS shards,
                        COALESCE(SUM(CASE WHEN s.span_count < ?2 AND length(s.sealed_blob) < ?3 THEN 1 ELSE 0 END), 0) AS partial_shards,
                        COALESCE((
                            SELECT COUNT(*)
                            FROM semantic_shard_spans sp
                            WHERE sp.tenant_id = ?1 AND sp.model_id = s.model_id AND sp.dim = s.dim
                        ), 0) AS spans,
                        COALESCE(SUM(length(s.sealed_blob)), 0) AS bytes
                 FROM semantic_shards s
                 WHERE s.tenant_id = ?1
                 GROUP BY s.model_id, s.dim
                 ORDER BY s.model_id ASC, s.dim ASC",
            )?;
            let rows = stmt
                .query_map(
                    params![
                        tenant_id,
                        PARTIAL_SHARD_THRESHOLD,
                        i64::try_from(DEFAULT_PARTIAL_SHARD_MAX_SEALED_BYTES).unwrap_or(i64::MAX),
                    ],
                    |r| {
                        let model_id: String = r.get(0)?;
                        let dim: i64 = r.get(1)?;
                        let shards: i64 = r.get(2)?;
                        let partial_shards: i64 = r.get(3)?;
                        let spans: i64 = r.get(4)?;
                        let bytes: i64 = r.get(5)?;
                        Ok(SemanticModelStats {
                            model_id,
                            dim: int_col(dim, 1)?,
                            shards: int_col(shards, 2)?,
                            partial_shards: int_col(partial_shards, 3)?,
                            spans: int_col(spans, 4)?,
                            bytes: int_col(bytes, 5)?,
                        })
                    },
                )?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            rows
        };
        for m in rows {
            stats.shards += m.shards;
            stats.partial_shards += m.partial_shards;
            stats.sealed_bytes += m.bytes;
            stats.models.push(m);
        }
        let covered_spans: i64 = tx.query_row(
            "SELECT COUNT(*) FROM semantic_shard_spans WHERE tenant_id = ?1",
            params![tenant_id],
            |r| r.get(0),
        )?;
        stats.covered_spans =
            usize::try_from(covered_spans).map_err(|_| StoreError::InvalidRawObject)?;
        tx.commit()?;
        Ok(stats)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::OnceLock;

    fn test_manifest() -> &'static gently_raw::VerifiedManifest {
        static MANIFEST: OnceLock<gently_raw::VerifiedManifest> = OnceLock::new();
        MANIFEST.get_or_init(|| {
            let (recipient, _) = gently_raw::generate_identity();
            let owner = gently_raw::OwnerKey::generate();
            let manifest = gently_raw::Manifest {
                version: 1,
                tenant_id: "t1".into(),
                key_epoch: 1,
                expires_unix_secs: 4_000_000_000,
                readers: vec![gently_raw::Recipient {
                    device_id: "dev".into(),
                    key_id: "kid".into(),
                    recipient,
                }],
            };
            let digest = gently_raw::manifest_digest(&manifest).unwrap();
            let pin = gently_raw::TrustPin {
                tenant_id: "t1".into(),
                owner_verify_key_b64: owner.verification_key_b64(),
                min_epoch: 1,
                manifest_digest: digest,
            };
            let signed = gently_raw::sign_manifest(manifest, &owner).unwrap();
            gently_raw::VerifiedManifest::verify_at(&signed, &pin, 1_000).unwrap()
        })
    }

    fn seal_test_blob(payload: &[u8]) -> Vec<u8> {
        gently_raw::seal_blob(test_manifest(), payload).unwrap()
    }

    fn sample_shard(
        tenant: &str,
        shard_id: &str,
        model_id: &str,
        dim: u32,
        min_t: i64,
        max_t: i64,
        span_ids: &[&str],
    ) -> (SemanticShardRecord, Vec<(String, String)>) {
        let spans: Vec<(String, String)> = span_ids
            .iter()
            .map(|id| ((*id).to_string(), format!("refs-{id}")))
            .collect();
        let sealed_blob = seal_test_blob(format!("opaque-blob-{shard_id}").as_bytes());
        let shard = SemanticShardRecord {
            tenant_id: tenant.into(),
            shard_id: shard_id.into(),
            model_id: model_id.into(),
            dim,
            key_epoch: 1,
            span_count: spans.len(),
            min_start_unix_nano: min_t,
            max_start_unix_nano: max_t,
            sealed_blob,
            created_unix_nano: min_t,
            updated_unix_nano: max_t,
        };
        (shard, spans)
    }

    #[test]
    fn shard_crud_time_pruning_lookup_compact_and_clear() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("state.db")).unwrap();

        let (s1, spans1) =
            sample_shard("t1", "shard-1", "embed-a", 1024, 100, 200, &["sp1", "sp2"]);
        let (s2, spans2) = sample_shard("t1", "shard-2", "embed-a", 1024, 300, 400, &["sp3"]);
        let (s_other_model, spans_other) =
            sample_shard("t1", "shard-old", "embed-b", 256, 150, 250, &["sp4"]);
        let (s_other_tenant, spans_t2) =
            sample_shard("t2", "shard-t2", "embed-a", 1024, 150, 250, &["sp1"]);

        store.semantic_shard_put(&s1, &spans1).unwrap();
        store.semantic_shard_put(&s2, &spans2).unwrap();
        store
            .semantic_shard_put(&s_other_model, &spans_other)
            .unwrap();
        store
            .semantic_shard_put(&s_other_tenant, &spans_t2)
            .unwrap();

        let all = store
            .semantic_shards_list("t1", "embed-a", 1024, None, None, 10)
            .unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].shard_id, "shard-2");
        assert_eq!(all[1].shard_id, "shard-1");

        // Time window overlap pruning
        let filtered = store
            .semantic_shards_list("t1", "embed-a", 1024, Some(250), Some(350), 10)
            .unwrap();
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].shard_id, "shard-2");

        let by_id = store
            .semantic_shards_by_ids("t1", &["shard-1".into(), "shard-t2".into()])
            .unwrap();
        assert_eq!(by_id.len(), 1);
        assert_eq!(by_id[0].shard_id, "shard-1");

        let lookup = store
            .semantic_span_lookup("t1", "embed-a", 1024, &["sp1", "sp3", "sp4", "missing"])
            .unwrap();
        assert_eq!(
            lookup.get("sp1"),
            Some(&("shard-1".into(), "refs-sp1".into()))
        );
        assert_eq!(
            lookup.get("sp3"),
            Some(&("shard-2".into(), "refs-sp3".into()))
        );
        assert!(!lookup.contains_key("sp4"));

        let stats = store.semantic_shard_stats("t1").unwrap();
        assert_eq!(stats.shards, 3);
        assert_eq!(stats.partial_shards, 3);
        assert_eq!(stats.covered_spans, 4);

        // Compact shard-1 + shard-2 into shard-merged
        let (merged, merged_spans) = sample_shard(
            "t1",
            "shard-merged",
            "embed-a",
            1024,
            100,
            400,
            &["sp1", "sp2", "sp3"],
        );
        store
            .semantic_shards_replace(
                "t1",
                &["shard-1".into(), "shard-2".into()],
                &[(merged, merged_spans)],
            )
            .unwrap();
        let after_compact = store
            .semantic_shards_list("t1", "embed-a", 1024, None, None, 10)
            .unwrap();
        assert_eq!(after_compact.len(), 1);
        assert_eq!(after_compact[0].shard_id, "shard-merged");

        let pruned = store
            .semantic_shards_prune_other_models("t1", "embed-a", 1024)
            .unwrap();
        assert_eq!(pruned, 1);

        let clear_res = store.semantic_shards_clear("t1").unwrap();
        assert_eq!(clear_res, 1);
        assert_eq!(store.semantic_shard_stats("t1").unwrap().shards, 0);
        // Tenant t2 remains untouched.
        assert_eq!(store.semantic_shard_stats("t2").unwrap().shards, 1);

        // Overwrite shard-x cleanly drops orphan span rows; moving all spans prunes zombie shard;
        // semantic_shards_replace preserves concurrent external updates without clobbering.
        let (sx1, sx1_spans) = sample_shard("t1", "shard-x", "embed-a", 4, 10, 20, &["s-a", "s-b"]);
        store.semantic_shard_put(&sx1, &sx1_spans).unwrap();
        let (sx1_upd, sx1_upd_spans) =
            sample_shard("t1", "shard-x", "embed-a", 4, 10, 20, &["s-a"]);
        store.semantic_shard_put(&sx1_upd, &sx1_upd_spans).unwrap();
        let lk = store
            .semantic_span_lookup("t1", "embed-a", 4, &["s-a", "s-b"])
            .unwrap();
        assert!(lk.contains_key("s-a"));
        assert!(!lk.contains_key("s-b"));

        let (sy, sy_spans) = sample_shard("t1", "shard-y", "embed-a", 4, 30, 40, &["s-c"]);
        let (sz, sz_spans) = sample_shard("t1", "shard-z", "embed-a", 4, 50, 60, &["s-d"]);
        store.semantic_shard_put(&sy, &sy_spans).unwrap();
        store.semantic_shard_put(&sz, &sz_spans).unwrap();
        // Moving s-a into shard-new makes shard-x empty (zombie) and it gets pruned.
        let (snew, snew_spans) = sample_shard("t1", "shard-new", "embed-a", 4, 10, 20, &["s-a"]);
        store.semantic_shard_put(&snew, &snew_spans).unwrap();
        assert!(store
            .semantic_shards_by_ids("t1", &["shard-x".into()])
            .unwrap()
            .is_empty());

        // Compact shard-y and shard-new; include a stale "s-d" entry that now lives in shard-z.
        // semantic_shards_replace (DO NOTHING on conflict) must NOT overwrite shard-z's pointer.
        let (s_comp, s_comp_spans) = sample_shard(
            "t1",
            "shard-c",
            "embed-a",
            4,
            10,
            60,
            &["s-a", "s-c", "s-d"],
        );
        store
            .semantic_shards_replace(
                "t1",
                &["shard-new".into(), "shard-y".into()],
                &[(s_comp, s_comp_spans)],
            )
            .unwrap();
        let lk_after = store
            .semantic_span_lookup("t1", "embed-a", 4, &["s-d"])
            .unwrap();
        assert_eq!(lk_after.get("s-d").map(|v| v.0.as_str()), Some("shard-z"));

        // Invalid shards (empty spans, duplicate spans, bad timestamp range, forged/truncated age blobs) are rejected.
        let (mut bad_time, bad_spans) =
            sample_shard("t1", "shard-bad", "embed-a", 4, 200, 100, &["sp-bad"]);
        assert!(store.semantic_shard_put(&bad_time, &bad_spans).is_err());
        bad_time.min_start_unix_nano = 100;
        bad_time.sealed_blob = b"not-age-plaintext".to_vec();
        assert!(store.semantic_shard_put(&bad_time, &bad_spans).is_err());
        bad_time.sealed_blob = vec![b'0'; 64];
        bad_time.sealed_blob[..22].copy_from_slice(b"age-encryption.org/v1\n");
        assert!(store.semantic_shard_put(&bad_time, &bad_spans).is_err());
        let dup_spans = vec![
            ("sp-d".to_string(), "k1".to_string()),
            ("sp-d".to_string(), "k2".to_string()),
        ];
        bad_time.sealed_blob = seal_test_blob(b"valid-age-blob-for-dup-span-check");
        bad_time.span_count = 2;
        assert!(store.semantic_shard_put(&bad_time, &dup_spans).is_err());
        assert_eq!(
            store
                .semantic_shards_list_partial(
                    "t1",
                    "embed-a",
                    4,
                    512,
                    DEFAULT_PARTIAL_SHARD_MAX_SEALED_BYTES,
                    10
                )
                .unwrap()
                .len(),
            2
        );

        // A byte-full shard (>= DEFAULT_PARTIAL_SHARD_MAX_SEALED_BYTES) with < 512 spans is NOT partial.
        let (mut big_shard, big_spans) =
            sample_shard("t1", "shard-big", "embed-a", 4, 70, 80, &["s-big"]);
        big_shard.sealed_blob =
            seal_test_blob(&vec![b'x'; DEFAULT_PARTIAL_SHARD_MAX_SEALED_BYTES + 128]);
        store.semantic_shard_put(&big_shard, &big_spans).unwrap();
        assert_eq!(store.semantic_shard_stats("t1").unwrap().partial_shards, 2);
        assert_eq!(
            store
                .semantic_shards_list_partial(
                    "t1",
                    "embed-a",
                    4,
                    512,
                    DEFAULT_PARTIAL_SHARD_MAX_SEALED_BYTES,
                    10
                )
                .unwrap()
                .len(),
            2
        );

        // Metadata-only bounds & overlapping counts avoid loading blobs and match authoritative
        // unique span counts (not double-counting superseded spans across shards).
        assert_eq!(
            store
                .semantic_shards_bounds_and_count("t1", "embed-a", 4)
                .unwrap(),
            Some((10, 80, 4, 3))
        );
        let st_before_replace = store.semantic_shard_stats("t1").unwrap();
        assert_eq!(st_before_replace.models[0].spans, 4);
        assert_eq!(
            st_before_replace.models[0].spans,
            st_before_replace.covered_spans
        );
        assert_eq!(
            store
                .semantic_shards_count_overlapping("t1", "embed-a", 4, Some(65), Some(85))
                .unwrap(),
            1
        );

        // semantic_shards_replace_with_updates overwrites forced spans in non-partial shards while
        // still preserving unforced concurrent writes.
        let mut force_update = HashSet::new();
        force_update.insert("s-big".to_string());
        let (mut s_forced, mut s_forced_spans) = sample_shard(
            "t1",
            "shard-forced",
            "embed-a",
            4,
            70,
            90,
            &["s-big", "s-d"],
        );
        s_forced_spans[0].1 = "refs-s-big-v2".to_string();
        s_forced.max_start_unix_nano = 90;
        store
            .semantic_shards_replace_with_updates(
                "t1",
                &["shard-c".into()],
                &[(s_forced, s_forced_spans)],
                &force_update,
            )
            .unwrap();
        let lk_forced = store
            .semantic_span_lookup("t1", "embed-a", 4, &["s-big", "s-d"])
            .unwrap();
        assert_eq!(
            lk_forced.get("s-big"),
            Some(&("shard-forced".into(), "refs-s-big-v2".into()))
        );
        assert_eq!(lk_forced.get("s-d").map(|v| v.0.as_str()), Some("shard-z"));

        // semantic_shards_replace_all_for_model atomically clears all old shards for the model.
        let (s_only, s_only_spans) =
            sample_shard("t1", "shard-rebuilt", "embed-a", 4, 1, 2, &["s-new"]);
        store
            .semantic_shards_replace_all_for_model("t1", "embed-a", 4, &[(s_only, s_only_spans)])
            .unwrap();
        assert_eq!(store.semantic_shards_count("t1", "embed-a", 4).unwrap(), 1);
        assert_eq!(
            store
                .semantic_shards_bounds_and_count("t1", "embed-a", 4)
                .unwrap(),
            Some((1, 2, 1, 1))
        );

        // Watermark upsert is monotonic per scope, independent across scopes, and clears cleanly.
        let wm1 = SemanticWatermark {
            tenant_id: "t1".into(),
            model_id: "embed-a".into(),
            dim: 4,
            scope: "canonical".into(),
            oldest_indexed_start_unix_nano: 20,
            last_indexed_start_unix_nano: 50,
            indexed_docs: 3,
            updated_unix_nano: 100,
        };
        store.semantic_watermark_upsert(&wm1).unwrap();
        let wm2 = SemanticWatermark {
            tenant_id: "t1".into(),
            model_id: "embed-a".into(),
            dim: 4,
            scope: "canonical".into(),
            oldest_indexed_start_unix_nano: 10,
            last_indexed_start_unix_nano: 40,
            indexed_docs: 4,
            updated_unix_nano: 110,
        };
        store.semantic_watermark_upsert(&wm2).unwrap();
        let wm_all = SemanticWatermark {
            tenant_id: "t1".into(),
            model_id: "embed-a".into(),
            dim: 4,
            scope: "all".into(),
            oldest_indexed_start_unix_nano: 5,
            last_indexed_start_unix_nano: 60,
            indexed_docs: 10,
            updated_unix_nano: 115,
        };
        store.semantic_watermark_upsert(&wm_all).unwrap();
        let got_wm = store
            .semantic_watermark_get("t1", "embed-a", 4, "canonical")
            .unwrap()
            .unwrap();
        assert_eq!(got_wm.oldest_indexed_start_unix_nano, 10);
        assert_eq!(got_wm.last_indexed_start_unix_nano, 50);
        assert_eq!(got_wm.indexed_docs, 4);
        assert_eq!(
            store
                .semantic_watermarks_list("t1", "embed-a", 4)
                .unwrap()
                .len(),
            2
        );

        let wm_exact = SemanticWatermark {
            tenant_id: "t1".into(),
            model_id: "embed-a".into(),
            dim: 4,
            scope: "canonical".into(),
            oldest_indexed_start_unix_nano: 25,
            last_indexed_start_unix_nano: 45,
            indexed_docs: 2,
            updated_unix_nano: 120,
        };
        store.semantic_watermark_set(&wm_exact).unwrap();
        let got_exact = store
            .semantic_watermark_get("t1", "embed-a", 4, "canonical")
            .unwrap()
            .unwrap();
        assert_eq!(got_exact.oldest_indexed_start_unix_nano, 25);
        assert_eq!(got_exact.last_indexed_start_unix_nano, 45);
        assert_eq!(got_exact.indexed_docs, 2);

        store
            .semantic_watermark_delete("t1", "embed-a", 4, "canonical")
            .unwrap();
        assert_eq!(
            store
                .semantic_watermark_get("t1", "embed-a", 4, "canonical")
                .unwrap(),
            None
        );
        // "all" scope remains intact when only "canonical" is deleted.
        assert!(store
            .semantic_watermark_get("t1", "embed-a", 4, "all")
            .unwrap()
            .is_some());
        store
            .semantic_watermark_delete_all("t1", "embed-a", 4)
            .unwrap();
        assert!(store
            .semantic_watermarks_list("t1", "embed-a", 4)
            .unwrap()
            .is_empty());

        store.semantic_watermark_upsert(&wm_exact).unwrap();
        store.semantic_shards_clear("t1").unwrap();
        assert_eq!(
            store
                .semantic_watermark_get("t1", "embed-a", 4, "canonical")
                .unwrap(),
            None
        );
    }

    #[test]
    fn reassigned_spans_reconcile_source_shard_span_count() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("state.db")).unwrap();

        let (shard_a, spans_a) =
            sample_shard("t1", "shard-a", "embed-a", 4, 10, 20, &["sp-1", "sp-2"]);
        store.semantic_shard_put(&shard_a, &spans_a).unwrap();

        // A newer shard reclaims sp-1; shard-a still owns sp-2, so its
        // `span_count` must drop from 2 to 1 instead of drifting.
        let (shard_b, spans_b) = sample_shard("t1", "shard-b", "embed-a", 4, 10, 10, &["sp-1"]);
        store.semantic_shard_put(&shard_b, &spans_b).unwrap();

        let shards = store
            .semantic_shards_list("t1", "embed-a", 4, None, None, 10)
            .unwrap();
        let a = shards.iter().find(|s| s.shard_id == "shard-a").unwrap();
        let b = shards.iter().find(|s| s.shard_id == "shard-b").unwrap();
        assert_eq!(a.span_count, 1);
        assert_eq!(b.span_count, 1);
    }
}
