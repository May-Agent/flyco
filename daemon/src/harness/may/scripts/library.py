
# Appended to checkpoint_files.py, running under the session's agent uid.
import sys


def valid_name(name):
    # Names never enter a URL. Permit literal '#', '?' and '%' in filenames.
    return (
        name not in ("", ".", "..")
        and "/" not in name and "\\" not in name
        and name.isprintable() and len(os.fsencode(name)) <= 255
    )


def regular(info):
    return stat.S_ISREG(info.st_mode) and info.st_nlink == 1


def revision(scope, name, info):
    identity = [scope, name, info.st_dev, info.st_ino, info.st_size,
                info.st_mtime_ns, info.st_ctime_ns]
    return hashlib.sha256(json.dumps(identity).encode()).hexdigest()


def listing(fd, scope, page):
    # Bound local sorting separately from the relay page size.
    entries = []
    with os.scandir(fd) as children:
        for index, entry in enumerate(children):
            if index >= 65536:
                return {"kind": "too_large"}
            if not valid_name(entry.name):
                continue
            try:
                info = entry.stat(follow_symlinks=False)
            except FileNotFoundError:
                continue
            if stat.S_ISDIR(info.st_mode) or regular(info):
                entries.append((regular(info), entry.name, info))
    entries.sort()
    start = page * 100
    rows = []
    for is_file, name, info in entries[start:start + 100]:
        if is_file:
            rows.append({"kind": "file", "name": name, "size": info.st_size,
                         "revision": revision(scope, name, info)})
        else:
            rows.append({"kind": "directory", "name": name})
    return {"kind": "directory", "entries": rows, "more": start + len(rows) < len(entries)}


def chunk(fd, scope, target, limit):
    name, offset = target["name"], target["offset"]
    if not valid_name(name):
        return {"kind": "unavailable"}

    def matches(info):
        return (regular(info) and info.st_size == target["size"]
                and revision(scope, name, info) == target["revision"])

    if not matches(os.stat(name, dir_fd=fd, follow_symlinks=False)):
        return {"kind": "changed"}
    size = target["size"]
    if offset and offset >= size:
        return {"kind": "unavailable"}
    leaf = os.open(name, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=fd)
    with os.fdopen(leaf, "rb") as stream:
        if not matches(os.fstat(leaf)):
            return {"kind": "changed"}
        stream.seek(offset)
        length = min(limit, size - offset)
        data = stream.read(length)
        if (len(data) != length or not matches(os.fstat(leaf))
                or not matches(os.stat(name, dir_fd=fd, follow_symlinks=False))):
            return {"kind": "changed"}
    return {"kind": "chunk", "bytes": base64.b64encode(data).decode("ascii")}


def library(request):
    directory, target = request["directory"], request["target"]
    path = directory["path"]
    parts = path.split("/") if path else []
    if len(os.fsencode(path)) > 4096 or not all(map(valid_name, parts)):
        return {"kind": "unavailable"}
    components = files_components(request["profile"], request["session"])
    components[-1] = directory["root"]
    scope = [request["instance"], components, parts]
    fd = os.open(os.path.join(os.environ["HOME"], ".may"),
                 os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    try:
        for name in components + parts:
            child = _open_dir(fd, name)
            os.close(fd)
            fd = child
        if target is None:
            return listing(fd, scope, directory["page"])
        return chunk(fd, scope, target, request["limit"])
    except FileNotFoundError:
        if not parts and target is None:
            return {"kind": "directory", "entries": [], "more": False}
        return {"kind": "unavailable"}
    finally:
        os.close(fd)


try:
    result = library(json.load(sys.stdin))
except (ValueError, OSError):
    result = {"kind": "unavailable"}
json.dump(result, sys.stdout)
