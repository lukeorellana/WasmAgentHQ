#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="${ROOT_DIR:-$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)}"
export DOTNET_SYSTEM_GLOBALIZATION_INVARIANT=1
RESOURCE_GROUP="${RESOURCE_GROUP:-rg-playground}"
CLUSTER_NAME="${CLUSTER_NAME:-wasmagenthq-poc}"
ACR_NAME="${ACR_NAME:-wasmagenthq3babc8a390}"
LOCATION="${LOCATION:-eastus2}"
KUBERNETES_VERSION="${KUBERNETES_VERSION:-1.34}"
LOCAL_SSH_PUBLIC_KEY="/opt/data/home/.ssh/wasmagenthq-poc.pub"
if [[ -z "${AKS_SSH_PUBLIC_KEY:-}" ]]; then
  [[ -f "${LOCAL_SSH_PUBLIC_KEY}" ]] || {
    echo "AKS_SSH_PUBLIC_KEY is required (local fallback not found: ${LOCAL_SSH_PUBLIC_KEY})" >&2
    exit 1
  }
  AKS_SSH_PUBLIC_KEY="$(<"${LOCAL_SSH_PUBLIC_KEY}")"
fi

az bicep build \
  --file "${ROOT_DIR}/infra/aks/main.bicep" \
  --outfile "${TMPDIR:-/tmp}/wasmagenthq-main.json" >/dev/null
az deployment group create \
  --resource-group "${RESOURCE_GROUP}" \
  --template-file "${ROOT_DIR}/infra/aks/main.bicep" \
  --parameters \
    location="${LOCATION}" \
    clusterName="${CLUSTER_NAME}" \
    kubernetesVersion="${KUBERNETES_VERSION}" \
    acrName="${ACR_NAME}" \
    adminSshPublicKey="${AKS_SSH_PUBLIC_KEY}" \
  --output table

echo "Provisioned disposable POC infrastructure in ${RESOURCE_GROUP}; no role assignments were attempted."
