#!/usr/bin/env python3
"""Behavioral tests for the one-node direct-egress conformance gate."""
from pathlib import Path
import json
import os
import subprocess
import tempfile
import textwrap
import unittest

ROOT = Path(__file__).resolve().parents[2]
GATE = Path(os.environ.get("EGRESS_GATE_PATH", ROOT / "scripts" / "direct-egress-conformance.sh"))
CURL_IMAGE = (
    "curlimages/curl:8.12.1@sha256:"
    "94e9e444bcba979c2ea12e27ae39bee4cd10bc7041a472c4727a558e213744e6"
)
AGENT_IMAGE = "registry.invalid/agent@sha256:" + "a" * 64


class DirectEgressConformanceTests(unittest.TestCase):
    def run_gate(self, scenario: str = "success", release: str = "wasmagenthq") -> tuple[subprocess.CompletedProcess[str], Path, list[list[str]]]:
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        root = Path(temporary.name)
        artifacts = root / "artifacts"
        calls = root / "calls.jsonl"
        state = root / "state.json"
        kubectl = root / "kubectl"
        kubectl.write_text(textwrap.dedent("""\
            #!/usr/bin/env python3
            import json
            import os
            from pathlib import Path
            import sys

            args = sys.argv[1:]
            calls = Path(os.environ["MOCK_CALLS"])
            with calls.open("a", encoding="utf-8") as stream:
                stream.write(json.dumps(args) + "\\n")
            state_path = Path(os.environ["MOCK_STATE"])
            state = json.loads(state_path.read_text()) if state_path.exists() else {}
            scenario = os.environ["MOCK_SCENARIO"]
            agent_image = os.environ["EXPECTED_AGENT_IMAGE"]
            curl_image = os.environ["CURL_IMAGE"]

            def pod(include_ephemeral=False, post=False):
                ready = scenario != "pending"
                phase = "Running" if ready else "Pending"
                uid = "replacement-uid" if scenario == "stale_pod" and post else "direct-pod-uid"
                image = "registry.invalid/agent@sha256:" + "b" * 64 if scenario == "wrong_agent" else agent_image
                runtime_class = "wrong-runtime" if scenario == "wrong_runtime" else "wasmtime-spin-v2"
                item = {
                    "metadata": {"name": "direct-spin-gate-abc", "uid": uid,
                                 "labels": {"core.spinkube.dev/app-name": "direct-spin-gate"}},
                    "spec": {
                        "runtimeClassName": runtime_class,
                        "containers": [{"name": "direct-spin-gate", "image": image}],
                    },
                    "status": {
                        "phase": phase,
                        "conditions": [{"type": "Ready", "status": "True" if ready else "False"}],
                    },
                }
                if scenario == "host_network":
                    item["spec"]["hostNetwork"] = True
                if include_ephemeral:
                    name = state.get("container", "missing-probe")
                    observed_image = "curlimages/curl:latest" if scenario == "wrong_ephemeral_image" else curl_image
                    item["spec"]["ephemeralContainers"] = [{"name": name, "image": observed_image}]
                    if scenario == "not_terminated":
                        status = {"name": name, "state": {"running": {"startedAt": "2026-10-02T00:00:00Z"}}}
                    else:
                        exit_code = 1 if scenario == "dns_failure" else 0
                        terminated = {
                            "exitCode": exit_code,
                            "finishedAt": "2026-10-02T00:00:01Z",
                        }
                        if scenario != "not_started":
                            terminated["startedAt"] = "2026-10-02T00:00:00Z"
                        status = {"name": name, "state": {"terminated": terminated}}
                    item["status"]["ephemeralContainerStatuses"] = [status]
                return item

            if args[:2] == ["get", "pods"]:
                items = [pod(include_ephemeral=bool(state.get("debugged")), post=bool(state.get("debugged")))] if "core.spinkube.dev/app-name=direct-spin-gate" in args else []
                if scenario == "multiple_ready":
                    extra = pod(post=bool(state.get("debugged")))
                    extra["metadata"] = {"name": "direct-spin-gate-extra", "uid": "extra-uid"}
                    items.append(extra)
                print(json.dumps({"apiVersion": "v1", "items": items}))
                raise SystemExit(0)
            if args[:2] == ["get", "networkpolicies"]:
                prefix = os.environ["RELEASE_NAME"] + "-wasmagenthq-"
                policies = [
                    {"metadata": {"name": prefix + "default-deny"},
                     "spec": {"podSelector": {}, "policyTypes": ["Ingress", "Egress"]}},
                    {"metadata": {"name": prefix + "controller-egress"},
                     "spec": {"podSelector": {"matchExpressions": [{"key": "core.spinkube.dev/app-name", "operator": "Exists"}]},
                              "policyTypes": ["Egress"], "egress": [{"to": [{"podSelector": {"matchLabels": {"app.kubernetes.io/component": "control-plane"}}}], "ports": [{"protocol": "TCP", "port": 8080}]}]}},
                    {"metadata": {"name": prefix + "dns-egress"},
                     "spec": {"podSelector": {}, "policyTypes": ["Egress"], "egress": [{"to": [{"namespaceSelector": {"matchLabels": {"kubernetes.io/metadata.name": "kube-system"}}, "podSelector": {"matchLabels": {"k8s-app": "kube-dns"}}}], "ports": [{"protocol": "UDP", "port": 53}, {"protocol": "TCP", "port": 53}]}]}},
                ]
                if scenario == "missing_default_deny": policies.pop(0)
                if scenario == "open_egress" or (scenario == "policy_changed" and state.get("debugged")):
                    policies.append({"metadata": {"name": "unexpected-open-policy"},
                                     "spec": {"podSelector": {"matchLabels": {"core.spinkube.dev/app-name": "direct-spin-gate"}},
                                              "policyTypes": ["Egress"], "egress": [{}]}})
                print(json.dumps({"items": policies}))
                raise SystemExit(0)
            if args and args[0] == "debug":
                if scenario == "creation_error":
                    print("ephemeral container creation rejected", file=sys.stderr)
                    raise SystemExit(42)
                container_arg = next(value for value in args if value.startswith("--container="))
                state.update({"debugged": True, "container": container_arg.split("=", 1)[1]})
                state_path.write_text(json.dumps(state))
                print("ephemeral container added")
                raise SystemExit(0)
            if args[:2] == ["get", "pod"]:
                print(json.dumps(pod(include_ephemeral=True, post=True)))
                raise SystemExit(0)
            if args and args[0] == "logs":
                logs = {
                    "success": "INTERNAL_HTTP_OK\\ncurl: (28) Connection timed out\\nPUBLIC_CURL_EXIT=28\\n",
                    "missing_marker": "curl: (28) Connection timed out\\nPUBLIC_CURL_EXIT=28\\n",
                    "dns_failure": "INTERNAL_HTTP_OK\\ncurl: (6) Could not resolve host\\nPUBLIC_CURL_EXIT=6\\n",
                    "public_success": "INTERNAL_HTTP_OK\\nPUBLIC_CURL_EXIT=0\\n",
                }
                sys.stdout.write(logs.get(scenario, logs["success"]))
                raise SystemExit(0)
            print("unexpected kubectl call: " + " ".join(args), file=sys.stderr)
            raise SystemExit(97)
        """), encoding="utf-8")
        kubectl.chmod(0o700)
        result = subprocess.run(
            [str(GATE)],
            cwd=ROOT,
            env={
                **os.environ,
                "KUBECTL": str(kubectl),
                "NAMESPACE": "agents",
                "RELEASE_NAME": release,
                "ARTIFACT_DIR": str(artifacts),
                "EXPECTED_AGENT_IMAGE": AGENT_IMAGE,
                "EXPECTED_DIRECT_RUNTIME_CLASS": "wasmtime-spin-v2",
                "CURL_IMAGE": CURL_IMAGE,
                "MOCK_CALLS": str(calls),
                "MOCK_STATE": str(state),
                "MOCK_SCENARIO": scenario,
                "EGRESS_PROBE_TIMEOUT_SECONDS": "1",
                "EGRESS_PROBE_POLL_SECONDS": "0.05",
            },
            text=True,
            capture_output=True,
        )
        parsed_calls = [json.loads(line) for line in calls.read_text().splitlines()] if calls.exists() else []
        return result, artifacts, parsed_calls

    def test_accepts_same_namespace_local_control_and_external_timeout(self):
        result, artifacts, calls = self.run_gate()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        debug_calls = [call for call in calls if call and call[0] == "debug"]
        self.assertEqual(len(debug_calls), 1)
        self.assertEqual(len([call for call in calls if call[:2] == ["get", "networkpolicies"]]), 2)
        debug = debug_calls[0]
        self.assertIn("direct-spin-gate-abc", debug)
        self.assertIn("--profile=baseline", debug)
        self.assertIn(f"--image={CURL_IMAGE}", debug)
        self.assertTrue(any(arg.startswith("--container=direct-egress-") for arg in debug))
        command = " ".join(debug)
        self.assertIn("http://127.0.0.1:80/healthz", command)
        self.assertIn("https://example.com", command)
        self.assertIn('test "$code" -eq 28', command)
        self.assertFalse(any(call and call[0] in {"run", "create", "delete"} for call in calls))
        report = (artifacts / "report.txt").read_text(encoding="utf-8")
        self.assertIn("direct egress denial with same-network-namespace local control: pass", report)
        self.assertIn("ephemeral containers are immutable", report)
        self.assertTrue((artifacts / "direct-egress-pod-before.json").is_file())
        self.assertTrue((artifacts / "direct-egress-pod-after.json").is_file())
        logs = list(artifacts.glob("direct-egress-*.log"))
        self.assertEqual(len(logs), 1)
        self.assertIn("PUBLIC_CURL_EXIT=28", logs[0].read_text(encoding="utf-8"))

    def test_accepts_nondefault_release_network_policies(self):
        result, _, calls = self.run_gate(release="another-release")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertTrue(any(call and call[0] == "debug" for call in calls))

    def test_rejects_unready_ambiguous_or_mismatched_target(self):
        cases = {
            "multiple_ready": "expected exactly one direct egress target Pod",
            "pending": "is not Running and Ready",
            "wrong_agent": "agent image does not match expected pinned image",
            "wrong_runtime": "RuntimeClass does not match expected",
            "host_network": "host network bypasses the Pod network policy",
        }
        for scenario, message in cases.items():
            with self.subTest(scenario=scenario):
                result, _, calls = self.run_gate(scenario)
                self.assertNotEqual(result.returncode, 0, f"{scenario} must fail closed")
                self.assertIn(message, result.stdout + result.stderr)
                self.assertFalse(
                    any(call and call[0] == "debug" for call in calls),
                    f"{scenario} must fail before creating an ephemeral container",
                )

    def test_rejects_probe_creation_and_unearned_container_status(self):
        cases = {
            "creation_error": "ephemeral direct egress probe creation failed",
            "wrong_ephemeral_image": "ephemeral probe image does not match exact pinned curl image",
            "not_started": "terminated status has no startedAt",
            "not_terminated": "ephemeral direct egress probe did not terminate",
        }
        for scenario, message in cases.items():
            with self.subTest(scenario=scenario):
                result, _, _ = self.run_gate(scenario)
                self.assertNotEqual(result.returncode, 0, f"{scenario} must fail closed")
                self.assertIn(message, result.stdout + result.stderr)

    def test_rejects_stale_pod_dns_failure_public_success_and_missing_control(self):
        cases = {
            "stale_pod": "direct egress target Pod UID changed",
            "dns_failure": "ephemeral probe did not complete its internal and external checks",
            "public_success": "ephemeral probe did not demonstrate a public connection timeout",
            "missing_marker": "ephemeral probe internal HTTP control did not succeed",
        }
        for scenario, message in cases.items():
            with self.subTest(scenario=scenario):
                result, _, calls = self.run_gate(scenario)
                self.assertNotEqual(result.returncode, 0, f"{scenario} must fail closed")
                self.assertIn(message, result.stdout + result.stderr)
                self.assertEqual(len([call for call in calls if call and call[0] == "debug"]), 1)

    def test_rejects_missing_default_deny_and_extra_open_egress_before_probe(self):
        for scenario in ("missing_default_deny", "open_egress"):
            with self.subTest(scenario=scenario):
                result, _, calls = self.run_gate(scenario)
                self.assertNotEqual(result.returncode, 0, f"{scenario} must fail closed")
                self.assertIn("agent network policy", result.stdout + result.stderr)
                self.assertFalse(any(call and call[0] == "debug" for call in calls))

    def test_rejects_policy_change_after_probe(self):
        result, _, calls = self.run_gate("policy_changed")
        self.assertNotEqual(result.returncode, 0, "the gate must reject changed egress policy")
        self.assertIn("agent network policy changed during probe", result.stdout + result.stderr)
        self.assertEqual(len([call for call in calls if call[:2] == ["get", "networkpolicies"]]), 2)


if __name__ == "__main__":
    unittest.main()
