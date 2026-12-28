# One May session's archive-relevant state out of `~/.may/history.db`:
# the flag itself, the row's freshness marker and the message head a
# transcript page must not overtake. Read-only — the URI's `mode=ro`
# makes a write impossible. Runs `python3 -I` as the session's agent
# user; the database path and session id arrive as argv, never
# interpolated.
#
# argv: <history.db> <session-id>
import json
import sqlite3
import sys
from pathlib import Path


def main() -> int:
    if len(sys.argv) != 3:
        return 2
    path, session_id = sys.argv[1], sys.argv[2]
    with sqlite3.connect(Path(path).resolve().as_uri() + "?mode=ro", uri=True) as db:
        row = db.execute(
            "SELECT s.archived, s.updated_at,"
            " (SELECT MAX(m.id) FROM messages m WHERE m.session_id = s.id),"
            " s.pinned, s.folder_id FROM sessions s WHERE s.id = ?",
            (session_id,),
        ).fetchone()
        if row is None:
            return 3
        print(
            json.dumps(
                dict(
                    archived=bool(row[0]),
                    updated_at=row[1],
                    head=row[2],
                    pinned=bool(row[3]),
                    folder=row[4],
                )
            )
        )
    return 0


sys.exit(main())
