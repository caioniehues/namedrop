mod agent_status;
pub mod agy_hook;
pub mod cli;
pub use agent_status::collect_agent_status;
mod context;
mod controls;
mod coordination;
pub mod daemon;
mod delivery;
mod domain;
#[doc(hidden)]
pub mod final_reply;
mod groups;
mod handoff;
mod health;
mod hook;
mod install;
mod integration;
pub mod ipc;
mod lifecycle;
pub mod locator;
pub mod mcp;
mod message;
#[doc(hidden)]
pub mod mux;
mod pane_effects;
mod persona;
mod pointer;
mod ports;
#[doc(hidden)]
pub mod reminder;
pub mod rex_bridge;
pub mod rex_ui;
mod runtime;
pub mod settings;
mod shown_roster;
mod spaces;
pub mod status_queue;
mod store;
mod terminal;
mod transcript_usage;
mod turn_phase;
pub mod ui_action;

pub use context::{execute_context_operation, execute_human_context_operation};
pub use controls::execute_control_operation;
pub use delivery::{
    DraftHold, DrainError, DrainReport, GraceDeadline, drain_mailboxes, drain_receipt,
    drain_reports, drain_space_mailboxes, mail_waits_for_session, recheck_drafts, spaces_to_wake,
};
pub(crate) use delivery::{publish_status_metadata, reconcile_delivery_state};
pub use domain::*;
pub use groups::execute_group_operation;
pub use handoff::execute_handoff_operation;
pub use health::{
    BindingDiagnostic, HealthIssue, HealthRepair, HealthRepairKind, HealthReport, HealthSeverity,
    HealthStatus, HeldDeliveryDiagnostic, diagnose_collaboration, render_health_report_to_text,
    request_doctor_assistance,
};
pub use hook::{MESSAGE_SENT, execute_session_start_hook, execute_user_prompt_submit_hook};
pub use install::{
    AgentConfigDirectories, InheritedDirectories, install_integration_package, package_directory,
};
pub(crate) use install::{
    IntegrationPackageInstallation, disclosed_user_package_targets,
    integration_package_attention_source, refresh_user_integration_packages,
    user_hook_activation_guidance,
};
pub use integration::collaboration_executable;
pub(crate) use integration::tool_environment;
pub use integration::{
    AgentRuntime, AttachedContext, CONTEXT_DELIVERY_OPERATIONS, CatalogExample, CatalogOperation,
    ContextRequest, DELIVERY_PERMITTED_OPERATIONS, DeliveryAddress, DeliveryControl,
    DeliveryControlDraft, DeliveryEnvelope, INTEGRATION_PROTOCOL_VERSION, InputTransport,
    IntegrationChallenge, IntegrationPackage, IntegrationRegistration, IntegrationToolInvocation,
    OperationCatalog, REPLY_BODY_PLACEHOLDER, ResultSetCompletion, ResultSetOutcome,
    ResultSetStatus, complete_capability_profile, describe_operations, describe_operations_for,
    execute_integration_operation, integration_package, issue_registration_challenge,
    operation_catalog, trusted_delivery_instruction,
};
pub use lifecycle::{
    DiscoveredPane, DiscoveredWorktree, EventError, LifecycleRuntime, activate_from_naming_screen,
    discover_worktree, discover_worktree_for_workspace, execute_lifecycle_operation,
    handle_mux_event, locate_agent_session_pane, open_popup, pane_workspace,
    reconcile_discovered_panes,
};
pub use message::{
    BodyMention, ParsedMessage, RecipientOutlook, RecipientRun, carries_leading_mentions,
    execute_message_operation, expand_attempt_reply, parse_mentions, parse_prompt_mentions,
    recipient_outlooks, validate_message_input,
};
pub use output::{
    agent_result_view, render_command_result_to_text, render_command_result_to_text_within,
};
pub use ports::{Clock, IdGenerator};
pub use reminder::execute_reminder_operation;
pub use runtime::{ProcessIds, SystemClock};
pub use settings::{AGENT_SESSION_MARKERS, Settings, runs_in_agent_session};
pub use shown_roster::forget_shown_roster;
pub use spaces::{SpaceScope, WorkspaceLabel};
pub use store::{
    StateStore, StateTransaction, StoreError, StoreErrorKind, WorktreePurgeResult,
    WorktreePurgeSummary,
};
pub use terminal::{default_pane_type, detect_pane_type, execute_terminal, verify_inherited_pane};

mod output;

use serde::Serialize;

pub(crate) const INTEGRATION_PACKAGE_ATTENTION_SOURCE_PREFIX: &str = "integration-package-";

#[derive(Debug, PartialEq, Serialize)]
pub struct CommandResult {
    protocol_version: &'static str,
    status: &'static str,
    operation: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    data: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<CommandError>,
}

#[derive(Debug, PartialEq, Serialize)]
struct CommandError {
    code: &'static str,
    message: String,
}

impl CommandResult {
    pub fn invalid_request(message: impl Into<String>) -> Self {
        Self {
            protocol_version: INTEGRATION_PROTOCOL_VERSION,
            status: "rejected",
            operation: None,
            data: None,
            error: Some(CommandError {
                code: "invalid_request",
                message: message.into(),
            }),
        }
    }

    pub fn rejected(
        operation: &'static str,
        code: &'static str,
        message: impl Into<String>,
    ) -> Self {
        Self {
            protocol_version: INTEGRATION_PROTOCOL_VERSION,
            status: "rejected",
            operation: Some(operation),
            data: None,
            error: Some(CommandError {
                code,
                message: message.into(),
            }),
        }
    }

    #[must_use]
    pub fn success(operation: &'static str, data: serde_json::Value) -> Self {
        Self {
            protocol_version: INTEGRATION_PROTOCOL_VERSION,
            status: "ok",
            operation: Some(operation),
            data: Some(data),
            error: None,
        }
    }
}

#[must_use]
pub fn is_lifecycle_operation(operation: &str) -> bool {
    matches!(
        operation,
        "name"
            | "activate"
            | "deactivate"
            | "purge"
            | "address.create"
            | "address.list"
            | "address.bind"
            | "address.unbind"
            | "address.rename"
            | "address.remove"
            | "address.retire"
            | "address.release-alias"
            | "address.persona"
            | "reconcile"
            | "event.pane-lifecycle"
            | "event.agent-status-changed"
    )
}

#[must_use]
pub fn is_message_operation(operation: &str) -> bool {
    matches!(operation, "send" | "reply")
}

#[must_use]
pub fn is_integration_operation(operation: &str) -> bool {
    matches!(
        operation,
        "register" | "ack" | "complete" | final_reply::STOP_NO_REPLY | "delivery.inbox"
    )
}

#[must_use]
pub fn is_context_operation(operation: &str) -> bool {
    matches!(
        operation,
        "context.grant"
            | "context.revoke"
            | "snapshot.publish"
            | "context.inspect"
            | "context.read"
    )
}

#[must_use]
pub fn is_control_operation(operation: &str) -> bool {
    matches!(
        operation,
        "address.enable"
            | "address.disable"
            | "address.allow-remote"
            | "address.deny-remote"
            | "delivery.cancel-held"
            | "delivery.acknowledge"
            | "handoff.acknowledge"
            | "thread.pause"
            | "thread.resume"
            | "thread.stop"
            | "thread.continue"
            | "worktree.pause"
            | "worktree.resume"
    )
}

/// Tag JSON schema failures at the input boundary, before operational work.
pub(crate) fn input_schema_error(error: serde_json::Error) -> String {
    format!("invalid operation input: {error}")
}

#[doc(hidden)]
#[must_use]
pub fn lower_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use sha2::{Digest, Sha256};

    #[test]
    fn lower_hex_matches_the_sha256_digests_earlier_releases_persisted() {
        assert_eq!(
            super::lower_hex(&Sha256::digest(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}

#[cfg(test)]
#[path = "../tests/support/executable.rs"]
mod executable;
#[cfg(test)]
#[path = "../tests/support/scan.rs"]
mod scan;
#[cfg(test)]
#[path = "../tests/support/sync_cell.rs"]
mod sync_cell;
#[cfg(test)]
mod work_counters;

#[cfg(feature = "test-support")]
#[must_use]
pub fn test_process_opens(pid: u32, path: &std::path::Path) -> bool {
    mux::processes::opens(pid, path)
}

/// The `<pid>@<start>` incarnation that a Rex binding records for a live
/// local process, as the survey reads it.
#[cfg(feature = "test-support")]
#[must_use]
pub fn test_process_incarnation(pid: u32) -> Option<String> {
    use mux::processes::{LocalProcesses, LocalRead, ThisMachine};
    match ThisMachine.read(pid) {
        LocalRead::Alive(process) => Some(process.incarnation.0),
        _ => None,
    }
}

#[cfg(feature = "test-support")]
#[doc(hidden)]
pub use integration::registration_prompt as test_registration_prompt;
