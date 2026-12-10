//! `gently traces|turns|trace|spans|stats` - query the collector and render results.

use crate::config::Config;
use crate::query_client::{
    QueryClient, RawMode, SpanFilters, SpanRow, StatsFilters, TraceFilters, TurnFilters,
    TurnSummary,
};
use anyhow::{Context, Result};
use comfy_table::{Cell, Table};
use std::collections::HashMap;

/// Output format for query commands.
#[derive(Clone, Copy)]
pub enum Format {
    Table,
    Json,
}

#[derive(Clone, Copy)]
pub enum TraceFormat {
    Tree,
    Json,
    Waterfall,
}

impl Format {
    pub fn from_json_flag(json: bool) -> Self {
        if json {
            Format::Json
        } else {
            Format::Table
        }
    }
}

fn runtime() -> Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?)
}

pub fn traces(mut filters: TraceFilters, last: Option<String>, fmt: Format) -> Result<()> {
    let (since, until) = crate::explore::resolve_time_bounds(
        last.as_deref(),
        filters.since.as_deref(),
        filters.until.as_deref(),
    )?;
    filters.since = since;
    filters.until = until;
    let cfg = Config::load()?;
    let client = QueryClient::new(&cfg)?;
    let rows = runtime()?.block_on(client.traces(&filters))?;

    if let Format::Json = fmt {
        println!("{}", serde_json::to_string_pretty(&rows)?);
        return Ok(());
    }
    let mut table = Table::new();
    table.set_header(vec![
        "trace_id",
        "session",
        "harness",
        "cwd",
        "last_activity",
        "spans",
        "turns",
        "errors",
    ]);
    for r in &rows {
        let s = crate::terminal::sanitize_terminal_text;
        table.add_row(vec![
            Cell::new(s(&r.trace_id)),
            Cell::new(s(r.session_id.as_deref().unwrap_or("-"))),
            Cell::new(s(r.harness.as_deref().unwrap_or("-"))),
            Cell::new(s(r.cwd.as_deref().unwrap_or("-"))),
            Cell::new(s(r
                .last_activity
                .as_deref()
                .and_then(crate::explore::format_iso_utc)
                .or_else(|| r.last_activity.clone())
                .as_deref()
                .unwrap_or("-"))),
            Cell::new(r.span_count),
            Cell::new(r.turn_count.map_or_else(|| "-".into(), |n| n.to_string())),
            Cell::new(r.error_count.unwrap_or(0)),
        ]);
    }
    println!("{table}");
    Ok(())
}

pub fn turns(
    trace_id: String,
    mut filters: TurnFilters,
    last: Option<String>,
    fmt: Format,
) -> Result<()> {
    let (since, until) = crate::explore::resolve_time_bounds(
        last.as_deref(),
        filters.since.as_deref(),
        filters.until.as_deref(),
    )?;
    filters.since = since;
    filters.until = until;
    let cfg = Config::load()?;
    let client = QueryClient::new(&cfg)?;
    let rt = runtime()?;
    let resolved = rt.block_on(crate::explore::resolve_trace_id(
        &client,
        Some(&trace_id),
        None,
    ))?;
    let rows = rt.block_on(client.turns(&resolved, &filters))?;

    match fmt {
        Format::Json => println!("{}", serde_json::to_string_pretty(&rows)?),
        Format::Table => println!("{}", render_turns(&rows)),
    }
    Ok(())
}

fn render_turns(rows: &[TurnSummary]) -> Table {
    let mut table = Table::new();
    table.set_header(vec![
        "ordinal", "turn_id", "start", "duration", "spans", "tools", "errors",
    ]);
    let count = |n: Option<i64>| n.map_or_else(|| "-".to_string(), |n| n.to_string());
    for t in rows {
        let s = crate::terminal::sanitize_terminal_text;
        table.add_row(vec![
            Cell::new(count(t.ordinal)),
            Cell::new(s(&t.turn_id)),
            Cell::new(s(t.start.as_deref().unwrap_or("-"))),
            Cell::new(duration_label(t.start.as_deref(), t.end.as_deref())),
            Cell::new(t.span_count),
            Cell::new(count(t.tool_count)),
            Cell::new(count(t.error_count)),
        ]);
    }
    table
}

/// What `gently trace` reads: a whole trace, one turn of it, or one page.
pub struct TraceRequest {
    pub trace_id: String,
    pub turn: Option<String>,
    pub cursor: Option<String>,
    pub page_limit: Option<u32>,
    pub raw: RawMode,
}

pub fn trace(req: TraceRequest, fmt: TraceFormat) -> Result<()> {
    let cfg = Config::load()?;
    let client = QueryClient::new(&cfg)?;
    let rt = runtime()?;
    let trace_id = rt.block_on(crate::explore::resolve_trace_id(
        &client,
        Some(&req.trace_id),
        None,
    ))?;
    let turn_id = match &req.turn {
        Some(selector) => Some(rt.block_on(resolve_turn_id(&client, &trace_id, selector))?),
        None => None,
    };
    if req.cursor.is_some() || req.page_limit.is_some() {
        let page = rt.block_on(client.trace_page(
            &trace_id,
            turn_id.as_deref(),
            req.cursor.as_deref(),
            req.page_limit,
            req.raw,
        ))?;
        println!("{}", serde_json::to_string_pretty(&page)?);
        return Ok(());
    }
    let rows = match &turn_id {
        Some(turn_id) => rt.block_on(client.turn(&trace_id, turn_id, req.raw))?,
        None => rt.block_on(client.trace(&trace_id, req.raw))?,
    };
    match fmt {
        TraceFormat::Json => println!("{}", serde_json::to_string_pretty(&rows)?),
        TraceFormat::Tree => print!("{}", render_tree(&rows)),
        TraceFormat::Waterfall => print!("{}", crate::waterfall::render(&rows)?),
    }
    Ok(())
}

/// A signed decimal selector is an ordinal (positive 1-based or negative from end, e.g. `-1`).
async fn resolve_turn_id(client: &QueryClient, trace_id: &str, selector: &str) -> Result<String> {
    if selector.parse::<i64>().is_err() {
        return Ok(selector.to_string());
    }
    select_turn(
        selector,
        &client.turns(trace_id, &TurnFilters::default()).await?,
    )
}

fn select_turn(selector: &str, turns: &[TurnSummary]) -> Result<String> {
    let Ok(ordinal) = selector.parse::<i64>() else {
        return Ok(selector.into());
    };
    crate::explore::select_turn_by_ordinal(turns, ordinal).with_context(|| {
        format!("trace has no turn with ordinal {ordinal}; run gently turns <trace_id>")
    })
}

pub fn waterfall() -> Result<()> {
    let rows: Vec<SpanRow> =
        serde_json::from_reader(std::io::stdin().lock()).context("read span array from stdin")?;
    print!("{}", crate::waterfall::render(&rows)?);
    Ok(())
}

pub fn spans(
    mut filters: SpanFilters,
    last: Option<String>,
    raw: RawMode,
    compact: bool,
    fmt: Format,
) -> Result<()> {
    let (since, until) = crate::explore::resolve_time_bounds(
        last.as_deref(),
        filters.since.as_deref(),
        filters.until.as_deref(),
    )?;
    filters.since = since;
    filters.until = until;
    if let Some(cat) = filters.tool_category.as_deref() {
        crate::explore::validate_tool_category(cat)?;
    }
    filters.status = crate::explore::normalize_status_filter(filters.status.as_deref())?;
    let cfg = Config::load()?;
    let client = QueryClient::new(&cfg)?;
    let rows = runtime()?.block_on(client.spans(&filters, raw))?;

    if let Format::Json = fmt {
        if compact {
            let out: Vec<_> = rows.iter().map(crate::explore::compact_span).collect();
            println!("{}", serde_json::to_string_pretty(&out)?);
        } else {
            println!("{}", serde_json::to_string_pretty(&rows)?);
        }
        return Ok(());
    }
    let mut table = Table::new();
    table.set_header(vec!["span_id", "name", "tool", "status", "start"]);
    for r in &rows {
        let s = crate::terminal::sanitize_terminal_text;
        table.add_row(vec![
            Cell::new(s(&r.span_id)),
            Cell::new(s(&r.name)),
            Cell::new(s(r.tool_name.as_deref().unwrap_or("-"))),
            Cell::new(status_label(r.status)),
            Cell::new(s(&crate::explore::format_iso_utc(&r.start_unix_nano)
                .unwrap_or_else(|| r.start_unix_nano.clone()))),
        ]);
    }
    println!("{table}");
    Ok(())
}

pub struct SearchCommand {
    pub query: String,
    pub regex: bool,
    pub case_sensitive: bool,
    pub metadata: bool,
    pub semantic: bool,
    pub shards_only: bool,
    pub rerank: bool,
    pub index_new: bool,
    pub trace_id: Option<String>,
    pub session_id: Option<String>,
    pub harness: Option<String>,
    pub cwd: Option<String>,
    pub tool_name: Option<String>,
    pub tool_category: Option<String>,
    pub status: Option<String>,
    pub last: Option<String>,
    pub since: Option<String>,
    pub until: Option<String>,
    pub limit: usize,
    pub max_spans: u32,
}

fn sanitize_table_cell(input: &str) -> String {
    crate::terminal::sanitize_terminal_text(input)
}

pub fn search(cmd: SearchCommand, fmt: Format) -> Result<()> {
    let cfg = Config::load()?;
    let (since, until) = crate::explore::resolve_time_bounds(
        cmd.last.as_deref(),
        cmd.since.as_deref(),
        cmd.until.as_deref(),
    )?;
    if let Some(cat) = cmd.tool_category.as_deref() {
        crate::explore::validate_tool_category(cat)?;
    }
    let normalized_status = crate::explore::normalize_status_filter(cmd.status.as_deref())?;
    let query = crate::explore::validate_search_query(&cmd.query)?;
    let client = if cmd.semantic && cmd.shards_only {
        QueryClient::new(&cfg).or_else(|_| QueryClient::new_local_only(&cfg))?
    } else {
        QueryClient::new(&cfg)?
    };
    let result = if cmd.semantic {
        let semantic_client = crate::semantic_client::SemanticClient::from_config(&cfg)?;
        let req = crate::semantic::SemanticSearchRequest {
            query,
            trace_id: cmd.trace_id,
            session_id: cmd.session_id,
            harness: cmd.harness,
            cwd: cmd.cwd,
            tool_name: cmd.tool_name,
            tool_category: cmd.tool_category,
            status: normalized_status,
            since,
            until,
            limit: cmd.limit.clamp(1, 100),
            max_spans: cmd.max_spans,
            rerank: cmd.rerank,
            shards_only: cmd.shards_only,
            index_new: cmd.index_new,
        };
        runtime()?.block_on(crate::semantic::search_semantic(
            &cfg,
            &client,
            &semantic_client,
            &req,
        ))?
    } else {
        let req = crate::explore::ContentSearchRequest {
            query,
            regex: cmd.regex,
            case_sensitive: cmd.case_sensitive,
            trace_id: cmd.trace_id,
            session_id: cmd.session_id,
            harness: cmd.harness,
            cwd: cmd.cwd,
            tool_name: cmd.tool_name,
            tool_category: cmd.tool_category,
            status: normalized_status,
            since,
            until,
            limit: cmd.limit.clamp(1, 100),
            max_spans: cmd.max_spans,
        };
        runtime()?.block_on(async {
            if cmd.metadata {
                if !cmd.regex && !cmd.case_sensitive {
                    return client
                        .search_metadata(&req, None, None, None, None, None, false)
                        .await;
                }
                return crate::explore::search_span_metadata_for_request(&client, &req).await;
            }
            crate::explore::search_content_live(&client, &req).await
        })?
    };
    if let Format::Json = fmt {
        println!("{}", serde_json::to_string_pretty(&result)?);
        return Ok(());
    }
    let mut table = Table::new();
    if cmd.semantic {
        table.set_header(vec![
            "cosine", "rerank", "trace_id", "turn", "tool", "start", "snippet",
        ]);
    } else {
        table.set_header(vec!["trace_id", "turn", "tool", "start", "snippet"]);
    }
    if let Some(matches) = result.get("matches").and_then(|v| v.as_array()) {
        for m in matches {
            if cmd.semantic {
                let cos = m
                    .get("cosine_score")
                    .and_then(|v| v.as_f64())
                    .map(|v| format!("{v:.3}"))
                    .unwrap_or_else(|| "-".into());
                let rr = m
                    .get("rerank_prob")
                    .and_then(|v| v.as_f64())
                    .map(|v| format!("{v:.3}"))
                    .unwrap_or_else(|| "-".into());
                table.add_row(vec![
                    Cell::new(cos),
                    Cell::new(rr),
                    Cell::new(sanitize_table_cell(
                        m.get("trace_id").and_then(|v| v.as_str()).unwrap_or("-"),
                    )),
                    Cell::new(sanitize_table_cell(
                        m.get("turn_id").and_then(|v| v.as_str()).unwrap_or("-"),
                    )),
                    Cell::new(sanitize_table_cell(
                        m.get("tool_name").and_then(|v| v.as_str()).unwrap_or("-"),
                    )),
                    Cell::new(sanitize_table_cell(
                        m.get("start_iso").and_then(|v| v.as_str()).unwrap_or("-"),
                    )),
                    Cell::new(sanitize_table_cell(
                        m.get("snippet").and_then(|v| v.as_str()).unwrap_or(""),
                    )),
                ]);
            } else {
                table.add_row(vec![
                    Cell::new(sanitize_table_cell(
                        m.get("trace_id").and_then(|v| v.as_str()).unwrap_or("-"),
                    )),
                    Cell::new(sanitize_table_cell(
                        m.get("turn_id").and_then(|v| v.as_str()).unwrap_or("-"),
                    )),
                    Cell::new(sanitize_table_cell(
                        m.get("tool_name").and_then(|v| v.as_str()).unwrap_or("-"),
                    )),
                    Cell::new(sanitize_table_cell(
                        m.get("start_iso").and_then(|v| v.as_str()).unwrap_or("-"),
                    )),
                    Cell::new(sanitize_table_cell(
                        m.get("snippet").and_then(|v| v.as_str()).unwrap_or(""),
                    )),
                ]);
            }
        }
    }
    println!("{table}");
    if cmd.semantic && result.get("low_confidence").and_then(|v| v.as_bool()) == Some(true) {
        if let Some(p) = result.get("max_rerank_prob").and_then(|v| v.as_f64()) {
            println!("Note: low_confidence=true (top rerank probability {p:.3} < 0.50); consider broadening filters.");
        } else {
            println!(
                "Note: low_confidence=true (no matching spans found); consider broadening filters."
            );
        }
    }
    if cmd.semantic && result.get("coverage_complete").and_then(|v| v.as_bool()) == Some(false) {
        println!(
            "Note: coverage_complete=false (searched {}/{} shards; live delta truncated or partial).",
            result["shards_searched"].as_u64().unwrap_or(0),
            result["total_shards"].as_u64().unwrap_or(0)
        );
    }
    Ok(())
}

pub struct SemanticIndexCommand {
    pub harness: Option<String>,
    pub cwd: Option<String>,
    pub last: Option<String>,
    pub since: Option<String>,
    pub until: Option<String>,
    pub max_spans: Option<u32>,
    pub scope: crate::semantic::SemanticIndexScope,
    pub rebuild: bool,
}

pub fn semantic_index(cmd: SemanticIndexCommand, fmt: Format) -> Result<()> {
    let cfg = Config::load()?;
    let (since, until) = crate::explore::resolve_time_bounds(
        cmd.last.as_deref(),
        cmd.since.as_deref(),
        cmd.until.as_deref(),
    )?;
    let client = QueryClient::new(&cfg)?;
    let semantic_client = crate::semantic_client::SemanticClient::from_config(&cfg)?;
    let summary = runtime()?.block_on(crate::semantic::index_semantic(
        &cfg,
        &client,
        &semantic_client,
        &crate::semantic::SemanticIndexRequest {
            harness: cmd.harness,
            cwd: cmd.cwd,
            since,
            until,
            max_spans: cmd.max_spans,
            rebuild: cmd.rebuild,
            scope: cmd.scope,
        },
    ))?;
    if let Format::Json = fmt {
        println!("{}", serde_json::to_string_pretty(&summary)?);
    } else {
        let spans = summary["spans_indexed"].as_u64().unwrap_or(0);
        let shards = summary["shards_written"].as_u64().unwrap_or(0);
        let batches = summary["decrypt_batches"].as_u64().unwrap_or(0);
        let skipped = summary["skipped_covered"].as_u64().unwrap_or(0);
        let short = summary["skipped_short"].as_u64().unwrap_or(0);
        let compacted = summary["compacted_partial_shards"].as_u64().unwrap_or(0);
        println!(
            "Sealed {spans} docs across {shards} vector shards in state.db ({batches} decrypt batches, {skipped} covered, {short} short skipped, {compacted} partials compacted)."
        );
    }
    Ok(())
}

pub fn semantic_status(fmt: Format) -> Result<()> {
    let cfg = Config::load()?;
    let semantic_client = crate::semantic_client::SemanticClient::from_config(&cfg).ok();
    let info = runtime()?.block_on(crate::semantic::semantic_status(
        &cfg,
        semantic_client.as_ref(),
    ))?;
    if let Format::Json = fmt {
        println!("{}", serde_json::to_string_pretty(&info)?);
    } else {
        let shards = info["shards"].as_u64().unwrap_or(0);
        let partial = info["partial_shards"].as_u64().unwrap_or(0);
        let spans = info["covered_spans"].as_u64().unwrap_or(0);
        let bytes = info["sealed_bytes"].as_u64().unwrap_or(0);
        let worker_ok = info["worker_available"].as_bool().unwrap_or(false);
        println!(
            "Semantic shards: {shards} ({partial} partial), {spans} covered spans, {bytes} sealed bytes, worker_available={worker_ok}."
        );
    }
    Ok(())
}

pub fn semantic_compact(prune_old_models: bool, fmt: Format) -> Result<()> {
    let cfg = Config::load()?;
    let client = QueryClient::new(&cfg).or_else(|_| QueryClient::new_local_only(&cfg))?;
    let semantic_client = crate::semantic_client::SemanticClient::from_config(&cfg)?;
    let summary = runtime()?.block_on(crate::semantic::semantic_compact(
        &cfg,
        &client,
        &semantic_client,
        prune_old_models,
    ))?;
    let pruned = summary["pruned_other_models"].as_u64().unwrap_or(0);
    if let Format::Json = fmt {
        println!("{}", serde_json::to_string_pretty(&summary)?);
    } else if summary["compacted"].as_bool() == Some(true) {
        if pruned > 0 {
            println!(
                "Compacted {} partial shards into {} dense shards (pruned {pruned} old-model shards).",
                summary["old_shards"].as_u64().unwrap_or(0),
                summary["new_shards"].as_u64().unwrap_or(0)
            );
        } else {
            println!(
                "Compacted {} partial shards into {} dense shards.",
                summary["old_shards"].as_u64().unwrap_or(0),
                summary["new_shards"].as_u64().unwrap_or(0)
            );
        }
    } else if pruned > 0 {
        println!("No partial semantic shards needed compaction; pruned {pruned} old-model shards.");
    } else {
        println!("No partial semantic shards needed compaction.");
    }
    Ok(())
}

pub struct SemanticEvalCommand {
    pub suite: std::path::PathBuf,
    pub shards_only: bool,
    pub rerank: bool,
    pub limit: usize,
    pub include_snippets: bool,
}

#[derive(serde::Deserialize)]
struct SuiteEnvelope {
    queries: Vec<crate::semantic::SemanticBatchQuery>,
}

pub fn semantic_eval(cmd: SemanticEvalCommand, fmt: Format) -> Result<()> {
    let cfg = Config::load()?;
    let raw = std::fs::read_to_string(&cmd.suite)
        .map_err(|e| anyhow::anyhow!("read semantic eval suite {}: {e}", cmd.suite.display()))?;
    let trimmed = raw.trim();
    let queries: Vec<crate::semantic::SemanticBatchQuery> = if trimmed.starts_with('[') {
        serde_json::from_str(trimmed)?
    } else {
        let env: SuiteEnvelope = serde_json::from_str(trimmed)?;
        env.queries
    };
    let client = if cmd.shards_only {
        QueryClient::new(&cfg).or_else(|_| QueryClient::new_local_only(&cfg))?
    } else {
        QueryClient::new(&cfg)?
    };
    let semantic_client = crate::semantic_client::SemanticClient::from_config(&cfg)?;
    let report = runtime()?.block_on(crate::semantic::evaluate_semantic_suite(
        &cfg,
        &client,
        &semantic_client,
        &crate::semantic::SemanticEvalRequest {
            queries,
            shards_only: cmd.shards_only,
            rerank: cmd.rerank,
            limit: cmd.limit,
            include_snippets: cmd.include_snippets,
        },
    ))?;
    if let Format::Json = fmt {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        let m = &report["metrics"];
        println!(
            "Evaluated {} queries ({} labeled) over {} docs across {}/{} shards: hit@1={} hit@3={} hit@5={} mrr={} promoted_top1={} low_conf={}.",
            report["query_count"].as_u64().unwrap_or(0),
            report["labeled_queries"].as_u64().unwrap_or(0),
            report["scanned_spans"].as_u64().unwrap_or(0),
            report["shards_searched"].as_u64().unwrap_or(0),
            report["total_shards"].as_u64().unwrap_or(0),
            m["hit_at_1"].as_f64().map_or("-".into(), |v| format!("{v:.3}")),
            m["hit_at_3"].as_f64().map_or("-".into(), |v| format!("{v:.3}")),
            m["hit_at_5"].as_f64().map_or("-".into(), |v| format!("{v:.3}")),
            m["mrr"].as_f64().map_or("-".into(), |v| format!("{v:.3}")),
            m["rerank_promoted_top1_count"].as_u64().unwrap_or(0),
            m["low_confidence_count"].as_u64().unwrap_or(0),
        );
    }
    Ok(())
}

pub fn semantic_clear(fmt: Format) -> Result<()> {
    let cfg = Config::load()?;
    let summary = crate::semantic::semantic_clear(&cfg)?;
    if let Format::Json = fmt {
        println!("{}", serde_json::to_string_pretty(&summary)?);
    } else {
        println!(
            "Cleared {} sealed semantic shards for tenant {}.",
            summary["shards_removed"].as_u64().unwrap_or(0),
            cfg.tenant_id
        );
    }
    Ok(())
}

pub fn stats(filters: StatsFilters, fmt: Format) -> Result<()> {
    let cfg = Config::load()?;
    let client = QueryClient::new(&cfg)?;
    let rows = runtime()?.block_on(client.stats(&filters))?;

    if let Format::Json = fmt {
        println!("{}", serde_json::to_string_pretty(&rows)?);
        return Ok(());
    }
    let mut table = Table::new();
    table.set_header(vec!["tool", "spans", "errors", "avg_ms"]);
    for r in &rows {
        let s = crate::terminal::sanitize_terminal_text;
        table.add_row(vec![
            Cell::new(s(r.tool_name.as_deref().unwrap_or("-"))),
            Cell::new(r.span_count),
            Cell::new(r.error_count.unwrap_or(0)),
            Cell::new(
                r.avg_duration_ms
                    .map(|v| format!("{v:.1}"))
                    .unwrap_or_else(|| "-".into()),
            ),
        ]);
    }
    println!("{table}");
    Ok(())
}

/// `gently usage`: a token rollup, weighted when a price table is set.
pub fn usage(
    mut filters: crate::usage_report::UsageFilters,
    last: Option<String>,
    prices: Option<std::path::PathBuf>,
    fmt: Format,
) -> Result<()> {
    let cfg = Config::load()?;
    if let Some(window) = last {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos();
        filters.since = Some(crate::usage_report::since_last(&window, now)?);
    }
    let prices = crate::usage_report::price_table(&cfg.state_dir, prices.as_deref())?;
    let client = QueryClient::new(&cfg)?;
    let report = runtime()?.block_on(crate::usage_report::report(
        &client,
        &filters,
        prices.as_ref(),
    ))?;
    match fmt {
        Format::Json => println!(
            "{}",
            serde_json::to_string_pretty(&crate::usage_report::with_capture_hint(
                report.to_json()?,
                cfg.capture_usage
            ))?
        ),
        Format::Table => {
            println!("{}", crate::usage_report::render(&report));
            if !cfg.capture_usage {
                println!("\n{}", crate::usage_report::CAPTURE_OFF);
            }
        }
    }
    Ok(())
}

fn status_label(code: i64) -> &'static str {
    match code {
        1 => "ok",
        2 => "error",
        _ => "unset",
    }
}

/// Resolve the live session running in a tmux pane: the most recent span whose
/// `gently.tmux_pane` resource attribute equals `pane`. Because the live session
/// re-stamps this on every hook event, the newest match is authoritative and
/// survives `--resume`/compaction (which strip the id from argv and stale a
/// one-shot `@claude_sid`). Table form prints just the session id (nothing when
/// unknown, so a shell caller can fall back); JSON adds transcript path, cwd and
/// trace id so a consumer can read the transcript and pull the trace.
pub fn whoami(pane: String, fmt: Format) -> Result<()> {
    let cfg = Config::load()?;
    let client = QueryClient::new(&cfg)?;
    // A pane runs one harness at a time; a generous recent window is plenty to
    // catch the newest span it emitted. Filtering is client-side because the
    // pane lives in the resource-attr blob, not a collector-indexed column.
    let rows = runtime()?.block_on(client.spans(
        &SpanFilters {
            limit: Some(1000),
            ..Default::default()
        },
        RawMode::Metadata,
    ))?;
    let best = rows
        .into_iter()
        .filter(|r| r.resource_attr("gently.tmux_pane").as_deref() == Some(pane.as_str()))
        .max_by_key(|r| r.start_unix_nano.parse::<u128>().unwrap_or(0));

    match fmt {
        Format::Json => {
            let body = match &best {
                Some(r) => serde_json::json!({
                    "tmux_pane": pane,
                    "session_id": r.session_id,
                    "transcript_path": r.resource_attr("gently.transcript_path"),
                    "cwd": r.resource_attr("gently.cwd"),
                    "trace_id": r.trace_id,
                }),
                None => serde_json::json!({ "tmux_pane": pane, "session_id": null }),
            };
            println!("{}", serde_json::to_string_pretty(&body)?);
        }
        Format::Table => {
            if let Some(sid) = best.and_then(|r| r.session_id) {
                println!("{}", crate::terminal::sanitize_terminal_text(&sid));
            }
        }
    }
    Ok(())
}

/// Render the spans of one trace as an indented tree by walking parent links.
/// Each line: indent, span-id prefix, offset from the earliest start, name,
/// status, duration and tool.
fn render_tree(rows: &[SpanRow]) -> String {
    use std::fmt::Write;
    const MAX_TREE_DEPTH: usize = 64;
    // children keyed by parent span id; roots have no (or unknown) parent.
    let ids: std::collections::HashSet<&str> = rows.iter().map(|r| r.span_id.as_str()).collect();
    let mut children: HashMap<Option<&str>, Vec<&SpanRow>> = HashMap::new();
    for r in rows {
        let parent = r.parent_span_id.as_deref().filter(|p| ids.contains(p));
        children.entry(parent).or_default().push(r);
    }
    let origin = rows
        .iter()
        .filter_map(|r| r.start_unix_nano.parse::<u128>().ok())
        .min();

    let mut out = String::new();
    let mut visited: std::collections::HashSet<&str> =
        std::collections::HashSet::with_capacity(rows.len());
    enum Frame<'a> {
        Node(&'a SpanRow, usize),
        DepthCap(usize),
    }
    let mut stack: Vec<Frame<'_>> = Vec::new();
    let mut next_unvisited = 0usize;
    if let Some(roots) = children.get(&None) {
        for r in roots.iter().rev() {
            stack.push(Frame::Node(r, 0));
        }
    } else if !rows.is_empty() {
        // Pure cycle with no external root: seed from the first row so cyclic spans are still visible.
        stack.push(Frame::Node(&rows[0], 0));
    }

    while let Some(frame) = stack.pop() {
        match frame {
            Frame::DepthCap(depth) => {
                let _ = writeln!(
                    out,
                    "{}... (max tree depth {MAX_TREE_DEPTH} reached)",
                    "  ".repeat(depth)
                );
            }
            Frame::Node(r, depth) => {
                if !visited.insert(r.span_id.as_str()) {
                    continue;
                }
                let offset = match (origin, r.start_unix_nano.parse::<u128>()) {
                    (Some(origin), Ok(start)) if start >= origin => {
                        format!("{:.1}ms", (start - origin) as f64 / 1e6)
                    }
                    _ => "-".into(),
                };
                let prefix = crate::terminal::sanitize_terminal_text(
                    &r.span_id.chars().take(8).collect::<String>(),
                );
                let name = crate::terminal::sanitize_terminal_text(&r.name);
                let tool = r
                    .tool_name
                    .as_deref()
                    .map(|t| format!(" ({})", crate::terminal::sanitize_terminal_text(t)))
                    .unwrap_or_default();
                let _ = writeln!(
                    out,
                    "{}{prefix} +{offset:>9} {name} [{}] {}{tool}",
                    "  ".repeat(depth),
                    status_label(r.status),
                    span_duration_ms(r),
                );
                if let Some(kids) = children.get(&Some(r.span_id.as_str())) {
                    if kids.iter().any(|k| !visited.contains(k.span_id.as_str())) {
                        if depth + 1 >= MAX_TREE_DEPTH {
                            let mut prune: Vec<&SpanRow> = kids.to_vec();
                            while let Some(desc) = prune.pop() {
                                if visited.insert(desc.span_id.as_str()) {
                                    if let Some(subkids) =
                                        children.get(&Some(desc.span_id.as_str()))
                                    {
                                        prune.extend(subkids.iter().copied());
                                    }
                                }
                            }
                            stack.push(Frame::DepthCap(depth + 1));
                        } else {
                            for k in kids.iter().rev() {
                                if !visited.contains(k.span_id.as_str()) {
                                    stack.push(Frame::Node(k, depth + 1));
                                }
                            }
                        }
                    }
                }
            }
        }
        if stack.is_empty() {
            while next_unvisited < rows.len() {
                let r = &rows[next_unvisited];
                next_unvisited += 1;
                if !visited.contains(r.span_id.as_str()) {
                    stack.push(Frame::Node(r, 0));
                    break;
                }
            }
        }
    }
    out
}

fn span_duration_ms(r: &SpanRow) -> String {
    duration_label(Some(&r.start_unix_nano), r.end_unix_nano.as_deref())
}

/// `{ms}ms` between two decimal nanosecond timestamps, `-` if either is
/// missing, unparsable or the end precedes the start.
fn duration_label(start: Option<&str>, end: Option<&str>) -> String {
    match (start, end) {
        (Some(start), Some(end)) => match (start.parse::<u128>(), end.parse::<u128>()) {
            (Ok(s), Ok(e)) if e >= s => format!("{:.1}ms", (e - s) as f64 / 1e6),
            _ => "-".into(),
        },
        _ => "-".into(),
    }
}

#[cfg(test)]
mod tree_tests {
    use super::*;
    use serde_json::json;

    fn span(id: &str, parent: Option<&str>, name: &str, start: &str, end: Option<&str>) -> SpanRow {
        serde_json::from_value(json!({
            "span_id": id, "trace_id": "t", "parent_span_id": parent, "name": name, "kind": 1,
            "start_unix_nano": start, "end_unix_nano": end, "status": 1, "session_id": null,
            "harness": null, "tool_name": null, "tool_use_id": null,
        }))
        .unwrap()
    }

    fn turn(id: &str, ordinal: Option<i64>) -> TurnSummary {
        serde_json::from_value(json!({"turn_id": id, "ordinal": ordinal, "span_count": 1})).unwrap()
    }

    #[test]
    fn tree_rows_show_span_prefix_and_offset_from_the_earliest_start() {
        let rows = [
            span(
                "aaaaaaaa11111111",
                None,
                "turn:1",
                "2000000",
                Some("9000000"),
            ),
            span(
                "bbbbbbbb22222222",
                Some("aaaaaaaa11111111"),
                "Bash",
                "3500000",
                Some("4000000"),
            ),
        ];
        let tree = render_tree(&rows);
        let lines: Vec<&str> = tree.lines().collect();
        assert_eq!(lines[0], "aaaaaaaa +    0.0ms turn:1 [ok] 7.0ms");
        assert_eq!(lines[1], "  bbbbbbbb +    1.5ms Bash [ok] 0.5ms");
    }

    #[test]
    fn tree_tolerates_unparsable_timestamps() {
        let rows = [span("aaaaaaaa11111111", None, "odd", "not-a-number", None)];
        assert_eq!(render_tree(&rows), "aaaaaaaa +        - odd [ok] -\n");
    }

    #[test]
    fn select_turn_maps_ordinals_and_passes_ids_through() {
        let turns = [turn("a", Some(1)), turn("b", Some(2)), turn("c", Some(2))];
        assert_eq!(select_turn("2", &turns).unwrap(), "b", "first match wins");
        assert_eq!(select_turn("prompt-xyz", &turns).unwrap(), "prompt-xyz");
    }

    #[test]
    fn select_turn_reports_a_missing_ordinal() {
        let error = select_turn("9", &[turn("a", Some(1)), turn("r", None)]).unwrap_err();
        assert!(error.to_string().contains("no turn with ordinal 9"));
    }

    #[test]
    fn turns_table_has_the_documented_columns_and_dashes_for_missing_bounds() {
        let rows = [
            TurnSummary {
                start: Some("1000000".into()),
                end: Some("3500000".into()),
                tool_count: Some(4),
                error_count: Some(1),
                span_count: 6,
                ordinal: Some(3),
                ..turn("turn-3", None)
            },
            turn("receipt-only", None),
        ];
        let text = render_turns(&rows).to_string();
        for header in [
            "ordinal", "turn_id", "start", "duration", "spans", "tools", "errors",
        ] {
            assert!(text.contains(header), "{header}");
        }
        assert!(text.contains("2.5ms"));
        let receipt_only = text.lines().find(|l| l.contains("receipt-only")).unwrap();
        assert!(receipt_only.matches(" - ").count() >= 3, "{receipt_only}");
    }

    #[test]
    fn tree_handles_cycles_depth_limits_and_terminal_controls() {
        let cyclic = [
            span(
                "1111111100000001",
                Some("2222222200000002"),
                "a\x1b[31m",
                "1000000",
                None,
            ),
            span(
                "2222222200000002",
                Some("1111111100000001"),
                "b",
                "2000000",
                None,
            ),
        ];
        let cyclic_out = render_tree(&cyclic);
        assert!(cyclic_out.contains("11111111"));
        assert!(cyclic_out.contains("22222222"));
        assert!(!cyclic_out.contains('\x1b'));

        let mut deep = Vec::new();
        for i in 0..80usize {
            let id = format!("d{i:015x}");
            let parent = (i > 0).then(|| format!("d{:015x}", i - 1));
            deep.push(span(
                &id,
                parent.as_deref(),
                &format!("n{i}"),
                "1000000",
                None,
            ));
        }
        let deep_out = render_tree(&deep);
        assert!(deep_out.contains("max tree depth 64 reached"));
        assert!(
            !deep_out.contains("n64"),
            "depth-64+ nodes leaked: {deep_out}"
        );
        assert!(
            !deep_out.contains("n79"),
            "depth-64+ nodes leaked: {deep_out}"
        );

        let mut cyc64 = Vec::new();
        for i in 0..64usize {
            let id = format!("c{i:015x}");
            let parent = if i == 0 {
                format!("c{:015x}", 64 - 1)
            } else {
                format!("c{:015x}", i - 1)
            };
            cyc64.push(span(&id, Some(&parent), &format!("c{i}"), "1000000", None));
        }
        let cyc64_out = render_tree(&cyc64);
        assert!(!cyc64_out.contains("max tree depth 64 reached"));
    }
}
