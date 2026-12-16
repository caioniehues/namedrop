# namedrop (Rex / Rex Rune / pi / agy fork)

Exclusive specialization of Namedrop for **Rex** (API rev `12..=41`), **Rex Rune**, **`pi`**, and **`agy` (Antigravity CLI)**. Keep legacy surfaces (Herdr, Claude Code, Codex, Channels/Tailscale, Relay, Tour) absent.

## Context Pointers

- **Multi-file seams, tool parity, `agy` binding/subagent entry points, delivery/rollover map, `src/store.rs` index:** read `docs/architecture-map.md`.
- **Code review standards (IPC↔MCP parity, fail-closed/fail-open boundaries, test hermeticity, Linux systemd/bridge & Rex Rune Lua invariants):** read `CODING_STANDARDS.md`.
- **Installed components:** binary (`~/.local/bin/namedrop`), Rex Rune module (`~/.config/rex/namedrop.lua`), `agy` plugin (`~/.gemini/config/plugins/namedrop/` — flat `hooks.json` under top-level `"namedrop"` key with direct handler arrays), `pi` extension (`~/.pi/agent/extensions/namedrop/` — Unix socket NDJSON IPC via `namedrop rex ensure` without `--from-server`).

## Guardrails & Verification

- **Run local checks:** `sh scripts/check.sh` (full 7-stage suite), `sh scripts/check.sh --fast` (fmt, clippy, contract tests, Pi extension, mirrors, static guardrails), or `sh scripts/check.sh --static-only` (runs in `.githooks/pre-commit`; full suite runs in `.githooks/pre-push` when `git config core.hooksPath .githooks` is set).
- **Live-socket isolation:** Always unset `REX_BLOCK` and `XDG_RUNTIME_DIR` when running `cargo test` manually (`env -u REX_BLOCK -u XDG_RUNTIME_DIR cargo test ...`) so `tests/session_binding.rs` ignores a live host Rex socket.
- **Edit the source, not the installed copy:** Namedrop embeds the Pi extension and agy plugin in its binary. Automatic integration refresh can overwrite direct edits to installed files. Change the source in the worktree. When installation is authorized, rebuild and install from that worktree. If another plugin manages a setting, use its supported customization mechanism. Verify the behavior in a fresh session after automatic refresh. A passing `namedrop doctor` alone does not prove the UI works.
- **Live deploy & check (only when explicitly installing):** `sh scripts/install.sh && rex config check && rex config reload && namedrop doctor --ignore-unnamed` (already-running `agy` MCP child processes load the new binary on a fresh `agy` session).
