# WasmAgentHQ Minimum Viable POC — High-Level Design

## 1. Purpose

WasmAgentHQ is a Kubernetes-native framework for running durable, capability-isolated AI agents as WebAssembly components.

The POC should prove that Kubernetes can be used as the operational control plane while WebAssembly provides the lightweight, portable, sandboxed execution layer for agents.

The framework should not be tied to one cloud, one Kubernetes distribution, one model provider, or one Wasm runtime. The first implementation can use SpinKube because it is a practical Kubernetes-native path for running Spin/WebAssembly workloads, but WasmAgentHQ should keep a runtime abstraction so additional backends can be added later.

The minimum viable POC should demonstrate five things:

1. An AI agent can be packaged as a WebAssembly component and deployed to Kubernetes.
2. Agent permissions are explicit and enforced by the runtime/framework rather than only by prompt instructions.
3. One agent can delegate work to another agent through WasmAgentHQ.
4. Agent tasks are durable and survive controller/runtime restarts.
5. The same task and agent APIs can later support non-Wasm executors such as Hermes, containers, or remote agents.

---

## 2. Core Design Principles

### Kubernetes is the infrastructure control plane

Kubernetes should own:

- installation and upgrades
- scheduling of WasmAgentHQ services
- service discovery
- secrets integration
- horizontal scaling
- health checks
- observability integration
- RBAC
- network policy
- workload placement

WasmAgentHQ should feel natural to a Kubernetes operator:

```bash
helm install wasmagenthq ./charts/wasmagenthq
kubectl apply -f agent.yaml
kubectl apply -f task.yaml
kubectl get wasmagent
kubectl get agenttask
```

### WebAssembly is the agent execution boundary

Agent logic should run as WebAssembly components whenever the workload fits the sandbox.

WebAssembly provides:

- fast startup
- small artifacts
- high workload density
- deny-by-default isolation
- portable components
- language-neutral interfaces through the Component Model and WIT

The framework should not assume that every task belongs in Wasm. Heavy coding or unrestricted shell workloads should eventually run through other executors.

### Durable state lives outside an individual agent process

The lifetime of a task must not equal the lifetime of a Wasm instance.

A Wasm component should be disposable. Durable task state, checkpoints, results, and delegation relationships must be persisted by the framework.

### Agents never receive broad credentials by default

Agents should receive narrowly scoped capabilities rather than provider secrets.

For example, an agent should conceptually receive:

```text
model.invoke
web.search
memory.read
task.delegate
```

rather than:

```text
OPENAI_API_KEY
GITHUB_TOKEN
AZURE_CLIENT_SECRET
unrestricted network access
```

### Agent orchestration is scheduler-mediated

An agent should not directly create arbitrary child processes or Kubernetes workloads.

Instead:

```text
Agent A
  |
  | delegate("researcher", objective)
  v
WasmAgentHQ Scheduler
  |
  +-- policy check
  +-- capability check
  +-- budget check
  +-- durable AgentTask creation
  |
  v
Agent B
```

This keeps delegation observable, durable, and enforceable.

---

## 3. POC Scope

The POC should intentionally be small.

### In scope

- Kubernetes installation with Helm
- Kubernetes CRDs for agents and tasks
- Rust operator/controller
- durable task store
- SpinKube runtime adapter
- OCI-hosted Wasm agent artifacts
- simple capability gateway
- one model provider adapter
- parent/child task delegation
- task retry and recovery after restart
- agent checkpointing
- basic OpenTelemetry-compatible logs/metrics
- example multi-agent workflow
- negative capability test

### Out of scope

- full workflow language
- arbitrary DAG engine
- exactly-once side effects
- multi-cluster scheduling
- billing/metering
- tenant isolation beyond a basic namespace model
- graphical UI
- realtime voice transport
- production-grade secret broker
- sophisticated semantic memory
- dynamic marketplace/plugin system
- full Hermes integration

Those can be layered in after the core execution model is proven.

---

## 4. Proposed Architecture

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
|  | Runtime Adapter       |                                         |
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
|                                  +---------------+---------------+  |
|                                                  |                  |
+--------------------------------------------------|------------------+
                                                   |
                         +-------------------------+-----------------+
                         | External providers                         |
                         | OpenAI / Azure OpenAI / web tools / etc. |
                         +-------------------------------------------+
```

The POC runtime path should be:

```text
Kubernetes
  -> WasmAgentHQ CRD
  -> WasmAgentHQ operator
  -> SpinKube adapter
  -> SpinApp / Wasm workload
  -> agent component
```

The framework API should not expose SpinKube-specific concepts to agent authors.

---

## 5. Kubernetes API

The POC should introduce two primary CRDs.

## 5.1 WasmAgent

A `WasmAgent` describes an agent type.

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

    memory:
      - read
      - write

    delegation:
      allowedAgents:
        - summarizer

  limits:
    maxDurationSeconds: 120
    maxChildTasks: 4
    maxModelTokens: 50000
```

The exact schema can evolve. The important POC concept is that agent permissions are part of the deployment contract.

## 5.2 AgentTask

An `AgentTask` represents durable work.

Example:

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

status:
  phase: Queued
```

Suggested phases:

```text
Queued
Running
Waiting
Completed
Failed
Cancelled
```

Tasks may contain:

```text
task ID
agent reference
parent task ID
conversation/workflow ID
objective
input
status
attempt
lease owner
lease expiration
checkpoint reference
result reference
error
timestamps
```

The Kubernetes object is the user-facing control surface. The durable execution journal can live in PostgreSQL so large execution state does not need to be stored in etcd.

---

## 6. Agent Contract

WasmAgentHQ should define the long-term agent contract with WIT.

Conceptual example:

```wit
package wasmagenthq:agent@0.1.0;

interface types {
  record invocation {
    run-id: string,
    task-id: string,
    parent-task-id: option<string>,
    objective: string,
    input: string,
  }

  variant outcome {
    complete(string),
    waiting(string),
    failed(string),
  }
}

world agent {
  export run: async func(input: types.invocation) -> types.outcome;
}
```

The POC does not need every capability to be represented as a mature WIT import on day one.

However, the design should preserve that direction:

```text
agent imports model
agent imports memory
agent imports tools
agent imports delegation
```

This allows the component to depend on interfaces rather than provider-specific SDKs and credentials.

---

## 7. Capability Model

Capability isolation is one of the main reasons to use WebAssembly.

For the POC, every agent should have a declared capability set.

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

The POC can enforce capabilities using two layers.

### Layer 1: Wasm runtime restrictions

Spin/SpinKube should restrict outbound network access so an agent cannot simply bypass WasmAgentHQ and call arbitrary hosts.

Where practical, an agent should only be able to reach the internal capability gateway.

### Layer 2: WasmAgentHQ capability gateway

The gateway receives a short-lived task identity and validates the requested capability against the `WasmAgent` definition.

Example:

```text
researcher -> POST /capabilities/web.search
            -> allowed

summarizer -> POST /capabilities/web.search
            -> denied
```

Provider credentials stay in the gateway or provider adapter and are never exposed to the Wasm component.

This is an acceptable POC implementation even if later versions replace HTTP capability calls with first-class Component Model host imports.

---

## 8. Model Abstraction

Agents should not directly instantiate an OpenAI, Azure OpenAI, Anthropic, or Gemini client.

Instead:

```text
Agent
  |
  v
model.invoke
  |
  v
WasmAgentHQ Model Gateway
  |
  +-- Azure OpenAI
  +-- OpenAI
  +-- Anthropic
  +-- Gemini
  +-- local model
```

For the POC, implement one provider.

The agent-facing request should stay provider-neutral.

Example conceptual request:

```json
{
  "profile": "reasoning",
  "messages": [...],
  "max_output_tokens": 4000
}
```

The framework owns:

- credentials
- provider endpoint
- deployment/model mapping
- retry policy
- token accounting
- future fallback/routing rules

---

## 9. Task Durability

Durability is a core framework requirement.

The POC should use PostgreSQL for the task journal.

A minimum task record should contain:

```text
task_id
agent_name
parent_task_id
objective
status
attempt
lease_owner
lease_expires_at
checkpoint
result
error
created_at
updated_at
```

### Lease model

A controller/worker claims a task for a bounded period.

```text
Queued
  |
  v
lease acquired
  |
  v
Running
```

If the controller or runtime disappears, the lease expires.

The reconciler can then determine whether the task should be resumed or retried.

### Delivery semantics

The POC should explicitly target:

```text
task creation       durable
task dispatch       at-least-once
checkpoint writes   idempotent
result commit       versioned/conditional
tool calls          idempotency key when supported
```

The project should not claim general exactly-once execution.

---

## 10. Delegation

Delegation must create another durable `AgentTask`.

Example:

```text
Coordinator task T1
       |
       | delegate
       v
Research task T2
       |
       v
Completed
       |
       v
T1 resumes with T2 result
```

For the POC, support one simple pattern:

### Parent -> child -> parent resume

1. Parent starts.
2. Parent requests delegation.
3. Scheduler validates permission.
4. Scheduler creates child task.
5. Parent moves to `Waiting`.
6. Child runs.
7. Child completes.
8. Parent becomes runnable again.
9. Parent receives child result.
10. Parent completes.

This proves multi-agent orchestration without requiring a generalized DAG engine.

Fan-out/fan-in can come next.

---

## 11. Runtime Abstraction

WasmAgentHQ should not equal SpinKube.

Define an internal runtime interface such as:

```rust
trait WasmRuntime {
    async fn ensure_agent(&self, agent: &AgentSpec) -> Result<RuntimeHandle>;
    async fn invoke(&self, handle: &RuntimeHandle, task: &TaskInvocation)
        -> Result<InvocationResult>;
    async fn status(&self, handle: &RuntimeHandle) -> Result<RuntimeStatus>;
    async fn remove(&self, handle: &RuntimeHandle) -> Result<()>;
}
```

POC implementation:

```text
SpinKubeRuntime
```

Possible future implementations:

```text
WasmCloudRuntime
WasmtimeRuntime
RunwasiRuntime
RemoteWasmRuntime
```

The user-facing `WasmAgent` API should remain stable across runtime backends.

---

## 12. Why SpinKube for the First POC

SpinKube provides a practical way to run Spin applications as Kubernetes-native workloads.

It provides a Kubernetes operator, Spin-specific CRDs, runtime integration, OCI packaging, and support across common Kubernetes distributions.

The POC can therefore focus on the missing agent layer:

```text
durability
delegation
capabilities
task scheduling
agent identity
model abstraction
```

instead of spending the first milestone building a low-level Wasm scheduler.

WasmAgentHQ should treat SpinKube as the first runtime adapter, not as a permanent architectural dependency.

---

## 13. POC Components

Suggested repository layout:

```text
WasmAgentHQ/
├── docs/
│   └── poc-high-level-design.md
│
├── wit/
│   └── agent.wit
│
├── crates/
│   ├── api/
│   ├── controller/
│   ├── scheduler/
│   ├── state/
│   ├── capability-gateway/
│   └── runtime-spin/
│
├── sdk/
│   └── rust/
│
├── charts/
│   └── wasmagenthq/
│
├── config/
│   └── crd/
│
└── examples/
    ├── coordinator/
    ├── researcher/
    └── capability-denied/
```

For the POC, `controller` and `scheduler` may be one binary if that keeps implementation smaller.

---

## 14. Minimum Viable Demo

The first end-to-end demo should be deliberately simple.

### Demo workflow

User submits:

```yaml
kind: AgentTask
spec:
  agentRef:
    name: coordinator
  objective: "Research whether Wasm is a good isolation boundary for AI tools."
```

Execution:

```text
AgentTask T1
Coordinator.wasm
      |
      | delegates
      v
AgentTask T2
Researcher.wasm
      |
      | calls model.invoke
      | calls web.search
      v
result
      |
      v
Coordinator resumes
      |
      v
T1 Completed
```

### During execution

Kill the WasmAgentHQ controller:

```bash
kubectl delete pod -l app=wasmagenthq-controller
```

After Kubernetes restarts it:

- T1 and T2 still exist.
- The durable journal is intact.
- Any expired task lease is reconciled.
- Execution resumes.
- The final task completes.

### Capability test

Deploy a second agent without `web.search`.

Have it attempt the capability.

Expected result:

```text
403 capability_denied
```

The denial should be observable in logs/events.

---

## 15. POC Acceptance Criteria

The POC is successful when all of the following are true:

- [ ] WasmAgentHQ installs into a clean `kind` cluster through Helm.
- [ ] The same chart can conceptually run on AKS, EKS, and GKE without cloud-specific code.
- [ ] A `WasmAgent` can reference a Wasm OCI artifact.
- [ ] The operator materializes the agent through the SpinKube runtime adapter.
- [ ] An `AgentTask` can invoke an agent.
- [ ] An agent can call a model through the capability gateway.
- [ ] An agent can delegate to another allowed agent.
- [ ] Parent and child task relationships are persisted.
- [ ] Killing the controller does not lose task state.
- [ ] An expired task lease can be recovered.
- [ ] An unauthorized capability call is denied.
- [ ] Provider credentials never enter the agent component.
- [ ] Basic task/agent status is visible with `kubectl`.
- [ ] Logs contain task ID, agent ID, attempt, and parent task ID.
- [ ] The demo works without any dependency on a particular public cloud.

---

## 16. Kubernetes-Native Operational Model

Installation:

```bash
helm install wasmagenthq oci://ghcr.io/wasmagenthq/charts/wasmagenthq
```

Example operator view:

```bash
kubectl get wasmagents
```

```text
NAME          RUNTIME   READY   IMAGE
coordinator   spin      True    ghcr.io/example/coordinator:v0.1
researcher    spin      True    ghcr.io/example/researcher:v0.1
```

```bash
kubectl get agenttasks
```

```text
NAME                     AGENT         PHASE       PARENT
research-wasm             coordinator   Waiting     -
research-wasm-child-01    researcher    Running     research-wasm
```

This should be the primary operator experience for the POC.

A dedicated CLI can be added later but should initially wrap the same Kubernetes APIs rather than introducing a second control plane.

---

## 17. Security Model

POC security boundaries:

```text
Kubernetes RBAC
    |
    v
WasmAgentHQ Operator
    |
    v
Agent identity + task identity
    |
    v
Capability policy
    |
    v
Wasm runtime sandbox
    |
    v
Capability Gateway
    |
    v
External systems
```

Important rules:

- Wasm agent images are immutable OCI artifacts.
- Agents do not receive Kubernetes API credentials.
- Agents do not receive provider credentials.
- Direct outbound network access is denied unless explicitly required.
- Capability calls include task identity.
- Capability authorization happens server-side.
- Delegation is allow-listed by agent policy.
- Kubernetes Secrets are consumed only by trusted control-plane/provider components.

Production versions can later integrate workload identity, SPIFFE/SPIRE, OPA/Gatekeeper, Kyverno, or cloud-native identity systems.

---

## 18. Observability

The POC should use standard cloud-native observability patterns.

Every log/trace should carry:

```text
task_id
parent_task_id
agent_name
attempt
runtime
duration
result
```

Minimum metrics:

```text
wasmagenthq_tasks_total
wasmagenthq_tasks_running
wasmagenthq_task_duration_seconds
wasmagenthq_task_retries_total
wasmagenthq_capability_denied_total
wasmagenthq_agent_invocations_total
```

Use OpenTelemetry-compatible instrumentation where practical.

---

## 19. Future Executor Model

The task scheduler should eventually support more than Wasm.

Conceptual interface:

```text
TaskExecutor
├── WasmExecutor
├── HermesExecutor
├── ContainerExecutor
├── KubernetesJobExecutor
├── RemoteAgentExecutor
└── HumanExecutor
```

This is important because WebAssembly should be the default sandbox for bounded agents, not a forced solution for workloads that need unrestricted filesystems, shells, GPUs, or long-running developer environments.

A future coding workflow might be:

```text
Voice/Web/API
    |
    v
Wasm coordinator
    |
    | durable task
    v
Hermes executor
    |
    v
GitHub PR
```

The same durable task model should support both.

---

## 20. Realtime Voice Relationship

Realtime voice should remain outside the core media path.

WasmAgentHQ provides the durable control plane:

```text
Browser/Phone
      |
      +====== realtime media ======> Realtime AI
      |
      +------ control/tasks -------> WasmAgentHQ
```

A voice session can create an `AgentTask`, disconnect, and reconnect later to inspect the same durable task.

This is an important use case, but the framework itself should remain interface-independent.

Potential clients include:

- browser voice
- phone/telephony
- web chat
- CLI
- REST API
- Slack
- Teams

---

## 21. Recommended POC Build Order

### Milestone 1 — Kubernetes skeleton

- Helm chart
- CRDs
- Rust controller
- `kubectl get wasmagent`
- `kubectl get agenttask`

### Milestone 2 — Wasm runtime

- install SpinKube in `kind`
- implement `SpinKubeRuntime`
- deploy one hello-agent Wasm component
- invoke it from an `AgentTask`

### Milestone 3 — Model capability

- capability gateway
- one provider adapter
- one model invocation from the agent
- no model credentials inside the Wasm component

### Milestone 4 — Durable tasks

- PostgreSQL journal
- leases
- checkpoints
- retries
- controller restart recovery test

### Milestone 5 — Multi-agent delegation

- coordinator agent
- researcher agent
- parent -> child -> parent resume
- delegation policy enforcement

### Milestone 6 — Security proof

- deny direct external network access
- deny unauthorized capability
- add integration tests

At the end of Milestone 6, the framework concept has been proven.

---

## 22. Key Architectural Decisions for the POC

The initial POC should use these defaults unless implementation work exposes a strong reason to change them:

| Concern | POC choice |
|---|---|
| Orchestrator | Kubernetes |
| Operator language | Rust |
| Wasm format | WebAssembly Component Model / WASI |
| Agent interface | WIT |
| Wasm Kubernetes runtime | SpinKube adapter |
| Artifact distribution | OCI registry |
| Durable store | PostgreSQL |
| User-facing API | Kubernetes CRDs |
| Installation | Helm |
| Scheduling semantics | At-least-once |
| Capabilities | Declarative + gateway enforced |
| Model integration | Provider-neutral gateway |
| First multi-agent pattern | Parent/child delegation |
| Local test cluster | kind |
| Observability | OpenTelemetry-compatible |

---

## 23. Questions Intentionally Deferred Until After the POC

The POC should gather enough evidence to answer these rather than deciding them prematurely:

1. Should the long-term Kubernetes runtime use SpinKube directly, wasmCloud, runwasi, or a custom Wasmtime host?
2. Should task execution be request-oriented, event-oriented, or both?
3. Which capabilities should become first-class WIT imports versus networked gateway calls?
4. How much state belongs in Kubernetes CRDs versus the durable journal?
5. Should each agent be a persistent workload or instantiated on demand?
6. What is the correct multi-tenant security model?
7. Should WasmAgentHQ implement richer workflow graphs or integrate with an existing durable workflow engine?
8. Which agent SDKs should be first-class beyond the native Rust SDK?
9. How should remote/external executors such as Hermes authenticate and report checkpoints?
10. How should budgets for model tokens, time, and child tasks be enforced?

---

## 24. References

The POC should build on open standards and Kubernetes-native projects rather than inventing a replacement for them.

- SpinKube: https://www.spinkube.dev/
- SpinKube installation: https://www.spinkube.dev/docs/install/installing-with-helm/
- WebAssembly Component Model: https://component-model.bytecodealliance.org/
- WIT reference: https://component-model.bytecodealliance.org/design/wit.html
- wasmCloud Kubernetes operator: https://wasmcloud.com/docs/kubernetes-operator/
- wasmCloud Kubernetes overview: https://wasmcloud.com/docs/v1/kubernetes/

---

## 25. POC Success Statement

The POC is successful if a developer can install WasmAgentHQ on a normal Kubernetes cluster, deploy isolated Wasm agents from OCI artifacts, submit durable tasks using Kubernetes APIs, delegate work between agents, restart the control plane without losing the work, and prove that an agent cannot use capabilities it was not granted.

That is the smallest meaningful demonstration of the WasmAgentHQ thesis:

> Kubernetes manages the infrastructure. WebAssembly isolates the agents. WasmAgentHQ makes the work durable and orchestrates the agents.
