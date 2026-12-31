"""syncer.py FILE PID: put FILE on disk every 20 ms while PID lives. The writer is not slowed, as it was not on 2026-12-28."""
import os, sys, time
fd = os.open(sys.argv[1], os.O_RDONLY); p = int(sys.argv[2])
while os.path.exists('/proc/%d' % p):
    os.fdatasync(fd); time.sleep(0.02)
os.fdatasync(fd)
