# output-script.star
#
# A job whose run writes its output with a script of the bundle, with no
# tool and no environment of its own. The tests of published outputs, of
# their limits and of hostile output use it, so that they run on every
# kind, `podman` with an image that holds no Quarto included (C145(3)).
# A fixture of the tests.
content_type(
    name = "output-script", api_version = 1, definition_version = "0.1.0",
    kind = "job",
)

def detect(bundle):
    return None

def plan(ctx):
    if not ctx.bundle.has("build.sh"):
        fail("plan.invalid_project_file", "the bundle has no `build.sh`")
    return job_plan(
        environment = no_environment(),
        run = run(command = ["/bin/bash", "./build.sh"]),
        outputs = outputs(index = "index.html"),
        run_on_deploy = True,
    )
