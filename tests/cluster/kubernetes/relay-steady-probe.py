#!/usr/bin/env python3
"""Steady traffic: RATE requests a second for DURATION seconds from THREADS
threads, new connection each; writes `start_s status latency_ms` lines to OUT.
Status is the HTTP status or the error's name."""
import http.client, sys, threading, time

host_header, port, path, token, rate, duration, threads, out = sys.argv[1:9]
port, rate, duration, threads = int(port), float(rate), float(duration), int(threads)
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
