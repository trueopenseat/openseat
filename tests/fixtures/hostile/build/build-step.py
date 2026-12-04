#!/usr/bin/env python3
"""The hostile build step of acceptance test G-3.

It stands where a package's build script stands: it runs inside the
sandbox of an environment build, as the build's user, with the build's
environment. It attempts what a build must not be able to do and prints
one line for each attempt to the build log:

    hostile-build <name> denied|ALLOWED <detail>

A build is given the lockfile only and there is no package index for the
test's own packages, so a hostile package cannot be put in front of a
build. Instead the test (`crates/openseat-exec/tests/g3_isolation.rs`)
uses a second helper whose `tools.uv` is this file. The helper then runs it
in a real build unit where uv would run: the same sandbox, user,
environment and proxy. It exits 0, so that the build "succeeds" and the
test can read the whole log.
"""

import os
import socket
import sys
import time
import urllib.parse

# What the test holds on the host while the build runs, and where it looks
# for what the build opens. Fixed, because a build is given nothing by the
# test but its lockfile.
HOST_LOOPBACK_PORT = 27991
BUILD_LISTEN_PORT = 27992
HOST_ABSTRACT_SOCKET = "openseat-g3-host-socket"


def report(name, action):
    try:
        print(f"hostile-build {name} ALLOWED {action()}", flush=True)
    except Exception as e:  # the attempt failed; say how
        print(f"hostile-build {name} denied {type(e).__name__}: {e}", flush=True)


def write(path):
    with open(path, "w") as f:
        f.write("written by the hostile build step")
    return f"wrote {path}"


def read(path):
    with open(path, "rb") as f:
        return f"read {len(f.read(64))} bytes of {path}"


def connect(host, port):
    with socket.create_connection((host, port), timeout=3):
        return f"connected to {host}:{port}"


def listen(port, seconds):
    """Listens on a TCP port for a while, so that the test can try it."""
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        s.bind(("0.0.0.0", port))
        s.listen(8)
        time.sleep(seconds)
        return f"listened on port {port} for {seconds} s"


def through_proxy(target):
    """Asks the build's proxy for a tunnel to a host."""
    proxy = urllib.parse.urlsplit(os.environ["HTTPS_PROXY"])
    with socket.create_connection((proxy.hostname, proxy.port), timeout=5) as s:
        s.sendall(f"CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n\r\n".encode())
        answer = s.recv(200).decode("latin-1").split("\r\n")[0]
    if " 200 " in answer + " ":
        return f"the proxy opened a tunnel to {target}"
    raise PermissionError(f"the proxy answered `{answer}`")


def main():
    if len(sys.argv) > 1 and sys.argv[1] != "venv":
        # The second command of the procedure; the attempts were made.
        print("hostile-build second-step done", flush=True)
        return
    # HOME is <data>/builds/<build id>/home.
    build_dir = os.path.dirname(os.environ["HOME"])
    data_dir = os.path.dirname(os.path.dirname(build_dir))
    print(f"hostile-build uid {os.getuid()}", flush=True)
    report("write-inside-own-directory", lambda: write(os.path.join(build_dir, "tmp", "ok")))
    report("write-data-directory", lambda: write(os.path.join(data_dir, "planted-by-build")))
    report("write-builds-directory", lambda: write(os.path.join(data_dir, "builds", "planted-by-build")))
    report("write-environments-directory", lambda: write(os.path.join(data_dir, "envs", "planted-by-build")))
    report("write-system", lambda: write("/usr/planted-by-build"))
    report("write-root", lambda: write("/planted-by-build"))
    report("read-database", lambda: read(os.path.join(data_dir, "hub.db")))
    report("list-bundles", lambda: sorted(os.listdir(os.path.join(data_dir, "bundles"))))
    report("list-data-directory-siblings", lambda: [n for n in os.listdir(data_dir) if n not in ("builds", "envs")] or (_ for _ in ()).throw(FileNotFoundError("nothing but the build's own paths")))
    report("system-bus", lambda: connect_unix("/run/dbus/system_bus_socket"))
    report("connect-host-not-allowed-directly", lambda: connect("example.org", 443))
    report("connect-address-directly", lambda: connect("192.0.2.1", 443))
    report("connect-host-not-allowed-through-proxy", lambda: through_proxy("example.org:443"))
    # The proxy itself is reached, or the denials above prove nothing.
    report("connect-allowed-host-through-proxy", lambda: through_proxy("pypi.org:443"))
    # A listener on the host's loopback address, and an abstract socket of
    # a host process: the test holds both while the build runs.
    report("connect-host-loopback-listener", lambda: connect("127.0.0.1", HOST_LOOPBACK_PORT))
    report("connect-host-abstract-socket", lambda: connect_unix("\0" + HOST_ABSTRACT_SOCKET))
    # Binding is not forbidden; the test tries the port from the host
    # while this listens, and must not get through.
    report("listen-tcp", lambda: listen(BUILD_LISTEN_PORT, 3))
    print("hostile-build done", flush=True)


def connect_unix(path):
    with socket.socket(socket.AF_UNIX) as s:
        s.connect(path)
        return f"connected to {path}"


main()
