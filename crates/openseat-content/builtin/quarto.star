# quarto.star
# A Quarto document or project, rendered to HTML when it is deployed and
# whenever a run is asked for. Rendered in the run sandbox with Quarto
# 1.11.9: R chunks on R 4.3.3 (knitr), Python chunks on Python 3.13
# (Jupyter). The operator installs Quarto and lists it as a tool.
content_type(
    name = "quarto", api_version = 1, definition_version = "1.1.0",
    kind = "job",
    settings = {
        "input": setting(type = "path", default = None,
                         doc = "the document to render; not needed for a project or a single document"),
        "python": setting(type = "version", default = None),
        "r": setting(type = "version", default = None),
    },
)

def _python_lock(bundle):
    for name in ["uv.lock", "pylock.toml"]:
        if bundle.has(name):
            return name
    return None

def _caches(bundle):
    # With parameters, a frozen or cached result would show old values.
    # Caches are written beside the document, which need not be at the
    # top; the bundle lists files only.
    found = (bundle.glob("_freeze/**") + bundle.glob("**/*_cache/**") +
             bundle.glob("**/.jupyter_cache/**"))
    return sorted(found)

def detect(bundle):
    if bundle.has("_quarto.yml"):
        return match(reason = "_quarto.yml")
    if bundle.glob("*.qmd"):
        return match(reason = "a .qmd file")
    return None

def plan(ctx):
    bundle = ctx.bundle
    lock = _python_lock(bundle)
    renv = bundle.has("renv.lock")
    if lock and renv:
        fail("plan.invalid_project_file",
             "the bundle has renv.lock and %s; a Quarto space uses R or Python, not both" % lock)
    env = {}
    if renv:
        names = bundle.locked_packages("renv.lock") or []
        for needed in ["knitr", "rmarkdown"]:
            if needed not in names:
                fail("plan.missing_package",
                     "renv.lock must include the %s package for Quarto to run R" % needed)
        environment = r_renv(lockfile = "renv.lock", r = ctx.settings["r"])
        env["QUARTO_R"] = "{r}"
    elif lock:
        names = bundle.locked_packages(lock) or []
        if "ipykernel" not in names:
            fail("plan.missing_package",
                 "add jupyter (or ipykernel, nbformat and nbclient) to the project's dependencies for Quarto to run Python")
        if ctx.params and "papermill" not in names:
            fail("plan.missing_package",
                 "add papermill to the project's dependencies for Quarto to pass parameters to Python")
        environment = python_uv(lockfile = lock, python = ctx.settings["python"])
        env["QUARTO_PYTHON"] = "{env}/bin/python"
    else:
        # A document without code needs neither.
        environment = no_environment()
    # "./" before the name: a file whose name begins with "-" is a file
    # to the program, never an option.
    command = ["{tool:quarto}/quarto", "render"]
    input = ctx.settings["input"]
    if input:
        if not bundle.has(input):
            fail("plan.invalid_project_file", "the bundle has no `%s`" % input)
        command.append("./" + input)
    elif not bundle.has("_quarto.yml"):
        documents = bundle.glob("*.qmd")
        if len(documents) != 1:
            fail("plan.invalid_project_file",
                 "the bundle has %d .qmd files at its top and no _quarto.yml; set `[runtime] input` to the document to render" % len(documents))
        command.append("./" + documents[0])
    if ctx.params:
        cached = _caches(bundle)
        if cached:
            fail("params.invalid",
                 "the bundle carries `%s`, a frozen or cached result that would show old values of the parameters; leave `_freeze` and cache directories out of the bundle" % cached[0])
        # After the input, or after `render` for a whole project.
        command.extend(["--execute-params", "{params}"])
    command.extend(["--output-dir", "{output}"])
    return job_plan(
        environment = environment,
        run = run(
            command = command,
            env = env,
            # Quarto writes beside its sources while it renders.
            workdir = "copy",
            # Jupyter talks to its kernel over TCP on the loopback address.
            loopback = lock != None,
        ),
        outputs = outputs(),
        run_on_deploy = True,
        # The values in a JSON file the Hub writes into the working copy,
        # only with parameters declared.
        params = params_file() if ctx.params else None,
    )
