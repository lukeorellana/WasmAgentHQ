import test from "node:test";
import assert from "node:assert/strict";
import { research } from "../dist/index.js";

test("submits, waits and returns cited result", async () => {
  const calls = [];
  const client = {
    async createTask(request, options) {
      calls.push(["create", request, options]);
      return { taskId: "task-1" };
    },
    async waitForTask(id) { calls.push(["wait", id]); return { phase: "Completed" }; },
    async getTaskResult(id) {
      calls.push(["result", id]);
      return { phase: "Completed", result: { answer: "A", citations: [{ title: "T", url: "https://example.test", snippet: "S" }] } };
    },
  };
  const result = await research(client, "Why Wasm?", "stable-key");
  assert.equal(result.answer, "A");
  assert.equal(result.citations[0].title, "T");
  assert.equal(calls[0][1].agent, "coordinator");
  assert.deepEqual(calls[0][1].input, { workflow: "research-v1", question: "Why Wasm?" });
  assert.equal(calls[0][2].idempotencyKey, "stable-key");
  assert.deepEqual(calls.map(call => call[0]), ["create", "wait", "result"]);
});

test("fails on unsuccessful tasks and invalid results", async () => {
  const client = {
    async createTask() { return { taskId: "task-1" }; },
    async waitForTask() { return { phase: "Failed" }; },
    async getTaskResult() { throw new Error("must not fetch result"); },
  };
  await assert.rejects(research(client, "question", "key"), /Failed/);
  client.waitForTask = async () => ({ phase: "Completed" });
  client.getTaskResult = async () => ({ phase: "Completed", result: { answer: "A", citations: [null] } });
  await assert.rejects(research(client, "question", "key"), /invalid citation/);
  await assert.rejects(research(client, " ", "key"), /question/);
});
