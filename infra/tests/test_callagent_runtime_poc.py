"""Tests for the Phase 7 runtime-independent CallAgent common client POC (wasm-i4c.8.6)."""
import importlib.util
from pathlib import Path
import sys
import unittest

ROOT = Path(__file__).resolve().parents[2]
SPEC = importlib.util.spec_from_file_location(
    "callagent_poc_client", ROOT / "benchmarks/competitive/callagent-poc/client.py"
)
assert SPEC and SPEC.loader
MOD = importlib.util.module_from_spec(SPEC)
sys.modules[SPEC.name] = MOD
SPEC.loader.exec_module(MOD)


class CallAgentCommonClientTests(unittest.TestCase):
    def test_common_client_runs_uniform_scenario_across_all_four_backends(self):
        adapters = [
            MOD.WasmHQAdapter(),
            MOD.GolemAdapter(),
            MOD.WasmCloudAdapter(),
            MOD.RivetAdapter(),
        ]
        for adapter in adapters:
            with self.subTest(backend=adapter.backend_name):
                client = MOD.CallAgentCommonClient(adapter)
                summary = client.run_voice_delegation_scenario()
                self.assertTrue(summary["unauthorized_tool_denied"])
                self.assertEqual(summary["cancelled_status"], "cancelled")
                self.assertEqual(summary["resumed_result"]["approvedBy"], "luke")
                self.assertEqual(summary["approval_events"], ["waiting_approval", "completed"])
                self.assertGreaterEqual(summary["native_capability_count"], 3)


if __name__ == "__main__":
    unittest.main()
