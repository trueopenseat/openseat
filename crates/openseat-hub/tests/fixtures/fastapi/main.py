import os

from fastapi import FastAPI, Request

app = FastAPI()


@app.get("/")
def root():
    return {
        "fixture": "fastapi",
        "version": os.environ.get("OPENSEAT_VERSION"),
        "instance": os.environ.get("OPENSEAT_INSTANCE"),
        "greeting": os.environ.get("GREETING", "hello"),
        "secret": os.environ.get("API_KEY", ""),
    }


@app.get("/headers")
def headers(request: Request):
    # What the proxy let through, for the tests of what it must remove.
    return {"headers": [[name, value] for name, value in request.headers.items()]}
