import os

from fastapi import FastAPI

app = FastAPI()


@app.get("/")
def root():
    return {
        "fixture": "fastapi",
        "version": os.environ.get("OPENSEAT_VERSION"),
        "greeting": os.environ.get("GREETING", "hello"),
    }
