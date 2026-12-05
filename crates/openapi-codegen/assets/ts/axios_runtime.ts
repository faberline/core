import axios from "axios";
import type { AxiosInstance } from "axios";

export interface ClientConfig {
  baseUrl: string;
  axios?: AxiosInstance;
  headers?: Record<string, string>;
  /**
   * Verify the server against a private CA instead of the public roots. Needs
   * an axios instance that carries it -- see `privateCaAxios`.
   */
  trust?: PrivateTrust;
  transport?: TransportPolicy;
  /**
   * Epic #1296 POST-twin fallback: when true, every generated `QUERY`
   * operation is sent as `POST` against its documented twin path instead of
   * the HTTP `QUERY` method (RFC 10008). Off by default.
   */
  usePostFallback?: boolean;
  /**
   * Opt-in retry. Without it a call is sent once. Only an operation whose
   * retry class allows it is retried (see `RetryClass`).
   */
  retry?: RetryPolicy;
}


export interface PrivateTrust {
  /** Path to the PEM bundle holding the CA that signed the server's leaf. */
  caBundle: string;
  /**
   * The DNS name the leaf must assert. The base URL has to address this same
   * name: a client that verified one name while addressing another would be
   * checking a certificate it never actually relies on.
   */
  serverName: string;
}

export interface TransportPolicy {
  targetConcurrency?: number;
  maxConnections?: number;
  maxInFlightPerOrigin?: number;
  maxKeepaliveConnections?: number;
  keepaliveExpiryMs?: number;
  poolTimeoutMs?: number;
}

const DEFAULT_MAX_CONNECTIONS = 128;
const DEFAULT_MAX_KEEPALIVE_CONNECTIONS = 16;
const DEFAULT_KEEPALIVE_EXPIRY_MS = 5000;
const DEFAULT_POOL_TIMEOUT_MS = 5000;

export function recommendedH2Connections(concurrency: number, parallelism = 1): number {
  const cap = Math.max(1, parallelism);
  if (concurrency <= 2) return 1;
  return Math.max(1, Math.min(cap, Math.ceil(Math.log(concurrency))));
}

class Admission {
  private active = 0;
  private readonly waiters: Array<() => void> = [];
  constructor(private readonly maxInFlight: number) {}

  async acquire(timeoutMs: number): Promise<() => void> {
    if (this.active < this.maxInFlight) {
      this.active += 1;
      return () => this.release();
    }
    return new Promise((resolve, reject) => {
      let done = false;
      let timer: ReturnType<typeof setTimeout>;
      const wake = () => {
        if (done) return;
        done = true;
        clearTimeout(timer);
        this.active += 1;
        resolve(() => this.release());
      };
      timer = setTimeout(() => {
        if (done) return;
        done = true;
        const index = this.waiters.indexOf(wake);
        if (index >= 0) this.waiters.splice(index, 1);
        reject(new Error(`pool timeout after ${timeoutMs}ms`));
      }, timeoutMs);
      this.waiters.push(wake);
    });
  }

  private release(): void {
    this.active = Math.max(0, this.active - 1);
    const wake = this.waiters.shift();
    if (wake) wake();
  }
}

const admissions = new WeakMap<ClientConfig, Map<string, Admission>>();

function policy(config: ClientConfig): Required<TransportPolicy> {
  const p = config.transport ?? {};
  const maxConnections = Math.max(1, p.maxConnections ?? DEFAULT_MAX_CONNECTIONS);
  return {
    targetConcurrency: Math.max(1, p.targetConcurrency ?? maxConnections),
    maxConnections,
    maxInFlightPerOrigin: Math.max(1, p.maxInFlightPerOrigin ?? p.targetConcurrency ?? maxConnections),
    maxKeepaliveConnections: Math.max(0, p.maxKeepaliveConnections ?? DEFAULT_MAX_KEEPALIVE_CONNECTIONS),
    keepaliveExpiryMs: Math.max(0, p.keepaliveExpiryMs ?? DEFAULT_KEEPALIVE_EXPIRY_MS),
    poolTimeoutMs: Math.max(0, p.poolTimeoutMs ?? DEFAULT_POOL_TIMEOUT_MS),
  };
}

async function acquireAdmission(config: ClientConfig, url: URL): Promise<() => void> {
  const p = policy(config);
  let byOrigin = admissions.get(config);
  if (!byOrigin) {
    byOrigin = new Map();
    admissions.set(config, byOrigin);
  }
  const key = url.origin;
  let admission = byOrigin.get(key);
  if (!admission) {
    admission = new Admission(p.maxInFlightPerOrigin);
    byOrigin.set(key, admission);
  }
  return admission.acquire(p.poolTimeoutMs);
}

export interface CallOptions {
  /** Abort the request. A caller abort rejects with `CancelledError`. */
  signal?: AbortSignal;
  /** Give up after this many milliseconds. Rejects with `DeadlineExceededError`. */
  timeoutMs?: number;
}

export class DeadlineExceededError extends Error {
  readonly timeoutMs: number;
  constructor(timeoutMs: number) {
    super(`deadline of ${timeoutMs}ms exceeded`);
    this.name = "DeadlineExceededError";
    this.timeoutMs = timeoutMs;
  }
}

export class CancelledError extends Error {
  constructor() {
    super("request cancelled");
    this.name = "CancelledError";
  }
}

interface CallScope {
  signal: AbortSignal | undefined;
  failure(): Error | undefined;
  dispose(): void;
}

function openCallScope(options?: CallOptions): CallScope {
  const signal = options?.signal;
  const timeoutMs = options?.timeoutMs;
  if (signal === undefined && timeoutMs === undefined) {
    return { signal: undefined, failure: () => undefined, dispose: () => {} };
  }
  const controller = new AbortController();
  let failure: Error | undefined;
  const onAbort = () => {
    failure ??= new CancelledError();
    controller.abort();
  };
  if (signal?.aborted) onAbort();
  else signal?.addEventListener("abort", onAbort, { once: true });
  let timer: ReturnType<typeof setTimeout> | undefined;
  if (timeoutMs !== undefined) {
    timer = setTimeout(() => {
      failure ??= new DeadlineExceededError(timeoutMs);
      controller.abort();
    }, timeoutMs);
  }
  return {
    signal: controller.signal,
    failure: () => failure,
    dispose: () => {
      if (timer !== undefined) clearTimeout(timer);
      signal?.removeEventListener("abort", onAbort);
    },
  };
}

/** The `x-retry-class` of an operation. */
export type RetryClass = "safe-read" | "idempotency-key" | "non-retryable";

export interface RetryPolicy {
  /** Total attempts including the first. Default 3. */
  maxAttempts?: number;
  /**
   * Wait before attempt `attempt + 1`; `attempt` counts from 1. No jitter, no cap.
   * When set, it replaces the exponential rule below (a `Retry-After` header
   * of the response still wins, capped by `maxDelayMs`).
   */
  delayMs?: (attempt: number) => number;
  /**
   * Base of the exponential delay, in ms. Default 100. The delay before attempt
   * `attempt + 1` is `min(maxDelayMs, baseDelayMs * 2 ** (attempt - 1))`, before jitter.
   * Without `delayMs`, the default is this exponential rule (it was linear before).
   */
  baseDelayMs?: number;
  /**
   * Cap on any retry delay, in ms, including a server `Retry-After`. Default 5000.
   */
  maxDelayMs?: number;
  /**
   * Jitter share, clamped into [0, 1]. Default 0.2. An exponential delay `d` is
   * drawn from `[d * (1 - jitter), d)`. A `Retry-After` delay has no jitter.
   */
  jitter?: number;
  /** Clock in ms since the epoch, for `Retry-After` dates and the deadline. Default `Date.now`. */
  now?: () => number;
  /**
   * Waits one retry delay, in ms. Default: a timer. Set it in tests. The second
   * argument is the `signal` of the call options, so that a custom sleeper can
   * stop when the call is cancelled.
   */
  sleep?: (ms: number, signal?: AbortSignal) => Promise<void>;
  /** Random source in [0, 1) for the jitter. Default `Math.random`. */
  random?: () => number;
}

export interface RequestArgs {
  method: string;
  path: string;
  query?: Record<string, unknown>;
  body?: unknown;
  headers?: Record<string, string>;
  expectBody?: boolean;
  retryClass?: RetryClass;
}


/**
 * A private trust anchor is only meaningful if the transport actually consults
 * it, and if the name being verified is the name being addressed.
 *
 * Neither can be arranged after the fact, so both are checked before the first
 * byte goes out. There is deliberately no option to skip verification: when the
 * server cannot be verified, the fix is the anchor or the name -- not the check.
 */
function assertTrustIsHonoured(config: ClientConfig, carrier: unknown): void {
  const trust = config.trust;
  if (!trust) return;
  const addressed = new URL(config.baseUrl).hostname;
  if (addressed !== trust.serverName) {
    throw new Error(
      `this client would verify ${trust.serverName} while addressing ${addressed}; ` +
        "point the base URL at the name the certificate asserts",
    );
  }
  if (!carrier) {
    throw new Error(
      "config.trust needs a transport that carries it: build one with " +
        "privateCaAxios(config.trust) and pass it as config.axios",
    );
  }
}

/**
 * An axios instance that verifies the server against `trust.caBundle` and
 * nothing else -- the public roots are not consulted, because a private trust
 * domain merely *added* to the public set still lets any public CA certify this
 * name.
 *
 * Node only: a browser has no way to add a trust anchor.
 */
export async function privateCaAxios(trust: PrivateTrust): Promise<AxiosInstance> {
  // Non-literal specifiers so a browser bundle never type-resolves these.
  const fsModule = "node:fs";
  const httpsModule = "node:https";
  const { readFileSync } = (await import(fsModule)) as any;
  const https = (await import(httpsModule)) as any;
  return axios.create({
    httpsAgent: new https.Agent({
      ca: readFileSync(trust.caBundle, "utf8"),
      servername: trust.serverName,
      rejectUnauthorized: true,
    }),
  });
}

const RETRY_STATUSES = new Set([429, 500, 502, 503, 504]);

function hasIdempotencyKey(config: ClientConfig, args: RequestArgs): boolean {
  const headers = { ...config.headers, ...args.headers };
  return Object.entries(headers).some(
    ([name, value]) => name.toLowerCase() === "idempotency-key" && String(value) !== "",
  );
}

function newIdempotencyKey(): string {
  const c = (globalThis as any).crypto;
  if (typeof c?.randomUUID !== "function") {
    throw new Error("no secure random source for the Idempotency-Key");
  }
  return c.randomUUID();
}

/**
 * Returns `args` with a default `Idempotency-Key` header for an `idempotency-key`
 * call whose caller gave no `Idempotency-Key` header (any value, also empty, counts as given).
 * `request` calls it one time, so every attempt and the 401 re-send share the key.
 */
function withIdempotencyKey(config: ClientConfig, args: RequestArgs): RequestArgs {
  if (args.retryClass !== "idempotency-key") return args;
  const merged = { ...config.headers, ...args.headers };
  if (Object.keys(merged).some((name) => name.toLowerCase() === "idempotency-key")) return args;
  return { ...args, headers: { ...args.headers, "Idempotency-Key": newIdempotencyKey() } };
}

/**
 * An axios error keeps the request headers in `config` and the request in `request`.
 * Drop both before the error leaves `request`, so the Idempotency-Key reaches no error text (rule f).
 * The status and the retry-after header stay, for `isUnauthorized`, `isRetryable` and `retryAfterOf`.
 */
function scrubAxiosFailure(error: unknown): unknown {
  const failure = error as any;
  if (typeof failure?.config === "object" && failure.config !== null) {
    failure.config = { ...failure.config, headers: {} };
    delete failure.request;
  }
  const response = failure?.response;
  if (typeof response === "object" && response !== null) {
    if (typeof response.config === "object" && response.config !== null) {
      response.config = { ...response.config, headers: {} };
    }
    delete response.request;
  }
  return error;
}

/** Total attempts for this call: 1 unless a policy is set and the class allows a retry. */
function retryAttempts(config: ClientConfig, args: RequestArgs): number {
  const retry = config.retry;
  if (retry === undefined) return 1;
  const allowed =
    args.retryClass === "safe-read" ||
    (args.retryClass === "idempotency-key" && hasIdempotencyKey(config, args));
  if (!allowed) return 1;
  return Math.max(1, Math.floor(retry.maxAttempts ?? 3));
}

function isRetryable(error: unknown): boolean {
  if (error instanceof DeadlineExceededError || error instanceof CancelledError) return false;
  const status = (error as any)?.response?.status;
  if (typeof status === "number") return RETRY_STATUSES.has(status);
  return true;
}

function pause(ms: number): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

/**
 * A `Retry-After` header as milliseconds: a whole number of seconds, or an HTTP
 * date read against `nowMs`. Any other value (`soon`, `-1`, empty) gives `undefined`.
 */
function parseRetryAfterMs(value: string | undefined, nowMs: number): number | undefined {
  if (value === undefined) return undefined;
  if (/^\d+$/.test(value)) return Number(value) * 1000;
  if (/^[A-Za-z]{3}, \d{2} [A-Za-z]{3} \d{4} \d{2}:\d{2}:\d{2} GMT$/.test(value)) {
    const at = Date.parse(value);
    if (!Number.isNaN(at)) return Math.max(0, at - nowMs);
  }
  return undefined;
}

/**
 * The wait before attempt `attempt + 1`, in ms. Order: a `Retry-After` value,
 * capped by `maxDelayMs` and never jittered; else `delayMs` as it is; else the
 * exponential rule `d = min(maxDelayMs, baseDelayMs * 2 ** (attempt - 1))`,
 * drawn from `[d * (1 - jitter), d)`.
 */
function retryDelayMs(retry: RetryPolicy, attempt: number, retryAfter: string | undefined): number {
  const maxDelayMs = retry.maxDelayMs ?? 5000;
  const now = retry.now ?? Date.now;
  const fromServer = parseRetryAfterMs(retryAfter, now());
  if (fromServer !== undefined) return Math.min(maxDelayMs, fromServer);
  if (retry.delayMs !== undefined) return retry.delayMs(attempt);
  const baseDelayMs = retry.baseDelayMs ?? 100;
  const jitter = Math.min(1, Math.max(0, retry.jitter ?? 0.2));
  const random = retry.random ?? Math.random;
  const d = Math.min(maxDelayMs, baseDelayMs * 2 ** (attempt - 1));
  return d * (1 - jitter + jitter * random());
}

/** The raw `Retry-After` header of a failed axios response, when there is one. */
function retryAfterOf(error: unknown): string | undefined {
  const headers = (error as any)?.response?.headers;
  if (headers === undefined || headers === null) return undefined;
  const value = typeof headers.get === "function" ? headers.get("retry-after") : headers["retry-after"];
  return value === undefined || value === null ? undefined : String(value);
}

export async function request<T>(config: ClientConfig, args: RequestArgs, options?: CallOptions): Promise<T> {
  args = withIdempotencyKey(config, args);
  const instance = config.axios ?? axios.create();
  assertTrustIsHonoured(config, config.axios);
  const url = new URL(config.baseUrl + args.path);
  const attempts = retryAttempts(config, args);
  const retry = config.retry;
  const nowFn = retry?.now ?? Date.now;
  const timeoutMs = options?.timeoutMs;
  const deadlineAt = timeoutMs !== undefined ? nowFn() + timeoutMs : undefined;
  for (let attempt = 1; ; attempt += 1) {
    const release = await acquireAdmission(config, url);
    const scope = openCallScope(
      attempt === 1 || deadlineAt === undefined ? options : { ...options, timeoutMs: deadlineAt - nowFn() },
    );
    let delay = 0;
    try {
      const response = await instance.request<T>({
        method: args.method,
        baseURL: config.baseUrl,
        url: args.path,
        params: args.query,
        data: args.body,
        headers: { "Content-Type": "application/json", ...config.headers, ...args.headers },
        signal: scope.signal,
      }).catch((error: unknown) => {
        throw scrubAxiosFailure(error);
      });
      if (args.expectBody === false) {
        return undefined as T;
      }
      return response.data;
    } catch (error) {
      const failure = scope.failure() ?? error;
      if (attempt >= attempts || !isRetryable(failure)) throw failure;
      delay = retryDelayMs(retry ?? {}, attempt, retryAfterOf(failure));
    } finally {
      scope.dispose();
      release();
    }
    if (options?.signal?.aborted) throw new CancelledError();
    if (timeoutMs !== undefined && deadlineAt !== undefined && delay >= deadlineAt - nowFn()) {
      throw new DeadlineExceededError(timeoutMs);
    }
    await (retry?.sleep ?? pause)(delay, options?.signal);
    if (options?.signal?.aborted) throw new CancelledError();
  }
}

export type NdjsonItem<S> = S extends AsyncIterable<infer U> ? U : never;

export interface NdjsonOptions {
  /** Abort the request and the stream. */
  signal?: AbortSignal;
  /** Abort the request and the stream after this many milliseconds. */
  timeoutMs?: number;
}

export interface NdjsonRequestArgs extends RequestArgs {
  /** Request body sent as NDJSON, one record per line, pulled lazily. */
  ndjsonBody?: AsyncIterable<unknown>;
}

export class NdjsonParseError extends Error {
  readonly line: number;
  constructor(line: number) {
    super(`malformed NDJSON record at line ${line}`);
    this.name = "NdjsonParseError";
    this.line = line;
  }
}

async function* encodeNdjson(items: AsyncIterable<unknown>): AsyncGenerator<Uint8Array> {
  const encoder = new TextEncoder();
  for await (const item of items) {
    yield encoder.encode(JSON.stringify(item) + "\n");
  }
}

async function* decodeNdjson<T>(chunks: AsyncIterable<Uint8Array>): AsyncGenerator<T> {
  const decoder = new TextDecoder();
  let pending = "";
  let line = 0;
  const parse = (text: string): T => {
    try {
      return JSON.parse(text) as T;
    } catch {
      throw new NdjsonParseError(line);
    }
  };
  for await (const chunk of chunks) {
    pending += decoder.decode(chunk, { stream: true });
    let end = pending.indexOf("\n");
    while (end >= 0) {
      const text = pending.slice(0, end).trim();
      pending = pending.slice(end + 1);
      line += 1;
      if (text) yield parse(text);
      end = pending.indexOf("\n");
    }
  }
  pending += decoder.decode();
  const rest = pending.trim();
  if (rest) {
    line += 1;
    yield parse(rest);
  }
}

async function sendNdjson(
  config: ClientConfig,
  args: NdjsonRequestArgs,
  options: NdjsonOptions,
  accept: string,
  responseType: "json" | "stream",
): Promise<{ response: any; release: () => void }> {
  const instance = config.axios ?? axios.create();
  assertTrustIsHonoured(config, config.axios);
  const url = new URL(config.baseUrl + args.path);
  const headers = { "Content-Type": args.ndjsonBody ? "application/x-ndjson" : "application/json", Accept: accept, ...config.headers, ...args.headers };
  const release = await acquireAdmission(config, url);
  const scope = openCallScope(options);
  try {
    let data: unknown = args.body;
    if (args.ndjsonBody) {
      const streamModule = "node:stream";
      const { Readable } = (await import(streamModule)) as any;
      data = Readable.from(encodeNdjson(args.ndjsonBody));
    }
    const response = await instance.request({
      method: args.method,
      baseURL: config.baseUrl,
      url: args.path,
      params: args.query,
      data,
      headers,
      responseType,
      signal: scope.signal,
    });
    return {
      response,
      release: () => {
        scope.dispose();
        release();
      },
    };
  } catch (error) {
    scope.dispose();
    release();
    throw scope.failure() ?? error;
  }
}

export async function requestNdjsonUpload<T>(
  config: ClientConfig,
  args: NdjsonRequestArgs,
  options: NdjsonOptions = {},
): Promise<T> {
  const { response, release } = await sendNdjson(config, args, options, "application/json", "json");
  try {
    if (args.expectBody === false) {
      return undefined as T;
    }
    return response.data as T;
  } finally {
    release();
  }
}

export async function* requestNdjsonStream<T>(
  config: ClientConfig,
  args: NdjsonRequestArgs,
  options: NdjsonOptions = {},
): AsyncGenerator<T> {
  const { response, release } = await sendNdjson(config, args, options, "application/x-ndjson", "stream");
  try {
    yield* decodeNdjson<T>(response.data as AsyncIterable<Uint8Array>);
  } finally {
    release();
  }
}
