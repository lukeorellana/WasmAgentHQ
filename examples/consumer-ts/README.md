# TypeScript consumer

Node.js 20+ is required. Install and build with `npm ci && npm run build` in
this directory. The build also compiles the local `packages/client` dependency.
Set `WASMAGENTHQ_URL`, `WASMAGENTHQ_APP_TOKEN`, and a stable
`WASMAGENTHQ_IDEMPOTENCY_KEY`, then run:

```sh
node dist/index.js "What is WebAssembly?"
```

The application token is for the trusted consumer, not for Wasm agents. The
caller must be authorized for the `coordinator` agent. Keep the idempotency
key for retries of the same question; use a different key for new submissions.

This opts in to the `research-v1` input contract. The scheduler resolves the
question from the application submission before dispatch; the question and
delegated work can appear in the task journal and agent requests. Do not submit
secrets or sensitive data. Other application inputs remain reference-only.
