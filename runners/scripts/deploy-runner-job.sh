#!/usr/bin/env bash
# Update the WasmAgentHQ Azure Container Apps Job to an immutable image tag.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=/dev/null
source "${SCRIPT_DIR}/../config.env"

IMAGE_REF="${1:-}"
if [ -z "${IMAGE_REF}" ]; then
  echo "ERROR: pass the full immutable image reference as the first argument." >&2
  exit 1
fi

echo "Updating ${CONTAINER_APPS_JOB} to ${IMAGE_REF}"
az containerapp job update \
  --name "${CONTAINER_APPS_JOB}" \
  --resource-group "${RESOURCE_GROUP}" \
  --image "${IMAGE_REF}" \
  --replica-timeout "${REPLICA_TIMEOUT}" \
  --cpu "${RUNNER_CPU}" \
  --memory "${RUNNER_MEMORY}" \
  --output none

APPLIED_IMAGE="$(az containerapp job show \
  --name "${CONTAINER_APPS_JOB}" \
  --resource-group "${RESOURCE_GROUP}" \
  --query "properties.template.containers[0].image" -o tsv)"
APPLIED_TIMEOUT="$(az containerapp job show \
  --name "${CONTAINER_APPS_JOB}" \
  --resource-group "${RESOURCE_GROUP}" \
  --query "properties.configuration.replicaTimeout" -o tsv)"

echo "  image           = ${APPLIED_IMAGE}"
echo "  replica timeout = ${APPLIED_TIMEOUT}s"

if [ "${APPLIED_IMAGE}" != "${IMAGE_REF}" ]; then
  echo "ERROR: job still points at ${APPLIED_IMAGE}" >&2
  exit 1
fi
if [ "${APPLIED_TIMEOUT}" -lt 7200 ]; then
  echo "ERROR: replica timeout ${APPLIED_TIMEOUT}s is below 7200s" >&2
  exit 1
fi
