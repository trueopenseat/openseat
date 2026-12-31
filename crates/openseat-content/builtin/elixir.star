# elixir.star
# A web application made with Phoenix, Phoenix LiveView or Plug, built by Mix
# from mix.lock into a release, which listens on the Unix socket named by
# OPENSEAT_SOCKET.
content_type(
    name = "elixir", api_version = 1, definition_version = "1.0.0",
    kind = "service", slot_unit = "session",
    settings = {
        "elixir": setting(type = "version", default = None,
                          doc = "the Elixir version; wins over .tool-versions"),
        "release": setting(type = "string", default = None,
                           doc = "the release to build, when mix.exs defines more than one"),
        "assets": setting(type = "string", default = "assets.deploy", allow_empty = True,
                          doc = "the Mix task that builds the assets, used when mix.exs names it; empty for none"),
        "migrate": setting(type = "string", default = None,
                           doc = "the function that changes the database, such as Hello.Release.migrate; each deployment runs it once, before the new version starts"),
        "health": setting(type = "string", default = None,
                          doc = "a path the instance answers 200 to, checked while it runs"),
    },
)

_LIBRARIES = ["phoenix", "bandit", "plug_cowboy"]

_LOWER = "abcdefghijklmnopqrstuvwxyz"
_UPPER = "ABCDEFGHIJKLMNOPQRSTUVWXYZ"
_DIGITS = "0123456789"
_WORD = _LOWER + _UPPER + _DIGITS + "_"

def _begins(text, allowed):
    return text != "" and text[0] in allowed

def _only(text, allowed):
    for c in text.elems():
        if c not in allowed:
            return False
    return True

def _invalid(message):
    fail("plan.invalid_project_file", message)

def _check_mix_name(text, key, what, more):
    # The rule of elixir_mix(...), told with the key the publisher wrote.
    if len(text) > 64 or not _begins(text, _LOWER) or not _only(text, _LOWER + _DIGITS + "_" + more):
        _invalid("`[runtime] %s` is `%s`, which is not the name of %s: 1 to 64 lower-case letters, digits%s `_`, with a letter first" % (
            key, text if len(text) <= 80 else "a long text", what, ", `.` or" if more else " or"))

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

def _is_function(text):
    # `Module.function`: names of modules, then the name of a function.
    parts = text.split(".")
    if len(text) > 200 or len(parts) < 2:
        return False
    for part in parts[:-1]:
        if not _begins(part, _UPPER) or not _only(part, _WORD):
            return False
    name = parts[-1]
    if name.endswith("!") or name.endswith("?"):
        name = name[:-1]
    return _begins(name, _LOWER + "_") and _only(name, _WORD)

def _check_migrate(text):
    if not _is_function(text):
        _invalid("`[runtime] migrate` is `%s`, which is not a function written as `Module.function` in at most 200 characters, such as `Hello.Release.migrate`" % (
            text if len(text) <= 80 else "a long text"))

def _tool_versions(bundle):
    # The version `.tool-versions` gives for `elixir`: a `#` begins a
    # comment, and of several versions the first counts.
    text = bundle.text(".tool-versions")
    if text == None and not bundle.has(".tool-versions"):
        return None
    if text == None or len(text) > 65536:
        _invalid("`.tool-versions` is not a text of at most 64 KiB")
    for line in text.splitlines():
        words = line.split("#")[0].split()
        if len(words) > 1 and words[0] == "elixir":
            return words[1]
    return None

def _names_task(text, task):
    # Whether a mix.exs has the task, read as text and not as Elixir: a
    # comment or another text that holds the quoted name counts too. A key
    # without a dot may also stand without quotes, as in `build: [...]`.
    if "\"%s\"" % task in text:
        return True
    if "." in task:
        return False
    for before in [" ", "\t", "\n", "[", ","]:
        for after in [" ", "\t", "\n", "\r"]:
            if before + task + ":" + after in text:
                return True
    return False

def _assets(ctx):
    # The task that builds the assets, if the project has it. In an umbrella
    # project the application that has the assets names it, and `mix` runs
    # it from the root.
    task = ctx.settings["assets"]
    if not task:
        return None
    _check_mix_name(task, "assets", "a Mix task", ".")
    unread = None
    for path in ["mix.exs"] + ctx.bundle.glob("apps/*/mix.exs"):
        text = ctx.bundle.text(path)
        if text == None:
            unread = unread or path
        elif _names_task(text, task):
            return task
    if unread:
        _invalid("`%s` cannot be read as text, so whether it names the task `%s` that builds the assets is not known; set `[runtime] assets = \"\"` to build none" % (
            unread, task))
    if "assets" in ctx.settings_given:
        _invalid("`[runtime] assets` is `%s`, and no `mix.exs` of the project names that task; add it to `aliases`, or set `assets = \"\"` to build none" % task)
    return None

def _has_entry(text, name):
    # Whether a mix.lock has an entry for the package. Mix writes `%{`, then
    # each entry on a line of its own that begins with the quoted name, and
    # `}`; it never writes a lock on one line. Of a lock that a person put on
    # one line only the first entry is seen. A comment is no entry, and the
    # dependencies of a package are written as atoms.
    key = "\"%s\":" % name
    if key not in text:
        return False
    for line in text.splitlines():
        line = line.strip()
        if line.startswith("%{"):
            line = line[2:].strip()
        if line.startswith(key):
            return True
    return False

def detect(bundle):
    if not bundle.has("mix.exs"):
        return None
    text = bundle.text("mix.lock")
    if text == None:
        return None
    for name in _LIBRARIES:
        if _has_entry(text, name):
            return match(reason = "mix.lock names " + name, priority = 0)
    return None

def plan(ctx):
    for name in ["mix.exs", "mix.lock"]:
        if not ctx.bundle.has(name):
            fail("plan.lockfile_missing",
                 "elixir needs mix.exs and mix.lock at the top of the project, and there is no %s%s" % (
                     name, "; run `mix deps.get` and add it to the project" if name == "mix.lock" else ""))
    release = ctx.settings["release"]
    if release:
        _check_mix_name(release, "release", "a release", "")
    migrate = ctx.settings["migrate"]
    if migrate:
        _check_migrate(migrate)
    elixir = ctx.settings["elixir"]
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
        environment = elixir_mix(
            lockfile = "mix.lock",
            elixir = elixir,
            tool_versions = None if elixir else _tool_versions(ctx.bundle),
            release = release,
            assets = _assets(ctx),
        ),
        launch = launch(command = ["{env}/bin/openseat-release", "start"], listen = unix_socket()),
        readiness = ready,
        health = checked,
        routing = routing(websocket = True),
        # A LiveView page keeps its state in its instance, and instances do
        # not share messages, so there is one unless the project says more.
        defaults = capacity(slots_per_instance = 100, max_instances = 1),
        before_start = ["{env}/bin/openseat-release", "eval", migrate] if migrate else None,
    )
