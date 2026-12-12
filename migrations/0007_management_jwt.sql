ALTER TABLE accounts
    ADD COLUMN login_generation bigint NOT NULL DEFAULT 0 CHECK (login_generation >= 0);

DROP TABLE management_sessions;
