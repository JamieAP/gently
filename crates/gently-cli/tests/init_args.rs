use assert_cmd::Command;

#[test]
fn conflicting_harness_flags_fail_before_writing_configuration() {
    for args in [
        vec!["init", "--claude", "--codex"],
        vec!["init", "--claude", "--antigravity"],
        vec!["init", "--codex", "--antigravity"],
        vec!["init", "--claude", "--codex", "--antigravity"],
        vec!["uninstall", "--claude", "--antigravity"],
        vec!["uninstall", "--codex", "--antigravity"],
    ] {
        let home = tempfile::tempdir().unwrap();
        let result = Command::cargo_bin("gently")
            .unwrap()
            .env_clear()
            .env("HOME", home.path())
            .args(&args)
            .assert()
            .failure();
        assert!(result.get_output().stdout.is_empty(), "{args:?}");
        for path in [".claude", ".codex", ".gemini", ".gently"] {
            assert!(!home.path().join(path).exists(), "{args:?}: {path}");
        }
    }
}
