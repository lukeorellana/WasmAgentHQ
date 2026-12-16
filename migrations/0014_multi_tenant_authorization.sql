BEGIN;

ALTER TABLE app_task_submissions
    ADD COLUMN IF NOT EXISTS tenant_id text NOT NULL DEFAULT '';

ALTER TABLE app_task_submissions
    ALTER COLUMN tenant_id DROP DEFAULT;

ALTER TABLE app_task_submissions
    DROP CONSTRAINT IF EXISTS app_task_submissions_app_id_idempotency_key_key;

ALTER TABLE app_task_submissions
    ADD CONSTRAINT app_task_submissions_app_tenant_idempotency_key_key
    UNIQUE (app_id, tenant_id, idempotency_key);

ALTER TABLE app_task_transitions
    ADD COLUMN IF NOT EXISTS tenant_id text NOT NULL DEFAULT '';

ALTER TABLE app_task_transitions
    ALTER COLUMN tenant_id DROP DEFAULT;

ALTER TABLE app_task_transitions
    DROP CONSTRAINT IF EXISTS app_task_transitions_pkey;

ALTER TABLE app_task_transitions
    ADD PRIMARY KEY (task_id, app_id, tenant_id, idempotency_key);

ALTER TABLE operations
    ADD COLUMN IF NOT EXISTS tenant_id text NOT NULL DEFAULT '';

ALTER TABLE operations
    ALTER COLUMN tenant_id DROP DEFAULT;

CREATE TABLE IF NOT EXISTS tenant_spend_policy (
    tenant_id text PRIMARY KEY,
    model_kill_switch boolean NOT NULL DEFAULT false,
    search_kill_switch boolean NOT NULL DEFAULT false,
    max_hourly_model_tokens bigint CHECK (max_hourly_model_tokens > 0),
    max_hourly_web_searches bigint CHECK (max_hourly_web_searches > 0),
    policy_epoch bigint NOT NULL DEFAULT 1,
    updated_at timestamptz NOT NULL DEFAULT clock_timestamp()
);

CREATE INDEX IF NOT EXISTS operations_tenant_capability_created_at_idx
    ON operations (tenant_id, capability, created_at);

COMMIT;
