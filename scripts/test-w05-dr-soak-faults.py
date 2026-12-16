#!/usr/bin/env python3
"""Behavioral fault tests for W-05 production graduation recovery guards."""
from __future__ import annotations

import importlib.util
import json
from pathlib import Path
import sys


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
        ("expired-approval-secret-hygiene", test_expired_approval_and_secret_hygiene),
        ("zero-duplicate-and-stale-lease", test_zero_duplicate_commits_and_stale_lease),
        ("helm-rollback-parity", test_helm_rollback_parity_and_revision_rendering),
    )
    for name, test in tests:
        test()
        print(f"{name}: baseline passed, fault detected, restoration passed")
    print("5 W-05 offline DR/SOAK fault guards passed")
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except AssertionError as error:
        print(f"W-05 fault test failed: {error}", file=sys.stderr)
        raise
