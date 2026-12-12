# Unified Tools and `/namedrop` Commands

Authoritative parameter schemas, return shapes, runtime differences, and `pi` slash commands for the 8 unified `namedrop_*` tools exposed via `namedrop mcp` (`agy`) and `<state>/ipc.sock` (`pi`).

## `namedrop_roster`

Lists named panes (agents and terminals), aliases, runtimes, personas, live readiness, `context_tokens`, saved groups, and other activated Rex sessions.

| Parameter | Type | Required | Notes |
| :--- | :--- | :--- | :--- |
| `all_sessions` | `boolean` | No | `agy` MCP: when `true`, runs `address.list` with `{"workspaces":"all"}` across every activated Rex session on the server. Default `false` lists the current session. |

- **`pi` runtime note:** The `pi` extension declares `{}` (no parameters) and returns `address.list` for the current Rex session. Inspect other Rex sessions via `namedrop address list --input-json '{"workspaces":"all"}'`.
- **Example (`agy`):**
  ```json
  { "all_sessions": false }
  ```
- **Return shape (`agy`, `all_sessions: false`):**
  ```json
  {
    "addresses": [{ "id": "addr-1", "alias": "reviewer", "pane_id": "block:...", "pane_type": "agent", "persona": "...", "agent_status": "idle", "context_tokens": 14200 }],
    "groups": [{ "alias": "review-team", "members": ["reviewer", "tester"] }],
    "other_sessions": { "count": 1, "aliases": ["ops"] }
  }
  ```

## `namedrop_send`

Sends a message to one or more `@alias`, `#session @alias`, `#all @alias`, `@group`, or `@terminal` recipients.

| Parameter | Type | Required | Notes |
| :--- | :--- | :--- | :--- |
| `recipients` | `string[]` | Yes (`minItems: 1`) | Leading `@` optional (`"reviewer"`, `"@reviewer"`, `"#backend @api"`, `"#all @reviewer"`, `"@team"`, `"@build"`). |
| `body` | `string` | Yes (non-empty) | Message body to deliver. Markdown lists, code, and emphasis are supported. |
| `urgent` | `boolean` | No (`false`) | Steer an active peer mid-turn (`pi`: `deliverAs: "steer"`; `agy`: appends `<state>/urgent/<session>.jsonl` for next `PreInvocation` step). Reserve for time-sensitive interrupts. |
| `context_refs` | `string[]` | No | Optional `@alias` references (`agy` MCP appends `Context references: @...` to `body`). |
| `handoff` | `boolean` (`boolean \| string` on `pi`) | No (`false`) | When `true`, starts a tracked coordination (`handoff.begin`) and attaches its `coordination_id` to the send. |

- **Example:**
  ```json
  {
    "recipients": ["@reviewer"],
    "body": "Audit src/auth.rs for token-expiry edge cases.",
    "handoff": true
  }
  ```
- **Return shape:** Send receipt with `message_id`, `thread_id`, `recipients[]`, `deliveries[]`, `recipient_outlooks[]`, `dispatch` (`"scheduled"` | `"waiting"`), plus `coordination_id` (when `handoff: true`) and `urgent` / `urgent_notified_sessions` (when `urgent: true`).

## `namedrop_reply`

Replies to or settles a delivered attempt explicitly, marking the turn settled so turn-end auto-settlement skips cleanly.

| Parameter | Type | Required | Notes |
| :--- | :--- | :--- | :--- |
| `attempt_id` | `string` | Yes | Delivery attempt ID from `control.attempt_id` or `namedrop_inbox`. |
| `body` | `string` | Conditional | Reply text. Required unless `no_reply: true`. On tracked assignments (`agy` MCP), ending the last line with `work_outcome: completed`, `work_outcome: needs_continuation`, or `work_outcome: blocked: <reason>` populates `work_outcome` (and `blocked_reason`). |
| `no_reply` | `boolean` | No (`false`) | Set `true` to close the attempt via `complete.no-reply` without messaging the sender. |
| `reason` | `string` | No | Optional explanation echoed in the response when settling with `no_reply: true`. |

- **Examples:**
  ```json
  { "attempt_id": "delivery-attempt-42", "body": "Approved; no regressions.\nwork_outcome: completed" }
  ```
  ```json
  { "attempt_id": "delivery-attempt-43", "no_reply": true, "reason": "Informational update noted." }
  ```
- **Return shape:** Reply receipt (`message_id`, `thread_id`, `deliveries[]`, `dispatch`) or no-reply record (`disposition: "no_reply"`, optional `reason`).

## `namedrop_inbox`

Inspects owed envelopes, queued/in-flight/held deliveries, and unresolved attention items for this pane and registered session. Call after context compaction or whenever settlement state is uncertain.

| Parameter | Type | Required | Notes |
| :--- | :--- | :--- | :--- |
| `include_settled` | `boolean` | No (`false`) | `agy` MCP: also returns `settled_handoffs` from `handoff.status` (`include_completed: true`, `limit: 20`). |

- **Return shape (`agy` MCP):**
  ```json
  {
    "envelopes": [],
    "queued": [{ "address_id": "...", "alias": "...", "delivery_id": "...", "created_at_ms": 0 }],
    "inflight": [{ "attempt_id": "...", "address_id": "...", "pane_id": "...", "agent_session_id": "...", "state": "submitted", "created_at_ms": 0 }],
    "held": [{ "attempt_id": "...", "delivery_id": "...", "address_id": "...", "alias": "...", "message_id": "...", "thread_id": "..." }],
    "attention_items": [],
    "held_pointers": {},
    "settled_handoffs": {}
  }
  ```
- **`pi` runtime note:** Returns `delivery.inbox` output (`{ envelopes, held? }`).

## `namedrop_name`

Names or renames a Rex pane and optionally updates its persona or recipient type. Call only on explicit user request.

| Parameter | Type | Required | Notes |
| :--- | :--- | :--- | :--- |
| `alias` | `string` | Yes | Lowercase ASCII kebab-case (`[a-z0-9-]`, no leading/trailing/double `-`); leading `@` optional. |
| `persona` | `string` | No | Up to 1,000 characters; no control or invisible formatting/bidi characters. Pass `""` to reset to Generic. Rejected on terminals. |
| `pane_id` | `string` | No | Target Rex block ID (`block:<uuid>`). Defaults to the current pane. |
| `pane_type` | `"agent" \| "terminal"` | No | Overrides automatic pane type detection. |

- **Example:**
  ```json
  { "alias": "reviewer", "persona": "Reviews Rust changes for correctness and risk", "pane_type": "agent" }
  ```
- **Return shape:** Saved address record (`id`, `alias`, `pane_id`, `pane_type`, `persona`).

## `namedrop_handoff`

Previews sends, reads tracked handoff progress/results, and resolves coordinations.

| Parameter | Type | Required | Notes |
| :--- | :--- | :--- | :--- |
| `action` | `string` | Yes | `agy` MCP: `"results" \| "preview" \| "resolve"`. `pi` IPC also accepts `"begin" \| "status" \| "adopt"`. |
| `handoff_id` | `string` | Conditional | Coordination ID or `message-...` ID for `results` (omit to run `handoff.status`); required coordination ID for `resolve` (and `adopt` on `pi`). |
| `body` | `string` | Conditional | Authored send source (e.g. `"@reviewer check src/mcp.rs"`) for `preview`; consolidated final report for `resolve`; deliverable for `begin`. |
| `resolution` | `"completed" \| "blocked" \| "cancelled"` | No | Outcome for `action: "resolve"` (defaults to `"completed"`). On `agy` MCP, `"completed"` auto-collects current `reconciled_assignments` from `handoff.results`, and `"blocked"` / `"cancelled"` uses `body` as `reason`. |

- **Examples:**
  ```json
  { "action": "preview", "body": "@review-team Check src/auth.rs" }
  ```
  ```json
  { "action": "results", "handoff_id": "coordination-7" }
  ```
  ```json
  { "action": "resolve", "handoff_id": "coordination-7", "resolution": "completed", "body": "Both reviews passed; ready to merge." }
  ```
- **Return shape:** Matches `handoff.preview` (`recipients[]`, outlooks), `handoff.status` / `handoff.results` (`handoffs[]`, `coordinations[]`, `adoptable[]`, `assignments[]`, `freshness`), or `handoff.resolve` (saved resolution and report state).

## `namedrop_context`

Lists, grants, requests, or reads bounded pinned git context across panes in the same workspace.

| Parameter | Type | Required | Notes |
| :--- | :--- | :--- | :--- |
| `action` | `string` | Yes | `agy` MCP: `"list" \| "grant" \| "request" \| "read"`. `pi` IPC dispatches `"publish"` (`snapshot.publish`), `"inspect"` (`context.inspect`), and `"read"` (`context.read`). |
| `target` | `string` | Conditional | `@alias`, `address_id`, or `thread_id` depending on action (`grant` grantee; `list` thread or reference lookup). |
| `paths` | `string[]` | No | Worktree-relative paths pinned as `diff` evidence (`grant`), requested (`request`), or read up to 200 lines each via `git_state` with `file` fallback (`read`; omit `paths` on `read` for the working-context `snapshot`). |
| `grant_id` | `string` | Conditional | Required for `read`; pass on `grant` to fulfill a pending `control.context_request`. |
| `attempt_id` | `string` | Conditional | Required for `request`; optional on `list` or `grant` to resolve thread and sender automatically. |

- **Examples:**
  ```json
  { "action": "grant", "attempt_id": "delivery-attempt-12", "target": "@reviewer", "paths": ["src/mcp.rs"] }
  ```
  ```json
  { "action": "read", "grant_id": "context-grant-5", "paths": ["src/mcp.rs"] }
  ```
- **Return shape:** `list` returns `{ contexts }` or envelope/inspect metadata; `grant` returns `snapshot.publish` output with created grants; `request` returns the bound context-request reply receipt; `read` returns the snapshot or `{ grant_id, reads: [{ path, result }] }`.

## `namedrop_remind`

Schedules, lists, or cancels session-scoped reminders bound to this exact agent session and pane.

| Parameter | Type | Required | Notes |
| :--- | :--- | :--- | :--- |
| `action` | `"set" \| "list" \| "cancel"` | Yes | Operation to run. |
| `delay_seconds` | `integer` | Conditional | Relative delay in seconds (`>= 60`). Mutually exclusive with `at_unix_ms` on `set`. |
| `at_unix_ms` | `integer` | Conditional | Absolute Unix timestamp in milliseconds (`>= 1`, converted to UTC RFC 3339). Mutually exclusive with `delay_seconds` on `set`. |
| `message` | `string` | Conditional | Short task note (e.g. `"Tag the release."`) without naming who to remind. Required on `set`. |
| `reminder_id` | `string` | Conditional | Reminder ID to cancel. Required on `cancel`. |
| `attempt_id` | `string` | No | Links the reminder to an incoming delivery's `message_id` via `in_reply_to`. |

- **Example:**
  ```json
  { "action": "set", "delay_seconds": 300, "message": "Check CI status" }
  ```
- **Return shape:** `set` returns `{ reminder_id, ... }`; `list` returns `{ reminders: [...] }`; `cancel` returns cancellation confirmation.

## `pi` Slash Commands (`/namedrop` and `/nd`)

Inside `pi`, both `/namedrop` and `/nd` expose the same 5 subcommands:

| Command | Action |
| :--- | :--- |
| `/namedrop` or `/namedrop status` | Shows bridge connection state, `@alias`, pending count, `REX_BLOCK`, `REX_SESSION`, space ID, and `<state>/ipc.sock` path. |
| `/namedrop roster` | Calls `namedrop_roster` and prints named panes in this Rex session. |
| `/namedrop name <alias> [persona]` | Calls `namedrop_name` for the current pane and updates the `@alias` footer badge. |
| `/namedrop inbox [--all \| --settled]` | Calls `namedrop_inbox` (`--all` or `--settled` sets `include_settled: true`). |
| `/namedrop doctor` | Checks `REX_BLOCK`, socket presence, live IPC round-trip latency, and runs `namedrop doctor`. |
