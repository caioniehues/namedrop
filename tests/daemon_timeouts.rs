//! Which multiplexer timeouts a daemon keeps. A caller's
//! `NAMEDROP_REX_TIMEOUT_MS` is one a person set, so a reminder clock started
//! by a normal caller keeps it. The Stop hook's wrapper sets 250 ms for the
//! hook's own deadline, and detached background workers (`mailbox-wake`,
//! `agent-status-worker`, `rex bridge`) outlive any caller, so they scrub it.
#![cfg(target_os = "linux")]

#[path = "support/binary.rs"]
mod binary;

#[path = "support/cleanup.rs"]
mod cleanup;

use namedrop::{Clock, StateNamespace, SystemClock, final_reply::HostTurn};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::Write,
    os::{
        fd::AsRawFd,
        unix::{
            fs::OpenOptionsExt,
            net::{UnixListener, UnixStream},
        },
    },
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

struct Fixture(PathBuf);

impl Fixture {
    /// A state directory with one pending reminder.
    fn new(name: &str) -> Self {
        let root = std::env::temp_dir().join(format!(
            "namedrop-daemon-timeouts-{name}-{}",
            std::process::id()
        ));
        let _ = cleanup::remove_fixture(&root);
        fs::create_dir_all(root.join("state")).unwrap();
        fs::create_dir_all(root.join("home")).unwrap();
        let endpoint = format!("rex:{}", root.join("rex.sock").display());
        rusqlite::Connection::open(root.join("state/namedrop.sqlite3"))
            .unwrap()
            .execute_batch(&format!(
                "CREATE TABLE reminders (session_socket_id TEXT NOT NULL, worktree_id TEXT NOT NULL, state TEXT NOT NULL, due_at_ms INTEGER);\
                 CREATE INDEX reminders_pending ON reminders(due_at_ms) WHERE state IN ('scheduled','awaiting_delivery');\
                 INSERT INTO reminders VALUES ('{endpoint}', 'w1', 'scheduled', 99999999999999);"
            ))
            .unwrap();
        Self(root)
    }

    fn state(&self) -> PathBuf {
        self.0.join("state")
    }

    fn socket(&self) -> PathBuf {
        self.0.join("rex.sock")
    }

    fn endpoint(&self) -> String {
        format!("rex:{}", self.socket().display())
    }

    /// Runs `hook` with `NAMEDROP_REX_TIMEOUT_MS=rex`, fed `input`.
    fn hook(&self, hook: &[&str], rex: &str, input: &str) {
        let mut child = binary::namedrop()
            .args(["hook"])
            .args(hook)
            .arg("--state-directory")
            .arg(self.state())
            .env("HOME", self.0.join("home"))
            .env("TMPDIR", &self.0)
            .env("NAMEDROP_ENDPOINT", self.endpoint())
            .env("NAMEDROP_REX_TIMEOUT_MS", rex)
            .env_remove("NAMEDROP_STATE_DIR")
            .env_remove("NAMEDROP_SPACE_ID")
            .env_remove("NAMEDROP_PANE_ID")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        assert!(child.wait().unwrap().success());
    }

    fn wait_for_clock_timeout(&self) -> Option<String> {
        let state = self.state();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(pid) = find_clock_pid(&state) {
                return proc_env_var(pid, "NAMEDROP_REX_TIMEOUT_MS");
            }
            assert!(
                Instant::now() < deadline,
                "reminder-clock never started for {}",
                state.display()
            );
            thread::sleep(Duration::from_millis(20));
        }
    }

    fn arm_claim(&self) {
        let endpoint = self.endpoint();
        let key = serde_json::to_vec(&(&endpoint, "session-1")).unwrap();
        let session = namedrop::lower_hex(&Sha256::digest(key));
        let directory = self.state().join("final-reply").join(session);
        fs::create_dir_all(&directory).unwrap();
        let turn = HostTurn::from_ids(Some("prompt-1"), None).unwrap();
        let claim = json!([{
            "attempt_id": "first",
            "namespace": StateNamespace::for_space(&endpoint, "w1"),
            "location": {
                "state": self.state(),
                "socket": endpoint,
                "workspace": "w1",
                "pane": "pane-1",
            },
            "turn": turn.as_str(),
            "plan": {"no_reply": "answers_own"},
            "state": "open",
            "armed_at_ms": SystemClock.now_unix_ms(),
            "updated_at_ms": SystemClock.now_unix_ms(),
        }]);
        fs::write(directory.join("claims.json"), claim.to_string()).unwrap();
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = cleanup::remove_fixture(&self.0);
    }
}

fn find_clock_pid(state: &Path) -> Option<i32> {
    let state_bytes = state.as_os_str().as_encoded_bytes();
    for entry in fs::read_dir("/proc").ok()?.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|s| s.parse::<i32>().ok())
        else {
            continue;
        };
        let Ok(cmdline) = fs::read(entry.path().join("cmdline")) else {
            continue;
        };
        let args: Vec<&[u8]> = cmdline.split(|b| *b == 0).collect();
        if args.contains(&b"reminder-clock".as_slice()) && args.contains(&state_bytes) {
            return Some(pid);
        }
    }
    None
}

fn proc_env_var(pid: i32, name: &str) -> Option<String> {
    let prefix = format!("{name}=");
    let environ = fs::read(format!("/proc/{pid}/environ")).ok()?;
    environ.split(|b| *b == 0).find_map(|entry| {
        let text = std::str::from_utf8(entry).ok()?;
        text.strip_prefix(&prefix).map(str::to_owned)
    })
}

fn proc_cmdline_contains(pid: i32, needle: &[u8]) -> bool {
    let Ok(cmdline) = fs::read(format!("/proc/{pid}/cmdline")) else {
        return false;
    };
    cmdline.split(|b| *b == 0).any(|arg| arg == needle)
}

fn hold_bridge_lock(fixture: &Fixture) -> fs::File {
    let bridge_dir = fixture.state().join("rex-bridge");
    fs::create_dir_all(&bridge_dir).unwrap();
    let bridge_lock = fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .mode(0o600)
        .open(bridge_dir.join(format!(
            "{}.lock",
            namedrop::lower_hex(&Sha256::digest(fixture.endpoint().as_bytes()))
        )))
        .unwrap();
    bridge_lock.try_lock().unwrap();
    bridge_lock
}

fn peer_pid(stream: &UnixStream) -> Option<i32> {
    let mut cred = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len = libc::socklen_t::try_from(std::mem::size_of_val(&cred)).expect("fits socklen_t");
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut cred).cast(),
            &raw mut len,
        )
    };
    (rc == 0 && cred.pid > 0).then_some(cred.pid)
}

#[test]
fn a_clock_keeps_the_timeouts_of_the_caller_that_started_it() {
    let fixture = Fixture::new("caller");
    fixture.hook(&["session-start"], "6000", "{}");
    assert_eq!(fixture.wait_for_clock_timeout().as_deref(), Some("6000"));
}

#[test]
fn the_stop_hook_s_clock_and_its_worker_drop_the_wrapper_s_timeouts() {
    let fixture = Fixture::new("stop");
    fixture.arm_claim();

    // Hold the rex-bridge lock so only `stop-worker` connects to our socket.
    let bridge_dir = fixture.state().join("rex-bridge");
    fs::create_dir_all(&bridge_dir).unwrap();
    let bridge_lock = fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .mode(0o600)
        .open(bridge_dir.join(format!(
            "{}.lock",
            namedrop::lower_hex(&Sha256::digest(fixture.endpoint().as_bytes()))
        )))
        .unwrap();
    bridge_lock.try_lock().unwrap();

    let socket = fixture.socket();
    let listener = UnixListener::bind(&socket).unwrap();
    let worker_timeout: Arc<Mutex<Option<Option<String>>>> = Arc::new(Mutex::new(None));
    let done = Arc::new(AtomicBool::new(false));
    let recorded = Arc::clone(&worker_timeout);
    let stop = Arc::clone(&done);
    let server = thread::spawn(move || {
        while !stop.load(Ordering::SeqCst) {
            let Ok((stream, _)) = listener.accept() else {
                break;
            };
            if stop.load(Ordering::SeqCst) {
                break;
            }
            if let Some(pid) = peer_pid(&stream) {
                let value = proc_env_var(pid, "NAMEDROP_REX_TIMEOUT_MS");
                *recorded.lock().unwrap() = Some(value);
                break;
            }
        }
    });

    fixture.hook(
        &["stop"],
        "250",
        r#"{"hook_event_name":"Stop","session_id":"session-1","prompt_id":"prompt-1","last_assistant_message":"done","background_tasks":[]}"#,
    );

    assert_eq!(
        fixture.wait_for_clock_timeout(),
        None,
        "Stop hook's reminder-clock must drop NAMEDROP_REX_TIMEOUT_MS"
    );

    let deadline = Instant::now() + Duration::from_secs(10);
    let observed_worker = loop {
        if let Some(value) = worker_timeout.lock().unwrap().clone() {
            break value;
        }
        assert!(
            Instant::now() < deadline,
            "stop-worker never connected to Rex"
        );
        thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(
        observed_worker, None,
        "Stop hook's detached stop-worker must drop NAMEDROP_REX_TIMEOUT_MS"
    );

    done.store(true, Ordering::SeqCst);
    let _ = UnixStream::connect(&socket);
    let _ = server.join();
    drop(bridge_lock);
}

#[test]
fn mailbox_wake_command_scrubs_rex_timeout() {
    let location = namedrop::mux::home::Location {
        endpoint: Some(namedrop::mux::Endpoint::parse("rex:/tmp/r.sock")),
        space: Some(namedrop::SpaceId::new("session:1")),
        pane: Some(namedrop::mux::PaneId::new("block:1")),
        names: namedrop::locator::Name::Neutral,
    };
    let command = namedrop::daemon::mailbox_wake_command(Path::new("/state"), Some(&location))
        .expect("build mailbox-wake command");
    let env = namedrop::daemon::command_env(&command);
    assert_eq!(
        env.get("NAMEDROP_REX_TIMEOUT_MS"),
        Some(&None),
        "mailbox-wake must scrub inherited NAMEDROP_REX_TIMEOUT_MS=250"
    );
    assert_eq!(
        env.get("NAMEDROP_ENDPOINT"),
        Some(&Some("rex:/tmp/r.sock".to_owned()))
    );
    assert_eq!(
        env.get("NAMEDROP_SPACE_ID"),
        Some(&Some("session:1".to_owned()))
    );
    assert_eq!(env.get("NAMEDROP_PANE_ID"), Some(&None));
    let args: Vec<_> = command
        .get_args()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        args,
        vec!["hook", "mailbox-wake", "--state-directory", "/state"]
    );
}

#[test]
fn rex_bridge_command_scrubs_rex_timeout() {
    let endpoint = namedrop::mux::Endpoint::parse("rex:/tmp/r.sock");
    let command = namedrop::rex_bridge::bridge_command(Path::new("/state"), &endpoint)
        .expect("build rex bridge command");
    let env = namedrop::daemon::command_env(&command);
    assert_eq!(
        env.get("NAMEDROP_REX_TIMEOUT_MS"),
        Some(&None),
        "rex bridge must scrub inherited NAMEDROP_REX_TIMEOUT_MS=250"
    );
    assert_eq!(
        env.get("NAMEDROP_ENDPOINT"),
        Some(&Some("rex:/tmp/r.sock".to_owned()))
    );
    assert_eq!(
        env.get("NAMEDROP_STATE_DIR"),
        Some(&Some("/state".to_owned()))
    );
    assert_eq!(env.get("NAMEDROP_PANE_ID"), Some(&None));
    let args: Vec<_> = command
        .get_args()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    assert_eq!(args, vec!["rex", "bridge", "--endpoint", "rex:/tmp/r.sock"]);
}

#[test]
fn agent_status_worker_spawned_by_mailbox_wake_scrubs_rex_timeout() {
    let fixture = Fixture::new("agent-status-worker-spawn");
    let bridge_lock = hold_bridge_lock(&fixture);
    let socket = fixture.socket();
    let listener = UnixListener::bind(&socket).unwrap();
    let worker_timeout: Arc<Mutex<Option<Option<String>>>> = Arc::new(Mutex::new(None));
    let done = Arc::new(AtomicBool::new(false));
    let recorded = Arc::clone(&worker_timeout);
    let stop = Arc::clone(&done);
    let server = thread::spawn(move || {
        while !stop.load(Ordering::SeqCst) {
            let Ok((stream, _)) = listener.accept() else {
                break;
            };
            if stop.load(Ordering::SeqCst) {
                break;
            }
            if let Some(pid) = peer_pid(&stream)
                && proc_cmdline_contains(pid, b"agent-status-worker")
            {
                let value = proc_env_var(pid, "NAMEDROP_REX_TIMEOUT_MS");
                *recorded.lock().unwrap() = Some(value);
                break;
            }
        }
    });

    // Launch `namedrop hook mailbox-wake` with `NAMEDROP_REX_TIMEOUT_MS=250` in its
    // live OS environment so it spawns a real `agent-status-worker` child process.
    let mut wake_child = binary::namedrop()
        .args(["hook", "mailbox-wake", "--state-directory"])
        .arg(fixture.state())
        .env("HOME", fixture.0.join("home"))
        .env("TMPDIR", &fixture.0)
        .env("NAMEDROP_ENDPOINT", fixture.endpoint())
        .env("NAMEDROP_SPACE_ID", "w1")
        .env("NAMEDROP_REX_TIMEOUT_MS", "250")
        .env_remove("NAMEDROP_STATE_DIR")
        .env_remove("NAMEDROP_PANE_ID")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(10);
    let observed_worker = loop {
        if let Some(value) = worker_timeout.lock().unwrap().clone() {
            break value;
        }
        assert!(
            Instant::now() < deadline,
            "agent-status-worker spawned by mailbox-wake never connected to Rex"
        );
        thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(
        observed_worker, None,
        "agent-status-worker spawned from NAMEDROP_REX_TIMEOUT_MS=250 must scrub the timeout"
    );

    let _ = wake_child.kill();
    let _ = wake_child.wait();
    done.store(true, Ordering::SeqCst);
    let _ = UnixStream::connect(&socket);
    let _ = server.join();
    drop(bridge_lock);
}

#[test]
fn mailbox_wake_subprocess_scrubs_rex_timeout() {
    let fixture = Fixture::new("mailbox-wake-spawn");
    let bridge_lock = hold_bridge_lock(&fixture);
    let socket = fixture.socket();
    let listener = UnixListener::bind(&socket).unwrap();
    let worker_timeout: Arc<Mutex<Option<Option<String>>>> = Arc::new(Mutex::new(None));
    let done = Arc::new(AtomicBool::new(false));
    let recorded = Arc::clone(&worker_timeout);
    let stop = Arc::clone(&done);
    let server = thread::spawn(move || {
        while !stop.load(Ordering::SeqCst) {
            let Ok((stream, _)) = listener.accept() else {
                break;
            };
            if stop.load(Ordering::SeqCst) {
                break;
            }
            if let Some(pid) = peer_pid(&stream)
                && proc_cmdline_contains(pid, b"agent-status-worker")
            {
                let value = proc_env_var(pid, "NAMEDROP_REX_TIMEOUT_MS");
                *recorded.lock().unwrap() = Some(value);
                break;
            }
        }
    });

    // Apply `mailbox_wake_command`'s exact args and env mutations onto the real
    // `namedrop` binary after seeding `NAMEDROP_REX_TIMEOUT_MS=250`, proving both
    // `mailbox-wake` (via its Starter::Caller reminder-clock) and its spawned
    // `agent-status-worker` run with `NAMEDROP_REX_TIMEOUT_MS` scrubbed.
    let location = namedrop::mux::home::Location {
        endpoint: Some(namedrop::mux::Endpoint::parse(&fixture.endpoint())),
        space: Some(namedrop::SpaceId::new("w1")),
        pane: Some(namedrop::mux::PaneId::new("block:1")),
        names: namedrop::locator::Name::Neutral,
    };
    let template = namedrop::daemon::mailbox_wake_command(&fixture.state(), Some(&location))
        .expect("build mailbox-wake command");
    let mut wake_cmd = binary::namedrop();
    wake_cmd
        .env("HOME", fixture.0.join("home"))
        .env("TMPDIR", &fixture.0)
        .env("NAMEDROP_REX_TIMEOUT_MS", "250")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .args(template.get_args());
    for (key, value) in template.get_envs() {
        match value {
            Some(val) => {
                wake_cmd.env(key, val);
            }
            None => {
                wake_cmd.env_remove(key);
            }
        }
    }
    let mut wake_child = wake_cmd.spawn().unwrap();

    assert_eq!(
        fixture.wait_for_clock_timeout(),
        None,
        "mailbox-wake started via mailbox_wake_command must scrub NAMEDROP_REX_TIMEOUT_MS=250"
    );

    let deadline = Instant::now() + Duration::from_secs(10);
    let observed_worker = loop {
        if let Some(value) = worker_timeout.lock().unwrap().clone() {
            break value;
        }
        assert!(
            Instant::now() < deadline,
            "agent-status-worker never connected to Rex"
        );
        thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(
        observed_worker, None,
        "agent-status-worker started by mailbox-wake must scrub NAMEDROP_REX_TIMEOUT_MS"
    );

    let _ = wake_child.kill();
    let _ = wake_child.wait();
    done.store(true, Ordering::SeqCst);
    let _ = UnixStream::connect(&socket);
    let _ = server.join();
    drop(bridge_lock);
}
