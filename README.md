# Namedrop (`v2.0.0-rex.1`)

**Name and `@mention` `pi`, `agy` (Antigravity CLI), and terminal panes to collaborate natively inside [Rex](https://www.superlogical.com/rex/docs) and Rex Rune.**

[![License: MIT](https://img.shields.io/badge/license-MIT-7de2d1)](LICENSE)
![Platform: macOS arm64 · Linux x86_64/aarch64](https://img.shields.io/badge/platforms-macOS%20arm64%20%7C%20Linux%20glibc-a5b4ff)
![Host: Rex & Rex Rune (API rev 41)](https://img.shields.io/badge/Rex%20%26%20Rex%20Rune-API%20rev%2041-f0abfc)

`caioniehues/namedrop` is a focused fork of [ericbust/namedrop](https://github.com/ericbust/namedrop) dedicated exclusively to **Rex & Rex Rune** (control API rev 41) for native, zero-friction collaboration between **`pi`** and **`agy` (Antigravity CLI)** alongside named **`@terminal`** panes.

[Install](#install) ·
[Quick Reference](docs/quick-reference.md) ·
[Rex Guide](docs/rex.md) ·
[Rex Reference](docs/rex-reference.md) ·
[Operations](docs/operations.md) ·
[Compatibility](docs/compatibility.md) ·
[Uninstall](#uninstall)

---

## Quick Start

1. Build and install all 4 components (binary, Rex module, `agy` plugin, `pi` extension):

```sh
git clone https://github.com/caioniehues/namedrop.git
cd namedrop
sh scripts/install.sh
```

2. Reload Rex (`rex config check && rex config reload` if Rex was not running during install), then start `pi` and/or `agy` in Rex panes. Rex sessions auto-activate when panes connect or are named.
3. Press **`Ctrl+Alt+N`** then **`i`** in a pane (or **`Ctrl+Alt+N`** then **`a`** to spawn and bind a new `pi`, `agy`, or terminal pane directly) to assign a name like `@reviewer`, `@coder`, or `@build`.
4. Collaborate naturally:

```text
# Ask your agent to delegate to peers on the roster:
Ask @reviewer to check the retry logic and @build to run cargo test.

# Or start a prompt at column 0 with a mention to route directly without a local turn:
@reviewer Check src/retry.rs for edge cases and report back.

# Reach agents in other Rex sessions on the same server:
#backend @api Check the migration status.
#all @lead Report current status in two lines.
```

---

## Architecture

### Native `pi` Extension (`integrations/pi-extension/`)

- Connects over a local Unix-socket NDJSON IPC transport at `<state>/ipc-<endpoint>.sock` (mode `0600`), hosted by `namedrop rex bridge`.
- Active Pi sessions receive all messages through `deliverAs: "steer"` after the current response and tool calls. No terminal paste is necessary.
- Pi shows the sender, urgency, body, and configured **Expand tools** shortcut (default: **Ctrl+O**). Use this shortcut to toggle routing details and full `namedrop_send`, `namedrop_reply`, and `namedrop_inbox` results. Errors stay visible.
- The extension masks common credentials in incoming messages and inbox results before Pi records them or sends them to the model. It recognizes common token prefixes, authorization headers, password assignments, and private keys. It cannot detect every secret. Namedrop retains the original messages. Existing transcripts do not change.
- Intercepts column-0 `@mention` / `#session @mention` prompts in the `input` event before the local model runs.
- Injects once-per-session collaboration policy and unseen roster deltas via `before_agent_start`.
- At `agent_before_settle`, Pi sends the final answer only to the sender who started the task, unless the agent already replied. Use `namedrop_reply` for messages that arrive during a task.
- Reports exact live `contextTokens` (`ctx.getContextUsage()?.tokens`) and active model ID to the bridge, and surfaces a `/namedrop` (alias `/nd`) slash command (`status`, `roster`, `name <alias> [persona]`, `inbox`, `doctor`) plus a live footer badge (`@alias` or `@alias (N)`).

### Native `agy` Plugin (`integrations/agy-plugin/`)

- To show your pane name, install `jq` and run `/statusline ~/.gemini/config/plugins/namedrop/statusline` in agy.
  If you already use a [status line command](https://antigravity.google/docs/cli/statusline/), put both commands in a shell script instead.
  Run `~/.gemini/config/plugins/namedrop/statusline` first, then your existing command. Namedrop leaves stdin for the next command.
  Set `/statusline` to the script path so Usage Monitor does not overwrite the combined command at startup.
- Exposes the built-in zero-dependency Rust stdio MCP server (`namedrop mcp`, JSON-RPC 2.0, MCP `2024-11-05`) in `mcp_config.json`.
- Installs strict protojson camelCase hooks (`hooks.json`):
  - **`SessionStart`** — binds `conversationId` + `$REX_BLOCK`, resets shown-roster memory, and injects session policy plus owed-delivery notices via `injectSteps`.
  - **`PreInvocation`** — intercepts column-0 mentions at turn start. Later planner steps receive ready messages without intercepting the original prompt.
  - **`Stop`** — when `fullyIdle: true`, reads the last `PLANNER_RESPONSE` from `transcriptPath` to auto-settle armed deliveries, then picks up ready queued mail natively via `{"decision": "continue", "reason": "..."}` with zero PTY interaction.
- Uses draft-safe idle wakes over Rex API rev 41 atomic `com.superlogical.terminal.input` when waking an idle `agy` pane from outside a turn, and reads exact `agy` context usage (`input_tokens + cache_read_tokens`) from `~/.gemini/antigravity-cli/brain/<session>/.system_generated/logs/transcript.jsonl`.

### Unified 8-Tool Surface

Both `pi` (via IPC) and `agy` (via `namedrop mcp`) expose the exact same 8 tools:

| Tool | Purpose |
| :--- | :--- |
| `namedrop_roster` | List named panes, aliases, runtimes (`pi`/`agy`), personas, readiness, `context_tokens`, groups, and other Rex sessions |
| `namedrop_send` | Send to `@alias`, `#session @alias`, `#all @alias`, `@group`, or `@terminal` (supports `urgent`, `context_refs`, `handoff`) |
| `namedrop_reply` | Explicitly reply (`body`) or close a delivery without replying (`no_reply: true`, optional `reason`) |
| `namedrop_inbox` | Inspect queued, in-flight, and held deliveries plus open attention items (`include_settled?`) |
| `namedrop_name` | Name or rename a pane and optionally set or clear its persona (`pane_type`: `agent` or `terminal`) |
| `namedrop_handoff` | Manage tracked coordination handoffs (`preview`, `results`, `resolve`, plus `begin`/`status`/`adopt` on IPC) |
| `namedrop_context` | Share and inspect bounded pinned git context (`list`, `grant`, `request`, `read`) |
| `namedrop_remind` | Schedule (`set`, minimum 60s), `list`, or `cancel` session-scoped reminders |

### Rex Rune-Native UX

- **Exclusive host key mode `namedrop`** entered via **`Ctrl+Alt+N`** (one-shot, non-destructive — never overwrites existing bindings):
  - **`i`** — Name this pane (`rex.ui.input` + `rex.ui.pick` for pane type)
  - **`m`** — Manage Namedrop names and agents (`rex.ui.pick` / `rex.ui.input`: rename, edit persona, enable/disable delivery, jump, remove)
  - **`s`** — Agent status (floating `session.new_layer` deterministic status readout)
  - **`h`** — Namedrop Doctor (floating `session.new_layer` health report; press `A` to ask the invoking pane's agent to help)
  - **`j`** — Jump to agent (cross-session `rex.ui.pick` switcher calling `session.focus_block`)
  - **`a`** — Spawn named agent (3-step wizard: runtime `pi`/`agy`/`terminal` → split right / split down / new tab → alias + optional persona, automatically bound)
- **Live block label sync:** calls `session.set_block_label` to keep Rex pane labels synced to `@alias` on name, rename, and spawn (and clears on remove).
- **Automatic session activation:** Rex sessions activate automatically on `pi` IPC handshake, `namedrop name`, and hook/MCP operations; manual Activate/Pause/Resume/Deactivate actions remain in the Rex command palette.

---

## Addressing & Core Features

- **Addressing:** `@alias` (current Rex session), `#session @alias` (another Rex session on the same server), `#all @alias` (all activated Rex sessions), `@group` (reusable groups of up to 64 agents), `@terminal` (shell pane running `/bin/sh -c` without an LLM and returning bounded redacted stdout, stderr, and exit code), and `\@alias` (escaped literal text).
- **Personas & roster deltas:** Optional per-agent specialization descriptions with once-per-session policy, diff-only roster updates, and exact `context_tokens` so coordinators route unrelated work to the lightest peer.
- **Durable SQLite mailbox & circuit breaker:** All state lives in `<state>/namedrop.sqlite3` (schema 8). The Automatic Reply Limit pauses runaway agent-to-agent loops after 10 replies until a person messages or runs `namedrop thread continue`.
- **Tracked handoffs:** Split work into tracked assignments (`work_outcome`: `completed`, `needs_continuation`, `blocked`), read partial results while work runs, nudge quiet workers after 10 minutes, adopt open handoffs across lead restarts, and save one final report.
- **Pinned git context & freshness:** Capture pinned worktree state and `diff` evidence for reviewers, and check whether a review is still **`fresh`**, **`stale`**, or **`unknown`** before merging.
- **Reminders:** Session-scoped delayed or repeating wakes (minimum 60s, up to 20 pending per session, up to 100 occurrences) driven by a lightweight background clock.
- **Deterministic Agent Status panel:** Strictly observed facts from Rex, live IPC sessions, and the SQLite store plus bounded redacted terminal tails — zero LLM calls, 2-second collection budget.
- **Doctor:** Read-only diagnosis (`namedrop doctor` or `Ctrl+Alt+N h`) with exact repair commands and exit codes `0` (healthy), `1` (needs attention), `2` (unavailable).

---

## Install

Requires Rust 1.97+, a C compiler (`cc`, for bundled SQLite), and Rex / Rex Rune (API rev 12–41; rev 20+ for atomic `com.superlogical.terminal.input`).

```sh
sh scripts/install.sh              # Build release binary and install all 4 components
sh scripts/install.sh --print-config  # Install without editing init.lua; print the require line
```

The idempotent 4-component installer writes:

1. **`~/.local/bin/namedrop`** — release binary (or managed launcher wrapper when invoking `namedrop install` directly from another binary path).
2. **`~/.config/rex/namedrop.lua`** (or beside Rex's reported `init.lua`) + **`pcall(require, "namedrop");`** at the top of `init.lua` (with a timestamped `.bak` backup).
3. **`~/.gemini/config/plugins/namedrop/`** — native `agy` plugin (`plugin.json`, `mcp_config.json`, `hooks.json`, `rules/AGENTS.md`, `skills/namedrop/SKILL.md`).
4. **`~/.pi/agent/extensions/namedrop/`** — native `pi` extension (`package.json`, `index.ts`, `ipc-client.ts`, `tools.ts`, `SKILL.md`, `tool.json`, and helper scripts).

Installed skills for `pi` and `agy`: **`/namedrop`** (core collaboration), [**`/namedrop-orchestrate`**](integrations/skills/namedrop-orchestrate/SKILL.md) (multi-pane tracked handoffs), and [**`/namedrop-doctor`**](integrations/skills/namedrop-doctor/SKILL.md) (diagnosis and human-confirmed recovery).

See [Quick Reference](docs/quick-reference.md) for the 1-page cheat sheet, [Run Namedrop on Rex](docs/rex.md) for the full walkthrough, and [Namedrop on Rex Reference](docs/rex-reference.md) for every path, environment variable, and diagnostic code.

## Configuration

Optionally customize the commands launched by **Spawn named agent** (`Ctrl+Alt+N a`) in `~/.config/namedrop/settings.json`:

```json
{
  "pi_command": ["pi", "--profile", "work"],
  "agy_command": ["agy", "--mode", "auto"]
}
```

Both fields are optional JSON string arrays defaulting to `["pi"]` and `["agy"]`.

## Troubleshooting

Run `namedrop doctor` in any Rex pane, open the floating Doctor screen with **`Ctrl+Alt+N h`**, or run `/namedrop doctor` inside `pi`.

- [Rex Troubleshooting](docs/rex.md#troubleshooting)
- [Doctor Diagnostics Reference](docs/rex-reference.md#doctor-diagnostics)
- [Operations and Recovery](docs/operations.md)

## Uninstall

Removal deletes the Rex module, inserted `init.lua` line, `agy` plugin, `pi` extension, install record, and `~/.local/bin/namedrop`, while **preserving** your state directory (`namedrop.sqlite3`, names, groups, and message history):

```sh
sh scripts/install.sh --remove
# or directly:
namedrop install --remove --input-json '{"confirmed":true}'
```

## Contributing

```sh
cargo test --locked --all-targets
```

See [CONTRIBUTING.md](CONTRIBUTING.md) for formatting, lint, and test checks.

## License

[MIT](LICENSE) — upstream copyright Eric Bust, Rex/Rune + `pi`/`agy` fork maintained by Caio Niehues (`caioniehues/namedrop`).
