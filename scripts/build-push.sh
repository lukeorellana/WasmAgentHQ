#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="${ROOT_DIR:-$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)}"
: "${ACR_NAME:?ACR_NAME is required}"
ACR_LOGIN_SERVER="${ACR_LOGIN_SERVER:-${ACR_NAME}.azurecr.io}"
CONTROLLER_REPOSITORY="${CONTROLLER_REPOSITORY:-wasmagenthq/controller}"
AGENT_REPOSITORY="${AGENT_REPOSITORY:-wasmagenthq/agent}"
IMAGE_TAG="${IMAGE_TAG:-$(git -C "${ROOT_DIR}" rev-parse --short=12 HEAD)}"
CONTROLLER_CONTEXT="${CONTROLLER_CONTEXT:-${ROOT_DIR}}"
CONTROLLER_DOCKERFILE="${CONTROLLER_DOCKERFILE:-${ROOT_DIR}/crates/control-plane/Dockerfile}"
AGENT_DIR="${AGENT_DIR:-${ROOT_DIR}/agent}"
OUTPUT_ENV="${OUTPUT_ENV:-${ROOT_DIR}/.artifacts/poc-images.env}"

for command in az spin python3; do
  command -v "${command}" >/dev/null || { echo "required command not found: ${command}" >&2; exit 1; }
done
spin_version="$(spin --version)"
if [[ "${spin_version}" != *"4.1.0"* ]]; then
  echo "Spin 4.1.0 is required; found: ${spin_version}" >&2
  exit 1
fi
[[ -f "${CONTROLLER_DOCKERFILE}" ]] || { echo "controller Dockerfile not found: ${CONTROLLER_DOCKERFILE}" >&2; exit 1; }
[[ -d "${AGENT_DIR}" ]] || { echo "agent directory not found: ${AGENT_DIR}" >&2; exit 1; }
CONTROLLER_DOCKERFILE_REL="$(python3 -c 'import os,sys; print(os.path.relpath(os.path.realpath(sys.argv[1]), os.path.realpath(sys.argv[2])))' "${CONTROLLER_DOCKERFILE}" "${CONTROLLER_CONTEXT}")"
[[ "${CONTROLLER_DOCKERFILE_REL}" != ..* ]] || { echo "controller Dockerfile must be inside CONTROLLER_CONTEXT" >&2; exit 1; }

agent_tag="${ACR_LOGIN_SERVER}/${AGENT_REPOSITORY}:${IMAGE_TAG}"

# ACR Tasks performs the native Linux/amd64 build because the deployment host
# is not required to have a working Docker daemon.
az acr build \
  --registry "${ACR_NAME}" \
  --platform linux/amd64 \
  --file "${CONTROLLER_DOCKERFILE_REL}" \
  --image "${CONTROLLER_REPOSITORY}:${IMAGE_TAG}" \
  "${CONTROLLER_CONTEXT}"

# Do not allow an inherited xtrace setting to disclose the admin password.
set +x
ACR_USERNAME="$(az acr credential show --name "${ACR_NAME}" --query username -o tsv)"
ACR_PASSWORD="$(az acr credential show --name "${ACR_NAME}" --query 'passwords[0].value' -o tsv)"
[[ -n "${ACR_USERNAME}" && -n "${ACR_PASSWORD}" ]] || { echo "ACR admin credentials are unavailable" >&2; exit 1; }
printf '%s' "${ACR_PASSWORD}" | spin registry login \
  --username "${ACR_USERNAME}" \
  --password-stdin "${ACR_LOGIN_SERVER}"
unset ACR_PASSWORD

(
  cd "${AGENT_DIR}"
  spin build
  spin registry push "${agent_tag}"
)

CONTROLLER_DIGEST="$(az acr repository show --name "${ACR_NAME}" --image "${CONTROLLER_REPOSITORY}:${IMAGE_TAG}" --query digest -o tsv)"
AGENT_DIGEST="$(az acr repository show --name "${ACR_NAME}" --image "${AGENT_REPOSITORY}:${IMAGE_TAG}" --query digest -o tsv)"
for digest in "${CONTROLLER_DIGEST}" "${AGENT_DIGEST}"; do
  [[ "${digest}" =~ ^sha256:[0-9a-f]{64}$ ]] || { echo "registry returned invalid digest: ${digest}" >&2; exit 1; }
done

CONTROLLER_IMAGE="${ACR_LOGIN_SERVER}/${CONTROLLER_REPOSITORY}:${IMAGE_TAG}@${CONTROLLER_DIGEST}"
AGENT_IMAGE="${ACR_LOGIN_SERVER}/${AGENT_REPOSITORY}:${IMAGE_TAG}@${AGENT_DIGEST}"
mkdir -p "$(dirname "${OUTPUT_ENV}")"
umask 077
{
  printf 'ACR_NAME=%q\n' "${ACR_NAME}"
  printf 'ACR_LOGIN_SERVER=%q\n' "${ACR_LOGIN_SERVER}"
  printf 'CONTROLLER_IMAGE=%q\n' "${CONTROLLER_IMAGE}"
  printf 'CONTROLLER_DIGEST=%q\n' "${CONTROLLER_DIGEST}"
  printf 'AGENT_IMAGE=%q\n' "${AGENT_IMAGE}"
  printf 'AGENT_DIGEST=%q\n' "${AGENT_DIGEST}"
} >"${OUTPUT_ENV}"
echo "Wrote immutable image references to ${OUTPUT_ENV}"
