//! Content types: the list, and detection for `openseat init`.

use super::spaces::SpaceKind;
use super::{Method, Route};
use crate::plan::SlotUnit;
use crate::ports::{BundleFacts, FileEntry};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// `GET /content-types`. Any role, scope `read`. Answers `200` with
/// [`ContentTypeList`].
pub const LIST: Route = Route::new(Method::Get, "/api/v1/content-types");

/// `POST /content-types/detect`. Any role, scope `read`. Body
/// [`DetectRequest`]; answers `200` with [`DetectResponse`].
pub const DETECT: Route = Route::new(Method::Post, "/api/v1/content-types/detect");

/// `POST /content-types/check`. Role `admin`, scope `admin`. Body
/// [`CheckRequest`]; answers `200` with [`CheckResult`]. Nothing is
/// installed.
pub const CHECK: Route = Route::new(Method::Post, "/api/v1/content-types/check");

/// `POST /content-types/reload`. Role `admin`, scope `admin`. No body;
/// the query `first=true` is for the first node of a rolling change in a
/// cluster (C159); answers `200` with [`ReloadResponse`].
pub const RELOAD: Route = Route::new(Method::Post, "/api/v1/content-types/reload");

/// The most bytes the text of one definition may have: a file of the
/// operator's directory, or the `source` of a check request.
pub const MAX_DEFINITION_BYTES: usize = 256 * 1024;

/// The most files a detect request may list. A project with more sends the
/// files nearest its root.
pub const MAX_DETECT_FILES: usize = 10_000;

/// The most bytes of file contents a detect request may carry in total.
pub const MAX_DETECT_CONTENT_BYTES: usize = 4 * 1024 * 1024;

/// The kind of value a type setting takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SettingType {
    String,
    Version,
    Path,
    /// A whole number. Unstable part of the interface.
    Int,
    /// `true` or `false`. Unstable part of the interface.
    Bool,
}

/// One setting of a content type, read from `[runtime]` of the project
/// file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TypeSetting {
    #[serde(rename = "type")]
    pub setting_type: SettingType,
    pub default: Option<String>,
    pub doc: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContentType {
    pub name: String,
    pub kind: SpaceKind,
    /// Absent for a job type, which has no slots.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slot_unit: Option<SlotUnit>,
    pub api_version: u32,
    pub definition_version: String,
    pub settings: BTreeMap<String, TypeSetting>,
    /// Where the definition comes from. A server older than operator
    /// types does not say; all its types are built in.
    #[serde(default)]
    pub origin: TypeOrigin,
    /// The file of the operator's directory that defines the type.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    /// The unstable parts of the interface the definition uses.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unstable: Vec<String>,
    /// Why the file could not be loaded at the last reload. The type is
    /// then served by the definition loaded before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub load_error: Option<String>,
}

/// Where a content type's definition comes from.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TypeOrigin {
    /// Part of the Hub.
    #[default]
    Builtin,
    /// A file of the directory `content_types.dir` names.
    Operator,
}

/// A file of the operator's directory that defines no type now.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkippedDefinition {
    pub file: String,
    pub error: String,
}

/// The installed content types. There are few, so the list is not paged.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContentTypeList {
    pub items: Vec<ContentType>,
    /// Files of the operator's directory that were skipped at the last
    /// load and have no earlier definition in use.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped: Vec<SkippedDefinition>,
}

/// The body of a check request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CheckRequest {
    /// The text of the definition.
    pub source: String,
    /// The name of the file, for messages. Without it: `definition.star`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    /// A project to try the definition on: its file list and small files,
    /// as a detect request carries them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<DetectRequest>,
}

impl CheckRequest {
    /// Whether the request is within [`MAX_DEFINITION_BYTES`] and the
    /// limits of a detect request. The server refuses one that is not.
    pub fn within_limits(&self) -> bool {
        self.source.len() <= MAX_DEFINITION_BYTES
            && self.file.as_ref().is_none_or(|f| f.len() <= 255)
            && self
                .project
                .as_ref()
                .is_none_or(DetectRequest::within_limits)
    }
}

/// One thing wrong with a checked definition.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckError {
    /// The line of the definition, counted from 1, where it is known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    pub message: String,
}

/// What a checked definition declares.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckDeclaration {
    pub name: String,
    pub kind: SpaceKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slot_unit: Option<SlotUnit>,
    pub api_version: u32,
    pub definition_version: String,
    #[serde(default)]
    pub settings: BTreeMap<String, TypeSetting>,
    /// The unstable parts of the interface the definition uses.
    pub unstable: Vec<String>,
}

/// What `detect` answered for the project of a check request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckMatch {
    pub reason: String,
    pub priority: i32,
}

/// The answer to a check request. With errors and a declaration, the
/// definition loads and the errors are about the project.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CheckResult {
    pub errors: Vec<CheckError>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub declaration: Option<CheckDeclaration>,
    /// For a project that the definition's `detect` accepts.
    #[serde(default, rename = "match", skip_serializing_if = "Option::is_none")]
    pub matched: Option<CheckMatch>,
    /// For a project: the plan the definition returns for it, as it
    /// would be stored with a version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<serde_json::Value>,
}

/// What became of one file at a reload.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReloadOutcome {
    /// The file's definition is in use from now on.
    Loaded,
    /// The file's text is the one already loaded.
    Unchanged,
    /// The file defines nothing new. A definition loaded from it before
    /// stays in use.
    Skipped,
    /// The file is gone, and its type with it.
    Removed,
}

/// One file of a reload.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReloadFile {
    pub file: String,
    pub result: ReloadOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// The line of the error, counted from 1, where it is known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    /// The type the file defines, or still defines after an error.
    #[serde(default, rename = "type", skip_serializing_if = "Option::is_none")]
    pub content_type: Option<String>,
    /// Notices: the unstable parts the definition uses.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notices: Vec<String>,
}

/// The answer to a reload: every file of the directory, by name.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReloadResponse {
    pub items: Vec<ReloadFile>,
}

/// One file of the project directory.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DetectFile {
    /// Relative to the project directory, with `/` as separator.
    pub path: String,
    pub size: u64,
    /// The permission bits; `0o644` when absent.
    #[serde(default = "default_mode", skip_serializing_if = "is_default_mode")]
    pub mode: u32,
}

const fn default_mode() -> u32 {
    0o644
}

#[allow(clippy::trivially_copy_pass_by_ref)] // serde passes a reference
fn is_default_mode(mode: &u32) -> bool {
    *mode == default_mode()
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DetectRequest {
    /// The file list of the project directory.
    pub files: Vec<DetectFile>,
    /// The text of small files a definition may want to read: lockfiles,
    /// `openseat.toml`, entry points. By path. A file that is not UTF-8 is
    /// not sent.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub contents: BTreeMap<String, String>,
}

impl DetectRequest {
    /// Whether the request is within [`MAX_DETECT_FILES`] and
    /// [`MAX_DETECT_CONTENT_BYTES`]. The server refuses one that is not.
    pub fn within_limits(&self) -> bool {
        self.files.len() <= MAX_DETECT_FILES
            && self
                .contents
                .iter()
                .map(|(path, text)| path.len() + text.len())
                .sum::<usize>()
                <= MAX_DETECT_CONTENT_BYTES
    }

    /// The request as what a content type may learn about a bundle.
    pub fn into_facts(self) -> DetectFacts {
        DetectFacts {
            files: self
                .files
                .into_iter()
                .map(|f| FileEntry {
                    path: f.path,
                    size: f.size,
                    mode: f.mode,
                })
                .collect(),
            contents: self.contents,
        }
    }
}

/// A detect request as [`BundleFacts`]: the file list, and the content of
/// the files that were sent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DetectFacts {
    files: Vec<FileEntry>,
    contents: BTreeMap<String, String>,
}

impl BundleFacts for DetectFacts {
    fn files(&self) -> &[FileEntry] {
        &self.files
    }

    fn read(&self, path: &str, max_bytes: u64) -> Option<Vec<u8>> {
        let text = self.contents.get(path)?;
        (text.len() as u64 <= max_bytes).then(|| text.clone().into_bytes())
    }
}

/// A content type that fits.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DetectMatch {
    #[serde(rename = "type")]
    pub content_type: String,
    /// Why it fits, for a person.
    pub reason: String,
    /// The higher, the better the fit.
    pub priority: i32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DetectResponse {
    /// Best first: by priority, highest first, then by type name.
    pub matches: Vec<DetectMatch>,
}

impl DetectResponse {
    /// Puts matches in the order the response promises.
    pub fn sorted(mut matches: Vec<DetectMatch>) -> Self {
        matches.sort_by(|a, b| {
            b.priority
                .cmp(&a.priority)
                .then_with(|| a.content_type.cmp(&b.content_type))
        });
        Self { matches }
    }
}

#[cfg(test)]
mod tests {
    use super::super::testing::*;
    use super::*;
    use serde_json::json;

    #[test]
    fn a_content_type_round_trips_with_its_settings() {
        let fastapi = ContentType {
            name: "fastapi".into(),
            kind: SpaceKind::Service,
            slot_unit: Some(SlotUnit::Request),
            api_version: 1,
            definition_version: "1.0.0".into(),
            origin: TypeOrigin::Builtin,
            file: None,
            unstable: Vec::new(),
            load_error: None,
            settings: BTreeMap::from([
                (
                    "entrypoint".to_owned(),
                    TypeSetting {
                        setting_type: SettingType::String,
                        default: Some("main:app".into()),
                        doc: Some("module:object of the ASGI application".into()),
                    },
                ),
                (
                    "python".to_owned(),
                    TypeSetting {
                        setting_type: SettingType::Version,
                        default: None,
                        doc: None,
                    },
                ),
            ]),
        };
        round_trip(
            &ContentTypeList {
                items: vec![fastapi],
                skipped: Vec::new(),
            },
            json!({"items": [{
                "name": "fastapi", "kind": "service", "slot_unit": "request",
                "api_version": 1, "definition_version": "1.0.0",
                "settings": {
                    "entrypoint": {"type": "string", "default": "main:app",
                        "doc": "module:object of the ASGI application"},
                    "python": {"type": "version", "default": null, "doc": null}
                },
                "origin": "builtin"
            }]}),
        );
    }

    fn request() -> DetectRequest {
        DetectRequest {
            files: vec![
                DetectFile {
                    path: "app.R".into(),
                    size: 120,
                    mode: 0o644,
                },
                DetectFile {
                    path: "run.sh".into(),
                    size: 30,
                    mode: 0o755,
                },
                DetectFile {
                    path: "renv.lock".into(),
                    size: 9,
                    mode: 0o644,
                },
            ],
            contents: BTreeMap::from([("renv.lock".to_owned(), "{\"R\":{}}".to_owned())]),
        }
    }

    #[test]
    fn a_detect_request_round_trips_and_refuses_unknown_fields() {
        let body = json!({
            "files": [
                {"path": "app.R", "size": 120},
                {"path": "run.sh", "size": 30, "mode": 493},
                {"path": "renv.lock", "size": 9}
            ],
            "contents": {"renv.lock": "{\"R\":{}}"}
        });
        round_trip(&request(), body.clone());
        refuses_unknown::<DetectRequest>(body);
        assert!(
            serde_json::from_value::<DetectRequest>(
                json!({"files": [{"path": "a", "size": 1, "owner": "root"}]})
            )
            .is_err()
        );
        assert!(
            serde_json::from_value::<DetectRequest>(json!({"files": [{"path": "a", "size": -1}]}))
                .is_err()
        );
        // The contents may be left out; the file list may not.
        let bare: DetectRequest = serde_json::from_value(json!({"files": []})).unwrap();
        assert!(bare.contents.is_empty());
        assert!(serde_json::from_value::<DetectRequest>(json!({})).is_err());
    }

    #[test]
    fn a_detect_request_serves_as_bundle_facts() {
        let facts = request().into_facts();
        let paths: Vec<_> = facts.files().iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, ["app.R", "run.sh", "renv.lock"]);
        assert_eq!(facts.files()[1].mode, 0o755);
        assert_eq!(facts.read("renv.lock", 1024), Some(b"{\"R\":{}}".to_vec()));
        // Exactly at the limit is read; one byte over is not.
        assert_eq!(facts.read("renv.lock", 8).map(|b| b.len()), Some(8));
        assert_eq!(facts.read("renv.lock", 7), None);
        // Listed but not sent, and not listed at all.
        assert_eq!(facts.read("app.R", 1024), None);
        assert_eq!(facts.read("../../etc/passwd", 1024), None);
    }

    #[test]
    fn an_oversized_detect_request_is_outside_the_limits() {
        assert!(request().within_limits());
        let mut many = request();
        many.files = (0..=MAX_DETECT_FILES)
            .map(|i| DetectFile {
                path: format!("f{i}"),
                size: 0,
                mode: 0o644,
            })
            .collect();
        assert!(!many.within_limits());
        let mut large = request();
        large
            .contents
            .insert("big".into(), "x".repeat(MAX_DETECT_CONTENT_BYTES));
        assert!(!large.within_limits());
    }

    #[test]
    fn matches_round_trip_and_are_ordered_best_first() {
        let m = |name: &str, priority: i32| DetectMatch {
            content_type: name.into(),
            reason: format!("{name} fits"),
            priority,
        };
        let response = DetectResponse::sorted(vec![
            m("streamlit", 0),
            m("shiny-r", 1),
            m("fastapi", 0),
            m("plumber", -1),
        ]);
        let order: Vec<_> = response
            .matches
            .iter()
            .map(|m| m.content_type.as_str())
            .collect();
        assert_eq!(order, ["shiny-r", "fastapi", "streamlit", "plumber"]);
        round_trip(
            &DetectResponse {
                matches: vec![m("shiny-r", 1)],
            },
            json!({"matches": [{"type": "shiny-r", "reason": "shiny-r fits", "priority": 1}]}),
        );
    }

    #[test]
    fn a_list_from_a_server_without_operator_types_is_still_read() {
        let list: ContentTypeList = serde_json::from_value(json!({"items": [{
            "name": "fastapi", "kind": "service", "slot_unit": "request",
            "api_version": 1, "definition_version": "1.0.0", "settings": {}
        }]}))
        .unwrap();
        assert_eq!(list.items[0].origin, TypeOrigin::Builtin);
        assert!(list.skipped.is_empty());
    }

    #[test]
    fn an_operator_type_round_trips_with_its_file_notices_and_load_error() {
        let flask = ContentType {
            name: "flask".into(),
            kind: SpaceKind::Service,
            slot_unit: Some(SlotUnit::Request),
            api_version: 1,
            definition_version: "1.0.0".into(),
            settings: BTreeMap::new(),
            origin: TypeOrigin::Operator,
            file: Some("flask.star".into()),
            unstable: vec!["setting(type = \"int\")".into()],
            load_error: Some("line 3: bad".into()),
        };
        round_trip(
            &ContentTypeList {
                items: vec![flask],
                skipped: vec![SkippedDefinition {
                    file: "broken.star".into(),
                    error: "no content_type".into(),
                }],
            },
            json!({"items": [{
                "name": "flask", "kind": "service", "slot_unit": "request",
                "api_version": 1, "definition_version": "1.0.0", "settings": {},
                "origin": "operator", "file": "flask.star",
                "unstable": ["setting(type = \"int\")"],
                "load_error": "line 3: bad"
            }], "skipped": [{"file": "broken.star", "error": "no content_type"}]}),
        );
    }

    #[test]
    fn a_check_request_and_its_result_round_trip() {
        let request = CheckRequest {
            source: "content_type()".into(),
            file: Some("flask.star".into()),
            project: Some(request()),
        };
        assert!(request.within_limits());
        let value = serde_json::to_value(&request).unwrap();
        assert_eq!(value["source"], "content_type()");
        assert_eq!(value["project"]["files"][0]["path"], "app.R");
        refuses_unknown::<CheckRequest>(value);
        let bare: CheckRequest = serde_json::from_value(json!({"source": "x"})).unwrap();
        assert!(bare.project.is_none());
        let large = CheckRequest {
            source: "x".repeat(MAX_DEFINITION_BYTES + 1),
            file: None,
            project: None,
        };
        assert!(!large.within_limits());

        round_trip(
            &CheckResult {
                errors: vec![CheckError {
                    line: Some(14),
                    message: "unexpected".into(),
                }],
                declaration: Some(CheckDeclaration {
                    name: "flask".into(),
                    kind: SpaceKind::Service,
                    slot_unit: Some(SlotUnit::Request),
                    api_version: 1,
                    definition_version: "1.0.0".into(),
                    settings: BTreeMap::new(),
                    unstable: Vec::new(),
                }),
                matched: Some(CheckMatch {
                    reason: "flask is locked".into(),
                    priority: 0,
                }),
                plan: Some(json!({"plan_version": 1})),
            },
            json!({
                "errors": [{"line": 14, "message": "unexpected"}],
                "declaration": {"name": "flask", "kind": "service", "slot_unit": "request",
                    "api_version": 1, "definition_version": "1.0.0", "settings": {},
                    "unstable": []},
                "match": {"reason": "flask is locked", "priority": 0},
                "plan": {"plan_version": 1}
            }),
        );
    }

    #[test]
    fn a_reload_answer_round_trips() {
        round_trip(
            &ReloadResponse {
                items: vec![
                    ReloadFile {
                        file: "flask.star".into(),
                        result: ReloadOutcome::Loaded,
                        error: None,
                        line: None,
                        content_type: Some("flask".into()),
                        notices: Vec::new(),
                    },
                    ReloadFile {
                        file: "old.star".into(),
                        result: ReloadOutcome::Skipped,
                        error: Some("wrong".into()),
                        line: Some(2),
                        content_type: None,
                        notices: Vec::new(),
                    },
                ],
            },
            json!({"items": [
                {"file": "flask.star", "result": "loaded", "type": "flask"},
                {"file": "old.star", "result": "skipped", "error": "wrong", "line": 2}
            ]}),
        );
    }

    #[test]
    fn content_type_paths_are_fixed() {
        assert_eq!(CHECK.path, "/api/v1/content-types/check");
        assert_eq!(RELOAD.path, "/api/v1/content-types/reload");
        assert_eq!(CHECK.method, Method::Post);
        assert_eq!(LIST.path, "/api/v1/content-types");
        assert_eq!(DETECT.path, "/api/v1/content-types/detect");
        assert_eq!(DETECT.method, Method::Post);
    }
}
