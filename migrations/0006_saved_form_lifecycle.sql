BEGIN;

CREATE TABLE saved_form_tasks (
    form_task_ref text PRIMARY KEY CHECK (form_task_ref ~ '^[0-9a-f]{64}$'),
    organization_id text NOT NULL CHECK (organization_id = 'mvf'),
    owner_id text NOT NULL CHECK (owner_id ~ '^[0-9a-f]{64}$'),
    schema_id text NOT NULL CHECK (schema_id = 'mvf-callback-form-v1'),
    lifecycle_state text NOT NULL CHECK (lifecycle_state IN ('collecting', 'waiting-for-user', 'ready-for-review', 'completed', 'cancelled')),
    draft_version bigint NOT NULL CHECK (draft_version >= 0),
    draft_hash text NOT NULL CHECK (draft_hash ~ '^[0-9a-f]{64}$'),
    call_attempt_seq bigint NOT NULL CHECK (call_attempt_seq >= 1),
    active_call_ref text CHECK (active_call_ref IS NULL OR active_call_ref ~ '^[0-9a-f]{64}$'),
    result_ref text CHECK (result_ref IS NULL OR result_ref ~ '^[0-9a-f]{64}$'),
    last_operation_key text NOT NULL,
    last_agent_task_id uuid REFERENCES tasks(id),
    created_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    updated_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    CHECK (lifecycle_state <> 'waiting-for-user' OR active_call_ref IS NULL),
    CHECK (lifecycle_state <> 'completed' OR (active_call_ref IS NULL AND result_ref IS NOT NULL))
);

CREATE TABLE saved_form_operations (
    form_task_ref text NOT NULL REFERENCES saved_form_tasks(form_task_ref),
    idempotency_key text NOT NULL,
    request jsonb NOT NULL,
    response jsonb NOT NULL,
    created_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    PRIMARY KEY (form_task_ref, idempotency_key)
);

COMMIT;
