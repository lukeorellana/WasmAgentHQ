# CallAgent Graduation Roadmap (`wasm-i4c.9`)

**Status:** Proposed for Luke's review before full production rollout  
**Approved Strategy:** Modified Option D + Option C runtime-adapter boundary (see [`docs/build-vs-adopt-decision.md`](build-vs-adopt-decision.md))  
**Beads Epic:** `wasm-i4c.9` (`wasm-i4c.9.1` through `wasm-i4c.9.6`)

## 1. Strategic Direction & Scope Discipline

- **Primary Product:** **CallAgent** is the primary user-facing product.
- **Default Execution Engine:** **WasmAgentHQ** (`crates/control-plane` + `crates/wasm-worker` + PostgreSQL 17) serves as CallAgent's default self-hosted agent execution engine.
- **Open-Source Release Retained:** WasmAgentHQ remains an independently consumable, lightweight, well-documented Apache-2.0 open-source project. Actual CallAgent requirements drive its roadmap rather than speculative infrastructure features.
- **Runtime Adapter Boundary Preserved:** The runtime-independent adapter seam (`RuntimeBackendAdapter` / `@wasmagenthq/client`) remains intact, while additional competitor backends (Golem, wasmCloud, Rivet AgentOS) stay deferred unless a concrete CallAgent requirement justifies one.

## 2. Evidence Discipline: Measured vs. Estimated vs. Unvalidated

| Category | Current Status |
| --- | --- |
| **Measured Results** | Single-process `wasm-worker` RSS (`28.6–30.1 MiB` at 1,000 identical agents; `~4.1–4.5 MiB` per genuinely distinct compiled component), 6/6 adversarial fault containment probes, and `~107 MiB` full application-stack memory (control-plane + PostgreSQL + worker) from isolated benchmarks. |
| **Estimates** | Engineering effort durations below (days/weeks per milestone) and small-node sizing assumptions (`2 / 4 / 8 GiB` nodes) are planning estimates, not verified outcomes. |
| **Unvalidated Capabilities (Must Pass Graduation Gates Before Production)** | Sustained multi-hour load under kernel-enforced Kubernetes cgroup `memory.max`, live end-to-end CallAgent -> `@wasmagenthq/client` -> `wasm-worker` integration (prior POC used in-memory adapters), durable human-approval restart recovery, concurrent compilation deduplication under contention, and multi-tenant authorization/spend-limit enforcement under concurrency. |

> **Production Readiness Policy:** Do **not** declare production readiness until all six milestones and their explicit production graduation gates below have passed with committed, reproducible verification receipts.

---

## 3. Dependency-Ordered Milestones (`wasm-i4c.9`)

```text
wasm-i4c.9.1 (Memory-aware bounded component cache) ──┐
                                                      ├──► wasm-i4c.9.3 (Live E2E CallAgent integration) ──┐
wasm-i4c.9.2 (Durable human approval & resume) ───────┘                                                    ├──► wasm-i4c.9.4 (Enforced small-node K8s & load) ──► wasm-i4c.9.5 (Multi-tenant security hardening) ──► wasm-i4c.9.6 (Lightweight OSS preview)
                                                                                                           │
                                                      wasm-i4c.9.1 ────────────────────────────────────────┘
```

### Milestone 1 — `wasm-i4c.9.1`: Memory-Aware Bounded Compiled-Component Cache
- **Dependencies:** None (ready to start in parallel with `.9.2`).
- **Estimated Engineering Effort *(Estimate)*:** 3–5 engineering days.
- **Scope:**
  - Bounded LRU compiled-component cache in `crates/wasm-worker` enforcing both max cached component count (`WORKER_MAX_CACHED_COMPONENTS`) and a configurable memory budget (`WORKER_MAX_CACHE_BYTES`) based on compiled artifact footprint.
  - Content-hash (`SHA-256`) deduplication across logical agents sharing the same binary.
  - Single-flight / concurrent compilation protection so N simultaneous cold registrations or cache misses for the same digest compile exactly once instead of stampeding CPU and RAM.
  - Disk-backed precompiled `.cwasm` cache (`WORKER_PRECOMPILED_CACHE_DIR`) with SHA-256 re-verification of the read-only catalog artifact on every cache miss before reload.
- **Explicit Acceptance Criteria:**
  1. Registering 20+ distinct digest-pinned components with a bound of 4 keeps in-memory cache count `<= 4` and memory usage within the configured byte budget without dropping active invocations.
  2. Concurrent cold requests for the same uncached digest trigger exactly one Cranelift compilation (verified by counter/test).
  3. Evicted components reload cleanly from `.cwasm` disk cache and fail closed (`component_load_failed`) if the catalog `.wasm` bytes no longer match the pinned SHA-256 digest.
  4. `cargo fmt`, `cargo clippy -- -D warnings`, and `cargo test --locked` pass cleanly.
- **Production Graduation Gate:** Sustained registration/invocation churn test across `>= 50` distinct components demonstrates flat bounded RSS and zero OOMs or double-compilations.

---

### Milestone 2 — `wasm-i4c.9.2`: Durable Human Approval & Resume Workflow
- **Dependencies:** None (ready to start in parallel with `.9.1`).
- **Estimated Engineering Effort *(Estimate)*:** 4–6 engineering days.
- **Scope:**
  - First-class durable `WaitingApproval` (or explicit approval-hold state) persisted in PostgreSQL (`migrations/` + `crates/control-plane/src/app_api.rs` + `postgres.rs`).
  - Authenticated approve/reject transition actions with strict `idempotency_key`, `expected_attempt`, and `expected_checkpoint_version` fencing so duplicate approvals are idempotent or rejected cleanly without double-resuming.
  - Side-effect idempotency preserved across pause, worker/pod kill, and resume (no duplicate LLM/MCP/external tool execution after approval).
  - Typed `requestApproval` / `approveTask` / `rejectTask` methods and SSE/event handling in `@wasmagenthq/client` (`packages/client/`).
- **Explicit Acceptance Criteria:**
  1. A task paused for approval blocks all worker execution and capability calls until an authenticated approval transition is committed in PostgreSQL.
  2. Duplicate approval requests with the same idempotency key return the prior result; conflicting or stale-attempt approvals return `409 Conflict` and never trigger a second execution.
  3. Killing the worker or control-plane process while a task awaits approval preserves state in PostgreSQL and completes cleanly on restart/resume with zero duplicate side effects.
  4. Control-plane Rust integration tests and `@wasmagenthq/client` TypeScript tests pass in CI.
- **Production Graduation Gate:** Automated kill-and-restart approval durability test passes 10/10 consecutive runs against live PostgreSQL 17 with verified zero duplicate operation records.

---

### Milestone 3 — `wasm-i4c.9.3`: Real End-to-End CallAgent Integration
- **Dependencies:** Blocked by `wasm-i4c.9.1`, `wasm-i4c.9.2`.
- **Estimated Engineering Effort *(Estimate)*:** 4–6 engineering days.
- **Scope:**
  - Replace in-memory-only adapter verification with a real end-to-end integration suite driving `@wasmagenthq/client` (TypeScript SDK) against a live WasmAgentHQ control-plane, PostgreSQL 17, Capability Gateway, and `crates/wasm-worker`.
  - Exercise CallAgent's core voice/form workflow end-to-end: agent registration, task submission, multi-agent delegation, unauthorized tool denial, pause/cancel, human-approval hold and resume, and structured result/event streaming.
  - Preserve the runtime-independent adapter boundary without introducing Golem, wasmCloud, or Rivet runtime dependencies.
- **Explicit Acceptance Criteria:**
  1. Live TypeScript E2E test suite executes against real running WasmAgentHQ binaries and PostgreSQL 17 (zero in-memory mocks for WasmAgentHQ).
  2. All core CallAgent flows (delegation, tool denial, cancel, approval resume, disconnect-and-resume) pass deterministically.
  3. `@wasmagenthq/client` remains runtime-independent and free of CallAgent-specific proprietary hacks in core control-plane crates.
- **Production Graduation Gate:** Reproducible E2E suite passes in CI and produces a committed live-integration receipt distinguishing real runtime execution from the earlier simulated POC.

---

### Milestone 4 — `wasm-i4c.9.4`: Enforced Small-Node Kubernetes Limits & Sustained Load Validation
- **Dependencies:** Blocked by `wasm-i4c.9.1`, `wasm-i4c.9.3`.
- **Estimated Engineering Effort *(Estimate)*:** 5–7 engineering days.
- **Scope:**
  - Deploy the complete WasmAgentHQ stack (control-plane, PostgreSQL 17, shared `wasm-worker`, Cilium NetworkPolicies) inside an isolated `kind` + Cilium cluster with **kernel-enforced** Kubernetes pod CPU/memory limits (`cgroup v2 memory.max`, `requests` and `limits`).
  - Run sustained load testing at realistic CallAgent concurrency (`10`, `50`, `100` concurrent invocations), backpressure saturation (`WORKER_MAX_CONCURRENCY` queuing and `503`/retry behavior), and forced failure recovery (worker pod kill, control-plane restart, database blip).
  - Report worker RSS separately from complete infrastructure memory (control-plane + PostgreSQL + worker + Cilium/kubelet).
- **Explicit Acceptance Criteria:**
  1. Isolated `kind` + Cilium script enforces the loopback kubeconfig guard (zero cloud cluster writes) and verifies real pod `memory.max` limits on small-node budgets (`2 / 4 / 8 GiB`).
  2. Sustained load test (`>= 15` minutes) meets p95/p99 latency, bounded error rate under backpressure, and flat memory profile with zero OOMKills on normal workloads.
  3. Forced worker pod kill triggers automatic startup registration reconciliation and recovers in-flight/queued tasks cleanly.
- **Production Graduation Gate:** Committed Kubernetes load and failure-recovery receipt showing enforced `memory.max` compliance across the full infrastructure stack.

---

### Milestone 5 — `wasm-i4c.9.5`: Multi-Tenant Security Hardening & Concurrent Spend Enforcement
- **Dependencies:** Blocked by `wasm-i4c.9.3`, `wasm-i4c.9.4`.
- **Estimated Engineering Effort *(Estimate)*:** 4–6 engineering days.
- **Scope:**
  - Strengthen application/tenant authorization boundaries (`app_id` isolation across tasks, checkpoints, results, approvals, and agent allowlists) with negative cross-tenant tests.
  - Enforce capability-token replay protection (attempt-fenced single-use or strictly scoped short-lived JWTs rejected after attempt completion, cancellation, or lease expiry).
  - Verify concurrent hourly spend-limit enforcement (`max_hourly_model_tokens`, `max_hourly_web_searches`, kill switches) under parallel racing requests in PostgreSQL so concurrent calls cannot overshoot configured caps.
  - Add Prometheus metrics for cache hit/miss/eviction, active invocations, spend utilization, and restart reconciliation, plus run the adversarial fault suite under concurrency.
- **Explicit Acceptance Criteria:**
  1. Cross-tenant access attempts (reading, transitioning, approving, or cancelling another `app_id`'s task) fail with `404`/`403` in automated tests.
  2. Replaying a valid capability JWT from a completed, cancelled, or stale attempt fails deterministically at the Capability Gateway.
  3. Concurrent spend-limit race tests (`>= 20` parallel requests against a tight hourly budget) never exceed the configured cap.
  4. Adversarial fault suite (CPU loop, memory bomb, runtime trap, state leak, host probe, forged token) passes 100% under concurrent load.
- **Production Graduation Gate:** Zero high/critical security test failures across cross-tenant, token-replay, concurrent spend-race, and adversarial isolation suites in CI.

---

### Milestone 6 — `wasm-i4c.9.6`: Lightweight Open-Source Developer Preview Readiness
- **Dependencies:** Blocked by `wasm-i4c.9.4`, `wasm-i4c.9.5`.
- **Estimated Engineering Effort *(Estimate)*:** 3–5 engineering days.
- **Scope:**
  - Keep WasmAgentHQ lightweight, clean, and independently consumable: update Helm chart values/defaults for shared `wasm-worker`, publish concise `@wasmagenthq/client` SDK documentation, and provide reference Rust/TypeScript agents with zero CallAgent coupling.
  - Verify Apache-2.0 license hygiene, public export checks, and clean-room local installation.
- **Explicit Acceptance Criteria:**
  1. A fresh developer can install WasmAgentHQ via Helm + `@wasmagenthq/client` and run a reference agent locally in `<= 15` minutes using only repository docs.
  2. Public export hygiene, license compatibility audit, and Markdown link verification pass with zero errors.
  3. Documentation clearly labels measured benchmarks, planning estimates, security boundaries, and the deferred multi-backend adapter seam.
- **Production Graduation Gate:** 3 clean-room developer quickstart runs succeed end-to-end and Luke signs off on the public preview release.

---

## 4. Summary Schedule *(Planning Estimates — Not Verified Commitments)*

| Milestone | Beads ID | Depends On | Estimated Effort | Primary Graduation Gate |
| --- | --- | --- | --- | --- |
| 1. Bounded component cache | `wasm-i4c.9.1` | None | 3–5 days | Flat RSS + single-flight compile across `>= 50` components |
| 2. Durable human approval | `wasm-i4c.9.2` | None | 4–6 days | 10/10 kill-and-restart approval durability runs with 0 duplicates |
| 3. Live CallAgent E2E | `wasm-i4c.9.3` | `.9.1`, `.9.2` | 4–6 days | Real TypeScript SDK + live control-plane/PG/worker E2E receipt |
| 4. Small-node K8s & load | `wasm-i4c.9.4` | `.9.1`, `.9.3` | 5–7 days | Enforced `memory.max` sustained load + pod-kill recovery receipt |
| 5. Multi-tenant security | `wasm-i4c.9.5` | `.9.3`, `.9.4` | 4–6 days | Cross-tenant, token-replay, spend-race, and concurrent fault suites pass |
| 6. Lightweight OSS preview | `wasm-i4c.9.6` | `.9.4`, `.9.5` | 3–5 days | 3 clean-room `<= 15` min quickstarts + Apache-2.0 hygiene + sign-off |

*Total estimated sequential calendar duration (with `.9.1` and `.9.2` parallelized): ~4–5 weeks of focused engineering.*
