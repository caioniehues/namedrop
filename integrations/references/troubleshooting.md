# Troubleshooting and Recovery

Diagnostic codes from `namedrop doctor`, human-confirmed recovery procedures, IPC/bridge and systemd checks, `agy` draft-hold handling, and Rex Rune keybinding verification.

## Running Doctor and Repair Boundaries

Run `namedrop doctor` (or `/namedrop doctor` in `pi`, or press **`Ctrl+Alt+N h`**). Exit codes: `0` healthy, `1` needs attention, `2` unavailable. Doctor never mutates state.

When assisting on Doctor output:
- **`repair.kind` = `product_action` or `agent_repair`:** Run the exact supplied `repair.command`, then re-run `namedrop doctor` to verify.
- **`repair.kind` = `human_decision`:** Change nothing. Explain what happened, what each option does and does not do, and recommend the next step. Never cancel a held delivery, continue/stop a thread, or clear attention without explicit human confirmation.

## Doctor `ND-*` Diagnostic Codes

| Code | Severity | Meaning | Repair |
| :--- | :--- | :--- | :--- |
| `ND-SETUP-001` | `blocked` | Namedrop is inactive in this Rex session. | Activate (`namedrop activate --input-json '{"confirmed":true}'`) or name a pane. |
| `ND-SETUP-002` | `blocked` | Open `pi` or `agy` pane has no mention name. | Name it (`namedrop name @alias` or `Ctrl+Alt+N i`). |
| `ND-SETUP-003` | `blocked` | No supported agents (`pi`/`agy`) or named terminals open. | Start `pi` or `agy` in a Rex pane (`Ctrl+Alt+N a`). |
| `ND-REX-001` | `info` / `notice` | Rex module confirmation (`namedrop_about`, paths, `init.lua` line, keymap status). | If `stale`: `rex config reload`. If line removed: add `pcall(require, "namedrop");` to `init.lua`. Otherwise rerun `sh scripts/install.sh`. |
| `ND-INSTALL-003` | `notice` | Rex module and shared agent packages point to different state dirs. | Run Activate Namedrop or `sh scripts/install.sh` to align them. |
| `ND-INTEGRATION-001` | `broken` | `pi` or `agy` package missing, stale, bad permissions, or ownership conflict (target lacks `.namedrop-package.json` with `"owner":"namedrop"`). | Resolve the reported path conflict, then reactivate or rerun `sh scripts/install.sh`. |
| `ND-INTEGRATION-002` | `notice` | `~/.config/namedrop/state-directory` differs from the state dir baked into hooks/MCP config. | Activate Namedrop or rerun `sh scripts/install.sh` to rewrite them together. |
| `ND-INTEGRATION-003` | `blocked` | Installed hook wrapper lacks `NAMEDROP_HOOK_RUNTIME`. | Activate Namedrop or rerun `sh scripts/install.sh`, then restart the agent. |
| `ND-SESSION-001` | `blocked` | `@alias` disconnected (agent restarted or unregistered). | Reconnect with `namedrop name @alias` in its pane. |
| `ND-SESSION-002` | `blocked` | No session identity recorded yet in `<state>/rex/sessions/` for a `pi`/`agy` pane. | For `pi`, verify `ipc-<endpoint>.sock` + live bridge (re-sends `hello` on reconnect). For `agy`, submit one prompt; if still missing, verify flat `hooks.json` via `namedrop install --yes` and restart `agy`. |
| `ND-SESSION-004` | `blocked` | Refused to bind agent session in a Rex block (see refusal causes below). | Launch `pi` or `agy` directly as the block's foreground program, then submit one prompt. |
| `ND-ADDRESS-001` | `notice` | `@alias` collaboration is disabled. | Enable via `Ctrl+Alt+N m` or `namedrop address enable --input-json '{"address_id":"<id>"}'`. |
| `ND-ADDRESS-002` | `blocked` | Mention name's pane binding is ambiguous. | Human decision: rebind the mention name (`address.bind`). |
| `ND-TERMINAL-001` | `notice` | `@terminal` shell is occupied by another program or agent. | Return that pane to its idle shell prompt. |
| `ND-SPACE-001` | `notice` | Namedrop is paused in this Rex session. | Resume via `namedrop space resume` (or palette **Resume Namedrop**). |
| `ND-DELIVERY-001` | `blocked` | Held uncertain attempt or expired unsent message blocks later mail. | Human decision: inspect target pane, then cancel with `delivery cancel-held` (`confirmed: true`). |
| `ND-DELIVERY-002` | `blocked` | Delivery attempt attention item has an uncertain result. | Human decision: review the delivery before cancelling. |
| `ND-DELIVERY-003` | `blocked` | Agent turn ended without a recorded reply or no-reply disposition. | Live session: answer from `namedrop_inbox`. Retired/replaced/unbound 10 min: human-confirmed `delivery acknowledge`. |
| `ND-DELIVERY-004` | `notice` | Agent answered in its terminal instead of through Namedrop. | Human decision: review the saved terminal answer. |
| `ND-DELIVERY-005` | `info` / `notice` | Queued message waited > 1 min (`held_by`: `status`, `draft`, `prompt_box_unseen`, or `screen_unread`). | Wait if `working`; answer prompt if `blocked`; send or clear unsent draft in `agy`'s prompt box. |
| `ND-THREAD-001` | `notice` | Automatic Reply Limit (10 consecutive agent replies) paused thread. | Human sends a message in the thread, or run `namedrop thread continue`. |
| `ND-CONTEXT-001` | `notice` | Shared context grant failed. | Ask the sender to fix the reported error and share context again. |
| `ND-COORDINATION-001` | `blocked` | Tracked handoff needs attention. | Inspect `handoff.results`; resolve, adopt, or clear with human-confirmed `handoff acknowledge`. |
| `ND-REMINDER-001` | `blocked` | Pending reminders have no running reminder clock. | Run any `namedrop` command to restart the clock. |
| `ND-STATUS-001` | `notice` | Detached status worker repeatedly failed on one event (sets aside after 10 min). | Informational; recovers automatically once set aside. Report persistent errors. |
| `ND-STATUS-002` | `info` | Status worker moved a failing event to `rejected-*` (shown 7 days). | Informational; later status events re-check the pane automatically. |
| `ND-INSPECT-001` | `broken` | Cannot inspect Rex session safely (exit code `2`). | Check Rex socket connectivity, systemd peer check, state permissions, and SQLite schema version. |

### `ND-SESSION-004` refusal causes

- `NotInGroup` — hook's agent is not in the block's foreground process group (e.g. run as a tool).
- `Launcher` — a non-shell program sits between the block and the agent (e.g. spawned by an MCP server).
- `Runtime` — block's status record names a different runtime than the hook wrapper.
- `NotAlive` — block's program or hook's agent could not be read as a live process.
- `AlreadyBound` — block is already bound to its foreground program; hook fired in an agent behind it.
- `NoCaller` — hook could not prove which Rex block it runs in.
- `Io` — binding file could not be written.

## Held Deliveries and Unanswered Attempts

Obtain explicit human confirmation before running any command below:

```sh
# Cancel a held attempt with uncertain outcome (never retries, retracts work, or stops agents):
namedrop delivery cancel-held --input-json '{"attempt_id":"<attempt_id>","confirmed":true}'

# Cancel an expired unsent queued delivery:
namedrop delivery cancel-held --input-json '{"delivery_id":"<delivery_id>","confirmed":true}'

# Clear ND-DELIVERY-003 after reviewing an attempt whose session was retired or replaced:
namedrop delivery acknowledge --input-json '{"attempt_id":"<attempt_id>","confirmed":true}'

# Clear ND-COORDINATION-001 after reviewing a resolved/cancelled coordination warning:
namedrop handoff acknowledge --input-json '{"coordination_id":"<coordination_id>","confirmed":true}'
```

## Automatic Reply Limit (`ND-THREAD-001`)

Threads pause after **10 consecutive agent replies** without a human message. Resume by having the human send a message in the thread, or run:

```sh
namedrop thread continue --input-json '{"thread_id":"<thread_id>"}'
```

Additional thread controls: `namedrop thread pause`, `namedrop thread resume`, and `namedrop thread stop` (terminal; cancels queued deliveries).

## IPC Socket, Bridge, and Systemd Socket Checks

1. **`pi` shows `disconnected` in `/namedrop status`:**
   - Run `/namedrop doctor` inside `pi` to verify `REX_BLOCK`, `<state>/ipc-<endpoint>.sock` presence, and IPC round-trip latency.
   - Verify the socket exists at `<state>/ipc-<endpoint>.sock` (mode `0600`; `namedrop rex ipc-socket` prints the exact path for this pane's Rex server).
   - `namedrop rex bridge` starts automatically when Rex loads `namedrop.lua` (`namedrop rex ensure --from-server`) or from inside a Rex pane (`namedrop rex ensure`), and exits after 2 minutes if the Rex server disappears or `<state>/rex-bridge/<sha256>.lock` is removed.
   - On Linux, verify the running bridge is not pinned to a `(deleted)` executable (`readlink -f /proc/<pid>/exe`) with undrained `pending-*` files under `<state>/agent-status-reconciliation/`. Running `namedrop install --yes` (or `sh scripts/install.sh`) restarts a stale bridge automatically.
2. **Linux systemd socket activation (`ND-INSPECT-001`):**
   - Namedrop verifies the Rex Unix socket's `SO_PEERCRED` PID matches `server.status`'s PID so forwarded sockets are rejected.
   - On Linux with systemd socket activation, Namedrop accepts `rex server run` when `SO_PEERCRED` belongs to `systemd` (`/proc/<peer>/comm == "systemd"`), `rex`'s PPID equals `<peer>`, and both share the same local UID.
   - If `ND-INSPECT-001` reports a peer mismatch, verify `systemctl --user status rex.socket rex.service` and confirm `REX_SERVER` points at the local Unix socket (not an SSH/socat tunnel).

## `agy` Draft-Hold and Hook Verification

- **Draft-hold (`ND-DELIVERY-005`, `held_by: "draft"`):** Before waking an idle `agy` pane via `com.superlogical.terminal.input`, Namedrop checks the screen and holds the wake if an unsent human draft is in the prompt box. Send or clear the draft; queued mail delivers automatically within ~10 seconds.
- **Fresh-session hook verification:** `namedrop doctor` reports `hook_verification: "unverified"` because hooks load only when a session starts. After installing or upgrading, open a fresh `pi` or `agy` session and verify one live `@alias` send and reply.
- **`agy` hook silent drops:** `agy` requires flat handler arrays under a named hook spec (e.g. `{"namedrop": {"SessionStart": [{"type":"command",...}], "PreInvocation": [...], "Stop": [...]}}`) and discards hook output on any non-camelCase key or extra stdout. Confirm `~/.gemini/config/plugins/namedrop/hooks.json` matches this flat schema and points at the installed binary/state dir (`namedrop install --yes`), then test `namedrop hook agy session-start` emits clean JSON.

## Rex Rune `Ctrl+Alt+N` Verification

Namedrop registers an exclusive one-shot key mode `namedrop` on `ctrl+alt+n` with single-key bindings `i` (name), `m` (manage), `s` (status), `h` (doctor), `j` (jump), and `a` (spawn).

1. Confirm `pcall(require, "namedrop");` sits on its own line in `~/.config/rex/init.lua` (line 1 by default).
2. Run `rex config check && rex config reload`, then `namedrop doctor` and inspect `ND-REX-001`:
   - Check each key's status (`in effect`, `shadowed`, or `not bound to Namedrop`).
   - Namedrop binds only unbound keys; bindings placed *after* `pcall(require, "namedrop");` in `init.lua` override `ctrl+alt+n` and `namedrop/*`.
3. Verify actions directly without keybindings via `rex do namedrop_doctor` or `rex do namedrop_status`.
