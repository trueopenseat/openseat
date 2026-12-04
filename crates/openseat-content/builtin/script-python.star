# script-python.star
# A Python script that runs to completion. Run in the run sandbox on
# Python 3.13 with an environment restored from uv.lock.
content_type(
    name = "script-python", api_version = 1, definition_version = "1.1.0",
    kind = "job",
    settings = {
        "entrypoint": setting(type = "path", default = "main.py",
                              doc = "the script to run"),
        "python": setting(type = "version", default = None),
    },
)

def _lock(bundle):
    for name in ["uv.lock", "pylock.toml"]:
        if bundle.has(name):
            return name
    return None

def detect(bundle):
    if _lock(bundle) and bundle.has("main.py"):
        # Below the services: a lockfile that lists a web framework says more.
        return match(reason = "a Python lockfile and main.py", priority = -10)
    return None

def plan(ctx):
    lock = _lock(ctx.bundle)
    if not lock:
        fail("plan.lockfile_missing", "script-python needs uv.lock or pylock.toml")
    entrypoint = ctx.settings["entrypoint"]
    if not ctx.bundle.has(entrypoint):
        fail("plan.invalid_project_file",
             "the bundle has no `%s`; set `[runtime] entrypoint` to the script to run" % entrypoint)
    return job_plan(
        environment = python_uv(lockfile = lock, python = ctx.settings["python"]),
        run = run(command = ["{env}/bin/python", "./" + entrypoint]),
        # Each declared parameter is a variable, OPENSEAT_PARAM_<name>. Only
        # with parameters declared, so that a plan without them is as it was.
        params = params_env() if ctx.params else None,
    )
