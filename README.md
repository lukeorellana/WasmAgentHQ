![WasmAgentHQ — Lightweight, durable AI agent infrastructure for Kubernetes](docs/assets/wasmagenthq-banner.svg)

# WasmAgentHQ

**Lightweight, durable AI agent infrastructure for Kubernetes.**

**WasmAgentHQ v0.1.0 is a Public Developer Preview under the Apache-2.0
license.** Interfaces and behavior may change. This is not production-ready,
not arbitrary hostile multi-tenant safe, and does not provide exactly-once
external effects. The [v0.1.0 draft release notes](docs/releases/v0.1.0-draft-release-notes.md),
[public export and security audit](docs/evidence/v0.1.0-public-export-audit.md),
and [clean-room quickstart report](docs/evidence/v0.1.0-cleanroom-quickstart-report.md)
describe the preview and its evidence. The [quickstart](docs/quickstart.md)
provides local starter instructions; live Kubernetes sizing and conformance
remain subject to the applicable operational decisions.

WasmAgentHQ addresses agent work lost on process failure and the risk of placing
provider credentials in each worker. The control plane journals tasks in
PostgreSQL and brokers explicit capabilities through a trusted gateway.

## Getting Started

Choose how you want to run WasmAgentHQ:

### Option 1 — Install on a Blank Kubernetes Cluster (Helm + `ghcr.io` v0.1.0)

Go from a blank Kubernetes cluster (`>= 1.29`, `containerd`, default `StorageClass`, and Cilium/Calico) to a running control plane, PostgreSQL 17 journal, and your first durable `WasmAgent` task using the published `v0.1.0` Helm chart and `ghcr.io` images:

- **Full copy-paste blank-cluster guide:** [From a Blank Kubernetes Cluster to Running WasmAgentHQ](docs/quickstart.md#from-a-blank-kubernetes-cluster-to-running-wasmagenthq)
- **Helm upgrades & PVC retention:** [OCI Release & Helm Install](docs/oci-release-and-install.md)
- **TypeScript client (`@wasmagenthq/client`):** [SDK Guide](packages/client/README.md)
- **Hardware sizing & 15-minute benchmarks:** [Sizing Guide](docs/sizing-guide.md) and [Benchmark Results](docs/benchmarks.md)

### Option 2 — Run the Zero-Key Starter Agent Tests (Local, Fastest)

Try the starter agents on your laptop without a cluster or paid LLM keys:

```sh
git clone https://github.com/lukeorellana/WasmAgentHQ.git
cd WasmAgentHQ
npm --prefix examples/researcher-ts ci
npm --prefix examples/researcher-ts run build
npm --prefix examples/researcher-ts test
```

### Option 3 — Start the Shared Wasmtime Worker Locally

Build the WebAssembly agent component and start the shared worker with bounded
memory caching and Prometheus `/metrics`:

```sh
cargo build --locked --manifest-path crates/agent-wit/Cargo.toml -p wasmagenthq-wit-normal-agent --target wasm32-wasip2 --release
cargo build --locked --manifest-path crates/wasm-worker/Cargo.toml --release

WORKER_BIND_ADDR=127.0.0.1:8080 \
WORKER_ADMIN_TOKEN=local-dev-admin \
WORKER_CATALOG_DIR=crates/agent-wit/target/wasm32-wasip2/release \
WORKER_MAX_CACHED_COMPONENTS=32 \
WORKER_MAX_CACHE_BYTES=134217728 \
GATEWAY_URL=http://127.0.0.1:8081 \
  crates/wasm-worker/target/release/wasmagenthq-wasm-worker
```

Then check health and metrics in a second terminal:

```sh
curl -s http://127.0.0.1:8080/healthz
curl -s http://127.0.0.1:8080/metrics
```

---

Read the [threat model](docs/threat-model.md), [API and protocol](docs/api-and-protocol.md),
[troubleshooting and recovery](docs/troubleshooting-and-recovery.md),
[CallAgent graduation roadmap](docs/callagent-graduation-roadmap.md), and
[Build vs. Adopt decision](docs/build-vs-adopt-decision.md).
See the [Sizing Guide](docs/sizing-guide.md) and
[benchmark results](docs/benchmarks.md) for measured node memory, HTTP latency,
and durable-recovery evidence. Raw Phase 2 receipts:
[2 GiB](docs/evidence/k8s-small-node-v2-small-2g.json),
[4 GiB](docs/evidence/k8s-small-node-v2-small-4g.json), and
[8 GiB](docs/evidence/k8s-small-node-v2-medium-8g.json).
See the [license](LICENSE), [security policy](SECURITY.md),
[contributing guide](CONTRIBUTING.md), and [changelog](CHANGELOG.md).

The core idea is simple:

> **Kubernetes manages the infrastructure. WebAssembly isolates the agents. WasmAgentHQ makes the work durable and orchestrates the agents.**

WasmAgentHQ is designed for teams that want to run lightweight AI agents on any Kubernetes cluster while keeping execution portable, sandboxed, observable, and independent from a single cloud or model provider.

## Why WasmAgentHQ

Most agent frameworks focus on prompts, tools, and model APIs.

WasmAgentHQ focuses on the runtime underneath them:

- run AI agents as WebAssembly components
- use Kubernetes as the native operational control plane
- keep agent tasks durable across process and controller restarts
- enforce explicit capabilities instead of relying only on prompt instructions
- allow agents to delegate work to other agents through a durable scheduler
- keep model and tool credentials outside the agent component
- support multiple execution backends over time

The framework is intentionally not tied to one cloud, one Kubernetes distribution, one LLM provider, or one WebAssembly runtime.

The merged implementation includes a durable SpinKube runtime, a capability
gateway, and opt-in provider and observability
features. The examples and future executor options below describe the broader
design, not a claim that every capability or live demo is activated.

## Execution Model

For the core agent path, Kubernetes runs **WebAssembly agents rather than traditional application containers**.

Conceptually:

```text
Kubernetes
   |
   v
WasmAgentHQ
   |
   v
Wasm runtime
   |
   v
agent.wasm
```

The agent artifact can still be distributed through an OCI registry, but the workload itself is a WebAssembly component rather than a full Linux container image.

Control-plane services such as the WasmAgentHQ operator, capability gateway, and PostgreSQL may initially run as normal Kubernetes workloads. The important design goal is that **AI agent execution is WebAssembly-native**.

## High-Level Architecture

```text
                         Kubernetes Cluster

+--------------------------------------------------------------------+
|                                                                    |
|  +-----------------------+       +-------------------------------+  |
|  | WasmAgentHQ Operator  |       | Durable State                 |  |
|  |                       |       |                               |  |
|  | watches CRDs          |<----->| PostgreSQL                    |  |
|  | reconciles agents     |       | task journal                  |  |
|  | reconciles tasks      |       | checkpoints                   |  |
|  | schedules execution   |       | results                       |  |
|  +-----------+-----------+       +-------------------------------+  |
|              |                                                     |
|              | creates / reconciles                                |
|              v                                                     |
|  +-----------------------+                                         |
|  | Wasm Runtime Adapter  |                                         |
|  | SpinKube (POC)        |                                         |
|  +-----------+-----------+                                         |
|              |                                                     |
|              v                                                     |
|  +-----------------------+       +-------------------------------+  |
|  | Wasm Agent Component  |------>| Capability Gateway            |  |
|  |                       |       |                               |  |
|  | coordinator.wasm      |       | model.invoke                  |  |
|  | researcher.wasm       |       | tool calls                    |  |
|  | reviewer.wasm         |       | delegation API                |  |
|  +-----------------------+       | memory/checkpoint API         |  |
|                                  +-------------------------------+  |
|                                                                    |
+--------------------------------------------------------------------+
```

## Kubernetes-Native API

The POC is designed around two primary custom resources.

### WasmAgent

A `WasmAgent` defines an agent type, its Wasm artifact, runtime, model profile, permissions, and limits.

Example:

```yaml
apiVersion: agents.wasmagenthq.io/v1alpha1
kind: WasmAgent
metadata:
  name: researcher
spec:
  image: ghcr.io/example/researcher:v0.1.0

  runtime:
    class: spin

  model:
    providerRef: default
    profile: reasoning

  capabilities:
    model:
      - invoke

    tools:
      - web.search
      - web.fetch

    delegation:
      allowedAgents:
        - summarizer

  limits:
    maxDurationSeconds: 120
    maxChildTasks: 4
    maxModelTokens: 50000
```

### AgentTask

An `AgentTask` represents durable work.

```yaml
apiVersion: agents.wasmagenthq.io/v1alpha1
kind: AgentTask
metadata:
  name: research-wasm-security
spec:
  agentRef:
    name: researcher

  objective: >
    Research the security benefits and limitations of using
    WebAssembly components for AI agents.
```

Suggested task states:

```text
Queued
Running
Waiting
WaitingApproval
Completed
Failed
Cancelled
```

## Application API authentication and transitions

The optional application API uses single-operator application scoping, not hostile
multi-tenancy. Configure `APP_API_CALLERS_JSON`, `APP_API_OIDC_CONFIG_JSON`, or
both. OIDC configuration supplies an issuer, audience, static public JWKS and
exact subject-to-`appId`/`allowedAgents` mappings; keys must use RS256 or ES256.
In Helm, set `appApi.oidcConfigSecretKey` to the Secret key containing that JSON.
The application API remains disabled by default.

Transitions use the task's current attempt and checkpoint version as fences.
Each supplied checkpoint advances the version once; wait and resume without a
checkpoint leave it unchanged. Waiting releases the worker lease. Resume reserves
the next attempt before dispatch, and retries with the same idempotency key and
payload return the original response. Durable human-approval transitions
(`request_approval`, `approve`, and `reject`) pause tasks in `WaitingApproval`
until an authenticated approver resumes or cancels the task. Checkpoint values
are limited to 16 KiB and become the worker checkpoint's `state`; caller payloads
remain in PostgreSQL.

## Shared Wasmtime Worker & Runtime Adapter Boundary

In addition to SpinKube, this repository includes an opt-in shared Wasmtime
worker (`crates/wasm-worker`) with a memory-aware bounded compiled-component
LRU cache (`WORKER_MAX_CACHED_COMPONENTS`, `WORKER_MAX_CACHE_BYTES`),
single-flight compilation protection, disk-backed `.cwasm` reload, and a
Prometheus `/metrics` endpoint.

`@wasmagenthq/client` exports a runtime-independent `RuntimeBackendAdapter`
interface and `WasmAgentHQAdapter` implementation (`packages/client/src/adapter.ts`).
Additional competitor backends remain intentionally deferred behind this seam
until concrete application requirements justify them.

## Durable Multi-Agent Orchestration

Agents do not directly spawn arbitrary processes or Kubernetes workloads.

Delegation goes through WasmAgentHQ:

```text
Coordinator
     |
     | delegate
     v
WasmAgentHQ Scheduler
     |
     +-- validate policy
     +-- validate capabilities
     +-- create durable child task
     |
     v
Researcher
     |
     v
result
     |
     v
Coordinator resumes
```

This makes agent-to-agent work durable, inspectable, and recoverable.

If the WasmAgentHQ controller is restarted in the middle of a workflow, task state is restored from the durable journal and work can continue.

## Capability Isolation

Agent permissions are declared explicitly.

Example:

```yaml
capabilities:
  model:
    - invoke

  tools:
    - web.search

  delegation:
    allowedAgents:
      - reviewer
```

An agent should receive capabilities such as:

```text
model.invoke
web.search
memory.read
task.delegate
```

rather than broad credentials such as:

```text
OPENAI_API_KEY
GITHUB_TOKEN
AZURE_CLIENT_SECRET
```

Provider credentials stay in trusted WasmAgentHQ control-plane components.

The goal is to make the Wasm sandbox part of the security model, not just an implementation detail.

## Runtime Strategy

The first POC uses **SpinKube** as the Kubernetes WebAssembly runtime adapter.

WasmAgentHQ should not depend permanently on SpinKube. The framework should expose an internal runtime abstraction so other backends can be added later.

Potential runtime adapters:

```text
SpinKubeRuntime
WasmCloudRuntime
WasmtimeRuntime
RunwasiRuntime
RemoteWasmRuntime
```

The user-facing `WasmAgent` API should remain stable regardless of the runtime implementation.

## Future Executor Model

WebAssembly should be the preferred execution boundary for lightweight, bounded agents, but not every workload belongs in Wasm.

The scheduler should eventually support:

```text
TaskExecutor
├── WasmExecutor
├── HermesExecutor
├── ContainerExecutor
├── KubernetesJobExecutor
├── RemoteAgentExecutor
└── HumanExecutor
```

This allows lightweight agent reasoning to stay inside Wasm while heavier jobs such as coding, unrestricted shell work, GPU workloads, or long-running development environments can use another executor without changing the durable task model.

## Minimum Viable POC

The first POC should prove the following:

1. WasmAgentHQ installs on a clean Kubernetes cluster using Helm.
2. A `WasmAgent` references an OCI-distributed WebAssembly component.
3. Kubernetes runs the agent through the Wasm runtime rather than as a traditional Linux application container.
4. An `AgentTask` invokes a Wasm agent.
5. The agent can call a model through the capability gateway without receiving provider credentials.
6. One agent can delegate to another allowed agent.
7. Parent and child task relationships are persisted.
8. Killing the WasmAgentHQ controller does not lose the task.
9. Expired leases can be recovered and execution can resume.
10. An unauthorized capability call is denied.
11. Basic status is visible through `kubectl`.
12. The same POC can run on any standard Kubernetes distribution without cloud-specific code.

A simple demo flow:

```text
AgentTask
   |
   v
Coordinator.wasm
   |
   | delegate
   v
Researcher.wasm
   |
   | model.invoke
   | web.search
   v
result
   |
   v
Coordinator resumes
   |
   v
Completed
```

## Project Status

**Current status:** The core durable Wasm runtime is merged and verified at
the source/test level. The Rust Kubernetes controller manages `WasmAgent` and
`AgentTask` CRDs, isolates SpinKube `SpinApp` revisions, and journals tasks,
attempts, checkpoints, operations, and delegation in PostgreSQL. Safe runtime
retirement preserves task history ([#2](https://github.com/lukeorellana/WasmAgentHQ/pull/2),
[#11](https://github.com/lukeorellana/WasmAgentHQ/pull/11)); Shared AKS
single-node admission and deployment controls are merged
([#16](https://github.com/lukeorellana/WasmAgentHQ/pull/16),
[#18](https://github.com/lukeorellana/WasmAgentHQ/pull/18)).

**Agent contract:** Spin HTTP/JSON, with shared wire definitions in
`crates/protocol`, is the supported POC and current interface. Custom WIT
worlds are deferred; see [ADR 0004](docs/adr/0004-http-json-agent-contract.md).

**Capability gateway and observability:** Signed, attempt-fenced capability
tokens protect gateway calls. An operational Prometheus `/metrics` listener
with release-scoped NetworkPolicy isolation is opt-in
([#20](https://github.com/lukeorellana/WasmAgentHQ/pull/20)). Trusted Azure
OpenAI `model.invoke` using Workload Identity and prompt-plus-output budget
reservation, and HTTPS `web.search`, are opt-in adapters with durable replay
and credentials isolated from Wasm workers
([#21](https://github.com/lukeorellana/WasmAgentHQ/pull/21)).

**Backlog and governance:** Beads is the sole task backlog;
[development coordination](docs/development-coordination.md) defines the
authority boundaries. Live production activation, conformance execution, and
the proposed Mission Planner / Attention Inbox phases require separate explicit
authorization. See the [status and roadmap](docs/project-status-and-roadmap.md)
for evidence and remaining decisions, and the
[initial POC design](docs/poc-high-level-design.md) for historical design context.

## Design Goals

- Kubernetes-native
- WebAssembly-first agent execution
- portable across clouds
- durable task orchestration
- explicit capabilities
- model-provider neutral
- runtime-provider neutral
- OCI-distributed agent artifacts
- Component Model execution with the supported Spin HTTP/JSON contract; custom
  WIT worlds are a deferred future option ([ADR 0004](docs/adr/0004-http-json-agent-contract.md))
- observable with cloud-native tooling
- small enough to understand and run locally

## Non-Goals for the Initial POC

The first version will not attempt to provide:

- a generalized workflow/DAG engine
- full multi-cluster scheduling
- production multi-tenancy
- marketplace/plugin discovery
- graphical management UI
- exactly-once external side effects
- realtime voice transport
- full coding-agent integration

Those can be added after the core runtime thesis is proven.

## Core Thesis

WasmAgentHQ exists to make this execution model practical:

```text
Kubernetes
    |
    v
durable agent scheduler
    |
    v
isolated WebAssembly agents
    |
    v
explicit capabilities
    |
    v
models, tools, memory, and delegated work
```

The framework should make it possible to run many small, isolated AI agents with Kubernetes-native operations while keeping the work durable beyond the lifetime of any individual agent process or model session.
