ALTER TABLE operations ADD COLUMN reserved_model_tokens bigint
    CHECK (reserved_model_tokens > 0);
