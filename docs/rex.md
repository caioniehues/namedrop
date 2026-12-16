# Run Namedrop on Rex and Rex Rune

This guide installs Namedrop (`v2.0.0-rex.1`) for [Rex](https://www.superlogical.com/rex/docs) and Rex Rune, connects `pi`, `agy` (Antigravity CLI), and terminal panes, and covers the key mode, modals, settings, updates, troubleshooting, and removal.

For a 1-page cheat sheet of keys, addressing, tools, and skills, see [Quick Reference](quick-reference.md). For exact paths, schemas, IPC/MCP details, and every Doctor diagnostic code, see [Namedrop on Rex Reference](rex-reference.md). For day-to-day collaboration workflows (handoffs, pinned git context, groups, reminders, backups), see [Operations and Recovery](operations.md).

## Install

### Prerequisites

- macOS on Apple silicon (`aarch64`) or Linux on `x86_64` or `aarch64` with glibc.
- Rex / Rex Rune (control protocol `rex.control.v1`, API revisions 12–41; revision 20+ recommended for atomic `com.superlogical.terminal.input`, and Rex Rune UI APIs for native modals).
- Rust 1.97 or newer (`cargo`) and a C compiler (`cc`, for bundled SQLite) to build from source.
- `pi`, `agy` (Antigravity CLI), or both.

### Build and install all 4 components

```sh
git clone https://github.com/caioniehues/namedrop.git
cd namedrop
sh scripts/install.sh
```

`scripts/install.sh` builds the release binary, installs it to `~/.local/bin/namedrop`, and runs `namedrop install --input-json '{"confirmed":true}'`, which idempotently registers all 4 components:

1. **CLI binary:** `~/.local/bin/namedrop`
2. **Rex module & config:** `namedrop.lua` beside Rex's `init.lua` (default `~/.config/rex/namedrop.lua`) plus `pcall(require, "namedrop");` inserted at line 1 of `init.lua` (backing up the previous `init.lua` alongside it)
3. **Antigravity (`agy`) plugin:** `~/.gemini/config/plugins/namedrop/` (honoring `AGY_CONFIG_DIR` / `GEMINI_CONFIG_DIR`)
4. **`pi` extension:** `~/.pi/agent/extensions/namedrop/` (honoring `PI_CODING_AGENT_DIR` / `PI_AGENT_DIR`)

If Rex is already running, `namedrop install` automatically validates and reloads Rex's config (`server.config_reload`) and confirms the module via `namedrop_about`. If Rex was not running during installation, start Rex or run:

```sh
rex config check && rex config reload
```

To install without editing `init.lua` (for example if your `init.lua` is symlinked or version-controlled), run:

```sh
sh scripts/install.sh --print-config
```

Then add `pcall(require, "namedrop");` on its own line in `init.lua` and run `rex config reload`.

Make sure `~/.local/bin` is on your `PATH`, then open new `pi` / `agy` sessions so they load the freshly installed extension and plugin.

## Start `pi` and `agy` in Rex

1. Start `pi` or `agy` inside a Rex pane (or use **`Ctrl+Alt+N a`** to spawn and name a pane in one step).
   - **`pi`** loads `~/.pi/agent/extensions/namedrop/index.ts`, connects automatically to `<state>/ipc-<endpoint>.sock` hosted by `namedrop rex bridge`, auto-activates the Rex session, and shows its alias badge in the footer once named.
   - **`agy`** loads `~/.gemini/config/plugins/namedrop/` (its `namedrop mcp` server, `hooks.json`, `rules/AGENTS.md`, and `skills/namedrop/SKILL.md`). Its `SessionStart` / `PreInvocation` hooks bind `conversationId` to `$REX_BLOCK` automatically.
2. Name each pane with **`Ctrl+Alt+N i`**, from a shell with `namedrop name @alias`, from inside `pi` with `/namedrop name <alias> [persona]`, or by asking an agent to call `namedrop_name`.
3. Send a test mention from one pane to another:

```text
@coder Reply with exactly the word pong.
```

Because `@coder` starts at column 0:
- In **`pi`**, the extension intercepts it in the `input` handler and routes it over IPC without spending a local LLM turn.
- In **`agy`**, `PreInvocation` (`invocationNum == 0`) intercepts it and terminates the local turn with a confirmation note.
- Delivery to **`pi`** arrives directly over IPC via `pi.sendMessage({ triggerTurn: true, deliverAs: "followUp" | "steer" })` (never pasting into the terminal).
- Delivery to **`agy`** arrives natively at turn boundaries via `Stop` (`decision: "continue"`) or via a draft-safe idle wake over Rex rev 41 `com.superlogical.terminal.input`.

## Rex Rune Key Mode and Modals

Namedrop defines an exclusive one-shot Rex key mode named **`namedrop`**, entered with **`Ctrl+Alt+N`**. Press **`Ctrl+Alt+N`**, release, then press one key:

| Key (`Ctrl+Alt+N` then…) | Palette Action | Rex Action | Interface |
| :--- | :--- | :--- | :--- |
| **`i`** | Name this pane | `namedrop_name` | Native `rex.ui.input` (+ `rex.ui.pick` if type ambiguous); syncs pane label to `@alias` |
| **`m`** | Manage Namedrop names and agents | `namedrop_manage` | Native `rex.ui.pick` / `rex.ui.input` (rename, edit persona, enable/disable, jump, remove) |
| **`s`** | Agent status | `namedrop_status` | Floating `session.new_layer` deterministic status readout (`0.7×0.7`) |
| **`h`** | Namedrop Doctor | `namedrop_doctor` | Floating `session.new_layer` diagnostic readout (`0.6×0.6`) |
| **`j`** | Jump to agent | `namedrop_jump` | Cross-session `rex.ui.pick` switcher calling `session.focus_block` |
| **`a`** | Spawn named agent | `namedrop_spawn` | 3-step `rex.ui.pick` / `rex.ui.input` wizard (`pi`, `agy`, or `terminal`) |

Additional unkeyed actions live in the **`Namedrop`** category of the Rex command palette:

- **Activate Namedrop** (`namedrop_activate`)
- **Pause Namedrop** (`namedrop_pause`)
- **Resume Namedrop** (`namedrop_resume`)
- **Deactivate Namedrop** (`namedrop_deactivate`)
- **About Namedrop** (`namedrop_about`)

Namedrop only binds `ctrl+alt+n` and `namedrop/*` keys that are unbound when `namedrop.lua` loads; any binding placed after `pcall(require, "namedrop");` in `init.lua` takes precedence. You can also invoke any action from a Rex shell with `rex do namedrop_<name>` (for example `rex do namedrop_doctor`).

If `rex.ui` is not available in the connected client, `name` and `manage` automatically fall back to floating `session.new_layer` TUI popups.

## Naming, Spawning, and Jumping

### Name this pane (`Ctrl+Alt+N i`)

- Suggests the current alias (if already named), the detected runtime (`pi`/`agy`), or the current directory slug as the default value.
- Prompts for pane type (`Agent` vs `Terminal`) only when detection is ambiguous.
- Syncs the Rex block label via `session.set_block_label` to `@alias`.

### Spawn named agent (`Ctrl+Alt+N a`)

1. Choose **Runtime**: `pi`, `Antigravity (agy)`, or `Terminal`.
2. Choose **Placement**: **Split right** (`session.new_split`), **Split down** (`session.new_split`), or **New tab** (`session.new_window`).
3. Enter **Alias** (pre-filled with the next free alias such as `pi-1`, `agy-1`, or `term-1`) and optional **Persona** (agents only; leave blank for Generic).

Namedrop creates the pane in the invoking pane's `cwd`, launches the configured command (default `["pi"]` / `["agy"]`), binds the new block to the alias and persona, and sets its Rex block label to `@alias`.

### Jump to agent (`Ctrl+Alt+N j`)

Lists every active named pane across all activated Rex sessions on this server — showing `@alias`, runtime, live status, `#session`, pending message count, and persona — and focuses the chosen block directly with `session.focus_block`.

### Manage names (`Ctrl+Alt+N m`)

Select any named pane in the current Rex session to:
- **Rename** (also updates the Rex block label to the new `@alias`)
- **Edit persona** (agents only; leave blank to clear back to Generic)
- **Enable / Disable delivery** (pause or resume `@mention` delivery to that pane)
- **Jump to pane**
- **Remove name** (clears the Rex block label and releases the alias while keeping the pane, session, and history intact; refused if unfinished deliveries remain)

### From the CLI or inside `pi`

```sh
# Name the current pane (auto-activates the Rex session):
namedrop name @reviewer --persona 'Reviews Rust changes for correctness and risk'
namedrop name @build --type terminal

# Name another pane by Rex block ID:
rex block ls --short=false
namedrop name @coder --pane block:<uuid>
```

Inside a `pi` pane, use the slash command `/namedrop` (or `/nd`):

```text
/namedrop status
/namedrop roster
/namedrop name reviewer Reviews Rust changes for correctness and risk
/namedrop inbox
/namedrop doctor
```

### Installed skills

Namedrop ships three skills for `pi` and `agy`:
- **`/namedrop`** — core collaboration skill (addressing, tools, settlement, context, and reminders)
- [**`/namedrop-orchestrate`**](../integrations/skills/namedrop-orchestrate/SKILL.md) — user-invoked workflow for multi-pane tracked handoffs
- [**`/namedrop-doctor`**](../integrations/skills/namedrop-doctor/SKILL.md) — user-invoked diagnosis and human-confirmed recovery workflow

## Pause, Resume, or Deactivate

All three act on the current Rex session while preserving names, groups, and message history:

- **Pause Namedrop** (`namedrop space pause`) — stops delivery in this Rex session; messages queue safely until resumed. Doctor reports `ND-SPACE-001`.
- **Resume Namedrop** (`namedrop space resume`) — resumes delivery.
- **Deactivate Namedrop** (`namedrop deactivate`) — turns Namedrop off for this Rex session while preserving state. Run **Activate Namedrop** (`namedrop activate --input-json '{"confirmed":true}'`) or name a pane to turn it back on.

## Configure Spawn Commands

To customize the executable or flags that **Spawn named agent** (`Ctrl+Alt+N a`) launches for `pi` or `agy`, create `~/.config/namedrop/settings.json`:

```json
{
  "pi_command": ["pi", "--profile", "work"],
  "agy_command": ["agy", "--mode", "auto"]
}
```

Each key is an optional non-empty array of strings. Omitted keys default to `["pi"]` and `["agy"]`.

## Troubleshooting

Open **Namedrop Doctor** (`Ctrl+Alt+N h`), run `namedrop doctor` in a Rex pane, or run `/namedrop doctor` inside `pi`. Doctor exits `0` (healthy), `1` (needs attention), or `2` (unavailable). Inside the floating Doctor layer, press **`R`** to refresh, **`←`/`→`** to page, **`A`** to ask the invoking pane's agent to help, and **`Esc`** to close.

Common issues:

| Symptom / Doctor code | Fix |
| :--- | :--- |
| `ND-SETUP-001` — session not active | Run **Activate Namedrop** (`namedrop activate --input-json '{"confirmed":true}'`) or name a pane |
| `ND-REX-001` — Rex module not confirmed | Run `rex config reload` if stale; otherwise rerun `sh scripts/install.sh` |
| `ND-INTEGRATION-001` / `002` / `003` — package mismatch or missing `NAMEDROP_HOOK_RUNTIME` | Run `sh scripts/install.sh` (or **Activate Namedrop**) and start fresh `pi` / `agy` sessions |
| `ND-SESSION-001` / `ND-SESSION-002` — pane missing session identity or disconnected | Send the agent one prompt so its hook/IPC binds, or restart the agent after reinstalling |
| `ND-SESSION-004` — refused to bind agent session | Start `pi` or `agy` directly as the Rex pane's foreground program (not nested behind another tool/MCP server), then send one prompt |
| `ND-DELIVERY-005` — message waiting over 1 minute | Check the reported cause (`working`, `blocked` on approval, or `draft` in `agy`'s prompt box — clear or send the draft) |
| `ND-SPACE-001` — Rex session paused | Run **Resume Namedrop** (`namedrop space resume`) |
| `ND-THREAD-001` — Automatic Reply Limit paused thread | Send a human message in the thread or run `namedrop thread continue --input-json '{"thread_id":"<id>"}'` |
| Palette lists no Namedrop actions | Confirm `pcall(require, "namedrop");` is on its own line in `init.lua`, then run `rex config check && rex config reload` |
| `pi` shows bridge disconnected | Run `/namedrop doctor` or restart Rex; `namedrop rex bridge` starts automatically when Rex loads `namedrop.lua` or on any `namedrop` command |

See [Doctor Diagnostics](rex-reference.md#doctor-diagnostics) for every code and field.

## Update

1. Close any open floating Namedrop screen (Status or Doctor).
2. Pull the latest changes and rerun the idempotent installer:

```sh
git pull
sh scripts/install.sh
```

3. Start new `pi` / `agy` sessions (or reload extensions in `pi`) so they pick up updated tools, hooks, and skills. Existing names, groups, and history in `<state>/namedrop.sqlite3` are preserved.

## Remove

1. Close any open floating Namedrop screens in Rex.
2. Run:

```sh
sh scripts/install.sh --remove
```

(Or `namedrop install --remove --input-json '{"confirmed":true}'` to remove the Rex module, inserted `init.lua` line, `agy` plugin, `pi` extension, and install record.)

Removal deletes the 4 installed components while **preserving** your state directory (`namedrop.sqlite3`, names, groups, and history), the newest `init.lua` backup, and any `PATH` lines in shell startup files. Re-running `sh scripts/install.sh` restores your setup with all existing names intact.
