/**
 * Runtime-independent adapter boundary (`RuntimeBackendAdapter`) for CallAgent
 * and other consumers, plus the concrete `WasmAgentHQAdapter` backed by
 * `WasmAgentHQClient`.
 *
 * Additional competitor backends (Golem, wasmCloud, Rivet AgentOS) remain
 * intentionally deferred behind this seam until a concrete CallAgent need
 * justifies them.
 */
import type { WasmAgentHQClient } from "./client.js";
import type {
  AgentInfo,
  ApprovalDecisionOptions,
  CreateTaskOptions,
  CreateTaskRequest,
  RequestApprovalOptions,
  RequestOptions,
  TaskRecord,
  TaskResult,
  TransitionTaskRequest,
  WaitForTaskOptions,
} from "./types.js";

export interface RuntimeBackendAdapter {
  readonly backendName: string;
  listAgents(options?: RequestOptions): Promise<AgentInfo[]>;
  createTask(request: CreateTaskRequest, options?: CreateTaskOptions): Promise<TaskRecord>;
  getTask(taskId: string, options?: RequestOptions): Promise<TaskRecord>;
  getTaskResult(taskId: string, options?: RequestOptions): Promise<TaskResult>;
  transitionTask(taskId: string, request: TransitionTaskRequest, options?: RequestOptions): Promise<TaskRecord>;
  requestApproval(taskId: string, request: RequestApprovalOptions, options?: RequestOptions): Promise<TaskRecord>;
  approveTask(taskId: string, request: ApprovalDecisionOptions, options?: RequestOptions): Promise<TaskRecord>;
  rejectTask(taskId: string, request: ApprovalDecisionOptions, options?: RequestOptions): Promise<TaskRecord>;
  cancelTask(taskId: string, options?: RequestOptions): Promise<TaskRecord>;
  waitForTask(taskId: string, options?: WaitForTaskOptions): Promise<TaskRecord>;
}

export class WasmAgentHQAdapter implements RuntimeBackendAdapter {
  readonly backendName = "wasmhq";

  constructor(private readonly client: WasmAgentHQClient) {}

  listAgents(options?: RequestOptions): Promise<AgentInfo[]> {
    return this.client.listAgents(options);
  }

  createTask(request: CreateTaskRequest, options?: CreateTaskOptions): Promise<TaskRecord> {
    return this.client.createTask(request, options);
  }

  getTask(taskId: string, options?: RequestOptions): Promise<TaskRecord> {
    return this.client.getTask(taskId, options);
  }

  getTaskResult(taskId: string, options?: RequestOptions): Promise<TaskResult> {
    return this.client.getTaskResult(taskId, options);
  }

  transitionTask(taskId: string, request: TransitionTaskRequest, options?: RequestOptions): Promise<TaskRecord> {
    return this.client.transitionTask(taskId, request, options);
  }

  requestApproval(taskId: string, request: RequestApprovalOptions, options?: RequestOptions): Promise<TaskRecord> {
    return this.client.requestApproval(taskId, request, options);
  }

  approveTask(taskId: string, request: ApprovalDecisionOptions, options?: RequestOptions): Promise<TaskRecord> {
    return this.client.approveTask(taskId, request, options);
  }

  rejectTask(taskId: string, request: ApprovalDecisionOptions, options?: RequestOptions): Promise<TaskRecord> {
    return this.client.rejectTask(taskId, request, options);
  }

  cancelTask(taskId: string, options?: RequestOptions): Promise<TaskRecord> {
    return this.client.cancelTask(taskId, options);
  }

  waitForTask(taskId: string, options?: WaitForTaskOptions): Promise<TaskRecord> {
    return this.client.waitForTask(taskId, options);
  }
}
