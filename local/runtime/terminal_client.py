"""One bounded provider call. The long-lived terminal stays inside the computer."""
import base64
import fcntl
import json
import os
import socket
import sys

os.umask(0o077)
program = sys.argv[1]
body = json.loads(base64.b64decode("".join(sys.argv[2:])))
source = body.pop("source", None)
workdir = os.getcwd()
directory = os.path.expanduser("~/.magicmtn/terminals")
os.makedirs(directory, mode=0o700, exist_ok=True)
os.chdir(directory)
path = program + ".sock"
if source:
    lock = open(program + ".lock", "a")
    try:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except BlockingIOError:
        lock.close()
    else:
        if os.path.exists(path):
            os.unlink(path)
        listener = socket.socket(socket.AF_UNIX)
        listener.bind(path)
        listener.listen()
        if os.fork() == 0:
            os.setsid()
            with open(os.devnull, "r+b") as sink:
                for fd in range(3):
                    os.dup2(sink.fileno(), fd)
            supervisor = {}
            exec(source, supervisor)
            supervisor["serve"](listener, program, workdir)
            os._exit(0)
        listener.close()
        lock.close()

with socket.socket(socket.AF_UNIX) as client:
    client.settimeout(3)
    try:
        client.connect(path)
        client.sendall(json.dumps(body).encode() + b"\n")
        print(client.makefile("rb").readline(16384).decode())
    except (FileNotFoundError, ConnectionRefusedError):
        print('{"error":"closed"}')
