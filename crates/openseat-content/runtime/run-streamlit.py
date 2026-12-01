# run-streamlit.py <entrypoint> <socket>
import os, socket, sys
import streamlit.web.server.starlette.starlette_server as server

if not hasattr(server, "_bind_socket"):
    sys.exit("openseat: this Streamlit version is not supported; see the "
             "Hub's documentation for the supported range")

# Read now: Streamlit replaces sys.argv before it binds.
entrypoint, path = sys.argv[1], sys.argv[2]

def _bind(address, port, backlog):
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.bind(path); s.listen(backlog); s.setblocking(False)
    return s

server._bind_socket = _bind
from streamlit.web import bootstrap
bootstrap.run(entrypoint, False, [], {
    "server.headless": True, "browser.gatherUsageStats": False,
    "server.address": "127.0.0.1", "server.fileWatcherType": "none",
})
