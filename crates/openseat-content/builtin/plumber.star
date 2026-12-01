# plumber.star
# Confirmed for plumber 1.2.1 with httpuv 1.6.14 on R 4.3.3. The
# specification has no text for this definition. One slot per instance,
# because R serves one request at a time.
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
    if not ctx.bundle.has(ctx.settings["entrypoint"]):
        fail("plan.invalid_project_file", "no such file: " + ctx.settings["entrypoint"])
    return service_plan(
        environment = r_renv(lockfile = "renv.lock", r = ctx.settings["r"]),
        launch = launch(
            # --vanilla: the bundle's .Rprofile, .Renviron, .RData and
            # renv/activate.R are not read when R starts.
            command = ["{r}/Rscript", "--vanilla", "{env}/openseat/run-plumber.R",
                       ctx.settings["entrypoint"], "{socket}"],
            listen = unix_socket(),
        ),
        # A router without a handler for "/" answers 404, which also shows
        # that it serves.
        readiness = http_get(path = "/", expect_status = [200, 404], interval = "1s"),
        routing = routing(websocket = False),
        defaults = capacity(slots_per_instance = 1),
    )
