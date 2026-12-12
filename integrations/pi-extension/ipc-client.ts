import { spawn } from "node:child_process";
import { createConnection, type Socket } from "node:net";
import os from "node:os";
import path from "node:path";
import { StringDecoder } from "node:string_decoder";

export type AgentState = "idle" | "working";

export interface HelloPayload {
  runtime: "pi";
  session_id: string;
  rex_block: string;
  rex_session?: string;
  cwd: string;
  model?: string;
  state: AgentState;
  context_tokens?: number;
}

export interface HelloResult {
  alias?: string | null;
  space_id?: string | null;
  policy?: string | null;
  pending?: number;
}

export interface StateUpdatePayload {
  state: AgentState;
  model?: string;
  context_tokens?: number;
}

export interface DeliveryAckPayload {
  attempt_id: string;
  accepted: boolean;
  error?: string | null;
}

export interface PromptInterceptResult {
  handled: boolean;
  summary?: string | null;
  error?: string | null;
}

export interface BeforeTurnResult {
  policy?: string | null;
  roster_delta?: string | null;
  pending_deliveries?: unknown[];
}

export interface AutoSettlePayload {
  final_text: string;
  explicit_settled: boolean;
}

export interface AutoSettleResult {
  settled: number;
}

export interface PushDeliveryEvent {
  event: "push_delivery";
  attempt_id: string;
  delivery_id: string;
  message_id: string;
  thread_id: string;
  sender: string;
  body: string;
  envelope: string;
  urgent: boolean;
  mode: "followUp" | "steer";
}

export interface AliasChangedEvent {
  event: "alias_changed";
  alias: string | null;
  pending: number;
}

export type BridgeEvent = PushDeliveryEvent | AliasChangedEvent;

export type NamedropIpcErrorCode =
  | "unreachable"
  | "timeout"
  | "closed"
  | "disposed"
  | "protocol"
  | "bridge_error";

export class NamedropIpcError extends Error {
  readonly code: NamedropIpcErrorCode;

  constructor(message: string, code: NamedropIpcErrorCode) {
    super(message);
    this.name = "NamedropIpcError";
    this.code = code;
  }
}

export interface NamedropIpcClientOptions {
  socketPath?: string;
  namedropBin?: string;
  requestTimeoutMs?: number;
  connectTimeoutMs?: number;
  initialBackoffMs?: number;
  maxBackoffMs?: number;
  ensureCooldownMs?: number;
  ensureConnectRetries?: number;
  autoEnsure?: boolean;
  env?: NodeJS.ProcessEnv;
  spawnEnsure?: () => void;
  onPushDelivery?: (event: PushDeliveryEvent) => void;
  onAliasChanged?: (event: AliasChangedEvent) => void;
  onReconnect?: (result: HelloResult) => void;
  onDisconnect?: (reason?: string) => void;
}

interface PendingRequest {
  type: string;
  resolve: (value: unknown) => void;
  reject: (error: Error) => void;
  timer: ReturnType<typeof setTimeout>;
}

const DEFAULT_REQUEST_TIMEOUT_MS = 10_000;
const DEFAULT_CONNECT_TIMEOUT_MS = 3_000;
const DEFAULT_INITIAL_BACKOFF_MS = 150;
const DEFAULT_MAX_BACKOFF_MS = 5_000;
const DEFAULT_ENSURE_COOLDOWN_MS = 2_000;
const DEFAULT_ENSURE_CONNECT_RETRIES = 3;

const RECOVERABLE_CONNECT_CODES = new Set(["ENOENT", "ECONNREFUSED", "ENOTSOCK", "ECONNRESET"]);

export function resolveNamedropSocketPath(env: NodeJS.ProcessEnv = process.env): string {
  const stateDir = env.NAMEDROP_STATE_DIR?.trim() || path.join(os.homedir(), ".local", "state", "namedrop");
  return path.join(stateDir, "ipc.sock");
}

export function resolveNamedropBin(env: NodeJS.ProcessEnv = process.env): string {
  return env.NAMEDROP_BIN?.trim() || "namedrop";
}

function stripUndefined<T extends Record<string, unknown>>(obj: T): Record<string, unknown> {
  const out: Record<string, unknown> = {};
  for (const [key, value] of Object.entries(obj)) {
    if (value !== undefined) {
      out[key] = value;
    }
  }
  return out;
}

function errorCodeOf(error: unknown): string | undefined {
  if (typeof error === "object" && error !== null && "code" in error) {
    const code = (error as { code?: unknown }).code;
    return typeof code === "string" ? code : undefined;
  }
  return undefined;
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

/**
 * Pure-Node Unix-socket NDJSON client for `namedrop rex bridge`.
 * Handles chunked UTF-8 framing, request timeouts, auto-ensuring the bridge,
 * bounded exponential backoff reconnect, and automatic `hello` replay.
 */
export class NamedropIpcClient {
  readonly socketPath: string;
  readonly namedropBin: string;

  readonly #env: NodeJS.ProcessEnv;
  readonly #requestTimeoutMs: number;
  readonly #connectTimeoutMs: number;
  readonly #initialBackoffMs: number;
  readonly #maxBackoffMs: number;
  readonly #ensureCooldownMs: number;
  readonly #ensureConnectRetries: number;
  readonly #autoEnsure: boolean;
  readonly #spawnEnsureOverride: (() => void) | undefined;

  readonly #pushListeners = new Set<(event: PushDeliveryEvent) => void>();
  readonly #aliasListeners = new Set<(event: AliasChangedEvent) => void>();
  readonly #reconnectListeners = new Set<(result: HelloResult) => void>();
  readonly #disconnectListeners = new Set<(reason?: string) => void>();

  readonly #pending = new Map<string, PendingRequest>();

  #socket: Socket | undefined;
  #dialingSocket: Socket | undefined;
  #decoder = new StringDecoder("utf8");
  #lineBuffer = "";
  #nextRequestId = 1;

  #lastHello: HelloPayload | undefined;
  #handshakeDone = false;
  #helloPromise: Promise<HelloResult> | undefined;
  #shouldReconnect = false;
  #disposed = false;

  #backoffMs: number;
  #reconnectTimer: ReturnType<typeof setTimeout> | undefined;
  #lastEnsureAt = 0;
  #connectPromise: Promise<void> | undefined;
  #sleepCancelers = new Set<() => void>();

  constructor(options: NamedropIpcClientOptions = {}) {
    this.#env = options.env ?? process.env;
    this.socketPath = options.socketPath ?? resolveNamedropSocketPath(this.#env);
    this.namedropBin = options.namedropBin ?? resolveNamedropBin(this.#env);
    this.#requestTimeoutMs = options.requestTimeoutMs ?? DEFAULT_REQUEST_TIMEOUT_MS;
    this.#connectTimeoutMs = options.connectTimeoutMs ?? DEFAULT_CONNECT_TIMEOUT_MS;
    this.#initialBackoffMs = options.initialBackoffMs ?? DEFAULT_INITIAL_BACKOFF_MS;
    this.#maxBackoffMs = options.maxBackoffMs ?? DEFAULT_MAX_BACKOFF_MS;
    this.#ensureCooldownMs = options.ensureCooldownMs ?? DEFAULT_ENSURE_COOLDOWN_MS;
    this.#ensureConnectRetries = options.ensureConnectRetries ?? DEFAULT_ENSURE_CONNECT_RETRIES;
    this.#autoEnsure = options.autoEnsure ?? true;
    this.#spawnEnsureOverride = options.spawnEnsure;
    this.#backoffMs = this.#initialBackoffMs;

    if (options.onPushDelivery) this.#pushListeners.add(options.onPushDelivery);
    if (options.onAliasChanged) this.#aliasListeners.add(options.onAliasChanged);
    if (options.onReconnect) this.#reconnectListeners.add(options.onReconnect);
    if (options.onDisconnect) this.#disconnectListeners.add(options.onDisconnect);
  }

  get connected(): boolean {
    return !this.#disposed && this.#socket !== undefined && !this.#socket.destroyed && this.#socket.writable;
  }

  get disposed(): boolean {
    return this.#disposed;
  }

  onPushDelivery(listener: (event: PushDeliveryEvent) => void): () => void {
    this.#pushListeners.add(listener);
    return () => {
      this.#pushListeners.delete(listener);
    };
  }

  onAliasChanged(listener: (event: AliasChangedEvent) => void): () => void {
    this.#aliasListeners.add(listener);
    return () => {
      this.#aliasListeners.delete(listener);
    };
  }

  onReconnect(listener: (result: HelloResult) => void): () => void {
    this.#reconnectListeners.add(listener);
    return () => {
      this.#reconnectListeners.delete(listener);
    };
  }

  onDisconnect(listener: (reason?: string) => void): () => void {
    this.#disconnectListeners.add(listener);
    return () => {
      this.#disconnectListeners.delete(listener);
    };
  }

  /**
   * Opens the IPC socket if needed, spawning `namedrop rex ensure --from-server` on
   * missing/refused sockets, and replays any saved `hello` registration.
   */
  async connect(): Promise<void> {
    if (this.#disposed) {
      throw new NamedropIpcError("IPC client is disposed", "disposed");
    }
    this.#shouldReconnect = true;
    if (this.connected && (!this.#lastHello || this.#handshakeDone)) {
      return;
    }
    this.#clearReconnectTimer();
    await this.#ensureSocketConnected(true);
  }

  async hello(payload: HelloPayload): Promise<HelloResult> {
    if (this.#disposed) {
      throw new NamedropIpcError("IPC client is disposed", "disposed");
    }
    this.#shouldReconnect = true;
    this.#lastHello = { ...payload };
    this.#clearReconnectTimer();

    const run = (async (): Promise<HelloResult> => {
      if (!this.connected) {
        await this.#ensureSocketConnected(false);
      }

      const result = (await this.#sendRaw("hello", stripUndefined({ ...payload }))) as HelloResult;
      this.#handshakeDone = true;
      this.#backoffMs = this.#initialBackoffMs;
      return result ?? {};
    })();

    this.#helloPromise = run.finally(() => {
      if (this.#helloPromise === run) {
        this.#helloPromise = undefined;
      }
    });
    return this.#helloPromise;
  }

  async stateUpdate(payload: StateUpdatePayload): Promise<Record<string, unknown>> {
    if (this.#lastHello) {
      this.#lastHello = {
        ...this.#lastHello,
        state: payload.state,
        ...(payload.model !== undefined ? { model: payload.model } : {}),
        ...(payload.context_tokens !== undefined ? { context_tokens: payload.context_tokens } : {}),
      };
    }
    const result = await this.#request("state_update", stripUndefined({ ...payload }));
    return isRecord(result) ? result : {};
  }

  async deliveryAck(payload: DeliveryAckPayload): Promise<Record<string, unknown>> {
    const clean = stripUndefined({ ...payload });
    const result = this.connected
      ? await this.#sendRaw("delivery_ack", clean)
      : await this.#request("delivery_ack", clean);
    return isRecord(result) ? result : {};
  }

  async promptIntercept(text: string): Promise<PromptInterceptResult> {
    const result = await this.#request("prompt_intercept", { text });
    if (isRecord(result) && typeof result.handled === "boolean") {
      return result as unknown as PromptInterceptResult;
    }
    return { handled: false };
  }

  async beforeTurn(): Promise<BeforeTurnResult> {
    const result = await this.#request("before_turn", {});
    return isRecord(result) ? (result as BeforeTurnResult) : {};
  }

  async autoSettle(payload: AutoSettlePayload): Promise<AutoSettleResult> {
    const result = await this.#request("auto_settle", {
      final_text: payload.final_text,
      explicit_settled: payload.explicit_settled,
    });
    if (isRecord(result) && typeof result.settled === "number") {
      return { settled: result.settled };
    }
    return { settled: 0 };
  }

  async callTool(name: string, args: Record<string, unknown>): Promise<unknown> {
    return this.#request("tool", {
      name,
      arguments: stripUndefined(args),
    });
  }

  dispose(): void {
    if (this.#disposed) return;
    this.#disposed = true;
    this.#shouldReconnect = false;
    this.#handshakeDone = false;
    this.#clearReconnectTimer();

    for (const cancel of this.#sleepCancelers) {
      cancel();
    }
    this.#sleepCancelers.clear();

    const error = new NamedropIpcError("IPC client disposed", "disposed");
    this.#rejectAllPending(error);

    if (this.#dialingSocket) {
      this.#dialingSocket.removeAllListeners();
      this.#dialingSocket.destroy();
      this.#dialingSocket = undefined;
    }
    if (this.#socket) {
      this.#socket.removeAllListeners();
      this.#socket.destroy();
      this.#socket = undefined;
    }

    this.#lineBuffer = "";
    this.#decoder = new StringDecoder("utf8");
  }

  [Symbol.dispose](): void {
    this.dispose();
  }

  async #request(type: string, payload: Record<string, unknown>): Promise<unknown> {
    if (this.#disposed) {
      throw new NamedropIpcError("IPC client is disposed", "disposed");
    }
    if (this.#helloPromise) {
      await this.#helloPromise;
    }
    if (!this.connected || (this.#lastHello && !this.#handshakeDone)) {
      await this.connect();
    }
    return this.#sendRaw(type, payload);
  }

  #ensureSocketConnected(replayHello: boolean): Promise<void> {
    if (this.#connectPromise) {
      return this.#connectPromise;
    }
    const promise = this.#connectWithEnsure(replayHello).finally(() => {
      if (this.#connectPromise === promise) {
        this.#connectPromise = undefined;
      }
    });
    this.#connectPromise = promise;
    return promise;
  }

  async #connectWithEnsure(replayHello: boolean): Promise<void> {
    let lastError: Error | undefined;
    let ensuredThisAttempt = false;
    let delayMs = this.#initialBackoffMs;
    const maxAttempts = this.#autoEnsure ? 1 + this.#ensureConnectRetries : 1;

    for (let attempt = 0; attempt < maxAttempts; attempt += 1) {
      if (this.#disposed) {
        throw new NamedropIpcError("IPC client is disposed", "disposed");
      }
      try {
        await this.#dialOnce();
        this.#backoffMs = this.#initialBackoffMs;
        if (replayHello && this.#lastHello) {
          const helloResult = (await this.#sendRaw(
            "hello",
            stripUndefined({ ...this.#lastHello }),
          )) as HelloResult;
          this.#handshakeDone = true;
          this.#emitReconnect(helloResult ?? {});
        }
        return;
      } catch (err) {
        lastError = err instanceof Error ? err : new Error(String(err));
        const code = errorCodeOf(err);
        const recoverable = code !== undefined && RECOVERABLE_CONNECT_CODES.has(code);

        if (recoverable && this.#autoEnsure && !ensuredThisAttempt) {
          ensuredThisAttempt = true;
          this.#maybeSpawnEnsure();
        }

        const hasMoreAttempts = attempt + 1 < maxAttempts;
        if (recoverable && hasMoreAttempts && !this.#disposed) {
          await this.#sleep(delayMs);
          delayMs = Math.min(delayMs * 2, this.#maxBackoffMs);
          continue;
        }
        break;
      }
    }

    if (!this.#disposed && this.#shouldReconnect) {
      this.#scheduleReconnect();
    }
    throw new NamedropIpcError(
      `Failed to connect to Namedrop bridge at ${this.socketPath}: ${lastError?.message ?? "unknown error"}`,
      "unreachable",
    );
  }

  #dialOnce(): Promise<void> {
    return new Promise((resolve, reject) => {
      if (this.#disposed) {
        reject(new NamedropIpcError("IPC client is disposed", "disposed"));
        return;
      }

      const socket = createConnection({ path: this.socketPath });
      this.#dialingSocket = socket;

      let settled = false;
      const timer = setTimeout(() => {
        if (settled) return;
        settled = true;
        socket.removeAllListeners();
        socket.destroy();
        if (this.#dialingSocket === socket) this.#dialingSocket = undefined;
        reject(new NamedropIpcError(`Timed out connecting to ${this.socketPath}`, "timeout"));
      }, this.#connectTimeoutMs);
      timer.unref?.();

      const onError = (err: Error): void => {
        if (settled) return;
        settled = true;
        clearTimeout(timer);
        socket.removeAllListeners();
        socket.destroy();
        if (this.#dialingSocket === socket) this.#dialingSocket = undefined;
        reject(err);
      };

      const onConnect = (): void => {
        if (settled) return;
        settled = true;
        clearTimeout(timer);
        socket.off("error", onError);
        if (this.#dialingSocket === socket) this.#dialingSocket = undefined;

        if (this.#disposed) {
          socket.destroy();
          reject(new NamedropIpcError("IPC client is disposed", "disposed"));
          return;
        }

        this.#attachSocket(socket);
        resolve();
      };

      socket.once("error", onError);
      socket.once("connect", onConnect);
    });
  }

  #attachSocket(socket: Socket): void {
    if (this.#socket && this.#socket !== socket) {
      this.#socket.removeAllListeners();
      this.#socket.destroy();
    }
    this.#socket = socket;
    this.#handshakeDone = false;
    this.#lineBuffer = "";
    this.#decoder = new StringDecoder("utf8");

    socket.on("data", (chunk: Buffer | string) => {
      if (this.#socket !== socket) return;
      const text = typeof chunk === "string" ? chunk : this.#decoder.write(chunk);
      this.#consumeText(text);
    });

    socket.on("error", (err: Error) => {
      if (this.#socket !== socket) return;
      this.#handleSocketClosed(socket, err.message);
    });

    socket.on("close", () => {
      if (this.#socket !== socket) return;
      this.#handleSocketClosed(socket, "connection closed");
    });
  }

  #handleSocketClosed(socket: Socket, reason: string): void {
    if (this.#socket !== socket) return;
    socket.removeAllListeners();
    if (!socket.destroyed) {
      socket.destroy();
    }
    this.#socket = undefined;
    this.#handshakeDone = false;
    this.#lineBuffer = "";
    this.#decoder = new StringDecoder("utf8");

    this.#rejectAllPending(new NamedropIpcError(`Namedrop IPC ${reason}`, "closed"));
    this.#emitDisconnect(reason);

    if (!this.#disposed && this.#shouldReconnect) {
      this.#scheduleReconnect();
    }
  }

  #consumeText(text: string): void {
    this.#lineBuffer += text;
    let newlineIndex = this.#lineBuffer.indexOf("\n");
    while (newlineIndex !== -1) {
      const rawLine = this.#lineBuffer.slice(0, newlineIndex).replace(/\r$/, "");
      this.#lineBuffer = this.#lineBuffer.slice(newlineIndex + 1);
      if (rawLine.length > 0) {
        this.#handleLine(rawLine);
      }
      newlineIndex = this.#lineBuffer.indexOf("\n");
    }
  }

  #handleLine(rawLine: string): void {
    let parsed: unknown;
    try {
      parsed = JSON.parse(rawLine);
    } catch {
      return;
    }
    if (!isRecord(parsed)) return;

    if (typeof parsed.id === "string") {
      const pending = this.#pending.get(parsed.id);
      if (!pending) return;
      this.#pending.delete(parsed.id);
      clearTimeout(pending.timer);
      if (parsed.ok === true) {
        if (pending.type === "hello") {
          this.#handshakeDone = true;
        }
        pending.resolve(parsed.result);
      } else {
        const message = typeof parsed.error === "string" && parsed.error.length > 0
          ? parsed.error
          : `IPC request '${pending.type}' failed`;
        pending.reject(new NamedropIpcError(message, "bridge_error"));
      }
      return;
    }

    if (typeof parsed.event === "string") {
      this.#dispatchEvent(parsed);
    }
  }

  #dispatchEvent(frame: Record<string, unknown>): void {
    if (frame.event === "push_delivery" && typeof frame.attempt_id === "string") {
      const event: PushDeliveryEvent = {
        event: "push_delivery",
        attempt_id: frame.attempt_id,
        delivery_id: typeof frame.delivery_id === "string" ? frame.delivery_id : "",
        message_id: typeof frame.message_id === "string" ? frame.message_id : "",
        thread_id: typeof frame.thread_id === "string" ? frame.thread_id : "",
        sender: typeof frame.sender === "string" ? frame.sender : "",
        body: typeof frame.body === "string" ? frame.body : "",
        envelope: typeof frame.envelope === "string" ? frame.envelope : "",
        urgent: frame.urgent === true,
        mode: frame.mode === "steer" ? "steer" : "followUp",
      };
      for (const listener of this.#pushListeners) {
        try {
          listener(event);
        } catch {
          // Never let a listener exception break the IPC reader loop.
        }
      }
      return;
    }

    if (frame.event === "alias_changed") {
      const event: AliasChangedEvent = {
        event: "alias_changed",
        alias: typeof frame.alias === "string" ? frame.alias : null,
        pending: typeof frame.pending === "number" && Number.isFinite(frame.pending) ? frame.pending : 0,
      };
      for (const listener of this.#aliasListeners) {
        try {
          listener(event);
        } catch {
          // Never let a listener exception break the IPC reader loop.
        }
      }
    }
  }

  #sendRaw(type: string, payload: Record<string, unknown>): Promise<unknown> {
    const socket = this.#socket;
    if (this.#disposed) {
      return Promise.reject(new NamedropIpcError("IPC client is disposed", "disposed"));
    }
    if (!socket || socket.destroyed || !socket.writable) {
      return Promise.reject(new NamedropIpcError("IPC socket is not connected", "closed"));
    }

    const id = `req-${this.#nextRequestId}`;
    this.#nextRequestId += 1;
    const frame = `${JSON.stringify({ id, type, ...payload })}\n`;

    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        if (!this.#pending.has(id)) return;
        this.#pending.delete(id);
        reject(new NamedropIpcError(`IPC request '${type}' timed out after ${this.#requestTimeoutMs}ms`, "timeout"));
      }, this.#requestTimeoutMs);
      timer.unref?.();

      this.#pending.set(id, { type, resolve, reject, timer });

      socket.write(frame, "utf8", (err) => {
        if (!err) return;
        const entry = this.#pending.get(id);
        if (!entry) return;
        this.#pending.delete(id);
        clearTimeout(entry.timer);
        entry.reject(new NamedropIpcError(`Failed to write IPC frame '${type}': ${err.message}`, "closed"));
      });
    });
  }

  #scheduleReconnect(): void {
    if (this.#disposed || !this.#shouldReconnect || this.#reconnectTimer !== undefined || this.connected) {
      return;
    }
    const delay = this.#backoffMs;
    this.#backoffMs = Math.min(this.#backoffMs * 2, this.#maxBackoffMs);

    this.#reconnectTimer = setTimeout(() => {
      this.#reconnectTimer = undefined;
      if (this.#disposed || !this.#shouldReconnect || this.connected) return;
      void this.#reconnectTick();
    }, delay);
    this.#reconnectTimer.unref?.();
  }

  async #reconnectTick(): Promise<void> {
    if (this.#disposed || !this.#shouldReconnect || this.connected) return;
    try {
      await this.#dialOnce();
      if (this.#lastHello) {
        const result = (await this.#sendRaw("hello", stripUndefined({ ...this.#lastHello }))) as HelloResult;
        this.#handshakeDone = true;
        this.#backoffMs = this.#initialBackoffMs;
        this.#emitReconnect(result ?? {});
      } else {
        this.#backoffMs = this.#initialBackoffMs;
        this.#emitReconnect({});
      }
    } catch (err) {
      const code = errorCodeOf(err);
      if (code !== undefined && RECOVERABLE_CONNECT_CODES.has(code) && this.#autoEnsure) {
        this.#maybeSpawnEnsure();
      }
      if (this.#socket) {
        const sock = this.#socket;
        this.#socket = undefined;
        sock.removeAllListeners();
        sock.destroy();
      }
      this.#handshakeDone = false;
      this.#scheduleReconnect();
    }
  }

  #maybeSpawnEnsure(): void {
    const now = Date.now();
    if (now - this.#lastEnsureAt < this.#ensureCooldownMs) {
      return;
    }
    this.#lastEnsureAt = now;

    if (this.#spawnEnsureOverride) {
      try {
        this.#spawnEnsureOverride();
      } catch {
        // Ignore ensure spawn failure; reconnect loop continues.
      }
      return;
    }

    try {
      const child = spawn(this.namedropBin, ["rex", "ensure", "--from-server"], {
        detached: true,
        stdio: "ignore",
        env: this.#env,
      });
      child.on("error", () => {
        // Missing binary or spawn error should never crash the host process.
      });
      child.unref();
    } catch {
      // Ignore synchronous spawn failure; caller receives unreachable error.
    }
  }

  #clearReconnectTimer(): void {
    if (this.#reconnectTimer !== undefined) {
      clearTimeout(this.#reconnectTimer);
      this.#reconnectTimer = undefined;
    }
  }

  #rejectAllPending(error: Error): void {
    for (const [id, pending] of this.#pending) {
      clearTimeout(pending.timer);
      this.#pending.delete(id);
      pending.reject(error);
    }
  }

  #emitReconnect(result: HelloResult): void {
    for (const listener of this.#reconnectListeners) {
      try {
        listener(result);
      } catch {
        // Ignore listener errors.
      }
    }
  }

  #emitDisconnect(reason?: string): void {
    for (const listener of this.#disconnectListeners) {
      try {
        listener(reason);
      } catch {
        // Ignore listener errors.
      }
    }
  }

  #sleep(ms: number): Promise<void> {
    if (ms <= 0 || this.#disposed) return Promise.resolve();
    return new Promise((resolve) => {
      const finish = (): void => {
        clearTimeout(timer);
        this.#sleepCancelers.delete(finish);
        resolve();
      };
      const timer = setTimeout(finish, ms);
      timer.unref?.();
      this.#sleepCancelers.add(finish);
    });
  }
}
