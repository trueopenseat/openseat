//! The spec an instance is started from, and the hash that decides when
//! running instances are replaced.

use crate::id::{InstanceId, SpaceId, VersionId};
use crate::plan::Plan;
use crate::settings::{Identity, Network};
use crate::units::ByteSize;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::PathBuf;

/// Limits of one instance.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Limits {
    #[serde(deserialize_with = "crate::units::float::deserialize")]
    pub cpu: f64,
    pub memory: ByteSize,
    pub pids: u32,
}

/// What a backend stores with an instance, so that a restarted Hub can adopt
/// it without asking the database.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstanceMetadata {
    pub instance_id: InstanceId,
    pub space_id: SpaceId,
    pub version_id: VersionId,
    pub spec_hash: String,
    /// Milliseconds since the Unix epoch, UTC.
    pub started_at: i64,
}

/// Everything a backend needs to start one instance. Placeholders are
/// already replaced.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InstanceSpec {
    pub instance_id: InstanceId,
    pub space_id: SpaceId,
    pub version_id: VersionId,
    pub command: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub workdir: PathBuf,
    pub bundle_path: PathBuf,
    pub env_path: PathBuf,
    pub interpreter_path: PathBuf,
    pub space_data_path: PathBuf,
    pub limits: Limits,
    pub network: Network,
    pub metadata: InstanceMetadata,
}

/// What the spec hash covers: everything whose change means running
/// instances no longer match what the space wants. Settings that affect only
/// dispatch (limits on instances, timeouts, assignment) are not in it.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct SpecHashInput<'a> {
    pub plan: &'a Plan,
    pub launch_command: Option<&'a [String]>,
    pub launch_env: &'a BTreeMap<String, String>,
    pub limits: &'a Limits,
    pub network: Network,
    pub identity: Identity,
    pub secrets_revision: u64,
    pub environment_key: &'a str,
    pub interpreter_path: &'a str,
    /// Variables the Hub provides that are the same for every instance of
    /// the space, such as `OPENSEAT_URL`.
    pub provided_env: &'a BTreeMap<String, String>,
}

/// The spec hash: SHA-256, as lower-case hexadecimal, over the canonical
/// JSON of the input. Canonical means object keys sorted and no white space.
pub fn spec_hash(input: &SpecHashInput<'_>) -> String {
    let value = serde_json::to_value(input).expect("a spec serialises to JSON");
    let mut canonical = Vec::new();
    write_canonical(&value, &mut canonical);
    let digest = Sha256::digest(&canonical);
    let mut hex = String::with_capacity(64);
    for byte in digest {
        hex.push_str(&format!("{byte:02x}"));
    }
    hex
}

/// Writes JSON with object keys sorted and no white space. The keys are
/// sorted here, not left to the JSON library, whose order depends on a build
/// feature that any dependency can switch on.
fn write_canonical(value: &serde_json::Value, out: &mut Vec<u8>) {
    use serde_json::Value;
    match value {
        Value::Array(items) => {
            out.push(b'[');
            for (n, item) in items.iter().enumerate() {
                if n > 0 {
                    out.push(b',');
                }
                write_canonical(item, out);
            }
            out.push(b']');
        }
        Value::Object(map) => {
            let mut entries: Vec<_> = map.iter().collect();
            entries.sort_by(|a, b| a.0.cmp(b.0));
            out.push(b'{');
            for (n, (key, item)) in entries.into_iter().enumerate() {
                if n > 0 {
                    out.push(b',');
                }
                out.extend(serde_json::to_vec(key).expect("a string serialises"));
                out.push(b':');
                write_canonical(item, out);
            }
            out.push(b'}');
        }
        scalar => out.extend(serde_json::to_vec(scalar).expect("a scalar serialises")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::*;
    use crate::settings::SpaceSettings;
    use crate::units::Duration;

    fn plan() -> Plan {
        Plan {
            plan_version: PLAN_VERSION,
            slot_unit: SlotUnit::Session,
            environment: EnvironmentPlan::PythonUv {
                lockfile: "uv.lock".into(),
                python: Some(">=3.12".into()),
            },
            launch: LaunchPlan {
                command: vec!["{env}/bin/shiny".into(), "run".into()],
                listen: Listen::UnixSocket,
                env: BTreeMap::new(),
                workdir: "{bundle}".into(),
            },
            readiness: Readiness::HttpGet {
                path: "/".into(),
                expect_status: vec![200],
                interval: Duration::from_secs(1),
                timeout: None,
            },
            routing: Routing { websocket: true },
            defaults: SpaceSettings::default(),
        }
    }

    struct Parts {
        plan: Plan,
        command: Option<Vec<String>>,
        env: BTreeMap<String, String>,
        limits: Limits,
        provided: BTreeMap<String, String>,
        secrets_revision: u64,
        environment_key: String,
    }

    type Change = Box<dyn Fn(&mut Parts)>;

    impl Parts {
        fn new() -> Self {
            Self {
                plan: plan(),
                command: None,
                env: BTreeMap::new(),
                limits: Limits {
                    cpu: 1.0,
                    memory: ByteSize::from_gib(2),
                    pids: 256,
                },
                provided: BTreeMap::new(),
                secrets_revision: 0,
                environment_key: "k1".into(),
            }
        }

        fn hash(&self) -> String {
            spec_hash(&SpecHashInput {
                plan: &self.plan,
                launch_command: self.command.as_deref(),
                launch_env: &self.env,
                limits: &self.limits,
                network: Network::Allow,
                identity: Identity::Header,
                secrets_revision: self.secrets_revision,
                environment_key: &self.environment_key,
                interpreter_path: "/usr/bin/python3.13",
                provided_env: &self.provided,
            })
        }
    }

    #[test]
    fn the_hash_is_stable() {
        let hash = Parts::new().hash();
        assert_eq!(hash.len(), 64);
        assert_eq!(hash, Parts::new().hash());
        // A change to this value means every running instance of every
        // space would be replaced on upgrade. Change it only on purpose.
        assert_eq!(
            hash,
            "6fccdf7322f2a580c9ce947045ea21533657dbfc8e82a512578311c0176e6d1d"
        );
    }

    #[test]
    fn each_covered_part_changes_the_hash() {
        let base = Parts::new().hash();
        let changes: Vec<Change> = vec![
            Box::new(|p| p.plan.launch.command.push("--reload".into())),
            Box::new(|p| p.command = Some(vec!["python".into()])),
            Box::new(|p| {
                p.env.insert("A".into(), "1".into());
            }),
            Box::new(|p| p.limits.memory = ByteSize::from_gib(4)),
            Box::new(|p| p.secrets_revision = 1),
            Box::new(|p| p.environment_key = "k2".into()),
            Box::new(|p| {
                p.provided
                    .insert("OPENSEAT_URL".into(), "https://a.example".into());
            }),
        ];
        for (n, change) in changes.iter().enumerate() {
            let mut parts = Parts::new();
            change(&mut parts);
            assert_ne!(parts.hash(), base, "case {n}");
        }
    }

    #[test]
    fn the_order_of_variables_does_not_matter() {
        let mut a = Parts::new();
        a.env.insert("A".into(), "1".into());
        a.env.insert("B".into(), "2".into());
        let mut b = Parts::new();
        b.env.insert("B".into(), "2".into());
        b.env.insert("A".into(), "1".into());
        assert_eq!(a.hash(), b.hash());
    }
}
