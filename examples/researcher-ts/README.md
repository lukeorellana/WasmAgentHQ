# TypeScript Researcher starter

Node.js 20.19+ and Spin are required. Run `npm ci`, `npm run build`, and
`npm test` in this directory. `spin build` componentizes the handler using
development-only tooling; `spin up` serves the resulting Wasm component.

The `gateway_url` variable defaults to the private gateway at
`http://capability-gateway.wasmagenthq.svc.cluster.local:8080` and also sets
the only outbound host grant. Override it only with a trusted private gateway.
Do not grant Internet hosts or put provider credentials in this component.

The scheduler calls `POST /v1/invoke` with the protocol's `Invocation` and a
short-lived `Authorization: Bearer` task token. Both capability calls use
that header; a gateway 403 becomes a failed `InvocationOutcome`. Successful
results contain `answer` and `citations`. Zero-key sources are illustrative,
not verified. See [the HTTP contract](../../docs/adr/0004-http-json-agent-contract.md).
