#!/usr/bin/env python3
"""Offline tests for the kind and Cilium conformance configuration."""
import json
import hashlib
import importlib.util
import io
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from contextlib import redirect_stdout
from unittest import mock

import yaml


ROOT = Path(__file__).resolve().parents[2]
RUNNER = ROOT / "scripts" / "run-kind-cilium-conformance.py"
spec = importlib.util.spec_from_file_location("kind_cilium_runner", RUNNER)
runner = importlib.util.module_from_spec(spec)
spec.loader.exec_module(runner)

PASS_OUTPUT = """\
no provider credential in agent env/logs: pass
durable task state after Spin pod replacement: pass
direct egress denial with same-network-namespace local control: pass pod=gate uid=abc container=probe
postgres survival: pass original_uid=old replacement_uid=new pvc_uid=pvc
CONFORMANCE PASS
"""


class FakeRunner:
    def __init__(self, smoke=PASS_OUTPUT, ready=True, policy="default"):
        self.calls = []
        self.smoke = smoke
        self.ready = ready
        self.policy = policy
        self.registry_exists = False
        self.token = ""

    def run(self, command, *, env, input_text=None, cwd=ROOT):
        self.calls.append((command, env.copy(), input_text))
        cmd = [Path(command[0]).name, *command[1:]]
        if cmd[:3] == ["kind", "get", "clusters"]:
            return ""
        if cmd[:4] == ["docker", "ps", "-a", "--format"]:
            return "wasmagenthq-conformance-registry\n" if self.registry_exists else ""
        if cmd[:2] == ["docker", "run"]:
            self.registry_exists = True
            self.token = cmd[cmd.index("--label") + 1].split("=", 1)[1]
        if cmd[:3] == ["docker", "inspect", "-f"]:
            return self.token
        if cmd[:3] == ["docker", "rm", "-f"]:
            self.registry_exists = False
        if cmd[:5] == ["kubectl", "-n", "kube-system", "get", "pods"]:
            conditions = [{"type": "Ready", "status": "True"}] if self.ready else []
            return json.dumps({"items": [{"metadata": {"name": "cilium-123"},
                                          "spec": {"nodeName": "wasmagenthq-conformance-control-plane"},
                                          "status": {"phase": "Running", "conditions": conditions}}]})
        if cmd[:5] == ["kubectl", "-n", "kube-system", "get", "configmap"]:
            return "default"
        if cmd[:4] == ["kubectl", "-n", "kube-system", "exec"]:
            return json.dumps({"policy-enforcement": self.policy})
        if cmd[:3] == ["kubectl", "get", "storageclass"]:
            return json.dumps({"items": [{"metadata": {"name": "standard", "annotations": {
                "storageclass.kubernetes.io/is-default-class": "true"}}, "provisioner": "rancher.io/local-path"}]})
        if cmd[:3] == ["kubectl", "get", "nodes"]:
            return json.dumps({"items": [{"metadata": {"name": "wasmagenthq-conformance-control-plane"},
                                          "status": {"nodeInfo": {"kubeletVersion": "v1.30.4"}}}]})
        if cmd[0] == "curl":
            digest = "a" if "/controller/" in cmd[-1] else "b"
            return "HTTP/1.1 200 OK\r\nDocker-Content-Digest: sha256:" + digest * 64 + "\r\n"
        if cmd[0].startswith("python") and "verify-portable-k8s.py" in " ".join(cmd):
            return self.smoke
        return ""


class KindCiliumPlanTests(unittest.TestCase):
    def run_plan(self, *args, kubeconfig=""):
        return subprocess.run(
            [sys.executable, "-B", str(RUNNER), *args],
            cwd=ROOT, env={**os.environ, "KUBECONFIG": kubeconfig},
            text=True, capture_output=True,
        )

    def test_rendered_plan_is_isolated_and_pinned(self):
        result = self.run_plan("--render-only")
        self.assertEqual(result.returncode, 0, result.stderr)
        plan = json.loads(result.stdout)
        self.assertIs(plan["cluster"]["networking"]["disableDefaultCNI"], True)
        self.assertEqual(plan["cluster"]["networking"]["kubeProxyMode"], "iptables")
        self.assertEqual(plan["cilium"]["values"]["policyEnforcementMode"], "default")
        self.assertEqual(plan["cilium"]["values"]["ipam"]["mode"], "kubernetes")
        self.assertRegex(plan["cilium"]["version"], r"^\d+\.\d+\.\d+$")
        for image in (plan["cluster"]["nodes"][0]["image"], plan["registry_image"]):
            self.assertRegex(image, r"^[^@]+@sha256:[0-9a-f]{64}$")
        for tool in plan["tools"].values():
            self.assertRegex(tool["version"], r"^v\d+\.\d+\.\d+$")
            self.assertRegex(tool["sha256"], r"^[0-9a-f]{64}$")
        self.assertNotRegex(result.stdout.lower(), r"azure|aks|shared-platform")

    def test_protected_targets_are_rejected(self):
        for name in ("aks-prod-example", "azure-production", "some-aks"):
            with self.subTest(name=name):
                result = self.run_plan("--cluster-name", name)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("protected", result.stderr)
        result = self.run_plan(kubeconfig="/tmp/azure-config")
        self.assertNotEqual(result.returncode, 0)
        with tempfile.TemporaryDirectory() as directory:
            kubeconfig = Path(directory) / "config"
            kubeconfig.write_text("current-context: aks-prod-example\n", encoding="utf-8")
            self.assertNotEqual(self.run_plan(kubeconfig=str(kubeconfig)).returncode, 0)

    def test_render_guard_rejects_disabled_or_missing_cni_enforcement(self):
        rendered = runner.plan()
        for value in (False, None):
            with self.subTest(value=value):
                rendered["cluster"]["networking"]["disableDefaultCNI"] = value
                with self.assertRaisesRegex(ValueError, "default CNI"):
                    runner.validate_plan(rendered["cluster"], rendered["cilium"])
        rendered["cluster"]["networking"]["disableDefaultCNI"] = True
        rendered["cilium"]["values"]["policyEnforcementMode"] = "never"
        with self.assertRaisesRegex(ValueError, "NetworkPolicy"):
            runner.validate_plan(rendered["cluster"], rendered["cilium"])

    def test_workflow_contract(self):
        text = (ROOT / ".github/workflows/non-azure-k8s-conformance.yml").read_text()
        workflow = yaml.safe_load(text)
        self.assertIn("workflow_dispatch", workflow.get("on", workflow.get(True)))
        self.assertEqual(workflow["permissions"], {"contents": "read"})
        self.assertNotRegex(text.lower(), r"secrets\.|azure/|azure_[a-z]")
        steps = workflow["jobs"]["conformance"]["steps"]
        self.assertEqual(workflow["jobs"]["conformance"]["runs-on"], "ubuntu-latest")
        for step in steps:
            if "uses" in step:
                self.assertRegex(step["uses"], r"^[^@]+@[0-9a-f]{40}$")
        self.assertTrue(any("--execute --receipt-out /tmp/non-azure-conformance-receipt.json" in s.get("run", "") for s in steps))
        self.assertTrue(any(s.get("uses", "").startswith("actions/upload-artifact@") and
                            s.get("with", {}).get("path") == "/tmp/non-azure-conformance-receipt.json" for s in steps))
        self.assertTrue(any("--teardown" in s.get("run", "") and s.get("if") == "always()" for s in steps))


class KindCiliumExecutionTests(unittest.TestCase):
    KIND_CONTENT = b"fake kind executable"

    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.directory = Path(self.temp.name) / "state"
        self.receipt = Path(self.temp.name) / "receipt.json"
        patcher = mock.patch.object(runner, "state_directory", return_value=self.directory)
        patcher.start()
        self.addCleanup(patcher.stop)
        patcher = mock.patch.dict(runner.TOOLS, {
            "kind": {**runner.TOOLS["kind"], "sha256": hashlib.sha256(self.KIND_CONTENT).hexdigest()},
        })
        patcher.start()
        self.addCleanup(patcher.stop)

    def prepare_assets(self, directory, rendered):
        (directory / "kind").write_bytes(self.KIND_CONTENT)

    def execute(self, fake):
        runner.execute("wasmagenthq-conformance", self.receipt, fake,
                       asset_preparer=self.prepare_assets)

    def test_execute_happy_path_and_secret_redaction(self):
        fake = FakeRunner(smoke=PASS_OUTPUT + "ignored secret example\n")
        with redirect_stdout(io.StringIO()) as stdout:
            self.execute(fake)
        receipt = json.loads(self.receipt.read_text())
        self.assertEqual(self.receipt.stat().st_mode & 0o077, 0)
        self.assertEqual(receipt["checks"], {**{name: True for name in runner.CHECK_LINES}, "conformance_pass": True})
        self.assertEqual(receipt["not_verified_by_conformance_sh"], ["unauthorized_capability_denied", "expired_lease_fenced"])
        self.assertEqual(receipt["storage_class"], "standard")
        self.assertEqual(receipt["kubernetes_version"], "v1.30.4")
        self.assertTrue(receipt["conformance_passed"])
        self.assertRegex(receipt["agent_image_digest"], r"^localhost:5001/.+@sha256:[0-9a-f]{64}$")
        smoke = next((command, env) for command, env, _ in fake.calls if "--smoke" in command)
        for secret in (smoke[1]["POSTGRES_PASSWORD"], smoke[1]["TASK_TOKEN_SECRET"], "ignored secret example"):
            self.assertNotIn(secret, self.receipt.read_text() + stdout.getvalue())
        self.assertEqual(smoke[1]["KUBECONFIG"], str(self.directory / "kubeconfig"))
        self.assertTrue(any("bootstrap-spinkube.sh" in call[0][0] for call in fake.calls))
        self.assertTrue(any(call[0][:3] == ["docker", "network", "connect"] for call in fake.calls))

    def test_execute_and_teardown_cli_with_runner(self):
        fake = FakeRunner()
        with mock.patch.object(runner, "prepare_assets", self.prepare_assets), \
             mock.patch.dict(os.environ, {"KUBECONFIG": ""}), redirect_stdout(io.StringIO()):
            self.assertEqual(runner.main(["--execute", "--receipt-out", str(self.receipt)], fake), 0)
            self.assertTrue(self.receipt.exists())
            self.assertEqual(runner.main(["--teardown"], fake), 0)
        self.assertFalse(self.directory.exists())

    def test_execute_missing_conformance_pass_fails_closed(self):
        fake = FakeRunner(smoke=PASS_OUTPUT.replace("CONFORMANCE PASS\n", ""))
        with self.assertRaisesRegex(ValueError, "CONFORMANCE PASS"):
            self.execute(fake)
        self.assertFalse(self.receipt.exists())

    def test_execute_missing_each_check_fails_closed(self):
        for line in PASS_OUTPUT.splitlines()[:-1]:
            with self.subTest(line=line):
                with self.assertRaisesRegex(ValueError, "conformance evidence missing"):
                    runner.checks_from_output(PASS_OUTPUT.replace(line + "\n", ""))
        with self.assertRaises(ValueError):
            runner.checks_from_output(PASS_OUTPUT.replace("CONFORMANCE PASS", "not CONFORMANCE PASS"))

    def test_execute_missing_cilium_readiness_fails_closed(self):
        fake = FakeRunner(ready=False)
        with self.assertRaisesRegex(ValueError, "Cilium agent pod is not ready"):
            self.execute(fake)
        self.assertFalse(self.receipt.exists())
        self.assertFalse(any("--smoke" in call[0] for call in fake.calls))

    def test_execute_rejects_disabled_realized_cilium_policy(self):
        fake = FakeRunner(policy="never")
        with self.assertRaisesRegex(ValueError, "policy enforcement is not active"):
            self.execute(fake)
        self.assertFalse(self.receipt.exists())

    def test_execute_refuses_stale_receipt(self):
        self.receipt.write_text("old receipt", encoding="utf-8")
        fake = FakeRunner()
        with self.assertRaisesRegex(ValueError, "already exists"):
            self.execute(fake)
        self.assertEqual(fake.calls, [])
        self.assertEqual(self.receipt.read_text(encoding="utf-8"), "old receipt")

    def test_execute_refuses_dangling_receipt_symlink(self):
        target = self.receipt.with_name("missing.json")
        self.receipt.symlink_to(target)
        fake = FakeRunner()
        with self.assertRaisesRegex(ValueError, "already exists"):
            self.execute(fake)
        self.assertEqual(fake.calls, [])
        self.assertFalse(target.exists())
        self.assertFalse(self.directory.exists())

    def test_execute_refuses_receipt_created_after_initial_check(self):
        target = self.receipt.with_name("target.json")
        target.write_text("unchanged", encoding="utf-8")

        class RacingRunner(FakeRunner):
            def run(inner_self, command, **kwargs):
                result = super().run(command, **kwargs)
                if "--smoke" in command:
                    self.receipt.symlink_to(target)
                return result

        with self.assertRaises(FileExistsError):
            self.execute(RacingRunner())
        self.assertTrue(self.receipt.is_symlink())
        self.assertEqual(target.read_text(encoding="utf-8"), "unchanged")

    def test_failed_cluster_creation_is_recorded_and_torn_down(self):
        class FailingRunner(FakeRunner):
            def run(inner_self, command, **kwargs):
                result = super().run(command, **kwargs)
                if [Path(command[0]).name, *command[1:3]] == ["kind", "create", "cluster"]:
                    raise ValueError("kind create failed")
                return result

        fake = FailingRunner()
        with self.assertRaisesRegex(ValueError, "kind create failed"):
            self.execute(fake)
        state = json.loads((self.directory / "state.json").read_text(encoding="utf-8"))
        self.assertIs(state["cluster"], True)
        with mock.patch.dict(os.environ, {"KUBECONFIG": ""}), redirect_stdout(io.StringIO()):
            self.assertEqual(runner.main(["--teardown"], fake), 0)
        self.assertTrue(any(Path(c[0][0]).name == "kind" and c[0][1:3] == ["delete", "cluster"] for c in fake.calls))
        self.assertTrue(any(c[0][:3] == ["docker", "rm", "-f"] for c in fake.calls))
        self.assertFalse(self.directory.exists())

    def test_teardown_refuses_symlinked_state_directory(self):
        target = Path(self.temp.name) / "target"
        target.mkdir(mode=0o700)
        self.directory.symlink_to(target, target_is_directory=True)
        fake = FakeRunner()
        with self.assertRaisesRegex(ValueError, "state directory"):
            runner.teardown("wasmagenthq-conformance", fake)
        self.assertEqual(fake.calls, [])
        self.assertTrue(target.is_dir())
        self.directory.unlink()
        self.directory.symlink_to(target / "missing", target_is_directory=True)
        with self.assertRaisesRegex(ValueError, "state directory"):
            runner.teardown("wasmagenthq-conformance", fake)
        self.assertEqual(fake.calls, [])

    def test_teardown_refuses_unsafe_state_directory(self):
        self.directory.mkdir(mode=0o700)
        fake = FakeRunner()
        for mode in (0o710, 0o701):
            with self.subTest(mode=oct(mode)):
                self.directory.chmod(mode)
                with self.assertRaisesRegex(ValueError, "state directory"):
                    runner.teardown("wasmagenthq-conformance", fake)
        self.directory.chmod(0o700)
        with mock.patch.object(runner.os, "getuid", return_value=os.getuid() + 1):
            with self.assertRaisesRegex(ValueError, "state directory"):
                runner.teardown("wasmagenthq-conformance", fake)
        self.assertEqual(fake.calls, [])
        self.assertTrue(self.directory.exists())

    def test_teardown_refuses_symlinked_state_or_kind(self):
        self.directory.mkdir(mode=0o700)
        state_file = self.directory / "state.json"
        kind_file = self.directory / "kind"
        state_file.write_text(json.dumps({"cluster": True, "registry": False}), encoding="utf-8")
        kind_file.write_bytes(self.KIND_CONTENT)
        fake = FakeRunner()
        for path in (state_file, kind_file):
            for dangling in (False, True):
                with self.subTest(path=path.name, dangling=dangling):
                    content = path.read_bytes()
                    target = Path(self.temp.name) / "link-target"
                    if not dangling:
                        target.write_bytes(content)
                    path.unlink()
                    path.symlink_to(target)
                    with self.assertRaisesRegex(ValueError, "symlinks"):
                        runner.teardown("wasmagenthq-conformance", fake)
                    self.assertEqual(fake.calls, [])
                    path.unlink()
                    path.write_bytes(content)
                    if target.exists():
                        target.unlink()

    def test_teardown_refuses_tampered_kind(self):
        self.directory.mkdir(mode=0o700)
        state_file = self.directory / "state.json"
        state_file.write_text(json.dumps({"cluster": True, "registry": False}), encoding="utf-8")
        (self.directory / "kind").write_bytes(b"tampered")
        fake = FakeRunner()
        with self.assertRaisesRegex(ValueError, "checksum mismatch"):
            runner.teardown("wasmagenthq-conformance", fake)
        self.assertEqual(fake.calls, [])
        self.assertIs(json.loads(state_file.read_text(encoding="utf-8"))["cluster"], True)

    def test_teardown_only_owned_resources(self):
        fake = FakeRunner()
        with redirect_stdout(io.StringIO()):
            self.execute(fake)
            runner.teardown("wasmagenthq-conformance", fake)
            runner.teardown("wasmagenthq-conformance", fake)
        self.assertFalse(self.directory.exists())
        self.assertTrue(any(Path(c[0][0]).name == "kind" and c[0][1:3] == ["delete", "cluster"] for c in fake.calls))
        self.assertTrue(any(c[0][:3] == ["docker", "rm", "-f"] for c in fake.calls))

    def test_subprocess_failure_does_not_log_secrets(self):
        secret = "secret-must-not-leak"
        completed = subprocess.CompletedProcess(["kubectl"], 1, stdout=secret, stderr=f"failure detail: {secret}")
        with mock.patch.object(runner.subprocess, "run", return_value=completed):
            with self.assertRaises(ValueError) as error:
                runner.CommandRunner().run(["kubectl"], env={"TASK_TOKEN_SECRET": secret})
        self.assertNotIn(secret, str(error.exception))
        self.assertIn("[REDACTED]", str(error.exception))
        self.assertIn("failure detail:", str(error.exception))

    def test_cilium_plan_enables_node_cidr_matching_for_kind_apiserver(self):
        rendered = runner.plan()
        self.assertEqual(rendered["cilium"]["values"]["policyCIDRMatchMode"], ["nodes"])


if __name__ == "__main__":
    unittest.main()
