# Test fixture only — creates `history.db` by running the SQL on stdin
# (the pinned May schema in `testdata/may_schema.sql` followed by the
# test's seed statements), committed in one shot. Never a production
# path: it executes whatever stdin carries because the caller is the
# test itself.
#
# argv: <history.db>
import sqlite3
import sys


def main() -> int:
    if len(sys.argv) != 2:
        return 2
    connection = sqlite3.connect(sys.argv[1])
    try:
        connection.executescript(sys.stdin.read())
    finally:
        connection.close()
    return 0


sys.exit(main())
