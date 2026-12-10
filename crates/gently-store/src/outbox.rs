//! The export outbox: completed OTLP span JSON awaiting delivery.

use crate::{Result, Store};
use rusqlite::OptionalExtension;

impl Store {
    /// Append one completed span's OTLP/JSON to the outbox.
    pub fn outbox_enqueue(&self, span_json: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO outbox (span_json, created_unix_nano, attempts)
             VALUES (?1, strftime('%s','now') * 1000000000, 0)",
            rusqlite::params![span_json],
        )?;
        Ok(())
    }

    /// Number of rows currently buffered.
    pub fn outbox_len(&self) -> Result<usize> {
        let n: i64 = self
            .conn
            .query_row("SELECT count(*) FROM outbox", [], |r| r.get(0))?;
        Ok(n as usize)
    }

    /// Enqueue time of the oldest buffered row, or `None` when the outbox is empty.
    pub fn outbox_oldest_created_unix_nano(&self) -> Result<Option<u64>> {
        let oldest: Option<i64> = self
            .conn
            .query_row(
                "SELECT created_unix_nano FROM outbox ORDER BY id ASC LIMIT 1",
                [],
                |r| r.get(0),
            )
            .optional()?;
        Ok(oldest.map(|nanos| nanos as u64))
    }

    /// Take up to `n` oldest rows as `(id, span_json)` for a send batch.
    pub fn outbox_take_batch(&self, n: usize) -> Result<Vec<(i64, String)>> {
        let mut stmt = self
            .conn
            .prepare("SELECT id, span_json FROM outbox ORDER BY id ASC LIMIT ?1")?;
        let rows = stmt
            .query_map(
                rusqlite::params![i64::try_from(n).unwrap_or(i64::MAX)],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Delete rows by id after a successful send.
    pub fn outbox_delete(&self, ids: &[i64]) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        for id in ids {
            tx.execute("DELETE FROM outbox WHERE id = ?1", rusqlite::params![id])?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Increment the attempt counter for rows after a failed send.
    pub fn outbox_bump_attempts(&self, ids: &[i64]) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        for id in ids {
            tx.execute(
                "UPDATE outbox SET attempts = attempts + 1 WHERE id = ?1",
                rusqlite::params![id],
            )?;
        }
        tx.commit()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use crate::Store;

    fn store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(&dir.path().join("state.db")).unwrap();
        (dir, s)
    }

    #[test]
    fn enqueue_take_delete_roundtrip() {
        let (_d, s) = store();
        s.outbox_enqueue("{\"a\":1}").unwrap();
        s.outbox_enqueue("{\"a\":2}").unwrap();
        assert_eq!(s.outbox_len().unwrap(), 2);
        let batch = s.outbox_take_batch(10).unwrap();
        assert_eq!(batch.len(), 2);
        let ids: Vec<i64> = batch.iter().map(|(id, _)| *id).collect();
        s.outbox_delete(&ids).unwrap();
        assert_eq!(s.outbox_len().unwrap(), 0);
    }

    #[test]
    fn oldest_created_follows_the_smallest_id_and_is_none_when_empty() {
        let (_d, s) = store();
        assert_eq!(s.outbox_oldest_created_unix_nano().unwrap(), None);
        s.outbox_enqueue("{\"a\":1}").unwrap();
        s.outbox_enqueue("{\"a\":2}").unwrap();
        s.conn
            .execute(
                "UPDATE outbox SET created_unix_nano = 5000000000 WHERE id = (SELECT min(id) FROM outbox)",
                [],
            )
            .unwrap();
        assert_eq!(
            s.outbox_oldest_created_unix_nano().unwrap(),
            Some(5_000_000_000)
        );
        let ids: Vec<i64> = s
            .outbox_take_batch(1)
            .unwrap()
            .iter()
            .map(|(id, _)| *id)
            .collect();
        s.outbox_delete(&ids).unwrap();
        let rest = s.outbox_oldest_created_unix_nano().unwrap().unwrap();
        assert!(rest > 5_000_000_000);
    }

    #[test]
    fn bump_attempts_keeps_rows() {
        let (_d, s) = store();
        s.outbox_enqueue("{}").unwrap();
        let ids: Vec<i64> = s
            .outbox_take_batch(10)
            .unwrap()
            .iter()
            .map(|(id, _)| *id)
            .collect();
        s.outbox_bump_attempts(&ids).unwrap();
        assert_eq!(s.outbox_len().unwrap(), 1);
    }
}
