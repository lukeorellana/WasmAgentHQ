# Shared Agent Runtime POC — Benchmark Analysis & Architecture Decision

**Beads decision gate:** `wasm-i4c.7.6` (epic `wasm-i4c.7`)  
**Status:** Proposed for human decision sign-off (does not authorize production migration or v0.1 roadmap changes)

## Evidence receipts

All numbers below come directly from committed, unsmoothed raw receipts with zero cloud/AKS writes and zero external LLM API calls:

- [4-backend shared runtime JSON receipt](../benchmarks/results/shared-runtime-2026-12-03.json) (commit `ed0fbea70bf555ff747a3cb566f893d0f90406c9`, 60 samples per cell, 26 matrix rows, 0 errors)
- [4-backend shared runtime CSV receipt](../benchmarks/results/shared-runtime-2026-12-03.csv)
- [Isolated kind + Cilium baseline JSON receipt](../benchmarks/results/isolated-kind-2026-12-01.json) (workflow `isolated-benchmarks.yml`, run `46716926821`, 1-node `kind` + Cilium + SpinKube)
- Adversarial fault suite (`scripts/test-shared-worker-faults.py`, verified in CI on PR #50 and PR #51)

## 1. Side-by-side 4-backend summary

| Metric | `wasm_spin` (SpinKube pod-per-agent) | `rust_container` (Native pod-per-agent) | `rust_shared` (Shared native async Rust) | `wasm_shared` (Shared Wasmtime WIT) |
| --- | ---: | ---: | ---: | ---: |
| Artifact size | 458.2 KiB (OCI) | 32.47 MiB (OCI) | 6.01 MiB (binary) | **257.2 KiB** (`.wasm`) |
| 10-agent total active memory | 110.08 MiB | 11.91 MiB | **5.90 MiB** | 27.06 MiB |
| 100-agent feasibility (1 node) | Infeasible (>110 pod cap) | Infeasible (>110 pod cap) | **Feasible (5.96 MiB)** | **Feasible (28.52 MiB)** |
| 1,000-agent feasibility (1 node) | Infeasible (>110 pod cap) | Infeasible (>110 pod cap) | **Feasible (6.45 MiB, 6.6 KiB/agent)** | **Feasible (29.02 MiB, 29.7 KiB/agent)** |
| Warm invocation p50 (1,000 agents, c=1 / c=50) | 2,369.7 ms (cold 0→1) | 1,982.0 ms (cold 0→1) | **0.94 ms / 5.46 ms** | 1.79 ms / 6.62 ms |
| Pure runtime throughput (1,000 agents, c=50) | 597.9 req/s (c=4) | **6,249.8 req/s** (c=4) | 1,092.2 req/s | 1,080.8 req/s |
| Gateway stub 150 ms I/O concurrency (c=50, 100 agents) | — | — | 41.59 req/s (p50 173.9 ms, 10.66 MiB) | **46.88 req/s** (p50 162.7 ms, 30.86 MiB) |
| Unique compiled module cost (10 distinct modules) | Per-pod overhead | Per-pod overhead | **0 B / 1.59 ms** (static binary) | **~8.27 MiB / 401.8 ms per unique module** |
| Worker restart recovery | 1,386.7 ms | 2,332.4 ms | **60.1 ms** | 85.1 ms |
| Per-invocation fault containment (CPU loop / memory bomb / trap / host probe) | Pod-level + Wasm | Pod-level only | **No** (shared OS address space) | **Yes** (`StoreLimits` + epoch interrupt + empty WASI) |

## 2. Evaluation against POC acceptance criteria

1. **Agent density up to 1,000 logical agents:**
   - **Pod-per-agent (`wasm_spin` and `rust_container`) fails on a single Kubernetes node** at `100` and `1,000` agents because the default 110-pod kubelet ceiling (minus kube-system, Cilium, SpinKube, PostgreSQL, and control-plane pods) blocks scheduling.
   - **Shared workers break the pod ceiling cleanly:** both `wasm_shared` (29.02 MiB total, `29.7 KiB/agent`) and `rust_shared` (6.45 MiB total, `6.6 KiB/agent`) hosted `1,000` registered logical agents in a single process with zero errors.
   - **Critical caveat on unique Wasm modules:** sharing one compiled component across 1,000 logical agent identities costs ~29.7 KiB/agent, **but each unique compiled `.wasm` module adds ~8.27 MiB RSS and ~402 ms of Cranelift compile time** (`10` unique modules took `4,018 ms` and added `82.7 MiB`). At `1,000` completely distinct `.wasm` binaries, an unbounded in-memory module cache would require ~8.3 GiB RAM unless an LRU/disk precompiled cache is added.

2. **Latency and throughput:**
   - Under pure in-process invocation at 1,000 registered agents, `wasm_shared` achieves `1.79 ms` p50 at concurrency 1 and `6.62 ms` p50 (`1,080.8 req/s`) at concurrency 50 — roughly **1.8× faster throughput than `wasm_spin`** and within ~1% of `rust_shared` throughput (`1,092.2 req/s`) at concurrency 50.
   - Under realistic I/O-bound gateway calls (`150 ms` stub latency, 50 concurrent workers), network and model wait time dominates: `wasm_shared` (`46.88 req/s`, p50 `162.7 ms`) and `rust_shared` (`41.59 req/s`, p50 `173.9 ms`) perform nearly identically.

3. **Sandbox isolation and fault containment (verified by `scripts/test-shared-worker-faults.py`):**
   - `wasm_shared` contained **every** adversarial guest without crashing or degrading sibling invocations: infinite CPU loops terminated at the epoch deadline (`504`) while sibling requests returned `200`; memory bombs trapped cleanly at `StoreLimits` (`502`); `unreachable` traps returned `502`; cross-invocation state never persisted across fresh `Store`s; filesystem, environment, and raw TCP probes all failed; forged tokens were rejected by the gateway (`403`).
   - `rust_shared` passed gateway token enforcement and protocol parity, **but cannot safely interrupt a non-yielding CPU loop, trap an arbitrary heap allocation, or deny `std::fs`/`std::net` inside untrusted agent code** without process-level isolation.

4. **Fixed platform overhead and honest limits:**
   - Fixed platform components (Control Plane `1.87 MiB`, PostgreSQL `75.85 MiB`, SpinKube `27.03 MiB`) still total `104.75 MiB`. Removing SpinKube saves `27.03 MiB` of fixed operator memory and eliminates the `containerd-shim-spin` node installation requirement.
   - Deviation recorded honestly: `wasm_spin` and `rust_container` measurements in the 4-backend table come from the isolated `kind` + Cilium GitHub Actions run (`2026-12-01`, 2 vCPU), while `wasm_shared` and `rust_shared` measurements in the committed `2026-12-03` receipt ran locally on Linux `x86_64` (4 vCPU). Re-running `.github/workflows/isolated-benchmarks.yml` on `main` executes all four backends on the exact same GitHub-hosted runner for unified hardware parity.

## 3. Architecture options and data-driven recommendation

| Option | Summary | Verdict |
| --- | --- | --- |
| **A. Keep SpinKube pod-per-agent only** | Preserves current v0.1 architecture; zero new runtime code. | **Insufficient for high density:** capped below 100 agents per node and uses ~11 MiB per active agent pod. |
| **B. Adopt `rust_shared` only** | Lowest memory (`6.45 MiB` for 1,000 agents) and fastest startup. | **Unsafe for untrusted/third-party agents:** cannot contain rogue CPU loops, memory bombs, or ambient host syscalls inside one process. |
| **C. Adopt `wasm_shared` (replace SpinKube immediately)** | Solves pod ceiling, removes SpinKube node shim dependency, keeps per-invocation Wasm isolation. | **Premature before v0.1 ships:** requires bounded LRU/precompiled module caching for >50 unique `.wasm` binaries and full production hardening. |
| **D. Support multiple runtime backends (Recommended)** | Keep SpinKube intact for v0.1 Public Developer Preview (`wasm-i4c.6`); promote `wasm-worker` (`wasm_shared`) as the primary high-density backend for v0.2+ behind the control-plane dispatch seam, with a bounded LRU precompiled-module cache. | **Recommended:** lets v0.1 ship on time without churn while capturing the proven 1,000-agent density win and per-invocation Wasm fault containment for v0.2+. |

## 4. Decision required from Luke

Select one option to close `wasm-i4c.7.6` and `wasm-i4c.7`:
1. **Option D (Recommended):** Keep SpinKube for v0.1, and plan a v0.2 epic to graduate `crates/wasm-worker` (adding a bounded LRU/precompiled module cache and running `isolated-benchmarks.yml` on GitHub Actions for unified-runner receipts).
2. **Option C:** Prioritize replacing SpinKube with `wasm-worker` ahead of v0.1.
3. **Option A:** Keep SpinKube pod-per-agent and archive the shared-worker POC.
4. **Option B:** Adopt `rust_shared` for trusted-only internal agents.
