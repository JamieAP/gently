//! Keyless, namespace-pinned encrypted-state recovery.
use crate::config::Config;
use anyhow::{ensure, Result};
use clap::Subcommand;
use gently_store::{recovery_leftovers, remove_recovery_leftovers, Leftover, Store};
use std::path::{Path, PathBuf};

#[derive(Subcommand)]
pub enum StateCommand {
    /// Make a consistent private SQLite backup (including live WAL changes).
    Backup {
        path: PathBuf,
        /// Delete private temporaries left in the destination directory by an
        /// interrupted backup. Only exact owner-only Gently temporaries qualify.
        #[arg(long)]
        remove_stale: bool,
    },
    /// Restore into missing state.db; stop Gently first. Never replaces state.
    Restore { path: PathBuf },
    /// Rebuild state.db to reclaim free space and enable incremental
    /// auto-vacuum on databases created by older versions. Stop agents and the
    /// exporter first: it blocks hook writes for the duration and needs free
    /// disk about the size of the database.
    Compact,
}
pub fn run(command: StateCommand) -> Result<()> {
    let cfg = Config::load()?;
    cfg.ensure_state_dir()?;
    match command {
        StateCommand::Backup { path, remove_stale } => {
            ensure!(
                cfg.state_db().exists(),
                "no local state database to back up"
            );
            for line in leftover_report(&path, remove_stale)? {
                eprintln!("{line}");
            }
            Store::open(&cfg.state_db())?.backup(&path, &cfg.tenant_id, &cfg.device_id)?;
            println!("Created a private consistent state backup; store policy and reader recovery separately.");
        }
        StateCommand::Restore { path } => {
            Store::restore_backup(&path, &cfg.state_db(), &cfg.tenant_id, &cfg.device_id)?;
            println!("Restored encrypted state for the configured namespace; verify policy and gently status before restarting.");
        }
        StateCommand::Compact => compact(&cfg)?,
    }
    Ok(())
}

/// Full VACUUM blocks every writer, so it is never implicit. Holding the
/// exporter lock keeps `export --watch` from running underneath it.
fn compact(cfg: &Config) -> Result<()> {
    use fs4::fs_std::FileExt;
    ensure!(
        cfg.state_db().exists(),
        "no local state database to compact"
    );
    let lock_path = cfg.runtime_dir().join("export.lock");
    let lock = gently_store::private_fs::open_private_file(&lock_path, false)?;
    ensure!(
        lock.try_lock_exclusive().is_ok(),
        "an exporter is running; stop it before compacting"
    );
    let store = Store::open(&cfg.state_db())?;
    let before = store.storage_stats()?;
    store.compact()?;
    let after = store.storage_stats()?;
    let _ = FileExt::unlock(&lock);
    println!(
        "Compacted state database: {} -> {} bytes (auto_vacuum {}).",
        before.file_bytes,
        after.file_bytes,
        after.auto_vacuum.label()
    );
    Ok(())
}

/// Surface partial private copies from interrupted backups before making a
/// new one. Removal is opt-in because a concurrent backup may still own them.
fn leftover_report(destination: &Path, remove: bool) -> Result<Vec<String>> {
    let (ours, unverified): (Vec<_>, Vec<_>) = recovery_leftovers(destination)?
        .into_iter()
        .partition(|leftover| matches!(leftover, Leftover::Ours(_)));
    let mut lines = Vec::new();
    match (ours.len(), remove) {
        (0, _) => (),
        (_, true) => lines.push(format!(
            "gently: removed {} interrupted backup temporary file(s) from the destination directory.",
            remove_recovery_leftovers(&ours)?
        )),
        (found, false) => lines.push(format!(
            "gently: found {found} interrupted backup temporary file(s) (.gently-recovery-*.db*) holding private metadata in the destination directory; once no other backup or restore is running, rerun with --remove-stale to delete them."
        )),
    }
    if !unverified.is_empty() {
        lines.push(format!(
            "gently: left {} file(s) named like backup temporaries that are linked, not regular, not owner-only or not exactly Gently's; review them manually.",
            unverified.len()
        ));
    }
    Ok(lines)
}
