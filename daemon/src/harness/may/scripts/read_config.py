"""Read May's existing config as its owner without following agent-owned links."""
import os
import stat
import sys

try:
    directory = os.open(os.path.join(os.environ["HOME"], ".may"),
                        os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    fd = os.open("config.toml", os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK,
                 dir_fd=directory)
except FileNotFoundError:
    sys.exit(0)

limit = int(sys.argv[1])
if not stat.S_ISREG(os.fstat(fd).st_mode):
    sys.exit(1)
with os.fdopen(fd, "rb") as source:
    data = source.read(limit + 1)
if len(data) > limit:
    sys.exit(1)
sys.stdout.buffer.write(data)
