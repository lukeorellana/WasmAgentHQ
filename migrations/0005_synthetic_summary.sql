ALTER TABLE browser_bridge_submissions
    ADD COLUMN workflow text NOT NULL DEFAULT 'synthetic-delegation-v1'
    CHECK (workflow IN ('synthetic-delegation-v1', 'synthetic-summary-v1'));
