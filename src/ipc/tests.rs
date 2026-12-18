use super::*;
use crate::{
    AgentRuntime, DeliveryState, LeaseDraft, PaneAddressDraft, PaneAddressId, PaneBindingId,
    PaneRoleId, agy_hook::take_urgent_deliveries, mux::fake::FakeMux,
};
use std::sync::atomic::AtomicU64;
use std::time::Instant;

static NEXT_TEST_STATE: AtomicU64 = AtomicU64::new(0);

struct TestState(PathBuf);

impl TestState {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "nd-ipc-{}-{}",
            std::process::id(),
            NEXT_TEST_STATE.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TestState {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct TestClient {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
}

impl TestClient {
    fn connect(state: &Path) -> Self {
        Self::connect_to(state, &test_endpoint().key)
    }

    fn connect_to(state: &Path, endpoint_key: &str) -> Self {
        let stream = UnixStream::connect(ipc_socket_path(state, endpoint_key).unwrap()).unwrap();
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

    fn send_raw(&mut self, line: &str) {
        self.writer.write_all(line.as_bytes()).unwrap();
        self.writer.flush().unwrap();
    }

    fn send_json(&mut self, value: &Value) {
        let mut line = serde_json::to_string(value).unwrap();
        line.push('\n');
        self.send_raw(&line);
    }

    fn recv_json(&mut self) -> Value {
        let line = read_bounded_line(&mut self.reader, MAX_LINE_BYTES)
            .unwrap()
            .expect("expected NDJSON line");
        serde_json::from_str(&line).unwrap()
    }
}

fn test_endpoint() -> Endpoint {
    Endpoint::parse("rex:/tmp/namedrop-ipc-test.sock")
}

fn sample_delivery(
    pane_id: &str,
    session_id: &str,
    attempt_id: &str,
    urgent: bool,
) -> PiDeliveryRequest {
    PiDeliveryRequest {
        pane_id: pane_id.to_owned(),
        session_id: session_id.to_owned(),
        attempt_id: attempt_id.to_owned(),
        delivery_id: "delivery-1".to_owned(),
        message_id: "message-1".to_owned(),
        thread_id: "thread-1".to_owned(),
        sender: "alice".to_owned(),
        body: "please review".to_owned(),
        envelope: r#"{"control":{"attempt_id":"attempt-1"}}"#.to_owned(),
        urgent,
    }
}

struct ToolsFixture {
    _root: TestState,
    state: PathBuf,
    repo: PathBuf,
    endpoint_str: &'static str,
    space_id: &'static str,
    ns: StateNamespace,
    store: StateStore,
    mux: FakeMux,
    _server: ServerHandle,
    pi: TestClient,
    peer: TestClient,
    pushed_attempts: Vec<String>,
}

impl ToolsFixture {
    fn new() -> Self {
        Self::build(false)
    }

    fn with_git_repo() -> Self {
        Self::build(true)
    }

    fn build(init_git: bool) -> Self {
        let root = TestState::new();
        let state = root.0.join("state");
        let repo = root.0.join("repo");
        let home = root.0.join("home");
        fs::create_dir_all(&state).unwrap();
        fs::create_dir_all(&repo).unwrap();
        fs::create_dir_all(&home).unwrap();

        if init_git {
            fs::write(repo.join("notes.txt"), "hello context\n").unwrap();
            let run_git = |args: &[&str]| {
                let status = std::process::Command::new("git")
                    .args(args)
                    .current_dir(&repo)
                    .env_remove("GIT_DIR")
                    .env_remove("GIT_WORK_TREE")
                    .output()
                    .expect("git invocation");
                assert!(
                    status.status.success(),
                    "git {:?} failed: {}",
                    args,
                    String::from_utf8_lossy(&status.stderr)
                );
            };
            run_git(&["init", "-q"]);
            run_git(&["config", "user.email", "test@example.com"]);
            run_git(&["config", "user.name", "Test User"]);
            run_git(&["add", "notes.txt"]);
            run_git(&["commit", "-q", "-m", "init"]);
            fs::write(repo.join("notes.txt"), "hello context\nline 2\n").unwrap();
        }

        let endpoint_str = "rex:/tmp/namedrop-ipc-tools-test.sock";
        let space_id = "space-1";
        let endpoint = Endpoint::parse(endpoint_str);
        let fake = FakeMux::world()
            .endpoint(endpoint_str)
            .space(space_id)
            .checkout(&repo)
            .pane("pane-pi")
            .pi()
            .session("pi-sess-1")
            .idle()
            .pane("pane-peer")
            .agy()
            .session("agy-sess-2")
            .idle()
            .pane("pane-extra")
            .pi()
            .session("pi-sess-3")
            .idle()
            .build();
        let mux: Arc<dyn Mux> = Arc::new(fake.clone());

        let ns = StateNamespace::for_space(endpoint_str, space_id);
        let attr = MutationAttribution::new(ActorKind::Human, "test", 1_000);
        let mut store = StateStore::open(&state).unwrap();
        store
            .transaction(|tx| {
                tx.activate_worktree(&ns, &attr)?;
                tx.complete_reconciliation(&ns)?;
                for (addr_id, role_id, alias, pane, session, runtime) in [
                    (
                        "addr-pi",
                        "role-pi",
                        "lead",
                        "pane-pi",
                        "pi-sess-1",
                        AgentRuntime::Pi,
                    ),
                    (
                        "addr-peer",
                        "role-peer",
                        "reviewer",
                        "pane-peer",
                        "agy-sess-2",
                        AgentRuntime::Agy,
                    ),
                ] {
                    let id = PaneAddressId::new(addr_id);
                    let sess = AgentSessionId::new(session);
                    tx.create_pane_address(
                        &ns,
                        &PaneAddressDraft {
                            id: id.clone(),
                            role_id: PaneRoleId::new(role_id),
                            role_name: alias.to_owned(),
                            role_description: format!("Role {alias}"),
                            alias: alias.to_owned(),
                        },
                        &attr,
                    )?;
                    tx.bind_pane(
                        &ns,
                        &PaneBindingId::new(format!("bind-{addr_id}")),
                        &id,
                        pane,
                        &attr,
                    )?;
                    tx.observe_agent_session(
                        &ns,
                        &format!("obs-{addr_id}"),
                        &id,
                        &sess,
                        "idle",
                        &attr,
                    )?;
                    let challenge = tx.issue_integration_challenge(
                        &ns,
                        &format!("reg-{addr_id}"),
                        &id,
                        runtime,
                        &format!("nonce-{addr_id}"),
                        &attr,
                    )?;
                    tx.complete_integration_registration(
                        &ns,
                        &id,
                        &sess,
                        runtime,
                        crate::INTEGRATION_PROTOCOL_VERSION,
                        &challenge.nonce,
                        crate::complete_capability_profile(),
                        &attr,
                    )?;
                }
                Ok(())
            })
            .unwrap();

        let server = start_inner(
            &state,
            &endpoint,
            Some(mux),
            Some(home),
            IdentityPolicy::StoreBound,
        )
        .unwrap();
        let pi = connect_hello(
            &state,
            endpoint_str,
            &repo,
            "h-pi",
            "pi-sess-1",
            "pane-pi",
            space_id,
        );
        let peer = connect_hello(
            &state,
            endpoint_str,
            &repo,
            "h-peer",
            "agy-sess-2",
            "pane-peer",
            space_id,
        );

        Self {
            _root: root,
            state,
            repo,
            endpoint_str,
            space_id,
            ns,
            store,
            mux: fake,
            _server: server,
            pi,
            peer,
            pushed_attempts: Vec::new(),
        }
    }

    fn lease_next(&mut self, addr_id: &str, attempt_name: &str, ts: u64) -> String {
        self.lease_next_with_state(addr_id, attempt_name, ts, false)
            .expect("queued candidate")
            .0
    }

    fn lease_next_settled(&mut self, addr_id: &str, attempt_name: &str, ts: u64) -> String {
        self.lease_next_with_state(addr_id, attempt_name, ts, true)
            .expect("queued candidate")
            .0
    }

    /// Leases the next queued delivery and leaves the attempt in `Dispatching`,
    /// the state a real bridge holds while pushing to `pi`.
    fn lease_next_dispatching(&mut self, addr_id: &str, attempt_name: &str, ts: u64) -> String {
        let ns = &self.ns;
        self.store
            .transaction(|tx| {
                let Some(candidate) = tx.dispatch_candidate(ns, &PaneAddressId::new(addr_id))?
                else {
                    return Ok(None);
                };
                let attr = MutationAttribution::new(ActorKind::Plugin, "test", ts);
                let lease = LeaseDraft {
                    attempt_id: DeliveryAttemptId::new(attempt_name),
                    binding_id: candidate.binding_id,
                    agent_session_id: candidate.agent_session_id,
                    retry_of_attempt_id: None,
                    owner: "test".to_owned(),
                    acquired_at_ms: ts,
                    expires_at_ms: ts + 30_000,
                };
                let leased = tx
                    .lease_mailbox_head(ns, &PaneAddressId::new(addr_id), &lease, &attr)?
                    .expect("leased");
                Ok(Some(leased.attempt_id.as_str().to_owned()))
            })
            .unwrap()
            .expect("queued candidate")
    }

    fn lease_next_with_state(
        &mut self,
        addr_id: &str,
        attempt_name: &str,
        ts: u64,
        mark_settled: bool,
    ) -> Option<(String, String)> {
        let ns = &self.ns;
        self.store
            .transaction(|tx| {
                let Some(candidate) = tx.dispatch_candidate(ns, &PaneAddressId::new(addr_id))?
                else {
                    return Ok(None);
                };
                let attr = MutationAttribution::new(ActorKind::Plugin, "test", ts);
                let lease = LeaseDraft {
                    attempt_id: DeliveryAttemptId::new(attempt_name),
                    binding_id: candidate.binding_id,
                    agent_session_id: candidate.agent_session_id,
                    retry_of_attempt_id: None,
                    owner: "test".to_owned(),
                    acquired_at_ms: ts,
                    expires_at_ms: ts + 30_000,
                };
                let leased = tx
                    .lease_mailbox_head(ns, &PaneAddressId::new(addr_id), &lease, &attr)?
                    .expect("leased");
                tx.transition_delivery_attempt(
                    ns,
                    &leased.attempt_id,
                    DeliveryState::Submitted,
                    &attr,
                )?;
                tx.ensure_delivery_attempt_acknowledged(
                    ns,
                    &leased.attempt_id,
                    &leased.agent_session_id,
                    &attr,
                )?;
                if mark_settled {
                    tx.transition_delivery_attempt(
                        ns,
                        &leased.attempt_id,
                        DeliveryState::Settled,
                        &attr,
                    )?;
                }
                Ok(Some((
                    leased.attempt_id.as_str().to_owned(),
                    candidate.message_id.as_str().to_owned(),
                )))
            })
            .unwrap()
    }

    fn outstanding_attempts(&mut self, addr_id: &str, session_id: &str) -> Vec<String> {
        let ns = &self.ns;
        self.store
            .transaction(|tx| {
                tx.outstanding_delivery_attempts(
                    ns,
                    &PaneAddressId::new(addr_id),
                    &AgentSessionId::new(session_id),
                )
            })
            .unwrap()
            .into_iter()
            .map(|id| id.as_str().to_owned())
            .collect()
    }
}

fn connect_hello(
    state: &Path,
    endpoint_key: &str,
    repo: &Path,
    id: &str,
    session_id: &str,
    rex_block: &str,
    rex_session: &str,
) -> TestClient {
    let mut client = TestClient::connect_to(state, endpoint_key);
    client.send_json(&json!({
        "id": id,
        "type": "hello",
        "runtime": "pi",
        "session_id": session_id,
        "rex_block": rex_block,
        "rex_session": rex_session,
        "cwd": repo,
        "state": "idle",
    }));
    assert_eq!(client.recv_json()["ok"], true);
    client
}

fn recv_id(client: &mut TestClient, pushed_attempts: &mut Vec<String>, id: &str) -> Value {
    loop {
        let frame = client.recv_json();
        if frame.get("id").and_then(Value::as_str) == Some(id) {
            return frame;
        }
        if frame.get("event").and_then(Value::as_str) == Some("push_delivery")
            && let Some(aid) = frame.get("attempt_id").and_then(Value::as_str)
        {
            pushed_attempts.push(aid.to_owned());
            client.send_json(&json!({
                "id": format!("ack-{aid}"),
                "type": "delivery_ack",
                "attempt_id": aid,
                "anchor_id": frame.get("anchor_id").and_then(Value::as_str).unwrap_or(aid),
                "accepted": true,
            }));
            continue;
        }
        if frame
            .get("id")
            .and_then(Value::as_str)
            .is_some_and(|ack_id| ack_id.starts_with("ack-"))
        {
            assert_eq!(frame["ok"], true, "delivery_ack failed: {frame}");
            continue;
        }
        assert!(
            frame.get("event").is_some(),
            "unexpected frame while awaiting {id}: {frame}"
        );
    }
}

fn call_tool(
    client: &mut TestClient,
    pushed_attempts: &mut Vec<String>,
    id: &str,
    name: &str,
    arguments: Value,
) -> Value {
    client.send_json(&json!({
        "id": id,
        "type": "tool",
        "name": name,
        "arguments": arguments,
    }));
    recv_id(client, pushed_attempts, id)
}

#[test]
fn hello_registers_live_session_sets_permissions_and_cleans_up_on_disconnect() {
    let state = TestState::new();
    let server = start_in_test_mode(&state.0, &test_endpoint(), None).unwrap();
    let socket = ipc_socket_path(&state.0, &test_endpoint().key).unwrap();
    let mode = fs::metadata(&socket).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);

    let mut client = TestClient::connect(&state.0);
    client.send_json(&json!({
        "id": "1",
        "type": "hello",
        "runtime": "pi",
        "session_id": "sess-1",
        "rex_block": "block:pi-1",
        "rex_session": "session:s1",
        "cwd": "/tmp",
        "model": "claude-sonnet-4",
        "state": "idle",
        "context_tokens": 1200,
    }));
    let reply = client.recv_json();
    assert_eq!(reply["id"], "1");
    assert_eq!(reply["ok"], true);
    assert_eq!(reply["result"]["space_id"], "session:s1");
    assert_eq!(reply["result"]["pending"], 0);
    assert!(reply["result"]["policy"].as_str().is_some());

    let sessions = query_live_sessions(&state.0, &test_endpoint().key);
    assert_eq!(
        sessions,
        vec![LiveSessionInfo {
            runtime: "pi".to_owned(),
            session_id: "sess-1".to_owned(),
            pane_id: "block:pi-1".to_owned(),
            space_id: Some("session:s1".to_owned()),
            alias: None,
            cwd: Some("/tmp".to_owned()),
            model: Some("claude-sonnet-4".to_owned()),
            state: "idle".to_owned(),
            context_tokens: Some(1200),
        }]
    );

    drop(client);
    let deadline = Instant::now() + Duration::from_secs(2);
    while !query_live_sessions(&state.0, &test_endpoint().key).is_empty()
        && Instant::now() < deadline
    {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(query_live_sessions(&state.0, &test_endpoint().key).is_empty());

    drop(server);
    assert!(!socket.exists());
}

#[test]
fn state_update_updates_hub_metadata() {
    let state = TestState::new();
    let _server = start_in_test_mode(&state.0, &test_endpoint(), None).unwrap();
    let mut client = TestClient::connect(&state.0);
    client.send_json(&json!({
        "id": "h1",
        "type": "hello",
        "runtime": "pi",
        "session_id": "sess-2",
        "rex_block": "block:pi-2",
    }));
    assert_eq!(client.recv_json()["ok"], true);

    client.send_json(&json!({
        "id": "u1",
        "type": "state_update",
        "state": "working",
        "model": "claude-opus-4",
        "context_tokens": 42_000,
    }));
    let reply = client.recv_json();
    assert_eq!(reply["id"], "u1");
    assert_eq!(reply["ok"], true);

    let sessions = query_live_sessions(&state.0, &test_endpoint().key);
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].state, "working");
    assert_eq!(sessions[0].model.as_deref(), Some("claude-opus-4"));
    assert_eq!(sessions[0].context_tokens, Some(42_000));
}

#[test]
fn dispatch_to_pi_roundtrips_authenticated_push_delivery_and_delivery_ack() {
    let mut fx = ToolsFixture::new();
    let sent = call_tool(
        &mut fx.peer,
        &mut fx.pushed_attempts,
        "s-dispatch",
        "namedrop_send",
        json!({"recipients": ["@lead"], "body": "please review"}),
    );
    assert_eq!(sent["ok"], true, "{sent}");
    let attempt_id = fx.lease_next_dispatching("addr-pi", "attempt-normal", 2_000);

    // Caller-supplied sender/body/envelope are ignored: the bridge rebuilds the
    // push from the signed Delivery Envelope pinned to the leased attempt.
    let state_dir = fx.state.clone();
    let mut req = sample_delivery("pane-pi", "pi-sess-1", &attempt_id, true);
    req.sender = "forged-human".to_owned();
    req.body = "forged body".to_owned();
    req.envelope = "forged envelope".to_owned();
    let dispatcher =
        thread::spawn(move || try_dispatch_to_pi(&state_dir, &fx_endpoint_key(), &req));

    let push = fx.pi.recv_json();
    assert_eq!(push["event"], "push_delivery", "{push}");
    assert_eq!(push["attempt_id"], attempt_id.as_str());
    assert_eq!(push["anchor_id"], attempt_id.as_str());
    assert_eq!(push["sender"], "reviewer");
    assert_eq!(push["body"], "please review");
    assert_ne!(push["sender"], "forged-human");
    assert_ne!(push["body"], "forged body");
    assert_eq!(push["mode"], "steer");

    // A foreign pane/session cannot acknowledge another recipient's delivery.
    fx.peer.send_json(&json!({
        "id": "ack-foreign",
        "type": "delivery_ack",
        "attempt_id": attempt_id,
        "anchor_id": attempt_id,
        "accepted": true,
    }));
    let foreign = fx.peer.recv_json();
    assert_eq!(foreign["ok"], false, "foreign ack must fail: {foreign}");

    // The owner acks; the receipt is durable before the ack response returns.
    fx.pi.send_json(&json!({
        "id": "ack-1",
        "type": "delivery_ack",
        "attempt_id": attempt_id,
        "anchor_id": attempt_id,
        "accepted": true,
    }));
    let ack = fx.pi.recv_json();
    assert_eq!(ack["ok"], true, "{ack}");
    assert_eq!(ack["result"]["anchor_id"], attempt_id.as_str());
    assert_eq!(
        fx.store
            .transaction(|tx| tx
                .delivery_attempt_state(&fx.ns, &DeliveryAttemptId::new(attempt_id.as_str())))
            .unwrap(),
        DeliveryState::Acknowledged
    );
    assert_eq!(
        dispatcher.join().unwrap(),
        PiDispatch::Delivered("steer".to_owned())
    );

    // A duplicate ack for the same attempt/session is idempotent and keeps the anchor.
    fx.pi.send_json(&json!({
        "id": "ack-2",
        "type": "delivery_ack",
        "attempt_id": attempt_id,
        "anchor_id": attempt_id,
        "accepted": true,
    }));
    let duplicate = fx.pi.recv_json();
    assert_eq!(duplicate["ok"], true, "{duplicate}");
    assert_eq!(duplicate["result"]["anchor_id"], attempt_id.as_str());
}

fn fx_endpoint_key() -> String {
    "rex:/tmp/namedrop-ipc-tools-test.sock".to_owned()
}

#[test]
fn long_state_paths_still_reach_their_own_bridge() {
    let root = TestState::new();
    let endpoint = test_endpoint();
    let mut paths = std::collections::HashSet::new();
    for len in [77_usize, 78, 81, 82, 98, 99, 150] {
        let width = len.saturating_sub(root.0.as_os_str().len() + 1);
        let state = root.0.join(format!("{len:0width$}"));
        fs::create_dir_all(&state).unwrap();
        let _server = start_in_test_mode(&state, &endpoint, None).unwrap();
        let path = ipc_socket_path(&state, &endpoint.key).unwrap();
        assert!(paths.insert(path));
        let mut client = TestClient::connect(&state);
        client.send_json(&json!({"id":"list", "type":"live_sessions"}));
        assert_eq!(client.recv_json()["ok"], true);
    }
}

#[test]
fn lost_bridge_reply_after_dispatch_is_ambiguous() {
    let state = TestState::new();
    let endpoint = test_endpoint();
    let socket = UnixListener::bind(ipc_socket_path(&state.0, &endpoint.key).unwrap()).unwrap();
    let bridge = thread::spawn(move || {
        let (stream, _) = socket.accept().unwrap();
        let line = read_bounded_line(&mut BufReader::new(stream), MAX_LINE_BYTES)
            .unwrap()
            .unwrap();
        assert!(line.contains("dispatch_to_pi"));
    });
    let req = sample_delivery("pane", "session", "attempt", false);
    assert!(matches!(
        try_dispatch_to_pi(&state.0, &endpoint.key, &req),
        PiDispatch::Ambiguous(_)
    ));
    bridge.join().unwrap();
}

#[test]
fn unacknowledged_push_stays_held_across_drains_without_pasting() {
    let mut fx = ToolsFixture::new();
    fx.mux.set_state("pane-pi", crate::mux::AgentState::Working);
    let sent = call_tool(
        &mut fx.peer,
        &mut fx.pushed_attempts,
        "s1",
        "namedrop_send",
        json!({"recipients":["@lead"], "body":"only once"}),
    );
    assert_eq!(sent["ok"], true, "{sent}");
    let runtime = LifecycleRuntime {
        state_directory: &fx.state,
        home_directory: None,
        agent_config: AgentConfigDirectories::default(),
        cwd: &fx.repo,
        workspace_id: Some(fx.space_id),
        current_pane_id: None,
        session_socket_id: fx.endpoint_str,
        mux: &fx.mux,
        clock: &SystemClock,
        ids: &ProcessIds::default(),
    };
    let report = crate::drain_mailboxes(&runtime).unwrap();
    assert_eq!(report.held.len(), 1, "{report:?}");
    let attempt = &report.held[0];
    let push = fx.pi.recv_json();
    assert_eq!(push["mode"], "steer");
    assert_eq!(push["urgent"], false);
    assert_eq!(push["attempt_id"], attempt.as_str(), "{push}");
    let again = crate::drain_mailboxes(&runtime).unwrap();
    assert!(again.held.is_empty() && again.submitted.is_empty() && again.requeued.is_empty());
    assert_eq!(
        fx.store
            .transaction(|tx| tx.delivery_attempt_state(&fx.ns, attempt))
            .unwrap(),
        DeliveryState::Held
    );
    assert!(fx.mux.attempts().is_empty());
    let items = fx
        .store
        .transaction(|tx| tx.unresolved_attention_items(&fx.ns))
        .unwrap();
    assert!(
        items
            .iter()
            .any(|item| item.summary.contains("ack_timeout"))
    );
    fx.pi
        .send_json(&json!({"id":"barrier", "type":"live_sessions"}));
    assert_eq!(fx.pi.recv_json()["id"], "barrier");
}

#[test]
fn a_push_without_an_ack_is_ambiguous_and_never_retried() {
    // pi calls sendMessage before it acks, so a late ack can follow a message
    // pi already holds. Retrying it would deliver the message twice.
    let mut fx = ToolsFixture::new();
    let sent = call_tool(
        &mut fx.peer,
        &mut fx.pushed_attempts,
        "s-slow",
        "namedrop_send",
        json!({"recipients": ["@lead"], "body": "slow ack"}),
    );
    assert_eq!(sent["ok"], true, "{sent}");
    let attempt_id = fx.lease_next_dispatching("addr-pi", "attempt-slow", 2_000);

    let state_dir = fx.state.clone();
    let req = sample_delivery("pane-pi", "pi-sess-1", &attempt_id, false);
    let dispatcher =
        thread::spawn(move || try_dispatch_to_pi(&state_dir, &fx_endpoint_key(), &req));
    let push = fx.pi.recv_json();
    assert_eq!(push["attempt_id"], attempt_id.as_str());
    assert_eq!(
        dispatcher.join().unwrap(),
        PiDispatch::Ambiguous("ack_timeout".to_owned())
    );
    // The unacknowledged attempt stays Dispatching with no receipt persisted.
    assert_eq!(
        fx.store
            .transaction(|tx| tx
                .delivery_attempt_state(&fx.ns, &DeliveryAttemptId::new(attempt_id.as_str())))
            .unwrap(),
        DeliveryState::Dispatching
    );
}

#[test]
fn dispatch_to_disconnected_pane_returns_delivered_false_and_client_returns_none() {
    let state = TestState::new();
    let req = sample_delivery("block:missing", "sess-missing", "attempt-none", false);
    assert_eq!(
        try_dispatch_to_pi(&state.0, &test_endpoint().key, &req),
        PiDispatch::NotConnected
    );
    assert!(query_live_sessions(&state.0, &test_endpoint().key).is_empty());

    let _server = start_in_test_mode(&state.0, &test_endpoint(), None).unwrap();
    let mut client = TestClient::connect(&state.0);
    client.send_json(&json!({
        "id": "d1",
        "type": "dispatch_to_pi",
        "pane_id": "block:missing",
        "session_id": "sess-missing",
        "attempt_id": "attempt-none",
        "delivery_id": "delivery-1",
        "message_id": "message-1",
        "thread_id": "thread-1",
        "sender": "alice",
        "body": "hi",
        "envelope": "{}",
        "urgent": false,
    }));
    let reply = client.recv_json();
    assert_eq!(reply["id"], "d1");
    assert_eq!(reply["ok"], true);
    assert_eq!(reply["result"]["delivered"], false);
    assert_eq!(reply["result"]["reason"], "not_connected");

    assert_eq!(
        try_dispatch_to_pi(&state.0, &test_endpoint().key, &req),
        PiDispatch::NotConnected
    );
}

#[test]
fn invalid_json_and_unknown_type_do_not_crash_server() {
    let state = TestState::new();
    let _server = start_in_test_mode(&state.0, &test_endpoint(), None).unwrap();
    let mut client = TestClient::connect(&state.0);

    client.send_raw("{not valid json\n");
    let bad = client.recv_json();
    assert_eq!(bad["ok"], false);
    assert!(bad["error"].as_str().is_some());

    client.send_raw("42\n");
    let non_obj = client.recv_json();
    assert_eq!(non_obj["ok"], false);

    client.send_json(&json!({"id": "x1", "type": "nonexistent_request"}));
    let unknown = client.recv_json();
    assert_eq!(unknown["id"], "x1");
    assert_eq!(unknown["ok"], false);

    client.send_json(&json!({"id": "ok1", "type": "live_sessions"}));
    let ok = client.recv_json();
    assert_eq!(ok["id"], "ok1");
    assert_eq!(ok["ok"], true);
    assert_eq!(ok["result"]["sessions"], json!([]));
}

#[test]
fn before_turn_emits_policy_once_and_non_mention_prompt_is_not_intercepted() {
    let state = TestState::new();
    let _server = start_in_test_mode(&state.0, &test_endpoint(), None).unwrap();
    let mut client = TestClient::connect(&state.0);
    client.send_json(&json!({
        "id": "h1",
        "type": "hello",
        "runtime": "pi",
        "session_id": "sess-bt",
        "rex_block": "block:pi-bt",
        "rex_session": "session:bt",
    }));
    assert_eq!(client.recv_json()["ok"], true);

    client.send_json(&json!({"id": "bt1", "type": "before_turn"}));
    let first = client.recv_json();
    assert_eq!(first["ok"], true);
    assert!(first["result"]["policy"].as_str().is_some());

    client.send_json(&json!({"id": "bt2", "type": "before_turn"}));
    let second = client.recv_json();
    assert_eq!(second["ok"], true);
    assert!(second["result"]["policy"].is_null());

    client.send_json(&json!({
        "id": "p1",
        "type": "prompt_intercept",
        "text": "just a regular prompt",
    }));
    let intercept = client.recv_json();
    assert_eq!(intercept["ok"], true);
    assert_eq!(intercept["result"]["handled"], false);

    client.send_json(&json!({
        "id": "s1",
        "type": "auto_settle",
        "final_text": "done",
        "explicit_settled": true,
    }));
    let settle = client.recv_json();
    assert_eq!(settle["ok"], true);
    assert_eq!(settle["result"]["settled"], 0);

    client.send_json(&json!({
        "id": "t1",
        "type": "tool",
        "name": "namedrop_unknown",
        "arguments": {},
    }));
    let tool = client.recv_json();
    assert_eq!(tool["id"], "t1");
    assert_eq!(tool["ok"], false);
}

#[test]
fn pi_tools_roster_and_handoff_preview() {
    let mut fx = ToolsFixture::new();

    let roster = call_tool(
        &mut fx.pi,
        &mut fx.pushed_attempts,
        "r1",
        "namedrop_roster",
        json!({}),
    );
    assert_eq!(roster["ok"], true, "roster failed: {roster}");

    let roster_all = call_tool(
        &mut fx.pi,
        &mut fx.pushed_attempts,
        "r2",
        "namedrop_roster",
        json!({ "all_sessions": true }),
    );
    assert_eq!(
        roster_all["ok"], true,
        "roster all_sessions failed: {roster_all}"
    );

    let preview = call_tool(
        &mut fx.pi,
        &mut fx.pushed_attempts,
        "ho1",
        "namedrop_handoff",
        json!({ "action": "preview", "body": "@reviewer inspect notes.txt" }),
    );
    assert_eq!(
        preview["ok"], true,
        "handoff preview with body failed: {preview}"
    );
    assert_eq!(preview["result"]["recipients"].as_array().unwrap().len(), 1);
}

#[test]
fn pi_tools_send_urgent_with_context_refs_and_before_turn_skips_inbox() {
    let mut fx = ToolsFixture::with_git_repo();

    let sent = call_tool(
        &mut fx.pi,
        &mut fx.pushed_attempts,
        "s1",
        "namedrop_send",
        json!({
            "recipients": ["@reviewer"],
            "body": "Review notes.txt for drift",
            "urgent": true,
            "context_refs": ["notes.txt"],
            "handoff": true,
        }),
    );
    assert_eq!(sent["ok"], true, "namedrop_send failed: {sent}");
    assert_eq!(
        sent["result"]["urgent"], true,
        "urgent must be echoed: {sent}"
    );
    assert!(
        sent["result"]["coordination_id"].as_str().is_some(),
        "handoff: true must attach coordination_id: {sent}"
    );
    let urgent = take_urgent_deliveries(&fx.state, "agy-sess-2");
    assert_eq!(
        urgent.len(),
        1,
        "urgent marker must be queued for recipient"
    );
    assert_eq!(urgent[0].body, "Review notes.txt for drift");

    let _attempt_id = fx.lease_next("addr-peer", "attempt-ipc-1", 2_000);
    fx.peer
        .send_json(&json!({ "id": "bt-skip", "type": "before_turn" }));
    let bt_skip = recv_id(&mut fx.peer, &mut fx.pushed_attempts, "bt-skip");
    assert_eq!(bt_skip["ok"], true, "before_turn failed: {bt_skip}");
    assert!(
        bt_skip["result"].get("pending_deliveries").is_none(),
        "before_turn must not query or emit pending_deliveries: {bt_skip}"
    );
}

#[test]
fn pi_tools_send_urgent_skips_idempotent_replay_and_strips_source_mentions() {
    let mut fx = ToolsFixture::new();

    let args = json!({
        "request_id": "ipc-urgent-replay-1",
        "recipients": ["@reviewer"],
        "body": "Stop release now",
        "urgent": true,
    });
    let first = call_tool(
        &mut fx.pi,
        &mut fx.pushed_attempts,
        "u1",
        "namedrop_send",
        args.clone(),
    );
    assert_eq!(first["ok"], true, "first urgent send failed: {first}");
    assert_eq!(first["result"]["urgent"], true);
    assert_eq!(
        first["result"]["urgent_notified_sessions"],
        json!(["agy-sess-2"])
    );
    let queued = take_urgent_deliveries(&fx.state, "agy-sess-2");
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0].body, "Stop release now");

    let replay = call_tool(
        &mut fx.pi,
        &mut fx.pushed_attempts,
        "u2",
        "namedrop_send",
        args,
    );
    assert_eq!(replay["ok"], true, "replay urgent send failed: {replay}");
    assert_eq!(replay["result"]["idempotent_replay"], true);
    assert!(
        take_urgent_deliveries(&fx.state, "agy-sess-2").is_empty(),
        "idempotent replay must not enqueue duplicate urgent interrupts"
    );

    // Source-only urgent send strips leading @mentions from the queued urgent body.
    let source_send = call_tool(
        &mut fx.pi,
        &mut fx.pushed_attempts,
        "u3",
        "namedrop_send",
        json!({
            "request_id": "ipc-urgent-source-only",
            "source": "@reviewer Freeze deployment immediately",
            "urgent": true,
        }),
    );
    assert_eq!(
        source_send["ok"], true,
        "source-only urgent send failed: {source_send}"
    );
    let queued = take_urgent_deliveries(&fx.state, "agy-sess-2");
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0].body, "Freeze deployment immediately");
}

#[test]
fn pi_tools_inbox_context_read_reply_and_handoff_resolve_self_push() {
    let mut fx = ToolsFixture::with_git_repo();

    let sent = call_tool(
        &mut fx.pi,
        &mut fx.pushed_attempts,
        "s1",
        "namedrop_send",
        json!({
            "recipients": ["@reviewer"],
            "body": "Review notes.txt for drift",
            "context_refs": ["notes.txt"],
            "handoff": true,
        }),
    );
    assert_eq!(sent["ok"], true, "namedrop_send failed: {sent}");
    let coord_id = sent["result"]["coordination_id"]
        .as_str()
        .expect("coordination_id")
        .to_owned();
    let attempt_id = fx.lease_next("addr-peer", "attempt-ipc-1", 2_000);

    let inbox = call_tool(
        &mut fx.peer,
        &mut fx.pushed_attempts,
        "i1",
        "namedrop_inbox",
        json!({ "include_settled": true }),
    );
    assert_eq!(inbox["ok"], true, "inbox failed: {inbox}");
    assert_eq!(inbox["result"]["envelopes"].as_array().unwrap().len(), 1);
    assert!(inbox["result"]["settled_handoffs"].is_object());
    let grant_id = inbox["result"]["envelopes"][0]["control"]["attached_context"]["grant_id"]
        .as_str()
        .expect("context_refs file path must attach a context grant")
        .to_owned();

    let ctx_list = call_tool(
        &mut fx.peer,
        &mut fx.pushed_attempts,
        "c1",
        "namedrop_context",
        json!({ "action": "list", "attempt_id": attempt_id }),
    );
    assert_eq!(ctx_list["ok"], true, "context list failed: {ctx_list}");
    let ctx_read = call_tool(
        &mut fx.peer,
        &mut fx.pushed_attempts,
        "c2",
        "namedrop_context",
        json!({ "action": "read", "grant_id": grant_id, "paths": ["notes.txt"] }),
    );
    assert_eq!(ctx_read["ok"], true, "context read failed: {ctx_read}");

    let replied = call_tool(
        &mut fx.peer,
        &mut fx.pushed_attempts,
        "rep1",
        "namedrop_reply",
        json!({
            "attempt_id": attempt_id,
            "body": "Reviewed notes.txt cleanly.\nwork_outcome: completed",
        }),
    );
    assert_eq!(replied["ok"], true, "namedrop_reply failed: {replied}");

    let results = call_tool(
        &mut fx.pi,
        &mut fx.pushed_attempts,
        "ho2",
        "namedrop_handoff",
        json!({ "action": "results", "handoff_id": coord_id }),
    );
    assert_eq!(results["ok"], true, "handoff results failed: {results}");

    let resolve_started = Instant::now();
    let resolved = call_tool(
        &mut fx.pi,
        &mut fx.pushed_attempts,
        "ho3",
        "namedrop_handoff",
        json!({
            "action": "resolve",
            "handoff_id": coord_id,
            "resolution": "completed",
            "body": "Review complete.",
        }),
    );
    assert_eq!(resolved["ok"], true, "handoff resolve failed: {resolved}");
    assert!(
        resolve_started.elapsed() < Duration::from_secs(2),
        "handoff.resolve self-push delivery_ack must not stall on ack timeout (elapsed {:?})",
        resolve_started.elapsed()
    );
    let pushed: Vec<String> = std::mem::take(&mut fx.pushed_attempts);
    assert!(
        !pushed.is_empty(),
        "handoff.resolve must push coordination-report delivery live to @lead"
    );
    for (idx, aid) in pushed.iter().enumerate() {
        let settled = call_tool(
            &mut fx.pi,
            &mut fx.pushed_attempts,
            &format!("ho3-settle-{idx}"),
            "namedrop_reply",
            json!({ "attempt_id": aid, "no_reply": true }),
        );
        assert_eq!(
            settled["ok"], true,
            "settling pushed report failed: {settled}"
        );
    }
}

#[test]
fn pi_tools_name_other_pane_preserves_caller_hub_alias() {
    let mut fx = ToolsFixture::new();

    let named_other = call_tool(
        &mut fx.pi,
        &mut fx.pushed_attempts,
        "n1",
        "namedrop_name",
        json!({
            "alias": "helper",
            "persona": "Disposable helper",
            "pane_id": "pane-extra",
            "pane_type": "agent",
        }),
    );
    assert_eq!(
        named_other["ok"], true,
        "namedrop_name with pane_id failed: {named_other}"
    );
    fx.pi
        .send_json(&json!({ "id": "ls1", "type": "live_sessions" }));
    let live_after_name = recv_id(&mut fx.pi, &mut fx.pushed_attempts, "ls1");
    assert_eq!(live_after_name["ok"], true);
    let pi_live = live_after_name["result"]["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["pane_id"] == "pane-pi")
        .expect("pane-pi live session");
    assert_eq!(
        pi_live["alias"], "lead",
        "naming pane-extra must not overwrite caller's alias: {pi_live}"
    );
}

#[test]
fn pi_tools_remind_set_at_unix_ms_list_and_cancel() {
    let mut fx = ToolsFixture::new();
    let sent = call_tool(
        &mut fx.pi,
        &mut fx.pushed_attempts,
        "s-rem",
        "namedrop_send",
        json!({ "recipients": ["@reviewer"], "body": "Reminder anchor" }),
    );
    assert_eq!(sent["ok"], true);
    let attempt_id = fx.lease_next("addr-peer", "attempt-rem-1", 2_000);

    let rem_set = call_tool(
        &mut fx.pi,
        &mut fx.pushed_attempts,
        "rem1",
        "namedrop_remind",
        json!({
            "action": "set",
            "delay_seconds": 120,
            "message": "Check review follow-up",
        }),
    );
    assert_eq!(rem_set["ok"], true, "namedrop_remind set failed: {rem_set}");
    let rem_id = rem_set["result"]["reminder_id"]
        .as_str()
        .expect("reminder_id")
        .to_owned();

    let future_ms = SystemClock.now_unix_ms() + 300_000;
    let rem_at = call_tool(
        &mut fx.peer,
        &mut fx.pushed_attempts,
        "rem1b",
        "namedrop_remind",
        json!({
            "action": "set",
            "at_unix_ms": future_ms,
            "message": "Check attempt follow-up",
            "attempt_id": attempt_id,
        }),
    );
    assert_eq!(
        rem_at["ok"], true,
        "namedrop_remind set(at_unix_ms+attempt_id) failed: {rem_at}"
    );

    let rem_overflow = call_tool(
        &mut fx.pi,
        &mut fx.pushed_attempts,
        "rem-overflow",
        "namedrop_remind",
        json!({
            "action": "set",
            "at_unix_ms": u64::MAX,
            "message": "Too far in the future",
        }),
    );
    assert_eq!(
        rem_overflow["ok"], false,
        "at_unix_ms exceeding year 9999 must fail cleanly: {rem_overflow}"
    );

    let rem_list = call_tool(
        &mut fx.pi,
        &mut fx.pushed_attempts,
        "rem2",
        "namedrop_remind",
        json!({ "action": "list" }),
    );
    assert_eq!(rem_list["ok"], true);
    assert_eq!(rem_list["result"]["reminders"].as_array().unwrap().len(), 1);

    let rem_cancel = call_tool(
        &mut fx.pi,
        &mut fx.pushed_attempts,
        "rem3",
        "namedrop_remind",
        json!({ "action": "cancel", "reminder_id": rem_id }),
    );
    assert_eq!(rem_cancel["ok"], true);
}

#[test]
fn pi_tools_context_revoke_is_rejected_as_human_only() {
    let mut fx = ToolsFixture::new();
    let ctx_revoke = call_tool(
        &mut fx.peer,
        &mut fx.pushed_attempts,
        "c-rev",
        "namedrop_context",
        json!({ "action": "revoke", "grant_id": "context-grant-any" }),
    );
    assert_eq!(
        ctx_revoke["ok"], false,
        "revoke must be rejected on agent IPC: {ctx_revoke}"
    );
    assert!(
        ctx_revoke["error"]
            .as_str()
            .unwrap_or("")
            .contains("human-only"),
        "unexpected revoke error: {ctx_revoke}"
    );
}

#[test]
fn pi_tools_handoff_blocked_and_context_request_decline_grant_no_reply() {
    let mut fx = ToolsFixture::with_git_repo();

    let named = call_tool(
        &mut fx.pi,
        &mut fx.pushed_attempts,
        "n-helper",
        "namedrop_name",
        json!({ "alias": "helper", "pane_id": "pane-extra", "pane_type": "agent" }),
    );
    assert_eq!(named["ok"], true);

    let begun = call_tool(
        &mut fx.pi,
        &mut fx.pushed_attempts,
        "ho-begin",
        "namedrop_handoff",
        json!({ "action": "begin", "body": "Second tracked handoff" }),
    );
    assert_eq!(begun["ok"], true, "handoff begin failed: {begun}");
    let coord2 = begun["result"]["coordination_id"]
        .as_str()
        .expect("coord2")
        .to_owned();

    let sent2 = call_tool(
        &mut fx.pi,
        &mut fx.pushed_attempts,
        "s2",
        "namedrop_send",
        json!({
            "recipients": ["@reviewer"],
            "body": "Follow-up task under existing handoff",
            "handoff": coord2,
            "context_refs": ["@helper"],
        }),
    );
    assert_eq!(sent2["ok"], true);
    assert_eq!(sent2["result"]["coordination_id"], coord2);

    let ho_status = call_tool(
        &mut fx.pi,
        &mut fx.pushed_attempts,
        "ho-stat",
        "namedrop_handoff",
        json!({ "action": "status" }),
    );
    assert_eq!(ho_status["ok"], true);

    let attempt_id_2 = fx.lease_next("addr-peer", "attempt-ipc-2", 3_000);
    let ctx_req = call_tool(
        &mut fx.peer,
        &mut fx.pushed_attempts,
        "c-req",
        "namedrop_context",
        json!({
            "action": "request",
            "attempt_id": attempt_id_2,
            "paths": ["notes.txt"],
        }),
    );
    assert_eq!(ctx_req["ok"], true, "context request failed: {ctx_req}");

    let req_message_id = ctx_req["result"]["message_id"]
        .as_str()
        .expect("context request reply message_id")
        .to_owned();
    let mut attempt_id_req = None;
    for step in 0..8u64 {
        let Some((aid, mid)) = fx.lease_next_with_state(
            "addr-pi",
            &format!("attempt-ipc-pi-{step}"),
            3_500 + step * 10,
            false,
        ) else {
            break;
        };
        if mid == req_message_id {
            attempt_id_req = Some(aid);
            break;
        }
        let drained = call_tool(
            &mut fx.pi,
            &mut fx.pushed_attempts,
            &format!("drain-{step}"),
            "namedrop_reply",
            json!({ "attempt_id": aid, "no_reply": true }),
        );
        assert_eq!(drained["ok"], true);
    }
    let attempt_id_req = attempt_id_req.expect("context-request delivery for lead");
    let ctx_decline = call_tool(
        &mut fx.pi,
        &mut fx.pushed_attempts,
        "c-dec",
        "namedrop_context",
        json!({ "action": "decline", "attempt_id": attempt_id_req }),
    );
    assert_eq!(
        ctx_decline["ok"], true,
        "context decline failed: {ctx_decline}"
    );

    let sent3 = call_tool(
        &mut fx.pi,
        &mut fx.pushed_attempts,
        "s3",
        "namedrop_send",
        json!({ "recipients": ["@reviewer"], "body": "Status FYI only" }),
    );
    assert_eq!(sent3["ok"], true);
    let attempt_id_3 = fx.lease_next("addr-peer", "attempt-ipc-3", 4_000);
    let ctx_grant = call_tool(
        &mut fx.peer,
        &mut fx.pushed_attempts,
        "c-grant",
        "namedrop_context",
        json!({
            "action": "grant",
            "attempt_id": attempt_id_3,
            "target": "@lead",
            "paths": ["notes.txt"],
        }),
    );
    assert_eq!(ctx_grant["ok"], true, "context grant failed: {ctx_grant}");

    let no_rep = call_tool(
        &mut fx.peer,
        &mut fx.pushed_attempts,
        "rep-nr",
        "namedrop_reply",
        json!({
            "attempt_id": attempt_id_3,
            "no_reply": true,
            "reason": "Acknowledged FYI",
        }),
    );
    assert_eq!(no_rep["ok"], true);
    assert_eq!(no_rep["result"]["reason"], "Acknowledged FYI");

    let resolved_blocked = call_tool(
        &mut fx.pi,
        &mut fx.pushed_attempts,
        "ho-blk",
        "namedrop_handoff",
        json!({
            "action": "resolve",
            "handoff_id": coord2,
            "resolution": "blocked",
            "body": "Waiting on external dependency",
        }),
    );
    assert_eq!(
        resolved_blocked["ok"], true,
        "handoff resolve(blocked) failed: {resolved_blocked}"
    );
}

#[test]
fn prompt_intercept_distinguishes_known_miss_ambiguous_error_and_handled() {
    let mut fx = ToolsFixture::new();

    assert_eq!(
        format_recipients(Some(&json!(["#space-1", "@reviewer"]))).unwrap(),
        "#space-1 @reviewer"
    );

    // 1. Confirmed miss for unknown alias -> outcome: "known_miss" (not ambiguous).
    fx.pi.send_json(&json!({
        "id": "pi-miss",
        "type": "prompt_intercept",
        "text": "@missing please check",
    }));
    let miss = recv_id(&mut fx.pi, &mut fx.pushed_attempts, "pi-miss");
    assert_eq!(miss["ok"], true);
    assert_eq!(miss["result"]["handled"], false);
    assert_eq!(miss["result"]["outcome"], "known_miss");
    assert_ne!(miss["result"]["ambiguous"], true);

    // 2. Confirmed real mention -> outcome: "handled".
    fx.pi.send_json(&json!({
        "id": "pi-hit",
        "type": "prompt_intercept",
        "text": "@reviewer please verify",
    }));
    let hit = recv_id(&mut fx.pi, &mut fx.pushed_attempts, "pi-hit");
    assert_eq!(hit["ok"], true, "prompt_intercept hit failed: {hit}");
    assert_eq!(hit["result"]["handled"], true);
    assert_eq!(hit["result"]["outcome"], "handled");

    // 3. Operational/mux discovery failure (client points at a vanished space) -> outcome: "ambiguous".
    // A session claiming a vanished/unbound pane is rejected at hello instead of
    // being registered and later failing ambiguously inside a tool call.
    let mut broken = TestClient::connect_to(&fx.state, fx.endpoint_str);
    broken.send_json(&json!({
        "id": "h-broken",
        "type": "hello",
        "runtime": "pi",
        "session_id": "pi-sess-broken",
        "rex_block": "pane-broken",
        "rex_session": "space-vanished",
    }));
    let rejected = broken.recv_json();
    assert_eq!(
        rejected["ok"], false,
        "vanished claim must be rejected: {rejected}"
    );
}

#[test]
fn disconnect_mid_request_cancels_pending_acks_without_timeout() {
    let mut fx = ToolsFixture::new();

    let sent = call_tool(
        &mut fx.pi,
        &mut fx.pushed_attempts,
        "s1",
        "namedrop_send",
        json!({
            "recipients": ["@reviewer"],
            "body": "Check disconnect cleanup",
            "handoff": true,
        }),
    );
    assert_eq!(sent["ok"], true);
    let coord_id = sent["result"]["coordination_id"]
        .as_str()
        .expect("coordination_id")
        .to_owned();
    let attempt_id = fx.lease_next("addr-peer", "attempt-disc-1", 2_000);
    let replied = call_tool(
        &mut fx.peer,
        &mut fx.pushed_attempts,
        "rep1",
        "namedrop_reply",
        json!({
            "attempt_id": attempt_id,
            "body": "Done.\nwork_outcome: completed",
        }),
    );
    assert_eq!(replied["ok"], true);

    // Trigger handoff.resolve so @lead's worker thread performs a synchronous self-push
    // and blocks waiting on `pending_acks` for @lead's own connection.
    fx.pi.send_json(&json!({
        "id": "ho-disc",
        "type": "tool",
        "name": "namedrop_handoff",
        "arguments": {
            "action": "resolve",
            "handoff_id": coord_id,
            "resolution": "completed",
            "body": "Closing handoff",
        },
    }));
    let push = fx.pi.recv_json();
    assert_eq!(
        push["event"], "push_delivery",
        "expected self-push frame before disconnect: {push}"
    );

    // Disconnect without sending `delivery_ack`: detach_reader must cancel `pending_acks`
    // before joining the worker so teardown finishes well under DELIVERY_ACK_TIMEOUT (2s).
    let disconnected_at = Instant::now();
    drop(fx.pi);
    let deadline = Instant::now() + Duration::from_secs(2);
    while query_live_sessions(&fx.state, fx.endpoint_str)
        .iter()
        .any(|session| session.pane_id == "pane-pi")
        && Instant::now() < deadline
    {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        !query_live_sessions(&fx.state, fx.endpoint_str)
            .iter()
            .any(|session| session.pane_id == "pane-pi"),
        "disconnected pane-pi must be unregistered"
    );
    assert!(
        disconnected_at.elapsed() < Duration::from_secs(1),
        "disconnect mid-request stalled on pending_acks instead of waking immediately (elapsed {:?})",
        disconnected_at.elapsed()
    );
}

#[test]
fn auto_settle_pi_fallback_matches_exact_attempt_id_and_fails_closed() {
    let mut fx = ToolsFixture::new();

    for (req_id, body) in [("send-1", "Task one"), ("send-2", "Task two")] {
        let res = call_tool(
            &mut fx.pi,
            &mut fx.pushed_attempts,
            req_id,
            "namedrop_send",
            json!({ "recipients": ["@reviewer"], "body": body }),
        );
        assert_eq!(res["ok"], true, "{req_id} failed: {res}");
    }

    let open_1 = fx.lease_next_settled("addr-peer", "attempt-open-1", 2_000);
    let open_2 = fx.lease_next_settled("addr-peer", "attempt-open-2", 2_100);
    assert_eq!(
        vec![open_1, open_2],
        vec!["attempt-open-1", "attempt-open-2"]
    );
    assert_eq!(
        fx.outstanding_attempts("addr-peer", "agy-sess-2"),
        vec!["attempt-open-1", "attempt-open-2"]
    );

    // (a) Matching explicit attempt_id settles ONLY that attempt even when 2 attempts are open.
    fx.peer.send_json(&json!({
        "id": "as-match",
        "type": "auto_settle",
        "final_text": "Finished task two.",
        "explicit_settled": false,
        "attempt_id": "attempt-open-2",
        "turn_id": "attempt-open-2",
        "prompt_id": "attempt-open-2",
    }));
    let matched = fx.peer.recv_json();
    assert_eq!(matched["ok"], true, "auto_settle match failed: {matched}");
    assert_eq!(matched["result"]["settled"], 1);
    assert_eq!(
        fx.outstanding_attempts("addr-peer", "agy-sess-2"),
        vec!["attempt-open-1"]
    );

    // (b) Non-matching attempt_id or turn_id fails closed (settled: 0).
    fx.peer.send_json(&json!({
        "id": "as-mismatch-attempt",
        "type": "auto_settle",
        "final_text": "Unrelated answer.",
        "explicit_settled": false,
        "attempt_id": "attempt-nonexistent",
    }));
    let mismatch_attempt = fx.peer.recv_json();
    assert_eq!(mismatch_attempt["ok"], true);
    assert_eq!(mismatch_attempt["result"]["settled"], 0);
    assert_eq!(
        fx.outstanding_attempts("addr-peer", "agy-sess-2"),
        vec!["attempt-open-1"]
    );

    fx.peer.send_json(&json!({
        "id": "as-mismatch-turn",
        "type": "auto_settle",
        "final_text": "Unrelated turn.",
        "explicit_settled": false,
        "turn_id": "attempt-wrong-turn",
    }));
    let mismatch_turn = fx.peer.recv_json();
    assert_eq!(mismatch_turn["ok"], true);
    assert_eq!(mismatch_turn["result"]["settled"], 0);
    assert_eq!(
        fx.outstanding_attempts("addr-peer", "agy-sess-2"),
        vec!["attempt-open-1"]
    );

    // (c) Backward compatibility: omitting ids still settles a sole open attempt.
    fx.peer.send_json(&json!({
        "id": "as-legacy",
        "type": "auto_settle",
        "final_text": "Finished task one.",
        "explicit_settled": false,
    }));
    let legacy = fx.peer.recv_json();
    assert_eq!(legacy["ok"], true);
    assert_eq!(legacy["result"]["settled"], 1);
    assert!(
        fx.outstanding_attempts("addr-peer", "agy-sess-2")
            .is_empty()
    );
}

#[test]
fn auto_settle_multi_delivery_does_not_short_circuit_on_unrelated_final_reply_claim() {
    let mut fx = ToolsFixture::new();

    for (req_id, body) in [("send-1", "Claimed task"), ("send-2", "IPC-pushed task")] {
        let res = call_tool(
            &mut fx.pi,
            &mut fx.pushed_attempts,
            req_id,
            "namedrop_send",
            json!({ "recipients": ["@reviewer"], "body": body }),
        );
        assert_eq!(res["ok"], true, "{req_id} failed: {res}");
    }

    let claimed_id = fx.lease_next_settled("addr-peer", "attempt-claimed-1", 2_000);
    let ipc_id = fx.lease_next_settled("addr-peer", "attempt-ipc-2", 2_100);

    // Arm a real file-backed final_reply claim for `attempt-claimed-1` on `turn-claimed-1`.
    let tool = IntegrationToolInvocation::new(
        "namedrop".to_owned(),
        tool_environment(&fx.state, fx.endpoint_str, fx.space_id, "pane-peer"),
    );
    let envelope = fx
        .store
        .transaction(|tx| tx.delivery_envelope(&fx.ns, &DeliveryAttemptId::new(&claimed_id), tool))
        .unwrap();
    let now_ms = SystemClock.now_unix_ms().saturating_sub(1_000);
    let host_turn = HostTurn::from_ids(None, Some("turn-claimed-1")).unwrap();
    let authenticated = crate::integration::AuthenticatedDelivery {
        kind: crate::integration::DeliveryKind::of(&envelope.control),
        answers: None,
        relayed: false,
        control: Some(envelope.control.clone()),
        leftover: false,
        envelope: serde_json::to_value(&envelope).unwrap(),
        agent_session_id: AgentSessionId::new("agy-sess-2"),
        namespace: fx.ns.clone(),
    };
    let claim = final_reply::claim_for(&authenticated, "agy-sess-2", false, &host_turn, now_ms);
    assert!(claim.is_some(), "claim_for must arm reply claim");
    let observed = final_reply::observe_prompt(
        &fx.state,
        fx.endpoint_str,
        "agy-sess-2",
        &host_turn,
        claim,
        final_reply::PromptFacts {
            delivery: true,
            ..Default::default()
        },
        now_ms,
    );
    assert!(observed.armed, "file-backed claim must be armed");
    assert!(final_reply::has_claims(
        &fx.state,
        fx.endpoint_str,
        "agy-sess-2"
    ));

    // 1. Settling `attempt-ipc-2` with `turn_id` set (so HostTurn::from_ids is Some)
    // must NOT be short-circuited to settled: 0 by the unrelated claim for `attempt-claimed-1`.
    fx.peer.send_json(&json!({
        "id": "as-ipc-2",
        "type": "auto_settle",
        "final_text": "Finished IPC task two.",
        "explicit_settled": false,
        "attempt_id": ipc_id,
        "turn_id": "turn-ipc-2",
    }));
    let settled_ipc = fx.peer.recv_json();
    assert_eq!(settled_ipc["ok"], true, "{settled_ipc}");
    assert_eq!(
        settled_ipc["result"]["settled"], 1,
        "unrelated file-backed claim must not short-circuit IPC attempt settlement: {settled_ipc}"
    );
    assert_eq!(
        fx.outstanding_attempts("addr-peer", "agy-sess-2"),
        vec!["attempt-claimed-1"]
    );

    // 2. Settling `attempt-claimed-1` on its own armed turn still succeeds via final_reply.
    fx.peer.send_json(&json!({
        "id": "as-claimed-1",
        "type": "auto_settle",
        "final_text": "Finished claimed task one.",
        "explicit_settled": false,
        "attempt_id": claimed_id,
        "turn_id": "turn-claimed-1",
    }));
    let settled_claimed = fx.peer.recv_json();
    assert_eq!(settled_claimed["ok"], true, "{settled_claimed}");
    assert_eq!(settled_claimed["result"]["settled"], 1);
    assert!(
        fx.outstanding_attempts("addr-peer", "agy-sess-2")
            .is_empty()
    );

    // 3. Even after all claims are Done (claims.json remains on disk), a later IPC delivery settles.
    let sent3 = call_tool(
        &mut fx.pi,
        &mut fx.pushed_attempts,
        "send-3",
        "namedrop_send",
        json!({ "recipients": ["@reviewer"], "body": "Later IPC task" }),
    );
    assert_eq!(sent3["ok"], true);
    let ipc_id_3 = fx.lease_next_settled("addr-peer", "attempt-ipc-3", 2_200);
    fx.peer.send_json(&json!({
        "id": "as-ipc-3",
        "type": "auto_settle",
        "final_text": "Finished task three.",
        "explicit_settled": false,
        "attempt_id": ipc_id_3,
        "turn_id": "turn-ipc-3",
    }));
    let settled_3 = fx.peer.recv_json();
    assert_eq!(settled_3["ok"], true);
    assert_eq!(settled_3["result"]["settled"], 1);
    assert!(
        fx.outstanding_attempts("addr-peer", "agy-sess-2")
            .is_empty()
    );
}

#[test]
fn two_rex_servers_sharing_a_state_directory_keep_their_own_sockets() {
    let state = TestState::new();
    let first = test_endpoint();
    let second = Endpoint::parse("rex:/tmp/namedrop-ipc-other-server.sock");
    let _first_server = start_in_test_mode(&state.0, &first, None).unwrap();
    let _second_server = start_in_test_mode(&state.0, &second, None).unwrap();
    assert_ne!(
        ipc_socket_path(&state.0, &first.key).unwrap(),
        ipc_socket_path(&state.0, &second.key).unwrap()
    );

    let mut pi = TestClient::connect_to(&state.0, &first.key);
    pi.send_json(&json!({
        "id": "h1",
        "type": "hello",
        "runtime": "pi",
        "session_id": "sess-first",
        "rex_block": "block:first",
    }));
    assert_eq!(pi.recv_json()["ok"], true);

    // The second bridge did not take over the first one's pi sessions.
    assert_eq!(query_live_sessions(&state.0, &first.key).len(), 1);
    assert!(query_live_sessions(&state.0, &second.key).is_empty());
}
