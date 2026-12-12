//! Harness adapters: translate a coding harness's raw hook payloads into
//! harness-agnostic [`SpanOp`]s, then [`apply`](apply::apply) those ops against
//! the local [`Store`](gently_store::Store) to produce completed spans.
//!
//! The split keeps parsing pure and trivially testable (raw JSON in, ops out)
//! while all stateful concerns - turn counters, parent resolution, deterministic
//! id derivation, timestamps - live in one applier. Adding Codex or Cursor means
//! a new [`Harness`] impl and nothing else.

mod antigravity;
mod apply;
mod claude;
mod codex;
mod hooks;

pub use antigravity::Antigravity;
pub use apply::apply;
pub use claude::ClaudeCode;
pub use codex::Codex;

use gently_core::Status;

#[derive(Debug, thiserror::Error)]
pub enum HarnessError {
    #[error("missing required field: {0}")]
    MissingField(&'static str),
    #[error("invalid payload: {0}")]
    Invalid(String),
}

/// Maps a harness's raw hook payload into span operations.
///
/// Implementations are pure: given one stdin event they return the session
/// context plus zero or more [`SpanOp`]s, without touching any store or clock.
pub trait Harness {
    /// Stable harness identifier, recorded as a resource attribute.
    fn name(&self) -> &'static str;
    /// Parse one raw hook event into its session context and span operations.
    fn parse(&self, raw: &serde_json::Value) -> Result<Parsed, HarnessError>;
}

/// The session context plus operations extracted from one hook event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Parsed {
    /// Harness-reported hook event name (e.g. `PreToolUse`, `Stop`), normalized
    /// across snake_case (`hook_event_name`) and camelCase (`hookEventName`) schemas.
    pub event_name: String,
    pub session_id: String,
    pub cwd: String,
    /// The harness-reported transcript path, when the payload carries one
    /// (Claude's `transcript_path`). `None` for harnesses/events that omit it.
    pub transcript_path: Option<String>,
    /// The harness-reported turn id, when the payload carries one (Codex's
    /// `turn_id`). Drives turn-span identity in `apply` so out-of-order turn
    /// lifecycle events resolve the correct turn. Claude's `prompt_id` supplies
    /// the same lifecycle identity. Missing IDs use the monotonic counter.
    pub turn_id: Option<String>,
    /// Current execution subagent, distinct from a lifecycle event subject.
    /// Keeps child turn/tool state separate while sharing the parent trace.
    pub agent_id: Option<String>,
    pub ops: Vec<SpanOp>,
}

/// One harness-agnostic span operation. `Open*` variants record a start;
/// `Close*` variants pair with a prior open (by tool_use_id / agent_id / the
/// current turn) and emit a completed span; `Mark` emits an instant span.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SpanOp {
    OpenSession {
        attrs: Attrs,
    },
    CloseSession {
        status: Status,
        attrs: Attrs,
    },
    OpenTurn {
        attrs: Attrs,
    },
    CloseTurn {
        status: Status,
        attrs: Attrs,
    },
    OpenTool {
        tool_use_id: Option<String>,
        tool_name: String,
        attrs: Attrs,
    },
    CloseTool {
        tool_use_id: Option<String>,
        tool_name: String,
        status: Status,
        duration_ms: Option<u64>,
        attrs: Attrs,
    },
    OpenAgent {
        agent_id: String,
        parent_tool_use_id: Option<String>,
        attrs: Attrs,
    },
    CloseAgent {
        agent_id: String,
        status: Status,
        attrs: Attrs,
    },
    /// Update an agent span's end timestamp and status from a child turn stop
    /// (Antigravity has no separate `SubagentStop` hook). Keeps the open
    /// record so resumed follow-up turns in the same child conversation
    /// preserve the original start time.
    TouchAgent {
        agent_id: String,
        status: Status,
        attrs: Attrs,
    },
    /// An instant (zero-duration) span for an unmodeled or point-in-time event.
    Mark {
        name: String,
        attrs: Attrs,
    },
    /// A session or execution-agent observer that does not imply a turn.
    MarkContext {
        name: String,
        attrs: Attrs,
    },
    /// One model API response and its token usage. `key` identifies the
    /// response within the execution scope, so repeated reports merge;
    /// `at_unix_nano` is the harness's own time for it when known.
    ModelRequest {
        key: String,
        identity: RequestIdentity,
        at_unix_nano: Option<u64>,
        parent: RequestParent,
        status: Status,
        attrs: Attrs,
    },
    /// Close tool invocations that are still open although the harness has
    /// already answered them, or ended their turn, agent or session, without a
    /// result hook. Invocations that already closed are untouched. `attrs`
    /// name the settling event; each settled span keeps its own turn stamp.
    SettleTools {
        pending: Pending,
        outcome: Settlement,
        attrs: Attrs,
    },
}

/// What a [`SpanOp::ModelRequest`] key is unique within.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RequestIdentity {
    /// Unique within the executing scope (Codex request id and attempt).
    Scope,
    /// A provider response id, unique within the root session that produced
    /// it, however many transcripts repeat it (Claude `message.id`).
    Response,
}

/// Where a [`SpanOp::ModelRequest`] attaches.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RequestParent {
    /// The current turn of the executing scope, which it joins.
    Turn,
    /// The session root or executing subagent, outside any turn.
    Context,
    /// This subagent of the root session, outside any turn: a lifecycle event
    /// names the child it reports on rather than executing inside it.
    Agent(String),
}

/// Which open tool invocations a [`SpanOp::SettleTools`] selects.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Pending {
    /// These invocation ids in the executing scope.
    Ids(Vec<String>),
    /// Every invocation in the executing scope's current turn.
    Turn,
    /// Every invocation in this subagent's own scope.
    Agent(String),
    /// Every invocation in the root session and all of its subagents.
    Session,
}

/// What the harness told us about invocations that never reported a result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Settlement {
    /// The harness refused the call through its permission system.
    PermissionDenied,
    /// The harness answered the call in a batch without running it: a
    /// rejected prompt, a deny rule or a blocking hook.
    NotExecuted,
    /// The enclosing turn, agent or session ended with no result. Inferred,
    /// so a result that arrives later supersedes it.
    NoResult,
    /// The enclosing turn was interrupted. Cancellation is not a failure.
    Interrupted,
}

impl Settlement {
    /// The status and attributes a settled invocation closes with.
    pub fn close(self) -> (Status, Attrs) {
        let error = |kind: &str| {
            (
                Status::Error(None),
                vec![("gently.error_type".to_string(), kind.to_string())],
            )
        };
        match self {
            Self::PermissionDenied => error("permission_denied"),
            Self::NotExecuted => error("not_executed"),
            Self::NoResult => error("no_result"),
            Self::Interrupted => (
                Status::Unset,
                vec![("gently.interrupted".to_string(), "true".to_string())],
            ),
        }
    }

    /// Definite outcomes consume the open record. Inferred ones leave it, so
    /// a late result still closes the span with its true start and parent.
    pub fn is_final(self) -> bool {
        matches!(self, Self::PermissionDenied | Self::NotExecuted)
    }
}

impl SpanOp {
    /// Parsed event metadata, before mutable lifecycle aggregation.
    pub fn observation_attrs(&self) -> &Attrs {
        match self {
            Self::OpenSession { attrs }
            | Self::CloseSession { attrs, .. }
            | Self::OpenTurn { attrs }
            | Self::CloseTurn { attrs, .. }
            | Self::OpenTool { attrs, .. }
            | Self::CloseTool { attrs, .. }
            | Self::OpenAgent { attrs, .. }
            | Self::CloseAgent { attrs, .. }
            | Self::TouchAgent { attrs, .. }
            | Self::Mark { attrs, .. }
            | Self::MarkContext { attrs, .. }
            | Self::ModelRequest { attrs, .. }
            | Self::SettleTools { attrs, .. } => attrs,
        }
    }

    /// Mutable access to the same parsed metadata.
    pub fn observation_attrs_mut(&mut self) -> &mut Attrs {
        match self {
            Self::OpenSession { attrs }
            | Self::CloseSession { attrs, .. }
            | Self::OpenTurn { attrs }
            | Self::CloseTurn { attrs, .. }
            | Self::OpenTool { attrs, .. }
            | Self::CloseTool { attrs, .. }
            | Self::OpenAgent { attrs, .. }
            | Self::CloseAgent { attrs, .. }
            | Self::TouchAgent { attrs, .. }
            | Self::Mark { attrs, .. }
            | Self::MarkContext { attrs, .. }
            | Self::ModelRequest { attrs, .. }
            | Self::SettleTools { attrs, .. } => attrs,
        }
    }

    /// Whether spans produced by this op are members of the current turn.
    /// Session lifecycle and context observers are not, and settled tools
    /// keep the turn they were opened in.
    pub fn belongs_to_turn(&self) -> bool {
        !matches!(
            self,
            Self::OpenSession { .. }
                | Self::CloseSession { .. }
                | Self::TouchAgent { .. }
                | Self::MarkContext { .. }
                | Self::SettleTools { .. }
                | Self::ModelRequest {
                    parent: RequestParent::Context | RequestParent::Agent(_),
                    ..
                }
        )
    }
}

/// String-valued span attributes, kept as ordered pairs for stable encoding.
pub type Attrs = Vec<(String, String)>;
