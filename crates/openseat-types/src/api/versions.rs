//! Versions of a space, and rolling back to one.

use super::{Method, Route, Timestamp, path};
use crate::id::{BundleId, SpaceName, VersionId};
use serde::{Deserialize, Serialize};

/// `GET /spaces/{name}/versions`. `collaborator`, scope `read`. Query
/// [`super::PageQuery`]; answers `200` with a page of [`Version`], newest
/// first.
pub const LIST: Route = Route::new(Method::Get, "/api/v1/spaces/{name}/versions");

/// `POST /spaces/{name}/versions/{number}/activate`. `collaborator`, scope
/// `deploy`. Body [`ActivateVersion`]; answers `202` with a
/// [`super::changes::Change`] of kind `rollback`.
pub const ACTIVATE: Route = Route::new(
    Method::Post,
    "/api/v1/spaces/{name}/versions/{number}/activate",
);

/// The path the versions of a space are listed from.
pub fn versions_path(space: &SpaceName) -> String {
    path(&LIST, &[space.as_str()])
}

/// The path that activates a version.
pub fn activate_path(space: &SpaceName, number: u32) -> String {
    path(&ACTIVATE, &[space.as_str(), &number.to_string()])
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Version {
    pub id: VersionId,
    /// Counted per space, from 1.
    pub number: u32,
    pub bundle_id: BundleId,
    /// Whether this is the version the space serves.
    pub active: bool,
    /// The interpreter it runs with, for example `3.12.4`.
    pub interpreter_version: Option<String>,
    /// The repository, ref and commit of a version deployed from a source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<super::sources::DeployedSource>,
    /// What started the deployment that made it (stage 3a).
    #[serde(default)]
    pub trigger: super::deployments::DeploymentTrigger,
    pub created_at: Timestamp,
    /// The backend it was made on (stage 4). Absent for a version made
    /// before the backend was recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<String>,
    /// The image it runs on, on a backend with images (stage 4.3).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<super::images::ImageRef>,
    /// Set when a newer release wrote this version and this release cannot
    /// read its plan, settings or parameters: the version is listed, and
    /// is not run or activated here. It names what is not understood.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_understood: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActivateVersion {
    /// Keep the space's current settings. When false, the settings the
    /// version was deployed with come back as well.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub keep_settings: bool,
}

#[cfg(test)]
mod tests {
    use super::super::testing::*;
    use super::*;
    use serde_json::json;

    #[test]
    fn a_version_round_trips() {
        round_trip(
            &Version {
                id: "0193a5b0-0000-7000-8000-000000000060".parse().unwrap(),
                number: 4,
                bundle_id: "0193a5b0-0000-7000-8000-000000000030".parse().unwrap(),
                active: true,
                interpreter_version: Some("4.4.1".into()),
                source: None,
                trigger: super::super::deployments::DeploymentTrigger::Follow,
                created_at: ts("2026-11-29T12:00:00Z"),
                backend: None,
                image: None,
                not_understood: None,
            },
            json!({
                "id": "0193a5b0-0000-7000-8000-000000000060", "number": 4,
                "bundle_id": "0193a5b0-0000-7000-8000-000000000030", "active": true,
                "interpreter_version": "4.4.1", "trigger": "follow", "created_at": "2026-11-29T12:00:00.000Z"
            }),
        );
        round_trip(
            &Version {
                id: "0193a5b0-0000-7000-8000-000000000060".parse().unwrap(),
                number: 5,
                bundle_id: "0193a5b0-0000-7000-8000-000000000030".parse().unwrap(),
                active: false,
                interpreter_version: None,
                source: None,
                trigger: super::super::deployments::DeploymentTrigger::Rebuild,
                created_at: ts("2026-11-29T12:00:00Z"),
                backend: Some("default".into()),
                image: None,
                not_understood: None,
            },
            json!({
                "id": "0193a5b0-0000-7000-8000-000000000060", "number": 5,
                "bundle_id": "0193a5b0-0000-7000-8000-000000000030", "active": false,
                "interpreter_version": null, "trigger": "rebuild",
                "created_at": "2026-11-29T12:00:00.000Z", "backend": "default"
            }),
        );
    }

    #[test]
    fn activating_round_trips_and_refuses_unknown_fields() {
        round_trip(&ActivateVersion::default(), json!({}));
        round_trip(
            &ActivateVersion {
                keep_settings: true,
            },
            json!({"keep_settings": true}),
        );
        refuses_unknown::<ActivateVersion>(json!({}));
    }

    #[test]
    fn version_paths_name_the_space_and_the_number() {
        let space: SpaceName = "sales".parse().unwrap();
        assert_eq!(versions_path(&space), "/api/v1/spaces/sales/versions");
        assert_eq!(
            activate_path(&space, 3),
            "/api/v1/spaces/sales/versions/3/activate"
        );
    }
}
