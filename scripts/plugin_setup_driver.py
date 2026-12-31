#!/usr/bin/env python3
"""Drive install.sh --setup-plugin interactively through a pseudo-terminal.

Answers are read from stdin, one per line, and sent only after each prompt is
printed so secret prompts can be checked for echo suppression.
"""
import os
import pty
import select
import sys
import time

install, work, plugin = sys.argv[1:4]
answers = sys.stdin.read().splitlines()
env = os.environ.copy()
env["OMNISH_HOME"] = work

pid, fd = pty.fork()
if pid == 0:
    os.execvpe("bash", ["bash", install, f"--setup-plugin={plugin}"], env)

total = b""
buf = b""

def read_until_prompt(timeout=15.0):
    global total, buf
    buf = b""
    deadline = time.time() + timeout
    while not buf.endswith(b": "):
        remaining = deadline - time.time()
        if remaining <= 0:
            return False
        ready, _, _ = select.select([fd], [], [], remaining)
        if not ready:
            return False
        try:
            data = os.read(fd, 4096)
        except OSError:
            return False
        if not data:
            return False
        total += data
        buf += data
    return True

for answer in answers:
    if not read_until_prompt():
        break
    os.write(fd, answer.encode() + b"\n")

while True:
    ready, _, _ = select.select([fd], [], [], 15.0)
    if not ready:
        break
    try:
        data = os.read(fd, 4096)
    except OSError:
        break
    if not data:
        break
    total += data

try:
    os.waitpid(pid, 0)
except OSError:
    pass

sys.stdout.write(total.decode(errors="replace").replace("\r", ""))
