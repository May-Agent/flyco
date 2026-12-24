# Writes stdin to argv[1], atomically and private: a unique temp file in
# the same directory (0600 from mkstemp), the whole body through the file
# object, fsync, rename. Runs `python3 -I` as the session's agent user,
# so a file inside the agent's own home is written by the uid that owns
# the directory — never by a root that followed a link the agent could
# have swapped.
import os
import sys
import tempfile


def main() -> int:
    if len(sys.argv) != 2:
        return 2
    path = sys.argv[1]
    directory = os.path.dirname(path) or "."
    os.makedirs(directory, exist_ok=True)
    fd, temp = tempfile.mkstemp(dir=directory)
    try:
        with os.fdopen(fd, "wb") as file:
            file.write(sys.stdin.buffer.read())
            file.flush()
            os.fsync(file.fileno())
        os.chmod(temp, 0o600)
        os.replace(temp, path)
    except BaseException:
        try:
            os.unlink(temp)
        except OSError:
            pass
        raise
    return 0


sys.exit(main())
