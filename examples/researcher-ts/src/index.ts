const GATEWAY = "http://capability-gateway.wasmagenthq.svc.cluster.local:8080";
const REQUEST_LIMIT = 65_536;
const RESPONSE_LIMIT = 32_768;

type JsonObject = Record<string, unknown>;
interface Checkpoint { revision: number; schemaVersion: string; state: unknown }
interface Invocation {
  taskId: string;
  agentName: string;
  attempt: number;
  objective: string;
  checkpoint: Checkpoint;
}
interface Citation { title: string; url: string; snippet: string }

function object(value: unknown): value is JsonObject {
  return value !== null && typeof value === "object" && !Array.isArray(value);
}

function keysOnly(value: JsonObject, allowed: string[]): boolean {
  return Object.keys(value).every(key => allowed.includes(key));
}

async function readBounded(body: ReadableStream<Uint8Array> | null, limit: number): Promise<string> {
  if (!body) return "";
  const reader = body.getReader();
  const chunks: Uint8Array[] = [];
  let length = 0;
  try {
    while (true) {
      const { done, value } = await reader.read();
      if (done) break;
      length += value.byteLength;
      if (length > limit) throw new Error("body too large");
      chunks.push(value);
    }
  } finally {
    await reader.cancel();
  }
  const bytes = new Uint8Array(length);
  let offset = 0;
  for (const chunk of chunks) {
    bytes.set(chunk, offset);
    offset += chunk.byteLength;
  }
  return new TextDecoder("utf-8", { fatal: true }).decode(bytes);
}

function parseInvocation(value: unknown): Invocation | null {
  if (!object(value) || !keysOnly(value, ["taskId", "agentName", "attempt", "objective", "checkpoint", "childResult"]) ||
      typeof value.taskId !== "string" || !/^[a-zA-Z0-9][a-zA-Z0-9_.:-]{0,127}$/.test(value.taskId) ||
      value.agentName !== "researcher" || !Number.isSafeInteger(value.attempt) ||
      typeof value.objective !== "string" || !value.objective.trim() ||
      [...value.objective].length > 512 || /[\u0000-\u001f\u007f-\u009f]/u.test(value.objective) ||
      !object(value.checkpoint) || !keysOnly(value.checkpoint, ["revision", "schemaVersion", "state"]) ||
      !Number.isSafeInteger(value.checkpoint.revision) || (value.checkpoint.revision as number) < 0 ||
      (value.checkpoint.revision as number) >= Number.MAX_SAFE_INTEGER ||
      typeof value.checkpoint.schemaVersion !== "string" || !("state" in value.checkpoint) ||
      new TextEncoder().encode(JSON.stringify(value.checkpoint.state)).length > 16_384) return null;
  return {
    taskId: value.taskId,
    agentName: value.agentName,
    attempt: value.attempt as number,
    objective: value.objective,
    checkpoint: {
      revision: value.checkpoint.revision as number,
      schemaVersion: value.checkpoint.schemaVersion,
      state: value.checkpoint.state,
    },
  };
}

function jsonResponse(status: number, value: unknown): Response {
  return new Response(JSON.stringify(value), { status, headers: { "content-type": "application/json" } });
}

function checkpoint(invocation: Invocation, phase: string): Checkpoint {
  return { revision: invocation.checkpoint.revision + 1, schemaVersion: invocation.checkpoint.schemaVersion, state: { phase } };
}

class GatewayError extends Error {
  constructor(readonly status: number) { super("capability request failed"); }
}

async function post(fetcher: typeof fetch, base: string, token: string, capability: string, value: unknown): Promise<unknown> {
  const response = await fetcher(`${base}/v1/capabilities/${capability}`, {
    method: "POST",
    headers: { "content-type": "application/json", authorization: `Bearer ${token}` },
    body: JSON.stringify(value),
    redirect: "manual",
  });
  if (response.type === "opaqueredirect" || response.status >= 300 || !response.ok) {
    if (response.body) await response.body.cancel();
    throw new GatewayError(response.status);
  }
  const contentLength = response.headers.get("content-length");
  if (contentLength && /^\d+$/.test(contentLength) && Number(contentLength) > RESPONSE_LIMIT) {
    if (response.body) await response.body.cancel();
    throw new GatewayError(502);
  }
  return JSON.parse(await readBounded(response.body, RESPONSE_LIMIT)) as unknown;
}

function redact(value: string, token: string): string {
  return value.split(token).join("[REDACTED]");
}

export async function handle(request: Request, fetcher: typeof fetch = fetch, gateway = GATEWAY): Promise<Response> {
  const path = new URL(request.url).pathname;
  if (path === "/healthz" && request.method === "GET") return jsonResponse(200, { status: "ok" });
  if (path !== "/v1/invoke") return jsonResponse(404, { error: "not found" });
  if (request.method !== "POST") return jsonResponse(405, { error: "POST required" });
  let invocation: Invocation | null;
  try {
    invocation = parseInvocation(JSON.parse(await readBounded(request.body, REQUEST_LIMIT)) as unknown);
  } catch {
    return jsonResponse(400, { error: "invalid invocation" });
  }
  if (!invocation) return jsonResponse(400, { error: "invalid invocation" });
  const authorization = request.headers.get("authorization");
  const token = authorization?.startsWith("Bearer ") ? authorization.slice(7) : "";
  const failed = (errorCode: string) => jsonResponse(200, {
    status: "failed", checkpoint: checkpoint(invocation, "failed"), errorCode,
    error: "capability request failed",
  });
  if (!token) return failed("missing_capability_token");
  if (invocation.objective.includes(token) || invocation.taskId.includes(token)) return failed("invalid_request");
  try {
    const search = await post(fetcher, gateway, token, "web.search", {
      query: invocation.objective, idempotencyKey: `${invocation.taskId}:web.search:research`, maxResults: 5,
    });
    if (!object(search) || !Array.isArray(search.results)) throw new GatewayError(502);
    const citations: Citation[] = search.results.map((item: unknown) => {
      if (!object(item) || typeof item.title !== "string" || typeof item.url !== "string" || typeof item.snippet !== "string") {
        throw new GatewayError(502);
      }
      return { title: item.title, url: item.url, snippet: item.snippet };
    });
    const sources = redact(citations.map((item, index) => `[${index + 1}] ${item.title} ${item.url}: ${item.snippet}`).join("\n"), token);
    const model = await post(fetcher, gateway, token, "model.invoke", {
      idempotencyKey: `${invocation.taskId}:model.invoke:research`, profile: "reasoning",
      messages: [{ role: "user", content: `${invocation.objective}\n\nSources:\n${sources}` }],
      maxOutputTokens: 1024,
    });
    if (!object(model) || !object(model.result) || typeof model.result.text !== "string") throw new GatewayError(502);
    const result = {
      answer: redact(model.result.text, token),
      citations: citations.map(item => ({
        title: redact(item.title, token), url: redact(item.url, token), snippet: redact(item.snippet, token),
      })),
    };
    if (new TextEncoder().encode(JSON.stringify(result)).length > RESPONSE_LIMIT) throw new GatewayError(502);
    return jsonResponse(200, { status: "complete", checkpoint: checkpoint(invocation, "complete"), result });
  } catch (error) {
    return failed(error instanceof GatewayError && error.status === 403 ? "capability_denied" : "capability_gateway_error");
  }
}
