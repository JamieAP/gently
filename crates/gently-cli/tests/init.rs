//! Integration test for `gently init --claude`: installs hooks + MCP server +
//! config into a scratch HOME, and is idempotent.

use assert_cmd::Command;
use serde_json::Value;

fn isolated_init(home: &std::path::Path) -> Command {
    let mut command = Command::cargo_bin("gently").unwrap();
    command
        .env_clear()
        .env("HOME", home)
        .env("PATH", "/usr/bin:/bin")
        .env("GENTLY_STATE_DIR", home.join(".gently"));
    command
}

#[test]
fn codex_inline_tables_install_without_panics_and_preserve_preferences() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join(".codex")).unwrap();
    let path = dir.path().join(".codex/config.toml");
    std::fs::write(&path, "# inline preferences\nhooks = { PreToolUse = [{ hooks = [{ type = 'command', command = 'user-check' }] }] }\nmcp_servers = { other = { command = 'other-mcp' }, gently = { enabled = false, env = { USER_SETTING = 'kept' } } }\nfeatures = { multi_agent = true }\n").unwrap();
    isolated_init(dir.path())
        .args(["init", "--codex", "--resolve-raw-values"])
        .assert()
        .success();
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("# inline preferences"));
    let doc: toml::Value = toml::from_str(&text).unwrap();
    assert_eq!(doc["features"]["multi_agent"].as_bool(), Some(true));
    assert_eq!(doc["features"]["hooks"].as_bool(), Some(true));
    assert_eq!(
        doc["mcp_servers"]["other"]["command"].as_str(),
        Some("other-mcp")
    );
    assert_eq!(
        doc["mcp_servers"]["gently"]["enabled"].as_bool(),
        Some(false)
    );
    assert_eq!(
        doc["mcp_servers"]["gently"]["env"]["USER_SETTING"].as_str(),
        Some("kept")
    );
    assert_eq!(doc["hooks"]["PreToolUse"].as_array().unwrap().len(), 2);
    isolated_init(dir.path())
        .args(["init", "--codex"])
        .assert()
        .success();
    let text = std::fs::read_to_string(path).unwrap();
    let refreshed: toml::Value = toml::from_str(&text).unwrap();
    assert_eq!(
        refreshed["hooks"]["PreToolUse"].as_array().unwrap().len(),
        2
    );
    assert!(refreshed["mcp_servers"]["gently"]["env"]
        .get("GENTLY_RESOLVE_RAW_VALUES")
        .is_none());
}

#[test]
fn invalid_codex_shapes_return_clean_errors_and_preserve_existing_files() {
    for (field, contents) in [
        ("hooks", "hooks = 'unexpected'\n"),
        ("hooks.PreToolUse", "[hooks]\nPreToolUse = 'unexpected'\n"),
        (
            "hooks.PreToolUse.hooks",
            "[[hooks.PreToolUse]]\nhooks = 'unexpected'\n",
        ),
        ("mcp_servers", "mcp_servers = 'unexpected'\n"),
        (
            "mcp_servers.gently",
            "[mcp_servers]\ngently = 'unexpected'\n",
        ),
        (
            "mcp_servers.gently.env",
            "[mcp_servers.gently]\nenv = 'unexpected'\n",
        ),
        ("features", "features = 'unexpected'\n"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(".codex")).unwrap();
        let path = dir.path().join(".codex/config.toml");
        std::fs::write(&path, contents).unwrap();
        let result = isolated_init(dir.path())
            .args(["init", "--codex"])
            .assert()
            .code(1)
            .get_output()
            .clone();
        let stderr = String::from_utf8(result.stderr).unwrap();
        assert!(stderr.contains(field), "{stderr}");
        assert!(!stderr.contains("panicked"));
        assert_eq!(std::fs::read_to_string(path).unwrap(), contents);
    }
}

#[test]
fn codex_empty_inline_hook_arrays_accept_registration() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join(".codex")).unwrap();
    let path = dir.path().join(".codex/config.toml");
    std::fs::write(
        &path,
        "hooks = { PreToolUse = [], PostToolUse = [{ hooks = [] }] }\n",
    )
    .unwrap();
    isolated_init(dir.path())
        .args(["init", "--codex"])
        .assert()
        .success();
}

#[test]
fn unreadable_configuration_encoding_is_rejected_without_overwriting() {
    for (harness, name) in [
        ("--codex", ".codex/config.toml"),
        ("--claude", ".claude/settings.json"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let contents = b"synthetic-unreadable-config\xff";
        std::fs::write(&path, contents).unwrap();
        isolated_init(dir.path())
            .args(["init", harness])
            .assert()
            .failure();
        assert_eq!(std::fs::read(path).unwrap(), contents);
    }
}

#[test]
fn malformed_codex_toml_errors_never_echo_source_values() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(".codex/config.toml");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let contents = "setting = 'synthetic-init-parse-canary\n";
    std::fs::write(&path, contents).unwrap();
    let result = isolated_init(dir.path())
        .args(["init", "--codex"])
        .assert()
        .failure()
        .get_output()
        .clone();
    assert!(!String::from_utf8_lossy(&result.stderr).contains("synthetic-init-parse-canary"));
    assert_eq!(std::fs::read_to_string(path).unwrap(), contents);
}

fn init(home: &std::path::Path) {
    Command::cargo_bin("gently")
        .unwrap()
        .arg("init")
        .arg("--claude")
        .env("HOME", home)
        .env("GENTLY_STATE_DIR", home.join(".gently"))
        .assert()
        .success();
}

#[test]
fn init_installs_hooks_mcp_and_config_idempotently() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();

    init(home);

    let settings: Value =
        serde_json::from_str(&std::fs::read_to_string(home.join(".claude/settings.json")).unwrap())
            .unwrap();
    let pre = settings["hooks"]["PreToolUse"].as_array().unwrap();
    assert_eq!(pre.len(), 1, "one PreToolUse hook installed");
    assert!(pre[0]["hooks"][0]["command"]
        .as_str()
        .unwrap()
        .ends_with(" hook"));

    let claude_json: Value =
        serde_json::from_str(&std::fs::read_to_string(home.join(".claude.json")).unwrap()).unwrap();
    assert_eq!(claude_json["mcpServers"]["gently"]["args"][0], "mcp");
    assert!(
        claude_json["mcpServers"]["gently"]["env"]["GENTLY_RESOLVE_RAW_VALUES"].is_null(),
        "ordinary installation must not expose raw prompt/tool values over MCP"
    );

    assert!(home.join(".gently/config.toml").exists());

    // Running again must not duplicate the hook entry.
    init(home);
    let settings: Value =
        serde_json::from_str(&std::fs::read_to_string(home.join(".claude/settings.json")).unwrap())
            .unwrap();
    assert_eq!(
        settings["hooks"]["PreToolUse"].as_array().unwrap().len(),
        1,
        "init is idempotent"
    );
}

#[test]
fn raw_mcp_resolution_requires_an_explicit_install_option() {
    let dir = tempfile::tempdir().unwrap();
    Command::cargo_bin("gently")
        .unwrap()
        .args(["init", "--claude", "--resolve-raw-values"])
        .env("HOME", dir.path())
        .env("GENTLY_STATE_DIR", dir.path().join(".gently"))
        .assert()
        .success();
    let config: Value =
        serde_json::from_str(&std::fs::read_to_string(dir.path().join(".claude.json")).unwrap())
            .unwrap();
    assert_eq!(
        config["mcpServers"]["gently"]["env"]["GENTLY_RESOLVE_RAW_VALUES"],
        "1"
    );
    init(dir.path());
    let config: Value =
        serde_json::from_str(&std::fs::read_to_string(dir.path().join(".claude.json")).unwrap())
            .unwrap();
    assert!(config["mcpServers"]["gently"]["env"]["GENTLY_RESOLVE_RAW_VALUES"].is_null());
}

#[cfg(unix)]
#[test]
fn installation_protects_existing_state_and_config_files() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join(".gently");
    std::fs::create_dir(&state).unwrap();
    std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o755)).unwrap();
    let config = state.join("config.toml");
    std::fs::write(&config, "tenant_id = 'personal'\n").unwrap();
    std::fs::set_permissions(&config, std::fs::Permissions::from_mode(0o644)).unwrap();
    init(dir.path());
    assert_eq!(
        std::fs::metadata(state).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        std::fs::metadata(config).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        std::fs::metadata(dir.path().join(".claude.json"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
}

#[test]
fn codex_install_raw_resolution_is_explicit_and_reversible() {
    let dir = tempfile::tempdir().unwrap();
    let run = |resolve: bool| {
        let mut command = Command::cargo_bin("gently").unwrap();
        command.args(["init", "--codex"]);
        if resolve {
            command.arg("--resolve-raw-values");
        }
        command
            .env("HOME", dir.path())
            .env("GENTLY_STATE_DIR", dir.path().join(".gently"))
            .assert()
            .success();
        let text = std::fs::read_to_string(dir.path().join(".codex/config.toml")).unwrap();
        toml::from_str::<toml::Value>(&text).unwrap()
    };
    let initial = run(false);
    assert!(initial["mcp_servers"]["gently"].get("env").is_none());
    let opted_in = run(true);
    assert_eq!(
        opted_in["mcp_servers"]["gently"]["env"]["GENTLY_RESOLVE_RAW_VALUES"].as_str(),
        Some("1")
    );
    let reset = run(false);
    assert!(reset["mcp_servers"]["gently"].get("env").is_none());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(dir.path().join(".codex"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::metadata(dir.path().join(".codex/config.toml"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }
}

fn run_init(home: &std::path::Path, harness: &str) {
    Command::cargo_bin("gently")
        .unwrap()
        .args(["init", harness])
        .env("HOME", home)
        .env("GENTLY_STATE_DIR", home.join(".gently"))
        .env_remove("GENTLY_COLLECTOR_URL")
        .env_remove("GENTLY_TOKEN")
        .assert()
        .success();
}

#[test]
fn installers_preserve_literal_transport_keys_and_precise_custom_numbers() {
    use std::collections::BTreeMap;
    #[derive(serde::Deserialize)]
    struct Preserved {
        custom: BTreeMap<String, BTreeMap<String, String>>,
        precise: serde_json::Number,
    }
    let custom = serde_json::json!({
        "number_object": {"$serde_json::private::Number": "123"},
        "raw_object": {"$serde_json::private::RawValue": "123"},
        "literal_object": {"$serde_json::private::Number": "ordinary object data"},
    });
    let custom_json = custom.to_string();
    let exe = assert_cmd::cargo::cargo_bin("gently");
    for harness in ["--claude", "--codex"] {
        let dir = tempfile::tempdir().unwrap();
        let paths = if harness == "--claude" {
            vec![
                dir.path().join(".claude/settings.json"),
                dir.path().join(".claude.json"),
            ]
        } else {
            vec![dir.path().join(".codex/hooks.json")]
        };
        for path in &paths {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let hooks = serde_json::json!({"PreToolUse":[{"hooks":[{"type":"command", "command":format!("{} hook", exe.display())}]}]});
            let content = format!(
                r#"{{"custom":{custom_json},"precise":0.123456789012345678901234567890,"hooks":{hooks}}}"#
            );
            std::fs::write(path, content).unwrap();
        }
        for _ in 0..2 {
            run_init(dir.path(), harness);
            for path in &paths {
                let text = std::fs::read_to_string(path).unwrap();
                let root: Preserved = serde_json::from_str(&text).unwrap();
                for (key, marker, expected) in [
                    ("number_object", "$serde_json::private::Number", "123"),
                    ("raw_object", "$serde_json::private::RawValue", "123"),
                    (
                        "literal_object",
                        "$serde_json::private::Number",
                        "ordinary object data",
                    ),
                ] {
                    assert_eq!(root.custom[key][marker], expected);
                }
                assert_eq!(root.precise.to_string(), "0.123456789012345678901234567890");
            }
        }
    }
}

#[test]
fn codex_migrates_exact_legacy_json_handlers_without_removing_user_hooks() {
    let dir = tempfile::tempdir().unwrap();
    let codex = dir.path().join(".codex");
    std::fs::create_dir(&codex).unwrap();
    let exe = assert_cmd::cargo::cargo_bin("gently");
    let claude_command = format!("{} hook", exe.display());
    let codex_command = format!("{} hook --harness codex", exe.display());
    let policy = serde_json::json!({"type":"command", "command":"user-policy", "timeout":7});
    let custom =
        serde_json::json!({"type":"command", "command":format!("CUSTOM=1 {} hook", exe.display())});
    let legacy = serde_json::json!({"description":"user metadata", "hooks":{
        "PreToolUse":[{"matcher":"Read", "hooks":[{"type":"command","command":claude_command},policy]}],
        "PostToolUse":[{"hooks":[{"type":"command","command":codex_command}]}],
        "Stop":[{"hooks":[custom]}],
        "FutureEvent":[{"hooks":[{"type":"command","command":claude_command}]}]
    }});
    let path = codex.join("hooks.json");
    std::fs::write(&path, serde_json::to_vec(&legacy).unwrap()).unwrap();
    run_init(dir.path(), "--codex");
    let migrated: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(migrated["description"], legacy["description"]);
    assert_eq!(migrated["hooks"]["PreToolUse"][0]["matcher"], "Read");
    assert_eq!(
        migrated["hooks"]["PreToolUse"][0]["hooks"],
        serde_json::json!([policy])
    );
    assert_eq!(migrated["hooks"]["PostToolUse"], serde_json::json!([]));
    assert_eq!(migrated["hooks"]["Stop"], legacy["hooks"]["Stop"]);
    assert_eq!(
        migrated["hooks"]["FutureEvent"],
        legacy["hooks"]["FutureEvent"]
    );
    let canonical: toml::Value =
        toml::from_str(&std::fs::read_to_string(codex.join("config.toml")).unwrap()).unwrap();
    assert_eq!(
        canonical["hooks"]["PreToolUse"].as_array().unwrap().len(),
        1
    );
    run_init(dir.path(), "--codex");
    let again: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(again, migrated);
}

#[test]
fn codex_preserves_legacy_json_coverage_missing_from_a_narrow_inline_matcher() {
    let dir = tempfile::tempdir().unwrap();
    let codex = dir.path().join(".codex");
    std::fs::create_dir(&codex).unwrap();
    let exe = assert_cmd::cargo::cargo_bin("gently");
    let inline = format!("[[hooks.PreToolUse]]\nmatcher = 'Read'\n[[hooks.PreToolUse.hooks]]\ntype = 'command'\ncommand = '{} hook --harness codex'\n", exe.display());
    std::fs::write(codex.join("config.toml"), inline).unwrap();
    let legacy = serde_json::json!({"hooks":{"PreToolUse":[{"matcher":"Write","hooks":[{"type":"command","command":format!("{} hook",exe.display())}]}]}});
    let path = codex.join("hooks.json");
    std::fs::write(&path, serde_json::to_vec(&legacy).unwrap()).unwrap();
    run_init(dir.path(), "--codex");
    assert_eq!(
        serde_json::from_slice::<Value>(&std::fs::read(path).unwrap()).unwrap(),
        legacy
    );
    let canonical: toml::Value =
        toml::from_str(&std::fs::read_to_string(codex.join("config.toml")).unwrap()).unwrap();
    assert_eq!(
        canonical["hooks"]["PreToolUse"][0]["matcher"].as_str(),
        Some("Read")
    );
}

#[test]
fn codex_preserves_json_when_inline_has_a_custom_windows_command() {
    let dir = tempfile::tempdir().unwrap();
    let codex = dir.path().join(".codex");
    std::fs::create_dir(&codex).unwrap();
    let exe = assert_cmd::cargo::cargo_bin("gently");
    let inline = format!("[[hooks.PreToolUse]]\n[[hooks.PreToolUse.hooks]]\ntype = 'command'\ncommand = '{} hook --harness codex'\ncommand_windows = 'custom-windows-handler'\n", exe.display());
    std::fs::write(codex.join("config.toml"), inline).unwrap();
    let legacy = serde_json::json!({"hooks":{"PreToolUse":[{"hooks":[{"type":"command","command":format!("{} hook",exe.display())}]}]}});
    let path = codex.join("hooks.json");
    std::fs::write(&path, serde_json::to_vec(&legacy).unwrap()).unwrap();
    run_init(dir.path(), "--codex");
    assert_eq!(
        serde_json::from_slice::<Value>(&std::fs::read(path).unwrap()).unwrap(),
        legacy
    );
}

#[test]
fn codex_leaves_custom_json_handlers_and_platform_overrides_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let codex = dir.path().join(".codex");
    std::fs::create_dir(&codex).unwrap();
    let exe = assert_cmd::cargo::cargo_bin("gently");
    let custom = serde_json::json!({"hooks":{"PreToolUse":[{"hooks":[
        {"type":"command", "command":format!("{} hook", exe.display()), "commandWindows":"custom-windows-handler"},
        {"type":"command", "command":format!("CUSTOM=1 {} hook", exe.display())}
    ]}]}});
    let text = serde_json::to_string(&custom).unwrap();
    let path = codex.join("hooks.json");
    std::fs::write(&path, &text).unwrap();
    run_init(dir.path(), "--codex");
    assert_eq!(std::fs::read_to_string(path).unwrap(), text);
}

#[cfg(unix)]
#[test]
fn codex_skips_symlinked_legacy_json_and_finishes_inline_setup() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let codex = dir.path().join(".codex");
    std::fs::create_dir(&codex).unwrap();
    let target = dir.path().join("user-settings.json");
    std::fs::write(&target, "{\"user\":true}").unwrap();
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644)).unwrap();
    std::os::unix::fs::symlink(&target, codex.join("hooks.json")).unwrap();
    let inline = "model = 'user-choice'\n";
    std::fs::write(codex.join("config.toml"), inline).unwrap();
    Command::cargo_bin("gently")
        .unwrap()
        .args(["init", "--codex"])
        .env("HOME", dir.path())
        .env("GENTLY_STATE_DIR", dir.path().join(".gently"))
        .assert()
        .success()
        .stderr(predicates::str::contains("skipped legacy Codex hooks.json"));
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "{\"user\":true}");
    assert_eq!(
        std::fs::metadata(&target).unwrap().permissions().mode() & 0o777,
        0o644
    );
    assert!(std::fs::symlink_metadata(codex.join("hooks.json"))
        .unwrap()
        .file_type()
        .is_symlink());
    let updated = std::fs::read_to_string(codex.join("config.toml")).unwrap();
    assert!(updated.contains("model = 'user-choice'"));
    assert!(updated.contains("hook --harness codex"));
}

#[cfg(unix)]
#[test]
fn codex_skips_hardlinked_legacy_json_without_changing_target() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let dir = tempfile::tempdir().unwrap();
    let codex = dir.path().join(".codex");
    std::fs::create_dir(&codex).unwrap();
    let target = dir.path().join("user-settings.json");
    // Invalid JSON proves the optional path is skipped without being parsed.
    std::fs::write(&target, "synthetic linked user configuration").unwrap();
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644)).unwrap();
    std::fs::hard_link(&target, codex.join("hooks.json")).unwrap();
    run_init(dir.path(), "--codex");
    assert_eq!(
        std::fs::read_to_string(&target).unwrap(),
        "synthetic linked user configuration"
    );
    let metadata = std::fs::metadata(&target).unwrap();
    assert_eq!(metadata.permissions().mode() & 0o777, 0o644);
    assert_eq!(metadata.nlink(), 2);
    assert!(std::fs::read_to_string(codex.join("config.toml"))
        .unwrap()
        .contains("hook --harness codex"));
}

#[test]
fn claude_installs_observational_hooks_without_taking_over_worktrees() {
    let dir = tempfile::tempdir().unwrap();
    run_init(dir.path(), "--claude");
    let settings: Value = serde_json::from_str(
        &std::fs::read_to_string(dir.path().join(".claude/settings.json")).unwrap(),
    )
    .unwrap();
    for event in [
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
    ] {
        assert!(settings["hooks"][event].is_array(), "missing {event}");
    }
    // These handlers replace git's create/remove behavior; a silent observer
    // must never register them as if they were ordinary lifecycle callbacks.
    assert!(settings["hooks"]["WorktreeCreate"].is_null());
    assert!(settings["hooks"]["WorktreeRemove"].is_null());
}

#[test]
fn claude_refresh_registers_current_events_and_preserves_preferences() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    std::fs::create_dir(home.join(".claude")).unwrap();
    let settings = serde_json::json!({
        "permissions": {"defaultMode": "plan"},
        "hooks": {
            "PreToolUse": [{"matcher": "Bash", "hooks": [{"type": "command", "command": "user-policy", "timeout": 7}]}],
            "Notification": [{"hooks": [{"type": "command", "command": "user-notification"}]}]
        }
    });
    std::fs::write(home.join(".claude/settings.json"), settings.to_string()).unwrap();
    let mcp = serde_json::json!({
        "theme": "dark", "mcpServers": {
            "user-server": {"command": "user-mcp", "args": ["custom"]},
            "gently": {"type": "stdio", "command": "old-gently", "args": ["mcp"],
                "timeout": 13, "disabled": true, "env": {"USER_OPTION": "enabled"}}
        }
    });
    std::fs::write(home.join(".claude.json"), mcp.to_string()).unwrap();
    run_init(home, "--claude");
    let first: Value =
        serde_json::from_str(&std::fs::read_to_string(home.join(".claude/settings.json")).unwrap())
            .unwrap();
    for event in [
        "PreCompact",
        "PostCompact",
        "PostToolBatch",
        "PostModelSwitch",
        "PermissionRequest",
    ] {
        assert_eq!(
            first["hooks"][event].as_array().unwrap().len(),
            1,
            "{event}"
        );
    }
    assert_eq!(first["permissions"], settings["permissions"]);
    assert_eq!(
        first["hooks"]["PreToolUse"][0],
        settings["hooks"]["PreToolUse"][0]
    );
    assert_eq!(
        first["hooks"]["Notification"][0],
        settings["hooks"]["Notification"][0]
    );
    let installed: Value =
        serde_json::from_str(&std::fs::read_to_string(home.join(".claude.json")).unwrap()).unwrap();
    assert_eq!(
        installed["mcpServers"]["user-server"],
        mcp["mcpServers"]["user-server"]
    );
    assert_eq!(installed["mcpServers"]["gently"]["timeout"], 13);
    assert_eq!(installed["mcpServers"]["gently"]["disabled"], true);
    assert_eq!(
        installed["mcpServers"]["gently"]["env"]["USER_OPTION"],
        "enabled"
    );
    assert_eq!(installed["theme"], "dark");
    run_init(home, "--claude");
    let second: Value =
        serde_json::from_str(&std::fs::read_to_string(home.join(".claude/settings.json")).unwrap())
            .unwrap();
    assert_eq!(first, second, "repeat init must not duplicate new events");
}

#[test]
fn codex_refresh_registers_current_events_and_preserves_preferences() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    std::fs::create_dir(home.join(".codex")).unwrap();
    let original = r#"# retain my config comments
model = "fixture-model"
[features]
multi_agent = true
[projects."/workspace/demo"]
trust_level = "trusted"
[mcp_servers.user_server]
command = "user-mcp"
[mcp_servers.gently]
command = "old-gently"
args = ["mcp"]
enabled = false
startup_timeout_sec = 13
[mcp_servers.gently.env]
USER_OPTION = "enabled"
[[hooks.PreToolUse]]
matcher = "Bash"
[[hooks.PreToolUse.hooks]]
type = "command"
command = "user-policy"
timeout = 7
"#;
    std::fs::write(home.join(".codex/config.toml"), original).unwrap();
    run_init(home, "--codex");
    let first_text = std::fs::read_to_string(home.join(".codex/config.toml")).unwrap();
    assert!(first_text.contains("# retain my config comments"));
    let first: toml::Value = toml::from_str(&first_text).unwrap();
    for event in [
        "SessionEnd",
        "Interrupt",
        "PreCompact",
        "PostCompact",
        "PermissionRequest",
    ] {
        assert_eq!(
            first["hooks"][event].as_array().unwrap().len(),
            1,
            "{event}"
        );
    }
    assert_eq!(first["model"].as_str(), Some("fixture-model"));
    assert_eq!(first["features"]["multi_agent"].as_bool(), Some(true));
    assert_eq!(
        first["projects"]["/workspace/demo"]["trust_level"].as_str(),
        Some("trusted")
    );
    assert_eq!(
        first["mcp_servers"]["user_server"]["command"].as_str(),
        Some("user-mcp")
    );
    assert_eq!(
        first["mcp_servers"]["gently"]["enabled"].as_bool(),
        Some(false)
    );
    assert_eq!(
        first["mcp_servers"]["gently"]["startup_timeout_sec"].as_integer(),
        Some(13)
    );
    assert_eq!(
        first["mcp_servers"]["gently"]["env"]["USER_OPTION"].as_str(),
        Some("enabled")
    );
    assert_eq!(
        first["hooks"]["PreToolUse"][0]["matcher"].as_str(),
        Some("Bash")
    );
    assert_eq!(
        first["hooks"]["PreToolUse"][0]["hooks"][0]["command"].as_str(),
        Some("user-policy")
    );
    run_init(home, "--codex");
    let second_text = std::fs::read_to_string(home.join(".codex/config.toml")).unwrap();
    assert_eq!(
        first_text, second_text,
        "repeat init must preserve comments and entries"
    );
}

#[test]
fn new_scaffold_uses_inherited_token_and_never_serializes_runtime_token() {
    let dir = tempfile::tempdir().unwrap();
    Command::cargo_bin("gently")
        .unwrap()
        .args(["init", "--claude"])
        .env("HOME", dir.path())
        .env("GENTLY_STATE_DIR", dir.path().join(".gently"))
        .env("GENTLY_TOKEN", "synthetic-runtime-token")
        .assert()
        .success();
    let text = std::fs::read_to_string(dir.path().join(".gently/config.toml")).unwrap();
    let config: toml::Value = toml::from_str(&text).unwrap();
    assert!(
        config.get("token").is_none(),
        "new config must not contain a token key"
    );
    assert!(text.contains("GENTLY_TOKEN"));
    assert!(!text.contains("CHANGE_ME"));
    assert!(!text.contains("synthetic-runtime-token"));
}

#[test]
fn init_never_rewrites_existing_gently_config() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join(".gently")).unwrap();
    let path = dir.path().join(".gently/config.toml");
    let original = "# user preferences\ncollector_url = 'http://127.0.0.1:8787'\ntenant_id = 'personal'\nprefer_quic = false\n";
    std::fs::write(&path, original).unwrap();
    run_init(dir.path(), "--codex");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    // Claude init records the owner's consent to read transcripts for usage,
    // adding exactly that key and keeping everything else byte for byte.
    run_init(dir.path(), "--claude");
    let with_usage = format!("{original}capture_usage = true\n");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), with_usage);
    run_init(dir.path(), "--claude");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), with_usage);
}

#[test]
fn claude_init_turns_usage_capture_on_once_and_keeps_an_explicit_choice() {
    let init = |home: &std::path::Path| {
        let out = Command::cargo_bin("gently")
            .unwrap()
            .args(["init", "--claude"])
            .env("HOME", home)
            .env("GENTLY_STATE_DIR", home.join(".gently"))
            .env_remove("GENTLY_COLLECTOR_URL")
            .env_remove("GENTLY_TOKEN")
            .env_remove("GENTLY_CAPTURE_USAGE")
            .assert()
            .success();
        String::from_utf8_lossy(&out.get_output().stderr).into_owned()
    };
    let fresh = tempfile::tempdir().unwrap();
    assert!(init(fresh.path()).contains("enabled Claude transcript usage capture"));
    let config = std::fs::read_to_string(fresh.path().join(".gently/config.toml")).unwrap();
    assert_eq!(
        config.matches("\ncapture_usage = true").count(),
        1,
        "{config}"
    );

    let declined = tempfile::tempdir().unwrap();
    std::fs::create_dir(declined.path().join(".gently")).unwrap();
    let path = declined.path().join(".gently/config.toml");
    std::fs::write(&path, "capture_usage = false\n").unwrap();
    assert!(init(declined.path()).contains("stays off"));
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "capture_usage = false\n"
    );
}

#[cfg(unix)]
#[test]
fn hook_command_quotes_shell_metacharacters_in_binary_path() {
    use std::io::Write;
    use std::process::{Command as ProcessCommand, Stdio};
    let dir = tempfile::tempdir().unwrap();
    let bin_dir = dir
        .path()
        .join("bin space's $GENTLY_QUOTE_TEST `printf unexpected`");
    std::fs::create_dir(&bin_dir).unwrap();
    let exe = bin_dir.join("gently");
    let src = assert_cmd::cargo::cargo_bin("gently");
    if std::fs::hard_link(&src, &exe).is_err() {
        std::fs::copy(&src, &exe).unwrap();
    }
    for harness in ["--claude", "--codex", "--antigravity"] {
        let home = tempfile::tempdir().unwrap();
        // On Linux, copying a fresh executable in a multi-threaded test process
        // can transiently race with a sibling thread's fork() (ETXTBSY) until
        // that child calls execve(). Retry briefly on ExecutableFileBusy.
        let mut output = None;
        for attempt in 0..20 {
            match ProcessCommand::new(&exe)
                .args(["init", harness])
                .env("HOME", home.path())
                .env("GENTLY_STATE_DIR", home.path().join(".gently"))
                .env_remove("GENTLY_TOKEN")
                .env_remove("GENTLY_COLLECTOR_URL")
                .output()
            {
                Ok(out) => {
                    output = Some(out);
                    break;
                }
                Err(err)
                    if err.kind() == std::io::ErrorKind::ExecutableFileBusy && attempt < 19 =>
                {
                    std::thread::sleep(std::time::Duration::from_millis(25));
                }
                Err(err) => panic!("fixture init spawn failed: {err}"),
            }
        }
        assert!(output.unwrap().status.success(), "fixture init succeeds");
        let (command, payload): (String, &[u8]) = if harness == "--claude" {
            let config: Value = serde_json::from_str(
                &std::fs::read_to_string(home.path().join(".claude/settings.json")).unwrap(),
            )
            .unwrap();
            (
                config["hooks"]["SessionStart"][0]["hooks"][0]["command"]
                    .as_str()
                    .unwrap()
                    .to_owned(),
                br#"{"hook_event_name":"SessionStart","session_id":"quote-fixture","cwd":"/fixture"}"#,
            )
        } else if harness == "--codex" {
            let config: toml::Value = toml::from_str(
                &std::fs::read_to_string(home.path().join(".codex/config.toml")).unwrap(),
            )
            .unwrap();
            (
                config["hooks"]["SessionStart"][0]["hooks"][0]["command"]
                    .as_str()
                    .unwrap()
                    .to_owned(),
                br#"{"hook_event_name":"SessionStart","session_id":"quote-fixture","cwd":"/fixture"}"#,
            )
        } else {
            let config: Value = serde_json::from_str(
                &std::fs::read_to_string(home.path().join(".gemini/config/hooks.json")).unwrap(),
            )
            .unwrap();
            (
                config["gently"]["SessionStart"][0]["command"]
                    .as_str()
                    .unwrap()
                    .to_owned(),
                br#"{"hookEventName":"SessionStart","conversationId":"quote-fixture","cwd":"/fixture"}"#,
            )
        };
        let mut child = ProcessCommand::new("/bin/sh")
            .arg("-c")
            .arg(command)
            .env("HOME", home.path())
            .env("GENTLY_STATE_DIR", home.path().join(".gently"))
            .env("GENTLY_QUOTE_TEST", "must-not-expand")
            .env_remove("GENTLY_TOKEN")
            .env_remove("GENTLY_COLLECTOR_URL")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(payload).unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "configured hook must execute the literal binary path"
        );
        assert!(
            output.stdout.is_empty(),
            "hook must stay advisory with no control output"
        );
        assert!(home
            .path()
            .join(".gently/tenants/personal/devices/local/state.db")
            .exists());
    }
}

#[test]
fn codex_inline_preferences_keep_user_env_and_clear_only_raw_opt_in() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join(".codex")).unwrap();
    let path = dir.path().join(".codex/config.toml");
    std::fs::write(&path, r#"features = { multi_agent = true }
[mcp_servers]
gently = { command = "old-gently", args = ["mcp"], enabled = false, env = { USER_OPTION = "enabled", GENTLY_RESOLVE_RAW_VALUES = "1" } }
"#).unwrap();
    run_init(dir.path(), "--codex");
    let parse = || toml::from_str::<toml::Value>(&std::fs::read_to_string(&path).unwrap()).unwrap();
    let config = parse();
    assert_eq!(config["features"]["multi_agent"].as_bool(), Some(true));
    assert_eq!(config["features"]["hooks"].as_bool(), Some(true));
    assert_eq!(
        config["mcp_servers"]["gently"]["enabled"].as_bool(),
        Some(false)
    );
    assert_eq!(
        config["mcp_servers"]["gently"]["env"]["USER_OPTION"].as_str(),
        Some("enabled")
    );
    assert!(config["mcp_servers"]["gently"]["env"]
        .get("GENTLY_RESOLVE_RAW_VALUES")
        .is_none());
    Command::cargo_bin("gently")
        .unwrap()
        .args(["init", "--codex", "--resolve-raw-values"])
        .env("HOME", dir.path())
        .env("GENTLY_STATE_DIR", dir.path().join(".gently"))
        .env_remove("GENTLY_TOKEN")
        .env_remove("GENTLY_COLLECTOR_URL")
        .assert()
        .success();
    let config = parse();
    assert_eq!(
        config["mcp_servers"]["gently"]["env"]["USER_OPTION"].as_str(),
        Some("enabled")
    );
    assert_eq!(
        config["mcp_servers"]["gently"]["env"]["GENTLY_RESOLVE_RAW_VALUES"].as_str(),
        Some("1")
    );
    run_init(dir.path(), "--codex");
    assert!(parse()["mcp_servers"]["gently"]["env"]
        .get("GENTLY_RESOLVE_RAW_VALUES")
        .is_none());
}

#[test]
fn init_and_uninstall_antigravity_roundtrip() {
    let dir = tempfile::tempdir().unwrap();
    run_init(dir.path(), "--antigravity");

    let hooks_path = dir.path().join(".gemini/config/hooks.json");
    let mcp_path = dir.path().join(".gemini/config/mcp_config.json");
    let hooks: Value =
        serde_json::from_str(&std::fs::read_to_string(&hooks_path).unwrap()).unwrap();
    for flat in ["SessionStart", "PreInvocation", "PostInvocation", "Stop"] {
        assert_eq!(hooks["gently"][flat].as_array().unwrap().len(), 1, "{flat}");
        assert!(hooks["gently"][flat][0]["command"]
            .as_str()
            .unwrap()
            .contains("hook --harness antigravity"));
    }
    for tool in ["PreToolUse", "PostToolUse"] {
        assert_eq!(hooks["gently"][tool][0]["matcher"], "*");
        assert!(hooks["gently"][tool][0]["hooks"][0]["command"]
            .as_str()
            .unwrap()
            .contains("hook --harness antigravity"));
    }
    let mcp: Value = serde_json::from_str(&std::fs::read_to_string(&mcp_path).unwrap()).unwrap();
    assert_eq!(
        mcp["mcpServers"]["gently"]["args"],
        serde_json::json!(["mcp"])
    );
    let config = std::fs::read_to_string(dir.path().join(".gently/config.toml")).unwrap();
    assert!(
        config.contains("\ncapture_usage = true"),
        "antigravity init should enable capture_usage when absent: {config}"
    );
    // Re-running init is idempotent and respects an explicit `capture_usage = false`.
    std::fs::write(
        dir.path().join(".gently/config.toml"),
        "capture_usage = false\n",
    )
    .unwrap();
    run_init(dir.path(), "--antigravity");
    assert_eq!(
        std::fs::read_to_string(dir.path().join(".gently/config.toml")).unwrap(),
        "capture_usage = false\n"
    );

    // Uninstall removes the managed gently entries cleanly.
    Command::cargo_bin("gently")
        .unwrap()
        .args(["uninstall", "--antigravity"])
        .env("HOME", dir.path())
        .env("GENTLY_STATE_DIR", dir.path().join(".gently"))
        .env_remove("GENTLY_TOKEN")
        .env_remove("GENTLY_COLLECTOR_URL")
        .assert()
        .success();
    let hooks: Value =
        serde_json::from_str(&std::fs::read_to_string(&hooks_path).unwrap()).unwrap();
    assert!(hooks.get("gently").is_none());
    let mcp: Value = serde_json::from_str(&std::fs::read_to_string(&mcp_path).unwrap()).unwrap();
    assert!(mcp["mcpServers"].get("gently").is_none());
}

#[test]
fn antigravity_init_validates_mcp_before_writing_hooks() {
    let dir = tempfile::tempdir().unwrap();
    let cfg_dir = dir.path().join(".gemini/config");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    let hooks_path = cfg_dir.join("hooks.json");
    let mcp_path = cfg_dir.join("mcp_config.json");
    std::fs::write(&mcp_path, "{ not valid json").unwrap();

    Command::cargo_bin("gently")
        .unwrap()
        .args(["init", "--antigravity"])
        .env("HOME", dir.path())
        .env("GENTLY_STATE_DIR", dir.path().join(".gently"))
        .env_remove("GENTLY_TOKEN")
        .env_remove("GENTLY_COLLECTOR_URL")
        .assert()
        .failure();
    assert!(
        !hooks_path.exists(),
        "hooks.json must not be created when mcp_config.json fails validation"
    );
}

#[test]
fn codex_registers_model_requests_as_an_async_observer_only() {
    let dir = tempfile::tempdir().unwrap();
    run_init(dir.path(), "--codex");
    let doc: toml_edit::DocumentMut =
        std::fs::read_to_string(dir.path().join(".codex/config.toml"))
            .unwrap()
            .parse()
            .unwrap();
    let handler = |event: &str| {
        doc["hooks"][event]
            .as_array_of_tables()
            .unwrap()
            .get(0)
            .unwrap()["hooks"]
            .as_array_of_tables()
            .unwrap()
            .get(0)
            .unwrap()
            .clone()
    };
    assert_eq!(handler("PostModelRequest")["async"].as_bool(), Some(true));
    assert!(
        handler("PostToolUse").get("async").is_none(),
        "lifecycle hooks stay ordered"
    );
    assert!(doc["hooks"].get("PreModelRequest").is_none());
}

#[test]
fn claude_init_validates_mcp_before_writing_hooks() {
    let dir = tempfile::tempdir().unwrap();
    let hooks_path = dir.path().join(".claude/settings.json");
    let mcp_path = dir.path().join(".claude.json");
    std::fs::write(&mcp_path, "{ not valid json").unwrap();

    Command::cargo_bin("gently")
        .unwrap()
        .args(["init", "--claude"])
        .env("HOME", dir.path())
        .env("GENTLY_STATE_DIR", dir.path().join(".gently"))
        .env_remove("GENTLY_TOKEN")
        .env_remove("GENTLY_COLLECTOR_URL")
        .assert()
        .failure();
    assert!(
        !hooks_path.exists(),
        "settings.json must not be created when .claude.json fails validation"
    );
}
