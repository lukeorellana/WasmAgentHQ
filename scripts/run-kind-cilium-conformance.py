#!/usr/bin/env python3
"""Render or run the isolated kind and Cilium conformance configuration."""
import argparse
from datetime import datetime, timezone
import hashlib
import json
import os
from pathlib import Path
import re
import secrets
import shutil
import stat
import subprocess
import sys
import tarfile
import tempfile
import urllib.request

import yaml


NODE_IMAGE = "kindest/node:v1.30.4@sha256:976ea815844d5fa93be213437e3ff5754cd599b040946b5cca43ca45c2047114"
REGISTRY_IMAGE = "registry:2@sha256:46faa9a1ae6813194b53921a370f2f4f8c5e1aae228a89bceafef5847a6a3278"
TOOLS = {
    "kind": {"version": "v0.24.0", "sha256": "b89aada5a39d620da3fcd16435b7f28d858927dd53f92cbac77686b0588b600d"},
    "cilium": {"version": "v0.16.20", "sha256": "8d0e75bf3a867880cb82bbec57027864879775997e3824737e36cf16467d9d04"},
    "spin": {"version": "v4.1.0", "sha256": "aeeb892f94cf861f5302546faa0bdaa82cc4be30539621299746a6dc011f3b5a"},
}
UNSAFE_TARGET = re.compile(r"aks|azure|shared-platform", re.IGNORECASE)
ROOT = Path(__file__).resolve().parents[1]
CHART_SHA256 = "99990b032e98124740138de055a473e5edaa9c5622e6be59b2f6d1733eb943d8"
REGISTRY_PORT = 5001
CHECK_LINES = {
    "direct_egress_denied": r"direct egress denial with same-network-namespace local control: pass pod=\S+ uid=\S+ container=\S+",
    "no_provider_credential_in_agent": r"no provider credential in agent env/logs: pass",
    "spin_pod_replacement_durable_state": r"durable task state after Spin pod replacement: pass",
    "postgres_restart_durability": r"postgres survival: pass original_uid=\S+ replacement_uid=\S+ pvc_uid=\S+",
}


def validate_target(cluster_name, kubeconfig):
    if not re.fullmatch(r"[a-z0-9](?:[a-z0-9-]{0,38}[a-z0-9])?", cluster_name):
        raise ValueError("invalid cluster name")
    if UNSAFE_TARGET.search(cluster_name) or UNSAFE_TARGET.search(kubeconfig):
        raise ValueError("refusing a protected cluster target")
    for path in filter(None, kubeconfig.split(os.pathsep)):
        file = Path(path)
        if file.is_file():
            document = yaml.safe_load(file.read_text(encoding="utf-8"))
            def without_opaque_credentials(value):
                if isinstance(value, dict):
                    return {key: without_opaque_credentials(item) for key, item in value.items()
                            if key not in ("certificate-authority-data", "client-certificate-data",
                                           "client-key-data")}
                if isinstance(value, list):
                    return [without_opaque_credentials(item) for item in value]
                return value

            if UNSAFE_TARGET.search(json.dumps(without_opaque_credentials(document), default=str)):
                raise ValueError("refusing a protected kubeconfig")


def validate_plan(config, cilium):
    if config["networking"].get("disableDefaultCNI") is not True:
        raise ValueError("default CNI must be disabled")
    if config["networking"].get("kubeProxyMode") != "iptables":
        raise ValueError("kind must use iptables kube-proxy")
    if len(config.get("nodes", [])) != 1 or config["nodes"][0].get("role") != "control-plane":
        raise ValueError("exactly one control-plane node is required")
    if not re.fullmatch(r"\d+\.\d+\.\d+", cilium["version"]):
        raise ValueError("Cilium version must be pinned")
    if not re.fullmatch(r"[0-9a-f]{64}", cilium["chart_sha256"]):
        raise ValueError("Cilium chart checksum must be pinned")
    if cilium["values"].get("policyEnforcementMode") != "default":
        raise ValueError("Cilium NetworkPolicy enforcement must be enabled")
    for image in (config["nodes"][0].get("image"), REGISTRY_IMAGE):
        if not isinstance(image, str) or not re.fullmatch(r"[^\s@]+@sha256:[0-9a-f]{64}", image):
            raise ValueError("container image must be digest pinned")
    for tool in TOOLS.values():
        if not re.fullmatch(r"v\d+\.\d+\.\d+", tool["version"]) or not re.fullmatch(r"[0-9a-f]{64}", tool["sha256"]):
            raise ValueError("tool version and checksum must be pinned")


def plan():
    config = {
        "kind": "Cluster",
        "apiVersion": "kind.x-k8s.io/v1alpha4",
        "networking": {"disableDefaultCNI": True, "kubeProxyMode": "iptables"},
        "nodes": [{"role": "control-plane", "image": NODE_IMAGE}],
    }
    config["containerdConfigPatches"] = [
        '[plugins."io.containerd.grpc.v1.cri".registry]\n  config_path = "/etc/containerd/certs.d"'
    ]
    cilium = {"version": "1.16.6", "chart_sha256": CHART_SHA256,
              "values": {"policyEnforcementMode": "default", "operator": {"replicas": 1},
                         "ipam": {"mode": "kubernetes"},
                         "policyCIDRMatchMode": ["nodes"]}}
    validate_plan(config, cilium)
    return {"cluster": config, "cilium": cilium, "registry_image": REGISTRY_IMAGE, "tools": TOOLS}


def download(url, digest, destination):
    with urllib.request.urlopen(url, timeout=120) as response, destination.open("wb") as target:
        shutil.copyfileobj(response, target)
    if hashlib.sha256(destination.read_bytes()).hexdigest() != digest:
        raise ValueError("download checksum mismatch")


def prepare_assets(directory, rendered):
    kind = directory / "kind"
    download(f"https://github.com/kubernetes-sigs/kind/releases/download/{TOOLS['kind']['version']}/kind-linux-amd64",
             TOOLS["kind"]["sha256"], kind)
    kind.chmod(0o755)
    for name in ("cilium", "spin"):
        version = TOOLS[name]["version"]
        if name == "cilium":
            url = f"https://github.com/cilium/cilium-cli/releases/download/{version}/cilium-linux-amd64.tar.gz"
        else:
            url = f"https://github.com/spinframework/spin/releases/download/{version}/spin-{version}-linux-amd64.tar.gz"
        archive = directory / f"{name}.tar.gz"
        download(url, TOOLS[name]["sha256"], archive)
        with tarfile.open(archive, "r:gz") as tar:
            member = tar.getmember(name)
            if not member.isfile():
                raise ValueError(f"{name} archive has no regular executable")
            source = tar.extractfile(member)
            if source is None:
                raise ValueError(f"{name} archive cannot be read")
            with source, (directory / name).open("wb") as dest:
                shutil.copyfileobj(source, dest)
        (directory / name).chmod(0o755)
        archive.unlink()
    chart = directory / "cilium.tgz"
    download(f"https://helm.cilium.io/cilium-{rendered['cilium']['version']}.tgz",
             rendered["cilium"]["chart_sha256"], chart)


SECRET_ENV_KEYS = ("POSTGRES_PASSWORD", "TASK_TOKEN_SECRET", "DATABASE_URL")


def redact_output(text, env):
    redacted = (text or "").strip()
    if not redacted:
        return ""
    for key in SECRET_ENV_KEYS:
        value = env.get(key)
        if value:
            redacted = redacted.replace(value, "[REDACTED]")
    for key, value in env.items():
        if value and any(token in key.upper() for token in ("SECRET", "PASSWORD", "TOKEN", "KEY")):
            redacted = redacted.replace(value, "[REDACTED]")
    lines = redacted.splitlines()[-15:]
    return " | ".join(line.strip() for line in lines if line.strip())[:600]


class CommandRunner:
    def run(self, command, *, env, input_text=None, cwd=ROOT):
        if command[0] == "kubectl":
            command = [command[0], "--request-timeout=30s", *command[1:]]
        try:
            result = subprocess.run(command, cwd=cwd, env=env, input=input_text,
                                    text=True, capture_output=True, timeout=3600)
        except subprocess.TimeoutExpired as error:
            raise ValueError(f"{Path(command[0]).name} timed out") from error
        if result.returncode:
            detail = redact_output(result.stderr or result.stdout, env)
            suffix = f": {detail}" if detail else ""
            raise ValueError(f"{Path(command[0]).name} failed (exit {result.returncode}){suffix}")
        return result.stdout


def checks_from_output(output):
    lines = output.splitlines()
    if "CONFORMANCE PASS" not in lines:
        raise ValueError("conformance did not report CONFORMANCE PASS")
    checks = {}
    for name, pattern in CHECK_LINES.items():
        if not any(re.fullmatch(pattern, line) for line in lines):
            raise ValueError(f"conformance evidence missing: {name}")
        checks[name] = True
    checks["conformance_pass"] = True
    return checks


def registry_digest(runner, env, repository):
    headers = runner.run([
        "curl", "--fail", "--silent", "--show-error", "--dump-header", "-", "--output", "/dev/null",
        "--header", "Accept: application/vnd.oci.image.manifest.v1+json, application/vnd.docker.distribution.manifest.v2+json, application/vnd.oci.image.index.v1+json, application/vnd.docker.distribution.manifest.list.v2+json",
        f"http://127.0.0.1:{REGISTRY_PORT}/v2/wasmagenthq/{repository}/manifests/conformance",
    ], env=env)
    matches = re.findall(r"(?im)^docker-content-digest:\s*(sha256:[0-9a-f]{64})\s*$", headers)
    if len(matches) != 1:
        raise ValueError("registry did not return an immutable manifest digest")
    return f"localhost:{REGISTRY_PORT}/wasmagenthq/{repository}@{matches[0]}"


def state_directory(cluster_name):
    return Path(tempfile.gettempdir()) / f"wasmagenthq-kind-{os.getuid()}-{cluster_name}"


def isolated_env(directory):
    allowed = ("PATH", "HOME", "USER", "TMPDIR", "SSL_CERT_FILE", "SSL_CERT_DIR",
               "HTTP_PROXY", "HTTPS_PROXY", "NO_PROXY", "http_proxy", "https_proxy", "no_proxy")
    env = {key: os.environ[key] for key in allowed if key in os.environ}
    env.update({"KUBECONFIG": str(directory / "kubeconfig"), "KIND_EXPERIMENTAL_PROVIDER": "docker"})
    return env


def provision(cluster_name, runner, asset_preparer=None):
    rendered = plan()
    directory = state_directory(cluster_name)
    directory.mkdir(mode=0o700)
    env = isolated_env(directory)
    registry = f"{cluster_name}-registry"
    token = secrets.token_hex(16)
    state = {"cluster": False, "registry": False, "token": token}

    def save_state():
        (directory / "state.json").write_text(json.dumps(state), encoding="utf-8")

    save_state()
    (asset_preparer or prepare_assets)(directory, rendered)
    kind = str(directory / "kind")
    existing_clusters = runner.run([kind, "get", "clusters"], env=env).splitlines()
    existing_containers = runner.run(["docker", "ps", "-a", "--format", "{{.Names}}"], env=env).splitlines()
    if cluster_name in existing_clusters or registry in existing_containers:
        raise ValueError("cluster or registry name already exists")
    state["registry"] = True
    save_state()
    runner.run(["docker", "run", "-d", "--name", registry, "--label", f"wasmagenthq.conformance={token}",
                "-p", f"127.0.0.1:{REGISTRY_PORT}:5000", REGISTRY_IMAGE], env=env)
    config = directory / "kind.yaml"
    config.write_text(yaml.safe_dump(rendered["cluster"]), encoding="utf-8")
    state["cluster"] = True
    save_state()
    runner.run([kind, "create", "cluster", "--name", cluster_name, "--config", str(config),
                "--kubeconfig", env["KUBECONFIG"]], env=env)
    node = f"{cluster_name}-control-plane"
    runner.run(["docker", "network", "connect", "kind", registry], env=env)
    registry_dir = f"/etc/containerd/certs.d/localhost:{REGISTRY_PORT}"
    runner.run(["docker", "exec", node, "mkdir", "-p", registry_dir], env=env)
    runner.run(["docker", "exec", "-i", node, "cp", "/dev/stdin", f"{registry_dir}/hosts.toml"],
               env=env, input_text=f'[host."http://{registry}:5000"]\n')
    values = directory / "cilium-values.yaml"
    values.write_text(yaml.safe_dump(rendered["cilium"]["values"]), encoding="utf-8")
    runner.run(["helm", "upgrade", "--install", "cilium", str(directory / "cilium.tgz"),
                "--namespace", "kube-system", "--values", str(values), "--wait", "--timeout", "10m"], env=env)
    runner.run([str(directory / "cilium"), "status", "--wait", "--wait-duration", "10m"], env=env)
    runner.run(["kubectl", "-n", "kube-system", "rollout", "status", "daemonset/cilium", "--timeout=300s"], env=env)
    pods = json.loads(runner.run(["kubectl", "-n", "kube-system", "get", "pods", "-l", "k8s-app=cilium", "-o", "json"], env=env))
    items = pods.get("items", [])
    if len(items) != 1 or items[0].get("spec", {}).get("nodeName") != node or \
       items[0].get("metadata", {}).get("deletionTimestamp") or \
       items[0].get("status", {}).get("phase") != "Running" or not any(
        condition.get("type") == "Ready" and condition.get("status") == "True"
        for condition in items[0].get("status", {}).get("conditions", [])
    ):
        raise ValueError("Cilium agent pod is not ready on the isolated node")
    policy = runner.run(["kubectl", "-n", "kube-system", "get", "configmap", "cilium-config",
                         "-o", "jsonpath={.data.enable-policy}"], env=env).strip()
    if policy != "default":
        raise ValueError("Cilium NetworkPolicy enforcement is not enabled")
    pod_name = items[0].get("metadata", {}).get("name", "")
    if not pod_name:
        raise ValueError("Cilium agent pod has no name")
    realized = json.loads(runner.run(["kubectl", "-n", "kube-system", "exec", pod_name,
                                      "-c", "cilium-agent", "--", "cilium-dbg", "config", "--all", "-o", "json"], env=env))
    if realized.get("policy-enforcement") != "default":
        raise ValueError("Cilium agent policy enforcement is not active")
    classes = json.loads(runner.run(["kubectl", "get", "storageclass", "-o", "json"], env=env))
    default_classes = [item for item in classes.get("items", []) if
                       item.get("metadata", {}).get("annotations", {}).get("storageclass.kubernetes.io/is-default-class") == "true"]
    if len(default_classes) != 1 or default_classes[0].get("metadata", {}).get("name") != "standard" or \
       default_classes[0].get("provisioner") != "rancher.io/local-path":
        raise ValueError("kind durable default local-path StorageClass is missing")
    runner.run(["kubectl", "-n", "local-path-storage", "rollout", "status", "deployment/local-path-provisioner",
                "--timeout=300s"], env=env)
    nodes = json.loads(runner.run(["kubectl", "get", "nodes", "-o", "json"], env=env)).get("items", [])
    if len(nodes) != 1 or nodes[0].get("metadata", {}).get("name") != node:
        raise ValueError("cluster must have exactly the isolated control-plane node")
    version = nodes[0].get("status", {}).get("nodeInfo", {}).get("kubeletVersion", "")
    if version != "v1.30.4":
        raise ValueError("unexpected Kubernetes version")
    runner.run(["kubectl", "create", "namespace", "wasmagenthq-system"], env=env)
    runner.run([str(ROOT / "scripts/bootstrap-spinkube.sh"), node], env={**env, "SPIN_EXECUTOR_NAMESPACE": "wasmagenthq-system"})
    return directory, env, rendered, version, default_classes


def execute(cluster_name, receipt_out, runner, asset_preparer=None):
    if receipt_out is None:
        raise ValueError("--execute requires --receipt-out")
    if receipt_out.exists() or receipt_out.is_symlink():
        raise ValueError("receipt output already exists; choose a fresh path")
    directory, env, rendered, version, default_classes = provision(cluster_name, runner, asset_preparer)
    controller_tag = f"localhost:{REGISTRY_PORT}/wasmagenthq/controller:conformance"
    agent_tag = f"localhost:{REGISTRY_PORT}/wasmagenthq/agent:conformance"
    runner.run(["docker", "build", "--platform", "linux/amd64", "-f", "crates/control-plane/Dockerfile",
                "-t", controller_tag, "."], env=env)
    runner.run(["docker", "push", controller_tag], env=env)
    spin = str(directory / "spin")
    runner.run([spin, "build", "--from", "agent/spin.toml"], env=env)
    runner.run([spin, "registry", "push", "--insecure", "--from", "agent/spin.toml", agent_tag], env=env)
    controller = registry_digest(runner, env, "controller")
    agent = registry_digest(runner, env, "agent")
    smoke_env = {**env, "SKIP_SPINKUBE_BOOTSTRAP": "true", "AGENT_IMAGE_PULL_SECRET": "",
                 "POSTGRES_PASSWORD": secrets.token_hex(32), "TASK_TOKEN_SECRET": secrets.token_hex(32),
                 "ARTIFACT_DIR": str(directory / "conformance-results")}
    output = runner.run([sys.executable, "-B", str(ROOT / "scripts/verify-portable-k8s.py"),
                         "--controller-image", controller, "--agent-image", agent,
                         "--kubeconfig", env["KUBECONFIG"], "--smoke"], env=smoke_env)
    checks = checks_from_output(output)
    receipt = {"cluster_distribution": "kind", "kubernetes_version": version,
               "cni": {"name": "cilium", "version": rendered["cilium"]["version"]},
               "storage_class": default_classes[0]["metadata"]["name"],
               "spinkube_runtime_class": "wasmtime-spin-v2", "controller_image_digest": controller,
               "agent_image_digest": agent, "checks": checks,
               "not_verified_by_conformance_sh": ["unauthorized_capability_denied", "expired_lease_fenced"],
               "timestamp_utc": datetime.now(timezone.utc).isoformat(), "conformance_passed": True}
    fd = os.open(receipt_out, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o600)
    with os.fdopen(fd, "w", encoding="utf-8") as output:
        output.write(json.dumps(receipt, indent=2, sort_keys=True) + "\n")
    print(f"Conformance receipt written to {receipt_out}")


def teardown(cluster_name, runner):
    directory = state_directory(cluster_name)
    try:
        directory_stat = os.lstat(directory)
    except FileNotFoundError:
        print("No owned conformance resources to tear down")
        return
    if not stat.S_ISDIR(directory_stat.st_mode) or directory_stat.st_uid != os.getuid() or \
       directory_stat.st_mode & 0o077:
        raise ValueError("state directory must be an owner-only directory owned by the current user")
    state_file = directory / "state.json"
    kind_file = directory / "kind"
    if state_file.is_symlink() or kind_file.is_symlink():
        raise ValueError("state.json and kind must not be symlinks")
    state = json.loads(state_file.read_text(encoding="utf-8"))
    env = isolated_env(directory)
    if state["cluster"]:
        if not stat.S_ISREG(os.lstat(kind_file).st_mode) or \
           hashlib.sha256(kind_file.read_bytes()).hexdigest() != TOOLS["kind"]["sha256"]:
            raise ValueError("kind executable checksum mismatch")
        runner.run([str(kind_file), "delete", "cluster", "--name", cluster_name, "--kubeconfig", env["KUBECONFIG"]], env=env)
        state["cluster"] = False
        state_file.write_text(json.dumps(state), encoding="utf-8")
    if state["registry"]:
        registry = f"{cluster_name}-registry"
        containers = runner.run(["docker", "ps", "-a", "--format", "{{.Names}}"], env=env).splitlines()
        if registry in containers:
            label = runner.run(["docker", "inspect", "-f", '{{ index .Config.Labels "wasmagenthq.conformance" }}',
                                registry], env=env).strip()
            if label != state["token"]:
                raise ValueError("registry ownership label does not match")
            runner.run(["docker", "rm", "-f", registry], env=env)
    shutil.rmtree(directory)
    print("Owned conformance resources removed")


def main(argv=None, runner=None):
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--render-only", action="store_true")
    mode.add_argument("--execute", action="store_true")
    mode.add_argument("--teardown", action="store_true")
    parser.add_argument("--cluster-name", default="wasmagenthq-conformance")
    parser.add_argument("--receipt-out", type=Path)
    args = parser.parse_args(argv)
    try:
        validate_target(args.cluster_name, os.environ.get("KUBECONFIG", ""))
        runner = runner or CommandRunner()
        if args.execute:
            execute(args.cluster_name, args.receipt_out, runner)
        elif args.teardown:
            teardown(args.cluster_name, runner)
        else:
            print(json.dumps(plan(), indent=2, sort_keys=True))
        return 0
    except (ValueError, OSError, KeyError, TypeError, yaml.YAMLError) as error:
        print(f"conformance configuration failed: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
