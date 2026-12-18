import { execFileSync, spawn } from "node:child_process";
import { createConnection, type Socket } from "node:net";
import path from "node:path";
import { StringDecoder } from "node:string_decoder";

export const ENSURE_BRIDGE_ARGS = ["rex", "ensure"] as const;
export const IPC_SOCKET_ARGS = ["rex", "ipc-socket"] as const;

/** Arbitrary: `namedrop rex ipc-socket` only asks the local Rex server who it is. */
const IPC_SOCKET_TIMEOUT_MS = 3_000;

/** @see MAX_LINE_BYTES in src/ipc.rs — caps incoming NDJSON frames to prevent unbounded memory growth. */
export const MAX_LINE_BYTES = 1024 * 1024;

/** Arbitrary: stop spawning detached `namedrop rex ensure` after repeated failures until a connect succeeds. */
export const MAX_CONSECUTIVE_ENSURE_FAILURES = 5;

/** Arbitrary: generous per-RPC timeout covering bridge tool execution and wake delays. */
const DEFAULT_REQUEST_TIMEOUT_MS = 10_000;
/** Arbitrary: fast local Unix socket dial budget before retrying or spawning ensure. */
const DEFAULT_CONNECT_TIMEOUT_MS = 3_000;
/** Arbitrary: starting reconnect/retry backoff for local Unix socket recovery. */
const DEFAULT_INITIAL_BACKOFF_MS = 150;
/** Arbitrary: upper bound on exponential reconnect backoff so recovery stays responsive. */
const DEFAULT_MAX_BACKOFF_MS = 5_000;
/** Arbitrary: minimum interval between detached `namedrop rex ensure` spawns. */
const DEFAULT_ENSURE_COOLDOWN_MS = 2_000;
/** Arbitrary: dial retries after spawning `namedrop rex ensure` during on-demand connect. */
const DEFAULT_ENSURE_CONNECT_RETRIES = 3;

const RECOVERABLE_CONNECT_CODES = new Set(["ENOENT", "ECONNREFUSED", "ENOTSOCK", "ECONNRESET"]);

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
  readonly alias?: string;
  readonly space_id?: string;
  readonly policy?: string;
  readonly pending: number;
}

export interface StateUpdatePayload {
  state: AgentState;
  model?: string;
  context_tokens?: number;
}

export interface DeliveryAckPayload {
  attempt_id: string;
  accepted: boolean;
  error?: string;
  anchor_id?: string;
}

export type PromptInterceptResult =
  | { readonly kind: "handled"; readonly summary?: string }
  | { readonly kind: "known_miss"; readonly error?: string }
  | { readonly kind: "ambiguous"; readonly error?: string };

export interface BeforeTurnResult {
  readonly policy?: string;
  readonly roster_delta?: string;
}

export interface AutoSettlePayload {
  final_text: string;
  explicit_settled: boolean;
  attempt_id?: string;
}

export interface AutoSettleResult {
  readonly settled: number;
}

export interface PushDeliveryEvent {
  readonly event: "push_delivery";
  readonly attempt_id: string;
  readonly anchor_id?: string;
  readonly delivery_id: string;
  readonly message_id: string;
  readonly thread_id: string;
  readonly sender: string;
  readonly body: string;
  readonly envelope: string;
  readonly urgent: boolean;
  readonly mode: "followUp" | "steer";
}

export interface AliasChangedEvent {
  readonly event: "alias_changed";
  readonly alias?: string;
  readonly pending: number;
}

export type NamedropIpcErrorCode =
  | "unreachable"
  | "timeout"
  | "closed"
  | "disposed"
  | "aborted"
  | "protocol"
  | "bridge_error";

export interface NamedropIpcErrorOptions extends ErrorOptions {
  /**
   * True once this request frame was handed to socket.write, meaning the bridge
   * may have received and acted on it even if the reply was lost or errored.
   * False when failure occurred provably before transmitting this request.
   */
  transmitted?: boolean;
}

export class NamedropIpcError extends Error {
  override readonly name = "NamedropIpcError";
  readonly code: NamedropIpcErrorCode;
  readonly transmitted: boolean;

  constructor(message: string, code: NamedropIpcErrorCode, options: NamedropIpcErrorOptions = {}) {
    super(message, options.cause !== undefined ? { cause: options.cause } : undefined);
    this.code = code;
    this.transmitted = options.transmitted === true;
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
  onError?: (error: Error) => void;
}

interface PendingRequest {
  readonly type: string;
  readonly resolve: (value: unknown) => void;
  readonly reject: (error: Error) => void;
  readonly cleanup: () => void;
}

export function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

/**
 * Asks `namedrop rex ipc-socket` for this Rex server's bridge socket. Each
 * server has its own, so only the binary, which proves which server this pane
 * runs on and reads the full state-directory settings, can name it.
 */
export function resolveNamedropSocketPath(
  env: NodeJS.ProcessEnv = process.env,
  namedropBin: string = resolveNamedropBin(env),
): string {
  let printed: string;
  try {
    printed = execFileSync(namedropBin, [...IPC_SOCKET_ARGS], {
      env,
      encoding: "utf8",
      stdio: ["ignore", "pipe", "pipe"],
      timeout: IPC_SOCKET_TIMEOUT_MS,
    }).trim();
  } catch (err) {
    const stderr = isRecord(err) && typeof err.stderr === "string" ? err.stderr.trim() : "";
    const detail = stderr || (err instanceof Error ? err.message : String(err));
    throw new NamedropIpcError(`Could not resolve the Namedrop bridge socket: ${detail}`, "unreachable", {
      transmitted: false,
    });
  }
  if (!path.isAbsolute(printed)) {
    throw new NamedropIpcError(`\`namedrop rex ipc-socket\` printed no absolute path: ${printed}`, "protocol", {
      transmitted: false,
    });
  }
  return printed;
}

export function resolveNamedropBin(env: NodeJS.ProcessEnv = process.env): string {
  return env.NAMEDROP_BIN?.trim() || "namedrop";
}

function errorCodeOf(error: unknown): string | undefined {
  if (typeof error === "object" && error !== null && "code" in error) {
    return typeof error.code === "string" ? error.code : undefined;
  }
  return undefined;
}

function asPreSendError(error: unknown): NamedropIpcError {
  if (error instanceof NamedropIpcError) {
    return error.transmitted
      ? new NamedropIpcError(error.message, error.code, { transmitted: false, cause: error })
      : error;
  }
  const message = error instanceof Error ? error.message : String(error);
  return new NamedropIpcError(message, "unreachable", { transmitted: false, cause: error });
}

function makeAbortError(operation: string, transmitted: boolean, reason: unknown): NamedropIpcError {
  const detail = reason instanceof Error ? reason.message : typeof reason === "string" ? reason : undefined;
  const message = detail ? `IPC ${operation} aborted: ${detail}` : `IPC ${operation} aborted`;
  return new NamedropIpcError(message, "aborted", {
    transmitted,
    ...(reason !== undefined ? { cause: reason } : {}),
  });
}

function raceWithAbort<T>(
  promise: Promise<T>,
  signal: AbortSignal | undefined,
  operation: string,
): Promise<T> {
  if (!signal) return promise;
  if (signal.aborted) {
    // Consume any eventual rejection from the shared promise so Node never sees an unhandled rejection.
    void promise.catch(() => {});
    return Promise.reject(makeAbortError(operation, false, signal.reason));
  }
  return new Promise<T>((resolve, reject) => {
    const onAbort = (): void => {
      reject(makeAbortError(operation, false, signal.reason));
    };
    signal.addEventListener("abort", onAbort, { once: true });
    promise.then(
      (value) => {
        signal.removeEventListener("abort", onAbort);
        resolve(value);
      },
      (err) => {
        signal.removeEventListener("abort", onAbort);
        reject(err);
      },
    );
  });
}

function parseOptionalString(
  record: Record<string, unknown>,
  field: string,
  context: string,
): string | undefined {
  const value = record[field];
  if (value === undefined || value === null) return undefined;
  if (typeof value !== "string") {
    throw new NamedropIpcError(`Malformed ${context} reply: expected string for '${field}'`, "protocol", {
      transmitted: true,
    });
  }
  return value;
}

function parseNonNegativeFinite(
  record: Record<string, unknown>,
  field: string,
  context: string,
  required: boolean,
): number {
  const value = record[field];
  if (!required && (value === undefined || value === null)) {
    return 0;
  }
  if (typeof value !== "number" || !Number.isFinite(value) || value < 0) {
    throw new NamedropIpcError(
      `Malformed ${context} reply: expected non-negative finite number for '${field}'`,
      "protocol",
      { transmitted: true },
    );
  }
  return value;
}

function parseHelloResult(raw: unknown): HelloResult {
  if (!isRecord(raw)) {
    throw new NamedropIpcError("Malformed hello reply: expected object", "protocol", { transmitted: true });
  }
  const alias = parseOptionalString(raw, "alias", "hello");
  const space_id = parseOptionalString(raw, "space_id", "hello");
  const policy = parseOptionalString(raw, "policy", "hello");
  const pending = parseNonNegativeFinite(raw, "pending", "hello", false);
  return {
    ...(alias !== undefined ? { alias } : {}),
    ...(space_id !== undefined ? { space_id } : {}),
    ...(policy !== undefined ? { policy } : {}),
    pending,
  };
}

function parseRecordReply(raw: unknown, context: string): Record<string, unknown> {
  if (!isRecord(raw)) {
    throw new NamedropIpcError(`Malformed ${context} reply: expected object`, "protocol", { transmitted: true });
  }
  return raw;
}

function parsePromptInterceptResult(raw: unknown): PromptInterceptResult {
  if (!isRecord(raw) || typeof raw.handled !== "boolean") {
    throw new NamedropIpcError("Malformed prompt_intercept reply from Namedrop bridge", "protocol", {
      transmitted: true,
    });
  }
  const summary = parseOptionalString(raw, "summary", "prompt_intercept");
  const error = parseOptionalString(raw, "error", "prompt_intercept");
  const outcome = parseOptionalString(raw, "outcome", "prompt_intercept");
  if (raw.ambiguous !== undefined && raw.ambiguous !== null && typeof raw.ambiguous !== "boolean") {
    throw new NamedropIpcError("Malformed prompt_intercept reply: expected boolean for 'ambiguous'", "protocol", {
      transmitted: true,
    });
  }
  const ambiguous = raw.ambiguous === true;

  if (ambiguous) {
    return { kind: "ambiguous", ...(error !== undefined ? { error } : {}) };
  }
  if (raw.handled) {
    if (outcome !== undefined && outcome !== "handled") {
      return { kind: "ambiguous", ...(error !== undefined ? { error } : {}) };
    }
    return { kind: "handled", ...(summary !== undefined ? { summary } : {}) };
  }
  if (outcome === undefined || outcome === "miss" || outcome === "known_miss") {
    return { kind: "known_miss", ...(error !== undefined ? { error } : {}) };
  }
  return { kind: "ambiguous", ...(error !== undefined ? { error } : {}) };
}

function parseBeforeTurnResult(raw: unknown): BeforeTurnResult {
  if (!isRecord(raw)) {
    throw new NamedropIpcError("Malformed before_turn reply: expected object", "protocol", { transmitted: true });
  }
  const policy = parseOptionalString(raw, "policy", "before_turn");
  const roster_delta = parseOptionalString(raw, "roster_delta", "before_turn");
  return {
    ...(policy !== undefined ? { policy } : {}),
    ...(roster_delta !== undefined ? { roster_delta } : {}),
  };
}

function parseAutoSettleResult(raw: unknown): AutoSettleResult {
  if (!isRecord(raw)) {
    throw new NamedropIpcError("Malformed auto_settle reply: expected object", "protocol", { transmitted: true });
  }
  const settled = parseNonNegativeFinite(raw, "settled", "auto_settle", true);
  return { settled };
}

const secretField = /(?:[\w-]{1,64}[_-])?(?:api[_-]?key|token|password|passwd|secret|access_key)/;
const secretKey = new RegExp("^" + secretField.source + "$", "i");
const assignment = new RegExp(
  String.raw`(\b${secretField.source}["']?[ \t]*[:=][ \t]*)(?:"[^"\r\n]*"|'[^'\r\n]*'|[^\s,;}"']+)`,
  "gi",
);

// Match recognizable credentials, not arbitrary high-entropy strings such as attempt IDs.
function redact(text: string): string {
  return text
    .replace(/-----BEGIN ([A-Z0-9 ]{0,32}PRIVATE KEY)-----[\s\S]*?(?:-----END \1-----|$)/g, "[REDACTED]")
    .replace(/\b(?:gh[pousr]_|github_pat_|sk-|xox[baprs]-|glpat-)[\w-]{16,}|\b(?:AKIA|ASIA)[A-Z0-9]{16}\b/g, "[REDACTED]")
    .replace(/\b(Bearer|Authorization:[ \t]*Basic)([ \t]+)[\w.+/=-]+/gi, "$1$2[REDACTED]")
    .replace(assignment, "$1[REDACTED]");
}

function parsePushDeliveryEvent(frame: Record<string, unknown>): PushDeliveryEvent {
  if (typeof frame.attempt_id !== "string" || frame.attempt_id.trim().length === 0) {
    throw new NamedropIpcError("Malformed push_delivery event: expected non-empty string 'attempt_id'", "protocol");
  }
  // The server pins `anchor_id` to the Delivery Attempt; fall back to the
  // attempt id for older bridges so acks always carry a stable anchor.
  const anchor_id =
    typeof frame.anchor_id === "string" && frame.anchor_id.trim().length > 0
      ? frame.anchor_id
      : frame.attempt_id;
  return {
    event: "push_delivery",
    attempt_id: frame.attempt_id,
    anchor_id,
    delivery_id: typeof frame.delivery_id === "string" ? frame.delivery_id : "",
    message_id: typeof frame.message_id === "string" ? frame.message_id : "",
    thread_id: typeof frame.thread_id === "string" ? frame.thread_id : "",
    sender: typeof frame.sender === "string" ? redact(frame.sender) : "",
    body: typeof frame.body === "string" ? redact(frame.body) : "",
    envelope: typeof frame.envelope === "string" ? redact(frame.envelope) : "",
    urgent: frame.urgent === true,
    mode: frame.mode === "steer" ? "steer" : "followUp",
  };
}

function parseAliasChangedEvent(frame: Record<string, unknown>): AliasChangedEvent {
  const alias = parseOptionalString(frame, "alias", "alias_changed");
  const pending = parseNonNegativeFinite(frame, "pending", "alias_changed", false);
  return {
    event: "alias_changed",
    ...(alias !== undefined ? { alias } : {}),
    pending,
  };
}

/**
 * Pure-Node Unix-socket NDJSON client for `namedrop rex bridge`.
 * Handles bounded UTF-8 framing, request timeouts, AbortSignal cancellation,
 * auto-ensuring the bridge, bounded exponential backoff reconnect, and automatic `hello` replay.
 */
export class NamedropIpcClient {
  readonly namedropBin: string;
  #socketPath: string | undefined;

  readonly #env: NodeJS.ProcessEnv;
  readonly #requestTimeoutMs: number;
  readonly #connectTimeoutMs: number;
  readonly #initialBackoffMs: number;
  readonly #maxBackoffMs: number;
  readonly #ensureCooldownMs: number;
  readonly #ensureConnectRetries: number;
  readonly #autoEnsure: boolean;
  readonly #spawnEnsureOverride: (() => void) | undefined;

  #onPushDelivery: ((event: PushDeliveryEvent) => void) | undefined;
  #onAliasChanged: ((event: AliasChangedEvent) => void) | undefined;
  #onReconnect: ((result: HelloResult) => void) | undefined;
  #onError: ((error: Error) => void) | undefined;

  readonly #pending = new Map<string, PendingRequest>();
  readonly #disposeController = new AbortController();

  #socket: Socket | undefined;
  #dialingSocket: Socket | undefined;
  #decoder = new StringDecoder("utf8");
  #lineBuffer = "";
  #lineBufferBytes = 0;
  #nextRequestId = 1;

  #lastHello: HelloPayload | undefined;
  #handshakeDone = false;
  #helloPromise: Promise<HelloResult> | undefined;
  #shouldReconnect = false;
  #disposed = false;

  #backoffMs: number;
  #reconnectTimer: ReturnType<typeof setTimeout> | undefined;
  #lastEnsureAt = 0;
  #consecutiveEnsureFailures = 0;
  #connectPromise: Promise<void> | undefined;

  constructor(options: NamedropIpcClientOptions = {}) {
    this.#env = options.env ?? process.env;
    this.namedropBin = options.namedropBin ?? resolveNamedropBin(this.#env);
    this.#socketPath = options.socketPath;
    this.#requestTimeoutMs = options.requestTimeoutMs ?? DEFAULT_REQUEST_TIMEOUT_MS;
    this.#connectTimeoutMs = options.connectTimeoutMs ?? DEFAULT_CONNECT_TIMEOUT_MS;
    this.#initialBackoffMs = options.initialBackoffMs ?? DEFAULT_INITIAL_BACKOFF_MS;
    this.#maxBackoffMs = options.maxBackoffMs ?? DEFAULT_MAX_BACKOFF_MS;
    this.#ensureCooldownMs = options.ensureCooldownMs ?? DEFAULT_ENSURE_COOLDOWN_MS;
    this.#ensureConnectRetries = options.ensureConnectRetries ?? DEFAULT_ENSURE_CONNECT_RETRIES;
    this.#autoEnsure = options.autoEnsure ?? true;
    this.#spawnEnsureOverride = options.spawnEnsure;
    this.#backoffMs = this.#initialBackoffMs;

    this.#onPushDelivery = options.onPushDelivery;
    this.#onAliasChanged = options.onAliasChanged;
    this.#onReconnect = options.onReconnect;
    this.#onError = options.onError;
  }

  get connected(): boolean {
    return !this.#disposed && this.#socket !== undefined && !this.#socket.destroyed && this.#socket.writable;
  }

  get disposed(): boolean {
    return this.#disposed;
  }

  /**
   * Opens the IPC socket if needed, spawning `namedrop rex ensure` on
   * missing/refused sockets, and replays any saved `hello` registration.
   */
  async connect(signal?: AbortSignal): Promise<void> {
    if (this.#disposed) {
      throw new NamedropIpcError("IPC client is disposed", "disposed");
    }
    if (signal?.aborted) {
      throw makeAbortError("connect", false, signal.reason);
    }
    this.#shouldReconnect = true;
    if (this.connected && (!this.#lastHello || this.#handshakeDone)) {
      return;
    }
    this.#clearReconnectTimer();
    await raceWithAbort(this.#ensureSocketConnected(true), signal, "connect");
  }

  async hello(payload: HelloPayload, signal?: AbortSignal): Promise<HelloResult> {
    if (this.#disposed) {
      throw new NamedropIpcError("IPC client is disposed", "disposed");
    }
    if (signal?.aborted) {
      throw makeAbortError("hello", false, signal.reason);
    }
    this.#shouldReconnect = true;
    this.#lastHello = { ...payload };
    this.#clearReconnectTimer();

    const run = (async (): Promise<HelloResult> => {
      if (!this.connected) {
        await this.#ensureSocketConnected(false);
      }

      const raw = await this.#sendRaw("hello", { ...payload });
      const result = parseHelloResult(raw);
      this.#handshakeDone = true;
      this.#backoffMs = this.#initialBackoffMs;
      this.#consecutiveEnsureFailures = 0;
      return result;
    })();

    const promise = run.finally(() => {
      if (this.#helloPromise === promise) {
        this.#helloPromise = undefined;
      }
    });
    this.#helloPromise = promise;
    return raceWithAbort(promise, signal, "hello");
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
    const result = await this.#request("state_update", { ...payload });
    return parseRecordReply(result, "state_update");
  }

  async deliveryAck(payload: DeliveryAckPayload): Promise<Record<string, unknown>> {
    const result = this.connected
      ? await this.#sendRaw("delivery_ack", { ...payload })
      : await this.#request("delivery_ack", { ...payload });
    return parseRecordReply(result, "delivery_ack");
  }

  async promptIntercept(text: string, signal?: AbortSignal): Promise<PromptInterceptResult> {
    const result = await this.#request("prompt_intercept", { text }, signal);
    return parsePromptInterceptResult(result);
  }

  async beforeTurn(signal?: AbortSignal): Promise<BeforeTurnResult> {
    const result = await this.#request("before_turn", {}, signal);
    return parseBeforeTurnResult(result);
  }

  async autoSettle(payload: AutoSettlePayload, signal?: AbortSignal): Promise<AutoSettleResult> {
    const result = await this.#request(
      "auto_settle",
      {
        final_text: payload.final_text,
        explicit_settled: payload.explicit_settled,
        ...(payload.attempt_id !== undefined ? { attempt_id: payload.attempt_id } : {}),
      },
      signal,
    );
    return parseAutoSettleResult(result);
  }

  async callTool(name: string, args: Record<string, unknown>, signal?: AbortSignal): Promise<unknown> {
    const result = await this.#request("tool", { name, arguments: args }, signal);
    if (typeof result === "string" || isRecord(result) || Array.isArray(result)) {
      if (name === "namedrop_inbox") {
        // Both the slash command and the tool consume this JSON, including nested handoffs.
        return JSON.parse(JSON.stringify(result), (key, value: unknown) => {
          if (typeof value !== "string") return value;
          return secretKey.test(key) ? "[REDACTED]" : redact(value);
        });
      }
      return result;
    }
    throw new NamedropIpcError(
      `Malformed tool '${name}' reply from Namedrop bridge: expected object, array, or string`,
      "protocol",
      { transmitted: true },
    );
  }

  dispose(): void {
    if (this.#disposed) return;
    this.#disposed = true;
    this.#shouldReconnect = false;
    this.#handshakeDone = false;
    this.#clearReconnectTimer();

    const disposeError = new NamedropIpcError("IPC client disposed", "disposed", { transmitted: true });
    this.#disposeController.abort(disposeError);
    this.#rejectAllPending(disposeError);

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

    this.#onPushDelivery = undefined;
    this.#onAliasChanged = undefined;
    this.#onReconnect = undefined;
    this.#onError = undefined;
    this.#lastHello = undefined;
    this.#helloPromise = undefined;
    this.#connectPromise = undefined;
    this.#lineBuffer = "";
    this.#lineBufferBytes = 0;
    this.#decoder = new StringDecoder("utf8");
  }

  [Symbol.dispose](): void {
    this.dispose();
  }

  async #request(type: string, payload: Record<string, unknown>, signal?: AbortSignal): Promise<unknown> {
    if (this.#disposed) {
      throw new NamedropIpcError("IPC client is disposed", "disposed", { transmitted: false });
    }
    if (signal?.aborted) {
      throw makeAbortError(type, false, signal.reason);
    }
    if (this.#helloPromise) {
      try {
        await raceWithAbort(this.#helloPromise, signal, type);
      } catch (err) {
        throw asPreSendError(err);
      }
    }
    if (!this.connected || (this.#lastHello && !this.#handshakeDone)) {
      try {
        await this.connect(signal);
      } catch (err) {
        throw asPreSendError(err);
      }
    }
    return this.#sendRaw(type, payload, signal);
  }

  #ensureSocketConnected(replayHello: boolean, maxAttemptsOverride?: number): Promise<void> {
    if (this.#connectPromise) {
      return this.#connectPromise;
    }
    const promise = this.#connectWithEnsure(replayHello, maxAttemptsOverride).finally(() => {
      if (this.#connectPromise === promise) {
        this.#connectPromise = undefined;
      }
    });
    this.#connectPromise = promise;
    return promise;
  }

  async #connectWithEnsure(replayHello: boolean, maxAttemptsOverride?: number): Promise<void> {
    let lastError: unknown;
    let ensuredThisAttempt = false;
    let delayMs = this.#initialBackoffMs;
    const maxAttempts = maxAttemptsOverride ?? (this.#autoEnsure ? 1 + this.#ensureConnectRetries : 1);

    for (let attempt = 0; attempt < maxAttempts; attempt += 1) {
      if (this.#disposed) {
        throw new NamedropIpcError("IPC client is disposed", "disposed");
      }
      try {
        if (!this.connected) {
          await this.#dialOnce();
        }
        this.#backoffMs = this.#initialBackoffMs;
        this.#consecutiveEnsureFailures = 0;
        if (replayHello && this.#lastHello && !this.#handshakeDone) {
          const raw = await this.#sendRaw("hello", { ...this.#lastHello });
          const helloResult = parseHelloResult(raw);
          this.#handshakeDone = true;
          this.#emitReconnect(helloResult);
        }
        return;
      } catch (err) {
        lastError = err;
        if (err instanceof NamedropIpcError && err.code === "disposed") {
          throw err;
        }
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
    if (lastError instanceof NamedropIpcError && (lastError.code === "protocol" || lastError.code === "bridge_error")) {
      throw lastError;
    }
    const detail = lastError instanceof Error ? lastError.message : String(lastError ?? "unknown error");
    throw new NamedropIpcError(`Failed to connect to Namedrop bridge at ${this.#socketPath ?? "(unresolved socket)"}: ${detail}`, "unreachable", {
      transmitted: false,
      ...(lastError !== undefined ? { cause: lastError } : {}),
    });
  }

  /** Resolved on first use, so a pi outside Rex never runs the binary. Throws when it cannot be named. */
  get socketPath(): string {
    this.#socketPath ??= resolveNamedropSocketPath(this.#env, this.namedropBin);
    return this.#socketPath;
  }

  #dialOnce(): Promise<void> {
    return new Promise((resolve, reject) => {
      const disposeSignal = this.#disposeController.signal;
      if (this.#disposed || disposeSignal.aborted) {
        reject(new NamedropIpcError("IPC client is disposed", "disposed", { transmitted: false }));
        return;
      }

      const socket = createConnection({ path: this.socketPath });
      this.#dialingSocket = socket;

      let settled = false;
      const cleanup = (): void => {
        clearTimeout(timer);
        disposeSignal.removeEventListener("abort", onDispose);
        socket.off("error", onError);
        socket.off("connect", onConnect);
        if (this.#dialingSocket === socket) {
          this.#dialingSocket = undefined;
        }
      };

      const onDispose = (): void => {
        if (settled) return;
        settled = true;
        cleanup();
        socket.removeAllListeners();
        socket.destroy();
        reject(new NamedropIpcError("IPC client is disposed", "disposed", { transmitted: false }));
      };

      const timer = setTimeout(() => {
        if (settled) return;
        settled = true;
        cleanup();
        socket.removeAllListeners();
        socket.destroy();
        reject(new NamedropIpcError(`Timed out connecting to ${this.socketPath}`, "timeout", { transmitted: false }));
      }, this.#connectTimeoutMs);
      timer.unref?.();

      const onError = (err: Error): void => {
        if (settled) return;
        settled = true;
        cleanup();
        socket.removeAllListeners();
        socket.destroy();
        reject(err);
      };

      const onConnect = (): void => {
        if (settled) return;
        settled = true;
        cleanup();

        if (this.#disposed || disposeSignal.aborted) {
          socket.destroy();
          reject(new NamedropIpcError("IPC client is disposed", "disposed", { transmitted: false }));
          return;
        }

        this.#attachSocket(socket);
        resolve();
      };

      disposeSignal.addEventListener("abort", onDispose, { once: true });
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
    this.#lineBufferBytes = 0;
    this.#decoder = new StringDecoder("utf8");

    socket.on("data", (chunk: Buffer | string) => {
      if (this.#socket !== socket) return;
      const text = typeof chunk === "string" ? chunk : this.#decoder.write(chunk);
      this.#consumeText(socket, text);
    });

    socket.on("error", (err: Error) => {
      if (this.#socket !== socket) return;
      this.#handleSocketClosed(socket, err.message, "closed", err);
    });

    socket.on("close", () => {
      if (this.#socket !== socket) return;
      this.#handleSocketClosed(socket, "connection closed", "closed");
    });
  }

  #handleSocketClosed(
    socket: Socket,
    reason: string,
    code: NamedropIpcErrorCode = "closed",
    cause?: unknown,
  ): void {
    if (this.#socket !== socket) return;
    socket.removeAllListeners();
    if (!socket.destroyed) {
      socket.destroy();
    }
    this.#socket = undefined;
    this.#handshakeDone = false;
    this.#lineBuffer = "";
    this.#lineBufferBytes = 0;
    this.#decoder = new StringDecoder("utf8");

    const closeError = new NamedropIpcError(`Namedrop IPC ${reason}`, code, {
      transmitted: true,
      ...(cause !== undefined ? { cause } : {}),
    });
    if (code === "protocol") {
      this.#reportError(closeError);
    }
    this.#rejectAllPending(closeError);

    if (!this.#disposed && this.#shouldReconnect) {
      this.#scheduleReconnect();
    }
  }

  #consumeText(socket: Socket, text: string): void {
    if (text.length === 0) return;

    const firstNewline = text.indexOf("\n");
    if (firstNewline === -1) {
      const nextBytes = this.#lineBufferBytes + Buffer.byteLength(text, "utf8");
      if (nextBytes > MAX_LINE_BYTES) {
        this.#handleSocketClosed(socket, "frame exceeded size limit", "protocol");
        return;
      }
      this.#lineBuffer += text;
      this.#lineBufferBytes = nextBytes;
      return;
    }

    const combined = this.#lineBuffer.length > 0 ? this.#lineBuffer + text : text;
    let start = 0;
    let newlineIndex = combined.indexOf("\n", start);
    while (newlineIndex !== -1) {
      const end = newlineIndex > start && combined.charCodeAt(newlineIndex - 1) === 13 ? newlineIndex - 1 : newlineIndex;
      const rawLine = combined.slice(start, end);
      if (Buffer.byteLength(rawLine, "utf8") > MAX_LINE_BYTES) {
        this.#handleSocketClosed(socket, "frame exceeded size limit", "protocol");
        return;
      }
      if (rawLine.length > 0) {
        this.#handleLine(rawLine);
        if (this.#socket !== socket) {
          return;
        }
      }
      start = newlineIndex + 1;
      newlineIndex = combined.indexOf("\n", start);
    }

    const remainder = start === 0 ? combined : combined.slice(start);
    const remainderBytes = Buffer.byteLength(remainder, "utf8");
    if (remainderBytes > MAX_LINE_BYTES) {
      this.#handleSocketClosed(socket, "frame exceeded size limit", "protocol");
      return;
    }
    this.#lineBuffer = remainder;
    this.#lineBufferBytes = remainderBytes;
  }

  #handleLine(rawLine: string): void {
    let parsed: unknown;
    try {
      parsed = JSON.parse(rawLine);
    } catch (err) {
      this.#reportError(new NamedropIpcError("Malformed JSON frame from Namedrop bridge", "protocol", { cause: err }));
      return;
    }
    if (!isRecord(parsed)) {
      this.#reportError(new NamedropIpcError("Non-object JSON frame from Namedrop bridge", "protocol"));
      return;
    }

    if (typeof parsed.id === "string") {
      const pending = this.#pending.get(parsed.id);
      if (!pending) return;
      this.#pending.delete(parsed.id);
      pending.cleanup();
      if (parsed.ok === true) {
        if (!("result" in parsed)) {
          pending.reject(
            new NamedropIpcError(`Malformed IPC reply for '${pending.type}': missing 'result'`, "protocol", {
              transmitted: true,
            }),
          );
          return;
        }
        pending.resolve(parsed.result);
      } else {
        const message =
          typeof parsed.error === "string" && parsed.error.length > 0
            ? parsed.error
            : `IPC request '${pending.type}' failed`;
        pending.reject(new NamedropIpcError(message, "bridge_error", { transmitted: true }));
      }
      return;
    }

    if (parsed.id === null && parsed.ok === false) {
      const message =
        typeof parsed.error === "string" && parsed.error.length > 0
          ? parsed.error
          : "Bridge reported an uncorrelated protocol error";
      this.#reportError(new NamedropIpcError(message, "protocol", { transmitted: true }));
      return;
    }

    if (typeof parsed.event === "string") {
      this.#dispatchEvent(parsed);
    }
  }

  #dispatchEvent(frame: Record<string, unknown>): void {
    if (frame.event === "push_delivery") {
      try {
        const event = parsePushDeliveryEvent(frame);
        this.#onPushDelivery?.(event);
      } catch (err) {
        this.#reportError(err);
      }
      return;
    }

    if (frame.event === "alias_changed") {
      try {
        const event = parseAliasChangedEvent(frame);
        this.#onAliasChanged?.(event);
      } catch (err) {
        this.#reportError(err);
      }
    }
  }

  #sendRaw(type: string, payload: Record<string, unknown>, signal?: AbortSignal): Promise<unknown> {
    const socket = this.#socket;
    if (this.#disposed) {
      return Promise.reject(new NamedropIpcError("IPC client is disposed", "disposed", { transmitted: false }));
    }
    if (signal?.aborted) {
      return Promise.reject(makeAbortError(type, false, signal.reason));
    }
    if (!socket || socket.destroyed || !socket.writable) {
      return Promise.reject(new NamedropIpcError("IPC socket is not connected", "closed", { transmitted: false }));
    }

    const id = `req-${this.#nextRequestId}`;
    this.#nextRequestId += 1;
    // Envelope fields come last so payload keys can never overwrite protocol framing.
    const frame = `${JSON.stringify({ ...payload, id, type })}\n`;

    return new Promise((resolve, reject) => {
      const cleanup = (): void => {
        clearTimeout(timer);
        if (signal && onAbort) {
          signal.removeEventListener("abort", onAbort);
        }
      };

      const onAbort = signal
        ? (): void => {
            const entry = this.#pending.get(id);
            if (!entry) return;
            this.#pending.delete(id);
            entry.cleanup();
            entry.reject(makeAbortError(type, true, signal.reason));
          }
        : undefined;

      const timer = setTimeout(() => {
        const entry = this.#pending.get(id);
        if (!entry) return;
        this.#pending.delete(id);
        entry.cleanup();
        entry.reject(
          new NamedropIpcError(`IPC request '${type}' timed out after ${this.#requestTimeoutMs}ms`, "timeout", {
            transmitted: true,
          }),
        );
      }, this.#requestTimeoutMs);
      timer.unref?.();

      if (signal && onAbort) {
        signal.addEventListener("abort", onAbort, { once: true });
      }
      this.#pending.set(id, { type, resolve, reject, cleanup });

      try {
        socket.write(frame, "utf8", (err) => {
          if (!err) return;
          const entry = this.#pending.get(id);
          if (!entry) return;
          this.#pending.delete(id);
          entry.cleanup();
          entry.reject(
            new NamedropIpcError(`Failed to write IPC frame '${type}': ${err.message}`, "closed", {
              transmitted: true,
              cause: err,
            }),
          );
        });
      } catch (err) {
        const entry = this.#pending.get(id);
        if (!entry) return;
        this.#pending.delete(id);
        entry.cleanup();
        const message = err instanceof Error ? err.message : String(err);
        entry.reject(
          new NamedropIpcError(`Failed to write IPC frame '${type}': ${message}`, "closed", {
            transmitted: true,
            cause: err,
          }),
        );
      }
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
      await this.#ensureSocketConnected(true, 1);
    } catch (err) {
      this.#reportError(err);
    }
  }

  #maybeSpawnEnsure(): void {
    if (this.#consecutiveEnsureFailures >= MAX_CONSECUTIVE_ENSURE_FAILURES) {
      return;
    }
    const now = Date.now();
    if (now - this.#lastEnsureAt < this.#ensureCooldownMs) {
      return;
    }
    this.#lastEnsureAt = now;
    this.#consecutiveEnsureFailures += 1;

    if (this.#spawnEnsureOverride) {
      try {
        this.#spawnEnsureOverride();
      } catch (err) {
        this.#reportError(err);
      }
      return;
    }

    try {
      const child = spawn(this.namedropBin, [...ENSURE_BRIDGE_ARGS], {
        detached: true,
        stdio: "ignore",
        env: this.#env,
      });
      child.on("error", (err) => {
        this.#reportError(err);
      });
      child.unref();
    } catch (err) {
      this.#reportError(err);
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
      this.#pending.delete(id);
      pending.cleanup();
      pending.reject(error);
    }
  }

  #emitReconnect(result: HelloResult): void {
    try {
      this.#onReconnect?.(result);
    } catch (err) {
      this.#reportError(err);
    }
  }

  #reportError(err: unknown): void {
    const error = err instanceof Error ? err : new Error(String(err));
    try {
      this.#onError?.(error);
    } catch {
      // Never let a diagnostic callback break the IPC event loop.
    }
  }

  #sleep(ms: number): Promise<void> {
    const disposeSignal = this.#disposeController.signal;
    if (ms <= 0 || this.#disposed || disposeSignal.aborted) return Promise.resolve();
    return new Promise((resolve) => {
      const finish = (): void => {
        clearTimeout(timer);
        disposeSignal.removeEventListener("abort", finish);
        resolve();
      };
      const timer = setTimeout(finish, ms);
      timer.unref?.();
      disposeSignal.addEventListener("abort", finish, { once: true });
    });
  }
}
