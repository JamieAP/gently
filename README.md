<p align="center">
  <img src="assets/gently-mark.png" alt="Gently logo" width="84" height="84">
</p>

<h1 align="center">gently</h1>

<p align="center">
  <strong>See your agent's work, one trace at a time.</strong><br>
  Local-first OpenTelemetry tracing, waterfalls, token usage, and MCP queries for<br>
  <strong>Claude Code</strong>, <strong>Codex</strong>, and <strong>Google Antigravity</strong>.
</p>

<p align="center">
  <a href="https://github.com/JamieAP/gently/actions/workflows/ci.yml"><img src="https://github.com/JamieAP/gently/actions/workflows/ci.yml/badge.svg" alt="CI status"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-blue.svg" alt="MIT License"></a>
  <a href="docs/reference/compatibility.md"><img src="https://img.shields.io/badge/harnesses-Claude%20Code%20%C2%B7%20Codex%20%C2%B7%20Antigravity-2f6feb" alt="Supported harnesses"></a>
</p>

<p align="center">
  <a href="#quick-start">Quick start</a> ·
  <a href="#supported-harnesses">Harnesses</a> ·
  <a href="#mcp-server">MCP</a> ·
  <a href="#privacy-and-security">Privacy</a> ·
  <a href="#architecture">Architecture</a> ·
  <a href="docs/README.md">Docs</a>
</p>

---

Gently turns coding-agent lifecycle hooks into structured OpenTelemetry traces of sessions, turns, tool calls, and subagents — stored in a lossless local SQLite outbox and exported to a lightweight Cloudflare Worker + D1 collector (run locally or deployed).

```text
$ gently trace TRACE_ID --waterfall

      dur st  span                      │timeline →                                              │
────────── ─  ──────────────────────────┼────────────────────────────────────────────────────────┤
  1000.0ms ✓  session                   │████████████████████████████████████████████████████████│
   900.0ms ✓    turn:1                  │   ██████████████████████████████████████████████████   │
    20.0ms ✓      Read                  │    █                                                   │
   200.0ms ✗      Bash                  │      ███████████                                       │
   450.0ms ✓      agent:1               │                      █████████████████████████         │
   300.0ms ·        Bash                │                         █████████████████              │

Status: ✓ ok · unset ✗ error ? unknown
```

### Why Gently

| Capability | What it gives you |
| --- | --- |
| **Lossless local capture** | Hooks commit to a private SQLite outbox (`state.db`) and exit `0` cleanly — events queue safely across collector outages without blocking your agent or discarding history. |
| **Turn-by-turn & waterfall debugging** | Inspect multi-day sessions turn by turn (`gently turns`, `gently trace --turn`), render native ASCII waterfalls with integrity checks, or filter spans by tool, status, and duration. |
| **Built-in read-only MCP** | Query your own traces directly from Claude Code, Codex, or Antigravity via `gently mcp`, with local `jq` filtering and tokenless Unix socket delegation. |
| **Token usage & backfill** | Roll up input, cache read/write, output, and reasoning tokens by session, turn, model, agent, or workspace (`gently usage` / `token_usage`), and backfill historical Claude/Codex logs on disk. |
| **Metadata-only by default** | Normal exports carry structure and byte lengths — never prompt or tool text. Opt-in raw capture uses client-side `age` encryption to owner-signed recipient policies. |

---

## Supported harnesses

| | Claude Code | Codex CLI | Google Antigravity |
| --- | --- | --- | --- |
| **Install** | `gently init --claude` | `gently init --codex` | `gently init --antigravity` |
| **Checked version** | `2.1.340` | `0.175.0` | `1.5.27` (CLI / 2.0 / IDE) |
| **Hook events** | 32 observational events | 13 observational events | 6 events (`~/.gemini/config/hooks.json`) |
| **Turn queries & settlement** | Native `prompt_id` + settlement | Native `turn_id` + settlement | Synthetic scoped `turn:<n>` + `Stop` settlement |
| **Token usage & backfill** | Opt-in transcript reader + backfill | `PostModelRequest` (`async`) + backfill | — |
| **MCP registration** | `~/.claude.json` (`claude mcp get gently`) | `~/.codex/config.toml` (`/hooks` trust) | `~/.gemini/config/mcp_config.json` (`agy mcp list`) |

See [Compatibility](docs/reference/compatibility.md) and [Harness hooks](docs/reference/hooks.md) for event mappings, fidelity guarantees, and platform details.

---

## Quick start

### 1. Install the CLI

Download a checksummed [release build](docs/guides/installation-and-recovery.md#install-a-release-build) (macOS Apple silicon or `x86_64` Linux, with build provenance), or build from source with Rust/Cargo:

```sh
git clone https://github.com/JamieAP/gently.git
cd gently
cargo install --path crates/gently-cli --locked
```

### 2. Hook your agent(s)

Initialize whichever coding agents you use (idempotent; preserves existing hooks and settings):

```sh
gently init --claude        # Claude Code (+ enables usage capture in config.toml)
gently init --codex         # Codex CLI (then run /hooks inside Codex to trust entries)
gently init --antigravity   # Antigravity CLI, 2.0, and IDE
```

Restart your agent so it loads the new hooks and `gently` MCP server.

### 3. Start a collector

**Option A — Run locally (no Cloudflare account needed):**

Point `~/.gently/config.toml` at `http://127.0.0.1:8787` (with `prefer_quic = false`, `tenant_id = "personal"`, `device_id = "local"`), install Worker dependencies once, and launch the loopback Worker + local D1 + query-serving export watcher with `GENTLY_TOKEN` supplied by your secret provider:

```sh
cd worker && npm ci --ignore-scripts && cd ..
./scripts/collector-local --check
./scripts/collector-local
```

> [!TIP]
> On Unix, `./scripts/collector-local` automatically enables `--serve-queries`, so tokenless CLI commands and desktop MCP sessions can run read-only queries through the owner-only `query.sock` without copying `GENTLY_TOKEN` into agent configs. See [LOCAL_SETUP.md](LOCAL_SETUP.md) and [Local collector setup](docs/getting-started/local-collector.md).

<details>
<summary><strong>Option B — Deploy to Cloudflare Workers + D1</strong></summary>

Requires Node.js 22+, npm, and a Cloudflare account authenticated with Wrangler:

```sh
cd worker
npm ci --ignore-scripts
npx wrangler d1 create gently
```

Copy the returned `database_id` into `worker/wrangler.toml`, then initialize D1, configure `GENTLY_HOSTS` via your secret provider, and deploy:

```sh
npx wrangler d1 execute gently --remote --file schema.sql
npx wrangler d1 migrations apply gently --remote
npx wrangler secret put GENTLY_HOSTS
npx wrangler deploy
cd ..
```

`GENTLY_HOSTS` is a JSON array of `{token, tenant_id, device_id, capabilities}` entries using distinct credentials per host (`["ingest"]`, `["read"]`, or both). Then set your deployed URL in `~/.gently/config.toml`:

```toml
collector_url = "https://gently-collector.<account>.workers.dev"
tenant_id = "personal"
device_id = "mac-main"
# prefer_quic = true
```

Supply `GENTLY_TOKEN` only via process environment from your secret launcher. See [Quick start](docs/getting-started/quickstart.md) and [Configuration](docs/getting-started/configuration.md).

</details>

### 4. Inspect a session

Run a task in your agent, then query captured activity from the CLI:

```sh
gently status                                # local capture, policy, and export health (no token needed)
gently traces --cwd gently --last 7d         # filter sessions by workspace, model, errors, or time window
gently turns TRACE_ID                        # list turns with span/tool/error counts
gently trace TRACE_ID --waterfall            # render timeline + integrity checks
gently trace TRACE_ID --turn -1              # inspect the latest turn (1-based or negative ordinal)
gently spans --tool-category shell --last 2h # cross-harness semantic category & wildcard span search
gently search "wrangler" --last 7d           # local regex/literal search over decrypted prompts, tool I/O, and errors
gently search "mutex deadlock fix" --semantic --last 30d  # local MTPLX 0.6B semantic search + GSV2 shards
gently semantic index                        # seal 512-doc GSV2 canonical shards inside state.db
gently semantic eval suite.json --shards-only  # evaluate a query suite against sealed shards in 1 Touch ID prompt
gently search "wrangler" --metadata            # direct public span-metadata search across collector/D1 (no decryption needed)
gently stats                                 # per-tool counts, errors, and average duration
gently usage                                 # token usage rollups (Claude Code & Codex)
```

For saved or piped JSON without a collector or token: `gently waterfall < trace.json`.

---

## MCP server

`gently mcp` is a read-only stdio MCP server registered automatically by `gently init`. On Unix, tokenless desktop/IDE agents delegate queries through an unlocked watcher (`--serve-queries`) over an owner-only socket — no bearer token is ever written to agent config files.

| Category | Tool | Purpose |
| --- | --- | --- |
| **Discovery** | `list_traces` / `sessions` | List sessions with `cwd`, `models`, duration, counts, usage, and fuzzy filters (`cwd`, `model`, `has_errors`, `min_turns`, `last`) |
| | `session_overview` | Single-call digest: metadata, token/cost summary, top tools, subagents, errors, and per-turn summaries (with prompt/reply previews when `raw=1`) |
| | `list_turns` | List turns in a trace/session with span, tool, error, and prompt-byte counts |
| | `list_subagents` | Summarize subagents with type, duration, and span/tool/error counts |
| **Trace inspection** | `get_waterfall` | Render ASCII execution waterfall tree for a trace or single turn |
| | `get_turn` | Read one turn by `turn_id` or `ordinal` (`1..N` or `-1` for latest), with `view="compact"` option |
| | `get_trace` / `get_trace_page` | Read a full trace or bounded cursor page (`1–100` rows), accepting `trace_id`, prefix, or `session_id` |
| | `get_span_context` | Inspect one span with its ancestor chain and neighboring spans before/after |
| | `compare_turns` | Side-by-side duration, tool, error, and token diff between two turns |
| **Search & debugging** | `search_content` | Bounded live local decryption & literal, regex, or MTPLX `0.6B` semantic (`mode="semantic"`) search (single `query` or `1–20` `queries` batch) in RAM + `GSV2` sealed shards (`shards_only=true`) |
| | `list_errors` | Failure-first view of `status=2` spans with decoded fields and truncated input/error previews |
| | `files_touched` | Extract read/written/searched file paths locally across Claude, Codex, and Antigravity tool inputs |
| | `search_spans` | Cross-harness span search with `query` (direct collector/D1 public span-metadata search), `tool_category`, comma lists, `*` wildcards, ISO-8601/`last` bounds, and `view="compact"` |
| **Analytics & schema** | `trace_stats` / `token_usage` | Per-tool rollups and Claude Code / Codex token & cost breakdowns |
| | `response_fields` / `span_attr_keys` | Inspect JSON response fields, `jq` examples, and recorded attribute keys |

Every JSON tool returns compact JSON and accepts a local `jq` filter (evaluated in-process with Rust `jaq` — no external `jq` binary). Raw decryption is disabled by default and requires both reader opt-in and an explicit per-call `raw: 1` (or reader permission for `search_content` / `files_touched`). See [Querying and MCP](docs/guides/querying-and-mcp.md).

---

## Privacy and security

> [!IMPORTANT]
> Read [Security and privacy](docs/concepts/security-and-privacy.md) before enabling capture or sharing a collector. Normal exports still contain identifying metadata (paths, hostnames, session IDs, byte lengths, and timing), and there is no automatic retention.

- **Metadata-only by default:** Hooks record structure and byte lengths — never prompt text, tool arguments, tool output, or public content hashes.
- **Opt-in encrypted raw capture:** When explicitly enrolled, raw payloads are encrypted client-side with `age` to an owner-signed, locally pinned recipient manifest before touching SQLite. Capture, cloud ciphertext sync, and reader decryption are independent opt-ins. Cloudflare receives only opaque ciphertext and never holds a decryption key.
- **Scoped usage capture:** Claude Code and Antigravity transcript reading requires `capture_usage = true` (set and announced by `gently init --claude` / `gently init --antigravity`) and extracts only token counts, model names, status, and response/request IDs — never transcript text. Codex usage arrives directly via `PostModelRequest`.
- **Tenant & device isolation:** Each host credential maps to a single `{tenant_id, device_id}` with explicit `ingest`/`read` capabilities enforced across every Worker endpoint and D1 query.

See [Encrypted raw values](docs/guides/encrypted-raw-values.md) for Mac Secure Enclave and software reader enrollment.

---

## Architecture

```text
Claude Code / Codex / Antigravity hooks
                │
           gently hook  ◀── signed public recipient policy (optional raw capture)
                │
      local SQLite outbox  ◀── gently status / gently quarantine
                │
    gently export [--watch]  (lossless drain; optional HTTP/3 with TCP fallback)
                │
        Cloudflare Worker ──▶ D1 (tenant-scoped spans, turns & usage_calls)
                ▲
                │ read-only API (or owner-only query.sock via --serve-queries)
            CLI & MCP
```

- **Lossless delivery:** Envelopes leave the local outbox only once acknowledged by the collector or moved into inspectable quarantine (`gently quarantine list` / `retry`). Authentication failures halt export cleanly without dropping rows.
- **Idempotent span merging:** Session, turn, tool, subagent, and `model_request` spans open provisionally and update monotonically on close, settlement, or backfill — preserving earliest starts, runtime durations, and highest-ranked attribution across retries and out-of-order delivery.
- **macOS login controller:** `gently service` runs a locked-by-default background controller separating ingest and read credentials across child processes.

---

## Documentation

| Getting started | Guides | Concepts | Reference |
| --- | --- | --- | --- |
| [Docs index](docs/README.md) | [Querying & MCP](docs/guides/querying-and-mcp.md) | [Architecture](docs/concepts/architecture.md) | [CLI reference](docs/reference/cli.md) |
| [Quick start](docs/getting-started/quickstart.md) | [Encrypted raw values](docs/guides/encrypted-raw-values.md) | [Trace model](docs/concepts/trace-model.md) | [Harness hooks](docs/reference/hooks.md) |
| [Local collector](docs/getting-started/local-collector.md) | [Install & recovery](docs/guides/installation-and-recovery.md) | [Reliability](docs/concepts/reliability.md) | [Compatibility](docs/reference/compatibility.md) |
| [Configuration](docs/getting-started/configuration.md) | [Troubleshooting](docs/guides/troubleshooting.md) | [Security & privacy](docs/concepts/security-and-privacy.md) | [OTel format](docs/reference/otel-format.md) |
| [Local setup cheat sheet](LOCAL_SETUP.md) | [Releasing](docs/guides/releasing.md) | | [Worker & D1](docs/reference/worker.md) |

---

## Development

The Rust workspace lives in `crates/`, the Cloudflare Worker in `worker/`, local collector/verification helpers in `scripts/`, and static docs in `docs/`.

```sh
# Enable public-repository sanity hooks in every checkout
git config --local core.hooksPath .githooks

# Rust checks
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test

# Worker checks
cd worker && npm ci --ignore-scripts && npm run typecheck && npm test
```

Commits and pushes require explicit public-disclosure review (`GENTLY_PUBLIC_REPO_SANITY=1 git commit ...` / `push ...`). The `.githooks` gates inspect staged files, commit messages, and outgoing history for captured payloads, credentials, databases, private directories, and local home paths. See [CONTRIBUTING.md](CONTRIBUTING.md) and [SECURITY.md](SECURITY.md).

## License

[MIT](LICENSE). Dependencies retain their own licenses and notices.
