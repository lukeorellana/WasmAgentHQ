#!/usr/bin/env bash
set -euo pipefail
# Secret-bearing deployment commands must never inherit shell tracing.
set +x

ROOT_DIR="${ROOT_DIR:-$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)}"
KUBECTL="${KUBECTL:-kubectl}"
HELM="${HELM:-helm}"
RESOURCE_GROUP="${RESOURCE_GROUP:-rg-playground}"
CLUSTER_NAME="${CLUSTER_NAME:-wasmagenthq-poc}"
CLUSTER_PROVIDER="${CLUSTER_PROVIDER:-aks}"
NAMESPACE="${NAMESPACE:-wasmagenthq-system}"
RELEASE_NAME="${RELEASE_NAME:-wasmagenthq}"
IMAGE_ENV="${IMAGE_ENV:-${ROOT_DIR}/.artifacts/poc-images.env}"
DEPLOYMENT_SECRETS_ENV="${DEPLOYMENT_SECRETS_ENV:-${ROOT_DIR}/.artifacts/deployment-secrets.env}"
DEPLOYMENT_GATE_ENV="${DEPLOYMENT_GATE_ENV:-${ROOT_DIR}/.artifacts/deployment-gates.env}"
POSTGRES_DATABASE="${POSTGRES_DATABASE:-wasmagenthq}"
POSTGRES_USERNAME="${POSTGRES_USERNAME:-wasmagenthq}"
POSTGRES_PASSWORD="${POSTGRES_PASSWORD:-}"
TASK_TOKEN_SECRET="${TASK_TOKEN_SECRET:-}"
CURL_IMAGE="${CURL_IMAGE:-curlimages/curl:8.12.1@sha256:94e9e444bcba979c2ea12e27ae39bee4cd10bc7041a472c4727a558e213744e6}"
POSTGRES_IMAGE="${POSTGRES_IMAGE:-postgres:17.6-bookworm@sha256:f3bd19c606e442c3d7bdfa8002e03fe260a1023351e0ea4598032022b68dd6e3}"
KEYLESS_ACR_PULL="${KEYLESS_ACR_PULL:-false}"
PRIORITY_CLASS_NAME="${PRIORITY_CLASS_NAME:-}"
POSTGRES_NAME_OVERRIDE="${POSTGRES_NAME_OVERRIDE:-}"
SKIP_SPINKUBE_BOOTSTRAP="${SKIP_SPINKUBE_BOOTSTRAP:-false}"
SKIP_AKS_GET_CREDENTIALS="${SKIP_AKS_GET_CREDENTIALS:-false}"
RETIREMENT_KONNECTIVITY_INGRESS="${RETIREMENT_KONNECTIVITY_INGRESS:-false}"
retirement_namespaced_override=""
if [[ ${RETIREMENT_NAMESPACED_WEBHOOK+x} ]]; then
  [[ "${RETIREMENT_NAMESPACED_WEBHOOK}" == true || "${RETIREMENT_NAMESPACED_WEBHOOK}" == false ]] || {
    echo "RETIREMENT_NAMESPACED_WEBHOOK must be true or false" >&2
    exit 1
  }
  retirement_namespaced_override="${RETIREMENT_NAMESPACED_WEBHOOK}"
fi
DIRECT_GATE_PROBE_TIMEOUT_SECONDS="${DIRECT_GATE_PROBE_TIMEOUT_SECONDS:-120}"
DIRECT_GATE_PROBE_POLL_SECONDS="${DIRECT_GATE_PROBE_POLL_SECONDS:-2}"

render_direct_gate() {
  local direct_gate_pull_secret="" direct_gate_secret_json agent_image_yaml="${AGENT_IMAGE}"
  if [[ "${agent_image_yaml}" == \[* ]]; then
    agent_image_yaml="$(python3 -c 'import json,sys; print(json.dumps(sys.argv[1]))' "${AGENT_IMAGE}")"
  fi
  if [[ -n "${AGENT_IMAGE_PULL_SECRET:-}" ]]; then
    direct_gate_secret_json="$(python3 -c 'import json,sys; print(json.dumps(sys.argv[1]))' "${AGENT_IMAGE_PULL_SECRET}")"
    direct_gate_pull_secret=$'  imagePullSecrets:\n    - name: '"${direct_gate_secret_json}"
  fi
  cat <<YAML
apiVersion: v1
kind: ServiceAccount
metadata:
  name: direct-spin-gate
  namespace: ${NAMESPACE}
automountServiceAccountToken: false
---
apiVersion: core.spinkube.dev/v1alpha1
kind: SpinApp
metadata:
  name: direct-spin-gate
  namespace: ${NAMESPACE}
spec:
  image: ${agent_image_yaml}
  replicas: 1
  executor: containerd-shim-spin
  serviceAccountName: direct-spin-gate
${direct_gate_pull_secret}
  podLabels:
    app.kubernetes.io/name: direct-spin-gate
    app.kubernetes.io/component: direct-gate
  checks:
    readiness:
      httpGet:
        path: /healthz
        httpHeaders: []
      periodSeconds: 5
    liveness:
      httpGet:
        path: /healthz
        httpHeaders: []
      periodSeconds: 10
  resources:
    requests: {cpu: 10m, memory: 32Mi}
    limits: {cpu: 250m, memory: 256Mi}
YAML
}
render_agents() {
  local agent_image_yaml="${AGENT_IMAGE}"
  if [[ "${agent_image_yaml}" == \[* ]]; then
    agent_image_yaml="$(python3 -c 'import json,sys; print(json.dumps(sys.argv[1]))' "${AGENT_IMAGE}")"
  fi
  cat <<YAML
apiVersion: agents.wasmagenthq.io/v1alpha1
kind: WasmAgent
metadata:
  name: coordinator
  namespace: ${NAMESPACE}
spec:
  image: ${agent_image_yaml}
  serviceName: coordinator
  capabilities:
    - task.delegate
  allowedDelegateAgents:
    - researcher
  limits:
    maxDurationSeconds: 300
    maxChildTasks: 1
    maxModelTokens: 0
---
apiVersion: agents.wasmagenthq.io/v1alpha1
kind: WasmAgent
metadata:
  name: researcher
  namespace: ${NAMESPACE}
spec:
  image: ${agent_image_yaml}
  serviceName: researcher
  capabilities:
    - model.invoke
  allowedDelegateAgents: []
  limits:
    maxDurationSeconds: 120
    maxChildTasks: 0
    maxModelTokens: 4096
YAML
}
if [[ "${1:-}" == --render-direct-gate ]]; then
  : "${AGENT_IMAGE:?AGENT_IMAGE required}"
  render_direct_gate
  exit
fi
if [[ "${1:-}" == --render-agents ]]; then
  : "${AGENT_IMAGE:?AGENT_IMAGE required}"
  render_agents
  exit
fi

# Local runs may reuse an operator-created, mode-protected file. This script never
# creates or rotates deployment secrets. Workflow runs provide both values directly.
if [[ ( -z "${POSTGRES_PASSWORD}" || -z "${TASK_TOKEN_SECRET}" ) && -f "${DEPLOYMENT_SECRETS_ENV}" ]]; then
  secrets_mode="$(stat -c '%a' "${DEPLOYMENT_SECRETS_ENV}")"
  secrets_owner="$(stat -c '%u' "${DEPLOYMENT_SECRETS_ENV}")"
  if (( (8#${secrets_mode} & 077) != 0 )) || [[ "${secrets_owner}" != "$(id -u)" ]]; then
    echo "deployment secrets file must be owned by the current user and inaccessible to group/other: ${DEPLOYMENT_SECRETS_ENV}" >&2
    exit 1
  fi
  supplied_postgres_password="${POSTGRES_PASSWORD}"
  supplied_task_token_secret="${TASK_TOKEN_SECRET}"
  # shellcheck disable=SC1090
  source "${DEPLOYMENT_SECRETS_ENV}"
  set +x
  [[ -z "${supplied_postgres_password}" ]] || POSTGRES_PASSWORD="${supplied_postgres_password}"
  [[ -z "${supplied_task_token_secret}" ]] || TASK_TOKEN_SECRET="${supplied_task_token_secret}"
  unset supplied_postgres_password supplied_task_token_secret
fi

require_minimum_secret_bytes() {
  local variable_name="$1" minimum_bytes="$2" value byte_count
  value="${!variable_name:-}"
  byte_count="$(LC_ALL=C printf '%s' "${value}" | wc -c)"
  if [[ -z "${value}" || "${byte_count}" -lt "${minimum_bytes}" ]]; then
    echo "${variable_name} must contain at least ${minimum_bytes} bytes" >&2
    exit 1
  fi
}
require_minimum_secret_bytes POSTGRES_PASSWORD 32
require_minimum_secret_bytes TASK_TOKEN_SECRET 32

[[ -f "${IMAGE_ENV}" ]] || { echo "image digest file not found: ${IMAGE_ENV}; run scripts/build-push.sh" >&2; exit 1; }
# shellcheck disable=SC1090
source "${IMAGE_ENV}"
[[ "${CLUSTER_PROVIDER}" == aks || "${CLUSTER_PROVIDER}" == generic ]] || { echo "CLUSTER_PROVIDER must be aks or generic" >&2; exit 1; }
if [[ "${CLUSTER_PROVIDER}" == aks ]]; then
  : "${ACR_NAME:?ACR_NAME missing from image digest file}"
  : "${ACR_LOGIN_SERVER:?ACR_LOGIN_SERVER missing from image digest file}"
fi
: "${CONTROLLER_IMAGE:?CONTROLLER_IMAGE missing from image digest file}"
: "${AGENT_IMAGE:?AGENT_IMAGE missing from image digest file}"
image_pattern='^(([a-z0-9]([a-z0-9.-]*[a-z0-9])?|\[[0-9a-fA-F:]+\])(:[0-9]+)?/)?[a-z0-9]+(([._]|__|[-]+)[a-z0-9]+)*(/[a-z0-9]+(([._]|__|[-]+)[a-z0-9]+)*)*(:[A-Za-z0-9_][A-Za-z0-9._-]{0,127})?@sha256:[0-9a-f]{64}$'
[[ "${CONTROLLER_IMAGE}" =~ ${image_pattern} ]] || { echo "controller image is not digest pinned or has an invalid reference" >&2; exit 1; }
[[ "${AGENT_IMAGE}" =~ ${image_pattern} ]] || { echo "agent image is not digest pinned or has an invalid reference" >&2; exit 1; }
[[ "${CURL_IMAGE}" =~ ${image_pattern} ]] || { echo "CURL_IMAGE is not digest pinned or has an invalid reference" >&2; exit 1; }
[[ "${POSTGRES_IMAGE}" =~ ${image_pattern} ]] || { echo "POSTGRES_IMAGE is not digest pinned or has an invalid reference" >&2; exit 1; }
python3 - "${CONTROLLER_IMAGE}" "${AGENT_IMAGE}" "${CURL_IMAGE}" "${POSTGRES_IMAGE}" <<'PY'
import ipaddress
import sys
for image in sys.argv[1:]:
    if image.startswith("["):
        try:
            ipaddress.IPv6Address(image[1:image.index("]")])
        except ValueError as error:
            raise SystemExit(f"invalid IPv6 registry in image {image!r}: {error}")
PY
for flag in KEYLESS_ACR_PULL SKIP_SPINKUBE_BOOTSTRAP SKIP_AKS_GET_CREDENTIALS RETIREMENT_KONNECTIVITY_INGRESS; do
  [[ "${!flag}" == true || "${!flag}" == false ]] || { echo "${flag} must be true or false" >&2; exit 1; }
done
if [[ "${CLUSTER_PROVIDER}" == generic && "${SKIP_AKS_GET_CREDENTIALS}" != true ]]; then
  echo "CLUSTER_PROVIDER=generic requires SKIP_AKS_GET_CREDENTIALS=true" >&2
  exit 1
fi
if [[ "${CLUSTER_PROVIDER}" == generic && "${RETIREMENT_KONNECTIVITY_INGRESS}" == true ]]; then
  echo "RETIREMENT_KONNECTIVITY_INGRESS is AKS-specific" >&2
  exit 1
fi
# Only the implicit non-keyless default is managed here; an explicitly named
# pull secret belongs to the operator and must already exist.
managed_acr_pull=false
if [[ "${KEYLESS_ACR_PULL}" == true ]]; then
  AGENT_IMAGE_PULL_SECRET=""
elif [[ ! ${AGENT_IMAGE_PULL_SECRET+x} ]]; then
  if [[ "${CLUSTER_PROVIDER}" == generic ]]; then
    echo "generic clusters require AGENT_IMAGE_PULL_SECRET to be explicitly empty or an existing secret" >&2
    exit 1
  fi
  AGENT_IMAGE_PULL_SECRET="acr-pull"
  managed_acr_pull=true
fi
python3 -c '
import re, sys
name = sys.argv[1]
if name and (
    len(name) > 253
    or any(not re.fullmatch(r"[a-z0-9](?:[-a-z0-9]*[a-z0-9])?", label)
           for label in name.split("."))
):
    raise SystemExit("AGENT_IMAGE_PULL_SECRET must be a Kubernetes secret name or empty")
' "${AGENT_IMAGE_PULL_SECRET}"
retirement_enabled_override=""
if [[ ${RUNTIME_RETIREMENT_ENABLED+x} ]]; then
  [[ "${RUNTIME_RETIREMENT_ENABLED}" == true || "${RUNTIME_RETIREMENT_ENABLED}" == false ]] || {
    echo "RUNTIME_RETIREMENT_ENABLED must be true or false" >&2
    exit 1
  }
  retirement_enabled_override="${RUNTIME_RETIREMENT_ENABLED}"
fi
if [[ -n "${PRIORITY_CLASS_NAME}" ]]; then
  retirement_enabled_override=true
fi
CONTROLLER_REPOSITORY="${CONTROLLER_IMAGE%@*}"
CONTROLLER_DIGEST="${CONTROLLER_IMAGE##*@}"

resource_uid() {
  local resource="$1"
  "${KUBECTL}" -n "${NAMESPACE}" get "${resource}" -o jsonpath='{.metadata.uid}' 2>/dev/null || true
}

runtime_service() {
  local agent_name="$1"
  "${KUBECTL}" -n "${NAMESPACE}" get wasmagent "${agent_name}" \
    -o jsonpath='{.status.runtimeServiceName}' 2>/dev/null || true
}

runtime_revision() {
  local agent_name="$1"
  "${KUBECTL}" -n "${NAMESPACE}" get wasmagent "${agent_name}" \
    -o jsonpath='{.status.runtimeRevision}' 2>/dev/null || true
}

require_retained_runtime_uid() {
  local resource="$1" previous_uid="$2" variable_name="$3" current_uid
  current_uid="$(resource_uid "${resource}")"
  [[ -n "${current_uid}" ]] || { echo "${resource} has no UID after deployment" >&2; exit 1; }
  if [[ -n "${previous_uid}" && "${current_uid}" == "${previous_uid}" ]]; then
    printf 'Accepted verified retained SpinApp %s with UID %s\n' "${resource#spinapp/}" "${current_uid}"
  fi
  printf -v "${variable_name}" '%s' "${current_uid}"
}

require_runtime_policy() {
  local service_name="$1" agent_name="$2" revision="$3" expected_policy="$4"
  local observed_image observed_agent observed_revision observed_policy
  observed_image="$("${KUBECTL}" -n "${NAMESPACE}" get spinapp "${service_name}" -o jsonpath='{.spec.image}')"
  observed_agent="$("${KUBECTL}" -n "${NAMESPACE}" get spinapp "${service_name}" -o jsonpath='{.metadata.annotations.wasmagenthq\.io/logical-agent}')"
  observed_revision="$("${KUBECTL}" -n "${NAMESPACE}" get spinapp "${service_name}" -o jsonpath='{.metadata.annotations.wasmagenthq\.io/runtime-revision}')"
  observed_policy="$("${KUBECTL}" -n "${NAMESPACE}" get spinapp "${service_name}" -o jsonpath='{.metadata.annotations.wasmagenthq\.io/policy-snapshot}')"
  [[ "${observed_image}" == "${AGENT_IMAGE}" ]] || { echo "${agent_name} observed stale agent image ${observed_image}" >&2; exit 1; }
  [[ "${observed_agent}" == "${agent_name}" ]] || { echo "${service_name} logical-agent annotation mismatch" >&2; exit 1; }
  [[ "${observed_revision}" == "${revision}" ]] || { echo "${service_name} runtime-revision annotation mismatch" >&2; exit 1; }
  python3 - "${observed_policy}" "${expected_policy}" "${service_name}" <<'PY'
import json
import sys

observed, expected, service_name = sys.argv[1:]
if json.loads(observed) != json.loads(expected):
    raise SystemExit(f"{service_name} policy-snapshot annotation mismatch")
PY
}

require_fresh_uid() {
  local resource="$1" previous_uid="$2" variable_name="$3" current_uid
  current_uid="$(resource_uid "${resource}")"
  [[ -n "${current_uid}" ]] || { echo "${resource} has no UID after recreation" >&2; exit 1; }
  if [[ -n "${previous_uid}" && "${current_uid}" == "${previous_uid}" ]]; then
    echo "${resource} retained stale UID ${current_uid}" >&2
    exit 1
  fi
  printf -v "${variable_name}" '%s' "${current_uid}"
}

if [[ "${SKIP_AKS_GET_CREDENTIALS}" != true ]]; then
  az aks get-credentials --resource-group "${RESOURCE_GROUP}" --name "${CLUSTER_NAME}" --overwrite-existing
fi
api_server="$("${KUBECTL}" config view --minify -o jsonpath='{.clusters[0].cluster.server}')"
api_host="$(python3 - "${api_server}" <<'PY'
import sys
from urllib.parse import urlparse

host = urlparse(sys.argv[1]).hostname
if not host:
    raise SystemExit("AKS kubeconfig server has no hostname")
print(host)
PY
)"
if [[ "${CLUSTER_PROVIDER}" == generic ]]; then
  if [[ "${SKIP_SPINKUBE_BOOTSTRAP}" != true ]]; then
    nodes_json="$("${KUBECTL}" get nodes -o json)"
    selected_spin_node="$(python3 -c '
import json, sys
data = json.load(sys.stdin)
nodes = data.get("items") if isinstance(data, dict) else None
if not isinstance(nodes, list) or not nodes or any(not isinstance(node, dict) for node in nodes):
    raise SystemExit("generic bootstrap requires cluster nodes")
selected, legacy = sys.argv[1:]
if legacy:
    raise SystemExit("generic bootstrap uses SPIN_NODE=<node>, not SPIN_NODES")
if len(nodes) > 1 and not selected:
    raise SystemExit("multiple cluster nodes: set SPIN_NODE=<node> for generic bootstrap")
node = next((node for node in nodes if (node.get("metadata") or {}).get("name") == selected), None) if selected else nodes[0]
if node is None:
    raise SystemExit("SPIN_NODE must name an existing node")
metadata, spec, status = node.get("metadata") or {}, node.get("spec") or {}, node.get("status") or {}
name = metadata.get("name")
if not isinstance(name, str) or not name or spec.get("unschedulable") or any(
        taint.get("effect") in ("NoSchedule", "NoExecute") for taint in spec.get("taints", [])) or not any(
        condition.get("type") == "Ready" and condition.get("status") == "True"
        for condition in status.get("conditions", [])):
    raise SystemExit("SPIN_NODE must be a named ready schedulable node")
if not selected and any(key in (metadata.get("labels") or {}) for key in
                        ("node-role.kubernetes.io/control-plane", "node-role.kubernetes.io/master")):
    raise SystemExit("automatic bootstrap requires a worker node; set SPIN_NODE=<node> explicitly")
print(name)
' "${SPIN_NODE:-}" "${SPIN_NODES:-}" <<<"${nodes_json}")"
  fi
  api_config="$(python3 "${ROOT_DIR}/scripts/portable-k8s-api.py" --kubectl "${KUBECTL}" --server "${api_server}" --cidrs "${KUBERNETES_API_CIDRS:-}")"
  mapfile -t kubernetes_api_ips < <(python3 -c 'import json,sys; print(*json.loads(sys.argv[1])["cidrs"], sep="\n")' "${api_config}")
else
  mapfile -t kubernetes_api_ips < <(python3 - "${api_host}" <<'PY'
import socket
import sys

addresses = sorted({item[4][0] for item in socket.getaddrinfo(sys.argv[1], 443, socket.AF_INET, socket.SOCK_STREAM)})
if not addresses:
    raise SystemExit("AKS API endpoint resolved to no IPv4 addresses")
print(*addresses, sep="\n")
PY
)
fi
(( ${#kubernetes_api_ips[@]} > 0 )) || { echo "AKS API endpoint resolved to no IPv4 addresses: ${api_host}" >&2; exit 1; }
kubernetes_api_helm_args=()
if [[ "${CLUSTER_PROVIDER}" == generic ]]; then
  kubernetes_api_helm_args+=(--set-json "networkPolicy.kubernetesApiCidrs=$(python3 -c 'import json,sys; print(json.dumps(json.loads(sys.argv[1])["cidrs"]))' "${api_config}")")
  kubernetes_api_helm_args+=(--set-json "networkPolicy.kubernetesApiPorts=$(python3 -c 'import json,sys; print(json.dumps(json.loads(sys.argv[1])["ports"]))' "${api_config}")")
else
  kubernetes_api_helm_args+=(--set-json 'networkPolicy.kubernetesApiPorts=[443]')
  for index in "${!kubernetes_api_ips[@]}"; do
    api_ip="${kubernetes_api_ips[${index}]}"
    kubernetes_api_helm_args+=(--set-string "networkPolicy.kubernetesApiCidrs[${index}]=${api_ip}/32")
  done
fi
"${KUBECTL}" create namespace "${NAMESPACE}" --dry-run=client -o yaml | "${KUBECTL}" apply -f -

# Read retained user values, rather than assuming an upgrade starts with chart
# defaults. Fail closed on inspection errors before either secret is written.
release_filter="$(python3 -c 'import re,sys; print("^" + re.escape(sys.argv[1]) + "$")' "${RELEASE_NAME}")"
helm_list_all_args=(--all)
if ! "${HELM}" list --help 2>&1 | grep -Eq '(^|[[:space:]])--all([[:space:],]|$)'; then
  helm_list_all_args=()
fi
release_list="$("${HELM}" list --namespace "${NAMESPACE}" "${helm_list_all_args[@]}" --filter "${release_filter}" --output json)"
release_status="$(python3 -c '
import json, sys
releases = json.load(sys.stdin)
if not isinstance(releases, list) or any(not isinstance(item, dict) for item in releases):
    raise SystemExit("invalid Helm release list")
matches = [item for item in releases if item.get("name") == sys.argv[1]]
if len(matches) > 1:
    raise SystemExit("duplicate Helm releases")
print(matches[0].get("status", "deployed") if matches else "absent")
' "${RELEASE_NAME}" <<<"${release_list}")"
retained_values='{}'
if [[ "${release_status}" != absent ]]; then
  # On a failed upgrade Helm reuses the latest deployed revision, if any,
  # rather than the failed revision shown by a plain "helm get values".
  retained_revision_args=()
  case "${release_status}" in
    deployed) ;;
    failed|superseded)
      release_history="$("${HELM}" history "${RELEASE_NAME}" --namespace "${NAMESPACE}" --output json)"
      deployed_revision="$(python3 -c '
import json, sys
history = json.load(sys.stdin)
if not isinstance(history, list) or any(not isinstance(item, dict) for item in history):
    raise SystemExit("invalid Helm release history")
revisions = []
for item in history:
    if item.get("status") == "deployed":
        revision = item.get("revision")
        try:
            revision = int(revision)
        except (ValueError, TypeError):
            raise SystemExit("invalid deployed Helm revision")
        if revision < 1:
            raise SystemExit("invalid deployed Helm revision")
        revisions.append(revision)
if revisions:
    print(max(revisions))
' <<<"${release_history}")"
      if [[ -n "${deployed_revision}" ]]; then
        retained_revision_args=(--revision "${deployed_revision}")
      fi
      unset release_history
      ;;
    *) echo "Helm release ${RELEASE_NAME} has unsafe status ${release_status}" >&2; exit 1 ;;
  esac
  retained_values="$("${HELM}" get values "${RELEASE_NAME}" --namespace "${NAMESPACE}" --output json "${retained_revision_args[@]}")"
fi

if [[ "${CLUSTER_PROVIDER}" == generic ]]; then
  python3 -c '
import json, sys
values = json.load(sys.stdin) or {}
if not isinstance(values, dict):
    raise SystemExit("invalid retained Helm values")
for name in ("generalModelProvider", "webSearchProvider"):
    section = values.get(name) or {}
    if not isinstance(section, dict) or section.get("enabled", False) is not False:
        raise SystemExit(f"generic deployment refuses retained {name} cloud integration")
' <<<"${retained_values}"
fi

POSTGRES_HOST="$(python3 -c '
import json, sys
values = json.load(sys.stdin)
if values is None:
    values = {}
if not isinstance(values, dict):
    raise SystemExit("invalid retained Helm values")
release, override = sys.argv[1:]
def value(name):
    result = values.get(name) or ""
    if not isinstance(result, str):
        raise SystemExit(f"invalid retained {name}")
    return result
def chart_truncate(name):
    return name[:63].removesuffix("-")
if override:
    name = chart_truncate(override)
else:
    fullname = value("fullnameOverride")
    chart_name = chart_truncate(value("nameOverride") or "wasmagenthq")
    name = chart_truncate(fullname or f"{release}-{chart_name}") + "-postgresql"
if not name:
    raise SystemExit("empty effective PostgreSQL StatefulSet name")
print(name)
' "${RELEASE_NAME}" "${POSTGRES_NAME_OVERRIDE}" <<<"${retained_values}")"

statefulsets="$("${KUBECTL}" -n "${NAMESPACE}" get statefulsets -o json)"
python3 -B -c '
import json, sys
data = json.load(sys.stdin)
target, override, retained_json = sys.argv[1:]
retained = json.loads(retained_json) if retained_json else {}
retained_pg = (retained.get("postgresql") or {}) if isinstance(retained, dict) else {}
retained_override = (retained_pg.get("nameOverride") or "") if isinstance(retained_pg, dict) else ""
if not isinstance(data, dict) or not isinstance(data.get("items"), list):
    raise SystemExit("invalid StatefulSet list")
different = []
immutable_drift = []
for item in data["items"]:
    if not isinstance(item, dict) or not isinstance(item.get("metadata"), dict):
        raise SystemExit("invalid StatefulSet in list")
    metadata = item["metadata"]
    name = metadata.get("name")
    labels = metadata.get("labels") or {}
    if not isinstance(name, str) or not name or not isinstance(labels, dict):
        raise SystemExit("invalid StatefulSet metadata")
    spec = item.get("spec") or {}
    pod_spec = ((spec.get("template") or {}).get("spec") or {})
    containers = pod_spec.get("containers") or []
    if not isinstance(containers, list) or any(not isinstance(c, dict) for c in containers):
        raise SystemExit("invalid StatefulSet containers")
    identifiers = [name, labels.get("app.kubernetes.io/component", ""), labels.get("app.kubernetes.io/name", "")]
    identifiers += [c.get("name", "") for c in containers]
    identifiers += [str(c.get("image", "")).split("@")[0].split("/")[-1].split(":")[0] for c in containers]
    is_postgres = any(isinstance(v, str) and ("postgres" in v.lower() or v.lower() in ("pgsql", "pg")) for v in identifiers)
    if is_postgres and name != target:
        different.append(name)
    elif is_postgres and name == target:
        if retained_override and retained_override != override:
            immutable_drift.append(name)
        selector_labels = ((spec.get("selector") or {}).get("matchLabels") or {})
        actual_name_label = selector_labels.get("app.kubernetes.io/name")
        expected_override_label = override[:63].removesuffix("-") if override else ""
        if actual_name_label and override and actual_name_label != expected_override_label:
            immutable_drift.append(name)
        elif actual_name_label and not override and retained_override:
            immutable_drift.append(name)
        vcts = spec.get("volumeClaimTemplates") or []
        if vcts and isinstance(vcts, list) and isinstance(vcts[0], dict):
            vct_labels = ((vcts[0].get("metadata") or {}).get("labels") or {})
            has_comp_label = vct_labels.get("app.kubernetes.io/component") == "postgresql"
            if bool(override) != has_comp_label:
                immutable_drift.append(name)
if different:
    raise SystemExit(
        "existing PostgreSQL StatefulSet(s) " + ", ".join(sorted(different)) +
        f" differ from target {target}; refusing to switch StatefulSet/PVC on an existing database"
    )
if immutable_drift:
    raise SystemExit(
        "existing PostgreSQL StatefulSet " + ", ".join(sorted(set(immutable_drift))) +
        " would mutate immutable selector or volumeClaimTemplates; refusing to switch POSTGRES_NAME_OVERRIDE on an existing database"
    )
' "${POSTGRES_HOST}" "${POSTGRES_NAME_OVERRIDE}" "${retained_values}" <<<"${statefulsets}"

retirement_cidr_args=()
if [[ ${RETIREMENT_API_SERVER_INGRESS_CIDRS+x} ]]; then
  retirement_cidrs="$(python3 -c '
import ipaddress, json, sys
raw = sys.argv[1]
cidrs = [] if not raw else [part.strip() for part in raw.split(",")]
for cidr in cidrs:
    try:
        network = ipaddress.ip_network(cidr, strict=True)
    except ValueError:
        raise SystemExit(f"invalid retirement API server ingress CIDR: {cidr!r}")
    if "/" not in cidr or network.prefixlen != network.max_prefixlen:
        raise SystemExit(f"retirement API server ingress must use an exact /32 or /128: {cidr!r}")
print(json.dumps(cidrs, separators=(",", ":")))
' "${RETIREMENT_API_SERVER_INGRESS_CIDRS}")"
  retirement_cidr_args=(--set-json "retirement.apiServerIngressCidrs=${retirement_cidrs}")
else
  retirement_cidrs=""
fi
python3 -c '
import ipaddress, json, sys
values = json.load(sys.stdin)
if values is None:
    values = {}
if not isinstance(values, dict):
    raise SystemExit("invalid retained Helm values")
retirement = values.get("retirement") or {}
if not isinstance(retirement, dict):
    raise SystemExit("invalid retained retirement values")
enabled_override, configured_konnectivity, configured_cidrs = sys.argv[1:]
enabled = retirement.get("enabled", False)
if enabled_override:
    enabled = enabled_override == "true"
elif not isinstance(enabled, bool):
    raise SystemExit("invalid retained retirement boolean")
cidrs = json.loads(configured_cidrs) if configured_cidrs else retirement.get("apiServerIngressCidrs", [])
if cidrs is None:
    cidrs = []
if enabled:
    if not isinstance(cidrs, list):
        raise SystemExit("invalid retained retirement API server ingress CIDRs")
    for cidr in cidrs:
        try:
            if not isinstance(cidr, str) or "/" not in cidr:
                raise ValueError()
            network = ipaddress.ip_network(cidr, strict=True)
            if network.prefixlen != network.max_prefixlen:
                raise ValueError()
        except ValueError:
            raise SystemExit(f"invalid retirement API server ingress CIDR: {cidr!r}")
    if not (configured_konnectivity == "true" or cidrs):
        raise SystemExit("retirement admission requires konnectivity ingress or API server ingress CIDRs")
' "${retirement_enabled_override}" "${RETIREMENT_KONNECTIVITY_INGRESS}" "${retirement_cidrs}" <<<"${retained_values}"

effective_namespaced_webhook="$(python3 -c '
import json, sys
values = json.load(sys.stdin)
override = sys.argv[1]
if override:
    print(override)
else:
    ret = (values.get("retirement") or {}) if isinstance(values, dict) else {}
    val = ret.get("namespacedWebhookName", False) if isinstance(ret, dict) else False
    if not isinstance(val, bool):
        raise SystemExit("invalid retained retirement.namespacedWebhookName boolean")
    print("true" if val else "false")
' "${retirement_namespaced_override}" <<<"${retained_values}")"

if [[ -n "${AGENT_IMAGE_PULL_SECRET}" && "${managed_acr_pull}" != true ]]; then
  "${KUBECTL}" -n "${NAMESPACE}" get secret "${AGENT_IMAGE_PULL_SECRET}" >/dev/null
fi

DATABASE_URL="$(python3 - "${POSTGRES_USERNAME}" "${POSTGRES_PASSWORD}" "${POSTGRES_HOST}" "${POSTGRES_DATABASE}" <<'PY'
import sys
import urllib.parse

username, password, host, database = sys.argv[1:]
encode = lambda value: urllib.parse.quote(value, safe="")
print(f"postgresql://{encode(username)}:{encode(password)}@{host}:5432/{encode(database)}")
PY
)"
unset retained_values release_list statefulsets

# POC-only ACR admin workaround. This secret is used by kubelet for image pulls;
# it is never mounted or injected into a Wasm agent.
if [[ "${managed_acr_pull}" == true ]]; then
  acr_json="$(az acr credential show --name "${ACR_NAME}" --query '{username:username,password:passwords[0].value}' -o json)"
  ACR_USERNAME="$(python3 -c 'import json,sys; print(json.load(sys.stdin)["username"])' <<<"${acr_json}")"
  ACR_PASSWORD="$(python3 -c 'import json,sys; print(json.load(sys.stdin)["password"])' <<<"${acr_json}")"
  "${KUBECTL}" -n "${NAMESPACE}" create secret docker-registry acr-pull \
    --docker-server="${ACR_LOGIN_SERVER}" \
    --docker-username="${ACR_USERNAME}" \
    --docker-password="${ACR_PASSWORD}" \
    --dry-run=client -o yaml | "${KUBECTL}" apply -f -
  unset ACR_PASSWORD acr_json
  "${KUBECTL}" -n "${NAMESPACE}" get secret acr-pull >/dev/null
fi

"${KUBECTL}" -n "${NAMESPACE}" create secret generic wasmagenthq-secrets \
  --from-literal=postgres-password="${POSTGRES_PASSWORD}" \
  --from-literal=database-url="${DATABASE_URL}" \
  --from-literal=task-token-secret="${TASK_TOKEN_SECRET}" \
  --dry-run=client -o yaml | "${KUBECTL}" apply -f -
unset DATABASE_URL POSTGRES_PASSWORD TASK_TOKEN_SECRET

if [[ "${SKIP_SPINKUBE_BOOTSTRAP}" != true ]]; then
  if [[ "${CLUSTER_PROVIDER}" == generic ]]; then
    spin_nodes=("${selected_spin_node}")
  else
    read -r -a spin_nodes <<<"$("${KUBECTL}" get nodes -l agentpool=system -o jsonpath='{range .items[*]}{.metadata.name}{" "}{end}')"
  fi
  (( ${#spin_nodes[@]} > 0 )) || { echo "no AKS system-pool node found" >&2; exit 1; }
  SPIN_EXECUTOR_NAMESPACE="${NAMESPACE}" "${ROOT_DIR}/scripts/bootstrap-spinkube.sh" "${spin_nodes[@]}"
fi

install_chart() {
  local -a chart_args=()
  local postgres_override_json priority_json pull_secrets_json
  postgres_override_json="$(python3 -c 'import json,sys; print(json.dumps(sys.argv[1]))' "${POSTGRES_NAME_OVERRIDE}")"
  priority_json="$(python3 -c 'import json,sys; print(json.dumps(sys.argv[1]))' "${PRIORITY_CLASS_NAME}")"
  pull_secrets_json="$(python3 -c 'import json,sys; print(json.dumps([{"name": sys.argv[1]}] if sys.argv[1] else [], separators=(",", ":")))' "${AGENT_IMAGE_PULL_SECRET}")"
  chart_args+=(--set-json "postgresql.nameOverride=${postgres_override_json}"
    --set-json "priorityClassName=${priority_json}"
    --set-json "postgresql.priorityClassName=${priority_json}"
    --set-json "controller.priorityClassName=${priority_json}"
    --set-json "agent.priorityClassName=${priority_json}"
    --set-json "imagePullSecrets=${pull_secrets_json}")
  if [[ -n "${retirement_enabled_override}" ]]; then
    chart_args+=(--set "retirement.enabled=${retirement_enabled_override}")
  fi
  chart_args+=(--set "retirement.aksKonnectivityIngress=${RETIREMENT_KONNECTIVITY_INGRESS}")
  if [[ "${CLUSTER_PROVIDER}" == generic ]]; then
    chart_args+=(--set networkPolicy.enabled=true
      --set-json "postgresql.storageClassName=$(python3 -c 'import json,sys; print(json.dumps(sys.argv[1]))' "${POSTGRES_STORAGE_CLASS:-}")")
  fi
  if [[ -n "${retirement_namespaced_override}" ]]; then
    chart_args+=(--set "retirement.namespacedWebhookName=${retirement_namespaced_override}")
  fi
  "${ROOT_DIR}/scripts/sync-chart-crds.sh"
  "${KUBECTL}" apply -f "${ROOT_DIR}/config/crd"
  "${HELM}" upgrade --install "${RELEASE_NAME}" "${ROOT_DIR}/charts/wasmagenthq" \
    --reset-then-reuse-values \
    --namespace "${NAMESPACE}" \
    --set-string controller.image.repository="${CONTROLLER_REPOSITORY}" \
    --set-string controller.image.digest="${CONTROLLER_DIGEST}" \
    --set-string postgresql.image="${POSTGRES_IMAGE}" \
    --set secrets.create=false \
    --set-string secrets.existingSecret=wasmagenthq-secrets \
    "${kubernetes_api_helm_args[@]}" "${chart_args[@]}" "${retirement_cidr_args[@]}" \
    --wait --timeout 10m
  observed_controller_image="$("${KUBECTL}" -n "${NAMESPACE}" get deployment "${RELEASE_NAME}-wasmagenthq-controller" -o jsonpath='{.spec.template.spec.containers[0].image}')"
  [[ "${observed_controller_image}" == "${CONTROLLER_IMAGE}" ]] || { echo "controller observed stale image ${observed_controller_image}" >&2; exit 1; }
  observed_postgres_image="$("${KUBECTL}" -n "${NAMESPACE}" get statefulset "${POSTGRES_HOST}" -o jsonpath='{.spec.template.spec.containers[0].image}')"
  [[ "${observed_postgres_image}" == "${POSTGRES_IMAGE}" ]] || { echo "PostgreSQL observed stale image ${observed_postgres_image}" >&2; exit 1; }
  if [[ -n "${PRIORITY_CLASS_NAME}" ]]; then
    "${KUBECTL}" -n "${NAMESPACE}" wait --for=condition=Ready "certificate/${RELEASE_NAME}-wasmagenthq-admission" --timeout=300s
    local webhook_config_name="${RELEASE_NAME}-wasmagenthq-runtime-admission"
    if [[ "${effective_namespaced_webhook}" == true ]]; then
      webhook_config_name="${RELEASE_NAME}-wasmagenthq-${NAMESPACE}-runtime-admission"
    fi
    local deadline=$((SECONDS + 300)) ca=""
    while (( SECONDS < deadline )); do
      ca="$("${KUBECTL}" get mutatingwebhookconfiguration "${webhook_config_name}" -o jsonpath='{.webhooks[1].clientConfig.caBundle}')"
      [[ -z "${ca}" ]] || break
      sleep 2
    done
    [[ -n "${ca}" ]] || { echo "pod admission webhook CA was not injected" >&2; exit 1; }
  fi
}

if [[ -n "${PRIORITY_CLASS_NAME}" ]]; then
  install_chart
fi

if [[ "${CLUSTER_PROVIDER}" == generic ]]; then
  cat <<YAML | "${KUBECTL}" apply -f -
apiVersion: networking.k8s.io/v1
kind: NetworkPolicy
metadata:
  name: ${RELEASE_NAME}-portable-bootstrap-default-deny
  namespace: ${NAMESPACE}
spec:
  podSelector: {}
  policyTypes: [Ingress, Egress]
YAML
fi

# direct SpinApp gate phase 1: prove the immutable artifact starts and serves a
# normal Spin HTTP route from the verified backing Pod's own network namespace
# before Helm in the default POC. Priority-enabled clusters install Helm first.
# It is updated in place and retained: deployment never garbage-collects a SpinApp.
previous_direct_gate_uid="$(resource_uid spinapp/direct-spin-gate)"
"${KUBECTL}" -n "${NAMESPACE}" delete serviceaccount/direct-spin-gate --ignore-not-found --wait=true >/dev/null
render_direct_gate | "${KUBECTL}" apply -f -
"${KUBECTL}" -n "${NAMESPACE}" wait --for=jsonpath='{.status.readyReplicas}'=1 spinapp/direct-spin-gate --timeout=300s

require_direct_gate_backing_pod() {
  local snapshot_dir target_file verified_pod_name verified_pod_uid
  snapshot_dir="$(mktemp -d)"
  target_file="${snapshot_dir}/verified-target"
  "${KUBECTL}" -n "${NAMESPACE}" get deployment direct-spin-gate -o json >"${snapshot_dir}/deployment.json" || { rm -rf "${snapshot_dir}"; return 1; }
  "${KUBECTL}" -n "${NAMESPACE}" get endpointslice \
    -l kubernetes.io/service-name=direct-spin-gate -o json >"${snapshot_dir}/endpointslices.json" || { rm -rf "${snapshot_dir}"; return 1; }
  "${KUBECTL}" -n "${NAMESPACE}" get replicaset -o json >"${snapshot_dir}/replicasets.json" || { rm -rf "${snapshot_dir}"; return 1; }
  "${KUBECTL}" -n "${NAMESPACE}" get pods -o json >"${snapshot_dir}/pods.json" || { rm -rf "${snapshot_dir}"; return 1; }
  if ! python3 - "${snapshot_dir}" "${AGENT_IMAGE}" "${NAMESPACE}" "${target_file}" <<'PY'
import json
from pathlib import Path
import sys

snapshot_dir = Path(sys.argv[1])
expected_image = sys.argv[2]
expected_namespace = sys.argv[3]
target_file = Path(sys.argv[4])

def load(name):
    with (snapshot_dir / name).open(encoding="utf-8") as source:
        return json.load(source)

def owned_by(metadata, kind, uid):
    return any(
        owner.get("kind") == kind and owner.get("uid") == uid
        for owner in metadata.get("ownerReferences", [])
    )

def ready(pod):
    return (
        not pod.get("metadata", {}).get("deletionTimestamp")
        and any(
            condition.get("type") == "Ready" and condition.get("status") == "True"
            for condition in pod.get("status", {}).get("conditions", [])
        )
    )

deployment = load("deployment.json")
endpoint_slices = load("endpointslices.json")
replica_sets = load("replicasets.json")
pods = load("pods.json")

deployment_metadata = deployment.get("metadata", {})
deployment_uid = deployment_metadata.get("uid")
deployment_revision = deployment_metadata.get("annotations", {}).get(
    "deployment.kubernetes.io/revision"
)
if not deployment_uid or not deployment_revision:
    raise SystemExit("direct gate Deployment has no UID or current revision")

ready_targets = []
for endpoint_slice in endpoint_slices.get("items", []):
    for endpoint in endpoint_slice.get("endpoints", []):
        if endpoint.get("conditions", {}).get("ready") is True:
            ready_targets.append(endpoint.get("targetRef", {}))
if len(ready_targets) != 1:
    raise SystemExit(
        "direct gate Service must have exactly one ready EndpointSlice target; "
        f"found {len(ready_targets)}"
    )
target = ready_targets[0]
target_uid = target.get("uid")
target_name = target.get("name")
target_namespace = target.get("namespace")
if target.get("kind") != "Pod" or not target_uid or not target_name:
    raise SystemExit("direct gate ready EndpointSlice target is not a named Pod UID")
if target_namespace != expected_namespace:
    raise SystemExit(
        f"direct gate ready EndpointSlice target namespace {target_namespace!r} does not match {expected_namespace!r}"
    )

matching_pods = [pod for pod in pods.get("items", []) if pod.get("metadata", {}).get("uid") == target_uid]
if len(matching_pods) != 1:
    raise SystemExit(f"direct gate EndpointSlice target Pod UID {target_uid} was not found exactly once")
pod = matching_pods[0]
pod_metadata = pod.get("metadata", {})
if pod_metadata.get("name") != target_name or pod_metadata.get("namespace") != expected_namespace:
    raise SystemExit(f"direct gate EndpointSlice target Pod UID {target_uid} name/namespace does not match the Pod")
if not ready(pod):
    raise SystemExit(f"direct gate EndpointSlice target Pod UID {target_uid} is not currently Ready")
if pod.get("status", {}).get("phase") != "Running":
    raise SystemExit(f"direct gate EndpointSlice target Pod UID {target_uid} is not Running")

current_replica_set_uids = {
    replica_set.get("metadata", {}).get("uid")
    for replica_set in replica_sets.get("items", [])
    if owned_by(replica_set.get("metadata", {}), "Deployment", deployment_uid)
    and replica_set.get("metadata", {}).get("annotations", {}).get(
        "deployment.kubernetes.io/revision"
    ) == deployment_revision
}
current_replica_set_uids.discard(None)
if len(current_replica_set_uids) != 1:
    raise SystemExit(
        "direct gate Deployment must have exactly one current owned ReplicaSet; "
        f"found {len(current_replica_set_uids)}"
    )
if not any(
    owned_by(pod.get("metadata", {}), "ReplicaSet", replica_set_uid)
    for replica_set_uid in current_replica_set_uids
):
    raise SystemExit(
        f"direct gate EndpointSlice target Pod UID {target_uid} is not owned by the current Deployment revision"
    )

containers = pod.get("spec", {}).get("containers", [])
observed_images = [container.get("image") for container in containers]
if observed_images != [expected_image]:
    raise SystemExit(
        f"direct gate EndpointSlice target Pod UID {target_uid} has images {observed_images!r}; "
        f"expected exactly {expected_image!r}"
    )
target_file.write_text(f"{target_name}\t{target_uid}\n", encoding="utf-8")
PY
  then
    rm -rf "${snapshot_dir}"
    return 1
  fi
  if ! IFS=$'\t' read -r verified_pod_name verified_pod_uid <"${target_file}" || \
     [[ -z "${verified_pod_name}" || -z "${verified_pod_uid}" ]]; then
    echo "direct gate backing Pod verifier returned no stable identity" >&2
    rm -rf "${snapshot_dir}"
    return 1
  fi
  rm -rf "${snapshot_dir}"
  DIRECT_GATE_POD_NAME="${verified_pod_name}"
  DIRECT_GATE_POD_UID="${verified_pod_uid}"
  printf 'Verified direct gate ready EndpointSlice target Pod UID %s and image\n' "${DIRECT_GATE_POD_UID}"
}

"${KUBECTL}" -n "${NAMESPACE}" wait \
  --for=jsonpath='{.spec.template.spec.containers[0].image}'="${AGENT_IMAGE}" \
  deployment/direct-spin-gate --timeout=300s
direct_gate_generation="$("${KUBECTL}" -n "${NAMESPACE}" get deployment direct-spin-gate -o jsonpath='{.metadata.generation}')"
[[ "${direct_gate_generation}" =~ ^[0-9]+$ ]] || { echo "direct gate Deployment has invalid generation ${direct_gate_generation}" >&2; exit 1; }
"${KUBECTL}" -n "${NAMESPACE}" wait \
  --for=jsonpath='{.status.observedGeneration}'="${direct_gate_generation}" \
  deployment/direct-spin-gate --timeout=300s
"${KUBECTL}" -n "${NAMESPACE}" rollout status deployment/direct-spin-gate --timeout=300s
observed_direct_deployment_image="$("${KUBECTL}" -n "${NAMESPACE}" get deployment direct-spin-gate -o jsonpath='{.spec.template.spec.containers[0].image}')"
[[ "${observed_direct_deployment_image}" == "${AGENT_IMAGE}" ]] || { echo "direct gate Deployment observed stale agent image ${observed_direct_deployment_image}" >&2; exit 1; }
require_retained_runtime_uid spinapp/direct-spin-gate "${previous_direct_gate_uid}" DIRECT_GATE_UID
observed_agent_image="$("${KUBECTL}" -n "${NAMESPACE}" get spinapp direct-spin-gate -o jsonpath='{.spec.image}')"
[[ "${observed_agent_image}" == "${AGENT_IMAGE}" ]] || { echo "direct gate observed stale agent image ${observed_agent_image}" >&2; exit 1; }
require_direct_gate_backing_pod
direct_gate_probe_pod_name="${DIRECT_GATE_POD_NAME}"
direct_gate_probe_pod_uid="${DIRECT_GATE_POD_UID}"
direct_gate_probe_container="direct-gate-local-$(python3 -c 'import uuid; print(uuid.uuid4().hex[:12])')"
# shellcheck disable=SC2016
direct_gate_probe_command='body=$(curl --fail --silent --show-error --max-time 10 http://127.0.0.1:80/healthz) || exit 31; test "$body" = '\''{"status":"ok"}'\'' || exit 32; printf "DIRECT_GATE_LOCAL_HTTP_OK\n"'
"${KUBECTL}" debug -n "${NAMESPACE}" "${direct_gate_probe_pod_name}" \
  --profile=baseline --image="${CURL_IMAGE}" --container="${direct_gate_probe_container}" \
  -- sh -c "${direct_gate_probe_command}" >/dev/null

direct_gate_probe_exit_code=""
direct_gate_probe_json=""
direct_gate_probe_deadline=$((SECONDS + DIRECT_GATE_PROBE_TIMEOUT_SECONDS))
while (( SECONDS <= direct_gate_probe_deadline )); do
  direct_gate_probe_json="$("${KUBECTL}" -n "${NAMESPACE}" get pod "${direct_gate_probe_pod_name}" -o json)"
  direct_gate_probe_exit_code="$(python3 -c '
import json
import sys

expected_uid, container_name, expected_image = sys.argv[1:]
pod = json.load(sys.stdin)
metadata = pod.get("metadata", {})
if metadata.get("uid") != expected_uid:
    raise SystemExit("direct gate local probe Pod UID changed")
if metadata.get("deletionTimestamp"):
    raise SystemExit("direct gate local probe Pod is terminating")
if pod.get("status", {}).get("phase") != "Running" or not any(
    condition.get("type") == "Ready" and condition.get("status") == "True"
    for condition in pod.get("status", {}).get("conditions", [])
):
    raise SystemExit("direct gate local probe Pod is not Running and Ready")
matches = [container for container in pod.get("spec", {}).get("ephemeralContainers", []) if container.get("name") == container_name]
if len(matches) != 1 or matches[0].get("image") != expected_image:
    raise SystemExit("direct gate local probe does not use the exact pinned curl image")
statuses = [status for status in pod.get("status", {}).get("ephemeralContainerStatuses", []) if status.get("name") == container_name]
if len(statuses) > 1:
    raise SystemExit("direct gate local probe has duplicate ephemeral container status")
if not statuses:
    raise SystemExit(0)
terminated = statuses[0].get("state", {}).get("terminated")
if terminated is not None:
    if not terminated.get("startedAt") or not terminated.get("finishedAt"):
        raise SystemExit("direct gate local probe termination has no bounded timestamps")
    print(terminated.get("exitCode", ""))
' "${direct_gate_probe_pod_uid}" "${direct_gate_probe_container}" "${CURL_IMAGE}" <<<"${direct_gate_probe_json}")"
  [[ -n "${direct_gate_probe_exit_code}" ]] && break
  sleep "${DIRECT_GATE_PROBE_POLL_SECONDS}"
done
[[ -n "${direct_gate_probe_exit_code}" ]] || { echo "direct gate local probe did not terminate" >&2; exit 1; }
[[ "${direct_gate_probe_exit_code}" == "0" ]] || { echo "direct gate local probe failed with exit code ${direct_gate_probe_exit_code}" >&2; exit 1; }
direct_gate_probe_logs="$("${KUBECTL}" -n "${NAMESPACE}" logs "${direct_gate_probe_pod_name}" -c "${direct_gate_probe_container}")"
[[ "${direct_gate_probe_logs}" == "DIRECT_GATE_LOCAL_HTTP_OK" ]] || { echo "direct gate local probe exact success marker missing" >&2; exit 1; }
require_direct_gate_backing_pod
[[ "${DIRECT_GATE_POD_NAME}" == "${direct_gate_probe_pod_name}" && "${DIRECT_GATE_POD_UID}" == "${direct_gate_probe_pod_uid}" ]] || {
  echo "direct gate backing Pod identity changed during local HTTP probe" >&2
  exit 1
}

if [[ -z "${PRIORITY_CLASS_NAME}" ]]; then
  install_chart
fi

# WasmAgent and AgentTask gate: the controller runtime adapter creates both
# SpinApps from these schema-valid resources only after the direct gate passes.
previous_coordinator_wasmagent_uid="$(resource_uid wasmagent/coordinator)"
previous_researcher_wasmagent_uid="$(resource_uid wasmagent/researcher)"
previous_coordinator_runtime_service="$(runtime_service coordinator)"
previous_researcher_runtime_service="$(runtime_service researcher)"
previous_coordinator_spinapp_uid=""
previous_researcher_spinapp_uid=""
if [[ -n "${previous_coordinator_runtime_service}" ]]; then
  previous_coordinator_spinapp_uid="$(resource_uid "spinapp/${previous_coordinator_runtime_service}")"
fi
if [[ -n "${previous_researcher_runtime_service}" ]]; then
  previous_researcher_spinapp_uid="$(resource_uid "spinapp/${previous_researcher_runtime_service}")"
fi
previous_task_uid="$(resource_uid agenttask/poc-deployment-gate)"
"${KUBECTL}" -n "${NAMESPACE}" delete agenttask/poc-deployment-gate --ignore-not-found --wait=true >/dev/null
"${KUBECTL}" -n "${NAMESPACE}" delete wasmagent/coordinator --ignore-not-found --wait=true >/dev/null
"${KUBECTL}" -n "${NAMESPACE}" delete wasmagent/researcher --ignore-not-found --wait=true >/dev/null
# Retain every SpinApp unconditionally. Kubernetes AgentTask lists cannot see
# PG-only delegated children and cannot close a late AgentTask admission race.
render_agents | "${KUBECTL}" apply -f -
"${KUBECTL}" -n "${NAMESPACE}" wait --for=jsonpath='{.status.ready}'=true wasmagent/coordinator --timeout=300s
"${KUBECTL}" -n "${NAMESPACE}" wait --for=jsonpath='{.status.ready}'=true wasmagent/researcher --timeout=300s
COORDINATOR_RUNTIME_SERVICE="$(runtime_service coordinator)"
RESEARCHER_RUNTIME_SERVICE="$(runtime_service researcher)"
COORDINATOR_RUNTIME_REVISION="$(runtime_revision coordinator)"
RESEARCHER_RUNTIME_REVISION="$(runtime_revision researcher)"
[[ -n "${COORDINATOR_RUNTIME_SERVICE}" ]] || { echo "coordinator has no snapshotted runtime service" >&2; exit 1; }
[[ -n "${RESEARCHER_RUNTIME_SERVICE}" ]] || { echo "researcher has no snapshotted runtime service" >&2; exit 1; }
[[ "${COORDINATOR_RUNTIME_REVISION}" =~ ^[0-9a-f]{64}$ ]] || { echo "coordinator has no valid runtime revision" >&2; exit 1; }
[[ "${RESEARCHER_RUNTIME_REVISION}" =~ ^[0-9a-f]{64}$ ]] || { echo "researcher has no valid runtime revision" >&2; exit 1; }
"${KUBECTL}" -n "${NAMESPACE}" get spinapp "${COORDINATOR_RUNTIME_SERVICE}" >/dev/null
"${KUBECTL}" -n "${NAMESPACE}" get spinapp "${RESEARCHER_RUNTIME_SERVICE}" >/dev/null
require_fresh_uid wasmagent/coordinator "${previous_coordinator_wasmagent_uid}" COORDINATOR_WASMAGENT_UID
require_fresh_uid wasmagent/researcher "${previous_researcher_wasmagent_uid}" RESEARCHER_WASMAGENT_UID
require_retained_runtime_uid "spinapp/${COORDINATOR_RUNTIME_SERVICE}" "${previous_coordinator_spinapp_uid}" COORDINATOR_SPINAPP_UID
require_retained_runtime_uid "spinapp/${RESEARCHER_RUNTIME_SERVICE}" "${previous_researcher_spinapp_uid}" RESEARCHER_SPINAPP_UID
COORDINATOR_POLICY="$(printf '{"image":"%s","serviceName":"coordinator","capabilities":["task.delegate"],"allowedDelegateAgents":["researcher"],"limits":{"maxDurationSeconds":300,"maxChildTasks":1,"maxModelTokens":0}}' "${AGENT_IMAGE}")"
RESEARCHER_POLICY="$(printf '{"image":"%s","serviceName":"researcher","capabilities":["model.invoke"],"allowedDelegateAgents":[],"limits":{"maxDurationSeconds":120,"maxChildTasks":0,"maxModelTokens":4096}}' "${AGENT_IMAGE}")"
require_runtime_policy "${COORDINATOR_RUNTIME_SERVICE}" coordinator "${COORDINATOR_RUNTIME_REVISION}" "${COORDINATOR_POLICY}"
require_runtime_policy "${RESEARCHER_RUNTIME_SERVICE}" researcher "${RESEARCHER_RUNTIME_REVISION}" "${RESEARCHER_POLICY}"

# direct SpinApp gate phase 2: after Helm has applied the desired policies and
# the required coordinator runtime is ready, prove deny -> allow -> deny through
# the private ClusterIP without consuming another Pod slot.
"${KUBECTL}" -n "${NAMESPACE}" wait \
  --for=condition=Ready pod -l "core.spinkube.dev/app-name=${COORDINATOR_RUNTIME_SERVICE}" \
  --timeout=300s
KUBECTL="${KUBECTL}" \
NAMESPACE="${NAMESPACE}" \
RELEASE_NAME="${RELEASE_NAME}" \
EXPECTED_SOURCE_APP="${COORDINATOR_RUNTIME_SERVICE}" \
EXPECTED_AGENT_IMAGE="${AGENT_IMAGE}" \
CURL_IMAGE="${CURL_IMAGE}" \
  "${ROOT_DIR}/scripts/direct-gate-network-proof.py"

cat <<YAML | "${KUBECTL}" apply -f -
apiVersion: agents.wasmagenthq.io/v1alpha1
kind: AgentTask
metadata:
  name: poc-deployment-gate
  namespace: ${NAMESPACE}
spec:
  agentRef:
    name: coordinator
    runtimeRevision: ${COORDINATOR_RUNTIME_REVISION}
    runtimeServiceName: ${COORDINATOR_RUNTIME_SERVICE}
  objective: "Delegate research to researcher and return the provider-neutral result."
YAML
"${KUBECTL}" -n "${NAMESPACE}" wait --for=jsonpath='{.status.phase}'=Completed agenttask/poc-deployment-gate --timeout=600s
require_fresh_uid agenttask/poc-deployment-gate "${previous_task_uid}" TASK_UID

mkdir -p "$(dirname "${DEPLOYMENT_GATE_ENV}")"
{
  printf 'EXPECTED_CONTROLLER_IMAGE=%q\n' "${CONTROLLER_IMAGE}"
  printf 'EXPECTED_AGENT_IMAGE=%q\n' "${AGENT_IMAGE}"
  printf 'EXPECTED_DIRECT_GATE_UID=%q\n' "${DIRECT_GATE_UID}"
  printf 'EXPECTED_COORDINATOR_WASMAGENT_UID=%q\n' "${COORDINATOR_WASMAGENT_UID}"
  printf 'EXPECTED_RESEARCHER_WASMAGENT_UID=%q\n' "${RESEARCHER_WASMAGENT_UID}"
  printf 'EXPECTED_COORDINATOR_SPINAPP_UID=%q\n' "${COORDINATOR_SPINAPP_UID}"
  printf 'EXPECTED_RESEARCHER_SPINAPP_UID=%q\n' "${RESEARCHER_SPINAPP_UID}"
  printf 'EXPECTED_COORDINATOR_RUNTIME_SERVICE=%q\n' "${COORDINATOR_RUNTIME_SERVICE}"
  printf 'EXPECTED_RESEARCHER_RUNTIME_SERVICE=%q\n' "${RESEARCHER_RUNTIME_SERVICE}"
  printf 'EXPECTED_COORDINATOR_RUNTIME_REVISION=%q\n' "${COORDINATOR_RUNTIME_REVISION}"
  printf 'EXPECTED_RESEARCHER_RUNTIME_REVISION=%q\n' "${RESEARCHER_RUNTIME_REVISION}"
  printf 'EXPECTED_TASK_UID=%q\n' "${TASK_UID}"
} >"${DEPLOYMENT_GATE_ENV}"

echo "Deployment gates passed with immutable controller and agent digests."
