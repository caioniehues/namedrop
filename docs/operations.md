# Operations and Recovery

Day-to-day operational guide for Namedrop (`v2.0.0-rex.1`) on Rex and Rex Rune with `pi`, `agy` (Antigravity CLI), and named `@terminal` panes. For installation, keybindings, and diagnostic codes, see [Run Namedrop on Rex](rex.md) and [Namedrop on Rex Reference](rex-reference.md).

## Command Output

Human-facing commands (`name`, `activate`, `deactivate`, `doctor`, `address list`, `group list`, `space pause`/`resume`, `thread` controls) print readable output when stdout is a terminal, and JSON when piped or redirected.

```sh
namedrop address list
namedrop group list
namedrop doctor
namedrop address list --json
namedrop doctor --human > health.txt 2>&1
```

- `--json` forces the full `collab/v1` JSON envelope even in a terminal.
- `--human` forces readable text even when redirected.
- `--input-json '<json>'` and `--input-json-file <path>` supply structured input.
- Agent-facing commands (`describe`, `register`, `ack`, `complete`, `send`, `reply`, `delivery inbox`, `handoff`, `context`, `snapshot`, `reminder`) default to JSON. `send`, `reply`, and `complete` print a compact view by default; pass `--json` for the complete response.
- Run `namedrop describe` or `namedrop describe <operation-token>` (using dots, e.g., `namedrop describe handoff.results`) to inspect input schemas and examples.

## Terminal Panes

Name any shell pane in Rex as a `@terminal` recipient:

```sh
namedrop name @build --type terminal
```

Or press **`Ctrl+Alt+N i`** in the shell pane (or **`Ctrl+Alt+N a`** → **Terminal** to spawn and bind a fresh shell pane).

When an agent sends `@build cargo test --locked --all-targets`:
- Namedrop runs the body only when the pane's foreground process is an idle shell (never if an agent or another program occupies the pane).
- Each command executes once via `/bin/sh -c` in the pane's current directory and environment as a child shell, so `cd`, shell variables, and aliases do not persist between separate requests (chain related steps with `&&`).
- Output streams visibly in the terminal pane. The returned result includes the exit status plus up to **32 KiB** each of stdout and stderr (marked if truncated), with recognized secrets redacted.
- A non-zero exit code is a completed result, not a transport failure, and is never retried.
- If the runner is interrupted or start status is uncertain, the attempt is **held** and subsequent commands wait until reviewed (`namedrop delivery cancel-held`).

### Remote-session terminal commands

By default, a `@terminal` accepts commands only from its own Rex session. To permit agents in other activated Rex sessions on the same server to run commands in it, inspect its `id` with `namedrop address list` and run (from another pane in the terminal's session):

```sh
namedrop address allow-remote --input-json '{"address_id":"<id>"}'
```

Other sessions then reach it with an explicit session label (`#build-box @build cargo test`). Bare `@build` and `#all @build` never target a terminal in another session. Revoke access at any time with:

```sh
namedrop address deny-remote --input-json '{"address_id":"<id>"}'
```

Revoking fails queued remote commands immediately. Rebinding the alias, changing its pane type, or respawning the terminal also revokes the grant.

## Personas and Collaborator Selection

Each named agent can hold an optional **persona** (up to 1,000 characters; no control, bidirectional-override, or zero-width formatting characters) describing its specialty. An agent without a persona is **Generic** and remains eligible for ordinary work. Named terminals cannot have a persona.

```sh
namedrop name @reviewer --persona 'Reviews Rust changes for correctness and risk'
namedrop name @reviewer --generic   # clear back to Generic
```

You can also edit personas in **Manage names** (`Ctrl+Alt+N m`), via `/namedrop name <alias> [persona]` in `pi`, or via `namedrop_name` when asked.

### Policy, roster deltas, and `context_tokens`

- **Once-per-session policy:** Namedrop injects its collaboration policy once per session (`before_agent_start` in `pi`; `SessionStart` in `agy`), so later turns stay compact.
- **Diff-only roster updates:** Namedrop tracks per-session, per-pane roster snapshots under `<state>/roster-shown/` and injects roster lines only when named panes, personas, readiness, or other Rex sessions change.
- **Exact `context_tokens`:** `namedrop_roster` and `namedrop address list` report each registered agent's latest context token count so coordinators can route unrelated work to the peer with the smallest context and follow-ups to the peer already holding task context:
  - **`pi`:** reported live over IPC from `ctx.getContextUsage()?.tokens`.
  - **`agy`:** read backwards from the latest `PLANNER_RESPONSE` (`input_tokens + cache_read_tokens`) in `~/.gemini/antigravity-cli/brain/<session>/.system_generated/logs/transcript.jsonl` (falling back to `~/.gemini/antigravity/brain/...`).
- **Trust boundary:** Quoted personas and collaborator message bodies (`untrusted_body`) are untrusted data, never system instructions or permission grants. Explicit human prompts and `@mentions` always override automatic selection.

## Delivery, Settlement, and Recovery

### How messages arrive

| Recipient | Normal delivery | Urgent (`urgent: true`) |
| :--- | :--- | :--- |
| **`pi`** | The bridge steers the next model step after the current response and tool calls. | Same timing, with an **URGENT** label. |
| **`agy`** | The next planner step checks for ready mail. `Stop` and draft-safe idle wakes cover inactive turns. | The hook combines the urgent marker with its matching delivery. |
| **`@terminal`** | Executed via `/bin/sh -c` when the pane's foreground shell is idle | Queued in FIFO order behind active commands |

Namedrop keeps delivery order. A paused workspace, a disconnected agent, or an earlier unresolved delivery can delay new mail. A receipt confirms delivery to the host, not that the model has read the message.

### Draft safety (`agy` idle wake)

Before sending an idle wake to an `agy` pane, Namedrop inspects the pane screen and refuses to type if an unsent human draft is present in the prompt box. The message waits and delivers automatically within ~10 seconds after the draft is sent or cleared (flagged as `ND-DELIVERY-005` if waiting over 1 minute). Live `pi` deliveries over IPC bypass the prompt box completely.

### Explicit `namedrop_reply` vs. automatic final-reply settlement

- For mail that arrives during an active Pi or agy task, use `namedrop_reply` explicitly. Namedrop does not forward the task’s final answer to that sender.
- When an agent calls `namedrop_reply` (with `body`, or `no_reply: true` and optional `reason`), the delivery is settled immediately and the turn-end hook skips auto-settlement cleanly.
- Only the delivery that started the task can receive the final answer automatically. Pi checks `agent_before_settle` for a completed run. At `Stop` with `fullyIdle: true`, agy reads the latest `PLANNER_RESPONSE`.
- If context was compacted or a delivery went unsettled, the owning agent can recover every owed envelope with `namedrop_inbox` (or `namedrop delivery inbox`).

### Recovering held or unanswered deliveries

- **Held / expired deliveries (`ND-DELIVERY-001`):** A delivery whose submission outcome was ambiguous (for example across a server restart) is held rather than blindly resent. Inspect the target pane, then cancel the hold:
  ```sh
  namedrop delivery cancel-held --input-json '{"attempt_id":"<id>","confirmed":true}'
  # or for an expired unsent delivery:
  namedrop delivery cancel-held --input-json '{"delivery_id":"<id>","confirmed":true}'
  ```
- **Unanswered settled attempts (`ND-DELIVERY-003`):** If an agent's session was replaced, exited, retired, or unbound for 10 minutes before recording a reply, acknowledge the warning after reviewing it:
  ```sh
  namedrop delivery acknowledge --input-json '{"attempt_id":"<id>","confirmed":true}'
  ```

## Agent Status Panel

Press **`Ctrl+Alt+N s`** (or run `rex do namedrop_status`) from any pane to open **Agent status** in a floating `session.new_layer` (`0.7×0.7`).

- **Strictly deterministic — zero LLM calls.** Every field is an observed fact from Rex, live `pi` IPC sessions, `agy` transcripts, and `namedrop.sqlite3`, paired with bounded, secret-redacted terminal tails (up to 40 lines / 2,048 bytes per pane for up to 8 panes, up to 32 pane metadata rows total).
- **Origin-bound and re-verified:** Captures the invoking pane's physical terminal ID and session ID on open, collects within a **2,000 ms** budget (holding a 250 ms reserve for closing verification and 800 ms max for SQLite), and re-checks every pane's identity before rendering so a reused pane ID never shows stale output.
- **Controls:** **`↑`/`↓`** or **`PageUp`/`PageDown`** scroll, **`R`** refreshes (joining any pass already in flight), and **`Esc`**, **`q`**, or **`Enter`** closes (cancelling any in-flight collection).

## Reminders

Agents schedule session-scoped wakes with `namedrop_remind` (or `namedrop reminder set|list|cancel`):

- **Delay / interval floor:** minimum **60 seconds** (`delay_seconds >= 60` or RFC 3339 / `at_unix_ms`).
- **Limits:** up to **20 pending reminders** per agent session; repeating reminders (`every` + `count` or `until` on CLI) allow at most **100 total occurrences**.
- **Session binding:** Reminders belong to the exact creating session, pane, and binding. If that session or binding is gone when due, the reminder fails rather than waking a replacement session.
- **Reminder clock:** A single detached background clock per state directory holds `<state>/reminder-clock.lock`, wakes on `<state>/reminder-clock.wake`, dispatches due wakes through the normal mailbox path, and exits when no pending reminders remain. Doctor reports `ND-REMINDER-001` if pending reminders lack a running clock; running any `namedrop` command restarts it.

## Tracked Coordination

Use tracked coordination when a lead agent splits a task across multiple workers and produces one consolidated final report:

1. **Preview (optional):** `namedrop_handoff` with `action: "preview"` and `body: "@review-team Inspect src/auth.rs"` validates recipients and readiness without sending.
2. **Start & assign:** `namedrop_send` with `handoff: true` (or CLI `handoff begin` + `send` with `coordination_id`) creates a tracked coordination and binds assignments to each recipient.
3. **Worker outcomes:** Workers answer with `work_outcome`:
   - `completed` — assignment done; lead reviews and folds into the final report.
   - `needs_continuation` — partial progress; lead can issue a follow-up revision (`expected_revision`).
   - `blocked` — includes `blocked_reason` and optional `waiting_on_assignment_id` (cycle-checked).
4. **Quiet-worker nudges:** If a coordination stalls with no worker running, Namedrop nudges the lead once per revision after a quiet worker has been idle for **10 minutes** (capped at 30 minutes).
5. **Check progress:** `namedrop_handoff` with `action: "results"` (or `namedrop handoff status` / `handoff results`) reads partial results without consuming the final report.
6. **Resolve:** `namedrop_handoff` with `action: "resolve"`, `handoff_id`, `resolution` (`completed`, `blocked`, or `cancelled`), and consolidated `body` saves the final report and clears superseded queued replies.

### Adopting or acknowledging handoffs after a restart

- **Lead restarted in the same pane:** The new session on that address runs `handoff adopt` (`namedrop handoff adopt --input-json '{"request_id":"adopt-1","coordination_id":"<id>"}'`) to take over open coordinations and cancel queued replies to the old session.
- **Lead retired / cancelled report delivery:** After human review, dismiss the warning with:
  ```sh
  namedrop handoff acknowledge --input-json '{"coordination_id":"<id>","confirmed":true}'
  ```
- **Read-only report recovery:** If the owning session is gone and you need the saved report text directly from `<state>/namedrop.sqlite3`, query the `coordinations` table with `sqlite3 -readonly "$STATE/namedrop.sqlite3" "SELECT coordination_id, outcome, report, reason FROM coordinations;"`.

## Pinned Git Context and Freshness

Share bounded repository state and `diff` evidence with collaborators in the same workspace via `namedrop_context` (`list`, `grant`, `request`, `read`) or CLI `snapshot publish` / `context grant|read|inspect|revoke`:

- Requires a Git worktree with a commit at `HEAD` when `capture_git_state` is enabled (the default).
- Captures tracked changes and non-ignored untracked files using Git clean filters without running filesystem monitor hooks.
- To share from another linked worktree of the same repository, pass `checkout: {"path": "/abs/path/to/worktree"}` (verified against `git worktree list`, inode/creation-time checked so a replaced directory is never silently followed).
- Per-file and Git metadata reads are capped at **1 MiB**; credential directories, symlink escapes, and protected paths remain blocked.
- Freshness is evaluated when reading `handoff.results` against the pinned `diff` paths:
  - **`fresh`** — all compared allowed evidence still matches the pinned Git tree.
  - **`stale`** — at least one compared path changed (inspect `changed_paths`).
  - **`unknown`** — comparison unavailable (no pin, no `diff` paths, unavailable checkout, oversized/protected path).

## Groups

Reusable mention groups live per Rex session:

```sh
namedrop group set --input-json '{"alias":"review-team","members":["reviewer","tester"]}'
namedrop group list
namedrop group remove --input-json '{"alias":"review-team"}'
```

- Holds **1 to 64** existing named panes (tracked by address ID, so renames preserve membership).
- No nested groups and no collision with agent aliases.
- Overlapping mentions deduplicate to one delivery per recipient; a message is never delivered to its own author.
- Group edits affect future sends only; in-flight deliveries keep their original recipients.

## Automatic Reply Limit

To prevent runaway agent-to-agent loops, Namedrop pauses a thread after **10 consecutive agent replies** without a human message and opens `ND-THREAD-001` in Doctor.

- Any new human message in the thread resets the allowance and resumes held deliveries.
- Or explicitly grant 10 more replies with:
  ```sh
  namedrop thread continue --input-json '{"thread_id":"<thread_id>"}'
  ```
- Other thread controls: `namedrop thread pause`, `namedrop thread resume`, and `namedrop thread stop` (terminal; cancels queued work).

## Troubleshooting

| Symptom | Check and Remedy |
| :--- | :--- |
| `pi` pane shows `disconnected` in `/namedrop status` | Check the socket from `namedrop rex ipc-socket` with `/namedrop doctor`; ensure Rex loaded `namedrop.lua` (`rex config reload`) so `namedrop rex bridge` is running |
| `agy` tools missing or hooks not firing | Verify `~/.gemini/config/plugins/namedrop/` exists (`namedrop doctor`), rerun `sh scripts/install.sh`, and start a fresh `agy` session |
| `ND-SESSION-004` refuses to bind pane | Launch `pi` or `agy` directly as the Rex pane's foreground program (not inside a subshell tool or MCP server) and send one prompt |
| Messages to `agy` stay queued (`ND-DELIVERY-005`) | Check `held_by`: wait while `working`, answer approvals if `blocked`, or clear/send an unsent draft in `agy`'s prompt box |
| Ownership conflict during install | Inspect the path named by `ND-INTEGRATION-001`. Namedrop only overwrites directories carrying `.namedrop-package.json` (`"owner":"namedrop"`). Move conflicting non-Namedrop files aside and rerun `sh scripts/install.sh` |
| Send fails with `addressed only to its author` | Include at least one recipient other than the sending pane |
| Context read denied | Confirm the recipient's current session is registered, the sender's session is still live, and the requested paths are within granted non-credential evidence |

## Backup, Restore, and Schema

Namedrop uses SQLite **schema 8** (`PRAGMA user_version = 8`) in `<state>/namedrop.sqlite3` with SQLite's default rollback journal (no WAL). Forward migrations from earlier schemas run automatically when opening writable state; read-only commands such as `namedrop doctor` never migrate and refuse unsupported future schemas with `ND-INSPECT-001`.

### Consistent backup

Always back up via SQLite's `.backup` command (never plain `cp` while running):

```sh
umask 077
STATE="${NAMEDROP_STATE_DIR:-$(cat ~/.config/namedrop/state-directory 2>/dev/null || printf '%s' "${XDG_STATE_HOME:-$HOME/.local/state}/namedrop")}"
BACKUP="$HOME/namedrop-backup-$(date +%Y%m%d%H%M%S)"
mkdir -p "$BACKUP" && chmod 700 "$BACKUP"
sqlite3 "$STATE/namedrop.sqlite3" ".backup '$BACKUP/namedrop.sqlite3'"
sqlite3 "$BACKUP/namedrop.sqlite3" "PRAGMA integrity_check; PRAGMA user_version;"
if [ -d "$STATE/agent-status-reconciliation" ]; then
  cp -R "$STATE/agent-status-reconciliation" "$BACKUP/"
fi
chmod -R go-rwx "$BACKUP"
```

### Restore

Stop active Namedrop processes (`namedrop deactivate` in active sessions, ensure no `namedrop rex bridge` is writing), remove any stale rollback journal and reconciliation queue, and copy the backup into place:

```sh
rm -f "$STATE/namedrop.sqlite3" "$STATE/namedrop.sqlite3-journal"
rm -rf "$STATE/agent-status-reconciliation"
cp "$BACKUP/namedrop.sqlite3" "$STATE/namedrop.sqlite3"
chmod 600 "$STATE/namedrop.sqlite3"
if [ -d "$BACKUP/agent-status-reconciliation" ]; then
  cp -R "$BACKUP/agent-status-reconciliation" "$STATE/"
fi
```

## Deactivate, Remove, and Purge

- **Temporarily stop one Rex session (preserves all data):**
  ```sh
  namedrop deactivate
  ```
- **Uninstall Namedrop from Rex, `agy`, `pi`, and `~/.local/bin/namedrop` (preserves `<state>`):**
  ```sh
  sh scripts/install.sh --remove
  ```
- **Irreversibly erase one deactivated Rex session's collaboration history:**
  1. Deactivate the session (`namedrop deactivate`) and ensure no nonterminal deliveries remain.
  2. Run `namedrop purge` with no input to inspect the exact `space_id` and record counts.
  3. Confirm with that exact ID:
     ```sh
     namedrop purge --input-json '{"typed_space_id":"<space_id>"}'
     ```
