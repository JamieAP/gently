//! `gently init --claude/--codex/--antigravity` - install hooks and MCP into a harness.
//!
//! Idempotent: merges into the existing config files, preserving every other
//! key, and skips entries that already point at this binary.
//! Human-facing output goes to stderr (stdout stays clean).

use crate::config::Config;
use anyhow::{Context, Result};
use gently_store::private_fs::{ensure_private_dir, harden_existing_file, write_private_file};
use serde_json::{json, Value};
use std::path::Path;
use toml_edit::{value, Array, ArrayOfTables, DocumentMut, Item, Table};

/// Observational Claude Code events checked through 2.1.332, which emits these
/// plus the two worktree replacers.
/// WorktreeCreate/Remove replace Git operations and must remain user-owned.
/// FileChanged observes existing watchers; the omitted matcher adds no files.
const MODELED_EVENTS: &[&str] = &[
    "SessionStart",
    "SessionEnd",
    "UserPromptSubmit",
    "Stop",
    "StopFailure",
    "PreToolUse",
    "PostToolUse",
    "PostToolUseFailure",
    "SubagentStart",
    "SubagentStop",
    "PermissionRequest",
    "PreCompact",
    "PostCompact",
    "PostToolBatch",
    "PostModelSwitch",
    "Setup",
    "UserPromptExpansion",
    "MessageDisplay",
    "Notification",
    "PermissionDenied",
    "TaskCreated",
    "TaskCompleted",
    "TeammateIdle",
    "InstructionsLoaded",
    "ConfigChange",
    "CwdChanged",
    "DirectoryAdded",
    "FileChanged",
    "PreModelSwitch",
    "Elicitation",
    "ElicitationResult",
    "PreSkillShellCommand",
];

pub fn run_claude(resolve_raw_values: bool) -> Result<()> {
    let cfg = Config::load()?;
    cfg.ensure_state_dir()?;
    let home = dirs::home_dir().context("cannot determine home directory")?;
    let exe = std::env::current_exe().context("cannot resolve current executable")?;

    scaffold_config(&cfg)?;
    let hooks_path = home.join(".claude").join("settings.json");
    let mcp_path = home.join(".claude.json");
    let cfg_path = cfg.state_dir.join("config.toml");
    // Stage and validate all three files before publishing any edit.
    let (settings, added_hooks) = stage_claude_hooks(&hooks_path, &exe)?;
    let mcp_config = stage_claude_mcp(&mcp_path, &exe, resolve_raw_values)?;
    let (usage_doc, usage) = stage_usage_capture(&cfg_path)?;
    write_json(&hooks_path, &settings)?;
    write_json(&mcp_path, &mcp_config)?;
    if let Some(doc) = usage_doc {
        write_toml_doc(&cfg_path, &doc)?;
    }

    eprintln!("gently: installed {added_hooks} hook event(s) into ~/.claude/settings.json");
    eprintln!("gently: registered MCP server 'gently' in ~/.claude.json");
    eprintln!("{}", usage.message("Claude"));
    eprintln!("gently: config at {}", cfg_path.display());
    eprintln!("gently: set collector_url there or GENTLY_COLLECTOR_URL, and inherit GENTLY_TOKEN from your secret launcher, then restart your session");
    Ok(())
}

/// What init did about reading harness transcripts for token usage.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UsageCapture {
    /// The key was absent: init turned it on.
    Enabled,
    /// The owner's explicit setting is kept.
    Kept(bool),
}

impl UsageCapture {
    fn message(self, harness: &str) -> String {
        match self {
            Self::Enabled => format!(
                "gently: enabled {harness} transcript usage capture (capture_usage = true in config.toml; token counts, model and ids only); set it to false to turn it off"
            ),
            Self::Kept(true) => {
                format!("gently: {harness} transcript usage capture is on (capture_usage = true)")
            }
            Self::Kept(false) => format!(
                "gently: {harness} transcript usage capture stays off (capture_usage = false); set it to true to record token usage"
            ),
        }
    }
}

/// Init is the owner's consent to read Claude/Antigravity transcripts for usage: an
/// absent key becomes `capture_usage = true`; an explicit value is kept.
fn stage_usage_capture(path: &Path) -> Result<(Option<DocumentMut>, UsageCapture)> {
    harden_existing_file(path)?;
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("cannot read Gently configuration at {}", path.display()))?;
    let mut doc = text.parse::<DocumentMut>().map_err(|_| {
        anyhow::anyhow!(
            "invalid Gently configuration TOML at {}; inspect the file before retrying init",
            path.display()
        )
    })?;
    if let Some(existing) = doc.get("capture_usage") {
        let on = existing
            .as_bool()
            .context("capture_usage in config.toml must be true or false")?;
        return Ok((None, UsageCapture::Kept(on)));
    }
    doc["capture_usage"] = value(true);
    Ok((Some(doc), UsageCapture::Enabled))
}

/// The coding agent whose registrations a command edits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Harness {
    Claude,
    Codex,
    Antigravity,
}

impl Harness {
    fn review_paths(self) -> &'static str {
        match self {
            Harness::Claude => "~/.claude/settings.json and ~/.claude.json",
            Harness::Codex => "~/.codex/config.toml and optional ~/.codex/hooks.json",
            Harness::Antigravity => {
                "~/.gemini/config/hooks.json and ~/.gemini/config/mcp_config.json"
            }
        }
    }
}

/// How one harness entry relates to this executable. Install migration and
/// uninstall share this verdict so their notions of ownership cannot drift.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ownership {
    /// An exact registration Gently emitted for this executable.
    Managed,
    /// Gently-shaped but not exactly ours: another path, wrapper or override.
    Lookalike,
    Foreign,
}

/// The handler fields that decide ownership, read from JSON or TOML.
#[derive(Clone, Copy)]
struct HandlerFields<'a> {
    kind: Option<&'a str>,
    command: Option<&'a str>,
    platform_override: bool,
}

fn json_handler(handler: &Value) -> HandlerFields<'_> {
    HandlerFields {
        kind: handler.get("type").and_then(Value::as_str),
        command: handler.get("command").and_then(Value::as_str),
        platform_override: handler.get("commandWindows").is_some()
            || handler.get("command_windows").is_some(),
    }
}

fn toml_handler(handler: &Table) -> HandlerFields<'_> {
    HandlerFields {
        kind: handler.get("type").and_then(Item::as_str),
        command: handler.get("command").and_then(Item::as_str),
        platform_override: handler.get("commandWindows").is_some()
            || handler.get("command_windows").is_some(),
    }
}

fn classify(handler: HandlerFields, owned: &[String]) -> Ownership {
    match handler {
        HandlerFields {
            kind: Some("command"),
            command: Some(command),
            platform_override: false,
        } if owned.iter().any(|owned| owned == command) => Ownership::Managed,
        HandlerFields {
            command: Some(command),
            ..
        } if looks_like_gently_hook(command) => Ownership::Lookalike,
        _ => Ownership::Foreign,
    }
}

fn classify_antigravity(handler: HandlerFields, owned: &[String]) -> Ownership {
    if handler.kind.is_none()
        && !handler.platform_override
        && handler
            .command
            .is_some_and(|command| owned.iter().any(|owned| owned == command))
    {
        return Ownership::Managed;
    }
    classify(handler, owned)
}

fn is_exact_command_present(
    handler: HandlerFields<'_>,
    command: &str,
    legacy: Option<&str>,
    allow_omitted_type: bool,
) -> bool {
    let type_ok = handler.kind == Some("command") || (allow_omitted_type && handler.kind.is_none());
    type_ok
        && handler
            .command
            .is_some_and(|existing| existing == command || legacy == Some(existing))
}

fn is_legacy_upgradeable(
    handler: HandlerFields<'_>,
    legacy: &str,
    allow_omitted_type: bool,
) -> bool {
    let type_ok = handler.kind == Some("command") || (allow_omitted_type && handler.kind.is_none());
    type_ok && !handler.platform_override && handler.command == Some(legacy)
}

/// A server named `gently` is ours only with this executable and `mcp` alone.
fn classify_server(command: Option<&str>, args: Option<Vec<&str>>, exe: &Path) -> Ownership {
    match (command, args.as_deref()) {
        (Some(command), Some(["mcp"])) if command == exe.to_string_lossy() => Ownership::Managed,
        _ => Ownership::Lookalike,
    }
}

fn looks_like_gently_hook(command: &str) -> bool {
    command.contains("gently") && command.contains(" hook")
}

/// Every hook command Gently has emitted for this executable, in current and
/// legacy quoting, for all harness flavours.
fn managed_commands(exe: &Path) -> Vec<String> {
    [shell_quote(exe), legacy_shell_quote(exe)]
        .into_iter()
        .flat_map(|quoted| {
            [
                format!("{quoted} hook"),
                format!("{quoted} hook --harness codex"),
                format!("{quoted} hook --harness antigravity"),
            ]
        })
        .collect()
}

#[derive(Debug, Default, PartialEq, Eq)]
struct UninstallCounts {
    hooks: usize,
    mcp: usize,
    retained: usize,
    /// Optional legacy files skipped unread because they are not ours to read.
    unread: usize,
}

impl UninstallCounts {
    fn changed(&self) -> bool {
        self.hooks + self.mcp > 0
    }

    fn include(&mut self, other: Self) {
        self.hooks += other.hooks;
        self.mcp += other.mcp;
        self.retained += other.retained;
        self.unread += other.unread;
    }

    fn handlers(verdicts: impl IntoIterator<Item = Ownership>) -> Self {
        verdicts
            .into_iter()
            .fold(Self::default(), |mut counts, verdict| {
                match verdict {
                    Ownership::Managed => counts.hooks += 1,
                    Ownership::Lookalike => counts.retained += 1,
                    Ownership::Foreign => (),
                }
                counts
            })
    }

    fn server(verdict: Option<Ownership>) -> Self {
        match verdict {
            Some(Ownership::Managed) => Self {
                mcp: 1,
                ..Self::default()
            },
            Some(_) => Self {
                retained: 1,
                ..Self::default()
            },
            None => Self::default(),
        }
    }
}

/// What uninstall tells the user, as a pure function of what it found.
fn uninstall_summary(harness: Harness, counts: &UninstallCounts) -> Vec<String> {
    let mut lines = vec![format!(
        "gently: removed {} hook handler(s) and {} MCP registration(s).",
        counts.hooks, counts.mcp
    )];
    if !counts.changed() {
        lines.push(
            "gently: no exact registrations matched this executable; no registrations removed."
                .into(),
        );
    }
    if counts.retained > 0 {
        lines.push(format!(
            "gently: retained {} possible Gently registration(s) for other paths, wrappers or platform overrides; review {} manually.",
            counts.retained,
            harness.review_paths()
        ));
    }
    if counts.unread > 0 {
        lines.push(format!(
            "gently: retained {} unread legacy hook file(s): ~/.codex/hooks.json is linked, not regular, or not owned by this user, so it was not read. Codex merges it with config.toml, so it may still register Gently hooks; remove them before deleting this binary.",
            counts.unread
        ));
    }
    lines.push(
        "gently: retained local state, policy, keys and user configuration. Restart the coding agent."
            .into(),
    );
    lines
}

/// Remove exact registrations for this executable; preserve state, policy,
/// identities, user wrappers, preferences and unknown harness configuration.
pub fn run_uninstall(harness: Harness) -> Result<()> {
    let home = dirs::home_dir().context("cannot determine home directory")?;
    let exe = std::env::current_exe().context("cannot resolve executable")?;
    let commands = managed_commands(&exe);
    let counts = match harness {
        Harness::Codex => uninstall_codex(&home, &exe, &commands)?,
        Harness::Claude => uninstall_claude(&home, &exe, &commands)?,
        Harness::Antigravity => uninstall_antigravity(&home, &exe, &commands)?,
    };
    for line in uninstall_summary(harness, &counts) {
        eprintln!("{line}");
    }
    Ok(())
}

fn refuse_symlink_target(path: &Path) -> Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            anyhow::bail!("refusing to follow symlink at {}", path.display());
        }
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn read_optional_with<T>(
    path: &Path,
    reader: impl FnOnce(&Path) -> Result<T>,
) -> Result<Option<T>> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => reader(path).map(Some),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn uninstall_codex(home: &Path, exe: &Path, commands: &[String]) -> Result<UninstallCounts> {
    let path = home.join(".codex/config.toml");
    let legacy_path = home.join(".codex/hooks.json");
    // Stage and validate all selected files before publishing any edit.
    let mut doc = read_optional_with(&path, read_toml_doc)?;
    let legacy_file = legacy_codex_file(&legacy_path)?;
    let mut legacy = (legacy_file == LegacyFile::Regular)
        .then(|| read_json(&legacy_path))
        .transpose()?;
    let mut changed = doc
        .as_mut()
        .map(|doc| remove_codex_registrations(doc, exe, commands))
        .transpose()?
        .unwrap_or_default();
    let legacy_changed = legacy
        .as_mut()
        .map(|config| remove_json_hooks(config, commands))
        .transpose()?
        .unwrap_or_default();
    if changed.changed() {
        write_toml_doc(&path, doc.as_ref().unwrap())?;
    }
    if legacy_changed.changed() {
        write_json(&legacy_path, legacy.as_ref().unwrap())?;
    }
    changed.include(legacy_changed);
    changed.unread += usize::from(legacy_file == LegacyFile::Unsafe);
    Ok(changed)
}

fn uninstall_claude(home: &Path, exe: &Path, commands: &[String]) -> Result<UninstallCounts> {
    let settings = home.join(".claude/settings.json");
    let mcp = home.join(".claude.json");
    let mut config = read_optional_with(&mcp, read_json)?;
    let mut hooks = read_optional_with(&settings, read_json)?;
    if let Some(config) = config.as_mut() {
        config
            .as_object_mut()
            .context("MCP configuration must be an object")?;
    }
    let mut counts = UninstallCounts::default();
    if let Some(servers) = config
        .as_mut()
        .and_then(|config| config.get_mut("mcpServers"))
    {
        let servers = servers
            .as_object_mut()
            .context("MCP servers must be an object")?;
        for server in servers.values() {
            server.as_object().context("MCP server must be an object")?;
        }
        let verdict = servers.get("gently").map(|server| {
            let args = server["args"]
                .as_array()
                .and_then(|args| args.iter().map(Value::as_str).collect());
            classify_server(server["command"].as_str(), args, exe)
        });
        if verdict == Some(Ownership::Managed) {
            servers.remove("gently");
        }
        counts.include(UninstallCounts::server(verdict));
    }
    let hooks_changed = hooks
        .as_mut()
        .map(|config| remove_json_hooks(config, commands))
        .transpose()?
        .unwrap_or_default();
    if hooks_changed.changed() {
        write_json(&settings, hooks.as_ref().unwrap())?;
    }
    if counts.mcp > 0 {
        write_json(&mcp, config.as_ref().unwrap())?;
    }
    counts.include(hooks_changed);
    Ok(counts)
}

fn remove_codex_registrations(
    doc: &mut DocumentMut,
    exe: &Path,
    commands: &[String],
) -> Result<UninstallCounts> {
    let mut counts = UninstallCounts::default();
    if doc.contains_key("hooks") {
        let hooks = require_root_table(doc, "hooks")?;
        let event_names: Vec<String> = hooks.iter().map(|(name, _)| name.to_string()).collect();
        for event_name in event_names {
            let groups = require_table_groups(hooks, &event_name, "hook groups")?;
            // Retain empty user groups; remove only groups emptied by us.
            let mut emptied = Vec::new();
            for (index, group) in groups.iter_mut().enumerate() {
                if group.contains_key("hooks") {
                    let handlers = require_table_groups(group, "hooks", "hook handlers")?;
                    let found = UninstallCounts::handlers(
                        handlers
                            .iter()
                            .map(|handler| classify(toml_handler(handler), commands)),
                    );
                    handlers.retain(|handler| {
                        classify(toml_handler(handler), commands) != Ownership::Managed
                    });
                    if found.hooks > 0 && handlers.is_empty() && group.len() == 1 {
                        emptied.push(index);
                    }
                    counts.include(found);
                }
            }
            for index in emptied.into_iter().rev() {
                groups.remove(index);
            }
        }
    }
    if doc.contains_key("mcp_servers") {
        let servers = require_root_table(doc, "mcp_servers")?;
        for (_, server) in servers.iter() {
            server
                .as_table_like()
                .context("MCP server must be a table")?;
        }
        let verdict = servers.get("gently").map(|server| {
            let args = server
                .get("args")
                .and_then(Item::as_array)
                .and_then(|args| {
                    args.iter()
                        .map(toml_edit::Value::as_str)
                        .collect::<Option<Vec<_>>>()
                });
            classify_server(server.get("command").and_then(Item::as_str), args, exe)
        });
        if verdict == Some(Ownership::Managed) {
            servers.remove("gently");
        }
        counts.include(UninstallCounts::server(verdict));
    }
    Ok(counts)
}

fn remove_json_hooks(config: &mut Value, commands: &[String]) -> Result<UninstallCounts> {
    config
        .as_object_mut()
        .context("hook configuration must be an object")?;
    let mut counts = UninstallCounts::default();
    if let Some(hooks) = config.get_mut("hooks") {
        for groups in hooks
            .as_object_mut()
            .context("hooks must be an object")?
            .values_mut()
        {
            let groups = groups
                .as_array_mut()
                .context("hook groups must be an array")?;
            let mut emptied = Vec::new();
            for (index, group) in groups.iter_mut().enumerate() {
                group
                    .as_object_mut()
                    .context("hook group must be an object")?;
                if let Some(handlers) = group.get_mut("hooks") {
                    let handlers = handlers
                        .as_array_mut()
                        .context("hook handlers must be an array")?;
                    for handler in handlers.iter() {
                        handler
                            .as_object()
                            .context("hook handler must be an object")?;
                    }
                    let found = UninstallCounts::handlers(
                        handlers
                            .iter()
                            .map(|handler| classify(json_handler(handler), commands)),
                    );
                    handlers.retain(|handler| {
                        classify(json_handler(handler), commands) != Ownership::Managed
                    });
                    if found.hooks > 0
                        && handlers.is_empty()
                        && group.as_object().is_some_and(|group| group.len() == 1)
                    {
                        emptied.push(index);
                    }
                    counts.include(found);
                }
            }
            for index in emptied.into_iter().rev() {
                groups.remove(index);
            }
        }
    }
    Ok(counts)
}

/// Write a config template if none exists. Never overwrites an existing config.
fn scaffold_config(cfg: &Config) -> Result<()> {
    let path = cfg.state_dir.join("config.toml");
    if path.exists() {
        return Ok(());
    }
    // Fully-documented template. Required keys at top; tunables (commented) show
    // their built-in defaults so the file is self-explanatory. A minimal config
    // is a collector_url with GENTLY_TOKEN inherited at runtime.
    let template = "# gently configuration\n\
        #\n\
        # Collector for export and queries; override with GENTLY_COLLECTOR_URL.\n\
        # Start the local collector before exporting or querying.\n\
        collector_url = \"http://127.0.0.1:8787\"\n\
        # Inherit GENTLY_TOKEN from your secret launcher. Keep tokens out of this file.\n\
        \n\
        # OPTIONAL tunables (shown with their defaults; uncomment to change):\n\
        #\n\
        # prefer_quic = true          # prefer HTTP/3 (QUIC) for export, fall back to HTTP/2\n\
        # export_batch = 512          # OTLP envelope rows per export request\n\
        # export_timeout_secs = 15    # per-request export timeout\n\
        # query_timeout_secs = 30     # per-request query / MCP timeout\n\
        # stale_export_warning_hours = 6  # warn at SessionStart after this many stalled hours; 0 disables\n\
        # tenant_id = \"personal\"      # must match the collector principal\n\
        # device_id = \"local\"         # distinct capture host within the tenant\n\
        # capture_raw_values = false  # retain encrypted raw values using public reader policy\n\
        # capture_usage = false       # read Claude/Antigravity transcripts for token usage; init sets true\n\
        # sync_raw_values = false     # upload opaque ciphertext to the collector\n\
        # resolve_raw_values = false  # decrypt for CLI/MCP on an enrolled reader\n\
        # raw_manifest = \"/path/to/signed-manifest.json\"\n\
        # raw_trust = \"/path/to/trust.json\"\n\
        # raw_identity = \"/path/to/reader.age\"\n";
    write_private_file(&path, template).with_context(|| format!("writing {}", path.display()))?;
    Ok(())
}

fn stage_claude_hooks(path: &Path, exe: &Path) -> Result<(Value, usize)> {
    let mut settings = read_json(path)?;
    let command = format!("{} hook", shell_quote(exe));

    let hooks = settings
        .as_object_mut()
        .context("settings.json is not an object")?
        .entry("hooks")
        .or_insert_with(|| json!({}));
    let hooks = hooks.as_object_mut().context("hooks is not an object")?;

    let mut added = 0;
    for event in MODELED_EVENTS {
        let arr = hooks.entry(*event).or_insert_with(|| json!([]));
        let arr = arr.as_array_mut().context("hook event is not an array")?;
        let legacy = format!("{} hook", legacy_shell_quote(exe));
        for group in arr.iter_mut() {
            if let Some(handlers) = group.get_mut("hooks").and_then(Value::as_array_mut) {
                for handler in handlers {
                    if is_legacy_upgradeable(json_handler(handler), &legacy, false) {
                        handler["command"] = json!(command);
                    }
                }
            }
        }
        if hooks_contains_command(arr, &command, Some(&legacy), false) {
            continue;
        }
        arr.push(json!({"hooks": [{"type": "command", "command": command}]}));
        added += 1;
    }

    Ok((settings, added))
}

fn stage_claude_mcp(path: &Path, exe: &Path, resolve_raw_values: bool) -> Result<Value> {
    let mut config = read_json(path)?;
    let servers = config
        .as_object_mut()
        .context(".claude.json is not an object")?
        .entry("mcpServers")
        .or_insert_with(|| json!({}));
    let servers = servers
        .as_object_mut()
        .context("mcpServers is not an object")?;
    let server = servers.entry("gently").or_insert_with(|| json!({}));
    let server = server
        .as_object_mut()
        .context("gently MCP server is not an object")?;
    server.insert("type".into(), json!("stdio"));
    server.insert("command".into(), json!(exe.to_string_lossy()));
    server.insert("args".into(), json!(["mcp"]));
    if resolve_raw_values {
        let env = server.entry("env").or_insert_with(|| json!({}));
        let env = env
            .as_object_mut()
            .context("gently MCP env is not an object")?;
        env.insert("GENTLY_RESOLVE_RAW_VALUES".into(), json!("1"));
    } else if let Some(env) = server.get_mut("env") {
        let env = env
            .as_object_mut()
            .context("gently MCP env is not an object")?;
        env.remove("GENTLY_RESOLVE_RAW_VALUES");
        if env.is_empty() {
            server.remove("env");
        }
    }
    Ok(config)
}

/// Keep managed hook groups and preferences intact. Exact commands match.
fn hooks_contains_command(
    arr: &mut [Value],
    command: &str,
    legacy: Option<&str>,
    allow_omitted_type: bool,
) -> bool {
    let mut found = false;
    for entry in arr {
        if let Some(inner) = entry.get_mut("hooks").and_then(Value::as_array_mut) {
            for handler in inner {
                let fields = json_handler(handler);
                if is_exact_command_present(fields, command, legacy, allow_omitted_type) {
                    if allow_omitted_type && !fields.platform_override && fields.kind.is_none() {
                        handler["type"] = json!("command");
                    }
                    found = true;
                }
            }
        }
    }
    found
}

fn read_json(path: &Path) -> Result<Value> {
    use std::io::Read;
    match std::fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(json!({})),
        Err(_) => anyhow::bail!(
            "cannot read harness JSON configuration at {}",
            path.display()
        ),
        Ok(_) => {}
    }
    let mut file = crate::local_raw::open_regular_owned_file(path).with_context(|| {
        format!(
            "cannot read harness JSON configuration at {}",
            path.display()
        )
    })?;
    let mut s = String::new();
    file.read_to_string(&mut s).with_context(|| {
        format!(
            "cannot read harness JSON configuration at {}",
            path.display()
        )
    })?;
    if s.trim().is_empty() {
        Ok(json!({}))
    } else {
        crate::json_fidelity::parse(&s).with_context(|| format!("parsing {}", path.display()))
    }
}

fn write_json(path: &Path, value: &Value) -> Result<()> {
    if let Some(parent) = path.parent() {
        // The home directory is not a harness-owned state directory.
        if parent
            .file_name()
            .is_some_and(|name| name == ".claude" || name == ".codex")
        {
            ensure_private_dir(parent)?;
        } else if parent.file_name().is_some_and(|name| name == "config")
            && parent
                .parent()
                .and_then(Path::file_name)
                .is_some_and(|name| name == ".gemini")
        {
            ensure_private_dir(parent.parent().unwrap())?;
            ensure_private_dir(parent)?;
        }
    }
    let body = serde_json::to_string_pretty(value)?;
    refuse_symlink_target(path)?;
    // write_private_file uses an exclusive randomly named temp sibling and atomic rename.
    write_private_file(path, &body).with_context(|| format!("writing {}", path.display()))?;
    Ok(())
}

/// POSIX single quoting keeps whitespace, quotes, expansion and substitutions
/// literal. An embedded apostrophe closes the quoted word, adds one escaped
/// apostrophe, then opens it again.
fn shell_quote(p: &Path) -> String {
    format!("'{}'", p.to_string_lossy().replace('\'', "'\"'\"'"))
}

/// Supported Codex events, checked through 0.172.0. No tool matcher limits
/// collection. The PermissionRequest marker emits no verdict and leaves
/// approval flow intact. PreModelRequest is not registered: PostModelRequest
/// carries everything Gently records for a response.
const CODEX_MODELED_EVENTS: &[&str] = &[
    "PostModelRequest",
    "SessionStart",
    "SessionEnd",
    "UserPromptSubmit",
    "Stop",
    "Interrupt",
    "PreToolUse",
    "PostToolUse",
    "SubagentStart",
    "SubagentStop",
    "PermissionRequest",
    "PreCompact",
    "PostCompact",
];

pub fn run_codex(resolve_raw_values: bool) -> Result<()> {
    let cfg = Config::load()?;
    cfg.ensure_state_dir()?;
    let home = dirs::home_dir().context("cannot determine home directory")?;
    let exe = std::env::current_exe().context("cannot resolve current executable")?;

    scaffold_config(&cfg)?;

    // Codex merges JSON and inline TOML hooks. Previous installations could
    // leave default-Claude handlers in hooks.json, duplicating and mislabeling
    // capture alongside the current explicit-Codex handlers. Validate the old
    // source before writing, then install the replacement before removing ours.
    let json_path = home.join(".codex").join("hooks.json");
    let path = home.join(".codex").join("config.toml");
    let mut doc = read_toml_doc(&path)?;
    let command = format!("{} hook --harness codex", shell_quote(&exe));
    let legacy_command = format!("{} hook --harness codex", legacy_shell_quote(&exe));
    let added = merge_codex_hooks_with_legacy(&mut doc, &command, Some(&legacy_command))?;
    ensure_codex_mcp(&mut doc, &exe.to_string_lossy(), resolve_raw_values)?;
    ensure_features_hooks(&mut doc)?;
    let migrated = migrate_codex_json_hooks(&json_path, &exe, &doc)?;
    write_toml_doc(&path, &doc)?;
    if let Some((json, removed)) = migrated {
        write_json(&json_path, &json)?;
        eprintln!(
            "gently: migrated {removed} legacy Gently JSON hook handler(s) to inline Codex hooks"
        );
    }

    eprintln!(
        "gently: installed {added} Codex hook event(s) into {}",
        path.display()
    );
    eprintln!(
        "gently: registered MCP server 'gently' in {}",
        path.display()
    );
    eprintln!("gently: ACTION REQUIRED - run `/hooks` inside Codex and TRUST the gently entries;");
    eprintln!("gently:   non-managed command hooks do not fire until trusted, and ensure [features] hooks = true.");
    eprintln!(
        "gently: config at {}",
        cfg.state_dir.join("config.toml").display()
    );
    eprintln!("gently: set collector_url there or GENTLY_COLLECTOR_URL, and inherit GENTLY_TOKEN from your secret launcher, then restart Codex");
    Ok(())
}

/// Remove only exact commands previously emitted for this executable, and only
/// events supplied by the canonical TOML registration. Custom wrappers, other
/// handlers, group metadata and unknown events remain user-owned.
fn legacy_shell_quote(p: &Path) -> String {
    let s = p.to_string_lossy();
    if s.contains(' ') {
        format!("\"{s}\"")
    } else {
        s.into_owned()
    }
}

/// The optional legacy Codex hooks.json, judged by metadata alone so an
/// unsafe file is never opened.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LegacyFile {
    Absent,
    Regular,
    /// Linked, not a regular file, or owned by someone else.
    Unsafe,
}

fn legacy_codex_file(path: &Path) -> Result<LegacyFile> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(LegacyFile::Absent)
        }
        Err(_) => anyhow::bail!("cannot inspect legacy Codex hooks.json for optional operation"),
    };
    #[cfg(unix)]
    let unsafe_owner_or_links = {
        use std::os::unix::fs::MetadataExt;
        metadata.uid() != unsafe { libc::geteuid() } || metadata.nlink() != 1
    };
    #[cfg(not(unix))]
    let unsafe_owner_or_links = false;
    match metadata.file_type().is_file() && !unsafe_owner_or_links {
        true => Ok(LegacyFile::Regular),
        false => Ok(LegacyFile::Unsafe),
    }
}

fn migrate_codex_json_hooks(
    path: &Path,
    exe: &Path,
    doc: &DocumentMut,
) -> Result<Option<(Value, usize)>> {
    use std::io::Read;
    match legacy_codex_file(path)? {
        LegacyFile::Absent => return Ok(None),
        LegacyFile::Unsafe => {
            eprintln!("gently: skipped legacy Codex hooks.json migration: path is linked, not regular, or not owned by this user; review duplicate Gently handlers manually");
            return Ok(None);
        }
        LegacyFile::Regular => (),
    }
    let mut file = match crate::local_raw::open_regular_owned_file(path) {
        Ok(file) => file,
        Err(err) => {
            if err
                .downcast_ref::<std::io::Error>()
                .is_some_and(|io_err| io_err.kind() == std::io::ErrorKind::NotFound)
            {
                return Ok(None);
            }
            return Err(err).with_context(|| format!("reading {}", path.display()));
        }
    };
    let mut text = String::new();
    file.read_to_string(&mut text)
        .with_context(|| format!("reading {}", path.display()))?;
    if text.trim().is_empty() {
        return Ok(None);
    }
    let mut json: Value = crate::json_fidelity::parse(&text)
        .with_context(|| format!("parsing {}", path.display()))?;
    let commands = managed_commands(exe);
    let Some(hooks) = json.get_mut("hooks").and_then(Value::as_object_mut) else {
        return Ok(None);
    };
    let mut removed = 0;
    for event in CODEX_MODELED_EVENTS {
        let Some(groups) = hooks.get_mut(*event).and_then(Value::as_array_mut) else {
            continue;
        };
        groups.retain_mut(|group| {
            if !codex_inline_covers(doc, event, group, &commands) {
                return true;
            }
            let Some(handlers) = group.get_mut("hooks").and_then(Value::as_array_mut) else {
                return true;
            };
            let before = handlers.len();
            handlers
                .retain(|handler| classify(json_handler(handler), &commands) != Ownership::Managed);
            removed += before - handlers.len();
            before == handlers.len() || !handlers.is_empty()
        });
    }
    Ok((removed > 0).then_some((json, removed)))
}

/// Match only proven coverage: an unfiltered command registration or the exact
/// same matcher. Regex inclusion cannot be inferred safely from different text.
fn codex_inline_covers(doc: &DocumentMut, event: &str, json: &Value, commands: &[String]) -> bool {
    if json.get("matcher").is_some_and(|value| !value.is_string()) {
        return false;
    }
    let requested = json.get("matcher").and_then(Value::as_str);
    let Some(groups) = doc
        .get("hooks")
        .and_then(|hooks| hooks.get(event))
        .and_then(Item::as_array_of_tables)
    else {
        return false;
    };
    groups.iter().any(|group| {
        if group
            .get("matcher")
            .is_some_and(|value| value.as_str().is_none())
        {
            return false;
        }
        let matcher = group.get("matcher").and_then(Item::as_str);
        let covers = matches!(matcher, None | Some("") | Some("*")) || matcher == requested;
        covers
            && group
                .get("hooks")
                .and_then(Item::as_array_of_tables)
                .is_some_and(|handlers| {
                    handlers.iter().map(toml_handler).any(|handler| {
                        classify(handler, commands) == Ownership::Managed
                            && handler
                                .command
                                .is_some_and(|command| command.ends_with(" hook --harness codex"))
                    })
                })
    })
}

/// Add a `[[hooks.<Event>]]`/`[[hooks.<Event>.hooks]]` command handler for each
/// modeled Codex event, skipping any event group that already runs our command.
/// Returns the number of events newly added.
#[cfg(test)]
fn merge_codex_hooks(doc: &mut DocumentMut, command: &str) -> Result<usize> {
    merge_codex_hooks_with_legacy(doc, command, None)
}

fn merge_codex_hooks_with_legacy(
    doc: &mut DocumentMut,
    command: &str,
    legacy: Option<&str>,
) -> Result<usize> {
    let mut added = 0;
    for event in CODEX_MODELED_EVENTS {
        if add_codex_hook_group(doc, event, command, legacy)? {
            added += 1;
        }
    }
    Ok(added)
}

/// TOML permits both inline and section tables. Normalize only the structures
/// that need appended hook arrays, and reject scalars before writing any file.
fn require_table<'a>(item: &'a mut Item, name: &str) -> Result<&'a mut Table> {
    if item.is_inline_table() {
        let decor = item.as_value().map(|value| value.decor().clone());
        *item = Item::Table(
            std::mem::take(item)
                .into_table()
                .map_err(|_| anyhow::anyhow!("{name} must be a table"))?,
        );
        if let Some(decor) = decor {
            *item.as_table_mut().unwrap().decor_mut() = decor;
        }
    }
    item.as_table_mut()
        .with_context(|| format!("{name} must be a table"))
}

fn require_root_table<'a>(doc: &'a mut DocumentMut, name: &str) -> Result<&'a mut Table> {
    let missing = !doc.contains_key(name);
    let inline = doc.get(name).is_some_and(Item::is_inline_table);
    let key_prefix = doc
        .get(name)
        .filter(|item| item.is_inline_table())
        .and_then(|_| doc.as_table().key(name))
        .and_then(|key| key.leaf_decor().prefix())
        .cloned();
    if inline {
        if let Some(mut key) = doc.as_table_mut().key_mut(name) {
            // The old assignment-key prefix belongs before the new section,
            // not inside `[section]` when the same key is rendered again.
            key.leaf_decor_mut().clear();
        }
    }
    let table = require_table(
        doc.entry(name).or_insert_with(|| Item::Table(Table::new())),
        name,
    )?;
    if missing {
        table.set_implicit(true);
    }
    if let Some(prefix) = key_prefix {
        table.decor_mut().set_prefix(prefix);
    }
    Ok(table)
}

fn require_table_groups<'a>(
    parent: &'a mut Table,
    key_name: &str,
    name: &str,
) -> Result<&'a mut ArrayOfTables> {
    let key_prefix = parent
        .get(key_name)
        .filter(|item| item.is_array())
        .and_then(|_| parent.key(key_name))
        .and_then(|key| key.leaf_decor().prefix())
        .cloned();
    if key_prefix.is_some() {
        if let Some(mut key) = parent.key_mut(key_name) {
            key.leaf_decor_mut().clear();
        }
    }
    let item = parent
        .entry(key_name)
        .or_insert_with(|| Item::ArrayOfTables(ArrayOfTables::new()));
    if item.as_array().is_some_and(|array| array.is_empty()) {
        *item = Item::ArrayOfTables(ArrayOfTables::new());
    } else if item.is_array() {
        let previous = std::mem::take(item);
        match previous.into_array_of_tables() {
            Ok(groups) => *item = Item::ArrayOfTables(groups),
            Err(previous) => {
                *item = previous;
                anyhow::bail!("{name} must be an array of tables");
            }
        }
    }
    let groups = item
        .as_array_of_tables_mut()
        .with_context(|| format!("{name} must be an array of tables"))?;
    if let Some(prefix) = key_prefix {
        if let Some(first) = groups.get_mut(0) {
            first.decor_mut().set_prefix(prefix);
        }
    }
    Ok(groups)
}

/// Events registered as asynchronous observers: Codex runs them on its hook
/// executor instead of holding up the model request they describe.
const CODEX_OBSERVER_EVENTS: &[&str] = &["PostModelRequest"];

/// Append one command-handler group under `hooks.<event>`. No `matcher` is set,
/// so tool events match every tool. Idempotent: returns false if a group already
/// points at `command`.
fn add_codex_hook_group(
    doc: &mut DocumentMut,
    event: &str,
    command: &str,
    legacy: Option<&str>,
) -> Result<bool> {
    let hooks = require_root_table(doc, "hooks")?;
    let groups = require_table_groups(hooks, event, &format!("hooks.{event}"))?;

    let mut found = false;
    for group in groups.iter_mut() {
        found |= group_has_command(group, command, event, legacy)?;
    }
    if found {
        return Ok(false);
    }

    let mut handler = Table::new();
    handler["type"] = value("command");
    handler["command"] = value(command);
    if CODEX_OBSERVER_EVENTS.contains(&event) {
        handler["async"] = value(true);
    }
    let mut inner = ArrayOfTables::new();
    inner.push(handler);

    let mut group = Table::new();
    group.insert("hooks", Item::ArrayOfTables(inner));
    groups.push(group);
    Ok(true)
}

/// Match managed handlers while preserving their matcher and options.
fn group_has_command(
    group: &mut Table,
    command: &str,
    event: &str,
    legacy: Option<&str>,
) -> Result<bool> {
    if !group.contains_key("hooks") {
        return Ok(false);
    }
    let inner = require_table_groups(group, "hooks", &format!("hooks.{event}.hooks"))?;
    let mut found = false;
    for handler in inner.iter_mut() {
        let fields = toml_handler(handler);
        if is_exact_command_present(fields, command, legacy, false) {
            if !fields.platform_override && fields.command != Some(command) {
                handler["command"] = value(command);
            }
            found = true;
        }
    }
    Ok(found)
}

/// Update owned executable/args/raw-resolution fields in `[mcp_servers.gently]`,
/// keeping the user's other MCP preferences and environment entries.
fn ensure_codex_mcp(doc: &mut DocumentMut, exe: &str, resolve_raw_values: bool) -> Result<()> {
    let servers = require_root_table(doc, "mcp_servers")?;
    let server_item = servers
        .entry("gently")
        .or_insert_with(|| Item::Table(Table::new()));
    let is_inline = server_item.is_inline_table();
    let server = server_item
        .as_table_like_mut()
        .context("mcp_servers.gently must be a table")?;
    server.insert("command", value(exe));
    let mut args = Array::new();
    args.push("mcp");
    server.insert("args", value(args));
    if resolve_raw_values {
        let env = server
            .entry("env")
            .or_insert_with(|| {
                if is_inline {
                    Item::Value(toml_edit::Value::InlineTable(Default::default()))
                } else {
                    Item::Table(Table::new())
                }
            })
            .as_table_like_mut()
            .context("mcp_servers.gently.env must be a table")?;
        env.insert("GENTLY_RESOLVE_RAW_VALUES", value("1"));
    } else if let Some(env) = server.get_mut("env") {
        let env = env
            .as_table_like_mut()
            .context("mcp_servers.gently.env must be a table")?;
        env.remove("GENTLY_RESOLVE_RAW_VALUES");
        if env.is_empty() {
            server.remove("env");
        }
    }
    Ok(())
}

/// Ensure `[features] hooks = true` without disturbing other feature flags.
fn ensure_features_hooks(doc: &mut DocumentMut) -> Result<()> {
    let features = doc
        .entry("features")
        .or_insert_with(|| Item::Table(Table::new()))
        .as_table_like_mut()
        .context("features must be a table")?;
    features.insert("hooks", value(true));
    Ok(())
}

/// Read a TOML document for in-place editing, or start a fresh one if absent.
fn read_toml_doc(path: &Path) -> Result<DocumentMut> {
    use std::io::Read;
    match std::fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(DocumentMut::new()),
        Err(_) => anyhow::bail!("cannot read Codex configuration at {}", path.display()),
        Ok(_) => {}
    }
    let mut file = crate::local_raw::open_regular_owned_file(path)
        .with_context(|| format!("cannot read Codex configuration at {}", path.display()))?;
    let mut s = String::new();
    file.read_to_string(&mut s)
        .with_context(|| format!("cannot read Codex configuration at {}", path.display()))?;
    if s.trim().is_empty() {
        Ok(DocumentMut::new())
    } else {
        s.parse::<DocumentMut>().map_err(|_| {
            anyhow::anyhow!(
                "invalid Codex configuration TOML at {}; inspect the file before retrying init",
                path.display()
            )
        })
    }
}

/// Atomically write a TOML document (temp sibling + rename), preserving format.
fn write_toml_doc(path: &Path, doc: &DocumentMut) -> Result<()> {
    if let Some(parent) = path.parent() {
        // The home directory is not a harness-owned state directory.
        if parent
            .file_name()
            .is_some_and(|name| name == ".claude" || name == ".codex")
        {
            ensure_private_dir(parent)?;
        }
    }
    refuse_symlink_target(path)?;
    let rendered = doc.to_string();
    rendered
        .parse::<DocumentMut>()
        .context("refusing to write invalid Codex configuration TOML")?;
    write_private_file(path, rendered).with_context(|| format!("writing {}", path.display()))?;
    Ok(())
}

/// Antigravity non-tool events use flat handler arrays directly under the event key.
const ANTIGRAVITY_FLAT_EVENTS: &[&str] =
    &["SessionStart", "PreInvocation", "PostInvocation", "Stop"];

/// Antigravity tool events use matcher-grouped `{matcher, hooks}` arrays.
const ANTIGRAVITY_TOOL_EVENTS: &[&str] = &["PreToolUse", "PostToolUse"];

pub fn run_antigravity(resolve_raw_values: bool) -> Result<()> {
    let cfg = Config::load()?;
    cfg.ensure_state_dir()?;
    let home = dirs::home_dir().context("cannot determine home directory")?;
    let exe = std::env::current_exe().context("cannot resolve current executable")?;

    scaffold_config(&cfg)?;
    let hooks_path = home.join(".gemini").join("config").join("hooks.json");
    let mcp_path = home.join(".gemini").join("config").join("mcp_config.json");
    let cfg_path = cfg.state_dir.join("config.toml");
    // Stage and validate all three files before publishing any edit.
    let (hooks_config, added_hooks) = stage_antigravity_hooks(&hooks_path, &exe)?;
    let mcp_config = stage_antigravity_mcp(&mcp_path, &exe, resolve_raw_values)?;
    let (usage_doc, usage) = stage_usage_capture(&cfg_path)?;
    write_json(&hooks_path, &hooks_config)?;
    write_json(&mcp_path, &mcp_config)?;
    if let Some(doc) = usage_doc {
        write_toml_doc(&cfg_path, &doc)?;
    }

    eprintln!("gently: installed {added_hooks} Antigravity hook event(s) into ~/.gemini/config/hooks.json");
    eprintln!("gently: registered MCP server 'gently' in ~/.gemini/config/mcp_config.json");
    eprintln!("{}", usage.message("Antigravity"));
    eprintln!("gently: config at {}", cfg_path.display());
    eprintln!("gently: set collector_url there or GENTLY_COLLECTOR_URL, and inherit GENTLY_TOKEN from your secret launcher, then restart Antigravity");
    Ok(())
}

#[cfg(test)]
fn install_antigravity_hooks(home: &Path, exe: &Path) -> Result<usize> {
    let path = home.join(".gemini").join("config").join("hooks.json");
    let (config, added) = stage_antigravity_hooks(&path, exe)?;
    write_json(&path, &config)?;
    Ok(added)
}

#[cfg(test)]
fn install_antigravity_mcp(home: &Path, exe: &Path, resolve_raw_values: bool) -> Result<()> {
    let path = home.join(".gemini").join("config").join("mcp_config.json");
    let config = stage_antigravity_mcp(&path, exe, resolve_raw_values)?;
    write_json(&path, &config)
}

fn stage_antigravity_hooks(path: &Path, exe: &Path) -> Result<(Value, usize)> {
    let mut config = read_json(path)?;
    let command = format!("{} hook --harness antigravity", shell_quote(exe));
    let legacy = format!("{} hook --harness antigravity", legacy_shell_quote(exe));

    let root = config
        .as_object_mut()
        .context("Antigravity hooks.json is not an object")?;
    let gently = root
        .entry("gently")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .context("Antigravity 'gently' hook entry is not an object")?;

    let mut added = 0;
    for event in ANTIGRAVITY_FLAT_EVENTS {
        let arr = gently
            .entry(*event)
            .or_insert_with(|| json!([]))
            .as_array_mut()
            .with_context(|| format!("Antigravity hook event {event} is not an array"))?;
        let mut found = false;
        for handler in arr.iter_mut() {
            // `type` is optional in Antigravity hooks.json and defaults to "command".
            let fields = json_handler(handler);
            if is_exact_command_present(fields, &command, Some(&legacy), true) {
                let upgrade_type = !fields.platform_override && fields.kind.is_none();
                let upgrade_cmd =
                    !fields.platform_override && fields.command != Some(command.as_str());
                if upgrade_type {
                    handler["type"] = json!("command");
                }
                if upgrade_cmd {
                    handler["command"] = json!(command);
                }
                found = true;
            }
        }
        if !found {
            arr.push(json!({"type": "command", "command": command}));
            added += 1;
        }
    }

    for event in ANTIGRAVITY_TOOL_EVENTS {
        let arr = gently
            .entry(*event)
            .or_insert_with(|| json!([]))
            .as_array_mut()
            .with_context(|| format!("Antigravity hook event {event} is not an array"))?;
        for group in arr.iter_mut() {
            if let Some(handlers) = group.get_mut("hooks").and_then(Value::as_array_mut) {
                for handler in handlers {
                    if is_legacy_upgradeable(json_handler(handler), &legacy, true) {
                        handler["type"] = json!("command");
                        handler["command"] = json!(command);
                    }
                }
            }
        }
        if hooks_contains_command(arr, &command, Some(&legacy), true) {
            continue;
        }
        arr.push(json!({
            "matcher": "*",
            "hooks": [{"type": "command", "command": command}]
        }));
        added += 1;
    }

    Ok((config, added))
}

fn stage_antigravity_mcp(path: &Path, exe: &Path, resolve_raw_values: bool) -> Result<Value> {
    let mut config = read_json(path)?;
    let servers = config
        .as_object_mut()
        .context("mcp_config.json is not an object")?
        .entry("mcpServers")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .context("mcpServers is not an object")?;
    let server = servers
        .entry("gently")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .context("gently MCP server is not an object")?;
    server.insert("command".into(), json!(exe.to_string_lossy()));
    server.insert("args".into(), json!(["mcp"]));
    if resolve_raw_values {
        let env = server
            .entry("env")
            .or_insert_with(|| json!({}))
            .as_object_mut()
            .context("gently MCP env is not an object")?;
        env.insert("GENTLY_RESOLVE_RAW_VALUES".into(), json!("1"));
    } else if let Some(env) = server.get_mut("env") {
        let env = env
            .as_object_mut()
            .context("gently MCP env is not an object")?;
        env.remove("GENTLY_RESOLVE_RAW_VALUES");
        if env.is_empty() {
            server.remove("env");
        }
    }
    Ok(config)
}

fn uninstall_antigravity(home: &Path, exe: &Path, commands: &[String]) -> Result<UninstallCounts> {
    let hooks_path = home.join(".gemini").join("config").join("hooks.json");
    let mcp_path = home.join(".gemini").join("config").join("mcp_config.json");
    // Stage and validate both files before publishing any edit.
    let mut mcp_config = read_optional_with(&mcp_path, read_json)?;
    let mut hooks_config = read_optional_with(&hooks_path, read_json)?;
    if let Some(config) = mcp_config.as_mut() {
        config
            .as_object_mut()
            .context("MCP configuration must be an object")?;
    }
    let mut counts = UninstallCounts::default();
    if let Some(servers) = mcp_config
        .as_mut()
        .and_then(|config| config.get_mut("mcpServers"))
    {
        let servers = servers
            .as_object_mut()
            .context("MCP servers must be an object")?;
        for server in servers.values() {
            server.as_object().context("MCP server must be an object")?;
        }
        let verdict = servers.get("gently").map(|server| {
            let args = server["args"]
                .as_array()
                .and_then(|args| args.iter().map(Value::as_str).collect());
            classify_server(server["command"].as_str(), args, exe)
        });
        if verdict == Some(Ownership::Managed) {
            servers.remove("gently");
        }
        counts.include(UninstallCounts::server(verdict));
    }
    let hooks_changed = hooks_config
        .as_mut()
        .map(|config| remove_antigravity_hooks(config, commands))
        .transpose()?
        .unwrap_or_default();
    if hooks_changed.changed() {
        write_json(&hooks_path, hooks_config.as_ref().unwrap())?;
    }
    if counts.mcp > 0 {
        write_json(&mcp_path, mcp_config.as_ref().unwrap())?;
    }
    counts.include(hooks_changed);
    Ok(counts)
}

fn remove_antigravity_hooks(config: &mut Value, commands: &[String]) -> Result<UninstallCounts> {
    let root = config
        .as_object_mut()
        .context("Antigravity hooks.json must be an object")?;
    let mut counts = UninstallCounts::default();
    let mut remove_gently_entry = false;

    for (hook_name, spec) in root.iter_mut() {
        let spec = spec
            .as_object_mut()
            .context("Antigravity named hook must be an object")?;
        let mut removed_in_hook = 0usize;
        let mut emptied_events = Vec::new();

        for (event_name, value) in spec.iter_mut() {
            let is_known_event = ANTIGRAVITY_FLAT_EVENTS.contains(&event_name.as_str())
                || ANTIGRAVITY_TOOL_EVENTS.contains(&event_name.as_str());
            if !is_known_event && !value.is_array() {
                // Preserve non-array hook metadata such as `enabled` or user fields.
                continue;
            }
            let arr = value
                .as_array_mut()
                .with_context(|| format!("Antigravity hook event {event_name} must be an array"))?;
            let is_grouped = ANTIGRAVITY_TOOL_EVENTS.contains(&event_name.as_str())
                || arr
                    .iter()
                    .any(|item| item.as_object().is_some_and(|o| o.contains_key("hooks")));
            let mut removed_in_event = 0usize;
            if is_grouped {
                let mut emptied_groups = Vec::new();
                for (index, group) in arr.iter_mut().enumerate() {
                    let obj = group
                        .as_object_mut()
                        .context("Antigravity hook group must be an object")?;
                    if let Some(handlers) = obj.get_mut("hooks") {
                        let handlers = handlers
                            .as_array_mut()
                            .context("Antigravity hook handlers must be an array")?;
                        for handler in handlers.iter() {
                            handler
                                .as_object()
                                .context("Antigravity hook handler must be an object")?;
                        }
                        let found =
                            UninstallCounts::handlers(handlers.iter().map(|handler| {
                                classify_antigravity(json_handler(handler), commands)
                            }));
                        handlers.retain(|handler| {
                            classify_antigravity(json_handler(handler), commands)
                                != Ownership::Managed
                        });
                        let handlers_empty = handlers.is_empty();
                        let group_is_ours = obj.keys().all(|k| {
                            k == "hooks"
                                || (k == "matcher"
                                    && obj
                                        .get("matcher")
                                        .and_then(Value::as_str)
                                        .is_some_and(|m| m == "*" || m.is_empty()))
                        });
                        if found.hooks > 0 && handlers_empty && group_is_ours {
                            emptied_groups.push(index);
                        }
                        removed_in_event += found.hooks;
                        counts.include(found);
                    }
                }
                for index in emptied_groups.into_iter().rev() {
                    arr.remove(index);
                }
            } else {
                for handler in arr.iter() {
                    handler
                        .as_object()
                        .context("Antigravity hook handler must be an object")?;
                }
                let found = UninstallCounts::handlers(
                    arr.iter()
                        .map(|handler| classify_antigravity(json_handler(handler), commands)),
                );
                arr.retain(|handler| {
                    classify_antigravity(json_handler(handler), commands) != Ownership::Managed
                });
                removed_in_event += found.hooks;
                counts.include(found);
            }
            if removed_in_event > 0 && arr.is_empty() {
                emptied_events.push(event_name.clone());
            }
            removed_in_hook += removed_in_event;
        }

        for event_name in emptied_events {
            spec.remove(&event_name);
        }
        if hook_name == "gently" && removed_in_hook > 0 && spec.is_empty() {
            remove_gently_entry = true;
        }
    }

    if remove_gently_entry {
        root.remove("gently");
    }
    Ok(counts)
}

#[cfg(test)]
mod codex_tests {
    use super::*;

    const EXISTING: &str = r#"# my codex config
model = "gpt-test"

[features]
multi_agent = true

[projects."/workspace/demo"]
trust_level = "trusted"
"#;

    #[test]
    fn merge_preserves_existing_keys_comments_and_adds_hooks_and_mcp() {
        let mut doc: toml_edit::DocumentMut = EXISTING.parse().unwrap();
        let added =
            merge_codex_hooks(&mut doc, "/usr/local/bin/gently hook --harness codex").unwrap();
        ensure_codex_mcp(&mut doc, "/usr/local/bin/gently", false).unwrap();
        ensure_features_hooks(&mut doc).unwrap();
        let out = doc.to_string();

        assert!(out.contains("# my codex config"), "comment preserved");
        assert!(out.contains("model = \"gpt-test\""));
        assert!(out.contains("multi_agent = true"));
        assert!(out.contains("[projects.\"/workspace/demo\"]"));
        assert!(out.contains("hooks = true"));
        assert!(out.contains("[[hooks.PreToolUse]]"));
        assert!(out.contains("[[hooks.PreToolUse.hooks]]"));
        assert!(out.contains("type = \"command\""));
        assert!(out.contains("gently hook --harness codex"));
        assert!(out.contains("[mcp_servers.gently]"));
        assert!(out.contains("args = [\"mcp\"]"));
        assert!(!out.contains("GENTLY_RESOLVE_RAW_VALUES"));
        assert_eq!(added, CODEX_MODELED_EVENTS.len());

        let _: toml::Value = toml::from_str(&out).unwrap();
    }

    #[test]
    fn merge_is_idempotent() {
        let mut doc: toml_edit::DocumentMut = EXISTING.parse().unwrap();
        let cmd = "/usr/local/bin/gently hook --harness codex";
        let first = merge_codex_hooks(&mut doc, cmd).unwrap();
        let second = merge_codex_hooks(&mut doc, cmd).unwrap();
        assert_eq!(first, CODEX_MODELED_EVENTS.len());
        assert_eq!(second, 0, "second merge adds nothing");
        let groups = doc["hooks"]["PreToolUse"].as_array_of_tables().unwrap();
        assert_eq!(groups.len(), 1);
    }
}

#[cfg(test)]
mod ownership_tests {
    use super::*;

    fn handler<'a>(kind: &'a str, command: &'a str, platform_override: bool) -> HandlerFields<'a> {
        HandlerFields {
            kind: Some(kind),
            command: Some(command),
            platform_override,
        }
    }

    #[test]
    fn classify_separates_exact_lookalike_and_foreign_handlers() {
        let owned = managed_commands(Path::new("/synthetic/bin/gently"));
        let exact = "'/synthetic/bin/gently' hook --harness codex";
        let legacy = "/synthetic/bin/gently hook";
        assert_eq!(
            classify(handler("command", exact, false), &owned),
            Ownership::Managed
        );
        assert_eq!(
            classify(handler("command", legacy, false), &owned),
            Ownership::Managed
        );
        for lookalike in [
            handler("command", exact, true),
            handler("prompt", exact, false),
            handler("command", "'/other/gently' hook", false),
        ] {
            assert_eq!(classify(lookalike, &owned), Ownership::Lookalike);
        }
        assert_eq!(
            classify(handler("command", "user-check", false), &owned),
            Ownership::Foreign
        );
        let exe = Path::new("/synthetic/bin/gently");
        assert_eq!(
            classify_server(Some("/synthetic/bin/gently"), Some(vec!["mcp"]), exe),
            Ownership::Managed
        );
        assert_eq!(
            classify_server(Some("/synthetic/bin/gently"), Some(vec!["mcp", "-v"]), exe),
            Ownership::Lookalike
        );
    }

    #[test]
    fn clean_uninstall_summary_has_no_retention_warnings() {
        let counts = UninstallCounts {
            hooks: 12,
            mcp: 1,
            ..UninstallCounts::default()
        };
        let summary = uninstall_summary(Harness::Codex, &counts).join("\n");
        assert!(summary.contains("removed 12 hook handler(s) and 1 MCP registration(s)."));
        assert!(!summary.contains("possible"));
        assert!(!summary.contains("unread"));
        assert!(!summary.contains("no exact registrations"));
        let unread = UninstallCounts {
            unread: 1,
            ..counts
        };
        let summary = uninstall_summary(Harness::Codex, &unread).join("\n");
        assert!(summary.contains("retained 1 unread legacy hook file(s)"));
        assert!(!summary.contains("duplicate"));
    }

    #[test]
    fn antigravity_install_is_idempotent_preserves_user_hooks_and_uninstalls_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let exe = Path::new("/synthetic/bin/gently");
        let cfg_dir = home.join(".gemini/config");
        std::fs::create_dir_all(&cfg_dir).unwrap();
        std::fs::write(
            cfg_dir.join("hooks.json"),
            json!({
                "lint-checker": {
                    "PostToolUse": [{"matcher": "run_command", "hooks": [{"type": "command", "command": "./lint.sh"}]}]
                },
                "gently": {
                    "enabled": false
                }
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            cfg_dir.join("mcp_config.json"),
            json!({
                "mcpServers": {
                    "other": {"command": "other-mcp", "args": []},
                    "gently": {"command": "old-gently", "args": ["mcp"], "env": {"KEEP": "yes", "GENTLY_RESOLVE_RAW_VALUES": "1"}}
                }
            })
            .to_string(),
        )
        .unwrap();

        let first = install_antigravity_hooks(home, exe).unwrap();
        assert_eq!(first, 6);
        let second = install_antigravity_hooks(home, exe).unwrap();
        assert_eq!(second, 0);
        install_antigravity_mcp(home, exe, false).unwrap();

        let hooks: Value =
            serde_json::from_str(&std::fs::read_to_string(cfg_dir.join("hooks.json")).unwrap())
                .unwrap();
        assert!(hooks["lint-checker"].is_object());
        assert_eq!(hooks["gently"]["enabled"], json!(false));
        assert_eq!(
            hooks["gently"]["SessionStart"][0]["command"],
            json!("'/synthetic/bin/gently' hook --harness antigravity")
        );
        assert_eq!(hooks["gently"]["PreToolUse"][0]["matcher"], json!("*"));
        assert_eq!(
            hooks["gently"]["PreToolUse"][0]["hooks"][0]["command"],
            json!("'/synthetic/bin/gently' hook --harness antigravity")
        );

        let mcp: Value = serde_json::from_str(
            &std::fs::read_to_string(cfg_dir.join("mcp_config.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(mcp["mcpServers"]["other"]["command"], json!("other-mcp"));
        assert_eq!(
            mcp["mcpServers"]["gently"]["command"],
            json!("/synthetic/bin/gently")
        );
        assert!(mcp["mcpServers"]["gently"].get("type").is_none());
        assert_eq!(mcp["mcpServers"]["gently"]["env"]["KEEP"], json!("yes"));
        assert!(mcp["mcpServers"]["gently"]["env"]
            .get("GENTLY_RESOLVE_RAW_VALUES")
            .is_none());

        install_antigravity_mcp(home, exe, true).unwrap();
        let mcp: Value = serde_json::from_str(
            &std::fs::read_to_string(cfg_dir.join("mcp_config.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            mcp["mcpServers"]["gently"]["env"]["GENTLY_RESOLVE_RAW_VALUES"],
            json!("1")
        );

        let commands = managed_commands(exe);
        let counts = uninstall_antigravity(home, exe, &commands).unwrap();
        assert_eq!(counts.hooks, 6);
        assert_eq!(counts.mcp, 1);
        assert_eq!(counts.retained, 0);
        let hooks: Value =
            serde_json::from_str(&std::fs::read_to_string(cfg_dir.join("hooks.json")).unwrap())
                .unwrap();
        assert!(hooks["lint-checker"].is_object());
        // User's explicit `enabled: false` preference kept `gently` non-empty.
        assert_eq!(hooks["gently"], json!({"enabled": false}));
        let mcp: Value = serde_json::from_str(
            &std::fs::read_to_string(cfg_dir.join("mcp_config.json")).unwrap(),
        )
        .unwrap();
        assert!(mcp["mcpServers"].get("gently").is_none());
        assert!(mcp["mcpServers"].get("other").is_some());
    }

    #[test]
    fn antigravity_init_deduplicates_default_type_and_uninstall_preserves_metadata_keys() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let exe = Path::new("/synthetic/bin/gently");
        let cfg_dir = home.join(".gemini/config");
        std::fs::create_dir_all(&cfg_dir).unwrap();
        // Flat handler omitting optional `type` + unrelated named hook with metadata keys.
        std::fs::write(
            cfg_dir.join("hooks.json"),
            json!({
                "gently": {
                    "SessionStart": [{"command": "'/synthetic/bin/gently' hook --harness antigravity"}]
                },
                "team-linter": {
                    "enabled": true,
                    "description": "runs project linter",
                    "PostToolUse": [{"matcher": "edit_file", "hooks": [{"command": "./lint.sh"}]}]
                }
            })
            .to_string(),
        )
        .unwrap();

        let added = install_antigravity_hooks(home, exe).unwrap();
        assert_eq!(
            added, 5,
            "SessionStart with omitted type must not duplicate"
        );
        let hooks: Value =
            serde_json::from_str(&std::fs::read_to_string(cfg_dir.join("hooks.json")).unwrap())
                .unwrap();
        assert_eq!(hooks["gently"]["SessionStart"].as_array().unwrap().len(), 1);
        assert_eq!(hooks["gently"]["SessionStart"][0]["type"], json!("command"));

        let commands = managed_commands(exe);
        let counts = uninstall_antigravity(home, exe, &commands).unwrap();
        assert_eq!(counts.hooks, 6);
        assert_eq!(counts.retained, 0);
        let hooks: Value =
            serde_json::from_str(&std::fs::read_to_string(cfg_dir.join("hooks.json")).unwrap())
                .unwrap();
        assert!(hooks.get("gently").is_none());
        assert_eq!(
            hooks["team-linter"]["description"],
            json!("runs project linter")
        );
    }

    #[test]
    fn init_preserves_lookalikes_across_harnesses_and_noop_uninstall_preserves_modes() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let exe = Path::new("/synthetic/bin/gently");
        let cmd = format!("'{}' hook --harness antigravity", exe.display());
        let legacy = format!("{} hook --harness antigravity", legacy_shell_quote(exe));

        // 1. Antigravity legacy command with commandWindows must not be mutated;
        //    Antigravity `type: "prompt"` with exact command must not suppress managed install.
        let cfg_dir = home.join(".gemini/config");
        std::fs::create_dir_all(&cfg_dir).unwrap();
        let hooks_path = cfg_dir.join("hooks.json");
        std::fs::write(
            &hooks_path,
            json!({
                "gently": {
                    "SessionStart": [{
                        "command": legacy,
                        "commandWindows": "gently.exe hook"
                    }],
                    "PreInvocation": [{
                        "type": "prompt",
                        "command": cmd
                    }]
                }
            })
            .to_string(),
        )
        .unwrap();
        std::fs::set_permissions(&hooks_path, std::fs::Permissions::from_mode(0o644)).unwrap();

        let added = install_antigravity_hooks(home, exe).unwrap();
        assert_eq!(added, 5);
        let hooks: Value =
            serde_json::from_str(&std::fs::read_to_string(&hooks_path).unwrap()).unwrap();
        assert_eq!(hooks["gently"]["SessionStart"].as_array().unwrap().len(), 1);
        assert_eq!(hooks["gently"]["SessionStart"][0]["command"], json!(legacy));
        assert_eq!(
            hooks["gently"]["SessionStart"][0]["commandWindows"],
            json!("gently.exe hook")
        );
        assert_eq!(
            hooks["gently"]["PreInvocation"].as_array().unwrap().len(),
            2
        );
        assert_eq!(hooks["gently"]["PreInvocation"][0]["type"], json!("prompt"));

        // 2. Codex `type = "prompt"` Lookalike is never mutated and never suppresses managed install.
        let codex_dir = home.join(".codex");
        std::fs::create_dir_all(&codex_dir).unwrap();
        let codex_toml = codex_dir.join("config.toml");
        let codex_cmd = format!("'{}' hook --harness codex", exe.display());
        let mut codex_doc: DocumentMut = format!(
            "[[hooks.PreToolUse]]\n[[hooks.PreToolUse.hooks]]\ntype = 'prompt'\ncommand = \"{codex_cmd}\"\n"
        )
        .parse()
        .unwrap();
        let codex_added = merge_codex_hooks_with_legacy(&mut codex_doc, &codex_cmd, None).unwrap();
        assert_eq!(codex_added, CODEX_MODELED_EVENTS.len());
        assert_eq!(
            codex_doc["hooks"]["PreToolUse"]
                .as_array_of_tables()
                .unwrap()
                .len(),
            2
        );

        // 3. No-op uninstall against an untouched 0o644 Codex config preserves its mode.
        std::fs::write(&codex_toml, "[features]\nother = true\n").unwrap();
        std::fs::set_permissions(&codex_toml, std::fs::Permissions::from_mode(0o644)).unwrap();
        let commands = managed_commands(exe);
        let counts = uninstall_codex(home, exe, &commands).unwrap();
        assert_eq!(counts.hooks, 0);
        let mode = std::fs::metadata(&codex_toml).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o644);

        // 4. Inline mcp_servers.gently persists env.GENTLY_RESOLVE_RAW_VALUES, and commented
        //    inline hooks/mcp_servers produce valid TOML across init & uninstall.
        let commented_toml = format!(
            "# server comment\nmcp_servers = {{ gently = {{ command = \"{}\", args = [\"mcp\"] }}, other = {{ command = \"x\" }} }}\n[hooks]\n# event comment\nPreToolUse = [{{ hooks = [{{ type = \"command\", command = \"{codex_cmd}\" }}] }}]\n",
            exe.display()
        );
        std::fs::write(&codex_toml, commented_toml).unwrap();
        let mut parsed_inline: DocumentMut = std::fs::read_to_string(&codex_toml)
            .unwrap()
            .parse()
            .unwrap();
        ensure_codex_mcp(&mut parsed_inline, &exe.to_string_lossy(), true).unwrap();
        write_toml_doc(&codex_toml, &parsed_inline).unwrap();
        let reloaded: DocumentMut = std::fs::read_to_string(&codex_toml)
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(
            reloaded["mcp_servers"]["gently"]["env"]["GENTLY_RESOLVE_RAW_VALUES"].as_str(),
            Some("1")
        );
        let mut uninstall_doc = reloaded.clone();
        remove_codex_registrations(&mut uninstall_doc, exe, &commands).unwrap();
        write_toml_doc(&codex_toml, &uninstall_doc).unwrap();
        let reparsed: DocumentMut = std::fs::read_to_string(&codex_toml)
            .unwrap()
            .parse()
            .unwrap();
        assert!(reparsed["mcp_servers"].get("gently").is_none());

        // 5. No-op Codex migration leaves an untouched 0o644 hooks.json at 0o644.
        let codex_hooks_json = codex_dir.join("hooks.json");
        std::fs::write(&codex_hooks_json, json!({"hooks": {}}).to_string()).unwrap();
        std::fs::set_permissions(&codex_hooks_json, std::fs::Permissions::from_mode(0o644))
            .unwrap();
        let empty_doc = DocumentMut::new();
        assert!(migrate_codex_json_hooks(&codex_hooks_json, exe, &empty_doc)
            .unwrap()
            .is_none());
        assert_eq!(
            std::fs::metadata(&codex_hooks_json)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o644
        );

        // 6. Legacy Claude / Antigravity tool hooks with commandWindows are not duplicated.
        let mut claude_settings = json!({
            "hooks": {
                "PreToolUse": [{
                    "hooks": [{
                        "type": "command",
                        "command": format!("{} hook", legacy_shell_quote(exe)),
                        "commandWindows": "gently.exe hook"
                    }]
                }]
            }
        });
        let claude_path = dir.path().join("claude-settings.json");
        std::fs::write(&claude_path, claude_settings.to_string()).unwrap();
        let _ = &mut claude_settings;
        let (_merged_claude, added_claude) = stage_claude_hooks(&claude_path, exe).unwrap();
        assert_eq!(added_claude, MODELED_EVENTS.len() - 1);
    }
}
