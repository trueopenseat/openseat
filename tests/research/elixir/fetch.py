"""Fetches and unpacks the packages of a mix.lock, inside the fetch unit.

    fetch.py PROJECT

A stand-in for the Hub's own program (EL-3), for the trial only: it reads
the entries line by line, as Mix writes them, and is no lockfile reader to
build on. No program but `git` runs. A Hex archive is compared with the
outer checksum of its entry before it is opened.
"""

import hashlib
import io
import os
import re
import subprocess
import sys
import tarfile
import urllib.request

HEX = re.compile(r'\s*"([^"]+)": \{:hex, :"?([^",]+)"?, "([^"]+)", "[0-9a-f]{64}", .*"hexpm", "([0-9a-f]{64})"\}')
GIT = re.compile(r'\s*"([^"]+)": \{:git, "(https://[^"]+)", "([0-9a-f]{40})", \[(.*)\]\}')


def hex_package(deps, app, package, version, outer):
    url = f"https://repo.hex.pm/tarballs/{package}-{version}.tar"
    data = urllib.request.urlopen(url, timeout=60).read()
    if hashlib.sha256(data).hexdigest() != outer:
        sys.exit(f"{package} {version}: the archive is not the one of the lockfile")
    target = os.path.join(deps, app)
    os.makedirs(target)
    with tarfile.open(fileobj=io.BytesIO(data)) as archive:
        contents = archive.extractfile("contents.tar.gz").read()
        metadata = archive.extractfile("metadata.config").read()
    with tarfile.open(fileobj=io.BytesIO(contents)) as inner:
        inner.extractall(target, filter="data")
    with open(os.path.join(target, "hex_metadata.config"), "wb") as out:
        out.write(metadata)


def git_package(deps, app, url, commit, options):
    target = os.path.join(deps, app)
    env = {
        **os.environ,
        "GIT_CONFIG_NOSYSTEM": "1",
        "GIT_CONFIG_GLOBAL": "/dev/null",
        "GIT_TERMINAL_PROMPT": "0",
    }

    def git(*words):
        subprocess.run(["git", "-c", "core.hooksPath=/dev/null", *words], cwd=target, env=env, check=True)

    os.makedirs(target)
    git("init", "--quiet", "--template=")
    git("remote", "add", "origin", url)
    sparse = re.search(r'sparse: "([^"]+)"', options)
    if sparse:
        git("config", "core.sparseCheckout", "true")
        os.makedirs(os.path.join(target, ".git", "info"), exist_ok=True)
        with open(os.path.join(target, ".git", "info", "sparse-checkout"), "w", encoding="utf-8") as out:
            out.write(sparse[1])
    git("fetch", "--quiet", "--depth", "1", "origin", commit)
    git("checkout", "--quiet", "--detach", commit)


def main():
    project = sys.argv[1]
    deps = os.path.join(project, "deps")
    os.makedirs(deps, exist_ok=True)
    counted = {"hex": 0, "git": 0}
    with open(os.path.join(project, "mix.lock"), encoding="utf-8") as lock:
        for line in lock:
            if found := HEX.match(line):
                hex_package(deps, *found.groups())
                counted["hex"] += 1
            elif found := GIT.match(line):
                git_package(deps, *found.groups())
                counted["git"] += 1
            elif line.strip() not in ("%{", "}", "%{}", ""):
                sys.exit(f"not understood: {line.strip()[:120]}")
    print(f"fetched: {counted['hex']} Hex archives checked, {counted['git']} Git dependencies")


main()
