//! What the end-to-end tests share: a real `openseat-hub serve` process
//! with the testing-only `process` backend in a temporary directory, the
//! real `openseat` CLI, and a small HTTP client that names its `Host`
//! itself, so that no test depends on DNS.
//!
//! The neutral suite (C46): the end-to-end tests that name no mechanism
//! run on the backend `OPENSEAT_TEST_BACKEND` names. Unset, or `process`,
//! is the `process` backend, as above. `systemd` is the systemd backend
//! of a host that `scripts/host-tests.sh` set up: the Hub then uses the
//! helper's data directory, interpreters, tools and user range, from the
//! configuration `OPENSEAT_HOST_CONFIG` names. `podman` is the `podman`
//! backend of a host with the kind's set-up (piece 4.3-L): the Hub then
//! takes its whole configuration from `OPENSEAT_HOST_CONFIG`, which
//! `tests/research/podman-43f.sh` writes with the `podman` entry and the
//! test image. Any other value fails the test. A part of a neutral test
//! that names a mechanism of the `process` backend asks [`mechanism_only`]
//! first, which says aloud that it is skipped elsewhere. A part that a
//! decision of the plan keeps off the `podman` kind asks
//! [`left_out_on_podman`], which names the decision.

#![allow(dead_code)]

pub mod toolchain;

use futures_util::{SinkExt, StreamExt};
use openseat_types::config::HubConfig;
use openseat_types::paths::Prefix;
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

pub const HUB_HOST: &str = "localhost";
pub const CONTENT_DOMAIN: &str = "apps.test";
pub const PYTHON: &str = "/usr/local/bin/python3";
pub const ADMIN_PASSWORD: &str = "correct horse battery staple";

/// The `[database]` table of the Hub whose files are in `dir`: none, so
/// that it is on SQLite, unless `OPENSEAT_TEST_POSTGRES` names a server;
/// then a role and schema of its own, the same on each call (5.1-C2).
pub fn test_database(dir: &Path) -> String {
    openseat_store::testing_postgres::database_table_for(dir)
}

/// `config` with the table of [`test_database`], unless it has a
/// `[database]` table of its own.
fn with_test_database(config: String, dir: &Path) -> String {
    if config.starts_with("[database]") || config.contains("\n[database]") {
        return config;
    }
    format!("{config}{}", test_database(dir))
}

/// Whether the Hubs of this run are on Postgres.
pub fn on_postgres() -> bool {
    openseat_store::testing_postgres::server().is_some()
}

/// The store of a Hub, opened beside it as its configuration says: the
/// SQLite file of its data directory, or its schema on Postgres. For
/// reading what the Hub wrote.
pub async fn store_of(config_path: &Path) -> openseat_store::HubStore {
    let text = std::fs::read_to_string(config_path).unwrap();
    let config = openseat_types::config::HubConfig::parse(&text).unwrap();
    match config.database.kind {
        openseat_types::config::DatabaseKind::Sqlite => {
            let layout = openseat_types::paths::Layout::new(&config.server.data_dir, "/tmp");
            openseat_store::sqlite::SqliteStore::open(&layout.database(), 0)
                .await
                .expect("the Hub's SQLite file opens")
                .into()
        }
        #[cfg(feature = "postgres")]
        openseat_types::config::DatabaseKind::Postgres => {
            let uid = rustix::process::geteuid().as_raw();
            let settings = openseat_hub::environment::pg_settings(&config.database, uid).unwrap();
            openseat_store::postgres::PgStore::open_with(
                &settings,
                0,
                openseat_store::postgres::Migrations::None,
            )
            .await
            .expect("the Hub's schema opens")
            .into()
        }
        #[cfg(not(feature = "postgres"))]
        openseat_types::config::DatabaseKind::Postgres => {
            panic!("this build of the tests has no PostgreSQL")
        }
    }
}

/// The path of the fixture `name`, in the directory with the fixtures'
/// files.
pub fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

pub fn hub_binary() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_openseat-hub"))
}

/// Keeps a Hub started by a test from taking the test runner's own pod,
/// when the runner is one, for its own (stage 6, C33 (e)): without the
/// cluster's variables, and with the service account's token pointed at
/// a file that is not there. A test of that rule sets them again.
pub fn outside_a_cluster(command: &mut Command) -> &mut Command {
    command
        .env_remove("KUBERNETES_SERVICE_HOST")
        .env_remove("KUBERNETES_SERVICE_PORT")
        .env(
            "OPENSEAT_TEST_SERVICE_ACCOUNT_TOKEN",
            "/nonexistent/openseat-test-service-account-token",
        )
}

/// The real CLI, built once from the workspace into the same target
/// directory as the Hub's binary.
pub fn cli_binary() -> PathBuf {
    static BUILT: OnceLock<PathBuf> = OnceLock::new();
    BUILT
        .get_or_init(|| {
            // Host tests run as a user that cannot write to the build
            // directory; their runner builds the CLI first and names it.
            if let Some(built) = std::env::var_os("OPENSEAT_CLI_BINARY") {
                return PathBuf::from(built);
            }
            let hub = hub_binary();
            let dir = hub.parent().expect("the binary is in a directory");
            let release = dir.ends_with("release");
            let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_owned());
            let mut build = Command::new(cargo);
            build
                .current_dir(env!("CARGO_MANIFEST_DIR"))
                .args(["build", "-p", "openseat-cli"]);
            if release {
                build.arg("--release");
            }
            let output = build.output().expect("cargo runs");
            assert!(
                output.status.success(),
                "building the CLI failed:\n{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let cli = dir.join("openseat");
            assert!(cli.is_file(), "{} was not built", cli.display());
            cli
        })
        .clone()
}

pub fn find_uv() -> PathBuf {
    let path = std::env::var_os("PATH").expect("PATH is set");
    std::env::split_paths(&path)
        .map(|dir| dir.join("uv"))
        .find(|candidate| candidate.is_file())
        .expect("uv is on the PATH")
}

/// The version of the Python a test's Hub lists: `PYTHON`'s, on
/// `systemd` the helper's first, on `podman` the first of the first image.
pub fn python_version() -> String {
    match test_backend() {
        TestBackend::Systemd => return host_config().interpreters.python[0].version.clone(),
        TestBackend::Podman => {
            let host = host_config();
            return host
                .images
                .first()
                .and_then(|image| image.python.first())
                .map(|python| python.version.clone())
                .unwrap_or_else(|| {
                    panic!("the configuration of OPENSEAT_HOST_CONFIG lists no image with a Python")
                });
        }
        TestBackend::Process => {}
    }
    let output = Command::new(PYTHON)
        .args(["-c", "import platform; print(platform.python_version())"])
        .output()
        .expect("python runs");
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

// ------------------------------------------------------------ backends

/// The variable that chooses the backend of the neutral suite.
pub const BACKEND_VARIABLE: &str = "OPENSEAT_TEST_BACKEND";

/// The backend the content of a test's Hub runs on (C46).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TestBackend {
    /// The testing-only `process` backend, in the test's own directory.
    Process,
    /// The systemd backend, over the helper `scripts/host-tests.sh` runs.
    Systemd,
    /// The `podman` backend of a host with the kind's set-up, with the
    /// test image (piece 4.3-L; `tests/research/podman-43f.sh NEUTRAL`).
    Podman,
}

impl TestBackend {
    /// The backend a value of `OPENSEAT_TEST_BACKEND` names. No value is
    /// `process`.
    pub fn named(value: Option<&str>) -> Result<TestBackend, String> {
        match value {
            None | Some("process") => Ok(TestBackend::Process),
            Some("systemd") => Ok(TestBackend::Systemd),
            Some("podman") => Ok(TestBackend::Podman),
            Some(other) => Err(format!(
                "{BACKEND_VARIABLE} is `{other}`: the end-to-end tests run on `process` (the \
                 default), `systemd` or `podman`"
            )),
        }
    }
}

/// The backend of this run of the tests. Fails the test for a value it
/// does not know.
pub fn test_backend() -> TestBackend {
    let value = std::env::var_os(BACKEND_VARIABLE).map(|v| v.to_string_lossy().into_owned());
    TestBackend::named(value.as_deref()).unwrap_or_else(|why| panic!("{why}"))
}

/// Whether the part of a neutral test that follows is skipped because it
/// names a mechanism of the `process` backend: its files, `/proc`, or
/// content that runs as the test's own user. On `process` it runs. On
/// any other backend this says so and returns true.
pub fn mechanism_only(what: &str) -> bool {
    match test_backend() {
        TestBackend::Process => false,
        TestBackend::Systemd | TestBackend::Podman => {
            eprintln!("SKIPPED (names a mechanism): {what}");
            true
        }
    }
}

/// Whether the part of a neutral test that follows is left out because it
/// reads what a backend keeps in the Hub's data directory: environments,
/// bundles and runs' trees. The `process` and `systemd` kinds keep them
/// there; the `podman` kind keeps them in trees of its own, which the
/// Hub's user cannot read (C89, `docs/podman.md`). On `podman` this says
/// so with that row, as [`left_out_on_podman`] does, and returns true.
pub fn trees_in_hub_data_only(what: &str) -> bool {
    left_out_on_podman(what, "C89")
}

/// The variable that names a Podman version outside the tested line
/// (4.9.x) for a run on a test host that has another one. Set, every
/// `podman` entry of a configuration a test writes names it as
/// `accept_version`; unset, nothing changes.
pub const ACCEPT_VERSION_VARIABLE: &str = "OPENSEAT_TEST_PODMAN_ACCEPT_VERSION";

/// Names the version of [`ACCEPT_VERSION_VARIABLE`], when it is set, as
/// `accept_version` of every `podman` entry of `config` (a configuration
/// as a table).
pub fn accept_podman_version(config: &mut toml::Table) {
    let Ok(version) = std::env::var(ACCEPT_VERSION_VARIABLE) else {
        return;
    };
    if version.is_empty() {
        return;
    }
    let Some(backends) = config
        .get_mut("backends")
        .and_then(toml::Value::as_array_mut)
    else {
        return;
    };
    for entry in backends.iter_mut().filter_map(toml::Value::as_table_mut) {
        if entry.get("kind").and_then(toml::Value::as_str) != Some("podman") {
            continue;
        }
        let podman = entry
            .entry("podman")
            .or_insert_with(|| toml::Value::Table(toml::Table::new()));
        if let Some(podman) = podman.as_table_mut() {
            podman.insert(
                "accept_version".into(),
                toml::Value::String(version.clone()),
            );
        }
    }
}

/// Whether the neutral test, or the part of it that follows, is left out
/// on this run's backend by a decision of the plan: on `podman` it prints
/// `LEFT OUT on podman (<row>): <what>` and returns true; elsewhere it
/// returns false. `row` names the decision, such as `C108` for R. Nothing
/// is left out because it fails: only what the decision excludes. Every
/// such line, and every line of [`mechanism_only`], is in the fixed list
/// of `tests/research/podman-43f.sh`, which says whether the whole test
/// or a part is left out and fails a run whose lines differ (C145(3)).
pub fn left_out_on_podman(what: &str, row: &str) -> bool {
    if test_backend() != TestBackend::Podman {
        return false;
    }
    use std::io::Write;
    let _ = writeln!(std::io::stderr(), "LEFT OUT on podman ({row}): {what}");
    true
}

/// Whether a test of the safeguards of the `process` backend skips: on
/// Postgres the configuration names `database.password_file`, a
/// credential file that such a Hub refuses while its safeguards are in
/// force (C50), so these tests run on SQLite only. Says so on the
/// terminal, past the harness's capture.
pub fn safeguards_need_sqlite(what: &str) -> bool {
    if !on_postgres() {
        return false;
    }
    use std::io::Write;
    let _ = writeln!(
        std::io::stderr(),
        "SKIPPED on Postgres (the safeguards refuse its password file): {what}"
    );
    true
}

/// The helper's configuration: a Hub on the systemd backend must use the
/// same data directory, interpreters, tools and user range.
pub fn host_config() -> HubConfig {
    let path = std::env::var_os("OPENSEAT_HOST_CONFIG")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            panic!("set OPENSEAT_HOST_CONFIG to the test configuration (no default, C156)")
        });
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| {
        panic!(
            "cannot read the helper's configuration {}: {e}. Set OPENSEAT_HOST_CONFIG",
            path.display()
        )
    });
    HubConfig::parse(&text).unwrap_or_else(|e| panic!("{}: {}", path.display(), e.message))
}

/// The prefix of the host configuration's namespace. A configuration
/// without `isolation.namespace` is refused: the tests never use the
/// default prefix's names, which an installation may hold.
pub fn host_prefix() -> Prefix {
    let config = host_config();
    assert!(
        config.isolation.namespace.is_some(),
        "the host tests refuse a configuration without `isolation.namespace`"
    );
    config.isolation.prefix()
}

/// The unit of `kind` (`i`, `r`, `b`, `p` or `n`) and `id` in the host
/// configuration's prefix: `<prefix>-<kind>-<id>.service`.
pub fn host_unit(kind: char, id: &str) -> String {
    format!("{}-{kind}-{id}.service", host_prefix().name())
}

/// The pattern of the units of `kind` in the host configuration's prefix.
pub fn host_pattern(kind: char) -> String {
    format!("{}-{kind}-*", host_prefix().name())
}

/// The helper socket of the host configuration's prefix.
pub fn host_helper_socket() -> PathBuf {
    host_prefix().helper_socket()
}

/// The control-group controllers limits need and this host lacks.
/// Read at the top of systemd's tree, which says what a unit can be given:
/// systemd turns `cpu` on in a slice only while a unit there has a limit for
/// it, so the slice's own list lacks it before the first such unit.
pub fn missing_controllers() -> Vec<&'static str> {
    let enabled = std::fs::read_to_string("/sys/fs/cgroup/cgroup.controllers").unwrap_or_default();
    ["memory", "pids", "cpu"]
        .into_iter()
        .filter(|needed| !enabled.split_whitespace().any(|have| have == *needed))
        .collect()
}

/// The directory that `scripts/host-tests.sh` makes for the member's lock
/// of the host tests, on the machine's `/run`, and removes when it ends.
pub const HOST_LOCK_DIR: &str = "/run/openseat-test-lock";

/// Whether the file system at `path` keeps its files in memory (`tmpfs`
/// or `ramfs`), as `openseat-hub check` asks of the runtime directory.
fn in_memory(path: &Path) -> bool {
    const TMPFS: i64 = 0x0102_1994;
    const RAMFS: i64 = 0x8584_58f6_u32 as i64;
    rustix::fs::statfs(path).is_ok_and(|found| {
        // The field's type differs between platforms.
        #[allow(clippy::useless_conversion)]
        let kind = i64::from(found.f_type);
        kind == TMPFS || kind == RAMFS
    })
}

/// The directory of the member's lock (C93) for a Hub on the machine of
/// the tests, named with `node.runtime_dir` (C116(3)). It is in memory,
/// as `openseat-hub check` requires of a runtime directory: a directory
/// on a disk is a PROBLEM there, and `check` then ends with 1. It is not
/// the machine's `/run/openseat`, the backend's runtime directory, where
/// no test makes or locks anything.
///
/// It is [`HOST_LOCK_DIR`] where `scripts/host-tests.sh` made that for
/// this user; else one of this user's own on `/dev/shm`, or on `/run`
/// for root. The Hubs of a test program follow each other there as they
/// did in `/run/openseat`: one at a time. Panics, saying what is
/// missing, where none of these is in memory.
pub fn test_lock_dir() -> PathBuf {
    let uid = rustix::process::geteuid().as_raw();
    let made = Path::new(HOST_LOCK_DIR);
    if std::fs::metadata(made).is_ok_and(|meta| meta.is_dir() && meta.uid() == uid)
        && in_memory(made)
    {
        return made.to_owned();
    }
    let bases: &[&str] = if uid == 0 {
        &["/run", "/dev/shm"]
    } else {
        &["/dev/shm"]
    };
    for base in bases {
        let dir = Path::new(base).join(format!("openseat-test-lock-{uid}"));
        if in_memory(Path::new(base)) && std::fs::create_dir_all(&dir).is_ok() {
            return dir;
        }
    }
    panic!(
        "the host tests need a directory in memory (tmpfs) for the member's lock, and found \
         none: {HOST_LOCK_DIR} is not a directory of user id {uid} on a tmpfs \
         (`scripts/host-tests.sh` makes it), and no directory can be made on a tmpfs at {}",
        bases.join(" or ")
    );
}

/// The configuration of a Hub on the systemd backend: the helper's
/// directories, the protections `require` names, and the member's lock
/// in [`test_lock_dir`].
pub fn hub_config(host: &HubConfig, port: u16, require: Option<&[&str]>) -> String {
    hub_config_with(
        host,
        port,
        &format!("mode = \"subdomain\"\ndomain = \"{CONTENT_DOMAIN}\"\n"),
        require,
    )
}

/// As [`hub_config`], with another `[content]` table.
pub fn hub_config_with(
    host: &HubConfig,
    port: u16,
    content: &str,
    require: Option<&[&str]>,
) -> String {
    let python = &host.interpreters.python[0];
    let require = match require {
        // The default: all six.
        None => String::new(),
        Some(names) => format!(
            "require = [{}]\n",
            names
                .iter()
                .map(|n| format!("\"{n}\""))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    };
    let mut r = String::new();
    for interpreter in &host.interpreters.r {
        r.push_str(&format!(
            "\n[[interpreters.r]]\nversion = \"{}\"\npath = \"{}\"\n",
            interpreter.version,
            interpreter.path.display()
        ));
    }
    // The tools the helper lets a run see are the ones the Hub names.
    for tool in &host.tools.installed {
        r.push_str(&format!(
            "\n[[tools.installed]]\nname = \"{}\"\nversion = \"{}\"\npath = \"{}\"\n",
            tool.name,
            tool.version,
            tool.path.display()
        ));
    }
    let repositories = &host.repositories;
    let repository = match &repositories.r {
        Some(url) => format!("r = \"{url}\"\n"),
        None => String::new(),
    };
    format!(
        "[server]\nhub_host = \"{}\"\nlisten = \"127.0.0.1:{port}\"\n\
         data_dir = \"{}\"\nkeys_dir = \"{}\"\nallow_insecure_cookies = true\n\n\
         [content]\n{content}\n\
         [isolation]\nuid_range = [{}, {}]\nnamespace = \"{}\"\n{require}\n\
         [node]\nruntime_dir = \"{}\"\n\n\
         [tools]\nuv = \"{}\"\nrenv_version = \"{}\"\n\n\
         [repositories]\n{repository}r_platform = \"{}\"\nallowed_hosts = [{}]\n\n\
         [[interpreters.python]]\nversion = \"{}\"\npath = \"{}\"\n{r}\n\
         [[backends]]\nname = \"systemd\"\nkind = \"systemd\"\ndefault = true\n",
        HUB_HOST,
        host.server.data_dir.display(),
        host.server.keys_dir.display(),
        host.isolation.uid_range[0],
        host.isolation.uid_range[1],
        host_prefix().namespace().expect("a namespace"),
        test_lock_dir().display(),
        host.tools.uv.display(),
        host.tools.renv_version,
        repositories.r_platform,
        repositories
            .allowed_hosts
            .iter()
            .map(|h| format!("\"{h}\""))
            .collect::<Vec<_>>()
            .join(", "),
        python.version,
        python.path.display(),
    )
}

/// The directories of the helper's data directory that
/// `scripts/host-tests.sh` makes. A fresh start empties them and keeps
/// them.
const HOST_DATA_DIRS: [&str; 10] = [
    "bundles",
    "envs",
    "builds",
    "spaces",
    "runs",
    "logs",
    "logs/instances",
    "logs/builds",
    "logs/deployments",
    "logs/runs",
];

/// Empties the helper's data directory as far as the Hub's user may, so
/// that a neutral test starts as on a new installation: no database, no
/// environment, bundle, output or log. The tests of a run share the
/// directory, and each makes its first administrator. What belongs to a
/// space's user, which an earlier test that failed may have left, stays.
pub fn empty_host_data(data: &Path) {
    fn clear(dir: &Path, below: &str) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = format!("{below}{}", entry.file_name().to_string_lossy());
            let is_dir = entry.file_type().is_ok_and(|t| t.is_dir());
            if is_dir && HOST_DATA_DIRS.contains(&name.as_str()) {
                clear(&path, &format!("{name}/"));
            } else if is_dir && name == "probes" {
                // The probe runs' own, owned by their users: the Hub's user
                // can neither open nor remove it.
                continue;
            } else if is_dir && name == "volumes" {
                // Root's, on this kind. The volumes of an earlier test are
                // in no database, and stand for what others left.
                continue;
            } else if is_dir {
                // Environments and bundles are read-only.
                let _ = Command::new("chmod")
                    .arg("-R")
                    .arg("u+w")
                    .arg(&path)
                    .status();
                let _ = std::fs::remove_dir_all(&path);
            } else {
                let _ = std::fs::remove_file(&path);
            }
        }
    }
    clear(data, "");
}

/// The helper's configuration for a neutral test on the systemd backend,
/// after checking that this test runs as the Hub's user.
fn neutral_host() -> HubConfig {
    let host = host_config();
    let owner = std::fs::metadata(&host.server.data_dir)
        .unwrap_or_else(|e| {
            panic!(
                "the helper's data directory {}: {e}",
                host.server.data_dir.display()
            )
        })
        .uid();
    let me = rustix::process::geteuid().as_raw();
    assert_eq!(
        me, owner,
        "on {BACKEND_VARIABLE}=systemd a test runs as the Hub's user, the owner of the helper's \
         data directory (user id {owner}); use `scripts/host-tests.sh neutral`"
    );
    host
}

/// The file that marks a data directory as one the tests on `podman` may
/// empty: `tests/research/podman-43f.sh` writes it, as root, into each data
/// directory it makes. A data directory without it is never emptied,
/// whoever owns it: an installation's is not the tests' to wipe.
pub const TEST_DATA_MARKER: &str = ".openseat-test-data";

/// The configuration `OPENSEAT_HOST_CONFIG` names, for a neutral test on
/// the `podman` backend, after checking that this test runs as the Hub's
/// user, the owner of the data directory it names, and that the directory
/// holds the marker [`TEST_DATA_MARKER`], a regular file of root's.
fn neutral_podman_host() -> (HubConfig, toml::Table) {
    let path = std::env::var_os("OPENSEAT_HOST_CONFIG")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            panic!("on {BACKEND_VARIABLE}=podman, OPENSEAT_HOST_CONFIG names the configuration")
        });
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()));
    let table: toml::Table = text
        .parse()
        .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let host = host_config();
    if !host
        .backends
        .iter()
        .any(|b| b.kind == openseat_types::config::BackendKind::Podman)
    {
        panic!(
            "{} has no backend of the kind `podman`; on {BACKEND_VARIABLE}=podman use \
             `tests/research/podman-43f.sh NEUTRAL`",
            path.display()
        );
    }
    let owner = std::fs::metadata(&host.server.data_dir)
        .unwrap_or_else(|e| panic!("the data directory {}: {e}", host.server.data_dir.display()))
        .uid();
    let me = rustix::process::geteuid().as_raw();
    assert_eq!(
        me, owner,
        "on {BACKEND_VARIABLE}=podman a test runs as the Hub's user, the owner of the data \
         directory (user id {owner}); use `tests/research/podman-43f.sh NEUTRAL`"
    );
    let marker = host.server.data_dir.join(TEST_DATA_MARKER);
    let marked = std::fs::symlink_metadata(&marker)
        .is_ok_and(|meta| meta.file_type().is_file() && meta.uid() == 0);
    assert!(
        marked,
        "on {BACKEND_VARIABLE}=podman the tests empty the data directory {}, and do so only when \
         it holds {TEST_DATA_MARKER}, a regular file of root's that \
         `tests/research/podman-43f.sh` writes into the data directories it makes; this one \
         has none, so it may be an installation's and is left as it is",
        host.server.data_dir.display()
    );
    (host, table)
}

/// Empties the data directory of the neutral tests on `podman` as on a new
/// installation (no database, no bundle, output or log), but for what the
/// kind keeps of the host there, whose names begin with `podman-`: the
/// installation's id, the records of images and environments, and the
/// notes of runs, builds and moves. The environments' trees and the
/// containers belong to the host's runtime and outlive a test, as they
/// outlive a reinstalled Hub; the records that name them go with them, so
/// that a later test finds them again instead of building over them.
/// The marker [`TEST_DATA_MARKER`] stays.
fn empty_podman_data(data: &Path) {
    let Ok(entries) = std::fs::read_dir(data) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with("podman-") || name == TEST_DATA_MARKER {
            continue;
        }
        let path = entry.path();
        if entry.file_type().is_ok_and(|t| t.is_dir()) {
            let _ = Command::new("chmod")
                .arg("-R")
                .arg("u+w")
                .arg(&path)
                .status();
            let _ = std::fs::remove_dir_all(&path);
        } else {
            let _ = std::fs::remove_file(&path);
        }
    }
}

/// Empties the data directory and returns the configuration of a Hub on
/// the `podman` backend with this `[content]` table: the configuration
/// `OPENSEAT_HOST_CONFIG` names, listening on `port`. It requires what that
/// configuration requires (by default every protection).
pub fn fresh_podman_config(port: u16, content: &str) -> String {
    let (host, mut table) = neutral_podman_host();
    empty_podman_data(&host.server.data_dir);
    if let Some(server) = table.get_mut("server").and_then(toml::Value::as_table_mut) {
        server.insert(
            "listen".into(),
            toml::Value::String(format!("127.0.0.1:{port}")),
        );
    }
    let content: toml::Table = content
        .parse()
        .unwrap_or_else(|e| panic!("the [content] table of the test: {e}\n{content}"));
    table.insert("content".into(), toml::Value::Table(content));
    accept_podman_version(&mut table);
    toml::to_string(&table).unwrap()
}

/// Empties the helper's data directory and returns the configuration of
/// a Hub on the systemd backend with this `[content]` table. It requires
/// every protection, or all but resource limits where this host's control
/// groups cannot enforce those, as `e2e_systemd.rs` does.
pub fn fresh_systemd_config(port: u16, content: &str) -> String {
    let host = neutral_host();
    empty_host_data(&host.server.data_dir);
    let controllers = missing_controllers();
    let five = [
        "fs_isolation",
        "distinct_identity",
        "survives_hub_restart",
        "network_policy",
        "peer_isolation",
    ];
    let require = if controllers.is_empty() {
        None
    } else {
        eprintln!(
            "NOT VERIFIED HERE: resource limits of the units: this host's control groups have \
             no {} controller. The Hub requires the other five protections.",
            controllers.join(", ")
        );
        Some(&five[..])
    };
    hub_config_with(&host, port, content, require)
}

/// One request that never fails the test: for the clean-up of a Hub that
/// is being dropped, perhaps while a test fails. The status and the body,
/// or `None`.
fn try_request(
    port: u16,
    method: &str,
    host: &str,
    path: &str,
    bearer: Option<&str>,
) -> Option<(u16, Vec<u8>)> {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).ok()?;
    stream
        .set_read_timeout(Some(Duration::from_secs(120)))
        .ok()?;
    let authorization = bearer.map_or(String::new(), |b| format!("Authorization: {b}\r\n"));
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: {host}\r\n{authorization}\
         Content-Length: 0\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(request.as_bytes()).ok()?;
    let mut raw = Vec::new();
    let _ = stream.read_to_end(&mut raw);
    let mut parsed_headers = [httparse::EMPTY_HEADER; 64];
    let mut response = httparse::Response::new(&mut parsed_headers);
    let httparse::Status::Complete(head) = response.parse(&raw).ok()? else {
        return None;
    };
    let chunked = response.headers.iter().any(|h| {
        h.name.eq_ignore_ascii_case("transfer-encoding")
            && String::from_utf8_lossy(h.value).contains("chunked")
    });
    let body = if chunked {
        unchunk(&raw[head..]).0
    } else {
        raw[head..].to_vec()
    };
    Some((response.code?, body))
}

/// Deletes every space of the Hub on `port`, as the administrator whose
/// token is given, and waits a while for the units of their instances and
/// runs to stop. Never fails the test: what it could not do it says.
pub fn delete_spaces_at(port: u16, host: &str, token: &str) {
    let bearer = format!("Bearer {token}");
    let names: Vec<String> =
        match try_request(port, "GET", host, "/api/v1/spaces?limit=200", Some(&bearer)) {
            Some((200, body)) => serde_json::from_slice::<serde_json::Value>(&body)
                .ok()
                .and_then(|list| {
                    list["items"].as_array().map(|items| {
                        items
                            .iter()
                            .filter_map(|space| space["name"].as_str().map(str::to_owned))
                            .collect()
                    })
                })
                .unwrap_or_default(),
            other => {
                eprintln!(
                    "NOTE: the spaces of this test could not be listed for deletion: {:?}",
                    other.map(|(status, body)| (
                        status,
                        String::from_utf8_lossy(&body).into_owned()
                    ))
                );
                return;
            }
        };
    if names.is_empty() {
        return;
    }
    for name in &names {
        match try_request(
            port,
            "DELETE",
            host,
            &format!("/api/v1/spaces/{name}"),
            Some(&bearer),
        ) {
            Some((204, _)) => {}
            other => eprintln!(
                "NOTE: the space {name} was not deleted: {:?}",
                other.map(|(status, body)| (status, String::from_utf8_lossy(&body).into_owned()))
            ),
        }
    }
    wait_for_units();
}

/// Waits a while, after spaces were deleted, for the units of instances and
/// runs to end, so that the next test starts without them.
pub fn wait_for_units() {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let listed = Command::new("systemctl")
            .args([
                "list-units",
                "--plain",
                "--no-legend",
                "--state=active,activating,deactivating",
                &host_pattern('i'),
                &host_pattern('r'),
            ])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
            .unwrap_or_default();
        if listed.is_empty() {
            return;
        }
        if Instant::now() > deadline {
            eprintln!("NOTE: units still run after the spaces were deleted:\n{listed}");
            return;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// The clean-up at the end of a neutral test on the systemd backend: the
/// helper's data directory is shared by the tests of a run, so the spaces
/// of this one are deleted, and with them their units and their users.
/// The Hub is started again for it if the test had stopped it. Never
/// fails the test. On `process` all of a test is in its own directory, and
/// there is no host configuration that names units.
pub fn delete_spaces(hub: &mut Hub) {
    if test_backend() == TestBackend::Process {
        return;
    }
    let Some(token) = hub.stored_token("admin") else {
        eprintln!("NOTE: no administrator signed in on the profile `admin`; spaces are left");
        return;
    };
    if hub.child.is_none() && !hub.started_quietly() {
        eprintln!("NOTE: the Hub did not start again; the spaces of this test are left");
        return;
    }
    delete_spaces_at(hub.port, &hub.hub_host(), &token);
}

/// A port for a Hub that another process binds a moment later.
///
/// It is not taken from the range the system gives to a listener bound on
/// port 0 and to outgoing connections (32768 and above on Linux). A port
/// of that range can be given to a stand-in of another test between this
/// call and the Hub's start, and the test then talks to that stand-in.
/// The ports here are below that range. Each call of one test program
/// gets another one, and test programs that run at the same time start
/// at different places.
pub fn free_port() -> u16 {
    use std::sync::atomic::{AtomicU32, Ordering};
    const FIRST: u32 = 20_000;
    const COUNT: u32 = 7_000;
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let start = std::process::id().wrapping_mul(97);
    for _ in 0..COUNT {
        let step = NEXT.fetch_add(1, Ordering::Relaxed);
        let port = (FIRST + start.wrapping_add(step) % COUNT) as u16;
        if TcpListener::bind(("127.0.0.1", port)).is_ok() {
            return port;
        }
    }
    panic!("no port between {FIRST} and {} is free", FIRST + COUNT);
}

/// One answer of the server.
#[derive(Debug)]
pub struct Reply {
    /// 0 for an answer that was cut off: the connection closed before
    /// the body its head announced had arrived. That is how a server says
    /// that an answer failed after its head was sent, and a test must not
    /// take the head's status for the answer.
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Reply {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    pub fn json(&self) -> serde_json::Value {
        serde_json::from_slice(&self.body).unwrap_or_else(|e| {
            panic!(
                "not JSON ({e}): {} (headers: {:?})",
                self.text(),
                self.headers
            )
        })
    }

    /// The cookies this answer sets, as `name=value`.
    pub fn set_cookies(&self) -> Vec<String> {
        self.headers
            .iter()
            .filter(|(n, _)| n.eq_ignore_ascii_case("set-cookie"))
            .filter_map(|(_, v)| v.split(';').next())
            .map(str::to_owned)
            .collect()
    }
}

/// Cookies of one host, as a browser would keep them.
#[derive(Clone, Debug, Default)]
pub struct Jar(BTreeMap<String, String>);

impl Jar {
    pub fn take(&mut self, reply: &Reply) {
        for cookie in reply.set_cookies() {
            if let Some((name, value)) = cookie.split_once('=') {
                if value.is_empty() {
                    self.0.remove(name);
                } else {
                    self.0.insert(name.to_owned(), value.to_owned());
                }
            }
        }
    }

    pub fn header(&self) -> String {
        self.0
            .iter()
            .map(|(n, v)| format!("{n}={v}"))
            .collect::<Vec<_>>()
            .join("; ")
    }

    pub fn has(&self, name: &str) -> bool {
        self.0.contains_key(name)
    }
}

/// The body without its chunk framing, and whether it was whole: ended
/// by the chunk of size zero.
fn unchunk(mut body: &[u8]) -> (Vec<u8>, bool) {
    let mut out = Vec::new();
    loop {
        let Some(line_end) = body.windows(2).position(|w| w == b"\r\n") else {
            return (out, false);
        };
        let size_text = std::str::from_utf8(&body[..line_end]).unwrap_or("0");
        let size = usize::from_str_radix(size_text.split(';').next().unwrap_or("0").trim(), 16)
            .unwrap_or(0);
        body = &body[line_end + 2..];
        if size == 0 || body.len() < size {
            return (out, size == 0);
        }
        out.extend_from_slice(&body[..size]);
        body = &body[(size + 2).min(body.len())..];
    }
}

/// Sends one request to `127.0.0.1:port` with the given `Host` and reads
/// the whole answer.
pub fn http(
    port: u16,
    method: &str,
    host: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<&[u8]>,
) -> Reply {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("the Hub listens");
    stream
        .set_read_timeout(Some(Duration::from_secs(120)))
        .unwrap();
    exchange(&mut stream, method, host, path, headers, body)
}

/// Sends one request on a connection that is open already, such as a TLS
/// stream, and reads the whole answer. The connection is closed after it.
pub fn exchange(
    stream: &mut (impl Read + Write),
    method: &str,
    host: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<&[u8]>,
) -> Reply {
    let mut request = format!("{method} {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n");
    for (name, value) in headers {
        request.push_str(&format!("{name}: {value}\r\n"));
    }
    if let Some(body) = body {
        request.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    request.push_str("\r\n");
    stream.write_all(request.as_bytes()).unwrap();
    if let Some(body) = body {
        stream.write_all(body).unwrap();
    }
    let mut raw = Vec::new();
    let _ = stream.read_to_end(&mut raw);
    let mut parsed_headers = [httparse::EMPTY_HEADER; 64];
    let mut response = httparse::Response::new(&mut parsed_headers);
    let head = match response.parse(&raw) {
        Ok(httparse::Status::Complete(head)) => head,
        other => panic!(
            "no HTTP answer to {method} {host}{path} ({other:?}): {}",
            String::from_utf8_lossy(&raw)
        ),
    };
    let headers: Vec<(String, String)> = response
        .headers
        .iter()
        .map(|h| {
            (
                h.name.to_owned(),
                String::from_utf8_lossy(h.value).into_owned(),
            )
        })
        .collect();
    let chunked = headers
        .iter()
        .any(|(n, v)| n.eq_ignore_ascii_case("transfer-encoding") && v.contains("chunked"));
    let (body, whole) = if chunked {
        unchunk(&raw[head..])
    } else {
        let body = raw[head..].to_vec();
        let announced = headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case("content-length"))
            .and_then(|(_, v)| v.trim().parse::<usize>().ok());
        // The answer to HEAD, and one that says the body has not
        // changed, announce a body they do not carry.
        let bodiless = method == "HEAD" || matches!(response.code, Some(204 | 304));
        let whole = bodiless || announced.is_none_or(|length| body.len() >= length);
        (body, whole)
    };
    Reply {
        status: if whole { response.code.unwrap_or(0) } else { 0 },
        headers,
        body,
    }
}

/// Opens a response that does not end by itself, such as a followed
/// event stream, and returns what arrived until `needle` was seen or
/// `limit` passed.
pub fn http_until(
    port: u16,
    host: &str,
    path: &str,
    headers: &[(&str, &str)],
    needle: &str,
    limit: Duration,
) -> String {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("the Hub listens");
    stream
        .set_read_timeout(Some(Duration::from_millis(200)))
        .unwrap();
    let mut request = format!("GET {path} HTTP/1.1\r\nHost: {host}\r\n");
    for (name, value) in headers {
        request.push_str(&format!("{name}: {value}\r\n"));
    }
    request.push_str("\r\n");
    stream.write_all(request.as_bytes()).unwrap();
    let deadline = Instant::now() + limit;
    let mut received = Vec::new();
    let mut buffer = [0u8; 4096];
    while Instant::now() < deadline {
        match stream.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => {
                received.extend_from_slice(&buffer[..n]);
                if String::from_utf8_lossy(&received).contains(needle) {
                    break;
                }
            }
            // Nothing for a moment: the stream is open and idle.
            Err(_) => {}
        }
    }
    String::from_utf8_lossy(&received).into_owned()
}

/// What a CLI run printed and how it ended.
#[derive(Debug)]
pub struct Ran {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl Ran {
    pub fn ok(self) -> Self {
        assert_eq!(
            self.code, 0,
            "the command failed:\n{}\n{}",
            self.stdout, self.stderr
        );
        self
    }

    pub fn all(&self) -> String {
        format!("{}\n{}", self.stdout, self.stderr)
    }
}

fn ran(output: Output) -> Ran {
    Ran {
        code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

/// The longest a command of a test may take, the build of a program too.
/// Without a limit, one that waits for ever holds the whole job until the
/// job's own limit, and nothing says where it waited.
const COMMAND_LIMIT: Duration = Duration::from_secs(20 * 60);

fn run_with_stdin(command: Command, stdin: Option<&str>) -> Ran {
    run_within(command, stdin, COMMAND_LIMIT).unwrap_or_else(|waited| panic!("{waited}"))
}

/// Reads `pipe` to its end on a thread of its own. What has come so far
/// can be read at any time.
fn read_along(mut pipe: impl Read + Send + 'static) -> (Arc<Mutex<Vec<u8>>>, JoinHandle<()>) {
    let read = Arc::new(Mutex::new(Vec::new()));
    let kept = Arc::clone(&read);
    let thread = std::thread::spawn(move || {
        let mut part = [0; 8192];
        while let Ok(length @ 1..) = pipe.read(&mut part) {
            kept.lock().unwrap().extend_from_slice(&part[..length]);
        }
    });
    (read, thread)
}

/// Runs a command to its end, and to the end of its output. One that takes
/// longer than `limit` is killed, and the error says what it had printed
/// and which processes there were.
pub fn run_within(
    mut command: Command,
    stdin: Option<&str>,
    limit: Duration,
) -> Result<Ran, String> {
    command
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().expect("the command starts");
    if let Some(text) = stdin {
        child
            .stdin
            .take()
            .unwrap()
            .write_all(text.as_bytes())
            .unwrap();
    }
    let (stdout, stdout_read) = read_along(child.stdout.take().unwrap());
    let (stderr, stderr_read) = read_along(child.stderr.take().unwrap());
    let deadline = Instant::now() + limit;
    let status = loop {
        let status = child.try_wait().unwrap();
        let all_read = stdout_read.is_finished() && stderr_read.is_finished();
        if let (Some(status), true) = (status, all_read) {
            break status;
        }
        if Instant::now() >= deadline {
            let processes = Command::new("ps")
                .args(["xww", "-o", "pid,ppid,etimes,stat,wchan:24,args"])
                .output()
                .map(|ps| String::from_utf8_lossy(&ps.stdout).into_owned())
                .unwrap_or_else(|e| format!("ps: {e}"));
            let _ = child.kill();
            let _ = child.wait();
            let said =
                |read: &Mutex<Vec<u8>>| String::from_utf8_lossy(&read.lock().unwrap()).into_owned();
            return Err(format!(
                "{command:?} did not end within {} s ({})\n--- stdout ---\n{}\n--- stderr ---\n{}\n--- processes ---\n{processes}",
                limit.as_secs(),
                match status {
                    Some(status) => format!("it ended with {status}, its output is still open"),
                    None => "it still ran".to_owned(),
                },
                said(&stdout),
                said(&stderr),
            ));
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    let taken = |read: &Mutex<Vec<u8>>| std::mem::take(&mut *read.lock().unwrap());
    Ok(ran(Output {
        status,
        stdout: taken(&stdout),
        stderr: taken(&stderr),
    }))
}

/// The real CLI with its configuration in `config_dir`, ready to run.
pub fn cli_command(config_dir: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(cli_binary());
    command
        .args(args)
        .env("OPENSEAT_CONFIG_DIR", config_dir)
        .env_remove("OPENSEAT_SERVER")
        .env_remove("OPENSEAT_TOKEN")
        .env_remove("OPENSEAT_PROFILE");
    // The CLI talks to this machine only.
    for name in [
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "http_proxy",
        "https_proxy",
        "all_proxy",
    ] {
        command.env_remove(name);
    }
    command
}

/// `openseat login` running against a server with a sign-in provider,
/// and the user code it printed.
pub struct CliLogin {
    child: Child,
    pub user_code: String,
    pub printed: String,
    /// Reads what the CLI prints after the code.
    rest: std::thread::JoinHandle<String>,
}

impl CliLogin {
    /// Starts `openseat login --server <server>` with its configuration in
    /// `config_dir` and waits until it printed the code.
    pub fn start(config_dir: &Path, server: &str, extra: &[&str]) -> CliLogin {
        let mut args = vec!["login", "--server", server];
        args.extend_from_slice(extra);
        Self::start_command(cli_command(config_dir, &args))
    }

    /// As [`CliLogin::start`], with a command the test prepared, such as
    /// one that trusts a certificate of the test's.
    pub fn start_command(mut command: Command) -> CliLogin {
        let mut child = command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // The code is the line after the one that announces it.
        let mut lines = BufReader::new(child.stderr.take().unwrap()).lines();
        let mut printed = String::new();
        let mut user_code = None;
        let mut announced = false;
        for line in lines.by_ref() {
            let line = line.unwrap();
            printed.push_str(&line);
            printed.push('\n');
            let word = line.trim();
            if announced && !word.is_empty() {
                user_code = Some(word.to_owned());
            }
            announced = announced && word.is_empty() || line.contains("type this code");
            if line.contains("Waiting for the approval") {
                break;
            }
        }
        // Whatever is printed later must not block the CLI.
        let rest =
            std::thread::spawn(move || lines.map_while(Result::ok).collect::<Vec<_>>().join("\n"));
        CliLogin {
            child,
            user_code: user_code.unwrap_or_else(|| panic!("no code was printed:\n{printed}")),
            printed,
            rest,
        }
    }

    /// Waits for the CLI to end.
    pub fn finish(self) -> Ran {
        let output = self.child.wait_with_output().unwrap();
        Ran {
            code: output.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: format!("{}{}", self.printed, self.rest.join().unwrap()),
        }
    }
}

/// Runs a command to its end, with `stdin` as its standard input.
pub fn run(command: Command, stdin: Option<&str>) -> Ran {
    run_with_stdin(command, stdin)
}

/// What `common` writes into the configuration of a Hub on the `process`
/// backend (stage 4, C64): the safeguards of an unprotected backend lifted,
/// since the tests set secrets, use integrations and restart the Hub,
/// which a testing installation refuses otherwise (C50, C67). A test of
/// the safeguards themselves asks for a Hub without it
/// ([`Hub::with_safeguards`]). On `systemd` nothing is written.
pub const SAFEGUARDS_FOR_TESTS: &str = "[safeguards]\nallow_unprotected = true\n\n";

/// A Hub in a temporary directory.
pub struct Hub {
    pub dir: tempfile::TempDir,
    pub port: u16,
    child: Option<Child>,
    /// The helper's data directory, for a Hub of the neutral suite on the
    /// systemd backend; `None` for a Hub whose data is in `dir`.
    host_data: Option<PathBuf>,
}

impl Hub {
    /// Writes the configuration. Nothing runs yet.
    pub fn new() -> Hub {
        Self::with_content(&format!(
            "mode = \"subdomain\"\ndomain = \"{CONTENT_DOMAIN}\"\n"
        ))
    }

    /// The same Hub with another `[content]` table. Its backend is the
    /// one `OPENSEAT_TEST_BACKEND` names.
    pub fn with_content(content: &str) -> Hub {
        let backend = test_backend();
        // A short path: instance sockets live below it, and a socket's
        // path has little room.
        let dir = tempfile::Builder::new()
            .prefix("osh")
            .tempdir_in("/tmp")
            .unwrap();
        let port = free_port();
        let root = dir.path().display();
        let (config, host_data) = match backend {
            TestBackend::Process => (
                format!(
                    "[server]\nhub_host = \"{HUB_HOST}\"\nlisten = \"127.0.0.1:{port}\"\n\
                     data_dir = \"{root}/data\"\nkeys_dir = \"{root}/keys\"\n\
                     allow_insecure_cookies = true\n\n\
                     {SAFEGUARDS_FOR_TESTS}\
                     [content]\n{content}\n\
                     [tools]\nuv = \"{}\"\n\n\
                     [[interpreters.python]]\nversion = \"{}\"\npath = \"{PYTHON}\"\n\n\
                     [[backends]]\nname = \"testing\"\nkind = \"process\"\ndefault = true\n",
                    find_uv().display(),
                    python_version(),
                ),
                None,
            ),
            TestBackend::Systemd => (
                fresh_systemd_config(port, content),
                Some(host_config().server.data_dir),
            ),
            TestBackend::Podman => (
                fresh_podman_config(port, content),
                Some(host_config().server.data_dir),
            ),
        };
        let config = with_test_database(config, dir.path());
        std::fs::write(dir.path().join("hub.toml"), config).unwrap();
        Hub {
            dir,
            port,
            child: None,
            host_data,
        }
    }

    /// The same Hub with the safeguards of an unprotected backend in force:
    /// what `common` writes to lift them is taken out again. Nothing runs
    /// yet.
    pub fn with_safeguards(self) -> Hub {
        let path = self.config_path();
        let config = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, config.replace(SAFEGUARDS_FOR_TESTS, "")).unwrap();
        self
    }

    /// A Hub on the systemd backend of a host that `scripts/host-tests.sh`
    /// set up, whatever `OPENSEAT_TEST_BACKEND` says: the configuration of
    /// [`fresh_systemd_config`], with `more` added at its end. For a host
    /// test whose host has the helper, where a `process` Hub refuses to
    /// start. Nothing runs yet.
    pub fn on_systemd(more: &str) -> Hub {
        let dir = tempfile::Builder::new()
            .prefix("osh")
            .tempdir_in("/tmp")
            .unwrap();
        let port = free_port();
        let config = format!(
            "{}{more}",
            fresh_systemd_config(
                port,
                &format!("mode = \"subdomain\"\ndomain = \"{CONTENT_DOMAIN}\"\n")
            )
        );
        let config = with_test_database(config, dir.path());
        std::fs::write(dir.path().join("hub.toml"), config).unwrap();
        Hub {
            dir,
            port,
            child: None,
            host_data: Some(host_config().server.data_dir),
        }
    }

    /// A Hub whose whole configuration the test writes itself, from the
    /// Hub's directory and port. Nothing runs yet.
    pub fn with_config(config: impl FnOnce(&Path, u16) -> String) -> Hub {
        Self::with_config_at(free_port(), config)
    }

    /// As [`Hub::with_config`], on a port the test chooses: for a provider
    /// that knows the Hub's redirect address in advance.
    pub fn with_config_at(port: u16, config: impl FnOnce(&Path, u16) -> String) -> Hub {
        let dir = tempfile::Builder::new()
            .prefix("osh")
            .tempdir_in("/tmp")
            .unwrap();
        let config = with_test_database(config(dir.path(), port), dir.path());
        std::fs::write(dir.path().join("hub.toml"), config).unwrap();
        Hub {
            dir,
            port,
            child: None,
            host_data: None,
        }
    }

    /// Writes the operator's switch for uploaded programs, `[rust]
    /// allow_binary`, at the end of the configuration, in place of the one
    /// this wrote before. For the next start.
    pub fn allow_uploads(&self, on: bool) {
        const TABLE: &str = "\n[rust]\nallow_binary = ";
        let config = std::fs::read_to_string(self.config_path()).unwrap();
        let config = config.split(TABLE).next().unwrap();
        std::fs::write(self.config_path(), format!("{config}{TABLE}{on}\n")).unwrap();
    }

    /// Makes an account with a server role, as the holder of the token
    /// `admin`, and signs it in with the CLI as the profile of its name.
    pub fn add_account(&self, admin: &str, name: &str, role: &str) {
        let body = serde_json::json!({ "name": name, "role": role }).to_string();
        let made = self.api("POST", "/api/v1/users", Some(admin), Some(&body));
        assert_eq!(made.status, 201, "{}", made.text());
        let otp = made.json()["one_time_password"]
            .as_str()
            .unwrap()
            .to_owned();
        self.login(name, name, &otp, Some(ADMIN_PASSWORD), false)
            .ok();
    }

    /// Makes a token that holds these entries alone, with `token`.
    pub fn entry_token(&self, token: &str, entries: &[&str]) -> String {
        let body = serde_json::json!({ "label": "entries", "scopes": entries }).to_string();
        let made = self.api("POST", "/api/v1/tokens", Some(token), Some(&body));
        assert_eq!(made.status, 201, "{}", made.text());
        made.json()["value"].as_str().unwrap().to_owned()
    }

    pub fn config_path(&self) -> PathBuf {
        self.dir.path().join("hub.toml")
    }

    pub fn data_dir(&self) -> PathBuf {
        match &self.host_data {
            Some(data) => data.clone(),
            None => self.dir.path().join("data"),
        }
    }

    pub fn log_path(&self) -> PathBuf {
        self.dir.path().join("hub.log")
    }

    pub fn log(&self) -> String {
        std::fs::read_to_string(self.log_path()).unwrap_or_default()
    }

    pub fn hub_origin(&self) -> String {
        format!("http://{HUB_HOST}:{}", self.port)
    }

    pub fn hub_host(&self) -> String {
        format!("{HUB_HOST}:{}", self.port)
    }

    pub fn space_host(&self, space: &str) -> String {
        format!("{space}.{CONTENT_DOMAIN}:{}", self.port)
    }

    /// Runs an operator command of the Hub binary with this configuration.
    pub fn operator(&self, args: &[&str]) -> Ran {
        let mut command = Command::new(hub_binary());
        outside_a_cluster(&mut command);
        command.args(args).arg("--config").arg(self.config_path());
        run_with_stdin(command, None)
    }

    /// How long a start may take until the Hub answers: a minute, and on
    /// `podman` three. A Hub on `podman` establishes its protections
    /// before it listens, with a probe container for each attempt (about
    /// thirty seconds on the hosted runners), and examines an image it has
    /// not seen.
    fn start_limit() -> Duration {
        if test_backend() == TestBackend::Podman {
            Duration::from_secs(180)
        } else {
            Duration::from_secs(60)
        }
    }

    /// Starts `openseat-hub serve` and waits until it answers.
    pub fn start(&mut self) {
        self.start_until(|hub| hub.api("GET", "/api/v1/meta", None, None).status == 200);
    }

    /// Starts `openseat-hub serve` and waits until it takes connections
    /// and `ready` says it answers: for a Hub that the plain HTTP of
    /// [`Hub::api`] cannot reach, such as one that serves TLS.
    pub fn start_until(&mut self, ready: impl Fn(&Hub) -> bool) {
        assert!(self.child.is_none(), "the Hub runs already");
        self.child = Some(self.spawn().expect("the Hub starts"));
        let limit = Self::start_limit();
        let deadline = Instant::now() + limit;
        loop {
            if TcpStream::connect(("127.0.0.1", self.port)).is_ok() && ready(self) {
                return;
            }
            if let Some(status) = self.child.as_mut().unwrap().try_wait().unwrap() {
                panic!("the Hub ended at start ({status}):\n{}", self.log());
            }
            assert!(
                Instant::now() < deadline,
                "the Hub did not answer within {} s:\n{}",
                limit.as_secs(),
                self.log()
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// Starts `openseat-hub serve` and returns at once: for a start that
    /// waits, or is refused (5.1-C2).
    pub fn launch(&mut self) {
        assert!(self.child.is_none(), "the Hub runs already");
        self.child = Some(self.spawn().expect("the Hub starts"));
    }

    /// Waits up to `within` for the Hub to end, and gives how it ended;
    /// `None` while it runs.
    pub fn ended_within(&mut self, within: Duration) -> Option<std::process::ExitStatus> {
        let deadline = Instant::now() + within;
        loop {
            let child = self.child.as_mut()?;
            if let Some(status) = child.try_wait().unwrap() {
                self.child = None;
                return Some(status);
            }
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// `openseat-hub serve` with this configuration, its output in the log.
    fn spawn(&self) -> std::io::Result<Child> {
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.log_path())?;
        outside_a_cluster(&mut Command::new(hub_binary()))
            .arg("serve")
            .arg("--config")
            .arg(self.config_path())
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log)
            .spawn()
    }

    /// Starts the Hub for a clean-up: as [`Hub::start`], but whether it
    /// answers within a minute is returned, and nothing fails the test.
    fn started_quietly(&mut self) -> bool {
        let Ok(child) = self.spawn() else {
            return false;
        };
        self.child = Some(child);
        let deadline = Instant::now() + Self::start_limit();
        while Instant::now() < deadline {
            let meta = try_request(self.port, "GET", &self.hub_host(), "/api/v1/meta", None);
            if meta.is_some_and(|(status, _)| status == 200) {
                return true;
            }
            if self
                .child
                .as_mut()
                .is_some_and(|child| !matches!(child.try_wait(), Ok(None)))
            {
                return false;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        false
    }

    /// Ends the Hub with `SIGKILL`: nothing is flushed, nothing is told.
    pub fn kill(&mut self) {
        if let Some(mut child) = self.child.take() {
            child.kill().unwrap();
            child.wait().unwrap();
        }
    }

    /// Asks the Hub to stop with `SIGTERM` and waits for it.
    pub fn stop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = Command::new("kill")
                .args(["-TERM", &child.id().to_string()])
                .status();
            let deadline = Instant::now() + Duration::from_secs(30);
            while child.try_wait().unwrap().is_none() {
                assert!(Instant::now() < deadline, "the Hub did not stop on SIGTERM");
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }

    /// Runs the real CLI. `profile` is its configuration directory: one
    /// per user of the test.
    pub fn cli(
        &self,
        profile: &str,
        cwd: Option<&Path>,
        args: &[&str],
        stdin: Option<&str>,
    ) -> Ran {
        let mut command = cli_command(&self.dir.path().join("cli").join(profile), args);
        if let Some(cwd) = cwd {
            command.current_dir(cwd);
        }
        run_within(command, stdin, COMMAND_LIMIT)
            .unwrap_or_else(|waited| panic!("{waited}\n--- the Hub's log ---\n{}", self.log()))
    }

    /// Signs a user in with the CLI. With `new_password`, the account has
    /// a one-time password that is replaced on the way.
    pub fn login(
        &self,
        profile: &str,
        user: &str,
        password: &str,
        new_password: Option<&str>,
        admin: bool,
    ) -> Ran {
        let server = self.hub_origin();
        let mut args = vec![
            "login",
            "--server",
            &server,
            "--username",
            user,
            "--password-stdin",
        ];
        if admin {
            args.push("--admin");
        }
        let stdin = match new_password {
            Some(new) => format!("{password}\n{new}\n"),
            None => format!("{password}\n"),
        };
        self.cli(profile, None, &args, Some(&stdin))
    }

    /// The token the CLI stored for a profile.
    pub fn token(&self, profile: &str) -> String {
        let path = self
            .dir
            .path()
            .join("cli")
            .join(profile)
            .join("config.toml");
        assert!(path.is_file(), "the profile exists");
        self.stored_token(profile).expect("the profile has a token")
    }

    /// The token the CLI stored for a profile, if it did.
    fn stored_token(&self, profile: &str) -> Option<String> {
        let path = self
            .dir
            .path()
            .join("cli")
            .join(profile)
            .join("config.toml");
        let text = std::fs::read_to_string(&path).ok()?;
        text.lines()
            .find_map(|line| line.trim().strip_prefix("token = "))
            .map(|value| value.trim_matches('"').to_owned())
    }

    /// A request to the Hub host, with a bearer token if given.
    pub fn api(&self, method: &str, path: &str, token: Option<&str>, json: Option<&str>) -> Reply {
        let bearer = token.map(|t| format!("Bearer {t}"));
        let mut headers: Vec<(&str, &str)> = Vec::new();
        if let Some(bearer) = &bearer {
            headers.push(("Authorization", bearer));
        }
        if json.is_some() {
            headers.push(("Content-Type", "application/json"));
        }
        http(
            self.port,
            method,
            &self.hub_host(),
            path,
            &headers,
            json.map(str::as_bytes),
        )
    }

    /// A request to a space's host.
    pub fn space(&self, space: &str, method: &str, path: &str, headers: &[(&str, &str)]) -> Reply {
        http(
            self.port,
            method,
            &self.space_host(space),
            path,
            headers,
            None,
        )
    }

    /// Signs in on the Hub's sign-in page, as a browser does, and returns
    /// the Hub host's cookies.
    pub fn browser_sign_in(&self, user: &str, password: &str) -> Jar {
        let form = format!(
            "username={user}&password={}&return=%2F",
            password.replace(' ', "+")
        );
        let origin = self.hub_origin();
        let reply = http(
            self.port,
            "POST",
            &self.hub_host(),
            "/auth/signin",
            &[
                ("Content-Type", "application/x-www-form-urlencoded"),
                ("Origin", &origin),
            ],
            Some(form.as_bytes()),
        );
        assert_eq!(reply.status, 303, "sign-in failed: {}", reply.text());
        let mut jar = Jar::default();
        jar.take(&reply);
        assert!(jar.has("openseat_session"), "{:?}", reply.headers);
        jar
    }

    /// Walks the content-session flow for a space, as a browser with the
    /// Hub cookies `hub_jar` would, starting at `path`. Returns the last
    /// answer and the cookies of the space's host.
    pub fn open_space(&self, space: &str, path: &str, hub_jar: &Jar) -> (Reply, Jar) {
        let mut jar = Jar::default();
        let html = [("Accept", "text/html")];
        // 1. The space sends the browser to the Hub, with a state cookie.
        let first = self.space(space, "GET", path, &html);
        if first.status != 302 {
            return (first, jar);
        }
        jar.take(&first);
        let to_hub = first
            .header("location")
            .expect("a redirect names where")
            .to_owned();
        let hub_path = to_hub
            .strip_prefix(&self.hub_origin())
            .unwrap_or_else(|| panic!("the redirect leaves the Hub: {to_hub}"));
        // 2. The Hub checks the sign-in session and hands out a code.
        let hub_cookie = hub_jar.header();
        let second = http(
            self.port,
            "GET",
            &self.hub_host(),
            hub_path,
            &[("Accept", "text/html"), ("Cookie", &hub_cookie)],
            None,
        );
        if second.status != 302 {
            return (second, jar);
        }
        let back = second.header("location").unwrap().to_owned();
        let space_origin = format!("http://{}", self.space_host(space));
        let Some(callback) = back.strip_prefix(&space_origin) else {
            // Not signed in: the Hub sends the browser to its own page.
            return (second, jar);
        };
        assert!(callback.starts_with("/.openseat/callback?"), "{back}");
        // 3. The space exchanges the code for a content session.
        let cookie = jar.header();
        let third = self.space(
            space,
            "GET",
            callback,
            &[("Accept", "text/html"), ("Cookie", &cookie)],
        );
        if third.status != 302 {
            return (third, jar);
        }
        jar.take(&third);
        let landing = third.header("location").unwrap().to_owned();
        // 4. Back where the browser wanted to go.
        let cookie = jar.header();
        let last = self.space(
            space,
            "GET",
            &landing,
            &[("Accept", "text/html"), ("Cookie", &cookie)],
        );
        jar.take(&last);
        (last, jar)
    }

    /// Walks the content-session flow as a browser with the Hub cookies
    /// `hub_jar` would, for any address: `host` is the host the address
    /// is served on (with the port) and `path` the page asked for. `jar`
    /// holds the cookies the browser has for that host and takes the new
    /// ones. Returns the last answer.
    pub fn open_at(&self, host: &str, path: &str, hub_jar: &Jar, jar: &mut Jar) -> Reply {
        let get = |path: &str, jar: &Jar| {
            let cookie = jar.header();
            let mut headers = vec![("Accept", "text/html")];
            if !cookie.is_empty() {
                headers.push(("Cookie", &cookie));
            }
            http(self.port, "GET", host, path, &headers, None)
        };
        let first = get(path, jar);
        if first.status != 302 {
            return first;
        }
        jar.take(&first);
        let to_hub = first.header("location").unwrap().to_owned();
        let hub_path = to_hub
            .strip_prefix(&self.hub_origin())
            .unwrap_or_else(|| panic!("the redirect leaves the Hub: {to_hub}"));
        let hub_cookie = hub_jar.header();
        let second = http(
            self.port,
            "GET",
            &self.hub_host(),
            hub_path,
            &[("Accept", "text/html"), ("Cookie", &hub_cookie)],
            None,
        );
        // `host` mode: the Hub's page holds a form, which the viewer
        // sends to the root of the content host.
        if second.status == 200
            && let Some(form) = posted_form(&second.text())
        {
            assert_eq!(form.action, format!("http://{host}/.openseat/callback"));
            let origin = self.hub_origin();
            let body = format!("code={}&state={}", form.code, form.state);
            // A browser sends no `SameSite=Lax` cookie with a form posted
            // from another site.
            let third = http(
                self.port,
                "POST",
                host,
                "/.openseat/callback",
                &[
                    ("Accept", "text/html"),
                    ("Origin", &origin),
                    ("Content-Type", "application/x-www-form-urlencoded"),
                ],
                Some(body.as_bytes()),
            );
            if third.status != 303 {
                return third;
            }
            jar.take(&third);
            let landing = third.header("location").unwrap().to_owned();
            let last = get(&landing, jar);
            jar.take(&last);
            return last;
        }
        if second.status != 302 {
            return second;
        }
        let back = second.header("location").unwrap().to_owned();
        let Some(callback) = back.strip_prefix(&format!("http://{host}")) else {
            return second;
        };
        assert!(callback.contains("/.openseat/callback?"), "{back}");
        let third = get(callback, jar);
        if third.status != 302 {
            return third;
        }
        jar.take(&third);
        let landing = third.header("location").unwrap().to_owned();
        let last = get(&landing, jar);
        jar.take(&last);
        last
    }

    /// Polls until `check` returns a value or the time is up.
    pub fn wait_for<T>(
        &self,
        what: &str,
        limit: Duration,
        mut check: impl FnMut() -> Option<T>,
    ) -> T {
        let deadline = Instant::now() + limit;
        loop {
            if let Some(value) = check() {
                return value;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {what}\nHub log:\n{}",
                self.log()
            );
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}

impl Drop for Hub {
    fn drop(&mut self) {
        // On the systemd and podman backends the tests share one data
        // directory, and units and containers outlive the Hub: this test's
        // spaces go.
        // A failed test on `podman` shows the end of its Hub's log: the
        // hosted job's log is where a failure there is read, and the Hub's
        // directory goes with the test.
        if std::thread::panicking() && self.host_data.is_some() {
            let log = self.log();
            let lines: Vec<&str> = log.lines().collect();
            if test_backend() == TestBackend::Podman {
                eprintln!(
                    "--- the end of the Hub's log ---\n{}",
                    lines[lines.len().saturating_sub(80)..].join("\n")
                );
            }
        }
        if self.host_data.is_some() {
            delete_spaces(self);
        }
        self.kill();
        // Instances outlive the Hub by design. Theirs are the processes
        // whose command line names this directory.
        let pattern = format!("{}/", self.dir.path().display());
        let _ = Command::new("pkill").args(["-9", "-f", &pattern]).status();
        // Environments and bundles are read-only; open them so that the
        // directory can be removed.
        let _ = Command::new("chmod")
            .args(["-R", "u+w"])
            .arg(self.dir.path())
            .status();
    }
}

/// The form of the Hub's page that ends the content-session flow in
/// `host` mode.
pub struct PostedForm {
    pub action: String,
    pub code: String,
    pub state: String,
}

/// Reads that form from the Hub's page. `None` when the page has none.
pub fn posted_form(html: &str) -> Option<PostedForm> {
    let attribute = |after: &str, name: &str| {
        let rest = &html[html.find(after)? + after.len()..];
        let rest = &rest[rest.find(&format!("{name}=\""))? + name.len() + 2..];
        Some(rest[..rest.find('"')?].to_owned())
    };
    Some(PostedForm {
        action: attribute("<form method=\"post\"", "action")?,
        code: attribute("name=\"code\"", "value")?,
        state: attribute("name=\"state\"", "value")?,
    })
    .filter(|form| form.action.ends_with("/.openseat/callback"))
}

/// Copies a fixture's files into a new project directory named `name`.
pub fn project(hub: &Hub, fixture_name: &str, name: &str) -> PathBuf {
    let dir = hub.dir.path().join("projects").join(name);
    std::fs::create_dir_all(&dir).unwrap();
    for entry in std::fs::read_dir(fixture(fixture_name)).unwrap() {
        let entry = entry.unwrap();
        if entry.file_type().unwrap().is_file() {
            std::fs::copy(entry.path(), dir.join(entry.file_name())).unwrap();
        }
    }
    dir
}

/// Copies a tree, directories and all.
pub fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

/// A copy of a fixture of the repository's `tests/fixtures` in a project
/// directory named after the space, with its project file: the schema
/// line, the space's name and type, and `more` (further tables).
pub fn typed_project(
    hub: &Hub,
    fixture_name: &str,
    space: &str,
    content_type: &str,
    more: &str,
) -> PathBuf {
    let dir = hub.dir.path().join("projects").join(space);
    copy_tree(
        &Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/fixtures")
            .join(fixture_name),
        &dir,
    );
    std::fs::write(
        dir.join("openseat.toml"),
        format!(
            "schema_version = 1\n\n[space]\nname = \"{space}\"\ntype = \"{content_type}\"\n{more}"
        ),
    )
    .unwrap();
    dir
}

// ---------------------------------------------------- finished programs

/// The path of a finished program in the bundles of the tests.
pub const FINISHED: &str = "dist/hello";

/// A finished program for a test that needs no answer of it: `true` of the
/// machine, an ELF file that ends at once. `tail` comes after what the
/// loader reads, so that two of them are two files.
pub fn finished_program(tail: &str) -> Vec<u8> {
    let mut program = std::fs::read("/usr/bin/true").expect("the machine has /usr/bin/true");
    assert!(program.starts_with(b"\x7fELF"), "`true` is no ELF program");
    program.extend_from_slice(tail.as_bytes());
    program
}

/// Builds the fixture `rust-std` in `into` as its publisher would, on a
/// machine of their own: with the toolchain of the tests and no part of
/// the Hub. `hello` is what the program answers at `/`.
pub fn built_by_its_publisher(
    toolchain: &toolchain::TestToolchain,
    into: &Path,
    hello: &str,
    is_static: bool,
) -> Vec<u8> {
    copy_tree(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/rust-std"),
        into,
    );
    let main = into.join("src/main.rs");
    let text = std::fs::read_to_string(&main).unwrap();
    std::fs::write(&main, text.replace("\"hello\"", &format!("{hello:?}"))).unwrap();
    let bin = toolchain.cargo.parent().unwrap().display();
    let mut build = Command::new(&toolchain.cargo);
    build
        .args(["build", "--frozen", "--offline", "--release"])
        .current_dir(into)
        .env_clear()
        .env("PATH", format!("{bin}:/usr/bin:/bin"))
        .env("HOME", into)
        .env("CARGO_HOME", into.join("cargo-home"))
        .env("RUSTC", &toolchain.rustc);
    if is_static {
        build.env("RUSTFLAGS", "-C target-feature=+crt-static");
    }
    let output = build.output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    std::fs::read(into.join("target/release/rust-std")).unwrap()
}

/// The project `space` with the finished program at [`FINISHED`] and no
/// source, in a directory of its own.
pub fn finished_project(hub: &Hub, space: &str, content_type: &str, program: &[u8]) -> PathBuf {
    let dir = hub.dir.path().join("projects").join(space);
    std::fs::create_dir_all(dir.join("dist")).unwrap();
    std::fs::write(dir.join(FINISHED), program).unwrap();
    std::fs::write(
        dir.join("openseat.toml"),
        finished_project_file(space, content_type),
    )
    .unwrap();
    dir
}

/// The project file of a space that brings the program [`FINISHED`].
pub fn finished_project_file(space: &str, content_type: &str) -> String {
    format!(
        "schema_version = 1\n\n[space]\nname = \"{space}\"\ntype = \"{content_type}\"\n\n\
         [runtime]\nbinary = \"{FINISHED}\"\n"
    )
}

/// The SHA-256 of `bytes`, as the Hub writes it.
pub fn sha256(bytes: &[u8]) -> String {
    use sha2::Digest;
    let digest = sha2::Sha256::digest(bytes);
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Opens the Shiny application's WebSocket as a browser with these
/// cookies would, starts a session and returns the text the application
/// computed for the input `n`. The fixtures for Python and for R speak the
/// same protocol.
pub fn computed_by_shiny(hub: &Hub, space: &str, jar: &Jar, n: u32) -> String {
    computed_by_shiny_at(hub, &hub.space_host(space), "", jar, n)
}

/// As [`computed_by_shiny`], for an application served on `host` under
/// the path prefix `base` (empty at the root of a host).
pub fn computed_by_shiny_at(hub: &Hub, host: &str, base: &str, jar: &Jar, n: u32) -> String {
    let host = host.to_owned();
    let base = base.to_owned();
    let port = hub.port;
    let cookie = jar.header();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async move {
        let stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        let mut request = format!("ws://{host}{base}/websocket/")
            .into_client_request()
            .unwrap();
        request
            .headers_mut()
            .insert("Cookie", cookie.parse().unwrap());
        // A browser names the page's origin, and the proxy checks it.
        request
            .headers_mut()
            .insert("Origin", format!("http://{host}").parse().unwrap());
        let (mut socket, response) = tokio_tungstenite::client_async(request, stream)
            .await
            .expect("the WebSocket opens through the proxy");
        assert_eq!(response.status(), 101);
        // What the browser's Shiny client sends first: the inputs, and
        // that the output is on the page.
        let init = serde_json::json!({
            "method": "init",
            "data": { "n": n, ".clientdata_output_answer_hidden": false }
        });
        socket
            .send(Message::Text(init.to_string().into()))
            .await
            .unwrap();
        let mut seen = Vec::new();
        let reading = async {
            while let Some(message) = socket.next().await {
                let Ok(Message::Text(text)) = message else {
                    continue;
                };
                let text = text.to_string();
                if let Ok(value) = serde_json::from_str::<serde_json::Value>(&text)
                    && let Some(answer) = value["values"]["answer"].as_str()
                {
                    return Some(answer.to_owned());
                }
                seen.push(text);
            }
            None
        };
        let answer = tokio::time::timeout(Duration::from_secs(30), reading)
            .await
            .unwrap_or(None);
        answer.unwrap_or_else(|| panic!("the application sent no computed value; it sent {seen:?}"))
    })
}

/// The program a variable names, for a test of a real client. Without the
/// variable the test skips and says so, except where
/// `OPENSEAT_REQUIRE_CLIENTS=1` says the clients are installed (CI's test
/// step): there it fails, so that a client lost from CI is never a silent
/// skip.
pub fn client_program(variable: &str, what: &str) -> Option<std::ffi::OsString> {
    if let Some(program) = std::env::var_os(variable) {
        return Some(program);
    }
    assert!(
        std::env::var("OPENSEAT_REQUIRE_CLIENTS").as_deref() != Ok("1"),
        "{variable} does not name {what}, and OPENSEAT_REQUIRE_CLIENTS=1 requires it"
    );
    eprintln!("SKIPPED: {variable} does not name {what}");
    None
}
