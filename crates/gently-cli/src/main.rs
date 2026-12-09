//! `gently` - capture OTel traces from coding-harness hooks, ship them to a
//! Cloudflare collector, and query them from the CLI or over MCP.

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
mod json_fidelity;
mod local_raw;
mod logging;
mod mcp_jq;
#[cfg(unix)]
mod query_broker;
mod query_client;
#[cfg(unix)]
mod service_reminder;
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
    /// Harness hook entrypoint (reads the event JSON on stdin). Never writes
    /// stdout and always exits 0.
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
        #[arg(long)]
        json: bool,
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
        /// Only traces from this harness: claude-code, codex, or antigravity.
        #[arg(long)]
        harness: Option<String>,
        /// Only the trace of this exact session id.
        #[arg(long)]
        session_id: Option<String>,
        /// Earliest trace start, as a decimal Unix timestamp in nanoseconds.
        #[arg(long)]
        since: Option<String>,
        /// Latest trace start, as a decimal Unix timestamp in nanoseconds.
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
        /// Trace id from `gently traces`.
        trace_id: String,
        /// Earliest turn start, as a decimal Unix timestamp in nanoseconds.
        #[arg(long)]
        since: Option<String>,
        /// Latest turn start, as a decimal Unix timestamp in nanoseconds.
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
        /// Trace id from `gently traces`.
        trace_id: String,
        /// Read one turn only: its ordinal from `gently turns` (e.g. `3`) or its turn id.
        #[arg(long)]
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
        /// Only spans of this tool, e.g. Bash.
        #[arg(long)]
        tool_name: Option<String>,
        /// Only spans with this exact span name.
        #[arg(long)]
        name: Option<String>,
        /// Only spans with this OTLP status code: 0 unset, 1 ok, 2 error.
        #[arg(long)]
        status: Option<String>,
        /// Only spans of this OTLP kind code: 1 internal (session, turn,
        /// agent), 3 client (tool).
        #[arg(long)]
        kind: Option<String>,
        /// Earliest span start, as a decimal Unix timestamp in nanoseconds.
        #[arg(long)]
        since: Option<String>,
        /// Latest span start, as a decimal Unix timestamp in nanoseconds.
        #[arg(long)]
        until: Option<String>,
        /// Maximum number of spans to return.
        #[arg(long)]
        limit: Option<u32>,
        /// Sort order: start_desc (default) or start_asc.
        #[arg(long)]
        order: Option<String>,
        /// Decrypt raw prompt/tool values into attrs_json (requires an enabled reader).
        #[arg(long)]
        raw: bool,
        /// Print the collector rows as JSON instead of a table.
        #[arg(long)]
        json: bool,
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
    /// Resolve the live session id running in a tmux pane (e.g. `%42`), via the
    /// `gently.tmux_pane` the live session stamps on every event.
    Whoami {
        #[arg(long)]
        pane: String,
        #[arg(long)]
        json: bool,
    },
}

fn main() {
    // Query output is routinely piped into `head` or `jq`; a closed pipe should
    // end the command quietly, not panic in `println!`.
    #[cfg(unix)]
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
    let cli = Cli::parse();

    // The hook path is special: it must never return a non-zero exit nor print
    // to stdout, so it is dispatched first and swallows all errors internally.
    if let Command::Hook { harness } = cli.command {
        cmd_hook::run(harness);
        return;
    }

    if let Err(e) = dispatch(cli.command) {
        eprintln!("gently: {e:#}");
        std::process::exit(1);
    }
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
        Command::Status { json } => cmd_status::run(json),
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
            harness,
            session_id,
            since,
            until,
            order,
            json,
        } => cmd_query::traces(
            TraceFilters {
                limit,
                harness,
                session_id,
                since,
                until,
                order,
            },
            Format::from_json_flag(json),
        ),
        Command::Turns {
            trace_id,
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
            name,
            status,
            kind,
            since,
            until,
            limit,
            order,
            raw,
            json,
        } => cmd_query::spans(
            SpanFilters {
                trace_id,
                turn_id,
                session_id,
                harness,
                tool_name,
                name,
                status,
                kind,
                since,
                until,
                limit,
                order,
            },
            raw_mode(raw),
            Format::from_json_flag(json),
        ),
        Command::Stats {
            trace_id,
            turn_id,
            json,
        } => cmd_query::stats(
            StatsFilters { trace_id, turn_id },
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
