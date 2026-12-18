//! Unified Namedrop tool dispatch over the `pi` IPC socket.
//!
//! Shares authoritative tool semantics with `crate::mcp` (`CODING_STANDARDS.md §1`)
//! while supporting the `pi` extension's extra ergonomic aliases (`source`, `to`,
//! file-path/grant `context_refs`, `handoff` coordination IDs, `context.decline`).

use super::{ServerContext, lock_mutex, session_snapshot, wake_space, with_runtime};
use crate::{
    Clock, DeliveryAttemptId, IdGenerator, IntegrationToolInvocation, LifecycleRuntime,
    StateNamespace, StateStore, collaboration_executable, execute_context_operation,
    execute_group_operation, execute_handoff_operation, execute_integration_operation,
    execute_lifecycle_operation, execute_message_operation, execute_reminder_operation,
    expand_attempt_reply,
    mcp::{self, ReplyContextDirective},
    message::literal_leading_mentions,
    mux::Mux,
    tool_environment, validate_message_input,
};
use serde::Deserialize;
use serde_json::{Map, Value, json};

/// All unified Namedrop tools dispatched over the `pi` IPC socket.
pub const DISPATCHED_TOOLS: &[&str] = &[
    "namedrop_roster",
    "namedrop_send",
    "namedrop_reply",
    "namedrop_inbox",
    "namedrop_name",
    "namedrop_handoff",
    "namedrop_context",
    "namedrop_remind",
];

#[derive(Deserialize)]
struct ToolParams {
    name: String,
    #[serde(default)]
    arguments: Value,
}

pub(super) fn handle_tool(
    conn_id: u64,
    peer_pid: Option<u32>,
    ctx: &ServerContext,
    request: Value,
) -> Result<Value, String> {
    super::hardening::verify_peer_ownership(ctx, conn_id, peer_pid)?;
    let params: ToolParams =
        serde_json::from_value(request).map_err(|error| format!("invalid tool params: {error}"))?;
    let args = match params.arguments {
        Value::Null => json!({}),
        Value::Object(map) => Value::Object(map),
        _ => return Err("tool arguments must be a JSON object".to_owned()),
    };
    let session = session_snapshot(ctx, conn_id)
        .ok_or_else(|| "connection not registered; send hello first".to_owned())?;
    let space = session.space_id.as_deref();
    let pane = (!session.pane_id.is_empty()).then_some(session.pane_id.as_str());
    let cwd = session.cwd.as_deref();

    match params.name.as_str() {
        "namedrop_roster" => handle_roster(ctx, space, pane, cwd, &args),
        "namedrop_send" => handle_send(ctx, space, pane, cwd, &args),
        "namedrop_reply" => handle_reply(ctx, space, pane, cwd, &args),
        "namedrop_inbox" => handle_inbox(ctx, space, pane, cwd, &args),
        "namedrop_name" => handle_name(conn_id, ctx, space, pane, cwd, &args),
        "namedrop_handoff" => handle_handoff(ctx, space, pane, cwd, &args),
        "namedrop_context" => handle_context(ctx, space, pane, cwd, &args),
        "namedrop_remind" => handle_remind(ctx, space, pane, cwd, &args),
        other => Err(format!("unknown namedrop tool: {other}")),
    }
}

fn str_field<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn action_field(args: &Value) -> Option<&str> {
    args.get("action")
        .or_else(|| args.get("operation"))
        .and_then(Value::as_str)
}

fn strip_router_fields(args: &Value) -> Map<String, Value> {
    let mut map = args.as_object().cloned().unwrap_or_default();
    map.remove("action");
    map.remove("operation");
    map
}

fn handle_roster(
    ctx: &ServerContext,
    space: Option<&str>,
    pane: Option<&str>,
    cwd: Option<&str>,
    args: &Value,
) -> Result<Value, String> {
    let all = args.get("all_sessions").and_then(Value::as_bool) == Some(true)
        || args.get("workspaces").and_then(Value::as_str) == Some("all")
        || args.get("all_workspaces").and_then(Value::as_bool) == Some(true)
        || args.get("all").and_then(Value::as_bool) == Some(true);
    with_runtime(ctx, space, pane, cwd, |runtime| {
        if all {
            return execute_lifecycle_operation(
                "address.list",
                json!({"workspaces": "all"}),
                runtime,
            );
        }
        let addresses = execute_lifecycle_operation("address.list", json!({}), runtime)?;
        let groups = execute_group_operation("group.list", json!({}), runtime)
            .ok()
            .and_then(|value| value.get("groups").cloned())
            .unwrap_or_else(|| json!([]));
        let other_sessions = mcp::read_other_sessions(runtime);
        Ok(json!({
            "addresses": addresses,
            "groups": groups,
            "other_sessions": other_sessions,
        }))
    })
}

fn handle_send(
    ctx: &ServerContext,
    space: Option<&str>,
    pane: Option<&str>,
    cwd: Option<&str>,
    args: &Value,
) -> Result<Value, String> {
    let urgent = args.get("urgent").and_then(Value::as_bool) == Some(true);
    let result = with_runtime(ctx, space, pane, cwd, |runtime| {
        execute_ipc_send(ctx, args, urgent, runtime)
    })?;
    if let Some(space) = space {
        wake_space(ctx, space);
    }
    Ok(result)
}

struct ParsedContextRefs {
    alias_refs: Vec<String>,
    file_paths: Vec<String>,
    grant_ids: Vec<String>,
}

fn parse_send_context_refs(args: &Value) -> ParsedContextRefs {
    let mut parsed = ParsedContextRefs {
        alias_refs: Vec::new(),
        file_paths: Vec::new(),
        grant_ids: Vec::new(),
    };
    let Some(items) = args.get("context_refs").and_then(Value::as_array) else {
        return parsed;
    };
    for raw in items.iter().filter_map(Value::as_str) {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with("context-grant-") {
            parsed.grant_ids.push(trimmed.to_owned());
        } else if trimmed.starts_with('@') {
            parsed.alias_refs.push(trimmed.to_owned());
        } else if trimmed.contains('/') || trimmed.contains('.') {
            parsed.file_paths.push(trimmed.to_owned());
        } else {
            parsed.alias_refs.push(format!("@{trimmed}"));
        }
    }
    parsed
}

fn build_send_source(
    args: &Value,
    raw_body: Option<&str>,
    alias_refs: &[String],
) -> Result<String, String> {
    if let Some(source) = str_field(args, "source") {
        return Ok(if alias_refs.is_empty() {
            source.to_owned()
        } else {
            format!("{source}\n\nContext references: {}", alias_refs.join(" "))
        });
    }
    let recipients = format_recipients(args.get("recipients").or_else(|| args.get("to")))?;
    let body = raw_body.ok_or_else(|| {
        "namedrop_send requires source or (recipients/to + body/message)".to_owned()
    })?;
    let full_body = if alias_refs.is_empty() {
        body.to_owned()
    } else {
        format!("{body}\n\nContext references: {}", alias_refs.join(" "))
    };
    let workspace = str_field(args, "workspace").map(|label| {
        if label.starts_with('#') {
            label.to_owned()
        } else {
            format!("#{label}")
        }
    });
    Ok(match workspace {
        Some(scope) => format!("{scope} {recipients} {full_body}"),
        None => format!("{recipients} {full_body}"),
    })
}

fn resolve_send_coordination<M, C, I>(
    ctx: &ServerContext,
    args: &Value,
    deliverable: &str,
    runtime: &LifecycleRuntime<'_, M, C, I>,
) -> Result<Option<String>, String>
where
    M: Mux,
    C: Clock,
    I: IdGenerator,
{
    if let Some(explicit) = str_field(args, "coordination_id") {
        return Ok(Some(explicit.to_owned()));
    }
    match args.get("handoff") {
        Some(Value::Bool(true)) => {
            let coord = execute_handoff_operation(
                "handoff.begin",
                json!({
                    "request_id": ctx.ids.next_id("ipc-handoff"),
                    "deliverable": deliverable,
                }),
                runtime,
            )?;
            Ok(coord["coordination_id"].as_str().map(str::to_owned))
        }
        Some(Value::String(id)) => {
            let trimmed = id.trim();
            Ok((!trimmed.is_empty()).then(|| trimmed.to_owned()))
        }
        _ => Ok(None),
    }
}

fn execute_ipc_send<M, C, I>(
    ctx: &ServerContext,
    args: &Value,
    urgent: bool,
    runtime: &LifecycleRuntime<'_, M, C, I>,
) -> Result<Value, String>
where
    M: Mux,
    C: Clock,
    I: IdGenerator,
{
    let raw_body = str_field(args, "body").or_else(|| str_field(args, "message"));
    let refs = parse_send_context_refs(args);
    let source = build_send_source(args, raw_body, &refs.alias_refs)?;
    let coordination_id =
        resolve_send_coordination(ctx, args, raw_body.unwrap_or(source.as_str()), runtime)?;

    let request_id =
        str_field(args, "request_id").map_or_else(|| ctx.ids.next_id("ipc-send"), str::to_owned);
    // Peer IPC messages are always authored by the connected Agent Session;
    // never trust a caller-supplied `author_kind` (e.g. `human`).
    let mut map = Map::new();
    map.insert("request_id".to_owned(), Value::String(request_id));
    map.insert("source".to_owned(), Value::String(source));
    map.insert(
        "author_kind".to_owned(),
        Value::String("agent_session".to_owned()),
    );
    if urgent {
        map.insert("urgent".to_owned(), Value::Bool(true));
    }
    for key in ["context", "assignment_id", "expected_revision"] {
        if let Some(value) = args.get(key)
            && !value.is_null()
        {
            map.insert(key.to_owned(), value.clone());
        }
    }
    if let Some(ref coord_id) = coordination_id {
        map.insert(
            "coordination_id".to_owned(),
            Value::String(coord_id.clone()),
        );
    }
    if !map.contains_key("context") && (!refs.file_paths.is_empty() || !refs.grant_ids.is_empty()) {
        let discovered = mcp::discover_runtime_worktree(runtime)?;
        let (capture_git_state, snapshot) =
            mcp::build_diff_context_snapshot(&discovered, &refs.file_paths);
        let mut ctx_val = json!({
            "capture_git_state": capture_git_state,
            "snapshot": snapshot,
        });
        if !refs.grant_ids.is_empty() {
            ctx_val["grant_ids"] = json!(refs.grant_ids);
        }
        map.insert("context".to_owned(), ctx_val);
    }

    let send_input = Value::Object(map);
    validate_message_input("send", send_input.clone())?;
    let mut receipt = execute_message_operation("send", send_input, runtime)?;
    if let Some(coord_id) = coordination_id {
        receipt["coordination_id"] = json!(coord_id);
    }
    Ok(receipt)
}

fn handle_reply(
    ctx: &ServerContext,
    space: Option<&str>,
    pane: Option<&str>,
    cwd: Option<&str>,
    args: &Value,
) -> Result<Value, String> {
    let no_reply = args.get("no_reply").and_then(Value::as_bool) == Some(true)
        || matches!(
            args.get("action").and_then(Value::as_str),
            Some("no_reply" | "complete" | "complete.no-reply")
        );
    let result = if no_reply {
        let attempt_id = str_field(args, "attempt_id")
            .ok_or_else(|| "attempt_id is required for no_reply".to_owned())?;
        with_runtime(ctx, space, pane, cwd, |runtime| {
            let mut result = execute_integration_operation(
                "complete",
                json!({"attempt_id": attempt_id}),
                runtime,
            )?;
            if let Some(reason) = str_field(args, "reason") {
                result["reason"] = json!(reason);
            }
            Ok(result)
        })?
    } else {
        with_runtime(ctx, space, pane, cwd, |runtime| {
            execute_ipc_reply(ctx, space, pane, args, runtime)
        })?
    };
    if let Some(space) = space {
        wake_space(ctx, space);
    }
    Ok(result)
}

fn execute_ipc_reply<M, C, I>(
    ctx: &ServerContext,
    space_id: Option<&str>,
    pane_id: Option<&str>,
    args: &Value,
    runtime: &LifecycleRuntime<'_, M, C, I>,
) -> Result<Value, String>
where
    M: Mux,
    C: Clock,
    I: IdGenerator,
{
    let attempt_id = str_field(args, "attempt_id");
    let has_explicit_source_or_to = str_field(args, "source").is_some() || args.get("to").is_some();

    let raw = if !has_explicit_source_or_to && let Some(attempt_id) = attempt_id {
        let body = str_field(args, "body")
            .or_else(|| str_field(args, "message"))
            .ok_or_else(|| "body is required unless no_reply is true".to_owned())?;
        let envelope = mcp::load_attempt_envelope(runtime, attempt_id)?;
        let mut input = mcp::build_bound_reply_input(&envelope, body, ReplyContextDirective::None)?;
        if let Some(obj) = input.as_object_mut() {
            for key in [
                "reply_all",
                "context",
                "request_context",
                "decline_context_request",
                "work_outcome",
                "blocked_reason",
                "waiting_on_assignment_id",
            ] {
                if let Some(value) = args.get(key)
                    && !value.is_null()
                {
                    obj.insert(key.to_owned(), value.clone());
                }
            }
        }
        input
    } else {
        build_reply_input(ctx, space_id, pane_id, args)?
    };

    let input = expand_attempt_reply(raw, Some(&ctx.state))?;
    validate_message_input("reply", input.clone())?;
    execute_message_operation("reply", input, runtime)
}

fn build_reply_input(
    ctx: &ServerContext,
    space_id: Option<&str>,
    pane_id: Option<&str>,
    args: &Value,
) -> Result<Value, String> {
    let attempt_id = str_field(args, "attempt_id");
    let source = if let Some(source) = args
        .get("source")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        source.to_owned()
    } else {
        let body = args
            .get("body")
            .or_else(|| args.get("message"))
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| "namedrop_reply requires source or body/message".to_owned())?;
        if let Some(to) = args.get("to") {
            format!("{} {body}", format_recipients(Some(to))?)
        } else if let (Some(space), Some(pane), Some(attempt)) = (space_id, pane_id, attempt_id) {
            let sender = lookup_attempt_sender(ctx, space, pane, attempt).ok_or_else(|| {
                "namedrop_reply could not determine sender alias; pass source or to".to_owned()
            })?;
            format!("@{sender} {}", literal_leading_mentions(body))
        } else {
            return Err("namedrop_reply requires source or to".to_owned());
        }
    };

    let mut map = Map::new();
    map.insert("source".to_owned(), Value::String(source));
    if let Some(request_id) = str_field(args, "request_id") {
        map.insert(
            "request_id".to_owned(),
            Value::String(request_id.to_owned()),
        );
    } else if attempt_id.is_none() {
        map.insert(
            "request_id".to_owned(),
            Value::String(ctx.ids.next_id("ipc-reply")),
        );
    }
    // Peer IPC replies are always authored by the connected Agent Session;
    // never trust a caller-supplied `author_kind` (e.g. `human`).
    map.insert(
        "author_kind".to_owned(),
        Value::String("agent_session".to_owned()),
    );
    for key in [
        "in_reply_to",
        "reply_all",
        "attempt_id",
        "context",
        "request_context",
        "decline_context_request",
        "coordination_id",
        "assignment_id",
        "expected_revision",
        "work_outcome",
        "blocked_reason",
        "waiting_on_assignment_id",
    ] {
        if let Some(value) = args.get(key)
            && !value.is_null()
        {
            map.insert(key.to_owned(), value.clone());
        }
    }
    Ok(Value::Object(map))
}

fn lookup_attempt_sender(
    ctx: &ServerContext,
    space_id: &str,
    pane_id: &str,
    attempt_id: &str,
) -> Option<String> {
    let namespace = StateNamespace::for_space(ctx.endpoint.key.as_str(), space_id);
    let executable = collaboration_executable().unwrap_or_else(|_| "namedrop".to_owned());
    let tool = IntegrationToolInvocation::new(
        executable,
        tool_environment(&ctx.state, &ctx.endpoint.key, space_id, pane_id),
    );
    let mut store = StateStore::open_read_only(&ctx.state).ok()??;
    store
        .transaction(|tx| {
            let envelope =
                tx.delivery_envelope(&namespace, &DeliveryAttemptId::new(attempt_id), tool)?;
            Ok(envelope.control.sender.alias)
        })
        .ok()
}

pub(super) fn format_recipients(value: Option<&Value>) -> Result<String, String> {
    let normalize = |token: &str| -> Option<String> {
        let trimmed = token.trim();
        if trimmed.is_empty() {
            return None;
        }
        Some(if trimmed.starts_with('@') || trimmed.starts_with('#') {
            trimmed.to_owned()
        } else {
            format!("@{trimmed}")
        })
    };
    let tokens: Vec<String> = match value {
        Some(Value::String(raw)) => raw.split_whitespace().filter_map(normalize).collect(),
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .filter_map(normalize)
            .collect(),
        _ => Vec::new(),
    };
    if tokens.is_empty() {
        return Err("at least one recipient is required".to_owned());
    }
    Ok(tokens.join(" "))
}

fn handle_inbox(
    ctx: &ServerContext,
    space: Option<&str>,
    pane: Option<&str>,
    cwd: Option<&str>,
    args: &Value,
) -> Result<Value, String> {
    let action = args.get("action").and_then(Value::as_str);
    if action == Some("ack") || (action.is_none() && str_field(args, "attempt_id").is_some()) {
        let attempt_id = str_field(args, "attempt_id")
            .ok_or_else(|| "attempt_id is required for ack".to_owned())?;
        return with_runtime(ctx, space, pane, cwd, |runtime| {
            execute_integration_operation("ack", json!({"attempt_id": attempt_id}), runtime)
        });
    }
    let include_settled = args.get("include_settled").and_then(Value::as_bool) == Some(true);
    with_runtime(ctx, space, pane, cwd, |runtime| {
        mcp::execute_unified_inbox(include_settled, runtime)
    })
}

fn handle_name(
    conn_id: u64,
    ctx: &ServerContext,
    space: Option<&str>,
    pane: Option<&str>,
    cwd: Option<&str>,
    args: &Value,
) -> Result<Value, String> {
    let (operation, payload, pane_override) = build_name_operation(args)?;
    let target_pane = pane_override.as_deref().or(pane);
    let result = with_runtime(ctx, space, target_pane, cwd, |runtime| {
        execute_lifecycle_operation(operation, payload, runtime)
    })?;
    let named_self = pane_override.is_none() || pane_override.as_deref() == pane;
    if operation == "name"
        && named_self
        && let Some(new_alias) = result
            .get("alias")
            .or_else(|| result.pointer("/address/alias"))
            .and_then(Value::as_str)
            .map(str::to_owned)
    {
        let mut hub = lock_mutex(&ctx.hub);
        if let Some(entry) = hub.sessions.get_mut(&conn_id) {
            entry.alias = Some(new_alias);
        }
    }
    Ok(result)
}

fn build_name_operation(args: &Value) -> Result<(&'static str, Value, Option<String>), String> {
    let op = match action_field(args) {
        Some("name") | None => {
            if args.get("alias").is_none()
                && args.get("address_id").is_some()
                && args.get("description").is_some()
            {
                "address.persona"
            } else {
                "name"
            }
        }
        Some("persona" | "address.persona") => "address.persona",
        Some("rename" | "address.rename") => "address.rename",
        Some("unbind" | "address.unbind") => "address.unbind",
        Some("retire" | "address.retire") => "address.retire",
        Some("remove" | "address.remove") => "address.remove",
        Some("release_alias" | "address.release-alias") => "address.release-alias",
        Some(other) => return Err(format!("unsupported namedrop_name action: {other}")),
    };
    let mut map = strip_router_fields(args);
    let pane_override = if op == "name" {
        map.remove("pane_id")
            .and_then(|v| v.as_str().map(str::trim).map(str::to_owned))
            .filter(|s| !s.is_empty())
    } else {
        None
    };
    Ok((op, Value::Object(map), pane_override))
}

#[derive(Clone, Copy)]
enum HandoffAction {
    Status,
    Results,
    Preview,
    Begin,
    Resolve,
    Adopt,
}

impl HandoffAction {
    fn parse(args: &Value) -> Result<Self, String> {
        match action_field(args) {
            Some("status" | "handoff.status") => Ok(Self::Status),
            Some("results" | "handoff.results") => Ok(Self::Results),
            Some("preview" | "handoff.preview") => Ok(Self::Preview),
            Some("begin" | "handoff.begin") => Ok(Self::Begin),
            Some("resolve" | "handoff.resolve") => Ok(Self::Resolve),
            Some("adopt" | "handoff.adopt") => Ok(Self::Adopt),
            Some(other) => Err(format!("unsupported namedrop_handoff action: {other}")),
            None if args.get("deliverable").is_some() => Ok(Self::Begin),
            None if args.get("outcome").is_some() || args.get("resolution").is_some() => {
                Ok(Self::Resolve)
            }
            None if args.get("source").is_some() => Ok(Self::Preview),
            None if args.get("message_id").is_some()
                || args.get("coordination_id").is_some()
                || args.get("handoff_id").is_some() =>
            {
                Ok(Self::Results)
            }
            None => Ok(Self::Status),
        }
    }
}

fn handle_handoff(
    ctx: &ServerContext,
    space: Option<&str>,
    pane: Option<&str>,
    cwd: Option<&str>,
    args: &Value,
) -> Result<Value, String> {
    let action = HandoffAction::parse(args)?;
    with_runtime(ctx, space, pane, cwd, |runtime| match action {
        HandoffAction::Preview => handoff_preview(args, runtime),
        HandoffAction::Begin => handoff_begin(ctx, args, runtime),
        HandoffAction::Status => handoff_status(args, runtime),
        HandoffAction::Results => handoff_results(args, runtime),
        HandoffAction::Resolve => handoff_resolve(ctx, args, runtime),
        HandoffAction::Adopt => handoff_adopt(ctx, args, runtime),
    })
}

fn handoff_preview<M, C, I>(
    args: &Value,
    runtime: &LifecycleRuntime<'_, M, C, I>,
) -> Result<Value, String>
where
    M: Mux,
    C: Clock,
    I: IdGenerator,
{
    let source = str_field(args, "source")
        .or_else(|| str_field(args, "body"))
        .ok_or_else(|| "body (authored send source) is required for preview".to_owned())?;
    let mut payload = json!({ "source": source });
    for key in ["mode", "context"] {
        if let Some(value) = args.get(key)
            && !value.is_null()
        {
            payload[key] = value.clone();
        }
    }
    execute_handoff_operation("handoff.preview", payload, runtime)
}

fn handoff_begin<M, C, I>(
    ctx: &ServerContext,
    args: &Value,
    runtime: &LifecycleRuntime<'_, M, C, I>,
) -> Result<Value, String>
where
    M: Mux,
    C: Clock,
    I: IdGenerator,
{
    let deliverable = str_field(args, "deliverable")
        .or_else(|| str_field(args, "body"))
        .ok_or_else(|| "body (deliverable) is required for begin".to_owned())?;
    let request_id =
        str_field(args, "request_id").map_or_else(|| ctx.ids.next_id("ipc-handoff"), str::to_owned);
    execute_handoff_operation(
        "handoff.begin",
        json!({
            "request_id": request_id,
            "deliverable": deliverable,
        }),
        runtime,
    )
}

fn handoff_status<M, C, I>(
    args: &Value,
    runtime: &LifecycleRuntime<'_, M, C, I>,
) -> Result<Value, String>
where
    M: Mux,
    C: Clock,
    I: IdGenerator,
{
    let mut payload = Map::new();
    for key in ["include_completed", "limit", "offset"] {
        if let Some(value) = args.get(key)
            && !value.is_null()
        {
            payload.insert(key.to_owned(), value.clone());
        }
    }
    execute_handoff_operation("handoff.status", Value::Object(payload), runtime)
}

fn handoff_results<M, C, I>(
    args: &Value,
    runtime: &LifecycleRuntime<'_, M, C, I>,
) -> Result<Value, String>
where
    M: Mux,
    C: Clock,
    I: IdGenerator,
{
    if let Some(msg_id) = str_field(args, "message_id") {
        return execute_handoff_operation(
            "handoff.results",
            json!({ "message_id": msg_id }),
            runtime,
        );
    }
    if let Some(coord_id) = str_field(args, "coordination_id") {
        return execute_handoff_operation(
            "handoff.results",
            json!({ "coordination_id": coord_id }),
            runtime,
        );
    }
    match str_field(args, "handoff_id") {
        None => execute_handoff_operation("handoff.status", json!({}), runtime),
        Some(id) => mcp::resolve_handoff_results_by_id(id, runtime),
    }
}

fn handoff_resolve<M, C, I>(
    ctx: &ServerContext,
    args: &Value,
    runtime: &LifecycleRuntime<'_, M, C, I>,
) -> Result<Value, String>
where
    M: Mux,
    C: Clock,
    I: IdGenerator,
{
    let coord_id = str_field(args, "coordination_id")
        .or_else(|| str_field(args, "handoff_id"))
        .ok_or_else(|| "handoff_id is required for resolve".to_owned())?;
    let outcome = str_field(args, "outcome")
        .or_else(|| str_field(args, "resolution"))
        .unwrap_or("completed");
    let report = str_field(args, "report")
        .or_else(|| str_field(args, "body"))
        .ok_or_else(|| "body (consolidated report) is required for resolve".to_owned())?;
    let request_id =
        str_field(args, "request_id").map_or_else(|| ctx.ids.next_id("ipc-resolve"), str::to_owned);
    let mut payload = json!({
        "request_id": request_id,
        "coordination_id": coord_id,
        "outcome": outcome,
        "report": report,
    });
    if outcome == "completed" {
        if let Some(reconciled) = args.get("reconciled_assignments")
            && !reconciled.is_null()
        {
            payload["reconciled_assignments"] = reconciled.clone();
        } else {
            payload["reconciled_assignments"] =
                json!(mcp::collect_reconciled_assignments(runtime, coord_id));
        }
    } else {
        let reason = str_field(args, "reason").unwrap_or(report);
        payload["reason"] = json!(reason);
    }
    execute_handoff_operation("handoff.resolve", payload, runtime)
}

fn handoff_adopt<M, C, I>(
    ctx: &ServerContext,
    args: &Value,
    runtime: &LifecycleRuntime<'_, M, C, I>,
) -> Result<Value, String>
where
    M: Mux,
    C: Clock,
    I: IdGenerator,
{
    let coord_id = str_field(args, "coordination_id")
        .or_else(|| str_field(args, "handoff_id"))
        .ok_or_else(|| "handoff_id is required for adopt".to_owned())?;
    let request_id =
        str_field(args, "request_id").map_or_else(|| ctx.ids.next_id("ipc-adopt"), str::to_owned);
    execute_handoff_operation(
        "handoff.adopt",
        json!({
            "request_id": request_id,
            "coordination_id": coord_id,
        }),
        runtime,
    )
}

#[derive(Clone, Copy)]
enum ContextAction {
    List,
    Grant,
    Request,
    Read,
    Decline,
}

impl ContextAction {
    fn parse(args: &Value) -> Result<Self, String> {
        match action_field(args) {
            Some("list" | "inspect" | "context.inspect") => Ok(Self::List),
            Some("grant" | "publish" | "snapshot.publish") => Ok(Self::Grant),
            Some("request") => Ok(Self::Request),
            Some("read" | "context.read") => Ok(Self::Read),
            Some("decline") => Ok(Self::Decline),
            Some("revoke" | "context.revoke") => Err(
                "context.revoke is a human-only CLI operation; run `namedrop context revoke`"
                    .to_owned(),
            ),
            Some(other) => Err(format!(
                "unsupported namedrop_context action `{other}`; expected list, inspect, grant, publish, request, read, or decline"
            )),
            None if args.get("snapshot").is_some() => Ok(Self::Grant),
            None if args.get("selection").is_some() || str_field(args, "grant_id").is_some() => {
                Ok(Self::Read)
            }
            None => Ok(Self::List),
        }
    }
}

fn parse_paths(args: &Value) -> Vec<String> {
    args.get("paths")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

fn handle_context(
    ctx: &ServerContext,
    space: Option<&str>,
    pane: Option<&str>,
    cwd: Option<&str>,
    args: &Value,
) -> Result<Value, String> {
    let action = ContextAction::parse(args)?;
    let paths = parse_paths(args);
    let result = with_runtime(ctx, space, pane, cwd, |runtime| match action {
        ContextAction::List => context_list(args, runtime),
        ContextAction::Grant => context_grant(args, &paths, runtime),
        ContextAction::Request => context_request(args, &paths, runtime),
        ContextAction::Decline => context_decline(args, runtime),
        ContextAction::Read => context_read(args, &paths, runtime),
    })?;
    if matches!(action, ContextAction::Request | ContextAction::Decline)
        && let Some(space) = space
    {
        wake_space(ctx, space);
    }
    Ok(result)
}

fn context_list<M, C, I>(
    args: &Value,
    runtime: &LifecycleRuntime<'_, M, C, I>,
) -> Result<Value, String>
where
    M: Mux,
    C: Clock,
    I: IdGenerator,
{
    if args.get("thread_id").is_some() || args.get("message_id").is_some() {
        return execute_context_operation(
            "context.inspect",
            Value::Object(strip_router_fields(args)),
            runtime,
        );
    }
    if let Some(attempt_id) = str_field(args, "attempt_id") {
        return mcp::context_list_attempt(attempt_id, str_field(args, "target"), runtime);
    }
    if let Some(target) = str_field(args, "target") {
        return execute_context_operation(
            "context.inspect",
            json!({ "thread_id": target }),
            runtime,
        );
    }
    mcp::context_list_inbox(runtime)
}

fn context_grant<M, C, I>(
    args: &Value,
    paths: &[String],
    runtime: &LifecycleRuntime<'_, M, C, I>,
) -> Result<Value, String>
where
    M: Mux,
    C: Clock,
    I: IdGenerator,
{
    if args.get("snapshot").is_some() {
        return execute_context_operation(
            "snapshot.publish",
            Value::Object(strip_router_fields(args)),
            runtime,
        );
    }
    let discovered = mcp::discover_runtime_worktree(runtime)?;
    let (capture_git_state, snapshot) = mcp::build_diff_context_snapshot(&discovered, paths);
    if let Some(grant_id) = str_field(args, "grant_id") {
        return execute_context_operation(
            "snapshot.publish",
            json!({
                "grant_ids": [grant_id],
                "capture_git_state": capture_git_state,
                "snapshot": snapshot,
            }),
            runtime,
        );
    }
    let attempt_id = str_field(args, "attempt_id").ok_or_else(|| {
        "grant/publish requires either grant_id (to fulfill a request) or attempt_id".to_owned()
    })?;
    let envelope = mcp::load_attempt_envelope(runtime, attempt_id)?;
    let grantee = match str_field(args, "target") {
        Some(target) => mcp::resolve_address_id(runtime, &discovered, target)?,
        None => envelope.control.sender.address_id.as_str().to_owned(),
    };
    execute_context_operation(
        "snapshot.publish",
        json!({
            "thread_id": envelope.control.thread_id,
            "grantee_address_ids": [grantee],
            "capture_git_state": capture_git_state,
            "snapshot": snapshot,
        }),
        runtime,
    )
}

fn context_request<M, C, I>(
    args: &Value,
    paths: &[String],
    runtime: &LifecycleRuntime<'_, M, C, I>,
) -> Result<Value, String>
where
    M: Mux,
    C: Clock,
    I: IdGenerator,
{
    let attempt_id = str_field(args, "attempt_id")
        .ok_or_else(|| "attempt_id is required to request context from a sender".to_owned())?;
    let envelope = mcp::load_attempt_envelope(runtime, attempt_id)?;
    let body = if paths.is_empty() {
        "Please share your working context for this request.".to_owned()
    } else {
        format!(
            "Please share your working context for: {}.",
            paths.join(", ")
        )
    };
    let reply_input =
        mcp::build_bound_reply_input(&envelope, &body, ReplyContextDirective::RequestContext)?;
    let expanded = expand_attempt_reply(reply_input, Some(runtime.state_directory))?;
    validate_message_input("reply", expanded.clone())?;
    execute_message_operation("reply", expanded, runtime)
}

fn context_decline<M, C, I>(
    args: &Value,
    runtime: &LifecycleRuntime<'_, M, C, I>,
) -> Result<Value, String>
where
    M: Mux,
    C: Clock,
    I: IdGenerator,
{
    let attempt_id = str_field(args, "attempt_id")
        .ok_or_else(|| "attempt_id is required to decline a context request".to_owned())?;
    let envelope = mcp::load_attempt_envelope(runtime, attempt_id)?;
    let grant_id = str_field(args, "grant_id")
        .map(str::to_owned)
        .or_else(|| {
            envelope
                .control
                .context_request
                .as_ref()
                .map(|req| req.grant_id.as_str().to_owned())
        })
        .ok_or_else(|| {
            "grant_id is required (or envelope must carry a pending context_request)".to_owned()
        })?;
    let reply_input = mcp::build_bound_reply_input(
        &envelope,
        "Declining the context request for this turn.",
        ReplyContextDirective::DeclineContextRequest(&grant_id),
    )?;
    let expanded = expand_attempt_reply(reply_input, Some(runtime.state_directory))?;
    validate_message_input("reply", expanded.clone())?;
    execute_message_operation("reply", expanded, runtime)
}

fn context_read<M, C, I>(
    args: &Value,
    paths: &[String],
    runtime: &LifecycleRuntime<'_, M, C, I>,
) -> Result<Value, String>
where
    M: Mux,
    C: Clock,
    I: IdGenerator,
{
    if args.get("selection").is_some() {
        return execute_context_operation(
            "context.read",
            Value::Object(strip_router_fields(args)),
            runtime,
        );
    }
    let grant_id =
        str_field(args, "grant_id").ok_or_else(|| "grant_id is required for read".to_owned())?;
    if paths.is_empty() {
        return execute_context_operation(
            "context.read",
            json!({
                "grant_id": grant_id,
                "selection": { "kind": "snapshot" },
            }),
            runtime,
        );
    }
    mcp::read_context_paths(grant_id, paths, runtime)
}

#[derive(Clone, Copy)]
enum RemindAction {
    Set,
    List,
    Cancel,
}

impl RemindAction {
    fn parse(args: &Value) -> Result<Self, String> {
        match action_field(args) {
            Some("set" | "reminder.set") => Ok(Self::Set),
            Some("list" | "reminder.list") => Ok(Self::List),
            Some("cancel" | "reminder.cancel") => Ok(Self::Cancel),
            Some(other) => Err(format!("unsupported namedrop_remind action: {other}")),
            None if str_field(args, "reminder_id").is_some() => Ok(Self::Cancel),
            None if str_field(args, "message").is_some() || str_field(args, "body").is_some() => {
                Ok(Self::Set)
            }
            None => Ok(Self::List),
        }
    }
}

fn handle_remind(
    ctx: &ServerContext,
    space: Option<&str>,
    pane: Option<&str>,
    cwd: Option<&str>,
    args: &Value,
) -> Result<Value, String> {
    let action = RemindAction::parse(args)?;
    with_runtime(ctx, space, pane, cwd, |runtime| match action {
        RemindAction::List => execute_reminder_operation("reminder.list", json!({}), runtime),
        RemindAction::Cancel => {
            let reminder_id = str_field(args, "reminder_id")
                .ok_or_else(|| "reminder_id is required for action=cancel".to_owned())?;
            execute_reminder_operation(
                "reminder.cancel",
                json!({ "reminder_id": reminder_id }),
                runtime,
            )
        }
        RemindAction::Set => remind_set(ctx, args, runtime),
    })
}

fn remind_set<M, C, I>(
    ctx: &ServerContext,
    args: &Value,
    runtime: &LifecycleRuntime<'_, M, C, I>,
) -> Result<Value, String>
where
    M: Mux,
    C: Clock,
    I: IdGenerator,
{
    let message = str_field(args, "message")
        .or_else(|| str_field(args, "body"))
        .ok_or_else(|| "message is required for action=set".to_owned())?;
    let request_id = str_field(args, "request_id")
        .map_or_else(|| ctx.ids.next_id("ipc-reminder"), str::to_owned);
    let mut payload = json!({
        "body": message,
        "request_id": request_id,
    });
    let raw_in = str_field(args, "in");
    let raw_at = str_field(args, "at");
    let delay_seconds = args.get("delay_seconds").and_then(Value::as_u64);
    let at_unix_ms = args.get("at_unix_ms").and_then(Value::as_u64);
    match (raw_in, raw_at, delay_seconds, at_unix_ms) {
        (Some(in_str), None, None, None) => {
            payload["in"] = json!(in_str);
        }
        (None, Some(at_str), None, None) => {
            payload["at"] = json!(at_str);
        }
        (None, None, Some(seconds), None) => {
            payload["in"] = json!(format!("{seconds}s"));
        }
        (None, None, None, Some(at_ms)) => {
            payload["at"] = json!(mcp::unix_ms_to_rfc3339(at_ms)?);
        }
        _ => {
            return Err(
                "action=set requires exactly one of delay_seconds, at_unix_ms, in, or at"
                    .to_owned(),
            );
        }
    }
    if let Some(in_reply_to) = str_field(args, "in_reply_to") {
        payload["in_reply_to"] = json!(in_reply_to);
    } else if let Some(attempt_id) = str_field(args, "attempt_id") {
        let message_id = mcp::lookup_attempt_message_id(runtime.state_directory, attempt_id)?;
        payload["in_reply_to"] = json!(message_id);
    }
    if ctx.mux.is_none() {
        let _ = crate::reminder::ensure_clock(
            runtime.state_directory,
            Some(runtime.session_socket_id),
            crate::daemon::Starter::Caller,
        );
    }
    execute_reminder_operation("reminder.set", payload, runtime)
}
