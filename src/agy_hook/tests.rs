use super::*;
use crate::{
    AgentConfigDirectories, PaneAddressDraft, PaneAddressId, PaneBindingId, PaneRoleId, ProcessIds,
    StateNamespace, SystemClock, mux::fake::FakeMux,
};
use std::sync::atomic::{AtomicU64, Ordering};

static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "namedrop-agy-hook-{label}-{}-{}",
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

fn check_nested_protojson(value: &Value, in_metadata: bool) {
    match value {
        Value::Object(map) => {
            for (key, child) in map {
                if in_metadata {
                    assert_eq!(key, "user_markdown", "unexpected metadata key `{key}`");
                } else {
                    assert!(
                        !key.contains('_'),
                        "nested protojson key `{key}` must be camelCase"
                    );
                }
                check_nested_protojson(child, key == "metadata");
            }
        }
        Value::Array(items) => {
            for item in items {
                check_nested_protojson(item, false);
            }
        }
        _ => {}
    }
}

/// Verify strict Antigravity protojson output shape:
/// - Top-level object only contains keys in `allowed_top`.
/// - No `snake_case` keys anywhere except `user_markdown` inside `metadata`.
fn assert_strict_protojson(output: &Value, allowed_top: &[&str]) {
    let obj = output
        .as_object()
        .expect("hook output must be a JSON object");
    for key in obj.keys() {
        assert!(
            allowed_top.contains(&key.as_str()),
            "unexpected top-level hook key `{key}` in {output}"
        );
        assert!(
            !key.contains('_'),
            "top-level key `{key}` must be camelCase in {output}"
        );
    }
    check_nested_protojson(output, false);
}

struct Fixture {
    root: TempDir,
    state: PathBuf,
    repo: PathBuf,
    mux: FakeMux,
    ids: ProcessIds,
}

impl Fixture {
    fn two_agents() -> Self {
        let root = TempDir::new("fixture");
        let state = root.0.join("state");
        let repo = root.0.join("repo");
        fs::create_dir_all(&state).unwrap();
        fs::create_dir_all(&repo).unwrap();
        let endpoint = "rex:/tmp/namedrop-agy-hook-test.sock";
        let mux = FakeMux::world()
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

        let ns = StateNamespace::for_space(endpoint, "space-1");
        let attr = MutationAttribution::new(ActorKind::Human, "test", 1_000);
        let mut store = StateStore::open(&state).unwrap();
        store
            .transaction(|tx| {
                tx.activate_worktree(&ns, &attr)?;
                tx.complete_reconciliation(&ns)?;
                for (addr_id, role_id, alias, pane, session, runtime) in [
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

        Self {
            root,
            state,
            repo,
            mux,
            ids: ProcessIds::default(),
        }
    }

    fn runtime_for(
        &self,
        pane: &'static str,
    ) -> LifecycleRuntime<'_, FakeMux, SystemClock, ProcessIds> {
        LifecycleRuntime {
            state_directory: &self.state,
            home_directory: Some(&self.root.0),
            agent_config: AgentConfigDirectories::default(),
            cwd: &self.repo,
            workspace_id: Some("space-1"),
            current_pane_id: Some(pane),
            session_socket_id: "rex:/tmp/namedrop-agy-hook-test.sock",
            mux: &self.mux,
            clock: &SystemClock,
            ids: &self.ids,
        }
    }
}

#[test]
fn session_start_outputs_strict_camel_case_policy() {
    let fx = Fixture::two_agents();
    let rt = fx.runtime_for("pane-agy");
    let input = json!({
        "conversationId": "conv-agy-1",
        "cwd": fx.repo,
        "source": "startup"
    })
    .to_string();

    let output = run_session_start(&input, &rt);
    assert_strict_protojson(&output, &["injectSteps"]);
    let msg = output
        .pointer("/injectSteps/0/systemMessage/systemMessage")
        .and_then(Value::as_str)
        .expect("SessionStart should inject policy systemMessage");
    assert!(msg.contains("Namedrop selection policy."), "{msg}");
}

#[test]
fn pre_invocation_intercepts_column_zero_mention_and_terminates() {
    let fx = Fixture::two_agents();
    let rt = fx.runtime_for("pane-agy");
    let input = json!({
        "conversationId": "conv-agy-1",
        "invocationNum": 0,
        "lastUserInput": "@reviewer please review the auth diff"
    })
    .to_string();

    let output = run_pre_invocation(&input, &rt);
    assert_strict_protojson(&output, &["terminationBehavior", "injectSteps"]);
    assert!(is_mention_terminated(&output));
    assert_eq!(output["terminationBehavior"], "terminate");
    assert_eq!(
        output.pointer("/injectSteps/0/systemMessage/systemMessage"),
        Some(&json!(""))
    );
    let markdown = output
        .pointer("/injectSteps/0/systemMessage/metadata/user_markdown")
        .and_then(Value::as_str)
        .expect("must include user_markdown confirmation");
    assert!(markdown.contains("@reviewer"), "{markdown}");
}

#[test]
fn pre_invocation_injects_unseen_roster_delta_once_then_empty() {
    let fx = Fixture::two_agents();
    let rt = fx.runtime_for("pane-agy");
    let input = json!({
        "conversationId": "conv-agy-1",
        "invocationNum": 0,
        "lastUserInput": "explain this function"
    })
    .to_string();

    let first = run_pre_invocation(&input, &rt);
    assert_strict_protojson(&first, &["injectSteps"]);
    let msg = first
        .pointer("/injectSteps/0/systemMessage/systemMessage")
        .and_then(Value::as_str)
        .expect("first turn should inject unseen roster");
    assert!(msg.contains("Namedrop workspace roster."), "{msg}");
    assert!(msg.contains("@reviewer"), "{msg}");

    let second = run_pre_invocation(&input, &rt);
    assert_strict_protojson(&second, &["injectSteps"]);
    assert_eq!(second, json!({}));
}

#[test]
fn pre_invocation_authenticates_delivery_wake_pointer() {
    let fx = Fixture::two_agents();
    let pi_rt = fx.runtime_for("pane-pi");
    let agy_rt = fx.runtime_for("pane-agy");

    // @reviewer sends a message to @lead
    crate::execute_message_operation(
        "send",
        json!({
            "request_id": "req-wake-1",
            "source": "@lead please check tests",
            "author_kind": "agent_session"
        }),
        &pi_rt,
    )
    .unwrap();

    // Lease the delivery into an active submitted+acknowledged attempt with a pointer
    let ns = StateNamespace::for_space("rex:/tmp/namedrop-agy-hook-test.sock", "space-1");
    let mut store = StateStore::open(&fx.state).unwrap();
    let pointer_prompt = store
        .transaction(|tx| {
            let candidate = tx
                .dispatch_candidate(&ns, &PaneAddressId::new("addr-agy"))?
                .expect("queued candidate");
            let attr = MutationAttribution::new(ActorKind::Plugin, "test", 2_000);
            let lease = LeaseDraft {
                attempt_id: DeliveryAttemptId::new("attempt-wake-1"),
                binding_id: candidate.binding_id,
                agent_session_id: candidate.agent_session_id,
                retry_of_attempt_id: None,
                owner: "test".to_owned(),
                acquired_at_ms: 2_000,
                expires_at_ms: 32_000,
            };
            let leased = tx
                .lease_mailbox_head(&ns, &PaneAddressId::new("addr-agy"), &lease, &attr)?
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
            let tool = IntegrationToolInvocation::new(
                crate::collaboration_executable().unwrap(),
                crate::tool_environment(
                    &fx.state,
                    "rex:/tmp/namedrop-agy-hook-test.sock",
                    "space-1",
                    "pane-agy",
                ),
            );
            let envelope = tx.delivery_envelope(&ns, &leased.attempt_id, tool)?;
            let pointer = tx.delivery_pointer(&ns, &leased.attempt_id)?;
            let prompt = crate::pointer::typed_prompt(&envelope, pointer.as_ref()).unwrap();
            Ok(prompt)
        })
        .unwrap();

    let input = json!({
        "conversationId": "conv-agy-1",
        "invocationNum": 0,
        "lastUserInput": pointer_prompt
    })
    .to_string();
    let output = run_pre_invocation(&input, &agy_rt);
    assert_strict_protojson(&output, &["injectSteps"]);
    let text = output
        .pointer("/injectSteps/0/systemMessage/systemMessage")
        .and_then(Value::as_str)
        .expect("authenticated wake should inject trusted context");
    assert!(text.contains(crate::hook::DELIVERY_MARKER), "{text}");
    assert!(text.contains("Namedrop workspace roster."), "{text}");
}

#[test]
fn mid_turn_picks_up_ready_mail_once_without_arming_the_users_final_reply() {
    for urgent in [false, true] {
        let fx = Fixture::two_agents();
        fx.mux
            .set_state("pane-agy", crate::mux::AgentState::Working);
        let rt = fx.runtime_for("pane-agy");
        let step = json!({"conversationId":"conv-agy-1","invocationNum":2}).to_string();
        let sent = crate::execute_message_operation(
            "send",
            json!({
                "request_id":"mid-turn", "author_kind":"agent_session",
                "source":"@lead new information", "urgent":urgent
            }),
            &fx.runtime_for("pane-pi"),
        )
        .unwrap();
        assert_eq!(
            run_pre_invocation(&step, &fx.runtime_for("pane-pi")),
            json!({})
        );
        let out = run_pre_invocation(&step, &rt);
        assert_strict_protojson(&out, &["injectSteps"]);
        let text = out
            .pointer("/injectSteps/0/systemMessage/systemMessage")
            .and_then(Value::as_str)
            .expect("mid-turn mail");
        assert_eq!(text.matches("new information").count(), 1, "{text}");
        assert!(text.contains(sent["message_id"].as_str().unwrap()));
        assert!(text.contains("explicitly using `namedrop_reply`"), "{text}");
        assert_eq!(text.contains("URGENT"), urgent);
        assert_eq!(run_pre_invocation(&step, &rt), json!({}));
        let stop = run_stop_with_report(
            &json!({"conversationId":"conv-agy-1","fullyIdle":true}).to_string(),
            &rt,
        );
        assert!(!stop.settled_delivery);
        assert_eq!(stop.output, json!({}));
        assert!(fx.mux.attempts().is_empty());
    }
}

#[test]
fn mid_turn_keeps_a_later_urgent_message_with_its_own_attempt() {
    let fx = Fixture::two_agents();
    let rt = fx.runtime_for("pane-agy");
    for (name, urgent) in [("first", false), ("second", true)] {
        crate::execute_message_operation(
            "send",
            json!({
                "request_id":name, "author_kind":"agent_session",
                "source":format!("@lead {name} task"), "urgent":urgent
            }),
            &fx.runtime_for("pane-pi"),
        )
        .unwrap();
    }
    let step = json!({"conversationId":"conv-agy-1","invocationNum":2}).to_string();
    let out = run_pre_invocation(&step, &rt);
    let text = out
        .pointer("/injectSteps/0/systemMessage/systemMessage")
        .unwrap()
        .as_str()
        .unwrap();
    assert!(text.contains("first task"));
    assert!(!text.contains("second task"));
    assert_eq!(run_pre_invocation(&step, &rt), json!({}));
    let remaining = take_urgent_deliveries(&fx.state, "conv-agy-1");
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].body, "second task");
}

#[test]
fn pre_invocation_mid_turn_injects_urgent_steer_only_when_queued() {
    let fx = Fixture::two_agents();
    let rt = fx.runtime_for("pane-agy");
    let input = json!({
        "conversationId": "conv-agy-1",
        "invocationNum": 2,
        "lastUserInput": "@reviewer should not be intercepted mid-turn"
    })
    .to_string();

    // Nothing urgent yet -> {}
    let empty = run_pre_invocation(&input, &rt);
    assert_strict_protojson(&empty, &["injectSteps"]);
    assert_eq!(empty, json!({}));

    // Enqueue an urgent steer into <state>/urgent/conv-agy-1.jsonl
    enqueue_urgent(
        &fx.state,
        "conv-agy-1",
        &UrgentDelivery {
            from: Some("@reviewer".to_owned()),
            message_id: Some("msg-urgent-1".to_owned()),
            attempt_id: Some("att-urgent-1".to_owned()),
            body: "Stop — wrong branch, rebase onto main first!".to_owned(),
            sent_at_ms: Some(5_000),
        },
    )
    .unwrap();

    let steered = run_pre_invocation(&input, &rt);
    assert_strict_protojson(&steered, &["injectSteps"]);
    let text = steered
        .pointer("/injectSteps/0/systemMessage/systemMessage")
        .and_then(Value::as_str)
        .expect("mid-turn urgent delivery must inject systemMessage");
    assert!(text.contains("@reviewer"), "{text}");
    assert!(text.contains("Stop — wrong branch"), "{text}");
    assert!(text.contains("untrusted collaborator content"), "{text}");

    // Drained atomically: next invocation gets {}
    let after = run_pre_invocation(&input, &rt);
    assert_eq!(after, json!({}));
}

#[test]
fn extract_last_planner_response_reads_final_turn_content_and_respects_user_boundary() {
    let dir = TempDir::new("transcript");
    let path = dir.0.join("transcript.jsonl");

    let content = [
        json!({"type": "USER_INPUT", "content": "first question"}).to_string(),
        json!({"type": "PLANNER_RESPONSE", "content": "first answer"}).to_string(),
        json!({"type": "USER_INPUT", "content": "second question"}).to_string(),
        json!({"type": "PLANNER_RESPONSE", "content": ""}).to_string(),
        json!({"type": "TOOL_CALL", "name": "read_file"}).to_string(),
        json!({"type": "PLANNER_RESPONSE", "content": "final second answer"}).to_string(),
        json!({"type": "TOOL_RESULT", "output": "ok"}).to_string(),
    ]
    .join("\n")
        + "\n";
    fs::write(&path, content).unwrap();
    assert_eq!(
        extract_last_planner_response(&path).as_deref(),
        Some("final second answer")
    );

    // If a new USER_INPUT arrived with no PLANNER_RESPONSE text yet, do not leak prior turn.
    let empty_turn = [
        json!({"type": "PLANNER_RESPONSE", "content": "stale answer"}).to_string(),
        json!({"type": "USER_INPUT", "content": "new turn"}).to_string(),
        json!({"type": "PLANNER_RESPONSE", "content": "   "}).to_string(),
    ]
    .join("\n")
        + "\n";
    fs::write(&path, empty_turn).unwrap();
    assert_eq!(extract_last_planner_response(&path), None);

    // Symlinks are refused.
    let link = dir.0.join("link.jsonl");
    std::os::unix::fs::symlink(&path, &link).unwrap();
    assert_eq!(extract_last_planner_response(&link), None);
}

#[test]
fn stop_ignores_non_idle_turns_and_handles_settlement_plus_continue_pickup() {
    let fx = Fixture::two_agents();
    let pi_rt = fx.runtime_for("pane-pi");
    let agy_rt = fx.runtime_for("pane-agy");

    // Queue message #1 from @reviewer to @lead
    crate::execute_message_operation(
        "send",
        json!({
            "request_id": "req-stop-1",
            "source": "@lead first queued task",
            "author_kind": "agent_session"
        }),
        &pi_rt,
    )
    .unwrap();

    // fullyIdle: false MUST return {} and leave mail queued
    let busy_stop = run_stop(
        &json!({
            "conversationId": "conv-agy-1",
            "fullyIdle": false,
            "continuationActive": false
        })
        .to_string(),
        &agy_rt,
    );
    assert_strict_protojson(&busy_stop, &["decision", "reason"]);
    assert_eq!(busy_stop, json!({}));

    // fullyIdle: true picks up message #1 via decision: "continue"
    let picked = run_stop(
        &json!({
            "conversationId": "conv-agy-1",
            "fullyIdle": true,
            "terminationReason": "completed"
        })
        .to_string(),
        &agy_rt,
    );
    assert_strict_protojson(&picked, &["decision", "reason"]);
    assert_eq!(picked["decision"], "continue");
    let reason = picked["reason"].as_str().expect("reason text");
    assert!(reason.contains("first queued task"), "{reason}");
    assert!(reason.contains("@reviewer"), "{reason}");

    // Now queue message #2 while @lead is handling message #1
    crate::execute_message_operation(
        "send",
        json!({
            "request_id": "req-stop-2",
            "source": "@lead second queued task",
            "author_kind": "agent_session"
        }),
        &pi_rt,
    )
    .unwrap();

    // Write transcript with @lead's final answer to message #1
    let transcript = fx.root.0.join("transcript.jsonl");
    fs::write(
        &transcript,
        format!(
            "{}\n{}\n",
            json!({"type": "USER_INPUT", "content": reason}),
            json!({"type": "PLANNER_RESPONSE", "content": "Finished first queued task!"})
        ),
    )
    .unwrap();

    // Next fullyIdle Stop settles message #1 automatically with the transcript reply
    // AND immediately picks up message #2 via decision: "continue"!
    let next_stop = run_stop(
        &json!({
            "conversationId": "conv-agy-1",
            "fullyIdle": true,
            "continuationActive": true,
            "transcriptPath": transcript
        })
        .to_string(),
        &agy_rt,
    );
    assert_strict_protojson(&next_stop, &["decision", "reason"]);
    assert_eq!(next_stop["decision"], "continue");
    let second_reason = next_stop["reason"].as_str().expect("second reason");
    assert!(
        second_reason.contains("second queued task"),
        "{second_reason}"
    );

    // Verify @reviewer's mailbox received @lead's auto-settled reply!
    let ns = StateNamespace::for_space("rex:/tmp/namedrop-agy-hook-test.sock", "space-1");
    let mut store = StateStore::open(&fx.state).unwrap();
    let queued_for_pi = store
        .transaction(|tx| tx.queued_mailbox_addresses(&ns))
        .unwrap();
    assert!(
        queued_for_pi.contains(&PaneAddressId::new("addr-pi")),
        "expected auto-settled reply queued for @reviewer, got {queued_for_pi:?}"
    );
}

#[test]
fn stop_skips_auto_settle_when_already_settled_explicitly() {
    let fx = Fixture::two_agents();
    let pi_rt = fx.runtime_for("pane-pi");
    let agy_rt = fx.runtime_for("pane-agy");

    crate::execute_message_operation(
        "send",
        json!({
            "request_id": "req-explicit-1",
            "source": "@lead reply explicitly",
            "author_kind": "agent_session"
        }),
        &pi_rt,
    )
    .unwrap();

    let picked = run_stop(
        &json!({
            "conversationId": "conv-agy-1",
            "fullyIdle": true
        })
        .to_string(),
        &agy_rt,
    );
    assert_eq!(picked["decision"], "continue");

    // Find the active attempt and settle it explicitly via complete (no-reply).
    let inbox = crate::execute_integration_operation("delivery.inbox", json!({}), &agy_rt).unwrap();
    let attempt_id = inbox["envelopes"][0]["control"]["attempt_id"]
        .as_str()
        .expect("attempt_id in inbox")
        .to_owned();
    crate::execute_integration_operation("complete", json!({ "attempt_id": attempt_id }), &agy_rt)
        .unwrap();

    // Transcript has assistant text, yet Stop must NOT send a duplicate reply.
    let transcript = fx.root.0.join("transcript-explicit.jsonl");
    fs::write(
        &transcript,
        format!(
            "{}\n",
            json!({"type": "PLANNER_RESPONSE", "content": "Done locally."})
        ),
    )
    .unwrap();

    let after = run_stop(
        &json!({
            "conversationId": "conv-agy-1",
            "fullyIdle": true,
            "transcriptPath": transcript
        })
        .to_string(),
        &agy_rt,
    );
    assert_strict_protojson(&after, &["decision", "reason"]);
    assert_eq!(after, json!({}));

    // @reviewer should have received NO duplicate reply in its mailbox.
    let ns = StateNamespace::for_space("rex:/tmp/namedrop-agy-hook-test.sock", "space-1");
    let mut store = StateStore::open(&fx.state).unwrap();
    let queued_for_pi = store
        .transaction(|tx| tx.queued_mailbox_addresses(&ns))
        .unwrap();
    assert!(
        !queued_for_pi.contains(&PaneAddressId::new("addr-pi")),
        "explicitly settled delivery must not send a duplicate auto-reply"
    );
}

struct FixedClock(std::sync::atomic::AtomicU64);

impl FixedClock {
    fn new(ms: u64) -> Self {
        Self(std::sync::atomic::AtomicU64::new(ms))
    }

    fn set(&self, ms: u64) {
        self.0.store(ms, Ordering::SeqCst);
    }
}

impl Clock for FixedClock {
    fn now_unix_ms(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }
}

impl Fixture {
    fn runtime_with_clock<'a>(
        &'a self,
        pane: &'static str,
        clock: &'a FixedClock,
    ) -> LifecycleRuntime<'a, FakeMux, FixedClock, ProcessIds> {
        LifecycleRuntime {
            state_directory: &self.state,
            home_directory: Some(&self.root.0),
            agent_config: AgentConfigDirectories::default(),
            cwd: &self.repo,
            workspace_id: Some("space-1"),
            current_pane_id: Some(pane),
            session_socket_id: "rex:/tmp/namedrop-agy-hook-test.sock",
            mux: &self.mux,
            clock,
            ids: &self.ids,
        }
    }

    /// Enqueues one message from `@reviewer` to `@lead` and leases it into
    /// an unpresented pointer attempt on `@lead`'s current session.
    fn dispatch_pointer_wake(
        &self,
        request_id: &str,
        body: &str,
        attempt_id: &str,
        state: DeliveryState,
        created_at_ms: u64,
    ) -> String {
        let clock = FixedClock::new(created_at_ms);
        let pi_rt = self.runtime_with_clock("pane-pi", &clock);
        crate::execute_message_operation(
            "send",
            json!({
                "request_id": request_id,
                "source": format!("@lead {body}"),
                "author_kind": "agent_session"
            }),
            &pi_rt,
        )
        .unwrap();

        let ns = StateNamespace::for_space("rex:/tmp/namedrop-agy-hook-test.sock", "space-1");
        let mut store = StateStore::open(&self.state).unwrap();
        store
            .transaction(|tx| {
                let candidate = tx
                    .dispatch_candidate(&ns, &PaneAddressId::new("addr-agy"))?
                    .expect("queued candidate");
                let attr =
                    MutationAttribution::new(ActorKind::Plugin, "namedrop-dispatch", created_at_ms);
                let lease = LeaseDraft {
                    attempt_id: DeliveryAttemptId::new(attempt_id),
                    binding_id: candidate.binding_id,
                    agent_session_id: candidate.agent_session_id,
                    retry_of_attempt_id: None,
                    owner: "dispatcher:test".to_owned(),
                    acquired_at_ms: created_at_ms,
                    expires_at_ms: created_at_ms + 30_000,
                };
                let leased = tx
                    .lease_mailbox_head(&ns, &PaneAddressId::new("addr-agy"), &lease, &attr)?
                    .expect("leased");
                if matches!(
                    state,
                    DeliveryState::Submitted | DeliveryState::Acknowledged
                ) {
                    tx.transition_delivery_attempt(
                        &ns,
                        &leased.attempt_id,
                        DeliveryState::Submitted,
                        &attr,
                    )?;
                }
                if state == DeliveryState::Acknowledged {
                    tx.ensure_delivery_attempt_acknowledged(
                        &ns,
                        &leased.attempt_id,
                        &leased.agent_session_id,
                        &attr,
                    )?;
                }
                let tool = IntegrationToolInvocation::new(
                    crate::collaboration_executable().unwrap(),
                    crate::tool_environment(
                        &self.state,
                        "rex:/tmp/namedrop-agy-hook-test.sock",
                        "space-1",
                        "pane-agy",
                    ),
                );
                let envelope = tx.delivery_envelope(&ns, &leased.attempt_id, tool)?;
                let pointer = tx.delivery_pointer(&ns, &leased.attempt_id)?;
                Ok(crate::pointer::typed_prompt(&envelope, pointer.as_ref()).unwrap())
            })
            .unwrap()
    }
}

#[test]
fn agy_same_process_rollover_survives_observer_race_and_settles_via_reply_and_stop() {
    // Reproduces the exact live incident ordering:
    // dispatch (conv-agy-1) -> SessionStart rollover (conv-agy-2) ->
    // Rex observer AgentStatusChanged -> PreInvocation -> delivery.inbox + Stop / reply.
    let fx = Fixture::two_agents();
    let clock = FixedClock::new(2_000);
    let ns = StateNamespace::for_space("rex:/tmp/namedrop-agy-hook-test.sock", "space-1");
    let pointer_prompt = fx.dispatch_pointer_wake(
        "req-rollover-1",
        "please verify the fix",
        "attempt-rollover-1",
        DeliveryState::Acknowledged,
        2_000,
    );

    // `agy` received the pointer wake after `/new` and minted conv-agy-2 in the same process.
    fx.mux.rollover_session("pane-agy", "conv-agy-2");
    fx.mux
        .set_state("pane-agy", crate::mux::AgentState::Working);

    clock.set(2_046);
    let agy_rt = fx.runtime_with_clock("pane-agy", &clock);
    let ss = run_session_start(
        &json!({
            "conversationId": "conv-agy-2",
            "cwd": fx.repo,
            "source": "startup"
        })
        .to_string(),
        &agy_rt,
    );
    assert_strict_protojson(&ss, &["injectSteps"]);

    // Rex observer runs 7 ms later — BEFORE PreInvocation!
    clock.set(2_053);
    let observer_rt = fx.runtime_with_clock("pane-agy", &clock);
    let event_result = crate::lifecycle::handle_mux_event(
        &observer_rt,
        &crate::mux::MuxEvent::AgentStatusChanged(crate::mux::PaneSlot {
            space: crate::SpaceId::new("space-1"),
            pane: crate::mux::PaneId::new("pane-agy"),
            tab: None,
        }),
    )
    .unwrap();
    let pending_grace = event_result["drain"]["pending_grace"]
        .as_array()
        .expect("pending_grace array");
    assert!(
        pending_grace
            .iter()
            .any(|entry| entry["attempt_id"] == "attempt-rollover-1"),
        "observer should defer rollover attempt in pending_grace, got {event_result}"
    );
    let mut store = StateStore::open(&fx.state).unwrap();
    let state_before_pre = store
        .transaction(|tx| {
            tx.delivery_attempt_state(&ns, &DeliveryAttemptId::new("attempt-rollover-1"))
        })
        .unwrap();
    assert_eq!(
        state_before_pre,
        DeliveryState::Acknowledged,
        "observer must NOT prematurely hold a same-process agy rollover"
    );

    // 23 ms later, PreInvocation runs for conv-agy-2 with the pointer prompt.
    clock.set(2_076);
    let pre = run_pre_invocation(
        &json!({
            "conversationId": "conv-agy-2",
            "invocationNum": 0,
            "lastUserInput": pointer_prompt
        })
        .to_string(),
        &agy_rt,
    );
    assert_strict_protojson(&pre, &["injectSteps"]);
    let injected = pre
        .pointer("/injectSteps/0/systemMessage/systemMessage")
        .and_then(Value::as_str)
        .expect("PreInvocation must inject trusted delivery context");
    assert!(
        injected.contains(crate::hook::DELIVERY_MARKER),
        "{injected}"
    );
    assert!(
        injected.contains("Namedrop workspace roster."),
        "{injected}"
    );

    // Old attempt was superseded (cancelled), and delivery.inbox exposes the claimed attempt on conv-agy-2.
    let old_state = store
        .transaction(|tx| {
            tx.delivery_attempt_state(&ns, &DeliveryAttemptId::new("attempt-rollover-1"))
        })
        .unwrap();
    assert_eq!(old_state, DeliveryState::Cancelled);

    let inbox = crate::execute_integration_operation("delivery.inbox", json!({}), &agy_rt).unwrap();
    let envelopes = inbox["envelopes"].as_array().expect("envelopes array");
    assert_eq!(
        envelopes.len(),
        1,
        "inbox must carry the claimed attempt: {inbox}"
    );
    assert!(
        inbox.get("held").is_none(),
        "nothing should be held: {inbox}"
    );
    let claimed_attempt_id = envelopes[0]["control"]["attempt_id"]
        .as_str()
        .expect("claimed attempt_id")
        .to_owned();
    assert_ne!(claimed_attempt_id, "attempt-rollover-1");

    // Replaying the same pointer prompt a second time must NOT re-attest.
    clock.set(2_090);
    let replay = run_pre_invocation(
        &json!({
            "conversationId": "conv-agy-2",
            "invocationNum": 0,
            "lastUserInput": pointer_prompt
        })
        .to_string(),
        &agy_rt,
    );
    let replay_text = replay
        .pointer("/injectSteps/0/systemMessage/systemMessage")
        .and_then(Value::as_str)
        .unwrap_or("");
    assert!(
        !replay_text.contains(crate::hook::DELIVERY_MARKER),
        "replayed pointer must not re-attest: {replay}"
    );

    // Explicit reply on the claimed attempt succeeds cleanly (no `held` error!).
    clock.set(2_150);
    let reply_op = envelopes[0]["control"]["tool"]["operations"]
        .as_array()
        .unwrap()
        .iter()
        .find(|op| op["token"] == "reply")
        .expect("bound reply op");
    let mut reply_input = reply_op["input"].clone();
    reply_input["source"] = json!(
        reply_input["source"]
            .as_str()
            .unwrap()
            .replace(crate::REPLY_BODY_PLACEHOLDER, "Verified and fixed!")
    );
    let expanded = crate::expand_attempt_reply(reply_input, Some(&fx.state)).unwrap();
    crate::execute_message_operation("reply", expanded, &agy_rt).unwrap();

    let final_state = store
        .transaction(|tx| {
            tx.delivery_attempt_state(&ns, &DeliveryAttemptId::new(&claimed_attempt_id))
        })
        .unwrap();
    assert_eq!(final_state, DeliveryState::Settled);
}

#[test]
fn agy_same_process_rollover_works_when_pre_invocation_beats_observer_and_auto_settles_at_stop() {
    // Ordering 2: PreInvocation runs BEFORE Rex observer updates SQLite observations or registers conv-agy-2!
    let fx = Fixture::two_agents();
    let clock = FixedClock::new(2_000);
    let ns = StateNamespace::for_space("rex:/tmp/namedrop-agy-hook-test.sock", "space-1");
    let pointer_prompt = fx.dispatch_pointer_wake(
        "req-rollover-order2",
        "auto settle after rollover",
        "attempt-rollover-2",
        DeliveryState::Acknowledged,
        2_000,
    );

    fx.mux.rollover_session("pane-agy", "conv-agy-2");
    fx.mux
        .set_state("pane-agy", crate::mux::AgentState::Working);

    // PreInvocation runs directly without any prior observer event.
    clock.set(2_050);
    let agy_rt = fx.runtime_with_clock("pane-agy", &clock);
    let pre = run_pre_invocation(
        &json!({
            "conversationId": "conv-agy-2",
            "invocationNum": 0,
            "lastUserInput": pointer_prompt
        })
        .to_string(),
        &agy_rt,
    );
    let injected = pre
        .pointer("/injectSteps/0/systemMessage/systemMessage")
        .and_then(Value::as_str)
        .expect("PreInvocation should claim rollover even before observer runs");
    assert!(
        injected.contains(crate::hook::DELIVERY_MARKER),
        "{injected}"
    );

    // Now Rex observer runs AFTER PreInvocation and must leave the claimed attempt intact.
    clock.set(2_075);
    crate::lifecycle::handle_mux_event(
        &agy_rt,
        &crate::mux::MuxEvent::AgentStatusChanged(crate::mux::PaneSlot {
            space: crate::SpaceId::new("space-1"),
            pane: crate::mux::PaneId::new("pane-agy"),
            tab: None,
        }),
    )
    .unwrap();

    let inbox = crate::execute_integration_operation("delivery.inbox", json!({}), &agy_rt).unwrap();
    let claimed_attempt_id = inbox["envelopes"][0]["control"]["attempt_id"]
        .as_str()
        .expect("claimed attempt in inbox")
        .to_owned();

    // Stop auto-settles the claimed attempt using the transcript PLANNER_RESPONSE!
    let transcript = fx.root.0.join("rollover-stop-transcript.jsonl");
    fs::write(
        &transcript,
        format!(
            "{}\n{}\n",
            json!({"type": "USER_INPUT", "content": pointer_prompt}),
            json!({"type": "PLANNER_RESPONSE", "content": "All tests pass after rollover!"})
        ),
    )
    .unwrap();
    clock.set(2_200);
    let stop_out = run_stop(
        &json!({
            "conversationId": "conv-agy-2",
            "fullyIdle": true,
            "transcriptPath": transcript
        })
        .to_string(),
        &agy_rt,
    );
    assert_strict_protojson(&stop_out, &["decision", "reason"]);

    let mut store = StateStore::open(&fx.state).unwrap();
    let settled_state = store
        .transaction(|tx| {
            tx.delivery_attempt_state(&ns, &DeliveryAttemptId::new(&claimed_attempt_id))
        })
        .unwrap();
    assert_eq!(settled_state, DeliveryState::Settled);
    let queued_for_pi = store
        .transaction(|tx| tx.queued_mailbox_addresses(&ns))
        .unwrap();
    assert!(
        queued_for_pi.contains(&PaneAddressId::new("addr-pi")),
        "auto-settled reply must queue for @reviewer"
    );
}

#[test]
fn agy_rollover_claims_dispatching_attempt_and_reports_superseded_claim() {
    // Ordering 3: PreInvocation runs while attempt-1 is still in Dispatching.
    let fx = Fixture::two_agents();
    let clock = FixedClock::new(2_000);
    let ns = StateNamespace::for_space("rex:/tmp/namedrop-agy-hook-test.sock", "space-1");
    let pointer_prompt = fx.dispatch_pointer_wake(
        "req-rollover-order3",
        "fast pre-invocation race",
        "attempt-rollover-dispatching",
        DeliveryState::Dispatching,
        2_000,
    );

    fx.mux.rollover_session("pane-agy", "conv-agy-2");
    fx.mux
        .set_state("pane-agy", crate::mux::AgentState::Working);

    clock.set(2_025);
    let agy_rt = fx.runtime_with_clock("pane-agy", &clock);
    let pre = run_pre_invocation(
        &json!({
            "conversationId": "conv-agy-2",
            "invocationNum": 0,
            "lastUserInput": pointer_prompt
        })
        .to_string(),
        &agy_rt,
    );
    let injected = pre
        .pointer("/injectSteps/0/systemMessage/systemMessage")
        .and_then(Value::as_str)
        .expect("PreInvocation should claim dispatching rollover attempt");
    assert!(
        injected.contains(crate::hook::DELIVERY_MARKER),
        "{injected}"
    );

    let mut store = StateStore::open(&fx.state).unwrap();
    let superseded = store
        .transaction(|tx| {
            tx.superseded_claimed_attempt(
                &ns,
                &DeliveryAttemptId::new("attempt-rollover-dispatching"),
            )
        })
        .unwrap();
    let (claimed_id, claimed_session) =
        superseded.expect("dispatcher must observe superseded claimed attempt");
    assert_eq!(claimed_session, AgentSessionId::new("conv-agy-2"));
    assert_ne!(claimed_id.as_str(), "attempt-rollover-dispatching");
}

#[test]
fn agy_rollover_security_boundaries_still_hold_mismatched_nonce_restart_mid_delivery_and_timeout() {
    let ns = StateNamespace::for_space("rex:/tmp/namedrop-agy-hook-test.sock", "space-1");

    // Case 1: Mismatched nonce on same-process rollover refuses claim and holds the attempt.
    {
        let fx = Fixture::two_agents();
        let clock = FixedClock::new(2_000);
        let pointer_prompt = fx.dispatch_pointer_wake(
            "req-mismatch",
            "check mismatch",
            "attempt-mismatch",
            DeliveryState::Acknowledged,
            2_000,
        );
        fx.mux.rollover_session("pane-agy", "conv-agy-2");
        fx.mux
            .set_state("pane-agy", crate::mux::AgentState::Working);

        let forged = format!(
            "Namedrop message deadbeef{}",
            pointer_prompt
                .strip_prefix("Namedrop message ")
                .unwrap()
                .get(8..)
                .unwrap()
        );
        clock.set(2_060);
        let agy_rt = fx.runtime_with_clock("pane-agy", &clock);
        let out = run_pre_invocation(
            &json!({
                "conversationId": "conv-agy-2",
                "invocationNum": 0,
                "lastUserInput": forged
            })
            .to_string(),
            &agy_rt,
        );
        let text = out
            .pointer("/injectSteps/0/systemMessage/systemMessage")
            .and_then(Value::as_str)
            .unwrap_or("");
        assert!(
            !text.contains(crate::hook::DELIVERY_MARKER),
            "mismatched nonce must never attest: {out}"
        );
        let mut store = StateStore::open(&fx.state).unwrap();
        let state = store
            .transaction(|tx| {
                tx.delivery_attempt_state(&ns, &DeliveryAttemptId::new("attempt-mismatch"))
            })
            .unwrap();
        assert_eq!(
            state,
            DeliveryState::Held,
            "mismatched nonce on rollover must hold the pending attempt"
        );
    }

    // Case 2: Genuine process restart (set_session clears same_process_previous_session) holds immediately and refuses claim.
    {
        let fx = Fixture::two_agents();
        let clock = FixedClock::new(2_000);
        let pointer_prompt = fx.dispatch_pointer_wake(
            "req-restart",
            "check restart",
            "attempt-restart",
            DeliveryState::Acknowledged,
            2_000,
        );
        fx.mux.set_session("pane-agy", "conv-agy-2");
        fx.mux
            .set_state("pane-agy", crate::mux::AgentState::Working);

        // Even before observer runs, PreInvocation refuses to claim across a process restart.
        clock.set(2_040);
        let agy_rt = fx.runtime_with_clock("pane-agy", &clock);
        let out = run_pre_invocation(
            &json!({
                "conversationId": "conv-agy-2",
                "invocationNum": 0,
                "lastUserInput": pointer_prompt
            })
            .to_string(),
            &agy_rt,
        );
        let text = out
            .pointer("/injectSteps/0/systemMessage/systemMessage")
            .and_then(Value::as_str)
            .unwrap_or("");
        assert!(
            !text.contains(crate::hook::DELIVERY_MARKER),
            "process restart must never claim prior process pointer: {out}"
        );

        // Observer holds immediately on process restart.
        clock.set(2_050);
        crate::lifecycle::handle_mux_event(
            &agy_rt,
            &crate::mux::MuxEvent::AgentStatusChanged(crate::mux::PaneSlot {
                space: crate::SpaceId::new("space-1"),
                pane: crate::mux::PaneId::new("pane-agy"),
                tab: None,
            }),
        )
        .unwrap();
        let mut store = StateStore::open(&fx.state).unwrap();
        let state = store
            .transaction(|tx| {
                tx.delivery_attempt_state(&ns, &DeliveryAttemptId::new("attempt-restart"))
            })
            .unwrap();
        assert_eq!(state, DeliveryState::Held);
    }

    // Case 3: Mid-delivery rollover AFTER pointer was already presented holds immediately.
    {
        let fx = Fixture::two_agents();
        let clock = FixedClock::new(2_000);
        let pointer_prompt = fx.dispatch_pointer_wake(
            "req-mid",
            "check mid delivery",
            "attempt-mid",
            DeliveryState::Acknowledged,
            2_000,
        );
        clock.set(2_030);
        let agy_rt = fx.runtime_with_clock("pane-agy", &clock);
        let first = run_pre_invocation(
            &json!({
                "conversationId": "conv-agy-1",
                "invocationNum": 0,
                "lastUserInput": pointer_prompt
            })
            .to_string(),
            &agy_rt,
        );
        assert!(
            first
                .pointer("/injectSteps/0/systemMessage/systemMessage")
                .and_then(Value::as_str)
                .unwrap()
                .contains(crate::hook::DELIVERY_MARKER)
        );

        // Now user runs `/new` mid-delivery!
        fx.mux.rollover_session("pane-agy", "conv-agy-2");
        fx.mux
            .set_state("pane-agy", crate::mux::AgentState::Working);
        clock.set(2_100);
        crate::lifecycle::handle_mux_event(
            &agy_rt,
            &crate::mux::MuxEvent::AgentStatusChanged(crate::mux::PaneSlot {
                space: crate::SpaceId::new("space-1"),
                pane: crate::mux::PaneId::new("pane-agy"),
                tab: None,
            }),
        )
        .unwrap();
        let mut store = StateStore::open(&fx.state).unwrap();
        let state = store
            .transaction(|tx| {
                tx.delivery_attempt_state(&ns, &DeliveryAttemptId::new("attempt-mid"))
            })
            .unwrap();
        assert_eq!(
            state,
            DeliveryState::Held,
            "mid-delivery session rollover after presentation must hold"
        );
    }

    // Case 4: Same-process rollover whose PreInvocation never arrives holds once grace expires.
    {
        let fx = Fixture::two_agents();
        let clock = FixedClock::new(2_000);
        let _pointer_prompt = fx.dispatch_pointer_wake(
            "req-timeout",
            "never claimed",
            "attempt-timeout",
            DeliveryState::Acknowledged,
            2_000,
        );
        fx.mux.rollover_session("pane-agy", "conv-agy-2");
        fx.mux
            .set_state("pane-agy", crate::mux::AgentState::Working);

        clock.set(2_000 + crate::delivery::WAKE_REBIND_GRACE_MS);
        let agy_rt = fx.runtime_with_clock("pane-agy", &clock);
        crate::lifecycle::handle_mux_event(
            &agy_rt,
            &crate::mux::MuxEvent::AgentStatusChanged(crate::mux::PaneSlot {
                space: crate::SpaceId::new("space-1"),
                pane: crate::mux::PaneId::new("pane-agy"),
                tab: None,
            }),
        )
        .unwrap();
        let mut store = StateStore::open(&fx.state).unwrap();
        let state = store
            .transaction(|tx| {
                tx.delivery_attempt_state(&ns, &DeliveryAttemptId::new("attempt-timeout"))
            })
            .unwrap();
        assert_eq!(
            state,
            DeliveryState::Held,
            "unclaimed rollover must enter Held when grace expires"
        );
    }
}

#[test]
fn agy_same_process_rollover_rebinds_pending_tracked_assignment_so_reply_succeeds() {
    let fx = Fixture::two_agents();
    let clock = FixedClock::new(2_000);
    let ns = StateNamespace::for_space("rex:/tmp/namedrop-agy-hook-test.sock", "space-1");
    let pi_rt = fx.runtime_with_clock("pane-pi", &clock);

    // @reviewer opens a tracked coordination and sends a tracked assignment to @lead (conv-agy-1).
    let began = crate::execute_handoff_operation(
        "handoff.begin",
        json!({
            "request_id": "req-coord-begin-1",
            "deliverable": "Audit the rollout"
        }),
        &pi_rt,
    )
    .unwrap();
    let coordination_id = began["coordination_id"].as_str().unwrap().to_owned();
    crate::execute_message_operation(
        "send",
        json!({
            "request_id": "req-coord-send-1",
            "source": "@lead please audit the rollout",
            "author_kind": "agent_session",
            "coordination_id": coordination_id
        }),
        &pi_rt,
    )
    .unwrap();

    // Dispatch leases and builds the pointer prompt for @lead (conv-agy-1).
    let mut store = StateStore::open(&fx.state).unwrap();
    let pointer_prompt = store
        .transaction(|tx| {
            let candidate = tx
                .dispatch_candidate(&ns, &PaneAddressId::new("addr-agy"))?
                .expect("tracked candidate");
            let attr = MutationAttribution::new(ActorKind::Plugin, "namedrop-dispatch", 2_000);
            let lease = LeaseDraft {
                attempt_id: DeliveryAttemptId::new("attempt-tracked-1"),
                binding_id: candidate.binding_id,
                agent_session_id: candidate.agent_session_id,
                retry_of_attempt_id: None,
                owner: "dispatcher:test".to_owned(),
                acquired_at_ms: 2_000,
                expires_at_ms: 32_000,
            };
            let leased = tx
                .lease_mailbox_head(&ns, &PaneAddressId::new("addr-agy"), &lease, &attr)?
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
            let tool = IntegrationToolInvocation::new(
                crate::collaboration_executable().unwrap(),
                crate::tool_environment(
                    &fx.state,
                    "rex:/tmp/namedrop-agy-hook-test.sock",
                    "space-1",
                    "pane-agy",
                ),
            );
            let envelope = tx.delivery_envelope(&ns, &leased.attempt_id, tool)?;
            let pointer = tx.delivery_pointer(&ns, &leased.attempt_id)?;
            Ok(crate::pointer::typed_prompt(&envelope, pointer.as_ref()).unwrap())
        })
        .unwrap();

    // @lead rolls over conv-agy-1 -> conv-agy-2 in the same process on wake.
    fx.mux.rollover_session("pane-agy", "conv-agy-2");
    fx.mux
        .set_state("pane-agy", crate::mux::AgentState::Working);

    clock.set(2_050);
    let agy_rt = fx.runtime_with_clock("pane-agy", &clock);
    let pre = run_pre_invocation(
        &json!({
            "conversationId": "conv-agy-2",
            "invocationNum": 0,
            "lastUserInput": pointer_prompt
        })
        .to_string(),
        &agy_rt,
    );
    assert!(
        pre.pointer("/injectSteps/0/systemMessage/systemMessage")
            .and_then(Value::as_str)
            .unwrap()
            .contains(crate::hook::DELIVERY_MARKER)
    );

    // @lead replies on conv-agy-2 with work_outcome: "completed" — succeeds cleanly!
    clock.set(2_100);
    let inbox = crate::execute_integration_operation("delivery.inbox", json!({}), &agy_rt).unwrap();
    let reply_op = inbox["envelopes"][0]["control"]["tool"]["operations"]
        .as_array()
        .unwrap()
        .iter()
        .find(|op| op["token"] == "reply")
        .expect("bound tracked reply op");
    let mut reply_input = reply_op["input"].clone();
    reply_input["source"] = json!(
        reply_input["source"]
            .as_str()
            .unwrap()
            .replace(crate::REPLY_BODY_PLACEHOLDER, "Audit complete.")
    );
    reply_input["work_outcome"] = json!("completed");
    let expanded = crate::expand_attempt_reply(reply_input, Some(&fx.state)).unwrap();
    crate::execute_message_operation("reply", expanded, &agy_rt).unwrap();
}

#[test]
fn agy_rollover_refuses_pointer_presented_from_a_different_pane() {
    let root = TempDir::new("diff-pane");
    let state = root.0.join("state");
    let repo = root.0.join("repo");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&repo).unwrap();
    let endpoint = "rex:/tmp/namedrop-agy-diff-pane.sock";
    let mux = FakeMux::world()
        .endpoint(endpoint)
        .space("space-1")
        .checkout(&repo)
        .pane("pane-agy")
        .agy()
        .session("conv-agy-1")
        .idle()
        .pane("pane-other")
        .agy()
        .session("conv-other-1")
        .idle()
        .pane("pane-pi")
        .pi()
        .session("pi-session-2")
        .idle()
        .build();
    let ns = StateNamespace::for_space(endpoint, "space-1");
    let attr = MutationAttribution::new(ActorKind::Human, "test", 1_000);
    let mut store = StateStore::open(&state).unwrap();
    store
        .transaction(|tx| {
            tx.activate_worktree(&ns, &attr)?;
            tx.complete_reconciliation(&ns)?;
            for (addr_id, role_id, alias, pane, session, runtime) in [
                (
                    "addr-agy",
                    "role-agy",
                    "lead",
                    "pane-agy",
                    "conv-agy-1",
                    AgentRuntime::Agy,
                ),
                (
                    "addr-other",
                    "role-other",
                    "other",
                    "pane-other",
                    "conv-other-1",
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
                let ch = tx.issue_integration_challenge(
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
                    &ch.nonce,
                    crate::complete_capability_profile(),
                    &attr,
                )?;
            }
            Ok(())
        })
        .unwrap();

    let clock = FixedClock::new(2_000);
    let ids = ProcessIds::default();
    let make_rt = |pane: &'static str| LifecycleRuntime {
        state_directory: &state,
        home_directory: Some(&root.0),
        agent_config: AgentConfigDirectories::default(),
        cwd: &repo,
        workspace_id: Some("space-1"),
        current_pane_id: Some(pane),
        session_socket_id: endpoint,
        mux: &mux,
        clock: &clock,
        ids: &ids,
    };
    crate::execute_message_operation(
        "send",
        json!({
            "request_id": "req-diff-pane",
            "source": "@lead private task",
            "author_kind": "agent_session"
        }),
        &make_rt("pane-pi"),
    )
    .unwrap();
    let pointer_prompt = store
        .transaction(|tx| {
            let candidate = tx
                .dispatch_candidate(&ns, &PaneAddressId::new("addr-agy"))?
                .expect("candidate");
            let attr = MutationAttribution::new(ActorKind::Plugin, "namedrop-dispatch", 2_000);
            let lease = LeaseDraft {
                attempt_id: DeliveryAttemptId::new("attempt-diff-pane"),
                binding_id: candidate.binding_id,
                agent_session_id: candidate.agent_session_id,
                retry_of_attempt_id: None,
                owner: "dispatcher:test".to_owned(),
                acquired_at_ms: 2_000,
                expires_at_ms: 32_000,
            };
            let leased = tx
                .lease_mailbox_head(&ns, &PaneAddressId::new("addr-agy"), &lease, &attr)?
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
            let tool = IntegrationToolInvocation::new(
                crate::collaboration_executable().unwrap(),
                crate::tool_environment(&state, endpoint, "space-1", "pane-agy"),
            );
            let envelope = tx.delivery_envelope(&ns, &leased.attempt_id, tool)?;
            let pointer = tx.delivery_pointer(&ns, &leased.attempt_id)?;
            Ok(crate::pointer::typed_prompt(&envelope, pointer.as_ref()).unwrap())
        })
        .unwrap();

    // A different pane (`pane-other`) rolls over and tries to present `@lead`'s pointer prompt.
    mux.rollover_session("pane-other", "conv-other-2");
    mux.set_state("pane-other", crate::mux::AgentState::Working);
    clock.set(2_050);
    let out = run_pre_invocation(
        &json!({
            "conversationId": "conv-other-2",
            "invocationNum": 0,
            "lastUserInput": pointer_prompt
        })
        .to_string(),
        &make_rt("pane-other"),
    );
    let text = out
        .pointer("/injectSteps/0/systemMessage/systemMessage")
        .and_then(Value::as_str)
        .unwrap_or("");
    assert!(
        !text.contains(crate::hook::DELIVERY_MARKER),
        "another pane must never claim @lead's pointer wake: {out}"
    );
    let orig_state = store
        .transaction(|tx| {
            tx.delivery_attempt_state(&ns, &DeliveryAttemptId::new("attempt-diff-pane"))
        })
        .unwrap();
    assert_eq!(orig_state, DeliveryState::Acknowledged);
}

#[test]
fn drain_mailboxes_handles_pre_invocation_rollover_claim_during_prompt_delivery_and_no_reply() {
    // Real end-to-end `drain_mailboxes` where `agy` rolls over and fires
    // `PreInvocation` BEFORE `drain_mailboxes` commits Submitted/Acknowledged.
    let fx = Fixture::two_agents();
    fx.mux
        .set_screen("pane-agy", Some("────────\n> \n────────\n"));
    let clock = FixedClock::new(2_000);
    let ns = StateNamespace::for_space("rex:/tmp/namedrop-agy-hook-test.sock", "space-1");

    let pi_rt = fx.runtime_with_clock("pane-pi", &clock);
    crate::execute_message_operation(
        "send",
        json!({
            "request_id": "req-live-drain-race",
            "source": "@lead acknowledge this wake",
            "author_kind": "agent_session"
        }),
        &pi_rt,
    )
    .unwrap();

    // Capture PreInvocation output during FakeMux::deliver (while attempt is still Dispatching!).
    let state_path = fx.state.clone();
    let home_path = fx.root.0.clone();
    let repo_path = fx.repo.clone();
    let pre_output = std::sync::Arc::new(std::sync::Mutex::new(None::<Value>));
    let pre_output_hook = std::sync::Arc::clone(&pre_output);
    fx.mux.on_input(move |mux, attempt| {
        let crate::mux::fake::SentInput::Prompt(prompt) = &attempt.input else {
            return;
        };
        mux.rollover_session("pane-agy", "conv-agy-2");
        mux.set_state("pane-agy", crate::mux::AgentState::Working);
        let hook_clock = FixedClock::new(2_025);
        let hook_ids = ProcessIds::default();
        let hook_rt = LifecycleRuntime {
            state_directory: &state_path,
            home_directory: Some(&home_path),
            agent_config: AgentConfigDirectories::default(),
            cwd: &repo_path,
            workspace_id: Some("space-1"),
            current_pane_id: Some("pane-agy"),
            session_socket_id: "rex:/tmp/namedrop-agy-hook-test.sock",
            mux,
            clock: &hook_clock,
            ids: &hook_ids,
        };
        let output = run_pre_invocation(
            &json!({
                "conversationId": "conv-agy-2",
                "invocationNum": 0,
                "lastUserInput": prompt
            })
            .to_string(),
            &hook_rt,
        );
        *pre_output_hook.lock().unwrap() = Some(output);
    });

    let report = crate::drain_mailboxes(&fx.runtime_with_clock("pane-pi", &clock)).unwrap();
    assert!(
        report.held.is_empty(),
        "drain_mailboxes must not hold a rollover-claimed attempt: {report:?}"
    );
    assert_eq!(report.submitted.len(), 1, "{report:?}");
    let claimed_attempt_id = report.submitted[0].clone();

    let pre = pre_output
        .lock()
        .unwrap()
        .clone()
        .expect("PreInvocation ran during delivery");
    let injected = pre
        .pointer("/injectSteps/0/systemMessage/systemMessage")
        .and_then(Value::as_str)
        .expect("injected delivery context");
    assert!(
        injected.contains(crate::hook::DELIVERY_MARKER),
        "{injected}"
    );

    // Settle via explicit `complete` (no-reply) on conv-agy-2.
    clock.set(2_100);
    let agy_rt = fx.runtime_with_clock("pane-agy", &clock);
    crate::execute_integration_operation(
        "complete",
        json!({ "attempt_id": claimed_attempt_id.as_str() }),
        &agy_rt,
    )
    .unwrap();

    let mut store = StateStore::open(&fx.state).unwrap();
    let final_state = store
        .transaction(|tx| tx.delivery_attempt_state(&ns, &claimed_attempt_id))
        .unwrap();
    assert_eq!(final_state, DeliveryState::Settled);
}

#[test]
fn agy_rollover_survives_transient_unreported_kind_and_refuses_missing_conversation_id() {
    let fx = Fixture::two_agents();
    let clock = FixedClock::new(2_000);
    let ns = StateNamespace::for_space("rex:/tmp/namedrop-agy-hook-test.sock", "space-1");
    let pointer_prompt = fx.dispatch_pointer_wake(
        "req-unreported-1",
        "verify transient unreported kind",
        "attempt-unreported-1",
        DeliveryState::Acknowledged,
        2_000,
    );

    // Roll over and simulate Rex momentarily dropping root program_status (AgentKind::Unreported).
    fx.mux.rollover_session("pane-agy", "conv-agy-2");
    fx.mux.clear_agent_kind("pane-agy");

    // Observer sees AgentKind::Unreported with verified agy rollover -> defers in pending_grace, NOT Held.
    clock.set(2_050);
    let agy_rt = fx.runtime_with_clock("pane-agy", &clock);
    let event_result = crate::lifecycle::handle_mux_event(
        &agy_rt,
        &crate::mux::MuxEvent::AgentStatusChanged(crate::mux::PaneSlot {
            space: crate::SpaceId::new("space-1"),
            pane: crate::mux::PaneId::new("pane-agy"),
            tab: None,
        }),
    )
    .unwrap();
    assert!(
        event_result["drain"]["pending_grace"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["attempt_id"] == "attempt-unreported-1"),
        "transient Unreported agy rollover must defer in pending_grace: {event_result}"
    );
    let mut store = StateStore::open(&fx.state).unwrap();
    assert_eq!(
        store
            .transaction(|tx| {
                tx.delivery_attempt_state(&ns, &DeliveryAttemptId::new("attempt-unreported-1"))
            })
            .unwrap(),
        DeliveryState::Acknowledged
    );

    // Missing/empty conversationId must fail closed: neither claim nor hold the attempt.
    clock.set(2_060);
    for missing in [
        json!({ "invocationNum": 0, "lastUserInput": pointer_prompt }),
        json!({ "conversationId": "   ", "invocationNum": 0, "lastUserInput": pointer_prompt }),
    ] {
        let out = run_pre_invocation(&missing.to_string(), &agy_rt);
        let text = out
            .pointer("/injectSteps/0/systemMessage/systemMessage")
            .and_then(Value::as_str)
            .unwrap_or("");
        assert!(
            !text.contains(crate::hook::DELIVERY_MARKER),
            "missing conversationId must never claim rollover: {out}"
        );
        assert_eq!(
            store
                .transaction(|tx| {
                    tx.delivery_attempt_state(&ns, &DeliveryAttemptId::new("attempt-unreported-1"))
                })
                .unwrap(),
            DeliveryState::Acknowledged,
            "anonymous PreInvocation must not prematurely hold the attempt"
        );
    }

    // Valid conversationId claims cleanly even while AgentKind is still Unreported!
    clock.set(2_075);
    let pre = run_pre_invocation(
        &json!({
            "conversationId": "conv-agy-2",
            "invocationNum": 0,
            "lastUserInput": pointer_prompt
        })
        .to_string(),
        &agy_rt,
    );
    let injected = pre
        .pointer("/injectSteps/0/systemMessage/systemMessage")
        .and_then(Value::as_str)
        .expect("PreInvocation must claim rollover under transient Unreported kind");
    assert!(
        injected.contains(crate::hook::DELIVERY_MARKER),
        "{injected}"
    );

    let inbox = crate::execute_integration_operation("delivery.inbox", json!({}), &agy_rt).unwrap();
    let claimed_id = inbox["envelopes"][0]["control"]["attempt_id"]
        .as_str()
        .expect("claimed attempt in inbox");
    assert_ne!(claimed_id, "attempt-unreported-1");
}

#[test]
fn agy_rollover_ordering2_handles_backwards_wall_clock_step_and_updates_handoff_latest_attempt() {
    // Ordering 2 (PreInvocation before observer) when NTP steps the system
    // clock backwards below both `bound_at_ms` (1_000) and `old_attempt.created_at_ms` (2_000).
    let fx = Fixture::two_agents();
    let clock = FixedClock::new(2_000);
    let ns = StateNamespace::for_space("rex:/tmp/namedrop-agy-hook-test.sock", "space-1");
    let pointer_prompt = fx.dispatch_pointer_wake(
        "req-clock-step",
        "handle backwards clock step",
        "attempt-clock-step",
        DeliveryState::Acknowledged,
        2_000,
    );

    fx.mux.rollover_session("pane-agy", "conv-agy-2");
    fx.mux
        .set_state("pane-agy", crate::mux::AgentState::Working);

    // Step clock backwards to 500 (< bound_at_ms=1_000 and < old_attempt.created_at_ms=2_000)!
    clock.set(500);
    let agy_rt = fx.runtime_with_clock("pane-agy", &clock);
    let pre = run_pre_invocation(
        &json!({
            "conversationId": "conv-agy-2",
            "invocationNum": 0,
            "lastUserInput": pointer_prompt
        })
        .to_string(),
        &agy_rt,
    );
    let injected = pre
        .pointer("/injectSteps/0/systemMessage/systemMessage")
        .and_then(Value::as_str)
        .expect("backwards clock step must not break Ordering 2 claim");
    assert!(
        injected.contains(crate::hook::DELIVERY_MARKER),
        "{injected}"
    );

    let inbox = crate::execute_integration_operation("delivery.inbox", json!({}), &agy_rt).unwrap();
    let claimed_id = inbox["envelopes"][0]["control"]["attempt_id"]
        .as_str()
        .expect("claimed attempt in inbox")
        .to_owned();
    let reply_op = inbox["envelopes"][0]["control"]["tool"]["operations"]
        .as_array()
        .unwrap()
        .iter()
        .find(|op| op["token"] == "reply")
        .expect("bound reply op");
    let mut reply_input = reply_op["input"].clone();
    reply_input["source"] = json!(
        reply_input["source"]
            .as_str()
            .unwrap()
            .replace(crate::REPLY_BODY_PLACEHOLDER, "Clock-safe reply!")
    );
    let expanded = crate::expand_attempt_reply(reply_input, Some(&fx.state)).unwrap();
    crate::execute_message_operation("reply", expanded, &agy_rt).unwrap();

    // `handoff_recipients` orders by `(created_at_ms DESC, rowid DESC)` and
    // must select the claimed replacement attempt with its reply disposition,
    // NOT the cancelled pre-rollover attempt.
    let mut store = StateStore::open(&fx.state).unwrap();
    let msg_id = store
        .transaction(|tx| tx.delivered_message_of_attempt(&claimed_id))
        .unwrap()
        .expect("message id");
    let recipients = store
        .transaction(|tx| tx.handoff_recipients(&ns, &msg_id))
        .unwrap();
    assert_eq!(recipients.len(), 1);
    assert_eq!(
        recipients[0]
            .attempt_id
            .as_ref()
            .map(DeliveryAttemptId::as_str),
        Some(claimed_id.as_str()),
        "handoff_recipients must pick the claimed replacement attempt even after backwards clock step"
    );
    assert_eq!(recipients[0].disposition.as_deref(), Some("reply"));
}

#[test]
fn agy_rollover_end_to_end_mcp_inbox_reply_and_stop_wake_signal() {
    let fx = Fixture::two_agents();
    let clock = FixedClock::new(2_000);
    let ns = StateNamespace::for_space("rex:/tmp/namedrop-agy-hook-test.sock", "space-1");
    let pointer_prompt = fx.dispatch_pointer_wake(
        "req-mcp-rollover",
        "reply via MCP after rollover",
        "attempt-mcp-rollover",
        DeliveryState::Acknowledged,
        2_000,
    );

    fx.mux.rollover_session("pane-agy", "conv-agy-2");
    fx.mux
        .set_state("pane-agy", crate::mux::AgentState::Working);

    clock.set(2_050);
    let agy_rt = fx.runtime_with_clock("pane-agy", &clock);
    let pre = run_pre_invocation(
        &json!({
            "conversationId": "conv-agy-2",
            "invocationNum": 0,
            "lastUserInput": pointer_prompt
        })
        .to_string(),
        &agy_rt,
    );
    assert!(
        pre.pointer("/injectSteps/0/systemMessage/systemMessage")
            .and_then(Value::as_str)
            .unwrap()
            .contains(crate::hook::DELIVERY_MARKER)
    );

    // Call `namedrop_inbox` and `namedrop_reply` over MCP JSON-RPC (no stale session cache).
    let mcp_ctx = crate::mcp::McpContext::with_mux(
        fx.state.clone(),
        "rex:/tmp/namedrop-agy-hook-test.sock",
        Some("space-1".to_owned()),
        Some("pane-agy".to_owned()),
        fx.repo.clone(),
        std::sync::Arc::new(fx.mux.clone()),
    );
    let inbox_req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": { "name": "namedrop_inbox", "arguments": {} }
    });
    let inbox_resp = crate::mcp::handle_message(&inbox_req.to_string(), &mcp_ctx).unwrap();
    assert_eq!(inbox_resp["result"]["isError"], false, "{inbox_resp}");
    let inbox_body: Value =
        serde_json::from_str(inbox_resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    let claimed_id = inbox_body["envelopes"][0]["control"]["attempt_id"]
        .as_str()
        .expect("MCP namedrop_inbox must surface claimed attempt")
        .to_owned();
    assert_ne!(claimed_id, "attempt-mcp-rollover");

    let reply_req = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": {
            "name": "namedrop_reply",
            "arguments": {
                "attempt_id": claimed_id,
                "body": "Settled cleanly over MCP!"
            }
        }
    });
    let reply_resp = crate::mcp::handle_message(&reply_req.to_string(), &mcp_ctx).unwrap();
    assert_eq!(reply_resp["result"]["isError"], false, "{reply_resp}");

    // Because the agent settled explicitly via MCP, Stop reports `settled_delivery: false`.
    let transcript = fx.root.0.join("mcp-settled-transcript.jsonl");
    fs::write(
        &transcript,
        format!(
            "{}\n",
            json!({"type": "PLANNER_RESPONSE", "content": "Already replied."})
        ),
    )
    .unwrap();
    let stop_after_mcp = run_stop_with_report(
        &json!({
            "conversationId": "conv-agy-2",
            "fullyIdle": true,
            "transcriptPath": transcript
        })
        .to_string(),
        &agy_rt,
    );
    assert!(!stop_after_mcp.settled_delivery);

    // Now dispatch a second rollover wake and settle via Stop auto-settlement:
    // `run_stop_with_report` must report `settled_delivery: true` so `run_agy_hook` wakes mailboxes!
    fx.mux.set_state("pane-agy", crate::mux::AgentState::Idle);
    let pointer_prompt_2 = fx.dispatch_pointer_wake(
        "req-stop-wake",
        "settle via Stop hook",
        "attempt-stop-wake",
        DeliveryState::Acknowledged,
        3_000,
    );
    fx.mux.rollover_session("pane-agy", "conv-agy-3");
    fx.mux
        .set_state("pane-agy", crate::mux::AgentState::Working);
    clock.set(3_050);
    let pre_2 = run_pre_invocation(
        &json!({
            "conversationId": "conv-agy-3",
            "invocationNum": 0,
            "lastUserInput": pointer_prompt_2
        })
        .to_string(),
        &agy_rt,
    );
    assert!(
        pre_2
            .pointer("/injectSteps/0/systemMessage/systemMessage")
            .and_then(Value::as_str)
            .unwrap()
            .contains(crate::hook::DELIVERY_MARKER)
    );
    let transcript_2 = fx.root.0.join("stop-wake-transcript.jsonl");
    fs::write(
        &transcript_2,
        format!(
            "{}\n{}\n",
            json!({"type": "USER_INPUT", "content": pointer_prompt_2}),
            json!({"type": "PLANNER_RESPONSE", "content": "Auto-settled answer!"})
        ),
    )
    .unwrap();
    clock.set(3_200);
    let stop_run = run_stop_with_report(
        &json!({
            "conversationId": "conv-agy-3",
            "fullyIdle": true,
            "transcriptPath": transcript_2
        })
        .to_string(),
        &agy_rt,
    );
    assert!(
        stop_run.settled_delivery,
        "Stop auto-settlement must signal settled_delivery=true so run_agy_hook wakes mailboxes"
    );
    let mut store = StateStore::open(&fx.state).unwrap();
    let queued = store
        .transaction(|tx| tx.queued_mailbox_addresses(&ns))
        .unwrap();
    assert!(queued.contains(&PaneAddressId::new("addr-pi")));
}

#[test]
fn agy_ordinary_human_prompt_after_rollover_performs_zero_sqlite_writes() {
    let fx = Fixture::two_agents();
    let clock = FixedClock::new(2_000);
    let agy_rt = fx.runtime_with_clock("pane-agy", &clock);

    // Simulate a prior `/new` rollover whose binding still carries `same_process_rollover`,
    // with no active unpresented pointer attempt awaiting attestation.
    fx.mux.rollover_session("pane-agy", "conv-agy-2");
    fx.mux.set_state("pane-agy", crate::mux::AgentState::Idle);
    let _ = run_pre_invocation(
        &json!({
            "conversationId": "conv-agy-2",
            "invocationNum": 0,
            "lastUserInput": "prime shown roster"
        })
        .to_string(),
        &agy_rt,
    );

    let before_surveys = fx
        .mux
        .surveys_made(crate::mux::fake::ScopeKind::Space, crate::mux::Depth::Panes);
    let scope = crate::work_counters::Scope::start();
    let out = run_pre_invocation(
        &json!({
            "conversationId": "conv-agy-2",
            "invocationNum": 0,
            "lastUserInput": "explain how this module works"
        })
        .to_string(),
        &agy_rt,
    );
    let counts = scope.finish();
    let after_surveys = fx
        .mux
        .surveys_made(crate::mux::fake::ScopeKind::Space, crate::mux::Depth::Panes);
    assert_eq!(out, json!({}));
    assert_eq!(
        counts.writes, 0,
        "ordinary human prompt must not open a SQLite write transaction"
    );
    // Only the normal unseen-roster check should run at most one survey (not an extra one from hold_unclaimed_rollover_attempt).
    assert!(
        after_surveys - before_surveys <= 1,
        "hold_unclaimed_rollover_attempt must not trigger an extra Rex survey: delta={}",
        after_surveys - before_surveys
    );
}

#[test]
fn agy_rollover_cross_workspace_tracked_handoff_rebinds_and_reflects_reply() {
    let root = TempDir::new("xws-rollover");
    let state = root.0.join("state");
    let repo_lead = root.0.join("repo-lead");
    let repo_worker = root.0.join("repo-worker");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&repo_lead).unwrap();
    fs::create_dir_all(&repo_worker).unwrap();
    let endpoint = "rex:/tmp/namedrop-agy-xws-rollover.sock";
    let mux = FakeMux::world()
        .endpoint(endpoint)
        .space("space-lead")
        .label("lead-ws")
        .checkout(&repo_lead)
        .pane("pane-pi")
        .pi()
        .session("pi-lead-1")
        .idle()
        .space("space-worker")
        .label("worker-ws")
        .checkout(&repo_worker)
        .pane("pane-agy")
        .agy()
        .session("conv-agy-1")
        .idle()
        .build();

    let ns_lead = StateNamespace::for_space(endpoint, "space-lead");
    let ns_worker = StateNamespace::for_space(endpoint, "space-worker");
    let attr = MutationAttribution::new(ActorKind::Human, "test", 1_000);
    let mut store = StateStore::open(&state).unwrap();
    store
        .transaction(|tx| {
            for (ns, addr_id, role_id, alias, pane, session, runtime) in [
                (
                    &ns_lead,
                    "addr-pi",
                    "role-pi",
                    "lead",
                    "pane-pi",
                    "pi-lead-1",
                    AgentRuntime::Pi,
                ),
                (
                    &ns_worker,
                    "addr-agy",
                    "role-agy",
                    "worker",
                    "pane-agy",
                    "conv-agy-1",
                    AgentRuntime::Agy,
                ),
            ] {
                tx.activate_worktree(ns, &attr)?;
                tx.complete_reconciliation(ns)?;
                let id = PaneAddressId::new(addr_id);
                let sess = AgentSessionId::new(session);
                tx.create_pane_address(
                    ns,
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
                    ns,
                    &PaneBindingId::new(format!("bind-{addr_id}")),
                    &id,
                    pane,
                    &attr,
                )?;
                tx.observe_agent_session(ns, &format!("obs-{addr_id}"), &id, &sess, "idle", &attr)?;
                let ch = tx.issue_integration_challenge(
                    ns,
                    &format!("reg-{addr_id}"),
                    &id,
                    runtime,
                    &format!("nonce-{addr_id}"),
                    &attr,
                )?;
                tx.complete_integration_registration(
                    ns,
                    &id,
                    &sess,
                    runtime,
                    crate::INTEGRATION_PROTOCOL_VERSION,
                    &ch.nonce,
                    crate::complete_capability_profile(),
                    &attr,
                )?;
            }
            Ok(())
        })
        .unwrap();

    let clock = FixedClock::new(2_000);
    let ids = ProcessIds::default();
    let lead_rt = LifecycleRuntime {
        state_directory: &state,
        home_directory: Some(&root.0),
        agent_config: AgentConfigDirectories::default(),
        cwd: &repo_lead,
        workspace_id: Some("space-lead"),
        current_pane_id: Some("pane-pi"),
        session_socket_id: endpoint,
        mux: &mux,
        clock: &clock,
        ids: &ids,
    };
    let worker_rt = LifecycleRuntime {
        state_directory: &state,
        home_directory: Some(&root.0),
        agent_config: AgentConfigDirectories::default(),
        cwd: &repo_worker,
        workspace_id: Some("space-worker"),
        current_pane_id: Some("pane-agy"),
        session_socket_id: endpoint,
        mux: &mux,
        clock: &clock,
        ids: &ids,
    };

    // Lead starts a tracked coordination and sends across workspaces to `#worker-ws @worker`.
    let began = crate::execute_handoff_operation(
        "handoff.begin",
        json!({
            "request_id": "req-xws-begin",
            "deliverable": "Cross-workspace audit"
        }),
        &lead_rt,
    )
    .unwrap();
    let coordination_id = began["coordination_id"].as_str().unwrap().to_owned();
    crate::execute_message_operation(
        "send",
        json!({
            "request_id": "req-xws-send",
            "source": "#worker-ws @worker audit across workspaces",
            "author_kind": "agent_session",
            "coordination_id": coordination_id
        }),
        &lead_rt,
    )
    .unwrap();

    // Dispatch leases the forwarded copy in `space-worker`.
    let pointer_prompt = store
        .transaction(|tx| {
            let candidate = tx
                .dispatch_candidate(&ns_worker, &PaneAddressId::new("addr-agy"))?
                .expect("forwarded tracked candidate");
            let attr = MutationAttribution::new(ActorKind::Plugin, "namedrop-dispatch", 2_000);
            let lease = LeaseDraft {
                attempt_id: DeliveryAttemptId::new("attempt-xws-1"),
                binding_id: candidate.binding_id,
                agent_session_id: candidate.agent_session_id,
                retry_of_attempt_id: None,
                owner: "dispatcher:test".to_owned(),
                acquired_at_ms: 2_000,
                expires_at_ms: 32_000,
            };
            let leased = tx
                .lease_mailbox_head(&ns_worker, &PaneAddressId::new("addr-agy"), &lease, &attr)?
                .expect("leased");
            tx.transition_delivery_attempt(
                &ns_worker,
                &leased.attempt_id,
                DeliveryState::Submitted,
                &attr,
            )?;
            tx.ensure_delivery_attempt_acknowledged(
                &ns_worker,
                &leased.attempt_id,
                &leased.agent_session_id,
                &attr,
            )?;
            let tool = IntegrationToolInvocation::new(
                crate::collaboration_executable().unwrap(),
                crate::tool_environment(&state, endpoint, "space-worker", "pane-agy"),
            );
            let envelope = tx.delivery_envelope(&ns_worker, &leased.attempt_id, tool)?;
            let pointer = tx.delivery_pointer(&ns_worker, &leased.attempt_id)?;
            Ok(crate::pointer::typed_prompt(&envelope, pointer.as_ref()).unwrap())
        })
        .unwrap();

    // Worker rolls over `conv-agy-1 -> conv-agy-2`, observer runs BEFORE PreInvocation!
    mux.rollover_session("pane-agy", "conv-agy-2");
    mux.set_state("pane-agy", crate::mux::AgentState::Working);
    clock.set(2_050);
    crate::lifecycle::handle_mux_event(
        &worker_rt,
        &crate::mux::MuxEvent::AgentStatusChanged(crate::mux::PaneSlot {
            space: crate::SpaceId::new("space-worker"),
            pane: crate::mux::PaneId::new("pane-agy"),
            tab: None,
        }),
    )
    .unwrap();

    // PreInvocation claims rollover (even with a backwards clock step to 1_990!) and rebinds the cross-workspace assignment!
    clock.set(1_990);
    let pre = run_pre_invocation(
        &json!({
            "conversationId": "conv-agy-2",
            "invocationNum": 0,
            "lastUserInput": pointer_prompt
        })
        .to_string(),
        &worker_rt,
    );
    assert!(
        pre.pointer("/injectSteps/0/systemMessage/systemMessage")
            .and_then(Value::as_str)
            .unwrap()
            .contains(crate::hook::DELIVERY_MARKER)
    );

    // Worker replies `completed` from `conv-agy-2` -> reflected back to `space-lead`'s coordination!
    clock.set(2_100);
    let inbox =
        crate::execute_integration_operation("delivery.inbox", json!({}), &worker_rt).unwrap();
    let reply_op = inbox["envelopes"][0]["control"]["tool"]["operations"]
        .as_array()
        .unwrap()
        .iter()
        .find(|op| op["token"] == "reply")
        .expect("bound tracked reply op");
    let mut reply_input = reply_op["input"].clone();
    reply_input["source"] = json!(reply_input["source"].as_str().unwrap().replace(
        crate::REPLY_BODY_PLACEHOLDER,
        "Cross-workspace audit passed."
    ));
    reply_input["work_outcome"] = json!("completed");
    let expanded = crate::expand_attempt_reply(reply_input, Some(&state)).unwrap();
    crate::execute_message_operation("reply", expanded, &worker_rt).unwrap();

    let results = crate::execute_handoff_operation(
        "handoff.results",
        json!({ "coordination_id": coordination_id }),
        &lead_rt,
    )
    .unwrap();
    assert_eq!(
        results["assignments"][0]["work_outcome"], "completed",
        "{results}"
    );
    assert_eq!(
        results["assignments"][0]["recipient_session_id"], "conv-agy-2",
        "{results}"
    );
}

#[test]
fn drain_mailboxes_atomically_handles_ambiguous_outcome_after_rollover_claim_and_rebinds_pane_effects()
 {
    let fx = Fixture::two_agents();
    fx.mux
        .set_screen("pane-agy", Some("────────\n> \n────────\n"));
    fx.mux.answer(
        "pane-agy",
        crate::mux::InputOutcome::Ambiguous(
            "pane pane-agy did not report working within 5s".to_owned(),
        ),
    );
    let clock = FixedClock::new(2_000);
    let ns = StateNamespace::for_space("rex:/tmp/namedrop-agy-hook-test.sock", "space-1");

    let pi_rt = fx.runtime_with_clock("pane-pi", &clock);
    crate::execute_message_operation(
        "send",
        json!({
            "request_id": "req-ambiguous-race",
            "source": "@lead ambiguous wake race",
            "author_kind": "agent_session"
        }),
        &pi_rt,
    )
    .unwrap();

    let state_path = fx.state.clone();
    let home_path = fx.root.0.clone();
    let repo_path = fx.repo.clone();
    fx.mux.on_input(move |mux, attempt| {
        let crate::mux::fake::SentInput::Prompt(prompt) = &attempt.input else {
            return;
        };
        mux.rollover_session("pane-agy", "conv-agy-2");
        mux.set_state("pane-agy", crate::mux::AgentState::Working);
        let hook_clock = FixedClock::new(2_025);
        let hook_ids = ProcessIds::default();
        let hook_rt = LifecycleRuntime {
            state_directory: &state_path,
            home_directory: Some(&home_path),
            agent_config: AgentConfigDirectories::default(),
            cwd: &repo_path,
            workspace_id: Some("space-1"),
            current_pane_id: Some("pane-agy"),
            session_socket_id: "rex:/tmp/namedrop-agy-hook-test.sock",
            mux,
            clock: &hook_clock,
            ids: &hook_ids,
        };
        let output = run_pre_invocation(
            &json!({
                "conversationId": "conv-agy-2",
                "invocationNum": 0,
                "lastUserInput": prompt
            })
            .to_string(),
            &hook_rt,
        );
        assert!(
            output
                .pointer("/injectSteps/0/systemMessage/systemMessage")
                .and_then(Value::as_str)
                .unwrap()
                .contains(crate::hook::DELIVERY_MARKER)
        );
    });

    let report = crate::drain_mailboxes(&fx.runtime_with_clock("pane-pi", &clock)).unwrap();
    assert!(
        report.held.is_empty(),
        "ambiguous outcome after rollover claim must not hold: {report:?}"
    );
    assert_eq!(report.submitted.len(), 1, "{report:?}");
    let claimed_attempt_id = report.submitted[0].clone();

    // Verify the pane-effects ownership marker was rebound to the claimed attempt & conv-agy-2.
    let key = crate::lower_hex(&Sha256::digest(
        serde_json::to_vec(&("rex:/tmp/namedrop-agy-hook-test.sock", "pane-agy")).unwrap(),
    ));
    let marker_bytes = fs::read(fx.state.join("pane-effects").join(format!("{key}.json")))
        .expect("pane-effects marker file");
    let owner: Value = serde_json::from_slice(&marker_bytes).unwrap();
    assert_eq!(
        owner["Delivery"]["attempt_id"],
        json!(claimed_attempt_id.as_str()),
        "pane-effects marker must point to claimed attempt: {owner}"
    );
    assert_eq!(
        owner["Delivery"]["agent_session_id"],
        json!("conv-agy-2"),
        "pane-effects marker must point to rolled-over session: {owner}"
    );

    let mut store = StateStore::open(&fx.state).unwrap();
    assert_eq!(
        store
            .transaction(|tx| tx.delivery_attempt_state(&ns, &claimed_attempt_id))
            .unwrap(),
        DeliveryState::Acknowledged
    );
}

#[test]
fn agy_subagent_hooks_are_isolated_and_preserve_parent_delivery_and_settlement() {
    let fx = Fixture::two_agents();
    let clock = FixedClock::new(2_000);
    let ns = StateNamespace::for_space("rex:/tmp/namedrop-agy-hook-test.sock", "space-1");

    // Build disposable <app_data>/brain with parent -> child -> grandchild hierarchy.
    let app_data = fx.root.0.join("app-data");
    let brain = app_data.join("brain");
    fs::create_dir_all(brain.join("conv-agy-1/.system_generated/subagents")).unwrap();
    fs::write(
        brain.join("conv-agy-1/.system_generated/subagents/conv-child-1.json"),
        r#"{"conversationId":"conv-child-1","subagentDescriptor":{"typeName":"DeepCoder"}}"#,
    )
    .unwrap();
    fs::create_dir_all(brain.join("conv-child-1/.system_generated/subagents")).unwrap();
    fs::write(
        brain.join("conv-child-1/.system_generated/subagents/conv-grandchild-2.json"),
        r#"{"conversationId":"conv-grandchild-2","subagentDescriptor":{"typeName":"Worker"}}"#,
    )
    .unwrap();
    let db = rusqlite::Connection::open(app_data.join("conversation_summaries.db")).unwrap();
    db.execute_batch(
        "CREATE TABLE conversation_summaries (
            conversation_id TEXT PRIMARY KEY,
            parent_conversation_id TEXT NOT NULL DEFAULT '',
            nesting_depth INTEGER NOT NULL DEFAULT 0
         );
         INSERT INTO conversation_summaries VALUES
           ('conv-agy-1', '', 0),
           ('conv-child-1', 'conv-agy-1', 1),
           ('conv-grandchild-2', 'conv-child-1', 2);",
    )
    .unwrap();
    drop(db);

    // Send two messages from @reviewer (pane-pi) to @lead (pane-agy / conv-agy-1).
    for (req_id, text) in [
        ("req-sub-1", "@lead first task for parent"),
        ("req-sub-2", "@lead second queued task for parent"),
    ] {
        crate::execute_message_operation(
            "send",
            json!({
                "request_id": req_id,
                "source": text,
                "author_kind": "agent_session",
            }),
            &fx.runtime_with_clock("pane-pi", &clock),
        )
        .unwrap();
    }

    // Parent picks up first message via Stop continuation (arms final-reply claim).
    let parent_transcript = brain.join("conv-agy-1/.system_generated/logs/transcript.jsonl");
    fs::create_dir_all(parent_transcript.parent().unwrap()).unwrap();
    fs::write(&parent_transcript, "").unwrap();
    let first_stop = run_stop_with_report(
        &json!({
            "conversationId": "conv-agy-1",
            "fullyIdle": true,
            "transcriptPath": parent_transcript,
        })
        .to_string(),
        &fx.runtime_with_clock("pane-agy", &clock),
    );
    assert_eq!(first_stop.output["decision"], "continue");
    assert!(!first_stop.settled_delivery);

    // Queue an urgent steer for parent while parent is working and spawns subagents.
    enqueue_urgent(
        &fx.state,
        "conv-agy-1",
        &UrgentDelivery {
            from: Some("@pi".to_owned()),
            message_id: None,
            attempt_id: None,
            body: "Parent-only urgent steer".to_owned(),
            sent_at_ms: Some(2_010),
        },
    )
    .unwrap();

    // Both depth-1 child and depth-2 grandchild fire SessionStart, PreInvocation (0 & 1),
    // and Stop (fullyIdle: true). Every single one MUST be a strict {} no-op.
    for sub_cid in ["conv-child-1", "conv-grandchild-2"] {
        let sub_transcript = brain
            .join(sub_cid)
            .join(".system_generated/logs/transcript.jsonl");
        fs::create_dir_all(sub_transcript.parent().unwrap()).unwrap();
        fs::write(
            &sub_transcript,
            "{\"type\":\"PLANNER_RESPONSE\",\"content\":\"Subagent finished.\"}\n",
        )
        .unwrap();
        let rt = fx.runtime_with_clock("pane-agy", &clock);

        let ss = run_session_start(
            &json!({
                "conversationId": sub_cid,
                "transcriptPath": sub_transcript,
            })
            .to_string(),
            &rt,
        );
        assert_eq!(
            ss,
            json!({}),
            "{sub_cid} SessionStart must return {{}}, got: {ss}"
        );

        let pi0 = run_pre_invocation(
            &json!({
                "conversationId": sub_cid,
                "invocationNum": 0,
                "lastUserInput": "@reviewer rogue subagent mention must not send",
                "transcriptPath": sub_transcript,
            })
            .to_string(),
            &rt,
        );
        assert_eq!(
            pi0,
            json!({}),
            "{sub_cid} PreInvocation(0) must return {{}}, got: {pi0}"
        );

        let pi1 = run_pre_invocation(
            &json!({
                "conversationId": sub_cid,
                "invocationNum": 1,
                "transcriptPath": sub_transcript,
            })
            .to_string(),
            &rt,
        );
        assert_eq!(
            pi1,
            json!({}),
            "{sub_cid} PreInvocation(1) must return {{}}, got: {pi1}"
        );

        let stop = run_stop_with_report(
            &json!({
                "conversationId": sub_cid,
                "fullyIdle": true,
                "transcriptPath": sub_transcript,
            })
            .to_string(),
            &rt,
        );
        assert_eq!(
            stop,
            StopRun {
                output: json!({}),
                settled_delivery: false,
                entered_between_turns: false,
            },
            "{sub_cid} Stop must be a no-op"
        );
    }

    // Verify @pi received ZERO rogue mentions from subagents, and parent's state is intact.
    let mut store = StateStore::open(&fx.state).unwrap();
    let pi_queued_before = store
        .transaction(|tx| tx.queued_mailbox_heads(&ns))
        .unwrap()
        .into_iter()
        .filter(|(addr, _, _)| addr.as_str() == "addr-pi")
        .count();
    assert_eq!(
        pi_queued_before, 0,
        "subagent PreInvocation must not send @pi mention"
    );
    let held_before = store.transaction(|tx| tx.held_deliveries(&ns)).unwrap();
    assert!(
        held_before.is_empty(),
        "parent delivery must not be held by subagent hooks: count={}",
        held_before.len()
    );

    // Parent receives its own intact urgent steer on invocationNum: 1.
    let parent_mid = run_pre_invocation(
        &json!({
            "conversationId": "conv-agy-1",
            "invocationNum": 1,
            "transcriptPath": parent_transcript,
        })
        .to_string(),
        &fx.runtime_with_clock("pane-agy", &clock),
    );
    assert!(
        parent_mid
            .pointer("/injectSteps/0/systemMessage/systemMessage")
            .and_then(Value::as_str)
            .unwrap_or("")
            .contains("Parent-only urgent steer"),
        "parent urgent steer must survive subagent hooks: {parent_mid}"
    );

    // Parent finishes its turn -> auto-settles delivery 1 and continues directly into delivery 2.
    fs::write(
        &parent_transcript,
        "{\"type\":\"PLANNER_RESPONSE\",\"content\":\"Parent completed first task cleanly.\"}\n",
    )
    .unwrap();
    let parent_stop = run_stop_with_report(
        &json!({
            "conversationId": "conv-agy-1",
            "fullyIdle": true,
            "transcriptPath": parent_transcript,
        })
        .to_string(),
        &fx.runtime_with_clock("pane-agy", &clock),
    );
    assert!(
        parent_stop.settled_delivery,
        "parent Stop must auto-settle its armed delivery"
    );
    assert_eq!(
        parent_stop.output["decision"], "continue",
        "parent Stop must pick up queued second task cleanly: {}",
        parent_stop.output
    );
    let pi_queued_after = store
        .transaction(|tx| tx.queued_mailbox_heads(&ns))
        .unwrap()
        .into_iter()
        .filter(|(addr, _, _)| addr.as_str() == "addr-pi")
        .count();
    assert_eq!(
        pi_queued_after, 1,
        "@pi must receive exactly one settled reply from parent"
    );
}

#[test]
fn agy_subagent_detector_works_without_summaries_db_and_allows_root_rollover() {
    use std::{collections::BTreeMap, ffi::OsString, io};

    struct EnvOnly(BTreeMap<String, OsString>);
    impl crate::mux::home::Inherited for EnvOnly {
        fn var(&self, name: &str) -> Option<OsString> {
            self.0.get(name).cloned()
        }
        fn id(&self) -> u32 {
            1
        }
        fn ancestors(&self) -> Vec<u32> {
            Vec::new()
        }
        fn peer(&self, _socket: &Path) -> io::Result<u32> {
            Err(io::Error::other("unused"))
        }
        fn claimed(
            &self,
            _socket: &Path,
            _block: &str,
        ) -> Result<crate::mux::home::Claimed, String> {
            Err("unused".to_owned())
        }
        fn incarnation(&self, _pid: u32) -> Option<String> {
            None
        }
    }

    let root = TempDir::new("subagent-fs-only");
    let state = root.0.join("state");
    let app_data = root.0.join("app-data");
    let brain = app_data.join("brain");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&brain).unwrap();

    // Bind block:<uuid> directly in <state>/rex/sessions/<uuid>.json for parent root.
    let block_uuid = "01a26e70-179b-714b-883f-ed8ac9315126";
    let block = format!("block:{block_uuid}");
    let sessions_dir = state.join("rex/sessions");
    fs::create_dir_all(&sessions_dir).unwrap();
    fs::write(
        sessions_dir.join(format!("{block_uuid}.json")),
        json!({
            "block": block,
            "endpoint": "rex:/tmp/rex.sock",
            "space": "session:s",
            "foreground": "100@1",
            "agent": "100@1",
            "runtime": "agy",
            "session": "conv-root-live",
            "bound_at_ms": 1_000,
        })
        .to_string(),
    )
    .unwrap();

    // No conversation_summaries.db at all — only filesystem artifacts.
    fs::create_dir_all(brain.join("conv-root-live/.system_generated/subagents")).unwrap();
    fs::write(
        brain.join("conv-root-live/.system_generated/subagents/conv-fs-child.json"),
        r#"{"conversationId":"conv-fs-child"}"#,
    )
    .unwrap();
    fs::create_dir_all(brain.join("conv-fs-child/.system_generated/subagents")).unwrap();
    fs::write(
        brain.join("conv-fs-child/.system_generated/subagents/conv-fs-grandchild.json"),
        r#"{"conversationId":"conv-fs-grandchild"}"#,
    )
    .unwrap();
    fs::create_dir_all(brain.join("conv-fs-msg-only/.system_generated/messages")).unwrap();
    fs::write(
        brain.join("conv-fs-msg-only/.system_generated/messages/m1.json"),
        r#"{"sender":"conv-root-live","recipient":"conv-fs-msg-only","renderDetails":{"messageTitle":"Message from Parent Agent"}}"#,
    )
    .unwrap();

    let mut vars = BTreeMap::new();
    vars.insert("REX_BLOCK".into(), block.into());
    vars.insert(
        "ANTIGRAVITY_APP_DATA_DIR".into(),
        app_data.as_os_str().to_os_string(),
    );
    let env = EnvOnly(vars);

    // Positive controls: child, grandchild, and parent-message-only subagents detected without DB.
    for cid in ["conv-fs-child", "conv-fs-grandchild", "conv-fs-msg-only"] {
        let input = json!({
            "conversationId": cid,
            "artifactDirectoryPath": brain.join(cid),
        })
        .to_string();
        assert!(
            is_subagent_hook_input(&state, &input, &env),
            "expected {cid} to be detected as subagent without summaries DB"
        );
    }

    // Negative controls: current root and fresh /new root MUST NOT be classified as subagents.
    for root_cid in ["conv-root-live", "conv-fresh-new-root"] {
        let input = json!({
            "conversationId": root_cid,
            "artifactDirectoryPath": brain.join(root_cid),
        })
        .to_string();
        assert!(
            !is_subagent_hook_input(&state, &input, &env),
            "root conversation {root_cid} must not be classified as subagent"
        );
    }
}

#[test]
fn delivery_inbox_surfaces_held_pointer_for_pane_after_session_rollover() {
    let fx = Fixture::two_agents();
    let clock = FixedClock::new(2_000);
    let pointer_prompt = fx.dispatch_pointer_wake(
        "req-held-inbox",
        "check held inbox after rollover",
        "attempt-held-inbox",
        DeliveryState::Acknowledged,
        2_000,
    );
    let nonce = pointer_prompt
        .strip_prefix("Namedrop message ")
        .and_then(|rest| rest.get(..8))
        .expect("pointer prompt starts with nonce")
        .to_owned();

    // A process restart moves pane-agy to a new session and holds the prior attempt.
    fx.mux.set_session("pane-agy", "conv-agy-2");
    fx.mux
        .set_state("pane-agy", crate::mux::AgentState::Working);
    clock.set(2_050);
    let agy_rt = fx.runtime_with_clock("pane-agy", &clock);
    crate::lifecycle::handle_mux_event(
        &agy_rt,
        &crate::mux::MuxEvent::AgentStatusChanged(crate::mux::PaneSlot {
            space: crate::SpaceId::new("space-1"),
            pane: crate::mux::PaneId::new("pane-agy"),
            tab: None,
        }),
    )
    .unwrap();

    // Register the new session on the same pane so delivery.inbox succeeds.
    run_session_start(
        &json!({"conversationId": "conv-agy-2"}).to_string(),
        &agy_rt,
    );

    let inbox = crate::execute_integration_operation("delivery.inbox", json!({}), &agy_rt)
        .expect("delivery.inbox succeeds on the pane's new session");
    assert_eq!(inbox["envelopes"], json!([]));
    let nonces = inbox
        .pointer("/held/nonces")
        .and_then(Value::as_array)
        .expect("delivery.inbox must surface held pointer nonces for this pane after rollover");
    assert!(
        nonces.iter().any(|v| v.as_str() == Some(nonce.as_str())),
        "expected held nonce {nonce} in inbox: {inbox}"
    );
    let guidance = inbox
        .pointer("/held/guidance")
        .and_then(Value::as_str)
        .unwrap_or("");
    assert!(
        guidance.contains("delivery cancel-held"),
        "expected held guidance in inbox: {inbox}"
    );
    assert!(
        guidance.contains("namedrop_reply"),
        "expected namedrop_reply note in held guidance: {inbox}"
    );
}

#[test]
fn is_subagent_in_summaries_db_handles_sql_null_columns() {
    let root = TempDir::new("summaries-null");
    let app_data = root.0.join("app-data");
    fs::create_dir_all(&app_data).unwrap();
    let db = rusqlite::Connection::open(app_data.join("conversation_summaries.db")).unwrap();
    db.execute_batch(
        "CREATE TABLE conversation_summaries (
            conversation_id TEXT PRIMARY KEY,
            parent_conversation_id TEXT,
            nesting_depth INTEGER
         );
         CREATE TABLE conversation_parents (
            conversation_id TEXT PRIMARY KEY,
            parent_id TEXT
         );
         INSERT INTO conversation_summaries VALUES
           ('conv-null-depth-child', 'conv-root', NULL),
           ('conv-null-parent-depth', NULL, 1),
           ('conv-null-both-root', NULL, NULL),
           ('conv-blank-parent-zero', '   ', 0);
         INSERT INTO conversation_parents VALUES
           ('conv-parents-null', NULL),
           ('conv-parents-blank', '  '),
           ('conv-parents-child', 'conv-root');",
    )
    .unwrap();
    drop(db);

    assert!(
        is_subagent_in_summaries_db(&app_data, "conv-null-depth-child"),
        "NULL nesting_depth with non-empty parent_conversation_id must not fail open"
    );
    assert!(
        is_subagent_in_summaries_db(&app_data, "conv-null-parent-depth"),
        "NULL parent_conversation_id with nesting_depth > 0 must not fail open"
    );
    assert!(
        is_subagent_in_summaries_db(&app_data, "conv-parents-child"),
        "non-empty parent_id in conversation_parents must detect subagent"
    );
    for root_cid in [
        "conv-null-both-root",
        "conv-blank-parent-zero",
        "conv-parents-null",
        "conv-parents-blank",
        "conv-missing",
    ] {
        assert!(
            !is_subagent_in_summaries_db(&app_data, root_cid),
            "root/absent row {root_cid} must not be classified as subagent"
        );
    }
}

#[test]
fn pre_invocation_warns_when_pane_has_held_delivery_and_fails_open_on_store_errors() {
    let fx = Fixture::two_agents();
    let clock = FixedClock::new(2_000);
    let _pointer_prompt = fx.dispatch_pointer_wake(
        "req-pre-held",
        "check pre-invocation held warning",
        "attempt-pre-held",
        DeliveryState::Acknowledged,
        2_000,
    );

    // Move pane-agy to a replacement session via process restart so the attempt enters Held.
    fx.mux.set_session("pane-agy", "conv-agy-2");
    fx.mux
        .set_state("pane-agy", crate::mux::AgentState::Working);
    clock.set(2_050);
    let agy_rt = fx.runtime_with_clock("pane-agy", &clock);
    crate::lifecycle::handle_mux_event(
        &agy_rt,
        &crate::mux::MuxEvent::AgentStatusChanged(crate::mux::PaneSlot {
            space: crate::SpaceId::new("space-1"),
            pane: crate::mux::PaneId::new("pane-agy"),
            tab: None,
        }),
    )
    .unwrap();

    // PreInvocation on invocationNum == 0 injects a concise held-delivery warning.
    let out = run_pre_invocation(
        &json!({
            "conversationId": "conv-agy-2",
            "invocationNum": 0,
            "lastUserInput": "check inbox",
        })
        .to_string(),
        &agy_rt,
    );
    assert_strict_protojson(&out, &["injectSteps"]);
    let msg = out
        .pointer("/injectSteps/0/systemMessage/systemMessage")
        .and_then(Value::as_str)
        .expect("expected held warning injected into PreInvocation");
    assert!(
        msg.contains("attempt-pre-held"),
        "missing attempt id: {msg}"
    );
    assert!(
        msg.contains("namedrop_reply"),
        "warning must state held attempts cannot settle via namedrop_reply: {msg}"
    );
    assert!(
        msg.contains("delivery cancel-held"),
        "warning must instruct asking the human before delivery cancel-held: {msg}"
    );
    assert!(
        !msg.contains(crate::hook::DELIVERY_MARKER),
        "held warning must not spoof an authenticated delivery marker: {msg}"
    );

    // Clear pointer_nonce to prove non-pointer held attempts also warn.
    rusqlite::Connection::open(fx.state.join("namedrop.sqlite3"))
        .unwrap()
        .execute("UPDATE delivery_attempt_state SET pointer_nonce = NULL", [])
        .unwrap();
    let non_pointer = run_pre_invocation(
        &json!({
            "conversationId": "conv-agy-2",
            "invocationNum": 0,
            "lastUserInput": "still checking",
        })
        .to_string(),
        &agy_rt,
    );
    assert_strict_protojson(&non_pointer, &["injectSteps"]);
    let non_pointer_msg = non_pointer
        .pointer("/injectSteps/0/systemMessage/systemMessage")
        .and_then(Value::as_str)
        .expect("non-pointer held attempt must still warn");
    assert!(
        non_pointer_msg.contains("attempt-pre-held"),
        "{non_pointer_msg}"
    );
    assert!(
        non_pointer_msg.contains("namedrop_reply"),
        "{non_pointer_msg}"
    );

    // Mid-turn invocationNum > 0 does not repeat the held warning.
    let mid_turn = run_pre_invocation(
        &json!({
            "conversationId": "conv-agy-2",
            "invocationNum": 1,
        })
        .to_string(),
        &agy_rt,
    );
    assert_eq!(mid_turn, json!({}));

    // Corrupting the state database fails open cleanly instead of panicking or blocking.
    fs::write(fx.state.join("namedrop.sqlite3"), b"corrupt-sqlite-bytes").unwrap();
    let corrupt = run_pre_invocation(
        &json!({
            "conversationId": "conv-agy-2",
            "invocationNum": 0,
            "lastUserInput": "plain prompt under corrupt db",
        })
        .to_string(),
        &agy_rt,
    );
    assert_strict_protojson(&corrupt, &["injectSteps"]);
}

#[test]
fn stop_with_background_work_records_between_turns_and_mention_preserves_it() {
    let fx = Fixture::two_agents();
    let agy_rt = fx.runtime_for("pane-agy");
    let socket = agy_rt.session_socket_id;

    // 1. Ordinary user prompt transitions session to Prompted.
    let _ = run_pre_invocation(
        &json!({
            "conversationId": "conv-agy-1",
            "invocationNum": 0,
            "lastUserInput": "spawn research subagent",
        })
        .to_string(),
        &agy_rt,
    );
    assert!(matches!(
        crate::turn_phase::read(&fx.state, socket, "conv-agy-1"),
        Some(crate::turn_phase::TurnPhase::Prompted { .. })
    ));

    // 2. Stop with fullyIdle: false keeps Stop output {} while recording Stopped
    //    and signalling mailbox wake so prompt-ready delivery can proceed.
    let stop_run = run_stop_with_report(
        &json!({
            "conversationId": "conv-agy-1",
            "fullyIdle": false,
            "terminationReason": "NO_TOOL_CALL"
        })
        .to_string(),
        &agy_rt,
    );
    assert_eq!(stop_run.output, json!({}));
    assert!(!stop_run.settled_delivery);
    assert!(stop_run.entered_between_turns);
    assert!(matches!(
        crate::turn_phase::read(&fx.state, socket, "conv-agy-1"),
        Some(crate::turn_phase::TurnPhase::Stopped { .. })
    ));

    // 3. Column-0 @mention terminated by PreInvocation rolls back via Blocked
    //    so the parent pane stays Stopped.
    let mention = run_pre_invocation(
        &json!({
            "conversationId": "conv-agy-1",
            "invocationNum": 0,
            "lastUserInput": "@reviewer quick ping while subagents run",
        })
        .to_string(),
        &agy_rt,
    );
    assert!(is_mention_terminated(&mention));
    assert!(matches!(
        crate::turn_phase::read(&fx.state, socket, "conv-agy-1"),
        Some(crate::turn_phase::TurnPhase::Stopped { .. })
    ));
}

#[test]
fn pre_invocation_continuation_still_surfaces_held_delivery_warning() {
    let fx = Fixture::two_agents();
    let pi_rt = fx.runtime_for("pane-pi");
    let agy_rt = fx.runtime_for("pane-agy");

    // Queue a message and move its attempt to Held on @lead (pane-agy).
    crate::execute_message_operation(
        "send",
        json!({
            "request_id": "req-cont-held-1",
            "source": "@lead held attempt before continuation",
            "author_kind": "agent_session"
        }),
        &pi_rt,
    )
    .unwrap();
    let mut store = StateStore::open(&fx.state).unwrap();
    let ns = crate::StateNamespace::for_space(agy_rt.session_socket_id, "space-1");
    store
        .transaction(|tx| {
            let now = 2_000;
            let attr = MutationAttribution::new(ActorKind::Plugin, "test", now);
            let candidate = tx
                .dispatch_candidate(&ns, &crate::PaneAddressId::new("addr-agy"))?
                .expect("queued candidate");
            let leased = tx
                .lease_mailbox_head(
                    &ns,
                    &crate::PaneAddressId::new("addr-agy"),
                    &LeaseDraft {
                        attempt_id: DeliveryAttemptId::new("attempt-cont-held"),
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
                DeliveryState::Submitted,
                &attr,
            )?;
            tx.transition_delivery_attempt(&ns, &leased.attempt_id, DeliveryState::Held, &attr)?;
            Ok(())
        })
        .unwrap();

    // Simulate an active Stop-armed continuation turn for another attempt.
    save_active_turn(
        &fx.state,
        agy_rt.session_socket_id,
        "conv-agy-1",
        &ActiveTurn {
            turn_id: "agy-turn-cont-1".to_owned(),
            continuation_attempt_id: Some("attempt-active-cont".to_owned()),
        },
    );

    let cont = run_pre_invocation(
        &json!({
            "conversationId": "conv-agy-1",
            "invocationNum": 0,
            "lastUserInput": "",
        })
        .to_string(),
        &agy_rt,
    );
    assert_strict_protojson(&cont, &["injectSteps"]);
    let msg = cont
        .pointer("/injectSteps/0/systemMessage/systemMessage")
        .and_then(Value::as_str)
        .expect("continuation turn must surface held warning");
    assert!(msg.contains("attempt-cont-held"), "{msg}");
    assert!(msg.contains("namedrop_reply"), "{msg}");
    assert!(msg.contains("delivery cancel-held"), "{msg}");
}
