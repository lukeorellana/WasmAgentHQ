# v0.1 API and agent protocol

## Application API

The API is disabled by default and offers single-operator application scoping,
not isolation for hostile tenants. Configure `APP_API_CALLERS_JSON`,
`APP_API_OIDC_CONFIG_JSON`, or both. Send
`Authorization: Bearer <application-token>` on every request. Static bearer
callers map tokens to `appId` and `allowedAgents`. OIDC uses a configured
issuer, audience, static public JWKS and exact subject mappings. RS256 and
ES256 are supported; expiry, issuer, audience and subject are checked.
Protect tokens in a trusted server, not a browser.

| Method and path | Behavior |
| --- | --- |
| `GET /v1/agents` | List permitted agents as `{"agents": [...]}`. |
| `POST /v1/tasks` | Submit `agent`, JSON `input`, optional `objective` and an idempotency key. A new task returns 201; an identical retry returns 200. |
| `GET /v1/tasks/{id}` | Return the scoped task record, including phase, attempt, checkpoint version and cancellation state. |
| `GET /v1/tasks/{id}/result` | Return the terminal result, or 409 `task_not_terminal` with the current phase. |
| `POST /v1/tasks/{id}/transition` | Apply an attempt- and checkpoint-version-fenced transition. |
| `POST /v1/tasks/{id}/cancel` | Request cancellation and return the task record. |

Submission accepts a printable 1-128 byte `Idempotency-Key` header or
`idempotencyKey` body field; if both are present they must match. A repeated
key with a different payload yields 409 `idempotency_conflict`. Application
input is persisted. Agent selection outside the caller's grants is forbidden.

Transition bodies contain `action` (`checkpoint`, `wait`, `resume`, or
`complete`), `idempotencyKey`, `expectedAttempt`, and
`expectedCheckpointVersion`. `checkpoint` requires a checkpoint value;
`complete` requires a result and cannot include a checkpoint. Wait and resume
may include a checkpoint. Each supplied checkpoint advances the version;
wait releases the worker lease and resume reserves the next attempt.
Checkpoints are limited to 16 KiB and request bodies to 64 KiB.

Other 409 errors include `agent_not_ready`, `task_terminal`, `stale_attempt`,
`checkpoint_version_conflict`, `invalid_transition`, and `attempt_exhausted`.
Refresh task state before deciding whether to retry a conflicting transition.
Errors use an `error` field. Authentication failures return 401; forbidden
agent access returns 403; missing or out-of-scope tasks return 404.

The private preview SDK [`@wasmagenthq/client`](../packages/client/README.md)
provides typed submission, polling, result, transition and cancellation calls.
Retain an explicit idempotency key when retrying a submission.

## Wasm agent HTTP/JSON protocol

The supported Spin contract is `GET /healthz` and `POST /v1/invoke`.
The scheduler sends a signed attempt token in the `Authorization: Bearer`
header, not in the JSON envelope. `Invocation` contains `taskId`, `agentName`,
`attempt`, `objective`, `checkpoint`, and optional `childResult`. A checkpoint
has `revision`, `schemaVersion` and JSON `state`.

The response is an `InvocationOutcome` with lowercase `status`: `complete`
includes checkpoint and result; `waiting` includes checkpoint and delegation
(`agentName`, `objective`, `idempotencyKey`); `failed` includes checkpoint,
`errorCode` and `error`; `cancelled` includes checkpoint. Returned checkpoints
must advance the revision exactly once and retain the schema version.

Workers call `POST /v1/capabilities/model.invoke` or
`POST /v1/capabilities/web.search` on the private gateway using the signed
attempt token in the authorization header. Closed envelopes and versioning
requirements are specified in [ADR 0004](adr/0004-http-json-agent-contract.md);
the canonical wire types are in [crates/protocol](../crates/protocol/src/lib.rs).
