#!/usr/bin/env python3
# sdlc-allow-source-read: Reads command-double JSON logs and emitted probe payloads, not production source.
"""Behavioral tests for the post-Helm direct-gate policy proof."""
from pathlib import Path
import json
import os
import subprocess
import tempfile
import textwrap
import unittest

ROOT = Path(__file__).resolve().parents[2]
GATE = ROOT / "scripts" / "direct-gate-network-proof.py"
CURL_IMAGE = (
    "curlimages/curl:8.12.1@sha256:"
    "94e9e444bcba979c2ea12e27ae39bee4cd10bc7041a472c4727a558e213744e6"
)
AGENT_IMAGE = "registry.invalid/agent@sha256:" + "a" * 64


class DirectGateNetworkProofTests(unittest.TestCase):
    def run_gate(self, scenario: str = "success") -> tuple[subprocess.CompletedProcess[str], list[list[str]]]:
        self.assertTrue(GATE.is_file(), "post-Helm direct-gate proof executable is required")
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        root = Path(temporary.name)
        calls = root / "calls.jsonl"
        state = root / "state.json"
        kubectl = root / "kubectl"
        kubectl.write_text(textwrap.dedent("""\
            #!/usr/bin/env python3
            import base64
            import json
            import os
            from pathlib import Path
            import sys

            raw = sys.argv[1:]
            calls = Path(os.environ["MOCK_CALLS"])
            with calls.open("a", encoding="utf-8") as stream:
                stream.write(json.dumps(raw) + "\\n")
            args = list(raw)
            if args[:2] == ["-n", "agents"]:
                args = args[2:]
            scenario = os.environ["MOCK_SCENARIO"]
            state_path = Path(os.environ["MOCK_STATE"])
            state = json.loads(state_path.read_text()) if state_path.exists() else {
                "label": scenario == "stale_label", "probes": {}, "policy_reads": 0,
            }
            image = os.environ["EXPECTED_AGENT_IMAGE"]
            curl_image = os.environ["CURL_IMAGE"]

            def save():
                state_path.write_text(json.dumps(state), encoding="utf-8")

            def owner(kind, name, uid):
                return {"apiVersion": "apps/v1", "kind": kind, "name": name,
                        "uid": uid, "controller": True}

            def deployment(name, uid, revision):
                return {
                    "apiVersion": "apps/v1", "kind": "Deployment",
                    "metadata": {"name": name, "namespace": "agents", "uid": uid,
                                 "generation": 2,
                                 "annotations": {"deployment.kubernetes.io/revision": revision}},
                    "spec": {"template": {"spec": {"containers": [{"name": name, "image": image}]}}},
                    "status": {"observedGeneration": 2, "readyReplicas": 1,
                               "updatedReplicas": 1, "availableReplicas": 1},
                }

            target_deployment = deployment("direct-spin-gate", "target-deploy-uid", "4")
            source_deployment = deployment("coordinator-runtime", "source-deploy-uid", "7")
            replica_sets = {
                "apiVersion": "v1", "kind": "List", "items": [
                    {"metadata": {"name": "direct-spin-gate-rs", "namespace": "agents",
                                  "uid": "target-rs-uid",
                                  "annotations": {"deployment.kubernetes.io/revision": "4"},
                                  "ownerReferences": [owner("Deployment", "direct-spin-gate", "target-deploy-uid")]}},
                    {"metadata": {"name": "coordinator-runtime-rs", "namespace": "agents",
                                  "uid": "source-rs-uid",
                                  "annotations": {"deployment.kubernetes.io/revision": "7"},
                                  "ownerReferences": [owner("Deployment", "coordinator-runtime", "source-deploy-uid")]}},
                ],
            }

            def pod(name, uid, app, rs_name, rs_uid, ip):
                labels = {"core.spinkube.dev/app-name": app,
                          "app.kubernetes.io/component": "agent"}
                if name == "direct-spin-gate-pod":
                    labels["core.spinkube.dev/app.direct-spin-gate.status"] = "ready"
                if name == "coordinator-runtime-pod" and state.get("label"):
                    labels["wasmagenthq.io/direct-gate-client"] = "true"
                result = {
                    "apiVersion": "v1", "kind": "Pod",
                    "metadata": {"name": name, "namespace": "agents", "uid": uid,
                                 "labels": labels,
                                 "ownerReferences": [owner("ReplicaSet", rs_name, rs_uid)]},
                    "spec": {"runtimeClassName": "wasmtime-spin-v2", "hostNetwork": False,
                             "serviceAccountName": "wasmagenthq-wasmagenthq-agent",
                             "automountServiceAccountToken": False,
                             "containers": [{"name": app, "image": image,
                                             "env": [{"name": "SPIN_VARIABLE_GATEWAY_URL",
                                                      "value": "http://wasmagenthq-wasmagenthq-controller:8080"},
                                                     {"name": "SPIN_HTTP_LISTEN_ADDR",
                                                      "value": "0.0.0.0:80"}]}]},
                    "status": {"phase": "Running", "podIP": ip,
                               "conditions": [{"type": "Ready", "status": "True"}]},
                }
                if scenario in ("live_shape", "provider_secret_volume") and name == "coordinator-runtime-pod":
                    result["spec"]["volumes"] = [
                        {"name": "spin-runtime-config", "secret": {"secretName": "coordinator-runtime-1234abcd"}},
                        {"name": "spin-ca", "secret": {"secretName": "spin-ca"}},
                    ]
                    result["spec"]["containers"][0]["volumeMounts"] = [
                        {"name": "spin-runtime-config", "mountPath": "/runtime-config.toml"},
                        {"name": "spin-ca", "mountPath": "/etc/ssl/certs/ca-certificates.crt"},
                    ]
                    if scenario == "provider_secret_volume":
                        result["spec"]["volumes"].append(
                            {"name": "provider", "secret": {"secretName": "provider-api-key"}}
                        )
                if scenario == "database_url_credential" and name == "coordinator-runtime-pod":
                    result["spec"]["containers"][0]["env"].append(
                        {"name": "DATABASE_URL", "value": "postgresql://user:secret@db/app"}
                    )
                if scenario == "provider_credential" and name == "coordinator-runtime-pod":
                    result["spec"]["containers"][0]["env"].append(
                        {"name": "OPENAI_API_KEY", "valueFrom": {"secretKeyRef": {
                            "name": "provider", "key": "api-key"}}}
                    )
                if scenario == "ephemeral_provider_credential" and name == "coordinator-runtime-pod":
                    result["spec"]["ephemeralContainers"] = [{
                        "name": "unexpected-debugger", "image": curl_image,
                        "env": [{"name": "AZURE_CLIENT_SECRET", "value": "not-a-real-secret"}],
                    }]
                if name == "coordinator-runtime-pod" and state["probes"]:
                    ephemeral = []
                    statuses = []
                    for container, stage in state["probes"].items():
                        ephemeral.append({
                            "name": container, "image": curl_image,
                            "securityContext": {
                                "allowPrivilegeEscalation": False,
                                "capabilities": {"drop": ["ALL"]},
                                "runAsNonRoot": True,
                                "runAsUser": 10001,
                                "seccompProfile": {"type": "RuntimeDefault"},
                            },
                        })
                        if scenario == "unearned_status":
                            ephemeral.pop()
                        statuses.append({"name": container, "state": {"terminated": {
                            "exitCode": 0,
                            "startedAt": "2026-10-03T00:00:00Z",
                            "finishedAt": "2026-10-03T00:00:01Z",
                        }}})
                    result["spec"]["ephemeralContainers"] = ephemeral
                    result["status"]["ephemeralContainerStatuses"] = statuses
                return result

            target_uid = "replacement-target-uid" if scenario in ("stale_target", "coherent_target_switch") and state["probes"] else "target-pod-uid"
            target = pod("direct-spin-gate-pod", target_uid, "direct-spin-gate",
                         "direct-spin-gate-rs", "target-rs-uid", "10.244.0.10")
            source_uid = "stale-source-uid" if scenario == "stale_source" and state.get("probes") else "source-pod-uid"
            source = pod("coordinator-runtime-pod", source_uid, "coordinator-runtime",
                         "coordinator-runtime-rs", "source-rs-uid", "10.244.0.20")
            pod_items = [target, source]
            if scenario == "missing_coordinator":
                pod_items = [target]
            pods = {"apiVersion": "v1", "kind": "PodList", "items": pod_items}
            service = {
                "apiVersion": "v1", "kind": "Service",
                "metadata": {"name": "direct-spin-gate", "namespace": "agents",
                             "uid": "service-uid"},
                "spec": {"type": "ClusterIP", "clusterIP": "10.0.0.42",
                         "clusterIPs": ["10.0.0.42"],
                         "selector": {"core.spinkube.dev/app.direct-spin-gate.status": "ready"},
                         "ports": [{"name": "http", "protocol": "TCP", "port": 80,
                                    "targetPort": 80}]},
            }
            if scenario == "live_shape":
                service["spec"]["selector"] = {
                    "core.spinkube.dev/app.direct-spin-gate.status": "ready"
                }
                target["metadata"]["labels"]["core.spinkube.dev/app.direct-spin-gate.status"] = "ready"
            endpoints = {"apiVersion": "discovery.k8s.io/v1", "kind": "EndpointSliceList",
                         "items": [{
                             "metadata": {"name": "direct-spin-gate-abc", "namespace": "agents",
                                          "uid": "slice-uid",
                                          "labels": {"kubernetes.io/service-name": "direct-spin-gate"}},
                             "addressType": "IPv4", "ports": [{"protocol": "TCP", "port": 80}],
                             "endpoints": [{"addresses": ["10.244.0.10"],
                                            "conditions": {"ready": True, "serving": True,
                                                           "terminating": False},
                                            "targetRef": {"apiVersion": "v1", "kind": "Pod",
                                                          "namespace": "agents",
                                                          "name": "direct-spin-gate-pod",
                                                          "uid": "target-pod-uid"}}],
                         }]}
            if scenario == "coherent_target_switch" and state["probes"]:
                endpoints["items"][0]["endpoints"][0]["targetRef"]["uid"] = target_uid
            prefix = "wasmagenthq-wasmagenthq-"
            policies = [
                {"metadata": {"name": prefix + "default-deny", "namespace": "agents",
                              "uid": "np-default-uid"},
                 "spec": {"podSelector": {}, "policyTypes": ["Ingress", "Egress"]}},
                {"metadata": {"name": prefix + "dns-egress", "namespace": "agents",
                              "uid": "np-dns-uid"},
                 "spec": {"podSelector": {}, "policyTypes": ["Egress"], "egress": [{
                     "to": [{"namespaceSelector": {"matchLabels": {
                         "kubernetes.io/metadata.name": "kube-system"}},
                         "podSelector": {"matchLabels": {"k8s-app": "kube-dns"}}}],
                     "ports": [{"protocol": "UDP", "port": 53},
                               {"protocol": "TCP", "port": 53}],
                 }]}},
                {"metadata": {"name": prefix + "direct-gate-client-egress",
                              "namespace": "agents", "uid": "np-direct-egress-uid"},
                 "spec": {"podSelector": {"matchLabels": {
                     "wasmagenthq.io/direct-gate-client": "true"}},
                     "policyTypes": ["Egress"], "egress": [{
                         "to": [{"podSelector": {"matchLabels": {
                             "core.spinkube.dev/app-name": "direct-spin-gate"}}}],
                         "ports": [{"protocol": "TCP", "port": 80}],
                     }]}},
                {"metadata": {"name": prefix + "direct-gate-client-ingress",
                              "namespace": "agents", "uid": "np-direct-ingress-uid"},
                 "spec": {"podSelector": {"matchLabels": {
                     "core.spinkube.dev/app-name": "direct-spin-gate"}},
                     "policyTypes": ["Ingress"], "ingress": [{
                         "from": [{"podSelector": {"matchLabels": {
                             "wasmagenthq.io/direct-gate-client": "true"}}}],
                         "ports": [{"protocol": "TCP", "port": 80}],
                     }]}},
                {"metadata": {"name": prefix + "controller-egress", "namespace": "agents",
                              "uid": "np-controller-uid"},
                 "spec": {"podSelector": {"matchExpressions": [{"key":
                     "core.spinkube.dev/app-name", "operator": "Exists"}]},
                     "policyTypes": ["Egress"], "egress": [{
                         "to": [{"podSelector": {"matchLabels": {
                             "app.kubernetes.io/component": "control-plane"}}}],
                         "ports": [{"protocol": "TCP", "port": 8080}],
                     }]}},
                {"metadata": {"name": prefix + "agent-ingress", "namespace": "agents",
                              "uid": "np-agent-ingress-uid"},
                 "spec": {"podSelector": {"matchExpressions": [{"key":
                     "core.spinkube.dev/app-name", "operator": "Exists"}]},
                     "policyTypes": ["Ingress"], "ingress": [{
                         "from": [{"podSelector": {"matchLabels": {
                             "app.kubernetes.io/component": "control-plane"}}}],
                         "ports": [{"protocol": "TCP", "port": 80}],
                     }]}},
            ]
            if scenario == "broad_policy":
                policies.append({"metadata": {"name": "unexpected-broad", "namespace": "agents",
                                               "uid": "broad-uid"},
                                 "spec": {"podSelector": {"matchLabels": {
                                     "core.spinkube.dev/app-name": "coordinator-runtime"}},
                                     "policyTypes": ["Egress"], "egress": [{}]}})
            if scenario == "broad_service_ip_policy":
                policies.append({"metadata": {"name": "unexpected-service-ip", "namespace": "agents",
                                               "uid": "service-ip-uid"},
                                 "spec": {"podSelector": {"matchLabels": {
                                     "core.spinkube.dev/app-name": "coordinator-runtime"}},
                                     "policyTypes": ["Egress"], "egress": [{
                                         "to": [{"ipBlock": {"cidr": "10.0.0.42/32"}}],
                                         "ports": [{"protocol": "TCP", "port": 80}],
                                     }]}})
            if scenario == "broad_port_range_policy":
                policies.append({"metadata": {"name": "unexpected-port-range", "namespace": "agents",
                                               "uid": "port-range-uid"},
                                 "spec": {"podSelector": {"matchLabels": {
                                     "core.spinkube.dev/app-name": "coordinator-runtime"}},
                                     "policyTypes": ["Egress"], "egress": [{
                                         "to": [{"podSelector": {"matchLabels": {
                                             "core.spinkube.dev/app-name": "direct-spin-gate"}}}],
                                         "ports": [{"protocol": "TCP", "port": 1, "endPort": 65535}],
                                     }]}})
            if scenario == "policy_changed" and state["probes"]:
                policies[2]["metadata"]["uid"] = "replacement-policy-uid"

            if args[:3] == ["get", "service", "direct-spin-gate"]:
                print(json.dumps(service)); raise SystemExit(0)
            if args[:2] == ["get", "endpointslice"]:
                print(json.dumps(endpoints)); raise SystemExit(0)
            if args[:2] == ["get", "deployment"]:
                name = args[2]
                print(json.dumps(target_deployment if name == "direct-spin-gate" else source_deployment))
                raise SystemExit(0)
            if args[:2] == ["get", "replicaset"]:
                print(json.dumps(replica_sets)); raise SystemExit(0)
            if args[:2] == ["get", "pods"]:
                print(json.dumps(pods)); raise SystemExit(0)
            if args[:2] == ["get", "pod"]:
                print(json.dumps(source if args[2] == "coordinator-runtime-pod" else target))
                raise SystemExit(0)
            if args[:2] == ["get", "networkpolicies"]:
                state["policy_reads"] += 1; save()
                print(json.dumps({"apiVersion": "v1", "items": policies})); raise SystemExit(0)
            if args[:2] == ["get", "secret"]:
                secret_name = args[2]
                if secret_name == "coordinator-runtime-1234abcd":
                    data = {"runtime-config.toml": base64.b64encode(
                        b'[[config_provider]]\\n type = "env"\\n prefix = "SPIN_VARIABLE_"\\n'
                    ).decode()}
                elif secret_name == "spin-ca":
                    data = {"ca-certificates.crt": base64.b64encode(
                        b'# certificate bundle\\n-----BEGIN CERTIFICATE-----\\nMIIB\\n-----END CERTIFICATE-----\\n'
                    ).decode()}
                else:
                    print("unexpected secret read", file=sys.stderr); raise SystemExit(97)
                print(json.dumps({"metadata": {"name": secret_name, "uid": secret_name + "-uid"},
                                  "data": data})); raise SystemExit(0)
            if args[:3] == ["get", "serviceaccount", "wasmagenthq-wasmagenthq-agent"]:
                print(json.dumps({"metadata": {"name": args[2], "namespace": "agents",
                                                "uid": "source-sa-uid"},
                                  "automountServiceAccountToken": False}))
                raise SystemExit(0)
            if args[:2] == ["patch", "pod"]:
                patch = json.loads(args[args.index("-p") + 1])
                tested_uid = next(op["value"] for op in patch if op["op"] == "test" and
                                  op["path"] == "/metadata/uid")
                if tested_uid != "source-pod-uid":
                    raise SystemExit(66)
                if any(op["op"] == "remove" for op in patch):
                    if scenario == "cleanup_failure":
                        print("cleanup rejected", file=sys.stderr); raise SystemExit(67)
                    state["label"] = False
                else:
                    state["label"] = True
                save(); print(json.dumps(source)); raise SystemExit(0)
            if args and args[0] == "debug":
                if scenario == "numeric_user_required":
                    custom = next((value.split("=", 1)[1] for value in args
                                   if value.startswith("--custom=")), None)
                    if custom is None or json.loads(Path(custom).read_text()).get(
                        "securityContext", {}
                    ).get("runAsUser") != 10001:
                        print("numeric non-root user required", file=sys.stderr)
                        raise SystemExit(69)
                if scenario == "runtime_unsupported":
                    print("ephemeral containers are not supported for this runtime", file=sys.stderr)
                    raise SystemExit(69)
                container = next(value.split("=", 1)[1] for value in args
                                 if value.startswith("--container="))
                stage = "allow" if "-allow-" in container else (
                    "post" if "-post-" in container else "pre")
                state["probes"][container] = stage; save()
                print("ephemeral container added"); raise SystemExit(0)
            if args[:2] == ["logs", "coordinator-runtime-pod"]:
                container = args[args.index("-c") + 1]
                stage = state["probes"][container]
                if scenario == "dns_error" and stage == "pre":
                    print("LOCAL_HTTP_OK\\nREMOTE_CURL_EXIT=6\\n")
                elif scenario == "allow_failure" and stage == "allow":
                    print("LOCAL_HTTP_OK\\n")
                elif stage == "allow":
                    print("LOCAL_HTTP_OK\\nSERVICE_HTTP_OK\\n")
                elif scenario == "eventual_convergence":
                    print("LOCAL_HTTP_OK\\nREMOTE_CURL_EXIT=0\\nREMOTE_CURL_EXIT=28\\nDENY_COUNT=3\\nNETWORK_DENY_OK\\n")
                else:
                    print("LOCAL_HTTP_OK\\nREMOTE_CURL_EXIT=28\\nDENY_COUNT=3\\nNETWORK_DENY_OK\\n")
                raise SystemExit(0)
            print("unexpected kubectl call: " + " ".join(args), file=sys.stderr)
            raise SystemExit(97)
        """), encoding="utf-8")
        kubectl.chmod(0o700)
        result = subprocess.run(
            [str(GATE)], cwd=ROOT,
            env={
                **os.environ,
                "KUBECTL": str(kubectl),
                "NAMESPACE": "agents",
                "RELEASE_NAME": "wasmagenthq",
                "EXPECTED_AGENT_IMAGE": AGENT_IMAGE,
                "EXPECTED_SOURCE_APP": "coordinator-runtime",
                "CURL_IMAGE": CURL_IMAGE,
                "MOCK_CALLS": str(calls),
                "MOCK_STATE": str(state),
                "MOCK_SCENARIO": scenario,
                "DIRECT_GATE_NETWORK_TIMEOUT_SECONDS": "2",
                "DIRECT_GATE_NETWORK_POLL_SECONDS": "0.01",
            }, text=True, capture_output=True,
        )
        parsed = [json.loads(line) for line in calls.read_text().splitlines()] if calls.exists() else []
        return result, parsed

    def test_capacity_neutral_deny_allow_deny_uses_restricted_ephemeral_curl(self):
        result, calls = self.run_gate()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        debug = [call for call in calls if call and call[0] == "-n" and "debug" in call]
        self.assertEqual(len(debug), 3)
        for call in debug:
            self.assertIn("coordinator-runtime-pod", call)
            self.assertIn("--profile=restricted", call)
            self.assertIn(f"--image={CURL_IMAGE}", call)
            self.assertIn("10.0.0.42", " ".join(call))
        self.assertFalse(any(any(word in {"run", "create", "delete"} for word in call) for call in calls))
        patches = [call for call in calls if "patch" in call]
        self.assertEqual(len(patches), 2)
        self.assertIn("post-Helm direct-gate Service policy proof: pass", result.stdout)
        policy_reads = [call for call in calls if "networkpolicies" in call]
        self.assertGreaterEqual(len(policy_reads), 4)

    def test_accepts_observed_operator_service_and_runtime_volumes(self):
        result, calls = self.run_gate("live_shape")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(sum("debug" in call for call in calls), 3)

    def test_restricted_probe_requires_numeric_nonroot_user(self):
        result, calls = self.run_gate("numeric_user_required")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        debug = [call for call in calls if "debug" in call]
        self.assertEqual(len(debug), 3)
        self.assertTrue(all(any(part.startswith("--custom=") for part in call) for call in debug))

    def test_probe_commands_execute_with_posix_sh(self):
        result, calls = self.run_gate("success")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        debug = [call for call in calls if "debug" in call]
        self.assertEqual(len(debug), 3)
        with tempfile.TemporaryDirectory() as temp:
            curl = Path(temp) / "curl"
            curl.write_text(
                "#!/usr/bin/env python3\n"
                "import os, sys\n"
                "url = sys.argv[-1]\n"
                "if url.startswith('http://127.0.0.1:80/'):\n"
                "    print('{\"status\":\"ok\"}'); raise SystemExit(0)\n"
                "if os.environ.get('MOCK_ALLOW') == '1':\n"
                "    print('{\"status\":\"ok\"}'); raise SystemExit(0)\n"
                "print('curl: (28) Connection timed out', file=sys.stderr)\n"
                "raise SystemExit(28)\n",
                encoding="utf-8",
            )
            curl.chmod(0o700)
            for call in debug:
                command = call[call.index("-c") + 1]
                allow = any("-allow-" in part for part in call)
                probe = subprocess.run(
                    ["/bin/sh", "-c", command],
                    env={**os.environ, "PATH": temp + os.pathsep + os.environ["PATH"],
                         "MOCK_ALLOW": "1" if allow else "0"},
                    capture_output=True, text=True, timeout=10,
                )
                self.assertEqual(probe.returncode, 0, probe.stdout + probe.stderr)

    def test_rejects_unlisted_database_url_before_any_probe(self):
        result, calls = self.run_gate("database_url_credential")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("unapproved environment", result.stderr)
        self.assertFalse(any("debug" in call for call in calls))

    def test_rejects_unapproved_provider_secret_volume(self):
        result, calls = self.run_gate("provider_secret_volume")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("unapproved credential volume", result.stderr)
        self.assertFalse(any("debug" in call for call in calls))

    def test_rejects_coherent_target_replacement_after_probe(self):
        result, calls = self.run_gate("coherent_target_switch")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("target Pod identity changed during probe", result.stderr)
        self.assertTrue(any("debug" in call for call in calls))

    def test_rejects_stale_target_or_source_during_probe(self):
        cases = {
            "stale_target": "target",
            "stale_source": "source",
        }
        for scenario, identity in cases.items():
            with self.subTest(scenario=scenario):
                result, calls = self.run_gate(scenario)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(identity, (result.stdout + result.stderr).lower())
                self.assertTrue(any("debug" in call for call in calls))

    def test_rejects_broad_policy_before_any_probe(self):
        for scenario in ("broad_policy", "broad_service_ip_policy", "broad_port_range_policy"):
            with self.subTest(scenario=scenario):
                result, calls = self.run_gate(scenario)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("independently permit source-to-target egress", result.stderr)
                self.assertFalse(any("debug" in call for call in calls))

    def test_failed_label_cleanup_is_a_residual_access_incident(self):
        result, calls = self.run_gate("cleanup_failure")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("RESIDUAL ACCESS INCIDENT", result.stderr)
        remove_patches = [
            call for call in calls
            if "patch" in call and '"op":"remove"' in " ".join(call)
        ]
        self.assertGreaterEqual(len(remove_patches), 2, "finally cleanup must retry a failed restoration")
        self.assertFalse(any("-post-" in " ".join(call) for call in calls if "debug" in call))

    def test_stale_temporary_label_is_uid_guarded_cleaned_before_proof(self):
        result, calls = self.run_gate("stale_label")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        patches = [call for call in calls if "patch" in call]
        self.assertEqual(len(patches), 3)
        first_payload = " ".join(patches[0])
        self.assertIn('/metadata/uid', first_payload)
        self.assertIn('"op":"remove"', first_payload)

    def test_failure_after_labeling_restores_label_with_uid_guard(self):
        result, calls = self.run_gate("allow_failure")
        self.assertNotEqual(result.returncode, 0)
        self.assertNotIn("RESIDUAL ACCESS INCIDENT", result.stderr)
        remove_patches = [
            call for call in calls
            if "patch" in call and '"op":"remove"' in " ".join(call)
        ]
        self.assertEqual(len(remove_patches), 1)
        payload = " ".join(remove_patches[0])
        self.assertIn('/metadata/uid', payload)
        self.assertIn('/metadata/labels/wasmagenthq.io~1direct-gate-client', payload)

    def test_dns_error_is_not_accepted_as_network_policy_denial(self):
        result, _ = self.run_gate("dns_error")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("DNS error", result.stderr)

    def test_rejects_unearned_ephemeral_status_and_runtime_debug_failure(self):
        cases = {
            "unearned_status": "status is unearned",
            "runtime_unsupported": "runtime debug unsupported",
        }
        for scenario, message in cases.items():
            with self.subTest(scenario=scenario):
                result, _ = self.run_gate(scenario)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(message, result.stderr)

    def test_fails_closed_when_coordinator_missing_or_credential_bearing(self):
        cases = {
            "missing_coordinator": "exactly one coordinator source Pod",
            "provider_credential": "credential-like environment variable",
            "ephemeral_provider_credential": "credential-like environment variable",
        }
        for scenario, message in cases.items():
            with self.subTest(scenario=scenario):
                result, calls = self.run_gate(scenario)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(message, result.stderr)
                self.assertFalse(any("debug" in call for call in calls))

    def test_rejects_policy_uid_change_and_accepts_eventual_deny_convergence(self):
        changed, _ = self.run_gate("policy_changed")
        self.assertNotEqual(changed.returncode, 0)
        self.assertIn("policy_fingerprint", changed.stderr)

        converged, calls = self.run_gate("eventual_convergence")
        self.assertEqual(converged.returncode, 0, converged.stdout + converged.stderr)
        deny_commands = [" ".join(call) for call in calls if "debug" in call and "-allow-" not in " ".join(call)]
        self.assertEqual(len(deny_commands), 2)
        for command in deny_commands:
            self.assertIn("denied=$((denied+1))", command)
            self.assertIn('"$denied" -ge 3', command)
            self.assertIn("case $code in 28)", command)


if __name__ == "__main__":
    unittest.main()
