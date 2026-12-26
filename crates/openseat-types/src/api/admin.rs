//! `GET /admin/status`: what an operator checks first.

use super::meta::ContentMode;
use super::versions::Program;
use super::{Method, Route, Timestamp};
use crate::config::{BackendKind, Protection};
use crate::galaxies::GalaxyName;
use crate::id::SpaceName;
use crate::units::ByteSize;
use serde::{Deserialize, Serialize};

/// `GET /admin/status`. `admin`, scope `admin`. Answers `200` with
/// [`AdminStatus`].
pub const STATUS: Route = Route::new(Method::Get, "/api/v1/admin/status");

/// `GET /admin/binaries`. `admin`, scope `admin`. Query
/// [`super::PageQuery`]; answers `200` with a page of [`UploadedProgram`], by
/// the name of the space: the spaces that the caller may open and whose
/// active version is a program its publisher uploaded.
pub const BINARIES: Route = Route::new(Method::Get, "/api/v1/admin/binaries");

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeStatus {
    /// The node's name (`node.name`): `local` on SQLite; on PostgreSQL the
    /// name set, or the one made from the host's name.
    pub id: String,
    /// The host's name as the operating system reports it.
    pub host: String,
    /// For example `ubuntu 24.04 x86_64`.
    pub platform: String,
}

/// One protection of core §8 on this backend.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProtectionStatus {
    pub name: Protection,
    /// Whether it is in effect.
    pub present: bool,
    /// Whether the configuration requires it.
    pub required: bool,
    /// Whether the backend declares it not established yet: a deployment
    /// that requires it is refused as pending, whatever was decided
    /// before. `present` is then false.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pending: bool,
    /// When the state shown, or the last decided state behind a pending
    /// one, was decided: the later of its times for instances and for
    /// builds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decided_at: Option<super::Timestamp>,
    /// Why the safeguards hold it missing or partial, for instances or
    /// for builds, as they read it: also while the backend declares it
    /// pending or present again and no probe that found so was recorded,
    /// or when the last recorded check cannot be read. `present` is then
    /// false.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub held_missing: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackendStatus {
    pub name: String,
    pub kind: BackendKind,
    pub protections: Vec<ProtectionStatus>,
    /// Whether instances can be started: no required protection is missing.
    pub ready: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DatabaseStatus {
    /// `sqlite`, or `postgres` (stage 5).
    pub kind: String,
    pub available: bool,
    /// The number of the newest migration applied.
    pub schema_version: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VersionsStatus {
    pub hub: String,
    pub api: Vec<String>,
    pub project_schema: Vec<u32>,
    pub plan: u32,
    pub uv: Option<String>,
    pub renv: Option<String>,
}

/// How much of the host budget is in use.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostBudget {
    pub instances: u32,
    pub max_instances: u32,
    /// The sum of the memory limits of running instances.
    pub memory: ByteSize,
    /// `null` when `limits.host_memory` is unset and memory is not checked.
    pub max_memory: Option<ByteSize>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdminStatus {
    pub node: NodeStatus,
    pub backend: BackendStatus,
    pub database: DatabaseStatus,
    pub versions: VersionsStatus,
    pub host_budget: HostBudget,
    pub content_mode: ContentMode,
    /// What an operator should know: a shortened `isolation.require`, the
    /// `same-origin` mode, a testing-only backend.
    pub warnings: Vec<String>,
    /// Every backend (stage 4). `backend` above is the default one.
    #[serde(default)]
    pub backends: Vec<super::backends::BackendInfo>,
    /// The environments held because they could not be put right: no
    /// start or deployment uses them until the Hub puts them right
    /// (C129(1), (3)).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub environments_held: Vec<HeldEnvironment>,
    /// The spaces that serve an uploaded program while the operator's
    /// switch `rust.allow_binary` is off (RS-29), of those that the caller
    /// may open. They go on running.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub uploaded_programs_switched_off: Vec<SpaceName>,
    /// The galaxies with no enabled account that is an owner itself, by
    /// name, of those that the caller may open. An administrator gives each
    /// a new owner.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ownerless: Vec<GalaxyName>,
    /// The parts of this answer that could not be read: the gate of
    /// `hub.lock` was shut, or the read did not answer in time (C89, C105). Each
    /// is named by its place in the answer (`database`, `versions.uv`,
    /// `backends`, `warnings`, `uploaded_programs_switched_off`,
    /// `ownerless`; `backends` also covers the entries the database records
    /// and the configuration no longer has, which are left out); what such a
    /// part shows is not known, and a warning says why.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unknown: Vec<String>,
}

/// A space that serves a program its publisher uploaded.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UploadedProgram {
    pub space: SpaceName,
    /// The number of the version it serves.
    pub version: u32,
    pub program: Program,
    /// The name of the account that deployed it; `null` when the account is
    /// gone.
    pub deployed_by: Option<String>,
    pub deployed_at: Timestamp,
}

/// An environment key held because it could not be put right.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeldEnvironment {
    /// The key: the name of its directory under `envs`.
    pub key: String,
    /// The backend that puts it right; `null` when it is not known.
    pub backend: Option<String>,
    /// The last error.
    pub code: crate::error::ErrorCode,
    pub message: String,
    /// The first failure.
    pub since: super::Timestamp,
    /// How many times putting it right failed.
    pub tries: u64,
}

#[cfg(test)]
mod tests {
    use super::super::testing::*;
    use super::*;
    use serde_json::json;

    #[test]
    fn the_status_round_trips() {
        let status = AdminStatus {
            node: NodeStatus {
                id: "local".into(),
                host: "hub01".into(),
                platform: "ubuntu 24.04 x86_64".into(),
            },
            backend: BackendStatus {
                name: "default".into(),
                kind: BackendKind::Systemd,
                protections: vec![
                    ProtectionStatus {
                        name: Protection::FsIsolation,
                        present: true,
                        required: true,
                        pending: false,
                        decided_at: None,
                        held_missing: None,
                    },
                    ProtectionStatus {
                        name: Protection::NetworkPolicy,
                        present: false,
                        required: false,
                        pending: true,
                        decided_at: None,
                        held_missing: Some("one user".into()),
                    },
                ],
                ready: true,
            },
            database: DatabaseStatus {
                kind: "sqlite".into(),
                available: true,
                schema_version: 1,
            },
            versions: VersionsStatus {
                hub: "0.1.0".into(),
                api: vec!["v1".into()],
                project_schema: vec![1],
                plan: 1,
                uv: Some("0.11.0".into()),
                renv: None,
            },
            host_budget: HostBudget {
                instances: 12,
                max_instances: 200,
                memory: ByteSize::from_gib(24),
                max_memory: None,
            },
            content_mode: ContentMode::Subdomain,
            warnings: vec!["isolation.require does not list network_policy".into()],
            backends: Vec::new(),
            environments_held: Vec::new(),
            uploaded_programs_switched_off: Vec::new(),
            ownerless: Vec::new(),
            unknown: Vec::new(),
        };
        round_trip(
            &status,
            json!({
                "node": {"id": "local", "host": "hub01", "platform": "ubuntu 24.04 x86_64"},
                "backend": {
                    "name": "default", "kind": "systemd",
                    "protections": [
                        {"name": "fs_isolation", "present": true, "required": true},
                        {"name": "network_policy", "present": false, "required": false,
                         "pending": true, "held_missing": "one user"}
                    ],
                    "ready": true
                },
                "database": {"kind": "sqlite", "available": true, "schema_version": 1},
                "versions": {"hub": "0.1.0", "api": ["v1"], "project_schema": [1],
                    "plan": 1, "uv": "0.11.0", "renv": null},
                "host_budget": {"instances": 12, "max_instances": 200,
                    "memory": "24GiB", "max_memory": null},
                "content_mode": "subdomain",
                "warnings": ["isolation.require does not list network_policy"],
                "backends": []
            }),
        );
        let held = HeldEnvironment {
            key: "ab".repeat(32),
            backend: Some("default".into()),
            code: crate::error::ErrorCode::RestoreBuildNoteUnknown,
            message: "the note is not understood".into(),
            since: super::super::Timestamp::from_millis(1_700_000_000_000),
            tries: 3,
        };
        round_trip(
            &held,
            json!({"key": "ab".repeat(32), "backend": "default",
                "code": "restore.build_note_unknown",
                "message": "the note is not understood",
                "since": "2023-11-14T22:13:20.000Z", "tries": 3}),
        );
        // The parts that could not be read are named, and only then.
        let unread = AdminStatus {
            unknown: vec!["database".into()],
            ..status
        };
        let said = serde_json::to_value(&unread).unwrap();
        assert_eq!(said["unknown"], json!(["database"]));
        assert!(said.get("uploaded_programs_switched_off").is_none());
        let back: AdminStatus = serde_json::from_value(said).unwrap();
        assert_eq!(back, unread);
        // The spaces with an uploaded program are named while the switch is
        // off, and only then.
        let off = AdminStatus {
            uploaded_programs_switched_off: vec!["sales".parse().unwrap()],
            ..unread
        };
        let said = serde_json::to_value(&off).unwrap();
        assert_eq!(said["uploaded_programs_switched_off"], json!(["sales"]));
        assert_eq!(serde_json::from_value::<AdminStatus>(said).unwrap(), off);
        assert_eq!(STATUS.path, "/api/v1/admin/status");
        assert_eq!(BINARIES.path, "/api/v1/admin/binaries");
    }

    #[test]
    fn an_uploaded_program_round_trips() {
        round_trip(
            &UploadedProgram {
                space: "sales".parse().unwrap(),
                version: 3,
                program: Program::Uploaded {
                    sha256: "ab".repeat(32),
                    size: 1024,
                    arch: "x86_64".into(),
                    linking: "static-pie".into(),
                    glibc: None,
                },
                deployed_by: Some("pub-owner".into()),
                deployed_at: Timestamp::from_millis(1_700_000_000_000),
            },
            json!({"space": "sales", "version": 3,
                "program": {"kind": "uploaded", "sha256": "ab".repeat(32), "size": 1024,
                    "arch": "x86_64", "linking": "static-pie", "glibc": null},
                "deployed_by": "pub-owner", "deployed_at": "2023-11-14T22:13:20.000Z"}),
        );
    }
}
