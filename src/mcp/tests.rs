use super::*;
use crate::{
    ActorKind, DeliveryState, LeaseDraft, MutationAttribution, PaneAddressDraft, PaneBindingId,
    PaneRoleId, StateNamespace, agy_hook::take_urgent_deliveries, mux::fake::FakeMux,
};
use std::{
    fs,
    sync::atomic::{AtomicU64, Ordering},
};

static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "namedrop-mcp-{label}-{}-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct TestWorld {
    root: TempDir,
    state: PathBuf,
    repo: PathBuf,
    mux: Arc<dyn Mux>,
}

fn seed_space_agents(
    state: &Path,
    endpoint: &str,
    space: &str,
    agents: &[(&str, &str, &str, &str, &str, AgentRuntime)],
) {
    let ns = StateNamespace::for_space(endpoint, space);
    let attr = MutationAttribution::new(ActorKind::Human, "test", 1_000);
    let mut store = StateStore::open(state).unwrap();
    store
        .transaction(|tx| {
            tx.activate_worktree(&ns, &attr)?;
            tx.complete_reconciliation(&ns)?;
            for (addr_id, role_id, alias, pane, session, runtime) in agents {
                let id = PaneAddressId::new(*addr_id);
                let sess = AgentSessionId::new(*session);
                tx.create_pane_address(
                    &ns,
                    &PaneAddressDraft {
                        id: id.clone(),
                        role_id: PaneRoleId::new(*role_id),
                        role_name: (*alias).to_owned(),
                        role_description: format!("Role {alias}"),
                        alias: (*alias).to_owned(),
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
                    *runtime,
                    &format!("nonce-{addr_id}"),
                    &attr,
                )?;
                tx.complete_integration_registration(
                    &ns,
                    &id,
                    &sess,
                    *runtime,
                    crate::INTEGRATION_PROTOCOL_VERSION,
                    &challenge.nonce,
                    crate::complete_capability_profile(),
                    &attr,
                )?;
            }
            Ok(())
        })
        .unwrap();
}

impl TestWorld {
    fn two_agents() -> Self {
        let root = TempDir::new("world");
        let state = root.0.join("state");
        let repo = root.0.join("repo");
        fs::create_dir_all(&state).unwrap();
        fs::create_dir_all(&repo).unwrap();
        let endpoint = "rex:/tmp/namedrop-mcp-test.sock";
        let fake = FakeMux::world()
            .endpoint(endpoint)
            .space("space-1")
            .checkout(&repo)
            .pane("pane-agy")
            .agy()
            .session("conv-agy-1")
            .idle()
            .pane("pane-pi")
            .pi()
            .session("pi-session-2")
            .idle()
            .build();

        seed_space_agents(
            &state,
            endpoint,
            "space-1",
            &[
                (
                    "addr-agy",
                    "role-agy",
                    "lead",
                    "pane-agy",
                    "conv-agy-1",
                    AgentRuntime::Agy,
                ),
                (
                    "addr-pi",
                    "role-pi",
                    "reviewer",
                    "pane-pi",
                    "pi-session-2",
                    AgentRuntime::Pi,
                ),
            ],
        );

        Self {
            root,
            state,
            repo,
            mux: Arc::new(fake),
        }
    }

    fn ctx(&self, pane: &str) -> McpContext {
        McpContext::with_mux(
            self.state.clone(),
            "rex:/tmp/namedrop-mcp-test.sock",
            Some("space-1".to_owned()),
            Some(pane.to_owned()),
            self.repo.clone(),
            self.mux.clone(),
        )
        .with_home_directory(self.root.0.clone())
    }
}

fn call_tool(ctx: &McpContext, name: &str, arguments: Value) -> (Value, bool) {
    let req = json!({
        "jsonrpc": "2.0",
        "id": 42,
        "method": "tools/call",
        "params": {
            "name": name,
            "arguments": arguments,
        }
    });
    let resp = handle_message(&req.to_string(), ctx).expect("response for tools/call");
    assert_eq!(resp["jsonrpc"], "2.0");
    assert_eq!(resp["id"], 42);
    let result = &resp["result"];
    let is_error = result["isError"].as_bool().expect("isError bool");
    let text = result["content"][0]["text"]
        .as_str()
        .expect("content[0].text string");
    let parsed = serde_json::from_str::<Value>(text).unwrap_or_else(|_| json!(text));
    (parsed, is_error)
}

#[test]
fn jsonrpc_lifecycle_errors_and_notifications() {
    let world = TestWorld::two_agents();
    let ctx = world.ctx("pane-agy");

    // Blank lines produce no response
    assert_eq!(handle_message("   \n", &ctx), None);

    // Parse error -> -32700
    let parse_err = handle_message("{not valid json", &ctx).unwrap();
    assert_eq!(parse_err["error"]["code"], JSONRPC_PARSE_ERROR);
    assert_eq!(parse_err["id"], Value::Null);

    // Invalid request -> -32600
    let invalid_req = handle_message(r#"{"jsonrpc":"2.0","id":1}"#, &ctx).unwrap();
    assert_eq!(invalid_req["error"]["code"], JSONRPC_INVALID_REQUEST);
    assert_eq!(invalid_req["id"], 1);

    // initialize
    let init = handle_message(
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#,
        &ctx,
    )
    .unwrap();
    assert_eq!(init["jsonrpc"], "2.0");
    assert_eq!(init["id"], 1);
    assert_eq!(init["result"]["protocolVersion"], "2024-11-05");
    assert_eq!(init["result"]["capabilities"], json!({ "tools": {} }));
    assert_eq!(init["result"]["serverInfo"]["name"], "namedrop");
    assert_eq!(
        init["result"]["serverInfo"]["version"],
        env!("CARGO_PKG_VERSION")
    );

    // notifications/initialized -> None
    assert_eq!(
        handle_message(
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            &ctx,
        ),
        None
    );

    // ping -> {}
    let ping = handle_message(r#"{"jsonrpc":"2.0","id":"p1","method":"ping"}"#, &ctx).unwrap();
    assert_eq!(ping["result"], json!({}));
    assert_eq!(ping["id"], "p1");

    // Unknown method -> -32601
    let unknown = handle_message(r#"{"jsonrpc":"2.0","id":9,"method":"foo/bar"}"#, &ctx).unwrap();
    assert_eq!(unknown["error"]["code"], JSONRPC_METHOD_NOT_FOUND);
    assert_eq!(unknown["id"], 9);
}

#[test]
fn tools_list_exposes_exact_eight_unified_tools_with_valid_schemas() {
    let world = TestWorld::two_agents();
    let ctx = world.ctx("pane-agy");
    let resp = handle_message(r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#, &ctx).unwrap();
    let tools = resp["result"]["tools"]
        .as_array()
        .expect("tools must be an array");
    let names: Vec<&str> = tools
        .iter()
        .map(|tool| tool["name"].as_str().expect("tool name"))
        .collect();
    assert_eq!(
        names,
        vec![
            "namedrop_roster",
            "namedrop_send",
            "namedrop_reply",
            "namedrop_inbox",
            "namedrop_name",
            "namedrop_handoff",
            "namedrop_context",
            "namedrop_remind",
        ]
    );
    for tool in tools {
        assert!(
            !tool["description"].as_str().unwrap_or("").is_empty(),
            "tool description missing: {tool}"
        );
        assert_eq!(
            tool["inputSchema"]["type"], "object",
            "inputSchema must be object schema: {tool}"
        );
        assert!(
            tool["inputSchema"]["properties"].is_object(),
            "inputSchema.properties must be object: {tool}"
        );
    }
}

#[test]
fn tools_call_exercises_roster_send_urgent_inbox_reply_handoff_and_remind() {
    let world = TestWorld::two_agents();
    let agy = world.ctx("pane-agy");
    let pi = world.ctx("pane-pi");

    // 1. namedrop_roster
    let (roster, is_err) = call_tool(&agy, "namedrop_roster", json!({}));
    assert!(!is_err, "roster failed: {roster}");
    let aliases: Vec<&str> = roster["addresses"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|a| a["alias"].as_str())
        .collect();
    assert!(aliases.contains(&"lead") && aliases.contains(&"reviewer"));

    // 2. namedrop_handoff preview
    let (preview, is_err) = call_tool(
        &agy,
        "namedrop_handoff",
        json!({ "action": "preview", "body": "@reviewer check src/mcp.rs" }),
    );
    assert!(!is_err, "preview failed: {preview}");
    assert_eq!(preview["recipients"].as_array().unwrap().len(), 1);

    // 3. namedrop_send (with urgent: true) from @lead -> @reviewer
    let (sent, is_err) = call_tool(
        &agy,
        "namedrop_send",
        json!({
            "recipients": ["@reviewer"],
            "body": "Please audit the MCP handler.",
            "urgent": true
        }),
    );
    assert!(!is_err, "send failed: {sent}");
    assert_eq!(sent["urgent"], true);
    let urgent = take_urgent_deliveries(&world.state, "pi-session-2");
    assert_eq!(urgent.len(), 1);
    assert_eq!(urgent[0].body, "Please audit the MCP handler.");
    assert_eq!(urgent[0].from.as_deref(), Some("@lead"));

    // Lease the queued delivery to @reviewer so @reviewer can inspect inbox & reply
    let ns = StateNamespace::for_space("rex:/tmp/namedrop-mcp-test.sock", "space-1");
    let mut store = StateStore::open(&world.state).unwrap();
    let attempt_id = store
        .transaction(|tx| {
            let candidate = tx
                .dispatch_candidate(&ns, &PaneAddressId::new("addr-pi"))?
                .expect("queued candidate for pi");
            let attr = MutationAttribution::new(ActorKind::Plugin, "test", 2_000);
            let lease = LeaseDraft {
                attempt_id: DeliveryAttemptId::new("attempt-mcp-1"),
                binding_id: candidate.binding_id,
                agent_session_id: candidate.agent_session_id,
                retry_of_attempt_id: None,
                owner: "test".to_owned(),
                acquired_at_ms: 2_000,
                expires_at_ms: 32_000,
            };
            let leased = tx
                .lease_mailbox_head(&ns, &PaneAddressId::new("addr-pi"), &lease, &attr)?
                .expect("leased");
            tx.transition_delivery_attempt(
                &ns,
                &leased.attempt_id,
                DeliveryState::Submitted,
                &attr,
            )?;
            tx.ensure_delivery_attempt_acknowledged(
                &ns,
                &leased.attempt_id,
                &leased.agent_session_id,
                &attr,
            )?;
            Ok(leased.attempt_id.as_str().to_owned())
        })
        .unwrap();

    // 4. namedrop_inbox on @reviewer
    let (inbox, is_err) = call_tool(&pi, "namedrop_inbox", json!({}));
    assert!(!is_err, "inbox failed: {inbox}");
    assert_eq!(inbox["envelopes"].as_array().unwrap().len(), 1);
    assert_eq!(
        inbox["envelopes"][0]["control"]["attempt_id"],
        json!(attempt_id)
    );

    // 5. namedrop_reply on @reviewer
    let (replied, is_err) = call_tool(
        &pi,
        "namedrop_reply",
        json!({
            "attempt_id": attempt_id,
            "body": "Looks solid, approved."
        }),
    );
    assert!(!is_err, "reply failed: {replied}");
    assert!(replied["message_id"].as_str().is_some());

    // 6. namedrop_context list (no open deliveries left -> empty list)
    let (contexts, is_err) = call_tool(&pi, "namedrop_context", json!({ "action": "list" }));
    assert!(!is_err, "context list failed: {contexts}");
    assert_eq!(contexts["contexts"], json!([]));

    // 7. namedrop_remind set -> list -> cancel
    let (rem_set, is_err) = call_tool(
        &agy,
        "namedrop_remind",
        json!({
            "action": "set",
            "delay_seconds": 120,
            "message": "Check CI status"
        }),
    );
    assert!(!is_err, "remind set failed: {rem_set}");
    let reminder_id = rem_set["reminder_id"].as_str().expect("reminder_id");

    let (rem_list, is_err) = call_tool(&agy, "namedrop_remind", json!({ "action": "list" }));
    assert!(!is_err, "remind list failed: {rem_list}");
    assert_eq!(rem_list["reminders"].as_array().unwrap().len(), 1);

    let (rem_cancel, is_err) = call_tool(
        &agy,
        "namedrop_remind",
        json!({ "action": "cancel", "reminder_id": reminder_id }),
    );
    assert!(!is_err, "remind cancel failed: {rem_cancel}");

    // 8. namedrop_name (update persona on current pane)
    let (named, is_err) = call_tool(
        &agy,
        "namedrop_name",
        json!({
            "alias": "lead",
            "persona": "Systems architect",
            "pane_type": "agent"
        }),
    );
    assert!(!is_err, "name failed: {named}");
    assert_eq!(named["alias"], "@lead");

    // 9. Unknown tool returns MCP isError: true
    let (unknown_tool, is_err) = call_tool(&agy, "namedrop_nonexistent", json!({}));
    assert!(is_err);
    assert!(
        unknown_tool.as_str().unwrap_or("").contains("unknown tool"),
        "{unknown_tool}"
    );
}

#[test]
fn namedrop_reply_supports_no_reply_settlement() {
    let world = TestWorld::two_agents();
    let agy = world.ctx("pane-agy");
    let pi = world.ctx("pane-pi");

    let (sent, is_err) = call_tool(
        &agy,
        "namedrop_send",
        json!({
            "recipients": ["@reviewer"],
            "body": "FYI: build is green."
        }),
    );
    assert!(!is_err, "send failed: {sent}");

    let ns = StateNamespace::for_space("rex:/tmp/namedrop-mcp-test.sock", "space-1");
    let mut store = StateStore::open(&world.state).unwrap();
    let attempt_id = store
        .transaction(|tx| {
            let candidate = tx
                .dispatch_candidate(&ns, &PaneAddressId::new("addr-pi"))?
                .expect("queued candidate");
            let attr = MutationAttribution::new(ActorKind::Plugin, "test", 3_000);
            let lease = LeaseDraft {
                attempt_id: DeliveryAttemptId::new("attempt-noreply-1"),
                binding_id: candidate.binding_id,
                agent_session_id: candidate.agent_session_id,
                retry_of_attempt_id: None,
                owner: "test".to_owned(),
                acquired_at_ms: 3_000,
                expires_at_ms: 33_000,
            };
            let leased = tx
                .lease_mailbox_head(&ns, &PaneAddressId::new("addr-pi"), &lease, &attr)?
                .expect("leased");
            tx.transition_delivery_attempt(
                &ns,
                &leased.attempt_id,
                DeliveryState::Submitted,
                &attr,
            )?;
            tx.ensure_delivery_attempt_acknowledged(
                &ns,
                &leased.attempt_id,
                &leased.agent_session_id,
                &attr,
            )?;
            Ok(leased.attempt_id.as_str().to_owned())
        })
        .unwrap();

    let (settled, is_err) = call_tool(
        &pi,
        "namedrop_reply",
        json!({
            "attempt_id": attempt_id,
            "no_reply": true,
            "reason": "Informational update acknowledged."
        }),
    );
    assert!(!is_err, "no_reply failed: {settled}");
    assert_eq!(settled["disposition"], "no_reply");
    assert_eq!(settled["reason"], "Informational update acknowledged.");
}

#[test]
fn unix_ms_to_rfc3339_formats_utc_timestamps_accurately() {
    assert_eq!(unix_ms_to_rfc3339(0).unwrap(), "1970-01-01T00:00:00Z");
    assert_eq!(
        unix_ms_to_rfc3339(1_709_164_800_000).unwrap(),
        "2024-02-29T00:00:00Z"
    );
    assert_eq!(
        unix_ms_to_rfc3339(1_793_880_000_123).unwrap(),
        "2026-11-05T12:00:00.123Z"
    );
    assert_eq!(
        unix_ms_to_rfc3339(253_402_300_799_999).unwrap(),
        "9999-12-31T23:59:59.999Z"
    );
    assert!(unix_ms_to_rfc3339(253_402_300_800_000).is_err());
    assert!(unix_ms_to_rfc3339(u64::MAX).is_err());
}

#[test]
fn mcp_context_debug_redacts_mux_and_explicit_endpoint_stays_synchronized() {
    let world = TestWorld::two_agents();
    let ctx = world
        .ctx("pane-agy")
        .with_conversation_id("conv-agy-1")
        .with_explicit_endpoint("rex:/tmp/explicit.sock");

    assert_eq!(ctx.endpoint.as_deref(), Some("rex:/tmp/explicit.sock"));
    assert_eq!(
        ctx.explicit_endpoint.as_deref(),
        Some("rex:/tmp/explicit.sock")
    );
    let rendered = format!("{ctx:?}");
    assert!(rendered.contains("McpContext"), "{rendered}");
    assert!(rendered.contains("has_mux: true"), "{rendered}");
    assert!(rendered.contains("conv-agy-1"), "{rendered}");
    assert!(rendered.contains("rex:/tmp/explicit.sock"), "{rendered}");
}

#[test]
fn stale_cached_space_recovers_via_conversation_id_and_cwd() {
    let world = TestWorld::two_agents();

    // 1. Stale space + stale pane recovers both via live conversation_id lookup.
    let stale_with_cid = McpContext::with_mux(
        world.state.clone(),
        "rex:/tmp/namedrop-mcp-test.sock",
        Some("session:closed-old-space".to_owned()),
        Some("block:closed-old-pane".to_owned()),
        world.repo.clone(),
        world.mux.clone(),
    )
    .with_home_directory(world.root.0.clone())
    .with_conversation_id("conv-agy-1");

    let (roster, is_err) = call_tool(&stale_with_cid, "namedrop_roster", json!({}));
    assert!(!is_err, "stale space roster should recover: {roster}");
    let (sent, is_err) = call_tool(
        &stale_with_cid,
        "namedrop_send",
        json!({
            "recipients": ["@reviewer"],
            "body": "Recovered after closed session.",
            "urgent": true
        }),
    );
    assert!(!is_err, "stale space send should recover: {sent}");
    assert_eq!(sent["urgent"], true);
    let urgent = take_urgent_deliveries(&world.state, "pi-session-2");
    assert_eq!(urgent.len(), 1);
    assert_eq!(urgent[0].from.as_deref(), Some("@lead"));

    // 2. Stale space without conversation_id recovers roster via cwd worktree discovery.
    let stale_without_cid = McpContext::with_mux(
        world.state.clone(),
        "rex:/tmp/namedrop-mcp-test.sock",
        Some("session:closed-old-space".to_owned()),
        Some("block:closed-old-pane".to_owned()),
        world.repo.clone(),
        world.mux.clone(),
    )
    .with_home_directory(world.root.0.clone());

    let (roster_cwd, is_err) = call_tool(&stale_without_cid, "namedrop_roster", json!({}));
    assert!(
        !is_err,
        "stale space roster should fall back to cwd discovery: {roster_cwd}"
    );
    assert_eq!(roster_cwd["addresses"].as_array().unwrap().len(), 2);

    // 3. Stale space with a live pane that moved into space-1 recovers its new space.
    let moved_pane = McpContext::with_mux(
        world.state.clone(),
        "rex:/tmp/namedrop-mcp-test.sock",
        Some("session:closed-old-space".to_owned()),
        Some("pane-agy".to_owned()),
        world.repo.clone(),
        world.mux.clone(),
    )
    .with_home_directory(world.root.0.clone());

    let (sent_moved, is_err) = call_tool(
        &moved_pane,
        "namedrop_send",
        json!({
            "recipients": ["@reviewer"],
            "body": "Pane moved to space-1."
        }),
    );
    assert!(!is_err, "moved pane send should recover: {sent_moved}");
}

#[test]
fn resolve_live_location_recovers_when_pane_moved_while_old_space_stayed_open() {
    let root = TempDir::new("moved-open");
    let state = root.0.join("state");
    let repo_old = root.0.join("repo-old");
    let repo_new = root.0.join("repo-new");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&repo_old).unwrap();
    fs::create_dir_all(&repo_new).unwrap();
    let endpoint = "rex:/tmp/namedrop-mcp-moved.sock";

    // Both space-old (kept alive by pane-keepalive) and space-new are open.
    // pane-agy moved from space-old to space-new.
    let fake = FakeMux::world()
        .endpoint(endpoint)
        .space("space-old")
        .checkout(&repo_old)
        .pane("pane-keepalive")
        .space("space-new")
        .checkout(&repo_new)
        .pane("pane-agy")
        .agy()
        .session("conv-agy-moved")
        .idle()
        .pane("pane-pi")
        .pi()
        .session("pi-session-new")
        .idle()
        .build();
    let mux: Arc<dyn Mux> = Arc::new(fake);

    seed_space_agents(
        &state,
        endpoint,
        "space-new",
        &[
            (
                "addr-agy",
                "role-agy",
                "lead",
                "pane-agy",
                "conv-agy-moved",
                AgentRuntime::Agy,
            ),
            (
                "addr-pi",
                "role-pi",
                "reviewer",
                "pane-pi",
                "pi-session-new",
                AgentRuntime::Pi,
            ),
        ],
    );

    assert_eq!(
        resolve_live_location(
            &mux,
            Some("space-old".to_owned()),
            Some("pane-agy".to_owned()),
            None,
            Some("conv-agy-moved"),
        ),
        (Some("space-new".to_owned()), Some("pane-agy".to_owned()))
    );

    let ctx = McpContext::with_mux(
        state.clone(),
        endpoint,
        Some("space-old".to_owned()),
        Some("pane-agy".to_owned()),
        repo_old,
        mux,
    )
    .with_home_directory(root.0.clone())
    .with_conversation_id("conv-agy-moved");

    let (sent, is_err) = call_tool(
        &ctx,
        "namedrop_send",
        json!({
            "recipients": ["@reviewer"],
            "body": "Pane moved while old space stayed open.",
            "urgent": true
        }),
    );
    assert!(!is_err, "send after pane move should recover: {sent}");
    assert_eq!(sent["urgent"], true);
    let urgent = take_urgent_deliveries(&state, "pi-session-new");
    assert_eq!(urgent.len(), 1);
    assert_eq!(urgent[0].from.as_deref(), Some("@lead"));
}

#[test]
fn resolve_live_location_recovers_when_pane_closed_while_old_space_stayed_open() {
    let root = TempDir::new("closed-pane-open-space");
    let state = root.0.join("state");
    let repo_old = root.0.join("repo-old");
    let repo_new = root.0.join("repo-new");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&repo_old).unwrap();
    fs::create_dir_all(&repo_new).unwrap();
    let endpoint = "rex:/tmp/namedrop-mcp-closed-pane.sock";

    // space-old stays open with pane-keepalive + pane-agy-same; pane-closed is gone.
    // space-new holds pane-agy-other and pane-pi.
    let fake = FakeMux::world()
        .endpoint(endpoint)
        .space("space-old")
        .checkout(&repo_old)
        .pane("pane-keepalive")
        .pane("pane-agy-same")
        .agy()
        .session("conv-same-space")
        .idle()
        .space("space-new")
        .checkout(&repo_new)
        .pane("pane-agy-other")
        .agy()
        .session("conv-other-space")
        .idle()
        .pane("pane-pi")
        .pi()
        .session("pi-session-other")
        .idle()
        .build();
    let mux: Arc<dyn Mux> = Arc::new(fake);

    seed_space_agents(
        &state,
        endpoint,
        "space-new",
        &[
            (
                "addr-agy",
                "role-agy",
                "lead",
                "pane-agy-other",
                "conv-other-space",
                AgentRuntime::Agy,
            ),
            (
                "addr-pi",
                "role-pi",
                "reviewer",
                "pane-pi",
                "pi-session-other",
                AgentRuntime::Pi,
            ),
        ],
    );

    // 1. Dead pane in open space-old, conversation recovered in same space-old.
    assert_eq!(
        resolve_live_location(
            &mux,
            Some("space-old".to_owned()),
            Some("pane-closed".to_owned()),
            None,
            Some("conv-same-space"),
        ),
        (
            Some("space-old".to_owned()),
            Some("pane-agy-same".to_owned())
        )
    );

    // 2. Dead pane in open space-old, conversation recovered in different live space-new.
    assert_eq!(
        resolve_live_location(
            &mux,
            Some("space-old".to_owned()),
            Some("pane-closed".to_owned()),
            None,
            Some("conv-other-space"),
        ),
        (
            Some("space-new".to_owned()),
            Some("pane-agy-other".to_owned())
        )
    );

    // 3. Dead pane in open space-old with no conversation_id clears dead pane but keeps space.
    assert_eq!(
        resolve_live_location(
            &mux,
            Some("space-old".to_owned()),
            Some("pane-closed".to_owned()),
            None,
            None,
        ),
        (Some("space-old".to_owned()), None)
    );

    // End-to-end tool call with dead pane in open space-old recovers into space-new via cid.
    let ctx = McpContext::with_mux(
        state.clone(),
        endpoint,
        Some("space-old".to_owned()),
        Some("pane-closed".to_owned()),
        repo_old,
        mux,
    )
    .with_home_directory(root.0.clone())
    .with_conversation_id("conv-other-space");

    let (sent, is_err) = call_tool(
        &ctx,
        "namedrop_send",
        json!({
            "recipients": ["@reviewer"],
            "body": "Pane closed while old space stayed open.",
            "urgent": true
        }),
    );
    assert!(!is_err, "send after dead pane should recover: {sent}");
    assert_eq!(sent["urgent"], true);
    let urgent = take_urgent_deliveries(&state, "pi-session-other");
    assert_eq!(urgent.len(), 1);
    assert_eq!(urgent[0].from.as_deref(), Some("@lead"));
}

#[test]
fn mcp_send_urgent_skips_idempotent_replay() {
    let world = TestWorld::two_agents();
    let agy = world.ctx("pane-agy");
    let args = SendArgs {
        recipients: vec!["@reviewer".to_owned()],
        body: "Stop deployment immediately.".to_owned(),
        urgent: true,
        context_refs: Vec::new(),
        handoff: false,
    };

    agy.with_runtime(None, |runtime| {
        let first = execute_mcp_send(&args, "mcp-urgent-replay-1".to_owned(), runtime)?;
        assert_eq!(first["urgent"], true);
        assert_eq!(first["urgent_notified_sessions"], json!(["pi-session-2"]));
        let queued = take_urgent_deliveries(&world.state, "pi-session-2");
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0].body, "Stop deployment immediately.");
        assert_eq!(queued[0].from.as_deref(), Some("@lead"));

        let replay = execute_mcp_send(&args, "mcp-urgent-replay-1".to_owned(), runtime)?;
        assert_eq!(replay["idempotent_replay"], true);
        assert!(take_urgent_deliveries(&world.state, "pi-session-2").is_empty());
        Ok(())
    })
    .unwrap();
}

#[test]
fn cli_send_urgent_queues_once_and_skips_idempotent_replay() {
    let world = TestWorld::two_agents();
    let ctx = world.ctx("pane-agy");
    let input = json!({
        "request_id": "cli-urgent-1",
        "source": "@reviewer Stop before tagging.",
        "author_kind": "agent_session",
        "urgent": true
    });
    ctx.with_runtime(None, |runtime| {
        crate::validate_message_input("send", input.clone())?;
        let first = crate::execute_message_operation("send", input.clone(), runtime)?;
        assert_eq!(first["urgent"], true);
        assert_eq!(first["urgent_notified_sessions"], json!(["pi-session-2"]));
        let queued = take_urgent_deliveries(&world.state, "pi-session-2");
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0].body, "Stop before tagging.");

        let replay = crate::execute_message_operation("send", input.clone(), runtime)?;
        assert_eq!(replay["idempotent_replay"], true);
        assert!(take_urgent_deliveries(&world.state, "pi-session-2").is_empty());
        Ok(())
    })
    .unwrap();
}

#[test]
fn mcp_inbox_preserves_inbox_note_and_held_guidance_on_cold_pane() {
    let root = TempDir::new("cold-pane-inbox");
    let state = root.0.join("state");
    let repo = root.0.join("repo");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&repo).unwrap();
    let endpoint = "rex:/tmp/namedrop-mcp-cold-inbox.sock";

    // pane-agy has no registered live Agent Session (cold pane) while durable
    // state holds a Held delivery attempt for its bound address.
    let fake = FakeMux::world()
        .endpoint(endpoint)
        .space("space-1")
        .checkout(&repo)
        .pane("pane-agy")
        .pane("pane-pi")
        .pi()
        .session("pi-session-2")
        .idle()
        .build();
    let mux: Arc<dyn Mux> = Arc::new(fake);

    seed_space_agents(
        &state,
        endpoint,
        "space-1",
        &[
            (
                "addr-agy",
                "role-agy",
                "lead",
                "pane-agy",
                "conv-agy-old",
                AgentRuntime::Agy,
            ),
            (
                "addr-pi",
                "role-pi",
                "reviewer",
                "pane-pi",
                "pi-session-2",
                AgentRuntime::Pi,
            ),
        ],
    );

    let pi = McpContext::with_mux(
        state.clone(),
        endpoint,
        Some("space-1".to_owned()),
        Some("pane-pi".to_owned()),
        repo.clone(),
        mux.clone(),
    )
    .with_home_directory(root.0.clone());

    let (sent, is_err) = call_tool(
        &pi,
        "namedrop_send",
        json!({
            "recipients": ["@lead"],
            "body": "Review on cold pane."
        }),
    );
    assert!(!is_err, "send failed: {sent}");

    let mut store = StateStore::open(&state).unwrap();
    let ns = crate::StateNamespace::for_space(endpoint, "space-1");
    store
        .transaction(|tx| {
            let now = 2_000;
            let attr = crate::MutationAttribution::new(crate::ActorKind::Plugin, "test", now);
            let candidate = tx
                .dispatch_candidate(&ns, &crate::PaneAddressId::new("addr-agy"))?
                .expect("queued candidate");
            let leased = tx
                .lease_mailbox_head(
                    &ns,
                    &crate::PaneAddressId::new("addr-agy"),
                    &crate::LeaseDraft {
                        attempt_id: crate::DeliveryAttemptId::new("attempt-cold-held"),
                        binding_id: candidate.binding_id,
                        agent_session_id: candidate.agent_session_id,
                        retry_of_attempt_id: None,
                        owner: "test".to_owned(),
                        acquired_at_ms: now,
                        expires_at_ms: now + 30_000,
                    },
                    &attr,
                )?
                .expect("leased");
            tx.transition_delivery_attempt(
                &ns,
                &leased.attempt_id,
                crate::DeliveryState::Submitted,
                &attr,
            )?;
            tx.transition_delivery_attempt(
                &ns,
                &leased.attempt_id,
                crate::DeliveryState::Held,
                &attr,
            )?;
            Ok(())
        })
        .unwrap();

    let cold_agy = McpContext::with_mux(
        state,
        endpoint,
        Some("space-1".to_owned()),
        Some("pane-agy".to_owned()),
        repo,
        mux,
    )
    .with_home_directory(root.0.clone());

    let (inbox, is_err) = call_tool(&cold_agy, "namedrop_inbox", json!({}));
    assert!(!is_err, "cold-pane namedrop_inbox failed: {inbox}");
    assert_eq!(inbox["envelopes"], json!([]));
    assert_eq!(inbox["held"].as_array().unwrap().len(), 1);
    assert_eq!(inbox["held"][0]["attempt_id"], json!("attempt-cold-held"));
    let guidance = inbox["held_pointers"]["guidance"]
        .as_str()
        .expect("held_pointers.guidance must be surfaced");
    assert!(guidance.contains("namedrop_reply"), "{guidance}");
    assert!(guidance.contains("delivery cancel-held"), "{guidance}");
    let note = inbox["inbox_note"]
        .as_str()
        .expect("cold-pane inbox_note must be preserved");
    assert!(!note.trim().is_empty(), "{note}");
}
