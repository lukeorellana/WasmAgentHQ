# CallAgent Runtime Integration Comparison (Phase 7)

**Beads task:** `wasm-i4c.8.6` (updated in `wasm-i4c.8.7`)  
**Scope:** Runtime-independent CallAgent common client POC (`benchmarks/competitive/callagent-poc/client.py`) and cross-runtime security/reliability receipt (`benchmarks/competitive/results/security-reliability-2026-12-05.json`). Zero edits to production `lukeorellana/callagent`.

## 1. Evidence Boundary: Simulated Interface Validation vs. Actual Runtime Integration

> **Important Distinction:** `infra/tests/test_callagent_runtime_poc.py` validates the **interface contract** (`CallAgentCommonClient` over `RuntimeBackendAdapter`) using **in-memory adapter implementations** (`InMemoryAdapterBase` subclasses for `wasmhq`, `golem`, `wasmcloud`, and `rivet`). It proves that CallAgent's ten orchestration primitives fit cleanly behind a 9-method runtime-independent seam, **not** that live end-to-end integration against Golem, wasmCloud, or Rivet has been implemented or tested.

- **Actual runtime integration status:**
  - **WasmAgentHQ:** Existing `@wasmagenthq/client` TypeScript SDK and control-plane HTTP/SSE APIs exist in this repo (`crates/control-plane/src/app_api.rs`, `sdks/ts-client/`), while real end-to-end CallAgent -> WasmAgentHQ (`wasm-worker` + PostgreSQL + Capability Gateway) validation is scheduled in the graduation epic.
  - **Golem / wasmCloud / Rivet:** Interface-contract validated only (in-memory simulation); live backend adapters are intentionally deferred unless a concrete CallAgent requirement justifies them.

## 2. Backend Integration & Security Comparison

> **Estimates vs. Verified Results:** Security probe counts reflect executed/verified tests; engineering-effort weeks below are **planning estimates**, not measured implementation outcomes.

| Dimension | WasmAgentHQ (`wasm-worker` + Control Plane) | Golem (`v1.6.4`) | Open-source wasmCloud (`v2.13.1`) | Rivet AgentOS (`v0.5.0-rc.6`) |
| --- | --- | --- | --- | --- |
| **Native durable task execution** | Yes (PostgreSQL Execution Journal, leases, attempt fences) | Yes (deterministic oplog replay + `simulate-crash` / `interrupt` / `resume`) | **No** (stateless components; external DB/state machine needed) | Partial (durable virtual FS; no built-in task journal or lease scheduler) |
| **Native human-approval / wait** | Partial (`Waiting` + checkpoint state; needs explicit approval hold phase) | Yes (first-class human-in-the-loop promises in SDK templates) | **No** (custom state machine) | **No** (custom state machine) |
| **Native LLM Capability Gateway + spend limits** | **Yes** (JWT-scoped per-attempt tokens, hourly spend caps, kill switches, zero worker keys) | **No** (custom proxy/gateway required) | **No** (custom provider or commercial Cosmonic Control) | **No** (host Node.js app must mediate all LLM/MCP calls) |
| **Security & fault containment (verified)** | **6/6 hands-on verified** (CPU loop epoch interrupt, `StoreLimits` memory bomb, trap, fresh-Store state isolation, empty WASI host probe, kill + registration/task resume) | **2/3 source/runtime verified** (Wasm VM sandbox + oplog recovery; no built-in spend-limited LLM gateway) | **2/3 source/runtime verified** (deny-by-default WIT capabilities; stateless — no durable journal) | **3/5 hands-on verified** (virtualized guest FS verified isolated from host canary, cross-VM FS isolation, JS trap pass; no built-in JWT gateway or durable task journal) |
| **Voice / real-time event streaming** | Native SSE transitions (`/v1/tasks/{id}/events`) + `@wasmagenthq/client` TypeScript SDK | Worker stdout/log streaming CLI/API; needs CallAgent event bridge | NATS pub/sub; needs CallAgent SSE bridge | Node.js in-process events / RivetKit actors; needs CallAgent task bridge |
| **Estimated engineering effort to CallAgent production (Estimate)** | **Est. Low (1–2 weeks)** — existing `@wasmagenthq/client` + control plane; needs LRU module cache, approval hold, and live E2E validation | **Est. Medium (4–6 weeks)** — strong oplog durability, but needs custom LLM gateway, spend caps, event bridge, component deployment, and BSL 1.1 review | **Est. High (6–10 weeks)** — must build durable journal, attempt fencing, LLM gateway, and either `wash-runtime` `cosmonic:agent` host plugin or pay for Cosmonic Control | **Est. Medium–High (5–8 weeks)** — verified sandboxed workspace for code/shell tools, but must build full durable task orchestration and capability gateway |

## 3. Capabilities Competitors Cannot Easily Replicate Out of the Box

1. **Attempt-fenced, spend-limited LLM Capability Gateway** (`crates/control-plane/src/gateway.rs`, `providers.rs`): binds every outbound model/tool call to an active PostgreSQL lease fence and hourly token/call spend ceiling with zero credentials inside worker processes.
2. **Ultra-low single-node worker footprint (`~28.6–30.1 MiB` worker RSS; `~107 MiB` full app stack with PostgreSQL)** with verified per-invocation epoch CPU interruption and `StoreLimits` memory containment.
3. **Direct CallAgent TypeScript SDK parity (`@wasmagenthq/client`)** with Apache-2.0 ownership.

## 4. Where Competitors Beat WasmAgentHQ Today

- **Golem:** Deterministic oplog replay (resumes mid-function without manual checkpoint serialization) and built-in human-in-the-loop promises.
- **Rivet AgentOS:** Verified virtualized Linux-compatible filesystem and JS/process workspace for coding/computer-use agents.
- **wasmCloud + Cosmonic Agent SDK:** CNCF ecosystem maturity and rich `cosmonic:agent@0.4.2` WIT schema (`chat`, `tools`, `spawn`, `session-tree`, `compact`).
