//! Which multiplexer timeouts a daemon keeps. A caller's
//! `NAMEDROP_REX_TIMEOUT_MS` is one a person set, so the daemons it starts
//! keep it. The Stop hook's wrapper sets 250 ms for the hook's own deadline,
//! so the Stop worker and the reminder clock the hook starts drop it.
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

fn peer_pid(stream: &UnixStream) -> Option<i32> {
    let mut cred = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len = std::mem::size_of_val(&cred) as libc::socklen_t;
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
