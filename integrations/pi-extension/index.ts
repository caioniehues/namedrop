import fsPromises from "node:fs/promises";
import { Text } from "@earendil-works/pi-tui";

import type {
  AgentBeforeSettleEvent,
  AgentEndEvent,
  AgentSettledEvent,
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
  NamedropIpcError,
  isRecord,
  resolveNamedropBin,
  resolveNamedropSocketPath,
  type AgentState,
  type AliasChangedEvent,
  type HelloPayload,
  type HelloResult,
  type NamedropIpcClientOptions,
  type PushDeliveryEvent,
} from "./ipc-client.ts";
import {
  NAMEDROP_TOOL_NAMES,
  formatToolResultText,
  registerNamedropTools,
  terminalText,
  type NamedropToolExposure,
} from "./tools.ts";

// Pi sorts by key before truncating the line. Keep the alias ahead of Codex diagnostics.
const STATUS_KEY = "@namedrop";
const CUSTOM_TYPE = "namedrop";
const BODY_OPEN = "<untrusted_body>\n";
const BODY_CLOSE = "\n</untrusted_body>";
const ROSTER_CUSTOM_TYPE = "namedrop-roster";
const POLICY_SECTION_KEY = "namedrop_policy";
const COMMAND_SUBCOMMANDS = ["status", "roster", "name", "inbox", "doctor"] as const;

/**
 * Fast-path detector for column-0 `@handle` or `#session @handle` mentions.
 * Accepts trailing `,` or `:` on leading `#label` tokens (matching src/message.rs::leading_labels).
 * Rejects file-path mentions (`@src/index.ts`, `@README.md`), emails, bare `@`,
 * indented mentions, escaped `\@handle`, and plain `# Heading` lines.
 */
const COLUMN_ZERO_MENTION_RE =
  /^(?:(?:#[A-Za-z0-9][A-Za-z0-9_.-]*[,:]?\s+)+)?@[A-Za-z0-9][A-Za-z0-9_-]*(?:$|[\s,:;!?])/;

export function isPotentialColumnZeroMention(text: string): boolean {
  return COLUMN_ZERO_MENTION_RE.test(text);
}

export function formatStatusBadge(alias: string | undefined, pending: number): string | undefined {
  if (!alias) return undefined;
  const normalized = alias.startsWith("@") ? alias : `@${alias}`;
  return pending > 0 ? `${normalized} (${pending})` : normalized;
}

/**
 * Chooses how the 8 Namedrop tools are exposed. Inside a codemode-enabled Pi
 * they stay off the direct tool list (reclaiming standing Turn-1 tokens); a Pi
 * without an active codemode tool, or `PI_NAMEDROP_DIRECT_TOOLS=1`, falls back
 * to direct registration.
 */
export function resolveNamedropToolExposure(
  pi: ExtensionAPI,
  env: NodeJS.ProcessEnv,
): NamedropToolExposure {
  if (env.PI_NAMEDROP_DIRECT_TOOLS?.trim() === "1") return "direct";
  try {
    if (typeof pi.getAllTools !== "function" || typeof pi.getActiveTools !== "function") {
      return "direct";
    }
    const tools: readonly unknown[] = pi.getAllTools();
    const active: readonly string[] = pi.getActiveTools();
    const hasCodemode = tools.some(
      (tool) => isRecord(tool) && tool.name === "codemode" && tool.reachesTools !== undefined,
    );
    return hasCodemode && active.includes("codemode") ? "codemode" : "direct";
  } catch {
    // During extension load the runner has not bound runtime actions yet.
    // Start in codemode mode and resynchronize on session_start/before_agent_start.
    return "codemode";
  }
}

type ForwardedClientOptionKeys =
  | "env"
  | "socketPath"
  | "namedropBin"
  | "requestTimeoutMs"
  | "connectTimeoutMs"
  | "initialBackoffMs"
  | "maxBackoffMs"
  | "ensureCooldownMs"
  | "ensureConnectRetries"
  | "autoEnsure"
  | "spawnEnsure";

export type NamedropExtensionOptions = Pick<NamedropIpcClientOptions, ForwardedClientOptionKeys>;

type RunState =
  | { readonly kind: "idle" }
  | {
      readonly kind: "preparing" | "active" | "settling";
      replyAttemptId: string | undefined;
      lastAssistantText: string;
    };

function assertNever(value: never): never {
  throw new Error(`Unhandled case: ${JSON.stringify(value)}`);
}

function modelIdOf(ctx: ExtensionContext): string | undefined {
  const id = ctx.model?.id.trim();
  return id && id.length > 0 ? id : undefined;
}

function contextTokensOf(ctx: ExtensionContext): number | undefined {
  const tokens = ctx.getContextUsage()?.tokens;
  return typeof tokens === "number" && Number.isFinite(tokens) ? tokens : undefined;
}

function extractMessageText(message: unknown): string {
  if (!isRecord(message) || message.role !== "assistant") return "";
  if (typeof message.content === "string") {
    return message.content.trim();
  }
  if (!Array.isArray(message.content)) return "";
  const parts: string[] = [];
  for (const block of message.content) {
    if (isRecord(block) && block.type === "text" && typeof block.text === "string" && block.text.length > 0) {
      parts.push(block.text);
    }
  }
  return parts.join("\n").trim();
}

function extractLastAssistantFromList(messages: readonly unknown[]): string {
  for (let i = messages.length - 1; i >= 0; i -= 1) {
    const text = extractMessageText(messages[i]);
    if (text.length > 0) return text;
  }
  return "";
}

function extractFinalAssistantText(event: AgentBeforeSettleEvent, fallback: string): string {
  const fromContext = extractLastAssistantFromList(event.context.contextMessages);
  if (fromContext.length > 0) return fromContext;
  const fromLlm = extractLastAssistantFromList(event.context.llmMessages);
  if (fromLlm.length > 0) return fromLlm;
  return fallback;
}

/**
 * Escapes opening/closing `<untrusted_body>` tags inside untrusted peer text so
 * collaborator content cannot break out of `<untrusted_body>...</untrusted_body>`.
 */
function escapeUntrustedBodyDelimiters(body: string): string {
  return body.replace(/<((?:\s*\/)?\s*untrusted_body\b)/gi, "&lt;$1");
}

export function formatPushDeliveryContent(event: PushDeliveryEvent): string {
  const envelope = event.envelope.trim();
  const body = event.body.trim();
  const sender = event.sender.trim() || "peer";
  const threadPart = event.thread_id.trim() ? ` · thread=${event.thread_id.trim()}` : "";
  const urgentPart = event.urgent ? " · URGENT" : "";
  const header = `[Namedrop from ${sender} · attempt=${event.attempt_id}${threadPart}${urgentPart}]`;
  const parts: string[] = [header];
  if (envelope.length > 0) parts.push(envelope);
  if (body.length > 0 && !envelope.includes("<untrusted_body>")) {
    parts.push(`${BODY_OPEN}${escapeUntrustedBodyDelimiters(body)}${BODY_CLOSE}`);
  }
  return parts.join("\n\n");
}

export default function piNamedrop(pi: ExtensionAPI, options: NamedropExtensionOptions = {}): void {
  const env = options.env ?? process.env;
  // Exclude pi-rex-agents subagent children so spawning workers never mutates parent Namedrop roster.
  if (env.PI_REX_AGENTS_RUN_ID?.trim()) {
    return;
  }

  const displayCache = new WeakMap<object, { body: string; full?: string }>();
  pi.registerMessageRenderer(CUSTOM_TYPE, (message, { expanded, outputPad, keyHint }, theme) => {
    const { content, details } = message;
    // Slash commands share this type, but only deliveries carry attempt IDs.
    if (typeof content !== "string" || !isRecord(details) || typeof details.attempt_id !== "string") return;
    let display = displayCache.get(message);
    if (!display) {
      let body = typeof details.body === "string" ? details.body : "";
      if (!body) {
        // Old transcripts store only the wrapped message.
        const start = content.indexOf(BODY_OPEN);
        if (start < 0 || !content.endsWith(BODY_CLOSE)) return;
        body = content.slice(start + BODY_OPEN.length, -BODY_CLOSE.length);
      }
      display = { body: terminalText(body) };
      displayCache.set(message, display);
    }
    if (expanded) return new Text(display.full ??= terminalText(content), outputPad, 0);

    const sender = typeof details.sender === "string" ? terminalText(details.sender).replace(/\s+/g, " ").trim() : "";
    const label = theme.fg("accent", formatStatusBadge(sender, 0) ?? "Namedrop");
    const urgent = details.urgent === true ? theme.fg("warning", " · URGENT") : "";
    const hint = keyHint("app.tools.expand", "details");
    return new Text(`${label}${urgent} · ${hint}\n${display.body}`, outputPad, 0);
  });

  let client: NamedropIpcClient | undefined;
  let currentCtx: ExtensionContext | undefined;
  let currentSessionId: string | undefined;
  let currentAlias: string | undefined;
  let spaceId: string | undefined;
  let pendingCount = 0;
  let sessionPolicy: string | undefined;
  let lastBridgeError: string | undefined;
  let runState: RunState = { kind: "idle" };

  function recordBridgeError(err: unknown): void {
    lastBridgeError = err instanceof Error ? err.message : String(err);
  }

  function markExplicitSettled(attemptId: string): void {
    if (runState.kind !== "idle" && runState.replyAttemptId === attemptId.trim()) {
      runState.replyAttemptId = undefined;
    }
  }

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
    currentAlias = result.alias;
    spaceId = result.space_id;
    pendingCount = result.pending;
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
    try {
      pi.sendMessage(
        {
          customType: CUSTOM_TYPE,
          content: formatPushDeliveryContent(event),
          display: true,
          details: {
            attempt_id: event.attempt_id,
            delivery_id: event.delivery_id,
            message_id: event.message_id,
            thread_id: event.thread_id,
            sender: event.sender,
            body: event.body,
            urgent: event.urgent,
          },
        },
        {
          triggerTurn: true,
          deliverAs: "steer",
        },
      );
      void activeClient
        .deliveryAck({
          attempt_id: event.attempt_id,
          anchor_id: event.anchor_id ?? event.attempt_id,
          accepted: true,
        })
        .catch(recordBridgeError);
    } catch (err) {
      const error = err instanceof Error ? err.message : String(err);
      void activeClient
        .deliveryAck({
          attempt_id: event.attempt_id,
          anchor_id: event.anchor_id ?? event.attempt_id,
          accepted: false,
          error,
        })
        .catch(recordBridgeError);
    }
  }

  function handleAliasChanged(event: AliasChangedEvent): void {
    currentAlias = event.alias;
    pendingCount = event.pending;
    updateStatusBadge(currentCtx);
  }

  function getOrCreateClient(): NamedropIpcClient {
    if (client && !client.disposed) {
      return client;
    }
    const created = new NamedropIpcClient({
      ...options,
      env,
      onPushDelivery: (event) => handlePushDelivery(created, event),
      onAliasChanged: (event) => handleAliasChanged(event),
      onReconnect: (helloResult) => applyHelloResult(helloResult, currentCtx),
      onError: recordBridgeError,
    });
    client = created;
    return created;
  }

  async function ensureReady(ctx: ExtensionContext, signal?: AbortSignal): Promise<NamedropIpcClient> {
    currentCtx = ctx;
    const sessionId = ctx.sessionManager.getSessionId();
    const active = getOrCreateClient();
    const needsHello = !active.connected || currentSessionId !== sessionId;
    if (needsHello) {
      const agentState: AgentState = runState.kind === "active" ? "working" : "idle";
      const payload = buildHelloPayload(ctx, agentState);
      const result = await active.hello(payload, signal);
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
      .catch(recordBridgeError);
  }

  function say(text: string): void {
    pi.sendMessage({ customType: CUSTOM_TYPE, content: text, display: true }, { triggerTurn: false });
  }

  // Register Namedrop tools only inside Rex panes (zero schema overhead outside Rex).
  const toolBridge = {
    ensureReady,
    markExplicitSettled,
    onToolSuccess: (
      toolName: (typeof NAMEDROP_TOOL_NAMES)[number],
      args: Record<string, unknown>,
      result: unknown,
      ctx: ExtensionContext,
    ) => {
      if (toolName === "namedrop_name" && !args.pane_id && isRecord(result) && typeof result.alias === "string") {
        currentAlias = result.alias;
        updateStatusBadge(ctx);
      }
    },
  };
  let activeToolExposure: NamedropToolExposure | undefined;
  function syncNamedropToolExposure(): void {
    if (!isInRex()) return;
    const desired = resolveNamedropToolExposure(pi, env);
    if (desired === activeToolExposure) return;
    registerNamedropTools(pi, toolBridge, desired);
    if (
      desired === "codemode" &&
      typeof pi.getActiveTools === "function" &&
      typeof pi.setActiveTools === "function"
    ) {
      try {
        const active = pi.getActiveTools();
        const next = active.filter((name) => !(NAMEDROP_TOOL_NAMES as readonly string[]).includes(name));
        if (next.length !== active.length) pi.setActiveTools(next);
      } catch {
        // The runtime may not be bound yet during extension loading.
      }
    }
    activeToolExposure = desired;
  }
  syncNamedropToolExposure();

  // Lifecycle hooks: session_start covers startup, reload, and session switches (new/resume/fork).
  pi.on("session_start", async (_event: SessionStartEvent, ctx: ExtensionContext) => {
    currentCtx = ctx;
    sessionPolicy = undefined;
    lastBridgeError = undefined;
    runState = { kind: "idle" };

    if (!isInRex()) {
      return;
    }

    syncNamedropToolExposure();

    try {
      const active = getOrCreateClient();
      const result = await active.hello(buildHelloPayload(ctx, "idle"));
      currentSessionId = ctx.sessionManager.getSessionId();
      applyHelloResult(result, ctx);
    } catch (err) {
      // Never block session startup if bridge is starting or temporarily unavailable.
      recordBridgeError(err);
    }
  });

  pi.on("session_shutdown", (_event: SessionShutdownEvent, ctx: ExtensionContext) => {
    ctx.ui.setStatus(STATUS_KEY, undefined);
    client?.dispose();
    client = undefined;
    currentCtx = undefined;
    currentSessionId = undefined;
    currentAlias = undefined;
    spaceId = undefined;
    pendingCount = 0;
    sessionPolicy = undefined;
    lastBridgeError = undefined;
    runState = { kind: "idle" };
  });

  pi.on("agent_start", (_event, ctx: ExtensionContext) => {
    currentCtx = ctx;
    runState = {
      kind: "active",
      replyAttemptId: runState.kind === "preparing" ? runState.replyAttemptId : undefined,
      lastAssistantText: "",
    };
    reportStateUpdate(ctx, "working");
  });

  pi.on("turn_end", (event: TurnEndEvent, ctx: ExtensionContext) => {
    currentCtx = ctx;
    if (runState.kind === "active") {
      const text = extractMessageText(event.message);
      if (text.length > 0) {
        runState.lastAssistantText = text;
      }
    }
    reportStateUpdate(ctx, "working");
  });

  pi.on("agent_end", (event: AgentEndEvent, ctx: ExtensionContext) => {
    currentCtx = ctx;
    const text = extractLastAssistantFromList(event.messages);
    if (runState.kind === "active" || runState.kind === "preparing") {
      runState = {
        kind: "settling",
        replyAttemptId: runState.replyAttemptId,
        lastAssistantText: text || runState.lastAssistantText,
      };
    }
    reportStateUpdate(ctx, "idle");
  });

  pi.on("agent_settled", (_event: AgentSettledEvent, ctx: ExtensionContext) => {
    currentCtx = ctx;
    runState = { kind: "idle" };
  });

  pi.on("input", async (event: InputEvent, ctx: ExtensionContext): Promise<InputEventResult | undefined> => {
    currentCtx = ctx;
    if (event.source !== "interactive") return undefined;
    if (!isPotentialColumnZeroMention(event.text)) return undefined;
    if (!isInRex()) return undefined;

    let active: NamedropIpcClient;
    try {
      active = await ensureReady(ctx);
    } catch (err) {
      // Provable pre-send failure: prompt_intercept was never transmitted.
      const message = err instanceof Error ? err.message : String(err);
      ctx.ui.notify(
        `Namedrop unavailable before send (${message}); continuing without Namedrop delivery.`,
        "warning",
      );
      return undefined;
    }

    try {
      const res = await active.promptIntercept(event.text);
      switch (res.kind) {
        case "handled": {
          const summary = res.summary?.trim();
          ctx.ui.notify(summary && summary.length > 0 ? summary : "Message routed via Namedrop.", "info");
          return { action: "handled" };
        }
        case "ambiguous": {
          const detail = res.error?.trim();
          ctx.ui.notify(
            detail && detail.length > 0
              ? `Namedrop delivery outcome is uncertain (${detail}); stopped to prevent duplicate routing. Check /namedrop inbox or /namedrop doctor before resending.`
              : "Namedrop delivery outcome is uncertain; stopped to prevent duplicate routing. Check /namedrop inbox or /namedrop doctor before resending.",
            "warning",
          );
          return { action: "handled" };
        }
        case "known_miss": {
          const detail = res.error?.trim();
          if (detail && detail.length > 0) {
            ctx.ui.notify(detail, "warning");
          }
          return undefined;
        }
        default:
          return assertNever(res);
      }
    } catch (err) {
      const message = err instanceof Error ? err.message : String(err);
      if (err instanceof NamedropIpcError && !err.transmitted) {
        // Provable pre-send failure: frame was never handed to socket.write.
        ctx.ui.notify(
          `Namedrop unavailable before send (${message}); continuing without Namedrop delivery.`,
          "warning",
        );
        return undefined;
      }
      // Ambiguous post-submission outcome: stop propagation so neither another
      // mention handler nor the model can re-process or double-send the prompt.
      ctx.ui.notify(
        `Namedrop delivery outcome is uncertain after send (${message}); stopped to prevent duplicate routing. Check /namedrop inbox or /namedrop doctor before resending.`,
        "warning",
      );
      return { action: "handled" };
    }
  });

  pi.on(
    "before_agent_start",
    async (event: BeforeAgentStartEvent, ctx: ExtensionContext): Promise<BeforeAgentStartEventResult | undefined> => {
      currentCtx = ctx;
      // Only the message that started the run owns its final answer, never a mid-task steer.
      let replyAttemptId: string | undefined;
      if (
        event.messageType === "custom" &&
        event.message.customType === CUSTOM_TYPE &&
        isRecord(event.message.details) &&
        typeof event.message.details.attempt_id === "string"
      ) {
        replyAttemptId = event.message.details.attempt_id.trim();
      }
      runState = {
        kind: "preparing",
        replyAttemptId,
        lastAssistantText: "",
      };

      if (!isInRex()) return undefined;

      syncNamedropToolExposure();

      let rosterDelta = "";
      try {
        const active = await ensureReady(ctx);
        const turn = await active.beforeTurn();
        if (!sessionPolicy && turn.policy && turn.policy.trim().length > 0) {
          sessionPolicy = turn.policy.trim();
        }
        if (turn.roster_delta && turn.roster_delta.trim().length > 0) {
          rosterDelta = turn.roster_delta.trim();
        }
      } catch (err) {
        // Keep previously captured policy section stable across transient IPC errors.
        recordBridgeError(err);
      }

      // Pin static policy in structured prompt sections so prefix hashes stay identical across turns.
      if (sessionPolicy) {
        event.systemPromptOptions.sections[POLICY_SECTION_KEY] = sessionPolicy;
      }

      // Emit dynamic roster deltas only as an append-only tail custom message; never return { systemPrompt }.
      if (rosterDelta.length > 0) {
        return {
          message: {
            customType: ROSTER_CUSTOM_TYPE,
            content: rosterDelta,
            display: false,
          },
        };
      }
      return undefined;
    },
  );

  pi.on("agent_before_settle", async (event: AgentBeforeSettleEvent, ctx: ExtensionContext) => {
    currentCtx = ctx;
    const snapshot = runState;
    runState = { kind: "idle" };

    if (!isInRex() || !client || snapshot.kind === "idle" || event.outcome !== "completed") {
      return undefined;
    }

    if (!snapshot.replyAttemptId) return undefined;
    try {
      const res = await client.autoSettle({
        final_text: extractFinalAssistantText(event, snapshot.lastAssistantText),
        explicit_settled: false,
        attempt_id: snapshot.replyAttemptId,
      });
      if (res.settled > 0 && pendingCount > 0) {
        pendingCount = Math.max(0, pendingCount - res.settled);
        updateStatusBadge(ctx);
      }
    } catch (err) {
      recordBridgeError(err);
    }
    return undefined;
  });

  // Slash commands: /namedrop and /nd.
  async function handleCommand(args: string, ctx: ExtensionCommandContext): Promise<void> {
    currentCtx = ctx;
    const trimmed = args.trim();
    const parts = trimmed.length > 0 ? trimmed.split(/\s+/) : [];
    const subcommand = (parts[0] ?? "status").toLowerCase();
    const namedropBin = options.namedropBin ?? resolveNamedropBin(env);
    // Only status and doctor show the socket, so other commands never run the binary for it.
    const describeSocketPath = (): string => {
      try {
        return options.socketPath ?? resolveNamedropSocketPath(env, namedropBin);
      } catch (err) {
        return `unresolved (${err instanceof Error ? err.message : String(err)})`;
      }
    };

    if (subcommand === "status") {
      const rexBlock = getRexBlock();
      const rexSession = getRexSession();
      if (!rexBlock) {
        say(
          [
            "Namedrop: inactive (not running inside a Rex pane; REX_BLOCK is unset).",
            `Socket: ${describeSocketPath()}`,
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
        `Socket: ${describeSocketPath()}`,
        ...(connectError ? [`Error: ${connectError}`] : []),
        ...(lastBridgeError && !connectError ? [`Last bridge error: ${lastBridgeError}`] : []),
      ];
      say(lines.join("\n"));
      return;
    }

    if (subcommand === "doctor") {
      const rexBlock = getRexBlock();
      const rexSession = getRexSession();
      const socketPath = describeSocketPath();
      const socketExists = await fsPromises
        .access(socketPath)
        .then(() => true)
        .catch(() => false);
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
      if (lastBridgeError) {
        lines.push(`Last bridge error: ${lastBridgeError}`);
      }
      try {
        const cli = await pi.exec(namedropBin, ["doctor"]);
        const detail = (cli.stdout || cli.stderr).trim();
        if (cli.code !== 0) {
          lines.push(`CLI '${namedropBin} doctor' exited with code ${cli.code}.`);
        }
        if (detail.length > 0) {
          lines.push("", detail);
        }
      } catch (err) {
        const message = err instanceof Error ? err.message : String(err);
        lines.push(`CLI '${namedropBin} doctor' failed: ${message}`);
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
        say(formatToolResultText(result));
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
        say(formatToolResultText(result));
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
        say(formatToolResultText(result));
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
