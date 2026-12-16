# Namedrop Quick Reference

One-page cheat sheet for Namedrop (`v2.0.0-rex.1`) on **Rex & Rex Rune** with **`pi`**, **`agy` (Antigravity CLI)**, and **`@terminal`** panes.

## Rex Rune Key Mode & Command Palette

Press **`Ctrl+Alt+N`**, release, then press a key (one-shot exclusive `namedrop` mode; leaves existing bindings untouched):

| Key (`Ctrl+Alt+N` →) | Palette Action | Rex Action | What It Does |
| :--- | :--- | :--- | :--- |
| **`i`** | Name this pane | `namedrop_name` | Name/rename current pane (`rex.ui.input`); syncs block label to `@alias` |
| **`m`** | Manage Namedrop names and agents | `namedrop_manage` | Rename, edit persona, enable/disable delivery, jump, or remove alias |
| **`s`** | Agent status | `namedrop_status` | Floating deterministic status layer (`↑`/`↓` scroll, `R` refresh, `Esc`/`q` close) |
| **`h`** | Namedrop Doctor | `namedrop_doctor` | Floating health report (`R` refresh, `←`/`→` page, `A` ask agent, `Esc` close) |
| **`j`** | Jump to agent | `namedrop_jump` | Cross-session picker focusing any named pane (`session.focus_block`) |
| **`a`** | Spawn named agent | `namedrop_spawn` | 3-step wizard (`pi`/`agy`/`terminal` → split right/down/new tab → alias + persona) |

Open the Rex command palette (**`Ctrl+Shift+P`** → **`Namedrop`** category) or run `rex do namedrop_<name>` for all 6 actions above plus unkeyed session controls:
- **Activate Namedrop** (`namedrop_activate`) · **Pause Namedrop** (`namedrop_pause`) · **Resume Namedrop** (`namedrop_resume`) · **Deactivate Namedrop** (`namedrop_deactivate`) · **About Namedrop** (`namedrop_about`)

## Addressing

| Syntax | Target | Behavior |
| :--- | :--- | :--- |
| **`@alias`** | Agent or terminal in current Rex session | Column-0 routes directly without a local LLM turn; embedded lets your agent coordinate |
| **`#session @alias`** | Named peer in another activated Rex session | Routes on the same local Rex server (terminals require `address allow-remote`) |
| **`#all @alias`** | Every activated Rex session with `@alias` | Fans out to matching agent aliases across local Rex sessions |
| **`@group`** | Saved mention group (1–64 panes) | Expands to current members in this Rex session (`namedrop group set\|list\|remove`) |
| **`@terminal`** | Named shell pane (`--type terminal`) | Runs via `/bin/sh -c` when shell is idle; returns exit code + bounded redacted stdout/stderr |
| **`\@alias`** | Escaped literal text | Stays prose without addressing or waking `@alias` |

> **`@file` picker note:** Namedrop ignores `@` tokens containing `/` or `.` (such as `@src/index.ts` or `@README.md`), emails, and bare `@`. In `pi` or `agy`, if typing `@` opens the TUI file picker popup, press **`Space`** or **`Esc`** to close it and finish typing `@alias`.

## Unified 8-Tool Surface (`pi` & `agy`)

Available identically in `pi` (over `<state>/ipc-<endpoint>.sock`) and `agy` (over stdio `namedrop mcp`):

| Tool | Purpose | Key Parameters |
| :--- | :--- | :--- |
| `namedrop_roster` | List named panes, runtimes, personas, availability, `context_tokens`, groups | `all_sessions?` |
| `namedrop_send` | Send to `@alias`, `#session @alias`, `#all @alias`, `@group`, or `@terminal` | `recipients`, `body`, `urgent?`, `context_refs?`, `handoff?` |
| `namedrop_reply` | Reply to or explicitly settle a delivery attempt | `attempt_id`, `body?`, `no_reply?`, `reason?` |
| `namedrop_inbox` | Inspect queued, inflight, and held deliveries + open attention items | `include_settled?` |
| `namedrop_name` | Name/rename current or target pane; set or clear persona (`""` = Generic) | `alias`, `persona?`, `pane_id?`, `pane_type?` |
| `namedrop_handoff` | Preview sends, read tracked results, or resolve coordinations | `action`, `handoff_id?`, `body?`, `resolution?` |
| `namedrop_context` | List, grant, request, or read bounded pinned git context | `action`, `target?`, `paths?`, `grant_id?`, `attempt_id?` |
| `namedrop_remind` | Set (min 60s), list, or cancel session-scoped reminders | `action`, `delay_seconds?`, `at_unix_ms?`, `message?`, `reminder_id?`, `attempt_id?` |

## `pi` Slash Commands

Invoke with **`/namedrop`** or **`/nd`** (footer badge shows `@alias` or `@alias (N)` pending):

| Command | Effect |
| :--- | :--- |
| `/namedrop status` *(default)* | Bridge connection state, alias, pending count, `REX_BLOCK`/`REX_SESSION`, socket path |
| `/namedrop roster` | Calls `namedrop_roster` for reachable peers |
| `/namedrop name <alias> [persona]` | Names/renames current pane and updates footer badge |
| `/namedrop inbox [--all \| --settled]` | Calls `namedrop_inbox` (add `--all` or `--settled` for settled history) |
| `/namedrop doctor` | Checks `REX_BLOCK`, `<state>/ipc-<endpoint>.sock`, IPC latency, and runs `namedrop doctor` |

## Installed Skills & Docs Map

| Skill | Invocation | Purpose |
| :--- | :--- | :--- |
| **`/namedrop`** | Model + user | Core collaboration rules, addressing, settlement, context, and reminders |
| [**`/namedrop-orchestrate`**](../integrations/skills/namedrop-orchestrate/SKILL.md) | User-only | 5-step multi-pane orchestration workflow using tracked handoffs |
| [**`/namedrop-doctor`**](../integrations/skills/namedrop-doctor/SKILL.md) | User-only | Read-only diagnosis and human-confirmed recovery workflow |

**Docs:** [Run Namedrop on Rex](rex.md) · [Rex Reference](rex-reference.md) · [Operations & Recovery](operations.md) · [Compatibility](compatibility.md)

## Settings & CLI One-Liners

Optional spawn commands in **`~/.config/namedrop/settings.json`** (both optional string arrays; defaults `["pi"]` and `["agy"]`):

```json
{
  "pi_command": ["pi", "--profile", "work"],
  "agy_command": ["agy", "--mode", "auto"]
}
```

```sh
sh scripts/install.sh                 # Build & install all 4 components (add --print-config to skip init.lua edit)
rex config check && rex config reload # Verify and reload Rex config after install or edit
namedrop doctor                       # Read-only health check (exit 0 healthy, 1 attention, 2 unavailable)
namedrop rex sessions                 # Read-only survey of live Rex panes, runtimes, and session IDs
sh scripts/install.sh --remove        # Remove all 4 components (preserves <state>/namedrop.sqlite3)
```
