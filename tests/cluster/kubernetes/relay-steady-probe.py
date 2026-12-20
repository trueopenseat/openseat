#!/usr/bin/env python3
"""Steady traffic: RATE requests a second for DURATION seconds from THREADS
threads, new connection each; writes `start_s status latency_ms` lines to OUT.
Status is the HTTP status or the error's name.

The bearer token is not an argument (`ps` would show it): it is in the
environment variable OPENSEAT_RELAY_TOKEN, or in the first line of the file
that OPENSEAT_RELAY_TOKEN_FILE names."""
import http.client, os, sys, threading, time

USAGE = ("usage: relay-steady-probe.py HOST_HEADER PORT PATH RATE DURATION THREADS OUT\n"
         "  HOST_HEADER  the Host header of the request (the space's address)\n"
         "  PORT         the Hub's port on 127.0.0.1\n"
         "  PATH         the path to GET, such as /\n"
         "  RATE         requests a second, in all\n"
         "  DURATION     seconds\n"
         "  THREADS      threads that share the rate\n"
         "  OUT          file the `start_s status latency_ms` lines are written to\n"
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

if len(sys.argv) != 8:
    sys.stderr.write(USAGE)
    sys.exit(2)
host_header, port, path, rate, duration, threads, out = sys.argv[1:8]
try:
    port, rate, duration, threads = int(port), float(rate), float(duration), int(threads)
except ValueError:
    sys.stderr.write(USAGE)
    sys.exit(2)
if rate <= 0 or threads <= 0:
    sys.stderr.write(USAGE)
    sys.exit(2)
token = token_from_env()
lines = []; lock = threading.Lock()
t0 = time.time()
def worker(k):
    period = threads / rate
    nxt = t0 + k * period / threads
    while nxt - t0 < duration:
        d = nxt - time.time()
        if d > 0: time.sleep(d)
        s = time.time()
        try:
            c = http.client.HTTPConnection("127.0.0.1", port, timeout=10)
            c.request("GET", path, headers={"Host": host_header, "Authorization": f"Bearer {token}"})
            r = c.getresponse(); r.read(); st = str(r.status); c.close()
        except Exception as e:
            st = type(e).__name__
        with lock: lines.append((s - t0, st, (time.time() - s) * 1000))
        nxt += period
ts = [threading.Thread(target=worker, args=(k,)) for k in range(threads)]
[t.start() for t in ts]; [t.join() for t in ts]
lines.sort()
with open(out, "w") as f:
    for a, b, c in lines: f.write(f"{a:.3f} {b} {c:.2f}\n")
bad = [l for l in lines if l[1] != "200"]
print(f"requests {len(lines)}, not 200: {len(bad)}")
if bad: print(f"first error at {bad[0][0]:.2f} s ({bad[0][1]}), last at {bad[-1][0]:.2f} s ({bad[-1][1]}); span {bad[-1][0]-bad[0][0]:.2f} s")
