# Disaster recovery, backup/restore, stale leases, soak, and Helm rollback

This runbook is for the production-graduation W-05 drill (`wasm-i4c.10.4`). It
does not authorize an AKS write, deployment, conformance execution, or a service
activation. AKS, Azure, and shared-platform targets are prohibited.

## Local verification

On any authorized development host:

```bash
python3 scripts/test-w05-dr-soak-faults.py
python3 scripts/run-w05-dr-soak-drill.py \
  --mode offline-verify \
  --output docs/evidence/w05-dr-soak-receipt.json
```

The receipt is an offline-host artifact. It must contain
`"execution_mode": "offline_host_verification"` and
`"live_kind_cluster_executed": false`. Offline numbers are deterministic
in-process simulation and are not live RSS or latency measurements.

## Live kind + Cilium gate

Run the complete live drill only on a dedicated isolated host with Docker,
`kind`, `kubectl`, `helm`, `pg_dump`, `pg_restore`, and Cilium available:

```bash
python3 scripts/run-w05-dr-soak-drill.py \
  --mode kind \
  --cluster-name wasmagenthq-w05-kind
```

The runner refuses names containing `aks`, `azure`, or `shared-platform`.
It also refuses a protected kubeconfig or Kube context. Live receipts require
real cluster, node, Cilium, Docker, PostgreSQL, and Helm evidence digests;
a live claim without these digests is rejected.

## PostgreSQL snapshot and restore

On the live source namespace, create a custom dump and independently capture
the table snapshot and TOC:

```bash
kubectl -n wasmagenthq-system exec statefulset/wasmagenthq-postgresql -- \
  pg_dump -Fc -d wasmagenthq -f /tmp/wasmagenthq-w05.pgdump
kubectl -n wasmagenthq-system exec statefulset/wasmagenthq-postgresql -- \
  pg_restore --list /tmp/wasmagenthq-w05.pgdump > /tmp/w05.toc
```

Do not paste database passwords or dump contents into receipts or logs. Copy
the two artifacts to an authorized verification host and run:

```bash
python3 scripts/verify-postgres-restore.py \
  --archive /path/to/wasmagenthq-w05.pgdump \
  --toc /path/to/w05.toc \
  --manifest /path/to/snapshot-manifest.json
```

The snapshot manifest must independently record every required public table,
canonical row counts and SHA-256 digests for the source and target, and
`deleted_poc_disk_recoverable: false`.

### Restore and approval verification

After restore, replay migrations through the normal migration mechanism and
verify migration `0013_durable_human_approval.sql`. Then verify:

1. A pending approval that has passed its approval/attempt expiry is rejected.
2. An approved replay with the exact original idempotency key is idempotent.
3. A conflicting replay or stale attempt is rejected.
4. Restored secrets and task tokens do not appear in Helm output, receipts,
   journal API logs, or conformance logs.

The offline drill uses the real `verify-postgres-restore.py` fixture and a
deterministic expired-approval check. It does not claim a real in-cluster restore.

## Stale-lease recovery

Stop or drain the controller and worker deliberately. Verify that the
PostgreSQL lease row remains durable and that reclamation increments the attempt
fence. The only accepted recovery sequence is:

1. Observe `lease_expires_at <= database clock`.
2. Reclaim with a worker identity under the database transaction.
3. Increment the monotonic attempt fence.
4. Reject old-fence checkpoints and commits as stale.
5. Replay one idempotent commit and observe exactly one committed transition.

Restart registration reconciliation must return the existing journal task for
the original submission key and runtime snapshot. It must not create a duplicate
task or route an old task revision to a recreated runtime.

## Foreground and background soak

On the live kind+Cilium gate, run at least four hours of one-node soak with:

- a foreground request stream,
- a bounded background queue,
- RSS collection for controller and worker processes,
- p50/p95/p99 latency and error-rate collection,
- controller kill/restart,
- worker kill/restart,
- stale-lease reclaim,
- PostgreSQL restart,
- Helm upgrade and rollback.

The live soak uses real pod and process evidence. The offline runner records
zero live soak duration and synthetic deterministic values only.

## Helm upgrade and rollback

Before an upgrade, record revision and values:

```bash
helm -n wasmagenthq-system history wasmagenthq
helm -n wasmagenthq-system get values wasmagenthq -o json
helm lint charts/wasmagenthq --with-subcharts
helm template wasmagenthq charts/wasmagenthq \
  --namespace wasmagenthq-system \
  --set-json 'networkPolicy.kubernetesApiCidrs=["10.0.0.1/32"]' \
  --set-json 'networkPolicy.kubernetesApiPorts=[443]'
```

Upgrade only after the live target and release are independently verified.
After the candidate is healthy, record its revision and values. Rollback:

```bash
helm -n wasmagenthq-system rollback wasmagenthq <previous-revision> --wait
helm -n wasmagenthq-system history wasmagenthq
helm -n wasmagenthq-system get values wasmagenthq -o json
```

The rollback is verified only when:

- the previous values are restored exactly,
- the template after rollback matches the previous baseline rendering,
- the controller is healthy,
- PostgreSQL task history remains readable,
- no old-fence commit is accepted,
- no credential appears in the receipt or command log.

Do not use this runbook to perform or imply live AKS deployment.
