ALTER TABLE provider_instances
    ADD COLUMN base_url text,
    ADD COLUMN api text CHECK (api IN ('chat_completions', 'responses')),
    DROP CONSTRAINT provider_instances_kind_check,
    ADD CONSTRAINT provider_instances_kind_check
        CHECK (kind IN ('codex', 'claude', 'anthropic', 'openai', 'openai_compatible')),
    ADD CONSTRAINT provider_instances_endpoint_check CHECK (
        (kind IS NOT DISTINCT FROM 'openai_compatible') = (base_url IS NOT NULL)
        AND (base_url IS NULL) = (api IS NULL)
    );
