#!/usr/bin/env python3
"""Fail-closed Kubernetes command double for the portable conformance test."""
import json
import os
from pathlib import Path
import re
import sys

root = Path(os.environ["MOCK_ROOT"])
args = sys.argv[1:]
with (root / "conformance-calls.jsonl").open("a", encoding="utf-8") as calls:
    calls.write(json.dumps(args) + "\n")


def fail():
    print(f"unexpected mock Kubernetes command: {args!r}", file=sys.stderr)
    raise SystemExit(91)


def output(value):
    print(value, end="")


def direct_pod():
    pod = {
        "metadata": {"name": "direct-pod", "uid": "pod-uid",
                     "labels": {"core.spinkube.dev/app-name": "direct-spin-gate"}},
        "spec": {"runtimeClassName": "wasmtime-spin-v2",
                 "containers": [{"image": os.environ["MOCK_AGENT"]}]},
        "status": {"phase": "Running", "conditions": [{"type": "Ready", "status": "True"}]},
    }
    probe_file = root / "egress-probe.json"
    if probe_file.exists():
        probe = json.loads(probe_file.read_text(encoding="utf-8"))
        pod["spec"]["ephemeralContainers"] = [probe]
        pod["status"]["ephemeralContainerStatuses"] = [{
            "name": probe["name"], "state": {"terminated": {
                "exitCode": 0, "startedAt": "2026-01-01T00:00:00Z",
                "finishedAt": "2026-01-01T00:00:01Z"}}}]
    return pod


if not (root / "task-created").exists() or not (root / "helm-values.json").exists():
    fail()

# The direct egress script uses global-option ordering different from conformance.sh.
if args[:2] == ["get", "pods"] and args[2:] == [
    "-n", "agents", "-l", "core.spinkube.dev/app-name=direct-spin-gate", "-o", "json"
]:
    output(json.dumps({"items": [direct_pod()]}))
elif args == ["get", "networkpolicies", "-n", "agents", "-o", "json"]:
    output((root / "rendered-policies.json").read_text(encoding="utf-8"))
elif args[:4] == ["debug", "-n", "agents", "direct-pod"]:
    container = next((arg.split("=", 1)[1] for arg in args if arg.startswith("--container=")), "")
    image = next((arg.split("=", 1)[1] for arg in args if arg.startswith("--image=")), "")
    if not container.startswith("direct-egress-") or image != os.environ["CURL_IMAGE"]:
        fail()
    (root / "egress-probe.json").write_text(json.dumps({"name": container, "image": image}), encoding="utf-8")
elif args == ["get", "pod", "-n", "agents", "direct-pod", "-o", "json"]:
    output(json.dumps(direct_pod()))
elif args[:4] == ["logs", "-n", "agents", "direct-pod"] and args[4:5] == ["-c"]:
    probe = json.loads((root / "egress-probe.json").read_text(encoding="utf-8"))
    if args[5:] != [probe["name"]]:
        fail()
    output("INTERNAL_HTTP_OK\ncurl: (28) Connection timed out\nPUBLIC_CURL_EXIT=28\n")
elif args[:2] == ["-n", "agents"]:
    args = args[2:]
    if args[:2] == ["wait", "--for=condition=Ready"] and "pod" in args:
        pass
    elif args[:2] == ["wait", "--for=jsonpath={.status.readyReplicas}=1"] and args[2] in (
        "spinapp/coordinator-runtime", "spinapp/researcher-runtime"
    ):
        pass
    elif args[:2] == ["get", "wasmagent"] and args[2] in ("coordinator", "researcher"):
        if args[3:] == ["-o", "yaml"]:
            output("kind: WasmAgent\n")
        elif args[3:] == ["-o", "jsonpath={.spec.capabilities[*]}"]:
            output("task.delegate" if args[2] == "coordinator" else "model.invoke")
        elif args[2] == "coordinator" and args[3:] == ["-o", "jsonpath={.spec.allowedDelegateAgents[*]}"]:
            output("researcher")
        else:
            fail()
    elif args[:2] == ["get", "spinapp"] and args[2] in ("coordinator-runtime", "researcher-runtime"):
        if args[3:] == ["-o", "yaml"]:
            output("kind: SpinApp\n")
        elif args[3:] == ["-o", "jsonpath={.spec.image}"]:
            output("registry.invalid/agent:latest" if os.environ.get("MOCK_BAD_CONFORMANCE_IMAGE")
                   else os.environ["MOCK_AGENT"])
        else:
            fail()
    elif args == ["get", "spinapps", "-o", 'jsonpath={range .items[*]}{.metadata.name}{"\\t"}{.spec.image}{"\\n"}{end}']:
        output("direct-spin-gate\t" + os.environ["MOCK_AGENT"] + "\ncoordinator-runtime\t"
               + os.environ["MOCK_AGENT"] + "\nresearcher-runtime\t" + os.environ["MOCK_AGENT"] + "\n")
    elif args[:1] == ["get"] and args[2:] == ["-o", "jsonpath={.metadata.uid}"] and args[1] in {
        "spinapp/direct-spin-gate", "wasmagent/coordinator", "wasmagent/researcher",
        "spinapp/coordinator-runtime", "spinapp/researcher-runtime", "agenttask/poc-deployment-gate"
    }:
        resource = args[1]
        output("direct-uid" if resource == "spinapp/direct-spin-gate" else
               "new-task" if resource.startswith("agenttask/") else
               "new-" + resource if resource.startswith("wasmagent/") else "uid-" + resource)
    elif args[:3] == ["get", "agenttask", "poc-deployment-gate"]:
        fields = {"jsonpath={.spec.agentRef.name}": "coordinator",
                  "jsonpath={.spec.agentRef.runtimeRevision}": "a" * 64,
                  "jsonpath={.spec.agentRef.runtimeServiceName}": "coordinator-runtime",
                  "jsonpath={.status.phase}": "Completed", "jsonpath={.status.attempt}": "1"}
        if len(args) != 5 or args[3] != "-o" or args[4] not in fields:
            fail()
        output(fields[args[4]])
    elif args[:3] == ["get", "pod", "-l"] and len(args) == 6 and args[4] == "-o":
        selector, field = args[3], args[5]
        if selector == "core.spinkube.dev/app-name=coordinator-runtime":
            prefix = "coordinator"
        elif selector == "app.kubernetes.io/component=postgresql,app.kubernetes.io/instance=wasmagenthq":
            prefix = "postgres"
        else:
            fail()
        replaced = (root / (prefix + "-deleted")).exists()
        if field == "jsonpath={.items[0].metadata.name}":
            output(prefix + ("-replacement" if replaced else "-pod"))
        elif field == "jsonpath={.items[0].metadata.uid}":
            output(prefix + ("-replacement-uid" if replaced else "-uid"))
        else:
            fail()
    elif args[:2] == ["get", "pod"] and len(args) == 5 and args[3] == "-o":
        name, field = args[2], args[4]
        if name == "coordinator-pod" and field == "json":
            output(json.dumps({"metadata": {"name": name}}))
        elif name == "coordinator-pod" and field == "jsonpath={.metadata.uid}":
            output("coordinator-uid")
        elif name == "postgres-pod" and field == "jsonpath={.metadata.uid}":
            output("postgres-uid")
        elif name == "postgres-pod" and field == "jsonpath={.spec.containers[0].image}":
            output(os.environ["MOCK_POSTGRES"])
        elif name == "postgres-pod" and field == "jsonpath={.spec.volumes[?(@.persistentVolumeClaim)].persistentVolumeClaim.claimName}":
            output("postgres-pvc")
        else:
            fail()
    elif args == ["logs", "coordinator-pod"]:
        output("coordinator ready\n")
    elif args[:2] == ["delete", "pod"] and args[2:] in (
        ["coordinator-pod", "--wait=false"], ["postgres-pod", "--wait=false"]
    ):
        (root / (args[2].split("-")[0] + "-deleted")).touch()
    elif args == ["get", "deployment", "wasmagenthq-wasmagenthq-controller", "-o",
                  "jsonpath={.spec.template.spec.containers[0].image}"]:
        output(os.environ["MOCK_CONTROLLER"])
    elif args[:3] == ["get", "secret", "wasmagenthq-secrets"] and len(args) == 5 and args[3] == "-o":
        if args[4] == "jsonpath={.data.provider-api-key}":
            pass
        elif args[4] in ("jsonpath={.data.postgres-password}", "jsonpath={.data.database-url}",
                         "jsonpath={.data.task-token-secret}"):
            output("c2VjcmV0")
        else:
            fail()
    elif args == ["get", "pvc", "postgres-pvc", "-o", "jsonpath={.metadata.uid}"]:
        output("pvc-uid")
    elif args[:3] == ["exec", "postgres-pod", "--"] and "-c" in args:
        marker = re.search(r"VALUES \('(marker-[^']+)'\)", args[-1])
        if not marker:
            fail()
        (root / "postgres-marker").write_text(marker.group(1), encoding="utf-8")
    elif args[:3] == ["exec", "postgres-replacement", "--"] and "-Atc" in args:
        marker = (root / "postgres-marker").read_text(encoding="utf-8")
        if args[-1] != f"SELECT marker FROM conformance_markers WHERE marker='{marker}'":
            fail()
        output(marker)
    else:
        fail()
else:
    fail()
