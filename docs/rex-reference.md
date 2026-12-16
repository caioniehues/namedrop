# Namedrop on Rex Reference

Technical reference for Namedrop (`v2.0.0-rex.1`) on [Rex](https://www.superlogical.com/rex/docs) and Rex Rune with `pi` and `agy` (Antigravity CLI). For setup and daily usage, see [Run Namedrop on Rex](rex.md). For platform and protocol versions, see [Compatibility](compatibility.md).

## Terms

| Term | Meaning |
| :--- | :--- |
| **Rex session** | One Rex session, activated by Namedrop as one space. Mention names (`@alias`) are unique per Rex session |
| **Pane** | A Rex block (`block:<uuid>`). Namedrop's output refers to it as a Rex pane or block |
| **Layer** | A floating Rex layer opened via `session.new_layer` (used for Agent status, Namedrop Doctor, and fallback TUI screens) |
| **Module** | `namedrop.lua`, the managed Lua module loaded from Rex's `init.lua` that defines Namedrop's key mode, native modals, and palette actions |
| **Bridge** | `namedrop rex bridge`, one long-lived background process per Rex server. It consumes Rex's event stream, retires names of closed panes, drives mailbox dispatch, and hosts `<state>/ipc-<endpoint>.sock` |
| **IPC socket** | `<state>/ipc-<endpoint>.sock` (Unix domain socket, mode `0600`), the NDJSON transport connecting live `pi` extensions to `namedrop rex bridge` |
| **MCP server** | `namedrop mcp`, the built-in zero-dependency JSON-RPC 2.0 stdio MCP server (`2024-11-05`) used by `agy` |

## Installer and CLI

### `scripts/install.sh`

```text
sh scripts/install.sh [--print-config] [--remove] [--yes]
```

| Option | Effect |
| :--- | :--- |
| *(none)* | Builds the release binary (`cargo build --release`), copies it atomically to `~/.local/bin/namedrop`, and runs `namedrop install --input-json '{"confirmed":true}'` |
| `--print-config` | Installs all components without editing `init.lua`, printing the `pcall(require, "namedrop");` line and target path instead |
| `--remove` | Runs `namedrop install --remove --input-json '{"confirmed":true}'` and removes `~/.local/bin/namedrop` while preserving the state directory |
| `--yes` | Accepted for non-interactive compatibility |
| `-h`, `--help` | Prints usage and exits `0` |

Exit codes: `0` success, `64` unknown argument, `69` missing/non-absolute `HOME`, missing `cargo`, or missing binary during `--remove`.

### `namedrop install`

| Command | Effect |
| :--- | :--- |
| `namedrop install --input-json '{"confirmed":true}'` | Installs or refreshes the Rex module, `init.lua` require line, `agy` plugin, `pi` extension, shell command (when run outside `~/.local/bin/namedrop`), and install records. Without `confirmed: true`, lists every target and changes nothing |
| `namedrop install --print-config --input-json '{"confirmed":true}'` | Same as above, without editing `init.lua` |
| `namedrop install --remove --input-json '{"confirmed":true}'` | Removes the managed Rex module, inserted `init.lua` line, `rex.json`, owned `agy` plugin and `pi` extension, shell launcher (if managed wrapper), and install record. Preserves `<state>` |

Helper introspection flags:
- `namedrop --install-preview` — read-only JSON preview of the detected Rex server, config/module paths, and install targets (writes nothing, takes no lock).
- `namedrop --capabilities` — prints `{"rex_ui":1}`.

## What the Install Writes

A confirmed install manages 4 components plus per-user registration files:

| Component | Default Path | Details |
| :--- | :--- | :--- |
| **1. CLI binary / launcher** | `~/.local/bin/namedrop` | Release binary copied by `scripts/install.sh`. If `namedrop install` is invoked from another executable path, writes a managed wrapper (`# Managed by Namedrop: shell command.`) and adds an idempotent `# Namedrop CLI` PATH block to `.zshrc` (zsh, when `ZDOTDIR` is inside `$HOME`) or `.bashrc` + login profile (bash) |
| **2. Rex module & config** | `<rex-config>/namedrop.lua` & `<rex-config>/init.lua` | Default `~/.config/rex/` (or `$XDG_CONFIG_HOME/rex`, or the directory reported by `client.keymap` when Rex is running). `namedrop.lua` is mode `0600` with managed header `-- Managed by Namedrop. \`namedrop install\` rewrites this file, so edits here are lost.`. Prepends `pcall(require, "namedrop");` as line 1 of `init.lua` after saving a timestamped `init.lua.namedrop-<UTC>.bak` backup (only the newest backup is kept) |
| **3. `agy` plugin** | `~/.gemini/config/plugins/namedrop/` | Overridable via `AGY_CONFIG_DIR` or `GEMINI_CONFIG_DIR`. Contains `.namedrop-package.json`, `plugin.json`, `mcp_config.json`, `hooks.json`, `rules/AGENTS.md`, `skills/namedrop/SKILL.md` |
| **4. `pi` extension** | `~/.pi/agent/extensions/namedrop/` | Overridable via `PI_CODING_AGENT_DIR` or `PI_AGENT_DIR`. Contains `.namedrop-package.json`, `package.json`, `index.ts`, `ipc-client.ts`, `tools.ts`, `SKILL.md`, `tool.json`, and `scripts/{session-start,user-prompt-submit,stop}` (mode `0700`) |
| **Install records** | `~/.config/namedrop/` | `state-directory` (absolute state path), `rex.json` (server, config, module, launcher, state, line status), and `packages.lock`. Always under `$HOME/.config/namedrop/` (ignores `XDG_CONFIG_HOME`) |

### `init.lua` safety rules

- Before editing `init.lua`, when Rex is running, Namedrop calls `server.config_reload` on the unedited file; if Rex reports config errors, installation aborts without editing `init.lua`.
- Namedrop edits `init.lua` only when it is a regular file or does not exist yet, and never re-inserts a line the user previously removed (in which case it reports `line: "removed"` and prints manual instructions).
- If `server.config_reload` rejects the edited file, Namedrop restores `init.lua` byte-for-byte from its backup and reloads again.
- Removal deletes line 1 of `init.lua` only when `line == "inserted"` and line 1 is byte-identical to `pcall(require, "namedrop");`, and deletes `namedrop.lua` only when line 1 matches the managed header.

## Palette Actions and Key Mode

`namedrop.lua` registers an exclusive one-shot Rex key mode:

```lua
rex.mode("namedrop", { exclusive = true })
rex.bind("ctrl+alt+n", "client.mode.enter", { name = "namedrop", once = true })
```

All 11 actions live in the **`Namedrop`** category of Rex's command palette:

| Palette Title | Rex Action | Key (`Ctrl+Alt+N` then…) | Implementation |
| :--- | :--- | :--- | :--- |
| Activate Namedrop | `namedrop_activate` | *(none)* | CLI `namedrop rex action activate`; activates the Rex session and opens Doctor |
| Name this pane | `namedrop_name` | `i` (`namedrop/i`) | Native `rex.ui.input` (+ `rex.ui.pick` if pane type uncertain); syncs `session.set_block_label` to `@alias`. Falls back to floating layer if `rex.ui` unavailable |
| Manage Namedrop names and agents | `namedrop_manage` | `m` (`namedrop/m`) | Native `rex.ui.pick` / `rex.ui.input` (rename + label sync, edit persona, enable/disable delivery, jump via `session.focus_block`, remove + clear label). Falls back to floating layer if `rex.ui` unavailable |
| Agent status | `namedrop_status` | `s` (`namedrop/s`) | Floating `session.new_layer` (`0.7×0.7`) deterministic status readout |
| Namedrop Doctor | `namedrop_doctor` | `h` (`namedrop/h`) | Floating `session.new_layer` (`0.6×0.6`) health report |
| Jump to agent | `namedrop_jump` | `j` (`namedrop/j`) | Cross-session `rex.ui.pick` over all activated Rex sessions; focuses block via `session.focus_block` |
| Spawn named agent | `namedrop_spawn` | `a` (`namedrop/a`) | 3-step `rex.ui.pick`/`rex.ui.input` wizard (`pi`/`agy`/`terminal` → split right / split down / new tab → alias + optional persona); spawns via `session.new_split` or `session.new_window`, binds alias, and syncs block label |
| Pause Namedrop | `namedrop_pause` | *(none)* | CLI `namedrop rex action pause` (`worktree.pause`) |
| Resume Namedrop | `namedrop_resume` | *(none)* | CLI `namedrop rex action resume` (`worktree.resume`) |
| Deactivate Namedrop | `namedrop_deactivate` | *(none)* | CLI `namedrop rex action deactivate` (preserves state) |
| About Namedrop | `namedrop_about` | *(none)* | In-Lua inspection returning `{ module, launcher, state, env }` (`HOME`, `XDG_CONFIG_HOME`, `XDG_STATE_HOME`, `XDG_RUNTIME_DIR`, `REX_SERVER`) for `ND-REX-001` confirmation |

Additional module behavior:
- **Non-destructive keybindings:** `is_key_unbound` checks `rex.bindings` before binding `ctrl+alt+n` or any `namedrop/<key>`. Bindings added after `pcall(require, "namedrop");` in `init.lua` override Namedrop's bindings.
- **Direct invocation:** run `rex do namedrop_<name>` in any Rex pane (for example `rex do namedrop_doctor`).
- **Bridge auto-start:** on load, `namedrop.lua` starts `namedrop rex ensure --from-server` detached (accepted only when the Unix socket peer PID equals the process's parent PID).
- **Action timeout:** CLI-backed actions enforce a 25-second timeout (`<title> did not finish within 25 s, so Rex stopped it.`).
- **Missing pane / launcher errors:** actions invoked without a pane report `Run this from a Rex pane`; a missing binary reports `Namedrop's launcher <path> is missing. Run sh scripts/install.sh again.`.

## Settings

Optional configuration lives at `~/.config/namedrop/settings.json` (always under `$HOME/.config/namedrop/`):

| Key | Type | Default | Effect |
| :--- | :--- | :--- | :--- |
| `pi_command` | `string[]` (non-empty) | `["pi"]` | Command + arguments spawned when choosing **pi** in **Spawn named agent** (`Ctrl+Alt+N a`) |
| `agy_command` | `string[]` (non-empty) | `["agy"]` | Command + arguments spawned when choosing **Antigravity (agy)** in **Spawn named agent** (`Ctrl+Alt+N a`) |

Example:

```json
{
  "pi_command": ["pi", "--profile", "work"],
  "agy_command": ["agy", "--mode", "auto"]
}
```

## `pi` Extension IPC Protocol

Run `namedrop rex ipc-socket` to find the socket for this Rex server.
If the state path exceeds the Unix socket limit, Namedrop uses a private directory under `/tmp`.
The fallback name includes hashes of both the state path and the Rex endpoint.

The native `pi` extension (`integrations/pi-extension/`) communicates with `namedrop rex bridge` over `<state>/ipc-<endpoint>.sock` using line-delimited JSON (NDJSON, max 1 MiB per line):

### Client → Bridge requests

| `type` | Purpose |
| :--- | :--- |
| `hello` | Registers `{ runtime: "pi", session_id, rex_block, rex_session?, cwd, model?, state, context_tokens? }`. Auto-activates the Rex session if new, records live session observation, and returns `{ alias, space_id, policy, pending }` |
| `state_update` | Reports `{ state: "idle" \| "working", model?, context_tokens? }` on `agent_start`, `turn_end`, and `agent_end` |
| `delivery_ack` | Confirms `{ attempt_id, accepted, error? }` after `pi.sendMessage` accepts or rejects a pushed delivery (2s server ack window) |
| `prompt_intercept` | Evaluates interactive column-0 `@mention` / `#session @mention` text in `input`; routes directly and returns `{ handled, summary?, error? }` |
| `before_turn` | Called in `before_agent_start`; returns once-per-session `policy` and unseen `roster_delta` |
| `auto_settle` | Called in `agent_before_settle`; settles an armed claim or the exact matching open `attempt_id` (falling back to a sole outstanding delivery only when no ID is supplied) from `final_text` unless `explicit_settled: true` |
| `tool` | Invokes any of the 8 unified `namedrop_*` tools on behalf of the connected session |
| `dispatch_to_pi` | Internal bridge/mailbox-worker RPC pushing a delivery to a live connected `pi` pane |
| `live_sessions` | Internal query returning live connected sessions (`model`, `context_tokens`, `state`) for roster and Agent status |

### Bridge → Client push events

| `event` | Action in `pi` |
| :--- | :--- |
| `push_delivery` | Calls `pi.sendMessage({ customType: "namedrop", content: envelope, display: true, details }, { triggerTurn: true, deliverAs: urgent \|\| mode === "steer" ? "steer" : "followUp" })` and replies with `delivery_ack` |
| `alias_changed` | Updates footer badge via `ctx.ui.setStatus("namedrop", ...)` (`@alias` or `@alias (N)`) |

### `pi` Slash Commands

Registered as `/namedrop` and `/nd`:
- `/namedrop status` — connection state, alias, pending count, `REX_BLOCK` / `REX_SESSION`, space, and socket path
- `/namedrop roster` — calls `namedrop_roster`
- `/namedrop name <alias> [persona]` — calls `namedrop_name` and updates the footer badge
- `/namedrop inbox [--all | --settled]` — calls `namedrop_inbox`
- `/namedrop doctor` — checks `REX_BLOCK`, socket presence, IPC round-trip latency, and runs `namedrop doctor`

## `agy` Plugin (MCP and Hooks)

Installed to `~/.gemini/config/plugins/namedrop/`:

- **`mcp_config.json`** configures `namedrop mcp` with `NAMEDROP_STATE_DIR` baked in. `namedrop mcp` speaks JSON-RPC 2.0 / MCP `2024-11-05` (`initialize`, `ping`, `tools/list`, `tools/call`) on stdin/stdout and binds `ANTIGRAVITY_CONVERSATION_ID` + `$REX_BLOCK` automatically.
- **`hooks.json`** registers three strict protojson camelCase command hooks (setting `NAMEDROP_HOOK_RUNTIME=agy` and `--state-directory`):
  - **`SessionStart`** (`namedrop hook agy session-start`, 10s timeout) — binds session + block, clears shown-roster cache, returns `{}` or `{"injectSteps": [{"systemMessage": {"systemMessage": "..."}}]}` with session policy and owed deliveries.
  - **`PreInvocation`** (`namedrop hook agy pre-invocation`, 10s timeout):
    - On `invocationNum == 0`: intercepts column-0 `@mentions` with `{"terminationBehavior": "terminate", "injectSteps": [{"systemMessage": {"systemMessage": "", "metadata": {"user_markdown": "..."}}}]}`; otherwise injects trusted delivery context, unseen roster delta, and any urgent steers.
    - On `invocationNum > 0`: never intercepts `lastUserInput`; atomically drains `<state>/urgent/<session>.jsonl` and injects mid-turn urgent steers via `injectSteps`.
  - **`Stop`** (`NAMEDROP_REX_TIMEOUT_MS=250 namedrop hook agy stop`, 2s timeout) — returns `{}` unless `fullyIdle == true`; reads the latest `PLANNER_RESPONSE` from `transcriptPath` (backwards chunked scan up to 8 MiB, stopping at `USER_INPUT`, refusing symlinks via `O_NOFOLLOW`), auto-settles any armed delivery not already settled by `namedrop_reply`, then leases/acknowledges ready queued mail and returns `{"decision": "continue", "reason": "<trusted envelope>"}` (zero PTY interaction).
- **Idle wake:** when an `agy` pane is idle outside a turn, mailbox dispatch verifies the prompt box has no unsent user draft and submits a pointer wake atomically via Rex rev 20–41 `com.superlogical.terminal.input`.

## Unified 8-Tool Surface

Identical tool names across both `pi` (via IPC) and `agy` (via `namedrop mcp`):

| Tool | Inputs | Behavior |
| :--- | :--- | :--- |
| `namedrop_roster` | `all_sessions?` (`boolean`, MCP) | Lists named panes, aliases, runtimes, personas, readiness, `context_tokens`, groups, and other Rex sessions |
| `namedrop_send` | `recipients` (`string[]`), `body` (`string`), `urgent?` (`boolean`), `context_refs?` (`string[]`), `handoff?` (`boolean` \| `string` on IPC) | Sends to `@alias`, `#session @alias`, `#all @alias`, `@group`, or `@terminal`. `urgent: true` steers live `pi` panes immediately and writes `<state>/urgent/<session>.jsonl` for active `agy` turns |
| `namedrop_reply` | `attempt_id` (`string`), `body?` (`string`), `no_reply?` (`boolean`), `reason?` (`string`) | Replies to or explicitly closes a delivery attempt (`no_reply: true`). Marks the turn settled so auto-settle skips cleanly |
| `namedrop_inbox` | `include_settled?` (`boolean`) | Lists queued, in-flight, and held deliveries plus open attention items for the current pane/session |
| `namedrop_name` | `alias` (`string`), `persona?` (`string`, `""` resets to Generic), `pane_id?` (`string`), `pane_type?` (`"agent"` \| `"terminal"`) | Names or renames the current (or target) Rex pane and updates persona/type |
| `namedrop_handoff` | `action` (`"preview"` \| `"results"` \| `"resolve"`, plus `"begin"`/`"status"`/`"adopt"` on IPC), `handoff_id?`, `body?`, `resolution?` (`"completed"` \| `"blocked"` \| `"cancelled"`) | Previews sends, reads tracked coordination results, and resolves coordinations with a final report |
| `namedrop_context` | `action` (`"list"` \| `"grant"` \| `"request"` \| `"read"`), `target?`, `paths?`, `grant_id?`, `attempt_id?` | Manages bounded pinned git context snapshots, grants, requests, and reads |
| `namedrop_remind` | `action` (`"set"` \| `"list"` \| `"cancel"`), `delay_seconds?` (`>= 60`), `at_unix_ms?`, `message?`, `reminder_id?`, `attempt_id?` | Schedules, lists, or cancels session-scoped reminders |

## Files in Config and State

### State directory resolution order

1. `--plugin-state <PATH>`
2. `$NAMEDROP_STATE_DIR` (if non-empty)
3. `~/.config/namedrop/state-directory` (if an absolute path)
4. `$XDG_STATE_HOME/namedrop` (if `XDG_STATE_HOME` is absolute)
5. `~/.local/state/namedrop`

### Files under `~/.config/namedrop/`

| File | Purpose |
| :--- | :--- |
| `state-directory` | Recorded absolute path of the active state directory |
| `rex.json` | Registered Rex server key, `init.lua` path, `namedrop.lua` path, launcher path, state path, and `line` state (`inserted`/`present`/`printed`/`removed`) |
| `settings.json` | Optional user settings (`pi_command`, `agy_command`) |
| `packages.lock` | Per-user file lock serializing installer and package refresh writers |

### Files under `<state>/`

| Path | Purpose |
| :--- | :--- |
| `namedrop.sqlite3` | Durable SQLite database (schema 8, rollback journal): spaces, pane addresses, bindings, messages, deliveries, coordinations, context grants, reminders |
| `ipc-<endpoint>.sock` | Local Unix-socket NDJSON server (mode `0600`) hosted by `namedrop rex bridge` for `pi`, one per Rex server (`namedrop rex ipc-socket` prints it) |
| `urgent/<session>.jsonl` | Per-session queue of mid-turn urgent interrupts drained by `agy`'s `PreInvocation` hook |
| `roster-shown/` | Per-session, per-pane memory of the last roster shown so subsequent turns inject diffs only |
| `rex-bridge/<sha256>.lock` | Per-endpoint singleton lock for `namedrop rex bridge` |
| `rex/servers/<sha256>.json` | Recorded Rex server `host_id` for resync detection |
| `agent-status-reconciliation/` | Per-space status event queue (`pending-*` and `rejected-*` markers) |
| `reminder-clock.lock`, `reminder-clock.wake` | Singleton lock and wake signal for the background reminder clock |

## Doctor Diagnostics

Run `namedrop doctor` (or press **`Ctrl+Alt+N h`**). Exit codes: `0` healthy, `1` needs attention, `2` unavailable. Doctor never mutates state.

| Code | Severity | Summary / Meaning | Repair |
| :--- | :--- | :--- | :--- |
| `ND-SETUP-001` | `blocked` | Namedrop is not active in this Rex session | Run **Activate Namedrop** or `namedrop activate --input-json '{"confirmed":true}'` |
| `ND-SETUP-002` | `blocked` | An open `pi` or `agy` pane has no mention name | Name the pane (`Ctrl+Alt+N i` or `namedrop name @alias`) |
| `ND-SETUP-003` | `blocked` | No supported agents (`pi` or `agy`) or named terminals are open in this Rex session | Start `pi` or `agy` in a Rex pane (`Ctrl+Alt+N a`) |
| `ND-REX-001` | `info` / `notice` | Rex module confirmation (`namedrop_about`, module/launcher/state paths, `init.lua` line, and keymap status) | If stale: `rex config reload`. If unconfirmed or line removed: restore `pcall(require, "namedrop");` or rerun `sh scripts/install.sh` |
| `ND-INSTALL-003` | `notice` | Rex module and shared agent packages point at different state directories | Run **Activate Namedrop** or `sh scripts/install.sh` to align them |
| `ND-INTEGRATION-001` | `broken` | The `pi` or `agy` integration package is missing, stale, or has an ownership/permission conflict | Resolve the reported path conflict and rerun `sh scripts/install.sh` or **Activate Namedrop** |
| `ND-INTEGRATION-002` | `notice` | `~/.config/namedrop/state-directory` names a different state directory than the installed hooks/MCP config bake | Run **Activate Namedrop** or `sh scripts/install.sh` to rewrite them together |
| `ND-INTEGRATION-003` | `blocked` | An installed hook wrapper sets no `NAMEDROP_HOOK_RUNTIME` | Run **Activate Namedrop** or `sh scripts/install.sh`, then restart the agent |
| `ND-SESSION-001` | `blocked` | `@alias` is not connected (agent restarted or has not completed setup) | Reconnect with `namedrop name @alias` in its pane |
| `ND-SESSION-002` | `blocked` | No session identity recorded yet for a `pi` or `agy` pane | Submit one prompt in that pane; if still missing, reactivate and restart the agent |
| `ND-SESSION-004` | `blocked` | Namedrop refused to bind the agent session in a Rex block (see refusal reasons below) | Start `pi` or `agy` as the block's foreground program, then send one prompt |
| `ND-ADDRESS-001` | `notice` | `@alias` has collaboration disabled | Enable via `Ctrl+Alt+N m` or `namedrop address enable` |
| `ND-ADDRESS-002` | `blocked` | Pane binding for a mention name is ambiguous | Rebind the mention name |
| `ND-TERMINAL-001` | `notice` | Named `@terminal` is waiting for its shell (occupied by another program or agent) | Return the pane to its shell prompt |
| `ND-SPACE-001` | `notice` | Namedrop is paused in this Rex session | Run **Resume Namedrop** (`namedrop space resume`) |
| `ND-DELIVERY-001` | `blocked` | A delivery has an uncertain result (held) or expired before dispatch | Inspect the target pane, then run `namedrop delivery cancel-held` with the reported `attempt_id` or `delivery_id` and `confirmed: true` |
| `ND-DELIVERY-002` | `blocked` | A delivery attempt attention item has an uncertain result | Review the delivery before cancelling |
| `ND-DELIVERY-003` | `blocked` | An agent response ended without a recorded reply or no-reply disposition | Answer from `namedrop_inbox` if the session is still live; once retired/replaced, clear with `namedrop delivery acknowledge` |
| `ND-DELIVERY-004` | `notice` | An agent answered in its terminal instead of through Namedrop | Review the saved answer |
| `ND-DELIVERY-005` | `info` / `notice` | A queued message has waited over 1 minute (`held_by`: `status`, `draft`, `prompt_box_unseen`, or `screen_unread`) | Wait if `working`, answer approval if `blocked`, or send/clear the unsent draft in `agy`'s prompt box |
| `ND-THREAD-001` | `notice` | Automatic Reply Limit (10 replies) paused a thread | Send a human message in the thread or run `namedrop thread continue --input-json '{"thread_id":"<id>"}'` |
| `ND-CONTEXT-001` | `notice` | Shared context grant failed | Ask the sender to fix the reported error and share context again |
| `ND-COORDINATION-001` | `blocked` | A tracked handoff needs attention | Inspect with `namedrop handoff results`, then resolve, adopt, or `handoff acknowledge` |
| `ND-REMINDER-001` | `blocked` | Pending reminders have no running reminder clock | Run any `namedrop` command to restart the clock |
| `ND-STATUS-001` | `notice` | Status worker has repeatedly failed on one event (set aside after 10 minutes) | Informational; recovers automatically once set aside |
| `ND-STATUS-002` | `info` | Status worker set aside a failing status event as `rejected-*` (shown for 7 days) | Informational; later status events re-check the pane |
| `ND-INSPECT-001` | `broken` | Namedrop could not inspect this Rex session safely (exit code `2`) | Check Rex socket connectivity, state permissions, and database schema version |

### `ND-SESSION-004` refusal reasons

When a pane's hook is refused during binding, `ND-SESSION-004` reports the exact cause:
- the hook's agent is not in the block's foreground process group, as for an agent run as a tool
- a program other than a shell runs between the block's program and the hook's agent, or the block's program is the agent's own executable, as for an agent an MCP server started
- the block's status record names another agent than the hook's wrapper
- the block's program or the hook's agent could not be read as a live process
- the block is already bound to its own program, and the hook ran in an agent behind it
- the hook could not prove which block it runs in
- the binding could not be written: `<error>`

## Control API and Notes

- **Control protocol:** `rex.control.v1` over local Unix socket, negotiating API revisions **12 through 41**. Namedrop verifies the socket peer PID matches `server.status`'s PID so forwarded sockets are never treated as local.
- **Atomic terminal input:** On Rex API revision **20 and newer** (including rev 41), Namedrop submits `agy` idle wakes and terminal commands atomically via `com.superlogical.terminal.input` (`{"parts": [{"paste": ...}, {"key": "enter"}]}`). On revisions 12–19, it falls back to guarded `block.event` paste + Enter.
- **Request timeout:** Default per-request Rex control timeout is 5 seconds (configurable up to 60 seconds via `NAMEDROP_REX_TIMEOUT_MS`).
- **Bridge liveness:** `namedrop rex bridge` reconnects with bounded backoff (100 ms → 5 s) and exits after 2 minutes of an unreachable server or immediately if its state directory lock is removed/replaced.
- **Startup event gap:** Rex can omit initial `block_created` events for a new session's first block; Namedrop discovers all panes directly on activation and `hello`.
- **Single-server scope:** `#session @alias` and `#all @alias` route across activated Rex sessions on the same local Rex server.
