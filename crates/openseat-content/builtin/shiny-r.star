# shiny-r.star
# Confirmed for shiny 1.8.0 with httpuv 1.6.14 on R 4.3.3.
content_type(
    name = "shiny-r", api_version = 1, definition_version = "1.0.0",
    kind = "service", slot_unit = "session",
    settings = {
        "appdir": setting(type = "path", default = ".",
                          doc = "the directory that holds app.R, or ui.R and server.R"),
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
    names = ctx.bundle.locked_packages("renv.lock") or []
    if "shiny" not in names:
        fail("plan.missing_package", "renv.lock must include the shiny package")
    return service_plan(
        environment = r_renv(lockfile = "renv.lock", r = ctx.settings["r"]),
        launch = launch(
            # --vanilla: the bundle's .Rprofile, .Renviron, .RData and
            # renv/activate.R are not read when R starts.
            command = ["{r}/Rscript", "--vanilla", "{env}/openseat/run-shiny.R",
                       ctx.settings["appdir"], "{socket}"],
            listen = unix_socket(),
        ),
        readiness = http_get(path = "/", expect_status = [200], interval = "1s"),
        routing = routing(websocket = True),
        defaults = capacity(slots_per_instance = 20),
    )
