BEGIN;

CREATE TABLE app_task_transition_state (
    task_id uuid PRIMARY KEY REFERENCES app_task_submissions(task_id) ON DELETE CASCADE,
    checkpoint_version bigint NOT NULL DEFAULT 0 CHECK (checkpoint_version >= 0),
    checkpoint jsonb,
    checkpoint_updated_at timestamptz,
    waiting_by_app boolean NOT NULL DEFAULT false,
    reserved_fence bigint CHECK (reserved_fence > 0)
);

CREATE TABLE app_task_transitions (
    task_id uuid NOT NULL REFERENCES app_task_submissions(task_id) ON DELETE CASCADE,
    app_id text NOT NULL,
    idempotency_key text NOT NULL,
    request_hash text NOT NULL,
    response jsonb NOT NULL,
    created_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    PRIMARY KEY (task_id, app_id, idempotency_key)
);

COMMIT;
