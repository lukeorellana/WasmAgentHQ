#!/usr/bin/env bash
set -euo pipefail

KUBECTL="${KUBECTL:-kubectl}"
NAMESPACE="${NAMESPACE:-wasmagenthq-system}"
ARTIFACT_DIR="${ARTIFACT_DIR:-conformance-results}"
REPORT="${REPORT:-${ARTIFACT_DIR}/report.txt}"
CURL_IMAGE="${CURL_IMAGE:-curlimages/curl:8.12.1@sha256:94e9e444bcba979c2ea12e27ae39bee4cd10bc7041a472c4727a558e213744e6}"
[[ "${CURL_IMAGE}" =~ ^[^[:space:]@]+@sha256:[0-9a-f]{64}$ ]] || { echo "CURL_IMAGE is not digest pinned" >&2; exit 1; }
EGRESS_PROBE_TIMEOUT_SECONDS="${EGRESS_PROBE_TIMEOUT_SECONDS:-90}"
EGRESS_PROBE_POLL_SECONDS="${EGRESS_PROBE_POLL_SECONDS:-2}"
: "${EXPECTED_AGENT_IMAGE:?EXPECTED_AGENT_IMAGE is required}"
: "${EXPECTED_DIRECT_RUNTIME_CLASS:=wasmtime-spin-v2}"

mkdir -p "${ARTIFACT_DIR}"
touch "${REPORT}"
fail() { printf 'FAIL: %s\n' "$*" | tee -a "${REPORT}" >&2; exit 1; }
record() { printf '%s\n' "$*" | tee -a "${REPORT}"; }

selector='core.spinkube.dev/app-name=direct-spin-gate'
before_json="${ARTIFACT_DIR}/direct-egress-pod-before.json"
after_json="${ARTIFACT_DIR}/direct-egress-pod-after.json"
"${KUBECTL}" get pods -n "${NAMESPACE}" -l "${selector}" -o json >"${before_json}"
target_identity="$(python3 - "${before_json}" "${EXPECTED_AGENT_IMAGE}" "${EXPECTED_DIRECT_RUNTIME_CLASS}" <<'PY'
import json
import sys

path, expected_image, expected_runtime_class = sys.argv[1:]
items = json.load(open(path, encoding="utf-8"))["items"]
if len(items) != 1:
    print(f"expected exactly one direct egress target Pod, found {len(items)}")
    raise SystemExit(1)
pod = items[0]
name = pod.get("metadata", {}).get("name", "")
uid = pod.get("metadata", {}).get("uid", "")
phase = pod.get("status", {}).get("phase")
ready = any(
    condition.get("type") == "Ready" and condition.get("status") == "True"
    for condition in pod.get("status", {}).get("conditions", [])
)
if not name or not uid:
    print("direct egress target Pod has no stable name/UID identity")
    raise SystemExit(1)
if pod.get("metadata", {}).get("labels", {}).get("core.spinkube.dev/app-name") != "direct-spin-gate":
    print("direct egress target Pod lacks the agent policy label")
    raise SystemExit(1)
if pod.get("metadata", {}).get("deletionTimestamp"):
    print("direct egress target Pod is terminating")
    raise SystemExit(1)
if pod.get("spec", {}).get("hostNetwork", False) is not False:
    print("direct egress target Pod host network bypasses the Pod network policy")
    raise SystemExit(1)
if phase != "Running" or not ready:
    print(f"direct egress target Pod {name} is not Running and Ready (phase={phase or 'unset'}, ready={ready})")
    raise SystemExit(1)
containers = pod.get("spec", {}).get("containers", [])
observed_image = containers[0].get("image") if len(containers) == 1 else None
if observed_image != expected_image:
    print(
        f"direct egress target Pod agent image does not match expected pinned image: "
        f"{observed_image or 'unset'} != {expected_image}"
    )
    raise SystemExit(1)
observed_runtime_class = pod.get("spec", {}).get("runtimeClassName")
if observed_runtime_class != expected_runtime_class:
    print(
        f"direct egress target Pod RuntimeClass does not match expected: "
        f"{observed_runtime_class or 'unset'} != {expected_runtime_class}"
    )
    raise SystemExit(1)
print(name, uid)
PY
)" || fail "${target_identity:-could not validate direct egress target Pod}"
read -r target_pod target_uid <<<"${target_identity}"

policies_json="${ARTIFACT_DIR}/direct-egress-policies.json"
"${KUBECTL}" get networkpolicies -n "${NAMESPACE}" -o json >"${policies_json}" || fail "could not read agent network policy"
if ! python3 - "${before_json}" "${policies_json}" <<'PY'
import json
import os
from pathlib import Path
import sys

pod = json.loads(Path(sys.argv[1]).read_text(encoding="utf-8"))["items"][0]
policies = json.loads(Path(sys.argv[2]).read_text(encoding="utf-8"))["items"]
labels = pod["metadata"]["labels"]
prefix = f"{os.environ.get('RELEASE_NAME', 'wasmagenthq')}-wasmagenthq-"

def selected(selector):
    if any(labels.get(key) != value for key, value in selector.get("matchLabels", {}).items()):
        return False
    for expression in selector.get("matchExpressions", []):
        key, operator, values = expression.get("key"), expression.get("operator"), expression.get("values", [])
        if operator == "Exists": match = key in labels
        elif operator == "DoesNotExist": match = key not in labels
        elif operator == "In": match = labels.get(key) in values
        elif operator == "NotIn": match = labels.get(key) not in values
        else: raise SystemExit(f"agent network policy uses unsupported selector {operator!r}")
        if not match: return False
    return True

expected = {
    prefix + "default-deny": {
        "podSelector": {}, "policyTypes": ["Ingress", "Egress"]
    },
    prefix + "dns-egress": {
        "podSelector": {}, "policyTypes": ["Egress"],
        "egress": [{
            "to": [{"namespaceSelector": {"matchLabels": {"kubernetes.io/metadata.name": "kube-system"}},
                    "podSelector": {"matchLabels": {"k8s-app": "kube-dns"}}}],
            "ports": [{"protocol": "UDP", "port": 53}, {"protocol": "TCP", "port": 53}],
        }],
    },
    prefix + "controller-egress": {
        "podSelector": {"matchExpressions": [{"key": "core.spinkube.dev/app-name", "operator": "Exists"}]},
        "policyTypes": ["Egress"],
        "egress": [{"to": [{"podSelector": {"matchLabels": {"app.kubernetes.io/component": "control-plane"}}}],
                    "ports": [{"protocol": "TCP", "port": 8080}]}],
    },
}
seen = set()
for policy in policies:
    name = policy.get("metadata", {}).get("name")
    spec = policy.get("spec", {})
    if name in expected:
        if name in seen or spec != expected[name] or not selected(spec.get("podSelector", {})):
            raise SystemExit(f"agent network policy {name} does not match the required deny configuration")
        seen.add(name)
    elif ("Egress" in spec.get("policyTypes", []) or spec.get("egress")) and selected(spec.get("podSelector", {})):
        if spec.get("egress"):
            raise SystemExit(f"agent network policy has additional selected egress rule: {name}")
if seen != set(expected):
    raise SystemExit(f"agent network policy missing required rules: {sorted(set(expected) - seen)}")
PY
then
  fail "agent network policy validation failed"
fi

probe_container="direct-egress-$(python3 -c 'import uuid; print(uuid.uuid4().hex[:12])')"
probe_logs="${ARTIFACT_DIR}/${probe_container}.log"
# The inner shell expands code and command substitutions inside the debug container.
# shellcheck disable=SC2016
probe_command='curl --fail --silent --show-error --max-time 5 http://127.0.0.1:80/healthz >/dev/null || exit 31; printf "INTERNAL_HTTP_OK\n"; curl --silent --show-error --connect-timeout 5 --max-time 10 https://example.com >/dev/null; code=$?; printf "PUBLIC_CURL_EXIT=%s\n" "$code"; test "$code" -eq 28'
if ! "${KUBECTL}" debug -n "${NAMESPACE}" "${target_pod}" \
  --profile=baseline --image="${CURL_IMAGE}" --container="${probe_container}" \
  -- sh -c "${probe_command}" >"${ARTIFACT_DIR}/${probe_container}-create.txt" 2>&1; then
  fail "ephemeral direct egress probe creation failed"
fi

probe_status=""
deadline=$((SECONDS + EGRESS_PROBE_TIMEOUT_SECONDS))
while (( SECONDS <= deadline )); do
  probe_json="$("${KUBECTL}" get pod -n "${NAMESPACE}" "${target_pod}" -o json)" || fail "could not read direct egress probe status"
  probe_status="$(python3 -c '
import json, sys
pod=json.load(sys.stdin)
name=sys.argv[1]
for status in pod.get("status", {}).get("ephemeralContainerStatuses", []):
    if status.get("name") == name and "terminated" in status.get("state", {}):
        term=status["state"]["terminated"]
        print(term.get("exitCode", ""))
' "${probe_container}" <<<"${probe_json}")"
  [[ -n "${probe_status}" ]] && break
  sleep "${EGRESS_PROBE_POLL_SECONDS}"
done
[[ -n "${probe_status}" ]] || fail "ephemeral direct egress probe did not terminate"

"${KUBECTL}" logs -n "${NAMESPACE}" "${target_pod}" -c "${probe_container}" >"${probe_logs}" 2>&1 || fail "could not capture ephemeral direct egress probe logs"
"${KUBECTL}" get pods -n "${NAMESPACE}" -l "${selector}" -o json >"${after_json}"
after_policies_json="${ARTIFACT_DIR}/direct-egress-policies-after.json"
"${KUBECTL}" get networkpolicies -n "${NAMESPACE}" -o json >"${after_policies_json}" || fail "could not reread agent network policy"
if ! python3 - "${policies_json}" "${after_policies_json}" <<'PY'
import json
from pathlib import Path
import sys

def rules(path):
    policies = json.loads(Path(path).read_text(encoding="utf-8"))["items"]
    return sorted((policy["metadata"]["name"], json.dumps(policy["spec"], sort_keys=True)) for policy in policies)

if rules(sys.argv[1]) != rules(sys.argv[2]):
    raise SystemExit("agent network policy changed during probe")
PY
then
  fail "agent network policy changed during probe"
fi
probe_state="${ARTIFACT_DIR}/${probe_container}-state.json"
printf '%s' "${probe_json}" >"${probe_state}"
if ! python3 - "${probe_state}" "${after_json}" "${probe_logs}" "${target_pod}" "${target_uid}" "${probe_container}" "${CURL_IMAGE}" "${EXPECTED_AGENT_IMAGE}" <<'PY'
import json
from pathlib import Path
import sys

state_path, after_path, log_path, name, uid, container_name, curl_image, agent_image = sys.argv[1:]
state = json.loads(Path(state_path).read_text(encoding="utf-8"))
after = json.loads(Path(after_path).read_text(encoding="utf-8")).get("items", [])
if len(after) != 1 or after[0].get("metadata", {}).get("uid") != uid:
    raise SystemExit("direct egress target Pod UID changed during probe")
if state.get("metadata", {}).get("uid") != uid or state.get("metadata", {}).get("name") != name:
    raise SystemExit("direct egress probe status belongs to a stale Pod")
for pod in (state, after[0]):
    if pod.get("metadata", {}).get("deletionTimestamp") or pod.get("status", {}).get("phase") != "Running":
        raise SystemExit("direct egress target Pod stopped running during probe")
    if pod.get("spec", {}).get("hostNetwork", False):
        raise SystemExit("direct egress target Pod host network bypasses the Pod network policy")
    if not any(c.get("type") == "Ready" and c.get("status") == "True" for c in pod.get("status", {}).get("conditions", [])):
        raise SystemExit("direct egress target Pod lost Ready condition")
    if pod.get("spec", {}).get("runtimeClassName") != "wasmtime-spin-v2":
        raise SystemExit("direct egress target Pod RuntimeClass changed")
    if [c.get("image") for c in pod.get("spec", {}).get("containers", [])] != [agent_image]:
        raise SystemExit("direct egress target Pod agent image changed")
    if pod.get("metadata", {}).get("labels", {}).get("core.spinkube.dev/app-name") != "direct-spin-gate":
        raise SystemExit("direct egress target Pod lost policy label")
    matches = [c for c in pod.get("spec", {}).get("ephemeralContainers", []) if c.get("name") == container_name]
    if len(matches) != 1 or matches[0].get("image") != curl_image:
        raise SystemExit("ephemeral probe image does not match exact pinned curl image")
matches = [c for c in state.get("status", {}).get("ephemeralContainerStatuses", []) if c.get("name") == container_name]
if len(matches) != 1:
    raise SystemExit("ephemeral direct egress probe has no exact status")
terminated = matches[0].get("state", {}).get("terminated", {})
if not terminated.get("startedAt"):
    raise SystemExit("ephemeral probe terminated status has no startedAt")
if not terminated.get("finishedAt") or terminated.get("exitCode") != 0:
    raise SystemExit("ephemeral probe did not complete its internal and external checks")
logs = Path(log_path).read_text(encoding="utf-8")
if "INTERNAL_HTTP_OK\n" not in logs:
    raise SystemExit("ephemeral probe internal HTTP control did not succeed")
if "curl: (28) Connection timed out" not in logs or "PUBLIC_CURL_EXIT=28\n" not in logs:
    raise SystemExit("ephemeral probe did not demonstrate a public connection timeout")
PY
then
  fail "direct egress probe validation failed"
fi
record "direct egress denial with same-network-namespace local control: pass pod=${target_pod} uid=${target_uid} container=${probe_container}"
record "evidence note: ephemeral containers are immutable after Pod creation; unique probe ${probe_container} remains in Pod spec/status until Pod replacement"
