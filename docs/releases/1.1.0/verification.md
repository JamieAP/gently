# 1.1.0 release verification

Public-safe evidence for the gates in [Release verification](../../guides/releasing.md).
Runtime paths, identifiers and captured values are redacted or synthetic.
Source: the `1.1.0` tree on `main` (pending exact-tree CI, policy check, tag, and release workflow evidence).

## Gates

| Gate | Status | Evidence |
| --- | --- | --- |
| Repository policy `--plan` and `--check` on the final `main` | Pending | To be verified against the pushed `1.1.0` `main` commit |
| Local suite (`scripts/ci-validate.py`) | Passed 2026-12-10 | macOS arm64: all 41 validation tasks passed in `58.69s` (25 Rust test binaries, doc-tests, `clippy -D warnings`, Worker tests + typecheck, Docs tests + build, and 13 Python suites), plus `acceptance-local.py` (all 10 checkpoints). Local tools: `rustc 1.99.0`, Node `v26.10.0`, Python `3.15.2` (outside the supported channels, so CI is the supported-tool record) |
| Exact-tree CI, Mac and Linux (`code`) | Pending | To be recorded from `main` push run |
| Native evidence, Codex CLI | Passed 2026-12-10 | `codex-cli 0.175.0` against `gently 1.1.0`; see below |
| Native evidence, Codex desktop coding | Not rerun on this tree | Last checked 2026-10-05/06 on the compatibility build ([compatibility](../../reference/compatibility.md)); `scripts/native-evidence.py --surface desktop` reruns it |
| Native evidence, Claude Code CLI | Passed 2026-12-10 | `2.1.341 (Claude Code)` against `gently 1.1.0`; see below |
| Native evidence, Claude desktop coding | Not rerun on this tree | As for Codex desktop |
| Locked npm audit (`worker`, `docs`) | Passed 2026-12-10 | `scripts/npm-audit.py`: 0 advisories across 210 Worker and 7 Docs locked dependencies (local check; CI verifies on the final commit) |
| Locked Rust audit | Passed 2026-12-10 | See below (local check; CI verifies on the final commit) |
| Release artifacts, checksums, provenance, install/upgrade/recovery | Pending | Pre-release local `package` and `v1.0.0 -> 1.1.0` `upgrade` passed; awaiting `release.yml` run |
| Version, tag and CHANGELOG agree | Passed local pre-check | `release-check.py version --tag v1.1.0`: workspace `1.1.0`, `## [1.1.0] - 2026-12-10` |

## Rust dependency audit

`scripts/rust-audit.py` with cargo-audit `0.22.2` on macOS arm64 (`2026-12-10`):
1 finding (`unmaintained 1`, `0 failing`, `1 reviewed exception`) in `384` locked
crates against `1640` RustSec advisories (database `b6bd079d7ce4`, updated
`2026-12-10T09:44:54+01:00`). Reviewed exception: `RUSTSEC-2026-0374` (`basic-toml`
`0.1.10`, compile-time `i18n-config` dependency from `age 0.13.0`), expiring
`2027-03-01` in `audit-allowlist.json`. Earlier CI run `48572691637` flagged
`RUSTSEC-2026-0662` and yanked `p521 0.14.0`, resolved in `03ef463` by updating
`p521` to `0.14.1`.

## Upgrade and recovery, pre-release check

On macOS arm64 (`2026-12-10`), `scripts/release-check.py upgrade` with a build of
`v1.0.0` as the previous version and the path-remapped `1.1.0` binary: 6 synthetic
envelopes queued by `v1.0.0` survived replacement at the same path, 1 more was
queued by `1.1.0`, a backup restored all 7 into a fresh namespace, a second restore
was refused, and uninstall removed both harness registrations. The release workflow
repeats this on both platforms against the published archives.

## Native coding-agent evidence

`scripts/native-evidence.py` on macOS arm64, `2026-12-10`, with synthetic
sessions in isolated state, an enrolled software reader, and an ephemeral local
Wrangler/D1 collector against `gently 1.1.0`. Each run required keyless export of
every envelope and encrypted value, tenant and capability rejection, reader
decryption of the prompt (`spans --raw`), and no plaintext canary in local state,
D1, or collector output.

| Surface | Agent version | Native hook receipts | Agent's MCP call | Encrypted values | Result |
| --- | --- | --- | --- | --- | --- |
| Claude Code CLI | `2.1.341 (Claude Code)` | `PostToolUse`, `PreToolUse`, `SessionEnd`, `SessionStart`, `Stop`, `UserPromptSubmit` (`32` registered) | `mcp__gently__list_traces` | `11` | Pass |
| Codex CLI | `codex-cli 0.175.0` | `PostToolUse`, `PreToolUse`, `SessionEnd`, `SessionStart`, `Stop`, `UserPromptSubmit` (`13` registered) | `mcp__gently__list_traces` | `12` | Pass |

The Codex CLI run used `--dangerously-bypass-hook-trust` for these vetted hooks,
so it does not exercise hook trust. The desktop surfaces were not rerun on this
tree; this release does not claim fresh desktop evidence.
