"""Offline unit tests for the enforced small-node Kubernetes validation harness (wasm-i4c.9.4)."""
import importlib.util
from pathlib import Path
import tempfile
import unittest

import yaml

ROOT = Path(__file__).resolve().parents[2]
SPEC = importlib.util.spec_from_file_location(
    "k8s_small_node_val", ROOT / "scripts/run-k8s-small-node-validation.py"
)
assert SPEC and SPEC.loader
MOD = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(MOD)


class SmallNodeK8sValidationTests(unittest.TestCase):
    def test_refuses_cloud_and_non_loopback_kubeconfigs(self):
        with tempfile.TemporaryDirectory() as tmp:
            bad = Path(tmp) / "cloud.yaml"
            bad.write_text(
                yaml.safe_dump({
                    "current-context": "aks-prod",
                    "contexts": [{"name": "aks-prod", "context": {"cluster": "aks-prod"}}],
                    "clusters": [{"name": "aks-prod", "cluster": {"server": "https://cluster.azmk8s.io:443"}}],
                }),
                encoding="utf-8",
            )
            with self.assertRaises(ValueError):
                MOD.validate_isolated_kubeconfig(bad)

            non_loopback = Path(tmp) / "kind-remote.yaml"
            non_loopback.write_text(
                yaml.safe_dump({
                    "current-context": "kind-remote",
                    "contexts": [{"name": "kind-remote", "context": {"cluster": "kind-remote"}}],
                    "clusters": [{"name": "kind-remote", "cluster": {"server": "https://10.0.0.5:6443"}}],
                }),
                encoding="utf-8",
            )
            with self.assertRaises(ValueError):
                MOD.validate_isolated_kubeconfig(non_loopback)

            good = Path(tmp) / "kind-local.yaml"
            good.write_text(
                yaml.safe_dump({
                    "current-context": "kind-wasmagenthq-bench-smallnode",
                    "contexts": [{"name": "kind-wasmagenthq-bench-smallnode", "context": {"cluster": "kind-local"}}],
                    "clusters": [{"name": "kind-local", "cluster": {"server": "https://127.0.0.1:45123"}}],
                }),
                encoding="utf-8",
            )
            self.assertEqual(MOD.validate_isolated_kubeconfig(good), "kind-wasmagenthq-bench-smallnode")

    def test_receipt_validator_requires_enforced_cgroup_limits_and_recovery(self):
        valid = {
            "schema_version": "k8s-small-node-v1",
            "kube_context": "kind-wasmagenthq-bench-smallnode",
            "pods": {
                "wasm-worker": {"enforced": True, "cgroup_memory_max_bytes": 536870912, "cgroup_memory_current_bytes": 31457280, "process_rss_bytes": 29360128},
                "control-plane": {"enforced": True, "cgroup_memory_max_bytes": 268435456, "cgroup_memory_current_bytes": 16777216, "process_rss_bytes": 12582912},
                "postgresql": {"enforced": True, "cgroup_memory_max_bytes": 1073741824, "cgroup_memory_current_bytes": 83886080, "process_rss_bytes": 79691776},
            },
            "memory_summary": {"worker_rss_bytes": 29360128, "complete_stack_cgroup_bytes": 132120576},
            "pod_kill_recovery": {"recovered": True, "recovery_ms": 2450.0},
        }
        self.assertEqual(MOD.validate_receipt(valid), [])

        unenforced = {**valid, "pods": {**valid["pods"], "wasm-worker": {"enforced": False}}}
        self.assertTrue(any("not enforced" in p for p in MOD.validate_receipt(unenforced)))

    def test_v2_receipt_requires_node_budget_continuous_telemetry_and_durable_recovery(self):
        v2 = {
            "schema_version": "k8s-small-node-v2",
            "budget": "small-4g",
            "kube_context": "kind-wasmagenthq-bench-smallnode",
            "node_budget": {"node_limit_enforced": True, "requested_node_memory_bytes": 4294967296},
            "pods": {
                "wasm-worker": {"enforced": True, "cgroup_memory_max_bytes": 536870912, "cgroup_memory_current_bytes": 31457280, "process_rss_bytes": 29360128},
                "control-plane": {"enforced": True, "cgroup_memory_max_bytes": 268435456, "cgroup_memory_current_bytes": 16777216, "process_rss_bytes": 12582912},
                "postgresql": {"enforced": True, "cgroup_memory_max_bytes": 1073741824, "cgroup_memory_current_bytes": 83886080, "process_rss_bytes": 79691776},
            },
            "memory_summary": {"worker_rss_bytes": 29360128, "complete_stack_cgroup_bytes": 132120576},
            "continuous_telemetry": {"sample_count": 25},
            "sustained_worker_http_load": {
                "c10": {"completed_ok": 1000},
                "c50": {"completed_ok": 1000},
                "c100": {"completed_ok": 1000},
            },
            "durable_kill_recovery": {
                "recovered": True,
                "registration_reconciled": True,
                "checkpoint_preserved": True,
                "zero_duplicate_committed_effects": True,
            },
        }
        self.assertEqual(MOD.validate_receipt(v2), [])

        bad_node = {**v2, "node_budget": {"node_limit_enforced": False}}
        self.assertTrue(any("node_limit_enforced" in p for p in MOD.validate_receipt(bad_node)))

        bad_durable = {**v2, "durable_kill_recovery": {**v2["durable_kill_recovery"], "zero_duplicate_committed_effects": False}}
        self.assertTrue(any("durable_kill_recovery" in p for p in MOD.validate_receipt(bad_durable)))

    def test_deploy_small_node_stack_builds_real_wit_normal_agent_package(self):
        script_text = (ROOT / "scripts/run-k8s-small-node-validation.py").read_text(encoding="utf-8")
        self.assertIn('"-p", "wasmagenthq-wit-normal-agent"', script_text)
        self.assertIn("wasmagenthq_wit_normal_agent.wasm", script_text)

    def test_configmap_uses_kubectl_create_to_avoid_annotation_limit(self):
        script_text = (ROOT / "scripts/run-k8s-small-node-validation.py").read_text(encoding="utf-8")
        self.assertIn('["kubectl", "create", "-f", "-"]', script_text)
        self.assertNotIn('runner.run(["kubectl", "apply", "-f", "-"], env=env, input_text=cm_yaml)', script_text)

    def test_deploys_wasmagent_cr_and_transition_idempotency_key_in_body(self):
        script_text = (ROOT / "scripts/run-k8s-small-node-validation.py").read_text(encoding="utf-8")
        self.assertIn('"kind": "WasmAgent"', script_text)
        self.assertNotIn('"kind": "AgentDefinition"', script_text)
        self.assertIn('"idempotencyKey": f"k8s-durable-wait-{task_id}"', script_text)
        self.assertIn('"idempotencyKey": f"k8s-durable-resume-{task_id}"', script_text)
        self.assertIn('"idempotencyKey": f"k8s-durable-complete-{task_id}"', script_text)
        self.assertIn('"idempotencyKey": f"k8s-durable-dup-{task_id}"', script_text)

    def test_workflow_is_manual_pinned_and_always_tears_down(self):
        wf_path = ROOT / ".github/workflows/k8s-small-node-validation.yml"
        wf = yaml.safe_load(wf_path.read_text(encoding="utf-8"))
        triggers = wf.get("on") or wf.get(True)
        self.assertIn("workflow_dispatch", triggers)
        inputs = triggers["workflow_dispatch"]["inputs"]
        self.assertIn("mode", inputs)
        self.assertEqual(inputs["mode"]["default"], "live")
        steps = wf["jobs"]["small-node-validation"]["steps"]
        run_step = [s for s in steps if s.get("name") == "Provision isolated kind + Cilium cluster and run small-node validation"]
        self.assertEqual(len(run_step), 1)
        self.assertIn("--provision-and-execute", run_step[0]["run"])
        teardown = [s for s in steps if s.get("name") == "Tear down isolated resources"]
        self.assertEqual(len(teardown), 1)
        self.assertEqual(teardown[0].get("if"), "always()")
        self.assertIn("--teardown", teardown[0]["run"])


if __name__ == "__main__":
    unittest.main()
