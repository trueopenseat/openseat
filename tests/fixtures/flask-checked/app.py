"""The fixture of the operator content types `flask-checked` and
`flask-built`: a Flask application that records which checks the Hub made
of it, the header its path prefix arrived in, and what a build step left
in its environment."""

import json
import os
import sys
import threading
import time

from flask import Flask, jsonify, request

app = Flask(__name__)

MARKER = "openseat-fixture-flask-checked"

_lock = threading.Lock()
# The paths asked of this process, in order, without repeats in a row.
_order = []
_counts = {}
_broken = False


@app.before_request
def _record():
    with _lock:
        path = request.path
        _counts[path] = _counts.get(path, 0) + 1
        if not _order or _order[-1] != path:
            _order.append(path)


def _built():
    try:
        with open(os.path.join(sys.prefix, "built.txt"), encoding="utf-8") as file:
            return file.read()
    except OSError:
        return None


def _facts():
    try:
        with open(os.path.join(sys.prefix, "built-facts.json"), encoding="utf-8") as file:
            return json.load(file)
    except OSError:
        return None


@app.get("/")
def root():
    return f"<!doctype html><title>flask checked</title><p id=\"marker\">{MARKER}</p>"


@app.get("/warm")
def warm():
    return "warm"


@app.get("/healthz")
def healthz():
    if _broken:
        return "broken", 503
    return "ok"


@app.get("/slow")
def slow():
    # A request that takes a while: an instance that turns unhealthy while
    # it answers one must be allowed to finish it.
    time.sleep(float(request.args.get("seconds", "5")))
    return "slow answer, complete"


@app.post("/break")
def break_():
    global _broken
    _broken = True
    return "broken"


@app.get("/info")
def info():
    with _lock:
        order = list(_order)
        counts = dict(_counts)
    return jsonify(
        marker=MARKER,
        instance=os.environ.get("OPENSEAT_INSTANCE"),
        content_type=os.environ.get("OPENSEAT_CONTENT_TYPE"),
        order=order,
        counts=counts,
        script_name=request.headers.get("X-Script-Name"),
        script_names=request.headers.getlist("X-Script-Name"),
        forwarded_prefix=request.headers.get("X-Forwarded-Prefix"),
        path=request.path,
        built=_built(),
        facts=_facts(),
        uid=os.getuid(),
    )
