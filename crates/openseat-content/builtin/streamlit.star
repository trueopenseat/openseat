# streamlit.star
content_type(
    name = "streamlit", api_version = 1, definition_version = "0.1.0",
    kind = "service", slot_unit = "session",
    settings = {
        "entrypoint": setting(type = "path", default = "app.py"),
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
    if names and "streamlit" in names:
        return match(reason = "the lockfile lists the streamlit package",
                     priority = 2)
    return None

def plan(ctx):
    lock = _lock(ctx.bundle)
    if not lock:
        fail("plan.lockfile_missing", "streamlit needs uv.lock or pylock.toml")
    if not ctx.bundle.has(ctx.settings["entrypoint"]):
        fail("plan.invalid_project_file", "no such file: " + ctx.settings["entrypoint"])
    return service_plan(
        environment = python_uv(lockfile = lock, python = ctx.settings["python"]),
        launch = launch(
            command = ["{env}/bin/python", "{env}/openseat/run-streamlit.py",
                       ctx.settings["entrypoint"], "{socket}"],
            listen = unix_socket(),
        ),
        readiness = http_get(path = "/_stcore/health", expect_status = [200],
                             interval = "500ms"),
        routing = routing(websocket = True),
        defaults = capacity(slots_per_instance = 10),
    )
