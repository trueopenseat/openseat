# rust.star
# A Rust web program, built by Cargo from Cargo.lock, which listens on the
# Unix socket named by OPENSEAT_SOCKET.
content_type(
    name = "rust", api_version = 1, definition_version = "1.0.0",
    kind = "service", slot_unit = "request",
    settings = {
        "package": setting(type = "string", default = None,
                           doc = "the package to build, in a workspace"),
        "bin": setting(type = "string", default = None,
                       doc = "the program to run, when the package has more than one"),
        "features": setting(type = "string", default = None,
                            doc = "Cargo features to turn on, separated by commas"),
        "default_features": setting(type = "bool", default = True,
                                    doc = "whether the package's default features are on"),
        "profile": setting(type = "string", default = "release",
                           doc = "the Cargo profile"),
        "rust": setting(type = "string", default = None,
                        doc = "the toolchain: a version, a constraint such as >=1.85, stable, beta or nightly-YYYY-MM-DD"),
        "vendor": setting(type = "path", default = None,
                          doc = "a directory of the bundle that holds the vendored sources"),
        "health": setting(type = "string", default = None,
                          doc = "a path the instance answers 200 to, checked while it runs"),
    },
)

def _packages(bundle):
    # The packages the bundle's Cargo.toml names: its own [package] and the
    # members of [workspace], each with the directory of its manifest. The
    # list `exclude` is not read.
    root = bundle.toml("Cargo.toml")
    if type(root) != "dict":
        return None, []
    found = []
    own = root.get("package")
    if type(own) == "dict":
        found.append(struct(name = own.get("name"), dir = "", manifest = root))
    workspace = root.get("workspace")
    members = workspace.get("members") if type(workspace) == "dict" else None
    paths = []
    for pattern in (members if type(members) == "list" else []):
        if type(pattern) != "string":
            continue
        for path in bundle.glob(pattern + "/Cargo.toml"):
            if path not in paths:
                paths.append(path)
    for path in paths[:200]:
        manifest = bundle.toml(path)
        member = manifest.get("package") if type(manifest) == "dict" else None
        if type(member) == "dict":
            found.append(struct(name = member.get("name"),
                                dir = path[:len(path) - len("Cargo.toml")],
                                manifest = manifest))
    return root, found

_FRAMEWORKS = ["axum", "actix-web", "warp", "poem", "salvo", "hyper"]

def _framework(manifest):
    # The web framework [dependencies] names, by key or by `package`.
    dependencies = manifest.get("dependencies")
    if type(dependencies) != "dict":
        return None
    for key in sorted(dependencies.keys()):
        value = dependencies[key]
        real = key
        if type(value) == "dict" and type(value.get("package")) == "string":
            real = value["package"]
        if real in _FRAMEWORKS:
            return real
    return None

def _names(bundle, chosen):
    # The programs of a package: [[bin]], src/main.rs, src/bin/*.rs and
    # src/bin/*/main.rs.
    names = []
    listed = chosen.manifest.get("bin")
    for entry in (listed if type(listed) == "list" else []):
        if type(entry) == "dict" and type(entry.get("name")) == "string":
            names.append(entry["name"])
    if bundle.has(chosen.dir + "src/main.rs") and type(chosen.name) == "string":
        names.append(chosen.name)
    prefix = chosen.dir + "src/bin/"
    for path in bundle.glob(prefix + "*.rs"):
        names.append(path[len(prefix):len(path) - len(".rs")])
    for path in bundle.glob(prefix + "*/main.rs"):
        names.append(path[len(prefix):len(path) - len("/main.rs")])
    unique = []
    for name in sorted(names):
        if name not in unique:
            unique.append(name)
    return unique

def _channel(bundle):
    # The toolchain a rust-toolchain.toml or a rust-toolchain file names.
    for name in ["rust-toolchain.toml", "rust-toolchain"]:
        parsed = bundle.toml(name)
        if type(parsed) == "dict":
            table = parsed.get("toolchain")
            if type(table) == "dict" and type(table.get("channel")) == "string":
                return table["channel"]
        elif name == "rust-toolchain":
            lines = (bundle.text(name) or "").splitlines()
            if lines and lines[0].strip():
                return lines[0].strip()
    return None

def _selection(ctx, label):
    bundle = ctx.bundle
    if not bundle.has("Cargo.toml") or not bundle.has("Cargo.lock"):
        fail("plan.lockfile_missing",
             "%s needs Cargo.toml and Cargo.lock at the top of the project" % label)
    root, packages = _packages(bundle)
    if root == None:
        fail("plan.invalid_project_file", "Cargo.toml is not valid TOML")
    if not packages:
        fail("plan.invalid_project_file",
             "Cargo.toml has no [package] and no workspace member that has one")
    wanted = ctx.settings["package"]
    chosen = None
    if wanted:
        for candidate in packages:
            if candidate.name == wanted:
                chosen = candidate
        if not chosen:
            fail("plan.invalid_project_file",
                 "there is no package `%s`; the packages are %s" % (
                     wanted, ", ".join(["`%s`" % p.name for p in packages])))
    elif type(root.get("package")) == "dict":
        chosen = packages[0]
    else:
        fail("plan.invalid_project_file",
             "Cargo.toml is a workspace with no package of its own; set `[runtime] package` to one of %s" %
             ", ".join(["`%s`" % p.name for p in packages]))
    bin = ctx.settings["bin"]
    if not bin:
        names = _names(bundle, chosen)
        if len(names) != 1:
            fail("plan.invalid_project_file",
                 ("the package `%s` has no program to run" % chosen.name) if not names else
                 "the package `%s` has more than one program; set `[runtime] bin` to one of %s" % (
                     chosen.name, ", ".join(["`%s`" % n for n in names])))
        bin = names[0]
    profile = ctx.settings["profile"]
    if profile in ["test", "bench"]:
        fail("plan.invalid_project_file",
             "`[runtime] profile` cannot be `%s`; name `release`, `dev` or your own" % profile)
    rust = ctx.settings["rust"] or _channel(bundle)
    if not rust:
        version = (chosen.manifest.get("package") or {}).get("rust-version")
        rust = (">=" + version) if type(version) == "string" else None
    return struct(
        environment = rust_cargo(
            lockfile = "Cargo.lock",
            bin = bin,
            package = wanted,
            features = ctx.settings["features"] or "",
            default_features = ctx.settings["default_features"],
            profile = profile,
            rust = rust,
            vendor = ctx.settings["vendor"],
        ),
        bin = bin,
    )

def detect(bundle):
    root, packages = _packages(bundle)
    for package in packages:
        name = _framework(package.manifest)
        if name:
            return match(reason = "Cargo.toml names " + name, priority = 0)
    return None

def plan(ctx):
    chosen = _selection(ctx, "rust")
    health = ctx.settings["health"]
    if health:
        ready = http_get(path = health, expect_status = [200], interval = "500ms")
        checked = http_get(path = health, expect_status = [200], interval = "10s", timeout = "2s")
    else:
        ready = http_get(path = "/",
                         expect_status = [200, 204, 301, 302, 303, 307, 308, 401, 403, 404],
                         interval = "500ms")
        checked = None
    return service_plan(
        environment = chosen.environment,
        launch = launch(command = ["{env}/bin/" + chosen.bin], listen = unix_socket()),
        readiness = ready,
        health = checked,
        routing = routing(websocket = True),
        defaults = capacity(slots_per_instance = 100),
    )
