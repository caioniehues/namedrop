import type { AgentToolResult, ExtensionAPI, ExtensionContext } from "@earendil-works/pi-coding-agent";
import { Type } from "typebox";

import { NamedropIpcError, type NamedropIpcClient } from "./ipc-client.ts";

export interface NamedropToolBridge {
  isInRex(): boolean;
  ensureReady(ctx: ExtensionContext): Promise<NamedropIpcClient>;
  markExplicitSettled(): void;
  onToolSuccess?(
    toolName: string,
    args: Record<string, unknown>,
    result: unknown,
    ctx: ExtensionContext,
  ): void;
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

function stringEnum<T extends readonly string[]>(values: T, description: string) {
  return Type.Unsafe<T[number]>({
    type: "string",
    enum: [...values],
    description,
  });
}

function formatToolResultText(result: unknown): string {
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

function cleanArgs(params: Record<string, unknown>): Record<string, unknown> {
  const cleaned: Record<string, unknown> = {};
  for (const [key, value] of Object.entries(params)) {
    if (value !== undefined) {
      cleaned[key] = value;
    }
  }
  return cleaned;
}

async function invokeBridgeTool(
  bridge: NamedropToolBridge,
  ctx: ExtensionContext,
  toolName: NamedropToolName,
  params: Record<string, unknown>,
  onSuccess?: (result: unknown) => void,
): Promise<AgentToolResult<unknown>> {
  if (!bridge.isInRex()) {
    return toolError(
      "Namedrop requires a Rex pane (REX_BLOCK is not set). Launch pi inside Rex to collaborate with peers.",
      { error: "not_in_rex", tool: toolName },
    );
  }

  let client: NamedropIpcClient;
  try {
    client = await bridge.ensureReady(ctx);
  } catch (err) {
    const message = err instanceof Error ? err.message : String(err);
    return toolError(
      `Namedrop bridge is unreachable (${message}). Run /namedrop doctor or start the bridge with \`namedrop rex ensure --from-server\`.`,
      { error: "unreachable", detail: message, tool: toolName },
    );
  }

  const args = cleanArgs(params);
  try {
    const result = await client.callTool(toolName, args);
    onSuccess?.(result);
    bridge.onToolSuccess?.(toolName, args, result, ctx);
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

export function registerNamedropTools(pi: ExtensionAPI, bridge: NamedropToolBridge): void {
  // 1. namedrop_roster
  pi.registerTool({
    name: "namedrop_roster",
    label: "Namedrop Roster",
    description:
      "List named agents, terminals, and panes reachable from this Rex space, including their aliases, personas, pane IDs, and current status.",
    promptSnippet: "List reachable Namedrop agents and panes",
    annotations: { readOnlyHint: true },
    parameters: Type.Object({}),
    execute: async (_toolCallId, _params, _signal, _onUpdate, ctx) =>
      invokeBridgeTool(bridge, ctx, "namedrop_roster", {}),
  });

  // 2. namedrop_send
  pi.registerTool({
    name: "namedrop_send",
    label: "Namedrop Send",
    description:
      "Send a message to one or more Namedrop recipients (aliases, groups, or cross-session handles), optionally marking it urgent, attaching context references, or starting/joining a handoff.",
    promptSnippet: "Send a message to Namedrop peers",
    parameters: Type.Object({
      recipients: Type.Array(Type.String(), {
        minItems: 1,
        description: "One or more recipient aliases or handles (e.g. '@backend', '#session @backend', '@group').",
      }),
      body: Type.String({
        description: "Message body to deliver to the recipients.",
      }),
      urgent: Type.Optional(
        Type.Boolean({
          description: "If true, deliver immediately as a steering interrupt instead of a follow-up.",
        }),
      ),
      context_refs: Type.Optional(
        Type.Array(Type.String(), {
          description: "Optional file paths or context grant IDs to attach with the message.",
        }),
      ),
      handoff: Type.Optional(
        Type.Union([Type.Boolean(), Type.String()], {
          description: "Optional handoff flag (true to begin tracked delegation) or existing handoff/coordination ID.",
        }),
      ),
    }),
    execute: async (_toolCallId, params, _signal, _onUpdate, ctx) =>
      invokeBridgeTool(bridge, ctx, "namedrop_send", params),
  });

  // 3. namedrop_reply
  pi.registerTool({
    name: "namedrop_reply",
    label: "Namedrop Reply",
    description:
      "Reply to or settle a delivered Namedrop message using its attempt_id. Pass body to reply, or no_reply: true (with optional reason) to settle without sending a message back.",
    promptSnippet: "Reply to or settle a Namedrop delivery",
    parameters: Type.Object({
      attempt_id: Type.String({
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
    }),
    execute: async (_toolCallId, params, _signal, _onUpdate, ctx) =>
      invokeBridgeTool(bridge, ctx, "namedrop_reply", params, () => {
        bridge.markExplicitSettled();
      }),
  });

  // 4. namedrop_inbox
  pi.registerTool({
    name: "namedrop_inbox",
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
    }),
    execute: async (_toolCallId, params, _signal, _onUpdate, ctx) =>
      invokeBridgeTool(bridge, ctx, "namedrop_inbox", params),
  });

  // 5. namedrop_name
  pi.registerTool({
    name: "namedrop_name",
    label: "Namedrop Name",
    description:
      "Assign or update a Namedrop alias (and optional persona or pane type) for the current Rex pane or a specified pane_id.",
    promptSnippet: "Name a Rex pane in Namedrop",
    parameters: Type.Object({
      alias: Type.String({
        description: "Alias to assign (with or without leading '@').",
      }),
      persona: Type.Optional(
        Type.String({
          description: "Optional role or persona description for this agent.",
        }),
      ),
      pane_id: Type.Optional(
        Type.String({
          description: "Optional Rex pane/block ID to name; defaults to the current pane.",
        }),
      ),
      pane_type: Type.Optional(
        stringEnum(["agent", "terminal"] as const, "Optional pane type override: 'agent' or 'terminal'."),
      ),
    }),
    execute: async (_toolCallId, params, _signal, _onUpdate, ctx) =>
      invokeBridgeTool(bridge, ctx, "namedrop_name", params),
  });

  // 6. namedrop_handoff
  pi.registerTool({
    name: "namedrop_handoff",
    label: "Namedrop Handoff",
    description:
      "Manage multi-step coordinated handoffs: begin, inspect status/results, adopt, preview, or resolve a handoff.",
    promptSnippet: "Manage Namedrop coordinated handoffs",
    parameters: Type.Object({
      action: Type.String({
        description: "Handoff action: 'begin', 'status', 'results', 'resolve', 'adopt', or 'preview'.",
      }),
      handoff_id: Type.Optional(
        Type.String({
          description: "Handoff or coordination ID (required for results, resolve, adopt).",
        }),
      ),
      body: Type.Optional(
        Type.String({
          description: "Deliverable description (for 'begin') or report/body text (for 'resolve').",
        }),
      ),
      resolution: Type.Optional(
        Type.String({
          description: "Resolution outcome when resolving a handoff (e.g. 'completed', 'blocked', 'cancelled').",
        }),
      ),
    }),
    execute: async (_toolCallId, params, _signal, _onUpdate, ctx) =>
      invokeBridgeTool(bridge, ctx, "namedrop_handoff", params),
  });

  // 7. namedrop_context
  pi.registerTool({
    name: "namedrop_context",
    label: "Namedrop Context",
    description:
      "Share, inspect, read, publish, request, grant, revoke, or decline working-tree context across Namedrop peers.",
    promptSnippet: "Manage Namedrop shared context",
    parameters: Type.Object({
      action: Type.String({
        description: "Context action: 'inspect', 'read', 'publish', 'grant', 'revoke', 'request', or 'decline'.",
      }),
      target: Type.Optional(
        Type.String({
          description: "Target alias or pane for context sharing or requests.",
        }),
      ),
      paths: Type.Optional(
        Type.Array(Type.String(), {
          description: "File or directory paths to include in a snapshot or grant.",
        }),
      ),
      grant_id: Type.Optional(
        Type.String({
          description: "Context grant ID to read, revoke, or decline.",
        }),
      ),
      attempt_id: Type.Optional(
        Type.String({
          description: "Optional delivery attempt ID associated with the context operation.",
        }),
      ),
    }),
    execute: async (_toolCallId, params, _signal, _onUpdate, ctx) =>
      invokeBridgeTool(bridge, ctx, "namedrop_context", params),
  });

  // 8. namedrop_remind
  pi.registerTool({
    name: "namedrop_remind",
    label: "Namedrop Remind",
    description:
      "Schedule, list, or cancel delayed Namedrop reminders that wake this session after a delay or at a timestamp.",
    promptSnippet: "Schedule or manage Namedrop reminders",
    parameters: Type.Object({
      action: Type.String({
        description: "Reminder action: 'set', 'list', or 'cancel'.",
      }),
      delay_seconds: Type.Optional(
        Type.Number({
          description: "Delay in seconds from now before the reminder fires (for action 'set').",
        }),
      ),
      at_unix_ms: Type.Optional(
        Type.Number({
          description: "Absolute Unix timestamp in milliseconds when the reminder fires (for action 'set').",
        }),
      ),
      message: Type.Optional(
        Type.String({
          description: "Short reminder note to deliver when the reminder fires.",
        }),
      ),
      reminder_id: Type.Optional(
        Type.String({
          description: "Reminder ID to cancel (for action 'cancel').",
        }),
      ),
      attempt_id: Type.Optional(
        Type.String({
          description: "Optional delivery attempt ID to associate with the reminder.",
        }),
      ),
    }),
    execute: async (_toolCallId, params, _signal, _onUpdate, ctx) =>
      invokeBridgeTool(bridge, ctx, "namedrop_remind", params),
  });
}
