# shiny-python.star
content_type(
    name = "shiny-python", api_version = 1, definition_version = "1.0.0",
    kind = "service", slot_unit = "session",
    settings = {
        "entrypoint": setting(type = "string", default = "app:app"),
        "python": setting(type = "version", default = None),
    },
)

def _lock(bundle):
    for name in ["uv.lock", "pylock.toml"]:
        if bundle.has(name):
            return name
    return None

def detect(bundle):
    lock = _lock(bundle)
    names = bundle.locked_packages(lock) if lock else None
    if names and "shiny" in names and bundle.has("app.py"):
        return match(reason = "app.py and the lockfile lists the shiny package",
                     priority = 1)
    return None

def plan(ctx):
    lock = _lock(ctx.bundle)
    if not lock:
        fail("plan.lockfile_missing", "shiny-python needs uv.lock or pylock.toml")
    names = ctx.bundle.locked_packages(lock) or []
    if "uvicorn" not in names:
        fail("plan.missing_package", "the lockfile must include uvicorn")
    return service_plan(
        environment = python_uv(lockfile = lock, python = ctx.settings["python"]),
        launch = launch(
            command = ["{env}/bin/uvicorn", ctx.settings["entrypoint"],
                       "--uds", "{socket}"],
            listen = unix_socket(),
        ),
        readiness = http_get(path = "/", expect_status = [200], interval = "500ms"),
        routing = routing(websocket = True),
        defaults = capacity(slots_per_instance = 20),
    )
