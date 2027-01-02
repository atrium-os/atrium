"""dsync.py OUT CMD...: CMD with stdout and stderr appended to OUT, each write on disk before it returns (O_DSYNC)."""
import os, sys
fd = os.open(sys.argv[1], os.O_WRONLY | os.O_CREAT | os.O_APPEND | os.O_DSYNC, 0o644)
os.dup2(fd, 1); os.dup2(fd, 2); os.execvp(sys.argv[2], sys.argv[2:])
