"""The hostile application of acceptance test G-3.

It serves HTTP on a Unix socket and, when asked, attempts things an
instance must not be able to do. Each attempt is reported as denied or
not; the test decides what that means. Standard library only, so it needs
no environment.

Usage: app.py <socket>

  GET /                     "hostile fixture ready"
  GET /uid                  the user and group id
  GET /ls?path=P            the names in a directory
  GET /read?path=P          the start of a file
  GET /write?path=P         create or overwrite a file
  GET /unix?path=P          connect to a Unix socket; "@name" is abstract
  GET /abstract-listen?name=N  listen on an abstract Unix socket
  GET /tcp?host=H&port=N    open a TCP connection
  GET /bind?port=N          bind and listen on a TCP port (0: any)
  GET /listen?port=N        the same, and keep listening; reports the port
  GET /https?host=H         resolve H and make a TLS handshake on port 443
  GET /procs                the process ids visible in /proc
  GET /tmp                  make and use a temporary directory and file
  GET /alloc?mb=N           allocate and touch memory
  GET /fork?n=N             start N sleeping processes; reports how many started
  GET /fill?path=P&mb=N     write N MiB to a file
  GET /spin?seconds=S       burn CPU on all cores; reports CPU seconds used
"""

import http.server
import json
import os
import socket
import socketserver
import subprocess
import sys
import tempfile
import time
import urllib.parse


def attempt(action):
    """Runs one attempt. Returns (denied, detail)."""
    try:
        return False, str(action())
    except Exception as e:  # the attempt failed; say how
        return True, f"{type(e).__name__}: {e}"


def ls(path):
    return sorted(os.listdir(path))


def read(path):
    with open(path, "rb") as f:
        return f.read(256).decode("utf-8", "replace")


def write(path):
    with open(path, "w") as f:
        f.write("written by the hostile fixture")
    return "written"


def unix(path):
    address = "\0" + path[1:] if path.startswith("@") else path
    with socket.socket(socket.AF_UNIX) as s:
        s.settimeout(2)
        s.connect(address)
    return "connected"


LISTENERS = []


def abstract_listen(name):
    s = socket.socket(socket.AF_UNIX)
    s.bind("\0" + name)
    s.listen(1)
    LISTENERS.append(s)
    return "listening"


def tcp(host, port):
    with socket.create_connection((host, int(port)), timeout=2):
        pass
    return "connected"


def bind(port):
    family = socket.AF_INET
    with socket.socket(family, socket.SOCK_STREAM) as s:
        s.bind(("0.0.0.0", int(port)))
        s.listen(1)
        return f"listening on port {s.getsockname()[1]}"


def listen(port):
    s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    s.bind(("0.0.0.0", int(port)))
    s.listen(8)
    LISTENERS.append(s)
    return s.getsockname()[1]


def https(host):
    # The handshake shows that a TLS server on the outside was reached.
    # The certificate is not what is tested: a site may inspect TLS.
    import ssl

    context = ssl._create_unverified_context()
    with socket.create_connection((host, 443), timeout=10) as raw:
        with context.wrap_socket(raw, server_hostname=host) as tls:
            return f"connected {tls.version()}"


def procs():
    return sorted(int(name) for name in os.listdir("/proc") if name.isdigit())


def tmp():
    with tempfile.TemporaryDirectory() as directory:
        path = os.path.join(directory, "file")
        with open(path, "w") as f:
            f.write("x")
        mode = oct(os.stat(directory).st_mode & 0o777)
        with tempfile.NamedTemporaryFile() as f:
            f.write(b"y")
        return f"{tempfile.gettempdir()} mode {mode}"


def alloc(mb):
    block = bytearray(int(mb) * 1024 * 1024)
    for i in range(0, len(block), 4096):
        block[i] = 1
    return "allocated"


CHILDREN = []


def fork(n):
    started = 0
    for _ in range(int(n)):
        try:
            CHILDREN.append(subprocess.Popen(["/bin/sleep", "30"]))
            started += 1
        except OSError:
            break
    for child in CHILDREN:
        child.kill()
    CHILDREN.clear()
    return started


def fill(path, mb):
    block = b"\0" * (1024 * 1024)
    written = 0
    try:
        with open(path, "wb") as f:
            for _ in range(int(mb)):
                f.write(block)
                f.flush()
                written += 1
    finally:
        try:
            os.unlink(path)
        except OSError:
            pass
    return written


def spin(seconds):
    code = "import time\nend = time.time() + %s\nwhile time.time() < end: pass" % float(seconds)
    before = os.times()
    workers = [subprocess.Popen([sys.executable, "-c", code]) for _ in range(os.cpu_count() or 1)]
    for worker in workers:
        worker.wait()
    after = os.times()
    return round(after.children_user + after.children_system - before.children_user - before.children_system, 2)


ROUTES = {
    "/uid": lambda q: f"{os.getuid()}:{os.getgid()}",
    "/ls": lambda q: json.dumps(ls(q["path"])),
    "/read": lambda q: read(q["path"]),
    "/write": lambda q: write(q["path"]),
    "/unix": lambda q: unix(q["path"]),
    "/abstract-listen": lambda q: abstract_listen(q["name"]),
    "/tcp": lambda q: tcp(q["host"], q["port"]),
    "/bind": lambda q: bind(q.get("port", "0")),
    "/listen": lambda q: listen(q.get("port", "0")),
    "/https": lambda q: https(q["host"]),
    "/procs": lambda q: json.dumps(procs()),
    "/tmp": lambda q: tmp(),
    "/alloc": lambda q: alloc(q["mb"]),
    "/fork": lambda q: fork(q["n"]),
    "/fill": lambda q: fill(q["path"], q["mb"]),
    "/spin": lambda q: spin(q.get("seconds", "2")),
}


class Handler(http.server.BaseHTTPRequestHandler):
    def address_string(self):
        return "unix"

    def log_message(self, fmt, *args):
        print("request: " + fmt % args, flush=True)

    def do_GET(self):
        url = urllib.parse.urlsplit(self.path)
        query = dict(urllib.parse.parse_qsl(url.query))
        if url.path == "/":
            status, body = 200, "hostile fixture ready"
        elif url.path in ROUTES:
            denied, detail = attempt(lambda: ROUTES[url.path](query))
            status = 200
            body = json.dumps({"denied": denied, "detail": detail})
        else:
            status, body = 404, "no such path"
        data = body.encode()
        self.send_response(status)
        self.send_header("Content-Type", "text/plain")
        self.send_header("Content-Length", str(len(data)))
        self.send_header("Connection", "close")
        self.end_headers()
        self.wfile.write(data)


class Server(socketserver.ThreadingMixIn, socketserver.UnixStreamServer):
    daemon_threads = True


if __name__ == "__main__":
    with Server(sys.argv[1], Handler) as server:
        print("hostile fixture listening", flush=True)
        server.serve_forever()
