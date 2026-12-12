# namedrop (Rex / Rex Rune / pi / agy fork)

Exclusive specialization of Namedrop for **Rex** (API rev `12..=41`), **Rex Rune**, **`pi`**, and **`agy` (Antigravity CLI)**. Keep legacy surfaces (Herdr, Claude Code, Codex, Channels/Tailscale, Relay, Tour) absent.

## Architecture & Invariants

- **Four installed components** (`src/install.rs`, `scripts/install.sh`):
  1. Binary at `~/.local/bin/namedrop`
  2. Rex Rune Lua module at `~/.config/rex/namedrop.lua` + `pcall(require, "namedrop");` in `~/.config/rex/init.lua`
  3. `agy` plugin at `~/.gemini/config/plugins/namedrop/` (stdio `namedrop mcp`, strict protojson camelCase hooks in `src/agy_hook.rs`, `rules/AGENTS.md`, skills + references)
  4. `pi` extension at `~/.pi/agent/extensions/namedrop/` (Unix socket NDJSON IPC at `<state>/ipc.sock` `0o600` via `src/ipc.rs` / `src/rex_bridge.rs`, TypeScript extension in `integrations/pi-extension/`, skills + references)
- **Linux systemd socket activation** (`src/mux/rex/local.rs`, `src/mux/home.rs`, `src/rex_ui.rs`): On systemd Linux, `SO_PEERCRED` returns `systemd --user` rather than `rex server run`. Preserve the `is_socket_activated_child` proof (`comm == "systemd"`, direct parent `ppid`, same UID, ancestor check); keep forwarded sockets rejected.
- **Rex Rune Lua module** (`src/rex_ui/module.lua`): Pure Lua 5.1; `rex.mode("namedrop", { exclusive = true })` entered via `Ctrl+Alt+N` (`once = true`). Call `rex.ui.*` directly inside `rex.action` `run` (never inside `pcall`/`xpcall`), pass `{ detach = true }` to `rex.exec.start` for background/bridge spawns, and use only Rex's 16 valid `rex.ui.pick` icon names.
- **Packaged skill & reference contracts** (`integrations/SKILL.md`, `integrations/references/`, `integrations/skills/`, `src/install.rs`, `tests/integrations.rs`):
  - Keep `integrations/SKILL.md` under `8,000` bytes, with `<!-- namedrop-installed-command -->`, zero `allowed-tools:`, and all required literal phrases tested in `tests/integrations.rs`.
  - Never embed `env!("CARGO_PKG_VERSION")` in any installed package file other than `package.json` and `plugin.json` (`only_package_manifests_name_the_release`).
  - Keep `integrations/agy-plugin/skills/*` mirrored with `integrations/SKILL.md`, `integrations/references/*`, and `integrations/skills/*`. `src/install.rs` rewrites `../namedrop/` → `../../` for `pi` so relative links resolve in both runtimes.

## Verification Before Commit / Install

- Rust: `cargo fmt --check`, `cargo clippy --all-targets --all-features -- -D warnings`, `cargo test --all-targets --all-features`, `cargo test --doc`
- `pi` extension (`integrations/pi-extension/`): `npm run typecheck && npm test`
- Live deploy & check: `sh scripts/install.sh && rex config check && rex config reload && namedrop doctor`
