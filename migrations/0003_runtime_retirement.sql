CREATE TABLE runtime_lifecycle (
    runtime_revision text NOT NULL,
    service_name text NOT NULL,
    state text NOT NULL DEFAULT 'Active' CHECK (state IN ('Active','Retiring','Deleting','Retired')),
    PRIMARY KEY (runtime_revision, service_name)
);

CREATE TABLE runtime_admissions (
    admission_uid uuid PRIMARY KEY,
    runtime_revision text NOT NULL,
    service_name text NOT NULL,
    object_kind text NOT NULL CHECK (object_kind IN ('AgentTask','WasmAgent','SpinApp')),
    namespace text NOT NULL,
    object_name text NOT NULL,
    object_spec jsonb NOT NULL,
    observed_uid text,
    source_released boolean NOT NULL DEFAULT false,
    source_generation bigint NOT NULL DEFAULT 0 CHECK (source_generation >= 0),
    created_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    FOREIGN KEY (runtime_revision, service_name) REFERENCES runtime_lifecycle(runtime_revision, service_name)
);
CREATE INDEX runtime_admissions_pending_idx ON runtime_admissions(runtime_revision, service_name) WHERE observed_uid IS NULL;
