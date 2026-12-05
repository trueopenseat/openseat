//! The images of the backends that run content in images (stage 4.3, §5
//! of the plan): what the Hub found in each, and which ids versions still
//! need.

use super::{Method, Route};
use serde::{Deserialize, Serialize};
use std::fmt;

/// `GET /admin/images`. `admin`, scope `admin`. Answers `200` with a list
/// of [`ImageInfo`], one per configured image, in the order of the
/// configuration. Mounted from piece 4.3-D and answering `501` until
/// piece 4.3-I gives it its handler.
pub const LIST: Route = Route::new(Method::Get, "/api/v1/admin/images");

/// Whether an image id may be chosen for a deployment.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImageState {
    /// Its self-test passed: it may be chosen.
    Usable,
    /// The shim does not run in it, an interpreter is missing or reports
    /// another version, or its architecture is not the host's. It is not
    /// chosen (`backend.image_unusable`).
    Unusable,
    /// A value this program does not know, from a newer Hub: a client
    /// reads it instead of failing. The Hub never stores or sends it.
    #[serde(other)]
    Unknown,
}

impl ImageState {
    pub const fn as_str(self) -> &'static str {
        match self {
            ImageState::Usable => "usable",
            ImageState::Unusable => "unusable",
            ImageState::Unknown => "unknown",
        }
    }

    /// The state a stored text names. `unknown` is never stored.
    pub fn parse(text: &str) -> Option<ImageState> {
        [ImageState::Usable, ImageState::Unusable]
            .into_iter()
            .find(|s| s.as_str() == text)
    }
}

impl fmt::Display for ImageState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One configured image.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageInfo {
    /// The configured name.
    pub name: String,
    /// The configured reference.
    pub reference: String,
    /// The id the reference resolves to now. `None` when the runtime does
    /// not have the image.
    pub current: Option<ImageIdInfo>,
    /// Earlier ids of the name that stored versions still need, oldest
    /// first.
    #[serde(default)]
    pub older: Vec<ImageIdInfo>,
}

/// One image id, with what the Hub found in it and what needs it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageIdInfo {
    pub id: String,
    pub state: ImageState,
    /// Why it is `unusable`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub os: String,
    pub os_version: String,
    pub arch: String,
    /// The stored versions on the id.
    pub versions: u64,
    /// The spaces those versions belong to.
    pub spaces: u64,
}

/// The image a version or a deployment runs on: its configured name and
/// its id.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageRef {
    pub name: String,
    pub id: String,
}

#[cfg(test)]
mod tests {
    use super::super::testing::*;
    use super::*;
    use serde_json::json;

    #[test]
    fn the_list_shows_each_name_its_current_id_and_the_older_ones() {
        let id = |id: &str, state: ImageState, versions: u64| ImageIdInfo {
            id: id.to_owned(),
            state,
            reason: (state == ImageState::Unusable).then(|| "no python3.12".to_owned()),
            os: "ubuntu".to_owned(),
            os_version: "24.04".to_owned(),
            arch: "x86_64".to_owned(),
            versions,
            spaces: versions.min(1),
        };
        round_trip(
            &vec![ImageInfo {
                name: "default".into(),
                reference: "localhost/openseat/python:2026-11".into(),
                current: Some(id("sha256:bb", ImageState::Unusable, 0)),
                older: vec![id("sha256:aa", ImageState::Usable, 3)],
            }],
            json!([{
                "name": "default",
                "reference": "localhost/openseat/python:2026-11",
                "current": {
                    "id": "sha256:bb", "state": "unusable", "reason": "no python3.12",
                    "os": "ubuntu", "os_version": "24.04", "arch": "x86_64",
                    "versions": 0, "spaces": 0
                },
                "older": [{
                    "id": "sha256:aa", "state": "usable",
                    "os": "ubuntu", "os_version": "24.04", "arch": "x86_64",
                    "versions": 3, "spaces": 1
                }]
            }]),
        );
        assert_eq!(LIST.path, "/api/v1/admin/images");
        assert_eq!(LIST.method, Method::Get);
    }

    #[test]
    fn a_state_a_newer_hub_adds_is_read_and_never_stored() {
        let read: ImageState = serde_json::from_value(json!("quarantined")).unwrap();
        assert_eq!(read, ImageState::Unknown);
        assert_eq!(ImageState::parse("usable"), Some(ImageState::Usable));
        assert_eq!(ImageState::parse("unusable"), Some(ImageState::Unusable));
        assert_eq!(ImageState::parse("unknown"), None);
    }

    #[test]
    fn an_image_reference_has_a_name_and_an_id() {
        round_trip(
            &ImageRef {
                name: "default".into(),
                id: "sha256:aa".into(),
            },
            json!({"name": "default", "id": "sha256:aa"}),
        );
    }
}
