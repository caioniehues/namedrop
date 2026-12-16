#![cfg(feature = "test-support")]

#[path = "support/binary.rs"]
mod binary;

#[path = "support/cleanup.rs"]
mod cleanup;

#[path = "support/sync_cell.rs"]
mod sync_cell;

use namedrop::mux::{
    Depth, Effect, InputOutcome, MuxError,
    fake::{CHECKOUT_LISTINGS, FakeMux, ScopeKind, SentInput, StrictSpace, Takes},
};
use namedrop::*;
use serde_json::json;
use std::{
    fs,
    ops::Deref,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};
use sync_cell::{Cell, RefCell};

static NEXT: AtomicU64 = AtomicU64::new(1);

/// The U6 review's F3: a registered Rex module that Doctor cannot confirm is
/// reported as a notice that needs attention.
#[test]
fn doctor_reports_an_unconfirmed_rex_module_as_a_notice() {
    let endpoint = "rex:/tmp/u6-doctor-never-listens.sock";
    let f = Fixture::at(endpoint);
    let record = f.home.join(".config/namedrop/rex.json");
    let _ = fs::remove_file(&record);
    f.register();
    let healthy = diagnose_collaboration(&f.runtime());
    assert_eq!(
        healthy.status,
        HealthStatus::Healthy,
        "{endpoint}: {healthy:?}"
    );
    fs::create_dir_all(record.parent().unwrap()).unwrap();
    fs::write(
        &record,
        json!({"module": f.root.join("namedrop.lua"), "config": f.root.join("init.lua"), "line": "inserted", "server": endpoint})
            .to_string(),
    )
    .unwrap();
    let report = diagnose_collaboration(&f.runtime());
    let module = report
        .issues
        .iter()
        .find(|i| i.code == "ND-REX-001")
        .unwrap();
    assert_eq!(module.severity, HealthSeverity::Notice, "{module:?}");
    assert_eq!(module.summary, "The Rex module is not confirmed.");
    assert_eq!(report.status, HealthStatus::NeedsAttention);
}

struct Fixture {
    root: PathBuf,
    home: PathBuf,
    host: Host,
    ids: Ids,
    endpoint: &'static str,
}
impl Fixture {
    fn new() -> Self {
        Self::at("socket-a")
    }
    /// The fixture's world and state under `endpoint`.
    fn at(endpoint: &'static str) -> Self {
        let root = std::env::temp_dir().join(format!(
            "namedrop-health-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let home = root.join("home");
        fs::create_dir_all(&home).unwrap();
        Self {
            root,
            home,
            host: Host::new(endpoint),
            ids: Ids(AtomicU64::new(1)),
            endpoint,
        }
    }
    fn runtime(&self) -> LifecycleRuntime<'_, FakeMux, Time, Ids> {
        LifecycleRuntime {
            state_directory: &self.root,
            home_directory: Some(&self.home),
            agent_config: namedrop::AgentConfigDirectories::default(),
            cwd: Path::new("/repo"),
            workspace_id: None,
            current_pane_id: Some("pane-1"),
            session_socket_id: self.endpoint,
            mux: &self.host,
            clock: &Time,
            ids: &self.ids,
        }
    }
    fn register(&self) {
        let ns = StateNamespace::for_space(self.endpoint, "workspace-1");
        let attr = MutationAttribution::new(ActorKind::Human, "test", 100);
        let address = PaneAddressId::new("reviewer");
        StateStore::open(&self.root)
            .unwrap()
            .transaction(|tx| {
                tx.activate_worktree(&ns, &attr)?;
                tx.create_pane_address(
                    &ns,
                    &PaneAddressDraft {
                        id: address.clone(),
                        role_id: PaneRoleId::new("role"),
                        role_name: "Reviewer".into(),
                        role_description: "Review code".into(),
                        alias: "reviewer".into(),
                    },
                    &attr,
                )?;
                tx.bind_pane(
                    &ns,
                    &PaneBindingId::new("binding-1"),
                    &address,
                    "pane-1",
                    &attr,
                )?;
                tx.observe_agent_session(
                    &ns,
                    "observation-1",
                    &address,
                    &AgentSessionId::new("session-old"),
                    "idle",
                    &attr,
                )?;
                tx.complete_reconciliation(&ns)?;
                Ok(())
            })
            .unwrap();
        let challenge =
            issue_registration_challenge(&address, AgentRuntime::Pi, &self.runtime()).unwrap();
        execute_integration_operation("register",json!({"runtime":"pi","protocol_version":"collab/v1","nonce":challenge.nonce,"capabilities":complete_capability_profile()}),&self.runtime()).unwrap();
        install_integration_package(
            &self.home,
            AgentRuntime::Pi,
            &fs::canonicalize(std::env::current_exe().unwrap()).unwrap(),
            &self.root,
        )
        .unwrap();
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = cleanup::remove_fixture(&self.root);
    }
}
/// The old executor's switches, which a read hook and an input decider apply,
/// and its records, which the hooks fill. The space is last, so it judges
/// the world after the switches drop.
struct Host {
    session: Arc<RefCell<String>>,
    missing_session: Arc<Cell<bool>>,
    prompts: Arc<RefCell<Vec<(String, String)>>>,
    prompt_error: Arc<RefCell<Option<String>>>,
    space: StrictSpace,
}
impl Host {
    /// `/repo` open in workspace-1, listed by `workspace list`, `worktree
    /// list --cwd` and `--workspace`, and `pane list --workspace`, and one
    /// idle pi pane. It takes prompts to any pane and `pane report-metadata`,
    /// and reads no screen, process, or tab label.
    fn new(endpoint: &str) -> Self {
        let mux = FakeMux::world()
            .endpoint(endpoint)
            .space("workspace-1")
            .checkout("/repo")
            .unstamped()
            .pane("pane-1")
            .terminal("terminal-1")
            .tab("tab-1")
            .pi()
            .session("session-old")
            .idle()
            .build();
        let mut surveys = CHECKOUT_LISTINGS.to_vec();
        surveys.push((ScopeKind::Space, Depth::Panes));
        let host = Self {
            session: Arc::new(RefCell::new("session-old".into())),
            missing_session: Arc::new(Cell::new(false)),
            prompts: Arc::new(RefCell::new(Vec::new())),
            prompt_error: Arc::new(RefCell::new(None)),
            space: StrictSpace::new(
                mux,
                &surveys,
                Takes::prompts_and_metadata().effect(|effect| {
                    matches!(effect, Effect::ReloadKeybindings | Effect::OpenPopup(_))
                }),
            ),
        };
        host.on_apply(|_, effect| match effect {
            Effect::ReloadKeybindings => Err(MuxError::Unavailable(
                r#"unexpected command ["server", "reload-config"]"#.to_owned(),
            )),
            Effect::OpenPopup(_) => Err(MuxError::Unavailable(
                r#"unexpected command ["plugin", "pane", "open", ..]"#.to_owned(),
            )),
            _ => Ok(()),
        });
        let (session, missing_session) = (host.session.clone(), host.missing_session.clone());
        host.on_read(move |mux, _| {
            mux.set_session("pane-1", &session.borrow());
            if missing_session.get() {
                mux.clear_session("pane-1");
            }
            Ok(())
        });
        let prompts = host.prompts.clone();
        host.on_input(move |_, attempt| {
            if let SentInput::Prompt(text) = &attempt.input {
                prompts
                    .borrow_mut()
                    .push((attempt.pane.as_str().to_owned(), text.clone()));
            }
        });
        // An error without a Herdr code may have reached the pane, as the
        // adapter reads it.
        let prompt_error = host.prompt_error.clone();
        host.answer_with(move |_, _, input| {
            matches!(input, SentInput::Prompt(_)).then(|| match prompt_error.borrow().clone() {
                Some(error) => InputOutcome::Ambiguous(error),
                None => InputOutcome::Delivered,
            })
        });
        host
    }
}
impl Deref for Host {
    type Target = FakeMux;

    fn deref(&self) -> &FakeMux {
        &self.space
    }
}
struct Time;
impl Clock for Time {
    fn now_unix_ms(&self) -> u64 {
        100
    }
    fn wait_ms(&self, _: u64) {}
}
struct Ids(AtomicU64);
impl IdGenerator for Ids {
    fn next_id(&self, kind: &str) -> String {
        format!("{kind}-{}", self.0.fetch_add(1, Ordering::Relaxed))
    }
}

#[test]
fn doctor_rejects_saved_registration_after_live_session_changes_without_mutation() {
    let f = Fixture::new();
    f.register();
    let before = diagnose_collaboration(&f.runtime());
    assert_eq!(before.available_agents, 1);
    *f.host.session.borrow_mut() = "session-new".into();
    let database = fs::read(f.root.join("namedrop.sqlite3")).unwrap();
    let after = diagnose_collaboration(&f.runtime());
    assert_eq!(
        after.available_agents, 0,
        "a saved registration cannot establish the live session's readiness"
    );
    let issue = after
        .issues
        .iter()
        .find(|issue| issue.code == "ND-SESSION-001")
        .unwrap();
    assert_eq!(
        serde_json::to_value(issue).unwrap()["diagnostic"]["pane_id"],
        "pane-1"
    );
    assert_eq!(fs::read(f.root.join("namedrop.sqlite3")).unwrap(), database);
}

#[test]
fn doctor_targets_unnamed_panes_and_known_setup_actions() {
    let f = Fixture::new();
    let inactive = serde_json::to_value(diagnose_collaboration(&f.runtime())).unwrap();
    assert_eq!(inactive["issues"][0]["repair"]["operation"], "activate");
    execute_lifecycle_operation("activate", json!({"confirmed":true}), &f.runtime()).unwrap();
    let report = diagnose_collaboration(&f.runtime());
    let unnamed = report
        .issues
        .iter()
        .find(|issue| issue.code == "ND-SETUP-002")
        .unwrap();
    let value = serde_json::to_value(unnamed).unwrap();
    assert_eq!(value["diagnostic"]["pane_id"], "pane-1");
    assert_eq!(value["diagnostic"]["workspace_id"], "workspace-1");
    assert_eq!(value["diagnostic"]["runtime"], "pi");
    assert!(unnamed.repair.prompt.contains("pane-1"));
    execute_control_operation("worktree.pause", json!({}), &f.runtime()).unwrap();
    let report = diagnose_collaboration(&f.runtime());
    let paused = serde_json::to_value(
        report
            .issues
            .iter()
            .find(|issue| issue.code == "ND-SPACE-001")
            .unwrap(),
    )
    .unwrap();
    assert_eq!(paused["repair"]["operation"], "worktree.resume");
    let argv = paused["repair"]["command"].as_array().unwrap();
    assert!(
        argv.windows(2)
            .any(|words| words == [json!("space"), json!("resume")])
    );
}

#[test]
fn doctor_explains_missing_session_identity() {
    let f = Fixture::new();
    f.register();
    f.host.missing_session.set(true);
    let report = diagnose_collaboration(&f.runtime());
    let issue = report
        .issues
        .iter()
        .find(|issue| issue.code == "ND-SESSION-002")
        .unwrap();
    assert!(
        issue.explanation.contains("Rex pane running pi")
            && issue.explanation.contains("Submit the first prompt"),
        "{issue:?}"
    );
    assert_eq!(issue.repair.operation.as_deref(), Some("activate"));
    let command = issue.repair.command.as_ref().unwrap();
    assert!(
        command.iter().any(|arg| arg == "activate"),
        "repair command should reactivate Namedrop: {command:?}"
    );
    assert_eq!(report.available_agents, 0);
}

#[test]
fn doctor_checks_current_package_files_and_preserves_the_exact_error_read_only() {
    let f = Fixture::new();
    f.register();
    let hook = package_directory(&f.home, AgentRuntime::Pi, AgentConfigDirectories::default())
        .join("scripts/user-prompt-submit");
    fs::remove_file(&hook).unwrap();
    let database = fs::read(f.root.join("namedrop.sqlite3")).unwrap();
    let report = diagnose_collaboration(&f.runtime());
    assert_eq!(report.status, HealthStatus::NeedsAttention);
    assert_eq!(
        report.available_agents, 0,
        "registration alone cannot establish package readiness"
    );
    let issue = report
        .issues
        .iter()
        .find(|issue| issue.code == "ND-INTEGRATION-001")
        .unwrap();
    assert!(
        issue.explanation.contains(hook.to_str().unwrap()),
        "{issue:?}"
    );
    assert_eq!(
        serde_json::to_value(issue).unwrap()["diagnostic"]["source_id"],
        "integration-package-pi"
    );
    assert!(!hook.exists(), "doctor must not reinstall missing files");
    assert_eq!(fs::read(f.root.join("namedrop.sqlite3")).unwrap(), database);
}

/// The installer records the directory its wrappers bake, and Doctor
/// reports a record that names another, because a Rex pane's CLI would read
/// a directory its hooks never write.
#[test]
fn doctor_reports_an_install_record_that_differs_from_the_wrappers() {
    doctor_reports_an_install_record_in(REX, "Rex pane");
}

fn doctor_reports_an_install_record_in(endpoint: &'static str, place: &str) {
    let f = Fixture::at(endpoint);
    f.register();
    let record = f.home.join(".config/namedrop/state-directory");
    assert_eq!(
        fs::read_to_string(&record).unwrap(),
        format!("{}\n", f.root.display())
    );
    let codes = |report: &HealthReport| {
        report
            .issues
            .iter()
            .map(|issue| issue.code.clone())
            .collect::<Vec<_>>()
    };
    let report = diagnose_collaboration(&f.runtime());
    assert!(
        !codes(&report).contains(&"ND-INTEGRATION-002".to_owned()),
        "{report:?}"
    );
    fs::write(&record, "/elsewhere/namedrop\n").unwrap();
    let report = diagnose_collaboration(&f.runtime());
    let issue = report
        .issues
        .iter()
        .find(|issue| issue.code == "ND-INTEGRATION-002")
        .unwrap_or_else(|| panic!("{report:?}"));
    assert_eq!(
        issue.explanation,
        format!(
            "{} names /elsewhere/namedrop, and an installed hook wrapper writes elsewhere, so Namedrop in a {place} would read a directory its hooks never write.",
            record.display()
        ),
        "{endpoint}"
    );
    assert_eq!(issue.repair.operation.as_deref(), Some("activate"));
    fs::remove_file(&record).unwrap();
    assert!(
        !codes(&diagnose_collaboration(&f.runtime())).contains(&"ND-INTEGRATION-002".to_owned()),
        "no record, as before an install that writes one, is not reported"
    );
}

const REX: &str = "rex:/tmp/nd-health-rex.sock";
const UNBOUND: &str = "block:0a1b2c3d-0000-4000-8000-000000000001";
const BOUND: &str = "block:0a1b2c3d-0000-4000-8000-000000000002";
const RESTARTED: &str = "block:0a1b2c3d-0000-4000-8000-000000000003";
const SHELL: &str = "block:0a1b2c3d-0000-4000-8000-000000000004";

fn issues_named<'a>(report: &'a HealthReport, code: &str) -> Vec<&'a HealthIssue> {
    report
        .issues
        .iter()
        .filter(|issue| issue.code == code)
        .collect()
}

/// A hook's refused bind is a file the hook leaves, because the hook itself
/// stays silent. Doctor names it for an agent's block that has no session and
/// still runs the foreground the hook was refused under: a bound block keeps
/// its binding through a nested agent's refused hook, and a refusal under an
/// earlier program, or in a block back at its shell, is no longer news.
#[test]
fn doctor_names_a_refused_bind_only_for_an_unbound_rex_blocks_foreground() {
    let f = Fixture::at(REX);
    f.register();
    f.host.open_pane("workspace-1", |space| {
        space
            .pane(UNBOUND)
            .pi()
            .idle()
            .unreported("4242@1")
            .pane(BOUND)
            .pi()
            .session("session-bound")
            .idle()
            .pane(RESTARTED)
            .pi()
            .idle()
            .unreported("5000@2")
            .pane(SHELL)
    });
    let refusals = f.root.join("rex/refusals");
    fs::create_dir_all(&refusals).unwrap();
    for block in [UNBOUND, BOUND, RESTARTED, SHELL] {
        fs::write(
            refusals.join(format!("{}.json", block.strip_prefix("block:").unwrap())),
            json!({"block": block, "endpoint": REX, "condition": "not_in_group",
                   "session": "nested-session", "foreground": "4242@1", "at_ms": 100})
            .to_string(),
        )
        .unwrap();
    }
    let report = diagnose_collaboration(&f.runtime());
    let refused = issues_named(&report, "ND-SESSION-004");
    let without_identity = issues_named(&report, "ND-SESSION-002");
    assert_eq!(refused.len(), 1, "{report:?}");
    assert_eq!(refused[0].diagnostic["pane_id"], UNBOUND);
    assert_eq!(refused[0].diagnostic["condition"], "not_in_group");
    assert!(
        refused[0].explanation.contains("nested-session")
            && refused[0].explanation.contains("foreground process group"),
        "{:?}",
        refused[0]
    );
    assert!(
        without_identity
            .iter()
            .all(|issue| issue.diagnostic["pane_id"] != UNBOUND),
        "the refusal says why the block has no session: {report:?}"
    );
    assert!(
        without_identity
            .iter()
            .any(|issue| issue.diagnostic["pane_id"] == RESTARTED),
        "a restarted agent's block is named as any unbound one: {report:?}"
    );
}

/// A wrapper an older Namedrop installed sets no `NAMEDROP_HOOK_RUNTIME`, so
/// its hooks never bind in a Rex pane.
#[test]
fn doctor_names_a_wrapper_without_its_runtime() {
    let f = Fixture::at(REX);
    f.register();
    assert_eq!(
        issues_named(&diagnose_collaboration(&f.runtime()), "ND-INTEGRATION-003"),
        [] as [&namedrop::HealthIssue; 0]
    );
    let wrapper = package_directory(&f.home, AgentRuntime::Pi, AgentConfigDirectories::default())
        .join("scripts/session-start");
    let current = fs::read_to_string(&wrapper).unwrap();
    assert!(
        current.contains("$(NAMEDROP_HOOK_RUNTIME=pi '"),
        "{current}"
    );
    fs::write(&wrapper, current.replace("NAMEDROP_HOOK_RUNTIME=pi ", "")).unwrap();
    let report = diagnose_collaboration(&f.runtime());
    let issues = issues_named(&report, "ND-INTEGRATION-003");
    assert_eq!(issues.len(), 1, "{report:?}");
    assert!(
        issues[0].explanation.contains(wrapper.to_str().unwrap()),
        "{:?}",
        issues[0]
    );
    assert_eq!(issues[0].repair.operation.as_deref(), Some("activate"));
}

#[test]
fn doctor_uses_current_package_evidence_without_rewriting_stale_attention() {
    let f = Fixture::new();
    f.register();
    let ns = StateNamespace::for_space("socket-a", "workspace-1");
    StateStore::open(&f.root)
        .unwrap()
        .transaction(|tx| {
            tx.open_attention_item(
                &ns,
                &AttentionItemDraft {
                    id: AttentionItemId::new("old-install-error"),
                    source_kind: AttentionSourceKind::IntegrationRegistration,
                    source_id: "integration-package-pi".into(),
                    summary: "Old failed installation".into(),
                },
                &MutationAttribution::new(ActorKind::Plugin, "test", 100),
            )
        })
        .unwrap();
    let database = fs::read(f.root.join("namedrop.sqlite3")).unwrap();
    let report = diagnose_collaboration(&f.runtime());
    assert_eq!(
        report.status,
        HealthStatus::Healthy,
        "current files should supersede stale saved installation errors"
    );
    assert_eq!(fs::read(f.root.join("namedrop.sqlite3")).unwrap(), database);
}

#[test]
fn doctor_names_failed_context_sharing_and_how_to_retry() {
    let f = Fixture::new();
    f.register();
    StateStore::open(&f.root)
        .unwrap()
        .transaction(|tx| {
            tx.open_attention_item(
                &StateNamespace::for_space("socket-a", "workspace-1"),
                &AttentionItemDraft {
                    id: AttentionItemId::new("failed-context"),
                    source_kind: AttentionSourceKind::ContextGrant,
                    source_id: "grant-1".into(),
                    summary: "Context Grant activation failed: snapshot exceeds 65536 bytes".into(),
                },
                &MutationAttribution::new(ActorKind::Plugin, "test", 100),
            )
        })
        .unwrap();
    let report = diagnose_collaboration(&f.runtime());
    let issue = report
        .issues
        .iter()
        .find(|issue| issue.code == "ND-CONTEXT-001")
        .unwrap();
    assert_eq!(issue.summary, "Shared context failed.");
    assert!(issue.explanation.contains("65536 bytes"));
    assert_eq!(
        issue.repair.prompt,
        "Ask the sender to fix the problem and share the context again."
    );
}

#[test]
fn doctor_shows_a_generic_context_failure_once_with_a_manual_next_step() {
    let f = Fixture::new();
    f.register();
    StateStore::open(&f.root)
        .unwrap()
        .transaction(|tx| {
            tx.open_attention_item(
                &StateNamespace::for_space("socket-a", "workspace-1"),
                &AttentionItemDraft {
                    id: AttentionItemId::new("generic-context-failure"),
                    source_kind: AttentionSourceKind::ContextGrant,
                    source_id: "grant-generic".into(),
                    summary: "Shared context failed.".into(),
                },
                &MutationAttribution::new(ActorKind::Plugin, "test", 100),
            )
        })
        .unwrap();
    let report = diagnose_collaboration(&f.runtime());
    let text = render_health_report_to_text(&report);
    assert_eq!(text.matches("Shared context failed.").count(), 1, "{text}");
    assert!(text.contains("Ask the sender to fix the problem and share the context again."));
    let issue = report
        .issues
        .iter()
        .find(|issue| issue.code == "ND-CONTEXT-001")
        .unwrap();
    assert!(issue.repair.operation.is_none());
    assert!(!issue.repair.prompt.ends_with('?'));
}

#[test]
fn doctor_shows_the_production_context_failure_cause_once_and_redacts_secrets() {
    let f = Fixture::new();
    f.register();
    let secret = "sk-abcdefghijklmnopqrstuvwxyz0123456789";
    StateStore::open(&f.root)
        .unwrap()
        .transaction(|tx| {
            tx.open_attention_item(
                &StateNamespace::for_space("socket-a", "workspace-1"),
                &AttentionItemDraft {
                    id: AttentionItemId::new("production-context-failure"),
                    source_kind: AttentionSourceKind::ContextGrant,
                    source_id: "grant-production".into(),
                    summary: format!(
                        "Shared context failed: snapshot exceeds 65536 bytes for {secret}"
                    ),
                },
                &MutationAttribution::new(ActorKind::Plugin, "test", 100),
            )
        })
        .unwrap();
    let report = diagnose_collaboration(&f.runtime());
    let issue = report
        .issues
        .iter()
        .find(|issue| issue.code == "ND-CONTEXT-001")
        .unwrap();
    assert_eq!(issue.summary, "Shared context failed.");
    assert_eq!(
        issue.explanation,
        "snapshot exceeds 65536 bytes for [REDACTED TOKEN]"
    );
    assert_eq!(
        issue.repair.prompt,
        "Ask the sender to fix the problem and share the context again."
    );
    assert!(issue.repair.operation.is_none());
    let text = render_health_report_to_text(&report);
    assert_eq!(text.matches("Shared context failed").count(), 1, "{text}");
    assert!(!text.contains(secret), "{text}");
    assert!(text.contains(&issue.explanation), "{text}");
    assert!(text.contains(&issue.repair.prompt), "{text}");
}

#[test]
fn doctor_keeps_individual_attention_causes_and_operation_inputs() {
    let f = Fixture::new();
    f.register();
    let ns = StateNamespace::for_space("socket-a", "workspace-1");
    StateStore::open(&f.root)
        .unwrap()
        .transaction(|tx| {
            for id in ["thread-a", "thread-b"] {
                tx.open_attention_item(
                    &ns,
                    &AttentionItemDraft {
                        id: AttentionItemId::new(format!("attention-{id}")),
                        source_kind: AttentionSourceKind::AutomaticReplyLimit,
                        source_id: id.into(),
                        summary: format!("{id} reached its reply limit"),
                    },
                    &MutationAttribution::new(ActorKind::Plugin, "test", 100),
                )?;
            }
            Ok(())
        })
        .unwrap();
    let report = diagnose_collaboration(&f.runtime());
    let issues = report
        .issues
        .iter()
        .filter(|issue| issue.code == "ND-THREAD-001")
        .collect::<Vec<_>>();
    assert_eq!(
        issues.len(),
        2,
        "different threads need different decisions"
    );
    for id in ["thread-a", "thread-b"] {
        let issue = issues
            .iter()
            .find(|issue| issue.explanation.contains(id))
            .unwrap();
        let value = serde_json::to_value(issue).unwrap();
        assert_eq!(value["diagnostic"]["source_id"], id);
        assert_eq!(value["repair"]["operation"], "thread.continue");
        assert_eq!(value["repair"]["input"]["thread_id"], id);
        assert!(
            value["repair"]["command"]
                .as_array()
                .unwrap()
                .iter()
                .any(|arg| arg == "--plugin-state")
        );
    }
}

#[test]
fn doctor_keeps_secret_shaped_targets_and_repair_commands_exact() {
    let f = Fixture::new();
    f.register();
    let secret = "sk-abcdefghijklmnopqrstuvwxyz0123456789";
    StateStore::open(&f.root)
        .unwrap()
        .transaction(|tx| {
            tx.open_attention_item(
                &StateNamespace::for_space("socket-a", "workspace-1"),
                &AttentionItemDraft {
                    id: AttentionItemId::new("redact-id"),
                    source_kind: AttentionSourceKind::AutomaticReplyLimit,
                    source_id: secret.into(),
                    summary: format!("Failed request {secret}"),
                },
                &MutationAttribution::new(ActorKind::Plugin, "test", 100),
            )
        })
        .unwrap();
    let report = diagnose_collaboration(&f.runtime());
    let issue = report
        .issues
        .iter()
        .find(|issue| issue.code == "ND-THREAD-001")
        .unwrap();
    assert_eq!(issue.diagnostic["source_id"], secret);
    assert_eq!(issue.repair.operation.as_deref(), Some("thread.continue"));
    assert_eq!(issue.repair.input, Some(json!({"thread_id":secret})));
    let command = issue.repair.command.as_ref().unwrap();
    assert!(command.windows(2).any(|args| {
        args[0] == "--input-json"
            && serde_json::from_str::<serde_json::Value>(&args[1]).unwrap()
                == json!({"thread_id":secret})
    }));
    assert!(!issue.explanation.contains(secret));
    let rendered = render_health_report_to_text(&report);
    assert!(rendered.contains(&format!("source_id={secret}")));
    assert!(rendered.contains("Command:"));
}

#[test]
fn human_doctor_shows_exact_targets_quoted_commands_and_hook_setup_steps() {
    let f = Fixture::new();
    f.register();
    let target = "thread with 'quotes' and $(printf unsafe)";
    StateStore::open(&f.root)
        .unwrap()
        .transaction(|tx| {
            tx.open_attention_item(
                &StateNamespace::for_space("socket-a", "workspace-1"),
                &AttentionItemDraft {
                    id: AttentionItemId::new("human-visible-attention"),
                    source_kind: AttentionSourceKind::AutomaticReplyLimit,
                    source_id: target.into(),
                    summary: "Automatic replies reached their human checkpoint".into(),
                },
                &MutationAttribution::new(ActorKind::Plugin, "test", 100),
            )
        })
        .unwrap();
    let mut report = diagnose_collaboration(&f.runtime());
    let issue = report
        .issues
        .iter()
        .find(|issue| issue.code == "ND-THREAD-001")
        .unwrap();
    let expected_argv = issue.repair.command.clone().unwrap();
    let rendered = render_health_report_to_text(&report);
    assert!(rendered.contains("human-visible-attention"), "{rendered}");
    assert!(rendered.contains(target), "{rendered}");
    let command = rendered
        .lines()
        .find_map(|line| line.strip_prefix("Command: "))
        .expect("interactive doctor must expose its safe recovery command");
    // Parse the offered command through the actual shell without invoking it.
    let output = crate::binary::command("/bin/sh")
        .args(["-c", &format!("set -- {command}; printf '%s\\n' \"$@\"")])
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .collect::<Vec<_>>(),
        expected_argv
    );
    let mut hook = report.issues[0].clone();
    hook.code = "ND-HOOK-001".into();
    hook.repair.command = None;
    hook.diagnostic = json!({"steps":["codex plugin add namedrop@namedrop --json","start a new Codex session and approve Namedrop in /hooks"]});
    report.issues = vec![hook];
    let rendered = render_health_report_to_text(&report);
    assert!(rendered.contains("codex plugin add namedrop@namedrop --json"));
    assert!(rendered.contains("approve Namedrop in /hooks"));
}

#[test]
fn doctor_unavailable_preserves_the_underlying_cause() {
    // Every read fails as a Herdr that refused the connection.
    let broken = StrictSpace::new(
        FakeMux::world().endpoint("socket-a").build(),
        &[],
        Takes::nothing(),
    );
    broken.on_read(|_, _| {
        Err(MuxError::Unavailable("socket /tmp/missing-herdr.sock refused the connection\nAPI_TOKEN=secret-should-not-leak".into()))
    });
    let f = Fixture::new();
    let runtime = LifecycleRuntime {
        mux: &*broken,
        state_directory: &f.root,
        home_directory: Some(&f.home),
        agent_config: namedrop::AgentConfigDirectories::default(),
        cwd: Path::new("/repo"),
        workspace_id: None,
        current_pane_id: Some("pane-1"),
        session_socket_id: "socket-a",
        clock: &Time,
        ids: &f.ids,
    };
    let report = diagnose_collaboration(&runtime);
    assert_eq!(report.status, HealthStatus::Unavailable);
    assert!(
        report.issues[0]
            .explanation
            .contains("/tmp/missing-herdr.sock")
    );
    assert!(
        !serde_json::to_string(&report)
            .unwrap()
            .contains("secret-should-not-leak")
    );
    assert!(!f.root.join("namedrop.sqlite3").exists());
}

#[test]
fn name_and_activate_preserve_live_dispatch_leases_but_explicit_reconcile_recovers_them() {
    for operation in ["name", "activate"] {
        let f = Fixture::new();
        f.register();
        let ns = StateNamespace::for_space("socket-a", "workspace-1");
        let attr = MutationAttribution::new(ActorKind::Human, "test", 100);
        StateStore::open(&f.root)
            .unwrap()
            .transaction(|tx| {
                tx.create_pane_address(
                    &ns,
                    &PaneAddressDraft {
                        id: PaneAddressId::new("sender"),
                        role_id: PaneRoleId::new("sender-role"),
                        role_name: "Sender".into(),
                        role_description: "Test sender".into(),
                        alias: "sender".into(),
                    },
                    &attr,
                )?;
                tx.create_thread(&ns, &ThreadId::new("thread-lease"), "Live lease", &attr)?;
                tx.append_message(
                    &ns,
                    &MessageDraft {
                        thread_id: ThreadId::new("thread-lease"),
                        message_id: MessageId::new("message-lease"),
                        in_reply_to: None,
                        author_address_id: PaneAddressId::new("sender"),
                        author_kind: ActorKind::Human,
                        author_alias_snapshot: "sender".into(),
                        author_agent_session_snapshot: None,
                        request_id: "request-lease".into(),
                        authored_source: "@reviewer inspect this".into(),
                        body: "inspect this".into(),
                        grammar_version: "mention/v1".into(),
                        recipients: vec![MessageRecipientDraft {
                            address_id: PaneAddressId::new("reviewer"),
                            alias_snapshot: "reviewer".into(),
                            agent_session_snapshot: Some(AgentSessionId::new("session-old")),
                            delivery_id: DeliveryId::new("delivery-lease"),
                        }],
                        context_references: vec![],
                    },
                    &attr,
                )?;
                tx.lease_mailbox_head(
                    &ns,
                    &PaneAddressId::new("reviewer"),
                    &LeaseDraft {
                        attempt_id: DeliveryAttemptId::new("attempt-live"),
                        binding_id: PaneBindingId::new("binding-1"),
                        agent_session_id: AgentSessionId::new("session-old"),
                        retry_of_attempt_id: None,
                        owner: "live-worker".into(),
                        acquired_at_ms: 100,
                        expires_at_ms: 100_000,
                    },
                    &attr,
                )?;
                Ok(())
            })
            .unwrap();
        let input = if operation == "name" {
            json!({"alias":"reviewer"})
        } else {
            json!({"confirmed":true})
        };
        execute_lifecycle_operation(operation, input, &f.runtime()).unwrap();
        let connection = rusqlite::Connection::open(f.root.join("namedrop.sqlite3")).unwrap();
        let state: String = connection
            .query_row(
                "SELECT state FROM delivery_attempt_state WHERE attempt_id='attempt-live'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            state, "dispatching",
            "{operation} must not apply restart recovery to a live worker's lease"
        );
        execute_lifecycle_operation("reconcile", json!({}), &f.runtime()).unwrap();
        let state: String = connection
            .query_row(
                "SELECT state FROM delivery_attempt_state WHERE attempt_id='attempt-live'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            state, "held",
            "explicit startup reconciliation retains conservative crash recovery"
        );
    }
}

#[test]
fn hc_doctor_sends_oversized_idle_guidance_without_a_saved_request() {
    let f = Fixture::at("hc:test");
    f.register();
    StateStore::open(&f.root)
        .unwrap()
        .transaction(|tx| {
            tx.open_attention_item(
                &StateNamespace::for_space("hc:test", "workspace-1"),
                &AttentionItemDraft {
                    id: AttentionItemId::new("large-doctor-report"),
                    source_kind: AttentionSourceKind::AutomaticReplyLimit,
                    source_id: "test-source".into(),
                    summary: "large diagnostic ".repeat(1000),
                },
                &MutationAttribution::new(ActorKind::Plugin, "test", 100),
            )
        })
        .unwrap();
    let runtime = LifecycleRuntime {
        workspace_id: Some("workspace-1"),
        ..f.runtime()
    };
    request_doctor_assistance(&runtime, "session-old").unwrap();
    let prompts = f.host.prompts.borrow();
    assert_eq!(prompts.len(), 1);
    assert!(prompts[0].1.len() > 10_000);
    assert!(!fs::read_dir(&f.root).unwrap().any(|entry| {
        entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with("hc-doctor-")
    }));
}

#[test]
fn doctor_assistance_prompts_only_the_bound_live_session_and_never_claims_delivery() {
    let f = Fixture::new();
    f.register();
    let runtime = LifecycleRuntime {
        workspace_id: Some("workspace-1"),
        ..f.runtime()
    };
    assert!(
        request_doctor_assistance(&f.runtime(), "session-old").is_err(),
        "the popup's invoking space is required"
    );
    let unidentified = request_doctor_assistance(&runtime, "").unwrap_err();
    assert!(
        unidentified.starts_with("Submit the first prompt in this Rex pane"),
        "the first turn, not a reinstall, is the first remedy: {unidentified}"
    );
    assert!(
        unidentified.contains("still missing after a turn"),
        "reinstalling stays the later remedy: {unidentified}"
    );
    assert!(
        f.host.prompts.borrow().is_empty(),
        "a pane without a captured identity must not be prompted"
    );

    let quiet = request_doctor_assistance(&runtime, "session-old").unwrap_err();
    assert!(quiet.contains("No issues remain"), "{quiet}");
    assert!(
        f.host.prompts.borrow().is_empty(),
        "a healthy space must not prompt the agent"
    );

    execute_control_operation("worktree.pause", json!({}), &runtime).unwrap();
    request_doctor_assistance(&runtime, "session-old").unwrap();
    let (pane_id, prompt) = f.host.prompts.borrow().last().cloned().unwrap();
    assert_eq!(f.host.prompts.borrow().len(), 1);
    assert_eq!(pane_id, "pane-1", "only the invoking pane may be prompted");
    assert!(prompt.contains("session-old"), "{prompt}");
    assert!(prompt.contains("ND-SPACE-001"), "{prompt}");
    assert!(prompt.contains("Never cancel a held delivery"), "{prompt}");
    assert!(
        prompt.contains("BEGIN UNTRUSTED DIAGNOSTIC DATA"),
        "issue text reaches the agent marked as data, not instructions: {prompt}"
    );

    *f.host.prompt_error.borrow_mut() = Some("herdr refused".into());
    let failure = request_doctor_assistance(&runtime, "session-old").unwrap_err();
    assert!(failure.starts_with("Unconfirmed"), "{failure}");
    assert_eq!(f.host.prompts.borrow().len(), 2);
}

#[test]
fn doctor_assistance_explains_unsafe_lock_permissions_without_internal_terms() {
    use std::os::unix::fs::PermissionsExt;

    let f = Fixture::new();
    f.register();
    let runtime = LifecycleRuntime {
        workspace_id: Some("workspace-1"),
        ..f.runtime()
    };
    execute_control_operation("worktree.pause", json!({}), &runtime).unwrap();
    let directory = f.root.join("pane-effects");
    fs::create_dir_all(&directory).unwrap();
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o777)).unwrap();

    for (pane_id, target) in [("pane-1", "@reviewer"), ("unnamed-pane", "unnamed-pane")] {
        let runtime = LifecycleRuntime {
            current_pane_id: Some(pane_id),
            workspace_id: Some("workspace-1"),
            ..f.runtime()
        };
        let error = request_doctor_assistance(&runtime, "session-old").unwrap_err();
        assert_eq!(
            error,
            format!("Namedrop's pane lock for {target} is not private to you")
        );
        assert!(!error.contains("pane effects"), "{error}");
    }
    assert!(f.host.prompts.borrow().is_empty());
}

/// A Doctor popup can sit open while its pane starts a different Agent Session
/// in the same terminal. Every read taken when the human presses the key sees
/// only the replacement, so the session captured at launch is what makes them
/// distinguishable.
#[test]
fn doctor_assistance_refuses_a_session_that_replaced_the_one_doctor_opened_for() {
    let f = Fixture::new();
    f.register();
    let runtime = LifecycleRuntime {
        workspace_id: Some("workspace-1"),
        ..f.runtime()
    };
    let opened_for = "session-old".to_owned();
    execute_control_operation("worktree.pause", json!({}), &runtime).unwrap();

    // The popup stays open; the pane restarts under a new Agent Session.
    *f.host.session.borrow_mut() = "session-new".into();

    let refused = request_doctor_assistance(&runtime, &opened_for).unwrap_err();
    assert!(refused.contains("changed session"), "{refused}");
    assert!(
        f.host.prompts.borrow().is_empty(),
        "the replacement session must not be prompted"
    );
    request_doctor_assistance(&runtime, "session-new")
        .expect("a popup opened for the live session still sends");
}

#[test]
fn doctor_after_reconciliation_clears_only_completed_settled_report_attention() {
    for outcome in ["completed", "blocked", "cancelled"] {
        let f = Fixture::new();
        f.register();
        let coordination = execute_handoff_operation(
            "handoff.begin",
            json!({"request_id":"doctor-report", "deliverable":"Synthetic reviewed result"}),
            &f.runtime(),
        )
        .unwrap()["coordination_id"]
            .clone();
        let mut input = json!({"request_id":"doctor-resolution", "coordination_id":coordination,
            "outcome":outcome,"report":"Synthetic saved report", "reconciled_assignments":[]});
        if outcome != "completed" {
            input["reason"] = json!("Synthetic approval remains outstanding");
        }
        let resolved = execute_handoff_operation("handoff.resolve", input, &f.runtime()).unwrap();
        let db = rusqlite::Connection::open(f.root.join("namedrop.sqlite3")).unwrap();
        let attempt: String = db
            .query_row(
                "SELECT a.attempt_id FROM delivery_attempts a JOIN mailbox_deliveries d
             USING(session_socket_id,worktree_id,delivery_id,address_id)
             WHERE d.message_id=?1 ORDER BY a.rowid DESC LIMIT 1",
                [resolved["report_message_id"].as_str().unwrap()],
                |r| r.get(0),
            )
            .unwrap();
        drop(db);
        execute_integration_operation("complete", json!({"attempt_id":attempt}), &f.runtime())
            .unwrap();
        // Simulate an old version's persisted generic warning after transport settled.
        StateStore::open(&f.root)
            .unwrap()
            .transaction(|tx| {
                tx.open_attention_item(
                    &StateNamespace::for_space("socket-a", "workspace-1"),
                    &AttentionItemDraft {
                        id: AttentionItemId::new(format!(
                            "coordination-attention:{}",
                            coordination.as_str().unwrap()
                        )),
                        source_kind: AttentionSourceKind::Coordination,
                        source_id: coordination.as_str().unwrap().to_owned(),
                        summary: "Coordination report is saved. Presentation is unknown.".into(),
                    },
                    &MutationAttribution::new(ActorKind::Plugin, "old-version", 100),
                )
                .map(|_| ())
            })
            .unwrap();
        let before = fs::read(f.root.join("namedrop.sqlite3")).unwrap();
        assert!(
            diagnose_collaboration(&f.runtime())
                .issues
                .iter()
                .any(|i| i.code == "ND-COORDINATION-001")
        );
        assert_eq!(
            before,
            fs::read(f.root.join("namedrop.sqlite3")).unwrap(),
            "Doctor remains read-only"
        );
        drain_mailboxes(&f.runtime()).unwrap();
        let after_reconcile = fs::read(f.root.join("namedrop.sqlite3")).unwrap();
        let report = diagnose_collaboration(&f.runtime());
        let issues: Vec<_> = report
            .issues
            .iter()
            .filter(|i| i.code == "ND-COORDINATION-001")
            .collect();
        if outcome == "completed" {
            assert!(
                issues.is_empty(),
                "completed settled report must not need attention: {issues:?}"
            );
        } else {
            assert_eq!(issues.len(), 1);
            assert!(
                issues[0]
                    .explanation
                    .contains("Synthetic approval remains outstanding")
            );
            assert!(issues[0].explanation.contains(outcome));
        }
        assert_eq!(
            after_reconcile,
            fs::read(f.root.join("namedrop.sqlite3")).unwrap()
        );
        let saved = execute_handoff_operation(
            "handoff.results",
            json!({"coordination_id":coordination}),
            &f.runtime(),
        )
        .unwrap();
        assert_eq!(saved["presentation"], "unknown");
        assert_eq!(saved["report"], "Synthetic saved report");
        assert_eq!(saved["outcome"], outcome);
        assert_eq!(saved["report_delivery_state"], "settled");
    }
}
