import { WasmAgentHQClient } from "@wasmagenthq/client";
import type { JsonValue } from "@wasmagenthq/client";
import { pathToFileURL } from "node:url";

export interface ResearchResult {
  answer: string;
  citations: { title: string; url: string; snippet: string }[];
}

function isObject(value: JsonValue): value is { [key: string]: JsonValue } {
  return value !== null && typeof value === "object" && !Array.isArray(value);
}

function parseResult(value: JsonValue): ResearchResult {
  if (!isObject(value) || typeof value.answer !== "string" || !Array.isArray(value.citations)) {
    throw new Error("Task returned an invalid research result");
  }
  const citations = value.citations.map(item => {
    if (!isObject(item) || typeof item.title !== "string" ||
        typeof item.url !== "string" || typeof item.snippet !== "string") {
      throw new Error("Task returned an invalid citation");
    }
    return { title: item.title, url: item.url, snippet: item.snippet };
  });
  return { answer: value.answer, citations };
}

export async function research(client: WasmAgentHQClient, question: string, idempotencyKey: string): Promise<ResearchResult> {
  if (!question.trim()) throw new Error("A research question is required");
  const task = await client.createTask(
    { agent: "coordinator", input: { workflow: "research-v1", question } },
    { idempotencyKey },
  );
  const terminal = await client.waitForTask(task.taskId, { timeoutMs: 60_000 });
  if (terminal.phase !== "Completed") throw new Error(`Task ended in ${terminal.phase}`);
  const result = await client.getTaskResult(task.taskId);
  if (result.phase !== "Completed") throw new Error(`Task ended in ${result.phase}`);
  return parseResult(result.result);
}

async function main(): Promise<void> {
  const baseUrl = process.env.WASMAGENTHQ_URL;
  const token = process.env.WASMAGENTHQ_APP_TOKEN;
  const question = process.argv.slice(2).join(" ");
  const key = process.env.WASMAGENTHQ_IDEMPOTENCY_KEY;
  if (!baseUrl || !token || !key || !question.trim()) {
    throw new Error("Set WASMAGENTHQ_URL, WASMAGENTHQ_APP_TOKEN and WASMAGENTHQ_IDEMPOTENCY_KEY and provide a question");
  }
  const result = await research(new WasmAgentHQClient({ baseUrl, token }), question, key);
  console.log(JSON.stringify(result, null, 2));
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  main().catch(error => {
    console.error(error instanceof Error ? error.message : "Research failed");
    process.exitCode = 1;
  });
}
