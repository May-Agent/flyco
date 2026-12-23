# Reads one May session's context checkpoint and its post-checkpoint
# transcript entries out of `~/.may/history.db`, printing JSONL on stdout.
#
# Session-scoped rows only — May v0.1.1's `session_context_snapshots` and
# `session_transcript_entries` (src/db/context_snapshot.rs +
# chat_schema.sql). Runs `python3 -I` as the session's agent user; the
# database path and session id arrive as argv, never interpolated.
#
# argv: <history.db> <session-id>
import base64
import json
import sqlite3
import sys


def main() -> int:
    if len(sys.argv) != 3:
        return 2
    path, session_id = sys.argv[1], sys.argv[2]
    # Read-only so a checkpoint read can never alter the daemon's own db.
    connection = sqlite3.connect(f"file:{path}?mode=ro", uri=True)
    try:
        row = connection.execute(
            "SELECT checkpoint_blob, applied_seq, updated_at, format_version"
            " FROM session_context_snapshots WHERE session_id = ?",
            (session_id,),
        ).fetchone()
        if row is None:
            return 0
        checkpoint_blob, applied_seq, updated_at, format_version = row
        print(
            json.dumps(
                {
                    "type": "checkpoint",
                    "checkpoint_blob": base64.b64encode(checkpoint_blob).decode("ascii"),
                    "applied_seq": applied_seq,
                    "updated_at": updated_at,
                    "format_version": format_version,
                }
            )
        )
        entries = connection.execute(
            "SELECT seq, message_blob, committed_at"
            " FROM session_transcript_entries"
            " WHERE session_id = ? AND seq > ? ORDER BY seq",
            (session_id, applied_seq),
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
    finally:
        connection.close()
    return 0


sys.exit(main())
