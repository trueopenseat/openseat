"""The fixture of the operator content type `flask`: a Flask application
served by gunicorn on the instance's Unix socket."""

import os

from flask import Flask, jsonify
from flask_sock import Sock

app = Flask(__name__)
sock = Sock(app)

MARKER = "openseat-fixture-flask"


@app.get("/")
def root():
    return (
        "<!doctype html><title>flask fixture</title>"
        f"<p id=\"marker\">{MARKER}</p>"
        f"<p id=\"greeting\">{os.environ.get('GREETING', 'hello')}</p>"
    )


@app.get("/info")
def info():
    return jsonify(
        fixture="flask",
        marker=MARKER,
        version=os.environ.get("OPENSEAT_VERSION"),
        instance=os.environ.get("OPENSEAT_INSTANCE"),
        content_type=os.environ.get("OPENSEAT_CONTENT_TYPE"),
    )


@sock.route("/echo")
def echo(ws):
    # Answers each message, until the client closes.
    while True:
        text = ws.receive()
        ws.send(f"echo:{text}")
