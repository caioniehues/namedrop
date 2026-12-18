// Minimal ambient declarations so `npm run typecheck` (`tsc --noEmit`)
// works zero-dependency in standalone checkouts without installing node_modules.
// Not embedded by src/install.rs into the installed ~/.pi/agent/extensions/namedrop/ package.

declare namespace NodeJS {
  interface ProcessEnv {
    [key: string]: string | undefined;
  }
  interface Timeout {
    unref?(): this;
    ref?(): this;
  }
  interface ErrnoException extends Error {
    code?: string;
    errno?: number;
    syscall?: string;
    path?: string;
  }
}

declare const process: {
  readonly env: NodeJS.ProcessEnv;
  readonly pid: number;
  readonly platform: string;
  cwd(): string;
};

declare class Buffer extends Uint8Array {
  static from(value: string, encoding?: string): Buffer;
  static from(value: ArrayLike<number> | ArrayBufferLike): Buffer;
  static byteLength(value: string | Uint8Array, encoding?: string): number;
  toString(encoding?: string, start?: number, end?: number): string;
}

declare interface AbortSignal {
  readonly aborted: boolean;
  readonly reason: unknown;
  throwIfAborted(): void;
  addEventListener(type: "abort", listener: () => void, options?: { once?: boolean }): void;
  removeEventListener(type: "abort", listener: () => void): void;
}

declare class AbortController {
  readonly signal: AbortSignal;
  abort(reason?: unknown): void;
}

declare function setTimeout(callback: (...args: unknown[]) => void, ms?: number): NodeJS.Timeout;
declare function clearTimeout(id: NodeJS.Timeout | undefined): void;
declare function setInterval(callback: (...args: unknown[]) => void, ms?: number): NodeJS.Timeout;
declare function clearInterval(id: NodeJS.Timeout | undefined): void;

declare module "node:os" {
  export function homedir(): string;
  export function tmpdir(): string;
  const osDefault: { homedir: typeof homedir; tmpdir: typeof tmpdir };
  export default osDefault;
}

declare module "node:path" {
  export function join(...paths: string[]): string;
  export function resolve(...paths: string[]): string;
  export function dirname(p: string): string;
  export function basename(p: string, suffix?: string): string;
  export function isAbsolute(p: string): boolean;
  const pathDefault: {
    join: typeof join;
    resolve: typeof resolve;
    dirname: typeof dirname;
    basename: typeof basename;
    isAbsolute: typeof isAbsolute;
  };
  export default pathDefault;
}

declare module "node:fs" {
  export function existsSync(p: string): boolean;
  export function readFileSync(p: string, encoding: "utf8"): string;
  export function writeFileSync(p: string, data: string | Uint8Array, encoding?: string): void;
  export function mkdirSync(p: string, options?: { recursive?: boolean; mode?: number }): string | undefined;
  export function mkdtempSync(prefix: string): string;
  export function chmodSync(p: string, mode: number): void;
  export function rmSync(p: string, options?: { recursive?: boolean; force?: boolean }): void;
  export function unlinkSync(p: string): void;
  export function statSync(p: string): { mode: number; isFile(): boolean; isDirectory(): boolean; isSocket(): boolean };
  const fsDefault: {
    existsSync: typeof existsSync;
    readFileSync: typeof readFileSync;
    writeFileSync: typeof writeFileSync;
    mkdirSync: typeof mkdirSync;
    mkdtempSync: typeof mkdtempSync;
    chmodSync: typeof chmodSync;
    rmSync: typeof rmSync;
    unlinkSync: typeof unlinkSync;
    statSync: typeof statSync;
  };
  export default fsDefault;
}

declare module "node:fs/promises" {
  export function access(p: string, mode?: number): Promise<void>;
  const fsPromisesDefault: {
    access: typeof access;
  };
  export default fsPromisesDefault;
}

declare module "node:child_process" {
  export interface ChildProcess {
    unref(): void;
    on(event: "error", listener: (err: Error) => void): this;
    on(event: "exit", listener: (code: number | null, signal: string | null) => void): this;
    on(event: string, listener: (...args: unknown[]) => void): this;
    once(event: "error", listener: (err: Error) => void): this;
    once(event: string, listener: (...args: unknown[]) => void): this;
    kill?(signal?: string | number): boolean;
  }
  export function spawn(
    command: string,
    args?: readonly string[],
    options?: {
      cwd?: string;
      env?: NodeJS.ProcessEnv;
      stdio?: "ignore" | "pipe" | "inherit" | ReadonlyArray<"ignore" | "pipe" | "inherit">;
      detached?: boolean;
    },
  ): ChildProcess;
  export function execFileSync(
    file: string,
    args: readonly string[],
    options: {
      env?: NodeJS.ProcessEnv;
      encoding: "utf8";
      stdio?: ReadonlyArray<"ignore" | "pipe" | "inherit">;
      timeout?: number;
    },
  ): string;
}

declare module "node:net" {
  export interface Socket {
    readonly destroyed: boolean;
    readonly writable: boolean;
    readonly writableEnded?: boolean;
    readonly readyState?: string;
    write(chunk: string | Uint8Array, cb?: (err?: Error | null) => void): boolean;
    write(chunk: string, encoding: string, cb?: (err?: Error | null) => void): boolean;
    end(cb?: () => void): this;
    destroy(error?: Error): this;
    unref(): this;
    ref(): this;
    setEncoding(encoding: string): this;
    on(event: "data", listener: (chunk: Buffer) => void): this;
    on(event: "data", listener: (chunk: string) => void): this;
    on(event: "connect", listener: () => void): this;
    on(event: "close", listener: (hadError: boolean) => void): this;
    on(event: "end", listener: () => void): this;
    on(event: "error", listener: (err: NodeJS.ErrnoException) => void): this;
    on(event: string, listener: (...args: unknown[]) => void): this;
    once(event: "connect", listener: () => void): this;
    once(event: "error", listener: (err: NodeJS.ErrnoException) => void): this;
    once(event: "close", listener: (hadError: boolean) => void): this;
    once(event: string, listener: (...args: unknown[]) => void): this;
    off(event: "error", listener: (err: NodeJS.ErrnoException) => void): this;
    off(event: "connect", listener: () => void): this;
    off(event: string, listener: (...args: unknown[]) => void): this;
    removeListener(event: string, listener: (...args: unknown[]) => void): this;
    removeAllListeners(event?: string): this;
  }
  export interface Server {
    listen(path: string, listeningListener?: () => void): this;
    close(cb?: (err?: Error) => void): this;
    on(event: string, listener: (...args: unknown[]) => void): this;
    once(event: string, listener: (...args: unknown[]) => void): this;
  }
  export function createConnection(options: { path: string } | string, connectListener?: () => void): Socket;
  export function createServer(connectionListener?: (socket: Socket) => void): Server;
  const netDefault: {
    createConnection: typeof createConnection;
    createServer: typeof createServer;
  };
  export default netDefault;
}

declare module "node:util" {
  export function stripVTControlCharacters(text: string): string;
}

declare module "node:string_decoder" {
  export class StringDecoder {
    constructor(encoding?: string);
    write(buffer: Buffer | Uint8Array): string;
    end(buffer?: Buffer | Uint8Array): string;
  }
}

declare module "node:module" {
  export function registerHooks(hooks: {
    resolve?: (
      specifier: string,
      context: Record<string, unknown>,
      nextResolve: (specifier: string, context: Record<string, unknown>) => unknown,
    ) => unknown;
  }): void;
}

declare module "node:assert/strict" {
  const assertStrict: {
    (value: unknown, message?: string | Error): asserts value;
    ok(value: unknown, message?: string | Error): asserts value;
    equal<T>(actual: unknown, expected: T, message?: string | Error): asserts actual is T;
    notEqual(actual: unknown, expected: unknown, message?: string | Error): void;
    deepEqual(actual: unknown, expected: unknown, message?: string | Error): void;
    match(value: string, regExp: RegExp, message?: string | Error): void;
    doesNotMatch(value: string, regExp: RegExp, message?: string | Error): void;
    rejects(
      block: (() => Promise<unknown>) | Promise<unknown>,
      error?: RegExp | ((err: unknown) => boolean) | Record<string, unknown>,
      message?: string | Error,
    ): Promise<void>;
    throws(
      block: () => unknown,
      error?: RegExp | ((err: unknown) => boolean) | Record<string, unknown>,
      message?: string | Error,
    ): void;
    fail(message?: string | Error): never;
  };
  export default assertStrict;
}

declare module "node:test" {
  export interface TestContext {
    after(fn: () => void | Promise<void>): void;
  }
  export function test(name: string, fn: (t: TestContext) => void | Promise<void>): void;
  export default test;
}

declare module "typebox" {
  export interface TSchema {
    readonly [key: string]: unknown;
  }
  export interface TSchemaTyped<T> extends TSchema {
    readonly "~static"?: T;
  }
  export interface TOptional<T extends TSchema> extends TSchema {
    readonly "~optional": true;
    readonly "~inner": T;
  }
  type StaticProp<T> = T extends TOptional<infer Inner> ? Static<Inner> : Static<T>;
  type RequiredKeys<P extends Record<string, TSchema>> = {
    [K in keyof P]: P[K] extends TOptional<TSchema> ? never : K;
  }[keyof P];
  type OptionalKeys<P extends Record<string, TSchema>> = {
    [K in keyof P]: P[K] extends TOptional<TSchema> ? K : never;
  }[keyof P];
  type StaticObject<P extends Record<string, TSchema>> = {
    [K in RequiredKeys<P>]: StaticProp<P[K]>;
  } & {
    [K in OptionalKeys<P>]?: StaticProp<P[K]>;
  };
  export type Static<T> = T extends TSchemaTyped<infer U>
    ? U
    : T extends TOptional<infer Inner>
      ? Static<Inner> | undefined
      : unknown;
  export const Type: {
    Object<P extends Record<string, TSchema>>(
      properties: P,
      options?: Record<string, unknown>,
    ): TSchemaTyped<StaticObject<P>>;
    String(options?: Record<string, unknown>): TSchemaTyped<string>;
    Number(options?: Record<string, unknown>): TSchemaTyped<number>;
    Integer(options?: Record<string, unknown>): TSchemaTyped<number>;
    Boolean(options?: Record<string, unknown>): TSchemaTyped<boolean>;
    Array<T extends TSchema>(items: T, options?: Record<string, unknown>): TSchemaTyped<Static<T>[]>;
    Optional<T extends TSchema>(schema: T): TOptional<T>;
    Union<T extends readonly TSchema[]>(
      anyOf: [...T],
      options?: Record<string, unknown>,
    ): TSchemaTyped<Static<T[number]>>;
    Literal<T extends string | number | boolean>(value: T, options?: Record<string, unknown>): TSchemaTyped<T>;
    Unsafe<T = unknown>(schema: Record<string, unknown>): TSchemaTyped<T>;
    Record<K extends TSchema, V extends TSchema>(
      keySchema: K,
      valueSchema: V,
      options?: Record<string, unknown>,
    ): TSchemaTyped<Record<string, Static<V>>>;
    Unknown(options?: Record<string, unknown>): TSchemaTyped<unknown>;
  };
}

declare module "@earendil-works/pi-tui" {
  export class Text {
    constructor(text: string, paddingX: number, paddingY: number);
    render(width: number): string[];
  }
}

declare module "@earendil-works/pi-coding-agent" {
  export interface TextContent {
    type: "text";
    text: string;
  }
  export interface AgentToolResult<TDetails = unknown> {
    content: TextContent[];
    details: TDetails;
    isError?: boolean;
  }
  export interface ContextUsage {
    tokens: number | null;
    contextWindow: number;
    percent: number | null;
  }
  export type ExtensionMode = "tui" | "rpc" | "json" | "print";
  export interface ExtensionContext {
    cwd: string;
    hasUI: boolean;
    mode: ExtensionMode;
    model: { id: string; provider?: string } | undefined;
    sessionManager: {
      getSessionId(): string;
    };
    isIdle(): boolean;
    getContextUsage(): ContextUsage | undefined;
    ui: {
      notify(message: string, type?: "info" | "warning" | "error"): void;
      setStatus(key: string, text: string | undefined): void;
    };
  }
  export interface ExtensionToolContext extends ExtensionContext {}
  export interface ExtensionCommandContext extends ExtensionContext {}
  export interface SessionStartEvent {
    type: "session_start";
    reason: "startup" | "reload" | "new" | "resume" | "fork";
    previousSessionFile?: string;
  }
  export interface SessionShutdownEvent {
    type: "session_shutdown";
    reason: "quit" | "reload" | "new" | "resume" | "fork";
    targetSessionFile?: string;
  }
  export interface AgentStartEvent {
    type: "agent_start";
  }
  export interface TurnEndEvent {
    type: "turn_end";
    turnIndex: number;
    message: unknown;
    toolResults: readonly unknown[];
  }
  export interface AgentEndEvent {
    type: "agent_end";
    messages: readonly unknown[];
  }
  export type InputSource = "interactive" | "rpc" | "extension";
  export interface InputEvent {
    type: "input";
    text: string;
    source: InputSource;
    streamingBehavior?: "steer" | "followUp";
  }
  export type InputEventResult = { action: "handled" } | { action: "continue" } | { action: "transform"; text: string };
  interface BeforeAgentStartEventBase {
    type: "before_agent_start";
    readonly systemPrompt: string;
    systemPromptOptions: {
      sections: Record<string, string>;
    };
  }
  export interface BeforeAgentStartUserEvent extends BeforeAgentStartEventBase {
    messageType: "user";
    prompt: string;
  }
  export interface BeforeAgentStartCustomEvent extends BeforeAgentStartEventBase {
    messageType: "custom";
    message: {
      customType: string;
      content: string | TextContent[];
      display: boolean;
      details?: unknown;
    };
  }
  export type BeforeAgentStartEvent = BeforeAgentStartUserEvent | BeforeAgentStartCustomEvent;
  export interface BeforeAgentStartEventResult {
    message?: {
      customType: string;
      content: string;
      display: boolean;
      details?: unknown;
    };
    systemPrompt?: string;
  }
  export interface BoundaryResult {
    entries?: unknown[];
    continue?: boolean;
  }
  export type AgentBeforeSettleEventResult = BoundaryResult;
  export interface AgentBeforeSettleEvent {
    type: "agent_before_settle";
    entries: unknown[];
    continue: boolean;
    outcome: "completed" | "aborted" | "error";
    context: {
      contextEntries: readonly unknown[];
      contextMessages: readonly unknown[];
      llmMessages: readonly unknown[];
      pendingMessages: readonly unknown[];
      canContinue: boolean;
    };
  }
  export interface AgentSettledEvent {
    type: "agent_settled";
    aborted: boolean;
  }
  export type ExtensionHandler<E, R = undefined> = (event: E, ctx: ExtensionContext) => Promise<R | void> | R | void;
  export interface ToolDefinition<
    TParams extends import("typebox").TSchema = import("typebox").TSchema,
    TDetails = unknown,
  > {
    name: string;
    label: string;
    description: string;
    promptSnippet?: string;
    reachesTools?: (input: Record<string, unknown>) => "all" | readonly string[];
    exposure?: "direct" | "model-only" | "codemode" | "deferred" | "hidden";
    namespace?: {
      name: string;
      aliases?: readonly string[];
      description?: string;
      instructions?: string;
    };
    annotations?: {
      readOnlyHint?: boolean;
      idempotentHint?: boolean;
      destructiveHint?: boolean;
      openWorldHint?: boolean;
    };
    parameters: TParams;
    renderResult?(
      result: AgentToolResult<TDetails>,
      options: { expanded: boolean; isPartial: boolean },
      theme: { fg(color: string, text: string): string },
      context: { isError: boolean; keyHint(binding: "app.tools.expand", description: string): string },
    ): import("@earendil-works/pi-tui").Text;
    execute(
      toolCallId: string,
      params: import("typebox").Static<TParams>,
      signal: AbortSignal | undefined,
      onUpdate: unknown,
      ctx: ExtensionToolContext,
    ): Promise<AgentToolResult<TDetails>>;
  }
  export interface ExtensionAPI {
    registerMessageRenderer(
      customType: string,
      renderer: (
        message: { content: unknown; details?: unknown },
        options: { expanded: boolean; outputPad: number; keyHint(binding: "app.tools.expand", description: string): string },
        theme: { fg(color: string, text: string): string },
      ) => import("@earendil-works/pi-tui").Text | undefined,
    ): void;
    on(event: "session_start", handler: ExtensionHandler<SessionStartEvent>): () => void;
    on(event: "session_shutdown", handler: ExtensionHandler<SessionShutdownEvent>): () => void;
    on(event: "agent_start", handler: ExtensionHandler<AgentStartEvent>): () => void;
    on(event: "turn_end", handler: ExtensionHandler<TurnEndEvent>): () => void;
    on(event: "agent_end", handler: ExtensionHandler<AgentEndEvent>): () => void;
    on(event: "input", handler: ExtensionHandler<InputEvent, InputEventResult>): () => void;
    on(
      event: "before_agent_start",
      handler: ExtensionHandler<BeforeAgentStartEvent, BeforeAgentStartEventResult>,
    ): () => void;
    on(
      event: "agent_before_settle",
      handler: ExtensionHandler<AgentBeforeSettleEvent, AgentBeforeSettleEventResult>,
    ): () => void;
    on(event: "agent_settled", handler: ExtensionHandler<AgentSettledEvent>): () => void;
    registerTool<TParams extends import("typebox").TSchema = import("typebox").TSchema, TDetails = unknown>(
      tool: ToolDefinition<TParams, TDetails>,
    ): void;
    getAllTools?(): Array<{ name: string; reachesTools?: unknown; exposure?: string }>;
    getActiveTools?(): string[];
    setActiveTools?(toolNames: string[]): void;
    registerCommand(
      name: string,
      spec: {
        description?: string;
        getArgumentCompletions?: (
          prefix: string,
        ) => Array<{ value: string; label: string }> | null | Promise<Array<{ value: string; label: string }> | null>;
        handler: (args: string, ctx: ExtensionCommandContext) => Promise<void>;
      },
    ): void;
    sendMessage(
      message: {
        customType: string;
        content: string;
        display: boolean;
        details?: unknown;
      },
      options?: {
        triggerTurn?: boolean;
        deliverAs?: "steer" | "followUp" | "nextTurn";
      },
    ): void;
    exec(
      command: string,
      args: string[],
      options?: {
        signal?: AbortSignal;
        timeout?: number;
        cwd?: string;
        maxBuffer?: number;
      },
    ): Promise<{ stdout: string; stderr: string; code: number; killed?: boolean; truncated?: boolean }>;
  }
}
