-- no-transaction
CREATE INDEX CONCURRENTLY IF NOT EXISTS operations_capability_created_at_idx
    ON operations (capability, created_at);
