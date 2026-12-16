# Compatibility

## Platforms

| Platform | Status | Notes |
| :--- | :--- | :--- |
| macOS on Apple silicon (`aarch64-apple-darwin`) | Supported | Requires Apple Command Line Tools (`xcode-select --install`) for bundled SQLite when building from source |
| Linux `x86_64` with glibc (`x86_64-unknown-linux-gnu`) | Supported | Primary development and testing target |
| Linux `aarch64` with glibc (`aarch64-unknown-linux-gnu`) | Supported | Requires glibc and `cc` |
| Linux musl (e.g., Alpine) / Windows | Unsupported | Out of scope |

## Requirements

- **Rex / Rex Rune** running on a local Unix socket (`REX_SERVER` or default socket path).
- **Rust 1.97+** (`cargo`) and a C compiler (`cc`) to build from source (SQLite 3 is compiled and bundled via `rusqlite`).
- **`pi`** and/or **`agy` (Antigravity CLI)** installed and runnable inside Rex panes.

## Rex and Rex Rune

Namedrop speaks Rex's WebSocket control protocol `rex.control.v1` over a local Unix socket (proving the server PID is local before sending input or inspecting processes).

| Control API revision | Behavior |
| :--- | :--- |
| **Rev 12–19** | Supported baseline (`server.status`, `session.list`, `session.attach`, `session.new_layer`, `client.keymap`, `client.action`, `block.event` fallback for idle terminal/agent wakes) |
| **Rev 20–41 (recommended)** | Uses atomic **`com.superlogical.terminal.input`** (`parts: [{"paste": ...}, {"key": "enter"}]`) for draft-safe `agy` idle wakes and terminal command execution, plus Rex Rune native UI APIs (`rex.mode`, `rex.ui.input`, `rex.ui.pick`, `session.set_block_label`, `session.new_split`, `session.new_window`, `session.focus_block`) |

Namedrop advertises `api_min_revision: 12` and `api_revision: 41` in its `hello` handshake and negotiates the highest revision both client and server support.

Default Rex Unix socket resolution:
1. `REX_SERVER` (`unix://<path>` or an absolute `/path/to/server.sock`)
2. On macOS: `~/Library/Application Support/rex/server.sock`
3. On Linux: `$XDG_RUNTIME_DIR/rex/server.sock`, falling back to `~/.local/state/rex/run/server.sock`

### Graceful Degradation

- If a connected Rex client does not expose `rex.ui.input` / `rex.ui.pick` (or returns `unsupported` / `no_client`), `namedrop_name` and `namedrop_manage` fall back automatically to floating `session.new_layer` TUI popups.
- `namedrop_status` and `namedrop_doctor` always render inside floating `session.new_layer` panes.
- `namedrop_jump` and `namedrop_spawn` require Rex Rune's native `rex.ui` modals for interactive picking/spawning; invoked without UI support, they return structured JSON guidance.
- Rex occasionally omits startup events (`block_created`) for a brand-new session's first block; Namedrop inspects the live session directly on activation and `hello`, so no pane is missed.

## Supported Agent Runtimes

| Runtime | Package Location | Delivery Transport | Turn-Boundary & Context Mechanism |
| :--- | :--- | :--- | :--- |
| **`pi`** | `~/.pi/agent/extensions/namedrop/` | Local Unix-socket NDJSON IPC (`<state>/ipc-<endpoint>.sock`) | `pi.sendMessage({ triggerTurn: true, deliverAs: "followUp" \| "steer" })`; zero PTY pasting; live `contextTokens` via `ctx.getContextUsage()?.tokens`; auto-settle on `agent_before_settle`; col-0 intercept on `input` |
| **`agy` (Antigravity CLI)** | `~/.gemini/config/plugins/namedrop/` | Built-in stdio MCP server (`namedrop mcp`) + strict camelCase hooks (`SessionStart`, `PreInvocation`, `Stop`) | Turn-boundary pickup via `Stop` (`decision: "continue"`); urgent mid-turn steer via `PreInvocation` (`invocationNum > 0`) reading `<state>/urgent/<session>.jsonl`; draft-safe idle wake via Rex rev 41 `com.superlogical.terminal.input`; `context_tokens` from `~/.gemini/antigravity-cli/brain/<session>/.system_generated/logs/transcript.jsonl` |
| **Named `@terminal`** | Built-in | Rex shell execution (`/bin/sh -c`) | Runs only when the pane's shell is foreground and idle; returns bounded redacted stdout/stderr (32 KiB each) + exit code; local-session only unless `namedrop address allow-remote` is granted |

Recognized runtime identifiers in Rex `program_status` and `NAMEDROP_HOOK_RUNTIME`:
- `pi`
- `agy`, `antigravity`, `antigravity-cli`

## Environment Overrides

| Variable | Effect |
| :--- | :--- |
| `REX_SERVER` | Overrides the Rex server Unix socket path (`unix://...` or `/path/...`) |
| `NAMEDROP_STATE_DIR` | Overrides the Namedrop state directory (takes precedence over `~/.config/namedrop/state-directory` and XDG defaults) |
| `AGY_CONFIG_DIR` / `GEMINI_CONFIG_DIR` | Overrides the base directory for the `agy` plugin (`<dir>/plugins/namedrop`, default `~/.gemini/config`) |
| `PI_CODING_AGENT_DIR` / `PI_AGENT_DIR` | Overrides the base directory for the `pi` extension (`<dir>/extensions/namedrop`, default `~/.pi/agent`) |
| `NAMEDROP_REX_TIMEOUT_MS` | Overrides the per-request Rex control timeout cap (default 5000 ms, maximum 60000 ms) |
| `NO_COLOR` | Disables ANSI colors in floating TUI screens |
