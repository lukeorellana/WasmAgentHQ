# Bounded Wasm agent

This Spin HTTP component implements the AKS POC's three bounded roles:

- `coordinator`: returns a durable `waiting` checkpoint plus a deterministic researcher delegation, then returns `complete` when resumed with `childResult`.
- `researcher`: calls the internal capability gateway at `/v1/capabilities/model.invoke` and returns its deterministic result.
- `malicious`: attempts `/v1/capabilities/web.search` and converts a gateway `403` into a `capability_denied` outcome.

## HTTP contract

- `GET /healthz`
- `POST /v1/invoke`

Invocation fields are `taskId`, `agentName`, `attempt`, `objective`, `checkpoint` (`revision`, `schemaVersion`, `state`), and optional `childResult`. Unknown fields, malformed identifiers, negative or non-incrementable revisions, request bodies over 64 KiB, and checkpoint state over 16 KiB are rejected.

The signed capability token is accepted only as `Authorization: Bearer ...` on the scheduler-to-agent hop and is forwarded only in the same header form on the agent-to-gateway hop. It is never included in invocation or gateway JSON payloads, component responses, checkpoints, results, or logs.

## Build and test

```bash
source /opt/data/home/.cargo/env
cargo test --manifest-path crates/agent/Cargo.toml
cargo build --manifest-path crates/agent/Cargo.toml --target wasm32-wasip1 --release
/opt/data/bin/spin build -f agent/spin.toml
```

The Spin v2 manifest exposes `gateway_url` as an application variable and uses the same value as the component's only outbound host grant. Override it with `SPIN_VARIABLE_GATEWAY_URL`; do not point it at a public host.
