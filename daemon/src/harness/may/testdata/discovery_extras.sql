-- Rows `machine_change_seed.sql` lacks: a `cwd` each on the two listed
-- sessions, an archived session, and one that never prompted. Real
-- RFC3339 timestamps, as May writes them.
UPDATE sessions SET cwd = '/w/a' WHERE id = 'old-session';
UPDATE sessions SET cwd = '/w/b' WHERE id = 'other-session';
INSERT INTO sessions (id, preview, message_count, pinned, archived, created_at, updated_at)
VALUES ('archived-one', NULL, 1, 0, 1, '2026-01-01T00:00:00Z', '2026-01-02T00:00:00Z');
INSERT INTO messages (session_id, role, content, timestamp)
VALUES ('archived-one', 'user', 'old words', '2026-01-01T00:00:00Z');
INSERT INTO sessions (id, preview, message_count, pinned, archived, created_at, updated_at)
VALUES ('empty-session', NULL, 0, 0, 0, '2026-01-01T00:00:00Z', '2026-01-02T00:00:00Z');
