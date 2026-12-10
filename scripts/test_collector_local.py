"""Isolated launcher contract checks. No vault or native auth-store access."""
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time
import unittest

REPO = Path(__file__).resolve().parents[1]


class LauncherTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory(prefix="gently-launcher-")
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)
        self.repo = self.root / "repo with spaces"
        (self.repo / "scripts").mkdir(parents=True)
        for name in ("collector-local", "collector-supervise.py", "export-local"):
            shutil.copy2(REPO / "scripts" / name, self.repo / "scripts" / name)
        self.wrangler = self.repo / "worker/node_modules/wrangler/bin/wrangler.js"
        self.wrangler.parent.mkdir(parents=True)
        self.wrangler.touch()
        self.bin = self.root / "bin"
        self.bin.mkdir()
        (self.bin / "python3").symlink_to(sys.executable)
        self.home = self.root / "home"
        self.home.mkdir()
        self.env = {"HOME": str(self.home), "PATH": f"{self.bin}:/usr/bin:/bin",
                    "FIXTURE_DIR": str(self.root), "WRANGLER_WRITE_LOGS": "true",
                    "GENTLY_TOKEN": "synthetic-fixture-only",
                    "GENTLY_TENANT_ID": "personal", "GENTLY_DEVICE_ID": "fixture-host"}
        self.env["FIXTURE_PUBLIC_SETUP"] = json.dumps({
            "collector_url": "http://127.0.0.1:8787", "state_dir": str(self.home / ".gently"),
            "tenant_id": "personal", "device_id": "fixture-host",
        })
        self.env["GENTLY_STATE_DIR"] = str(self.home / ".gently")
        self.executable("gently", 'import os, sys, time\nfrom pathlib import Path\n'
            'assert sys.argv[1:] == ["export", "--watch", "--serve-queries", "--preserve-backlog"]\n'
            'assert os.environ.get("GENTLY_TOKEN") == "synthetic-fixture-only"\n'
            'assert os.environ["GENTLY_COLLECTOR_URL"] == "http://127.0.0.1:8787"\n'
            'setup = __import__("json").loads(os.environ["FIXTURE_PUBLIC_SETUP"])\n'
            'assert os.environ["GENTLY_TENANT_ID"] == setup["tenant_id"]\n'
            'assert os.environ["GENTLY_DEVICE_ID"] == setup["device_id"]\n'
            'assert os.environ["GENTLY_STATE_DIR"] == setup["state_dir"]\n'
            'Path(os.environ["FIXTURE_DIR"], "watch.pid").write_text(str(os.getpid()))\n'
            'time.sleep(60)\n')
        self.executable("node", 'import json, os, sys, time\nfrom pathlib import Path\n'
            'assert os.environ["WRANGLER_WRITE_LOGS"] == "false"\n'
            'assert os.environ["WRANGLER_SEND_METRICS"] == "false"\n'
            'assert os.environ["WRANGLER_LOG"] == "none"\n'
            'assert os.environ["X_LOCAL_OBSERVABILITY"] == "false"\n'
            'assert "GENTLY_TOKEN" not in os.environ\n'
            'hosts = json.loads(os.environ["GENTLY_HOSTS"])\n'
            'setup = json.loads(os.environ["FIXTURE_PUBLIC_SETUP"])\n'
            'assert hosts == [{"token": "synthetic-fixture-only", "tenant_id": setup["tenant_id"], "device_id": setup["device_id"], "capabilities": ["ingest", "read"]}]\n'
            'assert Path.cwd().resolve() == Path(sys.argv[1]).parents[1].resolve()\n'
            'assert Path(sys.argv[1]).name == "collector-local.mjs" and len(sys.argv) == 2\n'
            'Path(os.environ["FIXTURE_DIR"], "collector.pid").write_text(str(os.getpid()))\n'
            'time.sleep(0.3)\n')

    def executable(self, name, source):
        path = self.bin / name
        if name == "gently":
            source = ('import os,sys\n'
                'if sys.argv[1:] == ["config", "--json"]:\n'
                '    for v in ("GENTLY_TOKEN", "GENTLY_READ_TOKEN", "GENTLY_READER_IDENTITY", "GENTLY_BROKER_IDENTITY", "GENTLY_RAW_IDENTITY"):\n'
                '        assert v not in os.environ, f"{v} leaked into gently config"\n'
                '    if os.environ.get("FIXTURE_CONFIG_INVALID"): raise SystemExit(1)\n'
                '    print(os.environ["FIXTURE_PUBLIC_SETUP"])\n'
                '    raise SystemExit(0)\n'
                'if sys.argv[1:] == ["config", "--check"]:\n'
                '    for v in ("GENTLY_TOKEN", "GENTLY_READ_TOKEN", "GENTLY_READER_IDENTITY", "GENTLY_BROKER_IDENTITY", "GENTLY_RAW_IDENTITY"):\n'
                '        assert v not in os.environ, f"{v} leaked into gently config --check"\n'
                '    __import__("pathlib").Path(os.environ["FIXTURE_DIR"],"checked").touch()\n'
                '    raise SystemExit(1 if os.environ.get("FIXTURE_CHECK_INVALID") else 0)\n') + source
        if name == "node":
            source = ('import os,sys\nfrom pathlib import Path\n'
                'if sys.argv[1].endswith("/wrangler/bin/wrangler.js"):\n'
                '    local = ["gently", "--local", "--config", "wrangler.local.toml", "--persist-to", ".wrangler/state"]\n'
                '    step = {("d1", "execute", *local, "--file", "schema.sql"): "schema",\n'
                '        ("d1", "migrations", "apply", *local): "migrations"}[tuple(sys.argv[2:])]\n'
                '    assert Path.cwd().resolve() == Path(sys.argv[1]).parents[3].resolve()\n'
                '    assert "GENTLY_TOKEN" not in os.environ and "GENTLY_HOSTS" not in os.environ\n'
                '    assert os.environ["WRANGLER_LOG"] == "none"\n'
                '    assert not Path(os.environ["FIXTURE_DIR"], "watch.pid").exists()\n'
                '    assert step == "schema" or Path(os.environ["FIXTURE_DIR"], "schema").exists()\n'
                '    Path(os.environ["FIXTURE_DIR"], step).touch()\n'
                '    raise SystemExit(1 if os.environ.get(f"FIXTURE_{step.upper()}_INVALID") else 0)\n') + source
        path.write_text(f"#!{sys.executable}\n{source}")
        path.chmod(0o755)
        return path

    def launch(self, path, code=0):
        result = subprocess.run([str(path)], cwd=self.root, env=self.env,
            capture_output=True, text=True, timeout=10)
        self.assertEqual(result.returncode, code, result.stderr)
        self.assertNotIn("synthetic-fixture-only", result.stdout + result.stderr)
        return result

    def assert_stopped(self, name):
        pid = int((self.root / name).read_text())
        for _ in range(100):
            try:
                os.kill(pid, 0)
            except ProcessLookupError:
                return
            time.sleep(0.01)
        self.fail(f"synthetic child {name} remains running")

    def cleanup_pid(self, name):
        path = self.root / name
        if path.exists():
            try:
                os.kill(int(path.read_text()), 9)
            except ProcessLookupError:
                pass

    def test_direct_launch_supervises_both_children(self):
        result = self.launch(self.repo / "scripts/collector-local")
        self.assertIn("collector exited with status 0", result.stderr)
        self.assertTrue((self.root / "schema").exists())
        self.assertTrue((self.root / "migrations").exists())
        self.assert_stopped("watch.pid")
        self.assert_stopped("collector.pid")

    def test_schema_failure_starts_no_services(self):
        self.env["FIXTURE_SCHEMA_INVALID"] = "1"
        result = self.launch(self.repo / "scripts/collector-local", 1)
        self.assertIn("Cannot apply worker/schema.sql to local D1", result.stderr)
        self.assertFalse((self.root / "watch.pid").exists())
        self.assertFalse((self.root / "collector.pid").exists())
        self.assertFalse((self.root / "migrations").exists())

    def test_migration_failure_starts_no_services(self):
        self.env["FIXTURE_MIGRATIONS_INVALID"] = "1"
        result = self.launch(self.repo / "scripts/collector-local", 1)
        self.assertIn("Cannot apply worker/migrations to local D1", result.stderr)
        self.assertFalse((self.root / "watch.pid").exists())
        self.assertFalse((self.root / "collector.pid").exists())

    def test_relative_symlink_chain_resolves_repository(self):
        first = self.bin / "gently-collector"
        first.symlink_to("../repo with spaces/scripts/collector-local")
        second = self.bin / "alias"
        second.symlink_to("gently-collector")
        self.launch(second)
        self.assert_stopped("watch.pid")

    def test_exporter_failure_stops_collector(self):
        self.executable("gently", 'import os,time\nfrom pathlib import Path\n'
            'while not Path(os.environ["FIXTURE_DIR"],"collector.pid").exists(): time.sleep(0.01)\n'
            'raise SystemExit(7)\n')
        self.executable("node", 'import os, time\nfrom pathlib import Path\n'
            'Path(os.environ["FIXTURE_DIR"], "collector.pid").write_text(str(os.getpid()))\n'
            'time.sleep(60)\n')
        result = self.launch(self.repo / "scripts/collector-local", 7)
        self.assertIn("exporter exited with status 7", result.stderr)
        self.assert_stopped("collector.pid")

    def test_collector_signal_reports_service_and_conventional_exit_code(self):
        self.executable("node", 'import os, signal, time\n'
            'time.sleep(0.3)\nos.kill(os.getpid(), signal.SIGTERM)\n')
        result = self.launch(self.repo / "scripts/collector-local", 143)
        self.assertIn("collector exited after signal SIGTERM (15)", result.stderr)
        self.assert_stopped("watch.pid")

    def test_missing_dependency_never_unlocks(self):
        self.wrangler.unlink()
        result = self.launch(self.repo / "scripts/collector-local", 1)
        self.assertIn("Install collector dependencies", result.stderr)
        self.assertFalse((self.root / "unlocked").exists())

    def test_missing_token_is_provider_neutral(self):
        self.env.pop("GENTLY_TOKEN")
        result = self.launch(self.repo / "scripts/collector-local", 1)
        self.assertIn("GENTLY_TOKEN", result.stderr)
        self.assertNotIn("agent-secrets", result.stderr)
        self.assertFalse((self.root / "watch.pid").exists())

    def test_preflight_checks_dependencies_without_credentials_or_services(self):
        self.env.pop("GENTLY_TOKEN")
        result = subprocess.run([str(self.repo / "scripts/collector-local"), "--check"],
            cwd=self.root, env=self.env, capture_output=True, text=True, timeout=10)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertFalse((self.root / "watch.pid").exists())
        self.assertFalse((self.root / "collector.pid").exists())
        self.assertFalse((self.root / "schema").exists())
        self.assertFalse((self.root / "migrations").exists())
        self.assertTrue((self.root / "checked").exists())

    def test_attach_launcher_runs_only_exporter(self):
        self.executable("gently", 'import os, sys\n'
            'assert sys.argv[1:] == ["export", "--watch", "--serve-queries", "--preserve-backlog"]\n'
            'assert os.environ.get("GENTLY_TOKEN") == "synthetic-fixture-only"\n')
        self.launch(self.repo / "scripts/export-local")
        self.assertFalse((self.root / "collector.pid").exists())

    def broker_identity(self, mode=0o600):
        path = self.root / "reader identity.age"
        path.write_text("synthetic reader identity\n")
        path.chmod(mode)
        self.env["GENTLY_BROKER_IDENTITY"] = str(path)
        return path

    def test_broker_identity_is_inherited_as_a_private_descriptor(self):
        self.broker_identity()
        self.executable("gently", 'import os, sys, time\nfrom pathlib import Path\n'
            'assert sys.argv[1:6] == ["export", "--watch", "--serve-queries", "--preserve-backlog", "--identity-fd"]\n'
            'descriptor = int(sys.argv[6])\n'
            'assert descriptor >= 3 and len(sys.argv) == 7\n'
            'assert "GENTLY_BROKER_IDENTITY" not in os.environ\n'
            'assert os.read(descriptor, 64) == b"synthetic reader identity\\n"\n'
            'Path(os.environ["FIXTURE_DIR"], "watch.pid").write_text(str(os.getpid()))\n'
            'time.sleep(60)\n')
        self.launch(self.repo / "scripts/collector-local")
        self.assert_stopped("watch.pid")
        self.assert_stopped("collector.pid")

    def test_shared_broker_identity_file_fails_closed_before_any_service(self):
        self.broker_identity(mode=0o644)
        result = self.launch(self.repo / "scripts/collector-local", 1)
        self.assertIn("GENTLY_BROKER_IDENTITY must name", result.stderr)
        self.assertFalse((self.root / "schema").exists())
        self.assertFalse((self.root / "watch.pid").exists())
        self.assertFalse((self.root / "collector.pid").exists())

    def test_attach_launcher_inherits_broker_identity(self):
        self.broker_identity()
        self.executable("gently", 'import os, sys\n'
            'assert sys.argv[1:6] == ["export", "--watch", "--serve-queries", "--preserve-backlog", "--identity-fd"]\n'
            'assert "GENTLY_BROKER_IDENTITY" not in os.environ\n'
            'assert os.read(int(sys.argv[6]), 64) == b"synthetic reader identity\\n"\n')
        self.launch(self.repo / "scripts/export-local")
        self.assertFalse((self.root / "collector.pid").exists())

    def test_vault_reader_identity_becomes_a_private_descriptor_and_leaves_every_environment(self):
        self.env["GENTLY_READER_IDENTITY"] = "synthetic-reader-identity-line"
        self.executable("gently", 'import os, sys, time\nfrom pathlib import Path\n'
            'assert "GENTLY_READER_IDENTITY" not in os.environ\n'
            'assert sys.argv[1:6] == ["export", "--watch", "--serve-queries", "--preserve-backlog", "--identity-fd"]\n'
            'assert os.read(int(sys.argv[6]), 64) == b"synthetic-reader-identity-line\\n"\n'
            'Path(os.environ["FIXTURE_DIR"], "watch.pid").write_text(str(os.getpid()))\n'
            'time.sleep(60)\n')
        self.executable("node", 'import os, sys, time\nfrom pathlib import Path\n'
            'assert "GENTLY_READER_IDENTITY" not in os.environ\n'
            'Path(os.environ["FIXTURE_DIR"], "collector.pid").write_text(str(os.getpid()))\n'
            'time.sleep(0.3)\n')
        result = self.launch(self.repo / "scripts/collector-local")
        self.assertNotIn("synthetic-reader-identity-line", result.stdout + result.stderr)
        self.assert_stopped("watch.pid")
        self.assert_stopped("collector.pid")

    def test_vault_reader_identity_also_feeds_the_attach_launcher(self):
        self.env["GENTLY_READER_IDENTITY"] = "synthetic-reader-identity-line"
        self.executable("gently", 'import os, sys\n'
            'assert "GENTLY_READER_IDENTITY" not in os.environ\n'
            'assert sys.argv[5] == "--identity-fd"\n'
            'assert os.read(int(sys.argv[6]), 64) == b"synthetic-reader-identity-line\\n"\n')
        self.launch(self.repo / "scripts/export-local")

    def test_two_reader_identity_sources_fail_closed_before_any_service(self):
        self.broker_identity()
        self.env["GENTLY_READER_IDENTITY"] = "synthetic-reader-identity-line"
        result = self.launch(self.repo / "scripts/collector-local", 1)
        self.assertIn("not both", result.stderr)
        self.assertFalse((self.root / "schema").exists())
        self.assertFalse((self.root / "watch.pid").exists())

    def test_attach_preflight_checks_config_without_credentials(self):
        self.env.pop("GENTLY_TOKEN")
        result = subprocess.run([str(self.repo / "scripts/export-local"), "--check"],
            cwd=self.root, env=self.env, capture_output=True, text=True, timeout=10)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue((self.root / "checked").exists())
        self.assertFalse((self.root / "watch.pid").exists())

    def test_launch_uses_resolved_config_namespace_and_state(self):
        self.env.pop("GENTLY_TENANT_ID")
        self.env.pop("GENTLY_DEVICE_ID")
        self.env["FIXTURE_PUBLIC_SETUP"] = json.dumps({
            "collector_url": "https://fixture.invalid", "state_dir": str(self.root / "custom state"),
            "tenant_id": "configured-tenant", "device_id": "configured-device",
        })
        self.launch(self.repo / "scripts/collector-local")
        self.assert_stopped("watch.pid")

    def test_invalid_config_starts_no_services(self):
        self.env["FIXTURE_CONFIG_INVALID"] = "1"
        self.launch(self.repo / "scripts/collector-local", 1)
        self.assertFalse((self.root / "watch.pid").exists())
        self.assertFalse((self.root / "collector.pid").exists())

    def test_invalid_capture_policy_fails_preflight_without_credentials(self):
        self.env.pop("GENTLY_TOKEN")
        self.env["FIXTURE_CHECK_INVALID"] = "1"
        result = subprocess.run([str(self.repo / "scripts/collector-local"), "--check"],
            cwd=self.root, env=self.env, capture_output=True, text=True, timeout=10)
        self.assertEqual(result.returncode, 1)
        self.assertFalse((self.root / "watch.pid").exists())
        self.assertFalse((self.root / "collector.pid").exists())

    def descendant_node(self, parent_source):
        child = ('import os,signal,time;from pathlib import Path;'
            'signal.signal(signal.SIGTERM,signal.SIG_IGN);'
            'Path(os.environ["FIXTURE_DIR"],"descendant.pid").write_text(str(os.getpid()));'
            'time.sleep(60)')
        self.addCleanup(self.cleanup_pid, "descendant.pid")
        self.executable("node", 'import os,signal,subprocess,sys,time\nfrom pathlib import Path\n'
            f'subprocess.Popen([sys.executable,"-c",{child!r}],stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL)\n'
            'while not Path(os.environ["FIXTURE_DIR"],"descendant.pid").exists(): time.sleep(0.01)\n'
            + parent_source)

    def test_exited_collector_parent_does_not_leave_a_descendant(self):
        self.descendant_node('raise SystemExit(0)\n')
        self.launch(self.repo / "scripts/collector-local")
        self.assert_stopped("descendant.pid")

    def test_stubborn_descendant_is_killed_with_failed_companion(self):
        self.executable("gently", 'import os,time\nfrom pathlib import Path\n'
            'while not Path(os.environ["FIXTURE_DIR"],"descendant.pid").exists(): time.sleep(0.01)\n'
            'raise SystemExit(7)\n')
        self.descendant_node('signal.signal(signal.SIGTERM,signal.SIG_IGN)\ntime.sleep(60)\n')
        self.launch(self.repo / "scripts/collector-local", 7)
        self.assert_stopped("descendant.pid")

    def test_interrupt_stops_both_services_cleanly(self):
        self.executable("node", 'import os,time\nfrom pathlib import Path\n'
            'Path(os.environ["FIXTURE_DIR"],"collector.pid").write_text(str(os.getpid()))\n'
            'time.sleep(60)\n')
        process = subprocess.Popen([str(self.repo / "scripts/collector-local")],
            cwd=self.root, env=self.env, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        self.addCleanup(lambda: process.kill() if process.poll() is None else None)
        deadline = time.monotonic() + 5
        while not all((self.root / name).exists() for name in ["watch.pid", "collector.pid"]):
            self.assertLess(time.monotonic(), deadline, "synthetic services did not start")
            time.sleep(0.01)
        process.send_signal(__import__("signal").SIGINT)
        stdout, stderr = process.communicate(timeout=10)
        self.assertEqual(process.returncode, 0, stderr)
        self.assertNotIn(b"synthetic-fixture-only", stdout + stderr)
        self.assert_stopped("watch.pid")
        self.assert_stopped("collector.pid")

    def test_sighup_stops_both_services_without_orphans(self):
        self.executable("node", 'import os,time\nfrom pathlib import Path\n'
            'Path(os.environ["FIXTURE_DIR"],"collector.pid").write_text(str(os.getpid()))\n'
            'time.sleep(60)\n')
        process = subprocess.Popen([str(self.repo / "scripts/collector-local")],
            cwd=self.root, env=self.env, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        self.addCleanup(lambda: process.kill() if process.poll() is None else None)
        deadline = time.monotonic() + 5
        while not all((self.root / name).exists() for name in ["watch.pid", "collector.pid"]):
            self.assertLess(time.monotonic(), deadline, "synthetic services did not start")
            time.sleep(0.01)
        process.send_signal(__import__("signal").SIGHUP)
        stdout, stderr = process.communicate(timeout=10)
        self.assertEqual(process.returncode, 0, stderr)
        self.assertNotIn(b"synthetic-fixture-only", stdout + stderr)
        self.assert_stopped("watch.pid")
        self.assert_stopped("collector.pid")

    def test_duplicate_launch_fails_fast_and_replace_bounces_cleanly(self):
        self.executable("node", 'import os,time\nfrom pathlib import Path\n'
            'Path(os.environ["FIXTURE_DIR"],"collector.pid").write_text(str(os.getpid()))\n'
            'time.sleep(60)\n')
        first = subprocess.Popen([str(self.repo / "scripts/collector-local")],
            cwd=self.root, env=self.env, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        self.addCleanup(lambda: first.kill() if first.poll() is None else None)
        deadline = time.monotonic() + 5
        while not all((self.root / name).exists() for name in ["watch.pid", "collector.pid"]):
            self.assertLess(time.monotonic(), deadline, "first supervisor did not start")
            time.sleep(0.01)
        first_watch_pid = int((self.root / "watch.pid").read_text())
        first_collector_pid = int((self.root / "collector.pid").read_text())

        # Bare second launch fails fast without harming the running supervisor.
        second = subprocess.run([str(self.repo / "scripts/collector-local")],
            cwd=self.root, env=self.env, capture_output=True, text=True, timeout=10)
        self.assertEqual(second.returncode, 1)
        self.assertIn("--replace", second.stderr)
        self.assertIsNone(first.poll())

        # Explicit --replace stops the previous supervisor + children and starts fresh.
        (self.root / "watch.pid").unlink()
        (self.root / "collector.pid").unlink()
        replacement = subprocess.Popen([str(self.repo / "scripts/collector-local"), "--replace"],
            cwd=self.root, env=self.env, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        self.addCleanup(lambda: replacement.kill() if replacement.poll() is None else None)
        first_out, first_err = first.communicate(timeout=10)
        self.assertEqual(first.returncode, 0, first_err)
        self.assertNotIn(b"synthetic-fixture-only", first_out + first_err)
        for old_pid in (first_watch_pid, first_collector_pid):
            with self.assertRaises(ProcessLookupError):
                os.kill(old_pid, 0)
        deadline = time.monotonic() + 5
        while not all((self.root / name).exists() for name in ["watch.pid", "collector.pid"]):
            self.assertLess(time.monotonic(), deadline, "replacement supervisor did not start")
            time.sleep(0.01)
        self.assertNotEqual(int((self.root / "watch.pid").read_text()), first_watch_pid)
        replacement.send_signal(__import__("signal").SIGTERM)
        _, rep_err = replacement.communicate(timeout=10)
        self.assertEqual(replacement.returncode, 0, rep_err)
        self.assert_stopped("watch.pid")
        self.assert_stopped("collector.pid")

    def test_symlink_collector_lock_is_refused(self):
        runtime_dir = self.home / ".gently/tenants/personal/devices/fixture-host"
        runtime_dir.mkdir(parents=True)
        target = self.root / "unrelated"
        target.write_text("keep")
        (runtime_dir / "collector.lock").symlink_to(target)
        result = self.launch(self.repo / "scripts/collector-local", 1)
        self.assertIn("lock path", result.stderr)
        self.assertEqual(target.read_text(), "keep")

    def test_supervisor_lock_and_env_hardening(self):
        import fcntl
        import importlib.util
        import signal
        from unittest import mock

        spec = importlib.util.spec_from_file_location(
            "collector_supervise",
            REPO / "scripts" / "collector-supervise.py",
        )
        sup = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(sup)

        runtime_dir = self.home / ".gently/tenants/personal/devices/fixture-host"
        runtime_dir.mkdir(parents=True)
        proc = subprocess.Popen(["sleep", "5"])
        try:
            with open(runtime_dir / "collector.lock", "w+") as f:
                fcntl.flock(f.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
                f.write(f"{proc.pid}\n")
                f.flush()
                setup = {
                    "state_dir": str(self.home / ".gently"),
                    "tenant_id": "personal",
                    "device_id": "fixture-host",
                }
                with mock.patch("os.kill") as mocked_kill:
                    with self.assertRaises(RuntimeError) as ctx:
                        sup.acquire_supervisor_lock(setup, replace=True)
                    self.assertIn("refusing --replace", str(ctx.exception))
                    mocked_kill.assert_not_called()
        finally:
            proc.terminate()
            proc.wait(timeout=2)

        with mock.patch("os.killpg", side_effect=PermissionError("denied")):
            dummy = type("Child", (), {"pid": 999999})()
            sup.signal_group(dummy, signal.SIGTERM)

        with mock.patch.dict(os.environ, {"GENTLY_HOSTS": "secret", "GENTLY_RAW_IDENTITY": "AGE-SECRET"}, clear=False):
            seen_envs = []

            def fake_run(cmd, env=None, **_kwargs):
                seen_envs.append(dict(env or {}))
                return type("Res", (), {
                    "returncode": 0,
                    "stdout": json.dumps({
                        "collector_url": "http://127.0.0.1:8787",
                        "state_dir": str(self.home / ".gently"),
                        "tenant_id": "personal",
                        "device_id": "fixture-host",
                    }),
                })()

            with mock.patch.object(sup.subprocess, "run", side_effect=fake_run):
                sup.public_setup("gently")
            self.assertNotIn("GENTLY_HOSTS", seen_envs[0])
            self.assertNotIn("GENTLY_RAW_IDENTITY", seen_envs[0])

        key_file = self.root / "reader.key"
        key_file.write_text("AGE-SECRET-KEY-TEST\n")
        os.chmod(key_file, 0o600)
        with mock.patch.dict(os.environ, {"GENTLY_BROKER_IDENTITY": str(key_file)}, clear=False):
            fd = sup.broker_identity_descriptor()
            self.assertIsNotNone(fd)
            self.assertGreaterEqual(fd, 3)
            os.close(fd)

        euid = os.geteuid()
        with mock.patch("pathlib.Path.exists", return_value=False):
            with mock.patch.object(sup.subprocess, "run", return_value=mock.Mock(returncode=0, stdout=f"{euid} grep /usr/bin/python3 collector-supervise.py\n")):
                self.assertFalse(sup._pid_is_collector_supervisor(12345))
            with mock.patch.object(sup.subprocess, "run", return_value=mock.Mock(returncode=0, stdout=f"{euid} python3 -u -c collector-supervise.py\n")):
                self.assertFalse(sup._pid_is_collector_supervisor(12345))
            with mock.patch.object(sup.subprocess, "run", return_value=mock.Mock(returncode=0, stdout=f"{euid} python3 other.py collector-supervise.py\n")):
                self.assertFalse(sup._pid_is_collector_supervisor(12345))
            with mock.patch.object(sup.subprocess, "run", return_value=mock.Mock(returncode=0, stdout=f"{euid} python3 other.py /repo/scripts/collector-supervise.py\n")):
                self.assertFalse(sup._pid_is_collector_supervisor(12345))
            with mock.patch.object(sup.subprocess, "run", return_value=mock.Mock(returncode=0, stdout=f"{euid} python3 -um unittest /repo/scripts/collector-supervise.py\n")):
                self.assertFalse(sup._pid_is_collector_supervisor(12345))
            with mock.patch.object(sup.subprocess, "run", return_value=mock.Mock(returncode=0, stdout=f"{euid} python3 -uc collector-supervise.py\n")):
                self.assertFalse(sup._pid_is_collector_supervisor(12345))
            with mock.patch.object(sup.subprocess, "run", return_value=mock.Mock(returncode=0, stdout=f"{euid} python3 /usr/local/bin/pytest /repo/scripts/collector-supervise.py\n")):
                self.assertFalse(sup._pid_is_collector_supervisor(12345))
            with mock.patch.object(sup.subprocess, "run", return_value=mock.Mock(returncode=0, stdout=f"{euid} /usr/bin/python3 -u /tmp/repo with spaces/scripts/collector-supervise.py node\n")):
                self.assertTrue(sup._pid_is_collector_supervisor(12345))

        self.assertTrue(sup._argv_is_python_script(["/Users/a b/python3", "-uW", "ignore", "/repo with spaces/collector-supervise.py"], "collector-supervise.py"))
        self.assertFalse(sup._argv_is_python_script(["/usr/bin/python3", "-um", "unittest", "/repo/collector-supervise.py"], "collector-supervise.py"))
        self.assertFalse(sup._argv_is_python_script(["/usr/bin/python3", "-mhttp.server", "/repo/collector-supervise.py"], "collector-supervise.py"))


if __name__ == "__main__":
    unittest.main()
