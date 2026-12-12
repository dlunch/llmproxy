ALTER TABLE provider_instances
    DROP CONSTRAINT provider_instances_kind_check,
    ADD CONSTRAINT provider_instances_kind_check CHECK (kind IN ('codex', 'claude', 'anthropic'));

CREATE TABLE anthropic_credentials (
    provider_id text PRIMARY KEY REFERENCES provider_instances(id),
    api_key text NOT NULL CHECK (api_key <> ''),
    updated_at timestamptz NOT NULL DEFAULT now()
);
