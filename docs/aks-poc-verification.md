# AKS POC verification

The POC uses the same provider-free conformance case on `kind` and AKS. A live provider call is a separate, non-blocking check.

## Gate 1: direct SpinApp

1. Install the pinned SpinKube version tuple.
2. Deploy one agent artifact by SHA-256 digest.
3. Expose the HTTP trigger through a `ClusterIP` Service only.
4. Submit one task through the trusted control plane.
5. Commit checkpoint marker `cobalt` at revision 1.
6. Replay the checkpoint key and verify that the revision remains 1.
7. Record the Spin pod UID.
8. Delete the Spin pod.
9. Wait for a different Ready pod UID.
10. Re-invoke the task from checkpoint revision 1.
11. Commit one conditional result.
12. Repeat the result delivery and verify that no second result appears.

## Gate 2: WasmAgentHQ resources

Repeat Gate 1 through `WasmAgent` and `AgentTask` resources. Verify that PostgreSQL owns execution state and Kubernetes status is its bounded projection.

The coordinator must create one researcher child through an atomic delegation transition. The parent must resume from its checkpoint and child result.

## Normal cases

- The digest-pinned SpinApp becomes Ready.
- The coordinator delegates to the allowed researcher.
- The researcher receives deterministic provider-neutral output.
- The parent resumes and completes once.
- The PostgreSQL pod can restart without task loss.
- The controller pod can restart without task loss.

## Edge cases

- A repeated task submission returns the original task.
- A repeated checkpoint returns its original revision and response.
- A repeated child request creates one child.
- A repeated result commit creates one result.
- A cancellation request is idempotent.
- A new attempt uses a higher fence.

## Failure cases

- An expired Attempt token returns `401`.
- A tampered Attempt token returns `401`.
- An unauthorized capability returns `403 capability_denied`.
- A stale fence cannot checkpoint or commit a result.
- Direct provider and arbitrary internet access fail from the agent.
- A mutable image tag fails admission.
- An incompatible checkpoint schema fails without changing state.
- An unauthorized namespace peer cannot read or change another task.

## Required evidence

Capture these values without secret data:

- Azure deployment name and resource identifiers
- Kubernetes and pinned SpinKube versions
- Agent OCI digest
- SpinApp status and executor
- Old and new pod UIDs
- Task, Attempt, parent, child, and fence identifiers
- Checkpoint and result row counts
- Gateway authorization decisions
- Capability-denial evidence
- Agent environment variable names
- Redacted logs
- Component initialization time
- End-to-end pod readiness time

Do not describe Kubernetes pod readiness as millisecond startup. Report component initialization and pod readiness separately.
