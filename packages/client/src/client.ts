import {
  WasmAgentHQError, TaskTimeoutError, RedirectRefusedError, ResponseTooLargeError,
  errorForStatus,
} from "./errors.js";
import type {
  AgentInfo, ApprovalDecisionOptions, ClientOptions, CreateTaskOptions, CreateTaskRequest,
  RequestApprovalOptions, RequestOptions, TaskRecord, TaskResult, TransitionTaskRequest,
  WaitForTaskOptions,
} from "./types.js";
import { validateBearerToken } from "./token.js";

const CONFLICT_ERROR_PREFIX_LIMIT = 4096;

function validateIdempotencyKey(key: unknown): string {
  if (typeof key !== "string" ||
      key.length < 1 ||
      key.length > 128 ||
      !Array.from(key).every(character => {
        const code = character.charCodeAt(0);
        return code >= 0x20 && code <= 0x7e;
      })) {
    throw new TypeError("Invalid idempotency key");
  }
  return key;
}

function positiveInteger(value: number, name: string, max = 2_147_483_647): number {
  if (!Number.isSafeInteger(value) || value <= 0 || value > max) {
    throw new RangeError(`${name} must be a positive integer no greater than ${max}`);
  }
  return value;
}

function abortError(): DOMException {
  return new DOMException("The operation was aborted", "AbortError");
}

function withAbort<T>(promise: PromiseLike<T>, signal: AbortSignal): Promise<T> {
  return new Promise((resolve, reject) => {
    if (signal.aborted) {
      void Promise.resolve(promise).catch(() => {});
      reject(signal.reason);
      return;
    }
    const onAbort = () => {
      signal.removeEventListener("abort", onAbort);
      reject(signal.reason);
    };
    signal.addEventListener("abort", onAbort, { once: true });
    Promise.resolve(promise).then(
      value => { signal.removeEventListener("abort", onAbort); resolve(value); },
      error => { signal.removeEventListener("abort", onAbort); reject(error); },
    );
  });
}

async function readBody(response: Response, limit: number, signal: AbortSignal): Promise<string> {
  const length = response.headers.get("content-length");
  if (length !== null && /^\d+$/.test(length) && Number(length) > limit) {
    if (response.body) void response.body.cancel().catch(() => {});
    throw new ResponseTooLargeError("Application API response exceeds the configured limit");
  }
  if (!response.body) return "";
  const reader = response.body.getReader();
  const chunks: Uint8Array[] = [];
  let total = 0;
  try {
    while (true) {
      const { done, value } = await withAbort(reader.read(), signal);
      if (done) break;
      total += value.byteLength;
      if (total > limit) {
        throw new ResponseTooLargeError("Application API response exceeds the configured limit");
      }
      chunks.push(value);
    }
  } finally {
    void reader.cancel().catch(() => {});
  }
  const bytes = new Uint8Array(total);
  let offset = 0;
  for (const chunk of chunks) {
    bytes.set(chunk, offset);
    offset += chunk.byteLength;
  }
  return new TextDecoder().decode(bytes);
}

async function readConflictCode(response: Response, signal: AbortSignal): Promise<string | undefined> {
  const length = response.headers.get("content-length");
  if (length !== null && /^\d+$/.test(length) && Number(length) > CONFLICT_ERROR_PREFIX_LIMIT) {
    if (response.body) void response.body.cancel().catch(() => {});
    return undefined;
  }
  if (!response.body) return undefined;
  const reader = response.body.getReader();
  let total = 0;
  let prefix = "";
  const decoder = new TextDecoder();
  try {
    while (total < CONFLICT_ERROR_PREFIX_LIMIT) {
      const { done, value } = await withAbort(reader.read(), signal);
      if (done) break;
      const remaining = CONFLICT_ERROR_PREFIX_LIMIT - total;
      const chunk = value.byteLength > remaining ? value.slice(0, remaining) : value;
      total += chunk.byteLength;
      prefix += decoder.decode(chunk, { stream: true });
      const match = /"error"\s*:\s*"([A-Za-z0-9_-]{1,128})"/.exec(prefix);
      if (match) return match[1];
      if (chunk.byteLength < value.byteLength) break;
    }
  } finally {
    void reader.cancel().catch(() => {});
  }
  prefix += decoder.decode();
  const match = /"error"\s*:\s*"([A-Za-z0-9_-]{1,128})"/.exec(prefix);
  return match?.[1];
}

function taskPath(id: string): string {
  if (typeof id !== "string" || !id || id === "." || id === "..") throw new TypeError("Invalid task ID");
  return `/v1/tasks/${encodeURIComponent(id)}`;
}

export class WasmAgentHQClient {
  private readonly baseUrl: string;
  private readonly getToken: () => Promise<string>;
  private readonly timeoutMs: number;
  private readonly maxResponseBytes: number;
  private readonly fetch: typeof globalThis.fetch;

  constructor(options: ClientOptions) {
    let url: URL;
    try { url = new URL(options.baseUrl); } catch { throw new TypeError("Invalid base URL"); }
    if (!["http:", "https:"].includes(url.protocol) || url.username || url.password || url.href.includes("?") || url.href.includes("#")) {
      throw new TypeError("Base URL must be an HTTP(S) URL without credentials, query, or fragment");
    }
    if ((typeof options.token === "string") === (typeof options.getToken === "function")) {
      throw new TypeError("Supply exactly one token or getToken");
    }
    this.baseUrl = `${url.origin}${url.pathname.replace(/\/+$/, "")}`;
    if (typeof options.getToken === "function") {
      this.getToken = options.getToken;
    } else {
      const token = options.token;
      if (typeof token !== "string") throw new TypeError("A token is required");
      try {
        validateBearerToken(token);
      } catch {
        throw new TypeError("Invalid bearer token");
      }
      this.getToken = async () => token;
    }
    this.timeoutMs = positiveInteger(options.timeoutMs ?? 30_000, "timeoutMs");
    this.maxResponseBytes = positiveInteger(options.maxResponseBytes ?? 256 * 1024, "maxResponseBytes");
    this.fetch = options.fetch ?? ((input, init) => globalThis.fetch(input, init));
  }

  private async request<T>(path: string, method: "GET" | "POST", options: RequestOptions = {}, body?: unknown, key?: string): Promise<T> {
    const timeout = positiveInteger(options.timeoutMs ?? this.timeoutMs, "timeoutMs");
    const controller = new AbortController();
    const onAbort = () => controller.abort(abortError());
    if (options.signal?.aborted) onAbort();
    else options.signal?.addEventListener("abort", onAbort, { once: true });
    // sdlc-keep-reason: request timeout and polling backoff timers for HTTP client
    const timer = setTimeout(() => controller.abort(new TaskTimeoutError("Application API request timed out")), timeout);
    try {
      const token = await withAbort(Promise.resolve().then(() => {
        controller.signal.throwIfAborted();
        return this.getToken();
      }), controller.signal);
      let bearer: string;
      try {
        bearer = validateBearerToken(token);
      } catch {
        throw new WasmAgentHQError("Application API bearer token is invalid");
      }
      const headers = new Headers({ authorization: `Bearer ${bearer}` });
      if (body !== undefined) headers.set("content-type", "application/json");
      if (key !== undefined) headers.set("idempotency-key", key);
      const init: RequestInit = { method, headers, redirect: "manual", signal: controller.signal };
      if (body !== undefined) init.body = JSON.stringify(body);
      const response = await withAbort(Promise.resolve().then(() => {
        controller.signal.throwIfAborted();
        return this.fetch(`${this.baseUrl}${path}`, init);
      }), controller.signal);
      if (response.type === "opaqueredirect" || (response.status >= 300 && response.status < 400)) {
        if (response.body) void response.body.cancel().catch(() => {});
        throw new RedirectRefusedError("Application API redirect refused", response.status);
      }
      if (!response.ok) {
        if (response.status === 409) {
          const code = await readConflictCode(response, controller.signal);
          throw errorForStatus(response.status, code);
        }
        if (response.body) void response.body.cancel().catch(() => {});
        throw errorForStatus(response.status);
      }
      const text = await readBody(response, this.maxResponseBytes, controller.signal);
      try { return JSON.parse(text) as T; }
      catch { throw new WasmAgentHQError("Application API returned invalid JSON", response.status); }
    } catch (error) {
      if (controller.signal.aborted) throw controller.signal.reason;
      if (error instanceof WasmAgentHQError) throw error;
      // Fetch and token provider errors may contain credentials; do not expose them.
      throw new WasmAgentHQError("Application API request failed");
    } finally {
      clearTimeout(timer);
      options.signal?.removeEventListener("abort", onAbort);
    }
  }

  async listAgents(options?: RequestOptions): Promise<AgentInfo[]> {
    const response = await this.request<{ agents: AgentInfo[] }>("/v1/agents", "GET", options);
    return response.agents;
  }

  createTask(request: CreateTaskRequest, options: CreateTaskOptions = {}): Promise<TaskRecord> {
    if (request.idempotencyKey !== undefined && options.idempotencyKey !== undefined && request.idempotencyKey !== options.idempotencyKey) {
      throw new TypeError("Conflicting idempotency keys");
    }
    if (request.idempotencyKey !== undefined) validateIdempotencyKey(request.idempotencyKey);
    if (options.idempotencyKey !== undefined) validateIdempotencyKey(options.idempotencyKey);
    const key = options.idempotencyKey ?? request.idempotencyKey ?? globalThis.crypto.randomUUID();
    return this.request("/v1/tasks", "POST", options, request, key);
  }

  getTask(taskId: string, options?: RequestOptions): Promise<TaskRecord> {
    return this.request(taskPath(taskId), "GET", options);
  }

  getTaskResult(taskId: string, options?: RequestOptions): Promise<TaskResult> {
    return this.request(`${taskPath(taskId)}/result`, "GET", options);
  }

  transitionTask(taskId: string, request: TransitionTaskRequest, options?: RequestOptions): Promise<TaskRecord> {
    if (!Number.isSafeInteger(request.expectedAttempt) || request.expectedAttempt < 1) {
      throw new TypeError("Invalid expected attempt");
    }
    if (!Number.isSafeInteger(request.expectedCheckpointVersion) || request.expectedCheckpointVersion < 0) {
      throw new TypeError("Invalid expected checkpoint version");
    }
    const key = validateIdempotencyKey(request.idempotencyKey ?? globalThis.crypto.randomUUID());
    return this.request(`${taskPath(taskId)}/transition`, "POST", options, { ...request, idempotencyKey: key });
  }

  requestApproval(taskId: string, request: RequestApprovalOptions, options?: RequestOptions): Promise<TaskRecord> {
    return this.transitionTask(taskId, {
      action: "request_approval",
      idempotencyKey: request.idempotencyKey ?? globalThis.crypto.randomUUID(),
      expectedCheckpointVersion: request.expectedCheckpointVersion,
      expectedAttempt: request.expectedAttempt,
      approvalPrompt: request.approvalPrompt,
      ...(request.checkpoint !== undefined ? { checkpoint: request.checkpoint } : {}),
    }, options);
  }

  approveTask(taskId: string, request: ApprovalDecisionOptions, options?: RequestOptions): Promise<TaskRecord> {
    return this.transitionTask(taskId, {
      action: "approve",
      idempotencyKey: request.idempotencyKey ?? globalThis.crypto.randomUUID(),
      expectedCheckpointVersion: request.expectedCheckpointVersion,
      expectedAttempt: request.expectedAttempt,
      approvedBy: request.approvedBy,
      ...(request.checkpoint !== undefined ? { checkpoint: request.checkpoint } : {}),
    }, options);
  }

  rejectTask(taskId: string, request: ApprovalDecisionOptions, options?: RequestOptions): Promise<TaskRecord> {
    return this.transitionTask(taskId, {
      action: "reject",
      idempotencyKey: request.idempotencyKey ?? globalThis.crypto.randomUUID(),
      expectedCheckpointVersion: request.expectedCheckpointVersion,
      expectedAttempt: request.expectedAttempt,
      approvedBy: request.approvedBy,
      ...(request.checkpoint !== undefined ? { checkpoint: request.checkpoint } : {}),
    }, options);
  }

  cancelTask(taskId: string, options?: RequestOptions): Promise<TaskRecord> {
    return this.request(`${taskPath(taskId)}/cancel`, "POST", options);
  }

  async waitForTask(taskId: string, options: WaitForTaskOptions = {}): Promise<TaskRecord> {
    const timeout = positiveInteger(options.timeoutMs ?? this.timeoutMs, "timeoutMs");
    const interval = positiveInteger(options.pollIntervalMs ?? 1000, "pollIntervalMs", 60_000);
    const deadline = Date.now() + timeout;
    const controller = new AbortController();
    const onAbort = () => controller.abort(abortError());
    if (options.signal?.aborted) onAbort();
    else options.signal?.addEventListener("abort", onAbort, { once: true });
    // sdlc-keep-reason: request timeout and polling backoff timers for HTTP client
    const timer = setTimeout(() => controller.abort(new TaskTimeoutError("Task polling timed out")), timeout);
    try {
      while (true) {
        const remaining = deadline - Date.now();
        if (remaining <= 0) throw new TaskTimeoutError("Task polling timed out");
        const task = await this.getTask(taskId, { signal: controller.signal, timeoutMs: Math.min(this.timeoutMs, remaining) });
        if (["Completed", "Failed", "Cancelled"].includes(task.phase)) return task;
        let pause: ReturnType<typeof setTimeout> | undefined;
        try {
          await withAbort(new Promise<void>(resolve => {
            // sdlc-keep-reason: request timeout and polling backoff timers for HTTP client
            pause = setTimeout(resolve, Math.min(interval, Math.max(0, deadline - Date.now())));
          }), controller.signal);
        } finally {
          clearTimeout(pause);
        }
      }
    } catch (error) {
      if (controller.signal.aborted) throw controller.signal.reason;
      throw error;
    } finally {
      clearTimeout(timer);
      options.signal?.removeEventListener("abort", onAbort);
    }
  }
}
