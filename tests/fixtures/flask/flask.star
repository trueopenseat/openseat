# flask.star
#
# A content type for Flask applications, served by gunicorn on the Unix
# socket the Hub names. An operator installs it by copying this file into
# the directory `content_types.dir` names and running
# `openseat content-types reload`.
content_type(
    name = "flask", api_version = 1, definition_version = "1.0.0",
    kind = "service", slot_unit = "request",
    settings = {
        "entrypoint": setting(type = "string", default = "app:app",
                              doc = "module:object of the WSGI application"),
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
    if names and "flask" in names:
        return match(reason = "lockfile lists the flask package")
    return None

def plan(ctx):
    lock = _lock(ctx.bundle)
    if not lock:
        fail("plan.lockfile_missing", "flask needs uv.lock or pylock.toml")
    names = ctx.bundle.locked_packages(lock) or []
    if "gunicorn" not in names:
        fail("plan.missing_package", "add gunicorn to the project's dependencies")
    return service_plan(
        environment = python_uv(lockfile = lock, python = ctx.settings["python"]),
        launch = launch(
            # One worker with threads: a request, and an open WebSocket,
            # holds a thread and not the process.
            #
            # `--umask`: gunicorn sets a file mode mask of its own before
            # it makes the socket, 0 unless told otherwise, which would
            # open the socket to every user of the host. 007 is the mask
            # the Hub gives an instance: the Hub and the space, nobody
            # else.
            command = ["{env}/bin/gunicorn", "--bind", "unix:{socket}",
                       "--umask", "0o007",
                       "--workers", "1", "--threads", "16",
                       ctx.settings["entrypoint"]],
            listen = unix_socket(),
        ),
        readiness = http_get(path = "/", expect_status = [200, 404],
                             interval = "500ms"),
        routing = routing(websocket = True),
        defaults = capacity(slots_per_instance = 16),
    )
