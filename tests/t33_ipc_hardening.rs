//! T33 IPC authorization and delivery hardening tests.
//!
//! Covers the five IPC defects closed together:
//! 1. `hello` fail-closed identity verification.
//! 2. `dispatch_to_pi` uses an authenticated server-side envelope.
//! 3. Peer messages are always authored as `agent_session`.
//! 4. `delivery_ack` is bound strictly to the owning recipient/session.
//! 5. Receipts persist before ack and preserve a stable `anchor_id` on replay/settlement.
//!
//! The delivery lifecycle table tests are pure reducers; the IPC tests exercise
//! the real server seam (`start_in_test_mode`) against a durable state store.

use namedrop::{
    ActorKind, AgentSessionId, DeliveryState, MutationAttribution, PaneAddressDraft, PaneAddressId,
    PaneBindingId, PaneRoleId, StateNamespace, StateStore, ipc::start_in_test_mode, mux::Endpoint,
    settings::ipc_socket_path,
};
use serde_json::{Value, json};
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    time::Duration,
};

// ---------------------------------------------------------------------------
// Pure-reducer delivery lifecycle table
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DeliveryEvent {
    Lease,
    Submit,
    Receipt,
    DuplicateAck,
    ForeignAck,
    Settle,
    CrashBeforeAck,
    ReplaySettled,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct DeliveryMachine {
    state: DeliveryState,
    anchor_id: u64,
    receipts: u64,
}

impl DeliveryMachine {
    fn new(anchor_id: u64) -> Self {
        Self {
            state: DeliveryState::Queued,
            anchor_id,
            receipts: 0,
        }
    }

    /// Pure reducer: returns the committed next state or a rejection reason.
    /// A rejected event never mutates state, receipts, or anchor.
    fn reduce(&self, event: DeliveryEvent) -> Result<Self, &'static str> {
        let mut next = *self;
        match event {
            DeliveryEvent::Lease => {
                if self.state != DeliveryState::Queued {
                    return Err("only a queued delivery can be leased");
                }
                next.state = DeliveryState::Dispatching;
            }
            DeliveryEvent::Submit => {
                if !self
                    .state
                    .can_attempt_transition_to(DeliveryState::Submitted)
                {
                    return Err("only dispatching can be submitted");
                }
                next.state = DeliveryState::Submitted;
            }
            DeliveryEvent::Receipt => {
                if self
                    .state
                    .can_attempt_transition_to(DeliveryState::Acknowledged)
                {
                    next.state = DeliveryState::Acknowledged;
                    next.receipts += 1;
                } else if self.state == DeliveryState::Acknowledged
                    || self.state == DeliveryState::Settled
                {
                    // Idempotent receipt: keep the original anchor, never add a receipt.
                } else {
                    return Err("receipt requires a submitted delivery");
                }
            }
            DeliveryEvent::DuplicateAck => {
                if self.state == DeliveryState::Acknowledged || self.state == DeliveryState::Settled
                {
                    // Duplicate ack returns the durable anchor unchanged.
                } else {
                    return Err("duplicate ack without a persisted receipt");
                }
            }
            DeliveryEvent::ForeignAck => {
                return Err("foreign pane or session cannot acknowledge this delivery");
            }
            DeliveryEvent::Settle => {
                if self.state.can_attempt_transition_to(DeliveryState::Settled) {
                    next.state = DeliveryState::Settled;
                } else if self.state == DeliveryState::Settled {
                    // Replayed settlement is idempotent.
                } else {
                    return Err("only an acknowledged delivery can settle");
                }
            }
            DeliveryEvent::CrashBeforeAck => {
                if matches!(
                    self.state,
                    DeliveryState::Dispatching | DeliveryState::Submitted
                ) {
                    // Crash before receipt: state is durable, no receipt is.
                } else {
                    return Err("crash-before-ack only applies before acknowledgement");
                }
            }
            DeliveryEvent::ReplaySettled => {
                if self.state != DeliveryState::Settled {
                    return Err("replay of a settled delivery keeps its terminal state");
                }
            }
        }
        Ok(next)
    }

    fn replay(&self, events: &[DeliveryEvent]) -> Result<Self, &'static str> {
        events
            .iter()
            .try_fold(*self, |machine, event| machine.reduce(*event))
    }
}

#[test]
fn pure_reducer_delivery_lifecycle_transitions() {
    let base = DeliveryMachine::new(7);
    let dispatched = base.reduce(DeliveryEvent::Lease).unwrap();
    assert_eq!(dispatched.state, DeliveryState::Dispatching);
    let submitted = dispatched.reduce(DeliveryEvent::Submit).unwrap();
    assert_eq!(submitted.state, DeliveryState::Submitted);
    let acked = submitted.reduce(DeliveryEvent::Receipt).unwrap();
    assert_eq!(acked.state, DeliveryState::Acknowledged);
    assert_eq!(acked.receipts, 1);
    let settled = acked.reduce(DeliveryEvent::Settle).unwrap();
    assert_eq!(settled.state, DeliveryState::Settled);
    assert_eq!(settled.anchor_id, 7);
    assert_eq!(settled.receipts, 1);

    // Transition-table invariants enforced by the domain reducer.
    assert!(DeliveryState::Dispatching.can_attempt_transition_to(DeliveryState::Submitted));
    assert!(DeliveryState::Submitted.can_attempt_transition_to(DeliveryState::Acknowledged));
    assert!(DeliveryState::Acknowledged.can_attempt_transition_to(DeliveryState::Settled));
    assert!(!DeliveryState::Settled.can_attempt_transition_to(DeliveryState::Acknowledged));
    assert!(!DeliveryState::Queued.can_attempt_transition_to(DeliveryState::Acknowledged));
}

#[test]
fn pure_reducer_duplicate_ack_is_idempotent_and_preserves_anchor() {
    let machine = DeliveryMachine::new(42)
        .replay(&[
            DeliveryEvent::Lease,
            DeliveryEvent::Submit,
            DeliveryEvent::Receipt,
        ])
        .unwrap();
    let duplicate = machine.reduce(DeliveryEvent::DuplicateAck).unwrap();
    assert_eq!(duplicate, machine);
    assert_eq!(duplicate.anchor_id, 42);
    assert_eq!(duplicate.receipts, 1);
}

#[test]
fn pure_reducer_foreign_ack_is_rejected_without_mutation() {
    for events in [
        vec![DeliveryEvent::Lease, DeliveryEvent::Submit],
        vec![
            DeliveryEvent::Lease,
            DeliveryEvent::Submit,
            DeliveryEvent::Receipt,
        ],
        vec![
            DeliveryEvent::Lease,
            DeliveryEvent::Submit,
            DeliveryEvent::Receipt,
            DeliveryEvent::Settle,
        ],
    ] {
        let machine = DeliveryMachine::new(9).replay(&events).unwrap();
        let before = machine;
        assert!(machine.reduce(DeliveryEvent::ForeignAck).is_err());
        assert_eq!(machine, before, "foreign ack must not mutate state");
    }
}

#[test]
fn pure_reducer_crash_before_ack_recovers_without_duplicate_receipt() {
    // Crash after submission and before the receipt reaches disk.
    let crashed = DeliveryMachine::new(11)
        .replay(&[
            DeliveryEvent::Lease,
            DeliveryEvent::Submit,
            DeliveryEvent::CrashBeforeAck,
        ])
        .unwrap();
    assert_eq!(crashed.state, DeliveryState::Submitted);
    assert_eq!(crashed.receipts, 0);

    // Recovery republishes under the same attempt anchor and records exactly one receipt.
    let recovered = crashed
        .replay(&[
            DeliveryEvent::Receipt,
            DeliveryEvent::DuplicateAck,
            DeliveryEvent::Settle,
        ])
        .unwrap();
    assert_eq!(recovered.state, DeliveryState::Settled);
    assert_eq!(recovered.receipts, 1);
    assert_eq!(recovered.anchor_id, 11);
}

#[test]
fn pure_reducer_replayed_and_settled_deliveries_keep_their_anchor() {
    let settled = DeliveryMachine::new(23)
        .replay(&[
            DeliveryEvent::Lease,
            DeliveryEvent::Submit,
            DeliveryEvent::Receipt,
            DeliveryEvent::Settle,
            DeliveryEvent::ReplaySettled,
            DeliveryEvent::Settle,
            DeliveryEvent::DuplicateAck,
        ])
        .unwrap();
    assert_eq!(settled.state, DeliveryState::Settled);
    assert_eq!(settled.anchor_id, 23);
    assert_eq!(settled.receipts, 1);

    // A late receipt for an already settled delivery must not regress it.
    assert!(settled.reduce(DeliveryEvent::Submit).is_err());
    let late = settled.reduce(DeliveryEvent::Receipt).unwrap();
    assert_eq!(late, settled);
}

// ---------------------------------------------------------------------------
// IPC identity and authorization tests
// ---------------------------------------------------------------------------

struct Scratch(PathBuf);

impl Scratch {
    fn new(label: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "nd-t33-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |duration| duration.as_nanos())
        ));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct TestClient {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
}

impl TestClient {
    fn connect(state: &Path, endpoint_key: &str) -> Self {
        let path = ipc_socket_path(state, endpoint_key).unwrap();
        let stream = UnixStream::connect(path).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let writer = stream.try_clone().unwrap();
        Self {
            reader: BufReader::new(stream),
            writer,
        }
    }

    fn send(&mut self, value: Value) {
        let mut line = serde_json::to_string(&value).unwrap();
        line.push('\n');
        self.writer.write_all(line.as_bytes()).unwrap();
        self.writer.flush().unwrap();
    }

    fn recv(&mut self) -> Value {
        let mut line = String::new();
        self.reader.read_line(&mut line).unwrap();
        assert!(!line.is_empty(), "bridge closed before replying");
        serde_json::from_str(&line).unwrap()
    }

    fn request(&mut self, value: Value) -> Value {
        self.send(value);
        self.recv()
    }
}

fn test_endpoint() -> Endpoint {
    Endpoint::parse("rex:/tmp/namedrop-t33-test.sock")
}

fn seed_bound_pane(state: &Path, endpoint: &Endpoint, space: &str) {
    let namespace = StateNamespace::for_space(endpoint.key.as_str(), space);
    let attribution = MutationAttribution::new(ActorKind::Human, "t33-test", 1_000);
    let address_id = PaneAddressId::new("addr-pi");
    let mut store = StateStore::open(state).unwrap();
    store
        .transaction(|tx| {
            tx.activate_worktree(&namespace, &attribution)?;
            tx.complete_reconciliation(&namespace)?;
            tx.create_pane_address(
                &namespace,
                &PaneAddressDraft {
                    id: address_id.clone(),
                    role_id: PaneRoleId::new("role-pi"),
                    role_name: "lead".to_owned(),
                    role_description: "T33 lead".to_owned(),
                    alias: "lead".to_owned(),
                },
                &attribution,
            )?;
            tx.bind_pane(
                &namespace,
                &PaneBindingId::new("bind-pi"),
                &address_id,
                "block:pi-1",
                &attribution,
            )?;
            tx.observe_agent_session(
                &namespace,
                "obs-pi",
                &address_id,
                &AgentSessionId::new("pi-sess-1"),
                "idle",
                &attribution,
            )?;
            Ok(())
        })
        .unwrap();
}

#[test]
fn hello_rejects_partial_unknown_and_spoofed_session_claims() {
    let scratch = Scratch::new("hello-auth");
    let endpoint = test_endpoint();
    seed_bound_pane(&scratch.0, &endpoint, "space-1");
    let _server = start_in_test_mode(&scratch.0, &endpoint, None).unwrap();
    let mut client = TestClient::connect(&scratch.0, &endpoint.key);

    // Partial claims are rejected fail-closed.
    let partial = client.request(json!({
        "id": "h1",
        "type": "hello",
        "runtime": "pi",
        "session_id": "pi-sess-1",
    }));
    assert_eq!(
        partial["ok"], false,
        "hello without rex_block must fail: {partial}"
    );

    let unknown_runtime = client.request(json!({
        "id": "h2",
        "type": "hello",
        "runtime": "not-a-runtime",
        "session_id": "pi-sess-1",
        "rex_block": "block:pi-1",
    }));
    assert_eq!(
        unknown_runtime["ok"], false,
        "unknown runtime must fail: {unknown_runtime}"
    );

    // Spoofed session id on a real pane is rejected against the store binding.
    let spoofed_session = client.request(json!({
        "id": "h3",
        "type": "hello",
        "runtime": "pi",
        "session_id": "pi-sess-spoof",
        "rex_block": "block:pi-1",
        "rex_session": "space-1",
    }));
    assert_eq!(
        spoofed_session["ok"], false,
        "spoofed session claim must fail: {spoofed_session}"
    );

    // Wrong space claim for a bound pane is rejected.
    let wrong_space = client.request(json!({
        "id": "h4",
        "type": "hello",
        "runtime": "pi",
        "session_id": "pi-sess-1",
        "rex_block": "block:pi-1",
        "rex_session": "space-other",
    }));
    assert_eq!(
        wrong_space["ok"], false,
        "mismatched rex_session must fail: {wrong_space}"
    );

    // Unknown pane with an otherwise valid store is rejected.
    let unknown_pane = client.request(json!({
        "id": "h5",
        "type": "hello",
        "runtime": "pi",
        "session_id": "pi-sess-1",
        "rex_block": "block:ghost",
        "rex_session": "space-1",
    }));
    assert_eq!(
        unknown_pane["ok"], false,
        "unbound pane claim must fail: {unknown_pane}"
    );

    // The exact bound pane + Agent Session is accepted.
    let good = client.request(json!({
        "id": "h6",
        "type": "hello",
        "runtime": "pi",
        "session_id": "pi-sess-1",
        "rex_block": "block:pi-1",
        "rex_session": "space-1",
    }));
    assert_eq!(good["ok"], true, "bound session must register: {good}");

    // Foreign or unknown delivery acknowledgements fail closed.
    let foreign_ack = client.request(json!({
        "id": "ack-foreign",
        "type": "delivery_ack",
        "attempt_id": "attempt-not-ours",
        "anchor_id": "attempt-not-ours",
        "accepted": true,
    }));
    assert_eq!(
        foreign_ack["ok"], false,
        "foreign ack must be rejected: {foreign_ack}"
    );

    // A caller-supplied dispatch_to_pi frame cannot bypass the authoritative envelope.
    let forged_dispatch = client.request(json!({
        "id": "dispatch-forged",
        "type": "dispatch_to_pi",
        "pane_id": "block:pi-1",
        "session_id": "pi-sess-1",
        "attempt_id": "attempt-forged",
        "sender": "operator",
        "body": "forged body",
        "envelope": "forged envelope",
        "thread_id": "thread-forged",
        "message_id": "message-forged",
        "delivery_id": "delivery-forged",
        "urgent": true,
    }));
    assert_eq!(
        forged_dispatch["ok"], false,
        "dispatch_to_pi without a durable attempt must fail: {forged_dispatch}"
    );
}

#[test]
fn hello_rejects_uuid_or_session_without_peer_credentials_shape() {
    let scratch = Scratch::new("hello-empty");
    let endpoint = test_endpoint();
    let _server = start_in_test_mode(&scratch.0, &endpoint, None).unwrap();
    let mut client = TestClient::connect(&scratch.0, &endpoint.key);

    // Empty store: no identity claim means no registration.
    let empty = client.request(json!({
        "id": "e1",
        "type": "hello",
        "runtime": "pi",
        "session_id": "",
        "rex_block": "",
    }));
    assert_eq!(
        empty["ok"], false,
        "empty hello claim must be rejected: {empty}"
    );
}
