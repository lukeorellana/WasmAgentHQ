# Project status and roadmap

This is a source and evidence index for `main` through
[#26](https://github.com/lukeorellana/WasmAgentHQ/pull/26), not a task board or
an activation record. Merged code and local/CI proofs do not establish live
deployment, conformance, or an end-to-end production demo.

## Delivered on main and current decision

| Delivered scope | Evidence and limits |
| --- | --- |
| Durable Kubernetes-native runtime | Rust controller, `WasmAgent` and `AgentTask` CRDs, revision-isolated SpinKube `SpinApp`s, and PostgreSQL task, attempt, checkpoint, operation, and delegation history. See [#1](https://github.com/lukeorellana/WasmAgentHQ/pull/1) and [#2](https://github.com/lukeorellana/WasmAgentHQ/pull/2). [Runtime retirement](runtime-retirement.md) preserves history ([#11](https://github.com/lukeorellana/WasmAgentHQ/pull/11)). |
| Coordination | Beads is the sole development backlog; [coordination rules](development-coordination.md) preserve authorization and execution evidence ([#15](https://github.com/lukeorellana/WasmAgentHQ/pull/15)). Related main-line evidence: [#14](https://github.com/lukeorellana/WasmAgentHQ/pull/14). |
| Kubernetes controls | Single-node platform support and runtime admission ([#16](https://github.com/lukeorellana/WasmAgentHQ/pull/16), [#18](https://github.com/lukeorellana/WasmAgentHQ/pull/18)). These controls are not authorization to deploy or add nodes. |
| Gateway and observability | Signed attempt-fenced capability tokens; opt-in Prometheus `/metrics` with release-scoped NetworkPolicy ([#20](https://github.com/lukeorellana/WasmAgentHQ/pull/20)); opt-in Azure OpenAI `model.invoke` with Workload Identity and prompt-plus-output budget reservation, and HTTPS `web.search`, with durable replay and credential isolation ([#21](https://github.com/lukeorellana/WasmAgentHQ/pull/21)). See [provider capabilities](provider-capabilities.md). |
| Provider spend controls | Cluster-wide provider spend limits and kill switches ([#24](https://github.com/lukeorellana/WasmAgentHQ/pull/24)); see [provider capabilities](provider-capabilities.md) for rollout and in-flight limits. |
| Portable Kubernetes verification | Non-AKS Kubernetes verification and [portable installation](portable-kubernetes-installation.md) ([#25](https://github.com/lukeorellana/WasmAgentHQ/pull/25)); not a live production acceptance. |
| Status reconciliation | Current source and evidence index ([#23](https://github.com/lukeorellana/WasmAgentHQ/pull/23)); Beads remains the backlog. |
| Agent contract decision (`wasm-i4c.3.7`) | Decided via [ADR 0004](adr/0004-http-json-agent-contract.md) ([#26](https://github.com/lukeorellana/WasmAgentHQ/pull/26)): Spin HTTP/JSON (`crates/protocol`) is the supported agent contract and custom WIT worlds are deferred. |
| CallAgent companion evidence | Merged companion changes: [CallAgent #364](https://github.com/lukeorellana/callagent/pull/364), [#367](https://github.com/lukeorellana/callagent/pull/367), [#368](https://github.com/lukeorellana/callagent/pull/368), [#370](https://github.com/lukeorellana/callagent/pull/370), [#371](https://github.com/lukeorellana/callagent/pull/371), and callback audience and lease-fenced finalization in [CallAgent #372](https://github.com/lukeorellana/callagent/pull/372). Their merge is not a live acceptance result. |

## Historical and superseded artifacts

| Artifact | Status and policy |
| --- | --- |
| WasmAgentHQ PR [#10](https://github.com/lukeorellana/WasmAgentHQ/pull/10) (`wasm-i4c.5`) | Closed and superseded by Shared AKS one-node Option A and runtime retirement controls ([#11](https://github.com/lukeorellana/WasmAgentHQ/pull/11), [#16](https://github.com/lukeorellana/WasmAgentHQ/pull/16), [#18](https://github.com/lukeorellana/WasmAgentHQ/pull/18)); branch commits and PR history are preserved for reference, and no node or capacity increase is authorized. |
| CallAgent PRs [#335](https://github.com/lukeorellana/callagent/pull/335) and [#336](https://github.com/lukeorellana/callagent/pull/336) (`wasm-i4c.5`) | Closed and superseded by the merged WasmAgentHQ PostgreSQL + CallAgent protected Table Storage architecture ([#17](https://github.com/lukeorellana/WasmAgentHQ/pull/17), [#22](https://github.com/lukeorellana/WasmAgentHQ/pull/22); [CallAgent #364](https://github.com/lukeorellana/callagent/pull/364), [#367](https://github.com/lukeorellana/callagent/pull/367), [#368](https://github.com/lukeorellana/callagent/pull/368), [#372](https://github.com/lukeorellana/callagent/pull/372)); branch commits and PR comments are preserved for reference. |
| WasmAgentHQ issue [#9](https://github.com/lukeorellana/WasmAgentHQ/issues/9) and CallAgent issue [#337](https://github.com/lukeorellana/callagent/issues/337) | Historical issues retained untouched as context references, not imported or modified, and not the current backlog. |

Superseded pull requests were closed with explicit user approval while keeping
their commits and review comments intact. Historical GitHub issues remain
untouched: no import or modification of historical issues into Beads, and no
duplicate task board. The [coordination policy](development-coordination.md)
governs the current backlog.

## Remaining gated decisions and acceptance

The following are references to work tracked in Beads `wasm-i4c`, not a second
backlog or an approval to execute it:

| Beads reference | Decision or acceptance work |
| --- | --- |
| `wasm-i4c.1.7` | Controlled live end-to-end call and form acceptance. |
| `wasm-i4c.1.4` | Production retention and cleanup policy approval. |
| `wasm-i4c.3.2`, `wasm-i4c.3.3` | Additional runtime and authorization designs. |
| `wasm-i4c.2` (`wasm-i4c.2.1`) | Proposed Mission Planner / Attention Inbox phases P0–P5; explicitly parked until live call and form acceptance (`wasm-i4c.1.7`) completes, and not approved or delivered. |

Live production activation, deployment, conformance execution, and the parked
Mission Planner phases require separate explicit authorization. Preserve the
one-node limit, durable in-cluster PostgreSQL and task history, credential-free
Wasm workers, and the gateway Workload Identity boundary.
