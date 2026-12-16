# @wasmagenthq/client

Private, zero-runtime-dependency client for the WasmAgentHQ Application API.
Requires Node.js 20+ or a server/edge runtime providing fetch, streams, and
`crypto.randomUUID`. Do not expose application credentials to browsers.

```ts
import { WasmAgentHQAdapter, WasmAgentHQClient } from "@wasmagenthq/client";

const client = new WasmAgentHQClient({
  baseUrl: "https://api.example.com",
  getToken: async () => obtainApplicationToken(),
});
const adapter = new WasmAgentHQAdapter(client);
const task = await adapter.createTask(
  { agent: "researcher", input: { question: "Example" } },
  { idempotencyKey: "stable-key-for-this-submission" },
);
// Optional durable human-approval hold and resume:
// await adapter.requestApproval(task.taskId, { expectedAttempt: 1, expectedCheckpointVersion: 0, approvalPrompt: "Confirm action" });
// await adapter.approveTask(task.taskId, { expectedAttempt: 1, expectedCheckpointVersion: 0, approvedBy: "reviewer" });
await adapter.waitForTask(task.taskId, { timeoutMs: 60_000 });
const result = await adapter.getTaskResult(task.taskId);
```

`RuntimeBackendAdapter` defines the runtime-independent client seam implemented
by `WasmAgentHQAdapter`. Additional runtime backends remain deferred behind this
interface unless concrete application requirements justify them.

Provide either `token` or async `getToken`. A generated idempotency key applies
to one `createTask` call; supply and retain your own key to retry safely.
`waitForTask` returns a terminal task record, including failed or cancelled
tasks. Use `getTaskResult` for the terminal result.

Static and provider tokens must be non-empty and contain only valid bearer
token characters. The client never sends a malformed token.

Application hosts running a projected service-account token file can rotate it
between requests with the zero-runtime-dependency helper:

```ts
import {
  createServiceAccountTokenProvider,
  WasmAgentHQClient,
} from "@wasmagenthq/client";

const client = new WasmAgentHQClient({
  baseUrl: "https://api.example.com",
  getToken: createServiceAccountTokenProvider("/var/run/secrets/token"),
});
```

The provider reads the file for every request. Empty, unreadable, or invalid
file contents fail closed and are never sent as a bearer credential.

The projected-file provider is Node-specific and is also available from the
`@wasmagenthq/client/node` subpath. Static and custom-token consumers can use
the main package without loading filesystem APIs:

```ts
import { createServiceAccountTokenProvider } from "@wasmagenthq/client/node";
```

`validateBearerToken` is runtime-neutral and exported from the main package for
application-host validation before storing or forwarding credentials.

Requests default to a 30-second timeout and a 256 KiB response limit; configure
`timeoutMs` and `maxResponseBytes` on the client. Individual requests accept
`signal` and `timeoutMs`; polling also accepts `pollIntervalMs`. Timeouts include
token acquisition and response reading. A custom token provider or fetch
implementation must cooperate with cancellation to stop its own underlying work.

For `409 Conflict` responses, `ConflictError.code` contains a bounded API
error code when the small JSON error prefix is readable. Oversized and stalled
error bodies remain cancelled or timeout-bounded and do not expand response
buffering.

To run the PostgreSQL-backed contract after building the SDK, set
`TEST_DATABASE_URL` to an isolated test database and run:

```sh
cargo test --locked --manifest-path crates/control-plane/Cargo.toml \
  --test app_api_postgres typescript_sdk_live_contract -- --exact --ignored
```

The harness uses the real API router and journal with a test runtime fixture for
agent discovery and Kubernetes projection; it does not connect to a cluster.
