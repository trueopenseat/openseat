//! What the deployer takes from the server configuration.

use crate::bundle::BundleLimits;
use openseat_content::Platform;
use openseat_types::api::addresses::AddressKind;
use openseat_types::api::meta::ContentMode;
use openseat_types::config::{BackendKind, CacheConfig, HubConfig, IdRange, RustConfig};
use openseat_types::settings::{OperatorLimits, ServerDefaults};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

/// How an address of a space is written as a URL.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AddressRule {
    /// `<scheme>://<address>.<domain>/`.
    Subdomain { scheme: String, domain: String },
    /// `<origin>/s/<address>/`, for the development mode in which spaces
    /// share the Hub's own host.
    SameOrigin { origin: String },
    /// `content.mode = "host"`: `<origin>/s/<space>/` for the address made
    /// from a space's name and `<origin>/<alias>/` for an alias, where
    /// `origin` is the content host's.
    Host { origin: String },
}

/// The address of a space that its instances are told: the one in
/// `OPENSEAT_URL`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PrimaryAddress {
    /// The address's value: the space's name, an alias or a domain.
    pub value: String,
    pub kind: AddressKind,
}

impl PrimaryAddress {
    /// The address made from the space's name.
    pub fn generated(name: &str) -> Self {
        Self {
            value: name.to_owned(),
            kind: AddressKind::Generated,
        }
    }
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
    pub fn address(&self, address: &PrimaryAddress) -> SpaceAddress {
        let value = address.value.as_str();
        if address.kind == AddressKind::Domain {
            // A custom domain is a host of its own, served at its root,
            // with the scheme and the port of the other addresses.
            let (scheme, port) = self.scheme_and_port();
            let host = match port {
                Some(port) => format!("{value}:{port}"),
                None => value.to_owned(),
            };
            return SpaceAddress {
                url: format!("{scheme}://{host}/"),
                base_path: String::new(),
            };
        }
        let (origin, base_path) = match self {
            AddressRule::Subdomain { scheme, domain } => {
                return SpaceAddress {
                    url: format!("{scheme}://{value}.{domain}/"),
                    base_path: String::new(),
                };
            }
            AddressRule::SameOrigin { origin } => (
                origin,
                openseat_types::api::meta::same_origin_base_path(value),
            ),
            AddressRule::Host { origin } if address.kind == AddressKind::Alias => {
                (origin, format!("/{value}"))
            }
            AddressRule::Host { origin } => (
                origin,
                openseat_types::api::meta::same_origin_base_path(value),
            ),
        };
        SpaceAddress {
            url: format!("{origin}{base_path}/"),
            base_path,
        }
    }

    /// The scheme of the addresses of spaces, and their port when it is
    /// not the scheme's own.
    pub fn scheme_and_port(&self) -> (&str, Option<&str>) {
        let (scheme, authority) = match self {
            AddressRule::Subdomain { scheme, domain } => (scheme.as_str(), domain.as_str()),
            AddressRule::SameOrigin { origin } | AddressRule::Host { origin } => origin
                .split_once("://")
                .unwrap_or(("https", origin.as_str())),
        };
        let port = authority
            .rsplit_once(':')
            .map(|(_, port)| port)
            .filter(|port| !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()));
        (scheme, port)
    }

    /// The URL of any address of a space, as the API shows it.
    pub fn url(&self, value: &str, kind: AddressKind) -> String {
        self.address(&PrimaryAddress {
            value: value.to_owned(),
            kind,
        })
        .url
    }

    /// Whether spaces are served under a path prefix of a host they
    /// share.
    pub const fn under_prefix(&self) -> bool {
        !matches!(self, AddressRule::Subdomain { .. })
    }
}

/// The longest each step of a deployment may take.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StepTimeouts {
    /// Waiting for another change of the space to end. For another
    /// deployment see [`StepTimeouts::behind_another`].
    pub queue: Duration,
    pub plan: Duration,
    /// The whole restore; one build is also limited by `builds.timeout`, or
    /// by its kind's own key. Longer than the longest of `builds.timeout`
    /// and, where Rust or Elixir is set up, `builds.rust.timeout` and
    /// `builds.elixir.timeout`.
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

impl StepTimeouts {
    /// How long a deployment waits for another of its space to end, with
    /// `--wait` and in a rebuild: `queue`, and at least as long as the other
    /// one may take with an ordinary `startup_timeout`, so that it does not
    /// fail only because it waited.
    pub fn behind_another(&self) -> Duration {
        // The default of `startup_timeout`.
        let startup = Duration::from_secs(2 * 60);
        let longest = self.plan + self.restore + startup + self.start_margin + self.activate;
        self.queue.max(longest)
    }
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

/// Where volumes are kept and how they are looked after: `[storage]` and
/// `[galaxies]`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VolumeRules {
    /// The directory of every volume. The quotas of all volumes together
    /// are at most the size of its file system (GX-67).
    pub dir: PathBuf,
    /// `storage.measured_quotas`: whether a volume may have a quota that
    /// is only measured (GX-29).
    pub measured_quotas: bool,
    /// How often a volume with a measured quota is measured.
    pub scan_interval: Duration,
    /// How long a deleted volume can be restored (GX-30).
    pub hold: Duration,
    /// The first and the last group id for the volumes of each backend, by
    /// its name (GX-27): `volume_gids` of a `podman` entry, inside its
    /// containers, and `isolation.volume_gids` for `systemd`, whose helper
    /// chooses among them. A `podman` entry without a range makes no volume.
    pub groups: BTreeMap<String, IdRange>,
    /// The directories of the interpreters and the tools of the host, where
    /// no volume is mounted.
    pub host_dirs: Vec<PathBuf>,
}

impl VolumeRules {
    /// The rules of a configuration with neither table, for volumes in
    /// `dir`.
    pub fn in_dir(dir: impl Into<PathBuf>) -> Self {
        let galaxies = openseat_types::config::GalaxiesConfig::default();
        Self {
            dir: dir.into(),
            measured_quotas: false,
            scan_interval: galaxies.volume_scan_interval.as_std(),
            hold: galaxies.volume_hold.as_std(),
            groups: BTreeMap::new(),
            host_dirs: Vec::new(),
        }
    }
}

/// Everything the deployer is configured with.
#[derive(Clone, Debug, PartialEq)]
pub struct DeployConfig {
    /// The node that carries deployments out; stored with each.
    pub node_id: String,
    /// Whether this build admits one member at a time (stage 5, C90). A
    /// start then puts right all unfinished work, as before the members;
    /// else only its own node's (C116(2)).
    pub one_member: bool,
    /// `cluster.node_timeout`: a member whose heartbeat is older is taken
    /// as one that no longer drives what it began.
    pub node_timeout: Duration,
    pub bundle_limits: BundleLimits,
    pub operator_limits: OperatorLimits,
    pub server_defaults: ServerDefaults,
    /// `defaults.env`: variables every instance gets, the lowest of the
    /// five sources.
    pub default_env: BTreeMap<String, String>,
    pub address: AddressRule,
    /// What a content type's `plan` function is told about the host.
    pub platform: Platform,
    pub timeouts: StepTimeouts,
    pub retention: RetentionPeriods,
    /// The tools the operator lists (`[[tools.installed]]`): name to the
    /// directory that holds the program.
    pub tools: BTreeMap<String, PathBuf>,
    pub runs: RunLimits,
    /// `limits.aliases_per_space`: aliases one space may have.
    pub aliases_per_space: u32,
    /// `limits.domains_per_space`: custom domains one space may have.
    pub domains_per_space: u32,
    /// `content.tls_terminated_upstream`: a proxy in front of the Hub ends
    /// TLS for custom domains, so a domain is reached at the port of the
    /// scheme, not at the port of the Hub's listener.
    pub domains_upstream: bool,
    /// `[[backends]].publishers`: for each backend that has them, the Hub
    /// groups whose members may deploy to it (C29). A backend not listed
    /// admits everyone who may deploy.
    pub publishers: BTreeMap<String, Vec<String>>,
    /// `[[backends]].kind`: the kind of each backend, by its name. It
    /// decides where an instance and a run have a directory of their own.
    pub kinds: BTreeMap<String, BackendKind>,
    /// The `[rust]` table: whether a publisher may bring a finished
    /// program, and the largest one that is accepted.
    pub rust: RustConfig,
    /// The `[cache]` table.
    pub cache: CacheConfig,
    pub volumes: VolumeRules,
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
    /// The most directories of runs one sweep removes, and the most
    /// removals that may fail in one sweep before it stops.
    pub sweep_batch: usize,
    /// How often in a row the backend may answer that it does not know a
    /// run under its ids before the run is given up as lost. An answer
    /// that the backend could not find out, and a backend that cannot be
    /// reached, are not counted and do not clear the count: it is asked
    /// until it answers.
    pub status_refusals: u32,
    /// How long the migration of a deployment may run (EL5):
    /// `elixir.migrate_timeout`, and never longer than the operator lets
    /// any run go (`limits.run_timeout`), which the helper enforces.
    pub migrate_timeout: Duration,
    /// The key of the configuration that `migrate_timeout` has its value
    /// from.
    pub migrate_timeout_key: &'static str,
}

/// The key of the time a migration may take.
const MIGRATE_TIMEOUT: &str = "elixir.migrate_timeout";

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
            log_limit: openseat_types::spec::RUN_LOG_LIMIT,
            remove_retries: 6,
            remove_backoff: Duration::from_secs(2),
            sweep_batch: 100,
            // A quarter of a minute at the default interval.
            status_refusals: 30,
            migrate_timeout: Duration::from_mins(10),
            migrate_timeout_key: MIGRATE_TIMEOUT,
        }
    }
}

impl DeployConfig {
    /// A space's address as it is told and shown. A custom domain has the
    /// scheme and the port of the other addresses; behind a proxy that
    /// ends TLS for domains (`domains_upstream`), the port of the scheme.
    pub fn space_address(&self, address: &PrimaryAddress) -> SpaceAddress {
        if address.kind == AddressKind::Domain && self.domains_upstream {
            let (scheme, _) = self.address.scheme_and_port();
            return SpaceAddress {
                url: format!("{scheme}://{}/", address.value),
                base_path: String::new(),
            };
        }
        self.address.address(address)
    }

    /// The URL of any address of a space, as the API shows it.
    pub fn address_url(&self, value: &str, kind: AddressKind) -> String {
        self.space_address(&PrimaryAddress {
            value: value.to_owned(),
            kind,
        })
        .url
    }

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
            ContentMode::Host => AddressRule::Host {
                origin: format!(
                    "{scheme}://{}",
                    config
                        .content
                        .host
                        .clone()
                        .unwrap_or_else(|| config.server.hub_host.clone())
                ),
            },
        };
        let host = openseat_exec::env::Platform::detect();
        let timeouts = StepTimeouts {
            restore: longest_build(config) + Duration::from_secs(5 * 60),
            ..StepTimeouts::default()
        };
        Self {
            node_id: node_id.into(),
            one_member: true,
            node_timeout: config.cluster.node_timeout.as_std(),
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
                rust_versions: config
                    .interpreters
                    .rust
                    .iter()
                    .map(|i| i.version.clone())
                    .collect(),
                elixir_versions: config
                    .interpreters
                    .elixir
                    .iter()
                    .map(|i| i.version.clone())
                    .collect(),
            },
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
                migrate_timeout: config
                    .elixir
                    .migrate_timeout
                    .min(config.limits.run_timeout)
                    .as_std(),
                migrate_timeout_key: if config.elixir.migrate_timeout > config.limits.run_timeout {
                    "limits.run_timeout"
                } else {
                    MIGRATE_TIMEOUT
                },
                ..RunLimits::default()
            },
            aliases_per_space: config.limits.aliases_per_space,
            domains_per_space: config.limits.domains_per_space,
            domains_upstream: config.content.tls_terminated_upstream,
            publishers: config
                .backends
                .iter()
                .filter(|b| !b.publishers.is_empty())
                .map(|b| (b.name.clone(), b.publishers.clone()))
                .collect(),
            kinds: config
                .backends
                .iter()
                .map(|b| (b.name.clone(), b.kind))
                .collect(),
            rust: config.rust.clone(),
            cache: config.cache.clone(),
            volumes: VolumeRules {
                measured_quotas: config.storage.measured_quotas,
                scan_interval: config.galaxies.volume_scan_interval.as_std(),
                hold: config.galaxies.volume_hold.as_std(),
                groups: volume_groups(config),
                host_dirs: host_dirs(config),
                ..VolumeRules::in_dir(config.volumes_dir())
            },
        }
    }
}

/// How long a build may take. A Rust or an Elixir build counts where its
/// toolchain is listed or its table is not the default: a Hub that sets
/// nothing of either waits for `builds.timeout`.
fn longest_build(config: &HubConfig) -> Duration {
    let (rust, elixir) = (&config.builds.rust, &config.builds.elixir);
    let listed = &config.interpreters;
    let mut longest = config.builds.timeout;
    if !listed.rust.is_empty() || !rust.is_default() {
        longest = longest.max(rust.timeout);
    }
    if !listed.elixir.is_empty() || !elixir.is_default() {
        longest = longest.max(elixir.timeout);
    }
    longest.as_std()
}

/// The groups for the volumes of each backend that has a range, by its
/// name.
fn volume_groups(config: &HubConfig) -> BTreeMap<String, IdRange> {
    let ranges = config.backends.iter();
    ranges
        .filter_map(|entry| {
            let range = entry.volume_groups(&config.isolation)?;
            Some((entry.name.clone(), range))
        })
        .collect()
}

/// The directories of the operator's interpreters and tools; those of the
/// system in `/usr` are left out.
fn host_dirs(config: &HubConfig) -> Vec<PathBuf> {
    let interpreters = &config.interpreters;
    let python = interpreters.python.iter().map(|i| &i.path);
    let r = interpreters.r.iter().map(|i| &i.path);
    let tools = config.tools.installed.iter().map(|t| &t.path);
    // An interpreter is `<root>/bin/<program>`.
    python
        .chain(r)
        .filter_map(|program| program.parent())
        .chain(tools.map(PathBuf::as_path))
        .filter_map(openseat_types::config::tool_root)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use openseat_types::config::{ElixirInterpreter, Interpreter};

    /// Each backend that has a range for the groups of its volumes, by its
    /// name: a `podman` entry has the default, and `systemd` has none until
    /// the operator sets it.
    #[test]
    fn the_groups_of_volumes_are_those_of_each_backend() {
        let config = |isolation: &str| {
            let text = format!(
                "[server]\nhub_host = \"localhost\"\nlisten = \"127.0.0.1:8080\"\n\
                 data_dir = \"/data\"\nkeys_dir = \"/keys\"\nallow_insecure_cookies = true\n\
                 [content]\nmode = \"subdomain\"\ndomain = \"apps.test\"\n\
                 [[interpreters.python]]\nversion = \"3.13\"\npath = \"/usr/bin/python3\"\n\
                 [isolation]\n{isolation}\n\
                 [[backends]]\nname = \"units\"\nkind = \"systemd\"\ndefault = true\n\
                 [[backends]]\nname = \"containers\"\nkind = \"podman\"\n\
                 [[images]]\nname = \"python\"\nreference = \"localhost/test/python:1\"\n"
            );
            DeployConfig::from_hub(&HubConfig::parse(&text).unwrap(), "local")
        };
        let (first, last) = openseat_types::podman::DEFAULT_VOLUME_GIDS;
        let mut groups = BTreeMap::from([("containers".to_owned(), [first, last])]);
        assert_eq!(config("").volumes.groups, groups);
        let kinds: Vec<_> = config("")
            .kinds
            .iter()
            .map(|(name, kind)| format!("{name}: {kind}"))
            .collect();
        assert_eq!(kinds, ["containers: podman", "units: systemd"]);
        groups.insert("units".to_owned(), [70_000, 70_999]);
        assert_eq!(
            config("volume_gids = [70000, 70999]").volumes.groups,
            groups
        );
    }

    #[test]
    fn addresses_follow_the_content_mode() {
        let sub = AddressRule::Subdomain {
            scheme: "https".into(),
            domain: "apps.example.com".into(),
        };
        let sales = PrimaryAddress::generated("sales");
        let shop = PrimaryAddress {
            value: "shop".into(),
            kind: AddressKind::Alias,
        };
        assert_eq!(sub.address(&shop).url, "https://shop.apps.example.com/");
        assert!(!sub.under_prefix());
        let host = AddressRule::Host {
            origin: "https://apps.example-apps.com".into(),
        };
        assert_eq!(
            host.address(&sales),
            SpaceAddress {
                url: "https://apps.example-apps.com/s/sales/".into(),
                base_path: "/s/sales".into(),
            }
        );
        // An alias is directly under the root of the content host.
        assert_eq!(
            host.address(&shop),
            SpaceAddress {
                url: "https://apps.example-apps.com/shop/".into(),
                base_path: "/shop".into(),
            }
        );
        assert_eq!(
            host.url("shop", AddressKind::Alias),
            "https://apps.example-apps.com/shop/"
        );
        assert!(host.under_prefix());
        assert_eq!(
            sub.address(&sales),
            SpaceAddress {
                url: "https://sales.apps.example.com/".into(),
                base_path: String::new(),
            }
        );
        let same = AddressRule::SameOrigin {
            origin: "http://localhost:8080".into(),
        };
        assert!(same.under_prefix());
        assert_eq!(same.address(&shop).base_path, "/s/shop");
        assert_eq!(
            same.address(&sales),
            SpaceAddress {
                url: "http://localhost:8080/s/sales/".into(),
                base_path: "/s/sales".into(),
            }
        );
    }

    #[test]
    fn a_domain_is_served_at_its_root_with_the_scheme_and_port_of_the_others() {
        let domain = PrimaryAddress {
            value: "sales.example.org".into(),
            kind: AddressKind::Domain,
        };
        let sub = AddressRule::Subdomain {
            scheme: "https".into(),
            domain: "apps.example.com".into(),
        };
        assert_eq!(
            sub.address(&domain),
            SpaceAddress {
                url: "https://sales.example.org/".into(),
                base_path: String::new(),
            }
        );
        let dev = AddressRule::Subdomain {
            scheme: "http".into(),
            domain: "apps.test:8080".into(),
        };
        assert_eq!(
            dev.url("sales.example.org", AddressKind::Domain),
            "http://sales.example.org:8080/"
        );
        let host = AddressRule::Host {
            origin: "https://apps.example-apps.com:8443".into(),
        };
        assert_eq!(
            host.address(&domain),
            SpaceAddress {
                url: "https://sales.example.org:8443/".into(),
                base_path: String::new(),
            }
        );
    }

    #[test]
    fn a_deployment_waits_for_another_as_long_as_that_may_take() {
        let mut hub = HubConfig::default();
        let waits = |hub: &HubConfig| {
            let timeouts = DeployConfig::from_hub(hub, "node-1").timeouts;
            let behind = timeouts.behind_another();
            assert!(behind > timeouts.plan + timeouts.restore + timeouts.start_margin);
            behind
        };
        // 35 minutes of a restore, and the other steps with two minutes for
        // the start.
        assert_eq!(waits(&hub), Duration::from_secs(40 * 60));
        hub.builds.timeout = "4h".parse().unwrap();
        assert!(waits(&hub) > Duration::from_secs(245 * 60));
        // Never shorter than any other wait.
        hub.builds.timeout = "1m".parse().unwrap();
        assert_eq!(waits(&hub), Duration::from_secs(30 * 60));
    }

    #[test]
    fn the_restore_step_waits_as_long_as_an_elixir_build_may_take() {
        let restore = |hub: &HubConfig| DeployConfig::from_hub(hub, "node-1").timeouts.restore;
        let minutes = |n: u64| Duration::from_secs(n * 60);
        let mut hub = HubConfig::default();
        hub.builds.elixir.timeout = "3h".parse().unwrap();
        assert!(restore(&hub) > minutes(180));
        // The longer of the two counts.
        hub.builds.timeout = "4h".parse().unwrap();
        assert!(restore(&hub) > minutes(240));
        // A Hub without Elixir waits as it did, also with a shorter
        // `builds.timeout` than an Elixir build's default.
        let mut plain = HubConfig::default();
        assert_eq!(restore(&plain), minutes(35));
        plain.builds.timeout = "10m".parse().unwrap();
        assert_eq!(restore(&plain), minutes(15));
        plain.interpreters.elixir.push(ElixirInterpreter {
            version: "1.18.4".into(),
            path: "/opt/elixir/bin/elixir".into(),
            erlang: "/opt/erlang".into(),
            mix_home: "/opt/mix".into(),
        });
        assert_eq!(restore(&plain), minutes(35));
    }

    #[test]
    fn the_restore_step_waits_as_long_as_a_rust_build_may_take() {
        let restore = |hub: &HubConfig| DeployConfig::from_hub(hub, "node-1").timeouts.restore;
        let minutes = |n: u64| Duration::from_secs(n * 60);
        // Without Rust, as before.
        let mut hub = HubConfig::default();
        assert_eq!(restore(&hub), minutes(35));
        // With a toolchain listed, the hour that `builds.rust.timeout` is.
        hub.interpreters.rust.push(Interpreter {
            version: "1.97.0".into(),
            path: "/opt/rust/1.97.0/bin/cargo".into(),
        });
        assert_eq!(restore(&hub), minutes(65));
        hub.builds.timeout = "4h".parse().unwrap();
        assert_eq!(restore(&hub), minutes(245));
        // A table that is not the default counts without one.
        let mut table = HubConfig::default();
        table.builds.rust.timeout = "3h".parse().unwrap();
        assert_eq!(restore(&table), minutes(185));
    }

    #[test]
    fn the_time_of_a_migration_names_the_key_it_comes_from() {
        for (time, key) in [
            ("10m", "elixir.migrate_timeout"),
            ("30d", "limits.run_timeout"),
        ] {
            let mut hub = HubConfig::default();
            hub.elixir.migrate_timeout = time.parse().unwrap();
            let runs = DeployConfig::from_hub(&hub, "local").runs;
            assert_eq!(runs.migrate_timeout_key, key);
            let most = hub.limits.run_timeout.as_std();
            assert!(runs.migrate_timeout <= most);
        }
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
            config.address.url("a", AddressKind::Generated),
            "https://a.apps.example.com/"
        );
        assert_eq!(config.aliases_per_space, 5);
        assert!(config.timeouts.restore > hub.builds.timeout.as_std());
    }
}
