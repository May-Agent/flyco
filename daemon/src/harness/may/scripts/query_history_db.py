# Test fixture only — runs the SELECT on stdin against `history.db` and
# prints each row as a JSON array (blobs as hex strings) on stdout, one
# line per row. The caller is the test itself.
#
# argv: <history.db>
import json
import sqlite3
import sys


def main() -> int:
    if len(sys.argv) != 2:
        return 2
    connection = sqlite3.connect(sys.argv[1])
    try:
        for row in connection.execute(sys.stdin.read()):
            print(json.dumps([column.hex() if isinstance(column, bytes) else column for column in row]))
    finally:
        connection.close()
    return 0


sys.exit(main())
