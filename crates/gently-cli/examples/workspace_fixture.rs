//! Create a credential-free enrollment handoff for disposable workspace tests.
//!
//! The handoff contains a reader identity and must only be piped directly to
//! the workspace enrollment command. This example never writes it to a file.

use anyhow::{ensure, Context};
use gently_raw::{enrollment::issue_workspace, OwnerKey};
use std::{
    io::{IsTerminal, Write},
    time::{SystemTime, UNIX_EPOCH},
};

fn main() -> anyhow::Result<()> {
    ensure!(
        !std::io::stdout().is_terminal(),
        "private fixture handoff requires stdout to be piped"
    );
    let mut arguments = std::env::args().skip(1);
    let tenant = arguments
        .next()
        .context("usage: workspace_fixture TENANT")?;
    ensure!(
        arguments.next().is_none(),
        "usage: workspace_fixture TENANT"
    );

    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    let expires = now.checked_add(3600).context("expiry overflow")?;
    let owner = OwnerKey::generate();
    let recipient = gently_raw::generate_device_identity()
        .to_public()
        .to_string();
    let handoff = issue_workspace(&owner, &[recipient], &tenant, expires)?;
    let encoded = handoff.encode_private_handoff()?;
    std::io::stdout().write_all(&encoded)?;
    Ok(())
}
