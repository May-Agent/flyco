# Shared file-transfer pieces for read_checkpoint.py and
# restore_checkpoint.py — the stored files committed user-message
# attachments name, carried inside the dump itself as `flyco_file`
# records. Files live under
# `.may/[profiles/<profile_id>/]sessions/<session_id>/files/`; every
# path is opened by dir_fd anchored at the `.may` directory so a
# symlink anywhere in the chain is refused, never followed.
import base64
import binascii
import hashlib
import json
import os
import re
import stat


# The served url's shape — the stored name follows it, and may differ
# from the record's display name.
def _files_prefix(session_id):
    return "/api/sessions/" + session_id + "/files/"


# May's attachment kinds — protocol/session_runtime.rs's AttachmentKind.
ATTACHMENT_KINDS = ("image", "file", "text", "document", "pdf", "audio", "video")

# Encoded traversal, separators and the double-encoded percent — a raw
# percent is a legitimate name (`100%.txt`), an encoded one is not.
_ENCODED_ESCAPE = re.compile(r"%(?:2f|5c|2e|00|25)", re.IGNORECASE)


# A single safe path component — a stored leaf is a name, never a path:
# no separators, no query or fragment, no dot segments, no encoded
# traversal/separators (the leaf is used raw, never URL-decoded), no
# controls.
def _unsafe_component(name):
    return (
        not isinstance(name, str)
        or name in ("", ".", "..")
        or "/" in name
        or "\\" in name
        or "?" in name
        or "#" in name
        or _ENCODED_ESCAPE.search(name) is not None
        or any(ord(char) < 0x20 or char == "\x7f" for char in name)
    )


def attachment_leaves(raw, session_id):
    """The stored-file leaves one message row's `attachments` names —
    inline text mentions carry no url and never touch the filesystem. A
    malformed record, an unknown kind, or a url that is not exactly
    this session's own served path is an error, never a guess."""
    if raw is None:
        return []
    try:
        items = json.loads(raw)
    except (TypeError, ValueError):
        raise ValueError("a message record's attachments did not parse")
    if not isinstance(items, list):
        raise ValueError("a message record's attachments is not a list")
    prefix = _files_prefix(session_id)
    leaves = []
    for item in items:
        if not isinstance(item, dict):
            raise ValueError("an attachment record is not an object")
        kind = item.get("type")
        if kind not in ATTACHMENT_KINDS:
            raise ValueError("an attachment record's type is unknown")
        if not all(
            isinstance(item.get(key), str) and item[key] for key in ("id", "name")
        ):
            raise ValueError("an attachment record has no id or name")
        if item.get("textContent") is not None and not isinstance(
            item["textContent"], str
        ):
            raise ValueError("an attachment's textContent is not a string")
        url = item.get("url")
        if not isinstance(url, str):
            raise ValueError("an attachment's url is not a string")
        if url == "":
            # An inline mention is `text` with string textContent —
            # any other shape is not a mention.
            if kind == "text" and isinstance(item.get("textContent"), str):
                continue
            raise ValueError("an attachment's url is missing")
        if not url.startswith(prefix):
            raise ValueError("an attachment's url is not the session's own")
        leaf = url[len(prefix):]
        if _unsafe_component(leaf):
            raise ValueError("an attachment's leaf is unsafe")
        leaves.append(leaf)
    return leaves


def _open_dir(dir_fd, name):
    """One path component — a directory, never a symlink."""
    return os.open(
        name, os.O_RDONLY | os.O_NOFOLLOW | os.O_DIRECTORY, dir_fd=dir_fd
    )


def _make_or_open_dir(dir_fd, name):
    """A directory that may not exist yet — made 0700, opened refusing
    symlinks either way."""
    try:
        return _open_dir(dir_fd, name)
    except FileNotFoundError:
        os.mkdir(name, 0o700, dir_fd=dir_fd)
        return _open_dir(dir_fd, name)


def files_components(profile_id, session_id):
    """The components under `.may` to a session's `files` directory —
    `profiles/<id>` only when the session sits under one. Every id is a
    component, never a path fragment."""
    components = []
    if profile_id is not None:
        if _unsafe_component(profile_id):
            raise ValueError("the session's profile id is unsafe")
        components += ["profiles", profile_id]
    if _unsafe_component(session_id):
        raise ValueError("the session id is unsafe")
    components += ["sessions", session_id, "files"]
    return components


def may_dir_fd(path):
    """`.may` anchored by dir_fd — the db's own parent directory, opened
    refusing a symlink."""
    parent = os.path.dirname(path)
    return os.open(parent, os.O_RDONLY | os.O_NOFOLLOW | os.O_DIRECTORY)


def open_files_dir(may_fd, profile_id, session_id, create=False):
    """The session's `files` directory as an fd — `create` mkdirs the
    missing components 0700 on the restore side. `FileNotFoundError`
    on the read side means nothing was ever stored."""
    fd = may_fd
    try:
        for component in files_components(profile_id, session_id):
            next_fd = (
                _make_or_open_dir(fd, component)
                if create
                else _open_dir(fd, component)
            )
            if fd != may_fd:
                os.close(fd)
            fd = next_fd
    except Exception:
        if fd != may_fd:
            os.close(fd)
        raise
    return fd


def read_stored_file(files_fd, leaf, limit):
    """One stored file's bytes — a regular, singly-linked, non-symlink
    file under the session's `files` directory, at most `limit` bytes.
    The buffered read covers short reads; a file whose size or mtime
    moved under us is refused."""
    fd = os.open(leaf, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=files_fd)
    try:
        before = os.fstat(fd)
        if not stat.S_ISREG(before.st_mode):
            raise ValueError("a stored attachment is not a regular file")
        if before.st_nlink != 1:
            raise ValueError("a stored attachment is multiply linked")
        if before.st_size > limit:
            raise ValueError("a stored attachment exceeds the upload limit")
        with os.fdopen(fd, "rb") as stream:
            fd = -1
            data = stream.read(limit + 1)
        if len(data) != before.st_size or len(data) > limit:
            raise ValueError("a stored attachment moved under the read")
        check = os.stat(leaf, dir_fd=files_fd, follow_symlinks=False)
        if (
            check.st_ino != before.st_ino
            or check.st_dev != before.st_dev
            or check.st_size != before.st_size
            or check.st_mtime_ns != before.st_mtime_ns
        ):
            raise ValueError("a stored attachment moved under the read")
        return data
    finally:
        if fd >= 0:
            os.close(fd)


def write_stored_file(files_fd, leaf, data, installed):
    """One stored file's install — `O_EXCL` so a leaf already present
    refuses, `O_NOFOLLOW` so a planted link never opens. The file is
    registered on `installed` as `(leaf, dev, ino)` the moment it is
    created, so a later rollback unlinks exactly it."""
    fd = os.open(
        leaf,
        os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW,
        0o600,
        dir_fd=files_fd,
    )
    try:
        info = os.fstat(fd)
        installed.append((leaf, info.st_dev, info.st_ino))
        with os.fdopen(fd, "wb") as stream:
            fd = -1
            if stream.write(data) != len(data):
                raise OSError("a stored attachment wrote short")
            stream.flush()
            os.fsync(stream.fileno())
    finally:
        if fd >= 0:
            os.close(fd)


def unlink_own_files(files_fd, installed):
    """Rollback cleanup — unlink only entries whose (dev, ino) still
    match what this attempt created; a replaced or preexisting leaf is
    never touched."""
    for leaf, dev, ino in installed:
        try:
            info = os.stat(leaf, dir_fd=files_fd, follow_symlinks=False)
        except FileNotFoundError:
            continue
        if info.st_dev == dev and info.st_ino == ino:
            os.unlink(leaf, dir_fd=files_fd)


def file_record(leaf, data):
    """A `flyco_file` dump line — the stored name, the digest the wire
    dedup's references resolve on, and the bytes."""
    return {
        "type": "flyco_file",
        "leaf": leaf,
        "sha256": hashlib.sha256(data).hexdigest(),
        "data": base64.b64encode(data).decode("ascii"),
    }


def parse_file_record(line, limit):
    """A `flyco_file` dump record into `(leaf, sha256, bytes)` — strict
    base64, the declared digest matching the decoded bytes, at most
    `limit` decoded bytes. An empty `data` is a real zero-byte file;
    a missing `data` is a wire reference and fails. Malformed is an
    error."""
    leaf = line.get("leaf")
    sha256 = line.get("sha256")
    data = line.get("data")
    if _unsafe_component(leaf):
        raise ValueError("a file record's leaf is unsafe")
    if not isinstance(sha256, str) or not sha256:
        raise ValueError("a file record's sha256 is missing")
    if not isinstance(data, str):
        raise ValueError("a file record's data is missing")
    if len(data) > 4 * ((limit + 2) // 3):
        raise ValueError("a file record exceeds the upload limit")
    try:
        decoded = base64.b64decode(data, validate=True)
    except (binascii.Error, ValueError):
        raise ValueError("a file record's data is not base64")
    if len(decoded) > limit:
        raise ValueError("a file record exceeds the upload limit")
    if hashlib.sha256(decoded).hexdigest() != sha256:
        raise ValueError("a file record's digest does not match")
    return leaf, sha256, decoded
