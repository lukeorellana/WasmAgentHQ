---
status: accepted
---

# Keep HTTP/JSON as the supported agent contract; defer custom WIT worlds

## Context

The early [POC design](../poc-high-level-design.md) and README listed custom
WebAssembly Interface Types (WIT) / Component Model agent contracts as a
design goal. The shipped SpinKube runtime instead runs `wasm32-wasip1` Wasm
components using the Spin v2 HTTP trigger (`agent/spin.toml`) and a versioned
HTTP/JSON wire contract implemented by `crates/agent`, `crates/protocol`, and
`crates/control-plane`.

## Decision

HTTP/JSON is the supported POC and current agent contract (`wasm-i4c.3.7`).
Kubernetes readiness and liveness probes check the agent's `GET /healthz`
endpoint, while the scheduler calls the agent's `POST /v1/invoke`, exchanging
`Invocation` and `InvocationOutcome`. Agents call the gateway's
`POST /v1/capabilities/model.invoke` and `POST /v1/capabilities/web.search`.
These use loopback in local
tests or private ClusterIP HTTP in the cluster. By protocol contract, the signed
attempt token travels on the scheduler-to-agent and agent-to-gateway hops only
in the HTTP `Authorization: Bearer <signed-attempt-token>` header; well-behaved
agents and control-plane components do not place it in JSON request/response
envelopes or logs, though untrusted agent-authored checkpoint `state` payloads
are persisted as opaque bounded JSON rather than server-redacted.

Shared Rust wire definitions live in `crates/protocol`. Struct envelopes use
`#[serde(rename_all = "camelCase", deny_unknown_fields)]` where applicable;
outcomes use a lowercase `status` tag. The agent bounds invocation bodies to
64 KiB and serialized checkpoint state to 16 KiB.

## Checkpoints and version compatibility

`Checkpoint` contains a monotonic `revision: i64`, an explicit
`schemaVersion: String`, and JSON `state: Value`. A newly defaulted checkpoint
uses `"v1"`; the field remains required when decoding JSON. The scheduler
requires the returned revision to advance exactly once and the schema version
to match the invocation. The checkpoint, including its state and version, is
persisted as a JSON value in PostgreSQL `checkpoints.payload` (linked to
`tasks`); JSONB preserves the value, not its original textual formatting.

Even minor additive changes that break closed `deny_unknown_fields` envelopes
require an explicitly versioned route or schema, such as `/v2/invoke` or
`schemaVersion: "v2"`, with a separately designed compatibility path. Do not
weaken `deny_unknown_fields` or corrupt in-flight `"v1"` checkpoints during
rolling controller/agent upgrades. The examples are future versioning options,
not implementations or an assertion that current agents support v2.

## Rationale and boundaries

Spin v2 already uses the Component Model HTTP trigger boundary under the hood.
HTTP/JSON maps directly to PostgreSQL JSONB checkpoints, Kubernetes ClusterIP
NetworkPolicies, and possible future non-Wasm executors (`HermesExecutor`,
`ContainerExecutor`, `RemoteAgentExecutor`, and `HumanExecutor`) without
bespoke WIT-to-JSON transcoding or WIT version-skew adapters. A future custom
WIT world requires a separate approved design and compatibility adapter that
preserves replay of `"v1"` PostgreSQL checkpoints.

Acceptance evidence is the automated `crates/protocol` wire compatibility unit
tests, `crates/agent/tests/http_behavior.rs` bounded HTTP handler tests,
`crates/control-plane/tests/gateway.rs`, `scheduler.rs`, and
`protocol_contract.rs` gateway/scheduler integration tests, and
`infra/tests/test_status_docs.py` documentation link/status checks.

This ADR records an interface decision only. It does not implement custom WIT
bindings or authorize live deployment, conformance execution, or production
activation.
