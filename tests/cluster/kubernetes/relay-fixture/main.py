"""A small ASGI application for the relay's measurements: a short answer, a
large streamed answer, an upload that is read and counted, and a WebSocket
that echoes."""

import os

BODY = ("h6 " + os.environ.get("OPENSEAT_INSTANCE", "")).encode()
CHUNK = b"x" * (1 << 20)


async def app(scope, receive, send):
    if scope["type"] == "lifespan":
        while True:
            message = await receive()
            if message["type"] == "lifespan.startup":
                await send({"type": "lifespan.startup.complete"})
            elif message["type"] == "lifespan.shutdown":
                await send({"type": "lifespan.shutdown.complete"})
                return
    elif scope["type"] == "websocket":
        await receive()
        await send({"type": "websocket.accept"})
        while True:
            message = await receive()
            if message["type"] != "websocket.receive":
                return
            if message.get("text") is not None:
                await send({"type": "websocket.send", "text": message["text"]})
            else:
                await send({"type": "websocket.send", "bytes": message["bytes"]})
    else:
        path = scope["path"]
        if path == "/big":
            query = dict(p.split("=", 1) for p in scope["query_string"].decode().split("&") if "=" in p)
            mb = int(query.get("mb", "100"))
            await send({"type": "http.response.start", "status": 200,
                        "headers": [(b"content-type", b"application/octet-stream"),
                                    (b"content-length", str(mb << 20).encode())]})
            for i in range(mb):
                await send({"type": "http.response.body", "body": CHUNK, "more_body": i + 1 < mb})
        elif path == "/sink":
            total = 0
            while True:
                message = await receive()
                total += len(message.get("body", b""))
                if not message.get("more_body"):
                    break
            out = str(total).encode()
            await send({"type": "http.response.start", "status": 200,
                        "headers": [(b"content-length", str(len(out)).encode())]})
            await send({"type": "http.response.body", "body": out})
        else:
            await send({"type": "http.response.start", "status": 200,
                        "headers": [(b"content-type", b"text/plain"),
                                    (b"content-length", str(len(BODY)).encode())]})
            await send({"type": "http.response.body", "body": BODY})
