import test from "node:test";
import assert from "node:assert/strict";
import { createServer } from "node:http";
import { mkdtemp, rm, writeFile } from "node:fs/promises";
import { join } from "node:path";
import {
  WasmAgentHQClient, WasmAgentHQAdapter, WasmAgentHQError, UnauthorizedError, ForbiddenAgentError,
  NotFoundError, ConflictError, PayloadTooLargeError, QuotaExceededError,
  TaskTimeoutError, RedirectRefusedError, ResponseTooLargeError, createServiceAccountTokenProvider,
  validateBearerToken,
} from "../dist/index.js";

const json = (value, status = 200, headers = {}) =>
  new Response(JSON.stringify(value), { status, headers });
const client = (fetch, options = {}) =>
  new WasmAgentHQClient({ baseUrl: "https://api.example.test/", token: "secret", fetch, ...options });

test("methods use the API paths, shapes, credentials and idempotency keys", async () => {
  const calls = [];
  const api = client(async (url, init) => {
    calls.push({ url, init });
    return json(url.endsWith("/agents") ? { agents: [{ name: "researcher" }] } :
      url.endsWith("/result") ? { result: 42, phase: "Completed" } : { taskId: "id", phase: "Completed" });
  });
  assert.equal((await api.listAgents())[0].name, "researcher");
  await api.createTask({ agent: "researcher", input: {} });
  await api.createTask({ agent: "researcher", input: {}, idempotencyKey: "body-key" });
  await api.createTask({ agent: "researcher", input: {} }, { idempotencyKey: "option-key" });
  await api.getTask("id");
  await api.getTaskResult("id");
  await api.transitionTask("id", { action: "complete", idempotencyKey: "transition", expectedAttempt: 1, expectedCheckpointVersion: 0, result: 42 });
  await api.cancelTask("id");
  assert.equal((await api.waitForTask("id")).phase, "Completed");
  assert.deepEqual(calls.map(c => new URL(c.url).pathname), [
    "/v1/agents", "/v1/tasks", "/v1/tasks", "/v1/tasks", "/v1/tasks/id",
    "/v1/tasks/id/result", "/v1/tasks/id/transition", "/v1/tasks/id/cancel", "/v1/tasks/id",
  ]);
  assert.match(calls[1].init.headers.get("idempotency-key"), /^[0-9a-f]{8}-[0-9a-f-]{27}$/);
  assert.equal(calls[2].init.headers.get("idempotency-key"), "body-key");
  assert.equal(calls[3].init.headers.get("idempotency-key"), "option-key");
  assert.equal(calls[0].init.headers.get("authorization"), "Bearer secret");
  assert.equal(calls[6].init.method, "POST");
  const transitionBody = JSON.parse(calls[6].init.body);
  assert.equal(transitionBody.action, "complete");
  assert.equal(transitionBody.idempotencyKey, "transition");
  assert.equal(transitionBody.expectedAttempt, 1);
  assert.equal(transitionBody.expectedCheckpointVersion, 0);
  assert.throws(() => api.createTask({ agent: "a", input: {}, idempotencyKey: "one" }, { idempotencyKey: "two" }), TypeError);
  assert.throws(() => api.createTask({ agent: "a", input: {}, idempotencyKey: "bad\nkey" }), TypeError);
  assert.throws(() => api.transitionTask("id", {
    action: "complete", idempotencyKey: "transition", expectedAttempt: 0, expectedCheckpointVersion: 0, result: 42,
  }), TypeError);
});

test("async token provider is called per request without exposing errors", async () => {
  let count = 0;
  const tokens = [];
  const api = new WasmAgentHQClient({
    baseUrl: "https://api.example.test", getToken: async () => `token-${++count}`,
    fetch: async (_url, init) => { tokens.push(init.headers.get("authorization")); return json({ agents: [] }); },
  });
  await api.listAgents();
  await api.listAgents();
  assert.deepEqual(tokens, ["Bearer token-1", "Bearer token-2"]);
  const broken = new WasmAgentHQClient({ baseUrl: "https://api.example.test", getToken: async () => { throw Error("secret-token"); } });
  await assert.rejects(broken.listAgents(), error => error instanceof WasmAgentHQError && !error.stack.includes("secret-token"));
  const failedFetch = client(async () => { throw Error("secret-token"); });
  await assert.rejects(failedFetch.listAgents(), error => !error.stack.includes("secret-token"));
});

test("service-account projected token file rotates across consecutive requests", async () => {
  const directory = await mkdtemp(join(process.cwd(), "test", "token-rotation-"));
  const tokenFile = join(directory, "token");
  try {
    await writeFile(tokenFile, "service-token-one");
    const getToken = createServiceAccountTokenProvider(tokenFile);
    const tokens = [];
    const api = new WasmAgentHQClient({
      baseUrl: "https://api.example.test",
      getToken,
      fetch: async (_url, init) => {
        tokens.push(init.headers.get("authorization"));
        return json({ agents: [] });
      },
    });
    await api.listAgents();
    await writeFile(tokenFile, "service-token-two\n");
    await api.listAgents();
    assert.deepEqual(tokens, ["Bearer service-token-one", "Bearer service-token-two"]);
  } finally {
    await rm(directory, { recursive: true, force: true });
  }
});

test("invalid static and provider bearer tokens fail closed", async () => {
  for (const token of ["", " ", "valid token", "valid\r\ntoken", "valid\u0000token", "valid\n"]) {
    assert.throws(() => new WasmAgentHQClient({ baseUrl: "https://api.example.test", token }), TypeError);
  }
  for (const token of ["", " ", "valid token", "valid\r\ntoken", "valid\u0000token", "valid\n"]) {
    let fetched = false;
    const api = new WasmAgentHQClient({
      baseUrl: "https://api.example.test",
      getToken: async () => token,
      fetch: async () => { fetched = true; return json({ agents: [] }); },
    });
    await assert.rejects(api.listAgents(), WasmAgentHQError);
    assert.equal(fetched, false);
  }

  const directory = await mkdtemp(join(process.cwd(), "test", "invalid-token-"));
  const tokenFile = join(directory, "token");
  try {
    await writeFile(tokenFile, "valid token");
    await assert.rejects(createServiceAccountTokenProvider(tokenFile)(), WasmAgentHQError);
    await writeFile(tokenFile, "");
    await assert.rejects(createServiceAccountTokenProvider(tokenFile)(), WasmAgentHQError);
  } finally {
    await rm(directory, { recursive: true, force: true });
  }
});

test("bearer validation is runtime-neutral and Node provider has a separate entry point", async () => {
  assert.equal(validateBearerToken("valid-token"), "valid-token");
  for (const token of ["", " ", "valid token", "valid\r\ntoken", "valid\u0000token", "valid\n"]) {
    assert.throws(() => validateBearerToken(token), TypeError);
  }

  const nodeEntry = await import("../dist/node.js");
  assert.equal(typeof nodeEntry.createServiceAccountTokenProvider, "function");
  const directory = await mkdtemp(join(process.cwd(), "test", "node-entry-"));
  const tokenFile = join(directory, "token");
  try {
    await writeFile(tokenFile, "node-entry-token\n");
    assert.equal(await nodeEntry.createServiceAccountTokenProvider(tokenFile)(), "node-entry-token");
  } finally {
    await rm(directory, { recursive: true, force: true });
  }
});

test("default fetch uses the global receiver", async () => {
  const originalFetch = globalThis.fetch;
  let receiver;
  try {
    globalThis.fetch = async function () {
      receiver = this;
      if (this !== globalThis) throw new TypeError("Illegal invocation");
      return json({ agents: [] });
    };
    const api = new WasmAgentHQClient({ baseUrl: "https://api.example.test", token: "secret" });
    assert.deepEqual(await api.listAgents(), []);
    assert.equal(receiver, globalThis);
    assert.notEqual(receiver, api);
  } finally {
    globalThis.fetch = originalFetch;
  }
});

test("redirect refusal", async () => {
  let cancelled = false;
  const api = client(async (_url, init) => {
    assert.equal(init.redirect, "manual");
    return new Response(new ReadableStream({ cancel() { cancelled = true; } }),
      { status: 302, headers: { location: "https://attacker.example" } });
  });
  await assert.rejects(api.listAgents(), RedirectRefusedError);
  assert.equal(cancelled, true);
  const opaque = client(async () => {
    const response = new Response(null);
    Object.defineProperty(response, "type", { value: "opaqueredirect" });
    return response;
  });
  await assert.rejects(opaque.listAgents(), RedirectRefusedError);
});

test("native fetch never forwards credentials across redirects", async () => {
  let targetHits = 0;
  const target = createServer((_req, res) => { targetHits++; res.end("{}"); });
  await new Promise(resolve => target.listen(0, "127.0.0.1", resolve));
  const redirect = createServer((_req, res) => {
    res.writeHead(302, { location: `http://127.0.0.1:${target.address().port}/` });
    res.end();
  });
  await new Promise(resolve => redirect.listen(0, "127.0.0.1", resolve));
  try {
    const api = new WasmAgentHQClient({ baseUrl: `http://127.0.0.1:${redirect.address().port}`, token: "secret" });
    await assert.rejects(api.listAgents(), RedirectRefusedError);
    assert.equal(targetHits, 0);
  } finally {
    await Promise.all([new Promise(resolve => redirect.close(resolve)), new Promise(resolve => target.close(resolve))]);
  }
});

test("response size bound header", async () => {
  const declared = client(async () => json({}, 200, { "content-length": "11" }), { maxResponseBytes: 10 });
  await assert.rejects(declared.listAgents(), ResponseTooLargeError);
});

test("response size bound stream", async () => {
  const streamed = client(async () => new Response(new ReadableStream({
    start(controller) { controller.enqueue(new Uint8Array(6)); controller.enqueue(new Uint8Array(5)); controller.close(); },
  })), { maxResponseBytes: 10 });
  await assert.rejects(streamed.listAgents(), ResponseTooLargeError);
  const exact = client(async () => new Response('{"agents":[]}'), { maxResponseBytes: 13 });
  assert.deepEqual(await exact.listAgents(), []);
});

test("typed status mapping", async () => {
  for (const [status, error] of [[401, UnauthorizedError], [403, ForbiddenAgentError], [404, NotFoundError],
    [409, ConflictError], [413, PayloadTooLargeError], [429, QuotaExceededError], [500, WasmAgentHQError]]) {
    const api = client(async () => json({ error: "secret-token" }, status));
    await assert.rejects(api.listAgents(), e => e instanceof error && e.status === status && !e.stack.includes("secret-token"));
  }
});

test("409 responses expose bounded API error codes without reading stalled or oversized bodies", async () => {
  const coded = client(async () => json({ error: "stale_attempt" }, 409));
  await assert.rejects(coded.listAgents(), error =>
    error instanceof ConflictError && error.status === 409 && error.code === "stale_attempt");

  let stalledTailCancelled = false;
  const stalledTail = client(async () => new Response(new ReadableStream({
    start(controller) { controller.enqueue(new TextEncoder().encode('{"error":"checkpoint_version_conflict"}')); },
    cancel() { stalledTailCancelled = true; },
  }), { status: 409 }), { timeoutMs: 100 });
  await assert.rejects(stalledTail.listAgents(), error =>
    error instanceof ConflictError && error.status === 409 &&
    error.code === "checkpoint_version_conflict");
  assert.equal(stalledTailCancelled, true);

  let cancelled = false;
  const oversized = client(async () => new Response(new ReadableStream({
    pull() { return new Promise(() => {}); },
    cancel() { cancelled = true; return Promise.reject(new Error("cancel failed")); },
  }), { status: 409, headers: { "content-length": "100000" } }), { maxResponseBytes: 10, timeoutMs: 100 });
  await assert.rejects(oversized.listAgents(), error =>
    error instanceof ConflictError && error.status === 409 && error.code === undefined);
  assert.equal(cancelled, true);

  let stalledCancelled = false;
  const stalled = client(async () => new Response(new ReadableStream({
    pull() { return new Promise(() => {}); },
    cancel() { stalledCancelled = true; },
  }), { status: 409 }), { timeoutMs: 20 });
  await assert.rejects(stalled.listAgents(), TaskTimeoutError);
  assert.equal(stalledCancelled, true);
});

test("error status is reported without reading large or stalled bodies", async () => {
  for (const [status, error] of [[401, UnauthorizedError], [413, PayloadTooLargeError], [429, QuotaExceededError]]) {
    for (const headers of [{ "content-length": "1000" }, {}]) {
      let cancelled = false;
      const api = client(async () => new Response(new ReadableStream({
        pull() { return new Promise(() => {}); },
        cancel() { cancelled = true; return Promise.reject(new Error("cancel failed")); },
      }), { status, headers }), { maxResponseBytes: 10, timeoutMs: 100 });
      await assert.rejects(api.listAgents(), e => e instanceof error && e.status === status);
      assert.equal(cancelled, true);
    }
  }
});

test("request timeout and caller abort bound token, fetch, and body", async () => {
  const never = () => new Promise(() => {});
  const delayedToken = new WasmAgentHQClient({ baseUrl: "https://api.example.test", getToken: never, timeoutMs: 20 });
  await assert.rejects(delayedToken.listAgents(), TaskTimeoutError);
  await assert.rejects(client(never, { timeoutMs: 20 }).listAgents(), TaskTimeoutError);
  const stalled = client(async () => new Response(new ReadableStream({ pull: never })), { timeoutMs: 20 });
  await assert.rejects(stalled.listAgents(), TaskTimeoutError);
  const controller = new AbortController();
  const pending = client(never).listAgents({ signal: controller.signal });
  controller.abort("secret-reason");
  await assert.rejects(pending, error => error.name === "AbortError" && !error.message.includes("secret-reason"));
  await assert.rejects(client(never).listAgents({ signal: controller.signal }), { name: "AbortError" });
  let called = false;
  const alreadyAborted = new WasmAgentHQClient({
    baseUrl: "https://api.example.test",
    getToken: async () => { called = true; return "secret"; },
  });
  await assert.rejects(alreadyAborted.listAgents({ signal: controller.signal }), { name: "AbortError" });
  assert.equal(called, false);
});

test("polling waits for terminal state, respects deadline and caller abort", async () => {
  let calls = 0;
  const api = client(async () => json({ phase: ++calls === 2 ? "Completed" : "Running" }));
  assert.equal((await api.waitForTask("id", { pollIntervalMs: 1, timeoutMs: 1000 })).phase, "Completed");
  const running = client(async () => json({ phase: "Running" }));
  await assert.rejects(running.waitForTask("id", { pollIntervalMs: 5, timeoutMs: 25 }), TaskTimeoutError);
  const controller = new AbortController();
  const pending = running.waitForTask("id", { pollIntervalMs: 500, signal: controller.signal });
  setTimeout(() => controller.abort(), 5);
  await assert.rejects(pending, { name: "AbortError" });
  await assert.rejects(running.waitForTask("id", { pollIntervalMs: 60_001 }), RangeError);
});

test("base URL validation rejects credentials, queries, fragments, and non-HTTP schemes", () => {
  for (const baseUrl of ["https://user:password@example.test", "ftp://example.test", "bad",
    "https://example.test/?q=1", "https://api.example.test?", "https://api.example.test#"]) {
    assert.throws(() => new WasmAgentHQClient({ baseUrl, token: "secret" }), TypeError);
  }
  assert.throws(() => client(async () => json({}), { timeoutMs: 0 }), RangeError);
});

test("task paths reject non-string and dot-segment IDs", () => {
  const api = client(async () => json({}));
  for (const id of ["", ".", "..", { toString: () => ".." }]) {
    assert.throws(() => api.getTask(id), TypeError);
  }
});

test("durable approval helpers send request_approval, approve, and reject transitions", async () => {
  const bodies = [];
  const api = client(async (_url, init) => {
    const parsed = JSON.parse(init.body);
    bodies.push(parsed);
    return json({
      taskId: "t-1",
      phase: parsed.action === "request_approval" ? "WaitingApproval" : parsed.action === "approve" ? "Queued" : "Cancelled",
      approvalPrompt: parsed.approvalPrompt ?? "Confirm document",
      approvalDecision: parsed.action === "approve" ? "approved" : parsed.action === "reject" ? "rejected" : null,
      approvedBy: parsed.approvedBy ?? null,
    });
  });

  const held = await api.requestApproval("t-1", {
    idempotencyKey: "hold-1",
    expectedAttempt: 1,
    expectedCheckpointVersion: 0,
    approvalPrompt: "Confirm document",
    checkpoint: { step: "draft-ready" },
  });
  assert.equal(held.phase, "WaitingApproval");

  const approved = await api.approveTask("t-1", {
    idempotencyKey: "approve-1",
    expectedAttempt: 1,
    expectedCheckpointVersion: 1,
    approvedBy: "reviewer",
  });
  assert.equal(approved.phase, "Queued");
  assert.equal(approved.approvalDecision, "approved");

  const rejected = await api.rejectTask("t-1", {
    expectedAttempt: 1,
    expectedCheckpointVersion: 1,
    approvedBy: "reviewer",
  });
  assert.equal(rejected.phase, "Cancelled");
  assert.equal(rejected.approvalDecision, "rejected");

  assert.deepEqual(bodies.map(b => b.action), ["request_approval", "approve", "reject"]);
  assert.equal(bodies[0].approvalPrompt, "Confirm document");
  assert.equal(bodies[1].approvedBy, "reviewer");
  assert.equal(bodies[0].expectedAttempt, 1);
  assert.equal(bodies[0].expectedCheckpointVersion, 0);
  assert.equal(bodies[1].expectedAttempt, 1);
  assert.equal(bodies[1].expectedCheckpointVersion, 1);
  assert.equal(bodies[2].expectedAttempt, 1);
  assert.equal(bodies[2].expectedCheckpointVersion, 1);
  assert.match(bodies[2].idempotencyKey, /^[0-9a-f]{8}-[0-9a-f-]{27}$/);
});

test("WasmAgentHQAdapter implements RuntimeBackendAdapter seam cleanly", async () => {
  const api = client(async (url, init) => {
    if (url.endsWith("/agents")) return json({ agents: [{ name: "researcher" }] });
    if (url.endsWith("/result")) return json({ taskId: "t-2", phase: "Completed", result: { ok: true } });
    const body = init?.body ? JSON.parse(init.body) : {};
    return json({ taskId: "t-2", phase: body.action === "request_approval" ? "WaitingApproval" : "Completed" });
  });
  const adapter = new WasmAgentHQAdapter(api);
  assert.equal(adapter.backendName, "wasmhq");
  assert.equal((await adapter.listAgents())[0].name, "researcher");
  const created = await adapter.createTask({ agent: "researcher", input: { step: 1 } });
  assert.equal(created.taskId, "t-2");
  const held = await adapter.requestApproval("t-2", {
    expectedAttempt: 1, expectedCheckpointVersion: 0, approvalPrompt: "Approve?",
  });
  assert.equal(held.phase, "WaitingApproval");
  assert.equal((await adapter.getTaskResult("t-2")).phase, "Completed");
});
