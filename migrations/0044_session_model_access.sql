-- Flyco control plane, issue #446: a session's daemon asks the control
-- plane for the access token its inference runs under — centralized
-- renewal, so the single-use refresh token never leaves the Worker.
--
-- `sessions.model_account_id` binds a session to the unified model account
-- its inference bills to. Keep the selection on archived sessions after
-- unlink. A later resume must report the missing account rather than
-- switch to a harness credential.
ALTER TABLE sessions ADD COLUMN model_account_id TEXT;
CREATE INDEX sessions_by_model_account ON sessions(model_account_id, state) WHERE model_account_id IS NOT NULL;

-- `model_accounts.refresh_until_unix` is the lease one renewal holds while
-- its vendor exchange is in flight: the refresh token is single-use, so
-- two issuers must never redeem it at once. A deadline rather than a lock
-- row, because a Worker that dies mid-exchange releases it by never coming
-- back.
ALTER TABLE model_accounts ADD COLUMN refresh_until_unix INTEGER NOT NULL DEFAULT 0;
