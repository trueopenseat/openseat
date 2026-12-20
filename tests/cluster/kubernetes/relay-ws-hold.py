#!/usr/bin/env python3
"""Holds one WebSocket through the Hub for DURATION seconds; one text message
every INTERVAL seconds, each answered by the echo. One line per message to
the log: wall time, number, round trip in ms, ok. Ends at the first failure
and says when and why.

The bearer token is not an argument (`ps` would show it): it is in the
environment variable OPENSEAT_RELAY_TOKEN, or in the first line of the file
that OPENSEAT_RELAY_TOKEN_FILE names."""
import base64, os, socket, struct, sys, time

USAGE = ("usage: relay-ws-hold.py HOST_HEADER PORT PATH DURATION INTERVAL LOG\n"
         "  HOST_HEADER  the Host header of the request (the space's address)\n"
         "  PORT         the Hub's port on 127.0.0.1\n"
         "  PATH         the path of the WebSocket, such as /ws\n"
         "  DURATION     seconds to hold the connection\n"
         "  INTERVAL     seconds between two messages\n"
         "  LOG          file the lines are appended to\n"
         "  the token: OPENSEAT_RELAY_TOKEN or OPENSEAT_RELAY_TOKEN_FILE\n")

def token_from_env():
    """The bearer token: the variable OPENSEAT_RELAY_TOKEN, or the first line
    of the file that OPENSEAT_RELAY_TOKEN_FILE names. Never an argument, so
    that `ps` cannot show it."""
    token = os.environ.get("OPENSEAT_RELAY_TOKEN", "").strip()
    path = os.environ.get("OPENSEAT_RELAY_TOKEN_FILE", "")
    if not token and path:
        try:
            with open(path) as f:
                token = f.readline().strip()
        except OSError as e:
            sys.stderr.write(f"cannot read OPENSEAT_RELAY_TOKEN_FILE: {e.strerror}\n")
            sys.exit(2)
    if not token:
        sys.stderr.write("set OPENSEAT_RELAY_TOKEN or OPENSEAT_RELAY_TOKEN_FILE\n" + USAGE)
        sys.exit(2)
    return token

if len(sys.argv) != 7:
    sys.stderr.write(USAGE)
    sys.exit(2)
host_header, port, path, duration, interval, log = sys.argv[1:7]
try:
    port, duration, interval = int(port), float(duration), float(interval)
except ValueError:
    sys.stderr.write(USAGE)
    sys.exit(2)
token = token_from_env()
out = open(log, "a", buffering=1)

def say(*a):
    out.write(time.strftime("%H:%M:%S") + " " + " ".join(str(x) for x in a) + "\n")

def recv_exact(s, n):
    b = b""
    while len(b) < n:
        c = s.recv(n - len(b))
        if not c:
            raise EOFError("connection closed by the peer")
        b += c
    return b

def read_frame(s):
    h = recv_exact(s, 2)
    op, ln = h[0] & 0x0F, h[1] & 0x7F
    if ln == 126: ln = struct.unpack(">H", recv_exact(s, 2))[0]
    elif ln == 127: ln = struct.unpack(">Q", recv_exact(s, 8))[0]
    return op, recv_exact(s, ln)

def send_frame(s, op, payload):
    mask = os.urandom(4)
    ln = len(payload)
    head = bytes([0x80 | op])
    if ln < 126: head += bytes([0x80 | ln])
    elif ln < 65536: head += bytes([0x80 | 126]) + struct.pack(">H", ln)
    else: head += bytes([0x80 | 127]) + struct.pack(">Q", ln)
    s.sendall(head + mask + bytes(b ^ mask[i % 4] for i, b in enumerate(payload)))

s = socket.create_connection(("127.0.0.1", port), timeout=30)
s.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
key = base64.b64encode(os.urandom(16)).decode()
s.sendall((f"GET {path} HTTP/1.1\r\nHost: {host_header}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n"
           f"Sec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\nAuthorization: Bearer {token}\r\n\r\n").encode())
resp = b""
while b"\r\n\r\n" not in resp:
    c = s.recv(4096)
    if not c: say("FAILED handshake: closed"); sys.exit(2)
    resp += c
if b" 101 " not in resp.split(b"\r\n")[0]:
    say("FAILED handshake:", resp.split(b"\r\n")[0].decode()); sys.exit(2)
say("OPEN")
t0 = time.time(); n = 0
try:
    while time.time() - t0 < duration:
        n += 1
        msg = f"h6-{n}-{time.time():.3f}".encode()
        sent = time.time()
        send_frame(s, 1, msg)
        s.settimeout(30)
        while True:
            op, payload = read_frame(s)
            if op == 9: send_frame(s, 10, payload); continue
            if op == 10: continue
            if op == 8:
                raise EOFError(f"close frame code {struct.unpack('>H', payload[:2])[0] if len(payload) >= 2 else None}")
            break
        ok = payload == msg
        say(n, f"{(time.time()-sent)*1000:.2f}", "ok" if ok else "MISMATCH")
        if not ok:
            say("FAILED echo mismatch"); sys.exit(1)
        end = sent + interval
        while time.time() < end:
            s.settimeout(max(0.05, end - time.time()))
            try:
                op, payload = read_frame(s)
            except socket.timeout:
                continue
            if op == 9: send_frame(s, 10, payload)
            elif op == 8: raise EOFError("close frame")
    send_frame(s, 8, struct.pack(">H", 1000))
    say(f"DONE held {time.time()-t0:.1f} s, {n} messages, none lost")
except Exception as e:
    say(f"FAILED after {time.time()-t0:.1f} s, message {n}: {type(e).__name__}: {e}")
    sys.exit(1)
