# rmarkdown.star
# An R Markdown document, rendered to HTML when it is deployed and whenever
# a run is asked for. Rendered in the run sandbox with rmarkdown 2.32 on
# R 4.3.3 and pandoc 3.9. The operator installs pandoc and lists it as a
# tool.
content_type(
    name = "rmarkdown", api_version = 1, definition_version = "1.1.0",
    kind = "job",
    settings = {
        "input": setting(type = "path", default = None,
                         doc = "the document to render; not needed for a single document"),
        "r": setting(type = "version", default = None),
    },
)

def _documents(bundle):
    return sorted(bundle.glob("*.Rmd") + bundle.glob("*.rmd"))

def detect(bundle):
    if bundle.has("renv.lock") and _documents(bundle) and not bundle.has("_quarto.yml"):
        return match(reason = "renv.lock with a .Rmd file")
    return None

def plan(ctx):
    bundle = ctx.bundle
    if not bundle.has("renv.lock"):
        fail("plan.lockfile_missing", "rmarkdown needs renv.lock")
    names = bundle.locked_packages("renv.lock") or []
    if "rmarkdown" not in names:
        fail("plan.missing_package", "renv.lock must include the rmarkdown package")
    input = ctx.settings["input"]
    if input:
        if not bundle.has(input):
            fail("plan.invalid_project_file", "the bundle has no `%s`" % input)
    else:
        documents = _documents(bundle)
        if len(documents) != 1:
            fail("plan.invalid_project_file",
                 "the bundle has %d .Rmd files at its top; set `[runtime] input` to the document to render" % len(documents))
        input = documents[0]
    command = ["{r}/Rscript", "--vanilla", "{env}/openseat/render-rmd.R",
               "./" + input, "{output}"]
    if ctx.params:
        # A knitr cache carried in the bundle would show old values.
        cached = bundle.glob("**/*_cache/**")
        if cached:
            fail("params.invalid",
                 "the bundle carries `%s`, a cached result that would show old values of the parameters; leave cache directories out of the bundle" % cached[0])
        # The script reads the values from the JSON file the Hub writes.
        command.append("{params}")
    return job_plan(
        environment = r_renv(lockfile = "renv.lock", r = ctx.settings["r"]),
        run = run(
            # The document is rendered beside its source and the page is
            # then copied to the output: rendering straight into another
            # directory writes absolute paths into the page.
            command = command,
            env = {"RSTUDIO_PANDOC": "{tool:pandoc}"},
            workdir = "copy",
        ),
        outputs = outputs(),
        run_on_deploy = True,
        params = params_file() if ctx.params else None,
    )
