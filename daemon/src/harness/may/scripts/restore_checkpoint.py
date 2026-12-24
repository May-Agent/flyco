# Restores a May checkpoint captured on another machine into THIS
# machine's `~/.may/history.db`, under the new session id the local
# daemon issued. One transaction: either the whole checkpoint lands or
# nothing does, so a torn restore never leaves a half-built session.
#
# The JSONL on stdin is exactly what `read_checkpoint.py` printed on the
# source machine — a `checkpoint` line and the transcript `entry` lines
# that came after it. Runs `python3 -I` as the session's agent user.
#
# argv: <history.db> <new-session-id>
import base64
import json
import sqlite3
import sys


def main() -> int:
    if len(sys.argv) != 3:
        return 2
    path, session_id = sys.argv[1], sys.argv[2]
    lines = []
    for raw in sys.stdin.buffer:
        raw = raw.strip()
        if raw:
            lines.append(json.loads(raw))
    if not any(line.get("type") == "checkpoint" for line in lines):
        return 3
    connection = sqlite3.connect(path)
    try:
        with connection:
            for line in lines:
                kind = line.get("type")
                if kind == "checkpoint":
                    # May's own upsert shape (context_snapshot.rs): a fresh
                    # session's row cannot exist yet, so this is the INSERT
                    # branch in practice.
                    connection.execute(
                        "INSERT INTO session_context_snapshots"
                        " (session_id, checkpoint_blob, applied_seq, updated_at, format_version)"
                        " VALUES (?, ?, ?, ?, ?)"
                        " ON CONFLICT(session_id) DO UPDATE SET"
                        " checkpoint_blob = excluded.checkpoint_blob,"
                        " applied_seq = excluded.applied_seq,"
                        " updated_at = excluded.updated_at,"
                        " format_version = excluded.format_version",
                        (
                            session_id,
                            sqlite3.Binary(base64.b64decode(line["checkpoint_blob"])),
                            line["applied_seq"],
                            line["updated_at"],
                            line["format_version"],
                        ),
                    )
                elif kind == "entry":
                    connection.execute(
                        "INSERT OR IGNORE INTO session_transcript_entries"
                        " (session_id, seq, message_blob, committed_at)"
                        " VALUES (?, ?, ?, ?)",
                        (
                            session_id,
                            line["seq"],
                            sqlite3.Binary(base64.b64decode(line["message_blob"])),
                            line["committed_at"],
                        ),
                    )
    finally:
        connection.close()
    return 0


sys.exit(main())
