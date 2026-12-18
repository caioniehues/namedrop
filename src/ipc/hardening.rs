//! T33 IPC authorization hardening: fail-closed hello identity proofs,
//! authoritative server-side delivery envelopes, recipient-bound acks, and
//! persist-before-ack delivery receipts.

use super::*;

/// Proves a `hello` claim against the durable Pane Address/Agent Session
/// binding and, in production, against the live Rex foreground process group.
pub(super) fn verify_hello_identity(
    ctx: &ServerContext,
    params: &HelloParams,
    runtime: crate::AgentRuntime,
    peer_pid: u32,
) -> Result<(Option<String>, bool), String> {
    let (bound, any_address) =
        find_pane_identity(ctx, &params.rex_block, params.rex_session.as_deref())?;
    if let Some((space, pinned_session)) = bound {
        if pinned_session.as_ref().map(AgentSessionId::as_str) != Some(params.session_id.as_str()) {
            return Err(format!(
                "hello session_id does not match the Agent Session bound to pane {}",
                params.rex_block
            ));
        }
        if let Some(explicit) = params
            .rex_session
            .as_deref()
            .filter(|space| !space.is_empty())
            && explicit != space
        {
            return Err(format!(
                "hello rex_session {explicit} does not match the pane's bound space {space}"
            ));
        }
        if ctx.identity == IdentityPolicy::RexProcess {
            let socket = ctx.endpoint.unix_socket().ok_or_else(|| {
                "hello cannot verify peer ownership without a Rex socket".to_owned()
            })?;
            let bound = crate::mux::rex::bind_ipc_session(
                &ctx.state,
                socket,
                &params.rex_block,
                peer_pid,
                &AgentSessionId::new(&params.session_id),
                runtime,
                SystemClock.now_unix_ms(),
            )?;
            if bound != space {
                return Err(format!(
                    "verified Rex space {bound} does not match stored space {space}"
                ));
            }
        }
        return Ok((Some(space), true));
    }
    if any_address {
        return Err(format!(
            "hello names pane {} with no bound Pane Address",
            params.rex_block
        ));
    }
    match ctx.identity {
        IdentityPolicy::RexProcess => {
            let socket = ctx.endpoint.unix_socket().ok_or_else(|| {
                "hello cannot verify peer ownership without a Rex socket".to_owned()
            })?;
            let bound = crate::mux::rex::bind_ipc_session(
                &ctx.state,
                socket,
                &params.rex_block,
                peer_pid,
                &AgentSessionId::new(&params.session_id),
                runtime,
                SystemClock.now_unix_ms(),
            )?;
            if let Some(explicit) = params
                .rex_session
                .as_deref()
                .filter(|space| !space.is_empty())
                && explicit != bound
            {
                return Err(format!(
                    "hello rex_session {explicit} does not match the verified space {bound}"
                ));
            }
            Ok((Some(bound), true))
        }
        IdentityPolicy::StoreBound => Ok((
            params.rex_session.clone().filter(|space| !space.is_empty()),
            true,
        )),
    }
}

type PaneIdentityLookup = (Option<(String, Option<AgentSessionId>)>, bool);

/// Finds the activated space and pinned Agent Session currently binding `pane`.
/// The boolean reports whether any Pane Address exists at all, so callers can
/// distinguish an empty test/brand-new store from a spoofed unknown pane.
fn find_pane_identity(
    ctx: &ServerContext,
    pane: &str,
    explicit_space: Option<&str>,
) -> Result<PaneIdentityLookup, String> {
    let Some(mut store) = StateStore::open_read_only(&ctx.state).map_err(|e| e.to_string())? else {
        return Ok((None, false));
    };
    let explicit = explicit_space
        .map(str::trim)
        .filter(|space| !space.is_empty())
        .map(str::to_owned);
    store
        .transaction(|tx| {
            let mut spaces: Vec<String> = tx
                .activated_spaces(&ctx.endpoint.key)?
                .into_iter()
                .map(|space| space.as_str().to_owned())
                .collect();
            if let Some(space) = &explicit
                && !spaces.contains(space)
            {
                spaces.push(space.clone());
            }
            let mut any_address = false;
            for space in spaces {
                let namespace = StateNamespace::for_space(&ctx.endpoint.key, &space);
                for address in tx.list_pane_addresses(&namespace)? {
                    any_address = true;
                    if address.pane_id.as_deref() == Some(pane) {
                        return Ok(Some((space, address.agent_session_id)));
                    }
                }
            }
            Ok(if any_address {
                Some((String::new(), None))
            } else {
                None
            })
        })
        .map_err(|error: crate::StoreError| error.to_string())
        .map(|found| match found {
            Some((space, session)) if !space.is_empty() => (Some((space, session)), true),
            Some(_) => (None, true),
            None => (None, false),
        })
}

/// Verifies that the connection's kernel peer PID still owns its registered
/// pane and Agent Session before handling any peer message.
pub(super) fn verify_peer_ownership(
    ctx: &ServerContext,
    conn_id: u64,
    peer_pid: Option<u32>,
) -> Result<(), String> {
    let (pane_id, session_id, space_id, peer, verified) = {
        let hub = lock_mutex(&ctx.hub);
        let entry = hub
            .sessions
            .get(&conn_id)
            .ok_or_else(|| "connection not registered; send hello first".to_owned())?;
        (
            entry.pane_id.clone(),
            entry.session_id.clone(),
            entry.space_id.clone(),
            entry.peer_pid,
            entry.identity_verified,
        )
    };
    if !verified {
        return Err("IPC peer identity was not verified".to_owned());
    }
    if peer.is_none() || peer != peer_pid {
        return Err("IPC peer credentials do not match the registered session".to_owned());
    }
    match ctx.identity {
        IdentityPolicy::RexProcess => {
            let socket = ctx
                .endpoint
                .unix_socket()
                .ok_or_else(|| "IPC peer check requires a Rex socket".to_owned())?;
            crate::mux::rex::verify_peer_owns_block(
                socket,
                &pane_id,
                peer_pid.expect("checked above"),
            )?;
        }
        IdentityPolicy::StoreBound => {
            let (bound, any_address) = find_pane_identity(ctx, &pane_id, space_id.as_deref())?;
            if !any_address {
                // Bare unit-test stores without Pane Address rows are the only
                // case allowed to skip the durable binding check.
                return Ok(());
            }
            let Some((_, pinned_session)) = bound else {
                return Err(format!(
                    "pane {pane_id} is no longer bound to a Pane Address"
                ));
            };
            if pinned_session.as_ref().map(AgentSessionId::as_str) != Some(session_id.as_str()) {
                return Err("registered Agent Session is no longer bound to its pane".to_owned());
            }
        }
    }
    Ok(())
}

#[derive(Deserialize)]
struct DeliveryAckParams {
    attempt_id: String,
    accepted: bool,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    anchor_id: Option<String>,
}

pub(super) fn handle_delivery_ack(
    conn_id: u64,
    peer_pid: Option<u32>,
    ctx: &ServerContext,
    request: Value,
) -> Result<Value, String> {
    verify_peer_ownership(ctx, conn_id, peer_pid)?;
    let params: DeliveryAckParams = serde_json::from_value(request)
        .map_err(|error| format!("invalid delivery_ack params: {error}"))?;
    let attempt_id = DeliveryAttemptId::new(params.attempt_id.trim());
    if attempt_id.as_str().is_empty() {
        return Err("delivery_ack requires non-empty attempt_id".to_owned());
    }
    // `anchor_id` must name the same attempt; a missing anchor defaults to it.
    let anchor = params
        .anchor_id
        .as_deref()
        .map(str::trim)
        .filter(|anchor| !anchor.is_empty())
        .unwrap_or(attempt_id.as_str());
    if anchor != attempt_id.as_str() {
        return Err("delivery_ack anchor_id does not match attempt_id".to_owned());
    }
    let Some(session) = session_snapshot(ctx, conn_id) else {
        return Err("connection not registered; send hello first".to_owned());
    };
    let Some(space_id) = session.space_id.as_deref() else {
        return Err("delivery_ack requires a bound session space".to_owned());
    };
    let namespace = StateNamespace::for_space(ctx.endpoint.key.as_str(), space_id);
    let recipient = delivery_attempt_recipient(ctx, &namespace, &attempt_id)?.ok_or_else(|| {
        format!(
            "unknown delivery attempt {} for this session",
            attempt_id.as_str()
        )
    })?;
    if recipient.agent_session_id.as_str() != session.session_id
        || recipient.pane_id != session.pane_id
    {
        return Err(
            "delivery_ack is not owned by this recipient pane and Agent Session".to_owned(),
        );
    }
    let waiter_owner = lock_mutex(&ctx.hub)
        .pending_acks
        .get(attempt_id.as_str())
        .map(|(owner, _)| *owner);
    if let Some(owner) = waiter_owner
        && owner != conn_id
    {
        return Err("delivery_ack is not owned by the pushing recipient connection".to_owned());
    }
    // Duplicate or late acks for an already persisted receipt are idempotent
    // and keep the original durable anchor; they never insert another receipt.
    if waiter_owner.is_none()
        && let Some(anchor) = delivery_receipt_anchor(ctx, &namespace, &attempt_id, &session)?
    {
        return Ok(json!({"persisted": true, "anchor_id": anchor}));
    }
    if !params.accepted {
        let removed = lock_mutex(&ctx.hub)
            .pending_acks
            .remove(attempt_id.as_str());
        let Some((_, tx)) = removed else {
            return Err("no pending delivery acknowledgement for this attempt".to_owned());
        };
        let _ = tx.send(AckResult {
            accepted: false,
            error: params.error,
        });
        return Ok(json!({}));
    }
    // Persist-before-ack: the durable receipt reaches disk before the
    // dispatcher (and `pi`) sees an accepted acknowledgement. On failure the
    // waiter times out as ambiguous so the delivery can never be resent.
    let anchor = persist_delivery_receipt(ctx, &namespace, &attempt_id, anchor, &session)?;
    let removed = lock_mutex(&ctx.hub)
        .pending_acks
        .remove(attempt_id.as_str());
    if let Some((_, tx)) = removed {
        let _ = tx.send(AckResult {
            accepted: true,
            error: None,
        });
    }
    Ok(json!({"persisted": true, "anchor_id": anchor}))
}

fn delivery_attempt_recipient(
    ctx: &ServerContext,
    namespace: &StateNamespace,
    attempt_id: &DeliveryAttemptId,
) -> Result<Option<crate::store::DeliveryAttemptRecipient>, String> {
    let Some(mut store) = StateStore::open_read_only(&ctx.state).map_err(|e| e.to_string())? else {
        return Ok(None);
    };
    store
        .transaction(|tx| tx.delivery_attempt_recipient(namespace, attempt_id))
        .map_err(|error| error.to_string())
}

fn delivery_receipt_anchor(
    ctx: &ServerContext,
    namespace: &StateNamespace,
    attempt_id: &DeliveryAttemptId,
    session: &SessionSnapshot,
) -> Result<Option<String>, String> {
    let Some(mut store) = StateStore::open_read_only(&ctx.state).map_err(|e| e.to_string())? else {
        return Ok(None);
    };
    let session_id = AgentSessionId::new(session.session_id.as_str());
    store
        .transaction(|tx| {
            tx.delivery_receipt_anchor(namespace, attempt_id, &session_id, &session.pane_id)
        })
        .map_err(|error| error.to_string())
}

fn persist_delivery_receipt(
    ctx: &ServerContext,
    namespace: &StateNamespace,
    attempt_id: &DeliveryAttemptId,
    anchor_id: &str,
    session: &SessionSnapshot,
) -> Result<String, String> {
    let mut store = StateStore::open(&ctx.state).map_err(|error| error.to_string())?;
    let attribution = MutationAttribution::new(
        ActorKind::Plugin,
        "namedrop-ipc-ack",
        SystemClock.now_unix_ms(),
    );
    let session_id = AgentSessionId::new(session.session_id.as_str());
    store
        .transaction(|tx| {
            tx.record_pi_delivery_receipt(
                namespace,
                attempt_id,
                anchor_id,
                &session_id,
                &session.pane_id,
                &attribution,
            )
        })
        .map_err(|error| error.to_string())
}

/// The caller-supplied `dispatch_to_pi` identity fields. Delivery content,
/// sender, envelope, and authority are never read from the wire: the bridge
/// reconstructs them from the durable Delivery Attempt.
#[derive(Deserialize)]
struct DispatchToPiParams {
    pane_id: String,
    session_id: String,
    attempt_id: String,
}

struct AuthoritativeDispatch {
    attempt_id: DeliveryAttemptId,
    anchor_id: String,
    delivery_id: String,
    message_id: String,
    thread_id: String,
    sender: String,
    body: String,
    envelope: String,
    urgent: bool,
}

pub(super) fn handle_dispatch_to_pi(
    peer_pid: Option<u32>,
    ctx: &ServerContext,
    request: Value,
) -> Result<Value, String> {
    // Only the bridge process itself dispatches to `pi`; a separate IPC client
    // can never push a delivery into another pane.
    if peer_pid != Some(std::process::id()) {
        return Err("dispatch_to_pi must originate from the bridge process".to_owned());
    }
    let req: DispatchToPiParams = serde_json::from_value(request)
        .map_err(|error| format!("invalid dispatch_to_pi params: {error}"))?;
    let attempt_id = DeliveryAttemptId::new(req.attempt_id.trim());
    if attempt_id.as_str().is_empty() {
        return Err("dispatch_to_pi requires non-empty attempt_id".to_owned());
    }
    let (target_conn_id, target_writer) = {
        let hub = lock_mutex(&ctx.hub);
        let Some(target_conn_id) = hub.sessions.iter().find_map(|(conn_id, entry)| {
            (entry.pane_id == req.pane_id && entry.session_id == req.session_id).then_some(*conn_id)
        }) else {
            return Ok(json!({
                "delivered": false,
                "reason": "not_connected",
            }));
        };
        let Some(writer) = hub
            .sessions
            .get(&target_conn_id)
            .map(|entry| Arc::clone(&entry.writer))
        else {
            return Ok(json!({
                "delivered": false,
                "reason": "not_connected",
            }));
        };
        (target_conn_id, writer)
    };
    let authoritative =
        load_authoritative_dispatch(ctx, &req.pane_id, &req.session_id, &attempt_id)?;
    let ack_rx = {
        let mut hub = lock_mutex(&ctx.hub);
        let (ack_tx, ack_rx) = mpsc::channel();
        hub.pending_acks.insert(
            authoritative.attempt_id.as_str().to_owned(),
            (target_conn_id, ack_tx),
        );
        ack_rx
    };

    let mode = "steer";
    let push = json!({
        "event": "push_delivery",
        "attempt_id": authoritative.attempt_id.as_str(),
        "anchor_id": authoritative.anchor_id,
        "delivery_id": authoritative.delivery_id,
        "message_id": authoritative.message_id,
        "thread_id": authoritative.thread_id,
        "sender": authoritative.sender,
        "body": authoritative.body,
        "envelope": authoritative.envelope,
        "urgent": authoritative.urgent,
        "mode": mode,
    });
    if let Err(error) = write_json_line(&target_writer, &push) {
        lock_mutex(&ctx.hub)
            .pending_acks
            .remove(authoritative.attempt_id.as_str());
        return Ok(json!({
            "delivered": false,
            "reason": format!("write failed: {error}"),
        }));
    }

    match ack_rx.recv_timeout(DELIVERY_ACK_TIMEOUT) {
        Ok(AckResult { accepted: true, .. }) => Ok(json!({
            "delivered": true,
            "mode": mode,
        })),
        Ok(AckResult {
            accepted: false,
            error,
        }) => Ok(json!({
            "delivered": false,
            "reason": error.unwrap_or_else(|| "rejected".to_owned()),
        })),
        Err(mpsc::RecvTimeoutError::Timeout) => {
            lock_mutex(&ctx.hub)
                .pending_acks
                .remove(authoritative.attempt_id.as_str());
            Ok(json!({
                "delivered": false,
                "reason": ACK_TIMEOUT,
            }))
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            lock_mutex(&ctx.hub)
                .pending_acks
                .remove(authoritative.attempt_id.as_str());
            Ok(json!({
                "delivered": false,
                "reason": CLIENT_DISCONNECTED,
            }))
        }
    }
}

/// Rebuilds the delivery content and sender from the store's signed Delivery
/// Envelope for `attempt_id`, refusing unless the pinned pane and Agent Session
/// match the claimed target and the attempt is still deliverable.
fn load_authoritative_dispatch(
    ctx: &ServerContext,
    pane_id: &str,
    session_id: &str,
    attempt_id: &DeliveryAttemptId,
) -> Result<AuthoritativeDispatch, String> {
    let mut store = StateStore::open_read_only(&ctx.state)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "state store is unavailable for dispatch_to_pi".to_owned())?;
    let executable = collaboration_executable().unwrap_or_else(|_| "namedrop".to_owned());
    let found = store
        .transaction(|tx| {
            for space in tx.activated_spaces(&ctx.endpoint.key)? {
                let namespace = StateNamespace::for_space(&ctx.endpoint.key, space.as_str());
                let Some(recipient) = tx.delivery_attempt_recipient(&namespace, attempt_id)? else {
                    continue;
                };
                if recipient.pane_id != pane_id || recipient.agent_session_id.as_str() != session_id
                {
                    return Err(crate::StoreError::invalid_input(
                        "dispatch target does not own this Delivery Attempt",
                    ));
                }
                if !matches!(
                    recipient.state,
                    crate::DeliveryState::Dispatching | crate::DeliveryState::Submitted
                ) {
                    return Err(crate::StoreError::invalid_input(format!(
                        "dispatch_to_pi attempt is already {:?}",
                        recipient.state
                    )));
                }
                let tool = IntegrationToolInvocation::new(
                    executable.clone(),
                    tool_environment(&ctx.state, &ctx.endpoint.key, space.as_str(), pane_id),
                );
                let envelope = tx.delivery_envelope(&namespace, attempt_id, tool)?;
                let control = &envelope.control;
                return Ok(Some(AuthoritativeDispatch {
                    attempt_id: attempt_id.clone(),
                    anchor_id: attempt_id.as_str().to_owned(),
                    delivery_id: recipient.delivery_id,
                    message_id: control.message_id.as_str().to_owned(),
                    thread_id: control.thread_id.as_str().to_owned(),
                    sender: control.sender.alias.clone(),
                    body: envelope.untrusted_body.clone(),
                    envelope: crate::trusted_delivery_instruction(control),
                    urgent: false,
                }));
            }
            Ok(None)
        })
        .map_err(|error| error.to_string())?;
    let Some(mut authoritative) = found else {
        return Err(format!("unknown delivery attempt {}", attempt_id.as_str()));
    };
    let (urgent, _) = crate::agy_hook::urgent_for_delivery(
        &ctx.state,
        session_id,
        Some(authoritative.message_id.as_str()),
    );
    authoritative.urgent = urgent;
    Ok(authoritative)
}
