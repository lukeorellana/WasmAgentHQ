#!/usr/bin/env bash
# Smoke test for the WasmAgentHQ self-hosted runner image.
set -euo pipefail

CHECKS=(
  "rustc --version"
  "cargo --version"
  "rustfmt --version"
  "cargo clippy --version"
  "node --version"
  "npm --version"
  "helm version --short"
  "kubectl version --client"
  "spin --version"
  "az version"
  "az bicep version"
  "python3 --version"
  "pip3 --version"
  "psql --version"
  "pg_isready --version"
  "pg_restore --version"
  "shellcheck --version"
  "gh --version"
  "jq --version"
)

failures=0
for entry in "${CHECKS[@]}"; do
  read -r -a parts <<<"$entry"
  cmd="${parts[0]}"
  if ! command -v "$cmd" >/dev/null 2>&1; then
    echo "MISSING:  $cmd"
    failures=$((failures + 1))
    continue
  fi
  if version_output="$("${parts[@]}" 2>&1)"; then
    printf 'OK:       %-14s %s\n' "$cmd" "$(printf '%s' "$version_output" | head -n 1)"
  else
    echo "FAILED:   '$entry' returned nonzero"
    failures=$((failures + 1))
  fi
done

if ! rustup target list --installed | grep -qx 'wasm32-wasip1'; then
  echo "MISSING:  rust target wasm32-wasip1"
  failures=$((failures + 1))
else
  echo "OK:       rust-target    wasm32-wasip1"
fi

if [ "$failures" -ne 0 ]; then
  echo "Smoke test FAILED: ${failures} check(s) failed." >&2
  exit 1
fi

# Prove unprivileged local PostgreSQL 17 actually starts, accepts queries, and stops.
PGDATA="$(mktemp -d)"
PGLOG="$(mktemp)"
export PGDATA PGLOG PGPORT=55432
trap '/usr/local/bin/local-postgres.sh stop; rm -f "$PGLOG"' EXIT
/usr/local/bin/local-postgres.sh start
psql --host 127.0.0.1 --port 55432 --username wasmagenthq_ci --dbname wasmagenthq_ci \
  --tuples-only --no-align --command 'SELECT 1;' | grep -qx '1'
/usr/local/bin/local-postgres.sh stop
echo "OK:       postgres-17    local initdb/start/query/stop verified"
echo "Smoke test PASSED."
