BEGIN;

ALTER TABLE policy_snapshots
    ADD COLUMN runtime_revision text;

-- Existing snapshots predate revision-named SpinApps. Give them a stable identity
-- that no legacy logical-name SpinApp can satisfy, so workers fail them closed.
UPDATE policy_snapshots
SET runtime_revision = md5('wasmagenthq-legacy:' || id::text)
    || md5(id::text || ':runtime-revision');

ALTER TABLE policy_snapshots
    ALTER COLUMN runtime_revision SET NOT NULL;

ALTER TABLE policy_snapshots
    ADD CONSTRAINT policy_snapshots_runtime_revision_check
    CHECK (runtime_revision ~ '^[0-9a-f]{64}$');

COMMIT;
