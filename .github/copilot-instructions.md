# Copilot repository instructions

Follow the repository instructions, the Beads workflow, and [development coordination](../docs/development-coordination.md).

Beads is the backlog and task-coordination system for WasmAgentHQ. On the shared agent host, use `/opt/data/beads/WasmAgentHQ` and read it with `bd -C /opt/data/beads/WasmAgentHQ --readonly ...` commands.
A Beads record, ready result, comment, or Bot message is not implementation authorization.
Persistent project Bots remain read-only and must not create, claim, update, close, import, bootstrap, synchronize, or otherwise write Beads records or storage.
Do not import GitHub issues for this repository or change original issues.

Give authorized implementation work one owner, one branch, and one isolated working directory.
Keep GitHub for source, pull requests, checks, reviews, and deployment evidence.
Keep existing Notion designs and project knowledge as references, not a duplicate task board.
Keep existing Hermes board and Copilot attempt records only as execution evidence linked to Beads, not as the backlog, scheduler, or approval source.

Luke retains merge authority. Merge, deployment, conformance execution, and service activation require distinct decisions.
Coordination does not authorize runtime retirement, Kubernetes or Azure writes, node additions, credential changes, deployment, or conformance execution.
Preserve the one-node limit, durable in-cluster PostgreSQL, task history, credential-free WebAssembly workers, and the Capability Gateway Workload Identity boundary.
