# flask-checked.star
#
# A Flask content type that uses three unstable parts of the content-type
# interface: a health check, a warm-up request, and a header for the path
# prefix. A fixture of the tests; `flask.star` beside it is the plain
# type.
content_type(
    name = "flask-checked", api_version = 1, definition_version = "0.1.0",
    kind = "service", slot_unit = "request",
)

def detect(bundle):
    return None

def plan(ctx):
    return service_plan(
        environment = python_uv(lockfile = "uv.lock"),
        launch = launch(
            command = ["{env}/bin/gunicorn", "--bind", "unix:{socket}",
                       "--umask", "0o007",
                       "--workers", "1", "--threads", "8", "app:app"],
            listen = unix_socket(),
        ),
        readiness = http_get(path = "/", expect_status = [200],
                             interval = "500ms"),
        # One request before the instance is marked ready.
        warmup = http_get(path = "/warm", expect_status = [200],
                          timeout = "10s"),
        # Repeated while the instance is ready. Two failures in a row and
        # the instance counts as crashed.
        health = http_get(path = "/healthz", expect_status = [200],
                          interval = "1s", timeout = "1s"),
        routing = routing(websocket = False,
                          base_path_header = "X-Script-Name"),
        defaults = capacity(slots_per_instance = 8, min_instances = 1,
                            health_failures = 2),
    )
