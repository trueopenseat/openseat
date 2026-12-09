"""Stand-ins for the spikes of dashboard step 0 (order 028): a Hub with the
answers the design asks of it (CORS for one origin, a streamed answer, a
refusal of foreign changes, no framing), and the dashboard's origin with the
page's policy. Scratch code, not product code: the real Hub has no CORS yet.

    python3 servers.py HUB_PORT DASH_PORT OTHER_PORT SITE OTHER_SITE

The Hub is hub.SITE and the dashboard dash.SITE: siblings of one site. A
page on OTHER_SITE is another site. The browser maps the names to this
machine (host-resolver-rules); no DNS is used.
"""
import json, sys, threading, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

HUB_PORT, DASH_PORT, OTHER_PORT = map(int, sys.argv[1:4])
SITE, OTHER_SITE = sys.argv[4:6]
HUB = f"http://hub.{SITE}:{HUB_PORT}"
DASH = f"http://dash.{SITE}:{DASH_PORT}"
HERE = __file__.rsplit("/", 1)[0]
SEEN, REPORTS = [], []

POLICY = "; ".join([
    "default-src 'none'", "script-src 'self'", "style-src 'self'",
    "img-src 'self'", "font-src 'self'", f"connect-src {HUB}",
    "base-uri 'none'", "form-action 'none'", "frame-ancestors 'none'",
    "frame-src 'none'", "worker-src 'none'", "object-src 'none'",
    "require-trusted-types-for 'script'", "trusted-types openseat-dash",
    "report-uri /csp-report",
])
PAGE_HEADERS = {
    "Content-Security-Policy": POLICY,
    "Referrer-Policy": "no-referrer",
    "X-Content-Type-Options": "nosniff",
    "Cross-Origin-Opener-Policy": "same-origin",
    "Permissions-Policy": "camera=(), microphone=(), geolocation=()",
    "Cache-Control": "no-store",
}


class Base(BaseHTTPRequestHandler):
    def log_message(self, *a):
        pass

    def send(self, code, body=b"", ctype="text/plain", headers=None):
        self.send_response(code)
        self.send_header("Content-Type", ctype)
        self.send_header("Content-Length", str(len(body)))
        for k, v in (headers or {}).items():
            self.send_header(k, v)
        self.end_headers()
        self.wfile.write(body)

    def file(self, name, ctype, headers=None):
        with open(f"{HERE}/{name}", "rb") as f:
            self.send(200, f.read(), ctype, headers)


class Hub(Base):
    def cors(self):
        o = self.headers.get("Origin")
        if o == DASH:  # the one origin; no credentials are allowed
            return {"Access-Control-Allow-Origin": o, "Vary": "Origin"}
        return {"Vary": "Origin"}

    def note(self):
        SEEN.append({"method": self.command, "path": self.path,
                     "origin": self.headers.get("Origin"),
                     "cookie": self.headers.get("Cookie"),
                     "authorization": self.headers.get("Authorization")})

    def do_OPTIONS(self):
        self.note()
        h = self.cors()
        if "Access-Control-Allow-Origin" in h:
            h.update({"Access-Control-Allow-Methods": "GET, POST",
                      "Access-Control-Allow-Headers": "authorization, content-type",
                      "Access-Control-Max-Age": "0"})
        self.send(204, b"", headers=h)

    def do_GET(self):
        self.note()
        p = self.path.split("?")[0]
        if p == "/__reset":
            SEEN.clear(); REPORTS.clear()
            return self.send(200)
        if p == "/__seen":
            return self.send(200, json.dumps(SEEN).encode(), "application/json")
        if p == "/__reports":
            return self.send(200, json.dumps(REPORTS).encode(), "application/json")
        if p == "/api/v1/ping":
            return self.send(200, b'{"ok":true}', "application/json", self.cors())
        if p == "/api/v1/stream":
            if self.headers.get("Authorization") != "Bearer t":
                return self.send(401, b"{}", "application/json", self.cors())
            self.send_response(200)
            self.send_header("Content-Type", "application/x-ndjson")
            self.send_header("Transfer-Encoding", "chunked")
            for k, v in self.cors().items():
                self.send_header(k, v)
            self.end_headers()
            for i in range(5):
                line = json.dumps({"n": i, "t": time.time()}).encode() + b"\n"
                self.wfile.write(b"%x\r\n%s\r\n" % (len(line), line))
                self.wfile.flush()
                time.sleep(0.3)
            self.wfile.write(b"0\r\n\r\n")
            return
        if p == "/auth/set":
            return self.send(200, b"set", headers={
                "Set-Cookie": "session=abc; Path=/; HttpOnly; SameSite=Lax"})
        if p == "/auth/form":
            return self.send(200, b"<form><input type=hidden name=csrf value=secret></form>",
                             "text/html", {"X-Frame-Options": "DENY",
                             "Content-Security-Policy": "frame-ancestors 'none'"})
        self.send(404)

    def do_POST(self):
        self.note()
        n = int(self.headers.get("Content-Length") or 0)
        self.rfile.read(n)
        if self.path.startswith("/auth/"):
            # Stage 1's rule: a change on the Hub's own pages needs the
            # request's Origin to be the Hub's own.
            ok = self.headers.get("Origin") == HUB
            SEEN[-1]["answered"] = 200 if ok else 403
            return self.send(200 if ok else 403, b"done" if ok else b"refused")
        self.send(200, b"{}", "application/json", self.cors())


class Dash(Base):
    def do_GET(self):
        p = self.path.split("?")[0]
        if p in ("/", "/index.html"):
            return self.file("page.html", "text/html", PAGE_HEADERS)
        if p == "/app.js":
            return self.file("app.js", "text/javascript", {"Cache-Control": "no-store"})
        if p == "/other.js":  # for the foreign-script test only
            return self.file("other.js", "text/javascript")
        self.send(404)

    def do_POST(self):
        n = int(self.headers.get("Content-Length") or 0)
        body = self.rfile.read(n)
        if self.path == "/csp-report":
            REPORTS.append(body.decode("utf-8", "replace")[:300])
            return self.send(204)
        self.send(404)


class Other(Base):
    """A page of a foreign site that calls the Hub and frames."""
    def do_GET(self):
        if self.path.split("?")[0] == "/":
            return self.file("foreign.html", "text/html")
        self.send(404)


for port, h in ((HUB_PORT, Hub), (DASH_PORT, Dash), (OTHER_PORT, Other)):
    srv = ThreadingHTTPServer(("localhost", port), h)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
print("ready", flush=True)
threading.Event().wait()
