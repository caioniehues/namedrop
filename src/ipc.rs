//! Local Unix-socket NDJSON IPC server hosted by `namedrop rex bridge`.
//!
//! Live `pi` extensions connect to `<state>/ipc-<endpoint>.sock` so the bridge can track
//! active sessions, push deliveries directly without terminal keystroke
//! emulation, intercept leading `@mentions`, inject once-per-session policy and
//! unseen roster deltas, auto-settle final replies, and dispatch the 8 unified
//! Namedrop tools over a single zero-dependency transport.

mod tools;

use crate::{
    ActorKind, AgentConfigDirectories, AgentSessionId, Clock, DeliveryAttemptId, DeliveryReplyMode,
    IdGenerator, InheritedDirectories, IntegrationToolInvocation, LifecycleRuntime,
    MutationAttribution, ProcessIds, SpaceId, StateNamespace, StateStore, SystemClock,
    collaboration_executable, execute_integration_operation, execute_message_operation,
    expand_attempt_reply,
    final_reply::{self, BoundOperation, FinalText, HostTurn, STOP_NO_REPLY, StopFacts},
    message::{
        PromptInterceptSendError, carries_leading_mentions, execute_prompt_intercept_send,
        literal_leading_mentions,
    },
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
use serde_json::{Value, json};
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
/// Dispatch reasons sent after the push was written, when `pi` may hold it.
const ACK_TIMEOUT: &str = "ack_timeout";
const CLIENT_DISCONNECTED: &str = "client_disconnected";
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

    fn detach_reader(&mut self, conn_id: u64) {
        if let Some(entry) = self.sessions.get(&conn_id) {
            let pane_id = entry.pane_id.clone();
            let session_id = entry.session_id.clone();
            self.remove_indices_for(conn_id, &pane_id, &session_id);
        }
        // Dropping pending senders immediately wakes any in-flight `dispatch_to_pi`
        // for this disconnected client instead of waiting for the ack timeout.
        self.pending_acks
            .retain(|_, (owner_conn_id, _)| *owner_conn_id != conn_id);
    }

    fn unregister(&mut self, conn_id: u64) {
        if let Some(removed) = self.sessions.remove(&conn_id) {
            self.remove_indices_for(conn_id, &removed.pane_id, &removed.session_id);
        }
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
    mux: Option<Arc<dyn Mux>>,
    home_directory: Option<PathBuf>,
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

/// Starts the Unix-socket NDJSON IPC server at `<state>/ipc-<endpoint>.sock` with mode `0o600`.
pub fn start(state: &Path, endpoint: &Endpoint) -> io::Result<ServerHandle> {
    start_inner(state, endpoint, None, None)
}

fn start_inner(
    state: &Path,
    endpoint: &Endpoint,
    mux: Option<Arc<dyn Mux>>,
    home_directory: Option<PathBuf>,
) -> io::Result<ServerHandle> {
    let socket_path = ipc_socket_path(state, &endpoint.key)?;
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
        mux,
        home_directory,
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

/// What happened to a delivery pushed to a live `pi` session.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PiDispatch {
    /// No bridge or no live `pi` session for the pane: nothing was sent.
    NotConnected,
    /// `pi` took the delivery in this mode (`"steer"` or `"followUp"`).
    Delivered(String),
    /// `pi` did not take the delivery, so it can be queued again.
    Declined(String),
    /// `pi` may hold the delivery already, so it must never be sent again.
    Ambiguous(String),
}

/// Pushes a delivery directly to a live `pi` session via the bridge IPC socket.
#[must_use]
pub fn try_dispatch_to_pi(state: &Path, endpoint_key: &str, req: &PiDeliveryRequest) -> PiDispatch {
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
    let Ok(stream) = client_connect(state, endpoint_key) else {
        return PiDispatch::NotConnected;
    };
    // Once the request is written, the bridge may have pushed it to `pi`.
    let response = match client_exchange(stream, &payload, CLIENT_DISPATCH_READ_TIMEOUT) {
        Ok(response) => response,
        Err(error) => return PiDispatch::Ambiguous(format!("bridge did not answer: {error}")),
    };
    if response["ok"] != true {
        let message = response["error"]
            .as_str()
            .unwrap_or("IPC dispatch_to_pi failed")
            .to_owned();
        return PiDispatch::Declined(message);
    }
    let result = &response["result"];
    if result["delivered"] == true {
        let mode = result["mode"].as_str().unwrap_or("followUp").to_owned();
        return PiDispatch::Delivered(mode);
    }
    match result["reason"].as_str().unwrap_or("not_delivered") {
        "not_connected" => PiDispatch::NotConnected,
        reason @ (ACK_TIMEOUT | CLIENT_DISCONNECTED) => PiDispatch::Ambiguous(reason.to_owned()),
        reason => PiDispatch::Declined(reason.to_owned()),
    }
}

/// Queries live sessions currently connected to the bridge IPC socket.
/// Returns an empty list if the bridge is not running or unreachable.
#[must_use]
pub fn query_live_sessions(state: &Path, endpoint_key: &str) -> Vec<LiveSessionInfo> {
    let payload = json!({
        "id": "live-sessions",
        "type": "live_sessions",
    });
    let Ok(response) = client_rpc(state, endpoint_key, &payload, CLIENT_QUERY_TIMEOUT) else {
        return Vec::new();
    };
    if response["ok"] != true {
        return Vec::new();
    }
    serde_json::from_value(response["result"]["sessions"].clone()).unwrap_or_default()
}

fn client_rpc(
    state: &Path,
    endpoint_key: &str,
    request: &Value,
    read_timeout: Duration,
) -> io::Result<Value> {
    client_exchange(client_connect(state, endpoint_key)?, request, read_timeout)
}

fn client_connect(state: &Path, endpoint_key: &str) -> io::Result<UnixStream> {
    UnixStream::connect(ipc_socket_path(state, endpoint_key)?)
}

fn client_exchange(
    mut stream: UnixStream,
    request: &Value,
    read_timeout: Duration,
) -> io::Result<Value> {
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
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
    }
}

fn handle_connection(stream: UnixStream, ctx: Arc<ServerContext>) {
    let peer_pid = crate::mux::rex::peer_pid(&stream).ok();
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

    // Process non-ack requests strictly FIFO on a dedicated per-connection worker
    // so `delivery_ack` frames can always be read immediately even while a tool
    // call (e.g. `handoff.resolve` pushing a coordination report back to the
    // caller's own pane) is in flight.
    let (work_tx, work_rx) = mpsc::channel::<(Value, Value)>();
    let worker_writer = Arc::clone(&writer);
    let worker_ctx = Arc::clone(&ctx);
    let worker = thread::Builder::new()
        .name(format!("namedrop-ipc-worker-{conn_id}"))
        .spawn(move || {
            while let Ok((id, parsed)) = work_rx.recv() {
                let response = match dispatch_request(
                    conn_id,
                    peer_pid,
                    &worker_writer,
                    &worker_ctx,
                    parsed,
                ) {
                    Ok(result) => json!({"id": id, "ok": true, "result": result}),
                    Err(error) => json!({"id": id, "ok": false, "error": error}),
                };
                if write_json_line(&worker_writer, &response).is_err() {
                    break;
                }
            }
        })
        .ok();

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
        let is_ack = parsed.get("type").and_then(Value::as_str) == Some("delivery_ack");
        if is_ack || worker.is_none() {
            let response = match dispatch_request(conn_id, peer_pid, &writer, &ctx, parsed) {
                Ok(result) => json!({"id": id, "ok": true, "result": result}),
                Err(error) => json!({"id": id, "ok": false, "error": error}),
            };
            if write_json_line(&writer, &response).is_err() {
                break;
            }
        } else if work_tx.send((id, parsed)).is_err() {
            break;
        }
    }
    // Detach the dead reader before joining the worker so any in-flight
    // `dispatch_to_pi` (including self-pushes triggered by the worker itself)
    // wakes immediately instead of stalling until `DELIVERY_ACK_TIMEOUT`.
    lock_mutex(&ctx.hub).detach_reader(conn_id);
    drop(work_tx);
    if let Some(handle) = worker {
        let _ = handle.join();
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
    peer_pid: Option<u32>,
    writer: &Arc<Mutex<UnixStream>>,
    ctx: &ServerContext,
    request: Value,
) -> Result<Value, String> {
    let kind = request
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(|| "request is missing string field \"type\"".to_owned())?;
    match kind {
        "hello" => handle_hello(conn_id, peer_pid, writer, ctx, request),
        "state_update" => handle_state_update(conn_id, ctx, request),
        "delivery_ack" => handle_delivery_ack(ctx, request),
        "prompt_intercept" => handle_prompt_intercept(conn_id, ctx, request),
        "before_turn" => handle_before_turn(conn_id, ctx),
        "auto_settle" => handle_auto_settle(conn_id, ctx, request),
        "tool" => tools::handle_tool(conn_id, ctx, request),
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
    peer_pid: Option<u32>,
    writer: &Arc<Mutex<UnixStream>>,
    ctx: &ServerContext,
    request: Value,
) -> Result<Value, String> {
    let params: HelloParams = serde_json::from_value(request)
        .map_err(|error| format!("invalid hello params: {error}"))?;
    if params.session_id.is_empty() && params.rex_block.is_empty() {
        return Err("hello requires session_id or rex_block".to_owned());
    }
    let bound_space =
        if ctx.mux.is_none() && !params.rex_block.is_empty() && !params.session_id.is_empty() {
            if let (Ok(runtime), Some(socket), Some(pid)) = (
                crate::AgentRuntime::parse(&params.runtime),
                ctx.endpoint.unix_socket(),
                peer_pid,
            ) {
                crate::mux::rex::bind_ipc_session(
                    &ctx.state,
                    socket,
                    &params.rex_block,
                    pid,
                    &AgentSessionId::new(&params.session_id),
                    runtime,
                    SystemClock.now_unix_ms(),
                )
                .ok()
            } else {
                None
            }
        } else {
            None
        };
    let space_id = bound_space
        .or_else(|| resolve_space_id(ctx, params.rex_session.as_deref(), &params.rex_block));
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
    if let Some(mux) = &ctx.mux {
        return pane_workspace(mux, pane_id).ok();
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
        return Ok(json!({"handled": false, "outcome": "known_miss"}));
    }
    let Some(session) = session_snapshot(ctx, conn_id) else {
        return Ok(json!({"handled": false, "outcome": "known_miss"}));
    };
    let (Some(space_id), false) = (session.space_id.as_deref(), session.pane_id.is_empty()) else {
        return Ok(json!({"handled": false, "outcome": "known_miss"}));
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
        |runtime| Ok(execute_prompt_intercept_send(send_input, runtime)),
    ) {
        Ok(Ok(receipt)) => {
            wake_space(ctx, space_id);
            let summary = summarize_send_receipt(&receipt);
            Ok(json!({
                "handled": true,
                "outcome": "handled",
                "summary": summary,
            }))
        }
        Ok(Err(PromptInterceptSendError::KnownMiss(error))) => Ok(json!({
            "handled": false,
            "outcome": "known_miss",
            "error": error,
        })),
        Ok(Err(PromptInterceptSendError::Ambiguous(error))) | Err(error) => Ok(json!({
            "handled": false,
            "ambiguous": true,
            "outcome": "ambiguous",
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

#[expect(
    clippy::unnecessary_wraps,
    reason = "every IPC handler returns the same Result for dispatch_request"
)]
fn handle_before_turn(conn_id: u64, ctx: &ServerContext) -> Result<Value, String> {
    let Some(session) = session_snapshot(ctx, conn_id) else {
        return Ok(json!({
            "policy": Value::Null,
            "roster_delta": Value::Null,
        }));
    };
    let pane = (!session.pane_id.is_empty()).then_some(session.pane_id.as_str());
    let reader = (!session.session_id.is_empty()).then_some(Reader {
        session: &session.session_id,
        pane,
    });

    let mut policy: Option<String> = None;
    let mut roster_delta: Option<String> = None;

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
    attempt_id: Option<String>,
    #[serde(default)]
    turn_id: Option<String>,
    #[serde(default)]
    prompt_id: Option<String>,
}

#[derive(Clone, Copy)]
enum SettleTarget<'a> {
    Exact(&'a str),
    LegacySingleOutstanding,
}

fn try_settle_final_reply_claims(
    ctx: &ServerContext,
    session: &SessionSnapshot,
    final_text: &str,
    turn: Option<HostTurn>,
    explicit_attempt: Option<&str>,
    requested_attempt: Option<&str>,
) -> Option<u64> {
    if turn.is_none()
        || !final_reply::has_claims(&ctx.state, &ctx.endpoint.key, &session.session_id)
    {
        return None;
    }
    let open_claimed = session.space_id.as_deref().map(|space| {
        let ns = StateNamespace::for_space(ctx.endpoint.key.as_str(), space);
        let sid = AgentSessionId::new(&session.session_id);
        final_reply::open_claims(&ctx.state, &ns, &sid)
    });
    let claim_owns_target = match (explicit_attempt, open_claimed.as_deref()) {
        (Some(target), Some(claimed)) => claimed.iter().any(|id| id.as_str() == target),
        (None, Some(_)) => final_reply::stop_has_work(
            &ctx.state,
            &ctx.endpoint.key,
            &session.session_id,
            turn.as_ref(),
            |_| Some(false),
        ),
        (_, None) => true,
    };
    if !claim_owns_target {
        return None;
    }

    let now_ms = SystemClock.now_unix_ms();
    let mut settled = 0u64;
    let stop = StopFacts {
        session: session.session_id.clone(),
        turn,
        running_tasks: Vec::new(),
        started_tasks: Vec::new(),
        notified_tasks: Vec::new(),
        paused_tasks: Vec::new(),
        ended_tasks: Vec::new(),
        read_turn: true,
        text: FinalText::bounded(final_text),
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
                mux: ctx.mux.clone(),
                home_directory: ctx.home_directory.clone(),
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
                wake_space(&bound_ctx, &bound.workspace);
            }
            outcome
        },
    );
    let handled_by_claims = settled > 0
        || explicit_attempt.is_some()
        || open_claimed.is_none()
        || requested_attempt.is_some_and(|req| {
            open_claimed
                .as_deref()
                .is_some_and(|claimed| claimed.iter().any(|id| id.as_str() == req))
        });
    handled_by_claims.then_some(settled)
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

    let turn = HostTurn::from_ids(params.prompt_id.as_deref(), params.turn_id.as_deref());
    let explicit_attempt = params
        .attempt_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let has_explicit_target =
        params.attempt_id.is_some() || params.turn_id.is_some() || params.prompt_id.is_some();
    let requested_attempt = [
        params.attempt_id.as_deref(),
        params.turn_id.as_deref(),
        params.prompt_id.as_deref(),
    ]
    .into_iter()
    .flatten()
    .map(str::trim)
    .find(|value| !value.is_empty());

    if let Some(settled) = try_settle_final_reply_claims(
        ctx,
        &session,
        &params.final_text,
        turn,
        explicit_attempt,
        requested_attempt,
    ) {
        return Ok(json!({"settled": settled}));
    }

    // Fallback for IPC-pushed `pi` turns that did not arm a prompt-hook claim:
    // when the caller passes an explicit identifier (`attempt_id`, `turn_id`, or
    // `prompt_id`), settle ONLY that exact matching open attempt and fail closed
    // (`settled: 0`) if it is not open. Fall back to a sole outstanding attempt
    // only when no identifier was supplied at all.
    let settle_target = match requested_attempt {
        Some(id) => SettleTarget::Exact(id),
        None if has_explicit_target => return Ok(json!({"settled": 0})),
        None => SettleTarget::LegacySingleOutstanding,
    };
    let mut settled = 0u64;
    if let (Some(space), false) = (session.space_id.as_deref(), session.pane_id.is_empty())
        && let Some((attempt_id, message_id, sender_alias, no_reply)) = resolve_outstanding_attempt(
            ctx,
            space,
            &session.pane_id,
            &session.session_id,
            settle_target,
        )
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
            wake_space(ctx, space);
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

fn resolve_outstanding_attempt(
    ctx: &ServerContext,
    space_id: &str,
    pane_id: &str,
    session_id: &str,
    target: SettleTarget<'_>,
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
            let attempt_id = match target {
                SettleTarget::Exact(requested) => {
                    let Some(matched) = attempts
                        .into_iter()
                        .find(|attempt| attempt.as_str() == requested)
                    else {
                        return Ok(None);
                    };
                    matched
                }
                SettleTarget::LegacySingleOutstanding => {
                    if attempts.len() != 1 {
                        return Ok(None);
                    }
                    attempts
                        .into_iter()
                        .next()
                        .expect("single outstanding attempt checked above")
                }
            };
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
                "reason": ACK_TIMEOUT,
            }))
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            lock_mutex(&ctx.hub).pending_acks.remove(&req.attempt_id);
            Ok(json!({
                "delivered": false,
                "reason": CLIENT_DISCONNECTED,
            }))
        }
    }
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "every IPC handler returns the same Result for dispatch_request"
)]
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
    let (mux, directories) = match &ctx.mux {
        Some(mux) => (Arc::clone(mux), None),
        None => (
            crate::mux::connect(
                &ctx.state,
                &ctx.endpoint,
                Budget::ADAPTER_DEFAULT,
                Arc::default(),
            )
            .map_err(|error| error.to_string())?,
            Some(InheritedDirectories::from_environment()),
        ),
    };
    let home_directory = ctx
        .home_directory
        .as_deref()
        .or_else(|| directories.as_ref().and_then(InheritedDirectories::home));
    let agent_config = directories.as_ref().map_or_else(
        AgentConfigDirectories::default,
        InheritedDirectories::agent_config,
    );
    let cwd_buf = cwd
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("/"));
    let clock = SystemClock;
    let runtime = LifecycleRuntime {
        state_directory: &ctx.state,
        home_directory,
        agent_config,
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

fn wake_space(ctx: &ServerContext, space_id: &str) {
    if ctx.mux.is_some() || space_id.is_empty() {
        return;
    }
    for target in crate::spaces_to_wake(&ctx.state, ctx.endpoint.key.as_str(), space_id) {
        let space = SpaceId::new(&target);
        if status_queue::enqueue(&ctx.state, &ctx.endpoint, &space, &Marker::Wake).is_ok()
            && let Ok(mut worker) = status_queue::spawn_worker(&ctx.state, &ctx.endpoint, &space)
        {
            let _ = thread::Builder::new()
                .name("namedrop-ipc-reap".to_owned())
                .spawn(move || {
                    let _ = worker.wait();
                });
        }
    }
}

pub use tools::DISPATCHED_TOOLS;

#[cfg(test)]
use tools::format_recipients;

#[cfg(test)]
mod tests;
