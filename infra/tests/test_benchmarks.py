#!/usr/bin/env python3
"""Offline tests for benchmark collection and orchestration."""
import csv
import hashlib
import importlib.util
import io
import json
import os
from pathlib import Path
import stat
import subprocess
import tempfile
import threading
import unittest
from unittest import mock

import yaml

ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "scripts" / "run-benchmarks.py"
spec = importlib.util.spec_from_file_location("benchmark_runner", SCRIPT)
bench = importlib.util.module_from_spec(spec)
spec.loader.exec_module(bench)
kind_spec = importlib.util.spec_from_file_location("benchmark_kind", ROOT / "scripts/run-kind-benchmarks.py")
kind_bench = importlib.util.module_from_spec(kind_spec)
kind_spec.loader.exec_module(kind_bench)


class FakeClock:
    def __init__(self):
        self.value = 100.0
        self.lock = threading.Lock()

    def __call__(self):
        with self.lock:
            return self.value

    def sleep(self, seconds):
        with self.lock:
            self.value += seconds


class FakeCluster:
    def __init__(self, clock):
        self.clock = clock
        self.replicas = {"benchmark-wasm": 0, "benchmark-native": 0}
        self.samples = {"benchmark-wasm": 0, "benchmark-native": 0}
        self.generation = {"benchmark-wasm": 1, "benchmark-native": 1, "postgres": 1}
        self.cpu = 1000
        self.manifest = json.dumps({"config": {"size": 20}, "layers": [{"size": 100}]}).encode()
        self.digest = hashlib.sha256(self.manifest).hexdigest()
        self.calls = []
        self.missing_memory = False
        self.fail_invocation = False
        self.fail_cleanup = False
        self.invocation_failed = False

    @staticmethod
    def validate_spinapp(spec):
        if not spec.get("enableAutoscaling", False) and spec.get("replicas", 1) < 1:
            raise ValueError("SpinApp replicas must be positive without autoscaling")

    def pod(self, name, generation):
        return {"metadata": {"name": name, "uid": f"{name}-{generation}"},
                "status": {"phase": "Running", "podIP": "10.1.0.2",
                           "conditions": [{"type": "Ready", "status": "True"}],
                           "containerStatuses": [{"ready": True, "containerID": "containerd://abc123"}]}}

    def __call__(self, command, **kwargs):
        self.calls.append(command)
        if command[0] == "kubectl":
            if command[1:4] != ["--kubeconfig", command[2], "--request-timeout=30s"]:
                raise AssertionError(command)
            args = command[4:]
            if args == ["get", "nodes", "-o", "json"]:
                output = {"items": [{"metadata": {"name": "test-control-plane"},
                                     "status": {"nodeInfo": {"kubeletVersion": "v1.30.4"}}}]}
            elif "get" in args and "namespace" in args:
                output = {"metadata": {"labels": {"benchmark.wasmagenthq.io/isolated": "true"}}}
            elif "get" in args and "pods" in args:
                selector = args[args.index("-l") + 1]
                if selector.endswith("=control-plane"):
                    pods = [self.pod("controller", 1)]
                elif selector.endswith("=postgresql"):
                    pods = [self.pod("postgres", self.generation["postgres"])]
                elif selector.endswith("=controller-manager"):
                    pods = [self.pod("operator", 1)]
                elif selector.endswith("=runtime-class-manager"):
                    pods = [self.pod("runtime-manager", 1)]
                else:
                    name = "benchmark-wasm" if selector.endswith("=benchmark-wasm") else "benchmark-native"
                    pods = [self.pod(f"{name}-{i}", self.generation[name])
                            for i in range(self.replicas[name])]
                output = {"items": pods}
            elif "get" in args and ("spinapp" in args or "deployment" in args):
                name = args[args.index("get") + 2]
                image = f"localhost:5001/wasmagenthq/agent@sha256:{self.digest}"
                spec = {"replicas": self.replicas[name]}
                if "spinapp" in args:
                    spec = {"image": image, "enableAutoscaling": True}
                else:
                    spec["template"] = {"spec": {"containers": [{"image": image}]}}
                output = {"spec": spec}
            elif "patch" in args:
                resource = args[args.index("patch") + 1]
                name = args[args.index("patch") + 2]
                replicas = json.loads(args[args.index("-p") + 1])["spec"]["replicas"]
                if resource == "spinapp":
                    self.validate_spinapp({"replicas": replicas})
                if resource != "deployment":
                    raise AssertionError(command)
                if self.fail_cleanup and replicas == 0 and self.invocation_failed:
                    raise ValueError("cleanup failed")
                self.replicas[name] = replicas
                if replicas == 1:
                    self.samples[name] += 1
                    self.clock.sleep(self.samples[name] / 100)
                output = ""
            elif "delete" in args:
                pod = args[args.index("pod") + 1]
                name = "postgres" if pod == "postgres" else pod.rsplit("-", 1)[0]
                self.generation[name] += 1
                self.clock.sleep(0.04)
                output = ""
            elif "exec" in args:
                output = "ready"
            else:
                raise AssertionError(command)
        elif command[:2] == ["docker", "inspect"]:
            output = "test"
        elif command[:3] == ["docker", "exec", "test-control-plane"]:
            if command[3:5] == ["crictl", "inspect"]:
                output = {"info": {"pid": 42}}
            elif command[3] == "curl":
                output = "200"
            elif command[3:5] == ["sh", "-c"]:
                if self.fail_invocation:
                    self.invocation_failed = True
                    raise subprocess.CalledProcessError(1, command)
                output = "100.0 8192"
            elif command[-1] == "/proc/42/cgroup":
                output = "0::/test"
            elif command[-1].endswith("/memory.current"):
                output = "" if self.missing_memory else "4096"
            elif command[-1].endswith("/cpu.stat"):
                self.cpu += 100000
                output = f"usage_usec {self.cpu}"
            else:
                raise AssertionError(command)
        elif command[0] == "curl":
            return subprocess.CompletedProcess(command, 0, self.manifest, b"")
        elif command[0] == "helm":
            if command[1] != "--kubeconfig" or not command[2]:
                raise AssertionError(command)
            name = "cilium" if "kube-system" in command else "spin-operator"
            output = [{"name": name, "chart": name + "-1.0.0"}]
        elif command[:2] == ["kind", "version"]:
            output = "kind v0.24.0"
        elif command[:3] == ["git", "rev-parse", "HEAD"]:
            output = "a" * 40
        else:
            raise AssertionError(command)
        if not isinstance(output, str):
            output = json.dumps(output)
        return subprocess.CompletedProcess(command, 0, output, "")


class BenchmarkTests(unittest.TestCase):
    @staticmethod
    def kubeconfig(server="https://127.0.0.1:6443", context="kind-test"):
        return (
            f"current-context: {context}\n"
            "clusters:\n"
            f"- name: test\n  cluster:\n    server: {server}\n"
            "contexts:\n"
            f"- name: {context}\n  context:\n    cluster: test\n"
        )

    @staticmethod
    def cluster_results():
        return {
            "scope": "test_fixture_only",
            "cluster": {"name": "kind-test", "nodes": [{"kernel": "test"}]},
            "fixed_system_overhead": {
                name: {"rss_bytes": 100, "cpu_cores": 0.1}
                for name in bench.COMPONENTS
            },
            "per_agent_marginal": {
                name: {
                    "cold_start_ms": {"p50": 10, "p95": 20, "p99": 30},
                    "idle_rss_bytes": 100,
                    "active_rss_bytes": 200,
                    "artifact_bytes": 300,
                    "max_density_agents": 5,
                    "sustained_throughput_rps": 50,
                    "restart_recovery_ms": 40,
                }
                for name in bench.VARIANTS
            },
        }

    def run_script(self, *args, env=None):
        return subprocess.run(
            [str(SCRIPT), *args], cwd=ROOT, text=True, capture_output=True,
            env={**os.environ, "KUBECONFIG": "", **(env or {})},
        )

    def test_plan_is_offline_and_separates_overhead(self):
        result = self.run_script("--plan-only")
        self.assertEqual(result.returncode, 0, result.stderr)
        plan = json.loads(result.stdout)
        self.assertEqual(plan["status"], "available")
        self.assertEqual(plan["fixed_system_overhead"], ["control_plane", "postgresql", "spinkube"])
        self.assertIn("per_agent_marginal", plan)
        self.assertEqual(set(plan["metrics"]), set(bench.METRICS))
        self.assertEqual(plan["parameters"]["cold_start_percentiles"], [50, 95, 99])

    def test_unsafe_targets_are_rejected_without_cluster_calls(self):
        with tempfile.TemporaryDirectory() as temp:
            config = Path(temp) / "config"
            for args, env in (
                (("--cluster-name", "aks-prod-example"), {}),
                (("--kubeconfig", "/tmp/Azure-config"), {}),
                ((), {"KUBECONFIG": "/tmp/shared-platform-config"}),
            ):
                with self.subTest(args=args, env=env):
                    result = self.run_script(*args, env=env)
                    self.assertNotEqual(result.returncode, 0)
                    self.assertIn("forbidden", result.stderr)
            config.write_text("clusters:\n- name: azure-example\n", encoding="utf-8")
            for args, env in (
                (("--kubeconfig", str(config)), {}),
                ((), {"KUBECONFIG": str(config)}),
            ):
                result = self.run_script(*args, env=env)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("forbidden", result.stderr)

    def test_execute_fails_closed_when_probe_fails(self):
        with tempfile.TemporaryDirectory() as temp:
            config = Path(temp) / "config"
            config.write_text(self.kubeconfig(), encoding="utf-8")
            output = Path(temp) / "results"
            runner = mock.Mock(side_effect=subprocess.CalledProcessError(1, ["kubectl"]))
            with mock.patch.dict(os.environ, {"KUBECONFIG": ""}):
                with self.assertRaises(subprocess.CalledProcessError):
                    bench.execute(str(config), output, runner)
            self.assertFalse(output.exists())

    def test_fake_runner_collects_and_publishes_all_metrics(self):
        with tempfile.TemporaryDirectory() as temp, mock.patch.dict(os.environ, {"KUBECONFIG": ""}):
            config = Path(temp) / "config"
            config.write_text(self.kubeconfig(), encoding="utf-8")
            output = Path(temp) / "results"
            clock = FakeClock()
            runner = FakeCluster(clock)
            with mock.patch.object(bench, "host_metadata", return_value={"cpu_model": "fixture"}):
                result = bench.execute(str(config), output, runner, 3, clock, clock.sleep)
            self.assertEqual(json.loads((output / "results.json").read_text()), result)
            with (output / "results.csv").open(newline="", encoding="utf-8") as file:
                rows = list(csv.DictReader(file))
            self.assertEqual(len(rows), 24)
            self.assertEqual(result["fixed_system_overhead"]["postgresql"]["rss_bytes"], 4096)
            for metrics in result["per_agent_marginal"].values():
                self.assertAlmostEqual(metrics["cold_start_ms"]["p50"], 20)
                self.assertAlmostEqual(metrics["cold_start_ms"]["p95"], 29)
                self.assertAlmostEqual(metrics["cold_start_ms"]["p99"], 29.8)
                self.assertEqual(metrics["artifact_bytes"], len(runner.manifest) + 120)
                self.assertEqual(metrics["max_density_agents"], 10)
                self.assertGreater(metrics["sustained_throughput_rps"], 0)
            self.assertAlmostEqual(result["postgresql_restart_recovery_ms"], 40)
            self.assertEqual(runner.replicas, {"benchmark-wasm": 0, "benchmark-native": 0})
            patches = [call for call in runner.calls if "patch" in call]
            self.assertTrue(all(call[call.index("patch") + 1] == "deployment" for call in patches))
            loads = [call for call in runner.calls if call[:3] ==
                     ["docker", "exec", "test-control-plane"] and call[3:5] == ["sh", "-c"]]
            self.assertEqual(len(loads), 2)
            for call in loads:
                self.assertIn("--parallel-max 4", call[5])
                self.assertIn('timeout "$duration" stdbuf -oL curl', call[5])
                self.assertIn("sleep 0.1", call[5])

    def test_fake_enforces_spinapp_webhook(self):
        with self.assertRaisesRegex(ValueError, "replicas must be positive"):
            FakeCluster.validate_spinapp({"replicas": 0})
        FakeCluster.validate_spinapp({"enableAutoscaling": True, "replicas": 0})
        FakeCluster.validate_spinapp({"replicas": 1})

    def test_missing_probe_does_not_publish(self):
        with tempfile.TemporaryDirectory() as temp, mock.patch.dict(os.environ, {"KUBECONFIG": ""}):
            config = Path(temp) / "config"
            config.write_text(self.kubeconfig(), encoding="utf-8")
            clock = FakeClock()
            runner = FakeCluster(clock)
            runner.missing_memory = True
            output = Path(temp) / "results"
            with self.assertRaises(ValueError):
                bench.execute(str(config), output, runner, 3, clock, clock.sleep)
            self.assertFalse(output.exists())

    def test_failed_load_cleans_up_without_publishing(self):
        with tempfile.TemporaryDirectory() as temp, mock.patch.dict(os.environ, {"KUBECONFIG": ""}):
            config = Path(temp) / "config"
            config.write_text(self.kubeconfig(), encoding="utf-8")
            clock = FakeClock()
            runner = FakeCluster(clock)
            runner.fail_invocation = True
            runner.fail_cleanup = True
            output = Path(temp) / "results"
            with mock.patch("sys.stderr", new_callable=io.StringIO) as stderr, \
                 self.assertRaises(subprocess.CalledProcessError):
                bench.execute(str(config), output, runner, 3, clock, clock.sleep)
            self.assertIn("cleanup failed", stderr.getvalue())
            self.assertFalse(output.exists())

    def test_failed_load_scales_down_when_cleanup_succeeds(self):
        clock = FakeClock()
        runner = FakeCluster(clock)
        runner.fail_invocation = True
        collector = bench.ClusterCollector("config", runner, clock, clock.sleep)
        collector.node = "test-control-plane"
        with self.assertRaises(subprocess.CalledProcessError):
            collector.measure_variant("wasm_spin", 3)
        self.assertEqual(runner.replicas["benchmark-wasm"], 0)

    def test_orchestrator_renders_isolated_credential_free_workloads(self):
        calls = []

        class Runner:
            def run(self, command, *, env, input_text=None, **kwargs):
                calls.append((command, env, input_text))
                if command == ["kubectl", "apply", "-f", "-"]:
                    for doc in yaml.safe_load_all(input_text):
                        if doc["kind"] == "SpinApp":
                            FakeCluster.validate_spinapp(doc["spec"])
                if command[0] == "curl":
                    return "Docker-Content-Digest: sha256:" + "a" * 64 + "\n"
                if "portable-k8s-api.py" in " ".join(command):
                    return json.dumps({"cidrs": ["192.0.2.1/32"], "ports": [443]})
                return ""

        kind_bench.deploy(Path("/tmp/example"), {"PATH": "/bin"}, Runner())
        manifests = [input_text for command, _, input_text in calls
                     if command == ["kubectl", "apply", "-f", "-"]]
        self.assertEqual(len(manifests), 3)
        secret = json.loads(manifests[0])
        self.assertIn("@wasmagenthq-wasmagenthq-postgresql:5432/", secret["stringData"]["database-url"])
        initial = list(yaml.safe_load_all(manifests[1]))
        executor = next(doc for doc in initial if doc["kind"] == "SpinAppExecutor")
        documents = list(yaml.safe_load_all(manifests[2]))
        spin = next(doc for doc in documents if doc["kind"] == "SpinApp")
        native = next(doc for doc in documents if doc["kind"] == "Deployment")
        account = next(doc for doc in initial if doc["kind"] == "ServiceAccount")
        self.assertFalse(account["automountServiceAccountToken"])
        self.assertFalse(native["spec"]["template"]["spec"]["automountServiceAccountToken"])
        self.assertTrue(spin["spec"]["enableAutoscaling"])
        self.assertNotIn("replicas", spin["spec"])
        self.assertEqual(native["spec"]["replicas"], 0)
        self.assertEqual(executor["metadata"]["name"], "containerd-shim-spin")
        wait_index = next(i for i, (command, _, _) in enumerate(calls) if "wait" in command)
        apply_index = next(i for i, (_, _, text) in enumerate(calls) if text == manifests[2])
        self.assertLess(wait_index, apply_index)
        self.assertTrue(any("patch" in command and "benchmark-wasm" in command and
                            "deployment" in command for command, _, _ in calls))
        self.assertTrue(all("--provenance=false" in command and "--sbom=false" in command
                            for command, _, _ in calls if command[:2] == ["docker", "build"]))
        self.assertIn("@sha256:", spin["spec"]["image"])
        self.assertIn("@sha256:", native["spec"]["template"]["spec"]["containers"][0]["image"])

    def test_workflow_is_manual_pinned_and_always_tears_down(self):
        workflow = yaml.load((ROOT / ".github/workflows/isolated-benchmarks.yml").read_text(),
                             Loader=yaml.BaseLoader)
        self.assertEqual(set(workflow["on"]), {"workflow_dispatch"})
        self.assertEqual(workflow["permissions"], {"contents": "read"})
        job = workflow["jobs"]["benchmarks"]
        self.assertEqual(job["runs-on"], "ubuntu-latest")
        self.assertEqual(job["timeout-minutes"], "90")
        for step in job["steps"]:
            if "uses" in step:
                self.assertRegex(step["uses"], r"^[^@]+@[0-9a-f]{40}$")
        checkout = next(step for step in job["steps"] if step.get("uses", "").startswith("actions/checkout@"))
        self.assertEqual(checkout["with"]["persist-credentials"], "false")
        upload = next(step for step in job["steps"] if step.get("name") == "Upload measurements")
        self.assertEqual(upload["with"]["if-no-files-found"], "error")
        self.assertEqual(
            {Path(p).name for p in upload["with"]["path"].split()},
            {
                "results.json",
                "results.csv",
                "shared-runtime-results.json",
                "shared-runtime-results.csv",
            },
        )
        teardown = next(step for step in job["steps"] if step.get("name") == "Tear down isolated resources")
        self.assertEqual(teardown["if"], "always()")
        self.assertIn("--teardown", teardown["run"])

    def test_azure_kubeconfig_markers_are_rejected(self):
        with tempfile.TemporaryDirectory() as temp:
            config = Path(temp) / "config"
            for marker in ("https://cluster.azmk8s.io:443", "kubelogin",
                           "https://login.microsoftonline.com/tenant"):
                config.write_text(self.kubeconfig() + f"users:\n- name: {marker!r}\n  user: {{}}\n", encoding="utf-8")
                for args, env in ((("--kubeconfig", str(config)), {}),
                                  ((), {"KUBECONFIG": str(config)})):
                    with self.subTest(marker=marker, args=args):
                        result = self.run_script(*args, env=env)
                        self.assertNotEqual(result.returncode, 0)
                        self.assertIn("forbidden", result.stderr)

    def test_kubeconfig_credentials_and_identifying_fields(self):
        with tempfile.TemporaryDirectory() as temp, mock.patch.dict(os.environ, {"KUBECONFIG": ""}):
            config = Path(temp) / "config"
            document = yaml.safe_load(self.kubeconfig())
            document["clusters"][0]["cluster"]["certificate-authority-data"] = "YWaksYW"
            document["users"] = [{"name": "local", "user": {
                "client-certificate-data": "YWaksYW", "client-key-data": "YWaksYW"}}]
            config.write_text(yaml.safe_dump(document), encoding="utf-8")
            self.assertEqual(bench.check_target("", str(config)), document)
            kind_bench.kind_setup.validate_target("wasmagenthq-bench-test", str(config))
            for field in ("exec", "auth-provider"):
                with self.subTest(field=field):
                    document["users"][0]["user"][field] = {}
                    config.write_text(yaml.safe_dump(document), encoding="utf-8")
                    with self.assertRaisesRegex(ValueError, "forbidden"):
                        bench.check_target("", str(config))
                    del document["users"][0]["user"][field]
            document["contexts"][0]["context"]["user"] = "azure-user"
            config.write_text(yaml.safe_dump(document), encoding="utf-8")
            with self.assertRaisesRegex(ValueError, "forbidden"):
                bench.check_target("", str(config))

    def test_kubeconfig_is_read_once_and_expands_home(self):
        with tempfile.TemporaryDirectory() as temp, \
             mock.patch.dict(os.environ, {"KUBECONFIG": "~/config", "HOME": temp}):
            config = Path(temp) / "config"
            config.write_text(self.kubeconfig(), encoding="utf-8")
            clock = FakeClock()
            runner = FakeCluster(clock)
            original_open = os.open
            paths = []

            def open_file(path, *args, **kwargs):
                paths.append(path)
                return original_open(path, *args, **kwargs)

            with mock.patch.object(bench.os, "open", side_effect=open_file), \
                 mock.patch.object(bench, "host_metadata", return_value={}):
                bench.collect_cluster("~/config", runner, 3, clock, clock.sleep)
            self.assertEqual(paths.count(config), 1)
            self.assertTrue(all(call[2] == str(config) for call in runner.calls
                                if call[0] in ("kubectl", "helm")))

    def test_index_manifest_and_invalid_descriptors(self):
        child = json.dumps({"config": {"size": 20}, "layers": [{"size": 100}]}).encode()
        child_digest = "sha256:" + hashlib.sha256(child).hexdigest()
        for media in ("application/vnd.oci.image.index.v1+json",
                      "application/vnd.docker.distribution.manifest.list.v2+json"):
            index = json.dumps({"mediaType": media, "manifests": [
                {"digest": child_digest, "platform": {"os": "linux", "architecture": "amd64"}},
                {"digest": "sha256:" + "0" * 64, "platform": {"os": "unknown", "architecture": "unknown"}},
            ]}).encode()
            digest = hashlib.sha256(index).hexdigest()
            calls = []

            def runner(command, **kwargs):
                calls.append((command, kwargs))
                raw = child if command[-1].endswith(child_digest) else index
                return subprocess.CompletedProcess(command, 0, raw, b"")

            collector = bench.ClusterCollector("config", runner, None, None)
            self.assertEqual(collector.artifact_size(f"localhost:5001/wasmagenthq/agent@sha256:{digest}"),
                             len(child) + 120)
            self.assertEqual(len(calls), 2)
            self.assertTrue(all("--max-time" in command and kwargs["timeout"] == 35
                                and "application/vnd.oci.image.index.v1+json" in command[command.index("--header") + 1]
                                and "application/vnd.docker.distribution.manifest.list.v2+json" in command[command.index("--header") + 1]
                                for command, kwargs in calls))
            corrupt = mock.Mock(return_value=subprocess.CompletedProcess([], 0, b"corrupt", b""))
            collector.runner = corrupt
            with self.assertRaisesRegex(ValueError, "digest mismatch"):
                collector.artifact_size(f"localhost:5001/wasmagenthq/agent@sha256:{digest}")
            def corrupt_child(command, **kwargs):
                raw = b"corrupt" if command[-1].endswith(child_digest) else index
                return subprocess.CompletedProcess(command, 0, raw, b"")
            collector.runner = corrupt_child
            with self.assertRaisesRegex(ValueError, "digest mismatch"):
                collector.artifact_size(f"localhost:5001/wasmagenthq/agent@sha256:{digest}")
        for invalid in ({}, {"config": {}, "layers": []}, {"manifests": [{}]},
                        {"config": {"size": 1}, "layers": [None]}):
            raw = json.dumps(invalid).encode()
            digest = hashlib.sha256(raw).hexdigest()
            runner = mock.Mock(return_value=subprocess.CompletedProcess([], 0, raw, b""))
            with self.subTest(invalid=invalid), self.assertRaises(ValueError):
                bench.ClusterCollector("config", runner, None, None).artifact_size(
                    f"localhost:5001/wasmagenthq/agent@sha256:{digest}")

    def test_kind_main_cli_and_errors(self):
        runner = mock.Mock()
        with mock.patch.dict(os.environ, {"KUBECONFIG": ""}), \
             mock.patch.object(kind_bench.kind_setup, "teardown") as teardown:
            self.assertEqual(kind_bench.main(["--teardown"], runner), 0)
            teardown.assert_called_once_with("wasmagenthq-bench-isolated", runner)
        with mock.patch.dict(os.environ, {"KUBECONFIG": ""}), \
             mock.patch("sys.stderr", new_callable=io.StringIO):
            self.assertEqual(kind_bench.main(["--execute"], runner), 1)
            self.assertEqual(kind_bench.main(["--teardown", "--cluster-name", "unsafe"], runner), 1)
            with mock.patch.object(kind_bench.kind_setup, "validate_target", side_effect=yaml.YAMLError("bad YAML")):
                self.assertEqual(kind_bench.main(["--teardown"], runner), 1)
        with mock.patch.dict(os.environ, {"KUBECONFIG": ""}), \
             mock.patch.object(kind_bench.kind_setup, "provision",
                               return_value=(Path("/tmp/example"), {"KUBECONFIG": "/tmp/config"}, None, None, None)), \
             mock.patch.object(kind_bench, "deploy") as deploy:
            self.assertEqual(kind_bench.main(["--execute", "--out-dir", "/tmp/output", "--samples", "3"], runner), 0)
            deploy.assert_called_once()
            self.assertIn("--execute", runner.run.call_args.args[0])

    def test_subprocess_timeouts_and_kubectl_request_timeout(self):
        runner = mock.Mock(return_value=subprocess.CompletedProcess([], 0, "ok", ""))
        bench.run_checked(["echo", "ok"], runner)
        self.assertEqual(runner.call_args.kwargs["timeout"], 120)
        with mock.patch.object(kind_bench.kind_setup.subprocess, "run",
                               return_value=subprocess.CompletedProcess([], 0, "ok", "")) as run:
            kind_bench.kind_setup.CommandRunner().run(["kubectl", "get", "pods"], env={})
            self.assertEqual(run.call_args.args[0][1], "--request-timeout=30s")
            self.assertEqual(run.call_args.kwargs["timeout"], 3600)
        with mock.patch.object(kind_bench.kind_setup.subprocess, "run",
                               side_effect=subprocess.TimeoutExpired("kubectl", 3600)):
            with self.assertRaisesRegex(ValueError, "timed out"):
                kind_bench.kind_setup.CommandRunner().run(["kubectl", "get", "pods"], env={})

    def test_invalid_kubeconfig_entries_fail_closed(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            config = root / "config"
            config.write_text("isolated", encoding="utf-8")
            symlink = root / "link"
            symlink.symlink_to(config)
            fifo = root / "fifo"
            os.mkfifo(fifo)
            for path in (symlink, fifo, root, root / "missing"):
                for args, env in ((("--kubeconfig", str(path)), ()),
                                  ((), (("KUBECONFIG", str(path)),))):
                    with self.subTest(path=path, args=args):
                        result = self.run_script(*args, env=dict(env))
                        self.assertNotEqual(result.returncode, 0)
                        self.assertIn("benchmark error", result.stderr)
            with mock.patch.dict(os.environ, {"KUBECONFIG": ""}), \
                 mock.patch.object(bench.os, "open", side_effect=PermissionError("unreadable")):
                with self.assertRaises(PermissionError):
                    bench.check_target("", str(config))

    def test_kubeconfig_requires_kind_context_and_loopback_servers(self):
        with tempfile.TemporaryDirectory() as temp, mock.patch.dict(os.environ, {"KUBECONFIG": ""}):
            config = Path(temp) / "config"
            for server in ("https://127.0.0.1:6443", "https://localhost:6443", "https://[::1]:6443"):
                with self.subTest(server=server):
                    config.write_text(self.kubeconfig(server), encoding="utf-8")
                    bench.check_target("", str(config))
            for server, context in (
                ("https://192.0.2.1:6443", "kind-test"),
                ("https://example.invalid:6443", "kind-test"),
                ("https://127.0.0.1:6443", "other"),
                ("http://127.0.0.1:6443", "kind-test"),
                ("https://127.0.0.1.example.invalid:6443", "kind-test"),
            ):
                with self.subTest(server=server, context=context):
                    config.write_text(self.kubeconfig(server, context), encoding="utf-8")
                    with self.assertRaises(ValueError):
                        bench.check_target("", str(config))
            config.write_text(self.kubeconfig().replace(
                "contexts:\n", "- name: remote\n  cluster:\n    server: https://192.0.2.1:6443\ncontexts:\n"
            ), encoding="utf-8")
            with self.assertRaises(ValueError):
                bench.check_target("", str(config))
            for document in (
                self.kubeconfig().replace("server: https://127.0.0.1:6443",
                                          "server: https://127.0.0.1:6443\n    proxy-url: http://example.invalid"),
                self.kubeconfig().replace("    cluster: test\n", "    cluster: [test]\n"),
                self.kubeconfig().replace("current-context: kind-test", "current-context: kind-missing"),
            ):
                with self.subTest(document=document):
                    config.write_text(document, encoding="utf-8")
                    with self.assertRaises(ValueError):
                        bench.check_target("", str(config))

    def test_allowlist_refusal_precedes_collector(self):
        with tempfile.TemporaryDirectory() as temp, mock.patch.dict(os.environ, {"KUBECONFIG": ""}):
            config = Path(temp) / "config"
            config.write_text(self.kubeconfig("https://192.0.2.1:6443"), encoding="utf-8")
            output = Path(temp) / "results"
            with mock.patch.object(bench, "collect_cluster") as collector:
                with self.assertRaises(ValueError):
                    bench.execute(str(config), output, mock.Mock())
                collector.assert_not_called()
            self.assertFalse(output.exists())

    def test_execute_refuses_unsafe_targets_before_collector(self):
        with tempfile.TemporaryDirectory() as temp:
            config = Path(temp) / "config"
            config.write_text(self.kubeconfig() + "users:\n- name: azure-example\n  user: {}\n", encoding="utf-8")
            output = Path(temp) / "results"
            with mock.patch.dict(os.environ, {"KUBECONFIG": ""}), \
                 mock.patch.object(bench, "collect_cluster") as collector:
                with self.assertRaisesRegex(ValueError, "forbidden"):
                    bench.execute(str(config), output, mock.Mock())
                collector.assert_not_called()
            self.assertFalse(output.exists())

    def test_injected_results_write_separate_atomic_files(self):
        fixture = self.cluster_results()
        runner = mock.Mock()
        with tempfile.TemporaryDirectory() as temp:
            config = Path(temp) / "config"
            config.write_text(self.kubeconfig(), encoding="utf-8")
            output = Path(temp) / "results"
            with mock.patch.dict(os.environ, {"KUBECONFIG": ""}), \
                 mock.patch.object(bench, "collect_cluster", return_value=fixture) as collector:
                self.assertEqual(bench.execute(str(config), output, runner), fixture)
            collector.assert_called_once_with(str(config), runner, 10, bench.time.monotonic, bench.time.sleep,
                                              yaml.safe_load(config.read_text()))
            self.assertEqual(json.loads((output / "results.json").read_text()), fixture)
            with (output / "results.csv").open(newline="", encoding="utf-8") as file:
                rows = list(csv.DictReader(file))
            self.assertEqual({row["category"] for row in rows},
                             {"fixed_system_overhead", "per_agent_marginal"})
            self.assertEqual({row["component_or_variant"] for row in rows
                              if row["category"] == "fixed_system_overhead"}, set(bench.COMPONENTS))
            self.assertEqual({row["component_or_variant"] for row in rows
                              if row["category"] == "per_agent_marginal"}, set(bench.VARIANTS))

    def test_fixed_and_marginal_must_be_separate(self):
        fixture = self.cluster_results()
        fixture["fixed_system_overhead"]["wasm_spin"] = {"rss_bytes": 1, "cpu_cores": 1}
        with tempfile.TemporaryDirectory() as temp:
            output = Path(temp) / "results"
            with self.assertRaisesRegex(ValueError, "separated"):
                bench.write_cluster_results(output, fixture)
            self.assertFalse(output.exists())

    def test_missing_metric_is_rejected(self):
        fixture = self.cluster_results()
        del fixture["per_agent_marginal"]["wasm_spin"]["active_rss_bytes"]
        with tempfile.TemporaryDirectory() as temp:
            output = Path(temp) / "results"
            with self.assertRaisesRegex(ValueError, "missing metric"):
                bench.write_cluster_results(output, fixture)
            self.assertFalse(output.exists())

    def test_invalid_metrics_are_rejected(self):
        for value in (-1, float("nan"), float("inf"), True, "1"):
            with self.subTest(value=value):
                fixture = self.cluster_results()
                fixture["per_agent_marginal"]["rust_container"]["idle_rss_bytes"] = value
                with self.assertRaises(ValueError):
                    bench.validate_cluster_results(fixture)
        fixture = self.cluster_results()
        fixture["fixed_system_overhead"]["postgresql"]["cpu_cores"] = -1
        with self.assertRaises(ValueError):
            bench.validate_cluster_results(fixture)

    def test_output_rejects_existing_files_and_symlinks(self):
        for name in ("results.json", "results.csv"):
            for symlink in (False, True):
                with self.subTest(name=name, symlink=symlink), tempfile.TemporaryDirectory() as temp:
                    output = Path(temp) / "results"
                    output.mkdir()
                    protected = Path(temp) / "protected"
                    protected.write_text("unchanged", encoding="utf-8")
                    destination = output / name
                    if symlink:
                        destination.symlink_to(protected)
                    else:
                        destination.write_text("unchanged", encoding="utf-8")
                    with self.assertRaises(FileExistsError):
                        bench.write_cluster_results(output, self.cluster_results())
                    self.assertEqual(protected.read_text(), "unchanged")
                    self.assertEqual(destination.read_text(), "unchanged")
                    self.assertEqual({p.name for p in output.iterdir()}, {name})

    def test_cleanup_failure_does_not_mask_publication_error_or_leak_fd(self):
        with tempfile.TemporaryDirectory() as temp:
            output = Path(temp) / "results"
            output.mkdir()
            (output / "results.csv").write_text("existing", encoding="utf-8")
            original_unlink = os.unlink
            original_close = os.close
            closed = []

            def unlink(name, *args, **kwargs):
                if str(name).endswith(".tmp"):
                    raise PermissionError("cleanup failure")
                return original_unlink(name, *args, **kwargs)

            def close(fd):
                closed.append(fd)
                return original_close(fd)

            with mock.patch.object(bench.os, "unlink", side_effect=unlink), \
                 mock.patch.object(bench.os, "close", side_effect=close), \
                 mock.patch("sys.stderr", new_callable=io.StringIO) as stderr:
                with self.assertRaises(FileExistsError):
                    bench.write_cluster_results(output, self.cluster_results())
            self.assertTrue(closed)
            with self.assertRaises(OSError):
                os.fstat(closed[-1])
            self.assertIn("cleanup failure", stderr.getvalue())
            self.assertEqual(stderr.getvalue().count("temporary cleanup failed"), 2)
            self.assertFalse((output / "results.json").exists())

    def test_percentiles_use_linear_interpolation(self):
        values = [40, 10, 30, 20]
        self.assertEqual(bench.percentile(values, 50), 25)
        self.assertAlmostEqual(bench.percentile(values, 95), 38.5)
        self.assertAlmostEqual(bench.percentile(values, 99), 39.7)
        for values, percentage in (([], 50), ([1], -1), ([float("nan")], 50)):
            with self.subTest(values=values, percentage=percentage):
                with self.assertRaises(ValueError):
                    bench.percentile(values, percentage)

    def test_local_comparison_uses_built_files_and_writes_json_and_csv(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            wasm = root / "wasm32-wasip1/release/wasmagenthq_agent.wasm"
            native = root / "release/wasmagenthq-container-agent"
            wasm.parent.mkdir(parents=True)
            native.parent.mkdir(parents=True)
            wasm.write_bytes(b"wasm fixture")
            native.write_bytes(b"native fixture")
            calls = []

            def runner(command, **kwargs):
                calls.append(command)
                if command[:2] == ["cargo", "metadata"]:
                    output = json.dumps({"target_directory": str(root)})
                elif command[:2] == ["git", "status"]:
                    output = " M fixture"
                else:
                    output = "fixture"
                return subprocess.CompletedProcess(command, 0, output, "")

            output = root / "results.json"
            with mock.patch.object(bench, "host_metadata", return_value={"cpu_model": "fixture"}):
                result = bench.artifact_compare(output, runner)
            self.assertEqual(result["scope"], "local_artifact_only")
            self.assertTrue(result["source_dirty"])
            self.assertEqual(result["artifacts"]["wasm"]["bytes"], len(b"wasm fixture"))
            self.assertEqual(result["artifacts"]["native"]["bytes"], len(b"native fixture"))
            self.assertEqual(json.loads(output.read_text()), result)
            with output.with_suffix(".csv").open(newline="", encoding="utf-8") as file:
                rows = list(csv.DictReader(file))
            self.assertEqual({row["variant"] for row in rows}, {"wasm", "native"})
            self.assertTrue(all(row["scope"] == "local_artifact_only" for row in rows))
            self.assertEqual(sum(call[:2] == ["cargo", "build"] for call in calls), 2)
            self.assertEqual(stat.S_IMODE(output.stat().st_mode), 0o600)
            self.assertEqual(stat.S_IMODE(output.with_suffix(".csv").stat().st_mode), 0o600)

    def test_artifact_output_rejects_existing_files_and_symlinks(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            wasm = root / "wasm32-wasip1/release/wasmagenthq_agent.wasm"
            native = root / "release/wasmagenthq-container-agent"
            wasm.parent.mkdir(parents=True)
            native.parent.mkdir(parents=True)
            wasm.write_bytes(b"wasm")
            native.write_bytes(b"native")

            def runner(command, **kwargs):
                stdout = (json.dumps({"target_directory": str(root)})
                          if command[:2] == ["cargo", "metadata"] else "")
                return subprocess.CompletedProcess(command, 0, stdout, "")

            protected = root / "protected"
            protected.write_text("unchanged", encoding="utf-8")
            for name in ("results.json", "results.csv"):
                for symlink in (False, True):
                    with self.subTest(name=name, symlink=symlink):
                        directory = root / f"case-{name}-{symlink}"
                        directory.mkdir()
                        destination = directory / name
                        if symlink:
                            destination.symlink_to(protected)
                        else:
                            destination.write_text("unchanged", encoding="utf-8")
                        with mock.patch.object(bench, "host_metadata", return_value={}):
                            with self.assertRaises(FileExistsError):
                                bench.artifact_compare(directory / "results.json", runner)
                        self.assertEqual(protected.read_text(), "unchanged")
                        self.assertEqual(destination.read_text(), "unchanged")
                        self.assertEqual({p.name for p in directory.iterdir()}, {name})

    def test_artifact_csv_path_rejected_before_build_and_main_forwards_runner(self):
        runner = mock.Mock()
        with self.assertRaisesRegex(ValueError, "csv extension"):
            bench.artifact_compare(Path("results.csv"), runner)
        runner.assert_not_called()
        with mock.patch.dict(os.environ, {"KUBECONFIG": ""}), \
             mock.patch.object(bench, "artifact_compare", return_value={}) as compare, \
             mock.patch("sys.stdout", new_callable=io.StringIO):
            self.assertEqual(bench.main(["--local-artifact-compare", "--out", "a.json"], runner), 0)
        compare.assert_called_once_with(Path("a.json"), runner)

    def test_throughput_script_flushes_on_timeout_and_accepts_early_budget_completion(self):
        import http.server
        import threading
        import time

        delay = {"seconds": 0.02}

        class Handler(http.server.BaseHTTPRequestHandler):
            def do_POST(self):
                length = int(self.headers.get("Content-Length", "0"))
                if length:
                    self.rfile.read(length)
                if delay["seconds"] > 0:
                    time.sleep(delay["seconds"])
                self.send_response(200)
                self.send_header("Content-Length", "2")
                self.end_headers()
                try:
                    self.wfile.write(b"ok")
                except (BrokenPipeError, ConnectionResetError):
                    return

            def log_message(self, format, *args):
                return

        server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        port = server.server_address[1]
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            def local_runner(command, **_kwargs):
                self.assertEqual(command[:3], ["docker", "exec", "local-node"])
                return subprocess.run(command[3:], check=True, capture_output=True, text=True, timeout=15)

            collector = bench.ClusterCollector("unused", local_runner, time.monotonic, time.sleep)
            collector.node = "local-node"
            pod = {"status": {"podIP": "127.0.0.1"}}
            with tempfile.TemporaryDirectory() as temp:
                mem_file = Path(temp) / "memory.current"
                mem_file.write_text("16384\n", encoding="utf-8")
                # Case 1: slow server (<100 RPS) terminated by timeout must still flush status lines
                rps_timeout, mem_timeout = collector.throughput_and_memory(
                    pod, port, temp, duration_seconds=2, request_budget=5000
                )
                self.assertGreater(rps_timeout, 0.0)
                self.assertEqual(mem_timeout, 16384)
                # Case 2: fast server completing small request budget early (curl exit 0) must succeed
                delay["seconds"] = 0.0
                rps_early, mem_early = collector.throughput_and_memory(
                    pod, port, temp, duration_seconds=5, request_budget=25
                )
                self.assertGreater(rps_early, 0.0)
                self.assertEqual(mem_early, 16384)
        finally:
            server.shutdown()
            server.server_close()
            thread.join(timeout=5)


if __name__ == "__main__":
    unittest.main()
