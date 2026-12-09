//! `gently status` reports whether export is idle, flowing or stalled, on a
//! real store in a disposable state directory.

use assert_cmd::Command;
use gently_store::Store;
use predicates::str::{contains, is_empty};
use std::path::{Path, PathBuf};

const DAY_NANOS: u64 = 86_400 * 1_000_000_000;

fn db_path(state: &Path) -> PathBuf {
    state.join("tenants/personal/devices/synthetic-host/state.db")
}

fn now_nanos() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos() as u64
}

fn status(state: &Path, args: &[&str]) -> assert_cmd::assert::Assert {
    Command::cargo_bin("gently")
        .unwrap()
        .env_clear()
        .env("HOME", state)
        .env("PATH", "/usr/bin:/bin")
        .env("GENTLY_STATE_DIR", state)
        .env("GENTLY_TENANT_ID", "personal")
        .env("GENTLY_DEVICE_ID", "synthetic-host")
        .arg("status")
        .args(args)
        .assert()
}

/// Queue `rows` synthetic envelopes, all enqueued `age_days` ago.
fn queue(state: &Path, rows: usize, age_days: u64) -> Store {
    let db = db_path(state);
    std::fs::create_dir_all(db.parent().unwrap()).unwrap();
    let store = Store::open(&db).unwrap();
    for _ in 0..rows {
        store.outbox_enqueue("{}").unwrap();
    }
    let created = now_nanos() - age_days * DAY_NANOS;
    rusqlite::Connection::open(&db)
        .unwrap()
        .execute("UPDATE outbox SET created_unix_nano = ?1", [created as i64])
        .unwrap();
    store
}

fn json(state: &Path) -> serde_json::Value {
    let out = status(state, &["--json"])
        .success()
        .get_output()
        .stdout
        .clone();
    serde_json::from_slice(&out).unwrap()
}

#[test]
fn a_fresh_store_is_idle_and_check_is_silent() {
    let dir = tempfile::tempdir().unwrap();
    let report = json(dir.path());
    assert_eq!(report["export"]["state"], "idle");
    assert!(report["export"]["oldest_pending_unix_nano"].is_null());
    assert_eq!(report["export"]["pending"], 0);
    status(dir.path(), &["--check"])
        .success()
        .stdout(is_empty())
        .stderr(is_empty());
}

#[test]
fn old_pending_rows_without_any_success_are_stalled() {
    let dir = tempfile::tempdir().unwrap();
    let _store = queue(dir.path(), 3, 21);
    let report = json(dir.path());
    assert_eq!(report["export"]["state"], "stalled");
    assert_eq!(report["export"]["pending"], 3);
    assert!(
        report["export"]["oldest_pending_unix_nano"]
            .as_u64()
            .unwrap()
            > 0
    );
    status(dir.path(), &["--check"])
        .code(3)
        .stdout(is_empty())
        .stderr(contains("STALLED: 3 spans queued since 21d ago"))
        .stderr(contains("last successful export never"));
}

#[test]
fn the_table_leads_with_the_stalled_summary_and_where_to_look() {
    let dir = tempfile::tempdir().unwrap();
    let _store = queue(dir.path(), 2, 3);
    let out = status(dir.path(), &[])
        .success()
        .get_output()
        .stdout
        .clone();
    let table = String::from_utf8(out).unwrap();
    let first_row = table.lines().find(|l| l.contains("export_state")).unwrap();
    assert!(first_row.contains("STALLED: 2 spans queued since 3d ago"));
    let state_at = table.find("export_state").unwrap();
    assert!(state_at < table.find("capture_degraded").unwrap());
    assert!(table.contains("troubleshooting.md#export-stalled"));
}

#[test]
fn a_recent_success_keeps_an_old_backlog_flowing() {
    let dir = tempfile::tempdir().unwrap();
    let store = queue(dir.path(), 3, 21);
    store.health_record_success(now_nanos()).unwrap();
    assert_eq!(json(dir.path())["export"]["state"], "flowing");
    status(dir.path(), &["--check"]).success();
}

#[test]
fn a_young_backlog_is_flowing() {
    let dir = tempfile::tempdir().unwrap();
    let _store = queue(dir.path(), 3, 0);
    assert_eq!(json(dir.path())["export"]["state"], "flowing");
    status(dir.path(), &[])
        .success()
        .stdout(contains("flowing"));
}

#[test]
fn check_and_json_are_mutually_exclusive() {
    let dir = tempfile::tempdir().unwrap();
    status(dir.path(), &["--check", "--json"]).code(2);
}

fn hook(state: &Path, harness: &str, payload: &str) -> assert_cmd::assert::Assert {
    Command::cargo_bin("gently")
        .unwrap()
        .env_clear()
        .env("HOME", state)
        .env("PATH", "/usr/bin:/bin")
        .env("GENTLY_STATE_DIR", state)
        .env("GENTLY_TENANT_ID", "personal")
        .env("GENTLY_DEVICE_ID", "synthetic-host")
        .args(["hook", "--harness", harness])
        .write_stdin(payload)
        .assert()
        .success()
}

const SESSION_START: &str =
    r#"{"hook_event_name":"SessionStart","session_id":"stale-warning","cwd":"/workspace"}"#;
const PRE_TOOL_USE: &str = r#"{"hook_event_name":"PreToolUse","session_id":"stale-warning","cwd":"/workspace","tool_name":"Bash","tool_use_id":"t1","tool_input":{}}"#;

#[test]
fn session_start_with_a_stale_backlog_prints_one_json_system_message() {
    for harness in ["claude", "codex"] {
        let dir = tempfile::tempdir().unwrap();
        let _store = queue(dir.path(), 3, 21);
        let out = hook(dir.path(), harness, SESSION_START)
            .get_output()
            .stdout
            .clone();
        let text = String::from_utf8(out).unwrap();
        assert_eq!(text.lines().count(), 1, "{harness}: {text:?}");
        assert!(text.ends_with('\n'));
        let message: serde_json::Value = serde_json::from_str(text.trim_end()).unwrap();
        assert_eq!(message.as_object().unwrap().len(), 1);
        let line = message["systemMessage"].as_str().unwrap();
        assert!(
            line.starts_with("STALLED: 4 spans queued since 21d ago"),
            "{line}"
        );
        assert!(line.contains("last successful export never"));
        assert!(line.ends_with("run `gently status`"));
    }
}

#[test]
fn session_start_with_an_empty_backlog_prints_nothing() {
    let dir = tempfile::tempdir().unwrap();
    hook(dir.path(), "claude", SESSION_START).stdout(is_empty());
}

#[test]
fn session_start_with_a_recent_export_success_prints_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let store = queue(dir.path(), 3, 21);
    store.health_record_success(now_nanos()).unwrap();
    hook(dir.path(), "claude", SESSION_START).stdout(is_empty());
}

#[test]
fn other_events_never_print_even_with_a_stale_backlog() {
    let dir = tempfile::tempdir().unwrap();
    let _store = queue(dir.path(), 3, 21);
    hook(dir.path(), "claude", PRE_TOOL_USE).stdout(is_empty());
}

#[test]
fn zero_hours_disables_the_warning() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("config.toml"),
        "stale_export_warning_hours = 0\n",
    )
    .unwrap();
    let _store = queue(dir.path(), 3, 21);
    hook(dir.path(), "claude", SESSION_START).stdout(is_empty());
}

#[test]
fn the_warning_threshold_is_configurable() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("config.toml"),
        "stale_export_warning_hours = 48\n",
    )
    .unwrap();
    let _store = queue(dir.path(), 3, 1);
    hook(dir.path(), "claude", SESSION_START).stdout(is_empty());
    std::fs::write(
        dir.path().join("config.toml"),
        "stale_export_warning_hours = 12\n",
    )
    .unwrap();
    hook(dir.path(), "claude", SESSION_START).stdout(contains("systemMessage"));
}

/// Queue `rows` envelopes and quarantine them as collector rejections, as the
/// exporter does for a row the collector refuses (for example HTTP 413).
fn quarantine(state: &Path, rows: usize, age_days: u64) {
    let store = queue(state, rows, 0);
    let ids: Vec<i64> = store
        .outbox_take_batch(rows)
        .unwrap()
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    store
        .outbox_quarantine(
            &ids,
            gently_store::QuarantineReason::CollectorRejection { status: 413 },
        )
        .unwrap();
    let at = now_nanos() - age_days * DAY_NANOS;
    rusqlite::Connection::open(db_path(state))
        .unwrap()
        .execute(
            "UPDATE quarantine SET quarantined_unix_nano = ?1",
            [at as i64],
        )
        .unwrap();
}

#[test]
fn quarantined_rows_are_not_idle_and_fail_the_check() {
    let dir = tempfile::tempdir().unwrap();
    quarantine(dir.path(), 2, 0);
    status(dir.path(), &["--check"])
        .code(4)
        .stderr(contains("2 envelopes rejected"))
        .stderr(contains("gently quarantine"));
    assert_eq!(json(dir.path())["export"]["state"], "rejecting");
}

#[test]
fn session_start_warns_about_recent_rejections_but_not_old_ones() {
    let dir = tempfile::tempdir().unwrap();
    quarantine(dir.path(), 1, 0);
    hook(dir.path(), "claude", SESSION_START).stdout(contains("rejected"));
    let old = tempfile::tempdir().unwrap();
    quarantine(old.path(), 1, 30);
    hook(old.path(), "claude", SESSION_START).stdout(is_empty());
}

#[test]
fn the_warning_threshold_has_an_environment_override() {
    let dir = tempfile::tempdir().unwrap();
    let _store = queue(dir.path(), 3, 21);
    Command::cargo_bin("gently")
        .unwrap()
        .env_clear()
        .env("HOME", dir.path())
        .env("PATH", "/usr/bin:/bin")
        .env("GENTLY_STATE_DIR", dir.path())
        .env("GENTLY_TENANT_ID", "personal")
        .env("GENTLY_DEVICE_ID", "synthetic-host")
        .env("GENTLY_STALE_EXPORT_WARNING_HOURS", "0")
        .args(["hook", "--harness", "claude"])
        .write_stdin(SESSION_START)
        .assert()
        .success()
        .stdout(is_empty());
}

#[test]
fn antigravity_session_start_stays_silent_even_with_a_stale_backlog() {
    let dir = tempfile::tempdir().unwrap();
    let _store = queue(dir.path(), 3, 21);
    let payload = r#"{"hookEventName":"SessionStart","conversationId":"ag-stale","rootConversationId":"ag-stale","cwd":"/workspace"}"#;
    hook(dir.path(), "antigravity", payload).stdout(is_empty());
}
