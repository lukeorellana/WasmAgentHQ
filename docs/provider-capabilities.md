# Trusted model and search providers

Both providers are disabled by default. Offline mode retains deterministic model
responses and illustrative, simulated search leads at `example.invalid` (not
retrieved or verified sources). Demo citations must not be treated as evidence.
Enabling either provider requires a reviewed
controller deployment and does not grant capabilities to agents; policy and
attempt tokens still gate every call.

Set `generalModelProvider.enabled`, an HTTPS origin in `endpoint`, approved
`reasoningDeployment` and `fastDeployment` names, and the endpoint's exact
IPv4 `/32` addresses in `cidrs`. Set `workloadIdentity.clientId`,
`workloadIdentity.tenantId`, and the exact Azure Active Directory IPv4 `/32`
addresses in `workloadIdentity.azureActiveDirectoryCidrs`. The controller
needs the Azure OpenAI inference role. Profile `default` uses the fast
deployment. Identity tokens remain in the controller.

Alternatively set `generalModelProvider.authMode=openai_compatible`, an HTTPS
origin or `/v1` endpoint, model names in the deployment fields, and exact
IPv4 `/32` CIDRs. Set `secretKey` to a key in the existing Kubernetes Secret,
or securely supply `secrets.generalModelApiKey` when the chart creates it.
This mode needs no Azure identity or Azure Active Directory egress. Without
Helm use `GENERAL_MODEL_AUTH_MODE=openai_compatible`, `GENERAL_MODEL_API_KEY`,
`GENERAL_MODEL_ENDPOINT`, and `GENERAL_MODEL_REASONING_MODEL` and
`GENERAL_MODEL_FAST_MODEL` (the deployment-named variables also work).
The controller sends a Bearer key to `/v1/chat/completions`, requests
`max_tokens` and `stream: false`, and requires reported prompt, completion,
and total usage. Compatibility with models requiring a different token-limit
parameter or streaming is not supported. The byte-based reservation is not a
provider tokenizer; provider-specific framing and tokenization can exceed it,
and hourly token caps cannot prevent charges already incurred by an overage.
Keep API keys on the controller, never in Wasm workers.

Set `webSearchProvider.enabled`, an HTTPS `endpoint`, exact endpoint `/32`
`cidrs`, and `secretKey` naming a key in the controller's existing Kubernetes
Secret. If the chart creates the Secret, provide `secrets.webSearchApiKey`
through a secure deployment mechanism; do not commit it. The controller sends
the key as a Bearer token. The endpoint contract is a POST JSON object
`{"query":"...","maxResults":5}` and an HTTP 200 response
`{"results":[{"title":"...","url":"https://...","snippet":"..."}]}`.

NetworkPolicy is mandatory, selects only controller pods, and allows TCP 443
to the specified addresses. Operators must verify DNS and update CIDRs when
addresses change; NetworkPolicy is not an FQDN policy. No credentials or
provider egress are granted to SpinApps. Both HTTP adapters prohibit redirects,
bound time and response size, and fail closed on provider errors.

Search requests accept optional `idempotencyKey` and `maxResults` (1–10;
default 5). Legacy requests without a key derive one from the exact query.
Completed operations replay from the journal; a reused key with
different input conflicts. Failed operations retain their recorded failure.
General model calls reserve requested output plus a conservative UTF-8 byte and
chat-framing bound before dispatch. Completed calls reconcile to actual usage;
failed calls retain at least their reservation and any larger reported usage.
Provider tokenization or framing changes can exceed the bound, so deployment
owners must validate it for their models. Overages are recorded and rejected;
they cannot be prevented once the provider has consumed them.

Newly reserved paid model operations are not re-executed after a lost lease,
even if the controller crashed before receiving the provider's response. Their
reservation remains charged until an outcome is recorded. Pre-upgrade started
operations retain legacy recovery behavior. Implicit search retries also look
up the previous normalized-request key before creating a query-keyed operation.

## Cancellation, Uncertain Completion, and Duplicate-Charge Risk

The general-model and web-search kill switches (`generalModelProvider.killSwitch`
and `webSearchProvider.killSwitch`) reject provider calls before reservation.
PostgreSQL's single `provider_runtime_policy` row is authoritative across
controllers. To stop new reservations immediately without a rollout, update
`model_kill_switch` or `search_kill_switch` to `true` in that row, or use
`PostgresJournal::set_provider_runtime_policy`. Updates serialize with in-progress
reservation transactions; calls already reserved or in flight are not revoked.
Hourly limits
(`generalModelProvider.hourlyTokenLimit` and `webSearchProvider.hourlyCallLimit`)
default to zero (unlimited). Each controller merges stricter configured settings
into the shared row at startup and also enforces its own settings. The effective
kill switch is the logical OR; the effective cap is the smallest positive local
or shared cap. This makes lowering limits safe during a rollout of policy-aware
controllers. For the initial upgrade, stop all older controllers and block
provider egress until every controller is policy-aware: older binaries that do
not consult the shared row can bypass these controls. If the earlier experimental
version of migration 0009 was already applied, SQLx detects the changed checksum;
do not start this version until the journal has been migrated through a reviewed
maintenance procedure. Do not edit migration history to bypass the check.
To relax a limit or clear a switch, first remove stricter settings from all
controllers, then explicitly update the shared row (or call the setter); startup
never automatically relaxes it. Runtime SQL updates should also increment
`policy_epoch` and set `updated_at = clock_timestamp()`. Restrict database
update privileges to trusted operators. Reservations are serialized cluster-wide in PostgreSQL over a
trailing one-hour window. Model reservations include the conservative token
budget and reconcile completed calls to reported usage; failed calls retain at
least the reservation. Paid search reserves one call. Started reservations,
including those left by a crash or cancellation, remain accounted in the window.
For conservative upgrade safety, the window also counts legacy and offline
operations of the same capability, which may reduce available paid capacity.
Without Helm, configure `GENERAL_MODEL_KILL_SWITCH`, `WEB_SEARCH_KILL_SWITCH`,
`GENERAL_MODEL_HOURLY_TOKEN_LIMIT`, and `WEB_SEARCH_HOURLY_CALL_LIMIT` on the
controller. Kill switches accept `true` or `false`; limits are nonnegative
integers. A switched-off capability returns `provider_disabled_by_kill_switch` and
an exhausted window returns `spend_limit_exceeded`.

Migration 0009 creates the spend index concurrently outside a transaction.
If an interrupted build leaves it invalid, startup fails. An operator must run
`DROP INDEX CONCURRENTLY operations_capability_created_at_idx` followed by
`CREATE INDEX CONCURRENTLY IF NOT EXISTS operations_capability_created_at_idx ON operations (capability, created_at)`
outside a transaction, then restart the controller. Include
`provider_runtime_policy` in backups and restore parity checks.

Cancellation and lease loss abort in-flight gateway provider futures promptly;
the journal refuses completion after either. Model and search futures have
12-second and 8-second deadlines respectively. A timeout, connection failure,
server error, cancellation, or controller crash can nevertheless occur after
the provider receives the request. The provider may execute and bill it even
when no response is recorded. Paid started operations are not automatically
re-executed on a new fence; retrying with a different key can incur another
charge. These controls bound reserved worst-case exposure, not exactly-once
external billing. Actual model usage can exceed the estimate; such overages
are recorded when a response is available and cannot be undone. Investigate
uncertain calls with the provider before manually retrying.
