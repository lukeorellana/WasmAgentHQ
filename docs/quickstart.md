# Researcher quickstart

The local Rust and TypeScript starter components implement the existing
`Invocation` / `InvocationOutcome` HTTP contract. They call the private
Capability Gateway with a short-lived bearer task token, not provider keys.
See the [Rust](../examples/researcher-rust/README.md),
[TypeScript](../examples/researcher-ts/README.md), and
[consumer](../examples/consumer-ts/README.md) instructions.

The consumer opts in to `research-v1`. Its question is dispatched to the
agent and may be retained in delegated task history; use synthetic,
non-sensitive input. The deterministic gateway produces illustrative,
unverified citations.

## Local zero-key demos

Prerequisites: Rust with `wasm32-wasip1`, Node.js 20.19+, Spin 4.1.0, and a
local PostgreSQL test database. Install the example dependencies once:

```sh
npm --prefix examples/researcher-ts ci
npm --prefix examples/consumer-ts ci
export PATH="/opt/hermes/.venv/bin:$PATH"
export CARGO_TARGET_DIR=/tmp/wahq-target-t6
export CARGO_PROFILE_DEV_DEBUG=0
export TEST_DATABASE_URL="postgresql://wasmagenthq_ci@127.0.0.1:55432/wahq_v01_t6"
python3 -B scripts/demos/run-zero-key-demos.py
```

The runner builds the coordinator and both Researcher components, starts local
Spin components and the real application and gateway routers, and uses an
isolated PostgreSQL schema. It drives coordinator delegation to each starter
through the TypeScript consumer, verifies a 403 and Spin outbound-host denial
against a local listener, and reconnects a fresh journal mid-task to replay a
checkpointed search and finish the same task. The isolated schema and child
processes are removed afterward.

The local driver uses real journal transitions but substitutes a local agent
catalog and dispatch loop for the Kubernetes controller and scheduler. The
egress check is Spin's host policy, not a live Kubernetes NetworkPolicy test;
recovery reconnects a journal rather than restarting PostgreSQL or a controller
process. No HTTP handlers or provider responses are mocked. These demos do
not establish deployed-cluster conformance.

## Shared Wasmtime worker quickstart (local)

To run the opt-in shared Wasmtime worker locally with bounded component caching
and Prometheus metrics (zero CallAgent coupling, zero cloud credentials):

```sh
cargo build --locked --manifest-path crates/agent-wit/Cargo.toml --workspace --target wasm32-wasip2 --release
cargo build --locked --manifest-path crates/wasm-worker/Cargo.toml --release
WORKER_BIND_ADDR=127.0.0.1:8080 \
WORKER_ADMIN_TOKEN=local-dev-admin \
WORKER_CATALOG_DIR=crates/agent-wit/target/wasm32-wasip2/release \
WORKER_MAX_CACHED_COMPONENTS=32 \
WORKER_MAX_CACHE_BYTES=134217728 \
GATEWAY_URL=http://127.0.0.1:8081 \
  crates/wasm-worker/target/release/wasmagenthq-wasm-worker
```

Verify health and Prometheus cache metrics at `GET http://127.0.0.1:8080/healthz`
and `GET http://127.0.0.1:8080/metrics`. To exercise the live PostgreSQL 17 +
`@wasmagenthq/client` + `wasm-worker` end-to-end suite, set `TEST_DATABASE_URL`
and run `python3 -B scripts/test-live-callagent-e2e.py`.

For isolated small-node Kubernetes validation (`2 / 4 / 8 GiB` pod cgroup
`memory.max` checks, sustained load, and worker pod-kill recovery), run the
manual GitHub Actions workflow `.github/workflows/k8s-small-node-validation.yml`.

On this host, the incremental zero-key run on 2026-11-29 took **21.231
seconds** wall-clock, including the runner's build commands. This is not a
cluster timing.

## Optional OpenAI-compatible provider

After separate authorization for external inference, set
`GENERAL_MODEL_ENDPOINT`, `GENERAL_MODEL_API_KEY`,
`GENERAL_MODEL_REASONING_MODEL`, `GENERAL_MODEL_FAST_MODEL`, and a positive
`GENERAL_MODEL_HOURLY_TOKEN_LIMIT`, then run the
same command with `--mode openai-compatible`. Only the local trusted gateway
receives the provider key; Spin processes do not inherit it. Search remains
the illustrative deterministic provider. This mode may incur provider charges
and has not been exercised here. Protected `aks`, `azure`, and
`shared-platform` endpoint names are refused.

## Prepared cluster timing

The target of a prepared-cluster quickstart in less than ten minutes remains
**unmeasured and pending**. Local results do not authorize deployment, cluster
conformance, or service activation. Cluster execution is not implemented by
this runner.

For a future separately authorized measurement, start the clock with an
already prepared isolated cluster, durable PostgreSQL, the gateway and
controller running, and the coordinator and researcher artifacts available.
Verify both agents and their capability grants, configure the authenticated
consumer, submit a synthetic question, and stop the clock when its cited
result is returned. Record the elapsed time and environment; do not include
the local timing above as evidence. Never target AKS, Azure, or
`shared-platform` with these demos.
