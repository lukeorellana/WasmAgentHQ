"""Unit tests for the 4-backend Shared Agent Runtime benchmark harness (wasm-i4c.7.5)."""
import importlib.util
from pathlib import Path
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
SPEC = importlib.util.spec_from_file_location(
    "run_shared_runtime_benchmarks", ROOT / "scripts/run-shared-runtime-benchmarks.py"
)
MOD = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(MOD)


class SharedRuntimeBenchmarkHarnessTests(unittest.TestCase):
    def test_plan_only_exposes_all_four_backends_and_scales(self):
        self.assertEqual(MOD.BACKENDS, ("wasm_spin", "rust_container", "rust_shared", "wasm_shared"))
        self.assertEqual(MOD.AGENT_COUNTS, (1, 10, 100, 1000))
        self.assertEqual(MOD.CONCURRENCY_LEVELS, (1, 10, 50, 100))

    def test_cloud_kubeconfig_is_rejected_before_execution(self):
        with tempfile.NamedTemporaryFile("w", suffix=".yaml") as f:
            f.write(
                "current-context: aks-prod\n"
                "clusters:\n"
                "  - name: aks-prod\n"
                "    cluster:\n"
                "      server: https://cluster.azmk8s.io:443\n"
                "contexts:\n"
                "  - name: aks-prod\n"
                "    context:\n"
                "      cluster: aks-prod\n"
            )
            f.flush()
            with self.assertRaises(ValueError):
                MOD.main(["--plan-only", "--kubeconfig", f.name])

    def test_validate_shared_results_rejects_missing_backend_or_unreasoned_infeasible(self):
        bad = {"backends": {"wasm_spin": {}}, "scale_matrix": []}
        with self.assertRaises(ValueError):
            MOD.validate_shared_results(bad)

        unreasoned = {
            "backends": {b: {} for b in MOD.BACKENDS},
            "scale_matrix": [
                {"backend": "wasm_spin", "registered_agents": 1000, "status": "infeasible"},
            ],
        }
        with self.assertRaises(ValueError):
            MOD.validate_shared_results(unreasoned)


if __name__ == "__main__":
    unittest.main()
