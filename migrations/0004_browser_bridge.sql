BEGIN;

CREATE TABLE browser_bridge_submissions (
    id uuid PRIMARY KEY,
    source_partition_key text NOT NULL,
    source_row_key text NOT NULL,
    organization_id text NOT NULL CHECK (organization_id = 'mvf'),
    owner_id text NOT NULL CHECK (owner_id ~ '^[0-9a-f]{64}$'),
    correlation_id text NOT NULL CHECK (correlation_id ~ '^[0-9a-f]{64}$'),
    request_hash text NOT NULL CHECK (request_hash ~ '^[0-9a-f]{64}$'),
    object_name text NOT NULL CHECK (object_name ~ '^ca-[0-9a-f]{48}$'),
    request_created_at timestamptz NOT NULL,
    expires_at timestamptz NOT NULL,
    runtime_revision text,
    runtime_service_name text,
    bound_uid text UNIQUE,
    bridge_state text NOT NULL DEFAULT 'Reserved'
        CHECK (bridge_state IN ('Reserved','Bound','Terminal')),
    result_code text NOT NULL DEFAULT '',
    admitted_at timestamptz,
    created_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    updated_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    UNIQUE (source_partition_key, source_row_key),
    UNIQUE (organization_id, owner_id, correlation_id),
    UNIQUE (request_hash),
    UNIQUE (object_name),
    CHECK (source_partition_key = organization_id || ':' || owner_id),
    CHECK (source_row_key = correlation_id),
    CHECK (expires_at = request_created_at + interval '120 seconds'),
    CHECK (admitted_at IS NOT NULL OR
        (bridge_state = 'Terminal' AND runtime_revision IS NULL AND bound_uid IS NULL)),
    CHECK ((runtime_revision IS NULL) = (runtime_service_name IS NULL))
);

CREATE INDEX browser_bridge_org_rate_idx
    ON browser_bridge_submissions (organization_id, admitted_at)
    WHERE admitted_at IS NOT NULL;
CREATE INDEX browser_bridge_nonterminal_idx
    ON browser_bridge_submissions (created_at)
    WHERE bridge_state <> 'Terminal';

COMMIT;
