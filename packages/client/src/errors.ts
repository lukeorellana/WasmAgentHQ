export class WasmAgentHQError extends Error {
  constructor(message: string, public readonly status?: number) {
    super(message);
    this.name = new.target.name;
  }
}

export class UnauthorizedError extends WasmAgentHQError {}
export class ForbiddenAgentError extends WasmAgentHQError {}
export class NotFoundError extends WasmAgentHQError {}
export class ConflictError extends WasmAgentHQError {
  constructor(message: string, status = 409, public readonly code?: string) {
    super(message, status);
  }
}
export class PayloadTooLargeError extends WasmAgentHQError {}
export class QuotaExceededError extends WasmAgentHQError {}
export class TaskTimeoutError extends WasmAgentHQError {}
export class RedirectRefusedError extends WasmAgentHQError {}
export class ResponseTooLargeError extends WasmAgentHQError {}

export function errorForStatus(status: number, code?: string): WasmAgentHQError {
  const message = `Application API request failed with status ${status}`;
  switch (status) {
    case 401: return new UnauthorizedError(message, status);
    case 403: return new ForbiddenAgentError(message, status);
    case 404: return new NotFoundError(message, status);
    case 409: return new ConflictError(message, status, code);
    case 413: return new PayloadTooLargeError(message, status);
    case 429: return new QuotaExceededError(message, status);
    default: return new WasmAgentHQError(message, status);
  }
}
