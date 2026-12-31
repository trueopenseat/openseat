//! From what a script returned, copied out as JSON, to the types of
//! `openseat-types`. Everything a definition could get wrong is caught
//! here, in the plan phase of a deployment, and not at a later start.

use crate::builtins::{CAPACITY_SETTINGS, KIND, SESSION_SETTINGS};
use crate::engine::Listing;
use openseat_types::plan::{
    EnvironmentPlan, JobMark, JobPlan, LaunchPlan, Listen, OutputsPlan, PLAN_VERSION,
    ParamDelivery, Plan, PlanStep, Readiness, Routing, RunPlan, SlotUnit, VersionPlan, Warmup,
    Workdir,
};
use openseat_types::project::RuntimeTable;
use openseat_types::settings::{CapacitySettings, SessionSettings, SpaceSettings};
use openseat_types::units::Duration;
use openseat_types::{Error, ErrorCode};
use serde::{Deserialize, Serialize};
use serde_json::Value as Json;
use std::collections::BTreeMap;

/// The interface version this release evaluates.
pub const API_VERSION: u32 = 1;

type Object = serde_json::Map<String, Json>;

/// The kind of value a type setting holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SettingType {
    /// Any text without control characters or braces.
    String,
    /// A version: one to three numbers with dots, such as `3.13`.
    Version,
    /// A relative path inside the bundle, of letters, digits and `._-/`.
    Path,
    /// A whole number, written as text in `[runtime]`. The definition
    /// gets an integer. Unstable part of the interface.
    Int,
    /// `true` or `false`, written as text in `[runtime]`. The definition
    /// gets a boolean. Unstable part of the interface.
    Bool,
}

impl SettingType {
    pub const fn as_str(self) -> &'static str {
        match self {
            SettingType::String => "string",
            SettingType::Version => "version",
            SettingType::Path => "path",
            SettingType::Int => "int",
            SettingType::Bool => "bool",
        }
    }

    /// The value a definition gets for the text `value`, which this type
    /// does not refuse.
    fn value(self, value: &str) -> Json {
        match self {
            SettingType::Int => value
                .parse::<i64>()
                .map_or_else(|_| Json::String(value.to_owned()), Json::from),
            SettingType::Bool => Json::Bool(value == "true"),
            _ => Json::String(value.to_owned()),
        }
    }

    /// Why `value` is not a value of this type, or `None` if it is one.
    fn refuses(self, value: &str) -> Option<&'static str> {
        match self {
            SettingType::Int => {
                let digits = value.strip_prefix('-').unwrap_or(value);
                if digits.is_empty()
                    || digits.len() > 15
                    || !digits.bytes().all(|b| b.is_ascii_digit())
                {
                    Some("must be a whole number of at most 15 digits, such as `4`")
                } else {
                    None
                }
            }
            SettingType::Bool => {
                if value == "true" || value == "false" {
                    None
                } else {
                    Some("must be `true` or `false`")
                }
            }
            SettingType::String => {
                if value.is_empty() {
                    Some("must not be empty")
                } else if value.len() > 1024 {
                    Some("must not be longer than 1024 bytes")
                } else if value.chars().any(char::is_control) {
                    Some("must not contain control characters")
                } else if value.contains(['{', '}']) {
                    // The value becomes part of a launch command, where
                    // braces mark placeholders.
                    Some("must not contain `{` or `}`")
                } else {
                    None
                }
            }
            SettingType::Version => {
                let parts: Vec<&str> = value.split('.').collect();
                let numbers = parts.iter().all(|p| {
                    !p.is_empty() && p.len() <= 4 && p.bytes().all(|b| b.is_ascii_digit())
                });
                if numbers && parts.len() <= 3 {
                    None
                } else {
                    Some("must be a version such as `3.13`")
                }
            }
            SettingType::Path => {
                if value == "." {
                    return None;
                }
                let allowed = |c: char| c.is_ascii_alphanumeric() || "._-/".contains(c);
                if value.is_empty() || value.len() > 1024 || !value.chars().all(allowed) {
                    Some("must be a path of letters, digits and `._-/`")
                } else if value
                    .split('/')
                    .any(|part| part.is_empty() || part == "." || part == "..")
                {
                    Some("must be a relative path inside the bundle, without `..`")
                } else {
                    None
                }
            }
        }
    }
}

/// One declared type setting.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SettingInfo {
    pub name: String,
    #[serde(rename = "type")]
    pub kind: SettingType,
    /// The value used where `[runtime]` gives none. `None`: the setting is
    /// then unset, and the definition decides.
    pub default: Option<String>,
    pub doc: Option<String>,
    /// Whether `[runtime]` may set the text to nothing, which a `string`
    /// otherwise refuses. Unstable part of the interface.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub allow_empty: bool,
}

impl SettingInfo {
    /// Why `value` is not a value of this setting, or `None` if it is one.
    fn refuses(&self, value: &str) -> Option<&'static str> {
        if self.allow_empty && value.is_empty() {
            return None;
        }
        self.kind.refuses(value)
    }
}

/// What `content_type(...)` declared.
/// What a type's spaces are.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TypeKind {
    Service,
    Job,
}

impl TypeKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            TypeKind::Service => "service",
            TypeKind::Job => "job",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Declaration {
    pub name: String,
    pub api_version: u32,
    pub definition_version: String,
    pub kind: TypeKind,
    /// Set for a service, absent for a job.
    pub slot_unit: Option<SlotUnit>,
    /// Sorted by name.
    pub settings: Vec<SettingInfo>,
}

fn text<'a>(object: &'a Object, function: &str, name: &str) -> Result<&'a str, String> {
    object
        .get(name)
        .and_then(Json::as_str)
        .ok_or_else(|| format!("{function}(): `{name}` must be a string"))
}

fn optional_text<'a>(
    object: &'a Object,
    function: &str,
    name: &str,
) -> Result<Option<&'a str>, String> {
    match object.get(name) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::String(s)) => Ok(Some(s)),
        Some(_) => Err(format!("{function}(): `{name}` must be a string or None")),
    }
}

/// The object a constructor made, or an error naming what was expected.
fn made_by<'a>(
    value: Option<&'a Json>,
    kinds: &[&str],
    argument: &str,
) -> Result<&'a Object, String> {
    let object = value.and_then(Json::as_object);
    let kind = object.and_then(|o| o.get(KIND)).and_then(Json::as_str);
    match (object, kind) {
        (Some(object), Some(kind)) if kinds.contains(&kind) => Ok(object),
        _ => {
            let made: Vec<String> = kinds.iter().map(|k| format!("{k}(...)")).collect();
            Err(format!(
                "`{argument}` must be made by {}",
                made.join(" or ")
            ))
        }
    }
}

fn is_name(name: &str, extra: char) -> bool {
    let mut chars = name.chars();
    name.len() <= 64
        && chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == extra)
}

impl Declaration {
    /// Checks the arguments of `content_type(...)`.
    pub fn from_json(value: &Json) -> Result<Declaration, String> {
        let object = made_by(Some(value), &["content_type"], "declaration")?;
        let name = text(object, "content_type", "name")?;
        if !is_name(name, '-') {
            return Err(format!(
                "content_type(): the name `{name}` must start with a lower-case letter and hold only lower-case letters, digits and `-`"
            ));
        }
        let api_version = object.get("api_version").and_then(Json::as_u64);
        if api_version != Some(u64::from(API_VERSION)) {
            return Err(format!(
                "content_type(): `api_version` is {}; this server supports api_version = {API_VERSION}",
                object.get("api_version").unwrap_or(&Json::Null)
            ));
        }
        let definition_version = text(object, "content_type", "definition_version")?;
        if definition_version.is_empty()
            || definition_version.len() > 64
            || !definition_version
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || ".-+".contains(c))
        {
            return Err(format!(
                "content_type(): `definition_version` is `{definition_version}`; write a version such as `1.0.0`"
            ));
        }
        let kind = match text(object, "content_type", "kind")? {
            "service" => TypeKind::Service,
            "job" => TypeKind::Job,
            other => {
                return Err(format!(
                    "content_type(): `kind` is `{other}`; it must be `service` or `job`"
                ));
            }
        };
        let slot_unit = match (kind, optional_text(object, "content_type", "slot_unit")?) {
            (TypeKind::Service, Some("session")) => Some(SlotUnit::Session),
            (TypeKind::Service, Some("request")) => Some(SlotUnit::Request),
            (TypeKind::Service, Some(other)) => {
                return Err(format!(
                    "content_type(): `slot_unit` is `{other}`; it must be `session` or `request`"
                ));
            }
            (TypeKind::Service, None) => {
                return Err("content_type(): `slot_unit` must be a string".to_owned());
            }
            (TypeKind::Job, None) => None,
            (TypeKind::Job, Some(_)) => {
                return Err(
                    "content_type(): a type of kind `job` has no `slot_unit`: a run serves no \
                     requests"
                        .to_owned(),
                );
            }
        };
        let mut settings = Vec::new();
        match object.get("settings") {
            None | Some(Json::Null) => {}
            Some(Json::Object(declared)) => {
                for (setting_name, setting) in declared {
                    settings.push(Self::setting(setting_name, setting)?);
                }
            }
            Some(_) => {
                return Err("content_type(): `settings` must be a dict".to_owned());
            }
        }
        settings.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(Declaration {
            name: name.to_owned(),
            api_version: API_VERSION,
            definition_version: definition_version.to_owned(),
            kind,
            slot_unit,
            settings,
        })
    }

    fn setting(name: &str, value: &Json) -> Result<SettingInfo, String> {
        if !is_name(name, '_') {
            return Err(format!(
                "the setting name `{name}` must start with a lower-case letter and hold only lower-case letters, digits and `_`"
            ));
        }
        let object = made_by(Some(value), &["setting"], name)
            .map_err(|_| format!("the setting `{name}` must be made by setting(...)"))?;
        let kind = match text(object, "setting", "type")? {
            "string" => SettingType::String,
            "version" => SettingType::Version,
            "path" => SettingType::Path,
            "int" => SettingType::Int,
            "bool" => SettingType::Bool,
            other => {
                return Err(format!(
                    "the setting `{name}` has type `{other}`; the types are `string`, `version`, `path`, `int` and `bool`"
                ));
            }
        };
        // The default of an `int` or a `bool` is written as a value of
        // that kind; it is kept as the text `[runtime]` would hold.
        let written = match (kind, object.get("default")) {
            (SettingType::Int, Some(Json::Number(n))) => Some(n.to_string()),
            (SettingType::Bool, Some(Json::Bool(b))) => Some(b.to_string()),
            (SettingType::Int | SettingType::Bool, None | Some(Json::Null)) => None,
            (SettingType::Int | SettingType::Bool, Some(_)) => {
                return Err(format!(
                    "the default of the setting `{name}` must be of the setting's type, or None"
                ));
            }
            _ => optional_text(object, "setting", "default")?.map(str::to_owned),
        };
        let allow_empty = object.get("allow_empty") == Some(&Json::Bool(true));
        if allow_empty && kind != SettingType::String {
            return Err(format!(
                "the setting `{name}` cannot have `allow_empty`: only a `string` may be empty"
            ));
        }
        let doc = optional_text(object, "setting", "doc")?;
        let setting = SettingInfo {
            name: name.to_owned(),
            kind,
            default: written,
            doc: doc.map(str::to_owned),
            allow_empty,
        };
        if let Some(reason) = setting.default.as_deref().and_then(|d| setting.refuses(d)) {
            return Err(format!("the default of the setting `{name}` {reason}"));
        }
        Ok(setting)
    }

    /// The type settings of a project: `[runtime]` checked against what the
    /// type declares, with defaults for what is not set. Each value is a
    /// text or null.
    pub fn resolve_settings(&self, runtime: &RuntimeTable) -> Result<Object, Error> {
        let invalid = |message: String| Error::new(ErrorCode::PlanInvalidProjectFile, message);
        for name in runtime.keys() {
            if !self.settings.iter().any(|s| &s.name == name) {
                let known = if self.settings.is_empty() {
                    "it has no settings".to_owned()
                } else {
                    let names: Vec<String> = self
                        .settings
                        .iter()
                        .map(|s| format!("`{}`", s.name))
                        .collect();
                    format!("its settings are {}", names.join(", "))
                };
                return Err(invalid(format!(
                    "`[runtime] {name}` is not a setting of the content type `{}`; {known}",
                    self.name
                )));
            }
        }
        let mut resolved = Object::new();
        for setting in &self.settings {
            let value = match runtime.get(&setting.name) {
                Some(value) => {
                    if let Some(reason) = setting.refuses(value) {
                        return Err(invalid(format!(
                            "`[runtime] {} = \"{}\"` {reason}",
                            setting.name,
                            value.escape_default()
                        )));
                    }
                    setting.kind.value(value)
                }
                None => setting
                    .default
                    .as_deref()
                    .map_or(Json::Null, |d| setting.kind.value(d)),
            };
            resolved.insert(setting.name.clone(), value);
        }
        Ok(resolved)
    }
}

/// What `detect` returned: a reason and a priority, or nothing.
pub(crate) fn match_from(value: &Json) -> Result<Option<(String, i32)>, String> {
    if value.is_null() {
        return Ok(None);
    }
    let object = made_by(Some(value), &["match"], "result")
        .map_err(|_| "`detect` must return match(...) or None".to_owned())?;
    let reason = text(object, "match", "reason")?;
    if reason.is_empty() || reason.len() > 500 || reason.chars().any(char::is_control) {
        return Err(
            "match(): `reason` must be one line of at most 500 bytes, and not empty".to_owned(),
        );
    }
    let priority = object
        .get("priority")
        .and_then(Json::as_i64)
        .and_then(|p| i32::try_from(p).ok())
        .filter(|p| (-1000..=1000).contains(p))
        .ok_or("match(): `priority` must be an integer between -1000 and 1000")?;
    Ok(Some((reason.to_owned(), priority)))
}

const MAX_ARGUMENTS: usize = 256;
const MAX_ARGUMENT: usize = 4096;

fn launch_text(what: &str, value: &str) -> Result<String, String> {
    if value.len() > MAX_ARGUMENT {
        return Err(format!("{what} is longer than {MAX_ARGUMENT} bytes"));
    }
    if value.contains('\0') {
        return Err(format!("{what} contains a NUL character"));
    }
    Ok(value.to_owned())
}

fn duration(function: &str, name: &str, value: &str) -> Result<Duration, String> {
    value
        .parse::<Duration>()
        .map_err(|e| format!("{function}(): `{name}`: {e}"))
}

/// A Rust or an Elixir environment is built by the Hub alone, and an uploaded
/// program is not built.
pub(crate) fn no_steps_for_programs(
    environment: &EnvironmentPlan,
    steps: usize,
) -> Result<(), String> {
    let why = match environment {
        EnvironmentPlan::PythonUv { .. } | EnvironmentPlan::RRenv { .. } => return Ok(()),
        EnvironmentPlan::RustCargo { .. } => {
            "rust_cargo() takes no build steps; the build is the Hub's"
        }
        EnvironmentPlan::PrebuiltBinary { .. } => {
            "prebuilt_binary() takes no build steps; the program is not built here"
        }
        EnvironmentPlan::ElixirMix { .. } => {
            "elixir_mix() takes no build steps; the build is the Hub's"
        }
    };
    if steps == 0 {
        return Ok(());
    }
    Err(why.to_owned())
}

/// What `prebuilt_binary(...)` made, as a plan. What the Hub finds in the
/// file is not the definition's to say, also not with a struct that was not
/// made by the function.
fn uploaded_program(object: &Object, listing: &Listing) -> Result<EnvironmentPlan, Error> {
    let script = |message: String| Error::new(ErrorCode::PlanScriptError, message);
    if object.contains_key("checked") {
        return Err(script(
            "prebuilt_binary() has no `checked`: the Hub checks the program itself".to_owned(),
        ));
    }
    let path = text(object, "prebuilt_binary", "path").map_err(script)?;
    if let Some(why) = openseat_types::plan::uploaded_path_refused(path) {
        return Err(script(format!(
            "prebuilt_binary(): `path` is `{}`, which {why}",
            path.escape_default()
        )));
    }
    if listing.get(path).is_none() {
        return Err(Error::new(
            ErrorCode::PlanInvalidProjectFile,
            format!(
                "the bundle holds no file `{}`, which is to be the program; a directory such \
                 as `target/` may be left out of an upload, so put the program into another one",
                path.escape_default()
            ),
        ));
    }
    Ok(EnvironmentPlan::PrebuiltBinary {
        path: path.to_owned(),
        checked: None,
    })
}

/// What `rust_cargo(...)` made, as a plan.
fn rust_environment(object: &Object, listing: &Listing) -> Result<EnvironmentPlan, Error> {
    use openseat_types::plan::{RUST_LOCKFILE, rust_name_refused};
    let script = |message: String| Error::new(ErrorCode::PlanScriptError, message);
    let named = |what: &str, value: &str| {
        rust_name_refused(what, value).map_or(Ok(()), |m| Err(script(format!("rust_cargo(): {m}"))))
    };
    let lockfile = optional_text(object, "rust_cargo", "lockfile")
        .map_err(script)?
        .unwrap_or(RUST_LOCKFILE);
    if lockfile != RUST_LOCKFILE {
        return Err(script(format!(
            "rust_cargo(): `lockfile` is `{}`; it must be `{RUST_LOCKFILE}`",
            lockfile.escape_default()
        )));
    }
    let bin = text(object, "rust_cargo", "bin").map_err(script)?;
    named("bin", bin)?;
    let package = optional_text(object, "rust_cargo", "package").map_err(script)?;
    if let Some(package) = package {
        named("package", package)?;
    }
    let mut features = Vec::new();
    let list = optional_text(object, "rust_cargo", "features")
        .map_err(script)?
        .unwrap_or("");
    if !list.trim().is_empty() {
        for feature in list.split(',').map(str::trim) {
            named("features", feature)?;
            features.push(feature.to_owned());
        }
    }
    if features.len() > openseat_types::helper_protocol::MAX_RUST_FEATURES {
        return Err(script(format!(
            "rust_cargo(): more than {} features",
            openseat_types::helper_protocol::MAX_RUST_FEATURES
        )));
    }
    let default_features = match object.get("default_features") {
        None | Some(Json::Null) => true,
        Some(Json::Bool(value)) => *value,
        Some(_) => {
            return Err(script(
                "rust_cargo(): `default_features` must be True or False".to_owned(),
            ));
        }
    };
    let profile = optional_text(object, "rust_cargo", "profile")
        .map_err(script)?
        .unwrap_or("release");
    named("profile", profile)?;
    let rust = optional_text(object, "rust_cargo", "rust").map_err(script)?;
    if let Some(rust) = rust
        && (rust.is_empty()
            || rust.len() > 64
            || !rust
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".<>=~-".contains(&b)))
    {
        return Err(script(format!(
            "rust_cargo(): `rust` is `{}`, which is not a toolchain: use a version, a \
             constraint such as `>=1.85`, `stable`, `beta` or `nightly-YYYY-MM-DD`",
            rust.escape_default()
        )));
    }
    let vendor = optional_text(object, "rust_cargo", "vendor").map_err(script)?;
    if let Some(vendor) = vendor
        && (vendor == "." || SettingType::Path.refuses(vendor).is_some())
    {
        return Err(script(format!(
            "rust_cargo(): `vendor` is `{}`, which is not a plain path inside the bundle",
            vendor.escape_default()
        )));
    }
    if listing.get(RUST_LOCKFILE).is_none() {
        return Err(Error::new(
            ErrorCode::PlanLockfileMissing,
            format!(
                "the bundle has no `{RUST_LOCKFILE}`; add the lockfile to the project and deploy \
                 again"
            ),
        ));
    }
    Ok(EnvironmentPlan::RustCargo {
        lockfile: lockfile.to_owned(),
        package: package.map(str::to_owned),
        bin: bin.to_owned(),
        features,
        default_features,
        profile: profile.to_owned(),
        rust: rust.map(str::to_owned),
        vendor: vendor.map(str::to_owned),
    })
}

/// Whether `text` can be a version or a constraint such as `>=3.11, <3.14`.
fn is_constraint(text: &str) -> bool {
    let allowed = |c: char| c.is_ascii_alphanumeric() || ".*,<>=!~ ".contains(c);
    !text.is_empty() && text.len() <= 64 && text.chars().all(allowed)
}

/// What `elixir_mix(...)` made, as a plan.
fn elixir_environment(object: &Object, listing: &Listing) -> Result<EnvironmentPlan, Error> {
    use openseat_types::plan::{MIX_LOCKFILE, mix_name_refused};
    const FUNCTION: &str = "elixir_mix";
    let script = |message: String| Error::new(ErrorCode::PlanScriptError, message);
    let given = |name: &str| optional_text(object, FUNCTION, name).map_err(script);
    let lockfile = given("lockfile")?.unwrap_or(MIX_LOCKFILE);
    if lockfile != MIX_LOCKFILE {
        return Err(script(format!(
            "elixir_mix(): `lockfile` is `{}`; it must be `{MIX_LOCKFILE}`",
            lockfile.escape_default()
        )));
    }
    let elixir = given("elixir")?;
    if let Some(elixir) = elixir.filter(|text| !is_constraint(text)) {
        return Err(script(format!(
            "elixir_mix(): `elixir` is `{}`, which is not a version",
            elixir.escape_default()
        )));
    }
    // The publisher's text, which the definition took out of the file: one
    // word, which may also be a form that names no release, as `ref:v1.18.2`.
    // Such a one is refused later, with the versions the server lists.
    let tool_versions = given("tool_versions")?;
    let is_word = |text: &&str| {
        let allowed = |b: u8| b.is_ascii_alphanumeric() || b".-_+:/".contains(&b);
        (1..=64).contains(&text.len()) && text.bytes().all(allowed)
    };
    if let Some(version) = tool_versions.filter(|text| !is_word(text)) {
        let shown: String = version.chars().take(64).collect();
        return Err(Error::new(
            ErrorCode::PlanInvalidProjectFile,
            format!(
                "`.tool-versions` gives `{}` for `elixir`, which is not a version: write one \
                 such as `1.18.4` or `1.18.4-otp-27`",
                shown.escape_default()
            ),
        ));
    }
    let release = given("release")?;
    // An empty text is how a project turns the assets off.
    let assets = given("assets")?.filter(|task| !task.is_empty());
    for (what, value) in [("release", release), ("assets", assets)] {
        if let Some(why) = value.and_then(|value| mix_name_refused(what, value)) {
            return Err(script(format!("elixir_mix(): {why}")));
        }
    }
    if listing.get(MIX_LOCKFILE).is_none() {
        return Err(Error::new(
            ErrorCode::PlanLockfileMissing,
            format!(
                "the bundle has no `{MIX_LOCKFILE}`; run `mix deps.get`, add the lockfile to the \
                 project and deploy again"
            ),
        ));
    }
    Ok(EnvironmentPlan::ElixirMix {
        lockfile: lockfile.to_owned(),
        elixir: elixir.map(str::to_owned),
        tool_versions: tool_versions.map(str::to_owned),
        release: release.map(str::to_owned),
        assets: assets.map(str::to_owned),
    })
}

fn environment(object: &Object, listing: &Listing) -> Result<EnvironmentPlan, Error> {
    let script = |message: String| Error::new(ErrorCode::PlanScriptError, message);
    let kind = object.get(KIND).and_then(Json::as_str).unwrap_or_default();
    if kind == "rust_cargo" {
        return rust_environment(object, listing);
    }
    if kind == "elixir_mix" {
        return elixir_environment(object, listing);
    }
    if kind == "prebuilt_binary" {
        return uploaded_program(object, listing);
    }
    let lockfile = text(object, kind, "lockfile").map_err(script)?;
    let accepted: &[&str] = if kind == "python_uv" {
        &["uv.lock", "pylock.toml"]
    } else {
        &["renv.lock"]
    };
    if !accepted.contains(&lockfile) {
        return Err(script(format!(
            "{kind}(): `lockfile` is `{lockfile}`; it must be {}",
            accepted
                .iter()
                .map(|a| format!("`{a}`"))
                .collect::<Vec<_>>()
                .join(" or ")
        )));
    }
    if listing.get(lockfile).is_none() {
        return Err(Error::new(
            ErrorCode::PlanLockfileMissing,
            format!(
                "the bundle has no `{lockfile}`; add the lockfile to the project and deploy again"
            ),
        ));
    }
    let interpreter = if kind == "python_uv" { "python" } else { "r" };
    let version = optional_text(object, kind, interpreter).map_err(script)?;
    if let Some(version) = version {
        let fits = if kind == "python_uv" {
            is_constraint(version)
        } else {
            SettingType::Version.refuses(version).is_none()
        };
        if !fits {
            return Err(script(format!(
                "{kind}(): `{interpreter}` is `{}`, which is not a version",
                version.escape_default()
            )));
        }
    }
    let version = version.map(str::to_owned);
    Ok(if kind == "python_uv" {
        EnvironmentPlan::PythonUv {
            lockfile: lockfile.to_owned(),
            python: version,
        }
    } else {
        EnvironmentPlan::RRenv {
            lockfile: lockfile.to_owned(),
            r: version,
        }
    })
}

fn variables(object: &Object, function: &str) -> Result<BTreeMap<String, String>, String> {
    let mut env = BTreeMap::new();
    match object.get("env") {
        None | Some(Json::Null) => {}
        Some(Json::Object(variables)) => {
            if variables.len() > MAX_ARGUMENTS {
                return Err(format!(
                    "{function}(): `env` has more than {MAX_ARGUMENTS} variables"
                ));
            }
            for (name, value) in variables {
                let mut chars = name.chars();
                let named = chars
                    .next()
                    .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
                    && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
                    && name.len() <= 255;
                if !named {
                    return Err(format!(
                        "{function}(): `{}` is not a name for an environment variable",
                        name.escape_default()
                    ));
                }
                let value = value.as_str().ok_or_else(|| {
                    format!("{function}(): `env` must be a dict of strings to strings")
                })?;
                env.insert(
                    name.clone(),
                    launch_text(&format!("{function}(): the value of `{name}`"), value)?,
                );
            }
        }
        Some(_) => {
            return Err(format!(
                "{function}(): `env` must be a dict of strings to strings"
            ));
        }
    }
    Ok(env)
}

fn command(object: &Object, function: &str) -> Result<Vec<String>, String> {
    let wrong = || format!("{function}(): `command` must be a list of strings");
    let command = object
        .get("command")
        .and_then(Json::as_array)
        .ok_or_else(wrong)?;
    if command.len() > MAX_ARGUMENTS {
        return Err(format!(
            "{function}(): `command` has more than {MAX_ARGUMENTS} arguments"
        ));
    }
    command
        .iter()
        .map(|argument| {
            let argument = argument.as_str().ok_or_else(wrong)?;
            launch_text(&format!("{function}(): an argument of `command`"), argument)
        })
        .collect()
}

fn run(object: &Object) -> Result<RunPlan, String> {
    let workdir = match optional_text(object, "run", "workdir")? {
        None | Some("bundle") => Workdir::Bundle,
        Some("copy") => Workdir::Copy,
        Some(other) => {
            return Err(format!(
                "run(): `workdir` is `{}`; it must be `bundle` or `copy`",
                other.escape_default()
            ));
        }
    };
    let loopback = match object.get("loopback") {
        None | Some(Json::Null) => false,
        Some(Json::Bool(value)) => *value,
        Some(_) => return Err("run(): `loopback` must be True or False".to_owned()),
    };
    Ok(RunPlan {
        command: command(object, "run")?,
        env: variables(object, "run")?,
        workdir,
        loopback,
    })
}

fn job_plan_from(value: &Json, listing: &Listing) -> Result<JobPlan, Error> {
    let script = |message: String| Error::new(ErrorCode::PlanScriptError, message);
    let object = made_by(Some(value), &["job_plan"], "result")
        .map_err(|_| script("`plan` of a job type must return job_plan(...)".to_owned()))?;
    let in_plan = |e: String| script(format!("job_plan(): {e}"));
    let environment_object = made_by(
        object.get("environment"),
        &[
            "python_uv",
            "r_renv",
            "rust_cargo",
            "prebuilt_binary",
            "elixir_mix",
            "no_environment",
        ],
        "environment",
    )
    .map_err(in_plan)?;
    let environment = match environment_object.get(KIND).and_then(Json::as_str) {
        Some("no_environment") => None,
        _ => Some(environment(environment_object, listing)?),
    };
    let run = run(made_by(object.get("run"), &["run"], "run").map_err(in_plan)?).map_err(script)?;
    let outputs = match object.get("outputs") {
        None | Some(Json::Null) => None,
        some => {
            let outputs = made_by(some, &["outputs"], "outputs").map_err(in_plan)?;
            Some(OutputsPlan {
                index: optional_text(outputs, "outputs", "index")
                    .map_err(script)?
                    .map(str::to_owned),
            })
        }
    };
    let run_on_deploy = match object.get("run_on_deploy") {
        None | Some(Json::Null) => false,
        Some(Json::Bool(value)) => *value,
        Some(_) => {
            return Err(script(
                "job_plan(): `run_on_deploy` must be True or False".to_owned(),
            ));
        }
    };
    let defaults = defaults(object.get("defaults")).map_err(script)?;
    let params = match object.get("params") {
        None | Some(Json::Null) => None,
        some => {
            let made = made_by(some, &["params_env", "params_file"], "params").map_err(in_plan)?;
            match made.get(KIND).and_then(Json::as_str) {
                Some("params_file") => Some(ParamDelivery::File),
                _ => Some(ParamDelivery::Env),
            }
        }
    };
    // The Hub writes the file new; a bundle that brings one of that name
    // would put it in the way.
    let file = openseat_types::params::FILE_NAME;
    let in_the_way = listing.files.iter().any(|entry| {
        entry.path == file
            || entry
                .path
                .strip_prefix(file)
                .is_some_and(|rest| rest.starts_with('/'))
    });
    if params == Some(ParamDelivery::File) && in_the_way {
        return Err(Error::new(
            ErrorCode::ParamsInvalid,
            format!(
                "the bundle has an entry `{file}` at its top; the Hub writes the values of the \
                 parameters there. Rename or remove it"
            ),
        ));
    }
    let build = steps(object, "job_plan").map_err(script)?;
    if let Some(environment) = &environment {
        no_steps_for_programs(environment, build.len()).map_err(script)?;
    }
    let plan = JobPlan {
        kind: JobMark::Job,
        plan_version: PLAN_VERSION,
        environment,
        run,
        outputs,
        run_on_deploy,
        defaults,
        build,
        params,
    };
    plan.validate()?;
    Ok(plan)
}

fn launch(object: &Object) -> Result<LaunchPlan, String> {
    let command = object
        .get("command")
        .and_then(Json::as_array)
        .ok_or("launch(): `command` must be a list of strings")?;
    if command.len() > MAX_ARGUMENTS {
        return Err(format!(
            "launch(): `command` has more than {MAX_ARGUMENTS} arguments"
        ));
    }
    let command = command
        .iter()
        .map(|argument| {
            let argument = argument
                .as_str()
                .ok_or("launch(): `command` must be a list of strings")?;
            launch_text("launch(): an argument of `command`", argument)
        })
        .collect::<Result<Vec<_>, String>>()?;
    made_by(object.get("listen"), &["unix_socket"], "listen")
        .map_err(|e| format!("launch(): {e}"))?;
    let env = variables(object, "launch")?;
    let workdir = optional_text(object, "launch", "workdir")?.unwrap_or("{bundle}");
    if workdir.is_empty() {
        return Err("launch(): `workdir` must not be empty".to_owned());
    }
    Ok(LaunchPlan {
        command,
        listen: Listen::UnixSocket,
        env,
        workdir: launch_text("launch(): `workdir`", workdir)?,
    })
}

/// The extra build steps of a plan: `build`, a list of `step(...)`.
fn steps(object: &Object, function: &str) -> Result<Vec<PlanStep>, String> {
    let list = match object.get("build") {
        None | Some(Json::Null) => return Ok(Vec::new()),
        Some(Json::Array(list)) => list,
        Some(_) => return Err(format!("{function}(): `build` must be a list of step(...)")),
    };
    if list.len() > openseat_types::plan::MAX_BUILD_STEPS {
        return Err(format!(
            "{function}(): `build` has {} steps; at most {} are allowed",
            list.len(),
            openseat_types::plan::MAX_BUILD_STEPS
        ));
    }
    list.iter()
        .map(|step| {
            let step = made_by(Some(step), &["step"], "build")
                .map_err(|_| format!("{function}(): `build` must be a list of step(...)"))?;
            Ok(PlanStep {
                command: command(step, "step")?,
                env: variables(step, "step")?,
            })
        })
        .collect()
}

/// The one warm-up request: `http_get` without an interval.
fn warmup(object: &Object) -> Result<Warmup, String> {
    if object.get("interval").is_some_and(|v| !v.is_null()) {
        return Err(
            "http_get(): the warm-up is one request and has no `interval`; leave it out".to_owned(),
        );
    }
    let mut with_interval = object.clone();
    with_interval.insert("interval".to_owned(), Json::String("1s".to_owned()));
    let Readiness::HttpGet {
        path,
        expect_status,
        timeout,
        ..
    } = readiness(&with_interval)?;
    Ok(Warmup {
        path,
        expect_status,
        timeout,
    })
}

fn readiness(object: &Object) -> Result<Readiness, String> {
    if object.get("interval").is_none_or(Json::is_null) {
        return Err("http_get() needs `interval` here: how often the check is repeated".to_owned());
    }
    let path = text(object, "http_get", "path")?;
    if let Some(why) = openseat_types::plan::probe_path_refused(path) {
        return Err(format!(
            "http_get(): `path` is `{}`, which {why}",
            path.escape_default()
        ));
    }
    let statuses = object
        .get("expect_status")
        .and_then(Json::as_array)
        .ok_or("http_get(): `expect_status` must be a list of integers")?;
    if statuses.len() > 64 {
        return Err("http_get(): `expect_status` has more than 64 entries".to_owned());
    }
    let expect_status = statuses
        .iter()
        .map(|status| {
            status
                .as_u64()
                .and_then(|s| u16::try_from(s).ok())
                .ok_or("http_get(): `expect_status` must be a list of status codes")
        })
        .collect::<Result<Vec<_>, _>>()?;
    let interval = duration(
        "http_get",
        "interval",
        text(object, "http_get", "interval")?,
    )?;
    let timeout = optional_text(object, "http_get", "timeout")?
        .map(|t| duration("http_get", "timeout", t))
        .transpose()?;
    Ok(Readiness::HttpGet {
        path: path.to_owned(),
        expect_status,
        interval,
        timeout,
    })
}

fn defaults(value: Option<&Json>) -> Result<SpaceSettings, String> {
    let object = match value {
        None | Some(Json::Null) => return Ok(SpaceSettings::default()),
        some => made_by(some, &["capacity"], "defaults")?,
    };
    let mut capacity = Object::new();
    let mut session = Object::new();
    for (name, value) in object {
        if name == KIND || value.is_null() {
            continue;
        }
        if CAPACITY_SETTINGS.contains(&name.as_str()) {
            capacity.insert(name.clone(), value.clone());
        } else if SESSION_SETTINGS.contains(&name.as_str()) {
            session.insert(name.clone(), value.clone());
        } else {
            return Err(format!("capacity(): `{name}` is not a setting"));
        }
    }
    let capacity = CapacitySettings::deserialize(Json::Object(capacity))
        .map_err(|e| format!("capacity(): {e}"))?;
    let session = SessionSettings::deserialize(Json::Object(session))
        .map_err(|e| format!("capacity(): {e}"))?;
    Ok(SpaceSettings {
        capacity,
        session,
        ..SpaceSettings::default()
    })
}

/// The plan `plan` returned. `listing` is the bundle's file list: the
/// lockfile the plan names must be in it.
pub(crate) fn plan_from(
    declaration: &Declaration,
    value: &Json,
    listing: &Listing,
) -> Result<VersionPlan, Error> {
    let Some(slot_unit) = declaration.slot_unit else {
        return job_plan_from(value, listing).map(VersionPlan::Job);
    };
    service_plan_from(slot_unit, value, listing).map(VersionPlan::Service)
}

fn service_plan_from(slot_unit: SlotUnit, value: &Json, listing: &Listing) -> Result<Plan, Error> {
    let script = |message: String| Error::new(ErrorCode::PlanScriptError, message);
    let object = made_by(Some(value), &["service_plan"], "result")
        .map_err(|_| script("`plan` must return service_plan(...)".to_owned()))?;
    let in_plan = |e: String| script(format!("service_plan(): {e}"));
    let environment_object = made_by(
        object.get("environment"),
        &[
            "python_uv",
            "r_renv",
            "rust_cargo",
            "prebuilt_binary",
            "elixir_mix",
        ],
        "environment",
    )
    .map_err(in_plan)?;
    let environment = environment(environment_object, listing)?;
    let launch = launch(made_by(object.get("launch"), &["launch"], "launch").map_err(in_plan)?)
        .map_err(script)?;
    let readiness =
        readiness(made_by(object.get("readiness"), &["http_get"], "readiness").map_err(in_plan)?)
            .map_err(script)?;
    let routing = made_by(object.get("routing"), &["routing"], "routing").map_err(in_plan)?;
    let websocket = routing
        .get("websocket")
        .and_then(Json::as_bool)
        .ok_or_else(|| script("routing(): `websocket` must be True or False".to_owned()))?;
    // Both are true unless the type says otherwise.
    let unless_false = |name: &str| routing.get(name).and_then(Json::as_bool).unwrap_or(true);
    let base_path_header = optional_text(routing, "routing", "base_path_header")
        .map_err(script)?
        .map(str::to_owned);
    let routing = Routing {
        websocket,
        strip_prefix: unless_false("strip_prefix"),
        path_prefix: unless_false("path_prefix"),
        base_path_header,
    };
    let defaults = defaults(object.get("defaults")).map_err(script)?;
    let health = match object.get("health") {
        None | Some(Json::Null) => None,
        some => Some(
            self::readiness(made_by(some, &["http_get"], "health").map_err(in_plan)?)
                .map_err(script)?,
        ),
    };
    let warmup = match object.get("warmup") {
        None | Some(Json::Null) => None,
        some => {
            Some(warmup(made_by(some, &["http_get"], "warmup").map_err(in_plan)?).map_err(script)?)
        }
    };
    let build = steps(object, "service_plan").map_err(script)?;
    no_steps_for_programs(&environment, build.len()).map_err(script)?;

    let plan = Plan {
        plan_version: PLAN_VERSION,
        slot_unit,
        environment,
        launch,
        readiness,
        routing,
        defaults,
        health,
        warmup,
        build,
    };
    plan.validate()?;
    // `{r}` has a value only where the environment is R.
    if !matches!(plan.environment, EnvironmentPlan::RRenv { .. }) {
        let texts = plan
            .launch
            .command
            .iter()
            .chain(plan.launch.env.values())
            .chain(std::iter::once(&plan.launch.workdir));
        for text in texts {
            if text.replace("{{", "").contains("{r}") {
                return Err(script(format!(
                    "`{text}` uses `{{r}}`, but the plan's environment is not R"
                )));
            }
        }
    }
    Ok(plan)
}
