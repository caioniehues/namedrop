---
name: namedrop-doctor
description: Diagnose and recover Namedrop health, Rex Rune bindings, pi IPC bridge, agy hooks, and held deliveries.
disable-model-invocation: true
---

# Namedrop Doctor

Diagnose Namedrop health read-only first, then execute only human-approved repairs and re-verify. Complete each step in order; advance only when its completion criterion holds.

## 1. Run Doctor

Run read-only `namedrop doctor` (inside `pi`, `/namedrop doctor` also checks `REX_BLOCK`, socket presence, and IPC round-trip latency). Record the exit code (`0` healthy, `1` needs attention, `2` unavailable) together with every reported `ND-*` diagnostic ID, severity, and exact repair command.

Keep this step strictly read-only while gathering the full diagnostic picture.

**Done when:** the exit code and every reported `ND-*` diagnostic ID and repair command are captured verbatim (or exit `0` healthy is confirmed).

## 2. Check Rex & IPC bridge

Verify the Rex host layer and bridge transport:

- Run `rex config check` to confirm `init.lua` and `namedrop.lua` parse cleanly.
- Resolve `<state>` (`$NAMEDROP_STATE_DIR`, `~/.config/namedrop/state-directory`, `$XDG_STATE_HOME/namedrop`, or `~/.local/state/namedrop`) and verify `<state>/ipc-<endpoint>.sock` exists with mode `0600` (hosted by `namedrop rex bridge`).
- On Linux, check that the running `namedrop rex bridge` is not executing a `(deleted)` binary (`readlink -f /proc/<pid>/exe`) and that `<state>/agent-status-reconciliation/*/` has no backlog of undrained `pending-*` markers.
- When `ND-SESSION-002` appears for a running `pi` or `agy` pane, inspect `<state>/rex/sessions/` and `<state>/rex/refusals/` to verify whether the pane wrote a session binding or recorded a bind refusal.
- Run read-only `namedrop rex sessions` to confirm live `pi` and `agy` panes report their runtime, session ID, and status.
- On Linux, note that systemd socket-activated Rex servers (`SO_PEERCRED` peer `systemd`, direct parent of `rex server run`, same local UID) are supported by Namedrop's local-server proof; forwarded Unix sockets (SSH/`socat`) are rejected by design.

**Done when:** `rex config check` status, `<state>/ipc-<endpoint>.sock` existence/permissions (`0600`), bridge binary/queue health, session binding/refusal state, and live pane discovery from `namedrop rex sessions` are each verified and recorded.

## 3. Inspect inbox & held work

Call `namedrop_inbox(include_settled: false)` to surface queued, inflight, and held deliveries, paused or reply-limited threads (`ND-THREAD-001`), and open attention items (`ND-DELIVERY-001`–`005`, `ND-COORDINATION-001`).

Cross-reference each surfaced `attempt_id`, `delivery_id`, `thread_id`, and `coordination_id` against the Step 1 `ND-*` findings so every held item or paused thread maps to its root cause.

**Done when:** every queued, inflight, held, reply-limited, and attention item is listed with its ID and cause (or an empty clean inbox is confirmed).

## 4. Propose & confirm repairs

Present the complete findings with exact repair commands matched to each issue:

- **Rex module stale or unconfirmed (`ND-REX-001`):** `rex config reload`, or reinstall if `init.lua` lacks `pcall(require, "namedrop");`.
- **Integration drift or missing hooks (`ND-INTEGRATION-001`–`003`, `ND-INSTALL-003`):** `namedrop install --yes` (or `--input-json '{"confirmed":true}'`, or `sh scripts/install.sh` from the Namedrop repo).
- **Session inactive or paused (`ND-SETUP-001`, `ND-SPACE-001`):** `namedrop activate --input-json '{"confirmed":true}'` or `namedrop space resume`.
- **Automatic Reply Limit (`ND-THREAD-001`):** `namedrop thread continue --input-json '{"thread_id":"<id>"}'`, or have the user send a message in the thread.
- **Held or expired delivery (`ND-DELIVERY-001`):** inspect the target pane first, then `namedrop delivery cancel-held --input-json '{"attempt_id":"<id>","confirmed":true}'` (or `{"delivery_id":"<id>","confirmed":true}`). Cancelling a hold clears the hold only; it leaves the target agent untouched with zero retry or retraction.
- **Reviewed warning (`ND-DELIVERY-003`, `ND-COORDINATION-001`):** `namedrop delivery acknowledge --input-json '{"attempt_id":"<id>","confirmed":true}'` or `namedrop handoff acknowledge --input-json '{"coordination_id":"<id>","confirmed":true}'`.

Wait for explicit user approval before running any state-mutating recovery command, then run only the approved commands.

**Done when:** the user has explicitly approved each mutating repair and every approved command has finished (or the user chose to stop after diagnosis).

## 5. Re-verify

Re-run `namedrop doctor` (and `namedrop_inbox(include_settled: false)` whenever deliveries, holds, or threads were repaired) and verify every addressed `ND-*` diagnostic ID has cleared.

When `pi` extension files, `agy` hooks, or `mcp_config.json` were installed or refreshed, remind the user to start fresh `pi` / `agy` sessions (or reload extensions in `pi`) so newly installed hooks and tools load and bind cleanly.

**Done when:** post-repair `namedrop doctor` confirms every addressed `ND-*` ID is cleared (or names any remaining blocker) and any required fresh-session restart is explicitly stated.

## References

- Full `ND-*` diagnostic catalog, state paths, and refusal reasons: `docs/rex-reference.md#doctor-diagnostics`.
- Recovery procedures, backup/restore, and troubleshooting: `docs/operations.md#troubleshooting`.
- Shared tool schemas and inbox settlement rules: [`../namedrop/SKILL.md`](../namedrop/SKILL.md) and [`../namedrop/references/`](../namedrop/references/).
