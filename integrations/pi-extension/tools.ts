import { stripVTControlCharacters } from "node:util";
import type { AgentToolResult, ExtensionAPI, ExtensionContext, ToolDefinition } from "@earendil-works/pi-coding-agent";
import { Text } from "@earendil-works/pi-tui";
import { Type } from "typebox";

import { isRecord, NamedropIpcError, type NamedropIpcClient } from "./ipc-client.ts";

// Pi Text interprets terminal escapes. Only the theme may supply them.
export function terminalText(text: string): string {
  return stripVTControlCharacters(text).replace(/[\x00-\x08\x0b-\x1f\x7f-\x9f]/g, "");
}

function receiptSummary(details: unknown): string | undefined {
  if (!isRecord(details) || details.dispatch_error || details.error || details.dispatch === "waiting") return;
  if (details.disposition === "no_reply") return "Closed without reply";
  if (details.disposition === "reply") return "Reply recorded";
  if (Array.isArray(details.envelopes)) {
    const count = details.envelopes.length;
    return count + (count === 1 ? " message" : " messages");
  }
  if (Array.isArray(details.deliveries)) {
    const count = details.deliveries.length;
    return count + (count === 1 ? " delivery" : " deliveries");
  }
  return undefined;
}

const renderReceipt: NonNullable<ToolDefinition["renderResult"]> = (result, options, _theme, context) => {
  if (!options.expanded && !options.isPartial && !context.isError) {
    const summary = receiptSummary(result.details);
    if (summary) return new Text(summary + " · " + context.keyHint("app.tools.expand", "details"), 0, 0);
  }
  const text = result.content.map(part => part.type === "text" ? part.text : "").join("\n");
  return new Text(terminalText(text), 0, 0);
};

export interface NamedropToolBridge {
  readonly ensureReady: (ctx: ExtensionContext, signal?: AbortSignal) => Promise<NamedropIpcClient>;
  readonly markExplicitSettled: (attemptId: string) => void;
  readonly onToolSuccess: (
    toolName: NamedropToolName,
    args: Record<string, unknown>,
    result: unknown,
    ctx: ExtensionContext,
  ) => void;
}

export const NAMEDROP_TOOL_NAMES = [
  "namedrop_roster",
  "namedrop_send",
  "namedrop_reply",
  "namedrop_inbox",
  "namedrop_name",
  "namedrop_handoff",
  "namedrop_context",
  "namedrop_remind",
] as const;

export type NamedropToolName = (typeof NAMEDROP_TOOL_NAMES)[number];

/** How Pi exposes the 8 unified tools: codemode scripts by default, or direct. */
export type NamedropToolExposure = "codemode" | "direct";

export const NAMEDROP_TOOL_NAMESPACE = {
  name: "namedrop",
  description: "Namedrop peer management, handoffs, shared context, and reminders",
} as const;

function stringEnum<T extends readonly string[]>(values: T, description: string) {
  return Type.Unsafe<T[number]>({
    type: "string",
    enum: [...values],
    description,
  });
}

export function formatToolResultText(result: unknown): string {
  if (typeof result === "string") {
    return result;
  }
  if (result === undefined || result === null) {
    return "ok";
  }
  return JSON.stringify(result, null, 2);
}

function toolError(text: string, details: Record<string, unknown>): AgentToolResult<unknown> {
  return {
    isError: true,
    content: [{ type: "text", text }],
    details,
  };
}

async function invokeBridgeTool(
  bridge: NamedropToolBridge,
  ctx: ExtensionContext,
  toolName: NamedropToolName,
  params: Record<string, unknown>,
  signal: AbortSignal | undefined,
  onSuccess?: (result: unknown) => void,
): Promise<AgentToolResult<unknown>> {
  if (signal?.aborted) {
    return toolError(`Namedrop tool '${toolName}' was cancelled.`, {
      error: "aborted",
      tool: toolName,
    });
  }

  let client: NamedropIpcClient;
  try {
    client = await bridge.ensureReady(ctx, signal);
  } catch (err) {
    if (err instanceof NamedropIpcError && err.code === "aborted") {
      return toolError(`Namedrop tool '${toolName}' was cancelled.`, {
        error: "aborted",
        tool: toolName,
      });
    }
    const message = err instanceof Error ? err.message : String(err);
    return toolError(
      `Namedrop bridge is unreachable (${message}). Run /namedrop doctor or start the bridge with \`namedrop rex ensure\`.`,
      { error: "unreachable", detail: message, tool: toolName },
    );
  }

  try {
    const result = await client.callTool(toolName, params, signal);
    onSuccess?.(result);
    bridge.onToolSuccess(toolName, params, result, ctx);
    return {
      content: [{ type: "text", text: formatToolResultText(result) }],
      details: result,
    };
  } catch (err) {
    if (err instanceof NamedropIpcError) {
      if (err.code === "unreachable" || err.code === "closed") {
        return toolError(
          `Namedrop bridge connection failed during ${toolName}: ${err.message}. Run /namedrop doctor to check the bridge.`,
          { error: err.code, detail: err.message, tool: toolName },
        );
      }
      return toolError(err.message, { error: err.code, tool: toolName });
    }
    const message = err instanceof Error ? err.message : String(err);
    return toolError(`Namedrop tool '${toolName}' failed: ${message}`, {
      error: "unknown",
      detail: message,
      tool: toolName,
    });
  }
}

export function registerNamedropTools(
  pi: ExtensionAPI,
  bridge: NamedropToolBridge,
  exposure: NamedropToolExposure = "codemode",
): void {
  // 1. namedrop_roster
  pi.registerTool({
    exposure,
    namespace: NAMEDROP_TOOL_NAMESPACE,
    name: "namedrop_roster",
    label: "Namedrop Roster",
    description:
      "List named agents, terminals, and panes reachable from this Rex space (or all activated Rex sessions when all_sessions is true), including their aliases, personas, pane IDs, and current status.",
    promptSnippet: "List reachable Namedrop agents and panes",
    annotations: { readOnlyHint: true },
    parameters: Type.Object({
      all_sessions: Type.Optional(
        Type.Boolean({
          description: "When true, list named panes across all activated Rex sessions on this server.",
        }),
      ),
    }, { additionalProperties: false }),
    execute: async (_toolCallId, params, signal, _onUpdate, ctx) =>
      invokeBridgeTool(bridge, ctx, "namedrop_roster", params, signal),
  });

  // 2. namedrop_send
  pi.registerTool({
    exposure,
    namespace: NAMEDROP_TOOL_NAMESPACE,
    name: "namedrop_send",
    renderResult: renderReceipt,
    label: "Namedrop Send",
    description:
      "Send a message to one or more Namedrop recipients (aliases, groups, terminals, or cross-session handles), optionally marking it urgent, attaching context references/evidence, or starting/joining a handoff.",
    promptSnippet: "Send a message to Namedrop peers",
    parameters: Type.Object({
      recipients: Type.Array(Type.String({ minLength: 1 }), {
        minItems: 1,
        description:
          "One or more recipient aliases or handles (e.g. '@backend', '#session @backend', '#all @backend', '@group', '@terminal').",
      }),
      body: Type.String({
        minLength: 1,
        description: "Message body to deliver to the recipients.",
      }),
      urgent: Type.Optional(
        Type.Boolean({
          description:
            "Mark this message as urgent. Active Pi and agy agents also receive normal messages during work.",
        }),
      ),
      context_refs: Type.Optional(
        Type.Array(Type.String({ minLength: 1 }), {
          description:
            "Optional @alias context references, worktree-relative file paths (pinned as diff evidence), or pending context-grant IDs to attach with the message.",
        }),
      ),
      handoff: Type.Optional(
        Type.Union([Type.Boolean(), Type.String({ minLength: 1 })], {
          description: "Optional handoff flag (true to begin tracked delegation) or existing coordination ID.",
        }),
      ),
    }, { additionalProperties: false }),
    execute: async (_toolCallId, params, signal, _onUpdate, ctx) =>
      invokeBridgeTool(bridge, ctx, "namedrop_send", params, signal),
  });

  // 3. namedrop_reply
  pi.registerTool({
    exposure,
    namespace: NAMEDROP_TOOL_NAMESPACE,
    name: "namedrop_reply",
    renderResult: renderReceipt,
    label: "Namedrop Reply",
    description:
      "Reply to or settle a delivered Namedrop message using its attempt_id. Pass body to reply, or no_reply: true (with optional reason) to settle without sending a message back.",
    promptSnippet: "Reply to or settle a Namedrop delivery",
    parameters: Type.Object({
      attempt_id: Type.String({
        minLength: 1,
        description: "Delivery attempt ID from the incoming Namedrop envelope.",
      }),
      body: Type.Optional(
        Type.String({
          description: "Reply text to send back to the sender.",
        }),
      ),
      no_reply: Type.Optional(
        Type.Boolean({
          description: "Set true to settle the delivery without sending a reply back.",
        }),
      ),
      reason: Type.Optional(
        Type.String({
          description: "Optional reason when settling with no_reply or declining.",
        }),
      ),
    }, { additionalProperties: false }),
    execute: async (_toolCallId, params, signal, _onUpdate, ctx) =>
      invokeBridgeTool(bridge, ctx, "namedrop_reply", params, signal, () => {
        bridge.markExplicitSettled(params.attempt_id);
      }),
  });

  // 4. namedrop_inbox
  pi.registerTool({
    exposure,
    namespace: NAMEDROP_TOOL_NAMESPACE,
    name: "namedrop_inbox",
    renderResult: renderReceipt,
    label: "Namedrop Inbox",
    description:
      "Inspect pending Namedrop deliveries waiting for this pane, or include already-settled deliveries.",
    promptSnippet: "Inspect Namedrop inbox deliveries",
    annotations: { readOnlyHint: true },
    parameters: Type.Object({
      include_settled: Type.Optional(
        Type.Boolean({
          description: "If true, include already-settled deliveries in addition to pending ones.",
        }),
      ),
    }, { additionalProperties: false }),
    execute: async (_toolCallId, params, signal, _onUpdate, ctx) =>
      invokeBridgeTool(bridge, ctx, "namedrop_inbox", params, signal),
  });

  // 5. namedrop_name
  pi.registerTool({
    name: "namedrop_name",
    label: "Namedrop Name",
    exposure,
    namespace: NAMEDROP_TOOL_NAMESPACE,
    description:
      "Assign or update a Namedrop alias (and optional persona or pane type) for the current Rex pane or a specified pane_id.",
    promptSnippet: "Name a Rex pane in Namedrop",
    parameters: Type.Object({
      alias: Type.String({
        minLength: 1,
        description: "Alias to assign (with or without leading '@').",
      }),
      persona: Type.Optional(
        Type.String({
          description: "Optional role or persona description for this agent.",
        }),
      ),
      pane_id: Type.Optional(
        Type.String({
          minLength: 1,
          description: "Optional Rex pane/block ID to name; defaults to the current pane.",
        }),
      ),
      pane_type: Type.Optional(
        stringEnum(["agent", "terminal"] as const, "Optional pane type override: 'agent' or 'terminal'."),
      ),
    }, { additionalProperties: false }),
    execute: async (_toolCallId, params, signal, _onUpdate, ctx) =>
      invokeBridgeTool(bridge, ctx, "namedrop_name", params, signal),
  });

  // 6. namedrop_handoff
  pi.registerTool({
    name: "namedrop_handoff",
    label: "Namedrop Handoff",
    exposure,
    namespace: NAMEDROP_TOOL_NAMESPACE,
    description:
      "Manage multi-step coordinated handoffs: begin, inspect status/results, adopt, preview, or resolve a handoff.",
    promptSnippet: "Manage Namedrop coordinated handoffs",
    parameters: Type.Object({
      action: stringEnum(
        ["begin", "status", "results", "resolve", "adopt", "preview"] as const,
        "Handoff action: 'begin', 'status', 'results', 'resolve', 'adopt', or 'preview'.",
      ),
      handoff_id: Type.Optional(
        Type.String({
          minLength: 1,
          description: "Coordination ID or message ID (for results, resolve, or adopt).",
        }),
      ),
      body: Type.Optional(
        Type.String({
          description:
            "Authored send source (for 'preview'), deliverable description (for 'begin'), or consolidated report/reason (for 'resolve').",
        }),
      ),
      resolution: Type.Optional(
        stringEnum(
          ["completed", "blocked", "cancelled"] as const,
          "Resolution outcome when resolving a handoff (defaults to 'completed').",
        ),
      ),
    }, { additionalProperties: false }),
    execute: async (_toolCallId, params, signal, _onUpdate, ctx) =>
      invokeBridgeTool(bridge, ctx, "namedrop_handoff", params, signal),
  });

  // 7. namedrop_context
  pi.registerTool({
    name: "namedrop_context",
    label: "Namedrop Context",
    exposure,
    namespace: NAMEDROP_TOOL_NAMESPACE,
    description:
      "List/inspect, grant/publish, request, read, or decline working-tree context across Namedrop peers in the same workspace.",
    promptSnippet: "Manage Namedrop shared context",
    parameters: Type.Object({
      action: stringEnum(
        ["list", "inspect", "read", "publish", "grant", "request", "decline"] as const,
        "Context action: 'list' (alias 'inspect'), 'grant' (alias 'publish'), 'request', 'read', or 'decline'.",
      ),
      target: Type.Optional(
        Type.String({
          minLength: 1,
          description: "Target @alias, address_id, or thread_id for context sharing or inspection.",
        }),
      ),
      paths: Type.Optional(
        Type.Array(Type.String({ minLength: 1 }), {
          description: "Worktree-relative paths to pin as diff evidence or read.",
        }),
      ),
      grant_id: Type.Optional(
        Type.String({
          minLength: 1,
          description: "Context grant ID to read, fulfill on grant/publish, or decline.",
        }),
      ),
      attempt_id: Type.Optional(
        Type.String({
          minLength: 1,
          description: "Delivery attempt ID associated with the context operation.",
        }),
      ),
    }, { additionalProperties: false }),
    execute: async (_toolCallId, params, signal, _onUpdate, ctx) =>
      invokeBridgeTool(bridge, ctx, "namedrop_context", params, signal),
  });

  // 8. namedrop_remind
  pi.registerTool({
    name: "namedrop_remind",
    label: "Namedrop Remind",
    exposure,
    namespace: NAMEDROP_TOOL_NAMESPACE,
    description:
      "Schedule, list, or cancel delayed Namedrop reminders that wake this session after a delay or at a timestamp.",
    promptSnippet: "Schedule or manage Namedrop reminders",
    parameters: Type.Object({
      action: stringEnum(
        ["set", "list", "cancel"] as const,
        "Reminder action: 'set', 'list', or 'cancel'.",
      ),
      delay_seconds: Type.Optional(
        Type.Integer({
          minimum: 60,
          description: "Delay in seconds from now before the reminder fires (minimum 60, for action 'set').",
        }),
      ),
      at_unix_ms: Type.Optional(
        Type.Integer({
          minimum: 1,
          description: "Absolute Unix timestamp in milliseconds when the reminder fires (for action 'set').",
        }),
      ),
      message: Type.Optional(
        Type.String({
          minLength: 1,
          description: "Short reminder note to deliver when the reminder fires.",
        }),
      ),
      reminder_id: Type.Optional(
        Type.String({
          minLength: 1,
          description: "Reminder ID to cancel (for action 'cancel').",
        }),
      ),
      attempt_id: Type.Optional(
        Type.String({
          minLength: 1,
          description: "Optional delivery attempt ID to associate with the reminder.",
        }),
      ),
    }, { additionalProperties: false }),
    execute: async (_toolCallId, params, signal, _onUpdate, ctx) =>
      invokeBridgeTool(bridge, ctx, "namedrop_remind", params, signal),
  });
}
