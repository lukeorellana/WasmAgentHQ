BEGIN;

CREATE TABLE policy_snapshots (
    id uuid PRIMARY KEY,
    agent_name text NOT NULL,
    service_name text NOT NULL,
    image_digest text NOT NULL CHECK (image_digest ~ '^.+@sha256:[0-9a-fA-F]{64}$'),
    capabilities jsonb NOT NULL,
    allowed_delegate_agents jsonb NOT NULL,
    limits jsonb NOT NULL,
    created_at timestamptz NOT NULL DEFAULT clock_timestamp()
);

CREATE TABLE tasks (
    id uuid PRIMARY KEY,
    submission_key text NOT NULL UNIQUE,
    agent_name text NOT NULL,
    image_digest text NOT NULL CHECK (image_digest ~ '^.+@sha256:[0-9a-fA-F]{64}$'),
    objective text NOT NULL,
    phase text NOT NULL CHECK (phase IN ('Queued','Running','Waiting','Completed','Failed','Cancelled')),
    current_fence bigint NOT NULL DEFAULT 0 CHECK (current_fence >= 0),
    cancellation_requested boolean NOT NULL DEFAULT false,
    policy_snapshot_id uuid NOT NULL REFERENCES policy_snapshots(id),
    created_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    updated_at timestamptz NOT NULL DEFAULT clock_timestamp()
);

CREATE INDEX tasks_dispatch_idx ON tasks (phase, created_at);

CREATE TABLE attempts (
    task_id uuid NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
    fence bigint NOT NULL CHECK (fence > 0),
    worker_id text NOT NULL,
    started_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    finished_at timestamptz,
    error text,
    PRIMARY KEY (task_id, fence)
);

CREATE TABLE leases (
    task_id uuid PRIMARY KEY REFERENCES tasks(id) ON DELETE CASCADE,
    fence bigint NOT NULL,
    owner text NOT NULL,
    expires_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    FOREIGN KEY (task_id, fence) REFERENCES attempts(task_id, fence)
);

CREATE INDEX leases_expiry_idx ON leases (expires_at);

CREATE TABLE checkpoints (
    id uuid PRIMARY KEY,
    task_id uuid NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
    fence bigint NOT NULL,
    idempotency_key text NOT NULL,
    payload jsonb NOT NULL,
    created_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    UNIQUE (task_id, idempotency_key),
    FOREIGN KEY (task_id, fence) REFERENCES attempts(task_id, fence)
);

CREATE TABLE operations (
    id uuid PRIMARY KEY,
    task_id uuid NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
    fence bigint NOT NULL,
    idempotency_key text NOT NULL,
    capability text NOT NULL,
    request jsonb NOT NULL,
    response jsonb,
    status text NOT NULL CHECK (status IN ('Started','Completed','Failed')),
    created_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    updated_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    UNIQUE (task_id, idempotency_key),
    FOREIGN KEY (task_id, fence) REFERENCES attempts(task_id, fence)
);

CREATE TABLE parent_child_links (
    parent_task_id uuid NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
    child_task_id uuid NOT NULL UNIQUE REFERENCES tasks(id) ON DELETE CASCADE,
    idempotency_key text NOT NULL,
    created_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    PRIMARY KEY (parent_task_id, child_task_id),
    UNIQUE (parent_task_id, idempotency_key)
);

CREATE TABLE results (
    id uuid PRIMARY KEY,
    task_id uuid NOT NULL UNIQUE REFERENCES tasks(id) ON DELETE CASCADE,
    fence bigint NOT NULL,
    idempotency_key text NOT NULL,
    payload jsonb NOT NULL,
    created_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    UNIQUE (task_id, idempotency_key),
    FOREIGN KEY (task_id, fence) REFERENCES attempts(task_id, fence)
);

COMMIT;
