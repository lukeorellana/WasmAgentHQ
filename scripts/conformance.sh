#!/usr/bin/env bash
set -euo pipefail

KUBECTL="${KUBECTL:-kubectl}"
NAMESPACE="${NAMESPACE:-wasmagenthq-system}"
RELEASE_NAME="${RELEASE_NAME:-wasmagenthq}"
CONTROLLER_DEPLOYMENT="${CONTROLLER_DEPLOYMENT:-${RELEASE_NAME}-wasmagenthq-controller}"
TASK_ID="${TASK_ID:-poc-deployment-gate}"
ARTIFACT_DIR="${ARTIFACT_DIR:-conformance-results}"
CURL_IMAGE="${CURL_IMAGE:-curlimages/curl:8.12.1@sha256:94e9e444bcba979c2ea12e27ae39bee4cd10bc7041a472c4727a558e213744e6}"
POSTGRES_IMAGE="${POSTGRES_IMAGE:-postgres:17.6-bookworm@sha256:f3bd19c606e442c3d7bdfa8002e03fe260a1023351e0ea4598032022b68dd6e3}"
[[ "${CURL_IMAGE}" =~ ^[^[:space:]@]+@sha256:[0-9a-f]{64}$ ]] || { echo "CURL_IMAGE is not digest pinned" >&2; exit 1; }
[[ "${POSTGRES_IMAGE}" =~ ^[^[:space:]@]+@sha256:[0-9a-f]{64}$ ]] || { echo "POSTGRES_IMAGE is not digest pinned" >&2; exit 1; }
: "${EXPECTED_CONTROLLER_IMAGE:?EXPECTED_CONTROLLER_IMAGE is required}"
: "${EXPECTED_AGENT_IMAGE:?EXPECTED_AGENT_IMAGE is required}"
: "${EXPECTED_DIRECT_GATE_UID:?EXPECTED_DIRECT_GATE_UID is required}"
: "${EXPECTED_COORDINATOR_WASMAGENT_UID:?EXPECTED_COORDINATOR_WASMAGENT_UID is required}"
: "${EXPECTED_RESEARCHER_WASMAGENT_UID:?EXPECTED_RESEARCHER_WASMAGENT_UID is required}"
: "${EXPECTED_COORDINATOR_SPINAPP_UID:?EXPECTED_COORDINATOR_SPINAPP_UID is required}"
: "${EXPECTED_RESEARCHER_SPINAPP_UID:?EXPECTED_RESEARCHER_SPINAPP_UID is required}"
: "${EXPECTED_COORDINATOR_RUNTIME_SERVICE:?EXPECTED_COORDINATOR_RUNTIME_SERVICE is required}"
: "${EXPECTED_RESEARCHER_RUNTIME_SERVICE:?EXPECTED_RESEARCHER_RUNTIME_SERVICE is required}"
: "${EXPECTED_COORDINATOR_RUNTIME_REVISION:?EXPECTED_COORDINATOR_RUNTIME_REVISION is required}"
: "${EXPECTED_RESEARCHER_RUNTIME_REVISION:?EXPECTED_RESEARCHER_RUNTIME_REVISION is required}"
: "${EXPECTED_TASK_UID:?EXPECTED_TASK_UID is required}"
[[ "${EXPECTED_CONTROLLER_IMAGE}" == *@sha256:* ]] || { echo "EXPECTED_CONTROLLER_IMAGE is not digest pinned" >&2; exit 1; }
[[ "${EXPECTED_AGENT_IMAGE}" == *@sha256:* ]] || { echo "EXPECTED_AGENT_IMAGE is not digest pinned" >&2; exit 1; }
mkdir -p "${ARTIFACT_DIR}"
REPORT="${ARTIFACT_DIR}/report.txt"
: >"${REPORT}"

fail() { echo "FAIL: $*" | tee -a "${REPORT}" >&2; exit 1; }
record() { echo "$*" | tee -a "${REPORT}"; }
wait_for_new_uid() {
  local selector="$1" old_uid="$2" deadline=$((SECONDS + 300)) current=""
  while (( SECONDS < deadline )); do
    current="$("${KUBECTL}" -n "${NAMESPACE}" get pod -l "${selector}" -o jsonpath='{.items[0].metadata.uid}' 2>/dev/null || true)"
    if [[ -n "${current}" && "${current}" != "${old_uid}" ]]; then
      "${KUBECTL}" -n "${NAMESPACE}" wait --for=condition=Ready pod -l "${selector}" --timeout=180s >/dev/null
      printf '%s' "${current}"
      return 0
    fi
    sleep 3
  done
  return 1
}

declare -A runtime_services=(
  [coordinator]="${EXPECTED_COORDINATOR_RUNTIME_SERVICE}"
  [researcher]="${EXPECTED_RESEARCHER_RUNTIME_SERVICE}"
)
for name in coordinator researcher; do
  runtime_service="${runtime_services[${name}]}"
  "${KUBECTL}" -n "${NAMESPACE}" get wasmagent "${name}" -o yaml >"${ARTIFACT_DIR}/${name}-wasmagent.yaml"
  "${KUBECTL}" -n "${NAMESPACE}" get spinapp "${runtime_service}" -o yaml >"${ARTIFACT_DIR}/${name}-spinapp.yaml"
  "${KUBECTL}" -n "${NAMESPACE}" wait --for=jsonpath='{.status.readyReplicas}'=1 spinapp/"${runtime_service}" --timeout=300s >/dev/null
  image="$("${KUBECTL}" -n "${NAMESPACE}" get spinapp "${runtime_service}" -o jsonpath='{.spec.image}')"
  [[ "${image}" == "${EXPECTED_AGENT_IMAGE}" ]] || fail "${name} SpinApp image ${image} does not match expected agent image ${EXPECTED_AGENT_IMAGE}"
done
record "runtime-created coordinator/researcher SpinApps exact agent digest equality: pass"

spinapp_images="$("${KUBECTL}" -n "${NAMESPACE}" get spinapps -o jsonpath='{range .items[*]}{.metadata.name}{"\t"}{.spec.image}{"\n"}{end}')"
[[ -n "${spinapp_images}" ]] || fail "no SpinApps found for immutable-image readback"
while IFS=$'\t' read -r spinapp_name spinapp_image; do
  [[ -n "${spinapp_name}" && "${spinapp_image}" == *@sha256:* ]] || fail "retained SpinApp ${spinapp_name:-unset} has mutable image ${spinapp_image:-unset}"
done <<<"${spinapp_images}"
record "all current and retained SpinApp images are digest pinned: pass"

declare -A expected_uids=(
  [spinapp/direct-spin-gate]="${EXPECTED_DIRECT_GATE_UID}"
  [wasmagent/coordinator]="${EXPECTED_COORDINATOR_WASMAGENT_UID}"
  [wasmagent/researcher]="${EXPECTED_RESEARCHER_WASMAGENT_UID}"
  [spinapp/${EXPECTED_COORDINATOR_RUNTIME_SERVICE}]="${EXPECTED_COORDINATOR_SPINAPP_UID}"
  [spinapp/${EXPECTED_RESEARCHER_RUNTIME_SERVICE}]="${EXPECTED_RESEARCHER_SPINAPP_UID}"
  [agenttask/${TASK_ID}]="${EXPECTED_TASK_UID}"
)
for resource in "${!expected_uids[@]}"; do
  observed_uid="$("${KUBECTL}" -n "${NAMESPACE}" get "${resource}" -o jsonpath='{.metadata.uid}')"
  [[ "${observed_uid}" == "${expected_uids[${resource}]}" ]] || fail "${resource} UID ${observed_uid:-unset} does not match fresh deployment UID ${expected_uids[${resource}]}"
done
record "fresh deployment gate UIDs: pass"

coordinator_capabilities="$("${KUBECTL}" -n "${NAMESPACE}" get wasmagent coordinator -o jsonpath='{.spec.capabilities[*]}')"
coordinator_delegates="$("${KUBECTL}" -n "${NAMESPACE}" get wasmagent coordinator -o jsonpath='{.spec.allowedDelegateAgents[*]}')"
researcher_capabilities="$("${KUBECTL}" -n "${NAMESPACE}" get wasmagent researcher -o jsonpath='{.spec.capabilities[*]}')"
[[ " ${coordinator_capabilities} " == *" task.delegate "* ]] || fail "coordinator lacks task.delegate capability"
[[ " ${coordinator_delegates} " == *" researcher "* ]] || fail "coordinator cannot delegate to researcher"
[[ " ${researcher_capabilities} " == *" model.invoke "* ]] || fail "researcher lacks model.invoke capability"
record "coordinator delegation and researcher model.invoke capability contracts: pass"

task_agent="$("${KUBECTL}" -n "${NAMESPACE}" get agenttask "${TASK_ID}" -o jsonpath='{.spec.agentRef.name}')"
task_runtime_revision="$("${KUBECTL}" -n "${NAMESPACE}" get agenttask "${TASK_ID}" -o jsonpath='{.spec.agentRef.runtimeRevision}')"
task_runtime_service="$("${KUBECTL}" -n "${NAMESPACE}" get agenttask "${TASK_ID}" -o jsonpath='{.spec.agentRef.runtimeServiceName}')"
task_phase="$("${KUBECTL}" -n "${NAMESPACE}" get agenttask "${TASK_ID}" -o jsonpath='{.status.phase}')"
attempt="$("${KUBECTL}" -n "${NAMESPACE}" get agenttask "${TASK_ID}" -o jsonpath='{.status.attempt}')"
[[ "${task_agent}" == coordinator ]] || fail "task ${TASK_ID} does not reference coordinator"
[[ "${task_runtime_revision}" == "${EXPECTED_COORDINATOR_RUNTIME_REVISION}" ]] || fail "task ${TASK_ID} runtimeRevision does not match its source revision"
[[ "${task_runtime_service}" == "${EXPECTED_COORDINATOR_RUNTIME_SERVICE}" ]] || fail "task ${TASK_ID} runtimeServiceName does not match its source runtime"
[[ "${task_phase}" == Completed ]] || fail "task ${TASK_ID} phase is ${task_phase:-unset}, expected Completed"
[[ "${attempt}" =~ ^[0-9]+$ ]] || fail "task ${TASK_ID} attempt is not recorded"
record "task_id=${TASK_ID} agent=coordinator attempt=${attempt} phase=Completed: pass"

agent_selector="core.spinkube.dev/app-name=${EXPECTED_COORDINATOR_RUNTIME_SERVICE}"
"${KUBECTL}" -n "${NAMESPACE}" wait --for=condition=Ready pod -l "${agent_selector}" --timeout=180s >/dev/null
agent_pod="$("${KUBECTL}" -n "${NAMESPACE}" get pod -l "${agent_selector}" -o jsonpath='{.items[0].metadata.name}')"
original_pod_uid="$("${KUBECTL}" -n "${NAMESPACE}" get pod "${agent_pod}" -o jsonpath='{.metadata.uid}')"
record "original_pod_uid=${original_pod_uid}"
"${KUBECTL}" -n "${NAMESPACE}" get pod "${agent_pod}" -o json >"${ARTIFACT_DIR}/coordinator-pod.json"
"${KUBECTL}" -n "${NAMESPACE}" logs "${agent_pod}" >"${ARTIFACT_DIR}/coordinator.log"
if grep -Eq 'PROVIDER_API_KEY|OPENAI_API_KEY|AZURE_CLIENT_SECRET|provider-api-key' \
  "${ARTIFACT_DIR}/coordinator-pod.json" "${ARTIFACT_DIR}/coordinator.log"; then
  fail "provider credential material found in coordinator environment/logs"
fi
record "no provider credential in agent env/logs: pass"

"${KUBECTL}" -n "${NAMESPACE}" delete pod "${agent_pod}" --wait=false >/dev/null
replacement_pod_uid="$(wait_for_new_uid "${agent_selector}" "${original_pod_uid}")" || fail "coordinator Spin pod was not replaced"
[[ "${replacement_pod_uid}" != "${original_pod_uid}" ]] || fail "replacement Spin pod reused original UID"
record "replacement_pod_uid=${replacement_pod_uid}"
restored_phase="$("${KUBECTL}" -n "${NAMESPACE}" get agenttask "${TASK_ID}" -o jsonpath='{.status.phase}')"
[[ "${restored_phase}" == Completed ]] || fail "completed task state changed after Spin pod replacement"
record "durable task state after Spin pod replacement: pass"

# A restricted probe inside the ready Spin Pod uses its network policy without a new Pod slot.
export KUBECTL NAMESPACE RELEASE_NAME ARTIFACT_DIR REPORT CURL_IMAGE EXPECTED_AGENT_IMAGE
"$(dirname "${BASH_SOURCE[0]}")/direct-egress-conformance.sh" || fail "direct egress denial gate failed"

controller_image="$("${KUBECTL}" -n "${NAMESPACE}" get deployment "${CONTROLLER_DEPLOYMENT}" -o jsonpath='{.spec.template.spec.containers[0].image}')"
[[ "${controller_image}" == "${EXPECTED_CONTROLLER_IMAGE}" ]] || fail "controller image ${controller_image} does not match expected controller image ${EXPECTED_CONTROLLER_IMAGE}"
record "controller exact digest equality: pass"

for key in postgres-password database-url task-token-secret; do
  encoded="$("${KUBECTL}" -n "${NAMESPACE}" get secret wasmagenthq-secrets -o "jsonpath={.data.${key}}")"
  [[ -n "${encoded}" ]] || fail "secret key ${key} is missing"
  unset encoded
done
if "${KUBECTL}" -n "${NAMESPACE}" get secret wasmagenthq-secrets -o jsonpath='{.data.provider-api-key}' | grep -q .; then
  fail "obsolete provider secret key exists"
fi
record "database and task-token secret keys present; provider key absent: pass"

postgres_selector="app.kubernetes.io/component=postgresql,app.kubernetes.io/instance=${RELEASE_NAME}"
marker="marker-$(python3 -c 'import uuid; print(uuid.uuid4())')"
postgres_pod="$("${KUBECTL}" -n "${NAMESPACE}" get pod -l "${postgres_selector}" -o jsonpath='{.items[0].metadata.name}')"
observed_postgres_image="$("${KUBECTL}" -n "${NAMESPACE}" get pod "${postgres_pod}" -o jsonpath='{.spec.containers[0].image}')"
[[ "${observed_postgres_image}" == "${POSTGRES_IMAGE}" ]] || fail "PostgreSQL image ${observed_postgres_image} does not match ${POSTGRES_IMAGE}"
postgres_uid="$("${KUBECTL}" -n "${NAMESPACE}" get pod "${postgres_pod}" -o jsonpath='{.metadata.uid}')"
pvc_name="$("${KUBECTL}" -n "${NAMESPACE}" get pod "${postgres_pod}" -o jsonpath='{.spec.volumes[?(@.persistentVolumeClaim)].persistentVolumeClaim.claimName}')"
pvc_uid="$("${KUBECTL}" -n "${NAMESPACE}" get pvc "${pvc_name}" -o jsonpath='{.metadata.uid}')"
"${KUBECTL}" -n "${NAMESPACE}" exec "${postgres_pod}" -- psql -U wasmagenthq -d wasmagenthq -v ON_ERROR_STOP=1 -c \
  "CREATE TABLE IF NOT EXISTS conformance_markers (marker text PRIMARY KEY); INSERT INTO conformance_markers(marker) VALUES ('${marker}') ON CONFLICT DO NOTHING;" >/dev/null
"${KUBECTL}" -n "${NAMESPACE}" delete pod "${postgres_pod}" --wait=false >/dev/null
new_postgres_uid="$(wait_for_new_uid "${postgres_selector}" "${postgres_uid}")" || fail "PostgreSQL pod was not replaced"
new_postgres_pod="$("${KUBECTL}" -n "${NAMESPACE}" get pod -l "${postgres_selector}" -o jsonpath='{.items[0].metadata.name}')"
new_pvc_uid="$("${KUBECTL}" -n "${NAMESPACE}" get pvc "${pvc_name}" -o jsonpath='{.metadata.uid}')"
[[ "${new_pvc_uid}" == "${pvc_uid}" ]] || fail "PostgreSQL PVC UID changed"
saved_marker="$("${KUBECTL}" -n "${NAMESPACE}" exec "${new_postgres_pod}" -- psql -U wasmagenthq -d wasmagenthq -Atc "SELECT marker FROM conformance_markers WHERE marker='${marker}'")"
[[ "${saved_marker}" == "${marker}" ]] || fail "PostgreSQL marker did not survive pod replacement"
record "postgres survival: pass original_uid=${postgres_uid} replacement_uid=${new_postgres_uid} pvc_uid=${pvc_uid}"
record "CONFORMANCE PASS"
