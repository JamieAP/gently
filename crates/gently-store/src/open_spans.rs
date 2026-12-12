//! Pending-span tracking and the per-session turn counter.

use crate::{Result, Store};
use rusqlite::OptionalExtension;

/// A span recorded at its opening event, awaiting its closing event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenSpan {
    pub session_id: String,
    pub logical_key: String,
    pub span_id: String,
    pub parent_span_id: Option<String>,
    pub name: String,
    pub kind: u8,
    pub start_unix_nano: u64,
    pub attrs_json: String,
}

fn open_span_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<OpenSpan> {
    Ok(OpenSpan {
        session_id: r.get(0)?,
        logical_key: r.get(1)?,
        span_id: r.get(2)?,
        parent_span_id: r.get(3)?,
        name: r.get(4)?,
        kind: r.get(5)?,
        start_unix_nano: r.get::<_, i64>(6)? as u64,
        attrs_json: r.get(7)?,
    })
}

/// Which still-open tool invocations to select.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpenTools<'a> {
    /// Tools in one execution scope whose parent is this (turn) span.
    UnderParent {
        scope: &'a str,
        parent_span_id: &'a str,
    },
    /// Every tool in one execution scope.
    InScope(&'a str),
    /// Every tool in a root scope and the child scopes under a literal prefix.
    InScopes {
        root: &'a str,
        child_prefix: &'a str,
    },
}

impl Store {
    /// Record an opening span. Re-opening the same `(session, logical_key)`
    /// overwrites - the latest start wins (e.g. a retried hook).
    pub fn open_span(&self, s: &OpenSpan) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO open_spans
             (session_id, logical_key, span_id, parent_span_id, name, kind, start_unix_nano, attrs_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            rusqlite::params![
                s.session_id,
                s.logical_key,
                s.span_id,
                s.parent_span_id,
                s.name,
                s.kind,
                s.start_unix_nano as i64,
                s.attrs_json,
            ],
        )?;
        Ok(())
    }

    /// Remove and return every open `turn:*` span in `session_id` (for closing
    /// inferred subagent turns when the subagent stops).
    pub fn take_open_turns(&self, session_id: &str) -> Result<Vec<OpenSpan>> {
        let mut statement = self.conn.prepare(
            "SELECT session_id, logical_key, span_id, parent_span_id, name,
                    kind, start_unix_nano, attrs_json
             FROM open_spans
             WHERE session_id = ?1 AND substr(logical_key, 1, 5) = 'turn:'
             ORDER BY start_unix_nano, logical_key",
        )?;
        let rows: Vec<OpenSpan> = statement
            .query_map([session_id], open_span_from_row)?
            .collect::<std::result::Result<_, _>>()?;
        if !rows.is_empty() {
            self.conn.execute(
                "DELETE FROM open_spans
                 WHERE session_id = ?1 AND substr(logical_key, 1, 5) = 'turn:'",
                [session_id],
            )?;
        }
        Ok(rows)
    }

    /// Inspect an open span without consuming its lifecycle state.
    pub fn peek_open(&self, session_id: &str, logical_key: &str) -> Result<Option<OpenSpan>> {
        let row = self
            .conn
            .query_row(
                "SELECT span_id, parent_span_id, name, kind, start_unix_nano, attrs_json
                 FROM open_spans WHERE session_id = ?1 AND logical_key = ?2",
                rusqlite::params![session_id, logical_key],
                |r| {
                    Ok(OpenSpan {
                        session_id: session_id.to_string(),
                        logical_key: logical_key.to_string(),
                        span_id: r.get(0)?,
                        parent_span_id: r.get(1)?,
                        name: r.get(2)?,
                        kind: r.get(3)?,
                        start_unix_nano: r.get::<_, i64>(4)? as u64,
                        attrs_json: r.get(5)?,
                    })
                },
            )
            .optional()?;
        Ok(row)
    }

    /// Find a referenced open span in a root and its exact child-scope prefix.
    /// Ambiguous references return None rather than choosing an execution agent.
    /// A literal prefix comparison avoids interpreting harness IDs as SQL patterns.
    pub fn unique_open_span_id_in_scopes(
        &self,
        root_session_id: &str,
        child_scope_prefix: &str,
        logical_key: &str,
    ) -> Result<Option<String>> {
        let mut statement = self.conn.prepare(
            "SELECT span_id FROM open_spans
             WHERE logical_key = ?1 AND
               (session_id = ?2 OR (?3 != '' AND substr(session_id, 1, length(?3)) = ?3))
             LIMIT 2",
        )?;
        let mut rows = statement.query(rusqlite::params![
            logical_key,
            root_session_id,
            child_scope_prefix
        ])?;
        let Some(row) = rows.next()? else {
            return Ok(None);
        };
        let span_id = row.get(0)?;
        if rows.next()?.is_some() {
            return Ok(None);
        }
        Ok(Some(span_id))
    }

    /// Tool invocations still awaiting a result in the selected scopes. The
    /// `tool:` prefix and scope prefixes are compared literally, never as SQL
    /// patterns, so harness ids cannot widen the selection.
    pub fn open_tools(&self, selection: OpenTools<'_>) -> Result<Vec<OpenSpan>> {
        const COLUMNS: &str = "SELECT session_id, logical_key, span_id, parent_span_id, name,
                kind, start_unix_nano, attrs_json FROM open_spans
             WHERE substr(logical_key, 1, 5) = 'tool:' AND NOT EXISTS (
               SELECT 1 FROM json_each(open_spans.attrs_json) a
               WHERE json_extract(a.value, '$[0]') = 'gently.settlement') AND ";
        let (filter, params): (&str, Vec<&str>) = match selection {
            OpenTools::UnderParent {
                scope,
                parent_span_id,
            } => (
                "session_id = ?1 AND parent_span_id = ?2",
                vec![scope, parent_span_id],
            ),
            OpenTools::InScope(scope) => ("session_id = ?1", vec![scope]),
            OpenTools::InScopes { root, child_prefix } => (
                "(session_id = ?1 OR (?2 != '' AND substr(session_id, 1, length(?2)) = ?2))",
                vec![root, child_prefix],
            ),
        };
        let mut statement = self.conn.prepare(&format!(
            "{COLUMNS}{filter} ORDER BY start_unix_nano, logical_key"
        ))?;
        let rows = statement.query_map(rusqlite::params_from_iter(params), open_span_from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Mark an open tool as already settled by an inferred outcome: later
    /// selections skip it, while a real result can still close it once.
    pub fn mark_settled(&self, session_id: &str, logical_key: &str, by: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE open_spans SET attrs_json = json_insert(attrs_json, '$[#]', json_array('gently.settlement', ?3))
             WHERE session_id = ?1 AND logical_key = ?2",
            rusqlite::params![session_id, logical_key, by],
        )?;
        Ok(())
    }

    /// Whether this execution scope has ever recorded lifecycle state: a turn,
    /// a counter or an open span. A subagent close with no open record and no
    /// observed activity never started in this capture.
    pub fn scope_seen(&self, scope: &str) -> Result<bool> {
        let seen: bool = self.conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM counters WHERE session_id = ?1)
                 OR EXISTS (SELECT 1 FROM turn_ordinals WHERE session_id = ?1)
                 OR EXISTS (SELECT 1 FROM open_spans WHERE session_id = ?1)",
            rusqlite::params![scope],
            |r| r.get(0),
        )?;
        Ok(seen)
    }

    /// Remove and return the open span for `(session, logical_key)`, if any.
    pub fn take_open(&self, session_id: &str, logical_key: &str) -> Result<Option<OpenSpan>> {
        self.conn
            .query_one(
                "DELETE FROM open_spans WHERE session_id = ?1 AND logical_key = ?2
                 RETURNING session_id, logical_key, span_id, parent_span_id, name, kind, start_unix_nano, attrs_json",
                rusqlite::params![session_id, logical_key],
                open_span_from_row,
            )
            .optional()
            .map_err(Into::into)
    }

    /// Reopen a session, turn or agent while retaining its earliest start and
    /// original parent. SQLite performs the minimum atomically across hooks.
    pub fn reopen_provisional(&self, s: &OpenSpan) -> Result<OpenSpan> {
        self.conn
            .query_one(
                "INSERT INTO open_spans
                 (session_id, logical_key, span_id, parent_span_id, name, kind, start_unix_nano, attrs_json)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                 ON CONFLICT(session_id, logical_key) DO UPDATE SET
                   start_unix_nano = MIN(open_spans.start_unix_nano, excluded.start_unix_nano),
                   parent_span_id = COALESCE(open_spans.parent_span_id, excluded.parent_span_id),
                   attrs_json = excluded.attrs_json
                 RETURNING session_id, logical_key, span_id, parent_span_id, name, kind, start_unix_nano, attrs_json",
                rusqlite::params![
                    s.session_id,
                    s.logical_key,
                    s.span_id,
                    s.parent_span_id,
                    s.name,
                    s.kind,
                    s.start_unix_nano as i64,
                    s.attrs_json
                ],
                open_span_from_row,
            )
            .map_err(Into::into)
    }

    /// Increment and return the next turn index for a session, and mark it as
    /// the current turn (used to parent tool spans). Starts at 1.
    pub fn next_turn_index(&self, session_id: &str) -> Result<u64> {
        let n: i64 = self.conn.query_one(
            "INSERT INTO counters (session_id, turn_index, current_turn) VALUES (?1, 1, 1)
             ON CONFLICT(session_id) DO UPDATE SET
               turn_index = turn_index + 1,
               current_turn = turn_index + 1
             RETURNING turn_index",
            rusqlite::params![session_id],
            |r| r.get(0),
        )?;
        Ok(n as u64)
    }

    /// Stable per-session ordinal (1-based) for a harness-provided turn id, plus
    /// whether this call is the **first sight** of that `turn_id`. Assigns the
    /// next ordinal on first sight; idempotent thereafter. Lets a harness that
    /// supplies its own turn ids (Codex's `turn_id`) key turn spans by that
    /// stable id while keeping clean `turn:1`/`turn:2` display names. Assignment
    /// is atomic under SQLite's write lock, so concurrent hook processes never
    /// collide. The first-sight flag lets the applier lazily emit a turn span the
    /// first time a turn is referenced by ANY event - Codex starts turns (tasks)
    /// that fire no `UserPromptSubmit` hook, so a tool can be the first to name a
    /// turn, and its parent turn span must exist or the tool dangles.
    pub fn turn_ordinal(&self, session_id: &str, turn_id: &str) -> Result<(u64, bool)> {
        let inserted = self.conn.execute(
            "INSERT INTO turn_ordinals (session_id, turn_id, ordinal)
             VALUES (?1, ?2,
               (SELECT COALESCE(MAX(ordinal), 0) + 1 FROM turn_ordinals WHERE session_id = ?1))
             ON CONFLICT(session_id, turn_id) DO NOTHING",
            rusqlite::params![session_id, turn_id],
        )?;
        let n: i64 = self.conn.query_row(
            "SELECT ordinal FROM turn_ordinals WHERE session_id = ?1 AND turn_id = ?2",
            rusqlite::params![session_id, turn_id],
            |r| r.get(0),
        )?;
        Ok((n as u64, inserted > 0))
    }

    /// Record when a keyed turn was first seen in a scope; the earliest
    /// observation wins. Usage read later is assigned to turns by time.
    pub fn record_turn_start(&self, session_id: &str, turn_id: &str, at: u64) -> Result<()> {
        let at_i64 = at.min(i64::MAX as u64) as i64;
        self.conn.execute(
            "INSERT INTO turn_starts (session_id, turn_id, start_unix_nano) VALUES (?1, ?2, ?3)
             ON CONFLICT(session_id, turn_id) DO UPDATE SET
               start_unix_nano = MIN(start_unix_nano, excluded.start_unix_nano)",
            rusqlite::params![session_id, turn_id, at_i64],
        )?;
        Ok(())
    }

    /// The turn running in a scope at `at`: the latest one started at or
    /// before it. None when `at` predates every known turn.
    pub fn turn_at(&self, session_id: &str, at: u64) -> Result<Option<String>> {
        let at_i64 = at.min(i64::MAX as u64) as i64;
        Ok(self
            .conn
            .query_row(
                "SELECT turn_id FROM turn_starts WHERE session_id = ?1 AND start_unix_nano <= ?2
                 ORDER BY start_unix_nano DESC, turn_id DESC LIMIT 1",
                rusqlite::params![session_id, at_i64],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// Observe the current counter turn, plus whether this is the session's
    /// first counter reference. Turn zero groups activity before an observed
    /// prompt without inventing a prompt boundary. The retained counter row
    /// prevents later references from reopening an already closed turn.
    pub fn observe_current_turn(&self, session_id: &str) -> Result<(u64, bool)> {
        let inserted = self.conn.execute(
            "INSERT INTO counters (session_id, turn_index, current_turn) VALUES (?1, 0, 0)
             ON CONFLICT(session_id) DO NOTHING",
            rusqlite::params![session_id],
        )?;
        Ok((self.current_turn(session_id)?, inserted > 0))
    }

    /// The current turn index for a session (0 if no turn has started).
    pub fn current_turn(&self, session_id: &str) -> Result<u64> {
        let n: i64 = self
            .conn
            .query_row(
                "SELECT current_turn FROM counters WHERE session_id = ?1",
                rusqlite::params![session_id],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or(0);
        Ok(n as u64)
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
    fn turn_index_is_monotonic() {
        let (_d, s) = store();
        assert_eq!(s.next_turn_index("sess").unwrap(), 1);
        assert_eq!(s.next_turn_index("sess").unwrap(), 2);
        assert_eq!(s.next_turn_index("sess").unwrap(), 3);
        assert_eq!(s.current_turn("sess").unwrap(), 3);
        assert_eq!(s.next_turn_index("other").unwrap(), 1);
    }

    #[test]
    fn take_open_removes_the_row() {
        let (_d, s) = store();
        let span = super::OpenSpan {
            session_id: "s".into(),
            logical_key: "tool:tu_1".into(),
            span_id: "abcd".into(),
            parent_span_id: Some("ef01".into()),
            name: "Bash".into(),
            kind: 3,
            start_unix_nano: 42,
            attrs_json: "{}".into(),
        };
        s.open_span(&span).unwrap();
        assert_eq!(s.take_open("s", "tool:tu_1").unwrap().as_ref(), Some(&span));
        assert_eq!(s.take_open("s", "tool:tu_1").unwrap(), None);
    }

    #[test]
    fn an_old_open_span_keeps_its_original_start_until_it_closes() {
        let (_d, s) = store();
        let span = super::OpenSpan {
            session_id: "s".into(),
            logical_key: "tool:long".into(),
            span_id: "long".into(),
            parent_span_id: None,
            name: "long".into(),
            kind: 1,
            start_unix_nano: 100,
            attrs_json: "[]".into(),
        };
        s.open_span(&span).unwrap();
        // However late the close arrives, the provisional row is still there.
        assert_eq!(s.take_open("s", "tool:long").unwrap(), Some(span));
    }

    fn open(session: &str, key: &str, parent: Option<&str>, start: u64) -> super::OpenSpan {
        super::OpenSpan {
            session_id: session.into(),
            logical_key: key.into(),
            span_id: format!("{session}/{key}"),
            parent_span_id: parent.map(Into::into),
            name: "Bash".into(),
            kind: 3,
            start_unix_nano: start,
            attrs_json: "[]".into(),
        }
    }

    #[test]
    fn open_tools_selects_by_parent_scope_and_scope_prefix_literally() {
        use super::OpenTools;
        let (_d, s) = store();
        for span in [
            open("root", "tool:a", Some("turn-1"), 1),
            open("root", "tool:b", Some("turn-2"), 2),
            open("root", "turn:1", None, 0),
            open("4:root:agent:1:x", "tool:c", Some("turn-x"), 3),
            open("4:root_agent", "tool:d", None, 4),
            open("other", "tool:e", Some("turn-1"), 5),
        ] {
            s.open_span(&span).unwrap();
        }
        let keys = |spans: Vec<super::OpenSpan>| {
            spans.into_iter().map(|s| s.logical_key).collect::<Vec<_>>()
        };
        assert_eq!(
            keys(
                s.open_tools(OpenTools::UnderParent {
                    scope: "root",
                    parent_span_id: "turn-1"
                })
                .unwrap()
            ),
            ["tool:a"]
        );
        assert_eq!(
            keys(s.open_tools(OpenTools::InScope("root")).unwrap()),
            ["tool:a", "tool:b"],
            "turn and agent records are not tools"
        );
        assert_eq!(
            keys(
                s.open_tools(OpenTools::InScopes {
                    root: "root",
                    child_prefix: "4:root:agent:"
                })
                .unwrap()
            ),
            ["tool:a", "tool:b", "tool:c"],
            "a lookalike scope outside the exact child prefix is excluded"
        );
        assert!(s
            .open_tools(OpenTools::InScopes {
                root: "%",
                child_prefix: "%"
            })
            .unwrap()
            .is_empty());
    }

    #[test]
    fn scope_seen_reports_any_recorded_lifecycle_state() {
        let (_d, s) = store();
        assert!(!s.scope_seen("a").unwrap());
        s.turn_ordinal("a", "t").unwrap();
        assert!(s.scope_seen("a").unwrap());
        s.observe_current_turn("b").unwrap();
        assert!(s.scope_seen("b").unwrap());
        s.open_span(&open("c", "tool:x", None, 1)).unwrap();
        assert!(s.scope_seen("c").unwrap());
        assert!(!s.scope_seen("d").unwrap());
    }

    #[test]
    fn turns_are_found_by_time_with_the_boundary_in_the_later_turn() {
        let (_d, s) = store();
        assert_eq!(s.turn_at("sess", 10).unwrap(), None);
        s.record_turn_start("sess", "t1", 100).unwrap();
        s.record_turn_start("sess", "t2", 200).unwrap();
        s.record_turn_start("sess", "t1", 150).unwrap();
        s.record_turn_start("other", "o1", 0).unwrap();
        assert_eq!(s.turn_at("sess", 99).unwrap(), None, "before every turn");
        assert_eq!(
            s.turn_at("sess", 100).unwrap().as_deref(),
            Some("t1"),
            "start itself"
        );
        assert_eq!(s.turn_at("sess", 199).unwrap().as_deref(), Some("t1"));
        assert_eq!(
            s.turn_at("sess", 200).unwrap().as_deref(),
            Some("t2"),
            "clock-equal boundary"
        );
        assert_eq!(
            s.turn_at("sess", u64::MAX >> 2).unwrap().as_deref(),
            Some("t2")
        );
    }

    #[test]
    fn current_turn_defaults_to_zero() {
        let (_d, s) = store();
        assert_eq!(s.current_turn("nope").unwrap(), 0);
    }

    #[test]
    fn observing_current_turn_infers_only_the_initial_unprompted_reference() {
        let (_d, s) = store();
        assert_eq!(s.observe_current_turn("sess").unwrap(), (0, true));
        assert_eq!(s.observe_current_turn("sess").unwrap(), (0, false));
        assert_eq!(s.next_turn_index("sess").unwrap(), 1);
        assert_eq!(s.observe_current_turn("sess").unwrap(), (1, false));
        assert_eq!(s.next_turn_index("other").unwrap(), 1);
        assert_eq!(s.observe_current_turn("other").unwrap(), (1, false));
    }

    #[test]
    fn current_turn_propagates_database_errors() {
        let (_d, s) = store();
        s.conn.execute("DROP TABLE counters", []).unwrap();
        assert!(
            s.current_turn("sess").is_err(),
            "a broken counter must not silently become turn zero"
        );
    }

    #[test]
    fn turn_ordinal_assigns_stable_per_session_ordinals() {
        let (_d, s) = store();
        assert_eq!(s.turn_ordinal("sess", "tid-a").unwrap(), (1, true));
        assert_eq!(s.turn_ordinal("sess", "tid-b").unwrap(), (2, true));
        assert_eq!(
            s.turn_ordinal("sess", "tid-a").unwrap(),
            (1, false),
            "idempotent for same turn_id; not first sight"
        );
        assert_eq!(s.turn_ordinal("sess", "tid-c").unwrap(), (3, true));
        assert_eq!(
            s.turn_ordinal("other", "tid-a").unwrap(),
            (1, true),
            "per-session"
        );
    }
}
