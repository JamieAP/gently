//! `gently status` - local capture, recipient-policy and export health.
//!
//! Reads the store's health row + queue/quarantine depth so a silently-failing
//! detached exporter is observable without any daemon: the *query* tells you
//! whether spans are flowing.

use crate::config::Config;
use crate::export_state::{self, ExportState};
use anyhow::Result;
use comfy_table::{Cell, Table};
use gently_store::Store;
use std::time::{SystemTime, UNIX_EPOCH};

fn now_nanos() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0)
}

fn ago(when: Option<u64>) -> String {
    crate::export_state::ago(when, now_nanos())
}

/// Exit code of `gently status --check` when the export queue is stalled.
const STALLED_EXIT_CODE: i32 = 3;
/// Exit code of `gently status --check` when envelopes sit in quarantine.
const REJECTING_EXIT_CODE: i32 = 4;

/// Where to send a user whose export is stalled.
const STALLED_HINT: &str = "see `gently status` docs: start the collector or exporter (docs/guides/troubleshooting.md#export-stalled)";

pub fn run(json: bool, check: bool) -> Result<()> {
    let cfg = Config::load()?;
    cfg.ensure_state_dir()?;
    let store = Store::open(&cfg.state_db())?;

    let pending = store.outbox_len()?;
    let oldest_pending = store.outbox_oldest_created_unix_nano()?;
    let quarantined = store.quarantine_len()?;
    let h = store.health_snapshot()?;
    let raw = store.raw_objects_stats(&cfg.tenant_id)?;
    let capture = store.capture_snapshot()?;
    let disk = store.storage_stats()?;
    let policy = crate::local_raw::policy_health(&cfg);
    let expires = policy.expires();
    let now = now_nanos();
    let state = export_state::classify(
        now,
        pending,
        oldest_pending,
        h.last_ok_unix_nano,
        export_state::Quarantine {
            count: quarantined,
            newest_unix_nano: store.quarantine_newest_unix_nano()?,
        },
        export_state::STATUS_STALE_AFTER_SECS,
    );
    if check {
        return check_exit(&state, now);
    }
    let last_outcome = capture.last_outcome.map(|v| v.label());
    let degraded = matches!(
        policy,
        crate::local_raw::PolicyState::Unavailable | crate::local_raw::PolicyState::Expired(_)
    ) || capture.last_outcome.is_some_and(|v| {
        !matches!(
            v,
            gently_store::CaptureOutcome::Encrypted | gently_store::CaptureOutcome::MetadataOnly
        )
    });
    // Status remains useful for invalid configuration, but must not echo URL
    // userinfo, paths or query strings that might contain private values.
    let collector = if cfg.collector_url.is_empty() {
        "-".to_string()
    } else {
        reqwest::Url::parse(&cfg.collector_url)
            .map(|url| url.origin().ascii_serialization())
            .unwrap_or_else(|_| "invalid URL".into())
    };

    if json {
        println!(
            "{}",
            serde_json::json!({
                "collector_url": collector,
                "capture": {"degraded": degraded, "last_capture_unix_nano": capture.last_capture_unix_nano,
                    "last_outcome": last_outcome, "counts": capture.counts,
                    "usage": cfg.capture_usage},
                "policy": {"state": policy.label(), "expires_unix_secs": expires},
                "export": {"state": state.label(), "oldest_pending_unix_nano": oldest_pending,
                    "pending": pending, "quarantined": quarantined,
                    "consecutive_failures": h.consecutive_failures,
                    "last_attempt_unix_nano": h.last_attempt_unix_nano,
                    "last_ok_unix_nano": h.last_ok_unix_nano},
                "raw": {"objects": raw.objects, "bytes": raw.bytes,
                    "pending": raw.pending_objects, "pending_bytes": raw.pending_bytes,
                    "delivered": raw.delivered_objects, "delivered_bytes": raw.delivered_bytes,
                    "quarantined": raw.quarantined_objects,
                    "quarantined_bytes": raw.quarantined_bytes,
                    "last_rejection_status": raw.last_rejection_status,
                    "budget_bytes": null, "retention": "keep_forever"},
                "database": {"file_bytes": disk.file_bytes, "free_bytes": disk.free_bytes,
                    "auto_vacuum": disk.auto_vacuum.label()}
            })
        );
        return Ok(());
    }

    let mut t = Table::new();
    t.set_header(vec!["field", "value"]);
    t.add_row(vec![
        Cell::new("export_state"),
        Cell::new(match state {
            ExportState::Stalled { .. } => {
                format!(
                    "{} \u{2014} {STALLED_HINT}",
                    export_state::summary(&state, now)
                )
            }
            _ => export_state::summary(&state, now),
        }),
    ]);
    t.add_row(vec![
        Cell::new("usage_capture"),
        Cell::new(match cfg.capture_usage {
            true => "on (Claude and Antigravity transcripts are read for token usage)".to_string(),
            false => format!("off \u{2014} {}", crate::usage_report::CAPTURE_OFF),
        }),
    ]);
    t.add_row(vec![Cell::new("capture_degraded"), Cell::new(degraded)]);
    t.add_row(vec![
        Cell::new("last_capture"),
        Cell::new(ago(capture.last_capture_unix_nano)),
    ]);
    t.add_row(vec![
        Cell::new("last_capture_outcome"),
        Cell::new(last_outcome.unwrap_or("never")),
    ]);
    t.add_row(vec![
        Cell::new("recipient_policy"),
        Cell::new(policy.label()),
    ]);
    t.add_row(vec![
        Cell::new("policy_expires_unix_secs"),
        Cell::new(expires.map(|v| v.to_string()).unwrap_or_else(|| "-".into())),
    ]);
    for (outcome, count) in &capture.counts {
        t.add_row(vec![
            Cell::new(format!("capture_{outcome}")),
            Cell::new(count),
        ]);
    }
    t.add_row(vec![Cell::new("collector_url"), Cell::new(collector)]);
    t.add_row(vec![Cell::new("prefer_quic"), Cell::new(cfg.prefer_quic)]);
    t.add_row(vec![Cell::new("pending (outbox)"), Cell::new(pending)]);
    t.add_row(vec![Cell::new("quarantined"), Cell::new(quarantined)]);
    t.add_row(vec![Cell::new("tenant_id"), Cell::new(&cfg.tenant_id)]);
    t.add_row(vec![Cell::new("device_id"), Cell::new(&cfg.device_id)]);
    t.add_row(vec![Cell::new("raw_objects"), Cell::new(raw.objects)]);
    t.add_row(vec![Cell::new("raw_bytes"), Cell::new(raw.bytes)]);
    t.add_row(vec![
        Cell::new("raw_delivered"),
        Cell::new(raw.delivered_objects),
    ]);
    t.add_row(vec![
        Cell::new("raw_delivered_bytes"),
        Cell::new(raw.delivered_bytes),
    ]);
    t.add_row(vec![
        Cell::new("raw_pending"),
        Cell::new(raw.pending_objects),
    ]);
    t.add_row(vec![
        Cell::new("raw_pending_bytes"),
        Cell::new(raw.pending_bytes),
    ]);
    t.add_row(vec![
        Cell::new("raw_quarantined"),
        Cell::new(raw.quarantined_objects),
    ]);
    t.add_row(vec![
        Cell::new("raw_quarantined_bytes"),
        Cell::new(raw.quarantined_bytes),
    ]);
    t.add_row(vec![
        Cell::new("raw_last_rejection"),
        Cell::new(
            raw.last_rejection_status
                .map(|status| format!("HTTP {status}"))
                .unwrap_or_else(|| "-".into()),
        ),
    ]);
    t.add_row(vec![Cell::new("raw_budget_bytes"), Cell::new("unlimited")]);
    t.add_row(vec![Cell::new("raw_retention"), Cell::new("keep forever")]);
    t.add_row(vec![Cell::new("db_bytes"), Cell::new(disk.file_bytes)]);
    t.add_row(vec![Cell::new("db_free_bytes"), Cell::new(disk.free_bytes)]);
    t.add_row(vec![
        Cell::new("db_auto_vacuum"),
        Cell::new(match disk.auto_vacuum {
            gently_store::AutoVacuum::None if disk.free_bytes > 0 => {
                "none (run `gently state compact` to reclaim)".to_string()
            }
            mode => mode.label().to_string(),
        }),
    ]);
    t.add_row(vec![
        Cell::new("consecutive_failures"),
        Cell::new(h.consecutive_failures),
    ]);
    t.add_row(vec![
        Cell::new("last_export"),
        Cell::new(ago(h.last_attempt_unix_nano)),
    ]);
    t.add_row(vec![
        Cell::new("last_success"),
        Cell::new(ago(h.last_ok_unix_nano)),
    ]);
    t.add_row(vec![
        Cell::new("last_error"),
        Cell::new(h.last_error.as_deref().unwrap_or("-")),
    ]);
    println!("{t}");
    Ok(())
}

/// `--check`: silent when the queue is idle or flowing; otherwise the summary
/// on stderr and a distinct exit code, so cron or a login item can alert.
fn check_exit(state: &ExportState, now: u64) -> Result<()> {
    match state {
        ExportState::Stalled { .. } => {
            eprintln!("{}", export_state::summary(state, now));
            std::process::exit(STALLED_EXIT_CODE)
        }
        ExportState::Rejecting { .. } => {
            eprintln!("{}", export_state::summary(state, now));
            std::process::exit(REJECTING_EXIT_CODE)
        }
        ExportState::Idle | ExportState::Flowing => Ok(()),
    }
}
