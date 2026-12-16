# SDK and control-plane contract reconciliation: v0.1.0

This document pins the public `@wasmagenthq/client` `0.1.0` contract against
the WasmAgentHQ control-plane Application API for downstream HTTP consumers.
The SDK and API are OSS-generic and do not depend on any application host.

## Contract boundary

```mermaid
flowchart LR
  Host[Application host] --> SDK["@wasmagenthq/client 0.1.0"]
  SDK -->|Bearer credential| API["Control plane /v1"]
  API --> Auth["Caller app_id and allowed agents"]
  Auth --> Tasks["Task journal and runtime"]
  Provider["Projected token file"] -->|Read per request| SDK
  API -->|409 JSON prefix| SDK
```

The control-plane routes pinned by this contract are:

- `POST /v1/tasks`
- `GET /v1/tasks/{id}`
- `GET /v1/tasks/{id}/result`
- `POST /v1/tasks/{id}/cancel`
- `POST /v1/tasks/{id}/transition`
- `GET /v1/agents`

The SDK uses `redirect: "manual"` for every HTTP request, refuses `3xx`
responses, and never follows redirects that could transfer bearer credentials.

## v0.1.0 parity

| Contract surface | Pinned behavior |
| --- | --- |
| `idempotencyKey` | Task creation accepts `request.idempotencyKey` or `createTask` options and sends it as `idempotency-key`. The server also accepts the matching body field. Conflicting or missing keys are handled safely; omitted SDK keys generate a UUID. Transition requests require one printable key of 1–128 bytes and store replay responses by `(app_id, task_id, key)`. |
| `expectedAttempt` | Every transition helper sends `expectedAttempt` in the JSON body. It must be at least `1`; `409` code `stale_attempt` means the recorded attempt changed. |
| `expectedCheckpointVersion` | Every transition helper sends `expectedCheckpointVersion`, starting at `0`. It must be non-negative; `409` code `checkpoint_version_conflict` means the checkpoint version changed. |
| `409` conflict codes | `ConflictError` preserves HTTP status `409` and exposes bounded `code` extraction for API JSON. Control-plane codes include `idempotency_conflict`, `agent_not_ready`, `task_not_terminal`, `task_terminal`, `stale_attempt`, `checkpoint_version_conflict`, `invalid_transition`, and `attempt_exhausted`. |
| Service-account token rotation | `createServiceAccountTokenProvider(path)` reads the projected file on every request, trims only a trailing line ending, validates the resulting bearer token, and fails closed when unreadable or invalid. The Node implementation is isolated at `@wasmagenthq/client/node`; the main entry uses it lazily only for provider calls. |
| Redirect refusal | Request fetch uses `redirect: "manual"` and throws `RedirectRefusedError` for any redirect, including an opaque redirect response. |
| Response size bounds | Successful responses default to a 256 KiB (`maxResponseBytes`) bound. Oversized declared or streamed bodies throw `ResponseTooLargeError` and cancel the body. |
| `app_id` scoping | Authentication maps the bearer credential to an application principal with `app_id` and allowed agents. Task submission, lookup, result, transition, and cancel operations are scoped to that `app_id`; task records expose the scoped `appId`. |
| Request timeouts | Requests default to 30 seconds (`timeoutMs`) and include token acquisition, fetch, and response reading. Caller abort signals and polling deadlines remain enforced. |

## Task transition contract

`POST /v1/tasks/{id}/transition` accepts a JSON body with:

```text
action
idempotencyKey
expectedAttempt
expectedCheckpointVersion
optional action-specific fields
```

The SDK pins these action shapes:

- `request_approval`: `approvalPrompt` and optional `checkpoint`
- `approve`: `approvedBy` and optional `checkpoint`
- `reject`: `approvedBy` and optional `checkpoint`
- `checkpoint`: `checkpoint`
- `wait`: optional `checkpoint`
- `resume`: optional `checkpoint`
- `complete`: `result`

The helper methods `requestApproval`, `approveTask`, and `rejectTask` generate
an idempotency key when one is not supplied, preserving replay safety.

## Error and credential bounds

The SDK validates static and provider-returned tokens before constructing
authorization headers. An empty token, whitespace, CRLF, control characters, or
characters outside the bearer-token grammar fail closed and send no request.

For `409` responses only, the SDK reads at most 4096 bytes from the error body,
canceling oversized or stalled streams. It extracts only a bounded ASCII
`error` code of at most 128 characters. This never changes normal successful
response size bounds or buffers an unbounded error body.

## Local verification

Run from the repository root:

```sh
npm --prefix packages/client run build
npm --prefix packages/client run typecheck
npm --prefix packages/client test
python3 -B scripts/test-ts-sdk-faults.py
uv run --with markdown-it-py --with pyyaml python3 scripts/public-export-hygiene.py check-links
```

| Check | Result | Pass count |
| --- | --- | --- |
| SDK build | Exit `0` | 1 build |
| SDK typecheck | Exit `0` | 1 typecheck |
| SDK behavior tests | Exit `0` | 19 tests passed |
| SDK fault mutations | Exit `0` | 5 mutation cases passed |
| Public Markdown link check | Exit `0` | 1 link check passed |
