"""The build step of the content type `flask-built`. It reads a file of
the bundle and writes into the environment, which is what a build step is
for. `seed.txt` holding `fail` makes it fail."""

import json
import os
import socket
import sys

bundle = os.path.dirname(os.path.abspath(__file__))
with open(os.path.join(bundle, "seed.txt"), encoding="utf-8") as file:
    seed = file.read().strip()
print(f"build step: seed {seed}, greeting {os.environ.get('BUILD_GREETING')}")
if seed == "fail":
    print("build step: the seed says fail", file=sys.stderr)
    sys.exit(3)
with open(sys.argv[1], "w", encoding="utf-8") as out:
    out.write(f"{os.environ.get('BUILD_GREETING')}:{seed}")


def _can(action):
    try:
        action()
        return True
    except OSError:
        return False


def _connects():
    with socket.create_connection(("192.0.2.1", 443), timeout=1):
        pass


# What the step could see and do where it ran, for the tests that run it
# in a sandbox.
facts = {
    "uid": os.getuid(),
    "bundle_writable": _can(lambda: open(os.path.join(bundle, "written-by-step"), "w").close()),
    "bundles_of_the_space": sorted(os.listdir(os.path.dirname(bundle)))
    if _can(lambda: os.listdir(os.path.dirname(bundle)))
    else None,
    "top": sorted(os.listdir("/")),
    # What the root's directories outside the system's hold, where they are
    # there: no more than what leads to the paths of a build.
    "below": {
        name: sorted(os.listdir(os.path.join("/", name)))
        for name in ("home", "srv", "mnt", "media")
        if _can(lambda name=name: os.listdir(os.path.join("/", name)))
    },
    "home": os.environ.get("HOME"),
    "proxy": os.environ.get("HTTPS_PROXY"),
    "connects_directly": _can(_connects),
    "cwd": os.getcwd(),
}
with open(os.path.join(os.path.dirname(sys.argv[1]), "built-facts.json"), "w", encoding="utf-8") as out:
    json.dump(facts, out)
