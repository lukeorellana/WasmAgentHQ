#!/usr/bin/env python3
"""Prove isolated conformance guards using mutations in a temporary repository copy."""
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile


ROOT = Path(__file__).resolve().parents[1]
TARGET = Path("scripts/run-kind-cilium-conformance.py")
CASES = (
    ("default-cni-disabled",
     'if config["networking"].get("disableDefaultCNI") is not True:',
     "if False:",
     "infra.tests.test_non_azure_conformance.KindCiliumPlanTests.test_render_guard_rejects_disabled_or_missing_cni_enforcement"),
    ("protected-target-refusal",
     "if UNSAFE_TARGET.search(cluster_name) or UNSAFE_TARGET.search(kubeconfig):",
     "if False:",
     "infra.tests.test_non_azure_conformance.KindCiliumPlanTests.test_protected_targets_are_rejected"),
    ("conformance-pass-required",
     'if "CONFORMANCE PASS" not in lines:',
     "if False:",
     "infra.tests.test_non_azure_conformance.KindCiliumExecutionTests.test_execute_missing_conformance_pass_fails_closed"),
)


def main():
    with tempfile.TemporaryDirectory(prefix="non-azure-faults-") as temp:
        copy = Path(temp) / "repository"
        shutil.copytree(ROOT, copy, ignore=shutil.ignore_patterns(
            ".git", ".artifacts", "target", "__pycache__", "conformance-results"))
        target = copy / TARGET
        original = target.read_text(encoding="utf-8")
        for name, old, new, test in CASES:
            if original.count(old) != 1:
                raise RuntimeError(f"{name}: mutation target must be unique")
            command = [sys.executable, "-B", "-m", "unittest", test, "-v"]

            def run():
                return subprocess.run(command, cwd=copy, text=True, capture_output=True, timeout=120)

            baseline = run()
            if baseline.returncode != 0:
                raise RuntimeError(f"{name}: baseline failed:\n{baseline.stdout}{baseline.stderr}")
            try:
                target.write_text(original.replace(old, new, 1), encoding="utf-8")
                fault = run()
                if fault.returncode == 0 or "AssertionError" not in fault.stderr or "SyntaxError" in fault.stderr:
                    raise RuntimeError(f"{name}: mutation was not caught behaviorally:\n{fault.stdout}{fault.stderr}")
            finally:
                target.write_text(original, encoding="utf-8")
            restored = run()
            if restored.returncode != 0 or target.read_text(encoding="utf-8") != original:
                raise RuntimeError(f"{name}: restoration failed:\n{restored.stdout}{restored.stderr}")
            print(f"{name}: baseline passed, fault detected, restoration passed")
    return 0


if __name__ == "__main__":
    sys.exit(main())
