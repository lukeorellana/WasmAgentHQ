# Rust Researcher starter

The starter implements the repository's `Invocation` and `InvocationOutcome`
contract at `POST /v1/invoke` and `GET /healthz`. The scheduler supplies the
short-lived task token in `Authorization: Bearer ...`; the agent forwards it
to the Capability Gateway, never as JSON or as a provider credential. Give the
researcher both `web.search` and `model.invoke`. A denied capability becomes a
failed invocation; the gateway itself returns HTTP 403.

The completed result contains `answer` and `citations`. In zero-key gateway
mode, the search leads and answer are deterministic demonstrations, not
verified sources. See [the HTTP contract](../../docs/adr/0004-http-json-agent-contract.md).

Run `cargo build --locked --target wasm32-wasip1 --release` in this directory,
then `spin up`. If `CARGO_TARGET_DIR` is set, update the Spin manifest source
path to the resulting artifact. Configure only a private gateway URL and grant
only that host as outbound. Never configure provider keys in the agent.
