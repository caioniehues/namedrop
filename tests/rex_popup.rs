#![cfg(feature = "test-support")]

#[path = "support/binary.rs"]
mod binary;
#[path = "support/cleanup.rs"]
mod cleanup;

use namedrop::{
    AgentConfigDirectories, LifecycleRuntime, ProcessIds, StateNamespace, StateStore, SystemClock,
    activate_from_naming_screen, execute_lifecycle_operation,
    mux::{Effect, fake::FakeMux},
};
use std::{
    fs,
    io::{Read, Write},
    path::PathBuf,
    process::Stdio,
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    time::Duration,
};

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "nd-rex-popup-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(root.join("home")).unwrap();
        Self(root)
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        cleanup::remove_fixture(&self.0).unwrap();
    }
}

#[test]
fn naming_activation_keeps_the_tour_unclaimed_and_naming_continues() {
    let f = Fixture::new();
    let home = f.0.join("home");
    let state = f.0.join("state");
    let mux = FakeMux::world()
        .endpoint("rex:/tmp/rex-popup.sock")
        .space("s1")
        .pane("p1")
        .terminal("t1")
        .tab("window:w")
        .pi()
        .session("agent-1")
        .idle()
        .build();
    let ids = ProcessIds::default();
    let runtime = LifecycleRuntime {
        state_directory: &state,
        home_directory: Some(&home),
        agent_config: AgentConfigDirectories::default(),
        cwd: &f.0,
        workspace_id: Some("s1"),
        current_pane_id: Some("p1"),
        session_socket_id: "rex:/tmp/rex-popup.sock",
        mux: &mux,
        clock: &SystemClock,
        ids: &ids,
    };
    let activated = activate_from_naming_screen(&runtime).unwrap();
    assert_eq!(activated["activated"], true);
    assert!(
        !mux.attempted_effects()
            .iter()
            .any(|e| matches!(e, Effect::OpenPopup(_)))
    );
    let namespace = StateNamespace::for_space(runtime.session_socket_id, "s1");
    let mut store = StateStore::open(&state).unwrap();
    assert!(
        store
            .transaction(|tx| tx.worktree_state(&namespace))
            .unwrap()
            .unwrap()
            .activated
    );
    let named = execute_lifecycle_operation(
        "name",
        serde_json::json!({"alias":"rex-agent", "pane_type":"agent"}),
        &runtime,
    )
    .unwrap();
    assert_eq!(named["alias"], "@rex-agent");
}

/// Runs one Rex screen whose start is refused, and checks that it prints
/// `refusal`, waits for a key even after a second, and closes on one.
fn waits_for_one_key(mut command: std::process::Command, mode: &str, refusal: &str) {
    let mut child = command
        .args(["--endpoint", "rex:/tmp/nd-rex-popup-does-not-exist.sock"])
        .args(["ui", "run", mode])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut stderr = child.stderr.take().unwrap();
    let (sent, received) = mpsc::channel();
    let reader = std::thread::spawn(move || {
        let mut text = String::new();
        let mut byte = [0];
        while stderr.read(&mut byte).unwrap() != 0 {
            text.push(byte[0] as char);
            if text.ends_with("Press any key to close: ") || text.ends_with("any key close") {
                sent.send(()).unwrap();
            }
        }
        text
    });
    received
        .recv_timeout(Duration::from_secs(10))
        .unwrap_or_else(|_| panic!("{mode}: no key prompt was printed"));
    assert!(
        child.try_wait().unwrap().is_none(),
        "{mode} exited before a key"
    );
    std::thread::sleep(Duration::from_secs(1));
    assert!(
        child.try_wait().unwrap().is_none(),
        "{mode} closed a slow failure"
    );
    input.write_all(b"x").unwrap();
    drop(input);
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(0), "{mode}");
    let error = reader.join().unwrap();
    assert!(error.contains(refusal), "{mode}: {error}");
}

fn untargeted(f: &Fixture) -> std::process::Command {
    let mut command = binary::namedrop();
    command
        .env("HOME", f.0.join("home"))
        .env_remove("NAMEDROP_TARGET_WORKSPACE")
        .env_remove("NAMEDROP_TARGET_PANE")
        .env_remove("NAMEDROP_TARGET_TERMINAL");
    command
}

#[test]
fn rex_screen_refusals_wait_for_any_key_even_after_one_second() {
    for mode in ["name", "manage", "doctor", "status"] {
        let f = Fixture::new();
        waits_for_one_key(
            untargeted(&f),
            mode,
            "This screen is missing its invoking session",
        );
        assert!(!f.0.join("home/.config").exists());
    }
}

/// Only `ui run` is a screen a person closes. `ui launch` and other commands
/// fail immediately without waiting for a key.
#[test]
fn non_screen_rex_commands_fail_without_a_key_wait() {
    for command in [&["ui", "launch", "name"][..], &["address", "list"]] {
        let f = Fixture::new();
        let state = f.0.join("state");
        fs::create_dir_all(&state).unwrap();
        let child = untargeted(&f)
            .env("NAMEDROP_STATE_DIR", &state)
            .args(["--endpoint", "rex:/tmp/nd-rex-popup-does-not-exist.sock"])
            .args(command)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let output = child.wait_with_output().unwrap();
        let error = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert_eq!(
            output.status.code(),
            Some(65),
            "{command:?}: stdout={stdout} stderr={error}"
        );
        assert!(
            !error.contains("Press any key") && !error.contains("any key close"),
            "{command:?}: {error}"
        );
    }
}
