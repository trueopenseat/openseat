//! A kubeconfig of a Hub outside the cluster (stage 6, C98, piece 6.4-I),
//! in place of the authority file and the token file of C83.
//!
//! * **The file** is the operator's, under the keys directory, named by
//!   `api_kubeconfig`. It is opened as the token file is (no symbolic
//!   link followed, no FIFO waited on) and judged at every read: a plain
//!   file of the Hub's user, of mode 0600 or narrower. It is read and
//!   parsed again only when it changed (its device, inode, size, change
//!   and modification times), and judged on every request all the same.
//! * **What is taken**: the named context (`api_context`) or the file's
//!   `current-context`; its cluster's `server` (`https://`, as
//!   `api_server`), `certificate-authority` or `certificate-authority-data`
//!   (one is required: the API is checked against a named authority) and
//!   `tls-server-name`; its user's `token`, `tokenFile`,
//!   `client-certificate(-data)` with `client-key(-data)`, or `exec`
//!   (a credential plug-in of `client.authentication.k8s.io/v1`, or
//!   `v1beta1`, which answers in the same form).
//! * **What is refused**, each with its reason: `auth-provider`
//!   (deprecated, removed from kubectl), `insecure-skip-tls-verify: true`,
//!   `proxy-url` (the Hub's client speaks to the API directly; a proxy is
//!   a party between them that it would have to trust with the
//!   credential), user name and password, impersonation (`as`,
//!   `as-groups`, ...), a plug-in with `interactiveMode: Always`, more than
//!   one credential, and any field of a cluster, a user, a context or a
//!   plug-in that this reader does not know: an unknown field may change
//!   what is trusted, and is not ignored. Fields outside the chosen
//!   context's cluster and user (`preferences`, other contexts) are not
//!   read; the context's `namespace` is not used (the entry's is).
//! * **Paths** in the file (`certificate-authority`, `tokenFile`,
//!   `client-certificate`, `client-key`, a plug-in's command with a `/`)
//!   are taken relative to the file's directory, as kubectl does. A token
//!   file and a client key file are judged as the token file of C83 is.
//! * **A plug-in** ([`run_exec`]) runs as the Hub's user, with standard
//!   input closed, in a process group of its own that is killed after
//!   [`PLUGIN_TIMEOUT`], and with an environment of `PATH` and `HOME`, the
//!   plug-in's own `env` list and `KUBERNETES_EXEC_INFO` (the protocol's
//!   input, saying the run is not interactive). Its standard output holds
//!   the credential and is never logged nor quoted in an error; its
//!   standard error is quoted only bounded and redacted ([`redact`]). Its
//!   credential is kept until its `expirationTimestamp` less
//!   [`EXPIRY_MARGIN`], or, without one, until the API answers `401`; a
//!   credential that has already ended is not used.

use super::client::{TokenFileError, open_private, read_token_file, token_expiry, utc_text};
use serde_json::{Map, Value, json};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The largest kubeconfig that is read.
pub const MAX_KUBECONFIG: u64 = 1024 * 1024;
/// How long a credential plug-in may run.
pub const PLUGIN_TIMEOUT: Duration = Duration::from_secs(30);
/// A plug-in's credential is run for again this long before its end.
pub const EXPIRY_MARGIN: i64 = 60;
/// The most of a plug-in's standard output that is read: the credential.
const MAX_PLUGIN_OUTPUT: usize = 1024 * 1024;
/// The most of its standard error that is kept, and quoted.
const STDERR_KEPT: usize = 4096;
const STDERR_SHOWN: usize = 512;
/// After a plug-in failed, it is not run again for this long: the
/// requests in between get the same answer.
const FAILED_PAUSE: Duration = Duration::from_secs(5);

/// The versions of the plug-in protocol that are taken.
pub const EXEC_VERSIONS: [&str; 2] = [
    "client.authentication.k8s.io/v1",
    "client.authentication.k8s.io/v1beta1",
];

/// PEM text, in the file or in a file it names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Pem {
    Data(Vec<u8>),
    File(PathBuf),
}

impl Pem {
    /// The bytes. A file is read as it is now; `private` judges it as the
    /// token file is (a client key).
    pub fn read(&self, private: bool) -> Result<Vec<u8>, String> {
        match self {
            Pem::Data(bytes) => Ok(bytes.clone()),
            Pem::File(path) if private => {
                use std::io::Read as _;
                let (mut file, _) =
                    open_private(path).map_err(|e| e.text_as("key file", path, ""))?;
                let mut bytes = Vec::new();
                file.read_to_end(&mut bytes)
                    .map_err(|e| format!("the key file {} cannot be read: {e}", path.display()))?;
                Ok(bytes)
            }
            Pem::File(path) => std::fs::read(path)
                .map_err(|e| format!("the file {} cannot be read: {e}", path.display())),
        }
    }
}

/// A credential plug-in (`exec`) as the kubeconfig names it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Exec {
    pub api_version: String,
    pub command: String,
    pub args: Vec<String>,
    /// The plug-in's own environment, beside `PATH` and `HOME`.
    pub env: Vec<(String, String)>,
    pub provide_cluster_info: bool,
    /// The kubeconfig's directory: a command with a `/` is relative to it.
    pub dir: PathBuf,
}

impl Exec {
    /// The program to run: a command with a `/` relative to the
    /// kubeconfig's directory, a bare name looked up on `PATH`.
    fn program(&self) -> PathBuf {
        let command = Path::new(&self.command);
        if self.command.contains('/') {
            self.dir.join(command)
        } else {
            command.to_owned()
        }
    }
}

/// The credential of the chosen context's user.
#[derive(Clone, PartialEq, Eq)]
pub enum Credential {
    Token(String),
    TokenFile(PathBuf),
    ClientCertificate { cert: Pem, key: Pem },
    Exec(Exec),
}

impl std::fmt::Debug for Credential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Credential::Token(_) => f.write_str("Token(..)"),
            Credential::TokenFile(p) => write!(f, "TokenFile({})", p.display()),
            Credential::ClientCertificate { cert, .. } => {
                write!(f, "ClientCertificate {{ cert: {cert:?}, key: .. }}")
            }
            Credential::Exec(exec) => write!(f, "Exec({exec:?})"),
        }
    }
}

impl Credential {
    /// What it is, in words, for `check` and `admin status`.
    pub fn kind(&self) -> String {
        match self {
            Credential::Token(_) => "a token in the kubeconfig".to_owned(),
            Credential::TokenFile(p) => format!("a token file ({})", p.display()),
            Credential::ClientCertificate { .. } => "a client certificate".to_owned(),
            Credential::Exec(exec) => format!(
                "a credential plug-in (`exec`: `{}`, {})",
                exec.command, exec.api_version
            ),
        }
    }
}

/// The chosen context of a kubeconfig, as the Hub uses it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Resolved {
    pub context: String,
    /// The server as the file writes it.
    pub server: String,
    pub host: String,
    pub port: u16,
    pub ca: Pem,
    /// The name the API's certificate must hold, where it is not `host`.
    pub tls_server_name: Option<String>,
    pub credential: Credential,
}

impl Resolved {
    /// The name the API's certificate is checked for.
    pub fn server_name(&self) -> &str {
        self.tls_server_name.as_deref().unwrap_or(&self.host)
    }
}

// ---------------------------------------------------------------------
// Reading the file.

/// Counts the aliases of a YAML text: a kubeconfig has none, and an alias
/// is copied by the reader, so that a few lines could be made very large.
struct Aliases(usize);

impl yaml_rust2::parser::EventReceiver for Aliases {
    fn on_event(&mut self, ev: yaml_rust2::parser::Event) {
        if matches!(ev, yaml_rust2::parser::Event::Alias(_)) {
            self.0 += 1;
        }
    }
}

fn to_json(yaml: &yaml_rust2::Yaml) -> Result<Value, String> {
    use yaml_rust2::Yaml;
    Ok(match yaml {
        Yaml::String(s) | Yaml::Real(s) => Value::String(s.clone()),
        Yaml::Integer(i) => Value::from(*i),
        Yaml::Boolean(b) => Value::Bool(*b),
        Yaml::Null => Value::Null,
        Yaml::Array(items) => Value::Array(items.iter().map(to_json).collect::<Result<_, _>>()?),
        Yaml::Hash(map) => {
            let mut out = Map::new();
            for (k, v) in map {
                let key = match k {
                    Yaml::String(s) => s.clone(),
                    _ => return Err("a key of a mapping is not a string".to_owned()),
                };
                out.insert(key, to_json(v)?);
            }
            Value::Object(out)
        }
        Yaml::Alias(_) | Yaml::BadValue => {
            return Err("a value cannot be read (an alias, or a bad tag)".to_owned());
        }
    })
}

/// The text of a kubeconfig as JSON: one YAML document (JSON is YAML too),
/// with no anchors or aliases.
pub fn yaml_to_json(text: &str) -> Result<Value, String> {
    let mut aliases = Aliases(0);
    yaml_rust2::parser::Parser::new_from_str(text)
        .load(&mut aliases, true)
        .map_err(|e| format!("it is not YAML: {e}"))?;
    if aliases.0 > 0 {
        return Err(
            "it uses YAML aliases (`*name`), which a kubeconfig does not need and \
                    which are not taken"
                .to_owned(),
        );
    }
    let docs =
        yaml_rust2::YamlLoader::load_from_str(text).map_err(|e| format!("it is not YAML: {e}"))?;
    match docs.as_slice() {
        [one] => to_json(one),
        [] => Err("it is empty".to_owned()),
        _ => Err("it holds more than one YAML document".to_owned()),
    }
}

fn string<'a>(
    object: &'a Map<String, Value>,
    key: &str,
    what: &str,
) -> Result<Option<&'a str>, String> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.as_str())),
        Some(_) => Err(format!("{what}: `{key}` is not a string")),
    }
}

fn boolean(object: &Map<String, Value>, key: &str, what: &str) -> Result<bool, String> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(b)) => Ok(*b),
        Some(Value::String(s)) if s == "true" || s == "false" => Ok(s == "true"),
        Some(_) => Err(format!("{what}: `{key}` is not true or false")),
    }
}

/// Refuses a field of `object` that is not among `known`, nor among
/// `refused` (whose reasons are given first).
fn only_known(
    object: &Map<String, Value>,
    known: &[&str],
    refused: &[(&str, &str)],
    what: &str,
) -> Result<(), String> {
    for (key, why) in refused {
        if object.contains_key(*key) {
            return Err(format!("{what}: `{key}` is refused: {why}"));
        }
    }
    for key in object.keys() {
        if !known.contains(&key.as_str()) {
            return Err(format!(
                "{what}: the field `{key}` is not known to the Hub, and an unknown field may \
                 change what is trusted, so it is refused. Taken: {}",
                known.join(", ")
            ));
        }
    }
    Ok(())
}

/// The entry named `name` of a list of `{name, <inner>: {...}}`.
fn named<'a>(
    root: &'a Value,
    list: &str,
    inner: &str,
    name: &str,
) -> Result<&'a Map<String, Value>, String> {
    let items: &[Value] = match root.get(list) {
        Some(Value::Array(items)) => items,
        None | Some(Value::Null) => &[],
        Some(_) => return Err(format!("`{list}` is not a list")),
    };
    let mut found = None;
    for item in items {
        if item.get("name").and_then(Value::as_str) == Some(name) {
            if found.is_some() {
                return Err(format!("`{list}` names `{name}` twice"));
            }
            found = Some(item);
        }
    }
    let item = found.ok_or_else(|| format!("`{list}` has no entry named `{name}`"))?;
    match item.get(inner) {
        Some(Value::Object(object)) => Ok(object),
        None | Some(Value::Null) => Err(format!("the entry `{name}` of `{list}` has no `{inner}`")),
        Some(_) => Err(format!(
            "`{inner}` of the entry `{name}` of `{list}` is not a mapping"
        )),
    }
}

fn base64_data(text: &str, what: &str) -> Result<Vec<u8>, String> {
    use base64::Engine as _;
    let compact: String = text.split_whitespace().collect();
    base64::engine::general_purpose::STANDARD
        .decode(compact)
        .map_err(|_| format!("{what} is not base64"))
}

/// One of a field holding a path and its `-data` form.
fn pem_of(
    object: &Map<String, Value>,
    file_key: &str,
    data_key: &str,
    dir: &Path,
    what: &str,
) -> Result<Option<Pem>, String> {
    match (
        string(object, file_key, what)?,
        string(object, data_key, what)?,
    ) {
        (Some(_), Some(_)) => Err(format!(
            "{what}: `{file_key}` and `{data_key}` are both given; give one"
        )),
        (Some(file), None) => Ok(Some(Pem::File(dir.join(file)))),
        (None, Some(data)) => Ok(Some(Pem::Data(base64_data(
            data,
            &format!("{what}: `{data_key}`"),
        )?))),
        (None, None) => Ok(None),
    }
}

/// The chosen context of the kubeconfig `text`, whose directory is `dir`:
/// `context`, or the file's `current-context`. Each refusal names its
/// field and its reason; nothing of a credential is quoted.
pub fn parse(text: &str, dir: &Path, context: Option<&str>) -> Result<Resolved, String> {
    let root = yaml_to_json(text)?;
    if !root.is_object() {
        return Err("it is not a mapping".to_owned());
    }
    let context = match context {
        Some(name) => name.to_owned(),
        None => root
            .get("current-context")
            .and_then(Value::as_str)
            .filter(|c| !c.is_empty())
            .ok_or("it names no `current-context`, and `api_context` names none")?
            .to_owned(),
    };
    let ctx = named(&root, "contexts", "context", &context)
        .map_err(|e| format!("the context `{context}`: {e}"))?;
    let what = format!("the context `{context}`");
    only_known(
        ctx,
        &["cluster", "user", "namespace", "extensions"],
        &[],
        &what,
    )?;
    let cluster_name =
        string(ctx, "cluster", &what)?.ok_or_else(|| format!("{what} names no `cluster`"))?;
    let user_name = string(ctx, "user", &what)?.ok_or_else(|| format!("{what} names no `user`"))?;

    let cluster = named(&root, "clusters", "cluster", cluster_name)?;
    let what = format!("the cluster `{cluster_name}`");
    only_known(
        cluster,
        &[
            "server",
            "certificate-authority",
            "certificate-authority-data",
            "tls-server-name",
            "insecure-skip-tls-verify",
            "disable-compression",
            "extensions",
        ],
        &[(
            "proxy-url",
            "the Hub speaks to the API directly, and a proxy would be a party between them \
             trusted with the credential; route the Hub's host to the API instead",
        )],
        &what,
    )?;
    if boolean(cluster, "insecure-skip-tls-verify", &what)? {
        return Err(format!(
            "{what}: `insecure-skip-tls-verify: true` is refused: the API's certificate is \
             always checked against its authority"
        ));
    }
    let server =
        string(cluster, "server", &what)?.ok_or_else(|| format!("{what} names no `server`"))?;
    let (host, port) = openseat_types::config::parse_api_server(server)
        .map_err(|e| format!("{what}: `server` {e}"))?;
    let ca = pem_of(
        cluster,
        "certificate-authority",
        "certificate-authority-data",
        dir,
        &what,
    )?
    .ok_or_else(|| {
        format!(
            "{what} names no `certificate-authority` or `certificate-authority-data`: the API is \
             checked against a named authority, never the host's"
        )
    })?;
    let tls_server_name = string(cluster, "tls-server-name", &what)?
        .filter(|n| !n.is_empty())
        .map(str::to_owned);

    let user = named(&root, "users", "user", user_name)?;
    let what = format!("the user `{user_name}`");
    only_known(
        user,
        &[
            "token",
            "tokenFile",
            "client-certificate",
            "client-certificate-data",
            "client-key",
            "client-key-data",
            "exec",
            "extensions",
        ],
        &[
            (
                "auth-provider",
                "it is deprecated and was removed from kubectl; use the provider's `exec` \
                 plug-in",
            ),
            (
                "username",
                "a user name and password are not a credential the Hub sends",
            ),
            (
                "password",
                "a user name and password are not a credential the Hub sends",
            ),
            (
                "as",
                "impersonation is not taken; give the Hub's own account",
            ),
            (
                "as-uid",
                "impersonation is not taken; give the Hub's own account",
            ),
            (
                "as-groups",
                "impersonation is not taken; give the Hub's own account",
            ),
            (
                "as-user-extra",
                "impersonation is not taken; give the Hub's own account",
            ),
        ],
        &what,
    )?;
    let mut credentials = Vec::new();
    if let Some(token) = string(user, "token", &what)? {
        let token = token.trim();
        if token.is_empty() {
            return Err(format!("{what}: `token` is empty"));
        }
        credentials.push(Credential::Token(token.to_owned()));
    }
    if let Some(file) = string(user, "tokenFile", &what)? {
        credentials.push(Credential::TokenFile(dir.join(file)));
    }
    let cert = pem_of(
        user,
        "client-certificate",
        "client-certificate-data",
        dir,
        &what,
    )?;
    let key = pem_of(user, "client-key", "client-key-data", dir, &what)?;
    match (cert, key) {
        (Some(cert), Some(key)) => credentials.push(Credential::ClientCertificate { cert, key }),
        (None, None) => {}
        _ => {
            return Err(format!(
                "{what}: a client certificate needs both its certificate and its key"
            ));
        }
    }
    match user.get("exec") {
        None | Some(Value::Null) => {}
        Some(Value::Object(exec)) => credentials.push(Credential::Exec(exec_of(exec, dir, &what)?)),
        Some(_) => return Err(format!("{what}: `exec` is not a mapping")),
    }
    let credential = match credentials.len() {
        1 => credentials.remove(0),
        0 => {
            return Err(format!(
                "{what} has no credential: a `token`, a `tokenFile`, a client certificate or \
                 an `exec` plug-in"
            ));
        }
        _ => {
            return Err(format!(
                "{what} has more than one credential (of `token`, `tokenFile`, a client \
                 certificate and `exec`): give one, so that what is sent is not a guess"
            ));
        }
    };
    Ok(Resolved {
        context,
        server: server.to_owned(),
        host,
        port,
        ca,
        tls_server_name,
        credential,
    })
}

fn exec_of(exec: &Map<String, Value>, dir: &Path, user: &str) -> Result<Exec, String> {
    let what = format!("{user}: `exec`");
    only_known(
        exec,
        &[
            "apiVersion",
            "command",
            "args",
            "env",
            "installHint",
            "provideClusterInfo",
            "interactiveMode",
        ],
        &[],
        &what,
    )?;
    let api_version = string(exec, "apiVersion", &what)?.unwrap_or("");
    if !EXEC_VERSIONS.contains(&api_version) {
        return Err(format!(
            "{what}: `apiVersion` is `{}`; the Hub takes {}",
            api_version.escape_default(),
            EXEC_VERSIONS.join(" and ")
        ));
    }
    let command = string(exec, "command", &what)?
        .filter(|c| !c.is_empty())
        .ok_or_else(|| format!("{what} names no `command`"))?;
    let args = match exec.get("args") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => items
            .iter()
            .map(|a| match a {
                Value::String(s) => Ok(s.clone()),
                Value::Number(n) => Ok(n.to_string()),
                Value::Bool(b) => Ok(b.to_string()),
                _ => Err(format!("{what}: an argument is not a string")),
            })
            .collect::<Result<_, _>>()?,
        Some(_) => return Err(format!("{what}: `args` is not a list")),
    };
    let env = match exec.get("env") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => items
            .iter()
            .map(|e| {
                let name = e.get("name").and_then(Value::as_str);
                let value = match e.get("value") {
                    Some(Value::String(s)) => Some(s.clone()),
                    Some(Value::Number(n)) => Some(n.to_string()),
                    Some(Value::Bool(b)) => Some(b.to_string()),
                    _ => None,
                };
                match (name, value) {
                    (Some(name), Some(value))
                        if !name.is_empty()
                            && !name.contains(['=', '\0'])
                            && !value.contains('\0') =>
                    {
                        Ok((name.to_owned(), value))
                    }
                    _ => Err(format!(
                        "{what}: an entry of `env` is not a `name` and a `value`"
                    )),
                }
            })
            .collect::<Result<_, _>>()?,
        Some(_) => return Err(format!("{what}: `env` is not a list")),
    };
    match string(exec, "interactiveMode", &what)? {
        None | Some("Never" | "IfAvailable") => {}
        Some("Always") => {
            return Err(format!(
                "{what}: `interactiveMode: Always` is refused: the Hub runs the plug-in with no \
                 terminal and nobody to answer it. Log in once by hand where the plug-in keeps \
                 its own session, and use a plug-in that runs without a person"
            ));
        }
        Some(other) => {
            return Err(format!(
                "{what}: `interactiveMode` is `{}`; it is `Never` or `IfAvailable`",
                other.escape_default()
            ));
        }
    }
    Ok(Exec {
        api_version: api_version.to_owned(),
        command: command.to_owned(),
        args,
        env,
        provide_cluster_info: boolean(exec, "provideClusterInfo", &what)?,
        dir: dir.to_owned(),
    })
}

/// How a file was when it was read: a change of any of these reads it
/// again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Stamp {
    dev: u64,
    ino: u64,
    size: u64,
    mtime: (i64, i64),
    ctime: (i64, i64),
}

/// Opens the kubeconfig and judges it as the token file is (C83); its
/// stamp, and its text where `known` is not its stamp.
fn open_kubeconfig(file: &Path, known: Option<Stamp>) -> Result<(Stamp, Option<String>), String> {
    use std::io::Read as _;
    use std::os::unix::fs::MetadataExt;
    let (opened, meta) = open_private(file).map_err(|e| e.text_as("kubeconfig", file, ""))?;
    let stamp = Stamp {
        dev: meta.dev(),
        ino: meta.ino(),
        size: meta.size(),
        mtime: (meta.mtime(), meta.mtime_nsec()),
        ctime: (meta.ctime(), meta.ctime_nsec()),
    };
    if known == Some(stamp) {
        return Ok((stamp, None));
    }
    if meta.size() > MAX_KUBECONFIG {
        return Err(format!(
            "the kubeconfig {} is larger than {MAX_KUBECONFIG} bytes",
            file.display()
        ));
    }
    let mut text = String::new();
    opened
        .take(MAX_KUBECONFIG + 1)
        .read_to_string(&mut text)
        .map_err(|e| format!("the kubeconfig {} cannot be read: {e}", file.display()))?;
    Ok((stamp, Some(text)))
}

/// The kubeconfig `file` as the start judges it, with its chosen context.
pub fn load(file: &Path, context: Option<&str>) -> Result<Resolved, String> {
    let (_, text) = open_kubeconfig(file, None)?;
    let dir = file.parent().unwrap_or(Path::new("/"));
    parse(&text.unwrap_or_default(), dir, context)
        .map_err(|e| format!("the kubeconfig {}: {e}", file.display()))
}

// ---------------------------------------------------------------------
// Running a plug-in.

/// What a plug-in gave.
#[derive(Clone, PartialEq, Eq)]
pub enum ExecCredential {
    Token(String),
    ClientCertificate { cert: Vec<u8>, key: Vec<u8> },
}

impl std::fmt::Debug for ExecCredential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ExecCredential::Token(_) => f.write_str("Token(..)"),
            ExecCredential::ClientCertificate { .. } => f.write_str("ClientCertificate(..)"),
        }
    }
}

/// A plug-in's answer: the credential and its end (seconds since the
/// epoch), where it names one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExecOutput {
    pub credential: ExecCredential,
    pub end: Option<i64>,
}

/// Seconds since the epoch of an RFC 3339 time (`2026-12-17T10:00:00Z`,
/// with a fraction or an offset).
pub fn parse_rfc3339(text: &str) -> Option<i64> {
    let b = text.as_bytes();
    if b.len() < 20 || b[4] != b'-' || b[7] != b'-' || !matches!(b[10], b'T' | b't' | b' ') {
        return None;
    }
    let num = |r: std::ops::Range<usize>| -> Option<i64> {
        let s = text.get(r)?;
        s.bytes()
            .all(|c| c.is_ascii_digit())
            .then(|| s.parse().ok())?
    };
    let (year, month, day) = (num(0..4)?, num(5..7)?, num(8..10)?);
    if b[13] != b':' || b[16] != b':' {
        return None;
    }
    let (h, m, s) = (num(11..13)?, num(14..16)?, num(17..19)?);
    let mut rest = &text[19..];
    if let Some(frac) = rest.strip_prefix('.') {
        let digits = frac.bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 {
            return None;
        }
        rest = &frac[digits..];
    }
    let offset = match rest {
        "Z" | "z" => 0,
        _ => {
            let sign = match rest.as_bytes().first()? {
                b'+' => 1,
                b'-' => -1,
                _ => return None,
            };
            let r = rest.as_bytes();
            if r.len() != 6 || r[3] != b':' {
                return None;
            }
            let oh: i64 = rest.get(1..3)?.parse().ok()?;
            let om: i64 = rest.get(4..6)?.parse().ok()?;
            sign * (oh * 3600 + om * 60)
        }
    };
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || h > 23 || m > 59 || s > 60 {
        return None;
    }
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days * 86_400 + h * 3600 + m * 60 + s - offset)
}

/// A plug-in's standard error as it may be quoted: at most
/// [`STDERR_SHOWN`] characters of one line, with every word that could be
/// a secret replaced: a run of 16 or more characters of a token's
/// alphabet, the word after one such as `token` or `password`, and any of
/// `secrets`.
pub fn redact(stderr: &[u8], secrets: &[&str]) -> String {
    let mut text = String::from_utf8_lossy(stderr).into_owned();
    for secret in secrets {
        if secret.len() >= 4 {
            text = text.replace(secret, "[redacted]");
        }
    }
    let token_char = |c: char| c.is_ascii_alphanumeric() || "+/=_.-~:".contains(c);
    const KEYWORDS: [&str; 9] = [
        "token",
        "secret",
        "password",
        "passwd",
        "bearer",
        "authorization",
        "credential",
        "key",
        "cookie",
    ];
    let mut out = String::new();
    let mut redact_next = false;
    for word in text.split_inclusive(|c: char| c.is_whitespace() || c == ',' || c == ';') {
        let core_end = word
            .find(|c: char| c.is_whitespace() || c == ',' || c == ';')
            .unwrap_or(word.len());
        let (core, sep) = word.split_at(core_end);
        let lower = core.to_ascii_lowercase();
        let keyword = KEYWORDS.iter().any(|k| lower.contains(k));
        // `token=abc` and `"token":"abc"`: the value after the keyword.
        let (head, value) = match core.find(['=', ':']) {
            Some(at) if keyword && at + 1 < core.len() => core.split_at(at + 1),
            _ => (core, ""),
        };
        let long = core
            .split(|c: char| !token_char(c))
            .any(|run| run.len() >= 16 && run.chars().all(token_char));
        if redact_next && !core.is_empty() {
            out.push_str("[redacted]");
            redact_next = false;
        } else if !value.is_empty() {
            out.push_str(head);
            out.push_str("[redacted]");
        } else if long {
            out.push_str("[redacted]");
        } else {
            out.push_str(core);
            if keyword {
                redact_next = true;
            }
        }
        out.push_str(sep);
    }
    let one_line: String = out
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let trimmed = one_line.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut shown: String = trimmed.chars().take(STDERR_SHOWN).collect();
    if trimmed.chars().count() > STDERR_SHOWN {
        shown.push_str(" ...");
    }
    shown
}

/// What a plug-in is given about the cluster with `provideClusterInfo`.
fn cluster_info(resolved: &Resolved) -> Result<Value, String> {
    use base64::Engine as _;
    let ca = resolved.ca.read(false)?;
    let mut cluster = json!({
        "server": resolved.server,
        "certificate-authority-data": base64::engine::general_purpose::STANDARD.encode(ca),
    });
    if let Some(name) = &resolved.tls_server_name {
        cluster["tls-server-name"] = json!(name);
    }
    Ok(cluster)
}

/// Runs a credential plug-in once, as described in the module's text,
/// and reads its answer. `now` is the time in seconds since the epoch;
/// a credential that ends at or before it is refused.
pub async fn run_exec(
    exec: &Exec,
    cluster: Option<Value>,
    timeout: Duration,
    now: i64,
) -> Result<ExecOutput, String> {
    use tokio::io::AsyncReadExt as _;
    let named = format!("the credential plug-in `{}`", exec.command);
    let mut info = json!({
        "apiVersion": exec.api_version,
        "kind": "ExecCredential",
        "spec": {"interactive": false},
    });
    if let Some(cluster) = cluster {
        info["spec"]["cluster"] = cluster;
    }
    let mut command = tokio::process::Command::new(exec.program());
    command
        .args(&exec.args)
        .env_clear()
        .current_dir(&exec.dir)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .process_group(0)
        .kill_on_drop(true);
    for name in ["PATH", "HOME"] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    for (name, value) in &exec.env {
        command.env(name, value);
    }
    command.env("KUBERNETES_EXEC_INFO", info.to_string());
    let mut child = command
        .spawn()
        .map_err(|e| format!("{named} cannot be started: {e}"))?;
    let group = child.id();
    let mut stdout = child.stdout.take().ok_or("no standard output")?;
    let mut stderr = child.stderr.take().ok_or("no standard error")?;
    let run = async {
        let out = async {
            let mut buf = Vec::new();
            (&mut stdout)
                .take(MAX_PLUGIN_OUTPUT as u64 + 1)
                .read_to_end(&mut buf)
                .await
                .map(|_| buf)
        };
        let err = async {
            let mut kept = Vec::new();
            let mut chunk = [0u8; 4096];
            loop {
                match stderr.read(&mut chunk).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let room = STDERR_KEPT.saturating_sub(kept.len());
                        kept.extend_from_slice(&chunk[..n.min(room)]);
                    }
                }
            }
            kept
        };
        let (out, err) = tokio::join!(out, err);
        let status = child.wait().await;
        (out, err, status)
    };
    let (out, err, status) = match tokio::time::timeout(timeout, run).await {
        Ok(done) => done,
        Err(_) => {
            if let Some(pid) = group.and_then(|p| rustix::process::Pid::from_raw(p as i32)) {
                let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
            }
            return Err(format!(
                "{named} did not answer within {} s and was stopped",
                timeout.as_secs()
            ));
        }
    };
    let out = out.map_err(|e| format!("{named}'s output cannot be read: {e}"))?;
    let token_seen: Option<String> = serde_json::from_slice::<Value>(&out)
        .ok()
        .and_then(|v| v.pointer("/status/token")?.as_str().map(str::to_owned));
    let secrets: Vec<&str> = token_seen.as_deref().into_iter().collect();
    let said = |err: &[u8]| {
        let text = redact(err, &secrets);
        if text.is_empty() {
            String::new()
        } else {
            format!("; its standard error, redacted: \"{text}\"")
        }
    };
    let status = status.map_err(|e| format!("{named} cannot be waited for: {e}"))?;
    if !status.success() {
        return Err(format!("{named} failed ({status}){}", said(&err)));
    }
    if out.len() > MAX_PLUGIN_OUTPUT {
        return Err(format!(
            "{named} wrote more than {MAX_PLUGIN_OUTPUT} bytes on its standard output"
        ));
    }
    // From here on nothing of the output is quoted: it holds the
    // credential.
    let answer: Value = serde_json::from_slice(&out).map_err(|_| {
        format!(
            "{named}'s standard output is not JSON (it is not quoted){}",
            said(&err)
        )
    })?;
    if answer.get("kind").and_then(Value::as_str) != Some("ExecCredential")
        || answer.get("apiVersion").and_then(Value::as_str) != Some(exec.api_version.as_str())
    {
        return Err(format!(
            "{named} did not answer an `ExecCredential` of `{}`",
            exec.api_version
        ));
    }
    let status = answer
        .get("status")
        .and_then(Value::as_object)
        .ok_or_else(|| format!("{named}'s answer has no `status`"))?;
    let text = |key: &str| {
        status
            .get(key)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    };
    let credential = match (
        text("token"),
        text("clientCertificateData"),
        text("clientKeyData"),
    ) {
        (Some(token), None, None) => ExecCredential::Token(token.trim().to_owned()),
        (None, Some(cert), Some(key)) => ExecCredential::ClientCertificate {
            cert: cert.as_bytes().to_vec(),
            key: key.as_bytes().to_vec(),
        },
        (None, None, None) => {
            return Err(format!(
                "{named}'s answer holds no `token` and no client certificate"
            ));
        }
        (None, _, _) => {
            return Err(format!(
                "{named}'s answer holds only one of `clientCertificateData` and `clientKeyData`"
            ));
        }
        (Some(_), _, _) => {
            return Err(format!(
                "{named}'s answer holds both a `token` and a client certificate: give one"
            ));
        }
    };
    let end = match status.get("expirationTimestamp") {
        None | Some(Value::Null) => None,
        Some(Value::String(at)) => Some(parse_rfc3339(at).ok_or_else(|| {
            format!(
                "{named}'s `expirationTimestamp` `{}` is not an RFC 3339 time",
                at.escape_default()
            )
        })?),
        Some(_) => return Err(format!("{named}'s `expirationTimestamp` is not a time")),
    };
    if let Some(end) = end
        && end <= now
    {
        return Err(format!(
            "{named} gave a credential that ended at {}: it is not used",
            utc_text(end)
        ));
    }
    Ok(ExecOutput { credential, end })
}

// ---------------------------------------------------------------------
// The live kubeconfig of a client.

/// What one request is sent with, from the kubeconfig as it is now.
pub struct Prepared {
    /// Which file's reading and which plug-in's credential it is of: a
    /// connection is used again only for the same.
    pub generation: (u64, u64),
    pub host: String,
    pub port: u16,
    pub server_name: String,
    pub ca: Pem,
    /// The client certificate and its key, PEM.
    pub client: Option<(Pem, Pem)>,
    pub bearer: Option<String>,
    /// Plain HTTP: no TLS, and no token sent (a local proxy, and tests).
    pub plain: bool,
}

/// A plug-in's credential as kept.
struct Issued {
    id: u64,
    output: ExecOutput,
    /// When it is run for again: its end less the margin.
    renew_at: Option<i64>,
}

#[derive(Default)]
struct ExecState {
    exec: Option<Exec>,
    issued: Option<Arc<Issued>>,
    failed: Option<(Instant, Exec, String)>,
}

struct Loaded {
    stamp: Stamp,
    version: u64,
    resolved: Arc<Resolved>,
}

/// The kubeconfig of one client: read again when it changed, judged at
/// every request, and the credential of its plug-in kept.
pub struct Live {
    file: PathBuf,
    context: Option<String>,
    loaded: Mutex<Option<Loaded>>,
    exec: tokio::sync::Mutex<ExecState>,
    /// The last credential's id and end, for [`Live::seen`] without the
    /// lock a running plug-in holds.
    last: Mutex<Option<(u64, Option<i64>)>>,
    versions: AtomicU64,
    /// The id of the last plug-in credential the API answered `401` to.
    refused: AtomicU64,
    timeout: Duration,
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

impl Live {
    pub fn new(file: PathBuf, context: Option<String>) -> Live {
        Live {
            file,
            context,
            loaded: Mutex::new(None),
            exec: tokio::sync::Mutex::new(ExecState::default()),
            last: Mutex::new(None),
            versions: AtomicU64::new(0),
            refused: AtomicU64::new(0),
            timeout: PLUGIN_TIMEOUT,
        }
    }

    /// The same with another time limit for its plug-in: for tests.
    pub fn with_timeout(mut self, timeout: Duration) -> Live {
        self.timeout = timeout;
        self
    }

    pub fn file(&self) -> &Path {
        &self.file
    }

    /// The chosen context as the file holds it now, and its reading's
    /// version: the file judged, and read again where it changed.
    pub fn current(&self) -> Result<(u64, Arc<Resolved>), String> {
        let known = self
            .loaded
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|l| l.stamp);
        let (stamp, text) = open_kubeconfig(&self.file, known)?;
        let mut loaded = self.loaded.lock().unwrap_or_else(|e| e.into_inner());
        if let (None, Some(l)) = (&text, loaded.as_ref())
            && l.stamp == stamp
        {
            return Ok((l.version, l.resolved.clone()));
        }
        let text = match text {
            Some(text) => text,
            // Changed between the two looks: read it whole.
            None => open_kubeconfig(&self.file, None)?.1.unwrap_or_default(),
        };
        let dir = self.file.parent().unwrap_or(Path::new("/"));
        let resolved = Arc::new(
            parse(&text, dir, self.context.as_deref())
                .map_err(|e| format!("the kubeconfig {}: {e}", self.file.display()))?,
        );
        let version = self.versions.fetch_add(1, Ordering::Relaxed) + 1;
        *loaded = Some(Loaded {
            stamp,
            version,
            resolved: resolved.clone(),
        });
        Ok((version, resolved))
    }

    /// The credential of a plug-in, kept or run for now.
    async fn issued(&self, exec: &Exec, resolved: &Resolved) -> Result<Arc<Issued>, String> {
        let mut state = self.exec.lock().await;
        if state.exec.as_ref() != Some(exec) {
            *state = ExecState {
                exec: Some(exec.clone()),
                ..ExecState::default()
            };
        }
        let now = now_secs();
        if let Some(issued) = &state.issued
            && issued.id != self.refused.load(Ordering::Relaxed)
            && issued.renew_at.is_none_or(|at| now < at)
            && issued.output.end.is_none_or(|end| now < end)
        {
            return Ok(issued.clone());
        }
        if let Some((at, failed_exec, why)) = &state.failed
            && failed_exec == exec
            && at.elapsed() < FAILED_PAUSE
        {
            return Err(why.clone());
        }
        let cluster = if exec.provide_cluster_info {
            Some(cluster_info(resolved)?)
        } else {
            None
        };
        match run_exec(exec, cluster, self.timeout, now).await {
            Ok(output) => {
                let id = self.versions.fetch_add(1, Ordering::Relaxed) + 1;
                let renew_at = output.end.map(|end| end - EXPIRY_MARGIN);
                *self.last.lock().unwrap_or_else(|e| e.into_inner()) = Some((id, output.end));
                self.record_end(output.end);
                let issued = Arc::new(Issued {
                    id,
                    output,
                    renew_at,
                });
                state.issued = Some(issued.clone());
                state.failed = None;
                Ok(issued)
            }
            Err(why) => {
                state.issued = None;
                state.failed = Some((Instant::now(), exec.clone(), why.clone()));
                Err(why)
            }
        }
    }

    /// What the next request is sent with.
    pub async fn prepare(self: &Arc<Self>) -> Result<Prepared, String> {
        let (version, resolved) = {
            let live = self.clone();
            tokio::task::spawn_blocking(move || live.current())
                .await
                .map_err(|e| format!("the kubeconfig cannot be read: {e}"))??
        };
        let mut prepared = Prepared {
            generation: (version, 0),
            host: resolved.host.clone(),
            port: resolved.port,
            server_name: resolved.server_name().to_owned(),
            ca: resolved.ca.clone(),
            client: None,
            bearer: None,
            plain: false,
        };
        match &resolved.credential {
            Credential::Token(token) => prepared.bearer = Some(token.clone()),
            Credential::TokenFile(file) => {
                let path = file.clone();
                let token = tokio::task::spawn_blocking(move || read_token_file(&path))
                    .await
                    .map_err(|e| format!("the token file cannot be read: {e}"))?
                    .map_err(|e: TokenFileError| e.text(file, ""))?;
                prepared.bearer = Some(token);
            }
            Credential::ClientCertificate { cert, key } => {
                prepared.client = Some((cert.clone(), key.clone()));
            }
            Credential::Exec(exec) => {
                let issued = self.issued(exec, &resolved).await?;
                prepared.generation.1 = issued.id;
                match &issued.output.credential {
                    ExecCredential::Token(token) => prepared.bearer = Some(token.clone()),
                    ExecCredential::ClientCertificate { cert, key } => {
                        prepared.client = Some((Pem::Data(cert.clone()), Pem::Data(key.clone())));
                    }
                }
            }
        }
        Ok(prepared)
    }

    /// The API answered `401` to a request sent with `prepared`: a
    /// plug-in's credential it carried is not kept, and the next request
    /// runs the plug-in again. A credential already replaced is left.
    pub fn unauthorized(&self, prepared: &Prepared) {
        let id = prepared.generation.1;
        if id != 0 {
            // Read under the lock of the next run for a credential: a
            // credential of this id is not given again.
            self.refused.store(id, Ordering::Relaxed);
        }
    }

    /// What `check` and `admin status` say of it: the context, the
    /// server, the credential's kind and its end where known.
    pub fn seen(&self) -> Result<CredentialSeen, String> {
        let (_, resolved) = self.current()?;
        let last = *self.last.lock().unwrap_or_else(|e| e.into_inner());
        Ok(seen_of(&resolved, last.map(|(_, end)| end)))
    }
}

/// What `check` and `admin status` say of the credential of a kubeconfig.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CredentialSeen {
    pub context: String,
    pub server: String,
    /// The credential's kind, in words ([`Credential::kind`]).
    pub kind: String,
    /// Its end, seconds since the epoch: from a token's claims, a client
    /// certificate's `notAfter`, or a plug-in's `expirationTimestamp`;
    /// `Ok(None)` where none is known, `Err` where it could not be read.
    pub end: Result<Option<i64>, String>,
    /// For a plug-in: whether it has run in this process.
    pub exec_ran: Option<bool>,
}

/// The end of the first certificate of PEM text (`notAfter`).
pub fn certificate_end(pem: &[u8]) -> Result<i64, String> {
    use rustls::pki_types::CertificateDer;
    use rustls::pki_types::pem::PemObject;
    let first = CertificateDer::pem_slice_iter(pem)
        .next()
        .ok_or("it holds no certificate")?
        .map_err(|e| format!("it cannot be read: {e}"))?;
    let info = openseat_agent::pki::cert_info(&first)?;
    Ok(info
        .not_after
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX)))
}

/// What is seen of `resolved`'s credential; `exec_end`: the end of the
/// credential its plug-in last gave in this process, if it ran.
pub fn seen_of(resolved: &Resolved, exec_end: Option<Option<i64>>) -> CredentialSeen {
    let mut exec_ran = None;
    let end = match &resolved.credential {
        Credential::Token(token) => Ok(token_expiry(token)),
        Credential::TokenFile(file) => read_token_file(file)
            .map(|t| token_expiry(&t))
            .map_err(|e| e.text(file, "")),
        Credential::ClientCertificate { cert, .. } => cert
            .read(false)
            .and_then(|pem| certificate_end(&pem))
            .map(Some)
            .map_err(|e| format!("the client certificate's end: {e}")),
        Credential::Exec(_) => {
            exec_ran = Some(exec_end.is_some());
            Ok(exec_end.flatten())
        }
    };
    CredentialSeen {
        context: resolved.context.clone(),
        server: resolved.server.clone(),
        kind: resolved.credential.kind(),
        end,
        exec_ran,
    }
}

/// The ends of the credentials plug-ins gave in this process, by
/// kubeconfig and context, for `admin status`, which reads the file but
/// runs no plug-in.
static EXEC_ENDS: Mutex<Vec<(ExecKey, Option<i64>)>> = Mutex::new(Vec::new());

/// A kubeconfig and its context, as `api_kubeconfig` and `api_context`
/// name them.
type ExecKey = (PathBuf, Option<String>);

impl Live {
    fn record_end(&self, end: Option<i64>) {
        let key = (self.file.clone(), self.context.clone());
        let mut ends = EXEC_ENDS.lock().unwrap_or_else(|e| e.into_inner());
        match ends.iter_mut().find(|(k, _)| *k == key) {
            Some(entry) => entry.1 = end,
            None => ends.push((key, end)),
        }
    }
}

/// What `admin status` says of the kubeconfig `file` with `context`: read
/// and judged now; a plug-in is not run, and the end of its credential is
/// the one it last gave in this process.
pub fn seen_in_file(file: &Path, context: Option<&str>) -> Result<CredentialSeen, String> {
    let resolved = load(file, context)?;
    let key = (file.to_owned(), context.map(str::to_owned));
    let end = EXEC_ENDS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .find(|(k, _)| *k == key)
        .map(|(_, end)| *end);
    Ok(seen_of(&resolved, end))
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: &str = "apiVersion: v1
kind: Config
clusters:
- name: c
  cluster:
    server: https://192.0.2.20:6443
    certificate-authority-data: Y2E=
contexts:
- name: ctx
  context:
    cluster: c
    user: u
current-context: ctx
users:
- name: u
  user:
    token: t0ken
";

    fn refused(text: &str, said: &[&str]) {
        let why = parse(text, Path::new("/k"), None).unwrap_err();
        for part in said {
            assert!(why.contains(part), "`{part}` not in: {why}");
        }
    }

    /// [6.4-I] The parts of a context the Hub takes, and the relative
    /// paths taken from the file's directory.
    #[test]
    fn a_context_is_read_with_its_server_authority_and_credential() {
        let resolved = parse(BASE, Path::new("/k"), None).unwrap();
        assert_eq!(resolved.context, "ctx");
        assert_eq!(
            (resolved.host.as_str(), resolved.port),
            ("192.0.2.20", 6443)
        );
        assert_eq!(resolved.ca, Pem::Data(b"ca".to_vec()));
        assert_eq!(resolved.server_name(), "192.0.2.20");
        assert_eq!(resolved.credential, Credential::Token("t0ken".into()));
        let files = BASE
            .replace(
                "certificate-authority-data: Y2E=",
                "certificate-authority: pki/ca.crt\n    tls-server-name: api.cluster.example",
            )
            .replace(
                "token: t0ken",
                "client-certificate: c.crt\n    client-key: /abs/c.key",
            );
        let resolved = parse(&files, Path::new("/k"), None).unwrap();
        assert_eq!(resolved.ca, Pem::File("/k/pki/ca.crt".into()));
        assert_eq!(resolved.server_name(), "api.cluster.example");
        assert_eq!(
            resolved.credential,
            Credential::ClientCertificate {
                cert: Pem::File("/k/c.crt".into()),
                key: Pem::File("/abs/c.key".into()),
            }
        );
        // JSON is YAML too; `false` is taken for the switch.
        let json = r#"{"clusters":[{"name":"c","cluster":{"server":"https://192.0.2.20",
            "certificate-authority-data":"Y2E=","insecure-skip-tls-verify":false}}],
            "contexts":[{"name":"ctx","context":{"cluster":"c","user":"u"}}],
            "users":[{"name":"u","user":{"tokenFile":"t"}}]}"#;
        let resolved = parse(json, Path::new("/k"), Some("ctx")).unwrap();
        assert_eq!(resolved.port, 443);
        assert_eq!(resolved.credential, Credential::TokenFile("/k/t".into()));
        // The debug form never shows a token.
        assert!(!format!("{:?}", parse(BASE, Path::new("/k"), None)).contains("t0ken"));
    }

    /// [6.4-I] Each refusal of a kubeconfig, with its field and reason.
    #[test]
    fn what_is_not_taken_is_refused_with_its_reason() {
        refused(
            &BASE.replace("current-context: ctx\n", ""),
            &["current-context"],
        );
        refused(
            &BASE.replace("    token: t0ken", "    auth-provider:\n      name: oidc"),
            &["auth-provider", "deprecated"],
        );
        refused(
            &BASE.replace(
                "    server:",
                "    insecure-skip-tls-verify: true\n    server:",
            ),
            &["insecure-skip-tls-verify", "refused"],
        );
        refused(
            &BASE.replace(
                "    server:",
                "    proxy-url: socks5://192.0.2.30:1080\n    server:",
            ),
            &["proxy-url", "refused"],
        );
        refused(
            &BASE.replace("    server:", "    unknown-switch: 1\n    server:"),
            &["unknown-switch", "not known"],
        );
        refused(
            &BASE.replace("    token: t0ken", "    token: t0ken\n    as: admin"),
            &["`as`", "impersonation"],
        );
        refused(
            &BASE.replace("    token: t0ken", "    token: t0ken\n    username: a\n"),
            &["username"],
        );
        refused(
            &BASE.replace("    user: u\n", "    user: u\n    weird: 1\n"),
            &["weird"],
        );
        refused(
            &BASE.replace("    certificate-authority-data: Y2E=\n", ""),
            &["certificate-authority", "named authority"],
        );
        refused(
            &BASE.replace("https://192.0.2.20:6443", "http://192.0.2.20:6443"),
            &["server", "https"],
        );
        refused(
            &BASE.replace(
                "https://192.0.2.20:6443",
                "https://192.0.2.20:6443/k8s/clusters/c1",
            ),
            &["server"],
        );
        refused(
            &BASE.replace("    token: t0ken", "    token: t0ken\n    tokenFile: t"),
            &["more than one credential"],
        );
        refused(
            &BASE.replace("    token: t0ken", "    client-certificate-data: Y2E="),
            &["both its certificate and its key"],
        );
        refused(
            &BASE.replace("    token: t0ken", "    extensions: []"),
            &["no credential"],
        );
        refused(
            &BASE.replace(
                "certificate-authority-data: Y2E=",
                "certificate-authority-data: Y2E=\n    certificate-authority: ca.crt",
            ),
            &["give one"],
        );
        refused(&BASE.replace("Y2E=", "\"%%\""), &["base64"]);
        refused(
            &format!("{BASE}---\n{BASE}"),
            &["more than one YAML document"],
        );
        refused(
            &BASE.replace("- name: u\n  user: &u\n", "").replace(
                "  user:\n    token: t0ken",
                "  user: &a\n    token: t0ken\nx: *a",
            ),
            &["aliases"],
        );
        refused(
            &BASE.replace("- name: c\n", "- name: c\n  cluster: {}\n- name: c\n"),
            &["twice"],
        );
        refused("[]", &["not a mapping"]);
        refused(
            &BASE.replace("user: u\n", "user: none\n"),
            &["users", "none"],
        );
        let exec = |more: &str| {
            BASE.replace(
                "    token: t0ken",
                &format!(
                    "    exec:\n      apiVersion: client.authentication.k8s.io/v1\n      \
                     command: get-token\n{more}"
                ),
            )
        };
        let resolved = parse(&exec("      interactiveMode: Never\n      args: [a, 1]\n      env:\n      - name: A\n        value: b\n"), Path::new("/k"), None).unwrap();
        let Credential::Exec(spec) = resolved.credential else {
            panic!()
        };
        assert_eq!(spec.args, ["a", "1"]);
        assert_eq!(spec.env, [("A".to_owned(), "b".to_owned())]);
        assert_eq!(spec.program(), Path::new("get-token"));
        refused(
            &exec("      interactiveMode: Always\n"),
            &["interactiveMode: Always", "refused"],
        );
        refused(
            &exec("      interactiveMode: Sometimes\n"),
            &["interactiveMode"],
        );
        refused(
            &exec("      unknownFlag: true\n"),
            &["unknownFlag", "not known"],
        );
        refused(&exec("      env:\n      - name: A\n"), &["env"]);
        refused(
            &exec("").replace(
                "client.authentication.k8s.io/v1",
                "client.authentication.k8s.io/v1alpha1",
            ),
            &["apiVersion", "v1alpha1"],
        );
        let relative = parse(
            &exec("").replace("command: get-token", "command: ./bin/get-token"),
            Path::new("/k"),
            None,
        )
        .unwrap();
        let Credential::Exec(spec) = relative.credential else {
            panic!()
        };
        assert_eq!(spec.program(), Path::new("/k/./bin/get-token"));
    }

    /// [6.4-I] A plug-in's error is quoted bounded, on one line, with
    /// every word that may be a secret replaced.
    #[test]
    fn a_plugins_error_is_redacted_and_bounded() {
        let said = redact(
            b"error: token=abcdefgh password: hunter2\nkey sk-12\nAuthorization: Bearer eyJhbGciOiJSUzI1NiJ9.e30.c2ln\nplain words stay",
            &["sk-12"],
        );
        for secret in ["abcdefgh", "hunter2", "sk-12", "eyJhbGci"] {
            assert!(!said.contains(secret), "{secret} in {said}");
        }
        assert!(
            said.contains("plain words stay") && said.contains("error:"),
            "{said}"
        );
        assert!(!said.contains('\n'));
        let long = redact("a ".repeat(5000).as_bytes(), &[]);
        assert!(long.chars().count() <= STDERR_SHOWN + 4, "{}", long.len());
    }

    /// [6.4-I] `expirationTimestamp` is RFC 3339, with a fraction or an
    /// offset.
    #[test]
    fn an_expiration_timestamp_is_read_as_rfc_3339() {
        assert_eq!(parse_rfc3339("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_rfc3339("2026-12-17T10:00:00Z"), Some(1_797_501_600));
        assert_eq!(
            parse_rfc3339("2026-12-17T10:00:00.123456789Z"),
            Some(1_797_501_600)
        );
        assert_eq!(
            parse_rfc3339("2026-12-17T12:00:00+02:00"),
            Some(1_797_501_600)
        );
        for bad in [
            "2026-12-17",
            "2026-12-17T10:00:00",
            "2026-13-01T00:00:00Z",
            "x026-12-17T10:00:00Z",
            "2026-12-17T10:00:00+0200",
        ] {
            assert_eq!(parse_rfc3339(bad), None, "{bad}");
        }
    }
}
