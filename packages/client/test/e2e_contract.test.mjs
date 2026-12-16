import test from "node:test";
import assert from "node:assert/strict";
import {
  WasmAgentHQClient, WasmAgentHQAdapter, ConflictError, ForbiddenAgentError, UnauthorizedError,
} from "../dist/index.js";

const baseUrl = process.env.SDK_TEST_URL;
const oidcToken = process.env.SDK_TEST_OIDC_TOKEN;
if (!baseUrl || !oidcToken) throw new Error("SDK test listener and OIDC token are required");
const bearer = new WasmAgentHQClient({ baseUrl, token: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" });

test("compiled SDK contract against live application API and PostgreSQL", async () => {
  const agents = await bearer.listAgents();
  assert.deepEqual(agents.map(agent => agent.name), ["researcher"]);
  const request = { agent: "researcher", objective: "contract", input: { value: 1 } };
  const first = await bearer.createTask(request, { idempotencyKey: "contract" });
  const replay = await bearer.createTask(request, { idempotencyKey: "contract" });
  assert.equal(first.taskId, replay.taskId);
  await assert.rejects(bearer.createTask({ ...request, input: { value: 2 } }, { idempotencyKey: "contract" }), ConflictError);
  await assert.rejects(bearer.getTaskResult(first.taskId), ConflictError);

  // The fixture claims through the real journal, as a worker would.
  const claimResponse = await fetch(`${baseUrl}/__contract/claim`, { method: "POST" });
  assert.equal(claimResponse.status, 200);
  assert.equal((await claimResponse.json()).taskId, first.taskId);
  let task = await bearer.getTask(first.taskId);
  assert.equal(task.phase, "Running");
  assert.equal(task.attempt, 1);
  task = await bearer.transitionTask(first.taskId, {
    action: "checkpoint", idempotencyKey: "checkpoint", expectedCheckpointVersion: 0,
    expectedAttempt: 1, checkpoint: { step: 1 },
  });
  assert.equal(task.checkpointVersion, 1);
  assert.deepEqual(task.checkpoint, { step: 1 });
  await assert.rejects(bearer.transitionTask(first.taskId, {
    action: "wait", idempotencyKey: "wrong-version", expectedCheckpointVersion: 0, expectedAttempt: 1,
  }), ConflictError);
  task = await bearer.transitionTask(first.taskId, {
    action: "wait", idempotencyKey: "wait", expectedCheckpointVersion: 1,
    expectedAttempt: 1, checkpoint: { step: 2 },
  });
  assert.equal(task.phase, "Waiting");
  assert.equal(task.checkpointVersion, 2);
  task = await bearer.transitionTask(first.taskId, {
    action: "resume", idempotencyKey: "resume", expectedCheckpointVersion: 2, expectedAttempt: 1,
  });
  assert.equal(task.attempt, 2);
  await assert.rejects(bearer.transitionTask(first.taskId, {
    action: "complete", idempotencyKey: "stale", expectedCheckpointVersion: 2,
    expectedAttempt: 1, result: null,
  }), ConflictError);
  const waiting = bearer.waitForTask(first.taskId, { pollIntervalMs: 10, timeoutMs: 5000 });
  task = await bearer.transitionTask(first.taskId, {
    action: "complete", idempotencyKey: "complete", expectedCheckpointVersion: 2,
    expectedAttempt: 2, result: { answer: 42 },
  });
  assert.equal(task.phase, "Completed");
  assert.equal((await waiting).phase, "Completed");
  assert.deepEqual((await bearer.getTaskResult(first.taskId)).result, { answer: 42 });
  const cancel = await bearer.createTask({ agent: "researcher", input: {} });
  assert.equal((await bearer.cancelTask(cancel.taskId)).phase, "Cancelled");
  assert.equal((await bearer.getTaskResult(cancel.taskId)).phase, "Cancelled");

  let tokenCalls = 0;
  const oidc = new WasmAgentHQClient({
    baseUrl, getToken: async () => { tokenCalls++; return oidcToken; },
  });
  assert.deepEqual((await oidc.listAgents()).map(agent => agent.name), ["researcher"]);
  assert.equal((await oidc.getTask(first.taskId)).taskId, first.taskId);
  assert.ok(tokenCalls >= 2);
  await assert.rejects(oidc.createTask({ agent: "coordinator", input: {} }), ForbiddenAgentError);
  await assert.rejects(new WasmAgentHQClient({ baseUrl, token: "invalid-invalid-invalid-invalid-invalid" }).listAgents(), UnauthorizedError);

  // Live RuntimeBackendAdapter + durable human approval hold/approve/reject + wasm-worker execution
  const adapter = new WasmAgentHQAdapter(bearer);
  assert.equal(adapter.backendName, "wasmhq");

  const approvalTask = await adapter.createTask(
    { agent: "researcher", objective: "live-approval-flow", input: { form: "document-review" } },
    { idempotencyKey: "live-approval-1" },
  );
  const claimApproval = await fetch(`${baseUrl}/__contract/claim`, { method: "POST" });
  assert.equal(claimApproval.status, 200);
  assert.equal((await claimApproval.json()).taskId, approvalTask.taskId);

  const held = await adapter.requestApproval(approvalTask.taskId, {
    idempotencyKey: "live-hold-1",
    expectedAttempt: 1,
    expectedCheckpointVersion: 0,
    approvalPrompt: "Confirm document before processing",
    checkpoint: { step: "awaiting-human" },
  });
  assert.equal(held.phase, "WaitingApproval");
  assert.equal(held.approvalPrompt, "Confirm document before processing");

  // Replaying approve with the same key is idempotent; stale attempt conflicts.
  const approved = await adapter.approveTask(approvalTask.taskId, {
    idempotencyKey: "live-approve-1",
    expectedAttempt: 1,
    expectedCheckpointVersion: 1,
    approvedBy: "reviewer",
  });
  assert.equal(approved.phase, "Queued");
  assert.equal(approved.attempt, 2);
  assert.equal(approved.approvalDecision, "approved");

  const approvedReplay = await adapter.approveTask(approvalTask.taskId, {
    idempotencyKey: "live-approve-1",
    expectedAttempt: 1,
    expectedCheckpointVersion: 1,
    approvedBy: "reviewer",
  });
  assert.equal(approvedReplay.attempt, 2);

  await assert.rejects(
    adapter.approveTask(approvalTask.taskId, {
      idempotencyKey: "live-approve-dup-2",
      expectedAttempt: 1,
      expectedCheckpointVersion: 1,
      approvedBy: "reviewer",
    }),
    ConflictError,
  );

  // If a real wasm-worker URL is wired into the harness, execute the resumed task on the live worker!
  const workerUrl = process.env.SDK_TEST_WASM_WORKER_URL;
  const workerCapToken = process.env.SDK_TEST_CAP_TOKEN;
  if (workerUrl && workerCapToken) {
    const claimResumed = await fetch(`${baseUrl}/__contract/claim`, { method: "POST" });
    assert.equal(claimResumed.status, 200);
    const workerResp = await fetch(`${workerUrl}/v1/invoke`, {
      method: "POST",
      headers: {
        "content-type": "application/json",
        authorization: `Bearer ${workerCapToken}`,
      },
      body: JSON.stringify({
        taskId: approvalTask.taskId,
        agentName: "researcher",
        attempt: 2,
        objective: "complete approved document review",
        checkpoint: { revision: 1, schemaVersion: "v1", state: { step: "awaiting-human" } },
      }),
    });
    assert.equal(workerResp.status, 200);
    const outcome = await workerResp.json();
    assert.equal(outcome.status, "complete");
    const completed = await adapter.transitionTask(approvalTask.taskId, {
      action: "complete",
      idempotencyKey: "live-complete-1",
      expectedAttempt: 2,
      expectedCheckpointVersion: 1,
      result: outcome.result,
    });
    assert.equal(completed.phase, "Completed");
  }

  // Reject flow cancels the held task durably.
  const rejectTask = await adapter.createTask(
    { agent: "researcher", objective: "live-reject-flow", input: { action: "cancel-me" } },
    { idempotencyKey: "live-reject-1" },
  );
  const claimReject = await fetch(`${baseUrl}/__contract/claim`, { method: "POST" });
  assert.equal(claimReject.status, 200);
  await adapter.requestApproval(rejectTask.taskId, {
    idempotencyKey: "live-rhold-1",
    expectedAttempt: 1,
    expectedCheckpointVersion: 0,
    approvalPrompt: "Confirm risky action",
  });
  const rejected = await adapter.rejectTask(rejectTask.taskId, {
    idempotencyKey: "live-rdec-1",
    expectedAttempt: 1,
    expectedCheckpointVersion: 0,
    approvedBy: "reviewer",
  });
  assert.equal(rejected.phase, "Cancelled");
  assert.equal(rejected.approvalDecision, "rejected");
});
