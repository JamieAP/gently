//! Apply parsed [`SpanOp`]s against the local store, producing completed spans.
//!
//! This is the only stateful part of the harness layer. It owns turn-counter
//! resolution, parent linking, deterministic id derivation, and timestamps, so
//! the per-harness parsers stay pure. Every emitted [`Span`] is self-contained:
//! it carries its own deterministic `parent_span_id` whether or not the parent
//! span was ever opened, so a trace renders even if `SessionStart`/`UserPromptSubmit`
//! never fired or the local state was wiped.

use crate::{Attrs, Parsed, Pending, RequestIdentity, RequestParent, Settlement, SpanOp};
use gently_core::{Span, SpanId, SpanKind, Status, TraceId};
use gently_store::{OpenSpan, OpenTools, Store};

/// Apply one event's operations. Opens are persisted; closes/marks return the
/// completed spans the caller should encode and enqueue. `now_nanos` is the
/// wall-clock at hook time (passed in to keep this testable).
pub fn apply(
    store: &Store,
    parsed: &Parsed,
    now_nanos: u64,
) -> Result<Vec<Span>, gently_store::StoreError> {
    let root = &parsed.session_id;
    // Scope counters and keyed tools to the execution agent while retaining the
    // harness session's trace ID. Length-prefixing avoids ambiguous scopes.
    let scope = parsed.agent_id.as_ref().map(|id| agent_scope(root, id));
    let session = scope.as_deref().unwrap_or(root);
    let trace_id = TraceId::from_session(root);
    let context_parent = parsed
        .agent_id
        .as_ref()
        .map(|id| SpanId::derive(root, &format!("agent:{id}")))
        .unwrap_or_else(|| SpanId::derive(root, "session"));
    let session_key = parsed
        .agent_id
        .as_ref()
        .map(|id| format!("agent:{id}"))
        .unwrap_or_else(|| "session".into());
    let mut emitted = Vec::new();
    let needs_session = parsed.ops.iter().any(|op| {
        !matches!(op, SpanOp::ModelRequest { .. })
            && !(parsed.agent_id.is_none()
                && matches!(
                    op,
                    SpanOp::OpenSession { .. } | SpanOp::CloseSession { .. }
                ))
    });
    let infer_session = needs_session
        && store.peek_open(root, "session")?.is_none()
        && !store.scope_seen(root)?;

    for op in &parsed.ops {
        let before = emitted.len();
        let mut deferred = Vec::new();
        let mut op_turn_id = parsed.turn_id.clone();
        match op {
            SpanOp::OpenSession { attrs } => {
                let parent = parsed.agent_id.as_deref().map(|child_id| {
                    match attr(attrs, "gently.parent_agent_id")
                        .filter(|pid| !pid.is_empty() && pid != root && pid != child_id)
                    {
                        Some(pid) => SpanId::derive(root, &format!("agent:{pid}")),
                        None => SpanId::derive(root, "session"),
                    }
                });
                emitted.push(open_provisional(
                    store,
                    root,
                    trace_id,
                    &session_key,
                    parent,
                    &session_key,
                    SpanKind::Internal,
                    now_nanos,
                    attrs,
                )?);
            }
            SpanOp::CloseSession { status, attrs } => {
                emitted.push(close(
                    store,
                    root,
                    trace_id,
                    &session_key,
                    &session_key,
                    SpanKind::Internal,
                    now_nanos,
                    status,
                    attrs,
                    None,
                )?);
            }
            SpanOp::OpenTurn { attrs } => {
                let turn = resolve_turn(
                    store,
                    root,
                    parsed.agent_id.as_deref(),
                    session,
                    parsed.turn_id.as_deref(),
                    true,
                )?;
                store.record_turn_start(session, &turn.id, now_nanos)?;
                op_turn_id = Some(turn.id);
                let attrs = merge_attrs(attrs.clone(), &turn_attrs(None, Some(turn.ordinal)));
                let parent = context_parent;
                // Provisional turn so an interrupted turn (no Stop) still appears;
                // CloseTurn finalizes it via the same deterministic id.
                emitted.push(open_provisional(
                    store,
                    session,
                    trace_id,
                    &turn.key,
                    Some(parent),
                    &turn.name,
                    SpanKind::Internal,
                    now_nanos,
                    &attrs,
                )?);
            }
            SpanOp::CloseTurn { status, attrs } => {
                let turn = resolve_turn(
                    store,
                    root,
                    parsed.agent_id.as_deref(),
                    session,
                    parsed.turn_id.as_deref(),
                    false,
                )?;
                op_turn_id = Some(turn.id);
                let attrs = merge_attrs(attrs.clone(), &turn_attrs(None, Some(turn.ordinal)));
                let mut span = close(
                    store,
                    session,
                    trace_id,
                    &turn.key,
                    &turn.name,
                    SpanKind::Internal,
                    now_nanos,
                    status,
                    &attrs,
                    None,
                )?;
                span.parent_span_id = span.parent_span_id.or(Some(context_parent));
                emitted.push(span);
            }
            SpanOp::OpenTool {
                tool_use_id,
                tool_name,
                attrs,
            } => {
                let key = tool_key(tool_use_id.as_deref(), tool_name);
                let turn = resolve_turn(
                    store,
                    root,
                    parsed.agent_id.as_deref(),
                    session,
                    parsed.turn_id.as_deref(),
                    false,
                )?;
                op_turn_id = Some(turn.id.clone());
                ensure_turn_span(
                    store,
                    session,
                    trace_id,
                    context_parent,
                    parsed.agent_id.as_deref(),
                    &turn,
                    now_nanos,
                    &mut emitted,
                )?;
                let parent = SpanId::derive(session, &turn.key);
                // Persist the turn stamp with the open record: a settlement
                // from another event must keep the invocation's own turn.
                let attrs = merge_attrs(attrs.clone(), &turn_attrs(op_turn_id.as_deref(), None));
                let attrs = tool_metadata(attrs, tool_name, tool_use_id.as_deref(), "open");
                emitted.push(open_provisional(
                    store,
                    session,
                    trace_id,
                    &key,
                    Some(parent),
                    tool_name,
                    SpanKind::Client,
                    now_nanos,
                    &attrs,
                )?);
            }
            SpanOp::CloseTool {
                tool_use_id,
                tool_name,
                status,
                duration_ms,
                attrs,
            } => {
                let key = tool_key(tool_use_id.as_deref(), tool_name);
                // Post hooks can be the first observable tool event. Resolve
                // an inferred turn so these spans remain attached to the tree.
                let turn = resolve_turn(
                    store,
                    root,
                    parsed.agent_id.as_deref(),
                    session,
                    parsed.turn_id.as_deref(),
                    false,
                )?;
                op_turn_id = Some(turn.id.clone());
                ensure_turn_span(
                    store,
                    session,
                    trace_id,
                    context_parent,
                    parsed.agent_id.as_deref(),
                    &turn,
                    now_nanos,
                    &mut emitted,
                )?;
                let mut span = close(
                    store,
                    session,
                    trace_id,
                    &key,
                    tool_name,
                    SpanKind::Client,
                    now_nanos,
                    status,
                    attrs,
                    *duration_ms,
                )?;
                span.attributes =
                    tool_metadata(span.attributes, tool_name, tool_use_id.as_deref(), "closed");
                if let Some(ms) = duration_ms {
                    span.attributes
                        .push(("gently.tool_duration_ms".into(), ms.to_string()));
                }
                span.parent_span_id = span
                    .parent_span_id
                    .or(Some(SpanId::derive(session, &turn.key)));
                emitted.push(span);
            }
            SpanOp::OpenAgent {
                agent_id,
                parent_tool_use_id,
                attrs,
            } => {
                let key = format!("agent:{agent_id}");
                let parent = match parent_tool_use_id {
                    Some(tu) => {
                        if op_turn_id.is_none() {
                            let n = store.current_turn(session)?;
                            op_turn_id = Some(effective_turn_id(
                                root,
                                parsed.agent_id.as_deref(),
                                None,
                                &turn_key(n),
                            ));
                        }
                        let tool_key = format!("tool:{tu}");
                        // Lifecycle agent_id names the child, so its caller can
                        // be any execution scope in this root session. Use a
                        // known parent only when the reference is unambiguous.
                        store
                            .unique_open_span_id_in_scopes(
                                root,
                                &format!("{}:{root}:agent:", root.len()),
                                &tool_key,
                            )?
                            .as_deref()
                            .and_then(SpanId::from_hex)
                            .unwrap_or_else(|| SpanId::derive(session, &tool_key))
                    }
                    None => {
                        let turn = resolve_turn(
                            store,
                            root,
                            parsed.agent_id.as_deref(),
                            session,
                            parsed.turn_id.as_deref(),
                            false,
                        )?;
                        op_turn_id = Some(turn.id.clone());
                        ensure_turn_span(
                            store,
                            session,
                            trace_id,
                            context_parent,
                            parsed.agent_id.as_deref(),
                            &turn,
                            now_nanos,
                            &mut emitted,
                        )?;
                        SpanId::derive(session, &turn.key)
                    }
                };
                // Persist turn_id on open agent spans so a later CloseAgent on
                // counter-keyed harnesses retains the turn that spawned it.
                let open_attrs =
                    merge_attrs(attrs.clone(), &turn_attrs(op_turn_id.as_deref(), None));
                // Provisional agent span so a subagent whose SubagentStop never
                // fires (unreliable per #7881) still appears; CloseAgent finalizes.
                emitted.push(open_provisional(
                    store,
                    session,
                    trace_id,
                    &key,
                    Some(parent),
                    &key,
                    SpanKind::Internal,
                    now_nanos,
                    &open_attrs,
                )?);
            }
            SpanOp::CloseAgent {
                agent_id,
                status,
                attrs,
            } => {
                let key = format!("agent:{agent_id}");
                let child_scope = agent_scope(root, agent_id);
                // Claude also stops internal loops that never started as
                // subagents. With no open record and no activity in the
                // child's scope there is no agent to close; the event's
                // receipt still records it.
                let was_open = store.peek_open(session, &key)?.is_some();
                if !was_open && !store.scope_seen(&child_scope)? {
                    continue;
                }
                // Close any inferred/open turns left in the child's scope so
                // `open_spans` does not leak one row per subagent forever.
                let child_turns = store.take_open_turns(&child_scope)?;
                let earliest_child_start = child_turns.iter().map(|t| t.start_unix_nano).min();
                let mut span = close(
                    store,
                    session,
                    trace_id,
                    &key,
                    &key,
                    SpanKind::Internal,
                    now_nanos,
                    status,
                    attrs,
                    None,
                )?;
                if !was_open {
                    if let Some(child_start) = earliest_child_start {
                        if child_start < span.start_unix_nano {
                            span.start_unix_nano = child_start;
                        }
                    }
                }
                if span.parent_span_id.is_none() {
                    let turn = resolve_turn(
                        store,
                        root,
                        parsed.agent_id.as_deref(),
                        session,
                        parsed.turn_id.as_deref(),
                        false,
                    )?;
                    op_turn_id = Some(turn.id.clone());
                    ensure_turn_span(
                        store,
                        session,
                        trace_id,
                        context_parent,
                        parsed.agent_id.as_deref(),
                        &turn,
                        now_nanos,
                        &mut emitted,
                    )?;
                    span.parent_span_id = Some(SpanId::derive(session, &turn.key));
                } else if op_turn_id.is_none()
                    && !span.attributes.iter().any(|(k, _)| k == "gently.turn_id")
                {
                    let n = store.current_turn(session)?;
                    op_turn_id = Some(effective_turn_id(
                        root,
                        parsed.agent_id.as_deref(),
                        None,
                        &turn_key(n),
                    ));
                }
                emitted.push(span);
                for open_turn in child_turns {
                    let turn_key = open_turn.logical_key.clone();
                    let turn_name = open_turn.name.clone();
                    let child_turn_id = effective_turn_id(root, Some(agent_id), None, &turn_key);
                    let mut closed = closed_span(
                        Some(open_turn),
                        &child_scope,
                        trace_id,
                        &turn_key,
                        &turn_name,
                        SpanKind::Internal,
                        now_nanos,
                        status,
                        &Attrs::new(),
                        None,
                    );
                    if !closed.attributes.iter().any(|(k, _)| k == "gently.turn_id") {
                        closed.attributes = merge_attrs(
                            closed.attributes,
                            &turn_attrs(Some(&child_turn_id), None),
                        );
                    }
                    deferred.push(closed);
                }
            }
            SpanOp::TouchAgent {
                agent_id,
                status,
                attrs,
            } => {
                let key = format!("agent:{agent_id}");
                let fallback_parent = || match attr(attrs, "gently.parent_agent_id")
                    .filter(|pid| !pid.is_empty() && pid != root && pid != agent_id)
                {
                    Some(pid) => SpanId::derive(root, &format!("agent:{pid}")),
                    None => SpanId::derive(root, "session"),
                };
                let existing = store.peek_open(root, &key)?;
                let span = match existing {
                    Some(existing) => {
                        let mut span = closed_span(
                            Some(existing),
                            root,
                            trace_id,
                            &key,
                            &key,
                            SpanKind::Internal,
                            now_nanos,
                            status,
                            attrs,
                            None,
                        );
                        span.parent_span_id = span.parent_span_id.or_else(|| Some(fallback_parent()));
                        span
                    }
                    None => {
                        let fallback_start = emitted
                            .iter()
                            .filter(|s| s.name.starts_with("turn:"))
                            .map(|s| s.start_unix_nano)
                            .min()
                            .unwrap_or(now_nanos);
                        let parent = fallback_parent();
                        let span_id = SpanId::derive(root, &key);
                        store.open_span(&open(
                            &key,
                            Some(parent),
                            &key,
                            SpanKind::Internal,
                            fallback_start,
                            attrs,
                            root,
                        ))?;
                        Span {
                            trace_id,
                            span_id,
                            parent_span_id: Some(parent),
                            name: key,
                            kind: SpanKind::Internal,
                            start_unix_nano: fallback_start,
                            end_unix_nano: now_nanos,
                            status: status.clone(),
                            attributes: attrs.clone(),
                        }
                    }
                };
                emitted.push(span);
            }
            SpanOp::MarkContext { name, attrs } => {
                emitted.push(Span {
                    trace_id,
                    span_id: SpanId::derive(session, &format!("mark:{name}:{now_nanos}")),
                    parent_span_id: Some(context_parent),
                    name: name.clone(),
                    kind: SpanKind::Internal,
                    start_unix_nano: now_nanos,
                    end_unix_nano: now_nanos,
                    status: Status::Unset,
                    attributes: attrs.clone(),
                });
            }
            SpanOp::ModelRequest {
                key,
                identity,
                at_unix_nano,
                parent,
                status,
                attrs,
            } => {
                let mut attrs = attrs.clone();
                let (scope, parent) = match parent {
                    RequestParent::Context => (session.to_string(), context_parent),
                    // An internal loop that never started as a subagent has
                    // no agent span: attach its usage to the session instead.
                    // Either way the call ran under that agent id, which the
                    // collector's per-agent rollups read from the span itself.
                    RequestParent::Agent(id) => {
                        let scope = agent_scope(root, id);
                        let open = store.peek_open(root, &format!("agent:{id}"))?;
                        attrs = merge_attrs(attrs, &agent_attrs(id, open.as_ref()));
                        let known = open.is_some() || store.scope_seen(&scope)?;
                        let parent = match known {
                            true => SpanId::derive(root, &format!("agent:{id}")),
                            false => context_parent,
                        };
                        (scope, parent)
                    }
                    RequestParent::Turn => {
                        let turn = resolve_turn(
                            store,
                            root,
                            parsed.agent_id.as_deref(),
                            session,
                            parsed.turn_id.as_deref(),
                            false,
                        )?;
                        op_turn_id = Some(turn.id.clone());
                        ensure_turn_span(
                            store,
                            session,
                            trace_id,
                            context_parent,
                            parsed.agent_id.as_deref(),
                            &turn,
                            now_nanos,
                            &mut emitted,
                        )?;
                        (session.to_string(), SpanId::derive(session, &turn.key))
                    }
                };
                let at = at_unix_nano.unwrap_or(now_nanos);
                emitted.push(Span {
                    trace_id,
                    span_id: match identity {
                        RequestIdentity::Scope => SpanId::derive(&scope, &format!("api:{key}")),
                        RequestIdentity::Response => SpanId::derive(root, &format!("api:{key}")),
                    },
                    parent_span_id: Some(parent),
                    name: "model_request".into(),
                    kind: SpanKind::Client,
                    start_unix_nano: at,
                    end_unix_nano: at,
                    status: status.clone(),
                    attributes: attrs,
                });
            }
            SpanOp::SettleTools {
                pending,
                outcome,
                attrs,
            } => {
                let open = match pending {
                    Pending::Ids(ids) => ids
                        .iter()
                        .filter(|id| !id.is_empty())
                        .map(|id| store.peek_open(session, &format!("tool:{id}")))
                        .filter_map(Result::transpose)
                        .collect::<Result<Vec<_>, _>>()?
                        .into_iter()
                        .filter(|open| !is_settled(open))
                        .collect(),
                    Pending::Turn => {
                        let turn = resolve_turn(
                            store,
                            root,
                            parsed.agent_id.as_deref(),
                            session,
                            parsed.turn_id.as_deref(),
                            false,
                        )?;
                        let parent = SpanId::derive(session, &turn.key).to_hex();
                        store.open_tools(OpenTools::UnderParent {
                            scope: session,
                            parent_span_id: &parent,
                        })?
                    }
                    Pending::Agent(id) => {
                        store.open_tools(OpenTools::InScope(&agent_scope(root, id)))?
                    }
                    Pending::Session => store.open_tools(OpenTools::InScopes {
                        root,
                        child_prefix: &format!("{}:{root}:agent:", root.len()),
                    })?,
                };
                for opened in open {
                    emitted.push(settle(store, trace_id, opened, *outcome, attrs, now_nanos)?);
                }
            }
            SpanOp::Mark { name, attrs } => {
                let turn = resolve_turn(
                    store,
                    root,
                    parsed.agent_id.as_deref(),
                    session,
                    parsed.turn_id.as_deref(),
                    false,
                )?;
                op_turn_id = Some(turn.id.clone());
                ensure_turn_span(
                    store,
                    session,
                    trace_id,
                    context_parent,
                    parsed.agent_id.as_deref(),
                    &turn,
                    now_nanos,
                    &mut emitted,
                )?;
                let parent = SpanId::derive(session, &turn.key);
                let key = format!("mark:{name}:{now_nanos}");
                emitted.push(Span {
                    trace_id,
                    span_id: SpanId::derive(session, &key),
                    parent_span_id: Some(parent),
                    name: name.clone(),
                    kind: SpanKind::Internal,
                    start_unix_nano: now_nanos,
                    end_unix_nano: now_nanos,
                    status: Status::Unset,
                    attributes: attrs.clone(),
                });
            }
        }
        if op.belongs_to_turn() {
            let turn_stamp = turn_attrs(op_turn_id.as_deref(), None);
            for span in &mut emitted[before..] {
                span.attributes = merge_attrs(std::mem::take(&mut span.attributes), &turn_stamp);
            }
        }
        emitted.extend(deferred);
    }
    if infer_session {
        let inferred = vec![("gently.event".to_string(), "SessionInferred".to_string())];
        emitted.push(open_provisional(
            store,
            root,
            trace_id,
            "session",
            None,
            "session",
            SpanKind::Internal,
            now_nanos,
            &inferred,
        )?);
    }
    for span in &mut emitted {
        truncate_utf8_bytes(&mut span.name, 512);
    }
    Ok(emitted)
}

fn truncate_utf8_bytes(s: &mut String, max_bytes: usize) {
    if s.len() <= max_bytes {
        return;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s.truncate(end);
}

/// Maximum `turn_id` length accepted by the collector's query validator.
const MAX_SYNTHETIC_TURN_ID_LEN: usize = 256;

fn turn_key(n: u64) -> String {
    format!("turn:{n}")
}

/// Effective `gently.turn_id` for a turn-scoped op: prefer the harness-supplied
/// turn/prompt id, and otherwise synthesize a deterministic scope-unique key
/// (`turn:<n>` at the root, `agent:<id>:turn:<n>` inside subagents) so
/// counter-keyed harnesses work with `gently turns`, `list_turns`, and `get_turn`.
fn effective_turn_id(
    root: &str,
    agent_id: Option<&str>,
    parsed_turn_id: Option<&str>,
    turn_key: &str,
) -> String {
    if let Some(tid) = parsed_turn_id {
        return tid.to_string();
    }
    match agent_id {
        None => turn_key.to_string(),
        Some(id) => {
            let scoped = format!("agent:{id}:{turn_key}");
            if scoped.len() <= MAX_SYNTHETIC_TURN_ID_LEN {
                scoped
            } else {
                let hash = SpanId::derive(root, &format!("agent:{id}")).to_hex();
                format!("agent:{hash}:{turn_key}")
            }
        }
    }
}

/// A subagent's execution scope inside its root session. Length prefixes keep
/// distinct (root, agent) pairs from ever producing the same scope.
fn agent_scope(root: &str, agent_id: &str) -> String {
    format!("{}:{root}:agent:{}:{agent_id}", root.len(), agent_id.len())
}

/// Close one still-open tool invocation with a settlement. The span keeps its
/// open identity, parent, name and turn; only definite outcomes consume the
/// open record, so an inferred one yields to a result that arrives later.
fn settle(
    store: &Store,
    trace_id: TraceId,
    opened: OpenSpan,
    outcome: Settlement,
    settle_attrs: &Attrs,
    now_nanos: u64,
) -> Result<Span, gently_store::StoreError> {
    let by = attr(settle_attrs, "gently.settled_by").unwrap_or_default();
    match outcome.is_final() {
        true => drop(store.take_open(&opened.session_id, &opened.logical_key)?),
        false => store.mark_settled(&opened.session_id, &opened.logical_key, &by)?,
    }
    let (status, attrs) = outcome.close();
    let attrs = merge_attrs(attrs, settle_attrs);
    let session = opened.session_id.clone();
    let key = opened.logical_key.clone();
    let mut span = closed_span(
        Some(opened),
        &session,
        trace_id,
        &key,
        "",
        SpanKind::Client,
        now_nanos,
        &status,
        &attrs,
        None,
    );
    let name = attr(&span.attributes, "gently.tool_name").unwrap_or_else(|| span.name.clone());
    let id = attr(&span.attributes, "gently.tool_use_id");
    span.attributes = tool_metadata(span.attributes, &name, id.as_deref(), "closed");
    Ok(span)
}

/// Whether an inferred settlement already closed this open record.
fn is_settled(open: &OpenSpan) -> bool {
    serde_json::from_str::<Attrs>(&open.attrs_json)
        .map(|attrs| attrs.iter().any(|(k, _)| k == SETTLEMENT))
        .unwrap_or(false)
}

/// Bookkeeping marker on an open record; never part of an emitted span.
const SETTLEMENT: &str = "gently.settlement";

fn attr(attrs: &Attrs, key: &str) -> Option<String> {
    attrs
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, value)| value.clone())
}

/// The turn an op belongs to: its logical key (the span-id seed), display name,
/// per-session ordinal, and whether this is the first time the turn was seen.
struct TurnRef {
    /// Effective `gently.turn_id`: harness-supplied when present, or a
    /// deterministic scope-unique counter id (`turn:<n>` / `agent:<id>:turn:<n>`).
    id: String,
    key: String,
    name: String,
    ordinal: u64,
    first_sight: bool,
}

/// Resolve the turn an op belongs to. When the harness supplies a turn id
/// (Codex, and Claude whenever `prompt_id` is present), the turn span is keyed
/// by that stable id and named by its per-session ordinal, so out-of-order
/// `Stop`s and tool events resolve the correct turn. Otherwise (Claude counter
/// turns, before 2.1.196, or Antigravity) we fall back to the monotonic counter,
/// where key and name coincide. `opening` only affects the counter path: a new
/// turn advances the counter; other ops read the current.
fn resolve_turn(
    store: &Store,
    root: &str,
    agent_id: Option<&str>,
    session: &str,
    turn_id: Option<&str>,
    opening: bool,
) -> Result<TurnRef, gently_store::StoreError> {
    let (ordinal, first_sight, key) = match turn_id {
        Some(tid) => {
            let (o, f) = store.turn_ordinal(session, tid)?;
            (o, f, format!("turn:{tid}"))
        }
        None => {
            let (n, f) = if opening {
                (store.next_turn_index(session)?, false)
            } else {
                store.observe_current_turn(session)?
            };
            (n, f, turn_key(n))
        }
    };
    let id = effective_turn_id(root, agent_id, turn_id, &key);
    Ok(TurnRef {
        id,
        key,
        name: turn_key(ordinal),
        ordinal,
        first_sight,
    })
}

/// Attributes that tie a span to its turn: the harness turn id on every turn
/// member, the per-session ordinal on turn spans.
fn turn_attrs(turn_id: Option<&str>, ordinal: Option<u64>) -> Attrs {
    let mut attrs = Attrs::new();
    if let Some(tid) = turn_id {
        attrs.push(("gently.turn_id".into(), tid.into()));
    }
    if let Some(o) = ordinal {
        attrs.push(("gently.turn_ordinal".into(), o.to_string()));
    }
    attrs
}

/// Lazily emit a provisional turn span the first time a turn is *referenced* by a
/// tool/agent/mark, not only when `UserPromptSubmit` opens it. Codex auto-starts
/// continuation turns (a new `task_started` right after the previous
/// `task_complete`, with no user input) that fire no `UserPromptSubmit` hook - so
/// without this, every tool under such a turn parents to a `turn:<id>` span that
/// never exists and dangles. The span is marked `TurnInferred` for honesty; its
/// true bounds come from the collector's effective_start/end over its children.
/// A missing prompt/turn ID uses the same mechanism for counter turn zero when
/// capture starts before any observed prompt.
#[allow(clippy::too_many_arguments)]
fn ensure_turn_span(
    store: &Store,
    session: &str,
    trace_id: TraceId,
    parent: SpanId,
    agent_id: Option<&str>,
    turn: &TurnRef,
    now_nanos: u64,
    emitted: &mut Vec<Span>,
) -> Result<(), gently_store::StoreError> {
    if !turn.first_sight {
        return Ok(());
    }
    store.record_turn_start(session, &turn.id, now_nanos)?;
    let mut base = vec![("gently.event".to_string(), "TurnInferred".to_string())];
    if let Some(id) = agent_id {
        base.push(("gently.agent_id".to_string(), id.to_string()));
    }
    let attrs = merge_attrs(base, &turn_attrs(None, Some(turn.ordinal)));
    emitted.push(open_provisional(
        store,
        session,
        trace_id,
        &turn.key,
        Some(parent),
        &turn.name,
        SpanKind::Internal,
        now_nanos,
        &attrs,
    )?);
    Ok(())
}

/// The executing agent of a model request: its id, and its type while the
/// agent's SubagentStart record is still open.
fn agent_attrs(agent_id: &str, open: Option<&OpenSpan>) -> Attrs {
    let agent_type = open
        .and_then(|record| serde_json::from_str::<Attrs>(&record.attrs_json).ok())
        .and_then(|attrs| {
            attrs
                .into_iter()
                .find(|(key, _)| key == "gently.agent_type")
        })
        .filter(|(_, value)| !value.is_empty());
    std::iter::once(("gently.agent_id".to_string(), agent_id.to_string()))
        .chain(agent_type)
        .collect()
}

/// Merge `base` with `overrides`, keeping keys unique. An overriding key
/// replaces the base value in place (preserving position); new keys append.
fn merge_attrs(mut base: Attrs, overrides: &Attrs) -> Attrs {
    for (k, v) in overrides {
        match base.iter_mut().find(|(ek, _)| ek == k) {
            Some(slot) => slot.1 = v.clone(),
            None => base.push((k.clone(), v.clone())),
        }
    }
    base
}

fn tool_metadata(mut attrs: Attrs, name: &str, id: Option<&str>, state: &str) -> Attrs {
    let mut metadata = vec![
        ("gently.tool_name".into(), name.into()),
        ("gently.tool_state".into(), state.into()),
    ];
    if let Some(id) = id.filter(|id| !id.is_empty()) {
        metadata.push(("gently.tool_use_id".into(), id.into()));
    } else {
        attrs.retain(|(key, _)| key != "gently.tool_use_id");
    }
    merge_attrs(attrs, &metadata)
}

/// Stable tool span key: prefer the harness `tool_use_id`; without one, fall
/// back to the tool name (collides only for concurrent same-name anon tools - a
/// logged, bounded degradation, never a correctness hazard for keyed tools).
fn tool_key(tool_use_id: Option<&str>, tool_name: &str) -> String {
    match tool_use_id.filter(|id| !id.is_empty()) {
        Some(id) => format!("tool:{id}"),
        None => format!("tool:{tool_name}:anon"),
    }
}

/// Record an open span in the store and return a provisional, self-contained
/// span (zero-duration, status Unset) to emit immediately. The matching `Close*`
/// later emits the same deterministic id with the real duration, which the
/// idempotent ingest overwrites - so an interrupted span (no close) still shows.
#[allow(clippy::too_many_arguments)]
fn open_provisional(
    store: &Store,
    session: &str,
    trace_id: TraceId,
    logical_key: &str,
    parent: Option<SpanId>,
    name: &str,
    kind: SpanKind,
    now_nanos: u64,
    attrs: &Attrs,
) -> Result<Span, gently_store::StoreError> {
    let existing_attrs = store
        .peek_open(session, logical_key)?
        .and_then(|s| serde_json::from_str(&s.attrs_json).ok())
        .unwrap_or_default();
    let mut attrs = merge_attrs(existing_attrs, attrs);
    attrs.retain(|(key, _)| key != SETTLEMENT);
    let opened = store.reopen_provisional(&open(
        logical_key,
        parent,
        name,
        kind,
        now_nanos,
        &attrs,
        session,
    ))?;
    Ok(Span {
        trace_id,
        span_id: SpanId::derive(session, logical_key),
        parent_span_id: opened.parent_span_id.as_deref().and_then(SpanId::from_hex),
        name: name.to_string(),
        kind,
        start_unix_nano: opened.start_unix_nano,
        end_unix_nano: opened.start_unix_nano,
        status: Status::Unset,
        attributes: attrs,
    })
}

#[allow(clippy::too_many_arguments)]
fn open(
    logical_key: &str,
    parent: Option<SpanId>,
    name: &str,
    kind: SpanKind,
    start_nanos: u64,
    attrs: &Attrs,
    session: &str,
) -> OpenSpan {
    OpenSpan {
        session_id: session.to_string(),
        logical_key: logical_key.to_string(),
        span_id: SpanId::derive(session, logical_key).to_hex(),
        parent_span_id: parent.map(|p| p.to_hex()),
        name: name.to_string(),
        kind: kind.as_otlp(),
        start_unix_nano: start_nanos,
        attrs_json: serde_json::to_string(attrs).unwrap_or_else(|_| "[]".into()),
    }
}

/// Build a completed span from its open record (if present) plus close info.
/// Falls back to a self-contained span when the open was never recorded.
#[allow(clippy::too_many_arguments)]
fn close(
    store: &Store,
    session: &str,
    trace_id: TraceId,
    logical_key: &str,
    name: &str,
    kind: SpanKind,
    end_nanos: u64,
    status: &Status,
    close_attrs: &Attrs,
    duration_ms: Option<u64>,
) -> Result<Span, gently_store::StoreError> {
    let opened = store.take_open(session, logical_key)?;
    Ok(closed_span(
        opened,
        session,
        trace_id,
        logical_key,
        name,
        kind,
        end_nanos,
        status,
        close_attrs,
        duration_ms,
    ))
}

/// The completed span for an open record (if any) plus close information.
#[allow(clippy::too_many_arguments)]
fn closed_span(
    opened: Option<OpenSpan>,
    session: &str,
    trace_id: TraceId,
    logical_key: &str,
    name: &str,
    kind: SpanKind,
    end_nanos: u64,
    status: &Status,
    close_attrs: &Attrs,
    duration_ms: Option<u64>,
) -> Span {
    // duration_ms (when the harness supplies it) is the most accurate width:
    // the gap between two separate hook processes includes hook overhead.
    let dur_nanos = duration_ms.map(|ms| ms.saturating_mul(1_000_000));
    let start_nanos = match (&opened, dur_nanos) {
        (_, Some(d)) => end_nanos.saturating_sub(d),
        (Some(o), None) => o.start_unix_nano,
        (None, None) => end_nanos, // missed the open: instant span, still valid
    };

    let opened_attrs: Attrs = opened
        .as_ref()
        .and_then(|o| serde_json::from_str(&o.attrs_json).ok())
        .unwrap_or_default();
    // Merge the open-event attrs with the close-event attrs, deduping by key so
    // a paired span (e.g. PreToolUse + PostToolUse) carries unique keys; the
    // close (later) value wins, per the OTLP "attribute keys are unique" rule.
    let mut attributes = merge_attrs(opened_attrs, close_attrs);
    attributes.retain(|(key, _)| key != SETTLEMENT);

    let (span_id, parent, span_kind, span_name) = match &opened {
        Some(o) => (
            SpanId::from_hex(&o.span_id).unwrap_or_else(|| SpanId::derive(session, logical_key)),
            o.parent_span_id.as_deref().and_then(SpanId::from_hex),
            SpanKind::from_otlp(o.kind),
            o.name.clone(),
        ),
        None => (
            SpanId::derive(session, logical_key),
            None,
            kind,
            name.to_string(),
        ),
    };

    Span {
        trace_id,
        span_id,
        parent_span_id: parent,
        name: span_name,
        kind: span_kind,
        start_unix_nano: start_nanos,
        end_unix_nano: end_nanos,
        status: status.clone(),
        attributes,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Antigravity, ClaudeCode, Codex, Harness};
    use serde_json::json;

    fn store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(&dir.path().join("state.db")).unwrap();
        (dir, s)
    }

    #[test]
    fn session_observers_do_not_invent_missing_turn_parents() {
        let (_d, s) = store();
        for (i, event) in [
            "Setup",
            "Notification",
            "InstructionsLoaded",
            "ConfigChange",
            "CwdChanged",
            "DirectoryAdded",
            "FileChanged",
            "MessageDisplay",
            "PreModelSwitch",
            "PostModelSwitch",
            "TeammateIdle",
        ]
        .into_iter()
        .enumerate()
        {
            let parsed = ClaudeCode
                .parse(&json!({"hook_event_name":event,"session_id":"s"}))
                .unwrap();
            let spans = apply(&s, &parsed, 10).unwrap();
            // First event without SessionStart also emits one provisional SessionInferred root.
            assert_eq!(spans.len(), if i == 0 { 2 } else { 1 }, "{event}");
            assert_eq!(
                spans[0].parent_span_id,
                Some(SpanId::derive("s", "session")),
                "{event}"
            );
            if i == 0 {
                assert_eq!(spans[1].span_id, SpanId::derive("s", "session"));
            }
        }
        let parsed = ClaudeCode
            .parse(&json!({"hook_event_name":"Notification", "session_id":"s", "agent_id":"child"}))
            .unwrap();
        let spans = apply(&s, &parsed, 20).unwrap();
        assert_eq!(
            spans[0].parent_span_id,
            Some(SpanId::derive("s", "agent:child"))
        );
    }

    #[test]
    fn empty_invocation_ids_use_distinct_tool_name_fallbacks() {
        for adapter in [&ClaudeCode as &dyn Harness, &Codex as &dyn Harness] {
            let (_d, s) = store();
            let prompt = adapter.parse(&json!({"hook_event_name":"UserPromptSubmit","session_id":"empty-id","turn_id":"t","prompt_id":"t"})).unwrap();
            apply(&s, &prompt, 100).unwrap();
            let event = |event: &str, name: &str| {
                adapter.parse(&json!({"hook_event_name":event,"session_id":"empty-id","turn_id":"t","prompt_id":"t","tool_use_id":"","tool_name":name})).unwrap()
            };
            let read = apply(&s, &event("PreToolUse", "Read"), 200)
                .unwrap()
                .pop()
                .unwrap();
            let write = apply(&s, &event("PreToolUse", "Write"), 300)
                .unwrap()
                .pop()
                .unwrap();
            assert_ne!(
                read.span_id, write.span_id,
                "empty IDs must not merge unrelated tool names"
            );
            assert_eq!(read.span_id, SpanId::derive("empty-id", "tool:Read:anon"));
            assert!(!read
                .attributes
                .iter()
                .any(|(key, _)| key == "gently.tool_use_id"));
            let read_closed = apply(&s, &event("PostToolUse", "Read"), 400)
                .unwrap()
                .pop()
                .unwrap();
            assert_eq!(read_closed.span_id, read.span_id);
            assert_eq!(read_closed.start_unix_nano, 200);
            let write_closed = apply(&s, &event("PostToolUse", "Write"), 500)
                .unwrap()
                .pop()
                .unwrap();
            assert_eq!(write_closed.span_id, write.span_id);
            assert_eq!(write_closed.start_unix_nano, 300);
        }
    }

    #[test]
    fn empty_parent_tool_id_uses_the_turn_fallback_for_subagents() {
        for adapter in [&ClaudeCode as &dyn Harness, &Codex as &dyn Harness] {
            let (_d, s) = store();
            let prompt = adapter.parse(&json!({"hook_event_name":"UserPromptSubmit","session_id":"empty-parent","turn_id":"p","prompt_id":"p"})).unwrap();
            let turn = apply(&s, &prompt, 100)
                .unwrap()
                .into_iter()
                .find(|s| s.name.starts_with("turn:"))
                .unwrap();
            let start = adapter.parse(&json!({"hook_event_name":"SubagentStart","session_id":"empty-parent","turn_id":"p","prompt_id":"p","agent_id":"child","tool_use_id":""})).unwrap();
            let agent = apply(&s, &start, 200).unwrap().pop().unwrap();
            assert_eq!(
                agent.parent_span_id,
                Some(turn.span_id),
                "empty caller ID is not an identifiable tool"
            );
            assert_eq!(agent.span_id, SpanId::derive("empty-parent", "agent:child"));
        }
    }

    #[test]
    fn tool_span_parents_to_current_turn_and_uses_duration() {
        let (_d, s) = store();
        let h = ClaudeCode;

        // open a turn - emits a provisional turn span (plus one-time inferred session root)
        let p = h
            .parse(&json!({"hook_event_name":"UserPromptSubmit","session_id":"s","prompt":"hi"}))
            .unwrap();
        let prov = apply(&s, &p, 1_000).unwrap();
        assert_eq!(prov.len(), 2);
        assert_eq!(prov[0].name, "turn:1");
        assert_eq!(prov[0].end_unix_nano, prov[0].start_unix_nano);
        assert_eq!(prov[1].name, "session");

        // The tool opens provisionally, so an interrupted call stays visible.
        let p = h
            .parse(&json!({"hook_event_name":"PreToolUse","session_id":"s",
            "tool_name":"Bash","tool_use_id":"tu_1","tool_input":{"command":"ls"}}))
            .unwrap();
        let pre = apply(&s, &p, 2_000).unwrap();
        assert_eq!(pre.len(), 1);
        assert_eq!(pre[0].name, "Bash");
        assert_eq!(pre[0].status, Status::Unset);
        assert!(pre[0]
            .attributes
            .contains(&("gently.tool_state".into(), "open".into())));

        // post tool with duration_ms=1 (=1_000_000 ns)
        let p = h
            .parse(&json!({"hook_event_name":"PostToolUse","session_id":"s",
            "tool_name":"Bash","tool_use_id":"tu_1","tool_response":{"ok":true},"duration_ms":1}))
            .unwrap();
        let spans = apply(&s, &p, 5_000_000).unwrap();
        assert_eq!(spans.len(), 1);
        let span = &spans[0];
        assert_eq!(span.name, "Bash");
        assert_eq!(span.kind, SpanKind::Client);
        assert!(span
            .attributes
            .contains(&("gently.tool_state".into(), "closed".into())));
        assert!(span
            .attributes
            .contains(&("gently.tool_duration_ms".into(), "1".into())));
        assert_eq!(span.status, Status::Ok);
        // duration_ms overrode the start
        assert_eq!(span.end_unix_nano - span.start_unix_nano, 1_000_000);
        // parent is turn:1
        let expected_parent = SpanId::derive("s", "turn:1");
        assert_eq!(span.parent_span_id, Some(expected_parent));
    }

    #[test]
    fn events_without_turn_ids_infer_one_parent_before_the_first_prompt() {
        for adapter in [&ClaudeCode as &dyn Harness, &Codex as &dyn Harness] {
            for first_event in [
                "PreToolUse",
                "PostToolUse",
                "SubagentStart",
                "PermissionRequest",
            ] {
                let (_d, s) = store();
                let event =
                    |name: &str| {
                        adapter.parse(&json!({
                    "hook_event_name":name, "session_id":"legacy",
                    "tool_name":"Read",
                    "tool_use_id":if name == "SubagentStart" { None } else { Some("t1") },
                    "agent_id":if name == "SubagentStart" { Some("child") } else { None }
                })).unwrap()
                    };
                // A child without a caller ID also needs an observed turn parent
                // (plus one-time inferred session root when SessionStart was missed).
                let first = apply(&s, &event(first_event), 100).unwrap();
                assert_eq!(first.len(), 3, "{first_event} must emit its missing parents");
                assert_eq!(first[0].name, "turn:0");
                assert!(first[0]
                    .attributes
                    .contains(&("gently.event".into(), "TurnInferred".into())));
                assert_eq!(first[1].parent_span_id, Some(first[0].span_id));
                assert_eq!(first[2].name, "session");
                let repeat = apply(&s, &event(first_event), 200).unwrap();
                assert_eq!(repeat.len(), 1, "{first_event} must not reopen its parent");
                assert_eq!(repeat[0].parent_span_id, Some(first[0].span_id));
                let prompt = apply(&s, &event("UserPromptSubmit"), 300).unwrap();
                assert_eq!(prompt[0].name, "turn:1");
                assert_ne!(prompt[0].span_id, first[0].span_id);
            }
        }
    }

    #[test]
    fn codex_subagent_tool_nests_under_its_agent_span_not_the_root_turn() {
        let (_d, s) = store();
        let ev = |v: serde_json::Value| Codex.parse(&v).unwrap();
        let root = "root-thread";
        let prompt = apply(
            &s,
            &ev(json!({"hook_event_name":"UserPromptSubmit",
                "session_id":root,"turn_id":"t-root","prompt":"go"})),
            100,
        )
        .unwrap();
        let agent = apply(
            &s,
            &ev(json!({"hook_event_name":"SubagentStart","session_id":root,
                "turn_id":"t-root","agent_id":"child-thread","agent_type":"worker"})),
            200,
        )
        .unwrap();
        assert_eq!(agent[0].name, "agent:child-thread");
        let spans = apply(
            &s,
            &ev(json!({"hook_event_name":"PreToolUse","session_id":root,
                "turn_id":"t-child","agent_id":"child-thread","agent_type":"worker",
                "tool_name":"Bash","tool_use_id":"c1"})),
            300,
        )
        .unwrap();
        let (turn, tool) = (&spans[0], &spans[1]);
        assert_eq!(
            turn.parent_span_id,
            Some(agent[0].span_id),
            "turn sits under the agent"
        );
        assert_eq!(tool.parent_span_id, Some(turn.span_id));
        assert_ne!(turn.parent_span_id, Some(prompt[0].span_id));
        let id = ("gently.agent_id".to_string(), "child-thread".to_string());
        assert!(tool.attributes.contains(&id));
    }

    #[test]
    fn no_id_turns_remain_scoped_and_closed_turns_are_not_reopened() {
        for adapter in [&ClaudeCode as &dyn Harness, &Codex as &dyn Harness] {
            let (_d, s) = store();
            let event = |name: &str, agent: Option<&str>| {
                adapter
                    .parse(&json!({
                        "hook_event_name":name, "session_id":"scoped",
                        "agent_id":agent, "tool_name":"Read", "tool_use_id":"t1"
                    }))
                    .unwrap()
            };
            // A close as the first observation supplies the parent itself
            // (plus one-time inferred session root).
            let closed = apply(&s, &event("Stop", None), 100).unwrap();
            assert_eq!(closed.len(), 2);
            assert_eq!(closed[1].name, "session");
            let main_tool = apply(&s, &event("PreToolUse", None), 200).unwrap();
            assert_eq!(main_tool.len(), 1);
            assert_eq!(main_tool[0].parent_span_id, Some(closed[0].span_id));
            // The child has independent first-sight bookkeeping and a turn
            // under its agent, even though the root counter already exists.
            let child = apply(&s, &event("PreToolUse", Some("child")), 300).unwrap();
            assert_eq!(child.len(), 2);
            assert_eq!(
                child[0].parent_span_id,
                Some(SpanId::derive("scoped", "agent:child"))
            );
            assert_eq!(child[1].parent_span_id, Some(child[0].span_id));
            assert_ne!(child[0].span_id, closed[0].span_id);
            for agent in [None, Some("child")] {
                let prompt = apply(&s, &event("UserPromptSubmit", agent), 400).unwrap();
                assert_eq!(prompt[0].name, "turn:1");
            }
        }
    }

    #[test]
    fn close_without_open_is_self_contained_instant_span() {
        let (_d, s) = store();
        let h = ClaudeCode;
        // PostToolUse with no preceding PreToolUse, no duration
        let p = h
            .parse(&json!({"hook_event_name":"PostToolUse","session_id":"s",
            "tool_name":"Read","tool_use_id":"tu_x","tool_response":{}}))
            .unwrap();
        let spans = apply(&s, &p, 9_000).unwrap();
        assert_eq!(spans.len(), 3);
        let tool = &spans[1];
        assert_eq!(spans[2].name, "session");
        assert_eq!(tool.start_unix_nano, 9_000);
        assert_eq!(tool.end_unix_nano, 9_000);
        assert_eq!(tool.parent_span_id, Some(spans[0].span_id));
        // still belongs to the trace
        assert_eq!(tool.trace_id, TraceId::from_session("s"));
    }

    #[test]
    fn session_root_emitted_provisionally_on_start_and_finalized_on_end() {
        let (_d, s) = store();
        let h = ClaudeCode;
        let root_id = SpanId::derive("s", "session");

        // SessionStart emits a provisional root immediately (start == end).
        let spans = apply(
            &s,
            &h.parse(&json!({"hook_event_name":"SessionStart","session_id":"s"}))
                .unwrap(),
            100,
        )
        .unwrap();
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].span_id, root_id);
        assert_eq!(spans[0].parent_span_id, None);
        assert_eq!(spans[0].start_unix_nano, 100);
        assert_eq!(spans[0].end_unix_nano, 100);

        // SessionEnd re-emits the same id spanning the full session.
        let spans = apply(
            &s,
            &h.parse(&json!({"hook_event_name":"SessionEnd","session_id":"s"}))
                .unwrap(),
            900,
        )
        .unwrap();
        assert_eq!(spans.len(), 1);
        assert_eq!(
            spans[0].span_id, root_id,
            "same deterministic id => idempotent replace"
        );
        assert_eq!(spans[0].start_unix_nano, 100);
        assert_eq!(spans[0].end_unix_nano, 900);
    }

    fn has_attr(span: &Span, key: &str, value: &str) -> bool {
        span.attributes.iter().any(|(k, v)| k == key && v == value)
    }

    fn lacks_attr(span: &Span, key: &str) -> bool {
        !span.attributes.iter().any(|(k, _)| k == key)
    }

    #[test]
    fn turn_members_carry_turn_id_and_turn_spans_carry_ordinal() {
        let (_d, s) = store();
        let h = ClaudeCode;
        let prompt = apply(
            &s,
            &h.parse(
                &json!({"hook_event_name":"UserPromptSubmit","session_id":"s","prompt_id":"p1"}),
            )
            .unwrap(),
            100,
        )
        .unwrap();
        let turn = prompt.iter().find(|x| x.name == "turn:1").unwrap();
        assert!(has_attr(turn, "gently.turn_id", "p1"));
        assert!(has_attr(turn, "gently.turn_ordinal", "1"));
        let pre = apply(&s, &h.parse(&json!({"hook_event_name":"PreToolUse","session_id":"s","prompt_id":"p1","tool_name":"Bash","tool_use_id":"t1"})).unwrap(), 200).unwrap();
        let tool = pre.iter().find(|x| x.name == "Bash").unwrap();
        assert!(has_attr(tool, "gently.turn_id", "p1"));
        assert!(lacks_attr(tool, "gently.turn_ordinal"));
        let second = apply(
            &s,
            &h.parse(
                &json!({"hook_event_name":"UserPromptSubmit","session_id":"s","prompt_id":"p2"}),
            )
            .unwrap(),
            300,
        )
        .unwrap();
        assert!(second
            .iter()
            .any(|x| has_attr(x, "gently.turn_ordinal", "2")));
    }

    #[test]
    fn session_and_context_spans_are_not_stamped_with_a_turn() {
        let (_d, s) = store();
        let h = ClaudeCode;
        for ev in ["SessionStart", "Notification"] {
            let out = apply(
                &s,
                &h.parse(&json!({"hook_event_name":ev,"session_id":"s","prompt_id":"p1"}))
                    .unwrap(),
                100,
            )
            .unwrap();
            assert!(out.iter().all(|x| lacks_attr(x, "gently.turn_id")), "{ev}");
        }
    }

    #[test]
    fn counter_turns_synthesize_scoped_turn_ids_and_ordinals() {
        let (_d, s) = store();
        let prompt = apply(
            &s,
            &ClaudeCode
                .parse(&json!({"hook_event_name":"UserPromptSubmit","session_id":"s"}))
                .unwrap(),
            100,
        )
        .unwrap();
        let turn = prompt.iter().find(|x| x.name == "turn:1").unwrap();
        assert!(has_attr(turn, "gently.turn_ordinal", "1"));
        assert!(has_attr(turn, "gently.turn_id", "turn:1"));

        let tool = apply(
            &s,
            &ClaudeCode
                .parse(&json!({"hook_event_name":"PreToolUse","session_id":"s","tool_name":"Bash","tool_use_id":"t1"}))
                .unwrap(),
            120,
        )
        .unwrap();
        assert!(has_attr(&tool[0], "gently.turn_id", "turn:1"));
        assert!(lacks_attr(&tool[0], "gently.turn_ordinal"));

        // Subagent counter turns stay scoped so they never collide with root turn:1.
        let child = apply(
            &s,
            &Antigravity
                .parse(&json!({
                    "hookEventName": "PreInvocation",
                    "conversationId": "child-1",
                    "rootConversationId": "s",
                    "invocationNum": 0
                }))
                .unwrap(),
            130,
        )
        .unwrap();
        assert!(has_attr(&child[0], "gently.turn_ordinal", "1"));
        assert!(has_attr(
            &child[0],
            "gently.turn_id",
            "agent:child-1:turn:1"
        ));

        // Very long agent ids hash down to stay within the 256-byte collector bound.
        let long_agent = "a".repeat(300);
        let long_child = apply(
            &s,
            &Antigravity
                .parse(&json!({
                    "hookEventName": "PreInvocation",
                    "conversationId": long_agent,
                    "rootConversationId": "s",
                    "invocationNum": 0
                }))
                .unwrap(),
            140,
        )
        .unwrap();
        let tid = long_child[0]
            .attributes
            .iter()
            .find(|(k, _)| k == "gently.turn_id")
            .map(|(_, v)| v.as_str())
            .expect("long subagent turn_id");
        assert!(tid.starts_with("agent:") && tid.ends_with(":turn:1"));
        assert!(tid.len() <= MAX_SYNTHETIC_TURN_ID_LEN);

        // Inferred pre-prompt counter turn gets turn:0 on both turn and tool.
        let inferred = apply(
            &s,
            &Antigravity
                .parse(&json!({
                    "hookEventName": "PreToolUse",
                    "conversationId": "pre-prompt",
                    "rootConversationId": "pre-prompt",
                    "toolCall": {"id": "c1", "name": "read_file", "args": {}}
                }))
                .unwrap(),
            150,
        )
        .unwrap();
        assert_eq!(inferred[0].name, "turn:0");
        assert!(has_attr(&inferred[0], "gently.turn_ordinal", "0"));
        assert!(has_attr(&inferred[0], "gently.turn_id", "turn:0"));
        assert!(has_attr(&inferred[1], "gently.turn_id", "turn:0"));
    }

    #[test]
    fn inferred_codex_turn_and_its_tool_are_stamped() {
        let (_d, s) = store();
        let pre = apply(&s, &Codex.parse(&json!({"hook_event_name":"PreToolUse","session_id":"cx","turn_id":"auto1","tool_name":"Bash","tool_use_id":"t1","tool_input":{}})).unwrap(), 100).unwrap();
        assert!(has_attr(&pre[0], "gently.turn_id", "auto1"));
        assert!(has_attr(&pre[0], "gently.turn_ordinal", "1"));
        assert!(has_attr(&pre[1], "gently.turn_id", "auto1"));
        assert!(lacks_attr(&pre[1], "gently.turn_ordinal"));
    }

    #[test]
    fn child_scope_turn_ordinals_and_ids_are_stamped_per_scope() {
        let (_d, s) = store();
        let h = ClaudeCode;
        let child = apply(&s, &h.parse(&json!({"hook_event_name":"UserPromptSubmit","session_id":"r","agent_id":"c","prompt_id":"cp"})).unwrap(), 10).unwrap();
        assert!(has_attr(&child[0], "gently.turn_id", "cp"));
        assert!(has_attr(&child[0], "gently.turn_ordinal", "1"));
    }

    #[test]
    fn inferred_subagent_turn_carries_agent_id() {
        let (_d, s) = store();
        let h = ClaudeCode;
        let spans = apply(
            &s,
            &h.parse(&json!({
                "hook_event_name": "PreToolUse",
                "session_id": "root",
                "agent_id": "sub-1",
                "prompt_id": "p-1",
                "tool_name": "Read",
                "tool_use_id": "tu-1",
                "tool_input": {}
            }))
            .unwrap(),
            100,
        )
        .unwrap();
        let inferred = spans.iter().find(|sp| sp.name == "turn:1").unwrap();
        assert!(has_attr(inferred, "gently.event", "TurnInferred"));
        assert!(has_attr(inferred, "gently.agent_id", "sub-1"));
        assert!(has_attr(inferred, "gently.turn_id", "p-1"));
    }

    #[test]
    fn paired_tool_span_has_unique_attribute_keys() {
        let (_d, s) = store();
        let h = ClaudeCode;
        apply(
            &s,
            &h.parse(
                &json!({"hook_event_name":"UserPromptSubmit","session_id":"s","prompt_id":"p"}),
            )
            .unwrap(),
            1,
        )
        .unwrap();
        apply(&s, &h.parse(&json!({"hook_event_name":"PreToolUse","session_id":"s","prompt_id":"p",
            "tool_name":"Bash","tool_use_id":"tu_1","tool_input":{"command":"ls"},"permission_mode":"default"})).unwrap(), 2).unwrap();
        let spans = apply(&s, &h.parse(&json!({"hook_event_name":"PostToolUse","session_id":"s","prompt_id":"p",
            "tool_name":"Bash","tool_use_id":"tu_1","tool_response":{"ok":true},"permission_mode":"default"})).unwrap(), 3).unwrap();
        let keys: Vec<&str> = spans[0]
            .attributes
            .iter()
            .map(|(k, _)| k.as_str())
            .collect();
        let mut uniq = keys.clone();
        uniq.sort_unstable();
        uniq.dedup();
        assert_eq!(
            keys.len(),
            uniq.len(),
            "no duplicate attribute keys: {keys:?}"
        );
        // close value wins
        let event: Vec<&str> = spans[0]
            .attributes
            .iter()
            .filter(|(k, _)| k == "gently.event")
            .map(|(_, v)| v.as_str())
            .collect();
        assert_eq!(event, vec!["PostToolUse"]);
    }

    #[test]
    fn turn_and_agent_emit_provisional_on_open() {
        let (_d, s) = store();
        let h = ClaudeCode;

        // UserPromptSubmit -> provisional turn:1 (plus one-time inferred session root)
        let spans = apply(
            &s,
            &h.parse(&json!({"hook_event_name":"UserPromptSubmit","session_id":"s"}))
                .unwrap(),
            10,
        )
        .unwrap();
        assert_eq!(spans.len(), 2);
        assert_eq!(spans[0].name, "turn:1");
        assert_eq!(spans[0].span_id, SpanId::derive("s", "turn:1"));
        assert_eq!(spans[0].status, Status::Unset);
        assert_eq!(spans[0].start_unix_nano, spans[0].end_unix_nano);
        assert_eq!(spans[1].name, "session");

        // SubagentStart -> provisional agent span
        let spans = apply(&s, &h.parse(&json!({"hook_event_name":"SubagentStart","session_id":"s","agent_id":"ag1","agent_type":"explore"})).unwrap(), 20).unwrap();
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].name, "agent:ag1");
        assert_eq!(spans[0].span_id, SpanId::derive("s", "agent:ag1"));

        // Closing each finalizes the SAME id with real duration.
        let stop = apply(
            &s,
            &h.parse(&json!({"hook_event_name":"Stop","session_id":"s"}))
                .unwrap(),
            500,
        )
        .unwrap();
        assert_eq!(stop[0].span_id, SpanId::derive("s", "turn:1"));
        assert_eq!(stop[0].start_unix_nano, 10);
        assert_eq!(stop[0].end_unix_nano, 500);
        assert_eq!(stop[0].status, Status::Ok);
    }

    #[test]
    fn codex_turns_keyed_by_turn_id_survive_out_of_order_stop() {
        let (_d, s) = store();
        let h = Codex;
        // Two prompts → two turns, ids "a" then "b".
        let a = apply(
            &s,
            &h.parse(
                &json!({"hook_event_name":"UserPromptSubmit","session_id":"cx","turn_id":"a"}),
            )
            .unwrap(),
            100,
        )
        .unwrap();
        assert_eq!(a[0].name, "turn:1");
        let b = apply(
            &s,
            &h.parse(
                &json!({"hook_event_name":"UserPromptSubmit","session_id":"cx","turn_id":"b"}),
            )
            .unwrap(),
            200,
        )
        .unwrap();
        assert_eq!(b[0].name, "turn:2");

        // A tool in turn "b" parents to turn "b" - NOT merely the latest counter.
        apply(&s, &h.parse(&json!({"hook_event_name":"PreToolUse","session_id":"cx","turn_id":"b","tool_name":"Bash","tool_use_id":"t1","tool_input":{}})).unwrap(), 250).unwrap();
        let tool = apply(&s, &h.parse(&json!({"hook_event_name":"PostToolUse","session_id":"cx","turn_id":"b","tool_name":"Bash","tool_use_id":"t1","tool_response":{}})).unwrap(), 300).unwrap();
        assert_eq!(tool[0].parent_span_id, Some(SpanId::derive("cx", "turn:b")));

        // A Stop carrying turn_id "a" closes turn "a" specifically - the bug was
        // that it closed the latest turn ("b") via the counter.
        let close_a = apply(
            &s,
            &h.parse(&json!({"hook_event_name":"Stop","session_id":"cx","turn_id":"a"}))
                .unwrap(),
            400,
        )
        .unwrap();
        assert_eq!(close_a[0].span_id, SpanId::derive("cx", "turn:a"));
        assert_eq!(close_a[0].name, "turn:1");
        assert_eq!(close_a[0].start_unix_nano, 100);
        assert_eq!(close_a[0].end_unix_nano, 400);
        assert_eq!(close_a[0].status, Status::Ok);
    }

    #[test]
    fn codex_session_without_end_keeps_provisional_root_and_parents_turn() {
        let (_d, s) = store();
        let h = Codex;

        // SessionStart -> provisional root (zero-width, Unset), id "session".
        let start = apply(
            &s,
            &h.parse(&json!({"hook_event_name":"SessionStart","session_id":"cx"}))
                .unwrap(),
            100,
        )
        .unwrap();
        assert_eq!(start.len(), 1);
        assert_eq!(start[0].span_id, SpanId::derive("cx", "session"));
        assert_eq!(start[0].parent_span_id, None);
        assert_eq!(start[0].start_unix_nano, start[0].end_unix_nano); // provisional

        // UserPromptSubmit -> turn parented to the session root.
        let turn = apply(
            &s,
            &h.parse(&json!({"hook_event_name":"UserPromptSubmit","session_id":"cx"}))
                .unwrap(),
            200,
        )
        .unwrap();
        assert_eq!(turn[0].name, "turn:1");
        assert_eq!(
            turn[0].parent_span_id,
            Some(SpanId::derive("cx", "session")),
            "turn parents to the provisional session root even though SessionEnd never fires"
        );

        // Stop -> turn finalized; session root is never re-emitted (no SessionEnd).
        let stop = apply(
            &s,
            &h.parse(&json!({"hook_event_name":"Stop","session_id":"cx"}))
                .unwrap(),
            900,
        )
        .unwrap();
        assert_eq!(stop[0].name, "turn:1");
        assert_eq!(stop[0].start_unix_nano, 200);
        assert_eq!(stop[0].end_unix_nano, 900);
        assert_eq!(stop[0].status, Status::Ok);
    }

    #[test]
    fn codex_tool_in_auto_turn_without_prompt_synthesizes_turn_span() {
        let (_d, s) = store();
        let h = Codex;
        // An auto-continuation turn fires NO UserPromptSubmit; a tool is the first
        // event to name it. Without back-fill the tool would parent to a turn span
        // that never exists (the dangling-parent bug).
        let pre = apply(
            &s,
            &h.parse(&json!({"hook_event_name":"PreToolUse","session_id":"cx",
                "turn_id":"auto1","tool_name":"Bash","tool_use_id":"t1","tool_input":{}}))
                .unwrap(),
            100,
        )
        .unwrap();
        assert_eq!(
            pre.len(),
            3,
            "first-sight tool emits itself, its inferred turn, and one-time inferred session"
        );
        assert_eq!(pre[2].name, "session");
        assert_eq!(pre[0].name, "turn:1");
        assert_eq!(pre[0].span_id, SpanId::derive("cx", "turn:auto1"));
        assert_eq!(
            pre[0].parent_span_id,
            Some(SpanId::derive("cx", "session")),
            "inferred turn parents to the session root"
        );

        // The tool closes and parents to the now-existing turn - not a dangling id.
        let post = apply(
            &s,
            &h.parse(&json!({"hook_event_name":"PostToolUse","session_id":"cx",
                "turn_id":"auto1","tool_name":"Bash","tool_use_id":"t1","tool_response":{}}))
                .unwrap(),
            200,
        )
        .unwrap();
        assert_eq!(
            post[0].parent_span_id,
            Some(SpanId::derive("cx", "turn:auto1"))
        );

        // A second tool in the same turn does NOT re-emit the turn span.
        let pre2 = apply(
            &s,
            &h.parse(&json!({"hook_event_name":"PreToolUse","session_id":"cx",
                "turn_id":"auto1","tool_name":"Read","tool_use_id":"t2","tool_input":{}}))
                .unwrap(),
            300,
        )
        .unwrap();
        assert_eq!(pre2.len(), 1, "only the tool; no duplicate turn span");
        assert_eq!(pre2[0].name, "Read");
    }

    #[test]
    fn turn_span_emitted_on_stop() {
        let (_d, s) = store();
        let h = ClaudeCode;
        apply(
            &s,
            &h.parse(&json!({"hook_event_name":"UserPromptSubmit","session_id":"s"}))
                .unwrap(),
            100,
        )
        .unwrap();
        let spans = apply(
            &s,
            &h.parse(&json!({"hook_event_name":"Stop","session_id":"s"}))
                .unwrap(),
            500,
        )
        .unwrap();
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].name, "turn:1");
        assert_eq!(spans[0].start_unix_nano, 100);
        assert_eq!(spans[0].end_unix_nano, 500);
        assert_eq!(
            spans[0].parent_span_id,
            Some(SpanId::derive("s", "session"))
        );
    }
    #[test]
    fn resumed_session_keeps_original_start() {
        let (_d, store) = store();
        let h = ClaudeCode;
        for (now, source) in [(100, "startup"), (500, "compact")] {
            let parsed = h.parse(&json!({"hook_event_name":"SessionStart", "session_id":"resume", "source":source})).unwrap();
            apply(&store, &parsed, now).unwrap();
        }
        let parsed = h
            .parse(
                &json!({"hook_event_name":"SessionEnd", "session_id":"resume", "reason":"other"}),
            )
            .unwrap();
        let spans = apply(&store, &parsed, 1000).unwrap();
        assert_eq!(spans[0].start_unix_nano, 100);
        assert_eq!(spans[0].end_unix_nano, 1000);
    }

    #[test]
    fn child_turns_and_same_id_tools_are_isolated_from_root() {
        let (_d, store) = store();
        let h = ClaudeCode;
        let events = [
            (
                100,
                json!({"hook_event_name":"UserPromptSubmit","session_id":"root","prompt_id":"root-prompt"}),
            ),
            (
                110,
                json!({"hook_event_name":"SubagentStart","session_id":"root","agent_id":"child"}),
            ),
            (
                120,
                json!({"hook_event_name":"UserPromptSubmit","session_id":"root","prompt_id":"child-prompt","agent_id":"child"}),
            ),
            (
                200,
                json!({"hook_event_name":"PreToolUse","session_id":"root","prompt_id":"root-prompt","tool_name":"Bash","tool_use_id":"shared"}),
            ),
            (
                300,
                json!({"hook_event_name":"PreToolUse","session_id":"root","prompt_id":"child-prompt","agent_id":"child","tool_name":"Write","tool_use_id":"shared"}),
            ),
        ];
        let mut child_turn = None;
        for (now, raw) in events {
            let parsed = h.parse(&raw).unwrap();
            let spans = apply(&store, &parsed, now).unwrap();
            if now == 120 {
                child_turn = spans.into_iter().find(|s| s.name.starts_with("turn:"));
            }
        }
        let child_turn = child_turn.unwrap();
        assert_eq!(child_turn.name, "turn:1");
        assert_eq!(
            child_turn.parent_span_id,
            Some(SpanId::derive("root", "agent:child"))
        );
        let root = h.parse(&json!({"hook_event_name":"PostToolUse","session_id":"root","prompt_id":"root-prompt","tool_name":"Bash","tool_use_id":"shared"})).unwrap();
        let root_spans = apply(&store, &root, 500).unwrap();
        let root_tool = root_spans.iter().find(|s| s.name == "Bash").unwrap();
        assert_eq!(root_tool.start_unix_nano, 200);
        let child = h.parse(&json!({"hook_event_name":"PostToolUse","session_id":"root","prompt_id":"child-prompt","agent_id":"child","tool_name":"Write","tool_use_id":"shared"})).unwrap();
        let child_spans = apply(&store, &child, 600).unwrap();
        let child_tool = child_spans.iter().find(|s| s.name == "Write").unwrap();
        assert_eq!(child_tool.start_unix_nano, 300);
        assert_ne!(root_tool.span_id, child_tool.span_id);
        assert_eq!(root_tool.trace_id, child_tool.trace_id);
        assert_eq!(child_tool.parent_span_id, Some(child_turn.span_id));
    }

    #[test]
    fn post_tool_without_pre_still_has_a_turn_parent() {
        let (_d, store) = store();
        let parsed = Codex.parse(&json!({"hook_event_name":"PostToolUse","session_id":"late","turn_id":"turn-id","tool_name":"Bash","tool_use_id":"tool-id","tool_response":"opaque output"})).unwrap();
        let spans = apply(&store, &parsed, 1000).unwrap();
        let tool = spans.iter().find(|s| s.name == "Bash").unwrap();
        let turn = spans.iter().find(|s| s.name == "turn:1").unwrap();
        assert_eq!(tool.parent_span_id, Some(turn.span_id));
    }

    #[test]
    fn missing_subagent_start_still_attaches_child_tree_to_root_turn() {
        let (_d, s) = store();
        let h = ClaudeCode;
        let root = apply(&s, &h.parse(&json!({"hook_event_name":"UserPromptSubmit","session_id":"s","prompt_id":"parent"})).unwrap(), 10).unwrap();
        let child = apply(&s, &h.parse(&json!({"hook_event_name":"UserPromptSubmit","session_id":"s","agent_id":"child","prompt_id":"child-p"})).unwrap(), 20).unwrap();
        let ended = apply(&s, &h.parse(&json!({"hook_event_name":"SubagentStop","session_id":"s","agent_id":"child","prompt_id":"parent"})).unwrap(), 50).unwrap();
        let agent = ended.iter().find(|s| s.name == "agent:child").unwrap();
        assert_eq!(agent.parent_span_id, Some(root[0].span_id));
        assert_eq!(child[0].parent_span_id, Some(agent.span_id));
    }

    #[test]
    fn child_scope_and_turn_boundaries_do_not_collide() {
        let (_d, s) = store();
        let h = ClaudeCode;
        let first = apply(&s, &h.parse(&json!({"hook_event_name":"UserPromptSubmit","session_id":"s","agent_id":"child:turn","prompt_id":"prompt"})).unwrap(), 10).unwrap();
        let second = apply(&s, &h.parse(&json!({"hook_event_name":"UserPromptSubmit","session_id":"s","agent_id":"child","prompt_id":"turn:prompt"})).unwrap(), 20).unwrap();
        assert_ne!(first[0].span_id, second[0].span_id);
    }

    #[test]
    fn nested_subagent_uses_scoped_parent_tool_in_the_same_trace() {
        let (_d, store) = store();
        let h = ClaudeCode;
        let root = "r_%";
        for (now, raw) in [
            (
                10,
                json!({"hook_event_name":"UserPromptSubmit","session_id":root,"prompt_id":"root-p"}),
            ),
            (
                20,
                json!({"hook_event_name":"SubagentStart","session_id":root,"agent_id":"child","prompt_id":"root-p"}),
            ),
            (
                30,
                json!({"hook_event_name":"UserPromptSubmit","session_id":root,"agent_id":"child","prompt_id":"child-p"}),
            ),
            (
                40,
                json!({"hook_event_name":"PreToolUse","session_id":root,"agent_id":"child","prompt_id":"child-p","tool_name":"Agent","tool_use_id":"parent-tool"}),
            ),
            // Identical references in other roots must not make this match ambiguous.
            (
                45,
                json!({"hook_event_name":"PreToolUse","session_id":"rXX","agent_id":"child","prompt_id":"other-p","tool_name":"Agent","tool_use_id":"parent-tool"}),
            ),
            (
                46,
                json!({"hook_event_name":"PreToolUse","session_id":"r_%:other","prompt_id":"other-p","tool_name":"Agent","tool_use_id":"parent-tool"}),
            ),
        ] {
            apply(&store, &h.parse(&raw).unwrap(), now).unwrap();
        }
        let started = apply(
            &store,
            &h.parse(&json!({
                "hook_event_name":"SubagentStart", "session_id":root,
                "agent_id":"grandchild", "tool_use_id":"parent-tool", "prompt_id":"child-p"
            }))
            .unwrap(),
            50,
        )
        .unwrap();
        let grandchild = started
            .iter()
            .find(|span| span.name == "agent:grandchild")
            .unwrap();
        let child_scope = format!("{}:{root}:agent:5:child", root.len());
        assert_eq!(
            grandchild.parent_span_id,
            Some(SpanId::derive(&child_scope, "tool:parent-tool"))
        );
        assert_eq!(grandchild.trace_id, TraceId::from_session(root));

        let descendants = apply(
            &store,
            &h.parse(&json!({
                "hook_event_name":"UserPromptSubmit", "session_id":root,
                "agent_id":"grandchild", "prompt_id":"grandchild-p"
            }))
            .unwrap(),
            60,
        )
        .unwrap();
        let turn = descendants
            .iter()
            .find(|span| span.name == "turn:1")
            .unwrap();
        assert_eq!(turn.parent_span_id, Some(grandchild.span_id));
        assert_eq!(turn.trace_id, grandchild.trace_id);

        // Lookup must not consume the parent: its later close keeps start and parent.
        let completed = apply(
            &store,
            &h.parse(&json!({
                "hook_event_name":"PostToolUse", "session_id":root,
                "agent_id":"child", "prompt_id":"child-p",
                "tool_name":"Agent", "tool_use_id":"parent-tool"
            }))
            .unwrap(),
            70,
        )
        .unwrap();
        let tool = completed.iter().find(|span| span.name == "Agent").unwrap();
        assert_eq!(grandchild.parent_span_id, Some(tool.span_id));
        assert_eq!(tool.start_unix_nano, 40);
    }

    #[test]
    fn ambiguous_parent_tool_reference_keeps_root_fallback() {
        let (_d, store) = store();
        let h = Codex;
        for (now, agent) in [(10, Some("child")), (20, Some("sibling"))] {
            let raw = json!({"hook_event_name":"PreToolUse","session_id":"root",
                "agent_id":agent,"turn_id":"prompt","tool_name":"Agent","tool_use_id":"shared"});
            apply(&store, &h.parse(&raw).unwrap(), now).unwrap();
        }
        let spans = apply(
            &store,
            &h.parse(&json!({
                "hook_event_name":"SubagentStart","session_id":"root", "agent_id":"grandchild",
                "tool_use_id":"shared","turn_id":"prompt"
            }))
            .unwrap(),
            30,
        )
        .unwrap();
        let agent = spans
            .iter()
            .find(|span| span.name == "agent:grandchild")
            .unwrap();
        assert_eq!(
            agent.parent_span_id,
            Some(SpanId::derive("root", "tool:shared"))
        );
    }

    #[test]
    fn missing_parent_tool_reference_keeps_root_fallback() {
        let (_d, store) = store();
        let parsed = ClaudeCode
            .parse(&json!({
                "hook_event_name":"SubagentStart","session_id":"root", "agent_id":"child",
                "tool_use_id":"missing"
            }))
            .unwrap();
        let spans = apply(&store, &parsed, 10).unwrap();
        assert_eq!(
            spans[0].parent_span_id,
            Some(SpanId::derive("root", "tool:missing"))
        );
    }

    #[test]
    fn parent_tool_lookup_uses_the_stored_span_identifier() {
        let (_d, store) = store();
        let stored = SpanId::derive("stored", "parent");
        store
            .open_span(&OpenSpan {
                session_id: "root".into(),
                logical_key: "tool:parent-tool".into(),
                span_id: stored.to_hex(),
                parent_span_id: None,
                name: "Agent".into(),
                kind: SpanKind::Client as u8,
                start_unix_nano: 1,
                attrs_json: "[]".into(),
            })
            .unwrap();
        let parsed = ClaudeCode
            .parse(&json!({
                "hook_event_name":"SubagentStart", "session_id":"root",
                "agent_id":"child", "tool_use_id":"parent-tool"
            }))
            .unwrap();
        let spans = apply(&store, &parsed, 10).unwrap();
        assert_eq!(spans[0].parent_span_id, Some(stored));
    }

    #[test]
    fn antigravity_lifecycle_connects_session_turns_tools_invocations_and_subagents() {
        let (_d, store) = store();
        let h = Antigravity;
        let sess = apply(
            &store,
            &h.parse(&json!({
                "hookEventName": "SessionStart",
                "conversationId": "ag-root",
                "rootConversationId": "ag-root",
                "cwd": "/workspace/demo",
                "modelName": "gemini-4-carbon-low"
            }))
            .unwrap(),
            100,
        )
        .unwrap();
        assert_eq!(sess.len(), 1);
        assert_eq!(sess[0].name, "session");

        let t1_open = apply(
            &store,
            &h.parse(&json!({
                "hookEventName": "PreInvocation",
                "conversationId": "ag-root",
                "rootConversationId": "ag-root",
                "invocationNum": 0,
                "initialNumSteps": 1,
                "lastUserInput": "run tests"
            }))
            .unwrap(),
            200,
        )
        .unwrap();
        assert_eq!(t1_open.len(), 1);
        assert_eq!(t1_open[0].name, "turn:1");
        assert_eq!(t1_open[0].parent_span_id, Some(sess[0].span_id));

        let pre_tool = apply(
            &store,
            &h.parse(&json!({
                "hookEventName": "PreToolUse",
                "conversationId": "ag-root",
                "rootConversationId": "ag-root",
                "stepIdx": 2,
                "toolCall": {"id": "call_1", "name": "run_command", "args": {"CommandLine": "cargo test"}}
            }))
            .unwrap(),
            300,
        )
        .unwrap();
        assert_eq!(pre_tool.len(), 1);
        assert_eq!(pre_tool[0].name, "run_command");
        assert_eq!(pre_tool[0].parent_span_id, Some(t1_open[0].span_id));

        let post_tool = apply(
            &store,
            &h.parse(&json!({
                "hookEventName": "PostToolUse",
                "conversationId": "ag-root",
                "rootConversationId": "ag-root",
                "stepIdx": 2,
                "error": "",
                "result": "ok",
                "toolCall": {"id": "call_1", "name": "run_command", "args": {"CommandLine": "cargo test"}}
            }))
            .unwrap(),
            450,
        )
        .unwrap();
        assert_eq!(post_tool.len(), 1);
        assert_eq!(post_tool[0].span_id, pre_tool[0].span_id);
        assert_eq!(post_tool[0].start_unix_nano, 300);
        assert_eq!(post_tool[0].end_unix_nano, 450);
        assert_eq!(post_tool[0].status, Status::Ok);

        let post_inv = apply(
            &store,
            &h.parse(&json!({
                "hookEventName": "PostInvocation",
                "conversationId": "ag-root",
                "rootConversationId": "ag-root",
                "invocationNum": 0,
                "initialNumSteps": 1
            }))
            .unwrap(),
            460,
        )
        .unwrap();
        assert_eq!(post_inv.len(), 1);
        assert_eq!(post_inv[0].name, "PostInvocation");
        assert_eq!(post_inv[0].parent_span_id, Some(t1_open[0].span_id));

        let child_sess = apply(
            &store,
            &h.parse(&json!({
                "hookEventName": "SessionStart",
                "conversationId": "ag-child",
                "rootConversationId": "ag-root"
            }))
            .unwrap(),
            470,
        )
        .unwrap();
        assert_eq!(child_sess[0].trace_id, sess[0].trace_id);
        assert_eq!(child_sess[0].name, "agent:ag-child");
        assert_eq!(child_sess[0].parent_span_id, Some(sess[0].span_id));

        let child_tool = apply(
            &store,
            &h.parse(&json!({
                "hookEventName": "PreToolUse",
                "conversationId": "ag-child",
                "rootConversationId": "ag-root",
                "toolCall": {"id": "call_c1", "name": "read_file", "args": {"Path": "lib.rs"}}
            }))
            .unwrap(),
            480,
        )
        .unwrap();
        // Child's inferred turn:0 + read_file, both inside root trace under agent:ag-child.
        assert_eq!(child_tool.len(), 2);
        assert_eq!(child_tool[0].trace_id, sess[0].trace_id);
        assert_eq!(child_tool[0].parent_span_id, Some(child_sess[0].span_id));
        assert_eq!(child_tool[1].parent_span_id, Some(child_tool[0].span_id));

        let stop = apply(
            &store,
            &h.parse(&json!({
                "hookEventName": "Stop",
                "conversationId": "ag-root",
                "rootConversationId": "ag-root",
                "executionNum": 0,
                "terminationReason": "NO_TOOL_CALL",
                "error": "",
                "fullyIdle": true,
                "continuationActive": false
            }))
            .unwrap(),
            600,
        )
        .unwrap();
        assert_eq!(stop.len(), 1);
        assert_eq!(stop[0].span_id, t1_open[0].span_id);
        assert_eq!(stop[0].start_unix_nano, 200);
        assert_eq!(stop[0].end_unix_nano, 600);
        assert_eq!(stop[0].status, Status::Ok);
    }

    #[test]
    fn antigravity_stop_settles_unclosed_tools_and_allows_late_result() {
        let (_d, store) = store();
        let h = Antigravity;
        apply(
            &store,
            &h.parse(&json!({
                "hookEventName": "PreInvocation",
                "conversationId": "ag-settle",
                "rootConversationId": "ag-settle",
                "invocationNum": 0
            }))
            .unwrap(),
            100,
        )
        .unwrap();
        let opened = apply(
            &store,
            &h.parse(&json!({
                "hookEventName": "PreToolUse",
                "conversationId": "ag-settle",
                "rootConversationId": "ag-settle",
                "toolCall": {"id": "call_bg", "name": "run_command", "args": {"CommandLine": "sleep"}}
            }))
            .unwrap(),
            200,
        )
        .unwrap();
        let stop = apply(
            &store,
            &h.parse(&json!({
                "hookEventName": "Stop",
                "conversationId": "ag-settle",
                "rootConversationId": "ag-settle",
                "terminationReason": "USER_CANCELED"
            }))
            .unwrap(),
            300,
        )
        .unwrap();
        let settled = stop
            .iter()
            .find(|s| s.span_id == opened[0].span_id)
            .expect("open tool should be settled on Stop");
        assert_eq!(settled.status, Status::Unset);
        assert!(has_attr(settled, "gently.tool_state", "closed"));
        assert!(has_attr(settled, "gently.settled_by", "Stop"));
        assert!(has_attr(settled, "gently.interrupted", "true"));
        assert!(has_attr(settled, "gently.turn_id", "turn:1"));

        // A late PostToolUse still supersedes the inferred settlement with the real result.
        let late = apply(
            &store,
            &h.parse(&json!({
                "hookEventName": "PostToolUse",
                "conversationId": "ag-settle",
                "rootConversationId": "ag-settle",
                "error": "",
                "result": "done",
                "toolCall": {"id": "call_bg", "name": "run_command", "args": {}}
            }))
            .unwrap(),
            450,
        )
        .unwrap();
        assert_eq!(late[0].span_id, opened[0].span_id);
        assert_eq!(late[0].start_unix_nano, 200);
        assert_eq!(late[0].end_unix_nano, 450);
        assert_eq!(late[0].status, Status::Ok);
    }

    // --- Settling invocations that never report a result -------------------
    // Shapes follow Claude Code 2.1.332 and Codex 0.172.0 payloads; values are
    // invented.

    fn run(store: &Store, harness: &dyn Harness, raw: serde_json::Value, now: u64) -> Vec<Span> {
        apply(store, &harness.parse(&raw).unwrap(), now).unwrap()
    }

    fn tool_span<'a>(spans: &'a [Span], id: &str) -> Option<&'a Span> {
        spans
            .iter()
            .find(|span| has_attr(span, "gently.tool_use_id", id) && span.kind == SpanKind::Client)
    }

    fn claude_pre(id: &str) -> serde_json::Value {
        json!({"hook_event_name": "PreToolUse", "session_id": "s", "prompt_id": "p1",
            "tool_name": "Bash", "tool_use_id": id, "tool_input": {"command": "synthetic"}})
    }

    #[test]
    fn claude_batch_closes_a_denied_call_as_not_executed_and_leaves_executed_calls() {
        let (_d, s) = store();
        let h = ClaudeCode;
        run(
            &s,
            &h,
            json!({"hook_event_name": "UserPromptSubmit", "session_id": "s", "prompt_id": "p1", "prompt": "x"}),
            1,
        );
        let opened = run(&s, &h, claude_pre("tu_denied"), 10);
        run(&s, &h, claude_pre("tu_ran"), 11);
        run(
            &s,
            &h,
            json!({"hook_event_name": "PostToolUse", "session_id": "s", "prompt_id": "p1",
            "tool_name": "Bash", "tool_use_id": "tu_ran", "tool_response": {}, "duration_ms": 1}),
            20,
        );
        // PermissionRequest carries no tool_use_id; the prompt is refused and
        // neither PostToolUse nor PostToolUseFailure follows.
        run(
            &s,
            &h,
            json!({"hook_event_name": "PermissionRequest", "session_id": "s", "prompt_id": "p1",
            "tool_name": "Bash", "tool_input": {}}),
            25,
        );
        let batch = run(
            &s,
            &h,
            json!({"hook_event_name": "PostToolBatch", "session_id": "s",
            "prompt_id": "p1", "tool_calls": [
                {"tool_name": "Bash", "tool_use_id": "tu_ran", "tool_input": {}, "tool_response": "synthetic"},
                {"tool_name": "Bash", "tool_use_id": "tu_denied", "tool_input": {}, "tool_response": "synthetic refusal"}
            ]}),
            30,
        );

        let denied = tool_span(&batch, "tu_denied").expect("denied call is closed");
        assert_eq!(
            denied.span_id,
            tool_span(&opened, "tu_denied").unwrap().span_id
        );
        assert_eq!(denied.parent_span_id, Some(SpanId::derive("s", "turn:p1")));
        assert_eq!((denied.start_unix_nano, denied.end_unix_nano), (10, 30));
        assert_eq!(denied.status, Status::Error(None));
        assert!(has_attr(denied, "gently.error_type", "not_executed"));
        assert!(has_attr(denied, "gently.tool_state", "closed"));
        assert!(has_attr(denied, "gently.settled_by", "PostToolBatch"));
        assert!(
            has_attr(denied, "gently.event", "PreToolUse"),
            "keeps its execution event"
        );
        assert!(has_attr(denied, "gently.turn_id", "p1"));
        assert!(
            tool_span(&batch, "tu_ran").is_none(),
            "an executed call is never re-closed"
        );
        assert!(s.peek_open("s", "tool:tu_denied").unwrap().is_none());
        // Nothing is left for Stop to settle.
        let stop = run(
            &s,
            &h,
            json!({"hook_event_name": "Stop", "session_id": "s", "prompt_id": "p1"}),
            40,
        );
        assert!(stop.iter().all(|span| span.kind != SpanKind::Client));
    }

    #[test]
    fn claude_classifier_denial_closes_its_call_as_permission_denied() {
        let (_d, s) = store();
        let h = ClaudeCode;
        run(&s, &h, claude_pre("tu_auto"), 10);
        let spans = run(
            &s,
            &h,
            json!({"hook_event_name": "PermissionDenied", "session_id": "s",
            "prompt_id": "p1", "tool_name": "Bash", "tool_use_id": "tu_auto",
            "tool_input": {}, "reason": "synthetic"}),
            20,
        );
        let denied = tool_span(&spans, "tu_auto").unwrap();
        assert_eq!(denied.status, Status::Error(None));
        assert!(has_attr(denied, "gently.error_type", "permission_denied"));
        assert!(
            spans.iter().any(|span| span.name == "PermissionDenied"),
            "marker kept"
        );
        assert!(s.peek_open("s", "tool:tu_auto").unwrap().is_none());
    }

    #[test]
    fn claude_stop_settles_only_its_own_turn_and_a_late_result_still_closes() {
        let (_d, s) = store();
        let h = ClaudeCode;
        run(
            &s,
            &h,
            claude_pre("tu_old_turn")
                .as_object()
                .cloned()
                .map(|mut v| {
                    v.insert("prompt_id".into(), json!("p0"));
                    serde_json::Value::Object(v)
                })
                .unwrap(),
            5,
        );
        run(&s, &h, claude_pre("tu_open"), 10);
        run(
            &s,
            &h,
            json!({"hook_event_name": "PreToolUse", "session_id": "s", "prompt_id": "p1",
            "agent_id": "child", "tool_name": "Read", "tool_use_id": "tu_child", "tool_input": {}}),
            11,
        );
        let stop = run(
            &s,
            &h,
            json!({"hook_event_name": "Stop", "session_id": "s", "prompt_id": "p1"}),
            50,
        );
        let settled = tool_span(&stop, "tu_open").expect("open call settled at turn end");
        assert_eq!(settled.status, Status::Error(None));
        assert!(has_attr(settled, "gently.error_type", "no_result"));
        assert!(has_attr(settled, "gently.settled_by", "Stop"));
        assert!(
            tool_span(&stop, "tu_old_turn").is_none(),
            "another turn is untouched"
        );
        assert!(
            tool_span(&stop, "tu_child").is_none(),
            "a subagent scope is untouched"
        );
        // Inferred: the record stays, so a late result keeps start and parent.
        let late = run(
            &s,
            &h,
            json!({"hook_event_name": "PostToolUse", "session_id": "s",
            "prompt_id": "p1", "tool_name": "Bash", "tool_use_id": "tu_open", "tool_response": {}}),
            60,
        );
        let closed = tool_span(&late, "tu_open").unwrap();
        assert_eq!(
            (closed.span_id, closed.start_unix_nano),
            (settled.span_id, 10)
        );
        assert_eq!(closed.parent_span_id, settled.parent_span_id);
        assert_eq!(closed.status, Status::Ok);
    }

    #[test]
    fn subagent_stop_settles_the_child_scope_and_session_end_settles_everything() {
        let (_d, s) = store();
        let h = ClaudeCode;
        run(
            &s,
            &h,
            json!({"hook_event_name": "SubagentStart", "session_id": "s", "prompt_id": "p1",
            "agent_id": "child", "agent_type": "Explore"}),
            1,
        );
        run(
            &s,
            &h,
            json!({"hook_event_name": "PreToolUse", "session_id": "s", "prompt_id": "p1",
            "agent_id": "child", "tool_name": "Read", "tool_use_id": "tu_child", "tool_input": {}}),
            2,
        );
        run(
            &s,
            &h,
            json!({"hook_event_name": "PreToolUse", "session_id": "s", "prompt_id": "p1",
            "agent_id": "other", "tool_name": "Read", "tool_use_id": "tu_other", "tool_input": {}}),
            3,
        );
        run(&s, &h, claude_pre("tu_root"), 4);
        let stopped = run(
            &s,
            &h,
            json!({"hook_event_name": "SubagentStop", "session_id": "s",
            "prompt_id": "p1", "agent_id": "child", "agent_type": "Explore"}),
            10,
        );
        let child = tool_span(&stopped, "tu_child").expect("child tool settled");
        assert_eq!(
            child.span_id,
            SpanId::derive(&agent_scope("s", "child"), "tool:tu_child")
        );
        assert!(tool_span(&stopped, "tu_other").is_none());
        assert!(tool_span(&stopped, "tu_root").is_none());
        assert!(stopped.iter().any(|span| span.name == "agent:child"));
        let ended = run(
            &s,
            &h,
            json!({"hook_event_name": "SessionEnd", "session_id": "s", "reason": "other"}),
            20,
        );
        for id in ["tu_other", "tu_root"] {
            let span =
                tool_span(&ended, id).unwrap_or_else(|| panic!("{id} settled at session end"));
            assert!(has_attr(span, "gently.settled_by", "SessionEnd"));
        }
        assert!(
            tool_span(&ended, "tu_child").is_none(),
            "settled once, at SubagentStop"
        );
    }

    #[test]
    fn codex_stop_errors_unreported_calls_and_interrupt_does_not() {
        let (_d, s) = store();
        let h = Codex;
        let pre = |id: &str, turn: &str| {
            json!({"hook_event_name": "PreToolUse", "session_id": "s",
            "turn_id": turn, "model": "m", "permission_mode": "default", "cwd": "/w",
            "transcript_path": null, "tool_name": "apply_patch", "tool_input": {"command": "x"},
            "tool_use_id": id})
        };
        run(&s, &h, pre("call_failed", "t1"), 10);
        let stop = run(
            &s,
            &h,
            json!({"hook_event_name": "Stop", "session_id": "s", "turn_id": "t1",
            "stop_hook_active": false, "last_assistant_message": null}),
            20,
        );
        let failed = tool_span(&stop, "call_failed").unwrap();
        assert_eq!(failed.status, Status::Error(None));
        assert!(has_attr(failed, "gently.error_type", "no_result"));
        assert!(has_attr(failed, "gently.turn_id", "t1"));

        run(&s, &h, pre("call_cut", "t2"), 30);
        let interrupted = run(
            &s,
            &h,
            json!({"hook_event_name": "Interrupt", "session_id": "s", "turn_id": "t2"}),
            40,
        );
        let cut = tool_span(&interrupted, "call_cut").unwrap();
        assert_eq!(cut.status, Status::Unset);
        assert!(has_attr(cut, "gently.interrupted", "true"));
        assert!(lacks_attr(cut, "gently.error_type"));
    }

    #[test]
    fn subagent_stop_without_start_or_activity_emits_no_agent_span() {
        let (_d, s) = store();
        let h = ClaudeCode;
        // Claude stops internal loops that were never started as subagents.
        let phantom = run(
            &s,
            &h,
            json!({"hook_event_name": "SubagentStop", "session_id": "s",
            "prompt_id": "p1", "agent_id": "internal", "agent_type": "",
            "last_assistant_message": "synthetic"}),
            10,
        );
        assert!(
            phantom.iter().all(|span| !span.name.starts_with("agent:")),
            "{phantom:?}"
        );

        // A missed start with recorded child activity still closes the agent.
        run(
            &s,
            &h,
            json!({"hook_event_name": "PreToolUse", "session_id": "s", "prompt_id": "p1",
            "agent_id": "late", "tool_name": "Read", "tool_use_id": "tu_late", "tool_input": {}}),
            20,
        );
        let late = run(
            &s,
            &h,
            json!({"hook_event_name": "SubagentStop", "session_id": "s",
            "prompt_id": "p1", "agent_id": "late", "agent_type": "Explore"}),
            30,
        );
        assert!(late.iter().any(|span| span.name == "agent:late"));

        // An observed start always closes normally.
        run(
            &s,
            &h,
            json!({"hook_event_name": "SubagentStart", "session_id": "s", "prompt_id": "p1",
            "agent_id": "real", "agent_type": "Plan"}),
            40,
        );
        let real = run(
            &s,
            &h,
            json!({"hook_event_name": "SubagentStop", "session_id": "s",
            "prompt_id": "p1", "agent_id": "real", "agent_type": "Plan"}),
            50,
        );
        let agent = real.iter().find(|span| span.name == "agent:real").unwrap();
        assert_eq!((agent.start_unix_nano, agent.end_unix_nano), (40, 50));
    }

    #[test]
    fn subagent_usage_parents_to_its_agent_or_to_the_session_when_it_never_started() {
        let (_d, s) = store();
        let request = |agent: &str| Parsed {
            event_name: String::new(),
            session_id: "s".into(),
            cwd: String::new(),
            transcript_path: None,
            turn_id: None,
            agent_id: None,
            ops: vec![SpanOp::ModelRequest {
                key: format!("msg-{agent}"),
                identity: RequestIdentity::Response,
                at_unix_nano: Some(7),
                parent: RequestParent::Agent(agent.into()),
                status: Status::Ok,
                attrs: vec![],
            }],
        };
        run(
            &s,
            &ClaudeCode,
            json!({"hook_event_name": "SubagentStart", "session_id": "s",
            "agent_id": "real", "agent_type": "Plan"}),
            1,
        );
        let real = apply(&s, &request("real"), 10).unwrap();
        assert_eq!(
            real[0].parent_span_id,
            Some(SpanId::derive("s", "agent:real"))
        );
        assert_eq!(real[0].span_id, SpanId::derive("s", "api:msg-real"));
        assert_eq!((real[0].start_unix_nano, real[0].end_unix_nano), (7, 7));
        let internal = apply(&s, &request("internal"), 10).unwrap();
        assert_eq!(
            internal[0].parent_span_id,
            Some(SpanId::derive("s", "session"))
        );
        assert!(lacks_attr(&internal[0], "gently.turn_id"));
    }

    #[test]
    fn a_settled_call_is_settled_once_and_a_real_result_still_closes_it() {
        let (_d, s) = store();
        let h = Codex;
        let pre = |id: &str, turn: &str| {
            json!({"hook_event_name": "PreToolUse", "session_id": "s",
            "turn_id": turn, "tool_name": "Bash", "tool_input": {}, "tool_use_id": id})
        };
        run(&s, &h, pre("call_cut", "t1"), 10);
        run(&s, &h, pre("call_lost", "t1"), 11);
        let interrupted = run(
            &s,
            &h,
            json!({"hook_event_name": "Interrupt", "session_id": "s", "turn_id": "t1"}),
            20,
        );
        assert_eq!(
            tool_span(&interrupted, "call_cut").unwrap().end_unix_nano,
            20
        );
        for (end, event) in [(10_000, "SessionEnd"), (99_000, "SessionEnd")] {
            let ended = run(
                &s,
                &h,
                json!({"hook_event_name": event, "session_id": "s"}),
                end,
            );
            assert!(
                tool_span(&ended, "call_cut").is_none() && tool_span(&ended, "call_lost").is_none(),
                "an interrupted call is not re-settled later as an error: {ended:?}"
            );
        }
        // A real result still closes it once, with its original start.
        let late = run(
            &s,
            &h,
            json!({"hook_event_name": "PostToolUse", "session_id": "s",
            "turn_id": "t1", "tool_name": "Bash", "tool_use_id": "call_cut", "tool_response": "x"}),
            100_000,
        );
        let closed = tool_span(&late, "call_cut").unwrap();
        assert_eq!(closed.start_unix_nano, 10);
        assert!(lacks_attr(closed, "gently.settlement"));
        assert!(lacks_attr(closed, "gently.interrupted"));
        assert!(s.peek_open("s", "tool:call_cut").unwrap().is_none());
    }

    #[test]
    fn repeated_session_ends_settle_a_stop_settled_call_only_once() {
        let (_d, s) = store();
        let h = ClaudeCode;
        run(&s, &h, claude_pre("tu_x"), 10);
        let stop = run(
            &s,
            &h,
            json!({"hook_event_name": "Stop", "session_id": "s", "prompt_id": "p1"}),
            20,
        );
        assert_eq!(tool_span(&stop, "tu_x").unwrap().end_unix_nano, 20);
        for end in [10_000, 99_000] {
            let ended = run(
                &s,
                &h,
                json!({"hook_event_name": "SessionEnd", "session_id": "s"}),
                end,
            );
            assert!(tool_span(&ended, "tu_x").is_none(), "{ended:?}");
        }
    }

    #[test]
    fn subagent_usage_names_its_agent_and_the_type_it_started_as() {
        let (_d, s) = store();
        let request = |agent: &str| Parsed {
            event_name: String::new(),
            session_id: "s".into(),
            cwd: String::new(),
            transcript_path: None,
            turn_id: None,
            agent_id: None,
            ops: vec![SpanOp::ModelRequest {
                key: format!("msg-{agent}"),
                identity: RequestIdentity::Response,
                at_unix_nano: Some(7),
                parent: RequestParent::Agent(agent.into()),
                status: Status::Ok,
                attrs: vec![("gently.model".into(), "model-x".into())],
            }],
        };
        run(
            &s,
            &ClaudeCode,
            json!({"hook_event_name": "SubagentStart", "session_id": "s",
            "agent_id": "typed", "agent_type": "Explore"}),
            1,
        );
        let attr = |span: &Span, key: &str| {
            span.attributes
                .iter()
                .find(|(k, _)| k == key)
                .map(|(_, v)| v.clone())
        };
        let typed = apply(&s, &request("typed"), 10).unwrap();
        assert_eq!(attr(&typed[0], "gently.agent_id").as_deref(), Some("typed"));
        assert_eq!(
            attr(&typed[0], "gently.agent_type").as_deref(),
            Some("Explore")
        );
        assert_eq!(attr(&typed[0], "gently.model").as_deref(), Some("model-x"));
        // Read after the agent closed (or never opened): id only.
        let untyped = apply(&s, &request("late"), 10).unwrap();
        assert_eq!(
            attr(&untyped[0], "gently.agent_id").as_deref(),
            Some("late")
        );
        assert_eq!(attr(&untyped[0], "gently.agent_type"), None);
        // Main-thread usage names no agent.
        let main = apply(
            &s,
            &Parsed {
                ops: vec![SpanOp::ModelRequest {
                    key: "msg-main".into(),
                    identity: RequestIdentity::Response,
                    at_unix_nano: Some(7),
                    parent: RequestParent::Context,
                    status: Status::Ok,
                    attrs: vec![],
                }],
                ..request("unused")
            },
            10,
        )
        .unwrap();
        assert_eq!(attr(&main[0], "gently.agent_id"), None);
    }

    #[test]
    fn codex_request_ids_are_unique_per_thread_and_claude_message_ids_per_session() {
        let (_d, s) = store();
        // Codex request ids are minted per thread: the same id in two
        // subagents is two responses.
        let request = |agent: &str| {
            json!({"kind": "sampling", "request_id": "req-1", "attempt_number": 1,
                "session_id": "s", "thread_id": agent, "turn_id": "t", "model": "m",
                "agent_id": agent, "agent_type": "worker", "hook_event_name": "PostModelRequest",
                "status": "completed", "token_usage": {"input_tokens": 1, "output_tokens": 1}})
        };
        let a = run(&s, &Codex, request("thread-a"), 10);
        let b = run(&s, &Codex, request("thread-b"), 20);
        let id = |spans: &[Span]| {
            spans
                .iter()
                .find(|s| s.name == "model_request")
                .unwrap()
                .span_id
        };
        assert_eq!(
            id(&a),
            SpanId::derive(&agent_scope("s", "thread-a"), "api:req-1:1")
        );
        assert_ne!(id(&a), id(&b));
        // A response id names one response in the root session, whichever
        // scope reports it: the hook and the rollout's record coincide.
        let mut answered = request("thread-a");
        answered["response_id"] = json!("resp-1");
        let c = run(&s, &Codex, answered, 30);
        assert_eq!(id(&c), SpanId::derive("s", "api:resp-1"));
        // A Claude message id names one response wherever its line is read.
        let response = |parent: RequestParent| Parsed {
            event_name: String::new(),
            session_id: "s".into(),
            cwd: String::new(),
            transcript_path: None,
            turn_id: None,
            agent_id: None,
            ops: vec![SpanOp::ModelRequest {
                key: "msg_1".into(),
                identity: RequestIdentity::Response,
                at_unix_nano: Some(5),
                parent,
                status: Status::Ok,
                attrs: vec![],
            }],
        };
        let main = apply(&s, &response(RequestParent::Context), 30).unwrap();
        let child = apply(&s, &response(RequestParent::Agent("thread-a".into())), 40).unwrap();
        assert_eq!(main[0].span_id, child[0].span_id);
        assert_eq!(main[0].span_id, SpanId::derive("s", "api:msg_1"));

        let long_name = format!("tool-{}", "é".repeat(300));
        let long_tool = Parsed {
            event_name: "PreToolUse".into(),
            session_id: "s".into(),
            cwd: String::new(),
            transcript_path: None,
            turn_id: None,
            agent_id: None,
            ops: vec![SpanOp::OpenTool {
                tool_use_id: None,
                tool_name: long_name,
                attrs: vec![],
            }],
        };
        let bounded = apply(&s, &long_tool, 50).unwrap();
        assert!(bounded.iter().all(|sp| sp.name.len() <= 512));
    }

    #[test]
    fn missing_session_start_infers_session_root_once_and_session_end_closes_it() {
        let (_d, s) = store();
        let child_start = Antigravity
            .parse(&json!({
                "hookEventName": "SessionStart",
                "conversationId": "child-1",
                "rootConversationId": "root-1"
            }))
            .unwrap();
        let first = apply(&s, &child_start, 100).unwrap();
        let inferred = first
            .iter()
            .find(|sp| sp.name == "session")
            .expect("missing root SessionStart must emit SessionInferred");
        assert_eq!(inferred.span_id, SpanId::derive("root-1", "session"));
        assert_eq!(inferred.parent_span_id, None);
        assert_eq!(inferred.start_unix_nano, 100);
        assert!(inferred
            .attributes
            .contains(&("gently.event".into(), "SessionInferred".into())));

        // Subsequent events do not re-emit SessionInferred.
        let prompt = ClaudeCode
            .parse(&json!({"hook_event_name": "UserPromptSubmit", "session_id": "root-1"}))
            .unwrap();
        let second = apply(&s, &prompt, 200).unwrap();
        assert!(!second.iter().any(|sp| sp.name == "session"));

        // SessionEnd closes the inferred session with the first-event start time.
        let end = ClaudeCode
            .parse(&json!({"hook_event_name": "SessionEnd", "session_id": "root-1"}))
            .unwrap();
        let closed = apply(&s, &end, 500).unwrap();
        let root_span = closed.iter().find(|sp| sp.name == "session").unwrap();
        assert_eq!(root_span.start_unix_nano, 100);
        assert_eq!(root_span.end_unix_nano, 500);
    }

    #[test]
    fn close_agent_drains_open_child_turns_and_recovers_start_when_subagent_start_missed() {
        let (_d, s) = store();
        let h = ClaudeCode;
        apply(
            &s,
            &h.parse(&json!({"hook_event_name":"SessionStart","session_id":"s"}))
                .unwrap(),
            10,
        )
        .unwrap();
        apply(
            &s,
            &h.parse(&json!({"hook_event_name":"UserPromptSubmit","session_id":"s"}))
                .unwrap(),
            20,
        )
        .unwrap();
        // Child runs a tool without a preceding SubagentStart -> infers turn:0 in child scope.
        apply(
            &s,
            &h.parse(&json!({
                "hook_event_name":"PreToolUse",
                "session_id":"s",
                "agent_id":"a1",
                "tool_name":"Read",
                "tool_use_id":"tu1"
            }))
            .unwrap(),
            100,
        )
        .unwrap();
        let child_scope = agent_scope("s", "a1");
        assert!(s.peek_open(&child_scope, "turn:0").unwrap().is_some());

        // SubagentStop must close both agent:a1 (with start=100 from child turn) and child turn:0.
        let stopped = apply(
            &s,
            &h.parse(&json!({
                "hook_event_name":"SubagentStop",
                "session_id":"s",
                "agent_id":"a1"
            }))
            .unwrap(),
            400,
        )
        .unwrap();
        assert!(
            s.peek_open(&child_scope, "turn:0").unwrap().is_none(),
            "open child turn must not leak in open_spans"
        );
        let agent = stopped
            .iter()
            .find(|sp| sp.name == "agent:a1")
            .expect("agent span emitted");
        assert_eq!(agent.start_unix_nano, 100);
        assert_eq!(agent.end_unix_nano, 400);
        assert_eq!(agent.status, Status::Ok);
        let child_turn = stopped
            .iter()
            .find(|sp| sp.name == "turn:0" && sp.parent_span_id == Some(agent.span_id))
            .expect("closed child turn emitted");
        assert_eq!(child_turn.start_unix_nano, 100);
        assert_eq!(child_turn.end_unix_nano, 400);
        assert_eq!(child_turn.status, Status::Ok);
    }

    #[test]
    fn antigravity_child_stop_updates_agent_duration_across_multiple_turns() {
        let (_d, s) = store();
        let h = Antigravity;
        apply(
            &s,
            &h.parse(&json!({
                "hookEventName": "SessionStart",
                "conversationId": "root",
                "rootConversationId": "root"
            }))
            .unwrap(),
            10,
        )
        .unwrap();
        apply(
            &s,
            &h.parse(&json!({
                "hookEventName": "SessionStart",
                "conversationId": "child",
                "rootConversationId": "root"
            }))
            .unwrap(),
            100,
        )
        .unwrap();
        apply(
            &s,
            &h.parse(&json!({
                "hookEventName": "PreInvocation",
                "conversationId": "child",
                "rootConversationId": "root",
                "invocationNum": 1
            }))
            .unwrap(),
            150,
        )
        .unwrap();
        let stop1 = apply(
            &s,
            &h.parse(&json!({
                "hookEventName": "Stop",
                "conversationId": "child",
                "rootConversationId": "root",
                "invocationNum": 1,
                "terminationReason": "NO_TOOL_CALL",
                "fullyIdle": true,
                "continuationActive": false
            }))
            .unwrap(),
            300,
        )
        .unwrap();
        let ag1 = stop1.iter().find(|sp| sp.name == "agent:child").unwrap();
        assert_eq!(ag1.start_unix_nano, 100);
        assert_eq!(ag1.end_unix_nano, 300);
        assert_eq!(ag1.status, Status::Ok);

        // Resumed second turn keeps original SessionStart timestamp (100) and advances end to 600.
        apply(
            &s,
            &h.parse(&json!({
                "hookEventName": "PreInvocation",
                "conversationId": "child",
                "rootConversationId": "root",
                "invocationNum": 2
            }))
            .unwrap(),
            400,
        )
        .unwrap();
        let stop2 = apply(
            &s,
            &h.parse(&json!({
                "hookEventName": "Stop",
                "conversationId": "child",
                "rootConversationId": "root",
                "invocationNum": 2,
                "terminationReason": "NO_TOOL_CALL",
                "fullyIdle": true,
                "continuationActive": false
            }))
            .unwrap(),
            600,
        )
        .unwrap();
        let ag2 = stop2.iter().find(|sp| sp.name == "agent:child").unwrap();
        assert_eq!(ag2.start_unix_nano, 100);
        assert_eq!(ag2.end_unix_nano, 600);
        assert_eq!(ag2.status, Status::Ok);
    }

    #[test]
    fn nested_antigravity_subagent_parents_under_its_parent_agent_span() {
        let (_d, s) = store();
        let h = Antigravity;
        apply(
            &s,
            &h.parse(&json!({
                "hookEventName": "SessionStart",
                "conversationId": "root",
                "rootConversationId": "root"
            }))
            .unwrap(),
            10,
        )
        .unwrap();
        let mid_spans = apply(
            &s,
            &h.parse(&json!({
                "hookEventName": "SessionStart",
                "conversationId": "mid",
                "rootConversationId": "root",
                "parentConversationId": "root",
                "agentName": "teamwork_orchestrator"
            }))
            .unwrap(),
            20,
        )
        .unwrap();
        assert_eq!(
            mid_spans[0].parent_span_id,
            Some(SpanId::derive("root", "session"))
        );
        assert!(mid_spans[0]
            .attributes
            .contains(&("gently.agent_type".into(), "teamwork_orchestrator".into())));

        let leaf_spans = apply(
            &s,
            &h.parse(&json!({
                "hookEventName": "SessionStart",
                "conversationId": "leaf",
                "rootConversationId": "root",
                "parentConversationId": "mid",
                "agentName": "research"
            }))
            .unwrap(),
            30,
        )
        .unwrap();
        assert_eq!(
            leaf_spans[0].parent_span_id,
            Some(SpanId::derive("root", "agent:mid")),
            "nested subagent must parent under its parent agent span, not session"
        );
        assert!(leaf_spans[0]
            .attributes
            .contains(&("gently.agent_type".into(), "research".into())));
    }
}
