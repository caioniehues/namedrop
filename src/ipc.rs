//! Local Unix-socket NDJSON IPC server hosted by `namedrop rex bridge`.
//!
//! Live `pi` extensions connect to `<state>/ipc.sock` so the bridge can track
//! active sessions, push deliveries directly without terminal keystroke
//! emulation, intercept leading `@mentions`, inject once-per-session policy and
//! unseen roster deltas, auto-settle final replies, and dispatch the 8 unified
//! Namedrop tools over a single zero-dependency transport.

use crate::{
    ActorKind, AgentSessionId, Clock, DeliveryAttemptId, DeliveryReplyMode, IdGenerator,
    InheritedDirectories, IntegrationToolInvocation, LifecycleRuntime, MutationAttribution,
    ProcessIds, SpaceId, StateNamespace, StateStore, SystemClock, collaboration_executable,
    execute_context_operation, execute_handoff_operation, execute_integration_operation,
    execute_lifecycle_operation, execute_message_operation, execute_reminder_operation,
    expand_attempt_reply,
    final_reply::{self, BoundOperation, FinalText, HostTurn, STOP_NO_REPLY, StopFacts},
    message::{carries_leading_mentions, literal_leading_mentions},
    mux::{Budget, Endpoint, Mux},
    pane_workspace,
    persona::{
        CONTEXT_BUDGET, ROSTER_MARKER, session_policy, session_policy_text, workspace_context,
    },
    settings::ipc_socket_path,
    shown_roster::{Reader, forget, unseen},
    status_queue::{self, Marker},
    tool_environment, validate_message_input,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::{
    collections::HashMap,
    fs,
    io::{self, BufRead, BufReader, Write},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
        unix::{
            fs::{MetadataExt, PermissionsExt},
            net::{UnixListener, UnixStream},
        },
    },
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};

const MAX_LINE_BYTES: usize = 1024 * 1024;
const DELIVERY_ACK_TIMEOUT: Duration = Duration::from_secs(2);
const WRITE_TIMEOUT: Duration = Duration::from_secs(2);
const CLIENT_DISPATCH_READ_TIMEOUT: Duration = Duration::from_secs(4);
const CLIENT_QUERY_TIMEOUT: Duration = Duration::from_millis(500);

/// Metadata for a live agent session connected to the bridge IPC socket.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct LiveSessionInfo {
    pub runtime: String,
    pub session_id: String,
    pub pane_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub space_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alias: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_tokens: Option<u64>,
}

/// Request payload for pushing a delivery directly to a live connected `pi` session.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct PiDeliveryRequest {
    pub pane_id: String,
    pub session_id: String,
    pub attempt_id: String,
    pub delivery_id: String,
    pub message_id: String,
    pub thread_id: String,
    pub sender: String,
    pub body: String,
    pub envelope: String,
    pub urgent: bool,
}

/// Owns the background IPC accept thread and unlinks the Unix socket on drop.
pub struct ServerHandle {
    socket_path: PathBuf,
    socket_id: Option<(u64, u64)>,
    shutdown: Arc<AtomicBool>,
    wake: Arc<WakePipe>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Drop for ServerHandle {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        self.wake.wake();
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
        let matches_ours = match (self.socket_id, fs::symlink_metadata(&self.socket_path)) {
            (Some((dev, ino)), Ok(meta)) => (meta.dev(), meta.ino()) == (dev, ino),
            (None, Ok(_)) => true,
            (_, Err(_)) => false,
        };
        if matches_ours {
            let _ = fs::remove_file(&self.socket_path);
        }
    }
}

struct WakePipe {
    read: OwnedFd,
    write: OwnedFd,
}

impl WakePipe {
    fn new() -> io::Result<Self> {
        let mut fds = [0; 2];
        // SAFETY: `pipe` initializes the two-element descriptor array on success.
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `pipe` just returned two fresh descriptors owned solely here.
        let (read, write) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
        for fd in [&read, &write] {
            // SAFETY: `fcntl` modifies flags only on descriptors owned by `Self`.
            unsafe {
                libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC);
                let flags = libc::fcntl(fd.as_raw_fd(), libc::F_GETFL);
                if flags >= 0 {
                    libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK);
                }
            }
        }
        Ok(Self { read, write })
    }

    fn read_fd(&self) -> RawFd {
        self.read.as_raw_fd()
    }

    fn wake(&self) {
        let byte = [1u8];
        // SAFETY: writes one byte from a live stack array to our owned non-blocking pipe.
        let _ = unsafe { libc::write(self.write.as_raw_fd(), byte.as_ptr().cast(), 1) };
    }
}

struct AckResult {
    accepted: bool,
    error: Option<String>,
}

struct SessionEntry {
    conn_id: u64,
    writer: Arc<Mutex<UnixStream>>,
    runtime: String,
    session_id: String,
    pane_id: String,
    space_id: Option<String>,
    alias: Option<String>,
    cwd: Option<String>,
    model: Option<String>,
    state: String,
    context_tokens: Option<u64>,
    policy_sent: bool,
}

impl SessionEntry {
    fn info(&self) -> LiveSessionInfo {
        LiveSessionInfo {
            runtime: self.runtime.clone(),
            session_id: self.session_id.clone(),
            pane_id: self.pane_id.clone(),
            space_id: self.space_id.clone(),
            alias: self.alias.clone(),
            cwd: self.cwd.clone(),
            model: self.model.clone(),
            state: self.state.clone(),
            context_tokens: self.context_tokens,
        }
    }
}

#[derive(Default)]
struct Hub {
    next_conn_id: u64,
    sessions: HashMap<u64, SessionEntry>,
    by_pane: HashMap<String, u64>,
    by_session: HashMap<String, u64>,
    pending_acks: HashMap<String, (u64, mpsc::Sender<AckResult>)>,
}

impl Hub {
    fn register(&mut self, entry: SessionEntry) {
        let conn_id = entry.conn_id;
        if let Some(previous) = self.sessions.remove(&conn_id) {
            self.remove_indices_for(conn_id, &previous.pane_id, &previous.session_id);
        }
        if !entry.pane_id.is_empty() {
            self.by_pane.insert(entry.pane_id.clone(), conn_id);
        }
        if !entry.session_id.is_empty() {
            self.by_session.insert(entry.session_id.clone(), conn_id);
        }
        self.sessions.insert(conn_id, entry);
    }

    fn unregister(&mut self, conn_id: u64) {
        if let Some(removed) = self.sessions.remove(&conn_id) {
            self.remove_indices_for(conn_id, &removed.pane_id, &removed.session_id);
        }
        // Dropping pending senders immediately wakes any in-flight `dispatch_to_pi`
        // for this disconnected client instead of waiting for the ack timeout.
        self.pending_acks
            .retain(|_, (owner_conn_id, _)| *owner_conn_id != conn_id);
    }

    fn remove_indices_for(&mut self, conn_id: u64, pane_id: &str, session_id: &str) {
        if !pane_id.is_empty() && self.by_pane.get(pane_id) == Some(&conn_id) {
            self.by_pane.remove(pane_id);
        }
        if !session_id.is_empty() && self.by_session.get(session_id) == Some(&conn_id) {
            self.by_session.remove(session_id);
        }
    }

    fn find_target(
        &self,
        pane_id: &str,
        session_id: &str,
    ) -> Option<(u64, Arc<Mutex<UnixStream>>)> {
        let conn_id = (!pane_id.is_empty())
            .then(|| self.by_pane.get(pane_id).copied())
            .flatten()
            .or_else(|| {
                (!session_id.is_empty())
                    .then(|| self.by_session.get(session_id).copied())
                    .flatten()
            })?;
        let entry = self.sessions.get(&conn_id)?;
        Some((conn_id, Arc::clone(&entry.writer)))
    }
}

struct ServerContext {
    state: PathBuf,
    endpoint: Endpoint,
    hub: Arc<Mutex<Hub>>,
    ids: Arc<ProcessIds>,
}

struct ConnectionCleanup {
    conn_id: u64,
    hub: Arc<Mutex<Hub>>,
}

impl Drop for ConnectionCleanup {
    fn drop(&mut self) {
        lock_mutex(&self.hub).unregister(self.conn_id);
    }
}

#[derive(Clone)]
struct SessionSnapshot {
    session_id: String,
    pane_id: String,
    space_id: Option<String>,
    cwd: Option<String>,
    policy_sent: bool,
}

fn lock_mutex<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Starts the Unix-socket NDJSON IPC server at `<state>/ipc.sock` with mode `0o600`.
pub fn start(state: &Path, endpoint: &Endpoint) -> io::Result<ServerHandle> {
    let socket_path = ipc_socket_path(state);
    if let Some(parent) = socket_path.parent() {
        fs::create_dir_all(parent)?;
    }
    match fs::remove_file(&socket_path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let listener = UnixListener::bind(&socket_path)?;
    fs::set_permissions(&socket_path, fs::Permissions::from_mode(0o600))?;
    listener.set_nonblocking(true)?;
    let socket_id = fs::symlink_metadata(&socket_path)
        .ok()
        .map(|meta| (meta.dev(), meta.ino()));
    let shutdown = Arc::new(AtomicBool::new(false));
    let wake = Arc::new(WakePipe::new()?);
    let ctx = Arc::new(ServerContext {
        state: state.to_path_buf(),
        endpoint: endpoint.clone(),
        hub: Arc::new(Mutex::new(Hub::default())),
        ids: Arc::new(ProcessIds::default()),
    });
    let thread = thread::Builder::new()
        .name("namedrop-ipc".to_owned())
        .spawn({
            let shutdown = Arc::clone(&shutdown);
            let wake = Arc::clone(&wake);
            move || accept_loop(listener, ctx, shutdown, wake)
        })?;
    Ok(ServerHandle {
        socket_path,
        socket_id,
        shutdown,
        wake,
        thread: Some(thread),
    })
}

/// Attempts to push a delivery directly to a live `pi` session via the bridge IPC socket.
///
/// Returns:
/// - `None` if the IPC socket is unavailable or the target pane/session is not connected.
/// - `Some(Ok(mode))` if pushed and acknowledged (`"steer"` or `"followUp"`).
/// - `Some(Err(reason))` if the client rejected the delivery or failed to acknowledge.
pub fn try_dispatch_to_pi(state: &Path, req: &PiDeliveryRequest) -> Option<Result<String, String>> {
    let payload = json!({
        "id": "dispatch-to-pi",
        "type": "dispatch_to_pi",
        "pane_id": req.pane_id,
        "session_id": req.session_id,
        "attempt_id": req.attempt_id,
        "delivery_id": req.delivery_id,
        "message_id": req.message_id,
        "thread_id": req.thread_id,
        "sender": req.sender,
        "body": req.body,
        "envelope": req.envelope,
        "urgent": req.urgent,
    });
    let response = client_rpc(state, &payload, CLIENT_DISPATCH_READ_TIMEOUT).ok()?;
    if response["ok"] != true {
        let message = response["error"]
            .as_str()
            .unwrap_or("IPC dispatch_to_pi failed")
            .to_owned();
        return Some(Err(message));
    }
    let result = &response["result"];
    if result["delivered"] == true {
        let mode = result["mode"].as_str().unwrap_or("followUp").to_owned();
        return Some(Ok(mode));
    }
    let reason = result["reason"].as_str().unwrap_or("not_delivered");
    if reason == "not_connected" {
        None
    } else {
        Some(Err(reason.to_owned()))
    }
}

/// Queries live sessions currently connected to the bridge IPC socket.
/// Returns an empty list if the bridge is not running or unreachable.
pub fn query_live_sessions(state: &Path) -> Vec<LiveSessionInfo> {
    let payload = json!({
        "id": "live-sessions",
        "type": "live_sessions",
    });
    let Ok(response) = client_rpc(state, &payload, CLIENT_QUERY_TIMEOUT) else {
        return Vec::new();
    };
    if response["ok"] != true {
        return Vec::new();
    }
    serde_json::from_value(response["result"]["sessions"].clone()).unwrap_or_default()
}

fn client_rpc(state: &Path, request: &Value, read_timeout: Duration) -> io::Result<Value> {
    let socket_path = ipc_socket_path(state);
    let mut stream = UnixStream::connect(socket_path)?;
    stream.set_write_timeout(Some(WRITE_TIMEOUT))?;
    stream.set_read_timeout(Some(read_timeout))?;
    let mut line = serde_json::to_string(request).map_err(io::Error::other)?;
    line.push('\n');
    stream.write_all(line.as_bytes())?;
    stream.flush()?;
    let mut reader = BufReader::new(stream);
    let Some(reply) = read_bounded_line(&mut reader, MAX_LINE_BYTES)? else {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "IPC bridge closed before answering",
        ));
    };
    serde_json::from_str(&reply)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error.to_string()))
}

fn accept_loop(
    listener: UnixListener,
    ctx: Arc<ServerContext>,
    shutdown: Arc<AtomicBool>,
    wake: Arc<WakePipe>,
) {
    while !shutdown.load(Ordering::SeqCst) {
        let mut fds = [
            libc::pollfd {
                fd: listener.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: wake.read_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        // SAFETY: `fds` is a live two-element pollfd array and both descriptors
        // stay open for the duration of this call.
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
        if ready < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        if shutdown.load(Ordering::SeqCst) || fds[1].revents != 0 {
            break;
        }
        if fds[0].revents & (libc::POLLERR | libc::POLLNVAL) != 0 {
            break;
        }
        if fds[0].revents == 0 {
            continue;
        }
        loop {
            match listener.accept() {
                Ok((stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_write_timeout(Some(WRITE_TIMEOUT));
                    let ctx = Arc::clone(&ctx);
                    let _ = thread::Builder::new()
                        .name("namedrop-ipc-conn".to_owned())
                        .spawn(move || handle_connection(stream, ctx));
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
    }
}

fn handle_connection(stream: UnixStream, ctx: Arc<ServerContext>) {
    let Ok(writer_stream) = stream.try_clone() else {
        return;
    };
    let writer = Arc::new(Mutex::new(writer_stream));
    let mut reader = BufReader::new(stream);
    let conn_id = {
        let mut hub = lock_mutex(&ctx.hub);
        hub.next_conn_id = hub.next_conn_id.saturating_add(1);
        hub.next_conn_id
    };
    let _cleanup = ConnectionCleanup {
        conn_id,
        hub: Arc::clone(&ctx.hub),
    };

    loop {
        let line = match read_bounded_line(&mut reader, MAX_LINE_BYTES) {
            Ok(Some(line)) => line,
            Ok(None) => break,
            Err(error) => {
                if error.kind() == io::ErrorKind::InvalidData {
                    let _ = write_json_line(
                        &writer,
                        &json!({"id": Value::Null, "ok": false, "error": error.to_string()}),
                    );
                }
                break;
            }
        };
        if line.trim().is_empty() {
            continue;
        }
        let parsed: Value = match serde_json::from_str(&line) {
            Ok(value) => value,
            Err(error) => {
                let response = json!({
                    "id": Value::Null,
                    "ok": false,
                    "error": format!("invalid JSON: {error}"),
                });
                if write_json_line(&writer, &response).is_err() {
                    break;
                }
                continue;
            }
        };
        if !parsed.is_object() {
            let response = json!({
                "id": Value::Null,
                "ok": false,
                "error": "request must be a JSON object",
            });
            if write_json_line(&writer, &response).is_err() {
                break;
            }
            continue;
        }
        let id = parsed.get("id").cloned().unwrap_or(Value::Null);
        let response = match dispatch_request(conn_id, &writer, &ctx, parsed) {
            Ok(result) => json!({"id": id, "ok": true, "result": result}),
            Err(error) => json!({"id": id, "ok": false, "error": error}),
        };
        if write_json_line(&writer, &response).is_err() {
            break;
        }
    }
}

fn read_bounded_line(
    reader: &mut BufReader<UnixStream>,
    max_bytes: usize,
) -> io::Result<Option<String>> {
    let mut buf = Vec::new();
    loop {
        let available = match reader.fill_buf() {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        if available.is_empty() {
            if buf.is_empty() {
                return Ok(None);
            }
            if buf.last() == Some(&b'\r') {
                buf.pop();
            }
            let text = String::from_utf8(buf).map_err(|error| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("invalid UTF-8: {error}"),
                )
            })?;
            return Ok(Some(text));
        }
        if let Some(newline) = memchr::memchr(b'\n', available) {
            if buf.len().saturating_add(newline) > max_bytes {
                reader.consume(newline + 1);
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("IPC line exceeds {max_bytes} byte limit"),
                ));
            }
            buf.extend_from_slice(&available[..newline]);
            reader.consume(newline + 1);
            if buf.last() == Some(&b'\r') {
                buf.pop();
            }
            let text = String::from_utf8(buf).map_err(|error| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("invalid UTF-8: {error}"),
                )
            })?;
            return Ok(Some(text));
        }
        let len = available.len();
        if buf.len().saturating_add(len) > max_bytes {
            reader.consume(len);
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("IPC line exceeds {max_bytes} byte limit"),
            ));
        }
        buf.extend_from_slice(available);
        reader.consume(len);
    }
}

fn write_json_line(writer: &Mutex<UnixStream>, value: &Value) -> io::Result<()> {
    let mut line = serde_json::to_string(value).map_err(io::Error::other)?;
    line.push('\n');
    let mut stream = lock_mutex(writer);
    stream.write_all(line.as_bytes())?;
    stream.flush()
}

fn dispatch_request(
    conn_id: u64,
    writer: &Arc<Mutex<UnixStream>>,
    ctx: &ServerContext,
    request: Value,
) -> Result<Value, String> {
    let kind = request
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(|| "request is missing string field \"type\"".to_owned())?;
    match kind {
        "hello" => handle_hello(conn_id, writer, ctx, request),
        "state_update" => handle_state_update(conn_id, ctx, request),
        "delivery_ack" => handle_delivery_ack(ctx, request),
        "prompt_intercept" => handle_prompt_intercept(conn_id, ctx, request),
        "before_turn" => handle_before_turn(conn_id, ctx),
        "auto_settle" => handle_auto_settle(conn_id, ctx, request),
        "tool" => handle_tool(conn_id, ctx, request),
        "dispatch_to_pi" => handle_dispatch_to_pi(ctx, request),
        "live_sessions" => handle_live_sessions(ctx),
        other => Err(format!("unknown IPC request type: {other}")),
    }
}

fn default_runtime() -> String {
    "pi".to_owned()
}

fn default_state() -> String {
    "idle".to_owned()
}

#[derive(Deserialize)]
struct HelloParams {
    #[serde(default = "default_runtime")]
    runtime: String,
    #[serde(default)]
    session_id: String,
    #[serde(default, alias = "pane_id")]
    rex_block: String,
    #[serde(default, alias = "space_id")]
    rex_session: Option<String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default = "default_state")]
    state: String,
    #[serde(default)]
    context_tokens: Option<u64>,
}

fn handle_hello(
    conn_id: u64,
    writer: &Arc<Mutex<UnixStream>>,
    ctx: &ServerContext,
    request: Value,
) -> Result<Value, String> {
    let params: HelloParams = serde_json::from_value(request)
        .map_err(|error| format!("invalid hello params: {error}"))?;
    if params.session_id.is_empty() && params.rex_block.is_empty() {
        return Err("hello requires session_id or rex_block".to_owned());
    }
    let space_id = resolve_space_id(ctx, params.rex_session.as_deref(), &params.rex_block);
    let mut alias: Option<String> = None;
    let mut policy: Option<String> = None;
    let mut pending: u64 = 0;

    if let Some(space) = space_id.as_deref() {
        let namespace = StateNamespace::for_space(ctx.endpoint.key.as_str(), space);
        let now_ms = SystemClock.now_unix_ms();
        let attribution = MutationAttribution::new(ActorKind::Plugin, "namedrop-ipc", now_ms);
        if let Ok(mut store) = StateStore::open(&ctx.state) {
            let _ = store.transaction(|tx| {
                let state = tx.worktree_state(&namespace)?;
                if state.is_none() {
                    let _ = tx.activate_worktree(&namespace, &attribution);
                }
                if tx
                    .worktree_state(&namespace)?
                    .is_some_and(|ws| ws.activated && !ws.deactivated)
                {
                    policy = Some(session_policy_text(ctx.endpoint.kind));
                    let addresses = tx.list_pane_addresses(&namespace)?;
                    let matched = addresses.iter().find(|addr| {
                        (!params.rex_block.is_empty()
                            && addr.pane_id.as_deref() == Some(params.rex_block.as_str()))
                            || (!params.session_id.is_empty()
                                && addr
                                    .agent_session_id
                                    .as_ref()
                                    .is_some_and(|id| id.as_str() == params.session_id))
                    });
                    if let Some(addr) = matched {
                        alias = Some(addr.alias.clone());
                        if !params.session_id.is_empty() {
                            let session = AgentSessionId::new(params.session_id.as_str());
                            if addr.pane_id.as_deref() == Some(params.rex_block.as_str())
                                && (addr.agent_session_id.as_ref() != Some(&session)
                                    || addr.agent_status.as_deref() != Some(params.state.as_str()))
                            {
                                let obs_id = ctx.ids.next_id("ipc-obs");
                                let _ = tx.observe_agent_session(
                                    &namespace,
                                    &obs_id,
                                    &addr.id,
                                    &session,
                                    &params.state,
                                    &attribution,
                                );
                            }
                            let outstanding = tx
                                .outstanding_delivery_attempts(&namespace, &addr.id, &session)
                                .unwrap_or_default()
                                .len() as u64;
                            let has_queued = tx
                                .queued_mailbox_addresses(&namespace)
                                .unwrap_or_default()
                                .contains(&addr.id);
                            pending = outstanding.saturating_add(u64::from(has_queued));
                        }
                    }
                }
                Ok(())
            });
        }
    }

    let entry = SessionEntry {
        conn_id,
        writer: Arc::clone(writer),
        runtime: params.runtime,
        session_id: params.session_id,
        pane_id: params.rex_block,
        space_id: space_id.clone(),
        alias: alias.clone(),
        cwd: params.cwd.filter(|cwd| !cwd.is_empty()),
        model: params.model.filter(|model| !model.is_empty()),
        state: params.state,
        context_tokens: params.context_tokens,
        policy_sent: false,
    };
    lock_mutex(&ctx.hub).register(entry);

    Ok(json!({
        "alias": alias,
        "space_id": space_id,
        "policy": policy,
        "pending": pending,
    }))
}

fn resolve_space_id(ctx: &ServerContext, explicit: Option<&str>, pane_id: &str) -> Option<String> {
    if let Some(space) = explicit.filter(|space| !space.is_empty()) {
        return Some(space.to_owned());
    }
    if pane_id.is_empty() {
        return None;
    }
    if let Ok(Some(mut store)) = StateStore::open_read_only(&ctx.state)
        && let Ok(Some(found)) = store.transaction(|tx| {
            for space in tx.activated_spaces(&ctx.endpoint.key)? {
                let ns = StateNamespace::new(ctx.endpoint.key.as_str(), space.clone());
                if tx
                    .list_pane_addresses(&ns)?
                    .iter()
                    .any(|addr| addr.pane_id.as_deref() == Some(pane_id))
                {
                    return Ok(Some(space.as_str().to_owned()));
                }
            }
            Ok(None)
        })
    {
        return Some(found);
    }
    crate::mux::connect(
        &ctx.state,
        &ctx.endpoint,
        Budget::ADAPTER_DEFAULT,
        Arc::default(),
    )
    .ok()
    .and_then(|mux| pane_workspace(&mux, pane_id).ok())
}

#[derive(Deserialize)]
struct StateUpdateParams {
    state: String,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    context_tokens: Option<u64>,
}

fn handle_state_update(conn_id: u64, ctx: &ServerContext, request: Value) -> Result<Value, String> {
    let params: StateUpdateParams = serde_json::from_value(request)
        .map_err(|error| format!("invalid state_update params: {error}"))?;
    let mut hub = lock_mutex(&ctx.hub);
    let entry = hub
        .sessions
        .get_mut(&conn_id)
        .ok_or_else(|| "connection not registered; send hello first".to_owned())?;
    entry.state = params.state;
    if let Some(model) = params.model.filter(|model| !model.is_empty()) {
        entry.model = Some(model);
    }
    if params.context_tokens.is_some() {
        entry.context_tokens = params.context_tokens;
    }
    Ok(json!({}))
}

#[derive(Deserialize)]
struct DeliveryAckParams {
    attempt_id: String,
    accepted: bool,
    #[serde(default)]
    error: Option<String>,
}

fn handle_delivery_ack(ctx: &ServerContext, request: Value) -> Result<Value, String> {
    let params: DeliveryAckParams = serde_json::from_value(request)
        .map_err(|error| format!("invalid delivery_ack params: {error}"))?;
    let waiter = lock_mutex(&ctx.hub).pending_acks.remove(&params.attempt_id);
    if let Some((_, tx)) = waiter {
        let _ = tx.send(AckResult {
            accepted: params.accepted,
            error: params.error,
        });
    }
    Ok(json!({}))
}

#[derive(Deserialize)]
struct PromptInterceptParams {
    text: String,
}

fn handle_prompt_intercept(
    conn_id: u64,
    ctx: &ServerContext,
    request: Value,
) -> Result<Value, String> {
    let params: PromptInterceptParams = serde_json::from_value(request)
        .map_err(|error| format!("invalid prompt_intercept params: {error}"))?;
    if !carries_leading_mentions(&params.text) {
        return Ok(json!({"handled": false}));
    }
    let Some(session) = session_snapshot(ctx, conn_id) else {
        return Ok(json!({"handled": false}));
    };
    let (Some(space_id), false) = (session.space_id.as_deref(), session.pane_id.is_empty()) else {
        return Ok(json!({"handled": false}));
    };
    let send_input = json!({
        "request_id": ctx.ids.next_id("ipc-prompt-send"),
        "source": params.text,
        "author_kind": "human",
    });
    match with_runtime(
        ctx,
        Some(space_id),
        Some(&session.pane_id),
        session.cwd.as_deref(),
        |runtime| execute_message_operation("send", send_input, runtime),
    ) {
        Ok(receipt) => {
            wake_space(&ctx.state, &ctx.endpoint, space_id);
            let summary = summarize_send_receipt(&receipt);
            Ok(json!({
                "handled": true,
                "summary": summary,
            }))
        }
        Err(error) => Ok(json!({
            "handled": false,
            "error": error,
        })),
    }
}

fn summarize_send_receipt(receipt: &Value) -> String {
    let recipients: Vec<String> = receipt["recipient_outlooks"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| item["alias"].as_str().map(|alias| format!("@{alias}")))
        .collect();
    if recipients.is_empty() {
        "Collaboration message sent.".to_owned()
    } else {
        format!("Sent to {}.", recipients.join(", "))
    }
}

fn handle_before_turn(conn_id: u64, ctx: &ServerContext) -> Result<Value, String> {
    let Some(session) = session_snapshot(ctx, conn_id) else {
        return Ok(json!({
            "policy": Value::Null,
            "roster_delta": Value::Null,
            "pending_deliveries": [],
        }));
    };
    let pane = (!session.pane_id.is_empty()).then_some(session.pane_id.as_str());
    let reader = (!session.session_id.is_empty()).then_some(Reader {
        session: &session.session_id,
        pane,
    });

    let mut policy: Option<String> = None;
    let mut roster_delta: Option<String> = None;
    let mut pending_deliveries: Vec<Value> = Vec::new();

    let _ = with_runtime(
        ctx,
        session.space_id.as_deref(),
        pane,
        session.cwd.as_deref(),
        |runtime| {
            if !session.policy_sent {
                policy = session_policy(runtime);
            }
            match workspace_context(runtime) {
                Ok(Some(workspace)) => {
                    let parts = unseen(&ctx.state, reader, &workspace.roster, CONTEXT_BUDGET);
                    roster_delta = (!parts.is_empty()).then(|| parts.led());
                }
                Ok(None) => {
                    if reader.is_some_and(|r| forget(&ctx.state, r)) {
                        roster_delta = Some(format!(
                            "{ROSTER_MARKER} No named agents in this Rex session."
                        ));
                    }
                }
                Err(_) => {}
            }
            if let Ok(inbox) = execute_integration_operation("delivery.inbox", json!({}), runtime)
                && let Some(envelopes) = inbox["envelopes"].as_array()
            {
                pending_deliveries = envelopes.clone();
            }
            Ok(())
        },
    );

    if !session.policy_sent
        && policy.is_none()
        && let Some(space) = session.space_id.as_deref()
        && space_is_activated(&ctx.state, &ctx.endpoint.key, space)
    {
        policy = Some(session_policy_text(ctx.endpoint.kind));
    }
    if policy.is_some() {
        let mut hub = lock_mutex(&ctx.hub);
        if let Some(entry) = hub.sessions.get_mut(&conn_id) {
            entry.policy_sent = true;
        }
    }

    Ok(json!({
        "policy": policy,
        "roster_delta": roster_delta,
        "pending_deliveries": pending_deliveries,
    }))
}

fn space_is_activated(state: &Path, socket: &str, space_id: &str) -> bool {
    let namespace = StateNamespace::for_space(socket, space_id);
    StateStore::open_read_only(state)
        .ok()
        .flatten()
        .and_then(|mut store| {
            store
                .transaction(|tx| tx.worktree_state(&namespace))
                .ok()
                .flatten()
        })
        .is_some_and(|ws| ws.activated && !ws.deactivated)
}

#[derive(Deserialize)]
struct AutoSettleParams {
    #[serde(default)]
    final_text: String,
    #[serde(default)]
    explicit_settled: bool,
    #[serde(default)]
    turn_id: Option<String>,
    #[serde(default)]
    prompt_id: Option<String>,
}

fn handle_auto_settle(conn_id: u64, ctx: &ServerContext, request: Value) -> Result<Value, String> {
    let params: AutoSettleParams = serde_json::from_value(request)
        .map_err(|error| format!("invalid auto_settle params: {error}"))?;
    if params.explicit_settled || params.final_text.trim().is_empty() {
        return Ok(json!({"settled": 0}));
    }
    let Some(session) = session_snapshot(ctx, conn_id) else {
        return Ok(json!({"settled": 0}));
    };
    if session.session_id.is_empty() {
        return Ok(json!({"settled": 0}));
    }

    let now_ms = SystemClock.now_unix_ms();
    let mut settled = 0u64;
    let turn = HostTurn::from_ids(params.prompt_id.as_deref(), params.turn_id.as_deref());

    if final_reply::has_claims(&ctx.state, &ctx.endpoint.key, &session.session_id) && turn.is_some()
    {
        let stop = StopFacts {
            session: session.session_id.clone(),
            turn,
            running_tasks: Vec::new(),
            started_tasks: Vec::new(),
            notified_tasks: Vec::new(),
            paused_tasks: Vec::new(),
            ended_tasks: Vec::new(),
            read_turn: true,
            text: FinalText::bounded(&params.final_text),
        };
        final_reply::settle_at_stop(
            &ctx.state,
            &ctx.endpoint.key,
            &stop,
            now_ms,
            &mut |bound: BoundOperation| {
                let bound_ctx = ServerContext {
                    state: bound.state.clone(),
                    endpoint: Endpoint::parse(&bound.socket),
                    hub: Arc::clone(&ctx.hub),
                    ids: Arc::clone(&ctx.ids),
                };
                let outcome = run_bound_settle(
                    &bound_ctx,
                    bound.operation,
                    bound.input,
                    &bound.workspace,
                    &bound.pane,
                    session.cwd.as_deref(),
                );
                if outcome.is_ok() {
                    settled = settled.saturating_add(1);
                    wake_space(&bound_ctx.state, &bound_ctx.endpoint, &bound.workspace);
                }
                outcome
            },
        );
        return Ok(json!({"settled": settled}));
    }

    // Fallback for IPC-pushed `pi` turns that did not arm a prompt-hook claim:
    // if there is a single unambiguous outstanding delivery attempt for this
    // session, settle it cleanly from `final_text`.
    if let (Some(space), false) = (session.space_id.as_deref(), session.pane_id.is_empty())
        && let Some((attempt_id, message_id, sender_alias, no_reply)) =
            single_outstanding_attempt(ctx, space, &session.pane_id, &session.session_id)
    {
        let bounded = FinalText::bounded(&params.final_text);
        let outcome = if no_reply {
            with_runtime(
                ctx,
                Some(space),
                Some(&session.pane_id),
                session.cwd.as_deref(),
                |runtime| {
                    execute_integration_operation(
                        STOP_NO_REPLY,
                        json!({"attempt_id": attempt_id.as_str()}),
                        runtime,
                    )
                },
            )
        } else {
            let body = literal_leading_mentions(bounded.text.trim());
            let reply_input = json!({
                "request_id": format!("reply-{}", attempt_id.as_str()),
                "source": format!("@{sender_alias} {body}"),
                "in_reply_to": message_id,
                "author_kind": "agent_session",
                "attempt_id": attempt_id.as_str(),
            });
            with_runtime(
                ctx,
                Some(space),
                Some(&session.pane_id),
                session.cwd.as_deref(),
                |runtime| execute_message_operation("reply", reply_input, runtime),
            )
        };
        if outcome.is_ok() {
            settled = 1;
            wake_space(&ctx.state, &ctx.endpoint, space);
        }
    }

    Ok(json!({"settled": settled}))
}

fn run_bound_settle(
    ctx: &ServerContext,
    operation: &str,
    input: Value,
    workspace: &str,
    pane: &str,
    cwd: Option<&str>,
) -> Result<Value, String> {
    match operation {
        "reply" => {
            let input = expand_attempt_reply(input, Some(&ctx.state))?;
            validate_message_input("reply", input.clone())?;
            with_runtime(ctx, Some(workspace), Some(pane), cwd, |runtime| {
                execute_message_operation("reply", input, runtime)
            })
        }
        STOP_NO_REPLY | "complete" => {
            with_runtime(ctx, Some(workspace), Some(pane), cwd, |runtime| {
                execute_integration_operation(operation, input, runtime)
            })
        }
        other => Err(format!("unsupported settle operation: {other}")),
    }
}

fn single_outstanding_attempt(
    ctx: &ServerContext,
    space_id: &str,
    pane_id: &str,
    session_id: &str,
) -> Option<(DeliveryAttemptId, String, String, bool)> {
    let namespace = StateNamespace::for_space(ctx.endpoint.key.as_str(), space_id);
    let session = AgentSessionId::new(session_id);
    let executable = collaboration_executable().unwrap_or_else(|_| "namedrop".to_owned());
    let tool = IntegrationToolInvocation::new(
        executable,
        tool_environment(&ctx.state, &ctx.endpoint.key, space_id, pane_id),
    );
    let mut store = StateStore::open_read_only(&ctx.state).ok()??;
    store
        .transaction(|tx| {
            let addresses = tx.list_pane_addresses(&namespace)?;
            let Some(address) = addresses
                .iter()
                .find(|addr| addr.pane_id.as_deref() == Some(pane_id))
            else {
                return Ok(None);
            };
            let attempts = tx.outstanding_delivery_attempts(&namespace, &address.id, &session)?;
            if attempts.len() != 1 {
                return Ok(None);
            }
            let attempt_id = attempts[0].clone();
            let envelope = tx.delivery_envelope(&namespace, &attempt_id, tool)?;
            let no_reply = envelope.control.reply_mode == DeliveryReplyMode::ReportToHuman
                || envelope.control.result_set.is_some();
            Ok(Some((
                attempt_id,
                envelope.control.message_id.as_str().to_owned(),
                envelope.control.sender.alias,
                no_reply,
            )))
        })
        .ok()
        .flatten()
}

#[derive(Deserialize)]
struct ToolParams {
    name: String,
    #[serde(default)]
    arguments: Value,
}

fn handle_tool(conn_id: u64, ctx: &ServerContext, request: Value) -> Result<Value, String> {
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
        "namedrop_roster" => {
            let all = args.get("workspaces").and_then(Value::as_str) == Some("all")
                || args.get("all_workspaces").and_then(Value::as_bool) == Some(true)
                || args.get("all").and_then(Value::as_bool) == Some(true);
            let input = if all {
                json!({"workspaces": "all"})
            } else {
                json!({})
            };
            with_runtime(ctx, space, pane, cwd, |runtime| {
                execute_lifecycle_operation("address.list", input, runtime)
            })
        }
        "namedrop_send" => {
            let input = build_send_input(ctx, &args)?;
            validate_message_input("send", input.clone())?;
            let result = with_runtime(ctx, space, pane, cwd, |runtime| {
                execute_message_operation("send", input, runtime)
            })?;
            if let Some(space) = space {
                wake_space(&ctx.state, &ctx.endpoint, space);
            }
            Ok(result)
        }
        "namedrop_reply" => {
            let no_reply = args.get("no_reply").and_then(Value::as_bool) == Some(true)
                || matches!(
                    args.get("action").and_then(Value::as_str),
                    Some("no_reply" | "complete" | "complete.no-reply")
                );
            let result = if no_reply {
                let attempt_id = args
                    .get("attempt_id")
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty())
                    .ok_or_else(|| "attempt_id is required for no_reply".to_owned())?;
                with_runtime(ctx, space, pane, cwd, |runtime| {
                    execute_integration_operation(
                        "complete",
                        json!({"attempt_id": attempt_id}),
                        runtime,
                    )
                })?
            } else {
                let raw = build_reply_input(ctx, space, pane, &args)?;
                let input = expand_attempt_reply(raw, Some(&ctx.state))?;
                validate_message_input("reply", input.clone())?;
                with_runtime(ctx, space, pane, cwd, |runtime| {
                    execute_message_operation("reply", input, runtime)
                })?
            };
            if let Some(space) = space {
                wake_space(&ctx.state, &ctx.endpoint, space);
            }
            Ok(result)
        }
        "namedrop_inbox" => {
            let action = args.get("action").and_then(Value::as_str);
            if action == Some("ack")
                || (action.is_none()
                    && args
                        .get("attempt_id")
                        .and_then(Value::as_str)
                        .is_some_and(|id| !id.is_empty()))
            {
                let attempt_id = args
                    .get("attempt_id")
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty())
                    .ok_or_else(|| "attempt_id is required for ack".to_owned())?;
                with_runtime(ctx, space, pane, cwd, |runtime| {
                    execute_integration_operation("ack", json!({"attempt_id": attempt_id}), runtime)
                })
            } else {
                with_runtime(ctx, space, pane, cwd, |runtime| {
                    execute_integration_operation("delivery.inbox", json!({}), runtime)
                })
            }
        }
        "namedrop_name" => {
            let (operation, payload) = build_name_operation(&args)?;
            let result = with_runtime(ctx, space, pane, cwd, |runtime| {
                execute_lifecycle_operation(operation, payload, runtime)
            })?;
            if operation == "name"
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
        "namedrop_handoff" => {
            let (operation, payload) = build_handoff_operation(ctx, &args)?;
            with_runtime(ctx, space, pane, cwd, |runtime| {
                execute_handoff_operation(operation, payload, runtime)
            })
        }
        "namedrop_context" => {
            let (operation, payload) = build_context_operation(&args)?;
            with_runtime(ctx, space, pane, cwd, |runtime| {
                execute_context_operation(operation, payload, runtime)
            })
        }
        "namedrop_remind" => {
            let (operation, payload) = build_remind_operation(&args)?;
            with_runtime(ctx, space, pane, cwd, |runtime| {
                execute_reminder_operation(operation, payload, runtime)
            })
        }
        other => Err(format!("unknown namedrop tool: {other}")),
    }
}

fn build_send_input(ctx: &ServerContext, args: &Value) -> Result<Value, String> {
    let source = if let Some(source) = args
        .get("source")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        source.to_owned()
    } else {
        let recipients = format_recipients(args.get("to"))?;
        let body = args
            .get("body")
            .or_else(|| args.get("message"))
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| "namedrop_send requires source or (to + body/message)".to_owned())?;
        let workspace = args
            .get("workspace")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|label| {
                if label.starts_with('#') {
                    label.to_owned()
                } else {
                    format!("#{label}")
                }
            });
        match workspace {
            Some(scope) => format!("{scope} {recipients} {body}"),
            None => format!("{recipients} {body}"),
        }
    };
    let request_id = args
        .get("request_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| ctx.ids.next_id("ipc-send"));
    let author_kind = args
        .get("author_kind")
        .and_then(Value::as_str)
        .unwrap_or("agent_session");
    let mut map = Map::new();
    map.insert("request_id".to_owned(), Value::String(request_id));
    map.insert("source".to_owned(), Value::String(source));
    map.insert(
        "author_kind".to_owned(),
        Value::String(author_kind.to_owned()),
    );
    for key in [
        "context",
        "coordination_id",
        "assignment_id",
        "expected_revision",
    ] {
        if let Some(value) = args.get(key)
            && !value.is_null()
        {
            map.insert(key.to_owned(), value.clone());
        }
    }
    Ok(Value::Object(map))
}

fn build_reply_input(
    ctx: &ServerContext,
    space_id: Option<&str>,
    pane_id: Option<&str>,
    args: &Value,
) -> Result<Value, String> {
    let attempt_id = args
        .get("attempt_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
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
    if let Some(request_id) = args
        .get("request_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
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
    let author_kind = args
        .get("author_kind")
        .and_then(Value::as_str)
        .unwrap_or("agent_session");
    map.insert(
        "author_kind".to_owned(),
        Value::String(author_kind.to_owned()),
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

fn format_recipients(value: Option<&Value>) -> Result<String, String> {
    let normalize = |token: &str| -> Option<String> {
        let trimmed = token.trim();
        if trimmed.is_empty() {
            return None;
        }
        Some(if trimmed.starts_with('@') {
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

fn strip_router_fields(args: &Value) -> Map<String, Value> {
    let mut map = args.as_object().cloned().unwrap_or_default();
    map.remove("action");
    map.remove("operation");
    map
}

fn build_name_operation(args: &Value) -> Result<(&'static str, Value), String> {
    let action = args
        .get("action")
        .or_else(|| args.get("operation"))
        .and_then(Value::as_str);
    let op = match action {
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
    Ok((op, Value::Object(strip_router_fields(args))))
}

fn build_handoff_operation(
    ctx: &ServerContext,
    args: &Value,
) -> Result<(&'static str, Value), String> {
    let action = args
        .get("action")
        .or_else(|| args.get("operation"))
        .and_then(Value::as_str);
    let op = match action {
        Some("status" | "handoff.status") => "handoff.status",
        Some("results" | "handoff.results") => "handoff.results",
        Some("preview" | "handoff.preview") => "handoff.preview",
        Some("begin" | "handoff.begin") => "handoff.begin",
        Some("resolve" | "handoff.resolve") => "handoff.resolve",
        Some("adopt" | "handoff.adopt") => "handoff.adopt",
        Some(other) => return Err(format!("unsupported namedrop_handoff action: {other}")),
        None => {
            if args.get("deliverable").is_some() {
                "handoff.begin"
            } else if args.get("outcome").is_some() {
                "handoff.resolve"
            } else if args.get("source").is_some() {
                "handoff.preview"
            } else if args.get("message_id").is_some() || args.get("coordination_id").is_some() {
                "handoff.results"
            } else {
                "handoff.status"
            }
        }
    };
    let mut map = strip_router_fields(args);
    if matches!(op, "handoff.begin" | "handoff.resolve" | "handoff.adopt")
        && !map
            .get("request_id")
            .and_then(Value::as_str)
            .is_some_and(|id| !id.is_empty())
    {
        map.insert(
            "request_id".to_owned(),
            Value::String(ctx.ids.next_id("ipc-handoff")),
        );
    }
    Ok((op, Value::Object(map)))
}

fn build_context_operation(args: &Value) -> Result<(&'static str, Value), String> {
    let action = args
        .get("action")
        .or_else(|| args.get("operation"))
        .and_then(Value::as_str);
    let op = match action {
        Some("publish" | "snapshot.publish") => "snapshot.publish",
        Some("inspect" | "context.inspect") => "context.inspect",
        Some("read" | "context.read") => "context.read",
        Some(other) => return Err(format!("unsupported namedrop_context action: {other}")),
        None => {
            if args.get("snapshot").is_some() {
                "snapshot.publish"
            } else if args.get("selection").is_some() || args.get("grant_id").is_some() {
                "context.read"
            } else {
                "context.inspect"
            }
        }
    };
    Ok((op, Value::Object(strip_router_fields(args))))
}

fn build_remind_operation(args: &Value) -> Result<(&'static str, Value), String> {
    let action = args
        .get("action")
        .or_else(|| args.get("operation"))
        .and_then(Value::as_str);
    let op = match action {
        Some("set" | "reminder.set") => "reminder.set",
        Some("list" | "reminder.list") => "reminder.list",
        Some("cancel" | "reminder.cancel") => "reminder.cancel",
        Some(other) => return Err(format!("unsupported namedrop_remind action: {other}")),
        None => {
            if args.get("reminder_id").is_some() {
                "reminder.cancel"
            } else if args.get("body").is_some() {
                "reminder.set"
            } else {
                "reminder.list"
            }
        }
    };
    let payload = if op == "reminder.list" {
        json!({})
    } else {
        Value::Object(strip_router_fields(args))
    };
    Ok((op, payload))
}

fn handle_dispatch_to_pi(ctx: &ServerContext, request: Value) -> Result<Value, String> {
    let req: PiDeliveryRequest = serde_json::from_value(request)
        .map_err(|error| format!("invalid dispatch_to_pi params: {error}"))?;
    let (ack_rx, target_writer) = {
        let mut hub = lock_mutex(&ctx.hub);
        let Some((target_conn_id, writer)) = hub.find_target(&req.pane_id, &req.session_id) else {
            return Ok(json!({
                "delivered": false,
                "reason": "not_connected",
            }));
        };
        let (ack_tx, ack_rx) = mpsc::channel();
        hub.pending_acks
            .insert(req.attempt_id.clone(), (target_conn_id, ack_tx));
        (ack_rx, writer)
    };

    let mode = if req.urgent { "steer" } else { "followUp" };
    let push = json!({
        "event": "push_delivery",
        "attempt_id": req.attempt_id,
        "delivery_id": req.delivery_id,
        "message_id": req.message_id,
        "thread_id": req.thread_id,
        "sender": req.sender,
        "body": req.body,
        "envelope": req.envelope,
        "urgent": req.urgent,
        "mode": mode,
    });
    if let Err(error) = write_json_line(&target_writer, &push) {
        lock_mutex(&ctx.hub).pending_acks.remove(&req.attempt_id);
        return Ok(json!({
            "delivered": false,
            "reason": format!("write failed: {error}"),
        }));
    }

    match ack_rx.recv_timeout(DELIVERY_ACK_TIMEOUT) {
        Ok(AckResult { accepted: true, .. }) => Ok(json!({
            "delivered": true,
            "mode": mode,
        })),
        Ok(AckResult {
            accepted: false,
            error,
        }) => Ok(json!({
            "delivered": false,
            "reason": error.unwrap_or_else(|| "rejected".to_owned()),
        })),
        Err(mpsc::RecvTimeoutError::Timeout) => {
            lock_mutex(&ctx.hub).pending_acks.remove(&req.attempt_id);
            Ok(json!({
                "delivered": false,
                "reason": "ack_timeout",
            }))
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            lock_mutex(&ctx.hub).pending_acks.remove(&req.attempt_id);
            Ok(json!({
                "delivered": false,
                "reason": "client_disconnected",
            }))
        }
    }
}

fn handle_live_sessions(ctx: &ServerContext) -> Result<Value, String> {
    let mut sessions: Vec<LiveSessionInfo> = lock_mutex(&ctx.hub)
        .sessions
        .values()
        .map(SessionEntry::info)
        .collect();
    sessions.sort_by(|a, b| {
        a.pane_id
            .cmp(&b.pane_id)
            .then_with(|| a.session_id.cmp(&b.session_id))
    });
    Ok(json!({"sessions": sessions}))
}

fn session_snapshot(ctx: &ServerContext, conn_id: u64) -> Option<SessionSnapshot> {
    let hub = lock_mutex(&ctx.hub);
    let entry = hub.sessions.get(&conn_id)?;
    Some(SessionSnapshot {
        session_id: entry.session_id.clone(),
        pane_id: entry.pane_id.clone(),
        space_id: entry.space_id.clone(),
        cwd: entry.cwd.clone(),
        policy_sent: entry.policy_sent,
    })
}

fn with_runtime<T>(
    ctx: &ServerContext,
    space_id: Option<&str>,
    pane_id: Option<&str>,
    cwd: Option<&str>,
    action: impl FnOnce(
        &LifecycleRuntime<'_, Arc<dyn Mux>, SystemClock, ProcessIds>,
    ) -> Result<T, String>,
) -> Result<T, String> {
    let mux = crate::mux::connect(
        &ctx.state,
        &ctx.endpoint,
        Budget::ADAPTER_DEFAULT,
        Arc::default(),
    )
    .map_err(|error| error.to_string())?;
    let directories = InheritedDirectories::from_environment();
    let cwd_buf = cwd
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("/"));
    let clock = SystemClock;
    let runtime = LifecycleRuntime {
        state_directory: &ctx.state,
        home_directory: directories.home(),
        agent_config: directories.agent_config(),
        cwd: &cwd_buf,
        workspace_id: space_id.filter(|id| !id.is_empty()),
        current_pane_id: pane_id.filter(|id| !id.is_empty()),
        session_socket_id: &ctx.endpoint.key,
        mux: &mux,
        clock: &clock,
        ids: ctx.ids.as_ref(),
    };
    action(&runtime)
}

fn wake_space(state: &Path, endpoint: &Endpoint, space_id: &str) {
    if space_id.is_empty() {
        return;
    }
    let space = SpaceId::new(space_id);
    if status_queue::enqueue(state, endpoint, &space, &Marker::Wake).is_ok()
        && let Ok(mut worker) = status_queue::spawn_worker(state, endpoint, &space)
    {
        let _ = thread::Builder::new()
            .name("namedrop-ipc-reap".to_owned())
            .spawn(move || {
                let _ = worker.wait();
            });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;
    use std::time::Instant;

    static NEXT_TEST_STATE: AtomicU64 = AtomicU64::new(0);

    struct TestState(PathBuf);

    impl TestState {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "nd-ipc-{}-{}",
                std::process::id(),
                NEXT_TEST_STATE.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TestState {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    struct TestClient {
        reader: BufReader<UnixStream>,
        writer: UnixStream,
    }

    impl TestClient {
        fn connect(state: &Path) -> Self {
            let stream = UnixStream::connect(ipc_socket_path(state)).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            stream
                .set_write_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let writer = stream.try_clone().unwrap();
            Self {
                reader: BufReader::new(stream),
                writer,
            }
        }

        fn send_raw(&mut self, line: &str) {
            self.writer.write_all(line.as_bytes()).unwrap();
            self.writer.flush().unwrap();
        }

        fn send_json(&mut self, value: &Value) {
            let mut line = serde_json::to_string(value).unwrap();
            line.push('\n');
            self.send_raw(&line);
        }

        fn recv_json(&mut self) -> Value {
            let line = read_bounded_line(&mut self.reader, MAX_LINE_BYTES)
                .unwrap()
                .expect("expected NDJSON line");
            serde_json::from_str(&line).unwrap()
        }
    }

    fn test_endpoint() -> Endpoint {
        Endpoint::parse("rex:/tmp/namedrop-ipc-test.sock")
    }

    fn sample_delivery(
        pane_id: &str,
        session_id: &str,
        attempt_id: &str,
        urgent: bool,
    ) -> PiDeliveryRequest {
        PiDeliveryRequest {
            pane_id: pane_id.to_owned(),
            session_id: session_id.to_owned(),
            attempt_id: attempt_id.to_owned(),
            delivery_id: "delivery-1".to_owned(),
            message_id: "message-1".to_owned(),
            thread_id: "thread-1".to_owned(),
            sender: "alice".to_owned(),
            body: "please review".to_owned(),
            envelope: r#"{"control":{"attempt_id":"attempt-1"}}"#.to_owned(),
            urgent,
        }
    }

    #[test]
    fn hello_registers_live_session_sets_permissions_and_cleans_up_on_disconnect() {
        let state = TestState::new();
        let server = start(&state.0, &test_endpoint()).unwrap();
        let socket = ipc_socket_path(&state.0);
        let mode = fs::metadata(&socket).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        let mut client = TestClient::connect(&state.0);
        client.send_json(&json!({
            "id": "1",
            "type": "hello",
            "runtime": "pi",
            "session_id": "sess-1",
            "rex_block": "block:pi-1",
            "rex_session": "session:s1",
            "cwd": "/tmp",
            "model": "claude-sonnet-4",
            "state": "idle",
            "context_tokens": 1200,
        }));
        let reply = client.recv_json();
        assert_eq!(reply["id"], "1");
        assert_eq!(reply["ok"], true);
        assert_eq!(reply["result"]["space_id"], "session:s1");
        assert_eq!(reply["result"]["pending"], 0);
        assert!(reply["result"]["policy"].as_str().is_some());

        let sessions = query_live_sessions(&state.0);
        assert_eq!(
            sessions,
            vec![LiveSessionInfo {
                runtime: "pi".to_owned(),
                session_id: "sess-1".to_owned(),
                pane_id: "block:pi-1".to_owned(),
                space_id: Some("session:s1".to_owned()),
                alias: None,
                cwd: Some("/tmp".to_owned()),
                model: Some("claude-sonnet-4".to_owned()),
                state: "idle".to_owned(),
                context_tokens: Some(1200),
            }]
        );

        drop(client);
        let deadline = Instant::now() + Duration::from_secs(2);
        while !query_live_sessions(&state.0).is_empty() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(query_live_sessions(&state.0).is_empty());

        drop(server);
        assert!(!socket.exists());
    }

    #[test]
    fn state_update_updates_hub_metadata() {
        let state = TestState::new();
        let _server = start(&state.0, &test_endpoint()).unwrap();
        let mut client = TestClient::connect(&state.0);
        client.send_json(&json!({
            "id": "h1",
            "type": "hello",
            "runtime": "pi",
            "session_id": "sess-2",
            "rex_block": "block:pi-2",
        }));
        assert_eq!(client.recv_json()["ok"], true);

        client.send_json(&json!({
            "id": "u1",
            "type": "state_update",
            "state": "working",
            "model": "claude-opus-4",
            "context_tokens": 42_000,
        }));
        let reply = client.recv_json();
        assert_eq!(reply["id"], "u1");
        assert_eq!(reply["ok"], true);

        let sessions = query_live_sessions(&state.0);
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].state, "working");
        assert_eq!(sessions[0].model.as_deref(), Some("claude-opus-4"));
        assert_eq!(sessions[0].context_tokens, Some(42_000));
    }

    #[test]
    fn dispatch_to_pi_roundtrips_push_delivery_and_delivery_ack() {
        let state = TestState::new();
        let _server = start(&state.0, &test_endpoint()).unwrap();
        let mut pi = TestClient::connect(&state.0);
        pi.send_json(&json!({
            "id": "h1",
            "type": "hello",
            "runtime": "pi",
            "session_id": "sess-3",
            "rex_block": "block:pi-3",
        }));
        assert_eq!(pi.recv_json()["ok"], true);

        for (attempt_id, urgent, expected_mode) in [
            ("attempt-followup", false, "followUp"),
            ("attempt-steer", true, "steer"),
        ] {
            let state_dir = state.0.clone();
            let req = sample_delivery("block:pi-3", "sess-3", attempt_id, urgent);
            let dispatcher = thread::spawn(move || try_dispatch_to_pi(&state_dir, &req));

            let push = pi.recv_json();
            assert_eq!(push["event"], "push_delivery");
            assert_eq!(push["attempt_id"], attempt_id);
            assert_eq!(push["delivery_id"], "delivery-1");
            assert_eq!(push["message_id"], "message-1");
            assert_eq!(push["thread_id"], "thread-1");
            assert_eq!(push["sender"], "alice");
            assert_eq!(push["body"], "please review");
            assert_eq!(push["urgent"], urgent);
            assert_eq!(push["mode"], expected_mode);

            pi.send_json(&json!({
                "id": "ack-1",
                "type": "delivery_ack",
                "attempt_id": attempt_id,
                "accepted": true,
            }));
            assert_eq!(pi.recv_json()["ok"], true);
            assert_eq!(
                dispatcher.join().unwrap(),
                Some(Ok(expected_mode.to_owned()))
            );
        }

        // Verify rejection propagates as Some(Err(reason)).
        let state_dir = state.0.clone();
        let req = sample_delivery("block:pi-3", "sess-3", "attempt-reject", false);
        let dispatcher = thread::spawn(move || try_dispatch_to_pi(&state_dir, &req));
        let push = pi.recv_json();
        assert_eq!(push["attempt_id"], "attempt-reject");
        pi.send_json(&json!({
            "id": "ack-reject",
            "type": "delivery_ack",
            "attempt_id": "attempt-reject",
            "accepted": false,
            "error": "session closing",
        }));
        assert_eq!(pi.recv_json()["ok"], true);
        assert_eq!(
            dispatcher.join().unwrap(),
            Some(Err("session closing".to_owned()))
        );
    }

    #[test]
    fn dispatch_to_disconnected_pane_returns_delivered_false_and_client_returns_none() {
        let state = TestState::new();
        // Before server starts: helper returns None and live_sessions returns empty.
        let req = sample_delivery("block:missing", "sess-missing", "attempt-none", false);
        assert_eq!(try_dispatch_to_pi(&state.0, &req), None);
        assert!(query_live_sessions(&state.0).is_empty());

        let _server = start(&state.0, &test_endpoint()).unwrap();
        let mut client = TestClient::connect(&state.0);
        client.send_json(&json!({
            "id": "d1",
            "type": "dispatch_to_pi",
            "pane_id": "block:missing",
            "session_id": "sess-missing",
            "attempt_id": "attempt-none",
            "delivery_id": "delivery-1",
            "message_id": "message-1",
            "thread_id": "thread-1",
            "sender": "alice",
            "body": "hi",
            "envelope": "{}",
            "urgent": false,
        }));
        let reply = client.recv_json();
        assert_eq!(reply["id"], "d1");
        assert_eq!(reply["ok"], true);
        assert_eq!(reply["result"]["delivered"], false);
        assert_eq!(reply["result"]["reason"], "not_connected");

        assert_eq!(try_dispatch_to_pi(&state.0, &req), None);
    }

    #[test]
    fn invalid_json_and_unknown_type_do_not_crash_server() {
        let state = TestState::new();
        let _server = start(&state.0, &test_endpoint()).unwrap();
        let mut client = TestClient::connect(&state.0);

        client.send_raw("{not valid json\n");
        let bad = client.recv_json();
        assert_eq!(bad["ok"], false);
        assert!(bad["error"].as_str().is_some());

        client.send_raw("42\n");
        let non_obj = client.recv_json();
        assert_eq!(non_obj["ok"], false);

        client.send_json(&json!({"id": "x1", "type": "nonexistent_request"}));
        let unknown = client.recv_json();
        assert_eq!(unknown["id"], "x1");
        assert_eq!(unknown["ok"], false);

        // Connection and server remain healthy for subsequent valid requests.
        client.send_json(&json!({"id": "ok1", "type": "live_sessions"}));
        let ok = client.recv_json();
        assert_eq!(ok["id"], "ok1");
        assert_eq!(ok["ok"], true);
        assert_eq!(ok["result"]["sessions"], json!([]));
    }

    #[test]
    fn before_turn_emits_policy_once_and_non_mention_prompt_is_not_intercepted() {
        let state = TestState::new();
        let _server = start(&state.0, &test_endpoint()).unwrap();
        let mut client = TestClient::connect(&state.0);
        client.send_json(&json!({
            "id": "h1",
            "type": "hello",
            "runtime": "pi",
            "session_id": "sess-bt",
            "rex_block": "block:pi-bt",
            "rex_session": "session:bt",
        }));
        assert_eq!(client.recv_json()["ok"], true);

        client.send_json(&json!({"id": "bt1", "type": "before_turn"}));
        let first = client.recv_json();
        assert_eq!(first["ok"], true);
        assert!(first["result"]["policy"].as_str().is_some());

        client.send_json(&json!({"id": "bt2", "type": "before_turn"}));
        let second = client.recv_json();
        assert_eq!(second["ok"], true);
        assert!(second["result"]["policy"].is_null());

        client.send_json(&json!({
            "id": "p1",
            "type": "prompt_intercept",
            "text": "just a regular prompt",
        }));
        let intercept = client.recv_json();
        assert_eq!(intercept["ok"], true);
        assert_eq!(intercept["result"]["handled"], false);

        client.send_json(&json!({
            "id": "s1",
            "type": "auto_settle",
            "final_text": "done",
            "explicit_settled": true,
        }));
        let settle = client.recv_json();
        assert_eq!(settle["ok"], true);
        assert_eq!(settle["result"]["settled"], 0);

        client.send_json(&json!({
            "id": "t1",
            "type": "tool",
            "name": "namedrop_unknown",
            "arguments": {},
        }));
        let tool = client.recv_json();
        assert_eq!(tool["id"], "t1");
        assert_eq!(tool["ok"], false);
    }
}
