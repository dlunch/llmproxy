ALTER TABLE provider_instances
    DROP CONSTRAINT provider_instances_kind_check,
    ADD CONSTRAINT provider_instances_kind_check CHECK (kind IN ('codex', 'claude', 'anthropic', 'openai'));
