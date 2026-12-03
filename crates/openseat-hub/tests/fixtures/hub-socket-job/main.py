# The `owner-token` fixture of the Hub socket tests: a run asks for its
# owner's token and prints what it got, never the token itself.
import http.client
import json
import os
import socket


class UnixHTTPConnection(http.client.HTTPConnection):
    def __init__(self, path, timeout=30):
        super().__init__("hub", timeout=timeout)
        self.unix_path = path

    def connect(self):
        sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        sock.settimeout(self.timeout)
        sock.connect(self.unix_path)
        self.sock = sock


connection = UnixHTTPConnection(os.environ["OPENSEAT_HUB_SOCKET"])
connection.request("POST", "/v1/integrations/gh/token", body=b"{}",
                   headers={"Content-Type": "application/json"})
answer = connection.getresponse()
body = json.loads(answer.read() or b"null")
if answer.status == 200:
    token = body["access_token"]
    print("OWNER-TOKEN ok", len(token), body["account"])
else:
    print("OWNER-TOKEN refused", answer.status, body["code"])

# With a file `hold` in the bundle the run stays until it is cancelled, so
# that the tests can have it run next to another.
if os.path.exists(os.path.join(os.path.dirname(os.path.abspath(__file__)), "hold")):
    import time

    print("HOLDING", os.environ["OPENSEAT_HUB_SOCKET"], flush=True)
    time.sleep(600)
