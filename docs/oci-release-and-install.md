# OCI release and installation

The release workflow builds the controller, shared Wasm worker, Rust and
TypeScript Researcher starters, and Helm chart. It audits the control-plane,
worker and Rust starter dependency lockfiles and npm dependency lockfiles.
Only a `v*.*.*` tag push or a manual dispatch can start it; manual dispatch
defaults to `dry_run: true`. Set it to `false` only after a release decision.
The chart version must match the validated SemVer release version. A tag is a
push destination, not an immutable reference: use the SHA-256 digests in the
uploaded release manifest. Publishing can fail after some artifacts have been
pushed; inspect the registry and rerun only after an operator decision.

## Version matrix

| Dependency | Version |
| --- | --- |
| Kubernetes | >=1.29.0 |
| SpinKube runtime-class-manager | 0.2.0 |
| SpinKube spin-operator | 0.6.1 |
| SpinKube containerd-shim-spin | 0.26.0 |
| cert-manager | 1.20.0 |
| Cilium | 1.16.6 |
| PostgreSQL | 17.6 |

This is the pinned dependency tuple, not proof of compatibility with every
cluster satisfying the Kubernetes minimum. Storage and the CNI must meet
the prerequisites in [portable installation](portable-kubernetes-installation.md).

## Install and upgrade

After an operator authorizes publication and deployment, obtain `CHART_DIGEST`
and the controller reference from the release manifest. Set `OWNER` to the
lowercase GHCR owner, `CONTROLLER_REPOSITORY` to the reference before `@`,
and `CONTROLLER_DIGEST` to its `sha256:...` suffix. Create the required
`wasmagenthq-secrets` Secret separately; it must contain `postgres-password`,
`database-url` and `task-token-secret`. Supply the actual API server CIDRs,
storage class, and image pull secrets for the target cluster in a reviewed
`values-install.yaml`. Do not use the example CIDR as cluster configuration.

```sh
helm install wasmagenthq "oci://ghcr.io/$OWNER/charts/wasmagenthq@$CHART_DIGEST" \
  --namespace wasmagenthq-system --create-namespace -f values-install.yaml \
  --set-string "controller.image.repository=$CONTROLLER_REPOSITORY" \
  --set-string "controller.image.digest=$CONTROLLER_DIGEST"

helm upgrade wasmagenthq "oci://ghcr.io/$OWNER/charts/wasmagenthq@$CHART_DIGEST" \
  --namespace wasmagenthq-system -f values-install.yaml \
  --set-string "controller.image.repository=$CONTROLLER_REPOSITORY" \
  --set-string "controller.image.digest=$CONTROLLER_DIGEST"
```

Use the new manifest's chart and controller digests for an upgrade. Helm does
not automatically upgrade CRDs in the chart's `crds/` directory; review and
apply CRD changes separately under the applicable cluster-change decision.

## Uninstall and reinstall

The PostgreSQL StatefulSet renders `Retain` for both deletion and scaling.
Its generated claim template also has Helm's `keep` annotation, though the
StatefulSet controller creates the PVC, not Helm. With the Kubernetes
StatefulSet PVC-retention feature enabled, uninstall retains that PVC and the
Execution Journal stored in PostgreSQL. This is not a backup: verify the PVC,
PV and storage reclaim policy, preserve the namespace and credentials, and
take a tested backup before uninstalling. Namespace deletion or manual PVC/PV
deletion can still destroy data.

For an authorized reinstall, record the actual PVC name first (normally
`data-<statefulset-name>-0`). After `helm uninstall wasmagenthq -n
wasmagenthq-system`, confirm the claim remains and is usable. Reinstall with
the same release and namespace, the retained Secret and connection settings,
and `--set-string postgresql.existingClaim=<recorded-pvc-name>` in addition to
the install options above. The existing-claim render omits claim templates and
mounts that PVC as PostgreSQL data. Do not switch a running StatefulSet from
claim templates to `existingClaim` via an in-place upgrade: Kubernetes may
reject changes to immutable StatefulSet fields. Validate recovery, PostgreSQL
compatibility and access modes before restarting workloads.

## Scope of verification

`scripts/release-oci-pipeline.py --verify-chart` packages the local chart and
renders an initial install and an existing-claim reinstall and upgrade with
Helm. It checks the controller digest, chart version and license, retention fields, claim template
and data binding. `--plan` validates inputs and writes a deterministic JSON
manifest atomically; without `--chart-digest` it records a null chart digest
rather than inventing one. The publishing job supplies the digest reported by
each push. Local checks prove rendering and manifest invariants only. They do
not prove live PVC retention, registry publication, image execution, or a fresh
cluster install. Live GHCR publication and installation require separate
operator decisions.
