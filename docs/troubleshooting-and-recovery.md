# Troubleshooting and recovery

Capture relevant logs and resource identities without exposing tokens or task
payloads. Diagnose against the intended cluster and obtain separate approval
before deployment, disruptive tests, or any cluster change.

## Network policy and Cilium

If agent dispatch or gateway access fails, inspect the rendered policies, DNS,
the Service and endpoint addresses, and whether the CNI actually enforces
NetworkPolicy. Cilium's `policyCIDRMatchMode` affects node CIDR matching; the
recorded isolated environment used `["nodes"]`. Verify the setting and traffic
semantics for the actual cluster rather than assuming that value is universal.
See [portable installation](portable-kubernetes-installation.md).

## PostgreSQL and PVC

Preserve the journal PVC, task history, and PostgreSQL identity. Changing a
StatefulSet name or storage class is not a data migration. Before an authorized
restore, capture an independent backup and source/target table snapshots,
restore into an isolated target, and check parity with
[`verify-postgres-restore.py`](../scripts/verify-postgres-restore.py).
That verifier checks the archive and supplied snapshots but does not establish
their provenance or schema version. Do not delete the original volume to make
a restore appear successful.

## Spin startup and expired leases

Inspect the SpinApp, its generated deployment, image digest, readiness and
controller logs before treating a cold start as a failure. Timing varies by
cluster and image cache; no cluster cold-start percentile is claimed.
For an expired lease, inspect journal state, current attempt and operation
records. The scheduler can recover work with a new fence; do not reuse an old
attempt token or assume an external side effect happened exactly once.

## Authentication

For 401 responses, verify that the Application API is enabled and that the
bearer token is current. For OIDC, check issuer, audience, expiry, subject,
algorithm and `kid` against the configured static public JWKS and subject
mapping. Rotate configuration through the operator's approved secret process;
do not print tokens in logs. A 403 may instead indicate that the mapped caller
lacks the requested agent grant. See the [API reference](api-and-protocol.md).
