# Handoffs, Pinned Context, Terminals, Groups, and Reminders

End-to-end operational procedures for multi-worker tracked handoffs, pinned git context and review freshness, `@terminal` panes (including remote-session grants), mention groups, and session reminders.

## Tracked Handoffs

Use tracked coordination when a lead agent splits work across one or more workers and synthesizes a single final report.

### 1. Preview and dispatch

- **Preview (optional):** Call `namedrop_handoff` with `{"action": "preview", "body": "@review-team Check src/auth.rs"}` (CLI: `handoff.preview` with `source`, optional `mode: "send" | "direct_prompt"`, optional `context`) to check recipient resolution and live readiness without dispatching.
- **Start and assign:** Call `namedrop_send` with `handoff: true` to run `handoff.begin` and bind `coordination_id` automatically. On CLI, run `handoff.begin` (`request_id`, `deliverable`) and pass its `coordination_id` on each worker `send`.
- **Continue an existing assignment:** Keep follow-ups tracked by passing `coordination_id`, `assignment_id`, `expected_revision`, and the original recipient and session.
- **New slices on coordinator callbacks:** Refresh `namedrop_roster` (or bound `address.list`) before selecting. In new assignment `request_id` templates, replace only `<new-assignment-key>` with a unique stable key per slice, keeping the prefix and `-plain` / `-context` suffix. Use one variant per intent. After an uncertain dispatch, inspect `handoff.results` before retrying with the same key, source, and context (retrying the same `request_id` and `source` with changed `context` replays the original snapshot).

### 2. Worker outcomes (`work_outcome`)

Workers classify progress on tracked assignments using `work_outcome`:

| Value | Meaning | Required extra fields |
| :--- | :--- | :--- |
| `completed` | Assignment done; awaits lead review and final synthesis. | *(none)* |
| `needs_continuation` | Partial progress; lead can issue a follow-up revision. Default if omitted on a bound reply. | *(none)* |
| `blocked` | Worker cannot proceed without lead action or another assignment. | `blocked_reason` (required); `waiting_on_assignment_id` (optional, cycle-checked). |

When answering via `namedrop_reply` or automatic final-reply settlement, place the outcome trailer on the last line of the reply:
- `work_outcome: completed`
- `work_outcome: needs_continuation`
- `work_outcome: blocked: <reason>`

Omission on a raw CLI reply leaves the reply unclassified; `ack` and `complete.no-reply` settle transport only.

### 3. Inspect progress and nudges

- Call `namedrop_handoff` with `action: "results"` and `handoff_id` (coordination ID or `message-...` ID; omit `handoff_id` to run `handoff.status`). On CLI, `handoff.status` paginates via `next_offset` while `has_more` is `true`.
- Every `handoff.results` / `handoff.status` read — including `complete: true` — is progress only. Reserve the final synthesis for `control.result_set` on untracked joins; tracked joins remain coordinator inputs until resolved.
- **Quiet-worker nudges:** When a coordination stalls with no worker active, Namedrop nudges the lead once per revision after 10 minutes of quietness (capped at 30 minutes). On `control.coordination_nudge: true`, inspect `handoff.results`, dispatch a follow-up or resolve, then run `complete.no-reply`. On `control.coordination_nudge_stale: true`, inspect `handoff.results` and run `complete.no-reply` only.

### 4. Resolve or adopt

- **Resolve (`handoff.resolve`):** Call `namedrop_handoff` with `action: "resolve"`, `handoff_id`, `resolution` (`"completed"`, `"blocked"`, or `"cancelled"`), and non-empty consolidated `body`. On CLI, `handoff.resolve` requires `request_id`, `coordination_id`, non-empty `report`, and `outcome`:
  - `completed` requires every assignment to be `completed` and listed in `reconciled_assignments: [{"assignment_id": "...", "revision": N}]` at its current `revision`.
  - `blocked` and `cancelled` require `reason`.
  - Saved report, settled delivery, and presentation `unknown` are distinct states.
- **Adopt after lead restart (`handoff.adopt`):** When a lead restarts in the same pane address, adopt its open coordination so queued replies to the old session are cancelled cleanly:
  ```sh
  namedrop handoff adopt --input-json '{"request_id":"adopt-1","coordination_id":"<id>"}'
  ```
- **Acknowledge reviewed warnings:** Clear a reviewed terminal coordination warning only after human confirmation via `namedrop handoff acknowledge --input-json '{"coordination_id":"<id>","confirmed":true}'` (or bound `handoff.acknowledge-granted` when the person granted review authority).

## Pinned Git Context and Freshness

Share bounded repository state and `diff` evidence with peers in the same workspace.

### Sharing and pinning

- **MCP / `pi` tool:** Call `namedrop_context` with `action: "grant"`, `paths: ["src/auth.rs"]`, and either `grant_id` (to fulfill a pending `control.context_request`) or `attempt_id` + `target` (`@alias` or `address_id`).
- **Inline on `send` or `reply` (CLI):** Include a `context` block (`capture_git_state: true`, optional `checkout: {"path": "/abs/worktree/root"}`, optional `grant_ids`, and `snapshot` with `objective`, `applicable_user_instructions`, `decisions`, `completed_work`, `current_work`, `blockers`, and `evidence`). Publish separately with `snapshot.publish`.
- **Whole-worktree pin:** With `capture_git_state: true` (requires a commit at `HEAD`), Namedrop pins tracked edits and non-ignored untracked files across the entire worktree via Git clean filters (`core.fsmonitor=false`). Name review paths explicitly as `{"kind": "diff", "locator": "<relative-path>"}` entries in `snapshot.evidence`.
- **Selecting another linked worktree:** Pass `checkout: {"path": "<abs-path>"}` pointing to the worktree root itself (not a subdirectory or bare repo). Namedrop verifies the path against `git worktree list` and checks directory identity so a replaced directory is never followed.

### Requesting, reading, and bounds

- **Request context:** Call `namedrop_context` with `action: "request"`, `attempt_id`, and optional `paths` — or send a bound CLI reply with `"request_context": true`, mentioning the sender and omitting `context`.
- **Fulfill or decline:** On `control.context_request`, fulfill via `namedrop_context` (`action: "grant"`, `grant_id`) or the bound reply (preserving `grant_ids`), or decline via its `decline_context_request` action.
- **Read attached context:** On `control.attached_context`, run every pre-bound `context.read` action (or `namedrop_context` `action: "read"` with `grant_id` and optional `paths`) before replying.
- **Selection kinds (`context.read`):** `snapshot`, `git_state` (`path?`, `stat?`, `start_line`, `max_lines`), `file`, `diff`, `commit`, and `pane_output`.
- **Inspect grants (`context.inspect`):** Select exactly one mode — `{"thread_id": "..."}` (Thread Context Snapshot) OR `{"message_id": "...", "reference_address_id": "..."}` (Context Reference).
- **Hard bounds:** `max_lines <= 200` per read, working-context snapshot `<= 64 KiB`, file/git evidence `<= 1 MiB`. Credential paths, protected files, and symlink escapes are blocked.

### Freshness states (`handoff.results`)

When reading `handoff.results` for a replied review with attached context, Namedrop compares the current worktree against the pinned commit for every allowed `diff` path:

| `freshness.status` | Meaning | Action |
| :--- | :--- | :--- |
| `fresh` | Every compared allowed `diff` path still matches the pinned Git tree (`checked_paths`). | Review matches current code. |
| `stale` | One or more compared paths changed since pinning (`changed_paths`). | Flag the stale paths; re-pin and re-review if material. |
| `unknown` | Comparison unavailable (`reason`: `no_captured_git_state`, `no_attached_review_context`, `no_explicit_diff_paths`, `protected_or_invalid_paths`, `checkout_unavailable`, `no_attached_worktree`, `git_pin_or_worktree_unavailable`, or `unavailable_paths` such as `path_not_captured_in_git_pin` / `file_unavailable_unsupported_or_over_1_mib`). | Surface the exact `reason` and avoid claiming the review is current. |

## `@terminal` Panes and Remote Grants

Name a Rex shell pane with `namedrop_name` (`pane_type: "terminal"`), `namedrop name @build --type terminal`, or `Ctrl+Alt+N i` / `Ctrl+Alt+N a`. Terminals cannot hold a persona.

- **Execution semantics:** Commands run only when the pane's foreground process is an idle shell. Each request executes once via `/bin/sh -c` in a child shell inheriting the pane's `cwd` and environment, so `cd`, shell variables, and aliases do not persist across separate requests (chain related commands with `&&`).
- **Output and exit status:** Output streams visibly in the pane; the returned result includes exit status plus up to **32 KiB** each of secret-redacted stdout and stderr (marked when truncated). A non-zero exit code is a completed result and is never retried. An uncertain start holds the delivery until reviewed (`delivery cancel-held`).
- **Remote-session grants (opt-in):** By default, a `@terminal` accepts commands only from its own Rex session. To grant access to agents in other activated Rex sessions on the same server, get its `id` via `namedrop address list` and run from another pane in the terminal's session:
  ```sh
  namedrop address allow-remote --input-json '{"address_id":"<id>"}'
  ```
  Remote sessions must address it with an explicit session label (`#build-box @build cargo test`); bare `@build` and `#all @build` never target a remote terminal. Revoke access anytime with:
  ```sh
  namedrop address deny-remote --input-json '{"address_id":"<id>"}'
  ```
  Revocation fails queued remote commands immediately. Rebinding the alias, changing pane type, or respawning the terminal also revokes the grant.

## Mention Groups (`@group`)

Groups live per Rex session and expand to **1–64** existing named panes:

- Tracked by `address_id` so pane renames preserve membership.
- Nested groups and collisions with existing aliases are rejected.
- Overlapping recipients deduplicate to one delivery; a message is never delivered to its author.
- Group changes affect future sends only; in-flight deliveries keep their original recipients.
- Inspect with `namedrop_roster` or `namedrop group list`. Edit only on explicit user request:
  ```sh
  namedrop group set --input-json '{"alias":"review-team","members":["reviewer","tester"]}'
  namedrop group remove --input-json '{"alias":"review-team"}'
  ```

## Reminders

Schedule session-scoped wakes with `namedrop_remind` or CLI `reminder.set` / `reminder.list` / `reminder.cancel`:

- **Floor and caps:** Minimum delay or interval is **60 seconds** (`delay_seconds >= 60`, `at_unix_ms`, or CLI `in` / RFC 3339 `at`). Up to **20 pending reminders** per session; repeating CLI reminders (`every` + `count` or `until`) cap at **100 total occurrences**.
- **Exact session binding:** Reminders belong to the exact creating session, pane, and binding; if gone when due, the reminder fails rather than waking a replacement session.
- **Authoring:** Write `message` (`body`) as a short task note (e.g. `"Tag the release."`) without naming who to remind, link incoming deliveries with `attempt_id` (`in_reply_to`), reuse `<new-reminder-key>` on CLI retries, and reply immediately with the scheduled wake time.
- **Clock daemon:** A single detached reminder clock per state directory holds `<state>/reminder-clock.lock` / `reminder-clock.wake` and exits when no reminders remain.
