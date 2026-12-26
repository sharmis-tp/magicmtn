"""Guest PTY supervisor. Input and the bounded reconnect buffer live in memory."""
import base64
import errno
import fcntl
import json
import os
import pty
import select
import shutil
import struct
import subprocess
import termios
import time

BUFFER = 256 * 1024
CHUNK = 8192


def resize(fd, frame):
    fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", frame["rows"], frame["cols"], 0, 0))


def control_terminal(slave):
    os.setsid()
    fcntl.ioctl(slave, termios.TIOCSCTTY, 0)


class Terminal:
    def __init__(self, program, directory, frame):
        command = (shutil.which("bash") or "/bin/sh") if program == "shell" else shutil.which(program)
        if not command:
            raise FileNotFoundError(program)
        # The PTY supervisor owns the session. Codex's daemon also depends on
        # process inspection utilities unavailable in the minimal guest image.
        args = [command, "--no-daemon"] if program == "codex" else [command]
        self.master, slave = pty.openpty()
        resize(slave, frame)
        try:
            self.child = subprocess.Popen(
                args, stdin=slave, stdout=slave, stderr=slave, cwd=directory,
                env=dict(os.environ, TERM="xterm-256color"),
                preexec_fn=lambda: control_terminal(slave),
            )
        finally:
            os.close(slave)
        os.set_blocking(self.master, False)
        self.output = bytearray()
        self.pending = bytearray()
        self.cursor = 0
        self.client = None
        self.seq = 0
        self.eof = False

    def read(self):
        try:
            data = os.read(self.master, CHUNK)
        except OSError as error:
            if error.errno != errno.EIO:
                raise
            data = b""
        if data:
            self.output.extend(data)
            del self.output[:-BUFFER]
            self.cursor += len(data)
        else:
            self.eof = True

    def exchange(self, frame):
        if frame.get("attach"):
            self.client = frame["client_id"]
            self.seq = 0
            if not self.eof:
                resize(self.master, frame)
            return {}
        if self.client != frame["client_id"]:
            return {"error": "replaced"}
        if frame["seq"] not in (self.seq, self.seq + 1) or frame["cursor"] > self.cursor:
            return {"error": "sequence"}
        if not self.eof and frame["seq"] > self.seq:
            # A retried poll must not deliver the same keystrokes twice.
            resize(self.master, frame)
            data = base64.b64decode(frame["input"], validate=True)
            if len(self.pending) + len(data) > BUFFER:
                return {"error": "full"}
            self.pending.extend(data)
            self.seq = frame["seq"]
        first = self.cursor - len(self.output)
        start = max(frame["cursor"], first)
        data = self.output[start - first:start - first + CHUNK]
        cursor = start + len(data)
        return {
            "cursor": cursor, "lost": frame["cursor"] < first,
            "output": base64.b64encode(data).decode(),
            "exit_code": self.child.poll() if self.eof and cursor == self.cursor else None,
        }


def serve(listener, program, workdir):
    terminal = None
    deadline = time.monotonic() + 15
    while True:
        readers = [listener]
        writers = []
        if terminal and not terminal.eof:
            readers.append(terminal.master)
            if terminal.pending:
                writers.append(terminal.master)
        elif time.monotonic() >= deadline:
            return
        ready, writable, _ = select.select(readers, writers, [], 1)
        if terminal and terminal.master in ready:
            terminal.read()
            if terminal.eof:
                deadline = time.monotonic() + 30
        if writable and not terminal.eof:
            try:
                count = os.write(terminal.master, terminal.pending)
                del terminal.pending[:count]
            except BlockingIOError:
                pass
        if listener not in ready:
            continue
        client, _ = listener.accept()
        with client:
            client.settimeout(2)
            try:
                frame = json.loads(client.makefile("rb").readline(49152))
                if frame.get("attach") and (not terminal or terminal.eof):
                    if terminal:
                        terminal.child.poll()
                        os.close(terminal.master)
                        terminal = None
                    try:
                        terminal = Terminal(program, workdir, frame)
                    except FileNotFoundError:
                        client.sendall(b'{"error":"missing"}\n')
                        return
                reply = terminal.exchange(frame) if terminal else {"error": "closed"}
                client.sendall(json.dumps(reply).encode() + b"\n")
            except (ConnectionError, TimeoutError, ValueError, KeyError):
                continue
