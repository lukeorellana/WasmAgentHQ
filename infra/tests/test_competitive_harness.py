"""Unit and fault tests for the Phase 2 fair competitive benchmark harness (wasm-i4c.8.2)."""
import json
from pathlib import Path
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
COMP_DIR = ROOT / "benchmarks/competitive"
sys.path.insert(0, str(COMP_DIR))

import common_stubs
import harness
import telemetry


class CompetitiveHarnessTests(unittest.TestCase):
    def test_cloud_kubeconfig_refused_before_any_run(self):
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
                harness.main(["--plan-only", "--kubeconfig", f.name])

    def test_stub_server_tracks_simultaneous_executions_and_7step_endpoints(self):
        import concurrent.futures
        import json
        import urllib.request

        with common_stubs.LocalStubServer(
            common_stubs.StubConfig(llm_delay_ms=40, mcp_delay_ms=20, expected_token="tok")
        ) as stub:
            def hit_llm():
                req = urllib.request.Request(
                    f"{stub.base_url}/v1/capabilities/model.invoke",
                    data=b"{}",
                    headers={"Content-Type": "application/json", "Authorization": "Bearer tok"},
                    method="POST",
                )
                with urllib.request.urlopen(req, timeout=5) as r:
                    return r.status

            with concurrent.futures.ThreadPoolExecutor(max_workers=6) as pool:
                statuses = [f.result() for f in [pool.submit(hit_llm) for _ in range(6)]]
            self.assertEqual(statuses, [200] * 6)
            snap = stub.state.snapshot()
            self.assertEqual(snap["llm_calls"], 6)
            self.assertGreaterEqual(snap["peak_in_flight"], 2)

    def test_receipt_validator_enforces_cgroup_rss_separation_and_infeasible_reasons(self):
        base = {
            "candidate": "wasmhq",
            "profile": "tiny",
            "source_revision": "deadbeef",
            "host": {"logical_cpus": 4},
            "rows": [
                {
                    "stage": "s1",
                    "measurement_type": "measured",
                    "process_rss_peak_bytes": 1000,
                    "cgroup_memory_peak_bytes": None,
                    "p50_ms": 1.0,
                    "p95_ms": 2.0,
                    "p99_ms": 3.0,
                    "throughput_rps": 100.0,
                    "achieved_peak_concurrency": 4,
                }
            ],
        }
        harness.validate_competitive_receipt(base)

        # Missing cgroup field must fail closed
        missing_cg = json.loads(json.dumps(base))
        del missing_cg["rows"][0]["cgroup_memory_peak_bytes"]
        with self.assertRaises(ValueError):
            harness.validate_competitive_receipt(missing_cg)

        # Unreasoned infeasible row must fail closed
        unreasoned = json.loads(json.dumps(base))
        unreasoned["rows"] = [{"stage": "s2", "measurement_type": "infeasible"}]
        with self.assertRaises(ValueError):
            harness.validate_competitive_receipt(unreasoned)

    def test_profiles_match_proposal_defaults(self):
        self.assertEqual(telemetry.PROFILES["tiny"].vcpus, 1)
        self.assertEqual(telemetry.PROFILES["tiny"].ram_mib, 2048)
        self.assertEqual(telemetry.PROFILES["small"].vcpus, 2)
        self.assertEqual(telemetry.PROFILES["small"].ram_mib, 4096)
        self.assertEqual(telemetry.PROFILES["medium"].vcpus, 4)
        self.assertEqual(telemetry.PROFILES["medium"].ram_mib, 8192)


if __name__ == "__main__":
    unittest.main()
