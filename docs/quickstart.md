# Quickstart

Choose your path:
- **[From a Blank Kubernetes Cluster to Running WasmAgentHQ](#from-a-blank-kubernetes-cluster-to-running-wasmagenthq)** — Install the published `v0.1.0` Helm chart, PostgreSQL journal, control plane, and a Wasm agent on any Kubernetes cluster (`kind`, `k3s`, `EKS`, `GKE`, `AKS`, or bare metal).
- **[Shared Wasmtime Worker (Local)](#shared-wasmtime-worker-quickstart-local)** — Run the lightweight shared Wasmtime worker on your laptop with zero cloud accounts.
- **[Local Zero-Key Starter Demos](#local-zero-key-demos)** — Run the Rust and TypeScript starter agents locally with deterministic fixtures.

---

## From a Blank Kubernetes Cluster to Running WasmAgentHQ

Follow these steps to go from a blank Kubernetes cluster (Kubernetes `>= 1.29`, `containerd`, a default `StorageClass`, and a CNI that enforces `NetworkPolicy` such as Cilium or Calico) to a running WasmAgentHQ installation using the published `v0.1.0` `ghcr.io` artifacts.

> **Prerequisites on your workstation:** `kubectl`, `helm` (`>= 3.14`), and `openssl`.

### Step 1 — Create the Namespace and Secrets

Generate random secrets for PostgreSQL and the control plane's task tokens, then store them in `wasmagenthq-secrets`:

```sh
kubectl create namespace wasmagenthq-system

PG_PASS="$(openssl rand -hex 32)"
TOKEN_SECRET="$(openssl rand -hex 32)"
APP_TOKEN="$(openssl rand -hex 24)"

kubectl -n wasmagenthq-system create secret generic wasmagenthq-secrets \
  --from-literal=postgres-password="$PG_PASS" \
  --from-literal=task-token-secret="$TOKEN_SECRET" \
  --from-literal=database-url="postgresql://wasmagenthq:${PG_PASS}@wasmagenthq-wasmagenthq-postgresql:5432/wasmagenthq" \
  --from-literal=app-api-callers-json="[{\"appId\":\"quickstart\",\"allowedAgents\":[\"researcher\",\"coordinator\"],\"currentToken\":\"${APP_TOKEN}\"}]"
```

### Step 2 — Discover Your Cluster's API Server CIDR and Storage Class

WasmAgentHQ installs strict Kubernetes `NetworkPolicy` rules by default. Read your cluster's API server endpoint IP and default `StorageClass` so the controller can reach the Kubernetes API and PostgreSQL can claim durable storage:

```sh
API_IP="$(kubectl -n default get endpoints kubernetes -o jsonpath='{.subsets[0].addresses[0].ip}')"
API_PORT="$(kubectl -n default get endpoints kubernetes -o jsonpath='{.subsets[0].ports[0].port}')"
STORAGE_CLASS="$(kubectl get storageclass -o jsonpath='{.items[?(@.metadata.annotations.storageclass\.kubernetes\.io/is-default-class=="true")].metadata.name}')"

echo "API=${API_IP}:${API_PORT}  StorageClass=${STORAGE_CLASS}"
```

### Step 3 — Install WasmAgentHQ `v0.1.0` with Helm

Install the published `v0.1.0` Helm chart and digest-pinned controller image directly from `ghcr.io` (no local Docker build required):

```sh
helm upgrade --install wasmagenthq \
  oci://ghcr.io/lukeorellana/charts/wasmagenthq \
  --version 0.1.0 \
  --namespace wasmagenthq-system \
  --set-string controller.image.repository=ghcr.io/lukeorellana/wasmagenthq/controller \
  --set-string controller.image.digest=sha256:9df06e597c4d3895e8ba7f6dd8b8ab0b262f20a54806c4256161e1ef73fea667 \
  --set-json 'imagePullSecrets=[]' \
  --set-string "postgresql.storageClassName=${STORAGE_CLASS}" \
  --set appApi.enabled=true \
  --set-string appApi.allowedNamespace=wasmagenthq-system \
  --set-json "networkPolicy.kubernetesApiCidrs=[\"${API_IP}/32\"]" \
  --set-json "networkPolicy.kubernetesApiPorts=[${API_PORT}]" \
  --wait --timeout 5m
```

Verify that both the control plane and PostgreSQL 17 are `Running`:

```sh
kubectl -n wasmagenthq-system get pods
```

### Step 4 — Deploy the Shared Wasmtime Worker (Fastest) or SpinKube

Choose how you want to execute WebAssembly agents on your cluster:

- **Option A — Shared Wasmtime Worker (works on any Kubernetes node, no node-level shim install needed):**
  Deploy the published `v0.1.0` shared Wasmtime worker (`ghcr.io/lukeorellana/wasmagenthq/wasm-worker@sha256:bea11f866ed45ef0731f2ebb1377ed813c578b84d223c0576d5a0ba2bbac6e46`). See `scripts/run-k8s-small-node-validation.py` for the complete `Deployment` + `Service` manifest.
- **Option B — SpinKube (`wasmtime-spin-v2` RuntimeClass):**
  If you want SpinKube to schedule each `WasmAgent` as a `SpinApp`, run the pinned bootstrap script on your target node:

  ```sh
  NODE_NAME="$(kubectl get nodes -o jsonpath='{.items[0].metadata.name}')"
  SPIN_EXECUTOR_NAMESPACE=wasmagenthq-system scripts/bootstrap-spinkube.sh "$NODE_NAME"
  kubectl get runtimeclass wasmtime-spin-v2
  ```

### Step 5 — Register a `WasmAgent` and Submit Your First Durable Task

Apply a `WasmAgent` custom resource using the published `v0.1.0` Rust Researcher Wasm artifact:

```sh
kubectl -n wasmagenthq-system apply -f - <<'EOF'
apiVersion: agents.wasmagenthq.io/v1alpha1
kind: WasmAgent
metadata:
  name: researcher
spec:
  image: ghcr.io/lukeorellana/wasmagenthq/researcher-rust@sha256:d3c48d44844e6eef65677c51b1d4fa791e0e925e65a305114634360e7f5ea3c8
  serviceName: researcher
  capabilities: []
  limits:
    maxDurationSeconds: 120
    maxChildTasks: 0
    maxModelTokens: 0
EOF
```

Port-forward the Application API and submit a durable task:

```sh
kubectl -n wasmagenthq-system port-forward svc/wasmagenthq-wasmagenthq-controller 8090:8090 &

curl -sS -X POST http://127.0.0.1:8090/v1/tasks \
  -H "Authorization: Bearer ${APP_TOKEN}" \
  -H "Content-Type: application/json" \
  -H "Idempotency-Key: first-task-001" \
  -d '{"agent":"researcher","input":{"question":"Explain durable WebAssembly agents."}}'
```

You can inspect task state anytime with `GET /v1/tasks/{taskId}`, pause for human approval via `POST /v1/tasks/{taskId}/transition`, or connect from TypeScript using [`@wasmagenthq/client`](../packages/client/README.md).

### Step 6 — Safe Uninstall (Preserves PostgreSQL History)

```sh
helm uninstall wasmagenthq -n wasmagenthq-system
```

By default, the PostgreSQL PVC is retained so your Execution Journal history survives uninstalls. See [OCI release and installation](oci-release-and-install.md) for reinstall and upgrade instructions, and [Portable Kubernetes installation](portable-kubernetes-installation.md) for isolated `kind` + Cilium conformance testing.

---

## Local Researcher Starters & Zero-Key Demos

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
