# One May session's archive-relevant state out of `~/.may/history.db`:
# the flag itself, the row's freshness marker and the message head a
# transcript page must not overtake. Read-only — the URI's `mode=ro`
# makes a write impossible. Runs `python3 -I` as the session's agent
# user; the database path and session id arrive as argv, never
# interpolated.
#
# argv: <history.db> <session-id> [target-message-id]
import json
import sqlite3
import sys
from pathlib import Path


def main() -> int:
    if len(sys.argv) not in (3, 4):
        return 2
    path, session_id = sys.argv[1], sys.argv[2]
    target = int(sys.argv[3]) if len(sys.argv) == 4 else None
    with sqlite3.connect(Path(path).resolve().as_uri() + "?mode=ro", uri=True) as db:
        db.execute("BEGIN")
        row = db.execute(
            "SELECT s.archived, s.updated_at,"
            " (SELECT MAX(m.id) FROM messages m WHERE m.session_id = s.id),"
            " s.pinned, s.folder_id FROM sessions s WHERE s.id = ?",
            (session_id,),
        ).fetchone()
        if row is None:
            return 3
        out = dict(
            archived=bool(row[0]),
            updated_at=row[1],
            head=row[2],
            pinned=bool(row[3]),
            folder=row[4],
            # The uncommitted queue — ids and states only, never content:
            # a confirmation minted on another queue must refuse.
            queue=[
                list(entry)
                for entry in db.execute(
                    "SELECT id, state FROM session_pending_message_entries"
                    " WHERE session_id = ? AND state != 'committed' ORDER BY id",
                    (session_id,),
                )
            ],
            prompts=db.execute(
                "SELECT COUNT(*) FROM messages WHERE session_id = ? AND role = 'user'",
                (session_id,),
            ).fetchone()[0],
        )
        if target is not None:
            found = db.execute(
                "SELECT attachments FROM messages WHERE session_id = ? AND id = ?"
                " AND role = 'user'",
                (session_id, target),
            ).fetchone()
            if found is not None:
                out["target"] = dict(
                    # The user rows strictly above the target — the
                    # count a successful cut leaves; the caller compares
                    # the post state against it, never "fewer than".
                    prompts=db.execute(
                        "SELECT COUNT(*) FROM messages WHERE session_id = ?"
                        " AND role = 'user' AND id < ?",
                        (session_id, target),
                    ).fetchone()[0],
                    attachments=json.loads(found[0] or "[]"),
                )
        print(json.dumps(out))
    return 0


sys.exit(main())
