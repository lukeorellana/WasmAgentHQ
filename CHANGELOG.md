# Changelog

This project follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## [0.1.0] - Public Developer Preview

### Added

- Kubernetes controller and Spin HTTP/JSON Wasm agent contract.
- PostgreSQL Execution Journal with durable attempts, checkpoints, leases,
  results, retries, delegation, and retained task history.
- Capability Gateway with attempt-fenced capability tokens, spend caps,
  opt-in provider adapters, and provider credentials isolated in the gateway.
- Durable human approval holds: tasks pause in `WaitingApproval` until an
  authenticated approver resumes or rejects the operation.
- Shared `crates/wasm-worker` runtime with bounded LRU compiled-component
  caching, single-flight compilation, disk-backed `.cwasm` reload, and
  Prometheus `/metrics` plus health endpoints.
- `@wasmagenthq/client` TypeScript SDK and the runtime-independent
  `RuntimeBackendAdapter` seam for later execution backends.
- Rust and TypeScript starter agents and zero-key local demos.
- Helm chart and OCI release planning for the controller and Wasm worker,
  reproducible release dry-runs, and immutable digest verification.
- Reproducible 15-minute kind + Cilium small-node validation profiles for
  `small-2g`, `small-4g`, and `medium-8g`, including live small-node receipts
  when the manual workflow is separately authorized and executed.
- Public Developer Preview release notes, public-export audit,
  clean-room quickstart evidence, and Apache-2.0 license hygiene.

### Limitations

- Preview interfaces may change. The Application API is single-operator scoped,
  not a boundary for arbitrary hostile tenants.
- Not production-ready, not arbitrary hostile multi-tenant safe, and no
  exactly-once external-effects guarantee is provided.
- The prepared-cluster quickstart timing remains distinct from local timing;
  publication, deployment, live conformance, and service activation require
  separate operational decisions.
