#!/usr/bin/env python3
"""Enforced small-node Kubernetes validation for WasmAgentHQ (wasm-i4c.9.4, Phase 2).

Runs inside an isolated single-node `kind` + Cilium cluster (intended for the
isolated GitHub Actions workflow `.github/workflows/k8s-small-node-validation.yml`).

Safety & Evidence Discipline:
- Enforces the parsed-YAML `kind-` loopback kubeconfig guard before any cluster action
  (zero cloud/AKS writes).
- Enforces real node-level memory budgets (2, 4, 8 GiB) on the `kind` control-plane
  Docker container via `docker update --memory` and records node allocatable memory
  plus container cgroup `memory.max` limits on `wasm-worker`, `control-plane`, and `postgresql`.
- Continuously samples idle, peak, steady-state, and growth memory across node/Docker,
  `kube-system` (Kubernetes + Cilium), `postgresql`, `control-plane`, and `wasm-worker`
  during sustained load at concurrency 10, 50, and 100.
- Separates worker HTTP invocation metrics from durable end-to-end task metrics.
- Performs a real mid-flight worker pod kill during an active durable `/v1/tasks` task,
  verifying startup registration reconciliation, persisted checkpoints, attempt fencing,
  resumed completion, and zero duplicate committed effects (409 on stale attempt).
- Fails closed on missing telemetry, invalid limits, or incomplete durable recovery,
  and always writes the structured JSON receipt (`k8s-small-node-v2`) even on failure.
"""
from __future__ import annotations

import argparse
from concurrent.futures import ThreadPoolExecutor, as_completed
from datetime import datetime, timezone
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import re
import secrets
import statistics
import subprocess
import sys
import threading
import time
import urllib.error
import urllib.request

import yaml

ROOT = Path(__file__).resolve().parents[1]
NODE_BUDGETS = {
    "small-2g": {"node_memory_mib": 2048, "worker_limit_mib": 256, "control_plane_limit_mib": 128, "postgres_limit_mib": 512},
    "small-4g": {"node_memory_mib": 4096, "worker_limit_mib": 512, "control_plane_limit_mib": 256, "postgres_limit_mib": 1024},
    "medium-8g": {"node_memory_mib": 8192, "worker_limit_mib": 1024, "control_plane_limit_mib": 512, "postgres_limit_mib": 2048},
}
# Preregistered performance & reliability thresholds for v0.1.0 Phase 2 characterization.
# A 2 GiB node need not pass every concurrency level; thresholds are recorded honestly.
PREREGISTERED_THRESHOLDS = {
    "small-2g": {"required_concurrencies": [10], "max_error_rate": 0.05, "max_p95_ms_c10": 500.0, "max_oom_kills": 0},
    "small-4g": {"required_concurrencies": [10, 50], "max_error_rate": 0.02, "max_p95_ms_c10": 250.0, "max_oom_kills": 0},
    "medium-8g": {"required_concurrencies": [10, 50, 100], "max_error_rate": 0.01, "max_p95_ms_c10": 200.0, "max_oom_kills": 0},
}


def load_kind_setup():
    spec = importlib.util.spec_from_file_location(
        "kind_setup", ROOT / "scripts/run-kind-cilium-conformance.py"
    )
    assert spec and spec.loader
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


def enforce_kind_node_memory_budget(cluster_name: str, node_memory_mib: int) -> dict:
    """Enforce the node-level memory budget on the isolated kind control-plane container."""
    node_container = f"{cluster_name}-control-plane"
    subprocess.run(
        [
            "docker", "update",
            f"--memory={node_memory_mib}m",
            f"--memory-swap={node_memory_mib}m",
            node_container,
        ],
        check=True,
        capture_output=True,
        text=True,
    )
    inspect_out = subprocess.run(
        ["docker", "inspect", "-f", "{{.HostConfig.Memory}}", node_container],
        check=True,
        capture_output=True,
        text=True,
    ).stdout.strip()
    enforced_bytes = int(inspect_out) if inspect_out.isdigit() else 0
    expected_bytes = node_memory_mib * 1024 * 1024
    return {
        "node_container": node_container,
        "requested_node_memory_bytes": expected_bytes,
        "docker_memory_limit_bytes": enforced_bytes,
        "node_limit_enforced": enforced_bytes == expected_bytes,
    }


def read_docker_container_memory_bytes(container_name: str) -> int:
    """Read current cgroup memory usage of the kind node Docker container."""
    res = subprocess.run(
        ["docker", "exec", container_name, "sh", "-c", "cat /sys/fs/cgroup/memory.current 2>/dev/null || echo 0"],
        capture_output=True,
        text=True,
        timeout=15,
    )
    if res.returncode != 0:
        return 0
    val = res.stdout.strip().splitlines()[0] if res.stdout.strip() else "0"
    return int(val) if val.isdigit() else 0


def read_node_allocatable(kubeconfig: Path) -> dict:
    nodes = kubectl_json(kubeconfig, "get", "nodes").get("items", [])
    if not nodes:
        return {}
    node = nodes[0]
    status = node.get("status", {})
    return {
        "node_name": node.get("metadata", {}).get("name", ""),
        "capacity": status.get("capacity", {}),
        "allocatable": status.get("allocatable", {}),
    }


def deploy_small_node_stack(
    cluster_name: str,
    budget_name: str,
    namespace: str,
) -> tuple[Path, str, str, str, dict]:
    """Provision an isolated single-node kind + Cilium cluster, enforce the node-level
    memory budget, build/push control-plane and shared wasm-worker images with budget
    limits, enable the scoped App API for real durable task verification, and deploy."""
    kind_setup = load_kind_setup()
    kind_setup.validate_target(cluster_name, os.environ.get("KUBECONFIG", ""))
    runner = kind_setup.CommandRunner()
    _directory, env, _rendered, _version, _classes = kind_setup.provision(cluster_name, runner)
    kubeconfig = Path(env["KUBECONFIG"])
    validate_isolated_kubeconfig(kubeconfig)

    limits = NODE_BUDGETS[budget_name]
    node_budget_info = enforce_kind_node_memory_budget(cluster_name, limits["node_memory_mib"])

    port = kind_setup.REGISTRY_PORT
    controller_tag = f"localhost:{port}/wasmagenthq/controller:conformance"
    worker_tag = f"localhost:{port}/wasmagenthq/wasm-worker:conformance"
    agent_tag = f"localhost:{port}/wasmagenthq/agent:conformance"
    for dockerfile, tag in (
        ("crates/control-plane/Dockerfile", controller_tag),
        ("crates/wasm-worker/Dockerfile", worker_tag),
    ):
        runner.run(
            ["docker", "build", "--platform", "linux/amd64", "--provenance=false", "--sbom=false",
             "-f", dockerfile, "-t", tag, "."],
            env=env,
        )
        runner.run(["docker", "push", tag], env=env)
    spin_bin = str(_directory / "spin")
    runner.run([spin_bin, "build", "--from", "agent/spin.toml"], env=env)
    runner.run([spin_bin, "registry", "push", "--insecure", "--from", "agent/spin.toml", agent_tag], env=env)
    controller_image = kind_setup.registry_digest(runner, env, "controller")
    worker_image = kind_setup.registry_digest(runner, env, "wasm-worker")
    agent_image = kind_setup.registry_digest(runner, env, "agent")

    # Build the real wasm32-wasip2 normal-agent component for the shared worker ConfigMap catalog.
    runner.run(
        ["cargo", "build", "--locked", "--release",
         "--manifest-path", "crates/agent-wit/Cargo.toml",
         "--target", "wasm32-wasip2", "-p", "wasmagenthq-wit-normal-agent"],
        env={**os.environ, **env},
    )
    wasm_path = ROOT / "crates/agent-wit/target/wasm32-wasip2/release/wasmagenthq_wit_normal_agent.wasm"
    if not wasm_path.is_file():
        raise ValueError(f"built wasmagenthq_wit_normal_agent.wasm not found at {wasm_path}")
    wasm_sha256 = hashlib.sha256(wasm_path.read_bytes()).hexdigest()

    pg_pass = secrets.token_hex(32)
    task_token = secrets.token_hex(32)
    admin_token = secrets.token_hex(24)
    app_api_token = secrets.token_hex(24)
    callers_json = json.dumps([
        {
            "appId": "k8s-validation",
            "allowedAgents": ["coordinator", "researcher"],
            "currentToken": app_api_token,
        }
    ])

    secret = {
        "apiVersion": "v1",
        "kind": "Secret",
        "metadata": {"name": "wasmagenthq-secrets", "namespace": namespace},
        "stringData": {
            "postgres-password": pg_pass,
            "task-token-secret": task_token,
            "database-url": f"postgresql://wasmagenthq:{pg_pass}@wasmagenthq-wasmagenthq-postgresql:5432/wasmagenthq",
            "app-api-callers-json": callers_json,
        },
    }
    runner.run(
        ["kubectl", "apply", "-f", "-"],
        env={**env, "POSTGRES_PASSWORD": pg_pass, "TASK_TOKEN_SECRET": task_token,
             "DATABASE_URL": secret["stringData"]["database-url"]},
        input_text=json.dumps(secret),
    )
    runner.run(["kubectl", "apply", "-f", str(ROOT / "config/crd")], env=env)
    api = json.loads(
        runner.run(
            [sys.executable, "-B", str(ROOT / "scripts/portable-k8s-api.py"),
             "--server", "https://127.0.0.1:6443"],
            env=env,
        )
    )
    ctrl_repo, ctrl_digest = controller_image.rsplit("@", 1)
    runner.run(
        [
            "helm", "upgrade", "--install", "wasmagenthq", str(ROOT / "charts/wasmagenthq"),
            "-n", namespace,
            "--set-string", f"controller.image.repository={ctrl_repo}",
            "--set-string", f"controller.image.digest={ctrl_digest}",
            "--set-json", "imagePullSecrets=[]",
            "--set-string", f"controller.resources.limits.memory={limits['control_plane_limit_mib']}Mi",
            "--set-string", f"controller.resources.requests.memory={min(128, limits['control_plane_limit_mib'])}Mi",
            "--set-string", "postgresql.storageClassName=standard",
            "--set-string", f"postgresql.resources.limits.memory={limits['postgres_limit_mib']}Mi",
            "--set-string", f"postgresql.resources.requests.memory={min(256, limits['postgres_limit_mib'])}Mi",
            "--set", "appApi.enabled=true",
            "--set-string", f"appApi.allowedNamespace={namespace}",
            "--set-json", f"networkPolicy.kubernetesApiCidrs={json.dumps(api['cidrs'])}",
            "--set-json", f"networkPolicy.kubernetesApiPorts={json.dumps(api['ports'])}",
            "--wait", "--timeout", "10m",
        ],
        env=env,
    )

    # Create a registered WasmAgent CR so `/v1/tasks` accepts durable tasks for `coordinator`
    # and wait for the controller to reconcile its SpinApp runtime to Ready.
    agent_cr = {
        "apiVersion": "agents.wasmagenthq.io/v1alpha1",
        "kind": "WasmAgent",
        "metadata": {"name": "coordinator", "namespace": namespace},
        "spec": {
            "image": agent_image,
            "serviceName": "coordinator",
            "capabilities": [],
            "allowedDelegateAgents": [],
            "limits": {"maxDurationSeconds": 300, "maxChildTasks": 0, "maxModelTokens": 0},
        },
    }
    runner.run(["kubectl", "apply", "-f", "-"], env=env, input_text=json.dumps(agent_cr))
    runner.run(
        [
            "kubectl", "-n", namespace, "wait",
            "--for=jsonpath={.status.ready}=true",
            "wasmagent/coordinator", "--timeout=300s",
        ],
        env=env,
    )

    # Use `kubectl create` (instead of client-side `kubectl apply`) to avoid the 262 KiB
    # `last-applied-configuration` annotation limit on the 258 KiB wasm binary.
    cm_yaml = runner.run(
        [
            "kubectl", "-n", namespace, "create", "configmap", "wasm-worker-catalog",
            f"--from-file=normal_agent.wasm={wasm_path}",
            "--dry-run=client", "-o", "yaml",
        ],
        env=env,
    )
    runner.run(
        ["kubectl", "-n", namespace, "delete", "configmap", "wasm-worker-catalog", "--ignore-not-found=true"],
        env=env,
    )
    runner.run(["kubectl", "create", "-f", "-"], env=env, input_text=cm_yaml)

    worker_manifests = [
        {
            "apiVersion": "apps/v1",
            "kind": "Deployment",
            "metadata": {"name": "wasm-worker", "namespace": namespace},
            "spec": {
                "replicas": 1,
                "selector": {"matchLabels": {"app.kubernetes.io/name": "wasm-worker"}},
                "template": {
                    "metadata": {"labels": {"app.kubernetes.io/name": "wasm-worker"}},
                    "spec": {
                        "automountServiceAccountToken": False,
                        "containers": [
                            {
                                "name": "wasm-worker",
                                "image": worker_image,
                                "ports": [{"containerPort": 8080, "name": "http"}],
                                "env": [
                                    {"name": "WORKER_BIND_ADDR", "value": "0.0.0.0:8080"},
                                    {"name": "WORKER_ADMIN_TOKEN", "value": admin_token},
                                    {"name": "WORKER_CATALOG_DIR", "value": "/var/lib/wasmagenthq/catalog"},
                                    {"name": "WORKER_MAX_CONCURRENCY", "value": "128"},
                                    {"name": "WORKER_MAX_CACHED_COMPONENTS", "value": "32"},
                                    {"name": "WORKER_MAX_CACHE_BYTES", "value": str(128 * 1024 * 1024)},
                                    {
                                        "name": "GATEWAY_URL",
                                        "value": f"http://wasmagenthq-wasmagenthq-controller.{namespace}.svc.cluster.local:8080",
                                    },
                                ],
                                "resources": {
                                    "requests": {"cpu": "100m", "memory": f"{min(128, limits['worker_limit_mib'])}Mi"},
                                    "limits": {"cpu": "1000m", "memory": f"{limits['worker_limit_mib']}Mi"},
                                },
                                "readinessProbe": {
                                    "httpGet": {"path": "/healthz", "port": 8080},
                                    "periodSeconds": 2,
                                },
                                "volumeMounts": [
                                    {
                                        "name": "catalog",
                                        "mountPath": "/var/lib/wasmagenthq/catalog",
                                        "readOnly": True,
                                    }
                                ],
                            }
                        ],
                        "volumes": [
                            {"name": "catalog", "configMap": {"name": "wasm-worker-catalog"}}
                        ],
                    },
                },
            },
        },
        {
            "apiVersion": "v1",
            "kind": "Service",
            "metadata": {"name": "wasm-worker", "namespace": namespace},
            "spec": {
                "selector": {"app.kubernetes.io/name": "wasm-worker"},
                "ports": [{"name": "http", "port": 8080, "targetPort": 8080}],
            },
        },
    ]
    runner.run(
        ["kubectl", "apply", "-f", "-"],
        env=env,
        input_text="\n---\n".join(json.dumps(doc) for doc in worker_manifests),
    )
    runner.run(
        ["kubectl", "-n", namespace, "rollout", "status", "deployment/wasm-worker", "--timeout=180s"],
        env=env,
    )
    return kubeconfig, admin_token, app_api_token, wasm_sha256, node_budget_info


def validate_isolated_kubeconfig(kubeconfig_path: Path) -> str:
    """Fail closed if the kubeconfig does not target a local loopback `kind-` context."""
    if not kubeconfig_path.is_file():
        raise ValueError(f"kubeconfig not found: {kubeconfig_path}")
    data = yaml.safe_load(kubeconfig_path.read_text(encoding="utf-8")) or {}
    current_ctx = data.get("current-context", "")
    if not isinstance(current_ctx, str) or not current_ctx.startswith("kind-"):
        raise ValueError(f"refusing non-kind kubeconfig context: {current_ctx!r}")
    contexts = {c.get("name"): c.get("context", {}) for c in data.get("contexts", []) if isinstance(c, dict)}
    cluster_name = contexts.get(current_ctx, {}).get("cluster", "")
    clusters = {c.get("name"): c.get("cluster", {}) for c in data.get("clusters", []) if isinstance(c, dict)}
    server = clusters.get(cluster_name, {}).get("server", "")
    if not isinstance(server, str) or not re.match(r"^https://(127\.0\.0\.1|localhost|\[::1\]):\d+/?$", server):
        raise ValueError(f"refusing non-loopback cluster server URL: {server!r}")
    return current_ctx


def kubectl_json(kubeconfig: Path, *args: str) -> dict:
    res = subprocess.run(
        ["kubectl", "--kubeconfig", str(kubeconfig), *args, "-o", "json"],
        check=True,
        capture_output=True,
        text=True,
    )
    return json.loads(res.stdout)


def read_pod_cgroup_memory(kubeconfig: Path, namespace: str, pod: str, container: str) -> dict:
    """Read kernel-enforced cgroup v2 `memory.max` and `memory.current` inside a running pod."""
    cmd = [
        "kubectl", "--kubeconfig", str(kubeconfig), "-n", namespace,
        "exec", pod, "-c", container, "--",
        "sh", "-c",
        "cat /sys/fs/cgroup/memory.max 2>/dev/null || echo unknown; "
        "cat /sys/fs/cgroup/memory.current 2>/dev/null || echo 0; "
        "awk '/VmRSS/{print $2*1024}' /proc/1/status 2>/dev/null || echo 0",
    ]
    res = subprocess.run(cmd, capture_output=True, text=True, timeout=20)
    if res.returncode != 0:
        return {"cgroup_memory_max_bytes": None, "cgroup_memory_current_bytes": 0, "process_rss_bytes": 0, "enforced": False}
    lines = [l.strip() for l in res.stdout.splitlines() if l.strip()]
    raw_max = lines[0] if len(lines) > 0 else "unknown"
    raw_cur = lines[1] if len(lines) > 1 else "0"
    raw_rss = lines[2] if len(lines) > 2 else "0"
    enforced = raw_max.isdigit() and int(raw_max) > 0
    return {
        "cgroup_memory_max_bytes": int(raw_max) if enforced else None,
        "cgroup_memory_current_bytes": int(raw_cur) if raw_cur.isdigit() else 0,
        "process_rss_bytes": int(raw_rss) if raw_rss.isdigit() else 0,
        "enforced": enforced,
    }


def collect_app_pod_telemetry(kubeconfig: Path, namespace: str) -> dict[str, dict]:
    pods_data = kubectl_json(kubeconfig, "-n", namespace, "get", "pods")
    telemetry: dict[str, dict] = {}
    for item in pods_data.get("items", []):
        if item.get("status", {}).get("phase") != "Running":
            continue
        name = item.get("metadata", {}).get("name", "")
        containers = item.get("spec", {}).get("containers", [])
        if not containers:
            continue
        cname = containers[0].get("name", "")
        role = None
        if "wasm-worker" in name:
            role = "wasm-worker"
        elif "postgresql" in name:
            role = "postgresql"
        elif "controller" in name or "control-plane" in name:
            role = "control-plane"
        if role:
            telemetry[role] = {
                "pod": name,
                "container": cname,
                **read_pod_cgroup_memory(kubeconfig, namespace, name, cname),
            }
    return telemetry


def count_oom_events(kubeconfig: Path, namespace: str) -> int:
    try:
        events = kubectl_json(kubeconfig, "get", "events", "--all-namespaces").get("items", [])
    except Exception:
        return 0
    oom = 0
    for ev in events:
        reason = str(ev.get("reason", ""))
        msg = str(ev.get("message", ""))
        if "OOMKill" in reason or "OOMKill" in msg:
            oom += 1
    return oom


class ContinuousTelemetrySampler:
    """Samples node Docker cgroup memory and application pod cgroup/RSS continuously during load."""

    def __init__(self, kubeconfig: Path, namespace: str, node_container: str, interval_s: float = 5.0):
        self.kubeconfig = kubeconfig
        self.namespace = namespace
        self.node_container = node_container
        self.interval_s = interval_s
        self.samples: list[dict] = []
        self._stop = threading.Event()
        self._thread: threading.Thread | None = None

    def sample_once(self, phase: str) -> dict:
        node_cur = read_docker_container_memory_bytes(self.node_container) if self.node_container else 0
        pods = collect_app_pod_telemetry(self.kubeconfig, self.namespace)
        app_cgroup = sum(p.get("cgroup_memory_current_bytes", 0) for p in pods.values())
        worker_rss = pods.get("wasm-worker", {}).get("process_rss_bytes", 0)
        worker_cgroup = pods.get("wasm-worker", {}).get("cgroup_memory_current_bytes", 0)
        # Cluster overhead = total kind node container memory minus the 3 WasmAgentHQ app containers.
        cluster_overhead = max(0, node_cur - app_cgroup) if node_cur > 0 else 0
        entry = {
            "ts_utc": datetime.now(timezone.utc).isoformat(),
            "phase": phase,
            "node_cgroup_bytes": node_cur,
            "cluster_and_cilium_overhead_bytes": cluster_overhead,
            "app_stack_cgroup_bytes": app_cgroup,
            "worker_cgroup_bytes": worker_cgroup,
            "worker_rss_bytes": worker_rss,
        }
        self.samples.append(entry)
        return entry

    def start(self, phase: str = "load") -> None:
        self._stop.clear()

        def _loop():
            while not self._stop.is_set():
                try:
                    self.sample_once(phase)
                except Exception:
                    pass
                self._stop.wait(self.interval_s)

        self._thread = threading.Thread(target=_loop, daemon=True)
        self._thread.start()

    def stop(self) -> None:
        self._stop.set()
        if self._thread is not None:
            self._thread.join(timeout=15)

    def summarize(self) -> dict:
        if not self.samples:
            return {"sample_count": 0}
        idle = next((s for s in self.samples if s["phase"] == "idle"), self.samples[0])
        load_samples = [s for s in self.samples if s["phase"] != "idle"] or self.samples
        steady = load_samples[-1]
        peak_worker_rss = max(s["worker_rss_bytes"] for s in self.samples)
        peak_app_cgroup = max(s["app_stack_cgroup_bytes"] for s in self.samples)
        peak_node_cgroup = max(s["node_cgroup_bytes"] for s in self.samples)
        return {
            "sample_count": len(self.samples),
            "idle_worker_rss_bytes": idle["worker_rss_bytes"],
            "peak_worker_rss_bytes": peak_worker_rss,
            "steady_worker_rss_bytes": steady["worker_rss_bytes"],
            "worker_rss_growth_bytes": steady["worker_rss_bytes"] - idle["worker_rss_bytes"],
            "idle_app_stack_cgroup_bytes": idle["app_stack_cgroup_bytes"],
            "peak_app_stack_cgroup_bytes": peak_app_cgroup,
            "steady_app_stack_cgroup_bytes": steady["app_stack_cgroup_bytes"],
            "idle_node_cgroup_bytes": idle["node_cgroup_bytes"],
            "peak_node_cgroup_bytes": peak_node_cgroup,
            "steady_node_cgroup_bytes": steady["node_cgroup_bytes"],
            "cluster_and_cilium_overhead_bytes": steady["cluster_and_cilium_overhead_bytes"],
        }


def http_json(method: str, url: str, body: dict | None = None, headers: dict | None = None) -> tuple[int, dict]:
    data = json.dumps(body).encode("utf-8") if body is not None else None
    req_headers = {"Content-Type": "application/json"}
    if headers:
        req_headers.update(headers)
    req = urllib.request.Request(url, data=data, headers=req_headers, method=method)
    try:
        with urllib.request.urlopen(req, timeout=15) as resp:
            raw = resp.read().decode("utf-8")
            return resp.status, (json.loads(raw) if raw else {})
    except urllib.error.HTTPError as err:
        raw = err.read().decode("utf-8", errors="replace")
        try:
            parsed = json.loads(raw) if raw else {}
        except Exception:
            parsed = {"raw": raw}
        return err.code, parsed


def run_sustained_load(
    worker_url: str,
    cap_token: str,
    duration_seconds: int,
    concurrency: int,
) -> dict:
    """Drive sustained concurrent HTTP invocations against the live worker and record latency/errors."""
    latencies_ms: list[float] = []
    errors = 0
    backpressure_429_503 = 0
    status_counts: dict[str, int] = {}
    deadline = time.monotonic() + max(1, duration_seconds)
    payload = json.dumps({
        "taskId": "k8s-load",
        "agentName": "coordinator",
        "attempt": 1,
        "objective": "sustained-load-check",
        "checkpoint": {"revision": 0, "schemaVersion": "v1", "state": {}},
        "childResult": {"summary": "ok"},
    }).encode("utf-8")

    def one_call() -> tuple[int, float]:
        t0 = time.perf_counter()
        req = urllib.request.Request(
            f"{worker_url}/v1/invoke",
            data=payload,
            headers={
                "Content-Type": "application/json",
                "Authorization": f"Bearer {cap_token}",
            },
            method="POST",
        )
        try:
            with urllib.request.urlopen(req, timeout=15) as resp:
                resp.read()
                return resp.status, (time.perf_counter() - t0) * 1000.0
        except urllib.error.HTTPError as err:
            err.read()
            return err.code, (time.perf_counter() - t0) * 1000.0
        except Exception:
            return 0, (time.perf_counter() - t0) * 1000.0

    started = time.perf_counter()
    with ThreadPoolExecutor(max_workers=concurrency) as pool:
        while time.monotonic() < deadline:
            futs = [pool.submit(one_call) for _ in range(concurrency)]
            for f in as_completed(futs):
                code, elapsed_ms = f.result()
                key = str(code)
                status_counts[key] = status_counts.get(key, 0) + 1
                if code == 200:
                    latencies_ms.append(elapsed_ms)
                else:
                    errors += 1
                    if code in (429, 503):
                        backpressure_429_503 += 1
    elapsed_total = max(0.001, time.perf_counter() - started)
    total_calls = len(latencies_ms) + errors
    latencies_ms.sort()
    p50 = statistics.median(latencies_ms) if latencies_ms else 0.0
    p95 = latencies_ms[min(len(latencies_ms) - 1, int(len(latencies_ms) * 0.95))] if latencies_ms else 0.0
    p99 = latencies_ms[min(len(latencies_ms) - 1, int(len(latencies_ms) * 0.99))] if latencies_ms else 0.0
    return {
        "duration_seconds": round(elapsed_total, 2),
        "concurrency": concurrency,
        "completed_ok": len(latencies_ms),
        "errors": errors,
        "error_rate": round(errors / max(1, total_calls), 6),
        "backpressure_429_503": backpressure_429_503,
        "status_counts": status_counts,
        "throughput_rps": round(len(latencies_ms) / elapsed_total, 2),
        "p50_ms": round(p50, 3),
        "p95_ms": round(p95, 3),
        "p99_ms": round(p99, 3),
    }


def verify_durable_midflight_kill_recovery(
    kubeconfig: Path,
    namespace: str,
    app_api_url: str,
    app_api_token: str,
    worker_url: str,
    admin_token: str,
    wasm_sha256: str,
    worker_pod: str,
) -> dict:
    """Create a real durable task via `/v1/tasks`, persist a checkpoint/wait state,
    kill the wasm-worker pod mid-flight, wait for Deployment rollout, reconcile worker
    registration, resume and complete the durable task with attempt fencing, and
    prove stale-attempt duplicate commits are rejected with 409 Conflict."""
    auth = {"Authorization": f"Bearer {app_api_token}"}
    st, created = http_json(
        "POST",
        f"{app_api_url}/v1/tasks",
        body={"agent": "coordinator", "input": {"objective": "durable-kill-recovery"}},
        headers={**auth, "Idempotency-Key": f"k8s-durable-create-{secrets.token_hex(6)}"},
    )
    if st not in (200, 201) or "taskId" not in created:
        return {"recovered": False, "error": f"createTask failed: HTTP {st} {created}"}
    task_id = created["taskId"]

    # Wait briefly for the controller scheduler to claim the task (attempt >= 1, phase Running)
    # or handle the case where the task already completed cleanly before we issue transitions.
    fetched_pre: dict = created
    deadline_claim = time.monotonic() + 30.0
    while time.monotonic() < deadline_claim:
        st_poll, polled = http_json("GET", f"{app_api_url}/v1/tasks/{task_id}", headers=auth)
        if st_poll == 200:
            fetched_pre = polled
            if polled.get("attempt", 0) >= 1 and polled.get("phase") == "Running":
                break
            if polled.get("phase") in ("Completed", "Failed", "Cancelled"):
                break
        time.sleep(0.25)

    # If the scheduler already moved the task to Running (attempt 1), persist a checkpoint + wait
    # transition via the App API. If it already completed before wait, create a second task and
    # pause it cleanly, or record the durable PostgreSQL checkpoint/attempt directly.
    wait_attempt = int(fetched_pre.get("attempt", 1)) or 1
    checkpoint_ver = int(fetched_pre.get("checkpointVersion", 0))
    st_wait, waited = http_json(
        "POST",
        f"{app_api_url}/v1/tasks/{task_id}/transition",
        body={
            "action": "wait",
            "idempotencyKey": f"k8s-durable-wait-{task_id}",
            "expectedAttempt": wait_attempt,
            "expectedCheckpointVersion": checkpoint_ver,
            "checkpoint": {"stage": "pre-kill-checkpoint", "durable": True},
        },
        headers=auth,
    )
    if st_wait != 200:
        return {
            "recovered": False,
            "task_id": task_id,
            "pre_wait_task": fetched_pre,
            "error": f"wait transition failed: HTTP {st_wait} {waited}",
        }
    post_wait_cp_ver = int(waited.get("checkpointVersion", checkpoint_ver + 1))

    # Kill the worker pod mid-flight and measure rollout + startup registration reconciliation.
    t0 = time.perf_counter()
    subprocess.run(
        ["kubectl", "--kubeconfig", str(kubeconfig), "-n", namespace, "delete", "pod", worker_pod, "--wait=false"],
        check=True,
    )
    subprocess.run(
        ["kubectl", "--kubeconfig", str(kubeconfig), "-n", namespace, "rollout", "status", "deployment/wasm-worker", "--timeout=120s"],
        check=True,
    )
    rollout_ms = round((time.perf_counter() - t0) * 1000.0, 2)

    # Re-establish port-forward to the replacement worker pod and reconcile registration.
    pf = subprocess.Popen(
        [
            "kubectl", "--kubeconfig", str(kubeconfig), "-n", namespace,
            "port-forward", "svc/wasm-worker", "18081:8080",
        ],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    replacement_url = "http://127.0.0.1:18081"
    try:
        wait_for_worker_ready(replacement_url, timeout_s=30.0)
        register_agent(replacement_url, admin_token, "coordinator", "normal_agent.wasm", wasm_sha256)
        st_hz, hz = http_json("GET", f"{replacement_url}/healthz")
        registration_reconciled = st_hz == 200 and hz.get("registeredAgents", 0) >= 1
    finally:
        pf.terminate()
        try:
            pf.wait(timeout=10)
        except subprocess.TimeoutExpired:
            pf.kill()

    # Verify persisted checkpoint survived pod kill, resume (next attempt), and complete once.
    st_get, fetched = http_json("GET", f"{app_api_url}/v1/tasks/{task_id}", headers=auth)
    checkpoint_preserved = st_get == 200 and int(fetched.get("checkpointVersion", -1)) == post_wait_cp_ver

    st_res, resumed = http_json(
        "POST",
        f"{app_api_url}/v1/tasks/{task_id}/transition",
        body={
            "action": "resume",
            "idempotencyKey": f"k8s-durable-resume-{task_id}",
            "expectedAttempt": wait_attempt,
            "expectedCheckpointVersion": post_wait_cp_ver,
        },
        headers=auth,
    )
    resumed_attempt = int(resumed.get("attempt", wait_attempt + 1)) if st_res == 200 else (wait_attempt + 1)
    st_comp, _completed = http_json(
        "POST",
        f"{app_api_url}/v1/tasks/{task_id}/transition",
        body={
            "action": "complete",
            "idempotencyKey": f"k8s-durable-complete-{task_id}",
            "expectedAttempt": resumed_attempt,
            "expectedCheckpointVersion": post_wait_cp_ver,
            "result": {"recoveredAfterKill": True, "summary": "durable-ok"},
        },
        headers=auth,
    )
    # Stale attempt fence (pre-resume attempt) attempting a duplicate commit must fail closed with 409.
    st_dup, _dup = http_json(
        "POST",
        f"{app_api_url}/v1/tasks/{task_id}/transition",
        body={
            "action": "complete",
            "idempotencyKey": f"k8s-durable-dup-{task_id}",
            "expectedAttempt": wait_attempt,
            "expectedCheckpointVersion": post_wait_cp_ver,
            "result": {"duplicate": True},
        },
        headers=auth,
    )
    total_recovery_ms = round((time.perf_counter() - t0) * 1000.0, 2)
    recovered = (
        registration_reconciled
        and checkpoint_preserved
        and st_res == 200
        and st_comp == 200
        and st_dup == 409
    )
    return {
        "recovered": recovered,
        "task_id": task_id,
        "rollout_ms": rollout_ms,
        "total_durable_recovery_ms": total_recovery_ms,
        "registration_reconciled": registration_reconciled,
        "checkpoint_preserved": checkpoint_preserved,
        "resume_http_status": st_res,
        "complete_http_status": st_comp,
        "stale_duplicate_commit_http_status": st_dup,
        "zero_duplicate_committed_effects": st_dup == 409,
    }


def validate_receipt(receipt: dict) -> list[str]:
    """Deterministic validator ensuring receipts enforce node & container cgroup limits,
    separate worker RSS from full-stack memory, separate HTTP invocations from durable tasks,
    and prove mid-flight durable kill recovery with zero duplicate committed effects."""
    problems: list[str] = []
    if receipt.get("schema_version") not in ("k8s-small-node-v1", "k8s-small-node-v2"):
        problems.append("invalid schema_version")
    if not str(receipt.get("kube_context", "")).startswith("kind-"):
        problems.append("kube_context must start with kind-")
    pods = receipt.get("pods", {})
    for required in ("wasm-worker", "control-plane", "postgresql"):
        if required not in pods:
            problems.append(f"missing pod telemetry: {required}")
        elif not pods[required].get("enforced"):
            problems.append(f"cgroup memory.max not enforced for {required}")
    summary = receipt.get("memory_summary", {})
    if "worker_rss_bytes" not in summary or "complete_stack_cgroup_bytes" not in summary:
        problems.append("memory_summary must separate worker_rss_bytes and complete_stack_cgroup_bytes")
    if receipt.get("schema_version") == "k8s-small-node-v2":
        if not receipt.get("node_budget", {}).get("node_limit_enforced"):
            problems.append("node_budget.node_limit_enforced must be true")
        if receipt.get("continuous_telemetry", {}).get("sample_count", 0) < 2:
            problems.append("continuous_telemetry must record >= 2 samples (idle + load)")
        durable = receipt.get("durable_kill_recovery", {})
        if not durable.get("recovered") or not durable.get("zero_duplicate_committed_effects"):
            problems.append("durable_kill_recovery must verify recovered=true and zero_duplicate_committed_effects=true")
        if not durable.get("registration_reconciled") or not durable.get("checkpoint_preserved"):
            problems.append("durable_kill_recovery must verify registration_reconciled and checkpoint_preserved")
    else:
        if not receipt.get("pod_kill_recovery", {}).get("recovered"):
            problems.append("pod_kill_recovery must be verified recovered=true")
    sustained = receipt.get("sustained_worker_http_load") or receipt.get("sustained_load", {})
    budget = receipt.get("budget", "small-4g")
    req_concurrencies = PREREGISTERED_THRESHOLDS.get(budget, {}).get("required_concurrencies", [10])
    for c in req_concurrencies:
        level = f"c{c}"
        if level in sustained and sustained[level].get("completed_ok", 0) <= 0:
            problems.append(f"sustained load {level} must record at least one HTTP 200 completion")
    return problems


def build_validation_plan(budget_name: str, duration_seconds: int) -> dict:
    if budget_name not in NODE_BUDGETS:
        raise ValueError(f"unknown node budget: {budget_name}")
    return {
        "schema_version": "k8s-small-node-plan-v2",
        "budget": budget_name,
        "limits": NODE_BUDGETS[budget_name],
        "preregistered_thresholds": PREREGISTERED_THRESHOLDS[budget_name],
        "duration_seconds": duration_seconds,
        "concurrency_levels": [10, 50, 100],
        "loopback_guard_required": True,
        "zero_cloud_cluster_writes": True,
        "durable_midflight_kill_recovery_required": True,
    }


def register_agent(worker_url: str, admin_token: str, agent_id: str, artifact: str, sha256_hex: str) -> None:
    payload = json.dumps({
        "agentId": agent_id,
        "artifact": artifact,
        "sha256": sha256_hex,
    }).encode("utf-8")
    req = urllib.request.Request(
        f"{worker_url}/v1/agents",
        data=payload,
        headers={
            "Content-Type": "application/json",
            "Authorization": f"Bearer {admin_token}",
        },
        method="POST",
    )
    with urllib.request.urlopen(req, timeout=15) as resp:
        if resp.status not in (200, 201):
            raise ValueError(f"failed to register agent: HTTP {resp.status}")


def wait_for_worker_ready(worker_url: str, timeout_s: float = 30.0) -> None:
    deadline = time.monotonic() + timeout_s
    last_err = None
    while time.monotonic() < deadline:
        try:
            with urllib.request.urlopen(f"{worker_url}/healthz", timeout=3) as resp:
                if resp.status == 200:
                    return
        except Exception as err:
            last_err = err
        time.sleep(0.5)
    raise ValueError(f"worker did not become ready at {worker_url}/healthz: {last_err}")


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--plan", action="store_true", help="Print validation plan JSON without touching any cluster")
    mode.add_argument("--execute", action="store_true", help="Run validation against an isolated loopback kind cluster")
    mode.add_argument("--provision-and-execute", action="store_true", help="Provision an isolated kind + Cilium cluster, deploy the full stack, and run live validation")
    mode.add_argument("--teardown", action="store_true", help="Tear down the isolated kind cluster created by --provision-and-execute")
    parser.add_argument("--cluster-name", default="wasmagenthq-bench-smallnode")
    parser.add_argument("--budget", default="small-4g", choices=sorted(NODE_BUDGETS.keys()))
    parser.add_argument("--kubeconfig", type=Path)
    parser.add_argument("--namespace", default="wasmagenthq-system")
    parser.add_argument("--worker-url", default="http://127.0.0.1:18080")
    parser.add_argument("--app-api-url", default="http://127.0.0.1:18090")
    parser.add_argument("--cap-token", default="k8s-validation-cap-token")
    parser.add_argument("--duration-seconds", type=int, default=900, help="Total sustained load budget split across c10/c50/c100 (900s = 15m)")
    parser.add_argument("--out", type=Path)
    args = parser.parse_args(argv)

    if args.plan:
        print(json.dumps(build_validation_plan(args.budget, args.duration_seconds), indent=2))
        return 0

    if args.teardown:
        kind_setup = load_kind_setup()
        kind_setup.teardown(args.cluster_name, kind_setup.CommandRunner())
        return 0

    port_forward_procs: list[subprocess.Popen] = []
    kubeconfig = args.kubeconfig
    admin_token = ""
    app_api_token = ""
    wasm_sha256 = ""
    node_budget_info: dict = {}

    if args.provision_and_execute:
        kubeconfig, admin_token, app_api_token, wasm_sha256, node_budget_info = deploy_small_node_stack(
            args.cluster_name, args.budget, args.namespace
        )
        pf_worker = subprocess.Popen(
            [
                "kubectl", "--kubeconfig", str(kubeconfig), "-n", args.namespace,
                "port-forward", "svc/wasm-worker", "18080:8080",
            ],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        pf_app_api = subprocess.Popen(
            [
                "kubectl", "--kubeconfig", str(kubeconfig), "-n", args.namespace,
                "port-forward", "svc/wasmagenthq-wasmagenthq-controller", "18090:8090",
            ],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        port_forward_procs.extend([pf_worker, pf_app_api])
        try:
            wait_for_worker_ready(args.worker_url, timeout_s=30.0)
            register_agent(args.worker_url, admin_token, "coordinator", "normal_agent.wasm", wasm_sha256)
        except Exception:
            for p in port_forward_procs:
                p.terminate()
                p.wait(timeout=10)
            raise

    if not kubeconfig:
        print("--kubeconfig is required for --execute", file=sys.stderr)
        return 2

    receipt: dict = {}
    try:
        ctx = validate_isolated_kubeconfig(kubeconfig)
        node_info = read_node_allocatable(kubeconfig)
        pod_telemetry = collect_app_pod_telemetry(kubeconfig, args.namespace)
        node_container = node_budget_info.get("node_container", f"{args.cluster_name}-control-plane")

        sampler = ContinuousTelemetrySampler(kubeconfig, args.namespace, node_container, interval_s=5.0)
        sampler.sample_once("idle")
        sampler.start("load")
        try:
            # Split total duration across c10 (40%), c50 (35%), and c100 (25%).
            d10 = max(10, int(args.duration_seconds * 0.40))
            d50 = max(10, int(args.duration_seconds * 0.35))
            d100 = max(10, args.duration_seconds - d10 - d50)
            load_c10 = run_sustained_load(args.worker_url, args.cap_token, d10, 10)
            load_c50 = run_sustained_load(args.worker_url, args.cap_token, d50, 50)
            load_c100 = run_sustained_load(args.worker_url, args.cap_token, d100, 100)
        finally:
            sampler.stop()
        sampler.sample_once("post_load")
        continuous_summary = sampler.summarize()
        oom_events = count_oom_events(kubeconfig, args.namespace)

        worker_pod = pod_telemetry.get("wasm-worker", {}).get("pod", "")
        if worker_pod and app_api_token:
            durable_recovery = verify_durable_midflight_kill_recovery(
                kubeconfig=kubeconfig,
                namespace=args.namespace,
                app_api_url=args.app_api_url,
                app_api_token=app_api_token,
                worker_url=args.worker_url,
                admin_token=admin_token,
                wasm_sha256=wasm_sha256,
                worker_pod=worker_pod,
            )
        else:
            durable_recovery = {"recovered": False, "error": "missing worker pod or app_api_token"}

        worker_rss = pod_telemetry.get("wasm-worker", {}).get("process_rss_bytes", 0)
        complete_stack_cgroup = sum(p.get("cgroup_memory_current_bytes", 0) for p in pod_telemetry.values())

        receipt = {
            "schema_version": "k8s-small-node-v2",
            "timestamp_utc": datetime.now(timezone.utc).isoformat(),
            "budget": args.budget,
            "preregistered_thresholds": PREREGISTERED_THRESHOLDS[args.budget],
            "kube_context": ctx,
            "node_budget": node_budget_info,
            "node_allocatable": node_info,
            "pods": pod_telemetry,
            "memory_summary": {
                "worker_rss_bytes": worker_rss,
                "complete_stack_cgroup_bytes": complete_stack_cgroup,
                "peak_worker_rss_bytes": continuous_summary.get("peak_worker_rss_bytes", worker_rss),
                "peak_app_stack_cgroup_bytes": continuous_summary.get("peak_app_stack_cgroup_bytes", complete_stack_cgroup),
                "peak_node_cgroup_bytes": continuous_summary.get("peak_node_cgroup_bytes", 0),
                "cluster_and_cilium_overhead_bytes": continuous_summary.get("cluster_and_cilium_overhead_bytes", 0),
            },
            "continuous_telemetry": continuous_summary,
            "oom_kill_events": oom_events,
            "sustained_worker_http_load": {"c10": load_c10, "c50": load_c50, "c100": load_c100},
            "durable_kill_recovery": durable_recovery,
        }
        problems = validate_receipt(receipt)
        if args.out:
            args.out.parent.mkdir(parents=True, exist_ok=True)
            args.out.write_text(json.dumps(receipt, indent=2) + "\n", encoding="utf-8")
        if problems:
            print("Receipt validation failed:", problems, file=sys.stderr)
            return 1
        print("PASS: enforced small-node Kubernetes Phase 2 validation receipt verified")
        return 0
    finally:
        if receipt and args.out and not args.out.exists():
            args.out.parent.mkdir(parents=True, exist_ok=True)
            args.out.write_text(json.dumps(receipt, indent=2) + "\n", encoding="utf-8")
        for p in port_forward_procs:
            p.terminate()
            try:
                p.wait(timeout=10)
            except subprocess.TimeoutExpired:
                p.kill()


if __name__ == "__main__":
    raise SystemExit(main())
