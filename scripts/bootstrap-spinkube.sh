#!/usr/bin/env bash
set -euo pipefail

KUBECTL="${KUBECTL:-kubectl}"
HELM="${HELM:-helm}"
ROOT_DIR="${ROOT_DIR:-$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)}"
SPIN_EXECUTOR_NAMESPACE="${SPIN_EXECUTOR_NAMESPACE:-default}"
CERT_MANAGER_VERSION="1.20.0"
SPIN_OPERATOR_VERSION="0.6.1"
SHIM_VERSION="v0.26.0"
CERT_MANAGER_MANIFEST_URL="https://github.com/cert-manager/cert-manager/releases/download/v${CERT_MANAGER_VERSION}/cert-manager.yaml"
CERT_MANAGER_MANIFEST_SHA256="a8e859afe65a630d80b2b7e7ef76b6c86c457cfe2bf194b1b3ed20cf6b23471f"
# OCI manifest digest published by GHCR for runtime-class-manager release 0.2.0.
RUNTIME_CLASS_MANAGER_CHART="oci://ghcr.io/spinframework/charts/runtime-class-manager@sha256:2b9097e7b928c3ac2bd03d4f37703108b1a975a5ec5551ac8ea142a1a5967781"
# OCI manifest digest published by GHCR for spin-operator release 0.6.1.
SPIN_OPERATOR_CHART="oci://ghcr.io/spinframework/charts/spin-operator@sha256:da40015162864d053bc400776fecae2603548c8676f4afc2610b845834cb05d1"
SPIN_OPERATOR_CRDS_URL="https://github.com/spinframework/spin-operator/releases/download/v${SPIN_OPERATOR_VERSION}/spin-operator.crds.yaml"
SPIN_OPERATOR_CRDS_SHA256="146fbc3ea2cd9089999c25e38e0aa6779485e788fdd7a2c775287df4360edfc9"
SPIN_OPERATOR_EXECUTOR_URL="https://github.com/spinframework/spin-operator/releases/download/v${SPIN_OPERATOR_VERSION}/spin-operator.shim-executor.yaml"
SPIN_OPERATOR_EXECUTOR_SHA256="2d0a0aa0aa1246435ee7c5869aad54058814fa9f690898e9ef629dc3b1cf6b2d"
SHIM_MANIFEST_URL="https://github.com/spinframework/containerd-shim-spin/releases/download/v0.26.0/runtime-class-manager-shim-v1alpha1-v0.26.0.yaml"
SHIM_MANIFEST_SHA256="4b75c940f621152359efc44082c64f12794071b3ec0a24ca671e0f9d2cfbd956"
RUNTIME_CLASS_MANAGER_IMAGE_TAG="v0.2.0@sha256:571899fb21f4ddafec7c39a67a9a2c2b62d2851afd4a3c1d5bd55e56dc3674a0"
SHIM_DOWNLOADER_IMAGE_TAG="v0.2.0@sha256:c80c21bd81c98423386582fd0d40bfb8fdab5bd8ceb9dd4e9b911b1622634793"
NODE_INSTALLER_IMAGE_TAG="v0.2.0@sha256:d98ab3b5b4c62d3498818a7c03cd3ed479428f122e8c593f69593d825c5b851b"
SPIN_OPERATOR_IMAGE_TAG="v0.6.1@sha256:a9328fbd192170adf058c6f7d31bddc233850d51b02cbe34cccfb702104064ff"
CERT_MANAGER_CAINJECTOR_IMAGE="quay.io/jetstack/cert-manager-cainjector:v1.20.0@sha256:6a620381d99583d886e8ce745c872f638bcfc854964ad95d657eec2048a6dca1"
CERT_MANAGER_CONTROLLER_IMAGE="quay.io/jetstack/cert-manager-controller:v1.20.0@sha256:b9009aa6b45b59da1363a26dab15aee7d77c7ce01ac2c1cf05ecd1121462db16"
CERT_MANAGER_WEBHOOK_IMAGE="quay.io/jetstack/cert-manager-webhook:v1.20.0@sha256:2133daae1f08ad54bcfd317f4a19b48e2bba1c490dbf04e74c4666b3d5d6a69b"
CERT_MANAGER_SOLVER_ARGUMENT="--acme-http01-solver-image=quay.io/jetstack/cert-manager-acmesolver:v1.20.0@sha256:5b8f5c747bf4b966eaa244260ac7c6b513871bc3b7c6e2c4a06c3b143d7c8a75"
RUNTIME_CLASS_MANAGER_IMAGE="ghcr.io/spinframework/runtime-class-manager:${RUNTIME_CLASS_MANAGER_IMAGE_TAG}"
SHIM_DOWNLOADER_IMAGE="ghcr.io/spinframework/shim-downloader:${SHIM_DOWNLOADER_IMAGE_TAG}"
NODE_INSTALLER_IMAGE="ghcr.io/spinframework/node-installer:${NODE_INSTALLER_IMAGE_TAG}"
SPIN_OPERATOR_IMAGE="ghcr.io/spinframework/spin-operator:${SPIN_OPERATOR_IMAGE_TAG}"
rcm_image_args=(
  --set-string "image.tag=${RUNTIME_CLASS_MANAGER_IMAGE_TAG}"
  --set-string "rcm.shimDownloaderImage.tag=${SHIM_DOWNLOADER_IMAGE_TAG}"
  --set-string "rcm.nodeInstallerImage.tag=${NODE_INSTALLER_IMAGE_TAG}"
)
spin_operator_image_args=(
  --set-string "controllerManager.manager.image.tag=${SPIN_OPERATOR_IMAGE_TAG}"
)

if [[ "${1:-}" == --render ]]; then
  command -v "${HELM}" >/dev/null || { echo "required command not found: ${HELM}" >&2; exit 1; }
  "${HELM}" template runtime-class-manager "${RUNTIME_CLASS_MANAGER_CHART}" \
    --namespace runtime-class-manager "${rcm_image_args[@]}"
  "${HELM}" template spin-operator "${SPIN_OPERATOR_CHART}" \
    --namespace spin-operator "${spin_operator_image_args[@]}"
  exit 0
fi

if (( $# == 0 )); then
  echo "usage: $0 NODE [NODE ...]" >&2
  echo "Only explicitly named nodes are labeled for shim installation." >&2
  exit 2
fi
nodes=("$@")

download_and_verify() {
  local url="$1" expected_sha256="$2" destination="$3"
  curl --fail --silent --show-error --location "${url}" --output "${destination}"
  if ! printf '%s  %s\n' "${expected_sha256}" "${destination}" | sha256sum --check --status; then
    echo "checksum verification failed for ${url}" >&2
    exit 1
  fi
}

require_deployment_image() {
  local namespace="$1" deployment="$2" expected="$3" observed
  observed="$("${KUBECTL}" --namespace "${namespace}" get deployment "${deployment}" -o jsonpath='{.spec.template.spec.containers[0].image}')"
  [[ "${observed}" == "${expected}" ]] || {
    echo "${namespace}/deployment/${deployment} image ${observed:-unset} does not match ${expected}" >&2
    exit 1
  }
}

require_deployment_argument() {
  local namespace="$1" deployment="$2" expected="$3" observed argument matches=0
  observed="$("${KUBECTL}" --namespace "${namespace}" get deployment "${deployment}" -o jsonpath='{range .spec.template.spec.containers[*].args[*]}{@}{"\n"}{end}')"
  while IFS= read -r argument; do
    [[ "${argument}" != "${expected}" ]] || ((matches += 1))
  done <<<"${observed}"
  [[ "${matches}" == 1 ]] || {
    echo "${namespace}/deployment/${deployment} expected argument exactly once: ${expected}" >&2
    exit 1
  }
}

for command in "${KUBECTL}" "${HELM}" curl sha256sum python3; do
  command -v "${command}" >/dev/null || { echo "required command not found: ${command}" >&2; exit 1; }
done
for node in "${nodes[@]}"; do
  runtime_version="$("${KUBECTL}" get node "${node}" -o jsonpath='{.status.nodeInfo.containerRuntimeVersion}')"
  case "${runtime_version}" in
    containerd://1.6.*|containerd://1.7.*) ;;
    *)
      echo "unsupported container runtime on ${node}: ${runtime_version:-empty}; expected containerd://1.6.* or containerd://1.7.*" >&2
      exit 1
      ;;
  esac
done

asset_dir="$(mktemp -d)"
trap 'rm -rf "${asset_dir}"' EXIT

cert_manager_manifest="${asset_dir}/cert-manager.yaml"
download_and_verify "${CERT_MANAGER_MANIFEST_URL}" "${CERT_MANAGER_MANIFEST_SHA256}" "${cert_manager_manifest}"
"${ROOT_DIR}/scripts/pin-cert-manager-images.py" "${cert_manager_manifest}"
"${KUBECTL}" apply -f "${cert_manager_manifest}"
"${KUBECTL}" wait --namespace cert-manager --for=condition=Available deployment/cert-manager --timeout=300s
"${KUBECTL}" wait --namespace cert-manager --for=condition=Available deployment/cert-manager-cainjector --timeout=300s
"${KUBECTL}" wait --namespace cert-manager --for=condition=Available deployment/cert-manager-webhook --timeout=300s
require_deployment_image cert-manager cert-manager-cainjector "${CERT_MANAGER_CAINJECTOR_IMAGE}"
require_deployment_image cert-manager cert-manager "${CERT_MANAGER_CONTROLLER_IMAGE}"
require_deployment_image cert-manager cert-manager-webhook "${CERT_MANAGER_WEBHOOK_IMAGE}"
require_deployment_argument cert-manager cert-manager "${CERT_MANAGER_SOLVER_ARGUMENT}"

"${HELM}" upgrade --install runtime-class-manager \
  --namespace runtime-class-manager \
  --create-namespace \
  --wait --timeout 5m \
  "${rcm_image_args[@]}" \
  "${RUNTIME_CLASS_MANAGER_CHART}"
"${KUBECTL}" wait --namespace runtime-class-manager --for=condition=Available deployment/runtime-class-manager --timeout=300s
require_deployment_image runtime-class-manager runtime-class-manager "${RUNTIME_CLASS_MANAGER_IMAGE}"
observed_downloader_image="$("${KUBECTL}" --namespace runtime-class-manager get deployment runtime-class-manager -o jsonpath='{.spec.template.spec.containers[0].env[?(@.name=="SHIM_DOWNLOADER_IMAGE")].value}')"
observed_installer_image="$("${KUBECTL}" --namespace runtime-class-manager get deployment runtime-class-manager -o jsonpath='{.spec.template.spec.containers[0].env[?(@.name=="SHIM_NODE_INSTALLER_IMAGE")].value}')"
[[ "${observed_downloader_image}" == "${SHIM_DOWNLOADER_IMAGE}" ]] || { echo "RCM downloader image ${observed_downloader_image:-unset} does not match ${SHIM_DOWNLOADER_IMAGE}" >&2; exit 1; }
[[ "${observed_installer_image}" == "${NODE_INSTALLER_IMAGE}" ]] || { echo "RCM installer image ${observed_installer_image:-unset} does not match ${NODE_INSTALLER_IMAGE}" >&2; exit 1; }

shim_manifest="${asset_dir}/runtime-class-manager-shim.yaml"
download_and_verify "${SHIM_MANIFEST_URL}" "${SHIM_MANIFEST_SHA256}" "${shim_manifest}"
"${KUBECTL}" apply -f "${shim_manifest}"

for node in "${nodes[@]}"; do
  "${KUBECTL}" label node "${node}" spin=true --overwrite
 done

expected="${#nodes[@]}"
deadline=$((SECONDS + 600))
while (( SECONDS < deadline )); do
  nodes_ready="$("${KUBECTL}" get shim spin-v2 -o jsonpath='{.status.nodesReady}' 2>/dev/null || true)"
  if [[ "${nodes_ready}" == "${expected}" ]]; then
    break
  fi
  sleep 5
done
nodes_ready="$("${KUBECTL}" get shim spin-v2 -o jsonpath='{.status.nodesReady}')"
if [[ "${nodes_ready}" != "${expected}" ]]; then
  echo "shim nodesReady=${nodes_ready:-unset}; expected ${expected}" >&2
  "${KUBECTL}" get shim spin-v2 -o yaml >&2
  exit 1
fi
"${KUBECTL}" get runtimeclass wasmtime-spin-v2 >/dev/null
rcm_jobs="${asset_dir}/runtime-class-manager-jobs.json"
"${KUBECTL}" --namespace runtime-class-manager get jobs -o json >"${rcm_jobs}"
python3 - "${rcm_jobs}" "${SHIM_DOWNLOADER_IMAGE}" "${NODE_INSTALLER_IMAGE}" <<'PY'
import json
import sys

path, expected_downloader, expected_installer = sys.argv[1:]
with open(path, encoding="utf-8") as stream:
    jobs = json.load(stream)["items"]
active_jobs = []
completed_jobs = []
for job in jobs:
    name = job["metadata"]["name"]
    owners = job["metadata"].get("ownerReferences", [])
    owned_by_spin_v2 = any(
        owner.get("kind") == "Shim" and owner.get("name") == "spin-v2"
        for owner in owners
    )
    spec = job["spec"]["template"]["spec"]
    init_images = [container["image"] for container in spec.get("initContainers", [])]
    containers = spec.get("containers", [])
    container_images = [container["image"] for container in containers]
    all_images = init_images + container_images
    has_rcm_image = any(
        image.startswith("ghcr.io/spinframework/shim-downloader:")
        or image.startswith("ghcr.io/spinframework/node-installer:")
        for image in all_images
    )
    if not (owned_by_spin_v2 or has_rcm_image):
        continue
    status = job.get("status", {})
    active = int(status.get("active", 0) or 0)
    succeeded = int(status.get("succeeded", 0) or 0)
    mutable = [image for image in all_images if "@sha256:" not in image]
    if mutable:
        if active:
            raise SystemExit(f"mutable RCM Job image: {name}={mutable}")
        if succeeded >= 1 and owned_by_spin_v2:
            raise SystemExit(
                f"historical completed mutable RCM Job {name} blocks acceptance. "
                "Before parent cleanup: capture YAML, events, and logs; verify owner "
                "Shim/spin-v2, active=0 and succeeded>=1, pinned manager env readback, "
                "shim nodesReady, and runtimeclass; then delete only this named Job. "
                "Never delete an active Job."
            )
        raise SystemExit(
            f"inactive mutable RCM Job {name} is not safe to clean automatically: "
            f"active={active}, succeeded={succeeded}, owner_spin_v2={owned_by_spin_v2}"
        )
    if expected_downloader not in init_images:
        raise SystemExit(f"RCM Job {name} lacks pinned downloader init container")
    privileged_installer = any(
        container["image"] == expected_installer
        and container.get("securityContext", {}).get("privileged") is True
        for container in containers
    )
    if not privileged_installer:
        raise SystemExit(f"RCM Job {name} lacks pinned privileged installer")
    if active:
        active_jobs.append(name)
    elif succeeded >= 1:
        completed_jobs.append(name)
    else:
        raise SystemExit(
            f"RCM Job {name} is neither active nor successfully completed: "
            f"active={active}, succeeded={succeeded}"
        )
if active_jobs:
    print(f"active RCM installer Job images verified: {active_jobs}")
else:
    print(
        "zero active installer Jobs; pinned manager env, shim nodesReady, and "
        f"runtimeclass readback are authoritative; completed pinned Jobs={completed_jobs}"
    )
PY

spin_operator_crds="${asset_dir}/spin-operator.crds.yaml"
download_and_verify "${SPIN_OPERATOR_CRDS_URL}" "${SPIN_OPERATOR_CRDS_SHA256}" "${spin_operator_crds}"
"${KUBECTL}" apply -f "${spin_operator_crds}"
"${HELM}" upgrade --install spin-operator \
  --namespace spin-operator \
  --create-namespace \
  --wait --timeout 5m \
  "${spin_operator_image_args[@]}" \
  "${SPIN_OPERATOR_CHART}"
spin_operator_executor="${asset_dir}/spin-operator.shim-executor.yaml"
download_and_verify "${SPIN_OPERATOR_EXECUTOR_URL}" "${SPIN_OPERATOR_EXECUTOR_SHA256}" "${spin_operator_executor}"
"${KUBECTL}" --namespace "${SPIN_EXECUTOR_NAMESPACE}" apply -f "${spin_operator_executor}"
"${KUBECTL}" --namespace "${SPIN_EXECUTOR_NAMESPACE}" get spinappexecutor containerd-shim-spin >/dev/null
"${KUBECTL}" wait --namespace spin-operator --for=condition=Available deployment/spin-operator-controller-manager --timeout=300s
require_deployment_image spin-operator spin-operator-controller-manager "${SPIN_OPERATOR_IMAGE}"

echo "SpinKube ready: shim ${SHIM_VERSION}; nodesReady=${nodes_ready}/${expected}"
