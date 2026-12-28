# Restores a May checkpoint captured on another machine into THIS
# machine's `~/.may/history.db`, under the new session id the local
# daemon issued. One IMMEDIATE transaction: either the whole dump lands
# or nothing does, so a torn restore never leaves a half-built session —
# and a destination that already holds rows refuses outright rather than
# clobber the session the local daemon just made.
#
# The JSONL on stdin is exactly what `read_checkpoint.py` printed on the
# source machine — a `checkpoint` or `history` header, the transcript
# `entry` lines and the visible `message` records. Runs `python3 -I` as
# the session's agent user.
#
# argv: <history.db> <new-session-id> <max-upload-bytes>
import base64
import json
import os
import sqlite3
import sys

# The preview the session list shows — May's own `truncate_preview`:
# the trimmed content's first hundred characters.
PREVIEW_MAX_CHARS = 100

# The roles the dump may carry — everything else (system, hidden
# context, interaction rows, approvals) never crossed the wire.
VISIBLE_ROLES = ("user", "assistant", "tool", "recap", "turn_end")

# Record types the dump may carry — flyco's own trailing records are the
# Rust side's business; May's tables never see them. `flyco_file` is a
# stored attachment's bytes — installed to the filesystem, never a row.
KNOWN_TYPES = (
    "checkpoint", "history", "entry", "message", "flyco_modes", "flyco_tasks",
    "flyco_file",
)


def truncate_preview(content):
    trimmed = content.strip()
    if len(trimmed) > PREVIEW_MAX_CHARS:
        return trimmed[:PREVIEW_MAX_CHARS] + "..."
    return trimmed


def rewrite_attachments(raw, source_session, session_id):
    """Attachment urls named the source machine's session — the restore
    rewrites that exact `/api/sessions/{source}/files/` prefix to the
    destination's own, through the JSON value, never by string surgery."""
    if raw is None:
        return raw
    if source_session is None:
        raise ValueError("the dump has attachments but no source session")
    try:
        items = json.loads(raw)
    except (TypeError, ValueError):
        raise ValueError("a message record's attachments did not parse")
    if not isinstance(items, list):
        raise ValueError("a message record's attachments is not a list")
    prefix = f"/api/sessions/{source_session}/files/"
    changed = False
    for item in items:
        if isinstance(item, dict):
            url = item.get("url")
            if isinstance(url, str) and url.startswith(prefix):
                item["url"] = f"/api/sessions/{session_id}/files/" + url[len(prefix):]
                changed = True
    return json.dumps(items) if changed else raw


def main() -> int:
    if len(sys.argv) != 4:
        return 2
    path, session_id, limit = sys.argv[1], sys.argv[2], int(sys.argv[3])
    connection = sqlite3.connect(path)
    try:
        # Every write runs under this one deferred transaction — a
        # failure anywhere rolls the whole dump back.
        connection.execute("BEGIN IMMEDIATE")
        # A fresh destination only: prior history would be clobbered.
        occupied = (
            connection.execute(
                "SELECT 1 FROM session_context_snapshots WHERE session_id = ? LIMIT 1",
                (session_id,),
            ).fetchone()
            or connection.execute(
                "SELECT 1 FROM session_transcript_entries WHERE session_id = ? LIMIT 1",
                (session_id,),
            ).fetchone()
            or connection.execute(
                "SELECT 1 FROM messages WHERE session_id = ? LIMIT 1", (session_id,)
            ).fetchone()
        )
        if occupied:
            connection.execute("ROLLBACK")
            return 4
        header_seen = False
        source_session = None
        rewind_alert = None
        last_seq = None
        visible = 0
        preview = None
        # The stored files the dump references — leaves the committed
        # user rows name (validated as the source's served names), and
        # the `flyco_file` payloads the dump's tail carried.
        expected_leaves = set()
        payloads = {}
        # The files THIS restore made — `(leaf, dev, ino)` so a failure
        # unlinks exactly them; anything that predates the attempt or
        # was swapped under us stays. The `files` fd is opened once and
        # rides through commit or rollback.
        installed = []
        may_fd = None
        files_fd = None
        try:
            for at, line in enumerate(
                json.loads(raw) for raw in sys.stdin.buffer if raw.strip()
            ):
                if not isinstance(line, dict):
                    raise ValueError(f"dump line {at} is not an object")
                kind = line.get("type")
                if kind not in KNOWN_TYPES:
                    raise ValueError(f"dump line {at} has an unknown type {kind!r}")
                if kind in ("checkpoint", "history"):
                    if header_seen:
                        raise ValueError("the dump carries a second header")
                    if at != 0:
                        raise ValueError("the dump's header is not its first line")
                    header_seen = True
                    # Dumps predating attachment history carry no
                    # source_session — it is required only when a
                    # message's attachments need the url rewrite.
                    source_session = line.get("source_session")
                    if source_session is not None and (
                        not isinstance(source_session, str) or not source_session
                    ):
                        raise ValueError("invalid source session")
                    rewind_alert = line.get("rewind_alert")
                    if rewind_alert is not None and not isinstance(rewind_alert, str):
                        raise ValueError("invalid rewind alert")
                    if kind == "history":
                        if line.get("applied_seq") != -1 or not isinstance(
                            line.get("updated_at"), str
                        ):
                            raise ValueError("a history header is not well formed")
                    if kind == "checkpoint":
                        connection.execute(
                            "INSERT INTO session_context_snapshots"
                            " (session_id, checkpoint_blob, applied_seq, updated_at, format_version)"
                            " VALUES (?, ?, ?, ?, ?)",
                            (
                                session_id,
                                sqlite3.Binary(
                                    base64.b64decode(
                                        line["checkpoint_blob"], validate=True
                                    )
                                ),
                                line["applied_seq"],
                                line["updated_at"],
                                line["format_version"],
                            ),
                        )
                elif kind == "entry":
                    seq = line["seq"]
                    if not isinstance(seq, int) or isinstance(seq, bool):
                        raise ValueError(f"entry line {at} has a non-integer seq")
                    if last_seq is not None and seq <= last_seq:
                        raise ValueError("the dump's entries are not in seq order")
                    last_seq = seq
                    connection.execute(
                        "INSERT INTO session_transcript_entries"
                        " (session_id, seq, message_blob, committed_at)"
                        " VALUES (?, ?, ?, ?)",
                        (
                            session_id,
                            seq,
                            sqlite3.Binary(
                                base64.b64decode(line["message_blob"], validate=True)
                            ),
                            line["committed_at"],
                        ),
                    )
                elif kind == "message":
                    role = line.get("role")
                    if role not in VISIBLE_ROLES:
                        raise ValueError(f"message line {at} has an unseen role {role!r}")
                    content = line.get("content")
                    if not isinstance(content, str):
                        raise ValueError(f"message line {at} has no content")
                    if role == "user":
                        expected_leaves.update(
                            attachment_leaves(line.get("attachments"), source_session)
                        )
                    attachments = rewrite_attachments(
                        line.get("attachments"), source_session, session_id
                    )
                    cursor = connection.execute(
                        "INSERT INTO messages"
                        " (session_id, role, content, timestamp, tool_call_id,"
                        " provider_id, prompt_tokens, completion_tokens, total_tokens,"
                        " cache_read_tokens, cache_write_tokens, context_window,"
                        " elapsed_ms, attachments, reasoning, tool_calls, translation,"
                        " thinking)"
                        " VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                        (
                            session_id,
                            role,
                            content,
                            line.get("timestamp"),
                            line.get("tool_call_id"),
                            line.get("provider_id"),
                            line.get("prompt_tokens"),
                            line.get("completion_tokens"),
                            line.get("total_tokens"),
                            line.get("cache_read_tokens"),
                            line.get("cache_write_tokens"),
                            line.get("context_window"),
                            line.get("elapsed_ms"),
                            attachments,
                            line.get("reasoning"),
                            line.get("tool_calls"),
                            line.get("translation"),
                            line.get("thinking"),
                        ),
                    )
                    # The watermark names the prompt this user row
                    # answered — under the NEW row's own id.
                    if role == "user" and line.get("transcript_seq") is not None:
                        connection.execute(
                            "INSERT INTO session_prompt_watermarks"
                            " (session_id, message_id, transcript_seq)"
                            " VALUES (?, ?, ?)",
                            (session_id, cursor.lastrowid, line["transcript_seq"]),
                        )
                    if role in ("user", "assistant"):
                        visible += 1
                        preview = truncate_preview(content)
                elif kind == "flyco_file":
                    leaf, _sha, data = parse_file_record(line, limit)
                    if leaf in payloads:
                        raise ValueError("the dump carries a file twice")
                    payloads[leaf] = data
                # flyco_modes / flyco_tasks: Rust replays them through the
                # session's own APIs — never rows in history.db.
            if not header_seen:
                raise ValueError("the dump carries no header")
            cursor = connection.execute(
                "UPDATE sessions SET message_count = ?, preview = ? WHERE id = ?",
                (visible, preview, session_id),
            )
            if cursor.rowcount != 1:
                raise ValueError("the destination session does not exist")
            if rewind_alert is not None:
                connection.execute(
                    "INSERT INTO session_rewind_alerts(session_id, created_at)"
                    " VALUES (?, ?)",
                    (session_id, rewind_alert),
                )
            # The stored files: every record validated (digest, size,
            # leaf) and the dump must carry exactly the set the
            # committed user rows reference — a missing file fails
            # honestly, an unreferenced one is never installed.
            if set(payloads) != expected_leaves:
                raise ValueError(
                    "the dump's file records do not match its attachments"
                )
            if payloads:
                # The destination's own profile — never the dump's.
                profile_id = connection.execute(
                    "SELECT profile_id FROM sessions WHERE id = ?", (session_id,)
                ).fetchone()[0]
                may_fd = may_dir_fd(path)
                files_fd = open_files_dir(
                    may_fd, profile_id, session_id, create=True
                )
                for leaf in sorted(payloads):
                    write_stored_file(files_fd, leaf, payloads[leaf], installed)
            connection.execute("COMMIT")
        except Exception:
            connection.execute("ROLLBACK")
            # Only the files this attempt created — matched by their
            # recorded (dev, ino) — go; a preexisting or swapped leaf
            # is never touched.
            if installed and files_fd is not None:
                unlink_own_files(files_fd, installed)
            return 5
        finally:
            if files_fd is not None:
                os.close(files_fd)
            if may_fd is not None:
                os.close(may_fd)
    finally:
        connection.close()
    return 0


sys.exit(main())
