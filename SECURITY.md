# Security policy

The supported preview series is **v0.1.x**. This is a Public Developer Preview:
updates may change behavior and no production security or response-time
guarantee is offered.

## Reporting a vulnerability

Please report suspected vulnerabilities privately to the repository maintainers,
using GitHub's private vulnerability reporting if it is available for this
repository. Do not include credentials, customer data, or exploit details in a
public issue. If private reporting is unavailable, contact a maintainer through
an established private channel before sharing sensitive details.

## Security boundaries

The application API provides single-operator application scoping, not isolation
between mutually hostile tenants. Wasm workers do not receive provider
credentials; privileged provider operations run in the trusted Capability
Gateway. Operators must provide an enforcing CNI and correctly scoped network
policies, protect PostgreSQL, application tokens and gateway identity, and review
the capability grants and Wasm artifacts they deploy.

The preview does not claim resistance to arbitrary untrusted multi-tenant SaaS,
exactly-once external effects, a complete sandbox against every runtime or
kernel vulnerability, or independently verified security of a deployment.
See the [threat model](docs/threat-model.md) and
[recovery guide](docs/troubleshooting-and-recovery.md).
