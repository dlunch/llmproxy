-- Credentials are rejected only for the login generation upstream refused; a new login clears it.
ALTER TABLE provider_instances ADD COLUMN rejected_login_generation bigint;
