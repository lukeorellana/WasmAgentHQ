# Competitive Runtime Analysis & Phase 1 Feasibility Dossier

**Beads task:** `wasm-i4c.8.1` (epic `wasm-i4c.8`)  
**Status:** Source-verified Phase 1 feasibility dossier (zero paid subscriptions, zero cloud cluster writes)  
**Verified date:** 2026-12-04

## 1. Source Verification Inventory

Every repository, release tag, commit SHA, and license below was verified directly against GitHub APIs on `2026-12-04` rather than relying on marketing claims.

| Candidate | Repository | Pinned Commit (`main`) | Latest Release | Verified License | Primary Language | Stars |
| --- | --- | --- | --- | --- | --- | ---: |
| **WasmAgentHQ** | `lukeorellana/WasmAgentHQ` | `57f23c0` | v0.1 preview (in progress) | Apache-2.0 | Rust / TypeScript | internal |
| **Golem** | `golemcloud/golem` | `24962e892672` (`2026-12-04`) | `v1.6.4` (`2026-11-30`) | **BSL 1.1** (non-OSI; forbids competing hosted platform service) | Rust | 1,520 |
| **wasmCloud** | `wasmCloud/wasmCloud` | `9f8f050d6126` (`2026-12-04`) | `v2.13.1` (`2026-12-04`) | **Apache-2.0** (CNCF Incubating) | Rust | 2,500 |
| **Cosmonic Agent SDK** | `cosmonic-labs/agent-sdk` | `d916f4786c13` (`2026-12-04`) | `cosmonic:agent@0.4.2` (tags/OCI) | **Apache-2.0** (WIT interfaces + reference harnesses) | Rust / WIT | 6 |
| **Rivet AgentOS** | `rivet-dev/agentos` | `8001bd2a3c6f` (`2026-12-03`) | `v0.4.9` (`2026-11-19`) | **Apache-2.0** | Rust / TypeScript | 4,942 |

> **Open-source vs. commercial boundary (`wasmCloud` vs. `Cosmonic`):**  
> `wasmCloud` (`wasmCloud/wasmCloud`) and `cosmonic-labs/agent-sdk` (`cosmonic:agent` WIT package + `minimal-agent` / `codex` / `pi` harnesses) are **Apache-2.0 open source**. **Cosmonic Control** (Cosmonic's commercial Kubernetes host product) and **Cosmonic Desktop** are separate vendor products and are **not** open-source equivalents. Under this POC's zero-subscription rule, we deploy and benchmark open-source `wasmCloud` and evaluate `cosmonic-labs/agent-sdk` from source only; commercial Cosmonic Control features are recorded separately as commercial/untested.

## 2. Candidate Architecture & Technical Comparison (Source-Verified)

### 2.1 WasmAgentHQ (Baseline)
- **Execution architecture:** Two paths exist on `main`: (1) SpinKube pod-per-agent (`wasm32-wasip1`, `spin-sdk 5.2.0`) and (2) experimental shared Wasmtime Component Model worker (`crates/wasm-worker`, `wasmtime 40.0.4`, `wasm32-wasip2`, custom `wasmagenthq:agent/shared-agent@0.1.0` WIT world).
- **Isolation model:** Deny-by-default Wasmtime `Store` per invocation (`StoreLimits` memory cap, OS-thread epoch interruption, fuel limit, empty `WasiCtx`, single `gateway.post` import) plus Cilium `NetworkPolicy`.
- **Durable execution & state:** PostgreSQL Execution Journal (`tasks`, `checkpoints`, `operations`, lease expiry + attempt fencing + idempotency keys).
- **Capabilities & credentials:** Control-plane Capability Gateway holds provider credentials and Workload Identity; workers hold zero provider or registry credentials and receive short-lived signed per-attempt JWTs.
- **Self-hosting & minimum footprint:** Single-node Kubernetes or Docker + PostgreSQL 17. Control plane (`~1.9 MiB`) + PostgreSQL (`~76 MiB`) + shared `wasm-worker` (`~29 MiB` for 1,000 identical logical agents; `~8.3 MiB` per unique compiled module without LRU eviction).

### 2.2 Golem (`golemcloud/golem`)
- **Execution architecture:** Durable WebAssembly Component Model VMs ("workers" / "agents") compiled with Wasmtime and persisted via oplog replay (deterministic replay across crashes and restarts). Supports Rust, TypeScript, Scala, and MoonBit.
- **Isolation model:** Per-worker Wasm sandbox with permission controls and isolated linear memory; server runs as non-root (`uid/gid 65534`).
- **Self-hosting & topology:** Supports both an all-in-one single-node Docker image (`docker-examples/single-node`, SQLite + optional Postgres/S3, port `9881` HTTP + MCP) and distributed Kubernetes/etcd clusters (`docker-examples/distributed-etcd`, `production-cluster`). Single-node mode warns: *"Run exactly one server: two servers on one database can run the same agent twice."*
- **Durable execution & LLM/MCP:** First-class durable execution via oplog replay; built-in HTTP/MCP serving on port `9881` and built-in agent/tool plugin architecture (`builtin-tools/`).
- **Licensing & commercial risk:** **Business Source License 1.1 (BSL 1.1)**. Permits self-hosted production use (including CallAgent and internal workloads), **but explicitly prohibits offering a competing "Golem Developer Platform Service."** This is a hard commercial constraint if WasmHQ intends to operate as a hosted multi-tenant developer platform, while remaining viable for self-hosted CallAgent or internal adoption.

### 2.3 wasmCloud (`wasmCloud/wasmCloud`) + Cosmonic Agent SDK (`cosmonic-labs/agent-sdk`)
- **Execution architecture:** Cloud Native Computing Foundation (CNCF) Incubating platform built on Wasmtime (`crates/wash-runtime`). `runtime-operator/` reconciles Kubernetes CRDs (`Host`, `Workload`, `WorkloadDeployment`, `WorkloadReplicaSet`, `WorkloadDaemonSet`, `Artifact`) onto shared host pods coordinated over **NATS** (mTLS enabled by default).
- **Isolation model:** Deny-by-default WebAssembly Component Model sandboxes; components declare explicit WIT capability imports and receive zero ambient filesystem, socket, or env access unless granted by the host.
- **Cosmonic Agent SDK (`cosmonic:agent@0.4.2`):** Open-source Apache-2.0 WIT package (`wit/cosmonic-agent/*.wit`) defining rich typed interfaces for `chat`, `models`, `tools`, `tool-discovery`, `tool-loading`, `session`, `session-tree`, `compact`, `spawn` (subagent coordination), and `run` (using WASI 0.3 clock types). Note: `cosmonic-labs/agent-sdk` is very new (created `2026-11-10`, 6 stars) and its turnkey Kubernetes host (`Cosmonic Control`) is commercial, whereas open-source `wasmCloud` requires wiring custom host plugins or providers to serve `cosmonic:agent` interfaces.
- **Durable execution:** Core `wasmCloud` is stateless component execution plus capability providers (key-value, SQL, messaging); durable agent task journaling, attempt fencing, and human-approval state machines must be implemented externally (e.g., PostgreSQL or NATS JetStream) unless adopting commercial Cosmonic host tooling.
- **External dependencies:** Requires NATS (control-plane + data-plane) plus `runtime-operator` on Kubernetes (`charts/runtime-operator/`).

### 2.4 Rivet AgentOS (`rivet-dev/agentos`)
- **Execution architecture:** Lightweight Linux-compatible virtual machine / sandbox runtime powered by WebAssembly, exposing filesystem, process, terminal, language, and networking primitives (`@rivet-dev/agentos` TypeScript API or fixed Rust Rivet actor `agentOS` via `rivetkit`).
- **Isolation model:** Isolated virtualized Linux-compatible filesystem + Wasm-backed process sandbox (`vm.filesystem`, `vm.process.run`), designed primarily as a sandboxed workspace/computer-use environment for trusted Node.js/TypeScript applications or Rivet actors rather than a deny-by-default capability-gateway agent orchestrator.
- **Durable execution & CallAgent fit:** Durable filesystem namespaces (`{ type: "durable", namespace: "root" }`) and Rivet actor lifecycle when paired with RivetKit. Does **not** ship a built-in LLM Capability Gateway, attempt-fenced PostgreSQL execution journal, or per-tool JWT capability authorization — those must be built in application code.
- **Licensing & maturity:** **Apache-2.0**, actively maintained (`4,942` stars, `v0.4.9`). Early pre-1.0 (`0.4.x`) API surface.

## 3. Phase 1 Feasibility Gate Verdicts

Essential gates (self-hostable without paid subscriptions, isolated local/kind deployable, documented license, active maintenance):

| Candidate | Self-Hostable (Zero Spend) | License Gate | Kubernetes / Local Isolated Deploy | Phase 1 Gate Verdict | Focus for Phases 2–5 |
| --- | --- | --- | --- | --- | --- |
| **WasmAgentHQ** | Yes (Apache-2.0) | Pass (Apache-2.0) | Yes (`kind` + Docker) | **PASS (Baseline)** | Fix benchmark gaps (fresh cgroup metrics, genuinely distinct modules, achieved concurrency). |
| **Golem** | Yes (all-in-one Docker/Postgres) | **Conditional Pass** (BSL 1.1: OK for CallAgent/self-hosted; blocks competing hosted SaaS) | Yes (`docker-examples/single-node` + K8s) | **PASS (Track A — 40%)** | Measure real memory/CPU floor on Tiny/Small/Medium, oplog replay durability, and custom glue needed for CallAgent. |
| **wasmCloud (+ `cosmonic:agent` WIT)** | Yes (Apache-2.0 `wasmCloud` + NATS) | Pass (Apache-2.0; commercial Cosmonic Control excluded) | Yes (`charts/runtime-operator` + `wash`) | **PASS (Track B — 35%)** | Measure NATS + operator + host memory floor, density, and custom glue required to add durable task state and capability gating. |
| **Rivet AgentOS** | Yes (Apache-2.0 `@rivet-dev/agentos`) | Pass (Apache-2.0) | Yes (Node.js / Docker isolated container) | **PASS (Track C — 25%)** | Evaluate whether its Linux-compatible Wasm VM model fits CallAgent's tool/workspace needs or adds unnecessary VM overhead vs. pure WIT components. |

## 4. Key Phase 1 Findings & Early Risks

1. **Golem's BSL 1.1 license is a decisive strategic fork:** If WasmHQ's goal is a self-hosted runtime powering CallAgent, Golem is legally viable and directly competitive on durable Wasm execution. If WasmHQ's goal is an open-source hosted developer platform service, BSL 1.1 blocks direct adoption of Golem's server.
2. **Cosmonic Agent SDK's WIT design (`cosmonic:agent@0.4.2`) closely mirrors WasmHQ's direction** (deny-by-default agent loop + host-held model keys + typed tools + `spawn` subagents), and its WIT interfaces are Apache-2.0, **but** open-source `wasmCloud` does not ship Cosmonic Control's turnkey agent host — adopting it open-source means either building a `wash-runtime` host plugin or paying for Cosmonic Control.
3. **Rivet AgentOS solves a different layer:** It provides a sandboxed Linux-like workspace (`filesystem` + `process.run`) for agents that execute shell/code commands, whereas WasmHQ and Golem focus on durable, capability-gated agent execution loops.

## 5. Next Step

Proceed to `wasm-i4c.8.2` (Phase 2): build the fair, cgroup-instrumented common benchmark harness, deterministic LLM + MCP stub servers, genuinely distinct compiled module generator, and fresh WasmHQ baseline receipts across Tiny (`1c/2G`), Small (`2c/4G`), and Medium (`4c/8G`) profiles.
