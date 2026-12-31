//! The registry of content types: load, look up, `detect`, `plan`.
//!
//! The functions here block for as long as a script runs, at most a little
//! over `Limits::eval_timeout` for each definition asked. A caller on an
//! asynchronous runtime calls them from a blocking task.

use crate::convert::{Declaration, SettingInfo, match_from, no_steps_for_programs, plan_from};
use crate::engine::{self, Failed, Failure, Limits, Listing, PlanInput};
use openseat_types::params::ParamDecls;
use openseat_types::plan::{
    EnvironmentPlan, ParamDelivery, SlotUnit, VersionPlan, mix_options_refused,
    uploaded_path_refused,
};
use openseat_types::ports::BundleFacts;
use openseat_types::project::RuntimeTable;
use openseat_types::{Error, ErrorCode, Result};
use serde::{Deserialize, Serialize};
use starlark::environment::FrozenModule;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, RwLock};

/// The text of one definition.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DefinitionSource {
    /// Used in messages about the definition.
    pub file_name: String,
    /// The Starlark text.
    pub text: String,
    /// False for a definition whose launch has not been confirmed on a
    /// real host. It is listed as unverified.
    pub verified: bool,
}

impl DefinitionSource {
    pub fn new(file_name: impl Into<String>, text: impl Into<String>) -> Self {
        Self {
            file_name: file_name.into(),
            text: text.into(),
            verified: true,
        }
    }

    #[must_use]
    pub fn unverified(mut self) -> Self {
        self.verified = false;
        self
    }
}

/// Which built-in definitions a registry holds.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BuiltinOptions {
    pub limits: Limits,
}

/// The space a plan is made for: `ctx.space`, and the parameters the
/// project file declares: `ctx.params`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpaceInfo {
    pub name: String,
    /// Empty where a space is served at the root of a host.
    pub base_path: String,
    /// The declared parameters (stage 3d). Empty without `[params]`, and
    /// then left out of what crosses to another process.
    #[serde(default, skip_serializing_if = "ParamDecls::is_empty")]
    pub params: ParamDecls,
}

/// The host a plan is made for: `ctx.platform`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Platform {
    /// The identifier of the distribution, such as `ubuntu`.
    pub os: String,
    pub os_version: String,
    /// Such as `x86_64`.
    pub arch: String,
    /// The versions of the installed Python interpreters.
    pub python_versions: Vec<String>,
    /// The versions of the installed R interpreters.
    pub r_versions: Vec<String>,
    /// The names of the tools the operator lists, such as `quarto`.
    #[serde(default)]
    pub tools: Vec<String>,
    /// The `version` texts of the listed Rust toolchains, in the
    /// configuration's order: `ctx.platform.rust`.
    #[serde(default)]
    pub rust_versions: Vec<String>,
    /// The `version` texts of the listed Elixir toolchains, in the
    /// configuration's order: `ctx.platform.elixir`.
    #[serde(default)]
    pub elixir_versions: Vec<String>,
}

/// A content type that fits a bundle.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Match {
    pub content_type: String,
    /// One line for the publisher.
    pub reason: String,
    /// The higher priority is offered first.
    pub priority: i32,
}

/// A definition that could not answer `detect`.
#[derive(Clone, Debug, PartialEq)]
pub struct Skipped {
    pub content_type: String,
    /// `plan.script_limit` or `plan.script_error`.
    pub error: Error,
}

/// The outcome of `detect` over every type.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Detection {
    /// Best first: by priority, then by name.
    pub matches: Vec<Match>,
    /// Definitions that failed. Their failure does not affect the others.
    pub skipped: Vec<Skipped>,
}

/// Refuses the plan of a job that names a tool the server does not list.
fn tools_listed(subject: &str, plan: &VersionPlan, platform: &Platform) -> Result<()> {
    if let VersionPlan::Job(job) = plan {
        for tool in job.tools() {
            if !platform.tools.contains(&tool) {
                return Err(Error::new(
                    ErrorCode::PlanToolUnavailable,
                    format!(
                        "{subject} needs the tool `{tool}`, which this server does not \
                         list; the operator installs it and names it in a \
                         `[[tools.installed]]` table of the configuration"
                    ),
                ));
            }
        }
    }
    Ok(())
}

/// The built-in type whose plan may have a `before_start` (EL5).
const ELIXIR_TYPE: &str = "elixir";

/// Refuses a `before_start` in the plan of any type but the built-in
/// `elixir`. What it does to the space's data is not undone by a rollback,
/// so it is not a part of the interface that an operator's definition has.
fn before_start_of_ours(
    subject: &str,
    content_type: &str,
    origin: Origin,
    plan: &VersionPlan,
) -> Result<()> {
    let given = match plan {
        VersionPlan::Service(plan) => plan.before_start.is_some(),
        VersionPlan::Job(_) => false,
    };
    if given && !(origin == Origin::Builtin && content_type == ELIXIR_TYPE) {
        return Err(Error::new(
            ErrorCode::PlanScriptError,
            format!(
                "{subject}: before_start in service_plan() is only for the built-in type \
                 `{ELIXIR_TYPE}`"
            ),
        ));
    }
    Ok(())
}

/// What `convert.rs` holds a plan made in this process to about its
/// program, asked again of a plan that another process made: only the Hub
/// says that an uploaded program was checked, its path is a plain one of the
/// bundle, the options of an Elixir project are ones that `elixir_mix(...)`
/// accepts, and none of these environments takes steps. Whether the bundle
/// has the file is seen when the Hub opens it.
fn program_as_declared(subject: &str, plan: &VersionPlan) -> Result<()> {
    let refused = |why: String| {
        Err(Error::new(
            ErrorCode::PlanScriptError,
            format!("{subject}: {why}"),
        ))
    };
    let Some(environment) = plan.environment() else {
        return Ok(());
    };
    if let EnvironmentPlan::PrebuiltBinary { path, checked } = environment {
        if checked.is_some() {
            return refused(
                "the plan that was made says that its program was checked; only the Hub says that"
                    .to_owned(),
            );
        }
        if let Some(why) = uploaded_path_refused(path) {
            return refused(format!(
                "the program's path `{}` {why}",
                path.escape_default()
            ));
        }
    }
    if let EnvironmentPlan::ElixirMix {
        lockfile: _,
        elixir,
        tool_versions,
        release,
        assets,
    } = environment
        && let Some(why) = mix_options_refused(
            elixir.as_deref(),
            tool_versions.as_deref(),
            release.as_deref(),
            assets.as_deref(),
        )
    {
        return refused(why);
    }
    no_steps_for_programs(environment, plan.build().len()).or_else(refused)
}

/// What a registry knows about one content type.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TypeInfo {
    pub name: String,
    pub api_version: u32,
    pub definition_version: String,
    /// Always `service` in this release.
    /// `service` or `job`.
    pub kind: String,
    /// Absent for a job type.
    pub slot_unit: Option<SlotUnit>,
    /// Sorted by name.
    pub settings: Vec<SettingInfo>,
    /// False for a definition whose launch is not confirmed.
    pub verified: bool,
    /// Where the definition comes from.
    #[serde(default)]
    pub origin: Origin,
    /// The file that defines the type.
    #[serde(default)]
    pub file: String,
    /// The unstable parts of the interface the definition uses.
    #[serde(default)]
    pub unstable: Vec<String>,
    /// Why the file could not be loaded at the last reload. The type is
    /// then the definition loaded before.
    #[serde(default)]
    pub load_error: Option<String>,
}

/// Where a definition comes from.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Origin {
    /// Part of the Hub.
    #[default]
    Builtin,
    /// A file of the operator's directory.
    Operator,
}

#[derive(Clone)]
pub(crate) struct Definition {
    pub(crate) declaration: Declaration,
    pub(crate) module: FrozenModule,
    pub(crate) verified: bool,
    pub(crate) origin: Origin,
    pub(crate) file_name: String,
    /// The text the definition was loaded from.
    pub(crate) text: String,
    pub(crate) unstable: Vec<String>,
    pub(crate) load_error: Option<String>,
}

impl Definition {
    fn info(&self) -> TypeInfo {
        TypeInfo {
            name: self.declaration.name.clone(),
            api_version: self.declaration.api_version,
            definition_version: self.declaration.definition_version.clone(),
            kind: self.declaration.kind.as_str().to_owned(),
            slot_unit: self.declaration.slot_unit,
            settings: self.declaration.settings.clone(),
            verified: self.verified,
            origin: self.origin,
            file: self.file_name.clone(),
            unstable: self.unstable.clone(),
            load_error: self.load_error.clone(),
        }
    }
}

/// One set of definitions. A set is never changed: a reload makes a new
/// one, and a call that began with the old one finishes with it.
#[derive(Default)]
pub(crate) struct Set {
    pub(crate) types: BTreeMap<String, Arc<Definition>>,
    /// What became of each file of the operator's directory when the set
    /// was made.
    pub(crate) files: Vec<crate::operator::FileResult>,
}

/// The loaded content types.
///
/// The built-in definitions are fixed. The operator's are replaced as a
/// whole by [`Registry::replace`], through a shared reference, so that
/// every holder of the registry sees the new set at once.
pub struct Registry {
    limits: Limits,
    set: RwLock<Arc<Set>>,
    /// Held for the length of a reload: one at a time.
    pub(crate) reloading: Mutex<()>,
    /// Where `detect` and `plan` of the operator's definitions are
    /// evaluated, if not in this process. See `outside`.
    outside: RwLock<Option<Arc<dyn crate::outside::Outside>>>,
}

impl std::fmt::Debug for Registry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Registry")
            .field("limits", &self.limits)
            .field("types", &self.snapshot().types.keys().collect::<Vec<_>>())
            .finish()
    }
}

/// The codes a definition may pass to `fail`. The other `plan.*` and
/// `restore.*` codes describe what the Hub or a build found, which a
/// definition cannot know.
pub const FAIL_CODES: &[ErrorCode] = &[
    ErrorCode::PlanInvalidProjectFile,
    ErrorCode::PlanLockfileMissing,
    ErrorCode::PlanMissingPackage,
    ErrorCode::RestoreUnsupportedSource,
    ErrorCode::RestoreInterpreterUnavailable,
    ErrorCode::ParamsInvalid,
];

/// The detail that marks the refusal of a type that takes no parameters,
/// beside every other `params.invalid`.
pub const TAKES_NO_PARAMS: &str = "takes_no_params";

/// The refusal of a type that takes no parameters while some are
/// declared, marked so that a caller can tell it from other refusals with
/// the same code.
fn takes_no_params(message: String) -> Error {
    Error::new(ErrorCode::ParamsInvalid, message)
        .with_detail(serde_json::json!({ "rule": TAKES_NO_PARAMS }))
}

/// Whether `error` is the refusal of a type that takes no parameters.
pub fn is_takes_no_params(error: &Error) -> bool {
    error.code == ErrorCode::ParamsInvalid
        && error
            .detail
            .as_ref()
            .and_then(|d| d.get("rule"))
            .and_then(|r| r.as_str())
            == Some(TAKES_NO_PARAMS)
}

/// Refuses a plan that does not fit the declared parameters: a type that
/// takes none while the project file declares some, and a plan that names
/// `{params}` while there is nothing to write.
fn params_fit(subject: &str, plan: &VersionPlan, space: &SpaceInfo) -> Result<()> {
    let delivery = match plan {
        VersionPlan::Service(_) => {
            if space.params.is_empty() {
                return Ok(());
            }
            return Err(takes_no_params(
                "`[params]` is for jobs; a service takes no parameters. Remove the table"
                    .to_owned(),
            ));
        }
        VersionPlan::Job(job) => job.params,
    };
    if delivery.is_none() && !space.params.is_empty() {
        return Err(takes_no_params(format!(
            "{subject} takes no parameters, and the project file declares some. Remove \
             `[params]`, or deploy with a type that takes them"
        )));
    }
    if let VersionPlan::Job(job) = plan
        && space.params.is_empty()
        && delivery == Some(ParamDelivery::File)
        && job
            .run
            .command
            .iter()
            .chain(job.run.env.values())
            .any(|text| text.replace("{{", "").contains("{params}"))
    {
        return Err(Error::new(
            ErrorCode::PlanScriptError,
            format!(
                "{subject}: the plan names `{{params}}`, and the project file declares no \
                 parameters, so there is no file; leave `{{params}}` out when `ctx.params` is \
                 empty"
            ),
        ));
    }
    Ok(())
}

fn first_line(text: &str) -> &str {
    text.lines().find(|l| !l.trim().is_empty()).unwrap_or(text)
}

/// An error about the definition itself. Where the evaluator named a
/// line, the error's detail holds it as `line`, counted from 1.
pub(crate) fn definition_error(subject: &str, failure: Failure) -> Error {
    match failure {
        Failure::Located(text, line) => Error::new(
            ErrorCode::PlanScriptError,
            format!("{subject}: {}", first_line(&text).trim()),
        )
        .with_detail(serde_json::json!({ "script_error": text, "line": line })),
        Failure::Limit(message) => {
            Error::new(ErrorCode::PlanScriptLimit, format!("{subject}: {message}"))
        }
        Failure::Fail { code, message } => Error::new(
            ErrorCode::PlanScriptError,
            format!("{subject} called fail() with `{code}` where it is not allowed: {message}"),
        ),
        Failure::Script(text) => Error::new(
            ErrorCode::PlanScriptError,
            format!("{subject}: {}", first_line(&text).trim()),
        )
        .with_detail(serde_json::json!({ "script_error": text })),
    }
}

impl Registry {
    /// Loads definitions. Every one must load: a definition that fails, an
    /// unsupported `api_version`, or a name used twice is an error, with the
    /// code `plan.script_error` or `plan.script_limit`.
    pub fn load(definitions: &[DefinitionSource], limits: Limits) -> Result<Registry> {
        let mut types = BTreeMap::new();
        for source in definitions {
            let subject = format!("the definition `{}`", source.file_name);
            let definition = Self::evaluate(source, Origin::Builtin, &limits)?;
            let name = definition.declaration.name.clone();
            if types.insert(name.clone(), Arc::new(definition)).is_some() {
                return Err(Error::new(
                    ErrorCode::PlanScriptError,
                    format!(
                        "{subject} declares the content type `{name}`, which another definition already declares"
                    ),
                ));
            }
        }
        Ok(Registry {
            limits,
            set: RwLock::new(Arc::new(Set {
                types,
                files: Vec::new(),
            })),
            reloading: Mutex::new(()),
            outside: RwLock::new(None),
        })
    }

    /// Evaluates one definition's text and checks its declaration.
    pub(crate) fn evaluate(
        source: &DefinitionSource,
        origin: Origin,
        limits: &Limits,
    ) -> Result<Definition> {
        let subject = format!("the definition `{}`", source.file_name);
        let loaded = engine::load(&source.file_name, &source.text, limits)
            .map_err(|failure| definition_error(&subject, failure))?;
        let declaration = Declaration::from_json(&loaded.declaration).map_err(|message| {
            Error::new(ErrorCode::PlanScriptError, format!("{subject}: {message}"))
        })?;
        let mut unstable = loaded.unstable;
        for part in crate::unstable::scan(&source.text) {
            if !unstable.contains(&part) {
                unstable.push(part);
            }
        }
        unstable.sort();
        Ok(Definition {
            declaration,
            module: loaded.module,
            verified: source.verified,
            origin,
            file_name: source.file_name.clone(),
            text: source.text.clone(),
            unstable,
            load_error: None,
        })
    }

    /// The set of definitions in use now.
    pub(crate) fn snapshot(&self) -> Arc<Set> {
        Arc::clone(&self.set.read().unwrap_or_else(|e| e.into_inner()))
    }

    /// Puts a new set in use, in one step.
    pub(crate) fn install(&self, set: Set) {
        *self.set.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(set);
    }

    /// A registry of one definition, for checking it.
    pub(crate) fn of_one(definition: Definition, limits: Limits) -> Registry {
        let mut types = BTreeMap::new();
        types.insert(definition.declaration.name.clone(), Arc::new(definition));
        Registry {
            limits,
            set: RwLock::new(Arc::new(Set {
                types,
                files: Vec::new(),
            })),
            reloading: Mutex::new(()),
            outside: RwLock::new(None),
        }
    }

    /// The built-in types, `fastapi`, `plumber`, `shiny-python`, `shiny-r`
    /// and `streamlit`, with the default limits.
    pub fn builtin() -> Result<Registry> {
        Self::builtin_with(BuiltinOptions::default())
    }

    /// The built-in types an operator's configuration asks for.
    pub fn builtin_with(options: BuiltinOptions) -> Result<Registry> {
        Self::load(&crate::confirmed_definitions(), options.limits)
    }

    pub fn limits(&self) -> &Limits {
        &self.limits
    }

    /// From now on `detect` and `plan` of the operator's definitions are
    /// evaluated by `outside`, and not in this process. The built-in
    /// definitions stay here.
    pub fn evaluate_operator_types_outside(&self, outside: Arc<dyn crate::outside::Outside>) {
        *self.outside.write().unwrap_or_else(|e| e.into_inner()) = Some(outside);
    }

    /// The place for a call of this definition, if it is not this
    /// process.
    fn outside_for(&self, definition: &Definition) -> Option<Arc<dyn crate::outside::Outside>> {
        if definition.origin != Origin::Operator {
            return None;
        }
        self.outside
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// One type by name.
    pub fn get(&self, name: &str) -> Option<TypeInfo> {
        self.snapshot().types.get(name).map(|d| d.info())
    }

    /// Every type, sorted by name.
    pub fn list(&self) -> Vec<TypeInfo> {
        self.snapshot().types.values().map(|d| d.info()).collect()
    }

    /// The types that fit a bundle, best first.
    pub fn detect(&self, facts: &dyn BundleFacts) -> Vec<Match> {
        self.detect_report(facts).matches
    }

    /// As [`Registry::detect`], and also which definitions failed.
    pub fn detect_report(&self, facts: &dyn BundleFacts) -> Detection {
        let listing = Listing::of(facts);
        let mut detection = Detection::default();
        let set = self.snapshot();
        // The operator's definitions are asked together, elsewhere.
        let mut elsewhere = BTreeMap::new();
        let outside = self
            .outside
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(outside) = outside {
            let calls: Vec<crate::outside::OutsideCall> = set
                .types
                .iter()
                .filter(|(_, definition)| definition.origin == Origin::Operator)
                .map(|(name, definition)| crate::outside::OutsideCall {
                    content_type: name.clone(),
                    file_name: definition.file_name.clone(),
                    source: definition.text.clone(),
                    work: crate::outside::OutsideWork::Detect,
                })
                .collect();
            if !calls.is_empty() {
                let answers = outside.call_many(&calls, facts, &self.limits);
                for (call, answer) in calls.into_iter().zip(answers) {
                    let found = match answer {
                        Ok(crate::outside::OutsideAnswer::Detect(found)) => found,
                        Ok(_) => Err(crate::outside::mismatched()),
                        Err(error) => Err(error),
                    };
                    elsewhere.insert(call.content_type, found);
                }
            }
        }
        for (name, definition) in &set.types {
            let subject = format!("the content type `{name}`");
            let outcome = if let Some(found) = elsewhere.remove(name) {
                found
            } else if self.outside_for(definition).is_some() {
                // Asked above; an answer is missing only by a fault of
                // the other side.
                Err(crate::outside::mismatched())
            } else {
                engine::detect(&definition.module, listing.clone(), facts, &self.limits)
                    .map_err(|failed| definition_error(&subject, failed.failure))
                    .and_then(|returned| {
                        match_from(&returned).map_err(|message| {
                            Error::new(ErrorCode::PlanScriptError, format!("{subject}: {message}"))
                        })
                    })
            };
            match outcome {
                Ok(Some((reason, priority))) => detection.matches.push(Match {
                    content_type: name.clone(),
                    reason,
                    priority,
                }),
                Ok(None) => {}
                Err(error) => detection.skipped.push(Skipped {
                    content_type: name.clone(),
                    error,
                }),
            }
        }
        detection.matches.sort_by(|a, b| {
            b.priority
                .cmp(&a.priority)
                .then_with(|| a.content_type.cmp(&b.content_type))
        });
        detection
    }

    /// The plan of a bundle for a type.
    ///
    /// `runtime` is the `[runtime]` table of the project file.
    ///
    /// Errors: `plan.unknown_type`; `plan.invalid_project_file` for a
    /// `[runtime]` key the type does not declare or a value of the wrong
    /// form; a code the definition gave with `fail`; `plan.lockfile_missing`
    /// if the plan names a lockfile the bundle lacks; `plan.script_limit`;
    /// and `plan.script_error` for every other fault of the definition,
    /// including a malformed plan.
    pub fn plan(
        &self,
        content_type: &str,
        facts: &dyn BundleFacts,
        runtime: &RuntimeTable,
        space: &SpaceInfo,
        platform: &Platform,
    ) -> Result<VersionPlan> {
        self.plan_noting(content_type, facts, runtime, space, platform)
            .map(|(plan, _)| plan)
    }

    /// As [`Registry::plan`], and also which unstable parts of the
    /// interface the call of `plan` used.
    pub(crate) fn plan_noting(
        &self,
        content_type: &str,
        facts: &dyn BundleFacts,
        runtime: &RuntimeTable,
        space: &SpaceInfo,
        platform: &Platform,
    ) -> Result<(VersionPlan, Vec<String>)> {
        // The set as it is now: a reload during the call does not reach
        // it.
        let set = self.snapshot();
        let Some(definition) = set.types.get(content_type) else {
            let known: Vec<String> = set.types.keys().map(|n| format!("`{n}`")).collect();
            return Err(Error::new(
                ErrorCode::PlanUnknownType,
                format!(
                    "this server has no content type `{}`; it has {}",
                    content_type.escape_default(),
                    known.join(", ")
                ),
            ));
        };
        if let Some(outside) = self.outside_for(definition) {
            let call = crate::outside::OutsideCall {
                content_type: content_type.to_owned(),
                file_name: definition.file_name.clone(),
                source: definition.text.clone(),
                work: crate::outside::OutsideWork::Plan {
                    runtime: runtime.clone(),
                    space: space.clone(),
                    platform: platform.clone(),
                },
            };
            let subject = format!("the content type `{content_type}`");
            return match outside.call(&call, facts, &self.limits)? {
                // What another process answered is checked here again,
                // whatever that process checked: the plan decides what
                // is run.
                crate::outside::OutsideAnswer::Plan(Ok((plan, unstable))) => {
                    let agrees = match (&plan, definition.declaration.slot_unit) {
                        (VersionPlan::Service(plan), Some(unit)) => plan.slot_unit == unit,
                        (VersionPlan::Job(_), None) => true,
                        _ => false,
                    };
                    if !agrees {
                        return Err(Error::new(
                            ErrorCode::PlanScriptError,
                            format!(
                                "{subject}: the plan that was made is not of the kind the \
                                 type declares"
                            ),
                        ));
                    }
                    plan.validate().map_err(|mut error| {
                        error.message = format!("{subject}: {}", error.message);
                        error
                    })?;
                    program_as_declared(&subject, &plan)?;
                    before_start_of_ours(&subject, content_type, definition.origin, &plan)?;
                    tools_listed(&subject, &plan, platform)?;
                    params_fit(&subject, &plan, space)?;
                    let unstable = unstable
                        .into_iter()
                        .filter(|part| part.len() <= 100)
                        .take(16)
                        .collect();
                    Ok((plan, unstable))
                }
                crate::outside::OutsideAnswer::Plan(Err(error)) => {
                    if error.code.as_str().starts_with("plan.")
                        || error.code == ErrorCode::ParamsInvalid
                    {
                        Err(error)
                    } else {
                        Err(Error::new(
                            ErrorCode::PlanScriptError,
                            format!("{subject}: {}", error.message),
                        ))
                    }
                }
                crate::outside::OutsideAnswer::Detect(_) => Err(crate::outside::mismatched()),
            };
        }
        let subject = format!("the content type `{content_type}`");
        let input = PlanInput {
            settings: definition.declaration.resolve_settings(runtime)?,
            settings_given: runtime.keys().cloned().collect(),
            space_name: space.name.clone(),
            base_path: space.base_path.clone(),
            platform: platform.clone(),
            params: space.params.types(),
        };
        let listing = Listing::of(facts);
        let returned = engine::plan(
            &definition.module,
            input,
            listing.clone(),
            facts,
            &self.limits,
        )
        .map_err(|failed| self.plan_error(&subject, failed))?;
        let unstable = returned.unstable;
        let plan = plan_from(&definition.declaration, &returned.value, &listing).map_err(
            |mut error| {
                if error.code == ErrorCode::PlanScriptError {
                    error.message = format!("{subject}: {}", error.message);
                }
                error
            },
        )?;
        before_start_of_ours(&subject, content_type, definition.origin, &plan)?;
        tools_listed(&subject, &plan, platform)?;
        params_fit(&subject, &plan, space)?;
        Ok((plan, unstable))
    }

    fn plan_error(&self, subject: &str, failed: Failed) -> Error {
        let Failure::Fail { code, message } = &failed.failure else {
            return definition_error(subject, failed.failure);
        };
        let Some(code) = code
            .parse::<ErrorCode>()
            .ok()
            .filter(|c| FAIL_CODES.contains(c))
        else {
            return Error::new(
                ErrorCode::PlanScriptError,
                format!(
                    "{subject} failed with the code `{}`, which a definition may not use: {message}",
                    code.escape_default()
                ),
            );
        };
        if failed.oversized.is_empty() {
            return Error::new(code, message.clone());
        }
        // The definition could not see a file and may have drawn the wrong
        // conclusion from that. Say so, or the message misleads.
        let files: Vec<String> = failed.oversized.iter().map(|p| format!("`{p}`")).collect();
        Error::new(
            code,
            format!(
                "{message} (the content type could not read {}: larger than {} KiB, the limit `content_types.max_file` of this server)",
                files.join(", "),
                self.limits.max_file / 1024
            ),
        )
        .with_detail(serde_json::json!({
            "unreadable_files": failed.oversized,
            "max_file": self.limits.max_file,
        }))
    }
}
