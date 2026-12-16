#[path = "support/binary.rs"]
mod binary;

#[path = "support/cleanup.rs"]
mod cleanup;

use namedrop::{
    ActorKind, AgentRuntime, AgentSessionId, Clock, DeliveryAttemptId, DeliveryId, DeliveryState,
    LeaseDraft, MessageDraft, MessageId, MessageRecipientDraft, MutationAttribution,
    PaneAddressDraft, PaneAddressId, PaneBindingId, PaneRoleId, StateNamespace, StateStore,
    SystemClock, ThreadId, final_reply::HostTurn, install_integration_package,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{Read, Write},
    os::{
        fd::AsRawFd,
        unix::{
            fs::OpenOptionsExt,
            net::{UnixListener, UnixStream},
            process::CommandExt,
        },
    },
    path::PathBuf,
    process::{Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
    time::Duration,
};

static NEXT: AtomicU64 = AtomicU64::new(0);
struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "namedrop stop {}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(root.join("home")).unwrap();
        fs::create_dir_all(root.join("config")).unwrap();
        Self(root)
    }

    fn command(&self, program: impl AsRef<std::ffi::OsStr>) -> Command {
        let mut command = crate::binary::command(program);
        command
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", self.0.join("home"))
            .env("XDG_CONFIG_HOME", self.0.join("config"));
        command
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        cleanup::remove_fixture(&self.0).unwrap();
    }
}

/// A claim as the prompt hook arms it, for a Stop of `turn` to settle.
fn arm_claim(fixture: &Fixture, turn: &HostTurn) {
    let endpoint = fixture.endpoint();
    let key = serde_json::to_vec(&(&endpoint, "session")).unwrap();
    let session: String = Sha256::digest(key)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let directory = fixture.state().join("final-reply").join(session);
    fs::create_dir_all(&directory).unwrap();
    let claim = json!([{
        "attempt_id": "first",
        "namespace": fixture.namespace(),
        "location": {"state": fixture.state(), "socket": endpoint,
                     "workspace": "workspace", "pane": "pane"},
        "turn": turn.as_str(),
        "plan": {"no_reply": "answers_own"},
        "state": "open",
        "armed_at_ms": SystemClock.now_unix_ms(),
        "updated_at_ms": SystemClock.now_unix_ms(),
    }]);
    fs::write(directory.join("claims.json"), claim.to_string()).unwrap();
}

/// Holds the rex-bridge lock for `fixture`'s endpoint so only the hook/worker
/// under test connects to its scripted Rex socket.
fn lock_bridge(fixture: &Fixture) -> fs::File {
    let dir = fixture.state().join("rex-bridge");
    fs::create_dir_all(&dir).unwrap();
    let lock = fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .mode(0o600)
        .open(dir.join(format!(
            "{}.lock",
            namedrop::lower_hex(&Sha256::digest(fixture.endpoint().as_bytes()))
        )))
        .unwrap();
    lock.try_lock().unwrap();
    lock
}

struct StallingRex {
    socket: PathBuf,
    done: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl StallingRex {
    fn start(root: &std::path::Path) -> Self {
        let socket = root.join("rex.sock");
        let _ = fs::remove_file(&socket);
        let listener = UnixListener::bind(&socket).unwrap();
        let done = Arc::new(AtomicBool::new(false));
        let stop = Arc::clone(&done);
        let dir = root.to_path_buf();
        let handle = thread::spawn(move || {
            while !stop.load(Ordering::SeqCst) {
                let Ok((_stream, _)) = listener.accept() else {
                    break;
                };
                if stop.load(Ordering::SeqCst) {
                    break;
                }
                let _ = fs::write(dir.join("ready"), "");
                for _ in 0..200 {
                    if dir.join("release").exists() || stop.load(Ordering::SeqCst) {
                        break;
                    }
                    thread::sleep(Duration::from_millis(10));
                }
                let _ = fs::write(dir.join("finished"), "");
                // Drop `_stream` to close the connection without answering.
            }
        });
        Self {
            socket,
            done,
            handle: Some(handle),
        }
    }
}

impl Drop for StallingRex {
    fn drop(&mut self) {
        self.done.store(true, Ordering::SeqCst);
        let _ = UnixStream::connect(&self.socket);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

#[test]
fn both_installed_stop_hooks_return_before_the_worker_settles_a_claim() {
    // Pi installs `scripts/stop`, which delegates to `namedrop hook stop` and
    // returns before the detached stop-worker finishes talking to Rex.
    {
        let fixture = Fixture::new();
        fixture.initialize_relay();
        let _bridge = lock_bridge(&fixture);
        let _rex = StallingRex::start(&fixture.0);
        let installed = install_integration_package(
            &fixture.0.join("home"),
            AgentRuntime::Pi,
            std::path::Path::new(crate::binary::namedrop_path()),
            &fixture.state(),
        )
        .unwrap();
        let package = PathBuf::from(installed["path"].as_str().unwrap());
        let stop = package.join("scripts/stop");
        assert!(stop.is_file());
        let launch = format!("'{}'", stop.to_str().unwrap().replace('\'', "'\\''"));
        let turn = HostTurn::from_ids(None, Some("first-turn")).unwrap();
        arm_claim(&fixture, &turn);
        let payload = json!({
            "hook_event_name": "Stop",
            "session_id": "session",
            "turn_id": "first-turn",
            "last_assistant_message": "Thanks, noted."
        });
        let mut child = fixture
            .command("/bin/sh")
            .env("NAMEDROP_ENDPOINT", fixture.endpoint())
            .args(["-c", &launch])
            .current_dir(&fixture.0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(payload.to_string().as_bytes())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout, [] as [u8; 0]);
        assert_eq!(output.stderr, [] as [u8; 0]);
        assert!(!fixture.0.join("finished").exists(), "Stop waited for Rex");
        for _ in 0..200 {
            if fixture.0.join("ready").exists() {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(fixture.0.join("ready").exists(), "the worker never settled");
        fs::write(fixture.0.join("release"), "").unwrap();
        for _ in 0..200 {
            if fixture.0.join("finished").exists() {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(fixture.0.join("finished").exists());
    }

    // Agy installs `hooks.json` with `hook agy stop` bounded by
    // `NAMEDROP_REX_TIMEOUT_MS=250`, failing open to `{}` rather than stalling.
    {
        let fixture = Fixture::new();
        fixture.initialize_relay();
        let _bridge = lock_bridge(&fixture);
        let _rex = StallingRex::start(&fixture.0);
        let installed = install_integration_package(
            &fixture.0.join("home"),
            AgentRuntime::Agy,
            std::path::Path::new(crate::binary::namedrop_path()),
            &fixture.state(),
        )
        .unwrap();
        let package = PathBuf::from(installed["path"].as_str().unwrap());
        let manifest: Value =
            serde_json::from_slice(&fs::read(package.join("hooks.json")).unwrap()).unwrap();
        assert!(manifest["namedrop"]["SessionStart"].is_array());
        assert!(manifest["namedrop"]["PreInvocation"].is_array());
        assert!(manifest["namedrop"]["Stop"][0].get("hooks").is_none());
        let launch = manifest["namedrop"]["Stop"][0]["command"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(launch.contains("NAMEDROP_REX_TIMEOUT_MS=250"), "{launch}");
        assert!(launch.contains("hook agy stop"), "{launch}");
        let payload = json!({
            "conversationId": "session",
            "fullyIdle": true,
        });
        let mut child = fixture
            .command("/bin/sh")
            .env("NAMEDROP_ENDPOINT", fixture.endpoint())
            .env("NAMEDROP_SPACE_ID", "workspace")
            .env("NAMEDROP_PANE_ID", "pane")
            .args(["-c", &launch])
            .current_dir(&fixture.0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(payload.to_string().as_bytes())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success());
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "{}");
        assert_eq!(output.stderr, [] as [u8; 0]);
        assert!(
            !fixture.0.join("finished").exists(),
            "Agy Stop did not honor its 250ms timeout"
        );
        fs::write(fixture.0.join("release"), "").unwrap();
    }
}

#[test]
fn stop_command_is_silent_and_does_not_create_state_when_unavailable() {
    let fixture = Fixture::new();
    for input in [
        "not json".to_owned(),
        json!({"hook_event_name":"Stop", "session_id":"test", "prompt_id":"prompt", "last_assistant_message":"hello"})
            .to_string(),
    ] {
        let state = fixture.0.join("missing-state");
        let mut child = fixture
            .command(crate::binary::namedrop_path())
            .args(["hook", "stop", "--state-directory"])
            .arg(&state)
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
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout, [] as [u8; 0]);
        assert_eq!(output.stderr, [] as [u8; 0]);
        assert!(!state.exists());
    }
}

impl Fixture {
    fn state(&self) -> PathBuf {
        self.0.join("state")
    }

    fn endpoint(&self) -> String {
        format!("rex:{}", self.0.join("rex.sock").display())
    }

    fn namespace(&self) -> StateNamespace {
        StateNamespace::for_space(self.endpoint(), "workspace")
    }

    fn initialize_relay(&self) {
        let ns = self.namespace();
        let at = MutationAttribution::new(ActorKind::Plugin, "fixture", SystemClock.now_unix_ms());
        StateStore::open(self.state())
            .unwrap()
            .transaction(|tx| {
                tx.activate_worktree(&ns, &at)?;
                tx.create_pane_address(
                    &ns,
                    &PaneAddressDraft {
                        id: PaneAddressId::new("agent"),
                        role_id: PaneRoleId::new("role"),
                        role_name: "agent".into(),
                        role_description: "fixture".into(),
                        alias: "agent".into(),
                    },
                    &at,
                )?;
                tx.bind_pane(
                    &ns,
                    &PaneBindingId::new("binding"),
                    &PaneAddressId::new("agent"),
                    "pane",
                    &at,
                )?;
                tx.observe_agent_session(
                    &ns,
                    "observation",
                    &PaneAddressId::new("agent"),
                    &AgentSessionId::new("session"),
                    "idle",
                    &at,
                )?;
                tx.create_thread(&ns, &ThreadId::new("thread"), "Fixture", &at)?;
                Ok(())
            })
            .unwrap();
        let connection = rusqlite::Connection::open(self.state().join("namedrop.sqlite3")).unwrap();
        let endpoint = self.endpoint();
        connection
            .execute(
                "INSERT INTO pane_roles (session_socket_id, worktree_id, role_id, name, description)
                 VALUES (?1, 'workspace', 'role-operator', 'operator', 'Paneless local operator.')",
                [&endpoint],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO pane_addresses (session_socket_id, worktree_id, address_id, role_id, retired, collaboration_disabled, created_at_ms)
                 VALUES (?1, 'workspace', 'operator:local', 'role-operator', 0, 0, 1)",
                [&endpoint],
            )
            .unwrap();
        self.submit("first");
    }

    fn submit(&self, id: &str) {
        let ns = self.namespace();
        let now = SystemClock.now_unix_ms();
        let at = MutationAttribution::new(ActorKind::Plugin, "fixture", now);
        StateStore::open(self.state())
            .unwrap()
            .transaction(|tx| {
                tx.append_message(
                    &ns,
                    &MessageDraft {
                        thread_id: ThreadId::new("thread"),
                        message_id: MessageId::new(id),
                        in_reply_to: None,
                        author_address_id: PaneAddressId::new("operator:local"),
                        author_kind: ActorKind::Human,
                        author_alias_snapshot: "operator".into(),
                        author_agent_session_snapshot: None,
                        request_id: id.into(),
                        authored_source: "Please choose".into(),
                        body: "Please choose".into(),
                        grammar_version: "channel/v1".into(),
                        recipients: vec![MessageRecipientDraft {
                            address_id: PaneAddressId::new("agent"),
                            alias_snapshot: "agent".into(),
                            agent_session_snapshot: None,
                            delivery_id: DeliveryId::new(format!("delivery-{id}")),
                        }],
                        context_references: Vec::new(),
                    },
                    &at,
                )?;
                let attempt = DeliveryAttemptId::new(id);
                tx.lease_mailbox_head(
                    &ns,
                    &PaneAddressId::new("agent"),
                    &LeaseDraft {
                        attempt_id: attempt.clone(),
                        binding_id: PaneBindingId::new("binding"),
                        agent_session_id: AgentSessionId::new("session"),
                        retry_of_attempt_id: None,
                        owner: "fixture".into(),
                        acquired_at_ms: now,
                        expires_at_ms: now + 30_000,
                    },
                    &at,
                )?
                .expect("operator request is leased");
                tx.transition_delivery_attempt(&ns, &attempt, DeliveryState::Submitted, &at)
            })
            .unwrap();
    }

    fn stop(&self, identity_key: &str, identity: &str, text: &str) {
        let _ = fs::remove_file(self.0.join("ready"));
        let _ = fs::remove_file(self.0.join("finished"));
        let _rex = StallingRex::start(&self.0);
        let (mut worker_done, worker_lifetime) = UnixStream::pair().unwrap();
        let worker_fd = worker_lifetime.as_raw_fd();
        let payload = format!(
            "{{\"hook_event_name\":\"Stop\",\"session_id\":\"session\",\"{identity_key}\":{},\"last_assistant_message\":{}}}",
            serde_json::to_string(identity).unwrap(),
            serde_json::to_string(text).unwrap(),
        );
        let mut command = self.command(crate::binary::namedrop_path());
        // Inherit this descriptor through Stop and its detached worker; EOF waits for both.
        unsafe {
            command.pre_exec(move || {
                let flags = libc::fcntl(worker_fd, libc::F_GETFD);
                if flags == -1
                    || libc::fcntl(worker_fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) == -1
                {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = command
            .env("NAMEDROP_ENDPOINT", self.endpoint())
            .args(["hook", "stop", "--state-directory"])
            .arg(self.state())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        drop(worker_lifetime);
        child
            .stdin
            .take()
            .unwrap()
            .write_all(payload.as_bytes())
            .unwrap_or_else(|error| {
                assert!(
                    payload.len() > 1024 * 1024 && error.kind() == std::io::ErrorKind::BrokenPipe,
                    "{error}"
                );
            });
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout, [] as [u8; 0]);
        assert_eq!(output.stderr, [] as [u8; 0]);
        let mut completion = libc::pollfd {
            fd: worker_done.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        assert_eq!(
            unsafe { libc::poll(&raw mut completion, 1, 5000) },
            1,
            "Stop completion wait failed or timed out"
        );
        assert_ne!(
            completion.revents & (libc::POLLIN | libc::POLLHUP),
            0,
            "unexpected Stop completion events: {}",
            completion.revents
        );
        assert_eq!(
            worker_done
                .read(&mut [0])
                .expect("Stop completion read failed"),
            0,
            "unexpected Stop completion bytes"
        );
        assert!(
            !self.0.join("ready").exists(),
            "a Stop with no claim reached Rex"
        );
    }

    fn relays(&self) -> Vec<(String, String)> {
        let connection = rusqlite::Connection::open(self.state().join("namedrop.sqlite3")).unwrap();
        connection.prepare("SELECT message_id, body FROM collaboration_messages WHERE grammar_version='terminal-relay/v1' ORDER BY thread_order").unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?))).unwrap()
            .collect::<Result<_, _>>().unwrap()
    }
}

/// Only a claim the prompt hook armed settles anything. A Stop whose turn
/// armed none, such as one the person typed into the pane, posts nothing
/// even while a message from the person is outstanding.
#[test]
fn a_stop_without_a_claim_relays_nothing() {
    for identity_key in ["prompt_id", "turn_id"] {
        let fixture = Fixture::new();
        fixture.initialize_relay();
        fixture.stop(identity_key, "typed-turn", "Which file did you change?");
        fixture.stop(
            identity_key,
            "oversized-turn",
            &"x".repeat(1024 * 1024 + 100),
        );
        assert!(fixture.relays().is_empty(), "{:?}", fixture.relays());
        assert!(!fixture.state().join("final-reply").exists());
    }
}
