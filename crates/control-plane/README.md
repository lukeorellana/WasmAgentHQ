# WasmAgentHQ Control Plane

Native Rust control-plane binary combining the Kubernetes controllers, durable PostgreSQL scheduler, internal worker, capability gateway, and SpinKube runtime adapter.

## Runtime contract

- Watches `WasmAgent` and `AgentTask` `agents.wasmagenthq.io/v1alpha1` resources.
- Server-side applies digest-pinned `core.spinkube.dev/v1alpha1` `SpinApp` resources with one replica, autoscaling disabled, `containerd-shim-spin`, and ClusterIP-only service exposure. Outbound hosts remain part of the signed Spin artifact rather than controller configuration.
- Uses PostgreSQL database time, expiring leases, and monotonically increasing attempt fences. Dispatch is at least once; stale attempts cannot checkpoint or commit.
- Dispatches with concurrency 1 to `http://<service>.<namespace>.svc.cluster.local/v1/invoke`.
- Mints 60-second HS256 task tokens scoped to task UID, agent/image digest, attempt fence, audience, and the persisted capability snapshot.
- Serves `GET /healthz`, `POST /v1/capabilities/model.invoke`, and `POST /v1/capabilities/web.search`.

## Configuration

Required:

- `DATABASE_URL`: PostgreSQL connection URL.
- `TASK_TOKEN_SECRET`: at least 32 bytes; mount from a Kubernetes Secret.

Optional:

- `BIND_ADDR` (default `0.0.0.0:8080`)
- `AGENT_NAMESPACE` (default `default`)
- `HOSTNAME` (worker lease owner; random UUID fallback)
- `RUST_LOG`

## Build and test

From `crates/control-plane`:

```sh
cargo fmt --all -- --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test --all-targets
cargo build --release
```

Apply CRDs from `config/crd/`. Build the image from the repository root:

```sh
docker build -f crates/control-plane/Dockerfile -t wasmagenthq-control-plane:dev .
```

## PostgreSQL test boundary

State-machine tests exercise fencing, replay, delegation, parent resume, and cancellation without a database. SQL is compiled through typed runtime row mappings and the checked-in migration is contract-tested. Run migrations and end-to-end SQL behavior against a real PostgreSQL instance in deployment CI; local execution requires an available PostgreSQL server or Docker daemon.
