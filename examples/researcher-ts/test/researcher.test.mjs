import test from "node:test";
import assert from "node:assert/strict";
import { handle } from "../dist/index.js";

function request(question = "What is Wasm?", token = "Bearer task-secret") {
  return new Request("http://agent/v1/invoke", {
    method: "POST",
    headers: token ? { authorization: token } : {},
    body: JSON.stringify({ taskId: "task-1", agentName: "researcher", attempt: 1, objective: question,
      checkpoint: { revision: 0, schemaVersion: "v1", state: {} } }),
  });
}
function fixture(denied) {
  const calls = [];
  const fetcher = async (url, init) => {
    calls.push({ url, init });
    if (url.endsWith(denied ?? "no-denial")) return new Response("", { status: 403 });
    return Response.json(url.endsWith("web.search")
      ? { results: [{ title: "Wasm", url: "https://example.test", snippet: "lead" }] }
      : { result: { text: "Answer [1]" } });
  };
  return { calls, fetcher };
}

test("wire contract forwards only the task bearer token", async () => {
  const { calls, fetcher } = fixture();
  const result = await (await handle(request(), fetcher)).json();
  assert.equal(result.status, "complete");
  assert.equal(result.checkpoint.revision, 1);
  assert.deepEqual(result.result, { answer: "Answer [1]", citations: [{ title: "Wasm", url: "https://example.test", snippet: "lead" }] });
  assert.equal(calls.length, 2);
  assert.ok(calls[0].url.endsWith("/web.search"));
  assert.ok(calls[1].url.endsWith("/model.invoke"));
  for (const call of calls) {
    assert.equal(call.init.headers.authorization, "Bearer task-secret");
    assert.equal(call.init.redirect, "manual");
    assert.ok(!call.init.body.includes("task-secret"));
  }
  assert.ok(!JSON.stringify(result).includes("task-secret"));
});

test("missing question returns 400", async () => {
  const { calls, fetcher } = fixture();
  assert.equal((await handle(request(" "), fetcher)).status, 400);
  assert.equal(calls.length, 0);
});

test("missing token fails closed", async () => {
  const { calls, fetcher } = fixture();
  const result = await (await handle(request("question", ""), fetcher)).json();
  assert.equal(result.errorCode, "missing_capability_token");
  assert.equal(calls.length, 0);
});

test("denied capabilities fail closed", async () => {
  for (const capability of ["web.search", "model.invoke"]) {
    const { fetcher } = fixture(capability);
    const result = await (await handle(request(), fetcher)).json();
    assert.equal(result.errorCode, "capability_denied");
  }
});

test("redirects and oversized responses fail closed", async () => {
  for (const fetcher of [
    async () => new Response(null, { status: 302, headers: { location: "https://attacker.test" } }),
    async () => new Response("x".repeat(32_769)),
  ]) {
    const result = await (await handle(request(), fetcher)).json();
    assert.equal(result.status, "failed");
    assert.equal(result.errorCode, "capability_gateway_error");
  }
});

test("token echoes are removed before the model request and result", async () => {
  const fetcher = async (url, init) => {
    if (url.endsWith("web.search")) {
      return Response.json({ results: [{ title: "task-secret", url: "https://example.test", snippet: "lead" }] });
    }
    assert.ok(!init.body.includes("task-secret"));
    return Response.json({ result: { text: "task-secret" } });
  };
  const result = await (await handle(request(), fetcher)).json();
  assert.equal(result.status, "complete");
  assert.ok(!JSON.stringify(result).includes("task-secret"));
});
