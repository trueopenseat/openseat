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
}

/// The installed content types. There are few, so the list is not paged.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContentTypeList {
    pub items: Vec<ContentType>,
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
            },
            json!({"items": [{
                "name": "fastapi", "kind": "service", "slot_unit": "request",
                "api_version": 1, "definition_version": "1.0.0",
                "settings": {
                    "entrypoint": {"type": "string", "default": "main:app",
                        "doc": "module:object of the ASGI application"},
                    "python": {"type": "version", "default": null, "doc": null}
                }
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
    fn content_type_paths_are_fixed() {
        assert_eq!(LIST.path, "/api/v1/content-types");
        assert_eq!(DETECT.path, "/api/v1/content-types/detect");
        assert_eq!(DETECT.method, Method::Post);
    }
}
