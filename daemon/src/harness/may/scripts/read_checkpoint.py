# Reads one May session's context snapshot, its whole transcript-entry
# history and its visible messages out of `~/.may/history.db`, printing
# JSONL on stdout.
#
# One read transaction — the header, entries and messages describe a
# single consistent point of the source's history. Session-scoped rows
# only — May's pinned chat_schema.sql + session_context_snapshot_schema.sql
# (09276ebb).
# Runs `python3 -I` as the session's agent user; the database path and
# session id arrive as argv, never interpolated.
#
# argv: <history.db> <session-id> <max-upload-bytes>
import base64
import json
import os
import sqlite3
import sys
from pathlib import Path


def main() -> int:
    if len(sys.argv) != 4:
        return 2
    path, session_id, limit = sys.argv[1], sys.argv[2], int(sys.argv[3])
    # Read-only so a checkpoint read can never alter the daemon's own db.
    connection = sqlite3.connect(
        Path(path).absolute().as_uri() + "?mode=ro", uri=True
    )
    try:
        connection.execute("BEGIN")
        row = connection.execute(
            "SELECT checkpoint_blob, applied_seq, updated_at, format_version"
            " FROM session_context_snapshots WHERE session_id = ?",
            (session_id,),
        ).fetchone()
        # The session row is the authority: a session the db never heard
        # of dumps nothing, snapshot or not — and its archived flag rides
        # either header.
        meta = connection.execute(
            "SELECT updated_at, archived, profile_id FROM sessions WHERE id = ?",
            (session_id,),
        ).fetchone()
        if meta is None:
            return 0
        profile_id = meta[2]
        if row is not None:
            checkpoint_blob, applied_seq, updated_at, format_version = row
            header = {
                "type": "checkpoint",
                "checkpoint_blob": base64.b64encode(checkpoint_blob).decode("ascii"),
                "applied_seq": applied_seq,
                "updated_at": updated_at,
                "format_version": format_version,
                "archived": bool(meta[1]),
            }
        else:
            # No model snapshot — a session that only has transcript
            # history, or one rewound past its snapshot, still dumps its
            # history under a `history` header.
            header = {
                "type": "history",
                "applied_seq": -1,
                "updated_at": meta[0],
                "archived": bool(meta[1]),
            }
        # The restore rewrites attachment urls off this prefix — it is
        # data for that rewrite, never a lookup key anywhere else.
        header["source_session"] = session_id
        # May's one-shot rewind reminder — a timestamp, restored as-is.
        alert = connection.execute(
            "SELECT created_at FROM session_rewind_alerts WHERE session_id = ?",
            (session_id,),
        ).fetchone()
        if alert is not None:
            header["rewind_alert"] = alert[0]
        print(json.dumps(header))

        # Every transcript entry — the seqs the snapshot already folded
        # in too: May needs them to rewind past a stale checkpoint.
        entries = connection.execute(
            "SELECT seq, message_blob, committed_at"
            " FROM session_transcript_entries"
            " WHERE session_id = ? ORDER BY seq",
            (session_id,),
        )
        for seq, message_blob, committed_at in entries:
            print(
                json.dumps(
                    {
                        "type": "entry",
                        "seq": seq,
                        "message_blob": base64.b64encode(message_blob).decode("ascii"),
                        "committed_at": committed_at,
                    }
                )
            )

        # Private ask_user tool calls never leave the machine — neither
        # the call nor its completion. The card table names them where
        # the card survived; the record's own shape catches the rest.
        excluded = {
            call_id
            for (call_id,) in connection.execute(
                "SELECT call_id FROM message_tool_cards"
                " WHERE session_id = ?"
                " AND json_extract(card, '$.kind') IN ('askUser', 'ask_user')",
                (session_id,),
            )
        }

        rows = connection.execute(
            "SELECT m.role, m.content, m.timestamp, m.tool_call_id,"
            " m.provider_id, m.prompt_tokens, m.completion_tokens,"
            " m.total_tokens, m.cache_read_tokens, m.cache_write_tokens,"
            " m.context_window, m.elapsed_ms, m.attachments, m.reasoning,"
            " m.tool_calls, m.translation, m.thinking, w.transcript_seq"
            " FROM messages m"
            " LEFT JOIN session_prompt_watermarks w"
            " ON w.session_id = m.session_id AND w.message_id = m.id"
            " WHERE m.session_id = ?"
            " AND m.role IN ('user', 'assistant', 'tool', 'recap', 'turn_end')"
            " ORDER BY m.id",
            (session_id,),
        )
        # ids of tool calls whose `start` record was emitted — a
        # completion whose start never landed (a torn row, a suppressed
        # call) is never copied.
        started = set()
        # The stored leaves committed user attachments name — the only
        # files ever carried; a hidden row, a tool record or another
        # session's row never enumerates the filesystem.
        user_leaves = set()
        for (
            role,
            content,
            timestamp,
            tool_call_id,
            provider_id,
            prompt_tokens,
            completion_tokens,
            total_tokens,
            cache_read_tokens,
            cache_write_tokens,
            context_window,
            elapsed_ms,
            attachments,
            reasoning,
            tool_calls,
            translation,
            thinking,
            transcript_seq,
        ) in rows:
            if role == "tool":
                try:
                    record = json.loads(content)
                except (TypeError, ValueError):
                    # An unreadable tool payload never leaves the machine.
                    continue
                if not isinstance(record, dict):
                    continue
                call = record.get("id") or tool_call_id
                if call in excluded or tool_call_id in excluded:
                    continue
                name = record.get("name", "")
                arguments = record.get("arguments", "")
                if name == "ask_user" or "ask_user" in str(arguments):
                    if call is not None:
                        excluded.add(call)
                    if tool_call_id is not None:
                        excluded.add(tool_call_id)
                    continue
                stage = record.get("stage")
                if stage == "start":
                    if call is not None:
                        started.add(call)
                    if tool_call_id is not None:
                        started.add(tool_call_id)
                elif stage in ("end", "stopped") and (
                    call in started or tool_call_id in started
                ):
                    pass
                else:
                    # Anything else — an unmatched completion, a record
                    # with no stage — never leaves the machine.
                    continue
            if role == "user":
                user_leaves.update(attachment_leaves(attachments, session_id))
            print(
                json.dumps(
                    {
                        "type": "message",
                        "role": role,
                        "content": content,
                        "timestamp": timestamp,
                        "tool_call_id": tool_call_id,
                        "provider_id": provider_id,
                        "prompt_tokens": prompt_tokens,
                        "completion_tokens": completion_tokens,
                        "total_tokens": total_tokens,
                        "cache_read_tokens": cache_read_tokens,
                        "cache_write_tokens": cache_write_tokens,
                        "context_window": context_window,
                        "elapsed_ms": elapsed_ms,
                        "attachments": attachments,
                        "reasoning": reasoning,
                        "tool_calls": tool_calls,
                        "translation": translation,
                        "thinking": thinking,
                        "transcript_seq": transcript_seq,
                    }
                )
            )
        # The stored files those committed user attachments reference —
        # once per distinct leaf, in a deterministic order, after every
        # message. `attachment_leaves` already refused anything that is
        # not exactly the session's own served name; the read itself
        # opens by dir_fd under `.may` so nothing outside it can open.
        if user_leaves:
            may_fd = may_dir_fd(path)
            files_fd = None
            try:
                files_fd = open_files_dir(may_fd, profile_id, session_id)
                for leaf in sorted(user_leaves):
                    data = read_stored_file(files_fd, leaf, limit)
                    print(
                        json.dumps(file_record(leaf, data), separators=(",", ":"))
                    )
            finally:
                if files_fd is not None:
                    os.close(files_fd)
                os.close(may_fd)
    finally:
        connection.close()
    return 0


sys.exit(main())
