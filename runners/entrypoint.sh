#!/usr/bin/env bash
# Entrypoint for the WasmAgentHQ ephemeral self-hosted runner.
set -euo pipefail

log() {
  printf '[entrypoint] %s\n' "$*"
}

fail() {
  log "ERROR: $*"
  exit 1
}

[ -n "${GITHUB_PAT:-}" ] || fail "GITHUB_PAT is not set."
[ -n "${GH_URL:-}" ] || fail "GH_URL is not set."
[ -n "${REGISTRATION_TOKEN_API_URL:-}" ] || fail "REGISTRATION_TOKEN_API_URL is not set."

REMOVE_TOKEN_API_URL="${REMOVE_TOKEN_API_URL:-${REGISTRATION_TOKEN_API_URL%registration-token}remove-token}"

mint_token() {
  curl -X POST -fsSL \
    -H 'Accept: application/vnd.github.v3+json' \
    -H "Authorization: Bearer ${GITHUB_PAT}" \
    -H 'X-GitHub-Api-Version: 2022-11-28' \
    "$1" | jq -r '.token // empty'
}

RUNNER_CONFIGURED=0
cleanup() {
  trap - EXIT INT TERM
  if [ "$RUNNER_CONFIGURED" -eq 1 ]; then
    log "Deregistering runner..."
    local remove_token=""
    if remove_token="$(mint_token "$REMOVE_TOKEN_API_URL")" && [ -n "$remove_token" ]; then
      ./config.sh remove --token "$remove_token" ||
        log "Runner deregistration reported an error; continuing."
    else
      log "Could not obtain a removal token; manual cleanup may be required."
    fi
  fi
}
trap cleanup EXIT INT TERM

python3 /home/runner/check-runtime.py

log "Requesting runner registration token..."
REGISTRATION_TOKEN="$(mint_token "$REGISTRATION_TOKEN_API_URL")" ||
  fail "Registration-token API call failed."
[ -n "$REGISTRATION_TOKEN" ] ||
  fail "Registration-token API returned no token."

LABELS_ARG=()
if [ -n "${RUNNER_LABELS:-}" ]; then
  LABELS_ARG=(--labels "$RUNNER_LABELS")
fi

log "Configuring ephemeral runner..."
./config.sh \
  --url "$GH_URL" \
  --token "$REGISTRATION_TOKEN" \
  --unattended \
  --ephemeral \
  "${LABELS_ARG[@]}"
RUNNER_CONFIGURED=1

log "Starting runner for one ephemeral job..."
./run.sh
