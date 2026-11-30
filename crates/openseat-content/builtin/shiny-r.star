# shiny-r.star   [Q7] [Q11]: the launch command is not confirmed
content_type(
    name = "shiny-r", api_version = 1, definition_version = "0.1.0",
    kind = "service", slot_unit = "session",
    settings = {
        "appdir": setting(type = "path", default = "."),
        "r": setting(type = "version", default = None),
    },
)

def detect(bundle):
    if bundle.has("renv.lock") and (bundle.has("app.R") or
            (bundle.has("ui.R") and bundle.has("server.R"))):
        return match(reason = "renv.lock with app.R or ui.R + server.R", priority = 1)
    return None

def plan(ctx):
    if not ctx.bundle.has("renv.lock"):
        fail("plan.lockfile_missing", "shiny-r needs renv.lock")
    return service_plan(
        environment = r_renv(lockfile = "renv.lock", r = ctx.settings["r"]),
        launch = launch(
            # Placeholder. The form of a Unix-socket launch for Shiny,
            # including the permission mask it requires, is set by [Q7].
            command = ["{r}/Rscript", "--vanilla", "{env}/openseat/run-shiny.R",
                       ctx.settings["appdir"], "{socket}"],
            listen = unix_socket(),
        ),
        readiness = http_get(path = "/", expect_status = [200], interval = "1s"),
        routing = routing(websocket = True),
        defaults = capacity(slots_per_instance = 20),
    )
