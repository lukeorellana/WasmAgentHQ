#!/usr/bin/env python3
"""Verify a portable chart render, optionally dry-run or deploy and run conformance."""
import argparse
import hashlib
import ipaddress
import json
import os
from pathlib import Path
import re
import shlex
import subprocess
import sys
import tempfile

import yaml

ROOT = Path(__file__).resolve().parents[1]
PINNED = re.compile(r"^(?:(?:[a-z0-9](?:[a-z0-9.-]*[a-z0-9])?|\[[0-9a-fA-F:]+\])(?::[0-9]+)?/)?"
                    r"[a-z0-9]+(?:(?:[._]|__|[-]+)[a-z0-9]+)*(?:/[a-z0-9]+(?:(?:[._]|__|[-]+)[a-z0-9]+)*)*"
                    r"(?::[A-Za-z0-9_][A-Za-z0-9._-]{0,127})?"
                    r"@sha256:[0-9a-f]{64}$")
POSTGRES = "postgres:17.6-bookworm@sha256:f3bd19c606e442c3d7bdfa8002e03fe260a1023351e0ea4598032022b68dd6e3"
EXECUTOR_SHA256 = "2d0a0aa0aa1246435ee7c5869aad54058814fa9f690898e9ef629dc3b1cf6b2d"
CLOUD = re.compile(
    r"azure\.workload\.identity|azurecr\.io|kubernetes\.azure\.com|service\.(?:beta\.)?kubernetes\.io/"
    r"|(?:eks|iam)\.amazonaws\.com|\.amazonaws\.com|iam\.gke\.io|cloud\.google\.com|googleapis\.com|gke\.io"
    r"|digitalocean\.com|oraclecloud\.com|linode\.com|hetzner\.cloud|scaleway\.com|alibabacloud\.com|aliyuncs\.com"
    r"|openstack\.org|cloud\.ibm\.com|bluemix\.net|vultr\.com|exoscale\.com|ovhcloud\.com|upcloud\.com|tencentcloudapi\.com|huaweicloud\.com"
    r"|AZURE_(?:CLIENT_ID|TENANT_ID|FEDERATED_TOKEN_FILE|AUTHORITY_HOST)"
    r"|AWS_(?:ROLE_ARN|WEB_IDENTITY_TOKEN_FILE|REGION|ACCESS_KEY_ID)"
    r"|GOOGLE_APPLICATION_CREDENTIALS|CLOUDSDK_|(?:^|[^a-z0-9])(?:AZURE_|AWS_|GOOGLE_|OCI_|DIGITALOCEAN_|IBMCLOUD_|OS_)"
    r"|(?:^|[/._-])(?:azure|aws|gcp|eks|aks|gke|oci|ibm|openstack|cloud-provider|do-loadbalancer)[/._-]",
    re.IGNORECASE,
)


def run(command, env, input_text=None):
    result = subprocess.run(command, cwd=ROOT, env=env, input=input_text, text=True, capture_output=True)
    if result.returncode:
        raise ValueError(f"{command[0]} failed: {result.stderr.strip() or result.stdout.strip()}")
    return result.stdout


def pinned(image):
    if not isinstance(image, str) or not PINNED.fullmatch(image):
        return False
    if image.startswith("["):
        try:
            ipaddress.IPv6Address(image[1:image.index("]")])
        except ValueError:
            return False
    return True


def inspect(value, pull_secret=""):
    if isinstance(value, dict):
        for key, child in value.items():
            inspect(key, pull_secret)
            inspect(child, pull_secret)
            if key == "image" and isinstance(child, str) and not pinned(child):
                raise ValueError(f"mutable rendered image: {child}")
            if key == "imagePullSecrets" and child and child != ([{"name": pull_secret}] if pull_secret else []):
                raise ValueError("portable chart must not create pull secret references")
    elif isinstance(value, list):
        for child in value:
            inspect(child, pull_secret)
    elif isinstance(value, str) and CLOUD.search(value):
        raise ValueError(f"cloud-specific render value: {value}")


def validate_cidrs(values):
    if not values:
        raise ValueError("at least one Kubernetes API CIDR is required")
    cidrs = []
    for value in values:
        try:
            network = ipaddress.ip_network(value, strict=True)
        except ValueError as error:
            raise ValueError(f"invalid API CIDR {value!r}") from error
        if network.prefixlen != network.max_prefixlen or network.network_address.is_loopback or network.network_address.is_unspecified:
            raise ValueError(f"API CIDR must be a non-loopback IPv4 /32 or IPv6 /128: {value!r}")
        cidrs.append(str(network))
    return sorted(set(cidrs))


def verify_render(rendered, cidrs, ports, controller, postgres):
    documents = [doc for doc in yaml.safe_load_all(rendered) if doc]
    if not documents or any(not isinstance(doc, dict) for doc in documents):
        raise ValueError("chart did not render Kubernetes objects")

    inspect(documents)
    policies = [(d.get("metadata", {}).get("name", ""), d.get("spec"))
                for d in documents if d.get("kind") == "NetworkPolicy"]
    if len({name for name, _ in policies}) != len(policies):
        raise ValueError("duplicate NetworkPolicy names")
    for name, spec in policies:
        if not isinstance(spec, dict) or not isinstance(spec.get("podSelector"), dict):
            raise ValueError(f"invalid NetworkPolicy {name}")
        rules = spec.get("egress", [])
        if not isinstance(rules, list):
            raise ValueError(f"invalid egress rules in NetworkPolicy {name}")
        for rule in rules:
            if not isinstance(rule, dict) or not isinstance(rule.get("to"), list) or not rule["to"] \
                    or not isinstance(rule.get("ports"), list) or not rule["ports"] \
                    or any(not isinstance(peer, dict) or not peer for peer in rule["to"]) \
                    or any(not isinstance(port, dict) or not port.get("port") for port in rule["ports"]):
                raise ValueError(f"unrestricted egress in NetworkPolicy {name}")
            for peer in rule["to"]:
                if "ipBlock" in peer:
                    try:
                        network = ipaddress.ip_network(peer["ipBlock"]["cidr"], strict=True)
                    except (ValueError, KeyError, TypeError) as error:
                        raise ValueError(f"invalid egress CIDR in NetworkPolicy {name}") from error
                    if network.prefixlen == 0:
                        raise ValueError(f"unrestricted egress CIDR in NetworkPolicy {name}")
            if any("endPort" in port for port in rule["ports"]):
                raise ValueError(f"egress endPort is not permitted in NetworkPolicy {name}")
    deny = [spec for name, spec in policies if name.endswith("-default-deny")]
    if deny != [{"podSelector": {}, "policyTypes": ["Ingress", "Egress"]}]:
        raise ValueError("portable chart requires default-deny ingress and egress")
    api = [spec for name, spec in policies if name.endswith("-kube-api-egress")]
    expected = {
        "podSelector": {"matchLabels": {"app.kubernetes.io/component": "control-plane"}},
        "policyTypes": ["Egress"],
        "egress": [{"to": [{"ipBlock": {"cidr": cidr}} for cidr in cidrs],
                    "ports": [{"protocol": "TCP", "port": port} for port in ports]}],
    }
    if api != [expected]:
        raise ValueError("rendered Kubernetes API policy does not match discovered CIDRs and ports")
    images = []
    for doc in documents:
        if doc.get("kind") in ("Deployment", "StatefulSet"):
            images.extend(container.get("image") for container in doc["spec"]["template"]["spec"].get("containers", []))
    if controller not in images or postgres not in images:
        raise ValueError("rendered controller or PostgreSQL image differs from the requested digest")
    deployments = [doc for doc in documents if doc.get("kind") == "Deployment"
                   and doc.get("metadata", {}).get("labels", {}).get("app.kubernetes.io/component") == "control-plane"]
    if len(deployments) != 1:
        raise ValueError("expected exactly one controller Deployment")
    containers = deployments[0]["spec"]["template"]["spec"].get("containers", [])
    controllers = [container for container in containers if container.get("name") == "controller"]
    if len(controllers) != 1 or controllers[0].get("image") != controller:
        raise ValueError("controller Deployment image does not match requested digest")
    container = controllers[0]
    if container.get("command") or container.get("args") or container.get("envFrom"):
        raise ValueError("controller command, args or envFrom cannot override portable runtime configuration")
    entries = container.get("env", [])
    names = [entry.get("name") for entry in entries]
    if len(set(names)) != len(names):
        raise ValueError("duplicate controller environment variables")
    config = {entry.get("name"): entry.get("value") for entry in entries}
    if config.get("AGENT_IMAGE_PULL_SECRET") != "" or not config.get("AGENT_SERVICE_ACCOUNT") \
            or not config.get("AGENT_NAMESPACE") or not config.get("CAPABILITY_GATEWAY_URL"):
        raise ValueError("controller agent runtime configuration is not portable")
    if any(name in config for name in ("AGENT_IMAGE", "SPIN_EXECUTOR", "SPIN_RUNTIME_CLASS")):
        raise ValueError("unexpected controller agent image or executor override")
    metadata = deployments[0]["metadata"]
    controller_name = metadata["name"]
    if not controller_name.endswith("-controller"):
        raise ValueError("unexpected controller Deployment name")
    agent_account = controller_name.removesuffix("-controller") + "-agent"
    accounts = [doc for doc in documents if doc.get("kind") == "ServiceAccount"
                and doc.get("metadata", {}).get("name") == agent_account
                and doc.get("metadata", {}).get("namespace") == metadata.get("namespace")]
    services = [doc for doc in documents if doc.get("kind") == "Service"
                and doc.get("metadata", {}).get("name") == controller_name
                and doc.get("metadata", {}).get("namespace") == metadata.get("namespace")]
    if len(accounts) != 1 or accounts[0].get("automountServiceAccountToken") is not False \
            or len(services) != 1:
        raise ValueError("portable agent service account or controller service missing")
    http_ports = [item.get("port") for item in services[0].get("spec", {}).get("ports", [])
                  if item.get("name") == "http"]
    if len(http_ports) != 1 or config.get("AGENT_NAMESPACE") != metadata.get("namespace") \
            or config.get("AGENT_SERVICE_ACCOUNT") != agent_account \
            or config.get("CAPABILITY_GATEWAY_URL") != f"http://{controller_name}:{http_ports[0]}":
        raise ValueError("controller agent runtime configuration does not match rendered resources")

    known_agent_keys = {
        "app.kubernetes.io/name",
        "app.kubernetes.io/component",
        "app.kubernetes.io/managed-by",
        "core.spinkube.dev/app-name",
        "wasmagenthq.io/direct-gate-client",
    }
    fixed_agent_labels = {
        "app.kubernetes.io/name": "wasmagenthq",
        "app.kubernetes.io/component": "agent",
        "app.kubernetes.io/managed-by": "wasmagenthq",
        "wasmagenthq.io/direct-gate-client": None,
    }

    def can_select_any_agent_worker(selector):
        # Runtime SpinApp worker pods carry fixed_agent_labels from runtime_spin.rs plus
        # dynamic core.spinkube.dev/app-name=wa-*, and NEVER carry wasmagenthq.io/direct-gate-client.
        for k, v in selector.get("matchLabels", {}).items():
            if k in fixed_agent_labels and fixed_agent_labels[k] != v:
                return False
            if k == "core.spinkube.dev/app-name" and v == "direct-spin-gate":
                return False
        for expr in selector.get("matchExpressions", []):
            key, op, vals = expr.get("key"), expr.get("operator"), expr.get("values", [])
            if op == "Exists":
                ok = fixed_agent_labels.get(key, True) is not None
            elif op == "DoesNotExist":
                ok = key not in known_agent_keys or fixed_agent_labels.get(key, True) is None
            elif op == "In":
                if not vals:
                    ok = False
                elif key in fixed_agent_labels:
                    ok = fixed_agent_labels[key] is not None and fixed_agent_labels[key] in vals
                elif key == "core.spinkube.dev/app-name":
                    ok = any(v != "direct-spin-gate" for v in vals)
                else:
                    ok = True
            elif op == "NotIn":
                if key in fixed_agent_labels and fixed_agent_labels[key] is not None:
                    ok = fixed_agent_labels[key] not in vals
                else:
                    ok = True
            else:
                raise ValueError(f"unsupported NetworkPolicy selector operator {op!r}")
            if not ok:
                return False
        return True

    expected_dns_spec = {
        "podSelector": {},
        "policyTypes": ["Egress"],
        "egress": [{
            "to": [{"namespaceSelector": {"matchLabels": {"kubernetes.io/metadata.name": "kube-system"}},
                    "podSelector": {"matchLabels": {"k8s-app": "kube-dns"}}}],
            "ports": [{"protocol": "UDP", "port": 53}, {"protocol": "TCP", "port": 53}],
        }],
    }
    expected_ctrl_spec = {
        "podSelector": {"matchExpressions": [{"key": "core.spinkube.dev/app-name", "operator": "Exists"}]},
        "policyTypes": ["Egress"],
        "egress": [{"to": [{"podSelector": {"matchLabels": {"app.kubernetes.io/component": "control-plane"}}}],
                    "ports": [{"protocol": "TCP", "port": http_ports[0]}]}],
    }
    saw_dns = False
    saw_ctrl = False
    for name, spec in policies:
        if ("Egress" in spec.get("policyTypes", []) or spec.get("egress")) and can_select_any_agent_worker(spec.get("podSelector", {})):
            if not spec.get("egress"):
                continue
            if name.endswith("-dns-egress") and spec == expected_dns_spec and not saw_dns:
                saw_dns = True
            elif name.endswith("-controller-egress") and spec == expected_ctrl_spec and not saw_ctrl:
                saw_ctrl = True
            else:
                raise ValueError(f"unrestricted egress or disallowed agent destination in NetworkPolicy {name}")
    if not (saw_dns and saw_ctrl):
        raise ValueError("portable chart must include exact DNS and controller-gateway agent egress policies")
    return config


def verify_agent(rendered, agent, executor, pull_secret=""):
    documents = [doc for doc in yaml.safe_load_all(rendered) if doc]
    spinapps = [doc for doc in documents if isinstance(doc, dict) and doc.get("kind") == "SpinApp"]
    if len(spinapps) != 1 or spinapps[0].get("spec", {}).get("image") != agent or not pinned(agent):
        raise ValueError("rendered SpinApp does not use the requested pinned agent image")
    inspect(documents, pull_secret)
    inspect(executor)
    spec = spinapps[0]["spec"]
    if spec.get("executor") != "containerd-shim-spin":
        raise ValueError("SpinApp executor must be containerd-shim-spin")
    if spec.get("imagePullSecrets", []) != ([{"name": pull_secret}] if pull_secret else []) or CLOUD.search(rendered):
        raise ValueError("portable SpinApp contains a pull secret or cloud-specific configuration")
    if (executor.get("kind") != "SpinAppExecutor"
            or executor.get("metadata", {}).get("name") != spec.get("executor")
            or executor.get("spec", {}).get("createDeployment") is not True
            or executor.get("spec", {}).get("deploymentConfig", {}).get("runtimeClassName") != "wasmtime-spin-v2"):
        raise ValueError("SpinApp executor must select RuntimeClass wasmtime-spin-v2")


def verify_workloads(rendered, agent):
    documents = [doc for doc in yaml.safe_load_all(rendered) if doc]
    inspect(documents)
    if len(documents) != 2 or {doc.get("metadata", {}).get("name") for doc in documents} != {"coordinator", "researcher"}:
        raise ValueError("expected coordinator and researcher WasmAgents")
    for doc in documents:
        name = doc["metadata"]["name"]
        if doc.get("kind") != "WasmAgent" or doc.get("spec", {}).get("image") != agent \
                or doc["spec"].get("serviceName") != name or not pinned(agent):
            raise ValueError("WasmAgent image or service differs from requested workload")


def verify_live_workloads(kubectl, namespace, env, agent, executor, runtime_config, controller_name, controller_image):
    pull_secret = env.get("AGENT_IMAGE_PULL_SECRET", "")
    inspect(pull_secret)
    deployment = json.loads(run([kubectl, "-n", namespace, "get", "deployment", controller_name, "-o", "json"], env))
    inspect(deployment, pull_secret)
    pod = deployment["spec"]["template"]["spec"]
    containers = [item for item in pod.get("containers", []) if item.get("name") == "controller"]
    if len(containers) != 1 or containers[0].get("image") != controller_image:
        raise ValueError("live controller Deployment image differs from requested digest")
    container = containers[0]
    if container.get("command") or container.get("args") or container.get("envFrom"):
        raise ValueError("live controller command, args or envFrom override runtime configuration")
    entries = container.get("env", [])
    names = [entry.get("name") for entry in entries]
    if len(names) != len(set(names)):
        raise ValueError("duplicate live controller environment variables")
    config = {entry.get("name"): entry.get("value", "") for entry in entries}
    expected = {**runtime_config, "AGENT_IMAGE_PULL_SECRET": pull_secret}
    if any(config.get(name) != expected.get(name) for name in
           ("AGENT_NAMESPACE", "AGENT_SERVICE_ACCOUNT", "AGENT_IMAGE_PULL_SECRET", "CAPABILITY_GATEWAY_URL")) \
            or any(name in config for name in ("AGENT_IMAGE", "SPIN_EXECUTOR", "SPIN_RUNTIME_CLASS")):
        raise ValueError("live controller agent runtime configuration does not match rendered configuration")
    workloads = []
    for name in ("coordinator", "researcher"):
        workload = json.loads(run([kubectl, "-n", namespace, "get", "wasmagent", name, "-o", "json"], env))
        workloads.append(workload)
        runtime = workload.get("status", {}).get("runtimeServiceName")
        if not isinstance(runtime, str) or not runtime:
            raise ValueError(f"{name} has no reconciled runtime service")
        spinapp = json.loads(run([kubectl, "-n", namespace, "get", "spinapp", runtime, "-o", "json"], env))
        verify_agent(yaml.safe_dump(spinapp), agent, executor, pull_secret)
        spec = spinapp["spec"]
        if spec.get("serviceAccountName") != expected["AGENT_SERVICE_ACCOUNT"] \
                or spec.get("variables") != [{"name": "gateway_url", "value": expected["CAPABILITY_GATEWAY_URL"]}]:
            raise ValueError(f"{name} SpinApp does not match controller runtime configuration")
    verify_workloads(yaml.safe_dump_all(workloads), agent)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--controller-image", required=True)
    parser.add_argument("--agent-image", required=True)
    parser.add_argument("--postgres-image", default=POSTGRES)
    parser.add_argument("--api-cidrs", help="comma-separated non-loopback IPv4 /32 or IPv6 /128 CIDRs; overrides discovery")
    parser.add_argument("--api-ports", default="443", help="offline render TCP ports (default: 443)")
    parser.add_argument("--kubeconfig", type=Path)
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--dry-run", action="store_true", help="server-side dry-run rendered resources")
    mode.add_argument("--smoke", action="store_true", help="deploy and run destructive conformance gates")
    args = parser.parse_args()
    try:
        for image in (args.controller_image, args.agent_image, args.postgres_image):
            if not pinned(image) or CLOUD.search(image):
                raise ValueError(f"portable image must be non-cloud-specific and digest pinned: {image!r}")
        if (args.dry_run or args.smoke) and not args.kubeconfig:
            raise ValueError("--dry-run and --smoke require --kubeconfig")
        env = os.environ.copy()
        env["CLUSTER_PROVIDER"] = "generic"
        env["SKIP_AKS_GET_CREDENTIALS"] = "true"
        executor_file = (ROOT / "config/spinkube/shim-executor.yaml").read_bytes()
        if hashlib.sha256(executor_file).hexdigest() != EXECUTOR_SHA256:
            raise ValueError("SpinApp executor manifest checksum mismatch")
        executor = yaml.safe_load(executor_file)
        agent_env = {**env, "AGENT_IMAGE": args.agent_image, "AGENT_IMAGE_PULL_SECRET": ""}
        agent_rendered = run([str(ROOT / "scripts/deploy-poc.sh"), "--render-direct-gate"], agent_env)
        verify_agent(agent_rendered, args.agent_image, executor)
        workload_rendered = run([str(ROOT / "scripts/deploy-poc.sh"), "--render-agents"], agent_env)
        verify_workloads(workload_rendered, args.agent_image)
        if args.kubeconfig:
            env["KUBECONFIG"] = str(args.kubeconfig.resolve())
            kubectl = env.get("KUBECTL", "kubectl")
            server = run([kubectl, "config", "view", "--minify", "-o", "jsonpath={.clusters[0].cluster.server}"], env).strip()
            discovered = json.loads(run([sys.executable, "-B", str(ROOT / "scripts/portable-k8s-api.py"),
                                        "--kubectl", kubectl, "--server", server, "--cidrs", args.api_cidrs or ""], env))
            cidrs = validate_cidrs(discovered["cidrs"])
            ports = discovered["ports"]
            run([kubectl, "get", "runtimeclass", "wasmtime-spin-v2"], env)
            live_executor = json.loads(run([kubectl, "-n", env.get("NAMESPACE", "wasmagenthq-system"),
                                            "get", "spinappexecutor", "containerd-shim-spin", "-o", "json"], env))
            verify_agent(agent_rendered, args.agent_image, live_executor)
        else:
            cidrs = validate_cidrs([part.strip() for part in args.api_cidrs.split(",")] if args.api_cidrs else [])
            ports = sorted(set(int(port) for port in args.api_ports.split(",")))
        if not ports or any(not isinstance(port, int) or isinstance(port, bool) or not 1 <= port <= 65535 for port in ports):
            raise ValueError("API ports must be valid TCP ports")
        repository, digest = args.controller_image.rsplit("@", 1)
        helm = env.get("HELM", "helm")
        command = [helm, "template", env.get("RELEASE_NAME", "wasmagenthq"), str(ROOT / "charts/wasmagenthq"),
                   "--namespace", env.get("NAMESPACE", "wasmagenthq-system"),
                   "--set-string", f"controller.image.repository={repository}",
                   "--set-string", f"controller.image.digest={digest}",
                   "--set-string", f"postgresql.image={args.postgres_image}",
                   "--set-json", "imagePullSecrets=[]",
                   "--set-json", "postgresql.storageClassName=\"\"",
                   "--set-json", f"networkPolicy.kubernetesApiCidrs={json.dumps(cidrs)}",
                   "--set-json", f"networkPolicy.kubernetesApiPorts={json.dumps(ports)}"]
        rendered = run(command, env)
        runtime_config = verify_render(rendered, cidrs, ports, args.controller_image, args.postgres_image)
        print(f"portable render verified: API CIDRs {', '.join(cidrs)}, TCP ports {ports}", flush=True)
        if args.dry_run:
            run([env.get("KUBECTL", "kubectl"), "apply", "--server-side", "--dry-run=server", "-f", "-"], env, rendered)
            print("server-side dry-run passed")
        if args.smoke:
            with tempfile.TemporaryDirectory(prefix="portable-k8s-") as directory:
                image_env = Path(directory) / "images.env"
                gate_env = Path(directory) / "gates.env"
                image_env.write_text(f"CONTROLLER_IMAGE={shlex.quote(args.controller_image)}\nAGENT_IMAGE={shlex.quote(args.agent_image)}\n", encoding="utf-8")
                env.update({"IMAGE_ENV": str(image_env), "DEPLOYMENT_GATE_ENV": str(gate_env),
                            "POSTGRES_IMAGE": args.postgres_image, "KUBERNETES_API_CIDRS": ",".join(cidrs)})
                env.setdefault("AGENT_IMAGE_PULL_SECRET", "")
                run([str(ROOT / "scripts/deploy-poc.sh")], env)
                kubectl = env.get("KUBECTL", "kubectl")
                namespace = env.get("NAMESPACE", "wasmagenthq-system")
                controller_name = next(doc["metadata"]["name"] for doc in yaml.safe_load_all(rendered)
                                       if doc and doc.get("kind") == "Deployment"
                                       and doc.get("metadata", {}).get("labels", {}).get("app.kubernetes.io/component") == "control-plane")
                verify_live_workloads(kubectl, namespace, env, args.agent_image, live_executor,
                                      runtime_config, controller_name, args.controller_image)
                output = run(["bash", "-c", 'set -a; source "$1"; exec "$2"', "portable-conformance",
                              str(gate_env), str(ROOT / "scripts/conformance.sh")], env)
                if "CONFORMANCE PASS" not in output:
                    raise ValueError("conformance did not report CONFORMANCE PASS")
                print(output, end="")
        return 0
    except (ValueError, KeyError, TypeError, OSError, yaml.YAMLError) as error:
        print(f"portable verification failed: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
