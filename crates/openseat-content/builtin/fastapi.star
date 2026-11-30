# fastapi.star
content_type(
    name = "fastapi", api_version = 1, definition_version = "1.0.0",
    kind = "service", slot_unit = "request",
    settings = {
        "entrypoint": setting(type = "string", default = "main:app",
                              doc = "module:object of the ASGI application"),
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
    if names and "fastapi" in names:
        return match(reason = "lockfile lists the fastapi package")
    return None

def plan(ctx):
    lock = _lock(ctx.bundle)
    if not lock:
        fail("plan.lockfile_missing", "fastapi needs uv.lock or pylock.toml")
    names = ctx.bundle.locked_packages(lock) or []
    if "uvicorn" not in names:
        fail("plan.missing_package", "add uvicorn to the project's dependencies")
    return service_plan(
        environment = python_uv(lockfile = lock, python = ctx.settings["python"]),
        launch = launch(
            command = ["{env}/bin/uvicorn", ctx.settings["entrypoint"],
                       "--uds", "{socket}", "--root-path", "{base_path}"],
            listen = unix_socket(),
        ),
        readiness = http_get(path = "/openapi.json", expect_status = [200, 404],
                             interval = "500ms"),
        routing = routing(websocket = True),
        defaults = capacity(slots_per_instance = 50),
    )
