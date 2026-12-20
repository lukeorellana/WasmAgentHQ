#!/usr/bin/env python3
"""Behavioral fault tests for W-05 production graduation recovery guards."""
from __future__ import annotations

import hashlib
import importlib.util
import json
from pathlib import Path
import sys
import tempfile
from unittest import mock

import yaml


ROOT = Path(__file__).resolve().parents[1]
SPEC = importlib.util.spec_from_file_location(
    "w05_drill", ROOT / "scripts/run-w05-dr-soak-drill.py"
)
if SPEC is None or SPEC.loader is None:
    raise RuntimeError("cannot load W-05 drill runner")
DRILL = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(DRILL)


def check(condition: bool, message: str) -> None:
    if not condition:
        raise AssertionError(message)


def _sample_hex(label: str) -> str:
    return hashlib.sha256(label.encode("utf-8")).hexdigest()


def _valid_live_receipt() -> dict:
    return DRILL.assemble_live_receipt(
        cluster_name="wasmagenthq-w05-kind",
        preflight={"cluster_name": "wasmagenthq-w05-kind", "docker": True},
        cluster_digests={
            "cluster_digest": f"sha256:{_sample_hex('cluster')}",
            "node_digest": f"sha256:{_sample_hex('node')}",
            "cilium_digest": f"sha256:{_sample_hex('cilium')}",
            "docker_digest": f"sha256:{_sample_hex('docker')}",
        },
        postgres_result={
            "executed": True,
            "verifier": "scripts/verify-postgres-restore.py",
            "pg_dump_sha256": _sample_hex("pg_dump"),
            "pg_restore_sha256": _sample_hex("pg_restore"),
            "tables_verified": 14,
            "schema_parity_passed": True,
            "rejected_task_id": "task-rejected-1",
            "completed_task_id": "task-completed-1",
        },
        post_restore={
            "completed_task_intact": True,
            "rejected_approval_intact": True,
            "post_restore_approve_rejected_http_status": 409,
            "expired_approval_rejected_after_restore": True,
        },
        kill_recovery={
            "controller_pod_killed": "wasmagenthq-controller-0",
            "worker_pod_killed": "wasm-worker-0",
            "rollout_ms": 1450.2,
            "stale_lease_reclaim_passed": True,
            "new_fence": 2,
            "stale_fence_commit_rejected": True,
            "registration_reconciliation_passed": True,
            "checkpoint_preserved": True,
            "committed_transition_count": 1,
            "zero_duplicate_committed_transitions": True,
        },
        soak_result={
            "live": True,
            "live_measurements": True,
            "execution": "live_kind_cilium_soak",
            "requested_duration_hours": 4.0,
            "duration_hours": 4.01,
            "foreground_samples": 12000,
            "foreground_ok": 12000,
            "foreground_errors": 0,
            "background_tasks": 500,
            "background_completed": 500,
            "background_errors": 0,
            "latency_ms": {"p50": 12.1, "p95": 28.4, "p99": 41.0},
            "error_rate": 0.0,
            "peak_worker_rss_mib": 142.5,
            "steady_worker_rss_mib": 135.0,
            "telemetry_summary": {"sample_count": 960},
            "oom_kill_events": 0,
        },
        helm_result={
            "baseline_revision": 1,
            "candidate_revision": 2,
            "final_revision": 3,
            "rollback_values_parity_passed": True,
            "routing_healthy_after_rollback": True,
            "rollback_verified": True,
            "helm_history_sha256": _sample_hex("helm_history"),
            "credentials_in_receipt": 0,
        },
        node_budget_info={"node_limit_enforced": True, "node_container": "wasmagenthq-w05-kind-control-plane"},
    )


def test_unsafe_cluster_targets_are_refused() -> None:
    for cluster, kubeconfig in (
        ("aks", ""),
        ("wasmagenthq-w05-azure", ""),
        ("wasmagenthq-w05-kind", "/aks/shared-platform/kubeconfig"),
    ):
        try:
            DRILL.validate_target(cluster, kubeconfig)
        except DRILL.DrillError:
            pass
        else:
            raise AssertionError(f"unsafe cluster target was accepted: {cluster}")
    DRILL.validate_target("wasmagenthq-w05-kind", "")


def test_fabricated_live_receipt_is_rejected() -> None:
    receipt = {
        "schema": "w05-dr-soak-recovery/v1",
        "bead": "wasm-i4c.10.4",
        "execution_mode": "live_kind_cilium",
        "live_kind_cluster_executed": True,
        "kind": {"live_measurements": True},
        "evidence_digests": {},
        "soak": {"live": True, "duration_hours": 4},
    }
    problems = DRILL.validate_receipt(receipt)
    check(bool(problems), "live-kind receipt with no real digests was accepted")
    check(
        any("evidence" in problem or "digest" in problem or "kind" in problem
            for problem in problems),
        "live-kind validator did not identify missing evidence",
    )


def test_live_receipt_assembly_and_digest_validation() -> None:
    baseline = _valid_live_receipt()
    check(DRILL.validate_receipt(baseline) == [],
          f"valid assembled live receipt was rejected: {DRILL.validate_receipt(baseline)}")

    # Fault 1: Missing or non-hex digest must fail closed.
    for key in ("cluster_digest", "node_digest", "cilium_digest", "docker_digest"):
        mutated = json.loads(json.dumps(baseline))
        mutated["kind"][key] = "sha256:not-a-digest"
        problems = DRILL.validate_receipt(mutated)
        check(any(key in p for p in problems), f"bad {key} was accepted")

    for key in ("pg_dump", "pg_restore", "helm_history", "kind_cluster"):
        mutated = json.loads(json.dumps(baseline))
        mutated["evidence_digests"][key] = "sha256:1234"
        problems = DRILL.validate_receipt(mutated)
        check(any(key in p for p in problems), f"bad {key} evidence digest was accepted")

    # Fault 2: Short soak (< 4h) or OOMKill events must fail closed.
    short_soak = json.loads(json.dumps(baseline))
    short_soak["soak"]["duration_hours"] = 3.5
    check(any("four hours" in p for p in DRILL.validate_receipt(short_soak)),
          "live soak under 4 hours was accepted")

    oom_soak = json.loads(json.dumps(baseline))
    oom_soak["soak"]["oom_kill_events"] = 1
    check(any("OOMKill" in p for p in DRILL.validate_receipt(oom_soak)),
          "live soak with OOMKill was accepted")

    # Fault 3: High foreground or background error rate must fail closed.
    high_fg_err = json.loads(json.dumps(baseline))
    high_fg_err["soak"]["error_rate"] = 0.05
    check(any("foreground error_rate" in p for p in DRILL.validate_receipt(high_fg_err)),
          "live soak with 5% foreground error_rate was accepted")

    high_bg_err = json.loads(json.dumps(baseline))
    high_bg_err["soak"]["background_errors"] = 25
    high_bg_err["soak"]["background_completed"] = 475
    check(any("background error rate" in p for p in DRILL.validate_receipt(high_bg_err)),
          "live soak with 5% background error rate was accepted")

    zero_fg = json.loads(json.dumps(baseline))
    zero_fg["soak"]["foreground_ok"] = 0
    check(any("zero successful foreground" in p for p in DRILL.validate_receipt(zero_fg)),
          "live soak with zero successful foreground calls was accepted")

    # Fault 4: Unverified Helm rollback must fail closed.
    bad_helm = json.loads(json.dumps(baseline))
    bad_helm["helm"]["rollback_verified"] = False
    check(any("Helm rollback" in p for p in DRILL.validate_receipt(bad_helm)),
          "live receipt without verified Helm rollback was accepted")


def test_run_kind_mode_always_tears_down_and_returns_valid_receipt() -> None:
    teardown_calls: list[str] = []

    class FakeKindSetup:
        class CommandRunner:
            pass

        @staticmethod
        def teardown(cluster_name: str, _runner) -> None:
            teardown_calls.append(cluster_name)

    class FakeSmallNode:
        @staticmethod
        def deploy_small_node_stack(cluster_name: str, budget: str, namespace: str):
            return (
                Path("/tmp/fake-kind-kubeconfig"),
                "fake-admin-secret-value",
                "fake-app-api-secret-value",
                _sample_hex("wasm"),
                {"node_limit_enforced": True, "node_container": f"{cluster_name}-control-plane"},
            )

        @staticmethod
        def validate_isolated_kubeconfig(_path: Path) -> str:
            return "kind-wasmagenthq-w05-kind"

        @staticmethod
        def register_agent(*_args, **_kwargs) -> None:
            return None

    class FakeProc:
        def poll(self):
            return None

        def terminate(self):
            return None

        def wait(self, timeout=None):
            return 0

        def kill(self):
            return None

    args = type("Args", (), {
        "cluster_name": "wasmagenthq-w05-kind",
        "namespace": "wasmagenthq-system",
        "budget": "small-4g",
        "kind_soak_hours": 4.0,
    })()

    def fake_load_module(_name: str, rel_path: str):
        if rel_path.endswith("run-kind-cilium-conformance.py"):
            return FakeKindSetup
        if rel_path.endswith("run-k8s-small-node-validation.py"):
            return FakeSmallNode
        raise AssertionError(f"unexpected module load: {rel_path}")

    sample = _valid_live_receipt()
    with (
        mock.patch.object(DRILL, "live_kind_preflight", return_value=sample["preflight"]),
        mock.patch.object(DRILL, "load_module", side_effect=fake_load_module),
        mock.patch.object(DRILL, "collect_cluster_evidence_digests", return_value={
            k: sample["kind"][k] for k in ("cluster_digest", "node_digest", "cilium_digest", "docker_digest")
        }),
        mock.patch.object(DRILL, "start_port_forward", return_value=FakeProc()),
        mock.patch.object(DRILL, "wait_for_http_ok", return_value=None),
        mock.patch.object(DRILL, "execute_live_postgres_backup_restore", return_value={
            "executed": True,
            "verifier": "scripts/verify-postgres-restore.py",
            "pg_dump_sha256": _sample_hex("pg_dump"),
            "pg_restore_sha256": _sample_hex("pg_restore"),
            "tables_verified": 14,
            "schema_parity_passed": True,
            "rejected_task_id": "t-rej",
            "completed_task_id": "t-comp",
        }),
        mock.patch.object(DRILL, "verify_post_restore_tasks", return_value={
            "completed_task_intact": True,
            "rejected_approval_intact": True,
            "post_restore_approve_rejected_http_status": 409,
            "expired_approval_rejected_after_restore": True,
        }),
        mock.patch.object(DRILL, "execute_live_controller_and_worker_kill_recovery", return_value=sample["recovery"]),
        mock.patch.object(DRILL, "run_live_soak_loop", return_value=sample["soak"]),
        mock.patch.object(DRILL, "execute_live_helm_upgrade_and_rollback", return_value=sample["helm"]),
    ):
        receipt = DRILL.run_kind_mode(args)
    check(teardown_calls == ["wasmagenthq-w05-kind"], "run_kind_mode did not tear down cluster on success")
    check(DRILL.validate_receipt(receipt) == [], f"run_kind_mode receipt invalid: {DRILL.validate_receipt(receipt)}")
    check("fake-admin-secret-value" not in json.dumps(receipt), "admin secret leaked into live receipt")
    check("fake-app-api-secret-value" not in json.dumps(receipt), "app API secret leaked into live receipt")

    verifier = DRILL.load_postgres_verifier()
    raw_toc = "1; 1259 16385 TABLE public tasks wasmagenthq\n"
    formatted_toc = DRILL.format_restore_toc(raw_toc)
    check(formatted_toc.startswith("; PostgreSQL database dump\n"),
          "format_restore_toc must prepend PostgreSQL dump header when omitted")
    check(DRILL.format_restore_toc(formatted_toc) == formatted_toc,
          "format_restore_toc must not duplicate existing PostgreSQL dump header")
    check("tasks" in verifier.toc_tables(formatted_toc, "TABLE"),
          "formatted TOC must preserve TABLE entries")

    check(DRILL.DEFAULT_BUDGET == "medium-8g", "W-05 kind soak default budget must be medium-8g to avoid starving kind kube-apiserver/etcd")
    check(DRILL.BACKGROUND_TASK_INTERVAL_SECONDS >= 10.0, "background task pacing must be >= 10s to avoid flooding kind etcd")

    # Verify idempotent retry preserves the exact Idempotency-Key across transient 500/409 and stops on 400.
    seen_keys: list[str] = []
    responses = iter([
        (500, {"error": "internal"}),
        (409, {"error": "agent_not_ready"}),
        (200, {"taskId": "task-retried-1"}),
    ])

    def fake_http_json(_method, _url, body=None, headers=None, timeout=15.0):
        seen_keys.append((headers or {}).get("Idempotency-Key", ""))
        return next(responses)

    with mock.patch.object(DRILL, "http_json", side_effect=fake_http_json):
        st, created, retries = DRILL.submit_task_with_idempotent_retry(
            "http://127.0.0.1:18090",
            {"Authorization": "Bearer test"},
            {"agent": "coordinator", "input": {"objective": "retry-test"}},
            "w05-idem-key-1",
            retry_delays=(0.0, 0.0),
            sleep_fn=lambda _s: None,
        )
    check(st == 200 and created.get("taskId") == "task-retried-1", "idempotent retry did not recover from transient 500/409")
    check(retries == 2, f"expected 2 retries, got {retries}")
    check(seen_keys == ["w05-idem-key-1", "w05-idem-key-1", "w05-idem-key-1"], "Idempotency-Key changed across retries")

    # Non-transient 400 must not retry.
    with mock.patch.object(DRILL, "http_json", return_value=(400, {"error": "invalid_body"})):
        st_bad, _, retries_bad = DRILL.submit_task_with_idempotent_retry(
            "http://127.0.0.1:18090",
            {"Authorization": "Bearer test"},
            {"agent": "coordinator"},
            "w05-idem-key-2",
            retry_delays=(0.0, 0.0),
            sleep_fn=lambda _s: None,
        )
    check(st_bad == 400 and retries_bad == 0, "non-transient 400 must not retry")

    # Fault: Failure mid-run must still invoke teardown in finally.
    teardown_calls.clear()
    with (
        mock.patch.object(DRILL, "live_kind_preflight", return_value=sample["preflight"]),
        mock.patch.object(DRILL, "load_module", side_effect=fake_load_module),
        mock.patch.object(DRILL, "collect_cluster_evidence_digests", side_effect=DRILL.DrillError("injected boom")),
    ):
        try:
            DRILL.run_kind_mode(args)
        except DRILL.DrillError:
            pass
        else:
            raise AssertionError("injected failure did not raise DrillError")
    check(teardown_calls == ["wasmagenthq-w05-kind"], "run_kind_mode did not tear down cluster on failure")


def test_w05_workflow_is_manual_ubuntu_isolated_and_tears_down() -> None:
    wf_path = ROOT / ".github/workflows/w05-dr-soak-drill.yml"
    check(wf_path.is_file(), "missing .github/workflows/w05-dr-soak-drill.yml")
    raw_text = wf_path.read_text(encoding="utf-8")
    wf = yaml.safe_load(raw_text)

    triggers = wf.get("on") or wf.get(True)
    check(isinstance(triggers, dict) and list(triggers.keys()) == ["workflow_dispatch"],
          f"workflow must be workflow_dispatch only, got: {triggers}")
    soak_input = triggers["workflow_dispatch"]["inputs"]["soak_hours"]
    check(str(soak_input.get("default")) == "4.0", "soak_hours default must be 4.0")

    check(wf.get("permissions") == {"contents": "read"}, "workflow permissions must be contents: read")

    job = wf["jobs"]["w05-dr-soak-drill"]
    check(job.get("runs-on") == "ubuntu-latest", "workflow must run on ubuntu-latest")
    check(job.get("timeout-minutes") == 330, "workflow timeout-minutes must be 330")

    steps = job["steps"]
    run_steps = [s for s in steps if "run-w05-dr-soak-drill.py" in str(s.get("run", "")) and "--mode kind" in str(s.get("run", ""))]
    check(len(run_steps) == 1, "workflow must have one live kind run step")
    check("--kind-soak-hours" in run_steps[0]["run"], "workflow must pass --kind-soak-hours")
    check("${{ inputs.soak_hours }}" in run_steps[0]["run"], "workflow must forward inputs.soak_hours")

    upload_steps = [s for s in steps if "actions/upload-artifact@" in str(s.get("uses", ""))]
    check(len(upload_steps) == 1, "workflow must upload verified receipt artifact")

    teardown_steps = [s for s in steps if s.get("if") == "always()" and "--mode teardown" in str(s.get("run", ""))]
    check(len(teardown_steps) == 1, "workflow must tear down kind cluster under if: always()")

    install_steps = [s for s in steps if "cilium version --client" in str(s.get("run", ""))]
    check(len(install_steps) == 1, "workflow must verify installed cilium CLI")
    check('export PATH="$RUNNER_TEMP/w05-bin:$PATH"' in install_steps[0]["run"],
          "workflow must prepend $RUNNER_TEMP/w05-bin to PATH before running cilium version in the same step")

    # Never target Shared AKS or Azure login in this workflow.
    lower_text = raw_text.lower()
    for forbidden in ("az aks", "azure/login", "shared-platform", "azmk8s.io"):
        check(forbidden not in lower_text, f"workflow references forbidden cloud target: {forbidden}")


def test_expired_approval_and_secret_hygiene() -> None:
    recovery = DRILL.deterministic_recovery_verify()
    check(recovery["expired_approval_rejected_after_restore"],
          "expired approval remained usable after restore")
    check(recovery["zero_duplicate_committed_transitions"],
          "restore recovery allowed duplicate committed transitions")

    receipt = DRILL.offline_receipt(
        type("Args", (), {})()
    )
    text = json.dumps(receipt, sort_keys=True)
    for secret in (
        "W05_OFFLINE_DUMMY_POSTGRES",
        "postgresql://dummy.invalid/W05_OFFLINE_DUMMY",
        "W05_OFFLINE_DUMMY_TOKEN",
    ):
        check(secret not in text, f"restored secret leaked into receipt: {secret}")
    check(receipt["credentials"]["receipt_contains_sensitive_values"] is False,
          "receipt credential leakage flag is incorrect")


def test_zero_duplicate_commits_and_stale_lease() -> None:
    recovery = DRILL.deterministic_recovery_verify()
    check(recovery["new_fence"] == 2,
          "lease recovery did not advance the monotonic fence")
    check(recovery["stale_fence_commit_rejected"],
          "stale fence commit was accepted")
    check(recovery["committed_transition_count"] == 1,
          "committed transition replay was duplicated")


def test_helm_rollback_parity_and_revision_rendering() -> None:
    helm = DRILL.helm_offline_verify()
    check(helm["candidate_revision_rendered"],
          "Helm candidate revision did not render distinctly")
    check(helm["rollback_values_parity_passed"],
          "Helm rollback did not restore baseline values/rendering")
    check(helm["credentials_in_receipt"] == 0,
          "Helm credentials leaked into receipt")


def main() -> int:
    tests = (
        ("unsafe-cluster-targets", test_unsafe_cluster_targets_are_refused),
        ("fabricated-live-receipt", test_fabricated_live_receipt_is_rejected),
        ("live-receipt-assembly-and-digests", test_live_receipt_assembly_and_digest_validation),
        ("run-kind-mode-teardown-and-receipt", test_run_kind_mode_always_tears_down_and_returns_valid_receipt),
        ("w05-workflow-configuration", test_w05_workflow_is_manual_ubuntu_isolated_and_tears_down),
        ("expired-approval-secret-hygiene", test_expired_approval_and_secret_hygiene),
        ("zero-duplicate-and-stale-lease", test_zero_duplicate_commits_and_stale_lease),
        ("helm-rollback-parity", test_helm_rollback_parity_and_revision_rendering),
    )
    for name, test in tests:
        test()
        print(f"{name}: baseline passed, fault detected, restoration passed")
    print(f"{len(tests)} W-05 DR/SOAK fault guards passed")
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except AssertionError as error:
        print(f"W-05 fault test failed: {error}", file=sys.stderr)
        raise
