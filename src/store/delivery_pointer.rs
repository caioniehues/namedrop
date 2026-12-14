//! The per-dispatch pointer a delivery prompt names. `delivery_attempts` is
//! immutable, so the nonce lives on the attempt's mutable state row: a lease
//! sets it, a requeue clears it, and every re-dispatch is a new attempt with a
//! new one.
use super::*;

const COLUMNS: [(&str, &str); 2] = [
    (
        "pointer_nonce",
        "ALTER TABLE delivery_attempt_state ADD COLUMN pointer_nonce TEXT",
    ),
    (
        "pointer_presented_at_ms",
        "ALTER TABLE delivery_attempt_state ADD COLUMN pointer_presented_at_ms INTEGER",
    ),
];

/// Adds only what is missing, so a retry after any interruption converges.
pub(super) fn add_columns(connection: &Connection) -> Result<(), StoreError> {
    for (name, ddl) in COLUMNS {
        let present: bool = connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('delivery_attempt_state') WHERE name = ?1)",
            [name],
            |row| row.get(0),
        )?;
        if !present {
            connection.execute_batch(ddl)?;
        }
    }
    Ok(())
}

/// What a lease writes for a new attempt's nonce. SQLite's randomness keeps the
/// draw inside the lease transaction; the nonce need not be secret, because the
/// hook still compares the whole prompt.
pub(super) const NEW_NONCE_SQL: &str = "lower(hex(randomblob(4)))";

/// The durable facts a pointer prompt is rendered from, beyond its envelope.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct DeliveryPointer {
    pub nonce: String,
    /// A prompt hook already attested this dispatch.
    pub presented: bool,
    /// The person wrote the message, from their own address or an envoy of it.
    pub from_person: bool,
}

/// An active attempt whose pointer prompt has been generated but not yet
/// attested by a prompt hook.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ActiveUnpresentedPointerAttempt {
    pub attempt_id: crate::DeliveryAttemptId,
    pub binding_id: crate::PaneBindingId,
    pub state: DeliveryState,
}

impl StateTransaction<'_> {
    /// The attempt's pointer, or `None` when it has no nonce: it was leased
    /// before pointers existed, or it was requeued.
    pub(crate) fn delivery_pointer(
        &self,
        namespace: &StateNamespace,
        attempt_id: &crate::DeliveryAttemptId,
    ) -> Result<Option<DeliveryPointer>, StoreError> {
        let row = self
            .transaction
            .query_row(
                "SELECT s.pointer_nonce, s.pointer_presented_at_ms IS NOT NULL, m.author_address_id
                 FROM delivery_attempt_state s
                 JOIN delivery_attempts a USING (
                     session_socket_id, worktree_id, attempt_id, address_id
                 )
                 JOIN mailbox_deliveries d USING (
                     session_socket_id, worktree_id, delivery_id, address_id
                 )
                 JOIN collaboration_messages m USING (
                     session_socket_id, worktree_id, message_id
                 )
                 WHERE s.session_socket_id = ?1 AND s.worktree_id = ?2 AND s.attempt_id = ?3
                   AND s.pointer_nonce IS NOT NULL",
                params![
                    namespace.session_socket_id,
                    namespace.space_id.as_str(),
                    attempt_id.as_str()
                ],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, bool>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                },
            )
            .optional()?;
        let Some((nonce, presented, author)) = row else {
            return Ok(None);
        };
        Ok(Some(DeliveryPointer {
            nonce,
            presented,
            from_person: author == "operator:local",
        }))
    }

    /// The pointers of this pane address's attempts that dispatch left held,
    /// including attempts held under a prior session on the same pane.
    pub(crate) fn held_pointers_for_address(
        &self,
        namespace: &StateNamespace,
        address_id: &PaneAddressId,
    ) -> Result<Vec<String>, StoreError> {
        let mut statement = self.transaction.prepare(
            "SELECT s.pointer_nonce
             FROM delivery_attempt_state s
             JOIN delivery_attempts a USING (
                 session_socket_id, worktree_id, attempt_id, address_id
             )
             WHERE s.session_socket_id = ?1 AND s.worktree_id = ?2
               AND a.address_id = ?3 AND s.state = 'held'
               AND s.pointer_nonce IS NOT NULL
             ORDER BY a.created_at_ms",
        )?;
        statement
            .query_map(
                params![
                    namespace.session_socket_id,
                    namespace.space_id.as_str(),
                    address_id.as_str()
                ],
                |row| row.get(0),
            )?
            .collect::<Result<Vec<String>, _>>()
            .map_err(StoreError::from)
    }

    /// Records the one presentation a hook attests. Later ones find it set.
    pub(crate) fn mark_pointer_presented(
        &self,
        namespace: &StateNamespace,
        attempt_id: &crate::DeliveryAttemptId,
        now_ms: u64,
    ) -> Result<(), StoreError> {
        self.transaction.execute(
            "UPDATE delivery_attempt_state SET pointer_presented_at_ms = ?4
             WHERE session_socket_id = ?1 AND worktree_id = ?2 AND attempt_id = ?3
               AND pointer_presented_at_ms IS NULL",
            params![
                namespace.session_socket_id,
                namespace.space_id.as_str(),
                attempt_id.as_str(),
                to_i64(now_ms)?
            ],
        )?;
        Ok(())
    }

    /// Fast read-only precheck for `hold_unclaimed_rollover_attempt`: returns
    /// `true` only when `pane_id` currently has an active unpresented
    /// `Submitted`/`Acknowledged` pointer attempt for `runtime` pinned to a
    /// session other than `current_session`. Avoids Rex surveys and SQLite
    /// write locks on ordinary human prompts.
    pub(crate) fn has_unpresented_rollover_candidate_for_pane(
        &self,
        socket_id: &str,
        workspace_id: Option<&str>,
        pane_id: &str,
        current_session: &str,
        runtime: AgentRuntime,
    ) -> Result<bool, StoreError> {
        self.transaction
            .query_row(
                "SELECT EXISTS(
                    SELECT 1
                    FROM pane_bindings b
                    JOIN delivery_attempts a
                      ON a.session_socket_id = b.session_socket_id
                     AND a.worktree_id = b.worktree_id
                     AND a.binding_id = b.binding_id
                     AND a.address_id = b.address_id
                    JOIN delivery_attempt_state s USING (
                        session_socket_id, worktree_id, attempt_id, address_id
                    )
                    JOIN mailbox_deliveries d USING (
                        session_socket_id, worktree_id, delivery_id, address_id
                    )
                    WHERE b.session_socket_id = ?1
                      AND (?2 IS NULL OR b.worktree_id = ?2)
                      AND b.pane_id = ?3
                      AND b.active = 1
                      AND s.active = 1
                      AND s.state IN ('submitted', 'acknowledged')
                      AND d.state IN ('submitted', 'acknowledged')
                      AND s.pointer_nonce IS NOT NULL
                      AND s.pointer_presented_at_ms IS NULL
                      AND a.agent_session_id != ?4
                      AND EXISTS (
                          SELECT 1 FROM integration_registrations r
                          WHERE r.session_socket_id = a.session_socket_id
                            AND r.worktree_id = a.worktree_id
                            AND r.address_id = a.address_id
                            AND r.agent_session_id = a.agent_session_id
                            AND r.runtime = ?5
                      )
                      AND NOT EXISTS (
                          SELECT 1 FROM delivery_dispositions p
                          WHERE p.session_socket_id = a.session_socket_id
                            AND p.worktree_id = a.worktree_id
                            AND p.attempt_id = a.attempt_id
                      )
                 )",
                params![
                    socket_id,
                    workspace_id,
                    pane_id,
                    current_session,
                    runtime.as_str()
                ],
                |row| row.get(0),
            )
            .map_err(StoreError::from)
    }

    /// The minimum timestamp an observation for `address_id` needs so it sorts
    /// after the active binding's `bound_at_ms` and every recorded observation
    /// even if the system wall clock stepped backwards.
    pub(crate) fn observation_timestamp_floor(
        &self,
        namespace: &StateNamespace,
        address_id: &PaneAddressId,
    ) -> Result<u64, StoreError> {
        let floor: i64 = self.transaction.query_row(
            "SELECT MAX(
                COALESCE(
                    (SELECT b.bound_at_ms FROM pane_bindings b
                     WHERE b.session_socket_id = ?1 AND b.worktree_id = ?2
                       AND b.address_id = ?3 AND b.active = 1),
                    0
                ),
                COALESCE(
                    (SELECT MAX(o.observed_at_ms) FROM agent_session_observations o
                     WHERE o.session_socket_id = ?1 AND o.worktree_id = ?2
                       AND o.address_id = ?3),
                    0
                )
             )",
            params![
                namespace.session_socket_id,
                namespace.space_id.as_str(),
                address_id.as_str(),
            ],
            |row| row.get(0),
        )?;
        Ok(from_i64(floor)?)
    }

    /// Returns the active unpresented pointer attempt pinned to `previous_session`
    /// on `address_id` for `runtime`, if one awaits attestation.
    pub(crate) fn active_unpresented_pointer_attempt(
        &self,
        namespace: &StateNamespace,
        address_id: &PaneAddressId,
        previous_session: &crate::AgentSessionId,
        runtime: AgentRuntime,
    ) -> Result<Option<ActiveUnpresentedPointerAttempt>, StoreError> {
        self.transaction
            .query_row(
                "SELECT a.attempt_id, a.binding_id, s.state
                 FROM delivery_attempts a
                 JOIN delivery_attempt_state s USING (
                     session_socket_id, worktree_id, attempt_id, address_id
                 )
                 JOIN mailbox_deliveries d USING (
                     session_socket_id, worktree_id, delivery_id, address_id
                 )
                 JOIN pane_bindings b USING (
                     session_socket_id, worktree_id, binding_id, address_id
                 )
                 WHERE a.session_socket_id = ?1 AND a.worktree_id = ?2
                   AND a.address_id = ?3 AND a.agent_session_id = ?4
                   AND s.active = 1 AND b.active = 1
                   AND s.state IN ('dispatching', 'submitted', 'acknowledged')
                   AND d.state IN ('dispatching', 'submitted', 'acknowledged')
                   AND s.pointer_nonce IS NOT NULL
                   AND s.pointer_presented_at_ms IS NULL
                   AND EXISTS (
                       SELECT 1 FROM integration_registrations r
                       WHERE r.session_socket_id = a.session_socket_id
                         AND r.worktree_id = a.worktree_id
                         AND r.address_id = a.address_id
                         AND r.agent_session_id = a.agent_session_id
                         AND r.runtime = ?5
                   )
                   AND NOT EXISTS (
                       SELECT 1 FROM delivery_dispositions p
                       WHERE p.session_socket_id = a.session_socket_id
                         AND p.worktree_id = a.worktree_id
                         AND p.attempt_id = a.attempt_id
                   )
                 LIMIT 1",
                params![
                    namespace.session_socket_id,
                    namespace.space_id.as_str(),
                    address_id.as_str(),
                    previous_session.as_str(),
                    runtime.as_str(),
                ],
                |row| {
                    Ok(ActiveUnpresentedPointerAttempt {
                        attempt_id: crate::DeliveryAttemptId::new(row.get::<_, String>(0)?),
                        binding_id: crate::PaneBindingId::new(row.get::<_, String>(1)?),
                        state: parse_delivery_state(row.get::<_, String>(2)?)?,
                    })
                },
            )
            .optional()
            .map_err(StoreError::from)
    }

    /// Atomically supersedes an active unpresented pointer attempt from a prior
    /// same-process conversation with a newly claimed and acknowledged attempt
    /// pinned to `new_session_id`, preserving `delivery_attempts` and
    /// `delivery_acknowledgements` immutability.
    pub(crate) fn claim_rollover_pointer_attempt(
        &mut self,
        namespace: &StateNamespace,
        old_attempt_id: &crate::DeliveryAttemptId,
        new_attempt_id: &crate::DeliveryAttemptId,
        new_session_id: &crate::AgentSessionId,
        attribution: &MutationAttribution,
    ) -> Result<(), StoreError> {
        let (
            delivery_id,
            message_id,
            address_id,
            binding_id,
            old_session_id,
            old_created_at_ms,
            mailbox_state,
            pointer_nonce,
        ) = self
            .transaction
            .query_row(
                "SELECT a.delivery_id, d.message_id, a.address_id, a.binding_id,
                        a.agent_session_id, a.created_at_ms, d.state, s.pointer_nonce
                 FROM delivery_attempts a
                 JOIN delivery_attempt_state s USING (
                     session_socket_id, worktree_id, attempt_id, address_id
                 )
                 JOIN mailbox_deliveries d USING (
                     session_socket_id, worktree_id, delivery_id, address_id
                 )
                 JOIN pane_bindings b USING (
                     session_socket_id, worktree_id, binding_id, address_id
                 )
                 WHERE a.session_socket_id = ?1 AND a.worktree_id = ?2 AND a.attempt_id = ?3
                   AND s.active = 1 AND b.active = 1
                   AND s.state IN ('dispatching', 'submitted', 'acknowledged')
                   AND d.state IN ('dispatching', 'submitted', 'acknowledged')
                   AND s.pointer_nonce IS NOT NULL
                   AND s.pointer_presented_at_ms IS NULL
                   AND NOT EXISTS (
                       SELECT 1 FROM delivery_dispositions p
                       WHERE p.session_socket_id = a.session_socket_id
                         AND p.worktree_id = a.worktree_id
                         AND p.attempt_id = a.attempt_id
                   )",
                params![
                    namespace.session_socket_id,
                    namespace.space_id.as_str(),
                    old_attempt_id.as_str(),
                ],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        MessageId::new(row.get::<_, String>(1)?),
                        PaneAddressId::new(row.get::<_, String>(2)?),
                        row.get::<_, String>(3)?,
                        row.get::<_, String>(4)?,
                        from_i64(row.get(5)?)?,
                        parse_delivery_state(row.get::<_, String>(6)?)?,
                        row.get::<_, String>(7)?,
                    ))
                },
            )
            .optional()?
            .ok_or_else(|| {
                StoreError::invalid_input(
                    "rollover claim requires an active unpresented pointer attempt",
                )
            })?;
        if old_session_id == new_session_id.as_str() {
            return Err(StoreError::invalid_input(
                "rollover claim requires a new Agent Session id",
            ));
        }

        let claimed_at_ms = attribution.occurred_at_ms.max(old_created_at_ms);
        let claimed_attribution = MutationAttribution::new(
            attribution.actor_kind,
            attribution.actor_id.clone(),
            claimed_at_ms,
        );

        // 1. Retire the superseded pre-rollover attempt so the address has a
        //    single active attempt and the old attempt can never be replayed.
        //    `mailbox_deliveries` stays active and is never cancelled here.
        self.transaction.execute(
            "UPDATE delivery_attempt_state
             SET state = ?4, active = 0, pointer_nonce = NULL
             WHERE session_socket_id = ?1 AND worktree_id = ?2 AND attempt_id = ?3",
            params![
                namespace.session_socket_id,
                namespace.space_id.as_str(),
                old_attempt_id.as_str(),
                delivery_state_name(DeliveryState::Cancelled),
            ],
        )?;
        self.transaction.execute(
            "DELETE FROM leases
             WHERE session_socket_id = ?1 AND worktree_id = ?2 AND attempt_id = ?3",
            params![
                namespace.session_socket_id,
                namespace.space_id.as_str(),
                old_attempt_id.as_str(),
            ],
        )?;
        self.append_transition(
            namespace,
            TransitionEntityKind::DeliveryAttempt,
            old_attempt_id.as_str(),
            TransitionKind::Cancelled,
            &claimed_attribution,
        )?;

        // 2. Insert the claimed replacement attempt pinned to `new_session_id`,
        //    already acknowledged and marked pointer-presented so it attests
        //    only once. Clamp `created_at_ms >= old_created_at_ms` so queries
        //    ordering by `(created_at_ms DESC, rowid DESC)` always select the
        //    claimed attempt even if the wall clock stepped backwards.
        let now = to_i64(claimed_at_ms)?;
        self.transaction.execute(
            "INSERT INTO delivery_attempts (
                session_socket_id, worktree_id, attempt_id, delivery_id,
                address_id, binding_id, agent_session_id, retry_of_attempt_id,
                created_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                namespace.session_socket_id,
                namespace.space_id.as_str(),
                new_attempt_id.as_str(),
                delivery_id,
                address_id.as_str(),
                binding_id,
                new_session_id.as_str(),
                old_attempt_id.as_str(),
                now,
            ],
        )?;
        self.transaction.execute(
            "INSERT INTO delivery_attempt_state (
                session_socket_id, worktree_id, attempt_id, address_id, state, active,
                pointer_nonce, pointer_presented_at_ms
             ) VALUES (?1, ?2, ?3, ?4, 'acknowledged', 1, ?5, ?6)",
            params![
                namespace.session_socket_id,
                namespace.space_id.as_str(),
                new_attempt_id.as_str(),
                address_id.as_str(),
                pointer_nonce,
                now,
            ],
        )?;
        self.transaction.execute(
            "INSERT INTO delivery_acknowledgements (
                session_socket_id, worktree_id, acknowledgement_id,
                attempt_id, agent_session_id, acknowledged_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                namespace.session_socket_id,
                namespace.space_id.as_str(),
                format!("router-receipt-{}", new_attempt_id.as_str()),
                new_attempt_id.as_str(),
                new_session_id.as_str(),
                now,
            ],
        )?;
        if mailbox_state == DeliveryState::Dispatching {
            self.reminder_delivery_succeeded(namespace, &delivery_id, claimed_at_ms)?;
        }
        self.transaction.execute(
            "UPDATE mailbox_deliveries SET state = 'acknowledged'
             WHERE session_socket_id = ?1 AND worktree_id = ?2 AND delivery_id = ?3",
            params![
                namespace.session_socket_id,
                namespace.space_id.as_str(),
                delivery_id,
            ],
        )?;
        for transition in [
            TransitionKind::Dispatching,
            TransitionKind::Submitted,
            TransitionKind::Acknowledged,
        ] {
            self.append_transition(
                namespace,
                TransitionEntityKind::DeliveryAttempt,
                new_attempt_id.as_str(),
                transition,
                &claimed_attribution,
            )?;
        }
        if mailbox_state == DeliveryState::Dispatching {
            self.append_transition(
                namespace,
                TransitionEntityKind::MailboxDelivery,
                &delivery_id,
                TransitionKind::Submitted,
                &claimed_attribution,
            )?;
        }
        if matches!(
            mailbox_state,
            DeliveryState::Dispatching | DeliveryState::Submitted
        ) {
            self.append_transition(
                namespace,
                TransitionEntityKind::MailboxDelivery,
                &delivery_id,
                TransitionKind::Acknowledged,
                &claimed_attribution,
            )?;
        }
        self.resolve_failed_delivery_attention(
            namespace,
            &delivery_id,
            Some(new_attempt_id),
            &claimed_attribution,
        )?;

        // 3. If this message is the pending request of a tracked assignment
        //    pinned to `old_session_id`, rebind that pending assignment so the
        //    worker's reply on `new_session_id` settles the tracked work too.
        if let Some(tracked) = self.tracked_message(namespace, &message_id)?
            && let Some(worker) = self.counterpart_address(namespace, &address_id, &tracked.home)?
        {
            for link in tracked.links {
                self.transaction.execute(
                    "UPDATE coordination_assignments
                     SET recipient_session_id = ?4
                     WHERE session_socket_id = ?1 AND worktree_id = ?2
                       AND assignment_id = ?3
                       AND recipient_address_id = ?5
                       AND recipient_session_id = ?6
                       AND current_message_id = ?7
                       AND work_outcome = 'pending'",
                    params![
                        tracked.home.session_socket_id,
                        tracked.home.space_id.as_str(),
                        link.assignment_id.as_str(),
                        new_session_id.as_str(),
                        worker.as_str(),
                        old_session_id,
                        tracked.message_id.as_str(),
                    ],
                )?;
            }
        }
        Ok(())
    }

    /// Returns the replacement attempt id and session when `attempt_id` was
    /// already superseded by a pointer-verified rollover claim.
    pub(crate) fn superseded_claimed_attempt(
        &self,
        namespace: &StateNamespace,
        attempt_id: &crate::DeliveryAttemptId,
    ) -> Result<Option<(crate::DeliveryAttemptId, crate::AgentSessionId)>, StoreError> {
        self.transaction
            .query_row(
                "SELECT replacement.attempt_id, replacement.agent_session_id
                 FROM delivery_attempts replacement
                 JOIN delivery_attempt_state rs USING (
                     session_socket_id, worktree_id, attempt_id, address_id
                 )
                 JOIN delivery_attempt_state orig
                   ON orig.session_socket_id = replacement.session_socket_id
                  AND orig.worktree_id = replacement.worktree_id
                  AND orig.attempt_id = replacement.retry_of_attempt_id
                  AND orig.address_id = replacement.address_id
                 WHERE replacement.session_socket_id = ?1
                   AND replacement.worktree_id = ?2
                   AND replacement.retry_of_attempt_id = ?3
                   AND orig.state = 'cancelled'
                   AND rs.pointer_presented_at_ms IS NOT NULL
                 ORDER BY replacement.rowid DESC
                 LIMIT 1",
                params![
                    namespace.session_socket_id,
                    namespace.space_id.as_str(),
                    attempt_id.as_str(),
                ],
                |row| {
                    Ok((
                        crate::DeliveryAttemptId::new(row.get::<_, String>(0)?),
                        crate::AgentSessionId::new(row.get::<_, String>(1)?),
                    ))
                },
            )
            .optional()
            .map_err(StoreError::from)
    }
}
