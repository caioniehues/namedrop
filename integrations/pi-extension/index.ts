import fs from "node:fs";

import type {
  AgentBeforeSettleEvent,
  AgentEndEvent,
  BeforeAgentStartEvent,
  BeforeAgentStartEventResult,
  ExtensionAPI,
  ExtensionCommandContext,
  ExtensionContext,
  InputEvent,
  InputEventResult,
  SessionShutdownEvent,
  SessionStartEvent,
  TurnEndEvent,
} from "@earendil-works/pi-coding-agent";

import {
  NamedropIpcClient,
  resolveNamedropBin,
  resolveNamedropSocketPath,
  type AgentState,
  type AliasChangedEvent,
  type HelloPayload,
  type HelloResult,
  type PushDeliveryEvent,
} from "./ipc-client.ts";
import { registerNamedropTools } from "./tools.ts";

export { NamedropIpcClient, NamedropIpcError, resolveNamedropBin, resolveNamedropSocketPath } from "./ipc-client.ts";
export { NAMEDROP_TOOL_NAMES, registerNamedropTools } from "./tools.ts";

const STATUS_KEY = "namedrop";
const CUSTOM_TYPE = "namedrop";
const COMMAND_SUBCOMMANDS = ["status", "roster", "name", "inbox", "doctor"] as const;

/**
 * Fast-path detector for column-0 `@handle` or `#session @handle` mentions.
 * Rejects file-path mentions (`@src/index.ts`, `@README.md`), emails, bare `@`,
 * indented mentions, escaped `\@handle`, and plain `# Heading` lines.
 */
const COLUMN_ZERO_MENTION_RE =
  /^(?:(?:#[A-Za-z0-9][A-Za-z0-9_.-]*\s+)+)?@[A-Za-z0-9][A-Za-z0-9_-]*(?:$|[\s,:;!?])/;

export function isPotentialColumnZeroMention(text: string): boolean {
  return COLUMN_ZERO_MENTION_RE.test(text);
}

export function formatStatusBadge(alias: string | null, pending: number): string | undefined {
  if (!alias) return undefined;
  const normalized = alias.startsWith("@") ? alias : `@${alias}`;
  return pending > 0 ? `${normalized} (${pending})` : normalized;
}

export interface NamedropExtensionOptions {
  env?: NodeJS.ProcessEnv;
  socketPath?: string;
  namedropBin?: string;
  requestTimeoutMs?: number;
  connectTimeoutMs?: number;
  initialBackoffMs?: number;
  maxBackoffMs?: number;
  ensureCooldownMs?: number;
  ensureConnectRetries?: number;
  autoEnsure?: boolean;
  spawnEnsure?: () => void;
}

function modelIdOf(ctx: ExtensionContext): string | undefined {
  const id = ctx.model?.id?.trim();
  return id && id.length > 0 ? id : undefined;
}

function contextTokensOf(ctx: ExtensionContext): number | undefined {
  const tokens = ctx.getContextUsage?.()?.tokens;
  return typeof tokens === "number" && Number.isFinite(tokens) ? tokens : undefined;
}

function extractMessageText(message: unknown): string {
  if (typeof message !== "object" || message === null) return "";
  const record = message as { role?: unknown; content?: unknown };
  if (record.role !== "assistant") return "";
  if (typeof record.content === "string") {
    return record.content.trim();
  }
  if (!Array.isArray(record.content)) return "";
  const parts: string[] = [];
  for (const block of record.content) {
    if (
      typeof block === "object" &&
      block !== null &&
      (block as { type?: unknown }).type === "text" &&
      typeof (block as { text?: unknown }).text === "string"
    ) {
      const text = (block as { text: string }).text;
      if (text.length > 0) parts.push(text);
    }
  }
  return parts.join("\n").trim();
}

function extractLastAssistantFromList(messages: readonly unknown[] | undefined): string {
  if (!messages) return "";
  for (let i = messages.length - 1; i >= 0; i -= 1) {
    const text = extractMessageText(messages[i]);
    if (text.length > 0) return text;
  }
  return "";
}

function extractFinalAssistantText(event: AgentBeforeSettleEvent, fallback: string): string {
  const fromContext = extractLastAssistantFromList(event.context?.contextMessages);
  if (fromContext.length > 0) return fromContext;
  const fromLlm = extractLastAssistantFromList(event.context?.llmMessages);
  if (fromLlm.length > 0) return fromLlm;
  return fallback;
}

function formatCommandResult(value: unknown): string {
  if (typeof value === "string") return value;
  if (value === undefined || value === null) return "ok";
  return JSON.stringify(value, null, 2);
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

export default function piNamedrop(pi: ExtensionAPI, options: NamedropExtensionOptions = {}): void {
  const env = options.env ?? process.env;

  let client: NamedropIpcClient | undefined;
  let currentCtx: ExtensionContext | undefined;
  let currentSessionId: string | undefined;
  let currentAlias: string | null = null;
  let spaceId: string | null = null;
  let pendingCount = 0;
  let isWorking = false;
  let explicitSettled = false;
  let lastAssistantText = "";

  function getRexBlock(): string | undefined {
    const value = env.REX_BLOCK?.trim();
    return value && value.length > 0 ? value : undefined;
  }

  function getRexSession(): string | undefined {
    const value = env.REX_SESSION?.trim();
    return value && value.length > 0 ? value : undefined;
  }

  function isInRex(): boolean {
    return getRexBlock() !== undefined;
  }

  function updateStatusBadge(ctx: ExtensionContext | undefined = currentCtx): void {
    if (!ctx) return;
    ctx.ui.setStatus(STATUS_KEY, formatStatusBadge(currentAlias, pendingCount));
  }

  function applyHelloResult(result: HelloResult, ctx: ExtensionContext | undefined = currentCtx): void {
    if (result.alias !== undefined) {
      currentAlias = result.alias ?? null;
    }
    if (result.space_id !== undefined) {
      spaceId = result.space_id ?? null;
    }
    if (typeof result.pending === "number" && Number.isFinite(result.pending)) {
      pendingCount = Math.max(0, result.pending);
    }
    updateStatusBadge(ctx);
  }

  function buildHelloPayload(ctx: ExtensionContext, state: AgentState): HelloPayload {
    const rexBlock = getRexBlock() ?? "";
    const rexSession = getRexSession();
    const model = modelIdOf(ctx);
    const contextTokens = contextTokensOf(ctx);
    return {
      runtime: "pi",
      session_id: ctx.sessionManager.getSessionId(),
      rex_block: rexBlock,
      ...(rexSession ? { rex_session: rexSession } : {}),
      cwd: ctx.cwd,
      ...(model ? { model } : {}),
      state,
      ...(contextTokens !== undefined ? { context_tokens: contextTokens } : {}),
    };
  }

  function handlePushDelivery(activeClient: NamedropIpcClient, event: PushDeliveryEvent): void {
    const deliverAs = event.urgent || event.mode === "steer" ? "steer" : "followUp";
    try {
      pi.sendMessage(
        {
          customType: CUSTOM_TYPE,
          content: event.envelope,
          display: true,
          details: {
            attempt_id: event.attempt_id,
            delivery_id: event.delivery_id,
            message_id: event.message_id,
            thread_id: event.thread_id,
            sender: event.sender,
            urgent: event.urgent,
          },
        },
        {
          triggerTurn: true,
          deliverAs,
        },
      );
      void activeClient
        .deliveryAck({
          attempt_id: event.attempt_id,
          accepted: true,
        })
        .catch(() => {});
    } catch (err) {
      const error = err instanceof Error ? err.message : String(err);
      void activeClient
        .deliveryAck({
          attempt_id: event.attempt_id,
          accepted: false,
          error,
        })
        .catch(() => {});
    }
  }

  function handleAliasChanged(event: AliasChangedEvent): void {
    currentAlias = event.alias ?? null;
    pendingCount = Math.max(0, event.pending);
    updateStatusBadge(currentCtx);
  }

  function getOrCreateClient(): NamedropIpcClient {
    if (client && !client.disposed) {
      return client;
    }
    const created = new NamedropIpcClient({
      env,
      socketPath: options.socketPath,
      namedropBin: options.namedropBin,
      requestTimeoutMs: options.requestTimeoutMs,
      connectTimeoutMs: options.connectTimeoutMs,
      initialBackoffMs: options.initialBackoffMs,
      maxBackoffMs: options.maxBackoffMs,
      ensureCooldownMs: options.ensureCooldownMs,
      ensureConnectRetries: options.ensureConnectRetries,
      autoEnsure: options.autoEnsure,
      spawnEnsure: options.spawnEnsure,
      onPushDelivery: (event) => handlePushDelivery(created, event),
      onAliasChanged: (event) => handleAliasChanged(event),
      onReconnect: (helloResult) => applyHelloResult(helloResult, currentCtx),
    });
    client = created;
    return created;
  }

  async function ensureReady(ctx: ExtensionContext): Promise<NamedropIpcClient> {
    currentCtx = ctx;
    const sessionId = ctx.sessionManager.getSessionId();
    const active = getOrCreateClient();
    const needsHello = !active.connected || currentSessionId !== sessionId;
    if (needsHello) {
      const payload = buildHelloPayload(ctx, isWorking ? "working" : "idle");
      const result = await active.hello(payload);
      currentSessionId = sessionId;
      applyHelloResult(result, ctx);
    }
    return active;
  }

  function reportStateUpdate(ctx: ExtensionContext, state: AgentState): void {
    if (!client || !client.connected) return;
    const model = modelIdOf(ctx);
    const contextTokens = contextTokensOf(ctx);
    void client
      .stateUpdate({
        state,
        ...(model ? { model } : {}),
        ...(contextTokens !== undefined ? { context_tokens: contextTokens } : {}),
      })
      .catch(() => {});
  }

  function say(text: string): void {
    pi.sendMessage({ customType: CUSTOM_TYPE, content: text, display: true }, { triggerTurn: false });
  }

  // Register the 8 unified Namedrop tools.
  registerNamedropTools(pi, {
    isInRex,
    ensureReady,
    markExplicitSettled: () => {
      explicitSettled = true;
    },
    onToolSuccess: (toolName, args, result, ctx) => {
      if (toolName === "namedrop_name" && !args.pane_id && isRecord(result) && typeof result.alias === "string") {
        currentAlias = result.alias;
        updateStatusBadge(ctx);
      }
    },
  });

  // Lifecycle hooks: session_start covers startup, reload, and session switches (new/resume/fork).
  pi.on("session_start", async (_event: SessionStartEvent, ctx: ExtensionContext) => {
    currentCtx = ctx;
    explicitSettled = false;
    lastAssistantText = "";
    isWorking = false;

    if (!isInRex()) {
      return;
    }

    try {
      const active = getOrCreateClient();
      const result = await active.hello(buildHelloPayload(ctx, "idle"));
      currentSessionId = ctx.sessionManager.getSessionId();
      applyHelloResult(result, ctx);
    } catch {
      // Never block session startup if bridge is starting or temporarily unavailable.
    }
  });

  pi.on("session_shutdown", (_event: SessionShutdownEvent, ctx: ExtensionContext) => {
    ctx.ui.setStatus(STATUS_KEY, undefined);
    client?.dispose();
    client = undefined;
    currentCtx = undefined;
    currentSessionId = undefined;
    currentAlias = null;
    spaceId = null;
    pendingCount = 0;
    isWorking = false;
    explicitSettled = false;
    lastAssistantText = "";
  });

  pi.on("agent_start", (_event, ctx: ExtensionContext) => {
    currentCtx = ctx;
    explicitSettled = false;
    lastAssistantText = "";
    isWorking = true;
    reportStateUpdate(ctx, "working");
  });

  pi.on("turn_end", (event: TurnEndEvent, ctx: ExtensionContext) => {
    currentCtx = ctx;
    const text = extractMessageText(event.message);
    if (text.length > 0) {
      lastAssistantText = text;
    }
    reportStateUpdate(ctx, "working");
  });

  pi.on("agent_end", (event: AgentEndEvent, ctx: ExtensionContext) => {
    currentCtx = ctx;
    const text = extractLastAssistantFromList(event.messages);
    if (text.length > 0) {
      lastAssistantText = text;
    }
    isWorking = false;
    reportStateUpdate(ctx, "idle");
  });

  pi.on("input", async (event: InputEvent, ctx: ExtensionContext): Promise<InputEventResult | undefined> => {
    currentCtx = ctx;
    if (event.source !== "interactive") return undefined;
    if (!isPotentialColumnZeroMention(event.text)) return undefined;
    if (!isInRex()) return undefined;

    try {
      const active = await ensureReady(ctx);
      const res = await active.promptIntercept(event.text);
      if (res.handled) {
        const summary = res.summary?.trim();
        ctx.ui.notify(summary && summary.length > 0 ? summary : "Message routed via Namedrop.", "info");
        return { action: "handled" };
      }
      if (res.error && res.error.trim().length > 0) {
        ctx.ui.notify(res.error.trim(), "warning");
      }
      return undefined;
    } catch (err) {
      const message = err instanceof Error ? err.message : String(err);
      ctx.ui.notify(`Namedrop intercept unavailable (${message}); continuing as prompt.`, "warning");
      return undefined;
    }
  });

  pi.on(
    "before_agent_start",
    async (event: BeforeAgentStartEvent, ctx: ExtensionContext): Promise<BeforeAgentStartEventResult | undefined> => {
      currentCtx = ctx;
      if (!isInRex()) return undefined;

      try {
        const active = await ensureReady(ctx);
        const turn = await active.beforeTurn();
        const additions: string[] = [];
        if (typeof turn.policy === "string" && turn.policy.trim().length > 0) {
          additions.push(turn.policy.trim());
        }
        if (typeof turn.roster_delta === "string" && turn.roster_delta.trim().length > 0) {
          additions.push(turn.roster_delta.trim());
        }
        if (additions.length === 0) return undefined;
        const suffix = additions.join("\n\n");
        return {
          systemPrompt: event.systemPrompt.length > 0 ? `${event.systemPrompt}\n\n${suffix}` : suffix,
        };
      } catch {
        return undefined;
      }
    },
  );

  pi.on("agent_before_settle", async (event: AgentBeforeSettleEvent, ctx: ExtensionContext) => {
    currentCtx = ctx;
    if (!isInRex() || !client) return undefined;

    const alreadySettled = explicitSettled;
    explicitSettled = false;

    if (event.outcome === "aborted" || alreadySettled) {
      return undefined;
    }

    const finalText = extractFinalAssistantText(event, lastAssistantText);
    try {
      const res = await client.autoSettle({
        final_text: finalText,
        explicit_settled: false,
      });
      if (res.settled > 0 && pendingCount > 0) {
        pendingCount = Math.max(0, pendingCount - res.settled);
        updateStatusBadge(ctx);
      }
    } catch {
      // Never block agent settlement on transient IPC errors.
    }
    return undefined;
  });

  // Slash commands: /namedrop and /nd.
  async function handleCommand(args: string, ctx: ExtensionCommandContext): Promise<void> {
    currentCtx = ctx;
    const trimmed = args.trim();
    const parts = trimmed.length > 0 ? trimmed.split(/\s+/) : [];
    const subcommand = (parts[0] ?? "status").toLowerCase();
    const socketPath = options.socketPath ?? resolveNamedropSocketPath(env);
    const namedropBin = options.namedropBin ?? resolveNamedropBin(env);

    if (subcommand === "status") {
      const rexBlock = getRexBlock();
      const rexSession = getRexSession();
      if (!rexBlock) {
        say(
          [
            "Namedrop: inactive (not running inside a Rex pane; REX_BLOCK is unset).",
            `Socket: ${socketPath}`,
          ].join("\n"),
        );
        return;
      }
      let connected = false;
      let connectError: string | undefined;
      try {
        await ensureReady(ctx);
        connected = true;
      } catch (err) {
        connectError = err instanceof Error ? err.message : String(err);
      }
      const aliasDisplay = currentAlias
        ? currentAlias.startsWith("@")
          ? currentAlias
          : `@${currentAlias}`
        : "unnamed";
      const lines = [
        `Namedrop: ${connected ? "connected" : "disconnected"}`,
        `Alias: ${aliasDisplay} · Pending: ${pendingCount}`,
        `Rex block: ${rexBlock}${rexSession ? ` · Session: ${rexSession}` : ""}`,
        ...(spaceId ? [`Space: ${spaceId}`] : []),
        `Socket: ${socketPath}`,
        ...(connectError ? [`Error: ${connectError}`] : []),
      ];
      say(lines.join("\n"));
      return;
    }

    if (subcommand === "doctor") {
      const rexBlock = getRexBlock();
      const rexSession = getRexSession();
      const socketExists = fs.existsSync(socketPath);
      const lines = [
        "Namedrop Doctor",
        `REX_BLOCK: ${rexBlock ?? "(unset)"}`,
        `REX_SESSION: ${rexSession ?? "(unset)"}`,
        `Socket: ${socketPath} (${socketExists ? "present" : "missing"})`,
      ];
      if (rexBlock) {
        const started = Date.now();
        try {
          await ensureReady(ctx);
          const elapsed = Date.now() - started;
          lines.push(`Bridge IPC: ok (${elapsed}ms) · alias=${currentAlias ?? "unnamed"} · pending=${pendingCount}`);
        } catch (err) {
          const message = err instanceof Error ? err.message : String(err);
          lines.push(`Bridge IPC: failed (${message})`);
        }
      }
      try {
        const cli = await pi.exec(namedropBin, ["doctor"]);
        const detail = (cli.stdout || cli.stderr).trim();
        if (detail.length > 0) {
          lines.push("", detail);
        }
      } catch {
        lines.push(`CLI: '${namedropBin}' not runnable from PATH.`);
      }
      say(lines.join("\n"));
      return;
    }

    if (!isInRex()) {
      say("Namedrop requires a Rex pane (REX_BLOCK is not set). Launch pi inside Rex first.");
      return;
    }

    if (subcommand === "roster") {
      try {
        const active = await ensureReady(ctx);
        const result = await active.callTool("namedrop_roster", {});
        say(formatCommandResult(result));
      } catch (err) {
        say(`Namedrop roster failed: ${err instanceof Error ? err.message : String(err)}`);
      }
      return;
    }

    if (subcommand === "inbox") {
      const includeSettled = parts.includes("--all") || parts.includes("--settled");
      try {
        const active = await ensureReady(ctx);
        const result = await active.callTool("namedrop_inbox", { include_settled: includeSettled });
        say(formatCommandResult(result));
      } catch (err) {
        say(`Namedrop inbox failed: ${err instanceof Error ? err.message : String(err)}`);
      }
      return;
    }

    if (subcommand === "name") {
      const alias = parts[1];
      if (!alias) {
        say("Usage: /namedrop name <alias> [persona]");
        return;
      }
      const persona = parts.slice(2).join(" ").trim();
      try {
        const active = await ensureReady(ctx);
        const result = await active.callTool("namedrop_name", {
          alias,
          ...(persona.length > 0 ? { persona } : {}),
        });
        if (isRecord(result) && typeof result.alias === "string") {
          currentAlias = result.alias;
          updateStatusBadge(ctx);
        }
        say(formatCommandResult(result));
      } catch (err) {
        say(`Namedrop name failed: ${err instanceof Error ? err.message : String(err)}`);
      }
      return;
    }

    say(
      `Unknown /namedrop subcommand "${subcommand}". Usage: /namedrop [status | roster | name <alias> [persona] | inbox | doctor]`,
    );
  }

  const commandSpec = {
    description: "Namedrop collaboration: status, roster, name <alias> [persona], inbox, doctor.",
    getArgumentCompletions: (prefix: string) =>
      COMMAND_SUBCOMMANDS.filter((cmd) => cmd.startsWith(prefix.trim().toLowerCase())).map((cmd) => ({
        value: cmd,
        label: cmd,
      })),
    handler: handleCommand,
  };

  pi.registerCommand("namedrop", commandSpec);
  pi.registerCommand("nd", commandSpec);
}
