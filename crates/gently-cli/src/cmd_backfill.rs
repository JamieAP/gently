//! `gently usage backfill`: record token usage already on disk.
//!
//! Live capture records usage only for sessions that fire hooks after it is
//! installed. This reads the same records the harnesses already wrote,
//! read-only, into the same `model_request` spans:
//!
//! - Claude Code transcripts under `<claude>/projects`, through the parser and
//!   crediting live capture uses (`transcript_usage::usage_op`,
//!   `cmd_hook::credit`): a response is the span of its line's `sessionId`
//!   and `message.id`, a copy into another session's transcript is marked as
//!   one, a subagent transcript names its agent (`.meta.json` its type), and
//!   a turn is stamped only from turns Gently recorded locally.
//! - Codex rollouts under `<codex>/sessions` and `<codex>/archived_sessions`
//!   (plain or zstd), one span per `token_usage_record`, keyed by response id
//!   as the `PostModelRequest` hook now is (`rollout_usage`).
//! - Antigravity transcripts under `<gemini>/<surface>/brain/<conv>/.system_generated/logs/transcript.jsonl`,
//!   one span per `PLANNER_RESPONSE` or `CHECKPOINT` step (`antigravity_usage`),
//!   with parent-conversation links, subagent names, and workspace `cwd` read
//!   best-effort from `<surface>/conversation_summaries.db`.
//!
//! Every report is marked `gently.usage.copied` and `gently.usage.backfill`
//! (`original` or `copy`): the collector records it only when nothing better
//! is stored, so live capture before or after a backfill, in any order, ends
//! as one counted response with the live attribution.
//!
//! Rows go through the outbox like a hook's, at most 32 spans and 768 KiB
//! each, in short transactions with a pause between them so concurrent hooks
//! are never starved. Each response queued is remembered (`usage_backfill`),
//! so an interrupted run resumes and a re-run queues nothing. A Claude or
//! Antigravity transcript read cleanly to its end moves its live cursor
//! forward, so live capture does not read it again.

use crate::antigravity_usage;
use crate::cmd_hook::{credit, credit_with_precision, envelope, rows, Credited};
use crate::config::Config;
use crate::rollout_usage;
use crate::transcript_usage;
use gently_core::{Resource, Span};
use gently_harness::{apply, Attrs, Parsed, RequestParent, SpanOp};
use gently_store::{Store, TranscriptCursor};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{BufRead, BufReader};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub const CLAUDE: &str = "claude-code";
pub const CODEX: &str = "codex";
pub const ANTIGRAVITY: &str = "antigravity";

/// What the owner asked for.
#[derive(Clone, Debug)]
pub struct Options {
    /// Only this harness; all when absent.
    pub harness: Option<crate::HarnessKind>,
    pub claude_dir: Option<PathBuf>,
    pub codex_home: Option<PathBuf>,
    pub gemini_dir: Option<PathBuf>,
    /// Lower-cased; a path or cwd containing any of them is excluded.
    pub exclude: Vec<String>,
    pub since: Option<u64>,
    pub until: Option<u64>,
    pub dry_run: bool,
    pub json: bool,
}

/// How a run ended, as its exit status.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// Every response found is recorded or queued (0).
    Done,
    /// Some files could not be read; the rest are queued (2).
    Partial,
    /// Nothing new to record (3).
    NothingToDo,
}

impl Outcome {
    pub fn exit_code(self) -> i32 {
        match self {
            Self::Done => 0,
            Self::Partial => 2,
            Self::NothingToDo => 3,
        }
    }
}

/// Spans per transaction, and the pause after each, so a hook waiting on the
/// store's write lock gets it within one short transaction.
const TRANSACTION_SPANS: usize = 256;
const TRANSACTION_PAUSE: Duration = Duration::from_millis(20);

pub fn run(options: Options) -> anyhow::Result<Outcome> {
    let cfg = Config::load()?;
    cfg.ensure_state_dir()?;
    let store = Store::open(&cfg.state_db())?;
    let home = dirs::home_dir().unwrap_or_default();
    let claude_dir = options.claude_dir.clone().unwrap_or_else(|| {
        std::env::var_os("CLAUDE_CONFIG_DIR").map_or_else(|| home.join(".claude"), PathBuf::from)
    });
    let codex_home = options.codex_home.clone().unwrap_or_else(|| {
        std::env::var_os("CODEX_HOME").map_or_else(|| home.join(".codex"), PathBuf::from)
    });
    let gemini_dir = options
        .gemini_dir
        .clone()
        .unwrap_or_else(|| home.join(".gemini"));
    let backfilled = store.backfilled_spans()?;
    let window = Window {
        since: options.since,
        until: options.until,
    };
    let mut progress = Progress::new();
    let mut reports = Vec::new();
    for (harness, root) in [
        (CLAUDE, &claude_dir),
        (CODEX, &codex_home),
        (ANTIGRAVITY, &gemini_dir),
    ] {
        let wanted = match (options.harness, harness) {
            (None, _) => true,
            (Some(crate::HarnessKind::Claude), CLAUDE)
            | (Some(crate::HarnessKind::Codex), CODEX)
            | (Some(crate::HarnessKind::Antigravity), ANTIGRAVITY) => true,
            (Some(_), _) => false,
        };
        if !wanted {
            continue;
        }
        let mut stats = Stats::default();
        let candidates = match harness {
            CLAUDE => read_claude(
                &store,
                root,
                &options.exclude,
                window,
                &mut stats,
                &mut progress,
            ),
            CODEX => read_codex(root, &options.exclude, window, &mut stats, &mut progress),
            _ => read_antigravity(
                &store,
                root,
                &options.exclude,
                window,
                &mut stats,
                &mut progress,
            ),
        };
        let plan = plan(&store, harness, candidates, &backfilled, &mut stats)?;
        if !options.dry_run {
            queue(&store, &cfg, &plan, &mut stats, &mut progress)?;
            if matches!(harness, CLAUDE | ANTIGRAVITY) {
                advance_cursors(&store, &stats.cursors)?;
            }
        }
        reports.push(Report::new(harness, stats, &plan));
    }
    let unreadable: usize = reports.iter().map(|r| r.files.unreadable).sum();
    let queued: usize = reports
        .iter()
        .map(|r| match options.dry_run {
            true => r.responses.to_record,
            false => r.responses.queued,
        })
        .sum();
    let outcome = match (unreadable, queued) {
        (0, 0) => Outcome::NothingToDo,
        (0, _) => Outcome::Done,
        _ => Outcome::Partial,
    };
    let summary = Summary {
        dry_run: options.dry_run,
        outcome,
        harnesses: reports,
    };
    match options.json {
        true => println!("{}", serde_json::to_string_pretty(&summary)?),
        false => print!("{}", summary.text()),
    }
    if !options.dry_run && queued > 0 {
        crate::cmd_hook::maybe_spawn_export(&cfg, false);
    }
    Ok(outcome)
}

// --- Discovery ---------------------------------------------------------------

/// A cwd containing any excluded value, case-insensitively, as typed or
/// with both in Claude's folder-name encoding (so a value copied from a
/// project folder's name also matches the cwd it came from).
fn excluded(cwd: &str, needles: &[String]) -> bool {
    let text = cwd.to_lowercase();
    let encoded = claude_encoded(cwd);
    needles
        .iter()
        .any(|needle| text.contains(needle.as_str()) || encoded.contains(&claude_encoded(needle)))
}

/// A cwd as Claude encodes it in a project folder's name: every character
/// that is not an ASCII letter or digit becomes `-` (a worktree's
/// `/.claude/worktrees/` the same way).
fn claude_encoded(value: &str) -> String {
    value
        .chars()
        .map(|c| match c.is_ascii_alphanumeric() {
            true => c.to_ascii_lowercase(),
            false => '-',
        })
        .collect()
}

/// A path to leave unopened: it contains an excluded value as typed, or as
/// Claude encodes it in folder names. The encoded form can only widen what
/// is left out.
fn excluded_path(path: &Path, needles: &[String]) -> bool {
    let text = path.to_string_lossy().to_lowercase();
    needles
        .iter()
        .any(|needle| text.contains(needle.as_str()) || text.contains(&claude_encoded(needle)))
}

/// Regular files under `root` that `wanted` accepts, in path order. A
/// directory or file whose path matches an excluded value is never opened,
/// listed or descended into. Symbolic links are not followed.
fn walk(
    root: &Path,
    needles: &[String],
    wanted: &dyn Fn(&Path) -> bool,
    stats: &mut Stats,
) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let mut entries: Vec<_> = match std::fs::read_dir(&dir) {
            Ok(entries) => entries.filter_map(Result::ok).collect(),
            Err(_) if dir == root => return found,
            Err(_) => {
                stats.files.unreadable += 1;
                continue;
            }
        };
        entries.sort_by_key(std::fs::DirEntry::file_name);
        for entry in entries.into_iter().rev() {
            let path = entry.path();
            if excluded_path(&path, needles) {
                stats.files.pruned += 1;
                continue;
            }
            match entry.file_type() {
                Ok(kind) if kind.is_dir() => pending.push(path),
                Ok(kind) if kind.is_file() && wanted(&path) => found.push(path),
                _ => {}
            }
        }
    }
    found.sort();
    found
}

/// A Claude transcript, by its place under `projects`.
#[derive(Clone, Debug, PartialEq, Eq)]
enum ClaudeFile {
    Main { session: String },
    Agent { session: String, agent: String },
}

impl ClaudeFile {
    fn session(&self) -> &str {
        match self {
            Self::Main { session } | Self::Agent { session, .. } => session,
        }
    }
}

/// `<project>/<session>.jsonl`, `<project>/<session>/subagents/agent-<id>.jsonl`
/// or `<project>/<session>/subagents/workflows/<run>/agent-<id>.jsonl`.
fn classify_claude(projects: &Path, path: &Path) -> Option<ClaudeFile> {
    let relative = path.strip_prefix(projects).ok()?;
    let parts: Vec<&str> = relative.iter().map(|p| p.to_str()).collect::<Option<_>>()?;
    let stem = |name: &str, prefix: &str| {
        name.strip_prefix(prefix)
            .and_then(|rest| rest.strip_suffix(".jsonl"))
            .filter(|id| is_id(id))
            .map(str::to_owned)
    };
    match parts[..] {
        [_, file] => Some(ClaudeFile::Main {
            session: stem(file, "")?,
        }),
        [_, session, "subagents", file] | [_, session, "subagents", "workflows", _, file]
            if is_id(session) =>
        {
            Some(ClaudeFile::Agent {
                session: session.to_owned(),
                agent: stem(file, "agent-")?,
            })
        }
        _ => None,
    }
}

pub(crate) fn is_id(text: &str) -> bool {
    (1..=128).contains(&text.len())
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
}

/// A subagent's type from the `.meta.json` beside its transcript.
pub(crate) fn agent_type(transcript: &Path) -> Option<String> {
    let meta = transcript.with_extension("meta.json");
    let file = crate::local_raw::open_regular_owned_file(&meta).ok()?;
    let mut text = Vec::new();
    std::io::Read::read_to_end(
        &mut std::io::Read::take(file, MAX_META_JSON_BYTES + 1),
        &mut text,
    )
    .ok()?;
    if text.len() as u64 > MAX_META_JSON_BYTES {
        return None;
    }
    let value: serde_json::Value = serde_json::from_slice(&text).ok()?;
    value
        .get("agentType")
        .and_then(serde_json::Value::as_str)
        .filter(|kind| (1..=64).contains(&kind.len()))
        .filter(|kind| {
            kind.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.:".contains(&b))
        })
        .map(str::to_owned)
}

// --- Reading -----------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
struct Window {
    since: Option<u64>,
    until: Option<u64>,
}

impl Window {
    fn contains(self, at: Option<u64>) -> bool {
        match at {
            Some(at) => self.since.is_none_or(|s| at >= s) && self.until.is_none_or(|u| at < u),
            None => self.since.is_none() && self.until.is_none(),
        }
    }

    /// A file last modified before `since` holds nothing in the window.
    fn may_hold(self, path: &Path) -> bool {
        let modified = std::fs::metadata(path)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX));
        match (self.since, modified) {
            (Some(since), Some(modified)) => modified >= since,
            _ => true,
        }
    }
}

/// The longest line read: a transcript or rollout line beyond it (a pasted
/// blob, a corrupt file without newlines) is skipped and counted, never held.
const MAX_LINE: usize = 16 * 1024 * 1024;
const MAX_DECOMPRESSED_BYTES_PER_FILE: u64 = 512 * 1024 * 1024;
const MAX_ZSTD_FRAMES_PER_FILE: usize = 4_096;
const MAX_RECORDS_PER_FILE: usize = 200_000;
const MAX_META_JSON_BYTES: u64 = 64 * 1024;

/// Call `each` with every complete line of a plain or zstd file and the byte
/// offset after it (in the decompressed stream). A last line without its
/// newline is still being written and is left for later. A line longer than
/// `max_line` is skipped without being held in memory; the count of those is
/// returned.
fn for_each_line(
    path: &Path,
    max_line: usize,
    each: impl FnMut(&[u8], u64) -> ControlFlow<()>,
) -> std::io::Result<usize> {
    for_each_line_bounded(
        path,
        max_line,
        MAX_DECOMPRESSED_BYTES_PER_FILE,
        MAX_ZSTD_FRAMES_PER_FILE,
        MAX_RECORDS_PER_FILE,
        each,
    )
}

fn for_each_line_bounded(
    path: &Path,
    max_line: usize,
    max_bytes: u64,
    max_frames: usize,
    max_records: usize,
    each: impl FnMut(&[u8], u64) -> ControlFlow<()>,
) -> std::io::Result<usize> {
    let file = crate::local_raw::open_regular_owned_file(path)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e.to_string()))?;
    for_each_line_file_bounded(
        file,
        path.extension().is_some_and(|ext| ext == "zst"),
        max_line,
        max_bytes,
        max_frames,
        max_records,
        each,
    )
}

fn for_each_line_file_bounded(
    mut file: std::fs::File,
    is_zst: bool,
    max_line: usize,
    max_bytes: u64,
    max_frames: usize,
    max_records: usize,
    mut each: impl FnMut(&[u8], u64) -> ControlFlow<()>,
) -> std::io::Result<usize> {
    use std::io::Seek;
    file.seek(std::io::SeekFrom::Start(0))?;
    let mut offset = 0u64;
    let mut line = Vec::new();
    let mut skipping = false;
    let mut skipped = 0;
    let mut records = 0usize;
    let mut feed = |reader: &mut dyn BufRead| -> std::io::Result<ControlFlow<()>> {
        loop {
            let buf = reader.fill_buf()?;
            if buf.is_empty() {
                return Ok(ControlFlow::Continue(()));
            }
            let (take, complete) = match buf.iter().position(|b| *b == b'\n') {
                Some(at) => (at + 1, true),
                None => (buf.len(), false),
            };
            let next_offset = offset.checked_add(take as u64).ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "decompressed stream offset overflow",
                )
            })?;
            if next_offset > max_bytes {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "transcript or rollout exceeds decompressed size limit",
                ));
            }
            skipping = skipping || line.len() + take > max_line;
            match skipping {
                true => line.clear(),
                false => line.extend_from_slice(&buf[..take]),
            }
            reader.consume(take);
            offset = next_offset;
            if !complete {
                continue;
            }
            records += 1;
            if records > max_records {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "transcript or rollout exceeds record limit",
                ));
            }
            let flow = match std::mem::replace(&mut skipping, false) {
                true => {
                    skipped += 1;
                    ControlFlow::Continue(())
                }
                false => each(&line, offset),
            };
            line.clear();
            if flow.is_break() {
                return Ok(flow);
            }
        }
    };
    if is_zst {
        let mut source = BufReader::new(file);
        let mut frames = 0usize;
        // A file may hold several frames; a line may span two.
        while !source.fill_buf()?.is_empty() {
            frames += 1;
            if frames > max_frames {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "zstd rollout exceeds maximum frame count",
                ));
            }
            let decoder = ruzstd::decoding::StreamingDecoder::new(&mut source)
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string()))?;
            if feed(&mut BufReader::new(decoder))?.is_break() {
                break;
            }
        }
    } else {
        let _ = feed(&mut BufReader::new(file))?;
    }
    Ok(skipped)
}

/// A response found on disk, credited and ready to become a span.
#[derive(Clone, Debug)]
struct Candidate {
    /// The response's own identity within its session.
    key: String,
    /// Its root session: the trace it joins.
    session: String,
    cwd: String,
    /// The session's main transcript, as live capture's resource names it.
    transcript: String,
    /// Read from its own session's records (not a copy).
    original: bool,
    /// Already read by live capture (before its transcript cursor).
    recorded_live: bool,
    /// Which copy of a response to keep, highest first: an original over a
    /// copy, a main transcript over a subagent's (a fork replays its
    /// parent's turn), then the transcript that started first (a resumed or
    /// continued agent copies its predecessor's lines), then the first read.
    preference: (bool, bool, std::cmp::Reverse<u64>),
    op: SpanOp,
}

fn read_claude(
    store: &Store,
    claude_dir: &Path,
    needles: &[String],
    window: Window,
    stats: &mut Stats,
    progress: &mut Progress,
) -> Vec<Candidate> {
    let projects = claude_dir.join("projects");
    let files = walk(
        &projects,
        needles,
        &|path| {
            path.extension().is_some_and(|ext| ext == "jsonl")
                && classify_claude(&projects, path).is_some()
        },
        stats,
    );
    // Main transcripts first: on a tie, a session's own main thread wins.
    let mut files: Vec<(PathBuf, ClaudeFile)> = files
        .into_iter()
        .filter_map(|path| classify_claude(&projects, &path).map(|kind| (path, kind)))
        .collect();
    files.sort_by_key(|(path, kind)| (matches!(kind, ClaudeFile::Agent { .. }), path.clone()));
    let total = files.len();
    let mut found = Vec::new();
    for (index, (path, kind)) in files.into_iter().enumerate() {
        progress.tick(CLAUDE, index + 1, total);
        if !window.may_hold(&path) {
            stats.files.unchanged += 1;
            continue;
        }
        match read_transcript(store, &projects, &path, &kind, needles, window, stats) {
            Ok(candidates) => {
                stats.files.read += 1;
                found.extend(candidates);
            }
            Err(_) => stats.files.unreadable += 1,
        }
    }
    found
}

/// One transcript's responses, the last line of each message winning.
fn read_transcript(
    store: &Store,
    projects: &Path,
    path: &Path,
    kind: &ClaudeFile,
    needles: &[String],
    window: Window,
    stats: &mut Stats,
) -> std::io::Result<Vec<Candidate>> {
    let path_text = path.to_string_lossy().into_owned();
    let live = store.transcript_cursor(&path_text).ok().flatten();
    let mut file = crate::local_raw::open_regular_owned_file(path)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e.to_string()))?;
    let file_id = transcript_usage::file_id(&mut file)?;
    let live_offset = match &live {
        Some(c) if c.file_id.as_deref() == Some(file_id.as_str()) => c.offset,
        _ => 0,
    };
    let (parent, agent_type) = match kind {
        ClaudeFile::Main { .. } => (RequestParent::Context, None),
        ClaudeFile::Agent { agent, .. } => (RequestParent::Agent(agent.clone()), agent_type(path)),
    };
    // message id -> (response, cwd, first line start, last line end)
    let mut messages: Vec<(String, transcript_usage::Response, String, u64, u64)> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    let mut end = 0;
    stats.oversized_lines += for_each_line_file_bounded(
        file,
        path.extension().is_some_and(|ext| ext == "zst"),
        MAX_LINE,
        MAX_DECOMPRESSED_BYTES_PER_FILE,
        MAX_ZSTD_FRAMES_PER_FILE,
        MAX_RECORDS_PER_FILE,
        |line, after| {
            let start = end;
            end = after;
            if !contains(line, b"\"usage\"") {
                return ControlFlow::Continue(());
            }
            let Ok(value) = serde_json::from_slice::<serde_json::Value>(line) else {
                return ControlFlow::Continue(());
            };
            let Some((id, response)) = transcript_usage::usage_op(&value, &parent) else {
                return ControlFlow::Continue(());
            };
            let cwd = value
                .get("cwd")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_owned();
            match index.get(&id) {
                Some(&at) => {
                    let entry = &mut messages[at];
                    (entry.1, entry.2, entry.4) = (response, cwd, after);
                }
                None => {
                    index.insert(id.clone(), messages.len());
                    messages.push((id, response, cwd, start, after));
                }
            }
            ControlFlow::Continue(())
        },
    )?;
    // Everything up to `clean` is recorded or deliberately left out by
    // nothing: live capture may continue from there.
    let mut clean = end;
    let main = projects
        .join(
            path.strip_prefix(projects)
                .ok()
                .and_then(|p| p.iter().next())
                .unwrap_or_default(),
        )
        .join(format!("{}.jsonl", kind.session()));
    let file_start = messages
        .iter()
        .filter_map(|(_, response, ..)| match &response.op {
            SpanOp::ModelRequest { at_unix_nano, .. } => *at_unix_nano,
            _ => None,
        })
        .min()
        .unwrap_or(u64::MAX);
    let mut candidates = Vec::new();
    for (key, response, cwd, first, last) in messages {
        let at = match &response.op {
            SpanOp::ModelRequest { at_unix_nano, .. } => *at_unix_nano,
            _ => None,
        };
        let drop = match (excluded(&cwd, needles), window.contains(at)) {
            (true, _) => Some(&mut stats.dropped_cwd),
            (false, false) => Some(&mut stats.dropped_window),
            (false, true) => None,
        };
        if let Some(counter) = drop {
            *counter += 1;
            clean = clean.min(first);
            continue;
        }
        let Credited { owner, op, copied } =
            credit(store, kind.session(), agent_type.as_deref(), response);
        candidates.push(Candidate {
            key,
            transcript: match copied {
                false => main.to_string_lossy().into_owned(),
                true => String::new(),
            },
            session: owner,
            cwd,
            original: !copied,
            recorded_live: last <= live_offset,
            preference: (
                !copied,
                matches!(kind, ClaudeFile::Main { .. }),
                std::cmp::Reverse(file_start),
            ),
            op,
        });
    }
    let agent = match kind {
        ClaudeFile::Main { .. } => None,
        ClaudeFile::Agent { agent, .. } => Some(agent.clone()),
    };
    // A main transcript gets a cursor; a subagent's only moves one live
    // capture already keeps, so a resumed session's turn ends do not start
    // re-checking every historical subagent transcript.
    if clean > live_offset && (agent.is_none() || live.is_some()) {
        stats.cursors.push((
            kind.session().to_owned(),
            TranscriptCursor {
                path: path_text,
                agent_id: agent,
                agent_type,
                file_id: Some(file_id),
                offset: clean,
            },
        ));
    }
    Ok(candidates)
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

fn read_codex(
    codex_home: &Path,
    needles: &[String],
    window: Window,
    stats: &mut Stats,
    progress: &mut Progress,
) -> Vec<Candidate> {
    let is_rollout = |path: &Path| {
        path.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
            n.starts_with("rollout-") && (n.ends_with(".jsonl") || n.ends_with(".jsonl.zst"))
        })
    };
    let mut files = Vec::new();
    for folder in ["sessions", "archived_sessions"] {
        let root = codex_home.join(folder);
        if !excluded_path(&root, needles) {
            files.extend(walk(&root, needles, &is_rollout, stats));
        }
    }
    let total = files.len();
    let mut found = Vec::new();
    for (index, path) in files.into_iter().enumerate() {
        progress.tick(CODEX, index + 1, total);
        if !window.may_hold(&path) {
            stats.files.unchanged += 1;
            continue;
        }
        match read_rollout(&path, needles, window, stats) {
            Ok(Some(candidates)) => {
                stats.files.read += 1;
                found.extend(candidates);
            }
            // Nothing of an excluded thread is kept or counted.
            Ok(None) => {}
            Err(_) => stats.files.unreadable += 1,
        }
    }
    found
}

/// One rollout's responses, or `None` when its thread's cwd is excluded (the
/// rest of the file is then never read).
fn read_rollout(
    path: &Path,
    needles: &[String],
    window: Window,
    stats: &mut Stats,
) -> std::io::Result<Option<Vec<Candidate>>> {
    let mut rollout = rollout_usage::Rollout::default();
    let mut excluded_thread = false;
    stats.oversized_lines += for_each_line(path, MAX_LINE, |line, _| {
        let interesting = [
            &b"\"session_meta\""[..],
            b"\"turn_context\"",
            b"\"token_usage_record\"",
            b"\"compacted\"",
        ]
        .iter()
        .any(|marker| contains(&line[..line.len().min(256)], marker));
        if !interesting {
            return ControlFlow::Continue(());
        }
        let Ok(value) = serde_json::from_slice::<serde_json::Value>(line) else {
            return ControlFlow::Continue(());
        };
        let first_thread = rollout.thread().is_none();
        rollout.push(rollout_usage::classify(&value));
        match (first_thread, rollout.thread()) {
            (true, Some(thread)) if excluded(&thread.cwd, needles) => {
                excluded_thread = true;
                ControlFlow::Break(())
            }
            _ => ControlFlow::Continue(()),
        }
    })?;
    if excluded_thread {
        return Ok(None);
    }
    let mut candidates = Vec::new();
    for response in rollout.finish() {
        match (
            excluded(&response.cwd, needles),
            window.contains(response.at_unix_nano),
        ) {
            (true, _) => stats.dropped_cwd += 1,
            (false, false) => stats.dropped_window += 1,
            (false, true) => candidates.push(Candidate {
                key: response.response_id,
                session: response.session_id,
                cwd: response.cwd,
                transcript: String::new(),
                original: response.own,
                recorded_live: false,
                preference: (response.own, true, std::cmp::Reverse(0)),
                op: response.op,
            }),
        }
    }
    Ok(Some(candidates))
}

// --- Antigravity transcripts -------------------------------------------------

#[derive(Clone, Debug, Default)]
struct AntigravitySummary {
    parent_id: Option<String>,
    agent_name: Option<String>,
    cwds: Vec<String>,
}

/// Surface directories holding `brain/<conv>/.system_generated/logs/transcript.jsonl`.
/// Accepts either `~/.gemini` (containing `antigravity-cli`, `antigravity`,
/// `antigravity-ide`) or a single surface directory directly containing `brain/`.
fn antigravity_surfaces(gemini_dir: &Path) -> Vec<PathBuf> {
    let is_real_dir =
        |p: &Path| std::fs::symlink_metadata(p).is_ok_and(|meta| meta.file_type().is_dir());
    if !is_real_dir(gemini_dir) {
        return Vec::new();
    }
    if is_real_dir(&gemini_dir.join("brain")) {
        return vec![gemini_dir.to_path_buf()];
    }
    ["antigravity-cli", "antigravity", "antigravity-ide"]
        .into_iter()
        .map(|name| gemini_dir.join(name))
        .filter(|surface| is_real_dir(surface) && is_real_dir(&surface.join("brain")))
        .collect()
}

/// `<brain>/<conv_id>/.system_generated/logs/transcript.jsonl`.
fn classify_antigravity(brain: &Path, path: &Path) -> Option<String> {
    let relative = path.strip_prefix(brain).ok()?;
    let parts: Vec<&str> = relative.iter().map(|p| p.to_str()).collect::<Option<_>>()?;
    match parts[..] {
        [conv, ".system_generated", "logs", "transcript.jsonl"] if is_id(conv) => {
            Some(conv.to_owned())
        }
        _ => None,
    }
}

/// Best-effort single-row PK lookup of `(parent_conversation_id, agent_name)`
/// for a live Antigravity subagent from `<surface>/conversation_summaries.db`.
/// Derives `<surface>` by walking up from `<surface>/brain/<conv>/.system_generated/logs/transcript.jsonl`.
pub(crate) fn lookup_antigravity_summary(
    transcript_path: &Path,
    conv_id: &str,
) -> Option<(Option<String>, Option<String>)> {
    if !is_id(conv_id) {
        return None;
    }
    // `<surface>/brain/<conv>/.system_generated/logs/transcript.jsonl` -> 5 parents up = `<surface>`
    let surface = transcript_path
        .ancestors()
        .find(|dir| dir.file_name().and_then(|n| n.to_str()) == Some("brain"))
        .and_then(Path::parent)?;
    let db_path = surface.join("conversation_summaries.db");
    if crate::local_raw::open_regular_owned_file(&db_path).is_err() {
        return None;
    }
    let flags =
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let query_one = |conn: &rusqlite::Connection| -> Option<(Option<String>, Option<String>)> {
        let _ = conn.busy_timeout(Duration::from_millis(200));
        let _ = conn.execute_batch("PRAGMA query_only = ON; PRAGMA trusted_schema = OFF;");
        let (parent_id, agent_name): (Option<String>, Option<String>) = conn
            .query_row(
                "SELECT parent_conversation_id, agent_name
                 FROM conversation_summaries WHERE conversation_id = ?1",
                [conv_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .ok()?;
        let parent_id = parent_id.filter(|id| !id.is_empty() && id != conv_id && is_id(id));
        let agent_name = agent_name.filter(|kind| {
            (1..=64).contains(&kind.len())
                && kind
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_.:".contains(&b))
        });
        Some((parent_id, agent_name))
    };
    if let Ok(conn) = rusqlite::Connection::open_with_flags(&db_path, flags) {
        if let Some(found) = query_one(&conn) {
            return Some(found);
        }
    }
    let uri = format!("file:{}?immutable=1", encode_sqlite_uri_path(&db_path));
    let uri_flags = flags | rusqlite::OpenFlags::SQLITE_OPEN_URI;
    if let Ok(conn) = rusqlite::Connection::open_with_flags(&uri, uri_flags) {
        if let Some(found) = query_one(&conn) {
            return Some(found);
        }
    }
    None
}

/// Best-effort read-only load of parent links, subagent names, and workspace
/// cwds from `<surface>/conversation_summaries.db`. Missing or unreadable DBs
/// fall back to standalone conversations with empty `cwd`.
fn load_antigravity_summaries(surface: &Path) -> HashMap<String, AntigravitySummary> {
    let db_path = surface.join("conversation_summaries.db");
    // Validate ownership and reject symlinks before SQLite touches the path.
    if crate::local_raw::open_regular_owned_file(&db_path).is_err() {
        return HashMap::new();
    }
    let flags =
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let query_summaries =
        |conn: &rusqlite::Connection| -> Option<HashMap<String, AntigravitySummary>> {
            let _ = conn.busy_timeout(Duration::from_millis(250));
            let _ = conn.execute_batch("PRAGMA query_only = ON; PRAGMA trusted_schema = OFF;");
            let mut stmt = conn
                .prepare(
                    "SELECT conversation_id, parent_conversation_id, agent_name, workspace_uris
                 FROM conversation_summaries",
                )
                .ok()?;
            let rows = stmt
                .query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, Option<String>>(2)?,
                        row.get::<_, Option<String>>(3)?,
                    ))
                })
                .ok()?;
            let mut out = HashMap::new();
            for row in rows.flatten() {
                let (conv_id, parent_id, agent_name, workspace_uris) = row;
                if !is_id(&conv_id) {
                    continue;
                }
                let parent_id = parent_id.filter(|id| !id.is_empty() && is_id(id));
                let agent_name = agent_name.filter(|kind| {
                    (1..=64).contains(&kind.len())
                        && kind
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"-_.:".contains(&b))
                });
                let cwds = workspace_uris
                    .as_deref()
                    .map(parse_workspace_uris)
                    .unwrap_or_default();
                out.insert(
                    conv_id,
                    AntigravitySummary {
                        parent_id,
                        agent_name,
                        cwds,
                    },
                );
            }
            Some(out)
        };
    if let Ok(conn) = rusqlite::Connection::open_with_flags(&db_path, flags) {
        if let Some(out) = query_summaries(&conn) {
            return out;
        }
    }
    // Fall back to immutable read-only URI when the directory is read-only and
    // SQLite cannot create a WAL `-shm` sidecar.
    let uri = format!("file:{}?immutable=1", encode_sqlite_uri_path(&db_path));
    let uri_flags = flags | rusqlite::OpenFlags::SQLITE_OPEN_URI;
    if let Ok(conn) = rusqlite::Connection::open_with_flags(&uri, uri_flags) {
        if let Some(out) = query_summaries(&conn) {
            return out;
        }
    }
    HashMap::new()
}

fn encode_sqlite_uri_path(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let mut out = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        match byte {
            b'?' => out.push_str("%3f"),
            b'#' => out.push_str("%23"),
            b'%' => out.push_str("%25"),
            _ => out.push(byte as char),
        }
    }
    out
}

fn parse_workspace_uris(raw: &str) -> Vec<String> {
    let Ok(serde_json::Value::Array(items)) = serde_json::from_str::<serde_json::Value>(raw) else {
        return Vec::new();
    };
    items
        .into_iter()
        .filter_map(|item| item.as_str().and_then(decode_file_uri))
        .collect()
}

fn decode_file_uri(uri: &str) -> Option<String> {
    let rest = uri.strip_prefix("file://")?;
    let path_part = rest.strip_prefix("localhost").unwrap_or(rest);
    if path_part.is_empty() {
        return None;
    }
    let bytes = path_part.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(h), Some(l)) = (hi, lo) {
                decoded.push(((h << 4) | l) as u8);
                i += 3;
                continue;
            }
        }
        decoded.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(decoded).ok().filter(|s| !s.is_empty())
}

/// Walk `parent_conversation_id` links up to the root session (guarded against
/// cycles), collecting workspace cwds from every node along the chain so
/// `--exclude-cwd` matches an excluded workspace at any hop.
fn resolve_antigravity_lineage(
    conv_id: &str,
    summaries: &HashMap<String, AntigravitySummary>,
) -> (String, Option<String>, Vec<String>) {
    let mut current = conv_id;
    let mut visited = HashSet::new();
    let mut cwds = Vec::new();
    visited.insert(conv_id);
    if let Some(meta) = summaries.get(current) {
        cwds.extend(meta.cwds.iter().cloned());
    }
    for _ in 0..32 {
        match summaries
            .get(current)
            .and_then(|meta| meta.parent_id.as_deref())
        {
            Some(parent) if visited.insert(parent) => {
                current = parent;
                if let Some(meta) = summaries.get(current) {
                    for cwd in &meta.cwds {
                        if !cwds.contains(cwd) {
                            cwds.push(cwd.clone());
                        }
                    }
                }
            }
            _ => break,
        }
    }
    let root = current.to_owned();
    let own_agent = summaries
        .get(conv_id)
        .and_then(|meta| meta.agent_name.clone());
    (root, own_agent, cwds)
}

struct DiscoveredAntigravity {
    brain: PathBuf,
    path: PathBuf,
    conv_id: String,
    root_id: String,
    agent_type: Option<String>,
    cwds: Vec<String>,
}

fn read_antigravity(
    store: &Store,
    gemini_dir: &Path,
    needles: &[String],
    window: Window,
    stats: &mut Stats,
    progress: &mut Progress,
) -> Vec<Candidate> {
    let surfaces = antigravity_surfaces(gemini_dir);
    let mut discovered: Vec<DiscoveredAntigravity> = Vec::new();
    for surface in surfaces {
        if excluded_path(&surface, needles) {
            stats.files.pruned += 1;
            continue;
        }
        let brain = surface.join("brain");
        if excluded_path(&brain, needles) {
            stats.files.pruned += 1;
            continue;
        }
        let summaries = load_antigravity_summaries(&surface);
        let files = walk(
            &brain,
            needles,
            &|path| classify_antigravity(&brain, path).is_some(),
            stats,
        );
        for path in files {
            let Some(conv_id) = classify_antigravity(&brain, &path) else {
                continue;
            };
            let (mut root_id, own_agent, mut cwds) =
                resolve_antigravity_lineage(&conv_id, &summaries);
            // Some Antigravity subagents leave `parent_conversation_id` blank
            // in `conversation_summaries.db` even though live hooks received
            // their `rootConversationId`. When a live cursor already recorded
            // that root session for this child transcript, reuse it so backfill
            // derives the exact same span id.
            if root_id == conv_id {
                let path_text = path.to_string_lossy();
                let live_child = store
                    .transcript_cursor(&path_text)
                    .ok()
                    .flatten()
                    .is_some_and(|c| c.agent_id.as_deref() == Some(conv_id.as_str()));
                if live_child {
                    if let Some(live_root) = store
                        .transcript_session(&path_text)
                        .ok()
                        .flatten()
                        .filter(|root| root != &conv_id)
                    {
                        root_id = live_root;
                        if let Some(meta) = summaries.get(&root_id) {
                            for cwd in &meta.cwds {
                                if !cwds.contains(cwd) {
                                    cwds.push(cwd.clone());
                                }
                            }
                        }
                    }
                }
            }
            if cwds.iter().any(|cwd| excluded(cwd, needles)) {
                stats.files.pruned += 1;
                continue;
            }
            let agent_type = (root_id != conv_id).then_some(own_agent).flatten();
            discovered.push(DiscoveredAntigravity {
                brain: brain.clone(),
                path,
                conv_id,
                root_id,
                agent_type,
                cwds,
            });
        }
    }
    // Root conversations before child subagents, then by path.
    discovered
        .sort_by(|a, b| (a.conv_id != a.root_id, &a.path).cmp(&(b.conv_id != b.root_id, &b.path)));
    let total = discovered.len();
    let mut found = Vec::new();
    for (index, item) in discovered.into_iter().enumerate() {
        progress.tick(ANTIGRAVITY, index + 1, total);
        if !window.may_hold(&item.path) {
            stats.files.unchanged += 1;
            continue;
        }
        let cwd = item.cwds.into_iter().next().unwrap_or_default();
        match read_antigravity_transcript(
            store,
            &item.brain,
            &item.path,
            &item.conv_id,
            &item.root_id,
            item.agent_type,
            &cwd,
            window,
            stats,
        ) {
            Ok(candidates) => {
                stats.files.read += 1;
                found.extend(candidates);
            }
            Err(_err) => stats.files.unreadable += 1,
        }
    }
    found
}

#[allow(clippy::too_many_arguments)]
fn read_antigravity_transcript(
    store: &Store,
    brain: &Path,
    path: &Path,
    conv_id: &str,
    root_id: &str,
    agent_type: Option<String>,
    cwd: &str,
    window: Window,
    stats: &mut Stats,
) -> std::io::Result<Vec<Candidate>> {
    let path_text = path.to_string_lossy().into_owned();
    let live = store.transcript_cursor(&path_text).ok().flatten();
    let mut file = crate::local_raw::open_regular_owned_file(path)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e.to_string()))?;
    let file_id = transcript_usage::file_id(&mut file)?;
    let live_offset = match &live {
        Some(c) if c.file_id.as_deref() == Some(file_id.as_str()) => c.offset,
        _ => 0,
    };
    let is_child = conv_id != root_id;
    let parent = if is_child {
        RequestParent::Agent(conv_id.to_owned())
    } else {
        RequestParent::Context
    };
    // step_index -> (response, first line start, last line end)
    let mut steps: Vec<(u64, transcript_usage::Response, u64, u64)> = Vec::new();
    let mut index: HashMap<u64, usize> = HashMap::new();
    let mut last_model: Option<String> = None;
    let mut end = 0u64;
    stats.oversized_lines += for_each_line_file_bounded(
        file,
        false,
        MAX_LINE,
        MAX_DECOMPRESSED_BYTES_PER_FILE,
        MAX_ZSTD_FRAMES_PER_FILE,
        MAX_RECORDS_PER_FILE,
        |line, after| {
            let start = end;
            end = after;
            if !contains(line, b"\"PLANNER_RESPONSE\"") && !contains(line, b"\"CHECKPOINT\"") {
                return ControlFlow::Continue(());
            }
            let Ok(value) = serde_json::from_slice::<serde_json::Value>(line) else {
                return ControlFlow::Continue(());
            };
            let Some((step_idx, response)) =
                antigravity_usage::usage_op(&value, conv_id, &parent, &mut last_model, None)
            else {
                return ControlFlow::Continue(());
            };
            match index.get(&step_idx) {
                Some(&at) => {
                    let entry = &mut steps[at];
                    (entry.1, entry.3) = (response, after);
                }
                None => {
                    index.insert(step_idx, steps.len());
                    steps.push((step_idx, response, start, after));
                }
            }
            ControlFlow::Continue(())
        },
    )?;

    let mut clean = end;
    let root_transcript = brain
        .join(root_id)
        .join(".system_generated")
        .join("logs")
        .join("transcript.jsonl");
    let file_start = steps
        .iter()
        .filter_map(|(_, response, ..)| match &response.op {
            SpanOp::ModelRequest { at_unix_nano, .. } => *at_unix_nano,
            _ => None,
        })
        .min()
        .unwrap_or(u64::MAX);

    let mut candidates = Vec::new();
    for (step_idx, response, first, last) in steps {
        let at = match &response.op {
            SpanOp::ModelRequest { at_unix_nano, .. } => *at_unix_nano,
            _ => None,
        };
        if !window.contains(at) {
            stats.dropped_window += 1;
            clean = clean.min(first);
            continue;
        }
        let Credited { owner, op, copied } =
            credit_with_precision(store, root_id, agent_type.as_deref(), response, true);
        candidates.push(Candidate {
            key: format!("ag:{conv_id}:{step_idx}"),
            transcript: root_transcript.to_string_lossy().into_owned(),
            session: owner,
            cwd: cwd.to_owned(),
            original: !copied,
            recorded_live: last <= live_offset,
            preference: (!copied, !is_child, std::cmp::Reverse(file_start)),
            op,
        });
    }
    let agent = is_child.then(|| conv_id.to_owned());
    if clean > live_offset && (agent.is_none() || live.is_some()) {
        stats.cursors.push((
            root_id.to_owned(),
            TranscriptCursor {
                path: path_text,
                agent_id: agent,
                agent_type,
                file_id: Some(file_id),
                offset: clean,
            },
        ));
    }
    Ok(candidates)
}

// --- Planning ----------------------------------------------------------------

/// One resource's spans to queue.
struct Group {
    resource: Resource,
    spans: Vec<Span>,
}

/// What a run records: the spans to queue per resource, and every response
/// found with its normalised counts, for the report.
struct Plan {
    groups: Vec<Group>,
    found: Vec<Found>,
}

struct Found {
    session: String,
    /// The response's own identity, as the collector counts it
    /// (`usage_counted`): the same response under two span ids is one.
    call_key: String,
    span_id: String,
    recorded: bool,
    tokens: Tokens,
}

/// Choose one candidate per response (by `Candidate::preference`), mark it as a backfill, and build its span exactly as live
/// capture would. A response already queued by live capture or an earlier
/// backfill is counted, not queued again.
fn plan(
    store: &Store,
    harness: &'static str,
    candidates: Vec<Candidate>,
    backfilled: &HashSet<String>,
    stats: &mut Stats,
) -> anyhow::Result<Plan> {
    let mut best: HashMap<(String, String), Candidate> = HashMap::new();
    let mut order = Vec::new();
    for candidate in candidates {
        let id = (candidate.session.clone(), candidate.key.clone());
        match best.get(&id) {
            Some(kept) if kept.preference >= candidate.preference => stats.duplicates += 1,
            Some(_) => {
                stats.duplicates += 1;
                best.insert(id, candidate);
            }
            None => {
                order.push(id.clone());
                best.insert(id, candidate);
            }
        }
    }
    // One group per resource, in first-seen order.
    let mut grouped: BTreeMap<(String, String, String), Vec<Candidate>> = BTreeMap::new();
    for id in order {
        let mut candidate = best.remove(&id).expect("chosen candidate");
        mark(&mut candidate);
        grouped
            .entry((
                candidate.session.clone(),
                candidate.cwd.clone(),
                candidate.transcript.clone(),
            ))
            .or_default()
            .push(candidate);
    }
    let now = now_nanos();
    let mut plan = Plan {
        groups: Vec::new(),
        found: Vec::new(),
    };
    for ((session, cwd, transcript), candidates) in grouped {
        let recorded: Vec<(bool, String)> = candidates
            .iter()
            .map(|c| (c.recorded_live, c.key.clone()))
            .collect();
        let parsed = Parsed {
            event_name: String::new(),
            session_id: session.clone(),
            cwd: cwd.clone(),
            transcript_path: None,
            turn_id: None,
            agent_id: None,
            ops: candidates.into_iter().map(|c| c.op).collect(),
        };
        let spans = apply(store, &parsed, now)?;
        anyhow::ensure!(spans.len() == recorded.len(), "one span per usage record");
        let mut queued = Vec::new();
        for (span, (live, call_key)) in spans.into_iter().zip(recorded) {
            let span_id = span.span_id.to_hex();
            let recorded = live || backfilled.contains(&span_id);
            plan.found.push(Found {
                session: session.clone(),
                call_key,
                span_id,
                recorded,
                tokens: Tokens::of(harness, &span.attributes),
            });
            if !recorded {
                queued.push(span);
            }
        }
        if !queued.is_empty() {
            plan.groups.push(Group {
                resource: resource(&session, harness, &cwd, &transcript),
                spans: queued,
            });
        }
    }
    Ok(plan)
}

/// Every backfilled report says so, and is a copy to any collector that does
/// not rank reports: it is recorded only when nothing is stored.
fn mark(candidate: &mut Candidate) {
    let attrs = candidate.op.observation_attrs_mut();
    if !attrs
        .iter()
        .any(|(k, v)| k == "gently.usage.copied" && v == "true")
    {
        attrs.push(("gently.usage.copied".into(), "true".into()));
    }
    let kind = match candidate.original {
        true => "original",
        false => "copy",
    };
    attrs.push(("gently.usage.backfill".into(), kind.into()));
}

/// The resource live capture gives the session's spans, without the pane of
/// whatever terminal runs the backfill.
fn resource(session: &str, harness: &str, cwd: &str, transcript: &str) -> Resource {
    let mut resource = Resource::new(session, harness, cwd).with_transcript_path(transcript);
    resource.tmux_pane.clear();
    resource
}

// --- Queueing ----------------------------------------------------------------

/// Queue every planned span in short transactions, each remembering the
/// responses it queued, so an interrupted run resumes where it stopped.
fn queue(
    store: &Store,
    cfg: &Config,
    plan: &Plan,
    stats: &mut Stats,
    progress: &mut Progress,
) -> anyhow::Result<()> {
    let total: usize = plan.groups.iter().map(|g| g.spans.len()).sum();
    for group in &plan.groups {
        for chunk in group.spans.chunks(TRANSACTION_SPANS) {
            // Serialise before taking the write lock.
            let rows = rows(vec![chunk.to_vec()], |spans| {
                envelope(cfg, &group.resource, spans)
            })?;
            let ids: Vec<String> = chunk.iter().map(|s| s.span_id.to_hex()).collect();
            let now = now_nanos();
            store.transaction::<_, anyhow::Error>(|store| {
                for row in &rows {
                    store.outbox_enqueue(row)?;
                }
                store.record_backfilled(&ids, now)?;
                Ok(())
            })?;
            stats.queued += chunk.len();
            stats.rows += rows.len();
            progress.queued(stats.queued, total);
            std::thread::sleep(TRANSACTION_PAUSE);
        }
    }
    Ok(())
}

fn advance_cursors(store: &Store, cursors: &[(String, TranscriptCursor)]) -> anyhow::Result<()> {
    let now = now_nanos();
    for chunk in cursors.chunks(TRANSACTION_SPANS) {
        store.transaction::<_, anyhow::Error>(|store| {
            for (session, cursor) in chunk {
                store.advance_transcript_cursor(session, cursor, now)?;
            }
            Ok(())
        })?;
        std::thread::sleep(TRANSACTION_PAUSE);
    }
    Ok(())
}

// --- Reporting ---------------------------------------------------------------

#[derive(Default)]
struct Stats {
    files: Files,
    dropped_cwd: usize,
    dropped_window: usize,
    duplicates: usize,
    /// Lines longer than `MAX_LINE`, skipped unread.
    oversized_lines: usize,
    queued: usize,
    rows: usize,
    cursors: Vec<(String, TranscriptCursor)>,
}

#[derive(Clone, Copy, Debug, Default, Serialize)]
struct Files {
    read: usize,
    /// Not modified since --since.
    unchanged: usize,
    /// Directories and files skipped unopened by --exclude-cwd.
    pruned: usize,
    unreadable: usize,
}

/// Token counts in the collector's normalised shape (`usage_projection`):
/// input is uncached input, output includes reasoning.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Tokens {
    pub input: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub cache_write_5m: u64,
    pub cache_write_1h: u64,
    pub output: u64,
    pub reasoning: u64,
}

impl Tokens {
    fn of(harness: &str, attrs: &Attrs) -> Self {
        let n = |key: &str| {
            attrs
                .iter()
                .find(|(k, _)| k == &format!("gently.usage.{key}"))
                .and_then(|(_, v)| v.parse::<u64>().ok())
                .unwrap_or(0)
        };
        match harness {
            CLAUDE | ANTIGRAVITY => Self {
                input: n("input_tokens"),
                cache_read: n("cache_read_input_tokens"),
                cache_write: n("cache_creation_input_tokens"),
                cache_write_5m: n("cache_creation_5m_input_tokens"),
                cache_write_1h: n("cache_creation_1h_input_tokens"),
                output: n("output_tokens"),
                reasoning: n("thinking_tokens"),
            },
            _ => Self {
                input: n("input_tokens")
                    .saturating_sub(n("cached_input_tokens"))
                    .saturating_sub(n("cache_write_input_tokens")),
                cache_read: n("cached_input_tokens"),
                cache_write: n("cache_write_input_tokens"),
                cache_write_5m: 0,
                cache_write_1h: 0,
                output: n("output_tokens"),
                reasoning: n("reasoning_output_tokens"),
            },
        }
    }

    fn add(&mut self, other: Self) {
        self.input = self.input.saturating_add(other.input);
        self.cache_read = self.cache_read.saturating_add(other.cache_read);
        self.cache_write = self.cache_write.saturating_add(other.cache_write);
        self.cache_write_5m = self.cache_write_5m.saturating_add(other.cache_write_5m);
        self.cache_write_1h = self.cache_write_1h.saturating_add(other.cache_write_1h);
        self.output = self.output.saturating_add(other.output);
        self.reasoning = self.reasoning.saturating_add(other.reasoning);
    }
}

#[derive(Serialize)]
struct Summary {
    dry_run: bool,
    outcome: Outcome,
    harnesses: Vec<Report>,
}

#[derive(Serialize)]
struct Report {
    harness: &'static str,
    files: Files,
    sessions: usize,
    responses: Responses,
    tokens: Tokens,
    /// Per session: ids and counts only.
    by_session: Vec<SessionReport>,
}

#[derive(Serialize)]
struct Responses {
    /// Distinct responses (call keys).
    found: usize,
    /// Spans: a response whose copies name different sessions is one span
    /// per session, counted once by the collector.
    spans: usize,
    already_recorded: usize,
    to_record: usize,
    queued: usize,
    outbox_rows: usize,
    duplicate_copies: usize,
    dropped_by_exclude_cwd: usize,
    outside_window: usize,
    oversized_lines_skipped: usize,
}

#[derive(Serialize)]
struct SessionReport {
    session_id: String,
    responses: usize,
    already_recorded: usize,
    tokens: Tokens,
}

impl Report {
    fn new(harness: &'static str, stats: Stats, plan: &Plan) -> Self {
        // Count responses as the collector does: one per call key, credited
        // to the lowest span id's session.
        let mut counted: BTreeMap<&str, &Found> = BTreeMap::new();
        for found in &plan.found {
            match counted.get(found.call_key.as_str()) {
                Some(kept) if kept.span_id <= found.span_id => {}
                _ => {
                    counted.insert(&found.call_key, found);
                }
            }
        }
        let mut sessions: BTreeMap<&str, SessionReport> = BTreeMap::new();
        let mut tokens = Tokens::default();
        let mut recorded = 0;
        for found in counted.values() {
            let row = sessions
                .entry(&found.session)
                .or_insert_with(|| SessionReport {
                    session_id: found.session.clone(),
                    responses: 0,
                    already_recorded: 0,
                    tokens: Tokens::default(),
                });
            row.responses += 1;
            row.already_recorded += usize::from(found.recorded);
            row.tokens.add(found.tokens);
            tokens.add(found.tokens);
            recorded += usize::from(found.recorded);
        }
        Self {
            harness,
            files: stats.files,
            sessions: sessions.len(),
            responses: Responses {
                found: counted.len(),
                spans: plan.found.len(),
                already_recorded: recorded,
                to_record: counted.len() - recorded,
                queued: stats.queued,
                outbox_rows: stats.rows,
                duplicate_copies: stats.duplicates,
                dropped_by_exclude_cwd: stats.dropped_cwd,
                outside_window: stats.dropped_window,
                oversized_lines_skipped: stats.oversized_lines,
            },
            tokens,
            by_session: sessions.into_values().collect(),
        }
    }
}

impl Summary {
    fn text(&self) -> String {
        let mut out = String::new();
        let verb = match self.dry_run {
            true => "would record",
            false => "queued",
        };
        if self.dry_run {
            out.push_str("Dry run: nothing was written.\n");
        }
        for r in &self.harnesses {
            let f = r.files;
            let n = &r.responses;
            let t = r.tokens;
            out.push_str(&format!(
                "{}: {} files read, {} not modified since --since, {} skipped unopened, \
                 {} unreadable; {} sessions\n\
                 \x20 responses {} ({} spans): {} already recorded, {} {verb}\n\
                 \x20 left out: {} by --exclude-cwd, {} outside --since/--until; {} duplicate copies; {} oversized lines skipped\n\
                 \x20 tokens: input {}, cache read {}, cache write {} (5m {}, 1h {}), output {} (reasoning {})\n",
                r.harness,
                f.read,
                f.unchanged,
                f.pruned,
                f.unreadable,
                r.sessions,
                n.found,
                n.spans,
                n.already_recorded,
                match self.dry_run {
                    true => n.to_record,
                    false => n.queued,
                },
                n.dropped_by_exclude_cwd,
                n.outside_window,
                n.duplicate_copies,
                n.oversized_lines_skipped,
                t.input,
                t.cache_read,
                t.cache_write,
                t.cache_write_5m,
                t.cache_write_1h,
                t.output,
                t.reasoning,
            ));
        }
        out.push_str(match self.outcome {
            Outcome::Done if self.dry_run => "Run without --dry-run to record them.\n",
            Outcome::Done => "Done: the exporter sends the queued rows; `gently status` shows the backlog.\n",
            Outcome::Partial => "Partial: some files could not be read; the rest are recorded. Run again to retry.\n",
            Outcome::NothingToDo => "Nothing to do: every response found is already recorded.\n",
        });
        out
    }
}

/// Progress on stderr, at most once a second.
struct Progress {
    last: Instant,
}

impl Progress {
    fn new() -> Self {
        Self {
            last: Instant::now(),
        }
    }

    fn due(&mut self) -> bool {
        let due = self.last.elapsed() >= Duration::from_secs(1);
        if due {
            self.last = Instant::now();
        }
        due
    }

    fn tick(&mut self, harness: &str, done: usize, total: usize) {
        if self.due() {
            eprintln!("gently usage backfill: {harness}: read {done}/{total} files");
        }
    }

    fn queued(&mut self, done: usize, total: usize) {
        if self.due() {
            eprintln!("gently usage backfill: queued {done}/{total} responses");
        }
    }
}

fn now_nanos() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0)
}

/// `YYYY-MM-DD` (UTC midnight) or `YYYY-MM-DDTHH:MM:SS[.fraction]Z`.
pub fn parse_moment(text: &str) -> Result<u64, String> {
    let full = match text.len() {
        10 => format!("{text}T00:00:00Z"),
        _ => text.to_owned(),
    };
    transcript_usage::parse_utc_timestamp(&full)
        .ok_or_else(|| format!("{text:?} is not YYYY-MM-DD or YYYY-MM-DDTHH:MM:SSZ (UTC)"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_transcripts_are_classified_by_their_place() {
        let projects = Path::new("/p");
        let class = |rel: &str| classify_claude(projects, &projects.join(rel));
        assert_eq!(
            class("-w/s1.jsonl"),
            Some(ClaudeFile::Main {
                session: "s1".into()
            })
        );
        assert_eq!(
            class("-w/s1/subagents/agent-a1.jsonl"),
            Some(ClaudeFile::Agent {
                session: "s1".into(),
                agent: "a1".into()
            })
        );
        assert_eq!(
            class("-w/s1/subagents/workflows/wf_1/agent-a2.jsonl"),
            Some(ClaudeFile::Agent {
                session: "s1".into(),
                agent: "a2".into()
            })
        );
        for other in [
            "s1.jsonl",
            "-w/s1/subagents/workflows/wf_1/journal.jsonl",
            "-w/s1/subagents/agent-a1.meta.json",
            "-w/s1/other/agent-a1.jsonl",
            "-w/s 1.jsonl",
        ] {
            assert_eq!(class(other), None, "{other}");
        }
    }

    #[test]
    fn exclusion_is_case_insensitive_on_any_part_of_the_text() {
        let needles = vec!["client-x".to_string()];
        assert!(excluded("/Users/u/dev/Client-X/app", &needles));
        assert!(excluded("/p/-Users-u-dev-CLIENT-X/s.jsonl", &needles));
        assert!(excluded(
            "/Users/u/dev/client/x",
            &["-client-x".to_string()]
        ));
        assert!(!excluded("/Users/u/dev/client", &needles));
        assert!(!excluded("/anything", &[]));
        let full = vec!["/users/u/dev/client.co".to_string()];
        assert!(excluded_path(
            Path::new("/p/-Users-u-dev-Client-Co/s.jsonl"),
            &full
        ));
        assert!(excluded_path(
            Path::new("/p/-Users-u-dev-Client-Co--claude-worktrees-a/s/subagents/agent-1.jsonl"),
            &full
        ));
        assert!(!excluded_path(
            Path::new("/p/-Users-u-dev-client/s.jsonl"),
            &full
        ));
    }

    #[test]
    fn the_window_is_half_open_and_timeless_lines_only_pass_an_open_window() {
        let window = Window {
            since: Some(10),
            until: Some(20),
        };
        assert!(window.contains(Some(10)));
        assert!(!window.contains(Some(20)));
        assert!(!window.contains(Some(9)));
        assert!(!window.contains(None));
        let open = Window {
            since: None,
            until: None,
        };
        assert!(open.contains(None));
    }

    #[test]
    fn moments_are_dates_or_utc_times() {
        assert_eq!(parse_moment("1970-01-02"), Ok(86_400_000_000_000));
        assert_eq!(parse_moment("1970-01-01T00:00:01.5Z"), Ok(1_500_000_000));
        assert!(parse_moment("yesterday").is_err());
    }

    #[test]
    fn codex_tokens_normalise_to_uncached_input() {
        let attrs: Attrs = [
            ("gently.usage.input_tokens", "1200"),
            ("gently.usage.cached_input_tokens", "1000"),
            ("gently.usage.cache_write_input_tokens", "50"),
            ("gently.usage.output_tokens", "80"),
            ("gently.usage.reasoning_output_tokens", "30"),
        ]
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .to_vec();
        assert_eq!(
            Tokens::of(CODEX, &attrs),
            Tokens {
                input: 150,
                cache_read: 1000,
                cache_write: 50,
                cache_write_5m: 0,
                cache_write_1h: 0,
                output: 80,
                reasoning: 30
            }
        );
    }

    #[test]
    fn an_oversized_line_is_skipped_counted_and_never_held() {
        let dir = tempfile::tempdir().unwrap();
        let mut text = b"{\"a\":1}\n".to_vec();
        text.extend(vec![b'x'; 1000]);
        text.extend(b"\n{\"b\":2}\n");
        let compressed = dir.path().join("r.jsonl.zst");
        std::fs::write(
            &compressed,
            ruzstd::encoding::compress_to_vec(
                &text[..],
                ruzstd::encoding::CompressionLevel::Fastest,
            ),
        )
        .unwrap();
        let mut lines = Vec::new();
        let skipped = for_each_line(&compressed, 64, |line, offset| {
            lines.push((line.len(), offset));
            ControlFlow::Continue(())
        })
        .unwrap();
        assert_eq!(skipped, 1);
        assert_eq!(lines, [(8, 8), (8, 1017)]);
    }

    #[test]
    fn zstd_and_plain_files_yield_the_same_complete_lines() {
        let dir = tempfile::tempdir().unwrap();
        // A zstd file of two frames, the second line split across them, and
        // an unterminated last line that is still being written.
        let plain = dir.path().join("r.jsonl");
        std::fs::write(&plain, "{\"a\":1}\n{\"b\":2}\n{\"c\":").unwrap();
        let compressed = dir.path().join("r.jsonl.zst");
        let mut bytes = ruzstd::encoding::compress_to_vec(
            &b"{\"a\":1}\n{\"b\""[..],
            ruzstd::encoding::CompressionLevel::Fastest,
        );
        bytes.extend(ruzstd::encoding::compress_to_vec(
            &b":2}\n{\"c\":"[..],
            ruzstd::encoding::CompressionLevel::Fastest,
        ));
        std::fs::write(&compressed, bytes).unwrap();
        for path in [plain, compressed] {
            let mut lines = Vec::new();
            for_each_line(&path, MAX_LINE, |line, offset| {
                lines.push((String::from_utf8_lossy(line).into_owned(), offset));
                ControlFlow::Continue(())
            })
            .unwrap();
            assert_eq!(
                lines,
                [
                    ("{\"a\":1}\n".to_string(), 8),
                    ("{\"b\":2}\n".to_string(), 16)
                ],
                "{path:?}"
            );
        }
    }

    #[test]
    fn antigravity_transcripts_and_summaries_classify_and_decode() {
        let brain = Path::new("/g/antigravity-cli/brain");
        assert_eq!(
            classify_antigravity(
                brain,
                &brain.join("conv-1/.system_generated/logs/transcript.jsonl")
            ),
            Some("conv-1".into())
        );
        for other in [
            "conv-1/.system_generated/logs/transcript_full.jsonl",
            "conv-1/transcript.jsonl",
            "bad id/.system_generated/logs/transcript.jsonl",
        ] {
            assert_eq!(
                classify_antigravity(brain, &brain.join(other)),
                None,
                "{other}"
            );
        }
        assert_eq!(
            parse_workspace_uris(r#"["file:///Users/u/dev/my%20repo"]"#),
            vec!["/Users/u/dev/my repo".to_string()]
        );

        let mut summaries = HashMap::new();
        summaries.insert(
            "root".into(),
            AntigravitySummary {
                parent_id: None,
                agent_name: None,
                cwds: vec!["/w/root".into()],
            },
        );
        summaries.insert(
            "child".into(),
            AntigravitySummary {
                parent_id: Some("root".into()),
                agent_name: Some("research".into()),
                cwds: vec!["/w/mid".into()],
            },
        );
        summaries.insert(
            "grandchild".into(),
            AntigravitySummary {
                parent_id: Some("child".into()),
                agent_name: Some("self".into()),
                cwds: vec!["/w/grand".into()],
            },
        );
        assert_eq!(
            resolve_antigravity_lineage("grandchild", &summaries),
            (
                "root".into(),
                Some("self".into()),
                vec!["/w/grand".into(), "/w/mid".into(), "/w/root".into()]
            )
        );
        assert_eq!(
            resolve_antigravity_lineage("root", &summaries),
            ("root".into(), None, vec!["/w/root".into()])
        );
    }

    #[test]
    fn antigravity_tokens_keep_uncached_input_and_cache_read() {
        let attrs: Attrs = [
            ("gently.usage.input_tokens", "2500"),
            ("gently.usage.cache_read_input_tokens", "12500"),
            ("gently.usage.output_tokens", "400"),
        ]
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .to_vec();
        assert_eq!(
            Tokens::of(ANTIGRAVITY, &attrs),
            Tokens {
                input: 2500,
                cache_read: 12500,
                cache_write: 0,
                cache_write_5m: 0,
                cache_write_1h: 0,
                output: 400,
                reasoning: 0,
            }
        );
    }

    #[test]
    fn meta_json_and_decompressed_stream_caps_are_enforced() {
        let dir = tempfile::tempdir().unwrap();
        let transcript = dir.path().join("agent-1.jsonl");
        let meta = dir.path().join("agent-1.meta.json");
        std::fs::write(&transcript, b"").unwrap();
        std::fs::write(&meta, vec![b'a'; (MAX_META_JSON_BYTES as usize) + 1]).unwrap();
        assert!(agent_type(&transcript).is_none());

        #[cfg(unix)]
        {
            std::fs::remove_file(&meta).unwrap();
            let target = dir.path().join("target.json");
            std::fs::write(&target, br#"{"agentType":"Explore"}"#).unwrap();
            std::os::unix::fs::symlink(&target, &meta).unwrap();
            assert!(agent_type(&transcript).is_none());
        }

        let big = dir.path().join("big.jsonl");
        std::fs::write(&big, "{\"a\":1}\n{\"b\":2}\n").unwrap();
        assert!(for_each_line_bounded(
            &big,
            MAX_LINE,
            10,
            10,
            10,
            |_, _| ControlFlow::Continue(())
        )
        .is_err());
        assert!(
            for_each_line_bounded(
                &big,
                MAX_LINE,
                1024,
                10,
                1,
                |_, _| ControlFlow::Continue(())
            )
            .is_err()
        );
    }
}
