# Portable Kubernetes installation

## Reproducible isolated kind conformance

`scripts/run-kind-cilium-conformance.py --render-only` (also the default)
prints the pinned one-node kind, Cilium and registry plan offline. The live
mode requires a separately authorized, isolated Linux amd64 machine with
Docker, Helm 3, kubectl, curl, Python 3 and `infra/requirements.txt`, plus
Rust 1.89.0 and the `wasm32-wasip1` target. It downloads checksum-verified
kind, Cilium, Spin and Cilium chart releases; builds both artifacts locally;
and uses a digest-pinned kind node and local registry on `127.0.0.1:5001`.
It creates a private kubeconfig and refuses protected cluster names or
kubeconfigs; it never uses Shared AKS or Azure credentials.

After an explicit decision authorizing this isolated deployment and
disruptive conformance, run:

```sh
python3 scripts/run-kind-cilium-conformance.py --execute \
  --receipt-out /tmp/non-azure-conformance-receipt.json
python3 scripts/run-kind-cilium-conformance.py --teardown
```

Run teardown even after a failure. It removes only the resources recorded for
this invocation; the local-path PVC is durable across PostgreSQL Pod restarts,
not across cluster teardown. The `Isolated kind conformance` GitHub Actions
workflow is manually dispatched and performs teardown even on failure. Its
receipt reports only observed conformance output. Unauthorized-capability
denial and expired-lease fencing are not live probes in `conformance.sh`;
they remain covered by control-plane Rust integration tests. A receipt is
evidence only for that particular live run, not for offline mocks.

## General installation

This procedure requires a Kubernetes cluster with durable,
default StorageClass-backed PostgreSQL storage, containerd, and a CNI that
enforces Kubernetes NetworkPolicy. Default kindnet does **not** enforce
NetworkPolicy; install a compatible Calico or Cilium configuration instead.
Neither rendering nor a mock test demonstrates actual network isolation.
Make a separate operational decision before changing a cluster or running
conformance: the deployment updates resources and conformance deletes and
restarts the coordinator and PostgreSQL Pods.

1. Prepare a conformant kind, k3s, or other Kubernetes cluster with the above
   CNI and storage. Confirm `kubectl` is pointed at the intended cluster,
   that its SpinKube nodes have containerd, and that your registry or
   preloaded artifacts are accessible to kubelet and the Spin executor.
   Install Helm, kubectl, Python 3 with `infra/requirements.txt`, and the
   prerequisites documented by `scripts/bootstrap-spinkube.sh`.
2. Select the intended SpinKube nodes and bootstrap SpinKube, unless the
   cluster is already configured:

   ```sh
   kubectl get nodes
   kubectl create namespace wasmagenthq-system
   SPIN_EXECUTOR_NAMESPACE=wasmagenthq-system scripts/bootstrap-spinkube.sh YOUR_NODE_NAME
   kubectl get runtimeclass wasmtime-spin-v2
   ```

   Bootstrap installs pinned dependencies and labels only the named nodes.
   It requires cluster-admin privileges and network access to its pinned
   artifacts. Review its effects before running it.
3. Build and publish the controller container and the Spin agent OCI artifact
   to an accessible registry, and resolve their immutable SHA-256 digests.
   Set `CONTROLLER_IMAGE` and `AGENT_IMAGE` to full `repository@sha256:...`
   references. A private registry requires an operator-created Kubernetes
   pull secret in the application namespace; set `AGENT_IMAGE_PULL_SECRET`
   to its name. For public or preloaded images set it explicitly to `""`.
   Set `POSTGRES_PASSWORD` and `TASK_TOKEN_SECRET` to independently generated
   secrets of at least 32 bytes, without placing them in shell history.
4. Inspect the in-cluster API endpoints and CNI's pre/post-DNAT policy behavior:

   ```sh
   kubectl -n default get service kubernetes -o wide
   kubectl -n default get endpoints kubernetes -o wide
   ```

   Discovery includes the Service IPs, ready endpoint IPs, and endpoint
   TCP ports and Service TCP ports and numeric target ports. For a kind kubeconfig pointing
   at `127.0.0.1`, that loopback address is never used in policy. If the CNI
   uses different destination addresses, pass `--api-cidrs` with the complete,
   comma-separated, non-loopback IPv4 `/32` or IPv6 `/128` list appropriate for that CNI.
   The same list is passed to the deploy script as `KUBERNETES_API_CIDRS`.
   Do not assume Service and endpoint matching are identical across CNIs.
5. Verify the rendered manifest offline or against a cluster:

   ```sh
   python3 scripts/verify-portable-k8s.py \
     --controller-image "$CONTROLLER_IMAGE" --agent-image "$AGENT_IMAGE" \
     --api-cidrs 192.0.2.1/32

   python3 scripts/verify-portable-k8s.py \
     --controller-image "$CONTROLLER_IMAGE" --agent-image "$AGENT_IMAGE" \
     --kubeconfig "$HOME/.kube/config" --dry-run
   ```

   Offline CIDRs are examples only, not cluster evidence. Server-side dry-run
   requires the target namespace and CRDs to exist. It does not install or
   execute workloads. `--kubeconfig` without `--dry-run` inspects discovery
   and checks the installed executor and RuntimeClass. Offline verification
   checks the controller's actual runtime environment, the coordinator and
   researcher WasmAgent inputs, and the direct-gate SpinApp against the
   checksum-pinned executor manifest. The agent image comes from each WasmAgent,
   not a controller environment variable; the controller hard-codes its executor.
   Offline verification cannot execute the controller image or prove its
   reconciled SpinApps. Smoke verification checks those live SpinApps as well.
6. After authorizing deployment and disruptive conformance, run:

   ```sh
   export POSTGRES_PASSWORD TASK_TOKEN_SECRET AGENT_IMAGE_PULL_SECRET
   export SKIP_SPINKUBE_BOOTSTRAP=true
   python3 scripts/verify-portable-k8s.py \
     --controller-image "$CONTROLLER_IMAGE" --agent-image "$AGENT_IMAGE" \
     --kubeconfig "$HOME/.kube/config" --smoke
   ```

   The smoke command uses `CLUSTER_PROVIDER=generic` and skips AKS credential
   acquisition. It deploys to `wasmagenthq-system` unless `NAMESPACE` is set.
   Set `POSTGRES_STORAGE_CLASS` to an installed storage class if the default
   is unsuitable. Retain the same class on upgrades; changing a PostgreSQL
   StatefulSet's volume claim template is not a storage migration. Alternately
   invoke the deployment directly with `IMAGE_ENV` pointing to a shell file
   containing the two image references and the same settings:

   ```sh
   CLUSTER_PROVIDER=generic SKIP_AKS_GET_CREDENTIALS=true \
     scripts/deploy-poc.sh
   ```

   Pre-bootstrapped generic clusters may have multiple nodes. If deployment
   runs bootstrap on a multi-node cluster, set `SPIN_NODE` to the one ready,
   schedulable node to label; without it the script fails before writes. A
   single ready schedulable worker is selected automatically. For AKS the
   existing node selection and shared one-node budget remain unchanged.

   Generic deployment installs a separate persistent namespace-wide default-deny
   policy before starting the direct gate. Keep it alongside the chart policies.

Conformance output and its artifacts are live-cluster evidence only for that
particular run and cluster. The offline CI command-double harness runs the real
deployment and conformance scripts against mock state, including rendered Helm
NetworkPolicies; its deployment network proof and network behavior are mocked.
It and the fault tests are deterministic software checks, not evidence that a
CNI enforces isolation, that the registry is reachable, or that a non-AKS cluster
was run.

## Recorded live non-Azure conformance run

- **Receipt:** `docs/evidence/non-azure-kind-cilium-conformance-2026-11-30.json`
- **Workflow run:** `https://github.com/lukeorellana/WasmAgentHQ/actions/runs/46349734866` (`ubuntu-latest`, isolated `kind` `v1.30.4` + Cilium `1.16.6` with `policyCIDRMatchMode=["nodes"]` + SpinKube `wasmtime-spin-v2` + `standard` `local-path` StorageClass, zero Azure credentials).
- **Verified live checks:** `direct_egress_denied`, `no_provider_credential_in_agent`, `spin_pod_replacement_durable_state`, `postgres_restart_durability`, and `conformance_pass`.
- **Unprobed by `conformance.sh`:** `unauthorized_capability_denied` and `expired_lease_fenced` remain verified by `crates/control-plane` Rust integration tests.
