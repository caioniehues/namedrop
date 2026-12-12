//! Built-in zero-dependency JSON-RPC 2.0 stdio MCP server (`namedrop mcp`).
//!
//! Speaks Model Context Protocol (`2024-11-05`) over line-delimited JSON on
//! stdin/stdout. Never writes diagnostics to stdout (only JSON-RPC responses);
//! any transport diagnostics go to stderr.

use crate::{
    AgentConfigDirectories, AgentRuntime, AgentSessionId, Clock, DeliveryAttemptId,
    DeliveryEnvelope, IdGenerator, InheritedDirectories, IntegrationToolInvocation,
    LifecycleRuntime, PaneAddressId, ProcessIds, SpaceId, StateStore, SystemClock,
    agy_hook::{UrgentDelivery, enqueue_urgent},
    final_reply::{TrackedOutcome, split_outcome_trailer},
    mux::{
        Budget, Endpoint, Mux,
        home::{self, Flags, Home, Inherited, ThisProcess},
    },
    status_queue::{self, Marker},
};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::{
    env,
    io::{self, BufRead, Write},
    path::{Path, PathBuf},
    process::ExitCode,
    sync::Arc,
};

const MCP_PROTOCOL_VERSION: &str = "2024-11-05";

const JSONRPC_PARSE_ERROR: i64 = -32700;
const JSONRPC_INVALID_REQUEST: i64 = -32600;
const JSONRPC_METHOD_NOT_FOUND: i64 = -32601;
const JSONRPC_INVALID_PARAMS: i64 = -32602;

/// Execution context for the MCP server. In production (`run_stdio`),
/// `McpContext::from_env` resolves Rex from `--endpoint` / `$REX_BLOCK` /
/// `$ANTIGRAVITY_CONVERSATION_ID`; tests inject a `FakeMux` via `with_mux`.
#[derive(Clone)]
pub struct McpContext {
    pub state_directory: PathBuf,
    pub endpoint: Option<String>,
    pub space: Option<String>,
    pub pane: Option<String>,
    pub cwd: PathBuf,
    pub home_directory: Option<PathBuf>,
    pub conversation_id: Option<String>,
    pub mux: Option<Arc<dyn Mux>>,
}

impl McpContext {
    /// Discover state directory, Rex endpoint/space/pane, and conversation ID
    /// from the live environment (`$REX_BLOCK`, `$ANTIGRAVITY_CONVERSATION_ID`,
    /// `$PI_SESSION_ID`, `$NAMEDROP_*`).
    pub fn from_env(state: &Path, endpoint: Option<&str>) -> Self {
        let cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let home_directory = env::var_os("HOME")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from);
        let agy_cid = env_non_empty("ANTIGRAVITY_CONVERSATION_ID");
        let pi_sid = env_non_empty("PI_SESSION_ID");
        let (conversation_id, detected_runtime) = match (agy_cid, pi_sid) {
            (Some(cid), _) => (Some(cid), Some(AgentRuntime::Agy)),
            (None, Some(sid)) => (Some(sid), Some(AgentRuntime::Pi)),
            (None, None) => (None, None),
        };

        let flags = Flags {
            endpoint,
            space: None,
            pane: None,
            plugin_state: Some(state),
        };
        let resolved = home::resolve(&flags, &ThisProcess).ok();
        let (resolved_endpoint, resolved_space, resolved_pane) = match resolved {
            Some(Home::Rex(place)) => {
                if let (Some(cid), Some(agent_rt)) = (&conversation_id, detected_runtime) {
                    let _ = place.bind(
                        state,
                        &AgentSessionId::new(cid),
                        agent_rt,
                        &crate::mux::processes::ThisMachine,
                        SystemClock.now_unix_ms(),
                    );
                }
                (
                    Some(place.endpoint.key),
                    place.space.map(|s| s.as_str().to_owned()),
                    place.pane.map(|p| p.as_str().to_owned()),
                )
            }
            None => (
                endpoint.map(str::to_owned),
                env_non_empty("NAMEDROP_SPACE_ID"),
                env_non_empty("NAMEDROP_PANE_ID").or_else(|| env_non_empty("REX_BLOCK")),
            ),
        };

        Self {
            state_directory: state.to_path_buf(),
            endpoint: resolved_endpoint,
            space: resolved_space,
            pane: resolved_pane,
            cwd,
            home_directory,
            conversation_id,
            mux: None,
        }
    }

    /// Construct a context backed by an explicit multiplexer (e.g. `FakeMux`
    /// in unit/integration tests).
    pub fn with_mux(
        state_directory: PathBuf,
        endpoint: impl Into<String>,
        space: Option<String>,
        pane: Option<String>,
        cwd: PathBuf,
        mux: Arc<dyn Mux>,
    ) -> Self {
        Self {
            state_directory,
            endpoint: Some(endpoint.into()),
            space,
            pane,
            cwd,
            home_directory: None,
            conversation_id: None,
            mux: Some(mux),
        }
    }

    fn with_runtime<T>(
        &self,
        pane_override: Option<&str>,
        action: impl FnOnce(
            &LifecycleRuntime<'_, Arc<dyn Mux>, SystemClock, ProcessIds>,
        ) -> Result<T, String>,
    ) -> Result<T, String> {
        let clock = SystemClock;
        let ids = ProcessIds::default();

        if let Some(mux) = &self.mux {
            let endpoint_key = self
                .endpoint
                .clone()
                .unwrap_or_else(|| mux.endpoint().key.clone());
            let mut space = self.space.clone();
            let mut pane = pane_override
                .map(str::to_owned)
                .or_else(|| self.pane.clone());
            if (space.is_none() || pane.is_none())
                && let Some(cid) = self.conversation_id.as_deref()
                && let Some((found_space, found_pane)) = crate::locate_agent_session_pane(mux, cid)
            {
                if space.is_none() {
                    space = Some(found_space);
                }
                if pane.is_none() {
                    pane = Some(found_pane);
                }
            }
            let runtime = LifecycleRuntime {
                state_directory: &self.state_directory,
                home_directory: self.home_directory.as_deref(),
                agent_config: AgentConfigDirectories::default(),
                cwd: &self.cwd,
                workspace_id: space.as_deref(),
                current_pane_id: pane.as_deref(),
                session_socket_id: &endpoint_key,
                mux,
                clock: &clock,
                ids: &ids,
            };
            return action(&runtime);
        }

        let inherited: &dyn Inherited = &ThisProcess;
        let flags = Flags {
            endpoint: self.endpoint.as_deref(),
            space: self.space.as_deref(),
            pane: pane_override.or(self.pane.as_deref()),
            plugin_state: Some(&self.state_directory),
        };
        let Home::Rex(place) = home::resolve(&flags, inherited)?;
        let _ = crate::rex_bridge::ensure(&self.state_directory, &place.endpoint);
        let mux = crate::mux::connect_inherited(
            &self.state_directory,
            &place.endpoint,
            Budget::ADAPTER_DEFAULT,
            Arc::default(),
            inherited,
        )
        .map_err(|error| error.to_string())?;

        let mut space = place.space.map(|s| s.as_str().to_owned());
        let mut pane = place.pane.map(|p| p.as_str().to_owned());
        if (space.is_none() || pane.is_none())
            && let Some(cid) = self.conversation_id.as_deref()
            && let Some((found_space, found_pane)) = crate::locate_agent_session_pane(&mux, cid)
        {
            if space.is_none() {
                space = Some(found_space);
            }
            if pane.is_none() {
                pane = Some(found_pane);
            }
        }
        let directories = InheritedDirectories::from_environment();
        let home_dir = self
            .home_directory
            .as_deref()
            .or_else(|| directories.home());
        let runtime = LifecycleRuntime {
            state_directory: &self.state_directory,
            home_directory: home_dir,
            agent_config: directories.agent_config(),
            cwd: &self.cwd,
            workspace_id: space.as_deref(),
            current_pane_id: pane.as_deref(),
            session_socket_id: &place.endpoint.key,
            mux: &mux,
            clock: &clock,
            ids: &ids,
        };
        action(&runtime)
    }
}

/// Run the stdio JSON-RPC 2.0 MCP server until stdin closes.
pub fn run_stdio(state: &Path, endpoint: Option<&str>) -> ExitCode {
    let ctx = McpContext::from_env(state, endpoint);
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut reader = io::BufReader::new(stdin.lock());
    let mut writer = io::BufWriter::new(stdout.lock());
    let mut line = String::new();

    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => return ExitCode::SUCCESS,
            Ok(_) => {
                if let Some(response) = handle_message(&line, &ctx) {
                    let serialized = match serde_json::to_string(&response) {
                        Ok(text) => text,
                        Err(error) => {
                            eprintln!("namedrop mcp serialization error: {error}");
                            continue;
                        }
                    };
                    if writeln!(writer, "{serialized}").is_err() || writer.flush().is_err() {
                        return ExitCode::SUCCESS;
                    }
                }
            }
            Err(error) => {
                eprintln!("namedrop mcp stdin read error: {error}");
                return ExitCode::from(1);
            }
        }
    }
}

/// Process one line of JSON-RPC 2.0 input and return the response object, or
/// `None` for blank lines and notifications (messages without an `"id"`).
pub fn handle_message(line: &str, ctx: &McpContext) -> Option<Value> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    let parsed: Value = match serde_json::from_str(trimmed) {
        Ok(value) => value,
        Err(error) => {
            return Some(jsonrpc_error(
                Value::Null,
                JSONRPC_PARSE_ERROR,
                format!("Parse error: {error}"),
            ));
        }
    };
    let Some(obj) = parsed.as_object() else {
        return Some(jsonrpc_error(
            Value::Null,
            JSONRPC_INVALID_REQUEST,
            "Invalid Request: expected JSON object",
        ));
    };
    let id = obj.get("id").cloned();
    let Some(method) = obj.get("method").and_then(Value::as_str) else {
        return Some(jsonrpc_error(
            id.unwrap_or(Value::Null),
            JSONRPC_INVALID_REQUEST,
            "Invalid Request: missing string method",
        ));
    };

    // JSON-RPC 2.0 notifications have no `id` and must receive no response.
    let id = id?;

    let params = obj.get("params").cloned().unwrap_or_else(|| json!({}));

    match method {
        "initialize" => Some(jsonrpc_result(
            id,
            json!({
                "protocolVersion": MCP_PROTOCOL_VERSION,
                "capabilities": {
                    "tools": {}
                },
                "serverInfo": {
                    "name": "namedrop",
                    "version": env!("CARGO_PKG_VERSION")
                }
            }),
        )),
        "ping" => Some(jsonrpc_result(id, json!({}))),
        "tools/list" => Some(jsonrpc_result(
            id,
            json!({
                "tools": tool_definitions()
            }),
        )),
        "tools/call" => Some(handle_tools_call(id, params, ctx)),
        other => Some(jsonrpc_error(
            id,
            JSONRPC_METHOD_NOT_FOUND,
            format!("Method not found: {other}"),
        )),
    }
}

/// Return the exact 8 unified Namedrop MCP tool definitions with JSON Schemas.
pub fn tool_definitions() -> Vec<Value> {
    vec![
        json!({
            "name": "namedrop_roster",
            "description": "List named panes (agents and terminals), aliases, runtimes, personas, readiness states, groups, and other Rex sessions.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "all_sessions": {
                        "type": "boolean",
                        "description": "When true, list named panes and groups across all activated Rex sessions on this server."
                    }
                }
            }
        }),
        json!({
            "name": "namedrop_send",
            "description": "Send a message to one or more @alias, #session @alias, #all, @group, or @terminal recipients.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "required": ["recipients", "body"],
                "properties": {
                    "recipients": {
                        "type": "array",
                        "minItems": 1,
                        "items": { "type": "string", "minLength": 1 },
                        "description": "Target recipients such as @reviewer, #backend @api, #all @reviewer, @team, or @shell."
                    },
                    "body": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Message body text to send."
                    },
                    "urgent": {
                        "type": "boolean",
                        "description": "When true, queue an immediate mid-turn urgent interrupt for active recipients. Reserve for genuinely time-sensitive interrupts."
                    },
                    "context_refs": {
                        "type": "array",
                        "items": { "type": "string", "minLength": 1 },
                        "description": "Optional @alias context references attached to the message body."
                    },
                    "handoff": {
                        "type": "boolean",
                        "description": "When true, begin a tracked coordination handoff and bind its coordination_id to this send."
                    }
                }
            }
        }),
        json!({
            "name": "namedrop_reply",
            "description": "Reply to or explicitly settle a received delivery attempt.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "required": ["attempt_id"],
                "properties": {
                    "attempt_id": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Delivery attempt ID to answer or settle."
                    },
                    "body": {
                        "type": "string",
                        "description": "Reply message body. Required unless no_reply is true."
                    },
                    "no_reply": {
                        "type": "boolean",
                        "description": "When true, settle the delivery attempt with an explicit no-reply disposition."
                    },
                    "reason": {
                        "type": "string",
                        "description": "Optional explanation recorded in the tool response when settling with no_reply: true."
                    }
                }
            }
        }),
        json!({
            "name": "namedrop_inbox",
            "description": "Inspect queued, inflight, and held deliveries and open attention items for this pane/session.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "include_settled": {
                        "type": "boolean",
                        "description": "When true, also include recently completed/settled handoff summaries."
                    }
                }
            }
        }),
        json!({
            "name": "namedrop_name",
            "description": "Name or rename the current pane (or a specified pane) and optionally set or update its persona.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "required": ["alias"],
                "properties": {
                    "alias": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Pane alias (with or without a leading @)."
                    },
                    "persona": {
                        "type": "string",
                        "description": "Optional specialization text. Pass an empty string to clear back to Generic."
                    },
                    "pane_id": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Optional target Rex pane/block ID; defaults to the current pane."
                    },
                    "pane_type": {
                        "type": "string",
                        "enum": ["agent", "terminal"],
                        "description": "Optional recipient type override (agent or terminal)."
                    }
                }
            }
        }),
        json!({
            "name": "namedrop_handoff",
            "description": "Manage tracked coordination handoffs (results, preview, resolve).",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "required": ["action"],
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["results", "preview", "resolve"],
                        "description": "Handoff action to run."
                    },
                    "handoff_id": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Coordination ID or message ID (for results or resolve)."
                    },
                    "body": {
                        "type": "string",
                        "description": "Authored send source (for preview) or consolidated final report (for resolve)."
                    },
                    "resolution": {
                        "type": "string",
                        "enum": ["completed", "blocked", "cancelled"],
                        "description": "Outcome for action=resolve (defaults to completed)."
                    }
                }
            }
        }),
        json!({
            "name": "namedrop_context",
            "description": "Manage shared pinned git context (list, grant, request, read).",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "required": ["action"],
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["list", "grant", "request", "read"],
                        "description": "Context operation to perform."
                    },
                    "target": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Target @alias, address_id, or thread_id depending on action."
                    },
                    "paths": {
                        "type": "array",
                        "items": { "type": "string", "minLength": 1 },
                        "description": "Worktree-relative paths to pin as diff evidence (grant) or read (read)."
                    },
                    "grant_id": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Context grant ID (for read, or to fulfill a pending request on grant)."
                    },
                    "attempt_id": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Delivery attempt ID (for request, or thread lookup on list/grant)."
                    }
                }
            }
        }),
        json!({
            "name": "namedrop_remind",
            "description": "Manage scheduled reminders for this exact agent session (set, list, cancel).",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "required": ["action"],
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["set", "list", "cancel"],
                        "description": "Reminder action to run."
                    },
                    "delay_seconds": {
                        "type": "integer",
                        "minimum": 60,
                        "description": "Relative delay in seconds from now (minimum 60) for action=set."
                    },
                    "at_unix_ms": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Absolute Unix timestamp in milliseconds for action=set."
                    },
                    "message": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Short reminder task note for action=set."
                    },
                    "reminder_id": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Reminder ID to cancel for action=cancel."
                    },
                    "attempt_id": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Optional delivery attempt ID to link this reminder via in_reply_to."
                    }
                }
            }
        }),
    ]
}

fn handle_tools_call(id: Value, params: Value, ctx: &McpContext) -> Value {
    let Some(params_obj) = params.as_object() else {
        return jsonrpc_error(
            id,
            JSONRPC_INVALID_PARAMS,
            "Invalid params: tools/call requires an object",
        );
    };
    let Some(name) = params_obj.get("name").and_then(Value::as_str) else {
        return jsonrpc_error(
            id,
            JSONRPC_INVALID_PARAMS,
            "Invalid params: missing tool name",
        );
    };
    let arguments = match params_obj.get("arguments") {
        None | Some(Value::Null) => Value::Object(Map::new()),
        Some(value) if value.is_object() => value.clone(),
        Some(_) => {
            return jsonrpc_error(
                id,
                JSONRPC_INVALID_PARAMS,
                "Invalid params: arguments must be a JSON object",
            );
        }
    };

    let outcome = match name {
        "namedrop_roster" => call_roster(arguments, ctx),
        "namedrop_send" => call_send(arguments, ctx),
        "namedrop_reply" => call_reply(arguments, ctx),
        "namedrop_inbox" => call_inbox(arguments, ctx),
        "namedrop_name" => call_name(arguments, ctx),
        "namedrop_handoff" => call_handoff(arguments, ctx),
        "namedrop_context" => call_context(arguments, ctx),
        "namedrop_remind" => call_remind(arguments, ctx),
        other => Err(format!("unknown tool: {other}")),
    };

    match outcome {
        Ok(value) => {
            let text = serde_json::to_string_pretty(&value).unwrap_or_else(|_| value.to_string());
            jsonrpc_result(
                id,
                json!({
                    "content": [{ "type": "text", "text": text }],
                    "isError": false
                }),
            )
        }
        Err(message) => jsonrpc_result(
            id,
            json!({
                "content": [{ "type": "text", "text": message }],
                "isError": true
            }),
        ),
    }
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RosterArgs {
    #[serde(default)]
    all_sessions: bool,
}

fn call_roster(args: Value, ctx: &McpContext) -> Result<Value, String> {
    let args: RosterArgs = serde_json::from_value(args).map_err(crate::input_schema_error)?;
    ctx.with_runtime(None, |runtime| {
        if args.all_sessions {
            return crate::execute_lifecycle_operation(
                "address.list",
                json!({ "workspaces": "all" }),
                runtime,
            );
        }
        let addresses = crate::execute_lifecycle_operation("address.list", json!({}), runtime)?;
        let groups = crate::execute_group_operation("group.list", json!({}), runtime)
            .ok()
            .and_then(|value| value.get("groups").cloned())
            .unwrap_or_else(|| json!([]));
        let other_sessions = read_other_sessions(runtime);
        Ok(json!({
            "addresses": addresses,
            "groups": groups,
            "other_sessions": other_sessions,
        }))
    })
}

fn read_other_sessions<M, C, I>(runtime: &LifecycleRuntime<'_, M, C, I>) -> Value
where
    M: Mux,
    C: Clock,
    I: IdGenerator,
{
    let discovered = match runtime.workspace_id {
        Some(workspace_id) => crate::discover_worktree_for_workspace(runtime.mux, workspace_id),
        None => crate::discover_worktree(runtime.mux, runtime.cwd),
    };
    let Ok(discovered) = discovered else {
        return json!({ "count": 0, "aliases": [] });
    };
    let space_id = discovered.namespace(runtime.session_socket_id).space_id;
    let found = StateStore::open_read_only(runtime.state_directory)
        .ok()
        .flatten()
        .and_then(|mut store| {
            store
                .transaction(|tx| tx.other_space_agents(runtime.session_socket_id, &space_id))
                .ok()
        });
    match found {
        Some((count, aliases)) => json!({ "count": count, "aliases": aliases }),
        None => json!({ "count": 0, "aliases": [] }),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SendArgs {
    recipients: Vec<String>,
    body: String,
    #[serde(default)]
    urgent: bool,
    #[serde(default)]
    context_refs: Vec<String>,
    #[serde(default)]
    handoff: bool,
}

fn call_send(args: Value, ctx: &McpContext) -> Result<Value, String> {
    let args: SendArgs = serde_json::from_value(args).map_err(crate::input_schema_error)?;
    if args.recipients.is_empty() {
        return Err("recipients must contain at least one recipient".to_owned());
    }
    let body = args.body.trim();
    if body.is_empty() {
        return Err("body must not be empty".to_owned());
    }
    let formatted_recipients: Vec<String> = args
        .recipients
        .iter()
        .map(|raw| normalize_recipient_token(raw))
        .collect::<Result<Vec<_>, _>>()?;

    let mut full_body = body.to_owned();
    let refs: Vec<String> = args
        .context_refs
        .iter()
        .filter_map(|raw| {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                None
            } else if trimmed.starts_with('@') {
                Some(trimmed.to_owned())
            } else {
                Some(format!("@{trimmed}"))
            }
        })
        .collect();
    if !refs.is_empty() {
        full_body = format!("{full_body}\n\nContext references: {}", refs.join(" "));
    }
    let source = format!("{} {full_body}", formatted_recipients.join(" "));

    ctx.with_runtime(None, |runtime| {
        let coordination_id = if args.handoff {
            let coord = crate::execute_handoff_operation(
                "handoff.begin",
                json!({
                    "request_id": runtime.ids.next_id("mcp-handoff"),
                    "deliverable": body,
                }),
                runtime,
            )?;
            coord["coordination_id"].as_str().map(str::to_owned)
        } else {
            None
        };

        let mut send_input = json!({
            "request_id": runtime.ids.next_id("mcp-send"),
            "source": source,
            "author_kind": "agent_session",
        });
        if let Some(ref coord_id) = coordination_id {
            send_input["coordination_id"] = json!(coord_id);
        }
        crate::validate_message_input("send", send_input.clone())?;
        let mut receipt = crate::execute_message_operation("send", send_input, runtime)?;

        if let Some(coord_id) = coordination_id {
            receipt["coordination_id"] = json!(coord_id);
        }
        if args.urgent {
            let notified = record_urgent_markers(runtime, &receipt, body);
            receipt["urgent"] = json!(true);
            receipt["urgent_notified_sessions"] = json!(notified);
        }
        if ctx.mux.is_none() {
            schedule_mailbox_wake(runtime, &mut receipt);
        }
        Ok(receipt)
    })
}

fn normalize_recipient_token(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("recipient entries must not be empty".to_owned());
    }
    if trimmed.starts_with('@') || trimmed.starts_with('#') {
        Ok(trimmed.to_owned())
    } else {
        Ok(format!("@{trimmed}"))
    }
}

fn record_urgent_markers<M, C, I>(
    runtime: &LifecycleRuntime<'_, M, C, I>,
    receipt: &Value,
    body: &str,
) -> Vec<String>
where
    M: Mux,
    C: Clock,
    I: IdGenerator,
{
    let discovered = match runtime.workspace_id {
        Some(workspace_id) => crate::discover_worktree_for_workspace(runtime.mux, workspace_id),
        None => crate::discover_worktree(runtime.mux, runtime.cwd),
    };
    let Ok(discovered) = discovered else {
        return Vec::new();
    };
    let namespace = discovered.namespace(runtime.session_socket_id);
    let Some(mut store) = StateStore::open_read_only(runtime.state_directory)
        .ok()
        .flatten()
    else {
        return Vec::new();
    };
    let Ok(addresses) = store.transaction(|tx| tx.list_pane_addresses(&namespace)) else {
        return Vec::new();
    };
    let sender_alias = runtime
        .current_pane_id
        .and_then(|pane| {
            addresses
                .iter()
                .find(|addr| addr.pane_id.as_deref() == Some(pane))
                .map(|addr| format!("@{}", addr.alias))
        })
        .unwrap_or_else(|| "a collaborator".to_owned());
    let message_id = receipt["message_id"].as_str().map(str::to_owned);
    let now_ms = runtime.clock.now_unix_ms();

    let mut notified = Vec::new();
    let Some(recipients) = receipt["recipients"].as_array() else {
        return notified;
    };
    for recipient in recipients {
        let Some(addr_id) = recipient["address_id"].as_str() else {
            continue;
        };
        let Some(session) = addresses
            .iter()
            .find(|addr| addr.id.as_str() == addr_id)
            .and_then(|addr| addr.agent_session_id.as_ref())
        else {
            continue;
        };
        let entry = UrgentDelivery {
            from: Some(sender_alias.clone()),
            message_id: message_id.clone(),
            attempt_id: None,
            body: body.to_owned(),
            sent_at_ms: Some(now_ms),
        };
        if enqueue_urgent(runtime.state_directory, session.as_str(), &entry).is_ok() {
            notified.push(session.as_str().to_owned());
        }
    }
    notified
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReplyArgs {
    attempt_id: String,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    no_reply: bool,
    #[serde(default)]
    reason: Option<String>,
}

fn call_reply(args: Value, ctx: &McpContext) -> Result<Value, String> {
    let args: ReplyArgs = serde_json::from_value(args).map_err(crate::input_schema_error)?;
    let attempt_id = args.attempt_id.trim();
    if attempt_id.is_empty() {
        return Err("attempt_id is required".to_owned());
    }

    ctx.with_runtime(None, |runtime| {
        if args.no_reply {
            let mut result = crate::execute_integration_operation(
                "complete",
                json!({ "attempt_id": attempt_id }),
                runtime,
            )?;
            if let Some(reason) = args
                .reason
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                result["reason"] = json!(reason);
            }
            if ctx.mux.is_none() {
                schedule_mailbox_wake(runtime, &mut result);
            }
            return Ok(result);
        }

        let body = args
            .body
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "body is required unless no_reply is true".to_owned())?;

        let envelope = load_attempt_envelope(runtime, attempt_id)?;
        let reply_input = build_bound_reply_input(&envelope, body, false)?;
        let expanded = crate::expand_attempt_reply(reply_input, Some(runtime.state_directory))?;
        crate::validate_message_input("reply", expanded.clone())?;
        let mut result = crate::execute_message_operation("reply", expanded, runtime)?;
        if ctx.mux.is_none() {
            schedule_mailbox_wake(runtime, &mut result);
        }
        Ok(result)
    })
}

fn load_attempt_envelope<M, C, I>(
    runtime: &LifecycleRuntime<'_, M, C, I>,
    attempt_id: &str,
) -> Result<DeliveryEnvelope, String>
where
    M: Mux,
    C: Clock,
    I: IdGenerator,
{
    let discovered = match runtime.workspace_id {
        Some(workspace_id) => crate::discover_worktree_for_workspace(runtime.mux, workspace_id)?,
        None => crate::discover_worktree(runtime.mux, runtime.cwd)?,
    };
    let namespace = discovered.namespace(runtime.session_socket_id);
    let pane_id = runtime
        .current_pane_id
        .ok_or_else(|| "the current Rex pane is required to resolve delivery attempt".to_owned())?;
    let executable = crate::collaboration_executable().unwrap_or_else(|_| "namedrop".to_owned());
    let tool = IntegrationToolInvocation::new(
        executable,
        crate::tool_environment(
            runtime.state_directory,
            runtime.session_socket_id,
            &discovered.workspace_id,
            pane_id,
        ),
    );
    let mut store = StateStore::open_read_only(runtime.state_directory)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "Namedrop has no saved state".to_owned())?;
    store
        .transaction(|tx| {
            tx.delivery_envelope(&namespace, &DeliveryAttemptId::new(attempt_id), tool)
        })
        .map_err(|error| error.to_string())
}

fn build_bound_reply_input(
    envelope: &DeliveryEnvelope,
    body: &str,
    request_context: bool,
) -> Result<Value, String> {
    let op = envelope
        .control
        .tool
        .operations
        .iter()
        .find(|operation| operation.token == "reply")
        .ok_or_else(|| {
            format!(
                "attempt_id {} does not permit a reply; settle with no_reply: true",
                envelope.control.attempt_id.as_str()
            )
        })?;
    let mut input = op.input.clone();
    let template_source = input
        .get("source")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let tracked = input.get("work_outcome").is_some();
    let (clean_body, outcome) = if tracked {
        let (clean, outcome) = split_outcome_trailer(body);
        (clean, Some(outcome))
    } else {
        (body, None)
    };
    let safe_body = crate::message::literal_leading_mentions(clean_body.trim());
    if safe_body.is_empty() {
        return Err("reply body must not be empty".to_owned());
    }
    let source = if template_source.contains(crate::REPLY_BODY_PLACEHOLDER) {
        template_source.replacen(crate::REPLY_BODY_PLACEHOLDER, &safe_body, 1)
    } else {
        format!("@{} {safe_body}", envelope.control.sender.alias)
    };
    input["source"] = json!(source);
    if request_context {
        input["request_context"] = json!(true);
        if let Some(obj) = input.as_object_mut() {
            obj.remove("context");
        }
    }
    match outcome {
        Some(TrackedOutcome::Completed) => input["work_outcome"] = json!("completed"),
        Some(TrackedOutcome::NeedsContinuation) => {
            input["work_outcome"] = json!("needs_continuation");
        }
        Some(TrackedOutcome::Blocked { reason }) => {
            input["work_outcome"] = json!("blocked");
            input["blocked_reason"] = json!(reason);
        }
        None => {}
    }
    Ok(input)
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct InboxArgs {
    #[serde(default)]
    include_settled: bool,
}

fn call_inbox(args: Value, ctx: &McpContext) -> Result<Value, String> {
    let args: InboxArgs = serde_json::from_value(args).map_err(crate::input_schema_error)?;
    ctx.with_runtime(None, |runtime| {
        let (envelopes, held_pointers, inbox_note) =
            match crate::execute_integration_operation("delivery.inbox", json!({}), runtime) {
                Ok(val) => (
                    val.get("envelopes").cloned().unwrap_or_else(|| json!([])),
                    val.get("held").cloned(),
                    None,
                ),
                Err(error) => (json!([]), None, Some(error)),
            };

        let discovered = match runtime.workspace_id {
            Some(workspace_id) => {
                crate::discover_worktree_for_workspace(runtime.mux, workspace_id)?
            }
            None => crate::discover_worktree(runtime.mux, runtime.cwd)?,
        };
        let namespace = discovered.namespace(runtime.session_socket_id);

        let (queued, inflight, held, attention_items) = if let Some(mut store) =
            StateStore::open_read_only(runtime.state_directory)
                .map_err(|error| error.to_string())?
        {
            store
                .transaction(|tx| {
                    let addresses = tx.list_pane_addresses(&namespace)?;
                    let my_address_id = runtime.current_pane_id.and_then(|pane| {
                        addresses
                            .iter()
                            .find(|addr| addr.pane_id.as_deref() == Some(pane))
                            .map(|addr| addr.id.clone())
                    });
                    let matches_scope = |addr: &PaneAddressId| {
                        my_address_id.as_ref().is_none_or(|mine| mine == addr)
                    };

                    let queued: Vec<Value> = tx
                        .queued_mailbox_heads(&namespace)?
                        .into_iter()
                        .filter(|(addr, _, _)| matches_scope(addr))
                        .map(|(addr, delivery_id, created_at_ms)| {
                            let alias = addresses
                                .iter()
                                .find(|a| a.id == addr)
                                .map(|a| a.alias.as_str())
                                .unwrap_or("");
                            json!({
                                "address_id": addr,
                                "alias": alias,
                                "delivery_id": delivery_id,
                                "created_at_ms": created_at_ms,
                            })
                        })
                        .collect();

                    let inflight: Vec<Value> = tx
                        .inflight_delivery_attempts(&namespace)?
                        .into_iter()
                        .filter(|attempt| matches_scope(&attempt.address_id))
                        .map(|attempt| {
                            json!({
                                "attempt_id": attempt.attempt_id,
                                "address_id": attempt.address_id,
                                "pane_id": attempt.pane_id,
                                "agent_session_id": attempt.agent_session_id,
                                "state": attempt.state,
                                "created_at_ms": attempt.created_at_ms,
                            })
                        })
                        .collect();

                    let held: Vec<Value> = tx
                        .held_deliveries(&namespace)?
                        .into_iter()
                        .filter(|item| matches_scope(&item.address_id))
                        .map(|item| {
                            json!({
                                "attempt_id": item.attempt_id,
                                "delivery_id": item.delivery_id,
                                "address_id": item.address_id,
                                "alias": item.alias,
                                "message_id": item.message_id,
                                "thread_id": item.thread_id,
                            })
                        })
                        .collect();

                    let attention = tx.unresolved_attention_items(&namespace)?;
                    Ok((queued, inflight, held, attention))
                })
                .map_err(|error| error.to_string())?
        } else {
            (Vec::new(), Vec::new(), Vec::new(), Vec::new())
        };

        let mut response = json!({
            "envelopes": envelopes,
            "queued": queued,
            "inflight": inflight,
            "held": held,
            "attention_items": attention_items,
        });
        if let Some(held_pointers) = held_pointers {
            response["held_pointers"] = held_pointers;
        }
        if let Some(note) = inbox_note {
            response["inbox_note"] = json!(note);
        }
        if args.include_settled
            && let Ok(status) = crate::execute_handoff_operation(
                "handoff.status",
                json!({ "include_completed": true, "limit": 20, "offset": 0 }),
                runtime,
            )
        {
            response["settled_handoffs"] = status;
        }
        Ok(response)
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NameArgs {
    alias: String,
    #[serde(default)]
    persona: Option<String>,
    #[serde(default)]
    pane_id: Option<String>,
    #[serde(default)]
    pane_type: Option<crate::PaneType>,
}

fn call_name(args: Value, ctx: &McpContext) -> Result<Value, String> {
    let args: NameArgs = serde_json::from_value(args).map_err(crate::input_schema_error)?;
    if args.alias.trim().is_empty() {
        return Err("alias must not be empty".to_owned());
    }
    let pane_override = args
        .pane_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    ctx.with_runtime(pane_override, |runtime| {
        crate::execute_lifecycle_operation(
            "name",
            json!({
                "alias": args.alias,
                "pane_type": args.pane_type,
                "persona": args.persona,
            }),
            runtime,
        )
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HandoffArgs {
    action: String,
    #[serde(default)]
    handoff_id: Option<String>,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    resolution: Option<String>,
}

fn call_handoff(args: Value, ctx: &McpContext) -> Result<Value, String> {
    let args: HandoffArgs = serde_json::from_value(args).map_err(crate::input_schema_error)?;
    ctx.with_runtime(None, |runtime| match args.action.as_str() {
        "results" => match args
            .handoff_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            None => crate::execute_handoff_operation("handoff.status", json!({}), runtime),
            Some(id) => {
                if id.starts_with("message-") {
                    crate::execute_handoff_operation(
                        "handoff.results",
                        json!({ "message_id": id }),
                        runtime,
                    )
                } else {
                    crate::execute_handoff_operation(
                        "handoff.results",
                        json!({ "coordination_id": id }),
                        runtime,
                    )
                    .or_else(|_| {
                        crate::execute_handoff_operation(
                            "handoff.results",
                            json!({ "message_id": id }),
                            runtime,
                        )
                    })
                }
            }
        },
        "preview" => {
            let source = args
                .body
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "body (authored send source) is required for preview".to_owned())?;
            crate::execute_handoff_operation(
                "handoff.preview",
                json!({ "source": source }),
                runtime,
            )
        }
        "resolve" => {
            let coord_id = args
                .handoff_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "handoff_id is required for resolve".to_owned())?;
            let report = args
                .body
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "body (consolidated report) is required for resolve".to_owned())?;
            let outcome = args.resolution.as_deref().unwrap_or("completed");
            let mut payload = json!({
                "request_id": runtime.ids.next_id("mcp-resolve"),
                "coordination_id": coord_id,
                "outcome": outcome,
                "report": report,
            });
            if outcome == "completed" {
                let reconciled = collect_reconciled_assignments(runtime, coord_id);
                payload["reconciled_assignments"] = json!(reconciled);
            } else {
                payload["reason"] = json!(report);
            }
            crate::execute_handoff_operation("handoff.resolve", payload, runtime)
        }
        other => Err(format!(
            "unsupported handoff action `{other}`; expected results, preview, or resolve"
        )),
    })
}

fn collect_reconciled_assignments<M, C, I>(
    runtime: &LifecycleRuntime<'_, M, C, I>,
    coord_id: &str,
) -> Vec<Value>
where
    M: Mux,
    C: Clock,
    I: IdGenerator,
{
    let Ok(report) = crate::execute_handoff_operation(
        "handoff.results",
        json!({ "coordination_id": coord_id }),
        runtime,
    ) else {
        return Vec::new();
    };
    report["assignments"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|assignment| {
            let assignment_id = assignment["assignment_id"].as_str()?;
            let revision = assignment["revision"].as_u64()?;
            Some(json!({
                "assignment_id": assignment_id,
                "revision": revision,
            }))
        })
        .collect()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ContextArgs {
    action: String,
    #[serde(default)]
    target: Option<String>,
    #[serde(default)]
    paths: Vec<String>,
    #[serde(default)]
    grant_id: Option<String>,
    #[serde(default)]
    attempt_id: Option<String>,
}

fn call_context(args: Value, ctx: &McpContext) -> Result<Value, String> {
    let args: ContextArgs = serde_json::from_value(args).map_err(crate::input_schema_error)?;
    ctx.with_runtime(None, |runtime| match args.action.as_str() {
        "list" => context_list(&args, runtime),
        "grant" => context_grant(&args, runtime),
        "request" => context_request(&args, runtime, ctx.mux.is_none()),
        "read" => context_read(&args, runtime),
        other => Err(format!(
            "unsupported context action `{other}`; expected list, grant, request, or read"
        )),
    })
}

fn context_list<M, C, I>(
    args: &ContextArgs,
    runtime: &LifecycleRuntime<'_, M, C, I>,
) -> Result<Value, String>
where
    M: Mux,
    C: Clock,
    I: IdGenerator,
{
    if let Some(attempt_id) = args
        .attempt_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let envelope = load_attempt_envelope(runtime, attempt_id)?;
        let inspected = if let Some(target) = args
            .target
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let clean = target.trim_start_matches('@');
            let ref_addr = envelope
                .control
                .context_references
                .iter()
                .find(|r| r.alias == clean || r.address_id.as_str() == clean)
                .map(|r| r.address_id.as_str().to_owned())
                .unwrap_or_else(|| clean.to_owned());
            Some(crate::execute_context_operation(
                "context.inspect",
                json!({
                    "message_id": envelope.control.message_id,
                    "reference_address_id": ref_addr,
                }),
                runtime,
            )?)
        } else {
            crate::execute_context_operation(
                "context.inspect",
                json!({ "thread_id": envelope.control.thread_id }),
                runtime,
            )
            .ok()
        };
        return Ok(json!({
            "attempt_id": attempt_id,
            "thread_id": envelope.control.thread_id,
            "message_id": envelope.control.message_id,
            "attached_context": envelope.control.attached_context,
            "context_request": envelope.control.context_request,
            "context_references": envelope.control.context_references,
            "inspected": inspected,
        }));
    }

    if let Some(target) = args
        .target
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return crate::execute_context_operation(
            "context.inspect",
            json!({ "thread_id": target }),
            runtime,
        );
    }

    let inbox = crate::execute_integration_operation("delivery.inbox", json!({}), runtime)?;
    let items: Vec<Value> = inbox["envelopes"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|envelope| {
            json!({
                "attempt_id": envelope["control"]["attempt_id"],
                "thread_id": envelope["control"]["thread_id"],
                "message_id": envelope["control"]["message_id"],
                "attached_context": envelope["control"]["attached_context"],
                "context_request": envelope["control"]["context_request"],
                "context_references": envelope["control"]["context_references"],
            })
        })
        .collect();
    Ok(json!({ "contexts": items }))
}

fn context_grant<M, C, I>(
    args: &ContextArgs,
    runtime: &LifecycleRuntime<'_, M, C, I>,
) -> Result<Value, String>
where
    M: Mux,
    C: Clock,
    I: IdGenerator,
{
    let discovered = match runtime.workspace_id {
        Some(workspace_id) => crate::discover_worktree_for_workspace(runtime.mux, workspace_id)?,
        None => crate::discover_worktree(runtime.mux, runtime.cwd)?,
    };
    let evidence: Vec<Value> = args
        .paths
        .iter()
        .map(|path| path.trim())
        .filter(|path| !path.is_empty())
        .map(|path| json!({ "kind": "diff", "locator": path }))
        .collect();
    let capture_git_state = discovered.worktree_attached && !evidence.is_empty();
    let snapshot = json!({
        "objective": "Shared working context",
        "applicable_user_instructions": [],
        "decisions": [],
        "completed_work": [],
        "current_work": [],
        "blockers": [],
        "evidence": evidence,
    });

    if let Some(grant_id) = args
        .grant_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return crate::execute_context_operation(
            "snapshot.publish",
            json!({
                "grant_ids": [grant_id],
                "capture_git_state": capture_git_state,
                "snapshot": snapshot,
            }),
            runtime,
        );
    }

    let attempt_id = args
        .attempt_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            "grant requires either grant_id (to fulfill a request) or attempt_id + target"
                .to_owned()
        })?;
    let envelope = load_attempt_envelope(runtime, attempt_id)?;
    let grantee = match args
        .target
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(target) => resolve_address_id(runtime, &discovered, target)?,
        None => envelope.control.sender.address_id.as_str().to_owned(),
    };
    crate::execute_context_operation(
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
    args: &ContextArgs,
    runtime: &LifecycleRuntime<'_, M, C, I>,
    wake_live: bool,
) -> Result<Value, String>
where
    M: Mux,
    C: Clock,
    I: IdGenerator,
{
    let attempt_id = args
        .attempt_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "attempt_id is required to request context from a sender".to_owned())?;
    let envelope = load_attempt_envelope(runtime, attempt_id)?;
    let body = if args.paths.is_empty() {
        "Please share your working context for this request.".to_owned()
    } else {
        format!(
            "Please share your working context for: {}.",
            args.paths.join(", ")
        )
    };
    let reply_input = build_bound_reply_input(&envelope, &body, true)?;
    let expanded = crate::expand_attempt_reply(reply_input, Some(runtime.state_directory))?;
    crate::validate_message_input("reply", expanded.clone())?;
    let mut result = crate::execute_message_operation("reply", expanded, runtime)?;
    if wake_live {
        schedule_mailbox_wake(runtime, &mut result);
    }
    Ok(result)
}

fn context_read<M, C, I>(
    args: &ContextArgs,
    runtime: &LifecycleRuntime<'_, M, C, I>,
) -> Result<Value, String>
where
    M: Mux,
    C: Clock,
    I: IdGenerator,
{
    let grant_id = args
        .grant_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "grant_id is required for action=read".to_owned())?;
    if args.paths.is_empty() {
        return crate::execute_context_operation(
            "context.read",
            json!({
                "grant_id": grant_id,
                "selection": { "kind": "snapshot" },
            }),
            runtime,
        );
    }
    let mut reads = Vec::with_capacity(args.paths.len());
    for raw_path in &args.paths {
        let path = raw_path.trim();
        if path.is_empty() {
            continue;
        }
        let read = crate::execute_context_operation(
            "context.read",
            json!({
                "grant_id": grant_id,
                "selection": {
                    "kind": "git_state",
                    "path": path,
                    "start_line": 1,
                    "max_lines": 200,
                },
            }),
            runtime,
        )
        .or_else(|_| {
            crate::execute_context_operation(
                "context.read",
                json!({
                    "grant_id": grant_id,
                    "selection": {
                        "kind": "file",
                        "locator": path,
                        "start_line": 1,
                        "max_lines": 200,
                    },
                }),
                runtime,
            )
        })?;
        reads.push(json!({ "path": path, "result": read }));
    }
    Ok(json!({ "grant_id": grant_id, "reads": reads }))
}

fn resolve_address_id<M, C, I>(
    runtime: &LifecycleRuntime<'_, M, C, I>,
    discovered: &crate::DiscoveredWorktree,
    target: &str,
) -> Result<String, String>
where
    M: Mux,
    C: Clock,
    I: IdGenerator,
{
    let clean = target.trim().trim_start_matches('@');
    let namespace = discovered.namespace(runtime.session_socket_id);
    let mut store = StateStore::open_read_only(runtime.state_directory)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "Namedrop has no saved state".to_owned())?;
    let addresses = store
        .transaction(|tx| tx.list_pane_addresses(&namespace))
        .map_err(|error| error.to_string())?;
    addresses
        .into_iter()
        .find(|addr| !addr.retired && (addr.alias == clean || addr.id.as_str() == clean))
        .map(|addr| addr.id.as_str().to_owned())
        .ok_or_else(|| format!("unknown target address `{target}`"))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RemindArgs {
    action: String,
    #[serde(default)]
    delay_seconds: Option<u64>,
    #[serde(default)]
    at_unix_ms: Option<u64>,
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    reminder_id: Option<String>,
    #[serde(default)]
    attempt_id: Option<String>,
}

fn call_remind(args: Value, ctx: &McpContext) -> Result<Value, String> {
    let args: RemindArgs = serde_json::from_value(args).map_err(crate::input_schema_error)?;
    ctx.with_runtime(None, |runtime| match args.action.as_str() {
        "list" => crate::execute_reminder_operation("reminder.list", json!({}), runtime),
        "cancel" => {
            let reminder_id = args
                .reminder_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "reminder_id is required for action=cancel".to_owned())?;
            crate::execute_reminder_operation(
                "reminder.cancel",
                json!({ "reminder_id": reminder_id }),
                runtime,
            )
        }
        "set" => {
            let message = args
                .message
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "message is required for action=set".to_owned())?;
            let mut payload = json!({
                "body": message,
                "request_id": runtime.ids.next_id("mcp-reminder"),
            });
            match (args.delay_seconds, args.at_unix_ms) {
                (Some(seconds), None) => {
                    payload["in"] = json!(format!("{seconds}s"));
                }
                (None, Some(at_ms)) => {
                    payload["at"] = json!(unix_ms_to_rfc3339(at_ms));
                }
                _ => {
                    return Err(
                        "action=set requires exactly one of delay_seconds or at_unix_ms".to_owned(),
                    );
                }
            }
            if let Some(attempt_id) = args
                .attempt_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let message_id = StateStore::open_read_only(runtime.state_directory)
                    .map_err(|error| error.to_string())?
                    .and_then(|mut store| {
                        store
                            .transaction(|tx| tx.delivered_message_of_attempt(attempt_id))
                            .ok()
                            .flatten()
                    })
                    .ok_or_else(|| {
                        format!("attempt_id `{attempt_id}` names no Delivery Attempt in this state")
                    })?;
                payload["in_reply_to"] = json!(message_id);
            }
            if ctx.mux.is_none() {
                let _ = crate::reminder::ensure_clock(
                    runtime.state_directory,
                    Some(runtime.session_socket_id),
                    crate::daemon::Starter::Caller,
                );
            }
            crate::execute_reminder_operation("reminder.set", payload, runtime)
        }
        other => Err(format!(
            "unsupported reminder action `{other}`; expected set, list, or cancel"
        )),
    })
}

/// Convert a Unix timestamp in milliseconds to a strict RFC 3339 UTC string
/// (`YYYY-MM-DDTHH:MM:SS[.mmm]Z`) without external crates.
fn unix_ms_to_rfc3339(ms: u64) -> String {
    let total_secs = ms / 1_000;
    let millis = ms % 1_000;
    let days = (total_secs / 86_400) as i64;
    let rem_secs = total_secs % 86_400;
    let hour = rem_secs / 3_600;
    let minute = (rem_secs % 3_600) / 60;
    let second = rem_secs % 60;

    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(month <= 2);

    if millis == 0 {
        format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
    } else {
        format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
    }
}

fn schedule_mailbox_wake<M, C, I>(runtime: &LifecycleRuntime<'_, M, C, I>, receipt: &mut Value)
where
    M: Mux,
    C: Clock,
    I: IdGenerator,
{
    let here = match runtime.workspace_id {
        Some(id) => id.to_owned(),
        None => match crate::discover_worktree(runtime.mux, runtime.cwd) {
            Ok(discovered) => discovered.workspace_id,
            Err(_) => return,
        },
    };
    let endpoint = Endpoint::parse(runtime.session_socket_id);
    let mut errors = Vec::new();
    for space in crate::spaces_to_wake(runtime.state_directory, runtime.session_socket_id, &here) {
        let space_id = SpaceId::new(&space);
        if let Err(error) =
            status_queue::enqueue(runtime.state_directory, &endpoint, &space_id, &Marker::Wake)
        {
            errors.push(format!("{space}: {error}"));
            continue;
        }
        if let Err(error) =
            status_queue::spawn_worker(runtime.state_directory, &endpoint, &space_id)
        {
            errors.push(format!("{space}: {error}"));
        }
    }
    if errors.is_empty() {
        receipt["dispatch"] = json!("scheduled");
    } else {
        receipt["dispatch"] = json!("waiting");
        receipt["dispatch_error"] = json!(errors.join("; "));
    }
}

fn env_non_empty(name: &str) -> Option<String> {
    env::var(name).ok().filter(|value| !value.is_empty())
}

fn jsonrpc_result(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    })
}

fn jsonrpc_error(id: Value, code: i64, message: impl Into<String>) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message.into(),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        ActorKind, DeliveryState, LeaseDraft, MutationAttribution, PaneAddressDraft, PaneBindingId,
        PaneRoleId, StateNamespace, agy_hook::take_urgent_deliveries, mux::fake::FakeMux,
    };
    use std::{
        fs,
        sync::atomic::{AtomicU64, Ordering},
    };

    static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "namedrop-mcp-{label}-{}-{}",
                std::process::id(),
                TEST_SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    struct TestWorld {
        root: TempDir,
        state: PathBuf,
        repo: PathBuf,
        mux: Arc<dyn Mux>,
    }

    impl TestWorld {
        fn two_agents() -> Self {
            let root = TempDir::new("world");
            let state = root.0.join("state");
            let repo = root.0.join("repo");
            fs::create_dir_all(&state).unwrap();
            fs::create_dir_all(&repo).unwrap();
            let endpoint = "rex:/tmp/namedrop-mcp-test.sock";
            let fake = FakeMux::world()
                .endpoint(endpoint)
                .space("space-1")
                .checkout(&repo)
                .pane("pane-agy")
                .agy()
                .session("conv-agy-1")
                .idle()
                .pane("pane-pi")
                .pi()
                .session("pi-session-2")
                .idle()
                .build();

            let ns = StateNamespace::for_space(endpoint, "space-1");
            let attr = MutationAttribution::new(ActorKind::Human, "test", 1_000);
            let mut store = StateStore::open(&state).unwrap();
            store
                .transaction(|tx| {
                    tx.activate_worktree(&ns, &attr)?;
                    tx.complete_reconciliation(&ns)?;
                    for (addr_id, role_id, alias, pane, session, runtime) in [
                        (
                            "addr-agy",
                            "role-agy",
                            "lead",
                            "pane-agy",
                            "conv-agy-1",
                            AgentRuntime::Agy,
                        ),
                        (
                            "addr-pi",
                            "role-pi",
                            "reviewer",
                            "pane-pi",
                            "pi-session-2",
                            AgentRuntime::Pi,
                        ),
                    ] {
                        let id = PaneAddressId::new(addr_id);
                        let sess = AgentSessionId::new(session);
                        tx.create_pane_address(
                            &ns,
                            &PaneAddressDraft {
                                id: id.clone(),
                                role_id: PaneRoleId::new(role_id),
                                role_name: alias.to_owned(),
                                role_description: format!("Role {alias}"),
                                alias: alias.to_owned(),
                            },
                            &attr,
                        )?;
                        tx.bind_pane(
                            &ns,
                            &PaneBindingId::new(format!("bind-{addr_id}")),
                            &id,
                            pane,
                            &attr,
                        )?;
                        tx.observe_agent_session(
                            &ns,
                            &format!("obs-{addr_id}"),
                            &id,
                            &sess,
                            "idle",
                            &attr,
                        )?;
                        let challenge = tx.issue_integration_challenge(
                            &ns,
                            &format!("reg-{addr_id}"),
                            &id,
                            runtime,
                            &format!("nonce-{addr_id}"),
                            &attr,
                        )?;
                        tx.complete_integration_registration(
                            &ns,
                            &id,
                            &sess,
                            runtime,
                            crate::INTEGRATION_PROTOCOL_VERSION,
                            &challenge.nonce,
                            crate::complete_capability_profile(),
                            &attr,
                        )?;
                    }
                    Ok(())
                })
                .unwrap();

            Self {
                root,
                state,
                repo,
                mux: Arc::new(fake),
            }
        }

        fn ctx(&self, pane: &str) -> McpContext {
            let mut ctx = McpContext::with_mux(
                self.state.clone(),
                "rex:/tmp/namedrop-mcp-test.sock",
                Some("space-1".to_owned()),
                Some(pane.to_owned()),
                self.repo.clone(),
                self.mux.clone(),
            );
            ctx.home_directory = Some(self.root.0.clone());
            ctx
        }
    }

    fn call_tool(ctx: &McpContext, name: &str, arguments: Value) -> (Value, bool) {
        let req = json!({
            "jsonrpc": "2.0",
            "id": 42,
            "method": "tools/call",
            "params": {
                "name": name,
                "arguments": arguments,
            }
        });
        let resp = handle_message(&req.to_string(), ctx).expect("response for tools/call");
        assert_eq!(resp["jsonrpc"], "2.0");
        assert_eq!(resp["id"], 42);
        let result = &resp["result"];
        let is_error = result["isError"].as_bool().expect("isError bool");
        let text = result["content"][0]["text"]
            .as_str()
            .expect("content[0].text string");
        let parsed = serde_json::from_str::<Value>(text).unwrap_or_else(|_| json!(text));
        (parsed, is_error)
    }

    #[test]
    fn jsonrpc_lifecycle_errors_and_notifications() {
        let world = TestWorld::two_agents();
        let ctx = world.ctx("pane-agy");

        // Blank lines produce no response
        assert_eq!(handle_message("   \n", &ctx), None);

        // Parse error -> -32700
        let parse_err = handle_message("{not valid json", &ctx).unwrap();
        assert_eq!(parse_err["error"]["code"], JSONRPC_PARSE_ERROR);
        assert_eq!(parse_err["id"], Value::Null);

        // Invalid request -> -32600
        let invalid_req = handle_message(r#"{"jsonrpc":"2.0","id":1}"#, &ctx).unwrap();
        assert_eq!(invalid_req["error"]["code"], JSONRPC_INVALID_REQUEST);
        assert_eq!(invalid_req["id"], 1);

        // initialize
        let init = handle_message(
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#,
            &ctx,
        )
        .unwrap();
        assert_eq!(init["jsonrpc"], "2.0");
        assert_eq!(init["id"], 1);
        assert_eq!(init["result"]["protocolVersion"], "2024-11-05");
        assert_eq!(init["result"]["capabilities"], json!({ "tools": {} }));
        assert_eq!(init["result"]["serverInfo"]["name"], "namedrop");
        assert_eq!(
            init["result"]["serverInfo"]["version"],
            env!("CARGO_PKG_VERSION")
        );

        // notifications/initialized -> None
        assert_eq!(
            handle_message(
                r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
                &ctx,
            ),
            None
        );

        // ping -> {}
        let ping = handle_message(r#"{"jsonrpc":"2.0","id":"p1","method":"ping"}"#, &ctx).unwrap();
        assert_eq!(ping["result"], json!({}));
        assert_eq!(ping["id"], "p1");

        // Unknown method -> -32601
        let unknown =
            handle_message(r#"{"jsonrpc":"2.0","id":9,"method":"foo/bar"}"#, &ctx).unwrap();
        assert_eq!(unknown["error"]["code"], JSONRPC_METHOD_NOT_FOUND);
        assert_eq!(unknown["id"], 9);
    }

    #[test]
    fn tools_list_exposes_exact_eight_unified_tools_with_valid_schemas() {
        let world = TestWorld::two_agents();
        let ctx = world.ctx("pane-agy");
        let resp =
            handle_message(r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#, &ctx).unwrap();
        let tools = resp["result"]["tools"]
            .as_array()
            .expect("tools must be an array");
        let names: Vec<&str> = tools
            .iter()
            .map(|tool| tool["name"].as_str().expect("tool name"))
            .collect();
        assert_eq!(
            names,
            vec![
                "namedrop_roster",
                "namedrop_send",
                "namedrop_reply",
                "namedrop_inbox",
                "namedrop_name",
                "namedrop_handoff",
                "namedrop_context",
                "namedrop_remind",
            ]
        );
        for tool in tools {
            assert!(
                !tool["description"].as_str().unwrap_or("").is_empty(),
                "tool description missing: {tool}"
            );
            assert_eq!(
                tool["inputSchema"]["type"], "object",
                "inputSchema must be object schema: {tool}"
            );
            assert!(
                tool["inputSchema"]["properties"].is_object(),
                "inputSchema.properties must be object: {tool}"
            );
        }
    }

    #[test]
    fn tools_call_exercises_roster_send_urgent_inbox_reply_handoff_and_remind() {
        let world = TestWorld::two_agents();
        let agy = world.ctx("pane-agy");
        let pi = world.ctx("pane-pi");

        // 1. namedrop_roster
        let (roster, is_err) = call_tool(&agy, "namedrop_roster", json!({}));
        assert!(!is_err, "roster failed: {roster}");
        let aliases: Vec<&str> = roster["addresses"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|a| a["alias"].as_str())
            .collect();
        assert!(aliases.contains(&"lead") && aliases.contains(&"reviewer"));

        // 2. namedrop_handoff preview
        let (preview, is_err) = call_tool(
            &agy,
            "namedrop_handoff",
            json!({ "action": "preview", "body": "@reviewer check src/mcp.rs" }),
        );
        assert!(!is_err, "preview failed: {preview}");
        assert_eq!(preview["recipients"].as_array().unwrap().len(), 1);

        // 3. namedrop_send (with urgent: true) from @lead -> @reviewer
        let (sent, is_err) = call_tool(
            &agy,
            "namedrop_send",
            json!({
                "recipients": ["@reviewer"],
                "body": "Please audit the MCP handler.",
                "urgent": true
            }),
        );
        assert!(!is_err, "send failed: {sent}");
        assert_eq!(sent["urgent"], true);
        let urgent = take_urgent_deliveries(&world.state, "pi-session-2");
        assert_eq!(urgent.len(), 1);
        assert_eq!(urgent[0].body, "Please audit the MCP handler.");
        assert_eq!(urgent[0].from.as_deref(), Some("@lead"));

        // Lease the queued delivery to @reviewer so @reviewer can inspect inbox & reply
        let ns = StateNamespace::for_space("rex:/tmp/namedrop-mcp-test.sock", "space-1");
        let mut store = StateStore::open(&world.state).unwrap();
        let attempt_id = store
            .transaction(|tx| {
                let candidate = tx
                    .dispatch_candidate(&ns, &PaneAddressId::new("addr-pi"))?
                    .expect("queued candidate for pi");
                let attr = MutationAttribution::new(ActorKind::Plugin, "test", 2_000);
                let lease = LeaseDraft {
                    attempt_id: DeliveryAttemptId::new("attempt-mcp-1"),
                    binding_id: candidate.binding_id,
                    agent_session_id: candidate.agent_session_id,
                    retry_of_attempt_id: None,
                    owner: "test".to_owned(),
                    acquired_at_ms: 2_000,
                    expires_at_ms: 32_000,
                };
                let leased = tx
                    .lease_mailbox_head(&ns, &PaneAddressId::new("addr-pi"), &lease, &attr)?
                    .expect("leased");
                tx.transition_delivery_attempt(
                    &ns,
                    &leased.attempt_id,
                    DeliveryState::Submitted,
                    &attr,
                )?;
                tx.ensure_delivery_attempt_acknowledged(
                    &ns,
                    &leased.attempt_id,
                    &leased.agent_session_id,
                    &attr,
                )?;
                Ok(leased.attempt_id.as_str().to_owned())
            })
            .unwrap();

        // 4. namedrop_inbox on @reviewer
        let (inbox, is_err) = call_tool(&pi, "namedrop_inbox", json!({}));
        assert!(!is_err, "inbox failed: {inbox}");
        assert_eq!(inbox["envelopes"].as_array().unwrap().len(), 1);
        assert_eq!(
            inbox["envelopes"][0]["control"]["attempt_id"],
            json!(attempt_id)
        );

        // 5. namedrop_reply on @reviewer
        let (replied, is_err) = call_tool(
            &pi,
            "namedrop_reply",
            json!({
                "attempt_id": attempt_id,
                "body": "Looks solid, approved."
            }),
        );
        assert!(!is_err, "reply failed: {replied}");
        assert!(replied["message_id"].as_str().is_some());

        // 6. namedrop_context list (no open deliveries left -> empty list)
        let (contexts, is_err) = call_tool(&pi, "namedrop_context", json!({ "action": "list" }));
        assert!(!is_err, "context list failed: {contexts}");
        assert_eq!(contexts["contexts"], json!([]));

        // 7. namedrop_remind set -> list -> cancel
        let (rem_set, is_err) = call_tool(
            &agy,
            "namedrop_remind",
            json!({
                "action": "set",
                "delay_seconds": 120,
                "message": "Check CI status"
            }),
        );
        assert!(!is_err, "remind set failed: {rem_set}");
        let reminder_id = rem_set["reminder_id"].as_str().expect("reminder_id");

        let (rem_list, is_err) = call_tool(&agy, "namedrop_remind", json!({ "action": "list" }));
        assert!(!is_err, "remind list failed: {rem_list}");
        assert_eq!(rem_list["reminders"].as_array().unwrap().len(), 1);

        let (rem_cancel, is_err) = call_tool(
            &agy,
            "namedrop_remind",
            json!({ "action": "cancel", "reminder_id": reminder_id }),
        );
        assert!(!is_err, "remind cancel failed: {rem_cancel}");

        // 8. namedrop_name (update persona on current pane)
        let (named, is_err) = call_tool(
            &agy,
            "namedrop_name",
            json!({
                "alias": "lead",
                "persona": "Systems architect",
                "pane_type": "agent"
            }),
        );
        assert!(!is_err, "name failed: {named}");
        assert_eq!(named["alias"], "@lead");

        // 9. Unknown tool returns MCP isError: true
        let (unknown_tool, is_err) = call_tool(&agy, "namedrop_nonexistent", json!({}));
        assert!(is_err);
        assert!(
            unknown_tool.as_str().unwrap_or("").contains("unknown tool"),
            "{unknown_tool}"
        );
    }

    #[test]
    fn namedrop_reply_supports_no_reply_settlement() {
        let world = TestWorld::two_agents();
        let agy = world.ctx("pane-agy");
        let pi = world.ctx("pane-pi");

        let (sent, is_err) = call_tool(
            &agy,
            "namedrop_send",
            json!({
                "recipients": ["@reviewer"],
                "body": "FYI: build is green."
            }),
        );
        assert!(!is_err, "send failed: {sent}");

        let ns = StateNamespace::for_space("rex:/tmp/namedrop-mcp-test.sock", "space-1");
        let mut store = StateStore::open(&world.state).unwrap();
        let attempt_id = store
            .transaction(|tx| {
                let candidate = tx
                    .dispatch_candidate(&ns, &PaneAddressId::new("addr-pi"))?
                    .expect("queued candidate");
                let attr = MutationAttribution::new(ActorKind::Plugin, "test", 3_000);
                let lease = LeaseDraft {
                    attempt_id: DeliveryAttemptId::new("attempt-noreply-1"),
                    binding_id: candidate.binding_id,
                    agent_session_id: candidate.agent_session_id,
                    retry_of_attempt_id: None,
                    owner: "test".to_owned(),
                    acquired_at_ms: 3_000,
                    expires_at_ms: 33_000,
                };
                let leased = tx
                    .lease_mailbox_head(&ns, &PaneAddressId::new("addr-pi"), &lease, &attr)?
                    .expect("leased");
                tx.transition_delivery_attempt(
                    &ns,
                    &leased.attempt_id,
                    DeliveryState::Submitted,
                    &attr,
                )?;
                tx.ensure_delivery_attempt_acknowledged(
                    &ns,
                    &leased.attempt_id,
                    &leased.agent_session_id,
                    &attr,
                )?;
                Ok(leased.attempt_id.as_str().to_owned())
            })
            .unwrap();

        let (settled, is_err) = call_tool(
            &pi,
            "namedrop_reply",
            json!({
                "attempt_id": attempt_id,
                "no_reply": true,
                "reason": "Informational update acknowledged."
            }),
        );
        assert!(!is_err, "no_reply failed: {settled}");
        assert_eq!(settled["disposition"], "no_reply");
        assert_eq!(settled["reason"], "Informational update acknowledged.");
    }

    #[test]
    fn unix_ms_to_rfc3339_formats_utc_timestamps_accurately() {
        assert_eq!(unix_ms_to_rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(
            unix_ms_to_rfc3339(1_709_164_800_000),
            "2024-02-29T00:00:00Z"
        );
        assert_eq!(
            unix_ms_to_rfc3339(1_793_880_000_123),
            "2026-11-05T12:00:00.123Z"
        );
    }
}
