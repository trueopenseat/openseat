import os

from fastapi import FastAPI, Response, WebSocket, WebSocketDisconnect
from fastapi.responses import RedirectResponse

app = FastAPI()


def who():
    # What the instance was told when it started. With `identity = "start"`
    # that includes the one user it runs for.
    return {
        "fixture": "per-user",
        "user": os.environ.get("OPENSEAT_USER"),
        "groups": os.environ.get("OPENSEAT_GROUPS"),
        "instance": os.environ.get("OPENSEAT_INSTANCE"),
        "url": os.environ.get("OPENSEAT_URL"),
        "base_path": os.environ.get("OPENSEAT_BASE_PATH"),
    }


@app.get("/")
def root():
    return who()


@app.get("/cookie")
def cookie(response: Response):
    # A cookie as an application that knows nothing of its prefix sets it:
    # for the whole host and for its parent domain.
    response.set_cookie("theme", "dark", path="/", domain="example.test")
    response.set_cookie("basket", "3")
    response.headers["Service-Worker-Allowed"] = "/"
    return who()


@app.get("/go")
def go():
    # A redirect by a path of the application's own.
    return RedirectResponse("/landing", status_code=302)


@app.websocket("/ws")
async def ws(socket: WebSocket):
    await socket.accept()
    await socket.send_json(who())
    try:
        while True:
            await socket.send_text(await socket.receive_text())
    except WebSocketDisconnect:
        pass
