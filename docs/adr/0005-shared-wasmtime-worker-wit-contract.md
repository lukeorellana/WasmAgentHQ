---
status: proposed
---

# Experimental shared Wasmtime worker contract (WIT Component Model)

## Context

Isolated `kind` + Cilium benchmarks (`docs/benchmarks.md`) showed that running
one SpinKube pod per agent incurs `5.36 MiB` idle and `11.01 MiB` active memory
per pod (`wasm_spin`) compared to `0.54 MiB` idle and `1.19 MiB` active memory
for a native Rust container (`rust_container`), while sustaining `597.9 req/s`
versus `6,249.8 req/s`. A single Kubernetes node also caps pod-per-agent
deployments well below `1,000` logical agents.

ADR 0004 (`docs/adr/0004-http-json-agent-contract.md`) keeps HTTP/JSON as the
supported production and v0.1 agent contract for SpinKube and explicitly states
that a custom WebAssembly Interface Types (WIT) world requires a separate design
that preserves replay of `"v1"` PostgreSQL checkpoints.

## Decision

For the Shared Agent Runtime proof of concept (`wasm-i4c.7`), define a minimal,
WasmHQ-owned WIT contract (`wasmagenthq:agent@0.1.0`, world `shared-agent`)
under `crates/agent-wit/wit/agent.wit` for executing untrusted agent components
inside a shared Wasmtime worker (`wasm-worker`).

### WIT boundary

- **Imported host interface (`wasmagenthq:agent/gateway@0.1.0`):**
  Exposes exactly one function:
  `post(path: string, capability-token: string, body: list<u8>) -> result<gateway-response, string>`.
- **Exported guest world (`wasmagenthq:agent/shared-agent@0.1.0`):**
  Exposes `invoke(request: core-request) -> core-response` where `core-request`
  carries `method`, `path`, `body`, and optional `authorization`, and
  `core-response` returns `status` and `body`.
- **Ambient authority:** None. The shared-worker WIT world intentionally omits
  filesystem, environment-variable, process, clock, and raw socket imports.

### Protocol and compatibility preservation

- The WIT payloads carry the exact same `wasmagenthq-protocol` `"v1"` JSON
  `Invocation`, `Checkpoint`, and `InvocationOutcome` envelopes as ADR 0004.
- `crates/agent` reuses `wasmagenthq_agent::handle()` unchanged through a thin
  `wasm32-wasip2` guest adapter (`crates/agent-wit`), leaving the existing
  `wasm32-wasip1` `spin-sdk` build (`agent/spin.toml`) and SpinKube runtime
  completely intact.
- Deterministic adversarial guest components (`crates/agent-wit/guests/*`)
  implement the exact same `shared-agent` WIT world to test CPU-loop
  interruption, memory exhaustion, runtime traps, cross-invocation state
  isolation, and unauthorized host-access rejection.

## Boundaries and non-goals

- This ADR applies only to the isolated Shared Agent Runtime POC (`wasm-i4c.7`).
- It does not replace ADR 0004, alter SpinKube reconciliation, or authorize
  production deployment, cluster writes, or v0.1 roadmap changes.
- Benchmark results across `wasm_spin`, `rust_container`, `rust_shared`, and
  `wasm_shared` will determine whether this contract is promoted or retired.
