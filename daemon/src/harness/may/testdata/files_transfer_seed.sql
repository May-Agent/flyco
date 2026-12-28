-- `may_file_records_transfer_end_to_end`'s source: a snapshot, two
-- user prompts (the second re-referencing the first's file), the
-- `100%.txt` raw-percent leaf, and an inline mention.
INSERT INTO sessions (id, preview, message_count, pinned, archived, created_at, updated_at)
VALUES ('old-session', NULL, 0, 0, 0, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO session_context_snapshots VALUES ('old-session', X'53', 0, '2026-01-01T00:00:00Z', 3);
INSERT INTO messages (session_id, role, content, timestamp, attachments)
VALUES ('old-session', 'user', 'first', '2026-01-01T00:00:00Z',
'[{"id":"a1","name":"f.txt","type":"file","url":"/api/sessions/old-session/files/a.txt"},
  {"id":"a2","name":"pct.txt","type":"file","url":"/api/sessions/old-session/files/100%.txt"}]');
INSERT INTO messages (session_id, role, content, timestamp, attachments)
VALUES ('old-session', 'user', 'second', '2026-01-01T00:00:01Z',
'[{"id":"a3","name":"f-again.txt","type":"file","url":"/api/sessions/old-session/files/a.txt"}]');
INSERT INTO messages (session_id, role, content, timestamp, attachments)
VALUES ('old-session', 'user', 'mention', '2026-01-01T00:00:02Z',
'[{"id":"a4","name":"note","type":"text","url":"","textContent":"inline words"}]');
