-- A committed user attachment whose stored bytes are gone — the dump
-- fails rather than shipping a half conversation.
INSERT INTO sessions (id, preview, message_count, pinned, archived, created_at, updated_at)
VALUES ('gone-file', NULL, 1, 0, 0, '2026-01-01T00:00:00Z', '2026-01-02T00:00:00Z');
INSERT INTO messages (session_id, role, content, timestamp, attachments)
VALUES ('gone-file', 'user', 'see file', '2026-01-01T00:00:00Z',
'[{"id":"a0","name":"f","type":"file","url":"/api/sessions/gone-file/files/gone.txt"}]');
