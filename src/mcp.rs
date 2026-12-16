//! Built-in zero-dependency JSON-RPC 2.0 stdio MCP server (`namedrop mcp`).
//!
//! Speaks Model Context Protocol (`2024-11-05`) over line-delimited JSON on
//! stdin/stdout. Never writes diagnostics to stdout (only JSON-RPC responses);
//! any transport diagnostics go to stderr.

use crate::{
    AgentConfigDirectories, AgentRuntime, AgentSessionId, Clock, DeliveryAttemptId,
    DeliveryEnvelope, IdGenerator, InheritedDirectories, IntegrationToolInvocation,
    LifecycleRuntime, PaneAddressId, ProcessIds, SpaceId, StateStore, SystemClock,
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
    state_directory: PathBuf,
    endpoint: Option<String>,
    explicit_endpoint: Option<String>,
    space: Option<String>,
    pane: Option<String>,
    cwd: PathBuf,
    home_directory: Option<PathBuf>,
    conversation_id: Option<String>,
    mux: Option<Arc<dyn Mux>>,
}

impl std::fmt::Debug for McpContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpContext")
            .field("state_directory", &self.state_directory)
            .field("endpoint", &self.endpoint)
            .field("explicit_endpoint", &self.explicit_endpoint)
            .field("space", &self.space)
            .field("pane", &self.pane)
            .field("cwd", &self.cwd)
            .field("home_directory", &self.home_directory)
            .field("conversation_id", &self.conversation_id)
            .field("has_mux", &self.mux.is_some())
            .finish()
    }
}

impl McpContext {
    /// Discover state directory, Rex endpoint/space/pane, and conversation ID
    /// from the live environment (`$REX_BLOCK`, `$ANTIGRAVITY_CONVERSATION_ID`,
    /// `$PI_SESSION_ID`, `$NAMEDROP_*`).
    #[must_use]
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
                    let skip_subagent = agent_rt == AgentRuntime::Agy
                        && crate::agy_hook::is_subagent_hook_context(
                            state,
                            place.pane.as_ref().map(crate::mux::PaneId::as_str),
                            cid,
                            None,
                            &ThisProcess,
                        );
                    if !skip_subagent {
                        let _ = place.bind(
                            state,
                            &AgentSessionId::new(cid),
                            agent_rt,
                            &crate::mux::processes::ThisMachine,
                            SystemClock.now_unix_ms(),
                        );
                    }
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
            explicit_endpoint: endpoint.map(str::to_owned),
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
    #[must_use]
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
            explicit_endpoint: None,
            space,
            pane,
            cwd,
            home_directory: None,
            conversation_id: None,
            mux: Some(mux),
        }
    }

    /// Override the home directory used when resolving user-level config.
    #[must_use]
    pub fn with_home_directory(mut self, home_directory: PathBuf) -> Self {
        self.home_directory = Some(home_directory);
        self
    }

    /// Bind an explicit agent conversation or session ID for live pane recovery.
    #[must_use]
    pub fn with_conversation_id(mut self, conversation_id: impl Into<String>) -> Self {
        self.conversation_id = Some(conversation_id.into());
        self
    }

    /// Pin an explicit Rex endpoint, keeping `endpoint` and `explicit_endpoint` in sync.
    #[must_use]
    pub fn with_explicit_endpoint(mut self, endpoint: impl Into<String>) -> Self {
        let endpoint = endpoint.into();
        self.endpoint = Some(endpoint.clone());
        self.explicit_endpoint = Some(endpoint);
        self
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
            let (space, pane) = resolve_live_location(
                mux,
                self.space.clone(),
                pane_override
                    .map(str::to_owned)
                    .or_else(|| self.pane.clone()),
                pane_override,
                self.conversation_id.as_deref(),
            );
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
        let place = if let Some(explicit) = self.explicit_endpoint.as_deref() {
            let flags = Flags {
                endpoint: Some(explicit),
                space: self.space.as_deref(),
                pane: pane_override.or(self.pane.as_deref()),
                plugin_state: Some(&self.state_directory),
            };
            let Home::Rex(place) = home::resolve(&flags, inherited)?;
            place
        } else {
            let live_flags = Flags {
                endpoint: None,
                space: None,
                pane: pane_override,
                plugin_state: Some(&self.state_directory),
            };
            let resolved = home::resolve(&live_flags, inherited).or_else(|_| {
                let fallback_flags = Flags {
                    endpoint: self.endpoint.as_deref(),
                    space: self.space.as_deref(),
                    pane: pane_override.or(self.pane.as_deref()),
                    plugin_state: Some(&self.state_directory),
                };
                home::resolve(&fallback_flags, inherited)
            })?;
            let Home::Rex(place) = resolved;
            place
        };
        let _ = crate::rex_bridge::ensure(&self.state_directory, &place.endpoint);
        let mux = crate::mux::connect_inherited(
            &self.state_directory,
            &place.endpoint,
            Budget::ADAPTER_DEFAULT,
            Arc::default(),
            inherited,
        )
        .map_err(|error| error.to_string())?;

        let (space, pane) = resolve_live_location(
            &mux,
            place.space.map(|s| s.as_str().to_owned()),
            place.pane.map(|p| p.as_str().to_owned()),
            pane_override,
            self.conversation_id.as_deref(),
        );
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

/// Verify cached MCP space/pane coordinates against the live multiplexer.
///
/// Long-lived `namedrop mcp` processes started in an earlier Rex session keep
/// their startup `space`/`pane` cached; if that session closed or the pane
/// moved, clear the stale coordinates and recover via live pane lookup,
/// exact `conversation_id` matching, or `cwd` worktree discovery.
fn resolve_live_location<M: crate::mux::MuxRead>(
    mux: &M,
    mut space: Option<String>,
    mut pane: Option<String>,
    pane_override: Option<&str>,
    conversation_id: Option<&str>,
) -> (Option<String>, Option<String>) {
    if let Some(space_id) = space.as_deref()
        && crate::discover_worktree_for_workspace(mux, space_id).is_err()
    {
        space = None;
    }
    if pane_override.is_none()
        && let Some(p) = pane.as_deref()
    {
        match crate::pane_workspace(mux, p) {
            Ok(actual_space) => {
                if space.as_deref() != Some(actual_space.as_str()) {
                    space = Some(actual_space);
                }
            }
            Err(_) => {
                pane = None;
            }
        }
    }
    if space.is_none()
        && let Some(p) = pane.as_deref()
        && let Ok(found_space) = crate::pane_workspace(mux, p)
    {
        space = Some(found_space);
    }
    if (space.is_none() || pane.is_none())
        && let Some(cid) = conversation_id
        && let Some((found_space, found_pane)) = crate::locate_agent_session_pane(mux, cid)
    {
        if pane.is_none() {
            space = Some(found_space);
            pane = Some(found_pane);
        } else if space.is_none() {
            space = Some(found_space);
        }
    }
    (space, pane)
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
#[must_use]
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
            "description": "Reply to or explicitly settle a received delivery attempt. Held attempts cannot be answered or settled here; stop and ask the human before cancelling.",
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

pub(crate) fn discover_runtime_worktree<M, C, I>(
    runtime: &LifecycleRuntime<'_, M, C, I>,
) -> Result<crate::DiscoveredWorktree, String>
where
    M: Mux,
{
    match runtime.workspace_id {
        Some(workspace_id) => crate::discover_worktree_for_workspace(runtime.mux, workspace_id),
        None => crate::discover_worktree(runtime.mux, runtime.cwd),
    }
}

pub(crate) fn read_other_sessions<M, C, I>(runtime: &LifecycleRuntime<'_, M, C, I>) -> Value
where
    M: Mux,
    C: Clock,
    I: IdGenerator,
{
    let Ok(discovered) = discover_runtime_worktree(runtime) else {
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

fn prepare_mcp_send_source(args: &SendArgs) -> Result<(&str, String), String> {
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
    Ok((body, source))
}

fn execute_mcp_send<M, C, I>(
    args: &SendArgs,
    request_id: String,
    runtime: &LifecycleRuntime<'_, M, C, I>,
) -> Result<Value, String>
where
    M: Mux,
    C: Clock,
    I: IdGenerator,
{
    let (body, source) = prepare_mcp_send_source(args)?;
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
        "request_id": request_id,
        "source": source,
        "author_kind": "agent_session",
    });
    if args.urgent {
        send_input["urgent"] = json!(true);
    }
    if let Some(ref coord_id) = coordination_id {
        send_input["coordination_id"] = json!(coord_id);
    }
    crate::validate_message_input("send", send_input.clone())?;
    let mut receipt = crate::execute_message_operation("send", send_input, runtime)?;

    if let Some(coord_id) = coordination_id {
        receipt["coordination_id"] = json!(coord_id);
    }
    Ok(receipt)
}

fn call_send(args: Value, ctx: &McpContext) -> Result<Value, String> {
    let args: SendArgs = serde_json::from_value(args).map_err(crate::input_schema_error)?;
    let _ = prepare_mcp_send_source(&args)?;
    ctx.with_runtime(None, |runtime| {
        let mut receipt = execute_mcp_send(&args, runtime.ids.next_id("mcp-send"), runtime)?;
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
        let reply_input = build_bound_reply_input(&envelope, body, ReplyContextDirective::None)?;
        let expanded = crate::expand_attempt_reply(reply_input, Some(runtime.state_directory))?;
        crate::validate_message_input("reply", expanded.clone())?;
        let mut result = crate::execute_message_operation("reply", expanded, runtime)?;
        if ctx.mux.is_none() {
            schedule_mailbox_wake(runtime, &mut result);
        }
        Ok(result)
    })
}

pub(crate) enum ReplyContextDirective<'a> {
    None,
    RequestContext,
    DeclineContextRequest(&'a str),
}

pub(crate) fn load_attempt_envelope<M, C, I>(
    runtime: &LifecycleRuntime<'_, M, C, I>,
    attempt_id: &str,
) -> Result<DeliveryEnvelope, String>
where
    M: Mux,
    C: Clock,
    I: IdGenerator,
{
    let discovered = discover_runtime_worktree(runtime)?;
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

pub(crate) fn build_bound_reply_input(
    envelope: &DeliveryEnvelope,
    body: &str,
    directive: ReplyContextDirective<'_>,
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
    match directive {
        ReplyContextDirective::None => {}
        ReplyContextDirective::RequestContext => {
            input["request_context"] = json!(true);
            if let Some(obj) = input.as_object_mut() {
                obj.remove("context");
            }
        }
        ReplyContextDirective::DeclineContextRequest(grant_id) => {
            input["decline_context_request"] = json!(grant_id);
            if let Some(obj) = input.as_object_mut() {
                obj.remove("context");
                obj.remove("request_context");
            }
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
        execute_unified_inbox(args.include_settled, runtime)
    })
}

pub(crate) fn execute_unified_inbox<M, C, I>(
    include_settled: bool,
    runtime: &LifecycleRuntime<'_, M, C, I>,
) -> Result<Value, String>
where
    M: Mux,
    C: Clock,
    I: IdGenerator,
{
    let (envelopes, held_pointers, inbox_note) =
        match crate::execute_integration_operation("delivery.inbox", json!({}), runtime) {
            Ok(val) => (
                val.get("envelopes").cloned().unwrap_or_else(|| json!([])),
                val.get("held").cloned(),
                val.get("inbox_note")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            ),
            Err(error) => (json!([]), None, Some(error)),
        };

    let discovered = discover_runtime_worktree(runtime)?;
    let namespace = discovered.namespace(runtime.session_socket_id);

    let (queued, inflight, held, attention_items) = if let Some(mut store) =
        StateStore::open_read_only(runtime.state_directory).map_err(|error| error.to_string())?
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
                let matches_scope =
                    |addr: &PaneAddressId| my_address_id.as_ref().is_none_or(|mine| mine == addr);

                let queued: Vec<Value> = tx
                    .queued_mailbox_heads(&namespace)?
                    .into_iter()
                    .filter(|(addr, _, _)| matches_scope(addr))
                    .map(|(addr, delivery_id, created_at_ms)| {
                        let alias = addresses
                            .iter()
                            .find(|a| a.id == addr)
                            .map_or("", |a| a.alias.as_str());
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
    if include_settled
        && let Ok(status) = crate::execute_handoff_operation(
            "handoff.status",
            json!({ "include_completed": true, "limit": 20, "offset": 0 }),
            runtime,
        )
    {
        response["settled_handoffs"] = status;
    }
    Ok(response)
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
            Some(id) => resolve_handoff_results_by_id(id, runtime),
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

pub(crate) fn resolve_handoff_results_by_id<M, C, I>(
    id: &str,
    runtime: &LifecycleRuntime<'_, M, C, I>,
) -> Result<Value, String>
where
    M: Mux,
    C: Clock,
    I: IdGenerator,
{
    if id.starts_with("message-") {
        crate::execute_handoff_operation("handoff.results", json!({ "message_id": id }), runtime)
    } else {
        crate::execute_handoff_operation(
            "handoff.results",
            json!({ "coordination_id": id }),
            runtime,
        )
        .or_else(|primary| {
            crate::execute_handoff_operation(
                "handoff.results",
                json!({ "message_id": id }),
                runtime,
            )
            .map_err(|fallback| format!("{primary}; message_id fallback failed: {fallback}"))
        })
    }
}

pub(crate) fn collect_reconciled_assignments<M, C, I>(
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
        "request" => {
            let mut result = context_request(&args, runtime)?;
            if ctx.mux.is_none() {
                schedule_mailbox_wake(runtime, &mut result);
            }
            Ok(result)
        }
        "read" => context_read(&args, runtime),
        other => Err(format!(
            "unsupported context action `{other}`; expected list, grant, request, or read"
        )),
    })
}

pub(crate) fn context_list_attempt<M, C, I>(
    attempt_id: &str,
    target: Option<&str>,
    runtime: &LifecycleRuntime<'_, M, C, I>,
) -> Result<Value, String>
where
    M: Mux,
    C: Clock,
    I: IdGenerator,
{
    let envelope = load_attempt_envelope(runtime, attempt_id)?;
    let inspected = if let Some(target) = target {
        let clean = target.trim_start_matches('@');
        let ref_addr = envelope
            .control
            .context_references
            .iter()
            .find(|r| r.alias == clean || r.address_id.as_str() == clean)
            .map_or_else(|| clean.to_owned(), |r| r.address_id.as_str().to_owned());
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
    Ok(json!({
        "attempt_id": attempt_id,
        "thread_id": envelope.control.thread_id,
        "message_id": envelope.control.message_id,
        "attached_context": envelope.control.attached_context,
        "context_request": envelope.control.context_request,
        "context_references": envelope.control.context_references,
        "inspected": inspected,
    }))
}

pub(crate) fn context_list_inbox<M, C, I>(
    runtime: &LifecycleRuntime<'_, M, C, I>,
) -> Result<Value, String>
where
    M: Mux,
    C: Clock,
    I: IdGenerator,
{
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

pub(crate) fn build_diff_context_snapshot<S: AsRef<str>>(
    discovered: &crate::DiscoveredWorktree,
    paths: &[S],
) -> (bool, Value) {
    let evidence: Vec<Value> = paths
        .iter()
        .map(|path| path.as_ref().trim())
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
    (capture_git_state, snapshot)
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
    let target = args
        .target
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let Some(attempt_id) = args
        .attempt_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return context_list_attempt(attempt_id, target, runtime);
    }
    if let Some(target) = target {
        return crate::execute_context_operation(
            "context.inspect",
            json!({ "thread_id": target }),
            runtime,
        );
    }
    context_list_inbox(runtime)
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
    let discovered = discover_runtime_worktree(runtime)?;
    let (capture_git_state, snapshot) = build_diff_context_snapshot(&discovered, &args.paths);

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
    let reply_input =
        build_bound_reply_input(&envelope, &body, ReplyContextDirective::RequestContext)?;
    let expanded = crate::expand_attempt_reply(reply_input, Some(runtime.state_directory))?;
    crate::validate_message_input("reply", expanded.clone())?;
    crate::execute_message_operation("reply", expanded, runtime)
}

pub(crate) fn read_context_paths<M, C, I>(
    grant_id: &str,
    paths: &[String],
    runtime: &LifecycleRuntime<'_, M, C, I>,
) -> Result<Value, String>
where
    M: Mux,
    C: Clock,
    I: IdGenerator,
{
    let mut reads = Vec::with_capacity(paths.len());
    for raw_path in paths {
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
        .or_else(|primary| {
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
            .map_err(|fallback| format!("{primary}; file fallback failed: {fallback}"))
        })?;
        reads.push(json!({ "path": path, "result": read }));
    }
    Ok(json!({ "grant_id": grant_id, "reads": reads }))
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
    read_context_paths(grant_id, &args.paths, runtime)
}

pub(crate) fn resolve_address_id<M, C, I>(
    runtime: &LifecycleRuntime<'_, M, C, I>,
    discovered: &crate::DiscoveredWorktree,
    target: &str,
) -> Result<String, String>
where
    M: Mux,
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

pub(crate) fn lookup_attempt_message_id(
    state_directory: &Path,
    attempt_id: &str,
) -> Result<crate::MessageId, String> {
    StateStore::open_read_only(state_directory)
        .map_err(|error| error.to_string())?
        .and_then(|mut store| {
            store
                .transaction(|tx| tx.delivered_message_of_attempt(attempt_id))
                .ok()
                .flatten()
        })
        .ok_or_else(|| format!("attempt_id `{attempt_id}` names no Delivery Attempt in this state"))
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
                    payload["at"] = json!(unix_ms_to_rfc3339(at_ms)?);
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
                let message_id = lookup_attempt_message_id(runtime.state_directory, attempt_id)?;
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
pub(crate) fn unix_ms_to_rfc3339(ms: u64) -> Result<String, String> {
    let total_secs = ms / 1_000;
    let millis = ms % 1_000;
    let days = total_secs / 86_400;
    let rem_secs = total_secs % 86_400;
    let hour = rem_secs / 3_600;
    let minute = (rem_secs % 3_600) / 60;
    let second = rem_secs % 60;

    let z = days
        .checked_add(719_468)
        .ok_or_else(|| format!("at_unix_ms `{ms}` out of range"))?;
    let era = z / 146_097;
    let doe = z % 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + u64::from(month <= 2);
    if year > 9_999 {
        return Err(format!("at_unix_ms `{ms}` exceeds RFC 3339 year 9999"));
    }

    Ok(if millis == 0 {
        format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
    } else {
        format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
    })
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
mod tests;
