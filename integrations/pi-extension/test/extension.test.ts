import assert from "node:assert/strict";
import fs from "node:fs";
import net from "node:net";
import os from "node:os";
import path from "node:path";
import test from "node:test";

import piNamedrop, {
  NAMEDROP_TOOL_NAMES,
  NamedropIpcClient,
  isPotentialColumnZeroMention,
  type NamedropExtensionOptions,
} from "../index.ts";

interface ReceivedFrame {
  id: string;
  type: string;
  [key: string]: unknown;
}

type FrameHandler = (
  frame: ReceivedFrame,
  socket: net.Socket,
) => Promise<{ ok: true; result: unknown } | { ok: false; error: string } | null> | { ok: true; result: unknown } | { ok: false; error: string } | null;

class MockBridgeServer {
  readonly dir: string;
  readonly socketPath: string;
  readonly requests: ReceivedFrame[] = [];
  readonly sockets = new Set<net.Socket>();
  handler: FrameHandler;
  #server: net.Server | undefined;

  constructor(handler: FrameHandler) {
    this.dir = fs.mkdtempSync(path.join(os.tmpdir(), "namedrop-pi-test-"));
    this.socketPath = path.join(this.dir, "ipc.sock");
    this.handler = handler;
  }

  async start(): Promise<void> {
    if (fs.existsSync(this.socketPath)) {
      fs.unlinkSync(this.socketPath);
    }
    this.#server = net.createServer((socket) => {
      this.sockets.add(socket);
      let buffer = "";
      socket.setEncoding("utf8");

      socket.on("data", (chunk: string) => {
        buffer += chunk;
        let idx = buffer.indexOf("\n");
        while (idx !== -1) {
          const line = buffer.slice(0, idx).replace(/\r$/, "");
          buffer = buffer.slice(idx + 1);
          if (line.length > 0) {
            void this.#onLine(line, socket);
          }
          idx = buffer.indexOf("\n");
        }
      });

      socket.on("close", () => {
        this.sockets.delete(socket);
      });
      socket.on("error", () => {
        this.sockets.delete(socket);
      });
    });

    await new Promise<void>((resolve, reject) => {
      this.#server!.once("error", reject);
      this.#server!.listen(this.socketPath, () => resolve());
    });
  }

  async #onLine(line: string, socket: net.Socket): Promise<void> {
    const frame = JSON.parse(line) as ReceivedFrame;
    this.requests.push(frame);
    const reply = await this.handler(frame, socket);
    if (reply === null) return; // Simulate timeout when handler returns null.
    const out = reply.ok
      ? { id: frame.id, ok: true, result: reply.result }
      : { id: frame.id, ok: false, error: reply.error };
    if (!socket.destroyed && socket.writable) {
      socket.write(`${JSON.stringify(out)}\n`);
    }
  }

  pushEvent(event: Record<string, unknown>, chunkSize?: number): void {
    const raw = Buffer.from(`${JSON.stringify(event)}\n`, "utf8");
    for (const socket of this.sockets) {
      if (socket.destroyed || !socket.writable) continue;
      if (chunkSize && chunkSize > 0) {
        for (let offset = 0; offset < raw.length; offset += chunkSize) {
          socket.write(raw.subarray(offset, offset + chunkSize));
        }
      } else {
        socket.write(raw);
      }
    }
  }

  async stop(): Promise<void> {
    for (const socket of this.sockets) {
      socket.destroy();
    }
    this.sockets.clear();
    if (this.#server) {
      const server = this.#server;
      this.#server = undefined;
      await new Promise<void>((resolve) => {
        server.close(() => resolve());
      });
    }
  }

  async cleanup(): Promise<void> {
    await this.stop();
    fs.rmSync(this.dir, { recursive: true, force: true });
  }
}

interface FakeTool {
  name: string;
  label: string;
  description: string;
  parameters: Record<string, unknown>;
  execute: (
    toolCallId: string,
    params: Record<string, unknown>,
    signal: AbortSignal | undefined,
    onUpdate: unknown,
    ctx: unknown,
  ) => Promise<{ isError?: boolean; content: Array<{ type: string; text: string }>; details: unknown }>;
}

interface FakeCommand {
  name: string;
  description?: string;
  getArgumentCompletions?: (prefix: string) => Array<{ value: string; label: string }> | null;
  handler: (args: string, ctx: unknown) => Promise<void>;
}

interface SentMessage {
  message: {
    customType: string;
    content: string;
    display: boolean;
    details?: unknown;
  };
  options?: {
    triggerTurn?: boolean;
    deliverAs?: "steer" | "followUp" | "nextTurn";
  };
}

function createFakePi(execHandler?: (cmd: string, args: string[]) => Promise<{ code: number; stdout: string; stderr: string }>) {
  const handlers = new Map<string, Array<(event: unknown, ctx: unknown) => unknown>>();
  const tools = new Map<string, FakeTool>();
  const commands = new Map<string, FakeCommand>();
  const sentMessages: SentMessage[] = [];

  const pi = {
    on(event: string, handler: (event: unknown, ctx: unknown) => unknown) {
      const list = handlers.get(event) ?? [];
      list.push(handler);
      handlers.set(event, list);
      return () => {
        const current = handlers.get(event);
        if (!current) return;
        const idx = current.indexOf(handler);
        if (idx >= 0) current.splice(idx, 1);
      };
    },
    registerTool(tool: FakeTool) {
      tools.set(tool.name, tool);
    },
    registerCommand(name: string, options: Omit<FakeCommand, "name">) {
      commands.set(name, { name, ...options });
    },
    sendMessage(message: SentMessage["message"], options?: SentMessage["options"]) {
      sentMessages.push({ message, options });
    },
    async exec(cmd: string, args: string[]) {
      if (execHandler) return execHandler(cmd, args);
      return { code: 0, stdout: "doctor ok", stderr: "" };
    },
  };

  async function emit(eventName: string, event: unknown, ctx: unknown): Promise<unknown> {
    const list = handlers.get(eventName) ?? [];
    let lastResult: unknown = undefined;
    for (const handler of list) {
      const res = await handler(event, ctx);
      if (res !== undefined) lastResult = res;
    }
    return lastResult;
  }

  return { pi, handlers, tools, commands, sentMessages, emit };
}

function createFakeCtx(opts: {
  sessionId?: string;
  cwd?: string;
  modelId?: string;
  tokens?: number | null;
} = {}) {
  const statuses = new Map<string, string | undefined>();
  const statusHistory: Array<{ key: string; value: string | undefined }> = [];
  const notifications: Array<{ message: string; type?: string }> = [];
  let currentTokens: number | null = opts.tokens === undefined ? 1200 : opts.tokens;
  let currentModelId = opts.modelId ?? "claude-sonnet-4-20250514";

  const ctx = {
    cwd: opts.cwd ?? "/tmp/project",
    hasUI: true,
    mode: "tui",
    get model() {
      return currentModelId ? { id: currentModelId, provider: "anthropic" } : undefined;
    },
    sessionManager: {
      getSessionId: () => opts.sessionId ?? "sess-pi-1",
    },
    getContextUsage: () => ({
      tokens: currentTokens,
      contextWindow: 200_000,
      percent: currentTokens === null ? null : (currentTokens / 200_000) * 100,
    }),
    ui: {
      setStatus(key: string, text: string | undefined) {
        statuses.set(key, text);
        statusHistory.push({ key, value: text });
      },
      notify(message: string, type?: string) {
        notifications.push({ message, type });
      },
    },
  };

  return {
    ctx,
    statuses,
    statusHistory,
    notifications,
    setTokens(tokens: number | null) {
      currentTokens = tokens;
    },
    setModelId(id: string) {
      currentModelId = id;
    },
  };
}

async function waitFor(predicate: () => boolean, timeoutMs = 2_000, label = "condition"): Promise<void> {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    if (predicate()) return;
    await new Promise((resolve) => setTimeout(resolve, 15));
  }
  throw new Error(`Timed out waiting for ${label}`);
}

test("hello registration, footer status badge, alias_changed updates, and state_update telemetry", async (t) => {
  const server = new MockBridgeServer((frame) => {
    if (frame.type === "hello") {
      return {
        ok: true,
        result: { alias: "backend", space_id: "space-42", policy: "Be terse.", pending: 0 },
      };
    }
    if (frame.type === "state_update") {
      return { ok: true, result: {} };
    }
    return { ok: true, result: {} };
  });
  await server.start();
  t.after(() => server.cleanup());

  const fake = createFakePi();
  const fakeCtx = createFakeCtx({
    sessionId: "pi-session-abc",
    cwd: "/work/repo",
    modelId: "claude-opus-4-6",
    tokens: 4200,
  });

  const extOptions: NamedropExtensionOptions = {
    socketPath: server.socketPath,
    autoEnsure: false,
    env: { REX_BLOCK: "block:1111", REX_SESSION: "rex-sess-1" },
  };
  piNamedrop(fake.pi as never, extOptions);

  await fake.emit("session_start", { type: "session_start", reason: "startup" }, fakeCtx.ctx);

  const helloReq = server.requests.find((r) => r.type === "hello");
  assert.ok(helloReq, "hello request should be sent on session_start");
  assert.equal(helloReq.runtime, "pi");
  assert.equal(helloReq.session_id, "pi-session-abc");
  assert.equal(helloReq.rex_block, "block:1111");
  assert.equal(helloReq.rex_session, "rex-sess-1");
  assert.equal(helloReq.cwd, "/work/repo");
  assert.equal(helloReq.model, "claude-opus-4-6");
  assert.equal(helloReq.state, "idle");
  assert.equal(helloReq.context_tokens, 4200);
  assert.equal(fakeCtx.statuses.get("namedrop"), "@backend");

  // Push alias_changed with pending > 0.
  server.pushEvent({ event: "alias_changed", alias: "backend", pending: 3 });
  await waitFor(() => fakeCtx.statuses.get("namedrop") === "@backend (3)", 1_000, "pending badge");

  // Push alias_changed clearing alias.
  server.pushEvent({ event: "alias_changed", alias: null, pending: 0 });
  await waitFor(() => fakeCtx.statuses.get("namedrop") === undefined, 1_000, "cleared badge");

  // Verify agent_start -> turn_end -> agent_end state_update payloads with live context tokens.
  fakeCtx.setTokens(5500);
  await fake.emit("agent_start", { type: "agent_start" }, fakeCtx.ctx);
  fakeCtx.setTokens(7800);
  await fake.emit(
    "turn_end",
    {
      type: "turn_end",
      turnIndex: 0,
      message: { role: "assistant", content: [{ type: "text", text: "Working on it." }] },
      toolResults: [],
    },
    fakeCtx.ctx,
  );
  fakeCtx.setTokens(8100);
  await fake.emit(
    "agent_end",
    {
      type: "agent_end",
      messages: [{ role: "assistant", content: [{ type: "text", text: "Finished." }] }],
    },
    fakeCtx.ctx,
  );

  await waitFor(
    () => server.requests.filter((r) => r.type === "state_update").length >= 3,
    1_000,
    "three state_update frames",
  );
  const updates = server.requests.filter((r) => r.type === "state_update");
  assert.equal(updates[0]!.state, "working");
  assert.equal(updates[0]!.context_tokens, 5500);
  assert.equal(updates[1]!.state, "working");
  assert.equal(updates[1]!.context_tokens, 7800);
  assert.equal(updates[2]!.state, "idle");
  assert.equal(updates[2]!.context_tokens, 8100);

  await fake.emit("session_shutdown", { type: "session_shutdown", reason: "quit" }, fakeCtx.ctx);
  assert.equal(fakeCtx.statuses.get("namedrop"), undefined);
});

test("push_delivery delivers followUp vs urgent steer and sends delivery_ack (including chunked UTF-8 frames)", async (t) => {
  const server = new MockBridgeServer((frame) => {
    if (frame.type === "hello") {
      return { ok: true, result: { alias: "worker", pending: 0 } };
    }
    if (frame.type === "delivery_ack") {
      return { ok: true, result: {} };
    }
    return { ok: true, result: {} };
  });
  await server.start();
  t.after(() => server.cleanup());

  const fake = createFakePi();
  const fakeCtx = createFakeCtx();
  piNamedrop(fake.pi as never, {
    socketPath: server.socketPath,
    autoEnsure: false,
    env: { REX_BLOCK: "block:2222" },
  });
  await fake.emit("session_start", { type: "session_start", reason: "startup" }, fakeCtx.ctx);

  // Send chunked (5-byte chunks!) non-urgent delivery with multi-byte UTF-8 characters.
  server.pushEvent(
    {
      event: "push_delivery",
      attempt_id: "att-follow-1",
      delivery_id: "del-1",
      message_id: "msg-1",
      thread_id: "thr-1",
      sender: "@lead",
      body: "Please inspect café 🚀",
      envelope: "Namedrop message msg-1\nFrom @lead: Please inspect café 🚀",
      urgent: false,
      mode: "followUp",
    },
    5,
  );

  await waitFor(
    () => server.requests.some((r) => r.type === "delivery_ack" && r.attempt_id === "att-follow-1"),
    1_000,
    "followUp delivery_ack",
  );

  assert.equal(fake.sentMessages.length, 1);
  assert.equal(fake.sentMessages[0]!.message.customType, "namedrop");
  assert.equal(fake.sentMessages[0]!.message.display, true);
  assert.match(fake.sentMessages[0]!.message.content, /café 🚀/);
  assert.deepEqual(fake.sentMessages[0]!.options, { triggerTurn: true, deliverAs: "followUp" });

  const ack1 = server.requests.find((r) => r.type === "delivery_ack" && r.attempt_id === "att-follow-1");
  assert.equal(ack1?.accepted, true);

  // Urgent delivery -> must use deliverAs: "steer".
  server.pushEvent({
    event: "push_delivery",
    attempt_id: "att-urgent-2",
    delivery_id: "del-2",
    message_id: "msg-2",
    thread_id: "thr-2",
    sender: "@lead",
    body: "Stop and rebase now",
    envelope: "Namedrop urgent msg-2\nStop and rebase now",
    urgent: true,
    mode: "steer",
  });

  await waitFor(
    () => server.requests.some((r) => r.type === "delivery_ack" && r.attempt_id === "att-urgent-2"),
    1_000,
    "urgent delivery_ack",
  );

  assert.equal(fake.sentMessages.length, 2);
  assert.deepEqual(fake.sentMessages[1]!.options, { triggerTurn: true, deliverAs: "steer" });
  const ack2 = server.requests.find((r) => r.type === "delivery_ack" && r.attempt_id === "att-urgent-2");
  assert.equal(ack2?.accepted, true);

  await fake.emit("session_shutdown", { type: "session_shutdown", reason: "quit" }, fakeCtx.ctx);
});

test("column-0 @mention and #session @handle intercept vs fast-path non-mention passthrough", async (t) => {
  // Unit-check fast-path mention regex directly.
  assert.equal(isPotentialColumnZeroMention("@backend check tests"), true);
  assert.equal(isPotentialColumnZeroMention("#work @backend check tests"), true);
  assert.equal(isPotentialColumnZeroMention("#all @frontend @backend sync"), true);
  assert.equal(isPotentialColumnZeroMention("@src/index.ts check this"), false);
  assert.equal(isPotentialColumnZeroMention("@README.md"), false);
  assert.equal(isPotentialColumnZeroMention(" @backend indented"), false);
  assert.equal(isPotentialColumnZeroMention("\\@backend escaped"), false);
  assert.equal(isPotentialColumnZeroMention("please tell @backend hi"), false);
  assert.equal(isPotentialColumnZeroMention("# Markdown heading"), false);
  assert.equal(isPotentialColumnZeroMention("@"), false);

  const server = new MockBridgeServer((frame) => {
    if (frame.type === "hello") {
      return { ok: true, result: { alias: "lead", pending: 0 } };
    }
    if (frame.type === "prompt_intercept") {
      const text = String(frame.text ?? "");
      if (text.startsWith("@ghost")) {
        return { ok: true, result: { handled: false, error: "No peer named @ghost" } };
      }
      return { ok: true, result: { handled: true, summary: `Routed: ${text}` } };
    }
    return { ok: true, result: {} };
  });
  await server.start();
  t.after(() => server.cleanup());

  const fake = createFakePi();
  const fakeCtx = createFakeCtx();
  piNamedrop(fake.pi as never, {
    socketPath: server.socketPath,
    autoEnsure: false,
    env: { REX_BLOCK: "block:3333" },
  });
  await fake.emit("session_start", { type: "session_start", reason: "startup" }, fakeCtx.ctx);

  // Non-mentions must NEVER round-trip IPC.
  for (const text of [
    "normal prompt",
    "ask @backend to look",
    "@src/index.ts inspect",
    " @backend indented",
    "# Heading without handle",
  ]) {
    const res = await fake.emit("input", { type: "input", text, source: "interactive" }, fakeCtx.ctx);
    assert.equal(res, undefined);
  }
  // Extension-sourced mention must not be re-intercepted.
  const extSourceRes = await fake.emit(
    "input",
    { type: "input", text: "@backend from extension", source: "extension" },
    fakeCtx.ctx,
  );
  assert.equal(extSourceRes, undefined);
  assert.equal(server.requests.filter((r) => r.type === "prompt_intercept").length, 0);

  // Column-0 @mention -> intercepted and handled.
  const res1 = await fake.emit(
    "input",
    { type: "input", text: "@backend run unit tests", source: "interactive" },
    fakeCtx.ctx,
  );
  assert.deepEqual(res1, { action: "handled" });
  assert.deepEqual(fakeCtx.notifications.at(-1), {
    message: "Routed: @backend run unit tests",
    type: "info",
  });

  // Column-0 #session @handle -> intercepted and handled.
  const res2 = await fake.emit(
    "input",
    { type: "input", text: "#ops @backend deploy check", source: "interactive" },
    fakeCtx.ctx,
  );
  assert.deepEqual(res2, { action: "handled" });

  // Unhandled mention (unknown alias) -> warns and passes through to model.
  const res3 = await fake.emit(
    "input",
    { type: "input", text: "@ghost are you there?", source: "interactive" },
    fakeCtx.ctx,
  );
  assert.equal(res3, undefined);
  assert.deepEqual(fakeCtx.notifications.at(-1), {
    message: "No peer named @ghost",
    type: "warning",
  });

  await fake.emit("session_shutdown", { type: "session_shutdown", reason: "quit" }, fakeCtx.ctx);
});

test("before_agent_start appends policy and roster_delta to systemPrompt cleanly", async (t) => {
  let turnNumber = 0;
  const server = new MockBridgeServer((frame) => {
    if (frame.type === "hello") {
      return { ok: true, result: { alias: "lead", pending: 0 } };
    }
    if (frame.type === "before_turn") {
      turnNumber += 1;
      if (turnNumber === 1) {
        return {
          ok: true,
          result: {
            policy: "## Namedrop Policy\nKeep replies focused.",
            roster_delta: "Peers online: @backend (Rust API), @frontend (UI).",
            pending_deliveries: [],
          },
        };
      }
      return { ok: true, result: { policy: null, roster_delta: null, pending_deliveries: [] } };
    }
    return { ok: true, result: {} };
  });
  await server.start();
  t.after(() => server.cleanup());

  const fake = createFakePi();
  const fakeCtx = createFakeCtx();
  piNamedrop(fake.pi as never, {
    socketPath: server.socketPath,
    autoEnsure: false,
    env: { REX_BLOCK: "block:4444" },
  });
  await fake.emit("session_start", { type: "session_start", reason: "startup" }, fakeCtx.ctx);

  const modified = (await fake.emit(
    "before_agent_start",
    {
      type: "before_agent_start",
      messageType: "user",
      prompt: "hi",
      systemPrompt: "Base system prompt.",
    },
    fakeCtx.ctx,
  )) as { systemPrompt?: string } | undefined;

  assert.equal(
    modified?.systemPrompt,
    "Base system prompt.\n\n## Namedrop Policy\nKeep replies focused.\n\nPeers online: @backend (Rust API), @frontend (UI).",
  );

  // Second turn with no policy or roster_delta returns undefined.
  const unchanged = await fake.emit(
    "before_agent_start",
    {
      type: "before_agent_start",
      messageType: "user",
      prompt: "next",
      systemPrompt: "Base system prompt.",
    },
    fakeCtx.ctx,
  );
  assert.equal(unchanged, undefined);

  await fake.emit("session_shutdown", { type: "session_shutdown", reason: "quit" }, fakeCtx.ctx);
});

test("all 8 unified tools register and round-trip IPC, and explicit_settled prevents double-reply", async (t) => {
  const server = new MockBridgeServer((frame) => {
    if (frame.type === "hello") {
      return { ok: true, result: { alias: "worker", pending: 1 } };
    }
    if (frame.type === "tool") {
      if (frame.name === "namedrop_send" && (frame.arguments as Record<string, unknown>).body === "FAIL") {
        return { ok: false, error: "Recipient @missing not found" };
      }
      if (frame.name === "namedrop_name") {
        return { ok: true, result: { alias: (frame.arguments as Record<string, unknown>).alias, status: "ok" } };
      }
      return {
        ok: true,
        result: { tool: frame.name, echo: frame.arguments },
      };
    }
    if (frame.type === "auto_settle") {
      return { ok: true, result: { settled: 1 } };
    }
    return { ok: true, result: {} };
  });
  await server.start();
  t.after(() => server.cleanup());

  const fake = createFakePi();
  const fakeCtx = createFakeCtx();
  piNamedrop(fake.pi as never, {
    socketPath: server.socketPath,
    autoEnsure: false,
    env: { REX_BLOCK: "block:5555" },
  });

  // Verify exact 8 unified tool registrations.
  assert.deepEqual([...fake.tools.keys()], [...NAMEDROP_TOOL_NAMES]);

  await fake.emit("session_start", { type: "session_start", reason: "startup" }, fakeCtx.ctx);

  const toolCalls: Array<{ name: (typeof NAMEDROP_TOOL_NAMES)[number]; args: Record<string, unknown> }> = [
    { name: "namedrop_roster", args: {} },
    {
      name: "namedrop_send",
      args: { recipients: ["@backend"], body: "Check schema", urgent: true, context_refs: ["src/ipc.rs"], handoff: true },
    },
    { name: "namedrop_reply", args: { attempt_id: "att-100", body: "Looks good", no_reply: false } },
    { name: "namedrop_inbox", args: { include_settled: true } },
    { name: "namedrop_name", args: { alias: "reviewer", persona: "Reviews PRs", pane_type: "agent" } },
    {
      name: "namedrop_handoff",
      args: { action: "resolve", handoff_id: "ho-1", body: "Shipped", resolution: "completed" },
    },
    {
      name: "namedrop_context",
      args: { action: "publish", target: "@backend", paths: ["src/lib.rs"], attempt_id: "att-100" },
    },
    {
      name: "namedrop_remind",
      args: { action: "set", delay_seconds: 120, message: "Check deploy", attempt_id: "att-100" },
    },
  ];

  for (const call of toolCalls) {
    const tool = fake.tools.get(call.name)!;
    const res = await tool.execute(`tc-${call.name}`, call.args, undefined, undefined, fakeCtx.ctx);
    assert.equal(res.isError, undefined, `${call.name} should succeed`);
    const ipcFrame = server.requests.find((r) => r.type === "tool" && r.name === call.name);
    assert.ok(ipcFrame, `IPC tool frame for ${call.name} should be received`);
    assert.deepEqual(ipcFrame.arguments, call.args);
  }

  // namedrop_name updated local status badge.
  assert.equal(fakeCtx.statuses.get("namedrop"), "@reviewer (1)");

  // Bridge error surfaces cleanly as isError: true.
  const errRes = await fake.tools
    .get("namedrop_send")!
    .execute("tc-err", { recipients: ["@missing"], body: "FAIL" }, undefined, undefined, fakeCtx.ctx);
  assert.equal(errRes.isError, true);
  assert.match(errRes.content[0]!.text, /Recipient @missing not found/);

  // Turn 1: explicit namedrop_reply -> agent_before_settle MUST NOT call auto_settle.
  await fake.emit("agent_start", { type: "agent_start" }, fakeCtx.ctx);
  await fake.tools
    .get("namedrop_reply")!
    .execute("tc-reply-1", { attempt_id: "att-200", body: "Handled explicitly" }, undefined, undefined, fakeCtx.ctx);
  await fake.emit(
    "agent_before_settle",
    {
      type: "agent_before_settle",
      entries: [],
      continue: false,
      outcome: "completed",
      context: {
        contextEntries: [],
        contextMessages: [{ role: "assistant", content: [{ type: "text", text: "I replied to @lead." }] }],
        llmMessages: [],
        pendingMessages: [],
        canContinue: true,
      },
    },
    fakeCtx.ctx,
  );
  assert.equal(
    server.requests.filter((r) => r.type === "auto_settle").length,
    0,
    "auto_settle must be skipped when namedrop_reply already settled this turn",
  );

  // Turn 2: no explicit namedrop_reply -> agent_before_settle MUST call auto_settle with final assistant text.
  await fake.emit("agent_start", { type: "agent_start" }, fakeCtx.ctx);
  await fake.emit(
    "agent_before_settle",
    {
      type: "agent_before_settle",
      entries: [],
      continue: false,
      outcome: "completed",
      context: {
        contextEntries: [],
        contextMessages: [
          { role: "user", content: "Status?" },
          { role: "assistant", content: [{ type: "text", text: "All checks green." }] },
        ],
        llmMessages: [],
        pendingMessages: [],
        canContinue: true,
      },
    },
    fakeCtx.ctx,
  );
  const autoSettles = server.requests.filter((r) => r.type === "auto_settle");
  assert.equal(autoSettles.length, 1);
  assert.equal(autoSettles[0]!.final_text, "All checks green.");
  assert.equal(autoSettles[0]!.explicit_settled, false);

  await fake.emit("session_shutdown", { type: "session_shutdown", reason: "quit" }, fakeCtx.ctx);
});

test("non-Rex sessions stay completely inert and report actionable tool errors", async (t) => {
  let sawConnection = false;
  const server = new MockBridgeServer(() => {
    sawConnection = true;
    return { ok: true, result: {} };
  });
  await server.start();
  t.after(() => server.cleanup());

  const fake = createFakePi();
  const fakeCtx = createFakeCtx();
  piNamedrop(fake.pi as never, {
    socketPath: server.socketPath,
    autoEnsure: false,
    env: {}, // REX_BLOCK unset!
  });

  await fake.emit("session_start", { type: "session_start", reason: "startup" }, fakeCtx.ctx);
  assert.equal(sawConnection, false);
  assert.equal(fakeCtx.statuses.size, 0);

  const beforeTurn = await fake.emit(
    "before_agent_start",
    { type: "before_agent_start", messageType: "user", prompt: "hi", systemPrompt: "base" },
    fakeCtx.ctx,
  );
  assert.equal(beforeTurn, undefined);

  const inputRes = await fake.emit(
    "input",
    { type: "input", text: "@backend hi", source: "interactive" },
    fakeCtx.ctx,
  );
  assert.equal(inputRes, undefined);

  const toolRes = await fake.tools.get("namedrop_roster")!.execute("tc-1", {}, undefined, undefined, fakeCtx.ctx);
  assert.equal(toolRes.isError, true);
  assert.match(toolRes.content[0]!.text, /REX_BLOCK/);
  assert.equal(sawConnection, false);

  // /namedrop status works gracefully outside Rex.
  await fake.commands.get("namedrop")!.handler("status", fakeCtx.ctx);
  assert.match(fake.sentMessages.at(-1)!.message.content, /REX_BLOCK is unset/);
});

test("slash commands /namedrop and /nd support status, roster, name, inbox, and doctor", async (t) => {
  const server = new MockBridgeServer((frame) => {
    if (frame.type === "hello") {
      return { ok: true, result: { alias: "alpha", space_id: "sp-1", pending: 1 } };
    }
    if (frame.type === "tool" && frame.name === "namedrop_roster") {
      return { ok: true, result: { peers: ["@alpha", "@beta"] } };
    }
    if (frame.type === "tool" && frame.name === "namedrop_name") {
      return { ok: true, result: { alias: (frame.arguments as Record<string, unknown>).alias } };
    }
    if (frame.type === "tool" && frame.name === "namedrop_inbox") {
      return { ok: true, result: { pending: [{ attempt_id: "att-1" }] } };
    }
    return { ok: true, result: {} };
  });
  await server.start();
  t.after(() => server.cleanup());

  const fake = createFakePi(async (_cmd, args) => ({
    code: 0,
    stdout: `CLI ${args.join(" ")}: healthy`,
    stderr: "",
  }));
  const fakeCtx = createFakeCtx();
  piNamedrop(fake.pi as never, {
    socketPath: server.socketPath,
    autoEnsure: false,
    env: { REX_BLOCK: "block:6666", REX_SESSION: "rex-main" },
  });
  await fake.emit("session_start", { type: "session_start", reason: "startup" }, fakeCtx.ctx);

  assert.ok(fake.commands.has("namedrop"));
  assert.ok(fake.commands.has("nd"));

  await fake.commands.get("namedrop")!.handler("status", fakeCtx.ctx);
  assert.match(fake.sentMessages.at(-1)!.message.content, /Namedrop: connected/);
  assert.match(fake.sentMessages.at(-1)!.message.content, /@alpha/);

  await fake.commands.get("nd")!.handler("roster", fakeCtx.ctx);
  assert.match(fake.sentMessages.at(-1)!.message.content, /@beta/);

  await fake.commands.get("namedrop")!.handler("name architect Leads system design", fakeCtx.ctx);
  const nameCall = server.requests.find((r) => r.type === "tool" && r.name === "namedrop_name");
  assert.deepEqual(nameCall?.arguments, { alias: "architect", persona: "Leads system design" });
  assert.equal(fakeCtx.statuses.get("namedrop"), "@architect (1)");

  await fake.commands.get("nd")!.handler("inbox", fakeCtx.ctx);
  assert.match(fake.sentMessages.at(-1)!.message.content, /att-1/);

  await fake.commands.get("namedrop")!.handler("doctor", fakeCtx.ctx);
  assert.match(fake.sentMessages.at(-1)!.message.content, /Bridge IPC: ok/);
  assert.match(fake.sentMessages.at(-1)!.message.content, /CLI doctor: healthy/);

  await fake.emit("session_shutdown", { type: "session_shutdown", reason: "quit" }, fakeCtx.ctx);
});

test("clean reconnect and hello replay after bridge restart, plus autoEnsure on initial ENOENT", async (t) => {
  let helloCount = 0;
  const server = new MockBridgeServer((frame) => {
    if (frame.type === "hello") {
      helloCount += 1;
      return {
        ok: true,
        result: {
          alias: helloCount === 1 ? "before-restart" : "after-restart",
          pending: helloCount === 1 ? 0 : 1,
        },
      };
    }
    if (frame.type === "tool") {
      return { ok: true, result: { ok: true } };
    }
    return { ok: true, result: {} };
  });
  t.after(() => server.cleanup());

  // Start WITHOUT server listening so autoEnsure triggers and starts the server!
  let ensureCount = 0;
  const fake = createFakePi();
  const fakeCtx = createFakeCtx({ sessionId: "sess-reconnect" });
  piNamedrop(fake.pi as never, {
    socketPath: server.socketPath,
    initialBackoffMs: 40,
    maxBackoffMs: 120,
    ensureConnectRetries: 4,
    autoEnsure: true,
    spawnEnsure: () => {
      ensureCount += 1;
      setTimeout(() => {
        void server.start();
      }, 20);
    },
    env: { REX_BLOCK: "block:7777" },
  });

  await fake.emit("session_start", { type: "session_start", reason: "startup" }, fakeCtx.ctx);
  assert.equal(ensureCount, 1, "autoEnsure should spawn when socket is ENOENT");
  assert.equal(helloCount, 1);
  assert.equal(fakeCtx.statuses.get("namedrop"), "@before-restart");

  // Simulate bridge restart: stop server, wait briefly, then start it again.
  await server.stop();
  await new Promise((resolve) => setTimeout(resolve, 60));
  await server.start();

  // Client should automatically reconnect, replay hello, and refresh status badge.
  await waitFor(() => helloCount === 2, 2_000, "hello replay after server restart");
  await waitFor(() => fakeCtx.statuses.get("namedrop") === "@after-restart (1)", 1_000, "refreshed status badge");

  // Tool call succeeds after reconnect.
  const toolRes = await fake.tools.get("namedrop_roster")!.execute("tc-after", {}, undefined, undefined, fakeCtx.ctx);
  assert.equal(toolRes.isError, undefined);

  await fake.emit("session_shutdown", { type: "session_shutdown", reason: "quit" }, fakeCtx.ctx);
});

test("NamedropIpcClient enforces request timeouts and cleans up on dispose", async (t) => {
  const server = new MockBridgeServer((frame) => {
    if (frame.type === "hello") return { ok: true, result: { alias: "t" } };
    // Return null to never reply and trigger timeout.
    return null;
  });
  await server.start();
  t.after(() => server.cleanup());

  const client = new NamedropIpcClient({
    socketPath: server.socketPath,
    requestTimeoutMs: 80,
    autoEnsure: false,
  });
  t.after(() => client.dispose());

  await client.hello({
    runtime: "pi",
    session_id: "s-timeout",
    rex_block: "block:8888",
    cwd: "/tmp",
    state: "idle",
  });

  await assert.rejects(
    () => client.callTool("namedrop_roster", {}),
    (err: unknown) => err instanceof Error && /timed out/i.test(err.message),
  );

  client.dispose();
  assert.equal(client.disposed, true);
  assert.equal(client.connected, false);
});
