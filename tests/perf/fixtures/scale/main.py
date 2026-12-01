"""The scale fixture: the smallest ASGI application that answers.

It has no framework, so that many instances fit in memory and what is
measured is the Hub. HTTP gets a short text that names the instance; a
WebSocket is echoed, and the message `who` is answered with that text.
"""

import os

BODY = ("scale " + os.environ.get("OPENSEAT_INSTANCE", "")).encode()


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
            if message.get("text") == "who":
                # Lets a test count the instances its connections reached.
                await send({"type": "websocket.send", "text": BODY.decode()})
            elif message.get("text") is not None:
                await send({"type": "websocket.send", "text": message["text"]})
            else:
                await send({"type": "websocket.send", "bytes": message["bytes"]})
    else:
        await send({
            "type": "http.response.start",
            "status": 200,
            "headers": [(b"content-type", b"text/plain"),
                        (b"content-length", str(len(BODY)).encode())],
        })
        await send({"type": "http.response.body", "body": BODY})
