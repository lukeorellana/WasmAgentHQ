# Wasm and Rust container benchmark results

**Status:** live isolated cluster benchmarks measured on 2026-12-01 (GitHub Actions run `46716926821`, commit `b9371a04a7b4821837160ddb6d6c1f10d65bea30`) on an isolated non-Azure `kind` + Cilium + SpinKube cluster with zero cloud cluster writes.

For Phase 2 node sizing, the developer-facing [Sizing Guide](sizing-guide.md)
separates worker HTTP latency, durable task recovery, application-stack memory,
and full-node Kubernetes/Cilium/containerd/page-cache overhead.

Raw measurements are committed alongside this document:
- [Isolated kind cluster JSON receipt](../benchmarks/results/isolated-kind-2026-12-01.json)
- [Isolated kind cluster CSV receipt](../benchmarks/results/isolated-kind-2026-12-01.csv)
- [Phase 2 2 GiB node receipt](evidence/k8s-small-node-v2-small-2g.json) (GitHub Actions run [`47713419589`](https://github.com/lukeorellana/WasmAgentHQ/actions/runs/47713419589))
- [Phase 2 4 GiB node receipt](evidence/k8s-small-node-v2-small-4g.json) (GitHub Actions run [`47713421829`](https://github.com/lukeorellana/WasmAgentHQ/actions/runs/47713421829))
- [Phase 2 8 GiB node receipt](evidence/k8s-small-node-v2-medium-8g.json) (GitHub Actions run [`47713424044`](https://github.com/lukeorellana/WasmAgentHQ/actions/runs/47713424044))

The native HTTP baseline (`benchmarks/rust-container-agent`) reuses `crates/agent`'s core and `crates/protocol`. Both variants serve `POST /v1/invoke` and `GET /healthz`; the native baseline also accepts `POST /` as an alias. Capability calls use the gateway, not provider credentials in the agent. Because the native baseline includes its own HTTP server and Linux container runtime stack while `wasm_spin` executes inside the SpinKube `wasmtime-spin-v2` shim, these are identical-protocol comparisons across different runtime stacks.

## Environment and cluster specification

- **Date:** 2026-12-01 (workflow `isolated-benchmarks.yml`, run `46716926821`)
- **Source commit:** `b9371a04a7b4821837160ddb6d6c1f10d65bea30`
- **Host hardware:** AMD EPYC 9V74 80-Core Processor, 2 logical CPUs visible, 8,317,022,208 bytes RAM (~7.75 GiB), Linux `x86_64` kernel `7.0.0-1020-azure` (GitHub-hosted `ubuntu-latest` runner; zero Azure cloud credentials or AKS access)
- **Isolated cluster:** `kind v0.24.0` (`go1.22.6 linux/amd64`), Kubernetes `v1.30.4`, Cilium `1.16.6`, SpinKube `spin-operator-0.6.1`
- **Cold-start sample count:** 10 iterations per variant

## Fixed system overhead (measured separately)

Fixed platform components run regardless of agent count. On small deployments (1 to 5 agents), these shared services dominate total memory footprint.

| Fixed platform component | Memory (`cgroup v2 memory.current`) | CPU (cores) |
| --- | ---: | ---: |
| Control Plane | 1.87 MiB (1,957,888 B) | 0.0017 |
| Durable PostgreSQL | 75.85 MiB (79,532,032 B) | 0.0447 |
| SpinKube (operator + runtime-class-manager) | 27.03 MiB (28,344,320 B) | 0.0026 |
| **Total fixed platform overhead** | **104.75 MiB (109,834,240 B)** | **0.0490** |

PostgreSQL pod restart recovery (preserving durable database state): **2,434.8 ms** (~2.43 s).

## Per-agent marginal comparison (`wasm_spin` vs `rust_container`)

| Metric | `wasm_spin` (SpinKube Wasm) | `rust_container` (Native Rust container) |
| --- | ---: | ---: |
| OCI artifact size (manifest + compressed config & layers) | **458.2 KiB** (469,158 B) | 32.47 MiB (34,045,676 B) |
| Cold start p50 (scale 0→1 to first HTTP 200) | 2,369.7 ms | **1,982.0 ms** |
| Cold start p95 | 2,839.0 ms | **2,735.5 ms** |
| Cold start p99 | **2,906.5 ms** | 2,989.0 ms |
| Idle memory (`cgroup v2 memory.current`) | 5.36 MiB (5,615,616 B) | **0.54 MiB** (569,344 B) |
| Active memory under 4-worker load (`memory.current`) | 11.01 MiB (11,542,528 B) | **1.19 MiB** (1,249,280 B) |
| Sustained throughput (10 s, 4 workers, no gateway calls) | 597.9 req/s | **6,249.8 req/s** |
| Max density tested (bounded cap = 10 replicas) | 10 / 10 Ready | 10 / 10 Ready |
| Agent pod restart recovery (`delete pod` → HTTP 200) | **1,386.7 ms** | 2,332.4 ms |

## Honest trade-offs (where Wasm wins and where native Rust wins)

1. **Where `wasm_spin` wins:**
   - **72.6× smaller OCI artifact:** 458 KiB vs 32.5 MiB (`debian:bookworm-slim` + native binary), which cuts registry storage and cold-image pull time on fresh nodes.
   - **Faster pod restart recovery:** 1.39 s vs 2.33 s in this run.
   - **Capability-based Wasm sandbox:** Wasm components cannot open raw sockets or read host files outside declared WASI capabilities, providing defense-in-depth alongside Cilium network policies.
2. **Where `rust_container` wins:**
   - **10.5× higher sustained request throughput:** 6,249.8 req/s vs 597.9 req/s on pure in-process coordinator invocations with 4 concurrent workers.
   - **~9× lower per-pod memory (`memory.current`):** 0.54 MiB idle / 1.19 MiB active vs 5.36 MiB idle / 11.01 MiB active, because each SpinKube pod carries the Wasmtime/Spin shim runtime overhead while the native Rust binary runs directly.
   - **Slightly faster p50 cold start:** 1.98 s vs 2.37 s (both are dominated by Kubernetes scheduling and readiness-probe polling on a 2-vCPU node).
3. **Where fixed platform overhead dominates:**
   - Control Plane (1.87 MiB), durable PostgreSQL (75.85 MiB), and SpinKube (27.03 MiB) total **104.75 MiB** before running a single agent.
   - At 1 to 5 active agents, fixed platform memory is **1.90× to 9.52×** total `wasm_spin` active memory and **17.58× to 87.92×** total `rust_container` active memory (and up to **192.91×** for 1 idle `rust_container` agent). Choose WasmAgentHQ for durable task state, credential-free agent isolation, and portable Kubernetes governance—not to save RAM on a 1-agent deployment.

## Local artifact observation (raw compiled files)

Measured on 2026-11-29 with Linux x86_64, kernel `6.8.0-149-generic`, AMD EPYC 9354P, 4 visible logical CPUs, 16,769,028,096 bytes RAM, rustc 1.98.1 and cargo 1.98.1 (uncommitted worktree based on `1a0d524a9474e71401d9d605b3e1064c06d0dceb`).

| Release build artifact | Bytes | SHA-256 |
| --- | ---: | --- |
| Wasm `wasm32-wasip1` module | 544,851 | `702bb9f3379a0a276a9f2e4e655f71861f222fb91f4626cec02bd1e4388ab9e9` |
| Native Linux executable | 5,820,672 | `e0b9ee1f1df560d254a0cd493599cd9e7bf7a7bcff64fd13f019a4100e62cfd5` |

## Reproducing the measurements

1. **Isolated cluster benchmark (manual GitHub Actions workflow, zero cloud writes):**
   Trigger `.github/workflows/isolated-benchmarks.yml` via `workflow_dispatch` on `main`, or run locally against an isolated `kind` cluster:
   ```sh
   python3 -B scripts/run-kind-benchmarks.py --execute --out-dir /tmp/wasmagenthq-benchmarks --samples 10
   ```
   `scripts/run-benchmarks.py --execute` enforces a strict parsed-YAML kubeconfig allowlist (`current-context` must start with `kind-`, every cluster server must be loopback `127.0.0.1`/`localhost`/`[::1]`, and `exec`/`auth-provider` entries are rejected). It refuses any cloud or production cluster before touching Kubernetes.
2. **Offline local artifact size comparison:**
   ```sh
   python3 -B scripts/run-benchmarks.py --local-artifact-compare --out /tmp/wasmagenthq-artifacts.json
   ```
3. **Offline methodology plan:**
   ```sh
   python3 -B scripts/run-benchmarks.py --plan-only
   ```
