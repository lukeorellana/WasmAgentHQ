#!/usr/bin/env bash
set -euo pipefail

# Destructive live-cluster proof for issue #3. This script does not provision or
# authenticate to Azure; it uses the caller's current kubectl context.
KUBECTL="${KUBECTL:-kubectl}"
NAMESPACE="${NAMESPACE:-wasmagenthq-system}"
RELEASE_NAME="${RELEASE_NAME:-wasmagenthq}"
CONTROLLER_DEPLOYMENT="${CONTROLLER_DEPLOYMENT:-${RELEASE_NAME}-wasmagenthq-controller}"
ARTIFACT_DIR="${ARTIFACT_DIR:-conformance-results/runtime-recreation}"
: "${CONFIRM_LIVE_AKS:?set CONFIRM_LIVE_AKS=issue-3-runtime-recreation to acknowledge destructive changes}"
[[ "${CONFIRM_LIVE_AKS}" == issue-3-runtime-recreation ]] || { echo "CONFIRM_LIVE_AKS must equal issue-3-runtime-recreation" >&2; exit 1; }
: "${AGENT_IMAGE_A:?AGENT_IMAGE_A must be a functional coordinator/researcher digest}"
: "${AGENT_IMAGE_B:?AGENT_IMAGE_B must be a distinct functional coordinator digest}"
[[ "${AGENT_IMAGE_A}" =~ @sha256:[0-9a-fA-F]{64}$ ]] || { echo "AGENT_IMAGE_A is not digest pinned" >&2; exit 1; }
[[ "${AGENT_IMAGE_B}" =~ @sha256:[0-9a-fA-F]{64}$ ]] || { echo "AGENT_IMAGE_B is not digest pinned" >&2; exit 1; }
[[ "${AGENT_IMAGE_A}" != "${AGENT_IMAGE_B}" ]] || { echo "AGENT_IMAGE_A and AGENT_IMAGE_B must differ" >&2; exit 1; }

mkdir -p "${ARTIFACT_DIR}"
REPORT="${ARTIFACT_DIR}/report.txt"
: >"${REPORT}"
record() { printf '%s\n' "$*" | tee -a "${REPORT}"; }
fail() { record "FAIL: $*" >&2; exit 1; }

original_replicas="$("${KUBECTL}" -n "${NAMESPACE}" get deployment "${CONTROLLER_DEPLOYMENT}" -o jsonpath='{.spec.replicas}')"
[[ "${original_replicas}" =~ ^[1-9][0-9]*$ ]] || fail "controller deployment must start with at least one replica"
restore_controller() {
  "${KUBECTL}" -n "${NAMESPACE}" scale deployment "${CONTROLLER_DEPLOYMENT}" --replicas="${original_replicas}" >/dev/null 2>&1 || true
}
trap restore_controller EXIT

runtime_field() {
  local agent="$1" field="$2"
  "${KUBECTL}" -n "${NAMESPACE}" get wasmagent "${agent}" -o "jsonpath={.status.${field}}"
}
apply_task() {
  local task_name="$1" revision="$2" service="$3" objective="$4"
  cat <<YAML | "${KUBECTL}" apply -f - >/dev/null
apiVersion: agents.wasmagenthq.io/v1alpha1
kind: AgentTask
metadata:
  name: ${task_name}
  namespace: ${NAMESPACE}
spec:
  agentRef:
    name: coordinator
    runtimeRevision: ${revision}
    runtimeServiceName: ${service}
  objective: "${objective}"
YAML
}
psql_query() {
  local sql="$1"
  "${KUBECTL}" -n "${NAMESPACE}" exec "${postgres_pod}" -- \
    psql -U wasmagenthq -d wasmagenthq -At -v ON_ERROR_STOP=1 -c "${sql}"
}
wait_for_sql_row() {
  local sql="$1" deadline=$((SECONDS + 300)) row=""
  while (( SECONDS < deadline )); do
    row="$(psql_query "${sql}")"
    if [[ -n "${row}" ]]; then
      printf '%s' "${row}"
      return 0
    fi
    sleep 2
  done
  return 1
}

for resource in agenttask/issue3-old-a agenttask/issue3-new-b wasmagent/coordinator wasmagent/researcher; do
  "${KUBECTL}" -n "${NAMESPACE}" delete "${resource}" --ignore-not-found --wait=true >/dev/null
done

cat <<YAML | "${KUBECTL}" apply -f - >/dev/null
apiVersion: agents.wasmagenthq.io/v1alpha1
kind: WasmAgent
metadata:
  name: researcher
  namespace: ${NAMESPACE}
spec:
  image: ${AGENT_IMAGE_A}
  serviceName: researcher
  capabilities: [model.invoke]
  allowedDelegateAgents: []
  limits: {maxDurationSeconds: 120, maxChildTasks: 0, maxModelTokens: 4096}
---
apiVersion: agents.wasmagenthq.io/v1alpha1
kind: WasmAgent
metadata:
  name: coordinator
  namespace: ${NAMESPACE}
spec:
  image: ${AGENT_IMAGE_A}
  serviceName: coordinator
  capabilities: [task.delegate]
  allowedDelegateAgents: [researcher]
  limits: {maxDurationSeconds: 300, maxChildTasks: 1, maxModelTokens: 0}
YAML
"${KUBECTL}" -n "${NAMESPACE}" wait --for=jsonpath='{.status.ready}'=true wasmagent/coordinator wasmagent/researcher --timeout=300s >/dev/null
revision_a="$(runtime_field coordinator runtimeRevision)"
service_a="$(runtime_field coordinator runtimeServiceName)"
child_revision="$(runtime_field researcher runtimeRevision)"
child_service="$(runtime_field researcher runtimeServiceName)"
[[ "${revision_a}" =~ ^[0-9a-f]{64}$ && -n "${service_a}" ]] || fail "revision A did not become ready"
[[ "${child_revision}" =~ ^[0-9a-f]{64}$ && -n "${child_service}" ]] || fail "researcher revision did not become ready"
record "captured revision A=${revision_a} service A=${service_a} delegated child=${child_revision}/${child_service}"

# Pause both reconcilers and workers before AgentTask creation. This is the
# critical pre-first-reconcile race from the independent review.
"${KUBECTL}" -n "${NAMESPACE}" scale deployment "${CONTROLLER_DEPLOYMENT}" --replicas=0 >/dev/null
"${KUBECTL}" -n "${NAMESPACE}" rollout status deployment "${CONTROLLER_DEPLOYMENT}" --timeout=180s >/dev/null
"${KUBECTL}" -n "${NAMESPACE}" wait --for=delete pod -l "app.kubernetes.io/component=control-plane,app.kubernetes.io/instance=${RELEASE_NAME}" --timeout=180s >/dev/null || fail "controller pods did not stop before old task creation"
apply_task issue3-old-a "${revision_a}" "${service_a}" "issue3-old-a: delegate research and return the result"
old_uid="$("${KUBECTL}" -n "${NAMESPACE}" get agenttask issue3-old-a -o jsonpath='{.metadata.uid}')"

"${KUBECTL}" -n "${NAMESPACE}" delete wasmagent/coordinator --wait=true >/dev/null
cat <<YAML | "${KUBECTL}" apply -f - >/dev/null
apiVersion: agents.wasmagenthq.io/v1alpha1
kind: WasmAgent
metadata:
  name: coordinator
  namespace: ${NAMESPACE}
spec:
  image: ${AGENT_IMAGE_B}
  serviceName: coordinator
  capabilities: [task.delegate]
  allowedDelegateAgents: [researcher]
  limits: {maxDurationSeconds: 300, maxChildTasks: 1, maxModelTokens: 0}
YAML

resume_time="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
"${KUBECTL}" -n "${NAMESPACE}" scale deployment "${CONTROLLER_DEPLOYMENT}" --replicas="${original_replicas}" >/dev/null
"${KUBECTL}" -n "${NAMESPACE}" rollout status deployment "${CONTROLLER_DEPLOYMENT}" --timeout=300s >/dev/null
"${KUBECTL}" -n "${NAMESPACE}" wait --for=jsonpath='{.status.ready}'=true wasmagent/coordinator --timeout=300s >/dev/null
revision_b="$(runtime_field coordinator runtimeRevision)"
service_b="$(runtime_field coordinator runtimeServiceName)"
[[ "${revision_b}" =~ ^[0-9a-f]{64}$ && -n "${service_b}" ]] || fail "revision B did not become ready"
[[ "${revision_a}" != "${revision_b}" && "${service_a}" != "${service_b}" ]] || fail "recreation did not produce a distinct revision B"

"${KUBECTL}" -n "${NAMESPACE}" wait --for=jsonpath='{.status.phase}'=Completed agenttask/issue3-old-a --timeout=600s >/dev/null
apply_task issue3-new-b "${revision_b}" "${service_b}" "issue3-new-b: delegate research and return the result"
new_uid="$("${KUBECTL}" -n "${NAMESPACE}" get agenttask issue3-new-b -o jsonpath='{.metadata.uid}')"
"${KUBECTL}" -n "${NAMESPACE}" wait --for=jsonpath='{.status.phase}'=Completed agenttask/issue3-new-b --timeout=600s >/dev/null

postgres_pod="$("${KUBECTL}" -n "${NAMESPACE}" get pod -l "app.kubernetes.io/component=postgresql,app.kubernetes.io/instance=${RELEASE_NAME}" -o jsonpath='{.items[0].metadata.name}')"
[[ -n "${postgres_pod}" ]] || fail "PostgreSQL pod not found"
old_row="$(wait_for_sql_row "SELECT t.id::text || '|' || p.runtime_revision || '|' || p.service_name FROM tasks t JOIN policy_snapshots p ON p.id=t.policy_snapshot_id WHERE t.submission_key='${old_uid}';")" || fail "old durable task row not found"
new_row="$(wait_for_sql_row "SELECT t.id::text || '|' || p.runtime_revision || '|' || p.service_name FROM tasks t JOIN policy_snapshots p ON p.id=t.policy_snapshot_id WHERE t.submission_key='${new_uid}';")" || fail "new durable task row not found"
IFS='|' read -r old_task_id old_revision old_service <<<"${old_row}"
IFS='|' read -r new_task_id new_revision new_service <<<"${new_row}"
[[ "${old_revision}" == "${revision_a}" && "${old_service}" == "${service_a}" ]] || fail "old durable task snapshot changed from revision A"
[[ "${new_revision}" == "${revision_b}" && "${new_service}" == "${service_b}" ]] || fail "new durable task snapshot does not bind revision B"

child_row="$(wait_for_sql_row "SELECT c.id::text || '|' || p.runtime_revision || '|' || p.service_name FROM parent_child_links l JOIN tasks c ON c.id=l.child_task_id JOIN policy_snapshots p ON p.id=c.policy_snapshot_id WHERE l.parent_task_id='${old_task_id}'::uuid LIMIT 1;")" || fail "delegated child row not found"
IFS='|' read -r child_task_id observed_child_revision observed_child_service <<<"${child_row}"
[[ "${observed_child_revision}" == "${child_revision}" && "${observed_child_service}" == "${child_service}" ]] || fail "delegated child identity did not retain the researcher revision"

old_attempts="$(psql_query "SELECT COALESCE(json_agg(fence ORDER BY fence)::text, '[]') FROM attempts WHERE task_id='${old_task_id}'::uuid;")" || fail "could not load old task attempts"
new_attempts="$(psql_query "SELECT COALESCE(json_agg(fence ORDER BY fence)::text, '[]') FROM attempts WHERE task_id='${new_task_id}'::uuid;")" || fail "could not load new task attempts"
child_attempts="$(psql_query "SELECT COALESCE(json_agg(fence ORDER BY fence)::text, '[]') FROM attempts WHERE task_id='${child_task_id}'::uuid;")" || fail "could not load child task attempts"
expected_dispatch_attempts="$(printf '{"old":%s,"new":%s,"child":%s,"child_id":"%s","child_revision":"%s","child_service":"%s"}' "${old_attempts}" "${new_attempts}" "${child_attempts}" "${child_task_id}" "${child_revision}" "${child_service}")"

controller_pod_names="$("${KUBECTL}" -n "${NAMESPACE}" get pods -l "app.kubernetes.io/component=control-plane,app.kubernetes.io/instance=${RELEASE_NAME}" -o jsonpath='{range .items[*]}{.metadata.name}{"\n"}{end}')" || fail "could not list controller pods"
[[ -n "${controller_pod_names}" ]] || fail "no controller pods available for dispatch evidence"
mapfile -t controller_pods <<<"${controller_pod_names}"
: >"${ARTIFACT_DIR}/controller.jsonl"
for controller_pod in "${controller_pods[@]}"; do
  [[ -n "${controller_pod}" ]] || continue
  "${KUBECTL}" -n "${NAMESPACE}" logs "pod/${controller_pod}" --prefix=false --since-time="${resume_time}" >>"${ARTIFACT_DIR}/controller.jsonl" || fail "could not read controller pod ${controller_pod} logs"
done
EXPECTED_DISPATCH_ATTEMPTS="${expected_dispatch_attempts}" python3 - "${ARTIFACT_DIR}/controller.jsonl" "${old_task_id}" "${revision_a}" "${service_a}" "${revision_b}" "${service_b}" "${new_task_id}" <<'PY'
import json
import os
import sys

path, old_id, revision_a, service_a, revision_b, service_b, new_id = sys.argv[1:]
expected = json.loads(os.environ["EXPECTED_DISPATCH_ATTEMPTS"])
records = []
for line in open(path, encoding="utf-8"):
    try:
        record = json.loads(line)
    except json.JSONDecodeError:
        continue
    fields = record.get("fields")
    if isinstance(fields, dict) and fields.get("message") == "dispatching agent task":
        records.append(fields)
old = [record for record in records if str(record.get("task_id")) == old_id]
new = [record for record in records if str(record.get("task_id")) == new_id]
child = [record for record in records if str(record.get("task_id")) == expected["child_id"]]
def require_complete(label, observed):
    fences = [record.get("attempt") for record in observed]
    durable = expected[label]
    if (not isinstance(durable, list) or not durable
            or any(type(fence) is not int or fence < 1 for fence in durable)
            or any(type(fence) is not int or fence < 1 for fence in fences)
            or sorted(fences) != sorted(durable)):
        raise SystemExit(f"{label} task dispatch evidence incomplete")
require_complete("old", old)
require_complete("new", new)
require_complete("child", child)
if not old:
    raise SystemExit("old task produced no dispatch evidence")
if any(record.get("runtime_revision") != revision_a or record.get("runtime_service_name") != service_a for record in old):
    raise SystemExit("old task dispatched outside revision A")
if any(record.get("runtime_revision") == revision_b or record.get("runtime_service_name") == service_b for record in old):
    raise SystemExit("old task reached revision B")
if not new or any(record.get("runtime_revision") != revision_b or record.get("runtime_service_name") != service_b for record in new):
    raise SystemExit("new task did not dispatch to revision B")
if any(record.get("runtime_revision") != expected["child_revision"] or record.get("runtime_service_name") != expected["child_service"] for record in child):
    raise SystemExit("delegated child dispatched outside its snapshotted revision")
PY

record "PASS old=${old_task_id} stayed on ${revision_a}/${service_a}"
record "PASS new=${new_task_id} reached ${revision_b}/${service_b}"
record "PASS delegated child=${child_task_id} retained ${child_revision}/${child_service}"
record "Live resources and real evidence were left in ${ARTIFACT_DIR}; no Azure command was run."
