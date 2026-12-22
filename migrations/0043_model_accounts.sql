-- Unified model accounts: subscriptions a session may infer through,
-- independently of which coding harness drives it.
--
-- Separate from `harness_accounts`, whose `(user_id, harness)` uniqueness
-- expresses the opposite fact. One user links at most one subscription per
-- model vendor; relinking replaces the sealed grant through the same
-- conflict target the harness table uses.

CREATE TABLE model_accounts (
    id              TEXT    PRIMARY KEY,
    user_id         TEXT    NOT NULL REFERENCES users(id),
    provider        TEXT    NOT NULL
        CHECK (provider IN ('openai', 'xai')),
    label           TEXT    NOT NULL,
    credential_enc  TEXT    NOT NULL,
    linked_at_unix  INTEGER NOT NULL,
    expires_at_unix INTEGER NOT NULL
);

CREATE UNIQUE INDEX one_model_account_per_user_provider
    ON model_accounts (user_id, provider);
