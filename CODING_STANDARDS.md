# Coding Standards (Review Checklist)

Judgement-level rules enforced during review. Deterministic checks (formatting, clippy, tests, `pi` typecheck, mirror parity, tool schema parity, `SKILL.md` size/version rules) live in `scripts/check.sh` and `tests/integrations.rs`.

## 1. Cross-Runtime Behavioral Parity (`pi` IPC ↔ `agy` MCP)

- Matching tool and parameter names are necessary but insufficient: verify that `src/ipc.rs` (`handle_tool` / `execute_ipc_*`) and `src/mcp.rs` (`call_*`) preserve identical semantics for urgency queueing (`<state>/urgent/<session>.jsonl`), pinned git context snapshots, `#session @alias` formatting, handoff assignment reconciliation, and refusal of human-only operations (`context.revoke`).
- Any schema or handler change updates both `integrations/references/tools.md` and `integrations/agy-plugin/skills/namedrop/references/tools.md` in the same change.

## 2. Fail-Closed vs. Fail-Open Boundaries

- **Fail closed** whenever an uncertain action could duplicate side effects or violate ownership:
  - `pi` `prompt_intercept` stops propagation (`{ action: "handled" }` + actionable warning) on any post-write transport timeout, socket close, malformed response, or server ambiguity; only confirmed misses and provable pre-send failures (`transmitted: false`) return `undefined`.
  - Delivery rollover requires a verified same-process foreground incarnation, non-empty trimmed `conversationId`, matching nonce, and matching pane; genuine process restarts, wrong-pane presentations, and timeouts transition to `held`.
  - Forwarded Rex sockets stay rejected; Linux systemd socket activation requires the verified `is_socket_activated_child` proof (`comm == "systemd"`, direct parent `ppid`, same UID, ancestor check).
- **Fail open** when blocking would wedge normal interactive turns:
  - `agy` hooks emit `{}` on malformed stdin or unrecoverable internal errors.
  - `agy` subagent detection returns `false` when metadata is missing or unreadable rather than risking false positives on legitimate root `/new` or `/clear` conversations.

## 3. Test Hermeticity & Live-Machine Isolation

- Inject disposable `FakeMux`, temp state/home/app-data directories, and temp git repositories; never read ambient `$HOME/.gemini/antigravity-cli`, live Rex sockets, or `~/.local/state/namedrop` inside library/integration tests.
- Skip background daemon spawns (`wake_space`, `ensure_clock`, `rex ensure`) whenever a test mux is injected (`ctx.mux.is_some()`).
- Verify all four `agy` binding entry points (`src/main.rs::run_agy_hook`, `src/mux/home.rs::context_hook_on`, `src/agy_hook.rs`, `src/mcp.rs::McpContext::from_env`) whenever changing session binding or subagent isolation.

## 4. Runtime & Packaging Hygiene

- **Linux bridge upgrades (`src/rex_bridge.rs`, `src/integration.rs`, `src/rex_ui/install.rs`):** Preserve `(deleted)` stripping in `collaboration_executable()`, `Lock::write_pid`, `reexec_if_replaced`, `restart_if_stale` (probing only an existing locked `.lock` file), `Resync` retry on `host.spawn` failure, and strict `namedrop rex ensure --from-server` for `namedrop.lua`.
- **Rex Rune Lua (`src/rex_ui/module.lua`):** Keep pure Lua 5.1; call `rex.ui.*` directly inside `rex.action` `run` (never inside `pcall`/`xpcall`); pass `{ detach = true }` to `rex.exec.start`; use only Rex's 16 valid `rex.ui.pick` icons.
- **Trust boundaries:** Keep Namedrop-authored `trusted_instruction`/`control` strictly separated from `untrusted_body` and quoted personas; keep untrusted-content warnings co-located in envelopes rather than duplicated across steering files.
- **Architecture map:** Update `docs/architecture-map.md` whenever multi-file seams move (module-size and inline-test limits are enforced mechanically by `scripts/check.sh`).
