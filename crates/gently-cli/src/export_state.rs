//! Is the export queue draining? A pure classification of outbox age and the
//! last successful export, shared by `gently status` and the SessionStart
//! warning so a stalled exporter is loud without any daemon.

/// Seconds a queue may sit unexported before `gently status` calls it stalled.
pub const STATUS_STALE_AFTER_SECS: u64 = 3600;

const NANOS_PER_SEC: u64 = 1_000_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportState {
    /// Nothing is waiting to be exported.
    Idle,
    /// Spans are queued, but the exporter is keeping up or the backlog is young.
    Flowing,
    /// Spans have waited longer than the threshold and no export has succeeded
    /// within it either.
    Stalled {
        oldest_pending_unix_nano: u64,
        pending: usize,
        last_ok_unix_nano: Option<u64>,
    },
    /// The queue drains, but the collector has refused envelopes, which
    /// now sit in quarantine undelivered.
    Rejecting {
        quarantined: usize,
        newest_unix_nano: u64,
    },
}

/// Envelopes the exporter moved to quarantine because they can never be
/// delivered as they are.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Quarantine {
    pub count: usize,
    pub newest_unix_nano: Option<u64>,
}

impl ExportState {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Flowing => "flowing",
            Self::Stalled { .. } => "stalled",
            Self::Rejecting { .. } => "rejecting",
        }
    }
}

/// Classify the queue. `now`, `oldest_pending` and `last_ok` are unix nanos.
/// A timestamp is stale only when strictly older than `stale_after_secs`.
pub fn classify(
    now: u64,
    pending: usize,
    oldest_pending: Option<u64>,
    last_ok: Option<u64>,
    quarantine: Quarantine,
    stale_after_secs: u64,
) -> ExportState {
    let stale = |at: u64| is_stale(now, at, stale_after_secs);
    match (pending, oldest_pending, quarantine) {
        (pending, Some(oldest), _) if pending > 0 && stale(oldest) && last_ok.is_none_or(stale) => {
            ExportState::Stalled {
                oldest_pending_unix_nano: oldest,
                pending,
                last_ok_unix_nano: last_ok,
            }
        }
        (
            _,
            _,
            Quarantine {
                count,
                newest_unix_nano: Some(newest),
            },
        ) if count > 0 => ExportState::Rejecting {
            quarantined: count,
            newest_unix_nano: newest,
        },
        (0, _, _) => ExportState::Idle,
        _ => ExportState::Flowing,
    }
}

/// Strictly older than the threshold.
pub fn is_stale(now: u64, at: u64, stale_after_secs: u64) -> bool {
    now.saturating_sub(at) > stale_after_secs.saturating_mul(NANOS_PER_SEC)
}

/// Classify the store as it stands, using the exporter's last recorded success.
pub fn current(
    store: &gently_store::Store,
    now: u64,
    stale_after_secs: u64,
) -> gently_store::Result<ExportState> {
    // The oldest row is an index lookup; the full count runs only for a
    // backlog that is already old enough to report.
    let oldest = store.outbox_oldest_created_unix_nano()?;
    let pending = match oldest {
        Some(at) if is_stale(now, at, stale_after_secs) => store.outbox_len()?,
        Some(_) => 1,
        None => 0,
    };
    let newest = store.quarantine_newest_unix_nano()?;
    let quarantine = Quarantine {
        count: match newest {
            Some(_) => store.quarantine_len()?,
            None => 0,
        },
        newest_unix_nano: newest,
    };
    Ok(classify(
        now,
        pending,
        oldest,
        store.health_snapshot()?.last_ok_unix_nano,
        quarantine,
        stale_after_secs,
    ))
}

/// One line for humans: `idle`, `flowing`, or what is stuck and for how long.
pub fn summary(state: &ExportState, now: u64) -> String {
    match *state {
        ExportState::Idle => "idle".into(),
        ExportState::Flowing => "flowing".into(),
        ExportState::Stalled {
            oldest_pending_unix_nano,
            pending,
            last_ok_unix_nano,
        } => format!(
            "STALLED: {pending} spans queued since {}; last successful export {}",
            ago(Some(oldest_pending_unix_nano), now),
            ago(last_ok_unix_nano, now),
        ),
        ExportState::Rejecting {
            quarantined,
            newest_unix_nano,
        } => format!(
            "REJECTED: {quarantined} envelopes rejected by the collector and quarantined, \
             the latest {}; inspect with `gently quarantine list`",
            ago(Some(newest_unix_nano), now),
        ),
    }
}

/// Human-readable "time since" for a unix-nanos instant.
pub fn ago(when: Option<u64>, now: u64) -> String {
    let Some(when) = when else {
        return "never".into();
    };
    if now < when {
        return "just now".into();
    }
    let secs = (now - when) / NANOS_PER_SEC;
    match secs {
        0..=59 => format!("{secs}s ago"),
        60..=3599 => format!("{}m ago", secs / 60),
        3600..=172_799 => format!("{}h ago", secs / 3600),
        _ => format!("{}d ago", secs / 86_400),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: u64 = NANOS_PER_SEC;
    const NOW: u64 = 100 * 86_400 * S;
    const LIMIT: u64 = 3600;

    fn at(secs_ago: u64) -> Option<u64> {
        Some(NOW - secs_ago * S)
    }

    #[test]
    fn nothing_pending_is_idle_whatever_the_history() {
        assert_eq!(
            classify(NOW, 0, None, None, Quarantine::default(), LIMIT),
            ExportState::Idle
        );
        assert_eq!(
            classify(NOW, 0, at(9999), at(9999), Quarantine::default(), LIMIT),
            ExportState::Idle
        );
    }

    #[test]
    fn a_young_backlog_is_flowing_even_if_nothing_ever_succeeded() {
        assert_eq!(
            classify(NOW, 3, at(10), None, Quarantine::default(), LIMIT),
            ExportState::Flowing
        );
    }

    #[test]
    fn an_old_backlog_with_a_recent_success_is_flowing() {
        assert_eq!(
            classify(NOW, 3, at(9999), at(30), Quarantine::default(), LIMIT),
            ExportState::Flowing
        );
    }

    #[test]
    fn an_old_backlog_without_any_success_is_stalled() {
        assert_eq!(
            classify(NOW, 7, at(LIMIT + 1), None, Quarantine::default(), LIMIT),
            ExportState::Stalled {
                oldest_pending_unix_nano: NOW - (LIMIT + 1) * S,
                pending: 7,
                last_ok_unix_nano: None,
            }
        );
    }

    #[test]
    fn an_old_backlog_with_an_old_success_is_stalled() {
        assert!(matches!(
            classify(
                NOW,
                7,
                at(9999),
                at(LIMIT + 1),
                Quarantine::default(),
                LIMIT
            ),
            ExportState::Stalled {
                last_ok_unix_nano: Some(_),
                ..
            }
        ));
    }

    #[test]
    fn the_threshold_itself_is_not_yet_stale() {
        assert_eq!(
            classify(NOW, 7, at(LIMIT), None, Quarantine::default(), LIMIT),
            ExportState::Flowing
        );
        assert_eq!(
            classify(
                NOW,
                7,
                at(LIMIT + 1),
                at(LIMIT),
                Quarantine::default(),
                LIMIT
            ),
            ExportState::Flowing
        );
        assert!(matches!(
            classify(
                NOW,
                7,
                at(LIMIT + 1),
                at(LIMIT + 1),
                Quarantine::default(),
                LIMIT
            ),
            ExportState::Stalled { .. }
        ));
    }

    #[test]
    fn pending_rows_with_no_timestamp_cannot_be_judged_stalled() {
        assert_eq!(
            classify(NOW, 4, None, None, Quarantine::default(), LIMIT),
            ExportState::Flowing
        );
    }

    #[test]
    fn future_timestamps_are_never_stale() {
        assert_eq!(
            classify(
                NOW,
                1,
                Some(NOW + 5 * S),
                None,
                Quarantine::default(),
                LIMIT
            ),
            ExportState::Flowing
        );
    }

    #[test]
    fn labels_name_each_state() {
        assert_eq!(ExportState::Idle.label(), "idle");
        assert_eq!(ExportState::Flowing.label(), "flowing");
        assert_eq!(
            classify(NOW, 1, at(LIMIT + 1), None, Quarantine::default(), LIMIT).label(),
            "stalled"
        );
    }

    #[test]
    fn summary_names_count_and_both_ages() {
        let state = classify(
            NOW,
            12345,
            at(21 * 86_400),
            at(21 * 86_400),
            Quarantine::default(),
            LIMIT,
        );
        assert_eq!(
            summary(&state, NOW),
            "STALLED: 12345 spans queued since 21d ago; last successful export 21d ago"
        );
        let never = classify(NOW, 2, at(7200), None, Quarantine::default(), LIMIT);
        assert_eq!(
            summary(&never, NOW),
            "STALLED: 2 spans queued since 2h ago; last successful export never"
        );
        assert_eq!(summary(&ExportState::Idle, NOW), "idle");
        assert_eq!(summary(&ExportState::Flowing, NOW), "flowing");
    }

    #[test]
    fn ago_steps_through_seconds_minutes_hours_and_days() {
        let cases = [
            (0, "0s ago"),
            (59, "59s ago"),
            (60, "1m ago"),
            (3599, "59m ago"),
            (3600, "1h ago"),
            (172_799, "47h ago"),
            (172_800, "2d ago"),
            (21 * 86_400 + 5, "21d ago"),
        ];
        for (secs, want) in cases {
            assert_eq!(ago(at(secs), NOW), want);
        }
        assert_eq!(ago(None, NOW), "never");
        assert_eq!(ago(Some(NOW + S), NOW), "just now");
    }

    #[test]
    fn quarantine_makes_a_draining_queue_rejecting_but_never_hides_a_stall() {
        let rejected = Quarantine {
            count: 2,
            newest_unix_nano: at(60),
        };
        assert_eq!(
            classify(NOW, 0, None, at(10), rejected, LIMIT),
            ExportState::Rejecting {
                quarantined: 2,
                newest_unix_nano: NOW - 60 * S
            }
        );
        assert_eq!(
            classify(NOW, 3, at(10), None, rejected, LIMIT).label(),
            "rejecting"
        );
        assert_eq!(
            classify(NOW, 3, at(LIMIT + 1), None, rejected, LIMIT).label(),
            "stalled"
        );
        assert!(summary(&classify(NOW, 0, None, None, rejected, LIMIT), NOW)
            .contains("2 envelopes rejected"));
    }
}
