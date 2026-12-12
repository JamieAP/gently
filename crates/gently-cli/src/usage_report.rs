//! Token usage rollups from the collector's `op=usage`, and their optional
//! client-side weighting by a price table the owner supplies.
//!
//! The collector counts tokens and never prices them. A price table is a
//! local file (`--prices`, or `usage-prices.json` in the state directory);
//! without one, reports carry token counts only. Gently ships no catalogue:
//! a stale built-in price would be confidently wrong, and the harnesses'
//! own estimates (`gently.estimated_cache_write_usd`, `gently.pricing`) stay
//! pass-through attributes. A weighted figure is labelled `configured`, the
//! harness vocabulary for user-supplied prices.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::Path;

/// Group-by dimensions the collector accepts, with the columns each returns.
pub const DIMENSIONS: [(&str, &[&str]); 9] = [
    ("harness", &["harness"]),
    ("model", &["model"]),
    ("session", &["trace_id", "session_id"]),
    ("turn", &["trace_id", "turn_id"]),
    ("agent_type", &["agent_type"]),
    ("agent", &["agent_id", "agent_type"]),
    ("cwd", &["cwd"]),
    ("day", &["day"]),
    ("week", &["week"]),
];

/// Orders the collector sorts by, plus `cost`, which needs a price table and
/// is applied here.
pub const ORDERS: [&str; 11] = [
    "tokens",
    "calls",
    "input",
    "cache_read",
    "cache_write",
    "output",
    "reasoning",
    "prompt_max",
    "over_200k",
    "key",
    "cost",
];

/// The collector's own cap on groups per response.
const MAX_GROUPS: u32 = 1000;

/// What to roll up: dimensions, filters, order and how many groups.
#[derive(Clone, Debug, Default)]
pub struct UsageFilters {
    pub group_by: Vec<String>,
    pub since: Option<String>,
    pub until: Option<String>,
    pub harness: Option<String>,
    pub session_id: Option<String>,
    pub trace_id: Option<String>,
    pub turn_id: Option<String>,
    pub model: Option<String>,
    pub agent: Option<String>,
    pub cwd: Option<String>,
    pub order: Option<String>,
    pub limit: Option<u32>,
}

impl UsageFilters {
    /// Query parameters for `op=usage`. `cost` is never sent: the collector
    /// has no prices.
    pub fn params(&self) -> Vec<(&'static str, String)> {
        let mut p = vec![("op", "usage".to_string())];
        if !self.group_by.is_empty() {
            p.push(("group_by", self.group_by.join(",")));
        }
        for (key, value) in [
            ("since", &self.since),
            ("until", &self.until),
            ("harness", &self.harness),
            ("session_id", &self.session_id),
            ("trace_id", &self.trace_id),
            ("turn_id", &self.turn_id),
            ("model", &self.model),
            ("agent", &self.agent),
            ("cwd", &self.cwd),
        ] {
            if let Some(value) = value {
                p.push((key, value.clone()));
            }
        }
        if let Some(order) = self.order.as_deref().filter(|order| *order != "cost") {
            p.push(("order", order.into()));
        }
        if let Some(limit) = self.limit {
            p.push(("limit", limit.to_string()));
        }
        p
    }
}

/// Token counts of a set of API responses. `output_tokens` includes
/// `reasoning_tokens`; `prompt_tokens` is input + cache read + cache write.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct UsageMetrics {
    pub calls: u64,
    #[serde(default)]
    pub reported_calls: u64,
    #[serde(default)]
    pub error_calls: u64,
    pub input_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    #[serde(default)]
    pub cache_write_5m_tokens: u64,
    #[serde(default)]
    pub cache_write_1h_tokens: u64,
    pub output_tokens: u64,
    #[serde(default)]
    pub reasoning_tokens: u64,
    pub prompt_tokens: u64,
    #[serde(default)]
    pub prompt_tokens_max: Option<u64>,
    #[serde(default)]
    pub calls_over_100k: u64,
    #[serde(default)]
    pub calls_over_200k: u64,
    #[serde(default)]
    pub calls_over_500k: u64,
    #[serde(default)]
    pub first: Option<String>,
    #[serde(default)]
    pub last: Option<String>,
    /// Weighted by the configured price table. Present only when every call
    /// in the set has a price: a set that includes an unpriced model carries
    /// no figure rather than a partial one. Absent (null in `to_json`) then,
    /// and absent without a price table.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated_usd: Option<f64>,
    /// Calls of models the price table does not cover; present (zero when
    /// fully priced) only in a weighted report.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unpriced_calls: Option<u64>,
    /// Prompt plus output tokens of those calls; present with `unpriced_calls`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unpriced_tokens: Option<u64>,
}

/// One group: its dimension values, then its metrics.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UsageGroup {
    #[serde(flatten)]
    pub metrics: UsageMetrics,
    #[serde(flatten)]
    pub keys: BTreeMap<String, Value>,
}

/// How a report was weighted.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Pricing {
    /// Always `configured`: the owner's own table.
    pub source: String,
    pub unpriced_models: Vec<String>,
    pub unpriced_calls: u64,
}

/// The collector's `op=usage` response, optionally weighted.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UsageReport {
    pub group_by: Vec<String>,
    pub groups: Vec<UsageGroup>,
    pub totals: UsageMetrics,
    pub truncated: bool,
    /// Whether the tenant has any usage at all; `None` from a collector that
    /// does not say.
    #[serde(default)]
    pub recorded: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pricing: Option<Pricing>,
}

/// What a report means before its numbers are read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Coverage {
    /// Nothing was ever captured: zeros are not a measurement.
    NeverRecorded,
    /// Usage exists, but none matches these filters.
    NoMatch,
    Some,
}

pub const NEVER_RECORDED: &str = "No token usage has been recorded for this tenant. Usage \
    capture needs this release on the capturing machine with capture_usage enabled (Claude \
    Code / Antigravity), Codex 0.172.0 or later re-initialised with `gently init --codex`, and a \
    collector started from this release. Sessions before that have no usage.";
pub const NO_MATCH: &str = "No model requests match these filters.";

/// Said wherever usage is shown while this device does not read Claude or
/// Antigravity transcripts, so missing usage is never mistaken for none spent.
pub const CAPTURE_OFF: &str = "Transcript usage capture (Claude Code / Antigravity) is off on \
    this device (capture_usage is unset or false), so Claude and Antigravity sessions captured \
    here record no token usage. Turn it on with `capture_usage = true` in config.toml or \
    `gently init --claude` / `gently init --antigravity` (GENTLY_CAPTURE_USAGE=1 for one \
    process). Codex usage does not depend on it.";

/// Add the capture-off hint to a JSON report when this device reads no
/// Claude transcripts.
pub fn with_capture_hint(mut report: Value, capture_usage: bool) -> Value {
    if let (false, Some(object)) = (capture_usage, report.as_object_mut()) {
        object.insert("usage_capture".into(), "off".into());
        object.insert("usage_capture_note".into(), CAPTURE_OFF.into());
    }
    report
}

impl UsageReport {
    pub fn coverage(&self) -> Coverage {
        match (self.recorded, self.totals.calls) {
            (Some(false), _) => Coverage::NeverRecorded,
            (_, 0) => Coverage::NoMatch,
            _ => Coverage::Some,
        }
    }

    /// The report as JSON, with a `note` when its numbers are not data.
    pub fn to_json(&self) -> Result<Value> {
        let mut value = serde_json::to_value(self)?;
        let note = match self.coverage() {
            Coverage::NeverRecorded => Some(NEVER_RECORDED),
            Coverage::NoMatch => Some(NO_MATCH),
            Coverage::Some => None,
        };
        if let (Some(note), Some(object)) = (note, value.as_object_mut()) {
            object.insert("note".into(), note.into());
        }
        if self.pricing.is_some() {
            null_unpriced_figures(&mut value);
        }
        Ok(value)
    }
}

/// In a weighted report, a group or total without a figure says `null`
/// outright: absent would read the same as "no price table".
fn null_unpriced_figures(report: &mut Value) {
    let null_figure = |metrics: &mut Value| {
        if let Some(object) = metrics.as_object_mut() {
            object.entry("estimated_usd").or_insert(Value::Null);
        }
    };
    if let Some(groups) = report.get_mut("groups").and_then(Value::as_array_mut) {
        groups.iter_mut().for_each(&null_figure);
    }
    if let Some(totals) = report.get_mut("totals") {
        null_figure(totals);
    }
}

/// Why a usage report could not be made. Messages are fixed: they never
/// echo caller-chosen values, so the MCP server can return them as they are.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum UsageFailure {
    #[error("unknown usage dimension; group by up to four of harness, model, session, turn, agent_type, agent, cwd, day, week")]
    Dimension,
    #[error("unknown usage order; use tokens, calls, input, cache_read, cache_write, output, reasoning, prompt_max, over_200k, key or cost")]
    Order,
    #[error("ordering by cost needs a price table (--prices, or usage-prices.json in the state directory)")]
    CostNeedsPrices,
    #[error("the price table is unreadable or invalid; see the usage-prices.json format in the CLI reference")]
    Prices,
    #[error("price weighting needs every group and more than 1000 matched; narrow the query by time, harness or session")]
    TooManyToPrice,
}

/// Validate dimensions and order before asking the collector.
pub fn validate(filters: &UsageFilters, priced: bool) -> Result<(), UsageFailure> {
    let known = |d: &String| DIMENSIONS.iter().any(|(name, _)| name == d);
    let has_duplicate = filters
        .group_by
        .iter()
        .enumerate()
        .any(|(i, dim)| filters.group_by[i + 1..].contains(dim));
    let effective_dims = filters.group_by.len()
        + usize::from(priced && !filters.group_by.iter().any(|d| d == "model"));
    if has_duplicate
        || filters.group_by.len() > 4
        || effective_dims > 4
        || !filters.group_by.iter().all(known)
    {
        return Err(UsageFailure::Dimension);
    }
    match filters.order.as_deref() {
        Some(order) if !ORDERS.contains(&order) => Err(UsageFailure::Order),
        Some("cost") if !priced => Err(UsageFailure::CostNeedsPrices),
        _ => Ok(()),
    }
}

/// USD per million tokens for one model (or model prefix).
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rates {
    pub input: f64,
    pub cache_read: f64,
    /// Also the rate for cache writes with no reported TTL (Codex).
    pub cache_write_5m: f64,
    pub cache_write_1h: f64,
    /// Output, reasoning included.
    pub output: f64,
}

/// A price table: `{"usd_per_million_tokens": {"<model or prefix*>": Rates}}`.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PriceTable {
    usd_per_million_tokens: BTreeMap<String, Rates>,
}

impl PriceTable {
    pub fn load(path: &Path) -> Result<Self> {
        use std::io::Read;
        const MAX_PRICE_TABLE_BYTES: usize = 256 * 1024;
        let file = crate::local_raw::open_regular_owned_file(path)
            .with_context(|| format!("cannot read price table {}", path.display()))
            .context(UsageFailure::Prices)?;
        let mut bytes = Vec::new();
        file.take((MAX_PRICE_TABLE_BYTES + 1) as u64)
            .read_to_end(&mut bytes)
            .with_context(|| format!("cannot read price table {}", path.display()))
            .context(UsageFailure::Prices)?;
        anyhow::ensure!(bytes.len() <= MAX_PRICE_TABLE_BYTES, UsageFailure::Prices);
        let text = std::str::from_utf8(&bytes)
            .with_context(|| format!("invalid UTF-8 in price table {}", path.display()))
            .context(UsageFailure::Prices)?;
        Self::parse(text)
            .with_context(|| format!("invalid price table {}", path.display()))
            .context(UsageFailure::Prices)
    }

    pub fn parse(text: &str) -> Result<Self> {
        const MAX_RATE_USD_PER_M: f64 = 1_000_000_000.0;
        let table: Self = serde_json::from_str(text)?;
        for (model, rates) in &table.usd_per_million_tokens {
            let all = [
                rates.input,
                rates.cache_read,
                rates.cache_write_5m,
                rates.cache_write_1h,
                rates.output,
            ];
            anyhow::ensure!(
                all.iter()
                    .all(|rate| rate.is_finite() && *rate >= 0.0 && *rate <= MAX_RATE_USD_PER_M),
                "rates for {model} must be finite, non-negative and at most {MAX_RATE_USD_PER_M}"
            );
        }
        Ok(table)
    }

    /// An exact model name wins; otherwise the longest `prefix*` that matches.
    pub fn rates(&self, model: &str) -> Option<&Rates> {
        self.usd_per_million_tokens.get(model).or_else(|| {
            self.usd_per_million_tokens
                .iter()
                .filter_map(|(pattern, rates)| {
                    let prefix = pattern.strip_suffix('*')?;
                    model.starts_with(prefix).then_some((prefix.len(), rates))
                })
                .max_by_key(|(len, _)| *len)
                .map(|(_, rates)| rates)
        })
    }
}

/// The weighted cost of a set of calls of one model. Cache writes beyond
/// the 5m/1h split (Codex reports no TTL) take the 5m rate.
pub fn cost(metrics: &UsageMetrics, rates: &Rates) -> f64 {
    let split = metrics
        .cache_write_5m_tokens
        .saturating_add(metrics.cache_write_1h_tokens);
    let unsplit = metrics.cache_write_tokens.saturating_sub(split);
    let weighted = [
        (metrics.input_tokens, rates.input),
        (metrics.cache_read_tokens, rates.cache_read),
        (
            metrics.cache_write_5m_tokens.saturating_add(unsplit),
            rates.cache_write_5m,
        ),
        (metrics.cache_write_1h_tokens, rates.cache_write_1h),
        (metrics.output_tokens, rates.output),
    ];
    weighted
        .iter()
        .map(|(tokens, rate)| (*tokens as f64 / 1_000_000.0) * rate)
        .sum()
}

/// The collector request a priced report needs: every row, split by model.
pub fn priced_request(filters: &UsageFilters) -> UsageFilters {
    let mut request = filters.clone();
    if !request.group_by.iter().any(|d| d == "model") {
        request.group_by.push("model".into());
    }
    request.order = Some("tokens".into());
    request.limit = Some(MAX_GROUPS);
    request
}

/// A by-model group weighted at its model's rates. Without rates the group
/// has no figure at all, never a partial one, and says how much it left out.
fn priced(metrics: UsageMetrics, rates: Option<&Rates>) -> UsageMetrics {
    match rates {
        Some(rates) => {
            let usd = cost(&metrics, rates);
            UsageMetrics {
                estimated_usd: usd.is_finite().then_some(usd),
                unpriced_calls: Some(0),
                unpriced_tokens: Some(0),
                ..metrics
            }
        }
        None => UsageMetrics {
            estimated_usd: None,
            unpriced_calls: Some(metrics.calls),
            unpriced_tokens: Some(metrics.prompt_tokens.saturating_add(metrics.output_tokens)),
            ..metrics
        },
    }
}

/// The totals of a weighted report: a figure only when every group has one.
fn priced_totals(totals: UsageMetrics, groups: &[UsageGroup]) -> UsageMetrics {
    let sum = |part: fn(&UsageMetrics) -> Option<u64>| {
        groups.iter().try_fold(0u64, |acc, g| {
            part(&g.metrics).map(|v| acc.saturating_add(v))
        })
    };
    UsageMetrics {
        estimated_usd: groups
            .iter()
            .map(|g| g.metrics.estimated_usd)
            .sum::<Option<f64>>()
            .filter(|v| v.is_finite()),
        unpriced_calls: sum(|m| m.unpriced_calls),
        unpriced_tokens: sum(|m| m.unpriced_tokens),
        ..totals
    }
}

/// Weight a by-model report and fold it back to the requested grouping,
/// order and limit. Every row must be present: a truncated report would
/// misstate any group whose models were cut off.
pub fn weigh(
    by_model: UsageReport,
    filters: &UsageFilters,
    prices: &PriceTable,
) -> Result<UsageReport> {
    anyhow::ensure!(!by_model.truncated, UsageFailure::TooManyToPrice);
    let mut unpriced_models = Vec::new();
    let mut unpriced_calls: u64 = 0;
    let keep_model = filters.group_by.iter().any(|d| d == "model");
    let mut folded: Vec<UsageGroup> = Vec::new();
    for mut group in by_model.groups {
        let model = group
            .keys
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let rates = prices.rates(&model);
        if rates.is_none() {
            unpriced_calls = unpriced_calls.saturating_add(group.metrics.calls);
            if !unpriced_models.contains(&model) {
                unpriced_models.push(model);
            }
        }
        group.metrics = priced(group.metrics, rates);
        if !keep_model {
            group.keys.remove("model");
        }
        match folded.iter_mut().find(|other| other.keys == group.keys) {
            Some(other) => other.metrics = merge(&other.metrics, &group.metrics),
            None => folded.push(group),
        }
    }
    let totals = priced_totals(by_model.totals, &folded);
    sort(
        &mut folded,
        filters.order.as_deref().unwrap_or("tokens"),
        &filters.group_by,
    );
    let limit = filters.limit.unwrap_or(50).clamp(1, MAX_GROUPS) as usize;
    let truncated = folded.len() > limit;
    folded.truncate(limit);
    unpriced_models.sort();
    Ok(UsageReport {
        group_by: filters.group_by.clone(),
        groups: folded,
        totals,
        truncated,
        recorded: by_model.recorded,
        pricing: Some(Pricing {
            source: "configured".into(),
            unpriced_models,
            unpriced_calls,
        }),
    })
}

/// The price table in effect: `--prices` when given, else
/// `usage-prices.json` in the state directory when present, else none.
pub fn price_table(state_dir: &Path, explicit: Option<&Path>) -> Result<Option<PriceTable>> {
    match explicit {
        Some(path) => PriceTable::load(path).map(Some),
        None => {
            let default = state_dir.join(PRICES_FILE);
            match std::fs::symlink_metadata(&default) {
                Ok(_) => PriceTable::load(&default).map(Some),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(error) => Err(anyhow::Error::new(error)
                    .context(format!("cannot inspect price table {}", default.display()))
                    .context(UsageFailure::Prices)),
            }
        }
    }
}

/// The optional price table's file name in the state directory.
pub const PRICES_FILE: &str = "usage-prices.json";

/// Ask the collector for a rollup and weigh it when a price table is set.
pub async fn report(
    client: &crate::query_client::QueryClient,
    filters: &UsageFilters,
    prices: Option<&PriceTable>,
) -> Result<UsageReport> {
    validate(filters, prices.is_some())?;
    match prices {
        None => client.usage(filters).await,
        Some(prices) => weigh(
            client.usage(&priced_request(filters)).await?,
            filters,
            prices,
        ),
    }
}

/// Metrics of the union of two disjoint call sets.
fn merge(a: &UsageMetrics, b: &UsageMetrics) -> UsageMetrics {
    let earliest = |x: &Option<String>, y: &Option<String>, pick_min: bool| -> Option<String> {
        match (x, y) {
            (Some(x), Some(y)) => {
                let (nx, ny) = (
                    x.parse::<u128>().unwrap_or(0),
                    y.parse::<u128>().unwrap_or(0),
                );
                Some(if (nx <= ny) == pick_min {
                    x.clone()
                } else {
                    y.clone()
                })
            }
            (x, y) => x.clone().or_else(|| y.clone()),
        }
    };
    UsageMetrics {
        calls: a.calls.saturating_add(b.calls),
        reported_calls: a.reported_calls.saturating_add(b.reported_calls),
        error_calls: a.error_calls.saturating_add(b.error_calls),
        input_tokens: a.input_tokens.saturating_add(b.input_tokens),
        cache_read_tokens: a.cache_read_tokens.saturating_add(b.cache_read_tokens),
        cache_write_tokens: a.cache_write_tokens.saturating_add(b.cache_write_tokens),
        cache_write_5m_tokens: a
            .cache_write_5m_tokens
            .saturating_add(b.cache_write_5m_tokens),
        cache_write_1h_tokens: a
            .cache_write_1h_tokens
            .saturating_add(b.cache_write_1h_tokens),
        output_tokens: a.output_tokens.saturating_add(b.output_tokens),
        reasoning_tokens: a.reasoning_tokens.saturating_add(b.reasoning_tokens),
        prompt_tokens: a.prompt_tokens.saturating_add(b.prompt_tokens),
        prompt_tokens_max: a.prompt_tokens_max.max(b.prompt_tokens_max),
        calls_over_100k: a.calls_over_100k.saturating_add(b.calls_over_100k),
        calls_over_200k: a.calls_over_200k.saturating_add(b.calls_over_200k),
        calls_over_500k: a.calls_over_500k.saturating_add(b.calls_over_500k),
        first: earliest(&a.first, &b.first, true),
        last: earliest(&a.last, &b.last, false),
        // A figure only if both halves have one: never a partial sum.
        estimated_usd: a
            .estimated_usd
            .zip(b.estimated_usd)
            .map(|(x, y)| x + y)
            .filter(|v| v.is_finite()),
        unpriced_calls: a
            .unpriced_calls
            .zip(b.unpriced_calls)
            .map(|(x, y)| x.saturating_add(y)),
        unpriced_tokens: a
            .unpriced_tokens
            .zip(b.unpriced_tokens)
            .map(|(x, y)| x.saturating_add(y)),
    }
}

/// The collector's orders, re-applied after folding: descending by the
/// metric, then ascending by the group's columns. Under `cost`, groups with
/// no figure (an unpriced model in them) come after every priced group.
fn sort(groups: &mut [UsageGroup], order: &str, dimensions: &[String]) {
    let columns: Vec<&str> = key_columns(dimensions);
    let key = |g: &UsageGroup| -> Vec<String> {
        columns
            .iter()
            .map(|c| match g.keys.get(*c) {
                None | Some(Value::Null) => String::new(),
                Some(Value::String(s)) => format!("\u{1}{s}"),
                Some(other) => format!("\u{1}{other}"),
            })
            .collect()
    };
    // (has no figure, metric): groups without a figure sort after the rest.
    let rank = |g: &UsageGroup| -> (bool, f64) {
        let m = &g.metrics;
        match order {
            "cost" => (m.estimated_usd.is_none(), m.estimated_usd.unwrap_or(0.0)),
            "calls" => (false, m.calls as f64),
            "input" => (false, m.input_tokens as f64),
            "cache_read" => (false, m.cache_read_tokens as f64),
            "cache_write" => (false, m.cache_write_tokens as f64),
            "output" => (false, m.output_tokens as f64),
            "reasoning" => (false, m.reasoning_tokens as f64),
            "prompt_max" => (false, m.prompt_tokens_max.unwrap_or(0) as f64),
            "over_200k" => (false, m.calls_over_200k as f64),
            "key" => (false, 0.0),
            _ => (
                false,
                m.prompt_tokens.saturating_add(m.output_tokens) as f64,
            ),
        }
    };
    groups.sort_by(|a, b| {
        let (a_rank, b_rank) = (rank(a), rank(b));
        a_rank
            .0
            .cmp(&b_rank.0)
            .then_with(|| b_rank.1.total_cmp(&a_rank.1))
            .then_with(|| key(a).cmp(&key(b)))
    });
}

/// The output columns of a grouping, in order, without repeats.
pub fn key_columns(dimensions: &[String]) -> Vec<&'static str> {
    let mut columns = Vec::new();
    for dimension in dimensions {
        if let Some((_, cols)) = DIMENSIONS.iter().find(|(name, _)| name == dimension) {
            for col in *cols {
                if !columns.contains(col) {
                    columns.push(*col);
                }
            }
        }
    }
    columns
}

/// `7d`, `24h` or `90m` before `now`, as decimal Unix nanoseconds.
pub fn since_last(window: &str, now_unix_nanos: u128) -> Result<String> {
    anyhow::ensure!(
        window.is_ascii() && window.len() >= 2,
        "invalid window {window}; use e.g. 7d, 24h or 90m"
    );
    let (count, unit) = window.split_at(window.len() - 1);
    let count: u128 = count
        .parse()
        .ok()
        .filter(|n| *n > 0)
        .with_context(|| format!("invalid window {window}; use e.g. 7d, 24h or 90m"))?;
    let seconds: u128 = match unit {
        "d" => 86_400,
        "h" => 3_600,
        "m" => 60,
        _ => anyhow::bail!("invalid window {window}; use e.g. 7d, 24h or 90m"),
    };
    let nanos = count
        .checked_mul(seconds)
        .and_then(|s| s.checked_mul(1_000_000_000))
        .with_context(|| format!("invalid window {window}; use e.g. 7d, 24h or 90m"))?;
    Ok(now_unix_nanos.saturating_sub(nanos).to_string())
}

/// A token count for a table cell: exact below 10k, then k / M / B.
pub fn compact(n: u64) -> String {
    match n {
        0..=9_999 => n.to_string(),
        10_000..=999_999 => format!("{:.1}k", n as f64 / 1e3),
        1_000_000..=999_999_999 => format!("{:.2}M", n as f64 / 1e6),
        _ => format!("{:.2}B", n as f64 / 1e9),
    }
}

/// The report as a table and a summary, or why there is nothing to show.
pub fn render(report: &UsageReport) -> String {
    match report.coverage() {
        Coverage::NeverRecorded => return NEVER_RECORDED.into(),
        Coverage::NoMatch => return NO_MATCH.into(),
        Coverage::Some => {}
    }
    let columns = key_columns(&report.group_by);
    let priced = report.pricing.is_some();
    let mut table = comfy_table::Table::new();
    let mut header: Vec<String> = columns.iter().map(|c| c.to_string()).collect();
    header.extend(
        [
            "calls",
            "input",
            "cache_read",
            "cache_write",
            "output",
            "reasoning",
            "max_prompt",
            ">200k",
        ]
        .map(String::from),
    );
    if priced {
        header.push("est_usd".into());
    }
    table.set_header(header);
    for group in &report.groups {
        let m = &group.metrics;
        let mut row: Vec<String> = columns
            .iter()
            .map(|c| match group.keys.get(*c) {
                None | Some(Value::Null) => "-".into(),
                Some(Value::String(s)) => crate::terminal::sanitize_terminal_text(s),
                Some(other) => crate::terminal::sanitize_terminal_text(&other.to_string()),
            })
            .collect();
        row.extend([
            m.calls.to_string(),
            compact(m.input_tokens),
            compact(m.cache_read_tokens),
            compact(m.cache_write_tokens),
            compact(m.output_tokens),
            compact(m.reasoning_tokens),
            m.prompt_tokens_max.map_or("-".into(), compact),
            m.calls_over_200k.to_string(),
        ]);
        if priced {
            row.push(m.estimated_usd.map_or("-".into(), usd));
        }
        table.add_row(row);
    }
    let mut out = format!("{table}\n{}", summary(&report.totals));
    if report.truncated {
        out.push_str(&format!(
            "\nShowing the top {} groups; raise --limit to see more.",
            report.groups.len()
        ));
    }
    if let Some(pricing) = &report.pricing {
        let total = report.totals.estimated_usd.map_or("-".into(), usd);
        out.push_str(&format!("\nEstimated USD (configured prices): {total}"));
        if pricing.unpriced_calls > 0 {
            let clean_models: Vec<String> = pricing
                .unpriced_models
                .iter()
                .map(|m| crate::terminal::sanitize_terminal_text(m))
                .collect();
            out.push_str(&format!(
                "\n{} calls ({} tokens) of models without a configured price ({}): a group or total that includes them shows - instead of a partial figure.",
                pricing.unpriced_calls,
                compact(report.totals.unpriced_tokens.unwrap_or(0)),
                clean_models.join(", ")
            ));
        }
    }
    out
}

/// Dollars to cents, or to a hundredth of a cent below one dollar.
fn usd(amount: f64) -> String {
    match amount < 1.0 {
        true => format!("{amount:.4}"),
        false => format!("{amount:.2}"),
    }
}

/// One line of totals, with each token type kept apart.
pub fn summary(t: &UsageMetrics) -> String {
    let share = |part: u64| match t.prompt_tokens {
        0 => 0.0,
        all => part as f64 * 100.0 / all as f64,
    };
    format!(
        "Total: {} calls; prompt {} = uncached {} + cache read {} ({:.1}%) + cache write {}; \
         output {} (reasoning {}); largest prompt {}; calls over 100k/200k/500k: {}/{}/{}",
        t.calls,
        compact(t.prompt_tokens),
        compact(t.input_tokens),
        compact(t.cache_read_tokens),
        share(t.cache_read_tokens),
        compact(t.cache_write_tokens),
        compact(t.output_tokens),
        compact(t.reasoning_tokens),
        t.prompt_tokens_max.map_or("-".into(), compact),
        t.calls_over_100k,
        t.calls_over_200k,
        t.calls_over_500k,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn metrics(
        model_calls: u64,
        input: u64,
        read: u64,
        w5m: u64,
        w1h: u64,
        output: u64,
    ) -> UsageMetrics {
        UsageMetrics {
            calls: model_calls,
            reported_calls: model_calls,
            input_tokens: input,
            cache_read_tokens: read,
            cache_write_tokens: w5m + w1h,
            cache_write_5m_tokens: w5m,
            cache_write_1h_tokens: w1h,
            output_tokens: output,
            prompt_tokens: input + read + w5m + w1h,
            prompt_tokens_max: Some(input + read + w5m + w1h),
            ..Default::default()
        }
    }

    fn group(keys: Value, m: UsageMetrics) -> UsageGroup {
        UsageGroup {
            metrics: m,
            keys: serde_json::from_value(keys).unwrap(),
        }
    }

    const PRICES: &str = r#"{"usd_per_million_tokens": {
        "model-a": {"input": 3, "cache_read": 0.3, "cache_write_5m": 3.75, "cache_write_1h": 6, "output": 15},
        "model-b*": {"input": 1, "cache_read": 0.1, "cache_write_5m": 1.25, "cache_write_1h": 2, "output": 5},
        "model-b-large*": {"input": 10, "cache_read": 1, "cache_write_5m": 12.5, "cache_write_1h": 20, "output": 50}}}"#;

    #[test]
    fn a_collector_group_keeps_its_keys_and_metrics_apart() {
        let wire = json!({"session_id": "s", "trace_id": "t", "calls": 2, "reported_calls": 2,
            "error_calls": 0, "input_tokens": 1, "cache_read_tokens": 2, "cache_write_tokens": 3,
            "cache_write_5m_tokens": 3, "cache_write_1h_tokens": 0, "output_tokens": 4,
            "reasoning_tokens": 1, "prompt_tokens": 6, "prompt_tokens_max": 5, "calls_over_100k": 0,
            "calls_over_200k": 0, "calls_over_500k": 0, "first": "1", "last": "2"});
        let group: UsageGroup = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(group.keys.len(), 2);
        assert_eq!(group.metrics.cache_write_5m_tokens, 3);
        assert_eq!(serde_json::to_value(&group).unwrap(), wire);
    }

    #[test]
    fn exact_model_prices_beat_the_longest_matching_prefix() {
        let table = PriceTable::parse(PRICES).unwrap();
        assert_eq!(table.rates("model-a").unwrap().input, 3.0);
        assert_eq!(table.rates("model-b-small").unwrap().input, 1.0);
        assert_eq!(table.rates("model-b-large-2").unwrap().input, 10.0);
        assert!(table.rates("model-a-2").is_none());
        assert!(PriceTable::parse(r#"{"usd_per_million_tokens": {"m": {"input": -1, "cache_read": 0, "cache_write_5m": 0, "cache_write_1h": 0, "output": 0}}}"#).is_err());
        assert!(PriceTable::parse(r#"{"usd_per_million_tokens": {"m": {"input": 1}}}"#).is_err());
        assert!(PriceTable::parse(r#"{"prices": {}}"#).is_err());
    }

    #[test]
    fn cost_prices_every_token_type_at_its_own_rate() {
        let rates = PriceTable::parse(PRICES)
            .unwrap()
            .rates("model-a")
            .unwrap()
            .clone();
        // 1M of each: 3 + 0.3 + 3.75 + 6 + 15.
        let m = metrics(1, 1_000_000, 1_000_000, 1_000_000, 1_000_000, 1_000_000);
        assert!((cost(&m, &rates) - 28.05).abs() < 1e-9);
        // A cache write with no TTL split (Codex) takes the 5m rate.
        let codex = UsageMetrics {
            cache_write_tokens: 1_000_000,
            ..Default::default()
        };
        assert!((cost(&codex, &rates) - 3.75).abs() < 1e-9);
    }

    fn by_session_and_model() -> UsageReport {
        UsageReport {
            group_by: vec!["session".into(), "model".into()],
            groups: vec![
                group(
                    json!({"trace_id": "t1", "session_id": "s1", "model": "model-a"}),
                    metrics(2, 10, 1_000_000, 0, 0, 100),
                ),
                group(
                    json!({"trace_id": "t2", "session_id": "s2", "model": "model-b-small"}),
                    metrics(1, 10, 3_000_000, 0, 0, 100),
                ),
                group(
                    json!({"trace_id": "t1", "session_id": "s1", "model": "model-z"}),
                    metrics(4, 1, 1, 0, 0, 1),
                ),
            ],
            totals: metrics(7, 21, 4_000_001, 0, 0, 201),
            truncated: false,
            recorded: Some(true),
            pricing: None,
        }
    }

    fn weighed_by_session(order: &str) -> Value {
        let filters = UsageFilters {
            group_by: vec!["session".into()],
            order: Some(order.into()),
            ..Default::default()
        };
        let prices = PriceTable::parse(PRICES).unwrap();
        weigh(by_session_and_model(), &filters, &prices)
            .unwrap()
            .to_json()
            .unwrap()
    }

    #[test]
    fn weighing_folds_models_back_into_the_requested_groups() {
        let report = weighed_by_session("key");
        let groups = report["groups"].as_array().unwrap();
        let sessions: Vec<_> = groups
            .iter()
            .map(|g| (g["session_id"].clone(), g["calls"].clone()))
            .collect();
        assert_eq!(sessions, [(json!("s1"), json!(6)), (json!("s2"), json!(1))]);
        // s2 is fully priced: 3M cache reads of model-b-small at 0.1, plus a little.
        let s2 = groups[1]["estimated_usd"].as_f64().unwrap();
        assert!((s2 - (0.3 + 10.0 * 1e-6 + 100.0 * 5e-6)).abs() < 1e-9);
        assert_eq!(groups[0]["cache_read_tokens"], 1_000_001);
        assert!(groups.iter().all(|g| g.get("model").is_none()));
        assert_eq!(report["pricing"]["source"], "configured");
        assert_eq!(report["pricing"]["unpriced_models"], json!(["model-z"]));
        assert_eq!(report["pricing"]["unpriced_calls"], 4);
        assert_eq!(report["totals"]["calls"], 7);
    }

    #[test]
    fn a_group_mixing_priced_and_unpriced_models_has_no_partial_figure() {
        let report = weighed_by_session("key");
        let groups = report["groups"].as_array().unwrap();
        // s1 mixes model-a (priced, 2 calls) with model-z (unpriced, 4 calls, 3 tokens).
        assert_eq!(groups[0]["session_id"], "s1");
        assert_eq!(groups[0]["estimated_usd"], Value::Null);
        assert_eq!(groups[0]["unpriced_calls"], 4);
        assert_eq!(groups[0]["unpriced_tokens"], 3);
        // s2 is fully priced and keeps its figure, with nothing unpriced.
        assert!(groups[1]["estimated_usd"].as_f64().unwrap() > 0.0);
        assert_eq!(groups[1]["unpriced_calls"], 0);
        assert_eq!(groups[1]["unpriced_tokens"], 0);
        // The total includes the unpriced model, so it is not a figure either.
        assert_eq!(report["totals"]["estimated_usd"], Value::Null);
        assert_eq!(report["totals"]["unpriced_calls"], 4);
        assert_eq!(report["totals"]["unpriced_tokens"], 3);
    }

    #[test]
    fn a_fully_priced_report_totals_its_groups() {
        let filters = UsageFilters {
            group_by: vec!["session".into()],
            ..Default::default()
        };
        let mut by_model = by_session_and_model();
        by_model.groups.pop();
        by_model.totals = metrics(3, 20, 4_000_000, 0, 0, 200);
        let prices = PriceTable::parse(PRICES).unwrap();
        let report = weigh(by_model, &filters, &prices)
            .unwrap()
            .to_json()
            .unwrap();
        let groups = report["groups"].as_array().unwrap();
        let sum: f64 = groups
            .iter()
            .map(|g| g["estimated_usd"].as_f64().unwrap())
            .sum();
        assert!((report["totals"]["estimated_usd"].as_f64().unwrap() - sum).abs() < 1e-12);
        assert_eq!(report["totals"]["unpriced_calls"], 0);
        assert_eq!(report["pricing"]["unpriced_calls"], 0);
    }

    #[test]
    fn cost_order_puts_groups_without_a_figure_last_whatever_their_size() {
        let report = weighed_by_session("cost");
        let order: Vec<_> = report["groups"]
            .as_array()
            .unwrap()
            .iter()
            .map(|g| g["session_id"].clone())
            .collect();
        // s1 is the larger group by tokens, but it has no figure.
        assert_eq!(order, [json!("s2"), json!("s1")]);
        assert_eq!(
            report["groups"][1]["estimated_usd"],
            Value::Null,
            "the unpriced group is explicit, not absent"
        );
        // Several null groups keep the group-column tiebreak.
        let mut by_model = by_session_and_model();
        by_model.groups = vec![
            group(
                json!({"trace_id": "t9", "session_id": "s9", "model": "model-z"}),
                metrics(1, 1, 1, 0, 0, 1),
            ),
            group(
                json!({"trace_id": "t3", "session_id": "s3", "model": "model-z"}),
                metrics(1, 1, 1, 0, 0, 1),
            ),
            group(
                json!({"trace_id": "t5", "session_id": "s5", "model": "model-a"}),
                metrics(1, 1, 1, 0, 0, 1),
            ),
        ];
        let filters = UsageFilters {
            group_by: vec!["session".into()],
            order: Some("cost".into()),
            ..Default::default()
        };
        let report = weigh(by_model, &filters, &PriceTable::parse(PRICES).unwrap()).unwrap();
        let order: Vec<_> = report
            .groups
            .iter()
            .map(|g| g.keys["session_id"].clone())
            .collect();
        assert_eq!(order, [json!("s5"), json!("s3"), json!("s9")]);
    }

    #[test]
    fn the_table_shows_a_dash_and_says_why() {
        let filters = UsageFilters {
            group_by: vec!["session".into()],
            ..Default::default()
        };
        let report = weigh(
            by_session_and_model(),
            &filters,
            &PriceTable::parse(PRICES).unwrap(),
        )
        .unwrap();
        let text = render(&report);
        assert!(text.contains("est_usd"), "{text}");
        assert!(
            text.contains("without a configured price") && text.contains("model-z"),
            "{text}"
        );
        assert!(!text.contains("are not included"), "{text}");
    }

    #[test]
    fn weighing_refuses_a_truncated_report_and_cost_order_needs_prices() {
        let prices = PriceTable::parse(PRICES).unwrap();
        let truncated = UsageReport {
            truncated: true,
            ..by_session_and_model()
        };
        assert!(weigh(truncated, &UsageFilters::default(), &prices).is_err());
        let cost_order = UsageFilters {
            order: Some("cost".into()),
            ..Default::default()
        };
        assert!(validate(&cost_order, false).is_err());
        assert!(validate(&cost_order, true).is_ok());
        assert!(validate(
            &UsageFilters {
                group_by: vec!["price".into()],
                ..Default::default()
            },
            false
        )
        .is_err());
        assert!(
            !cost_order.params().iter().any(|(k, _)| *k == "order"),
            "cost is client-side"
        );
        let request = priced_request(&UsageFilters {
            group_by: vec!["day".into()],
            limit: Some(3),
            ..Default::default()
        });
        assert_eq!(
            (request.group_by, request.limit),
            (vec!["day".to_string(), "model".to_string()], Some(1000))
        );
    }

    #[test]
    fn a_report_says_when_its_zeros_are_not_data() {
        let empty = UsageReport {
            group_by: vec!["model".into()],
            groups: vec![],
            totals: UsageMetrics::default(),
            truncated: false,
            recorded: Some(false),
            pricing: None,
        };
        assert_eq!(empty.coverage(), Coverage::NeverRecorded);
        assert!(render(&empty).starts_with("No token usage has been recorded"));
        assert_eq!(empty.to_json().unwrap()["note"], NEVER_RECORDED);
        let unmatched = UsageReport {
            recorded: Some(true),
            ..empty.clone()
        };
        assert_eq!(render(&unmatched), NO_MATCH);
        let old_collector = UsageReport {
            recorded: None,
            ..empty
        };
        assert_eq!(old_collector.coverage(), Coverage::NoMatch);
        assert!(by_session_and_model()
            .to_json()
            .unwrap()
            .get("note")
            .is_none());
    }

    #[test]
    fn windows_and_compact_counts() {
        assert_eq!(
            since_last("2d", 10 * 86_400 * 1_000_000_000).unwrap(),
            (8u128 * 86_400 * 1_000_000_000).to_string()
        );
        assert_eq!(
            since_last("90m", 6_000_000_000_000).unwrap(),
            "600000000000"
        );
        for bad in [
            "",
            "d",
            "0d",
            "7w",
            "-1d",
            "7é",
            "9999999999999999999999999999999d",
        ] {
            assert!(since_last(bad, 1).is_err(), "{bad}");
        }
        assert_eq!(
            [
                compact(9_999),
                compact(12_345),
                compact(4_560_000),
                compact(1_230_000_000)
            ],
            ["9999", "12.3k", "4.56M", "1.23B"]
        );
    }

    #[test]
    fn validate_rejects_duplicates_and_priced_dimension_overflow_and_price_table_enforces_bounds() {
        let dup = UsageFilters {
            group_by: vec!["day".into(), "day".into()],
            ..Default::default()
        };
        assert_eq!(validate(&dup, false).unwrap_err(), UsageFailure::Dimension);

        let four_no_model = UsageFilters {
            group_by: vec![
                "day".into(),
                "harness".into(),
                "session".into(),
                "turn".into(),
            ],
            ..Default::default()
        };
        assert!(validate(&four_no_model, false).is_ok());
        assert_eq!(
            validate(&four_no_model, true).unwrap_err(),
            UsageFailure::Dimension
        );

        let four_with_model = UsageFilters {
            group_by: vec![
                "day".into(),
                "model".into(),
                "session".into(),
                "turn".into(),
            ],
            ..Default::default()
        };
        assert!(validate(&four_with_model, true).is_ok());

        let m = UsageMetrics {
            input_tokens: u64::MAX,
            cache_write_5m_tokens: u64::MAX,
            cache_write_1h_tokens: u64::MAX,
            cache_write_tokens: 10,
            ..Default::default()
        };
        let r = Rates {
            input: 1.0,
            cache_read: 0.0,
            cache_write_5m: 1.0,
            cache_write_1h: 0.0,
            output: 0.0,
        };
        assert!(cost(&m, &r).is_finite());

        let dir = tempfile::tempdir().unwrap();
        let big = dir.path().join("big-prices.json");
        std::fs::write(&big, vec![b' '; 256 * 1024 + 1]).unwrap();
        assert!(PriceTable::load(&big).is_err());

        #[cfg(unix)]
        {
            let target = dir.path().join("real-prices.json");
            std::fs::write(&target, r#"{"usd_per_million_tokens":{}}"#).unwrap();
            let link = dir.path().join("link-prices.json");
            std::os::unix::fs::symlink(&target, &link).unwrap();
            assert!(PriceTable::load(&link).is_err());

            let dangling = dir.path().join(PRICES_FILE);
            std::os::unix::fs::symlink(dir.path().join("missing-target.json"), &dangling).unwrap();
            assert!(price_table(dir.path(), None).is_err());
        }

        assert!(PriceTable::parse(
            r#"{"usd_per_million_tokens":{"huge":{"input":1e308,"cache_read":0,"cache_write_5m":0,"cache_write_1h":0,"output":0}}}"#
        )
        .is_err());
        let max_metrics = UsageMetrics {
            calls: u64::MAX,
            input_tokens: u64::MAX,
            ..Default::default()
        };
        let merged = merge(&max_metrics, &max_metrics);
        assert_eq!(merged.calls, u64::MAX);
        assert_eq!(merged.input_tokens, u64::MAX);
    }
}
