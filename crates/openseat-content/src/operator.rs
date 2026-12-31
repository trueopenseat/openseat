//! Operator content types: replacing the set of definitions from the
//! texts of the operator's directory, and checking one definition before
//! it is installed.
//!
//! This crate reads no files. The Hub reads the directory and hands the
//! texts in.
//!
//! An operator's definition has the interface the built-in ones have and
//! nothing more. What it returns is a plan, checked by the same code. A
//! plan names a command, variables and checks; it cannot name a sandbox,
//! a path to show, a user or a limit, because a plan has no field for
//! them.

use crate::convert::{SettingInfo, SettingType};
use crate::engine::Limits;
use crate::registry::{
    Definition, DefinitionSource, Origin, Platform, Registry, Set, SpaceInfo, TypeInfo,
};
use openseat_types::Error;
use openseat_types::api::content_types::{
    self as api, CheckDeclaration, CheckError, CheckMatch, CheckResult, MAX_DEFINITION_BYTES,
    TypeSetting,
};
use openseat_types::api::spaces::SpaceKind;
use openseat_types::ports::BundleFacts;
use openseat_types::project::{self, ProjectFile, RuntimeTable};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

/// The most definitions an operator's directory may hold. Further files
/// are skipped and reported.
pub const MAX_OPERATOR_DEFINITIONS: usize = 200;

/// One file of the operator's directory, as the Hub read it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OperatorFile {
    pub file_name: String,
    /// The text, or why the Hub did not read the file or does not hand
    /// its text on.
    pub text: Result<String, String>,
    /// The line the reason names, where it names one.
    pub line: Option<u32>,
}

impl OperatorFile {
    pub fn new(file_name: impl Into<String>, text: impl Into<String>) -> Self {
        Self {
            file_name: file_name.into(),
            text: Ok(text.into()),
            line: None,
        }
    }

    pub fn unreadable(file_name: impl Into<String>, why: impl Into<String>) -> Self {
        Self {
            file_name: file_name.into(),
            text: Err(why.into()),
            line: None,
        }
    }

    /// A file whose text the Hub read and does not hand on, because the
    /// text failed where the Hub tried it first: in a process of its own.
    pub fn refused(
        file_name: impl Into<String>,
        why: impl Into<String>,
        line: Option<u32>,
    ) -> Self {
        Self {
            file_name: file_name.into(),
            text: Err(why.into()),
            line,
        }
    }
}

/// What became of one file when the set was replaced.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileOutcome {
    /// The file's definition is in use from now on.
    Loaded,
    /// The file's text is the one that was loaded before.
    Unchanged,
    /// The file defines nothing new. A definition loaded from it before
    /// stays in use.
    Skipped,
    /// The file was there at the last load and is not now; its type is
    /// gone.
    Removed,
}

/// One file of a replacement.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileResult {
    pub file_name: String,
    pub outcome: FileOutcome,
    /// Why the file was skipped.
    pub error: Option<String>,
    /// The line of the error, counted from 1, where it is known.
    pub line: Option<u32>,
    /// The type the file defines; for a skipped file, the type its
    /// earlier definition still defines; for a removed file, the type
    /// that is gone.
    pub content_type: Option<String>,
    /// The unstable parts of the interface the definition uses.
    pub unstable: Vec<String>,
}

/// A file that is not loaded, and why.
struct Refused {
    error: String,
    line: Option<u32>,
}

impl Refused {
    fn new(error: impl Into<String>) -> Self {
        Self {
            error: error.into(),
            line: None,
        }
    }

    fn from_error(error: &Error) -> Self {
        Self {
            error: error.message.clone(),
            line: line_of(error),
        }
    }
}

/// The line an error about a definition names, if any.
fn line_of(error: &Error) -> Option<u32> {
    error
        .detail
        .as_ref()
        .and_then(|d| d.get("line"))
        .and_then(serde_json::Value::as_u64)
        .and_then(|n| u32::try_from(n).ok())
}

enum Step {
    Unchanged(Arc<Definition>),
    New(Arc<Definition>),
    Refused(Refused),
}

impl Step {
    fn definition(&self) -> Option<&Arc<Definition>> {
        match self {
            Step::Unchanged(d) | Step::New(d) => Some(d),
            Step::Refused(_) => None,
        }
    }
}

/// Why a definition may not have its name, or `None`.
fn name_refused(
    info: &TypeInfo,
    builtin: &BTreeSet<String>,
    space_kinds: &BTreeMap<String, String>,
) -> Option<String> {
    if builtin.contains(&info.name) {
        // After an upgrade that brought a built-in type of this name, the
        // spaces the operator's type had are the built-in type's.
        let spaces = if space_kinds.contains_key(&info.name) {
            format!(
                ". This server has spaces of the type `{}`: they are deployed with the \
                 built-in definition, not with this file. If this file defined the type before \
                 the Hub was upgraded, see docs/upgrade.md",
                info.name
            )
        } else {
            String::new()
        };
        return Some(format!(
            "it declares the content type `{0}`, which is a built-in type of the Hub. An \
             operator's definition cannot replace a built-in one; give it a name of its own, \
             such as `{0}-custom`{spaces}",
            info.name
        ));
    }
    match space_kinds.get(&info.name) {
        Some(kind) if *kind != info.kind => Some(format!(
            "it declares the content type `{}` with kind `{}`, but this server has spaces of \
             that type whose kind is `{kind}`. A type's kind cannot change while spaces use it; \
             give the definition another name, or delete those spaces first",
            info.name, info.kind
        )),
        _ => None,
    }
}

fn too_large(len: usize) -> Option<String> {
    (len > MAX_DEFINITION_BYTES).then(|| {
        format!(
            "it is larger than {} KiB, the most a definition may have",
            MAX_DEFINITION_BYTES / 1024
        )
    })
}

impl Registry {
    /// Replaces the operator's definitions with those of `files`, in one
    /// step. The built-in definitions stay as they are.
    ///
    /// A file is skipped, and reported, if it could not be read, fails to
    /// evaluate, declares an unsupported `api_version`, uses the name of
    /// a built-in type, or declares a kind other than the one
    /// `space_kinds` (content type to `service` or `job`, for the types
    /// that have spaces) holds for its name. Two files that declare one
    /// name are both skipped. A skipped file leaves the definition that
    /// was loaded from it before in use, so a mistake does not take a
    /// type away. A file that is no longer among `files` takes its type
    /// with it.
    ///
    /// Calls that are in progress finish with the set they began with.
    /// The results are in the order of the file names.
    pub fn replace(
        &self,
        files: &[OperatorFile],
        space_kinds: &BTreeMap<String, String>,
    ) -> Vec<FileResult> {
        let _one_at_a_time = self.reloading.lock().unwrap_or_else(|e| e.into_inner());
        let old = self.snapshot();
        let builtin: BTreeSet<String> = old
            .types
            .values()
            .filter(|d| d.origin == Origin::Builtin)
            .map(|d| d.declaration.name.clone())
            .collect();
        let before: BTreeMap<&str, &Arc<Definition>> = old
            .types
            .values()
            .filter(|d| d.origin == Origin::Operator)
            .map(|d| (d.file_name.as_str(), d))
            .collect();

        // A file name given twice counts once: the last one.
        let mut given: BTreeMap<&str, &OperatorFile> = BTreeMap::new();
        for file in files {
            given.insert(&file.file_name, file);
        }

        // 1. Each file by itself.
        let mut steps: BTreeMap<&str, Step> = BTreeMap::new();
        for (n, (name, file)) in given.iter().enumerate() {
            let step = if n >= MAX_OPERATOR_DEFINITIONS {
                Step::Refused(Refused::new(format!(
                    "the directory holds more than {MAX_OPERATOR_DEFINITIONS} definitions; this \
                     one is beyond the limit"
                )))
            } else {
                self.step(file, before.get(name).copied(), &builtin, space_kinds)
            };
            steps.insert(name, step);
        }

        // 2. A name that two files declare is given to neither.
        let mut declared: BTreeMap<String, Vec<&str>> = BTreeMap::new();
        for (file, step) in &steps {
            if let Some(definition) = step.definition() {
                declared
                    .entry(definition.declaration.name.clone())
                    .or_default()
                    .push(file);
            }
        }
        for (name, declaring) in &declared {
            if declaring.len() < 2 {
                continue;
            }
            let all: Vec<String> = declaring.iter().map(|f| format!("`{f}`")).collect();
            for file in declaring {
                steps.insert(
                    file,
                    Step::Refused(Refused::new(format!(
                        "it declares the content type `{name}`, and so do other files: {} all \
                         declare it. None of them is loaded; keep one",
                        all.join(", ")
                    ))),
                );
            }
        }

        // 3. A skipped file keeps the definition loaded from it before.
        //    That definition holds its name against a new file, which is
        //    then skipped too; so until nothing changes.
        let mut kept: BTreeMap<String, &str> = BTreeMap::new();
        loop {
            let mut changed = false;
            for (file, step) in &steps {
                if matches!(step, Step::Refused(_))
                    && let Some(earlier) = before.get(file)
                    && kept
                        .insert(earlier.declaration.name.clone(), file)
                        .is_none()
                {
                    changed = true;
                }
            }
            let mut clashes: Vec<(&str, String)> = Vec::new();
            for (file, step) in &steps {
                if let Some(definition) = step.definition()
                    && let Some(holder) = kept.get(&definition.declaration.name)
                    && holder != file
                {
                    clashes.push((
                        file,
                        format!(
                            "it declares the content type `{}`, which the earlier text of \
                             `{holder}` still defines: that file has an error and its earlier \
                             definition is kept. Correct or remove `{holder}` first",
                            definition.declaration.name
                        ),
                    ));
                }
            }
            for (file, error) in clashes {
                steps.insert(file, Step::Refused(Refused::new(error)));
                changed = true;
            }
            if !changed {
                break;
            }
        }

        // 4. The new set.
        let mut types: BTreeMap<String, Arc<Definition>> = old
            .types
            .iter()
            .filter(|(_, d)| d.origin == Origin::Builtin)
            .map(|(name, d)| (name.clone(), Arc::clone(d)))
            .collect();
        let mut results = Vec::new();
        for (file, step) in &steps {
            let result = match step {
                Step::Unchanged(definition) | Step::New(definition) => {
                    let name = definition.declaration.name.clone();
                    types.insert(name.clone(), Arc::clone(definition));
                    FileResult {
                        file_name: (*file).to_owned(),
                        outcome: if matches!(step, Step::New(_)) {
                            FileOutcome::Loaded
                        } else {
                            FileOutcome::Unchanged
                        },
                        error: None,
                        line: None,
                        content_type: Some(name),
                        unstable: definition.unstable.clone(),
                    }
                }
                Step::Refused(refused) => {
                    let earlier = before.get(file).map(|earlier| {
                        let mut definition = Definition::clone(earlier);
                        definition.load_error = Some(refused.error.clone());
                        let name = definition.declaration.name.clone();
                        types.insert(name.clone(), Arc::new(definition));
                        name
                    });
                    FileResult {
                        file_name: (*file).to_owned(),
                        outcome: FileOutcome::Skipped,
                        error: Some(refused.error.clone()),
                        line: refused.line,
                        content_type: earlier,
                        unstable: Vec::new(),
                    }
                }
            };
            results.push(result);
        }
        for (file, earlier) in &before {
            if !steps.contains_key(file) {
                results.push(FileResult {
                    file_name: (*file).to_owned(),
                    outcome: FileOutcome::Removed,
                    error: None,
                    line: None,
                    content_type: Some(earlier.declaration.name.clone()),
                    unstable: Vec::new(),
                });
            }
        }
        results.sort_by(|a, b| a.file_name.cmp(&b.file_name));
        // What is kept with the set leaves out the files that are gone.
        let files = results
            .iter()
            .filter(|r| r.outcome != FileOutcome::Removed)
            .cloned()
            .collect();
        self.install(Set { types, files });
        results
    }

    fn step(
        &self,
        file: &OperatorFile,
        earlier: Option<&Arc<Definition>>,
        builtin: &BTreeSet<String>,
        space_kinds: &BTreeMap<String, String>,
    ) -> Step {
        let text = match &file.text {
            Ok(text) => text,
            Err(why) => {
                return Step::Refused(Refused {
                    error: why.clone(),
                    line: file.line,
                });
            }
        };
        if let Some(earlier) = earlier
            && earlier.text == *text
            && earlier.load_error.is_none()
        {
            return Step::Unchanged(Arc::clone(earlier));
        }
        if let Some(why) = too_large(text.len()) {
            return Step::Refused(Refused::new(why));
        }
        let source = DefinitionSource::new(file.file_name.clone(), text.clone());
        match Self::evaluate(&source, Origin::Operator, self.limits()) {
            Err(error) => Step::Refused(Refused::from_error(&error)),
            Ok(definition) => {
                let definition = Arc::new(definition);
                // The same text as before, loaded again after an error
                // elsewhere held it back: nothing about its name changed.
                match name_refused(&info_of(&definition), builtin, space_kinds) {
                    Some(why) => Step::Refused(Refused::new(why)),
                    None => Step::New(definition),
                }
            }
        }
    }

    /// Whether `text` is what is in use for the file `file_name`: loaded
    /// from it without an error. Such a text need not be tried again.
    pub fn is_loaded(&self, file_name: &str, text: &str) -> bool {
        self.snapshot().types.values().any(|d| {
            d.origin == Origin::Operator
                && d.file_name == file_name
                && d.text == text
                && d.load_error.is_none()
        })
    }

    /// What became of each file of the operator's directory when the set
    /// in use was made, by file name.
    pub fn files(&self) -> Vec<FileResult> {
        self.snapshot().files.clone()
    }
}

fn info_of(definition: &Arc<Definition>) -> TypeInfo {
    Registry::of_one(Definition::clone(definition), Limits::default())
        .list()
        .remove(0)
}

/// What a check is given.
pub struct CheckInput<'a> {
    /// The name of the file, for messages.
    pub file_name: &'a str,
    /// The text of the definition.
    pub source: &'a str,
    /// A project to try the definition on.
    pub project: Option<&'a dyn BundleFacts>,
    /// The names of the built-in types, which a definition may not take.
    pub builtin: &'a [String],
    /// Content type to kind, for the types that have spaces.
    pub space_kinds: &'a BTreeMap<String, String>,
    /// The host the plan is made for.
    pub platform: &'a Platform,
    pub limits: &'a Limits,
}

/// A setting as the API lists it. `allow_empty` is left out while it is an
/// unstable part of the interface: what the API shows has to stay.
fn setting_out(setting: &SettingInfo) -> TypeSetting {
    TypeSetting {
        setting_type: match setting.kind {
            SettingType::String => api::SettingType::String,
            SettingType::Version => api::SettingType::Version,
            SettingType::Path => api::SettingType::Path,
            SettingType::Int => api::SettingType::Int,
            SettingType::Bool => api::SettingType::Bool,
        },
        default: setting.default.clone(),
        doc: setting.doc.clone(),
    }
}

fn check_error(error: &Error) -> CheckError {
    CheckError {
        line: line_of(error),
        message: format!("{} ({})", error.message, error.code),
    }
}

fn add_unstable(declaration: &mut CheckDeclaration, parts: Vec<String>) {
    for part in parts {
        if !declaration.unstable.contains(&part) {
            declaration.unstable.push(part);
        }
    }
    declaration.unstable.sort();
}

/// The `[runtime]` table of the project's `openseat.toml`, if the project
/// has one for this type. A project without the file is planned with the
/// type's defaults.
fn runtime_of(
    project: &dyn BundleFacts,
    content_type: &str,
    limits: &Limits,
) -> Result<RuntimeTable, String> {
    let listed = project.files().iter().any(|f| f.path == project::FILE_NAME);
    let Some(bytes) = listed
        .then(|| project.read(project::FILE_NAME, limits.max_file))
        .flatten()
    else {
        return Ok(RuntimeTable::new());
    };
    let text = String::from_utf8(bytes)
        .map_err(|_| format!("the project's {} is not UTF-8 text", project::FILE_NAME))?;
    let file = ProjectFile::parse(&text).map_err(|e| e.message)?;
    if file.space.content_type == content_type {
        Ok(file.runtime)
    } else {
        Err(format!(
            "the project's {} names the content type `{}`, not `{content_type}`; its \
             `[runtime]` table is not used, and the plan below is made with the type's defaults",
            project::FILE_NAME,
            file.space.content_type.escape_default()
        ))
    }
}

/// Why the text of a definition does not load, with the line where one
/// is known; `None` for a text that loads. Nothing is kept.
///
/// The Hub calls this in a process of its own before it evaluates the
/// text of an operator's file in its own process.
pub fn load_error(file_name: &str, source: &str, limits: &Limits) -> Option<(String, Option<u32>)> {
    if let Some(why) = too_large(source.len()) {
        return Some((why, None));
    }
    let source = DefinitionSource::new(file_name, source);
    Registry::evaluate(&source, Origin::Operator, limits)
        .err()
        .map(|error| (error.message.clone(), line_of(&error)))
}

/// Checks a definition without installing it: whether it loads and may
/// have its name, and, for a project, what `detect` says and which plan
/// `plan` returns.
///
/// The text comes from a request. The Hub calls this in a process of its
/// own that it can stop.
pub fn check(input: &CheckInput<'_>) -> CheckResult {
    let mut result = CheckResult::default();
    if let Some(why) = too_large(input.source.len()) {
        result.errors.push(CheckError {
            line: None,
            message: format!("the definition cannot be used: {why}"),
        });
        return result;
    }
    let source = DefinitionSource::new(input.file_name, input.source);
    let definition = match Registry::evaluate(&source, Origin::Operator, input.limits) {
        Ok(definition) => Arc::new(definition),
        Err(error) => {
            result.errors.push(check_error(&error));
            return result;
        }
    };
    let info = info_of(&definition);
    let mut declaration = CheckDeclaration {
        name: info.name.clone(),
        kind: if info.kind == "job" {
            SpaceKind::Job
        } else {
            SpaceKind::Service
        },
        slot_unit: info.slot_unit,
        api_version: info.api_version,
        definition_version: info.definition_version.clone(),
        settings: definition
            .declaration
            .settings
            .iter()
            .map(|s| (s.name.clone(), setting_out(s)))
            .collect(),
        unstable: info.unstable.clone(),
    };
    let builtin: BTreeSet<String> = input.builtin.iter().cloned().collect();
    if let Some(why) = name_refused(&info, &builtin, input.space_kinds) {
        result.errors.push(CheckError {
            line: None,
            message: format!("the definition would not be loaded: {why}"),
        });
    }
    if let Some(project) = input.project {
        let registry = Registry::of_one(Definition::clone(&definition), input.limits.clone());
        let detection = registry.detect_report(project);
        for skipped in &detection.skipped {
            result.errors.push(check_error(&skipped.error));
        }
        result.matched = detection.matches.into_iter().next().map(|m| CheckMatch {
            reason: m.reason,
            priority: m.priority,
        });
        let runtime = runtime_of(project, &info.name, input.limits).unwrap_or_else(|message| {
            result.errors.push(CheckError {
                line: None,
                message,
            });
            RuntimeTable::new()
        });
        let space = SpaceInfo {
            name: "check".to_owned(),
            base_path: String::new(),
            params: Default::default(),
        };
        match registry.plan_noting(&info.name, project, &runtime, &space, input.platform) {
            Ok((plan, unstable)) => {
                add_unstable(&mut declaration, unstable);
                result.plan = serde_json::to_value(&plan).ok();
            }
            Err(error) => result.errors.push(check_error(&error)),
        }
    }
    result.declaration = Some(declaration);
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use openseat_types::ErrorCode;

    #[test]
    fn a_text_over_the_size_limit_is_not_evaluated() {
        assert!(too_large(MAX_DEFINITION_BYTES).is_none());
        assert!(too_large(MAX_DEFINITION_BYTES + 1).is_some());
        let result = check(&CheckInput {
            file_name: "big.star",
            source: &"#".repeat(MAX_DEFINITION_BYTES + 1),
            project: None,
            builtin: &[],
            space_kinds: &BTreeMap::new(),
            platform: &Platform::default(),
            limits: &Limits::default(),
        });
        assert!(result.declaration.is_none());
        assert!(result.errors[0].message.contains("larger than"));
    }

    #[test]
    fn an_error_code_is_named_with_its_message() {
        let error = Error::new(ErrorCode::PlanLockfileMissing, "no lockfile");
        assert_eq!(
            check_error(&error).message,
            "no lockfile (plan.lockfile_missing)"
        );
    }
}
