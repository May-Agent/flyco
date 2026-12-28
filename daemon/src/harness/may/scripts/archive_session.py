# Test fixture only — simulates what May's own `PATCH archived` writes:
# the flag itself, and unpinning + unfoldering the session the way the
# native route does when it accepts the change. The caller is the
# test's mock; the database path, session id and flag arrive as argv.
#
# argv: <history.db> <session-id> <0|1>
import sqlite3
import sys


def main() -> int:
    if len(sys.argv) != 4:
        return 2
    path, session_id, flag = sys.argv[1], sys.argv[2], sys.argv[3]
    connection = sqlite3.connect(path)
    try:
        connection.execute(
            "UPDATE sessions SET archived = ?, pinned = 0, folder_id = NULL WHERE id = ?",
            (int(flag), session_id),
        )
        connection.commit()
    finally:
        connection.close()
    return 0


sys.exit(main())
