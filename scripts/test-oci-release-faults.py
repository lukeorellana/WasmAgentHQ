#!/usr/bin/env python3
"""Prove release guards by removing them in an isolated temporary copy."""
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[1]
CASES = (
    (
        "pvc-retention-guard",
        "charts/wasmagenthq/templates/postgresql.tpl",
        "  persistentVolumeClaimRetentionPolicy:\n    whenDeleted: Retain\n    whenScaled: Retain\n",
        "",
        "test_chart_accepts_release",
    ),
    (
        "digest-pin-guard",
        "scripts/release-oci-pipeline.py",
        "if not DIGEST.fullmatch(value):",
        "if False:",
        "test_rejects_mutable_controller_digest",
    ),
    (
        "ghcr-registry-guard",
        "scripts/release-oci-pipeline.py",
        'if registry != "ghcr.io":',
        "if False:",
        "test_rejects_untrusted_registry",
    ),
)


def run_test(workspace: Path, test: str) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        [sys.executable, "-B", "-m", "unittest", "discover", "-s", "infra/tests",
         "-p", "test_oci_release.py", "-k", test, "-v"],
        cwd=workspace, capture_output=True, text=True, timeout=120,
    )


def main() -> None:
    with tempfile.TemporaryDirectory(prefix="wasm-oci-faults-") as directory:
        workspace = Path(directory)
        shutil.copytree(ROOT / "charts/wasmagenthq", workspace / "charts/wasmagenthq")
        for path in ("scripts/release-oci-pipeline.py", "infra/tests/test_oci_release.py"):
            destination = workspace / path
            destination.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(ROOT / path, destination)
        for name, relative, old, new, test in CASES:
            path = workspace / relative
            original = path.read_text(encoding="utf-8")
            if original.count(old) != 1:
                raise RuntimeError(f"{name}: expected exactly one guard")
            baseline = run_test(workspace, test)
            if baseline.returncode or "Ran 1 test" not in baseline.stderr:
                raise RuntimeError(f"{name}: baseline failed using {sys.executable}:\n{baseline.stdout}{baseline.stderr}")
            try:
                path.write_text(original.replace(old, new), encoding="utf-8")
                removed = run_test(workspace, test)
                if removed.returncode == 0 or "Ran 1 test" not in removed.stderr or "AssertionError" not in removed.stderr:
                    raise RuntimeError(f"{name}: removal did not fail its assertion:\n{removed.stdout}{removed.stderr}")
            finally:
                path.write_text(original, encoding="utf-8")
            restored = run_test(workspace, test)
            if restored.returncode or "Ran 1 test" not in restored.stderr:
                raise RuntimeError(f"{name}: restoration failed:\n{restored.stdout}{restored.stderr}")
            print(f"{name}: baseline passed, removal failed, restoration passed", flush=True)


if __name__ == "__main__":
    main()
