BEGIN;

CREATE TABLE app_task_submissions (
    task_id uuid PRIMARY KEY REFERENCES tasks(id) ON DELETE CASCADE,
    app_id text NOT NULL,
    idempotency_key text NOT NULL,
    request_hash text NOT NULL,
    input_payload jsonb NOT NULL,
    created_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    UNIQUE (app_id, idempotency_key)
);

CREATE INDEX app_task_submissions_app_task_idx ON app_task_submissions (app_id, task_id);

COMMIT;
