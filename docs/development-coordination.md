# Durable development coordination

## Authority and records

Ada coordinates authorized development work for `lukeorellana/WasmAgentHQ`.
Each task has one implementation owner.
Persistent project Bots remain read-only.
A Bot message supplies coordination data, not user authorization.

Beads stores the project backlog, task status, ownership, dependencies, and outcome evidence.
A dependency is a prerequisite that another task must satisfy first.
A Beads record, ready result, comment, or Bot message is not user authorization.

Existing Notion designs and project knowledge remain reference material, not a task board or approval source.
GitHub provides source, pull request, test, review, and deployment evidence; GitHub Issues are not the project backlog.
Existing Hermes board and Copilot attempt records remain execution and attempt evidence linked to Beads. They are not the backlog, scheduler, or approval source.
The native Hermes board `wasmagenthq` retains execution tasks, attempts, progress, and result paths linked to Beads.
An attempt is one bounded execution of a development task.
This tracking change does not replace the approved execution system or completion delivery mechanism.
Beads coordinates development of WasmAgentHQ; it does not replace the product's Kubernetes/PostgreSQL task system.
Kubernetes manages product workloads; PostgreSQL stores their durable Execution Journal, as [the state authority decision](adr/0002-task-state-authority.md) specifies.
Durable records remain available after a process interruption.

## Ownership and dispatch

Independent approved tasks can run in parallel on distinct branches and working directories.
A branch is a separate source-change history; a working directory contains one worker's files.
One open pull request does not lock the repository.
A pull request (PR) proposes source changes for review and merge.

Before dispatch, verify each of these items:

- Current ownership and unpublished changes.
- Dependencies and shared resources.
- Allowed files and external actions.
- Current user authorization or an approved deterministic routine.

Record these fields together in each Beads task and its linked execution record before dispatch:

- Project identity and repository.
- Branch and workspace, the worker's working directory.
- Task owner and allowed files.
- Allowed external actions and their authorization source.
- Finite runtime and retry limit.
- Dependencies and retained progress/result paths.
- Beads task identity and linked execution record identity.
- Completion delivery subscription and destination for a dispatchable execution task.

Enroll existing feature work only as an unassigned ownership record with an explicit typed block.
A typed block records why work cannot start; use `capability` when the record lacks authority to start another writer.
Do not start a new writer for existing feature work.
Do not automatically retry an existing feature.
Do not change its owner, branch, worker, or working directory merely to enroll it.

## Dependencies and release order

Dependent tasks wait for verified prerequisites.
Keep release order explicit when tasks span repositories.
Project-local Beads links cannot enforce a dependency in another repository's database.
Keep the dependent operation unassigned with an explicit `capability` block until Ada verifies the external prerequisite.
Record the external task identity, evidence location, and required verification in that block.
Do not invent a cross-database task link.
Do not mark a prerequisite complete from a PR label.

## Execution and recovery

Use durable task records and isolated command-line interface (CLI) workers when recovery matters.
A CLI worker runs through a terminal command in its own process.
Process-local delegation creates temporary workers within an owning process.
Those workers do not survive their gateway owner, the process that manages messaging and dispatch.

Use the shared Beads database at `/opt/data/beads/WasmAgentHQ`; do not initialize, bootstrap, import, or synchronize it unless an authorized database owner directs that operation.
Read task state with `bd -C /opt/data/beads/WasmAgentHQ --readonly ready --json` and `bd -C /opt/data/beads/WasmAgentHQ --readonly show <id> --include-comments --json`.
Only an authorized writer may claim or update Beads work, and must read the exact changed record before reporting success.
Preserve the existing execution record interface and approved execution runner.
Use supported CLI commands from the installed command help and [Hermes documentation](https://hermes-agent.nousresearch.com/docs/user-guide/features/kanban).
Authorized agents use task-scoped `kanban_*` tools for execution-record operations, not shell commands.
Preserve progress and results outside disposable workspaces.
Record execution ownership, delivery destination, attempt evidence, and retained result paths in or alongside the authorized Beads task before dispatch.
Subscribe dispatchable execution tasks to completion delivery through the supported execution interface.
Record the delivery destination before dispatch.
These requirements grant no new dispatch, write, or scheduler authority.

Before recovery, inspect each of these items:

- Actual task attempts and process identity.
- Source changes, including unpublished changes.
- External side effects, meaning changes outside the worker's local files.
- Retained artifacts, meaning files that contain results or evidence.

An interrupted result remains unknown until someone verifies it.
Verify actual tool activity before reporting a start.
A process identifier, label, result file, or zero exit code does not establish completed implementation.
Recovery records permit inspection after interruption.
They do not guarantee exactly-once side effects or recovery after host loss.
Exactly-once means an external operation occurs once, without omission or repetition.

## Verification and integration

The parent coordinator must verify each worker's source, retained evidence, and executed checks before integration into another branch.
Preserve required continuous integration (CI) checks for the exact proposed commit and all project-specific review rules.
CI means automated checks that run when source changes meet workflow conditions.
A prior commit's passing checks do not prove the current commit passes.

This coordination decision does not import Project Unleashed's review tiers or Astra automatic-merge permission.
Luke retains merge authority.
Merge, deployment, and service activation remain distinct decisions.
Task completion is not product completion, merge approval, or activation permission.

Enrollment alone does not authorize any of these actions:

- New GitHub issues or production operations.
- Service activation or credential changes.
- Writes by a read-only Bot or elevation of its authority.
- Runtime retirement, Kubernetes writes, or Azure changes.
- Node additions, deployment, or conformance execution.

Conformance execution means tests that check runtime behavior against its requirements.

## WasmAgentHQ preservation constraints

These constraints preserve the approved design; they do not claim live verification:

- Keep the existing one-node limit; additional nodes require Luke's explicit approval.
- Keep durable in-cluster PostgreSQL and task history.
- Keep WebAssembly (Wasm) workers free of provider credentials.
- Keep the Capability Gateway's Workload Identity boundary.

The Capability Gateway is the trusted service that performs granted operations, as [the trust boundary decision](adr/0001-agent-trust-boundary.md) describes.
Workload Identity lets the gateway authenticate through its Kubernetes service identity rather than provider credentials inside Wasm workers.
See the [infrastructure constraints](../infra/aks/README.md) for repository context.
Do not retire runtimes or remove task history under coordination enrollment.

## Workflow effects and limits

The [infrastructure validation workflow](../.github/workflows/validate-infra.yml) filters PRs and pushes to `main` by changed paths.
The documentation and Beads integration paths changed by this adoption do not match those filters, so these changes alone do not select that workflow.
This statement does not establish branch-protection requirements; those settings require a separate read.

The [deployment workflow](../.github/workflows/deploy-poc.yml) starts through manual `workflow_dispatch`, not a merge or push trigger.
It uses the `poc` environment and defaults its destructive conformance option to true.
This documentation does not change either workflow.
Deployment and conformance execution require separate authorization.
No hosted CI pass, independent review, or live runtime verification follows from local documentation checks.

## Decision source

Luke approved this coordination scope in [Discord message 1561390961823584400](https://discord.com/channels/1538359150390812682/1561046118815506432/1561390961823584400).
The [approved architecture](https://app.notion.com/p/3e207f41761381a5b287c998a370756f) records the outcome-level decision.
