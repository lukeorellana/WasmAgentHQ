#!/usr/bin/env python3
"""Prove portable Kubernetes safeguards with isolated behavioral mutations."""
import hashlib
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[1]
CASES = (
    ("loopback", "scripts/verify-portable-k8s.py",
     " or network.network_address.is_loopback", "",
     "test_rejects_loopback_api_cidr"),
    ("azure-cli", "scripts/deploy-poc.sh",
     'if [[ "${SKIP_AKS_GET_CREDENTIALS}" != true ]]; then',
     'if [[ "${SKIP_AKS_GET_CREDENTIALS}" != true || "${CLUSTER_PROVIDER}" == generic ]]; then',
     "test_generic_deploy_uses_non_loopback_endpoints_and_never_az"),
    ("mutable-agent", "scripts/deploy-poc.sh",
     '[[ "${AGENT_IMAGE}" =~ ${image_pattern} ]]',
     "true", "test_generic_deploy_rejects_mutable_agent"),
    ("azure-identity", "charts/wasmagenthq/templates/controller.tpl",
     '        {{- if and .Values.generalModelProvider.enabled (eq .Values.generalModelProvider.authMode "azure_workload_identity") }}\n        azure.workload.identity/use: "true"\n        {{- end }}',
     '        azure.workload.identity/use: "true"',
     "test_render_rejects_azure_identity"),
)


def main():
    with tempfile.TemporaryDirectory(prefix="portable-k8s-faults-") as directory:
        workspace = Path(directory)
        shutil.copytree(ROOT / "scripts", workspace / "scripts", ignore=shutil.ignore_patterns("__pycache__"))
        shutil.copytree(ROOT / "charts", workspace / "charts")
        shutil.copytree(ROOT / "config" / "spinkube", workspace / "config" / "spinkube")
        (workspace / "infra" / "tests").mkdir(parents=True)
        for name in ("test_portable_k8s.py", "test_scripts.py"):
            shutil.copy2(ROOT / "infra" / "tests" / name, workspace / "infra" / "tests" / name)
        for name, path, old, new, test in CASES:
            target = workspace / path
            original = target.read_bytes()
            old_bytes, new_bytes = old.encode(), new.encode()
            if original.count(old_bytes) != 1:
                raise RuntimeError(f"{name}: mutation must match exactly once")
            digest = hashlib.sha256(original).hexdigest()

            def execute():
                return subprocess.run(
                    [sys.executable, *([f"-{'O' * sys.flags.optimize}"] if sys.flags.optimize else []),
                     "-B", "-m", "unittest", "discover", "-s", "infra/tests",
                     "-p", "test_portable_k8s.py", "-k", test, "-v"],
                    cwd=workspace, text=True, capture_output=True, timeout=90,
                )

            baseline = execute()
            if baseline.returncode or test not in baseline.stderr:
                raise RuntimeError(f"{name}: baseline failed:\n{baseline.stdout}{baseline.stderr}")
            try:
                target.write_bytes(original.replace(old_bytes, new_bytes, 1))
                fault = execute()
                if fault.returncode == 0 or "AssertionError" not in fault.stderr or test not in fault.stderr:
                    raise RuntimeError(f"{name}: mutation not detected:\n{fault.stdout}{fault.stderr}")
            finally:
                target.write_bytes(original)
            if hashlib.sha256(target.read_bytes()).hexdigest() != digest:
                raise RuntimeError(f"{name}: restoration failed")
            restored = execute()
            if restored.returncode or test not in restored.stderr:
                raise RuntimeError(f"{name}: restored test failed:\n{restored.stdout}{restored.stderr}")
            print(f"{name}: baseline passed, fault detected, restoration passed", flush=True)
    print("4 portable fault cases detected")
    return 0


if __name__ == "__main__":
    sys.exit(main())
