# rust.star
# A Rust web program, built by Cargo from Cargo.lock or brought finished,
# which listens on the Unix socket named by OPENSEAT_SOCKET.
content_type(
    name = "rust", api_version = 1, definition_version = "1.1.0",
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
        "binary": setting(type = "path", default = None,
                          doc = "a finished program of the bundle, which is run instead of a build"),
        "health": setting(type = "string", default = None,
                          doc = "a path the instance answers 200 to, checked while it runs"),
    },
)

def _packages(bundle):
    # The packages the bundle's Cargo.toml names: its own [package] and the
    # members of [workspace], each with the directory of its manifest. The
    # list `exclude` is not read. A publisher writes the patterns, so at
    # most 64 are read, and one that is long, has `**`, climbs out of the
    # bundle or is empty is skipped.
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
    for pattern in (members[:64] if type(members) == "list" else []):
        if type(pattern) != "string":
            continue
        for _ in range(4):
            if pattern.startswith("./"):
                pattern = pattern[2:]
        pattern = pattern.rstrip("/")
        if (not pattern or pattern == "." or len(pattern) > 128 or "**" in pattern or
            pattern.startswith("/") or ".." in pattern.split("/") or "\\" in pattern):
            continue
        for path in bundle.glob(pattern + "/Cargo.toml"):
            if path not in paths:
                paths.append(path)
    for path in paths[:200]:
        # A directory whose name holds a wildcard, or that is long, would
        # make the patterns that look inside it mean something else.
        dir = path[:len(path) - len("Cargo.toml")]
        if "*" in dir or "?" in dir or "[" in dir or len(dir) > 128:
            continue
        manifest = bundle.toml(path)
        member = manifest.get("package") if type(manifest) == "dict" else None
        if type(member) == "dict":
            found.append(struct(name = member.get("name"), dir = dir, manifest = manifest))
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
    # The programs of a package, each with where its name came from:
    # [[bin]], src/main.rs, src/bin/*.rs and src/bin/*/main.rs. The files
    # that Cargo finds by itself are not looked for when the package says
    # `autobins = false`, and a file a [[bin]] names is not counted again.
    found = {}
    explicit = []
    listed = chosen.manifest.get("bin")
    for entry in (listed if type(listed) == "list" else []):
        if type(entry) != "dict":
            continue
        if type(entry.get("path")) == "string":
            explicit.append(entry["path"])
        if type(entry.get("name")) == "string" and entry["name"] not in found:
            found[entry["name"]] = "the `[[bin]]` named `%s` in Cargo.toml" % entry["name"]
    package = chosen.manifest.get("package")
    if type(package) == "dict" and package.get("autobins") == False:
        return found
    main = chosen.dir + "src/main.rs"
    if (bundle.has(main) and type(chosen.name) == "string" and
        "src/main.rs" not in explicit and chosen.name not in found):
        found[chosen.name] = "the program `%s`" % main
    prefix = chosen.dir + "src/bin/"
    for path in bundle.glob(prefix + "*.rs"):
        name = path[len(prefix):len(path) - len(".rs")]
        if path[len(chosen.dir):] not in explicit and name not in found:
            found[name] = "the program `%s`" % path
    for path in bundle.glob(prefix + "*/main.rs"):
        name = path[len(prefix):len(path) - len("/main.rs")]
        if path[len(chosen.dir):] not in explicit and name not in found:
            found[name] = "the program `%s`" % path
    return found

def _channel(bundle):
    # The toolchain a rust-toolchain.toml or a rust-toolchain file names,
    # and the file it is in.
    for name in ["rust-toolchain.toml", "rust-toolchain"]:
        parsed = bundle.toml(name)
        if type(parsed) == "dict":
            table = parsed.get("toolchain")
            if type(table) == "dict" and type(table.get("channel")) == "string":
                return table["channel"], "`%s` channel" % name
        elif name == "rust-toolchain":
            lines = (bundle.text(name) or "").splitlines()
            if lines and lines[0].strip():
                return lines[0].strip(), "the first line of `rust-toolchain`"
    return None, None

_NAME_CHARS = "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789_-"

def _cargo_name(text):
    if type(text) != "string" or not text or len(text) > 64 or text.startswith("-"):
        return False
    for c in text.elems():
        if c not in _NAME_CHARS:
            return False
    return True

def _invalid(message):
    fail("plan.invalid_project_file", message)

def _check_name(text, where, what):
    if not _cargo_name(text):
        _invalid("%s is `%s`, which is not %s: 1 to 64 letters, digits, `_` or `-`, not starting with `-`" % (
            where, text if type(text) == "string" and len(text) <= 80 else "a long text", what))

_TOOLCHAIN_CHARS = "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789.<>=~-"

def _check_health(path):
    # The rule of probe paths: one `/` at the start, visible ASCII only,
    # at most 1024 bytes.
    why = None
    if not path.startswith("/") or path.startswith("//"):
        why = "does not start with one `/`"
    elif len(path) > 1024:
        why = "is longer than 1024 bytes"
    else:
        for c in path.elems():
            if c < "!" or c > "~":
                why = "has a space, a control character or a character outside ASCII; write such characters percent-encoded"
                break
    if why:
        _invalid("`[runtime] health` %s" % why)

def _check_toolchain(text, where):
    ok = type(text) == "string" and text and len(text) <= 64
    if ok:
        for c in text.elems():
            if c not in _TOOLCHAIN_CHARS:
                ok = False
    if not ok:
        _invalid("%s is `%s`, which is not a toolchain Cargo.toml can name here: use a version such as `1.97`, a constraint such as `>=1.85`, `stable`, `beta` or `nightly-YYYY-MM-DD`" % (
            where, text if type(text) == "string" and len(text) <= 80 else "a long text"))

def _selection(ctx, label):
    bundle = ctx.bundle
    if not bundle.has("Cargo.toml") or not bundle.has("Cargo.lock"):
        fail("plan.lockfile_missing",
             "%s needs Cargo.toml and Cargo.lock at the top of the project" % label)
    root, packages = _packages(bundle)
    if root == None:
        _invalid("Cargo.toml is not valid TOML")
    if not packages:
        _invalid("Cargo.toml has no [package] and no workspace member that has one")
    wanted = ctx.settings["package"]
    if wanted:
        _check_name(wanted, "`[runtime] package`", "a package name")
    chosen = None
    if wanted:
        for candidate in packages:
            if candidate.name == wanted:
                chosen = candidate
        if not chosen:
            _invalid("there is no package `%s`; the packages are %s" % (
                wanted, ", ".join(["`%s`" % p.name for p in packages])))
    elif type(root.get("package")) == "dict":
        chosen = packages[0]
    else:
        _invalid("Cargo.toml is a workspace with no package of its own; set `[runtime] package` to one of %s" %
                 ", ".join(["`%s`" % p.name for p in packages]))
    bin = ctx.settings["bin"]
    where = "`[runtime] bin`"
    if bin:
        _check_name(bin, where, "a program name")
    else:
        found = _names(bundle, chosen)
        names = sorted(found.keys())
        if len(names) != 1:
            _invalid(("the package `%s` has no program to run" % chosen.name) if not names else
                     "the package `%s` has more than one program; set `[runtime] bin` to one of %s" % (
                         chosen.name, ", ".join(["`%s`" % n for n in names[:20]])))
        bin = names[0]
        _check_name(bin, found[bin], "a program name")
    profile = ctx.settings["profile"]
    if profile in ["test", "bench"]:
        _invalid("`[runtime] profile` cannot be `%s`; name `release`, `dev` or your own" % profile)
    _check_name(profile, "`[runtime] profile`", "a profile name")
    features = ctx.settings["features"] or ""
    listed = []
    for feature in (features.split(",") if features.strip() else []):
        feature = feature.strip()
        parts = feature.split("/")
        if len(parts) > 2 or not [p for p in parts if _cargo_name(p)] == parts:
            _invalid("`[runtime] features` holds `%s`, which is not a feature name: write names of 1 to 64 letters, digits, `_` or `-`, separated by commas, and `dep/feature` where a dependency's feature is meant" % feature)
        listed.append(feature)
    if len(listed) > 64:
        _invalid("`[runtime] features` names more than 64 features")
    rust = ctx.settings["rust"]
    if rust:
        _check_toolchain(rust, "`[runtime] rust`")
    else:
        rust, source = _channel(bundle)
        if rust:
            _check_toolchain(rust, source)
        else:
            package = chosen.manifest.get("package") or {}
            version = package.get("rust-version")
            if type(version) == "dict" and version.get("workspace") == True:
                version = ((root.get("workspace") or {}).get("package") or {}).get("rust-version")
            if type(version) == "string":
                _check_toolchain(">=" + version, "the `rust-version` of Cargo.toml")
                rust = ">=" + version
    vendor = ctx.settings["vendor"]
    if vendor != None and (vendor == "." or vendor == ""):
        _invalid("`[runtime] vendor` is `%s`, which is not a directory of the project; name one, such as `vendor`" % vendor)
    return struct(
        environment = rust_cargo(
            lockfile = "Cargo.lock",
            bin = bin,
            package = wanted,
            features = ",".join(listed),
            default_features = ctx.settings["default_features"],
            profile = profile,
            rust = rust,
            vendor = vendor,
        ),
        bin = bin,
    )

_WITH_BINARY = ["binary", "health"]

def _uploaded(ctx):
    # The finished program `[runtime] binary` names. Nothing of Cargo is
    # read, and a setting of the build would do nothing, so it is refused,
    # also where it says what the default is. The rule of the path is the
    # Hub's for `prebuilt_binary`; the setting's type has checked its
    # characters and that it stays inside the bundle.
    path = ctx.settings["binary"]
    others = ["`%s`" % name for name in ctx.settings_given if name not in _WITH_BINARY]
    if others:
        _invalid("`[runtime] binary` names a finished program, and nothing is built; remove %s from `[runtime]`, or remove `binary` to build from source" %
                 ", ".join(others))
    name = path.split("/")[-1]
    if (len(path) > 512 or len(name) > 64 or name.startswith("-") or name.startswith(".") or
        name.endswith(".")):
        _invalid("`[runtime] binary` is `%s`, which cannot name a program: use a path of at most 512 bytes whose last part is 1 to 64 letters, digits, `_`, `-` or `.`, does not start with `-` or `.` and does not end with `.`" % (
            path if len(path) <= 80 else "a long text"))
    return struct(environment = prebuilt_binary(path = path), bin = name)

def detect(bundle):
    root, packages = _packages(bundle)
    for package in packages:
        name = _framework(package.manifest)
        if name:
            return match(reason = "Cargo.toml names " + name, priority = 0)
    return None

def plan(ctx):
    chosen = _uploaded(ctx) if ctx.settings["binary"] else _selection(ctx, "rust")
    health = ctx.settings["health"]
    if health:
        _check_health(health)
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
