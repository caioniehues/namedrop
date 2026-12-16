#![cfg(feature = "test-support")]
//! Popup behaviour for the agent status panel.
//!
//! The panel lives in the binary, so the module is compiled into this suite
//! directly and driven through its injected data plane. Nothing here starts a
//! host CLI, reaches a Herdr server or spends a model call: the collection,
//! description and identity steps are all supplied by the test.
use serde_json::{Value, json};
use std::{
    io::{self, Cursor, Read, Write},
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    time::{Duration, Instant},
};
use unicode_width::UnicodeWidthStr;

#[allow(dead_code)]
#[path = "../src/agent_status_ui.rs"]
mod agent_status_ui;
#[allow(dead_code)]
#[path = "../src/popup_chrome.rs"]
mod popup_chrome;
/// The real shared terminal guard, compiled in exactly as the binary does: the
/// popup module reaches it as `super::popup_input`. It no-ops without a TTY, so
/// nothing here has to mock it.
#[allow(dead_code)]
#[path = "../src/popup_input.rs"]
mod popup_input;
use agent_status_ui::{Screen, Sources, State, frame, painted, popup, sanitize, wrap};

/// Stands in for the binary's helper of the same name. `run` reaches the real
/// Herdr runtime and is covered by the packaged popup tests, not by this suite.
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
    Err("the popup entry point is exercised through the binary".to_owned())
}

const NOW: u64 = 1_700_000_000_000;
const WIDTH: usize = 72;
const HEIGHT: usize = 24;

// ---------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------

fn pane(pane_id: &str, label: &str, status: &str) -> Value {
    json!({
        "pane_id": pane_id,
        "terminal_id": format!("t-{pane_id}"),
        "session_id": format!("s-{pane_id}"),
        "label": label,
        "host": "pi",
        "status": status,
        "excerpt": "",
    })
}

/// Shaped exactly as `collect_agent_status` writes a wait: the recipient alias,
/// the request as `@alias · request`, and a real `DeliveryState`.
fn wait(pane_id: &str, alias: &str, request: &str, state: &str, reason: &str) -> Value {
    json!({
        "pane_id": if pane_id.is_empty() { Value::Null } else { json!(pane_id) },
        "request_id": format!("delivery-{alias}"),
        "alias": alias,
        "description": format!("@{alias} · {request}"),
        "state": state,
        "reason": reason.split_whitespace().collect::<Vec<_>>().join(" "),
    })
}

fn snapshot() -> Value {
    json!({
        "origin": {
            "workspace_id": "w44", "pane_id": "p1", "terminal_id": "t-p1",
            "session_id": "s-p1", "host": "pi", "cwd": "/repo",
            "label": "lead", "status": "working",
        },
        "observed_at_ms": NOW - 2_000,
        "panes": [
            pane("p1", "lead", "working"),
            pane("p2", "reviewer", "working"),
            pane("p3", "tests", "idle"),
            pane("p4", "docs", "working"),
        ],
        "waits": [
            wait("p3", "tests", "Run the popup suite before the release", "held",
                 "held; whether it reached the recipient was never established, so it needs a \
                  decision here"),
            wait("p2", "reviewer", "Review the timeout handling", "acknowledged",
                 "receipt recorded; no result yet"),
        ],
        "handoffs_available": true,
        "warnings": [],
        "omitted_panes": 0,
    })
}

fn ready() -> State {
    State {
        snapshot: Some(with_outputs()),
        ..State::default()
    }
}

/// Prose is wrapped and columns are padded, so assertions about wording run
/// against the panel with its layout whitespace collapsed.
fn flat(text: &str) -> String {
    text.lines()
        .map(|line| line.trim_matches('│').trim())
        .collect::<Vec<_>>()
        .join(" ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn render(state: &State) -> String {
    frame(state, WIDTH, HEIGHT, NOW)
}

/// A pane wide enough that a row's prose is not wrapped around its state
/// column, so a whole sentence can be asserted as one string.
fn wide(state: &State) -> String {
    frame(state, 100, 100, NOW)
}

fn line_of(text: &str, needle: &str) -> usize {
    text.lines()
        .position(|line| line.contains(needle))
        .unwrap_or_else(|| panic!("expected {needle:?} in:\n{text}"))
}

// ---------------------------------------------------------------------------
// Driving the loop
// ---------------------------------------------------------------------------

/// A collection step the test can hold open, so the frames painted while a
/// pass is still running can be observed exactly rather than raced for.
#[derive(Default)]
struct Gate {
    open: AtomicBool,
    entered: AtomicUsize,
    cancelled: AtomicBool,
}

impl Gate {
    fn wait(&self, cancelled: &AtomicBool) -> Result<(), String> {
        self.entered.fetch_add(1, Ordering::SeqCst);
        // Bounded so a popup that forgets to cancel fails the assertion below
        // instead of hanging the suite.
        let deadline = Instant::now() + Duration::from_secs(5);
        while !self.open.load(Ordering::SeqCst) {
            if cancelled.load(Ordering::SeqCst) {
                self.cancelled.store(true, Ordering::SeqCst);
                return Err("cancelled".to_owned());
            }
            if Instant::now() > deadline {
                return Err("gate was never released and never cancelled".to_owned());
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        Ok(())
    }
}

fn drive<W: Write>(
    sources: &Sources<'_>,
    input: &str,
    interactive: bool,
    output: W,
) -> (Result<(), String>, W) {
    let mut screen = Screen {
        input: Cursor::new(input.as_bytes().to_vec()),
        output,
        interactive,
        width: WIDTH,
        height: HEIGHT,
    };
    let result = popup(&mut screen, sources);
    (result, screen.output)
}

fn text(sources: &Sources<'_>, input: &str, interactive: bool) -> String {
    let (result, output) = drive(sources, input, interactive, Vec::new());
    result.expect("popup should close cleanly");
    String::from_utf8(output).expect("popup output should be valid UTF-8")
}

/// Blocks until the pass has actually reached the gate. A test about
/// interrupting stalled work has to interrupt stalled work, not race it.
fn await_gate(gate: &Gate) -> io::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(5);
    while gate.entered.load(Ordering::SeqCst) == 0 {
        if Instant::now() > deadline {
            return Err(io::Error::other("the pass never reached the gate"));
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    Ok(())
}

/// Serves scripted keys, or fails, only once the pass is stalled at the gate.
struct GatedReader<'a> {
    gate: &'a Gate,
    keys: Cursor<Vec<u8>>,
    armed: bool,
    fail: bool,
}

impl<'a> GatedReader<'a> {
    fn new(gate: &'a Gate, keys: &str) -> Self {
        Self {
            gate,
            keys: Cursor::new(keys.as_bytes().to_vec()),
            armed: false,
            fail: false,
        }
    }

    fn failing(gate: &'a Gate) -> Self {
        Self {
            fail: true,
            ..Self::new(gate, "")
        }
    }
}

impl Read for GatedReader<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if !self.armed {
            await_gate(self.gate)?;
            self.armed = true;
        }
        if self.fail {
            return Err(io::Error::other("input closed"));
        }
        self.keys.read(buffer)
    }
}

/// Runs the popup with keys that are released only once the pass is stalled.
/// The screen is interactive, so its colour is stripped for the assertions.
fn stalled(gate: &Gate, sources: &Sources<'_>, keys: &str) -> String {
    let mut screen = Screen {
        input: GatedReader::new(gate, keys),
        output: Vec::new(),
        interactive: true,
        width: WIDTH,
        height: HEIGHT,
    };
    popup(&mut screen, sources).expect("popup should close cleanly");
    let text = String::from_utf8(screen.output).expect("popup output should be valid UTF-8");
    text.lines().map(sanitize).collect::<Vec<_>>().join("\n")
}

// ---------------------------------------------------------------------------
// Rendering
// ---------------------------------------------------------------------------

#[test]
fn a_rex_session_id_never_titles_the_elsewhere_card() {
    let mut state = ready();
    let origin = &mut state.snapshot.as_mut().unwrap()["origin"];
    origin["workspace_id"] = json!("session:01a1d75e-a97c-7000-8000-000000000000");
    let text = wide(&state);
    assert!(!text.contains("session:"), "{text}");
    assert!(text.contains("elsewhere in this"), "{text}");
}

#[test]
fn the_panel_answers_its_three_questions_in_order() {
    let text = wide(&ready());
    assert!(text.starts_with("◆ Namedrop › Agent status"), "{text}");
    assert!(text.contains("@lead"), "{text}");
    assert!(text.contains("running 26 tests"), "{text}");
    let now = line_of(&text, "running 26 tests");
    let awaiting = line_of(&text, "Awaiting 2 replies");
    let elsewhere = line_of(&text, "elsewhere in w44");
    assert!(now < awaiting && awaiting < elsewhere, "{text}");
    assert!(line_of(&text, "@reviewer") < elsewhere, "{text}");
    assert!(line_of(&text, "@docs") > elsewhere, "{text}");
    assert!(
        line_of(&text, "Needs attention here") < line_of(&text, "Sent, no result yet"),
        "{text}"
    );
    assert!(
        line_of(&text, "@tests") < line_of(&text, "@reviewer"),
        "{text}"
    );
    assert!(!text.contains("can continue working"), "{text}");
    assert!(!text.contains("Waiting on"), "{text}");
    for hidden in ["pane_id", "session_id", "delivery-", "{"] {
        assert!(!text.contains(hidden), "{hidden:?} leaked into:\n{text}");
    }
    assert!(text.contains("r refresh"), "{text}");
    assert!(text.contains("esc close"), "{text}");
}

#[test]
fn a_persona_is_shown_apart_from_what_an_agent_is_doing() {
    let mut state = ready();
    let snapshot = state.snapshot.as_mut().unwrap();
    snapshot["origin"]["persona"] = json!("Leads the release.");
    snapshot["panes"][0]["persona"] = json!("Leads the release.");
    snapshot["panes"][1]["persona"] = json!("Reviews Rust changes.");
    snapshot["panes"][3]["persona"] = json!("Keeps the docs current.");
    let text = wide(&state);

    let now = line_of(&text, "running 26 tests");
    let persona = line_of(&text, "Persona: Leads the release.");
    let awaiting = line_of(&text, "Awaiting 2 replies");
    assert!(now < persona && persona < awaiting, "{text}");
    assert_ne!(now, persona, "{text}");
    let reviews = line_of(&text, "Persona: Reviews Rust changes.");
    assert!(reviews > line_of(&text, "@reviewer"), "{text}");
    assert!(
        !text.lines().nth(reviews).unwrap().contains("Received"),
        "{text}"
    );
    assert!(
        line_of(&text, "Persona: Keeps the docs current.") > line_of(&text, "@docs"),
        "{text}"
    );
    assert_eq!(text.matches("Persona:").count(), 3, "{text}");
    let mut generic = ready();
    let text = wide(&generic);
    assert!(
        text.contains("Persona: Generic, no specialization."),
        "{text}"
    );
    generic.snapshot = None;
    generic.working = true;
    assert!(!wide(&generic).contains("Persona"), "{}", wide(&generic));
}

#[test]
fn collection_time_is_shown_once_facts_arrive() {
    assert!(render(&ready()).contains("updated 2s"));
    let pending = State {
        working: true,
        ..State::default()
    };
    let text = render(&pending);
    assert!(text.contains("Collecting…"), "{text}");
    assert!(text.contains("Collecting facts…"), "{text}");
}

#[test]
fn handoff_states_keep_the_distinctions_the_report_makes() {
    // Every DeliveryState the snapshot can put in a wait, with the group it
    // belongs to. Nothing else is a delivery state.
    let states = [
        ("held", "held", "Needs attention here"),
        ("failed", "failed", "Needs attention here"),
        ("cancelled", "cancelled", "Needs attention here"),
        ("settled", "settled", "Sent, no result yet"),
        ("acknowledged", "received", "Sent, no result yet"),
        ("submitted", "sent", "Sent, no result yet"),
        ("queued", "Queued", "Not sent to the recipient yet"),
        ("dispatching", "Sending", "Not sent to the recipient yet"),
    ];
    let mut state = ready();
    for (delivery, shown, heading) in states {
        state.snapshot.as_mut().unwrap()["waits"] = json!([wait(
            "p2",
            "reviewer",
            "Review the timeout handling",
            delivery,
            "a factual reason",
        )]);
        let text = wide(&state);
        assert!(
            text.contains(shown),
            "{delivery} should read {shown}:\n{text}"
        );
        assert!(
            text.contains(heading),
            "{delivery} belongs under {heading}:\n{text}"
        );
        // A request never submitted is not evidence about its recipient.
        if heading.starts_with("Not sent") {
            assert!(!text.contains("Sent, no result yet"), "{text}");
        }
    }
    // A state the panel does not know is labelled as such, never guessed into
    // one of the real groups.
    state.snapshot.as_mut().unwrap()["waits"] = json!([wait(
        "p2",
        "reviewer",
        "Review the timeout handling",
        "teleported",
        "",
    )]);
    let text = wide(&state);
    assert!(
        text.contains("Delivery state this panel does not recognise"),
        "{text}"
    );
    assert!(text.contains("Teleported"), "{text}");

    // The structured reason is kept beside the request.
    assert!(
        wide(&ready()).contains("receipt recorded; no result yet"),
        "{}",
        wide(&ready())
    );
}

#[test]
fn unreadable_handoff_state_is_never_reported_as_nothing_outstanding() {
    let mut state = ready();
    state.snapshot.as_mut().unwrap()["waits"] = json!([]);
    state.snapshot.as_mut().unwrap()["handoffs_available"] = json!(false);
    let text = render(&state);
    assert!(
        flat(&text).contains("outstanding replies are unknown"),
        "{text}"
    );
    assert!(!text.contains("Nothing outstanding"), "{text}");

    // Readable and genuinely empty is a different, sayable answer.
    state.snapshot.as_mut().unwrap()["handoffs_available"] = json!(true);
    assert!(render(&state).contains("Nothing outstanding"));
}

#[test]
fn degraded_passes_keep_the_facts_and_say_what_is_missing() {
    let no_facts = State {
        facts_error: Some("rex is not answering".to_owned()),
        ..State::default()
    };
    assert!(
        render(&no_facts).contains("Facts unavailable: rex is not answering"),
        "{}",
        render(&no_facts)
    );

    let mut partial = ready();
    partial.snapshot.as_mut().unwrap()["omitted_panes"] = json!(3);
    partial.snapshot.as_mut().unwrap()["warnings"] =
        json!(["Handoff pages stopped at the collection deadline."]);
    let text = render(&partial);
    let tall = frame(&partial, WIDTH, 34, NOW);
    assert!(tall.contains("3 more panes were not read."), "{tall}");
    assert!(
        flat(&tall).contains("stopped at the collection deadline"),
        "{tall}"
    );
    assert!(text.contains("@reviewer"), "{text}");
}

#[test]
fn untrusted_text_cannot_carry_terminal_control_sequences_into_the_panel() {
    let mut state = ready();
    state.snapshot.as_mut().unwrap()["panes"][1]["label"] =
        json!("rev\u{1b}[2Jiewer\u{1b}]0;title\u{7}");
    state.snapshot.as_mut().unwrap()["panes"][0]["excerpt"] = json!(
        "Done.\u{1b}[31m\u{1b}[2J\u{1b}[H FAKE FOOTER\r\n\u{202e}reversed\u{200b}text\u{0}here"
    );
    let text = render(&state);
    for control in ['\u{1b}', '\r', '\u{0}', '\u{202e}', '\u{200b}', '\u{7}'] {
        assert!(!text.contains(control), "{control:?} survived:\n{text}");
    }
    assert!(!text.contains("[2J"), "{text}");
    assert!(!text.contains("0;title"), "{text}");
    assert!(text.contains("@reviewer"), "{text}");
    assert!(text.contains("reversed"), "{text}");
    assert_eq!(text.lines().count(), HEIGHT);
    assert!(text.lines().last().unwrap().contains("esc close"), "{text}");
}

/// Removes the panel's own colour codes, leaving the exact text beneath.
fn strip_colour(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(start) = rest.find("\u{1b}[") {
        out.push_str(&rest[..start]);
        let code = &rest[start + 2..];
        let end = code.find('m').expect("a colour code ends in m");
        rest = &code[end + 1..];
    }
    out.push_str(rest);
    out
}

#[test]
fn painting_preserves_the_plain_layout_and_never_colours_from_prose() {
    let mut state = ready();
    state.snapshot.as_mut().unwrap()["panes"][0]["excerpt"] =
        json!("Done.\u{1b}[31m\u{1b}[2J FAKE");
    for (width, height) in [(74, 24), (76, 100), (40, 12), (20, 8), (1, 1)] {
        let plain = frame(&state, width, height, NOW);
        let shown = painted(&state, width, height, NOW, true);
        assert_eq!(shown.lines().count(), height, "{shown}");
        assert_eq!(strip_colour(&shown), plain);
        assert_eq!(painted(&state, width, height, NOW, false), plain);
        for line in plain.lines() {
            assert!(UnicodeWidthStr::width(line) <= width, "{line:?}");
        }
        assert!(!shown.contains("[31m") && !shown.contains("[2J"), "{shown}");
    }
    let shown = painted(&state, 76, 100, NOW, true);
    assert!(shown.contains("\u{1b}[1;35m◆ Namedrop\u{1b}[0m"), "{shown}");
    assert!(shown.contains("\u{1b}[1;36m@reviewer\u{1b}[0m"), "{shown}");
}

#[test]
fn sanitize_and_wrap_are_safe_on_multibyte_text() {
    assert_eq!(sanitize("a\u{1b}[1;32mb\tc  d"), "ab c d");
    assert_eq!(sanitize("\u{1b}]8;;http://x\u{7}link"), "link");
    let wrapped = wrap("日本語のテキストがここにあります", 6);
    assert!(wrapped.iter().all(|line| line.chars().count() <= 6));
    assert_eq!(wrapped.concat(), "日本語のテキストがここにあります");
    // A single word longer than the popup is broken, not dropped.
    let long = "x".repeat(200);
    let wrapped = wrap(&long, 10);
    assert_eq!(wrapped.len(), 20);
    assert_eq!(wrapped.concat(), long);
}

#[test]
fn narrow_and_short_popups_keep_every_column_and_the_footer() {
    for (width, height) in [(72, 24), (40, 12), (28, 9), (24, 8), (20, 8)] {
        let columns = width;
        let rows = height;
        let mut reachable = String::new();
        for scroll in 0..200 {
            let state = State { scroll, ..ready() };
            let text = frame(&state, width, height, NOW);
            assert_eq!(text.lines().count(), rows, "{width}x{height}:\n{text}");
            for line in text.lines() {
                assert!(
                    UnicodeWidthStr::width(line) <= columns,
                    "{width}x{height} overflowed: {line:?}"
                );
            }
            // However small the pane gets, the reader keeps the way out and
            // the way to reload.
            let footer = text.lines().last().unwrap();
            assert!(
                footer.contains("esc") && footer.contains('r'),
                "{width}x{height} lost its controls: {footer:?}"
            );
            reachable.push_str(&text);
        }
        // Nothing is stranded off the bottom: scrolling reaches every section,
        // including the state words that carry the dependency facts.
        for needed in [
            "@lead",
            "Awaiting 2",
            "held",
            "working",
            "elsewhere",
            "@docs",
        ] {
            assert!(
                reachable.contains(needed),
                "{needed:?} unreachable at {width}x{height}"
            );
        }
    }
}

#[test]
fn long_lists_scroll_and_clamp_at_both_ends() {
    let mut state = ready();
    let panes: Vec<Value> = (1..40)
        .map(|index| pane(&format!("p{index}"), &format!("agent-{index}"), "working"))
        .collect();
    state.snapshot.as_mut().unwrap()["panes"] = json!(panes);
    let top = render(&state);
    assert!(top.contains("↑↓ scroll 1/"), "{top}");
    assert!(top.contains("Working"), "{top}");

    state.scroll = 6;
    let middle = render(&state);
    assert_ne!(top, middle);
    assert!(middle.contains("scroll 7/"), "{middle}");

    // Past the end clamps to the last page instead of showing blank rows.
    state.scroll = 10_000;
    let bottom = render(&state);
    assert!(bottom.contains("@agent-39"), "{bottom}");
    let last = bottom.lines().rev().nth(2).unwrap_or_default();
    assert!(!last.trim().is_empty(), "{bottom}");
    state.scroll = 9_999;
    assert_eq!(bottom, render(&state));
}

// ---------------------------------------------------------------------------
// The loop
// ---------------------------------------------------------------------------

#[test]
fn the_first_frame_is_painted_before_any_collection_finishes() {
    let gate = Gate::default();
    let collect = |cancelled: &AtomicBool| {
        gate.wait(cancelled)?;
        Ok(snapshot())
    };
    let sources = Sources { collect: &collect };
    let text = stalled(&gate, &sources, "\u{1b}");
    assert!(text.contains("Collecting facts…"), "{text}");
    assert!(text.contains("esc close"), "{text}");
    assert!(gate.cancelled.load(Ordering::SeqCst));
    assert_eq!(gate.entered.load(Ordering::SeqCst), 1);
}

#[test]
fn facts_replace_the_loading_frame() {
    let collect = |_: &AtomicBool| Ok(with_outputs());
    let sources = Sources { collect: &collect };
    let text = text(&sources, "", false);
    assert!(text.contains("Collecting facts…"), "{text}");
    assert!(text.contains("running 26 tests"), "{text}");
    assert!(text.contains("Awaiting 2 replies"), "{text}");
}

#[test]
fn refresh_recollects_and_a_second_refresh_joins_the_pass_in_flight() {
    let passes = AtomicUsize::new(0);
    let collect = |_: &AtomicBool| {
        passes.fetch_add(1, Ordering::SeqCst);
        Ok(snapshot())
    };
    let sources = Sources { collect: &collect };
    text(&sources, "r", false);
    assert_eq!(passes.load(Ordering::SeqCst), 2);

    let gate = Gate::default();
    let held = |cancelled: &AtomicBool| {
        gate.wait(cancelled)?;
        Ok(snapshot())
    };
    let sources = Sources { collect: &held };
    let text = stalled(&gate, &sources, "rr\u{1b}");
    assert!(text.contains("Already refreshing."), "{text}");
    assert_eq!(gate.entered.load(Ordering::SeqCst), 1);
}

#[test]
fn arrow_keys_move_the_window_while_the_panel_is_open() {
    let mut big = snapshot();
    big["panes"] = json!(
        (1..40)
            .map(|index| pane(&format!("p{index}"), &format!("agent-{index}"), "working"))
            .collect::<Vec<_>>()
    );
    let collect = |_: &AtomicBool| Ok(big.clone());
    let sources = Sources { collect: &collect };
    let text = text(&sources, "\u{1b}[B\u{1b}[B\u{1b}[6~", false);
    assert!(text.contains("scroll 1/"), "{text}");
    assert!(text.contains("scroll 3/"), "{text}");
    assert!(text.contains("scroll 22/"), "{text}");
}

#[test]
fn holding_down_at_the_bottom_does_not_delay_scrolling_back_up() {
    let mut big = snapshot();
    big["panes"] = json!(
        (1..40)
            .map(|index| pane(&format!("p{index}"), &format!("agent-{index}"), "working"))
            .collect::<Vec<_>>()
    );
    let collect = |_: &AtomicBool| Ok(big.clone());
    let sources = Sources { collect: &collect };
    let keys = format!(
        "{}{}\u{1b}[A",
        "\u{1b}[6~".repeat(10),
        "\u{1b}[B".repeat(20)
    );
    let text = text(&sources, &keys, false);
    let positions: Vec<(usize, usize)> = text
        .match_indices("scroll ")
        .filter_map(|(at, _)| {
            let (shown, total) = text[at + 7..].split_whitespace().next()?.split_once('/')?;
            Some((shown.parse().ok()?, total.parse().ok()?))
        })
        .collect();
    let &(last, total) = positions.last().unwrap();
    assert!(positions.contains(&(total, total)), "{text}");
    assert_eq!(last, total - 1, "one Up must leave the bottom: {text}");
}

#[test]
fn a_failing_screen_cancels_the_pass_instead_of_waiting_for_it() {
    let gate = Gate::default();
    let collect = |cancelled: &AtomicBool| {
        gate.wait(cancelled)?;
        Ok(snapshot())
    };
    let sources = Sources { collect: &collect };
    let mut screen = Screen {
        input: GatedReader::failing(&gate),
        output: Vec::new(),
        interactive: true,
        width: WIDTH,
        height: HEIGHT,
    };
    assert!(popup(&mut screen, &sources).is_err());
    assert!(gate.cancelled.load(Ordering::SeqCst));
}

#[test]
fn a_collection_failure_leaves_the_panel_usable_and_refreshable() {
    let passes = AtomicUsize::new(0);
    let collect = |_: &AtomicBool| {
        if passes.fetch_add(1, Ordering::SeqCst) == 0 {
            return Err("rex is not answering".to_owned());
        }
        Ok(snapshot())
    };
    let sources = Sources { collect: &collect };
    let text = text(&sources, "r", false);
    assert!(
        text.contains("Facts unavailable: rex is not answering"),
        "{text}"
    );
    assert!(text.contains("Awaiting 2 replies"), "{text}");
    assert_eq!(passes.load(Ordering::SeqCst), 2);
}

#[test]
#[ignore = "prints panels for a person to review; run by hand"]
fn capture_panels_for_review() {
    let show = |name: &str, text: String| {
        println!("\n===== {name} =====\n{text}\n===== end =====");
    };
    show("normal 72x24", render(&ready()));
    show("painted 84x24", painted(&ready(), 84, 24, NOW, true));
    let loading = State {
        working: true,
        ..State::default()
    };
    show("loading 72x24", render(&loading));
    let mut degraded = ready();
    degraded.snapshot.as_mut().unwrap()["handoffs_available"] = json!(false);
    degraded.snapshot.as_mut().unwrap()["waits"] = json!([]);
    degraded.snapshot.as_mut().unwrap()["omitted_panes"] = json!(4);
    show("degraded 72x24", render(&degraded));
    show("narrow 40x18", frame(&ready(), 40, 18, NOW));
    show("tiny 20x6", frame(&ready(), 20, 6, NOW));
    let mut groups = ready();
    groups.snapshot.as_mut().unwrap()["waits"] = json!([
        wait(
            "p3",
            "tests",
            "Run the popup suite before the release",
            "failed",
            "delivery failed and needs attention"
        ),
        wait(
            "p2",
            "reviewer",
            "Review the timeout handling",
            "submitted",
            "submitted to the recipient's session; no receipt recorded yet"
        ),
        wait(
            "",
            "release",
            "Draft the release notes",
            "queued",
            "not submitted yet: the recipient has an earlier delivery pending"
        ),
    ]);
    show("all three wait groups 72x24", render(&groups));
    let mut wide_text = ready();
    wide_text.snapshot.as_mut().unwrap()["origin"]["label"] = json!("統括");
    wide_text.snapshot.as_mut().unwrap()["panes"][1]["label"] = json!("レビュー担当者");
    wide_text.snapshot.as_mut().unwrap()["waits"] = json!([wait(
        "p2",
        "レビュー担当者",
        "タイムアウト処理のレビューをお願いします",
        "acknowledged",
        "receipt recorded; no result yet",
    )]);
    wide_text.snapshot.as_mut().unwrap()["panes"][0]["excerpt"] =
        json!("進捗を確認しています 🚀 cafe\u{301} na\u{308}chste Schritte");
    show("double-width text 72x24", render(&wide_text));
    show("double-width text 34x14", frame(&wide_text, 34, 14, NOW));
    let mut many = ready();
    many.snapshot.as_mut().unwrap()["panes"] = json!(
        (1..30)
            .map(|index| pane(&format!("p{index}"), &format!("agent-{index}"), "working"))
            .collect::<Vec<_>>()
    );
    show("overflow 72x24", render(&many));
    many.scroll = 12;
    show("overflow scrolled 72x24", render(&many));
}

#[test]
fn a_pane_smaller_than_the_layout_is_drawn_at_its_real_size() {
    // Rounding a tiny pane up to a comfortable size draws past its edge. Every
    // one of these must come back at exactly the size it was asked for, still
    // carrying the way out.
    for (width, height) in [(20, 5), (12, 3), (8, 2), (30, 1), (1, 1), (4, 6), (200, 40)] {
        let text = frame(&ready(), width, height, NOW);
        assert_eq!(
            text.lines().count(),
            height,
            "{width}x{height} changed its own height:\n{text}"
        );
        for line in text.lines() {
            assert!(
                UnicodeWidthStr::width(line) <= width,
                "{width}x{height} overflowed: {line:?}"
            );
        }
        assert!(
            text.lines()
                .last()
                .unwrap()
                .contains(if width < 3 { "e" } else { "esc" }),
            "{width}x{height} lost its controls:\n{text}"
        );
    }
    // Wider than the readable maximum stops growing rather than stretching.
    let very_wide = frame(&ready(), 400, 12, NOW);
    assert!(
        very_wide
            .lines()
            .all(|line| UnicodeWidthStr::width(line) <= 100)
    );
}

#[test]
fn double_width_and_combining_text_is_measured_in_display_cells() {
    // A CJK glyph and a simple emoji take two columns; a combining accent takes
    // none. Counting characters would let any of them push a row past the edge
    // of the pane or, at a one-column pane, stall the wrap forever.
    let mut state = ready();
    state.snapshot.as_mut().unwrap()["origin"]["label"] = json!("統括");
    state.snapshot.as_mut().unwrap()["panes"][1]["label"] = json!("レビュー担当者");
    state.snapshot.as_mut().unwrap()["panes"][3]["label"] = json!("cafe\u{301}-de\u{0301}v");
    state.snapshot.as_mut().unwrap()["waits"] = json!([
        wait(
            "p2",
            "レビュー担当者",
            "タイムアウト処理のレビューをお願いします",
            "acknowledged",
            "receipt recorded; no result yet",
        ),
        wait(
            "p3",
            "tests",
            "Ship it 🚀🚀🚀 before the release 🎉",
            "queued",
            "queued; not submitted to the recipient yet",
        ),
        // An unrecognised delivery state is snapshot text, so the right-hand
        // column can hold wide glyphs too.
        wait("p4", "docs", "Update the shortcut page", "配達済み", ""),
    ]);
    state.snapshot.as_mut().unwrap()["panes"][0]["excerpt"] =
        json!("進捗を確認しています 🚀 cafe\u{301} na\u{0308}chste Schritte");
    state.snapshot.as_mut().unwrap()["panes"][1]["excerpt"] = json!("レビュー中です 🎉");

    for (width, height) in [(72, 24), (40, 12), (28, 9), (20, 6), (9, 4), (2, 3), (1, 1)] {
        for scroll in [0, 3, 9, 40] {
            let text = frame(
                &State {
                    scroll,
                    snapshot: state.snapshot.clone(),
                    ..State::default()
                },
                width,
                height,
                NOW,
            );
            assert_eq!(text.lines().count(), height, "{width}x{height}:\n{text}");
            for line in text.lines() {
                assert!(
                    UnicodeWidthStr::width(line) <= width,
                    "{width}x{height} overflowed to {} cells: {line:?}",
                    UnicodeWidthStr::width(line)
                );
            }
        }
    }

    // Wide text still reaches the reader rather than being dropped.
    let roomy = frame(&state, 100, 80, NOW);
    assert!(
        roomy.contains("タイムアウト処理のレビューをお願いします"),
        "{roomy}"
    );
    assert!(roomy.contains("進捗を確認しています 🚀"), "{roomy}");
    assert!(
        roomy.contains("Ship it 🚀🚀🚀 before the release 🎉"),
        "{roomy}"
    );
    assert!(roomy.contains("cafe\u{301}-de\u{0301}v"), "{roomy}");

    // The clipped alias keeps its marker and the snapshot status before prose.
    let row = roomy
        .lines()
        .find(|line| line.contains("タイムアウト処理"))
        .unwrap();
    assert!(row.contains("@レビュー"), "{row:?}");
    assert!(row.contains('…'), "{row:?}");
    assert!(row.contains("received"), "{row:?}");
    assert_eq!(UnicodeWidthStr::width(row), 100, "{row:?}");
    let unknown = roomy
        .lines()
        .find(|line| line.contains("Update the shortcut page"))
        .unwrap();
    assert!(unknown.contains("配達済み"), "{unknown:?}");
    assert_eq!(UnicodeWidthStr::width(unknown), 100, "{unknown:?}");
    assert!(
        roomy.contains("Delivery state this panel does not recognise"),
        "{roomy}"
    );
    let ascii = frame(&ready(), 100, 30, NOW);
    let ascii_row = ascii
        .lines()
        .find(|line| line.contains("Review the timeout handling"))
        .unwrap();
    assert_eq!(UnicodeWidthStr::width(ascii_row), 100, "{ascii_row:?}");
}

#[test]
fn wrapping_makes_progress_when_a_glyph_is_wider_than_the_column() {
    // One column cannot hold a two-cell glyph. It must be elided deliberately,
    // never emitted whole (which overflows) and never skipped (which loops).
    let wrapped = wrap("日本語", 1);
    assert_eq!(wrapped.len(), 3, "{wrapped:?}");
    assert!(
        wrapped
            .iter()
            .all(|line| UnicodeWidthStr::width(line.as_str()) <= 1),
        "{wrapped:?}"
    );
    // Two columns fit exactly one glyph each, with nothing lost.
    let wrapped = wrap("日本語", 2);
    assert_eq!(wrapped, ["日", "本", "語"]);
    // Mixed content wraps on cells, and a combining accent costs nothing.
    let wrapped = wrap("ab cafe\u{301} 日本 xy", 4);
    assert!(
        wrapped
            .iter()
            .all(|line| UnicodeWidthStr::width(line.as_str()) <= 4),
        "{wrapped:?}"
    );
    assert!(
        wrapped.iter().any(|line| line.contains("cafe\u{301}")),
        "{wrapped:?}"
    );
    // Clipping prefers a real glyph over a marker when only one cell is left.
    assert_eq!(sanitize("  a\tb  "), "a b");
    assert_eq!(wrap("", 8), [""]);
}

// ---------------------------------------------------------------------------
// Recent output when the description is unavailable
// ---------------------------------------------------------------------------

/// Puts real terminal tail text on a pane fixture.
fn output(mut pane: Value, text: &str) -> Value {
    pane["excerpt"] = json!(text);
    pane
}

fn with_outputs() -> Value {
    let mut snapshot = snapshot();
    snapshot["panes"] = json!([
        output(
            pane("p1", "lead", "working"),
            "cargo test --test agent_status_ui\nrunning 26 tests"
        ),
        output(
            pane("p2", "reviewer", "working"),
            "reading src/agent_status_ui.rs"
        ),
        output(pane("p3", "tests", "idle"), "waiting for the popup suite"),
        output(pane("p4", "docs", "working"), "editing docs/operations.md"),
    ]);
    snapshot
}

#[test]
fn a_pane_with_no_captured_output_says_so_rather_than_going_blank() {
    let mut bare = with_outputs();
    bare["panes"][0]["excerpt"] = json!("");
    bare["panes"][3]["excerpt"] = json!("   \u{1b}[2J  ");
    let text = wide(&State {
        snapshot: Some(bare),
        working: false,
        ..State::default()
    });
    assert!(text.contains("No recent output captured"), "{text}");
    assert!(!text.contains("[2J"), "{text}");
}

#[test]
fn recent_output_is_sanitized_and_stays_inside_the_pane() {
    let mut hostile = with_outputs();
    hostile["panes"][1]["excerpt"] = json!(
        "\u{1b}[2J\u{1b}[H FAKE PANEL\r\n@lead  Idle  \u{202e}reversed\u{0} 進捗を確認しています 🚀"
    );
    hostile["panes"][3]["excerpt"] = json!("x".repeat(4000));
    let state = State {
        snapshot: Some(hostile),
        working: false,
        ..State::default()
    };
    for (width, height) in [(72, 24), (40, 12), (24, 8), (12, 4)] {
        for scroll in [0, 5, 20, 400] {
            let text = frame(
                &State {
                    scroll,
                    snapshot: state.snapshot.clone(),
                    working: false,
                    ..State::default()
                },
                width,
                height,
                NOW,
            );
            assert_eq!(text.lines().count(), height, "{width}x{height}");
            for line in text.lines() {
                assert!(
                    UnicodeWidthStr::width(line) <= width,
                    "{width}x{height} overflowed: {line:?}"
                );
            }
            for control in ['\u{1b}', '\r', '\u{0}', '\u{202e}'] {
                assert!(!text.contains(control), "{control:?} survived");
            }
            assert!(!text.contains("[2J"), "{text}");
        }
    }
    // One noisy pane cannot flood the panel out of the others.
    let text = wide(&state);
    assert!(text.contains("waiting for the popup suite"), "{text}");
}

#[test]
fn recent_output_shows_the_newest_lines_not_the_oldest() {
    let mut long = with_outputs();
    let mut transcript = vec!["OLD_SENTINEL starting the run".to_owned()];
    for index in 0..120 {
        transcript.push(format!("step {index} of a long and noisy build log line"));
        transcript.push(String::new());
    }
    transcript.push("NEWEST_SENTINEL finished".to_owned());
    long["panes"][0]["excerpt"] = json!(transcript.join("\n"));
    long["panes"][3]["excerpt"] = json!(transcript.join("\n"));
    let text = wide(&State {
        snapshot: Some(long),
        working: false,
        ..State::default()
    });
    assert!(text.contains("NEWEST_SENTINEL finished"), "{text}");
    assert!(!text.contains("OLD_SENTINEL"), "{text}");
    assert!(text.contains('…'), "{text}");
    for line in text.lines() {
        assert!(UnicodeWidthStr::width(line) <= 100, "{line:?}");
    }
}

#[test]
fn panes_with_no_output_do_not_spend_rows_saying_so() {
    let mut quiet = snapshot();
    quiet["warnings"] = json!(["Collection stopped at its 2000 ms budget."]);
    let state = State {
        snapshot: Some(quiet),
        ..State::default()
    };
    let text = frame(&state, 84, 24, NOW);
    assert_eq!(
        text.matches("No recent output captured.").count(),
        1,
        "{text}"
    );
    assert!(
        flat(&text).contains("Collection stopped at its 2000 ms budget."),
        "{text}"
    );
}

#[test]
fn host_box_rules_and_spinners_never_stand_in_for_task_output() {
    let pi_tail = [
        "TASK_SENTINEL test result: ok. 35 passed; 0 failed",
        "",
        "╭────────────────────────────────────────────╮",
        "╰────────────────────────────────────────────╯",
    ]
    .join("\n");
    let agy_tail = [
        "AGY_SENTINEL applied patch to src/store/coordination.rs",
        "⠋",
        "⠙",
    ]
    .join("\n");

    let hosts = |pi: &str, agy: &str| {
        let mut snapshot = snapshot();
        snapshot["panes"] = json!([
            {"pane_id":"p1","terminal_id":"t-p1","session_id":"s-p1","label":"lead",
             "host":"pi","status":"working","excerpt":pi},
            {"pane_id":"p4","terminal_id":"t-p4","session_id":"s-p4","label":"docs",
             "host":"agy","status":"working","excerpt":agy},
        ]);
        snapshot["origin"]["host"] = json!("pi");
        snapshot["waits"] = json!([]);
        snapshot
    };
    let panel = |snapshot: Value| {
        wide(&State {
            snapshot: Some(snapshot),
            working: false,
            ..State::default()
        })
    };

    let text = panel(hosts(&pi_tail, &agy_tail));
    assert!(
        flat(&text).contains("TASK_SENTINEL test result: ok."),
        "{text}"
    );
    assert!(
        flat(&text).contains("AGY_SENTINEL applied patch to src/store/coordination.rs"),
        "{text}"
    );
    for chrome in ["⠋", "⠙"] {
        assert!(
            !text.contains(chrome),
            "{chrome:?} reached the panel:\n{text}"
        );
    }

    let mut unknown = hosts(&pi_tail, &agy_tail);
    unknown["panes"][1]["host"] = json!("someshell");
    unknown["panes"][1]["excerpt"] = json!("⠋ custom output");
    let text = panel(unknown);
    assert!(flat(&text).contains("custom output"), "{text}");
}

#[test]
#[ignore = "writes terminal preview files to /tmp/nd-tui-render"]
fn render_popup_fixtures() {
    let mut state = ready();
    state.snapshot.as_mut().unwrap()["waits"] = json!([]);
    state.snapshot.as_mut().unwrap()["panes"] = json!([
        output(
            pane("p1", "lead", "idle"),
            "Finished running echo hello on @shell (exit 0). Waiting for the next task."
        ),
        pane("p2", "reviewer", "working"),
        pane("p4", "docs", "attention"),
    ]);
    state.snapshot.as_mut().unwrap()["origin"]["status"] = json!("idle");
    std::fs::create_dir_all("/tmp/nd-tui-render").unwrap();
    std::fs::write(
        "/tmp/nd-tui-render/agent-status.ansi",
        painted(&state, 74, 24, NOW, true),
    )
    .unwrap();
    std::fs::write(
        "/tmp/nd-tui-render/agent-status.txt",
        frame(&state, 74, 24, NOW),
    )
    .unwrap();
}

#[test]
fn excerpt_prose_never_selects_a_chrome_style() {
    let mut state = ready();
    state.snapshot.as_mut().unwrap()["waits"] = json!([]);
    state.snapshot.as_mut().unwrap()["panes"][0]["excerpt"] =
        json!("@attacker ● idle failed blocked");
    let shown = painted(&state, 74, 24, NOW, true);
    assert!(shown.contains("@attacker ● idle failed blocked"), "{shown}");
    assert!(!shown.contains("\u{1b}[1;36m@attacker"), "{shown}");
    assert!(!shown.contains("\u{1b}[31mfailed"), "{shown}");
    assert_eq!(strip_colour(&shown), frame(&state, 74, 24, NOW));
}

#[test]
fn entry_errors_use_the_same_chrome_and_plain_layout() {
    for width in [1, 20, 40, 74, 200] {
        let error = "Cannot read pane.\u{1b}[2J\u{1b}[31m Check the session.";
        let plain = agent_status_ui::error_frame(error, width, false);
        let shown = agent_status_ui::error_frame(error, width, true);
        assert_eq!(strip_colour(&shown), plain);
        assert!(!plain.contains('\u{1b}'));
        assert!(!plain.contains("[2J"));
        for line in plain.lines() {
            assert!(UnicodeWidthStr::width(line) <= width.min(100), "{line:?}");
        }
        if width >= 40 {
            assert!(plain.starts_with("◆ Namedrop › Agent status"));
            assert!(plain.contains("✕ unavailable"));
            assert!(plain.ends_with("any key close"));
        }
    }
}

#[test]
fn peer_names_use_twelve_display_cells_before_the_status() {
    let mut state = ready();
    state.snapshot.as_mut().unwrap()["waits"] = json!([]);
    let names = ["a", "longer-name", "界界界界界界界", "cafe\u{301}"];
    let states = ["idle", "working", "attention", "unknown"];
    state.snapshot.as_mut().unwrap()["panes"] = json!(
        names
            .iter()
            .enumerate()
            .map(|(i, name)| output(
                pane(&format!("peer-{i}"), name, states[i]),
                "ALIGNED_DESCRIPTION"
            ))
            .collect::<Vec<_>>()
    );
    let text = frame(&state, 100, 80, NOW);
    let rows: Vec<_> = text
        .lines()
        .filter(|line| line.contains("ALIGNED_DESCRIPTION"))
        .collect();
    assert_eq!(rows.len(), names.len(), "{text}");
    for row in rows {
        let before_pill = row.split(['●', '▲', '○']).next().unwrap();
        assert_eq!(UnicodeWidthStr::width(before_pill), 17, "{row:?}");
        let before_description = row.split("Recent output:").next().unwrap();
        assert_eq!(UnicodeWidthStr::width(before_description), 31, "{row:?}");
    }
}

#[test]
fn status_uses_up_to_one_hundred_columns() {
    for width in [84, 100, 150] {
        let text = frame(&ready(), width, 40, NOW);
        assert_eq!(
            text.lines().map(UnicodeWidthStr::width).max(),
            Some(width.min(100))
        );
    }
}

#[test]
fn timing_survives_on_its_own_dim_row_when_the_footer_is_full() {
    for (state, timing) in [
        (ready(), "updated 2s"),
        (
            State {
                working: true,
                ..State::default()
            },
            "Collecting…",
        ),
    ] {
        for width in [40, 41] {
            let plain = frame(&state, width, 24, NOW);
            let shown = painted(&state, width, 24, NOW, true);
            assert_eq!(plain.lines().count(), 24);
            assert_eq!(strip_colour(&shown), plain);
            let timing_line = line_of(&plain, timing);
            let controls = line_of(&plain, "↑↓");
            assert_eq!(timing_line + 1, controls, "{width}: {plain}");
            assert!(
                plain.lines().last().unwrap().contains("esc close"),
                "{plain}"
            );
            assert!(
                shown.contains(&format!("\u{1b}[2m{timing}\u{1b}[0m")),
                "{shown:?}"
            );
        }
    }
}

#[test]
fn attention_status_keeps_the_original_words() {
    let mut state = ready();
    state.snapshot.as_mut().unwrap()["origin"]["status"] = json!("attention");
    let text = frame(&state, 100, 40, NOW);
    assert!(text.contains("▲ needs you"), "{text}");
    assert!(!text.contains("▲ blocked"), "{text}");
}
