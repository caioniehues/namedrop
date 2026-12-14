mod prompt_box_tests {
    use super::super::*;

    const AGY: crate::AgentRuntime = crate::AgentRuntime::Agy;
    const RULE: &str = "\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}";

    fn boxed(inner: &str) -> String {
        format!("{RULE}\n{inner}\n{RULE}\n")
    }

    #[test]
    fn agy_empty_and_faint_placeholder_are_not_drafts() {
        for inner in [
            "> ",
            ">",
            ">   ",
            " > ",
            "> \u{1b}[2mAsk Antigravity anything...\u{1b}[0m",
            // Cursor in reverse video on the first letter of a faint hint.
            "> \u{1b}[7mA\u{1b}[0m\u{1b}[2msk Antigravity anything...\u{1b}[0m",
            "> \u{1b}[0m\u{1b}[7mT\u{1b}[0m\u{1b}[2mype a message\u{1b}[0m\r",
        ] {
            assert_eq!(
                prompt_box(&boxed(inner), AGY),
                PromptBox::Empty,
                "{inner:?}"
            );
        }
    }

    #[test]
    fn agy_typed_draft_and_cursor_positions_are_drafts() {
        for inner in [
            "> my unsent draft",
            " > indented draft",
            // Cursor moved back into the draft.
            "> my unsent dr\u{1b}[0m\u{1b}[7ma\u{1b}[0mft\r",
            // Single typed character under reverse-video cursor with no faint hint.
            "> \u{1b}[0m\u{1b}[7mx\u{1b}[0m\r",
            // 24-bit color parameters containing `2` are not the faint attribute.
            "> \u{1b}[38;2;2;2;2mtyped\u{1b}[0m",
        ] {
            assert_eq!(
                prompt_box(&boxed(inner), AGY),
                PromptBox::Draft,
                "{inner:?}"
            );
        }
    }

    #[test]
    fn agy_multiline_draft_between_rules_is_a_draft() {
        let two_lines = boxed("> first line\n  second line");
        assert_eq!(prompt_box(&two_lines, AGY), PromptBox::Draft);

        let second_line_only = boxed("> \n  continuation draft");
        assert_eq!(prompt_box(&second_line_only, AGY), PromptBox::Draft);

        let quoted_inside_draft = boxed("> first line\n> quoted second line");
        assert_eq!(prompt_box(&quoted_inside_draft, AGY), PromptBox::Draft);

        // An earlier prompt box in the scrollback does not mask an empty bottom box.
        let earlier_then_empty = format!(
            "{RULE}\n> earlier prompt\n{RULE}\nassistant answer\n{RULE}\n> \u{1b}[2mAsk anything\u{1b}[0m\n{RULE}\n"
        );
        assert_eq!(prompt_box(&earlier_then_empty, AGY), PromptBox::Empty);
    }

    #[test]
    fn agy_screen_without_box_is_unseen() {
        for screen in [
            "",
            "plain shell output\n$ ",
            "> an earlier prompt\n\nanswer\n",
            // Horizontal rule shorter than 4 characters.
            "\u{2500}\u{2500}\u{2500}\n> \n\u{2500}\u{2500}\u{2500}\n",
            // Rule containing text is not a plain horizontal rule.
            "\u{2500}\u{2500} title \u{2500}\u{2500}\n> \n\u{2500}\u{2500}\u{2500}\u{2500}\n",
            // Missing space after `>`.
            &format!("{RULE}\n>no-space\n{RULE}\n"),
            // Unclosed box with no closing horizontal rule below.
            &format!("{RULE}\n> \nstatus line\n"),
        ] {
            assert_eq!(prompt_box(screen, AGY), PromptBox::Unseen, "{screen:?}");
        }
    }

    #[test]
    fn pi_bypasses_prompt_box_scraping_in_agent_wait() {
        let mux = crate::mux::fake::FakeMux::world().build();
        let runtime = LifecycleRuntime {
            state_directory: std::path::Path::new("/tmp"),
            home_directory: None,
            agent_config: crate::AgentConfigDirectories::default(),
            cwd: std::path::Path::new("/tmp"),
            workspace_id: Some("workspace-1"),
            current_pane_id: None,
            session_socket_id: "rex:/tmp/test.sock",
            mux: &mux,
            clock: &crate::SystemClock,
            ids: &crate::ProcessIds::default(),
        };
        let make_pane = |kind: crate::AgentRuntime, status: Option<AgentState>| DiscoveredPane {
            pane_id: "pane-1".to_owned(),
            terminal_id: "terminal-1".to_owned(),
            tab_id: "tab-1".to_owned(),
            workspace_id: "workspace-1".to_owned(),
            cwd: None,
            pane_label: None,
            agent: Some(crate::mux::AgentIdentity {
                kind: crate::mux::AgentKind::Known(kind),
                label: Some(kind.as_str().to_owned()),
                session: crate::mux::SessionClaim::Reported(crate::AgentSessionId::new(
                    "session-1",
                )),
            }),
            agent_status: status,
            idle_state_label: None,
            same_process_rollover: None,
        };

        // Pi returns None when settled without attempting to read the PTY screen.
        assert_eq!(
            agent_wait(
                &runtime,
                &make_pane(crate::AgentRuntime::Pi, Some(AgentState::Idle))
            ),
            None
        );
        assert_eq!(
            agent_wait(
                &runtime,
                &make_pane(crate::AgentRuntime::Pi, Some(AgentState::Done))
            ),
            None
        );
        assert_eq!(
            agent_wait(
                &runtime,
                &make_pane(crate::AgentRuntime::Pi, Some(AgentState::Working))
            ),
            Some(AgentWait::Status(Some(AgentState::Working)))
        );
        assert_eq!(
            agent_wait(&runtime, &make_pane(crate::AgentRuntime::Pi, None)),
            Some(AgentWait::Status(None))
        );
        assert_eq!(
            prompt_box(&boxed("> unsent draft"), crate::AgentRuntime::Pi),
            PromptBox::Empty
        );

        // Agy checks status first, then reads the prompt box when settled.
        assert_eq!(
            agent_wait(&runtime, &make_pane(AGY, Some(AgentState::Working))),
            Some(AgentWait::Status(Some(AgentState::Working)))
        );
        assert!(matches!(
            agent_wait(&runtime, &make_pane(AGY, Some(AgentState::Idle))),
            Some(AgentWait::ScreenUnread(crate::AgentRuntime::Agy, _))
        ));
    }

    #[test]
    fn agy_background_task_drawer_does_not_mask_empty_or_draft_prompt_box() {
        // Shared horizontal rule between empty prompt box and background-task drawer.
        let empty_with_drawer = format!(
            "{RULE}\n> \u{1b}[2mAsk Antigravity anything...\u{1b}[0m\n{RULE}\n> \u{25cf} [12:58:39] Namedrop Codebase Researcher\n  \u{25cf} Agent(research)\n{RULE}\n"
        );
        assert_eq!(prompt_box(&empty_with_drawer, AGY), PromptBox::Empty);

        // One hint line between prompt box and background-task drawer.
        let empty_with_gap_drawer = format!(
            "{RULE}\n> \n{RULE}\nctrl+t to hide tasks\n{RULE}\n> \u{280b} Running tests\n{RULE}\n"
        );
        assert_eq!(prompt_box(&empty_with_gap_drawer, AGY), PromptBox::Empty);

        // Unsent user draft above the background-task drawer still reads as Draft.
        let draft_with_drawer = format!(
            "{RULE}\n> hold on let me edit\n{RULE}\n> \u{25cf} [12:58:39] Worker\n{RULE}\n"
        );
        assert_eq!(prompt_box(&draft_with_drawer, AGY), PromptBox::Draft);

        // A lone prompt box where the person typed a bullet still reads as Draft.
        let lone_bullet_draft = boxed("> \u{25cf} my bullet draft");
        assert_eq!(prompt_box(&lone_bullet_draft, AGY), PromptBox::Draft);

        // Far-away scrollback prose is never mistaken for the live prompt box.
        let far_scrollback_then_drawer = format!(
            "{RULE}\n> \n{RULE}\nline1\nline2\nline3\nline4\n{RULE}\n> \u{25cf} [12:58:39] Worker\n{RULE}\n"
        );
        assert_eq!(
            prompt_box(&far_scrollback_then_drawer, AGY),
            PromptBox::Draft
        );
    }

    #[test]
    fn agy_working_between_turns_uses_prompt_box_and_delivers_when_empty() {
        let state = std::env::temp_dir().join(format!(
            "namedrop-delivery-between-turns-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&state);
        std::fs::create_dir_all(&state).expect("create temp state dir");

        let socket = "rex:/tmp/between-turns-test.sock";
        let empty_with_drawer = format!(
            "{RULE}\n> \u{1b}[2mAsk Antigravity anything...\u{1b}[0m\n{RULE}\n> \u{25cf} [12:58:39] Worker\n{RULE}\n"
        );
        let draft_with_drawer =
            format!("{RULE}\n> unsent draft\n{RULE}\n> \u{25cf} [12:58:39] Worker\n{RULE}\n");

        let make_pane = |pane_id: &str, status: AgentState| DiscoveredPane {
            pane_id: pane_id.to_owned(),
            terminal_id: "terminal-1".to_owned(),
            tab_id: "tab-1".to_owned(),
            workspace_id: "workspace-1".to_owned(),
            cwd: None,
            pane_label: None,
            agent: Some(crate::mux::AgentIdentity {
                kind: crate::mux::AgentKind::Known(AGY),
                label: Some("agy".to_owned()),
                session: crate::mux::SessionClaim::Reported(crate::AgentSessionId::new(
                    "sess-between",
                )),
            }),
            agent_status: Some(status),
            idle_state_label: None,
            same_process_rollover: None,
        };

        let mux = crate::mux::fake::FakeMux::world()
            .endpoint(socket)
            .space("workspace-1")
            .pane("pane-empty")
            .screen(&empty_with_drawer)
            .pane("pane-draft")
            .screen(&draft_with_drawer)
            .pane("pane-unseen")
            .screen("plain output without box\n")
            .build();
        let runtime = LifecycleRuntime {
            state_directory: &state,
            home_directory: None,
            agent_config: crate::AgentConfigDirectories::default(),
            cwd: &state,
            workspace_id: Some("workspace-1"),
            current_pane_id: None,
            session_socket_id: socket,
            mux: &mux,
            clock: &crate::SystemClock,
            ids: &crate::ProcessIds::default(),
        };

        // Before any Stop edge, Working waits on status.
        assert_eq!(
            agent_wait(&runtime, &make_pane("pane-empty", AgentState::Working)),
            Some(AgentWait::Status(Some(AgentState::Working)))
        );

        // Prompted turn still waits on status.
        crate::turn_phase::record(
            &state,
            socket,
            "sess-between",
            crate::turn_phase::TurnEdge::Prompt,
            100,
        );
        assert_eq!(
            agent_wait(&runtime, &make_pane("pane-empty", AgentState::Working)),
            Some(AgentWait::Status(Some(AgentState::Working)))
        );

        // Once Stop recorded between turns, empty box delivers despite Working + task drawer.
        crate::turn_phase::record(
            &state,
            socket,
            "sess-between",
            crate::turn_phase::TurnEdge::Stop,
            200,
        );
        assert_eq!(
            agent_wait(&runtime, &make_pane("pane-empty", AgentState::Working)),
            None
        );
        // User draft still holds safely.
        assert_eq!(
            agent_wait(&runtime, &make_pane("pane-draft", AgentState::Working)),
            Some(AgentWait::Draft(AGY))
        );
        // Unseen box fails closed with PromptBoxUnseen.
        assert_eq!(
            agent_wait(&runtime, &make_pane("pane-unseen", AgentState::Working)),
            Some(AgentWait::PromptBoxUnseen)
        );
        // Blocked status (permission prompt) never bypasses via between-turns.
        assert_eq!(
            agent_wait(&runtime, &make_pane("pane-empty", AgentState::Blocked)),
            Some(AgentWait::Status(Some(AgentState::Blocked)))
        );

        let _ = std::fs::remove_dir_all(&state);
    }
}

mod observation_tests {
    use super::super::*;
    use crate::{AgentSessionId, PaneAddressId, PaneBindingId};

    const CREATED_AT_MS: u64 = 1_000;

    fn attempt(state: DeliveryState) -> InflightDeliveryAttempt {
        InflightDeliveryAttempt {
            attempt_id: DeliveryAttemptId::new("attempt-1"),
            address_id: PaneAddressId::new("address-1"),
            binding_id: PaneBindingId::new("binding-1"),
            state,
            binding_active: true,
            pane_id: "pane-1".to_owned(),
            agent_session_id: AgentSessionId::new("session-1"),
            created_at_ms: CREATED_AT_MS,
            lease_expires_at_ms: None,
            unpresented_pointer: false,
        }
    }

    fn pane(session: &str, status: &str) -> DiscoveredPane {
        DiscoveredPane {
            pane_id: "pane-1".to_owned(),
            terminal_id: "terminal-1".to_owned(),
            tab_id: "tab-1".to_owned(),
            workspace_id: "workspace-1".to_owned(),
            cwd: None,
            pane_label: None,
            agent: Some(crate::mux::AgentIdentity {
                kind: crate::mux::AgentKind::Unreported,
                label: None,
                session: crate::mux::SessionClaim::Reported(AgentSessionId::new(session)),
            }),
            agent_status: Some(AgentState::parse(status)),
            idle_state_label: None,
            same_process_rollover: None,
        }
    }

    #[test]
    fn an_inflight_attempt_is_observed_against_its_session_and_the_grace() {
        let pending = Observation::PendingGrace {
            due_at_ms: CREATED_AT_MS + ACKNOWLEDGEMENT_GRACE_MS,
        };
        let cases = [
            (
                DeliveryState::Acknowledged,
                "session-1",
                "idle",
                29_000,
                pending,
            ),
            (
                DeliveryState::Acknowledged,
                "session-1",
                "idle",
                30_000,
                Observation::Settle,
            ),
            (
                DeliveryState::Submitted,
                "session-1",
                "idle",
                10_000,
                pending,
            ),
            (
                DeliveryState::Acknowledged,
                "session-1",
                "working",
                29_000,
                Observation::Unchanged,
            ),
            (
                DeliveryState::Acknowledged,
                "session-2",
                "idle",
                29_000,
                Observation::Hold,
            ),
        ];
        for (state, session, status, elapsed_ms, expected) in cases {
            assert_eq!(
                observe_agent_attempt(
                    &attempt(state),
                    Some(&pane(session, status)),
                    false,
                    CREATED_AT_MS + elapsed_ms,
                ),
                expected,
                "{state:?} on {session} {status} after {elapsed_ms} ms"
            );
        }
    }

    #[test]
    fn same_process_agy_rollover_defers_hold_only_for_unpresented_pointer_within_grace() {
        let make_pane = |kind: crate::AgentRuntime,
                         session: &str,
                         previous: Option<&str>,
                         status: &str| DiscoveredPane {
            pane_id: "pane-1".to_owned(),
            terminal_id: "terminal-1".to_owned(),
            tab_id: "tab-1".to_owned(),
            workspace_id: "workspace-1".to_owned(),
            cwd: None,
            pane_label: None,
            agent: Some(crate::mux::AgentIdentity {
                kind: crate::mux::AgentKind::Known(kind),
                label: Some(kind.as_str().to_owned()),
                session: crate::mux::SessionClaim::Reported(AgentSessionId::new(session)),
            }),
            agent_status: Some(AgentState::parse(status)),
            idle_state_label: None,
            same_process_rollover: previous.map(|prev| crate::mux::SameProcessRollover {
                runtime: kind,
                previous_session: AgentSessionId::new(prev),
            }),
        };
        let mut unpresented_ack = attempt(DeliveryState::Acknowledged);
        unpresented_ack.unpresented_pointer = true;
        let rollover_due = CREATED_AT_MS + WAKE_REBIND_GRACE_MS;

        // Same-process agy rollover with unpresented pointer inside grace -> PendingGrace.
        let agy_rollover = make_pane(
            crate::AgentRuntime::Agy,
            "session-2",
            Some("session-1"),
            "working",
        );
        for state in [
            DeliveryState::Dispatching,
            DeliveryState::Submitted,
            DeliveryState::Acknowledged,
        ] {
            let mut att = attempt(state);
            att.unpresented_pointer = true;
            att.lease_expires_at_ms = Some(CREATED_AT_MS + LEASE_DURATION_MS);
            assert_eq!(
                observe_agent_attempt(&att, Some(&agy_rollover), false, CREATED_AT_MS + 75),
                Observation::PendingGrace {
                    due_at_ms: rollover_due,
                },
                "expected grace deferral for {state:?}"
            );
        }

        // At grace deadline -> Hold.
        assert_eq!(
            observe_agent_attempt(&unpresented_ack, Some(&agy_rollover), false, rollover_due),
            Observation::Hold
        );

        // Already-presented mid-delivery rollover -> Hold immediately.
        let presented_ack = attempt(DeliveryState::Acknowledged);
        assert_eq!(
            observe_agent_attempt(
                &presented_ack,
                Some(&agy_rollover),
                false,
                CREATED_AT_MS + 75
            ),
            Observation::Hold
        );

        // Process restart (no same_process_previous_session) -> Hold immediately.
        let restarted = make_pane(crate::AgentRuntime::Agy, "session-2", None, "working");
        assert_eq!(
            observe_agent_attempt(
                &unpresented_ack,
                Some(&restarted),
                false,
                CREATED_AT_MS + 75
            ),
            Observation::Hold
        );

        // Server restart -> Hold immediately.
        assert_eq!(
            observe_agent_attempt(
                &unpresented_ack,
                Some(&agy_rollover),
                true,
                CREATED_AT_MS + 75
            ),
            Observation::Hold
        );

        // Non-agy runtime -> Hold immediately.
        let pi_rollover = make_pane(
            crate::AgentRuntime::Pi,
            "session-2",
            Some("session-1"),
            "working",
        );
        assert_eq!(
            observe_agent_attempt(
                &unpresented_ack,
                Some(&pi_rollover),
                false,
                CREATED_AT_MS + 75
            ),
            Observation::Hold
        );

        // Transient AgentKind::Unreported with verified agy rollover -> PendingGrace.
        let mut unreported_agy = agy_rollover.clone();
        if let Some(agent) = &mut unreported_agy.agent {
            agent.kind = crate::mux::AgentKind::Unreported;
            agent.label = None;
        }
        unreported_agy.agent_status = None;
        assert_eq!(
            observe_agent_attempt(
                &unpresented_ack,
                Some(&unreported_agy),
                false,
                CREATED_AT_MS + 75
            ),
            Observation::PendingGrace {
                due_at_ms: rollover_due,
            }
        );

        // Transient AgentKind::Unreported with non-agy (pi) rollover -> Hold immediately.
        let mut unreported_pi = pi_rollover.clone();
        if let Some(agent) = &mut unreported_pi.agent {
            agent.kind = crate::mux::AgentKind::Unreported;
            agent.label = None;
        }
        unreported_pi.agent_status = None;
        assert_eq!(
            observe_agent_attempt(
                &unpresented_ack,
                Some(&unreported_pi),
                false,
                CREATED_AT_MS + 75
            ),
            Observation::Hold
        );

        // Unknown/Other agent kind even with rollover metadata -> Hold immediately.
        let mut other_kind = agy_rollover.clone();
        if let Some(agent) = &mut other_kind.agent {
            agent.kind = crate::mux::AgentKind::Other("custom".to_owned());
        }
        assert_eq!(
            observe_agent_attempt(
                &unpresented_ack,
                Some(&other_kind),
                false,
                CREATED_AT_MS + 75
            ),
            Observation::Hold
        );

        // Expired lease while Dispatching -> Hold immediately.
        let mut expired_dispatching = attempt(DeliveryState::Dispatching);
        expired_dispatching.unpresented_pointer = true;
        expired_dispatching.lease_expires_at_ms = Some(CREATED_AT_MS + 50);
        assert_eq!(
            observe_agent_attempt(
                &expired_dispatching,
                Some(&agy_rollover),
                false,
                CREATED_AT_MS + 75
            ),
            Observation::Hold
        );
    }
}
