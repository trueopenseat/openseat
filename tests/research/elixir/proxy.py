"""The way out of the trial's fetch unit: an HTTP proxy on a Unix socket.

    proxy.py SOCKET REPORT HOST...

It answers CONNECT for the listed hosts on port 443 and refuses every other
request with 403. Each request is one line of REPORT. It stands in for the
Hub's build proxy. Where HTTPS_PROXY is set, it goes out through that proxy.
"""

import os
import socket
import sys
import threading
import urllib.parse


def head(conn):
    data = b""
    while b"\r\n\r\n" not in data and len(data) < 65536:
        more = conn.recv(4096)
        if not more:
            break
        data += more
    return data


def connect(host):
    upstream = os.environ.get("HTTPS_PROXY") or os.environ.get("https_proxy")
    if not upstream:
        return socket.create_connection((host, 443), 30)
    url = urllib.parse.urlsplit(upstream)
    out = socket.create_connection((url.hostname, url.port or 80), 30)
    out.sendall(f"CONNECT {host}:443 HTTP/1.1\r\nHost: {host}:443\r\n\r\n".encode())
    answer = head(out)
    if b" 200 " not in answer.split(b"\r\n")[0]:
        raise OSError(answer.split(b"\r\n")[0].decode(errors="replace"))
    return out


def pump(source, sink):
    try:
        while data := source.recv(65536):
            sink.sendall(data)
    except OSError:
        pass
    finally:
        try:
            sink.shutdown(socket.SHUT_WR)
        except OSError:
            pass


def serve(conn, allowed, report):
    with conn:
        words = head(conn).split(b"\r\n")[0].decode(errors="replace").split()
        method, target = (words + ["", ""])[:2]
        host, _, port = target.rpartition(":")
        ok = method == "CONNECT" and port == "443" and host in allowed
        report.write(f"{'allowed' if ok else 'refused'} {method} {target}\n")
        report.flush()
        if not ok:
            conn.sendall(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n")
            return
        try:
            out = connect(host)
        except OSError as error:
            report.write(f"failed {target}: {error}\n")
            report.flush()
            conn.sendall(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n")
            return
        with out:
            out.settimeout(None)
            conn.sendall(b"HTTP/1.1 200 OK\r\n\r\n")
            back = threading.Thread(target=pump, args=(out, conn))
            back.start()
            pump(conn, out)
            back.join()


def main():
    path, report, *allowed = sys.argv[1:]
    listener = socket.socket(socket.AF_UNIX)
    listener.bind(path)
    os.chmod(path, 0o666)
    listener.listen(64)
    with open(report, "a", encoding="utf-8") as log:
        while True:
            conn, _ = listener.accept()
            threading.Thread(target=serve, args=(conn, allowed, log), daemon=True).start()


main()
