#[path = "support/binary.rs"]
mod binary;

#[path = "support/cleanup.rs"]
mod cleanup;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    os::unix::{
        fs::PermissionsExt,
        net::{UnixListener, UnixStream},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    },
    thread,
    time::Duration,
};
use unicode_width::UnicodeWidthStr;

const SPACE_ID: &str = "w1";
const WINDOW_ID: &str = "window:1";
const PANE_ONE: &str = "block:0001";
const PANE_TWO: &str = "block:0002";

fn read_ws_frame(stream: &mut UnixStream) -> io::Result<Option<Value>> {
    let mut header = [0_u8; 2];
    if let Err(error) = stream.read_exact(&mut header) {
        if matches!(
            error.kind(),
            io::ErrorKind::UnexpectedEof | io::ErrorKind::ConnectionReset
        ) {
            return Ok(None);
        }
        return Err(error);
    }
    let opcode = header[0] & 0x0f;
    let masked = (header[1] & 0x80) != 0;
    let len = match header[1] & 0x7f {
        126 => {
            let mut ext = [0_u8; 2];
            stream.read_exact(&mut ext)?;
            usize::from(u16::from_be_bytes(ext))
        }
        127 => {
            let mut ext = [0_u8; 8];
            stream.read_exact(&mut ext)?;
            usize::try_from(u64::from_be_bytes(ext))
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "frame too large"))?
        }
        short => usize::from(short),
    };
    let mask = if masked {
        let mut key = [0_u8; 4];
        stream.read_exact(&mut key)?;
        Some(key)
    } else {
        None
    };
    let mut payload = vec![0_u8; len];
    stream.read_exact(&mut payload)?;
    if let Some(key) = mask {
        for (index, byte) in payload.iter_mut().enumerate() {
            *byte ^= key[index % 4];
        }
    }
    if opcode == 0x8 {
        return Ok(None);
    }
    if opcode == 0x9 {
        send_ws_frame(stream, 0xA, &payload)?;
        return read_ws_frame(stream);
    }
    serde_json::from_slice(&payload)
        .map(Some)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

fn send_ws_frame(stream: &mut UnixStream, opcode: u8, payload: &[u8]) -> io::Result<()> {
    let mut frame = Vec::with_capacity(10 + payload.len());
    frame.push(0x80 | opcode);
    if payload.len() < 126 {
        frame.push(u8::try_from(payload.len()).expect("checked above"));
    } else if u16::try_from(payload.len()).is_ok() {
        frame.push(126);
        frame.extend_from_slice(
            &u16::try_from(payload.len())
                .expect("checked above")
                .to_be_bytes(),
        );
    } else {
        frame.push(127);
        frame.extend_from_slice(&(payload.len() as u64).to_be_bytes());
    }
    frame.extend_from_slice(payload);
    stream.write_all(&frame)?;
    stream.flush()
}

fn send_ws_json(stream: &mut UnixStream, value: &Value) -> io::Result<()> {
    let bytes = serde_json::to_vec(value)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    send_ws_frame(stream, 0x1, &bytes)
}

fn read_http_upgrade(stream: &mut UnixStream) -> io::Result<()> {
    let mut head = Vec::new();
    let mut byte = [0_u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        stream.read_exact(&mut byte)?;
        head.push(byte[0]);
    }
    stream.write_all(
        b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Protocol: rex.control.v1\r\n\r\n",
    )?;
    stream.flush()
}

#[cfg(target_os = "linux")]
fn process_incarnation(pid: u32) -> String {
    let text = fs::read_to_string(format!("/proc/{pid}/stat")).expect("read /proc stat");
    let (_, fields) = text.rsplit_once(')').expect("parse /proc stat");
    let start_ticks = fields
        .split_whitespace()
        .nth(19)
        .expect("read process start ticks");
    let boot_id = fs::read_to_string("/proc/sys/kernel/random/boot_id").expect("read boot_id");
    format!("{pid}@{}:{start_ticks}", boot_id.trim())
}

#[cfg(target_os = "macos")]
fn process_incarnation(pid: u32) -> String {
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::uninit();
    let size = libc::c_int::try_from(std::mem::size_of::<libc::proc_bsdinfo>()).unwrap();
    let written = unsafe {
        libc::proc_pidinfo(
            libc::c_int::try_from(pid).unwrap(),
            libc::PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    assert_eq!(written, size, "read proc_bsdinfo for {pid}");
    let info = unsafe { info.assume_init() };
    let start = info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec;
    format!("{pid}@{start}")
}

fn hold_bridge_lock(state: &Path, endpoint: &str) -> File {
    let dir = state.join("rex-bridge");
    fs::create_dir_all(&dir).expect("create rex-bridge directory");
    let hash: String = Sha256::digest(endpoint.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let lock = fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(dir.join(format!("{hash}.lock")))
        .expect("open rex-bridge lock");
    lock.try_lock().expect("lock rex-bridge");
    lock
}

fn spawn_isolated_sleep() -> Child {
    let mut cmd = Command::new("/bin/sh");
    cmd.args(["-c", "exec sleep 3600"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: `setpgid(0, 0)` is async-signal-safe and puts the placeholder
    // shell in its own single-member process group so `shell_of` sees an idle shell.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setpgid(0, 0) != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    cmd.spawn().expect("spawn placeholder pane shell")
}

struct RexShared {
    root: PathBuf,
    socket: PathBuf,
    shell_pid: u32,
    agent: AtomicBool,
    second_pane: AtomicBool,
    drop_pane: AtomicBool,
    busy: AtomicBool,
    running_pid: AtomicU32,
    layers: Mutex<Vec<Value>>,
    prompts: Mutex<Vec<(String, String)>>,
    runs: Mutex<Vec<(String, String)>>,
    pending_paste: Mutex<Option<(String, String)>>,
    runners: Mutex<Vec<thread::JoinHandle<()>>>,
}

impl RexShared {
    fn blocks(&self) -> Vec<&'static str> {
        let mut list = Vec::new();
        if !self.drop_pane.load(Ordering::SeqCst) {
            list.push(PANE_ONE);
        }
        if self.second_pane.load(Ordering::SeqCst) {
            list.push(PANE_TWO);
        }
        list
    }

    fn has_block(&self, block: &str) -> bool {
        self.blocks().contains(&block)
    }

    fn answer_request(
        self: &Arc<Self>,
        method: &str,
        payload: &Value,
        stream: &mut UnixStream,
        id: Value,
        seq: &mut u64,
    ) -> io::Result<()> {
        match method {
            "server.status" => send_response(
                stream,
                id,
                seq,
                json!({
                    "pid": std::process::id(),
                    "host_id": "test-host",
                    "listeners": [{
                        "primary": true,
                        "transport": "unix",
                        "addresses": [self.socket.display().to_string()]
                    }]
                }),
            ),
            "session.list" => send_response(
                stream,
                id,
                seq,
                json!({
                    "sessions": [{"session_id": SPACE_ID, "label": "Main"}]
                }),
            ),
            "session.attach" => {
                let blocks: Vec<Value> = self
                    .blocks()
                    .into_iter()
                    .map(|block_id| json!({"block_id": block_id, "host_id": "test-host"}))
                    .collect();
                send_response(
                    stream,
                    id,
                    seq,
                    json!({
                        "view": {
                            "windows": [{
                                "window_id": WINDOW_ID,
                                "layers": [{"blocks": blocks}]
                            }]
                        }
                    }),
                )
            }
            "session.list_blocks" => {
                let blocks: Vec<Value> = self
                    .blocks()
                    .into_iter()
                    .map(|block_id| {
                        json!({
                            "block_id": block_id,
                            "label": "",
                            "creator_name": "com.superlogical.terminal",
                            "host_id": "test-host",
                            "window_id": WINDOW_ID
                        })
                    })
                    .collect();
                send_response(stream, id, seq, json!({"blocks": blocks}))
            }
            "target.resolve" => {
                let query = payload["queries"][0].as_str().unwrap_or_default();
                let kind = payload["kind"].as_str().unwrap_or_default();
                let missing = kind == "block" && !self.has_block(query);
                let result = if missing {
                    json!({"query": query, "status": "not_found"})
                } else {
                    json!({
                        "query": query,
                        "status": "resolved",
                        "target": {"session_id": SPACE_ID, "label": "Main"}
                    })
                };
                send_response(stream, id, seq, json!({"results": [result]}))
            }
            "com.superlogical.terminal.process" => {
                let block = payload["block_id"].as_str().unwrap_or_default();
                let running = self.running_pid.load(Ordering::SeqCst);
                let reply = if block == PANE_ONE && running != 0 {
                    json!({
                        "child": {"pid": self.shell_pid, "name": "sh", "path": "/bin/sh"},
                        "foreground": {"pid": running, "name": "namedrop", "path": "/bin/sh", "cwd": "/repo"},
                        "ancestors": [{"pid": self.shell_pid, "name": "sh", "path": "/bin/sh"}]
                    })
                } else if block == PANE_ONE && self.agent.load(Ordering::SeqCst) {
                    json!({
                        "child": {"pid": self.shell_pid, "name": "sh", "path": "/bin/sh"},
                        "foreground": {"pid": self.shell_pid, "name": "pi", "path": "/usr/bin/pi", "cwd": "/repo"},
                        "ancestors": []
                    })
                } else if block == PANE_ONE && self.busy.load(Ordering::SeqCst) {
                    json!({
                        "child": {"pid": self.shell_pid, "name": "sh", "path": "/bin/sh"},
                        "foreground": {"pid": std::process::id(), "name": "sleep", "path": "/bin/sleep", "cwd": "/repo"},
                        "ancestors": [{"pid": self.shell_pid, "name": "sh", "path": "/bin/sh"}]
                    })
                } else {
                    json!({
                        "child": {"pid": self.shell_pid, "name": "sh", "path": "/bin/sh"},
                        "foreground": {"pid": self.shell_pid, "name": "sh", "path": "/bin/sh", "cwd": "/repo"},
                        "ancestors": []
                    })
                };
                send_response(stream, id, seq, reply)
            }
            "com.superlogical.terminal.program_status" => {
                let block = payload["block_id"].as_str().unwrap_or_default();
                let reply = if block == PANE_ONE && self.agent.load(Ordering::SeqCst) {
                    json!({
                        "records": [{
                            "id": "",
                            "state": "idle",
                            "app": "pi",
                            "owner": {"pid": self.shell_pid, "name": "pi"}
                        }]
                    })
                } else {
                    json!({"records": []})
                };
                send_response(stream, id, seq, reply)
            }
            "com.superlogical.terminal.input" => {
                let block = payload["block_id"].as_str().unwrap_or_default().to_owned();
                let paste = payload["args"]["parts"]
                    .as_array()
                    .and_then(|parts| parts.iter().find_map(|part| part["paste"].as_str()))
                    .unwrap_or_default()
                    .to_owned();
                self.prompts
                    .lock()
                    .expect("prompts lock")
                    .push((block.clone(), paste));
                send_response(stream, id, seq, json!({}))?;
                // Confirm the prompt immediately via a root program_status_changed
                // event carrying a seq strictly greater than the response seq.
                let event_seq = *seq;
                *seq += 1;
                send_ws_json(
                    stream,
                    &json!({
                        "type": "event",
                        "seq": event_seq,
                        "payload": {
                            "type": "session_event",
                            "payload": {
                                "session_id": SPACE_ID,
                                "event": {
                                    "type": "block_event",
                                    "payload": {
                                        "block_id": block,
                                        "creator_name": "com.superlogical.terminal",
                                        "name": "program_status_changed",
                                        "payload": {
                                            "id": "",
                                            "record": {"state": "working", "app": "pi"}
                                        }
                                    }
                                }
                            }
                        }
                    }),
                )
            }
            "block.event" => {
                let block = payload["block_id"].as_str().unwrap_or_default().to_owned();
                let event = &payload["event"];
                match event["type"].as_str() {
                    Some("paste") => {
                        let text = event["payload"]["text"]
                            .as_str()
                            .unwrap_or_default()
                            .to_owned();
                        *self.pending_paste.lock().expect("paste lock") = Some((block, text));
                    }
                    Some("key") if event["payload"]["key"] == "enter" => {
                        if let Some((pasted_block, line)) =
                            self.pending_paste.lock().expect("paste lock").take()
                        {
                            self.runs
                                .lock()
                                .expect("runs lock")
                                .push((pasted_block, line.clone()));
                            let mut cmd = Command::new("/bin/sh");
                            cmd.args(["-c", &format!("exec {line}")])
                                .env("HOME", self.root.join("home"))
                                .env("TMPDIR", &self.root)
                                .env_remove("REX_BLOCK")
                                .env_remove("REX_SERVER")
                                .env_remove("XDG_CONFIG_HOME")
                                .stdin(Stdio::null())
                                .stdout(Stdio::piped())
                                .stderr(Stdio::piped());
                            // SAFETY: `setpgid(0, 0)` puts the terminal runner in its
                            // own process group so `execute_terminal` sees itself in
                            // the pane's foreground process group.
                            unsafe {
                                cmd.pre_exec(|| {
                                    if libc::setpgid(0, 0) != 0 {
                                        return Err(io::Error::last_os_error());
                                    }
                                    Ok(())
                                });
                            }
                            let child = cmd.spawn().expect("spawn pasted terminal command");
                            self.running_pid.store(child.id(), Ordering::SeqCst);
                            let shared = Arc::clone(self);
                            let handle = thread::spawn(move || {
                                let output =
                                    child.wait_with_output().expect("wait terminal command");
                                shared.running_pid.store(0, Ordering::SeqCst);
                                let mut combined = output.stdout;
                                combined.extend_from_slice(&output.stderr);
                                let _ = fs::write(shared.root.join("run-output"), combined);
                            });
                            self.runners.lock().expect("runners lock").push(handle);
                        }
                    }
                    _ => {}
                }
                send_response(stream, id, seq, json!({}))
            }
            "session.new_layer" => {
                self.layers
                    .lock()
                    .expect("layers lock")
                    .push(payload.clone());
                send_response(stream, id, seq, json!({"block_id": "layer:popup"}))
            }
            "session.set_block_label"
            | "session.set_window_label"
            | "session.attach_all"
            | "client.set_label"
            | "server.config_reload"
            | "client.keymap"
            | "client.action" => send_response(stream, id, seq, json!({})),
            other => panic!("unexpected Rex call: {other} ({payload})"),
        }
    }
}

fn send_response(
    stream: &mut UnixStream,
    id: Value,
    seq: &mut u64,
    payload: Value,
) -> io::Result<()> {
    let current = *seq;
    *seq += 1;
    send_ws_json(
        stream,
        &json!({"type": "response", "id": id, "seq": current, "payload": payload}),
    )
}

fn serve_connection(mut stream: UnixStream, shared: Arc<RexShared>) -> io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    if read_http_upgrade(&mut stream).is_err() {
        return Ok(());
    }
    let Some(hello) = read_ws_frame(&mut stream)? else {
        return Ok(());
    };
    if hello["type"] != "hello" {
        return Ok(());
    }
    send_ws_json(
        &mut stream,
        &json!({
            "type": "welcome",
            "protocol": "rex.control.v1",
            "api_revision": 20,
            "limits": {"max_message_bytes": 4_194_304}
        }),
    )?;
    let mut seq = 1_u64;
    while let Some(request) = read_ws_frame(&mut stream)? {
        let method = request["method"].as_str().unwrap_or_default().to_owned();
        let id = request["id"].clone();
        shared.answer_request(&method, &request["payload"], &mut stream, id, &mut seq)?;
    }
    Ok(())
}

struct ScriptedRex {
    socket: PathBuf,
    endpoint: String,
    shared: Arc<RexShared>,
    shutdown: Arc<AtomicBool>,
    server: Option<thread::JoinHandle<()>>,
    shell_child: Child,
    _bridge_lock: File,
}

impl ScriptedRex {
    fn start(root: &Path, state: &Path) -> Self {
        let socket = root.join("rex.sock");
        let endpoint = format!("rex:{}", socket.display());
        let bridge_lock = hold_bridge_lock(state, &endpoint);
        let shell_child = spawn_isolated_sleep();
        let listener = UnixListener::bind(&socket).expect("bind scripted Rex socket");
        let shared = Arc::new(RexShared {
            root: root.to_path_buf(),
            socket: socket.clone(),
            shell_pid: shell_child.id(),
            agent: AtomicBool::new(false),
            second_pane: AtomicBool::new(false),
            drop_pane: AtomicBool::new(false),
            busy: AtomicBool::new(false),
            running_pid: AtomicU32::new(0),
            layers: Mutex::new(Vec::new()),
            prompts: Mutex::new(Vec::new()),
            runs: Mutex::new(Vec::new()),
            pending_paste: Mutex::new(None),
            runners: Mutex::new(Vec::new()),
        });
        let shutdown = Arc::new(AtomicBool::new(false));
        let server_shared = Arc::clone(&shared);
        let server_shutdown = Arc::clone(&shutdown);
        let server = thread::spawn(move || {
            let mut handlers = Vec::new();
            for incoming in listener.incoming() {
                if server_shutdown.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(stream) = incoming else {
                    break;
                };
                let shared = Arc::clone(&server_shared);
                handlers.push(thread::spawn(move || {
                    let _ = serve_connection(stream, shared);
                }));
            }
            for handler in handlers {
                let _ = handler.join();
            }
        });
        Self {
            socket,
            endpoint,
            shared,
            shutdown,
            server: Some(server),
            shell_child,
            _bridge_lock: bridge_lock,
        }
    }

    fn join_runners(&self) {
        let handles: Vec<_> = self
            .shared
            .runners
            .lock()
            .expect("runners lock")
            .drain(..)
            .collect();
        for handle in handles {
            let _ = handle.join();
        }
    }
}

static NEXT: AtomicU64 = AtomicU64::new(0);

struct Fixture {
    root: PathBuf,
    rex: ScriptedRex,
}

impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "namedrop-name-popup-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(root.join("home")).expect("create fixture home");
        let root = fs::canonicalize(root).expect("canonicalize fixture root");
        let state = root.join("state");
        fs::create_dir_all(&state).expect("create fixture state");
        fs::set_permissions(&state, fs::Permissions::from_mode(0o700))
            .expect("restrict fixture state permissions");
        let rex = ScriptedRex::start(&root, &state);
        Self { root, rex }
    }

    fn state(&self) -> PathBuf {
        self.root.join("state")
    }

    fn set_agent(&self, agent: bool) {
        self.rex.shared.agent.store(agent, Ordering::SeqCst);
    }

    fn set_agent_session(&self, session: Option<&str>) {
        let path = self.state().join("rex/sessions/0001.json");
        match session {
            Some(session) => {
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                let incarnation = process_incarnation(self.rex.shared.shell_pid);
                let binding = json!({
                    "block": PANE_ONE,
                    "endpoint": self.rex.endpoint,
                    "space": SPACE_ID,
                    "foreground": incarnation,
                    "agent": incarnation,
                    "runtime": "pi",
                    "session": session,
                    "bound_at_ms": 1
                });
                fs::write(&path, serde_json::to_vec(&binding).unwrap()).unwrap();
            }
            None => {
                let _ = fs::remove_file(&path);
            }
        }
    }

    fn set_second_pane(&self, enabled: bool) {
        self.rex.shared.second_pane.store(enabled, Ordering::SeqCst);
    }

    fn drop_pane(&self) {
        self.rex.shared.drop_pane.store(true, Ordering::SeqCst);
    }

    fn set_busy(&self, busy: bool) {
        self.rex.shared.busy.store(busy, Ordering::SeqCst);
    }

    fn layers(&self) -> Vec<Value> {
        self.rex.shared.layers.lock().expect("layers lock").clone()
    }

    fn prompts(&self) -> Vec<(String, String)> {
        self.rex
            .shared
            .prompts
            .lock()
            .expect("prompts lock")
            .clone()
    }

    fn runs(&self) -> Vec<(String, String)> {
        self.rex.shared.runs.lock().expect("runs lock").clone()
    }

    fn persona(&self) -> Value {
        self.addresses()[0]["persona"].clone()
    }

    fn command(&self) -> Command {
        let mut cmd = crate::binary::namedrop();
        cmd.env("TMPDIR", &self.root)
            .env("HOME", self.root.join("home"))
            .env("NAMEDROP_ENDPOINT", &self.rex.endpoint)
            .env("NAMEDROP_STATE_DIR", self.state())
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("REX_BLOCK")
            .env_remove("REX_SERVER")
            .env_remove("NAMEDROP_SPACE_ID")
            .env_remove("NAMEDROP_PANE_ID")
            .env("NAMEDROP_TARGET_WORKSPACE", SPACE_ID)
            .env("NAMEDROP_TARGET_PANE", PANE_ONE)
            .env("NAMEDROP_TARGET_TERMINAL", PANE_ONE)
            .env("NAMEDROP_TARGET_SESSION", "session-1");
        cmd
    }

    fn activate(&self) {
        let out = self
            .command()
            .args([
                "--space",
                SPACE_ID,
                "--pane",
                PANE_ONE,
                "activate",
                "--input-json",
                r#"{"confirmed":true}"#,
            ])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
    }

    fn run(&self, input: &str, agent: bool) -> Output {
        self.set_agent(agent);
        self.spawn("name", input, &[])
    }

    fn manage(&self, input: &str) -> Output {
        self.spawn("manage", input, &[])
    }

    fn spawn(&self, mode: &str, input: &str, env: &[(&str, &str)]) -> Output {
        let mut command = self.command();
        command.args(["ui", "run", mode]);
        for (key, value) in env {
            command.env(key, value);
        }
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    }

    fn addresses(&self) -> Value {
        let out = self
            .command()
            .args(["--space", SPACE_ID, "address", "list"])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        serde_json::from_slice::<Value>(&out.stdout).unwrap()["data"].clone()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.rex.join_runners();
        self.rex.shutdown.store(true, Ordering::SeqCst);
        let _ = UnixStream::connect(&self.rex.socket);
        if let Some(handle) = self.rex.server.take() {
            let _ = handle.join();
        }
        let _ = self.rex.shell_child.kill();
        let _ = self.rex.shell_child.wait();
        cleanup::remove_fixture(&self.root).unwrap();
    }
}

fn prose_text(text: &str) -> String {
    text.lines()
        .map(|line| {
            line.strip_prefix("│ ")
                .and_then(|line| line.strip_suffix('│'))
                .unwrap_or(line)
                .trim()
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[test]
fn status_launch_preserves_origin_and_never_prompts_it() {
    let f = Fixture::new();
    f.set_agent(true);
    f.set_agent_session(Some("origin-session"));
    let output = f
        .command()
        .args([
            "--space", SPACE_ID, "--pane", PANE_ONE, "ui", "launch", "status",
        ])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let layers = f.layers();
    assert_eq!(layers.len(), 1, "{layers:?}");
    assert_eq!(layers[0]["session_id"], SPACE_ID);
    assert_eq!(layers[0]["window_id"], WINDOW_ID);
    assert_eq!(layers[0]["focus"], true);
    assert_eq!(
        layers[0]["bounds"],
        json!({"x": 0.15, "y": 0.15, "w": 0.7, "h": 0.7})
    );
    let command: Vec<&str> = layers[0]["layout"]["block"]["options"]["command"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    for expected in [
        format!("NAMEDROP_TARGET_WORKSPACE={SPACE_ID}"),
        format!("NAMEDROP_TARGET_PANE={PANE_ONE}"),
        format!("NAMEDROP_TARGET_TERMINAL={PANE_ONE}"),
        "NAMEDROP_TARGET_SESSION=origin-session".to_owned(),
        format!("NAMEDROP_STATE_DIR={}", f.state().display()),
        "--endpoint".to_owned(),
        f.rex.endpoint.clone(),
        "ui".to_owned(),
        "run".to_owned(),
        "status".to_owned(),
    ] {
        assert!(
            command.iter().any(|arg| *arg == expected),
            "missing {expected}: {command:?}"
        );
    }
    assert!(f.prompts().is_empty());
    assert!(f.runs().is_empty());
    assert!(!f.state().join("namedrop.sqlite3").exists());
}

#[test]
fn doctor_popup_keeps_diagnostics_visible_and_refresh_is_read_only() {
    let f = Fixture::new();
    let out = f.spawn("doctor", "Rr><\u{1b}", &[]);
    assert!(out.status.success(), "{out:?}");
    let text = String::from_utf8_lossy(&out.stdout);
    // Every page, including each refresh, ends in its controls.
    assert!(text.matches("esc close").count() >= 3, "{text}");
    assert!(text.contains("▲ needs attention"), "{text}");
    assert!(text.contains("esc close"), "{text}");
    assert!(!f.state().join("namedrop.sqlite3").exists());
    assert!(f.runs().is_empty());
}

#[test]
fn doctor_popup_pages_long_guidance_without_hiding_the_controls() {
    let f = Fixture::new();
    let mut state = f.root.clone();
    for _ in 0..4 {
        state.push("long-path-".repeat(20));
    }
    let _long_bridge_lock = hold_bridge_lock(&state, &f.rex.endpoint);
    // Arrow keys page as well as < and >. An arrow starts with the Esc byte,
    // which on its own used to close the popup.
    let out = f.spawn(
        "doctor",
        "\u{1b}[C\u{1b}[D><\n",
        &[("NAMEDROP_STATE_DIR", state.to_str().unwrap())],
    );
    assert!(out.status.success(), "{out:?}");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        drawn_pages(&text).iter().filter(|&&page| page == 2).count() >= 2,
        "{text}"
    );
    assert!(
        drawn_pages(&text).iter().filter(|&&page| page == 1).count() >= 3,
        "{text}"
    );
    assert!(
        text.replace('\n', "").contains("'w1'"),
        "repair command's final target is missing: {text}"
    );
    assert!(
        text.lines().all(|line| UnicodeWidthStr::width(line) <= 72),
        "{text}"
    );
    assert!(!state.join("namedrop.sqlite3").exists());
}

#[test]
fn doctor_popup_asks_the_invoking_agent_and_leaves_the_issues_open() {
    let f = Fixture::new();
    f.activate();
    assert!(f.run("fixer\n\n\n", true).status.success());
    // Bind session-1 after naming so Doctor still sees an unregistered session
    // issue and enables asking the invoking agent for help.
    f.set_agent_session(Some("session-1"));
    // Opening Doctor pins the Agent Session the popup will be allowed to ask.
    let launched = f
        .command()
        .args([
            "--space", SPACE_ID, "--pane", PANE_ONE, "ui", "launch", "doctor",
        ])
        .output()
        .unwrap();
    assert!(launched.status.success(), "{launched:?}");
    let opened = f.layers()[0]["layout"]["block"]["options"]["command"].to_string();
    assert!(
        opened.contains("NAMEDROP_TARGET_SESSION=session-1"),
        "{opened}"
    );
    // Paging, refresh and close must never ask for help.
    let quiet = f.spawn("doctor", "r><\u{1b}", &[]);
    assert!(quiet.status.success(), "{quiet:?}");
    let text = String::from_utf8_lossy(&quiet.stdout);
    assert!(text.contains("a ask an agent to help"), "{text}");
    assert!(!text.contains("Asked @"), "{text}");
    assert!(f.prompts().is_empty(), "refresh or close asked an agent");

    let out = f.spawn("doctor", "A\n", &[]);
    assert!(out.status.success(), "{out:?}");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("Rex accepted the prompt."), "{text}");
    assert!(text.contains("not the agent acting"), "{text}");
    assert!(text.contains("no issue is fixed yet."), "{text}");
    assert!(
        text.contains("Go back to the pane you opened Doctor from"),
        "{text}"
    );
    assert!(text.contains("steps it needs from you."), "{text}");
    // The prompt reached the invoking pane itself, not merely some named agent.
    let prompts = f.prompts();
    assert_eq!(prompts.len(), 1, "{prompts:?}");
    assert_eq!(prompts[0].0, PANE_ONE);
    assert!(
        prompts[0].1.contains(&format!(
            "Namedrop Doctor assistance request for this exact pane {PANE_ONE}"
        )),
        "{:?}",
        prompts[0]
    );
}

#[test]
fn doctor_popup_asks_an_unnamed_agent_pane_without_inventing_a_mention() {
    let f = Fixture::new();
    f.set_agent(true);
    f.set_agent_session(Some("session-1"));
    let out = f.spawn("doctor", "A\n", &[]);
    assert!(out.status.success(), "{out:?}");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("Rex accepted the prompt."), "{text}");
    assert!(text.contains("no issue is fixed yet."), "{text}");
    // The pane has no Namedrop name, so the popup must not print one.
    let accepted = text.rsplit("◆ Namedrop › Doctor").next().unwrap();
    assert!(!accepted.contains('@'), "{accepted}");
    let prompts = f.prompts();
    assert_eq!(prompts.len(), 1, "{prompts:?}");
    assert_eq!(prompts[0].0, PANE_ONE);
}

#[test]
fn doctor_popup_keeps_diagnostics_usable_when_no_agent_can_be_asked() {
    let f = Fixture::new();
    let out = f.spawn("doctor", "A\u{1b}", &[]);
    assert!(out.status.success(), "{out:?}");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.contains("The invoking pane is not a supported agent."),
        "{text}"
    );
    assert!(!text.contains("Asked @"), "{text}");
    assert!(f.prompts().is_empty(), "a refusal still prompted");
    // A pane that swapped its agent session while Doctor stayed open.
    f.set_agent(true);
    f.set_agent_session(Some("session-2"));
    let stale = f.spawn("doctor", "A\u{1b}", &[]);
    assert!(stale.status.success(), "{stale:?}");
    let text = String::from_utf8_lossy(&stale.stdout);
    assert!(
        text.contains("The pane changed session; nothing was sent."),
        "{text}"
    );
    assert!(f.prompts().is_empty(), "a stale session still prompted");
    // The popup stays open on its diagnostics instead of closing on the error.
    assert!(text.matches("▲ needs attention").count() >= 2, "{text}");
    assert!(
        text.lines().all(|line| UnicodeWidthStr::width(line) <= 72),
        "{text}"
    );
}

#[test]
fn doctor_popup_shows_unavailable_state_without_modifying_it() {
    let f = Fixture::new();
    let state = f.state().join("namedrop.sqlite3");
    fs::write(&state, "not a database").unwrap();
    let out = f.spawn("doctor", "\n", &[]);
    assert!(out.status.success(), "{out:?}");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.contains("could not complete its health check"),
        "{text}"
    );
    assert!(text.contains("esc close"), "{text}");
    assert_eq!(fs::read_to_string(state).unwrap(), "not a database");
}

#[test]
fn management_renames_and_toggles_delivery_without_replacing_the_identity() {
    let f = Fixture::new();
    f.activate();
    assert!(f.run("build\n\n", false).status.success());
    let original = f.addresses()[0].clone();
    let out = f.manage("\nrchecks\n\nd");
    assert!(out.status.success(), "{out:?}");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("◆ Namedrop › Names"), "{text}");
    assert!(text.contains("@build"), "{text}");
    assert!(text.contains("@checks"), "{text}");
    let changed = f.addresses()[0].clone();
    assert_eq!(changed["id"], original["id"]);
    assert_eq!(changed["pane_id"], PANE_ONE);
    assert_eq!(changed["pane_type"], "terminal");
    assert_eq!(changed["alias"], "checks");
    assert_eq!(changed["collaboration_disabled"], true);
    assert!(f.manage("\ne").status.success());
    assert_eq!(f.addresses()[0]["collaboration_disabled"], false);
}

#[test]
fn management_offers_naming_in_a_fresh_space_without_activating_on_open() {
    let f = Fixture::new();
    let out = f.manage("\u{1b}");
    assert!(out.status.success(), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stdout).contains("n name this pane"));
    let list = f
        .command()
        .args(["--space", SPACE_ID, "address", "list"])
        .output()
        .unwrap();
    assert!(
        !list.status.success(),
        "opening activated the space: {list:?}"
    );
    // N opens naming, Enter confirms Rex activation, then name + terminal type.
    let out = f.manage("N\nfirst\n\n");
    assert!(out.status.success(), "{out:?}");
    assert_eq!(f.addresses()[0]["alias"], "first");
    assert_eq!(f.addresses()[0]["pane_id"], PANE_ONE);
}

#[test]
fn management_detaches_and_reattaches_to_the_invoking_pane() {
    let f = Fixture::new();
    f.activate();
    assert!(f.run("build\n\n", false).status.success());
    let original = f.addresses()[0]["id"].clone();
    assert!(f.manage("\nuy\n").status.success());
    assert!(f.addresses()[0]["pane_id"].is_null());
    let out = f.manage("\nby\n");
    assert!(out.status.success(), "{out:?}");
    assert_eq!(f.addresses()[0]["id"], original);
    assert_eq!(f.addresses()[0]["pane_id"], PANE_ONE);
}

#[test]
fn management_removes_only_the_selected_name_after_confirmation() {
    let f = Fixture::new();
    f.activate();
    assert!(f.run("build\n\n", false).status.success());
    for input in ["\u{1b}", "\nr\u{1b}", "\nxn\n", "\nx\n"] {
        let out = f.manage(input);
        assert!(out.status.success(), "{input:?}: {out:?}");
        assert_eq!(f.addresses()[0]["alias"], "build");
    }
    let out = f.manage("\nxy\n");
    assert!(out.status.success(), "{out:?}");
    assert!(f.addresses().as_array().unwrap().is_empty());
    assert!(
        f.layers().is_empty(),
        "manager tried to open another host layer"
    );
}

// A message never goes to its own author, so terminal work for @build is sent
// from a second named pane.
fn name_sender(f: &Fixture) {
    f.set_second_pane(true);
    let named = f
        .command()
        .args([
            "--space", SPACE_ID, "--pane", PANE_TWO, "name", "@sender", "--type", "agent",
        ])
        .output()
        .unwrap();
    assert!(named.status.success(), "{named:?}");
}

#[test]
fn management_refuses_removal_with_pending_work() {
    let f = Fixture::new();
    f.activate();
    assert!(f.run("build\n\n", false).status.success());
    let paused = f
        .command()
        .args(["--space", SPACE_ID, "space", "pause"])
        .output()
        .unwrap();
    assert!(paused.status.success(), "{paused:?}");
    name_sender(&f);
    let out = f
        .command()
        .args([
            "--space",
            SPACE_ID,
            "--pane",
            PANE_TWO,
            "send",
            "--input-json",
            r#"{"source":"@build printf hello","request_id":"pending-for-manager"}"#,
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let out = f.manage("\nxy\n");
    assert!(out.status.success(), "{out:?}");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        prose_text(&text).contains("requires every queued delivery to be terminal"),
        "{text}"
    );
    assert_eq!(f.addresses()[0]["alias"], "build");
    assert_eq!(f.addresses()[0]["pane_id"], PANE_ONE);
}

#[test]
fn management_enable_retries_busy_terminal_work_while_the_menu_stays_open() {
    let f = Fixture::new();
    f.activate();
    assert!(f.run("build\n\n", false).status.success());
    let operation = |args: &[&str]| {
        let out = f
            .command()
            .args(["--space", SPACE_ID, "--pane", PANE_ONE])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
    };
    operation(&["space", "pause"]);
    name_sender(&f);
    let sent = f
        .command()
        .args([
            "--space",
            SPACE_ID,
            "--pane",
            PANE_TWO,
            "send",
            "--input-json",
        ])
        .arg(r#"{"source":"@build printf done","request_id":"manager-enable-retry"}"#)
        .output()
        .unwrap();
    assert!(sent.status.success(), "{sent:?}");
    assert!(f.manage("\nd").status.success());
    operation(&["space", "resume"]);
    f.set_busy(true);
    let mut child = f
        .command()
        .args(["ui", "run", "manage"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    input.write_all(b"\ne").unwrap();
    let mut displayed = Vec::new();
    let mut byte = [0];
    while displayed
        .windows("↑↓ select  ↵ manage".len())
        .filter(|part| *part == "↑↓ select  ↵ manage".as_bytes())
        .count()
        < 2
    {
        assert_eq!(child.stdout.as_mut().unwrap().read(&mut byte).unwrap(), 1);
        displayed.push(byte[0]);
    }
    f.set_busy(false);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
    let dispatched = || f.runs().iter().any(|(pane, _)| pane == PANE_ONE);
    while !dispatched() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let dispatched_while_open = dispatched();
    // Closing this fixture emits no Rex events. Only the manager's watcher
    // can notice the shell becoming idle without further human input.
    input.write_all(b"\x04").unwrap();
    drop(input);
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(
        dispatched_while_open,
        "enabling left the queued command without a watcher"
    );
    assert!(f.runs().iter().any(|(pane, _)| pane == PANE_ONE));
    // Wait for the spawned terminal command and the reconciliation worker to
    // finish writing state before inspecting output and removing the fixture.
    f.rex.join_runners();
    let directory = fs::read_dir(f.state().join("agent-status-reconciliation"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(directory.join("worker.lock"))
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        if lock.try_lock().is_ok() {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "test worker did not finish: {}",
            fs::read_to_string(f.root.join("run-output")).unwrap_or_default()
        );
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    assert!(fs::read_dir(directory).unwrap().all(|entry| {
        !entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with("pending-")
    }));
    let output = fs::read_to_string(f.root.join("run-output")).unwrap();
    assert!(output.contains("[Namedrop: exit 0]"), "{output}");
}

#[test]
fn management_pages_through_names_and_edits_the_selected_identity() {
    let f = Fixture::new();
    f.activate();
    for index in 1..=9 {
        let name = if index == 9 {
            "long-name".repeat(10)
        } else {
            format!("name-{index}")
        };
        assert!(f.run(&format!("{name}\n\n"), false).status.success());
        let addresses = f.addresses();
        let address = addresses
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["pane_id"] == PANE_ONE)
            .unwrap();
        let out = f
            .command()
            .args([
                "--space",
                SPACE_ID,
                "address",
                "unbind",
                "--input-json",
                &json!({"address_id": address["id"]}).to_string(),
            ])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
    }
    let selected_id = f.addresses()[8]["id"].clone();
    let keys = format!("{}\u{1b}[A\u{1b}OB\nrrenamed\n", "\u{1b}[B".repeat(10));
    let out = f.manage(&keys);
    assert!(out.status.success(), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stdout).contains("←→ page"));
    for line in String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|line| line.starts_with("│"))
    {
        assert!(UnicodeWidthStr::width(line) <= 72, "menu row wraps: {line}");
    }
    let addresses = f.addresses();
    assert_eq!(addresses.as_array().unwrap().len(), 9);
    assert_eq!(
        addresses
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["id"] == selected_id)
            .unwrap()["alias"],
        "renamed"
    );
}

#[test]
fn management_rechecks_the_physical_pane_after_the_menu_choice() {
    let f = Fixture::new();
    f.activate();
    assert!(f.run("build\n\n", false).status.success());
    let mut child = f
        .command()
        .args(["ui", "run", "manage"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    input.write_all(b"\n").unwrap();
    let mut displayed = Vec::new();
    let mut byte = [0];
    while !displayed.ends_with(b"esc back") {
        assert_eq!(child.stdout.as_mut().unwrap().read(&mut byte).unwrap(), 1);
        displayed.push(byte[0]);
    }
    f.drop_pane();
    input.write_all(b"rghost\n").unwrap();
    drop(input);
    let out = child.wait_with_output().unwrap();
    assert!(!out.status.success(), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("The invoking pane has closed"),
        "{out:?}"
    );
    assert_eq!(f.addresses()[0]["alias"], "build");
}

#[test]
fn launch_pins_invoking_pane_not_popup_and_forwards_state() {
    let f = Fixture::new();
    let out = f
        .command()
        .args([
            "--space", SPACE_ID, "--pane", PANE_ONE, "ui", "launch", "name",
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let layers = f.layers();
    assert_eq!(layers.len(), 1, "{layers:?}");
    assert_eq!(layers[0]["session_id"], SPACE_ID);
    assert_eq!(layers[0]["window_id"], WINDOW_ID);
    assert_eq!(layers[0]["focus"], true);
    assert_eq!(
        layers[0]["bounds"],
        json!({"x": 0.2, "y": 0.2, "w": 0.6, "h": 0.6})
    );
    let command: Vec<&str> = layers[0]["layout"]["block"]["options"]["command"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    for expected in [
        format!("NAMEDROP_TARGET_WORKSPACE={SPACE_ID}"),
        format!("NAMEDROP_TARGET_PANE={PANE_ONE}"),
        format!("NAMEDROP_TARGET_TERMINAL={PANE_ONE}"),
        format!("NAMEDROP_STATE_DIR={}", f.state().display()),
        "--endpoint".to_owned(),
        f.rex.endpoint.clone(),
        "ui".to_owned(),
        "run".to_owned(),
        "name".to_owned(),
    ] {
        assert!(
            command.iter().any(|arg| *arg == expected),
            "missing {expected}: {command:?}"
        );
    }
}

#[test]
fn shell_defaults_terminal_and_rename_retains_type_when_agent_starts() {
    let f = Fixture::new();
    f.activate();
    let out = f.run("build\n\n", false);
    assert!(out.status.success(), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stdout).contains("● terminal"));
    let addresses = f.addresses();
    assert_eq!(addresses[0]["alias"], "build");
    assert_eq!(addresses[0]["pane_type"], "terminal");
    assert_eq!(addresses[0]["pane_id"], PANE_ONE);
    assert!(f.run("logs\n\n", true).status.success());
    assert_eq!(f.addresses()[0]["pane_type"], "terminal");
}

#[test]
fn agent_defaults_agent_and_type_can_be_overridden_independent_of_name() {
    let f = Fixture::new();
    f.activate();
    let out = f.run("review\n\n\n", true);
    assert!(out.status.success(), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stdout).contains("● agent"));
    assert_eq!(f.addresses()[0]["pane_type"], "agent");
    assert!(f.run("review\nterminal\n", false).status.success());
    assert_eq!(f.addresses()[0]["pane_type"], "terminal");
}

#[test]
fn cancelling_either_field_does_not_create_state() {
    // Cancelling the fresh-session activation prompt creates no state at all.
    let f = Fixture::new();
    let out = f.run("\u{1b}", false);
    assert!(out.status.success(), "{out:?}");
    assert!(!f.state().join("namedrop.sqlite3").exists());

    // Cancelling the name or pane-type field saves no pane address.
    for input in ["\u{1b}", "build\n\u{1b}", "build\n"] {
        let f = Fixture::new();
        f.activate();
        let out = f.run(input, false);
        assert!(out.status.success(), "{input:?}: {out:?}");
        assert!(
            f.addresses().as_array().unwrap().is_empty(),
            "{input:?} saved an address"
        );
    }
}

#[test]
fn origin_closed_while_choosing_a_type_saves_nothing() {
    // The pre-prompt check cannot see a pane that closes while the human is
    // still answering, so the popup rechecks its origin before saving.
    let f = Fixture::new();
    f.activate();
    let mut child = f
        .command()
        .args(["ui", "run", "name"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    input.write_all(b"ghost\n").unwrap();
    let mut displayed = Vec::new();
    let mut byte = [0];
    while !displayed
        .windows(b"pane type".len())
        .any(|w| w == b"pane type")
    {
        assert_eq!(child.stdout.as_mut().unwrap().read(&mut byte).unwrap(), 1);
        displayed.push(byte[0]);
    }
    f.drop_pane();
    input.write_all(b"\n").unwrap();
    drop(input);
    let out = child.wait_with_output().unwrap();
    assert!(!out.status.success(), "{out:?}");
    let reported = String::from_utf8_lossy(&out.stderr);
    assert!(
        reported.contains("The invoking pane has closed"),
        "{reported}"
    );
    assert!(f.addresses().as_array().unwrap().is_empty());
}

#[test]
fn replaced_target_is_rejected_without_naming_popup() {
    let f = Fixture::new();
    let out = f
        .command()
        .args(["ui", "run"])
        .env("NAMEDROP_TARGET_TERMINAL", "replaced")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!out.status.success(), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("The invoking pane changed"),
        "{out:?}"
    );
    assert!(!f.state().join("namedrop.sqlite3").exists());
}

#[test]
fn naming_an_agent_opens_the_persona_editor_and_saves_what_is_entered() {
    let f = Fixture::new();
    f.activate();
    // Name, keep the default agent type, edit the persona, save it.
    let out = f.run("reviewer\n\nEReviews pull requests.\n\n", true);
    assert!(out.status.success(), "{out:?}");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("Names › @reviewer › Persona"), "{text}");
    assert!(text.contains("Reviews pull requests."), "{text}");
    assert!(text.contains("↵ save"), "{text}");
    assert!(text.contains("e edit"), "{text}");
    assert!(text.contains("g generic"), "{text}");
    assert_eq!(f.persona(), "Reviews pull requests.");
    assert_eq!(f.addresses()[0]["pane_type"], "agent");
}

#[test]
fn a_named_terminal_is_never_asked_for_a_persona() {
    let f = Fixture::new();
    f.activate();
    let out = f.run("build\nterminal\n", true);
    assert!(out.status.success(), "{out:?}");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(!text.contains("› Persona"), "{text}");
    assert_eq!(f.addresses()[0]["pane_type"], "terminal");
    assert_eq!(f.persona(), Value::Null);
    // The manager offers no persona editor for it either.
    let out = f.manage("\n\u{1b}\u{1b}");
    assert!(out.status.success(), "{out:?}");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(!text.contains("p Edit persona"), "{text}");
    assert!(text.contains("Runs shell commands."), "{text}");
}

#[test]
fn custom_text_generic_and_cancellation_each_leave_the_state_they_promise() {
    let f = Fixture::new();
    f.activate();
    let out = f.run("reviewer\n\nEHunts flaky tests.\n\n", true);
    assert!(out.status.success(), "{out:?}");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("Hunts flaky tests."), "{text}");
    assert!(text.contains("↵ done"), "{text}");
    assert_eq!(f.persona(), "Hunts flaky tests.");

    // Cancelling the editor leaves the saved persona exactly as it was.
    let out = f.manage("\np\u{1b}\u{1b}\u{1b}");
    assert!(out.status.success(), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("The saved persona is unchanged"),
        "{out:?}"
    );
    assert_eq!(f.persona(), "Hunts flaky tests.");

    // Generic is a choice the user makes, and it clears what was saved.
    let out = f.manage("\npG\u{1b}\u{1b}");
    assert!(out.status.success(), "{out:?}");
    assert_eq!(f.persona(), Value::Null);
    // Generic is spelled out rather than shown as an empty field.
    let out = f.manage("\u{1b}");
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("Generic. No specialization"),
        "{out:?}"
    );
}

#[test]
fn naming_an_existing_agent_shows_and_preserves_its_saved_persona() {
    let f = Fixture::new();
    f.activate();
    assert!(
        f.run("reviewer\n\nEHunts flaky tests.\n\n", true)
            .status
            .success()
    );
    let original = f.addresses()[0]["id"].clone();
    let out = f.manage("nchecks\n\n\n\u{1b}");
    assert!(out.status.success(), "{out:?}");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(!text.contains("Generic. No specialization"), "{text}");
    assert!(text.contains("│ Hunts flaky tests."), "{text}");
    assert_eq!(f.persona(), "Hunts flaky tests.");
    assert_eq!(f.addresses()[0]["id"], original);
    assert_eq!(f.addresses()[0]["alias"], "checks");
}

#[test]
fn renaming_an_agent_keeps_its_persona_until_a_replacement_is_saved() {
    let f = Fixture::new();
    f.activate();
    assert!(f.run("reviewer\n\nEFinds bugs.\n\n", true).status.success());
    assert_eq!(f.persona(), "Finds bugs.");
    let original = f.addresses()[0]["id"].clone();

    // Rename, then leave the persona editor without saving a replacement.
    let out = f.manage("\nrchecks\n\u{1b}\u{1b}");
    assert!(out.status.success(), "{out:?}");
    assert_eq!(f.addresses()[0]["alias"], "checks");
    assert_eq!(f.addresses()[0]["id"], original);
    assert_eq!(f.persona(), "Finds bugs.", "a rename replaced a persona");

    // Renaming again and editing extends the saved text and commits it.
    let out = f.manage("\nrreviews\nE Reviews PRs.\n\n\u{1b}");
    assert!(out.status.success(), "{out:?}");
    assert_eq!(f.addresses()[0]["alias"], "reviews");
    assert_eq!(f.persona(), "Finds bugs. Reviews PRs.");
}

#[test]
fn the_origin_is_rechecked_after_the_persona_step() {
    let f = Fixture::new();
    f.activate();
    f.set_agent(true);
    let mut child = f
        .command()
        .args(["ui", "run", "name"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    input.write_all(b"ghost\n\n").unwrap();
    let marker = "Names › @ghost › Persona".as_bytes();
    let mut displayed = Vec::new();
    let mut byte = [0];
    while !displayed.windows(marker.len()).any(|w| w == marker) {
        assert_eq!(child.stdout.as_mut().unwrap().read(&mut byte).unwrap(), 1);
        displayed.push(byte[0]);
    }
    f.drop_pane();
    input.write_all(b"EReviews code.\n\n").unwrap();
    drop(input);
    let out = child.wait_with_output().unwrap();
    assert!(!out.status.success(), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("The invoking pane has closed"),
        "{out:?}"
    );
    assert!(f.addresses().as_array().unwrap().is_empty());
}

#[test]
fn cancelling_the_persona_step_names_nothing_and_generic_still_names() {
    // Naming promises Esc saves nothing, and the persona step is part of it.
    for input in [
        "reviewer\n\n\u{1b}",
        "reviewer\n\n",
        "reviewer\n\nEdraft\n\u{1b}\u{1b}",
    ] {
        let f = Fixture::new();
        f.activate();
        let out = f.run(input, true);
        assert!(out.status.success(), "{input:?}: {out:?}");
        assert!(
            String::from_utf8_lossy(&out.stdout).contains("Names › @reviewer › Persona"),
            "{input:?}: {out:?}"
        );
        assert!(
            f.addresses().as_array().unwrap().is_empty(),
            "{input:?} named the pane anyway"
        );
    }
    // Generic is a decision, not a cancellation: the pane is named, Generic.
    let f = Fixture::new();
    f.activate();
    let out = f.run("reviewer\n\nG", true);
    assert!(out.status.success(), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("Named @reviewer as agent."),
        "{out:?}"
    );
    assert_eq!(f.persona(), Value::Null);
    // So is an explicit Save of the empty field it opened with.
    let f = Fixture::new();
    f.activate();
    assert!(f.run("keeper\n\n\n", true).status.success());
    assert_eq!(f.addresses()[0]["alias"], "keeper");
    assert_eq!(f.persona(), Value::Null);
}

#[test]
fn the_persona_limit_counts_characters_and_never_splits_one() {
    let f = Fixture::new();
    f.activate();
    // 999 ASCII characters then a two-byte one: the limit must be reached by
    // the character, not by the first of its bytes.
    let full = format!("{}é", "x".repeat(999));
    assert_eq!(full.chars().count(), 1_000);
    assert_eq!(full.len(), 1_001, "the last character must be multi-byte");
    let out = f.run(&format!("reviewer\n\nE{full}\n\n"), true);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(f.persona(), Value::String(full.clone()));

    // One ASCII character more is refused, and refusing it leaves the saved
    // text whole rather than half a character short or half a character long.
    let out = f.manage("\npEz\n\n\u{1b}");
    assert!(out.status.success(), "{out:?}");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.contains("A persona is at most 1000 characters."),
        "{text}"
    );
    assert!(text.contains("The persona is unchanged."), "{text}");
    assert_eq!(f.persona(), Value::String(full.clone()));

    // An over-limit multi-byte character is refused whole. Taking its
    // continuation byte alone would leave the draft invalid, which Save would
    // then have to refuse, losing text the user never changed.
    let out = f.manage("\npEé\n\n\u{1b}");
    assert!(out.status.success(), "{out:?}");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.contains("A persona is at most 1000 characters."),
        "{text}"
    );
    assert!(
        !text.contains("not valid UTF-8"),
        "a refused character corrupted the draft: {text}"
    );
    assert!(text.contains("The persona is unchanged."), "{text}");
    assert_eq!(f.persona(), Value::String(full));

    // The field is still usable afterwards: backspace removes whole
    // characters, and a multi-byte character can be typed once there is room.
    let out = f.manage("\npE\u{7f}\u{7f}aé\n\n\u{1b}");
    assert!(out.status.success(), "{out:?}");
    let expected = format!("{}aé", "x".repeat(998));
    assert_eq!(expected.chars().count(), 1_000);
    assert_eq!(f.persona(), Value::String(expected));
}

#[test]
fn an_inert_persona_on_a_retyped_terminal_is_hidden_but_preserved() {
    let f = Fixture::new();
    f.activate();
    assert!(
        f.run("reviewer\n\nEFinds regressions.\n\n", true)
            .status
            .success()
    );
    assert_eq!(f.persona(), "Finds regressions.");
    // Only explicit user direction changes a persona, so retyping the name as
    // a terminal leaves it stored and inert rather than clearing it.
    assert!(f.run("reviewer\nterminal\n", false).status.success());
    assert_eq!(f.addresses()[0]["pane_type"], "terminal");
    assert_eq!(
        f.persona(),
        "Finds regressions.",
        "retyping rewrote the saved persona"
    );

    let out = f.manage("\n\u{1b}\u{1b}");
    assert!(out.status.success(), "{out:?}");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        !text.contains("Finds regressions."),
        "an inert persona was displayed: {text}"
    );
    assert!(text.contains("Runs shell commands."), "{text}");
    assert!(!text.contains("p Edit persona"), "{text}");
}

#[test]
fn management_single_keys_and_escape_work_in_a_real_terminal() {
    let f = Fixture::new();
    f.activate();
    assert!(f.run("temporary\n\n", false).status.success());
    assert!(f.manage("\nxy\n").status.success());
    let command = f.command();
    let out = crate::binary::command("/usr/bin/python3")
        .envs(command.get_envs().filter_map(|(key, value)| value.map(|v| (key, v))))
        // Colour splits a hint into runs; this test reads words, not colour.
        .env("NO_COLOR", "1")
        .args(["-c", r"
import os, pty, select, subprocess, sys, termios, time
master, slave = pty.openpty()
saved = termios.tcgetattr(slave)
child = subprocess.Popen([sys.argv[1], 'ui', 'run', 'manage'], stdin=slave, stdout=slave, stderr=slave)
transcript = bytearray()
def expect(text):
    received = bytearray()
    deadline = time.monotonic() + 5
    while text.encode() not in received:
        assert time.monotonic() < deadline, (text, bytes(transcript))
        if select.select([master], [], [], 0.1)[0]:
            chunk = os.read(master, 65536)
            assert chunk, bytes(transcript)
            received.extend(chunk)
            transcript.extend(chunk)
    return received
try:
    empty = expect('esc close')
    assert b'No named panes yet. Press N' in empty
    assert b'Select a name' not in empty
    os.write(master, b'R')
    expect('esc close')
    os.write(master, b'N')
    expect('mention name')
    os.write(master, b'first\n')
    expect('pane type')
    os.write(master, b'\n')
    expect('↵ manage')
    # Send one complete key: a sleep between bytes can exceed the Esc timeout
    # on a busy runner, turning the simulated arrow into a standalone Esc.
    os.write(master, b'\x1b[A')
    expect('↵ manage')
    os.write(master, b'\r')
    expect('esc back')
    os.write(master, b'R')
    expect('new name')
    os.write(master, b'updated\n')
    expect('↵ manage')
    os.write(master, b'\r')
    expect('esc back')
    os.write(master, b'\x1b')
    expect('↵ manage')
    os.write(master, b'\x1b')
    assert child.wait(timeout=3) == 0, bytes(transcript)
    restored = termios.tcgetattr(slave)
    # macOS may set the transient retype-pending flag after stty restores input.
    saved[3] &= ~termios.PENDIN
    restored[3] &= ~termios.PENDIN
    assert restored == saved, ('terminal settings were not restored', saved, restored)
finally:
    if child.poll() is None:
        child.kill()
        child.wait()
    os.close(master)
    os.close(slave)
"])
        .arg(crate::binary::namedrop_path())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(f.addresses()[0]["alias"], "updated");
}

/// The page numbers the popup drew, in the order it drew them.
fn drawn_pages(text: &str) -> Vec<usize> {
    text.lines()
        .filter(|line| line.contains("←→ page"))
        .filter_map(|line| line.rsplit_once(" / "))
        .filter_map(|(left, _)| left.split_whitespace().next_back())
        .map(|page| page.parse().unwrap())
        .collect()
}

#[test]
fn a_blank_name_cancels_without_saving() {
    let fixture = Fixture::new();
    fixture.activate();
    // The second Enter would accept the detected type if the blank name
    // had moved on to the type list.
    let out = fixture.run("   \n\n", true);
    assert!(out.status.success(), "{out:?}");
    assert!(fixture.addresses().as_array().unwrap().is_empty());
}

#[test]
fn pane_type_arrows_and_repeated_shortcuts_select_the_latest_choice() {
    for input in ["arrow\n\u{1b}[B\n", "shortcut\nat\n", "word\nterminal\n"] {
        let fixture = Fixture::new();
        fixture.activate();
        let out = fixture.run(input, true);
        assert!(out.status.success(), "{out:?}");
        assert_eq!(fixture.addresses()[0]["pane_type"], "terminal", "{input:?}");
        assert!(
            !String::from_utf8_lossy(&out.stdout).contains("› Persona"),
            "terminal choice requested a persona: {input:?}"
        );
    }
    let fixture = Fixture::new();
    fixture.activate();
    let out = fixture.run("cancel\n\u{1b}[B\u{1b}", true);
    assert!(out.status.success(), "{out:?}");
    assert!(fixture.addresses().as_array().unwrap().is_empty());
}

#[test]
fn rejected_pane_type_cannot_be_saved_by_a_following_bare_enter() {
    for answer in ["bash", "tmux"] {
        let f = Fixture::new();
        f.activate();
        let out = f.run(&format!("build\n{answer}\n\n\u{1b}"), false);
        assert!(out.status.success(), "{out:?}");
        assert!(
            f.addresses().as_array().unwrap().is_empty(),
            "{answer} saved a type"
        );
        let shown = String::from_utf8_lossy(&out.stdout);
        assert!(
            shown.matches("Choose terminal (t) or agent (a).").count() >= 2,
            "bare Enter accepted a rejected {answer}: {shown}"
        );
    }
}

#[test]
fn backspace_from_empty_type_answer_returns_to_name() {
    let f = Fixture::new();
    f.activate();
    let out = f.run("build\n\u{7f}-logs\nterminal\n", false);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(f.addresses()[0]["alias"], "build-logs");
    assert_eq!(f.addresses()[0]["pane_type"], "terminal");
}

#[test]
fn pane_type_steps_and_words_match_the_saved_type_in_a_real_terminal() {
    for answer in ["t", "terminal"] {
        let f = Fixture::new();
        f.activate();
        f.set_agent(true);
        let command = f.command();
        let out = crate::binary::command("/usr/bin/python3")
            .envs(command.get_envs().filter_map(|(key, value)| value.map(|v| (key, v))))
            .env("NO_COLOR", "1")
            .args(["-c", r"
import os, pty, select, subprocess, sys, time
master, slave = pty.openpty()
child = subprocess.Popen([sys.argv[1], 'ui', 'run', 'name'], stdin=slave, stdout=slave, stderr=slave)
transcript = bytearray()
def expect(text):
    received = bytearray()
    deadline = time.monotonic() + 5
    while text.encode() not in received:
        assert time.monotonic() < deadline, (text, bytes(transcript))
        if select.select([master], [], [], 0.1)[0]:
            chunk = os.read(master, 65536)
            assert chunk, bytes(transcript)
            received.extend(chunk)
            transcript.extend(chunk)
    return received.decode()
try:
    first = expect('esc cancel')
    assert '↵ next' in first, first
    for letter in 'build':
        os.write(master, letter.encode())
        named = expect('esc cancel')
    assert '@build▌' in named, named
    os.write(master, b'\n')
    choosing = expect('esc cancel')
    assert '↵ save' in choosing and '↑↓ choose' in choosing, choosing
    assert '@build▌' not in choosing, choosing
    for letter in sys.argv[2]:
        os.write(master, letter.encode())
        chosen = expect('esc cancel')
    assert '❯ ● terminal' in chosen, chosen
    assert '❯ ● agent' not in chosen, chosen
    os.write(master, b'\n')
    assert child.wait(timeout=5) == 0, bytes(transcript)
finally:
    if child.poll() is None:
        child.kill()
        child.wait()
    os.close(master)
    os.close(slave)
"])
            .arg(crate::binary::namedrop_path())
            .arg(answer)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(f.addresses()[0]["alias"], "build");
        assert_eq!(f.addresses()[0]["pane_type"], "terminal");
    }
}
