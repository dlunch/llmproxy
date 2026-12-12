LOCK TABLE provider_credentials, claude_credentials, anthropic_credentials IN ACCESS EXCLUSIVE MODE;

ALTER TABLE provider_credentials
    ALTER COLUMN access_token DROP NOT NULL,
    ALTER COLUMN refresh_token DROP NOT NULL,
    ALTER COLUMN account_id DROP NOT NULL,
    ADD COLUMN metadata jsonb CHECK (jsonb_typeof(metadata) = 'object'),
    ADD COLUMN config jsonb CHECK (jsonb_typeof(config) = 'object');

-- Reject ambiguous legacy assignments before a secret can be used by another upstream.
DO $$
BEGIN
    IF EXISTS (
        SELECT 1 FROM (
            SELECT provider_id, 'codex' AS kind FROM provider_credentials
            UNION ALL SELECT provider_id, 'claude' FROM claude_credentials
            UNION ALL SELECT provider_id, 'anthropic' FROM anthropic_credentials
        ) c JOIN provider_instances p ON p.id = c.provider_id
        WHERE p.kind IS DISTINCT FROM c.kind
    ) THEN
        RAISE EXCEPTION 'Credential source does not match provider kind';
    END IF;
END;
$$;

-- Only extract fields the host understands. Keep other values in the original document.
WITH parsed AS (
    SELECT *, CASE WHEN jsonb_typeof(credentials #> '{claudeAiOauth,accessToken}') = 'string'
                   THEN credentials #>> '{claudeAiOauth,accessToken}' END AS access_token,
              CASE WHEN jsonb_typeof(credentials #> '{claudeAiOauth,refreshToken}') = 'string'
                   THEN credentials #>> '{claudeAiOauth,refreshToken}' END AS refresh_token,
              CASE WHEN jsonb_typeof(credentials #> '{claudeAiOauth,expiresAt}') = 'number'
                    AND (credentials #>> '{claudeAiOauth,expiresAt}') ~ '^-?[0-9]+$'
                   THEN (credentials #>> '{claudeAiOauth,expiresAt}')::numeric END AS millis
    FROM claude_credentials
)
INSERT INTO provider_credentials(provider_id, access_token, refresh_token, expires_at, updated_at, metadata, config)
SELECT provider_id, access_token, refresh_token,
       timestamptz 'epoch' + millis * interval '1 millisecond', updated_at,
       CASE WHEN jsonb_typeof(credentials->'claudeAiOauth') = 'object' THEN
           jsonb_set(credentials, '{claudeAiOauth}', (credentials->'claudeAiOauth') - array_remove(ARRAY[
               CASE WHEN access_token IS NOT NULL THEN 'accessToken' END,
               CASE WHEN refresh_token IS NOT NULL THEN 'refreshToken' END,
               CASE WHEN millis IS NOT NULL THEN 'expiresAt' END
           ], NULL))
       ELSE credentials END,
       jsonb_build_object('hasCompletedOnboarding', has_completed_onboarding)
           || CASE WHEN oauth_account IS NULL THEN '{}'::jsonb ELSE jsonb_build_object('oauthAccount', oauth_account) END
           || CASE WHEN user_id IS NULL THEN '{}'::jsonb ELSE jsonb_build_object('userID', user_id) END
FROM parsed;

INSERT INTO provider_credentials(provider_id, access_token, updated_at)
SELECT provider_id, api_key, updated_at FROM anthropic_credentials;

DROP TABLE claude_credentials, anthropic_credentials;
