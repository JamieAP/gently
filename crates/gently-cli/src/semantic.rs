//! Hybrid live + age-sealed encrypted vector shard semantic search (Option A + B).
//!
//! Security invariants:
//! - Zero plaintext snippets, documents, or unencrypted vectors ever touch SQLite or sit
//!   inside an always-unlocked broker index.
//! - Shard blobs use binary `GSV2` envelopes age-sealed to `VerifiedManifest`
//!   (`gently_raw::seal_blob`); writing requires only public keys, while reading
//!   requires `resolve_raw_values = true` and a single reader batch (Touch ID).
//! - Freshness tracking uses public sorted `{field}.raw_ref` IDs (`semantic_shard_spans`),
//!   never unkeyed plaintext hashes.
//! - All decrypted buffers, shard entries, and vectors in RAM are zeroized before return.

use crate::config::Config;
use crate::explore::{
    decode_otlp_kv, format_iso_utc, now_unix_nanos, parse_time_bound, tool_category, zeroize_rows,
    ExploreError,
};
use crate::local_raw;
use crate::query_client::{QueryClient, RawMode, SpanFilters, SpanRow};
use crate::semantic_client::{SemanticClient, SemanticFailure};
use anyhow::{ensure, Context, Result};
use gently_raw::VerifiedManifest;
use gently_store::{
    SemanticShardRecord, SemanticWatermark, Store, DEFAULT_PARTIAL_SHARD_MAX_SEALED_BYTES,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use zeroize::{Zeroize, Zeroizing};

pub const MAX_SHARD_SPANS: usize = 512;
pub const RERANK_TOP_K: usize = 20;
const RERANK_BATCH_DOCS: usize = 4;
pub const RERANK_ABSTAIN_THRESHOLD: f32 = 0.5;
const SHARD_MAGIC: &[u8; 4] = b"GSV2";
const SHARD_HEADER_VERSION: u32 = 2;
const EMBED_BATCH_DOCS: usize = 32;
const EMBED_BATCH_PADDED_CHARS: usize = 32_000;
const MAX_BATCH_RAW_BYTES_ESTIMATE: usize = 3_000_000;
const MAX_TOOL_FIELD_CHARS: usize = 24_000;
const MAX_SEMANTIC_DOC_CHARS: usize = 60_000;
const MIN_SEMANTIC_DOC_CHARS: usize = 16;
const MAX_RESULT_SNIPPET_CHARS: usize = 320;
const MAX_PER_TRACE_DIVERSE: usize = 3;
const COMPACT_PARTIAL_THRESHOLD: usize = 4;
const SMALL_DELTA_COMPACT_DOCS: usize = 200;
const WATERMARK_LOOKBACK_NANOS: i64 = 24 * 60 * 60 * 1_000_000_000;
const WATERMARK_DELTA_META_SCAN_CAP: usize = 5_000;

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum SemanticIndexScope {
    #[default]
    Canonical,
    Turns,
    All,
}

impl SemanticIndexScope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Canonical => "canonical",
            Self::Turns => "turns",
            Self::All => "all",
        }
    }
}

pub const SEMANTIC_EMBED_FIELDS: &[&str] = &[
    "gently.prompt",
    "gently.assistant",
    "gently.tool_input",
    "gently.tool_response",
    "gently.error",
    "gently.error_details",
];

pub const QUERY_INSTRUCTION: &str =
    "Given a query about an AI coding session, retrieve relevant prompts, replies, tool calls, or errors";

pub struct SemanticSearchRequest {
    pub query: String,
    pub trace_id: Option<String>,
    pub session_id: Option<String>,
    pub harness: Option<String>,
    pub cwd: Option<String>,
    pub tool_name: Option<String>,
    pub tool_category: Option<String>,
    pub status: Option<String>,
    pub since: Option<String>,
    pub until: Option<String>,
    pub limit: usize,
    pub max_spans: u32,
    pub rerank: bool,
    pub shards_only: bool,
    pub index_new: bool,
}

#[derive(Clone, Debug, Deserialize)]
pub struct SemanticBatchQuery {
    #[serde(default)]
    pub id: Option<String>,
    pub query: String,
    #[serde(default)]
    pub expected_trace_id: Option<String>,
    #[serde(default)]
    pub expected_cwd: Option<String>,
    #[serde(default)]
    pub expected_terms: Vec<String>,
    #[serde(default)]
    pub harness: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub tool_name: Option<String>,
    #[serde(default)]
    pub tool_category: Option<String>,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub since: Option<String>,
    #[serde(default)]
    pub until: Option<String>,
}

pub struct SemanticBatchRequest {
    pub queries: Vec<SemanticBatchQuery>,
    pub trace_id: Option<String>,
    pub session_id: Option<String>,
    pub harness: Option<String>,
    pub cwd: Option<String>,
    pub tool_name: Option<String>,
    pub tool_category: Option<String>,
    pub status: Option<String>,
    pub since: Option<String>,
    pub until: Option<String>,
    pub limit: usize,
    pub max_spans: u32,
    pub rerank: bool,
    pub shards_only: bool,
    pub index_new: bool,
}

pub struct SemanticEvalRequest {
    pub queries: Vec<SemanticBatchQuery>,
    pub shards_only: bool,
    pub rerank: bool,
    pub limit: usize,
    pub include_snippets: bool,
}

pub struct SemanticIndexRequest {
    pub harness: Option<String>,
    pub cwd: Option<String>,
    pub since: Option<String>,
    pub until: Option<String>,
    pub max_spans: Option<u32>,
    pub rebuild: bool,
    pub scope: SemanticIndexScope,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ShardHeader {
    version: u32,
    tenant_id: String,
    shard_id: String,
    model_id: String,
    dim: u32,
    entries: Vec<ShardEntry>,
}

impl Drop for ShardHeader {
    fn drop(&mut self) {
        for e in &mut self.entries {
            e.zeroize();
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ShardEntry {
    span_id: String,
    trace_id: String,
    session_id: Option<String>,
    turn_id: Option<String>,
    harness: Option<String>,
    cwd: Option<String>,
    name: String,
    tool_name: Option<String>,
    tool_category: Option<String>,
    status: i64,
    start_unix_nano: String,
    raw_refs_key: String,
    doc_kind: String,
    doc: String,
}

impl Zeroize for ShardEntry {
    fn zeroize(&mut self) {
        self.span_id.zeroize();
        self.trace_id.zeroize();
        self.session_id.zeroize();
        self.turn_id.zeroize();
        self.harness.zeroize();
        self.cwd.zeroize();
        self.name.zeroize();
        self.tool_name.zeroize();
        self.tool_category.zeroize();
        self.start_unix_nano.zeroize();
        self.raw_refs_key.zeroize();
        self.doc_kind.zeroize();
        self.doc.zeroize();
    }
}

impl Drop for ShardEntry {
    fn drop(&mut self) {
        self.zeroize();
    }
}

struct ScoredCandidate {
    entry: ShardEntry,
    cosine: f32,
    rerank_prob: Option<f32>,
    source: &'static str,
}

impl Zeroize for ScoredCandidate {
    fn zeroize(&mut self) {
        self.entry.zeroize();
    }
}

impl Drop for ScoredCandidate {
    fn drop(&mut self) {
        self.zeroize();
    }
}

pub(crate) fn f32_to_f16(v: f32) -> u16 {
    let bits = v.to_bits();
    let sign = ((bits >> 16) & 0x8000) as u16;
    let exp = ((bits >> 23) & 0xff) as i32;
    let mant = bits & 0x007f_ffff;

    if exp == 255 {
        return sign | 0x7c00 | if mant != 0 { 0x0200 } else { 0 };
    }
    let unbiased = exp - 127 + 15;
    if unbiased >= 31 {
        return sign | 0x7c00;
    }
    if unbiased <= 0 {
        if unbiased < -10 {
            return sign;
        }
        let shift = (14 - unbiased) as u32;
        let sub = ((mant | 0x0080_0000) + (1u32 << (shift - 1))) >> shift;
        return sign | (sub as u16);
    }
    let rounded = (mant + 0x1000) >> 13;
    if rounded >= 0x0400 {
        if unbiased + 1 >= 31 {
            sign | 0x7c00
        } else {
            sign | (((unbiased as u16) + 1) << 10)
        }
    } else {
        sign | ((unbiased as u16) << 10) | (rounded as u16)
    }
}

pub(crate) fn f16_to_f32(bits: u16) -> f32 {
    let sign = ((bits & 0x8000) as u32) << 16;
    let exp = ((bits >> 10) & 0x1f) as u32;
    let mant = (bits & 0x03ff) as u32;

    let fbits = if exp == 0 {
        if mant == 0 {
            sign
        } else {
            let mut m = mant;
            let mut e = 127 - 14;
            while (m & 0x0400) == 0 {
                m <<= 1;
                e -= 1;
            }
            m &= 0x03ff;
            sign | ((e as u32) << 23) | (m << 13)
        }
    } else if exp == 31 {
        sign | 0x7f80_0000 | (mant << 13)
    } else {
        sign | ((exp + 127 - 15) << 23) | (mant << 13)
    };
    f32::from_bits(fbits)
}

pub(crate) fn l2_normalize_f32(vec: &[f32]) -> Vec<f32> {
    let norm = vec
        .iter()
        .map(|&x| {
            let d = f64::from(x);
            d * d
        })
        .sum::<f64>()
        .sqrt();
    if norm > 0.0 && norm.is_finite() {
        vec.iter().map(|&x| (f64::from(x) / norm) as f32).collect()
    } else {
        vec.to_vec()
    }
}

pub(crate) fn cosine_f16_f32(f16_slice: &[u16], query_unit: &[f32]) -> f32 {
    debug_assert_eq!(f16_slice.len(), query_unit.len());
    let mut dot = 0.0f64;
    let mut norm_sq = 0.0f64;
    for (&h, &q) in f16_slice.iter().zip(query_unit.iter()) {
        let v = f64::from(f16_to_f32(h));
        let qd = f64::from(q);
        dot += v * qd;
        norm_sq += v * v;
    }
    let denom = norm_sq.sqrt();
    if dot.is_finite() && denom > 0.0 && denom.is_finite() {
        ((dot / denom) as f32).clamp(-1.0, 1.0)
    } else {
        0.0
    }
}

fn encode_shard(header: &ShardHeader, vectors_f16: &[u16]) -> Result<Zeroizing<Vec<u8>>> {
    let dim = header.dim as usize;
    ensure!(
        dim > 0 && !header.entries.is_empty() && header.entries.len() <= MAX_SHARD_SPANS,
        "invalid shard size"
    );
    let expected_vals = header
        .entries
        .len()
        .checked_mul(dim)
        .context("shard vector count overflow")?;
    ensure!(
        vectors_f16.len() == expected_vals,
        "shard vector length mismatch"
    );
    let header_bytes = Zeroizing::new(serde_json::to_vec(header)?);
    let header_len = u32::try_from(header_bytes.len()).context("shard header too large")?;
    let vec_bytes_len = vectors_f16
        .len()
        .checked_mul(2)
        .context("shard vector byte length overflow")?;
    let total = 8usize
        .checked_add(header_bytes.len())
        .and_then(|n| n.checked_add(vec_bytes_len))
        .context("shard plaintext size overflow")?;
    ensure!(
        total <= gently_raw::MAX_SEALED_BLOB_PLAINTEXT_BYTES,
        "shard plaintext exceeds 4 MiB limit"
    );
    let mut out = Zeroizing::new(Vec::with_capacity(total));
    out.extend_from_slice(SHARD_MAGIC);
    out.extend_from_slice(&header_len.to_le_bytes());
    out.extend_from_slice(&header_bytes);
    for &val in vectors_f16 {
        out.extend_from_slice(&val.to_le_bytes());
    }
    Ok(out)
}

fn decode_shard(
    plaintext: &[u8],
    expected_tenant: &str,
    expected_shard_id: &str,
    expected_model: &str,
    expected_dim: u32,
    expected_span_count: Option<usize>,
) -> Result<(Vec<ShardEntry>, Zeroizing<Vec<u16>>)> {
    ensure!(
        plaintext.len() >= 8 && &plaintext[..4] == SHARD_MAGIC,
        "invalid semantic shard magic"
    );
    let header_len =
        u32::from_le_bytes([plaintext[4], plaintext[5], plaintext[6], plaintext[7]]) as usize;
    let header_end = 8usize
        .checked_add(header_len)
        .filter(|&end| end <= plaintext.len())
        .context("corrupt semantic shard header length")?;
    let mut header: ShardHeader =
        serde_json::from_slice(&plaintext[8..header_end]).context("corrupt semantic shard JSON")?;
    ensure!(
        header.version == SHARD_HEADER_VERSION
            && header.tenant_id == expected_tenant
            && header.shard_id == expected_shard_id
            && header.model_id == expected_model
            && header.dim == expected_dim
            && header.dim > 0
            && !header.entries.is_empty()
            && header.entries.len() <= MAX_SHARD_SPANS
            && expected_span_count.is_none_or(|c| header.entries.len() == c),
        "semantic shard metadata mismatch"
    );
    let vec_bytes = &plaintext[header_end..];
    let expected_vals = header
        .entries
        .len()
        .checked_mul(header.dim as usize)
        .context("shard vector count overflow")?;
    let expected_vec_bytes = expected_vals
        .checked_mul(2)
        .context("shard vector byte length overflow")?;
    ensure!(
        vec_bytes.len() == expected_vec_bytes,
        "semantic shard vector payload length mismatch"
    );
    let mut vecs = Zeroizing::new(Vec::with_capacity(expected_vals));
    for pair in vec_bytes.as_chunks::<2>().0 {
        vecs.push(u16::from_le_bytes(*pair));
    }
    let entries = std::mem::take(&mut header.entries);
    Ok((entries, vecs))
}

/// Canonical sorted public `{field}.raw_ref` string for freshness checking.
/// Never reads or hashes decrypted plaintext.
pub fn span_raw_refs_key(row: &SpanRow) -> Result<String> {
    let Some(blob) = row.attrs_json.as_deref() else {
        return Ok(String::new());
    };
    let parsed = crate::json_fidelity::parse(blob).context("invalid span attributes")?;
    let mut pairs = BTreeMap::new();
    for attr in parsed.as_array().context("invalid span attribute shape")? {
        let Some(key) = attr.get("key").and_then(Value::as_str) else {
            continue;
        };
        let Some(base) = key.strip_suffix(".raw_ref") else {
            continue;
        };
        let Some(val) = attr
            .get("value")
            .and_then(|v| v.get("stringValue"))
            .and_then(Value::as_str)
        else {
            continue;
        };
        ensure!(
            pairs.insert(base, val).is_none(),
            "duplicate raw field reference attribute"
        );
    }
    let parts: Vec<String> = pairs
        .into_iter()
        .filter(|(base, _)| SEMANTIC_EMBED_FIELDS.contains(base))
        .map(|(base, reference)| format!("{base}={reference}"))
        .collect();
    Ok(parts.join(";"))
}

pub(crate) fn is_telemetry_plumbing(row: &SpanRow) -> bool {
    row.name.starts_with("hook:")
        || matches!(
            row.name.as_str(),
            "PreInvocation"
                | "PostInvocation"
                | "PostToolBatch"
                | "model_request"
                | "MessageDisplay"
                | "CwdChanged"
                | "Notification"
                | "session"
        )
}

fn strip_ansi(input: &str) -> String {
    crate::terminal::sanitize_multiline_text(input)
}

fn clip_chars(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let head: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

fn clip_head_tail(text: &str, head_chars: usize, tail_chars: usize) -> String {
    let total: usize = text.chars().count();
    if total <= head_chars + tail_chars + 16 {
        return text.to_string();
    }
    let head = Zeroizing::new(text.chars().take(head_chars).collect::<String>());
    let tail = Zeroizing::new(text.chars().skip(total - tail_chars).collect::<String>());
    format!("{}\n…\n{}", *head, *tail)
}

fn single_line_collapse(text: &str, max_chars: usize) -> String {
    let clean = Zeroizing::new(crate::terminal::sanitize_terminal_text(text));
    let collapsed: String = clean.split_whitespace().collect::<Vec<_>>().join(" ");
    clip_chars(&collapsed, max_chars)
}

fn strip_paired_xml_blocks(input: &str, open_tag: &str, close_tag: &str) -> String {
    let mut s = input.to_string();
    while let Some(start) = s.find(open_tag) {
        let search_from = start + open_tag.len();
        if let Some(rel_end) = s[search_from..].find(close_tag) {
            let end = search_from + rel_end + close_tag.len();
            s.replace_range(start..end, "\n");
        } else {
            s.replace_range(start..search_from, "");
        }
    }
    s
}

/// Clean decrypted text before embedding/reranking:
/// - Strips ANSI escape sequences and normalizes line endings
/// - Strips paired harness metadata/context/system wrapper blocks
/// - Strips `<USER_REQUEST>` wrapper tags while preserving inner user text
pub(crate) fn clean_semantic_text(raw: &str) -> String {
    let stripped = Zeroizing::new(strip_ansi(raw));
    let crlf_norm = Zeroizing::new(stripped.replace("\r\n", "\n"));
    let mut s = Zeroizing::new(crlf_norm.replace('\r', "\n"));
    for (open, close) in [
        ("<ADDITIONAL_METADATA>", "</ADDITIONAL_METADATA>"),
        ("<CONTEXT_SUMMARY>", "</CONTEXT_SUMMARY>"),
        ("<SYSTEM_MESSAGE>", "</SYSTEM_MESSAGE>"),
        ("<system-reminder>", "</system-reminder>"),
        ("<local-command-caveat>", "</local-command-caveat>"),
    ] {
        let next = strip_paired_xml_blocks(&s, open, close);
        s.zeroize();
        *s = next;
    }
    for tag in [
        "<USER_REQUEST>",
        "</USER_REQUEST>",
        "<user_request>",
        "</user_request>",
        "</ADDITIONAL_METADATA>",
        "</CONTEXT_SUMMARY>",
        "</SYSTEM_MESSAGE>",
        "</system-reminder>",
        "</local-command-caveat>",
    ] {
        if s.contains(tag) {
            let next = s.replace(tag, "");
            s.zeroize();
            *s = next;
        }
    }

    let mut collapsed = Zeroizing::new(String::with_capacity(s.len()));
    let mut blank_run = 0usize;
    for line in s.lines() {
        let trimmed_end = line.trim_end();
        if trimmed_end.trim().is_empty() {
            blank_run += 1;
            if blank_run <= 1 && !collapsed.is_empty() {
                collapsed.push('\n');
            }
        } else {
            blank_run = 0;
            if !collapsed.is_empty() {
                collapsed.push('\n');
            }
            collapsed.push_str(trimmed_end);
        }
    }
    collapsed.trim().to_string()
}

/// Build the pure, full-text canonical document `(doc_kind, doc)` for embedding
/// and reranking with zero synthetic metadata header and zero prompt/reply truncation.
pub(crate) fn build_semantic_document(row: &SpanRow) -> Option<(String, String)> {
    let attrs = decode_otlp_kv(row.attrs_json.as_deref());
    let get_clean = |key: &str| -> Zeroizing<String> {
        Zeroizing::new(
            attrs
                .get(key)
                .and_then(Value::as_str)
                .map(clean_semantic_text)
                .unwrap_or_default(),
        )
    };
    let prompt = get_clean("gently.prompt");
    let assistant = get_clean("gently.assistant");
    let error = get_clean("gently.error");
    let error_details = get_clean("gently.error_details");
    let tool_input = Zeroizing::new(clip_head_tail(
        &get_clean("gently.tool_input"),
        MAX_TOOL_FIELD_CHARS / 2,
        MAX_TOOL_FIELD_CHARS / 2,
    ));
    let tool_response = Zeroizing::new(clip_head_tail(
        &get_clean("gently.tool_response"),
        MAX_TOOL_FIELD_CHARS / 2,
        MAX_TOOL_FIELD_CHARS / 2,
    ));

    let doc_kind = if row.name.starts_with("turn:") || !prompt.is_empty() || !assistant.is_empty() {
        "turn"
    } else if row.status == 2 || !error.is_empty() || !error_details.is_empty() {
        "error"
    } else {
        "tool"
    };

    let mut sections: Vec<String> = Vec::new();
    match doc_kind {
        "turn" => {
            if !prompt.is_empty() && !assistant.is_empty() {
                sections.push(format!("User: {}", *prompt));
                sections.push(format!("Assistant: {}", *assistant));
            } else if !prompt.is_empty() {
                sections.push(prompt.to_string());
            } else if !assistant.is_empty() {
                sections.push(format!("Assistant: {}", *assistant));
            }
            if !error.is_empty() {
                sections.push(format!("Error: {}", *error));
            }
            if !error_details.is_empty() {
                sections.push(format!("Error details: {}", *error_details));
            }
            if sections.is_empty() && !tool_input.is_empty() {
                sections.push(tool_input.to_string());
            }
            if sections.is_empty() && !tool_response.is_empty() {
                sections.push(tool_response.to_string());
            }
        }
        "error" => {
            if !error.is_empty() {
                sections.push(format!("Error: {}", *error));
            }
            if !error_details.is_empty() {
                sections.push(format!("Details: {}", *error_details));
            }
            if !tool_input.is_empty() {
                sections.push(format!("Input: {}", *tool_input));
            }
            if !tool_response.is_empty() {
                sections.push(format!("Output: {}", *tool_response));
            }
        }
        _ => {
            if !tool_input.is_empty() {
                sections.push(tool_input.to_string());
            }
            if !tool_response.is_empty() {
                sections.push(tool_response.to_string());
            }
            if !error.is_empty() {
                sections.push(format!("Error: {}", *error));
            }
            if !error_details.is_empty() {
                sections.push(format!("Details: {}", *error_details));
            }
        }
    }

    let joined = Zeroizing::new(sections.join("\n\n"));
    for mut s in sections {
        s.zeroize();
    }
    const _: () = assert!(39_500 + 19_500 + 16 <= MAX_SEMANTIC_DOC_CHARS);
    let final_doc = clip_head_tail(&joined, 39_500, 19_500);
    if final_doc.chars().count() < MIN_SEMANTIC_DOC_CHARS {
        return None;
    }
    Some((doc_kind.to_string(), final_doc))
}

fn entry_from_row(row: &SpanRow, raw_refs_key: String) -> Option<ShardEntry> {
    let (doc_kind, doc) = build_semantic_document(row)?;
    let cwd = row.resource_attr("gently.cwd");
    Some(ShardEntry {
        span_id: row.span_id.clone(),
        trace_id: row.trace_id.clone(),
        session_id: row.session_id.clone(),
        turn_id: row.turn_id.clone(),
        harness: row.harness.clone(),
        cwd,
        name: row.name.clone(),
        tool_name: row.tool_name.clone(),
        tool_category: row
            .tool_name
            .as_deref()
            .map(tool_category)
            .map(str::to_string),
        status: row.status,
        start_unix_nano: row.start_unix_nano.clone(),
        raw_refs_key,
        doc_kind,
        doc,
    })
}

fn row_known_too_short_from_public_bytes(row: &SpanRow) -> bool {
    let attrs = decode_otlp_kv(row.attrs_json.as_deref());
    let mut ref_count = 0usize;
    let mut total_bytes = 0u64;
    for field in SEMANTIC_EMBED_FIELDS {
        let ref_key = format!("{field}.raw_ref");
        if attrs.contains_key(&ref_key) {
            ref_count += 1;
            let bytes_key = format!("{field}.bytes");
            let Some(sz) = attrs.get(&bytes_key).and_then(|v| {
                v.as_u64()
                    .or_else(|| v.as_str().and_then(|s| s.parse::<u64>().ok()))
            }) else {
                return false;
            };
            total_bytes = total_bytes.saturating_add(sz);
        }
    }
    ref_count > 0 && total_bytes < MIN_SEMANTIC_DOC_CHARS as u64
}

fn build_shard_record_and_seal(
    manifest: &VerifiedManifest,
    tenant_id: &str,
    model_id: &str,
    dim: u32,
    entries: Vec<ShardEntry>,
    vectors_f16: &[u16],
) -> Result<(SemanticShardRecord, Vec<(String, String)>)> {
    ensure!(
        !entries.is_empty() && entries.len() <= MAX_SHARD_SPANS,
        "invalid shard count"
    );
    let shard_id = gently_raw::random_hex_id()?;
    let mut min_start = i64::MAX;
    let mut max_start = i64::MIN;
    let mut span_refs = Vec::with_capacity(entries.len());
    for entry in &entries {
        if let Ok(ts) = entry.start_unix_nano.parse::<i64>() {
            min_start = min_start.min(ts);
            max_start = max_start.max(ts);
        }
        span_refs.push((entry.span_id.clone(), entry.raw_refs_key.clone()));
    }
    if min_start == i64::MAX {
        min_start = 0;
        max_start = 0;
    }
    let header = ShardHeader {
        version: SHARD_HEADER_VERSION,
        tenant_id: tenant_id.to_string(),
        shard_id: shard_id.clone(),
        model_id: model_id.to_string(),
        dim,
        entries,
    };
    let encoded = encode_shard(&header, vectors_f16)?;
    let sealed_blob = gently_raw::seal_blob(manifest, &encoded)?;
    let now_nano = i64::try_from(now_unix_nanos()).unwrap_or(i64::MAX);
    let record = SemanticShardRecord {
        tenant_id: tenant_id.to_string(),
        shard_id,
        model_id: model_id.to_string(),
        dim,
        key_epoch: manifest.manifest().key_epoch,
        span_count: span_refs.len(),
        min_start_unix_nano: min_start,
        max_start_unix_nano: max_start,
        sealed_blob,
        created_unix_nano: now_nano,
        updated_unix_nano: now_nano,
    };
    Ok((record, span_refs))
}

fn match_wildcard_pattern(pattern: &str, candidate: &str) -> bool {
    let p = pattern.to_ascii_lowercase();
    let c = candidate.to_ascii_lowercase();
    if !p.contains('*') {
        return p == c;
    }
    let parts: Vec<&str> = p.split('*').collect();
    let mut pos = 0usize;
    for (idx, part) in parts.iter().enumerate() {
        if part.is_empty() {
            continue;
        }
        if idx == 0 {
            if !c.starts_with(part) {
                return false;
            }
            pos = part.len();
        } else if idx == parts.len() - 1 && !p.ends_with('*') {
            return c[pos..].ends_with(part);
        } else {
            let Some(found) = c[pos..].find(part) else {
                return false;
            };
            pos += found + part.len();
        }
    }
    true
}

#[derive(Default)]
struct EntryFilter<'a> {
    trace_id: Option<&'a str>,
    session_id: Option<&'a str>,
    harness: Option<&'a str>,
    cwd: Option<&'a str>,
    tool_name: Option<&'a str>,
    tool_category: Option<&'a str>,
    status: Option<&'a str>,
    since_nano: Option<i64>,
    until_nano: Option<i64>,
}

fn entry_matches_filters(entry: &ShardEntry, f: &EntryFilter<'_>) -> bool {
    if let Some(tid) = f.trace_id {
        if entry.trace_id != tid {
            return false;
        }
    }
    if let Some(sid) = f.session_id {
        if entry.session_id.as_deref() != Some(sid) {
            return false;
        }
    }
    if let Some(harness) = f.harness {
        if entry.harness.as_deref() != Some(harness) {
            return false;
        }
    }
    if let Some(cwd_sub) = f.cwd {
        let matches = entry.cwd.as_deref().is_some_and(|c| {
            c.to_ascii_lowercase()
                .contains(&cwd_sub.to_ascii_lowercase())
        });
        if !matches {
            return false;
        }
    }
    if let Some(tool_filter) = f.tool_name {
        let Some(tool) = entry.tool_name.as_deref() else {
            return false;
        };
        if !tool_filter
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .any(|pat| match_wildcard_pattern(pat, tool))
        {
            return false;
        }
    }
    if let Some(cat_filter) = f.tool_category {
        let Some(cat) = entry.tool_category.as_deref() else {
            return false;
        };
        if !cat_filter
            .split(',')
            .map(str::trim)
            .any(|c| c.eq_ignore_ascii_case(cat))
        {
            return false;
        }
    }
    if let Some(status_filter) = f.status {
        let want = match status_filter.trim().to_ascii_lowercase().as_str() {
            "0" | "unset" => Some(0),
            "1" | "ok" => Some(1),
            "2" | "error" => Some(2),
            _ => None,
        };
        if want != Some(entry.status) {
            return false;
        }
    }
    let start_ts = entry.start_unix_nano.parse::<i64>().ok();
    if let Some(s) = f.since_nano {
        if start_ts.is_none_or(|t| t < s) {
            return false;
        }
    }
    if let Some(u) = f.until_nano {
        if start_ts.is_none_or(|t| t > u) {
            return false;
        }
    }
    true
}

fn parse_nano_opt(raw: Option<&str>, is_until: bool) -> Result<Option<i64>> {
    let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let nanos = parse_time_bound(s, is_until, now_unix_nanos())?;
    Ok(Some(
        nanos
            .parse::<i64>()
            .context("timestamp exceeds i64 range")?,
    ))
}

fn span_priority_parts(name: &str, has_tool: bool) -> u8 {
    let is_plumbing = name.starts_with("hook:")
        || matches!(
            name,
            "PreInvocation"
                | "PostInvocation"
                | "PostToolBatch"
                | "model_request"
                | "MessageDisplay"
                | "CwdChanged"
                | "Notification"
                | "session"
        );
    if is_plumbing {
        0
    } else if name.starts_with("turn:") {
        3
    } else if has_tool {
        2
    } else {
        1
    }
}

fn span_priority(row: &SpanRow) -> u8 {
    span_priority_parts(&row.name, row.tool_name.is_some())
}

fn entry_priority(entry: &ShardEntry) -> u8 {
    span_priority_parts(&entry.name, entry.tool_name.is_some())
}

/// Collapse sibling spans sharing the same `(trace_id, raw_refs_key)` down to one canonical span.
fn dedup_canonical_rows(rows: Vec<(SpanRow, String)>) -> Vec<(SpanRow, String)> {
    let mut best_by_key: HashMap<(String, String), usize> = HashMap::new();
    let mut keep: Vec<Option<(SpanRow, String)>> = Vec::with_capacity(rows.len());
    for (row, key) in rows {
        let map_key = (row.trace_id.clone(), key.clone());
        let prio = span_priority(&row);
        if let Some(&prev_idx) = best_by_key.get(&map_key) {
            if let Some((prev_row, _)) = &keep[prev_idx] {
                let prev_prio = span_priority(prev_row);
                let replace =
                    prio > prev_prio || (prio == prev_prio && row.span_id < prev_row.span_id);
                if replace {
                    keep[prev_idx] = None;
                    let idx = keep.len();
                    best_by_key.insert(map_key, idx);
                    keep.push(Some((row, key)));
                } else {
                    keep.push(None);
                }
                continue;
            }
        }
        let idx = keep.len();
        best_by_key.insert(map_key, idx);
        keep.push(Some((row, key)));
    }
    keep.into_iter().flatten().collect()
}

fn normalize_dedup_digest(doc: &str) -> [u8; 32] {
    let mut prefix = Zeroizing::new(String::with_capacity(512));
    let mut prev_space = false;
    let mut norm_chars = 0usize;
    for ch in doc.chars() {
        if ch.is_whitespace() {
            if !prev_space && norm_chars > 0 {
                norm_chars += 1;
                if prefix.len() < 512 {
                    prefix.push(' ');
                }
                prev_space = true;
            }
        } else {
            norm_chars += 1;
            if prefix.len() < 512 {
                for lc in ch.to_lowercase() {
                    prefix.push(lc);
                }
            }
            prev_space = false;
        }
    }
    if prev_space {
        norm_chars = norm_chars.saturating_sub(1);
    }
    let formatted = Zeroizing::new(format!("{norm_chars}:{}", prefix.trim_end()));
    Sha256::digest(formatted.as_bytes()).into()
}

fn dedup_scored_candidates(items: Vec<ScoredCandidate>) -> Vec<ScoredCandidate> {
    let tie_breaks_better = |new_item: &ScoredCandidate, old_item: &ScoredCandidate| -> bool {
        let p_new = entry_priority(&new_item.entry);
        let p_old = entry_priority(&old_item.entry);
        if p_new != p_old {
            return p_new > p_old;
        }
        if new_item.cosine != old_item.cosine {
            return new_item.cosine > old_item.cosine;
        }
        match (
            new_item.source == "live_decrypt",
            old_item.source == "live_decrypt",
        ) {
            (true, false) => true,
            (false, true) => false,
            _ => new_item.entry.span_id < old_item.entry.span_id,
        }
    };
    let mut by_span: HashMap<String, ScoredCandidate> = HashMap::with_capacity(items.len());
    for mut item in items {
        let sid = item.entry.span_id.clone();
        match by_span.get(&sid) {
            Some(prev) if !tie_breaks_better(&item, prev) => item.zeroize(),
            _ => {
                if let Some(mut old) = by_span.insert(sid, item) {
                    old.zeroize();
                }
            }
        }
    }
    let mut best_by_key: HashMap<(String, String), ScoredCandidate> =
        HashMap::with_capacity(by_span.len());
    for (_, mut item) in by_span {
        let map_key = (item.entry.trace_id.clone(), item.entry.raw_refs_key.clone());
        match best_by_key.get(&map_key) {
            Some(prev) if !tie_breaks_better(&item, prev) => item.zeroize(),
            _ => {
                if let Some(mut old) = best_by_key.insert(map_key, item) {
                    old.zeroize();
                }
            }
        }
    }
    let mut best_by_content: HashMap<[u8; 32], ScoredCandidate> =
        HashMap::with_capacity(best_by_key.len());
    for (_, mut item) in best_by_key {
        let key_digest = normalize_dedup_digest(&item.entry.doc);
        match best_by_content.get(&key_digest) {
            Some(prev) if !tie_breaks_better(&item, prev) => item.zeroize(),
            _ => {
                if let Some(mut old) = best_by_content.insert(key_digest, item) {
                    old.zeroize();
                }
            }
        }
    }
    best_by_content.into_values().collect()
}

fn apply_trace_diversity(
    candidates: Vec<ScoredCandidate>,
    max_per_trace: usize,
) -> Vec<ScoredCandidate> {
    if max_per_trace == 0 {
        return candidates;
    }
    let mut counts: HashMap<String, usize> = HashMap::new();
    let mut primary = Vec::with_capacity(candidates.len());
    let mut overflow = Vec::new();
    for item in candidates {
        let count = counts.entry(item.entry.trace_id.clone()).or_insert(0);
        if *count < max_per_trace {
            *count += 1;
            primary.push(item);
        } else {
            overflow.push(item);
        }
    }
    primary.extend(overflow);
    primary
}

fn normalize_status_for_collector(status: Option<&str>) -> Option<String> {
    let raw = status.map(str::trim).filter(|s| !s.is_empty())?;
    match raw.to_ascii_lowercase().as_str() {
        "0" | "unset" => Some("0".to_string()),
        "1" | "ok" => Some("1".to_string()),
        "2" | "error" => Some("2".to_string()),
        _ => Some(raw.to_string()),
    }
}

struct SliceRowsZeroizeGuard<'a>(&'a mut [SpanRow]);
impl Drop for SliceRowsZeroizeGuard<'_> {
    fn drop(&mut self) {
        zeroize_rows(self.0);
    }
}

fn estimated_row_raw_bytes(row: &SpanRow, allowed_fields: &[&str]) -> usize {
    let attrs = decode_otlp_kv(row.attrs_json.as_deref());
    let mut total = 0usize;
    for field in allowed_fields {
        let ref_key = format!("{field}.raw_ref");
        if !attrs.contains_key(&ref_key) {
            continue;
        }
        let bytes_key = format!("{field}.bytes");
        let sz = attrs
            .get(&bytes_key)
            .and_then(|v| {
                v.as_u64()
                    .or_else(|| v.as_str().and_then(|s| s.parse::<u64>().ok()))
            })
            .and_then(|n| usize::try_from(n).ok())
            .unwrap_or(16 * 1024);
        total = total.saturating_add(sz);
    }
    total
}

fn resolve_range_resilient<'a>(
    client: &'a QueryClient,
    rows: &'a mut [SpanRow],
    fields: &'a [&'a str],
    batches: &'a mut usize,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Vec<bool>>> + 'a>> {
    Box::pin(async move {
        if rows.is_empty() {
            return Ok(Vec::new());
        }
        let originals: Vec<Option<String>> = rows.iter().map(|r| r.attrs_json.clone()).collect();
        *batches += 1;
        match client
            .resolve_rows_for_fields(rows, RawMode::Resolve, Some(fields))
            .await
        {
            Ok(()) => Ok(vec![true; rows.len()]),
            Err(err)
                if err
                    .downcast_ref::<crate::query_client::QueryFailure>()
                    .is_some_and(|qf| {
                        matches!(qf, crate::query_client::QueryFailure::RawBudget)
                    }) =>
            {
                zeroize_rows(rows);
                for (r, orig) in rows.iter_mut().zip(originals) {
                    r.attrs_json = orig;
                }
                if rows.len() == 1 {
                    return Ok(vec![false]);
                }
                let mid = rows.len() / 2;
                let (left, right) = rows.split_at_mut(mid);
                let mut ok_left = resolve_range_resilient(client, left, fields, batches).await?;
                let ok_right = match resolve_range_resilient(client, right, fields, batches).await {
                    Ok(v) => v,
                    Err(err) => {
                        zeroize_rows(left);
                        return Err(err);
                    }
                };
                ok_left.extend(ok_right);
                Ok(ok_left)
            }
            Err(err) => {
                zeroize_rows(rows);
                for (r, orig) in rows.iter_mut().zip(originals) {
                    r.attrs_json = orig;
                }
                Err(err)
            }
        }
    })
}

async fn embed_query_texts(
    semantic: &SemanticClient,
    queries: &[String],
) -> Result<(String, u32, Vec<Zeroizing<Vec<f32>>>)> {
    ensure!(!queries.is_empty(), ExploreError::EmptyQuery);
    let mut model_id: Option<String> = None;
    let mut dim: Option<u32> = None;
    let mut out = Vec::with_capacity(queries.len());
    for chunk in queries.chunks(EMBED_BATCH_DOCS) {
        let resp = semantic.embed(chunk, Some(QUERY_INSTRUCTION)).await?;
        let chunk_dim = u32::try_from(resp.dim).context("embedding dimension overflow")?;
        match (&model_id, dim) {
            (Some(m), Some(d)) => ensure!(
                m == &resp.model_id && d == chunk_dim,
                "semantic worker model/dim changed during query batch"
            ),
            _ => {
                model_id = Some(resp.model_id.clone());
                dim = Some(chunk_dim);
            }
        }
        for vec in &resp.vectors {
            out.push(Zeroizing::new(l2_normalize_f32(vec)));
        }
    }
    Ok((
        model_id.context("missing embed model_id")?,
        dim.context("missing embed dim")?,
        out,
    ))
}

fn plan_length_sorted_embed_batches(char_lengths: &[usize]) -> Vec<Vec<usize>> {
    let mut order: Vec<usize> = (0..char_lengths.len()).collect();
    order.sort_by_key(|&i| (char_lengths[i], i));
    let mut batches = Vec::new();
    let mut pos = 0usize;
    while pos < order.len() {
        let start = pos;
        let mut max_len = char_lengths[order[pos]];
        pos += 1;
        while pos < order.len() && (pos - start) < EMBED_BATCH_DOCS {
            let candidate_max = max_len.max(char_lengths[order[pos]]);
            let next_count = pos - start + 1;
            if next_count.saturating_mul(candidate_max) > EMBED_BATCH_PADDED_CHARS {
                break;
            }
            max_len = candidate_max;
            pos += 1;
        }
        batches.push(order[start..pos].to_vec());
    }
    batches
}

/// Embed corpus documents (`instruction = None` for Qwen3 asymmetric retrieval),
/// sorting ascending by length and packing by padded cost `(count * max_len <= 32,000)`
/// so rare 20+ KB outliers never force 31 short turns into long attention padding.
async fn embed_texts_batched(
    semantic: &SemanticClient,
    texts: &[String],
    expected_model: &str,
    expected_dim: usize,
) -> Result<Zeroizing<Vec<u16>>> {
    if texts.is_empty() {
        return Ok(Zeroizing::new(Vec::new()));
    }
    let lengths: Vec<usize> = texts.iter().map(|t| t.chars().count()).collect();
    let batches = plan_length_sorted_embed_batches(&lengths);
    let mut out = Zeroizing::new(vec![0u16; texts.len() * expected_dim]);
    for batch_indices in batches {
        let mut batch_texts = Zeroizing::new(Vec::with_capacity(batch_indices.len()));
        for &orig_idx in &batch_indices {
            batch_texts.push(texts[orig_idx].clone());
        }
        let resp = semantic.embed(&batch_texts, None).await?;
        for s in batch_texts.iter_mut() {
            s.zeroize();
        }
        ensure!(
            resp.model_id == expected_model
                && resp.dim == expected_dim
                && resp.vectors.len() == batch_indices.len(),
            "semantic worker model/dim/count mismatch during batch"
        );
        for (orig_idx, vec) in batch_indices.into_iter().zip(resp.vectors.iter()) {
            let unit = Zeroizing::new(l2_normalize_f32(vec));
            let dst = &mut out[orig_idx * expected_dim..(orig_idx + 1) * expected_dim];
            for (slot, &v) in dst.iter_mut().zip(unit.iter()) {
                *slot = f32_to_f16(v);
            }
        }
    }
    Ok(out)
}

fn entry_serialized_bytes_estimate(entry: &ShardEntry) -> usize {
    entry
        .doc
        .len()
        .saturating_mul(2)
        .saturating_add(entry.cwd.as_deref().map_or(0, str::len))
        .saturating_add(entry.raw_refs_key.len())
        .saturating_add(entry.name.len())
        .saturating_add(entry.session_id.as_deref().map_or(0, str::len))
        .saturating_add(entry.turn_id.as_deref().map_or(0, str::len))
        .saturating_add(entry.tool_name.as_deref().map_or(0, str::len))
        .saturating_add(512)
}

enum ShardReplaceMode<'a> {
    Append,
    Compact {
        old_ids: &'a [String],
        force_update_span_ids: &'a HashSet<String>,
    },
    RebuildModel,
}

fn seal_and_store_entries(
    store: &Store,
    manifest: &VerifiedManifest,
    tenant_id: &str,
    model_id: &str,
    dim: u32,
    mut entries: Vec<ShardEntry>,
    vectors_f16: &[u16],
) -> Result<(usize, usize)> {
    seal_and_store_with_replace(
        store,
        manifest,
        tenant_id,
        model_id,
        dim,
        &mut entries,
        vectors_f16,
        ShardReplaceMode::Append,
    )
}

fn sort_entries_and_vecs_chronologically(
    entries: &mut Vec<ShardEntry>,
    vecs: &mut Zeroizing<Vec<u16>>,
    dim_usize: usize,
) {
    if entries.len() <= 1 {
        return;
    }
    let mut order: Vec<usize> = (0..entries.len()).collect();
    order.sort_by(|&i, &j| {
        let ta = entries[i].start_unix_nano.parse::<u128>().unwrap_or(0);
        let tb = entries[j].start_unix_nano.parse::<u128>().unwrap_or(0);
        ta.cmp(&tb)
            .then_with(|| entries[i].span_id.cmp(&entries[j].span_id))
    });
    let mut sorted_entries = Vec::with_capacity(order.len());
    let mut sorted_vecs = Zeroizing::new(Vec::with_capacity(order.len() * dim_usize));
    let mut drained: Vec<Option<ShardEntry>> =
        std::mem::take(entries).into_iter().map(Some).collect();
    for idx in order {
        if let Some(e) = drained[idx].take() {
            sorted_entries.push(e);
            sorted_vecs.extend_from_slice(&vecs[idx * dim_usize..(idx + 1) * dim_usize]);
        }
    }
    *entries = sorted_entries;
    vecs.zeroize();
    *vecs = sorted_vecs;
}

type BuiltShard = (SemanticShardRecord, Vec<(String, String)>);
type SpanAuthMap = HashMap<String, (String, String)>;
type DecodedShard = (Vec<ShardEntry>, Zeroizing<Vec<u16>>, SpanAuthMap);
type CompactVecEntry = (ShardEntry, Zeroizing<Vec<u16>>);

fn build_dynamic_shards(
    manifest: &VerifiedManifest,
    tenant_id: &str,
    model_id: &str,
    dim: u32,
    entries: &mut Vec<ShardEntry>,
    vectors_f16: &[u16],
) -> Result<Vec<BuiltShard>> {
    let dim_usize = dim as usize;
    let vec_bytes_per_entry = dim_usize
        .checked_mul(2)
        .context("vector size overflow per entry")?;
    let max_budget = gently_raw::MAX_SEALED_BLOB_PLAINTEXT_BYTES.saturating_sub(1024);
    let mut built_list = Vec::new();
    let mut offset = 0usize;
    let mut drained = std::mem::take(entries);
    while !drained.is_empty() {
        let mut take = 0usize;
        let mut est_bytes = 256usize;
        for entry in &drained {
            if take >= MAX_SHARD_SPANS {
                break;
            }
            let entry_cost =
                entry_serialized_bytes_estimate(entry).saturating_add(vec_bytes_per_entry);
            if take > 0 && est_bytes.saturating_add(entry_cost) > max_budget {
                break;
            }
            est_bytes = est_bytes.saturating_add(entry_cost);
            take += 1;
        }
        let tail = drained.split_off(take);
        let chunk_vecs = &vectors_f16[offset..offset + take * dim_usize];
        let built =
            build_shard_record_and_seal(manifest, tenant_id, model_id, dim, drained, chunk_vecs)?;
        built_list.push(built);
        offset += take * dim_usize;
        drained = tail;
    }
    Ok(built_list)
}

#[allow(clippy::too_many_arguments)]
fn seal_and_store_with_replace(
    store: &Store,
    manifest: &VerifiedManifest,
    tenant_id: &str,
    model_id: &str,
    dim: u32,
    entries: &mut Vec<ShardEntry>,
    vectors_f16: &[u16],
    mode: ShardReplaceMode<'_>,
) -> Result<(usize, usize)> {
    let built_list =
        build_dynamic_shards(manifest, tenant_id, model_id, dim, entries, vectors_f16)?;
    let shards_written = built_list.len();
    let spans_written: usize = built_list.iter().map(|(_, s)| s.len()).sum();
    match mode {
        ShardReplaceMode::Compact {
            old_ids,
            force_update_span_ids,
        } => {
            store.semantic_shards_replace_with_updates(
                tenant_id,
                old_ids,
                &built_list,
                force_update_span_ids,
            )?;
        }
        ShardReplaceMode::RebuildModel => {
            store.semantic_shards_replace_all_for_model(tenant_id, model_id, dim, &built_list)?;
        }
        ShardReplaceMode::Append => {
            for (record, span_refs) in &built_list {
                store.semantic_shard_put(record, span_refs)?;
            }
        }
    }
    Ok((shards_written, spans_written))
}

fn decode_authoritative_shard(
    store: Option<&Store>,
    plain: &[u8],
    tenant: &str,
    record: &SemanticShardRecord,
    model_id: &str,
    dim: u32,
) -> Result<DecodedShard> {
    let (entries, vecs) = decode_shard(
        plain,
        tenant,
        &record.shard_id,
        model_id,
        dim,
        Some(record.span_count),
    )?;
    let auth_map = if let Some(store) = store {
        let span_ids: Vec<&str> = entries.iter().map(|e| e.span_id.as_str()).collect();
        store.semantic_span_lookup(tenant, model_id, dim, &span_ids)?
    } else {
        HashMap::new()
    };
    Ok((entries, vecs, auth_map))
}

fn entry_ts_desc_key(entry: &ShardEntry) -> (u128, &str) {
    (
        entry.start_unix_nano.parse::<u128>().unwrap_or(0),
        entry.span_id.as_str(),
    )
}

fn compute_watermark_from_shards(
    store: &Store,
    tenant: &str,
    model_id: &str,
    dim: u32,
    scope: &str,
) -> Result<Option<SemanticWatermark>> {
    let Some((min_start, max_start, total_docs, _)) =
        store.semantic_shards_bounds_and_count(tenant, model_id, dim)?
    else {
        return Ok(None);
    };
    Ok(Some(SemanticWatermark {
        tenant_id: tenant.to_string(),
        model_id: model_id.to_string(),
        dim,
        scope: scope.to_string(),
        oldest_indexed_start_unix_nano: min_start,
        last_indexed_start_unix_nano: max_start,
        indexed_docs: total_docs,
        updated_unix_nano: i64::try_from(now_unix_nanos()).unwrap_or(i64::MAX),
    }))
}

fn refresh_global_watermark(
    store: &Store,
    tenant: &str,
    model_id: &str,
    dim: u32,
    scope: &str,
    replace_exact: bool,
) -> Result<Option<SemanticWatermark>> {
    match compute_watermark_from_shards(store, tenant, model_id, dim, scope)? {
        Some(wm) => {
            if replace_exact {
                store.semantic_watermark_set(&wm)?;
            } else {
                store.semantic_watermark_upsert(&wm)?;
            }
            Ok(Some(wm))
        }
        None => {
            if replace_exact {
                store.semantic_watermark_delete(tenant, model_id, dim, scope)?;
            }
            Ok(None)
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn paginate_collector_spans(
    client: &QueryClient,
    name_filter: Option<&str>,
    status_filter: Option<&str>,
    trace_id: Option<&str>,
    session_id: Option<&str>,
    harness: Option<&str>,
    tool_name: Option<&str>,
    tool_category: Option<&str>,
    since: Option<&str>,
    until: Option<&str>,
    max_count: Option<usize>,
) -> Result<(Vec<SpanRow>, bool)> {
    let mut out = Vec::new();
    let mut seen_ids: HashSet<String> = HashSet::new();
    let mut cursor_until = until.map(str::to_string);
    let mut same_ts_offset = 0u32;
    let mut overlap_at_cursor = 0usize;
    let page_size = 500u32;
    let mut truncated = false;
    loop {
        if same_ts_offset > 10_000 {
            truncated = true;
            break;
        }
        let req_limit = match max_count {
            Some(cap) => (cap
                .saturating_sub(out.len())
                .saturating_add(overlap_at_cursor)
                .saturating_add(1))
            .clamp(1, page_size as usize) as u32,
            None => page_size,
        };
        let page = client
            .spans(
                &SpanFilters {
                    trace_id: trace_id.map(str::to_string),
                    session_id: session_id.map(str::to_string),
                    harness: harness.map(str::to_string),
                    tool_name: tool_name.map(str::to_string),
                    tool_category: tool_category.map(str::to_string),
                    name: name_filter.map(str::to_string),
                    status: status_filter.map(str::to_string),
                    since: since.map(str::to_string),
                    until: cursor_until.clone(),
                    limit: Some(req_limit),
                    offset: if same_ts_offset > 0 {
                        Some(same_ts_offset)
                    } else {
                        None
                    },
                    order: Some("start_desc".into()),
                    ..Default::default()
                },
                RawMode::Metadata,
            )
            .await?;
        let cnt = page.len();
        let mut oldest_ts: Option<u128> = None;
        let mut count_at_oldest = 0usize;
        let mut new_in_page = 0usize;
        for row in page {
            if let Ok(ts) = row.start_unix_nano.parse::<u128>() {
                match oldest_ts {
                    Some(m) if ts < m => {
                        oldest_ts = Some(ts);
                        count_at_oldest = 1;
                    }
                    Some(m) if ts == m => {
                        count_at_oldest += 1;
                    }
                    None => {
                        oldest_ts = Some(ts);
                        count_at_oldest = 1;
                    }
                    _ => {}
                }
            }
            if !seen_ids.insert(row.span_id.clone()) {
                continue;
            }
            if max_count.is_some_and(|cap| out.len() >= cap) {
                truncated = true;
                break;
            }
            out.push(row);
            new_in_page += 1;
        }
        if truncated {
            break;
        }
        if cnt < req_limit as usize {
            break;
        }
        if let Some(min_ts) = oldest_ts {
            let min_str = min_ts.to_string();
            if cursor_until.as_deref() == Some(min_str.as_str()) || new_in_page == 0 {
                same_ts_offset = same_ts_offset.saturating_add(cnt as u32);
                overlap_at_cursor = 0;
            } else {
                cursor_until = Some(min_str);
                same_ts_offset = 0;
                overlap_at_cursor = count_at_oldest;
            }
        } else {
            same_ts_offset = same_ts_offset.saturating_add(cnt as u32);
            overlap_at_cursor = 0;
        }
    }
    Ok((out, truncated))
}

#[allow(clippy::too_many_arguments)]
async fn fetch_canonical_live_candidates(
    client: &QueryClient,
    scope: SemanticIndexScope,
    trace_id: Option<&str>,
    session_id: Option<&str>,
    harness: Option<&str>,
    cwd: Option<&str>,
    tool_name: Option<&str>,
    tool_category: Option<&str>,
    status: Option<&str>,
    since: Option<&str>,
    until: Option<&str>,
    max_spans: Option<usize>,
) -> Result<(Vec<SpanRow>, bool)> {
    let cwd_filter = cwd.map(str::to_ascii_lowercase);
    let mut raw_rows: Vec<SpanRow> = Vec::new();
    let mut any_truncated = false;
    let tool_filtered = tool_name.is_some() || tool_category.is_some();

    let collect_scope_for_trace = |trace_opt: Option<String>, budget: Option<usize>| async move {
        let mut rows = Vec::new();
        let mut trunc = false;
        let t_ref = trace_opt.as_deref();
        if tool_filtered || scope == SemanticIndexScope::All {
            let (batch, tr) = paginate_collector_spans(
                client,
                None,
                status,
                t_ref,
                session_id,
                harness,
                tool_name,
                tool_category,
                since,
                until,
                budget,
            )
            .await?;
            rows = batch;
            trunc = tr;
        } else if scope == SemanticIndexScope::Turns {
            let (batch, tr) = paginate_collector_spans(
                client,
                Some("turn:*"),
                status,
                t_ref,
                session_id,
                harness,
                None,
                None,
                since,
                until,
                budget,
            )
            .await?;
            rows = batch;
            trunc = tr;
        } else {
            // Canonical: turn:* prompts/replies + error spans (status=2) unless explicitly narrowed.
            let include_turns = status.is_none()
                || status == Some("2")
                || status == Some("1")
                || status == Some("0");
            let mut seen = HashSet::new();
            if status == Some("2") {
                let (errs, tr) = paginate_collector_spans(
                    client,
                    None,
                    Some("2"),
                    t_ref,
                    session_id,
                    harness,
                    None,
                    None,
                    since,
                    until,
                    budget,
                )
                .await?;
                rows = errs;
                trunc = tr;
            } else {
                if include_turns {
                    let (turns, tr_turns) = paginate_collector_spans(
                        client,
                        Some("turn:*"),
                        status,
                        t_ref,
                        session_id,
                        harness,
                        None,
                        None,
                        since,
                        until,
                        budget,
                    )
                    .await?;
                    trunc |= tr_turns;
                    for r in turns {
                        if seen.insert(r.span_id.clone()) {
                            rows.push(r);
                        }
                    }
                }
                if status.is_none() {
                    let seen_err_count = rows.iter().filter(|r| r.status == 2).count();
                    let err_budget = budget.map(|b| {
                        b.saturating_sub(rows.len())
                            .max(1)
                            .saturating_add(seen_err_count)
                    });
                    let (errs, tr_err) = paginate_collector_spans(
                        client,
                        None,
                        Some("2"),
                        t_ref,
                        session_id,
                        harness,
                        None,
                        None,
                        since,
                        until,
                        err_budget,
                    )
                    .await?;
                    trunc |= tr_err;
                    for r in errs {
                        if seen.contains(&r.span_id) {
                            continue;
                        }
                        if budget.is_some_and(|b| rows.len() >= b) {
                            trunc = true;
                            break;
                        }
                        seen.insert(r.span_id.clone());
                        rows.push(r);
                    }
                }
            }
        }
        Ok::<_, anyhow::Error>((rows, trunc))
    };

    if let Some(sub) = cwd.filter(|_| trace_id.is_none()) {
        let mut traces = Vec::new();
        let mut trace_offset = 0u32;
        loop {
            let page = client
                .traces(&crate::query_client::TraceFilters {
                    cwd: Some(sub.to_string()),
                    session_id: session_id.map(str::to_string),
                    harness: harness.map(str::to_string),
                    since: since.map(str::to_string),
                    until: until.map(str::to_string),
                    limit: Some(200),
                    offset: if trace_offset > 0 {
                        Some(trace_offset)
                    } else {
                        None
                    },
                    order: Some("last_activity_desc".into()),
                    ..Default::default()
                })
                .await?;
            let cnt = page.len();
            traces.extend(page);
            if traces.len() >= 2000 && cnt == 200 {
                any_truncated = true;
                break;
            }
            if cnt < 200 {
                break;
            }
            trace_offset = trace_offset.saturating_add(cnt as u32);
        }
        let mut seen_span_ids = HashSet::new();
        for t in traces {
            if let Some(limit_cap) = max_spans {
                if raw_rows.len() >= limit_cap {
                    any_truncated = true;
                    break;
                }
            }
            let budget = max_spans.map(|m| m.saturating_sub(raw_rows.len()));
            let (batch, tr) = collect_scope_for_trace(Some(t.trace_id), budget).await?;
            any_truncated |= tr;
            for r in batch {
                if max_spans.is_some_and(|m| raw_rows.len() >= m) {
                    any_truncated = true;
                    break;
                }
                if seen_span_ids.insert(r.span_id.clone()) {
                    raw_rows.push(r);
                }
            }
        }
    } else {
        let (batch, tr) = collect_scope_for_trace(trace_id.map(str::to_string), max_spans).await?;
        raw_rows = batch;
        any_truncated = tr;
    }

    raw_rows.retain(|row| {
        if is_telemetry_plumbing(row) {
            return false;
        }
        if let Some(sub) = cwd_filter.as_deref() {
            let ok = row
                .resource_attr("gently.cwd")
                .is_some_and(|c| c.to_ascii_lowercase().contains(sub));
            if !ok {
                return false;
            }
        }
        true
    });

    Ok((raw_rows, any_truncated))
}

struct LoadedCorpus {
    entries: Vec<ShardEntry>,
    vecs_f16: Zeroizing<Vec<u16>>,
    sources: Vec<&'static str>,
    scanned_spans: usize,
    shards_searched: usize,
    total_shards: usize,
    shards_truncated: bool,
    newly_indexed: usize,
    unindexed_live_docs: usize,
    skipped_short: usize,
    live_delta_truncated: bool,
    watermark_oldest_iso: Option<String>,
    watermark_newest_iso: Option<String>,
}

impl Zeroize for LoadedCorpus {
    fn zeroize(&mut self) {
        for e in &mut self.entries {
            e.zeroize();
        }
        self.entries.clear();
        self.vecs_f16.zeroize();
    }
}

impl Drop for LoadedCorpus {
    fn drop(&mut self) {
        self.zeroize();
    }
}

#[allow(clippy::too_many_arguments)]
async fn load_corpus_single_batch(
    cfg: &Config,
    client: &QueryClient,
    semantic: &SemanticClient,
    model_id: &str,
    dim: u32,
    trace_id: Option<&str>,
    session_id: Option<&str>,
    harness: Option<&str>,
    cwd: Option<&str>,
    tool_name: Option<&str>,
    tool_category: Option<&str>,
    status: Option<&str>,
    since_nano: Option<i64>,
    until_nano: Option<i64>,
    max_spans: u32,
    live_scope: SemanticIndexScope,
    shards_only: bool,
    index_new: bool,
    entry_filter: &EntryFilter<'_>,
) -> Result<LoadedCorpus> {
    let tenant = client.tenant_id();
    let store = client.store();
    let prior_total_shards = match store {
        Some(s) => s.semantic_shards_count(tenant, model_id, dim)?,
        None => 0,
    };
    let matching_shards = match store {
        Some(s) => {
            s.semantic_shards_count_overlapping(tenant, model_id, dim, since_nano, until_nano)?
        }
        None => 0,
    };
    let wm_scope = if live_scope == SemanticIndexScope::All
        || tool_name.is_some()
        || tool_category.is_some()
    {
        "all"
    } else {
        "canonical"
    };
    let mut watermark = match store {
        Some(s) => match s.semantic_watermark_get(tenant, model_id, dim, wm_scope)? {
            Some(wm) => Some(wm),
            None if wm_scope == "canonical" => {
                s.semantic_watermark_get(tenant, model_id, dim, "all")?
            }
            None => None,
        },
        None => None,
    };

    let mut corpus = LoadedCorpus {
        entries: Vec::new(),
        vecs_f16: Zeroizing::new(Vec::new()),
        sources: Vec::new(),
        scanned_spans: 0,
        shards_searched: 0,
        total_shards: prior_total_shards,
        shards_truncated: false,
        newly_indexed: 0,
        unindexed_live_docs: 0,
        skipped_short: 0,
        live_delta_truncated: false,
        watermark_oldest_iso: watermark
            .as_ref()
            .and_then(|w| format_iso_utc(&w.oldest_indexed_start_unix_nano.to_string())),
        watermark_newest_iso: watermark
            .as_ref()
            .and_then(|w| format_iso_utc(&w.last_indexed_start_unix_nano.to_string())),
    };

    if shards_only {
        let store =
            store.ok_or_else(|| anyhow::Error::new(SemanticFailure::LocalReaderRequired))?;
        let shards = store.semantic_shards_list(
            tenant,
            model_id,
            dim,
            since_nano,
            until_nano,
            gently_raw::MAX_BATCH_OBJECTS,
        )?;
        corpus.shards_searched = shards.len();
        corpus.shards_truncated = shards.len() < matching_shards;
        if !shards.is_empty() {
            let blob_refs: Vec<&[u8]> = shards.iter().map(|s| s.sealed_blob.as_slice()).collect();
            let plaintexts = client
                .decrypt_blobs(&blob_refs, gently_raw::MAX_SEALED_BLOB_PLAINTEXT_BYTES)
                .await?;
            for (record, plain) in shards.iter().zip(plaintexts.iter()) {
                let (mut entries, vecs, auth_map) =
                    decode_authoritative_shard(Some(store), plain, tenant, record, model_id, dim)?;
                for (idx, mut entry) in entries.drain(..).enumerate() {
                    if auth_map
                        .get(&entry.span_id)
                        .map(|(auth_shard, _)| auth_shard.as_str())
                        != Some(record.shard_id.as_str())
                    {
                        entry.zeroize();
                        continue;
                    }
                    corpus.scanned_spans += 1;
                    if !entry_matches_filters(&entry, entry_filter) {
                        entry.zeroize();
                        continue;
                    }
                    let slice = &vecs[idx * dim as usize..(idx + 1) * dim as usize];
                    corpus.entries.push(entry);
                    corpus.vecs_f16.extend_from_slice(slice);
                    corpus.sources.push("sealed_shard");
                }
            }
        }
        return Ok(corpus);
    }

    let shard_records = if let Some(s) = store {
        s.semantic_shards_list(
            tenant,
            model_id,
            dim,
            since_nano,
            until_nano,
            gently_raw::MAX_BATCH_OBJECTS,
        )?
    } else {
        Vec::new()
    };
    corpus.shards_searched = shard_records.len();
    corpus.shards_truncated = shard_records.len() < matching_shards;
    let loaded_shard_ids: HashSet<&str> =
        shard_records.iter().map(|r| r.shard_id.as_str()).collect();

    // Compute unindexed live delta using a 24h lookback below the global watermark so
    // turns that open before indexing and close later (or late-arriving offline spans)
    // still surface via semantic_span_lookup freshness checks without full history scans.
    let delta_since_nano = match &watermark {
        Some(wm) if since_nano.is_none_or(|s| s >= wm.oldest_indexed_start_unix_nano) => {
            let lookback = wm
                .last_indexed_start_unix_nano
                .saturating_sub(WATERMARK_LOOKBACK_NANOS)
                .max(wm.oldest_indexed_start_unix_nano);
            Some(since_nano.map_or(lookback, |s| s.max(lookback)))
        }
        _ => since_nano,
    };

    let skip_live_fetch = matches!((delta_since_nano, until_nano), (Some(ds), Some(u)) if ds > u);
    let max_delta_spans = max_spans.clamp(1, 1000) as usize;
    let meta_scan_cap = if watermark.is_some() && delta_since_nano.is_some() {
        max_delta_spans.max(WATERMARK_DELTA_META_SCAN_CAP)
    } else {
        max_delta_spans
    };
    let delta_since_str = delta_since_nano.map(|n| n.to_string());
    let until_str = until_nano.map(|n| n.to_string());
    let norm_status = normalize_status_for_collector(status);

    let (candidates, fetch_truncated) = if skip_live_fetch {
        (Vec::new(), false)
    } else {
        fetch_canonical_live_candidates(
            client,
            live_scope,
            trace_id,
            session_id,
            harness,
            cwd,
            tool_name,
            tool_category,
            norm_status.as_deref(),
            delta_since_str.as_deref(),
            until_str.as_deref(),
            Some(meta_scan_cap),
        )
        .await?
    };
    corpus.live_delta_truncated |= fetch_truncated;

    let mut live_with_refs: Vec<(SpanRow, String)> = Vec::new();
    for row in candidates {
        if row_known_too_short_from_public_bytes(&row) {
            corpus.skipped_short += 1;
            continue;
        }
        let refs_key = span_raw_refs_key(&row)?;
        if !refs_key.is_empty() {
            live_with_refs.push((row, refs_key));
        }
    }
    live_with_refs = dedup_canonical_rows(live_with_refs);

    let lookup: HashMap<String, (String, String)> = if let Some(s) = store {
        let span_ids: Vec<&str> = live_with_refs
            .iter()
            .map(|(r, _)| r.span_id.as_str())
            .collect();
        s.semantic_span_lookup(tenant, model_id, dim, &span_ids)?
    } else {
        HashMap::new()
    };

    let mut missing_rows: Vec<SpanRow> = Vec::new();
    let mut missing_keys: Vec<String> = Vec::new();
    let mut batch_refs: BTreeSet<String> = BTreeSet::new();
    let mut batch_bytes = 0usize;

    for (row, refs_key) in live_with_refs {
        if lookup.get(&row.span_id).is_some_and(|(sid, cached_key)| {
            cached_key == &refs_key && loaded_shard_ids.contains(sid.as_str())
        }) {
            continue;
        }
        if missing_rows.len() >= max_delta_spans {
            corpus.live_delta_truncated = true;
            continue;
        }
        let refs = local_raw::row_references_for_fields(&row, Some(SEMANTIC_EMBED_FIELDS))?;
        let est = estimated_row_raw_bytes(&row, SEMANTIC_EMBED_FIELDS);
        if est > MAX_BATCH_RAW_BYTES_ESTIMATE || refs.len() > gently_raw::MAX_BATCH_OBJECTS {
            corpus.live_delta_truncated = true;
            continue;
        }
        let added_refs = refs.iter().filter(|r| !batch_refs.contains(*r)).count();
        if shard_records.len() + batch_refs.len() + added_refs > gently_raw::MAX_BATCH_OBJECTS
            || batch_bytes.saturating_add(est) > MAX_BATCH_RAW_BYTES_ESTIMATE
        {
            corpus.live_delta_truncated = true;
            continue;
        }
        batch_refs.extend(refs);
        batch_bytes = batch_bytes.saturating_add(est);
        missing_rows.push(row);
        missing_keys.push(refs_key);
    }

    let extra_blobs: Vec<&[u8]> = shard_records
        .iter()
        .map(|r| r.sealed_blob.as_slice())
        .collect();

    // Single combined reader prompt covering unindexed live delta + all overlapping shards.
    let decrypted_shards = if !missing_rows.is_empty() || !extra_blobs.is_empty() {
        let originals: Vec<Option<String>> =
            missing_rows.iter().map(|r| r.attrs_json.clone()).collect();
        match client
            .resolve_rows_and_decrypt_blobs(
                &mut missing_rows,
                Some(SEMANTIC_EMBED_FIELDS),
                &extra_blobs,
                gently_raw::MAX_SEALED_BLOB_PLAINTEXT_BYTES,
            )
            .await
        {
            Ok(blobs) => blobs,
            Err(err)
                if err
                    .downcast_ref::<crate::query_client::QueryFailure>()
                    .is_some_and(|qf| {
                        matches!(qf, crate::query_client::QueryFailure::RawBudget)
                    }) =>
            {
                zeroize_rows(&mut missing_rows);
                for (r, orig) in missing_rows.iter_mut().zip(originals) {
                    r.attrs_json = orig;
                }
                missing_rows.clear();
                missing_keys.clear();
                corpus.live_delta_truncated = true;
                if extra_blobs.is_empty() {
                    Vec::new()
                } else {
                    client
                        .decrypt_blobs(&extra_blobs, gently_raw::MAX_SEALED_BLOB_PLAINTEXT_BYTES)
                        .await?
                }
            }
            Err(err) => {
                zeroize_rows(&mut missing_rows);
                return Err(err);
            }
        }
    } else {
        Vec::new()
    };

    let mut hydrated_entries = Vec::with_capacity(missing_rows.len());
    let mut texts = Zeroizing::new(Vec::with_capacity(missing_rows.len()));
    {
        let _guard = SliceRowsZeroizeGuard(&mut missing_rows);
        for (row, refs_key) in _guard.0.iter().zip(missing_keys) {
            if !row_has_hydrated_embed_field(row) {
                corpus.live_delta_truncated = true;
                continue;
            }
            let Some(entry) = entry_from_row(row, refs_key) else {
                corpus.skipped_short += 1;
                continue;
            };
            let text = entry.doc.clone();
            hydrated_entries.push(entry);
            texts.push(text);
        }
    }
    let live_refreshed_ids: HashSet<String> =
        hydrated_entries.iter().map(|e| e.span_id.clone()).collect();

    for (record, plain) in shard_records.iter().zip(decrypted_shards.iter()) {
        let (mut entries, vecs, auth_map) =
            decode_authoritative_shard(store, plain, tenant, record, model_id, dim)?;
        for (idx, mut entry) in entries.drain(..).enumerate() {
            let auth_ok = match store {
                Some(_) => {
                    auth_map
                        .get(&entry.span_id)
                        .map(|(auth_shard, _)| auth_shard.as_str())
                        == Some(record.shard_id.as_str())
                }
                None => !auth_map
                    .get(&entry.span_id)
                    .is_some_and(|(auth_shard, _)| auth_shard != &record.shard_id),
            };
            if live_refreshed_ids.contains(&entry.span_id) || !auth_ok {
                entry.zeroize();
                continue;
            }
            corpus.scanned_spans += 1;
            if !entry_matches_filters(&entry, entry_filter) {
                entry.zeroize();
                continue;
            }
            let slice = &vecs[idx * dim as usize..(idx + 1) * dim as usize];
            corpus.entries.push(entry);
            corpus.vecs_f16.extend_from_slice(slice);
            corpus.sources.push("sealed_shard");
        }
    }

    if !hydrated_entries.is_empty() {
        let vecs_f16 = embed_texts_batched(semantic, &texts, model_id, dim as usize).await?;
        for t in texts.iter_mut() {
            t.zeroize();
        }
        corpus.unindexed_live_docs = hydrated_entries.len();

        for (idx, entry) in hydrated_entries.iter().enumerate() {
            if !entry_matches_filters(entry, entry_filter) {
                continue;
            }
            corpus.scanned_spans += 1;
            let slice = &vecs_f16[idx * dim as usize..(idx + 1) * dim as usize];
            corpus.entries.push(entry.clone());
            corpus.vecs_f16.extend_from_slice(slice);
            corpus.sources.push("live_decrypt");
        }

        if index_new {
            let sealed_max_ts = hydrated_entries
                .iter()
                .filter_map(|e| e.start_unix_nano.parse::<i64>().ok())
                .max();
            if let (Some(store), Ok(Some(manifest))) =
                (store, local_raw::load_verified_manifest(cfg))
            {
                let seal_res = seal_and_store_entries(
                    store,
                    &manifest,
                    tenant,
                    model_id,
                    dim,
                    hydrated_entries,
                    &vecs_f16,
                );
                match seal_res {
                    Ok((_, written)) => {
                        corpus.newly_indexed = written;
                        corpus.total_shards = store.semantic_shards_count(tenant, model_id, dim)?;
                        let is_unfiltered_global = trace_id.is_none()
                            && session_id.is_none()
                            && harness.is_none()
                            && cwd.is_none()
                            && tool_name.is_none()
                            && tool_category.is_none()
                            && status.is_none()
                            && until_nano.is_none();
                        if is_unfiltered_global
                            && since_nano.is_none()
                            && !corpus.live_delta_truncated
                        {
                            if let Some(prev_wm) = watermark.take() {
                                let bounds_docs = store
                                    .semantic_shards_bounds_and_count(tenant, model_id, dim)?
                                    .map(|(_, _, docs, _)| docs)
                                    .unwrap_or(prev_wm.indexed_docs.saturating_add(written));
                                let updated = SemanticWatermark {
                                    tenant_id: tenant.to_string(),
                                    model_id: model_id.to_string(),
                                    dim,
                                    scope: wm_scope.to_string(),
                                    oldest_indexed_start_unix_nano: prev_wm
                                        .oldest_indexed_start_unix_nano,
                                    last_indexed_start_unix_nano: prev_wm
                                        .last_indexed_start_unix_nano
                                        .max(
                                            sealed_max_ts
                                                .unwrap_or(prev_wm.last_indexed_start_unix_nano),
                                        ),
                                    indexed_docs: bounds_docs,
                                    updated_unix_nano: i64::try_from(now_unix_nanos())
                                        .unwrap_or(i64::MAX),
                                };
                                store.semantic_watermark_upsert(&updated)?;
                                watermark = Some(updated);
                            } else if prior_total_shards == 0 {
                                watermark = refresh_global_watermark(
                                    store, tenant, model_id, dim, wm_scope, false,
                                )?;
                            }
                            corpus.watermark_oldest_iso = watermark.as_ref().and_then(|w| {
                                format_iso_utc(&w.oldest_indexed_start_unix_nano.to_string())
                            });
                            corpus.watermark_newest_iso = watermark.as_ref().and_then(|w| {
                                format_iso_utc(&w.last_indexed_start_unix_nano.to_string())
                            });
                        }
                    }
                    Err(e) => tracing::warn!(error = %e, "failed to seal live semantic shard"),
                }
            }
        }
    }

    Ok(corpus)
}

struct RankedQueryOutcome {
    matches: Vec<ScoredCandidate>,
    skipped_duplicates: usize,
    rerank_model: Option<String>,
    max_rerank_prob: Option<f32>,
    low_confidence: bool,
    cosine_ordered_span_ids: Vec<String>,
}

impl Zeroize for RankedQueryOutcome {
    fn zeroize(&mut self) {
        for m in &mut self.matches {
            m.zeroize();
        }
        self.matches.clear();
    }
}

impl Drop for RankedQueryOutcome {
    fn drop(&mut self) {
        self.zeroize();
    }
}

#[allow(clippy::too_many_arguments)]
async fn score_and_rerank_query(
    semantic: &SemanticClient,
    corpus: &LoadedCorpus,
    dim: usize,
    query_text: &str,
    query_unit: &[f32],
    filter: &EntryFilter<'_>,
    limit: usize,
    rerank: bool,
) -> Result<RankedQueryOutcome> {
    let mut scored = Vec::new();
    for (idx, entry) in corpus.entries.iter().enumerate() {
        if !entry_matches_filters(entry, filter) {
            continue;
        }
        let slice = &corpus.vecs_f16[idx * dim..(idx + 1) * dim];
        let cosine = cosine_f16_f32(slice, query_unit);
        scored.push(ScoredCandidate {
            entry: entry.clone(),
            cosine,
            rerank_prob: None,
            source: corpus.sources[idx],
        });
    }

    let pre_dedup_count = scored.len();
    scored = dedup_scored_candidates(scored);
    let skipped_duplicates = pre_dedup_count.saturating_sub(scored.len());
    scored.sort_by(|a, b| {
        b.cosine
            .total_cmp(&a.cosine)
            .then_with(|| {
                entry_ts_desc_key(&b.entry)
                    .0
                    .cmp(&entry_ts_desc_key(&a.entry).0)
            })
            .then_with(|| a.entry.span_id.cmp(&b.entry.span_id))
    });

    if filter.trace_id.is_none() && filter.session_id.is_none() {
        scored = apply_trace_diversity(scored, MAX_PER_TRACE_DIVERSE);
    }

    let cosine_ordered_span_ids: Vec<String> =
        scored.iter().map(|c| c.entry.span_id.clone()).collect();

    let pre_rerank_cap = if rerank {
        RERANK_TOP_K.max(limit)
    } else {
        limit
    };
    scored.truncate(pre_rerank_cap);

    let mut rerank_model: Option<String> = None;
    let mut max_rerank_prob: Option<f32> = None;
    let mut low_confidence = false;

    if rerank && !scored.is_empty() {
        let k = scored.len().min(RERANK_TOP_K);
        let mut best = f32::NEG_INFINITY;
        for chunk in scored[..k].chunks_mut(RERANK_BATCH_DOCS) {
            let mut docs = Zeroizing::new(Vec::with_capacity(chunk.len()));
            for item in chunk.iter() {
                docs.push(item.entry.doc.clone());
            }
            let rr = semantic
                .rerank(query_text, &docs, Some(QUERY_INSTRUCTION))
                .await?;
            for d in docs.iter_mut() {
                d.zeroize();
            }
            rerank_model = Some(rr.model_id);
            for (item, &prob) in chunk.iter_mut().zip(rr.scores.iter()) {
                item.rerank_prob = Some(prob);
                if prob.is_finite() {
                    best = best.max(prob);
                }
            }
        }
        scored[..k].sort_by(|a, b| {
            let pa = a.rerank_prob.unwrap_or(f32::NEG_INFINITY);
            let pb = b.rerank_prob.unwrap_or(f32::NEG_INFINITY);
            pb.total_cmp(&pa)
                .then_with(|| b.cosine.total_cmp(&a.cosine))
                .then_with(|| {
                    entry_ts_desc_key(&b.entry)
                        .0
                        .cmp(&entry_ts_desc_key(&a.entry).0)
                })
                .then_with(|| a.entry.span_id.cmp(&b.entry.span_id))
        });
        scored.truncate(limit);
        if best.is_finite() {
            max_rerank_prob = Some(best);
            low_confidence = best < RERANK_ABSTAIN_THRESHOLD;
        } else {
            low_confidence = true;
        }
    } else {
        scored.truncate(limit);
        if scored.is_empty() {
            low_confidence = true;
        }
    }

    Ok(RankedQueryOutcome {
        matches: scored,
        skipped_duplicates,
        rerank_model,
        max_rerank_prob,
        low_confidence,
        cosine_ordered_span_ids,
    })
}

fn match_to_json(item: &ScoredCandidate, include_snippet: bool) -> Value {
    let mut obj = json!({
        "trace_id": item.entry.trace_id,
        "session_id": item.entry.session_id,
        "turn_id": item.entry.turn_id,
        "span_id": item.entry.span_id,
        "harness": item.entry.harness,
        "name": item.entry.name,
        "tool_name": item.entry.tool_name,
        "tool_category": item.entry.tool_category,
        "doc_kind": item.entry.doc_kind,
        "doc_chars": item.entry.doc.chars().count(),
        "cwd": item.entry.cwd,
        "start_iso": format_iso_utc(&item.entry.start_unix_nano),
        "cosine_score": (item.cosine * 10_000.0).round() / 10_000.0,
        "rerank_prob": item.rerank_prob.map(|p| (p * 10_000.0).round() / 10_000.0),
        "source": item.source,
    });
    if include_snippet {
        obj["snippet"] = json!(single_line_collapse(
            &item.entry.doc,
            MAX_RESULT_SNIPPET_CHARS
        ));
    }
    obj
}

fn row_has_hydrated_embed_field(row: &SpanRow) -> bool {
    let attrs = decode_otlp_kv(row.attrs_json.as_deref());
    let mut any_hydrated = false;
    for field in SEMANTIC_EMBED_FIELDS {
        let has_ref = attrs.contains_key(&format!("{field}.raw_ref"));
        let hydrated = attrs.get(*field).and_then(Value::as_str).is_some();
        if has_ref && !hydrated {
            return false;
        }
        if hydrated {
            any_hydrated = true;
        }
    }
    any_hydrated
}

/// Option A + Option B semantic search over decrypted canonical turns, errors, and shards.
pub async fn search_semantic(
    cfg: &Config,
    client: &QueryClient,
    semantic: &SemanticClient,
    req: &SemanticSearchRequest,
) -> Result<Value> {
    client.check_raw(RawMode::Resolve)?;
    let q_trimmed = req.query.trim();
    if q_trimmed.is_empty() {
        return Err(ExploreError::EmptyQuery.into());
    }

    // Embed the query BEFORE touching Touch ID so offline/missing workers fail fast.
    let (model_id, dim, query_units) =
        embed_query_texts(semantic, &[q_trimmed.to_string()]).await?;

    let since_nano = parse_nano_opt(req.since.as_deref(), false)?;
    let until_nano = parse_nano_opt(req.until.as_deref(), true)?;
    let limit = req.limit.clamp(1, 100);

    let filter = EntryFilter {
        trace_id: req.trace_id.as_deref(),
        session_id: req.session_id.as_deref(),
        harness: req.harness.as_deref(),
        cwd: req.cwd.as_deref(),
        tool_name: req.tool_name.as_deref(),
        tool_category: req.tool_category.as_deref(),
        status: req.status.as_deref(),
        since_nano,
        until_nano,
    };

    let mut corpus = load_corpus_single_batch(
        cfg,
        client,
        semantic,
        &model_id,
        dim,
        req.trace_id.as_deref(),
        req.session_id.as_deref(),
        req.harness.as_deref(),
        req.cwd.as_deref(),
        req.tool_name.as_deref(),
        req.tool_category.as_deref(),
        req.status.as_deref(),
        since_nano,
        until_nano,
        req.max_spans,
        SemanticIndexScope::Canonical,
        req.shards_only,
        req.index_new,
        &filter,
    )
    .await?;

    let mut outcome = score_and_rerank_query(
        semantic,
        &corpus,
        dim as usize,
        q_trimmed,
        &query_units[0],
        &filter,
        limit,
        req.rerank,
    )
    .await?;

    let matches: Vec<Value> = outcome
        .matches
        .iter()
        .map(|item| match_to_json(item, true))
        .collect();
    let coverage_complete = !corpus.shards_truncated
        && (!req.shards_only || corpus.total_shards > 0)
        && !corpus.live_delta_truncated;

    let result = json!({
        "query": q_trimmed,
        "mode": "semantic",
        "source": if req.shards_only { "sealed_shards_only" } else { "hybrid_shards_and_live" },
        "model_id": model_id,
        "dim": dim,
        "rerank_model": outcome.rerank_model,
        "low_confidence": outcome.low_confidence,
        "max_rerank_prob": outcome.max_rerank_prob.map(|p| (p * 10_000.0).round() / 10_000.0),
        "scanned_spans": corpus.scanned_spans,
        "shards_searched": corpus.shards_searched,
        "total_shards": corpus.total_shards,
        "newly_indexed": corpus.newly_indexed,
        "unindexed_live_docs": corpus.unindexed_live_docs,
        "skipped_short": corpus.skipped_short,
        "skipped_duplicates": outcome.skipped_duplicates,
        "watermark_oldest_iso": corpus.watermark_oldest_iso,
        "watermark_newest_iso": corpus.watermark_newest_iso,
        "coverage_complete": coverage_complete,
        "match_count": matches.len(),
        "matches": matches,
    });
    outcome.zeroize();
    corpus.zeroize();
    Ok(result)
}

/// Single-touch batch semantic search over N queries against one shard/delta decrypt pass.
pub async fn search_semantic_batch(
    cfg: &Config,
    client: &QueryClient,
    semantic: &SemanticClient,
    req: &SemanticBatchRequest,
) -> Result<Value> {
    client.check_raw(RawMode::Resolve)?;
    ensure!(!req.queries.is_empty(), ExploreError::EmptyQuery);
    let q_texts: Vec<String> = req
        .queries
        .iter()
        .map(|q| q.query.trim().to_string())
        .collect();
    for q in &q_texts {
        if q.is_empty() {
            return Err(ExploreError::EmptyQuery.into());
        }
    }

    let (model_id, dim, query_units) = embed_query_texts(semantic, &q_texts).await?;
    let since_nano = parse_nano_opt(req.since.as_deref(), false)?;
    let until_nano = parse_nano_opt(req.until.as_deref(), true)?;
    let limit = req.limit.clamp(1, 100);

    let shared_opt = |global: Option<&str>,
                      per_query: fn(&SemanticBatchQuery) -> Option<&str>|
     -> Option<String> {
        let mut all_match = true;
        for q in &req.queries {
            if let Some(ov) = per_query(q) {
                if global != Some(ov) {
                    all_match = false;
                    break;
                }
            }
        }
        all_match.then(|| global.map(str::to_string)).flatten()
    };
    let corpus_harness = shared_opt(req.harness.as_deref(), |q| q.harness.as_deref());
    let corpus_cwd = shared_opt(req.cwd.as_deref(), |q| q.cwd.as_deref());
    let corpus_tool_name = shared_opt(req.tool_name.as_deref(), |q| q.tool_name.as_deref());
    let corpus_tool_cat = shared_opt(req.tool_category.as_deref(), |q| q.tool_category.as_deref());
    let corpus_status = shared_opt(req.status.as_deref(), |q| q.status.as_deref());
    let mut corpus_since = since_nano;
    let mut corpus_until = until_nano;
    for q_spec in &req.queries {
        if let Some(s) = q_spec.since.as_deref() {
            let qs = parse_nano_opt(Some(s), false)?;
            corpus_since = match (corpus_since, qs) {
                (Some(a), Some(b)) => Some(a.min(b)),
                _ => None,
            };
        }
        if let Some(u) = q_spec.until.as_deref() {
            let qu = parse_nano_opt(Some(u), true)?;
            corpus_until = match (corpus_until, qu) {
                (Some(a), Some(b)) => Some(a.max(b)),
                _ => None,
            };
        }
    }

    let corpus_filter = EntryFilter {
        trace_id: req.trace_id.as_deref(),
        session_id: req.session_id.as_deref(),
        harness: corpus_harness.as_deref(),
        cwd: corpus_cwd.as_deref(),
        tool_name: corpus_tool_name.as_deref(),
        tool_category: corpus_tool_cat.as_deref(),
        status: corpus_status.as_deref(),
        since_nano: corpus_since,
        until_nano: corpus_until,
    };

    let any_tool_filter = req.tool_name.is_some()
        || req.tool_category.is_some()
        || req
            .queries
            .iter()
            .any(|q| q.tool_name.is_some() || q.tool_category.is_some());
    let live_scope = if any_tool_filter && corpus_tool_name.is_none() && corpus_tool_cat.is_none() {
        SemanticIndexScope::All
    } else {
        SemanticIndexScope::Canonical
    };

    let mut corpus = load_corpus_single_batch(
        cfg,
        client,
        semantic,
        &model_id,
        dim,
        req.trace_id.as_deref(),
        req.session_id.as_deref(),
        corpus_harness.as_deref(),
        corpus_cwd.as_deref(),
        corpus_tool_name.as_deref(),
        corpus_tool_cat.as_deref(),
        corpus_status.as_deref(),
        corpus_since,
        corpus_until,
        req.max_spans,
        live_scope,
        req.shards_only,
        req.index_new,
        &corpus_filter,
    )
    .await?;

    let mut results = Vec::with_capacity(req.queries.len());
    for (qi, q_spec) in req.queries.iter().enumerate() {
        let q_since = match q_spec.since.as_deref() {
            Some(s) => parse_nano_opt(Some(s), false)?,
            None => since_nano,
        };
        let q_until = match q_spec.until.as_deref() {
            Some(u) => parse_nano_opt(Some(u), true)?,
            None => until_nano,
        };
        let q_filter = EntryFilter {
            trace_id: req.trace_id.as_deref(),
            session_id: req.session_id.as_deref(),
            harness: q_spec.harness.as_deref().or(req.harness.as_deref()),
            cwd: q_spec.cwd.as_deref().or(req.cwd.as_deref()),
            tool_name: q_spec.tool_name.as_deref().or(req.tool_name.as_deref()),
            tool_category: q_spec
                .tool_category
                .as_deref()
                .or(req.tool_category.as_deref()),
            status: q_spec.status.as_deref().or(req.status.as_deref()),
            since_nano: q_since,
            until_nano: q_until,
        };
        let mut outcome = score_and_rerank_query(
            semantic,
            &corpus,
            dim as usize,
            &q_texts[qi],
            &query_units[qi],
            &q_filter,
            limit,
            req.rerank,
        )
        .await?;
        let matches: Vec<Value> = outcome
            .matches
            .iter()
            .map(|item| match_to_json(item, true))
            .collect();
        results.push(json!({
            "id": q_spec.id,
            "query": q_texts[qi],
            "rerank_model": outcome.rerank_model,
            "low_confidence": outcome.low_confidence,
            "max_rerank_prob": outcome.max_rerank_prob.map(|p| (p * 10_000.0).round() / 10_000.0),
            "skipped_duplicates": outcome.skipped_duplicates,
            "match_count": matches.len(),
            "matches": matches,
        }));
        outcome.zeroize();
    }

    let coverage_complete = !corpus.shards_truncated
        && (!req.shards_only || corpus.total_shards > 0)
        && !corpus.live_delta_truncated;
    let out = json!({
        "mode": "semantic",
        "source": if req.shards_only { "sealed_shards_only" } else { "hybrid_shards_and_live" },
        "model_id": model_id,
        "dim": dim,
        "scanned_spans": corpus.scanned_spans,
        "shards_searched": corpus.shards_searched,
        "total_shards": corpus.total_shards,
        "newly_indexed": corpus.newly_indexed,
        "unindexed_live_docs": corpus.unindexed_live_docs,
        "watermark_oldest_iso": corpus.watermark_oldest_iso,
        "watermark_newest_iso": corpus.watermark_newest_iso,
        "coverage_complete": coverage_complete,
        "query_count": results.len(),
        "results": results,
    });
    corpus.zeroize();
    Ok(out)
}

fn candidate_matches_expectation(entry: &ShardEntry, spec: &SemanticBatchQuery) -> bool {
    if let Some(exp_tid) = spec.expected_trace_id.as_deref() {
        if entry.trace_id != exp_tid {
            return false;
        }
    }
    if let Some(exp_cwd) = spec.expected_cwd.as_deref() {
        let ok = entry.cwd.as_deref().is_some_and(|c| {
            c.to_ascii_lowercase()
                .contains(&exp_cwd.to_ascii_lowercase())
        });
        if !ok {
            return false;
        }
    }
    if !spec.expected_terms.is_empty() {
        let lower_doc = Zeroizing::new(entry.doc.to_ascii_lowercase());
        if !spec
            .expected_terms
            .iter()
            .any(|term| lower_doc.contains(&term.to_ascii_lowercase()))
        {
            return false;
        }
    }
    true
}

/// Evaluate a suite of natural-language queries in ONE Touch ID prompt without cross-call caching.
pub async fn evaluate_semantic_suite(
    cfg: &Config,
    client: &QueryClient,
    semantic: &SemanticClient,
    req: &SemanticEvalRequest,
) -> Result<Value> {
    client.check_raw(RawMode::Resolve)?;
    ensure!(!req.queries.is_empty(), ExploreError::EmptyQuery);
    let q_texts: Vec<String> = req
        .queries
        .iter()
        .map(|q| q.query.trim().to_string())
        .collect();
    for q in &q_texts {
        if q.is_empty() {
            return Err(ExploreError::EmptyQuery.into());
        }
    }

    let (model_id, dim, query_units) = embed_query_texts(semantic, &q_texts).await?;
    let limit = req.limit.clamp(1, 100);
    let empty_filter = EntryFilter::default();

    let any_tool_filter = req
        .queries
        .iter()
        .any(|q| q.tool_name.is_some() || q.tool_category.is_some());
    let live_scope = if any_tool_filter {
        SemanticIndexScope::All
    } else {
        SemanticIndexScope::Canonical
    };
    let mut corpus = load_corpus_single_batch(
        cfg,
        client,
        semantic,
        &model_id,
        dim,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        1000,
        live_scope,
        req.shards_only,
        false,
        &empty_filter,
    )
    .await?;

    let entry_by_span_id: HashMap<&str, &ShardEntry> = corpus
        .entries
        .iter()
        .map(|e| (e.span_id.as_str(), e))
        .collect();

    let mut labeled_queries = 0usize;
    let mut hits_1 = 0usize;
    let mut hits_3 = 0usize;
    let mut hits_5 = 0usize;
    let mut hits_10 = 0usize;
    let mut rr_sum = 0.0f64;
    let mut promoted_count = 0usize;
    let mut low_confidence_count = 0usize;
    let mut case_reports = Vec::with_capacity(req.queries.len());

    for (qi, q_spec) in req.queries.iter().enumerate() {
        let q_since = parse_nano_opt(q_spec.since.as_deref(), false)?;
        let q_until = parse_nano_opt(q_spec.until.as_deref(), true)?;
        let q_filter = EntryFilter {
            harness: q_spec.harness.as_deref(),
            cwd: q_spec.cwd.as_deref(),
            tool_name: q_spec.tool_name.as_deref(),
            tool_category: q_spec.tool_category.as_deref(),
            status: q_spec.status.as_deref(),
            since_nano: q_since,
            until_nano: q_until,
            ..Default::default()
        };
        let mut outcome = score_and_rerank_query(
            semantic,
            &corpus,
            dim as usize,
            &q_texts[qi],
            &query_units[qi],
            &q_filter,
            limit.max(10),
            req.rerank,
        )
        .await?;

        if outcome.low_confidence {
            low_confidence_count += 1;
        }

        let has_expectation = q_spec.expected_trace_id.is_some()
            || q_spec.expected_cwd.is_some()
            || !q_spec.expected_terms.is_empty();

        let rerank_rank = if has_expectation {
            outcome
                .matches
                .iter()
                .position(|c| candidate_matches_expectation(&c.entry, q_spec))
                .map(|idx| idx + 1)
        } else {
            None
        };
        let cosine_only_rank = if has_expectation {
            outcome
                .cosine_ordered_span_ids
                .iter()
                .position(|sid| {
                    entry_by_span_id
                        .get(sid.as_str())
                        .is_some_and(|e| candidate_matches_expectation(e, q_spec))
                })
                .map(|idx| idx + 1)
        } else {
            None
        };
        let rerank_promoted_top1 =
            has_expectation && rerank_rank == Some(1) && cosine_only_rank.is_some_and(|r| r > 1);
        if rerank_promoted_top1 {
            promoted_count += 1;
        }

        if has_expectation {
            labeled_queries += 1;
            if let Some(rank) = rerank_rank {
                if rank == 1 {
                    hits_1 += 1;
                }
                if rank <= 3 {
                    hits_3 += 1;
                }
                if rank <= 5 {
                    hits_5 += 1;
                }
                if rank <= 10 {
                    hits_10 += 1;
                }
                rr_sum += 1.0 / (rank as f64);
            }
        }

        let matches: Vec<Value> = outcome
            .matches
            .iter()
            .take(limit)
            .map(|item| match_to_json(item, req.include_snippets))
            .collect();

        case_reports.push(json!({
            "id": q_spec.id,
            "query": q_texts[qi],
            "has_expectation": has_expectation,
            "rerank_rank": rerank_rank,
            "cosine_only_rank": cosine_only_rank,
            "rerank_promoted_top1": rerank_promoted_top1,
            "rerank_model": outcome.rerank_model,
            "low_confidence": outcome.low_confidence,
            "max_rerank_prob": outcome.max_rerank_prob.map(|p| (p * 10_000.0).round() / 10_000.0),
            "match_count": matches.len(),
            "matches": matches,
        }));
        outcome.zeroize();
    }

    let rate = |hits: usize| -> Option<f64> {
        (labeled_queries > 0)
            .then(|| ((hits as f64 / labeled_queries as f64) * 10_000.0).round() / 10_000.0)
    };
    let coverage_complete = !corpus.shards_truncated
        && (!req.shards_only || corpus.total_shards > 0)
        && !corpus.live_delta_truncated;

    let report = json!({
        "evaluated": true,
        "source": if req.shards_only { "sealed_shards_only" } else { "hybrid_shards_and_live" },
        "model_id": model_id,
        "dim": dim,
        "rerank_enabled": req.rerank,
        "include_snippets": req.include_snippets,
        "query_count": req.queries.len(),
        "labeled_queries": labeled_queries,
        "scanned_spans": corpus.scanned_spans,
        "shards_searched": corpus.shards_searched,
        "total_shards": corpus.total_shards,
        "unindexed_live_docs": corpus.unindexed_live_docs,
        "watermark_oldest_iso": corpus.watermark_oldest_iso,
        "watermark_newest_iso": corpus.watermark_newest_iso,
        "coverage_complete": coverage_complete,
        "metrics": {
            "hit_at_1": rate(hits_1),
            "hit_at_3": rate(hits_3),
            "hit_at_5": rate(hits_5),
            "hit_at_10": rate(hits_10),
            "mrr": if labeled_queries > 0 { Some(((rr_sum / labeled_queries as f64) * 10_000.0).round() / 10_000.0) } else { None },
            "rerank_promoted_top1_count": promoted_count,
            "low_confidence_count": low_confidence_count,
            "low_confidence_rate": if req.queries.is_empty() { 0.0 } else { ((low_confidence_count as f64 / req.queries.len() as f64) * 10_000.0).round() / 10_000.0 },
        },
        "cases": case_reports,
    });
    corpus.zeroize();
    Ok(report)
}

#[allow(clippy::too_many_arguments)]
async fn maybe_single_batch_with_compaction(
    store: &Store,
    manifest: &VerifiedManifest,
    client: &QueryClient,
    semantic: &SemanticClient,
    tenant: &str,
    model_id: &str,
    dim: u32,
    todo_rows: &mut [SpanRow],
    todo_keys: &[String],
    partials: &[SemanticShardRecord],
    batches: &mut usize,
) -> Result<Option<(usize, usize, usize, usize, usize)>> {
    let partials_blobs: Vec<&[u8]> = partials.iter().map(|s| s.sealed_blob.as_slice()).collect();
    let originals: Vec<Option<String>> = todo_rows.iter().map(|r| r.attrs_json.clone()).collect();
    *batches += 1;
    let decrypted_partials = match client
        .resolve_rows_and_decrypt_blobs(
            todo_rows,
            Some(SEMANTIC_EMBED_FIELDS),
            &partials_blobs,
            gently_raw::MAX_SEALED_BLOB_PLAINTEXT_BYTES,
        )
        .await
    {
        Ok(blobs) => blobs,
        Err(err)
            if err
                .downcast_ref::<crate::query_client::QueryFailure>()
                .is_some_and(|qf| matches!(qf, crate::query_client::QueryFailure::RawBudget)) =>
        {
            zeroize_rows(todo_rows);
            for (r, orig) in todo_rows.iter_mut().zip(originals) {
                r.attrs_json = orig;
            }
            *batches -= 1;
            return Ok(None);
        }
        Err(err) => {
            zeroize_rows(todo_rows);
            return Err(err);
        }
    };

    let mut new_entries = Vec::with_capacity(todo_rows.len());
    let mut new_texts = Zeroizing::new(Vec::with_capacity(todo_rows.len()));
    let mut skipped_short = 0usize;
    let mut skipped_missing = 0usize;
    {
        let _guard = SliceRowsZeroizeGuard(todo_rows);
        for (row, key) in _guard.0.iter().zip(todo_keys.iter()) {
            if !row_has_hydrated_embed_field(row) {
                skipped_missing += 1;
                continue;
            }
            let Some(entry) = entry_from_row(row, key.clone()) else {
                skipped_short += 1;
                continue;
            };
            let text = entry.doc.clone();
            new_entries.push(entry);
            new_texts.push(text);
        }
    }

    let dim_usize = dim as usize;
    let new_vecs = if new_texts.is_empty() {
        Zeroizing::new(Vec::new())
    } else {
        embed_texts_batched(semantic, &new_texts, model_id, dim_usize).await?
    };
    for t in new_texts.iter_mut() {
        t.zeroize();
    }

    let mut by_span: HashMap<String, CompactVecEntry> = HashMap::new();
    for (record, plain) in partials.iter().zip(decrypted_partials.iter()) {
        let (mut entries, vecs, auth_map) =
            decode_authoritative_shard(Some(store), plain, tenant, record, model_id, dim)?;
        for (idx, mut entry) in entries.drain(..).enumerate() {
            if auth_map
                .get(&entry.span_id)
                .map(|(auth_shard, _)| auth_shard.as_str())
                != Some(record.shard_id.as_str())
            {
                entry.zeroize();
                continue;
            }
            let slice = Zeroizing::new(vecs[idx * dim_usize..(idx + 1) * dim_usize].to_vec());
            let sid = entry.span_id.clone();
            by_span.insert(sid, (entry, slice));
        }
    }
    let newly_embedded = new_entries.len();
    let mut force_update_span_ids: HashSet<String> = HashSet::with_capacity(newly_embedded);
    for (idx, entry) in new_entries.into_iter().enumerate() {
        let slice = Zeroizing::new(new_vecs[idx * dim_usize..(idx + 1) * dim_usize].to_vec());
        let sid = entry.span_id.clone();
        force_update_span_ids.insert(sid.clone());
        by_span.insert(sid, (entry, slice));
    }

    if by_span.is_empty() {
        return Ok(Some((0, 0, skipped_short, skipped_missing, 0)));
    }

    let mut by_key: HashMap<(String, String), CompactVecEntry> =
        HashMap::with_capacity(by_span.len());
    for (_, (entry, slice)) in by_span {
        let key = (entry.trace_id.clone(), entry.raw_refs_key.clone());
        let replace = by_key.get(&key).is_none_or(|(prev, _)| {
            let p_new = entry_priority(&entry);
            let p_old = entry_priority(prev);
            p_new > p_old || (p_new == p_old && entry.span_id < prev.span_id)
        });
        if replace {
            by_key.insert(key, (entry, slice));
        }
    }

    let mut ordered: Vec<CompactVecEntry> = by_key.into_values().collect();
    ordered.sort_by(|(a, _), (b, _)| {
        let ta = a.start_unix_nano.parse::<u128>().unwrap_or(0);
        let tb = b.start_unix_nano.parse::<u128>().unwrap_or(0);
        ta.cmp(&tb).then_with(|| a.span_id.cmp(&b.span_id))
    });

    let mut merged_entries = Vec::with_capacity(ordered.len());
    let mut merged_vecs = Zeroizing::new(Vec::with_capacity(ordered.len() * dim_usize));
    for (entry, vec) in ordered {
        merged_entries.push(entry);
        merged_vecs.extend_from_slice(&vec);
    }
    let old_ids: Vec<String> = partials.iter().map(|s| s.shard_id.clone()).collect();
    let (shards_written, _) = seal_and_store_with_replace(
        store,
        manifest,
        tenant,
        model_id,
        dim,
        &mut merged_entries,
        &merged_vecs,
        ShardReplaceMode::Compact {
            old_ids: &old_ids,
            force_update_span_ids: &force_update_span_ids,
        },
    )?;
    Ok(Some((
        shards_written,
        newly_embedded,
        skipped_short,
        skipped_missing,
        old_ids.len(),
    )))
}

struct DeferredChunkedRow {
    row: SpanRow,
    raw_refs_key: String,
    manifests: Vec<(String, gently_raw::RawPayload)>,
    uncached_non_chunked: Vec<gently_raw::RawObject>,
}

struct DeferredChunkedGuard(Vec<DeferredChunkedRow>);

impl Drop for DeferredChunkedGuard {
    fn drop(&mut self) {
        for item in &mut self.0 {
            if let Some(blob) = item.row.attrs_json.as_mut() {
                blob.zeroize();
            }
        }
    }
}

fn map_bulk_open_err(err: gently_raw::Error) -> anyhow::Error {
    match err {
        gently_raw::Error::Oversized(_) => {
            anyhow::Error::new(crate::query_client::QueryFailure::RawBudget)
        }
        other => anyhow::Error::new(other).context(crate::query_client::QueryFailure::RawDecrypt),
    }
}

#[allow(clippy::too_many_arguments)]
async fn resolve_deferred_chunked_rows(
    client: &QueryClient,
    store: &Store,
    semantic: &SemanticClient,
    identities: &gently_raw::ReaderIdentities,
    model_id: &str,
    dim_usize: usize,
    deferred: &mut [DeferredChunkedRow],
    entries_out: &mut Vec<ShardEntry>,
    vecs_out: &mut Vec<u16>,
    batches: &mut usize,
    skipped_oversized: &mut usize,
    skipped_short: &mut usize,
    skipped_missing_raw: &mut usize,
) -> Result<()> {
    if deferred.is_empty() {
        return Ok(());
    }
    struct ChunkWork {
        row_idx: usize,
        manifest_idx: usize,
        chunk_refs: Vec<String>,
        row_chunk_bytes: usize,
    }
    let mut row_manifests: Vec<ChunkWork> = Vec::new();
    let mut unique_chunks: Vec<(String, gently_raw::BulkStanzas, [u8; 32], bool)> = Vec::new();
    let mut chunk_slot_by_ref: HashMap<String, Option<usize>> = HashMap::new();

    for (row_idx, item) in deferred.iter_mut().enumerate() {
        let mut row_failed_oversized = false;
        let mut row_missing_or_bad = false;
        let mut work_items = Vec::with_capacity(item.manifests.len());
        for (manifest_idx, (_mref, manifest_payload)) in item.manifests.iter().enumerate() {
            let Some(manifest) = gently_raw::chunk_manifest(manifest_payload)? else {
                continue;
            };
            if manifest.total_bytes > gently_raw::MAX_CHUNKED_BYTES {
                row_failed_oversized = true;
                break;
            }
            let mut seen_refs = HashSet::with_capacity(manifest.chunks.len());
            let mut chunk_refs = Vec::with_capacity(manifest.chunks.len());
            let mut missing_or_bad = false;
            let mut row_chunk_bytes = 0usize;
            for desc in &manifest.chunks {
                if !seen_refs.insert(desc.raw_ref.clone()) {
                    missing_or_bad = true;
                    break;
                }
                if !chunk_slot_by_ref.contains_key(&desc.raw_ref) {
                    if let Some((obj, from_store)) =
                        client.fetch_raw_object_for_index(&desc.raw_ref).await?
                    {
                        anyhow::ensure!(
                            obj.context.tenant_id == manifest_payload.context.tenant_id
                                && obj.context.device_id == manifest_payload.context.device_id
                                && obj.context.key_epoch == manifest_payload.context.key_epoch
                                && obj.context.session_id == manifest_payload.context.session_id
                                && obj.context.harness == manifest_payload.context.harness
                                && obj.context.event == manifest_payload.context.event
                                && obj.context.raw_ref == desc.raw_ref,
                            "raw chunk context does not match manifest"
                        );
                        let stanzas = gently_raw::extract_bulk_stanzas(&obj)?;
                        let digest: [u8; 32] = Sha256::digest(obj.ciphertext_b64.as_bytes()).into();
                        let idx = unique_chunks.len();
                        unique_chunks.push((desc.raw_ref.clone(), stanzas, digest, from_store));
                        chunk_slot_by_ref.insert(desc.raw_ref.clone(), Some(idx));
                    } else {
                        chunk_slot_by_ref.insert(desc.raw_ref.clone(), None);
                    }
                }
                match chunk_slot_by_ref.get(&desc.raw_ref).copied().flatten() {
                    Some(idx) => {
                        row_chunk_bytes = row_chunk_bytes
                            .saturating_add(unique_chunks[idx].1.estimated_se_request_bytes());
                        chunk_refs.push(desc.raw_ref.clone());
                    }
                    None => {
                        missing_or_bad = true;
                        break;
                    }
                }
            }
            if missing_or_bad {
                row_missing_or_bad = true;
                break;
            }
            work_items.push((manifest_idx, chunk_refs, row_chunk_bytes));
        }
        if row_failed_oversized {
            *skipped_oversized += 1;
            if let Some(a) = item.row.attrs_json.as_mut() {
                a.zeroize();
            }
            continue;
        }
        if row_missing_or_bad || work_items.is_empty() {
            if row_missing_or_bad {
                *skipped_missing_raw += 1;
            }
            if let Some(a) = item.row.attrs_json.as_mut() {
                a.zeroize();
            }
            continue;
        }
        for (manifest_idx, chunk_refs, row_chunk_bytes) in work_items {
            row_manifests.push(ChunkWork {
                row_idx,
                manifest_idx,
                chunk_refs,
                row_chunk_bytes,
            });
        }
    }
    if unique_chunks.is_empty() || row_manifests.is_empty() {
        return Ok(());
    }

    // Bulk-unwrap chunks in bounded sessions respecting both count and phase-1 request byte limits.
    let mut unwrapped_by_ref: HashMap<String, (Option<gently_raw::BulkFileKey>, [u8; 32], bool)> =
        HashMap::with_capacity(unique_chunks.len());
    let mut chunk_iter = unique_chunks.into_iter().peekable();
    while chunk_iter.peek().is_some() {
        let mut batch_meta = Vec::new();
        let mut batch_stanzas = Vec::new();
        let mut batch_se_bytes = 0usize;
        while let Some((_, ref stanzas, _, _)) = chunk_iter.peek() {
            let item_se = stanzas.estimated_se_request_bytes();
            if item_se > gently_raw::MAX_BULK_SESSION_REQUEST_BYTES {
                let (r, _, _, _) = chunk_iter.next().unwrap();
                unwrapped_by_ref.remove(&r);
                continue;
            }
            if !batch_stanzas.is_empty()
                && (batch_stanzas.len() >= gently_raw::MAX_BULK_INDEX_OBJECTS
                    || batch_se_bytes.saturating_add(item_se)
                        > gently_raw::MAX_BULK_SESSION_REQUEST_BYTES)
            {
                break;
            }
            let (r, stanzas, digest, from_store) = chunk_iter.next().unwrap();
            batch_se_bytes = batch_se_bytes.saturating_add(item_se);
            batch_meta.push((r, digest, from_store));
            batch_stanzas.push(stanzas);
        }
        if batch_stanzas.is_empty() {
            continue;
        }
        *batches += 1;
        let keys =
            gently_raw::unwrap_bulk_stanzas(batch_stanzas, identities).map_err(|e| match e {
                gently_raw::Error::Oversized(_) => {
                    anyhow::Error::new(crate::query_client::QueryFailure::RawBudget)
                }
                other => {
                    anyhow::Error::new(other).context(crate::query_client::QueryFailure::RawDecrypt)
                }
            })?;
        for ((r, digest, from_store), fk_opt) in batch_meta.into_iter().zip(keys) {
            unwrapped_by_ref.insert(r, (fk_opt, digest, from_store));
        }
    }

    // Reassemble per-row manifests, hydrate, cache after assembly succeeds, and embed.
    let mut work_by_row: BTreeMap<usize, Vec<ChunkWork>> = BTreeMap::new();
    for work in row_manifests {
        work_by_row.entry(work.row_idx).or_default().push(work);
    }

    let mut texts = Zeroizing::new(Vec::with_capacity(work_by_row.len()));
    let mut ready_entries = Vec::with_capacity(work_by_row.len());
    for (row_idx, works) in work_by_row {
        if works
            .iter()
            .any(|w| w.row_chunk_bytes > gently_raw::MAX_BULK_SESSION_REQUEST_BYTES)
        {
            *skipped_oversized += 1;
            continue;
        }
        let item = &mut deferred[row_idx];
        let mut assembled_ok = true;
        let mut row_failed_oversized = false;
        let mut to_cache: Vec<gently_raw::RawObject> =
            std::mem::take(&mut item.uncached_non_chunked);
        for work in works {
            let mut pieces = Vec::with_capacity(work.chunk_refs.len());
            let mut missing_piece = false;
            for cref in &work.chunk_refs {
                let Some((fk_opt, expected_digest, from_store)) = unwrapped_by_ref.get(cref) else {
                    missing_piece = true;
                    break;
                };
                let Some((obj, _)) = client.fetch_raw_object_for_index(cref).await? else {
                    missing_piece = true;
                    break;
                };
                let actual_digest: [u8; 32] = Sha256::digest(obj.ciphertext_b64.as_bytes()).into();
                anyhow::ensure!(
                    actual_digest == *expected_digest,
                    "raw chunk ciphertext changed during bulk unwrap"
                );
                let chunk_payload =
                    gently_raw::open_with_bulk_key(&obj, fk_opt.as_ref(), identities)
                        .map_err(map_bulk_open_err)?;
                pieces.push(chunk_payload);
                if !*from_store {
                    to_cache.push(obj);
                }
            }
            if missing_piece {
                assembled_ok = false;
                break;
            }
            let manifest_payload = &item.manifests[work.manifest_idx].1;
            let assembled = gently_raw::assemble_chunked(manifest_payload, &pieces)?;
            if let Err(err) = client.hydrate_bulk_row_payload(
                &mut item.row,
                &assembled,
                Some(SEMANTIC_EMBED_FIELDS),
            ) {
                if err
                    .downcast_ref::<crate::query_client::QueryFailure>()
                    .is_some_and(|qf| matches!(qf, crate::query_client::QueryFailure::RawBudget))
                {
                    row_failed_oversized = true;
                    *skipped_oversized += 1;
                    assembled_ok = false;
                    break;
                }
                return Err(err);
            }
        }
        if !assembled_ok {
            if !row_failed_oversized {
                *skipped_missing_raw += 1;
            }
            if let Some(a) = item.row.attrs_json.as_mut() {
                a.zeroize();
            }
            continue;
        }
        for obj in to_cache {
            store.raw_object_cache(&obj)?;
        }
        if !row_has_hydrated_embed_field(&item.row) {
            *skipped_missing_raw += 1;
            if let Some(a) = item.row.attrs_json.as_mut() {
                a.zeroize();
            }
            continue;
        }
        let key_str = item.raw_refs_key.clone();
        let entry_opt = entry_from_row(&item.row, key_str);
        if let Some(a) = item.row.attrs_json.as_mut() {
            a.zeroize();
        }
        let Some(entry) = entry_opt else {
            *skipped_short += 1;
            continue;
        };
        let text = entry.doc.clone();
        ready_entries.push(entry);
        texts.push(text);
    }

    if !texts.is_empty() {
        let vecs_f16 = embed_texts_batched(semantic, &texts, model_id, dim_usize).await?;
        for t in texts.iter_mut() {
            t.zeroize();
        }
        entries_out.extend(ready_entries);
        vecs_out.extend_from_slice(&vecs_f16);
    }
    Ok(())
}

pub async fn index_semantic(
    cfg: &Config,
    client: &QueryClient,
    semantic: &SemanticClient,
    req: &SemanticIndexRequest,
) -> Result<Value> {
    client.check_raw(RawMode::Resolve)?;
    let store = client
        .store()
        .ok_or_else(|| anyhow::Error::new(SemanticFailure::LocalReaderRequired))?;
    let manifest = local_raw::load_verified_manifest(cfg)?
        .context("semantic shard indexing requires capture_raw_values recipient policy (raw_manifest and raw_trust)")?;
    let health = semantic.health().await?;
    ensure!(
        health.embed_resolved != Some(false),
        SemanticFailure::ModelNotCached
    );
    // Probe active model_id + dim cleanly without touching keys yet.
    let probe = semantic.embed(&["probe".to_string()], None).await?;
    let model_id = probe.model_id.clone();
    let dim = u32::try_from(probe.dim).context("embedding dimension overflow")?;
    let tenant = client.tenant_id();

    let is_global_scope = matches!(
        req.scope,
        SemanticIndexScope::Canonical | SemanticIndexScope::All
    );
    let is_global_eligible = is_global_scope
        && req.harness.is_none()
        && req.cwd.is_none()
        && req.since.is_none()
        && req.until.is_none()
        && req.max_spans.is_none();

    let target_scope = req.scope.as_str();
    let incremental_watermark = if !req.rebuild && is_global_eligible {
        match store.semantic_watermark_get(tenant, &model_id, dim, target_scope)? {
            Some(wm) => Some(wm),
            None if req.scope == SemanticIndexScope::Canonical => {
                store.semantic_watermark_get(tenant, &model_id, dim, "all")?
            }
            None => None,
        }
    } else {
        None
    };
    let effective_since = req.since.clone().or_else(|| {
        incremental_watermark.as_ref().map(|w| {
            w.last_indexed_start_unix_nano
                .saturating_sub(WATERMARK_LOOKBACK_NANOS)
                .max(w.oldest_indexed_start_unix_nano)
                .to_string()
        })
    });

    let (raw_rows, fetch_truncated) = fetch_canonical_live_candidates(
        client,
        req.scope,
        None,
        None,
        req.harness.as_deref(),
        req.cwd.as_deref(),
        None,
        None,
        None,
        effective_since.as_deref(),
        req.until.as_deref(),
        req.max_spans.map(|m| m as usize),
    )
    .await?;

    let fetched = raw_rows.len();
    let mut candidate_min_ts: Option<i64> = None;
    let mut candidate_max_ts: Option<i64> = None;
    for row in &raw_rows {
        if let Ok(ts) = row.start_unix_nano.parse::<i64>() {
            candidate_min_ts = Some(candidate_min_ts.map_or(ts, |m| m.min(ts)));
            candidate_max_ts = Some(candidate_max_ts.map_or(ts, |m| m.max(ts)));
        }
    }
    let mut skipped_short = 0usize;
    let mut candidates: Vec<(SpanRow, String)> = Vec::new();
    for row in raw_rows {
        if row_known_too_short_from_public_bytes(&row) {
            skipped_short += 1;
            continue;
        }
        let key = span_raw_refs_key(&row)?;
        if !key.is_empty() {
            candidates.push((row, key));
        }
    }
    let before_dedup = candidates.len();
    candidates = dedup_canonical_rows(candidates);
    let skipped_duplicates = before_dedup.saturating_sub(candidates.len());

    let existing: HashMap<String, (String, String)> = if req.rebuild {
        HashMap::new()
    } else {
        let span_ids: Vec<&str> = candidates.iter().map(|(r, _)| r.span_id.as_str()).collect();
        store.semantic_span_lookup(tenant, &model_id, dim, &span_ids)?
    };

    let mut todo_pairs: Vec<(SpanRow, String)> = Vec::new();
    let mut skipped_covered = 0usize;
    for (row, key) in candidates {
        if existing
            .get(&row.span_id)
            .is_some_and(|(_, old_key)| old_key == &key)
        {
            skipped_covered += 1;
        } else {
            todo_pairs.push((row, key));
        }
    }
    // Seal chronologically so each shard spans a narrow, time-prunable window.
    todo_pairs.sort_by(|(a, _), (b, _)| {
        let ta = a.start_unix_nano.parse::<u128>().unwrap_or(0);
        let tb = b.start_unix_nano.parse::<u128>().unwrap_or(0);
        ta.cmp(&tb).then_with(|| a.span_id.cmp(&b.span_id))
    });
    let mut todo_rows: Vec<SpanRow> = Vec::with_capacity(todo_pairs.len());
    let mut todo_keys: Vec<String> = Vec::with_capacity(todo_pairs.len());
    for (row, key) in todo_pairs {
        todo_rows.push(row);
        todo_keys.push(key);
    }

    let mut shards_written = 0usize;
    let mut spans_indexed = 0usize;
    let mut batches = 0usize;
    let mut skipped_oversized = 0usize;
    let mut skipped_missing_raw = 0usize;
    let mut compacted_partial_shards = 0usize;
    let mut compacted_inline = false;
    let dim_usize = dim as usize;

    // Opportunity: if this is an incremental small delta (<200 docs) and >4 partial shards exist,
    // decrypt the new delta + existing partial shards together in ONE Touch ID tap and merge!
    if !req.rebuild && !todo_rows.is_empty() && todo_rows.len() <= SMALL_DELTA_COMPACT_DOCS {
        let partials = store.semantic_shards_list_partial(
            tenant,
            &model_id,
            dim,
            MAX_SHARD_SPANS,
            DEFAULT_PARTIAL_SHARD_MAX_SEALED_BYTES,
            64,
        )?;
        if partials.len() > COMPACT_PARTIAL_THRESHOLD {
            let mut batch_refs = BTreeSet::new();
            let mut batch_bytes = 0usize;
            for row in &todo_rows {
                let refs = local_raw::row_references_for_fields(row, Some(SEMANTIC_EMBED_FIELDS))?;
                batch_bytes =
                    batch_bytes.saturating_add(estimated_row_raw_bytes(row, SEMANTIC_EMBED_FIELDS));
                batch_refs.extend(refs);
            }
            if partials.len() + batch_refs.len() <= gently_raw::MAX_BATCH_OBJECTS
                && batch_bytes <= MAX_BATCH_RAW_BYTES_ESTIMATE
            {
                if let Some((sw, sp, short_in_batch, missing_in_batch, old_cnt)) =
                    maybe_single_batch_with_compaction(
                        store,
                        &manifest,
                        client,
                        semantic,
                        tenant,
                        &model_id,
                        dim,
                        &mut todo_rows,
                        &todo_keys,
                        &partials,
                        &mut batches,
                    )
                    .await?
                {
                    shards_written += sw;
                    spans_indexed += sp;
                    skipped_short += short_in_batch;
                    skipped_missing_raw += missing_in_batch;
                    compacted_partial_shards = old_cnt;
                    compacted_inline = true;
                }
            }
        }
    }

    if !compacted_inline && client.has_local_reader() && !todo_rows.is_empty() {
        let identities = client.load_local_reader_identities()?;
        let mut rebuild_entries: Vec<ShardEntry> = Vec::new();
        let mut rebuild_vecs: Zeroizing<Vec<u16>> = Zeroizing::new(Vec::new());
        let mut pending_entries: Vec<ShardEntry> = Vec::new();
        let mut pending_vecs: Zeroizing<Vec<u16>> = Zeroizing::new(Vec::new());
        let mut deferred_chunked = DeferredChunkedGuard(Vec::new());
        let mut ref_meta: HashMap<String, Option<(gently_raw::RawContext, [u8; 32], bool)>> =
            HashMap::new();

        let mut cursor = 0usize;
        while cursor < todo_rows.len() {
            // Partition super-batches by BOTH unique raw_ref count (<= MAX_BULK_INDEX_OBJECTS)
            // and estimated phase-1 SE stanza request bytes (<= MAX_BULK_SESSION_REQUEST_BYTES).
            let batch_start = cursor;
            let mut batch_end = cursor;
            let mut skip_oversized = false;
            let mut ref_to_slot: HashMap<String, Option<(usize, [u8; 32], bool)>> = HashMap::new();
            let mut stanzas_list: Vec<gently_raw::BulkStanzas> = Vec::new();
            let mut batch_se_bytes = 0usize;

            while batch_end < todo_rows.len() {
                let row = &todo_rows[batch_end];
                for blob in [row.attrs_json.as_deref(), row.resource_json.as_deref()]
                    .into_iter()
                    .flatten()
                {
                    crate::query_client::validate_public_attributes(blob)?;
                }
                let row_refs =
                    local_raw::row_references_for_fields(row, Some(SEMANTIC_EMBED_FIELDS))?;
                type RowStanzaEntry = (String, Option<(gently_raw::BulkStanzas, [u8; 32], bool)>);
                let mut row_new_stanzas: Vec<RowStanzaEntry> = Vec::new();
                let mut row_new_slots = 0usize;
                let mut row_new_se_bytes = 0usize;

                for reference in &row_refs {
                    if let Some(meta_opt) = ref_meta.get(reference) {
                        if let Some((ctx, digest, _)) = meta_opt {
                            local_raw::validate_row_context(tenant, row, ctx)?;
                            if !ref_to_slot.contains_key(reference)
                                && !row_new_stanzas.iter().any(|(r, _)| r == reference)
                            {
                                if let Some((obj, fresh_from_store)) =
                                    client.fetch_raw_object_for_index(reference).await?
                                {
                                    let actual_digest: [u8; 32] =
                                        Sha256::digest(obj.ciphertext_b64.as_bytes()).into();
                                    anyhow::ensure!(
                                        actual_digest == *digest,
                                        "raw object ciphertext changed during bulk unwrap"
                                    );
                                    let stanzas = gently_raw::extract_bulk_stanzas(&obj)?;
                                    row_new_se_bytes = row_new_se_bytes
                                        .saturating_add(stanzas.estimated_se_request_bytes());
                                    row_new_slots += 1;
                                    row_new_stanzas.push((
                                        reference.clone(),
                                        Some((stanzas, *digest, fresh_from_store)),
                                    ));
                                }
                            }
                        }
                        continue;
                    }
                    if row_new_stanzas.iter().any(|(r, _)| r == reference) {
                        continue;
                    }
                    if let Some((obj, from_store)) =
                        client.fetch_raw_object_for_index(reference).await?
                    {
                        local_raw::validate_row_context(tenant, row, &obj.context)?;
                        let stanzas = gently_raw::extract_bulk_stanzas(&obj)?;
                        let digest: [u8; 32] = Sha256::digest(obj.ciphertext_b64.as_bytes()).into();
                        row_new_se_bytes =
                            row_new_se_bytes.saturating_add(stanzas.estimated_se_request_bytes());
                        row_new_slots += 1;
                        ref_meta.insert(reference.clone(), Some((obj.context, digest, from_store)));
                        row_new_stanzas
                            .push((reference.clone(), Some((stanzas, digest, from_store))));
                    } else {
                        ref_meta.insert(reference.clone(), None);
                        row_new_stanzas.push((reference.clone(), None));
                    }
                }

                if row_new_slots > gently_raw::MAX_BULK_INDEX_OBJECTS
                    || row_new_se_bytes > gently_raw::MAX_BULK_SESSION_REQUEST_BYTES
                {
                    if batch_end > batch_start {
                        break;
                    }
                    skipped_oversized += 1;
                    batch_end += 1;
                    skip_oversized = true;
                    break;
                }
                if batch_end > batch_start
                    && (stanzas_list.len().saturating_add(row_new_slots)
                        > gently_raw::MAX_BULK_INDEX_OBJECTS
                        || batch_se_bytes.saturating_add(row_new_se_bytes)
                            > gently_raw::MAX_BULK_SESSION_REQUEST_BYTES)
                {
                    break;
                }

                batch_se_bytes = batch_se_bytes.saturating_add(row_new_se_bytes);
                for (reference, stanzas_opt) in row_new_stanzas {
                    if let Some((stanzas, digest, from_store)) = stanzas_opt {
                        let idx = stanzas_list.len();
                        stanzas_list.push(stanzas);
                        ref_to_slot.insert(reference, Some((idx, digest, from_store)));
                    } else {
                        ref_to_slot.insert(reference, None);
                    }
                }
                batch_end += 1;
            }

            if skip_oversized {
                cursor = batch_end;
                continue;
            }
            if batch_end == batch_start {
                continue;
            }

            // Unwrap all header keys in ONE hardware/reader session.
            let unwrapped_keys = if stanzas_list.is_empty() {
                Vec::new()
            } else {
                batches += 1;
                gently_raw::unwrap_bulk_stanzas(stanzas_list, &identities).map_err(|e| match e {
                    gently_raw::Error::Oversized(_) => {
                        anyhow::Error::new(crate::query_client::QueryFailure::RawBudget)
                    }
                    other => anyhow::Error::new(other)
                        .context(crate::query_client::QueryFailure::RawDecrypt),
                })?
            };
            let mut key_by_ref: HashMap<String, (Option<gently_raw::BulkFileKey>, [u8; 32], bool)> =
                HashMap::with_capacity(ref_to_slot.len());
            let mut key_slots: Vec<Option<gently_raw::BulkFileKey>> = unwrapped_keys;
            for (reference, slot_opt) in ref_to_slot {
                if let Some((idx, digest, from_store)) = slot_opt {
                    let fk = key_slots.get_mut(idx).and_then(Option::take);
                    key_by_ref.insert(reference, (fk, digest, from_store));
                }
            }

            // Pass B: stream decryption -> full-doc build -> embed -> immediate per-row zeroize.
            let mut sub_start = batch_start;
            while sub_start < batch_end {
                let sub_end = (sub_start + MAX_SHARD_SPANS).min(batch_end);
                let chunk = &mut todo_rows[sub_start..sub_end];
                let keys_slice = &todo_keys[sub_start..sub_end];
                let mut texts = Zeroizing::new(Vec::with_capacity(chunk.len()));
                {
                    let _guard = SliceRowsZeroizeGuard(chunk);
                    for (row, key_str) in _guard.0.iter_mut().zip(keys_slice.iter()) {
                        let row_refs =
                            local_raw::row_references_for_fields(row, Some(SEMANTIC_EMBED_FIELDS))?;
                        let mut hydrated_ok = true;
                        let mut row_missing = false;
                        let mut to_cache: Vec<gently_raw::RawObject> = Vec::new();
                        let mut row_manifests: Vec<(String, gently_raw::RawPayload)> = Vec::new();
                        for reference in row_refs {
                            let Some((fk_opt, expected_digest, from_store)) =
                                key_by_ref.get(&reference)
                            else {
                                row_missing = true;
                                break;
                            };
                            let Some((obj, _)) =
                                client.fetch_raw_object_for_index(&reference).await?
                            else {
                                row_missing = true;
                                break;
                            };
                            let actual_digest: [u8; 32] =
                                Sha256::digest(obj.ciphertext_b64.as_bytes()).into();
                            anyhow::ensure!(
                                actual_digest == *expected_digest,
                                "raw object ciphertext changed during bulk unwrap"
                            );
                            local_raw::validate_row_context(tenant, row, &obj.context)?;
                            let payload =
                                gently_raw::open_with_bulk_key(&obj, fk_opt.as_ref(), &identities)
                                    .map_err(map_bulk_open_err)?;
                            if let Some(cm) = gently_raw::chunk_manifest(&payload)? {
                                if cm.total_bytes > gently_raw::MAX_CHUNKED_BYTES {
                                    skipped_oversized += 1;
                                    hydrated_ok = false;
                                    break;
                                }
                                row_manifests.push((reference.clone(), payload));
                                if !*from_store {
                                    to_cache.push(obj);
                                }
                                continue;
                            }
                            if let Err(err) = client.hydrate_bulk_row_payload(
                                row,
                                &payload,
                                Some(SEMANTIC_EMBED_FIELDS),
                            ) {
                                if err
                                    .downcast_ref::<crate::query_client::QueryFailure>()
                                    .is_some_and(|qf| {
                                        matches!(qf, crate::query_client::QueryFailure::RawBudget)
                                    })
                                {
                                    skipped_oversized += 1;
                                    hydrated_ok = false;
                                    break;
                                }
                                return Err(err);
                            }
                            if !*from_store {
                                to_cache.push(obj);
                            }
                        }
                        if row_missing {
                            skipped_missing_raw += 1;
                        }
                        if row_missing || !hydrated_ok {
                            if let Some(a) = row.attrs_json.as_mut() {
                                a.zeroize();
                            }
                            continue;
                        }
                        if !row_manifests.is_empty() {
                            deferred_chunked.0.push(DeferredChunkedRow {
                                row: row.clone(),
                                raw_refs_key: key_str.clone(),
                                manifests: row_manifests,
                                uncached_non_chunked: to_cache,
                            });
                            if let Some(a) = row.attrs_json.as_mut() {
                                a.zeroize();
                            }
                            continue;
                        }
                        for obj in to_cache {
                            let cached_ref = obj.context.raw_ref.clone();
                            store.raw_object_cache(&obj)?;
                            if let Some((_, _, fs)) = key_by_ref.get_mut(&cached_ref) {
                                *fs = true;
                            }
                        }
                        let has_embed = row_has_hydrated_embed_field(row);
                        let entry_opt = if has_embed {
                            entry_from_row(row, key_str.clone())
                        } else {
                            None
                        };
                        if let Some(a) = row.attrs_json.as_mut() {
                            a.zeroize();
                        }
                        if !has_embed {
                            skipped_missing_raw += 1;
                            continue;
                        }
                        let Some(entry) = entry_opt else {
                            skipped_short += 1;
                            continue;
                        };
                        let text = entry.doc.clone();
                        if req.rebuild {
                            rebuild_entries.push(entry);
                        } else {
                            pending_entries.push(entry);
                        }
                        texts.push(text);
                    }
                }

                if !texts.is_empty() {
                    let vecs_f16 =
                        embed_texts_batched(semantic, &texts, &model_id, dim_usize).await?;
                    for t in texts.iter_mut() {
                        t.zeroize();
                    }
                    if req.rebuild {
                        rebuild_vecs.extend_from_slice(&vecs_f16);
                    } else {
                        pending_vecs.extend_from_slice(&vecs_f16);
                    }
                }

                if !req.rebuild && pending_entries.len() >= MAX_SHARD_SPANS {
                    let rest_entries = pending_entries.split_off(MAX_SHARD_SPANS);
                    let rest_vecs =
                        Zeroizing::new(pending_vecs.split_off(MAX_SHARD_SPANS * dim_usize));
                    let (sw, sp) = seal_and_store_entries(
                        store,
                        &manifest,
                        tenant,
                        &model_id,
                        dim,
                        pending_entries,
                        &pending_vecs,
                    )?;
                    shards_written += sw;
                    spans_indexed += sp;
                    pending_entries = rest_entries;
                    pending_vecs = rest_vecs;
                }
                sub_start = sub_end;
            }

            cursor = batch_end;
        }

        let had_deferred = !deferred_chunked.0.is_empty();
        if had_deferred {
            if req.rebuild {
                resolve_deferred_chunked_rows(
                    client,
                    store,
                    semantic,
                    &identities,
                    &model_id,
                    dim_usize,
                    &mut deferred_chunked.0,
                    &mut rebuild_entries,
                    &mut rebuild_vecs,
                    &mut batches,
                    &mut skipped_oversized,
                    &mut skipped_short,
                    &mut skipped_missing_raw,
                )
                .await?;
            } else {
                resolve_deferred_chunked_rows(
                    client,
                    store,
                    semantic,
                    &identities,
                    &model_id,
                    dim_usize,
                    &mut deferred_chunked.0,
                    &mut pending_entries,
                    &mut pending_vecs,
                    &mut batches,
                    &mut skipped_oversized,
                    &mut skipped_short,
                    &mut skipped_missing_raw,
                )
                .await?;
            }
        }

        if req.rebuild {
            if rebuild_entries.is_empty() {
                store.semantic_shards_replace_all_for_model(tenant, &model_id, dim, &[])?;
            } else {
                sort_entries_and_vecs_chronologically(
                    &mut rebuild_entries,
                    &mut rebuild_vecs,
                    dim_usize,
                );
                let (sw, sp) = seal_and_store_with_replace(
                    store,
                    &manifest,
                    tenant,
                    &model_id,
                    dim,
                    &mut rebuild_entries,
                    &rebuild_vecs,
                    ShardReplaceMode::RebuildModel,
                )?;
                shards_written += sw;
                spans_indexed += sp;
            }
        } else if !pending_entries.is_empty() {
            if had_deferred {
                sort_entries_and_vecs_chronologically(
                    &mut pending_entries,
                    &mut pending_vecs,
                    dim_usize,
                );
            }
            let (sw, sp) = seal_and_store_entries(
                store,
                &manifest,
                tenant,
                &model_id,
                dim,
                pending_entries,
                &pending_vecs,
            )?;
            shards_written += sw;
            spans_indexed += sp;
        }
    } else if !compacted_inline {
        let mut cursor = 0usize;
        let mut pending_entries: Vec<ShardEntry> = Vec::new();
        let mut pending_vecs: Zeroizing<Vec<u16>> = Zeroizing::new(Vec::new());
        let mut rebuild_entries: Vec<ShardEntry> = Vec::new();
        let mut rebuild_vecs: Zeroizing<Vec<u16>> = Zeroizing::new(Vec::new());

        while cursor < todo_rows.len() {
            let mut batch_end = cursor;
            let mut batch_refs = BTreeSet::new();
            let mut batch_bytes = 0usize;
            while batch_end < todo_rows.len() {
                let refs = local_raw::row_references_for_fields(
                    &todo_rows[batch_end],
                    Some(SEMANTIC_EMBED_FIELDS),
                )?;
                let est = estimated_row_raw_bytes(&todo_rows[batch_end], SEMANTIC_EMBED_FIELDS);
                let added_refs = refs.iter().filter(|r| !batch_refs.contains(*r)).count();
                if !batch_refs.is_empty()
                    && (batch_refs.len() + added_refs > 768
                        || batch_bytes.saturating_add(est) > MAX_BATCH_RAW_BYTES_ESTIMATE)
                {
                    break;
                }
                batch_refs.extend(refs);
                batch_bytes = batch_bytes.saturating_add(est);
                batch_end += 1;
                if batch_end - cursor >= 512 {
                    break;
                }
            }
            let chunk = &mut todo_rows[cursor..batch_end];
            let keys_slice = &todo_keys[cursor..batch_end];
            let resolved_mask =
                resolve_range_resilient(client, chunk, SEMANTIC_EMBED_FIELDS, &mut batches).await?;

            let mut texts = Zeroizing::new(Vec::with_capacity(chunk.len()));
            {
                let _guard = SliceRowsZeroizeGuard(chunk);
                for ((row, key), resolved_ok) in
                    _guard.0.iter().zip(keys_slice.iter()).zip(resolved_mask)
                {
                    if !resolved_ok || !row_has_hydrated_embed_field(row) {
                        if !resolved_ok {
                            skipped_oversized += 1;
                        } else {
                            skipped_missing_raw += 1;
                        }
                        continue;
                    }
                    let Some(entry) = entry_from_row(row, key.clone()) else {
                        skipped_short += 1;
                        continue;
                    };
                    let text = entry.doc.clone();
                    if req.rebuild {
                        rebuild_entries.push(entry);
                    } else {
                        pending_entries.push(entry);
                    }
                    texts.push(text);
                }
            }

            if !texts.is_empty() {
                let vecs_f16 = embed_texts_batched(semantic, &texts, &model_id, dim_usize).await?;
                for t in texts.iter_mut() {
                    t.zeroize();
                }
                if req.rebuild {
                    rebuild_vecs.extend_from_slice(&vecs_f16);
                } else {
                    pending_vecs.extend_from_slice(&vecs_f16);
                }
            }

            if !req.rebuild && pending_entries.len() >= MAX_SHARD_SPANS {
                let rest_entries = pending_entries.split_off(MAX_SHARD_SPANS);
                let rest_vecs = Zeroizing::new(pending_vecs.split_off(MAX_SHARD_SPANS * dim_usize));
                let (sw, sp) = seal_and_store_entries(
                    store,
                    &manifest,
                    tenant,
                    &model_id,
                    dim,
                    pending_entries,
                    &pending_vecs,
                )?;
                shards_written += sw;
                spans_indexed += sp;
                pending_entries = rest_entries;
                pending_vecs = rest_vecs;
            }
            cursor = batch_end;
        }

        if req.rebuild {
            if rebuild_entries.is_empty() {
                store.semantic_shards_replace_all_for_model(tenant, &model_id, dim, &[])?;
            } else {
                let (sw, sp) = seal_and_store_with_replace(
                    store,
                    &manifest,
                    tenant,
                    &model_id,
                    dim,
                    &mut rebuild_entries,
                    &rebuild_vecs,
                    ShardReplaceMode::RebuildModel,
                )?;
                shards_written += sw;
                spans_indexed += sp;
            }
        } else if !pending_entries.is_empty() {
            let (sw, sp) = seal_and_store_entries(
                store,
                &manifest,
                tenant,
                &model_id,
                dim,
                pending_entries,
                &pending_vecs,
            )?;
            shards_written += sw;
            spans_indexed += sp;
        }
    }

    let updated_wm = if is_global_eligible
        && !fetch_truncated
        && skipped_oversized == 0
        && skipped_missing_raw == 0
    {
        let shard_summary = store.semantic_shards_bounds_and_count(tenant, &model_id, dim)?;
        let shard_docs = shard_summary.map(|(_, _, docs, _)| docs).unwrap_or(0);
        let now_ns = i64::try_from(now_unix_nanos()).unwrap_or(i64::MAX);
        let next_bounds: Option<(i64, i64)> = if let Some(prev) = &incremental_watermark {
            let last = prev
                .last_indexed_start_unix_nano
                .max(candidate_max_ts.unwrap_or(prev.last_indexed_start_unix_nano));
            Some((prev.oldest_indexed_start_unix_nano, last))
        } else {
            candidate_min_ts.zip(candidate_max_ts)
        };
        let update_scope = |scope_name: &str| -> Result<Option<SemanticWatermark>> {
            match (next_bounds, shard_docs > 0) {
                (Some((oldest, last)), true) => {
                    let (merged_oldest, merged_last) = if !req.rebuild && compacted_inline {
                        if let Some(existing) =
                            store.semantic_watermark_get(tenant, &model_id, dim, scope_name)?
                        {
                            (
                                existing.oldest_indexed_start_unix_nano.min(oldest),
                                existing.last_indexed_start_unix_nano.max(last),
                            )
                        } else {
                            (oldest, last)
                        }
                    } else {
                        (oldest, last)
                    };
                    let wm = SemanticWatermark {
                        tenant_id: tenant.to_string(),
                        model_id: model_id.clone(),
                        dim,
                        scope: scope_name.to_string(),
                        oldest_indexed_start_unix_nano: merged_oldest,
                        last_indexed_start_unix_nano: merged_last,
                        indexed_docs: shard_docs,
                        updated_unix_nano: now_ns,
                    };
                    if req.rebuild || compacted_inline {
                        store.semantic_watermark_set(&wm)?;
                    } else {
                        store.semantic_watermark_upsert(&wm)?;
                    }
                    Ok(Some(wm))
                }
                _ => {
                    if req.rebuild {
                        store.semantic_watermark_delete(tenant, &model_id, dim, scope_name)?;
                    }
                    Ok(None)
                }
            }
        };
        if req.scope == SemanticIndexScope::All {
            let all_wm = update_scope("all")?;
            let _ = update_scope("canonical")?;
            all_wm
        } else {
            if req.rebuild {
                store.semantic_watermark_delete(tenant, &model_id, dim, "all")?;
            }
            update_scope(target_scope)?
        }
    } else if req.rebuild {
        // Filtered or incomplete rebuild invalidates all prior global watermarks for this model.
        store.semantic_watermark_delete_all(tenant, &model_id, dim)?;
        None
    } else {
        None
    };

    Ok(json!({
        "indexed": true,
        "scope": req.scope.as_str(),
        "model_id": model_id,
        "dim": dim,
        "scanned_spans": fetched,
        "skipped_short": skipped_short,
        "skipped_duplicates": skipped_duplicates,
        "skipped_covered": skipped_covered,
        "skipped_oversized": skipped_oversized,
        "skipped_missing_raw": skipped_missing_raw,
        "spans_indexed": spans_indexed,
        "shards_written": shards_written,
        "compacted_partial_shards": compacted_partial_shards,
        "decrypt_batches": batches,
        "watermark_oldest_iso": updated_wm.as_ref().and_then(|w| format_iso_utc(&w.oldest_indexed_start_unix_nano.to_string())),
        "watermark_newest_iso": updated_wm.as_ref().and_then(|w| format_iso_utc(&w.last_indexed_start_unix_nano.to_string())),
    }))
}

pub async fn semantic_status(cfg: &Config, semantic_opt: Option<&SemanticClient>) -> Result<Value> {
    let store_opt = if cfg.state_db().exists() {
        Some(Store::open(&cfg.state_db())?)
    } else {
        None
    };
    let stats = match &store_opt {
        Some(s) => s.semantic_shard_stats(&cfg.tenant_id)?,
        None => gently_store::SemanticShardStats::default(),
    };
    let (worker_available, worker_health) = match semantic_opt {
        Some(client) => match client.health().await {
            Ok(h) => (true, Some(h)),
            Err(_) => (false, None),
        },
        None => (false, None),
    };
    let mut models: Vec<Value> = Vec::with_capacity(stats.models.len());
    for m in stats.models {
        let watermarks = match &store_opt {
            Some(s) => s.semantic_watermarks_list(&cfg.tenant_id, &m.model_id, m.dim)?,
            None => Vec::new(),
        };
        let wm = watermarks
            .iter()
            .find(|w| w.scope == "canonical")
            .or_else(|| watermarks.iter().find(|w| w.scope == "all"))
            .or_else(|| watermarks.first());
        let scopes_json: Vec<Value> = watermarks
            .iter()
            .map(|w| {
                json!({
                    "scope": w.scope,
                    "oldest_iso": format_iso_utc(&w.oldest_indexed_start_unix_nano.to_string()),
                    "newest_iso": format_iso_utc(&w.last_indexed_start_unix_nano.to_string()),
                    "indexed_docs": w.indexed_docs,
                })
            })
            .collect();
        models.push(json!({
            "model_id": m.model_id,
            "dim": m.dim,
            "shards": m.shards,
            "partial_shards": m.partial_shards,
            "spans": m.spans,
            "sealed_bytes": m.bytes,
            "watermark_oldest_iso": wm.and_then(|w| format_iso_utc(&w.oldest_indexed_start_unix_nano.to_string())),
            "watermark_newest_iso": wm.and_then(|w| format_iso_utc(&w.last_indexed_start_unix_nano.to_string())),
            "watermark_indexed_docs": wm.map(|w| w.indexed_docs),
            "watermark_scopes": scopes_json,
        }));
    }
    Ok(json!({
        "tenant_id": cfg.tenant_id,
        "shards": stats.shards,
        "partial_shards": stats.partial_shards,
        "covered_spans": stats.covered_spans,
        "sealed_bytes": stats.sealed_bytes,
        "models": models,
        "endpoint": semantic_opt.map(SemanticClient::endpoint_label),
        "worker_available": worker_available,
        "worker_health": worker_health,
    }))
}

pub async fn semantic_compact(
    cfg: &Config,
    client: &QueryClient,
    semantic: &SemanticClient,
    prune_old_models: bool,
) -> Result<Value> {
    client.check_raw(RawMode::Resolve)?;
    let store = client
        .store()
        .ok_or_else(|| anyhow::Error::new(SemanticFailure::LocalReaderRequired))?;
    let manifest = local_raw::load_verified_manifest(cfg)?
        .context("semantic shard compaction requires capture_raw_values recipient policy")?;
    let probe = semantic.embed(&["probe".to_string()], None).await?;
    let model_id = probe.model_id.clone();
    let dim = u32::try_from(probe.dim).context("embedding dimension overflow")?;
    let tenant = client.tenant_id();

    let partials = store.semantic_shards_list_partial(
        tenant,
        &model_id,
        dim,
        MAX_SHARD_SPANS,
        DEFAULT_PARTIAL_SHARD_MAX_SEALED_BYTES,
        gently_raw::MAX_BATCH_OBJECTS,
    )?;
    if partials.len() <= 1 {
        let pruned_other_models = if prune_old_models {
            store.semantic_shards_prune_other_models(tenant, &model_id, dim)?
        } else {
            0
        };
        return Ok(json!({
            "compacted": false,
            "reason": "no multiple partial shards to merge",
            "partial_shards": partials.len(),
            "pruned_other_models": pruned_other_models,
        }));
    }

    let blob_refs: Vec<&[u8]> = partials.iter().map(|s| s.sealed_blob.as_slice()).collect();
    let plaintexts = client
        .decrypt_blobs(&blob_refs, gently_raw::MAX_SEALED_BLOB_PLAINTEXT_BYTES)
        .await?;

    let mut by_span: HashMap<String, (ShardEntry, Zeroizing<Vec<u16>>)> = HashMap::new();
    let dim_usize = dim as usize;
    for (record, plain) in partials.iter().zip(plaintexts.iter()) {
        let (mut entries, vecs, auth_map) =
            decode_authoritative_shard(Some(store), plain, tenant, record, &model_id, dim)?;
        for (idx, mut entry) in entries.drain(..).enumerate() {
            if auth_map
                .get(&entry.span_id)
                .map(|(auth_shard, _)| auth_shard.as_str())
                != Some(record.shard_id.as_str())
            {
                entry.zeroize();
                continue;
            }
            let slice = Zeroizing::new(vecs[idx * dim_usize..(idx + 1) * dim_usize].to_vec());
            let sid = entry.span_id.clone();
            let replace = by_span.get(&sid).is_none_or(|(prev, _)| {
                let p_new = entry_priority(&entry);
                let p_old = entry_priority(prev);
                p_new > p_old
                    || (p_new == p_old && entry_ts_desc_key(&entry).0 > entry_ts_desc_key(prev).0)
            });
            if replace {
                by_span.insert(sid, (entry, slice));
            }
        }
    }

    let mut by_key: HashMap<(String, String), CompactVecEntry> =
        HashMap::with_capacity(by_span.len());
    for (_, (entry, slice)) in by_span {
        let key = (entry.trace_id.clone(), entry.raw_refs_key.clone());
        let replace = by_key.get(&key).is_none_or(|(prev, _)| {
            let p_new = entry_priority(&entry);
            let p_old = entry_priority(prev);
            p_new > p_old || (p_new == p_old && entry.span_id < prev.span_id)
        });
        if replace {
            by_key.insert(key, (entry, slice));
        }
    }

    let mut ordered: Vec<(ShardEntry, Zeroizing<Vec<u16>>)> = by_key.into_values().collect();
    ordered.sort_by(|(a, _), (b, _)| {
        let ta = a.start_unix_nano.parse::<u128>().unwrap_or(0);
        let tb = b.start_unix_nano.parse::<u128>().unwrap_or(0);
        ta.cmp(&tb).then_with(|| a.span_id.cmp(&b.span_id))
    });

    let mut all_entries: Vec<ShardEntry> = Vec::with_capacity(ordered.len());
    let mut all_vecs: Zeroizing<Vec<u16>> =
        Zeroizing::new(Vec::with_capacity(ordered.len() * dim_usize));
    for (entry, vec) in ordered {
        all_entries.push(entry);
        all_vecs.extend_from_slice(&vec);
    }

    let old_ids: Vec<String> = partials.iter().map(|s| s.shard_id.clone()).collect();
    let pruned_other_models = if prune_old_models {
        store.semantic_shards_prune_other_models(tenant, &model_id, dim)?
    } else {
        0
    };
    let empty_updates = HashSet::new();
    let (new_shards, _) = seal_and_store_with_replace(
        store,
        &manifest,
        tenant,
        &model_id,
        dim,
        &mut all_entries,
        &all_vecs,
        ShardReplaceMode::Compact {
            old_ids: &old_ids,
            force_update_span_ids: &empty_updates,
        },
    )?;
    let remaining_bounds = store.semantic_shards_bounds_and_count(tenant, &model_id, dim)?;
    let now_ns = i64::try_from(now_unix_nanos()).unwrap_or(i64::MAX);
    let existing_scopes = store.semantic_watermarks_list(tenant, &model_id, dim)?;
    for mut wm in existing_scopes {
        match remaining_bounds {
            Some((smin, smax, sdocs, _)) if sdocs > 0 => {
                let clamped_oldest = wm.oldest_indexed_start_unix_nano.max(smin);
                let clamped_last = wm.last_indexed_start_unix_nano.min(smax);
                if clamped_oldest > clamped_last {
                    store.semantic_watermark_delete(tenant, &model_id, dim, &wm.scope)?;
                } else {
                    wm.oldest_indexed_start_unix_nano = clamped_oldest;
                    wm.last_indexed_start_unix_nano = clamped_last;
                    wm.indexed_docs = sdocs;
                    wm.updated_unix_nano = now_ns;
                    store.semantic_watermark_set(&wm)?;
                }
            }
            _ => {
                store.semantic_watermark_delete(tenant, &model_id, dim, &wm.scope)?;
            }
        }
    }

    Ok(json!({
        "compacted": true,
        "old_shards": old_ids.len(),
        "new_shards": new_shards,
        "pruned_other_models": pruned_other_models,
    }))
}

pub fn semantic_clear(cfg: &Config) -> Result<Value> {
    let removed = if cfg.state_db().exists() {
        Store::open(&cfg.state_db())?.semantic_shards_clear(&cfg.tenant_id)?
    } else {
        0
    };
    Ok(json!({
        "cleared": true,
        "tenant_id": cfg.tenant_id,
        "shards_removed": removed,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_entry(
        span_id: &str,
        trace_id: &str,
        refs_key: &str,
        doc: &str,
        cosine: f32,
    ) -> ScoredCandidate {
        ScoredCandidate {
            entry: ShardEntry {
                span_id: span_id.into(),
                trace_id: trace_id.into(),
                session_id: None,
                turn_id: None,
                harness: Some("claude-code".into()),
                cwd: Some("/workspace/repo".into()),
                name: "turn:1".into(),
                tool_name: None,
                tool_category: None,
                status: 1,
                start_unix_nano: "1700000000000000000".into(),
                raw_refs_key: refs_key.into(),
                doc_kind: "turn".into(),
                doc: doc.into(),
            },
            cosine,
            rerank_prob: None,
            source: "sealed_shard",
        }
    }

    #[test]
    fn fp16_roundtrip_and_cosine_accuracy() {
        for val in [0.0f32, -0.0, 1.0, -1.0, 65504.0, 1e-5, -1e-5] {
            let encoded = f32_to_f16(val);
            let decoded = f16_to_f32(encoded);
            let tol = (val.abs() * 1e-3).max(1e-6);
            assert!((val - decoded).abs() <= tol, "val={val} decoded={decoded}");
        }
        assert_eq!(f16_to_f32(f32_to_f16(f32::MAX)), f32::INFINITY);
        let a = l2_normalize_f32(&[0.5, -0.25, 0.75, 0.125]);
        let b = l2_normalize_f32(&[0.4, -0.2, 0.8, 0.1]);
        let exact = a.iter().zip(&b).map(|(x, y)| x * y).sum::<f32>();
        let a_f16: Vec<u16> = a.iter().copied().map(f32_to_f16).collect();
        let approx = cosine_f16_f32(&a_f16, &b);
        assert!(
            (exact - approx).abs() < 1e-3,
            "exact={exact} approx={approx}"
        );
    }

    #[test]
    fn gsv2_shard_roundtrip_and_mismatch_rejection() {
        let entry = ShardEntry {
            span_id: "0123456789abcdef".into(),
            trace_id: "tr1".into(),
            session_id: Some("sess1".into()),
            turn_id: Some("turn1".into()),
            harness: Some("codex".into()),
            cwd: Some("/workspace/repo".into()),
            name: "turn:1".into(),
            tool_name: None,
            tool_category: None,
            status: 1,
            start_unix_nano: "1700000000000000000".into(),
            raw_refs_key: "gently.prompt=0123".into(),
            doc_kind: "turn".into(),
            doc: "User: synthetic secret prompt\n\nAssistant: full assistant answer".into(),
        };
        let header = ShardHeader {
            version: SHARD_HEADER_VERSION,
            tenant_id: "personal".into(),
            shard_id: "shard1".into(),
            model_id: "qwen3-embed-0.6b".into(),
            dim: 4,
            entries: vec![entry],
        };
        let vecs: Vec<u16> = [1.0f32, 0.0, 0.0, 0.0]
            .into_iter()
            .map(f32_to_f16)
            .collect();
        let bytes = encode_shard(&header, &vecs).unwrap();
        assert_eq!(&bytes[..4], b"GSV2");
        let (decoded_entries, decoded_vecs) =
            decode_shard(&bytes, "personal", "shard1", "qwen3-embed-0.6b", 4, Some(1)).unwrap();
        assert_eq!(decoded_entries.len(), 1);
        assert_eq!(decoded_entries[0].doc_kind, "turn");
        assert!(decoded_entries[0].doc.contains("full assistant answer"));
        assert_eq!(&*decoded_vecs, &vecs);

        assert!(decode_shard(&bytes, "other", "shard1", "qwen3-embed-0.6b", 4, Some(1)).is_err());
        assert!(
            decode_shard(&bytes, "personal", "shard2", "qwen3-embed-0.6b", 4, Some(1)).is_err()
        );
        assert!(decode_shard(&bytes, "personal", "shard1", "other-model", 4, Some(1)).is_err());
        assert!(
            decode_shard(&bytes, "personal", "shard1", "qwen3-embed-0.6b", 8, Some(1)).is_err()
        );
        assert!(
            decode_shard(&bytes, "personal", "shard1", "qwen3-embed-0.6b", 4, Some(2)).is_err()
        );
    }

    #[test]
    fn build_semantic_document_preserves_full_text_without_metadata_header_and_strips_wrappers() {
        let long_prompt = format!(
            "<ADDITIONAL_METADATA>workspace=/tmp/ignore</ADDITIONAL_METADATA>\n<USER_REQUEST>\n{}\n</USER_REQUEST>\n<CONTEXT_SUMMARY>old summary</CONTEXT_SUMMARY>",
            "mutex contention diagnostic ".repeat(140)
        );
        let long_reply = format!(
            "<SYSTEM_MESSAGE>wakeup</SYSTEM_MESSAGE>\n{}",
            "fixed the poisoned RwLock cleanly ".repeat(120)
        );
        let row = SpanRow {
            span_id: "sp1".into(),
            trace_id: "tr1".into(),
            parent_span_id: None,
            name: "turn:1".into(),
            kind: 1,
            start_unix_nano: "1700000000000000000".into(),
            end_unix_nano: None,
            status: 1,
            session_id: Some("s1".into()),
            harness: Some("antigravity".into()),
            tool_name: None,
            tool_use_id: None,
            turn_id: Some("t1".into()),
            effective_start_unix_nano: None,
            effective_end_unix_nano: None,
            resource_json: None,
            attrs_json: Some(
                json!([
                    {"key": "gently.prompt", "value": {"stringValue": long_prompt}},
                    {"key": "gently.assistant", "value": {"stringValue": long_reply}},
                    {"key": "gently.prompt.raw_ref", "value": {"stringValue": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}}
                ])
                .to_string(),
            ),
        };
        let (kind, doc) = build_semantic_document(&row).expect("meaningful document");
        assert_eq!(kind, "turn");
        assert!(!doc.contains("workspace="));
        assert!(!doc.contains("span="));
        assert!(!doc.contains("<USER_REQUEST>"));
        assert!(!doc.contains("old summary"));
        assert!(!doc.contains("wakeup"));
        assert!(
            doc.len() > 6000,
            "full prompt+reply must not be truncated: {}",
            doc.len()
        );

        // Short trivial fillers (< 16 chars after cleaning) are filtered out.
        let trivial = SpanRow {
            span_id: "sp-short".into(),
            trace_id: "tr1".into(),
            parent_span_id: None,
            name: "turn:2".into(),
            kind: 1,
            start_unix_nano: "1700000000000000000".into(),
            end_unix_nano: None,
            status: 1,
            session_id: None,
            harness: None,
            tool_name: None,
            tool_use_id: None,
            turn_id: None,
            effective_start_unix_nano: None,
            effective_end_unix_nano: None,
            resource_json: None,
            attrs_json: Some(
                json!([
                    {"key": "gently.prompt", "value": {"stringValue": "<USER_REQUEST>yes</USER_REQUEST>"}},
                    {"key": "gently.prompt.raw_ref", "value": {"stringValue": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}},
                    {"key": "gently.prompt.bytes", "value": {"intValue": "3"}}
                ])
                .to_string(),
            ),
        };
        assert!(row_known_too_short_from_public_bytes(&trivial));
        assert!(build_semantic_document(&trivial).is_none());
    }

    #[test]
    fn dedup_content_and_trace_diversity_and_plumbing_filters() {
        let items = vec![
            mk_entry(
                "sp1",
                "tr1",
                "r1",
                "Inspect the semantic search latency issue",
                0.91,
            ),
            mk_entry(
                "sp2",
                "tr2",
                "r2",
                "Inspect  the   semantic search latency   issue",
                0.89,
            ),
            mk_entry(
                "sp3",
                "tr1",
                "r3",
                "Another document in tr1 AAAAAAAAAAAAAAAAA",
                0.88,
            ),
            mk_entry(
                "sp4",
                "tr1",
                "r4",
                "Another document in tr1 BBBBBBBBBBBBBBBBB",
                0.87,
            ),
            mk_entry(
                "sp5",
                "tr1",
                "r5",
                "Another document in tr1 CCCCCCCCCCCCCCCCC",
                0.86,
            ),
            mk_entry(
                "sp6",
                "tr3",
                "r6",
                "Distinct trace document DDDDDDDDDDDDDDDDD",
                0.70,
            ),
        ];
        let mut deduped = dedup_scored_candidates(items);
        // sp2 was normalized-duplicate of sp1 with lower cosine.
        assert_eq!(deduped.len(), 5);
        assert!(!deduped.iter().any(|c| c.entry.span_id == "sp2"));

        deduped.sort_by(|a, b| b.cosine.total_cmp(&a.cosine));
        let diverse = apply_trace_diversity(deduped, 3);
        let top4_traces: Vec<&str> = diverse[..4]
            .iter()
            .map(|c| c.entry.trace_id.as_str())
            .collect();
        // tr1 capped at 3 in primary so tr3 moves ahead of 4th tr1 item (sp5).
        assert_eq!(top4_traces, vec!["tr1", "tr1", "tr1", "tr3"]);
        assert_eq!(diverse[4].entry.span_id, "sp5");

        let mk_named = |name: &str| SpanRow {
            span_id: "s".into(),
            trace_id: "t".into(),
            parent_span_id: None,
            name: name.into(),
            kind: 1,
            start_unix_nano: "0".into(),
            end_unix_nano: None,
            status: 1,
            session_id: None,
            harness: None,
            tool_name: None,
            tool_use_id: None,
            turn_id: None,
            effective_start_unix_nano: None,
            effective_end_unix_nano: None,
            resource_json: None,
            attrs_json: None,
        };
        assert!(is_telemetry_plumbing(&mk_named("hook:Stop")));
        assert!(is_telemetry_plumbing(&mk_named("PreInvocation")));
        assert!(is_telemetry_plumbing(&mk_named("PostToolBatch")));
        assert!(is_telemetry_plumbing(&mk_named("model_request")));
        assert!(is_telemetry_plumbing(&mk_named("session")));
        assert!(!is_telemetry_plumbing(&mk_named("turn:1")));
        assert!(!is_telemetry_plumbing(&mk_named("tool:Bash")));

        assert_eq!(SemanticIndexScope::Canonical.as_str(), "canonical");
        assert_eq!(SemanticIndexScope::Turns.as_str(), "turns");
        assert_eq!(SemanticIndexScope::All.as_str(), "all");
        assert_eq!(RERANK_TOP_K, 20);
    }

    #[test]
    fn length_sorted_embed_batches_isolate_outlier_docs() {
        let mut lens = vec![200usize; 35];
        lens.insert(0, 24_000);
        lens.push(22_000);
        let batches = plan_length_sorted_embed_batches(&lens);
        // First 32 short docs fit together (32 * 200 = 6,400 <= 32,000),
        // remaining 3 short docs batch separately from the two >20K outliers,
        // and each >20K outlier is isolated in its own 1-doc batch.
        assert_eq!(batches[0].len(), 32);
        assert!(batches[0].iter().all(|&i| lens[i] == 200));
        assert_eq!(batches[1].len(), 3);
        assert!(batches[1].iter().all(|&i| lens[i] == 200));
        assert_eq!(batches[2].len(), 1);
        assert_eq!(lens[batches[2][0]], 22_000);
        assert_eq!(batches[3].len(), 1);
        assert_eq!(lens[batches[3][0]], 24_000);
    }

    #[cfg(unix)]
    #[test]
    fn search_semantic_batch_widens_live_scope_on_per_query_tool_override() {
        use age::secrecy::ExposeSecret;
        use base64::{engine::general_purpose::STANDARD, Engine};
        use gently_raw::{Manifest, OwnerKey, RawContext, Recipient, TrustPin, VerifiedManifest};
        use std::io::{BufRead, BufReader, Read, Write};
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::net::UnixListener;

        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().join("state");
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::set_permissions(&state_dir, std::fs::Permissions::from_mode(0o700)).unwrap();

        let reader = gently_raw::generate_device_identity();
        let owner = OwnerKey::generate();
        let manifest = Manifest {
            version: 1,
            tenant_id: "personal".into(),
            key_epoch: 1,
            expires_unix_secs: 4_102_444_800,
            readers: vec![Recipient {
                device_id: "reader".into(),
                key_id: "key".into(),
                recipient: reader.to_public().to_string(),
            }],
        };
        let signed = gently_raw::sign_manifest(manifest, &owner).unwrap();
        let pin = TrustPin {
            tenant_id: "personal".into(),
            owner_verify_key_b64: owner.verification_key_b64(),
            min_epoch: 1,
            manifest_digest: gently_raw::manifest_digest(&signed.manifest).unwrap(),
        };
        let verified = VerifiedManifest::verify(&signed, &pin).unwrap();
        let manifest_path = dir.path().join("manifest.json");
        let trust_path = dir.path().join("trust.json");
        let id_path = dir.path().join("reader.age");
        std::fs::write(&manifest_path, serde_json::to_vec(&signed).unwrap()).unwrap();
        std::fs::write(&trust_path, serde_json::to_vec(&pin).unwrap()).unwrap();
        std::fs::write(&id_path, reader.to_string().expose_secret()).unwrap();
        std::fs::set_permissions(&id_path, std::fs::Permissions::from_mode(0o600)).unwrap();

        let ref_read = "55555555555555555555555555555501".to_string();
        let ref_bash = "55555555555555555555555555555502".to_string();
        let obj_read = gently_raw::seal(
            &verified,
            RawContext {
                tenant_id: "personal".into(),
                device_id: "capture".into(),
                key_epoch: 1,
                raw_ref: ref_read.clone(),
                session_id: "sess-tool".into(),
                harness: "claude-code".into(),
                event: "PostToolUse".into(),
            },
            BTreeMap::from([(
                "gently.tool_response".into(),
                "alpha_read_tool_sentinel output contents".into(),
            )]),
            BTreeMap::from([("gently.tool_response".into(), vec!["sp-read".into()])]),
        )
        .unwrap();
        let obj_bash = gently_raw::seal(
            &verified,
            RawContext {
                tenant_id: "personal".into(),
                device_id: "capture".into(),
                key_epoch: 1,
                raw_ref: ref_bash.clone(),
                session_id: "sess-tool".into(),
                harness: "claude-code".into(),
                event: "PostToolUse".into(),
            },
            BTreeMap::from([(
                "gently.tool_response".into(),
                "beta_bash_tool_sentinel output contents".into(),
            )]),
            BTreeMap::from([("gently.tool_response".into(), vec!["sp-bash".into()])]),
        )
        .unwrap();

        let spans = json!([
            {
                "span_id": "sp-bash",
                "trace_id": "trace-tool",
                "parent_span_id": null,
                "name": "tool:Bash",
                "kind": 3,
                "start_unix_nano": "1700000200000000000",
                "end_unix_nano": "1700000201000000000",
                "status": 1,
                "session_id": "sess-tool",
                "harness": "claude-code",
                "tool_name": "Bash",
                "tool_use_id": null,
                "turn_id": "t1",
                "resource_json": serde_json::to_string(&json!([
                    {"key":"gently.tenant_id","value":{"stringValue":"personal"}},
                    {"key":"gently.device_id","value":{"stringValue":"capture"}}
                ])).unwrap(),
                "attrs_json": serde_json::to_string(&json!([
                    {"key": "gently.event", "value": {"stringValue": "PostToolUse"}},
                    {"key": "gently.tool_response.raw_ref", "value": {"stringValue": ref_bash}}
                ])).unwrap(),
            },
            {
                "span_id": "sp-read",
                "trace_id": "trace-tool",
                "parent_span_id": null,
                "name": "tool:Read",
                "kind": 3,
                "start_unix_nano": "1700000100000000000",
                "end_unix_nano": "1700000101000000000",
                "status": 1,
                "session_id": "sess-tool",
                "harness": "claude-code",
                "tool_name": "Read",
                "tool_use_id": null,
                "turn_id": "t1",
                "resource_json": serde_json::to_string(&json!([
                    {"key":"gently.tenant_id","value":{"stringValue":"personal"}},
                    {"key":"gently.device_id","value":{"stringValue":"capture"}}
                ])).unwrap(),
                "attrs_json": serde_json::to_string(&json!([
                    {"key": "gently.event", "value": {"stringValue": "PostToolUse"}},
                    {"key": "gently.tool_response.raw_ref", "value": {"stringValue": ref_read}}
                ])).unwrap(),
            }
        ]);
        let mut objects = HashMap::new();
        objects.insert(ref_read, serde_json::to_string(&obj_read).unwrap());
        objects.insert(ref_bash, serde_json::to_string(&obj_bash).unwrap());

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let spans_str = serde_json::to_string(&spans).unwrap();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let spans_str = spans_str.clone();
                let objects = objects.clone();
                std::thread::spawn(move || {
                    let mut stream = stream;
                    let mut buf = [0u8; 4096];
                    let Ok(n) = stream.read(&mut buf) else {
                        return;
                    };
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .unwrap_or("")
                        .split_whitespace()
                        .nth(1)
                        .unwrap_or("/");
                    let (status, body) = if let Some(rest) = path.strip_prefix("/v1/raw-values/") {
                        let rref = rest.split('?').next().unwrap_or("");
                        match objects.get(rref) {
                            Some(b) => ("200 OK", b.clone()),
                            None => ("404 Not Found", "{}".into()),
                        }
                    } else if path.contains("op=spans") {
                        let mut rows: Vec<Value> = serde_json::from_str(&spans_str).unwrap();
                        if path.contains("name=turn") || path.contains("status=2") {
                            rows.clear();
                        }
                        ("200 OK", serde_json::to_string(&rows).unwrap())
                    } else {
                        ("404 Not Found", "{}".into())
                    };
                    let reply = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(reply.as_bytes());
                });
            }
        });

        let sock_path = state_dir.join("semantic.sock");
        let sock_listener = UnixListener::bind(&sock_path).unwrap();
        std::fs::set_permissions(&sock_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::thread::spawn(move || {
            for stream in sock_listener.incoming().flatten() {
                std::thread::spawn(move || {
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut writer = stream;
                    let mut line = String::new();
                    while reader.read_line(&mut line).unwrap_or(0) > 0 {
                        let req: Value = serde_json::from_str(line.trim()).unwrap();
                        line.clear();
                        let resp = match req["op"].as_str().unwrap_or("") {
                            "health" => json!({
                                "ok": true,
                                "embed_model": "qwen3-embed-0.6b",
                                "rerank_model": "qwen3-rerank-0.6b",
                                "dim": 4,
                                "embed_resolved": true
                            }),
                            "embed" => {
                                let texts = req["texts"].as_array().unwrap();
                                let mut raw = Vec::new();
                                for t in texts {
                                    let s = t.as_str().unwrap_or("");
                                    let v = if s.contains("alpha") {
                                        [1.0f32, 0.0, 0.0, 0.0]
                                    } else if s.contains("beta") {
                                        [0.0f32, 1.0, 0.0, 0.0]
                                    } else {
                                        [0.0f32, 0.0, 1.0, 0.0]
                                    };
                                    for f in v {
                                        raw.extend_from_slice(&f.to_le_bytes());
                                    }
                                }
                                json!({"ok": true, "model_id": "qwen3-embed-0.6b", "dim": 4, "count": texts.len(), "vectors_f32_b64": STANDARD.encode(raw)})
                            }
                            _ => json!({"ok": false, "error": "unsupported"}),
                        };
                        let mut out = serde_json::to_vec(&resp).unwrap();
                        out.push(b'\n');
                        if writer.write_all(&out).is_err() {
                            break;
                        }
                    }
                });
            }
        });

        let cfg = Config {
            collector_url: format!("http://{addr}"),
            token: "synthetic-token".into(),
            read_token: String::new(),
            state_dir,
            prefer_quic: false,
            export_batch: 512,
            export_timeout_secs: 15,
            query_timeout_secs: 30,
            stale_export_warning_hours: 0,
            capture_raw_values: true,
            capture_usage: true,
            tenant_id: "personal".into(),
            device_id: "local".into(),
            sync_raw_values: false,
            resolve_raw_values: true,
            raw_manifest: Some(manifest_path),
            raw_trust: Some(trust_path),
            raw_identity: Some(id_path),
            semantic_socket: Some(sock_path),
            semantic_url: None,
        };
        let qclient = QueryClient::new(&cfg).unwrap();
        let sclient = SemanticClient::from_config(&cfg).unwrap();
        let req = SemanticBatchRequest {
            queries: vec![
                SemanticBatchQuery {
                    id: Some("q-read".into()),
                    query: "alpha".into(),
                    expected_trace_id: None,
                    expected_cwd: None,
                    expected_terms: Vec::new(),
                    harness: None,
                    cwd: None,
                    tool_name: Some("Read".into()),
                    tool_category: None,
                    status: None,
                    since: None,
                    until: None,
                },
                SemanticBatchQuery {
                    id: Some("q-bash".into()),
                    query: "beta".into(),
                    expected_trace_id: None,
                    expected_cwd: None,
                    expected_terms: Vec::new(),
                    harness: None,
                    cwd: None,
                    tool_name: Some("Bash".into()),
                    tool_category: None,
                    status: None,
                    since: None,
                    until: None,
                },
            ],
            trace_id: None,
            session_id: None,
            harness: None,
            cwd: None,
            tool_name: None,
            tool_category: None,
            status: None,
            since: None,
            until: None,
            limit: 5,
            max_spans: 100,
            rerank: false,
            shards_only: false,
            index_new: false,
        };
        let rt = tokio::runtime::Runtime::new().unwrap();
        let out = rt
            .block_on(search_semantic_batch(&cfg, &qclient, &sclient, &req))
            .unwrap();
        assert_eq!(out["results"][0]["match_count"], 1);
        assert_eq!(out["results"][0]["matches"][0]["span_id"], "sp-read");
        assert_eq!(out["results"][1]["match_count"], 1);
        assert_eq!(out["results"][1]["matches"][0]["span_id"], "sp-bash");

        // Regression: a recorded "canonical" watermark ahead of an unindexed tool span must NOT
        // cause a tool-filtered or `All`-scope search (or eval suite) to skip older live tool spans.
        let canonical_only_store = Store::open(&cfg.state_db()).unwrap();
        canonical_only_store
            .semantic_watermark_set(&SemanticWatermark {
                tenant_id: "personal".into(),
                model_id: "qwen3-embed-0.6b".into(),
                dim: 4,
                scope: "canonical".into(),
                oldest_indexed_start_unix_nano: 2_000_000_000_000_000_000,
                last_indexed_start_unix_nano: 2_000_000_000_000_000_000,
                indexed_docs: 1,
                updated_unix_nano: 2_000_000_000_000_000_000,
            })
            .unwrap();
        drop(canonical_only_store);

        let tool_req = SemanticBatchRequest {
            queries: vec![SemanticBatchQuery {
                id: Some("q-tool-old".into()),
                query: "alpha".into(),
                expected_trace_id: None,
                expected_cwd: None,
                expected_terms: Vec::new(),
                harness: None,
                cwd: None,
                tool_name: Some("Read".into()),
                tool_category: None,
                status: None,
                since: None,
                until: None,
            }],
            trace_id: None,
            session_id: None,
            harness: None,
            cwd: None,
            tool_name: Some("Read".into()),
            tool_category: None,
            status: None,
            since: None,
            until: None,
            limit: 5,
            max_spans: 100,
            rerank: false,
            shards_only: false,
            index_new: false,
        };
        let tool_out = rt
            .block_on(search_semantic_batch(&cfg, &qclient, &sclient, &tool_req))
            .unwrap();
        assert_eq!(tool_out["results"][0]["match_count"], 1);
        assert_eq!(tool_out["results"][0]["matches"][0]["span_id"], "sp-read");
    }

    #[test]
    fn snippet_collapse_strips_terminal_and_bidi_controls() {
        assert_eq!(
            single_line_collapse("ok\u{202e}\x1b]0;spoof\u{9c}\x1b[31m  clean\x1b[0m", 100),
            "ok clean"
        );
    }

    #[cfg(unix)]
    #[test]
    fn semantic_watermarks_preserve_scope_isolation_and_skip_missing_raw() {
        use age::secrecy::ExposeSecret;
        use base64::{engine::general_purpose::STANDARD, Engine};
        use gently_raw::{Manifest, OwnerKey, RawContext, Recipient, TrustPin, VerifiedManifest};
        use std::io::{BufRead, BufReader, Read, Write};
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::net::UnixListener;

        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().join("state");
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::set_permissions(&state_dir, std::fs::Permissions::from_mode(0o700)).unwrap();

        let reader = gently_raw::generate_device_identity();
        let owner = OwnerKey::generate();
        let manifest = Manifest {
            version: 1,
            tenant_id: "personal".into(),
            key_epoch: 1,
            expires_unix_secs: 4_102_444_800,
            readers: vec![Recipient {
                device_id: "reader".into(),
                key_id: "key".into(),
                recipient: reader.to_public().to_string(),
            }],
        };
        let signed = gently_raw::sign_manifest(manifest, &owner).unwrap();
        let pin = TrustPin {
            tenant_id: "personal".into(),
            owner_verify_key_b64: owner.verification_key_b64(),
            min_epoch: 1,
            manifest_digest: gently_raw::manifest_digest(&signed.manifest).unwrap(),
        };
        let verified = VerifiedManifest::verify(&signed, &pin).unwrap();
        let manifest_path = dir.path().join("manifest.json");
        let trust_path = dir.path().join("trust.json");
        let id_path = dir.path().join("reader.age");
        std::fs::write(&manifest_path, serde_json::to_vec(&signed).unwrap()).unwrap();
        std::fs::write(&trust_path, serde_json::to_vec(&pin).unwrap()).unwrap();
        std::fs::write(&id_path, reader.to_string().expose_secret()).unwrap();
        std::fs::set_permissions(&id_path, std::fs::Permissions::from_mode(0o600)).unwrap();

        let mk_obj = |rref: &str, sid: &str, span_id: &str, text: &str| {
            gently_raw::seal(
                &verified,
                RawContext {
                    tenant_id: "personal".into(),
                    device_id: "capture".into(),
                    key_epoch: 1,
                    raw_ref: rref.into(),
                    session_id: sid.into(),
                    harness: "claude-code".into(),
                    event: "UserPromptSubmit".into(),
                },
                BTreeMap::from([("gently.prompt".into(), text.into())]),
                BTreeMap::from([("gently.prompt".into(), vec![span_id.into()])]),
            )
            .unwrap()
        };

        let ref5 = "66666666666666666666666666666605";
        let ref10 = "66666666666666666666666666666610";
        let ref_missing = "66666666666666666666666666666612";
        let obj5 = mk_obj(
            ref5,
            "sess-wm",
            "sp-5",
            "day5 semantic prompt text long enough to index cleanly",
        );
        let obj10 = mk_obj(
            ref10,
            "sess-wm",
            "sp-10",
            "day10 semantic prompt text long enough to index cleanly",
        );
        let objects: HashMap<String, String> = HashMap::from([
            (ref5.into(), serde_json::to_string(&obj5).unwrap()),
            (ref10.into(), serde_json::to_string(&obj10).unwrap()),
        ]);

        let mk_row = |span_id: &str, ts: &str, rref: &str| {
            json!({
                "span_id": span_id,
                "trace_id": "tr-wm",
                "parent_span_id": null,
                "name": "turn:1",
                "kind": 1,
                "start_unix_nano": ts,
                "end_unix_nano": ts,
                "status": 1,
                "session_id": "sess-wm",
                "harness": "claude-code",
                "tool_name": null,
                "tool_use_id": null,
                "turn_id": "t1",
                "resource_json": serde_json::to_string(&json!([
                    {"key":"gently.tenant_id","value":{"stringValue":"personal"}},
                    {"key":"gently.device_id","value":{"stringValue":"capture"}}
                ])).unwrap(),
                "attrs_json": serde_json::to_string(&json!([
                    {"key":"gently.prompt.raw_ref","value":{"stringValue":rref}},
                    {"key":"gently.prompt.bytes","value":{"intValue":80}}
                ])).unwrap()
            })
        };

        let include_missing = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let include_missing_srv = include_missing.clone();
        let all_rows = std::sync::Arc::new(vec![
            mk_row("sp-5", "5000000000000000000", ref5),
            mk_row("sp-10", "10000000000000000000", ref10),
        ]);
        let missing_row = mk_row("sp-missing", "12000000000000000000", ref_missing);

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let objects = objects.clone();
                let all_rows = all_rows.clone();
                let missing_row = missing_row.clone();
                let include_missing_srv = include_missing_srv.clone();
                std::thread::spawn(move || {
                    let mut stream = stream;
                    let mut buf = [0u8; 4096];
                    let Ok(n) = stream.read(&mut buf) else {
                        return;
                    };
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .unwrap_or("")
                        .split_whitespace()
                        .nth(1)
                        .unwrap_or("/");
                    let (status, body) = if let Some(rest) = path.strip_prefix("/v1/raw-values/") {
                        let rref = rest.split('?').next().unwrap_or("");
                        match objects.get(rref) {
                            Some(b) => ("200 OK", b.clone()),
                            None => ("404 Not Found", "{}".into()),
                        }
                    } else if path.contains("op=spans") {
                        if path.contains("status=2") {
                            ("200 OK", "[]".into())
                        } else {
                            let mut rows = Vec::new();
                            if !include_missing_srv.load(std::sync::atomic::Ordering::Acquire) {
                                rows.push(all_rows[0].clone());
                            } else {
                                rows.push(all_rows[0].clone());
                                rows.push(all_rows[1].clone());
                                rows.push(missing_row);
                            }
                            ("200 OK", serde_json::to_string(&rows).unwrap())
                        }
                    } else {
                        ("404 Not Found", "{}".into())
                    };
                    let reply = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(reply.as_bytes());
                });
            }
        });

        let sock_path = state_dir.join("semantic.sock");
        let sock_listener = UnixListener::bind(&sock_path).unwrap();
        std::fs::set_permissions(&sock_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::thread::spawn(move || {
            for stream in sock_listener.incoming().flatten() {
                std::thread::spawn(move || {
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut writer = stream;
                    let mut line = String::new();
                    while reader.read_line(&mut line).unwrap_or(0) > 0 {
                        let req: Value = serde_json::from_str(line.trim()).unwrap();
                        line.clear();
                        let resp = match req["op"].as_str().unwrap_or("") {
                            "health" => json!({
                                "ok": true,
                                "embed_model": "qwen3-embed-0.6b",
                                "rerank_model": "qwen3-rerank-0.6b",
                                "dim": 4,
                                "embed_resolved": true
                            }),
                            "embed" => {
                                let texts = req["texts"].as_array().unwrap();
                                let mut raw = Vec::new();
                                for _ in texts {
                                    for f in [1.0f32, 0.0, 0.0, 0.0] {
                                        raw.extend_from_slice(&f.to_le_bytes());
                                    }
                                }
                                json!({"ok": true, "model_id": "qwen3-embed-0.6b", "dim": 4, "count": texts.len(), "vectors_f32_b64": STANDARD.encode(raw)})
                            }
                            _ => json!({"ok": false, "error": "unsupported"}),
                        };
                        let mut out = serde_json::to_vec(&resp).unwrap();
                        out.push(b'\n');
                        if writer.write_all(&out).is_err() {
                            break;
                        }
                    }
                });
            }
        });

        let cfg = Config {
            collector_url: format!("http://{addr}"),
            token: "synthetic-token".into(),
            read_token: String::new(),
            state_dir,
            prefer_quic: false,
            export_batch: 512,
            export_timeout_secs: 15,
            query_timeout_secs: 30,
            stale_export_warning_hours: 0,
            capture_raw_values: true,
            capture_usage: true,
            tenant_id: "personal".into(),
            device_id: "local".into(),
            sync_raw_values: false,
            resolve_raw_values: true,
            raw_manifest: Some(manifest_path),
            raw_trust: Some(trust_path),
            raw_identity: Some(id_path),
            semantic_socket: Some(sock_path),
            semantic_url: None,
        };
        let qclient = QueryClient::new(&cfg).unwrap();
        let sclient = SemanticClient::from_config(&cfg).unwrap();
        let rt = tokio::runtime::Runtime::new().unwrap();

        // Step 1: Index Day 5 in `All` scope -> sets `all` and `canonical` at 5e18..5e18.
        let r1 = rt
            .block_on(index_semantic(
                &cfg,
                &qclient,
                &sclient,
                &SemanticIndexRequest {
                    scope: SemanticIndexScope::All,
                    harness: None,
                    cwd: None,
                    since: None,
                    until: None,
                    max_spans: None,
                    rebuild: false,
                },
            ))
            .unwrap();
        assert_eq!(r1["spans_indexed"], 1);

        // Simulate a newer canonical-only filtered shard at Day 10 and an older filtered shard at Day 1.
        let store = Store::open(&cfg.state_db()).unwrap();
        let dummy_entries = |sid: &str, ts: &str| {
            vec![ShardEntry {
                span_id: sid.into(),
                trace_id: "tr-wm".into(),
                session_id: Some("sess-wm".into()),
                turn_id: Some("t1".into()),
                harness: Some("claude-code".into()),
                name: "turn:1".into(),
                tool_name: None,
                tool_category: None,
                status: 1,
                cwd: Some("/repoA".into()),
                start_unix_nano: ts.into(),
                raw_refs_key: format!("key-{sid}"),
                doc_kind: "turn".into(),
                doc: "filtered shard doc".into(),
            }]
        };
        let _ = seal_and_store_entries(
            &store,
            &verified,
            "personal",
            "qwen3-embed-0.6b",
            4,
            dummy_entries("sp-filt-1", "1000000000000000000"),
            &[0u16; 4],
        )
        .unwrap();
        let _ = seal_and_store_entries(
            &store,
            &verified,
            "personal",
            "qwen3-embed-0.6b",
            4,
            dummy_entries("sp-filt-10", "10000000000000000000"),
            &[0u16; 4],
        )
        .unwrap();
        drop(store);

        // Step 2: `semantic_compact` merges shards [1e18..10e18]; `"all"` MUST remain [5e18..5e18],
        // never widened backward to 1e18 or forward to 10e18!
        let compact_res = rt
            .block_on(semantic_compact(&cfg, &qclient, &sclient, false))
            .unwrap();
        assert_eq!(compact_res["compacted"], true);
        let store = Store::open(&cfg.state_db()).unwrap();
        let wm_all = store
            .semantic_watermark_get("personal", "qwen3-embed-0.6b", 4, "all")
            .unwrap()
            .unwrap();
        assert_eq!(
            wm_all.oldest_indexed_start_unix_nano,
            5_000_000_000_000_000_000
        );
        assert_eq!(
            wm_all.last_indexed_start_unix_nano,
            5_000_000_000_000_000_000
        );
        let wm_can = store
            .semantic_watermark_get("personal", "qwen3-embed-0.6b", 4, "canonical")
            .unwrap()
            .unwrap();
        assert_eq!(
            wm_can.oldest_indexed_start_unix_nano,
            5_000_000_000_000_000_000
        );
        assert_eq!(
            wm_can.last_indexed_start_unix_nano,
            5_000_000_000_000_000_000
        );
        drop(store);

        // Step 3: Missing ciphertext at Day 12 MUST prevent global canonical watermark from advancing!
        include_missing.store(true, std::sync::atomic::Ordering::Release);
        let r2 = rt
            .block_on(index_semantic(
                &cfg,
                &qclient,
                &sclient,
                &SemanticIndexRequest {
                    scope: SemanticIndexScope::Canonical,
                    harness: None,
                    cwd: None,
                    since: None,
                    until: None,
                    max_spans: None,
                    rebuild: false,
                },
            ))
            .unwrap();
        assert_eq!(r2["skipped_missing_raw"], 1);
        let store = Store::open(&cfg.state_db()).unwrap();
        let wm_can_after = store
            .semantic_watermark_get("personal", "qwen3-embed-0.6b", 4, "canonical")
            .unwrap()
            .unwrap();
        assert_eq!(
            wm_can_after.last_indexed_start_unix_nano,
            5_000_000_000_000_000_000
        );
    }

    #[test]
    fn row_has_hydrated_embed_field_rejects_partial_missing_raw() {
        let partial = SpanRow {
            span_id: "sp-partial".into(),
            trace_id: "tr-partial".into(),
            parent_span_id: None,
            name: "turn:1".into(),
            kind: 1,
            start_unix_nano: "1".into(),
            end_unix_nano: Some("2".into()),
            status: 1,
            session_id: Some("s1".into()),
            harness: Some("claude-code".into()),
            tool_name: None,
            tool_use_id: None,
            turn_id: Some("t1".into()),
            effective_start_unix_nano: None,
            effective_end_unix_nano: None,
            attrs_json: Some(
                json!([
                    {"key": "gently.prompt.raw_ref", "value": {"stringValue": "ref-p"}},
                    {"key": "gently.prompt", "value": {"stringValue": "hello"}},
                    {"key": "gently.assistant.raw_ref", "value": {"stringValue": "ref-a"}}
                ])
                .to_string(),
            ),
            resource_json: None,
        };
        assert!(!row_has_hydrated_embed_field(&partial));

        let complete = SpanRow {
            attrs_json: Some(
                json!([
                    {"key": "gently.prompt.raw_ref", "value": {"stringValue": "ref-p"}},
                    {"key": "gently.prompt", "value": {"stringValue": "hello"}},
                    {"key": "gently.assistant.raw_ref", "value": {"stringValue": "ref-a"}},
                    {"key": "gently.assistant", "value": {"stringValue": "world"}}
                ])
                .to_string(),
            ),
            ..partial
        };
        assert!(row_has_hydrated_embed_field(&complete));
    }

    #[test]
    fn inline_compaction_on_scope_all_preserves_wider_canonical_watermark() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("state.db")).unwrap();
        let tenant = "personal";
        let model = "qwen3-embed-0.6b";
        let dim = 4u32;

        // Canonical covers Day 1..10; All covers Day 5..10.
        store
            .semantic_watermark_set(&SemanticWatermark {
                tenant_id: tenant.into(),
                model_id: model.into(),
                dim,
                scope: "canonical".into(),
                oldest_indexed_start_unix_nano: 1_000,
                last_indexed_start_unix_nano: 10_000,
                indexed_docs: 10,
                updated_unix_nano: 100,
            })
            .unwrap();
        store
            .semantic_watermark_set(&SemanticWatermark {
                tenant_id: tenant.into(),
                model_id: model.into(),
                dim,
                scope: "all".into(),
                oldest_indexed_start_unix_nano: 5_000,
                last_indexed_start_unix_nano: 10_000,
                indexed_docs: 6,
                updated_unix_nano: 100,
            })
            .unwrap();

        // Simulate inline compaction merge logic for !rebuild && compacted_inline:
        let candidate = (5_000i64, 12_000i64);
        for scope_name in ["all", "canonical"] {
            let existing = store
                .semantic_watermark_get(tenant, model, dim, scope_name)
                .unwrap()
                .unwrap();
            let wm = SemanticWatermark {
                tenant_id: tenant.into(),
                model_id: model.into(),
                dim,
                scope: scope_name.into(),
                oldest_indexed_start_unix_nano: existing
                    .oldest_indexed_start_unix_nano
                    .min(candidate.0),
                last_indexed_start_unix_nano: existing
                    .last_indexed_start_unix_nano
                    .max(candidate.1),
                indexed_docs: 12,
                updated_unix_nano: 200,
            };
            store.semantic_watermark_set(&wm).unwrap();
        }
        let can = store
            .semantic_watermark_get(tenant, model, dim, "canonical")
            .unwrap()
            .unwrap();
        assert_eq!(can.oldest_indexed_start_unix_nano, 1_000);
        assert_eq!(can.last_indexed_start_unix_nano, 12_000);
    }
}
