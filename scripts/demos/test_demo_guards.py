import importlib.util
import os
from pathlib import Path
import subprocess
import sys
import unittest
from unittest.mock import patch

from demo_guards import validate_evidence


class DemoGuardTests(unittest.TestCase):
    def test_relative_cargo_target_is_normalized_for_build_and_demo(self):
        runner = Path(__file__).with_name("run-zero-key-demos.py")
        spec = importlib.util.spec_from_file_location("demo_runner", runner)
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
        evidence = '{"deniedCapabilityStatus":403,"directEgressBlocked":true,"recoveryOperationCount":2}'
        result = subprocess.CompletedProcess([], 0, stdout=evidence, stderr="")
        env = {
            "TEST_DATABASE_URL": "postgresql://example",
            "CARGO_TARGET_DIR": "target/../relative-target",
        }
        with patch.dict(os.environ, env), patch.object(sys, "argv", [str(runner)]), \
                patch.object(module.subprocess, "run", return_value=result) as run:
            module.main()
        target = (module.ROOT / "relative-target").resolve()
        self.assertEqual(len(run.call_args_list), 6)
        for call in run.call_args_list:
            self.assertEqual(call.kwargs["env"]["CARGO_TARGET_DIR"], str(target))
            self.assertEqual(call.kwargs["cwd"], module.ROOT)
        self.assertEqual(run.call_args_list[-1].args[0], [str(target / "debug/examples/starter_demos")])

    def test_denial_guard(self):
        evidence = {
            "deniedCapabilityStatus": 403,
            "directEgressBlocked": True,
            "recoveryOperationCount": 2,
        }
        validate_evidence(evidence)
        evidence["deniedCapabilityStatus"] = 200
        with self.assertRaises(RuntimeError):
            validate_evidence(evidence)

    def test_protected_provider_targets_are_rejected_before_execution(self):
        runner = Path(__file__).with_name("run-zero-key-demos.py")
        for endpoint in ("https://aks.example", "https://azure.example", "https://shared-platform.example"):
            env = os.environ.copy()
            env.update({
                "TEST_DATABASE_URL": "postgresql://wasmagenthq_ci@127.0.0.1:55432/wahq_v01_t6",
                "CARGO_TARGET_DIR": "/tmp/wahq-target-t6",
                "GENERAL_MODEL_ENDPOINT": endpoint,
                "GENERAL_MODEL_API_KEY": "example-provider-key",
            })
            result = subprocess.run(
                [sys.executable, "-B", str(runner), "--mode", "openai-compatible"],
                env=env, capture_output=True, text=True, timeout=10,
            )
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("invalid or protected model endpoint", result.stderr)
            self.assertNotIn(env["GENERAL_MODEL_API_KEY"], result.stderr)
