#!/usr/bin/env python3
"""Plan or collect isolated cluster benchmarks, or compare local build artifacts."""
from __future__ import annotations

import argparse
import csv
import hashlib
import io
import ipaddress
import json
import math
import os
from pathlib import Path
import platform
import secrets
import stat
import subprocess
import sys
import time
from urllib.parse import urlsplit

import yaml

ROOT = Path(__file__).resolve().parents[1]
FORBIDDEN = ("aks", "azure", "shared-platform", "azmk8s.io", "kubelogin",
             "login.microsoftonline.com")
METRICS = (
    "cold_start_ms", "idle_rss_bytes", "active_rss_bytes", "artifact_bytes",
    "max_density_agents", "sustained_throughput_rps", "restart_recovery_ms",
)
COMPONENTS = ("control_plane", "postgresql", "spinkube")
VARIANTS = ("wasm_spin", "rust_container")


def check_target(cluster_name: str, kubeconfig: str | None) -> dict | None:
    candidates = [cluster_name, kubeconfig or "", os.environ.get("KUBECONFIG", "")]
    for candidate in candidates:
        if any(word in candidate.lower() for word in FORBIDDEN):
            raise ValueError("AKS, Azure, and shared-platform targets are forbidden")
    if kubeconfig and os.pathsep in kubeconfig:
        raise ValueError("--kubeconfig must identify one file")
    documents = {}
    for candidate in (kubeconfig or "", os.environ.get("KUBECONFIG", "")):
        for entry in filter(None, candidate.split(os.pathsep)):
            path = Path(os.path.abspath(Path(entry).expanduser()))
            if path in documents:
                continue
            descriptor = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
            try:
                if not stat.S_ISREG(os.fstat(descriptor).st_mode):
                    raise ValueError(f"kubeconfig must be a regular file: {path}")
                file = os.fdopen(descriptor, encoding="utf-8")
            except BaseException:
                os.close(descriptor)
                raise
            with file:
                document = yaml.safe_load(file)
                if not isinstance(document, dict):
                    raise ValueError("kubeconfig must be a YAML object")
                documents[path] = document
                identifying = [document.get("current-context")]
                for section, nested, fields in (
                    ("contexts", "context", ("cluster", "user")),
                    ("clusters", "cluster", ("server", "proxy-url")),
                    ("users", "user", ("exec", "auth-provider")),
                ):
                    entries = document.get(section, [])
                    if not isinstance(entries, list):
                        raise ValueError(f"invalid kubeconfig {section}")
                    for item in entries:
                        if not isinstance(item, dict):
                            raise ValueError(f"invalid kubeconfig {section} entry")
                        identifying.append(item.get("name"))
                        details = item.get(nested, {})
                        if not isinstance(details, dict):
                            raise ValueError(f"invalid kubeconfig {nested}")
                        identifying.extend(details.get(field) for field in fields)
                        if section == "users" and any(field in details for field in fields):
                            raise ValueError("kubeconfig exec and auth-provider entries are forbidden")
                if any(word in json.dumps(identifying, default=str).lower() for word in FORBIDDEN):
                    raise ValueError("AKS, Azure, and shared-platform kubeconfigs are forbidden")
                context = document.get("current-context")
                if not isinstance(context, str) or not context.startswith("kind-") or len(context) == 5:
                    raise ValueError("kubeconfig current-context must start with kind-")
                clusters = document.get("clusters")
                if not isinstance(clusters, list) or not clusters:
                    raise ValueError("kubeconfig must contain clusters")
                cluster_names = set()
                for entry in clusters:
                    if not isinstance(entry, dict) or not isinstance(entry.get("name"), str):
                        raise ValueError("invalid kubeconfig cluster")
                    name = entry["name"]
                    cluster = entry.get("cluster")
                    if not name or name in cluster_names or not isinstance(cluster, dict):
                        raise ValueError("invalid or duplicate kubeconfig cluster")
                    cluster_names.add(name)
                    server = cluster.get("server")
                    if not isinstance(server, str):
                        raise ValueError("kubeconfig cluster server must be a loopback HTTPS URL")
                    try:
                        url = urlsplit(server)
                        valid = (not any(ord(char) <= 32 or ord(char) == 127 for char in server)
                                 and url.scheme == "https" and url.hostname in ("127.0.0.1", "localhost", "::1")
                                 and url.port is not None and 1 <= url.port <= 65535
                                 and url.username is None and url.password is None
                                 and not url.path and not url.query and not url.fragment)
                    except ValueError:
                        valid = False
                    if not valid or "proxy-url" in cluster:
                        raise ValueError("kubeconfig cluster server must be a loopback HTTPS URL without a proxy")
                contexts = document.get("contexts")
                if not isinstance(contexts, list):
                    raise ValueError("kubeconfig must contain the current context")
                matches = [entry for entry in contexts if isinstance(entry, dict) and entry.get("name") == context]
                if len(matches) != 1 or not isinstance(matches[0].get("context"), dict):
                    raise ValueError("kubeconfig current context must reference a listed cluster")
                current_cluster = matches[0]["context"].get("cluster")
                if not isinstance(current_cluster, str) or current_cluster not in cluster_names:
                    raise ValueError("kubeconfig current context must reference a listed cluster")
    return documents.get(Path(os.path.abspath(Path(kubeconfig).expanduser()))) if kubeconfig else None


def plan() -> dict:
    return {
        "scope": "proposed_isolated_cluster_plan",
        "status": "available",
        "cluster": "isolated non-Azure kind with Cilium; never a shared cluster",
        "comparison": ["spinkube_wasm_agent", "rust_container_agent"],
        "protocol": "POST /v1/invoke; GET /healthz",
        "parameters": {
            "cold_start_samples_per_variant": 10,
            "cold_start_percentiles": [50, 95, 99],
            "density_cap": 10,
        },
        "metrics": list(METRICS),
        "fixed_system_overhead": ["control_plane", "postgresql", "spinkube"],
        "per_agent_marginal": "report separately by agent count and variant",
    }


def percentile(samples: list[float], percentage: float) -> float:
    if not samples or not math.isfinite(percentage) or not 0 <= percentage <= 100:
        raise ValueError("percentile requires samples and a percentage from 0 to 100")
    if any(not math.isfinite(value) for value in samples):
        raise ValueError("percentile samples must be finite")
    values = sorted(samples)
    position = (len(values) - 1) * percentage / 100
    lower = math.floor(position)
    upper = math.ceil(position)
    return values[lower] + (values[upper] - values[lower]) * (position - lower)


def host_metadata() -> dict:
    cpu_info = Path("/proc/cpuinfo").read_text(encoding="utf-8")
    cpu = next((line.split(":", 1)[1].strip() for line in cpu_info.splitlines()
                if line.lower().startswith("model name") and ":" in line), platform.processor())
    memory = Path("/proc/meminfo").read_text(encoding="utf-8")
    mem_kib = int(next(line.split()[1] for line in memory.splitlines()
                       if line.startswith("MemTotal:")))
    return {
        "cpu_model": cpu,
        "logical_cpus": os.cpu_count(),
        "ram_bytes": mem_kib * 1024,
        "kernel": platform.release(),
        "architecture": platform.machine(),
        "system": platform.system(),
    }


def run_checked(command: list[str], runner=subprocess.run, timeout=120) -> str:
    result = runner(command, cwd=ROOT, text=True, capture_output=True, check=True, timeout=timeout)
    return result.stdout.strip()


def artifact_compare(output: Path, runner=subprocess.run) -> dict:
    csv_path = output.with_suffix(".csv")
    if csv_path == output:
        raise ValueError("--out must not have a .csv extension")
    manifests = {
        "wasm": "crates/agent/Cargo.toml",
        "native": "benchmarks/rust-container-agent/Cargo.toml",
    }
    for kind, manifest in manifests.items():
        command = ["cargo", "build", "--locked", "--release", "--manifest-path", manifest]
        if kind == "wasm":
            command.extend(["--target", "wasm32-wasip1"])
        run_checked(command, runner, timeout=1800)
    target_dirs = {}
    for kind, manifest in manifests.items():
        metadata = json.loads(run_checked([
            "cargo", "metadata", "--locked", "--format-version", "1",
            "--no-deps", "--manifest-path", manifest,
        ], runner))
        target_dirs[kind] = Path(metadata["target_directory"])
    paths = {
        "wasm": target_dirs["wasm"] / "wasm32-wasip1/release/wasmagenthq_agent.wasm",
        "native": target_dirs["native"] / "release/wasmagenthq-container-agent",
    }
    artifacts = {}
    for kind, path in paths.items():
        contents = path.read_bytes()
        artifacts[kind] = {
            "path": str(path),
            "bytes": len(contents),
            "sha256": hashlib.sha256(contents).hexdigest(),
        }
    result = {
        "scope": "local_artifact_only",
        "warning": "Compiled files only; not container image sizes or Kubernetes measurements.",
        "host": host_metadata(),
        "rustc": run_checked(["rustc", "--version", "--verbose"], runner),
        "cargo": run_checked(["cargo", "--version"], runner),
        "source_revision": run_checked(["git", "rev-parse", "HEAD"], runner),
        "source_dirty": bool(run_checked(["git", "status", "--porcelain"], runner)),
        "artifacts": artifacts,
    }
    csv_buffer = io.StringIO(newline="")
    writer = csv.DictWriter(csv_buffer, fieldnames=["variant", "bytes", "sha256", "path", "scope"])
    writer.writeheader()
    for variant, artifact in artifacts.items():
        writer.writerow({"variant": variant, **artifact, "scope": result["scope"]})
    publish_results(output.parent, (
        (output.name, json.dumps(result, indent=2) + "\n"),
        (csv_path.name, csv_buffer.getvalue()),
    ))
    return result


def validate_cluster_results(result: dict) -> None:
    if not isinstance(result, dict):
        raise ValueError("benchmark results must be an object")
    fixed = result.get("fixed_system_overhead")
    marginal = result.get("per_agent_marginal")
    if not isinstance(fixed, dict) or set(fixed) != set(COMPONENTS) or not isinstance(marginal, dict) or set(marginal) != set(VARIANTS):
        raise ValueError("fixed system overhead must be separated from per-agent marginal results")
    for component in COMPONENTS:
        values = fixed[component]
        if not isinstance(values, dict) or set(values) != {"rss_bytes", "cpu_cores"}:
            raise ValueError(f"missing fixed overhead metric for {component}")
        for metric, value in values.items():
            require_metric(f"{component}.{metric}", value)
    for variant in VARIANTS:
        values = marginal[variant]
        if not isinstance(values, dict) or set(values) - set(METRICS):
            raise ValueError(f"unexpected marginal metric for {variant}")
        cold = values.get("cold_start_ms")
        if not isinstance(cold, dict) or set(cold) != {"p50", "p95", "p99"}:
            raise ValueError(f"missing cold-start percentile for {variant}")
        for name, value in cold.items():
            require_metric(f"{variant}.cold_start_ms.{name}", value)
        if not cold["p50"] <= cold["p95"] <= cold["p99"]:
            raise ValueError(f"cold-start percentiles out of order for {variant}")
        for metric in METRICS[1:]:
            require_metric(f"{variant}.{metric}", values.get(metric))


def require_metric(name: str, value: object) -> None:
    if value is None:
        raise ValueError(f"missing metric: {name}")
    if (isinstance(value, bool) or not isinstance(value, (int, float))
            or (isinstance(value, float) and not math.isfinite(value)) or value < 0):
        raise ValueError(f"missing or invalid metric: {name}")


def write_cluster_results(out_dir: Path, result: dict) -> None:
    validate_cluster_results(result)
    rows = []
    for component, values in result["fixed_system_overhead"].items():
        rows.extend(("fixed_system_overhead", component, metric, value)
                    for metric, value in values.items())
    for variant, values in result["per_agent_marginal"].items():
        for metric, value in values.items():
            if metric == "cold_start_ms":
                rows.extend(("per_agent_marginal", variant, f"{metric}.{name}", sample)
                            for name, sample in value.items())
            else:
                rows.append(("per_agent_marginal", variant, metric, value))
    csv_buffer = io.StringIO(newline="")
    writer = csv.writer(csv_buffer)
    writer.writerow(("category", "component_or_variant", "metric", "value"))
    writer.writerows(rows)
    publish_results(out_dir, (
        ("results.json", json.dumps(result, indent=2, allow_nan=False) + "\n"),
        ("results.csv", csv_buffer.getvalue()),
    ))


def publish_results(out_dir: Path, contents: tuple[tuple[str, str], ...]) -> None:
    out_dir.mkdir(parents=True, exist_ok=True)
    directory = os.open(out_dir, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    temporary = []
    inodes = []
    published = []
    try:
        for name, text in contents:
            temp_name = f".{name}.{secrets.token_hex(16)}.tmp"
            descriptor = os.open(temp_name, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW,
                                 0o600, dir_fd=directory)
            temporary.append(temp_name)
            with os.fdopen(descriptor, "w", encoding="utf-8", newline="") as file:
                file.write(text)
                file.flush()
                os.fsync(file.fileno())
                inodes.append(os.fstat(file.fileno()).st_ino)
        for (name, _), temp_name, inode in zip(contents, temporary, inodes):
            os.link(temp_name, name, src_dir_fd=directory, dst_dir_fd=directory,
                    follow_symlinks=False)
            published.append((name, inode))
        os.fsync(directory)
    except Exception:
        for name, inode in published:
            try:
                if os.stat(name, dir_fd=directory, follow_symlinks=False).st_ino == inode:
                    os.unlink(name, dir_fd=directory)
            except FileNotFoundError:
                pass
            except OSError as error:
                print(f"benchmark rollback failed for {name}: {error}", file=sys.stderr)
        raise
    finally:
        try:
            for name in temporary:
                try:
                    os.unlink(name, dir_fd=directory)
                except OSError as error:
                    print(f"benchmark temporary cleanup failed for {name}: {error}", file=sys.stderr)
        finally:
            try:
                os.close(directory)
            except OSError as error:
                print(f"benchmark directory close failed: {error}", file=sys.stderr)


class ClusterCollector:
    namespace = "wasmagenthq-benchmark"
    system = "wasmagenthq-system"
    variants = {
        "wasm_spin": ("deployment", "benchmark-wasm", "core.spinkube.dev/app-name=benchmark-wasm", 80),
        "rust_container": ("deployment", "benchmark-native", "benchmark.wasmagenthq.io/variant=rust-container", 8080),
    }

    def __init__(self, kubeconfig, runner, clock, sleep):
        self.kubeconfig = kubeconfig
        self.runner = runner
        self.clock = clock
        self.sleep = sleep
        self.node = ""

    def run(self, *command):
        return run_checked(list(command), self.runner)

    def kube(self, *command):
        return self.run("kubectl", "--kubeconfig", self.kubeconfig, "--request-timeout=30s", *command)

    def get(self, namespace, resource, *args):
        return json.loads(self.kube("-n", namespace, "get", resource, *args, "-o", "json"))

    def pods(self, namespace, selector):
        return self.get(namespace, "pods", "-l", selector)["items"]

    @staticmethod
    def ready(pod):
        return (not pod["metadata"].get("deletionTimestamp")
                and pod.get("status", {}).get("phase") == "Running"
                and any(c.get("type") == "Ready" and c.get("status") == "True"
                        for c in pod.get("status", {}).get("conditions", [])))

    def wait_pods(self, namespace, selector, count, exclude_uid=None, timeout=180):
        deadline = self.clock() + timeout
        while self.clock() < deadline:
            pods = self.pods(namespace, selector)
            ready = [pod for pod in pods if self.ready(pod)
                     and pod["metadata"]["uid"] != exclude_uid]
            if len(ready) == count and len(pods) == count:
                return ready
            self.sleep(1)
        raise ValueError(f"timed out waiting for {count} ready pods: {namespace}/{selector}")

    def scale(self, variant, replicas):
        resource, name, _, _ = self.variants[variant]
        self.kube("-n", self.namespace, "patch", resource, name, "--type=merge",
                  "-p", json.dumps({"spec": {"replicas": replicas}}))

    def http(self, pod, port, path, body=None):
        ip = str(ipaddress.ip_address(pod["status"]["podIP"]))
        if ":" in ip:
            ip = f"[{ip}]"
        command = ["docker", "exec", self.node, "curl", "--noproxy", "*", "--fail",
                   "--silent", "--show-error", "--max-time", "10",
                   "--output", "/dev/null", "--write-out", "%{http_code}"]
        if body is not None:
            command += ["--header", "Content-Type: application/json", "--data", body]
        if self.run(*command, f"http://{ip}:{port}{path}") != "200":
            raise ValueError(f"unexpected HTTP status from {path}")

    def wait_http(self, variant, exclude_uid=None):
        _, _, selector, port = self.variants[variant]
        deadline = self.clock() + 180
        last_error = None
        while self.clock() < deadline:
            pods = self.pods(self.namespace, selector)
            for pod in pods:
                if (not pod["metadata"].get("deletionTimestamp")
                        and pod.get("status", {}).get("phase") == "Running"
                        and pod["status"].get("podIP") and pod["metadata"]["uid"] != exclude_uid):
                    try:
                        self.http(pod, port, "/healthz")
                        return pod
                    except (subprocess.CalledProcessError, ValueError) as error:
                        last_error = error
            self.sleep(1)
        raise ValueError(f"timed out waiting for HTTP readiness: {variant}: {last_error}")

    def cgroup(self, pod):
        statuses = pod["status"]["containerStatuses"]
        if len(statuses) != 1 or not statuses[0].get("ready"):
            raise ValueError("expected exactly one ready container")
        runtime, container = statuses[0]["containerID"].split("://", 1)
        if runtime != "containerd" or not container or any(c not in "0123456789abcdef" for c in container):
            raise ValueError("unexpected container ID")
        info = json.loads(self.run("docker", "exec", self.node, "crictl", "inspect", container))
        pid = info["info"]["pid"]
        if not isinstance(pid, int) or isinstance(pid, bool) or pid <= 0:
            raise ValueError("container PID unavailable")
        groups = self.run("docker", "exec", self.node, "cat", f"/proc/{pid}/cgroup").splitlines()
        paths = [line[3:] for line in groups if line.startswith("0::")]
        if len(paths) != 1 or not paths[0].startswith("/") or ".." in paths[0].split("/"):
            raise ValueError("container cgroup v2 path unavailable")
        return "/sys/fs/cgroup" + paths[0]

    def memory(self, cgroup):
        value = int(self.run("docker", "exec", self.node, "cat", cgroup + "/memory.current"))
        if value <= 0:
            raise ValueError("container memory measurement must be positive")
        return value

    def cpu(self, cgroup):
        lines = self.run("docker", "exec", self.node, "cat", cgroup + "/cpu.stat").splitlines()
        values = [int(line.split()[1]) for line in lines if line.startswith("usage_usec ")]
        if len(values) != 1:
            raise ValueError("container CPU measurement unavailable")
        return values[0]

    def overhead(self, namespace, selector):
        pod = self.wait_pods(namespace, selector, 1)[0]
        group = self.cgroup(pod)
        memory = self.memory(group)
        first = self.cpu(group)
        start = self.clock()
        self.sleep(1)
        second = self.cpu(group)
        elapsed = self.clock() - start
        if second < first or elapsed <= 0:
            raise ValueError("invalid CPU measurement interval")
        return {"rss_bytes": memory, "cpu_cores": (second - first) / (elapsed * 1_000_000)}

    def artifact_size(self, image):
        prefix = "localhost:5001/wasmagenthq/"
        if not image.startswith(prefix) or "@sha256:" not in image:
            raise ValueError("benchmark artifact must be pinned in the isolated registry")
        repository, digest = image[len(prefix):].split("@", 1)
        if (not repository or any(c not in "abcdefghijklmnopqrstuvwxyz0123456789-/" for c in repository)
                or len(digest) != 71 or any(c not in "0123456789abcdef" for c in digest[7:])):
            raise ValueError("invalid registry artifact reference")
        accept = ("Accept: application/vnd.oci.image.manifest.v1+json, "
                  "application/vnd.docker.distribution.manifest.v2+json, "
                  "application/vnd.oci.image.index.v1+json, "
                  "application/vnd.docker.distribution.manifest.list.v2+json")

        def fetch(manifest_digest):
            if (not isinstance(manifest_digest, str) or not manifest_digest.startswith("sha256:")
                    or len(manifest_digest) != 71
                    or any(c not in "0123456789abcdef" for c in manifest_digest[7:])):
                raise ValueError("invalid registry manifest digest")
            command = ["curl", "--fail", "--silent", "--show-error", "--noproxy", "*",
                       "--max-time", "30", "--header", accept,
                       f"http://127.0.0.1:5001/v2/wasmagenthq/{repository}/manifests/{manifest_digest}"]
            raw = self.runner(command, cwd=ROOT, capture_output=True, check=True, timeout=35).stdout
            if hashlib.sha256(raw).hexdigest() != manifest_digest[7:]:
                raise ValueError("registry artifact manifest digest mismatch")
            document = json.loads(raw)
            if not isinstance(document, dict):
                raise ValueError("invalid registry manifest")
            return raw, document

        raw, manifest = fetch(digest)
        if "manifests" in manifest:
            entries = manifest["manifests"]
            if not isinstance(entries, list) or any(not isinstance(item, dict) for item in entries):
                raise ValueError("invalid registry image index")
            matches = [item for item in entries if isinstance(item.get("platform"), dict)
                       and item["platform"].get("os") == "linux"
                       and item["platform"].get("architecture") == "amd64"]
            if len(matches) != 1:
                raise ValueError("registry image index must contain one linux/amd64 manifest")
            raw, manifest = fetch(matches[0].get("digest"))
        config, layers = manifest.get("config"), manifest.get("layers")
        if not isinstance(config, dict) or not isinstance(layers, list) or any(
                not isinstance(item, dict) for item in layers):
            raise ValueError("invalid registry image manifest")
        sizes = [item.get("size") for item in [config, *layers]]
        if not sizes or any(not isinstance(size, int) or isinstance(size, bool) or size <= 0 for size in sizes):
            raise ValueError("invalid artifact descriptor size")
        return len(raw) + sum(sizes)

    def density(self, selector):
        deadline = self.clock() + 180
        unschedulable_since = None
        while self.clock() < deadline:
            pods = self.pods(self.namespace, selector)
            ready = [pod for pod in pods if self.ready(pod)]
            if len(pods) == len(ready) == 10:
                return 10
            blocked = [pod for pod in pods if any(
                condition.get("type") == "PodScheduled" and condition.get("status") == "False"
                and condition.get("reason") == "Unschedulable"
                for condition in pod.get("status", {}).get("conditions", []))]
            if ready and len(pods) == 10 and len(ready) + len(blocked) == 10:
                if unschedulable_since is None:
                    unschedulable_since = self.clock()
                elif self.clock() - unschedulable_since >= 30:
                    return len(ready)
            else:
                unschedulable_since = None
            self.sleep(1)
        raise ValueError("density probe did not converge to ready or unschedulable pods")

    def throughput_and_memory(self, pod, port, group, duration_seconds=10, request_budget=100000):
        body = json.dumps({"taskId": "benchmark", "agentName": "coordinator", "attempt": 1,
                           "objective": "benchmark", "checkpoint": {
                               "revision": 0, "schemaVersion": "v1", "state": {}}})
        ip = str(ipaddress.ip_address(pod["status"]["podIP"]))
        if ":" in ip:
            ip = f"[{ip}]"
        script = r'''
set -eu
url=$1 body=$2 memory=$3 duration=$4 budget=$5
dir=$(mktemp -d)
cleanup() {
    [ -n "${sampler:-}" ] && kill "$sampler" 2>/dev/null || true
    rm -f "$dir/urls" "$dir/memory" "$dir/status" "$dir/done"
    rmdir "$dir" 2>/dev/null || true
}
trap cleanup EXIT
i=0
while [ "$i" -lt 5 ]; do
    status=$(curl --noproxy '*' --fail --silent --show-error --max-time 10 \
        --output /dev/null --write-out '%{http_code}' \
        --header 'Content-Type: application/json' --data "$body" "$url")
    [ "$status" = 200 ]
    i=$((i + 1))
done
awk -v url="$url" -v budget="$budget" 'BEGIN {
    for (i = 0; i < budget; i++) {
        print "url = \"" url "\""
        print "output = \"/dev/null\""
    }
}' > "$dir/urls"
start=$(date +%s%N)
(
    while [ ! -f "$dir/done" ]; do
        read -r value < "$memory"
        printf '%s\n' "$value"
        sleep 0.1
    done
) > "$dir/memory" &
sampler=$!
status=0
timeout "$duration" stdbuf -oL curl --parallel --parallel-max 4 --noproxy '*' --fail --silent \
    --show-error --max-time 10 --header 'Content-Type: application/json' --data "$body" \
    --write-out '%{http_code}\n' --config "$dir/urls" > "$dir/status" || status=$?
finish=$(date +%s%N)
: > "$dir/done"
wait "$sampler" || true
sampler=""
[ "$status" -eq 124 ] || [ "$status" -eq 0 ]
awk -v elapsed="$((finish - start))" '
    FILENAME ~ /memory$/ { if ($1 > max) max=$1; next }
    { if ($1 != "200") bad=1; count++ }
    END { if (bad || count <= 0 || max <= 0 || elapsed <= 0) exit 1;
          printf "%.9f %.0f\n", count * 1000000000 / elapsed, max }
' "$dir/memory" "$dir/status"
'''
        output = self.run("docker", "exec", self.node, "sh", "-c", script, "benchmark",
                          f"http://{ip}:{port}/v1/invoke", body, group + "/memory.current",
                          str(duration_seconds), str(request_budget))
        parts = output.split()
        if len(parts) != 2:
            raise ValueError("invalid throughput or memory measurement")
        throughput, memory = float(parts[0]), int(parts[1])
        if not math.isfinite(throughput) or throughput <= 0 or memory <= 0:
            raise ValueError("invalid throughput or memory measurement")
        return throughput, memory

    def measure_variant(self, variant, samples):
        resource, name, selector, port = self.variants[variant]
        workload = self.get(self.namespace, resource, name)
        if workload["spec"].get("replicas") != 0:
            raise ValueError(f"benchmark workload must start at zero replicas: {variant}")
        image = (self.get(self.namespace, "spinapp", name)["spec"]["image"]
                 if variant == "wasm_spin" else
                 workload["spec"]["template"]["spec"]["containers"][0]["image"])
        artifact = self.artifact_size(image)
        try:
            cold = []
            for _ in range(samples):
                self.scale(variant, 0)
                self.wait_pods(self.namespace, selector, 0)
                start = self.clock()
                self.scale(variant, 1)
                pod = self.wait_http(variant)
                cold.append((self.clock() - start) * 1000)
            pod = self.wait_pods(self.namespace, selector, 1)[0]
            group = self.cgroup(pod)
            idle = self.memory(group)
            throughput, active = self.throughput_and_memory(pod, port, group)
            old_uid = pod["metadata"]["uid"]
            start = self.clock()
            self.kube("-n", self.namespace, "delete", "pod", pod["metadata"]["name"], "--wait=false")
            self.wait_http(variant, old_uid)
            restart = (self.clock() - start) * 1000
            self.scale(variant, 10)
            density = self.density(selector)
        finally:
            primary_error = sys.exc_info()[0] is not None
            try:
                self.scale(variant, 0)
                self.wait_pods(self.namespace, selector, 0)
            except Exception as error:
                if not primary_error:
                    raise
                print(f"benchmark cleanup failed: {error}", file=sys.stderr)
        return {"cold_start_ms": {f"p{p}": percentile(cold, p) for p in (50, 95, 99)},
                "idle_rss_bytes": idle, "active_rss_bytes": active, "artifact_bytes": artifact,
                "max_density_agents": density, "sustained_throughput_rps": throughput,
                "restart_recovery_ms": restart}

    def postgres_restart(self):
        selector = "app.kubernetes.io/component=postgresql"
        pod = self.wait_pods(self.system, selector, 1)[0]
        start = self.clock()
        self.kube("-n", self.system, "delete", "pod", pod["metadata"]["name"], "--wait=false")
        replacement = self.wait_pods(self.system, selector, 1, pod["metadata"]["uid"])
        self.kube("-n", self.system, "exec", replacement[0]["metadata"]["name"], "--",
                  "pg_isready", "-U", "wasmagenthq", "-d", "wasmagenthq")
        return (self.clock() - start) * 1000


def collect_cluster(kubeconfig: str, runner, samples=10, clock=time.monotonic, sleep=time.sleep,
                    document=None) -> dict:
    if document is None:
        document = check_target("", kubeconfig)
    if samples < 3:
        raise ValueError("at least 3 cold-start samples are required")
    collector = ClusterCollector(os.path.abspath(Path(kubeconfig).expanduser()), runner, clock, sleep)
    context = document["current-context"]
    cluster = context.removeprefix("kind-")
    nodes = json.loads(collector.kube("get", "nodes", "-o", "json"))["items"]
    if len(nodes) != 1 or nodes[0]["metadata"]["name"] != f"{cluster}-control-plane":
        raise ValueError("benchmark requires exactly one matching kind control-plane node")
    collector.node = nodes[0]["metadata"]["name"]
    label = collector.run("docker", "inspect", "-f", '{{ index .Config.Labels "io.x-k8s.kind.cluster" }}',
                          collector.node)
    if label != cluster:
        raise ValueError("kind node ownership label mismatch")
    namespace = collector.get(collector.namespace, "namespace", collector.namespace)
    if namespace["metadata"].get("labels", {}).get("benchmark.wasmagenthq.io/isolated") != "true":
        raise ValueError("benchmark namespace is not marked as isolated")
    spin_operator = collector.overhead("spin-operator", "control-plane=controller-manager")
    runtime_manager = collector.overhead("runtime-class-manager", "app.kubernetes.io/name=runtime-class-manager")
    fixed = {
        "control_plane": collector.overhead(collector.system, "app.kubernetes.io/component=control-plane"),
        "postgresql": collector.overhead(collector.system, "app.kubernetes.io/component=postgresql"),
        "spinkube": {metric: spin_operator[metric] + runtime_manager[metric]
                     for metric in ("rss_bytes", "cpu_cores")},
    }
    results = {variant: collector.measure_variant(variant, samples) for variant in VARIANTS}
    versions = {}
    for release, namespace in (("cilium", "kube-system"), ("spin-operator", "spin-operator")):
        releases = json.loads(collector.run("helm", "--kubeconfig", collector.kubeconfig,
                                            "list", "-n", namespace, "-o", "json"))
        matches = [item["chart"] for item in releases if item["name"] == release]
        if len(matches) != 1 or not matches[0]:
            raise ValueError(f"missing installed {release} version")
        versions[release] = matches[0]
    result = {
        "scope": "isolated_kind_cluster", "host": host_metadata(),
        "cluster_info": {"kind": collector.run("kind", "version"),
                         "kubernetes": nodes[0]["status"]["nodeInfo"]["kubeletVersion"],
                         "cilium": versions["cilium"], "spinkube": versions["spin-operator"]},
        "samples": samples, "git_sha": collector.run("git", "rev-parse", "HEAD"),
        "postgresql_restart_recovery_ms": collector.postgres_restart(),
        "measurement_notes": {
            "rss_bytes": "cgroup v2 memory.current, including charged cache",
            "spinkube": "spin operator and runtime class manager containers",
            "artifact_bytes": "registry manifest and compressed config and layer sizes",
            "cold_start": "scale request through first successful pod HTTP response, including reconciliation",
            "throughput": "10 seconds of coordinator invocations after warmup, with four workers and no gateway calls",
            "density": "up to 10 replicas; sustained unschedulable pods indicate the node limit",
        },
        "fixed_system_overhead": fixed, "per_agent_marginal": results,
    }
    validate_cluster_results(result)
    require_metric("postgresql_restart_recovery_ms", result["postgresql_restart_recovery_ms"])
    if result["postgresql_restart_recovery_ms"] <= 0:
        raise ValueError("invalid PostgreSQL restart measurement")
    for variant, metrics in results.items():
        for name in ("idle_rss_bytes", "active_rss_bytes", "artifact_bytes", "max_density_agents",
                     "sustained_throughput_rps", "restart_recovery_ms"):
            if metrics[name] <= 0:
                raise ValueError(f"{variant}.{name} must be positive")
        if metrics["cold_start_ms"]["p50"] <= 0:
            raise ValueError(f"{variant} cold-start measurements must be positive")
    if any(not isinstance(value, str) or not value for value in result["cluster_info"].values()):
        raise ValueError("cluster version metadata is incomplete")
    if len(result["git_sha"]) != 40 or any(c not in "0123456789abcdef" for c in result["git_sha"]):
        raise ValueError("source revision is not a full commit SHA")
    return result


def execute(kubeconfig: str, out_dir: Path, runner=subprocess.run, samples=10,
            clock=time.monotonic, sleep=time.sleep, cluster_name="") -> dict:
    document = check_target(cluster_name, kubeconfig)
    result = collect_cluster(kubeconfig, runner, samples, clock, sleep, document)
    write_cluster_results(out_dir, result)
    return result


def main(argv=None, runner=subprocess.run) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    modes = parser.add_mutually_exclusive_group()
    modes.add_argument("--plan-only", action="store_true")
    modes.add_argument("--local-artifact-compare", action="store_true")
    modes.add_argument("--execute", action="store_true")
    parser.add_argument("--cluster-name", default="")
    parser.add_argument("--kubeconfig")
    parser.add_argument("--out", type=Path)
    parser.add_argument("--out-dir", type=Path)
    parser.add_argument("--samples", type=int, default=10)
    args = parser.parse_args(argv)
    try:
        if args.local_artifact_compare:
            check_target(args.cluster_name, args.kubeconfig)
            if args.out is None:
                parser.error("--local-artifact-compare requires --out")
            print(json.dumps(artifact_compare(args.out, runner), indent=2))
        elif args.execute:
            if not args.kubeconfig or not args.out_dir:
                parser.error("--execute requires --kubeconfig and --out-dir")
            print(json.dumps(execute(args.kubeconfig, args.out_dir, runner, args.samples,
                                     cluster_name=args.cluster_name), indent=2))
        else:
            check_target(args.cluster_name, args.kubeconfig)
            print(json.dumps(plan(), indent=2))
    except subprocess.CalledProcessError as error:
        print(f"benchmark command failed: {error}\n{error.stderr}", file=sys.stderr)
        return 1
    except subprocess.TimeoutExpired as error:
        print(f"benchmark command timed out: {error.cmd[0]}", file=sys.stderr)
        return 1
    except (OSError, ValueError, yaml.YAMLError) as error:
        print(f"benchmark error: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
