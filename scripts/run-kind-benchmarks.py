#!/usr/bin/env python3
"""Provision and measure an explicitly isolated, single-node kind cluster."""
import argparse
import importlib.util
import json
import os
from pathlib import Path
import re
import secrets
import sys
import time

import yaml

ROOT = Path(__file__).resolve().parents[1]
spec = importlib.util.spec_from_file_location("kind_setup", ROOT / "scripts/run-kind-cilium-conformance.py")
kind_setup = importlib.util.module_from_spec(spec)
spec.loader.exec_module(kind_setup)

NAMESPACE = "wasmagenthq-benchmark"


def deploy(directory, env, runner):
    port = kind_setup.REGISTRY_PORT
    controller_tag = f"localhost:{port}/wasmagenthq/controller:conformance"
    wasm_tag = f"localhost:{port}/wasmagenthq/agent:conformance"
    native_tag = f"localhost:{port}/wasmagenthq/benchmark-native:conformance"
    for dockerfile, tag in (("crates/control-plane/Dockerfile", controller_tag),
                            ("benchmarks/rust-container-agent/Dockerfile", native_tag)):
        runner.run(["docker", "build", "--platform", "linux/amd64", "--provenance=false", "--sbom=false", "-f", dockerfile,
                    "-t", tag, "."], env=env)
        runner.run(["docker", "push", tag], env=env)
    spin = str(directory / "spin")
    runner.run([spin, "build", "--from", "agent/spin.toml"], env=env)
    runner.run([spin, "registry", "push", "--insecure", "--from", "agent/spin.toml", wasm_tag], env=env)
    controller = kind_setup.registry_digest(runner, env, "controller")
    wasm = kind_setup.registry_digest(runner, env, "agent")
    native = kind_setup.registry_digest(runner, env, "benchmark-native")

    pg_pass = secrets.token_hex(32)
    token = secrets.token_hex(32)
    secret = {
        "apiVersion": "v1", "kind": "Secret",
        "metadata": {"name": "wasmagenthq-secrets", "namespace": "wasmagenthq-system"},
        "stringData": {"postgres-password": pg_pass, "task-token-secret": token,
                       "database-url": f"postgresql://wasmagenthq:{pg_pass}@wasmagenthq-wasmagenthq-postgresql:5432/wasmagenthq"},
    }
    runner.run(["kubectl", "apply", "-f", "-"],
               env={**env, "POSTGRES_PASSWORD": pg_pass, "TASK_TOKEN_SECRET": token,
                    "DATABASE_URL": secret["stringData"]["database-url"]},
               input_text=json.dumps(secret))
    runner.run(["kubectl", "apply", "-f", str(ROOT / "config/crd")], env=env)
    api = json.loads(runner.run([sys.executable, "-B", str(ROOT / "scripts/portable-k8s-api.py"),
                                 "--server", "https://127.0.0.1:6443"], env=env))
    repository, digest = controller.rsplit("@", 1)
    runner.run(["helm", "upgrade", "--install", "wasmagenthq", str(ROOT / "charts/wasmagenthq"),
                "-n", "wasmagenthq-system",
                "--set-string", f"controller.image.repository={repository}",
                "--set-string", f"controller.image.digest={digest}",
                "--set-json", "imagePullSecrets=[]",
                "--set-string", "postgresql.storageClassName=standard",
                "--set-json", f"networkPolicy.kubernetesApiCidrs={json.dumps(api['cidrs'])}",
                "--set-json", f"networkPolicy.kubernetesApiPorts={json.dumps(api['ports'])}",
                "--wait", "--timeout", "10m"], env=env)

    labels = {"benchmark.wasmagenthq.io/variant": "rust-container"}
    documents = [
        {"apiVersion": "v1", "kind": "Namespace", "metadata": {
            "name": NAMESPACE, "labels": {"benchmark.wasmagenthq.io/isolated": "true"}}},
        {"apiVersion": "v1", "kind": "ServiceAccount", "metadata": {
            "name": "benchmark", "namespace": NAMESPACE}, "automountServiceAccountToken": False},
        {"apiVersion": "networking.k8s.io/v1", "kind": "NetworkPolicy", "metadata": {
            "name": "deny-egress", "namespace": NAMESPACE}, "spec": {
                "podSelector": {}, "policyTypes": ["Egress"]}},
        {"apiVersion": "core.spinkube.dev/v1alpha1", "kind": "SpinAppExecutor",
         "metadata": {"name": "containerd-shim-spin", "namespace": NAMESPACE},
         "spec": {"createDeployment": True, "deploymentConfig": {
             "runtimeClassName": "wasmtime-spin-v2", "installDefaultCACerts": True}}},
    ]
    runner.run(["kubectl", "apply", "-f", "-"], env=env,
               input_text="\n---\n".join(json.dumps(doc) for doc in documents))
    runner.run(["kubectl", "-n", NAMESPACE, "wait", "--for=jsonpath={.metadata.name}=containerd-shim-spin",
                "spinappexecutor/containerd-shim-spin", "--timeout=180s"], env=env)
    documents = [
        {"apiVersion": "core.spinkube.dev/v1alpha1", "kind": "SpinApp",
         "metadata": {"name": "benchmark-wasm", "namespace": NAMESPACE},
         "spec": {"image": wasm, "enableAutoscaling": True, "executor": "containerd-shim-spin",
                  "serviceAccountName": "benchmark",
                  "checks": {"readiness": {"httpGet": {"path": "/healthz", "httpHeaders": []},
                                           "periodSeconds": 2}},
                  "resources": {"requests": {"cpu": "10m", "memory": "32Mi"},
                                "limits": {"cpu": "250m", "memory": "256Mi"}}}},
        {"apiVersion": "apps/v1", "kind": "Deployment",
         "metadata": {"name": "benchmark-native", "namespace": NAMESPACE},
         "spec": {"replicas": 0, "selector": {"matchLabels": labels}, "template": {
             "metadata": {"labels": labels}, "spec": {
                 "serviceAccountName": "benchmark", "automountServiceAccountToken": False,
                 "containers": [{"name": "agent", "image": native,
                                 "ports": [{"containerPort": 8080}],
                                 "readinessProbe": {"httpGet": {"path": "/healthz", "port": 8080},
                                                    "periodSeconds": 2},
                                 "resources": {"requests": {"cpu": "10m", "memory": "32Mi"},
                                               "limits": {"cpu": "250m", "memory": "256Mi"}}}]}}}},
    ]
    runner.run(["kubectl", "apply", "-f", "-"], env=env,
               input_text="\n---\n".join(json.dumps(doc) for doc in documents))
    deadline = time.monotonic() + 180
    while True:
        try:
            runner.run(["kubectl", "-n", NAMESPACE, "get", "deployment", "benchmark-wasm"], env=env)
            break
        except ValueError:
            if time.monotonic() >= deadline:
                raise
            # sdlc-keep-reason: bounded 180s poll waiting for spin-operator to create Deployment/benchmark-wasm
            time.sleep(1)
    runner.run(["kubectl", "-n", NAMESPACE, "patch", "deployment", "benchmark-wasm",
                "--type=merge", "-p", '{"spec":{"replicas":0}}'], env=env)


def main(argv=None, runner=None):
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--execute", action="store_true")
    mode.add_argument("--teardown", action="store_true")
    parser.add_argument("--cluster-name", default="wasmagenthq-bench-isolated")
    parser.add_argument("--out-dir", type=Path)
    parser.add_argument("--samples", type=int, default=10)
    args = parser.parse_args(argv)
    try:
        if not re.fullmatch(r"wasmagenthq-bench-[a-z0-9](?:[a-z0-9-]{0,16}[a-z0-9])?", args.cluster_name):
            raise ValueError("benchmark cluster name must use the dedicated prefix")
        kind_setup.validate_target(args.cluster_name, os.environ.get("KUBECONFIG", ""))
        runner = runner or kind_setup.CommandRunner()
        if args.teardown:
            kind_setup.teardown(args.cluster_name, runner)
        else:
            if args.out_dir is None or args.samples < 3:
                raise ValueError("--execute requires --out-dir and at least 3 samples")
            directory, env, _, _, _ = kind_setup.provision(args.cluster_name, runner)
            deploy(directory, env, runner)
            env["PATH"] = str(directory) + os.pathsep + env.get("PATH", "")
            runner.run([sys.executable, "-B", str(ROOT / "scripts/run-benchmarks.py"),
                        "--execute", "--kubeconfig", env["KUBECONFIG"], "--out-dir",
                        str(args.out_dir), "--samples", str(args.samples)], env=env)
        return 0
    except (ValueError, OSError, KeyError, TypeError, yaml.YAMLError) as error:
        print(f"benchmark orchestration failed: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
