export type JsonValue = null | boolean | number | string | JsonValue[] | { [key: string]: JsonValue };

export interface AgentInfo {
  name: string;
  ready: boolean;
  runtimeRevision: string | null;
  imageDigest: string;
  capabilities: string[];
  limits: {
    maxDurationSeconds: number;
    maxChildTasks: number;
    maxModelTokens: number;
  };
}

export interface CreateTaskRequest {
  agent: string;
  objective?: string | null;
  input: JsonValue;
  idempotencyKey?: string;
}

export type TaskPhase = "Queued" | "Running" | "Waiting" | "WaitingApproval" | "Completed" | "Failed" | "Cancelled";

export interface TaskRecord {
  taskId: string;
  appId: string;
  agent: string;
  phase: TaskPhase;
  attempt: number;
  checkpointVersion: number;
  checkpoint: JsonValue;
  cancellationRequested: boolean;
  approvalPrompt?: string | null;
  approvalDecision?: "approved" | "rejected" | null;
  approvedBy?: string | null;
  decidedAt?: string | null;
  createdAt: string;
  updatedAt: string;
  error: string | null;
}

export interface TaskResult {
  taskId: string;
  phase: "Completed" | "Failed" | "Cancelled";
  result: JsonValue;
  error?: string;
}

export type TransitionAction =
  | "checkpoint"
  | "wait"
  | "resume"
  | "complete"
  | "request_approval"
  | "approve"
  | "reject";
interface TransitionBase {
  idempotencyKey: string;
  expectedCheckpointVersion: number;
  expectedAttempt: number;
}
export type TransitionTaskRequest = TransitionBase & (
  | { action: "checkpoint"; checkpoint: JsonValue; result?: never; approvalPrompt?: never; approvedBy?: never }
  | { action: "wait" | "resume"; checkpoint?: JsonValue; result?: never; approvalPrompt?: never; approvedBy?: never }
  | { action: "complete"; result: JsonValue; checkpoint?: never; approvalPrompt?: never; approvedBy?: never }
  | { action: "request_approval"; approvalPrompt: string; checkpoint?: JsonValue; result?: never; approvedBy?: never }
  | { action: "approve" | "reject"; approvedBy: string; checkpoint?: JsonValue; result?: never; approvalPrompt?: never }
);

export interface RequestApprovalOptions {
  idempotencyKey?: string;
  expectedCheckpointVersion: number;
  expectedAttempt: number;
  approvalPrompt: string;
  checkpoint?: JsonValue;
}

export interface ApprovalDecisionOptions {
  idempotencyKey?: string;
  expectedCheckpointVersion: number;
  expectedAttempt: number;
  approvedBy: string;
  checkpoint?: JsonValue;
}

export interface RequestOptions {
  signal?: AbortSignal;
  timeoutMs?: number;
}
export interface CreateTaskOptions extends RequestOptions {
  idempotencyKey?: string;
}
export interface WaitForTaskOptions extends RequestOptions {
  pollIntervalMs?: number;
}
export type TokenProvider = () => Promise<string>;
export type ClientOptions = {
  baseUrl: string;
  timeoutMs?: number;
  maxResponseBytes?: number;
  fetch?: typeof globalThis.fetch;
} & ({ token: string; getToken?: never } | { token?: never; getToken: TokenProvider });
