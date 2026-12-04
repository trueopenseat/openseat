# script-bash.star
# A shell script that runs to completion. It has no environment of its own:
# it sees the base system the sandbox shows, /usr and little else.
content_type(
    name = "script-bash", api_version = 1, definition_version = "1.1.0",
    kind = "job",
    settings = {
        "entrypoint": setting(type = "path", default = "main.sh",
                              doc = "the script to run"),
    },
)

def detect(bundle):
    locked = bundle.has("uv.lock") or bundle.has("pylock.toml") or bundle.has("renv.lock")
    if bundle.has("main.sh") and not locked:
        return match(reason = "main.sh and no lockfile", priority = -10)
    return None

def plan(ctx):
    entrypoint = ctx.settings["entrypoint"]
    if not ctx.bundle.has(entrypoint):
        fail("plan.invalid_project_file",
             "the bundle has no `%s`; set `[runtime] entrypoint` to the script to run" % entrypoint)
    return job_plan(
        environment = no_environment(),
        run = run(command = ["/bin/bash", "./" + entrypoint]),
        # Each declared parameter is a variable, OPENSEAT_PARAM_<name>. Only
        # with parameters declared, so that a plan without them is as it was.
        params = params_env() if ctx.params else None,
    )
