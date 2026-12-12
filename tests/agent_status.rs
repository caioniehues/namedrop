//! Shared wiring and deterministic status UI acceptance.

#[path = "support/binary.rs"]
mod binary;

#[allow(dead_code)]
#[path = "../src/agent_status_ui.rs"]
mod agent_status_ui;
#[allow(dead_code)]
#[path = "../src/popup_chrome.rs"]
mod popup_chrome;
#[allow(dead_code)]
#[path = "../src/popup_input.rs"]
mod popup_input;

#[allow(dead_code)]
fn with_runtime_options<T>(
    _options: &namedrop::cli::RuntimeOptions,
    _inherited: &dyn namedrop::mux::home::Inherited,
    _action: impl FnOnce(
        &namedrop::LifecycleRuntime<
            '_,
            std::sync::Arc<dyn namedrop::mux::Mux>,
            namedrop::SystemClock,
            namedrop::ProcessIds,
        >,
    ) -> Result<T, String>,
) -> Result<T, String> {
    Err("this suite drives the popup through its injected sources".to_owned())
}

#[test]
fn observed_host_box_rules_do_not_replace_task_output() {
    let state = agent_status_ui::State {
        snapshot: Some(serde_json::json!({
            "origin": {"pane_id":"p1", "host":"pi", "label":"lead", "status":"idle"},
            "panes": [{"pane_id":"p1", "host":"pi", "label":"lead", "status":"idle",
                "excerpt":"TASK_RESULT 36 passed, 0 failed\n────────────────────\n⠋\n────────────────────"}],
            "waits":[], "handoffs_available":true, "warnings":[]
        })),
        ..Default::default()
    };
    let text = agent_status_ui::frame(&state, 84, 24, 0);
    assert!(text.contains("TASK_RESULT 36 passed"), "{text}");
    assert!(!text.contains('⠋'), "{text}");
}

#[test]
/// An empty `NO_COLOR` is unset by the convention, so the error screen keeps
/// its colour; and since its footer says any key closes, `x` closes it.
fn an_empty_no_color_keeps_status_error_colour_and_any_key_closes_it() {
    let output = binary::command("/usr/bin/python3")
        .env("NO_COLOR", "")
        .env_remove("NAMEDROP_TARGET_WORKSPACE")
        .args(["-c", r#"
import os, pty, re, select, subprocess, sys, time
master, slave = pty.openpty()
child = subprocess.Popen([sys.argv[1], 'ui', 'run', 'status'], stdin=slave, stdout=slave, stderr=slave)
transcript = bytearray()
try:
    deadline = time.monotonic() + 5
    while b'close' not in transcript:
        assert time.monotonic() < deadline, bytes(transcript)
        if select.select([master], [], [], 0.05)[0]:
            transcript.extend(os.read(master, 65536))
    assert b'Agent status' in transcript, bytes(transcript)
    assert b'unavailable' in transcript, bytes(transcript)
    assert re.search(rb'\x1b\[[0-9;]*m', transcript), bytes(transcript)
    time.sleep(0.3)
    os.write(master, b'x')
    assert child.wait(timeout=3) == 0, bytes(transcript)
finally:
    if child.poll() is None:
        child.kill()
        child.wait()
    os.close(master)
    os.close(slave)
"#])
        .arg(binary::namedrop_path())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}
