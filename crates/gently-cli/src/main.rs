#![recursion_limit = "512"]
//! `gently` - capture OTel traces from coding-harness hooks, ship them to a
//! Cloudflare collector, and query them from the CLI or over MCP.

mod antigravity_transcript;
mod antigravity_usage;
mod cmd_backfill;
#[cfg(unix)]
mod cmd_enrollment;
mod cmd_export;
mod cmd_hook;
mod cmd_init;
mod cmd_mcp;
mod cmd_quarantine;
mod cmd_query;
mod cmd_raw;
#[cfg(unix)]
mod cmd_raw_open;
#[cfg(unix)]
mod cmd_service;
mod cmd_state;
mod cmd_status;
mod collector;
mod config;
mod explore;
mod export_state;
mod json_fidelity;
mod local_raw;
mod logging;
mod mcp_jq;
#[cfg(unix)]
mod query_broker;
mod query_client;
mod rollout_usage;
mod semantic;
mod semantic_client;
#[cfg(unix)]
mod service_reminder;
mod terminal;
mod transcript_usage;
mod usage_report;
mod waterfall;

use clap::{Parser, Subcommand, ValueEnum};
use cmd_init::Harness;
use cmd_query::{Format, TraceFormat};
use query_client::{RawMode, SpanFilters, StatsFilters, TraceFilters, TurnFilters};

/// Which coding harness produced the hook event. Selected explicitly because
/// Claude Code and Codex stdin payloads are too similar to distinguish reliably.
#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
pub(crate) enum HarnessKind {
    Claude,
    Codex,
    Antigravity,
}

#[derive(Parser)]
#[command(name = "gently", version, about = "OTel tracing for coding harnesses")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Manage the locked-at-login exporter and read-only broker.
    #[cfg(unix)]
    Service {
        #[command(subcommand)]
        command: cmd_service::ServiceCommand,
    },
    /// Back up or restore encrypted local state without unlocking a reader.
    State {
        #[command(subcommand)]
        command: cmd_state::StateCommand,
    },
    /// Remove only this executable's managed hooks and MCP registrations.
    Uninstall {
        #[arg(
            long,
            required_unless_present_any = ["codex", "antigravity"],
            conflicts_with_all = ["codex", "antigravity"]
        )]
        claude: bool,
        #[arg(
            long,
            required_unless_present_any = ["claude", "antigravity"],
            conflicts_with_all = ["claude", "antigravity"]
        )]
        codex: bool,
        #[arg(
            long,
            required_unless_present_any = ["claude", "codex"],
            conflicts_with_all = ["claude", "codex"]
        )]
        antigravity: bool,
    },
    /// Harness hook entrypoint (reads the event JSON on stdin). Always exits 0
    /// and writes nothing to stdout, except one `systemMessage` JSON line on
    /// SessionStart when export has been stalled for `stale_export_warning_hours`.
    Hook {
        /// Which harness produced the event (selects the parser).
        #[arg(long, value_enum, default_value_t = HarnessKind::Claude)]
        harness: HarnessKind,
    },
    /// Ingest one normalized supervisor event. Requires trusted encrypted raw policy.
    Capture {
        /// Which harness produced the event.
        #[arg(long, value_enum, default_value_t = HarnessKind::Codex)]
        harness: HarnessKind,
        /// Emit a bounded JSON receipt after the encrypted capture is committed.
        #[arg(long)]
        json: bool,
    },
    /// Drain the local outbox to the collector.
    Export {
        /// Keep draining new hook events after one secret-store unlock.
        #[arg(long)]
        watch: bool,
        /// Serve read-only queries for tokenless local CLI and desktop MCP
        /// clients over an owner-only Unix socket. Requires --watch.
        #[arg(long, requires = "watch")]
        serve_queries: bool,
        /// Compatibility option with no effect: export never discards queued
        /// history. Launchers keep passing it because versions before 1.0
        /// trimmed queued history without it, so a downgrade stays lossless.
        #[arg(long, hide = true)]
        preserve_backlog: bool,
        /// Seconds between drains in watch mode.
        #[arg(long, default_value_t = 2, value_parser = clap::value_parser!(u64).range(1..=60))]
        interval_secs: u64,
        /// Inherited file descriptor containing an encrypted reader identity.
        /// Used only by the local query broker; keys remain in this process.
        #[arg(long, requires = "serve_queries", value_parser = clap::value_parser!(i32).range(3..))]
        identity_fd: Option<i32>,
        /// Retry retained ciphertext previously rejected by the collector.
        #[arg(long)]
        retry_raw_quarantine: bool,
    },
    /// Inspect metadata quarantine summaries or explicitly requeue a row.
    Quarantine {
        #[command(subcommand)]
        command: cmd_quarantine::QuarantineCommand,
    },
    /// Manage encrypted raw-value reader enrollment and public trust policy.
    Raw {
        #[command(subcommand)]
        command: cmd_raw::RawCommand,
    },
    /// Show local capture, recipient-policy and export health.
    Status {
        /// Print health as machine-readable JSON without contacting the collector.
        #[arg(long, conflicts_with = "check")]
        json: bool,
        /// Print nothing and exit 0 when export is idle or flowing; print the
        /// summary to stderr and exit 3 when it is stalled.
        #[arg(long)]
        check: bool,
    },
    /// Print the resolved public configuration for setup and local launchers.
    Config {
        #[arg(long, required_unless_present = "check", conflicts_with = "check")]
        json: bool,
        /// Validate public policy, configured paths and an existing state schema.
        #[arg(long, required_unless_present = "json", conflicts_with = "json")]
        check: bool,
    },
    /// Run the MCP stdio server exposing trace queries.
    Mcp,
    /// Install gently's hooks and MCP server into a harness.
    Init {
        /// Install into Claude Code (`~/.claude`).
        #[arg(long, conflicts_with_all = ["codex", "antigravity"])]
        claude: bool,
        /// Install into Codex (`~/.codex/config.toml`).
        #[arg(long, default_value_t = false, conflicts_with = "antigravity")]
        codex: bool,
        /// Install into Antigravity (`~/.gemini/config`).
        #[arg(long, default_value_t = false)]
        antigravity: bool,
        /// Allow MCP queries to decrypt raw prompt/tool values on this reader.
        #[arg(long, default_value_t = false)]
        resolve_raw_values: bool,
    },
    /// List recent traces.
    Traces {
        /// Maximum number of traces to return.
        #[arg(long)]
        limit: Option<u32>,
        /// Skip N traces for pagination.
        #[arg(long)]
        offset: Option<u32>,
        /// Only traces from this harness: claude-code, codex, or antigravity.
        #[arg(long)]
        harness: Option<String>,
        /// Only the trace of this exact session id.
        #[arg(long)]
        session_id: Option<String>,
        /// Only traces from this capture device id.
        #[arg(long)]
        device_id: Option<String>,
        /// Case-insensitive substring filter on workspace directory.
        #[arg(long)]
        cwd: Option<String>,
        /// Case-insensitive substring filter on model name.
        #[arg(long)]
        model: Option<String>,
        /// Only traces with failed tool calls (`--has-errors=true` or `false`).
        #[arg(long)]
        has_errors: Option<bool>,
        /// Minimum distinct turns.
        #[arg(long)]
        min_turns: Option<u32>,
        /// Relative time window such as 30m, 2h, 7d, 2w (overrides --since).
        #[arg(long)]
        last: Option<String>,
        /// Earliest trace start: ISO-8601 date/timestamp, duration (7d), or Unix nanoseconds.
        #[arg(long)]
        since: Option<String>,
        /// Latest trace start: ISO-8601 date/timestamp, duration, or Unix nanoseconds.
        #[arg(long)]
        until: Option<String>,
        /// Sort order: start_desc (default), start_asc, last_activity,
        /// last_activity_desc or last_activity_asc.
        #[arg(long)]
        order: Option<String>,
        /// Print the collector rows as JSON instead of a table.
        #[arg(long)]
        json: bool,
    },
    /// List the turns (user prompts) of one trace with span, tool and error counts.
    Turns {
        /// Trace id, session id, or unambiguous prefix from `gently traces`.
        trace_id: String,
        /// Relative time window such as 30m, 2h, 7d (overrides --since).
        #[arg(long)]
        last: Option<String>,
        /// Earliest turn start: ISO-8601, duration, or Unix nanoseconds.
        #[arg(long)]
        since: Option<String>,
        /// Latest turn start: ISO-8601, duration, or Unix nanoseconds.
        #[arg(long)]
        until: Option<String>,
        /// Maximum number of turns to return.
        #[arg(long)]
        limit: Option<u32>,
        /// Sort order: start_asc (default) or start_desc.
        #[arg(long)]
        order: Option<String>,
        /// Print the collector rows as JSON instead of a table.
        #[arg(long)]
        json: bool,
    },
    /// Show one trace, or one turn of it, as a span tree, JSON, or a timing waterfall.
    Trace {
        /// Trace id, session id, or unambiguous prefix from `gently traces`.
        trace_id: String,
        /// Read one turn only: its ordinal from `gently turns` (e.g. `3` or `-1` for latest) or its turn id.
        #[arg(long, allow_hyphen_values = true)]
        turn: Option<String>,
        /// Read a single page starting at this cursor (a previous page's
        /// next_cursor). Requires --json.
        #[arg(long, requires = "json", conflicts_with = "waterfall")]
        cursor: Option<String>,
        /// Read a single page of at most N rows (1..=100) and print
        /// {rows,next_cursor,complete}. Requires --json.
        #[arg(
            long,
            requires = "json",
            conflicts_with = "waterfall",
            value_parser = clap::value_parser!(u32).range(1..=100)
        )]
        page_limit: Option<u32>,
        /// Decrypt raw prompt/tool values into attrs_json (requires an enabled reader).
        #[arg(long)]
        raw: bool,
        /// Print the span rows as JSON instead of a tree.
        #[arg(long, conflicts_with = "waterfall")]
        json: bool,
        /// Render a timing waterfall and trace integrity checks.
        #[arg(long)]
        waterfall: bool,
    },
    /// Render a JSON span array from stdin as a waterfall. No collector needed.
    Waterfall,
    /// Search spans.
    Spans {
        /// Only spans of this trace id.
        #[arg(long)]
        trace_id: Option<String>,
        /// Only spans of this turn id (from `gently turns --json`).
        #[arg(long)]
        turn_id: Option<String>,
        /// Only spans of this exact session id.
        #[arg(long)]
        session_id: Option<String>,
        /// Only spans from this harness: claude-code, codex, or antigravity.
        #[arg(long)]
        harness: Option<String>,
        /// Tool name, comma-separated list (Bash,run_command), or * wildcard (*edit*).
        #[arg(long)]
        tool_name: Option<String>,
        /// Semantic tool category (comma-separated): shell, file_read, file_write, search, subagent, web, mcp.
        #[arg(long)]
        tool_category: Option<String>,
        /// Span name, comma-separated list, or * wildcard (turn:*).
        #[arg(long)]
        name: Option<String>,
        /// Only spans with this OTLP status code: 0 unset, 1 ok, 2 error.
        #[arg(long)]
        status: Option<String>,
        /// Only spans of this OTLP kind code: 1 internal (session, turn,
        /// agent), 3 client (tool).
        #[arg(long)]
        kind: Option<String>,
        /// Relative time window such as 30m, 2h, 7d (overrides --since).
        #[arg(long)]
        last: Option<String>,
        /// Earliest span start: ISO-8601, duration, or Unix nanoseconds.
        #[arg(long)]
        since: Option<String>,
        /// Latest span start: ISO-8601, duration, or Unix nanoseconds.
        #[arg(long)]
        until: Option<String>,
        /// Maximum number of spans to return.
        #[arg(long)]
        limit: Option<u32>,
        /// Skip N spans for pagination.
        #[arg(long)]
        offset: Option<u32>,
        /// Sort order: start_desc (default) or start_asc.
        #[arg(long)]
        order: Option<String>,
        /// Decrypt raw prompt/tool values into attrs_json (requires an enabled reader).
        #[arg(long)]
        raw: bool,
        /// Decode attrs/resource blobs into flat maps (with --json).
        #[arg(long)]
        compact: bool,
        /// Print the collector rows as JSON instead of a table.
        #[arg(long)]
        json: bool,
    },
    /// Search decrypted content locally, or span metadata with `--metadata`.
    Search {
        /// Keyword, phrase, or regex pattern (with --regex).
        query: String,
        /// Interpret query as a regular expression.
        #[arg(long)]
        regex: bool,
        /// Case-sensitive matching.
        #[arg(long)]
        case_sensitive: bool,
        /// Search public span metadata directly via the collector/broker (no raw decryption required).
        #[arg(long)]
        metadata: bool,
        /// Semantic ranking over decrypted content (local MTPLX 0.6B embeddings + age-sealed vector shards).
        #[arg(long, conflicts_with_all = ["metadata", "regex", "case_sensitive"])]
        semantic: bool,
        /// Search only sealed vector shards in state.db without scanning/decrypting live unindexed spans.
        #[arg(long, requires = "semantic")]
        shards_only: bool,
        /// Skip top-20 cross-encoder reranker confidence/abstention scoring in semantic mode.
        #[arg(long, requires = "semantic")]
        no_rerank: bool,
        /// Do not seal newly decrypted semantic hits into state.db vector shards.
        #[arg(long, requires = "semantic")]
        no_index: bool,
        #[arg(long)]
        trace_id: Option<String>,
        #[arg(long)]
        session_id: Option<String>,
        #[arg(long)]
        harness: Option<String>,
        #[arg(long)]
        cwd: Option<String>,
        #[arg(long)]
        tool_name: Option<String>,
        #[arg(long)]
        tool_category: Option<String>,
        #[arg(long)]
        status: Option<String>,
        #[arg(long)]
        last: Option<String>,
        #[arg(long)]
        since: Option<String>,
        #[arg(long)]
        until: Option<String>,
        /// Max matching snippets (1..=100, default 20).
        #[arg(long, default_value_t = 20, value_parser = clap::value_parser!(u32).range(1..=100))]
        limit: u32,
        /// Max candidate spans scanned in live mode (1..=1000, default 200).
        #[arg(long, default_value_t = 200, value_parser = clap::value_parser!(u32).range(1..=1000))]
        max_spans: u32,
        #[arg(long)]
        json: bool,
    },
    /// Build, inspect, compact, or clear age-sealed semantic vector shards in state.db.
    Semantic {
        #[command(subcommand)]
        command: SemanticCommand,
    },
    /// Per-tool rollup statistics.
    Stats {
        /// Limit the rollup to one trace id.
        #[arg(long)]
        trace_id: Option<String>,
        /// Limit the rollup to one turn id; requires --trace-id.
        #[arg(long, requires = "trace_id")]
        turn_id: Option<String>,
        /// Print the rollup as JSON instead of a table.
        #[arg(long)]
        json: bool,
    },
    /// Token usage per API response, rolled up: where did the tokens go.
    /// Every token type is kept apart; prices come only from your own table.
    #[command(args_conflicts_with_subcommands = true)]
    Usage {
        #[command(subcommand)]
        command: Option<UsageCommand>,
        /// Group by up to four of: harness, model, session, turn, agent_type,
        /// agent, cwd, day, week (comma-separated).
        #[arg(long, value_delimiter = ',', default_value = "model")]
        by: Vec<String>,
        /// Only calls from this long ago: e.g. 7d, 24h or 90m.
        #[arg(long, conflicts_with = "since")]
        last: Option<String>,
        /// Earliest call, as a decimal Unix timestamp in nanoseconds.
        #[arg(long)]
        since: Option<String>,
        /// Latest call, as a decimal Unix timestamp in nanoseconds.
        #[arg(long)]
        until: Option<String>,
        /// Only calls from this harness: claude-code, codex, or antigravity.
        #[arg(long)]
        harness: Option<String>,
        /// Only calls of this exact session id.
        #[arg(long)]
        session_id: Option<String>,
        /// Only calls of this trace id.
        #[arg(long)]
        trace_id: Option<String>,
        /// Only calls of this turn id; requires --trace-id.
        #[arg(long, requires = "trace_id")]
        turn_id: Option<String>,
        /// Only calls to this exact model.
        #[arg(long)]
        model: Option<String>,
        /// Only the main agent's calls (main) or only subagents' (subagent).
        #[arg(long, value_parser = ["main", "subagent"])]
        agent: Option<String>,
        /// Only calls made in this exact working directory.
        #[arg(long)]
        cwd: Option<String>,
        /// Sort groups by: tokens (default), calls, input, cache_read,
        /// cache_write, output, reasoning, prompt_max, over_200k, key, or
        /// cost (needs a price table).
        #[arg(long)]
        order: Option<String>,
        /// Maximum number of groups (1-1000, default 50).
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..=1000))]
        limit: Option<u32>,
        /// Price table (USD per million tokens per model) to weigh the
        /// rollup with; default usage-prices.json in the state directory.
        #[arg(long)]
        prices: Option<std::path::PathBuf>,
        /// Print the rollup as JSON instead of a table.
        #[arg(long)]
        json: bool,
    },
    /// Resolve the live session id running in a tmux pane (e.g. `%42`), via the
    /// `gently.tmux_pane` the live session stamps on every event.
    Whoami {
        #[arg(long)]
        pane: String,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum SemanticCommand {
    /// Decrypt, embed, and seal canonical spans into 512-doc `GSV2` vector shards inside state.db.
    Index {
        #[arg(long)]
        harness: Option<String>,
        #[arg(long)]
        cwd: Option<String>,
        #[arg(long)]
        last: Option<String>,
        #[arg(long)]
        since: Option<String>,
        #[arg(long)]
        until: Option<String>,
        /// Max spans to inspect and index (omit for full incremental backfill up to max 1,000,000).
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..=1_000_000))]
        max_spans: Option<u32>,
        /// Span selection scope: canonical (`turn:*` + `status=2`, default), turns (`turn:*`), or all (non-plumbing).
        #[arg(long, value_enum, default_value_t = crate::semantic::SemanticIndexScope::Canonical)]
        scope: crate::semantic::SemanticIndexScope,
        /// Clear existing shards for this model and re-index from scratch.
        #[arg(long)]
        rebuild: bool,
        #[arg(long)]
        json: bool,
    },
    /// Evaluate a JSON query suite against shards/live delta in ONE Touch ID prompt.
    Eval {
        /// Path to JSON file containing an array of queries or `{"queries": [...]}`.
        suite: std::path::PathBuf,
        /// Restrict evaluation to already-sealed `state.db` shards (offline, no live delta).
        #[arg(long)]
        shards_only: bool,
        /// Skip cross-encoder reranking (cosine similarity only).
        #[arg(long)]
        no_rerank: bool,
        /// Max matches retained per query (default 10, max 100).
        #[arg(long, default_value_t = 10, value_parser = clap::value_parser!(u32).range(1..=100))]
        limit: u32,
        /// Include truncated 320-char plaintext snippets in eval output (omitted by default).
        #[arg(long)]
        include_snippets: bool,
        #[arg(long)]
        json: bool,
    },
    /// Show sealed semantic shard counts and local worker health (no decryption prompt).
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Merge partial (<512-span) shards for the active embedding model into dense shards.
    Compact {
        /// Also delete shards from older embedding models or dimensions.
        #[arg(long)]
        prune_old_models: bool,
        #[arg(long)]
        json: bool,
    },
    /// Delete every semantic shard for the active tenant from state.db.
    Clear {
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum UsageCommand {
    /// Record the token usage the harnesses already wrote to disk: Claude Code
    /// transcripts, Codex rollouts, and Antigravity transcripts, read-only.
    /// Running it is the consent to read them; `capture_usage` is not changed.
    /// Only counts, models, ids and enumerations are recorded, with the
    /// session's cwd. A response captured live, before or after, is one
    /// response with the live attribution. Exits 0 when done, 2 when some
    /// files could not be read, 3 when there was nothing to record.
    Backfill {
        /// Only this harness (default all).
        #[arg(long, value_enum)]
        harness: Option<HarnessKind>,
        /// Leave out every directory, file and session whose path or cwd
        /// contains VALUE (case-insensitive; repeatable). Excluded directories
        /// and files are never opened.
        #[arg(long, value_name = "VALUE")]
        exclude_cwd: Vec<String>,
        /// Only responses at or after this time: YYYY-MM-DD or
        /// YYYY-MM-DDTHH:MM:SSZ (UTC).
        #[arg(long, value_parser = cmd_backfill::parse_moment)]
        since: Option<u64>,
        /// Only responses before this time (same forms as --since).
        #[arg(long, value_parser = cmd_backfill::parse_moment)]
        until: Option<u64>,
        /// Print what would be recorded, per harness, without recording it.
        #[arg(long)]
        dry_run: bool,
        /// Print the summary, with per-session counts, as JSON.
        #[arg(long)]
        json: bool,
        /// Claude Code configuration directory (default $CLAUDE_CONFIG_DIR or ~/.claude).
        #[arg(long, value_name = "DIR")]
        claude_dir: Option<std::path::PathBuf>,
        /// Codex home (default $CODEX_HOME or ~/.codex).
        #[arg(long, value_name = "DIR")]
        codex_home: Option<std::path::PathBuf>,
        /// Antigravity root or surface directory (default ~/.gemini).
        #[arg(long, value_name = "DIR")]
        gemini_dir: Option<std::path::PathBuf>,
    },
}

fn main() {
    // Keep SIGPIPE ignored while parsing or running daemons/subprocesses (such as
    // `gently mcp` -> `__internal-jq-worker` or `QueryBroker`) so closed pipes/sockets
    // return EPIPE/BrokenPipe cleanly without bypassing `Zeroize` destructors.
    #[cfg(unix)]
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }
    if std::env::args_os().len() == 2
        && std::env::args_os()
            .nth(1)
            .is_some_and(|arg| arg == "__internal-jq-worker")
    {
        let _ = disable_core_dumps();
        std::process::exit(mcp_jq::run_worker_stdio());
    }
    mcp_jq::enable_subprocess_worker();
    let cli = Cli::parse();

    // Prevent key-holding or plaintext-handling commands (including `hook`) from
    // dumping RAM to core files on crash.
    let _ = disable_core_dumps();

    // The hook path is special: it must never return a non-zero exit nor print
    // to stdout, so it is dispatched first and swallows all errors internally.
    if let Command::Hook { harness } = cli.command {
        cmd_hook::run(harness);
        return;
    }

    // Restore SIG_DFL only for short-lived query/display commands that stream to
    // pipes (`gently spans | head`), never for daemons, capture, raw, semantic, or mcp.
    #[cfg(unix)]
    if matches!(
        &cli.command,
        Command::Traces { .. }
            | Command::Turns { .. }
            | Command::Trace { .. }
            | Command::Waterfall
            | Command::Spans { .. }
            | Command::Search {
                semantic: false,
                ..
            }
            | Command::Status { .. }
            | Command::Config { .. }
            | Command::Stats { .. }
            | Command::Usage { command: None, .. }
            | Command::Whoami { .. }
    ) {
        unsafe {
            libc::signal(libc::SIGPIPE, libc::SIG_DFL);
        }
    }

    if let Err(e) = dispatch(cli.command) {
        eprintln!("gently: {e:#}");
        std::process::exit(1);
    }
}

pub(crate) fn disable_core_dumps() -> anyhow::Result<()> {
    #[cfg(unix)]
    {
        let limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        anyhow::ensure!(
            unsafe { libc::setrlimit(libc::RLIMIT_CORE, &limit) } == 0,
            "cannot disable core dumps"
        );
    }
    Ok(())
}

fn dispatch(command: Command) -> anyhow::Result<()> {
    match command {
        #[cfg(unix)]
        Command::Service { command } => cmd_service::run(command),
        Command::State { command } => cmd_state::run(command),
        Command::Uninstall { claude: true, .. } => cmd_init::run_uninstall(Harness::Claude),
        Command::Uninstall { codex: true, .. } => cmd_init::run_uninstall(Harness::Codex),
        Command::Uninstall {
            antigravity: true, ..
        } => cmd_init::run_uninstall(Harness::Antigravity),
        Command::Uninstall { .. } => anyhow::bail!("choose --claude, --codex, or --antigravity"),
        Command::Hook { .. } => unreachable!("handled in main"),
        Command::Capture { harness, json } => cmd_hook::capture(harness, json),
        Command::Export {
            watch,
            serve_queries,
            preserve_backlog: _,
            interval_secs,
            identity_fd,
            retry_raw_quarantine,
        } => {
            if watch {
                cmd_export::watch(
                    interval_secs,
                    serve_queries,
                    retry_raw_quarantine,
                    identity_fd,
                )
            } else {
                cmd_export::run(retry_raw_quarantine)
            }
        }
        Command::Quarantine { command } => cmd_quarantine::run(command),
        Command::Raw { command } => cmd_raw::run(command),
        Command::Status { json, check } => cmd_status::run(json, check),
        Command::Config { check, .. } => {
            if check {
                config::check_setup()
            } else {
                config::print_setup_json()
            }
        }
        Command::Mcp => cmd_mcp::run(),
        Command::Init {
            claude: _,
            codex,
            antigravity,
            resolve_raw_values,
        } => {
            if codex {
                cmd_init::run_codex(resolve_raw_values)
            } else if antigravity {
                cmd_init::run_antigravity(resolve_raw_values)
            } else {
                cmd_init::run_claude(resolve_raw_values)
            }
        }
        Command::Traces {
            limit,
            offset,
            harness,
            session_id,
            device_id,
            cwd,
            model,
            has_errors,
            min_turns,
            last,
            since,
            until,
            order,
            json,
        } => cmd_query::traces(
            TraceFilters {
                limit,
                offset,
                harness,
                session_id,
                device_id,
                cwd,
                model,
                has_errors,
                min_turns,
                since,
                until,
                order,
            },
            last,
            Format::from_json_flag(json),
        ),
        Command::Turns {
            trace_id,
            last,
            since,
            until,
            limit,
            order,
            json,
        } => cmd_query::turns(
            trace_id,
            TurnFilters {
                since,
                until,
                limit,
                order,
            },
            last,
            Format::from_json_flag(json),
        ),
        Command::Trace {
            trace_id,
            turn,
            cursor,
            page_limit,
            raw,
            json,
            waterfall,
        } => cmd_query::trace(
            cmd_query::TraceRequest {
                trace_id,
                turn,
                cursor,
                page_limit,
                raw: raw_mode(raw),
            },
            if waterfall {
                TraceFormat::Waterfall
            } else if json {
                TraceFormat::Json
            } else {
                TraceFormat::Tree
            },
        ),
        Command::Waterfall => cmd_query::waterfall(),
        Command::Spans {
            trace_id,
            turn_id,
            session_id,
            harness,
            tool_name,
            tool_category,
            name,
            status,
            kind,
            last,
            since,
            until,
            limit,
            offset,
            order,
            raw,
            compact,
            json,
        } => cmd_query::spans(
            SpanFilters {
                trace_id,
                turn_id,
                session_id,
                harness,
                tool_name,
                tool_category,
                name,
                status,
                kind,
                since,
                until,
                limit,
                offset,
                order,
            },
            last,
            raw_mode(raw),
            compact,
            Format::from_json_flag(json),
        ),
        Command::Search {
            query,
            regex,
            case_sensitive,
            metadata,
            semantic,
            shards_only,
            no_rerank,
            no_index,
            trace_id,
            session_id,
            harness,
            cwd,
            tool_name,
            tool_category,
            status,
            last,
            since,
            until,
            limit,
            max_spans,
            json,
        } => cmd_query::search(
            cmd_query::SearchCommand {
                query,
                regex,
                case_sensitive,
                metadata,
                semantic,
                shards_only,
                rerank: !no_rerank,
                index_new: !no_index,
                trace_id,
                session_id,
                harness,
                cwd,
                tool_name,
                tool_category,
                status,
                last,
                since,
                until,
                limit: limit as usize,
                max_spans,
            },
            Format::from_json_flag(json),
        ),
        Command::Semantic { command } => match command {
            SemanticCommand::Index {
                harness,
                cwd,
                last,
                since,
                until,
                max_spans,
                scope,
                rebuild,
                json,
            } => cmd_query::semantic_index(
                cmd_query::SemanticIndexCommand {
                    harness,
                    cwd,
                    last,
                    since,
                    until,
                    max_spans,
                    scope,
                    rebuild,
                },
                Format::from_json_flag(json),
            ),
            SemanticCommand::Status { json } => {
                cmd_query::semantic_status(Format::from_json_flag(json))
            }
            SemanticCommand::Compact {
                prune_old_models,
                json,
            } => cmd_query::semantic_compact(prune_old_models, Format::from_json_flag(json)),
            SemanticCommand::Clear { json } => {
                cmd_query::semantic_clear(Format::from_json_flag(json))
            }
            SemanticCommand::Eval {
                suite,
                shards_only,
                no_rerank,
                limit,
                include_snippets,
                json,
            } => cmd_query::semantic_eval(
                cmd_query::SemanticEvalCommand {
                    suite,
                    shards_only,
                    rerank: !no_rerank,
                    limit: limit as usize,
                    include_snippets,
                },
                Format::from_json_flag(json),
            ),
        },
        Command::Stats {
            trace_id,
            turn_id,
            json,
        } => cmd_query::stats(
            StatsFilters { trace_id, turn_id },
            Format::from_json_flag(json),
        ),
        Command::Usage {
            command:
                Some(UsageCommand::Backfill {
                    harness,
                    exclude_cwd,
                    since,
                    until,
                    dry_run,
                    json,
                    claude_dir,
                    codex_home,
                    gemini_dir,
                }),
            ..
        } => {
            let outcome = cmd_backfill::run(cmd_backfill::Options {
                harness,
                claude_dir,
                codex_home,
                gemini_dir,
                exclude: exclude_cwd
                    .iter()
                    .map(|value| value.to_lowercase())
                    .filter(|value| !value.is_empty())
                    .collect(),
                since,
                until,
                dry_run,
                json,
            })?;
            match outcome.exit_code() {
                0 => Ok(()),
                code => std::process::exit(code),
            }
        }
        Command::Usage {
            command: None,
            by,
            last,
            since,
            until,
            harness,
            session_id,
            trace_id,
            turn_id,
            model,
            agent,
            cwd,
            order,
            limit,
            prices,
            json,
        } => cmd_query::usage(
            usage_report::UsageFilters {
                group_by: by,
                since,
                until,
                harness,
                session_id,
                trace_id,
                turn_id,
                model,
                agent,
                cwd,
                order,
                limit,
            },
            last,
            prices,
            Format::from_json_flag(json),
        ),
        Command::Whoami { pane, json } => cmd_query::whoami(pane, Format::from_json_flag(json)),
    }
}

fn raw_mode(raw: bool) -> RawMode {
    if raw {
        RawMode::Resolve
    } else {
        RawMode::Metadata
    }
}
