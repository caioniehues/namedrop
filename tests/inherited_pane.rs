#![cfg(feature = "test-support")]

#[path = "support/binary.rs"]
mod binary;

#[path = "support/cleanup.rs"]
mod cleanup;

use namedrop::{
    locator::Name,
    mux::{PaneProcess, fake::FakeMux},
    verify_inherited_pane,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    os::unix::net::{UnixListener, UnixStream},
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    thread,
    time::Duration,
};

const SPACE_ID: &str = "session:w1";
const PANE_ONE: &str = "block:11111111-1111-1111-1111-111111111111";
const PANE_TWO: &str = "block:22222222-2222-2222-2222-222222222222";

/// A live process that is certainly not an ancestor of this one.
fn unrelated_process() -> std::process::Child {
    Command::new("sleep")
        .arg("30")
        .spawn()
        .expect("spawn unrelated sleep process")
}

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

/// Minimal in-process Rex control server over a Unix socket. Running inside the
/// test process makes its peer pid (`SO_PEERCRED` / `LOCAL_PEERPID`) an
/// ancestor of every child binary spawned by the test.
struct ScriptedRex {
    socket: PathBuf,
    endpoint: String,
    shell_pid: Arc<AtomicU32>,
    calls: Arc<Mutex<Vec<String>>>,
    shutdown: Arc<AtomicBool>,
    server: Option<thread::JoinHandle<()>>,
    _bridge_lock: File,
}

impl ScriptedRex {
    fn start(root: &Path, state: &Path) -> Self {
        let socket = root.join("rex.sock");
        let endpoint = format!("rex:{}", socket.display());
        let bridge_lock = hold_bridge_lock(state, &endpoint);
        let listener = UnixListener::bind(&socket).expect("bind scripted Rex socket");
        let shell_pid = Arc::new(AtomicU32::new(std::process::id()));
        let calls = Arc::new(Mutex::new(Vec::new()));
        let shutdown = Arc::new(AtomicBool::new(false));

        let server_socket = socket.clone();
        let server_shell = Arc::clone(&shell_pid);
        let server_calls = Arc::clone(&calls);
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
                let sock = server_socket.clone();
                let shell = Arc::clone(&server_shell);
                let calls = Arc::clone(&server_calls);
                handlers.push(thread::spawn(move || {
                    let _ = serve_connection(stream, &sock, &shell, &calls);
                }));
            }
            for handler in handlers {
                let _ = handler.join();
            }
        });

        Self {
            socket,
            endpoint,
            shell_pid,
            calls,
            shutdown,
            server: Some(server),
            _bridge_lock: bridge_lock,
        }
    }
}

impl Drop for ScriptedRex {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        let _ = UnixStream::connect(&self.socket);
        if let Some(handle) = self.server.take() {
            let _ = handle.join();
        }
    }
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

fn serve_connection(
    mut stream: UnixStream,
    socket: &Path,
    shell_pid: &AtomicU32,
    calls: &Mutex<Vec<String>>,
) -> io::Result<()> {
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
        calls.lock().expect("calls lock").push(method.clone());
        let payload = answer_request(&method, &request["payload"], socket, shell_pid);
        send_ws_json(
            &mut stream,
            &json!({"type": "response", "id": id, "seq": seq, "payload": payload}),
        )?;
        seq += 1;
    }
    Ok(())
}

fn answer_request(method: &str, payload: &Value, socket: &Path, shell_pid: &AtomicU32) -> Value {
    let pid = shell_pid.load(Ordering::SeqCst);
    match method {
        "server.status" => json!({
            "pid": std::process::id(),
            "host_id": "test-host",
            "listeners": [{
                "primary": true,
                "transport": "unix",
                "addresses": [socket.display().to_string()]
            }]
        }),
        "session.list" => json!({
            "sessions": [{"session_id": SPACE_ID, "label": "Main"}]
        }),
        "session.attach" => json!({
            "view": {
                "windows": [{
                    "window_id": "window:1",
                    "layers": [{
                        "blocks": [
                            {"block_id": PANE_ONE, "host_id": "test-host"},
                            {"block_id": PANE_TWO, "host_id": "test-host"}
                        ]
                    }]
                }]
            }
        }),
        "session.list_blocks" => json!({
            "blocks": [
                {
                    "block_id": PANE_ONE,
                    "label": "",
                    "creator_name": "com.superlogical.terminal",
                    "host_id": "test-host",
                    "window_id": "window:1"
                },
                {
                    "block_id": PANE_TWO,
                    "label": "",
                    "creator_name": "com.superlogical.terminal",
                    "host_id": "test-host",
                    "window_id": "window:1"
                }
            ]
        }),
        "target.resolve" => {
            let query = payload["queries"][0].as_str().unwrap_or_default();
            json!({
                "results": [{
                    "query": query,
                    "status": "resolved",
                    "target": {"session_id": SPACE_ID, "label": "Main"}
                }]
            })
        }
        "com.superlogical.terminal.process" => json!({
            "child": {"pid": pid, "name": "zsh", "path": "/bin/zsh"},
            "foreground": {"pid": pid, "name": "zsh", "path": "/bin/zsh", "cwd": "/repo"},
            "ancestors": []
        }),
        "com.superlogical.terminal.program_status" => json!({"records": []}),
        "session.set_block_label"
        | "session.set_window_label"
        | "server.config_reload"
        | "client.keymap"
        | "client.action" => json!({}),
        other => panic!("unexpected Rex call: {other} ({payload})"),
    }
}

/// The binary with an in-process scripted Rex server and an isolated home.
/// `rex` drops before `root` so the server stops before cleanup removes the dir.
struct Fixture {
    rex: ScriptedRex,
    root: PathBuf,
}

impl Fixture {
    fn new(label: &str) -> Self {
        let root = std::env::temp_dir().join(format!(
            "namedrop-inherited-pane-{}-{label}",
            std::process::id()
        ));
        fs::create_dir_all(root.join("home")).expect("create fixture home");
        let root = fs::canonicalize(root).expect("canonicalize fixture root");
        let state = root.join("state");
        fs::create_dir_all(&state).expect("create fixture state");
        let rex = ScriptedRex::start(&root, &state);
        Self { rex, root }
    }

    /// The test process is the parent of every binary it runs, so its pid is
    /// an ancestor of all of them.
    fn shell_is_an_ancestor(&self) {
        self.rex
            .shell_pid
            .store(std::process::id(), Ordering::SeqCst);
    }

    fn shell_is(&self, pid: u32) {
        self.rex.shell_pid.store(pid, Ordering::SeqCst);
    }

    fn namedrop(&self, args: &[&str]) -> std::process::Output {
        self.namedrop_command(args)
            .output()
            .expect("run namedrop binary")
    }

    fn namedrop_command(&self, args: &[&str]) -> Command {
        let mut command = crate::binary::namedrop();
        self.host(&mut command)
            .env_remove("NAMEDROP_STATE_DIR")
            .env("PATH", "/usr/bin:/bin")
            .arg("--plugin-state")
            .arg(self.root.join("state"))
            .args(args);
        command
    }

    fn host<'a>(&self, command: &'a mut Command) -> &'a mut Command {
        command
            .env("HOME", self.root.join("home"))
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("ZDOTDIR")
            .env_remove("PI_SESSION_ID")
            .env_remove("ANTIGRAVITY_CONVERSATION_ID")
            .env_remove("NAMEDROP_ENDPOINT")
            .env_remove("NAMEDROP_SPACE_ID")
            .env_remove("NAMEDROP_PANE_ID")
            .env("SHELL", "/bin/zsh")
            .env(
                "REX_SERVER",
                format!("unix://{}", self.rex.socket.display()),
            )
            .env("REX_BLOCK", PANE_ONE)
    }

    fn activate(&self) {
        self.shell_is_an_ancestor();
        let output = self.namedrop(&["activate", "--input-json", "{\"confirmed\":true}"]);
        assert!(output.status.success(), "{output:?}");
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        // Stop the scripted server before removing the directory it holds.
        self.rex.shutdown.store(true, Ordering::SeqCst);
        let _ = UnixStream::connect(&self.rex.socket);
        if let Some(handle) = self.rex.server.take() {
            let _ = handle.join();
        }
        cleanup::remove_fixture(&self.root).expect("clean up fixture");
    }
}

fn text(output: &std::process::Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn fake_mux_with_shell(shell_pid: u32) -> FakeMux {
    FakeMux::world()
        .endpoint("rex:/tmp/inherited-pane-fake.sock")
        .space(SPACE_ID)
        .pane(PANE_ONE)
        .terminal("t1")
        .tab("window:1")
        .agy()
        .session("session-p1")
        .idle()
        .process(PaneProcess {
            shell_pid: Some(shell_pid),
            foreground_group: Some(42),
            foreground_pids: Vec::new(),
            tty: None,
        })
        .pane(PANE_TWO)
        .terminal("t2")
        .tab("window:1")
        .pi()
        .session("session-p2")
        .idle()
        .build()
}

#[test]
fn the_binary_refuses_an_inherited_pane_it_does_not_run_inside() {
    let f = Fixture::new("refused");
    f.activate();
    let mut other = unrelated_process();
    f.shell_is(other.id());
    let output = f.namedrop(&["address", "list"]);
    other.kill().unwrap();
    other.wait().unwrap();
    assert!(!output.status.success(), "{output:?}");
    let text = text(&output);
    assert!(text.contains(&format!("REX_BLOCK={PANE_ONE}")), "{text}");
    assert!(text.contains("does not run this process"), "{text}");
    assert!(
        !text.contains("\"addresses\""),
        "no roster for a pane this process is not in: {text}"
    );
}

#[test]
fn the_binary_accepts_an_inherited_pane_it_runs_inside() {
    let f = Fixture::new("accepted");
    f.activate();
    let output = f.namedrop(&["address", "list"]);
    assert!(output.status.success(), "{output:?}");
    let listed: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(listed["status"], "ok", "{listed}");
}

#[test]
fn an_explicit_pane_is_the_callers_assertion_and_is_not_checked() {
    let f = Fixture::new("explicit");
    f.activate();
    let mut other = unrelated_process();
    f.shell_is(other.id());
    let output = f.namedrop(&[
        "--endpoint",
        &f.rex.endpoint,
        "--space",
        SPACE_ID,
        "--pane",
        PANE_ONE,
        "address",
        "list",
    ]);
    other.kill().unwrap();
    other.wait().unwrap();
    assert!(output.status.success(), "{output:?}");
    let listed: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(listed["status"], "ok", "{listed}");
}

#[test]
fn the_binary_refuses_an_inherited_rex_block_when_reparented_to_init() {
    // A double fork (a backgrounded subshell whose parent exits) reparents the
    // command to init, so neither the Rex server nor the block's child is an
    // ancestor of it.
    let f = Fixture::new("orphan");
    f.activate();
    let out = f.root.join("orphan.out");
    let command = f.namedrop_command(&["address", "list"]);
    let mut detached = crate::binary::command("sh");
    detached
        .arg("-c")
        .arg(r#"( "$0" "$@" > "$OUT" 2>&1 & )"#)
        .arg(command.get_program())
        .args(command.get_args())
        .env("OUT", &out);
    for (key, value) in command.get_envs() {
        match value {
            Some(value) => detached.env(key, value),
            None => detached.env_remove(key),
        };
    }
    assert!(detached.status().unwrap().success());
    let mut waited = 0;
    while fs::read_to_string(&out).unwrap_or_default().is_empty() && waited < 100 {
        thread::sleep(Duration::from_millis(50));
        waited += 1;
    }
    let printed = fs::read_to_string(&out).unwrap_or_default();
    assert!(
        printed.contains(&format!("REX_BLOCK={PANE_ONE}")),
        "{printed}"
    );
    assert!(printed.contains("not an ancestor"), "{printed}");
    assert!(!printed.contains("\"addresses\""), "{printed}");
}

#[test]
fn the_mailbox_wake_hook_drains_the_space_after_its_hook_shell_has_exited() {
    // The prompt hook backgrounds the mailbox wake and exits, so the wake runs
    // outside the pane's process tree under neutral endpoint + space names and
    // reconciles the whole space without claiming a pane.
    let f = Fixture::new("wake");
    f.activate();
    let mut other = unrelated_process();
    f.shell_is(other.id());
    f.rex.calls.lock().unwrap().clear();
    let mut command = crate::binary::namedrop();
    f.host(&mut command)
        .env_remove("NAMEDROP_STATE_DIR")
        .env_remove("REX_BLOCK")
        .env_remove("REX_SERVER")
        .env("NAMEDROP_ENDPOINT", &f.rex.endpoint)
        .env("NAMEDROP_SPACE_ID", SPACE_ID)
        .env("PATH", "/usr/bin:/bin")
        .arg("hook")
        .arg("mailbox-wake")
        .arg("--state-directory")
        .arg(f.root.join("state"))
        .stdin(std::process::Stdio::null());
    let mut hook = command.spawn().unwrap();
    let mut waited = 0;
    while hook.try_wait().unwrap().is_none() && waited < 200 {
        thread::sleep(Duration::from_millis(50));
        waited += 1;
    }
    if waited == 200 {
        hook.kill().unwrap();
    }
    let status = hook.wait().unwrap();
    other.kill().unwrap();
    other.wait().unwrap();
    assert!(status.success(), "mailbox wake failed: {status}");
    for scope in fs::read_dir(f.root.join("state/agent-status-reconciliation")).unwrap() {
        for entry in fs::read_dir(scope.unwrap().path()).unwrap() {
            let entry = entry.unwrap();
            assert!(
                !entry.file_name().to_string_lossy().starts_with("pending-"),
                "mailbox wake left a pending reconciliation: {}",
                entry.path().display()
            );
        }
    }
    let calls = f.rex.calls.lock().unwrap().clone();
    assert!(
        calls.iter().any(|call| call == "session.list_blocks"),
        "the wake never asked Rex for the space's blocks, so nothing was drained; Rex calls: {calls:?}"
    );
}

#[test]
fn an_inherited_pane_is_accepted_when_the_agent_session_runs_in_it() {
    let mut other = unrelated_process();
    let mux = fake_mux_with_shell(other.id());
    let result = verify_inherited_pane(&mux, Name::Neutral, PANE_ONE, &["session-p1"]);
    other.kill().unwrap();
    other.wait().unwrap();
    assert_eq!(result, Ok(()));
}

#[test]
fn an_agent_session_running_in_another_pane_does_not_vouch_for_the_inherited_pane() {
    let mut other = unrelated_process();
    let mux = fake_mux_with_shell(other.id());
    let error = verify_inherited_pane(&mux, Name::Neutral, PANE_ONE, &["session-p2"]).unwrap_err();
    other.kill().unwrap();
    other.wait().unwrap();
    assert!(
        error.contains(&format!("NAMEDROP_PANE_ID={PANE_ONE}")),
        "{error}"
    );
    assert!(error.contains("--pane"), "{error}");
    assert!(error.contains("None of the 1"), "{error}");
}

#[test]
fn a_stale_pi_session_does_not_hide_the_agy_session_that_runs_in_the_pane() {
    let mut other = unrelated_process();
    let mux = fake_mux_with_shell(other.id());
    let result = verify_inherited_pane(
        &mux,
        Name::Neutral,
        PANE_ONE,
        &["session-from-an-outer-pi", "session-p1"],
    );
    other.kill().unwrap();
    other.wait().unwrap();
    assert_eq!(result, Ok(()));
}

#[test]
fn an_empty_session_variable_is_not_counted_as_a_session() {
    let mut other = unrelated_process();
    let mux = fake_mux_with_shell(other.id());
    let sessions: Vec<&str> = [""]
        .into_iter()
        .filter(|session| !session.is_empty())
        .collect();
    let error = verify_inherited_pane(&mux, Name::Neutral, PANE_ONE, &sessions).unwrap_err();
    other.kill().unwrap();
    other.wait().unwrap();
    assert!(
        error.contains(&format!("NAMEDROP_PANE_ID={PANE_ONE}")),
        "{error}"
    );
    assert!(error.contains("--pane"), "{error}");
    assert!(!error.contains("None of the 1"), "{error}");
}
