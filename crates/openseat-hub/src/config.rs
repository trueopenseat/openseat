//! The configuration file, and what each crate takes from it.

use openseat_auth::provider::ProviderSetup;
use openseat_auth::{AuthConfig, SpaceOrigins};
use openseat_content::{BuiltinOptions, Limits, Registry, ScriptLanguage};
use openseat_deploy::{AddressRule, DeployConfig};
use openseat_exec::Interpreter;
use openseat_exec::env::BuildSettings;
use openseat_telemetry::TelemetryConfig;
use openseat_types::api::meta::{Addressing, ContentMode};
use openseat_types::config::{HubConfig, ProviderConfig, ProviderKind};
use openseat_types::paths::Layout;
use std::path::Path;

/// The node id that a command's deployer is built with. A command joins
/// no cluster and deploys nothing; a serving Hub works as its member
/// ([`crate::membership`]).
pub const COMMAND_NODE: &str = "command";

/// Variables of the Hub's own environment that builds get too: what an
/// operator sets on the service at a site whose network inspects TLS.
/// Nothing of a space is among them. `SSL_CERT_FILE` is a path on the Hub's
/// own machine, so it is passed only to builds that run there: a build pod
/// on Kubernetes does not have that file (see [`build_env_from`]).
const BUILD_ENV_FROM_HUB: &[&str] = &["SSL_CERT_FILE", "UV_NATIVE_TLS", "UV_SYSTEM_CERTS"];

/// Reads and checks the configuration file. The message names the file and
/// the key, and says what to change.
pub fn load(path: &Path) -> Result<HubConfig, String> {
    let text = std::fs::read_to_string(path).map_err(|e| {
        format!(
            "cannot read the configuration file {}: {e}. Give its path with `--config`.",
            path.display()
        )
    })?;
    HubConfig::parse(&text).map_err(|e| format!("{}: {e}", path.display()))
}

/// Where the Hub keeps its files: `/run/openseat` for a Hub with a
/// backend that the helper serves, else inside the data directory, so
/// that an unprivileged Hub needs none.
pub fn layout(config: &HubConfig) -> Layout {
    openseat_exec::kinds::layout(config)
}

/// Whether the listener itself speaks TLS.
pub fn listens_tls(config: &HubConfig) -> bool {
    config.server.tls_cert.is_some()
}

/// The scheme browsers use: `https`, except on a development machine that
/// serves plain HTTP and says so with `server.allow_insecure_cookies`.
pub fn scheme(config: &HubConfig) -> &'static str {
    if listens_tls(config) || !config.server.allow_insecure_cookies {
        "https"
    } else {
        "http"
    }
}

/// The port browsers use, when it is not the default of the scheme. A Hub
/// that serves plain HTTP for a reverse proxy is reached on the proxy's
/// port, which is taken to be the default.
pub fn public_port(config: &HubConfig) -> Option<u16> {
    let behind_proxy = !listens_tls(config) && !config.server.allow_insecure_cookies;
    let port = config.server.listen.port();
    let default = if scheme(config) == "https" { 443 } else { 80 };
    (!behind_proxy && port != default).then_some(port)
}

/// The port browsers use for a custom domain, when it is not the default
/// of the scheme: the public port of the other addresses, except behind a
/// proxy that ends TLS for domains (`content.tls_terminated_upstream`),
/// which is reached at the default port.
pub fn domain_port(config: &HubConfig) -> Option<u16> {
    if config.content.tls_terminated_upstream {
        None
    } else {
        public_port(config)
    }
}

fn with_port(host: &str, port: Option<u16>) -> String {
    match port {
        Some(port) => format!("{host}:{port}"),
        None => host.to_owned(),
    }
}

/// Whether this build has the Posit Connect extension (the Cargo feature
/// `connect`).
pub const HAS_CONNECT: bool = cfg!(feature = "connect");

/// What is wrong with the configuration's extensions for this build: one
/// that is turned on and was compiled out. Start-up refuses it, and
/// `openseat-hub check` counts it as a problem.
pub fn extension_problem(config: &HubConfig) -> Option<String> {
    (config.extensions.connect.enabled && !HAS_CONNECT).then(|| {
        "`[extensions.connect] enabled = true`, but this build of the Hub has no Posit Connect \
         extension: it was compiled without the `connect` feature. Remove the setting, or \
         install a build with the extension"
            .to_owned()
    })
}

/// The Hub's own origin, for example `https://hub.example.com`.
pub fn hub_origin(config: &HubConfig) -> String {
    format!(
        "{}://{}",
        scheme(config),
        with_port(&config.server.hub_host, public_port(config))
    )
}

/// Where the addresses of spaces are, by `content.mode`.
pub fn addressing(config: &HubConfig) -> Addressing {
    match config.content.mode {
        ContentMode::Subdomain => Addressing::Subdomain {
            domain: config.content.domain.clone().unwrap_or_default(),
        },
        ContentMode::SameOrigin => Addressing::SameOrigin {
            hub_host: config.server.hub_host.clone(),
        },
        ContentMode::Host => Addressing::Host {
            content_host: config.content.host.clone().unwrap_or_default(),
        },
    }
}

/// The origin of the content host of `host` mode, for example
/// `https://apps.example-apps.com`.
pub fn content_origin(config: &HubConfig) -> Option<String> {
    let host = config.content.host.as_deref()?;
    (config.content.mode == ContentMode::Host).then(|| {
        format!(
            "{}://{}",
            scheme(config),
            with_port(host, public_port(config))
        )
    })
}

/// How long a read of the database for the access cache may take
/// (`access.fetch_timeout`): the setting if there is one (`0s`: no limit);
/// else 2 seconds when the database is the SQLite file under the data
/// directory, which a volume that stalls would hold, and no limit
/// otherwise (PostgreSQL, or a file kept elsewhere by `server.state_dir`).
pub fn access_fetch_timeout(config: &HubConfig) -> Option<std::time::Duration> {
    if let Some(set) = config.access.fetch_timeout {
        let set = set.as_std();
        return (!set.is_zero()).then_some(set);
    }
    let layout = layout(config);
    (config.database.kind == openseat_types::config::DatabaseKind::Sqlite
        && layout.database().starts_with(layout.data_dir()))
    .then_some(std::time::Duration::from_secs(2))
}

pub fn auth_config(config: &HubConfig) -> AuthConfig {
    let space_origins = SpaceOrigins {
        scheme: scheme(config).to_owned(),
        addressing: addressing(config),
        port: public_port(config),
        domain_port: domain_port(config),
    };
    let mut auth = AuthConfig::new(hub_origin(config), space_origins);
    auth.allow_insecure_cookies = config.server.allow_insecure_cookies;
    auth.cache_ttl = config.access.cache_ttl.as_std();
    auth.max_stale = config.access.max_stale.as_std();
    auth.fetch_timeout = access_fetch_timeout(config);
    auth.local = config.auth.local;
    auth.session_max = config.auth.session_max.as_std();
    auth.token_max_lifetime = config.auth.token_max_lifetime.as_std();
    auth.connect_tokens = config.extensions.connect.enabled;
    auth.groups_may_hold_admin = config.auth.groups_may_hold_admin;
    auth.galaxies = config.galaxies.clone();
    auth.providers = config.auth.providers.iter().map(provider_setup).collect();
    auth
}

/// A provider of the configuration and the files it names, read.
pub fn provider_setup(provider: &ProviderConfig) -> ProviderSetup {
    let (client_secret, metadata) = match provider.kind {
        ProviderKind::Saml => {
            let file = provider.idp_metadata_file.as_deref();
            (
                Ok(String::new()),
                Some(file.map_or_else(
                    || Err("it has no `idp_metadata_file`".to_owned()),
                    read_idp_metadata,
                )),
            )
        }
        // The host's machine id stands in for the secret: without it the
        // provider is unusable (S3C-20).
        ProviderKind::Pam => return crate::host_accounts::setup(provider),
        ProviderKind::Oidc | ProviderKind::Oauth2 => (
            provider.client_secret_file.as_deref().map_or_else(
                || Err("it has no `client_secret_file`".to_owned()),
                read_client_secret,
            ),
            None,
        ),
    };
    ProviderSetup {
        config: provider.clone(),
        client_secret,
        metadata,
    }
}

/// Reads a SAML provider's metadata. It is no secret, but it holds the
/// certificates the Hub trusts: the file must not be one that another
/// user of the host can change, nor sit in a directory where another user
/// can replace it. The file is opened once, without following a link in
/// its last part, and the checks are of what was opened. A failure makes
/// the one provider unusable; the Hub starts all the same.
pub fn read_idp_metadata(path: &Path) -> Result<Vec<u8>, String> {
    read_idp_metadata_as(path, rustix::process::geteuid().as_raw())
}

/// As [`read_idp_metadata`], for a Hub that runs as user id `hub`. The
/// tests give another id, to show the refusal of another user's files
/// without being root.
fn read_idp_metadata_as(path: &Path, hub: u32) -> Result<Vec<u8>, String> {
    use rustix::fs::{FileType, Mode, OFlags};
    use std::io::Read;
    let key = "its `idp_metadata_file`";
    let shown = path.display();
    let too_large = || format!("{key} {shown} is not a file of metadata of at most 1 MiB");
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(too_large());
    };
    let parent = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    let dir = rustix::fs::open(
        parent,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| format!("{key} {shown} cannot be read ({e})"))?;
    let dir_stat =
        rustix::fs::fstat(&dir).map_err(|e| format!("{key} {shown} cannot be read ({e})"))?;
    if !owner_may_hold_secret(dir_stat.st_uid, hub) {
        return Err(format!(
            "{key} {shown} is in a directory of another user (uid {}), who can replace it; make \
             root or the Hub's user the directory's owner with `chown`",
            dir_stat.st_uid
        ));
    }
    if dir_stat.st_mode & 0o022 != 0 {
        return Err(format!(
            "{key} {shown} is in a directory that other users of the host can write to, where \
             they can replace it; run `chmod go-w {}`",
            parent.display()
        ));
    }
    let file = rustix::fs::openat(
        &dir,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK | OFlags::NOCTTY,
        Mode::empty(),
    )
    .map_err(|e| {
        if e == rustix::io::Errno::LOOP {
            format!("{key} {shown} is a symbolic link; name the file itself")
        } else {
            format!("{key} {shown} cannot be read ({e})")
        }
    })?;
    let meta =
        rustix::fs::fstat(&file).map_err(|e| format!("{key} {shown} cannot be read ({e})"))?;
    let limit = u64::try_from(openseat_auth::saml::MAX_METADATA_BYTES).unwrap_or(u64::MAX);
    let size = u64::try_from(meta.st_size).unwrap_or(u64::MAX);
    if FileType::from_raw_mode(meta.st_mode) != FileType::RegularFile || size > limit {
        return Err(too_large());
    }
    if !owner_may_hold_secret(meta.st_uid, hub) {
        return Err(format!(
            "{key} {shown} belongs to another user (uid {}), who can change the \
             certificates the Hub trusts; make root or the Hub's user its owner with `chown`",
            meta.st_uid
        ));
    }
    if meta.st_mode & 0o022 != 0 {
        return Err(format!(
            "{key} {shown} can be changed by other users of the host; run `chmod 644 \
             {shown}`"
        ));
    }
    let mut bytes = Vec::new();
    std::fs::File::from(file)
        .take(limit.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|e| format!("{key} {shown} cannot be read ({e})"))?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > limit {
        return Err(too_large());
    }
    Ok(bytes)
}

/// The longest client secret read.
const MAX_SECRET_BYTES: u64 = 4096;

/// Whether a file of `owner` may hold a secret of a Hub that runs as
/// `hub`: the Hub's own user, or root, who can read and change every
/// file anyway. Anyone else could put another secret there.
fn owner_may_hold_secret(owner: u32, hub: u32) -> bool {
    owner == hub || owner == 0
}

/// Reads a provider's client secret. The file must be one that only its
/// owner can read: a secret that others on the host can read is no secret.
/// A failure makes the one provider unusable; the Hub starts all the same,
/// so that the local administrator can sign in.
pub fn read_client_secret(path: &Path) -> Result<String, String> {
    read_secret_file(path, "its `client_secret_file`", "a client secret")
}

/// Reads a secret from a file that only its owner can read, on one line.
/// `key` names the file in messages, `what` the secret. What the file
/// holds is never part of a message.
fn read_secret_file(path: &Path, key: &str, what: &str) -> Result<String, String> {
    read_secret_file_as(path, key, what, rustix::process::geteuid().as_raw())
}

/// As [`read_secret_file`], for a Hub that runs as user id `hub`.
fn read_secret_file_as(path: &Path, key: &str, what: &str, hub: u32) -> Result<String, String> {
    let shown = path.display();
    let meta =
        std::fs::metadata(path).map_err(|e| format!("{key} {shown} cannot be read ({e})"))?;
    if !meta.is_file() || meta.len() > MAX_SECRET_BYTES {
        return Err(format!("{key} {shown} is not a file that holds {what}"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        use std::os::unix::fs::PermissionsExt;
        if !owner_may_hold_secret(meta.uid(), hub) {
            return Err(format!(
                "{key} {shown} belongs to another user (uid {}), who can change it; make the \
                 Hub's user its owner with `chown`",
                meta.uid()
            ));
        }
        if meta.permissions().mode() & 0o077 != 0 {
            return Err(format!(
                "{key} {shown} can be read by other users of the host; run `chmod 600 \
                 {shown}` and make the Hub's user its owner"
            ));
        }
    }
    let text =
        std::fs::read_to_string(path).map_err(|e| format!("{key} {shown} cannot be read ({e})"))?;
    let secret = text.trim();
    if secret.is_empty() || secret.chars().any(char::is_control) {
        return Err(format!("{key} {shown} must hold {what} on one line"));
    }
    Ok(secret.to_owned())
}

/// The sender of mail that `[email]` describes: `None` when mail is off,
/// an error when `email.ca_file` or `email.password_file` cannot be used.
/// The password is read here and goes nowhere but to the server.
pub fn mail_sender(config: &HubConfig) -> Option<Result<openseat_mail::Smtp, String>> {
    let email = &config.email;
    if !email.is_on() {
        return None;
    }
    let read = || -> Result<openseat_mail::Smtp, String> {
        let ca = match &email.ca_file {
            Some(path) => Some(std::fs::read(path).map_err(|e| {
                format!("`email.ca_file` ({}) cannot be read: {e}", path.display())
            })?),
            None => None,
        };
        let password = match &email.password_file {
            Some(path) => Some(read_secret_file(
                path,
                "`email.password_file`",
                "the password of the mail server",
            )?),
            None => None,
        };
        openseat_mail::Smtp::from_config(email, &config.server.hub_host, ca.as_deref(), password)
    };
    Some(read())
}

/// The hosts of spaces as a source expression of a content security
/// policy: `<scheme>://*.<content domain>`, with the port of a
/// development listener; in `host` mode the one content host. Empty in
/// `same-origin` mode, where spaces are on the Hub's own host.
pub fn space_host_sources(config: &HubConfig) -> String {
    match (config.content.mode, config.content.domain.as_deref()) {
        (ContentMode::Subdomain, Some(domain)) => format!(
            "{}://*.{}",
            scheme(config),
            with_port(domain, public_port(config))
        ),
        (ContentMode::Host, _) => content_origin(config).unwrap_or_default(),
        _ => String::new(),
    }
}

/// The deployer's configuration, where no member works with it: a
/// command, or a reader of its limits and addresses.
pub fn deploy_config(config: &HubConfig) -> DeployConfig {
    deploy_config_for(config, COMMAND_NODE)
}

/// The deployer's configuration, for the member `node`.
pub fn deploy_config_for(config: &HubConfig, node: &str) -> DeployConfig {
    let mut deploy = DeployConfig::from_hub(config, node);
    // What a start puts right follows the database (C90, C116(2)). On
    // SQLite the lock on the database file keeps the Hub the only member,
    // so a start takes the work of every ended row whatever its name (it
    // may be the Hub's own, restarted under another node name) and no
    // janitor is there to do it. On PostgreSQL the members of other
    // names are the janitor's.
    deploy.one_member = config.database.kind == openseat_types::config::DatabaseKind::Sqlite;
    // The address a space is told and shown includes the port of a
    // development listener.
    deploy.address = match config.content.mode {
        ContentMode::Subdomain => AddressRule::Subdomain {
            scheme: scheme(config).to_owned(),
            domain: with_port(
                config.content.domain.as_deref().unwrap_or_default(),
                public_port(config),
            ),
        },
        ContentMode::SameOrigin => AddressRule::SameOrigin {
            origin: hub_origin(config),
        },
        ContentMode::Host => AddressRule::Host {
            origin: content_origin(config).unwrap_or_default(),
        },
    };
    deploy
}

/// The Hub's variables that a build of this backend kind gets, as read by
/// `lookup`. On Kubernetes the build runs in a pod of its own, where a path
/// of the Hub's machine (`SSL_CERT_FILE`) names nothing or the wrong file,
/// so only the switches are passed.
fn build_env_from(
    kind: &openseat_types::config::BackendKind,
    lookup: impl Fn(&str) -> Option<String>,
) -> std::collections::BTreeMap<String, String> {
    let pod = kind.builds_away_from_the_hub();
    BUILD_ENV_FROM_HUB
        .iter()
        .filter(|name| !(pod && **name == "SSL_CERT_FILE"))
        .filter_map(|name| Some(((*name).to_owned(), lookup(name)?)))
        .collect()
}

pub fn build_settings(config: &HubConfig) -> BuildSettings {
    let interpreters = |list: &[openseat_types::config::Interpreter]| {
        list.iter()
            .map(|i| Interpreter {
                version: i.version.clone(),
                path: i.path.clone(),
            })
            .collect()
    };
    let backend = config.default_backend().kind.as_str();
    let scripts = |language: ScriptLanguage| {
        openseat_content::RUNTIME_SCRIPTS
            .iter()
            .filter(|script| script.language == language)
            .map(|script| (script.file_name.to_owned(), script.text.to_owned()))
            .collect()
    };
    BuildSettings {
        uv: config.tools.uv.clone(),
        renv_version: config.tools.renv_version.clone(),
        allowed_hosts: config.repositories.allowed_hosts.clone(),
        r_repository: config.repositories.r.clone().unwrap_or_default(),
        python: interpreters(&config.interpreters.python),
        r: interpreters(&config.interpreters.r),
        rust: interpreters(&config.interpreters.rust),
        elixir: config.interpreters.elixir.clone(),
        elixir_tools: config.elixir.tools.clone(),
        hex_repository: config.repositories.hex.clone(),
        cargo_repository: config.repositories.cargo.clone(),
        cargo_registries: config
            .repositories
            .cargo_registries
            .iter()
            .map(|r| openseat_exec::env::cargo_lock::CargoRegistry {
                name: r.name.clone(),
                index: r.index.clone(),
                token: r.token_file.is_some(),
            })
            .collect(),
        credential_shim: openseat_types::podman::SHIM_PATH.to_owned(),
        proxy_ports: vec![443],
        timeout: config.builds.timeout.as_std(),
        max_concurrent: config.builds.concurrent as usize,
        max_rust_concurrent: config.builds.rust.concurrent as usize,
        rust_limits: {
            let rust = config.builds.rust.effective(&config.builds);
            openseat_exec::env::RustLimits {
                timeout: rust.timeout.as_std(),
                cpu: rust.cpu,
                memory: rust.memory.as_bytes(),
                disk: rust.disk.as_bytes(),
            }
        },
        max_elixir_concurrent: config.builds.elixir.concurrent as usize,
        elixir_limits: {
            let elixir = &config.builds.elixir;
            openseat_exec::env::ElixirLimits {
                timeout: elixir.timeout.as_std(),
                cpu: elixir.cpu,
                memory: elixir.memory.as_bytes(),
                disk: elixir.disk.as_bytes(),
            }
        },
        mix_program: openseat_exec::env::MIX_PROGRAM.into(),
        backend: backend.to_owned(),
        extra_env: build_env_from(&config.default_backend().kind, |name| {
            std::env::var(name).ok()
        }),
        // Every environment gets the launch scripts of its language as it is built:
        // an environment is shared by its lockfile, whatever type the
        // space that built it has.
        python_scripts: scripts(ScriptLanguage::Python),
        r_scripts: scripts(ScriptLanguage::R),
        r_platform: config.repositories.r_platform.clone(),
    }
}

/// The content types of this release, with the configured limits.
pub fn registry(config: &HubConfig) -> openseat_types::Result<Registry> {
    Registry::builtin_with(BuiltinOptions {
        limits: Limits {
            eval_timeout: config.content_types.eval_timeout.as_std(),
            eval_memory: config.content_types.eval_memory.as_bytes(),
            max_file: config.content_types.max_file.as_bytes(),
        },
    })
}

pub fn telemetry_config(config: &HubConfig) -> TelemetryConfig {
    TelemetryConfig::new(
        config.telemetry.otlp_endpoint.clone(),
        "openseat-hub",
        openseat_types::VERSION,
    )
}

/// What the integrations take from the configuration. Fails if
/// `integrations.ca_file` cannot be read.
pub fn integrations_settings(
    config: &HubConfig,
) -> Result<openseat_integrations::Settings, String> {
    use openseat_integrations::template::{GITHUB_API, GITHUB_WEB, Places};
    let i = &config.integrations;
    let extra_roots = match &i.ca_file {
        Some(path) => Some(std::fs::read(path).map_err(|e| {
            format!(
                "`integrations.ca_file` ({}) cannot be read: {e}",
                path.display()
            )
        })?),
        None => None,
    };
    Ok(openseat_integrations::Settings {
        places: Places {
            github_web: i
                .testing
                .github_url
                .clone()
                .unwrap_or_else(|| GITHUB_WEB.to_owned()),
            github_api: i
                .testing
                .github_api_url
                .clone()
                .unwrap_or_else(|| GITHUB_API.to_owned()),
            github_download_hosts: i.download_hosts.github.clone(),
            gitlab_download_hosts: i.download_hosts.gitlab.clone(),
        },
        outbound: openseat_integrations::http::OutboundConfig {
            allow_private_hosts: i.allow_private_hosts.clone(),
            private_hosts_key: None,
            proxy: config.server.outbound_proxy.clone(),
            extra_roots,
        },
        hub_origin: hub_origin(config),
        source_download: config.limits.source_download.as_bytes(),
        source_download_time: config.limits.source_download_time.as_std(),
    })
}

/// What the client of notifications is made from (webhooks, §4): its own
/// list of private hosts, `server.outbound_proxy`, and the authorities of
/// `integrations.ca_file` besides the system's. Fails if the file cannot
/// be read.
pub fn notifications_outbound(
    config: &HubConfig,
) -> Result<openseat_integrations::http::OutboundConfig, String> {
    let extra_roots = match &config.integrations.ca_file {
        Some(path) => Some(std::fs::read(path).map_err(|e| {
            format!(
                "`integrations.ca_file` ({}) cannot be read: {e}",
                path.display()
            )
        })?),
        None => None,
    };
    Ok(openseat_integrations::http::OutboundConfig {
        allow_private_hosts: config.notifications.allow_private_hosts.clone(),
        private_hosts_key: Some("notifications.allow_private_hosts".to_owned()),
        proxy: config.server.outbound_proxy.clone(),
        extra_roots,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use openseat_types::api::addresses::AddressKind;

    fn config(extra: &str) -> HubConfig {
        HubConfig::parse(&format!(
            "[server]\nhub_host = \"hub.example.com\"\n{extra}\n[content]\nmode = \"subdomain\"\n\
             domain = \"apps.example.com\"\n[[interpreters.python]]\nversion = \"3.13\"\n\
             path = \"/usr/bin/python3\"\n"
        ))
        .unwrap()
    }

    #[test]
    fn the_table_of_galaxies_reaches_the_authentication() {
        let set = config("[galaxies]\nmax = 7\nreserved_names = [\"orbit\"]\n");
        assert_eq!(auth_config(&set).galaxies, set.galaxies);
        assert_eq!(auth_config(&set).galaxies.max, 7);
        assert_eq!(auth_config(&set).galaxies.reserved_names, ["orbit"]);
    }

    #[test]
    fn rust_limits_fall_back_to_the_builds_table_and_use_their_own_when_set() {
        let gib = |n: u64| n << 30;
        let plain = build_settings(&access_text("", "[builds]\ncpu = 6\nmemory = \"12GiB\"\n"));
        assert_eq!(plain.rust_limits.cpu, 6.0);
        assert_eq!(plain.rust_limits.memory, gib(12));
        assert_eq!(plain.rust_limits.jobs(), 6);
        assert_eq!(plain.rust_limits.disk, gib(20));
        assert_eq!(
            plain.rust_limits.timeout,
            std::time::Duration::from_secs(3600)
        );
        let own = build_settings(&access_text(
            "",
            "[builds]\ncpu = 6\n[builds.rust]\ncpu = 1.5\nmemory = \"2GiB\"\ndisk = \"3GiB\"\ntimeout = \"2h\"\n",
        ));
        assert_eq!(own.rust_limits.cpu, 1.5);
        assert_eq!(own.rust_limits.jobs(), 2);
        assert_eq!(own.rust_limits.memory, gib(2));
        assert_eq!(own.rust_limits.disk, gib(3));
        assert_eq!(
            own.rust_limits.timeout,
            std::time::Duration::from_secs(7200)
        );
    }

    #[test]
    fn elixir_settings_reach_the_builds() {
        use openseat_exec::env::{BuildSettings, ElixirLimits};
        let plain = build_settings(&access_text("", "[builds]\ncpu = 6\nmemory = \"12GiB\"\n"));
        let defaults = BuildSettings::default();
        assert_eq!(plain.elixir_limits, defaults.elixir_limits);
        assert_eq!(plain.max_elixir_concurrent, 1);
        assert_eq!(plain.hex_repository, "https://repo.hex.pm");
        assert!(plain.elixir.is_empty() && plain.elixir_tools.is_empty());
        let config = access_text(
            "",
            "[builds.elixir]\ncpu = 1.5\nmemory = \"2GiB\"\ndisk = \"3GiB\"\ntimeout = \"2h\"\n\
             concurrent = 2\n[repositories]\nhex = \"https://hex.example.test\"\n\
             [[interpreters.elixir]]\nversion = \"1.18.4\"\npath = \"/opt/elixir/bin/elixir\"\n\
             erlang = \"/opt/erlang\"\nmix_home = \"/opt/mix\"\n\
             [[elixir.tools]]\nname = \"esbuild\"\nversion = \"0.25.4\"\npath = \"/opt/esbuild\"\n",
        );
        let own = build_settings(&config);
        assert_eq!(
            own.elixir_limits,
            ElixirLimits {
                timeout: std::time::Duration::from_secs(7200),
                cpu: 1.5,
                memory: 2 << 30,
                disk: 3 << 30,
            }
        );
        assert_eq!(own.max_elixir_concurrent, 2);
        assert_eq!(own.hex_repository, "https://hex.example.test");
        assert_eq!(own.elixir, config.interpreters.elixir);
        assert_eq!(own.elixir_tools, config.elixir.tools);
        // Rust's are not touched by them.
        assert_eq!(own.rust_limits, defaults.rust_limits);
        assert_eq!(own.max_rust_concurrent, 1);
    }

    #[test]
    fn the_registries_of_the_configuration_are_the_builds_and_say_whether_they_have_a_token() {
        let settings = build_settings(&access_text(
            "",
            "[repositories]\nallowed_hosts = [\"cargo.example.test\"]\n\
             [[repositories.cargo_registries]]\nname = \"corp\"\n\
             index = \"sparse+https://cargo.example.test/index/\"\n\
             token_file = \"/etc/openseat/corp.token\"\n\
             [[repositories.cargo_registries]]\nname = \"open\"\n\
             index = \"sparse+https://cargo.example.test/open/\"\n",
        ));
        let seen: Vec<(&str, &str, bool)> = settings
            .cargo_registries
            .iter()
            .map(|r| (r.name.as_str(), r.index.as_str(), r.token))
            .collect();
        assert_eq!(
            seen,
            [
                ("corp", "sparse+https://cargo.example.test/index/", true),
                ("open", "sparse+https://cargo.example.test/open/", false),
            ]
        );
    }

    fn access_text(server: &str, tail: &str) -> HubConfig {
        HubConfig::parse(&format!(
            "[server]\nhub_host = \"hub.example.com\"\n{server}\n[content]\nmode = \"subdomain\"\n\
             domain = \"apps.example.com\"\n[[interpreters.python]]\nversion = \"3.13\"\n\
             path = \"/usr/bin/python3\"\n{tail}"
        ))
        .unwrap()
    }

    /// `access.fetch_timeout`: unset, it is 2 s for the SQLite file under
    /// the data directory and none for PostgreSQL or a file kept elsewhere;
    /// a value is taken as given and `0s` is none.
    #[test]
    fn the_access_cache_is_bounded_by_default_only_for_a_database_on_the_volume() {
        let two = Some(std::time::Duration::from_secs(2));
        assert_eq!(access_fetch_timeout(&access_text("", "")), two);
        assert_eq!(auth_config(&access_text("", "")).fetch_timeout, two);
        // PostgreSQL: no limit.
        let postgres = access_text(
            "",
            "[database]\nkind = \"postgres\"\nhost = \"db.example.com\"\n",
        );
        assert_eq!(access_fetch_timeout(&postgres), None);
        // A SQLite file kept off the data directory: no limit.
        let elsewhere = access_text("state_dir = \"/var/lib/openseat-state\"", "");
        assert_eq!(access_fetch_timeout(&elsewhere), None);
        // A value is taken as given, `0s` is no limit, on either database.
        let set = access_text("", "[access]\nfetch_timeout = \"750ms\"\n");
        assert_eq!(
            access_fetch_timeout(&set),
            Some(std::time::Duration::from_millis(750))
        );
        let off = access_text("", "[access]\nfetch_timeout = \"0s\"\n");
        assert_eq!(access_fetch_timeout(&off), None);
        let on_postgres = access_text(
            "",
            "[database]\nkind = \"postgres\"\nhost = \"db.example.com\"\n\
             [access]\nfetch_timeout = \"3s\"\n",
        );
        assert_eq!(
            access_fetch_timeout(&on_postgres),
            Some(std::time::Duration::from_secs(3))
        );
        // Validated: not below 100 ms, not above 5 m.
        for bad in ["10ms", "10m"] {
            let text = format!(
                "[server]\nhub_host = \"h.example.com\"\n[content]\nmode = \"subdomain\"\n\
                 domain = \"a.example.com\"\n[[interpreters.python]]\nversion = \"3.13\"\n\
                 path = \"/usr/bin/python3\"\n[access]\nfetch_timeout = \"{bad}\"\n"
            );
            let error = HubConfig::parse(&text).expect_err("refused").message;
            assert!(error.contains("access.fetch_timeout"), "{error}");
        }
    }

    #[test]
    fn a_hub_behind_a_reverse_proxy_is_https_on_the_default_port() {
        let c = config("listen = \"127.0.0.1:8080\"");
        assert_eq!(hub_origin(&c), "https://hub.example.com");
        assert_eq!(
            deploy_config(&c)
                .address
                .url("sales", AddressKind::Generated),
            "https://sales.apps.example.com/"
        );
        assert_eq!(space_host_sources(&c), "https://*.apps.example.com");
    }

    #[test]
    fn a_domain_whose_tls_ends_in_front_of_the_hub_is_at_the_default_port() {
        let mut c = config("listen = \"0.0.0.0:8443\"");
        c.server.tls_cert = Some("/etc/openseat/tls/hub.pem".into());
        c.server.tls_key = Some("/etc/openseat/tls/hub.key".into());
        let domain = |c: &HubConfig| {
            (
                auth_config(c)
                    .space_origins
                    .origin("sales.example.org", AddressKind::Domain),
                deploy_config(c).address_url("sales.example.org", AddressKind::Domain),
            )
        };
        // The Hub ends TLS itself: a domain is at the listener's port, as
        // every other address.
        assert_eq!(
            domain(&c),
            (
                "https://sales.example.org:8443".to_owned(),
                "https://sales.example.org:8443/".to_owned()
            )
        );
        // A proxy in front ends TLS for domains: they are at its port, the
        // default; the other addresses keep the listener's.
        c.content.tls_terminated_upstream = true;
        assert_eq!(
            domain(&c),
            (
                "https://sales.example.org".to_owned(),
                "https://sales.example.org/".to_owned()
            )
        );
        assert_eq!(
            auth_config(&c)
                .space_origins
                .origin("sales", AddressKind::Generated),
            "https://sales.apps.example.com:8443"
        );
        assert_eq!(
            deploy_config(&c).address_url("sales", AddressKind::Generated),
            "https://sales.apps.example.com:8443/"
        );
    }

    #[test]
    fn a_development_listener_keeps_its_port_in_every_address() {
        let c = config("listen = \"127.0.0.1:8080\"\nallow_insecure_cookies = true");
        assert_eq!(hub_origin(&c), "http://hub.example.com:8080");
        assert_eq!(
            deploy_config(&c)
                .address
                .url("sales", AddressKind::Generated),
            "http://sales.apps.example.com:8080/"
        );
        let auth = auth_config(&c);
        assert_eq!(
            auth.space_origins.origin("sales", AddressKind::Generated),
            "http://sales.apps.example.com:8080"
        );
        assert_eq!(space_host_sources(&c), "http://*.apps.example.com:8080");
        assert!(auth.allow_insecure_cookies);
    }

    #[test]
    fn in_same_origin_mode_a_space_is_a_path_on_the_hub_s_own_host() {
        let c = HubConfig::parse(
            "[server]\nhub_host = \"dev.example.com\"\nlisten = \"127.0.0.1:8080\"\n\
             allow_insecure_cookies = true\n[content]\nmode = \"same-origin\"\n\
             allow_insecure_same_origin = true\n[[interpreters.python]]\n\
             version = \"3.13\"\npath = \"/usr/bin/python3\"\n",
        )
        .unwrap();
        let address = deploy_config(&c)
            .address
            .address(&openseat_deploy::PrimaryAddress::generated("sales"));
        assert_eq!(address.url, "http://dev.example.com:8080/s/sales/");
        assert_eq!(address.base_path, "/s/sales");
        let auth = auth_config(&c);
        assert_eq!(
            auth.space_origins.origin("sales", AddressKind::Generated),
            "http://dev.example.com:8080"
        );
        assert_eq!(
            auth.space_origins.base("sales", AddressKind::Generated),
            "http://dev.example.com:8080/s/sales"
        );
        assert_eq!(space_host_sources(&c), "");
    }

    #[test]
    fn in_host_mode_every_space_is_a_path_on_the_one_content_host() {
        let c = HubConfig::parse(
            "[server]\nhub_host = \"hub.example.com\"\n[content]\nmode = \"host\"\n\
             host = \"apps.example-apps.com\"\n[[interpreters.python]]\n\
             version = \"3.13\"\npath = \"/usr/bin/python3\"\n",
        )
        .unwrap();
        assert_eq!(
            content_origin(&c).as_deref(),
            Some("https://apps.example-apps.com")
        );
        let rule = deploy_config(&c).address;
        assert_eq!(
            rule.url("sales", AddressKind::Generated),
            "https://apps.example-apps.com/s/sales/"
        );
        assert_eq!(
            rule.url("shop", AddressKind::Alias),
            "https://apps.example-apps.com/shop/"
        );
        let auth = auth_config(&c);
        assert_eq!(
            auth.space_origins.origin("sales", AddressKind::Generated),
            "https://apps.example-apps.com"
        );
        assert_eq!(
            auth.space_origins.base("sales", AddressKind::Alias),
            "https://apps.example-apps.com/sales"
        );
        assert!(auth.space_origins.host_wide_sessions());
        // Pages of the Hub may send their forms to the one content host.
        assert_eq!(space_host_sources(&c), "https://apps.example-apps.com");
        // No other mode has a content origin.
        assert_eq!(content_origin(&config("")), None);
    }

    #[test]
    fn a_tls_listener_on_443_names_no_port() {
        let c = config("tls_cert = \"/etc/c.pem\"\ntls_key = \"/etc/k.pem\"");
        assert_eq!(hub_origin(&c), "https://hub.example.com");
        let c = config(
            "listen = \"0.0.0.0:8443\"\ntls_cert = \"/etc/c.pem\"\ntls_key = \"/etc/k.pem\"",
        );
        assert_eq!(hub_origin(&c), "https://hub.example.com:8443");
    }

    #[test]
    fn the_testing_backend_keeps_its_runtime_files_in_the_data_directory() {
        let c = config("data_dir = \"/tmp/x\"");
        assert_eq!(
            layout(&c),
            Layout::new("/tmp/x", openseat_types::paths::DEFAULT_RUN_DIR)
        );
        let c = HubConfig::parse(
            "[server]\nhub_host = \"localhost\"\ndata_dir = \"/tmp/x\"\n[content]\n\
             mode = \"subdomain\"\ndomain = \"apps.test\"\n[[interpreters.python]]\n\
             version = \"3.13\"\npath = \"/usr/bin/python3\"\n[[backends]]\nname = \"t\"\n\
             kind = \"process\"\ndefault = true\n",
        )
        .unwrap();
        assert_eq!(layout(&c), Layout::new("/tmp/x", "/tmp/x/run"));
        assert_eq!(build_settings(&c).backend, "process");
    }

    #[test]
    fn a_build_pod_does_not_get_the_hubs_certificate_file() {
        use openseat_types::config::BackendKind;
        let hub = |name: &str| match name {
            "SSL_CERT_FILE" => Some("/etc/hub/ca.pem".to_owned()),
            "UV_SYSTEM_CERTS" => Some("1".to_owned()),
            _ => None,
        };
        let pod = build_env_from(&BackendKind::Kubernetes, hub);
        assert!(!pod.contains_key("SSL_CERT_FILE"), "{pod:?}");
        assert_eq!(pod.get("UV_SYSTEM_CERTS").map(String::as_str), Some("1"));
        let host = build_env_from(&BackendKind::Systemd, hub);
        assert_eq!(
            host.get("SSL_CERT_FILE").map(String::as_str),
            Some("/etc/hub/ca.pem")
        );
    }

    #[test]
    fn a_missing_file_says_how_to_name_one() {
        let err = load(Path::new("/nonexistent/hub.toml")).unwrap_err();
        assert!(err.contains("--config"), "{err}");
    }

    #[test]
    fn a_client_secret_is_read_only_from_a_file_of_its_owner_alone() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secret");
        // Made anew each time: the Hub's tests run as an unprivileged
        // user, who cannot write over a file of mode 0400.
        let write = |text: &str, mode: u32| {
            let _ = std::fs::remove_file(&path);
            std::fs::write(&path, text).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        write("the secret\n", 0o600);
        assert_eq!(read_client_secret(&path).unwrap(), "the secret");
        write("the secret", 0o400);
        assert_eq!(read_client_secret(&path).unwrap(), "the secret");
        for mode in [0o640, 0o604, 0o660, 0o644] {
            write("the secret\n", mode);
            let why = read_client_secret(&path).unwrap_err();
            assert!(why.contains("chmod 600"), "{mode:o}: {why}");
            // What the file holds is never part of the message.
            assert!(!why.contains("the secret"), "{why}");
        }
        for empty in ["", "\n", "  \n"] {
            write(empty, 0o600);
            let why = read_client_secret(&path).unwrap_err();
            assert!(why.contains("on one line"), "{why}");
        }
        write("two\nlines\n", 0o600);
        assert!(read_client_secret(&path).is_err());
        write(&"x".repeat(5000), 0o600);
        assert!(read_client_secret(&path).is_err());
        // The owner: the Hub's user, or root.
        assert!(owner_may_hold_secret(998, 998));
        assert!(owner_may_hold_secret(0, 998));
        assert!(owner_may_hold_secret(0, 0));
        assert!(!owner_may_hold_secret(1000, 998));
        assert!(!owner_may_hold_secret(998, 0));
        // A file of another user than the Hub's: as root the file is
        // given away; as another user, the file stays this user's and the
        // Hub is said to run as someone else.
        write("the secret\n", 0o600);
        let me = rustix::process::geteuid().as_raw();
        let why = if me == 0 {
            std::os::unix::fs::chown(&path, Some(65534), None).unwrap();
            let why = read_client_secret(&path).unwrap_err();
            std::os::unix::fs::chown(&path, Some(0), None).unwrap();
            why
        } else {
            read_secret_file_as(&path, "its `client_secret_file`", "a client secret", me + 1)
                .unwrap_err()
        };
        assert!(why.contains("belongs to another user"), "{why}");
        assert!(!why.contains("the secret"), "{why}");
        assert_eq!(read_client_secret(&path).unwrap(), "the secret");
        assert!(read_client_secret(dir.path()).is_err());
        let missing = read_client_secret(&dir.path().join("none")).unwrap_err();
        assert!(missing.contains("cannot be read"), "{missing}");
    }

    #[test]
    fn idp_metadata_is_read_only_from_a_file_and_a_directory_others_cannot_change() {
        use std::os::unix::fs::PermissionsExt;
        let top = tempfile::tempdir().unwrap();
        let dir = top.path().join("saml");
        std::fs::create_dir(&dir).unwrap();
        let set_mode = |path: &Path, mode: u32| {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        set_mode(&dir, 0o755);
        let path = dir.join("idp.xml");
        std::fs::write(&path, "<md:EntityDescriptor/>").unwrap();
        set_mode(&path, 0o644);
        assert_eq!(read_idp_metadata(&path).unwrap(), b"<md:EntityDescriptor/>");
        // A file others can change.
        set_mode(&path, 0o664);
        let why = read_idp_metadata(&path).unwrap_err();
        assert!(why.contains("chmod 644"), "{why}");
        set_mode(&path, 0o644);
        // A directory others can write to, where the file can be replaced.
        for mode in [0o775, 0o757, 0o1777] {
            set_mode(&dir, mode);
            let why = read_idp_metadata(&path).unwrap_err();
            assert!(why.contains("chmod go-w"), "{mode:o}: {why}");
        }
        set_mode(&dir, 0o755);
        // A link in the last part is not followed, even to a good file.
        let link = dir.join("link.xml");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        let why = read_idp_metadata(&link).unwrap_err();
        assert!(why.contains("symbolic link"), "{why}");
        // Not a file, or none.
        assert!(read_idp_metadata(&dir).is_err());
        let missing = read_idp_metadata(&dir.join("none.xml")).unwrap_err();
        assert!(missing.contains("cannot be read"), "{missing}");
        // Too large.
        let large = dir.join("large.xml");
        std::fs::write(
            &large,
            vec![b' '; openseat_auth::saml::MAX_METADATA_BYTES + 1],
        )
        .unwrap();
        assert!(read_idp_metadata(&large).unwrap_err().contains("1 MiB"));
        // A directory of another user than the Hub's, shown as for the
        // client secret. A file of another user in a directory of the
        // Hub's needs root: see the test below.
        let me = rustix::process::geteuid().as_raw();
        let why = if me == 0 {
            std::os::unix::fs::chown(&dir, Some(65534), None).unwrap();
            let why = read_idp_metadata(&path).unwrap_err();
            std::os::unix::fs::chown(&dir, Some(0), None).unwrap();
            why
        } else {
            read_idp_metadata_as(&path, me + 1).unwrap_err()
        };
        assert!(why.contains("directory of another user"), "{why}");
        assert!(read_idp_metadata(&path).is_ok());
    }

    /// Set where the tests that need root are run as root: the step of the
    /// hosted CI job that runs them. There a test that needs root fails
    /// when it is not root, in place of skipping.
    const AS_ROOT_VARIABLE: &str = "OPENSEAT_TEST_AS_ROOT";

    /// Whether this test, which needs root, can run; says so when not.
    fn root_or_skip(what: &str) -> bool {
        if rustix::process::geteuid().is_root() {
            return true;
        }
        assert!(
            std::env::var(AS_ROOT_VARIABLE).as_deref() != Ok("1"),
            "{AS_ROOT_VARIABLE}=1 says this test runs as root, and it does not: {what}"
        );
        eprintln!(
            "SKIPPED (needs root): {what}. The hosted CI job runs it as root \
             ({AS_ROOT_VARIABLE}=1)"
        );
        false
    }

    #[test]
    fn as_root_idp_metadata_of_another_user_in_the_hubs_directory_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        if !root_or_skip("a file of metadata given to another user") {
            return;
        }
        let top = tempfile::tempdir().unwrap();
        let dir = top.path().join("saml");
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = dir.join("idp.xml");
        std::fs::write(&path, "<md:EntityDescriptor/>").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(read_idp_metadata(&path).is_ok());
        std::os::unix::fs::chown(&path, Some(65534), None).unwrap();
        let why = read_idp_metadata(&path).unwrap_err();
        assert!(why.contains("belongs to another user"), "{why}");
    }
}

#[cfg(test)]
mod extension_tests {
    use super::*;

    #[test]
    fn an_extension_turned_on_must_be_in_the_build() {
        let text = "[server]\nhub_host = \"localhost\"\nlisten = \"127.0.0.1:8080\"\n\
                    data_dir = \"/tmp/d\"\nkeys_dir = \"/tmp/k\"\n\
                    [content]\nmode = \"subdomain\"\ndomain = \"apps.test\"\n\
                    [[interpreters.python]]\nversion = \"3.13\"\npath = \"/usr/bin/python3\"\n";
        let off = HubConfig::parse(text).unwrap();
        assert_eq!(extension_problem(&off), None);
        let on =
            HubConfig::parse(&format!("{text}[extensions.connect]\nenabled = true\n")).unwrap();
        let problem = extension_problem(&on);
        if HAS_CONNECT {
            assert_eq!(problem, None);
        } else {
            assert!(problem.unwrap().contains("no Posit Connect extension"));
        }
    }
}

#[cfg(test)]
mod one_member_tests {
    use super::*;
    use openseat_types::config::DatabaseKind;

    /// [5.2e2, C90, C116(2)] A start takes the work of every ended row
    /// whatever its name where the lock on the database file keeps the
    /// Hub the only member (SQLite; no janitor exists there), and leaves
    /// the work of ended members of other names to the janitor on
    /// PostgreSQL.
    #[test]
    fn a_start_takes_every_ended_rows_work_on_sqlite_and_leaves_other_names_to_the_janitor_on_postgres()
     {
        let text = "[server]\nhub_host = \"localhost\"\nlisten = \"127.0.0.1:8080\"\n\
                    data_dir = \"/tmp/d\"\nkeys_dir = \"/tmp/k\"\n\
                    [content]\nmode = \"subdomain\"\ndomain = \"apps.test\"\n\
                    [[interpreters.python]]\nversion = \"3.13\"\npath = \"/usr/bin/python3\"\n";
        let mut config = HubConfig::parse(text).unwrap();
        assert_eq!(config.database.kind, DatabaseKind::Sqlite);
        assert!(deploy_config_for(&config, "a").one_member);
        assert!(deploy_config(&config).one_member);
        config.database.kind = DatabaseKind::Postgres;
        assert!(!deploy_config_for(&config, "a").one_member);
    }
}
