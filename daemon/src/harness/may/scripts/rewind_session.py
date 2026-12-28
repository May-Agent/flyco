# Test-only native-rewind simulation on an isolated fixture db — never
# run against a live path. argv: <db> <session-id> <entry-id> <alert-at>.
# Refuses (exit 3) when the named row is not a user prompt — the real
# action's 409 is May's own; the fixture mirrors it only. Prints the
# first removed row's id: hidden context immediately preceding the
# prompt is part of its cut, so the answer may sit below the request.
import sqlite3
import sys


def main() -> int:
    if len(sys.argv) != 5:
        return 2
    db, session_id, entry_id, alert_at = sys.argv[1], sys.argv[2], int(sys.argv[3]), sys.argv[4]
    connection = sqlite3.connect(db)
    try:
        connection.execute("BEGIN IMMEDIATE")
        user = connection.execute(
            "SELECT 1 FROM messages WHERE session_id = ? AND id = ? AND role = 'user'",
            (session_id, entry_id),
        ).fetchone()
        if user is None:
            connection.execute("ROLLBACK")
            return 3
        cut = entry_id
        while connection.execute(
            "SELECT 1 FROM messages WHERE session_id = ? AND id = ? AND role = 'hidden_context'",
            (session_id, cut - 1),
        ).fetchone():
            cut -= 1
        connection.execute(
            "DELETE FROM messages WHERE session_id = ? AND id >= ?",
            (session_id, cut),
        )
        connection.execute(
            "DELETE FROM session_pending_message_entries WHERE session_id = ?",
            (session_id,),
        )
        connection.execute(
            "INSERT OR REPLACE INTO session_rewind_alerts(session_id, created_at)"
            " VALUES (?, ?)",
            (session_id, alert_at),
        )
        connection.execute("COMMIT")
    except Exception:
        connection.execute("ROLLBACK")
        return 5
    finally:
        connection.close()
    print(cut)
    return 0


sys.exit(main())
