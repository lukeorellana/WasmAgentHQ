export { WasmAgentHQClient } from "./client.js";
export { WasmAgentHQAdapter } from "./adapter.js";
export { validateBearerToken } from "./token.js";
import { WasmAgentHQError } from "./errors.js";
import type { TokenProvider } from "./types.js";

export function createServiceAccountTokenProvider(tokenFilePath: string): TokenProvider {
  if (typeof tokenFilePath !== "string" || tokenFilePath.length === 0) {
    throw new TypeError("A service-account token file path is required");
  }
  return async () => {
    try {
      const node = await import("./node.js");
      return await node.createServiceAccountTokenProvider(tokenFilePath)();
    } catch (error) {
      if (error instanceof WasmAgentHQError) throw error;
      throw new WasmAgentHQError("Service-account token file could not be read");
    }
  };
}
export type { RuntimeBackendAdapter } from "./adapter.js";
export {
  WasmAgentHQError, UnauthorizedError, ForbiddenAgentError, NotFoundError,
  ConflictError, PayloadTooLargeError, QuotaExceededError, TaskTimeoutError,
  RedirectRefusedError, ResponseTooLargeError,
} from "./errors.js";
export type {
  AgentInfo, ApprovalDecisionOptions, ClientOptions, CreateTaskOptions, CreateTaskRequest, JsonValue,
  RequestApprovalOptions, RequestOptions, TaskPhase, TaskRecord, TaskResult, TokenProvider,
  TransitionAction, TransitionTaskRequest, WaitForTaskOptions,
} from "./types.js";
