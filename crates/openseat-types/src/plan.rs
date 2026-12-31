//! The plan: what a content type returns for a bundle, stored with each
//! version. Starting an instance reads the stored plan and never evaluates a
//! script again.

use crate::error::{Error, ErrorCode, Result};
use crate::settings::SpaceSettings;
use crate::units::Duration;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// The plan version this release writes. A Hub starts instances from plans
/// written by any earlier release.
pub const PLAN_VERSION: u32 = 1;

/// What occupies a slot of an instance.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SlotUnit {
    /// A browser session, from its first request until it closes.
    Session,
    /// A request in flight, or an open WebSocket.
    Request,
}

/// The environment a version runs in.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum EnvironmentPlan {
    /// A Python environment restored by uv from `uv.lock` or `pylock.toml`.
    PythonUv {
        lockfile: String,
        /// A version constraint. `None`: the lockfile's `requires-python`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        python: Option<String>,
    },
    /// An R library restored by renv from `renv.lock`.
    RRenv {
        lockfile: String,
        /// A version. `None`: the version recorded in the lockfile.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        r: Option<String>,
    },
    /// A Rust program built by Cargo from `Cargo.lock`, in two phases: a
    /// fetch with the network the build is allowed, and a compile with none.
    RustCargo {
        lockfile: String,
        /// The package to build, in a workspace. `None`: the root one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        package: Option<String>,
        /// The binary to build and run.
        bin: String,
        /// Cargo features to turn on.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        features: Vec<String>,
        /// Whether the package's default features are on.
        #[serde(default = "yes", skip_serializing_if = "is_true")]
        default_features: bool,
        /// The Cargo profile, such as `release`.
        profile: String,
        /// A toolchain: a version, a constraint, `stable`, `beta` or
        /// `nightly-YYYY-MM-DD`. `None`: the newest release listed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rust: Option<String>,
        /// A directory of the bundle that holds the vendored sources.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        vendor: Option<String>,
    },
    /// A finished program that the publisher brings (RS-25): one file of the
    /// bundle, which the Hub checks and copies and does not build.
    PrebuiltBinary {
        /// The file, relative to the bundle's root.
        path: String,
        /// What the Hub found when it checked the file. A definition never
        /// sets it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        checked: Option<CheckedBinary>,
    },
    /// The release of an Elixir project (EL-2), built by Mix from `mix.lock`
    /// in two phases: a fetch, which runs nothing of the project, and a
    /// compile with no network.
    ElixirMix {
        lockfile: String,
        /// The version the project's settings ask for: a version or a
        /// constraint. It wins over `tool_versions`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        elixir: Option<String>,
        /// The version that `.tool-versions` gives for `elixir`, such as
        /// `1.18.2-otp-27`: the word, and not the file. Without either, the
        /// newest Elixir listed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool_versions: Option<String>,
        /// The release to build, in a project with several.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        release: Option<String>,
        /// The Mix task that builds the assets. `None`: none is run.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        assets: Option<String>,
    },
}

impl EnvironmentPlan {
    /// Whether the environment is one program and no interpreter: built by
    /// the Hub, or uploaded. A release of Elixir is one: it contains Erlang.
    pub fn is_program(&self) -> bool {
        match self {
            EnvironmentPlan::PythonUv { .. } | EnvironmentPlan::RRenv { .. } => false,
            EnvironmentPlan::RustCargo { .. }
            | EnvironmentPlan::PrebuiltBinary { .. }
            | EnvironmentPlan::ElixirMix { .. } => true,
        }
    }
}

/// What the Hub read from the headers of an uploaded program (RS-26).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CheckedBinary {
    /// The SHA-256 of the file, in hexadecimal.
    pub sha256: String,
    /// Its size in bytes.
    pub size: u64,
    /// The architecture it was built for, for example `x86_64`.
    pub arch: String,
    /// `static`, `static-pie` or `dynamic`.
    pub linking: String,
    /// The lowest glibc it runs with, for example `2.34`. `None` for a
    /// static program.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub glibc: Option<String>,
}

/// The lockfile of a `rust_cargo` environment, at the root of the bundle.
pub const RUST_LOCKFILE: &str = "Cargo.lock";

/// The lockfile of an `elixir_mix` environment, at the root of the bundle.
pub const MIX_LOCKFILE: &str = "mix.lock";

/// What a Phoenix project adds at the end of `config/runtime.exs` to listen
/// on the socket the Hub names (EL-12). `:hello` and `HelloWeb.Endpoint` are
/// examples: a project has names of its own.
pub const ELIXIR_SOCKET_LINES: &str = "\
if socket = System.get_env(\"OPENSEAT_SOCKET\") do
  config :hello, HelloWeb.Endpoint,
    http: [ip: {:local, socket}, port: 0],
    server: true
end
";

/// Where an instance listens.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Listen {
    UnixSocket,
}

/// How an instance is started. Texts may contain placeholders.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LaunchPlan {
    pub command: Vec<String>,
    pub listen: Listen,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    #[serde(default = "default_workdir")]
    pub workdir: String,
}

fn default_workdir() -> String {
    "{bundle}".to_owned()
}

/// How the Hub learns that an instance is ready.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Readiness {
    HttpGet {
        path: String,
        expect_status: Vec<u16>,
        interval: Duration,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout: Option<Duration>,
    },
}

/// What the proxy must support for the type.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Routing {
    pub websocket: bool,
    /// Whether the proxy removes the path prefix of the space's address
    /// before it asks the application, where spaces are served under a
    /// prefix. A plan of an earlier release has no such field and means
    /// true; the field is left out when true, so that such a plan keeps
    /// its spec hash.
    #[serde(default = "yes", skip_serializing_if = "is_true")]
    pub strip_prefix: bool,
    /// Whether the type works under a path prefix at all. A type that
    /// does not cannot be deployed where spaces are served under one; the
    /// deployment fails with `plan.mode_unsupported`.
    #[serde(default = "yes", skip_serializing_if = "is_true")]
    pub path_prefix: bool,
    /// A request header in which the proxy passes the path prefix of the
    /// space's address to the application: the value is the prefix
    /// without a slash at its end, and empty where the space is served
    /// at the root of a host. Unstable part of the interface.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_path_header: Option<String>,
}

impl Routing {
    /// The routing of a type that works under a prefix, with the prefix
    /// removed.
    pub const fn new(websocket: bool) -> Self {
        Self {
            websocket,
            strip_prefix: true,
            path_prefix: true,
            base_path_header: None,
        }
    }
}

/// The request headers a plan may not name as its base-path header:
/// those of one connection, those the Hub sets or reads itself, and
/// those that carry who is asking.
const RESERVED_HEADERS: &[&str] = &[
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "proxy-connection",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
    "host",
    "content-length",
    "content-type",
    "content-encoding",
    "expect",
    "cookie",
    "set-cookie",
    "authorization",
    "forwarded",
    "via",
    "origin",
    "referer",
    "range",
    "accept",
    "accept-encoding",
    "accept-language",
    "user-agent",
    "traceparent",
    "tracestate",
    "baggage",
];

/// Why `name` cannot be a plan's base-path header, or `None` if it can.
/// A name is a token of RFC 9110 of at most 64 bytes. It is not a header
/// of one connection, not one the Hub sets or reads (`X-Forwarded-*`,
/// `X-Openseat-*`, `X-Request-Id`, `Sec-*`, `Proxy-*`), and not one that
/// carries who is asking (`Authorization`, `Cookie`, `X-Remote-*`,
/// `X-Auth-*`, `X-User*`).
pub fn base_path_header_refused(name: &str) -> Option<&'static str> {
    let token = |b: u8| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b);
    if name.is_empty() || name.len() > 64 || !name.bytes().all(token) {
        return Some("is not a header name: a name is letters, digits and `-`, at most 64 bytes");
    }
    let lower = name.to_ascii_lowercase();
    if RESERVED_HEADERS.contains(&lower.as_str()) {
        return Some("is a header with a meaning of its own, which the proxy does not replace");
    }
    const HUB: &[&str] = &["x-forwarded-", "x-openseat-", "sec-", "proxy-", "x-real-ip"];
    if HUB.iter().any(|p| lower.starts_with(p)) || lower == "x-request-id" {
        return Some("is a header the Hub sets or reads itself");
    }
    const IDENTITY: &[&str] = &["x-remote-", "x-auth-", "x-user", "remote-", "x-webauth-"];
    if IDENTITY.iter().any(|p| lower.starts_with(p)) {
        return Some("is a header that says who is asking");
    }
    None
}

/// One request the Hub sends to an instance after its readiness check
/// passed and before it is marked ready. Unstable part of the interface.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Warmup {
    pub path: String,
    pub expect_status: Vec<u16>,
    /// How long the one request may take. `None`: five seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout: Option<Duration>,
}

/// One extra command of an environment's build, run in the build sandbox
/// after the environment is restored. Texts may contain `{env}` and
/// `{bundle}`. Unstable part of the interface.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlanStep {
    pub command: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
}

/// Why `text` is not a Cargo name that a selection may hold, or `None`.
///
/// A name is 1 to 64 bytes of ASCII letters, digits, `_` and `-`, and does
/// not start with `-`, so that Cargo can never read it as an option. A
/// feature may also hold one `/` between two names (`dep/feature`). The
/// names `test` and `bench` are not a profile a build may name. `what`
/// says which field it is.
pub fn rust_name_refused(what: &str, text: &str) -> Option<String> {
    let name = |part: &str| {
        !part.is_empty()
            && part.len() <= 64
            && !part.starts_with('-')
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    };
    let fine = if what == "features" || what == "feature" {
        match text.split_once('/') {
            Some((package, feature)) => name(package) && name(feature),
            None => name(text),
        }
    } else {
        name(text)
    };
    if !fine {
        return Some(format!(
            "`{what}` must be a Cargo name: 1 to 64 letters, digits, `_` or `-`, not starting \
             with `-`"
        ));
    }
    if what == "profile" && (text == "test" || text == "bench") {
        return Some(format!(
            "`{what}` cannot be `{text}`: name `release`, `dev` or your own"
        ));
    }
    None
}

/// Why `text` cannot be the name of a release or of a Mix task, or `None`.
///
/// Both become arguments of `mix`. The name of a release, for which `what` is
/// `release`, is a small letter and then up to 63 small letters, digits and
/// `_`; the name of a task may also have dots after its first letter. So
/// neither can be read as an option or as two words.
pub fn mix_name_refused(what: &str, text: &str) -> Option<String> {
    let release = what == "release";
    let fine = (1..=64).contains(&text.len())
        && text.starts_with(|c: char| c.is_ascii_lowercase())
        && text.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || (!release && b == b'.')
        });
    if fine {
        return None;
    }
    Some(if release {
        format!(
            "`{what}` must be the name of a release: 1 to 64 lower-case letters, digits or `_`, \
             with a letter first"
        )
    } else {
        format!(
            "`{what}` must be the name of a Mix task: 1 to 64 lower-case letters, digits, `_` \
             or `.`, with a letter first"
        )
    })
}

/// Whether `text` can be a version or a constraint such as `>=3.11, <3.14`.
pub fn is_version_constraint(text: &str) -> bool {
    let allowed = |b: u8| b.is_ascii_alphanumeric() || b".*,<>=!~ ".contains(&b);
    (1..=64).contains(&text.len()) && text.bytes().all(allowed)
}

/// At most the first 64 characters of `text`, escaped, for a message.
fn shortened(text: &str) -> String {
    let start: String = text.chars().take(64).collect();
    start.escape_default().to_string()
}

/// Why `text` cannot be the `elixir` of an `elixir_mix` plan, or `None`.
pub fn elixir_version_refused(text: &str) -> Option<String> {
    (!is_version_constraint(text))
        .then(|| format!("`elixir` is `{}`, which is not a version", shortened(text)))
}

/// Why `text` cannot be what `.tool-versions` gives for `elixir`, or `None`.
///
/// It is one word, which may also be a form that names no release, such as
/// `ref:v1.18.2`. Such a one is refused later, with the versions the server
/// lists.
pub fn tool_versions_refused(text: &str) -> Option<String> {
    let allowed = |b: u8| b.is_ascii_alphanumeric() || b".-_+:/".contains(&b);
    if (1..=64).contains(&text.len()) && text.bytes().all(allowed) {
        return None;
    }
    Some(format!(
        "`.tool-versions` gives `{}` for `elixir`, which is not a version: write one such as \
         `1.18.4` or `1.18.4-otp-27`",
        shortened(text)
    ))
}

/// Why the options of an `elixir_mix` plan cannot be used, or `None`: the
/// first fault of [`elixir_version_refused`], [`tool_versions_refused`] and
/// [`mix_name_refused`]. For a plan that no definition of this process made.
pub fn mix_options_refused(
    elixir: Option<&str>,
    tool_versions: Option<&str>,
    release: Option<&str>,
    assets: Option<&str>,
) -> Option<String> {
    elixir
        .and_then(elixir_version_refused)
        .or_else(|| tool_versions.and_then(tool_versions_refused))
        .or_else(|| release.and_then(|name| mix_name_refused("release", name)))
        .or_else(|| assets.and_then(|name| mix_name_refused("assets", name)))
}

/// The longest path of an uploaded program in its bundle, in bytes.
pub const MAX_UPLOADED_PATH: usize = 512;

/// Why `path` cannot be the path of an uploaded program in a bundle, or
/// `None`: it follows "the program's path `...`".
///
/// It is a plain relative path: no `..`, no empty part and no control
/// character. Its last part is the program's name, which follows
/// [`rust_name_refused`] and may also have dots inside.
pub fn uploaded_path_refused(path: &str) -> Option<&'static str> {
    if path.len() > MAX_UPLOADED_PATH {
        return Some("is longer than 512 bytes");
    }
    if path.chars().any(char::is_control) {
        return Some("holds a control character");
    }
    if path.split('/').any(|part| matches!(part, "" | "." | "..")) {
        return Some("is not a plain relative path");
    }
    let name = path.rsplit('/').next().unwrap_or(path);
    let fine = !name.starts_with('.')
        && !name.ends_with('.')
        && rust_name_refused("binary", &name.replace('.', "_")).is_none();
    if !fine {
        return Some(
            "ends in a name that is not 1 to 64 letters, digits, `_`, `-` or `.`, or that \
             starts with `-` or `.`, or ends with `.`",
        );
    }
    None
}

/// The most extra build steps of one plan.
pub const MAX_BUILD_STEPS: usize = 8;
/// The most arguments of one build step, the program included.
pub const MAX_STEP_ARGUMENTS: usize = 64;
/// The most bytes of one argument or one value of a build step.
pub const MAX_STEP_TEXT: usize = 4096;
/// The most variables of one build step.
pub const MAX_STEP_VARIABLES: usize = 32;

/// The shortest and the longest interval of a health check.
pub const HEALTH_INTERVAL_MIN_MS: u64 = 1000;
pub const HEALTH_INTERVAL_MAX_MS: u64 = 3_600_000;
/// The longest time one health check may take.
pub const HEALTH_TIMEOUT_MAX_MS: u64 = 60_000;
/// The longest time the warm-up request may take.
pub const WARMUP_TIMEOUT_MAX_MS: u64 = 600_000;

/// Whether a build step may set the variable `name`. A step cannot
/// replace what the build sandbox sets itself: where its home and its
/// temporary files are, where programs are looked for, the proxy that is
/// its only way out, and what steers the restore tools and the loader.
pub fn step_variable_allowed(name: &str) -> bool {
    let mut chars = name.chars();
    let named = name.len() <= 255
        && chars
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_');
    let upper = name.to_ascii_uppercase();
    const EXACT: &[&str] = &["HOME", "TMPDIR", "PATH", "LANG", "CURL_CA_BUNDLE", "USER"];
    const PREFIXES: &[&str] = &[
        "LD_",
        "UV_",
        "RENV_",
        "R_",
        "PIP_",
        "SSL_CERT_",
        "OPENSEAT_",
    ];
    named
        && !EXACT.contains(&upper.as_str())
        && !upper.ends_with("_PROXY")
        && !PREFIXES.iter().any(|p| upper.starts_with(p))
}

/// The values of the placeholders of a build step.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StepPlaces<'a> {
    /// `{env}`: the environment's directory.
    pub env: &'a str,
    /// `{bundle}`: the directory of the unpacked bundle, which a step can
    /// read and not write.
    pub bundle: &'a str,
}

impl StepPlaces<'_> {
    /// Replaces `{env}` and `{bundle}`; `{{` and `}}` stand for the
    /// braces. Any other placeholder is an error.
    pub fn substitute(&self, text: &str) -> Result<String> {
        let places = Placeholders {
            socket: None,
            base_path: String::new(),
            env: self.env.to_owned(),
            bundle: self.bundle.to_owned(),
            space_data: String::new(),
            r: None,
            output: None,
            tools: Tools::default(),
            params: None,
        };
        let bad = |message: String| Error::new(ErrorCode::PlanScriptError, message);
        let plain = text.replace("{{", "");
        for other in [
            "{base_path}",
            "{space_data}",
            "{socket}",
            "{output}",
            "{r}",
            "{params}",
        ] {
            if plain.contains(other) {
                return Err(bad(format!(
                    "`{text}` uses `{other}`; a build step knows `{{env}}` and `{{bundle}}` only"
                )));
            }
        }
        if plain.contains("{tool:") {
            return Err(bad(format!(
                "`{text}` names a tool; a build step knows `{{env}}` and `{{bundle}}` only"
            )));
        }
        places.substitute(text)
    }
}

/// The longest `{env}` or `{bundle}` may stand for in a build step. The
/// size of a step's texts is checked with both this long, so that a
/// step the plan phase accepts is not refused for its size once the
/// real directories are known.
pub const MAX_STEP_PLACE: usize = 512;

/// Checks the extra build steps of a plan: how many, how long, which
/// variables, and that every program is named by a path that starts with
/// `{env}`, `{bundle}` or `/usr/`, so that no step depends on where
/// programs are looked for.
pub fn validate_steps(steps: &[PlanStep]) -> Result<()> {
    let bad = |message: String| Error::new(ErrorCode::PlanScriptError, message);
    if steps.len() > MAX_BUILD_STEPS {
        return Err(bad(format!(
            "the plan has {} build steps; at most {MAX_BUILD_STEPS} are allowed",
            steps.len()
        )));
    }
    let probe = StepPlaces {
        env: "/e",
        bundle: "/b",
    };
    let longest = "/".repeat(MAX_STEP_PLACE);
    let worst = StepPlaces {
        env: &longest,
        bundle: &longest,
    };
    for (n, step) in steps.iter().enumerate() {
        let n = n + 1;
        if step.command.is_empty() || step.command.len() > MAX_STEP_ARGUMENTS {
            return Err(bad(format!(
                "build step {n} has {} arguments; 1 to {MAX_STEP_ARGUMENTS} are allowed",
                step.command.len()
            )));
        }
        if step.env.len() > MAX_STEP_VARIABLES {
            return Err(bad(format!(
                "build step {n} sets more than {MAX_STEP_VARIABLES} variables"
            )));
        }
        for text in step.command.iter().chain(step.env.values()) {
            if text.len() > MAX_STEP_TEXT || text.contains('\0') {
                return Err(bad(format!(
                    "build step {n} has a text that is longer than {MAX_STEP_TEXT} bytes or \
                     holds a NUL character"
                )));
            }
            // The size that counts is the one after `{{env}}` and
            // `{{bundle}}` are replaced, which is what is run.
            if worst.substitute(text)?.len() > MAX_STEP_TEXT {
                return Err(bad(format!(
                    "build step {n} has a text that can be longer than {MAX_STEP_TEXT} bytes \
                     once `{{env}}` and `{{bundle}}` are replaced (each may stand for up to \
                     {MAX_STEP_PLACE} bytes); name them less often"
                )));
            }
        }
        for name in step.env.keys() {
            if !step_variable_allowed(name) {
                return Err(bad(format!(
                    "build step {n} sets `{}`, which a build step may not set: the build \
                     sandbox sets it itself, or it is not a name for a variable",
                    name.escape_default()
                )));
            }
        }
        let program = &step.command[0];
        let placed = ["{env}/", "{bundle}/", "/usr/"]
            .iter()
            .any(|start| program.starts_with(start));
        let resolved = probe.substitute(program)?;
        if !placed || !is_plain_absolute(&resolved) {
            return Err(bad(format!(
                "the program of build step {n} is `{}`; it must be a path that starts with \
                 `{{env}}/`, `{{bundle}}/` or `/usr/`, without `..`",
                program.escape_default()
            )));
        }
    }
    Ok(())
}

/// Whether `path` is absolute with plain parts: no `..`, no `.`, no empty
/// part.
pub fn is_plain_absolute(path: &str) -> bool {
    path.strip_prefix('/').is_some_and(is_plain_relative)
}

/// Why `path` cannot be the path of a request the Hub sends to an
/// instance (readiness, health, warm-up), or `None` if it can. The plan
/// is checked with this and the request is made only for a path that
/// passes it: one rule for both, so that no plan is accepted whose check
/// can never be sent. Visible ASCII only: nothing that could end the
/// request line or start a header.
pub fn probe_path_refused(path: &str) -> Option<&'static str> {
    if !path.starts_with('/') || path.starts_with("//") {
        return Some("does not start with one `/`");
    }
    if path.len() > 1024 {
        return Some("is longer than 1024 bytes");
    }
    if !path.bytes().all(|b| b.is_ascii_graphic()) {
        return Some(
            "has a space, a control character or a character outside ASCII; write such \
             characters percent-encoded",
        );
    }
    None
}

fn check_http(what: &str, path: &str, expect_status: &[u16]) -> Result<()> {
    let bad = |message: String| Error::new(ErrorCode::PlanScriptError, message);
    if let Some(why) = probe_path_refused(path) {
        return Err(bad(format!(
            "the {what} path `{}` {why}",
            path.escape_default()
        )));
    }
    if expect_status.is_empty()
        || expect_status.len() > 64
        || expect_status.iter().any(|s| !(100..600).contains(s))
    {
        return Err(bad(format!(
            "the {what} needs between 1 and 64 statuses, each between 100 and 599"
        )));
    }
    Ok(())
}

const fn yes() -> bool {
    true
}

#[allow(clippy::trivially_copy_pass_by_ref)]
fn is_true(value: &bool) -> bool {
    *value
}

/// The plan of a service.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    pub plan_version: u32,
    pub slot_unit: SlotUnit,
    pub environment: EnvironmentPlan,
    pub launch: LaunchPlan,
    pub readiness: Readiness,
    pub routing: Routing,
    /// The content type's defaults for space settings.
    #[serde(default)]
    pub defaults: SpaceSettings,
    /// A check repeated while an instance is ready. An instance that
    /// fails it `health_failures` times in a row counts as crashed.
    /// Unstable part of the interface; left out when there is none, so
    /// that a plan without one keeps its spec hash.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health: Option<Readiness>,
    /// One request before an instance is marked ready. Unstable part of
    /// the interface.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warmup: Option<Warmup>,
    /// Extra commands of the environment's build. Unstable part of the
    /// interface.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub build: Vec<PlanStep>,
    /// A command a deployment runs once, before the first instance of its
    /// version starts and while the version before still serves (EL5). Only
    /// a plan of the built-in type `elixir` has one. It is not in the spec
    /// hash: a change of it replaces no instance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_start: Option<Vec<String>>,
}

impl Plan {
    /// Checks what a script could get wrong. A malformed plan fails the
    /// deployment in its plan phase, not a later start.
    pub fn validate(&self) -> Result<()> {
        let bad = |message: String| Error::new(ErrorCode::PlanScriptError, message);
        if self.plan_version != PLAN_VERSION {
            return Err(bad(format!(
                "plan_version is {}, expected {PLAN_VERSION}",
                self.plan_version
            )));
        }
        if self.launch.command.is_empty() || self.launch.command[0].is_empty() {
            return Err(bad("the launch command is empty".to_owned()));
        }
        let Readiness::HttpGet {
            path,
            expect_status,
            interval,
            timeout,
        } = &self.readiness;
        if let Some(why) = probe_path_refused(path) {
            return Err(bad(format!(
                "the readiness path `{}` {why}",
                path.escape_default()
            )));
        }
        if expect_status.is_empty() || expect_status.iter().any(|s| !(100..600).contains(s)) {
            return Err(bad(
                "the readiness check needs at least one status between 100 and 599".to_owned(),
            ));
        }
        if interval.as_millis() == 0 || timeout.is_some_and(|t| t.as_millis() == 0) {
            return Err(bad(
                "the readiness interval and timeout must be greater than zero".to_owned(),
            ));
        }
        if let Some(Readiness::HttpGet {
            path,
            expect_status,
            interval,
            timeout,
        }) = &self.health
        {
            check_http("health check", path, expect_status)?;
            if !(HEALTH_INTERVAL_MIN_MS..=HEALTH_INTERVAL_MAX_MS).contains(&interval.as_millis()) {
                return Err(bad(
                    "the interval of the health check must be between 1 second and 1 hour"
                        .to_owned(),
                ));
            }
            if timeout.is_some_and(|t| t.as_millis() == 0 || t.as_millis() > HEALTH_TIMEOUT_MAX_MS)
            {
                return Err(bad(
                    "the timeout of the health check must be greater than zero and at most 60 \
                     seconds"
                        .to_owned(),
                ));
            }
        }
        if let Some(warmup) = &self.warmup {
            check_http("warm-up", &warmup.path, &warmup.expect_status)?;
            if warmup
                .timeout
                .is_some_and(|t| t.as_millis() == 0 || t.as_millis() > WARMUP_TIMEOUT_MAX_MS)
            {
                return Err(bad(
                    "the timeout of the warm-up request must be greater than zero and at most \
                     10 minutes"
                        .to_owned(),
                ));
            }
        }
        if let Some(header) = &self.routing.base_path_header
            && let Some(why) = base_path_header_refused(header)
        {
            return Err(bad(format!(
                "the base-path header `{}` {why}",
                header.escape_default()
            )));
        }
        validate_steps(&self.build)?;
        if let Some(command) = &self.before_start {
            if !matches!(self.environment, EnvironmentPlan::ElixirMix { .. }) {
                return Err(bad(
                    "before_start belongs to the environment elixir_mix() alone".to_owned(),
                ));
            }
            if command.first().is_none_or(String::is_empty) {
                return Err(bad("the command of before_start is empty".to_owned()));
            }
            // It listens on nothing, so `{socket}` has no value in it.
            let probe = Placeholders {
                socket: None,
                ..Placeholders::probe()
            };
            for text in command {
                probe.substitute(text)?;
            }
        }
        // Every placeholder must be known, whatever its value will be.
        let probe = Placeholders::probe();
        for text in self.texts() {
            probe.substitute(text)?;
        }
        Ok(())
    }

    fn texts(&self) -> impl Iterator<Item = &String> {
        self.launch
            .command
            .iter()
            .chain(self.launch.env.values())
            .chain(std::iter::once(&self.launch.workdir))
    }
}

/// Where a run's working directory is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Workdir {
    /// The bundle, which is read-only.
    #[default]
    Bundle,
    /// A writable copy of the bundle, made for the run and removed after
    /// it.
    Copy,
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// How a run is started. Texts may contain placeholders.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunPlan {
    pub command: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub workdir: Workdir,
    /// Whether the run has a loopback interface of its own. It reaches
    /// nothing outside the run. Unstable part of the interface.
    #[serde(default, skip_serializing_if = "is_false")]
    pub loopback: bool,
}

/// That a run's output directory is published.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OutputsPlan {
    /// The file a directory path serves. `None`: `index.html` if present,
    /// otherwise the single HTML file at the top of the output.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index: Option<String>,
}

/// Marks a stored plan as a job's. A service's plan has no `kind`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobMark {
    #[default]
    Job,
}

/// How a job's runs get the values of its parameters (stage 3d).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ParamDelivery {
    /// One variable per parameter, `OPENSEAT_PARAM_<name>`:
    /// `params_env()`.
    Env,
    /// A JSON file at the top of the run's working copy, whose path
    /// replaces `{params}`: `params_file()`. Needs `workdir = "copy"`.
    File,
}

/// The plan of a job.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JobPlan {
    pub kind: JobMark,
    pub plan_version: u32,
    /// `None`: the job has no restored environment.
    pub environment: Option<EnvironmentPlan>,
    pub run: RunPlan,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outputs: Option<OutputsPlan>,
    /// Whether a deployment runs the job before the version becomes
    /// active.
    #[serde(default)]
    pub run_on_deploy: bool,
    /// The content type's defaults for space settings.
    #[serde(default)]
    pub defaults: SpaceSettings,
    /// Extra commands of the environment's build. Unstable part of the
    /// interface.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub build: Vec<PlanStep>,
    /// How runs get the values of the space's parameters. `None`: the
    /// type takes no parameters. Left out when absent, so that the plan
    /// of a space without parameters is what it was before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<ParamDelivery>,
}

/// Whether `path` is a relative path of plain parts: no `..`, no `.`, no
/// empty part, no backslash and no control character.
pub fn is_plain_relative(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= 1024
        && !path.chars().any(|c| c == '\\' || c.is_control())
        && path
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
}

impl JobPlan {
    /// Checks what a script could get wrong.
    pub fn validate(&self) -> Result<()> {
        let bad = |message: String| Error::new(ErrorCode::PlanScriptError, message);
        if self.plan_version != PLAN_VERSION {
            return Err(bad(format!(
                "plan_version is {}, expected {PLAN_VERSION}",
                self.plan_version
            )));
        }
        if self.run.command.is_empty() || self.run.command[0].is_empty() {
            return Err(bad("the run command is empty".to_owned()));
        }
        // One name, not a path: the index is looked for in the directory
        // that was asked for, as `index.html` is.
        if let Some(index) = self.outputs.as_ref().and_then(|o| o.index.as_ref())
            && (!is_plain_relative(index) || index.contains('/'))
        {
            return Err(bad(format!(
                "the index `{}` is not the name of a file; it names a file at the top of the \
                 output, without `/`",
                index.escape_default()
            )));
        }
        if !self.build.is_empty() && self.environment.is_none() {
            return Err(bad(
                "the plan has build steps but no environment; build steps run after an \
                 environment is restored"
                    .to_owned(),
            ));
        }
        validate_steps(&self.build)?;
        if self.run_on_deploy && self.outputs.is_none() {
            return Err(bad(
                "`run_on_deploy` is set, but the plan declares no outputs".to_owned(),
            ));
        }
        if self.params == Some(ParamDelivery::File) && self.run.workdir != Workdir::Copy {
            return Err(bad(
                "the plan delivers parameters with params_file(), which needs a working copy: \
                 set `workdir = \"copy\"` in run(...)"
                    .to_owned(),
            ));
        }
        let mut probe = Placeholders::probe_job();
        // `{r}` has a value only where the environment is R.
        if !matches!(self.environment, Some(EnvironmentPlan::RRenv { .. })) {
            probe.r = None;
        }
        // `{params}` has a value only where the file is written.
        if self.params != Some(ParamDelivery::File) {
            probe.params = None;
        }
        for text in self.run.command.iter().chain(self.run.env.values()) {
            if self.environment.is_none() && text.replace("{{", "").contains("{env}") {
                return Err(bad(format!(
                    "`{text}` uses `{{env}}`, but the plan has no environment"
                )));
            }
            probe.substitute(text)?;
        }
        Ok(())
    }

    /// The names of the tools the plan's texts use.
    pub fn tools(&self) -> Vec<String> {
        let mut names: Vec<String> = Vec::new();
        for text in self.run.command.iter().chain(self.run.env.values()) {
            let mut rest = text.replace("{{", "");
            while let Some(at) = rest.find("{tool:") {
                let tail = rest[at + "{tool:".len()..].to_owned();
                let Some(end) = tail.find('}') else { break };
                let name = &tail[..end];
                if !names.iter().any(|n| n == name) {
                    names.push(name.to_owned());
                }
                rest = tail[end + 1..].to_owned();
            }
        }
        names
    }
}

/// The plan stored with a version: a service's or a job's.
///
/// A service's plan is stored as stage 1 stored it, without a `kind`, so
/// that every plan an earlier release wrote is still read.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
// A plan is stored once per version and read whole; a box would only
// move the bytes.
#[allow(clippy::large_enum_variant)]
pub enum VersionPlan {
    Job(JobPlan),
    Service(Plan),
}

impl From<Plan> for VersionPlan {
    fn from(plan: Plan) -> Self {
        VersionPlan::Service(plan)
    }
}

impl From<JobPlan> for VersionPlan {
    fn from(plan: JobPlan) -> Self {
        VersionPlan::Job(plan)
    }
}

impl VersionPlan {
    /// A plan to stand in for one this release cannot read (a version the
    /// next release wrote). The version it is in is marked as not
    /// understood and is never run, so nothing is done with the plan.
    pub fn placeholder() -> VersionPlan {
        VersionPlan::Service(
            serde_json::from_value(serde_json::json!({
                "plan_version": PLAN_VERSION,
                "slot_unit": "request",
                "environment": { "kind": "python_uv", "lockfile": "uv.lock" },
                "launch": {
                    "command": ["{env}/bin/python", "-c", "pass"],
                    "listen": { "kind": "unix_socket" }
                },
                "readiness": {
                    "kind": "http_get", "path": "/", "expect_status": [200], "interval": "1s"
                },
                "routing": { "websocket": true }
            }))
            .expect("the stand-in plan is a plan"),
        )
    }

    pub fn validate(&self) -> Result<()> {
        match self {
            VersionPlan::Service(plan) => plan.validate(),
            VersionPlan::Job(plan) => plan.validate(),
        }
    }

    pub fn environment(&self) -> Option<&EnvironmentPlan> {
        match self {
            VersionPlan::Service(plan) => Some(&plan.environment),
            VersionPlan::Job(plan) => plan.environment.as_ref(),
        }
    }

    pub fn defaults(&self) -> &SpaceSettings {
        match self {
            VersionPlan::Service(plan) => &plan.defaults,
            VersionPlan::Job(plan) => &plan.defaults,
        }
    }

    /// The extra build steps of the plan's environment.
    pub fn build(&self) -> &[PlanStep] {
        match self {
            VersionPlan::Service(plan) => &plan.build,
            VersionPlan::Job(plan) => &plan.build,
        }
    }

    pub fn service(&self) -> Option<&Plan> {
        match self {
            VersionPlan::Service(plan) => Some(plan),
            VersionPlan::Job(_) => None,
        }
    }

    pub fn job(&self) -> Option<&JobPlan> {
        match self {
            VersionPlan::Job(plan) => Some(plan),
            VersionPlan::Service(_) => None,
        }
    }

    pub fn is_job(&self) -> bool {
        self.job().is_some()
    }

    /// The service plan. Panics for a job: for tests and for code that has
    /// already looked at the kind.
    pub fn into_service(self) -> Plan {
        match self {
            VersionPlan::Service(plan) => plan,
            VersionPlan::Job(_) => panic!("the plan is a job's, not a service's"),
        }
    }

    /// The job plan. Panics for a service.
    pub fn into_job(self) -> JobPlan {
        match self {
            VersionPlan::Job(plan) => plan,
            VersionPlan::Service(_) => panic!("the plan is a service's, not a job's"),
        }
    }
}

/// The values that replace placeholders in a launch command, in the values
/// of its variables and in its working directory.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Placeholders {
    /// `{socket}`: the instance's Unix socket, as the instance sees it.
    /// `None` for a run, which listens nowhere.
    pub socket: Option<String>,
    /// `{base_path}`: empty where a space is served at the root of a host.
    pub base_path: String,
    /// `{env}`: the environment's directory.
    pub env: String,
    /// `{bundle}`: the directory of the unpacked bundle.
    pub bundle: String,
    /// `{space_data}`: the space's data directory.
    pub space_data: String,
    /// `{r}`: the `bin` directory of the matched R installation, for types
    /// that run R.
    pub r: Option<String>,
    /// `{output}`: the run's output directory. `None` for an instance.
    pub output: Option<String>,
    /// `{tool:<name>}`: the directory of each tool the operator lists.
    pub tools: Tools,
    /// `{params}`: the file that holds the values of a run's parameters.
    /// `None` for an instance and for a run whose plan does not deliver
    /// parameters by file.
    pub params: Option<String>,
}

/// The tools a text may name with `{tool:<name>}`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Tools {
    /// Every well-formed name is accepted and replaced by nothing. For
    /// checking the form of a plan, whatever a host has installed.
    Any,
    /// The installed tools: name to directory.
    Listed(BTreeMap<String, String>),
}

impl Default for Tools {
    fn default() -> Self {
        Tools::Listed(BTreeMap::new())
    }
}

/// Whether `name` can be the name of a tool: lower-case letters, digits
/// and `-`, starting with a letter, at most 32 characters.
pub fn is_tool_name(name: &str) -> bool {
    let mut chars = name.chars();
    name.len() <= 32
        && chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

impl Placeholders {
    /// Values that make every placeholder of a service known.
    fn probe() -> Self {
        Self {
            socket: Some(String::new()),
            base_path: String::new(),
            env: String::new(),
            bundle: String::new(),
            space_data: String::new(),
            r: Some(String::new()),
            output: None,
            tools: Tools::Any,
            params: None,
        }
    }

    /// Values that make every placeholder of a job known.
    fn probe_job() -> Self {
        Self {
            socket: None,
            output: Some(String::new()),
            params: Some(String::new()),
            ..Self::probe()
        }
    }

    /// Replaces each `{name}` in `text`. `{{` and `}}` stand for the braces
    /// themselves. An unknown placeholder, or a brace without its partner,
    /// is an error. Replaced values are not read again.
    pub fn substitute(&self, text: &str) -> Result<String> {
        let bad = |message: String| Error::new(ErrorCode::PlanScriptError, message);
        let mut out = String::with_capacity(text.len());
        let mut rest = text;
        while let Some(at) = rest.find(['{', '}']) {
            out.push_str(&rest[..at]);
            let tail = &rest[at..];
            if let Some(after) = tail.strip_prefix("{{") {
                out.push('{');
                rest = after;
            } else if let Some(after) = tail.strip_prefix("}}") {
                out.push('}');
                rest = after;
            } else if tail.starts_with('}') {
                return Err(bad(format!("`{text}` has a `}}` without a `{{`")));
            } else {
                let end = tail
                    .find('}')
                    .ok_or_else(|| bad(format!("`{text}` has a `{{` without a `}}`")))?;
                let name = &tail[1..end];
                let empty = String::new();
                let value = match name {
                    "socket" => self.socket.as_ref().ok_or_else(|| {
                        bad(format!(
                            "`{text}` uses `{{socket}}`, which only a service has"
                        ))
                    })?,
                    "output" => self.output.as_ref().ok_or_else(|| {
                        bad(format!(
                            "`{text}` uses `{{output}}`, which only a run of a job has"
                        ))
                    })?,
                    "params" => self.params.as_ref().ok_or_else(|| {
                        bad(format!(
                            "`{text}` uses `{{params}}`, which only a job whose plan has \
                             `params = params_file()` has"
                        ))
                    })?,
                    tool if tool.starts_with("tool:") => {
                        let tool = &tool["tool:".len()..];
                        if !is_tool_name(tool) {
                            return Err(bad(format!(
                                "`{text}` names the tool `{}`, which is not a tool name",
                                tool.escape_default()
                            )));
                        }
                        match &self.tools {
                            Tools::Any => &empty,
                            Tools::Listed(tools) => tools.get(tool).ok_or_else(|| {
                                Error::new(
                                    ErrorCode::PlanToolUnavailable,
                                    format!(
                                        "the content type needs the tool `{tool}`, which this \
                                         server does not list. The operator installs it and adds \
                                         it to `[[tools.installed]]` in the server configuration"
                                    ),
                                )
                            })?,
                        }
                    }
                    "base_path" => &self.base_path,
                    "env" => &self.env,
                    "bundle" => &self.bundle,
                    "space_data" => &self.space_data,
                    "r" => self.r.as_ref().ok_or_else(|| {
                        bad(format!("`{text}` uses `{{r}}` but the version has no R"))
                    })?,
                    _ => {
                        return Err(bad(format!(
                            "`{text}` uses the unknown placeholder `{{{name}}}`"
                        )));
                    }
                };
                out.push_str(value);
                rest = &tail[end + 1..];
            }
        }
        out.push_str(rest);
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type Change<T> = Box<dyn Fn(&mut T)>;

    #[test]
    fn a_rust_cargo_plan_is_stored_without_its_defaults() {
        let plan = EnvironmentPlan::RustCargo {
            lockfile: "Cargo.lock".into(),
            package: None,
            bin: "hello".into(),
            features: vec![],
            default_features: true,
            profile: "release".into(),
            rust: None,
            vendor: None,
        };
        let text = serde_json::to_string(&plan).unwrap();
        assert_eq!(
            text,
            r#"{"kind":"rust_cargo","lockfile":"Cargo.lock","bin":"hello","profile":"release"}"#
        );
        assert_eq!(
            serde_json::from_str::<EnvironmentPlan>(&text).unwrap(),
            plan
        );
        let full = EnvironmentPlan::RustCargo {
            lockfile: "Cargo.lock".into(),
            package: Some("app".into()),
            bin: "hello".into(),
            features: vec!["tls".into()],
            default_features: false,
            profile: "release".into(),
            rust: Some(">=1.80".into()),
            vendor: Some("vendor".into()),
        };
        let text = serde_json::to_string(&full).unwrap();
        assert!(text.contains(r#""default_features":false"#), "{text}");
        assert_eq!(
            serde_json::from_str::<EnvironmentPlan>(&text).unwrap(),
            full
        );
    }

    #[test]
    fn an_elixir_plan_is_stored_without_its_defaults() {
        let plan = EnvironmentPlan::ElixirMix {
            lockfile: MIX_LOCKFILE.into(),
            elixir: None,
            tool_versions: None,
            release: None,
            assets: None,
        };
        let text = serde_json::to_string(&plan).unwrap();
        assert_eq!(text, r#"{"kind":"elixir_mix","lockfile":"mix.lock"}"#);
        assert_eq!(
            serde_json::from_str::<EnvironmentPlan>(&text).unwrap(),
            plan
        );
        let full = EnvironmentPlan::ElixirMix {
            lockfile: MIX_LOCKFILE.into(),
            elixir: Some(">=1.17".into()),
            tool_versions: Some("1.18.2-otp-27".into()),
            release: Some("hello".into()),
            assets: Some("assets.deploy".into()),
        };
        let text = serde_json::to_string(&full).unwrap();
        assert_eq!(
            text,
            r#"{"kind":"elixir_mix","lockfile":"mix.lock","elixir":">=1.17","tool_versions":"1.18.2-otp-27","release":"hello","assets":"assets.deploy"}"#
        );
        assert_eq!(
            serde_json::from_str::<EnvironmentPlan>(&text).unwrap(),
            full
        );
        let odd = r#"{"kind":"elixir_mix","lockfile":"mix.lock","otp":"27"}"#;
        assert!(serde_json::from_str::<EnvironmentPlan>(odd).is_err());
    }

    #[test]
    fn before_start_is_stored_only_when_set_and_only_elixir_has_it() {
        let mut plan = fastapi_plan();
        assert!(
            !serde_json::to_string(&plan)
                .unwrap()
                .contains("before_start")
        );
        plan.before_start = Some(vec!["{env}/bin/x".into(), "eval".into()]);
        let error = plan.validate().unwrap_err();
        assert!(error.message.contains("elixir_mix()"), "{}", error.message);

        plan.environment = EnvironmentPlan::ElixirMix {
            lockfile: MIX_LOCKFILE.into(),
            elixir: None,
            tool_versions: None,
            release: None,
            assets: None,
        };
        plan.validate().unwrap();
        let text = serde_json::to_string(&plan).unwrap();
        assert!(
            text.contains(r#""before_start":["{env}/bin/x","eval"]"#),
            "{text}"
        );
        assert_eq!(serde_json::from_str::<Plan>(&text).unwrap(), plan);

        // It listens on nothing, so it has no socket.
        for bad in [
            vec![],
            vec![String::new()],
            vec!["a".into(), "{socket}".into()],
        ] {
            plan.before_start = Some(bad.clone());
            assert!(plan.validate().is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_mix_name_cannot_read_as_an_option_or_as_two_words() {
        for what in ["release", "assets"] {
            for bad in [
                "", "--eval", "-e", "a b", "A", "aB", "a\n", "a\nb", "\n", "1a", "_a", ".a", "a-b",
                "a,b", "a+b", "é",
            ] {
                let why = mix_name_refused(what, bad).unwrap_or_else(|| panic!("{what} {bad:?}"));
                assert!(why.contains(&format!("`{what}`")), "{why}");
            }
            for good in ["a", "hello", "hello_2"] {
                assert_eq!(mix_name_refused(what, good), None, "{what} {good}");
            }
            assert_eq!(mix_name_refused(what, &"a".repeat(64)), None);
            assert!(mix_name_refused(what, &"a".repeat(65)).is_some());
        }
        // Only the name of a task has dots.
        assert_eq!(mix_name_refused("assets", "assets.deploy"), None);
        assert!(mix_name_refused("release", "assets.deploy").is_some());
    }

    #[test]
    fn the_versions_of_an_elixir_plan_are_a_constraint_and_one_word() {
        let long = "1".repeat(65);
        for good in ["1", "1.18.4", ">=1.17, <2", "==1.18.*", &long[..64]] {
            assert_eq!(elixir_version_refused(good), None, "{good}");
        }
        for bad in ["", "1.18`", "1.18\n", "1.18-otp-27", "é", &long] {
            let why = elixir_version_refused(bad).unwrap_or_else(|| panic!("{bad:?}"));
            assert!(why.contains("`elixir`"), "{why}");
            assert!(!why.contains(['\n', 'é']) && why.len() < 200, "{why}");
        }
        for good in [
            "1.18.2-otp-27",
            "ref:v1.18.2",
            "main",
            "path:/x_y+z",
            &long[..64],
        ] {
            assert_eq!(tool_versions_refused(good), None, "{good}");
        }
        for bad in ["", "1.18 1.17", "elixir 1.18\n", "1.18`", "é", &long] {
            let why = tool_versions_refused(bad).unwrap_or_else(|| panic!("{bad:?}"));
            assert!(why.contains("`.tool-versions`"), "{why}");
            assert!(!why.contains(['\n', 'é']) && why.len() < 250, "{why}");
        }
        // The four together: the first fault is said.
        assert_eq!(mix_options_refused(None, None, None, None), None);
        let some = Some("a.b");
        assert_eq!(
            mix_options_refused(Some("1.18"), Some("1.18-otp-27"), Some("a"), some),
            None
        );
        for (options, names) in [
            ([Some("`"), None, None, None], "`elixir`"),
            ([None, Some("`"), None, None], "`.tool-versions`"),
            ([None, None, some, None], "`release`"),
            ([None, None, None, Some("-e")], "`assets`"),
        ] {
            let [elixir, tool_versions, release, assets] = options;
            let why = mix_options_refused(elixir, tool_versions, release, assets).unwrap();
            assert!(why.contains(names), "{why}");
        }
    }

    #[test]
    fn a_plan_with_an_uploaded_program_round_trips() {
        // As a definition gives it: nothing was checked yet.
        let plan = EnvironmentPlan::PrebuiltBinary {
            path: "dist/hello".into(),
            checked: None,
        };
        let text = serde_json::to_string(&plan).unwrap();
        assert_eq!(text, r#"{"kind":"prebuilt_binary","path":"dist/hello"}"#);
        assert_eq!(
            serde_json::from_str::<EnvironmentPlan>(&text).unwrap(),
            plan
        );
        // As the Hub stores it: with what it found in the file.
        let checked = |linking: &str, glibc: Option<&str>| EnvironmentPlan::PrebuiltBinary {
            path: "dist/hello".into(),
            checked: Some(CheckedBinary {
                sha256: "ab".repeat(32),
                size: 4_194_304,
                arch: "x86_64".into(),
                linking: linking.into(),
                glibc: glibc.map(str::to_owned),
            }),
        };
        let dynamic = checked("dynamic", Some("2.34"));
        let text = serde_json::to_string(&dynamic).unwrap();
        assert_eq!(
            text,
            format!(
                r#"{{"kind":"prebuilt_binary","path":"dist/hello","checked":{{"sha256":"{}","size":4194304,"arch":"x86_64","linking":"dynamic","glibc":"2.34"}}}}"#,
                "ab".repeat(32)
            )
        );
        for plan in [
            dynamic,
            checked("static", None),
            checked("static-pie", None),
        ] {
            let text = serde_json::to_string(&plan).unwrap();
            assert_eq!(
                serde_json::from_str::<EnvironmentPlan>(&text).unwrap(),
                plan
            );
            // A key nobody knows is refused, beside the file and in what
            // was found.
            let known: serde_json::Value = serde_json::from_str(&text).unwrap();
            let mut odd = known.clone();
            odd["surprise"] = true.into();
            assert!(serde_json::from_value::<EnvironmentPlan>(odd).is_err());
            let mut odd = known;
            odd["checked"]["surprise"] = true.into();
            assert!(serde_json::from_value::<EnvironmentPlan>(odd).is_err());
        }
        assert!(serde_json::from_str::<EnvironmentPlan>(r#"{"kind":"prebuilt_binary"}"#).is_err());
    }

    #[test]
    fn a_program_is_an_environment_without_an_interpreter() {
        let of = |text: &str| serde_json::from_str::<EnvironmentPlan>(text).unwrap();
        for (text, program) in [
            (r#"{"kind":"python_uv","lockfile":"uv.lock"}"#, false),
            (r#"{"kind":"r_renv","lockfile":"renv.lock"}"#, false),
            (
                r#"{"kind":"rust_cargo","lockfile":"Cargo.lock","bin":"a","profile":"release"}"#,
                true,
            ),
            (r#"{"kind":"prebuilt_binary","path":"dist/hello"}"#, true),
            (r#"{"kind":"elixir_mix","lockfile":"mix.lock"}"#, true),
        ] {
            assert_eq!(of(text).is_program(), program, "{text}");
        }
    }

    #[test]
    fn a_cargo_name_cannot_read_as_an_option() {
        for bad in [
            "--config=build.rustc-wrapper='/bin/sh'",
            "-Zx",
            "a b",
            "a\nb",
            "",
            &"a".repeat(65),
            "\u{fc}",
        ] {
            assert!(rust_name_refused("bin", bad).is_some(), "{bad:?}");
        }
        for good in ["hello", "my-app_2", &"a".repeat(64)] {
            assert_eq!(rust_name_refused("bin", good), None, "{good}");
        }
        assert_eq!(rust_name_refused("features", "serde/derive"), None);
        for bad in ["a/b/c", "/x", "x/", "-a/b"] {
            assert!(rust_name_refused("features", bad).is_some(), "{bad}");
        }
        assert!(rust_name_refused("bin", "a/b").is_some());
        assert!(rust_name_refused("profile", "test").is_some());
        assert!(rust_name_refused("profile", "bench").is_some());
        assert_eq!(rust_name_refused("profile", "release"), None);
        assert!(
            rust_name_refused("package", "-x")
                .unwrap()
                .contains("package")
        );
    }

    #[test]
    fn the_path_of_an_uploaded_program_is_plain_and_ends_in_a_name() {
        let name = "a".repeat(64);
        let longest = format!("{}{name}", "d/".repeat(224));
        for good in ["hello", "dist/hello", "dist/hello-1.2_x", ".d/a", &longest] {
            assert_eq!(uploaded_path_refused(good), None, "{good}");
        }
        for (bad, why) in [
            (format!("d{longest}"), "longer than 512 bytes"),
            ("dist/a\nb".to_owned(), "a control character"),
            (String::new(), "plain relative path"),
            (".".to_owned(), "plain relative path"),
            ("/bin/true".to_owned(), "plain relative path"),
            ("dist/../hello".to_owned(), "plain relative path"),
            ("dist//hello".to_owned(), "plain relative path"),
            ("dist/".to_owned(), "plain relative path"),
            (format!("{name}a"), "ends in a name"),
            ("dist/-x".to_owned(), "ends in a name"),
            ("dist/.x".to_owned(), "ends in a name"),
            ("dist/x.".to_owned(), "ends in a name"),
            ("dist/a b".to_owned(), "ends in a name"),
            ("dist/{env}".to_owned(), "ends in a name"),
        ] {
            let said = uploaded_path_refused(&bad).unwrap_or_else(|| panic!("{bad:?}"));
            assert!(said.contains(why), "{bad:?}: {said}");
        }
    }

    pub(crate) fn fastapi_plan() -> Plan {
        Plan {
            health: None,
            warmup: None,
            build: Vec::new(),
            before_start: None,
            plan_version: PLAN_VERSION,
            slot_unit: SlotUnit::Request,
            environment: EnvironmentPlan::PythonUv {
                lockfile: "uv.lock".into(),
                python: None,
            },
            launch: LaunchPlan {
                command: vec![
                    "{env}/bin/python".into(),
                    "-m".into(),
                    "uvicorn".into(),
                    "main:app".into(),
                    "--uds".into(),
                    "{socket}".into(),
                ],
                listen: Listen::UnixSocket,
                env: BTreeMap::new(),
                workdir: default_workdir(),
            },
            readiness: Readiness::HttpGet {
                path: "/".into(),
                expect_status: vec![200, 404],
                interval: Duration::from_millis(500),
                timeout: None,
            },
            routing: Routing::new(true),
            defaults: SpaceSettings::default(),
        }
    }

    fn values() -> Placeholders {
        Placeholders {
            socket: Some("/run/openseat/i/abcdefghijkl/s".into()),
            base_path: String::new(),
            env: "/var/lib/openseat/envs/k".into(),
            bundle: "/var/lib/openseat/bundles/s/b".into(),
            space_data: "/var/lib/openseat/spaces/s/data".into(),
            r: None,
            output: None,
            tools: Tools::default(),
            params: None,
        }
    }

    #[test]
    fn a_plan_round_trips_through_json() {
        let plan = fastapi_plan();
        let json = serde_json::to_string(&plan).unwrap();
        assert_eq!(serde_json::from_str::<Plan>(&json).unwrap(), plan);
        assert!(json.contains(r#""environment":{"kind":"python_uv","lockfile":"uv.lock"}"#));
        assert!(json.contains(r#""listen":{"kind":"unix_socket"}"#));
        plan.validate().unwrap();
    }

    #[test]
    fn placeholders_are_replaced() {
        let v = values();
        assert_eq!(
            v.substitute("{env}/bin/python").unwrap(),
            "/var/lib/openseat/envs/k/bin/python"
        );
        assert_eq!(
            v.substitute("--root-path={base_path}").unwrap(),
            "--root-path="
        );
        assert_eq!(v.substitute("no placeholders").unwrap(), "no placeholders");
        assert_eq!(v.substitute("{{literal}}").unwrap(), "{literal}");
        assert_eq!(
            v.substitute("{bundle}:{space_data}").unwrap(),
            "/var/lib/openseat/bundles/s/b:/var/lib/openseat/spaces/s/data"
        );
    }

    #[test]
    fn a_replaced_value_is_not_read_again() {
        let mut v = values();
        v.bundle = "{socket}".into();
        assert_eq!(v.substitute("{bundle}").unwrap(), "{socket}");
    }

    #[test]
    fn malformed_placeholders_are_refused() {
        let v = values();
        for text in [
            "{port}",
            "{}",
            "{socket",
            "socket}",
            "{ socket }",
            "{r}",
            "{output}",
            "{tool:}",
            "{tool:Quarto}",
            "{tool:../x}",
        ] {
            let e = v.substitute(text).unwrap_err();
            assert_eq!(e.code, ErrorCode::PlanScriptError, "{text}");
        }
    }

    #[test]
    fn malformed_plans_are_refused() {
        let cases: Vec<Change<Plan>> = vec![
            Box::new(|p| p.plan_version = 2),
            Box::new(|p| p.launch.command.clear()),
            Box::new(|p| p.launch.command[0] = String::new()),
            Box::new(|p| p.launch.command.push("{port}".into())),
            Box::new(|p| p.launch.workdir = "{nowhere}".into()),
            Box::new(|p| {
                p.launch.env.insert("X".into(), "{unknown}".into());
            }),
            Box::new(|p| {
                p.readiness = Readiness::HttpGet {
                    path: "health".into(),
                    expect_status: vec![200],
                    interval: Duration::from_secs(1),
                    timeout: None,
                }
            }),
            Box::new(|p| {
                p.readiness = Readiness::HttpGet {
                    path: "/".into(),
                    expect_status: vec![],
                    interval: Duration::from_secs(1),
                    timeout: None,
                }
            }),
            Box::new(|p| {
                p.readiness = Readiness::HttpGet {
                    path: "/".into(),
                    expect_status: vec![200],
                    interval: Duration::from_millis(0),
                    timeout: None,
                }
            }),
        ];
        for (n, change) in cases.iter().enumerate() {
            let mut plan = fastapi_plan();
            change(&mut plan);
            assert!(plan.validate().is_err(), "case {n}");
        }
    }

    pub(crate) fn quarto_plan() -> JobPlan {
        JobPlan {
            build: Vec::new(),
            kind: JobMark::Job,
            plan_version: PLAN_VERSION,
            environment: Some(EnvironmentPlan::RRenv {
                lockfile: "renv.lock".into(),
                r: None,
            }),
            run: RunPlan {
                command: vec![
                    "{tool:quarto}/quarto".into(),
                    "render".into(),
                    "report.qmd".into(),
                    "--output-dir".into(),
                    "{output}".into(),
                ],
                env: BTreeMap::new(),
                workdir: Workdir::Copy,
                loopback: false,
            },
            outputs: Some(OutputsPlan { index: None }),
            run_on_deploy: true,
            defaults: SpaceSettings::default(),
            params: None,
        }
    }

    #[test]
    fn a_selection_that_is_not_a_cargo_name_is_refused() {
        for bad in [
            "--config=build.rustc-wrapper='/bin/sh'",
            "-Zx",
            "a b",
            "a\nb",
            "",
            "ü",
        ] {
            assert!(rust_name_refused("bin", bad).is_some(), "{bad:?}");
        }
        assert!(rust_name_refused("bin", &"a".repeat(65)).is_some());
        for good in ["hello", "my-app_2"] {
            assert_eq!(rust_name_refused("bin", good), None);
        }
        assert_eq!(rust_name_refused("features", "serde/derive"), None);
        assert!(rust_name_refused("features", "a/b/c").is_some());
        assert!(rust_name_refused("features", "/x").is_some());
        assert!(rust_name_refused("bin", "a/b").is_some());
        assert!(rust_name_refused("profile", "test").is_some());
        assert!(rust_name_refused("profile", "bench").is_some());
        assert_eq!(rust_name_refused("profile", "release"), None);
    }

    #[test]
    fn a_plan_of_a_kind_this_release_does_not_know_is_not_read() {
        // `rust_cargo` is read since the planning of Rust environments (RS3),
        // `prebuilt_binary` since this release knows the kind (RS6), and
        // `elixir_mix` since the planning of Elixir environments (EL3).
        let rust = serde_json::json!({
            "kind": "rust_cargo",
            "lockfile": "Cargo.lock",
            "bin": "hello",
            "profile": "release",
        });
        let prebuilt = serde_json::json!({"kind": "prebuilt_binary", "path": "dist/worker"});
        let elixir = serde_json::json!({"kind": "elixir_mix", "lockfile": "mix.lock"});
        let unknown = serde_json::json!({"kind": "wasm_module", "path": "dist/worker"});
        for (environment, known) in [
            (rust, true),
            (prebuilt, true),
            (elixir, true),
            (unknown, false),
        ] {
            let mut service = serde_json::to_value(VersionPlan::from(fastapi_plan())).unwrap();
            service["environment"] = environment.clone();
            let mut job = serde_json::to_value(VersionPlan::from(quarto_plan())).unwrap();
            job["environment"] = environment;
            for plan in [service, job] {
                let text = plan.to_string();
                assert_eq!(
                    serde_json::from_str::<VersionPlan>(&text).is_ok(),
                    known,
                    "{text}"
                );
            }
        }
    }

    #[test]
    fn a_job_plan_round_trips_and_is_told_from_a_service_plan() {
        let job = VersionPlan::from(quarto_plan());
        let json = serde_json::to_string(&job).unwrap();
        assert!(json.starts_with(r#"{"kind":"job","#), "{json}");
        assert_eq!(serde_json::from_str::<VersionPlan>(&json).unwrap(), job);
        job.validate().unwrap();
        assert_eq!(job.job().unwrap().tools(), vec!["quarto".to_owned()]);

        // A service's plan is stored exactly as stage 1 stored it.
        let service = VersionPlan::from(fastapi_plan());
        let stored = serde_json::to_string(&fastapi_plan()).unwrap();
        assert_eq!(serde_json::to_string(&service).unwrap(), stored);
        assert_eq!(
            serde_json::from_str::<VersionPlan>(&stored).unwrap(),
            service
        );
        assert!(!service.is_job());
        // Neither is read as the other, and an unknown field is refused.
        let mut odd = serde_json::to_value(&job).unwrap();
        odd["surprise"] = true.into();
        assert!(serde_json::from_value::<VersionPlan>(odd).is_err());
    }

    #[test]
    fn a_plan_of_stage_1_is_still_read() {
        // As a stage 1 Hub wrote it to `versions.plan`.
        let stored = r#"{"plan_version":1,"slot_unit":"request","environment":{"kind":"python_uv","lockfile":"uv.lock"},"launch":{"command":["{env}/bin/uvicorn","main:app","--uds","{socket}"],"listen":{"kind":"unix_socket"},"workdir":"{bundle}"},"readiness":{"kind":"http_get","path":"/","expect_status":[200,404],"interval":"500ms"},"routing":{"websocket":true},"defaults":{"capacity":{"slots_per_instance":20},"session":{},"launch":{},"resources":{},"retention":{}}}"#;
        let plan: VersionPlan = serde_json::from_str(stored).unwrap();
        let service = plan.service().expect("a service plan");
        assert_eq!(service.defaults.capacity.slots_per_instance, Some(20));
        plan.validate().unwrap();
    }

    #[test]
    fn job_placeholders_are_replaced_and_missing_tools_are_named() {
        let mut v = values();
        v.socket = None;
        v.output = Some("/var/lib/openseat/runs/r/output".into());
        v.tools = Tools::Listed(BTreeMap::from([(
            "quarto".to_owned(),
            "/opt/quarto/bin".to_owned(),
        )]));
        assert_eq!(
            v.substitute("{tool:quarto}/quarto").unwrap(),
            "/opt/quarto/bin/quarto"
        );
        assert_eq!(
            v.substitute("--output-dir={output}").unwrap(),
            "--output-dir=/var/lib/openseat/runs/r/output"
        );
        let e = v.substitute("{tool:pandoc}/pandoc").unwrap_err();
        assert_eq!(e.code, ErrorCode::PlanToolUnavailable);
        assert!(e.message.contains("pandoc"));
        // A run listens nowhere.
        assert_eq!(
            v.substitute("{socket}").unwrap_err().code,
            ErrorCode::PlanScriptError
        );
    }

    #[test]
    fn malformed_job_plans_are_refused() {
        let cases: Vec<Change<JobPlan>> = vec![
            Box::new(|p| p.plan_version = 2),
            Box::new(|p| p.run.command.clear()),
            Box::new(|p| p.run.command[0] = String::new()),
            Box::new(|p| p.run.command.push("{socket}".into())),
            Box::new(|p| p.run.command.push("{port}".into())),
            Box::new(|p| {
                p.run.env.insert("X".into(), "{tool:No Such}".into());
            }),
            Box::new(|p| {
                p.outputs = Some(OutputsPlan {
                    index: Some("../x.html".into()),
                })
            }),
            Box::new(|p| {
                p.outputs = Some(OutputsPlan {
                    index: Some("/etc/passwd".into()),
                })
            }),
            Box::new(|p| {
                p.outputs = Some(OutputsPlan {
                    index: Some("a//b".into()),
                })
            }),
            // A name, not a path: an index below the top is not served
            // as one.
            Box::new(|p| {
                p.outputs = Some(OutputsPlan {
                    index: Some("sub/report.html".into()),
                })
            }),
            Box::new(|p| p.outputs = None),
            Box::new(|p| {
                p.environment = None;
                p.run.command.push("{env}/bin/python".into());
            }),
            Box::new(|p| {
                p.environment = None;
                p.run.command.push("{r}/Rscript".into());
            }),
        ];
        for (n, change) in cases.iter().enumerate() {
            let mut plan = quarto_plan();
            change(&mut plan);
            assert!(plan.validate().is_err(), "case {n}");
        }
        // Without an environment a plan is fine as long as it names none.
        let mut bash = quarto_plan();
        bash.environment = None;
        bash.run.command = vec!["/bin/bash".into(), "main.sh".into()];
        bash.outputs = None;
        bash.run_on_deploy = false;
        bash.validate().unwrap();
    }

    #[test]
    fn plain_relative_paths() {
        for good in ["index.html", "a/b.html", "ünï.html", "a b.html"] {
            assert!(is_plain_relative(good), "{good}");
        }
        for bad in [
            "", "/a", "a/", "a//b", "..", "a/../b", "./a", "a\\b", "a\nb",
        ] {
            assert!(!is_plain_relative(bad), "{bad:?}");
        }
    }

    #[test]
    fn a_plan_with_an_unknown_field_is_refused() {
        let mut v = serde_json::to_value(fastapi_plan()).unwrap();
        v["surprise"] = true.into();
        assert!(serde_json::from_value::<Plan>(v).is_err());
    }

    #[test]
    fn the_path_of_every_check_is_one_the_probe_can_send() {
        // What the probe refuses to send, the plan may not name: for
        // readiness, the health check and the warm-up alike.
        let refused = [
            "health",
            "//other-host/x",
            "/a b",
            "/caf\u{e9}",
            "/x\r\nHost: evil",
            "/tab\there",
            "",
        ];
        let long = format!("/{}", "a".repeat(1024));
        for path in refused.into_iter().chain([long.as_str()]) {
            assert!(probe_path_refused(path).is_some(), "{path:?}");
            let check = |path: &str| Readiness::HttpGet {
                path: path.to_owned(),
                expect_status: vec![200],
                interval: Duration::from_millis(1000),
                timeout: None,
            };
            let mut plan = fastapi_plan();
            plan.readiness = check(path);
            assert!(plan.validate().is_err(), "readiness {path:?}");
            let mut plan = fastapi_plan();
            plan.health = Some(check(path));
            assert!(plan.validate().is_err(), "health {path:?}");
            let mut plan = fastapi_plan();
            plan.warmup = Some(Warmup {
                path: path.to_owned(),
                expect_status: vec![200],
                timeout: None,
            });
            assert!(plan.validate().is_err(), "warm-up {path:?}");
        }
        for path in ["/", "/healthz", "/caf%C3%A9?x=1&y=%20"] {
            assert_eq!(probe_path_refused(path), None, "{path}");
        }
    }

    #[test]
    fn the_size_of_a_step_is_judged_after_its_placeholders_are_replaced() {
        let step = |text: String| PlanStep {
            command: vec!["{env}/bin/tool".to_owned(), text],
            env: BTreeMap::new(),
        };
        // 45 bytes as written; up to 4608 once the places are known.
        let many = "{env}".repeat(9);
        let refused = validate_steps(&[step(many)]).unwrap_err();
        assert!(
            refused
                .message
                .contains("once `{env}` and `{bundle}` are replaced"),
            "{refused:?}"
        );
        // Whatever passes here passes the helper's check of the expanded
        // step, with directories as long as they may be.
        let env = format!("/{}", "e".repeat(MAX_STEP_PLACE - 1));
        let bundle = format!("/{}", "b".repeat(MAX_STEP_PLACE - 1));
        let fits = format!(
            "{}{}",
            "{env}{bundle}".repeat(3),
            "x".repeat(MAX_STEP_TEXT - 6 * MAX_STEP_PLACE)
        );
        let accepted = step(fits);
        validate_steps(std::slice::from_ref(&accepted)).unwrap();
        let places = StepPlaces {
            env: &env,
            bundle: &bundle,
        };
        let expanded = PlanStep {
            command: accepted
                .command
                .iter()
                .map(|text| places.substitute(text).unwrap())
                .collect(),
            env: BTreeMap::new(),
        };
        assert_eq!(expanded.command[1].len(), MAX_STEP_TEXT);
        crate::helper_protocol::check_build_steps(
            std::slice::from_ref(&expanded),
            std::path::Path::new(&env),
            Some(std::path::Path::new(&bundle)),
        )
        .unwrap();
    }

    #[test]
    fn a_job_plan_without_parameters_is_stored_as_before() {
        // As a job plan was stored before parameters existed.
        let stored = serde_json::to_string(&quarto_plan()).unwrap();
        assert!(!stored.contains("params"), "{stored}");
        let read: JobPlan = serde_json::from_str(&stored).unwrap();
        assert_eq!(read.params, None);
        assert_eq!(serde_json::to_string(&read).unwrap(), stored);
        let mut with = quarto_plan();
        with.params = Some(ParamDelivery::File);
        with.run
            .command
            .extend(["--execute-params".into(), "{params}".into()]);
        let json = serde_json::to_value(&with).unwrap();
        assert_eq!(json["params"], "file");
        assert_eq!(serde_json::from_value::<JobPlan>(json).unwrap(), with);
        with.validate().unwrap();
    }

    #[test]
    fn the_params_placeholder_needs_the_file_and_the_file_a_copy() {
        // `{params}` without `params_file()`.
        let mut plan = quarto_plan();
        plan.run.command.push("{params}".into());
        assert_eq!(
            plan.validate().unwrap_err().code,
            ErrorCode::PlanScriptError
        );
        plan.params = Some(ParamDelivery::Env);
        assert!(
            plan.validate()
                .unwrap_err()
                .message
                .contains("params_file()")
        );
        plan.params = Some(ParamDelivery::File);
        plan.validate().unwrap();
        // `params_file()` without a working copy.
        plan.run.workdir = Workdir::Bundle;
        assert!(plan.validate().unwrap_err().message.contains("copy"));
        // Variables need nothing of the kind.
        let mut env = quarto_plan();
        env.run.workdir = Workdir::Bundle;
        env.params = Some(ParamDelivery::Env);
        env.validate().unwrap();
        // Neither a service nor a build step knows `{params}`.
        let mut service = fastapi_plan();
        service.launch.command.push("{params}".into());
        assert!(service.validate().is_err());
        let step = PlanStep {
            command: vec!["{env}/bin/tool".into(), "{params}".into()],
            env: BTreeMap::new(),
        };
        assert!(validate_steps(&[step]).is_err());
        // A run gets the path.
        let mut v = values();
        v.params = Some("/w/.openseat-params.json".into());
        assert_eq!(
            v.substitute("{params}").unwrap(),
            "/w/.openseat-params.json"
        );
    }
}
