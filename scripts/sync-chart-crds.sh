#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="${ROOT_DIR:-$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)}"
SOURCE_DIR="${ROOT_DIR}/config/crd"
DEST_DIR="${ROOT_DIR}/charts/wasmagenthq/crds"
MODE="${1:-sync}"

if [[ "${MODE}" != "sync" && "${MODE}" != "--check" ]]; then
  echo "usage: $0 [--check]" >&2
  exit 2
fi
if [[ ! -d "${SOURCE_DIR}" ]]; then
  echo "CRD source directory does not exist: ${SOURCE_DIR}" >&2
  exit 1
fi

shopt -s nullglob globstar
sources=("${SOURCE_DIR}"/**/*.yaml "${SOURCE_DIR}"/**/*.yml)
if (( ${#sources[@]} == 0 )); then
  echo "no CRD YAML files found under ${SOURCE_DIR}" >&2
  exit 1
fi

tmp="$(mktemp -d)"
trap 'rm -rf "${tmp}"' EXIT
for source in "${sources[@]}"; do
  destination="${tmp}/$(basename "${source}")"
  if [[ -e "${destination}" ]]; then
    echo "duplicate CRD basename: $(basename "${source}")" >&2
    exit 1
  fi
  cp "${source}" "${destination}"
done

if [[ "${MODE}" == "--check" ]]; then
  if [[ ! -d "${DEST_DIR}" ]] || ! diff -ruN "${tmp}" "${DEST_DIR}"; then
    echo "chart CRDs are stale; run scripts/sync-chart-crds.sh after integration" >&2
    exit 1
  fi
  echo "chart CRDs match config/crd"
  exit 0
fi

mkdir -p "${DEST_DIR}"
for old in "${DEST_DIR}"/*.yaml "${DEST_DIR}"/*.yml; do
  rm -f "${old}"
done
cp "${tmp}"/* "${DEST_DIR}/"
echo "synced ${#sources[@]} CRD file(s) into ${DEST_DIR}"
