# Shared-process Wasmtime worker threat model (POC)

This document extends the [v0.1 threat model](threat-model.md) for the
experimental Shared Agent Runtime POC (`wasm-i4c.7`), where one `wasm-worker`
pod executes multiple logical agents inside a single OS process using embedded
Wasmtime.

## Trust boundaries

```text
Control Plane (trusted, PostgreSQL lease owner)
   |  POST /v1/invoke (signed per-attempt capability JWT)
   v
wasm-worker pod (untrusted guest host, zero provider/registry credentials)
   |  Fresh Wasmtime Store per invocation
   |  WIT world: wasmagenthq:agent/shared-agent@0.1.0
   |    - export: invoke(core-request) -> core-response
   |    - import: gateway.post(path, capability-token, body)
   v
Capability Gateway (trusted, validates JWT + attempt fence + spend limits)
```

- **Trusted:** Control Plane, PostgreSQL Execution Journal, Capability Gateway,
  and the read-only mounted digest-pinned `.wasm` artifact catalog.
- **Untrusted:** Compiled WebAssembly guest code and guest-returned payloads
  (checkpoints, results, error strings).
- **Zero-credential worker invariant:** `wasm-worker` holds no LLM provider API
  keys, no Azure/cloud Workload Identity tokens, and no OCI registry
  credentials.

## Threats specific to shared-process execution

| Threat | Mitigation in `wasm-worker` | Residual risk / honest limit |
| --- | --- | --- |
| Guest infinite CPU loop starves sibling agents | Wasmtime epoch interruption on a deterministic wall-clock deadline plus optional instruction fuel; bounded Tokio concurrency queue. | Native `rust_shared` cannot safely abort a non-yielding CPU loop inside the same process; benchmark fault tests record this gap explicitly. |
| Guest memory bomb OOM-kills the worker pod | Per-invocation Wasmtime `StoreLimits` (`ResourceLimiter`) caps linear memory and table growth before host OOM. | Host-side JSON/HTTP buffering must stay bounded (`64 KiB` request/response cap) so host allocations cannot bypass guest limits. |
| Cross-invocation or cross-agent state leak | Fresh Wasmtime `Store` and fresh linear memory instance per invocation; no shared mutable globals across calls; catalog is read-only. | Spectre-class hardware side channels across threads in one process are not mitigated by Wasm linear memory alone. |
| Guest attempts direct network, filesystem, or env access | `shared-agent` WIT world exposes only `gateway.post`; WASI filesystem/sockets/env are not granted. Cilium `NetworkPolicy` restricts pod egress to Capability Gateway and DNS only. | A Wasm sandbox alone is not network isolation; enforcing CNI policies remain mandatory defense-in-depth. |
| Unauthorized or replayed capability invocation | `gateway.post` forwards the per-invocation JWT; Capability Gateway independently validates signature, capability grant, lease, and attempt fence. | A compromised worker host process could observe tokens in flight for active invocations on that pod; hostile multi-tenant isolation still requires separate worker pods or nodes. |
| Untrusted or tampered `.wasm` loading | `POST /v1/agents` requires control-plane authentication and maps logical `agent_id` only to SHA-256-verified files inside the read-only catalog directory; no raw bytecode upload. | Compromise of the control plane or read-only catalog supply chain can register malicious components within worker limits. |
| Worker crash loses in-flight task state | Task state and leases live only in PostgreSQL; lease expiry and idempotent gateway reservations recover tasks after worker restart. | Exactly-once external side effects are not guaranteed across arbitrary crash boundaries. |

## Non-goals

This POC does not claim hardware-level isolation against hostile arbitrary
multi-tenant SaaS workloads sharing one CPU core, nor does it authorize
production adoption prior to benchmark and fault-suite review (`wasm-i4c.7.6`).
