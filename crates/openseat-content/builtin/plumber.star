# plumber.star   [Q7]: not confirmed. The specification has no text for this
# definition: whether plumber can listen on a Unix socket is an open
# question, and the launch command below is a placeholder until it is
# answered. One slot per instance, because R serves one request at a time.
content_type(
    name = "plumber", api_version = 1, definition_version = "0.1.0",
    kind = "service", slot_unit = "request",
    settings = {
        "entrypoint": setting(type = "path", default = "plumber.R",
                              doc = "the file that defines the API"),
        "r": setting(type = "version", default = None),
    },
)

def detect(bundle):
    if bundle.has("renv.lock") and bundle.has("plumber.R"):
        names = bundle.locked_packages("renv.lock")
        if names and "plumber" in names:
            return match(reason = "plumber.R and renv.lock lists the plumber package")
    return None

def plan(ctx):
    if not ctx.bundle.has("renv.lock"):
        fail("plan.lockfile_missing", "plumber needs renv.lock")
    names = ctx.bundle.locked_packages("renv.lock") or []
    if "plumber" not in names:
        fail("plan.missing_package", "renv.lock must include the plumber package")
    return service_plan(
        environment = r_renv(lockfile = "renv.lock", r = ctx.settings["r"]),
        launch = launch(
            # Placeholder, as for shiny-r.
            command = ["{r}/Rscript", "--vanilla", "{env}/openseat/run-plumber.R",
                       ctx.settings["entrypoint"], "{socket}"],
            listen = unix_socket(),
        ),
        readiness = http_get(path = "/", expect_status = [200, 404], interval = "1s"),
        routing = routing(websocket = False),
        defaults = capacity(slots_per_instance = 1),
    )
