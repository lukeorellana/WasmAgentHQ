ALTER TABLE browser_bridge_submissions
    DROP CONSTRAINT browser_bridge_submissions_workflow_check,
    ADD COLUMN schema_version smallint NOT NULL DEFAULT 1,
    ADD COLUMN request_ref text,
    ADD COLUMN result_ref text,
    ADD CONSTRAINT browser_bridge_submission_contract CHECK (
        (schema_version = 1 AND workflow IN ('synthetic-delegation-v1', 'synthetic-summary-v1')
            AND request_ref IS NULL AND result_ref IS NULL)
        OR
        (schema_version = 2 AND workflow = 'owned-browser-call-summary-v1'
            AND request_ref IS NOT NULL AND request_ref = source_row_key
            AND result_ref IS NOT NULL AND result_ref ~ '^[0-9a-f]{64}$')
    );
