#!/usr/bin/env python3
"""Verify offline benchmark guards by removing them in a temporary copy."""
import hashlib
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[1]
CASES = (
    ("aks-target-refusal",
     'FORBIDDEN = ("aks", "azure", "shared-platform", "azmk8s.io", "kubelogin",\n'
     '             "login.microsoftonline.com")',
     "FORBIDDEN = ()",
     "test_execute_refuses_unsafe_targets_before_collector"),
    ("fixed-vs-marginal-overhead-separation",
     "set(fixed) != set(COMPONENTS)",
     "False",
     "test_fixed_and_marginal_must_be_separate"),
    ("missing-metric-fail-closed",
     'if value is None:\n        raise ValueError(f"missing metric: {name}")',
     "if value is None:\n        return",
     "test_missing_metric_is_rejected"),
)


def main():
    with tempfile.TemporaryDirectory(prefix="wasm-benchmark-faults-") as directory:
        workspace = Path(directory) / "repo"
        shutil.copytree(
            ROOT, workspace,
            ignore=shutil.ignore_patterns(".git", "target", "__pycache__", ".artifacts",
                                          "conformance-results"),
        )
        source = workspace / "scripts/run-benchmarks.py"
        for name, old, new, test in CASES:
            original = source.read_bytes()
            old_bytes = old.encode()
            if original.count(old_bytes) != 1:
                raise RuntimeError(f"{name}: mutation must match exactly once")
            digest = hashlib.sha256(original).hexdigest()

            def execute():
                command = [sys.executable]
                if sys.flags.optimize:
                    command.append(f"-{'O' * sys.flags.optimize}")
                command.extend(["-B", "-m", "unittest", "discover", "-s", "infra/tests",
                                "-p", "test_benchmarks.py", "-k", test, "-v"])
                return subprocess.run(command, cwd=workspace, capture_output=True,
                                      text=True, timeout=90)

            baseline = execute()
            if baseline.returncode or f"{test} " not in baseline.stderr:
                raise RuntimeError(f"{name}: baseline failed:\n{baseline.stdout}{baseline.stderr}")
            try:
                source.write_bytes(original.replace(old_bytes, new.encode(), 1))
                fault = execute()
                if (fault.returncode == 0 or "AssertionError" not in fault.stderr
                        or f"{test} " not in fault.stderr):
                    raise RuntimeError(f"{name}: fault not detected:\n{fault.stdout}{fault.stderr}")
            finally:
                source.write_bytes(original)
            if hashlib.sha256(source.read_bytes()).hexdigest() != digest:
                raise RuntimeError(f"{name}: restoration failed")
            restored = execute()
            if restored.returncode or f"{test} " not in restored.stderr:
                raise RuntimeError(f"{name}: restored test failed:\n{restored.stdout}{restored.stderr}")
            print(f"{name}: baseline passed, fault detected, restoration passed", flush=True)
    print("3 offline benchmark guard faults detected")
    return 0


if __name__ == "__main__":
    sys.exit(main())
