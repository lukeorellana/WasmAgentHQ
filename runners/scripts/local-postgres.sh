#!/usr/bin/env bash
# Start or stop an unprivileged local PostgreSQL 17 cluster for CI jobs.
set -euo pipefail

ACTION="${1:-}"
PGDATA="${PGDATA:-/tmp/wasmagenthq-pgdata}"
PGLOG="${PGLOG:-/tmp/wasmagenthq-postgres.log}"
PGPORT="${PGPORT:-5432}"
PGUSER="${POSTGRES_USER:-wasmagenthq_ci}"
PGDB="${POSTGRES_DB:-wasmagenthq_ci}"
PGBIN="/usr/lib/postgresql/17/bin"

case "${ACTION}" in
  start)
    rm -rf "${PGDATA}"
    mkdir -p "${PGDATA}" /tmp/pg-socket
    chmod 0700 "${PGDATA}"
    "${PGBIN}/initdb" \
      --pgdata="${PGDATA}" \
      --username="${PGUSER}" \
      --auth=trust \
      --encoding=UTF8 \
      --no-locale >/dev/null
    "${PGBIN}/pg_ctl" \
      -D "${PGDATA}" \
      -l "${PGLOG}" \
      -o "-h 127.0.0.1 -p ${PGPORT} -k /tmp/pg-socket" \
      start >/dev/null
    for _ in $(seq 1 30); do
      if "${PGBIN}/pg_isready" --quiet --host 127.0.0.1 --port "${PGPORT}" --username "${PGUSER}"; then
        break
      fi
      sleep 1
    done
    "${PGBIN}/pg_isready" --quiet --host 127.0.0.1 --port "${PGPORT}" --username "${PGUSER}"
    "${PGBIN}/createdb" --host 127.0.0.1 --port "${PGPORT}" --username "${PGUSER}" "${PGDB}"
    "${PGBIN}/pg_isready" --host 127.0.0.1 --port "${PGPORT}" --username "${PGUSER}" --dbname "${PGDB}"
    ;;
  stop)
    if [ -d "${PGDATA}" ]; then
      "${PGBIN}/pg_ctl" -D "${PGDATA}" -m immediate stop >/dev/null 2>&1 || true
      rm -rf "${PGDATA}"
    fi
    ;;
  *)
    echo "Usage: local-postgres.sh {start|stop}" >&2
    exit 1
    ;;
esac
