#!/usr/bin/env python3
"""Capacity-neutral post-Helm direct-gate Service/NetworkPolicy proof."""
from __future__ import annotations

import base64
import binascii
import ipaddress
import json
import os
import re
import signal
import subprocess
import sys
import tempfile
import time
import tomllib
import uuid
from dataclasses import dataclass
from pathlib import Path
from typing import Any, NoReturn

KUBECTL = os.environ.get("KUBECTL", "kubectl")
NAMESPACE = os.environ.get("NAMESPACE", "wasmagenthq-system")
RELEASE_NAME = os.environ.get("RELEASE_NAME", "wasmagenthq")
EXPECTED_IMAGE = os.environ.get("EXPECTED_AGENT_IMAGE", "")
SOURCE_APP = os.environ.get("EXPECTED_SOURCE_APP", "")
CURL_IMAGE = os.environ.get("CURL_IMAGE", "")
TIMEOUT = float(os.environ.get("DIRECT_GATE_NETWORK_TIMEOUT_SECONDS", "120"))
POLL = float(os.environ.get("DIRECT_GATE_NETWORK_POLL_SECONDS", "2"))
LABEL = "wasmagenthq.io/direct-gate-client"
LABEL_PATH = "/metadata/labels/wasmagenthq.io~1direct-gate-client"
RUNTIME_CLASS = "wasmtime-spin-v2"


class GateError(RuntimeError):
    pass


@dataclass(frozen=True)
class Identity:
    name: str
    uid: str
    labels: dict[str, str]


@dataclass(frozen=True)
class Snapshot:
    source: Identity
    target: Identity
    source_deployment_uid: str
    source_replicaset_uid: str
    target_deployment_uid: str
    target_replicaset_uid: str
    service_uid: str
    service_ip: str
    endpoint_slice_uids: tuple[str, ...]
    policy_fingerprint: tuple[tuple[str, str, str], ...]


def fail(message: str) -> NoReturn:
    raise GateError(message)


def kubectl(*args: str, check: bool = True) -> subprocess.CompletedProcess[str]:
    result = subprocess.run(
        [KUBECTL, "-n", NAMESPACE, *args],
        text=True,
        capture_output=True,
    )
    if check and result.returncode:
        detail = result.stderr.strip() or result.stdout.strip() or f"exit {result.returncode}"
        fail(f"kubectl {' '.join(args[:3])} failed: {detail}")
    return result


def get_json(*args: str) -> dict[str, Any]:
    result = kubectl(*args, "-o", "json")
    try:
        value = json.loads(result.stdout)
    except json.JSONDecodeError as error:
        fail(f"kubectl {' '.join(args)} returned invalid JSON: {error}")
    if not isinstance(value, dict):
        fail(f"kubectl {' '.join(args)} did not return an object")
    return value


def metadata_uid(value: dict[str, Any], description: str) -> str:
    uid = value.get("metadata", {}).get("uid")
    if not isinstance(uid, str) or not uid:
        fail(f"{description} has no UID")
    return uid


def ready(pod: dict[str, Any]) -> bool:
    return any(
        condition.get("type") == "Ready" and condition.get("status") == "True"
        for condition in pod.get("status", {}).get("conditions", [])
    )


def controller_owner(metadata: dict[str, Any], kind: str) -> dict[str, Any]:
    matches = [
        owner
        for owner in metadata.get("ownerReferences", [])
        if owner.get("kind") == kind and owner.get("controller") is True
    ]
    if len(matches) != 1 or not matches[0].get("uid"):
        fail(f"{metadata.get('name', 'resource')} must have exactly one {kind} controller UID")
    return matches[0]


def selector_matches(selector: dict[str, Any], labels: dict[str, str]) -> bool:
    if any(labels.get(key) != value for key, value in selector.get("matchLabels", {}).items()):
        return False
    for expression in selector.get("matchExpressions", []):
        key = expression.get("key")
        operator = expression.get("operator")
        values = expression.get("values", [])
        if operator == "Exists":
            match = key in labels
        elif operator == "DoesNotExist":
            match = key not in labels
        elif operator == "In":
            match = labels.get(key) in values
        elif operator == "NotIn":
            match = key in labels and labels.get(key) not in values
        else:
            fail(f"NetworkPolicy uses unsupported selector operator {operator!r}")
        if not match:
            return False
    return True


def port_allows_80(rule: dict[str, Any]) -> bool:
    ports = rule.get("ports")
    if not ports:
        return True
    for port in ports:
        if port.get("protocol", "TCP") != "TCP":
            continue
        value = port.get("port")
        if value in (80, "80"):
            return True
        if isinstance(value, int):
            end_port = port.get("endPort", value)
            if isinstance(end_port, int) and value <= 80 <= end_port:
                return True
        elif isinstance(value, str):
            # A named TCP port can resolve to the target's port 80. Treat it as
            # potentially permissive instead of claiming a false negative.
            return True
    return False


def peer_matches(
    peer: dict[str, Any], pod_labels: dict[str, str], pod_ip: str
) -> bool:
    if not peer:
        return True
    if "ipBlock" in peer:
        block = peer["ipBlock"]
        try:
            address = ipaddress.ip_address(pod_ip)
            network = ipaddress.ip_network(block.get("cidr", ""), strict=False)
            excluded = any(
                address in ipaddress.ip_network(cidr, strict=False)
                for cidr in block.get("except", [])
            )
            return address in network and not excluded
        except ValueError:
            fail("NetworkPolicy contains an invalid ipBlock")
    namespace_selector = peer.get("namespaceSelector")
    if namespace_selector is not None and not selector_matches(
        namespace_selector, {"kubernetes.io/metadata.name": NAMESPACE}
    ):
        return False
    pod_selector = peer.get("podSelector")
    if pod_selector is not None and not selector_matches(pod_selector, pod_labels):
        return False
    return namespace_selector is not None or pod_selector is not None


def rule_allows(
    rule: dict[str, Any], peer_key: str, peer_labels: dict[str, str], peer_ip: str
) -> bool:
    if not port_allows_80(rule):
        return False
    peers = rule.get(peer_key)
    return not peers or any(peer_matches(peer, peer_labels, peer_ip) for peer in peers)


def expected_policies() -> dict[str, dict[str, Any]]:
    prefix = f"{RELEASE_NAME}-wasmagenthq-"
    return {
        prefix + "default-deny": {
            "podSelector": {},
            "policyTypes": ["Ingress", "Egress"],
        },
        prefix + "dns-egress": {
            "podSelector": {},
            "policyTypes": ["Egress"],
            "egress": [{
                "to": [{
                    "namespaceSelector": {"matchLabels": {
                        "kubernetes.io/metadata.name": "kube-system"
                    }},
                    "podSelector": {"matchLabels": {"k8s-app": "kube-dns"}},
                }],
                "ports": [
                    {"protocol": "UDP", "port": 53},
                    {"protocol": "TCP", "port": 53},
                ],
            }],
        },
        prefix + "direct-gate-client-egress": {
            "podSelector": {"matchLabels": {LABEL: "true"}},
            "policyTypes": ["Egress"],
            "egress": [{
                "to": [{"podSelector": {"matchLabels": {
                    "core.spinkube.dev/app-name": "direct-spin-gate"
                }}}],
                "ports": [{"protocol": "TCP", "port": 80}],
            }],
        },
        prefix + "direct-gate-client-ingress": {
            "podSelector": {"matchLabels": {
                "core.spinkube.dev/app-name": "direct-spin-gate"
            }},
            "policyTypes": ["Ingress"],
            "ingress": [{
                "from": [{"podSelector": {"matchLabels": {LABEL: "true"}}}],
                "ports": [{"protocol": "TCP", "port": 80}],
            }],
        },
    }


def validate_policies(
    document: dict[str, Any], source: dict[str, Any], target: dict[str, Any], service_ip: str
) -> tuple[tuple[str, str, str], ...]:
    policies = document.get("items")
    if not isinstance(policies, list):
        fail("NetworkPolicy list has no items")
    expected = expected_policies()
    seen: set[str] = set()
    fingerprint: list[tuple[str, str, str]] = []
    source_labels = dict(source.get("metadata", {}).get("labels", {}))
    source_labels[LABEL] = "true"
    target_labels = target.get("metadata", {}).get("labels", {})
    source_ip = source.get("status", {}).get("podIP", "")
    target_ip = target.get("status", {}).get("podIP", "")
    for policy in policies:
        metadata = policy.get("metadata", {})
        name = metadata.get("name")
        uid = metadata.get("uid")
        spec = policy.get("spec")
        if not isinstance(name, str) or not isinstance(uid, str) or not uid or not isinstance(spec, dict):
            fail("NetworkPolicy has no stable name, UID, or spec")
        fingerprint.append((name, uid, json.dumps(spec, sort_keys=True, separators=(",", ":"))))
        if name in expected:
            if name in seen or spec != expected[name]:
                fail(f"NetworkPolicy {name} does not match the expected chart spec")
            seen.add(name)
            continue

        selected_source = selector_matches(spec.get("podSelector", {}), source_labels)
        selected_target = selector_matches(spec.get("podSelector", {}), target_labels)
        if selected_source and ("Egress" in spec.get("policyTypes", []) or "egress" in spec):
            if any(
                rule_allows(rule, "to", target_labels, target_ip)
                or rule_allows(rule, "to", target_labels, service_ip)
                for rule in spec.get("egress", [])
            ):
                fail(f"additional NetworkPolicy {name} could independently permit source-to-target egress")
        if selected_target and ("Ingress" in spec.get("policyTypes", []) or "ingress" in spec):
            if any(rule_allows(rule, "from", source_labels, source_ip)
                   for rule in spec.get("ingress", [])):
                fail(f"additional NetworkPolicy {name} could independently permit source-to-target ingress")
    missing = sorted(set(expected) - seen)
    if missing:
        fail(f"missing expected chart NetworkPolicies: {missing}")
    return tuple(sorted(fingerprint))


def validate_deployment_chain(
    deployment: dict[str, Any], replica_sets: list[dict[str, Any]], pod: dict[str, Any], description: str
) -> tuple[str, str]:
    deployment_uid = metadata_uid(deployment, f"{description} Deployment")
    metadata = deployment.get("metadata", {})
    revision = metadata.get("annotations", {}).get("deployment.kubernetes.io/revision")
    generation = metadata.get("generation")
    status = deployment.get("status", {})
    if not revision or not isinstance(generation, int):
        fail(f"{description} Deployment has no current revision/generation")
    if status.get("observedGeneration") != generation:
        fail(f"{description} Deployment status has not observed its current generation")
    for count in ("readyReplicas", "updatedReplicas", "availableReplicas"):
        if status.get(count) != 1:
            fail(f"{description} Deployment {count} is not exactly one")
    current = []
    for replica_set in replica_sets:
        rs_metadata = replica_set.get("metadata", {})
        try:
            owner = controller_owner(rs_metadata, "Deployment")
        except GateError:
            continue
        if (
            owner.get("uid") == deployment_uid
            and rs_metadata.get("annotations", {}).get("deployment.kubernetes.io/revision") == revision
        ):
            current.append(replica_set)
    if len(current) != 1:
        fail(f"{description} Deployment does not have exactly one current ReplicaSet")
    rs_uid = metadata_uid(current[0], f"{description} ReplicaSet")
    pod_owner = controller_owner(pod.get("metadata", {}), "ReplicaSet")
    if pod_owner.get("uid") != rs_uid:
        fail(f"{description} Pod is not owned by the current ReplicaSet")
    return deployment_uid, rs_uid


def validate_pod(pod: dict[str, Any], description: str) -> Identity:
    metadata = pod.get("metadata", {})
    name = metadata.get("name")
    uid = metadata.get("uid")
    labels = metadata.get("labels", {})
    if not isinstance(name, str) or not name or not isinstance(uid, str) or not uid:
        fail(f"{description} Pod has no stable name/UID")
    if metadata.get("namespace") != NAMESPACE:
        fail(f"{description} Pod is not in the expected namespace")
    if metadata.get("deletionTimestamp"):
        fail(f"{description} Pod is terminating")
    if pod.get("status", {}).get("phase") != "Running" or not ready(pod):
        fail(f"{description} Pod is not Running and Ready")
    spec = pod.get("spec", {})
    if spec.get("hostNetwork", False):
        fail(f"{description} Pod hostNetwork bypasses NetworkPolicy")
    if spec.get("runtimeClassName") != RUNTIME_CLASS:
        fail(f"{description} Pod does not use {RUNTIME_CLASS}")
    if [container.get("image") for container in spec.get("containers", [])] != [EXPECTED_IMAGE]:
        fail(f"{description} Pod does not use the exact expected agent image")
    return Identity(name, uid, dict(labels))


def validate_source_has_no_credentials(source: dict[str, Any]) -> None:
    spec = source.get("spec", {})
    if spec.get("automountServiceAccountToken") is True:
        fail("coordinator source Pod explicitly automounts a service-account token")
    forbidden_name = re.compile(
        r"(?:API_?KEY|TOKEN|SECRET|PASSWORD|AZURE|AWS_|GOOGLE_|OPENAI|ANTHROPIC)", re.I
    )
    for group in ("containers", "initContainers", "ephemeralContainers"):
        for container in spec.get(group, []):
            if container.get("envFrom"):
                fail("coordinator source Pod uses envFrom and cannot prove credential absence")
            for variable in container.get("env", []):
                if forbidden_name.search(str(variable.get("name", ""))):
                    fail(f"coordinator source Pod has credential-like environment variable {variable.get('name')}")
                value_from = variable.get("valueFrom", {})
                if "secretKeyRef" in value_from:
                    fail("coordinator source Pod mounts a secret environment value")
    expected_env = {
        "SPIN_VARIABLE_GATEWAY_URL": f"http://{RELEASE_NAME}-wasmagenthq-controller:8080",
        "SPIN_HTTP_LISTEN_ADDR": "0.0.0.0:80",
    }
    for index, container in enumerate(spec.get("containers", [])):
        variables = container.get("env", [])
        observed = {variable.get("name"): variable.get("value") for variable in variables}
        if index != 0 or len(variables) != len(expected_env) or observed != expected_env:
            fail("coordinator source Pod has an unapproved environment variable")
        if any("valueFrom" in variable for variable in variables):
            fail("coordinator source Pod has an unapproved environment source")
    for group in ("initContainers", "ephemeralContainers"):
        if any(container.get("env") for container in spec.get(group, [])):
            fail("coordinator source Pod has an unapproved environment variable")
    expected_mounts = {
        "spin-runtime-config": "/runtime-config.toml",
        "spin-ca": "/etc/ssl/certs/ca-certificates.crt",
    }
    observed_platform_volumes: set[str] = set()
    for volume in spec.get("volumes", []):
        if "secret" not in volume and "projected" not in volume:
            continue
        name = volume.get("name")
        if "projected" in volume or name not in expected_mounts or name in observed_platform_volumes:
            fail("coordinator source Pod has an unapproved credential volume")
        observed_platform_volumes.add(name)
        secret_name = volume["secret"].get("secretName")
        if name == "spin-ca":
            expected_key = "ca-certificates.crt"
            if secret_name != "spin-ca":
                fail("coordinator source Pod has an unapproved credential volume")
        else:
            expected_key = "runtime-config.toml"
            if not isinstance(secret_name, str) or not re.fullmatch(
                re.escape(SOURCE_APP) + r"-[0-9a-f]{8}", secret_name
            ):
                fail("coordinator source Pod has an unapproved credential volume")
        secret = get_json("get", "secret", secret_name)
        metadata_uid(secret, "coordinator platform Secret")
        encoded = secret.get("data", {})
        if set(encoded) != {expected_key}:
            fail("coordinator platform Secret contains unapproved keys")
        try:
            content = base64.b64decode(encoded[expected_key], validate=True)
            if name == "spin-runtime-config":
                config = tomllib.loads(content.decode("utf-8"))
                if config != {"config_provider": [{"type": "env", "prefix": "SPIN_VARIABLE_"}]}:
                    fail("coordinator runtime configuration contains an unapproved provider")
            elif (
                content.count(b"-----BEGIN CERTIFICATE-----") == 0
                or content.count(b"-----BEGIN CERTIFICATE-----") != content.count(b"-----END CERTIFICATE-----")
                or b"PRIVATE KEY" in content
            ):
                fail("coordinator CA bundle is not certificate-only")
        except (binascii.Error, UnicodeDecodeError, tomllib.TOMLDecodeError, TypeError):
            fail("coordinator platform Secret data is invalid")
    for container in spec.get("containers", []) + spec.get("initContainers", []) + spec.get("ephemeralContainers", []):
        mounts = {mount.get("name"): mount.get("mountPath") for mount in container.get("volumeMounts", [])}
        for name in observed_platform_volumes:
            if name in mounts and mounts[name] != expected_mounts[name]:
                fail("coordinator platform Secret has an unexpected mount path")
    service_account_name = spec.get("serviceAccountName")
    if not service_account_name:
        fail("coordinator source Pod has no explicit service account")
    service_account = get_json("get", "serviceaccount", service_account_name)
    metadata_uid(service_account, "coordinator source ServiceAccount")
    if service_account.get("automountServiceAccountToken") is not False:
        fail("coordinator source ServiceAccount does not disable token automount")


def capture_snapshot(allow_source_label: bool) -> Snapshot:
    service = get_json("get", "service", "direct-spin-gate")
    service_uid = metadata_uid(service, "direct gate Service")
    service_spec = service.get("spec", {})
    service_ip = service_spec.get("clusterIP")
    if service_spec.get("type", "ClusterIP") != "ClusterIP" or not isinstance(service_ip, str):
        fail("direct gate Service is not a ClusterIP Service")
    try:
        if not ipaddress.ip_address(service_ip).is_private:
            fail("direct gate Service ClusterIP is not private")
    except ValueError:
        fail("direct gate Service has an invalid ClusterIP")
    if service_spec.get("clusterIPs") != [service_ip]:
        fail("direct gate Service must have exactly one ClusterIP")
    if service_spec.get("selector") != {"core.spinkube.dev/app.direct-spin-gate.status": "ready"}:
        fail("direct gate Service selector is not the observed operator ready label")
    ports = service_spec.get("ports", [])
    if len(ports) != 1 or ports[0].get("protocol", "TCP") != "TCP" or ports[0].get("port") != 80:
        fail("direct gate Service must expose exactly TCP port 80")

    endpoints = get_json(
        "get", "endpointslice", "-l", "kubernetes.io/service-name=direct-spin-gate"
    )
    ready_endpoints: list[tuple[dict[str, Any], dict[str, Any]]] = []
    slice_uids = []
    for endpoint_slice in endpoints.get("items", []):
        slice_uids.append(metadata_uid(endpoint_slice, "direct gate EndpointSlice"))
        endpoint_ports = endpoint_slice.get("ports", [])
        if len(endpoint_ports) != 1 or endpoint_ports[0].get("port") != 80:
            fail("direct gate EndpointSlice does not expose exactly port 80")
        for endpoint in endpoint_slice.get("endpoints", []):
            conditions = endpoint.get("conditions", {})
            if conditions.get("ready") is True:
                if conditions.get("terminating") is True or conditions.get("serving") is False:
                    fail("direct gate ready endpoint is not serving/non-terminating")
                ready_endpoints.append((endpoint_slice, endpoint))
    if len(ready_endpoints) != 1:
        fail(f"direct gate Service must have exactly one ready endpoint; found {len(ready_endpoints)}")
    endpoint = ready_endpoints[0][1]
    target_ref = endpoint.get("targetRef", {})
    if target_ref.get("kind") != "Pod" or target_ref.get("namespace") != NAMESPACE:
        fail("direct gate endpoint target is not a Pod in the expected namespace")

    pods_document = get_json("get", "pods")
    pods = pods_document.get("items", [])
    target_matches = [pod for pod in pods if pod.get("metadata", {}).get("uid") == target_ref.get("uid")]
    if len(target_matches) != 1:
        fail("direct gate endpoint target Pod UID was not found exactly once")
    target_pod = target_matches[0]
    target = validate_pod(target_pod, "direct gate target")
    if target.name != target_ref.get("name"):
        fail("direct gate endpoint target name/UID do not match")
    addresses = endpoint.get("addresses", [])
    if addresses != [target_pod.get("status", {}).get("podIP")]:
        fail("direct gate endpoint address does not match the target Pod IP")
    if target.labels.get("core.spinkube.dev/app-name") != "direct-spin-gate":
        fail("direct gate target Pod lacks the exact policy identity")

    source_matches = [
        pod for pod in pods
        if pod.get("metadata", {}).get("labels", {}).get("core.spinkube.dev/app-name") == SOURCE_APP
    ]
    if len(source_matches) != 1:
        fail(f"expected exactly one coordinator source Pod; found {len(source_matches)}")
    source_pod = source_matches[0]
    source = validate_pod(source_pod, "coordinator source")
    if source.uid == target.uid:
        fail("coordinator source and direct gate target must have different Pod UIDs")
    label_value = source.labels.get(LABEL)
    if allow_source_label:
        if label_value != "true":
            fail("coordinator source temporary direct-gate label is not present")
    elif label_value is not None:
        fail("coordinator source carries a stale direct-gate-client label")
    validate_source_has_no_credentials(source_pod)

    replica_sets = get_json("get", "replicaset").get("items", [])
    target_deployment = get_json("get", "deployment", "direct-spin-gate")
    source_deployment = get_json("get", "deployment", SOURCE_APP)
    target_deployment_uid, target_rs_uid = validate_deployment_chain(
        target_deployment, replica_sets, target_pod, "direct gate target"
    )
    source_deployment_uid, source_rs_uid = validate_deployment_chain(
        source_deployment, replica_sets, source_pod, "coordinator source"
    )

    policies = get_json("get", "networkpolicies")
    policy_fingerprint = validate_policies(policies, source_pod, target_pod, service_ip)
    return Snapshot(
        source=source,
        target=target,
        source_deployment_uid=source_deployment_uid,
        source_replicaset_uid=source_rs_uid,
        target_deployment_uid=target_deployment_uid,
        target_replicaset_uid=target_rs_uid,
        service_uid=service_uid,
        service_ip=service_ip,
        endpoint_slice_uids=tuple(sorted(slice_uids)),
        policy_fingerprint=policy_fingerprint,
    )


def assert_same_infrastructure(before: Snapshot, after: Snapshot, allow_label: bool) -> None:
    fields = (
        "source_deployment_uid", "source_replicaset_uid", "target_deployment_uid",
        "target_replicaset_uid", "service_uid", "service_ip", "endpoint_slice_uids",
        "policy_fingerprint",
    )
    for field in fields:
        if getattr(before, field) != getattr(after, field):
            fail(f"direct-gate proof infrastructure changed during probe: {field}")
    if before.source.name != after.source.name or before.source.uid != after.source.uid:
        fail("coordinator source Pod identity changed during probe")
    if before.target.name != after.target.name or before.target.uid != after.target.uid:
        fail("direct gate target Pod identity changed during probe")
    expected_labels = dict(before.source.labels)
    if allow_label:
        expected_labels[LABEL] = "true"
    if after.source.labels != expected_labels:
        fail("coordinator source labels changed unexpectedly during probe")
    if after.target.labels != before.target.labels:
        fail("direct gate target labels changed during probe")


def patch_label(source: Identity, add: bool) -> None:
    operations: list[dict[str, Any]] = [
        {"op": "test", "path": "/metadata/uid", "value": source.uid},
    ]
    if add:
        operations.append({"op": "add", "path": LABEL_PATH, "value": "true"})
    else:
        operations.extend([
            {"op": "test", "path": LABEL_PATH, "value": "true"},
            {"op": "remove", "path": LABEL_PATH},
        ])
    kubectl(
        "patch", "pod", source.name, "--type=json", "-p",
        json.dumps(operations, separators=(",", ":")),
    )


def verify_source_label(source: Identity, expected: bool) -> None:
    pod = get_json("get", "pod", source.name)
    if pod.get("metadata", {}).get("uid") != source.uid:
        fail("coordinator source Pod UID changed while restoring temporary label")
    observed = pod.get("metadata", {}).get("labels", {}).get(LABEL)
    if expected and observed != "true":
        fail("temporary direct-gate-client label was not applied")
    if not expected and observed is not None:
        fail("temporary direct-gate-client label cleanup could not be verified")


def stale_labeled_source() -> Identity | None:
    """Find only the reserved true-valued label left by an interrupted prior run."""
    pods = get_json("get", "pods").get("items", [])
    matches = [
        pod for pod in pods
        if pod.get("metadata", {}).get("labels", {}).get("core.spinkube.dev/app-name") == SOURCE_APP
    ]
    if len(matches) != 1:
        return None
    metadata = matches[0].get("metadata", {})
    if metadata.get("labels", {}).get(LABEL) != "true":
        return None
    name = metadata.get("name")
    uid = metadata.get("uid")
    if (
        not isinstance(name, str) or not name
        or not isinstance(uid, str) or not uid
        or metadata.get("deletionTimestamp")
    ):
        fail("stale direct-gate-client label is attached to a source without a stable identity")
    return Identity(name, uid, dict(metadata.get("labels", {})))


def restricted_security_context(container: dict[str, Any]) -> bool:
    security = container.get("securityContext", {})
    return (
        security.get("allowPrivilegeEscalation") is False
        and security.get("runAsNonRoot") is True
        and security.get("runAsUser") == 10001
        and security.get("capabilities", {}).get("drop") == ["ALL"]
        and security.get("seccompProfile", {}).get("type") == "RuntimeDefault"
    )


def run_probe(source: Identity, service_ip: str, stage: str) -> None:
    container_name = f"direct-gate-{stage}-{uuid.uuid4().hex[:12]}"
    local_control = (
        "body=$(curl --fail --silent --show-error --max-time 5 "
        "http://127.0.0.1:80/healthz) || exit 41; "
        "test \"$body\" = '{\"status\":\"ok\"}' || exit 42; "
        "printf 'LOCAL_HTTP_OK\\n'; "
    )
    if stage == "allow":
        command = local_control + (
            f"deadline=$(($(date +%s)+60)); while [ \"$(date +%s)\" -le \"$deadline\" ]; do "
            f"body=$(curl --fail --silent --show-error --connect-timeout 2 --max-time 5 "
            f"http://{service_ip}:80/healthz); code=$?; "
            "if [ \"$code\" -eq 0 ] && [ \"$body\" = '{\"status\":\"ok\"}' ]; then "
            "printf 'SERVICE_HTTP_OK\\n'; exit 0; fi; sleep 1; done; exit 43"
        )
    else:
        command = local_control + (
            f"deadline=$(($(date +%s)+60)); denied=0; while [ \"$(date +%s)\" -le \"$deadline\" ]; do "
            f"curl --silent --show-error --connect-timeout 2 --max-time 3 "
            f"http://{service_ip}:80/healthz >/dev/null; code=$?; "
            "printf 'REMOTE_CURL_EXIT=%s\\n' \"$code\"; "
            "case $code in 28) denied=$((denied+1));; 0) denied=0;; 6) exit 46;; *) exit 47;; esac; "
            "if [ \"$denied\" -ge 3 ]; then printf 'DENY_COUNT=3\\nNETWORK_DENY_OK\\n'; exit 0; fi; "
            "sleep 1; done; exit 48"
        )
    with tempfile.TemporaryDirectory(prefix="direct-gate-debug-") as temp:
        profile = Path(temp) / "restricted-user.json"
        profile.write_text(json.dumps({"securityContext": {"runAsUser": 10001}}), encoding="utf-8")
        created = kubectl(
            "debug", source.name,
            "--profile=restricted",
            f"--custom={profile}",
            f"--image={CURL_IMAGE}",
            f"--container={container_name}",
            "--", "sh", "-c", command,
            check=False,
        )
    if created.returncode:
        detail = created.stderr.strip() or created.stdout.strip() or str(created.returncode)
        fail(f"restricted ephemeral curl creation failed; runtime debug unsupported: {detail}")

    deadline = time.monotonic() + TIMEOUT
    final_pod: dict[str, Any] | None = None
    terminated: dict[str, Any] | None = None
    while time.monotonic() <= deadline:
        pod = get_json("get", "pod", source.name)
        metadata = pod.get("metadata", {})
        if metadata.get("uid") != source.uid:
            fail("coordinator source Pod UID changed during ephemeral probe")
        if metadata.get("deletionTimestamp") or pod.get("status", {}).get("phase") != "Running" or not ready(pod):
            fail("coordinator source Pod stopped Running/Ready during ephemeral probe")
        matches = [
            container for container in pod.get("spec", {}).get("ephemeralContainers", [])
            if container.get("name") == container_name
        ]
        if len(matches) != 1:
            fail("ephemeral probe status is unearned: exact spec entry is absent or duplicated")
        if matches[0].get("image") != CURL_IMAGE:
            fail("ephemeral probe does not use the exact pinned curl image")
        if not restricted_security_context(matches[0]):
            fail("ephemeral probe did not retain the restricted security profile")
        statuses = [
            status for status in pod.get("status", {}).get("ephemeralContainerStatuses", [])
            if status.get("name") == container_name
        ]
        if len(statuses) > 1:
            fail("ephemeral probe has duplicate status entries")
        if statuses:
            value = statuses[0].get("state", {}).get("terminated")
            if value is not None:
                final_pod = pod
                terminated = value
                break
        time.sleep(POLL)
    if terminated is None or final_pod is None:
        fail("ephemeral direct-gate probe did not terminate before the bounded deadline")
    started = terminated.get("startedAt")
    finished = terminated.get("finishedAt")
    if not started or not finished or str(started) > str(finished):
        fail("ephemeral probe termination does not have bounded ordered timestamps")
    if terminated.get("exitCode") != 0:
        fail(f"ephemeral direct-gate {stage} probe failed with exit code {terminated.get('exitCode')}")
    logs = kubectl("logs", source.name, "-c", container_name).stdout
    if "LOCAL_HTTP_OK\n" not in logs:
        fail("ephemeral probe source-local HTTP control did not succeed")
    if stage == "allow":
        if "SERVICE_HTTP_OK\n" not in logs:
            fail("labeled coordinator did not earn the exact Service HTTP success")
    else:
        if "REMOTE_CURL_EXIT=6\n" in logs:
            fail("Service denial evidence was a DNS error, not a network-policy timeout")
        if (
            logs.count("REMOTE_CURL_EXIT=28\n") < 1
            or "DENY_COUNT=3\n" not in logs
            or "NETWORK_DENY_OK\n" not in logs
        ):
            fail("unlabeled coordinator did not earn three converged network-policy denials")


def main() -> int:
    if not EXPECTED_IMAGE or not re.fullmatch(r"[^\s@]+@sha256:[0-9a-f]{64}", EXPECTED_IMAGE):
        print("EXPECTED_AGENT_IMAGE must be an exact digest-pinned reference", file=sys.stderr)
        return 2
    if not SOURCE_APP:
        print("EXPECTED_SOURCE_APP is required", file=sys.stderr)
        return 2
    if not re.fullmatch(r"[^\s@]+@sha256:[0-9a-f]{64}", CURL_IMAGE):
        print("CURL_IMAGE must be an exact digest-pinned reference", file=sys.stderr)
        return 2

    cleanup_source: Identity | None = None
    cleanup_required = False
    interrupted = False

    def interrupt(_signum: int, _frame: Any) -> None:
        nonlocal interrupted
        interrupted = True
        raise GateError("direct-gate proof interrupted")

    signal.signal(signal.SIGINT, interrupt)
    signal.signal(signal.SIGTERM, interrupt)

    original_error: BaseException | None = None
    try:
        stale_source = stale_labeled_source()
        if stale_source is not None:
            cleanup_source = stale_source
            cleanup_required = True
            patch_label(stale_source, add=False)
            verify_source_label(stale_source, expected=False)
            cleanup_required = False
        before = capture_snapshot(allow_source_label=False)
        run_probe(before.source, before.service_ip, "pre")
        after_pre = capture_snapshot(allow_source_label=False)
        assert_same_infrastructure(before, after_pre, allow_label=False)

        cleanup_source = before.source
        cleanup_required = True
        patch_label(before.source, add=True)
        verify_source_label(before.source, expected=True)
        labeled = capture_snapshot(allow_source_label=True)
        assert_same_infrastructure(before, labeled, allow_label=True)

        run_probe(before.source, before.service_ip, "allow")
        after_allow = capture_snapshot(allow_source_label=True)
        assert_same_infrastructure(before, after_allow, allow_label=True)

        patch_label(before.source, add=False)
        verify_source_label(before.source, expected=False)
        cleanup_required = False
        run_probe(before.source, before.service_ip, "post")

        final = capture_snapshot(allow_source_label=False)
        assert_same_infrastructure(before, final, allow_label=False)
        print(
            "post-Helm direct-gate Service policy proof: pass "
            f"source={before.source.name}/{before.source.uid} "
            f"target={before.target.name}/{before.target.uid} "
            f"service={before.service_uid}/{before.service_ip} deny=3 allow=exact deny=3"
        )
        return 0
    except BaseException as error:  # cleanup must also run for unexpected parser/subprocess failures
        original_error = error
    finally:
        if cleanup_required and cleanup_source is not None:
            try:
                patch_label(cleanup_source, add=False)
                verify_source_label(cleanup_source, expected=False)
                cleanup_required = False
            except BaseException as cleanup_error:
                print(
                    "RESIDUAL ACCESS INCIDENT: temporary direct-gate-client label cleanup "
                    f"could not be verified for Pod UID {cleanup_source.uid}: {cleanup_error}",
                    file=sys.stderr,
                )
                original_error = GateError("temporary direct-gate label cleanup failed")
    if original_error is not None:
        print(f"direct-gate network proof failed: {original_error}", file=sys.stderr)
    if interrupted:
        return 130
    return 1


if __name__ == "__main__":
    raise SystemExit(main())
