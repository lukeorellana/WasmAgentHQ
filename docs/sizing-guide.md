# Sizing Guide: Phase 2 benchmark report

This guide separates the application stack from the full Kubernetes node. It
is based on the Phase 2 `k8s-small-node-v2` 15-minute matrix, measured on
isolated `kind` nodes with Cilium on GitHub-hosted Ubuntu runners.
These are single-node measurements, not production certification or permission
to deploy, activate services, or add nodes.

## Phase 2 measured results

The same 15-minute benchmark was run at three Docker/`kind` node memory
caps. GitHub Actions receipts and run IDs are:

| Node profile | GitHub Actions run | Raw receipt |
| --- | --- | --- |
| `small-2g` — 2 GiB | [`47713419589`](https://github.com/lukeorellana/WasmAgentHQ/actions/runs/47713419589) | [`k8s-small-node-v2-small-2g.json`](evidence/k8s-small-node-v2-small-2g.json) |
| `small-4g` — 4 GiB | [`47713421829`](https://github.com/lukeorellana/WasmAgentHQ/actions/runs/47713421829) | [`k8s-small-node-v2-small-4g.json`](evidence/k8s-small-node-v2-small-4g.json) |
| `medium-8g` — 8 GiB | [`47713424044`](https://github.com/lukeorellana/WasmAgentHQ/actions/runs/47713424044) | [`k8s-small-node-v2-medium-8g.json`](evidence/k8s-small-node-v2-medium-8g.json) |

### Worker HTTP invocations

Each profile ran c10, c50, and c100 worker HTTP load for approximately 15
minutes overall. Latencies and throughput are measured results, not targets.
The 900-second load budget was split into c10 for 360 seconds, c50 for
315 seconds, and c100 for 225 seconds; it was not 15 minutes per concurrency.
The driver sends synthetic coordinator `POST /v1/invoke` requests directly to
the shared worker. These RPS figures are **not end-to-end durable task
throughput**, model-provider throughput, or a count of independent agents.

| Profile | Concurrency | Duration | Completed | RPS | p50 | p95 | p99 | Errors | OOMKills |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `small-2g` | c10 | 360.03 s | 69,890 | 194.13 | 39.513 ms | 65.327 ms | 86.321 ms | 0 (0.0%) | 0 |
| `small-2g` | c50 | 315.07 s | 51,850 | 164.57 | 202.325 ms | 413.047 ms | 988.626 ms | 0 (0.0%) | 0 |
| `small-2g` | c100 | 225.09 s | 21,600 | 95.96 | 546.193 ms | **2665.580 ms** | 6386.041 ms | 0 (0.0%) | 0 |
| `small-4g` | c10 | 360.02 s | 145,380 | 403.82 | 17.920 ms | 33.724 ms | 47.075 ms | 0 (0.0%) | 0 |
| `small-4g` | c50 | 315.06 s | 143,850 | 456.58 | 75.884 ms | 128.170 ms | 166.163 ms | 0 (0.0%) | 0 |
| `small-4g` | c100 | 225.06 s | 103,500 | 459.87 | 146.846 ms | 241.632 ms | 306.179 ms | 0 (0.0%) | 0 |
| `medium-8g` | c10 | 360.03 s | 102,940 | 285.92 | 26.760 ms | 44.182 ms | 56.609 ms | 0 (0.0%) | 0 |
| `medium-8g` | c50 | 315.04 s | 102,100 | 324.09 | 112.801 ms | 173.760 ms | 207.988 ms | 0 (0.0%) | 0 |
| `medium-8g` | c100 | 225.34 s | 74,700 | 331.49 | 216.363 ms | 323.472 ms | 388.930 ms | 0 (0.0%) | 0 |

There were no HTTP errors and no backpressure `429`/`503` responses in any
phase. The 2 GiB profile nevertheless showed severe tail-latency degradation
at c100, where the p95 reached **2665.580 ms**.

### End-to-end durable tasks

The separate mid-flight kill probe recorded recovery, registration
reconciliation, checkpoint preservation, and stale-attempt fencing in each
profile. It is one diagnostic recovery observation per profile, not a durable
task latency distribution.

| Profile | Recovered | Mid-flight kill total | Rollout phase | Registration reconciled | Checkpoint preserved | Resume HTTP | Complete HTTP | Stale duplicate commit |
| --- | --- | ---: | ---: | --- | --- | --- | --- | --- |
| `small-2g` | Yes | **21,600.44 ms** (21.6 s) | 4394.59 ms | Yes | Yes | 200 | 200 | **409**, zero duplicate effects |
| `small-4g` | Yes | **991.74 ms** (0.99 s) | 275.11 ms | Yes | Yes | 200 | 200 | **409**, zero duplicate effects |
| `medium-8g` | Yes | **2721.41 ms** (2.72 s) | 1490.66 ms | Yes | Yes | 200 | 200 | **409**, zero duplicate effects |

The 409 stale-attempt duplicate commit is a positive fence result: the stale
commit is rejected without a second committed effect.
This journal commit fence does not establish exactly-once external side effects.

## Memory: application stack vs. full node

### Application stack

The application stack is the shared Wasm worker, control plane, and
PostgreSQL. It consumed approximately **90-105 MiB at peak** across the three
profiles; this is not the memory use of the entire Kubernetes node.

| Profile | Worker RSS idle | Worker RSS peak | Worker RSS steady | Worker cgroup | Control-plane cgroup | PostgreSQL cgroup | Complete-stack cgroup idle/peak/steady |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `small-2g` | 24.176 MiB | 26.477 MiB | 24.840 MiB | 25.852 MiB | 10.773 MiB | 55.359 MiB | 94.594 / **97.344** / 78.324 MiB |
| `small-4g` | 23.664 MiB | 37.480 MiB | 31.301 MiB | 11.098 MiB | 10.793 MiB | 74.496 MiB | 97.734 / **104.723** / 91.531 MiB |
| `medium-8g` | 23.797 MiB | 40.207 MiB | 39.254 MiB | 10.641 MiB | 3.191 MiB | 74.781 MiB | 87.707 / **103.867** / 94.477 MiB |

Complete-stack cgroup values are the continuous-telemetry idle/peak/steady
samples. The worker RSS is process RSS, while the three application component
columns are the receipt's `pods` cgroup `memory.current` snapshots, not component
peaks. Those snapshots need not sum to the separately sampled stack peak or idle
value. Cgroup current and RSS are not substitutes for one another.

The enforced container limits also differed by profile:

| Profile | `wasm-worker` limit | `control-plane` limit | `postgresql` limit |
| --- | ---: | ---: | ---: |
| `small-2g` | 256 MiB | 128 MiB | 512 MiB |
| `small-4g` | 512 MiB | 256 MiB | 1024 MiB |
| `medium-8g` | 1024 MiB | 512 MiB | 2048 MiB |

Thus the 8 GiB receipt does not independently validate the recommended smaller
container limits; the 4 GiB receipt used those limits.

### Full-node Kubernetes, Cilium, containerd, and page cache

The Docker/`kind` node cgroup includes the Linux page cache. It is therefore
the meaningful full-node number, not application RSS alone.

| Profile | Peak full-node cgroup | Steady overhead beyond application stack | Idle full-node cgroup | Interpretation |
| --- | ---: | ---: | ---: | --- |
| `small-2g` | **2.000 GiB** (2147483648 B) | ~1969.574 MiB | 2042.234 MiB (1.994 GiB) | `kind`, Cilium, Kubernetes/container runtime, and cache pressure saturate the 2 GiB cap |
| `small-4g` | **4.000 GiB** (4294905856 B) | ~3999.059 MiB | 2846.242 MiB (2.780 GiB) | Full node cgroup including Linux page cache nearly reaches the 4 GiB cap |
| `medium-8g` | **4.091 GiB** (4392386560 B) | ~4094.430 MiB | 2908.156 MiB (2.840 GiB) | Full node cgroup including Linux page cache peaks below the 8 GiB cap |

Use the raw bytes for exact comparisons: 1 MiB = 1,048,576 B and
1 GiB = 1,073,741,824 B. The informal **~4.1-4.2 GiB** full-node description
should not be read as an exact conversion: the 4 GiB and 8 GiB receipts contain
4095.941 MiB and 4188.906 MiB respectively, or **4.000 GiB and 4.091 GiB**
rounded to three decimal places. The 4 GiB node cannot exceed its enforced
4 GiB cap.

The overhead column is the sampler's **steady** node cgroup minus the
contemporaneous application stack, not peak node minus peak application
memory. It includes Kubernetes, Cilium, containerd, other node processes,
and Linux page cache; the receipt does not separately quantify each component
or reclaimable cache. It is not an irreducible Kubernetes memory requirement.
Kubernetes reported roughly 7.75 GiB allocatable in all profiles; the enforced
Docker node cgroup limit, not that host-derived value, defines each budget.

## The 2 GiB boundary

The 2 GiB result is usable only as a low-concurrency boundary:

- It had **zero HTTP errors**, zero `429`/`503` responses, and
  **zero OOMKills**.
- c10 remained functional, with c10 p95 65.327 ms, but c50 and c100 latency
  rose sharply and c100 p95 reached **2665.580 ms**.
- Mid-flight durable recovery took **21.6 s**, versus **0.99 s** on 4 GiB.
- The `kind` node plus Cilium control plane, Kubernetes/container runtime
  overhead, and Linux page-cache pressure saturated the 2 GiB node cgroup.

### Minimum viable node (single-node dev/test)

**4 GiB RAM with 2 vCPU** for a
full single-node cluster running the Kubernetes control plane, Cilium,
PostgreSQL, the control plane, and the shared Wasmtime worker.

### Recommended starting configuration

**4 GiB-8 GiB RAM with 2+ vCPU**, with container limits
**`wasm-worker: 512 MiB`**, **`control-plane: 256 MiB`**, and
**`postgresql: 1024 MiB`**. Treat the 4 GiB profile as the minimum recommended
tested configuration and provision headroom for real workloads.
These limits are upper bounds, not reservations or measured consumption; leave
room for the Kubernetes control plane, Cilium, containerd, and cache.

Do not recommend 2 GiB for production. The 2 GiB node works at c10 with
high tail-latency risk under memory pressure, but it does not demonstrate
production headroom.

## Measured Results vs. Estimates vs. Unvalidated Assumptions

| Class | Statement |
| --- | --- |
| **Measured** | The three GitHub Actions receipts contain c10/c50/c100 HTTP latency and RPS, 15-minute aggregate phases, application and node cgroup memory, OOMKill count, durable kill recovery, reconciliation, checkpoint, and stale-attempt 409 behavior. |
| **Measured** | All three profiles had zero worker HTTP errors and zero OOMKills. The 2 GiB profile saturated the node cgroup and had 2665.580 ms c100 p95. |
| **Measured** | The 4 GiB profile recovered the durable task in 991.74 ms; 2 GiB took 21600.44 ms; 8 GiB took 2721.41 ms. |
| **Measured** | Node cgroup peaks were 2147483648 B, 4294905856 B, and 4392386560 B, including page cache; these are distinct from the 97.344-104.723 MiB application peaks. |
| **Estimate** | 4 GiB RAM with 2 vCPU is the minimum dev/test starting point for the full single-node stack, with 4-8 GiB and 2+ vCPU recommended for initial headroom. |
| **Estimate** | Container limits of 512 MiB for the worker, 256 MiB for the control plane, and 1024 MiB for PostgreSQL are a conservative starting profile, but not a universal production sizing rule. |
| **Estimate / interpretation** | Saturation and high latency on 2 GiB are consistent with memory/page-cache pressure; the receipts do not isolate a causal CPU, I/O, or cache breakdown. |
| **Unvalidated assumption** | A 15-minute run predicts every workload, host kernel, Kubernetes distribution, Cilium version, or I/O pattern. |
| **Unvalidated assumption** | 4 GiB or 8 GiB node budgets imply a production latency, availability, concurrency, or durability SLA; none was established here. |
| **Unvalidated assumption** | Different cloud, bare-metal, or virtualized hosts have the same Linux page-cache or container-runtime overhead. |
| **Unvalidated assumption** | The Phase 2 runner is representative of every regional, tenant, or provider cost model. |

## Known bottlenecks and workload guidance

The observed boundary is node-memory saturation with tail-latency amplification,
not OOMKill events. Memory/page-cache pressure is the sizing interpretation;
the receipts do not contain causal performance profiling:

- On 2 GiB, the node cgroup saturates, including the Linux page cache.
  c100 becomes the failing boundary for tail latency.
- Application memory is small relative to full-node overhead. Planning only
  from worker RSS or pod limits omits the Kubernetes control plane, Cilium,
  containerd, and page cache.
- The 8 GiB profile had more worker RSS and overhead than the 4 GiB profile
  but did not improve 15-minute tail latency or throughput linearly.
  Each profile is a separate runner observation with different pod limits,
  not a controlled RAM-only comparison or a multi-run confidence interval.
- The 4 GiB profile provides the strongest measured 15-minute point in this
  matrix, but the 8 GiB profile has additional unmeasured cache/headroom.

Recommended workloads:

- **Single-node dev/test:** use 4 GiB RAM and 2 vCPU, light to moderate
  concurrency, and measured durable recovery.
- **Initial shared test or review workload:** use 4-8 GiB RAM and 2+ vCPU
  with the recommended container limits.
- **Low-concurrency c10 only:** 2 GiB can demonstrate the stack, but use it
  only as an educational or low-load boundary, not for production.
- **c50/c100 or tail-sensitive workloads:** start at 4 GiB or more and
  benchmark your workload rather than extrapolating from this synthetic HTTP
  matrix.

## Exact reproduction

The following commands reproduce the workflow inputs on `main`; they are
instructions, not workflows executed as part of this documentation change.
Live execution provisions infrastructure and runs disruptive recovery probes;
obtain the separate authorization required by
[development coordination](development-coordination.md) before dispatching:

```sh
gh workflow run k8s-small-node-validation.yml --repo lukeorellana/WasmAgentHQ --ref main -f mode=live -f budget=small-2g -f duration_seconds=900
gh workflow run k8s-small-node-validation.yml --repo lukeorellana/WasmAgentHQ --ref main -f mode=live -f budget=small-4g -f duration_seconds=900
gh workflow run k8s-small-node-validation.yml --repo lukeorellana/WasmAgentHQ --ref main -f mode=live -f budget=medium-8g -f duration_seconds=900
```

For a plan-only render without live provisioning:

```sh
gh workflow run k8s-small-node-validation.yml --ref main \
  --repo lukeorellana/WasmAgentHQ \
  -f mode=plan -f budget=small-4g -f duration_seconds=900
```

The workflow provisions and tears down an isolated `kind` + Cilium cluster.
It uploads the generated plan and live receipt as workflow artifacts named
`k8s-small-node-validation-<budget>`. For a historical source replay,
retrieve the corresponding run's `headSha` (repeat for each run in the
provenance table):

```sh
gh run view 47713421829 --repo lukeorellana/WasmAgentHQ --json headSha --jq .headSha
```

The raw JSON does not embed the source SHA; the run link is the source provenance
reference. Use `--ref <branch-or-tag>` pointing to that SHA rather than moving
`main`; publishing such a ref requires separate source-write authorization.
Hosted runner images and unpinned tooling can still differ between runs.
Retain the new run ID, source SHA, plan, and `receipt.json`.
To inspect the original artifacts without overwriting committed evidence:

```sh
gh run download 47713419589 --repo lukeorellana/WasmAgentHQ --name k8s-small-node-validation-small-2g --dir benchmarks/reproductions/47713419589
gh run download 47713421829 --repo lukeorellana/WasmAgentHQ --name k8s-small-node-validation-small-4g --dir benchmarks/reproductions/47713421829
gh run download 47713424044 --repo lukeorellana/WasmAgentHQ --name k8s-small-node-validation-medium-8g --dir benchmarks/reproductions/47713424044
```

## Cost claims

No cloud cost savings are claimed. This matrix is isolated `kind` infrastructure
on a GitHub-hosted runner and has no comparable cloud baseline for CPU,
memory, storage, bandwidth, regional, or total-cost-of-ownership comparison.
Do not infer a cost reduction or a cost multiplier from these receipts without
a comparable baseline.
