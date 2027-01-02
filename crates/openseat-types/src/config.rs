//! The configuration file, `/etc/openseat/hub.toml`. The Hub and the helper
//! both read it, each for itself.

use crate::api::meta::ContentMode;
use crate::dashboard::DashboardConfig;
use crate::domain::{CustomDomains, DEFAULT_RESERVED_LABELS};
use crate::paths::lexical;
use crate::settings::{Network, Nodes, OperatorLimits, ServerDefaults, check_env_name};
use crate::units::{ByteSize, Duration};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};

/// Where the configuration file is.
pub const PATH: &str = "/etc/openseat/hub.toml";

/// The example file the package ships: every key with its default.
pub const EXAMPLE: &str = include_str!("../hub.example.toml");

/// The renv version this release installs into build libraries.
pub const DEFAULT_RENV_VERSION: &str = "1.1.5";

/// The name of the one backend of a configuration without `[[backends]]`.
pub const DEFAULT_BACKEND_NAME: &str = "default";

/// What is wrong with a configuration file: the key, and what to change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfigError {
    pub message: String,
}

impl ConfigError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ConfigError {}

/// A protection of core §8 that a backend reports.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Protection {
    /// An instance sees only its own files and the system paths it needs.
    FsIsolation,
    /// Instances of different spaces run as different users.
    DistinctIdentity,
    /// CPU, memory and process-count limits are enforced.
    ResourceLimits,
    /// An instance cannot reach another instance's listener.
    PeerIsolation,
    /// Outbound network access can be denied per sandbox.
    NetworkPolicy,
    /// Instances keep running when the Hub stops.
    SurvivesHubRestart,
}

impl Protection {
    /// All six, in the order of the specification.
    pub const ALL: [Protection; 6] = [
        Protection::FsIsolation,
        Protection::DistinctIdentity,
        Protection::ResourceLimits,
        Protection::PeerIsolation,
        Protection::NetworkPolicy,
        Protection::SurvivesHubRestart,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Protection::FsIsolation => "fs_isolation",
            Protection::DistinctIdentity => "distinct_identity",
            Protection::ResourceLimits => "resource_limits",
            Protection::PeerIsolation => "peer_isolation",
            Protection::NetworkPolicy => "network_policy",
            Protection::SurvivesHubRestart => "survives_hub_restart",
        }
    }
}

impl fmt::Display for Protection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The widest IPv4 range `server.trusted_proxies` accepts, as a prefix length.
pub const TRUSTED_V4_WIDEST: u8 = 8;
/// The widest IPv6 range `server.trusted_proxies` accepts, as a prefix length.
pub const TRUSTED_V6_WIDEST: u8 = 32;

/// IPv6 prefixes that carry IPv4 traffic or arbitrary hosts; an entry that
/// lies inside or contains one is refused.
const CARRIED_PREFIXES: &[(std::net::Ipv6Addr, u8, &str)] = &[
    (
        std::net::Ipv6Addr::new(0x2001, 0, 0, 0, 0, 0, 0, 0),
        32,
        "Teredo (2001::/32)",
    ),
    (
        std::net::Ipv6Addr::new(0x2002, 0, 0, 0, 0, 0, 0, 0),
        16,
        "6to4 (2002::/16)",
    ),
    (
        std::net::Ipv6Addr::new(0x64, 0xff9b, 0, 0, 0, 0, 0, 0),
        96,
        "NAT64 (64:ff9b::/96)",
    ),
    (
        std::net::Ipv6Addr::new(0x64, 0xff9b, 1, 0, 0, 0, 0, 0),
        48,
        "NAT64 (64:ff9b:1::/48)",
    ),
];

/// An entry of `server.trusted_proxies`: an address or a range in CIDR
/// form. An address is a range of one. An IPv4-mapped IPv6 entry is kept as
/// the IPv4 range it stands for, so it matches the peer however the
/// operating system reports it. Host bits are cleared.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TrustedProxy {
    network: IpAddr,
    length: u8,
}

fn v4_mask(length: u8) -> u32 {
    u32::MAX.checked_shl(32 - u32::from(length)).unwrap_or(0)
}

fn v6_mask(length: u8) -> u128 {
    u128::MAX.checked_shl(128 - u32::from(length)).unwrap_or(0)
}

impl TrustedProxy {
    /// Reads `<address>` or `<address>/<length>`. The error says what is
    /// wrong with the entry, to follow its text.
    pub fn parse(text: &str) -> Result<Self, String> {
        let text = text.trim();
        let (address, length) = match text.split_once('/') {
            Some((address, length)) => (address, Some(length)),
            None => (text, None),
        };
        let address: IpAddr = address
            .parse()
            .map_err(|_| "is not an IP address or a range like `10.0.0.0/16`".to_owned())?;
        let longest: u8 = if address.is_ipv4() { 32 } else { 128 };
        let length = match length {
            None => longest,
            Some(digits) => {
                let plain = !digits.is_empty()
                    && digits.bytes().all(|b| b.is_ascii_digit())
                    && (digits == "0" || !digits.starts_with('0'));
                plain
                    .then(|| digits.parse::<u8>().ok())
                    .flatten()
                    .filter(|n| *n <= longest)
                    .ok_or_else(|| {
                        format!(
                            "has a length that is not a number from 0 to {longest} \
                             (digits only, no sign and no leading zero)"
                        )
                    })?
            }
        };
        let (network, _) = Self::masked(address, length);
        if network != address {
            return Err(format!(
                "has host bits set; did you mean `{address}` or `{network}/{length}`?"
            ));
        }
        let found = Self::new(address, length);
        if !found.width_allowed() {
            return Err(match found.network {
                IpAddr::V4(_) => format!(
                    "is too wide: a range may be no wider than /{TRUSTED_V4_WIDEST} for IPv4"
                ),
                IpAddr::V6(_) => format!(
                    "is too wide: a range may be no wider than /{TRUSTED_V6_WIDEST} for IPv6"
                ),
            });
        }
        if let (IpAddr::V6(v6), IpAddr::V6(_)) = (address, found.network) {
            let bits = u128::from(v6);
            for (prefix, plen, what) in CARRIED_PREFIXES {
                let shared = length.min(*plen);
                if bits & v6_mask(shared) == u128::from(*prefix) & v6_mask(shared) {
                    return Err(format!(
                        "overlaps {what}, which carries IPv4 or arbitrary hosts and is never a proxy's address"
                    ));
                }
            }
        }
        Ok(found)
    }

    /// The address with its host bits cleared, and the length.
    fn masked(address: IpAddr, length: u8) -> (IpAddr, u8) {
        match address {
            IpAddr::V4(v4) => (IpAddr::V4((u32::from(v4) & v4_mask(length)).into()), length),
            IpAddr::V6(v6) => (
                IpAddr::V6((u128::from(v6) & v6_mask(length)).into()),
                length,
            ),
        }
    }

    fn new(address: IpAddr, length: u8) -> Self {
        let (address, length) = match address {
            IpAddr::V6(v6) if length >= 96 => match v6.to_ipv4_mapped() {
                Some(v4) => (IpAddr::V4(v4), length - 96),
                None => (address, length),
            },
            other => (other, length),
        };
        let (network, length) = Self::masked(address, length);
        Self { network, length }
    }

    /// Whether the address is inside the range. An IPv4-mapped IPv6 address
    /// is read as the IPv4 address.
    pub fn contains(&self, address: IpAddr) -> bool {
        match (self.network, address.to_canonical()) {
            (IpAddr::V4(net), IpAddr::V4(a)) => {
                u32::from(a) & v4_mask(self.length) == u32::from(net)
            }
            (IpAddr::V6(net), IpAddr::V6(a)) => {
                u128::from(a) & v6_mask(self.length) == u128::from(net)
            }
            _ => false,
        }
    }

    /// Whether the range is no wider than the limits allow.
    pub fn width_allowed(&self) -> bool {
        match self.network {
            IpAddr::V4(_) => self.length >= TRUSTED_V4_WIDEST,
            IpAddr::V6(_) => self.length >= TRUSTED_V6_WIDEST,
        }
    }
}

impl From<IpAddr> for TrustedProxy {
    fn from(address: IpAddr) -> Self {
        Self::new(address, if address.is_ipv4() { 32 } else { 128 })
    }
}

impl std::str::FromStr for TrustedProxy {
    type Err = String;
    fn from_str(text: &str) -> Result<Self, String> {
        Self::parse(text)
    }
}

impl fmt::Display for TrustedProxy {
    /// A single address is written bare, a range with its length.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let whole = if self.network.is_ipv4() { 32 } else { 128 };
        if self.length == whole {
            write!(f, "{}", self.network)
        } else {
            write!(f, "{}/{}", self.network, self.length)
        }
    }
}

impl Serialize for TrustedProxy {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for TrustedProxy {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Self::parse(&text).map_err(serde::de::Error::custom)
    }
}

/// Reads `server.trusted_proxies`; an entry that is refused is named with
/// the key, its place in the list and its text as written.
fn read_trusted_proxies<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<TrustedProxy>, D::Error> {
    let entries = Vec::<String>::deserialize(deserializer)?;
    entries
        .iter()
        .enumerate()
        .map(|(n, text)| {
            TrustedProxy::parse(text).map_err(|problem| {
                serde::de::Error::custom(format!(
                    "server.trusted_proxies: entry {} (`{}`) {problem}",
                    n + 1,
                    text.trim()
                ))
            })
        })
        .collect()
}

/// Whether the address is in any of the trusted proxies.
pub fn any_trusted(trusted: &[TrustedProxy], address: IpAddr) -> bool {
    trusted.iter().any(|t| t.contains(address))
}

/// The `[server]` table.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ServerConfig {
    /// The Hub's own host name. Required.
    pub hub_host: String,
    pub listen: SocketAddr,
    /// Certificate for the Hub host. Without both, the Hub serves plain
    /// HTTP behind a reverse proxy.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tls_cert: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tls_key: Option<PathBuf>,
    /// Peers whose forwarded headers are trusted: addresses or ranges in
    /// CIDR form (`<address>/<length>`).
    #[serde(deserialize_with = "read_trusted_proxies")]
    pub trusted_proxies: Vec<TrustedProxy>,
    /// Whether a peer in `trusted_proxies` is believed about the host the
    /// client asked for (`X-Forwarded-Host`). `false` makes the Hub route
    /// by `Host` alone: set it so behind a balancer that passes a client's
    /// own `X-Forwarded-Host` on, such as AWS Elastic Load Balancing.
    pub forwarded_host: bool,
    pub data_dir: PathBuf,
    /// Where the SQLite file `hub.db` is kept. Default: `data_dir`. On
    /// Kubernetes it is the Hub's own block volume, since the database is
    /// never on the shared volume (stage 6, C29).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state_dir: Option<PathBuf>,
    pub keys_dir: PathBuf,
    /// Development only: set cookies over plain HTTP.
    pub allow_insecure_cookies: bool,
    /// A proxy for the Hub's own outbound calls to integrations, as a URL
    /// (stage 2b).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outbound_proxy: Option<String>,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            hub_host: String::new(),
            listen: SocketAddr::from(([0, 0, 0, 0], 443)),
            tls_cert: None,
            tls_key: None,
            trusted_proxies: Vec::new(),
            forwarded_host: true,
            data_dir: PathBuf::from("/var/lib/openseat"),
            state_dir: None,
            keys_dir: PathBuf::from("/etc/openseat/keys"),
            allow_insecure_cookies: false,
            outbound_proxy: None,
        }
    }
}

/// The `[content]` table.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ContentConfig {
    /// Required. `parse` refuses a file without it; the value a default
    /// carries is only a placeholder.
    pub mode: ContentMode,
    /// Spaces are served at `<space>.<domain>`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub domain: Option<String>,
    /// `host` mode: the one host every space is served on, under a path.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    /// Wildcard certificate for the content domain; in `host` mode, the
    /// certificate of the content host.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tls_cert: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tls_key: Option<PathBuf>,
    /// Must be true to use `same-origin`.
    pub allow_insecure_same_origin: bool,
    /// Who may attach a custom domain to a space: nobody, administrators,
    /// or owners under a list of suffixes.
    pub custom_domains: CustomDomains,
    /// Further certificates, for custom domains. Read at start.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub certificates: Vec<CertificateFiles>,
    /// A proxy in front of the Hub ends TLS for custom domains: every
    /// attached domain is served to a peer in `server.trusted_proxies`.
    pub tls_terminated_upstream: bool,
    /// First labels an owner may not attach under a suffix.
    pub reserved_labels: Vec<String>,
}

/// A certificate chain and its key, both PEM files.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CertificateFiles {
    pub cert: PathBuf,
    pub key: PathBuf,
}

impl Default for ContentConfig {
    fn default() -> Self {
        Self {
            mode: ContentMode::Subdomain,
            domain: None,
            host: None,
            tls_cert: None,
            tls_key: None,
            allow_insecure_same_origin: false,
            custom_domains: CustomDomains::Off,
            certificates: Vec::new(),
            tls_terminated_upstream: false,
            reserved_labels: DEFAULT_RESERVED_LABELS
                .iter()
                .map(|label| (*label).to_owned())
                .collect(),
        }
    }
}

/// The `[isolation]` table.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct IsolationConfig {
    /// The first and the last user id the helper may give out.
    #[serde(deserialize_with = "two_numbers")]
    pub uid_range: [u32; 2],
    /// Protections that must be present.
    pub require: Vec<Protection>,
    /// The name of a second installation on this host (C156): one to eight
    /// small letters and digits, the first a letter. Every name and path of
    /// the `systemd` kind (units, accounts, the runtime directory, the
    /// network namespaces, the helper's socket) then carries it, so that
    /// installations of the host share none. Absent, as it is on every
    /// production host: the names of an installation without it. For the
    /// host tests; the Hub and the helper read it from this file and the
    /// helper's protocol has no field for it. Not compared between the
    /// nodes of a cluster: it is the node's own.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub namespace: Option<String>,
    /// The first and the last group id the helper may give to volumes
    /// (GX-66). Without it there are no volumes on `systemd`: no default
    /// range is free on every host.
    #[serde(
        deserialize_with = "two_numbers_if_set",
        skip_serializing_if = "Option::is_none"
    )]
    pub volume_gids: Option<IdRange>,
}

/// The first and the last id of a range.
pub type IdRange = [u32; 2];

impl IsolationConfig {
    /// The prefix of the names the `systemd` kind makes (C156(2)). The
    /// namespace was checked when the configuration was read.
    pub fn prefix(&self) -> crate::paths::Prefix {
        crate::paths::Prefix::new(self.namespace.as_deref()).unwrap_or_default()
    }
}

// An array would be read from a longer list without complaint.
fn two_numbers<'de, D: serde::Deserializer<'de>>(d: D) -> Result<[u32; 2], D::Error> {
    let numbers = Vec::<u32>::deserialize(d)?;
    <[u32; 2]>::try_from(numbers).map_err(|numbers| {
        serde::de::Error::custom(format!(
            "expected two numbers, the first and the last id, found {}",
            numbers.len()
        ))
    })
}

fn two_numbers_if_set<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<IdRange>, D::Error> {
    two_numbers(d).map(Some)
}

impl Default for IsolationConfig {
    fn default() -> Self {
        Self {
            uid_range: [61184, 65519],
            require: Protection::ALL.to_vec(),
            namespace: None,
            volume_gids: None,
        }
    }
}

/// The `[limits]` table.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LimitsConfig {
    pub max_instances: u32,
    pub slots_per_instance: u32,
    #[serde(deserialize_with = "crate::units::float::deserialize")]
    pub cpu: f64,
    pub memory: ByteSize,
    pub pids: u32,
    pub allow_launch_override: bool,
    /// No instance is started beyond this many on the host.
    pub host_instances: u32,
    /// Unset means the host's memory is not checked.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host_memory: Option<ByteSize>,
    pub bundle_size: ByteSize,
    pub bundle_files: u32,
    /// Uploads of bundles one user sends at once, of each kind: bundles
    /// of this Hub, and archives in another program's format.
    pub uploads_per_user: u32,
    /// Uploads the Hub takes at once of each kind, of everyone.
    pub concurrent_uploads: u32,
    /// The longest an upload may take, start to end.
    pub upload_time: Duration,
    /// The least an upload must send in each minute after its first.
    pub upload_min_per_minute: ByteSize,
    /// Runs of jobs across the server at once.
    pub concurrent_runs: u32,
    /// Runs of one space at once.
    pub runs_per_space: u32,
    /// Runs of one space that may wait.
    pub run_queue: u32,
    /// The longest `[job] run_timeout` a space may set.
    pub run_timeout: Duration,
    /// The most firings a schedule may have on a day without a clock
    /// change. Checked when a schedule is set; a lower value does not
    /// refuse one already set.
    pub schedule_firings_per_day: u32,
    /// The largest output of a run that is accepted.
    pub output_size: ByteSize,
    /// The most files in the output of a run.
    pub output_files: u32,
    /// The most aliases one space may have.
    pub aliases_per_space: u32,
    /// The most custom domains one space may have.
    pub domains_per_space: u32,
    /// The largest archive downloaded for a deployment from a source.
    pub source_download: ByteSize,
    /// The longest the download of a source's archive may take, start to
    /// end, so that a service that sends slowly cannot hold a request.
    pub source_download_time: Duration,
    /// Connections open at once on all the Hub sockets together; one
    /// beyond it is closed at once. Well under the Hub's `LimitNOFILE`.
    pub hub_socket_connections: u32,
    /// Mails one space may cause in a clock hour. A mail to the owner
    /// about a failure does not count and is never held back by it.
    pub mail_per_space_per_hour: u32,
    /// Mails the Hub may send in a clock hour.
    pub mail_per_hour: u32,
}

impl Default for LimitsConfig {
    fn default() -> Self {
        let limits = OperatorLimits::default();
        Self {
            max_instances: limits.max_instances,
            slots_per_instance: limits.slots_per_instance,
            cpu: limits.cpu,
            memory: limits.memory,
            pids: limits.pids,
            allow_launch_override: limits.allow_launch_override,
            host_instances: 200,
            host_memory: None,
            bundle_size: ByteSize::from_gib(1),
            bundle_files: 50_000,
            uploads_per_user: 2,
            concurrent_uploads: 32,
            upload_time: Duration::from_mins(120),
            upload_min_per_minute: ByteSize::from_bytes(64 * 1024),
            concurrent_runs: 4,
            runs_per_space: 2,
            run_queue: 10,
            run_timeout: limits.run_timeout,
            schedule_firings_per_day: limits.schedule_firings_per_day,
            output_size: ByteSize::from_gib(1),
            output_files: 50_000,
            aliases_per_space: 5,
            domains_per_space: 3,
            source_download: ByteSize::from_gib(1),
            source_download_time: Duration::from_mins(10),
            hub_socket_connections: 4096,
            mail_per_space_per_hour: 200,
            mail_per_hour: 2000,
        }
    }
}

/// The pace above which an upload of a whole bundle in its time is
/// warned about: bytes a second.
pub const UPLOAD_PACE_WARNING: u64 = 1024 * 1024;

impl LimitsConfig {
    /// A warning when an upload of a bundle of `bundle_size` must go
    /// faster than [`UPLOAD_PACE_WARNING`] to end within `upload_time`:
    /// a slow link then fails. The setting is not refused.
    pub fn upload_pace_warning(&self) -> Option<String> {
        let secs = (self.upload_time.as_millis() / 1000).max(1);
        let pace = self.bundle_size.as_bytes() / secs;
        (pace > UPLOAD_PACE_WARNING).then(|| {
            format!(
                "limits.bundle_size (\"{}\") divided by limits.upload_time (\"{}\") is more than 1 MiB a second: an upload of a bundle of the largest size must be faster than that, and a slower link fails with request.timeout. Raise limits.upload_time or lower limits.bundle_size.",
                self.bundle_size, self.upload_time
            )
        })
    }
}

/// The range of `limits.upload_time`, in seconds: at least one minute,
/// the window `limits.upload_min_per_minute` counts in.
pub const UPLOAD_TIME_RANGE: (u64, u64) = (60, 24 * 60 * 60);

/// The range of `limits.source_download_time`: the CLI waits a little
/// longer than the most for a deployment from a source.
pub const SOURCE_DOWNLOAD_TIME_RANGE: (u64, u64) = (10, 30 * 60);

/// The `[defaults.resources]` table.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DefaultResources {
    #[serde(deserialize_with = "crate::units::float::deserialize")]
    pub cpu: f64,
    pub memory: ByteSize,
    pub pids: u32,
    pub network: Network,
}

impl Default for DefaultResources {
    fn default() -> Self {
        let defaults = ServerDefaults::default();
        Self {
            cpu: defaults.cpu,
            memory: defaults.memory,
            pids: defaults.pids,
            network: defaults.network,
        }
    }
}

/// The `[defaults.capacity]` table.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DefaultCapacity {
    /// `capacity.nodes` of a space that sets none (stage 5, C75).
    pub nodes: Nodes,
}

impl DefaultCapacity {
    fn is_default(&self) -> bool {
        *self == DefaultCapacity::default()
    }
}

/// The `[defaults]` table.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DefaultsConfig {
    pub resources: DefaultResources,
    /// Not written out at its default, so that a configuration of before
    /// the key is written back as it was.
    #[serde(skip_serializing_if = "DefaultCapacity::is_default")]
    pub capacity: DefaultCapacity,
    /// Variables given to every instance, lowest precedence.
    pub env: BTreeMap<String, String>,
}

/// The `[builds]` table.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BuildsConfig {
    pub concurrent: u32,
    #[serde(deserialize_with = "crate::units::float::deserialize")]
    pub cpu: f64,
    pub memory: ByteSize,
    pub timeout: Duration,
    /// The limits of a Rust build, which has its own table; not written
    /// while every key has its default.
    #[serde(skip_serializing_if = "RustBuildsConfig::is_default")]
    pub rust: RustBuildsConfig,
    /// The limits of an Elixir build; not written while every key has its
    /// default.
    #[serde(skip_serializing_if = "ElixirBuildsConfig::is_default")]
    pub elixir: ElixirBuildsConfig,
}

impl Default for BuildsConfig {
    fn default() -> Self {
        Self {
            concurrent: 2,
            cpu: 4.0,
            memory: ByteSize::from_gib(8),
            timeout: Duration::from_mins(30),
            rust: RustBuildsConfig::default(),
            elixir: ElixirBuildsConfig::default(),
        }
    }
}

/// The least memory a Rust build may be given: 256 MiB.
pub const RUST_MEMORY_FLOOR: u64 = 256 << 20;

/// The `[builds.rust]` table: the limits of a Rust build. `memory` and `cpu`
/// are read from `[builds]` when they are not set here.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RustBuildsConfig {
    /// How long a build may take: one deadline for the fetch and the
    /// compile together.
    pub timeout: Duration,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory: Option<ByteSize>,
    #[serde(
        skip_serializing_if = "Option::is_none",
        deserialize_with = "optional_cpu"
    )]
    pub cpu: Option<f64>,
    /// The most a build may write to its scratch directory and its
    /// environment together. Measured every 15 seconds, so a soft limit.
    pub disk: ByteSize,
    /// How many Rust builds run at once.
    pub concurrent: u32,
}

impl Default for RustBuildsConfig {
    fn default() -> Self {
        Self {
            timeout: Duration::from_mins(60),
            memory: None,
            cpu: None,
            disk: ByteSize::from_gib(20),
            concurrent: 1,
        }
    }
}

/// What a Rust build may use, with `memory` and `cpu` taken from `[builds]`
/// where `[builds.rust]` does not set them.
#[derive(Clone, Debug, PartialEq)]
pub struct EffectiveRustBuilds {
    pub timeout: Duration,
    pub memory: ByteSize,
    pub cpu: f64,
    pub disk: ByteSize,
    pub concurrent: u32,
}

impl RustBuildsConfig {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// The limits a Rust build runs with.
    pub fn effective(&self, builds: &BuildsConfig) -> EffectiveRustBuilds {
        EffectiveRustBuilds {
            timeout: self.timeout,
            memory: self.memory.unwrap_or(builds.memory),
            cpu: self.cpu.unwrap_or(builds.cpu),
            disk: self.disk,
            concurrent: self.concurrent,
        }
    }
}

/// The least memory an Elixir build may be given: 256 MiB.
pub const ELIXIR_MEMORY_FLOOR: u64 = 256 << 20;

/// The `[builds.elixir]` table: the limits of an Elixir build (EL-19). None
/// of them is read from `[builds]`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ElixirBuildsConfig {
    /// How long a build may take: one deadline for the fetch and the
    /// compile together.
    pub timeout: Duration,
    pub memory: ByteSize,
    #[serde(deserialize_with = "crate::units::float::deserialize")]
    pub cpu: f64,
    /// The most a build may write to its scratch directory and its
    /// environment together.
    pub disk: ByteSize,
    /// How many Elixir builds run at once.
    pub concurrent: u32,
}

impl Default for ElixirBuildsConfig {
    fn default() -> Self {
        Self {
            timeout: Duration::from_mins(30),
            memory: ByteSize::from_gib(4),
            cpu: 4.0,
            disk: ByteSize::from_gib(10),
            concurrent: 1,
        }
    }
}

impl ElixirBuildsConfig {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// Reads an optional number the way `builds.cpu` is read.
fn optional_cpu<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<f64>, D::Error> {
    struct Number(f64);
    impl<'de> Deserialize<'de> for Number {
        fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            crate::units::float::deserialize(d).map(Number)
        }
    }
    Ok(Option::<Number>::deserialize(d)?.map(|n| n.0))
}

/// The least a program a publisher brings may be limited to: 1 MiB.
pub const BINARY_SIZE_FLOOR: ByteSize = ByteSize::from_mib(1);

/// The `[rust]` table: whether a publisher may bring a finished program
/// instead of source (RS-25). The permission `space.deploy_binary` is asked
/// besides.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RustConfig {
    /// Off: nobody may, whatever their role. It is about the setting
    /// `[runtime] binary` only.
    pub allow_binary: bool,
    /// The largest program that is accepted.
    pub binary_max_size: ByteSize,
}

impl Default for RustConfig {
    fn default() -> Self {
        Self {
            allow_binary: false,
            binary_max_size: ByteSize::from_mib(256),
        }
    }
}

impl RustConfig {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// What the builds of a Hub may reuse of one another (RS-22). Only the Rust
/// builds of a `systemd` backend have a cache in this release.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(into = "String", try_from = "String")]
pub enum CacheStrategy {
    /// Nothing but a finished environment.
    #[default]
    None,
    /// The crates that were downloaded, checked at each use; and what earlier
    /// builds of the same person in the same space compiled.
    Curated,
}

impl CacheStrategy {
    pub fn as_str(self) -> &'static str {
        match self {
            CacheStrategy::None => "none",
            CacheStrategy::Curated => "curated",
        }
    }
}

impl From<CacheStrategy> for String {
    fn from(strategy: CacheStrategy) -> String {
        strategy.as_str().to_owned()
    }
}

impl TryFrom<String> for CacheStrategy {
    type Error = String;

    fn try_from(text: String) -> Result<Self, String> {
        match text.as_str() {
            "none" => Ok(CacheStrategy::None),
            "curated" => Ok(CacheStrategy::Curated),
            "grouped" | "shared" => Err(format!(
                "cache.strategy: `{text}` is not in this release; use `none` or `curated`"
            )),
            _ => Err(format!(
                "cache.strategy: `{text}` is not a cache strategy; use `none` or `curated`"
            )),
        }
    }
}

/// The `[cache]` table: what Rust builds keep for later ones.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CacheConfig {
    pub strategy: CacheStrategy,
    /// The most that everything kept takes on the disk. Without a meaning
    /// under the strategy `none`.
    pub max_size: ByteSize,
}

impl Default for CacheConfig {
    fn default() -> Self {
        Self {
            strategy: CacheStrategy::None,
            max_size: ByteSize::from_mib(20 * 1024),
        }
    }
}

impl CacheConfig {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// The name of the item by which the nodes of a cluster compare
/// `cache.strategy`. A node records it only when it is not `none`.
pub const CACHE_STRATEGY: &str = "cache.strategy";

/// The `[elixir]` table: what the operator sets for Elixir applications
/// besides the toolchains and the limits of a build.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ElixirConfig {
    /// How long the function of `[runtime] migrate` may run.
    pub migrate_timeout: Duration,
    /// The asset tools the operator installed.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<ElixirTool>,
}

impl Default for ElixirConfig {
    fn default() -> Self {
        Self {
            migrate_timeout: Duration::from_mins(10),
            tools: Vec::new(),
        }
    }
}

impl ElixirConfig {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// One entry of `[[elixir.tools]]`: a program that builds a project's
/// assets, which the project would otherwise download (EL-9).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ElixirTool {
    pub name: ElixirToolName,
    /// For example `4.3.3`. It is part of the name a project looks for.
    pub version: String,
    /// The program itself.
    pub path: PathBuf,
}

/// The asset tools a Phoenix project uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ElixirToolName {
    Esbuild,
    Tailwind,
}

impl ElixirToolName {
    pub const fn as_str(self) -> &'static str {
        match self {
            ElixirToolName::Esbuild => "esbuild",
            ElixirToolName::Tailwind => "tailwind",
        }
    }
}

impl fmt::Display for ElixirToolName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The `[repositories]` table.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RepositoriesConfig {
    /// Hosts a build may reach.
    pub allowed_hosts: Vec<String>,
    /// The R package repository. No default: an R deployment fails with
    /// `restore.repository_denied` until the operator names one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub r: Option<String>,
    /// The platform part of a binary repository path.
    pub r_platform: String,
    /// The Cargo registry of a Rust build: `sparse+https://...` or
    /// `registry+https://...`. Its host must be in `allowed_hosts` for a
    /// Rust build to use it; that is checked when a build is planned.
    #[serde(skip_serializing_if = "is_default_cargo_repository")]
    pub cargo: String,
    /// Further Cargo registries a Rust build may use, besides `cargo`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub cargo_registries: Vec<CargoRegistryConfig>,
    /// The Hex repository of an Elixir build: an `https://` URL without a
    /// `/` at the end. Its host must be in `allowed_hosts` for an Elixir
    /// build to use it; that is checked when a build is planned.
    #[serde(skip_serializing_if = "is_default_hex_repository")]
    pub hex: String,
}

/// One entry of `[[repositories.cargo_registries]]`: a private Cargo
/// registry and, if it asks for one, where its token is.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CargoRegistryConfig {
    /// The name `Cargo.lock` and `Cargo.toml` use for it; a Cargo name,
    /// and not `crates-io`.
    pub name: String,
    /// `sparse+https://...` or `registry+https://...`.
    pub index: String,
    /// The file that holds the token: root's, mode 0600. Only the helper
    /// reads it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_file: Option<PathBuf>,
}

/// The Cargo registry a Rust build uses when none is named.
pub const DEFAULT_CARGO_REPOSITORY: &str = "sparse+https://index.crates.io/";

/// The hosts of crates.io: its index and its downloads.
pub const CRATES_IO_HOSTS: [&str; 2] = ["index.crates.io", "static.crates.io"];

/// The Hex repository an Elixir build uses when none is named.
pub const DEFAULT_HEX_REPOSITORY: &str = "https://repo.hex.pm";

fn is_default_hex_repository(value: &String) -> bool {
    value == DEFAULT_HEX_REPOSITORY
}

fn is_default_cargo_repository(value: &String) -> bool {
    value == DEFAULT_CARGO_REPOSITORY
}

impl Default for RepositoriesConfig {
    fn default() -> Self {
        Self {
            allowed_hosts: vec!["pypi.org".to_owned(), "files.pythonhosted.org".to_owned()],
            r: None,
            r_platform: "noble".to_owned(),
            cargo: DEFAULT_CARGO_REPOSITORY.to_owned(),
            cargo_registries: Vec::new(),
            hex: DEFAULT_HEX_REPOSITORY.to_owned(),
        }
    }
}

/// One installed interpreter.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Interpreter {
    /// For example `3.12` or `4.4.1`.
    pub version: String,
    /// The executable.
    pub path: PathBuf,
}

/// One installed Elixir with the Erlang, Hex and Rebar it is used with: an
/// entry of `[[interpreters.elixir]]`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ElixirInterpreter {
    /// For example `1.18.4`.
    pub version: String,
    /// The `elixir` program, with `mix` beside it.
    pub path: PathBuf,
    /// The directory with `bin/erl`.
    pub erlang: PathBuf,
    /// The `MIX_HOME` with Hex and Rebar.
    pub mix_home: PathBuf,
}

/// The `[interpreters]` table.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct InterpretersConfig {
    pub python: Vec<Interpreter>,
    pub r: Vec<Interpreter>,
    /// Rust toolchains: `path` is the toolchain's own `cargo`, with `rustc`
    /// beside it.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub rust: Vec<Interpreter>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub elixir: Vec<ElixirInterpreter>,
}

/// The `[tools]` table.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ToolsConfig {
    /// The uv binary the Hub runs.
    pub uv: PathBuf,
    /// The renv version installed into build libraries.
    pub renv_version: String,
    /// Tools the operator installed for jobs, such as Quarto and pandoc.
    /// A run sees each read-only; a content type names one with
    /// `{tool:<name>}`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub installed: Vec<Tool>,
}

/// One installed tool: an entry of `[[tools.installed]]`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Tool {
    /// How content types name it, for example `quarto`.
    pub name: String,
    /// For example `1.11.9`. Shown to content types; not checked.
    pub version: String,
    /// The directory that holds the tool's program, for example
    /// `/opt/quarto/bin`.
    pub path: PathBuf,
}

impl Tool {
    /// The directory a run must see for the tool to work: the directory
    /// above `bin` where the path ends in `bin`, otherwise the path. `None`
    /// for a tool beneath `/usr`, which every run sees anyway.
    pub fn root(&self) -> Option<PathBuf> {
        tool_root(&self.path)
    }
}

/// See [`Tool::root`].
pub fn tool_root(path: &Path) -> Option<PathBuf> {
    if path.starts_with("/usr") {
        return None;
    }
    let root = match path.parent() {
        Some(parent) if path.file_name().is_some_and(|n| n == "bin") => parent,
        _ => path,
    };
    Some(root.to_path_buf())
}

impl Default for ToolsConfig {
    fn default() -> Self {
        Self {
            uv: PathBuf::from("/usr/lib/openseat/uv"),
            renv_version: DEFAULT_RENV_VERSION.to_owned(),
            installed: Vec::new(),
        }
    }
}

/// The `[access]` table.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AccessConfig {
    /// A revoked session, token or rule stops working within this time.
    pub cache_ttl: Duration,
    /// How long cached entries are trusted while the database is
    /// unreachable.
    pub max_stale: Duration,
    /// How long one read of the database for the access cache may take
    /// before it counts as a database that does not answer. Unset: 2
    /// seconds for a SQLite file under the data directory (a volume that
    /// stalls would hold every request), no limit otherwise. `0s`: no limit.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fetch_timeout: Option<Duration>,
}

impl Default for AccessConfig {
    fn default() -> Self {
        Self {
            cache_ttl: Duration::from_secs(30),
            max_stale: Duration::from_mins(5),
            fetch_timeout: None,
        }
    }
}

/// The `[dispatch]` table.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DispatchConfig {
    /// This many crashes within the window put a space in the back-off.
    pub crash_threshold: u32,
    pub crash_window: Duration,
}

impl Default for DispatchConfig {
    fn default() -> Self {
        Self {
            crash_threshold: 3,
            crash_window: Duration::from_mins(5),
        }
    }
}

/// The `[content_types]` table: limits for evaluating definitions, and
/// where the operator's own definitions are.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ContentTypesConfig {
    pub eval_timeout: Duration,
    pub eval_memory: ByteSize,
    /// The largest file a definition may read.
    pub max_file: ByteSize,
    /// The directory whose `*.star` files define the operator's content
    /// types. A directory that does not exist holds none.
    pub dir: PathBuf,
    /// Whether `content-types check` may evaluate a definition from a
    /// request in a process whose memory and processor time the Hub
    /// could not limit.
    pub check_without_limits: bool,
}

impl Default for ContentTypesConfig {
    fn default() -> Self {
        Self {
            eval_timeout: Duration::from_secs(2),
            eval_memory: ByteSize::from_mib(64),
            max_file: ByteSize::from_mib(1),
            dir: PathBuf::from(crate::paths::DEFAULT_CONTENT_TYPES_DIR),
            check_without_limits: false,
        }
    }
}

/// The `[retention]` table.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RetentionConfig {
    /// How long an unused environment is kept.
    pub env_unused: Duration,
    pub logs: Duration,
    pub events: Duration,
}

const DAY: u64 = 24 * 60;

impl Default for RetentionConfig {
    fn default() -> Self {
        Self {
            env_unused: Duration::from_mins(30 * DAY),
            logs: Duration::from_mins(14 * DAY),
            events: Duration::from_mins(90 * DAY),
        }
    }
}

/// The `[telemetry]` table.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TelemetryConfig {
    /// No export when unset.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub otlp_endpoint: Option<String>,
}

/// How a backend runs content.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackendKind {
    /// Transient systemd units started by the helper.
    Systemd,
    /// Plain processes of the Hub's own user. For testing only: content is
    /// not separated from the Hub.
    Process,
    /// Rootless Podman, one runtime user for the host (stage 4.3). Parsed
    /// and checked from piece 4.3-D; the kind itself is built by piece
    /// 4.3-F, and until then such an entry is refused at start.
    Podman,
    /// Pods in a Kubernetes cluster, reached through an agent in each pod
    /// (stage 6).
    Kubernetes,
    /// A backend whose implementation a test gives (stage 4). Only test
    /// builds have it, through the feature `test-kind`; a release refuses
    /// it as an unknown kind.
    #[cfg(any(test, feature = "test-kind"))]
    Test,
}

impl BackendKind {
    /// The kind as the configuration writes it.
    pub const fn as_str(self) -> &'static str {
        match self {
            BackendKind::Systemd => "systemd",
            BackendKind::Process => "process",
            BackendKind::Podman => "podman",
            BackendKind::Kubernetes => "kubernetes",
            #[cfg(any(test, feature = "test-kind"))]
            BackendKind::Test => "test",
        }
    }

    /// Whether a build of the kind runs on a machine or in a container
    /// of its own, where a path of the Hub's machine names nothing (a build
    /// pod on Kubernetes).
    pub const fn builds_away_from_the_hub(self) -> bool {
        matches!(self, BackendKind::Kubernetes)
    }

    /// Whether the kind offers no protection and exists for tests.
    pub const fn testing_only(self) -> bool {
        matches!(self, BackendKind::Process)
    }

    /// Whether the kind can set a deadline for a run (stage 5, §4): the
    /// helper arms a timer for a unit of the service manager, `podman`
    /// reads a deadline file in the container, the agent of a pod holds
    /// it on its own clock (stage 6, C36, piece 6.3-B), and a plain
    /// process of the Hub's own user cannot. The likeness of the nodes
    /// shows it, and does not enforce it (C136(4)).
    pub const fn can_set_deadline(self) -> bool {
        match self {
            BackendKind::Systemd | BackendKind::Podman | BackendKind::Kubernetes => true,
            #[cfg(any(test, feature = "test-kind"))]
            BackendKind::Test => false,
            BackendKind::Process => false,
        }
    }

    /// Whether the kind is the one a test gives, which may stand beside
    /// any other entry. Only `test` is; a kind added later must be put on
    /// one side here.
    pub const fn is_test(self) -> bool {
        match self {
            BackendKind::Systemd
            | BackendKind::Process
            | BackendKind::Podman
            | BackendKind::Kubernetes => false,
            #[cfg(any(test, feature = "test-kind"))]
            BackendKind::Test => true,
        }
    }

    /// Whether an installation of stage 3, which had no `[[backends]]`
    /// choice, ran its content on this kind: only then does the first
    /// start after the upgrade give the rows of before to a default
    /// backend of this kind (C60). Every other kind waits for
    /// `openseat-hub backend assign`. The `test` kind stands in for
    /// `systemd` here, so that a test can start an upgraded database on
    /// its fakes.
    pub const fn ran_earlier_stages(self) -> bool {
        match self {
            BackendKind::Systemd => true,
            BackendKind::Process | BackendKind::Podman | BackendKind::Kubernetes => false,
            #[cfg(any(test, feature = "test-kind"))]
            BackendKind::Test => true,
        }
    }

    /// Whether the helper runs the kind's content, in units of its own:
    /// only then is the Hub's run directory the system's.
    pub const fn uses_helper(self) -> bool {
        match self {
            BackendKind::Systemd => true,
            BackendKind::Process | BackendKind::Podman | BackendKind::Kubernetes => false,
            #[cfg(any(test, feature = "test-kind"))]
            BackendKind::Test => false,
        }
    }

    /// Whether the kind's Rust builds can have what `[cache]` keeps. On
    /// `process` every build runs as the Hub's own user, so nothing would keep
    /// what one person's build left from another's; `podman` and `kubernetes`
    /// build no Rust.
    pub const fn caches_rust(self) -> bool {
        match self {
            BackendKind::Systemd => true,
            BackendKind::Process | BackendKind::Podman | BackendKind::Kubernetes => false,
            #[cfg(any(test, feature = "test-kind"))]
            BackendKind::Test => false,
        }
    }

    /// Whether the kind runs on this host and counts its capacity in
    /// `[limits]`, so that `max_instances` and `max_memory` mean nothing
    /// for it.
    pub const fn uses_host_limits(self) -> bool {
        match self {
            BackendKind::Systemd | BackendKind::Process | BackendKind::Podman => true,
            // The cluster's quota is the operator's to give (C25).
            BackendKind::Kubernetes => false,
            #[cfg(any(test, feature = "test-kind"))]
            BackendKind::Test => false,
        }
    }
}

impl fmt::Display for BackendKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One `[[backends]]` entry.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BackendConfig {
    /// Letters, digits and `-`; unique.
    pub name: String,
    pub kind: BackendKind,
    /// The backend of a space that names none. Exactly one entry has it.
    #[serde(default)]
    pub default: bool,
    /// Hub groups whose members may deploy to it. Empty: everyone who may
    /// deploy. The default backend takes none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub publishers: Vec<String>,
    /// The protections it must have. Without it a `systemd` entry takes
    /// `isolation.require`, a `kubernetes` entry
    /// [`KUBERNETES_REQUIRE`], and any other kind requires none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub require: Option<Vec<Protection>>,
    /// The budget of a kind that counts its own capacity: instances.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_instances: Option<u32>,
    /// The budget of a kind that counts its own capacity: memory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_memory: Option<ByteSize>,
    /// `[backends.podman]`: the settings of a `podman` entry. Without the
    /// table such an entry takes [`PodmanConfig::default`]; any other kind
    /// refuses it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub podman: Option<PodmanConfig>,
    /// `kubernetes` entries only (stage 6, §1): the namespace of content
    /// pods, not the Hub's own (C28). Required.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub namespace: Option<String>,
    /// The claim, in that namespace, of the shared volume. Required.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volume_claim: Option<String>,
    /// The image of the agent and the launcher, by digest (C26). Required.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_image: Option<String>,
    /// `amd64` or `arm64`: a node selector on every pod (C41). Required.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub architecture: Option<String>,
    /// The ids of spaces, first and last, both included; the same on every
    /// `kubernetes` entry (C18). Default [`KUBERNETES_SPACE_UIDS`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub space_uids: Option<(u32, u32)>,
    /// The ids of builds, first and last: one for each running build.
    /// Default [`KUBERNETES_BUILD_UIDS`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_uids: Option<(u32, u32)>,
    /// Names of pull secrets in the content namespace.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub image_pull_secrets: Vec<String>,
    /// A base pod definition (C16), at most 64 KiB.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pod_template_file: Option<PathBuf>,
    /// The least value of a space's `startup_timeout` on this backend.
    /// Default [`KUBERNETES_START_TIMEOUT_FLOOR`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_timeout_floor: Option<Duration>,
    /// The AppArmor profile of content pods (C49): the name of a
    /// `Localhost` profile, or `runtime-default`. Default
    /// [`KUBERNETES_APPARMOR_PROFILE`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub apparmor_profile: Option<String>,
    /// A CPU limit for the agent's container (C50), as a Kubernetes
    /// quantity of at least one CPU (`"1"`, `"2"`, `"1500m"`). Default:
    /// none, a request of 100 m only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_cpu_limit: Option<String>,
    /// A Hub outside the cluster (stage 6, §10.1, C82, C83): the API's
    /// address, `https://<host>:<port>`. Unset: the Hub runs in the
    /// cluster and reaches the API as its pod does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_server: Option<String>,
    /// With `api_server`: the authority that signed the API's certificate,
    /// a file under `server.keys_dir`. Required with it, refused without.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_ca_file: Option<PathBuf>,
    /// With `api_server`: a bearer token of the Hub's account, a file
    /// under `server.keys_dir`, read again at each request with its mode
    /// and owner checked. Required with it, refused without.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_token_file: Option<PathBuf>,
    /// A Hub outside the cluster that reaches the API by a kubeconfig
    /// (stage 6, C98, piece 6.4-I), in place of the three keys above: a
    /// file under `server.keys_dir`, of the Hub's user and mode 0600 or
    /// narrower, read again when it changes and judged at each read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_kubeconfig: Option<PathBuf>,
    /// With `api_kubeconfig`: the context to use. Unset: the file's
    /// `current-context`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_context: Option<String>,
    /// A Hub outside the cluster only (stage 6, piece 6.4-G): the address
    /// of the cluster's name service as the pods use it (the first
    /// `nameserver` of a pod's `resolv.conf`; `kubectl -n kube-system get
    /// service kube-dns`), port 53. A Hub inside reads its own pod's
    /// `resolv.conf`; a Hub outside has the host's, which is not the
    /// pods', so the probes' control (a pod with the network connects to
    /// the name service) cannot be made without it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name_service: Option<String>,
    /// The name of the ConfigMap in the content namespace that holds the
    /// epoch floor of the fence at the API (stage 6, piece 6.4-J, C96
    /// (3)): the chart's `<fullname>-epoch-floor`. With it, every pod the
    /// Hub makes carries its epoch, a Hub that starts alone in its copy of
    /// the state raises the floor to its own epoch, every delete claims
    /// the pod first, and the API refuses a Hub whose epoch is below the
    /// floor. Required of a Hub outside the cluster on PostgreSQL, whose
    /// members several Hubs may be; optional elsewhere.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub epoch_floor: Option<String>,
    /// A Hub outside the cluster only (stage 6, §10.2, C85, piece 6.4-E):
    /// how the Hub reaches the agents. `relay` (the default of a Hub
    /// outside, piece 6.4-E): it dials the relay in the cluster
    /// (`relay_address`), which joins its connection to the pod's agent; the
    /// agent's TLS, its certificate and its epoch pass through unchanged.
    /// `direct`: it dials the pod's address, which the operator's network
    /// routes to its host (the way of the earlier previews; name it to keep
    /// it). A Hub inside always dials the pods itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_route: Option<AgentRoute>,
    /// With `agent_route = "relay"`: the relay's exposed address, an IP
    /// address and a port (`<address>:<port>`, an IPv6 address in
    /// brackets). No name is resolved. Required with `relay`, refused
    /// without.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_address: Option<String>,
    /// With `agent_route = "relay"`: the wait for the relay's answer to
    /// `open`, the connection to the agent included. Default
    /// [`KUBERNETES_RELAY_CONNECT_TIMEOUT`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_connect_timeout: Option<Duration>,
}

/// The way a Hub outside the cluster reaches the agents (stage 6, C85).
///
/// There is no `Default`: the default of a Hub outside is the relay and of a
/// Hub inside the pods' addresses, and [`BackendConfig::kubernetes_agent_route`]
/// is the one place that says so.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentRoute {
    /// The pod's address, routed to the Hub's host by the operator.
    Direct,
    /// Through the relay (C87).
    Relay,
}

impl std::fmt::Display for AgentRoute {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            AgentRoute::Direct => "direct",
            AgentRoute::Relay => "relay",
        })
    }
}

/// The wait for the relay's answer to `open` by default (C87): the
/// connection to the pod's agent is made within it.
pub const KUBERNETES_RELAY_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// The most `relay_connect_timeout` may be.
pub const KUBERNETES_RELAY_CONNECT_TIMEOUT_MAX: Duration = Duration::from_secs(120);

/// How a Hub outside reaches the agents through the relay (C87): the
/// relay's address and the wait for its answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KubernetesRelay {
    pub address: std::net::SocketAddr,
    pub connect_timeout: Duration,
}

/// The address of the relay's exposed endpoint: an IP address and a port.
pub fn parse_relay_address(text: &str) -> Result<std::net::SocketAddr, String> {
    let bad = || {
        format!(
            "`{}` must be the relay's exposed address as an IP address and a port, `<address>:<port>` (an IPv6 address in brackets); no name is resolved",
            text.escape_default()
        )
    };
    let address: std::net::SocketAddr = text.parse().map_err(|_| bad())?;
    if address.port() == 0 {
        return Err(bad());
    }
    let ip = address.ip();
    let unusable = ip.is_unspecified() || ip.is_multicast();
    if unusable {
        return Err(format!(
            "`{address}` is no relay's exposed address a connection can be made to: not the unspecified or a multicast address"
        ));
    }
    Ok(address)
}

/// How a Hub outside the cluster reaches the API of a `kubernetes` entry
/// by a kubeconfig (stage 6, C98, piece 6.4-I): the file, with the keys
/// directory before it, and the context named, if any.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KubernetesKubeconfig {
    pub file: PathBuf,
    /// `None`: the file's `current-context`.
    pub context: Option<String>,
}

/// How a Hub outside the cluster reaches the API of a `kubernetes` entry
/// (stage 6, §10.1, C83): the address of `api_server`, and the two files
/// with the keys directory before them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KubernetesApi {
    /// The host as the API's certificate must name it: a name, or an
    /// address (of version 6 without its brackets).
    pub host: String,
    pub port: u16,
    pub ca_file: PathBuf,
    pub token_file: PathBuf,
}

/// The address of the cluster's name service of a Hub outside (piece
/// 6.4-G): an IP address a pod could connect to.
pub fn parse_name_service(text: &str) -> Result<std::net::IpAddr, String> {
    let address: std::net::IpAddr = text.parse().map_err(|_| {
        format!(
            "`{}` must be the address of the cluster's name service as the pods use it \
             (an IP address, with no port: port 53 is used)",
            text.escape_default()
        )
    })?;
    let unreachable = match address {
        std::net::IpAddr::V4(a) => {
            a.is_unspecified() || a.is_loopback() || a.is_broadcast() || a.is_multicast()
        }
        std::net::IpAddr::V6(a) => {
            a.is_unspecified()
                || a.is_loopback()
                || a.is_multicast()
                || a.to_ipv4_mapped().is_some()
        }
    };
    if unreachable {
        return Err(format!(
            "`{address}` is no address a pod could reach a name service at: not the unspecified, \
             loopback, broadcast or multicast address, and no IPv4-mapped address (name the \
             IPv4 address)"
        ));
    }
    Ok(address)
}

/// The host and the port of an `api_server`: `https://`, a name or an
/// address (of version 6 in brackets), an optional port (443 without),
/// and nothing after it but one `/`.
pub fn parse_api_server(text: &str) -> Result<(String, u16), String> {
    let wrong = || {
        format!(
            "`{}` must be `https://<host>:<port>`: a name or an address (of version 6 in \
             brackets) and a port, with no path, user or query",
            text.escape_default()
        )
    };
    let rest = text.strip_prefix("https://").ok_or_else(wrong)?;
    let rest = rest.strip_suffix('/').unwrap_or(rest);
    if rest.is_empty() || rest.contains(['/', '@', '?', '#']) {
        return Err(wrong());
    }
    let (host, port) = if let Some(bracketed) = rest.strip_prefix('[') {
        let (address, after) = bracketed.split_once(']').ok_or_else(wrong)?;
        address.parse::<std::net::Ipv6Addr>().map_err(|_| wrong())?;
        let port = match after {
            "" => None,
            _ => Some(after.strip_prefix(':').ok_or_else(wrong)?),
        };
        (address.to_owned(), port)
    } else {
        match rest.split_once(':') {
            Some((host, port)) => (host.to_owned(), Some(port)),
            None => (rest.to_owned(), None),
        }
    };
    if host.is_empty()
        || !host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':'))
    {
        return Err(wrong());
    }
    let port = match port {
        None => 443,
        Some(p) => p.parse::<u16>().ok().filter(|p| *p > 0).ok_or_else(wrong)?,
    };
    Ok((host, port))
}

/// Whether `name` is a Kubernetes object name of the DNS-subdomain form.
fn is_dns_subdomain(name: &str) -> bool {
    let edge = |c: Option<char>| c.is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit());
    !name.is_empty()
        && name.len() <= 253
        && edge(name.chars().next())
        && edge(name.chars().last())
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '.')
}

/// Whether `path` is a file under the keys directory as written: relative,
/// not empty, and with no `..`.
fn under_keys_dir(path: &Path) -> bool {
    !path.as_os_str().is_empty()
        && path
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
}

/// The default `apparmor_profile` of a `kubernetes` entry (C49).
pub const KUBERNETES_APPARMOR_PROFILE: &str = "openseat-content-1";

/// The default `space_uids` of a `kubernetes` entry.
pub const KUBERNETES_SPACE_UIDS: (u32, u32) = (100_000, 165_535);

/// The default `build_uids` of a `kubernetes` entry.
pub const KUBERNETES_BUILD_UIDS: (u32, u32) = (170_000, 170_999);

/// What a `kubernetes` entry requires when it gives no `require` (stage
/// 6, §1, C13). `distinct_identity` is not among them, and its absence
/// makes the backend unprotected all the same (C19).
pub const KUBERNETES_REQUIRE: [Protection; 4] = [
    Protection::FsIsolation,
    Protection::PeerIsolation,
    Protection::NetworkPolicy,
    Protection::SurvivesHubRestart,
];

/// The default `start_timeout_floor` of a `kubernetes` entry.
pub const KUBERNETES_START_TIMEOUT_FLOOR: Duration = Duration::from_mins(3);

/// The largest base pod definition (C16), in bytes. Enforced where the
/// file is read, by the kind; the configuration only checks the path.
pub const KUBERNETES_POD_TEMPLATE_MAX: u64 = 64 * 1024;

impl BackendConfig {
    /// An entry with every key a kind may add left out, for the entries
    /// that are made in code: `..BackendConfig::unset()` fills the rest.
    pub const fn unset() -> Self {
        Self {
            name: String::new(),
            kind: BackendKind::Systemd,
            default: false,
            publishers: Vec::new(),
            require: None,
            max_instances: None,
            max_memory: None,
            podman: None,
            namespace: None,
            volume_claim: None,
            agent_image: None,
            architecture: None,
            space_uids: None,
            build_uids: None,
            image_pull_secrets: Vec::new(),
            pod_template_file: None,
            start_timeout_floor: None,
            apparmor_profile: None,
            agent_cpu_limit: None,
            api_server: None,
            api_ca_file: None,
            api_token_file: None,
            api_kubeconfig: None,
            api_context: None,
            name_service: None,
            epoch_floor: None,
            agent_route: None,
            relay_address: None,
            relay_connect_timeout: None,
        }
    }

    /// Whether this entry is reached from outside the cluster (stage 6,
    /// §10, C82): it names `api_server` or `api_kubeconfig`.
    pub fn api_outside(&self) -> bool {
        self.api_server.is_some() || self.api_kubeconfig.is_some()
    }

    /// The kubeconfig a Hub outside the cluster reaches the API of this
    /// entry by (C98), under `keys_dir`; `None` for an entry without
    /// `api_kubeconfig`.
    pub fn kubernetes_kubeconfig(&self, keys_dir: &Path) -> Option<KubernetesKubeconfig> {
        Some(KubernetesKubeconfig {
            file: keys_dir.join(self.api_kubeconfig.as_ref()?),
            context: self.api_context.clone(),
        })
    }

    /// How a Hub outside the cluster reaches the API of this entry, the
    /// files under `keys_dir`; `None` for an entry without `api_server`
    /// (a Hub in the cluster), or one the configuration's check refuses.
    pub fn kubernetes_api(&self, keys_dir: &Path) -> Option<KubernetesApi> {
        let (host, port) = parse_api_server(self.api_server.as_deref()?).ok()?;
        Some(KubernetesApi {
            host,
            port,
            ca_file: keys_dir.join(self.api_ca_file.as_ref()?),
            token_file: keys_dir.join(self.api_token_file.as_ref()?),
        })
    }

    /// The cluster's name service of a Hub outside (piece 6.4-G), on port
    /// 53; `None` where the entry names none (or the check refuses it).
    pub fn kubernetes_name_service(&self) -> Option<std::net::SocketAddr> {
        let address = parse_name_service(self.name_service.as_deref()?).ok()?;
        Some(std::net::SocketAddr::new(address, 53))
    }

    /// The way a Hub outside reaches the agents of this entry (C85): its
    /// own `agent_route`, or, for a Hub outside, the relay (piece 6.4-E);
    /// a Hub inside dials the pods (`direct`).
    pub fn kubernetes_agent_route(&self) -> AgentRoute {
        match self.agent_route {
            Some(route) => route,
            None if self.api_outside() => AgentRoute::Relay,
            None => AgentRoute::Direct,
        }
    }

    /// The relay of an entry with `agent_route = "relay"`; `None` for
    /// `direct`, or where the entry's check refuses the address.
    pub fn kubernetes_relay(&self) -> Option<KubernetesRelay> {
        if self.kubernetes_agent_route() != AgentRoute::Relay {
            return None;
        }
        Some(KubernetesRelay {
            address: parse_relay_address(self.relay_address.as_deref()?).ok()?,
            connect_timeout: self
                .relay_connect_timeout
                .unwrap_or(KUBERNETES_RELAY_CONNECT_TIMEOUT),
        })
    }

    /// The AppArmor profile of a `kubernetes` entry, its own or the
    /// default.
    pub fn kubernetes_apparmor_profile(&self) -> &str {
        self.apparmor_profile
            .as_deref()
            .unwrap_or(KUBERNETES_APPARMOR_PROFILE)
    }

    /// The space ids of a `kubernetes` entry, its own or the default.
    pub fn kubernetes_space_uids(&self) -> (u32, u32) {
        self.space_uids.unwrap_or(KUBERNETES_SPACE_UIDS)
    }

    /// The build ids of a `kubernetes` entry, its own or the default. Two
    /// entries default to the same range, so the allocator of build ids in
    /// piece 6.1 must count across every `kubernetes` entry of the Hub
    /// (C18), not within one.
    pub fn kubernetes_build_uids(&self) -> (u32, u32) {
        self.build_uids.unwrap_or(KUBERNETES_BUILD_UIDS)
    }

    /// The keys that only a `kubernetes` entry takes, by name, for those
    /// this entry gives.
    pub fn kubernetes_keys_given(&self) -> Vec<&'static str> {
        [
            ("namespace", self.namespace.is_some()),
            ("volume_claim", self.volume_claim.is_some()),
            ("agent_image", self.agent_image.is_some()),
            ("architecture", self.architecture.is_some()),
            ("space_uids", self.space_uids.is_some()),
            ("build_uids", self.build_uids.is_some()),
            ("image_pull_secrets", !self.image_pull_secrets.is_empty()),
            ("pod_template_file", self.pod_template_file.is_some()),
            ("start_timeout_floor", self.start_timeout_floor.is_some()),
            ("apparmor_profile", self.apparmor_profile.is_some()),
            ("agent_cpu_limit", self.agent_cpu_limit.is_some()),
            ("api_server", self.api_server.is_some()),
            ("api_ca_file", self.api_ca_file.is_some()),
            ("api_token_file", self.api_token_file.is_some()),
            ("api_kubeconfig", self.api_kubeconfig.is_some()),
            ("api_context", self.api_context.is_some()),
            ("name_service", self.name_service.is_some()),
            ("epoch_floor", self.epoch_floor.is_some()),
            ("agent_route", self.agent_route.is_some()),
            ("relay_address", self.relay_address.is_some()),
            (
                "relay_connect_timeout",
                self.relay_connect_timeout.is_some(),
            ),
        ]
        .into_iter()
        .filter_map(|(key, given)| given.then_some(key))
        .collect()
    }

    /// The settings of a `podman` entry, its own or the defaults; `None`
    /// for an entry of another kind.
    pub fn podman_settings(&self) -> Option<PodmanConfig> {
        (self.kind == BackendKind::Podman).then(|| self.podman.clone().unwrap_or_default())
    }

    /// The first and the last group id for the volumes of galaxies on this
    /// backend: `isolation.volume_gids` for a `systemd` entry, and
    /// [`PodmanConfig::volume_group_ids`] for a `podman` entry. `None` for a
    /// kind whose volumes have no group, and where no range can be used.
    pub fn volume_groups(&self, isolation: &IsolationConfig) -> Option<IdRange> {
        match self.kind {
            BackendKind::Systemd => isolation.volume_gids,
            _ => {
                let (first, last) = self.podman_settings()?.volume_group_ids().ok()?;
                Some([first, last])
            }
        }
    }

    /// The ids that own a space's files under this backend, as text, for
    /// the likeness of nodes (stage 5, §6): the subordinate ranges of a
    /// `podman` entry, the helper's range of a `systemd` entry, and
    /// nothing for a kind that does not separate users.
    pub fn id_range_text(&self, isolation: &IsolationConfig) -> String {
        match self.kind {
            BackendKind::Podman => {
                let podman = self.podman.clone().unwrap_or_default();
                let mut text = format!("{:?} {:?}", podman.space_uids, podman.build_uids);
                // The groups of volumes only when they are not the default,
                // so that a node of a release before volumes, or one that
                // writes the default out, is like the others.
                if let Some([first, last]) = podman.volume_gids
                    && (first, last) != crate::podman::DEFAULT_VOLUME_GIDS
                {
                    text.push_str(&format!(" volumes {:?}", (first, last)));
                }
                text
            }
            BackendKind::Systemd => format!("{:?}", isolation.uid_range),
            BackendKind::Kubernetes => format!(
                "{:?} {:?}",
                self.kubernetes_space_uids(),
                self.kubernetes_build_uids()
            ),
            _ => String::new(),
        }
    }
}

/// `[backends.podman]`: how the Hub reaches the runtime of a `podman`
/// backend, and the ids its containers run under (stage 4.3, C76, C100).
/// The defaults are those the set-up of piece 4.3-E prints.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PodmanConfig {
    /// The socket of Podman's API.
    pub socket: PathBuf,
    /// The user that runs Podman and serves the socket.
    pub runtime_user: String,
    /// The container-side ids of spaces, first and last, both included.
    pub space_uids: (u32, u32),
    /// The container-side ids of running builds, first and last.
    pub build_uids: (u32, u32),
    /// The time limit of one call of the API.
    pub api_timeout: Duration,
    /// A Podman version outside 4.9.x to run on anyway, exactly as Podman
    /// writes it (C100). Without it such a version is refused.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub accept_version: Option<String>,
    /// The container-side group ids of volumes, first and last (GX-27).
    /// [`PodmanConfig::volume_group_ids`] gives those in use.
    #[serde(
        deserialize_with = "two_numbers_if_set",
        skip_serializing_if = "Option::is_none"
    )]
    pub volume_gids: Option<IdRange>,
}

impl PodmanConfig {
    /// The container-side group ids the entry's volumes have, first and
    /// last: `volume_gids`, or [`crate::podman::DEFAULT_VOLUME_GIDS`]. The
    /// Hub and the helper both ask here. `Err`, with what to change, when
    /// the range meets another of the entry: then it has no volumes. The
    /// configuration refuses such a range where it is given; the default is
    /// no reason to refuse an entry that worked without volumes.
    pub fn volume_group_ids(&self) -> Result<(u32, u32), String> {
        let (first, last) = match self.volume_gids {
            Some([first, last]) => (first, last),
            None => crate::podman::DEFAULT_VOLUME_GIDS,
        };
        match crate::podman::check_volume_gids((first, last), self.space_uids, self.build_uids) {
            Ok(()) => Ok((first, last)),
            Err(why) if self.volume_gids.is_some() => Err(format!("volume_gids {why}")),
            Err(why) => Err(format!(
                "the entry gives no `volume_gids`, and the default {why}, with `volume_gids` in \
                 `[backends.podman]`"
            )),
        }
    }
}

impl Default for PodmanConfig {
    fn default() -> Self {
        Self {
            socket: PathBuf::from(crate::podman::DEFAULT_SOCKET),
            runtime_user: crate::podman::DEFAULT_RUNTIME_USER.to_owned(),
            space_uids: crate::podman::DEFAULT_SPACE_UIDS,
            build_uids: crate::podman::DEFAULT_BUILD_UIDS,
            api_timeout: Duration::from_secs(10),
            accept_version: None,
            volume_gids: None,
        }
    }
}

/// The most space ids a `podman` entry may have: the set-up's tmpfs of the
/// kind's runtime tree is sized for this many spaces (C115(2)).
pub const PODMAN_MAX_SPACE_UIDS: u32 = 50_001;

/// The most build ids a `podman` entry may have: the set-up's tmpfs is
/// sized for this many builds at once.
pub const PODMAN_MAX_BUILD_UIDS: u32 = 1_000;

/// The most containers the Hub may have under one `podman` entry: what a
/// `list` of the runtime holds within its cap of 32 MiB when every
/// container carries the largest labels and an image's labels of 16 KiB
/// (C116(3)). The same number as `openseat_exec::podman::spec::
/// MAX_LISTED_CONTAINERS`, which a test of that crate compares.
pub const PODMAN_MAX_CONTAINERS: u32 = 936;

/// Containers of a `podman` backend that no limit of the configuration
/// counts: maintenance, probe and self-test containers (C116(3)). The
/// maintenance containers a failed clean-up left are among them: at most
/// `openseat_exec::podman::maint::MAX_LEFT_OVER` (8) at once (C120(2)),
/// which a test of that crate compares. The other 24 are for maintenance
/// under way, probes and self-tests at once.
///
/// Every container the kind makes counts under one term of the cap
/// (C125(7)), and the kind keeps to this:
/// - `limits.host_instances`: each instance's container, also an old and
///   a new instance of a replacement, which are two instances;
/// - `limits.concurrent_runs`: each run's container, also a document
///   rendered at deployment, which is a run;
/// - `builds.concurrent`: each build's container, also a resolution or a
///   lock, which takes a build's turn;
/// - each of these again, doubled: what a failed clean-up leaves until
///   housekeeping removes it;
/// - this reserve: maintenance, probes and the self-tests of images. The
///   checks of images at start run one at a time, so that they take one
///   of the 24 places at once, whatever the number of `[[images]]`
///   entries ([`crate::podman::MAX_IMAGES`]).
///
/// A container that falls under none of these terms is a change of the
/// cap.
pub const PODMAN_OTHER_CONTAINERS: u32 = 32;

/// One `[[images]]` entry (stage 4.3, §4 of the plan): an image a
/// `podman` backend runs content in.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImageConfig {
    /// What a space refers to: lower-case letters, digits and `-`; unique.
    pub name: String,
    /// How the image is found in Podman's storage: a name with a tag, or
    /// an id.
    pub reference: String,
    /// The Python interpreters inside the image.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub python: Vec<Interpreter>,
    /// The R interpreters inside the image.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub r: Vec<Interpreter>,
    /// The Rust toolchains inside the image: `path` is the toolchain's own
    /// `cargo`, with `rustc` beside it, as in `[[interpreters.rust]]`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rust: Vec<Interpreter>,
    /// The tools of stage 2a inside the image, by name: the directory
    /// that holds each tool's program.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub tools: BTreeMap<String, PathBuf>,
    /// `repositories.r_platform` for this image.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub r_platform: Option<String>,
}

/// The `[safeguards]` table (stage 4).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SafeguardsConfig {
    /// For a test on this machine only: lifts what a Hub withholds while a
    /// backend runs content unprotected. With it every publisher gets
    /// every external token. Accepted only with a loopback `server.listen`
    /// and `server.hub_host`.
    pub allow_unprotected: bool,
}

/// Which database the Hub keeps its records in: `database.kind`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DatabaseKind {
    /// One SQLite file in the data directory, as before stage 5.
    #[default]
    Sqlite,
    /// A schema of a PostgreSQL database (stage 5).
    Postgres,
}

impl DatabaseKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            DatabaseKind::Sqlite => "sqlite",
            DatabaseKind::Postgres => "postgres",
        }
    }
}

/// How the connection to PostgreSQL is protected: `database.tls`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DatabaseTls {
    /// The server's certificate chains to a trusted CA and names the host.
    #[default]
    VerifyFull,
    /// The certificate chains to a trusted CA. The design lets it skip the
    /// name; the client library of this release checks the name all the
    /// same (see `docs/postgres.md`).
    VerifyCa,
    /// No TLS: only for a Unix socket directory.
    Disable,
}

impl DatabaseTls {
    pub const fn as_str(self) -> &'static str {
        match self {
            DatabaseTls::VerifyFull => "verify-full",
            DatabaseTls::VerifyCa => "verify-ca",
            DatabaseTls::Disable => "disable",
        }
    }
}

/// The `[database]` table (stage 5). Without it the Hub uses SQLite in
/// `server.data_dir`, as before. With SQLite no key but `kind` may be
/// written. There is no `password` key: the password is read from
/// `password_file` only, by [`DatabaseConfig::read_password`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DatabaseConfig {
    pub kind: DatabaseKind,
    /// A host name or address, or the absolute path of a Unix socket
    /// directory. Required for PostgreSQL.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    pub port: u16,
    /// The database.
    pub name: String,
    /// The role.
    pub user: String,
    /// The schema the role's `search_path` must name, alone. Never written
    /// into SQL.
    pub schema: String,
    /// The file that holds the password: none for sign-in by certificate
    /// or over a socket.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub password_file: Option<PathBuf>,
    pub tls: DatabaseTls,
    /// CA certificates in PEM, trusted for the server.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tls_ca_file: Option<PathBuf>,
    /// A client certificate and its key in PEM: both or neither.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tls_client_cert: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tls_client_key: Option<PathBuf>,
    /// Connections in all: three quarters for requests, the rest for
    /// background work and readiness, and one for the Hub's lease.
    pub pool_size: u32,
    /// To connect, and to wait for a free connection.
    pub connect_timeout: Duration,
    /// Sent at connection; the Hub's own limit on a call is this and 5 s.
    pub statement_timeout: Duration,
    /// Sent at connection: how long a write waits for a lock.
    pub lock_timeout: Duration,
}

impl Default for DatabaseConfig {
    fn default() -> Self {
        Self {
            kind: DatabaseKind::Sqlite,
            host: None,
            port: 5432,
            name: "openseat".into(),
            user: "openseat_hub".into(),
            schema: "openseat".into(),
            password_file: None,
            tls: DatabaseTls::VerifyFull,
            tls_ca_file: None,
            tls_client_cert: None,
            tls_client_key: None,
            pool_size: 16,
            connect_timeout: Duration::from_secs(5),
            statement_timeout: Duration::from_secs(30),
            lock_timeout: Duration::from_secs(5),
        }
    }
}

/// The `[node]` table (stage 5, milestone 5.2): the only part of the
/// configuration that must differ between the nodes of a cluster.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NodeConfig {
    /// The node's name: lower-case letters, digits and `-`, at most 40
    /// characters. Unique in the cluster and lasting. Without the key:
    /// the host's own name on PostgreSQL, `local` on SQLite (C85).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// The directory of the member's lock file `member.lock` (C93,
    /// C116(3)): an absolute path on this machine. Without the key:
    /// `/run/openseat` where a backend uses the helper, else `run` in
    /// the data directory. Only the lock is there; every other runtime
    /// file stays where it was.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runtime_dir: Option<PathBuf>,
}

/// The longest name of a node.
pub const MAX_NODE_NAME: usize = 40;
/// The name of the one node of an installation on SQLite, unless
/// `node.name` is set.
pub const SQLITE_NODE_NAME: &str = "local";

/// Whether `name` can be a node's name: 1 to 40 lower-case letters,
/// digits and `-`.
pub fn is_node_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_NODE_NAME
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

impl NodeConfig {
    /// The name this node goes by (C85): `node.name` when it is set; else
    /// `local` on SQLite, and on PostgreSQL the name made from the host's
    /// own name `host_name` ([`name_from_host`], C116(4)). A host without
    /// a name is refused, naming the key.
    pub fn resolve(&self, sqlite: bool, host_name: &str) -> Result<String, ConfigError> {
        if let Some(name) = &self.name {
            return Ok(name.clone());
        }
        if sqlite {
            return Ok(SQLITE_NODE_NAME.to_owned());
        }
        let name = name_from_host(host_name);
        if is_node_name(&name) {
            return Ok(name);
        }
        Err(fail(
            "node.name",
            format!(
                "is not set, and this host has no name of its own: set node.name to 1 to \
                 {MAX_NODE_NAME} lower-case letters, digits and `-`"
            ),
        ))
    }
}

/// The default name of a node, made from its host's name (C116(4)):
/// letters in lower case, every character outside `a` to `z`, `0` to `9`
/// and `-` as `-`, cut to [`MAX_NODE_NAME`] characters. So a host named
/// `Hub_1.example.com` gives `hub-1-example-com`. Two hosts whose names
/// fall together are told apart by `node.name`. A name set with
/// `node.name` is never changed: it is checked as it is written.
pub fn name_from_host(host_name: &str) -> String {
    host_name
        .chars()
        .take(MAX_NODE_NAME)
        .map(|c| {
            let c = c.to_ascii_lowercase();
            if c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect()
}

/// Whether `name` can be the balancer's cookie: 1 to 64 letters, digits,
/// `-` and `_`, the first a letter. The name goes into a header line, so
/// nothing else is taken (C110).
pub fn is_cookie_name(name: &str) -> bool {
    name.len() <= 64
        && name.bytes().next().is_some_and(|b| b.is_ascii_alphabetic())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// The `[cluster]` table (stage 5, milestone 5.2). Only with PostgreSQL;
/// every key must be equal on every node.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ClusterConfig {
    /// Silence after which a node may be declared gone.
    pub node_timeout: Duration,
    /// How long a run continues without its Hub confirming it.
    pub run_grace: Duration,
    /// How often a node looks for changes and queued runs.
    pub poll_interval: Duration,
    /// The name of the cookie that the balancer in front of the nodes
    /// keeps a browser on its node by; its value is the node's name
    /// (C98, C110). Without the key a space that another node holds is
    /// answered with `503` only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub balancer_cookie: Option<String>,
    /// What the balancer's cookie holds: the node's name (C98), or, behind
    /// Traefik on a cluster, the value Traefik computes for the replica's
    /// pod address and port, which the Hub computes the same way (stage 6,
    /// piece 6.3-C; C63). Needs `balancer_cookie`.
    #[serde(skip_serializing_if = "BalancerCookieValue::is_node")]
    pub balancer_cookie_value: BalancerCookieValue,
}

/// What the balancer's cookie holds (`cluster.balancer_cookie_value`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BalancerCookieValue {
    /// The name of the node that holds the space (C98).
    #[default]
    Node,
    /// Traefik's own value for a Hub replica: the first 16 hexadecimal
    /// digits of `sha256("http://<pod address>:<port>")` (C63). Only for
    /// a Hub that runs as a pod of a cluster.
    Traefik,
}

impl BalancerCookieValue {
    fn is_node(&self) -> bool {
        *self == BalancerCookieValue::Node
    }

    pub fn as_str(self) -> &'static str {
        match self {
            BalancerCookieValue::Node => "node",
            BalancerCookieValue::Traefik => "traefik",
        }
    }
}

impl Default for ClusterConfig {
    fn default() -> Self {
        Self {
            node_timeout: Duration::from_secs(30),
            run_grace: Duration::from_secs(300),
            poll_interval: Duration::from_secs(2),
            balancer_cookie: None,
            balancer_cookie_value: BalancerCookieValue::Node,
        }
    }
}

impl ClusterConfig {
    fn is_default(&self) -> bool {
        *self == ClusterConfig::default()
    }
}

/// The `[kubernetes]` table (stage 6): the Hub as a pod of a cluster.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct KubernetesConfig {
    /// A Hub on SQLite in a pod whose database file is on a volume that
    /// more than one pod could mount (a claim without `ReadWriteOncePod`)
    /// starts only with this set (stage 6, C33 (e), C81): two Hub pods
    /// could then open one SQLite file, and keeping them from it is the
    /// operator's. No effect on PostgreSQL or outside a pod.
    pub accept_shared_volume_risk: bool,
}

impl KubernetesConfig {
    fn is_default(&self) -> bool {
        *self == KubernetesConfig::default()
    }
}

/// Refuses, in the file as written, any key of `[cluster]` with SQLite:
/// an installation on SQLite has one node. A default cannot be told apart
/// from an absent key once the file is read.
fn refuse_cluster_keys(table: &toml::Table) -> Check {
    let Some(cluster) = table.get("cluster").and_then(toml::Value::as_table) else {
        return Ok(());
    };
    let sqlite = table
        .get("database")
        .and_then(toml::Value::as_table)
        .and_then(|database| database.get("kind"))
        .is_none_or(|kind| kind.as_str() == Some(DatabaseKind::Sqlite.as_str()));
    if sqlite && let Some(key) = cluster.keys().next() {
        return Err(fail(
            &format!("cluster.{key}"),
            "is used only with database.kind = \"postgres\": an installation on SQLite has one \
             node; remove the [cluster] table, or move the installation to PostgreSQL",
        ));
    }
    Ok(())
}

/// The keys of `[database]` that only PostgreSQL takes: all but `kind`.
const POSTGRES_ONLY_KEYS: [&str; 14] = [
    "host",
    "port",
    "name",
    "user",
    "schema",
    "password_file",
    "tls",
    "tls_ca_file",
    "tls_client_cert",
    "tls_client_key",
    "pool_size",
    "connect_timeout",
    "statement_timeout",
    "lock_timeout",
];

/// The most bytes of a password file.
const MAX_PASSWORD_FILE_BYTES: u64 = 4096;

/// The database's password, read from `database.password_file`. It is
/// never formatted: its `Debug` shows no character of it, and it has no
/// `Display`.
#[derive(Clone, PartialEq, Eq)]
pub struct DatabasePassword(String);

impl DatabasePassword {
    /// The password, for the one place that sends it to the server.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for DatabasePassword {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("DatabasePassword(hidden)")
    }
}

impl DatabaseConfig {
    pub fn is_sqlite(&self) -> bool {
        self.kind == DatabaseKind::Sqlite
    }

    /// Reads the password from `password_file`; `None` without the key.
    /// The file must belong to the Hub's user (`hub_uid`) or to root, and
    /// no other user may read or write it (mode `0600` or `0400`). A
    /// symbolic link is followed and the file it names is checked. One
    /// trailing `\n` or `\r\n` is removed and nothing else is changed.
    ///
    /// The error names the key and the file, never what the file holds.
    pub fn read_password(&self, hub_uid: u32) -> Result<Option<DatabasePassword>, ConfigError> {
        let Some(path) = &self.password_file else {
            return Ok(None);
        };
        let key = "database.password_file";
        let bytes = read_private_file(key, path, hub_uid, true)?;
        let shown = path.display();
        let bytes = bytes
            .strip_suffix(b"\r\n")
            .or_else(|| bytes.strip_suffix(b"\n"))
            .unwrap_or(&bytes);
        let password = std::str::from_utf8(bytes).map_err(|_| {
            fail(
                key,
                format!("{shown} does not hold a password in UTF-8; write the password as text"),
            )
        })?;
        if password.is_empty() {
            return Err(fail(
                key,
                format!("{shown} is empty; write the password in it, or remove the key"),
            ));
        }
        if password.contains('\0') {
            return Err(fail(
                key,
                format!("{shown} holds a zero byte, which a password cannot hold"),
            ));
        }
        Ok(Some(DatabasePassword(password.to_owned())))
    }

    /// Checks `tls_client_key` as the password file is checked: the
    /// Hub's user or root owns it, and no other user may read it.
    pub fn check_client_key(&self, hub_uid: u32) -> Result<(), ConfigError> {
        match &self.tls_client_key {
            Some(path) => {
                read_private_file("database.tls_client_key", path, hub_uid, false).map(|_| ())
            }
            None => Ok(()),
        }
    }
}

/// Opens a file that holds a secret and checks it: a regular file of at
/// most [`MAX_PASSWORD_FILE_BYTES`], owned by `hub_uid` or root, that no
/// other user can read or write. A symbolic link is followed: the checks
/// are of the file opened. With `read`, its bytes are returned. Messages
/// name `key` and the path, never the content.
fn read_private_file(
    key: &str,
    path: &Path,
    hub_uid: u32,
    read: bool,
) -> Result<Vec<u8>, ConfigError> {
    use std::io::Read;
    let shown = path.display();
    // The kind first: opening a named pipe would wait for a writer, and
    // the start would hang without a word.
    let before = std::fs::metadata(path)
        .map_err(|e| fail(key, format!("{shown} cannot be opened ({})", e.kind())))?;
    if !before.is_file() {
        return Err(fail(key, format!("{shown} is not a file")));
    }
    let file = std::fs::File::open(path)
        .map_err(|e| fail(key, format!("{shown} cannot be opened ({})", e.kind())))?;
    let meta = file
        .metadata()
        .map_err(|e| fail(key, format!("{shown} cannot be read ({})", e.kind())))?;
    // The checks below are of the file opened, which must be the one
    // looked at.
    #[cfg(unix)]
    let same = {
        use std::os::unix::fs::MetadataExt;
        before.dev() == meta.dev() && before.ino() == meta.ino()
    };
    #[cfg(not(unix))]
    let same = true;
    if !meta.is_file() || !same {
        return Err(fail(
            key,
            format!("{shown} changed while it was read; try again"),
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        if meta.uid() != hub_uid && meta.uid() != 0 {
            return Err(fail(
                key,
                format!(
                    "{shown} belongs to another user (uid {}), who could change it; make the \
                     Hub's user its owner with `chown`",
                    meta.uid()
                ),
            ));
        }
        if meta.permissions().mode() & 0o077 != 0 {
            return Err(fail(
                key,
                format!(
                    "{shown} can be read or changed by other users of the host; run `chmod 600 \
                     {shown}`"
                ),
            ));
        }
    }
    #[cfg(not(unix))]
    let _ = hub_uid;
    if !read {
        return Ok(Vec::new());
    }
    if meta.len() > MAX_PASSWORD_FILE_BYTES {
        return Err(fail(
            key,
            format!(
                "{shown} is larger than {MAX_PASSWORD_FILE_BYTES} bytes; it must hold the password alone"
            ),
        ));
    }
    let mut bytes = Vec::new();
    file.take(MAX_PASSWORD_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| fail(key, format!("{shown} cannot be read ({})", e.kind())))?;
    if bytes.len() as u64 > MAX_PASSWORD_FILE_BYTES {
        return Err(fail(
            key,
            format!(
                "{shown} is larger than {MAX_PASSWORD_FILE_BYTES} bytes; it must hold the password alone"
            ),
        ));
    }
    Ok(bytes)
}

/// Refuses, in the file as written, a `password` key in `[database]`, and
/// with SQLite any key of `[database]` but `kind`: a half-made move to
/// PostgreSQL must not be ignored. A default cannot be told apart from an
/// absent key once the file is read. The value of a key is never part of
/// the message.
fn refuse_database_keys(table: &toml::Table) -> Check {
    let Some(database) = table.get("database").and_then(toml::Value::as_table) else {
        return Ok(());
    };
    if database.contains_key("password") {
        return Err(fail(
            "database.password",
            "is not a key: the configuration holds no password. Write the password in a file \
             that only the Hub's user can read, and name that file with \
             database.password_file",
        ));
    }
    let sqlite = database
        .get("kind")
        .is_none_or(|kind| kind.as_str() == Some(DatabaseKind::Sqlite.as_str()));
    if sqlite
        && let Some(key) = POSTGRES_ONLY_KEYS
            .iter()
            .find(|key| database.contains_key(**key))
    {
        return Err(fail(
            &format!("database.{key}"),
            "is used only with database.kind = \"postgres\", and SQLite takes no other key of \
             [database]; set database.kind = \"postgres\", or remove the key",
        ));
    }
    Ok(())
}

/// Whether `text` can be one of the names of `[database]`: 1 to 63 bytes,
/// with no control character.
fn is_database_name(text: &str) -> bool {
    !text.is_empty() && text.len() <= 63 && !text.chars().any(char::is_control)
}

/// Whether `text` holds what a connection URL or a list of connection
/// options would: a scheme, an `@`, an `=` or white space (stage 5,
/// C57(5)). Such a value may carry a password, and is refused before it
/// is printed or logged.
fn holds_connection_text(text: &str) -> bool {
    text.contains("://") || text.contains(['@', '=']) || text.chars().any(char::is_whitespace)
}

/// What a value refused by [`holds_connection_text`] is told.
const NOT_A_URL: &str = "must be one value, not a URL or connection options: it may hold no scheme (`://`), no `@`, no `=` and no white space. The password goes in database.password_file";

/// Whether `text` can be the schema: an identifier PostgreSQL keeps as
/// written without quotes, `[a-z_][a-z0-9_]*`, at most 63 bytes.
fn is_schema_name(text: &str) -> bool {
    text.len() <= 63
        && text
            .as_bytes()
            .first()
            .is_some_and(|b| b.is_ascii_lowercase() || *b == b'_')
        && text
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

/// Who may sign in with a local password: `auth.local`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LocalSignIn {
    /// Anyone whose account has a local password.
    #[default]
    All,
    /// Only accounts with the `admin` role, so that an operator can sign
    /// in when a provider cannot be used.
    AdminOnly,
}

/// The kind of a sign-in provider.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderKind {
    /// OpenID Connect: endpoints and keys are discovered from the issuer.
    Oidc,
    /// Plain OAuth 2.0, for a service without OIDC.
    Oauth2,
    /// SAML 2.0: the identity provider's metadata is a file (stage 3c).
    Saml,
    /// The accounts of the Hub's own host, checked by `openseat-pam`
    /// (stage 3c).
    Pam,
}

impl ProviderKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            ProviderKind::Oidc => "oidc",
            ProviderKind::Oauth2 => "oauth2",
            ProviderKind::Saml => "saml",
            ProviderKind::Pam => "pam",
        }
    }
}

/// Whether an account is created at a person's first sign-in through a
/// provider. Written as `"never"`, `"always"`, or a list of provider
/// groups whose members get an account.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum CreateAccounts {
    #[default]
    Never,
    Always,
    Groups(Vec<String>),
}

impl Serialize for CreateAccounts {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self {
            CreateAccounts::Never => s.serialize_str("never"),
            CreateAccounts::Always => s.serialize_str("always"),
            CreateAccounts::Groups(groups) => groups.serialize(s),
        }
    }
}

impl<'de> Deserialize<'de> for CreateAccounts {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Written {
            Word(String),
            Groups(Vec<String>),
        }
        match Written::deserialize(d).map_err(|_| {
            serde::de::Error::custom(
                "create_accounts must be \"never\", \"always\" or a list of provider groups",
            )
        })? {
            Written::Word(word) if word == "never" => Ok(CreateAccounts::Never),
            Written::Word(word) if word == "always" => Ok(CreateAccounts::Always),
            Written::Word(word) => Err(serde::de::Error::custom(format!(
                "create_accounts is `{word}`; use \"never\", \"always\" or a list of provider groups"
            ))),
            Written::Groups(groups) => Ok(CreateAccounts::Groups(groups)),
        }
    }
}

/// The name of the server role an account made at first sign-in gets, when
/// the provider does not say: `viewer`.
fn default_created_role() -> String {
    "viewer".to_owned()
}

/// Whether `name` may be a provider's `default_role`: a server role's name,
/// but never `admin`. Whether a role of that name exists is not known here;
/// `check` reports it.
pub fn check_default_role(name: &str) -> Result<(), String> {
    if name == "admin" {
        return Err("`admin` cannot be the role of a created account".to_owned());
    }
    if matches!(name, "viewer" | "publisher") {
        return Ok(());
    }
    crate::api::roles::check_role_name(name).map_err(str::to_owned)
}

fn default_provider_scopes() -> Vec<String> {
    ["openid", "profile", "email"].map(str::to_owned).to_vec()
}

fn default_username_claim() -> String {
    "preferred_username".to_owned()
}

fn default_email_claim() -> String {
    "email".to_owned()
}

fn default_groups_claim() -> String {
    "groups".to_owned()
}

/// One `[[auth.providers]]` entry: a sign-in provider.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderConfig {
    /// A fixed identifier, used in the callback address and stored with
    /// identities. Never reuse it for a different provider.
    pub id: String,
    /// Shown on the sign-in page.
    pub name: String,
    #[serde(rename = "type")]
    pub kind: ProviderKind,
    /// `oidc`: the issuer URL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issuer: Option<String>,
    /// `oauth2`: the three addresses, given explicitly.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authorize_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub userinfo_url: Option<String>,
    /// `oidc` and `oauth2`: the client id registered at the provider.
    /// `saml` and `pam`: not used.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    /// `oidc` and `oauth2`: the file that holds the client secret. Only
    /// the Hub may read it. `saml` and `pam`: not used.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_secret_file: Option<PathBuf>,
    #[serde(default = "default_provider_scopes")]
    pub scopes: Vec<String>,
    /// Where the person's unchanging identifier is found. `sub` for
    /// `oidc`; required for `oauth2`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject_claim: Option<String>,
    #[serde(default = "default_username_claim")]
    pub username_claim: String,
    #[serde(default = "default_email_claim")]
    pub email_claim: String,
    #[serde(default = "default_groups_claim")]
    pub groups_claim: String,
    #[serde(default)]
    pub create_accounts: CreateAccounts,
    /// The name of a server role, never `admin`. A name that is no server
    /// role makes the account a `viewer`.
    #[serde(default = "default_created_role")]
    pub default_role: String,
    /// Provider group value to Hub group name. Values not listed are
    /// ignored.
    #[serde(default)]
    pub group_map: BTreeMap<String, String>,
    /// `saml`: the identity provider's metadata, as a file the Hub reads
    /// at start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idp_metadata_file: Option<PathBuf>,
    /// `saml`: where the person's fixed identifier is found: `name_id`
    /// (the persistent name id), or the name of an attribute.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject: Option<String>,
    /// `saml`: the attribute a new account's name is made from. Without
    /// it, the subject.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub username_attribute: Option<String>,
    /// `saml`: the attribute that holds the e-mail address.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email_attribute: Option<String>,
    /// `saml`: the attribute that holds the display name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name_attribute: Option<String>,
    /// `saml`: the attribute that holds the groups.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub groups_attribute: Option<String>,
    /// `saml`: whether the e-mail attribute counts as verified, so that
    /// the Hub sends mail to it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub trust_email: bool,
    /// `oidc` and `saml`: whether the account pages may ask this provider
    /// for a fresh sign-in (to make a token). Off by default: the Hub
    /// cannot see whether a provider really signs a person in again when
    /// asked to, so the operator says so after testing it. Local accounts
    /// and `pam` accounts always can prove one with the password.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fresh_sign_in: bool,
    /// `pam`: the socket of `openseat-pam`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub socket: Option<PathBuf>,
    /// `pam`: failed sign-ins an hour, from browsers not known to the
    /// account, before attempts are slowed for the whole provider.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_budget: Option<u32>,
    /// `pam`: the host's machine id, which the Hub reads at start. Not a
    /// key of the file.
    #[serde(skip)]
    pub machine_id: Option<String>,
}

/// The `subject` of a `saml` provider that names the persistent name id.
pub const SAML_NAME_ID: &str = "name_id";

/// The keys of `[[auth.providers]]` that only a provider of type `saml`
/// takes, and those it does not take.
const SAML_ONLY_KEYS: &[&str] = &[
    "idp_metadata_file",
    "subject",
    "username_attribute",
    "email_attribute",
    "display_name_attribute",
    "groups_attribute",
    "trust_email",
];
const NOT_FOR_SAML_KEYS: &[&str] = &[
    "client_id",
    "client_secret_file",
    "issuer",
    "authorize_url",
    "token_url",
    "userinfo_url",
    "scopes",
    "subject_claim",
    "username_claim",
    "email_claim",
    "groups_claim",
];

/// Ends of SAML attribute names that name a person today and may name
/// another tomorrow (§1.1 of stage 3c). `check` warns about a subject so
/// named.
const CHANGEABLE_ATTRIBUTE_ENDS: &[&str] = &[
    "emailaddress",
    "email",
    "mail",
    "name",
    "upn",
    "givenname",
    "surname",
    "displayname",
];

/// Whether a SAML attribute named `name` is known to change or to pass to
/// another person.
pub fn is_changeable_attribute(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower == "uid"
        || CHANGEABLE_ATTRIBUTE_ENDS
            .iter()
            .any(|end| lower.ends_with(end))
}

impl ProviderConfig {
    /// The claim that holds the subject: the configured one, or `sub`.
    pub fn subject_claim(&self) -> &str {
        self.subject_claim.as_deref().unwrap_or("sub")
    }

    /// What identifies the provider besides its `id`, recorded at first
    /// use and compared ever after: the issuer of an `oidc` provider; of
    /// an `oauth2` one the token address and the user-info address, with
    /// a space between them. The user-info address is the one that says
    /// who signed in, so another one under the same id is another
    /// provider. A `saml` provider's is the entity id of its metadata
    /// file, which only the Hub reads: here it is empty.
    pub fn recorded_issuer(&self) -> String {
        match self.kind {
            ProviderKind::Oidc => self.issuer.clone().unwrap_or_default(),
            ProviderKind::Oauth2 => format!(
                "{} {}",
                self.token_url.as_deref().unwrap_or_default(),
                self.userinfo_url.as_deref().unwrap_or_default()
            ),
            ProviderKind::Saml => String::new(),
            // A database moved to another host must not map its uids to
            // that host's people (S3C-20).
            ProviderKind::Pam => format!("pam:{}", self.machine_id.as_deref().unwrap_or_default()),
        }
    }

    /// `pam`: the socket of `openseat-pam`.
    pub fn pam_socket(&self) -> &Path {
        self.socket
            .as_deref()
            .unwrap_or(Path::new(crate::pam_protocol::PAM_SOCKET))
    }

    /// `pam`: the failures an hour before the provider slows down.
    pub fn failure_budget(&self) -> u32 {
        self.failure_budget.unwrap_or(DEFAULT_FAILURE_BUDGET)
    }

    /// `saml`: whether the subject is the persistent name id.
    pub fn subject_is_name_id(&self) -> bool {
        self.subject.as_deref().is_none_or(|s| s == SAML_NAME_ID)
    }
}

/// The default `failure_budget` of a `pam` provider (S3C-21).
pub const DEFAULT_FAILURE_BUDGET: u32 = 200;

/// The `[auth]` table.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AuthSection {
    /// Who may sign in with a local password.
    pub local: LocalSignIn,
    /// The longest a sign-in session lasts, however it is used.
    pub session_max: Duration,
    /// The sign-in providers, in the order the sign-in page lists them.
    pub providers: Vec<ProviderConfig>,
    /// The longest a token may live from its creation, of either form
    /// (stage 3b). At least one day.
    pub token_max_lifetime: Duration,
    /// Whether a group may hold the server role `admin`. A group's members
    /// are set by its provider at each sign-in, so this hands the highest
    /// power to whoever controls that group. Every node must have the same
    /// value.
    #[serde(skip_serializing_if = "is_false")]
    pub groups_may_hold_admin: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}

impl Default for AuthSection {
    fn default() -> Self {
        Self {
            local: LocalSignIn::All,
            session_max: Duration::from_secs(7 * 24 * 3600),
            providers: Vec::new(),
            token_max_lifetime: Duration::from_secs(365 * 24 * 3600),
            groups_may_hold_admin: false,
        }
    }
}

/// The `[extensions]` table: foreign APIs the Hub can answer (stage 3b).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ExtensionsConfig {
    pub connect: ConnectExtensionConfig,
}

/// `[extensions.connect]`: Posit Connect's publishing clients.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ConnectExtensionConfig {
    /// Mounts the extension at `/__api__/` on the Hub host, and lets
    /// users create tokens of the `connect` form.
    pub enabled: bool,
}

/// Claims that name a person today and may name another tomorrow. None of
/// them may identify an account.
const CHANGEABLE_CLAIMS: &[&str] = &[
    "email",
    "mail",
    "login",
    "name",
    "nickname",
    "preferred_username",
    "upn",
    "user_name",
    "username",
];

/// The shortest and longest `auth.session_max`.
const SESSION_MAX_RANGE: (u64, u64) = (5 * 60, 30 * 24 * 3600);

/// Whether `url` is `https`, or `http` to this machine itself. Plain HTTP
/// is accepted for a loopback address only, for a provider that runs
/// beside the Hub on a development machine.
fn is_provider_url(url: &str) -> bool {
    if !is_http_url(url) || url.contains('#') {
        return false;
    }
    url.starts_with("https://") || is_loopback_http_url(url)
}

/// Whether `url` is an `http` URL whose host is this machine.
pub fn is_loopback_http_url(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("http://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = match authority.strip_prefix('[') {
        Some(v6) => v6.split(']').next().unwrap_or(""),
        None => authority
            .rsplit_once(':')
            .map_or(authority, |(host, _)| host),
    };
    host == "localhost" || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// The rules of `create_accounts` and `group_map`, which every type of
/// provider shares. `mapped` holds the Hub groups already mapped, and by
/// which provider.
fn check_accounts_and_groups<'a>(
    provider: &'a ProviderConfig,
    mapped: &mut BTreeMap<&'a str, &'a str>,
) -> Check {
    let id = provider.id.as_str();
    let key = |name: &str| format!("auth.providers[{id}].{name}");
    if let CreateAccounts::Groups(groups) = &provider.create_accounts {
        ensure(
            !groups.is_empty() && groups.iter().all(|g| !g.is_empty()),
            &key("create_accounts"),
            "the list of groups is empty or has an empty name; use \"never\" to create no accounts",
        )?;
    }
    for (theirs, ours) in &provider.group_map {
        ensure(
            !theirs.is_empty(),
            &key("group_map"),
            "a provider group has an empty name",
        )?;
        ensure(
            is_group_name(ours),
            &key("group_map"),
            &format!(
                "`{ours}` cannot be a Hub group name; use 1 to 64 letters, digits, `.`, `_`, `-` or `@`, starting with a letter or digit"
            ),
        )?;
        // A Hub group has one source.
        if let Some(other) = mapped.insert(ours.as_str(), id)
            && other != id
        {
            return Err(fail(
                &key("group_map"),
                format!(
                    "the Hub group `{ours}` is also mapped by provider `{other}`; a Hub group belongs to one provider"
                ),
            ));
        }
    }
    Ok(())
}

/// Whether `name` can be the name of a Hub group: the rule of the API.
fn is_group_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '@'))
}

fn is_claim_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && !name.chars().any(|c| c.is_whitespace() || c.is_control())
}

fn one_systemd_backend() -> Vec<BackendConfig> {
    vec![BackendConfig {
        name: DEFAULT_BACKEND_NAME.to_owned(),
        kind: BackendKind::Systemd,
        default: true,
        publishers: Vec::new(),
        require: None,
        max_instances: None,
        max_memory: None,
        podman: None,
        ..BackendConfig::unset()
    }]
}

/// The `[integrations]` table (stage 2b).
#[derive(Default, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct IntegrationsConfig {
    /// Host names of external services that may resolve to loopback,
    /// link-local or private addresses, such as a GitLab server on an
    /// internal network.
    pub allow_private_hosts: Vec<String>,
    /// The hosts a repository download may be redirected to, per template.
    pub download_hosts: DownloadHosts,
    /// Certificate authorities, in one PEM file, that the Hub trusts for
    /// its calls to external services besides the system's: for a service
    /// with a certificate of the organisation's own authority.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ca_file: Option<PathBuf>,
    /// For tests only: other addresses for GitHub, so that the `github`
    /// template can be tried against a stand-in. `check` warns when set.
    #[serde(skip_serializing_if = "IntegrationsTesting::is_empty")]
    pub testing: IntegrationsTesting,
}

/// The `[notifications]` table (webhooks, C11): the Hub's calls to the
/// address a space's owner sets, when a run or a deployment ends.
#[derive(Default, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NotificationsConfig {
    /// Whether notifications may be set and are sent. Off: nothing is
    /// written to the outbox and nothing is sent; settings are kept.
    pub enabled: bool,
    /// When not empty, the only hosts a notification may be set to,
    /// matched exactly. Empty: any public host.
    pub allow_hosts: Vec<String>,
    /// Hosts that a notification may reach although they are, or resolve
    /// to, a loopback, link-local or private address. A list of its own:
    /// `integrations.allow_private_hosts` is the operator's trust in a
    /// service the Hub calls with tokens, and does not count here.
    pub allow_private_hosts: Vec<String>,
}

impl NotificationsConfig {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// `[integrations.testing]`: never for production.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct IntegrationsTesting {
    /// Replaces `https://github.com`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub github_url: Option<String>,
    /// Replaces `https://api.github.com`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub github_api_url: Option<String>,
}

impl IntegrationsTesting {
    pub fn is_empty(&self) -> bool {
        self.github_url.is_none() && self.github_api_url.is_none()
    }
}

/// `[integrations.download_hosts]`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DownloadHosts {
    /// Where GitHub's archive answer may send the download.
    pub github: Vec<String>,
    /// Where a GitLab server's archive answer may send the download,
    /// besides the server's own host, which is always allowed.
    pub gitlab: Vec<String>,
}

impl Default for DownloadHosts {
    fn default() -> Self {
        Self {
            github: vec!["codeload.github.com".to_owned()],
            gitlab: Vec::new(),
        }
    }
}

/// How the Hub talks to the operator's SMTP server.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MailEncryption {
    /// TLS from the first byte.
    Tls,
    /// STARTTLS, required: a server that does not offer it gets nothing.
    #[default]
    Starttls,
    /// Plain text; accepted for a loopback address only.
    None,
}

impl MailEncryption {
    pub const fn as_str(self) -> &'static str {
        match self {
            MailEncryption::Tls => "tls",
            MailEncryption::Starttls => "starttls",
            MailEncryption::None => "none",
        }
    }

    /// The port used when `email.port` is not set.
    pub const fn default_port(self) -> u16 {
        match self {
            MailEncryption::Tls => 465,
            MailEncryption::Starttls => 587,
            MailEncryption::None => 25,
        }
    }
}

/// The `[email]` table (stage 3a). Mail is off without a host.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct EmailConfig {
    /// The SMTP server: a host name or an IP address.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    /// 465 with `tls`, 587 with `starttls`, 25 with `none` when unset.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    pub encryption: MailEncryption,
    /// Certificates, in one PEM file, trusted for the server instead of
    /// the system's.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ca_file: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    /// A file that holds the password on one line, readable by the Hub's
    /// user alone.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub password_file: Option<PathBuf>,
    /// The sender: `hub@example.com` or `Open Seat Hub <hub@example.com>`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    /// Domains to which mail may go at addresses a space lists.
    pub allowed_domains: Vec<String>,
    /// Whether users are mailed only at addresses their sign-in provider
    /// said it verified, or an administrator set. Off by default: some
    /// providers never send `email_verified`, and with this on their
    /// users get no mail.
    pub verified_addresses_only: bool,
}

impl EmailConfig {
    /// Whether mail is on: a host is set.
    pub fn is_on(&self) -> bool {
        self.host.is_some()
    }

    /// The port the Hub connects to.
    pub fn port(&self) -> u16 {
        self.port.unwrap_or(self.encryption.default_port())
    }
}

/// The `[sources]` table (stage 3a): following a space's Git source.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SourcesConfig {
    /// Whether spaces may follow their source. While false, nothing is
    /// polled and nothing is stopped.
    pub follow: bool,
    /// How often each followed source is polled. At least a minute.
    pub poll_interval: Duration,
    /// How long the person who set up following may go without signing
    /// in, in person, before following stops.
    pub follow_max_idle: Duration,
}

/// The `[storage]` table (galaxies, part A §9): where volumes are kept.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct StorageConfig {
    /// The directory of every volume (GX-67). Absent: `volumes` in
    /// `server.data_dir`; [`HubConfig::volumes_dir`] gives the one in use.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub volumes_dir: Option<PathBuf>,
    /// Whether a volume may be made whose quota is only measured and does
    /// not stop a program that writes (GX-29).
    pub measured_quotas: bool,
    /// The first and the last project id the helper may give to volumes. A
    /// hard quota needs one.
    #[serde(
        deserialize_with = "two_numbers_if_set",
        skip_serializing_if = "Option::is_none"
    )]
    pub project_ids: Option<IdRange>,
}

impl StorageConfig {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// The `[galaxies]` table (galaxies, part A §9).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GalaxiesConfig {
    /// Whether this Hub has galaxies at all (GX-78).
    pub enabled: bool,
    /// The most galaxies on this Hub (GX-68).
    pub max: u32,
    /// Names no galaxy may take, besides the Hub's own reserved names
    /// (GX-1).
    pub reserved_names: Vec<String>,
    /// How often a volume with a measured quota is counted (GX-29).
    pub volume_scan_interval: Duration,
    /// How long a deleted volume can be restored (GX-30).
    pub volume_hold: Duration,
    /// The bounds a new galaxy starts with (GX-49).
    pub default_bounds: DefaultBounds,
}

impl Default for GalaxiesConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max: 1000,
            reserved_names: Vec::new(),
            volume_scan_interval: Duration::from_mins(10),
            volume_hold: Duration::from_mins(24 * 60),
            default_bounds: DefaultBounds::default(),
        }
    }
}

impl GalaxiesConfig {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// The name of the item by which the nodes of a cluster compare
/// `galaxies.enabled`. A node records it only when galaxies are off there.
pub const GALAXIES_ENABLED: &str = "galaxies.enabled";

/// The `[galaxies.default_bounds]` table (GX-49).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DefaultBounds {
    pub max_spaces: u32,
    /// At most [`MAX_GALAXY_VOLUMES`].
    pub max_volumes: u32,
    /// The sum of the quotas of a galaxy's volumes. 0: an administrator of
    /// the Hub decides for each galaxy that it may have storage.
    pub volume_quota: ByteSize,
}

impl Default for DefaultBounds {
    fn default() -> Self {
        Self {
            max_spaces: 100,
            max_volumes: 10,
            volume_quota: ByteSize::from_bytes(0),
        }
    }
}

pub use crate::galaxies::MAX_GALAXY_VOLUMES;

/// The shortest `galaxies.volume_scan_interval`.
pub const MIN_VOLUME_SCAN_INTERVAL: Duration = Duration::from_mins(1);

/// The shortest `sources.poll_interval`.
pub const MIN_POLL_INTERVAL: Duration = Duration::from_mins(1);

impl Default for SourcesConfig {
    fn default() -> Self {
        Self {
            follow: true,
            poll_interval: Duration::from_mins(5),
            follow_max_idle: Duration::from_mins(90 * DAY),
        }
    }
}

/// Whether `host` names this machine: `localhost` or a loopback address.
pub fn is_loopback_host(host: &str) -> bool {
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    host == "localhost" || bare.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// The whole file.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HubConfig {
    pub server: ServerConfig,
    pub content: ContentConfig,
    pub isolation: IsolationConfig,
    pub limits: LimitsConfig,
    pub defaults: DefaultsConfig,
    pub builds: BuildsConfig,
    /// Off without the table. Not written out at its defaults.
    #[serde(skip_serializing_if = "RustConfig::is_default")]
    pub rust: RustConfig,
    /// Not written out at its defaults.
    #[serde(skip_serializing_if = "CacheConfig::is_default")]
    pub cache: CacheConfig,
    /// Not written out at its defaults.
    #[serde(skip_serializing_if = "ElixirConfig::is_default")]
    pub elixir: ElixirConfig,
    pub repositories: RepositoriesConfig,
    pub interpreters: InterpretersConfig,
    pub tools: ToolsConfig,
    pub access: AccessConfig,
    pub dispatch: DispatchConfig,
    pub content_types: ContentTypesConfig,
    pub retention: RetentionConfig,
    pub telemetry: TelemetryConfig,
    pub auth: AuthSection,
    pub integrations: IntegrationsConfig,
    /// Off without the table (webhooks, C11). Not written out at its
    /// defaults.
    #[serde(skip_serializing_if = "NotificationsConfig::is_default")]
    pub notifications: NotificationsConfig,
    pub email: EmailConfig,
    pub sources: SourcesConfig,
    /// Where volumes are kept. Not written out at its defaults.
    #[serde(skip_serializing_if = "StorageConfig::is_default")]
    pub storage: StorageConfig,
    /// Not written out at its defaults.
    #[serde(skip_serializing_if = "GalaxiesConfig::is_default")]
    pub galaxies: GalaxiesConfig,
    pub extensions: ExtensionsConfig,
    /// Off without the table. Not written out at its default.
    #[serde(skip_serializing_if = "DashboardConfig::is_default")]
    pub dashboard: DashboardConfig,
    /// Without the table: one backend named `default` of kind `systemd`.
    pub backends: Vec<BackendConfig>,
    /// The images of the backends that run content in images (stage 4.3).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<ImageConfig>,
    pub safeguards: SafeguardsConfig,
    /// Without the table: SQLite in `server.data_dir`. Not written out
    /// for SQLite, which takes no key but `kind`.
    #[serde(skip_serializing_if = "DatabaseConfig::is_sqlite")]
    pub database: DatabaseConfig,
    /// Without the table: the host's own name on PostgreSQL, `local` on
    /// SQLite (stage 5, milestone 5.2).
    #[serde(skip_serializing_if = "node_is_unnamed")]
    pub node: NodeConfig,
    /// Only with PostgreSQL. Not written out at its defaults.
    #[serde(skip_serializing_if = "ClusterConfig::is_default")]
    pub cluster: ClusterConfig,
    /// The Hub as a pod of a Kubernetes cluster (stage 6). Not written out
    /// at its defaults.
    #[serde(skip_serializing_if = "KubernetesConfig::is_default")]
    pub kubernetes: KubernetesConfig,
}

fn node_is_unnamed(node: &NodeConfig) -> bool {
    node.name.is_none() && node.runtime_dir.is_none()
}

impl Default for HubConfig {
    /// Every key at its default. Not valid by itself: the required keys
    /// are still to be set.
    fn default() -> Self {
        Self {
            server: ServerConfig::default(),
            content: ContentConfig::default(),
            isolation: IsolationConfig::default(),
            limits: LimitsConfig::default(),
            defaults: DefaultsConfig::default(),
            builds: BuildsConfig::default(),
            rust: RustConfig::default(),
            cache: CacheConfig::default(),
            elixir: ElixirConfig::default(),
            repositories: RepositoriesConfig::default(),
            interpreters: InterpretersConfig::default(),
            tools: ToolsConfig::default(),
            access: AccessConfig::default(),
            dispatch: DispatchConfig::default(),
            content_types: ContentTypesConfig::default(),
            retention: RetentionConfig::default(),
            telemetry: TelemetryConfig::default(),
            auth: AuthSection::default(),
            integrations: IntegrationsConfig::default(),
            notifications: NotificationsConfig::default(),
            email: EmailConfig::default(),
            sources: SourcesConfig::default(),
            storage: StorageConfig::default(),
            galaxies: GalaxiesConfig::default(),
            extensions: ExtensionsConfig::default(),
            dashboard: DashboardConfig::default(),
            backends: one_systemd_backend(),
            images: Vec::new(),
            safeguards: SafeguardsConfig::default(),
            database: DatabaseConfig::default(),
            node: NodeConfig::default(),
            cluster: ClusterConfig::default(),
            kubernetes: KubernetesConfig::default(),
        }
    }
}

/// Whether `name` is a host name: lower-case labels of letters, digits and
/// hyphens, separated by dots.
fn is_host_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 253
        && name.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        })
}

/// Whether `url` is an `http` or `https` URL with a host and no spaces.
fn is_http_url(url: &str) -> bool {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"));
    rest.is_some_and(|rest| {
        let host = rest.split(['/', ':', '?', '#']).next().unwrap_or("");
        !host.is_empty()
            && !url
                .bytes()
                .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
    })
}

/// The host and the port of what follows `https://` in a URL, as
/// [`cargo_registry_host`] and [`https_url_host`] read them; the port is 443
/// when none is written. The host's name is not looked at.
fn host_and_port(rest: &str) -> Option<(&str, u32)> {
    let authority = rest.split(['/', '?', '#']).next()?;
    if authority.contains('@') {
        return None;
    }
    let Some((host, port)) = authority.split_once(':') else {
        return Some((authority, 443));
    };
    if port.is_empty() || port.len() > 5 || !port.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some((host, port.parse().ok()?))
}

/// The port of the address of a package repository: an `https://` URL, also
/// with `sparse+` or `registry+` before it. `None` when it cannot be read.
pub fn repository_port(url: &str) -> Option<u32> {
    let url = url
        .strip_prefix("sparse+")
        .or_else(|| url.strip_prefix("registry+"))
        .unwrap_or(url);
    host_and_port(url.strip_prefix("https://")?).map(|(_, port)| port)
}

/// The host of a Cargo registry URL: `sparse+https://host[:port]/...` or
/// `registry+https://host[:port]/...`. The authority is read strictly: it
/// ends at the first `/`, `?` or `#`, holds no `@` (so no credentials end up
/// in `hub.toml`), and its port is digits only. A `sparse+` URL ends in `/`.
/// `None` for anything else.
pub fn cargo_registry_host(url: &str) -> Option<&str> {
    if url
        .bytes()
        .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
    {
        return None;
    }
    let (rest, sparse) = match url.strip_prefix("sparse+https://") {
        Some(rest) => (rest, true),
        None => (url.strip_prefix("registry+https://")?, false),
    };
    if sparse && !rest.ends_with('/') {
        return None;
    }
    let (host, _) = host_and_port(rest)?;
    is_host_name(host).then_some(host)
}

/// The host of a `https://` URL, read as strictly as
/// [`cargo_registry_host`] reads a registry's: the authority ends at the
/// first `/`, `?` or `#`, holds no `@`, and its port is digits only. The
/// host is made lower case. `None` for anything else.
pub fn https_url_host(url: &str) -> Option<String> {
    if url
        .bytes()
        .any(|b| b.is_ascii_whitespace() || b.is_ascii_control() || b == b'"')
    {
        return None;
    }
    let rest = url.strip_prefix("https://")?;
    let (host, _) = host_and_port(rest)?;
    let host = host.to_ascii_lowercase();
    is_host_name(&host).then_some(host)
}

/// A Rust toolchain's name in `[[interpreters.rust]]`: `1.97`, `1.97.0`,
/// `beta` or `nightly-YYYY-MM-DD`.
pub fn is_rust_version(version: &str) -> bool {
    if version == "beta" {
        return true;
    }
    if let Some(date) = version.strip_prefix("nightly-") {
        let parts: Vec<&str> = date.split('-').collect();
        return parts.len() == 3
            && [4, 2, 2]
                .iter()
                .zip(&parts)
                .all(|(n, p)| p.len() == *n && p.bytes().all(|b| b.is_ascii_digit()));
    }
    let parts: Vec<&str> = version.split('.').collect();
    (2..=3).contains(&parts.len())
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.len() <= 4 && p.bytes().all(|b| b.is_ascii_digit()))
}

/// The Rust toolchains listed under `key`, of the host or of an image: each
/// version once, and each path that of a toolchain's own `cargo`.
fn check_rust_toolchains(key: &str, list: &[Interpreter]) -> Check {
    let mut versions: Vec<&str> = Vec::new();
    for entry in list {
        let version = entry.version.as_str();
        ensure(
            is_rust_version(version),
            key,
            &format!(
                "the version `{version}` must be a release such as \"1.97\" or \"1.97.0\", \"beta\", or \"nightly-YYYY-MM-DD\""
            ),
        )?;
        ensure(
            !versions.contains(&version),
            key,
            &format!("the version `{version}` is listed twice"),
        )?;
        versions.push(version);
        absolute(key, &entry.path)?;
        ensure(
            entry.path.file_name().is_some_and(|n| n == "cargo")
                && entry.path.components().all(|c| {
                    matches!(
                        c,
                        std::path::Component::RootDir | std::path::Component::Normal(_)
                    )
                }),
            key,
            &format!(
                "the path `{}` of version `{version}` must be a plain absolute path to a toolchain's own `cargo`",
                entry.path.display()
            ),
        )?;
    }
    Ok(())
}

/// An Elixir version in `[[interpreters.elixir]]`: `1.18` or `1.18.4`.
pub fn is_elixir_version(version: &str) -> bool {
    is_numbers(version, 2..=3)
}

/// Whether `version` is so many numbers separated by dots.
fn is_numbers(version: &str, count: std::ops::RangeInclusive<usize>) -> bool {
    count.contains(&version.split('.').count())
        && version
            .split('.')
            .all(|p| !p.is_empty() && p.len() <= 6 && p.bytes().all(|b| b.is_ascii_digit()))
}

/// A version that [`is_numbers`] accepts, as numbers: `1.18`, `1.18.0` and
/// `1.018` are the same.
fn as_numbers(version: &str) -> [u32; 3] {
    let mut parts = version.split('.').map(|p| p.parse().unwrap_or(u32::MAX));
    std::array::from_fn(|_| parts.next().unwrap_or(0))
}

/// Whether a build unit can be shown `path` as it is written: absolute,
/// below `/`, without `.`, `..`, a trailing `/`, a `:` (which separates
/// paths) or a control character.
pub(crate) fn is_plain_path(path: &Path) -> bool {
    path.to_str().is_some_and(|text| {
        text.strip_prefix('/').is_some_and(|rest| {
            rest.split('/')
                .all(|part| !part.is_empty() && part != "." && part != "..")
        }) && !text.chars().any(|c| c.is_control() || c == ':')
    })
}

type Check = Result<(), ConfigError>;

fn fail(key: &str, problem: impl fmt::Display) -> ConfigError {
    ConfigError::new(format!("{key}: {problem}"))
}

fn ensure(ok: bool, key: &str, problem: &str) -> Check {
    if ok { Ok(()) } else { Err(fail(key, problem)) }
}

/// A rule of another module, as a check of `key`.
fn rule(key: &str, result: Result<(), String>) -> Check {
    result.map_err(|problem| fail(key, problem))
}

fn absolute(key: &str, path: &Path) -> Check {
    ensure(
        path.is_absolute(),
        key,
        &format!("`{}` must be an absolute path", path.display()),
    )
}

fn pair(table: &str, cert: Option<&PathBuf>, key: Option<&PathBuf>) -> Check {
    match (cert, key) {
        (Some(cert), Some(key)) => {
            absolute(&format!("{table}.tls_cert"), cert)?;
            absolute(&format!("{table}.tls_key"), key)
        }
        (None, None) => Ok(()),
        (Some(_), None) => Err(fail(
            &format!("{table}.tls_key"),
            format!("is missing; give {table}.tls_cert and {table}.tls_key together, or neither"),
        )),
        (None, Some(_)) => Err(fail(
            &format!("{table}.tls_cert"),
            format!("is missing; give {table}.tls_cert and {table}.tls_key together, or neither"),
        )),
    }
}

fn positive_cpu(key: &str, cpu: f64) -> Check {
    ensure(
        cpu.is_finite() && cpu > 0.0,
        key,
        "must be a number greater than 0",
    )
}

/// Refuses, in the file as written, a key of `[[auth.providers]]` that the
/// provider's type does not take. Keys with a default cannot be told apart
/// from absent ones once the file is read.
fn refuse_keys_of_other_kinds(table: &toml::Table) -> Check {
    let providers = table
        .get("auth")
        .and_then(|auth| auth.get("providers"))
        .and_then(toml::Value::as_array);
    for provider in providers.into_iter().flatten() {
        let Some(provider) = provider.as_table() else {
            continue;
        };
        let id = provider
            .get("id")
            .and_then(toml::Value::as_str)
            .unwrap_or("");
        let kind = provider
            .get("type")
            .and_then(toml::Value::as_str)
            .unwrap_or("");
        let refused = if kind == ProviderKind::Saml.as_str() {
            NOT_FOR_SAML_KEYS
        } else {
            SAML_ONLY_KEYS
        };
        if let Some(key) = refused.iter().find(|key| provider.contains_key(**key)) {
            return Err(fail(
                &format!("auth.providers[{id}].{key}"),
                format!("is not used by a provider of type \"{kind}\"; remove it"),
            ));
        }
    }
    Ok(())
}

/// Refuses, in the file as written, a `systemd` entry of `[[backends]]`
/// with `require` beside a written `[isolation] require`: which one holds
/// would be a guess. A default cannot be told apart from an absent key
/// once the file is read.
fn refuse_two_requirements(table: &toml::Table) -> Check {
    let written = table
        .get("isolation")
        .and_then(toml::Value::as_table)
        .is_some_and(|isolation| isolation.contains_key("require"));
    if !written {
        return Ok(());
    }
    let backends = table.get("backends").and_then(toml::Value::as_array);
    for backend in backends.into_iter().flatten() {
        let Some(backend) = backend.as_table() else {
            continue;
        };
        let systemd = backend.get("kind").and_then(toml::Value::as_str)
            == Some(BackendKind::Systemd.as_str());
        if systemd && backend.contains_key("require") {
            let name = backend
                .get("name")
                .and_then(toml::Value::as_str)
                .unwrap_or("");
            return Err(fail(
                &format!("backends[{name}].require"),
                "is written beside isolation.require, and both would apply to this `systemd` backend; keep one of the two",
            ));
        }
    }
    Ok(())
}

/// Whether `version` is numbers separated by dots, such as `3.12`.
fn is_version_number(version: &str) -> bool {
    version.as_bytes().first().is_some_and(u8::is_ascii_digit)
        && version.bytes().all(|b| b.is_ascii_digit() || b == b'.')
        && !version.ends_with('.')
        && !version.contains("..")
}

/// Whether `text` is one segment of a path, such as `noble`.
fn is_path_segment(text: &str) -> bool {
    !text.is_empty()
        && text != "."
        && text != ".."
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_'))
}

/// Whether `name` is a plain system user name: lower-case letters, digits,
/// `-` and `_`, starting with a letter, at most 32 characters.
/// A DNS label as the cluster takes it: lower-case letters, digits and
/// `-`, at most 63 characters, not starting or ending with `-`.
/// A CPU quantity (`1`, `2`, `0.5`, `1500m`) in millicores; `None` when
/// it is not one the cluster reads as a CPU count.
fn cpu_quantity_millis(text: &str) -> Option<u64> {
    if let Some(milli) = text.strip_suffix('m') {
        return (!milli.is_empty() && milli.bytes().all(|b| b.is_ascii_digit()))
            .then(|| milli.parse().ok())
            .flatten();
    }
    let (whole, frac) = text.split_once('.').unwrap_or((text, ""));
    if whole.is_empty() && frac.is_empty()
        || !whole.bytes().all(|b| b.is_ascii_digit())
        || !frac.bytes().all(|b| b.is_ascii_digit())
        || frac.len() > 3
    {
        return None;
    }
    let whole: u64 = if whole.is_empty() {
        0
    } else {
        whole.parse().ok()?
    };
    let frac_milli: u64 = format!("{frac:0<3}").parse().ok()?;
    whole.checked_mul(1000)?.checked_add(frac_milli)
}

pub(crate) fn is_dns_label(name: &str) -> bool {
    let bytes = name.as_bytes();
    let edge = |b: Option<&u8>| b.is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit());
    edge(bytes.first())
        && edge(bytes.last())
        && name.len() <= 63
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
}

/// A DNS subdomain, for a claim or a secret: labels apart by `.`, each a
/// label, at most 253 characters in all.
fn is_dns_name(name: &str) -> bool {
    name.len() <= 253 && name.split('.').all(is_dns_label)
}

/// Whether `name` can name a backend, or an image of one: a label of a
/// host name in lower case. Lower-case letters, digits and single `-`, at
/// most 63 bytes, starting with a letter and ending with a letter or a
/// digit, so that it is never read as an option and never differs from
/// another name by case alone.
pub fn is_backend_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    matches!(bytes.first(), Some(b'a'..=b'z'))
        && matches!(bytes.last(), Some(b'a'..=b'z' | b'0'..=b'9'))
        && name.len() <= 63
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
        && !name.contains("--")
}

impl HubConfig {
    /// Reads and checks a configuration file. The error names the key and
    /// says what to change.
    pub fn parse(text: &str) -> Result<HubConfig, ConfigError> {
        let table: toml::Table = toml::from_str(text).map_err(|e| {
            ConfigError::new(format!("the file is not valid TOML: {}", e.message()))
        })?;
        // Required keys are looked for by hand, so that the message names
        // the key the way the documentation writes it.
        for (section, key, hint) in [
            (
                "server",
                "hub_host",
                "set it to the Hub's own host name, for example \"hub.example.com\"",
            ),
            (
                "content",
                "mode",
                "set it to \"subdomain\", to \"host\" where no wildcard DNS exists, or to \"same-origin\" on a development machine",
            ),
        ] {
            let present = table
                .get(section)
                .and_then(|s| s.as_table())
                .is_some_and(|s| s.contains_key(key));
            if !present {
                return Err(fail(
                    &format!("{section}.{key}"),
                    format!("is required; {hint}"),
                ));
            }
        }
        refuse_keys_of_other_kinds(&table)?;
        refuse_two_requirements(&table)?;
        refuse_database_keys(&table)?;
        refuse_cluster_keys(&table)?;
        let config: HubConfig = toml::from_str(text).map_err(|e| {
            let at = e
                .span()
                .map(|span| text[..span.start.min(text.len())].lines().count().max(1))
                .map(|line| format!("line {line}: "))
                .unwrap_or_default();
            ConfigError::new(format!("{at}{}", e.message()))
        })?;
        config.validate()?;
        Ok(config)
    }

    /// Checks the rules a configuration must satisfy. `parse` has already
    /// done so; this is for a configuration built in code.
    pub fn validate(&self) -> Result<(), ConfigError> {
        self.validate_server()?;
        self.validate_content()?;
        self.dashboard
            .check(self)
            .map_err(|(key, why)| fail(key, why))?;
        self.validate_isolation()?;
        self.validate_limits()?;
        self.validate_builds_and_tools()?;
        self.validate_interpreters()?;
        self.validate_rest()?;
        self.validate_auth()?;
        self.validate_integrations()?;
        self.validate_notifications()?;
        self.validate_email()?;
        self.validate_sources()?;
        self.validate_storage()?;
        self.validate_galaxies()?;
        self.validate_backends()?;
        self.validate_images()?;
        self.validate_podman()?;
        self.validate_kubernetes()?;
        self.validate_safeguards()?;
        self.validate_database()?;
        self.validate_cluster()
    }

    fn validate_cluster(&self) -> Check {
        if let Some(name) = &self.node.name {
            ensure(
                is_node_name(name),
                "node.name",
                "must be 1 to 40 lower-case letters, digits and `-`",
            )?;
        }
        if let Some(dir) = &self.node.runtime_dir {
            absolute("node.runtime_dir", dir)?;
        }
        let c = &self.cluster;
        if self.database.is_sqlite() {
            // A configuration built in code: the keys `parse` refuses.
            let default = ClusterConfig::default();
            let differs = [
                ("node_timeout", c.node_timeout != default.node_timeout),
                ("run_grace", c.run_grace != default.run_grace),
                ("poll_interval", c.poll_interval != default.poll_interval),
                ("balancer_cookie", c.balancer_cookie.is_some()),
                (
                    "balancer_cookie_value",
                    c.balancer_cookie_value != default.balancer_cookie_value,
                ),
            ];
            if let Some((key, _)) = differs.iter().find(|(_, differs)| *differs) {
                return Err(fail(
                    &format!("cluster.{key}"),
                    "is used only with database.kind = \"postgres\": an installation on SQLite has one node; remove the key",
                ));
            }
            return Ok(());
        }
        // A member's writes stop 20 s after its last heartbeat, and one
        // heartbeat may take 5 s: a shorter timeout could declare a node
        // gone while it still writes.
        ensure(
            (25_000..=3_600_000).contains(&c.node_timeout.as_millis()),
            "cluster.node_timeout",
            "must be from 25s to 1h",
        )?;
        ensure(
            (120_000..=86_400_000).contains(&c.run_grace.as_millis()),
            "cluster.run_grace",
            "must be from 2m to 24h",
        )?;
        ensure(
            (500..=60_000).contains(&c.poll_interval.as_millis()),
            "cluster.poll_interval",
            "must be from 500ms to 1m",
        )?;
        if let Some(name) = &c.balancer_cookie {
            ensure(
                is_cookie_name(name),
                "cluster.balancer_cookie",
                "must be 1 to 64 letters, digits, `-` and `_`, and begin with a letter",
            )?;
        }
        ensure(
            c.balancer_cookie_value == BalancerCookieValue::Node || c.balancer_cookie.is_some(),
            "cluster.balancer_cookie_value",
            "needs cluster.balancer_cookie: the name of the cookie whose value the Hub computes",
        )?;
        Ok(())
    }

    fn validate_sources(&self) -> Check {
        ensure(
            self.sources.poll_interval >= MIN_POLL_INTERVAL,
            "sources.poll_interval",
            "must be at least 1m: each poll is a request to the service with a person's account",
        )?;
        ensure(
            self.sources.follow_max_idle.as_millis() > 0,
            "sources.follow_max_idle",
            "must be longer than 0s",
        )
    }

    /// The directory of every volume: `storage.volumes_dir`, or `volumes`
    /// in the data directory.
    pub fn volumes_dir(&self) -> PathBuf {
        self.storage
            .volumes_dir
            .clone()
            .unwrap_or_else(|| self.server.data_dir.join(crate::paths::VOLUMES_DIR_NAME))
    }

    fn validate_storage(&self) -> Check {
        if let Some(dir) = &self.storage.volumes_dir {
            let key = "storage.volumes_dir";
            absolute(key, dir)?;
            ensure(
                !dir.components()
                    .any(|part| part == std::path::Component::ParentDir),
                key,
                &format!("`{}` must not contain `..`", dir.display()),
            )?;
            // A step with root's rights writes in this directory (GX-25), so
            // it is never one that holds the Hub's own files. The other keys
            // may contain `..`, so all are compared after it is resolved.
            for (other, held) in [
                ("server.data_dir", Some(&self.server.data_dir)),
                ("server.keys_dir", Some(&self.server.keys_dir)),
                ("server.state_dir", self.server.state_dir.as_ref()),
            ] {
                ensure(
                    !held.is_some_and(|held| lexical(held).starts_with(dir)),
                    key,
                    &format!(
                        "`{}` is {other} or holds it; choose a directory for volumes alone",
                        dir.display()
                    ),
                )?;
            }
            ensure(
                !dir.starts_with(lexical(&self.server.keys_dir)),
                key,
                &format!(
                    "`{}` lies in server.keys_dir; choose a directory for volumes alone",
                    dir.display()
                ),
            )?;
            let data = lexical(&self.server.data_dir);
            let own = data.join(crate::paths::VOLUMES_DIR_NAME);
            // `state_dir` may be `data_dir` itself or hold it: then the
            // rule of the data directory below is the one that counts.
            let state = self.server.state_dir.as_deref().map(lexical);
            ensure(
                !state.is_some_and(|state| dir.starts_with(&state) && !data.starts_with(&state)),
                key,
                &format!(
                    "`{}` lies in server.state_dir; choose a directory for volumes alone",
                    dir.display()
                ),
            )?;
            ensure(
                !dir.starts_with(&data) || dir.starts_with(&own),
                key,
                &format!(
                    "`{}` lies in server.data_dir among the Hub's own files; inside it only \
                     `{}` or a directory below that can hold volumes",
                    dir.display(),
                    own.display()
                ),
            )?;
        }
        if let Some([first, last]) = self.storage.project_ids {
            let key = "storage.project_ids";
            ensure(
                first <= last,
                key,
                "the first id must not be higher than the last: give the lower one first, for \
                 example [500000, 500999]",
            )?;
            ensure(
                first != 0,
                key,
                "must not include 0, the project of every file that has none",
            )?;
            ensure(
                last != u32::MAX,
                key,
                "must not include the reserved id 4294967295",
            )?;
        }
        Ok(())
    }

    fn validate_galaxies(&self) -> Check {
        let galaxies = &self.galaxies;
        for name in &galaxies.reserved_names {
            // The form only: a name the Hub reserves itself may stand here too.
            ensure(
                crate::galaxies::check_galaxy_name(name).is_ok(),
                "galaxies.reserved_names",
                &format!(
                    "`{name}` is not a name a galaxy could take: {}",
                    crate::galaxies::GALAXY_NAME_RULE
                ),
            )?;
        }
        ensure(
            galaxies.volume_scan_interval >= MIN_VOLUME_SCAN_INTERVAL,
            "galaxies.volume_scan_interval",
            &format!("must be at least {MIN_VOLUME_SCAN_INTERVAL}"),
        )?;
        ensure(
            galaxies.default_bounds.max_volumes <= MAX_GALAXY_VOLUMES,
            "galaxies.default_bounds.max_volumes",
            &format!("must not be higher than {MAX_GALAXY_VOLUMES}"),
        )
    }

    fn validate_email(&self) -> Check {
        let e = &self.email;
        ensure(
            self.limits.mail_per_space_per_hour >= 1,
            "limits.mail_per_space_per_hour",
            "must be at least 1",
        )?;
        ensure(
            self.limits.mail_per_hour >= 1,
            "limits.mail_per_hour",
            "must be at least 1",
        )?;
        for domain in &e.allowed_domains {
            ensure(
                crate::mail::is_allowed_domain(domain),
                "email.allowed_domains",
                &format!("`{domain}` must be a domain name in lower case, such as \"example.com\""),
            )?;
        }
        if let Some(path) = &e.ca_file {
            absolute("email.ca_file", path)?;
        }
        if let Some(path) = &e.password_file {
            absolute("email.password_file", path)?;
        }
        if let Some(name) = &e.username {
            ensure(
                !name.is_empty() && !name.chars().any(char::is_control),
                "email.username",
                "must be a name on one line",
            )?;
        }
        ensure(
            e.username.is_some() == e.password_file.is_some(),
            "email.username",
            "give email.username and email.password_file together, or neither",
        )?;
        if let Some(from) = &e.from {
            crate::mail::parse_sender(from)
                .map_err(|problem| fail("email.from", problem.message))?;
        }
        if let Some(port) = e.port {
            ensure(port != 0, "email.port", "must be from 1 to 65535")?;
        }
        let Some(host) = &e.host else {
            return Ok(());
        };
        let bare = host.trim_start_matches('[').trim_end_matches(']');
        ensure(
            is_host_name(host) || bare.parse::<IpAddr>().is_ok(),
            "email.host",
            "must be a host name in lower case or an IP address, without a scheme or port",
        )?;
        ensure(
            e.from.is_some(),
            "email.from",
            "is required when email.host is set; for example \"Open Seat Hub <hub@example.com>\"",
        )?;
        ensure(
            e.encryption != MailEncryption::None || is_loopback_host(host),
            "email.encryption",
            "\"none\" is accepted only for a server on this machine (localhost or a loopback \
             address); use \"starttls\" or \"tls\"",
        )
    }

    fn validate_notifications(&self) -> Check {
        let n = &self.notifications;
        for (key, hosts) in [
            ("notifications.allow_hosts", &n.allow_hosts),
            ("notifications.allow_private_hosts", &n.allow_private_hosts),
        ] {
            for host in hosts {
                ensure(
                    is_host_name(host),
                    key,
                    &format!(
                        "`{host}` must be a host name in lower case, without a scheme, port or \
                         path"
                    ),
                )?;
            }
        }
        Ok(())
    }

    fn validate_integrations(&self) -> Check {
        if let Some(proxy) = &self.server.outbound_proxy {
            ensure(
                is_http_url(proxy),
                "server.outbound_proxy",
                "must be a URL that begins with http:// or https://",
            )?;
        }
        let i = &self.integrations;
        for (key, url) in [
            ("integrations.testing.github_url", &i.testing.github_url),
            (
                "integrations.testing.github_api_url",
                &i.testing.github_api_url,
            ),
        ] {
            if let Some(url) = url {
                ensure(
                    url.starts_with("https://") && is_http_url(url),
                    key,
                    "must be a URL that begins with https://",
                )?;
            }
        }
        for (key, hosts) in [
            ("integrations.allow_private_hosts", &i.allow_private_hosts),
            (
                "integrations.download_hosts.github",
                &i.download_hosts.github,
            ),
            (
                "integrations.download_hosts.gitlab",
                &i.download_hosts.gitlab,
            ),
        ] {
            for host in hosts {
                ensure(
                    is_host_name(host),
                    key,
                    &format!(
                        "`{host}` must be a host name in lower case, without a scheme, port or \
                         path"
                    ),
                )?;
            }
        }
        ensure(
            self.limits.source_download.as_bytes() > 0,
            "limits.source_download",
            "must be more than 0",
        )?;
        let seconds = self.limits.source_download_time.as_millis() / 1000;
        let (low, high) = SOURCE_DOWNLOAD_TIME_RANGE;
        ensure(
            (low..=high).contains(&seconds),
            "limits.source_download_time",
            "must be from 10 seconds to 30 minutes",
        )
    }

    fn validate_server(&self) -> Check {
        let s = &self.server;
        ensure(
            !s.hub_host.is_empty(),
            "server.hub_host",
            "is required; set it to the Hub's own host name, for example \"hub.example.com\"",
        )?;
        ensure(
            is_host_name(&s.hub_host),
            "server.hub_host",
            "must be a host name in lower case, without a scheme, port or path",
        )?;
        pair("server", s.tls_cert.as_ref(), s.tls_key.as_ref())?;
        for (n, proxy) in s.trusted_proxies.iter().enumerate() {
            ensure(
                proxy.width_allowed(),
                "server.trusted_proxies",
                &format!(
                    "entry {} (`{proxy}`) is too wide: a range may be no wider than /{TRUSTED_V4_WIDEST} for IPv4 or /{TRUSTED_V6_WIDEST} for IPv6",
                    n + 1
                ),
            )?;
        }
        absolute("server.data_dir", &s.data_dir)?;
        if let Some(dir) = &s.state_dir {
            absolute("server.state_dir", dir)?;
        }
        absolute("server.keys_dir", &s.keys_dir)
    }

    fn validate_content(&self) -> Check {
        let c = &self.content;
        pair("content", c.tls_cert.as_ref(), c.tls_key.as_ref())?;
        match c.mode {
            ContentMode::Subdomain => {
                let Some(domain) = &c.domain else {
                    return Err(fail(
                        "content.domain",
                        "is required in \"subdomain\" mode; spaces are served at <space>.<domain>",
                    ));
                };
                ensure(
                    is_host_name(domain),
                    "content.domain",
                    "must be a domain name in lower case, without a scheme, port, path or wildcard",
                )?;
                // A space's page must never share an origin with the Hub.
                ensure(
                    *domain != self.server.hub_host,
                    "content.domain",
                    "must differ from server.hub_host; use a domain of its own for spaces",
                )?;
                ensure(
                    !domain.ends_with(&format!(".{}", self.server.hub_host)),
                    "content.domain",
                    "must not be a name under server.hub_host",
                )?;
                // Nor may the Hub sit under the content domain: every
                // space would be a sibling of the Hub that can set a
                // cookie for the content domain, and a browser sends such
                // a cookie to the Hub too.
                ensure(
                    !self.server.hub_host.ends_with(&format!(".{domain}")),
                    "content.domain",
                    "must not be a parent of server.hub_host: any space could then set a cookie for the content domain that browsers also send to the Hub. Give spaces a domain of their own, for example hub_host = \"hub.example.com\" with domain = \"example-apps.com\"",
                )
            }
            ContentMode::SameOrigin => ensure(
                c.allow_insecure_same_origin,
                "content.allow_insecure_same_origin",
                "must be true to use content.mode = \"same-origin\", which is for a development machine only; in production use \"subdomain\"",
            ),
            ContentMode::Host => {
                let Some(host) = &c.host else {
                    return Err(fail(
                        "content.host",
                        "is required in \"host\" mode; spaces are served at <host>/s/<space>/",
                    ));
                };
                ensure(
                    is_host_name(host),
                    "content.host",
                    "must be a host name in lower case, without a scheme, port or path",
                )?;
                // The Hub's pages and API must stay an origin of their own.
                ensure(
                    *host != self.server.hub_host,
                    "content.host",
                    "must differ from server.hub_host; give spaces a host of their own",
                )?;
                // A page on a parent host can set a cookie that browsers
                // also send to the hosts below it.
                ensure(
                    !self.server.hub_host.ends_with(&format!(".{host}")),
                    "content.host",
                    "must not be a parent of server.hub_host: any space could then set a cookie that browsers also send to the Hub",
                )?;
                ensure(
                    !host.ends_with(&format!(".{}", self.server.hub_host)),
                    "content.host",
                    "must not be a name under server.hub_host",
                )
            }
        }?;
        ensure(
            c.host.is_none() || c.mode == ContentMode::Host,
            "content.host",
            "is used only with content.mode = \"host\"; remove it or change the mode",
        )?;
        self.validate_custom_domains()
    }

    fn validate_custom_domains(&self) -> Check {
        let c = &self.content;
        ensure(
            c.custom_domains.is_off() || c.mode != ContentMode::SameOrigin,
            "content.custom_domains",
            "cannot be used with content.mode = \"same-origin\", which is for a development machine; set it to \"off\"",
        )?;
        if let CustomDomains::Suffixes(suffixes) = &c.custom_domains {
            ensure(
                !suffixes.is_empty(),
                "content.custom_domains",
                "is an empty list; give at least one suffix, such as [\"apps.example.com\"], or \"off\"",
            )?;
            for suffix in suffixes {
                ensure(
                    is_host_name(suffix) && suffix.contains('.'),
                    "content.custom_domains",
                    &format!(
                        "`{suffix}` is not a domain suffix: write a domain in lower case with at least two labels, without a leading dot or wildcard, such as \"apps.example.com\""
                    ),
                )?;
                let content = c.domain.as_deref().or(c.host.as_deref());
                let clashes = suffix == &self.server.hub_host
                    || crate::domain::is_under(suffix, &self.server.hub_host)
                    || content.is_some_and(|content| {
                        suffix == content || crate::domain::is_under(suffix, content)
                    });
                ensure(
                    !clashes,
                    "content.custom_domains",
                    &format!(
                        "`{suffix}` is the Hub's host, the content domain or host, or a name under the content domain; list a suffix of its own"
                    ),
                )?;
            }
        }
        for label in &c.reserved_labels {
            ensure(
                is_host_name(label) && !label.contains('.'),
                "content.reserved_labels",
                &format!("`{label}` is not a label: lower-case letters, digits and `-`"),
            )?;
        }
        for (n, files) in c.certificates.iter().enumerate() {
            absolute(&format!("content.certificates[{n}].cert"), &files.cert)?;
            absolute(&format!("content.certificates[{n}].key"), &files.key)?;
        }
        ensure(
            c.certificates.is_empty() || self.server.tls_cert.is_some(),
            "content.certificates",
            "needs server.tls_cert and server.tls_key: the listener serves TLS only with a certificate of its own. Behind a proxy that ends TLS, set content.tls_terminated_upstream instead",
        )?;
        ensure(
            !c.tls_terminated_upstream || !self.server.trusted_proxies.is_empty(),
            "content.tls_terminated_upstream",
            "needs server.trusted_proxies: custom domains are then served only to requests from those proxies",
        )
    }

    fn validate_isolation(&self) -> Check {
        let [first, last] = self.isolation.uid_range;
        let key = "isolation.uid_range";
        ensure(
            first < last,
            key,
            "the first id must be lower than the last, for example [61184, 65519]",
        )?;
        ensure(
            first >= 1000,
            key,
            "must not include ids below 1000, which belong to the system",
        )?;
        // 65534 is `nobody`; 65535 and 4294967295 mean "no id" to the kernel.
        for reserved in [65_534, 65_535, u32::MAX] {
            ensure(
                !(first..=last).contains(&reserved),
                key,
                &format!("must not include the reserved id {reserved}"),
            )?;
        }
        if let Some([low, high]) = self.isolation.volume_gids {
            let key = "isolation.volume_gids";
            ensure(
                low <= high,
                key,
                "the first id must not be higher than the last: give the lower one first, for \
                 example [70000, 70999]",
            )?;
            ensure(
                low >= 1000,
                key,
                "must not include ids below 1000, which belong to the system",
            )?;
            for reserved in [65_534, 65_535, u32::MAX] {
                ensure(
                    !(low..=high).contains(&reserved),
                    key,
                    &format!("must not include the reserved id {reserved}"),
                )?;
            }
            // The group of a space's user has the user's number.
            ensure(
                high < first || last < low,
                key,
                &format!(
                    "[{low}, {high}] meets isolation.uid_range, [{first}, {last}]; choose a \
                     range outside it"
                ),
            )?;
        }
        let mut seen = Vec::new();
        for protection in &self.isolation.require {
            ensure(
                !seen.contains(protection),
                "isolation.require",
                &format!("lists `{protection}` twice"),
            )?;
            seen.push(*protection);
        }
        if let Some(namespace) = &self.isolation.namespace
            && let Some(problem) = crate::paths::namespace_problem(namespace)
        {
            return Err(fail(
                "isolation.namespace",
                format!(
                    "`{namespace}` {problem}, for example \"t\"; leave the key out on a host \
                     with one installation"
                ),
            ));
        }
        Ok(())
    }

    fn validate_limits(&self) -> Check {
        let l = &self.limits;
        ensure(
            l.max_instances >= 1,
            "limits.max_instances",
            "must be at least 1",
        )?;
        ensure(
            l.slots_per_instance >= 1,
            "limits.slots_per_instance",
            "must be at least 1",
        )?;
        positive_cpu("limits.cpu", l.cpu)?;
        ensure(
            l.memory.as_bytes() > 0,
            "limits.memory",
            "must be greater than 0",
        )?;
        ensure(l.pids >= 1, "limits.pids", "must be at least 1")?;
        ensure(
            l.host_instances >= 1,
            "limits.host_instances",
            "must be at least 1",
        )?;
        ensure(
            l.host_memory.is_none_or(|m| m.as_bytes() > 0),
            "limits.host_memory",
            "must be greater than 0; leave it out to not check memory",
        )?;
        ensure(
            l.bundle_size.as_bytes() > 0,
            "limits.bundle_size",
            "must be greater than 0",
        )?;
        ensure(
            l.bundle_files >= 1,
            "limits.bundle_files",
            "must be at least 1",
        )?;
        ensure(
            l.uploads_per_user >= 1,
            "limits.uploads_per_user",
            "must be at least 1",
        )?;
        ensure(
            l.concurrent_uploads >= l.uploads_per_user,
            "limits.concurrent_uploads",
            "must be at least limits.uploads_per_user",
        )?;
        let (low, high) = UPLOAD_TIME_RANGE;
        ensure(
            (low..=high).contains(&(l.upload_time.as_millis() / 1000)),
            "limits.upload_time",
            "must be from 1 minute to 24 hours",
        )?;
        ensure(
            l.upload_min_per_minute.as_bytes() >= 1 && l.upload_min_per_minute <= l.bundle_size,
            "limits.upload_min_per_minute",
            "must be at least 1B and not more than limits.bundle_size",
        )?;
        ensure(
            l.concurrent_runs >= 1,
            "limits.concurrent_runs",
            "must be at least 1",
        )?;
        ensure(
            l.runs_per_space >= 1,
            "limits.runs_per_space",
            "must be at least 1",
        )?;
        ensure(
            l.run_timeout.as_millis() >= 1000,
            "limits.run_timeout",
            "must be at least 1s",
        )?;
        ensure(
            (1..=1440).contains(&l.schedule_firings_per_day),
            "limits.schedule_firings_per_day",
            "must be from 1 to 1440, one a minute",
        )?;
        ensure(
            l.output_size.as_bytes() > 0,
            "limits.output_size",
            "must be greater than 0",
        )?;
        ensure(
            l.output_files >= 1,
            "limits.output_files",
            "must be at least 1",
        )?;
        // At least a few times what one space may hold, or a few spaces
        // could take every connection the Hub's sockets have.
        let least = crate::api::hub_socket::MAX_SPACE_CONNECTIONS
            * crate::api::hub_socket::TOTAL_CONNECTIONS_FACTOR;
        ensure(
            usize::try_from(l.hub_socket_connections).unwrap_or(usize::MAX) >= least,
            "limits.hub_socket_connections",
            &format!(
                "must be at least {least}, {} times the {} connections one space may hold",
                crate::api::hub_socket::TOTAL_CONNECTIONS_FACTOR,
                crate::api::hub_socket::MAX_SPACE_CONNECTIONS
            ),
        )?;

        let d = &self.defaults.resources;
        positive_cpu("defaults.resources.cpu", d.cpu)?;
        ensure(
            d.cpu <= l.cpu,
            "defaults.resources.cpu",
            "must not be greater than limits.cpu",
        )?;
        ensure(
            d.memory.as_bytes() > 0,
            "defaults.resources.memory",
            "must be greater than 0",
        )?;
        ensure(
            d.memory <= l.memory,
            "defaults.resources.memory",
            "must not be greater than limits.memory",
        )?;
        ensure(d.pids >= 1, "defaults.resources.pids", "must be at least 1")?;
        ensure(
            d.pids <= l.pids,
            "defaults.resources.pids",
            "must not be greater than limits.pids",
        )?;
        for name in self.defaults.env.keys() {
            check_env_name(name).map_err(|e| fail("defaults.env", e.message))?;
        }
        Ok(())
    }

    fn validate_builds_and_tools(&self) -> Check {
        let b = &self.builds;
        ensure(b.concurrent >= 1, "builds.concurrent", "must be at least 1")?;
        positive_cpu("builds.cpu", b.cpu)?;
        ensure(
            b.memory.as_bytes() > 0,
            "builds.memory",
            "must be greater than 0",
        )?;
        ensure(
            b.timeout.as_millis() > 0,
            "builds.timeout",
            "must be greater than 0",
        )?;
        let r = &b.rust;
        ensure(
            r.concurrent >= 1,
            "builds.rust.concurrent",
            "must be at least 1",
        )?;
        ensure(
            r.concurrent <= b.concurrent,
            "builds.rust.concurrent",
            "must not be greater than builds.concurrent, which is every build at once",
        )?;
        ensure(
            r.disk.as_bytes() >= ByteSize::from_gib(1).as_bytes(),
            "builds.rust.disk",
            "must be at least 1GiB",
        )?;
        ensure(
            r.timeout >= Duration::from_mins(1),
            "builds.rust.timeout",
            "must be at least 1m",
        )?;
        if let Some(memory) = r.memory {
            ensure(
                memory.as_bytes() > 0,
                "builds.rust.memory",
                "must be greater than 0",
            )?;
        }
        // A compiler needs more than a few megabytes; a smaller key is a
        // slip in the unit. The memory a build gets is this key, or
        // `builds.memory` where this is not set. A Hub that builds no Rust
        // (no `builds.rust.memory`, no toolchain listed) is not held
        // to it, so a configuration valid before Rust stays valid (G-6).
        let builds_rust = !self.interpreters.rust.is_empty()
            || self.images.iter().any(|image| !image.rust.is_empty());
        if r.memory.is_some() || builds_rust {
            ensure(
                r.memory.unwrap_or(b.memory).as_bytes() >= RUST_MEMORY_FLOOR,
                "builds.rust.memory",
                "must be at least 256MiB (it is read from builds.memory where it is not set)",
            )?;
        }
        if let Some(cpu) = r.cpu {
            positive_cpu("builds.rust.cpu", cpu)?;
        }
        self.validate_elixir()?;
        // The default may be more than a small `limits.bundle_size`: such a
        // configuration, valid before this table was, stays valid (G-6). A
        // bundle over its own limit is refused first in any case.
        if !self.rust.is_default() {
            ensure(
                (BINARY_SIZE_FLOOR..=self.limits.bundle_size).contains(&self.rust.binary_max_size),
                "rust.binary_max_size",
                &format!(
                    "is {}; it must be from 1MiB to limits.bundle_size ({})",
                    self.rust.binary_max_size, self.limits.bundle_size
                ),
            )?;
        }
        absolute("tools.uv", &self.tools.uv)?;
        ensure(
            !self.tools.renv_version.is_empty()
                && self
                    .tools
                    .renv_version
                    .bytes()
                    .all(|b| b.is_ascii_digit() || b == b'.' || b == b'-'),
            "tools.renv_version",
            "must be a version number, for example \"1.1.5\"",
        )?;
        let mut names = std::collections::BTreeSet::new();
        for tool in &self.tools.installed {
            let key = "tools.installed";
            ensure(
                crate::plan::is_tool_name(&tool.name),
                key,
                &format!(
                    "the name `{}` must start with a lower-case letter and hold only \
                     lower-case letters, digits and `-`, at most 32 characters",
                    tool.name.escape_default()
                ),
            )?;
            ensure(
                names.insert(tool.name.as_str()),
                key,
                &format!("the tool `{}` is listed twice", tool.name),
            )?;
            ensure(
                !tool.version.is_empty()
                    && tool.version.len() <= 64
                    && tool
                        .version
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+')),
                key,
                &format!(
                    "the version of `{}` must be a version such as \"1.11.9\"",
                    tool.name
                ),
            )?;
            // The path is given to systemd as text and compared part by
            // part: it must be plain, and it must not open the whole host.
            let plain = tool.path.is_absolute()
                && tool.path.to_str().is_some_and(|text| {
                    text.len() > 1
                        && !text.ends_with('/')
                        && text
                            .split('/')
                            .skip(1)
                            .all(|part| !part.is_empty() && part != "." && part != "..")
                });
            ensure(
                plain,
                key,
                &format!(
                    "the path of `{}`, `{}`, must be an absolute path without `.`, `..` or a \
                     trailing `/`: the directory that holds the tool's program",
                    tool.name,
                    tool.path.display()
                ),
            )?;
            ensure(
                tool.root().is_none_or(|root| root.components().count() > 2),
                key,
                &format!(
                    "the path of `{}`, `{}`, is too near the root: a run would see everything \
                     beside the tool. Install the tool in a directory of its own, for example \
                     `/opt/{}/bin`",
                    tool.name,
                    tool.path.display(),
                    tool.name
                ),
            )?;
        }
        for host in &self.repositories.allowed_hosts {
            ensure(
                is_host_name(host),
                "repositories.allowed_hosts",
                &format!(
                    "`{host}` must be a host name in lower case, without a scheme, port or path"
                ),
            )?;
        }
        if let Some(url) = &self.repositories.r {
            ensure(
                is_http_url(url),
                "repositories.r",
                "must be a URL that begins with https:// or http://",
            )?;
        }
        ensure(
            !self.repositories.r_platform.is_empty()
                && self
                    .repositories
                    .r_platform
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_')),
            "repositories.r_platform",
            "must be one path segment, for example \"noble\"",
        )?;
        ensure(
            cargo_registry_host(&self.repositories.cargo).is_some(),
            "repositories.cargo",
            "must be a URL that begins with sparse+https:// or registry+https://, with a host name, an optional port and no user name or password; a sparse+ URL ends in /",
        )?;
        self.validate_cargo_registries()
    }

    fn validate_elixir(&self) -> Check {
        let b = &self.builds.elixir;
        ensure(
            b.concurrent >= 1,
            "builds.elixir.concurrent",
            "must be at least 1",
        )?;
        ensure(
            b.concurrent <= self.builds.concurrent,
            "builds.elixir.concurrent",
            "must not be greater than builds.concurrent, which is every build at once",
        )?;
        ensure(
            b.disk >= ByteSize::from_gib(1),
            "builds.elixir.disk",
            "must be at least 1GiB",
        )?;
        ensure(
            b.timeout >= Duration::from_mins(1),
            "builds.elixir.timeout",
            "must be at least 1m",
        )?;
        ensure(
            b.memory.as_bytes() >= ELIXIR_MEMORY_FLOOR,
            "builds.elixir.memory",
            "must be at least 256MiB",
        )?;
        positive_cpu("builds.elixir.cpu", b.cpu)?;
        ensure(
            self.elixir.migrate_timeout >= Duration::from_secs(1),
            "elixir.migrate_timeout",
            "must be at least 1s",
        )?;
        let hex = &self.repositories.hex;
        ensure(
            https_url_host(hex).is_some() && !hex.ends_with('/') && !hex.contains(['?', '#']),
            "repositories.hex",
            "must be a URL that begins with https://, with a host name, an optional port and path, no user name or password, no `?` or `#`, and no `/` at the end",
        )?;
        let key = "elixir.tools";
        let mut seen: Vec<(ElixirToolName, [u32; 3])> = Vec::new();
        for tool in &self.elixir.tools {
            let (name, version) = (tool.name, tool.version.as_str());
            ensure(
                is_numbers(version, 3..=3),
                key,
                &format!(
                    "the version `{}` of `{name}` must be three numbers separated by dots, for example \"4.3.3\"",
                    version.escape_default()
                ),
            )?;
            ensure(
                !seen.contains(&(name, as_numbers(version))),
                key,
                &format!("the version `{version}` of `{name}` is listed twice"),
            )?;
            seen.push((name, as_numbers(version)));
            ensure(
                is_plain_path(&tool.path),
                key,
                &format!(
                    "the `path` of `{name}` {version} must be a plain absolute path to the program: no `.` or `..` part, no `/` at the end, no `:` and no control character"
                ),
            )?;
        }
        Ok(())
    }

    fn validate_elixir_toolchains(&self) -> Check {
        let key = "interpreters.elixir";
        let mut versions: Vec<[u32; 3]> = Vec::new();
        for entry in &self.interpreters.elixir {
            let version = entry.version.as_str();
            ensure(
                is_elixir_version(version),
                key,
                &format!(
                    "the version `{}` must be a release such as \"1.18\" or \"1.18.4\"",
                    version.escape_default()
                ),
            )?;
            ensure(
                !versions.contains(&as_numbers(version)),
                key,
                &format!("the version `{version}` is listed twice"),
            )?;
            versions.push(as_numbers(version));
            for (name, path) in [
                ("path", &entry.path),
                ("erlang", &entry.erlang),
                ("mix_home", &entry.mix_home),
            ] {
                ensure(
                    is_plain_path(path),
                    key,
                    &format!(
                        "the `{name}` of version `{version}` must be a plain absolute path: no `.` or `..` part, no `/` at the end, no `:` and no control character"
                    ),
                )?;
            }
            ensure(
                entry.path.file_name().is_some_and(|n| n == "elixir"),
                key,
                &format!(
                    "the `path` of version `{version}`, `{}`, must name the program `elixir`",
                    entry.path.display()
                ),
            )?;
        }
        Ok(())
    }

    fn validate_cargo_registries(&self) -> Check {
        let r = &self.repositories;
        let mut seen: Vec<(&str, &str)> = Vec::new();
        let with_token = r
            .cargo_registries
            .iter()
            .filter(|e| e.token_file.is_some())
            .count();
        ensure(
            with_token <= crate::helper_protocol::MAX_REGISTRY_CREDENTIALS,
            "repositories.cargo_registries",
            &format!(
                "at most {} registries may have a `token_file`; {with_token} have one",
                crate::helper_protocol::MAX_REGISTRY_CREDENTIALS
            ),
        )?;
        for (n, entry) in r.cargo_registries.iter().enumerate() {
            let key = format!("repositories.cargo_registries[{n}]");
            if let Some(why) = crate::plan::rust_name_refused("name", &entry.name) {
                return Err(fail(&format!("{key}.name"), why));
            }
            ensure(
                entry.name != "crates-io",
                &format!("{key}.name"),
                "cannot be `crates-io`, which is `repositories.cargo`",
            )?;
            ensure(
                cargo_registry_host(&entry.index).is_some(),
                &format!("{key}.index"),
                "must be a URL that begins with sparse+https:// or registry+https://, with a host name, an optional port and no user name or password; a sparse+ URL ends in /",
            )?;
            ensure(
                entry.index != r.cargo,
                &format!("{key}.index"),
                "is the registry of `repositories.cargo`; list it there",
            )?;
            for (name, index) in &seen {
                ensure(
                    *name != entry.name,
                    &format!("{key}.name"),
                    &format!("`{}` is listed twice", entry.name),
                )?;
                ensure(
                    *index != entry.index,
                    &format!("{key}.index"),
                    &format!("`{}` is listed twice", entry.index),
                )?;
            }
            seen.push((&entry.name, &entry.index));
            if let Some(file) = &entry.token_file {
                ensure(
                    entry.index.starts_with("sparse+"),
                    &format!("{key}.token_file"),
                    "needs a sparse index: Cargo gives a token to a `sparse+https://` registry only; a `registry+https://` (git) index cannot have one",
                )?;
                absolute(&format!("{key}.token_file"), file)?;
                ensure(
                    file.components().all(|c| {
                        matches!(
                            c,
                            std::path::Component::RootDir | std::path::Component::Normal(_)
                        )
                    }) && file
                        .to_str()
                        .is_some_and(|t| !t.chars().any(char::is_control) && !t.contains(':')),
                    &format!("{key}.token_file"),
                    "must be a plain absolute path: no `.` or `..` part, no `:` and no control character",
                )?;
            }
        }
        Ok(())
    }

    fn validate_interpreters(&self) -> Check {
        let i = &self.interpreters;
        // A Hub whose content runs only in images takes its interpreters
        // from `[[images]]` (stage 4.3, §4). The backends a test gives are
        // not counted.
        // So does a Hub in a cluster, whose image holds no interpreter:
        // content of the `kubernetes` kind runs in `[[images]]` too.
        let in_images =
            |b: &&BackendConfig| matches!(b.kind, BackendKind::Podman | BackendKind::Kubernetes);
        let only_images = self
            .backends
            .iter()
            .filter(|b| !b.kind.is_test())
            .all(|b| in_images(&b))
            && self.backends.iter().any(|b| in_images(&b));
        let none =
            i.python.is_empty() && i.r.is_empty() && i.rust.is_empty() && i.elixir.is_empty();
        if none && !only_images {
            return Err(fail(
                "interpreters",
                "at least one interpreter is required; add an [[interpreters.python]], [[interpreters.r]], [[interpreters.rust]] or [[interpreters.elixir]] entry with `version` and `path` (`openseat-hub detect-interpreters` prints a starting list)",
            ));
        }
        for (key, list) in [("interpreters.python", &i.python), ("interpreters.r", &i.r)] {
            let mut versions: Vec<&str> = Vec::new();
            for interpreter in list {
                let version = interpreter.version.as_str();
                ensure(
                    version.as_bytes().first().is_some_and(u8::is_ascii_digit)
                        && version.bytes().all(|b| b.is_ascii_digit() || b == b'.')
                        && !version.ends_with('.')
                        && !version.contains(".."),
                    key,
                    &format!(
                        "the version `{version}` must be numbers separated by dots, for example \"3.12\""
                    ),
                )?;
                ensure(
                    !versions.contains(&version),
                    key,
                    &format!("the version `{version}` is listed twice"),
                )?;
                versions.push(version);
                absolute(key, &interpreter.path)?;
            }
        }
        check_rust_toolchains("interpreters.rust", &i.rust)?;
        self.validate_elixir_toolchains()
    }

    fn validate_rest(&self) -> Check {
        let a = &self.access;
        ensure(
            a.cache_ttl.as_millis() > 0,
            "access.cache_ttl",
            "must be greater than 0",
        )?;
        ensure(
            a.fetch_timeout.is_none_or(|t| {
                t.as_millis() == 0
                    || (t >= Duration::from_millis(100) && t <= Duration::from_mins(5))
            }),
            "access.fetch_timeout",
            "must be 0s, or between 100ms and 5m",
        )?;
        ensure(
            a.max_stale >= a.cache_ttl,
            "access.max_stale",
            "must not be shorter than access.cache_ttl",
        )?;
        ensure(
            self.dispatch.crash_threshold >= 1,
            "dispatch.crash_threshold",
            "must be at least 1",
        )?;
        ensure(
            self.dispatch.crash_window.as_millis() > 0,
            "dispatch.crash_window",
            "must be greater than 0",
        )?;
        let c = &self.content_types;
        ensure(
            c.eval_timeout.as_millis() > 0,
            "content_types.eval_timeout",
            "must be greater than 0",
        )?;
        ensure(
            c.eval_memory.as_bytes() > 0,
            "content_types.eval_memory",
            "must be greater than 0",
        )?;
        ensure(
            c.max_file.as_bytes() > 0,
            "content_types.max_file",
            "must be greater than 0",
        )?;
        ensure(
            c.dir.is_absolute(),
            "content_types.dir",
            "must be an absolute path",
        )?;
        for (key, value) in [
            ("retention.env_unused", self.retention.env_unused),
            ("retention.logs", self.retention.logs),
            ("retention.events", self.retention.events),
        ] {
            ensure(value.as_millis() > 0, key, "must be greater than 0")?;
        }
        if let Some(url) = &self.telemetry.otlp_endpoint {
            ensure(
                is_http_url(url),
                "telemetry.otlp_endpoint",
                "must be a URL that begins with http:// or https://",
            )?;
        }
        Ok(())
    }

    fn validate_auth(&self) -> Check {
        let auth = &self.auth;
        let seconds = auth.session_max.as_millis() / 1000;
        ensure(
            (SESSION_MAX_RANGE.0..=SESSION_MAX_RANGE.1).contains(&seconds),
            "auth.session_max",
            "must be between 5 minutes and 30 days, for example \"7d\"",
        )?;
        ensure(
            auth.token_max_lifetime.as_millis() >= 24 * 3600 * 1000,
            "auth.token_max_lifetime",
            "must be at least one day, for example \"365d\"",
        )?;
        let mut ids: Vec<&str> = Vec::new();
        // Hub group name to the provider whose map names it.
        let mut mapped: BTreeMap<&str, &str> = BTreeMap::new();
        for provider in &auth.providers {
            let id = provider.id.as_str();
            let key = |name: &str| format!("auth.providers[{id}].{name}");
            let id_ok = !id.is_empty()
                && id.len() <= 32
                && id.starts_with(|c: char| c.is_ascii_lowercase())
                && id
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
            ensure(
                id_ok,
                "auth.providers.id",
                &format!(
                    "`{id}` cannot be a provider id; use 1 to 32 lower-case letters, digits and `-`, starting with a letter"
                ),
            )?;
            ensure(
                id != "local",
                "auth.providers.id",
                "`local` is the name of the Hub's own passwords; give the provider another id",
            )?;
            ensure(
                !ids.contains(&id),
                "auth.providers.id",
                &format!("the id `{id}` is used twice; every provider needs an id of its own"),
            )?;
            ids.push(id);
            ensure(
                !provider.name.trim().is_empty()
                    && provider.name.len() <= 100
                    && !provider.name.chars().any(char::is_control),
                &key("name"),
                "must be 1 to 100 characters: it is shown on the sign-in page",
            )?;
            if provider.kind == ProviderKind::Pam {
                self.validate_pam_provider(provider)?;
            } else {
                ensure(
                    provider.socket.is_none() && provider.failure_budget.is_none(),
                    &key("type"),
                    "only a provider of type \"pam\" takes `socket` and `failure_budget`",
                )?;
                ensure(
                    !provider.fresh_sign_in
                        || matches!(provider.kind, ProviderKind::Oidc | ProviderKind::Saml),
                    &key("fresh_sign_in"),
                    "only a provider of type \"oidc\" or \"saml\" can be set to give a fresh \
                     sign-in: a plain OAuth 2.0 service cannot say when the person signed in",
                )?;
                if provider.kind == ProviderKind::Saml {
                    self.validate_saml_provider(provider)?;
                } else {
                    self.validate_oauth_provider(provider)?;
                }
            }
            check_accounts_and_groups(provider, &mut mapped)?;
            rule(
                &key("default_role"),
                check_default_role(&provider.default_role).map_err(|why| {
                    format!(
                        "`{}` cannot be the role of a created account: {why}",
                        provider.default_role
                    )
                }),
            )?;
        }
        Ok(())
    }

    /// The keys of an `oidc` or `oauth2` provider.
    fn validate_oauth_provider(&self, provider: &ProviderConfig) -> Check {
        let id = provider.id.as_str();
        let key = |name: &str| format!("auth.providers[{id}].{name}");
        ensure(
            provider
                .client_id
                .as_deref()
                .is_some_and(|c| !c.is_empty() && !c.chars().any(char::is_control)),
            &key("client_id"),
            "is required: the client id registered at the provider",
        )?;
        match &provider.client_secret_file {
            Some(path) => absolute(&key("client_secret_file"), path)?,
            None => {
                return Err(fail(
                    &key("client_secret_file"),
                    "is required: the file that holds the client secret".to_owned(),
                ));
            }
        }
        for name in SAML_ONLY_KEYS {
            let given = match *name {
                "idp_metadata_file" => provider.idp_metadata_file.is_some(),
                "subject" => provider.subject.is_some(),
                "username_attribute" => provider.username_attribute.is_some(),
                "email_attribute" => provider.email_attribute.is_some(),
                "display_name_attribute" => provider.display_name_attribute.is_some(),
                "groups_attribute" => provider.groups_attribute.is_some(),
                _ => provider.trust_email,
            };
            ensure(
                !given,
                &key(name),
                &format!(
                    "is not used by a provider of type \"{}\"; remove it",
                    provider.kind.as_str()
                ),
            )?;
        }
        let url = |name: &str, value: Option<&String>, wanted: bool| -> Check {
            match (value, wanted) {
                (Some(value), true) => ensure(
                    is_provider_url(value),
                    &key(name),
                    "must be an https URL without a fragment (http is accepted for a loopback address only)",
                ),
                (None, true) => Err(fail(
                    &key(name),
                    format!(
                        "is required for a provider of type \"{}\"",
                        provider.kind.as_str()
                    ),
                )),
                (Some(_), false) => Err(fail(
                    &key(name),
                    format!(
                        "is not used by a provider of type \"{}\"; remove it",
                        provider.kind.as_str()
                    ),
                )),
                (None, false) => Ok(()),
            }
        };
        let oidc = provider.kind == ProviderKind::Oidc;
        url("issuer", provider.issuer.as_ref(), oidc)?;
        url("authorize_url", provider.authorize_url.as_ref(), !oidc)?;
        url("token_url", provider.token_url.as_ref(), !oidc)?;
        url("userinfo_url", provider.userinfo_url.as_ref(), !oidc)?;
        if let Some(issuer) = &provider.issuer {
            ensure(
                !issuer.contains('?'),
                &key("issuer"),
                "must not have a query",
            )?;
        }
        for scope in &provider.scopes {
            ensure(
                !scope.is_empty()
                    && scope
                        .bytes()
                        .all(|b| b.is_ascii_graphic() && b != b'"' && b != b'\\'),
                &key("scopes"),
                "each scope is a word without spaces, for example [\"openid\", \"profile\", \"email\"]",
            )?;
        }
        if oidc {
            ensure(
                provider.scopes.iter().any(|s| s == "openid"),
                &key("scopes"),
                "must include \"openid\" for a provider of type \"oidc\"",
            )?;
        } else {
            ensure(
                provider.subject_claim.is_some(),
                &key("subject_claim"),
                "is required for a provider of type \"oauth2\": name a value that never changes for a user, such as a numeric id",
            )?;
            // Without a signed token nothing says who the provider
            // lets in; an administrator links each account.
            ensure(
                provider.create_accounts != CreateAccounts::Always,
                &key("create_accounts"),
                "\"always\" is not allowed for a provider of type \"oauth2\"; use \"never\" or a list of groups",
            )?;
        }
        let subject = provider.subject_claim();
        ensure(
            is_claim_name(subject),
            &key("subject_claim"),
            "must be the name of a claim",
        )?;
        ensure(
            !CHANGEABLE_CLAIMS.contains(&subject.to_ascii_lowercase().as_str()),
            &key("subject_claim"),
            &format!(
                "`{subject}` can change or be given to another person; name a value that never changes for a user, such as `sub` or a numeric id"
            ),
        )?;
        for (name, claim) in [
            ("username_claim", &provider.username_claim),
            ("email_claim", &provider.email_claim),
            ("groups_claim", &provider.groups_claim),
        ] {
            ensure(
                is_claim_name(claim),
                &key(name),
                "must be the name of a claim",
            )?;
        }
        Ok(())
    }

    /// The keys of a `saml` provider (stage 3c, §1.1), and the rule that
    /// its sign-in cookie needs an HTTPS address.
    fn validate_saml_provider(&self, provider: &ProviderConfig) -> Check {
        let id = provider.id.as_str();
        let key = |name: &str| format!("auth.providers[{id}].{name}");
        for (name, given) in [
            ("client_id", provider.client_id.is_some()),
            ("client_secret_file", provider.client_secret_file.is_some()),
            ("issuer", provider.issuer.is_some()),
            ("authorize_url", provider.authorize_url.is_some()),
            ("token_url", provider.token_url.is_some()),
            ("userinfo_url", provider.userinfo_url.is_some()),
            ("subject_claim", provider.subject_claim.is_some()),
        ] {
            ensure(
                !given,
                &key(name),
                "is not used by a provider of type \"saml\"; remove it",
            )?;
        }
        match &provider.idp_metadata_file {
            Some(path) => absolute(&key("idp_metadata_file"), path)?,
            None => {
                return Err(fail(
                    &key("idp_metadata_file"),
                    "is required for a provider of type \"saml\": the identity provider's \
                     metadata, as a file"
                        .to_owned(),
                ));
            }
        }
        for (name, value) in [
            ("subject", &provider.subject),
            ("username_attribute", &provider.username_attribute),
            ("email_attribute", &provider.email_attribute),
            ("display_name_attribute", &provider.display_name_attribute),
            ("groups_attribute", &provider.groups_attribute),
        ] {
            if let Some(value) = value {
                ensure(
                    !value.is_empty()
                        && value.len() <= 1024
                        && !value.chars().any(|c| c.is_control() || c.is_whitespace()),
                    &key(name),
                    "must be the name of an attribute, of 1 to 1024 characters without spaces",
                )?;
            }
        }
        // The cookie of a sign-in in progress is `Secure` and
        // `SameSite=None`: a browser keeps it only over HTTPS.
        ensure(
            self.server.tls_cert.is_some() || !self.server.allow_insecure_cookies,
            &key("type"),
            "a provider of type \"saml\" needs the Hub's public address to be https; remove \
             server.allow_insecure_cookies, or serve the Hub over TLS",
        )
    }

    /// A provider of type `pam` (stage 3c): the program's socket, the
    /// failure budget, at most one such provider, and an HTTPS address.
    /// Who may sign in is not configured here but in the program's own
    /// file (S3C-6).
    fn validate_pam_provider(&self, provider: &ProviderConfig) -> Check {
        let id = provider.id.as_str();
        let key = |name: &str| format!("auth.providers[{id}].{name}");
        let unused = |name: &str, given: bool| -> Check {
            ensure(
                !given,
                &key(name),
                "is not used by a provider of type \"pam\"; remove it",
            )
        };
        unused("client_id", provider.client_id.is_some())?;
        unused("client_secret_file", provider.client_secret_file.is_some())?;
        unused("issuer", provider.issuer.is_some())?;
        unused("authorize_url", provider.authorize_url.is_some())?;
        unused("token_url", provider.token_url.is_some())?;
        unused("userinfo_url", provider.userinfo_url.is_some())?;
        unused("scopes", provider.scopes != default_provider_scopes())?;
        unused("subject_claim", provider.subject_claim.is_some())?;
        unused(
            "username_claim",
            provider.username_claim != default_username_claim(),
        )?;
        unused("email_claim", provider.email_claim != default_email_claim())?;
        unused(
            "groups_claim",
            provider.groups_claim != default_groups_claim(),
        )?;
        unused("idp_metadata_file", provider.idp_metadata_file.is_some())?;
        unused("subject", provider.subject.is_some())?;
        unused("username_attribute", provider.username_attribute.is_some())?;
        unused("email_attribute", provider.email_attribute.is_some())?;
        unused(
            "display_name_attribute",
            provider.display_name_attribute.is_some(),
        )?;
        unused("groups_attribute", provider.groups_attribute.is_some())?;
        unused("trust_email", provider.trust_email)?;
        unused("fresh_sign_in", provider.fresh_sign_in)?;
        let pams = self
            .auth
            .providers
            .iter()
            .filter(|p| p.kind == ProviderKind::Pam)
            .count();
        ensure(
            pams == 1,
            "auth.providers",
            "only one provider may be of type \"pam\": the host has one set of accounts",
        )?;
        if let Some(socket) = &provider.socket {
            absolute(&key("socket"), socket)?;
        }
        if let Some(budget) = provider.failure_budget {
            ensure(
                (1..=100_000).contains(&budget),
                &key("failure_budget"),
                "must be between 1 and 100000 failed sign-ins an hour",
            )?;
        }
        // Host passwords never cross the network in clear (S3C-22). A Hub
        // on plain HTTP is for this machine only: its name is a loopback
        // name and it listens on a loopback address.
        let https = self.server.tls_cert.is_some() || !self.server.allow_insecure_cookies;
        let local =
            is_loopback_host(&self.server.hub_host) && self.server.listen.ip().is_loopback();
        ensure(
            https || local,
            &key("type"),
            "a provider of type \"pam\" needs a Hub reached over HTTPS, since host passwords are typed into it; serve the Hub over HTTPS (remove server.allow_insecure_cookies), or use it on this machine only (server.hub_host = \"localhost\" and a loopback address in server.listen)",
        )
    }

    fn validate_backends(&self) -> Check {
        let key = "backends";
        ensure(
            !self.backends.is_empty(),
            key,
            "at least one backend is required; remove the table to get one `systemd` backend",
        )?;
        let mut names: Vec<&str> = Vec::new();
        for backend in &self.backends {
            let name = backend.name.as_str();
            ensure(
                is_backend_name(name),
                key,
                &format!(
                    "the name `{name}` may only have lower-case letters, digits and single `-`, and starts with a letter and ends with a letter or a digit (see docs/upgrade.md)"
                ),
            )?;
            ensure(
                !names.contains(&name),
                key,
                &format!("the name `{name}` is used twice"),
            )?;
            names.push(name);
            for group in &backend.publishers {
                ensure(
                    is_group_name(group),
                    &format!("backends[{name}].publishers"),
                    &format!("`{group}` is not a group name"),
                )?;
            }
            for (field, given) in [
                ("max_instances", backend.max_instances.is_some()),
                ("max_memory", backend.max_memory.is_some()),
            ] {
                ensure(
                    !given || !backend.kind.uses_host_limits(),
                    &format!("backends[{name}].{field}"),
                    &format!(
                        "a backend of kind `{}` runs on this host and counts in [limits]; remove it",
                        backend.kind
                    ),
                )?;
            }
            ensure(
                backend.max_instances != Some(0),
                &format!("backends[{name}].max_instances"),
                "must be at least 1",
            )?;
            ensure(
                backend.max_memory.is_none_or(|m| m.as_bytes() > 0),
                &format!("backends[{name}].max_memory"),
                "must be more than 0",
            )?;
            // Without a default, a space that names no backend would go to
            // one that refuses most publishers.
            ensure(
                !backend.default || backend.publishers.is_empty(),
                &format!("backends[{name}].publishers"),
                "the default backend admits everyone who may deploy; remove `publishers`, or make another backend the default",
            )?;
        }
        let defaults = self.backends.iter().filter(|b| b.default).count();
        ensure(
            defaults == 1,
            key,
            &format!("exactly one backend must have `default = true`; {defaults} have it"),
        )?;
        // Content of a `process` backend runs as the Hub's own user and
        // could read what every other backend protects. The backends a
        // test gives are not counted.
        let real = self.backends.iter().filter(|b| !b.kind.is_test()).count();
        ensure(
            real <= 1 || !self.backends.iter().any(|b| b.kind.testing_only()),
            key,
            "a backend of kind `process` is for testing only and must be the only backend",
        )?;
        // One helper serves the host, with one range of user ids, and
        // lists every unit of the Hub.
        let systemd = self
            .backends
            .iter()
            .filter(|b| b.kind == BackendKind::Systemd)
            .count();
        ensure(
            systemd <= 1,
            key,
            &format!(
                "at most one backend may be of kind `systemd`; {systemd} are. Merge them into one entry (see docs/upgrade.md)"
            ),
        )
    }

    /// `[[images]]` (stage 4.3, §4): names, references, interpreters and
    /// tools inside each image.
    fn validate_images(&self) -> Check {
        let most = crate::podman::MAX_IMAGES;
        ensure(
            self.images.len() <= most,
            "images",
            &format!(
                "{} [[images]] entries are given, and at most {most} are allowed: each is resolved at every start and each new image is examined by a container of its own, one at a time",
                self.images.len()
            ),
        )?;
        let mut names: Vec<&str> = Vec::new();
        for image in &self.images {
            let name = image.name.as_str();
            ensure(
                is_backend_name(name),
                "images",
                &format!(
                    "the name `{}` may only have lower-case letters, digits and single `-`, and starts with a letter and ends with a letter or a digit",
                    name.escape_default()
                ),
            )?;
            ensure(
                !names.contains(&name),
                "images",
                &format!("the name `{name}` is used twice"),
            )?;
            names.push(name);
            let key = format!("images[{name}]");
            rule(
                &format!("{key}.reference"),
                crate::podman::check_image_reference(&image.reference),
            )?;
            for (field, list) in [("python", &image.python), ("r", &image.r)] {
                let field = format!("{key}.{field}");
                let mut versions: Vec<&str> = Vec::new();
                for interpreter in list {
                    let version = interpreter.version.as_str();
                    ensure(
                        is_version_number(version),
                        &field,
                        &format!(
                            "the version `{}` must be numbers separated by dots, for example \"3.12\"",
                            version.escape_default()
                        ),
                    )?;
                    ensure(
                        !versions.contains(&version),
                        &field,
                        &format!("the version `{version}` is listed twice"),
                    )?;
                    versions.push(version);
                    absolute(&field, &interpreter.path)?;
                }
            }
            check_rust_toolchains(&format!("{key}.rust"), &image.rust)?;
            for (tool, path) in &image.tools {
                ensure(
                    crate::plan::is_tool_name(tool),
                    &format!("{key}.tools"),
                    &format!(
                        "the name `{}` must start with a lower-case letter and hold only lower-case letters, digits and `-`, at most 32 characters",
                        tool.escape_default()
                    ),
                )?;
                absolute(&format!("{key}.tools.{tool}"), path)?;
            }
            if let Some(platform) = &image.r_platform {
                ensure(
                    is_path_segment(platform),
                    &format!("{key}.r_platform"),
                    "must be one path segment, for example \"noble\"",
                )?;
            }
        }
        Ok(())
    }

    /// The `kubernetes` entries (stage 6, §1, C18, C25): the keys only
    /// such an entry takes, those it must give, and ranges of ids that are
    /// well formed, apart, the same on every entry and large enough for
    /// the builds.
    fn validate_kubernetes(&self) -> Check {
        let mut space_uids = None;
        let mut api_outside = None;
        let mut namespaces = std::collections::HashSet::new();
        for backend in &self.backends {
            let key = format!("backends[{}]", backend.name);
            if backend.kind != BackendKind::Kubernetes {
                if let Some(given) = backend.kubernetes_keys_given().first() {
                    return Err(fail(
                        &format!("{key}.{given}"),
                        format!(
                            "is only for a backend of kind `kubernetes`, and this one is of kind `{}`; remove it",
                            backend.kind
                        ),
                    ));
                }
                continue;
            }
            for (field, given) in [
                ("namespace", backend.namespace.is_some()),
                ("volume_claim", backend.volume_claim.is_some()),
                ("agent_image", backend.agent_image.is_some()),
                ("architecture", backend.architecture.is_some()),
                ("max_instances", backend.max_instances.is_some()),
                ("max_memory", backend.max_memory.is_some()),
            ] {
                ensure(
                    given,
                    &format!("{key}.{field}"),
                    "is required for a backend of kind `kubernetes`",
                )?;
            }
            let namespace = backend.namespace.as_deref().unwrap_or_default();
            ensure(
                is_dns_label(namespace),
                &format!("{key}.namespace"),
                "must be a name the cluster accepts for a namespace: lower-case letters, digits and `-`, at most 63 characters, not starting or ending with `-`",
            )?;
            // One backend, one namespace (C28).
            ensure(
                namespaces.insert(namespace),
                &format!("{key}.namespace"),
                "is the namespace of another `kubernetes` backend; one backend has one namespace",
            )?;
            ensure(
                is_dns_name(backend.volume_claim.as_deref().unwrap_or_default()),
                &format!("{key}.volume_claim"),
                "must be a name the cluster accepts: DNS labels of lower-case letters, digits and `-` apart by `.`, at most 253 characters",
            )?;
            for secret in &backend.image_pull_secrets {
                ensure(
                    is_dns_name(secret),
                    &format!("{key}.image_pull_secrets"),
                    &format!(
                        "`{}` is not a name the cluster accepts",
                        secret.escape_default()
                    ),
                )?;
            }
            let image = backend.agent_image.as_deref().unwrap_or_default();
            ensure(
                image.rsplit_once("@sha256:").is_some_and(|(name, digest)| {
                    !name.is_empty()
                        && !name.contains(char::is_whitespace)
                        && digest.len() == 64
                        && digest
                            .bytes()
                            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
                }),
                &format!("{key}.agent_image"),
                "must name the image by its digest: `registry.example.com/openseat/agent@sha256:` and 64 hexadecimal digits",
            )?;
            ensure(
                matches!(backend.architecture.as_deref(), Some("amd64" | "arm64")),
                &format!("{key}.architecture"),
                "must be `amd64` or `arm64`",
            )?;
            let (space, build) = (
                backend.kubernetes_space_uids(),
                backend.kubernetes_build_uids(),
            );
            for (field, (first, last)) in [("space_uids", space), ("build_uids", build)] {
                ensure(
                    first >= 1 && first <= last,
                    &format!("{key}.{field}"),
                    "must be two ids, first and last, both at least 1 and the first not above the last",
                )?;
            }
            ensure(
                space.1 < build.0 || build.1 < space.0,
                &format!("{key}.build_uids"),
                "must not overlap `space_uids`: a build and a space would share a user id",
            )?;
            ensure(
                u64::from(self.builds.concurrent) <= u64::from(build.1 - build.0) + 1,
                &format!("{key}.build_uids"),
                &format!(
                    "holds {} ids, and `builds.concurrent` is {}: every running build needs an id of its own",
                    u64::from(build.1 - build.0) + 1,
                    self.builds.concurrent
                ),
            )?;
            // The ids belong to the Hub, not to an entry (C18).
            ensure(
                *space_uids.get_or_insert(space) == space,
                &format!("{key}.space_uids"),
                "must be the same on every `kubernetes` backend of this Hub",
            )?;
            if let Some(path) = &backend.pod_template_file {
                absolute(&format!("{key}.pod_template_file"), path)?;
            }
            ensure(
                backend
                    .start_timeout_floor
                    .is_none_or(|d| d.as_millis() > 0),
                &format!("{key}.start_timeout_floor"),
                "must be more than 0",
            )?;
            if let Some(profile) = &backend.apparmor_profile {
                ensure(
                    profile == "runtime-default"
                        || (profile.len() <= 253
                            && profile.starts_with(|c: char| c.is_ascii_alphanumeric())
                            && profile.bytes().all(|b| {
                                b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-')
                            })),
                    &format!("{key}.apparmor_profile"),
                    "must be `runtime-default` or the name of a `Localhost` profile: letters, digits, `.`, `_` and `-`, starting with a letter or digit",
                )?;
            }
            if let Some(limit) = &backend.agent_cpu_limit {
                ensure(
                    cpu_quantity_millis(limit).is_some_and(|m| m >= 1000),
                    &format!("{key}.agent_cpu_limit"),
                    "must be a Kubernetes quantity of at least one CPU, such as `\"1\"`, `\"2\"` or `\"1500m\"` (C50)",
                )?;
            }
            Self::validate_kubernetes_api(backend, &key)?;
            // A Hub is inside its cluster or outside it (§10): every
            // `kubernetes` entry is reached from the same place.
            let outside = backend.api_outside();
            ensure(
                *api_outside.get_or_insert(outside) == outside,
                &format!("{key}.api_server"),
                "must be set (or `api_kubeconfig`) on every `kubernetes` backend of this Hub or on none: a Hub runs inside the cluster or outside it",
            )?;
        }
        // Several Hubs outside the cluster may be members of one PostgreSQL
        // database (6.4-J, C98): then the API must fence them from a Hub on
        // a stale copy of it (C96 (3)), which needs the floor's ConfigMap.
        if api_outside == Some(true) && self.database.kind == DatabaseKind::Postgres {
            for backend in self
                .backends
                .iter()
                .filter(|b| b.kind == BackendKind::Kubernetes)
            {
                ensure(
                    backend.epoch_floor.is_some(),
                    &format!("backends[{}].epoch_floor", backend.name),
                    "is required of a Hub outside the cluster on PostgreSQL, which may be one of \
                     several members: the name of the ConfigMap of the chart's epoch fence, \
                     `<release>-openseat-hub-epoch-floor` (`openseat-hub kubernetes \
                     outside-values` prints it); see the Kubernetes guide, \"Several Hubs \
                     outside the cluster\"",
                )?;
            }
        }
        // A Hub outside the cluster serves `kubernetes` entries only (stage
        // 6, C88, Q116): the helper of the host kinds runs as root on the
        // data directory, which the export for the Hub's host, root-squashed,
        // refuses; and `hub.lock` fences the kinds of pods alone.
        if api_outside == Some(true)
            && let Some(other) = self
                .backends
                .iter()
                .find(|b| b.kind != BackendKind::Kubernetes)
        {
            return Err(fail(
                &format!("backends[{}].kind", other.name),
                format!(
                    "is `{}`, and this Hub runs outside the cluster (its `kubernetes` backends \
                     set `api_server` or `api_kubeconfig`): a Hub outside the cluster serves `kubernetes` backends \
                     only. Remove the entry, or run it on a Hub of its own",
                    other.kind
                ),
            ));
        }
        Ok(())
    }

    /// The keys of a Hub outside the cluster (stage 6, §10.1, C83): the
    /// files only with `api_server`, both required with it, under the keys
    /// directory.
    fn validate_kubernetes_api(backend: &BackendConfig, key: &str) -> Check {
        Self::validate_kubernetes_route(backend, key)?;
        if let Some(name) = &backend.epoch_floor {
            ensure(
                is_dns_subdomain(name),
                &format!("{key}.epoch_floor"),
                "must be the name of a ConfigMap: lower-case letters, digits, `-` and `.`, \
                 beginning and ending with a letter or digit, at most 253 characters",
            )?;
        }
        if let Some(service) = &backend.name_service {
            ensure(
                backend.api_outside(),
                &format!("{key}.name_service"),
                "is only for a Hub outside the cluster (`api_server` or `api_kubeconfig`): a Hub \
                 inside reads the name service from its own pod's `resolv.conf`; remove it",
            )?;
            rule(
                &format!("{key}.name_service"),
                parse_name_service(service).map(drop),
            )?;
        }
        if let Some(kubeconfig) = &backend.api_kubeconfig {
            return Self::validate_kubernetes_kubeconfig(backend, key, kubeconfig);
        }
        ensure(
            backend.api_context.is_none(),
            &format!("{key}.api_context"),
            "is only with `api_kubeconfig`, whose context it names; remove it, or set `api_kubeconfig`",
        )?;
        let files = [
            ("api_ca_file", backend.api_ca_file.as_deref()),
            ("api_token_file", backend.api_token_file.as_deref()),
        ];
        let Some(server) = &backend.api_server else {
            for (field, file) in files {
                ensure(
                    file.is_none(),
                    &format!("{key}.{field}"),
                    "is only for a Hub outside the cluster, which sets `api_server`; remove it, or set `api_server`",
                )?;
            }
            return Ok(());
        };
        rule(
            &format!("{key}.api_server"),
            parse_api_server(server).map(drop),
        )?;
        for (field, file) in files {
            let Some(file) = file else {
                return Err(fail(
                    &format!("{key}.{field}"),
                    "is required with `api_server` (a Hub outside the cluster)".to_owned(),
                ));
            };
            ensure(
                under_keys_dir(file),
                &format!("{key}.{field}"),
                &format!(
                    "`{}` must be a file under the keys directory (`server.keys_dir`), named relative to it and without `..`",
                    file.display()
                ),
            )?;
        }
        Ok(())
    }

    /// How a Hub outside reaches the agents (stage 6, C85, C87, piece
    /// 6.4-E): the keys are for a Hub outside only; `relay` needs the
    /// relay's address and `direct` and the address do not go together.
    fn validate_kubernetes_route(backend: &BackendConfig, key: &str) -> Check {
        let given = [
            ("agent_route", backend.agent_route.is_some()),
            ("relay_address", backend.relay_address.is_some()),
            (
                "relay_connect_timeout",
                backend.relay_connect_timeout.is_some(),
            ),
        ];
        for (field, set) in given {
            ensure(
                !set || backend.api_outside(),
                &format!("{key}.{field}"),
                "is only for a Hub outside the cluster (`api_server` or `api_kubeconfig`): a Hub \
                 inside dials the pods' addresses itself; remove it",
            )?;
        }
        let route = backend.kubernetes_agent_route();
        if route == AgentRoute::Relay {
            let Some(address) = &backend.relay_address else {
                let why = if backend.agent_route.is_some() {
                    "is required with `agent_route = \"relay\"`: the relay's exposed address, \
                     `<address>:<port>`"
                } else {
                    "is required: the way of a Hub outside to the agents is now the relay by \
                     default (set `relay_address`, the relay's exposed address, \
                     `<address>:<port>`); `agent_route = \"direct\"` keeps the earlier way, \
                     the pods' own addresses"
                };
                return Err(fail(&format!("{key}.relay_address"), why.to_owned()));
            };
            rule(
                &format!("{key}.relay_address"),
                parse_relay_address(address).map(drop),
            )?;
        } else {
            ensure(
                backend.relay_address.is_none(),
                &format!("{key}.relay_address"),
                "is only with `agent_route = \"relay\"`; remove it, or set the route",
            )?;
            ensure(
                backend.relay_connect_timeout.is_none(),
                &format!("{key}.relay_connect_timeout"),
                "is only with `agent_route = \"relay\"`; remove it, or set the route",
            )?;
        }
        if let Some(wait) = backend.relay_connect_timeout {
            ensure(
                wait.as_millis() > 0 && wait <= KUBERNETES_RELAY_CONNECT_TIMEOUT_MAX,
                &format!("{key}.relay_connect_timeout"),
                "must be more than 0 and at most 120s",
            )?;
        }
        Ok(())
    }

    /// A Hub outside the cluster by a kubeconfig (stage 6, C98, piece
    /// 6.4-I): the file under the keys directory, the three keys of the
    /// token file not beside it, and a context that is a name.
    fn validate_kubernetes_kubeconfig(backend: &BackendConfig, key: &str, file: &Path) -> Check {
        for (field, given) in [
            ("api_server", backend.api_server.is_some()),
            ("api_ca_file", backend.api_ca_file.is_some()),
            ("api_token_file", backend.api_token_file.is_some()),
        ] {
            ensure(
                !given,
                &format!("{key}.{field}"),
                "is not taken with `api_kubeconfig`, which names the server, its authority and the credential: use one or the other",
            )?;
        }
        ensure(
            under_keys_dir(file),
            &format!("{key}.api_kubeconfig"),
            &format!(
                "`{}` must be a file under the keys directory (`server.keys_dir`), named relative to it and without `..`",
                file.display()
            ),
        )?;
        if let Some(context) = &backend.api_context {
            ensure(
                !context.trim().is_empty() && !context.chars().any(char::is_control),
                &format!("{key}.api_context"),
                "must name a context of the kubeconfig: not empty, and without control characters",
            )?;
        }
        Ok(())
    }

    /// The `[[backends]]` entries of kind `kubernetes`, in file order.
    pub fn kubernetes_entries(&self) -> Vec<&BackendConfig> {
        self.backends
            .iter()
            .filter(|b| b.kind == BackendKind::Kubernetes)
            .collect()
    }

    /// Whether this Hub runs outside the cluster of its `kubernetes`
    /// entries (stage 6, §10, C82): one of them names `api_server` or
    /// `api_kubeconfig` (the check above makes it all of them).
    pub fn kubernetes_outside(&self) -> bool {
        self.backends
            .iter()
            .any(|b| b.kind == BackendKind::Kubernetes && b.api_outside())
    }

    /// The `podman` entries (stage 4.3, C76, C81, C87, C100, C116(3)): at
    /// most one, with its settings, an image, and limits whose containers
    /// fit what the Hub can list.
    fn validate_podman(&self) -> Check {
        for backend in &self.backends {
            ensure(
                backend.podman.is_none() || backend.kind == BackendKind::Podman,
                &format!("backends[{}].podman", backend.name),
                &format!(
                    "is only for a backend of kind `podman`, and this one is of kind `{}`; remove it",
                    backend.kind
                ),
            )?;
        }
        let podman: Vec<&BackendConfig> = self
            .backends
            .iter()
            .filter(|b| b.kind == BackendKind::Podman)
            .collect();
        // One runtime user, one socket and one set of containers per
        // host: a second entry would see the first one's containers (C81).
        ensure(
            podman.len() <= 1,
            "backends",
            &format!(
                "at most one backend may be of kind `podman`; {} are. Merge them into one entry",
                podman.len()
            ),
        )?;
        let Some(entry) = podman.first() else {
            return Ok(());
        };
        let settings = entry.podman_settings().unwrap_or_default();
        let key = format!("backends[{}].podman", entry.name);
        // The set-up's own rules, by the same functions (C125(3)).
        rule(
            &format!("{key}.socket"),
            crate::podman::check_socket(&settings.socket),
        )?;
        rule(
            &format!("{key}.runtime_user"),
            crate::podman::check_runtime_user(&settings.runtime_user),
        )?;
        rule(
            "server",
            crate::podman::check_apart_as_written(
                &[
                    self.server.data_dir.as_path(),
                    self.server.keys_dir.as_path(),
                    Path::new(crate::paths::DEFAULT_RUN_DIR),
                ],
                &settings.socket,
            ),
        )?;
        ensure(
            settings.api_timeout.as_millis() >= 1000
                && settings.api_timeout.as_millis() <= 10 * 60 * 1000,
            &format!("{key}.api_timeout"),
            "must be from 1s to 10m",
        )?;
        if let Some(version) = &settings.accept_version {
            rule(
                &format!("{key}.accept_version"),
                crate::podman::check_accept_version(version),
            )?;
        }
        for (field, (first, last), most) in [
            ("space_uids", settings.space_uids, PODMAN_MAX_SPACE_UIDS),
            ("build_uids", settings.build_uids, PODMAN_MAX_BUILD_UIDS),
        ] {
            let field = format!("{key}.{field}");
            rule(&field, crate::podman::check_uid_range(first, last))?;
            ensure(
                last - first < most,
                &field,
                &format!(
                    "[{first}, {last}] holds {} ids, and at most {most} are allowed: the set-up sizes the kind's runtime tree (a tmpfs) for that many. Make the range smaller",
                    u64::from(last - first) + 1
                ),
            )?;
        }
        let (spaces, builds) = (settings.space_uids, settings.build_uids);
        ensure(
            spaces.1 < builds.0 || builds.1 < spaces.0,
            &key,
            &format!(
                "space_uids [{}, {}] and build_uids [{}, {}] overlap; a build would run under a space's id. Give them ranges apart",
                spaces.0, spaces.1, builds.0, builds.1
            ),
        )?;
        if let Some([first, last]) = settings.volume_gids {
            rule(
                &format!("{key}.volume_gids"),
                crate::podman::check_volume_gids((first, last), spaces, builds),
            )?;
        }
        ensure(
            builds.1 - builds.0 + 1 >= self.builds.concurrent,
            &format!("{key}.build_uids"),
            &format!(
                "[{}, {}] holds {} ids, fewer than builds.concurrent ({}): each build that runs needs an id of its own",
                builds.0,
                builds.1,
                builds.1 - builds.0 + 1,
                self.builds.concurrent
            ),
        )?;
        ensure(
            !self.images.is_empty(),
            "images",
            &format!(
                "the backend `{}` of kind `podman` runs content in images: add at least one [[images]] entry with `name` and `reference`",
                entry.name
            ),
        )?;
        // C116(3): every container the Hub may have under the entry must
        // fit in one `list`.
        let running = u64::from(self.limits.host_instances)
            + u64::from(self.limits.concurrent_runs)
            + u64::from(self.builds.concurrent);
        let total = 2 * running + u64::from(PODMAN_OTHER_CONTAINERS);
        ensure(
            total <= u64::from(PODMAN_MAX_CONTAINERS),
            &key,
            &format!(
                "the backend may have 2 × (limits.host_instances {} + limits.concurrent_runs {} + builds.concurrent {}) + {PODMAN_OTHER_CONTAINERS} = {total} containers: each instance, run and build, as many again that a failed clean-up may leave until housekeeping removes them, and {PODMAN_OTHER_CONTAINERS} for maintenance, probes and self-tests. That is more than {PODMAN_MAX_CONTAINERS}, the most the Hub can list from Podman. Lower limits.host_instances, limits.concurrent_runs or builds.concurrent",
                self.limits.host_instances, self.limits.concurrent_runs, self.builds.concurrent
            ),
        )
    }

    fn validate_safeguards(&self) -> Check {
        let local =
            is_loopback_host(&self.server.hub_host) && self.server.listen.ip().is_loopback();
        ensure(
            !self.safeguards.allow_unprotected || local,
            "safeguards.allow_unprotected",
            "gives every publisher every external token, and is accepted only on this machine: set server.hub_host = \"localhost\" and a loopback address in server.listen, or remove it",
        )
    }

    fn validate_database(&self) -> Check {
        let d = &self.database;
        if d.is_sqlite() {
            // A configuration built in code: the keys `parse` refuses.
            let sqlite = DatabaseConfig::default();
            let differs = [
                ("host", d.host != sqlite.host),
                ("port", d.port != sqlite.port),
                ("name", d.name != sqlite.name),
                ("user", d.user != sqlite.user),
                ("schema", d.schema != sqlite.schema),
                ("password_file", d.password_file.is_some()),
                ("tls", d.tls != sqlite.tls),
                ("tls_ca_file", d.tls_ca_file.is_some()),
                ("tls_client_cert", d.tls_client_cert.is_some()),
                ("tls_client_key", d.tls_client_key.is_some()),
                ("pool_size", d.pool_size != sqlite.pool_size),
                (
                    "connect_timeout",
                    d.connect_timeout != sqlite.connect_timeout,
                ),
                (
                    "statement_timeout",
                    d.statement_timeout != sqlite.statement_timeout,
                ),
                ("lock_timeout", d.lock_timeout != sqlite.lock_timeout),
            ];
            if let Some((key, _)) = differs.iter().find(|(_, differs)| *differs) {
                return Err(fail(
                    &format!("database.{key}"),
                    "is used only with database.kind = \"postgres\"; set database.kind = \"postgres\", or remove the key",
                ));
            }
            return Ok(());
        }
        let Some(host) = d.host.as_deref() else {
            return Err(fail(
                "database.host",
                "is required with database.kind = \"postgres\": the server's host name or address, or the directory of its Unix socket",
            ));
        };
        let socket = host.starts_with('/');
        ensure(
            !host.is_empty()
                && host.len() <= 253
                && !host.chars().any(|c| c.is_control() || c.is_whitespace()),
            "database.host",
            "must be a host name, an address, or the absolute path of a Unix socket directory",
        )?;
        ensure(
            d.port != 0,
            "database.port",
            "must be a port from 1 to 65535",
        )?;
        ensure(
            is_database_name(&d.name),
            "database.name",
            "must be the database's name: 1 to 63 bytes, without control characters",
        )?;
        ensure(
            is_database_name(&d.user),
            "database.user",
            "must be the role's name: 1 to 63 bytes, without control characters",
        )?;
        for (key, value) in [
            ("database.host", host),
            ("database.name", d.name.as_str()),
            ("database.user", d.user.as_str()),
        ] {
            ensure(!holds_connection_text(value), key, NOT_A_URL)?;
        }
        ensure(
            is_schema_name(&d.schema),
            "database.schema",
            "must be a schema's name of lower-case letters, digits and `_`, starting with a letter or `_`, at most 63 bytes",
        )?;
        ensure(
            d.tls != DatabaseTls::Disable || socket,
            "database.tls",
            "may be \"disable\" only when database.host is a Unix socket directory (an absolute path); over the network the connection must be protected: use \"verify-full\"",
        )?;
        for (key, path) in [
            ("database.password_file", &d.password_file),
            ("database.tls_ca_file", &d.tls_ca_file),
            ("database.tls_client_cert", &d.tls_client_cert),
            ("database.tls_client_key", &d.tls_client_key),
        ] {
            if let Some(path) = path {
                absolute(key, path)?;
            }
        }
        match (&d.tls_client_cert, &d.tls_client_key) {
            (Some(_), None) => {
                return Err(fail(
                    "database.tls_client_key",
                    "is missing; give database.tls_client_cert and database.tls_client_key together, or neither",
                ));
            }
            (None, Some(_)) => {
                return Err(fail(
                    "database.tls_client_cert",
                    "is missing; give database.tls_client_cert and database.tls_client_key together, or neither",
                ));
            }
            _ => {}
        }
        ensure(
            (3..=1000).contains(&d.pool_size),
            "database.pool_size",
            "must be from 3 to 1000: one connection for the Hub's lease, one at least for \
             background work, and one at least for requests",
        )?;
        for (key, value) in [
            ("database.connect_timeout", d.connect_timeout),
            ("database.statement_timeout", d.statement_timeout),
            ("database.lock_timeout", d.lock_timeout),
        ] {
            ensure(
                value.as_millis() >= 1000 && value.as_millis() <= 3_600_000,
                key,
                "must be from 1s to 1h",
            )?;
        }
        Ok(())
    }

    /// The entry of the backend named `name`.
    pub fn backend(&self, name: &str) -> Option<&BackendConfig> {
        self.backends.iter().find(|b| b.name == name)
    }

    /// The credential files the configuration names, each with its key:
    /// what content on an unprotected backend could read, as C50 lists
    /// them. `server.keys_dir` is not one: every Hub has it, and it seals
    /// only what the store holds, which C50 counts on its own.
    pub fn credential_files(&self) -> Vec<(&'static str, PathBuf)> {
        let mut files = Vec::new();
        if let Some(path) = &self.server.tls_key {
            files.push(("server.tls_key", path.clone()));
        }
        if let Some(path) = &self.content.tls_key {
            files.push(("content.tls_key", path.clone()));
        }
        for files_of in &self.content.certificates {
            files.push(("content.certificates.key", files_of.key.clone()));
        }
        if let Some(path) = &self.email.password_file {
            files.push(("email.password_file", path.clone()));
        }
        for provider in &self.auth.providers {
            if let Some(path) = &provider.client_secret_file {
                files.push(("auth.providers.client_secret_file", path.clone()));
            }
        }
        if let Some(path) = &self.database.password_file {
            files.push(("database.password_file", path.clone()));
        }
        if let Some(path) = &self.database.tls_client_key {
            files.push(("database.tls_client_key", path.clone()));
        }
        files
    }

    /// The backend of a space that names none.
    pub fn default_backend(&self) -> &BackendConfig {
        self.backends
            .iter()
            .find(|b| b.default)
            .or_else(|| self.backends.first())
            .unwrap_or(&FALLBACK_BACKEND)
    }

    /// The protections a backend must have: its `require`; without it,
    /// `isolation.require` for `systemd`, [`KUBERNETES_REQUIRE`] for
    /// `kubernetes`, and none for any other kind.
    pub fn required_protections(&self, backend: &BackendConfig) -> Vec<Protection> {
        match &backend.require {
            Some(require) => require.clone(),
            None if backend.kind == BackendKind::Systemd => self.isolation.require.clone(),
            None if backend.kind == BackendKind::Kubernetes => KUBERNETES_REQUIRE.to_vec(),
            None => Vec::new(),
        }
    }

    /// What an operator is warned about at start and in `admin status`.
    pub fn warnings(&self) -> Vec<String> {
        let mut warnings = Vec::new();
        if !self.integrations.testing.is_empty() {
            warnings.push(
                "[integrations.testing] is set: NOT FOR PRODUCTION. The `github` template calls the addresses given there instead of GitHub."
                    .to_owned(),
            );
        }
        if self.content.mode == ContentMode::SameOrigin {
            warnings.push(
                "content.mode is \"same-origin\": NOT FOR PRODUCTION. Every space is served on the Hub's own host under /s/<space>/, so the page of any space runs in the same browser origin as the Hub's sign-in pages and as every other space. A hostile application can read other spaces as the viewer who opens it, and can drive the sign-in pages. Use it on a development machine only, where every publisher is trusted; in production use \"subdomain\"."
                    .to_owned(),
            );
        }
        if self.content.mode == ContentMode::Host {
            warnings.push(
                "content.mode is \"host\": spaces are NOT protected from each other in the browser. Every space is served on the one content host, so the page of any space can read and change, as the viewer who opens it, every other space that viewer may open, and can set cookies for the whole host. Use it only where every publisher is trusted with every other publisher's viewers; otherwise use \"subdomain\". The Hub's own host stays a separate origin."
                    .to_owned(),
            );
        }
        if self.elixir.migrate_timeout > self.limits.run_timeout {
            warnings.push(format!(
                "elixir.migrate_timeout is {}, and limits.run_timeout is {}: no run may take longer than limits.run_timeout, so a migration is ended after {}. Raise limits.run_timeout, or lower elixir.migrate_timeout.",
                self.elixir.migrate_timeout, self.limits.run_timeout, self.limits.run_timeout
            ));
        }
        if self.safeguards.allow_unprotected {
            warnings.push(
                "[safeguards] allow_unprotected is set: NOT FOR PRODUCTION. The safeguards of a backend whose content runs as the Hub's user are lifted: every publisher gets every external token, and secrets, integrations and connections are stored where any content can read them. Remove it before anything of value is stored."
                    .to_owned(),
            );
        }
        if self.server.allow_insecure_cookies {
            warnings.push(
                "server.allow_insecure_cookies is true: cookies are set over plain HTTP. For development only."
                    .to_owned(),
            );
        }
        if let Some(parent) = self.shared_parent_domain() {
            warnings.push(format!(
                "server.hub_host and the host of spaces are both under `{parent}`: unless `{parent}` is a public suffix, a space can set a cookie for `{parent}` that browsers also send to the Hub, and browsers treat spaces and the Hub as one site. Serve spaces under another registered domain, for example \"hub.example.com\" with \"example-apps.com\"."
            ));
        }
        if let CustomDomains::Suffixes(suffixes) = &self.content.custom_domains {
            let hub = &self.server.hub_host;
            for suffix in suffixes {
                if crate::domain::is_under(hub, suffix) {
                    warnings.push(format!(
                        "content.custom_domains lists `{suffix}`, which is also the suffix of server.hub_host `{hub}`. A page at a name an owner attaches under it can set cookies for `{suffix}`, which browsers also send to the Hub and to other sites there, and the Hub cannot prevent that. List a suffix that is used for nothing else, such as \"apps.example.com\", or better a separate registered domain."
                    ));
                }
                let content = match self.content.mode {
                    ContentMode::Subdomain => self
                        .content
                        .domain
                        .as_deref()
                        .map(|d| ("content.domain", d)),
                    ContentMode::Host => self.content.host.as_deref().map(|h| ("content.host", h)),
                    ContentMode::SameOrigin => None,
                };
                if let Some((key, content)) = content
                    && crate::domain::is_under(content, suffix)
                {
                    warnings.push(format!(
                        "content.custom_domains lists `{suffix}`, which is also the suffix of {key} `{content}`. A page at a name an owner attaches under it can set cookies for `{suffix}`, which browsers also send to every space, and the Hub cannot prevent that. List a suffix that is used for nothing else, such as \"apps.example.com\", or better a separate registered domain."
                    ));
                }
            }
        }
        warnings.extend(self.dashboard.warnings(self));
        if let Some(warning) = self.limits.upload_pace_warning() {
            warnings.push(warning);
        }
        for provider in &self.auth.providers {
            let urls = [
                provider.issuer.as_deref(),
                provider.authorize_url.as_deref(),
                provider.token_url.as_deref(),
                provider.userinfo_url.as_deref(),
            ];
            if urls.into_iter().flatten().any(is_loopback_http_url) {
                warnings.push(format!(
                    "auth provider `{}` is reached over plain HTTP on this machine. For development only.",
                    provider.id
                ));
            }
            if provider.kind == ProviderKind::Saml
                && let Some(subject) = provider.subject.as_deref()
                && subject != SAML_NAME_ID
                && is_changeable_attribute(subject)
            {
                warnings.push(format!(
                    "auth provider `{}` takes the subject from the attribute `{subject}`, which can change or be given to another person; the account would then pass to them. Use the persistent name id or the provider's fixed object id.",
                    provider.id
                ));
            }
            if provider.create_accounts == CreateAccounts::Always {
                warnings.push(format!(
                    "auth provider `{}` has create_accounts = \"always\": everyone the provider lets sign in gets an account.",
                    provider.id
                ));
            }
        }
        for backend in &self.backends {
            if backend.kind.testing_only() {
                warnings.push(format!(
                    "backend `{}` is of kind `process`: content runs as the Hub's own user with no protection. For testing only.",
                    backend.name
                ));
                continue;
            }
            if backend.kind != BackendKind::Systemd {
                continue;
            }
            let required = self.required_protections(backend);
            let missing: Vec<&str> = Protection::ALL
                .iter()
                .filter(|p| !required.contains(p))
                .map(|p| p.as_str())
                .collect();
            if !missing.is_empty() {
                let key = match backend.require {
                    Some(_) => format!("backends[{}].require", backend.name),
                    None => "isolation.require".to_owned(),
                };
                warnings.push(format!(
                    "{key} does not list {}: content may run without it.",
                    missing.join(", ")
                ));
            }
        }
        warnings
    }

    /// The domain of two labels that the Hub's host and the content domain
    /// both end in, if there is one. A plain test and no list of public
    /// suffixes: `example.co.uk` and `other.co.uk` are named too, so this
    /// only warns.
    fn shared_parent_domain(&self) -> Option<String> {
        fn last_two(name: &str) -> Option<&str> {
            let (rest, _tld) = name.rsplit_once('.')?;
            let start = rest.rfind('.').map_or(0, |dot| dot + 1);
            Some(&name[start..])
        }
        let content = match self.content.mode {
            ContentMode::Subdomain => self.content.domain.as_deref()?,
            ContentMode::Host => self.content.host.as_deref()?,
            ContentMode::SameOrigin => return None,
        };
        let hub = last_two(&self.server.hub_host)?;
        let content = last_two(content)?;
        (hub == content).then(|| hub.to_owned())
    }

    /// The most a space may ask for, as the settings rules take it.
    pub fn operator_limits(&self) -> OperatorLimits {
        OperatorLimits {
            max_instances: self.limits.max_instances,
            slots_per_instance: self.limits.slots_per_instance,
            cpu: self.limits.cpu,
            memory: self.limits.memory,
            pids: self.limits.pids,
            allow_launch_override: self.limits.allow_launch_override,
            run_timeout: self.limits.run_timeout,
            schedule_firings_per_day: self.limits.schedule_firings_per_day,
        }
    }

    /// What a space gets where it sets nothing, as the settings rules take
    /// it.
    pub fn server_defaults(&self) -> ServerDefaults {
        ServerDefaults {
            cpu: self.defaults.resources.cpu,
            memory: self.defaults.resources.memory,
            pids: self.defaults.resources.pids,
            network: self.defaults.resources.network,
            nodes: self.defaults.capacity.nodes,
        }
    }
}

// Only reached for a configuration built in code with no backend at all,
// which `validate` refuses.
static FALLBACK_BACKEND: BackendConfig = BackendConfig {
    name: String::new(),
    kind: BackendKind::Systemd,
    default: true,
    publishers: Vec::new(),
    require: None,
    max_instances: None,
    max_memory: None,
    podman: None,
    namespace: None,
    volume_claim: None,
    agent_image: None,
    architecture: None,
    space_uids: None,
    build_uids: None,
    image_pull_secrets: Vec::new(),
    pod_template_file: None,
    start_timeout_floor: None,
    apparmor_profile: None,
    agent_cpu_limit: None,
    api_server: None,
    api_ca_file: None,
    api_token_file: None,
    api_kubeconfig: None,
    api_context: None,
    name_service: None,
    epoch_floor: None,
    agent_route: None,
    relay_address: None,
    relay_connect_timeout: None,
};

impl From<&HubConfig> for OperatorLimits {
    fn from(config: &HubConfig) -> Self {
        config.operator_limits()
    }
}

impl From<&HubConfig> for ServerDefaults {
    fn from(config: &HubConfig) -> Self {
        config.server_defaults()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MINIMAL: &str = r#"
[server]
hub_host = "hub.example.com"

[content]
mode = "subdomain"
domain = "example-apps.com"

[[interpreters.python]]
version = "3.12"
path = "/usr/bin/python3.12"
"#;

    /// The minimal file with one line added to a table, or text appended.
    fn with(table: &str, line: &str) -> String {
        let header = format!("[{table}]\n");
        if MINIMAL.contains(&header) {
            MINIMAL.replacen(&header, &format!("{header}{line}\n"), 1)
        } else {
            format!("{MINIMAL}\n{header}{line}\n")
        }
    }

    fn error_of(text: &str) -> String {
        HubConfig::parse(text).unwrap_err().message
    }

    #[track_caller]
    fn refused(text: &str, key: &str, part: &str) {
        let message = error_of(text);
        assert!(
            message.contains(key) && message.contains(part),
            "expected `{key}` and `{part}` in: {message}"
        );
    }

    fn expected_defaults() -> HubConfig {
        let mut want = HubConfig::default();
        want.server.hub_host = "hub.example.com".into();
        want.content.domain = Some("example-apps.com".into());
        want.interpreters.python = vec![Interpreter {
            version: "3.12".into(),
            path: "/usr/bin/python3.12".into(),
        }];
        want
    }

    /// The example with its commented provider blocks enabled.
    fn example_with_providers() -> String {
        EXAMPLE
            .lines()
            .map(|line| line.strip_prefix("#   ").unwrap_or(line))
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn the_provider_blocks_of_the_example_are_valid_when_enabled() {
        let config = HubConfig::parse(&example_with_providers()).unwrap();
        assert_eq!(config.auth.local, LocalSignIn::All);
        assert_eq!(config.auth.session_max, Duration::from_secs(7 * 24 * 3600));
        let [corp, code, idp, host] = &config.auth.providers[..] else {
            panic!("four providers: {:?}", config.auth.providers);
        };
        assert_eq!(idp.kind, ProviderKind::Saml);
        assert!(idp.subject_is_name_id());
        assert_eq!(
            idp.idp_metadata_file.as_deref(),
            Some(Path::new("/etc/openseat/saml/idp.xml"))
        );
        assert_eq!(idp.groups_attribute.as_deref(), Some("groups"));
        assert_eq!(host.kind, ProviderKind::Pam);
        assert_eq!(host.failure_budget(), DEFAULT_FAILURE_BUDGET);
        assert_eq!(corp.id, "corp");
        assert_eq!(corp.kind, ProviderKind::Oidc);
        assert_eq!(corp.subject_claim(), "sub");
        assert_eq!(corp.recorded_issuer(), "https://login.example.com");
        assert_eq!(corp.create_accounts, CreateAccounts::Never);
        assert_eq!(corp.default_role, "viewer");
        assert_eq!(corp.group_map["data-team"], "data");
        assert_eq!(code.kind, ProviderKind::Oauth2);
        assert_eq!(code.subject_claim(), "id");
        assert_eq!(
            code.recorded_issuer(),
            "https://code.example.com/login/oauth/access_token https://code.example.com/api/user"
        );
        // Either address of an `oauth2` provider changed is another provider.
        let mut moved = code.clone();
        moved.userinfo_url = Some("https://evil.example/api/user".to_owned());
        assert_ne!(moved.recorded_issuer(), code.recorded_issuer());
        let mut moved = code.clone();
        moved.token_url = Some("https://evil.example/token".to_owned());
        assert_ne!(moved.recorded_issuer(), code.recorded_issuer());
        // What the example spells out for `corp` are the defaults.
        let minimal = HubConfig::parse(&with_provider(
            "id = \"corp\"\nname = \"Example Corp\"\ntype = \"oidc\"\n\
             issuer = \"https://login.example.com\"\nclient_id = \"openseat\"\n\
             client_secret_file = \"/etc/openseat/provider-corp.secret\"\n",
        ))
        .unwrap();
        let mut spelled = corp.clone();
        spelled.subject_claim = None;
        spelled.group_map.clear();
        assert_eq!(minimal.auth.providers, [spelled]);
        assert!(config.warnings().is_empty(), "{:?}", config.warnings());
    }

    fn with_provider(provider: &str) -> String {
        format!("{}\n[[auth.providers]]\n{provider}", minimal())
    }

    fn minimal() -> &'static str {
        "[server]\nhub_host = \"hub.example.com\"\n[content]\nmode = \"subdomain\"\n\
         domain = \"example-apps.com\"\n[[interpreters.python]]\nversion = \"3.12\"\n\
         path = \"/usr/bin/python3.12\"\n"
    }

    const OIDC: &str = "id = \"corp\"\nname = \"Corp\"\ntype = \"oidc\"\n\
        issuer = \"https://login.example.com\"\nclient_id = \"openseat\"\n\
        client_secret_file = \"/etc/openseat/corp.secret\"\n";
    const OAUTH2: &str = "id = \"code\"\nname = \"Code\"\ntype = \"oauth2\"\n\
        authorize_url = \"https://code.example.com/authorize\"\n\
        token_url = \"https://code.example.com/token\"\n\
        userinfo_url = \"https://code.example.com/user\"\nclient_id = \"openseat\"\n\
        client_secret_file = \"/etc/openseat/code.secret\"\nscopes = [\"read:user\"]\n";

    fn provider_error(provider: &str) -> String {
        HubConfig::parse(&with_provider(provider))
            .expect_err("the provider is refused")
            .message
    }

    #[test]
    fn an_oauth2_provider_may_not_create_every_account_and_must_name_a_fixed_subject() {
        let ok = format!("{OAUTH2}subject_claim = \"id\"\n");
        HubConfig::parse(&with_provider(&ok)).unwrap();
        let listed = format!("{ok}create_accounts = [\"staff\"]\n");
        let config = HubConfig::parse(&with_provider(&listed)).unwrap();
        assert_eq!(
            config.auth.providers[0].create_accounts,
            CreateAccounts::Groups(vec!["staff".into()])
        );

        let always = provider_error(&format!("{ok}create_accounts = \"always\"\n"));
        assert!(
            always.starts_with("auth.providers[code].create_accounts: \"always\" is not allowed"),
            "{always}"
        );
        let missing = provider_error(OAUTH2);
        assert!(
            missing.starts_with("auth.providers[code].subject_claim: is required"),
            "{missing}"
        );
        // A login name or an email address can pass to another person.
        for claim in ["login", "email", "preferred_username", "Username"] {
            let err = provider_error(&format!("{OAUTH2}subject_claim = \"{claim}\"\n"));
            assert!(
                err.contains("can change or be given to another person"),
                "{err}"
            );
        }
        let err = provider_error(&format!("{OIDC}subject_claim = \"email\"\n"));
        assert!(err.contains("auth.providers[corp].subject_claim"), "{err}");
        // An oidc provider may create every account; the Hub warns.
        let config = HubConfig::parse(&with_provider(&format!(
            "{OIDC}create_accounts = \"always\"\n"
        )))
        .unwrap();
        assert!(config.warnings()[0].contains("create_accounts = \"always\""));
        let err = provider_error(&format!("{OIDC}create_accounts = \"sometimes\"\n"));
        assert!(err.contains("create_accounts"), "{err}");
        let err = provider_error(&format!("{OIDC}default_role = \"admin\"\n"));
        assert!(
            err.contains("default_role") || err.contains("admin"),
            "{err}"
        );
    }

    #[test]
    fn a_default_role_names_any_server_role_but_admin() {
        for name in ["viewer", "publisher", "log-auditors"] {
            let config = HubConfig::parse(&with_provider(&format!(
                "{OIDC}default_role = \"{name}\"\n"
            )))
            .unwrap();
            assert_eq!(config.auth.providers[0].default_role, name);
        }
        for name in ["admin", "Bad", "has space", "collaborator", ""] {
            let err = provider_error(&format!("{OIDC}default_role = \"{name}\"\n"));
            assert!(
                err.contains("auth.providers[corp].default_role"),
                "{name}: {err}"
            );
        }
        // `admin` is refused for its own reason, not as a reserved name.
        let err = provider_error(&format!("{OIDC}default_role = \"admin\"\n"));
        assert!(
            err.contains("created account: `admin` cannot be the role of a created account"),
            "{err}"
        );
        // Left out, it is `viewer`, and it is written as before.
        let config = HubConfig::parse(&with_provider(OIDC)).unwrap();
        assert_eq!(config.auth.providers[0].default_role, "viewer");
    }

    #[test]
    fn a_provider_s_keys_are_checked_and_the_message_names_the_key() {
        for (provider, expected) in [
            (
                OIDC.replace("id = \"corp\"", "id = \"Corp\""),
                "auth.providers.id: `Corp` cannot be a provider id",
            ),
            (
                OIDC.replace("id = \"corp\"", "id = \"local\""),
                "auth.providers.id: `local` is the name of the Hub's own passwords",
            ),
            (
                OIDC.replace("https://login.example.com", "http://login.example.com"),
                "auth.providers[corp].issuer: must be an https URL",
            ),
            (
                OIDC.replace(
                    "https://login.example.com",
                    "https://login.example.com/?x=1",
                ),
                "auth.providers[corp].issuer: must not have a query",
            ),
            (
                OIDC.replace("issuer = \"https://login.example.com\"\n", ""),
                "auth.providers[corp].issuer: is required for a provider of type \"oidc\"",
            ),
            (
                format!("{OIDC}token_url = \"https://login.example.com/token\"\n"),
                "auth.providers[corp].token_url: is not used by a provider of type \"oidc\"",
            ),
            (
                format!("{OIDC}scopes = [\"profile\"]\n"),
                "auth.providers[corp].scopes: must include \"openid\"",
            ),
            (
                OIDC.replace("/etc/openseat/corp.secret", "corp.secret"),
                "auth.providers[corp].client_secret_file: `corp.secret` must be an absolute path",
            ),
            (
                OIDC.replace("client_id = \"openseat\"", "client_id = \"\""),
                "auth.providers[corp].client_id: is required",
            ),
            (
                format!("{OIDC}[auth.providers.group_map]\n\"staff\" = \"not a name\"\n"),
                "auth.providers[corp].group_map: `not a name` cannot be a Hub group name",
            ),
            (
                format!("{OIDC}client_secret = \"in the file\"\n"),
                "unknown field `client_secret`",
            ),
        ] {
            let err = provider_error(&provider);
            assert!(err.contains(expected), "{expected}\n got: {err}");
        }
        // The secret itself is never a key of the file.
        // Two providers need two ids, and a Hub group has one source.
        let twice = format!("{}\n[[auth.providers]]\n{OIDC}", with_provider(OIDC));
        let err = HubConfig::parse(&twice).unwrap_err().message;
        assert!(err.contains("the id `corp` is used twice"), "{err}");
        let shared = format!(
            "{}[auth.providers.group_map]\n\"a\" = \"data\"\n\n[[auth.providers]]\n{OAUTH2}\
             subject_claim = \"id\"\n[auth.providers.group_map]\n\"b\" = \"data\"\n",
            with_provider(OIDC)
        );
        let err = HubConfig::parse(&shared).unwrap_err().message;
        assert!(
            err.contains("the Hub group `data` is also mapped by provider `corp`"),
            "{err}"
        );
    }

    const SAML: &str = "id = \"idp\"\nname = \"Single sign-on\"\ntype = \"saml\"\n\
        idp_metadata_file = \"/etc/openseat/saml/idp.xml\"\n";

    #[test]
    fn a_saml_provider_takes_its_own_keys_and_no_others() {
        let config = HubConfig::parse(&with_provider(&format!(
            "{SAML}subject = \"oid\"\nusername_attribute = \"user\"\n\
             email_attribute = \"mail\"\ndisplay_name_attribute = \"cn\"\n\
             groups_attribute = \"memberOf\"\ntrust_email = true\n\
             create_accounts = \"always\"\n"
        )))
        .unwrap();
        let idp = &config.auth.providers[0];
        assert_eq!(idp.kind, ProviderKind::Saml);
        assert_eq!(idp.subject.as_deref(), Some("oid"));
        assert!(!idp.subject_is_name_id());
        assert!(idp.trust_email);
        assert_eq!(idp.client_id, None);
        assert_eq!(idp.recorded_issuer(), "");
        let minimal = HubConfig::parse(&with_provider(SAML)).unwrap();
        assert!(minimal.auth.providers[0].subject_is_name_id());
        assert!(!minimal.auth.providers[0].trust_email);

        // The keys of OAuth are refused, those with a default too.
        for line in [
            "client_id = \"x\"",
            "client_secret_file = \"/etc/x\"",
            "issuer = \"https://login.example.com\"",
            "scopes = [\"openid\"]",
            "subject_claim = \"sub\"",
            "username_claim = \"preferred_username\"",
            "email_claim = \"email\"",
            "groups_claim = \"groups\"",
        ] {
            let err = provider_error(&format!("{SAML}{line}\n"));
            let key = line.split(' ').next().unwrap();
            assert!(
                err.starts_with(&format!(
                    "auth.providers[idp].{key}: is not used by a provider of type \"saml\""
                )),
                "{line}: {err}"
            );
        }
        // And the keys of SAML for the others.
        for line in [
            "idp_metadata_file = \"/etc/x.xml\"",
            "subject = \"name_id\"",
            "groups_attribute = \"groups\"",
            "trust_email = false",
        ] {
            let err = provider_error(&format!("{OIDC}{line}\n"));
            let key = line.split(' ').next().unwrap();
            assert!(
                err.starts_with(&format!(
                    "auth.providers[corp].{key}: is not used by a provider of type \"oidc\""
                )),
                "{line}: {err}"
            );
        }
        let err = provider_error(
            &SAML.replace("idp_metadata_file = \"/etc/openseat/saml/idp.xml\"\n", ""),
        );
        assert!(
            err.starts_with("auth.providers[idp].idp_metadata_file: is required"),
            "{err}"
        );
        let err = provider_error(&SAML.replace("/etc/openseat/saml/idp.xml", "idp.xml"));
        assert!(err.contains("must be an absolute path"), "{err}");
        let err = provider_error(&format!("{SAML}subject = \"\"\n"));
        assert!(err.starts_with("auth.providers[idp].subject: "), "{err}");
        // Without client_id an OIDC provider is refused as before.
        let err = provider_error(&OIDC.replace("client_id = \"openseat\"\n", ""));
        assert!(
            err.starts_with("auth.providers[corp].client_id: is required"),
            "{err}"
        );
        let err = provider_error(
            &OIDC.replace("client_secret_file = \"/etc/openseat/corp.secret\"\n", ""),
        );
        assert!(
            err.starts_with("auth.providers[corp].client_secret_file: is required"),
            "{err}"
        );
    }

    #[test]
    fn a_saml_provider_needs_an_https_hub() {
        let insecure = format!(
            "{}\n[[auth.providers]]\n{SAML}",
            minimal().replace(
                "hub_host = \"hub.example.com\"\n",
                "hub_host = \"hub.example.com\"\nallow_insecure_cookies = true\n"
            )
        );
        let err = HubConfig::parse(&insecure).unwrap_err().message;
        assert!(
            err.starts_with("auth.providers[idp].type: a provider of type \"saml\" needs"),
            "{err}"
        );
        // Behind a proxy that ends TLS, the public address is https.
        HubConfig::parse(&with_provider(SAML)).unwrap();
    }

    #[test]
    fn a_saml_subject_that_can_pass_to_another_person_is_warned_about() {
        for subject in [
            "http://schemas.xmlsoap.org/ws/2005/05/identity/claims/emailaddress",
            "http://schemas.xmlsoap.org/ws/2005/05/identity/claims/name",
            "urn:oid:0.9.2342.19200300.100.1.3:mail",
            "uid",
            "UPN",
            "displayName",
        ] {
            let config =
                HubConfig::parse(&with_provider(&format!("{SAML}subject = \"{subject}\"\n")))
                    .unwrap();
            assert!(
                config
                    .warnings()
                    .iter()
                    .any(|w| w.contains("can change or be given to another person")),
                "{subject}: {:?}",
                config.warnings()
            );
        }
        for subject in [
            "name_id",
            "http://schemas.microsoft.com/identity/claims/objectidentifier",
        ] {
            let config =
                HubConfig::parse(&with_provider(&format!("{SAML}subject = \"{subject}\"\n")))
                    .unwrap();
            assert!(
                config.warnings().is_empty(),
                "{subject}: {:?}",
                config.warnings()
            );
        }
    }

    #[test]
    fn plain_http_reaches_a_provider_on_this_machine_only_and_is_warned_about() {
        for url in [
            "http://127.0.0.1:5556/dex",
            "http://localhost:5556",
            "http://[::1]:5556/x",
        ] {
            assert!(is_loopback_http_url(url), "{url}");
            let config = HubConfig::parse(&with_provider(
                &OIDC.replace("https://login.example.com", url),
            ))
            .unwrap();
            let warnings = config.warnings();
            assert!(
                warnings
                    .iter()
                    .any(|w| w.contains("plain HTTP on this machine")),
                "{warnings:?}"
            );
        }
        for url in [
            "http://127.0.0.1.example.com/",
            "http://localhost.example.com/",
            "http://10.0.0.1/",
            "https://127.0.0.1/",
        ] {
            assert!(!is_loopback_http_url(url), "{url}");
        }
    }

    #[test]
    fn groups_may_hold_admin_is_off_by_default_and_not_written() {
        let default = HubConfig::default();
        assert!(!default.auth.groups_may_hold_admin);
        let written = toml::to_string(&default).unwrap();
        assert!(!written.contains("groups_may_hold_admin"), "{written}");
        let on = HubConfig::parse(&format!(
            "{}\n[auth]\ngroups_may_hold_admin = true\n",
            minimal()
        ))
        .unwrap();
        assert!(on.auth.groups_may_hold_admin);
        let written = toml::to_string(&on).unwrap();
        assert!(
            written.contains("groups_may_hold_admin = true"),
            "{written}"
        );
        let again = HubConfig::parse(&written).unwrap();
        assert!(again.auth.groups_may_hold_admin);
    }

    #[test]
    fn the_auth_table_takes_two_words_and_a_bounded_session_length() {
        let parse = |auth: &str| HubConfig::parse(&format!("{}\n[auth]\n{auth}\n", minimal()));
        assert_eq!(
            parse("local = \"admin_only\"").unwrap().auth.local,
            LocalSignIn::AdminOnly
        );
        assert!(parse("local = \"nobody\"").is_err());
        assert_eq!(
            parse("session_max = \"12h\"").unwrap().auth.session_max,
            Duration::from_secs(12 * 3600)
        );
        for bad in ["1m", "31d", "0s"] {
            let err = parse(&format!("session_max = \"{bad}\""))
                .unwrap_err()
                .message;
            assert!(
                err.starts_with("auth.session_max: must be between"),
                "{err}"
            );
        }
        let auth = parse("").unwrap().auth;
        assert_eq!(
            auth.token_max_lifetime,
            Duration::from_secs(365 * 24 * 3600)
        );
        assert_eq!(
            parse("token_max_lifetime = \"30d\"")
                .unwrap()
                .auth
                .token_max_lifetime,
            Duration::from_secs(30 * 24 * 3600)
        );
        let err = parse("token_max_lifetime = \"23h\"").unwrap_err().message;
        assert!(
            err.starts_with("auth.token_max_lifetime: must be at least one day"),
            "{err}"
        );
    }

    #[test]
    fn the_connect_extension_is_off_unless_switched_on() {
        let off = HubConfig::parse(minimal()).unwrap();
        assert!(!off.extensions.connect.enabled);
        let on = HubConfig::parse(&format!(
            "{}\n[extensions.connect]\nenabled = true\n",
            minimal()
        ))
        .unwrap();
        assert!(on.extensions.connect.enabled);
        assert!(
            HubConfig::parse(&format!(
                "{}\n[extensions.posit]\nenabled = true\n",
                minimal()
            ))
            .is_err()
        );
    }

    #[test]
    fn notifications_are_off_and_their_hosts_are_host_names() {
        let config = HubConfig::parse(minimal()).unwrap();
        assert!(!config.notifications.enabled);
        assert!(config.notifications.allow_hosts.is_empty());
        assert!(config.notifications.allow_private_hosts.is_empty());
        // Not written out at its defaults, written out when set.
        assert!(
            !toml::to_string(&config)
                .unwrap()
                .contains("[notifications]")
        );
        let on = HubConfig::parse(&format!(
            "{}\n[notifications]\nenabled = true\nallow_hosts = [\"alerts.example.com\"]\n\
             allow_private_hosts = [\"chat.internal\"]\n",
            minimal()
        ))
        .unwrap();
        assert!(on.notifications.enabled);
        assert_eq!(on.notifications.allow_hosts, ["alerts.example.com"]);
        assert_eq!(on.notifications.allow_private_hosts, ["chat.internal"]);
        for key in ["allow_hosts", "allow_private_hosts"] {
            for bad in [
                "https://alerts.example.com",
                "Alerts.example.com",
                "a.example.com:8443",
            ] {
                let err = HubConfig::parse(&format!(
                    "{}\n[notifications]\n{key} = [\"{bad}\"]\n",
                    minimal()
                ))
                .unwrap_err()
                .to_string();
                assert!(err.contains(&format!("notifications.{key}")), "{err}");
            }
        }
        assert!(
            HubConfig::parse(&format!(
                "{}\n[notifications]\nenabled = true\nverbose = 1\n",
                minimal()
            ))
            .is_err()
        );
    }

    #[test]
    fn the_shipped_example_parses_to_the_documented_defaults() {
        let config = HubConfig::parse(EXAMPLE).unwrap();
        // The file written for a new installation turns the dashboard on (FE-37);
        // a configuration with no `[dashboard]` table keeps it off.
        let mut want = expected_defaults();
        want.dashboard.enabled = true;
        want.dashboard.host = Some("dashboard.hub.example.com".into());
        assert_eq!(config, want);
        // And a file with no `[dashboard]` table keeps it off.
        let bare = HubConfig::parse(MINIMAL).unwrap();
        assert!(bare.dashboard.is_default() && bare.dashboard.served_host().is_none());

        // The defaults, spelled out once against the table of the
        // specification.
        assert_eq!(config.server.listen.to_string(), "0.0.0.0:443");
        assert_eq!(config.server.tls_cert, None);
        assert!(config.server.trusted_proxies.is_empty());
        assert_eq!(config.server.data_dir, Path::new("/var/lib/openseat"));
        assert_eq!(config.server.keys_dir, Path::new("/etc/openseat/keys"));
        assert!(!config.server.allow_insecure_cookies);
        assert!(!config.content.allow_insecure_same_origin);
        assert_eq!(config.isolation.uid_range, [61184, 65519]);
        assert_eq!(config.isolation.require, Protection::ALL);
        assert_eq!(config.limits.max_instances, 20);
        assert_eq!(config.limits.slots_per_instance, 200);
        assert_eq!(config.limits.cpu, 8.0);
        assert_eq!(config.limits.memory, ByteSize::from_gib(16));
        assert_eq!(config.limits.pids, 512);
        assert!(config.limits.allow_launch_override);
        assert_eq!(config.limits.host_instances, 200);
        assert_eq!(config.limits.host_memory, None);
        assert_eq!(config.limits.bundle_size, ByteSize::from_gib(1));
        assert_eq!(config.limits.bundle_files, 50_000);
        assert_eq!(config.defaults.resources.cpu, 1.0);
        assert_eq!(config.defaults.resources.memory, ByteSize::from_gib(2));
        assert_eq!(config.defaults.resources.pids, 256);
        assert_eq!(config.defaults.resources.network, Network::Allow);
        assert!(config.defaults.env.is_empty());
        assert_eq!(config.builds.concurrent, 2);
        assert_eq!(config.builds.cpu, 4.0);
        assert_eq!(config.builds.memory, ByteSize::from_gib(8));
        assert_eq!(config.builds.timeout, Duration::from_mins(30));
        assert_eq!(
            config.repositories.allowed_hosts,
            ["pypi.org", "files.pythonhosted.org"]
        );
        assert_eq!(config.repositories.r, None);
        assert_eq!(config.repositories.r_platform, "noble");
        assert_eq!(config.tools.uv, Path::new("/usr/lib/openseat/uv"));
        assert_eq!(config.tools.renv_version, DEFAULT_RENV_VERSION);
        assert_eq!(config.access.cache_ttl, Duration::from_secs(30));
        assert_eq!(config.access.max_stale, Duration::from_mins(5));
        assert_eq!(config.dispatch.crash_threshold, 3);
        assert_eq!(config.dispatch.crash_window, Duration::from_mins(5));
        assert_eq!(config.content_types.eval_timeout, Duration::from_secs(2));
        assert_eq!(config.content_types.eval_memory, ByteSize::from_mib(64));
        assert_eq!(config.content_types.max_file, ByteSize::from_mib(1));
        assert_eq!(
            config.content_types.dir,
            PathBuf::from("/etc/openseat/content-types")
        );
        assert_eq!(config.retention.env_unused, "30d".parse().unwrap());
        assert_eq!(config.retention.logs, "14d".parse().unwrap());
        assert_eq!(config.retention.events, "90d".parse().unwrap());
        assert_eq!(config.telemetry.otlp_endpoint, None);
        assert!(!config.safeguards.allow_unprotected);
        assert_eq!(
            config.backends,
            [BackendConfig {
                name: "default".into(),
                kind: BackendKind::Systemd,
                default: true,
                publishers: Vec::new(),
                require: None,
                max_instances: None,
                max_memory: None,
                podman: None,
                ..BackendConfig::unset()
            }]
        );
        assert!(config.warnings().is_empty());
    }

    #[test]
    fn a_minimal_file_gets_the_same_defaults_as_the_example() {
        assert_eq!(HubConfig::parse(MINIMAL).unwrap(), expected_defaults());
    }

    #[test]
    fn every_commented_key_of_the_example_is_accepted_when_enabled() {
        // Enable each `# key = value` line of the example in turn.
        let mut enabled = 0;
        for (index, line) in EXAMPLE.lines().enumerate() {
            let Some(setting) = line.strip_prefix("# ") else {
                continue;
            };
            let is_setting = setting.split_once(" = ").is_some_and(|(key, _)| {
                key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            });
            // A certificate needs its key; the pair is tested below.
            if !is_setting
                || setting.starts_with("tls_")
                || setting.starts_with("version")
                || setting.starts_with("path")
                || setting.starts_with("name")
                // `content.host` goes with `mode = "host"`; tested apart.
                || setting.starts_with("host ")
                // Certificates need the Hub's own; tested apart.
                || setting.starts_with("certificates ")
                // The sign-in at a mail server is a pair; tested apart.
                || setting.starts_with("username ")
                || setting.starts_with("password_file ")
            {
                continue;
            }
            let text: Vec<&str> = EXAMPLE
                .lines()
                .enumerate()
                .map(|(i, l)| if i == index { setting } else { l })
                .collect();
            HubConfig::parse(&text.join("\n"))
                .unwrap_or_else(|e| panic!("with `{setting}` enabled: {e}"));
            enabled += 1;
        }
        assert_eq!(
            enabled, 12,
            "volume_gids, host_memory, TZ, r, otlp_endpoint, state_dir, outbound_proxy, ca_file twice, port, from and fetch_timeout"
        );

        let both = EXAMPLE
            .replace("# tls_cert", "tls_cert")
            .replace("# tls_key", "tls_key")
            .replace("# [[interpreters.r]]", "[[interpreters.r]]")
            .replace("# [[tools.installed]]", "[[tools.installed]]")
            .replace("# name", "name")
            .replace("# version", "version")
            .replace("# path", "path");
        let config = HubConfig::parse(&both).unwrap();
        let tools: Vec<(&str, &str)> = config
            .tools
            .installed
            .iter()
            .map(|tool| (tool.name.as_str(), tool.version.as_str()))
            .collect();
        assert_eq!(tools, [("quarto", "1.11.9"), ("pandoc", "3.9")]);
        assert_eq!(
            config.content.tls_key.as_deref(),
            Some(Path::new("/etc/openseat/tls/apps.key"))
        );
        assert_eq!(config.interpreters.r[0].version, "4.4.1");
    }

    #[test]
    fn a_configuration_survives_writing_and_reading() {
        let config = HubConfig::parse(EXAMPLE).unwrap();
        let text = toml::to_string(&config).unwrap();
        assert_eq!(HubConfig::parse(&text).unwrap(), config);
    }

    #[test]
    fn an_unknown_key_is_an_error_at_every_level() {
        refused(
            &format!("{MINIMAL}\n[sever]\nx = 1\n"),
            "sever",
            "unknown field",
        );
        refused(
            &with("server", "hubhost = \"x\""),
            "hubhost",
            "unknown field",
        );
        refused(
            &with("defaults.resources", "gpu = 1"),
            "gpu",
            "unknown field",
        );
        refused(
            &format!("{MINIMAL}cmd = \"python\"\n"),
            "cmd",
            "unknown field",
        );
        // The message says where.
        let message = error_of(&with("limits", "max_instancez = 3"));
        assert!(message.starts_with("line "), "{message}");
    }

    #[test]
    fn text_that_is_not_toml_or_has_the_wrong_type_is_an_error() {
        assert!(error_of("[server\n").contains("not valid TOML"));
        refused(
            &with("limits", "max_instances = \"many\""),
            "line",
            "expected u32",
        );
        refused(
            &with("limits", "max_instances = -1"),
            "line",
            "invalid value",
        );
        refused(&with("limits", "memory = \"16 gigs\""), "line", "");
        refused(
            &with("limits", "source_download_time = \"2h\""),
            "limits.source_download_time",
            "30 minutes",
        );
        refused(
            &with("limits", "source_download_time = \"1s\""),
            "limits.source_download_time",
            "10 seconds",
        );
        assert!(HubConfig::parse(&with("limits", "source_download_time = \"20m\"")).is_ok());
        refused(
            &with("limits", "upload_time = \"30s\""),
            "limits.upload_time",
            "1 minute",
        );
        refused(
            &with("limits", "upload_time = \"2d\""),
            "limits.upload_time",
            "24 hours",
        );
        refused(
            &with("limits", "uploads_per_user = 3\nconcurrent_uploads = 2"),
            "limits.concurrent_uploads",
            "uploads_per_user",
        );
        refused(
            &with("limits", "upload_min_per_minute = \"2GiB\""),
            "limits.upload_min_per_minute",
            "bundle_size",
        );
        assert!(
            HubConfig::parse(&with(
                "limits",
                "uploads_per_user = 1\nconcurrent_uploads = 1\nupload_time = \"1m\"\n\
                 upload_min_per_minute = \"1B\""
            ))
            .is_ok()
        );
        // A bundle that must go faster than 1 MiB a second to arrive in
        // time is warned about, naming both settings, and not refused.
        let pace = |text: &str| {
            HubConfig::parse(&with("limits", text))
                .unwrap()
                .warnings()
                .into_iter()
                .filter(|w| w.contains("limits.upload_time"))
                .collect::<Vec<_>>()
        };
        assert!(pace("bundle_size = \"1GiB\"").is_empty(), "the defaults");
        assert!(pace("upload_time = \"30m\"").is_empty(), "about 0.6 MiB/s");
        let warned = pace("upload_time = \"10m\"");
        assert_eq!(warned.len(), 1, "{warned:?}");
        assert!(
            warned[0].contains("limits.bundle_size (\"1GiB\")"),
            "{warned:?}"
        );
        assert!(
            warned[0].contains("limits.upload_time (\"10m\")"),
            "{warned:?}"
        );
        // Several times what one space may hold (40 connections).
        refused(
            &with("limits", "hub_socket_connections = 159"),
            "limits.hub_socket_connections",
            "at least 160",
        );
        refused(
            &with("limits", "hub_socket_connections = 1"),
            "limits.hub_socket_connections",
            "4 times the 40 connections",
        );
        assert!(HubConfig::parse(&with("limits", "hub_socket_connections = 160")).is_ok());
        refused(&with("builds", "timeout = 30"), "line", "");
        refused(&with("server", "listen = \"everywhere\""), "line", "");
        refused(
            &with("server", "trusted_proxies = [\"proxy.local\"]"),
            "line",
            "",
        );
        refused(
            &with("isolation", "require = [\"magic\"]"),
            "magic",
            "unknown variant",
        );
        refused(
            &with("isolation", "uid_range = [61184, 65519, 70000]"),
            "line",
            "expected two numbers",
        );
        refused(
            &with("isolation", "uid_range = [61184]"),
            "line",
            "expected two numbers",
        );
        refused(
            &with("defaults.resources", "network = \"maybe\""),
            "maybe",
            "",
        );
    }

    #[test]
    fn the_hub_host_is_required() {
        let text = MINIMAL.replace("hub_host = \"hub.example.com\"\n", "");
        refused(&text, "server.hub_host", "is required");
        refused("", "server.hub_host", "is required");
        let empty = MINIMAL.replace("hub.example.com", "");
        refused(&empty, "server.hub_host", "is required");
    }

    #[test]
    fn the_hub_host_must_be_a_bare_host_name() {
        for bad in [
            "https://hub.example.com",
            "hub.example.com:443",
            "hub.example.com/",
            "Hub.Example.com",
            "hub..example.com",
            "-hub.example.com",
            "*.example.com",
            "hub example",
        ] {
            let text = MINIMAL.replace("\"hub.example.com\"", &format!("\"{bad}\""));
            refused(&text, "server.hub_host", "host name");
        }
    }

    #[test]
    fn the_content_mode_is_required_and_has_three_values() {
        let text = MINIMAL.replace("mode = \"subdomain\"\n", "");
        refused(&text, "content.mode", "is required");
        let text = MINIMAL.replace("\"subdomain\"", "\"path\"");
        refused(&text, "path", "unknown variant");
    }

    const HOST_MODE: &str = r#"
[server]
hub_host = "hub.example.com"

[content]
mode = "host"
host = "apps.example-apps.com"

[[interpreters.python]]
version = "3.12"
path = "/usr/bin/python3.12"
"#;

    #[test]
    fn host_mode_needs_a_content_host_of_its_own() {
        let config = HubConfig::parse(HOST_MODE).unwrap();
        assert_eq!(config.content.mode, ContentMode::Host);
        assert_eq!(
            config.content.host.as_deref(),
            Some("apps.example-apps.com")
        );

        let text = HOST_MODE.replace("host = \"apps.example-apps.com\"\n", "");
        refused(&text, "content.host", "required in \"host\" mode");
        let same = HOST_MODE.replace("apps.example-apps.com", "hub.example.com");
        refused(&same, "content.host", "must differ from server.hub_host");
        let under = HOST_MODE.replace("apps.example-apps.com", "apps.hub.example.com");
        refused(&under, "content.host", "under server.hub_host");
        let parent = HOST_MODE.replace("apps.example-apps.com", "example.com");
        refused(&parent, "content.host", "parent of server.hub_host");
        for bad in [
            "*.example-apps.com",
            "https://apps.example-apps.com",
            "apps.example-apps.com:443",
            "Apps.example-apps.com",
        ] {
            let text = HOST_MODE.replace("\"apps.example-apps.com\"", &format!("\"{bad}\""));
            refused(&text, "content.host", "host name");
        }
    }

    #[test]
    fn the_content_host_is_a_key_of_host_mode_only() {
        let text = with("content", "host = \"apps.example-apps.com\"");
        refused(&text, "content.host", "\"host\"");
    }

    #[test]
    fn host_mode_is_warned_about_at_every_start() {
        let config = HubConfig::parse(HOST_MODE).unwrap();
        let warnings = config.warnings();
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("content.mode is \"host\"")
                    && w.contains("NOT protected from each other")),
            "{warnings:?}"
        );
        // And a host beside the Hub's under one registrable parent is named.
        let sibling = HOST_MODE.replace("apps.example-apps.com", "apps.example.com");
        let warnings = HubConfig::parse(&sibling).unwrap().warnings();
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("both under `example.com`")),
            "{warnings:?}"
        );
        assert!(
            !HubConfig::parse(MINIMAL)
                .unwrap()
                .warnings()
                .iter()
                .any(|w| w.contains("\"host\"")),
        );
    }

    #[test]
    fn a_space_may_have_five_aliases_unless_the_limit_is_set() {
        assert_eq!(
            HubConfig::parse(MINIMAL).unwrap().limits.aliases_per_space,
            5
        );
        let text = with("limits", "aliases_per_space = 0");
        assert_eq!(HubConfig::parse(&text).unwrap().limits.aliases_per_space, 0);
    }

    #[test]
    fn custom_domains_are_off_by_default_with_the_specified_labels_and_limit() {
        let config = HubConfig::parse(MINIMAL).unwrap();
        assert_eq!(config.content.custom_domains, CustomDomains::Off);
        assert!(config.content.certificates.is_empty());
        assert!(!config.content.tls_terminated_upstream);
        assert_eq!(
            config.content.reserved_labels,
            ["www", "mail", "login", "auth", "sso", "api", "admin", "hub"]
        );
        assert_eq!(config.limits.domains_per_space, 3);
        let text = with("content", "custom_domains = [\"apps.example.com\"]");
        assert_eq!(
            HubConfig::parse(&text).unwrap().content.custom_domains,
            CustomDomains::Suffixes(vec!["apps.example.com".into()])
        );
    }

    #[test]
    fn the_keys_of_custom_domains_are_checked() {
        refused(
            &with("content", "custom_domains = [\"*.apps.example.com\"]"),
            "content.custom_domains",
            "not a domain suffix",
        );
        refused(
            &with("content", "custom_domains = [\"com\"]"),
            "content.custom_domains",
            "not a domain suffix",
        );
        refused(
            &with("content", "custom_domains = []"),
            "content.custom_domains",
            "empty list",
        );
        refused(
            &with("content", "custom_domains = \"on\""),
            "custom_domains",
            "not a value",
        );
        for clash in [
            "hub.example.com",
            "x.hub.example.com",
            "example-apps.com",
            "a.example-apps.com",
        ] {
            refused(
                &with("content", &format!("custom_domains = [\"{clash}\"]")),
                "content.custom_domains",
                "a suffix of its own",
            );
        }
        refused(
            &with("content", "reserved_labels = [\"a.b\"]"),
            "content.reserved_labels",
            "not a label",
        );
        refused(
            &with(
                "content",
                "certificates = [{ cert = \"/x.pem\", key = \"/x.key\" }]",
            ),
            "content.certificates",
            "server.tls_cert",
        );
        refused(
            &with(
                "content",
                "certificates = [{ cert = \"x.pem\", key = \"/x.key\" }]",
            ),
            "content.certificates[0].cert",
            "absolute",
        );
        refused(
            &with("content", "tls_terminated_upstream = true"),
            "content.tls_terminated_upstream",
            "server.trusted_proxies",
        );
        let same_origin = MINIMAL
            .replace("mode = \"subdomain\"", "mode = \"same-origin\"\nallow_insecure_same_origin = true\ncustom_domains = \"admin\"")
            .replace("domain = \"example-apps.com\"\n", "");
        refused(&same_origin, "content.custom_domains", "same-origin");
        let fine = with(
            "server",
            "tls_cert = \"/a.pem\"\ntls_key = \"/a.key\"\ntrusted_proxies = [\"10.0.0.1\"]",
        )
        .replace(
            "[content]\n",
            "[content]\ncertificates = [{ cert = \"/x.pem\", key = \"/x.key\" }]\ntls_terminated_upstream = true\n",
        );
        let config = HubConfig::parse(&fine).unwrap();
        assert_eq!(config.content.certificates[0].key, Path::new("/x.key"));
    }

    #[test]
    fn a_suffix_that_the_hub_host_is_under_is_warned_about() {
        let warned = |suffix: &str| {
            HubConfig::parse(&with(
                "content",
                &format!("custom_domains = [\"{suffix}\"]"),
            ))
            .unwrap()
            .warnings()
            .iter()
            .any(|w| w.contains("content.custom_domains") && w.contains(suffix))
        };
        assert!(warned("example.com"));
        assert!(!warned("apps.example.com"));
        assert!(!warned("example.org"));
    }

    #[test]
    fn a_suffix_that_the_content_domain_or_host_is_under_is_warned_about() {
        let warned = |content: &str, suffix: &str| {
            let text = MINIMAL.replace(
                "mode = \"subdomain\"\ndomain = \"example-apps.com\"\n",
                &format!("{content}custom_domains = [\"{suffix}\"]\n"),
            );
            HubConfig::parse(&text).unwrap().warnings().iter().any(|w| {
                w.contains("content.custom_domains")
                    && w.contains(suffix)
                    && w.contains("every space")
            })
        };
        let subdomain = "mode = \"subdomain\"\ndomain = \"apps.example-apps.com\"\n";
        assert!(warned(subdomain, "example-apps.com"));
        assert!(!warned(subdomain, "apps.example.org"));
        let host = "mode = \"host\"\nhost = \"content.example-apps.org\"\n";
        assert!(warned(host, "example-apps.org"));
        assert!(!warned(host, "apps.example.org"));
    }

    #[test]
    fn subdomain_mode_needs_a_content_domain_of_its_own() {
        let text = MINIMAL.replace("domain = \"example-apps.com\"\n", "");
        refused(&text, "content.domain", "required in \"subdomain\" mode");

        let same = MINIMAL.replace("example-apps.com", "hub.example.com");
        refused(&same, "content.domain", "must differ from server.hub_host");
        let under = MINIMAL.replace("example-apps.com", "apps.hub.example.com");
        refused(&under, "content.domain", "under server.hub_host");
        for bad in [
            "*.example-apps.com",
            "https://example-apps.com",
            "Example.com",
            "",
        ] {
            let text = MINIMAL.replace("\"example-apps.com\"", &format!("\"{bad}\""));
            refused(&text, "content.domain", "domain name");
        }
    }

    #[test]
    fn the_hub_may_not_sit_under_the_content_domain() {
        // Every space of `example.com` could set a cookie for
        // `example.com`, which a browser sends to `hub.example.com` too.
        let parent = MINIMAL.replace("example-apps.com", "example.com");
        refused(&parent, "content.domain", "parent of server.hub_host");
        let err = error_of(&parent);
        assert!(err.contains("cookie"), "{err}");
        assert!(
            err.contains("example-apps.com"),
            "the message shows a way out: {err}"
        );
        // However deep the Hub sits under it.
        let deep = MINIMAL
            .replace("hub.example.com", "hub.internal.example.com")
            .replace("example-apps.com", "example.com");
        refused(&deep, "content.domain", "parent of server.hub_host");
        // A name that only ends in the same letters is not under it.
        let lookalike = MINIMAL.replace("example-apps.com", "ample.com");
        assert!(HubConfig::parse(&lookalike).unwrap().warnings().is_empty());
    }

    #[test]
    fn siblings_under_one_registered_domain_are_allowed_with_a_warning() {
        let siblings = MINIMAL.replace("example-apps.com", "apps.example.com");
        let config = HubConfig::parse(&siblings).unwrap();
        let warnings = config.warnings();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("both under `example.com`"),
            "{warnings:?}"
        );
        assert!(warnings[0].contains("cookie"), "{warnings:?}");
        assert!(warnings[0].contains("example-apps.com"), "{warnings:?}");

        // Different registered domains, and names without a parent: quiet.
        for (hub, content) in [
            ("hub.example.com", "example-apps.com"),
            ("hub.example.com", "apps.example.net"),
            ("localhost", "apps.test"),
            ("hub.localhost", "apps.localhost"),
            ("hub", "apps"),
        ] {
            let text = MINIMAL
                .replace("hub.example.com", hub)
                .replace("example-apps.com", content);
            let config = HubConfig::parse(&text).unwrap();
            assert!(config.warnings().is_empty(), "{hub} with {content}");
        }
    }

    #[test]
    fn same_origin_mode_must_be_allowed_explicitly() {
        let same_origin = MINIMAL
            .replace("\"subdomain\"", "\"same-origin\"")
            .replace("domain = \"example-apps.com\"\n", "");
        refused(
            &same_origin,
            "content.allow_insecure_same_origin",
            "must be true",
        );
        let explicit_false = same_origin.replace(
            "[content]\n",
            "[content]\nallow_insecure_same_origin = false\n",
        );
        refused(
            &explicit_false,
            "content.allow_insecure_same_origin",
            "must be true",
        );

        let allowed = same_origin.replace(
            "[content]\n",
            "[content]\nallow_insecure_same_origin = true\n",
        );
        let config = HubConfig::parse(&allowed).unwrap();
        assert_eq!(config.content.mode, ContentMode::SameOrigin);
        assert_eq!(config.content.domain, None);
        assert!(config.warnings()[0].contains("same-origin"));
    }

    #[test]
    fn a_certificate_and_its_key_are_given_together() {
        for table in ["server", "content"] {
            refused(
                &with(table, "tls_cert = \"/etc/openseat/tls/a.crt\""),
                &format!("{table}.tls_key"),
                "together",
            );
            refused(
                &with(table, "tls_key = \"/etc/openseat/tls/a.key\""),
                &format!("{table}.tls_cert"),
                "together",
            );
            let both = with(
                table,
                "tls_cert = \"/etc/openseat/tls/a.crt\"\ntls_key = \"/etc/openseat/tls/a.key\"",
            );
            HubConfig::parse(&both).unwrap();
            let relative = with(table, "tls_cert = \"a.crt\"\ntls_key = \"/a.key\"");
            refused(&relative, &format!("{table}.tls_cert"), "absolute path");
        }
    }

    #[test]
    fn at_least_one_interpreter_is_required() {
        let none = MINIMAL
            .split("[[interpreters.python]]")
            .next()
            .unwrap()
            .to_owned();
        refused(&none, "interpreters", "at least one interpreter");
        refused(
            &format!("{none}[interpreters]\npython = []\nr = []\n"),
            "interpreters",
            "at least one interpreter",
        );
        // One R interpreter alone is enough.
        let only_r = format!(
            "{none}[[interpreters.r]]\nversion = \"4.4.1\"\npath = \"/opt/R/4.4.1/bin/R\"\n"
        );
        let config = HubConfig::parse(&only_r).unwrap();
        assert!(config.interpreters.python.is_empty());
        assert_eq!(config.interpreters.r.len(), 1);
    }

    #[test]
    fn an_interpreter_needs_a_plain_version_and_an_absolute_path() {
        let entry = |version: &str, path: &str| {
            format!(
                "{MINIMAL}\n[[interpreters.python]]\nversion = \"{version}\"\npath = \"{path}\"\n"
            )
        };
        HubConfig::parse(&entry("3.13", "/usr/bin/python3.13")).unwrap();
        refused(
            &entry("3.12", "/opt/python3.12"),
            "interpreters.python",
            "listed twice",
        );
        refused(
            &entry("3.13", "python3.13"),
            "interpreters.python",
            "absolute path",
        );
        for bad in ["", "latest", "3.", ".3", "3..1", "3.13; rm -rf /", "3.13 "] {
            refused(
                &entry(bad, "/usr/bin/python3"),
                "interpreters.python",
                "version",
            );
        }
        refused(
            &format!("{MINIMAL}\n[[interpreters.r]]\nversion = \"4.4.1\"\n"),
            "path",
            "missing field",
        );
        refused(
            &format!(
                "{MINIMAL}\n[[interpreters.r]]\nversion = \"4.4.1\"\npath = \"/r\"\nflags = 1\n"
            ),
            "flags",
            "unknown field",
        );
    }

    #[test]
    fn the_builds_table_at_its_defaults_is_written_as_it_always_was() {
        let defaults = BuildsConfig::default();
        assert_eq!(
            serde_json::to_string(&defaults).unwrap(),
            r#"{"concurrent":2,"cpu":4.0,"memory":"8GiB","timeout":"30m"}"#
        );
        assert_eq!(
            toml::to_string(&defaults).unwrap(),
            "concurrent = 2\ncpu = 4.0\nmemory = \"8GiB\"\ntimeout = \"30m\"\n"
        );
        // The Rust table is written once something in it differs.
        let mut own = defaults;
        own.rust.disk = ByteSize::from_gib(30);
        let text = toml::to_string(&own).unwrap();
        assert!(
            text.contains("[rust]") && text.contains("disk = \"30GiB\""),
            "{text}"
        );
    }

    #[test]
    fn rust_build_limits_fall_back_to_the_builds_table() {
        let effective = |text: &str| {
            let config = HubConfig::parse(text).unwrap();
            config.builds.rust.effective(&config.builds)
        };
        let gib = ByteSize::from_gib;
        assert_eq!(
            effective(MINIMAL),
            EffectiveRustBuilds {
                timeout: Duration::from_mins(60),
                memory: gib(8),
                cpu: 4.0,
                disk: gib(20),
                concurrent: 1,
            }
        );
        let text = format!("{MINIMAL}\n[builds]\nmemory = \"16GiB\"\ncpu = 8\n");
        let wide = effective(&text);
        assert_eq!((wide.memory, wide.cpu), (gib(16), 8.0));
        let text = format!(
            "{text}\n[builds.rust]\nmemory = \"12GiB\"\ncpu = 2.5\ndisk = \"30GiB\"\n\
             concurrent = 2\ntimeout = \"2h\"\n"
        );
        let own = effective(&text);
        assert_eq!(
            own,
            EffectiveRustBuilds {
                timeout: Duration::from_mins(120),
                memory: gib(12),
                cpu: 2.5,
                disk: gib(30),
                concurrent: 2,
            }
        );
        // What is set is written back, and read again.
        let config = HubConfig::parse(&text).unwrap();
        let written = toml::to_string(&config).unwrap();
        assert_eq!(HubConfig::parse(&written).unwrap().builds, config.builds);
        for (line, key) in [
            ("concurrent = 0", "builds.rust.concurrent"),
            ("concurrent = 3", "builds.concurrent"),
            ("disk = \"512MiB\"", "builds.rust.disk"),
            ("timeout = \"30s\"", "builds.rust.timeout"),
            ("memory = \"0B\"", "builds.rust.memory"),
            ("memory = \"128MiB\"", "builds.rust.memory"),
            ("cpu = 0", "builds.rust.cpu"),
            ("cpu = nan", "builds.rust.cpu"),
            ("flags = 1", "unknown field"),
        ] {
            let error = error_of(&with("builds.rust", line));
            assert!(error.contains(key), "{line}: {error}");
        }
        // A small `builds.memory` is no fault of a Hub that builds no Rust,
        // and is one once a toolchain is listed.
        let small = with("builds", "memory = \"128MiB\"");
        HubConfig::parse(&small).unwrap();
        let rust = format!(
            "{small}\n[[interpreters.rust]]\nversion = \"1.97.0\"\npath = \"/opt/rust/1.97.0/bin/cargo\"\n"
        );
        assert!(error_of(&rust).contains("builds.rust.memory"));
    }

    #[test]
    fn the_cache_strategies_of_this_release() {
        // `none` without the table, which is then not written out.
        for text in [MINIMAL, EXAMPLE] {
            let config = HubConfig::parse(text).unwrap();
            assert_eq!(config.cache, CacheConfig::default());
            assert_eq!(config.cache.strategy, CacheStrategy::None);
            assert_eq!(config.cache.max_size, "20GiB".parse().unwrap());
            let written = toml::to_string(&config).unwrap();
            assert!(!written.contains("[cache]"), "{written}");
        }
        let set = HubConfig::parse(&with("cache", "strategy = \"none\"\nmax_size = \"5GiB\""));
        let set = set.unwrap();
        assert_eq!(set.cache.max_size, "5GiB".parse().unwrap());
        let written = toml::to_string(&set).unwrap();
        assert_eq!(HubConfig::parse(&written).unwrap().cache, set.cache);

        // `curated` on every kind of backend: one that has no cache builds as
        // with `none`, and `check` says so.
        let read = HubConfig::parse(&with("cache", "strategy = \"curated\"")).unwrap();
        let read = read.cache;
        assert_eq!(read.strategy, CacheStrategy::Curated);
        assert_eq!(read.strategy.as_str(), "curated");
        assert!(
            toml::to_string(&read)
                .unwrap()
                .contains("strategy = \"curated\"")
        );
        for later in ["grouped", "shared"] {
            refused(
                &with("cache", &format!("strategy = \"{later}\"")),
                "cache.strategy",
                &format!("`{later}` is not in this release; use `none` or `curated`"),
            );
        }
        refused(
            &with("cache", "strategy = \"fast\""),
            "cache.strategy",
            "`fast` is not a cache strategy; use `none` or `curated`",
        );
        refused(&with("cache", "size = \"1GiB\""), "size", "unknown field");
    }

    #[test]
    fn the_switch_is_off_and_the_size_is_bounded() {
        let config = HubConfig::parse(MINIMAL).unwrap();
        assert_eq!(
            config.rust,
            RustConfig {
                allow_binary: false,
                binary_max_size: ByteSize::from_mib(256),
            }
        );
        assert!(config.rust.is_default());
        for config in [&config, &HubConfig::default()] {
            let text = toml::to_string(config).unwrap();
            assert!(
                !text.contains("[rust]") && !text.contains("binary"),
                "{text}"
            );
        }
        // What is set is written back, and read again.
        let on = HubConfig::parse(&with(
            "rust",
            "allow_binary = true\nbinary_max_size = \"300MiB\"",
        ))
        .unwrap();
        assert!(on.rust.allow_binary && !on.rust.is_default());
        assert_eq!(on.rust.binary_max_size, ByteSize::from_mib(300));
        let written = toml::to_string(&on).unwrap();
        assert_eq!(HubConfig::parse(&written).unwrap().rust, on.rust);
        // The bounds are allowed themselves: 1 MiB and limits.bundle_size.
        for size in ["1MiB", "1GiB"] {
            HubConfig::parse(&with("rust", &format!("binary_max_size = \"{size}\""))).unwrap();
        }
        for size in ["0B", "512KiB", "1048575B", "2GiB"] {
            refused(
                &with("rust", &format!("binary_max_size = \"{size}\"")),
                "rust.binary_max_size",
                "must be from 1MiB to limits.bundle_size",
            );
        }
        refused(&with("rust", "allow = true"), "allow", "unknown field");
        // An older configuration with small bundles and no `[rust]` table
        // stays valid; once the table says something, the size must fit.
        let small = with("limits", "bundle_size = \"100MiB\"");
        HubConfig::parse(&small).unwrap();
        refused(
            &format!("{small}\n[rust]\nallow_binary = true\n"),
            "rust.binary_max_size",
            "limits.bundle_size",
        );
        HubConfig::parse(&format!(
            "{small}\n[rust]\nallow_binary = true\nbinary_max_size = \"100MiB\"\n"
        ))
        .unwrap();
    }

    /// `tests/data/hub-default.toml` is what the release before Elixir wrote
    /// for the defaults. An older node or helper refuses a key it does not
    /// know, so nothing of Elixir may be in the text until it is set.
    #[test]
    fn a_configuration_without_elixir_is_written_as_before() {
        let pinned = include_str!("../tests/data/hub-default.toml");
        assert_eq!(toml::to_string(&HubConfig::default()).unwrap(), pinned);
        // With the required keys set, only their lines differ.
        let minimal = pinned
            .replace("hub_host = \"\"", "hub_host = \"hub.example.com\"")
            .replace(
                "mode = \"subdomain\"\n",
                "mode = \"subdomain\"\ndomain = \"example-apps.com\"\n",
            )
            .replace(
                "python = []\nr = []\n",
                "r = []\n\n[[interpreters.python]]\nversion = \"3.12\"\n\
                 path = \"/usr/bin/python3.12\"\n",
            );
        let config = HubConfig::parse(MINIMAL).unwrap();
        assert_eq!(toml::to_string(&config).unwrap(), minimal);
        // The defaults written out in the file are no difference.
        let spelled = HubConfig::parse(&format!(
            "{MINIMAL}\n[elixir]\nmigrate_timeout = \"10m\"\n\
             [repositories]\nhex = \"https://repo.hex.pm\"\n\
             [builds.elixir]\ntimeout = \"30m\"\nmemory = \"4GiB\"\ncpu = 4\n\
             disk = \"10GiB\"\nconcurrent = 1\n"
        ))
        .unwrap();
        assert_eq!(toml::to_string(&spelled).unwrap(), minimal);
        assert_eq!(
            serde_json::to_string(&config.interpreters).unwrap(),
            r#"{"python":[{"version":"3.12","path":"/usr/bin/python3.12"}],"r":[]}"#
        );
    }

    #[test]
    fn a_migration_that_may_take_longer_than_any_run_is_warned_about() {
        let with = |time: &str| {
            let text = format!("{MINIMAL}\n[elixir]\nmigrate_timeout = \"{time}\"\n");
            HubConfig::parse(&text).unwrap()
        };
        let most = with("10m").limits.run_timeout;
        assert!(with(&most.to_string()).warnings().is_empty());
        let warnings = with("30d").warnings();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("elixir.migrate_timeout is 30d")
                && warnings[0].contains(&format!("limits.run_timeout is {most}")),
            "{warnings:?}"
        );
    }

    /// The commented tables of the example can be used as they stand, and
    /// show the defaults.
    #[test]
    fn the_example_shows_the_elixir_tables() {
        let from = EXAMPLE.find("#   [[interpreters.elixir]]").unwrap();
        let tables: String = EXAMPLE[from..]
            .lines()
            .take_while(|line| line.starts_with('#'))
            .map(|line| line.trim_start_matches(['#', ' ']).to_owned() + "\n")
            .collect();
        let config = HubConfig::parse(&format!("{MINIMAL}\n{tables}")).unwrap();
        assert_eq!(config.interpreters.elixir.len(), 1);
        assert_eq!(config.elixir.tools.len(), 1);
        assert_eq!(config.elixir.migrate_timeout, Duration::from_mins(10));
        assert!(config.builds.elixir.is_default());
        assert!(EXAMPLE.contains(&format!("#   hex = \"{DEFAULT_HEX_REPOSITORY}\"")));
    }

    #[test]
    fn elixir_limits_have_their_own_defaults() {
        let gib = ByteSize::from_gib;
        let defaults = ElixirBuildsConfig {
            timeout: Duration::from_mins(30),
            memory: gib(4),
            cpu: 4.0,
            disk: gib(10),
            concurrent: 1,
        };
        assert_eq!(HubConfig::parse(MINIMAL).unwrap().builds.elixir, defaults);
        // They are not read from `[builds]`, and are no fault of a Hub that
        // gives every build little.
        let other = with(
            "builds",
            "memory = \"128MiB\"\ncpu = 1\ntimeout = \"5m\"\nconcurrent = 1",
        );
        assert_eq!(HubConfig::parse(&other).unwrap().builds.elixir, defaults);
        // What is set is written back, and read again.
        let own = HubConfig::parse(&with(
            "builds.elixir",
            "timeout = \"3h\"\nmemory = \"6GiB\"\ncpu = 2.5\ndisk = \"1GiB\"\nconcurrent = 2",
        ))
        .unwrap();
        assert_eq!(
            own.builds.elixir,
            ElixirBuildsConfig {
                timeout: Duration::from_mins(180),
                memory: gib(6),
                cpu: 2.5,
                disk: gib(1),
                concurrent: 2,
            }
        );
        let written = toml::to_string(&own).unwrap();
        assert_eq!(HubConfig::parse(&written).unwrap(), own);
        for (line, key) in [
            ("concurrent = 0", "builds.elixir.concurrent"),
            ("concurrent = 3", "builds.elixir.concurrent"),
            ("memory = \"128MiB\"", "builds.elixir.memory"),
            ("disk = \"512MiB\"", "builds.elixir.disk"),
            ("timeout = \"30s\"", "builds.elixir.timeout"),
            ("cpu = 0", "builds.elixir.cpu"),
            ("cpu = nan", "builds.elixir.cpu"),
            ("flags = 1", "unknown field"),
        ] {
            let error = error_of(&with("builds.elixir", line));
            assert!(error.contains(key), "{line}: {error}");
        }
    }

    #[test]
    fn an_elixir_toolchain_entry_is_checked_when_the_file_is_read() {
        const ELIXIR: &str = "/opt/elixir/1.18.4/bin/elixir";
        const ERLANG: &str = "/opt/erlang/27.3.4";
        const MIX: &str = "/opt/elixir/mix-1.18";
        let table = |version: &str, path: &str, erlang: &str, mix_home: &str| {
            format!(
                "\n[[interpreters.elixir]]\nversion = \"{version}\"\npath = \"{path}\"\n\
                 erlang = \"{erlang}\"\nmix_home = \"{mix_home}\"\n"
            )
        };
        let entry = |version: &str, path: &str, erlang: &str, mix_home: &str| {
            format!("{MINIMAL}{}", table(version, path, erlang, mix_home))
        };
        let good = entry("1.18.4", ELIXIR, ERLANG, MIX);
        let config = HubConfig::parse(&good).unwrap();
        assert_eq!(
            config.interpreters.elixir,
            [ElixirInterpreter {
                version: "1.18.4".into(),
                path: ELIXIR.into(),
                erlang: ERLANG.into(),
                mix_home: MIX.into(),
            }]
        );
        let written = toml::to_string(&config).unwrap();
        assert_eq!(HubConfig::parse(&written).unwrap(), config);
        HubConfig::parse(&entry("1.18", "/usr/bin/elixir", "/usr", MIX)).unwrap();
        // One Elixir toolchain alone is enough.
        let none = MINIMAL.split("[[interpreters.python]]").next().unwrap();
        HubConfig::parse(&format!("{none}{}", table("1.18.4", ELIXIR, ERLANG, MIX))).unwrap();

        let key = "interpreters.elixir";
        for bad in [
            "",
            "1",
            "latest",
            "1.18.4-otp-27",
            "1.18.4.1",
            "1..4",
            "1.18.",
        ] {
            refused(&entry(bad, ELIXIR, ERLANG, MIX), key, "version");
        }
        for (path, erlang, mix_home, part) in [
            ("/opt/elixir/bin/mix", ERLANG, MIX, "`elixir`"),
            ("bin/elixir", ERLANG, MIX, "`path`"),
            ("/opt/a/../b/bin/elixir", ERLANG, MIX, "`path`"),
            (ELIXIR, "erlang", MIX, "`erlang`"),
            (ELIXIR, "/opt/erlang:/opt/x", MIX, "`erlang`"),
            (ELIXIR, "/", MIX, "`erlang`"),
            (ELIXIR, ERLANG, "~/.mix", "`mix_home`"),
            (ELIXIR, ERLANG, "/opt/mix/", "`mix_home`"),
            (ELIXIR, ERLANG, "/opt/mix\\n", "`mix_home`"),
        ] {
            refused(&entry("1.18.4", path, erlang, mix_home), key, part);
        }
        refused(
            &format!("{good}{}", table("1.18.4", ELIXIR, ERLANG, MIX)),
            key,
            "listed twice",
        );
        // The same numbers in another writing are the same version.
        for (one, other) in [("1.18", "1.18.0"), ("1.18.04", "1.18.4")] {
            refused(
                &format!(
                    "{}{}",
                    entry(one, ELIXIR, ERLANG, MIX),
                    table(other, ELIXIR, ERLANG, MIX)
                ),
                key,
                "listed twice",
            );
        }
        refused(
            &good.replace(&format!("mix_home = \"{MIX}\"\n"), ""),
            "mix_home",
            "missing field",
        );
    }

    #[test]
    fn the_elixir_table_and_the_hex_repository_are_checked() {
        let config = HubConfig::parse(MINIMAL).unwrap();
        assert!(config.elixir.is_default());
        assert_eq!(config.elixir.migrate_timeout, Duration::from_mins(10));
        assert_eq!(config.repositories.hex, "https://repo.hex.pm");
        let tool = |name: &str, version: &str, path: &str| {
            format!(
                "\n[[elixir.tools]]\nname = \"{name}\"\nversion = \"{version}\"\npath = \"{path}\"\n"
            )
        };
        let two = format!(
            "{MINIMAL}{}{}{}",
            tool("tailwind", "4.3.3", "/opt/tools/tailwindcss-4.3.3"),
            tool("tailwind", "3.4.17", "/opt/tools/tailwindcss-3.4.17"),
            tool("esbuild", "0.25.4", "/opt/tools/esbuild"),
        );
        let config = HubConfig::parse(&two).unwrap();
        assert_eq!(config.elixir.tools.len(), 3);
        assert_eq!(
            config.elixir.tools[0],
            ElixirTool {
                name: ElixirToolName::Tailwind,
                version: "4.3.3".into(),
                path: "/opt/tools/tailwindcss-4.3.3".into(),
            }
        );
        let written = toml::to_string(&config).unwrap();
        assert_eq!(HubConfig::parse(&written).unwrap(), config);
        refused(
            &format!("{two}{}", tool("esbuild", "0.25.4", "/opt/other")),
            "elixir.tools",
            "listed twice",
        );
        refused(
            &format!("{two}{}", tool("esbuild", "0.025.4", "/opt/other")),
            "elixir.tools",
            "listed twice",
        );
        refused(
            &format!("{MINIMAL}{}", tool("sass", "1.0.0", "/opt/sass")),
            "sass",
            "unknown variant",
        );
        // The version becomes part of a file's name.
        for bad in ["", "4", "4.3", "../4.3.3", "v4.3.3", "4.3.3/x", "latest"] {
            refused(
                &format!("{MINIMAL}{}", tool("tailwind", bad, "/opt/tw")),
                "elixir.tools",
                "version",
            );
        }
        for bad in ["tailwindcss", "/opt/../tw", "/"] {
            refused(
                &format!("{MINIMAL}{}", tool("tailwind", "4.3.3", bad)),
                "elixir.tools",
                "`path`",
            );
        }
        refused(
            &with("elixir", "migrate_timeout = \"0s\""),
            "elixir.migrate_timeout",
            "at least 1s",
        );
        refused(
            &with("elixir", "migrate = true"),
            "migrate",
            "unknown field",
        );

        for good in [
            "https://hex.example.test",
            "https://hex.example.test:8443/a/b",
        ] {
            let set = HubConfig::parse(&with("repositories", &format!("hex = \"{good}\"")));
            let written = toml::to_string(&set.unwrap()).unwrap();
            assert!(written.contains(&format!("hex = \"{good}\"")), "{written}");
        }
        for bad in [
            "",
            "http://repo.hex.pm",
            "https://",
            "https://user:pw@hex.example.test",
            "https://hex.example.test/",
            "https://hex.example.test?a=b",
            "https://hex.example.test/#a",
            "https://hex.example.test/a b",
            "https://hex.example.test:x",
        ] {
            refused(
                &with("repositories", &format!("hex = \"{bad}\"")),
                "repositories.hex",
                "https://",
            );
        }
    }

    #[test]
    fn a_configuration_without_rust_keys_serialises_as_before() {
        let config = HubConfig::parse(MINIMAL).unwrap();
        let text = toml::to_string(&config).unwrap();
        assert!(!text.contains("interpreters.rust"), "{text}");
        assert!(!text.contains("cargo"), "{text}");
        let table = toml::to_string(&HubConfig::default()).unwrap();
        assert!(
            !table.contains("interpreters.rust") && !table.contains("cargo"),
            "{table}"
        );
        assert_eq!(
            serde_json::to_string(&config.interpreters).unwrap(),
            r#"{"python":[{"version":"3.12","path":"/usr/bin/python3.12"}],"r":[]}"#
        );
        assert_eq!(
            serde_json::to_string(&InterpretersConfig::default()).unwrap(),
            r#"{"python":[],"r":[]}"#
        );
        assert!(!text.contains("builds.rust"), "{text}");
        assert!(!text.contains("cargo_registries"), "{text}");
        assert_eq!(config.repositories.cargo, DEFAULT_CARGO_REPOSITORY);
        // A named repository is written back.
        let named = HubConfig::parse(&with(
            "repositories",
            "cargo = \"registry+https://crates.example.test/index\"",
        ))
        .unwrap();
        assert!(
            toml::to_string(&named)
                .unwrap()
                .contains("registry+https://crates.example.test/index")
        );
    }

    #[test]
    fn a_rust_toolchain_entry_is_checked_when_the_file_is_read() {
        let entry = |version: &str, path: &str| {
            format!(
                "{MINIMAL}\n[[interpreters.rust]]\nversion = \"{version}\"\npath = \"{path}\"\n"
            )
        };
        let cargo = "/usr/lib/rust-toolchains/1.97.0/bin/cargo";
        let config = HubConfig::parse(&entry("1.97.0", cargo)).unwrap();
        assert_eq!(config.interpreters.rust[0].version, "1.97.0");
        refused(
            &entry("1.97.0", "/usr/lib/rust-toolchains/1.97.0/bin/rustc"),
            "interpreters.rust",
            "`cargo`",
        );
        refused(
            &entry("1.97.0", "bin/cargo"),
            "interpreters.rust",
            "absolute path",
        );
        refused(
            &entry("1.97.0", "/opt/a/../b/bin/cargo"),
            "interpreters.rust",
            "plain",
        );
        for bad in [
            "1.97-beta",
            "1",
            "",
            "stable",
            "nightly",
            "nightly-2026-1-01",
            "1.97.0.1",
        ] {
            refused(&entry(bad, cargo), "interpreters.rust", "version");
        }
        // One Rust toolchain alone is enough.
        let none = MINIMAL.split("[[interpreters.python]]").next().unwrap();
        HubConfig::parse(&format!(
            "{none}[[interpreters.rust]]\nversion = \"1.97.0\"\npath = \"{cargo}\"\n"
        ))
        .unwrap();
        for good in ["nightly-2026-11-01", "beta", "1.97"] {
            HubConfig::parse(&entry(good, cargo)).unwrap();
        }
        refused(
            &format!(
                "{}\n[[interpreters.rust]]\nversion = \"1.97.0\"\npath = \"{cargo}\"\n",
                entry("1.97.0", cargo)
            ),
            "interpreters.rust",
            "listed twice",
        );
        for bad in [
            "https://index.crates.io/",
            "sparse+http://index.crates.io/",
            "sparse+https://",
            "sparse+https://Bad_Host/",
            "sparse+https://user:token@crates.example.test/",
            "sparse+https://index.crates.io:x@mirror.example.test/",
            "registry+https://user@crates.example.test/index",
            "sparse+https://crates.example.test",
            "sparse+https://crates.example.test:80x/",
            "sparse+https://crates.example.test:/",
            "sparse+https://crates.example.test/a b/",
        ] {
            refused(
                &with("repositories", &format!("cargo = \"{bad}\"")),
                "repositories.cargo",
                "sparse+https://",
            );
        }
        for good in [
            "sparse+https://crates.example.test/",
            "sparse+https://crates.example.test:8443/index/",
            "registry+https://crates.example.test/index",
        ] {
            HubConfig::parse(&with("repositories", &format!("cargo = \"{good}\""))).unwrap();
        }
        assert_eq!(
            cargo_registry_host("sparse+https://crates.example.test:8443/index/"),
            Some("crates.example.test")
        );
        assert_eq!(cargo_registry_host("sparse+https://a@b.test/"), None);
        for (url, port) in [
            ("sparse+https://crates.example.test:8443/index/", Some(8443)),
            ("registry+https://crates.example.test/a:1", Some(443)),
            ("https://hex.example.test:443", Some(443)),
            ("https://hex.example.test:99999/", Some(99999)),
            ("https://a@hex.example.test:8443/", None),
            ("https://[::1]:8443/", None),
            ("http://hex.example.test:8443/", None),
        ] {
            assert_eq!(repository_port(url), port, "{url}");
        }
    }

    #[test]
    fn private_cargo_registries_are_listed_and_checked() {
        let entry = |text: &str| {
            format!(
                "{MINIMAL}\n[[repositories.cargo_registries]]\nname = \"corp\"\n\
                 index = \"sparse+https://crates.example.test/\"\n{text}"
            )
        };
        let config =
            HubConfig::parse(&entry("token_file = \"/etc/openseat/corp.token\"\n")).unwrap();
        let [corp] = &config.repositories.cargo_registries[..] else {
            panic!("one registry")
        };
        assert_eq!(corp.name, "corp");
        assert_eq!(
            corp.token_file.as_deref(),
            Some(Path::new("/etc/openseat/corp.token"))
        );
        // Written back, and read again.
        let written = toml::to_string(&config).unwrap();
        assert_eq!(
            HubConfig::parse(&written).unwrap().repositories,
            config.repositories
        );
        // No token is allowed.
        HubConfig::parse(&entry("")).unwrap();
        let bad = |replace: (&str, &str), extra: &str| {
            error_of(&entry(extra).replacen(replace.0, replace.1, 1))
        };
        for (replace, extra, key) in [
            (("corp", "crates-io"), "", "name"),
            (("corp", "-x"), "", "name"),
            (("corp", "a b"), "", "name"),
            (
                (
                    "sparse+https://crates.example.test/",
                    "https://crates.example.test/",
                ),
                "",
                "index",
            ),
            (
                (
                    "sparse+https://crates.example.test/",
                    "sparse+https://u:p@crates.example.test/",
                ),
                "",
                "index",
            ),
            (
                (
                    "sparse+https://crates.example.test/",
                    DEFAULT_CARGO_REPOSITORY,
                ),
                "",
                "index",
            ),
            (("x", "x"), "token_file = \"token\"\n", "token_file"),
            (("x", "x"), "token_file = \"/etc/../token\"\n", "token_file"),
            (("x", "x"), "token_file = \"/etc/a:b\"\n", "token_file"),
        ] {
            let error = bad(replace, extra);
            assert!(
                error.contains(&format!("cargo_registries[0].{key}")),
                "{replace:?} {extra}: {error}"
            );
        }
        // A git index cannot have a token: Cargo gives one to a sparse index only.
        let git = entry("token_file = \"/etc/openseat/corp.token\"\n").replacen(
            "sparse+https://crates.example.test/",
            "registry+https://crates.example.test/index",
            1,
        );
        let error = error_of(&git);
        assert!(error.contains("cargo_registries[0].token_file"), "{error}");
        assert!(error.contains("sparse"), "{error}");
        HubConfig::parse(&git.replace("token_file = \"/etc/openseat/corp.token\"\n", "")).unwrap();
        // At most 16 registries have a token.
        let many = |n: usize| {
            let mut text = MINIMAL.to_owned();
            for i in 0..n {
                text.push_str(&format!(
                    "\n[[repositories.cargo_registries]]\nname = \"r{i}\"\n\
                     index = \"sparse+https://r{i}.example.test/\"\n\
                     token_file = \"/etc/openseat/r{i}.token\"\n"
                ));
            }
            text
        };
        HubConfig::parse(&many(16)).unwrap();
        let error = error_of(&many(17));
        assert!(error.contains("at most 16"), "{error}");
        // Two with one name, or one index.
        let twice =
            |second: &str| format!("{}\n[[repositories.cargo_registries]]\n{second}", entry(""));
        let error = error_of(&twice(
            "name = \"corp\"\nindex = \"sparse+https://other.example.test/\"\n",
        ));
        assert!(error.contains("listed twice"), "{error}");
        let error = error_of(&twice(
            "name = \"other\"\nindex = \"sparse+https://crates.example.test/\"\n",
        ));
        assert!(error.contains("listed twice"), "{error}");
        HubConfig::parse(&twice(
            "name = \"other\"\nindex = \"sparse+https://other.example.test/\"\n",
        ))
        .unwrap();
    }

    #[test]
    fn the_uid_range_must_be_sane() {
        let range = |a: i64, b: i64| with("isolation", &format!("uid_range = [{a}, {b}]"));
        HubConfig::parse(&range(70_000, 80_000)).unwrap();
        refused(
            &range(65_519, 61_184),
            "isolation.uid_range",
            "lower than the last",
        );
        refused(
            &range(61_184, 61_184),
            "isolation.uid_range",
            "lower than the last",
        );
        refused(&range(0, 100), "isolation.uid_range", "below 1000");
        refused(&range(999, 2000), "isolation.uid_range", "below 1000");
        refused(
            &range(61_184, 65_534),
            "isolation.uid_range",
            "reserved id 65534",
        );
        refused(
            &range(65_535, 70_000),
            "isolation.uid_range",
            "reserved id 65535",
        );
        refused(
            &range(100_000, 4_294_967_295),
            "isolation.uid_range",
            "reserved id 4294967295",
        );
        refused(&range(-5, 2000), "line", "");
        refused(&range(1000, 4_294_967_296), "line", "");
    }

    #[test]
    fn the_new_sections_are_optional_and_checked() {
        // Today's file parses to the defaults, and they are not written.
        for text in [MINIMAL, EXAMPLE] {
            let config = HubConfig::parse(text).unwrap();
            assert_eq!(config.storage, StorageConfig::default());
            assert_eq!(config.galaxies, GalaxiesConfig::default());
            assert_eq!(config.isolation.volume_gids, None);
            let written = toml::to_string(&config).unwrap();
            for name in ["storage", "galaxies", "volume_gids"] {
                assert!(!written.contains(name), "{name}: {written}");
            }
        }
        let config = HubConfig::parse(MINIMAL).unwrap();
        assert_eq!(config.storage.volumes_dir, None);
        assert_eq!(config.volumes_dir(), Path::new("/var/lib/openseat/volumes"));
        assert!(!config.storage.measured_quotas);
        assert_eq!(config.storage.project_ids, None);
        assert!(config.galaxies.enabled);
        assert_eq!(config.galaxies.max, 1000);
        assert!(config.galaxies.reserved_names.is_empty());
        assert_eq!(config.galaxies.volume_scan_interval.to_string(), "10m");
        assert_eq!(config.galaxies.volume_hold, "24h".parse().unwrap());
        let bounds = &config.galaxies.default_bounds;
        assert_eq!((bounds.max_spaces, bounds.max_volumes), (100, 10));
        assert_eq!(bounds.volume_quota, ByteSize::from_bytes(0));

        // Every key set, and written back.
        let text = with("isolation", "volume_gids = [70000, 70999]")
            + r#"
[storage]
volumes_dir = "/data/volumes"
measured_quotas = true
project_ids = [500000, 500999]

[galaxies]
enabled = false
max = 5
reserved_names = ["finance", "www"]
volume_scan_interval = "1h"
volume_hold = "2d"

[galaxies.default_bounds]
max_spaces = 3
max_volumes = 100
volume_quota = "200GiB"
"#;
        let config = HubConfig::parse(&text).unwrap();
        assert_eq!(config.isolation.volume_gids, Some([70_000, 70_999]));
        assert_eq!(config.volumes_dir(), Path::new("/data/volumes"));
        assert_eq!(config.storage.project_ids, Some([500_000, 500_999]));
        assert!(!config.galaxies.enabled);
        assert_eq!(config.galaxies.reserved_names, ["finance", "www"]);
        assert_eq!(
            config.galaxies.default_bounds.volume_quota,
            ByteSize::from_gib(200)
        );
        let written = toml::to_string(&config).unwrap();
        assert_eq!(HubConfig::parse(&written).unwrap(), config);

        // One key alone leaves the others at their defaults.
        let config = HubConfig::parse(&with("galaxies.default_bounds", "max_spaces = 7")).unwrap();
        assert_eq!(config.galaxies.max, 1000);
        assert_eq!(config.galaxies.default_bounds.max_volumes, 10);

        for (table, line, key, part) in [
            (
                "storage",
                "volumes_dir = \"v\"",
                "storage.volumes_dir",
                "absolute",
            ),
            (
                "storage",
                "volumes_dir = \"/a/../b\"",
                "storage.volumes_dir",
                "..",
            ),
            (
                "storage",
                "volumes_dir = \"/\"",
                "storage.volumes_dir",
                "holds",
            ),
            (
                "storage",
                "volumes_dir = \"/var/lib\"",
                "storage.volumes_dir",
                "holds",
            ),
            (
                "storage",
                "volumes_dir = \"/var/lib/openseat\"",
                "storage.volumes_dir",
                "holds",
            ),
            (
                "storage",
                "volumes_dir = \"/etc/openseat/keys/v\"",
                "storage.volumes_dir",
                "server.keys_dir",
            ),
            (
                "storage",
                "volumes_dir = \"/var/lib/openseat/spaces\"",
                "storage.volumes_dir",
                "/var/lib/openseat/volumes",
            ),
            (
                "storage",
                "volumes_dir = \"/var/lib/openseat/volumes2\"",
                "storage.volumes_dir",
                "/var/lib/openseat/volumes",
            ),
            (
                "storage",
                "project_ids = [0, 9]",
                "storage.project_ids",
                "0",
            ),
            (
                "storage",
                "project_ids = [9, 8]",
                "storage.project_ids",
                "lower",
            ),
            (
                "storage",
                "project_ids = [9, 4294967295]",
                "storage.project_ids",
                "4294967295",
            ),
            ("storage", "project_ids = [9]", "line", "two numbers"),
            ("storage", "size = 1", "size", "unknown field"),
            ("galaxies", "maximum = 1", "maximum", "unknown field"),
            (
                "galaxies",
                "reserved_names = [\"Finance\"]",
                "galaxies.reserved_names",
                "Finance",
            ),
            // Names that no galaxy can take: the entry would do nothing.
            (
                "galaxies",
                "reserved_names = [\"fi--nance\"]",
                "galaxies.reserved_names",
                "fi--nance",
            ),
            (
                "galaxies",
                "reserved_names = [\"finance\", \"hr\"]",
                "galaxies.reserved_names",
                "`hr`",
            ),
            (
                "galaxies",
                "reserved_names = [\"1st\"]",
                "galaxies.reserved_names",
                "1st",
            ),
            (
                "galaxies",
                "volume_scan_interval = \"59s\"",
                "galaxies.volume_scan_interval",
                "1m",
            ),
            (
                "galaxies.default_bounds",
                "max_volumes = 101",
                "galaxies.default_bounds.max_volumes",
                "100",
            ),
            (
                "galaxies.default_bounds",
                "max_members = 1",
                "max_members",
                "unknown field",
            ),
        ] {
            refused(&with(table, line), key, part);
        }
        for (range, part) in [
            ("[999, 2000]", "below 1000"),
            ("[2000, 1999]", "lower"),
            ("[65534, 65534]", "65534"),
            ("[65535, 70000]", "65535"),
            ("[300000, 4294967295]", "4294967295"),
            // Each way to meet the default `uid_range`, [61184, 65519].
            ("[61000, 61184]", "isolation.uid_range"),
            ("[65519, 65530]", "isolation.uid_range"),
            ("[62000, 62001]", "isolation.uid_range"),
            ("[60000, 65530]", "isolation.uid_range"),
        ] {
            refused(
                &with("isolation", &format!("volume_gids = {range}")),
                "isolation.volume_gids",
                part,
            );
        }
        for good in [
            "[61000, 61183]",
            "[65520, 65533]",
            "[70000, 70999]",
            "[300000, 300000]",
        ] {
            HubConfig::parse(&with("isolation", &format!("volume_gids = {good}"))).unwrap();
        }
    }

    /// `volumes_dir` is compared with the Hub's directories after `..` in
    /// their paths is resolved, and inside the data directory it is only
    /// `volumes` or a path below it.
    #[test]
    fn the_volumes_directory_is_never_among_the_hubs_own_files() {
        let mut config = HubConfig::parse(MINIMAL).unwrap();
        config.server.data_dir = "/var/lib/x/../openseat".into();
        config.server.keys_dir = "/etc/x/../openseat/keys".into();
        config.server.state_dir = Some("/srv/x/../state".into());
        let mut check = |dir: &str| {
            config.storage.volumes_dir = Some(dir.into());
            config.validate_storage().map_err(|e| e.message)
        };
        for bad in [
            "/var/lib/openseat",
            "/var/lib/openseat/spaces/v",
            "/var/lib/openseat/volumes2",
            "/etc/openseat",
            "/etc/openseat/keys/v",
            "/srv/state",
            "/srv/state/v",
        ] {
            let message = check(bad).expect_err(bad);
            assert!(message.contains(bad), "{message}");
        }
        for good in [
            "/var/lib/openseat/volumes",
            "/var/lib/openseat/volumes/",
            "/var/lib/openseat/volumes/a/b",
            "/var/lib/x/volumes",
            "/data/volumes",
        ] {
            check(good).unwrap_or_else(|e| panic!("{good}: {e}"));
        }
        // A state directory that is the data directory takes nothing away.
        config.server.state_dir = Some("/var/lib/openseat".into());
        config.storage.volumes_dir = Some("/var/lib/openseat/volumes".into());
        config.validate_storage().unwrap();
    }

    /// C156(1): the key is absent by default, and a value that cannot be
    /// part of a unit name, an account name and a path is refused when the
    /// configuration is read.
    #[test]
    fn the_namespace_is_absent_by_default_and_checked_at_load() {
        let none = HubConfig::parse(MINIMAL).unwrap();
        assert_eq!(none.isolation.namespace, None);
        assert_eq!(none.isolation.prefix(), crate::paths::Prefix::default());
        let ns = |value: &str| with("isolation", &format!("namespace = \"{value}\""));
        for good in ["t", "hostile", "h12", "abcdefg1"] {
            let config = HubConfig::parse(&ns(good)).unwrap();
            assert_eq!(config.isolation.namespace.as_deref(), Some(good));
            assert_eq!(
                config.isolation.prefix().name(),
                format!("openseat-ns-{good}")
            );
        }
        refused(&ns(""), "isolation.namespace", "1 to 8");
        refused(&ns("abcdefghi"), "isolation.namespace", "1 to 8");
        refused(
            &ns("1t"),
            "isolation.namespace",
            "start with a small letter",
        );
        refused(&ns("T"), "isolation.namespace", "start with a small letter");
        refused(
            &ns("a-b"),
            "isolation.namespace",
            "only small letters and digits",
        );
        refused(
            &ns("a_b"),
            "isolation.namespace",
            "only small letters and digits",
        );
        refused(
            &ns("a/b"),
            "isolation.namespace",
            "only small letters and digits",
        );
        refused(
            &ns("tä"),
            "isolation.namespace",
            "only small letters and digits",
        );
        refused(&with("isolation", "namespace = 5"), "line", "");
    }

    #[test]
    fn a_shortened_protection_list_is_accepted_with_a_warning() {
        let text = with(
            "isolation",
            "require = [\"fs_isolation\", \"distinct_identity\"]",
        );
        let config = HubConfig::parse(&text).unwrap();
        assert_eq!(
            config.isolation.require,
            [Protection::FsIsolation, Protection::DistinctIdentity]
        );
        let warnings = config.warnings();
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("network_policy"), "{warnings:?}");
        assert!(!warnings[0].contains("fs_isolation"));

        refused(
            &with(
                "isolation",
                "require = [\"fs_isolation\", \"fs_isolation\"]",
            ),
            "isolation.require",
            "twice",
        );
    }

    #[test]
    fn limits_must_be_positive_and_defaults_within_them() {
        for (table, line, key) in [
            ("limits", "max_instances = 0", "limits.max_instances"),
            (
                "limits",
                "slots_per_instance = 0",
                "limits.slots_per_instance",
            ),
            ("limits", "cpu = 0", "limits.cpu"),
            ("limits", "cpu = -2.5", "limits.cpu"),
            ("limits", "cpu = nan", "limits.cpu"),
            ("limits", "cpu = inf", "limits.cpu"),
            ("limits", "memory = \"0B\"", "limits.memory"),
            ("limits", "pids = 0", "limits.pids"),
            ("limits", "host_instances = 0", "limits.host_instances"),
            ("limits", "host_memory = \"0B\"", "limits.host_memory"),
            ("limits", "bundle_size = \"0B\"", "limits.bundle_size"),
            ("limits", "bundle_files = 0", "limits.bundle_files"),
            ("limits", "uploads_per_user = 0", "limits.uploads_per_user"),
            (
                "limits",
                "upload_min_per_minute = \"0B\"",
                "limits.upload_min_per_minute",
            ),
            ("defaults.resources", "cpu = 0", "defaults.resources.cpu"),
            ("defaults.resources", "cpu = 9", "defaults.resources.cpu"),
            (
                "defaults.resources",
                "memory = \"0B\"",
                "defaults.resources.memory",
            ),
            (
                "defaults.resources",
                "memory = \"17GiB\"",
                "defaults.resources.memory",
            ),
            ("defaults.resources", "pids = 0", "defaults.resources.pids"),
            (
                "defaults.resources",
                "pids = 513",
                "defaults.resources.pids",
            ),
            ("builds", "concurrent = 0", "builds.concurrent"),
            ("builds", "cpu = 0", "builds.cpu"),
            ("builds", "memory = \"0B\"", "builds.memory"),
            ("builds", "timeout = \"0s\"", "builds.timeout"),
            (
                "dispatch",
                "crash_threshold = 0",
                "dispatch.crash_threshold",
            ),
            ("dispatch", "crash_window = \"0s\"", "dispatch.crash_window"),
            (
                "content_types",
                "eval_timeout = \"0ms\"",
                "content_types.eval_timeout",
            ),
            (
                "content_types",
                "eval_memory = \"0B\"",
                "content_types.eval_memory",
            ),
            (
                "content_types",
                "max_file = \"0B\"",
                "content_types.max_file",
            ),
            ("content_types", "dir = \"types\"", "content_types.dir"),
            ("retention", "env_unused = \"0d\"", "retention.env_unused"),
            ("retention", "logs = \"0d\"", "retention.logs"),
            ("retention", "events = \"0d\"", "retention.events"),
            ("access", "cache_ttl = \"0s\"", "access.cache_ttl"),
        ] {
            refused(&with(table, line), key, "must");
        }
        // Lowering a limit below the default it bounds is caught as well.
        refused(
            &with("limits", "memory = \"1GiB\""),
            "defaults.resources.memory",
            "limits.memory",
        );
    }

    #[test]
    fn following_is_on_every_five_minutes_and_polls_at_most_once_a_minute() {
        let config = HubConfig::parse(MINIMAL).unwrap();
        assert!(config.sources.follow);
        assert_eq!(config.sources.poll_interval, Duration::from_mins(5));
        assert_eq!(config.sources.follow_max_idle, "90d".parse().unwrap());
        let config = HubConfig::parse(&with(
            "sources",
            "follow = false\npoll_interval = \"1m\"\nfollow_max_idle = \"7d\"",
        ))
        .unwrap();
        assert!(!config.sources.follow);
        assert_eq!(config.sources.poll_interval, MIN_POLL_INTERVAL);
        refused(
            &with("sources", "poll_interval = \"59s\""),
            "sources.poll_interval",
            "at least 1m",
        );
        refused(
            &with("sources", "follow_max_idle = \"0s\""),
            "sources.follow_max_idle",
            "longer",
        );
    }

    #[test]
    fn mail_is_off_without_a_host_and_checked_with_one() {
        let config = HubConfig::parse(MINIMAL).unwrap();
        assert!(!config.email.is_on());
        assert_eq!(config.email.encryption, MailEncryption::Starttls);
        assert_eq!(config.email.port(), 587);
        assert_eq!(config.limits.mail_per_space_per_hour, 200);
        assert_eq!(config.limits.mail_per_hour, 2000);

        let on = "host = \"mail.example.com\"\nfrom = \"Hub <hub@example.com>\"";
        let config = HubConfig::parse(&with("email", on)).unwrap();
        assert!(config.email.is_on());
        let tls = format!("{on}\nencryption = \"tls\"");
        assert_eq!(
            HubConfig::parse(&with("email", &tls)).unwrap().email.port(),
            465
        );

        for (lines, key, part) in [
            ("host = \"mail.example.com\"", "email.from", "required"),
            (
                "host = \"mail.example.com\"\nfrom = \"hub@example.com\"\nencryption = \"none\"",
                "email.encryption",
                "loopback",
            ),
            (
                "host = \"10.0.0.5\"\nfrom = \"hub@example.com\"\nencryption = \"none\"",
                "email.encryption",
                "loopback",
            ),
            ("host = \"smtp://mail.example.com\"", "email.host", "must"),
            ("host = \"Mail.example.com\"", "email.host", "must"),
            ("from = \"Hub <hub@example.com\"", "email.from", "`>`"),
            (
                "from = \"x\\r\\nBcc: y@evil.example\"",
                "email.from",
                "not a plain",
            ),
            (
                "allowed_domains = [\"Example.com\"]",
                "email.allowed_domains",
                "lower case",
            ),
            (
                "allowed_domains = [\"*.example.com\"]",
                "email.allowed_domains",
                "must",
            ),
            ("username = \"hub\"", "email.username", "together"),
            (
                "password_file = \"/etc/openseat/mail.password\"",
                "email.username",
                "together",
            ),
            (
                "password_file = \"mail.password\"\nusername = \"hub\"",
                "email.password_file",
                "absolute",
            ),
            ("ca_file = \"ca.pem\"", "email.ca_file", "absolute"),
            ("port = 0", "email.port", "must"),
        ] {
            refused(&with("email", lines), key, part);
        }
        for (line, key) in [
            (
                "mail_per_space_per_hour = 0",
                "limits.mail_per_space_per_hour",
            ),
            ("mail_per_hour = 0", "limits.mail_per_hour"),
        ] {
            refused(&with("limits", line), key, "at least 1");
        }
        for host in ["127.0.0.1", "localhost", "::1", "[::1]"] {
            let lines =
                format!("host = \"{host}\"\nfrom = \"hub@example.com\"\nencryption = \"none\"");
            HubConfig::parse(&with("email", &lines)).unwrap_or_else(|e| panic!("{host}: {e}"));
        }
        // The whole commented block of the example, enabled.
        let block = EXAMPLE
            .replace("# host = \"mail.", "host = \"mail.")
            .replace("# port = 587", "port = 587")
            .replace("# username = ", "username = ")
            .replace("# password_file = ", "password_file = ")
            .replace("# from = ", "from = ");
        let config = HubConfig::parse(&block).unwrap();
        assert_eq!(config.email.username.as_deref(), Some("openseat"));
        assert_eq!(config.email.host.as_deref(), Some("mail.example.com"));
    }

    #[test]
    fn the_access_cache_may_not_outlive_its_staleness_bound() {
        refused(
            &with("access", "cache_ttl = \"10m\""),
            "access.max_stale",
            "shorter than access.cache_ttl",
        );
        HubConfig::parse(&with("access", "cache_ttl = \"5m\"")).unwrap();
    }

    #[test]
    fn default_variables_may_not_use_reserved_or_malformed_names() {
        HubConfig::parse(&with("defaults.env", "TZ = \"UTC\"")).unwrap();
        refused(
            &with("defaults.env", "OPENSEAT_URL = \"x\""),
            "defaults.env",
            "reserved",
        );
        refused(
            &with("defaults.env", "\"MY-VAR\" = \"x\""),
            "defaults.env",
            "not a valid variable name",
        );
        refused(&with("defaults.env", "TZ = 1"), "line", "string");
    }

    #[test]
    fn hosts_urls_and_tool_paths_are_checked() {
        refused(
            &with("repositories", "allowed_hosts = [\"https://pypi.org\"]"),
            "repositories.allowed_hosts",
            "host name",
        );
        refused(
            &with("repositories", "allowed_hosts = [\"*\"]"),
            "repositories.allowed_hosts",
            "host name",
        );
        HubConfig::parse(&with("repositories", "allowed_hosts = []")).unwrap();
        HubConfig::parse(&with(
            "repositories",
            "r = \"https://cran.example.com/cran\"",
        ))
        .unwrap();
        refused(
            &with("repositories", "r = \"cran.example.com\""),
            "repositories.r",
            "URL",
        );
        refused(
            &with("repositories", "r = \"file:///srv/cran\""),
            "repositories.r",
            "URL",
        );
        refused(
            &with("repositories", "r = \"https://\""),
            "repositories.r",
            "URL",
        );
        refused(
            &with("repositories", "r_platform = \"../x\""),
            "repositories.r_platform",
            "segment",
        );
        refused(&with("tools", "uv = \"uv\""), "tools.uv", "absolute path");
        refused(
            &with("tools", "renv_version = \"latest\""),
            "tools.renv_version",
            "version",
        );
        refused(
            &with("server", "data_dir = \"data\""),
            "server.data_dir",
            "absolute path",
        );
        refused(
            &with("server", "keys_dir = \"./keys\""),
            "server.keys_dir",
            "absolute path",
        );
        refused(
            &with("telemetry", "otlp_endpoint = \"localhost:4317\""),
            "telemetry.otlp_endpoint",
            "URL",
        );
        HubConfig::parse(&with(
            "telemetry",
            "otlp_endpoint = \"http://localhost:4317\"",
        ))
        .unwrap();
    }

    fn proxies(entries: &str) -> Result<Vec<TrustedProxy>, ConfigError> {
        HubConfig::parse(&with("server", &format!("trusted_proxies = [{entries}]")))
            .map(|c| c.server.trusted_proxies)
    }

    #[test]
    fn trusted_proxies_take_addresses_and_ranges_of_both_families() {
        let list = proxies(
            "\"10.0.0.1\", \"10.0.0.0/8\", \"198.51.100.0/24\", \"::1\", \"2001:db8::/32\", \"2001:db8:1::/48\"",
        )
        .unwrap();
        let shown: Vec<String> = list.iter().map(ToString::to_string).collect();
        assert_eq!(
            shown,
            [
                "10.0.0.1",
                "10.0.0.0/8",
                "198.51.100.0/24",
                "::1",
                "2001:db8::/32",
                "2001:db8:1::/48"
            ]
        );
        let ip = |t: &str| t.parse::<IpAddr>().unwrap();
        assert!(list[0].contains(ip("10.0.0.1")) && !list[0].contains(ip("10.0.0.2")));
        assert!(list[1].contains(ip("10.255.255.255")) && !list[1].contains(ip("11.0.0.0")));
        assert!(list[2].contains(ip("198.51.100.255")) && !list[2].contains(ip("198.51.101.0")));
        assert!(list[3].contains(ip("::1")) && !list[3].contains(ip("::2")));
        assert!(list[4].contains(ip("2001:db8:ffff::1")) && !list[4].contains(ip("2001:db9::1")));
        assert!(list[5].contains(ip("2001:db8:1:ffff::")) && !list[5].contains(ip("2001:db8:2::")));
        // A family never matches the other, except a mapped IPv4 peer.
        assert!(!list[1].contains(ip("2001:db8::1")) && !list[4].contains(ip("10.0.0.1")));
    }

    #[test]
    fn trusted_proxies_match_ipv4_mapped_addresses_both_ways() {
        let ip = |t: &str| t.parse::<IpAddr>().unwrap();
        let list =
            proxies("\"192.0.2.0/24\", \"::ffff:10.0.0.7\", \"::ffff:203.0.113.0/120\"").unwrap();
        // A mapped peer matches an IPv4 range.
        assert!(list[0].contains(ip("::ffff:192.0.2.9")));
        // A mapped entry is the IPv4 entry it stands for.
        assert_eq!(list[1].to_string(), "10.0.0.7");
        assert!(list[1].contains(ip("10.0.0.7")) && list[1].contains(ip("::ffff:10.0.0.7")));
        assert_eq!(list[2].to_string(), "203.0.113.0/24");
        assert!(list[2].contains(ip("203.0.113.200")));
    }

    #[test]
    fn a_range_with_host_bits_set_is_refused_with_the_two_things_it_may_mean() {
        let e = proxies("\"10.0.0.1\", \"10.0.1.17/24\"")
            .unwrap_err()
            .to_string();
        assert!(
            e.contains("server.trusted_proxies: entry 2 (`10.0.1.17/24`) has host bits set")
                && e.contains("did you mean `10.0.1.17` or `10.0.1.0/24`?"),
            "{e}"
        );
        let e = proxies("\"2001:db8:0:1::5/48\"").unwrap_err().to_string();
        assert!(
            e.contains("has host bits set") && e.contains("`2001:db8::/48`"),
            "{e}"
        );
        // A mapped entry is judged as written.
        let e = proxies("\"::ffff:10.0.0.7/120\"").unwrap_err().to_string();
        assert!(e.contains("has host bits set"), "{e}");
        assert!(proxies("\"10.0.1.0/24\", \"10.0.1.17/32\", \"10.0.1.17\"").is_ok());
    }

    #[test]
    fn a_refused_entry_is_quoted_as_the_operator_wrote_it() {
        let e = proxies("\" ::ffff:0:0/96 \"").unwrap_err().to_string();
        assert!(e.contains("entry 1 (`::ffff:0:0/96`) is too wide"), "{e}");
        assert!(!e.contains("0.0.0.0/0"), "{e}");
    }

    #[test]
    fn ipv6_ranges_that_carry_ipv4_or_arbitrary_hosts_are_refused() {
        // Inside, equal to, or containing each prefix.
        for entry in [
            "2001::/32",
            "2001:0:4136:e378::/64",
            "2001:0:4136:e378:8000:63bf:3fff:fdd2",
            "2002:c000:204::/48",
            "2002:c000:204::1",
            "64:ff9b::/96",
            "64:ff9b::c000:204",
            "64:ff9b::c000:200/120",
            "64:ff9b:1::/48",
            "64:ff9b:1:2::/64",
            "64:ff9b:1::1",
        ] {
            let e = proxies(&format!("\"{entry}\""))
                .expect_err(entry)
                .to_string();
            assert!(
                e.contains("server.trusted_proxies") && e.contains("overlaps"),
                "{entry}: {e}"
            );
        }
        // The width limit alone already refuses an entry that contains 6to4
        // or the shorter NAT64 prefix; Teredo's own length is the widest.
        assert!(proxies("\"2002::/16\"").is_err());
        // Neighbours are fine.
        for entry in [
            "2001:db8::/32",
            "2003::/32",
            "64:ff9a::/32",
            "64:ff9b:2::/48",
            "64:ff9b::1:0:0/96",
        ] {
            assert!(proxies(&format!("\"{entry}\"")).is_ok(), "{entry}");
        }
    }

    #[test]
    fn the_length_is_ascii_digits_without_a_sign_or_a_leading_zero() {
        for bad in [
            "10.0.0.0/+8",
            "10.0.0.0/08",
            "10.0.0.0/008",
            "10.0.0.0/ 8",
            "10.0.0.0/8 ",
            "10.0.0.0/٨",
        ] {
            let text = format!("\"{bad}\"");
            // Trailing blanks of the whole entry are trimmed; inside they are refused.
            if bad.ends_with(' ') {
                assert!(proxies(&text).is_ok(), "{bad}");
            } else {
                assert!(proxies(&text).is_err(), "{bad}");
            }
        }
        assert!(proxies("\"10.0.0.0/8\", \"10.0.0.0/24\"").is_ok());
        // A leading zero is not refused for /0, which is then too wide.
        let e = proxies("\"0.0.0.0/0\"").unwrap_err().to_string();
        assert!(e.contains("too wide"), "{e}");
    }

    #[test]
    fn trusted_proxies_refuse_bad_entries_and_ranges_that_are_too_wide() {
        for bad in [
            "\"proxy.local\"",
            "\"10.0.0.0/\"",
            "\"10.0.0.0/33\"",
            "\"::/129\"",
            "\"10.0.0.0/-1\"",
            "\"10.0.0.0/x\"",
            "\"/8\"",
            "\"10.0.0.0/8/8\"",
            "\"\"",
        ] {
            let e = proxies(bad).expect_err(bad);
            assert!(!e.to_string().is_empty(), "{bad}");
        }
        // Too wide: named with the key.
        for wide in [
            "0.0.0.0/0",
            "10.0.0.0/7",
            "128.0.0.0/1",
            "::/0",
            "2001::/31",
            "::ffff:0:0/103",
        ] {
            let e = proxies(&format!("\"{wide}\"")).expect_err(wide).to_string();
            assert!(
                e.contains("server.trusted_proxies") && e.contains("too wide"),
                "{wide}: {e}"
            );
        }
        // The limits themselves are accepted.
        for edge in ["10.0.0.0/8", "2001:db8::/32", "::ffff:10.0.0.0/104"] {
            assert!(proxies(&format!("\"{edge}\"")).is_ok(), "{edge}");
        }
        // The second entry is the wide one.
        let e = proxies("\"10.0.0.1\", \"0.0.0.0/0\"")
            .unwrap_err()
            .to_string();
        assert!(e.contains("entry 2"), "{e}");
    }

    #[test]
    fn trusted_proxies_are_written_back_as_they_were_read() {
        let config = HubConfig::parse(&with(
            "server",
            "trusted_proxies = [\"10.0.0.1\", \"192.0.2.0/24\"]",
        ))
        .unwrap();
        let text = toml::to_string(&config.server).unwrap();
        assert!(
            text.contains("trusted_proxies = [\"10.0.0.1\", \"192.0.2.0/24\"]"),
            "{text}"
        );
    }

    #[test]
    fn trusted_proxies_and_the_listen_address_are_read_as_addresses() {
        let config = HubConfig::parse(&with(
            "server",
            "listen = \"[::1]:8443\"\ntrusted_proxies = [\"10.0.0.1\", \"::1\"]\nallow_insecure_cookies = true",
        ))
        .unwrap();
        assert_eq!(config.server.listen.port(), 8443);
        assert_eq!(config.server.trusted_proxies.len(), 2);
        assert!(config.warnings()[0].contains("allow_insecure_cookies"));
    }

    fn backends(entries: &str) -> String {
        format!("{MINIMAL}\n{entries}")
    }

    #[test]
    fn a_named_systemd_backend_replaces_the_implicit_one() {
        let config = HubConfig::parse(&backends(
            "[[backends]]\nname = \"host\"\nkind = \"systemd\"\ndefault = true\n",
        ))
        .unwrap();
        assert_eq!(config.backends.len(), 1);
        assert_eq!(config.default_backend().name, "host");
        assert_eq!(
            config.required_protections(config.default_backend()),
            Protection::ALL
        );
    }

    #[test]
    fn exactly_one_backend_is_the_default() {
        refused(
            &backends("[[backends]]\nname = \"host\"\nkind = \"systemd\"\n"),
            "backends",
            "exactly one",
        );
        refused(
            &backends(
                "[[backends]]\nname = \"a\"\nkind = \"systemd\"\ndefault = true\n\n[[backends]]\nname = \"b\"\nkind = \"systemd\"\ndefault = true\n",
            ),
            "backends",
            "2 have it",
        );
        let two = HubConfig::parse(&backends(
            "[[backends]]\nname = \"a\"\nkind = \"systemd\"\n\n[[backends]]\nname = \"b\"\nkind = \"test\"\ndefault = true\n",
        ))
        .unwrap();
        assert_eq!(two.default_backend().name, "b");
        refused(
            &format!("backends = []\n{MINIMAL}"),
            "backends",
            "at least one",
        );
    }

    #[test]
    fn backend_names_are_unique_and_plain() {
        refused(
            &backends(
                "[[backends]]\nname = \"a\"\nkind = \"systemd\"\ndefault = true\n\n[[backends]]\nname = \"a\"\nkind = \"systemd\"\n",
            ),
            "backends",
            "used twice",
        );
        for bad in ["", "my backend", "a/b", "a_b", "ünï"] {
            refused(
                &backends(&format!(
                    "[[backends]]\nname = \"{bad}\"\nkind = \"systemd\"\ndefault = true\n"
                )),
                "backends",
                "letters, digits",
            );
        }
        refused(
            &backends("[[backends]]\nkind = \"systemd\"\ndefault = true\n"),
            "name",
            "missing field",
        );
    }

    #[test]
    fn a_process_backend_is_alone_requires_nothing_and_warns() {
        let config = HubConfig::parse(&backends(
            "[[backends]]\nname = \"test\"\nkind = \"process\"\ndefault = true\n",
        ))
        .unwrap();
        let backend = config.default_backend();
        assert!(backend.kind.testing_only());
        assert!(config.required_protections(backend).is_empty());
        let warnings = config.warnings();
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("testing only"), "{warnings:?}");

        for order in [["systemd", "process"], ["process", "systemd"]] {
            refused(
                &backends(&format!(
                    "[[backends]]\nname = \"a\"\nkind = \"{}\"\ndefault = true\n\n[[backends]]\nname = \"b\"\nkind = \"{}\"\n",
                    order[0], order[1]
                )),
                "backends",
                "must be the only backend",
            );
        }
    }

    #[test]
    fn a_backend_kind_or_key_of_a_later_stage_is_refused() {
        // `podman` is known since stage 4.3 and `kubernetes` since stage 6:
        // a kind no stage plans stands in.
        refused(
            &backends("[[backends]]\nname = \"c\"\nkind = \"nomad\"\ndefault = true\n"),
            "nomad",
            "unknown variant",
        );
        refused(
            &backends(
                "[[backends]]\nname = \"c\"\nkind = \"systemd\"\ndefault = true\nimages = []\n",
            ),
            "images",
            "unknown field",
        );
    }

    const TWO_TESTS: &str = "[[backends]]\nname = \"default\"\nkind = \"systemd\"\ndefault = true\n\n\
        [[backends]]\nname = \"one\"\nkind = \"test\"\n\n\
        [[backends]]\nname = \"two\"\nkind = \"test\"\nmax_instances = 4\nmax_memory = \"8GiB\"\n";

    #[test]
    fn test_backends_stand_beside_any_entry_and_are_not_testing_only() {
        let config = HubConfig::parse(&backends(TWO_TESTS)).unwrap();
        assert_eq!(config.backends.len(), 3);
        let two = config.backend("two").unwrap();
        assert_eq!(two.kind, BackendKind::Test);
        assert!(!two.kind.testing_only());
        assert_eq!(two.kind.as_str(), "test");
        assert_eq!(two.max_instances, Some(4));
        assert_eq!(two.max_memory, Some(ByteSize::from_gib(8)));
        assert!(config.required_protections(two).is_empty());
        assert!(config.backend("three").is_none());
        // Beside a `process` entry too: C20 does not count them.
        let process = TWO_TESTS.replacen("\"systemd\"", "\"process\"", 1);
        assert!(HubConfig::parse(&backends(&process)).is_ok());
        // Not a warning of its own.
        assert!(config.warnings().is_empty(), "{:?}", config.warnings());
    }

    #[test]
    fn a_second_systemd_backend_is_refused() {
        refused(
            &backends(
                "[[backends]]\nname = \"a\"\nkind = \"systemd\"\ndefault = true\n\n[[backends]]\nname = \"b\"\nkind = \"systemd\"\n",
            ),
            "backends",
            "at most one backend may be of kind `systemd`",
        );
    }

    #[test]
    fn a_backend_name_is_a_lower_case_label() {
        for good in ["default", "gpu", "gpu-2", "a", "b4"] {
            assert!(is_backend_name(good), "{good}");
        }
        let long = "a".repeat(64);
        for bad in [
            "", "GPU", "Gpu", "-gpu", "gpu-", "gpu--2", "2gpu", "gpu_2", "gpu.2", &long,
        ] {
            assert!(!is_backend_name(bad), "{bad}");
        }
        assert!(is_backend_name(&long[..63]));
        refused(
            &backends("[[backends]]\nname = \"GPU\"\nkind = \"systemd\"\ndefault = true\n"),
            "backends",
            "may only have lower-case letters",
        );
    }

    #[test]
    fn capacity_keys_are_for_kinds_that_count_their_own() {
        for kind in ["systemd", "process"] {
            for key in ["max_instances = 4", "max_memory = \"8GiB\""] {
                let field = key.split(' ').next().unwrap();
                refused(
                    &backends(&format!(
                        "[[backends]]\nname = \"host\"\nkind = \"{kind}\"\ndefault = true\n{key}\n"
                    )),
                    &format!("backends[host].{field}"),
                    "counts in [limits]",
                );
            }
        }
        let test = "[[backends]]\nname = \"host\"\nkind = \"systemd\"\ndefault = true\n\n\
            [[backends]]\nname = \"two\"\nkind = \"test\"\n";
        refused(
            &backends(&format!("{test}max_memory = \"0B\"\n")),
            "backends[two].max_memory",
            "more than 0",
        );
        HubConfig::parse(&backends(&format!("{test}max_memory = \"1GiB\"\n"))).unwrap();
    }

    #[test]
    fn require_of_a_backend_replaces_isolation_require_unless_both_are_written() {
        let entry = "[[backends]]\nname = \"host\"\nkind = \"systemd\"\ndefault = true\n\
            require = [\"fs_isolation\", \"distinct_identity\"]\n";
        let config = HubConfig::parse(&backends(entry)).unwrap();
        assert_eq!(
            config.required_protections(config.default_backend()),
            [Protection::FsIsolation, Protection::DistinctIdentity]
        );
        let warnings = config.warnings();
        assert!(
            warnings[0].starts_with("backends[host].require does not list resource_limits"),
            "{warnings:?}"
        );
        // Both written: which holds would be a guess.
        let both = format!(
            "{}\n{entry}",
            with("isolation", "require = [\"fs_isolation\"]")
        );
        refused(&both, "backends[host].require", "keep one of the two");
        // Written alone, `isolation.require` still holds for the entry.
        let alone = format!(
            "{}\n[[backends]]\nname = \"host\"\nkind = \"systemd\"\ndefault = true\n",
            with("isolation", "require = [\"fs_isolation\"]")
        );
        let config = HubConfig::parse(&alone).unwrap();
        assert_eq!(
            config.required_protections(config.default_backend()),
            [Protection::FsIsolation]
        );
        // A `process` entry may require what it likes.
        let process = format!(
            "{}\n[[backends]]\nname = \"t\"\nkind = \"process\"\ndefault = true\nrequire = [\"fs_isolation\"]\n",
            with("isolation", "require = []")
        );
        let config = HubConfig::parse(&process).unwrap();
        assert_eq!(
            config.required_protections(config.default_backend()),
            [Protection::FsIsolation]
        );
    }

    #[test]
    fn publishers_are_groups_and_not_on_the_default() {
        let entry = "[[backends]]\nname = \"default\"\nkind = \"systemd\"\ndefault = true\n\n\
            [[backends]]\nname = \"gpu\"\nkind = \"test\"\npublishers = [\"data-team\"]\n";
        let config = HubConfig::parse(&backends(entry)).unwrap();
        assert_eq!(config.backend("gpu").unwrap().publishers, ["data-team"]);
        refused(
            &backends(&entry.replace("data-team", "data team")),
            "backends[gpu].publishers",
            "not a group name",
        );
        refused(
            &backends(
                "[[backends]]\nname = \"default\"\nkind = \"systemd\"\ndefault = true\npublishers = [\"x\"]\n",
            ),
            "backends[default].publishers",
            "admits everyone",
        );
        refused(
            &backends(&entry.replace("publishers = [\"data-team\"]", "max_instances = 0")),
            "backends[gpu].max_instances",
            "at least 1",
        );
    }

    #[test]
    fn allow_unprotected_is_for_this_machine_only() {
        assert!(
            !HubConfig::parse(MINIMAL)
                .unwrap()
                .safeguards
                .allow_unprotected
        );
        let set = with("safeguards", "allow_unprotected = true");
        refused(&set, "safeguards.allow_unprotected", "only on this machine");
        let local = set
            .replace("hub.example.com", "localhost")
            .replace("[server]\n", "[server]\nlisten = \"127.0.0.1:8080\"\n");
        assert!(
            HubConfig::parse(&local)
                .unwrap()
                .safeguards
                .allow_unprotected
        );
        // A loopback name on every address is reached from elsewhere.
        refused(
            &set.replace("hub.example.com", "localhost"),
            "safeguards.allow_unprotected",
            "loopback",
        );
        refused(
            &local.replace("localhost", "hub.example.com"),
            "safeguards.allow_unprotected",
            "only on this machine",
        );
    }

    #[test]
    fn credential_files_are_named_by_their_key() {
        assert!(
            HubConfig::parse(MINIMAL)
                .unwrap()
                .credential_files()
                .is_empty()
        );
        let mut config = HubConfig::parse(MINIMAL).unwrap();
        config.server.tls_key = Some("/etc/openseat/tls.key".into());
        config.content.tls_key = Some("/etc/openseat/content.key".into());
        config.email.password_file = Some("/etc/openseat/mail.secret".into());
        config.content.certificates = vec![CertificateFiles {
            cert: "/etc/openseat/sales.crt".into(),
            key: "/etc/openseat/sales.key".into(),
        }];
        let keys: Vec<&str> = config.credential_files().iter().map(|(k, _)| *k).collect();
        assert_eq!(
            keys,
            [
                "server.tls_key",
                "content.tls_key",
                "content.certificates.key",
                "email.password_file"
            ]
        );
        assert!(
            config
                .credential_files()
                .contains(&("content.certificates.key", "/etc/openseat/sales.key".into()))
        );
    }

    /// Every path the shipped example names is either a credential that
    /// `credential_files` lists, by the last part of its key, or one known
    /// not to be. A key added to the configuration, and so to the example,
    /// fails here until it is put on one side.
    #[test]
    fn every_path_of_the_example_is_a_credential_or_known_not_to_be() {
        const CREDENTIALS: [&str; 5] = [
            "tls_key",
            "key",
            "password_file",
            "client_secret_file",
            "tls_client_key",
        ];
        const NOT_CREDENTIALS: [&str; 17] = [
            "tls_cert",
            "cert",
            "ca_file",
            "tls_ca_file",
            "tls_client_cert",
            "idp_metadata_file",
            // The database's secrets are sealed with the keys of
            // `keys_dir`, which every Hub has; C50 counts them in the store.
            "data_dir",
            // Where `hub.db` is, on the Hub's own volume.
            "state_dir",
            "keys_dir",
            "path",
            "uv",
            "dir",
            "socket",
            // The directory of the member's lock (C116(3)).
            "runtime_dir",
            // What spaces keep in their volumes (GX-67).
            "volumes_dir",
            // An Elixir toolchain's Erlang, and its Hex and Rebar.
            "erlang",
            "mix_home",
        ];
        let example = include_str!("../hub.example.toml");
        let mut seen = Vec::new();
        for line in example.lines() {
            let mut rest = line.trim_start_matches(['#', ' ']);
            while let Some(eq) = rest.find("= \"/") {
                let key = rest[..eq]
                    .trim_end()
                    .rsplit(|c: char| !(c.is_ascii_lowercase() || c == '_'))
                    .next()
                    .unwrap_or("");
                assert!(
                    CREDENTIALS.contains(&key) || NOT_CREDENTIALS.contains(&key),
                    "`{key}` names a path in hub.example.toml: list it in credential_files, or here as no credential"
                );
                seen.push(key.to_owned());
                rest = &rest[eq + 3..];
            }
        }
        for key in CREDENTIALS {
            assert!(
                seen.iter().any(|k| k == key),
                "`{key}` is not in the example"
            );
        }
        // And each credential key is one the function names.
        let mut config = HubConfig::parse(&with_provider(OIDC)).unwrap();
        config.server.tls_key = Some("/k".into());
        config.content.tls_key = Some("/k".into());
        config.content.certificates = vec![CertificateFiles {
            cert: "/c".into(),
            key: "/k".into(),
        }];
        config.email.password_file = Some("/k".into());
        config.database.tls_client_key = Some("/k".into());
        let named: Vec<&str> = config
            .credential_files()
            .iter()
            .map(|(k, _)| k.rsplit('.').next().unwrap_or(""))
            .collect();
        for key in CREDENTIALS {
            assert!(named.contains(&key), "`{key}` is not named");
        }
    }

    #[test]
    fn the_configuration_converts_to_limits_and_defaults() {
        let text = with(
            "limits",
            "max_instances = 4\nslots_per_instance = 50\ncpu = 2.5\nmemory = \"4GiB\"\npids = 300\nallow_launch_override = false",
        );
        let text = format!(
            "{text}\n[defaults.resources]\ncpu = 0.5\nmemory = \"512MiB\"\npids = 64\nnetwork = \"deny\"\n"
        );
        let config = HubConfig::parse(&text).unwrap();
        assert_eq!(
            config.operator_limits(),
            OperatorLimits {
                max_instances: 4,
                slots_per_instance: 50,
                cpu: 2.5,
                memory: ByteSize::from_gib(4),
                pids: 300,
                allow_launch_override: false,
                run_timeout: Duration::from_mins(360),
                schedule_firings_per_day: 288,
            }
        );
        assert_eq!(
            ServerDefaults::from(&config),
            ServerDefaults {
                cpu: 0.5,
                memory: ByteSize::from_mib(512),
                pids: 64,
                network: Network::Deny,
                nodes: Nodes::Any,
            }
        );
        // Untouched, the conversions give the defaults of the settings rules.
        let plain = HubConfig::parse(MINIMAL).unwrap();
        assert_eq!(OperatorLimits::from(&plain), OperatorLimits::default());
        assert_eq!(plain.server_defaults(), ServerDefaults::default());
    }

    #[test]
    fn validate_checks_a_configuration_built_in_code() {
        // The defaults alone lack the required keys.
        let err = HubConfig::default().validate().unwrap_err();
        assert!(err.to_string().contains("server.hub_host"), "{err}");

        let mut config = expected_defaults();
        config.validate().unwrap();
        config.backends.clear();
        assert!(config.validate().unwrap_err().message.contains("backends"));
        assert_eq!(config.default_backend().kind, BackendKind::Systemd);
    }

    /// A `podman` entry beside the default `systemd` one, with an image.
    const PODMAN: &str = r#"
[[backends]]
name = "default"
kind = "systemd"
default = true

[[backends]]
name = "containers"
kind = "podman"

[[images]]
name = "default"
reference = "localhost/openseat/python:2026-11"
[[images.python]]
version = "3.12"
path = "/usr/bin/python3.12"
"#;

    fn podman(extra: &str) -> String {
        format!("{MINIMAL}{PODMAN}{extra}")
    }

    /// `PODMAN` with `[backends.podman]` holding `lines`.
    fn podman_with(lines: &str) -> String {
        format!(
            "{MINIMAL}{}",
            PODMAN.replacen(
                "kind = \"podman\"\n",
                &format!("kind = \"podman\"\n[backends.podman]\n{lines}\n"),
                1,
            )
        )
    }

    #[test]
    fn a_podman_entry_takes_the_defaults_of_the_set_up() {
        let config = HubConfig::parse(&podman("")).unwrap();
        let entry = config.backend("containers").unwrap();
        assert_eq!(entry.kind, BackendKind::Podman);
        assert_eq!(entry.kind.as_str(), "podman");
        assert!(!entry.kind.testing_only() && !entry.kind.is_test());
        assert!(!entry.kind.uses_helper() && !entry.kind.ran_earlier_stages());
        assert!(entry.kind.uses_host_limits());
        let settings = entry.podman_settings().unwrap();
        assert_eq!(settings, PodmanConfig::default());
        assert_eq!(settings.socket, Path::new(crate::podman::DEFAULT_SOCKET));
        assert_eq!(settings.runtime_user, crate::podman::DEFAULT_RUNTIME_USER);
        assert_eq!(settings.space_uids, crate::podman::DEFAULT_SPACE_UIDS);
        assert_eq!(settings.build_uids, crate::podman::DEFAULT_BUILD_UIDS);
        assert_eq!(settings.volume_gids, None);
        assert_eq!(settings.api_timeout, Duration::from_secs(10));
        assert_eq!(settings.accept_version, None);
        assert_eq!(config.backend("default").unwrap().podman_settings(), None);
        let image = &config.images[0];
        assert_eq!(image.name, "default");
        assert_eq!(image.python[0].version, "3.12");
        // Written out and read again, it is the same.
        let text = toml::to_string(&config).unwrap();
        assert_eq!(HubConfig::parse(&text).unwrap(), config);

        let config = HubConfig::parse(&podman_with(
            "socket = \"/run/openseat-other/podman.sock\"\nruntime_user = \"ctr\"\n\
             space_uids = [20000, 20100]\nbuild_uids = [1100, 1199]\napi_timeout = \"30s\"\n\
             accept_version = \"5.4.2\"\nvolume_gids = [30000, 30099]",
        ))
        .unwrap();
        let text = toml::to_string(&config).unwrap();
        assert_eq!(HubConfig::parse(&text).unwrap(), config);
        let settings = config
            .backend("containers")
            .unwrap()
            .podman_settings()
            .unwrap();
        assert_eq!(settings.space_uids, (20000, 20100));
        assert_eq!(settings.build_uids, (1100, 1199));
        assert_eq!(settings.api_timeout, Duration::from_secs(30));
        assert_eq!(settings.accept_version.as_deref(), Some("5.4.2"));
        assert_eq!(settings.volume_gids, Some([30_000, 30_099]));
    }

    /// GX-27: a range that is given is refused by its key when it meets
    /// another. The default is not: the entry worked before there were
    /// volumes, and goes on without them.
    #[test]
    fn a_range_of_groups_that_meets_another_is_refused_where_it_is_given() {
        let key = "backends[containers].podman.volume_gids";
        for (lines, why) in [
            ("volume_gids = [999, 2000]", "within 1000 to 65535"),
            ("volume_gids = [65535, 65536]", "within 1000 to 65535"),
            ("volume_gids = [61999, 61000]", "the first not greater"),
            ("volume_gids = [65534, 65535]", "holds 65534"),
            ("volume_gids = [60000, 61000]", "meets space_uids"),
            ("volume_gids = [8000, 9000]", "meets build_uids"),
            ("volume_gids = [65000, 65533]", "65532 and 65533"),
            (
                "space_uids = [30000, 40000]\nvolume_gids = [40000, 40001]",
                "meets space_uids [30000, 40000]",
            ),
        ] {
            refused(&podman_with(lines), key, why);
        }
        refused(
            &podman_with("volume_gids = [61000]"),
            "two numbers",
            "found 1",
        );
        let config = HubConfig::parse(&podman_with("space_uids = [20000, 61500]")).unwrap();
        let entry = config.backend("containers").unwrap();
        assert!(
            entry.podman_settings().unwrap().volume_group_ids().is_err(),
            "the default range meets the spaces'"
        );
    }

    /// The nodes of a cluster compare the range only when it is not the
    /// default (DL-20): an entry without it has the text it had before.
    #[test]
    fn the_id_ranges_of_an_entry_name_other_groups_only() {
        let text = |lines: &str| {
            let config = HubConfig::parse(&podman_with(lines)).unwrap();
            let entry = config.backend("containers").unwrap();
            entry.id_range_text(&config.isolation)
        };
        let before = "(10000, 60000) (9000, 9999)";
        assert_eq!(text(""), before);
        assert_eq!(text("volume_gids = [61000, 61999]"), before);
        assert_eq!(
            text("volume_gids = [62000, 62999]"),
            format!("{before} volumes (62000, 62999)")
        );
    }

    const DIGEST: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    /// A `kubernetes` entry beside the default `systemd` one, with `more`
    /// lines in the entry.
    fn kubernetes(more: &str) -> String {
        format!(
            "{MINIMAL}\n[[backends]]\nname = \"default\"\nkind = \"systemd\"\ndefault = true\n\n\
             [[backends]]\nname = \"k8s\"\nkind = \"kubernetes\"\nnamespace = \"openseat-content\"\n\
             volume_claim = \"openseat-data\"\n\
             agent_image = \"registry.example.com/openseat/agent@sha256:{DIGEST}\"\n\
             architecture = \"amd64\"\nmax_instances = 200\nmax_memory = \"512GiB\"\n{more}\n"
        )
    }

    /// A configuration of [`kubernetes`] with its `kubernetes` entry alone,
    /// as the default: as a Hub outside the cluster has it (C88).
    fn kubernetes_alone(text: &str) -> String {
        text.replacen(
            "[[backends]]\nname = \"default\"\nkind = \"systemd\"\ndefault = true\n\n",
            "",
            1,
        )
        .replacen(
            "kind = \"kubernetes\"\n",
            "kind = \"kubernetes\"\ndefault = true\n",
            1,
        )
    }

    /// [6.4-J, C96 (3)] `epoch_floor` names the ConfigMap of the fence at
    /// the API: a Kubernetes object name, accepted inside and outside the
    /// cluster, round-tripped, and required of a Hub outside on PostgreSQL,
    /// which may be one of several members.
    #[test]
    fn the_epoch_floor_names_a_config_map_and_a_hub_outside_on_postgresql_needs_it() {
        let outside = "api_server = \"https://192.0.2.20:6443\"\n\
                       api_ca_file = \"ca\"\napi_token_file = \"t\"\nagent_route = \"direct\"";
        let with = format!("{outside}\nepoch_floor = \"openseat-epoch-floor\"");
        let config = HubConfig::parse(&kubernetes_alone(&kubernetes(&with))).unwrap();
        assert_eq!(
            config.backend("k8s").unwrap().epoch_floor.as_deref(),
            Some("openseat-epoch-floor")
        );
        let text = toml::to_string(&config).unwrap();
        assert_eq!(HubConfig::parse(&text).unwrap(), config);
        // Inside the cluster too: the fence is not only for the mode.
        HubConfig::parse(&kubernetes("epoch_floor = \"a.b-c\"")).unwrap();
        // A name a ConfigMap cannot have.
        for bad in ["", "Upper", "-a", "a-", "a_b", "a b", &"a".repeat(254)] {
            refused(
                &kubernetes(&format!("epoch_floor = \"{bad}\"")),
                "backends[k8s].epoch_floor",
                "ConfigMap",
            );
        }
        // Another kind of entry names none.
        refused(
            &format!(
                "{MINIMAL}\n[[backends]]\nname = \"s\"\nkind = \"systemd\"\ndefault = true\n\
                 epoch_floor = \"x\"\n"
            ),
            "backends[s].epoch_floor",
            "only for a backend of kind `kubernetes`",
        );
        // On SQLite a Hub outside is one Hub: the key is optional.
        HubConfig::parse(&kubernetes_alone(&kubernetes(outside))).unwrap();
        // On PostgreSQL it may be one of several: refused without it.
        let postgres = |entry: &str| {
            format!(
                "{}\n[database]\nkind = \"postgres\"\nhost = \"db.example.org\"\n\
                 name = \"openseat\"\nuser = \"openseat\"\n",
                kubernetes_alone(&kubernetes(entry))
            )
        };
        refused(
            &postgres(outside),
            "backends[k8s].epoch_floor",
            "required of a Hub outside the cluster on PostgreSQL",
        );
        HubConfig::parse(&postgres(&with)).unwrap();
        // A Hub inside on PostgreSQL does not need it.
        HubConfig::parse(&format!(
            "{}\n[database]\nkind = \"postgres\"\nhost = \"db.example.org\"\n\
             name = \"openseat\"\nuser = \"openseat\"\n",
            kubernetes_alone(&kubernetes(""))
        ))
        .unwrap();
    }

    /// [6.4-D] A Hub outside the cluster serves `kubernetes` entries only
    /// (C88, Q116): another kind beside them refuses the configuration,
    /// named; inside the cluster it is as before.
    #[test]
    fn a_hub_outside_the_cluster_serves_kubernetes_entries_only() {
        let outside = "api_server = \"https://192.0.2.20:6443\"\n\
                       api_ca_file = \"kubernetes-ca.crt\"\n\
                       api_token_file = \"kubernetes-token\"\n\
                       agent_route = \"direct\"";
        refused(
            &kubernetes(outside),
            "backends[default].kind",
            "serves `kubernetes` backends only",
        );
        let alone = HubConfig::parse(&kubernetes_alone(&kubernetes(outside))).unwrap();
        assert!(alone.kubernetes_outside());
        assert_eq!(alone.backends.len(), 1);
        // The same by a kubeconfig (6.4-I): the rule knows both forms.
        refused(
            &kubernetes("api_kubeconfig = \"kubeconfig\"\nagent_route = \"direct\""),
            "backends[default].kind",
            "serves `kubernetes` backends only",
        );
        let alone = HubConfig::parse(&kubernetes_alone(&kubernetes(
            "api_kubeconfig = \"kubeconfig\"\nagent_route = \"direct\"",
        )))
        .unwrap();
        assert!(alone.kubernetes_outside());
        assert_eq!(alone.backends.len(), 1);
        // Inside, a host kind beside the cluster's is as before.
        HubConfig::parse(&kubernetes("")).unwrap();
    }

    /// The same entry with the line that starts with `key` taken out.
    fn kubernetes_without(key: &str) -> String {
        kubernetes("")
            .lines()
            .filter(|line| !line.starts_with(key))
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn the_apparmor_profile_and_the_agents_cpu_limit_are_read_and_checked() {
        let config = HubConfig::parse(&kubernetes("")).unwrap();
        let entry = config.backend("k8s").unwrap();
        assert_eq!(entry.kubernetes_apparmor_profile(), "openseat-content-1");
        assert_eq!(entry.agent_cpu_limit, None);
        for good in ["runtime-default", "openseat-content-2", "my.profile_1"] {
            let config =
                HubConfig::parse(&kubernetes(&format!("apparmor_profile = \"{good}\""))).unwrap();
            assert_eq!(
                config.backend("k8s").unwrap().kubernetes_apparmor_profile(),
                good
            );
        }
        for bad in ["", "-x", "a b", "a/b", "../x"] {
            assert!(
                HubConfig::parse(&kubernetes(&format!("apparmor_profile = \"{bad}\""))).is_err(),
                "{bad:?}"
            );
        }
        for good in ["1", "2", "1.5", "1000m", "1500m"] {
            let config =
                HubConfig::parse(&kubernetes(&format!("agent_cpu_limit = \"{good}\""))).unwrap();
            assert_eq!(
                config.backend("k8s").unwrap().agent_cpu_limit.as_deref(),
                Some(good)
            );
        }
        for bad in [
            "", "0", "0.5", "250m", "999m", "abc", "1x", "-1", "1.5555", "m",
        ] {
            assert!(
                HubConfig::parse(&kubernetes(&format!("agent_cpu_limit = \"{bad}\""))).is_err(),
                "{bad:?}"
            );
        }
        // Only a kubernetes entry takes either key.
        let other = kubernetes("").replace(
            "kind = \"systemd\"\ndefault = true",
            "kind = \"systemd\"\ndefault = true\napparmor_profile = \"x\"",
        );
        assert!(HubConfig::parse(&other).is_err());
    }

    #[test]
    fn the_state_directory_is_optional_and_absolute() {
        let config =
            HubConfig::parse(&with("server", "state_dir = \"/var/lib/openseat-state\"")).unwrap();
        assert_eq!(
            config.server.state_dir.as_deref(),
            Some(Path::new("/var/lib/openseat-state"))
        );
        assert!(HubConfig::parse(&with("server", "state_dir = \"state\"")).is_err());
        assert_eq!(
            HubConfig::parse(&with("server", ""))
                .unwrap()
                .server
                .state_dir,
            None
        );
    }

    #[test]
    fn a_kubernetes_entry_and_its_keys_are_read_with_their_defaults() {
        let config = HubConfig::parse(&kubernetes("")).unwrap();
        let entry = config.backend("k8s").unwrap();
        assert_eq!(entry.kind, BackendKind::Kubernetes);
        assert_eq!(entry.kind.as_str(), "kubernetes");
        assert!(!entry.kind.testing_only() && !entry.kind.is_test());
        assert!(!entry.kind.uses_helper() && !entry.kind.ran_earlier_stages());
        assert!(!entry.kind.uses_host_limits());
        // The agent of each pod holds a run's deadline (piece 6.3-B).
        assert!(entry.kind.can_set_deadline());
        assert_eq!(entry.namespace.as_deref(), Some("openseat-content"));
        assert_eq!(entry.volume_claim.as_deref(), Some("openseat-data"));
        assert_eq!(entry.architecture.as_deref(), Some("amd64"));
        assert_eq!(entry.max_instances, Some(200));
        assert_eq!(entry.max_memory, Some(ByteSize::from_gib(512)));
        assert_eq!(entry.kubernetes_space_uids(), (100_000, 165_535));
        assert_eq!(entry.kubernetes_build_uids(), (170_000, 170_999));
        assert_eq!(entry.start_timeout_floor, None);
        // Without `require` the entry requires the four of §1; its own
        // `require` replaces them.
        assert_eq!(entry.require, None);
        assert_eq!(
            config.required_protections(entry),
            KUBERNETES_REQUIRE.to_vec()
        );
        let own = HubConfig::parse(&kubernetes("require = [\"fs_isolation\"]")).unwrap();
        assert_eq!(
            own.required_protections(own.backend("k8s").unwrap()),
            vec![Protection::FsIsolation]
        );
        assert_eq!(
            config
                .backend("default")
                .unwrap()
                .kubernetes_keys_given()
                .len(),
            0
        );
        // Written out and read again, it is the same.
        let text = toml::to_string(&config).unwrap();
        assert_eq!(HubConfig::parse(&text).unwrap(), config);

        let config = HubConfig::parse(&kubernetes(
            "space_uids = [200000, 200100]\nbuild_uids = [300000, 300009]\n\
             image_pull_secrets = [\"regcred\"]\npod_template_file = \"/etc/openseat/pod.yaml\"\n\
             start_timeout_floor = \"5m\"",
        ))
        .unwrap();
        let entry = config.backend("k8s").unwrap();
        assert_eq!(entry.kubernetes_space_uids(), (200_000, 200_100));
        assert_eq!(entry.kubernetes_build_uids(), (300_000, 300_009));
        assert_eq!(entry.image_pull_secrets, ["regcred"]);
        assert_eq!(entry.start_timeout_floor, Some(Duration::from_mins(5)));
        let text = toml::to_string(&config).unwrap();
        assert_eq!(HubConfig::parse(&text).unwrap(), config);
    }

    /// [6.4-B] A Hub outside the cluster names the API by three keys
    /// (C83): the server, and an authority file and a token file under the
    /// keys directory. Without `api_server` neither file may be named; with
    /// it both are required. Unset, the entry is as before.
    #[test]
    fn a_hub_outside_names_its_api_by_three_keys_and_each_is_checked() {
        // A Hub outside serves `kubernetes` entries only (C88): the entry
        // alone, as the default.
        let kubernetes = |more: &str| kubernetes_alone(&kubernetes(more));
        let outside = "api_server = \"https://192.0.2.20:6443\"\n\
                       api_ca_file = \"kubernetes-ca.crt\"\n\
                       api_token_file = \"kubernetes-token\"\n\
                       agent_route = \"direct\"";
        let config = HubConfig::parse(&kubernetes(outside)).unwrap();
        let entry = config.backend("k8s").unwrap();
        let api = entry
            .kubernetes_api(Path::new("/etc/openseat/keys"))
            .unwrap();
        assert_eq!(api.host, "192.0.2.20");
        assert_eq!(api.port, 6443);
        assert_eq!(
            api.ca_file,
            Path::new("/etc/openseat/keys/kubernetes-ca.crt")
        );
        assert_eq!(
            api.token_file,
            Path::new("/etc/openseat/keys/kubernetes-token")
        );
        assert!(config.kubernetes_outside());
        let text = toml::to_string(&config).unwrap();
        assert_eq!(HubConfig::parse(&text).unwrap(), config);
        // A name, an address of version 6, and the default port.
        for (server, host, port) in [
            (
                "https://api.cluster.example:6443",
                "api.cluster.example",
                6443,
            ),
            ("https://[2001:db8::20]:6443", "2001:db8::20", 6443),
            ("https://api.cluster.example", "api.cluster.example", 443),
            (
                "https://api.cluster.example:6443/",
                "api.cluster.example",
                6443,
            ),
        ] {
            let config = HubConfig::parse(&kubernetes(
                &outside.replace("https://192.0.2.20:6443", server),
            ))
            .unwrap();
            let api = config
                .backend("k8s")
                .unwrap()
                .kubernetes_api(Path::new("/k"))
                .unwrap();
            assert_eq!((api.host.as_str(), api.port), (host, port), "{server}");
        }
        // Unset: inside, as before, and nothing names an API.
        let inside = HubConfig::parse(&kubernetes("")).unwrap();
        assert!(
            inside
                .backend("k8s")
                .unwrap()
                .kubernetes_api(Path::new("/k"))
                .is_none()
        );
        assert!(!inside.kubernetes_outside());

        // Each file without the server is refused, and each is required
        // with it.
        for key in ["api_ca_file", "api_token_file"] {
            refused(
                &kubernetes(&format!("{key} = \"file\"")),
                &format!("backends[k8s].{key}"),
                "api_server",
            );
            let without: String = outside
                .lines()
                .filter(|l| !l.starts_with(key))
                .collect::<Vec<_>>()
                .join("\n");
            refused(
                &kubernetes(&without),
                &format!("backends[k8s].{key}"),
                "required",
            );
        }
        // The server is HTTPS, with a host and nothing after it.
        for bad in [
            "http://192.0.2.20:6443",
            "192.0.2.20:6443",
            "https://",
            "https://192.0.2.20:6443/api",
            "https://user@192.0.2.20:6443",
            "https://192.0.2.20:port",
            "https://192.0.2.20:0",
            "https://2001:db8::20:6443",
            "https://[not-an-address]:6443",
            "https://a host:6443",
            "https://192.0.2.20:6443?x=1",
        ] {
            refused(
                &kubernetes(&outside.replace("https://192.0.2.20:6443", bad)),
                "backends[k8s].api_server",
                "https://",
            );
        }
        // The files are under the keys directory.
        for bad in ["/etc/kubernetes/token", "../token", "a/../../token", ""] {
            refused(
                &kubernetes(&outside.replace("\"kubernetes-token\"", &format!("\"{bad}\""))),
                "backends[k8s].api_token_file",
                "keys directory",
            );
        }
        // On another kind, refused as every key of the kind is.
        refused(
            &format!(
                "{MINIMAL}\n[[backends]]\nname = \"default\"\nkind = \"systemd\"\ndefault = \
                 true\napi_server = \"https://192.0.2.20:6443\"\n"
            ),
            "backends[default].api_server",
            "only for a backend of kind `kubernetes`",
        );
        // Every `kubernetes` entry is reached from one place: a Hub is
        // inside the cluster or outside it.
        let second = format!(
            "{}\n[[backends]]\nname = \"k8s-two\"\nkind = \"kubernetes\"\nnamespace = \"two\"\n\
             volume_claim = \"two\"\nagent_image = \"registry.example.com/a@sha256:{DIGEST}\"\n\
             architecture = \"arm64\"\nmax_instances = 5\nmax_memory = \"1GiB\"\n",
            kubernetes(outside)
        );
        refused(
            &second,
            "backends[k8s-two].api_server",
            "every `kubernetes` backend",
        );
        HubConfig::parse(&format!("{second}{outside}\n")).unwrap();
    }

    /// [6.4-G] A Hub outside names the cluster's name service as the pods
    /// use it: its own `resolv.conf` is the host's. An IP address a pod
    /// could reach; only on a Hub outside, by either way to the API.
    #[test]
    fn a_hub_outside_names_the_clusters_name_service() {
        let by_token = "api_server = \"https://192.0.2.20:6443\"\napi_ca_file = \"ca\"\n\
                        api_token_file = \"t\"\nagent_route = \"direct\"";
        let config = HubConfig::parse(&kubernetes_alone(&kubernetes(&format!(
            "{by_token}\nname_service = \"10.43.0.10\""
        ))))
        .unwrap();
        let entry = config.backend("k8s").unwrap();
        assert_eq!(
            entry.kubernetes_name_service(),
            Some("10.43.0.10:53".parse().unwrap())
        );
        let text = toml::to_string(&config).unwrap();
        assert_eq!(HubConfig::parse(&text).unwrap(), config);
        // By a kubeconfig, and of version 6.
        let by_file = HubConfig::parse(&kubernetes_alone(&kubernetes(
            "api_kubeconfig = \"kubeconfig\"\nagent_route = \"direct\"\nname_service = \"fd00:10:43::a\"",
        )))
        .unwrap();
        assert_eq!(
            by_file.backend("k8s").unwrap().kubernetes_name_service(),
            Some("[fd00:10:43::a]:53".parse().unwrap())
        );
        // The link-local address of a node-local cache is a name service.
        let local = HubConfig::parse(&kubernetes_alone(&kubernetes(&format!(
            "{by_token}\nname_service = \"169.254.20.10\""
        ))))
        .unwrap();
        assert_eq!(
            local.backend("k8s").unwrap().kubernetes_name_service(),
            Some("169.254.20.10:53".parse().unwrap())
        );
        // Unset: none, for either kind of Hub.
        let none = HubConfig::parse(&kubernetes_alone(&kubernetes(by_token))).unwrap();
        assert_eq!(none.backend("k8s").unwrap().kubernetes_name_service(), None);
        // A Hub inside has its pod's `resolv.conf` and names nothing.
        refused(
            &kubernetes("name_service = \"10.43.0.10\""),
            "backends[k8s].name_service",
            "only for a Hub outside",
        );
        for bad in [
            "kube-dns.kube-system",
            "10.43.0.10:53",
            "",
            "0.0.0.0",
            "127.0.0.53",
            "::1",
            "224.0.0.1",
            "::ffff:10.43.0.10",
        ] {
            refused(
                &kubernetes(&format!("{by_token}\nname_service = \"{bad}\"")),
                "backends[k8s].name_service",
                "name service",
            );
        }
    }

    /// [6.4-E] A Hub outside reaches the agents through the relay (the
    /// default) or `direct` (C85, C87): the relay's address is an IP address
    /// and a port, required with `relay` and refused without it, and none
    /// of the three keys is for a Hub inside.
    #[test]
    fn a_hub_outside_chooses_how_it_reaches_the_agents() {
        let by_token = "api_server = \"https://192.0.2.20:6443\"\napi_ca_file = \"ca\"\n\
                        api_token_file = \"t\"";
        let parse = |extra: &str| {
            HubConfig::parse(&kubernetes_alone(&kubernetes(&format!(
                "{by_token}\n{extra}"
            ))))
        };
        // The default of a Hub outside is the relay (6.4-E): with its address
        // alone the route is the relay; with none the entry is refused, and the
        // words say the default changed, name `relay_address` and the old way.
        let by_default = parse("relay_address = \"192.0.2.30:7444\"").unwrap();
        let entry = by_default.backend("k8s").unwrap();
        assert_eq!(entry.kubernetes_agent_route(), AgentRoute::Relay);
        assert_eq!(
            entry.kubernetes_relay().map(|r| r.address),
            Some("192.0.2.30:7444".parse().unwrap())
        );
        parse("relay_connect_timeout = \"5s\"\nrelay_address = \"192.0.2.30:7444\"").unwrap();
        let plain = kubernetes(by_token);
        for part in [
            "relay by default",
            "`relay_address`",
            "`agent_route = \"direct\"` keeps the earlier way",
        ] {
            refused(&plain, "backends[k8s].relay_address", part);
        }
        refused(
            &kubernetes(&format!("{by_token}\nrelay_connect_timeout = \"5s\"")),
            "backends[k8s].relay_address",
            "relay by default",
        );
        // A kubeconfig-only entry outside with no route is refused as well.
        refused(
            &kubernetes("api_kubeconfig = \"kubeconfig\""),
            "backends[k8s].relay_address",
            "relay by default",
        );
        // With several entries, the refusal names the one that lacks a route.
        let two = format!(
            "{}\n[[backends]]\nname = \"k8s-two\"\nkind = \"kubernetes\"\nnamespace = \"two\"\n\
             volume_claim = \"two\"\nagent_image = \"registry.example.com/a@sha256:{DIGEST}\"\n\
             architecture = \"arm64\"\nmax_instances = 5\nmax_memory = \"1GiB\"\n{by_token}\n",
            kubernetes(&format!("{by_token}\nrelay_address = \"192.0.2.30:7444\""))
        );
        let message = error_of(&kubernetes_alone(&two));
        assert!(
            message.contains("backends[k8s-two].relay_address")
                && !message.contains("backends[k8s].relay_address"),
            "{message}"
        );
        // A Hub inside loads with no route key at all, and dials the pods.
        let inside = HubConfig::parse(&kubernetes("")).unwrap();
        assert_eq!(
            inside.backend("k8s").unwrap().kubernetes_agent_route(),
            AgentRoute::Direct
        );
        // An explicit `direct` keeps working unchanged.
        let direct = parse("agent_route = \"direct\"").unwrap();
        let entry = direct.backend("k8s").unwrap();
        assert_eq!(entry.kubernetes_agent_route(), AgentRoute::Direct);
        assert_eq!(entry.kubernetes_relay(), None);
        // The relay, with its address and the default wait.
        let relay = parse("agent_route = \"relay\"\nrelay_address = \"192.0.2.30:7444\"").unwrap();
        let entry = relay.backend("k8s").unwrap();
        assert_eq!(entry.kubernetes_agent_route(), AgentRoute::Relay);
        assert_eq!(
            entry.kubernetes_relay(),
            Some(KubernetesRelay {
                address: "192.0.2.30:7444".parse().unwrap(),
                connect_timeout: KUBERNETES_RELAY_CONNECT_TIMEOUT,
            })
        );
        let text = toml::to_string(&relay).unwrap();
        assert_eq!(HubConfig::parse(&text).unwrap(), relay);
        // Its own wait, an IPv6 address, and a kubeconfig in place of the token.
        let v6 = HubConfig::parse(&kubernetes_alone(&kubernetes(
            "api_kubeconfig = \"kubeconfig\"\nagent_route = \"relay\"\nrelay_address = \
             \"[2001:db8::30]:7444\"\nrelay_connect_timeout = \"30s\"",
        )))
        .unwrap();
        let relay = v6.backend("k8s").unwrap().kubernetes_relay().unwrap();
        assert_eq!(relay.address, "[2001:db8::30]:7444".parse().unwrap());
        assert_eq!(relay.connect_timeout, Duration::from_secs(30));
        // Loopback is allowed (a node port on the Hub's own host); a name is not.
        parse("agent_route = \"relay\"\nrelay_address = \"127.0.0.1:30444\"").unwrap();
        // `relay` needs its address.
        refused(
            &kubernetes(&format!("{by_token}\nagent_route = \"relay\"")),
            "backends[k8s].relay_address",
            "required with `agent_route = \"relay\"`",
        );
        for bad in [
            "relay.example.com:7444",
            "192.0.2.30",
            "192.0.2.30:0",
            "192.0.2.30:70000",
            "0.0.0.0:7444",
            "[::]:7444",
            "224.0.0.1:7444",
            "https://192.0.2.30:7444",
            "",
            "2001:db8::30:7444",
        ] {
            refused(
                &kubernetes(&format!(
                    "{by_token}\nagent_route = \"relay\"\nrelay_address = \"{bad}\""
                )),
                "backends[k8s].relay_address",
                "relay's exposed address",
            );
        }
        // The address and the wait mean nothing for `direct`.
        refused(
            &kubernetes(&format!(
                "{by_token}\nagent_route = \"direct\"\nrelay_address = \"192.0.2.30:7444\""
            )),
            "backends[k8s].relay_address",
            "only with `agent_route = \"relay\"`",
        );
        refused(
            &kubernetes(&format!(
                "{by_token}\nagent_route = \"direct\"\nrelay_connect_timeout = \"5s\""
            )),
            "backends[k8s].relay_connect_timeout",
            "only with `agent_route = \"relay\"`",
        );
        for wait in ["0s", "121s", "10m"] {
            refused(
                &kubernetes(&format!(
                    "{by_token}\nagent_route = \"relay\"\nrelay_address = \"192.0.2.30:7444\"\n\
                     relay_connect_timeout = \"{wait}\""
                )),
                "backends[k8s].relay_connect_timeout",
                "more than 0 and at most 120s",
            );
        }
        // Another route is no route.
        assert!(parse("agent_route = \"tunnel\"").is_err());
        assert!(parse("agent_route = \"dial_out\"").is_err());
        // A Hub inside dials the pods itself: none of the three is its.
        for extra in [
            "agent_route = \"direct\"",
            "agent_route = \"relay\"\nrelay_address = \"192.0.2.30:7444\"",
        ] {
            refused(
                &kubernetes(extra),
                "backends[k8s].agent_route",
                "only for a Hub outside",
            );
        }
        refused(
            &kubernetes("relay_address = \"192.0.2.30:7444\""),
            "backends[k8s].relay_address",
            "only for a Hub outside",
        );
        // On another kind, refused as every key of the kind is.
        refused(
            &format!(
                "{MINIMAL}\n[[backends]]\nname = \"default\"\nkind = \"systemd\"\ndefault = \
                 true\nagent_route = \"relay\"\n"
            ),
            "backends[default].agent_route",
            "only for a backend of kind `kubernetes`",
        );
    }

    /// [6.4-I] A Hub outside may name a kubeconfig in place of the three
    /// keys (C98): a file under the keys directory and, optionally, the
    /// context. It is not taken beside any of the three, the context is
    /// not taken without it, and either form makes the Hub outside.
    #[test]
    fn a_hub_outside_may_name_a_kubeconfig_in_place_of_the_three_keys() {
        let by_file = "api_kubeconfig = \"kubeconfig\"\nagent_route = \"direct\"";
        let config = HubConfig::parse(&kubernetes_alone(&kubernetes(by_file))).unwrap();
        let entry = config.backend("k8s").unwrap();
        assert!(entry.api_outside());
        assert!(config.kubernetes_outside());
        assert_eq!(entry.kubernetes_api(Path::new("/k")), None);
        assert_eq!(
            entry.kubernetes_kubeconfig(Path::new("/etc/openseat/keys")),
            Some(KubernetesKubeconfig {
                file: Path::new("/etc/openseat/keys/kubeconfig").to_owned(),
                context: None,
            })
        );
        let named = HubConfig::parse(&kubernetes_alone(&kubernetes(&format!(
            "{by_file}\napi_context = \"hub-outside\""
        ))))
        .unwrap();
        assert_eq!(
            named
                .backend("k8s")
                .unwrap()
                .kubernetes_kubeconfig(Path::new("/k"))
                .unwrap()
                .context
                .as_deref(),
            Some("hub-outside")
        );
        let text = toml::to_string(&named).unwrap();
        assert_eq!(HubConfig::parse(&text).unwrap(), named);
        let inside = HubConfig::parse(&kubernetes("")).unwrap();
        assert_eq!(
            inside
                .backend("k8s")
                .unwrap()
                .kubernetes_kubeconfig(Path::new("/k")),
            None
        );

        for (beside, key) in [
            ("api_server = \"https://192.0.2.20:6443\"", "api_server"),
            ("api_ca_file = \"ca.crt\"", "api_ca_file"),
            ("api_token_file = \"token\"", "api_token_file"),
        ] {
            refused(
                &kubernetes(&format!("{by_file}\n{beside}")),
                &format!("backends[k8s].{key}"),
                "one or the other",
            );
        }
        refused(
            &kubernetes("api_context = \"hub-outside\""),
            "backends[k8s].api_context",
            "api_kubeconfig",
        );
        refused(
            &kubernetes(
                "api_server = \"https://192.0.2.20:6443\"\napi_ca_file = \"ca\"\n\
                 api_token_file = \"t\"\napi_context = \"c\"\nagent_route = \"direct\"",
            ),
            "backends[k8s].api_context",
            "api_kubeconfig",
        );
        for bad in ["/etc/kubeconfig", "../kubeconfig", "a/../../kubeconfig", ""] {
            refused(
                &kubernetes(&format!(
                    "api_kubeconfig = \"{bad}\"\nagent_route = \"direct\""
                )),
                "backends[k8s].api_kubeconfig",
                "keys directory",
            );
        }
        refused(
            &kubernetes(&format!("{by_file}\napi_context = \" \"")),
            "backends[k8s].api_context",
            "must name a context",
        );
        // On another kind, refused as every key of the kind is.
        refused(
            &format!(
                "{MINIMAL}\n[[backends]]\nname = \"default\"\nkind = \"systemd\"\ndefault = \
                 true\napi_kubeconfig = \"kubeconfig\"\n"
            ),
            "backends[default].api_kubeconfig",
            "only for a backend of kind `kubernetes`",
        );
        // One entry by a kubeconfig and one by the three keys are both
        // outside; one inside beside one by a kubeconfig is refused.
        let second = format!(
            "{}\n[[backends]]\nname = \"k8s-two\"\nkind = \"kubernetes\"\nnamespace = \"two\"\n\
             volume_claim = \"two\"\nagent_image = \"registry.example.com/a@sha256:{DIGEST}\"\n\
             architecture = \"arm64\"\nmax_instances = 5\nmax_memory = \"1GiB\"\n",
            kubernetes(by_file)
        );
        refused(
            &second,
            "backends[k8s-two].api_server",
            "every `kubernetes` backend",
        );
        HubConfig::parse(&kubernetes_alone(&format!(
            "{second}api_server = \"https://192.0.2.20:6443\"\napi_ca_file = \"ca\"\n\
             api_token_file = \"t\"\nagent_route = \"direct\"\n"
        )))
        .unwrap();
    }

    #[test]
    fn a_kubernetes_entry_without_a_required_key_or_with_a_bad_one_is_refused() {
        for key in [
            "namespace",
            "volume_claim",
            "agent_image",
            "architecture",
            "max_instances",
            "max_memory",
        ] {
            refused(
                &kubernetes_without(key),
                &format!("backends[k8s].{key}"),
                "required",
            );
        }
        refused(
            &kubernetes("").replace("amd64", "riscv"),
            "backends[k8s].architecture",
            "amd64",
        );
        refused(
            &kubernetes("").replace("@sha256:", ":"),
            "backends[k8s].agent_image",
            "digest",
        );
        refused(
            &kubernetes("").replace("openseat-content", "Open Seat"),
            "backends[k8s].namespace",
            "name the cluster accepts",
        );
        refused(
            &kubernetes("space_uids = [5, 1]"),
            "backends[k8s].space_uids",
            "first and last",
        );
        refused(
            &kubernetes("space_uids = [100, 200]\nbuild_uids = [150, 250]"),
            "backends[k8s].build_uids",
            "overlap",
        );
        refused(
            &kubernetes("build_uids = [170000, 170000]\n[builds]\nconcurrent = 2"),
            "backends[k8s].build_uids",
            "builds.concurrent",
        );
        refused(
            &kubernetes("pod_template_file = \"pod.yaml\""),
            "backends[k8s].pod_template_file",
            "absolute",
        );
        refused(
            &kubernetes("start_timeout_floor = \"0s\""),
            "backends[k8s].start_timeout_floor",
            "more than 0",
        );
        // The ids belong to the Hub: a second entry may not differ.
        let second = format!(
            "{}\n[[backends]]\nname = \"k8s-two\"\nkind = \"kubernetes\"\nnamespace = \"two\"\n\
             volume_claim = \"two\"\nagent_image = \"registry.example.com/a@sha256:{DIGEST}\"\n\
             architecture = \"arm64\"\nmax_instances = 5\nmax_memory = \"1GiB\"\n",
            kubernetes("")
        );
        HubConfig::parse(&second).unwrap();
        // One backend, one namespace (C28); a namespace is a label.
        refused(
            &second.replace("namespace = \"two\"", "namespace = \"openseat-content\""),
            "backends[k8s-two].namespace",
            "another `kubernetes` backend",
        );
        refused(
            &kubernetes("").replace("openseat-content", "a.b"),
            "backends[k8s].namespace",
            "namespace",
        );
        refused(
            &format!("{second}space_uids = [200000, 200100]\n"),
            "backends[k8s-two].space_uids",
            "same on every",
        );
    }

    #[test]
    fn the_keys_of_a_kubernetes_entry_are_refused_on_any_other_kind() {
        let text = format!(
            "{MINIMAL}\n[[backends]]\nname = \"default\"\nkind = \"systemd\"\ndefault = true\nnamespace = \"x\"\n"
        );
        refused(
            &text,
            "backends[default].namespace",
            "only for a backend of kind `kubernetes`",
        );
        let text = format!(
            "{MINIMAL}\n[[backends]]\nname = \"default\"\nkind = \"process\"\ndefault = true\nspace_uids = [1, 2]\n"
        );
        refused(&text, "backends[default].space_uids", "kubernetes");
        // `max_instances` stays refused for the kinds that count in `[limits]`.
        let text = format!(
            "{MINIMAL}\n[[backends]]\nname = \"default\"\nkind = \"systemd\"\ndefault = true\nmax_instances = 3\n"
        );
        refused(
            &text,
            "backends[default].max_instances",
            "counts in [limits]",
        );
    }

    #[test]
    fn the_commented_podman_entry_and_image_of_the_example_are_accepted() {
        let start = EXAMPLE.find("#   name = \"containers\"").unwrap();
        let (before, block) = EXAMPLE.split_at(start - "#   [[backends]]\n".len());
        let enabled: String = block
            .lines()
            .map(|line| line.strip_prefix("#   ").unwrap_or(line))
            .collect::<Vec<_>>()
            .join("\n");
        let text = format!(
            "{before}[[backends]]\nname = \"default\"\nkind = \"systemd\"\ndefault = true\n\n{enabled}\n"
        );
        let config = HubConfig::parse(&text).unwrap_or_else(|e| panic!("{e}\n{text}"));
        let entry = config.backend("containers").unwrap();
        // The defaults, each written out: the default of the volumes'
        // groups is not a value of the key's, but what is taken for none.
        let written = PodmanConfig {
            volume_gids: Some(crate::podman::DEFAULT_VOLUME_GIDS.into()),
            ..PodmanConfig::default()
        };
        assert_eq!(entry.podman.as_ref(), Some(&written));
        assert_eq!(
            written.volume_group_ids(),
            PodmanConfig::default().volume_group_ids()
        );
        assert_eq!(config.images.len(), 1);
        assert_eq!(config.images[0].r[0].version, "4.4");
        assert_eq!(config.images[0].r_platform.as_deref(), Some("noble"));
    }

    /// The refusals the plan's test of piece 4.3-D names: a second
    /// `podman` entry, an id range outside 1,000 to 65,535 or holding
    /// 65,534 (C125(2)), overlapping
    /// ranges, a `podman` entry without an image, and a build cache
    /// strategy other than `none`.
    #[test]
    fn what_a_podman_entry_may_not_be_is_refused_at_start() {
        let second = podman("\n[[backends]]\nname = \"more\"\nkind = \"podman\"\n");
        refused(
            &second,
            "backends",
            "at most one backend may be of kind `podman`; 2 are",
        );
        for (range, at) in [
            ("space_uids = [0, 100]", "space_uids"),
            ("space_uids = [999, 2000]", "space_uids"),
            ("space_uids = [65535, 65536]", "space_uids"),
            ("build_uids = [0, 9]", "build_uids"),
            ("build_uids = [65535, 70000]", "build_uids"),
        ] {
            refused(
                &podman_with(range),
                &format!("backends[containers].podman.{at}"),
                "within 1000 to 65535",
            );
        }
        // `nobody`'s id in most images (C125(2)).
        refused(
            &podman_with("space_uids = [10000, 65534]"),
            "backends[containers].podman.space_uids",
            "holds 65534",
        );
        refused(
            &podman_with("space_uids = [10000, 60000]\nbuild_uids = [59000, 59999]"),
            "backends[containers].podman",
            "overlap",
        );
        refused(
            &podman_with("space_uids = [9500, 9600]"),
            "backends[containers].podman",
            "overlap",
        );
        let without_image = format!("{MINIMAL}{}", &PODMAN[..PODMAN.find("[[images]]").unwrap()]);
        refused(
            &without_image,
            "images",
            "add at least one [[images]] entry",
        );
        // No build cache strategy is a backend's: it is the whole Hub's
        // (`the_cache_strategies_of_this_release`).
        let err = error_of(&podman_with("cache_strategy = \"shared\""));
        assert!(err.contains("unknown field"), "{err}");
        refused(
            &format!("{}\n[cache]\nstrategy = \"shared\"\n", podman("")),
            "`shared`",
            "is not in this release",
        );
    }

    #[test]
    fn the_id_ranges_fit_the_set_up_and_the_builds() {
        refused(
            &podman_with("space_uids = [10000, 60001]"),
            "backends[containers].podman.space_uids",
            "holds 50002 ids, and at most 50001 are allowed",
        );
        HubConfig::parse(&podman_with("space_uids = [10000, 60000]")).unwrap();
        refused(
            &podman_with("build_uids = [9000, 10000]"),
            "backends[containers].podman.build_uids",
            "holds 1001 ids, and at most 1000 are allowed",
        );
        refused(
            &podman_with("space_uids = [2000, 1500]"),
            "backends[containers].podman.space_uids",
            "the first not greater than the last",
        );
        // Two builds run at once by default: two ids.
        refused(
            &podman_with("build_uids = [9000, 9000]"),
            "backends[containers].podman.build_uids",
            "fewer than builds.concurrent (2)",
        );
        HubConfig::parse(&podman_with("build_uids = [9000, 9001]")).unwrap();
    }

    #[test]
    fn the_containers_of_a_podman_entry_fit_one_list_of_the_runtime() {
        // 2 × (452 + 4 + 2) + 32 = 948 is over 936; 2 × (446 + 4 + 2) +
        // 32 = 936 is not.
        let over = podman("").replacen(
            "[[interpreters.python]]",
            "[limits]\nhost_instances = 452\n\n[[interpreters.python]]",
            1,
        );
        let err = error_of(&over);
        for part in [
            "backends[containers].podman",
            "2 × (limits.host_instances 452 + limits.concurrent_runs 4 + builds.concurrent 2) + 32 = 948",
            "more than 936",
            "a failed clean-up may leave",
        ] {
            assert!(err.contains(part), "`{part}` in: {err}");
        }
        let at = over.replacen("host_instances = 452", "host_instances = 446", 1);
        HubConfig::parse(&at).unwrap();
        // The same limits without a `podman` entry are not refused.
        HubConfig::parse(&with("limits", "host_instances = 452")).unwrap();
        // The cap is the one the client of the runtime holds to.
        assert_eq!(PODMAN_MAX_CONTAINERS, 936);
    }

    #[test]
    fn podman_settings_are_checked_and_belong_to_a_podman_entry() {
        let on_systemd = MINIMAL.to_owned()
            + "\n[[backends]]\nname = \"default\"\nkind = \"systemd\"\ndefault = true\n\
               [backends.podman]\nruntime_user = \"x\"\n";
        refused(
            &on_systemd,
            "backends[default].podman",
            "only for a backend of kind `podman`",
        );
        for (line, key, part) in [
            ("socket = \"run/podman.sock\"", "socket", "absolute path"),
            ("runtime_user = \"Root User\"", "runtime_user", "user name"),
            ("api_timeout = \"0s\"", "api_timeout", "from 1s to 10m"),
            ("api_timeout = \"11m\"", "api_timeout", "from 1s to 10m"),
            (
                "accept_version = \"v5; rm\"",
                "accept_version",
                "a version as Podman writes it",
            ),
            // What the set-up refuses is refused when the file is read,
            // by the set-up's own functions (C125(3)).
            (
                "runtime_user = \"root\"",
                "runtime_user",
                "a user of its own",
            ),
            (
                "runtime_user = \"openseat\"",
                "runtime_user",
                "a user of its own",
            ),
            (
                "runtime_user = \"nobody\"",
                "runtime_user",
                "a user of its own",
            ),
            (
                "socket = \"/run/podman/podman.sock\"",
                "socket",
                "a directory of its own directly under /run",
            ),
            (
                "socket = \"/run/openseat/podman.sock\"",
                "socket",
                "a directory of its own directly under /run",
            ),
            (
                "socket = \"/run/openseat-podman/../podman.sock\"",
                "socket",
                "no `.` or `..`",
            ),
            (
                "socket = \"/run/openseat-ctr/podman.sock\"",
                "socket",
                "is or holds",
            ),
        ] {
            refused(
                &podman_with(line),
                &format!("backends[containers].podman.{key}"),
                part,
            );
        }
        // Beside `process`, which must be alone (C20).
        let beside = MINIMAL.to_owned()
            + "\n[[backends]]\nname = \"default\"\nkind = \"process\"\ndefault = true\n\
               [[backends]]\nname = \"c\"\nkind = \"podman\"\n"
            + &PODMAN[PODMAN.find("[[images]]").unwrap()..];
        refused(&beside, "backends", "must be the only backend");
        // A name the set-up accepts is accepted here too: one rule.
        HubConfig::parse(&podman_with("runtime_user = \"_podman\"")).unwrap();
        // The Hub's data inside the kind's trees, as written.
        refused(
            &podman("").replacen(
                "[server]\n",
                "[server]\ndata_dir = \"/var/lib/openseat-podman/hub\"\n",
                1,
            ),
            "server",
            "are inside one another",
        );
    }

    #[test]
    fn images_are_checked() {
        let image = |lines: &str| {
            podman("").replacen(
                "reference = \"localhost/openseat/python:2026-11\"",
                &format!("reference = \"localhost/openseat/python:2026-11\"\n{lines}"),
                1,
            )
        };
        let config = HubConfig::parse(&image(
            "r_platform = \"jammy\"\ntools = { quarto = \"/opt/quarto/bin\" }",
        ))
        .unwrap();
        assert_eq!(
            config.images[0].tools.get("quarto").map(PathBuf::as_path),
            Some(Path::new("/opt/quarto/bin"))
        );
        refused(
            &image("tools = { quarto = \"bin\" }"),
            "images[default].tools.quarto",
            "absolute",
        );
        refused(
            &image("tools = { Quarto = \"/opt/q\" }"),
            "images[default].tools",
            "lower-case",
        );
        refused(
            &image("r_platform = \"a/b\""),
            "images[default].r_platform",
            "one path segment",
        );
        let twice = podman("\n[[images]]\nname = \"default\"\nreference = \"x:1\"\n");
        refused(&twice, "images", "the name `default` is used twice");
        let bad_name = podman("\n[[images]]\nname = \"Big\"\nreference = \"x:1\"\n");
        refused(&bad_name, "images", "lower-case letters");
        // The documented forms only, and no credentials (C125(3)).
        for reference in [
            "a b",
            "localhost/openseat/python",
            "user:secret@registry.example/team/python:1",
            "https://registry.example/python:1",
        ] {
            let bad_ref = podman(&format!(
                "\n[[images]]\nname = \"two\"\nreference = \"{reference}\"\n"
            ));
            refused(
                &bad_ref,
                "images[two].reference",
                "forms the documentation lists",
            );
        }
        // At most sixteen entries (C125(7)).
        let many = |n: usize| {
            podman(
                &(1..n)
                    .map(|i| format!("\n[[images]]\nname = \"i{i}\"\nreference = \"x:{i}\"\n"))
                    .collect::<String>(),
            )
        };
        HubConfig::parse(&many(crate::podman::MAX_IMAGES)).unwrap();
        refused(
            &many(crate::podman::MAX_IMAGES + 1),
            "images",
            "at most 16 are allowed",
        );
        let bad_version = podman(
            "\n[[images]]\nname = \"two\"\nreference = \"x:1\"\n[[images.python]]\nversion = \"3.x\"\npath = \"/p\"\n",
        );
        refused(
            &bad_version,
            "images[two].python",
            "numbers separated by dots",
        );
    }

    /// `[[images]] rust` is held to the rules of `[[interpreters.rust]]`, when
    /// the file is read, and its builds to the least memory of theirs.
    #[test]
    fn an_image_entry_with_rust_is_checked_when_the_file_is_read() {
        let with = |list: &str| {
            podman(&format!(
                "\n[[images]]\nname = \"two\"\nreference = \"x:1\"\nrust = [{list}]\n"
            ))
        };
        let cargo = "{ version = \"1.97\", path = \"/opt/rust/bin/cargo\" }";
        let config = HubConfig::parse(&with(cargo)).unwrap();
        assert_eq!(config.images[1].rust[0].version, "1.97");
        assert!(config.images[0].rust.is_empty());
        // An entry without it is written as before.
        assert!(!toml::to_string(&config.images[0]).unwrap().contains("rust"));
        let key = "images[two].rust";
        refused(
            &with("{ version = \"1.97\", path = \"/opt/rust/bin/rustup\" }"),
            key,
            "a toolchain's own `cargo`",
        );
        refused(
            &with("{ version = \"1.97\", path = \"/opt/../bin/cargo\" }"),
            key,
            "plain absolute path",
        );
        refused(
            &with("{ version = \"1.97\", path = \"bin/cargo\" }"),
            key,
            "absolute",
        );
        refused(
            &with("{ version = \"stable\", path = \"/opt/rust/bin/cargo\" }"),
            key,
            "must be a release",
        );
        refused(&with(&format!("{cargo}, {cargo}")), key, "listed twice");
        let little = with(cargo) + "\n[builds]\nmemory = \"128MiB\"\n";
        refused(&little, "builds.rust.memory", "at least 256MiB");
    }

    /// What the chart writes (`hub-config.yaml`): one entry of kind
    /// `kubernetes`, the default, and no interpreter, since the Hub's
    /// image holds none. A real cluster showed the Hub refusing it.
    #[test]
    fn a_hub_of_kubernetes_alone_needs_no_interpreters_of_the_host() {
        let without = MINIMAL.replacen(
            "[[interpreters.python]]\nversion = \"3.12\"\npath = \"/usr/bin/python3.12\"\n",
            "",
            1,
        );
        assert_ne!(without, MINIMAL);
        let entry = format!(
            "\n[[backends]]\nname = \"k8s\"\nkind = \"kubernetes\"\ndefault = true\n\
             namespace = \"openseat-content\"\nvolume_claim = \"openseat-data\"\n\
             agent_image = \"registry.example.com/openseat/agent@sha256:{DIGEST}\"\n\
             architecture = \"amd64\"\nmax_instances = 200\nmax_memory = \"512GiB\"\n"
        );
        let alone = format!("{without}{entry}");
        let config = HubConfig::parse(&alone).unwrap_or_else(|e| panic!("{e}\n{alone}"));
        assert!(config.interpreters.python.is_empty() && config.interpreters.r.is_empty());
        // Beside `systemd` the host's interpreters are still needed.
        let beside = format!(
            "{without}\n[[backends]]\nname = \"host\"\nkind = \"systemd\"\n{}",
            entry.replacen("default = true\n", "", 1)
        );
        refused(
            &beside,
            "interpreters",
            "at least one interpreter is required",
        );
    }

    #[test]
    fn a_hub_of_podman_alone_needs_no_interpreters_of_the_host() {
        let alone = MINIMAL.replacen(
            "[[interpreters.python]]\nversion = \"3.12\"\npath = \"/usr/bin/python3.12\"\n",
            "",
            1,
        ) + &PODMAN.replacen(
            "[[backends]]\nname = \"default\"\nkind = \"systemd\"\ndefault = true\n\n[[backends]]\nname = \"containers\"\nkind = \"podman\"\n",
            "[[backends]]\nname = \"containers\"\nkind = \"podman\"\ndefault = true\n",
            1,
        );
        let config = HubConfig::parse(&alone).unwrap_or_else(|e| panic!("{e}\n{alone}"));
        assert!(config.interpreters.python.is_empty());
        // Beside `systemd` the host's interpreters are still needed.
        let beside = MINIMAL.replacen(
            "[[interpreters.python]]\nversion = \"3.12\"\npath = \"/usr/bin/python3.12\"\n",
            "",
            1,
        ) + PODMAN;
        refused(
            &beside,
            "interpreters",
            "at least one interpreter is required",
        );
    }
}

#[cfg(test)]
mod pam_provider_tests {
    use super::*;

    const PAM: &str = "id = \"host\"\nname = \"This server's accounts\"\ntype = \"pam\"\n";

    fn hub(server: &str, providers: &[&str]) -> String {
        let mut text = format!(
            "[server]\nhub_host = \"hub.example.com\"\n{server}[content]\nmode = \"subdomain\"\n\
             domain = \"example-apps.com\"\n[[interpreters.python]]\nversion = \"3.12\"\n\
             path = \"/usr/bin/python3.12\"\n"
        );
        for provider in providers {
            text.push_str("[[auth.providers]]\n");
            text.push_str(provider);
        }
        text
    }

    fn refused(text: &str) -> String {
        HubConfig::parse(text).expect_err("refused").message
    }

    #[test]
    fn a_pam_provider_needs_no_client_and_has_the_defaults_of_the_design() {
        let config = HubConfig::parse(&hub("", &[PAM])).unwrap();
        let [host] = &config.auth.providers[..] else {
            panic!("one provider");
        };
        assert_eq!(host.kind, ProviderKind::Pam);
        assert_eq!(host.kind.as_str(), "pam");
        assert_eq!(
            host.pam_socket(),
            Path::new(crate::pam_protocol::PAM_SOCKET)
        );
        assert_eq!(host.failure_budget(), 200);
        let mut moved = host.clone();
        moved.machine_id = Some("0123abcd".to_owned());
        assert_eq!(moved.recorded_issuer(), "pam:0123abcd");
        // The machine id is not a key of the file.
        let text = hub("", &[&format!("{PAM}machine_id = \"x\"\n")]);
        assert!(HubConfig::parse(&text).is_err());
        let set = hub(
            "",
            &[&format!(
                "{PAM}socket = \"/run/openseat-pam/test.sock\"\nfailure_budget = 50\n\
                 create_accounts = [\"analysts\"]\n\
                 [auth.providers.group_map]\nanalysts = \"analysts\"\n"
            )],
        );
        let config = HubConfig::parse(&set).unwrap();
        let host = &config.auth.providers[0];
        assert_eq!(host.pam_socket(), Path::new("/run/openseat-pam/test.sock"));
        assert_eq!(host.failure_budget(), 50);
    }

    #[test]
    fn a_pam_provider_refuses_the_keys_of_other_types_and_bad_values() {
        for (extra, key) in [
            ("client_id = \"x\"\n", "client_id"),
            ("client_secret_file = \"/etc/x\"\n", "client_secret_file"),
            ("issuer = \"https://login.example.com\"\n", "issuer"),
            ("scopes = [\"openid\"]\n", "scopes"),
            ("subject_claim = \"id\"\n", "subject_claim"),
            ("username_claim = \"login\"\n", "username_claim"),
            ("socket = \"relative.sock\"\n", "socket"),
            ("failure_budget = 0\n", "failure_budget"),
        ] {
            let message = refused(&hub("", &[&format!("{PAM}{extra}")]));
            assert!(message.contains(key), "{key}: {message}");
        }
        // Only a `pam` provider takes its keys.
        let oidc = "id = \"corp\"\nname = \"Corp\"\ntype = \"oidc\"\n\
            issuer = \"https://login.example.com\"\nclient_id = \"openseat\"\n\
            client_secret_file = \"/etc/openseat/corp.secret\"\n";
        assert!(refused(&hub("", &[&format!("{oidc}failure_budget = 5\n")])).contains("pam"));
        // An `oidc` provider still needs its client.
        let without = oidc.replace("client_secret_file = \"/etc/openseat/corp.secret\"\n", "");
        assert!(refused(&hub("", &[&without])).contains("client_secret_file"));
        HubConfig::parse(&hub("", &[oidc, PAM])).unwrap();
    }

    #[test]
    fn pam_and_saml_take_none_of_each_others_keys() {
        let saml = "id = \"idp\"\nname = \"Single sign-on\"\ntype = \"saml\"\n\
            idp_metadata_file = \"/etc/openseat/saml/idp.xml\"\n";
        // Both kinds side by side, with neither a client id nor a secret.
        HubConfig::parse(&hub("", &[saml, PAM])).unwrap();
        for extra in [
            "socket = \"/run/openseat-pam/pam.sock\"\n",
            "failure_budget = 5\n",
        ] {
            let message = refused(&hub("", &[&format!("{saml}{extra}")]));
            assert!(message.contains("pam"), "{extra}: {message}");
        }
        for (extra, key) in [
            ("idp_metadata_file = \"/etc/x.xml\"\n", "idp_metadata_file"),
            ("subject = \"name_id\"\n", "subject"),
            ("groups_attribute = \"groups\"\n", "groups_attribute"),
            ("trust_email = true\n", "trust_email"),
        ] {
            let message = refused(&hub("", &[&format!("{PAM}{extra}")]));
            assert!(message.contains(key), "{key}: {message}");
        }
        // A SAML provider still refuses a client, even an empty one.
        for extra in ["client_id = \"\"\n", "client_secret_file = \"/etc/x\"\n"] {
            let message = refused(&hub("", &[&format!("{saml}{extra}")]));
            assert!(message.contains("saml"), "{extra}: {message}");
        }
    }

    #[test]
    fn a_fresh_sign_in_is_off_unless_the_operator_sets_it_on_an_oidc_or_saml_provider() {
        let oidc = "id = \"corp\"\nname = \"Corp\"\ntype = \"oidc\"\n\
            issuer = \"https://login.example.com\"\nclient_id = \"openseat\"\n\
            client_secret_file = \"/etc/openseat/corp.secret\"\n";
        let saml = "id = \"idp\"\nname = \"Single sign-on\"\ntype = \"saml\"\n\
            idp_metadata_file = \"/etc/openseat/saml/idp.xml\"\n";
        let oauth2 = "id = \"code\"\nname = \"Code\"\ntype = \"oauth2\"\n\
            authorize_url = \"https://code.example.com/authorize\"\n\
            token_url = \"https://code.example.com/token\"\n\
            userinfo_url = \"https://code.example.com/user\"\nclient_id = \"openseat\"\n\
            client_secret_file = \"/etc/openseat/code.secret\"\nscopes = [\"read:user\"]\n";
        let off = HubConfig::parse(&hub("", &[oidc, saml])).unwrap();
        assert!(off.auth.providers.iter().all(|p| !p.fresh_sign_in));
        for kind in [oidc, saml] {
            let on =
                HubConfig::parse(&hub("", &[&format!("{kind}fresh_sign_in = true\n")])).unwrap();
            assert!(on.auth.providers[0].fresh_sign_in);
        }
        for kind in [oauth2, PAM] {
            let message = refused(&hub("", &[&format!("{kind}fresh_sign_in = true\n")]));
            assert!(message.contains("fresh_sign_in"), "{message}");
        }
    }

    #[test]
    fn at_most_one_pam_provider() {
        let second = PAM.replace("\"host\"", "\"other\"");
        assert!(refused(&hub("", &[PAM, &second])).contains("only one provider"));
    }

    #[test]
    fn a_pam_provider_needs_https_unless_the_hub_is_on_this_machine() {
        let plain = "allow_insecure_cookies = true\n";
        assert!(refused(&hub(plain, &[PAM])).contains("HTTPS"));
        // TLS on the listener, or a proxy in front (the default), is HTTPS.
        HubConfig::parse(&hub("", &[PAM])).unwrap();
        HubConfig::parse(&hub(
            &format!("{plain}tls_cert = \"/etc/c.pem\"\ntls_key = \"/etc/k.pem\"\n"),
            &[PAM],
        ))
        .unwrap();
        // A loopback Hub may serve plain HTTP, if it listens on a loopback
        // address too.
        let on_loopback = format!("{plain}listen = \"127.0.0.1:8080\"\n");
        for host in ["localhost", "127.0.0.1"] {
            let text = hub(&on_loopback, &[PAM]).replace("hub.example.com", host);
            HubConfig::parse(&text).unwrap_or_else(|e| panic!("{host}: {e}"));
            // A loopback name on every address is reached from elsewhere.
            let text = hub(plain, &[PAM]).replace("hub.example.com", host);
            assert!(refused(&text).contains("loopback address"), "{host}");
        }
    }
}

#[cfg(test)]
mod database_tests {
    use super::*;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    const BASE: &str = "[server]\nhub_host = \"hub.example.com\"\n[content]\nmode = \"subdomain\"\n\
                        domain = \"example-apps.com\"\n[[interpreters.python]]\nversion = \"3.12\"\n\
                        path = \"/usr/bin/python3.12\"\n";

    fn with_database(lines: &str) -> String {
        format!("{BASE}[database]\n{lines}\n")
    }

    fn postgres(lines: &str) -> String {
        with_database(&format!(
            "kind = \"postgres\"\nhost = \"db.example.com\"\n{lines}"
        ))
    }

    fn message(text: &str) -> String {
        HubConfig::parse(text).expect_err("refused").message
    }

    /// A directory of this test's own, removed at the end.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Scratch {
            let dir =
                std::env::temp_dir().join(format!("openseat-types-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Scratch(dir)
        }

        fn file(&self, name: &str, content: &[u8], mode: u32) -> PathBuf {
            let path = self.0.join(name);
            std::fs::write(&path, content).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
            path
        }

        fn uid(&self) -> u32 {
            std::fs::metadata(&self.0).unwrap().uid()
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn reading(path: &Path, uid: u32) -> Result<Option<DatabasePassword>, ConfigError> {
        let config = DatabaseConfig {
            kind: DatabaseKind::Postgres,
            host: Some("db.example.com".into()),
            password_file: Some(path.to_owned()),
            ..DatabaseConfig::default()
        };
        config.read_password(uid)
    }

    #[test]
    fn without_the_table_the_hub_uses_sqlite_as_before() {
        let config = HubConfig::parse(BASE).unwrap();
        assert_eq!(config.database, DatabaseConfig::default());
        assert_eq!(config.database.kind, DatabaseKind::Sqlite);
        // Writing `kind = "sqlite"` alone is the same.
        let written = HubConfig::parse(&with_database("kind = \"sqlite\"")).unwrap();
        assert_eq!(written, config);
        let empty = HubConfig::parse(&with_database("")).unwrap();
        assert_eq!(empty, config);
        // And it is not written out: a file written from it reads back the same.
        let text = toml::to_string(&config).unwrap();
        assert!(!text.contains("[database]"), "{text}");
        assert_eq!(HubConfig::parse(&text).unwrap(), config);
        assert!(config.credential_files().is_empty());
    }

    #[test]
    fn with_sqlite_no_key_but_kind_is_taken() {
        for (key, value) in [
            ("host", "\"db.example.com\""),
            ("port", "5432"),
            ("name", "\"openseat\""),
            ("user", "\"openseat_hub\""),
            ("schema", "\"openseat\""),
            ("password_file", "\"/etc/openseat/database.password\""),
            ("tls", "\"verify-full\""),
            ("tls_ca_file", "\"/etc/ca.pem\""),
            ("tls_client_cert", "\"/etc/c.pem\""),
            ("tls_client_key", "\"/etc/c.key\""),
            ("pool_size", "16"),
            ("connect_timeout", "\"5s\""),
            ("statement_timeout", "\"30s\""),
            ("lock_timeout", "\"5s\""),
        ] {
            for kind in ["", "kind = \"sqlite\"\n"] {
                let text = with_database(&format!("{kind}{key} = {value}"));
                let message = message(&text);
                assert!(
                    message.contains(&format!("database.{key}")) && message.contains("postgres"),
                    "{key}: {message}"
                );
            }
        }
        // A configuration built in code is held to the same rule.
        let mut config = HubConfig::parse(BASE).unwrap();
        config.database.pool_size = 4;
        let message = config.validate().unwrap_err().message;
        assert!(message.contains("database.pool_size"), "{message}");
    }

    #[test]
    fn a_password_in_the_configuration_is_refused_by_its_key_and_never_shown() {
        for text in [
            with_database("password = \"Hunter2-secret\""),
            postgres("password = \"Hunter2-secret\""),
        ] {
            let message = message(&text);
            assert!(message.contains("database.password"), "{message}");
            assert!(message.contains("password_file"), "{message}");
            assert!(!message.contains("Hunter2"), "{message}");
        }
    }

    #[test]
    fn postgres_takes_the_defaults_of_the_design() {
        let config = HubConfig::parse(&postgres("")).unwrap();
        let d = &config.database;
        assert_eq!(d.kind, DatabaseKind::Postgres);
        assert_eq!(d.host.as_deref(), Some("db.example.com"));
        assert_eq!(d.port, 5432);
        assert_eq!(d.name, "openseat");
        assert_eq!(d.user, "openseat_hub");
        assert_eq!(d.schema, "openseat");
        assert_eq!(d.password_file, None);
        assert_eq!(d.tls, DatabaseTls::VerifyFull);
        assert_eq!(d.tls_ca_file, None);
        assert_eq!(d.pool_size, 16);
        assert_eq!(d.connect_timeout, Duration::from_secs(5));
        assert_eq!(d.statement_timeout, Duration::from_secs(30));
        assert_eq!(d.lock_timeout, Duration::from_secs(5));
        // Written out and read back, it is the same.
        let text = toml::to_string(&config).unwrap();
        assert_eq!(HubConfig::parse(&text).unwrap(), config);
        // Every key written.
        let all = postgres(
            "port = 6432\nname = \"hub\"\nuser = \"hub\"\nschema = \"hub_1\"\n\
             password_file = \"/etc/openseat/database.password\"\ntls = \"verify-ca\"\n\
             tls_ca_file = \"/etc/ca.pem\"\ntls_client_cert = \"/etc/c.pem\"\n\
             tls_client_key = \"/etc/c.key\"\npool_size = 8\nconnect_timeout = \"2s\"\n\
             statement_timeout = \"1m\"\nlock_timeout = \"3s\"",
        );
        let config = HubConfig::parse(&all).unwrap();
        assert_eq!(config.database.tls, DatabaseTls::VerifyCa);
        assert_eq!(config.database.statement_timeout, Duration::from_mins(1));
        let keys: Vec<&str> = config.credential_files().iter().map(|(k, _)| *k).collect();
        assert_eq!(keys, ["database.password_file", "database.tls_client_key"]);
    }

    #[test]
    fn what_postgres_refuses_at_load() {
        for (text, key, part) in [
            (
                with_database("kind = \"postgres\""),
                "database.host",
                "required",
            ),
            (with_database("kind = \"mysql\""), "", "unknown variant"),
            (postgres("tls = \"disable\""), "database.tls", "socket"),
            (postgres("tls = \"require\""), "", "unknown variant"),
            (
                postgres("tls_client_cert = \"/etc/c.pem\""),
                "database.tls_client_key",
                "together",
            ),
            (
                postgres("tls_client_key = \"/etc/c.key\""),
                "database.tls_client_cert",
                "together",
            ),
            (
                postgres("password_file = \"database.password\""),
                "database.password_file",
                "absolute",
            ),
            (
                postgres("schema = \"Open Seat\""),
                "database.schema",
                "lower-case",
            ),
            (postgres("schema = \"\""), "database.schema", "lower-case"),
            (postgres("name = \"\""), "database.name", "1 to 63"),
            (postgres("user = \"a\\nb\""), "database.user", "control"),
            (postgres("port = 0"), "database.port", "1 to 65535"),
            (postgres("pool_size = 1"), "database.pool_size", "from 3"),
            (postgres("pool_size = 2"), "database.pool_size", "from 3"),
            (
                postgres("statement_timeout = \"0s\""),
                "database.statement_timeout",
                "1s",
            ),
            (postgres("pooler = \"transaction\""), "", "unknown field"),
            // No URL or connection options, which may carry a password
            // (stage 5, C57(5)).
            (
                with_database("kind = \"postgres\"\nhost = \"postgres://hub:secret@db/hub\""),
                "database.host",
                "not a URL",
            ),
            (
                with_database("kind = \"postgres\"\nhost = \"hub@db\""),
                "database.host",
                "not a URL",
            ),
            (
                postgres("name = \"hub password=secret\""),
                "database.name",
                "not a URL",
            ),
            (
                postgres("user = \"hub password=x\""),
                "database.user",
                "not a URL",
            ),
            (postgres("user = \"a=b\""), "database.user", "not a URL"),
        ] {
            let message = message(&text);
            assert!(
                message.contains(key) && message.contains(part),
                "expected `{key}` and `{part}` in: {message}"
            );
        }
        // TLS may be off for a socket directory.
        let config = HubConfig::parse(&with_database(
            "kind = \"postgres\"\nhost = \"/run/postgresql\"\ntls = \"disable\"",
        ))
        .unwrap();
        assert_eq!(config.database.tls, DatabaseTls::Disable);
    }

    #[test]
    fn the_password_file_loses_one_line_end_and_nothing_else() {
        let scratch = Scratch::new("password");
        let uid = scratch.uid();
        for (content, want) in [
            (&b"s3cret\r\n"[..], "s3cret"),
            (b"s3cret\n", "s3cret"),
            (b"s3cret", "s3cret"),
            (b"s3cret\n\n", "s3cret\n"),
            (b" s3 cret \n", " s3 cret "),
            (b"s3cret\r", "s3cret\r"),
        ] {
            let path = scratch.file("pw", content, 0o600);
            let read = reading(&path, uid).unwrap().unwrap();
            assert_eq!(read.expose(), want, "{content:?}");
        }
        let path = scratch.file("pw", b"s3cret\n", 0o400);
        assert_eq!(reading(&path, uid).unwrap().unwrap().expose(), "s3cret");
        // Without the key, no password.
        assert_eq!(DatabaseConfig::default().read_password(uid).unwrap(), None);
        // It is never formatted.
        let read = reading(&path, uid).unwrap().unwrap();
        assert!(!format!("{read:?}").contains("s3cret"));
    }

    #[test]
    fn a_password_file_others_can_read_is_refused_by_its_key_and_never_shown() {
        let scratch = Scratch::new("refused");
        let uid = scratch.uid();
        let secret = b"Very-Secret-Value\n";
        let group = scratch.file("group", secret, 0o640);
        let world = scratch.file("world", secret, 0o604);
        let writable = scratch.file("writable", secret, 0o620);
        let fine = scratch.file("fine", secret, 0o600);
        let link_to_group = scratch.0.join("link-to-group");
        std::os::unix::fs::symlink(&group, &link_to_group).unwrap();
        let link_to_fine = scratch.0.join("link-to-fine");
        std::os::unix::fs::symlink(&fine, &link_to_fine).unwrap();
        let empty = scratch.file("empty", b"\n", 0o600);
        let zero = scratch.file("zero", b"a\0b", 0o600);
        let not_utf8 = scratch.file("bytes", b"\xff\xfe", 0o600);
        let too_big = scratch.file("big", &[b'a'; 5000], 0o600);
        for (path, owner, part) in [
            (&group, uid, "chmod 600"),
            (&world, uid, "chmod 600"),
            (&writable, uid, "chmod 600"),
            (&link_to_group, uid, "chmod 600"),
            (&fine, uid.wrapping_add(1), "another user"),
            (&scratch.0, uid, "not a file"),
            (&scratch.0.join("absent"), uid, "cannot be opened"),
            (&empty, uid, "empty"),
            (&zero, uid, "zero byte"),
            (&not_utf8, uid, "UTF-8"),
            (&too_big, uid, "larger"),
        ] {
            // A file of root's is taken; only a test as root could show
            // another owner, so the test asks as another Hub user.
            if owner != uid && uid == 0 {
                continue;
            }
            let message = reading(path, owner).unwrap_err().message;
            assert!(
                message.contains("database.password_file") && message.contains(part),
                "expected `{part}` in: {message}"
            );
            assert!(!message.contains("Very-Secret"), "{message}");
        }
        // A link to a file only its owner can read is followed and taken,
        // as Kubernetes mounts its secrets.
        let read = reading(&link_to_fine, uid).unwrap().unwrap();
        assert_eq!(read.expose(), "Very-Secret-Value");
    }

    /// A named pipe, or a link to one, is refused at once: opening it
    /// would wait for a writer and hang the start.
    #[test]
    fn a_named_pipe_is_refused_without_waiting_for_a_writer() {
        let scratch = Scratch::new("fifo");
        let uid = scratch.uid();
        let fifo = scratch.0.join("pipe");
        let made = std::process::Command::new("mkfifo")
            .arg("-m")
            .arg("600")
            .arg(&fifo)
            .status()
            .unwrap();
        assert!(made.success());
        let link = scratch.0.join("link-to-pipe");
        std::os::unix::fs::symlink(&fifo, &link).unwrap();
        for path in [fifo, link] {
            let (done, answer) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let _ = done.send(reading(&path, uid).map(|_| ()).unwrap_err().message);
            });
            let message = answer
                .recv_timeout(std::time::Duration::from_secs(10))
                .expect("the pipe was refused without waiting");
            assert!(
                message.contains("database.password_file") && message.contains("not a file"),
                "{message}"
            );
        }
    }

    #[test]
    fn the_client_key_is_checked_as_the_password_file() {
        let scratch = Scratch::new("key");
        let uid = scratch.uid();
        let mut config = HubConfig::parse(&postgres(
            "tls_client_cert = \"/etc/c.pem\"\ntls_client_key = \"/etc/c.key\"",
        ))
        .unwrap()
        .database;
        config.tls_client_key = Some(scratch.file("key", b"KEY", 0o640));
        let message = config.check_client_key(uid).unwrap_err().message;
        assert!(message.contains("database.tls_client_key"), "{message}");
        config.tls_client_key = Some(scratch.file("key", b"KEY", 0o600));
        config.check_client_key(uid).unwrap();
        config.tls_client_key = None;
        config.check_client_key(uid).unwrap();
    }

    #[test]
    fn a_node_name_follows_its_rule_and_the_cluster_keys_their_bounds() {
        let node = |name: &str| format!("{}[node]\nname = \"{name}\"\n", postgres(""));
        for good in ["a", "node-1", "hub-east-2", &"n".repeat(40)] {
            let config = HubConfig::parse(&node(good)).unwrap();
            assert_eq!(config.node.name.as_deref(), Some(good));
        }
        for bad in [
            "",
            "Node",
            "node_1",
            "node.example",
            "nöde",
            &"n".repeat(41),
        ] {
            let message = message(&node(bad));
            assert!(message.contains("node.name"), "{bad}: {message}");
        }
        // On SQLite the name may be set too.
        let sqlite = format!("{BASE}[node]\nname = \"one\"\n");
        assert_eq!(
            HubConfig::parse(&sqlite).unwrap().node.name.as_deref(),
            Some("one")
        );
        let cluster = |line: &str| format!("{}[cluster]\n{line}\n", postgres(""));
        let config = HubConfig::parse(&cluster(
            "node_timeout = \"45s\"\nrun_grace = \"2m\"\npoll_interval = \"1s\"",
        ))
        .unwrap();
        assert_eq!(config.cluster.node_timeout, Duration::from_secs(45));
        assert_eq!(config.cluster.run_grace, Duration::from_secs(120));
        assert_eq!(config.cluster.poll_interval, Duration::from_secs(1));
        let defaults = HubConfig::parse(&postgres("")).unwrap().cluster;
        assert_eq!(defaults.node_timeout, Duration::from_secs(30));
        assert_eq!(defaults.run_grace, Duration::from_secs(300));
        assert_eq!(defaults.poll_interval, Duration::from_secs(2));
        for (line, key) in [
            ("node_timeout = \"24s\"", "cluster.node_timeout"),
            ("node_timeout = \"2h\"", "cluster.node_timeout"),
            ("run_grace = \"119s\"", "cluster.run_grace"),
            ("run_grace = \"2d\"", "cluster.run_grace"),
            ("poll_interval = \"100ms\"", "cluster.poll_interval"),
            ("poll_interval = \"2m\"", "cluster.poll_interval"),
        ] {
            let message = message(&cluster(line));
            assert!(message.contains(key), "{line}: {message}");
        }
        assert!(HubConfig::parse(&cluster("unknown = 1")).is_err());
    }

    #[test]
    fn the_balancer_cookie_holds_a_node_s_name_unless_traefik_s_value_is_asked_for() {
        let cluster = |lines: &str| format!("{}[cluster]\n{lines}\n", postgres(""));
        let named = HubConfig::parse(&cluster("balancer_cookie = \"openseat_lb\"")).unwrap();
        assert_eq!(
            named.cluster.balancer_cookie_value,
            BalancerCookieValue::Node
        );
        let traefik = HubConfig::parse(&cluster(
            "balancer_cookie = \"openseat_lb\"\nbalancer_cookie_value = \"traefik\"",
        ))
        .unwrap();
        assert_eq!(
            traefik.cluster.balancer_cookie_value,
            BalancerCookieValue::Traefik
        );
        // Written back, it is read the same.
        let written = toml::to_string(&traefik).unwrap();
        assert!(
            written.contains("balancer_cookie_value = \"traefik\""),
            "{written}"
        );
        // Without a cookie's name there is nothing to set.
        let alone = message(&cluster("balancer_cookie_value = \"traefik\""));
        assert!(alone.contains("cluster.balancer_cookie_value"), "{alone}");
        assert!(
            HubConfig::parse(&cluster(
                "balancer_cookie = \"a\"\nbalancer_cookie_value = \"nginx\""
            ))
            .is_err()
        );
        // Not on SQLite, which has one node.
        let message = message(&format!(
            "{BASE}[cluster]\nbalancer_cookie_value = \"traefik\"\n"
        ));
        assert!(
            message.contains("cluster.balancer_cookie_value"),
            "{message}"
        );
    }

    #[test]
    fn the_cluster_table_is_refused_on_sqlite_when_it_sets_anything() {
        for line in [
            "node_timeout = \"30s\"",
            "run_grace = \"5m\"",
            "poll_interval = \"2s\"",
        ] {
            for database in ["", "[database]\nkind = \"sqlite\"\n"] {
                let message = message(&format!("{BASE}{database}[cluster]\n{line}\n"));
                let key = line.split(' ').next().unwrap();
                assert!(
                    message.contains(&format!("cluster.{key}")) && message.contains("postgres"),
                    "{line}: {message}"
                );
            }
        }
        // An empty table sets nothing.
        HubConfig::parse(&format!("{BASE}[cluster]\n")).unwrap();
        // A configuration built in code is held to the same rule.
        let mut config = HubConfig::parse(BASE).unwrap();
        config.cluster.run_grace = Duration::from_secs(600);
        let message = config.validate().unwrap_err().message;
        assert!(message.contains("cluster.run_grace"), "{message}");
    }

    #[test]
    fn the_kubernetes_table_takes_the_risk_of_a_shared_volume_only_when_asked() {
        // Off without the table, and not written out at its default.
        let config = HubConfig::parse(BASE).unwrap();
        assert!(!config.kubernetes.accept_shared_volume_risk);
        assert!(!toml::to_string(&config).unwrap().contains("[kubernetes]"));
        let config = HubConfig::parse(&format!(
            "{BASE}[kubernetes]\naccept_shared_volume_risk = true\n"
        ))
        .unwrap();
        assert!(config.kubernetes.accept_shared_volume_risk);
        // An unknown key of the table is refused, naming it.
        let message = message(&format!("{BASE}[kubernetes]\naccept_risk = true\n"));
        assert!(message.contains("accept_risk"), "{message}");
    }

    #[test]
    fn a_node_without_a_name_takes_the_hosts_or_local() {
        let unnamed = NodeConfig::default();
        assert_eq!(unnamed.resolve(true, "Some_Host").unwrap(), "local");
        assert_eq!(unnamed.resolve(false, "hub-1").unwrap(), "hub-1");
        // A host without a name has no default.
        let message = unnamed.resolve(false, "").unwrap_err().message;
        assert!(message.contains("node.name"), "{message}");
        let named = NodeConfig {
            name: Some("east".into()),
            ..NodeConfig::default()
        };
        assert_eq!(named.resolve(true, "x").unwrap(), "east");
        assert_eq!(named.resolve(false, "Not A Name").unwrap(), "east");
    }

    /// [C116(4)] The default name is made from the host's name, so a host
    /// whose name has a dot, a capital or an underscore needs no key. A
    /// name that is set is still checked as it is written.
    #[test]
    fn the_default_name_is_made_from_the_hosts_and_a_set_name_is_checked_strictly() {
        let unnamed = NodeConfig::default();
        for (host, name) in [
            ("Hub-1", "hub-1"),
            ("hub.example.com", "hub-example-com"),
            ("Hub_1.Example.COM", "hub-1-example-com"),
            ("h\u{f6}st 1", "h-st-1"),
            ("-", "-"),
        ] {
            assert_eq!(unnamed.resolve(false, host).unwrap(), name, "{host}");
            assert!(is_node_name(name));
        }
        // Cut to the bound of a name.
        let long = format!("{}.example.com", "H".repeat(60));
        let name = unnamed.resolve(false, &long).unwrap();
        assert_eq!(name, "h".repeat(MAX_NODE_NAME));
        // Two hosts whose names fall together get one name: the second is
        // refused at its join, and sets `node.name`.
        assert_eq!(
            unnamed.resolve(false, "hub_1").unwrap(),
            unnamed.resolve(false, "hub.1").unwrap()
        );
        // What the operator wrote is not mapped.
        for name in ["Hub-1", "hub.example.com", "hub_1"] {
            let text = format!("{BASE}[node]\nname = \"{name}\"\n");
            let message = HubConfig::parse(&text).unwrap_err().message;
            assert!(message.contains("node.name"), "{name}: {message}");
        }
    }

    /// [C116(3)] `node.runtime_dir` is an absolute path, and is written
    /// out only when set.
    #[test]
    fn the_runtime_directory_of_a_node_is_an_absolute_path() {
        let config = HubConfig::parse(&format!(
            "{BASE}[node]\nruntime_dir = \"/var/local/hub-1\"\n"
        ))
        .unwrap();
        assert_eq!(
            config.node.runtime_dir.as_deref(),
            Some(Path::new("/var/local/hub-1"))
        );
        assert!(toml::to_string(&config).unwrap().contains("runtime_dir"));
        let plain = HubConfig::parse(BASE).unwrap();
        assert_eq!(plain.node.runtime_dir, None);
        assert!(!toml::to_string(&plain).unwrap().contains("[node]"));
        let message = HubConfig::parse(&format!("{BASE}[node]\nruntime_dir = \"run/hub\"\n"))
            .unwrap_err()
            .message;
        assert!(message.contains("node.runtime_dir"), "{message}");
    }

    #[test]
    fn a_configuration_of_5_1_without_node_and_cluster_is_written_back_without_them() {
        let config = HubConfig::parse(&postgres("")).unwrap();
        assert_eq!(config.node, NodeConfig::default());
        let written = toml::to_string(&config).unwrap();
        assert!(!written.contains("[node]"), "{written}");
        assert!(!written.contains("[cluster]"), "{written}");
    }
}
