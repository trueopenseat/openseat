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

/// Where the program of a version without an interpreter came from.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Program {
    /// The Hub built it from the source in the bundle.
    Built {
        /// The toolchain it was built with, for example `1.97.0`; `null`
        /// when it is not known.
        toolchain: Option<String>,
    },
    /// The Hub built it with Mix, as a release that holds Erlang. An older
    /// program reads it as [`Program::Unknown`].
    Elixir {
        /// The version of Elixir, for example `1.18.4`; `null` when it is
        /// not known.
        elixir: Option<String>,
        /// The version of Erlang/OTP, for example `27.3.4`; `null` when it
        /// is not known.
        otp: Option<String>,
    },
    /// The publisher uploaded it: the Hub did not build it, and says what
    /// it read from the file.
    Uploaded {
        /// The SHA-256 of the file, in hexadecimal.
        sha256: String,
        /// Its size in bytes.
        size: u64,
        /// For example `x86_64`.
        arch: String,
        /// `static`, `static-pie` or `dynamic`.
        linking: String,
        /// The lowest glibc it runs with, for example `2.34`; `null` for a
        /// static program.
        glibc: Option<String>,
    },
    /// A kind this release does not know: a newer Hub wrote it. The version
    /// is still listed; what the Hub said of the program is not kept.
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Version {
    pub id: VersionId,
    /// Counted per space, from 1.
    pub number: u32,
    pub bundle_id: BundleId,
    /// Whether this is the version the space serves.
    pub active: bool,
    /// The interpreter it runs with, for example `3.12.4`, or the toolchain
    /// its program was built with. For Elixir it names both versions, as
    /// `1.18.4 (Erlang/OTP 27.3.4)`; [`Program::Elixir`] has each by itself.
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
    /// Where its program came from. Absent for a version that runs with an
    /// interpreter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub program: Option<Program>,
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
                program: None,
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
                program: None,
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
    fn a_version_says_where_its_program_came_from() {
        let version = |program| Version {
            id: "0193a5b0-0000-7000-8000-000000000060".parse().unwrap(),
            number: 6,
            bundle_id: "0193a5b0-0000-7000-8000-000000000030".parse().unwrap(),
            active: true,
            interpreter_version: None,
            source: None,
            trigger: super::super::deployments::DeploymentTrigger::Follow,
            created_at: ts("2026-11-29T12:00:00Z"),
            backend: None,
            image: None,
            not_understood: None,
            program,
        };
        // As a release before this one wrote it: without the field.
        let old = json!({
            "id": "0193a5b0-0000-7000-8000-000000000060", "number": 6,
            "bundle_id": "0193a5b0-0000-7000-8000-000000000030", "active": true,
            "interpreter_version": null, "trigger": "follow",
            "created_at": "2026-11-29T12:00:00.000Z"
        });
        round_trip(&version(None), old.clone());
        let with = |program: serde_json::Value| {
            let mut value = old.clone();
            value["program"] = program;
            value
        };
        round_trip(
            &version(Some(Program::Built {
                toolchain: Some("1.97.0".into()),
            })),
            with(json!({"kind": "built", "toolchain": "1.97.0"})),
        );
        round_trip(
            &version(Some(Program::Uploaded {
                sha256: "ab".repeat(32),
                size: 4_194_304,
                arch: "x86_64".into(),
                linking: "dynamic".into(),
                glibc: Some("2.34".into()),
            })),
            with(json!({
                "kind": "uploaded", "sha256": "ab".repeat(32), "size": 4_194_304,
                "arch": "x86_64", "linking": "dynamic", "glibc": "2.34"
            })),
        );
        round_trip(
            &version(Some(Program::Elixir {
                elixir: Some("1.18.4".into()),
                otp: None,
            })),
            with(json!({"kind": "elixir", "elixir": "1.18.4", "otp": null})),
        );
        // A static program needs no glibc, and says so.
        round_trip(
            &version(Some(Program::Uploaded {
                sha256: "cd".repeat(32),
                size: 1,
                arch: "aarch64".into(),
                linking: "static".into(),
                glibc: None,
            })),
            with(json!({
                "kind": "uploaded", "sha256": "cd".repeat(32), "size": 1,
                "arch": "aarch64", "linking": "static", "glibc": null
            })),
        );
        // A kind of a later Hub does not keep an older command line from
        // reading the list.
        let later: Version = serde_json::from_value(with(json!({
            "kind": "fetched", "from": "a registry", "size": 1
        })))
        .unwrap();
        assert_eq!(later, version(Some(Program::Unknown)));
        round_trip(
            &version(Some(Program::Unknown)),
            with(json!({"kind": "unknown"})),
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
