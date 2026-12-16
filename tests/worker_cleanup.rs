#![cfg(target_os = "linux")]
#![cfg(feature = "test-support")]

#[path = "support/binary.rs"]
mod binary;

#[path = "support/cleanup.rs"]
mod cleanup;

#[path = "support/delivered.rs"]
mod delivered;
#[path = "support/xws.rs"]
mod xws;

use std::{
    collections::BTreeSet,
    fs,
    os::{
        fd::AsRawFd,
        unix::{
            fs::OpenOptionsExt,
            net::{UnixListener, UnixStream},
        },
    },
    process::{Child, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

struct Worker(Child);

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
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
fn dropping_a_fixture_stops_its_mailbox_and_status_workers() {
    use sha2::{Digest, Sha256};
    let f = xws::Fixture::new();
    let sock = f.root.join("rex.sock");
    let endpoint = format!("rex:{}", sock.display());

    // Hold the rex-bridge lock so only the status workers reach our Rex socket.
    let bridge_dir = f.state.join("rex-bridge");
    fs::create_dir_all(&bridge_dir).unwrap();
    let bridge_lock = fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .mode(0o600)
        .open(bridge_dir.join(format!(
            "{}.lock",
            namedrop::lower_hex(&Sha256::digest(endpoint.as_bytes()))
        )))
        .unwrap();
    bridge_lock.try_lock().unwrap();

    let listener = UnixListener::bind(&sock).unwrap();
    let seen = Arc::new(Mutex::new(BTreeSet::new()));
    let done = Arc::new(AtomicBool::new(false));
    let listener_seen = Arc::clone(&seen);
    let listener_done = Arc::clone(&done);
    let server = thread::spawn(move || {
        while !listener_done.load(Ordering::SeqCst) {
            let Ok((stream, _)) = listener.accept() else {
                break;
            };
            if listener_done.load(Ordering::SeqCst) {
                break;
            }
            if let Some(pid) = peer_pid(&stream) {
                listener_seen.lock().unwrap().insert(pid);
            }
            // Drop `stream` without replying so the worker treats Rex as
            // unavailable and keeps retrying until fixture drop kills it.
        }
    });

    let mut workers = Vec::new();
    for (operation, space) in [("mailbox-wake", "w1"), ("agent-status-worker", "w2")] {
        let scope = namedrop::lower_hex(&Sha256::digest(format!("{endpoint}\0{space}")));
        let queue = f.state.join("agent-status-reconciliation").join(scope);
        fs::create_dir_all(&queue).unwrap();
        fs::write(
            queue.join("pending-test"),
            b"{\"operation\":\"mailbox-wake\"}",
        )
        .unwrap();
        let mut command = crate::binary::namedrop();
        command
            .arg("--plugin-state")
            .arg(&f.state)
            .args(["hook", operation]);
        if operation == "mailbox-wake" {
            command.arg("--state-directory").arg(&f.state);
        }
        workers.push(Worker(
            command
                .env("TMPDIR", &f.root)
                .env("NAMEDROP_STATE_DIR", &f.state)
                .env("NAMEDROP_ENDPOINT", &endpoint)
                .env("NAMEDROP_SPACE_ID", space)
                .env_remove("NAMEDROP_PANE_ID")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        ));
    }
    let deadline = Instant::now() + Duration::from_secs(10);
    let status_pids = loop {
        let pids = seen.lock().unwrap().clone();
        if pids.len() >= 2 {
            break pids;
        }
        assert!(Instant::now() < deadline, "both workers must reach Rex");
        thread::sleep(Duration::from_millis(10));
    };
    done.store(true, Ordering::SeqCst);
    let _ = UnixStream::connect(&sock);
    let _ = server.join();
    drop(bridge_lock);

    let owned_pids: Vec<_> = status_pids
        .into_iter()
        .chain(workers.iter().map(|worker| worker.0.id().cast_signed()))
        .collect();
    drop(f);
    let live: Vec<_> = owned_pids
        .iter()
        .copied()
        .filter(|pid| unsafe { libc::kill(*pid, 0) } == 0)
        .collect();
    for pid in &live {
        unsafe { libc::kill(*pid, libc::SIGKILL) };
    }
    drop(workers);
    assert!(live.is_empty(), "fixture drop left workers alive: {live:?}");
}

#[test]
fn a_worker_does_not_recreate_a_deleted_state_directory() {
    let f = xws::Fixture::new();
    let state = f.state.clone();
    let endpoint = format!("rex:{}", f.root.join("missing.sock").display());
    cleanup::remove_fixture(&state).unwrap();
    let output = crate::binary::namedrop()
        .args(["hook", "agent-status-worker"])
        .env("TMPDIR", &f.root)
        .env("NAMEDROP_STATE_DIR", &state)
        .env("NAMEDROP_ENDPOINT", &endpoint)
        .env("NAMEDROP_SPACE_ID", "w1")
        .env_remove("NAMEDROP_PANE_ID")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(
        !state.exists(),
        "a stale worker must leave the deleted state directory absent"
    );
}
