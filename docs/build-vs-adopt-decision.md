# Build vs. Adopt Architecture & Product Decision (Phases 9–10)

**Beads decision gate:** `wasm-i4c.8.7` (epic `wasm-i4c.8`)  
**Decision Status:** **APPROVED BY LUKE (2026-12-05) — Modified Option D with Option C's Runtime Adapter Boundary**

## 1. Approved Strategic Direction

- **Primary Product:** **CallAgent** is the primary user-facing product.
- **Default Execution Engine:** **WasmAgentHQ** (`crates/control-plane` + `crates/wasm-worker`) serves as CallAgent's default self-hosted agent execution infrastructure.
- **Open-Source Release Retained:** Do **not** abandon the WasmAgentHQ open-source release. Keep it independently consumable, lightweight, and well documented, while letting **CallAgent's real requirements** drive its roadmap rather than speculative infrastructure features.
- **Runtime Adapter Boundary Preserved:** Keep the `RuntimeBackendAdapter` seam (`benchmarks/competitive/callagent-poc/client.py` / `@wasmagenthq/client`) intact, but **defer** implementing additional backends (Golem, wasmCloud, Rivet AgentOS) until a concrete CallAgent requirement justifies one.

## 2. Feasibility Gates (Non-Compensable)

| Gate | WasmAgentHQ (`wasm-worker`) | Golem (`v1.6.4`) | Open-Source wasmCloud (`v2.13.1`) | Rivet AgentOS (`v0.5.0-rc.6`) |
| --- | --- | --- | --- | --- |
| Self-hostable with zero paid subscription | **PASS** | **PASS** (single-node / K8s) | **PASS** (Cosmonic Control excluded) | **PASS** |
| OSI open-source license for hosted SaaS | **PASS** (Apache-2.0) | **FAIL** (BSL 1.1 blocks hosted developer platform; PASS for internal CallAgent) | **PASS** (Apache-2.0) | **PASS** (Apache-2.0) |
| Runtime-enforced Wasm sandbox isolation | **PASS** (HV: 6/6) | **PASS** (SV: Wasm VM + cards) | **PASS** (SV: deny-by-default WIT) | **PASS** (HV: virtualized FS verified isolated from host canary, cross-VM FS + JS trap pass) |
| Built-in durable execution + recovery | **PASS** (PostgreSQL journal + attempt fence) | **PASS** (oplog replay) | **FAIL** (stateless; external journal required) | **FAIL** (durable FS only; external journal required) |

## 3. Corrected Weighted Competitive Scorecard (0–10 Scale)

Score anchors: `0–2` = unsupported/blocker, `3–4` = heavy custom work required, `5–6` = partial/adequate with caveats, `7–8` = strong verified capability, `9–10` = best-in-class hands-on verified. Evidence classes: **HV** = hands-on verified, **SV** = source-code verified, **UV** = unvalidated / estimate.

> **Corrections applied (2026-12-05):**
> 1. Arithmetic verified exact to 3 decimal places (`sum(weight * score)`).
> 2. Golem resource efficiency marked **UV** (`component_deployed=false`; only server boot/idle RSS was measured).
> 3. Rivet security score updated from `6.0` to `7.0` after root-cause verification proved its virtualized `/etc/passwd` was a synthetic guest file and host canary files returned `ENOENT` (`3/5` HV).
> 4. Engineering effort to production explicitly marked **Estimate (UV)** for all candidates.

| Criterion | Weight | WasmAgentHQ | Golem (`v1.6.4`) | Open-Source wasmCloud | Rivet AgentOS |
| --- | ---: | ---: | ---: | ---: | ---: |
| Resource efficiency | 15% | **9.0** (HV: 28.6 MiB worker RSS @ 1k agents, 198 req/s) | 5.0 (UV: 236 MiB server RSS; `component_deployed=false`) | 7.5 (HV: 67–78 MiB `wash` RSS, +NATS on K8s) | 5.0 (HV: 126–139 MiB RSS, 15–44 req/s) |
| Security & sandbox isolation | 15% | **9.0** (HV: 6/6 fault suite + JWT gateway) | 7.5 (SV: Wasm VM + cards; no LLM gateway) | 7.5 (SV: deny-by-default WIT; no LLM gateway) | 7.0 (HV: 3/5; virtualized FS verified isolated, no LLM gateway) |
| Durable execution & recovery | 15% | 8.0 (HV: PG journal + attempt fence + resume) | **9.5** (SV: native oplog replay + promises) | 3.5 (SV: stateless; must build externally) | 4.5 (HV: durable FS, no task journal) |
| CallAgent integration suitability | 15% | **9.0** (HV/SV: `@wasmagenthq/client`, SSE, spend caps; E2E in next epic) | 6.5 (SV: strong promises, needs gateway/bridge) | 4.5 (SV: heavy custom glue without Cosmonic Control) | 5.0 (HV: strong code-sandbox, weak task control plane) |
| Developer experience | 10% | 6.5 (HV: custom WIT + Rust/TS; small ecosystem) | **8.5** (HV: `golem new` templates, multi-lang) | 7.5 (HV: `wash` CLI + `cosmonic:agent` WIT) | 8.0 (HV: clean TypeScript SDK) |
| Installation & operational simplicity | 10% | **8.5** (HV: single binary + PG17, zero NATS) | 6.5 (HV: single-node OK, HA needs etcd+PG+S3) | 5.5 (SV: NATS + operator + TLS certs) | 7.5 (HV: npm package + native sidecar) |
| Extensibility / runtime flexibility | 5% | 7.0 (HV: SpinKube + shared Wasmtime + protocol) | 7.5 (SV: plugins, MCP, multi-language) | **9.0** (SV: CNCF WASI capability providers) | 7.5 (HV: virtualized Linux-like VM + JS/Python) |
| Licensing / commercial viability | 5% | **9.5** (SV: Apache-2.0, full ownership) | 4.0 (SV: BSL 1.1 restricts hosted platform) | 7.5 (SV: Apache-2.0 core, commercial Control) | **9.0** (SV: Apache-2.0) |
| Project maturity & maintenance | 5% | 5.5 (HV: solo/small team, pre-v0.1) | 7.5 (SV: v1.6.4, 1.5k stars, active) | **9.0** (SV: CNCF Incubating v2.13.1, 2.5k stars) | 7.0 (SV: v0.4.9/0.5-rc, 4.9k stars, pre-1.0) |
| Engineering effort to production *(Estimate)* | 5% | **8.5** (UV Est.: 1–2 wks for LRU cache + approval + E2E) | 6.0 (UV Est.: 4–6 wks gateway + bridge + component deploy) | 4.0 (UV Est.: 6–10 wks journal + gateway + plugin) | 5.0 (UV Est.: 5–8 wks journal + gateway) |
| **Exact Weighted Total** | **100%** | **8.275 (`8.28`)** | **7.025 (`7.03`)** | **6.225 (`6.23`)** | **6.200 (`6.20`)** |

## 4. Direct Answers to Proposal Questions

1. **Does WasmHQ solve an unmet problem?** Yes — in the narrow intersection of ultra-low-footprint (`~29 MiB` worker RSS, `~107 MiB` full app stack with PostgreSQL) self-hosted Wasm execution + attempt-fenced, spend-limited LLM capability mediation + durable PostgreSQL task history.
2. **Is it meaningfully simpler or cheaper?** Operationally simpler than wasmCloud (no NATS/operator) and Golem HA (no etcd/shard manager), with lower process memory than all three competitors. Raw small-VPS dollar savings are modest (`$10–$25/mo`); the larger savings are avoided integration glue.
3. **Why would developers choose it?** Most external developers will not choose a pre-v0.1 runtime over CNCF wasmCloud, Golem, or Rivet unless they specifically want a lightweight, Apache-2.0, PostgreSQL-backed agent runner with a built-in zero-key LLM Capability Gateway. Keeping WasmAgentHQ lightweight, clean, and independently consumable preserves that open-source value without chasing speculative platform features.
4. **Is a custom execution engine justified?** Yes as CallAgent's lean default engine (`crates/wasm-worker` is ~650 LOC over standard Wasmtime); no as a speculative standalone platform race against funded runtime vendors.
5. **Approved next step:** Graduate WasmAgentHQ into CallAgent's production execution engine under a new CallAgent-driven Beads epic covering bounded compiled-component caching, durable human approval/resume, real end-to-end CallAgent integration, enforced small-node Kubernetes validation, operational hardening, and lightweight open-source developer preview readiness.
