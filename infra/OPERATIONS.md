# POC deployment and conformance operations

No command in this document has been run against Azure or Kubernetes as part of
repository validation. Provisioning and deployment are explicit, destructive
operator actions.

## Pinned platform

| Component | Version |
|---|---:|
| AKS | 1.34 |
| cert-manager | 1.20.0 |
| Runtime Class Manager | 0.2.0 |
| containerd-shim-spin | 0.26.0 |
| Spin Operator | 0.6.1 |
| Spin CLI | 4.1.0 |
| PostgreSQL | 17.6 |

AKS uses one Ubuntu Linux `Standard_D2s_v5` system node. Ubuntu is intentional:
Runtime Class Manager installs and configures the shim on the host, which is not
compatible with an immutable node OS. Azure CNI Overlay plus Cilium is enabled
so Kubernetes `NetworkPolicy` resources are enforced.

The shim bootstrap downloads the official v0.26.0 Runtime Class Manager Shim
asset and verifies its whole-file SHA-256 before applying it. It labels only the
node names passed to it and requires `.status.nodesReady` to equal that count.

## Image digest update and verification

All repo-owned build bases, deployed workloads, bootstrap workloads, and curl
probe images use readable `tag@sha256:<index>` references. The two mutable ACR
references in `scripts/build-push.sh` are push destinations only: each pushed tag
is resolved through ACR and the deployment output is `tag@digest`. No deployment
reference is allowlisted.

### 1. Query the registry and architecture

Immediately before changing a pin, query the tag through the OCI Distribution
API. Authenticate first when the registry challenges for a bearer token, send an
index/list `Accept` header, and record the `Docker-Content-Digest` response:

```bash
curl --fail --silent --show-error --head \
  --header 'Accept: application/vnd.oci.image.index.v1+json, application/vnd.docker.distribution.manifest.list.v2+json' \
  "https://REGISTRY/v2/REPOSITORY/manifests/TAG"
docker buildx imagetools inspect REGISTRY/REPOSITORY:TAG
scripts/verify-registry-image.py \
  REGISTRY/REPOSITORY:TAG@sha256:TOP_LEVEL_INDEX_DIGEST
```

Inspect the returned index's `manifests[].platform`; it must include
`linux/amd64`, matching the AKS Linux system pool and controller ACR build. Pin
the top-level multi-architecture index digest, not the selected amd64 child
manifest digest. A single-platform manifest or a tag whose chart override cannot
render as `tag@digest` is a blocker; do not guess or substitute a digest.
Run `verify-registry-image.py` separately for every changed readable pin. It
queries the tag (the part before `@`), hashes the returned raw index to prove the
tag-to-digest association, and requires a `linux/amd64` platform entry. Its
`--manifest-file` mode is only for deterministic offline tests, not release
acceptance.

### 2. Update every owning surface

Update the Dockerfile `FROM` line, `charts/wasmagenthq/values.yaml`, curl image
constants, and the SpinKube chart tag overrides together. For cert-manager,
update the release manifest checksum, the three static images, and the dynamic
ACME solver image maps in
`scripts/pin-cert-manager-images.py`; the bootstrap verifies the downloaded file
before that tool rewrites its image fields. Keep the readable tag paired with
the digest returned for that exact tag.

The only mutable-reference exceptions are the controller ACR Tasks `--image`
destination and the agent `spin registry push` destination in
`scripts/build-push.sh`. Any new exception requires a scanner change with a
path, exact construct, and push-only rationale.

### 3. Render and run static contracts

```bash
uv run --with-requirements infra/requirements.txt scripts/check-image-pins.py
scripts/bootstrap-spinkube.sh --render > /tmp/wasmagenthq-spinkube-rendered.yaml
helm lint charts/wasmagenthq
helm template image-contract charts/wasmagenthq \
  --namespace wasmagenthq-system \
  --set-string controller.image.repository=example.invalid/controller:contract \
  --set-string controller.image.digest=sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa \
  --set-string 'networkPolicy.kubernetesApiCidrs[0]=203.0.113.42/32' \
  > /tmp/wasmagenthq-rendered.yaml
uv run --with-requirements infra/requirements.txt \
  python3 -m unittest discover -s infra/tests -v
```

The SpinKube render must show the RCM manager image, the
`SHIM_DOWNLOADER_IMAGE` used by its dynamically created init container, the
`SHIM_NODE_INSTALLER_IMAGE` used by its privileged installer Job, and the Spin
Operator image, all pinned. The cert-manager contract runs the pinning tool on a
manifest fixture and rejects missing or additional images.

### 4. Deploy only after the static gate

Use the Local deployment sequence below. `deploy-poc.sh` reads back the
controller, PostgreSQL, direct SpinApp, and disposable curl gate images. The
bootstrap reads back cert-manager (all three Deployments plus the controller's
solver argument), RCM manager and dynamic image environment, relevant installer
Jobs, and Spin Operator before returning success. Zero installer Jobs is valid
after a no-op install or safe cleanup because pinned manager environment,
`Shim.status.nodesReady`, and RuntimeClass readback remain mandatory.

A historical completed RCM Job with mutable images blocks acceptance and is never
deleted by automation. The parent operator may remove only the exact named Job
after all of these preconditions hold: capture its YAML, events, and pod logs as
evidence; confirm its owner is `Shim/spin-v2`; confirm `status.active` is zero and
`status.succeeded` is at least one; confirm the RCM Deployment is Available and
its manager, downloader, and installer values match the pins; confirm
`Shim/spin-v2.status.nodesReady` equals the named-node count; and confirm
RuntimeClass `wasmtime-spin-v2` exists. If any precondition is false or unknown,
do not delete the Job. Never delete an active installer Job.

### 5. Read back the live objects

After deployment, inspect the exact desired image fields. These are read-only
examples; select the intended kube context before running them:

```bash
kubectl get deployment -n cert-manager -o jsonpath='{range .items[*]}{.metadata.name}{"\t"}{.spec.template.spec.containers[*].image}{"\n"}{end}'
kubectl get deployment -n runtime-class-manager -o yaml
kubectl get jobs -n runtime-class-manager -o yaml
kubectl get deployment -n spin-operator spin-operator-controller-manager -o yaml
kubectl get statefulset -n wasmagenthq-system -o jsonpath='{range .items[*]}{.metadata.name}{"\t"}{.spec.template.spec.containers[*].image}{"\n"}{end}'
kubectl get spinapps -n wasmagenthq-system -o jsonpath='{range .items[*]}{.metadata.name}{"\t"}{.spec.image}{"\n"}{end}'
```

Compare the workload or SpinApp spec image with the intended `tag@index-digest`.
Do not compare it to `containerStatuses[].imageID`: kubelet may report the
selected linux/amd64 child digest there. Require every current and historical
repo-owned SpinApp image to contain `@sha256:` but do not require historical
revisions to equal the newest agent image. **Retain referenced revision SpinApps**;
never delete one merely to make the current deployment's image set look uniform.
Azure-managed `kube-system` images are outside this repository's ownership.

## Integration inputs

This infrastructure branch expects the integrated application tree to supply:

- `config/crd/*.yaml` for `WasmAgent` and `AgentTask`;
- a native controller Dockerfile at `crates/control-plane/Dockerfile` (override with
  `CONTROLLER_DOCKERFILE` and `CONTROLLER_CONTEXT`);
- a Spin 4.1.0 application at `agent` (override with `AGENT_DIR`);
- the controller health route `/healthz` on port 8080;
- the agent routes `/healthz` and `POST /v1/invoke`;
- controller logs containing `task_id`, an agent identifier, and `attempt`; and
- CRD fields compatible with the accepted high-level design examples.

`scripts/sync-chart-crds.sh` copies CRDs from `config/crd` to the chart's
`crds/` directory. `--check` is the CI drift gate. CRDs are deliberately not
forked or hand-maintained in this infrastructure change.

## Local deployment sequence

Required environment values:

```text
AKS_SSH_PUBLIC_KEY   OpenSSH public key, used only while provisioning
POSTGRES_PASSWORD    POC database password, at least 32 bytes
TASK_TOKEN_SECRET    task-token signing secret, at least 32 bytes
```

For a local run only, `provision-infra.sh` reads
`/opt/data/home/.ssh/wasmagenthq-poc.pub` when `AKS_SSH_PUBLIC_KEY` is unset.
`deploy-poc.sh` may reuse a current-user-owned, mode-protected
`.artifacts/deployment-secrets.env`; it never creates or rotates that file.

The scripts default to existing resource group `rg-playground`, location
`eastus2`, cluster `wasmagenthq-poc`, and available registry name
`wasmagenthq3babc8a390`.

```bash
scripts/provision-infra.sh
scripts/build-push.sh
scripts/deploy-poc.sh
set -a
source .artifacts/deployment-gates.env
set +a
scripts/conformance.sh
```

The native image is built remotely with `az acr build`; a local Docker daemon is
not required. The Spin artifact is built and pushed with Spin 4.1.0. Registry
digests are then read back from ACR and are the only image references passed to
Helm and the gate resources.

The deploy script performs a direct private ClusterIP SpinApp HTTP gate first,
then installs the chart, creates schema-valid `coordinator` and `researcher`
`WasmAgent` resources, verifies the runtime adapter created both SpinApps, and
submits an `AgentTask` to the coordinator. It creates no Ingress. The chart does
not install a competing static agent SpinApp. With `PRIORITY_CLASS_NAME` set,
the chart and admission webhook are installed before the direct gate. Configure
`RETIREMENT_KONNECTIVITY_INGRESS=true` or provide verified, comma-separated
exact API-server CIDRs in `RETIREMENT_API_SERVER_INGRESS_CIDRS`; existing Helm
CIDRs are retained when the variable is unset.

Changing `POSTGRES_NAME_OVERRIDE` on an existing release would change the
StatefulSet and PVC names and leave the existing journal behind. The script
unconditionally refuses a deployment when an existing PostgreSQL StatefulSet in
the namespace has a different name than the target `POSTGRES_HOST`; choose
`POSTGRES_NAME_OVERRIDE` before initial installation or migrate into a fresh
namespace and verify parity with `scripts/verify-postgres-restore.py`.
`KEYLESS_ACR_PULL=true` always omits pull secrets, even if
`AGENT_IMAGE_PULL_SECRET` is set. Otherwise, set `AGENT_IMAGE_PULL_SECRET` to an
existing secret or an empty value; if unset, the default POC mode manages
`acr-pull`.

## Security exception and traffic model

Because the current deployment identity cannot create `AcrPull` role
assignments, the disposable POC enables the ACR admin account. The deploy script
creates the `acr-pull` image pull secret in the one application namespace. It is
referenced as `imagePullSecrets`, never mounted or injected into the agent. This
exception must not be used in production.

All application pods are ingress/egress denied by default. Spin agent pods can
reach DNS and the private controller on TCP 8080 only. The trusted controller
can reach PostgreSQL, the agent HTTP service, and TCP 443 for the managed
Kubernetes API. The conformance harness proves a Spin-labeled direct Internet
probe fails.

## Operational metrics and recovery

Metrics are off by default. To enable the dedicated plaintext Prometheus text
endpoint, set `metrics.enabled=true`, keep `networkPolicy.enabled=true`, and
set `metrics.allowedNamespace` to the trusted scraper namespace. Optionally
restrict scrapers further with `metrics.allowedPodLabels`. The controller
Service exposes TCP 9090; the separate listener serves only `GET /metrics`.
Verify the CNI enforces NetworkPolicy and that the scraper's own egress permits
this connection. Spin Pods retain egress to the controller on TCP 8080 only;
the capability gateway never serves metrics. Do not select an untrusted
namespace as a scraper. This is plaintext, not an authenticated public endpoint.
Outside Helm, `METRICS_ENABLED=true` enables `METRICS_BIND_ADDR` (default
`127.0.0.1:9090`). Listener port conflicts are rejected at startup.

The in-process atomic registry adds no collector, sidecar or node. It resets on
restart and is not the durable journal. The first 512 distinct valid DNS-1123
agent names retain their own series until restart; further valid names share
`_overflow`, while invalid names share `invalid`. The counter
`wasmagenthq_metrics_agent_series_overflow_total` counts metric updates mapped
to the overflow series, not distinct names. Monitor it for lost per-agent detail.
Other labels are finite enums; task IDs, credentials, objectives, prompts and
summaries are never labels. Counts and durations describe attempts, not
deduplicated durable tasks: a failed transport can later be retried, and a
Waiting dispatch is not a terminal task outcome.
The listener permits at most 8 concurrent connections, each limited to
10 seconds including header reads and keep-alive time.

Watch `wasmagenthq_tasks_running` for stuck attempts, rates of
`wasmagenthq_task_retries_total` for lease recovery, and
`wasmagenthq_agent_invocations_total{status="transport_error"}` for failed
dispatches. Compare terminal `wasmagenthq_tasks_total` and duration histograms
with the journal when diagnosing recovery. Capability denials distinguish
expired leases, stale fences, policy limits, invalid tokens and missing grants;
increases warrant investigation, not automatic retries or overrides. After a
failure or restart, verify the journal's lease, attempt fence and operation
state before concluding work recovered; counters alone cannot prove recovery or
exactly-once effects.

## Conformance behavior

The harness is Kubernetes-distribution-neutral and uses only `kubectl`, Bash,
and Python. It records the original and replacement coordinator Spin pod UID,
checks the coordinator/researcher delegation and capability contracts, checks
direct egress denial, scans agent pod JSON/logs for credential material, checks
both workload digests, checks task/agent/attempt state, and proves a PostgreSQL
marker plus PVC UID survive PostgreSQL pod replacement.

It is destructive to the Spin and PostgreSQL pods and writes evidence to
`conformance-results/`. Run it only against this disposable POC namespace.

## Legacy AgentTask transition

New producers must copy both `status.runtimeRevision` and
`status.runtimeServiceName` from the accepted `WasmAgent` into the immutable
`AgentTask.spec.agentRef` before creating the task. The CRD keeps these fields
optional only so pre-upgrade objects remain readable.

A legacy AgentTask that already has a durable journal snapshot continues to
replay that exact policy, revision, and service target. A legacy object that was
accepted before the upgrade but has no journal row cannot be bound without
reintroducing the name-recreation race; it is projected deterministically as
`Failed` with reason `RuntimeBindingRequired`. A bound task whose retained
revision is unavailable similarly fails closed with `BoundRuntimeUnavailable`.
Neither transition consults the replacement logical agent.

## Runtime revision GC safety boundary

GC means removal of unused runtime revisions. Until retirement admission is
enabled and verified, no bounded runtime GC is claimed. Kubernetes AgentTask creation,
PostgreSQL reference registration, and SpinApp deletion do not use a shared transaction.
A list/check/delete process cannot prevent a new task from entering between its
reference check and deletion. The coordinated admission ledger closes that race;
unobserved reservations still block deletion without an automatic expiry.
An observed WasmAgent retains a durable source reference until a consistent
source list confirms its immutable UID absent. The release also requires its
unchanged pre-list observation generation. Late observations remain blockers.
Retirement cannot activate when networkPolicy.enabled is false.

Revision-named SpinApps have no WasmAgent owner reference. An old task must
continue to use its original policy and runtime after source-name recreation.

The chart retains every revision by default. Explicit retirement requires
`retirement.enabled=true`, verified API-server webhook source addresses, and
both fail-closed admission configurations. The trusted controller serves TLS
admission on port 8443 within the existing Pod; agents retain access only to
the capability gateway on port 8080.

Admission records immutable references in PostgreSQL before permitting new
AgentTasks, WasmAgents, and managed SpinApps. Retirement closes new references
under the same database lock. Existing admitted tasks can enter the journal
and finish against their original runtime. Direct journal submissions and
new delegated children must also pass the runtime-state fence.

The operator selects one exact revision-named SpinApp through
`wasmagenthq-control-plane --retire-runtime wa-<48 lowercase hex characters>`.
The collector checks current and desired agent sources, unjournaled task
objects, nonterminal durable tasks, remaining leases, started operations,
and unresolved admissions. It checks actual dry-run admission denials before
removing the finalizer and deleting the exact UID/resourceVersion. Read or
write failures leave the revision fenced; a new process can resume deletion.

Unobserved admission reservations never expire automatically. Kubernetes can
reject a request after admission accepts it; retaining that reservation blocks
cleanup safely. Therefore this implementation does not claim fully bounded
collection of orphan reservations. The operator cannot force deletion.

See [Runtime retirement](../docs/runtime-retirement.md) for acceptance criteria,
release order, recovery rules, and the distinction between local test evidence
and live AKS verification. Deployment scripts still never collect SpinApps.
