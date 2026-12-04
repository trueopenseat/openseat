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
    locked = bundle.has("uv.lock") or bundle.has("pylock.toml") or bundle.has("renv.lock")
    if bundle.has("index.html") and not locked:
        # Below every other type: a project with code and a page of its
        # own is that project, not a page.
        return match(reason = "index.html and no lockfile", priority = -20)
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
