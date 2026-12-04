# static.star
# Finished files, such as HTML pages a publisher rendered elsewhere, served
# as they are. A deployment copies `directory` into the output directory
# in the run sandbox; the Hub then serves the output with the rules of
# every published output: only regular files and directories, within the
# server's output limits, the content type from the file extension.
content_type(
    name = "static", api_version = 1, definition_version = "1.0.0",
    kind = "job",
    settings = {
        "directory": setting(type = "path", default = ".",
                             doc = "the directory whose files are served; `.` is the whole bundle, the project file included"),
        "index": setting(type = "path", default = "index.html",
                         doc = "the file a directory's address serves: a name in `directory`, without `/`"),
    },
)

def detect(bundle):
    # A project with code is that project, also before it has a lockfile:
    # as a static site its sources would be served to every viewer.
    for code in ["uv.lock", "pylock.toml", "renv.lock", "requirements.txt",
                 "pyproject.toml", "app.py", "main.py", "app.R", "server.R",
                 "ui.R", "plumber.R", "DESCRIPTION"]:
        if bundle.has(code):
            return None
    if bundle.has("index.html"):
        # Below every other type that fits.
        return match(reason = "index.html and no code or lockfile", priority = -20)
    return None

def plan(ctx):
    directory = ctx.settings["directory"]
    index = ctx.settings["index"]
    if "/" in index or index == ".":
        fail("plan.invalid_project_file",
             "`[runtime] index` is `%s`; it names a file in `directory`, without `/`" % index)
    page = index if directory == "." else directory + "/" + index
    # The listing holds regular files only: a page behind a link is not
    # found, so a link cannot become the directory that is served.
    if not ctx.bundle.has(page):
        fail("plan.invalid_project_file",
             "the bundle has no `%s`; set `[runtime] directory` and `index` to the page to show" % page)
    return job_plan(
        environment = no_environment(),
        run = run(
            # `<directory>/.`: the directory's contents, its hidden files
            # included. "-P": a link is copied as a link, never followed,
            # and the output's check then refuses it. "--": no name is an
            # option.
            command = ["/bin/cp", "-R", "-P", "--", directory + "/.", "{output}"],
        ),
        outputs = outputs(index = index),
        run_on_deploy = True,
    )
