#!/usr/bin/env python3
"""Offline behavioral checks for generic Kubernetes deployment and rendering."""
import importlib.util
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

import test_scripts
import yaml

ROOT = Path(__file__).resolve().parents[2]
CONTROLLER = "registry.invalid/controller@sha256:" + "a" * 64
AGENT = "registry.invalid/agent@sha256:" + "b" * 64
VERIFIER = ROOT / "scripts" / "verify-portable-k8s.py"


class PortableKubernetesTests(unittest.TestCase):
    def run_verify(self, *args):
        return subprocess.run(
            [sys.executable, *([f"-{'O' * sys.flags.optimize}"] if sys.flags.optimize else []),
             "-B", str(VERIFIER), "--controller-image", CONTROLLER,
             "--agent-image", AGENT, *args],
            cwd=ROOT, text=True, capture_output=True,
        )

    def deploy_fixture(self):
        fixture = test_scripts.DeployBehaviorTests(methodName="test_chart_order_and_gate_completion_for_default_and_priority")
        fixture.setUp()
        self.addCleanup(fixture.doCleanups)
        shutil.copy2(ROOT / "scripts" / "portable-k8s-api.py", fixture.root / "scripts")
        (fixture.root / "images.env").write_text(
            f"CONTROLLER_IMAGE={fixture.controller}\nAGENT_IMAGE={fixture.image}\n", encoding="utf-8"
        )
        kubectl = fixture.root / "kubectl"
        (fixture.root / "original").mkdir()
        original = fixture.root / "original" / "kubectl"
        kubectl.rename(original)
        kubectl.write_text("""#!/usr/bin/env python3
import json, os, sys
args = sys.argv[1:]
if os.path.exists(os.path.join(os.environ["MOCK_ROOT"], "conformance-started")):
    os.execv(sys.executable, [sys.executable, os.environ["MOCK_CONFORMANCE_SCRIPT"], *args])
elif args[:3] == ["config", "view", "--minify"]:
    print("https://127.0.0.1:6443")
elif args[:5] == ["-n", "default", "get", "endpoints", "kubernetes"]:
    print(json.dumps({"subsets": [{"addresses": [{"ip": "172.18.0.2"}], "ports": [{"port": 6443}]}]}))
elif args[:5] == ["-n", "default", "get", "service", "kubernetes"]:
    print(json.dumps({"spec": {"clusterIP": "10.96.0.1", "ports": [{"port": 443}]}}))
elif args == ["get", "nodes", "-o", "json"]:
    nodes = [{"metadata": {"name": name}, "status": {"conditions": [
        {"type": "Ready", "status": "True"}]}} for name in
             json.loads(os.environ.get("MOCK_NODES", '["node-1"]'))]
    if os.environ.get("MOCK_UNSCHEDULABLE"):
        nodes[0]["spec"] = {"unschedulable": True}
    print(json.dumps({"items": nodes}))
else:
    original = os.path.join(os.path.dirname(__file__), "original", "kubectl")
    os.execv(original, [original, *args])
""", encoding="utf-8")
        kubectl.chmod(0o755)
        bootstrap = fixture.root / "scripts" / "bootstrap-spinkube.sh"
        bootstrap.write_text("""#!/usr/bin/env python3
import json, os, sys
with open(os.path.join(os.environ["MOCK_ROOT"], "calls.jsonl"), "a") as out:
    out.write(json.dumps({"event": "bootstrap", "nodes": sys.argv[1:]}) + "\\n")
""", encoding="utf-8")
        bootstrap.chmod(0o755)
        (fixture.root / "az").unlink()
        sys_bin = fixture.root / "sys-bin"
        sys_bin.mkdir()
        for directory in ("/usr/local/bin", "/usr/bin", "/bin"):
            src_dir = Path(directory)
            if not src_dir.is_dir():
                continue
            for entry in src_dir.iterdir():
                dest = sys_bin / entry.name
                if entry.name == "az" or dest.exists(follow_symlinks=False):
                    continue
                dest.symlink_to(entry)
        fixture.env.update({"CLUSTER_PROVIDER": "generic", "AGENT_IMAGE_PULL_SECRET": "",
                            "RETIREMENT_KONNECTIVITY_INGRESS": "false",
                            "MOCK_CONFORMANCE_SCRIPT": str(ROOT / "infra/tests/portable_k8s_mock_conformance.py"),
                            "PATH": f"{fixture.root}:{sys_bin}"})
        return fixture

    def test_generic_deploy_and_full_conformance_against_mock_cluster(self):
        fixture = self.deploy_fixture()
        gate_env = fixture.root / "gates.env"
        artifacts = fixture.root / "conformance"
        fixture.env.update({"DEPLOYMENT_GATE_ENV": str(gate_env), "ARTIFACT_DIR": str(artifacts)})
        self.assertIsNone(shutil.which("az", path=fixture.env["PATH"]))
        result, events = fixture.run_deploy()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertFalse(any(event["event"] == "acr" for event in events))

        helm_args, values = fixture.helm_options(events)
        self.assertEqual(values["networkPolicy.kubernetesApiCidrs"], ["10.96.0.1/32", "172.18.0.2/32"])
        self.assertEqual(values["networkPolicy.kubernetesApiPorts"], [443, 6443])
        self.assertEqual(values["imagePullSecrets"], [])
        manifests = [event["manifest"] for event in events if event["event"] == "apply"]
        self.assertTrue(any(f"image: {AGENT}" in manifest and "kind: SpinApp" in manifest for manifest in manifests))
        deny = next(i for i, event in enumerate(events) if event["event"] == "apply"
                    and "portable-bootstrap-default-deny" in event["manifest"])
        direct = next(i for i, event in enumerate(events) if event["event"] == "apply"
                      and "kind: SpinApp" in event["manifest"])
        self.assertLess(deny, direct)

        options = []
        for index, option in enumerate(helm_args[:-1]):
            if option in ("--set", "--set-string", "--set-json"):
                options.extend((option, helm_args[index + 1]))
        rendered = subprocess.run(
            ["helm", "template", "wasmagenthq", str(ROOT / "charts/wasmagenthq"),
             "--namespace", "agents", *options],
            cwd=ROOT, text=True, capture_output=True,
        )
        self.assertEqual(rendered.returncode, 0, rendered.stderr)
        spec = importlib.util.spec_from_file_location("portable_verifier", VERIFIER)
        verifier = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(verifier)
        verifier.verify_render(rendered.stdout, values["networkPolicy.kubernetesApiCidrs"],
                               values["networkPolicy.kubernetesApiPorts"], CONTROLLER, fixture.postgres)
        deployed_policies = [doc for manifest in manifests for doc in yaml.safe_load_all(manifest)
                             if doc and doc.get("kind") == "NetworkPolicy"]
        policies = deployed_policies + [doc for doc in yaml.safe_load_all(rendered.stdout)
                                        if doc and doc.get("kind") == "NetworkPolicy"]
        (fixture.root / "rendered-policies.json").write_text(json.dumps({"items": policies}), encoding="utf-8")
        (fixture.root / "conformance-started").touch()
        command = ["bash", "-c", 'set -a; source "$1"; exec "$2"', "mock-conformance",
                   str(gate_env), str(ROOT / "scripts/conformance.sh")]
        result = subprocess.run(command, cwd=ROOT, env=fixture.env, text=True, capture_output=True, timeout=60)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        # sdlc-allow-source-read: inspects runtime artifact report.txt generated by executing scripts/conformance.sh, not production source code
        report = (artifacts / "report.txt").read_text(encoding="utf-8")
        for evidence in ("runtime-created coordinator/researcher SpinApps exact agent digest equality: pass",
                         "all current and retained SpinApp images are digest pinned: pass",
                         "direct egress denial with same-network-namespace local control: pass",
                         "controller exact digest equality: pass", "postgres survival: pass", "CONFORMANCE PASS"):
            self.assertIn(evidence, report)
        calls = [json.loads(line) for line in (fixture.root / "conformance-calls.jsonl").read_text().splitlines()]
        self.assertTrue(any(call[:2] == ["get", "networkpolicies"] for call in calls))
        self.assertTrue(any(call[:1] == ["debug"] for call in calls))
        self.assertTrue(any(call[:4] == ["-n", "agents", "delete", "pod"] for call in calls))

        failed = subprocess.run(command, cwd=ROOT, env={**fixture.env, "MOCK_BAD_CONFORMANCE_IMAGE": "1"},
                                text=True, capture_output=True, timeout=60)
        self.assertNotEqual(failed.returncode, 0)
        self.assertIn("does not match expected agent image", failed.stderr)
        self.assertNotIn("CONFORMANCE PASS", (artifacts / "report.txt").read_text(encoding="utf-8"))

        for marker in ("coordinator-deleted", "postgres-deleted", "egress-probe.json"):
            (fixture.root / marker).unlink(missing_ok=True)
        policies = [policy for policy in policies if not policy["metadata"]["name"].endswith("-default-deny")]
        (fixture.root / "rendered-policies.json").write_text(json.dumps({"items": policies}), encoding="utf-8")
        failed = subprocess.run(command, cwd=ROOT, env=fixture.env, text=True, capture_output=True, timeout=60)
        self.assertNotEqual(failed.returncode, 0)
        self.assertIn("agent network policy", failed.stdout + failed.stderr)
        self.assertNotIn("CONFORMANCE PASS", (artifacts / "report.txt").read_text(encoding="utf-8"))

    def test_generic_deploy_uses_non_loopback_endpoints_and_never_az(self):
        fixture = self.deploy_fixture()
        self.assertIsNone(shutil.which("az", path=fixture.env["PATH"]))
        result, events = fixture.run_deploy()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertFalse(any(event["event"] == "acr" for event in events))
        _, values = fixture.helm_options(events)
        self.assertEqual(values["networkPolicy.kubernetesApiCidrs"], ["10.96.0.1/32", "172.18.0.2/32"])
        self.assertEqual(values["networkPolicy.kubernetesApiPorts"], [443, 6443])
        self.assertEqual(values["imagePullSecrets"], [])
        manifests = [event["manifest"] for event in events if event["event"] == "apply"]
        self.assertTrue(any(f"image: {AGENT}" in manifest and "kind: SpinApp" in manifest for manifest in manifests))

    def test_generic_deploy_rejects_mutable_agent(self):
        fixture = self.deploy_fixture()
        (fixture.root / "images.env").write_text(
            f"CONTROLLER_IMAGE={fixture.controller}\nAGENT_IMAGE=registry.invalid/agent:latest\n", encoding="utf-8"
        )
        result, events = fixture.run_deploy()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("agent image is not digest pinned", result.stderr)
        self.assertFalse(events)

    def test_rejects_loopback_api_cidr(self):
        spec = importlib.util.spec_from_file_location("portable_verifier", VERIFIER)
        verifier = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(verifier)
        with self.assertRaisesRegex(ValueError, "non-loopback"):
            verifier.validate_cidrs(["127.0.0.1/32"])
        result = self.run_verify("--api-cidrs", "127.0.0.1/32")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("non-loopback", result.stderr)

    def test_render_rejects_azure_identity(self):
        result = self.run_verify("--api-cidrs", "172.18.0.2/32")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("portable render verified", result.stdout)

    def test_live_discovery_and_server_dry_run(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            calls = root / "calls.jsonl"
            kubectl = root / "kubectl"
            kubectl.write_text("""#!/usr/bin/env python3
import json, os, sys
args = sys.argv[1:]
with open(os.environ["PORTABLE_CALLS"], "a") as out:
    out.write(json.dumps(args) + "\\n")
if args[:3] == ["config", "view", "--minify"]:
    print("https://127.0.0.1:6443")
elif args[:5] == ["-n", "default", "get", "endpoints", "kubernetes"]:
    print(json.dumps({"subsets": [{"addresses": [{"ip": "172.18.0.2"}], "ports": [{"port": 6443}]}]}))
elif args[:5] == ["-n", "default", "get", "service", "kubernetes"]:
    print(json.dumps({"spec": {"clusterIP": "10.96.0.1", "ports": [{"port": 443}]}}))
elif args == ["get", "runtimeclass", "wasmtime-spin-v2"]:
    print("wasmtime-spin-v2")
elif args == ["-n", "wasmagenthq-system", "get", "spinappexecutor", "containerd-shim-spin", "-o", "json"]:
    print(json.dumps({"kind": "SpinAppExecutor", "metadata": {"name": "containerd-shim-spin"},
                      "spec": {"createDeployment": True,
                               "deploymentConfig": {"runtimeClassName": "wasmtime-spin-v2"}}}))
elif args == ["apply", "--server-side", "--dry-run=server", "-f", "-"]:
    manifest = sys.stdin.read()
    if "172.18.0.2/32" not in manifest or "127.0.0.1/32" in manifest:
        sys.exit(2)
else:
    print("unexpected kubectl call", args, file=sys.stderr)
    sys.exit(1)
""", encoding="utf-8")
            kubectl.chmod(0o755)
            env = {**os.environ, "KUBECTL": str(kubectl), "PORTABLE_CALLS": str(calls)}
            result = subprocess.run(
                [sys.executable, "-B", str(VERIFIER), "--controller-image", CONTROLLER,
                 "--agent-image", AGENT, "--kubeconfig", str(root / "config"), "--dry-run"],
                cwd=ROOT, env=env, text=True, capture_output=True,
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn("server-side dry-run passed", result.stdout)
            self.assertIn("172.18.0.2/32", result.stdout)
            self.assertIn("6443", result.stdout)
            observed = [json.loads(line) for line in calls.read_text(encoding="utf-8").splitlines()]
            self.assertIn(["get", "runtimeclass", "wasmtime-spin-v2"], observed)
            self.assertIn(["apply", "--server-side", "--dry-run=server", "-f", "-"], observed)

    def test_discovery_rejects_bad_override_and_skips_loopback(self):
        fixture = self.deploy_fixture()
        for cidrs in ("127.0.0.1/32", "10.0.0.0/8", "::1/128", "::/0", "10.0.0.1/32,"):
            with self.subTest(cidrs=cidrs):
                result, events = fixture.run_deploy(KUBERNETES_API_CIDRS=cidrs)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("Kubernetes API discovery failed", result.stderr)
                self.assertFalse(any(event["event"] == "helm" for event in events))

    def test_discovery_service_ports_and_dns_failure(self):
        spec = importlib.util.spec_from_file_location("portable_api", ROOT / "scripts" / "portable-k8s-api.py")
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
        resources = {
            "endpoints": {"subsets": [{"addresses": [{"ip": "172.18.0.2"}], "ports": [{"port": 6443}]}]},
            "service": {"spec": {"clusterIP": "10.96.0.1", "ports": [
                {"port": 8443, "targetPort": 6443}, {"protocol": "UDP", "port": 53}]}},
        }
        with mock.patch.object(module, "get_json", side_effect=lambda _, resource: resources[resource]), \
             mock.patch.object(module.socket, "getaddrinfo", side_effect=module.socket.gaierror("no local DNS")):
            found = module.discover("unused", "https://proxy.invalid", "")
            self.assertEqual(found["ports"], [6443, 8443])
            self.assertEqual(found["cidrs"], ["10.96.0.1/32", "172.18.0.2/32"])
            resources["endpoints"]["subsets"] = []
            resources["service"]["spec"]["clusterIP"] = "None"
            with self.assertRaises(module.socket.gaierror):
                module.discover("unused", "https://proxy.invalid", "")

    def test_generic_multinode_bootstrap_selection(self):
        fixture = self.deploy_fixture()
        nodes = '["node-1", "node-2"]'
        result, events = fixture.run_deploy(MOCK_NODES=nodes)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertFalse(any(event["event"] == "bootstrap" for event in events))
        for overrides in ({"MOCK_NODES": nodes},
                          {"MOCK_NODES": nodes, "SPIN_NODES": "node-1 node-2"},
                          {"MOCK_NODES": nodes, "SPIN_NODE": "other-node"},
                          {"MOCK_UNSCHEDULABLE": "1"}):
            with self.subTest(overrides=overrides):
                result, events = fixture.run_deploy(SKIP_SPINKUBE_BOOTSTRAP="false", **overrides)
                self.assertNotEqual(result.returncode, 0)
                if overrides == {"MOCK_NODES": nodes}:
                    self.assertIn("SPIN_NODE=<node>", result.stderr)
                self.assertFalse(any(event["event"] in ("apply", "helm") for event in events))
        for overrides, expected in (({"MOCK_NODES": nodes, "SPIN_NODE": "node-2"}, "node-2"),
                                    ({}, "node-1")):
            result, events = fixture.run_deploy(SKIP_SPINKUBE_BOOTSTRAP="false", **overrides)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual([event["nodes"] for event in events if event["event"] == "bootstrap"], [[expected]])

    def test_rejects_helm_assignment_in_image(self):
        fixture = self.deploy_fixture()
        for image in ("registry.invalid/controller,networkPolicy.enabled=@sha256:" + "a" * 64,
                      "registry.invalid/controller=bad@sha256:" + "a" * 64,
                      "registry.invalid/UpperCase@sha256:" + "a" * 64,
                      "registry.invalid:5000:tag@sha256:" + "a" * 64,
                      "[bad::bad::1]:5000/ctrl@sha256:" + "a" * 64):
            (fixture.root / "images.env").write_text(
                f"CONTROLLER_IMAGE={image}\nAGENT_IMAGE={AGENT}\n", encoding="utf-8")
            result, events = fixture.run_deploy()
            self.assertNotEqual(result.returncode, 0)
            self.assertFalse(events)

    def test_generic_accepts_tagged_digest_images_with_registry_port(self):
        fixture = self.deploy_fixture()
        controller = "localhost:5000/project/controller:v1@sha256:" + "a" * 64
        agent = "localhost:5000/project/agent:v2@sha256:" + "b" * 64
        (fixture.root / "images.env").write_text(
            f"CONTROLLER_IMAGE={controller}\nAGENT_IMAGE={agent}\n", encoding="utf-8")
        result, events = fixture.run_deploy(MOCK_CONTROLLER=controller, MOCK_AGENT=agent)
        self.assertEqual(result.returncode, 0, result.stderr)
        _, values = fixture.helm_options(events)
        self.assertEqual(values["controller.image.repository"], "localhost:5000/project/controller:v1")
        self.assertTrue(any(agent in event.get("manifest", "") for event in events))

    def test_ipv6_registry_images(self):
        fixture = self.deploy_fixture()
        controller = "[fd00::1]:5000/ctrl@sha256:" + "a" * 64
        agent = "[2001:db8::1]:5000/project/agent@sha256:" + "b" * 64
        (fixture.root / "images.env").write_text(
            f"CONTROLLER_IMAGE={controller}\nAGENT_IMAGE={agent}\n", encoding="utf-8")
        result, _ = fixture.run_deploy(MOCK_CONTROLLER=controller, MOCK_AGENT=agent)
        self.assertEqual(result.returncode, 0, result.stderr)
        result = subprocess.run([sys.executable, "-B", str(VERIFIER), "--controller-image", controller,
                                 "--agent-image", agent, "--api-cidrs", "2001:db8::1/128"],
                                cwd=ROOT, text=True, capture_output=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        bad = agent.replace("/project/agent", "/project/Agent")
        result = subprocess.run([sys.executable, "-B", str(VERIFIER), "--controller-image", controller,
                                 "--agent-image", bad, "--api-cidrs", "2001:db8::1/128"],
                                cwd=ROOT, text=True, capture_output=True)
        self.assertNotEqual(result.returncode, 0)
        oci_ctrl = "ghcr.io/acme/my__controller@sha256:" + "a" * 64
        oci_agent = "localhost:5000/project/my--agent@sha256:" + "b" * 64
        (fixture.root / "images.env").write_text(
            f"CONTROLLER_IMAGE={oci_ctrl}\nAGENT_IMAGE={oci_agent}\n", encoding="utf-8")
        result, _ = fixture.run_deploy(MOCK_CONTROLLER=oci_ctrl, MOCK_AGENT=oci_agent)
        self.assertEqual(result.returncode, 0, result.stderr)
        result = subprocess.run([sys.executable, "-B", str(VERIFIER), "--controller-image", oci_ctrl,
                                 "--agent-image", oci_agent, "--api-cidrs", "192.0.2.1/32"],
                                cwd=ROOT, text=True, capture_output=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        for bad_sep in ("ghcr.io/acme/my___agent@sha256:" + "b" * 64,
                        "ghcr.io/acme/my..agent@sha256:" + "b" * 64):
            result = subprocess.run([sys.executable, "-B", str(VERIFIER), "--controller-image", oci_ctrl,
                                     "--agent-image", bad_sep, "--api-cidrs", "192.0.2.1/32"],
                                    cwd=ROOT, text=True, capture_output=True)
            self.assertNotEqual(result.returncode, 0, bad_sep)

    def test_chart_rejects_invalid_api_policy_values(self):
        for option, value in (("--set-string", "networkPolicy.kubernetesApiCidrs[0]=0.0.0.0/0"),
                              ("--set-string", "networkPolicy.kubernetesApiCidrs[0]=10.0.0.0/7"),
                              ("--set-string", "networkPolicy.kubernetesApiCidrs[0]=127.0.0.1/32"),
                              ("--set-string", "networkPolicy.kubernetesApiCidrs[0]=256.0.0.1/32"),
                              ("--set-string", "networkPolicy.kubernetesApiCidrs[0]=::/0"),
                              ("--set-string", "networkPolicy.kubernetesApiCidrs[0]=::1/128"),
                              ("--set-string", "networkPolicy.kubernetesApiCidrs[0]=0:0:0:0:0:0:0:1/128"),
                              ("--set-string", "networkPolicy.kubernetesApiCidrs[0]=::0.0.0.1/128"),
                              ("--set-string", "networkPolicy.kubernetesApiCidrs[0]=::0.0.0.0/128"),
                              ("--set-string", "networkPolicy.kubernetesApiCidrs[0]=2001:db8:::1/128"),
                              ("--set-json", 'networkPolicy.kubernetesApiPorts={"bad":443}')):
            result = subprocess.run(["helm", "template", "poc", str(ROOT / "charts/wasmagenthq"),
                                     "--set-string", "networkPolicy.kubernetesApiCidrs[0]=192.0.2.1/32",
                                     option, value], cwd=ROOT, text=True, capture_output=True)
            self.assertNotEqual(result.returncode, 0, value)
        for cidr in ("2001:db8::1/128", "2001:db8:0:1:2:3:4:5/128",
                     "::ffff:192.0.2.1/128", "2001:db8::192.0.2.1/128"):
            result = subprocess.run(["helm", "template", "poc", str(ROOT / "charts/wasmagenthq"),
                                     "--set-string", f"networkPolicy.kubernetesApiCidrs[0]={cidr}"],
                                    cwd=ROOT, text=True, capture_output=True)
            self.assertEqual(result.returncode, 0, result.stderr)

    def test_ipv6_discovery(self):
        spec = importlib.util.spec_from_file_location("portable_api", ROOT / "scripts" / "portable-k8s-api.py")
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
        resources = {
            "endpoints": {"subsets": [{"addresses": [{"ip": "2001:db8::2"}], "ports": [{"port": 6443}]}]},
            "service": {"spec": {"clusterIPs": ["2001:db8::3"], "ports": [{"port": 443}]}},
        }
        with mock.patch.object(module, "get_json", side_effect=lambda _, resource: resources[resource]):
            found = module.discover("unused", "https://[::1]:6443", "")
        self.assertEqual(found["cidrs"], ["2001:db8::2/128", "2001:db8::3/128"])
        self.assertEqual(module.exact_cidr("2001:db8::1/128"), "2001:db8::1/128")
        for cidr in ("::1/128", "::/0", "::/128"):
            with self.subTest(cr=cidr), self.assertRaises(ValueError):
                module.exact_cidr(cidr)

    def test_verifier_rejects_unrestricted_agent_egress_in_both_python_modes(self):
        rendered = subprocess.run(
            ["helm", "template", "poc", str(ROOT / "charts/wasmagenthq"),
             "--set-string", "controller.image.repository=registry.invalid/controller",
             "--set-string", "controller.image.digest=sha256:" + "a" * 64,
             "--set-json", "imagePullSecrets=[]",
             "--set-string", "networkPolicy.kubernetesApiCidrs[0]=192.0.2.1/32"],
            cwd=ROOT, text=True, capture_output=True, check=True).stdout
        with tempfile.TemporaryDirectory() as directory:
            bad = Path(directory) / "render.yaml"
            code = ("import importlib.util,sys; "
                    "s=importlib.util.spec_from_file_location('verifier',sys.argv[1]); "
                    "m=importlib.util.module_from_spec(s); s.loader.exec_module(m); "
                    "m.verify_render(open(sys.argv[2]).read(),['192.0.2.1/32'],[443],sys.argv[3],m.POSTGRES)")
            for rules in ([{}],
                          [{"to": [{"ipBlock": {"cidr": "0.0.0.0/0"}}], "ports": [{"port": 443}]}],
                          [{"to": [{"ipBlock": {"cidr": "::/0"}}], "ports": [{"port": 443}]}],
                          [{"to": [{"ipBlock": {"cidr": "0.0.0.0/1"}}, {"ipBlock": {"cidr": "128.0.0.0/1"}}],
                            "ports": [{"protocol": "TCP", "port": 443}]}],
                          [{"to": [{"podSelector": {"matchLabels": {"safe": "yes"}}}],
                            "ports": [{"port": 1, "endPort": 65535}]}]):
                docs = [doc for doc in yaml.safe_load_all(rendered) if doc]
                policy = next(doc for doc in docs if doc["kind"] == "NetworkPolicy"
                              and doc["metadata"]["name"].endswith("-controller-egress"))
                policy["spec"]["egress"] = rules
                bad.write_text(yaml.safe_dump_all(docs), encoding="utf-8")
                for flags in ([], ["-O"]):
                    with self.subTest(rules=rules, flags=flags):
                        result = subprocess.run([sys.executable, *flags, "-B", "-c", code,
                                                 str(VERIFIER), str(bad), CONTROLLER], text=True, capture_output=True)
                        self.assertNotEqual(result.returncode, 0)
                        self.assertTrue("unrestricted egress" in result.stderr or "endPort" in result.stderr)
            split_https = [{"to": [{"ipBlock": {"cidr": "0.0.0.0/1"}}, {"ipBlock": {"cidr": "128.0.0.0/1"}}],
                            "ports": [{"protocol": "TCP", "port": 443}]}]
            for selector in ({"matchLabels": {"app.kubernetes.io/component": "agent"}},
                             {"matchLabels": {"core.spinkube.dev/app-name": "wa-researcher-1234"}},
                             {"matchExpressions": [{"key": "core.spinkube.dev/app-name", "operator": "In",
                                                    "values": ["wa-coordinator-9999"]}]}):
                docs = [doc for doc in yaml.safe_load_all(rendered) if doc]
                extra = next(doc for doc in docs if doc["kind"] == "NetworkPolicy"
                             and doc["metadata"]["name"].endswith("-direct-gate-client-egress"))
                extra["spec"]["podSelector"] = selector
                extra["spec"]["egress"] = split_https
                bad.write_text(yaml.safe_dump_all(docs), encoding="utf-8")
                for flags in ([], ["-O"]):
                    with self.subTest(selector=selector, flags=flags):
                        result = subprocess.run([sys.executable, *flags, "-B", "-c", code,
                                                 str(VERIFIER), str(bad), CONTROLLER], text=True, capture_output=True)
                        self.assertNotEqual(result.returncode, 0)
                        self.assertIn("unrestricted egress", result.stderr)

    def test_cloud_annotations_and_environment_rejected(self):
        spec = importlib.util.spec_from_file_location("portable_verifier", VERIFIER)
        verifier = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(verifier)
        rendered = subprocess.run(
            ["helm", "template", "poc", str(ROOT / "charts/wasmagenthq"),
             "--set-string", "controller.image.repository=registry.invalid/controller",
             "--set-string", "controller.image.digest=sha256:" + "a" * 64,
             "--set-json", "imagePullSecrets=[]",
             "--set-string", "networkPolicy.kubernetesApiCidrs[0]=192.0.2.1/32"],
            cwd=ROOT, text=True, capture_output=True, check=True).stdout
        for value in ("iam.amazonaws.com/role", "eks.amazonaws.com/role", "iam.gke.io/gcp-service-account",
                      "cloud.google.com/neg", "azure.workload.identity/use", "AWS_ROLE_ARN",
                      "AWS_WEB_IDENTITY_TOKEN_FILE", "AZURE_CLIENT_ID", "AZURE_TENANT_ID",
                      "AZURE_FEDERATED_TOKEN_FILE", "AZURE_AUTHORITY_HOST",
                      "kubernetes.azure.com/node", "service.beta.kubernetes.io/azure-load-balancer",
                      "storage.amazonaws.com", "AWS_REGION", "AWS_ACCESS_KEY_ID",
                      "container.googleapis.com/node-pool", "gke.io/cluster",
                      "GOOGLE_APPLICATION_CREDENTIALS", "CLOUDSDK_CONFIG",
                      "service.beta.kubernetes.io/do-loadbalancer-name",
                      "service.beta.kubernetes.io/oci-load-balancer-shape",
                      "k8s.digitalocean.com/load-balancer-id",
                      "oci.oraclecloud.com/load-balancer-type",
                      "loadbalancer.openstack.org/floating-network-id",
                      "service.kubernetes.io/ibm-load-balancer-cloud-provider-ip-type"):
            with self.subTest(value=value), self.assertRaisesRegex(ValueError, "cloud-specific"):
                verifier.verify_render(rendered + "\n---\nkind: ConfigMap\nmetadata:\n  annotations:\n    "
                                       + value + ": test\n", ["192.0.2.1/32"], [443],
                                       CONTROLLER, verifier.POSTGRES)

    def test_controller_config_and_agent_workload_are_verified(self):
        spec = importlib.util.spec_from_file_location("portable_verifier", VERIFIER)
        verifier = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(verifier)
        rendered = subprocess.run(
            ["helm", "template", "poc", str(ROOT / "charts/wasmagenthq"),
             "--set-string", "controller.image.repository=registry.invalid/controller",
             "--set-string", "controller.image.digest=sha256:" + "a" * 64,
             "--set-json", "imagePullSecrets=[]",
             "--set-string", "networkPolicy.kubernetesApiCidrs[0]=192.0.2.1/32"],
            cwd=ROOT, text=True, capture_output=True, check=True).stdout
        docs = [doc for doc in yaml.safe_load_all(rendered) if doc]
        deployment = next(doc for doc in docs if doc["kind"] == "Deployment")
        env = deployment["spec"]["template"]["spec"]["containers"][0]["env"]
        env.append({"name": "AGENT_IMAGE_PULL_SECRET", "value": "hidden"})
        with self.assertRaisesRegex(ValueError, "duplicate controller"):
            verifier.verify_render(yaml.safe_dump_all(docs), ["192.0.2.1/32"], [443],
                                   CONTROLLER, verifier.POSTGRES)
        workloads = subprocess.run(
            [str(ROOT / "scripts/deploy-poc.sh"), "--render-agents"],
            env={**os.environ, "AGENT_IMAGE": AGENT}, text=True, capture_output=True, check=True).stdout
        verifier.verify_workloads(workloads, AGENT)
        with self.assertRaisesRegex(ValueError, "WasmAgent image"):
            verifier.verify_workloads(workloads.replace(AGENT, CONTROLLER, 1), AGENT)

    def test_agent_render_checks_image_and_executor_runtime_class(self):
        spec = importlib.util.spec_from_file_location("portable_verifier", VERIFIER)
        verifier = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(verifier)
        rendered = subprocess.run(
            [str(ROOT / "scripts/deploy-poc.sh"), "--render-direct-gate"],
            env={**os.environ, "AGENT_IMAGE": AGENT, "AGENT_IMAGE_PULL_SECRET": ""},
            text=True, capture_output=True, check=True).stdout
        executor = yaml.safe_load((ROOT / "config/spinkube/shim-executor.yaml").read_text(encoding="utf-8"))
        verifier.verify_agent(rendered, AGENT, executor)
        with self.assertRaisesRegex(ValueError, "pinned agent image"):
            verifier.verify_agent(rendered.replace(AGENT, "registry.invalid/agent:latest"), AGENT, executor)
        with self.assertRaisesRegex(ValueError, "executor"):
            verifier.verify_agent(rendered.replace("executor: containerd-shim-spin", "executor: other"), AGENT, executor)
        executor["spec"]["deploymentConfig"]["runtimeClassName"] = "wrong"
        with self.assertRaisesRegex(ValueError, "RuntimeClass"):
            verifier.verify_agent(rendered, AGENT, executor)

    def test_live_reconciled_agent_checks(self):
        spec = importlib.util.spec_from_file_location("portable_verifier", VERIFIER)
        verifier = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(verifier)
        config = {"AGENT_NAMESPACE": "agents", "AGENT_SERVICE_ACCOUNT": "poc-agent",
                  "AGENT_IMAGE_PULL_SECRET": "", "CAPABILITY_GATEWAY_URL": "http://poc-controller:8080"}
        deployment = {"kind": "Deployment", "spec": {"template": {"spec": {"containers": [{
            "name": "controller", "image": CONTROLLER,
            "env": [{"name": name, "value": value} for name, value in config.items()]}]}}}}
        workloads = {name: {"kind": "WasmAgent", "metadata": {"name": name},
                            "spec": {"image": AGENT, "serviceName": name},
                            "status": {"runtimeServiceName": name + "-runtime"}}
                     for name in ("coordinator", "researcher")}
        spinapps = {name + "-runtime": {"kind": "SpinApp", "spec": {
            "image": AGENT, "executor": "containerd-shim-spin", "serviceAccountName": "poc-agent",
            "variables": [{"name": "gateway_url", "value": config["CAPABILITY_GATEWAY_URL"]}]}}
                    for name in workloads}
        executor = yaml.safe_load((ROOT / "config/spinkube/shim-executor.yaml").read_text())

        def fake_run(command, env):
            resource, name = command[4:6]
            return json.dumps({"deployment": {"poc-controller": deployment},
                               "wasmagent": workloads, "spinapp": spinapps}[resource][name])

        with mock.patch.object(verifier, "run", side_effect=fake_run):
            verifier.verify_live_workloads("kubectl", "agents", {}, AGENT, executor, config,
                                           "poc-controller", CONTROLLER)
            for key, value in (("image", CONTROLLER), ("executor", "other"),
                               ("serviceAccountName", "wrong")):
                original = spinapps["researcher-runtime"]["spec"][key]
                spinapps["researcher-runtime"]["spec"][key] = value
                with self.subTest(key=key), self.assertRaises(ValueError):
                    verifier.verify_live_workloads("kubectl", "agents", {}, AGENT, executor, config,
                                                   "poc-controller", CONTROLLER)
                spinapps["researcher-runtime"]["spec"][key] = original
            deployment["spec"]["template"]["spec"]["containers"][0]["env"].append(
                {"name": "GOOGLE_APPLICATION_CREDENTIALS", "value": "/tmp/key"})
            with self.assertRaisesRegex(ValueError, "cloud-specific"):
                verifier.verify_live_workloads("kubectl", "agents", {}, AGENT, executor, config,
                                               "poc-controller", CONTROLLER)

    def test_fault_matrix(self):
        result = subprocess.run(
            [sys.executable, *([f"-{'O' * sys.flags.optimize}"] if sys.flags.optimize else []),
             "-B", str(ROOT / "scripts" / "test-portable-k8s-faults.py")],
            cwd=ROOT, text=True, capture_output=True, timeout=300,
        )
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("4 portable fault cases detected", result.stdout)


if __name__ == "__main__":
    unittest.main()
