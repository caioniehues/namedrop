# Architecture & Navigation Map

Disclosed reference for multi-file seams in Namedrop (`Rex` rev `12..=41`, `Rex Rune`, `pi`, `agy`).

## 1. Eight-Tool Contract Seam (`pi` IPC ↔ `agy` MCP ↔ Docs)

All 8 unified agent tools (`namedrop_roster`, `namedrop_send`, `namedrop_reply`, `namedrop_inbox`, `namedrop_name`, `namedrop_handoff`, `namedrop_context`, `namedrop_remind`) stay schema- and behavior-aligned across:

| Layer | File | Role |
| :--- | :--- | :--- |
| `pi` tool schemas | `integrations/pi-extension/tools.ts` | TypeBox schemas + `cleanArgs` → IPC `type: "tool"` |
| `pi` IPC client & input hook | `integrations/pi-extension/ipc-client.ts`, `integrations/pi-extension/index.ts` | Unix-socket NDJSON client, fail-closed `prompt_intercept`, `push_delivery` ↔ `delivery_ack` |
| `pi` IPC server handlers | `src/ipc.rs`, `src/ipc/` (`handle_tool`, `execute_ipc_*`, `tests.rs`) | Maps unified tool params to lifecycle/message/handoff/context/reminder ops |
| `agy` MCP server (reference) | `src/mcp.rs` (`tool_definitions`, `handle_message`, `call_*`), `src/mcp/tests.rs` | Stdio JSON-RPC 2.0 (`2024-11-05`) reference contract |
| Mirrored reference docs | `integrations/references/tools.md` ↔ `integrations/agy-plugin/skills/namedrop/references/tools.md` | Checked byte-identical by `tests/integrations.rs` |

Contract guardrails: `tests/integrations.rs::pi_extension_tool_schemas_match_mcp_and_ipc_contracts` and `src/ipc/tests.rs::unified_pi_tools_schema_to_handler_contract`.

## 2. `agy` Hook, Binding & Subagent Isolation Seam

Active Pi deliveries use `steer` in `src/ipc.rs` and the Pi extension. In `src/agy_hook.rs`, `PreInvocation` and `Stop` share `pickup_queued_mail`. Only a new continuation can arm a final reply. Both runtimes match urgent markers to the message ID, independently of delivery timing.

Four entry points can bind `<state>/rex/sessions/<block-uuid>.json`; all four enforce `agy` subagent isolation:

1. `src/main.rs::run_agy_hook` — runs `agy_hook::is_subagent_hook_input` before `home::context_hook`, reminder clock, or runtime setup; wakes mailboxes on mention termination, `Stop` settlement, and `Stop(fullyIdle: false)` between-turns transitions.
2. `src/mux/home.rs::context_hook_on` — resolves `REX_BLOCK` and skips `Place::bind` when `agy_hook::is_subagent_hook_context` returns `true`.
3. `src/agy_hook.rs` (`run_session_start`, `run_pre_invocation`, `run_stop_with_report`, `bind_if_matching_rex_block`) — strict camelCase protojson hooks; tests in `src/agy_hook/tests.rs`.
4. `src/mcp.rs::McpContext::from_env` — skips `Place::bind` when `ANTIGRAVITY_CONVERSATION_ID` belongs to an `agy` subagent.

Block binding storage and `previous_session` rollover tracking live in `src/mux/rex/binding.rs` (`Bindings`, `Place::bind`, `bound_agy_sessions`).

## 3. Delivery, Rollover & Observation Seam

| Concern | Files |
| :--- | :--- |
| Mailbox draining, `PaneEffects` flock, `agy` between-turns prompt-box check & holds | `src/delivery.rs`, `src/delivery/tests.rs`, `src/turn_phase.rs`, `src/pane_effects.rs` |
| Pointer presentation, `PreInvocation` rollover claim & fail-closed hold | `src/integration.rs`, `src/store/delivery_pointer.rs` |
| Rex block observation & `SameProcessRollover` provenance | `src/mux/model.rs`, `src/mux/rex/agent.rs`, `src/mux/rex/binding.rs`, `src/mux/rex/tests.rs` |
| Rex bridge daemon, Unix socket IPC lifecycle, Linux `(deleted)` re-exec | `src/rex_bridge.rs`, `src/rex_bridge/tests.rs`, `src/rex_ui/install.rs` |
| Linux systemd socket activation `SO_PEERCRED` proof | `src/mux/rex/local.rs`, `src/mux/home.rs`, `src/rex_ui.rs` |
| Rex Rune Lua 5.1 module (`Ctrl+Alt+N` exclusive mode) | `src/rex_ui/module.lua`, `src/rex_ui/install.rs` |
| Read-only diagnostics (`namedrop doctor`) | `src/health.rs`, `src/doctor_ui.rs`, `tests/health.rs` |
| Installer & packaged skills/rules | `src/install.rs`, `scripts/install.sh`, `integrations/`, `tests/integrations.rs` |

## 4. `src/store.rs` Section Index (~8,880 lines)

Submodules live beside `src/store.rs` under `src/store/` (`bridge.rs`, `coordination*.rs`, `delivery_pointer.rs`, `final_reply.rs`, `groups.rs`, `handoff.rs`, `missing_disposition.rs`, `reminders.rs`, `terminal*.rs`). Inside `src/store.rs`:

- **Open / read-only / transactions / purge:** `StateStore` (`open`, `open_read_only`, `with_read_only_timeout`, `transaction`, `purge_worktree`) — ~L170–L360
- **Addresses, bindings & session observations:** `create_pane_address`, `list_pane_addresses`, `bind_pane`, `observe_agent_session` — ~L670–L1500
- **Threads, messages & replay:** `create_thread`, `replay_message` — ~L2370–L3950
- **Context grants & snapshots:** `create_context_grant`, `activate_context_grant` — ~L3950–L4980
- **Mailbox leasing, envelopes & delivery state transitions:** `lease_mailbox_head`, `delivery_envelope`, `transition_delivery_attempt` — ~L4980–L6800
- **Attention items & `StoreError`:** `open_attention_item`, `StoreError` — ~L6820–L7460
