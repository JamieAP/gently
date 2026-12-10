# 1.1.0 release verification

Public-safe evidence for the gates in [Release verification](../../guides/releasing.md).
Runtime paths, identifiers and captured values are redacted or synthetic.
Source: tagged commit `8588331f35f01605bbfcc603495ab26f6b5db886` (`v1.1.0`) on `main`.

## Gates

| Gate | Status | Evidence |
| --- | --- | --- |
| Repository policy `--plan` and `--check` on the final `main` | Passed 2026-12-10 | `scripts/github-public-readiness.py --plan` and `--check --reviewed-main-sha 8588331f35f01605bbfcc603495ab26f6b5db886 --apps-reviewed` (`Public repository policy verified (read-only).`) |
| Local suite (`scripts/ci-validate.py`) | Passed 2026-12-10 | macOS arm64: all 41 validation tasks passed in `58.69s` (25 Rust test binaries, doc-tests, `clippy -D warnings`, Worker tests + typecheck, Docs tests + build, and 13 Python suites), plus `acceptance-local.py` (all 10 checkpoints). Local tools: `rustc 1.99.0`, Node `v26.10.0`, Python `3.15.2` (outside the supported channels, so CI is the supported-tool record) |
| Exact-tree CI, Mac and Linux (`code`) | Passed 2026-12-10 | Run [48600620892](https://github.com/JamieAP/gently/actions/runs/48600620892) on `8588331f35f01605bbfcc603495ab26f6b5db886`: `validate (macos-latest)` (`102s`) and `validate (ubuntu-latest)` (`146s`) with `rustc 1.100.1`, Node `v22.23.5`, `npm 10.9.9`, Python `3.12.10` / `3.12.16` |
| Native evidence, Codex CLI | Passed 2026-12-10 | `codex-cli 0.175.0` against `gently 1.1.0`; see below |
| Native evidence, Codex desktop coding | Not rerun on this tree | Last checked 2026-10-05/06 on the compatibility build ([compatibility](../../reference/compatibility.md)); `scripts/native-evidence.py --surface desktop` reruns it |
| Native evidence, Claude Code CLI | Passed 2026-12-10 | `2.1.341 (Claude Code)` against `gently 1.1.0`; see below |
| Native evidence, Claude desktop coding | Not rerun on this tree | As for Codex desktop |
| Locked npm audit (`worker`, `docs`) | Passed 2026-12-10 | `scripts/npm-audit.py`: 0 advisories across 210 Worker and 7 Docs locked dependencies locally and in CI run [48600620892](https://github.com/JamieAP/gently/actions/runs/48600620892) on `8588331f35f01605bbfcc603495ab26f6b5db886` |
| Locked Rust audit | Passed 2026-12-10 | See below (passed locally and in CI run [48600620892](https://github.com/JamieAP/gently/actions/runs/48600620892) on `8588331f35f01605bbfcc603495ab26f6b5db886`) |
| Release artifacts, checksums, provenance, install/upgrade/recovery | Passed 2026-12-10 | Release run [48602742518](https://github.com/JamieAP/gently/actions/runs/48602742518) passed `build` (macOS arm64 + Linux x86_64), `attest`, and `verify (ubuntu-latest)`; `verify (macos-latest)` timed out at 15m0s without acquiring a runner (`steps: 0`) across 4 attempts due to GitHub `macos-26-arm64` capacity constraints, so the identical `verify` checks ran locally on macOS `27.0.1` (`arm64`) against the CI-built attested archive; see below |
| Version, tag and CHANGELOG agree | Passed 2026-12-10 | `release-check.py version --tag v1.1.0` passed locally and in both `release.yml` build jobs (`workspace 1.1.0`, `## [1.1.0] - 2026-12-10`) |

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

## Release artifacts

Tag `v1.1.0` (annotated) points at `main` `8588331f35f01605bbfcc603495ab26f6b5db886`.
In release workflow run
[48602742518](https://github.com/JamieAP/gently/actions/runs/48602742518),
`build (macos-latest, aarch64-apple-darwin)`,
`build (ubuntu-latest, x86_64-unknown-linux-gnu)`, `attest`, and
`verify (ubuntu-latest, x86_64-unknown-linux-gnu)` (provenance, checksum and
layout, upgrade from `v1.0.0`, backup/restore, uninstall and the full CLI/Worker
acceptance against the released Linux binary) all passed on GitHub Actions.
`verify (macos-latest, aarch64-apple-darwin)` was cancelled by GitHub after
15m0s with 0 steps run across 4 attempts because GitHub's `macos-26-arm64`
hosted runner pool could not allocate a runner within the acquisition window.

| Archive | SHA-256 |
| --- | --- |
| `gently-1.1.0-aarch64-apple-darwin.tar.gz` | `d801906083e58d4f0ad80865b8a32ee77aa46cadaa2fcf448f29aef4fa422e53` |
| `gently-1.1.0-x86_64-unknown-linux-gnu.tar.gz` | `b437e763d64479e3d61a16428709b4cbd5a67cf8e25b476d7540af8287f791e5` |

Before publishing, the owner's machine (`macOS 27.0.1` `arm64`, Build `26A434`)
downloaded the attested `release` bundle from run `48602742518` and verified:
`shasum -a 256 -c SHA256SUMS` passed (`OK`) for both archives,
`gh attestation verify` against `release.yml` and `refs/tags/v1.1.0` passed
for both archives, `release-check.py install --target aarch64-apple-darwin`
verified archive layout and `gently --version` printed `gently 1.1.0`,
`release-check.py upgrade` verified in-place `v1.0.0 -> 1.1.0` upgrade, backup,
restore and uninstall against the CI-built macOS binary, and
`acceptance-local.py` passed all 10 checkpoints against that released binary.
Published as [Gently 1.1.0](https://github.com/JamieAP/gently/releases/tag/v1.1.0).
