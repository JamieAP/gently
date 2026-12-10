#!/usr/bin/env python3
"""Two-phase parallel CI validator preserving full test, clippy, Worker, Docs, and Python coverage."""

import concurrent.futures
import glob
import json
import os
from pathlib import Path
import subprocess
import sys
import time

REPO = Path(__file__).resolve().parents[1]
HEAVY_RUST_BINS = (
    "gently_raw",
    "mcp",
    "raw",
    "gently",
    "gently_store",
    "hook",
    "semantic",
    "service",
)
HEAVY_PY_MODULES = (
    "scripts/test_usage_backfill.py",
    "scripts/test_public_repo_sanity.py",
    "scripts/test_collector_local.py",
    "scripts/test_usage_completeness.py",
    "scripts/test_usage_rollups.py",
    "scripts/test_semantic_worker.py",
)


def _run_checked_stream(cmd, cwd):
    """Run one command synchronously while streaming output on failure."""
    t0 = time.monotonic()
    proc = subprocess.run(
        cmd,
        cwd=cwd,
        capture_output=True,
        text=True,
        stdin=subprocess.DEVNULL,
        check=False,
    )
    return proc.returncode, time.monotonic() - t0, proc.stdout, proc.stderr


def _compile_rust():
    """Compile all workspace test binaries, record executables, and uplift target/debug/gently."""
    t0 = time.monotonic()
    proc = subprocess.Popen(
        ["cargo", "test", "--locked", "--no-run", "--message-format=json"],
        cwd=REPO,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        stdin=subprocess.DEVNULL,
        text=True,
    )
    bins = []
    seen_exes = set()
    for line in proc.stdout:
        line = line.strip()
        if not line:
            continue
        try:
            msg = json.loads(line)
        except ValueError:
            continue
        if msg.get("reason") != "compiler-artifact":
            continue
        profile = msg.get("profile") or {}
        exe = msg.get("executable")
        if profile.get("test") is not True or not isinstance(exe, str) or not exe:
            continue
        if exe in seen_exes:
            continue
        seen_exes.add(exe)
        target = msg.get("target") or {}
        bins.append({
            "name": target.get("name") or Path(exe).name,
            "kind": ",".join(target.get("kind") or []),
            "manifest_path": msg.get("manifest_path") or str(REPO / "Cargo.toml"),
            "executable": exe,
        })
    stderr = proc.stderr.read()
    code = proc.wait()
    if code != 0:
        return code, time.monotonic() - t0, "", stderr, []

    build_code, _, build_out, build_err = _run_checked_stream(
        ["cargo", "build", "--locked", "--bin", "gently", "--tests"],
        REPO,
    )
    elapsed = time.monotonic() - t0
    if build_code != 0:
        return build_code, elapsed, build_out, stderr + build_err, []
    return 0, elapsed, "", stderr + build_err, bins


def _run_sequence(label, steps, base_env):
    """Execute one or more commands sequentially inside a single worker slot."""
    t0 = time.monotonic()
    out_chunks = []
    err_chunks = []
    for cmd, cwd, extra_env in steps:
        env = dict(base_env)
        if extra_env:
            env.update(extra_env)
        proc = subprocess.run(
            cmd,
            cwd=cwd,
            env=env,
            capture_output=True,
            text=True,
            stdin=subprocess.DEVNULL,
            start_new_session=True,
            check=False,
        )
        if proc.stdout:
            out_chunks.append(proc.stdout)
        if proc.stderr:
            err_chunks.append(proc.stderr)
        if proc.returncode != 0:
            return (
                label,
                proc.returncode,
                time.monotonic() - t0,
                "".join(out_chunks),
                "".join(err_chunks),
            )
    return label, 0, time.monotonic() - t0, "".join(out_chunks), "".join(err_chunks)


def main():
    total_t0 = time.monotonic()

    # Phase 0: fast formatting check before compiling anything.
    fmt_code, fmt_elapsed, fmt_out, fmt_err = _run_checked_stream(
        ["cargo", "fmt", "--all", "--", "--check"],
        REPO,
    )
    print(f"{'OK' if fmt_code == 0 else f'FAIL({fmt_code})':8s} {fmt_elapsed:5.2f}s cargo fmt --all -- --check")
    if fmt_code != 0:
        if fmt_out:
            print(fmt_out, end="")
        if fmt_err:
            print(fmt_err, end="", file=sys.stderr)
        return fmt_code

    # Phase 1: compile Rust test targets + CLI binary concurrently with disk-bound npm ci.
    phase1_t0 = time.monotonic()
    with concurrent.futures.ThreadPoolExecutor(max_workers=3) as pool:
        fut_rust = pool.submit(_compile_rust)
        fut_worker_ci = pool.submit(
            _run_checked_stream,
            ["npm", "ci", "--ignore-scripts"],
            REPO / "worker",
        )
        fut_docs_ci = pool.submit(
            _run_checked_stream,
            ["npm", "ci", "--prefix", "docs", "--ignore-scripts"],
            REPO,
        )

    rust_code, rust_elapsed, rust_out, rust_err, rust_bins = fut_rust.result()
    wci_code, wci_elapsed, wci_out, wci_err = fut_worker_ci.result()
    dci_code, dci_elapsed, dci_out, dci_err = fut_docs_ci.result()

    print(f"{'OK' if wci_code == 0 else f'FAIL({wci_code})':8s} {wci_elapsed:5.2f}s worker npm ci")
    print(f"{'OK' if dci_code == 0 else f'FAIL({dci_code})':8s} {dci_elapsed:5.2f}s docs npm ci")
    print(f"{'OK' if rust_code == 0 else f'FAIL({rust_code})':8s} {rust_elapsed:5.2f}s rust compile + cli bin ({len(rust_bins)} test bins)")

    phase1_failed = False
    for code, out, err in (
        (wci_code, wci_out, wci_err),
        (dci_code, dci_out, dci_err),
        (rust_code, rust_out, rust_err),
    ):
        if code != 0:
            phase1_failed = True
            if out:
                print(out, end="")
            if err:
                print(err, end="", file=sys.stderr)
    if phase1_failed:
        return 1

    phase1_elapsed = time.monotonic() - phase1_t0
    gently_bin = (REPO / "target/debug/gently").resolve()
    if not gently_bin.is_file():
        print(f"error: expected CLI binary at {gently_bin}", file=sys.stderr)
        return 1
    if len(rust_bins) < 20:
        print(f"error: expected at least 20 Rust test binaries, found {len(rust_bins)}", file=sys.stderr)
        return 1

    # Phase 2: run all compiled Rust tests, doc-tests+clippy, Worker, Docs, and Python suites in parallel.
    heavy_rank = {name: i for i, name in enumerate(HEAVY_RUST_BINS)}
    sorted_bins = sorted(
        rust_bins,
        key=lambda b: (heavy_rank.get(b["name"], len(HEAVY_RUST_BINS)), b["name"], b["executable"]),
    )

    py_modules = sorted(glob.glob("scripts/test_*.py", root_dir=REPO))
    if len(py_modules) < 10:
        print(f"error: expected at least 10 Python test modules, found {len(py_modules)}", file=sys.stderr)
        return 1
    ordered_py = [m for m in HEAVY_PY_MODULES if m in py_modules] + [
        m for m in py_modules if m not in HEAVY_PY_MODULES
    ]

    rust_test_threads = str(max(2, (os.cpu_count() or 2) // 2))
    rust_tasks = []
    for item in sorted_bins:
        manifest_dir = Path(item["manifest_path"]).parent
        crate_rel = manifest_dir.relative_to(REPO)
        label = f"rust:{crate_rel}:{item['name']}"
        rust_tasks.append((
            label,
            [(
                [item["executable"]],
                manifest_dir,
                {
                    "CARGO_MANIFEST_DIR": str(manifest_dir),
                    "CARGO_BIN_EXE_gently": str(gently_bin),
                    "RUST_TEST_THREADS": rust_test_threads,
                },
            )],
        ))

    tasks = []
    # Front-load the Cargo-locked doc+clippy stream (longest single task on CI)
    # and heaviest Rust/Worker/Python suites at t=0 of Phase 2.
    heavy_count = sum(1 for item in sorted_bins if item["name"] in heavy_rank)
    tasks.append((
        "cargo:doc+clippy",
        [
            (["cargo", "test", "--locked", "--doc"], REPO, None),
            (["cargo", "clippy", "--locked", "--all-targets", "--", "-D", "warnings"], REPO, None),
        ],
    ))
    tasks.extend(rust_tasks[:heavy_count])
    tasks.append((
        "worker:test+typecheck",
        [
            (["npm", "test"], REPO / "worker", None),
            (["npm", "run", "typecheck"], REPO / "worker", None),
        ],
    ))
    for mod in ordered_py[:len(HEAVY_PY_MODULES)]:
        tasks.append((mod, [([sys.executable, "-m", "unittest", mod], REPO, None)]))
    tasks.append((
        "docs:test+build",
        [
            (["npm", "test", "--prefix", "docs"], REPO, None),
            (["npm", "run", "--prefix", "docs", "build"], REPO, None),
        ],
    ))
    tasks.extend(rust_tasks[heavy_count:])
    for mod in ordered_py[len(HEAVY_PY_MODULES):]:
        tasks.append((mod, [([sys.executable, "-m", "unittest", mod], REPO, None)]))

    max_workers = max(4, min(6, (os.cpu_count() or 2) + 1))
    base_env = dict(os.environ)
    phase2_t0 = time.monotonic()
    results = []
    with concurrent.futures.ThreadPoolExecutor(max_workers=max_workers) as pool:
        futs = [pool.submit(_run_sequence, label, steps, base_env) for label, steps in tasks]
        for fut in futs:
            results.append(fut.result())

    failed = False
    for label, code, elapsed, stdout, stderr in results:
        status = "OK" if code == 0 else f"FAIL({code})"
        print(f"{status:8s} {elapsed:5.2f}s {label}")
        if code != 0:
            failed = True
            if stdout:
                print(stdout, end="")
            if stderr:
                print(stderr, end="", file=sys.stderr)

    print(
        f"Phase 1: {phase1_elapsed:.2f}s | "
        f"Phase 2 ({len(tasks)} tasks, workers={max_workers}): {time.monotonic() - phase2_t0:.2f}s | "
        f"Total: {time.monotonic() - total_t0:.2f}s"
    )
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
