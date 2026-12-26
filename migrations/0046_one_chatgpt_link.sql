-- Flyco control plane, issue: one `ChatGPT` link.
--
-- Every `ChatGPT` grant — whether Codex runs it natively or a model
-- gateway proxies it — becomes one row in `model_accounts`. The Codex
-- device-code path that sealed an independent grant into
-- `harness_accounts` is gone; a `harness_accounts` row is now either a
-- credential of its own (an API key, a Claude grant) or a *reference* to
-- a model account.
--
-- `model_accounts.native_only` marks the second class a migration can
-- produce: a user who separately linked a Codex `ChatGPT` grant *and* a
-- `ChatGPT` model account has two distinct grants, and neither may
-- overwrite the other — the Codex one becomes a `native_only` record the
-- user can unlink explicitly, while the shared account stays the
-- ordinary `native_only = 0` row every consumer defaults to. The
-- uniqueness key widens to `(user_id, provider, native_only)` so both
-- may coexist.
--
-- `harness_accounts.model_account_id` is the reference: set, the row is
-- a projection and `credential_enc` is `NULL` — there is no ciphertext
-- to open, only an account to delegate to. Unset, `credential_enc` holds
-- the credential exactly as before. A row where both are `NULL` is
-- dormant metadata — kept so relinking reuses it, hidden from lists.

ALTER TABLE model_accounts ADD COLUMN native_only INTEGER NOT NULL DEFAULT 0;
DROP INDEX one_model_account_per_user_provider;
CREATE UNIQUE INDEX one_model_account_per_user_provider
    ON model_accounts(user_id, provider, native_only);

-- Fold the old Codex `ChatGPT` grants into `model_accounts`, keeping
-- each row's own id so the reference written below is identity rather
-- than lookup. `native_only` is set exactly when an ordinary `openai`
-- model account already exists — the dual-linked case.
INSERT INTO model_accounts
    (id, user_id, provider, label, credential_enc,
     linked_at_unix, expires_at_unix, native_only)
SELECT h.id, h.user_id, 'openai', h.label, h.credential_enc,
       h.linked_at_unix, h.expires_at_unix,
       EXISTS (SELECT 1 FROM model_accounts m
               WHERE m.user_id = h.user_id AND m.provider = 'openai')
FROM harness_accounts h
WHERE h.harness = 'codex' AND h.expires_at_unix IS NOT NULL;

ALTER TABLE harness_accounts ADD COLUMN model_account_id TEXT REFERENCES model_accounts(id) ON DELETE SET NULL;
ALTER TABLE harness_accounts ADD COLUMN sealed TEXT;
UPDATE harness_accounts SET
    model_account_id = CASE WHEN harness = 'codex' AND expires_at_unix IS NOT NULL
                            THEN id END,
    sealed = CASE WHEN harness = 'codex' AND expires_at_unix IS NOT NULL
                  THEN NULL ELSE credential_enc END;
ALTER TABLE harness_accounts DROP COLUMN credential_enc;
ALTER TABLE harness_accounts RENAME COLUMN sealed TO credential_enc;

-- Every ordinary `ChatGPT` account projects a Codex row, unless one is
-- there already — an existing row is either a native-only grant to
-- preserve or an explicit credential nobody may overwrite.
INSERT INTO harness_accounts
    (id, user_id, harness, label, linked_at_unix, expires_at_unix, model_account_id)
SELECT id, user_id, 'codex', label, linked_at_unix, expires_at_unix, id
FROM model_accounts
WHERE provider = 'openai' AND native_only = 0
ON CONFLICT (user_id, harness) DO NOTHING;
