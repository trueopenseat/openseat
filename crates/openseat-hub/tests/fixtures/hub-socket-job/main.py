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

# With a file `hold` in the bundle, or in the space's data directory, the
# run stays until it is cancelled, so that the tests can have it run next
# to another. While it holds, a file `ask-<its unit>` in the data directory
# names another unit's Hub socket, on which it then asks for the owner's
# token, as a unit of the same space can.
data = os.environ.get("OPENSEAT_DATA_DIR", "")
here = os.path.dirname(os.path.abspath(__file__))
if os.path.exists(os.path.join(here, "hold")) or (
    data and os.path.exists(os.path.join(data, "hold"))
):
    import time

    own = os.environ["OPENSEAT_HUB_SOCKET"]
    print("HOLDING", own, data, flush=True)
    order = os.path.join(data, "ask-" + os.path.basename(os.path.dirname(own)))
    for _ in range(3000):
        if data and os.path.exists(order):
            with open(order) as f:
                other = f.read().strip()
            os.remove(order)
            connection = UnixHTTPConnection(other)
            connection.request("POST", "/v1/integrations/gh/token", body=b"{}",
                               headers={"Content-Type": "application/json"})
            answer = connection.getresponse()
            body = json.loads(answer.read() or b"null")
            if answer.status == 200:
                print("ASKED ok", flush=True)
            else:
                print("ASKED refused", answer.status, body["code"], flush=True)
        time.sleep(0.2)
