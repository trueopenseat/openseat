# The `viewer-token` and `self-status` fixture of the Hub socket tests.
# The web framework serves the pages; the Hub socket is spoken with the
# standard library only, as docs/hub-socket.md shows.
import http.client
import json
import os
import socket

from fastapi import FastAPI, Request


class UnixHTTPConnection(http.client.HTTPConnection):
    """HTTP/1.1 over the Unix socket of OPENSEAT_HUB_SOCKET."""

    def __init__(self, path, timeout=30):
        super().__init__("hub", timeout=timeout)
        self.unix_path = path

    def connect(self):
        sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        sock.settimeout(self.timeout)
        sock.connect(self.unix_path)
        self.sock = sock


def hub(method, path, body=None):
    connection = UnixHTTPConnection(os.environ["OPENSEAT_HUB_SOCKET"])
    data = None if body is None else json.dumps(body).encode()
    headers = {"Content-Type": "application/json"} if data is not None else {}
    connection.request(method, path, body=data, headers=headers)
    answer = connection.getresponse()
    text = answer.read()
    connection.close()
    return {"status": answer.status, "body": json.loads(text) if text else None}


app = FastAPI()


@app.get("/")
def root(request: Request):
    return {
        "socket": os.environ.get("OPENSEAT_HUB_SOCKET"),
        "identity": request.headers.get("x-openseat-identity"),
    }


@app.get("/token/{name}")
def token(name: str, request: Request, back: str = "", identity: int = 1):
    body = {}
    if identity:
        body["identity"] = request.headers.get("x-openseat-identity")
    if back:
        body["return"] = back
    return hub("POST", f"/v1/integrations/{name}/token", body)


@app.get("/own")
def own_space():
    return hub("GET", "/v1/space")


@app.get("/own/{what}")
def own_part(what: str):
    return hub("GET", f"/v1/space/{what}")


@app.post("/own/runs")
def own_run():
    return hub("POST", "/v1/space/runs")


@app.get("/probe")
def probe(path: str):
    # What this unit can do with a path of another unit: the host tests
    # show it can neither see nor reach another space's socket.
    seen = {}
    try:
        os.stat(path)
        seen["stat"] = "ok"
    except OSError as e:
        seen["stat"] = type(e).__name__
    try:
        sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        sock.settimeout(5)
        sock.connect(path)
        sock.sendall(b"GET /v1/space HTTP/1.1\r\nHost: hub\r\nConnection: close\r\n\r\n")
        seen["connect"] = "answered" if sock.recv(64) else "closed"
        sock.close()
    except OSError as e:
        seen["connect"] = type(e).__name__
    return seen
