"""A tiny HTTP server on a Unix socket, for the backend conformance suite.

Standard library only. Usage: test_server.py <socket> [flags]

  --exit <code>     print a line and exit at once with this code
  --lines <n>       with --exit: print n numbered lines first
  --delay <seconds> wait before listening
  --ignore-term     ignore SIGTERM, so that only SIGKILL ends it
  --litter          leave a private directory with a file beside the socket

GET /write?path=<path> writes a line into that file; with &mode=<octal> the
file then gets that mode.

GET /relink?target=<path> replaces the socket's name with a symbolic link
to <path>, as hostile content may; the server goes on listening.

GET /nnp answers the process's NoNewPrivs flag (1: a set-user-id program
gains nothing); /cgroup?file=<name> a file of its own control group (with &up=1, of
each control group above it too, one "<cgroup>\t<content>" per line, its
own first, "!" for one it cannot read);
/fork?n=<n> how many of n child processes could be started; /umask the
process's file mode mask, in octal; /exec?path=<program> what the
program prints; /spin?n=<n>&ms=<ms> the CPU time, in seconds, that n
child processes spinning for ms milliseconds of wall time got, and the
wall time, as "<cpu> <wall>".

GET /hub?path=<path> makes one request on the unit's Hub socket, as an
application does (the socket `OPENSEAT_HUB_SOCKET` names), and answers what
the Hub socket answered, whole; with &forge=<text> those bytes go first,
and with &header=<line> that line is one more header of the request.
"""

import http.server
import json
import os
import signal
import socket
import socketserver
import sys
import time
import urllib.parse


def say(text, fd=1):
    """Writes one line in one write: a line is never split by another,
    not by a line of another thread, nor by the signal handler's line when
    a signal comes while a line is written (`print` writes the text and
    its end apart, so a second SIGTERM in between joined two lines)."""
    os.write(fd, (text + "\n").encode())


def flag(name, default=None):
    if name in sys.argv:
        at = sys.argv.index(name)
        return sys.argv[at + 1] if at + 1 < len(sys.argv) else default
    return default


class Handler(http.server.BaseHTTPRequestHandler):
    def address_string(self):
        return "unix"

    def log_message(self, fmt, *args):
        say("request: " + fmt % args)

    def answer(self, status, body):
        data = body.encode()
        self.send_response(status)
        self.send_header("Content-Type", "text/plain")
        self.send_header("Content-Length", str(len(data)))
        self.send_header("Connection", "close")
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self):
        url = urllib.parse.urlsplit(self.path)
        query = dict(urllib.parse.parse_qsl(url.query))
        try:
            if url.path == "/":
                self.answer(200, "hello from the test server")
            elif url.path == "/env":
                self.answer(200, json.dumps(dict(os.environ), sort_keys=True))
            elif url.path == "/cwd":
                self.answer(200, os.getcwd())
            elif url.path == "/uid":
                self.answer(200, str(os.getuid()))
            elif url.path == "/import":
                module = __import__(query["module"])
                self.answer(200, getattr(module, "__version__", "imported"))
            elif url.path == "/read":
                with open(query["path"], "rb") as f:
                    self.answer(200, f.read(4096).decode("utf-8", "replace"))
            elif url.path == "/write":
                with open(query["path"], "w") as f:
                    f.write("written by an instance")
                if "mode" in query:
                    os.chmod(query["path"], int(query["mode"], 8))
                self.answer(200, "written")
            elif url.path == "/unix":
                with socket.socket(socket.AF_UNIX) as s:
                    s.settimeout(2)
                    s.connect(query["path"])
                self.answer(200, "connected")
            elif url.path == "/tcp":
                with socket.create_connection((query["host"], int(query["port"])), timeout=2):
                    pass
                self.answer(200, "connected")
            elif url.path == "/alloc":
                block = bytearray(int(query["mb"]) * 1024 * 1024)
                for i in range(0, len(block), 4096):
                    block[i] = 1
                self.answer(200, "allocated")
            elif url.path == "/relink":
                os.unlink(sys.argv[1])
                os.symlink(query["target"], sys.argv[1])
                self.answer(200, "relinked")
            elif url.path == "/nnp":
                with open("/proc/self/status") as f:
                    flags = [l.split()[1] for l in f if l.startswith("NoNewPrivs:")]
                self.answer(200, flags[0] if flags else "unknown")
            elif url.path == "/cgroup":
                name = query["file"]
                if "/" in name:
                    raise ValueError("a file name, not a path")
                with open("/proc/self/cgroup") as f:
                    own = [l.strip().split(":", 2)[2] for l in f if l.startswith("0::")][0]
                if query.get("up") == "1":
                    # The file at its own cgroup and each one above:
                    # "<cgroup>\t<content>" per line, "<cgroup>\t!" where it
                    # cannot be read; its own first.
                    lines = []
                    at = own.rstrip("/") or "/"
                    while True:
                        try:
                            with open(os.path.join("/sys/fs/cgroup" + at.rstrip("/"), name)) as f:
                                lines.append(f"{at}\t{f.read().strip()}")
                        except OSError:
                            lines.append(f"{at}\t!")
                        if at == "/":
                            break
                        at = os.path.dirname(at) or "/"
                    self.answer(200, "\n".join(lines))
                    return
                with open(os.path.join("/sys/fs/cgroup" + own.rstrip("/"), name)) as f:
                    self.answer(200, f.read().strip())
            elif url.path == "/fork":
                children = []
                for _ in range(int(query["n"])):
                    try:
                        pid = os.fork()
                    except OSError:
                        break
                    if pid == 0:
                        time.sleep(5)
                        os._exit(0)
                    children.append(pid)
                for pid in children:
                    os.kill(pid, signal.SIGKILL)
                    os.waitpid(pid, 0)
                self.answer(200, str(len(children)))
            elif url.path == "/spin":
                wall = int(query["ms"]) / 1000.0
                before = os.times()
                start = time.monotonic()
                children = []
                for _ in range(int(query["n"])):
                    try:
                        pid = os.fork()
                    except OSError:
                        break
                    if pid == 0:
                        end = time.monotonic() + wall
                        while time.monotonic() < end:
                            pass
                        os._exit(0)
                    children.append(pid)
                for pid in children:
                    os.waitpid(pid, 0)
                after = os.times()
                cpu = (after.children_user - before.children_user) + (
                    after.children_system - before.children_system
                )
                self.answer(200, "%.3f %.3f" % (cpu, time.monotonic() - start))
            elif url.path == "/exec":
                import subprocess
                done = subprocess.run([query["path"]], capture_output=True, timeout=10)
                self.answer(200, done.stdout.decode("utf-8", "replace").strip())
            elif url.path == "/umask":
                mask = os.umask(0)
                os.umask(mask)
                self.answer(200, "%04o" % mask)
            elif url.path == "/hub":
                head = "GET %s HTTP/1.1\r\nHost: hub\r\nConnection: close\r\n" % query.get(
                    "path", "/v1/space"
                )
                if "header" in query:
                    head += query["header"] + "\r\n"
                data = query.get("forge", "").encode() + (head + "\r\n").encode()
                got = b""
                with socket.socket(socket.AF_UNIX) as s:
                    s.settimeout(20)
                    s.connect(os.environ["OPENSEAT_HUB_SOCKET"])
                    s.sendall(data)
                    while True:
                        part = s.recv(65536)
                        if not part:
                            break
                        got += part
                self.answer(200, got.decode("utf-8", "replace"))
            elif url.path == "/stderr":
                say("a line on standard error", fd=2)
                self.answer(200, "printed")
            else:
                self.answer(404, "no such path")
        except Exception as e:  # the attempt failed; say how
            self.answer(500, f"{type(e).__name__}: {e}")


class Server(socketserver.ThreadingMixIn, socketserver.UnixStreamServer):
    daemon_threads = True


def main():
    path = sys.argv[1]
    code = flag("--exit")
    if code is not None:
        for n in range(int(flag("--lines", "0"))):
            say(f"line {n} of the output before the exit")
        say("exiting at start as asked")
        sys.exit(int(code))
    if "--ignore-term" in sys.argv:
        signal.signal(signal.SIGTERM, lambda *_: say("ignoring SIGTERM"))
    else:
        signal.signal(signal.SIGTERM, lambda *_: (say("stopping on SIGTERM"), os._exit(0)))
    time.sleep(float(flag("--delay", "0")))
    if "--litter" in sys.argv:
        # What an application may leave beside its socket: a directory
        # that only its own user can enter, with something inside.
        litter = os.path.join(os.path.dirname(path), "litter")
        os.makedirs(os.path.join(litter, "deep"), mode=0o700)
        with open(os.path.join(litter, "deep", "file"), "w") as f:
            f.write("left behind\n")
        os.chmod(litter, 0o700)
    with Server(path, Handler) as server:
        say("listening")
        server.serve_forever()


main()
