//! The functions a definition may call: the reference of the content-type
//! interface, `api_version = 1`, in code.
//!
//! Every constructor returns a plain struct with a field that names it.
//! `convert.rs` reads the structs after they are copied out as JSON, so a
//! plan is checked in one place whatever the script did to build it.

use crate::engine::{Host, Phase, ScriptFault, value_to_json};
use starlark::collections::SmallMap;
use starlark::environment::{Globals, GlobalsBuilder, LibraryExtension};
use starlark::eval::Evaluator;
use starlark::starlark_module;
use starlark::values::dict::DictRef;
use starlark::values::list::ListRef;
use starlark::values::none::NoneType;
use starlark::values::structs::AllocStruct;
use starlark::values::{Heap, Value};
use std::sync::OnceLock;

/// The field of a constructed struct that names its constructor.
pub(crate) const KIND: &str = "openseat_kind";

/// The `[capacity]` settings a type may give a default for.
pub(crate) const CAPACITY_SETTINGS: &[&str] = &[
    "min_instances",
    "max_instances",
    "slots_per_instance",
    "spare_slots",
    "startup_timeout",
    "idle_timeout",
    "drain_timeout",
    "wait_limit",
    "wait_timeout",
    "request_timeout",
    "health_failures",
    "stop_grace",
    "max_lifetime",
    "assignment",
    "nodes",
];

/// The `[session]` settings a type may give a default for.
pub(crate) const SESSION_SETTINGS: &[&str] = &[
    "session_idle_timeout",
    "session_confirm_timeout",
    "max_sessions_per_user",
    "identity",
];

/// Everything a definition can name: the Starlark standard functions,
/// `struct`, and the functions below. Nothing here reads a file, the
/// network, the clock, random numbers or the process environment.
pub(crate) fn globals() -> &'static Globals {
    static GLOBALS: OnceLock<Globals> = OnceLock::new();
    GLOBALS.get_or_init(|| {
        GlobalsBuilder::extended_by(&[LibraryExtension::StructType])
            .with(interface)
            .build()
    })
}

type Arguments<'v> = SmallMap<String, Value<'v>>;

fn list_of(names: &[&str]) -> String {
    names
        .iter()
        .map(|n| format!("`{n}`"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Checks the names of keyword arguments and builds the struct. A missing
/// optional argument becomes `None`, so that every struct of one kind has
/// the same fields.
fn construct<'v>(
    heap: Heap<'v>,
    function: &str,
    given: &Arguments<'v>,
    required: &[&str],
    optional: &[&str],
) -> starlark::Result<Value<'v>> {
    for name in given.keys() {
        if !required.contains(&name.as_str()) && !optional.contains(&name.as_str()) {
            let all: Vec<&str> = required.iter().chain(optional).copied().collect();
            return ScriptFault::err(format!(
                "{function}() has no argument `{name}`; its arguments are {}",
                list_of(&all)
            ));
        }
    }
    let missing: Vec<&str> = required
        .iter()
        .copied()
        .filter(|name| !given.contains_key(*name))
        .collect();
    if !missing.is_empty() {
        return ScriptFault::err(format!("{function}() needs {}", list_of(&missing)));
    }
    let mut fields: Vec<(String, Value<'v>)> = vec![(KIND.to_owned(), heap.alloc(function))];
    for name in required.iter().chain(optional) {
        let value = given.get(*name).copied().unwrap_or_else(Value::new_none);
        fields.push(((*name).to_owned(), value));
    }
    Ok(heap.alloc(AllocStruct(fields)))
}

fn want<'v>(
    function: &str,
    given: &Arguments<'v>,
    name: &str,
    what: &str,
    fits: impl Fn(Value<'v>) -> bool,
) -> starlark::Result<()> {
    match given.get(name) {
        Some(value) if !fits(*value) => ScriptFault::err(format!(
            "{function}(): `{name}` must be {what}, not {} of type {}",
            value.to_repr(),
            value.get_type()
        )),
        _ => Ok(()),
    }
}

/// Whether the value is a list of what `step(...)` makes, or None.
fn is_steps(value: Value<'_>) -> bool {
    value.is_none()
        || ListRef::from_value(value)
            .is_some_and(|list| list.iter().all(|v| kind_of(v).as_deref() == Some("step")))
}

/// Whether the value is a list of texts, or None.
fn is_texts(value: Value<'_>) -> bool {
    value.is_none()
        || ListRef::from_value(value).is_some_and(|list| list.iter().all(|v| is_text(v)))
}

/// Marks the unstable arguments of a plan that are given and not None.
fn mark_given(kwargs: &SmallMap<String, Value<'_>>, parts: &[(&str, &str)]) {
    for (name, part) in parts {
        if kwargs.get(*name).is_some_and(|v| !v.is_none()) {
            Host::current().mark_unstable(part);
        }
    }
}

fn is_text(value: Value<'_>) -> bool {
    value.unpack_str().is_some()
}

fn is_text_or_none(value: Value<'_>) -> bool {
    value.is_none() || is_text(value)
}

fn is_int(value: Value<'_>) -> bool {
    value.get_type() == "int"
}

fn kind_of(value: Value<'_>) -> Option<String> {
    let fields = starlark::values::structs::StructRef::from_value(value)?;
    fields
        .iter()
        .find(|(name, _)| name.as_str() == KIND)
        .and_then(|(_, kind)| kind.unpack_str().map(str::to_owned))
}

#[starlark_module]
fn interface(builder: &mut GlobalsBuilder) {
    /// Declares the type. Called exactly once, when the definition is
    /// loaded.
    fn content_type<'v>(
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<NoneType> {
        let host = Host::current();
        if host.phase() != Phase::Load {
            return ScriptFault::err(
                "content_type() is called once, at the top of the definition, not from a function",
            );
        }
        let declared = construct(
            eval.heap(),
            "content_type",
            &kwargs,
            &["name", "api_version", "definition_version", "kind"],
            &["slot_unit", "settings"],
        )?;
        want("content_type", &kwargs, "name", "a string", is_text)?;
        want("content_type", &kwargs, "api_version", "an integer", is_int)?;
        want(
            "content_type",
            &kwargs,
            "definition_version",
            "a string",
            is_text,
        )?;
        want("content_type", &kwargs, "kind", "a string", is_text)?;
        want(
            "content_type",
            &kwargs,
            "slot_unit",
            "a string",
            is_text_or_none,
        )?;
        want(
            "content_type",
            &kwargs,
            "settings",
            "a dict of name to setting(...)",
            |v| v.is_none() || DictRef::from_value(v).is_some(),
        )?;
        let json = value_to_json(declared)
            .map_err(|e| ScriptFault(format!("content_type(): an argument {e}")))?;
        if !host.declare(json) {
            return ScriptFault::err("content_type() is called twice; a file defines one type");
        }
        Ok(NoneType)
    }

    /// Declares one type setting, read from `[runtime]`.
    fn setting<'v>(
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        heap: Heap<'v>,
    ) -> starlark::Result<Value<'v>> {
        want("setting", &kwargs, "type", "a string", is_text)?;
        let kind = kwargs.get("type").and_then(|v| v.unpack_str());
        match kind {
            Some("int") => {
                Host::current().mark_unstable("setting(type = \"int\")");
                want("setting", &kwargs, "default", "an integer or None", |v| {
                    v.is_none() || is_int(v)
                })?;
            }
            Some("bool") => {
                Host::current().mark_unstable("setting(type = \"bool\")");
                want("setting", &kwargs, "default", "True, False or None", |v| {
                    v.is_none() || v.unpack_bool().is_some()
                })?;
            }
            _ => want(
                "setting",
                &kwargs,
                "default",
                "a string or None",
                is_text_or_none,
            )?,
        }
        want("setting", &kwargs, "doc", "a string", is_text_or_none)?;
        if kwargs.contains_key("allow_empty") {
            Host::current().mark_unstable("setting(allow_empty = ...)");
            want("setting", &kwargs, "allow_empty", "True or False", |v| {
                v.unpack_bool().is_some()
            })?;
        }
        construct(
            heap,
            "setting",
            &kwargs,
            &["type", "default"],
            &["doc", "allow_empty"],
        )
    }

    /// Returned by `detect` when the type fits.
    fn r#match<'v>(
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        heap: Heap<'v>,
    ) -> starlark::Result<Value<'v>> {
        want("match", &kwargs, "reason", "a string", is_text)?;
        want("match", &kwargs, "priority", "an integer", is_int)?;
        let mut kwargs = kwargs;
        if !kwargs.contains_key("priority") {
            kwargs.insert("priority".to_owned(), heap.alloc(0));
        }
        construct(heap, "match", &kwargs, &["reason", "priority"], &[])
    }

    /// Ends `plan` with an error shown to the publisher.
    fn fail<'v>(
        #[starlark(require = pos)] code: Value<'v>,
        #[starlark(require = pos)] message: Value<'v>,
    ) -> starlark::Result<NoneType> {
        let host = Host::current();
        let (Some(code), Some(message)) = (code.unpack_str(), message.unpack_str()) else {
            return ScriptFault::err("fail(code, message) takes two strings");
        };
        if host.phase() != Phase::Plan {
            return ScriptFault::err(format!(
                "fail() is only allowed in plan; it was called with `{code}`: {message}"
            ));
        }
        host.fail(code, message);
        ScriptFault::err(format!("{code}: {message}"))
    }

    /// The plan of a service: what `plan` returns.
    fn service_plan<'v>(
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        heap: Heap<'v>,
    ) -> starlark::Result<Value<'v>> {
        for (name, kinds) in [
            (
                "environment",
                &[
                    "python_uv",
                    "r_renv",
                    "rust_cargo",
                    "prebuilt_binary",
                    "elixir_mix",
                ][..],
            ),
            ("launch", &["launch"][..]),
            ("readiness", &["http_get"][..]),
            ("routing", &["routing"][..]),
            ("defaults", &["capacity"][..]),
            ("health", &["http_get"][..]),
            ("warmup", &["http_get"][..]),
        ] {
            let Some(value) = kwargs.get(name) else {
                continue;
            };
            if ["defaults", "health", "warmup"].contains(&name) && value.is_none() {
                continue;
            }
            let kind = kind_of(*value);
            if !kind.as_deref().is_some_and(|k| kinds.contains(&k)) {
                let made_by: Vec<String> = kinds.iter().map(|k| format!("{k}(...)")).collect();
                return ScriptFault::err(format!(
                    "service_plan(): `{name}` must be made by {}, not {} of type {}",
                    made_by.join(" or "),
                    value.to_repr(),
                    value.get_type()
                ));
            }
        }
        want(
            "service_plan",
            &kwargs,
            "build",
            "a list of step(...)",
            is_steps,
        )?;
        want(
            "service_plan",
            &kwargs,
            "before_start",
            "a list of strings",
            is_texts,
        )?;
        mark_given(
            &kwargs,
            &[
                ("health", "health = http_get(...)"),
                ("warmup", "warmup = http_get(...)"),
                ("build", "build = [step(...)]"),
            ],
        );
        construct(
            heap,
            "service_plan",
            &kwargs,
            &["environment", "launch", "readiness", "routing"],
            &["defaults", "health", "warmup", "build", "before_start"],
        )
    }

    /// A Python environment restored by uv.
    fn python_uv<'v>(
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        heap: Heap<'v>,
    ) -> starlark::Result<Value<'v>> {
        want("python_uv", &kwargs, "lockfile", "a string", is_text)?;
        want(
            "python_uv",
            &kwargs,
            "python",
            "a version constraint or None",
            is_text_or_none,
        )?;
        construct(heap, "python_uv", &kwargs, &["lockfile"], &["python"])
    }

    /// An R library restored by renv.
    fn r_renv<'v>(
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        heap: Heap<'v>,
    ) -> starlark::Result<Value<'v>> {
        want("r_renv", &kwargs, "lockfile", "a string", is_text)?;
        want("r_renv", &kwargs, "r", "a version or None", is_text_or_none)?;
        construct(heap, "r_renv", &kwargs, &["lockfile"], &["r"])
    }

    /// A Rust program built by Cargo from the bundle's `Cargo.lock`. Takes
    /// keyword arguments only; `bin` is required. `features` is a text of
    /// names separated by commas.
    fn rust_cargo<'v>(
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        heap: Heap<'v>,
    ) -> starlark::Result<Value<'v>> {
        want("rust_cargo", &kwargs, "bin", "a string", is_text)?;
        want("rust_cargo", &kwargs, "lockfile", "a string", is_text)?;
        for name in ["package", "rust", "vendor"] {
            want(
                "rust_cargo",
                &kwargs,
                name,
                "a string or None",
                is_text_or_none,
            )?;
        }
        want("rust_cargo", &kwargs, "features", "a string", is_text)?;
        want("rust_cargo", &kwargs, "profile", "a string", is_text)?;
        want(
            "rust_cargo",
            &kwargs,
            "default_features",
            "True or False",
            |v| v.unpack_bool().is_some(),
        )?;
        construct(
            heap,
            "rust_cargo",
            &kwargs,
            &["bin"],
            &[
                "lockfile",
                "package",
                "features",
                "default_features",
                "profile",
                "rust",
                "vendor",
            ],
        )
    }

    /// A finished program of the bundle, which the Hub checks and copies
    /// and does not build. Takes keyword arguments only.
    fn prebuilt_binary<'v>(
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        heap: Heap<'v>,
    ) -> starlark::Result<Value<'v>> {
        want("prebuilt_binary", &kwargs, "path", "a string", is_text)?;
        construct(heap, "prebuilt_binary", &kwargs, &["path"], &[])
    }

    /// The release of an Elixir project, built by Mix from the bundle's
    /// `mix.lock`. Takes keyword arguments only, and none is required.
    /// `tool_versions` is the version that `.tool-versions` gives for
    /// `elixir`, not the file.
    fn elixir_mix<'v>(
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        heap: Heap<'v>,
    ) -> starlark::Result<Value<'v>> {
        want("elixir_mix", &kwargs, "lockfile", "a string", is_text)?;
        let optional = ["elixir", "tool_versions", "release", "assets"];
        for name in optional {
            want(
                "elixir_mix",
                &kwargs,
                name,
                "a string or None",
                is_text_or_none,
            )?;
        }
        let [elixir, tool_versions, release, assets] = optional;
        construct(
            heap,
            "elixir_mix",
            &kwargs,
            &[],
            &["lockfile", elixir, tool_versions, release, assets],
        )
    }

    /// How an instance is started.
    fn launch<'v>(
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        heap: Heap<'v>,
    ) -> starlark::Result<Value<'v>> {
        want("launch", &kwargs, "command", "a list of strings", |v| {
            ListRef::from_value(v).is_some_and(|list| list.iter().all(is_text))
        })?;
        want("launch", &kwargs, "listen", "unix_socket()", |v| {
            kind_of(v).as_deref() == Some("unix_socket")
        })?;
        want(
            "launch",
            &kwargs,
            "env",
            "a dict of strings to strings",
            |v| {
                v.is_none()
                    || DictRef::from_value(v)
                        .is_some_and(|dict| dict.iter().all(|(k, v)| is_text(k) && is_text(v)))
            },
        )?;
        want("launch", &kwargs, "workdir", "a string", is_text_or_none)?;
        construct(
            heap,
            "launch",
            &kwargs,
            &["command", "listen"],
            &["env", "workdir"],
        )
    }

    /// The instance listens on the Unix socket the Hub names.
    fn unix_socket<'v>(heap: Heap<'v>) -> starlark::Result<Value<'v>> {
        construct(heap, "unix_socket", &SmallMap::new(), &[], &[])
    }

    /// A check: a GET request and the statuses that pass it. As
    /// `readiness` it is repeated until a status fits; as `health` it is
    /// repeated while the instance is ready; as `warmup` it is sent once,
    /// and needs no `interval`.
    fn http_get<'v>(
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        heap: Heap<'v>,
    ) -> starlark::Result<Value<'v>> {
        want("http_get", &kwargs, "path", "a string", is_text)?;
        want(
            "http_get",
            &kwargs,
            "expect_status",
            "a list of integers",
            |v| ListRef::from_value(v).is_some_and(|list| list.iter().all(is_int)),
        )?;
        want(
            "http_get",
            &kwargs,
            "interval",
            "a duration such as \"500ms\"",
            is_text_or_none,
        )?;
        want(
            "http_get",
            &kwargs,
            "timeout",
            "a duration such as \"2s\", or None",
            is_text_or_none,
        )?;
        construct(
            heap,
            "http_get",
            &kwargs,
            &["path", "expect_status"],
            &["interval", "timeout"],
        )
    }

    /// What the proxy must support for the type.
    fn routing<'v>(
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        heap: Heap<'v>,
    ) -> starlark::Result<Value<'v>> {
        for name in ["websocket", "strip_prefix", "path_prefix"] {
            want("routing", &kwargs, name, "True or False", |v| {
                v.unpack_bool().is_some()
            })?;
        }
        want(
            "routing",
            &kwargs,
            "base_path_header",
            "a header name or None",
            is_text_or_none,
        )?;
        mark_given(
            &kwargs,
            &[("base_path_header", "routing(base_path_header = ...)")],
        );
        construct(
            heap,
            "routing",
            &kwargs,
            &["websocket"],
            &["strip_prefix", "path_prefix", "base_path_header"],
        )
    }

    /// What `plan` returns for a job: how one run is started and what
    /// becomes of what it writes.
    fn job_plan<'v>(
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        heap: Heap<'v>,
    ) -> starlark::Result<Value<'v>> {
        for (name, kinds, optional) in [
            (
                "environment",
                &[
                    "python_uv",
                    "r_renv",
                    "rust_cargo",
                    "prebuilt_binary",
                    "elixir_mix",
                    "no_environment",
                ][..],
                false,
            ),
            ("run", &["run"][..], false),
            ("outputs", &["outputs"][..], true),
            ("defaults", &["capacity"][..], true),
        ] {
            let Some(value) = kwargs.get(name) else {
                continue;
            };
            if optional && value.is_none() {
                continue;
            }
            let kind = kind_of(*value);
            if !kind.as_deref().is_some_and(|k| kinds.contains(&k)) {
                let made_by: Vec<String> = kinds.iter().map(|k| format!("{k}(...)")).collect();
                return ScriptFault::err(format!(
                    "job_plan(): `{name}` must be made by {}, not {} of type {}",
                    made_by.join(" or "),
                    value.to_repr(),
                    value.get_type()
                ));
            }
        }
        want("job_plan", &kwargs, "run_on_deploy", "True or False", |v| {
            v.is_none() || v.unpack_bool().is_some()
        })?;
        want(
            "job_plan",
            &kwargs,
            "params",
            "params_env(), params_file() or None",
            |v| v.is_none() || matches!(kind_of(v).as_deref(), Some("params_env" | "params_file")),
        )?;
        want(
            "job_plan",
            &kwargs,
            "build",
            "a list of step(...)",
            is_steps,
        )?;
        mark_given(&kwargs, &[("build", "build = [step(...)]")]);
        construct(
            heap,
            "job_plan",
            &kwargs,
            &["environment", "run"],
            &["outputs", "run_on_deploy", "defaults", "build", "params"],
        )
    }

    /// Runs get one variable per declared parameter,
    /// `OPENSEAT_PARAM_<name>`.
    fn params_env<'v>(heap: Heap<'v>) -> starlark::Result<Value<'v>> {
        construct(heap, "params_env", &SmallMap::new(), &[], &[])
    }

    /// Runs get the values in a JSON file at the top of their working
    /// copy, whose path replaces `{params}`. Needs `workdir = "copy"`.
    fn params_file<'v>(heap: Heap<'v>) -> starlark::Result<Value<'v>> {
        construct(heap, "params_file", &SmallMap::new(), &[], &[])
    }

    /// A job that needs no restored environment.
    fn no_environment<'v>(heap: Heap<'v>) -> starlark::Result<Value<'v>> {
        construct(heap, "no_environment", &SmallMap::new(), &[], &[])
    }

    /// How one run is started. `workdir` is `"bundle"` (read-only, the
    /// default) or `"copy"` (a writable copy of the bundle for the run).
    /// `loopback` gives the run a loopback interface of its own; it is an
    /// unstable part of the interface.
    fn run<'v>(
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        heap: Heap<'v>,
    ) -> starlark::Result<Value<'v>> {
        want("run", &kwargs, "command", "a list of strings", |v| {
            ListRef::from_value(v).is_some_and(|list| list.iter().all(is_text))
        })?;
        want("run", &kwargs, "env", "a dict of strings to strings", |v| {
            v.is_none()
                || DictRef::from_value(v)
                    .is_some_and(|dict| dict.iter().all(|(k, v)| is_text(k) && is_text(v)))
        })?;
        want(
            "run",
            &kwargs,
            "workdir",
            "\"bundle\" or \"copy\"",
            is_text_or_none,
        )?;
        want("run", &kwargs, "loopback", "True or False", |v| {
            v.is_none() || v.unpack_bool().is_some()
        })?;
        if kwargs.get("loopback").is_some_and(|v| !v.is_none()) {
            Host::current().mark_unstable("run(loopback = ...)");
        }
        construct(
            heap,
            "run",
            &kwargs,
            &["command"],
            &["env", "workdir", "loopback"],
        )
    }

    /// One extra command of the environment's build, run in the build
    /// sandbox after the environment is restored. An unstable part of the
    /// interface.
    fn step<'v>(
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        heap: Heap<'v>,
    ) -> starlark::Result<Value<'v>> {
        want("step", &kwargs, "command", "a list of strings", |v| {
            ListRef::from_value(v).is_some_and(|list| list.iter().all(is_text))
        })?;
        want(
            "step",
            &kwargs,
            "env",
            "a dict of strings to strings",
            |v| {
                v.is_none()
                    || DictRef::from_value(v)
                        .is_some_and(|dict| dict.iter().all(|(k, v)| is_text(k) && is_text(v)))
            },
        )?;
        Host::current().mark_unstable("build = [step(...)]");
        construct(heap, "step", &kwargs, &["command"], &["env"])
    }

    /// That what a run writes to `{output}` is published. `index` names
    /// the file a directory path serves.
    fn outputs<'v>(
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        heap: Heap<'v>,
    ) -> starlark::Result<Value<'v>> {
        want("outputs", &kwargs, "index", "a string", is_text_or_none)?;
        construct(heap, "outputs", &kwargs, &[], &["index"])
    }

    /// The type's defaults for `[capacity]` and `[session]` settings.
    fn capacity<'v>(
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        heap: Heap<'v>,
    ) -> starlark::Result<Value<'v>> {
        let all: Vec<&str> = CAPACITY_SETTINGS
            .iter()
            .chain(SESSION_SETTINGS)
            .copied()
            .collect();
        for (name, value) in kwargs.iter() {
            if all.contains(&name.as_str()) && !is_text(*value) && !is_int(*value) {
                return ScriptFault::err(format!(
                    "capacity(): `{name}` must be a number or a string, not {} of type {}",
                    value.to_repr(),
                    value.get_type()
                ));
            }
        }
        construct(heap, "capacity", &kwargs, &[], &all)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_names_a_definition_can_use_are_exactly_these() {
        // A new name here is a new ability of every definition. It must be
        // looked at before it is added to this list: nothing a definition
        // can call may read a file, the network, the clock, random numbers
        // or the environment, or write anything.
        let mut names: Vec<String> = globals().names().map(|n| n.as_str().to_owned()).collect();
        names.sort();
        let expected = [
            "False",
            "None",
            "True",
            "abs",
            "all",
            "any",
            "bool",
            "bytes",
            "capacity",
            "chr",
            "content_type",
            "dict",
            "dir",
            "elixir_mix",
            "enumerate",
            "fail",
            "float",
            "getattr",
            "hasattr",
            "hash",
            "http_get",
            "int",
            "job_plan",
            "launch",
            "len",
            "list",
            "match",
            "max",
            "min",
            "no_environment",
            "ord",
            "outputs",
            "params_env",
            "params_file",
            "prebuilt_binary",
            "python_uv",
            "r_renv",
            "range",
            "repr",
            "reversed",
            "routing",
            "run",
            "rust_cargo",
            "service_plan",
            "setting",
            "sorted",
            "step",
            "str",
            "struct",
            "tuple",
            "type",
            "unix_socket",
            "zip",
        ];
        assert_eq!(names, expected);
    }

    #[test]
    fn every_setting_a_type_may_default_is_a_setting_of_a_space() {
        use openseat_types::settings::{CapacitySettings, SessionSettings};
        use serde::Deserialize;
        // The lists follow the fields of the settings types: a name that
        // is not a field is refused there.
        for name in CAPACITY_SETTINGS {
            let object = serde_json::json!({ *name: null });
            CapacitySettings::deserialize(object).unwrap_or_else(|e| panic!("{name}: {e}"));
        }
        for name in SESSION_SETTINGS {
            let object = serde_json::json!({ *name: null });
            SessionSettings::deserialize(object).unwrap_or_else(|e| panic!("{name}: {e}"));
        }
        let all = serde_json::to_value(CapacitySettings {
            min_instances: Some(1),
            max_instances: Some(1),
            slots_per_instance: Some(1),
            spare_slots: Some(1),
            startup_timeout: "1s".parse().ok(),
            idle_timeout: "1s".parse().ok(),
            drain_timeout: "1s".parse().ok(),
            wait_limit: Some(1),
            wait_timeout: "1s".parse().ok(),
            request_timeout: "1s".parse().ok(),
            health_failures: Some(1),
            stop_grace: "1s".parse().ok(),
            max_lifetime: "1s".parse().ok(),
            assignment: Some(openseat_types::settings::Assignment::Pack),
            nodes: Some(openseat_types::settings::Nodes::Any),
        })
        .unwrap();
        let mut fields: Vec<&str> = all
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        let mut listed = CAPACITY_SETTINGS.to_vec();
        fields.sort_unstable();
        listed.sort_unstable();
        assert_eq!(fields, listed);
    }
}
