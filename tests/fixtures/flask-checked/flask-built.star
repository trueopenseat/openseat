# flask-built.star
#
# A Flask content type with an extra build step, an unstable part of the
# content-type interface: after the environment is restored, a program of
# the bundle writes a file into it. A fixture of the tests.
content_type(
    name = "flask-built", api_version = 1, definition_version = "0.1.0",
    kind = "service", slot_unit = "request",
)

def detect(bundle):
    return None

def plan(ctx):
    return service_plan(
        environment = python_uv(lockfile = "uv.lock"),
        build = [
            step(command = ["{env}/bin/python", "{bundle}/build_step.py",
                            "{env}/built.txt"],
                 env = {"BUILD_GREETING": "built-by-step"}),
        ],
        launch = launch(
            command = ["{env}/bin/gunicorn", "--bind", "unix:{socket}",
                       "--umask", "0o007",
                       "--workers", "1", "--threads", "8", "app:app"],
            listen = unix_socket(),
        ),
        readiness = http_get(path = "/", expect_status = [200],
                             interval = "500ms"),
        routing = routing(websocket = False),
        defaults = capacity(slots_per_instance = 8),
    )
