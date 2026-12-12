//! How far each harness transcript has been read for usage records.
//!
//! An additive table: older releases on the same schema version ignore it.

use crate::{Result, Store};
use rusqlite::OptionalExtension;

/// A transcript already being read for a session: the main one (no agent) or
/// one subagent's.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TranscriptCursor {
    pub path: String,
    pub agent_id: Option<String>,
    /// The subagent's type, kept for the transcript's lifetime: late lines
    /// are read after the agent's own records are gone.
    pub agent_type: Option<String>,
    /// Identity of the file the offset belongs to; `None` before any read.
    pub file_id: Option<String>,
    pub offset: u64,
}

impl Store {
    /// Where reading `path` resumes, if it has been read before.
    pub fn transcript_cursor(&self, path: &str) -> Result<Option<TranscriptCursor>> {
        Ok(self
            .conn
            .query_row(
                "SELECT path, agent_id, file_id, offset, agent_type FROM transcript_cursors
                 WHERE path = ?1",
                rusqlite::params![path],
                cursor_row,
            )
            .optional()?)
    }

    /// The root session id recorded for `path`, if live capture has already tracked it.
    pub fn transcript_session(&self, path: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT session_id FROM transcript_cursors WHERE path = ?1 AND session_id != ''",
                rusqlite::params![path],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// Every subagent transcript a session has started reading.
    pub fn agent_transcripts(&self, session_id: &str) -> Result<Vec<TranscriptCursor>> {
        let mut statement = self.conn.prepare(
            "SELECT path, agent_id, file_id, offset, agent_type FROM transcript_cursors
             WHERE session_id = ?1 AND agent_id IS NOT NULL ORDER BY path",
        )?;
        let rows = statement.query_map(rusqlite::params![session_id], cursor_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Move a cursor forward to where a backfill finished reading, never
    /// back: a hook that read further keeps its offset. A cursor of another
    /// file at the same path is replaced.
    pub fn advance_transcript_cursor(
        &self,
        session_id: &str,
        cursor: &TranscriptCursor,
        now: u64,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO transcript_cursors
               (path, session_id, agent_id, agent_type, file_id, offset, updated_unix_nano)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(path) DO UPDATE SET offset = excluded.offset,
               session_id = COALESCE(NULLIF(excluded.session_id, ''), transcript_cursors.session_id),
               agent_id = CASE
                 WHEN transcript_cursors.file_id IS excluded.file_id
                   THEN COALESCE(transcript_cursors.agent_id, excluded.agent_id)
                 ELSE excluded.agent_id
               END,
               agent_type = CASE
                 WHEN transcript_cursors.file_id IS excluded.file_id
                   THEN COALESCE(transcript_cursors.agent_type, excluded.agent_type)
                 ELSE excluded.agent_type
               END,
               file_id = excluded.file_id, updated_unix_nano = excluded.updated_unix_nano
             WHERE file_id IS NOT excluded.file_id OR offset < excluded.offset",
            rusqlite::params![
                cursor.path,
                session_id,
                cursor.agent_id,
                cursor.agent_type,
                cursor.file_id,
                cursor.offset as i64,
                now as i64
            ],
        )?;
        Ok(())
    }

    /// Span ids of every response a backfill has already queued.
    pub fn backfilled_spans(&self) -> Result<std::collections::HashSet<String>> {
        let mut statement = self.conn.prepare("SELECT span_id FROM usage_backfill")?;
        let rows = statement.query_map([], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Record responses a backfill queued, in the transaction that queues them.
    pub fn record_backfilled(&self, span_ids: &[String], now: u64) -> Result<()> {
        let mut statement = self.conn.prepare_cached(
            "INSERT INTO usage_backfill (span_id, queued_unix_nano) VALUES (?1, ?2)
             ON CONFLICT(span_id) DO NOTHING",
        )?;
        for span_id in span_ids {
            statement.execute(rusqlite::params![span_id, now as i64])?;
        }
        Ok(())
    }

    /// Remove a cursor for a deleted/gone subagent transcript so future turn
    /// ends do not retry it forever.
    pub fn delete_transcript_cursor(&self, path: &str) -> Result<()> {
        self.conn
            .execute("DELETE FROM transcript_cursors WHERE path = ?1", [path])?;
        Ok(())
    }

    /// Record that `path`, belonging to this session (and subagent), has been
    /// read up to `offset`.
    pub fn set_transcript_cursor(
        &self,
        session_id: &str,
        cursor: &TranscriptCursor,
        now: u64,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO transcript_cursors
               (path, session_id, agent_id, agent_type, file_id, offset, updated_unix_nano)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(path) DO UPDATE SET offset = excluded.offset,
               session_id = COALESCE(NULLIF(excluded.session_id, ''), transcript_cursors.session_id),
               agent_id = CASE
                 WHEN transcript_cursors.file_id IS excluded.file_id
                   THEN COALESCE(excluded.agent_id, transcript_cursors.agent_id)
                 ELSE excluded.agent_id
               END,
               file_id = excluded.file_id, updated_unix_nano = excluded.updated_unix_nano,
               agent_type = CASE
                 WHEN transcript_cursors.file_id IS excluded.file_id
                   THEN COALESCE(excluded.agent_type, transcript_cursors.agent_type)
                 ELSE excluded.agent_type
               END",
            rusqlite::params![
                cursor.path,
                session_id,
                cursor.agent_id,
                cursor.agent_type,
                cursor.file_id,
                cursor.offset as i64,
                now as i64
            ],
        )?;
        Ok(())
    }
}

fn cursor_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<TranscriptCursor> {
    Ok(TranscriptCursor {
        path: r.get(0)?,
        agent_id: r.get(1)?,
        file_id: r.get(2)?,
        offset: r.get::<_, i64>(3)? as u64,
        agent_type: r.get(4)?,
    })
}

#[cfg(test)]
mod tests {
    use super::TranscriptCursor;
    use crate::Store;

    #[test]
    fn cursors_record_offset_and_file_and_list_subagent_transcripts() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(&dir.path().join("state.db")).unwrap();
        assert_eq!(s.transcript_cursor("/t.jsonl").unwrap(), None);
        let cursor = |path: &str, agent: Option<&str>, offset| TranscriptCursor {
            path: path.into(),
            agent_id: agent.map(Into::into),
            agent_type: agent.map(|_| "Explore".into()),
            file_id: Some(format!("file-{offset}")),
            offset,
        };
        s.set_transcript_cursor("s", &cursor("/t.jsonl", None, 42), 1)
            .unwrap();
        s.set_transcript_cursor("s", &cursor("/t.jsonl", None, 7), 2)
            .unwrap();
        assert_eq!(
            s.transcript_cursor("/t.jsonl").unwrap(),
            Some(cursor("/t.jsonl", None, 7))
        );
        let child = cursor("/a.jsonl", Some("a1"), 3);
        s.set_transcript_cursor("s", &child, 3).unwrap();
        s.set_transcript_cursor("other", &cursor("/b.jsonl", Some("b"), 1), 4)
            .unwrap();
        assert_eq!(s.agent_transcripts("s").unwrap(), vec![child]);
    }

    #[test]
    fn a_backfill_only_moves_cursors_forward_or_onto_a_new_file() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(&dir.path().join("state.db")).unwrap();
        let cursor = |file: &str, offset, kind: Option<&str>| TranscriptCursor {
            path: "/a.jsonl".into(),
            agent_id: Some("a1".into()),
            agent_type: kind.map(Into::into),
            file_id: Some(file.into()),
            offset,
        };
        s.advance_transcript_cursor("s", &cursor("f1", 10, Some("Explore")), 1)
            .unwrap();
        assert_eq!(s.agent_transcripts("s").unwrap()[0].offset, 10);
        // A hook read further: the backfill's shorter read does not undo it.
        s.set_transcript_cursor("s", &cursor("f1", 50, None), 2)
            .unwrap();
        s.advance_transcript_cursor("s", &cursor("f1", 30, Some("Plan")), 3)
            .unwrap();
        let kept = s.transcript_cursor("/a.jsonl").unwrap().unwrap();
        assert_eq!(
            (kept.offset, kept.agent_type.as_deref()),
            (50, Some("Explore"))
        );
        s.advance_transcript_cursor("s", &cursor("f1", 70, None), 4)
            .unwrap();
        assert_eq!(s.transcript_cursor("/a.jsonl").unwrap().unwrap().offset, 70);
        // Another file at the same path starts over.
        s.advance_transcript_cursor("s", &cursor("f2", 5, None), 5)
            .unwrap();
        let replaced = s.transcript_cursor("/a.jsonl").unwrap().unwrap();
        assert_eq!(
            (replaced.file_id.as_deref(), replaced.offset),
            (Some("f2"), 5)
        );
    }

    #[test]
    fn backfilled_responses_are_remembered_once() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(&dir.path().join("state.db")).unwrap();
        assert!(s.backfilled_spans().unwrap().is_empty());
        s.record_backfilled(&["a".into(), "b".into()], 1).unwrap();
        s.record_backfilled(&["b".into(), "c".into()], 2).unwrap();
        let mut ids: Vec<_> = s.backfilled_spans().unwrap().into_iter().collect();
        ids.sort();
        assert_eq!(ids, ["a", "b", "c"]);
    }
}
