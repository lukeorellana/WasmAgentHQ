# Competitive Runtime Benchmark Report (Phases 2–8)

**Beads task:** `wasm-i4c.8.7` (epic `wasm-i4c.8`)  
**Status:** Corrected reproducible evidence report across all four candidates (zero cloud cluster writes, zero paid subscriptions, zero external inference spend)

## 1. Raw Evidence Receipts

All measurements below were collected on the same Linux `x86_64` host (`AMD EPYC 9354P`, 4 logical CPUs, 15.6 GiB RAM, kernel `6.8.0-149-generic`) using the common 7-step reference agent workflow (`10 ms` simulated LLM stub, `5 ms` simulated MCP tool stub, checkpoint persistence, second LLM call) with explicit `taskset` CPU pinning (`Tiny = 1 vCPU`, `Small = 2 vCPU`, `Medium = 4 vCPU`).

- WasmHQ (`wasm-worker`): `benchmarks/competitive/results/wasmhq-{tiny,small,medium}.{json,csv}` (24 measured rows, 0 errors)
- Golem (`v1.6.4`, BSL 1.1): `benchmarks/competitive/results/golem-{tiny,small,medium}.{json,csv}` (**`component_deployed=false` — server boot & idle RSS verified; component-execution throughput/latency UNVALIDATED**)
- Open-source wasmCloud (`wash v2.13.1`, Apache-2.0): `benchmarks/competitive/results/wasmcloud-{tiny,small,medium}.{json,csv}` (21 measured rows, 0 errors)
- Rivet AgentOS (`@rivet-dev/agentos@0.5.0-rc.6`, Apache-2.0): `benchmarks/competitive/results/rivet-{tiny,small,medium}.{json,csv}` (21 measured rows, 0 errors)
- Cross-runtime security & reliability suite: `benchmarks/competitive/results/security-reliability-2026-12-05.json`

## 2. Side-by-Side Performance & Process Memory Comparison (7-Step Workload, 1,000 Registered Agents)

> **Critical Evidence Caveat — Golem (`component_deployed=false`):** The Golem benchmark runner booted a real `golem v1.6.4` single-node server (`39.5 s` cold start, `234–238 MiB` process RSS, `/healthcheck` 200), but `component_deployed=false` in all receipts. Golem's 7-step component execution throughput and latency therefore remain **UNVALIDATED** and must not be treated as measured Golem Wasm execution performance.

| Candidate | Profile | Execution Validated? | Idle Worker RSS (0 agents) | Peak Worker RSS (1k agents, c=10) | p50 Latency (c=10) | Throughput (c=10) | Throughput (c=50) | Peak Verified Concurrency |
| --- | --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| **WasmHQ (`wasm-worker`)** | Tiny (1 vCPU) | **Yes (real Wasm component)** | **9.1 MiB** | **28.6 MiB** | **47.0 ms** | **187.1 req/s** | **197.8 req/s** | **21** |
| **WasmHQ (`wasm-worker`)** | Small (2 vCPU) | **Yes (real Wasm component)** | **9.2 MiB** | **28.6 MiB** | **47.5 ms** | **192.6 req/s** | **189.3 req/s** | 15 |
| **WasmHQ (`wasm-worker`)** | Medium (4 vCPU) | **Yes (real Wasm component)** | **9.0 MiB** | **30.1 MiB** | **52.8 ms** | **164.9 req/s** | 160.6 req/s | 15 |
| **wasmCloud (`wash dev`)** | Tiny (1 vCPU) | **Yes (real Wasm component)** | 66.9 MiB | 67.0 MiB | 48.1 ms | 187.0 req/s | 194.2 req/s | 16 |
| **wasmCloud (`wash dev`)** | Small (2 vCPU) | **Yes (real Wasm component)** | 70.6 MiB | 70.8 MiB | 52.3 ms | 178.9 req/s | 190.3 req/s | **19** |
| **wasmCloud (`wash dev`)** | Medium (4 vCPU) | **Yes (real Wasm component)** | 77.6 MiB | 78.2 MiB | 58.2 ms | 158.6 req/s | **181.3 req/s** | 15 |
| **Golem (`v1.6.4`)** | Tiny / Small / Medium | **NO (`component_deployed=false`)** | 234.3–236.0 MiB | 235.9–238.2 MiB (server idle/health) | **UNVALIDATED** | **UNVALIDATED** | **UNVALIDATED** | **UNVALIDATED** |
| **Rivet AgentOS (`0.5.0-rc.6`)** | Tiny (1 vCPU) | **Yes (real AgentOs VMs)** | 76.7 MiB | 138.8 MiB | 618.3 ms | 15.7 req/s | 15.5 req/s | 13 |
| **Rivet AgentOS (`0.5.0-rc.6`)** | Small (2 vCPU) | **Yes (real AgentOs VMs)** | 77.3 MiB | 126.0 MiB | 327.4 ms | 28.3 req/s | 28.5 req/s | 12 |
| **Rivet AgentOS (`0.5.0-rc.6`)** | Medium (4 vCPU) | **Yes (real AgentOs VMs)** | 76.8 MiB | 128.3 MiB | 209.0 ms | 42.5 req/s | 44.2 req/s | 10 |

### Genuinely Distinct Compiled Components (WasmHQ)
- Compiling 5 genuinely distinct Rust `wasm32-wasip2` components (unique control flow and static lookup tables, not custom-section padding) took `605–661 ms` total (~`125 ms/component`) and added **`4.09–4.51 MiB` RSS per unique component**, serving warm invocations at `4.52–5.10 ms` p50 (`1,183–1,460 req/s`).
- **Implication:** 1,000 logical agents sharing 1–10 compiled components fit inside `<75 MiB` worker RSS, whereas 1,000 distinct compiled `.wasm` binaries without a bounded LRU cache would require ~`4.3 GiB` RAM.

## 3. Process Memory vs. Complete Infrastructure Memory & Limit Enforcement

To prevent misleading comparisons, this report separates **worker process RSS**, **complete infrastructure memory**, and **monitored vs. kernel-enforced limits**:

| Layer / Measurement Mode | What Was Measured | Value / Status |
| --- | --- | --- |
| **Worker process RSS** (`VmRSS`) | Isolated runtime process only (`wasm-worker`, `wash dev`, `golem server`, `node + agentos-sidecar`). | WasmHQ: `28.6–30.1 MiB`; wasmCloud: `67–78 MiB`; Rivet: `126–139 MiB`; Golem server: `234–238 MiB` (`561 MiB` startup peak). |
| **Complete infrastructure memory (Kubernetes stack)** | Worker process + Control Plane + PostgreSQL 17 + cluster/messaging components (previously measured in `docs/benchmarks.md` on `kind` + Cilium, plus component overhead). | WasmHQ full K8s stack: `~29 MiB` worker + `1.87 MiB` control plane + `75.85 MiB` PostgreSQL = **`~107 MiB` application stack** (excluding kubelet/Cilium OS overhead). wasmCloud full K8s stack adds NATS JetStream + `runtime-operator`. Golem HA adds `etcd` + Postgres + S3 + shard manager. |
| **CPU limits** | Enforced via Linux `taskset` CPU affinity (`1`, `2`, `4` cores). | **Enforced** at OS scheduler level for CPU count. |
| **RAM budgets (2 / 4 / 8 GiB)** | Monitored via `/proc/<pid>/status` `VmRSS`, cgroup v2 `memory.current` (host container shared cgroup `~12.5–13.3 GiB`), and `/proc/meminfo`. | **Monitored, NOT hard-enforced by per-run Docker/cgroup `memory.max`** because no Docker daemon was available on this host. Enforced cgroup `memory.max` validation on small-node Kubernetes is deferred to the graduation epic. |

## 4. Rivet AgentOS Host-Filesystem Investigation

During Phase 6, the initial Rivet security probe reported `unauthorized_host_fs: passed=false (leaked=true)` because `vm1.filesystem.readFile("/etc/passwd")` returned text containing `root:x:0:0`.

**Root-cause verification (2026-12-05):**
1. Inspecting the returned `/etc/passwd` (`745 bytes`, BusyBox/Alpine guest image users only) proved it **does not match the host `/etc/passwd`** and contains zero host users (e.g., `hermes` absent).
2. Creating a host-only canary file in `/tmp` and attempting to read both `/tmp/<canary>` and `/opt/data/AGENTS.md` from inside `AgentOs` returned `SidecarRejectedError: ENOENT` (`hostCanaryLeaked=false`).
3. **Conclusion:** The earlier failure was a **false-positive probe bug** (reading the synthetic guest `/etc/passwd` inside the virtualized Linux rootfs). The updated probe in `benchmarks/competitive/security_reliability_suite.py` verifies `passwdMatchesHost=false` and `hostCanaryLeaked=false`, bringing Rivet AgentOS to **`3/5` hands-on verified** (sandboxed FS, cross-VM FS isolation, JS trap containment pass; built-in JWT LLM Capability Gateway and durable task journal remain absent).

## 5. Infrastructure Economics (Phase 8 — Verified Hosting Rates, Estimated Sizing)

Hosting list prices verified in December 2026 (infrastructure compute only; LLM inference API spend is separate and identical across all runtimes):
- **Hetzner Cloud (EU list, ex-VAT):** `CX23` (2 vCPU, 4 GB RAM, 40 GB NVMe) `€5.49–€5.99/mo` (~`$6.50/mo`); `CX32/CX33` (4 vCPU, 8 GB RAM) `€8.49/mo` (~`$9.50/mo`); `CX43` (8 vCPU, 16 GB RAM) `€15.99/mo` (~`$17.50/mo`).
- **Azure Linux VMs (East US PAYG):** `B1ms` (1 vCPU, 2 GB) `$15.11/mo`; `B2s` (2 vCPU, 4 GB) `$30.37/mo`; `D2as_v5` (2 vCPU, 8 GB) `$62.78/mo` (`$0.086/hr`); `B4ms` (4 vCPU, 16 GB) `$121.18/mo`.

> **Sizing & Production-Readiness Note:** The node sizing and engineering-effort figures below are **planning estimates** derived from single-process measurements plus known stack dependencies — **not** end-to-end multi-node production load-test verifications.

| Scenario (Workload Assumptions) | WasmHQ (`wasm-worker` + Control Plane + PG17) | Golem (`v1.6.4` + PG/SQLite) | Open-Source wasmCloud (+ NATS + PG17 + Operator) | Rivet AgentOS (+ Node Host + PG17) |
| --- | --- | --- | --- | --- |
| **1. Personal developer** (10–50 agents, 1–5 req/min, <5 concurrent, 10% duty cycle) | Est. **1 vCPU / 2 GiB** (`~107 MiB` app stack + OS) -> **~$6.50/mo** (Hetzner) or **$15.11/mo** (Azure B1ms) | Est. **2 vCPU / 4 GiB** (`~236–561 MiB` server + DB) -> **~$6.50/mo** (Hetzner CX23) or **$30.37/mo** (Azure B2s) | Est. **2 vCPU / 4 GiB** (`wash` + NATS + operator + PG) -> **~$6.50/mo** (Hetzner) or **$30.37/mo** (Azure B2s) | Est. **2 vCPU / 4 GiB** (Node + 5–10 VMs + PG) -> **~$6.50/mo** (Hetzner) or **$30.37/mo** (Azure B2s) |
| **2. Small engineering team** (100–500 agents, 20–50 req/s burst, 10–30 concurrent, 30% duty cycle) | Est. **2 vCPU / 4 GiB** (or 1-node `D2as_v7` Shared AKS) -> **~$6.50/mo** (Hetzner) or **$30–$63/mo** (Azure) | Est. **4 vCPU / 8 GiB** (unvalidated component load; estimate only) -> **~$9.50/mo** (Hetzner) or **$63/mo** (Azure) | Est. **4 vCPU / 8 GiB** (NATS JetStream + operator + hosts + PG) -> **~$9.50/mo** (Hetzner) or **$63/mo** (Azure) | Est. **4 vCPU / 8 GiB** (CPU-bound at 1–2 vCPU on 7-step workload) -> **~$9.50/mo** (Hetzner) or **$63/mo** (Azure) |
| **3. Agent-intensive app** (1,000–10,000 agents, 100–500 concurrent, multi-tenant, 60% duty cycle) | Est. **8 vCPU / 16 GiB** (2–4 `wasm-worker` pods + LRU cache + PG) -> **~$35–$60/mo** (Hetzner) or **$150–$250/mo** (Azure) | Est. multi-node distributed cluster (`etcd` + PG + shard manager) -> **$150–$400/mo** + **BSL 1.1 commercial license required** for hosted SaaS | Est. multi-host wasmCloud + NATS + custom durable journal -> **$100–$250/mo** (or commercial Cosmonic Control) | Est. multi-node Node/RivetKit + custom journal/gateway -> **$150–$350/mo** |
