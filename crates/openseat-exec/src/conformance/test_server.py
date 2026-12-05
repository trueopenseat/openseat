"""A tiny HTTP server on a Unix socket, for the backend conformance suite.

Standard library only. Usage: test_server.py <socket> [flags]

  --exit <code>     print a line and exit at once with this code
  --delay <seconds> wait before listening
  --ignore-term     ignore SIGTERM, so that only SIGKILL ends it
  --litter          leave a private directory with a file beside the socket

GET /relink?target=<path> replaces the socket's name with a symbolic link
to <path>, as hostile content may; the server goes on listening.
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


def flag(name, default=None):
    if name in sys.argv:
        at = sys.argv.index(name)
        return sys.argv[at + 1] if at + 1 < len(sys.argv) else default
    return default


class Handler(http.server.BaseHTTPRequestHandler):
    def address_string(self):
        return "unix"

    def log_message(self, fmt, *args):
        print("request: " + fmt % args, flush=True)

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
            elif url.path == "/stderr":
                print("a line on standard error", file=sys.stderr, flush=True)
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
        print("exiting at start as asked", flush=True)
        sys.exit(int(code))
    if "--ignore-term" in sys.argv:
        signal.signal(signal.SIGTERM, lambda *_: print("ignoring SIGTERM", flush=True))
    else:
        signal.signal(signal.SIGTERM, lambda *_: (print("stopping on SIGTERM", flush=True), os._exit(0)))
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
        print("listening", flush=True)
        server.serve_forever()


main()
