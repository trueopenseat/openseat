//! What the deployer takes from the server configuration.

use crate::bundle::BundleLimits;
use openseat_content::Platform;
use openseat_exec::Protection;
use openseat_types::api::meta::ContentMode;
use openseat_types::config::HubConfig;
use openseat_types::settings::{OperatorLimits, ServerDefaults};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

/// How a space's primary address is made from its name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AddressRule {
    /// `<scheme>://<space>.<domain>/`.
    Subdomain { scheme: String, domain: String },
    /// `<origin>/s/<space>/`, for the development mode in which spaces
    /// share the Hub's own host.
    SameOrigin { origin: String },
}

/// A space's primary address.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpaceAddress {
    /// `OPENSEAT_URL`: the full URL, ending with `/`.
    pub url: String,
    /// `OPENSEAT_BASE_PATH` and `{base_path}`: empty at the root of a host.
    pub base_path: String,
}

impl AddressRule {
    pub fn address(&self, space: &str) -> SpaceAddress {
        match self {
            AddressRule::Subdomain { scheme, domain } => SpaceAddress {
                url: format!("{scheme}://{space}.{domain}/"),
                base_path: String::new(),
            },
            AddressRule::SameOrigin { origin } => {
                let base_path = openseat_types::api::meta::same_origin_base_path(space);
                SpaceAddress {
                    url: format!("{origin}{base_path}/"),
                    base_path,
                }
            }
        }
    }
}

/// The longest each step of a deployment may take.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StepTimeouts {
    /// Waiting for another deployment of the space, with `--wait`.
    pub queue: Duration,
    pub plan: Duration,
    /// The whole restore; one build is also limited by `builds.timeout`.
    pub restore: Duration,
    /// Added to the space's `startup_timeout` for the start phase. The
    /// dispatcher applies `startup_timeout` itself; this is what remains
    /// for stopping the failed instance and reading its output.
    pub start_margin: Duration,
    pub activate: Duration,
    /// How long a change waits for its new instance, beyond
    /// `startup_timeout`.
    pub change_margin: Duration,
}

impl Default for StepTimeouts {
    fn default() -> Self {
        Self {
            queue: Duration::from_secs(30 * 60),
            plan: Duration::from_secs(60),
            restore: Duration::from_secs(35 * 60),
            start_margin: Duration::from_secs(60),
            activate: Duration::from_secs(60),
            change_margin: Duration::from_secs(60),
        }
    }
}

/// How long things are kept: the `[retention]` table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RetentionPeriods {
    pub env_unused: Duration,
    pub logs: Duration,
    pub events: Duration,
    /// A bundle no version uses is kept this long after its upload, so
    /// that the deployment that follows an upload finds it.
    pub unused_bundle: Duration,
}

/// Everything the deployer is configured with.
#[derive(Clone, Debug, PartialEq)]
pub struct DeployConfig {
    /// The node that carries deployments out; stored with each.
    pub node_id: String,
    pub bundle_limits: BundleLimits,
    pub operator_limits: OperatorLimits,
    pub server_defaults: ServerDefaults,
    /// `defaults.env`: variables every instance gets, the lowest of the
    /// five sources.
    pub default_env: BTreeMap<String, String>,
    pub address: AddressRule,
    /// What a content type's `plan` function is told about the host.
    pub platform: Platform,
    /// The protections a backend must have before an instance is started.
    pub required_protections: Vec<Protection>,
    pub timeouts: StepTimeouts,
    pub retention: RetentionPeriods,
    /// The tools the operator lists (`[[tools.installed]]`): name to the
    /// directory that holds the program.
    pub tools: BTreeMap<String, PathBuf>,
    pub runs: RunLimits,
}

/// The server's limits on runs of jobs, and the times the runner keeps.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RunLimits {
    /// `limits.concurrent_runs`: runs across the server at once.
    pub concurrent: u32,
    /// `limits.runs_per_space`: runs of one space at once.
    pub per_space: u32,
    /// `limits.run_queue`: runs of one space that may wait.
    pub queue: u32,
    /// How long the first retry waits; each later one waits twice as long.
    pub retry_backoff: Duration,
    /// How often a run that is going is looked at.
    pub poll: Duration,
    /// How long a run that is stopped has to end by itself.
    pub stop_grace: Duration,
    /// An output is deleted no sooner than this after it stopped being
    /// current, so that a page being loaded finds its files.
    pub output_grace: Duration,
    /// The most a run may write to its log, in bytes. A run that writes
    /// more is stopped and its log is cut at this length.
    pub log_limit: u64,
    /// How often the removal of a run's directories is tried again after
    /// it failed, and how long the first of those waits; each later one
    /// waits twice as long.
    pub remove_retries: u32,
    pub remove_backoff: Duration,
    /// The most directories of runs one sweep removes.
    pub sweep_batch: usize,
}

impl Default for RunLimits {
    fn default() -> Self {
        Self {
            concurrent: 4,
            per_space: 2,
            queue: 10,
            retry_backoff: Duration::from_secs(30),
            poll: Duration::from_millis(500),
            stop_grace: Duration::from_secs(10),
            output_grace: Duration::from_secs(10 * 60),
            log_limit: 64 * 1024 * 1024,
            remove_retries: 6,
            remove_backoff: Duration::from_secs(2),
            sweep_batch: 100,
        }
    }
}

impl DeployConfig {
    /// The deployer's settings from the server configuration.
    pub fn from_hub(config: &HubConfig, node_id: impl Into<String>) -> Self {
        let scheme = if config.server.allow_insecure_cookies {
            "http"
        } else {
            "https"
        };
        let address = match config.content.mode {
            ContentMode::Subdomain => AddressRule::Subdomain {
                scheme: scheme.to_owned(),
                domain: config
                    .content
                    .domain
                    .clone()
                    .unwrap_or_else(|| config.server.hub_host.clone()),
            },
            ContentMode::SameOrigin => AddressRule::SameOrigin {
                origin: format!("{scheme}://{}", config.server.hub_host),
            },
        };
        let host = openseat_exec::env::Platform::detect();
        let required = config.required_protections(config.default_backend());
        let timeouts = StepTimeouts {
            restore: config.builds.timeout.as_std() + Duration::from_secs(5 * 60),
            ..StepTimeouts::default()
        };
        Self {
            node_id: node_id.into(),
            bundle_limits: BundleLimits {
                archive_bytes: config.limits.bundle_size.as_bytes(),
                // The configuration has one size. It limits the archive
                // and, separately, what the archive unpacks to.
                expanded_bytes: config.limits.bundle_size.as_bytes(),
                files: u64::from(config.limits.bundle_files),
            },
            operator_limits: config.operator_limits(),
            server_defaults: config.server_defaults(),
            default_env: config.defaults.env.clone(),
            address,
            platform: Platform {
                os: host.os,
                os_version: host.os_version,
                arch: host.arch,
                python_versions: config
                    .interpreters
                    .python
                    .iter()
                    .map(|i| i.version.clone())
                    .collect(),
                r_versions: config
                    .interpreters
                    .r
                    .iter()
                    .map(|i| i.version.clone())
                    .collect(),
                tools: config
                    .tools
                    .installed
                    .iter()
                    .map(|t| t.name.clone())
                    .collect(),
            },
            required_protections: Protection::ALL
                .into_iter()
                .filter(|p| required.iter().any(|r| r.as_str() == p.as_str()))
                .collect(),
            timeouts,
            retention: RetentionPeriods {
                env_unused: config.retention.env_unused.as_std(),
                logs: config.retention.logs.as_std(),
                events: config.retention.events.as_std(),
                unused_bundle: Duration::from_secs(24 * 60 * 60),
            },
            tools: config
                .tools
                .installed
                .iter()
                .map(|t| (t.name.clone(), t.path.clone()))
                .collect(),
            runs: RunLimits {
                concurrent: config.limits.concurrent_runs,
                per_space: config.limits.runs_per_space,
                queue: config.limits.run_queue,
                ..RunLimits::default()
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_follow_the_content_mode() {
        let sub = AddressRule::Subdomain {
            scheme: "https".into(),
            domain: "apps.example.com".into(),
        };
        assert_eq!(
            sub.address("sales"),
            SpaceAddress {
                url: "https://sales.apps.example.com/".into(),
                base_path: String::new(),
            }
        );
        let same = AddressRule::SameOrigin {
            origin: "http://localhost:8080".into(),
        };
        assert_eq!(
            same.address("sales"),
            SpaceAddress {
                url: "http://localhost:8080/s/sales/".into(),
                base_path: "/s/sales".into(),
            }
        );
    }

    #[test]
    fn the_server_configuration_gives_limits_and_protections() {
        let mut hub = HubConfig::default();
        hub.content.domain = Some("apps.example.com".into());
        hub.defaults
            .env
            .insert("HTTPS_PROXY".into(), "http://proxy:3128".into());
        let config = DeployConfig::from_hub(&hub, "node-1");
        assert_eq!(config.node_id, "node-1");
        assert_eq!(config.bundle_limits.files, 50_000);
        assert_eq!(config.bundle_limits.archive_bytes, 1 << 30);
        assert_eq!(config.default_env["HTTPS_PROXY"], "http://proxy:3128");
        assert_eq!(
            config.address.address("a").url,
            "https://a.apps.example.com/"
        );
        // The default backend is systemd, which requires what
        // `isolation.require` lists.
        assert_eq!(
            config.required_protections.len(),
            hub.isolation.require.len()
        );
        assert!(config.timeouts.restore > hub.builds.timeout.as_std());
    }
}
