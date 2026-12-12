use crate::lifecycle::PaneLabel;
use crate::mux::{AgentState, Badge, Effect, Gone, InputOutcome, MuxError, PaneId, Retry};
use crate::{
    ActorKind, Clock, DeliveryAttemptId, DeliveryState, DiscoveredPane, DispatchCandidate,
    IdGenerator, InflightDeliveryAttempt, IntegrationToolInvocation, LeaseDraft, LifecycleRuntime,
    MutationAttribution, StateNamespace, StateStore, StateTransaction, StoreError,
    collaboration_executable, discover_worktree, store::WakeReadiness, tool_environment,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

const LEASE_DURATION_MS: u64 = 30_000;
const ACKNOWLEDGEMENT_GRACE_MS: u64 = 30_000;
const QUEUED_HOLD_AFTER_MS: u64 = 24 * 60 * 60 * 1_000;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct DrainReport {
    pub terminal_waiting: Vec<crate::PaneAddressId>,
    pub terminal_running: Vec<DeliveryAttemptId>,
    #[serde(skip_deserializing)]
    pub delivery_notice: &'static str,
    pub submitted: Vec<DeliveryAttemptId>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pane_lock_deferred: Vec<crate::PaneAddressId>,
    pub requeued: Vec<DeliveryAttemptId>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub retry_without_event: bool,
    pub failed: Vec<DeliveryAttemptId>,
    pub settled: Vec<DeliveryAttemptId>,
    pub held: Vec<DeliveryAttemptId>,
    pub expired: Vec<crate::DeliveryId>,
    pub pending_grace: Vec<GraceDeadline>,
    /// The earliest time a coordination check-in held for a quiet worker
    /// becomes due. The drain runs again then.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check_in_due_ms: Option<u64>,
    /// Mailboxes whose next message waits on a draft the person hasn't sent in
    /// their agent's prompt box. The mailbox worker reads those boxes again
    /// until they empty, since Rex sends no event when a box changes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub draft_held: Vec<DraftHold>,
}

/// A mailbox held by the draft in its pane's prompt box.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct DraftHold {
    pub address_id: crate::PaneAddressId,
    pub pane_id: String,
    pub agent: crate::AgentRuntime,
    /// The agent session in the pane, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
}

/// An idle submitted or acknowledged attempt still inside the acknowledgement
/// grace, a settled one whose turn's Stop may still decide its answer, or one
/// whose address lost its pane less than `UNBOUND_GRACE_MS` ago. The drain
/// observes it again at `due_at_ms`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct GraceDeadline {
    pub attempt_id: DeliveryAttemptId,
    pub due_at_ms: u64,
}

impl Default for DrainReport {
    fn default() -> Self {
        Self {
            terminal_waiting: Vec::new(),
            terminal_running: Vec::new(),
            delivery_notice: "Best-effort after a Settled Observation; the router records receipt and one terminal disposition is required.",
            submitted: Vec::new(),
            pane_lock_deferred: Vec::new(),
            requeued: Vec::new(),
            retry_without_event: false,
            failed: Vec::new(),
            settled: Vec::new(),
            held: Vec::new(),
            expired: Vec::new(),
            pending_grace: Vec::new(),
            check_in_due_ms: None,
            draft_held: Vec::new(),
        }
    }
}

impl DrainReport {
    pub fn awaits_retry(&self) -> bool {
        !self.pane_lock_deferred.is_empty() || !self.requeued.is_empty() || self.awaits_terminal()
    }

    pub fn needs_mailbox_worker(&self) -> bool {
        !self.pane_lock_deferred.is_empty()
            || self.retry_without_event
            || self.awaits_terminal()
            || self.next_due_ms().is_some()
            || !self.draft_held.is_empty()
    }

    pub fn awaits_terminal(&self) -> bool {
        !self.terminal_waiting.is_empty() || !self.terminal_running.is_empty()
    }

    /// When the drain must run again with no other event: the end of an
    /// acknowledgement grace or of a held check-in.
    pub fn next_due_ms(&self) -> Option<u64> {
        self.pending_grace
            .iter()
            .map(|deadline| deadline.due_at_ms)
            .chain(self.check_in_due_ms)
            .min()
    }

    /// Whether a queued message may be dispatched now. A held check-in keeps
    /// its deadline so the drain comes back for it.
    fn dispatchable(&mut self, readiness: WakeReadiness) -> bool {
        if let WakeReadiness::QuietUntil(due) = readiness {
            self.check_in_due_ms = Some(self.check_in_due_ms.map_or(due, |at| at.min(due)));
        }
        readiness == WakeReadiness::Ready
    }
}

/// Read drain reports from a bare report or an operation receipt. A report with
/// no workspace key belongs to the current space; forwarded reports retain the
/// workspace key used to find their saved copy.
pub fn drain_reports(result: &Value) -> impl Iterator<Item = (Option<&str>, DrainReport)> {
    std::iter::once((None, result))
        .chain(result.get("delivery").map(|value| (None, value)))
        .chain(
            result
                .get("drains")
                .and_then(Value::as_object)
                .into_iter()
                .flat_map(|drains| {
                    drains
                        .iter()
                        .map(|(workspace, value)| (Some(workspace.as_str()), value))
                }),
        )
        .filter_map(|(workspace, value)| {
            serde_json::from_value(value.get("drain").unwrap_or(value).clone())
                .ok()
                .map(|report| (workspace, report))
        })
}

/// The spaces one mailbox wake should drain: this one first, then every other
/// space of the Rex server holding a queued forwarded copy, and every space
/// whose open coordination has an assignee here, so a worker going idle
/// reaches its lead's nudge. State that cannot be read still wakes this space.
pub fn spaces_to_wake(
    state_directory: &std::path::Path,
    session_socket_id: &str,
    here: &str,
) -> Vec<String> {
    let others = StateStore::open_read_only(state_directory)
        .ok()
        .flatten()
        .and_then(|mut store| {
            store
                .transaction(|transaction| {
                    let mut spaces = transaction.spaces_awaiting_dispatch(session_socket_id)?;
                    spaces.extend(transaction.reminder_spaces(session_socket_id)?);
                    spaces.extend(transaction.coordination_homes_seated_in(
                        session_socket_id,
                        &crate::SpaceId::new(here),
                    )?);
                    Ok(spaces)
                })
                .ok()
        })
        .unwrap_or_default();
    let mut spaces = vec![here.to_owned()];
    for space in others {
        if !spaces.iter().any(|known| known == space.as_str()) {
            spaces.push(space.as_str().to_owned());
        }
    }
    spaces
}

/// Whether mail queued in `space` waits for the Agent Session `session`.
pub fn mail_waits_for_session(
    state: &std::path::Path,
    socket: &str,
    space: &str,
    session: &str,
) -> bool {
    let namespace = StateNamespace::for_space(socket, space);
    StateStore::open_read_only(state)
        .ok()
        .flatten()
        .and_then(|mut store| {
            store
                .transaction(|transaction| {
                    let queued = transaction.queued_mailbox_addresses(&namespace)?;
                    Ok(transaction
                        .list_pane_addresses(&namespace)?
                        .into_iter()
                        .any(|address| {
                            queued.contains(&address.id)
                                && address
                                    .agent_session_id
                                    .is_some_and(|id| id.as_str() == session)
                        }))
                })
                .ok()
        })
        .unwrap_or(false)
}

pub fn drain_receipt<M, C, I>(runtime: &LifecycleRuntime<'_, M, C, I>) -> Value
where
    M: crate::mux::Mux,
    C: Clock,
    I: IdGenerator,
{
    match drain_mailboxes(runtime) {
        Ok(report) => serde_json::to_value(report)
            .expect("DrainReport contains only JSON-serializable values"),
        Err(error) => json!({
            "delivery_notice": DrainReport::default().delivery_notice,
            "error": error,
        }),
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct DeliveryReconciliationReport {
    pub settled: Vec<DeliveryAttemptId>,
    pub held: Vec<DeliveryAttemptId>,
    pub pending_grace: Vec<GraceDeadline>,
}

pub(crate) fn reconcile_delivery_state(
    transaction: &mut StateTransaction<'_>,
    namespace: &StateNamespace,
    panes: &[DiscoveredPane],
    restart: bool,
    state_directory: &std::path::Path,
    attribution: &MutationAttribution,
) -> Result<DeliveryReconciliationReport, StoreError> {
    let mut report = DeliveryReconciliationReport::default();
    for attempt in transaction.inflight_delivery_attempts(namespace)? {
        let pane = panes.iter().find(|pane| pane.pane_id == attempt.pane_id);
        if let Some((terminal_id, started)) =
            transaction.terminal_execution(namespace, &attempt.attempt_id)?
        {
            if let Some((code, output)) =
                transaction.terminal_result(namespace, &attempt.attempt_id)?
            {
                transaction.finish_terminal_execution(
                    namespace,
                    &attempt.attempt_id,
                    code,
                    &output,
                    attribution,
                )?;
                report.settled.push(attempt.attempt_id);
                continue;
            }
            let same = attempt.binding_active
                && pane.is_some_and(|p| {
                    p.terminal_id == terminal_id
                        && p.agent.is_none()
                        && p.agent_session_id().is_none()
                });
            if !same
                || (started.is_none()
                    && attribution
                        .occurred_at_ms
                        .saturating_sub(attempt.created_at_ms)
                        >= ACKNOWLEDGEMENT_GRACE_MS)
            {
                transaction.transition_delivery_attempt(
                    namespace,
                    &attempt.attempt_id,
                    DeliveryState::Held,
                    attribution,
                )?;
                report.held.push(attempt.attempt_id);
            }
            // Shell status alone never means command completion. Only the
            // claimed runner can persist an exit status and settle this work.
            continue;
        }
        match observe_agent_attempt(&attempt, pane, restart, attribution.occurred_at_ms) {
            Observation::Hold => {
                transaction.transition_delivery_attempt(
                    namespace,
                    &attempt.attempt_id,
                    DeliveryState::Held,
                    attribution,
                )?;
                report.held.push(attempt.attempt_id);
            }
            Observation::Settle => {
                transaction.settle_observed_attempt(namespace, &attempt.attempt_id, attribution)?;
                report.settled.push(attempt.attempt_id);
            }
            Observation::PendingGrace { due_at_ms } => report.pending_grace.push(GraceDeadline {
                attempt_id: attempt.attempt_id,
                due_at_ms,
            }),
            Observation::Unchanged => {}
        }
    }
    for session in panes.iter().filter_map(|pane| pane.agent_session_id()) {
        for attempt in crate::final_reply::open_claims(state_directory, namespace, session) {
            if let Some(due_at_ms) =
                transaction.judge_awaiting_stop(namespace, &attempt, attribution)?
            {
                report.pending_grace.push(GraceDeadline {
                    attempt_id: attempt,
                    due_at_ms,
                });
            }
        }
    }
    for (attempt_id, due_at_ms) in transaction.judge_unbound_attempts(namespace, attribution)? {
        report.pending_grace.push(GraceDeadline {
            attempt_id,
            due_at_ms,
        });
    }
    Ok(report)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Observation {
    Hold,
    Settle,
    PendingGrace { due_at_ms: u64 },
    Unchanged,
}

fn observe_agent_attempt(
    attempt: &InflightDeliveryAttempt,
    pane: Option<&DiscoveredPane>,
    restart: bool,
    now_ms: u64,
) -> Observation {
    let same_session = attempt.binding_active
        && pane.and_then(|pane| pane.agent_session_id()) == Some(&attempt.agent_session_id);
    let session_is_settled = pane.is_some_and(DiscoveredPane::accepts_prompt);
    let grace_due_at_ms = attempt
        .created_at_ms
        .saturating_add(ACKNOWLEDGEMENT_GRACE_MS);
    let idle_past_grace = session_is_settled && now_ms >= grace_due_at_ms;
    let lease_expired = attempt
        .lease_expires_at_ms
        .is_none_or(|expires_at_ms| expires_at_ms <= now_ms);
    match attempt.state {
        _ if !same_session => Observation::Hold,
        DeliveryState::Dispatching if restart || lease_expired => Observation::Hold,
        DeliveryState::Submitted if restart || idle_past_grace => Observation::Hold,
        DeliveryState::Acknowledged if idle_past_grace => Observation::Settle,
        DeliveryState::Submitted | DeliveryState::Acknowledged if session_is_settled => {
            Observation::PendingGrace {
                due_at_ms: grace_due_at_ms,
            }
        }
        _ => Observation::Unchanged,
    }
}

pub(crate) fn publish_status_metadata<M, C, I>(
    runtime: &LifecycleRuntime<'_, M, C, I>,
    discovered: &crate::DiscoveredWorktree,
) -> Result<(), String>
where
    M: crate::mux::Mux,
{
    let namespace = discovered.namespace(runtime.session_socket_id);
    let mut store = StateStore::open(runtime.state_directory).map_err(|error| error.to_string())?;
    let (waiting, attention, bindings, addresses) = store
        .transaction(|transaction| {
            let (waiting, _) = transaction.delivery_health(&namespace)?;
            Ok((
                waiting,
                transaction
                    .attention_items_needing_the_person(&namespace)?
                    .len() as u64,
                transaction.active_pane_bindings(&namespace)?,
                transaction.list_pane_addresses(&namespace)?,
            ))
        })
        .map_err(|error| error.to_string())?;
    for binding in bindings {
        if let Some(pane) = discovered
            .panes
            .iter()
            .find(|pane| pane.pane_id == binding.pane_id)
        {
            if let Some(address) = addresses
                .iter()
                .find(|address| !address.retired && address.id == binding.address_id)
            {
                let label = PaneLabel::for_pane(pane);
                if label.replaces(&address.alias, pane.idle_state_label.as_deref()) {
                    crate::lifecycle::publish_pane_address_metadata(
                        runtime,
                        &binding.pane_id,
                        &address.alias,
                        label,
                    )?;
                }
            }
            runtime
                .mux
                .apply(&Effect::Badges {
                    pane: PaneId::new(&binding.pane_id),
                    badges: vec![Badge::Awaiting(waiting), Badge::Attention(attention)],
                })
                .map_err(|error| error.to_string())?;
        }
    }
    Ok(())
}

/// Why a drain failed, in the words of what failed.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DrainError {
    /// The multiplexer says the space is gone: a closed Rex session.
    /// Draining it again cannot help.
    SpaceGone(String),
    Failed(String),
}

impl From<String> for DrainError {
    fn from(text: String) -> Self {
        Self::Failed(text)
    }
}

impl From<MuxError> for DrainError {
    fn from(error: MuxError) -> Self {
        match error {
            MuxError::Gone(Gone::Space, text) => Self::SpaceGone(text),
            error => Self::Failed(error.to_string()),
        }
    }
}

impl From<DrainError> for String {
    fn from(error: DrainError) -> Self {
        let (DrainError::SpaceGone(text) | DrainError::Failed(text)) = error;
        text
    }
}

pub fn drain_mailboxes<M, C, I>(
    runtime: &LifecycleRuntime<'_, M, C, I>,
) -> Result<DrainReport, String>
where
    M: crate::mux::Mux,
    C: Clock,
    I: IdGenerator,
{
    drain_space_mailboxes(runtime).map_err(String::from)
}

/// `drain_mailboxes`, with an error that says when the space is gone.
pub fn drain_space_mailboxes<M, C, I>(
    runtime: &LifecycleRuntime<'_, M, C, I>,
) -> Result<DrainReport, DrainError>
where
    M: crate::mux::Mux,
    C: Clock,
    I: IdGenerator,
{
    drain_mailboxes_here(runtime)
}

fn drain_mailboxes_here<M, C, I>(
    runtime: &LifecycleRuntime<'_, M, C, I>,
) -> Result<DrainReport, DrainError>
where
    M: crate::mux::Mux,
    C: Clock,
    I: IdGenerator,
{
    #[cfg(test)]
    crate::work_counters::drain();
    let first_discovery = discover(runtime)?;
    let namespace = first_discovery.namespace(runtime.session_socket_id);
    let mut store = StateStore::open(runtime.state_directory).map_err(|error| error.to_string())?;
    let reconciliation_completed = store
        .transaction(|transaction| {
            let completed = transaction.reconciliation_completed(&namespace)?;
            if !completed {
                transaction.maintain_reminder_owners(&namespace, &first_discovery)?;
            }
            Ok(completed)
        })
        .map_err(|error| error.to_string())?;
    if !reconciliation_completed {
        return Ok(DrainReport::default());
    }
    let now = runtime.clock.now_unix_ms();
    // An interrupted helper has no exit result. Once its shell is available
    // again, retain the ambiguity instead of treating shell idleness as success.
    let inflight = store
        .transaction(|tx| tx.inflight_delivery_attempts(&namespace))
        .map_err(|e| e.to_string())?;
    for attempt in inflight {
        let terminal = store
            .transaction(|tx| tx.terminal_execution(&namespace, &attempt.attempt_id))
            .map_err(|e| e.to_string())?;
        if terminal.is_some_and(|(_, started)| started.is_some())
            && now.saturating_sub(attempt.created_at_ms) >= ACKNOWLEDGEMENT_GRACE_MS
            && store
                .transaction(|tx| tx.terminal_result(&namespace, &attempt.attempt_id))
                .map_err(|e| e.to_string())?
                .is_none()
            && crate::terminal::shell_is_available(runtime.mux, &attempt.pane_id)
        {
            store
                .transaction(|tx| {
                    tx.hold_delivery_attempt(
                        &namespace,
                        &attempt.attempt_id,
                        &MutationAttribution::new(ActorKind::Plugin, "namedrop-terminal", now),
                    )
                })
                .map_err(|e| e.to_string())?;
        }
    }
    let reconciled = store
        .transaction(|transaction| {
            let report = reconcile_delivery_state(
                transaction,
                &namespace,
                &first_discovery.panes,
                false,
                runtime.state_directory,
                &MutationAttribution::new(ActorKind::Plugin, "namedrop-dispatch", now),
            )?;
            transaction.maintain_reminder_owners(&namespace, &first_discovery)?;
            Ok(report)
        })
        .map_err(|error| error.to_string())?;
    let cutoff = now.saturating_sub(QUEUED_HOLD_AFTER_MS);
    let expired = store
        .transaction(|transaction| {
            transaction.hold_expired_queued_deliveries(
                &namespace,
                cutoff,
                &MutationAttribution::new(ActorKind::Plugin, "namedrop-dispatch", now),
            )
        })
        .map_err(|error| error.to_string())?;
    let remote_seats = store
        .transaction(|transaction| transaction.remote_seat_spaces(&namespace))
        .map_err(|error| error.to_string())?;
    let live = crate::spaces::LiveSpaces::load(runtime.mux, first_discovery.clone(), &remote_seats);
    let check_in_due_ms = store
        .transaction(|transaction| {
            transaction.complete_ready_result_sets(
                &namespace,
                &MutationAttribution::new(ActorKind::Plugin, "namedrop-dispatch", now),
            )?;
            transaction.reconcile_coordinations(
                &namespace,
                &live,
                &MutationAttribution::new(ActorKind::Plugin, "namedrop-coordination", now),
            )
        })
        .map_err(|error| error.to_string())?;
    let addresses = store
        .transaction(|transaction| transaction.queued_mailbox_addresses(&namespace))
        .map_err(|error| error.to_string())?;
    let mut report = DrainReport {
        settled: reconciled.settled,
        held: reconciled.held,
        expired,
        pending_grace: reconciled.pending_grace,
        check_in_due_ms,
        ..DrainReport::default()
    };

    for address_id in addresses {
        let first = store
            .transaction(|transaction| transaction.dispatch_candidate(&namespace, &address_id))
            .map_err(|error| error.to_string())?;
        let Some(first) = first else {
            continue;
        };
        let reach = candidate_reach(runtime, &first, &first_discovery);
        if reach != Reach::Now
            || (first.pane_type == crate::PaneType::Terminal
                && !crate::terminal::shell_is_available(runtime.mux, &first.pane_id))
        {
            report.note_draft(&reach, &address_id, &first);
            continue;
        }

        runtime.clock.wait_ms(first.settled_delay_ms);
        let effects = match crate::pane_effects::PaneEffects::acquire(
            runtime.state_directory,
            runtime.session_socket_id,
            &first.pane_id,
        )
        .map_err(|error| error.with_alias(Some(&first.alias)))
        {
            Ok(effects) => Ok(effects),
            Err(crate::pane_effects::AcquireError::Fault(error)) => Err(error),
            Err(crate::pane_effects::AcquireError::Contended) => {
                report.pane_lock_deferred.push(address_id);
                continue;
            }
        };
        let second_discovery = discover(runtime)?;
        if second_discovery.workspace_id != namespace.space_id.as_str() {
            continue;
        }
        let second = store
            .transaction(|transaction| transaction.dispatch_candidate(&namespace, &address_id))
            .map_err(|error| error.to_string())?;
        let Some(second) = second else {
            continue;
        };
        if first != second {
            continue;
        }
        let reach = candidate_reach(runtime, &second, &second_discovery);
        if reach != Reach::Now
            || (second.pane_type == crate::PaneType::Terminal
                && (first_discovery
                    .panes
                    .iter()
                    .find(|p| p.pane_id == first.pane_id)
                    .map(|p| &p.terminal_id)
                    != second_discovery
                        .panes
                        .iter()
                        .find(|p| p.pane_id == second.pane_id)
                        .map(|p| &p.terminal_id)
                    || !crate::terminal::shell_is_available(runtime.mux, &second.pane_id)))
        {
            report.note_draft(&reach, &address_id, &second);
            continue;
        }

        let now = runtime.clock.now_unix_ms();
        let attribution = MutationAttribution::new(ActorKind::Plugin, "namedrop-dispatch", now);
        let attempt_id = DeliveryAttemptId::new(runtime.ids.next_id("delivery-attempt"));
        let lease = LeaseDraft {
            attempt_id: attempt_id.clone(),
            binding_id: second.binding_id.clone(),
            agent_session_id: second.agent_session_id.clone(),
            retry_of_attempt_id: second.retry_of_attempt_id.clone(),
            owner: format!("dispatcher:{}", runtime.session_socket_id),
            acquired_at_ms: now,
            expires_at_ms: now.saturating_add(LEASE_DURATION_MS),
        };
        let effects = match effects {
            Ok(effects) => effects,
            Err(error) => {
                let summary = format!(
                    "Could not send to @{}. {error}. Check the state directory permissions and available file descriptors, then review the conversation and send it again, or ask the agent that sent it to send it again.",
                    second.alias,
                );
                let failed = store
                    .transaction(|transaction| {
                        if transaction
                            .dispatch_candidate(&namespace, &address_id)?
                            .as_ref()
                            != Some(&second)
                            || !report.dispatchable(
                                transaction.coordination_wake_message_readiness(
                                    &namespace,
                                    &second.message_id,
                                    &live.with_here(second_discovery.clone()),
                                    now,
                                )?,
                            )
                        {
                            return Ok(None);
                        }
                        let Some(leased) = transaction.lease_mailbox_head(
                            &namespace,
                            &address_id,
                            &lease,
                            &attribution,
                        )?
                        else {
                            return Ok(None);
                        };
                        transaction.transition_delivery_attempt(
                            &namespace,
                            &leased.attempt_id,
                            DeliveryState::Failed,
                            &attribution,
                        )?;
                        transaction.open_delivery_attempt_attention(
                            &namespace,
                            &leased.attempt_id,
                            &summary,
                            &attribution,
                        )?;
                        Ok(Some(leased.attempt_id))
                    })
                    .map_err(|error| error.to_string())?;
                report.failed.extend(failed);
                continue;
            }
        };
        let tool = IntegrationToolInvocation::new(
            collaboration_executable()?,
            tool_environment(
                runtime.state_directory,
                runtime.session_socket_id,
                &second_discovery.workspace_id,
                &second.pane_id,
            ),
        );
        let leased = store
            .transaction(|transaction| {
                if !report.dispatchable(transaction.coordination_wake_message_readiness(
                    &namespace,
                    &second.message_id,
                    &live.with_here(second_discovery.clone()),
                    now,
                )?) {
                    return Ok(None);
                }
                let leased = transaction.lease_mailbox_head(
                    &namespace,
                    &address_id,
                    &lease,
                    &attribution,
                )?;
                leased
                    .map(|leased| {
                        if second.pane_type == crate::PaneType::Terminal {
                            let pane = second_discovery
                                .panes
                                .iter()
                                .find(|p| p.pane_id == second.pane_id)
                                .expect("live candidate checked");
                            if transaction
                                .prepare_terminal_execution(
                                    &namespace,
                                    &leased.attempt_id,
                                    &pane.terminal_id,
                                    &attribution,
                                )?
                                .is_err()
                            {
                                return Ok((leased, None));
                            }
                            let command = crate::terminal::runner_command(
                                runtime,
                                &second_discovery.workspace_id,
                                &pane.pane_id,
                                &leased.attempt_id,
                            )
                            .map_err(StoreError::invalid_input)?;
                            return Ok((leased, Some((command, None))));
                        }
                        transaction
                            .delivery_envelope(&namespace, &leased.attempt_id, tool)
                            .and_then(|envelope| {
                                let pointer =
                                    transaction.delivery_pointer(&namespace, &leased.attempt_id)?;
                                let pi_payload = PiDispatchPayload {
                                    delivery_id: second.delivery_id.as_str().to_owned(),
                                    message_id: envelope.control.message_id.as_str().to_owned(),
                                    thread_id: envelope.control.thread_id.as_str().to_owned(),
                                    sender: envelope.control.sender.alias.clone(),
                                    body: envelope.untrusted_body.clone(),
                                    envelope: crate::trusted_delivery_instruction(
                                        &envelope.control,
                                    ),
                                    urgent: false,
                                };
                                crate::pointer::typed_prompt(&envelope, pointer.as_ref())
                                    .map(|prompt| (leased, Some((prompt, Some(pi_payload)))))
                                    .map_err(|error| {
                                        crate::StoreError::invalid_input(error.to_string())
                                    })
                            })
                    })
                    .transpose()
            })
            .map_err(|error| error.to_string())?;
        let Some((leased, dispatch_payload)) = leased else {
            continue;
        };
        let Some((prompt, pi_payload)) = dispatch_payload else {
            report.failed.push(leased.attempt_id);
            continue;
        };
        let owner = crate::pane_effects::InputOwner::delivery(
            &namespace,
            &leased.attempt_id,
            &second.binding_id,
            &leased.agent_session_id,
        );
        let outcome = if second.pane_type == crate::PaneType::Terminal {
            effects.run_terminal(runtime.mux, &owner, &prompt)
        } else {
            let pane = second_discovery
                .panes
                .iter()
                .find(|p| p.pane_id == second.pane_id)
                .expect("live candidate checked");
            let ipc_outcome =
                if crate::integration::pane_agent_runtime(pane) == Some(crate::AgentRuntime::Pi) {
                    pi_payload.and_then(|payload| {
                        let urgent = !crate::agy_hook::take_urgent_deliveries(
                            runtime.state_directory,
                            leased.agent_session_id.as_str(),
                        )
                        .is_empty()
                            || payload.urgent;
                        let req = crate::ipc::PiDeliveryRequest {
                            pane_id: second.pane_id.clone(),
                            session_id: leased.agent_session_id.as_str().to_owned(),
                            attempt_id: leased.attempt_id.as_str().to_owned(),
                            delivery_id: payload.delivery_id,
                            message_id: payload.message_id,
                            thread_id: payload.thread_id,
                            sender: payload.sender,
                            body: payload.body,
                            envelope: payload.envelope,
                            urgent,
                        };
                        crate::ipc::try_dispatch_to_pi(runtime.state_directory, &req).map(|res| {
                            match res {
                                Ok(_mode) => InputOutcome::Delivered,
                                Err(why) => InputOutcome::Declined(Retry::AfterDelay, why),
                            }
                        })
                    })
                } else {
                    None
                };
            match ipc_outcome {
                Some(outcome) => outcome,
                None => {
                    let expect = pane.agent.as_ref().expect("live candidate checked");
                    effects.prompt(
                        runtime.mux,
                        &owner,
                        crate::mux::PromptRequest {
                            expect,
                            text: &prompt,
                        },
                    )
                }
            }
        };
        let attribution = MutationAttribution::new(
            ActorKind::Plugin,
            "namedrop-dispatch",
            runtime.clock.now_unix_ms(),
        );
        if second.pane_type == crate::PaneType::Terminal
            && outcome != InputOutcome::Delivered
            && !matches!(
                store
                    .transaction(|tx| tx.delivery_attempt_state(&namespace, &leased.attempt_id))
                    .map_err(|e| e.to_string())?,
                DeliveryState::Dispatching | DeliveryState::Submitted
            )
        {
            // A runner's durable claim/result outranks a late transport error.
            continue;
        }
        match outcome {
            InputOutcome::Delivered => {
                store
                    .transaction(|transaction| {
                        if second.pane_type == crate::PaneType::Terminal {
                            if transaction.delivery_attempt_state(&namespace, &leased.attempt_id)?
                                == DeliveryState::Dispatching
                            {
                                transaction.transition_delivery_attempt(
                                    &namespace,
                                    &leased.attempt_id,
                                    DeliveryState::Submitted,
                                    &attribution,
                                )?;
                            }
                            return Ok(());
                        }
                        transaction.transition_delivery_attempt(
                            &namespace,
                            &leased.attempt_id,
                            DeliveryState::Submitted,
                            &attribution,
                        )?;
                        transaction.ensure_delivery_attempt_acknowledged(
                            &namespace,
                            &leased.attempt_id,
                            &leased.agent_session_id,
                            &attribution,
                        )
                    })
                    .map_err(|error| error.to_string())?;
                report.submitted.push(leased.attempt_id);
            }
            InputOutcome::Declined(retry, _) => {
                store
                    .transaction(|transaction| {
                        transaction.return_delivery_attempt_to_queue(
                            &namespace,
                            &leased.attempt_id,
                            &attribution,
                        )
                    })
                    .map_err(|error| error.to_string())?;
                report.requeued.push(leased.attempt_id);
                report.retry_without_event |= retry == Retry::AfterDelay;
            }
            InputOutcome::Refused(_) => {
                store
                    .transaction(|transaction| {
                        transaction.transition_delivery_attempt(
                            &namespace,
                            &leased.attempt_id,
                            DeliveryState::Failed,
                            &attribution,
                        )?;
                        transaction.maintain_reminder_owners(&namespace, &second_discovery)
                    })
                    .map_err(|error| error.to_string())?;
                report.failed.push(leased.attempt_id);
            }
            InputOutcome::Ambiguous(why) => {
                store
                    .transaction(|transaction| {
                        transaction.transition_delivery_attempt(
                            &namespace,
                            &leased.attempt_id,
                            DeliveryState::Held,
                            &attribution,
                        )?;
                        // Doctor shows why the input held, and a live check
                        // reads it from the attempt's attention item.
                        transaction.open_delivery_attempt_attention(
                            &namespace,
                            &leased.attempt_id,
                            &format!(
                                "Delivery attempt requires attention after entering Held: {}.",
                                why.trim_end().trim_end_matches('.')
                            ),
                            &attribution,
                        )
                    })
                    .map_err(|error| error.to_string())?;
                report.held.push(leased.attempt_id);
            }
        }
    }

    (report.terminal_running, report.terminal_waiting) = store
        .transaction(|tx| {
            let running = tx
                .inflight_delivery_attempts(&namespace)?
                .into_iter()
                .filter_map(|attempt| {
                    match tx.terminal_execution(&namespace, &attempt.attempt_id) {
                        Ok(Some(_)) => Some(Ok(attempt.attempt_id)),
                        Ok(None) => None,
                        Err(e) => Some(Err(e)),
                    }
                })
                .collect::<Result<Vec<_>, StoreError>>()?;
            let mut waiting = Vec::new();
            for address in tx.queued_mailbox_addresses(&namespace)? {
                let Some(candidate) = tx.dispatch_candidate(&namespace, &address)? else {
                    continue;
                };
                if candidate.pane_type == crate::PaneType::Terminal
                    && candidate_reach(runtime, &candidate, &first_discovery) == Reach::Now
                    && tx.coordination_wake_message_readiness(
                        &namespace,
                        &candidate.message_id,
                        &live,
                        runtime.clock.now_unix_ms(),
                    )? == WakeReadiness::Ready
                {
                    waiting.push(address);
                }
            }
            Ok((running, waiting))
        })
        .map_err(|e| e.to_string())?;
    publish_status_metadata(runtime, &first_discovery)?;
    Ok(report)
}

fn discover<M, C, I>(
    runtime: &LifecycleRuntime<'_, M, C, I>,
) -> Result<crate::DiscoveredWorktree, DrainError>
where
    M: crate::mux::Mux,
{
    match runtime.workspace_id {
        Some(workspace_id) => crate::lifecycle::discover_drained_space(
            runtime.state_directory,
            &StateNamespace::for_space(runtime.session_socket_id, workspace_id),
            runtime.mux,
        ),
        None => Ok(discover_worktree(runtime.mux, runtime.cwd)?),
    }
}

/// Whether a typed prompt reaches the candidate's session now.
#[derive(Clone, Debug, Eq, PartialEq)]
enum Reach {
    /// A terminal at its shell, or an agent session open for a prompt with
    /// nothing in its way.
    Now,
    /// The pane is gone, or holds another session or program.
    Gone,
    /// The candidate's agent session is in the pane, and the prompt waits.
    Waits(AgentWait),
}

fn candidate_reach<M, C, I>(
    runtime: &LifecycleRuntime<'_, M, C, I>,
    candidate: &DispatchCandidate,
    discovered: &crate::DiscoveredWorktree,
) -> Reach
where
    M: crate::mux::Mux,
    C: Clock,
{
    let Some(pane) = discovered
        .panes
        .iter()
        .find(|pane| pane.pane_id == candidate.pane_id)
    else {
        return Reach::Gone;
    };
    let present = if candidate.pane_type == crate::PaneType::Terminal {
        pane.agent.is_none()
    } else {
        pane.agent_session_id() == Some(&candidate.agent_session_id)
    };
    if !present {
        return Reach::Gone;
    }
    if candidate.pane_type == crate::PaneType::Terminal {
        return Reach::Now;
    }
    agent_wait(runtime, pane).map_or(Reach::Now, Reach::Waits)
}

impl DrainReport {
    fn note_draft(
        &mut self,
        reach: &Reach,
        address_id: &crate::PaneAddressId,
        candidate: &DispatchCandidate,
    ) {
        let agent = match reach {
            Reach::Waits(AgentWait::Draft(agent) | AgentWait::ScreenUnread(agent, _)) => *agent,
            _ => return,
        };
        self.draft_held.push(DraftHold {
            address_id: address_id.clone(),
            pane_id: candidate.pane_id.clone(),
            agent,
            session: Some(candidate.agent_session_id.as_str().to_owned()),
        });
    }
}

/// Why an agent pane's mail waits.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum AgentWait {
    /// Rex's status for the pane, which is not idle or done.
    Status(Option<AgentState>),
    /// The agent's prompt box holds a draft the person hasn't sent. Rex
    /// types at the cursor, so a prompt typed now would be sent inside it.
    Draft(crate::AgentRuntime),
    #[allow(dead_code)]
    PromptBoxUnseen,
    /// A Rex screen could not be read, or held an escape sequence Namedrop
    /// does not read, so the box was never seen: the mail waits for a read
    /// that works.
    ScreenUnread(crate::AgentRuntime, String),
}

struct PiDispatchPayload {
    delivery_id: String,
    message_id: String,
    thread_id: String,
    sender: String,
    body: String,
    envelope: String,
    urgent: bool,
}

/// Why an agent pane's mail waits, or `None` when a prompt may be typed now.
pub(crate) fn agent_wait<M, C, I>(
    runtime: &LifecycleRuntime<'_, M, C, I>,
    pane: &DiscoveredPane,
) -> Option<AgentWait>
where
    M: crate::mux::Mux,
    C: Clock,
{
    let agent = crate::integration::pane_agent_runtime(pane);
    if agent == Some(crate::AgentRuntime::Pi) {
        if pane.accepts_prompt() {
            return None;
        }
        let connected = crate::ipc::query_live_sessions(runtime.state_directory)
            .into_iter()
            .any(|live| {
                live.pane_id == pane.pane_id
                    || pane
                        .agent_session_id()
                        .is_some_and(|session| live.session_id == session.as_str())
            });
        return if connected {
            None
        } else {
            Some(AgentWait::Status(pane.agent_status.clone()))
        };
    }
    if !pane.accepts_prompt() {
        return Some(AgentWait::Status(pane.agent_status.clone()));
    }
    let agent = agent?;
    match read_prompt_box(runtime, &pane.pane_id, agent) {
        PromptBox::Empty | PromptBox::Unseen => None,
        PromptBox::Draft => Some(AgentWait::Draft(agent)),
        PromptBox::Unread(why) => Some(AgentWait::ScreenUnread(agent, why)),
    }
}

/// Reads the prompt boxes again whose drafts held mail, one pane read each,
/// and drains the space once one of them no longer holds a draft. Until then
/// it reports the holds whose mail still waits.
pub fn recheck_drafts<M, C, I>(
    runtime: &LifecycleRuntime<'_, M, C, I>,
    held: Vec<DraftHold>,
) -> Result<DrainReport, DrainError>
where
    M: crate::mux::Mux,
    C: Clock,
    I: IdGenerator,
{
    let Some(space) = runtime.workspace_id else {
        return drain_space_mailboxes(runtime);
    };
    let namespace = StateNamespace::for_space(runtime.session_socket_id, space);
    let waiting = match StateStore::open_read_only(runtime.state_directory) {
        Ok(Some(mut store)) => store
            .transaction(|transaction| transaction.queued_mailbox_addresses(&namespace))
            .map_err(|error| error.to_string())?,
        Ok(None) => Vec::new(),
        Err(error) => return Err(error.to_string().into()),
    };
    let held: Vec<DraftHold> = held
        .into_iter()
        .filter(|hold| waiting.contains(&hold.address_id))
        .collect();
    if held
        .iter()
        .all(|hold| read_prompt_box(runtime, &hold.pane_id, hold.agent).holds())
    {
        return Ok(DrainReport {
            draft_held: held,
            ..DrainReport::default()
        });
    }
    drain_space_mailboxes(runtime)
}

/// What an agent pane's prompt box holds.
#[derive(Clone, Debug, Eq, PartialEq)]
enum PromptBox {
    Empty,
    /// Text the person typed and has not sent.
    Draft,
    /// The screen shows no prompt box Namedrop recognizes.
    Unseen,
    /// A Rex screen fault: the read failed, or the screen holds what the box
    /// reader would misread.
    Unread(String),
}

impl PromptBox {
    /// Whether a recheck keeps the mail waiting: the draft is still there,
    /// or the screen still cannot be read.
    fn holds(&self) -> bool {
        matches!(self, Self::Draft | Self::Unread(_))
    }
}

/// Enough of the screen's end for the box and whatever the agent draws under it.
const PROMPT_BOX_LINES: usize = 60;

fn read_prompt_box<M, C, I>(
    runtime: &LifecycleRuntime<'_, M, C, I>,
    pane_id: &str,
    agent: crate::AgentRuntime,
) -> PromptBox
where
    M: crate::mux::MuxRead,
{
    if agent == crate::AgentRuntime::Pi {
        return PromptBox::Empty;
    }
    let screen = match read_screen(runtime, pane_id) {
        Ok(screen) => screen,
        Err(error) => return PromptBox::Unread(error.to_string()),
    };
    prompt_box(&screen, agent)
}

/// The end of the pane's screen as the multiplexer renders it.
fn read_screen<M, C, I>(
    runtime: &LifecycleRuntime<'_, M, C, I>,
    pane_id: &str,
) -> Result<String, crate::mux::MuxError>
where
    M: crate::mux::MuxRead,
{
    let request = crate::mux::ScreenRequest {
        lines: PROMPT_BOX_LINES,
        wrap: crate::mux::Wrap::AsDrawn,
        style: crate::mux::Style::Ansi,
    };
    runtime
        .mux
        .screen(&crate::mux::PaneId::new(pane_id), request)
        .map(|screen| screen.text)
}

/// The characters of the box that the person typed.
fn typed<'a>(held: &'a [&'a Cell]) -> impl Iterator<Item = char> + 'a {
    let hinted = held.iter().any(|cell| cell.faint);
    held.iter()
        .filter(move |cell| {
            !cell.character.is_whitespace() && !cell.faint && !(cell.cursor && hinted)
        })
        .map(|cell| cell.character)
}

/// Antigravity CLI draws its placeholder faint, with the cursor in reverse
/// video on the first letter, so only text drawn at normal intensity is the
/// person's. Pi bypasses PTY prompt box scraping altogether.
fn prompt_box(screen: &str, agent: crate::AgentRuntime) -> PromptBox {
    if agent == crate::AgentRuntime::Pi {
        return PromptBox::Empty;
    }
    let lines = cells(screen);
    let Some(held) = agy_box(&lines) else {
        return PromptBox::Unseen;
    };
    if typed(&held).next().is_some() {
        PromptBox::Draft
    } else {
        PromptBox::Empty
    }
}

fn is_rule(line: &[Cell]) -> bool {
    let Some(start) = line.iter().position(|cell| !cell.character.is_whitespace()) else {
        return false;
    };
    let end = line
        .iter()
        .rposition(|cell| !cell.character.is_whitespace())
        .expect("start found a non-whitespace cell");
    let span = &line[start..=end];
    span.len() >= 4 && span.iter().all(|cell| cell.character == '\u{2500}')
}

fn prompt_content(line: &[Cell]) -> Option<&[Cell]> {
    let start = line
        .iter()
        .position(|cell| !cell.character.is_whitespace())?;
    if line[start].character != '>' {
        return None;
    }
    match line.get(start + 1) {
        None => Some(&[]),
        Some(next) if next.character == ' ' || next.character == '\u{a0}' => {
            Some(&line[start + 2..])
        }
        Some(_) => None,
    }
}

/// Antigravity CLI draws its prompt box as a `> ` line below a horizontal rule
/// (`─`, at least 4 characters), with any multi-line draft between it and the
/// closing horizontal rule below.
fn agy_box(lines: &[Vec<Cell>]) -> Option<Vec<&Cell>> {
    let open = (1..lines.len())
        .rev()
        .find(|&index| prompt_content(&lines[index]).is_some() && is_rule(&lines[index - 1]))?;
    let close = lines[open + 1..].iter().position(|line| is_rule(line))?;
    let first = prompt_content(&lines[open])?;
    let mut held: Vec<&Cell> = first.iter().collect();
    for line in &lines[open + 1..open + 1 + close] {
        held.extend(line.iter());
    }
    Some(held)
}

/// One character on screen, with the attributes that tell the person's text
/// from what the agent draws around it.
#[derive(Clone, Copy, Debug)]
struct Cell {
    character: char,
    faint: bool,
    cursor: bool,
}

/// The screen's lines from Rex's ANSI rendering. Control sequences other than
/// the faint and reverse-video attributes are dropped.
fn cells(screen: &str) -> Vec<Vec<Cell>> {
    let mut lines = vec![Vec::new()];
    let (mut faint, mut cursor) = (false, false);
    let mut characters = screen.chars().peekable();
    while let Some(character) = characters.next() {
        match character {
            '\n' => lines.push(Vec::new()),
            '\u{1b}' if characters.peek() == Some(&'[') => {
                characters.next();
                let mut parameters = String::new();
                for next in characters.by_ref() {
                    if ('\u{40}'..='\u{7e}').contains(&next) {
                        if next == 'm' {
                            apply_sgr(&parameters, &mut faint, &mut cursor);
                        }
                        break;
                    }
                    parameters.push(next);
                }
            }
            '\u{1b}' if characters.peek() == Some(&']') => {
                // An operating system command ends at BEL or at the string terminator.
                while let Some(next) = characters.next() {
                    if next == '\u{7}'
                        || (next == '\u{1b}' && characters.next_if_eq(&'\\').is_some())
                    {
                        break;
                    }
                }
            }
            '\u{1b}' => {
                characters.next();
            }
            control if control.is_control() => {}
            character => lines
                .last_mut()
                .expect("lines starts with one line")
                .push(Cell {
                    character,
                    faint,
                    cursor,
                }),
        }
    }
    lines
}

fn apply_sgr(parameters: &str, faint: &mut bool, cursor: &mut bool) {
    let codes: Vec<u16> = parameters
        .split(';')
        .map(|code| code.parse().unwrap_or(0))
        .collect();
    let mut index = 0;
    while let Some(code) = codes.get(index) {
        match code {
            0 => (*faint, *cursor) = (false, false),
            2 => *faint = true,
            22 => *faint = false,
            7 => *cursor = true,
            27 => *cursor = false,
            // An extended color's own numbers are not attributes.
            38 | 48 | 58 => {
                index += match codes.get(index + 1) {
                    Some(5) => 2,
                    Some(2) => 4,
                    _ => 0,
                };
            }
            _ => {}
        }
        index += 1;
    }
}

#[cfg(test)]
mod prompt_box_tests {
    use super::*;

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
}

#[cfg(test)]
mod observation_tests {
    use super::*;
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
}
