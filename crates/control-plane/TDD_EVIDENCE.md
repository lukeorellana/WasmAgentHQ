# Strict TDD RED evidence

Each behavior slice was introduced as a failing integration test before its implementation.

| Slice | RED command | Expected failure observed |
|---|---|---|
| Signed task tokens | `cargo test --test token` | `unresolved import wasmagenthq_control_plane::token` |
| Journal state machine | `cargo test --test journal_state` | `could not find journal in wasmagenthq_control_plane` |
| CRDs/status/SpinKube | `cargo test --test api_runtime` | missing `api` and `runtime_spin` modules |
| Capability gateway | `cargo test --test gateway` | missing `gateway` module |
| Worker dispatch | `cargo test --test scheduler` | missing `scheduler` module |
| PostgreSQL contract | `cargo test --test postgres_contract` | missing `postgres` module |
| Cross-component invocation contract | `cargo test --test protocol_contract scheduler_invocation_is_accepted_by_agent_core -- --exact --nocapture` | `left: 400`, `right: 200`; scheduler payload was rejected as `invalid_request` |
| Bounded dispatch timeout | `cargo test --test scheduler request_timeout_is_bounded_below_lease_duration -- --exact --nocapture` | no associated function `request_timeout`; no associated function `lease_duration` |
| Operation replay/conflict | `cargo test --test postgres_contract completed_operation_replays_only_for_the_exact_payload -- --exact --nocapture` | unresolved imports `OperationRecord`, `OperationReservation`, and `classify_operation` |
| Shared gateway result | `cargo test --test gateway model_invoke_returns_deterministic_provider_neutral_output -- --exact --nocapture` | `called Option::unwrap() on a None value` because `result.text` was absent |
| Waiting delegation policy | `cargo test --test scheduler waiting_delegation_uses_the_loaded_child_agent_policy -- --exact --nocapture` | unresolved import `scheduler::delegated_child_policy` |
| Configured Spin runtime | `cargo test --test api_runtime spinkube_manifest_is_digest_pinned_single_replica_and_cluster_ip_only -- --exact --nocapture` | unresolved import `runtime_spin::SpinKubeConfig`; `build_spin_app` took 3 arguments instead of 4 |

The raw command output was also captured during development under `/tmp/wasmagenthq-red-*.log`; those machine-local files are intentionally not committed.

## Issue #3 independent-review correction evidence

These correction slices used behavioral REDs (not compilation failures):

| Slice | Named RED/GREEN test | Behavioral RED observed |
|---|---|---|
| Immutable AgentTask source binding | `agent_task_source_binding_survives_api_deserialization` | round-trip `agentRef` lost `runtimeRevision` and `runtimeServiceName` |
| Retained source policy | `runtime_manifest_retains_source_policy_after_logical_agent_recreation` | revision A had no `wasmagenthq.io/policy-snapshot` |
| Pre-first-reconcile A→B race | `controller_requires_one_nonempty_namespace` then `task_created_for_a_before_first_reconcile_never_dispatches_to_b` | controller source still loaded the current logical agent; completed regression then proved A accepted and B rejected |
| Complete runtime identity | `complete_runtime_security_configuration_changes_revision_identity` | differing gateway/service-account/pull-secret configurations produced the same revision |
| Immutable runtime mismatch | `same_revision_runtime_spec_mismatch_is_rejected_not_mutated` | stale hash and then a forged unchanged annotation over a changed security spec were accepted |
| Gateway runtime guard | `dispatch_fails_closed_when_snapshotted_runtime_is_missing_or_mismatched` | a mutated service account still passed dispatch validation |
| Admission binding and real producers | `generated_crds_reject_live_agent_spec_and_identity_updates` plus `test_deploy_applies_two_valid_agents_then_coordinator_task` | CRD and deployment task omitted source revision/service binding |
| Live proof harness | `test_live_aks_runtime_recreation_scenario_is_executable_and_focused` | focused AKS scenario script was absent |

The earlier source-count linkage proof was insufficient: a disabled worker condition kept the same call text. The correction makes `AgentHttpClient::invoke` accept a private-field `DispatchTarget`; `Worker::run_once` obtains that target only through `DispatchTarget::for_snapshot`. A deliberate, compilable fault replaced the target constructor's revision check with unconditional acceptance. The named `task_created_for_a_before_first_reconcile_never_dispatches_to_b` test failed on its behavioral assertion `revision B must not create a dispatch target for task A`; restoring the check made it pass. The live AKS A→B exercise remains required.
