CREATE TABLE IF NOT EXISTS provider_runtime_policy (
    id boolean PRIMARY KEY DEFAULT true CHECK (id),
    model_kill_switch boolean NOT NULL DEFAULT false,
    search_kill_switch boolean NOT NULL DEFAULT false,
    max_hourly_model_tokens bigint CHECK (max_hourly_model_tokens > 0),
    max_hourly_web_searches bigint CHECK (max_hourly_web_searches > 0),
    policy_epoch bigint NOT NULL DEFAULT 1,
    updated_at timestamptz NOT NULL DEFAULT now()
);

INSERT INTO provider_runtime_policy (id) VALUES (true) ON CONFLICT (id) DO NOTHING;
