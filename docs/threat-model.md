# v0.1 threat model

## Trust boundaries and assets

```text
Application caller -> Control Plane /v1/tasks -> PostgreSQL Execution Journal
                            |                           |
                            v                           v
                   Capability Gateway <-> credential-free Wasm workers
```

The caller authenticates to the optional Application API and is scoped to an
application ID and allowed agents. The control plane and journal are trusted
to enforce task ownership, durable state, leases, and attempt fences. The
gateway verifies signed attempt tokens and capability grants before invoking
providers. The gateway may use Workload Identity; provider credentials do not
belong in worker environments or artifacts.

Assets include caller and provider credentials, task input and results,
checkpoints, journal integrity, capability policy, and availability. Task inputs
and agent-authored checkpoints can contain sensitive data and are persisted;
the system does not automatically redact them.

## Threats and mitigations

| Threat | Mitigation and operational responsibility |
| --- | --- |
| Caller accesses another application's task | Authenticate bearer or OIDC tokens and scope task queries to `appId`; protect tokens and subject mappings. |
| Worker invokes an ungranted capability or uses a stale attempt | Gateway validates signed token, capability policy, lease and attempt fence. |
| Worker bypasses the gateway | An enforcing CNI and correctly configured default-deny policies must restrict egress; a Wasm sandbox alone is not network isolation. |
| Controller or worker disappears | PostgreSQL journal, checkpoints and expired-lease reconciliation support recovery; preserve the PVC and verify backups. |
| Side effect is repeated after a failure | Idempotency and durable operation records reduce replay risk; exactly-once external effects are not guaranteed. |
| Malicious artifacts or compromised control plane | Verify and pin artifacts, restrict operator and Kubernetes privileges, and protect the gateway identity and journal. |

## Non-goals

v0.1 is not an arbitrary hostile multi-tenant SaaS boundary and does not claim
protection against every runtime, kernel, provider, or cluster compromise.
Network policies, credentials, trusted operators and cluster configuration are
deployment responsibilities. See [security policy](../SECURITY.md),
[agent contract](adr/0004-http-json-agent-contract.md), and
[recovery](troubleshooting-and-recovery.md).
