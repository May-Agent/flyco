-- The source machine's rows for `may_checkpoint_history_survives_machine_change`:
-- a snapshot applied through seq 4, transcript rows on both sides of it,
-- visible and private messages, watermarks, cards and foreign sentinels.
INSERT INTO sessions (id, preview, message_count, pinned, archived, created_at, updated_at)
VALUES ('old-session', NULL, 0, 0, 0, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO session_context_snapshots VALUES ('old-session', X'534e415053484f542d424c4f42', 4, '2026-01-01T00:00:00Z', 3);
INSERT INTO session_transcript_entries VALUES ('old-session', 3, X'454e5452592d5448524545', '2026-01-01T00:00:00Z');
INSERT INTO session_transcript_entries VALUES ('old-session', 8, X'454e5452592d4549474854', '2026-01-01T00:00:01Z');
INSERT INTO session_transcript_entries VALUES ('old-session', 9, X'454e5452592d4e494e45', '2026-01-01T00:00:02Z');
INSERT INTO messages (session_id, role, content, timestamp, attachments)
VALUES ('old-session', 'user', 'same words', '2026-01-01T00:00:00Z',
'[{"id":"att-1","name":"f.txt","type":"text","url":"/api/sessions/old-session/files/a.txt"}]');
INSERT INTO session_prompt_watermarks VALUES ('old-session', 1, 8);
INSERT INTO messages (session_id, role, content, timestamp)
VALUES ('old-session', 'user', 'same words', '2026-01-01T00:00:01Z');
INSERT INTO messages (session_id, role, content, timestamp, provider_id, prompt_tokens, completion_tokens, total_tokens, thinking)
VALUES ('old-session', 'assistant', 'the reply', '2026-01-01T00:00:02Z', 'prov', 10, 5, 15, '中文 日本語 한국어');
INSERT INTO messages (session_id, role, content, timestamp, tool_call_id)
VALUES ('old-session', 'tool', '{"stage":"start","id":"call-1","name":"terminal","arguments":"ls -la"}', '2026-01-01T00:00:03Z', 'call-1');
INSERT INTO messages (session_id, role, content, timestamp, tool_call_id)
VALUES ('old-session', 'tool', '{"stage":"end","id":"call-1","name":"terminal","result":"ok"}', '2026-01-01T00:00:04Z', 'call-1');
INSERT INTO messages (session_id, role, content, timestamp, tool_call_id)
VALUES ('old-session', 'tool', '{"stage":"start","id":"call-2","name":"terminal","arguments":"may ask_user --answer"}', '2026-01-01T00:00:05Z', 'call-2');
INSERT INTO messages (session_id, role, content, timestamp, tool_call_id)
VALUES ('old-session', 'tool', '{"stage":"end","id":"call-2","name":"terminal","result":"answer"}', '2026-01-01T00:00:06Z', 'call-2');
INSERT INTO messages (session_id, role, content, timestamp, tool_call_id)
VALUES ('old-session', 'tool', '{"stage":"start","id":"call-3","name":"terminal","arguments":"ls"}', '2026-01-01T00:00:07Z', 'call-3');
INSERT INTO messages (session_id, role, content, timestamp, tool_call_id)
VALUES ('old-session', 'tool', '{"stage":"end","id":"call-3","name":"terminal","result":"ok"}', '2026-01-01T00:00:08Z', 'call-3');
INSERT INTO message_tool_cards VALUES ('old-session', 'call-3', '{"kind":"askUser"}');
INSERT INTO messages (session_id, role, content, timestamp, tool_call_id)
VALUES ('old-session', 'tool', '{"stage":"end","id":"call-9","name":"terminal","result":"orphan"}', '2026-01-01T00:00:09Z', 'call-9');
INSERT INTO messages (session_id, role, content, timestamp)
VALUES ('old-session', 'hidden_context', '<ctx/>', '2026-01-01T00:00:10Z');
INSERT INTO messages (session_id, role, content, timestamp)
VALUES ('other-session', 'user', 'a foreign row', '2026-01-01T00:00:11Z');
