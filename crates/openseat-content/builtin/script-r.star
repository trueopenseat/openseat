# script-r.star
# An R script that runs to completion. Run in the run sandbox on R 4.3.3
# with a library restored from renv.lock.
content_type(
    name = "script-r", api_version = 1, definition_version = "1.1.0",
    kind = "job",
    settings = {
        "entrypoint": setting(type = "path", default = "main.R",
                              doc = "the script to run"),
        "r": setting(type = "version", default = None),
    },
)

def detect(bundle):
    if bundle.has("renv.lock") and bundle.has("main.R"):
        return match(reason = "renv.lock and main.R", priority = -10)
    return None

def plan(ctx):
    if not ctx.bundle.has("renv.lock"):
        fail("plan.lockfile_missing", "script-r needs renv.lock")
    entrypoint = ctx.settings["entrypoint"]
    if not ctx.bundle.has(entrypoint):
        fail("plan.invalid_project_file",
             "the bundle has no `%s`; set `[runtime] entrypoint` to the script to run" % entrypoint)
    return job_plan(
        environment = r_renv(lockfile = "renv.lock", r = ctx.settings["r"]),
        # --vanilla: the bundle's .Rprofile, .Renviron and .RData are not
        # read when R starts.
        run = run(command = ["{r}/Rscript", "--vanilla", "./" + entrypoint]),
        # Each declared parameter is a variable, OPENSEAT_PARAM_<name>. Only
        # with parameters declared, so that a plan without them is as it was.
        params = params_env() if ctx.params else None,
    )
