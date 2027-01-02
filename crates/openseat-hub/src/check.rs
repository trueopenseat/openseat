//! `openseat-hub check`: validates the configuration and tests the host
//! without starting the server.

use crate::api::admin::tool_version;
use crate::eval_child::Checker;
use crate::state::{established_text, has_protection, warnings};
use crate::{config, listener, startup};
use openseat_exec::Capabilities;
use openseat_exec::backend::{Established, REUSED_FOR_RUNS};
use openseat_exec::env::{elf, elixir_toolchain, toolchain};
use openseat_types::config::{
    BackendConfig, CacheStrategy, ElixirInterpreter, ElixirTool, HubConfig, Interpreter, Protection,
};
use openseat_types::error::ErrorCode;
use openseat_types::helper_protocol::{
    BuildPhase, ELIXIR_FETCH_PATH, ElixirStart, ProbeCheck, ProbeOutcome, check_elixir_start,
};
use openseat_types::paths::Layout;
use openseat_types::plan::{EnvironmentPlan, MIX_LOCKFILE};
use std::fmt::Write;
use std::path::Path;

/// Where `check` reads what the database holds: the SQLite file, read
/// only, also while a Hub runs on it; or PostgreSQL through a store that
/// neither migrates nor takes the `hub` lease, so that a running Hub is
/// not disturbed (C33).
enum DbRead {
    Sqlite(std::path::PathBuf),
    Postgres(Result<openseat_store::HubStore, String>),
}

impl DbRead {
    /// Opens the reader and writes the `database:` lines.
    async fn open(out: &mut String, config: &HubConfig, problems: &mut u32) -> DbRead {
        match config.database.kind {
            openseat_types::config::DatabaseKind::Sqlite => {
                let path = config::layout(config).database();
                let _ = writeln!(out, "database: sqlite, {}", path.display());
                // A Hub with this configuration refuses to start (C48).
                if let Err(why) = crate::database::refuse_moved(config::layout(config).data_dir()) {
                    let _ = writeln!(out, "  MOVED: {why}");
                    *problems += 1;
                }
                DbRead::Sqlite(path)
            }
            openseat_types::config::DatabaseKind::Postgres => {
                let store = postgres_lines(out, config, problems).await;
                DbRead::Postgres(store)
            }
        }
    }

    /// What the messages call it.
    fn name(&self) -> String {
        match self {
            DbRead::Sqlite(path) => format!("the database {}", path.display()),
            DbRead::Postgres(_) => "the PostgreSQL database".to_owned(),
        }
    }

    fn store(&self) -> Result<&openseat_store::HubStore, String> {
        match self {
            DbRead::Postgres(Ok(store)) => Ok(store),
            DbRead::Postgres(Err(why)) => Err(why.clone()),
            DbRead::Sqlite(_) => Err("not a PostgreSQL database".to_owned()),
        }
    }

    async fn provider_facts(
        &self,
    ) -> Result<
        (
            Vec<openseat_store::model::ProviderRecord>,
            Vec<openseat_store::model::Group>,
        ),
        String,
    > {
        use openseat_store::repo::{GroupRepo, ProviderRepo};
        if let DbRead::Sqlite(path) = self {
            return openseat_store::sqlite::SqliteStore::read_provider_facts(path)
                .await
                .map_err(|e| e.to_string());
        }
        let store = self.store()?;
        let records = store
            .list_provider_records()
            .await
            .map_err(|e| e.to_string())?;
        let groups = store.list_groups().await.map_err(|e| e.to_string())?;
        Ok((records, groups))
    }

    /// The names of the server roles, or `None` where the database has none
    /// yet.
    async fn server_role_names(&self) -> Result<Option<Vec<String>>, String> {
        use openseat_store::repo::RoleRepo;
        if let DbRead::Sqlite(path) = self {
            return openseat_store::sqlite::SqliteStore::read_server_role_names(path)
                .await
                .map_err(|e| e.to_string());
        }
        let roles = self
            .store()?
            .list_roles()
            .await
            .map_err(|e| e.to_string())?;
        Ok(Some(
            roles
                .into_iter()
                .filter(|r| r.kind == openseat_types::permissions::RoleKind::Server)
                .map(|r| r.name)
                .collect(),
        ))
    }

    /// The names of the groups that hold the server role `admin`.
    async fn groups_holding_admin(&self) -> Result<Vec<String>, String> {
        use openseat_store::repo::{GroupRepo, RoleRepo};
        if let DbRead::Sqlite(path) = self {
            return openseat_store::sqlite::SqliteStore::read_groups_holding_role(path, "admin")
                .await
                .map_err(|e| e.to_string());
        }
        let store = self.store()?;
        let held = store
            .group_server_roles()
            .await
            .map_err(|e| e.to_string())?;
        let groups = store.list_groups().await.map_err(|e| e.to_string())?;
        Ok(groups
            .into_iter()
            .filter(|g| held.iter().any(|(id, key)| *id == g.id && key == "admin"))
            .map(|g| g.name)
            .collect())
    }

    /// The names of the accounts that start with this text.
    async fn accounts_named(&self, prefix: &str) -> Result<Vec<String>, String> {
        use openseat_store::repo::UserRepo;
        if let DbRead::Sqlite(path) = self {
            return openseat_store::sqlite::SqliteStore::read_accounts_named(path, prefix)
                .await
                .map_err(|e| e.to_string());
        }
        let users = self.store()?.list_users().await;
        let mut names: Vec<String> = users
            .map_err(|e| e.to_string())?
            .into_iter()
            .map(|user| user.name)
            .filter(|name| name.starts_with(prefix))
            .collect();
        names.sort();
        Ok(names)
    }

    /// The names and aliases of spaces that begin with a galaxy's name and
    /// `--`.
    async fn names_with_a_galaxys_prefix(&self) -> Result<Vec<String>, String> {
        use openseat_store::repo::GalaxyRepo;
        if let DbRead::Sqlite(path) = self {
            return openseat_store::sqlite::SqliteStore::read_names_with_a_galaxys_prefix(path)
                .await
                .map_err(|e| e.to_string());
        }
        self.store()?
            .names_with_a_galaxys_prefix()
            .await
            .map_err(|e| e.to_string())
    }

    /// What keeps a Hub with galaxies turned off from starting.
    async fn galaxies_left(&self) -> Result<crate::galaxies_off::Left, String> {
        use crate::galaxies_off::{HELD, Left};
        #[cfg(feature = "postgres")]
        use openseat_store::releases::GALAXIES_MIGRATION;
        use openseat_store::sqlite::SqliteStore;
        if let DbRead::Sqlite(path) = self {
            let text = |e: openseat_store::repo::StoreError| e.to_string();
            return Ok(Left {
                galaxies: SqliteStore::read_galaxy_names(path).await.map_err(text)?,
                held: SqliteStore::read_volumes_in(path, &HELD)
                    .await
                    .map_err(text)?,
            });
        }
        let store = self.store()?;
        // Before the first start, and before the upgrade that brought them,
        // the database has no table of galaxies, and so none of them.
        #[cfg(feature = "postgres")]
        if let openseat_store::HubStore::Postgres(postgres) = store {
            let version = postgres.schema_version_in_database().await;
            if version.map_err(|e| e.to_string())? < Some(GALAXIES_MIGRATION) {
                return Ok(Left {
                    galaxies: Vec::new(),
                    held: Vec::new(),
                });
            }
        }
        Left::of(store).await
    }

    /// The volumes that are not being removed.
    async fn kept_volumes(&self) -> Result<Vec<openseat_store::model::Volume>, String> {
        use openseat_store::model::VolumeState;
        use openseat_store::repo::VolumeRepo;
        const KEPT: [VolumeState; 3] = [
            VolumeState::Ready,
            VolumeState::OverQuota,
            VolumeState::Deleting,
        ];
        if let DbRead::Sqlite(path) = self {
            return openseat_store::sqlite::SqliteStore::read_volumes_in(path, &KEPT)
                .await
                .map_err(|e| e.to_string());
        }
        self.store()?
            .volumes_in(&KEPT)
            .await
            .map_err(|e| e.to_string())
    }

    /// The kind of the address of a space with this value, if there is
    /// one.
    async fn address_kind(&self, value: &str) -> Result<Option<String>, String> {
        use openseat_store::repo::AddressRepo;
        if let DbRead::Sqlite(path) = self {
            return openseat_store::sqlite::SqliteStore::read_address_kind(path, value)
                .await
                .map(|kind| kind.map(|kind| kind.as_str().to_owned()))
                .map_err(|e| e.to_string());
        }
        self.store()?
            .address_by_value(value)
            .await
            .map(|found| found.map(|address| address.kind.as_str().to_owned()))
            .map_err(|e| e.to_string())
    }

    async fn unverified_addresses(&self) -> Result<u64, String> {
        use openseat_store::repo::UserRepo;
        if let DbRead::Sqlite(path) = self {
            return openseat_store::sqlite::SqliteStore::count_unverified_addresses(path)
                .await
                .map_err(|e| e.to_string());
        }
        let users = self
            .store()?
            .list_users()
            .await
            .map_err(|e| e.to_string())?;
        let count = users
            .iter()
            .filter(|user| user.email.is_some() && !user.email_verified && !user.disabled)
            .count();
        Ok(u64::try_from(count).unwrap_or(u64::MAX))
    }

    /// The names of the spaces that serve an uploaded program.
    async fn serve_uploaded(&self) -> Result<Vec<String>, String> {
        if let DbRead::Sqlite(path) = self {
            return openseat_store::sqlite::SqliteStore::read_spaces_with_uploaded_program(path)
                .await
                .map_err(|e| e.to_string());
        }
        use openseat_store::repo::DeploymentRepo;
        let found = self.store()?.list_serving_uploaded().await;
        Ok(found
            .map_err(|e| e.to_string())?
            .into_iter()
            .map(|serves| serves.space.to_string())
            .collect())
    }

    /// The environment each space runs from.
    async fn served_trees(&self) -> Result<Vec<openseat_store::model::ServedTree>, String> {
        if let DbRead::Sqlite(path) = self {
            return openseat_store::sqlite::SqliteStore::read_served_trees(path)
                .await
                .map_err(|e| e.to_string());
        }
        use openseat_store::repo::DeploymentRepo;
        self.store()?
            .list_served_trees()
            .await
            .map_err(|e| e.to_string())
    }

    async fn safeguard_facts(&self) -> Result<openseat_store::sqlite::SafeguardFacts, String> {
        if let DbRead::Sqlite(path) = self {
            return openseat_store::sqlite::SqliteStore::read_safeguard_facts(path)
                .await
                .map_err(|e| e.to_string());
        }
        self.store()?
            .safeguard_facts()
            .await
            .map_err(|e| e.to_string())
    }

    async fn close(self) {
        if let DbRead::Postgres(Ok(store)) = self {
            store.close().await;
        }
    }
}

/// The `database:` lines of a Hub on PostgreSQL (C33, P3): the server, TLS,
/// the role's rights, the schema, the timeouts, the `hub` lease and the
/// settings a failover depends on. Never the password, a file's content or
/// the connection's options.
#[cfg(feature = "postgres")]
async fn postgres_lines(
    out: &mut String,
    config: &HubConfig,
    problems: &mut u32,
) -> Result<openseat_store::HubStore, String> {
    use openseat_store::postgres::{Migrations, PgStore};
    let settings = match crate::environment::pg_settings(&config.database, hub_uid(config)) {
        Ok(settings) => settings,
        Err(why) => {
            *problems += 1;
            let _ = writeln!(
                out,
                "database: PROBLEM
  {why}"
            );
            return Err(why);
        }
    };
    let _ = writeln!(out, "database: {}", settings.describe());
    let store = match PgStore::open_with(&settings, crate::state::now_ms(), Migrations::None).await
    {
        Ok(store) => store,
        Err(e) => {
            *problems += 1;
            let why = crate::database::store_refusal(&e);
            let _ = writeln!(out, "  PROBLEM: {why}");
            return Err(why);
        }
    };
    // A Hub with this configuration refuses to start, or settles a
    // pending marker first, as the line says (C48, C51, C61(2), C61(4)).
    if let Err(why) = crate::database::refuse_postgres_database(
        &store,
        config::layout(config).data_dir(),
        &config::layout(config).database(),
        &config.database,
        false,
    )
    .await
    {
        let _ = writeln!(out, "  MOVED: {why}");
        *problems += 1;
    }
    let report = match store.server_report().await {
        Ok(report) => report,
        Err(e) => {
            *problems += 1;
            let why = crate::database::store_refusal(&e);
            let _ = writeln!(out, "  PROBLEM: the server cannot be read: {why}");
            return Ok(openseat_store::HubStore::from(store));
        }
    };
    let _ = writeln!(
        out,
        "  server: PostgreSQL {}; TLS: {}",
        report.version,
        report.tls.as_deref().unwrap_or("not used (a Unix socket)")
    );
    let _ = writeln!(
        out,
        "  role: {}; {} the schema; search path gives {:?}",
        if report.superuser {
            "a SUPERUSER"
        } else {
            "not a superuser"
        },
        if report.owns_schema {
            "owns"
        } else {
            "does NOT own"
        },
        report.schemas
    );
    match store.schema_version_in_database().await {
        Ok(Some(version)) => {
            let _ = writeln!(
                out,
                "  schema version: {version} (this release: {})",
                PgStore::SCHEMA_VERSION
            );
            if version < PgStore::SCHEMA_VERSION {
                let _ = writeln!(
                    out,
                    "  the checks of the names of the server roles and of the spaces kept on one \
                     node are not made until the upgrade: this release does not read them from \
                     an older schema"
                );
            }
        }
        Ok(None) => {
            let _ = writeln!(
                out,
                "  schema version: none yet; the first start makes the tables"
            );
        }
        Err(e) => {
            let _ = writeln!(out, "  schema version: cannot be read ({e})");
        }
    }
    let _ = writeln!(
        out,
        "  timeouts: statement {}, lock {}, idle in a transaction {}",
        report.statement_timeout, report.lock_timeout, report.idle_in_transaction_timeout
    );
    let _ = writeln!(
        out,
        "  hub lease: {}",
        match &report.lease {
            Some((holder, age, true)) => format!(
                "held by `{holder}`, renewed {} s ago",
                (age.max(&0) + 999) / 1000
            ),
            Some((holder, _, false)) => format!("free (last held by `{holder}`)"),
            None => "free".to_owned(),
        }
    );
    let _ = writeln!(
        out,
        "  synchronous_commit: {}; synchronous_standby_names: {}",
        report
            .synchronous_commit
            .as_deref()
            .unwrap_or("cannot be read"),
        match report.synchronous_standby_names.as_deref() {
            None => "cannot be read",
            Some("") => "none (a standby that is promoted may lack the last commits)",
            Some(names) => names,
        }
    );
    let set: Vec<&str> = crate::environment::PG_VARIABLES
        .iter()
        .copied()
        .filter(|name| std::env::var_os(name).is_some())
        .collect();
    if !set.is_empty() {
        *problems += 1;
        let _ = writeln!(
            out,
            "  PROBLEM: set in this environment, and refused by the Hub: {}",
            set.join(", ")
        );
    }
    if report.superuser {
        *problems += 1;
        let _ = writeln!(
            out,
            "  PROBLEM: the role is a superuser; the Hub refuses to start as one"
        );
    }
    for (holds, what) in [
        (report.create_db, "can create databases"),
        (report.create_role, "can create roles"),
        (report.owns_database, "owns the database"),
    ] {
        if holds {
            let _ = writeln!(
                out,
                "  warning: the role {what}; the Hub needs only to own its schema"
            );
        }
    }
    if !report.others_may_create.is_empty() {
        let _ = writeln!(
            out,
            "  warning: other roles may create objects in the schema ({}): a function or \
             operator they add could be used by the Hub's statements. REVOKE CREATE ON SCHEMA \
             from them",
            report.others_may_create.join(", ")
        );
    }
    if report.replication_role != "origin" {
        let _ = writeln!(
            out,
            "  warning: session_replication_role is `{}` for the role: foreign keys and the \
             trigger do not apply. Reset it: ALTER ROLE ... RESET session_replication_role",
            report.replication_role
        );
    }
    Ok(openseat_store::HubStore::from(store))
}

#[cfg(not(feature = "postgres"))]
async fn postgres_lines(
    out: &mut String,
    _config: &HubConfig,
    problems: &mut u32,
) -> Result<openseat_store::HubStore, String> {
    *problems += 1;
    let why = "database.kind is \"postgres\", and this build of the Hub was made without \
               PostgreSQL"
        .to_owned();
    let _ = writeln!(out, "database: PROBLEM\n  {why}");
    Err(why)
}

/// What provides a protection, for the operator who must add it.
fn provided_by(protection: Protection) -> &'static str {
    match protection {
        Protection::FsIsolation => {
            "the `systemd` backend: each instance's unit sees only its own files \
             (mount namespaces; needs the helper and systemd)"
        }
        Protection::DistinctIdentity => {
            "the `systemd` backend: the helper gives each space a user id from \
             `isolation.uid_range`"
        }
        Protection::ResourceLimits => {
            "cgroup v2, mounted and delegated to systemd: CPU, memory and process limits of \
             each unit"
        }
        Protection::PeerIsolation => {
            "the `systemd` backend: private network namespaces and per-instance socket \
             directories"
        }
        Protection::NetworkPolicy => {
            "the `systemd` backend: network namespaces and address filters per unit"
        }
        Protection::SurvivesHubRestart => {
            "systemd as the service manager: instances are units of their own, not children \
             of the Hub"
        }
    }
}

/// The same for a backend whose instances are pods of a cluster.
fn provided_on_a_cluster(protection: Protection) -> &'static str {
    match protection {
        Protection::FsIsolation => {
            "the chart's admission rules and the shared volume mounted by sub-directory: a pod \
             mounts only its own directories"
        }
        Protection::DistinctIdentity => {
            "the chart's admission rules and `space_uids`: the pods of each space run as a \
             user id of their own"
        }
        Protection::ResourceLimits => {
            "the limits of each pod, which the node enforces: memory and CPU (the number of \
             processes is the node's own setting)"
        }
        Protection::PeerIsolation => {
            "the agent in each pod, which answers only the Hub's certificate, and the chart's \
             network policies"
        }
        Protection::NetworkPolicy => {
            "the chart's network policies, on a network plug-in that enforces them"
        }
        Protection::SurvivesHubRestart => {
            "the cluster: pods are its own, and their rows are in the database"
        }
    }
}

/// The version an interpreter reports, if it runs.
async fn interpreter_version(kind: &str, path: &Path) -> Option<String> {
    let mut command = tokio::process::Command::new(path);
    if kind == "python" {
        command.args(["-c", "import platform; print(platform.python_version())"]);
    } else {
        command.arg("--version");
    }
    let output = command
        .stdin(std::process::Stdio::null())
        .output()
        .await
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout).into_owned()
        + &String::from_utf8_lossy(&output.stderr);
    text.split_whitespace()
        .find(|word| word.as_bytes().first().is_some_and(u8::is_ascii_digit) && word.contains('.'))
        .map(str::to_owned)
}

async fn check_interpreters(
    out: &mut String,
    kind: &str,
    list: &[Interpreter],
    problems: &mut u32,
) {
    for interpreter in list {
        let path = interpreter.path.display();
        match interpreter_version(kind, &interpreter.path).await {
            // `3.13` in the file fits an interpreter that reports `3.13.1`.
            Some(found)
                if found == interpreter.version
                    || found.starts_with(&format!("{}.", interpreter.version)) =>
            {
                let _ = writeln!(
                    out,
                    "  {kind} {}: found at {path} ({found})",
                    interpreter.version
                );
            }
            Some(found) => {
                *problems += 1;
                let _ = writeln!(
                    out,
                    "  {kind} {}: WRONG VERSION: {path} is {found}; correct `version` or `path` \
                     in [[interpreters.{kind}]]",
                    interpreter.version
                );
            }
            None => {
                *problems += 1;
                let _ = writeln!(
                    out,
                    "  {kind} {}: NOT FOUND: {path} does not run; install it or correct the \
                     path (`openseat-hub detect-interpreters` lists what is installed)",
                    interpreter.version
                );
            }
        }
    }
}

/// The Rust toolchains of `[[interpreters.rust]]`, the C linker a Rust build
/// links with and the C library of this system. Prints nothing when no
/// toolchain is listed.
async fn check_rust(out: &mut String, list: &[Interpreter], problems: &mut u32) {
    if list.is_empty() {
        return;
    }
    for entry in list {
        let cargo = entry.path.clone();
        let probed = tokio::task::spawn_blocking(move || toolchain::probe(&cargo))
            .await
            .unwrap_or_else(|_| Err("the check did not finish".to_owned()));
        match probed {
            Ok(found) => {
                let commit: String = found.commit.chars().take(9).collect();
                let _ = writeln!(
                    out,
                    "  rust {}: {} ({commit}), host {}",
                    entry.version, found.release, found.host
                );
                if !toolchain::is_listed_release(&entry.version, &found.release) {
                    *problems += 1;
                    let _ = writeln!(
                        out,
                        "  rust {}: rustc reports {}, which is not this version; correct \
                         `version` or `path` in [[interpreters.rust]]",
                        entry.version, found.release
                    );
                }
            }
            Err(why) => {
                *problems += 1;
                let _ = writeln!(
                    out,
                    "  rust {}: NOT USABLE: {why}; correct `path` in [[interpreters.rust]]",
                    entry.version
                );
            }
        }
    }
    match toolchain::find_linker() {
        Some(linker) => {
            let _ = writeln!(out, "  C linker: {}", linker.display());
        }
        None => {
            *problems += 1;
            let _ = writeln!(
                out,
                "  C linker: NOT FOUND: a Rust build links with cc; install the distribution's C compiler"
            );
        }
    }
    let arch = std::env::consts::ARCH;
    match elf::sandbox_glibc(Path::new("/"), arch) {
        Some((_, version)) => {
            let _ = writeln!(out, "  C library: glibc {version}");
        }
        None => {
            let _ = writeln!(out, "  C library: not glibc, or not found");
        }
    }
}

/// The Elixir toolchains of `[[interpreters.elixir]]`: what each part is, and
/// whether Mix finds them and compiles a small project of the Hub's own; and
/// the C compiler that packages with C code need. Prints nothing when none is
/// listed.
///
/// `avoid` are the Hub's own directories, where the helper takes no toolchain:
/// neither at the configured names nor at the real places of those.
async fn check_elixir(
    out: &mut String,
    list: &[ElixirInterpreter],
    avoid: &[&Path],
    problems: &mut u32,
) {
    if list.is_empty() {
        return;
    }
    let real: Vec<_> = avoid
        .iter()
        .filter_map(|dir| std::fs::canonicalize(dir).ok())
        .collect();
    let avoid: Vec<&Path> = avoid
        .iter()
        .copied()
        .chain(real.iter().map(|dir| dir.as_path()))
        .collect();
    for entry in list {
        let listed = &entry.version;
        let asked = entry.clone();
        let examined = tokio::task::spawn_blocking(move || {
            let found = elixir_toolchain::probe(&asked)?;
            let tried = Scratch::new().and_then(|dir| elixir_toolchain::try_out(&found, &dir.0));
            Ok::<_, String>((found, tried))
        })
        .await
        .unwrap_or_else(|_| Err("the check did not finish".to_owned()))
        .and_then(|(found, tried)| {
            // As the helper judges the places when a build starts.
            let start = ElixirStart {
                phase: BuildPhase::Compile,
                elixir_dir: found.elixir_dir.clone(),
                erlang_dir: found.erlang_dir.clone(),
                mix_home: found.mix_home.clone(),
                release: None,
                assets: None,
            };
            check_elixir_start(&start, &found.elixir, &avoid)?;
            Ok((found, tried))
        });
        let (found, tried) = match examined {
            Ok(examined) => examined,
            Err(why) => {
                *problems += 1;
                let _ = writeln!(
                    out,
                    "  elixir {listed}: NOT USABLE: {why}. The entry is in [[interpreters.elixir]]"
                );
                continue;
            }
        };
        let mix_home = found.mix_home.display();
        let digest: String = found.rebar.chars().take(12).collect();
        for line in [
            format!("{} at {}", found.release, found.elixir_dir.display()),
            format!("Erlang/OTP {} at {}", found.otp, found.erlang_dir.display()),
            format!("Hex {} in {mix_home}", found.hex),
            format!("Rebar, sha256 {digest}, in {mix_home}"),
        ] {
            let _ = writeln!(out, "  elixir {listed}: {line}");
        }
        if found.release != *listed && !found.release.starts_with(&format!("{listed}.")) {
            *problems += 1;
            let _ = writeln!(
                out,
                "  elixir {listed}: elixir reports {}, which is not this version; correct \
                 `version` or `path` in [[interpreters.elixir]]",
                found.release
            );
        }
        match tried {
            Ok(()) => {
                let _ = writeln!(
                    out,
                    "  elixir {listed}: finds its Hex and Rebar, and compiles a small project offline"
                );
            }
            Err(why) => {
                *problems += 1;
                let _ = writeln!(out, "  elixir {listed}: DOES NOT WORK: {why}");
            }
        }
    }
    match toolchain::find_linker() {
        Some(compiler) => {
            let _ = writeln!(out, "  C compiler: {}", compiler.display());
        }
        None => {
            *problems += 1;
            let _ = writeln!(
                out,
                "  C compiler: NOT FOUND: Elixir packages with C code are compiled with cc; \
                 install the distribution's C compiler"
            );
        }
    }
}

/// The programs that an Elixir build runs beside the toolchain: `mix`, the
/// Hub's own `openseat-mix`, and the `git` that it finds in `path`, the `PATH`
/// of the fetch.
fn check_elixir_programs(out: &mut String, mix: &Path, path: &str, problems: &mut u32) {
    let runs = |program: &Path| {
        program.is_file() && rustix::fs::access(program, rustix::fs::Access::EXEC_OK).is_ok()
    };
    if runs(mix) {
        let _ = writeln!(out, "  openseat-mix: {}", mix.display());
    } else {
        *problems += 1;
        let _ = writeln!(
            out,
            "  openseat-mix: NOT FOUND: {} is not there or cannot be run, and it fetches the \
             packages of every Elixir build; install the package of the Hub again",
            mix.display()
        );
    }
    let git = std::env::split_paths(path)
        .map(|dir| dir.join("git"))
        .find(|git| runs(git));
    match git {
        Some(git) => {
            let _ = writeln!(out, "  git: {}", git.display());
        }
        None => {
            let _ = writeln!(
                out,
                "  warning: `git` is not in {path}: Elixir projects with Git dependencies, as \
                 Phoenix generates them, do not build; install the distribution's git"
            );
        }
    }
}

/// Whether the helper that runs now can build Elixir, asked as a deployment
/// asks it. `backend` is one that the helper serves, and that has its answer to
/// the probe: what is wrong with one that does not answer is said there.
async fn check_elixir_helper(
    out: &mut String,
    backend: &dyn openseat_exec::set::KindBackend,
    problems: &mut u32,
) {
    let plan = EnvironmentPlan::ElixirMix {
        lockfile: MIX_LOCKFILE.to_owned(),
        elixir: None,
        tool_versions: None,
        release: None,
        assets: None,
    };
    match backend.able_to_build(&plan).await {
        Ok(()) => {
            let _ = writeln!(out, "  openseat-helper: builds Elixir");
        }
        Err(e) if e.code == ErrorCode::PlanToolUnavailable => {
            *problems += 1;
            let _ = writeln!(
                out,
                "  openseat-helper: TOO OLD: the one that runs is of an earlier release and \
                 cannot build Elixir; update its package if need be, and restart \
                 openseat-helper (`systemctl restart openseat-helper`)"
            );
        }
        Err(e) => {
            *problems += 1;
            let _ = writeln!(
                out,
                "  openseat-helper: PROBLEM: whether it can build Elixir is not known: {}",
                e.message
            );
        }
    }
}

/// The asset tools of `[[elixir.tools]]`. A project looks for a tool of an
/// exact version, so the listed one must be what the program says.
async fn check_elixir_tools(out: &mut String, list: &[ElixirTool], problems: &mut u32) {
    for tool in list {
        let asked = tool.clone();
        let said = tokio::task::spawn_blocking(move || elixir_toolchain::tool_version(&asked))
            .await
            .unwrap_or_else(|_| Err("the check did not finish".to_owned()));
        let (name, version, path) = (tool.name, &tool.version, tool.path.display());
        let _ = match said {
            Ok(said) if said == *version => {
                writeln!(out, "  {name} {version}: found at {path}")
            }
            Ok(said) => {
                *problems += 1;
                writeln!(
                    out,
                    "  {name} {version}: PROBLEM: {path} reports {said}; correct `version` or \
                     `path` in [[elixir.tools]]"
                )
            }
            Err(why) => {
                *problems += 1;
                writeln!(
                    out,
                    "  {name} {version}: NOT FOUND: {why}; `path` in [[elixir.tools]] is the \
                     program itself"
                )
            }
        };
    }
}

/// A new directory of this process alone, removed when it is dropped.
struct Scratch(std::path::PathBuf);

impl Scratch {
    fn new() -> Result<Self, String> {
        use std::os::unix::fs::DirBuilderExt;
        let dir = std::env::temp_dir().join(format!(
            "openseat-check-{}",
            openseat_types::id::BuildId::new()
        ));
        // It fails where the name exists, so it is never another's.
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&dir)
            .map_err(|e| format!("cannot make {}: {}", dir.display(), e.kind()))?;
        Ok(Self(dir))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The tools the operator installed for scripts and documents: each must
/// be there and run, or the types that need it fail at their first run.
async fn check_tools(out: &mut String, config: &HubConfig, problems: &mut u32) {
    for tool in &config.tools.installed {
        let program = tool.path.join(&tool.name);
        match tool_version(&program).await {
            Some(version) if version == tool.version => {
                let _ = writeln!(
                    out,
                    "  {}: found at {} ({version})",
                    tool.name,
                    program.display()
                );
            }
            Some(version) => {
                *problems += 1;
                let _ = writeln!(
                    out,
                    "  {}: PROBLEM: {} is version {version}, and [[tools.installed]] says \
                     {}; content types are told the listed version, so correct it",
                    tool.name,
                    program.display(),
                    tool.version
                );
            }
            None => {
                *problems += 1;
                let _ = writeln!(
                    out,
                    "  {}: NOT FOUND: {} does not run; `path` in [[tools.installed]] is the \
                     directory that holds the program `{}`",
                    tool.name,
                    program.display(),
                    tool.name
                );
            }
        }
    }
    // What each missing tool means, so that an operator who wants
    // documents knows what to install.
    for (name, needed_by) in [("quarto", "quarto"), ("pandoc", "rmarkdown")] {
        if !config.tools.installed.iter().any(|tool| tool.name == name) {
            let _ = writeln!(
                out,
                "  {name}: not listed; spaces of type `{needed_by}` cannot be deployed. \
                 Install it and add it to [[tools.installed]] if they are wanted"
            );
        }
    }
}

/// Why R environments cannot be built with this configuration, if they
/// cannot. `repositories.r` has no default: the operator chooses where R
/// packages come from.
pub fn r_repository_problem(config: &HubConfig) -> Option<String> {
    let Some(url) = config.repositories.r.as_deref().filter(|u| !u.is_empty()) else {
        return Some(
            "`repositories.r` is not set, so no R environment can be built. Set it to the \
             https URL of a CRAN-like repository, for example a Package Manager snapshot, \
             and add its host to `repositories.allowed_hosts`"
                .to_owned(),
        );
    };
    match openseat_exec::env::lock_hosts::r_host(url) {
        Err(why) => Some(why),
        Ok(host) => {
            let allowed = config.repositories.allowed_hosts.iter();
            (!allowed.map(|h| h.to_ascii_lowercase()).any(|h| h == host)).then(|| {
                format!(
                    "`repositories.r` names the host `{host}`, which is not in \
                     `repositories.allowed_hosts`; add it there"
                )
            })
        }
    }
}

/// The repositories of Rust and Elixir packages that no build can fetch
/// from, since a build reaches port 443 only. Such an address is not refused
/// when the configuration is read: a vendored Rust project needs none.
fn check_repository_ports(out: &mut String, config: &HubConfig, problems: &mut u32) {
    let repositories = &config.repositories;
    let mut listed = Vec::new();
    if !config.interpreters.rust.is_empty() {
        let vendored = "; a project with vendored packages still builds";
        listed.push((
            "repositories.cargo".to_owned(),
            &repositories.cargo,
            vendored,
        ));
        for (n, registry) in repositories.cargo_registries.iter().enumerate() {
            let key = format!("repositories.cargo_registries[{n}].index");
            listed.push((key, &registry.index, vendored));
        }
    }
    if !config.interpreters.elixir.is_empty() {
        listed.push(("repositories.hex".to_owned(), &repositories.hex, ""));
    }
    for (key, url, but) in listed {
        if let Some(why) = openseat_exec::env::lock_hosts::port_problem(&[(&key, url)], &[443]) {
            *problems += 1;
            let _ = writeln!(out, "  PROBLEM: {why}{but}");
        }
    }
}

/// Who can sign in, and whether each provider can be used: its client
/// secret, what the database recorded about it, and whether it answers.
/// The `roles:` lines: a group that holds `admin` while the key is off.
async fn check_group_roles(out: &mut String, config: &HubConfig, db: &DbRead, problems: &mut u32) {
    if config.auth.groups_may_hold_admin {
        return;
    }
    let Ok(groups) = db.groups_holding_admin().await else {
        return;
    };
    for group in groups {
        *problems += 1;
        let _ = writeln!(out, "roles: PROBLEM: {}", group_admin_line(&group));
    }
}

/// The `accounts:` lines: an account with a name that the API shows as the
/// owner of a galaxy's space. No new account gets one; an older release let
/// it be made. It is no problem to fix before the start.
async fn check_account_names(out: &mut String, db: &DbRead) {
    let prefix = openseat_types::galaxies::OWNER_PREFIX;
    let Ok(names) = db.accounts_named(prefix).await else {
        return;
    };
    for name in names {
        let _ = writeln!(
            out,
            "accounts: WARNING: the account `{}` is named like a galaxy that owns a space. Make \
             an account with another name for the person, and delete this one.",
            name.escape_debug()
        );
    }
}

/// The `names:` lines: a name or an alias of a space that is kept for the
/// addresses of a galaxy's spaces (GX-77). This release stores none; a node
/// of an older one that was started beside it can.
async fn check_kept_names(out: &mut String, db: &DbRead) {
    let Ok(names) = db.names_with_a_galaxys_prefix().await else {
        return;
    };
    for name in names {
        let _ = writeln!(
            out,
            "names: WARNING: a space has the name or the alias `{}`, which is kept for a galaxy: \
             a node of an older release stored it. Run no such node any more. Remove the alias, \
             or deploy the space under another name and delete this one.",
            name.escape_debug()
        );
    }
}

/// The `galaxies:` lines, where they are turned off (GX-78): a Hub that has a
/// galaxy refuses to start so.
async fn check_galaxies_off(out: &mut String, config: &HubConfig, db: &DbRead, problems: &mut u32) {
    if config.galaxies.enabled {
        return;
    }
    let _ = writeln!(out, "galaxies: turned off");
    match db.galaxies_left().await.map(|left| left.refusal()) {
        Ok(None) => {}
        Ok(Some(refusal)) => {
            *problems += 1;
            let _ = writeln!(out, "  PROBLEM: a Hub does not start so: {refusal}");
        }
        Err(why) => {
            *problems += 1;
            let _ = writeln!(
                out,
                "  PROBLEM: whether there is a galaxy is not known ({why}), and a Hub that has \
                 one does not start so; put the database right, and run `check` again"
            );
        }
    }
}

/// The `uploaded programs:` line: the spaces that serve one while the
/// operator's switch is off (RS-29). They go on, so it is a note and no
/// problem to fix.
async fn check_uploaded_programs(out: &mut String, config: &HubConfig, db: &DbRead) {
    if config.rust.allow_binary {
        return;
    }
    let names = match db.serve_uploaded().await {
        Ok(names) => names,
        Err(e) => {
            let _ = writeln!(
                out,
                "uploaded programs: {} cannot be read ({e}): the spaces that serve one are not \
                 known",
                db.name()
            );
            return;
        }
    };
    if names.is_empty() {
        return;
    }
    let names: Vec<String> = names
        .iter()
        .map(|name| format!("`{}`", name.escape_debug()))
        .collect();
    let _ = writeln!(
        out,
        "uploaded programs: note: `rust.allow_binary` is false, and these spaces serve one: {}. \
         They go on, and may be restarted and configured. They cannot be deployed with such a \
         program, rolled back to one, rebuilt or moved until it is true",
        names.join(", ")
    );
}

/// `1 space is` or `<count> spaces are`.
pub(crate) fn count_of_spaces(count: usize) -> String {
    match count {
        1 => "1 space is".to_owned(),
        count => format!("{count} spaces are"),
    }
}

/// The `environments:` line: how many spaces are without their environment,
/// as after a restore without `envs/`. Each backend is asked once for each
/// environment, and answers for the trees the Hub can see. The spaces of a
/// backend that was not made for this check are not looked at, and named.
async fn check_environments(
    out: &mut String,
    config: &HubConfig,
    db: &DbRead,
    made: &[startup::Made],
    problems: &mut u32,
) {
    let served = match db.served_trees().await {
        Ok(served) => served,
        Err(e) => {
            let _ = writeln!(
                out,
                "environments: {} cannot be read ({e}): the spaces without one are not known",
                db.name()
            );
            return;
        }
    };
    let layout = config::layout(config);
    let mut looked = std::collections::HashMap::new();
    let mut not_asked = std::collections::BTreeSet::new();
    let mut without = 0;
    for served in served {
        // A backend that is not configured has its own line.
        let Some(entry) = config
            .backends
            .iter()
            .find(|entry| Some(&entry.name) == served.backend.as_ref())
        else {
            continue;
        };
        let Some((_, backend)) = made.iter().find(|(m, _)| m.name == entry.name) else {
            not_asked.insert(entry.name.as_str());
            continue;
        };
        let asked = (entry.name.as_str(), served.tree);
        let missing = match looked.get(&asked) {
            Some(missing) => *missing,
            None => {
                let path = layout.environment(&asked.1);
                match backend.environment_missing(&path).await {
                    Ok(missing) => {
                        looked.insert(asked, missing);
                        missing
                    }
                    Err(e) => {
                        let _ = writeln!(
                            out,
                            "environments: {} cannot be looked at ({e}): the spaces without one \
                             are not known",
                            path.display()
                        );
                        return;
                    }
                }
            }
        };
        if missing {
            without += 1;
        }
    }
    for name in not_asked {
        let _ = writeln!(
            out,
            "environments: not looked at for the spaces of backend `{name}`, which was not made \
             for this check"
        );
    }
    if without > 0 {
        let _ = writeln!(
            out,
            "environments: MISSING: {} without their environment, and not served. Deploy them \
             again, or run `openseat admin rebuild --all` as an administrator while the Hub runs",
            count_of_spaces(without)
        );
        *problems += 1;
    }
}

/// The line for a group that holds `admin` while `auth.groups_may_hold_admin`
/// is off: the role gives nothing then.
fn group_admin_line(group: &str) -> String {
    format!(
        "group {group} holds the role admin, which gives nothing while \
         auth.groups_may_hold_admin is false"
    )
}

/// The problem of a provider whose `default_role` names no server role of
/// the database, if it has one. `names` is `None` where the database has no
/// roles yet (the Hub makes `viewer` and `publisher` at its start).
fn default_role_problem(provider: &str, name: &str, names: Option<&[String]>) -> Option<String> {
    let names = names?;
    if names.iter().any(|n| n == name) || matches!(name, "viewer" | "publisher") {
        return None;
    }
    Some(format!(
        "provider {provider}: default_role {name} is not a server role"
    ))
}

/// A provider that does not answer is reported and is not a problem of
/// the configuration: the Hub starts and serves without it.
async fn check_sign_in(out: &mut String, config: &HubConfig, db: &DbRead, problems: &mut u32) {
    use openseat_auth::accounts::conflict_with_database;
    use openseat_types::config::{LocalSignIn, ProviderKind};

    let _ = writeln!(out, "sign-in:");
    let _ = writeln!(
        out,
        "  local passwords: {}; a session lasts at most {}",
        match config.auth.local {
            LocalSignIn::All => "every account that has one",
            LocalSignIn::AdminOnly => "administrators only",
        },
        config.auth.session_max
    );
    if config.auth.providers.is_empty() {
        let _ = writeln!(out, "  providers: none");
        return;
    }
    let facts = db.provider_facts().await;
    if let Err(e) = &facts {
        *problems += 1;
        let _ = writeln!(
            out,
            "  PROBLEM: {} cannot be read ({e}), so the providers cannot be compared with it",
            db.name()
        );
    }
    let (records, groups) = facts.unwrap_or_default();
    let role_names = db.server_role_names().await.unwrap_or(None);
    for setup in config::auth_config(config).providers {
        let provider = setup.config.clone();
        let _ = writeln!(
            out,
            "  provider {} ({}, shown as \"{}\"):",
            provider.id,
            provider.kind.as_str(),
            provider.name
        );
        let origin = config::hub_origin(config);
        match provider.kind {
            ProviderKind::Saml => {
                let _ = writeln!(
                    out,
                    "    register the Hub at the provider with its metadata: \
                     {origin}/auth/saml/{0}/metadata (entity id; assertion consumer address \
                     {origin}/auth/saml/{0}/acs)",
                    provider.id
                );
            }
            ProviderKind::Pam => out.push_str(&crate::host_accounts::check_lines(&provider)),
            ProviderKind::Oidc | ProviderKind::Oauth2 => {
                let _ = writeln!(
                    out,
                    "    register this redirect address at the provider: {origin}/auth/callback/{}",
                    provider.id
                );
            }
        }
        if let Some(line) =
            default_role_problem(&provider.id, &provider.default_role, role_names.as_deref())
        {
            *problems += 1;
            let _ = writeln!(out, "    PROBLEM: {line}");
        }
        let recorded = records
            .iter()
            .find(|r| r.provider_id == provider.id)
            .map(|r| r.issuer.as_str());
        let mut usable = true;
        if let Err(why) = &setup.client_secret {
            usable = false;
            *problems += 1;
            let _ = writeln!(out, "    NOT USED: {why}");
        }
        let configured =
            openseat_auth::provider::configured_issuer(&setup, &origin, crate::state::now_ms());
        if let Err(why) = &configured {
            usable = false;
            *problems += 1;
            let _ = writeln!(out, "    NOT USED (auth.provider_misconfigured): {why}");
        }
        if let Some(why) =
            conflict_with_database(&provider, configured.as_deref().ok(), recorded, &groups)
        {
            usable = false;
            *problems += 1;
            let _ = writeln!(out, "    NOT USED (auth.provider_misconfigured): {why}");
        }
        if !usable {
            continue;
        }
        match openseat_auth::provider::probe(setup, &origin, crate::state::now_ms()).await {
            Ok(found) => {
                let _ = writeln!(out, "    usable: {found}");
            }
            Err(e) if e.code == openseat_types::ErrorCode::AuthProviderMisconfigured => {
                *problems += 1;
                let _ = writeln!(out, "    NOT USED ({}): {}", e.code.as_str(), e.message);
            }
            // The provider may be down for the moment; the Hub starts
            // without it, and sign-ins through it fail until it is back.
            Err(e) => {
                let _ = writeln!(
                    out,
                    "    not reachable now ({}): {}",
                    e.code.as_str(),
                    e.message
                );
            }
        }
    }
}

/// The `dashboard:` lines: whether it is served and where, that no space
/// has its host as an address (a start refuses that), and whether the
/// Hub's certificate names it. The count of reported policy violations is
/// kept by the running Hub in memory, so `check` has none to show.
async fn check_dashboard(out: &mut String, config: &HubConfig, db: &DbRead, problems: &mut u32) {
    let Some(host) = config.dashboard.served_host() else {
        let note = if config.dashboard.host.is_some() {
            " (dashboard.host is set, dashboard.enabled is false)"
        } else {
            ""
        };
        let _ = writeln!(out, "dashboard: off{note}");
        return;
    };
    let origin = crate::dashboard::origin(config).unwrap_or_default();
    let _ = writeln!(
        out,
        "dashboard: on, {origin}, served from the Hub's own files"
    );
    match db.address_kind(host).await {
        Ok(None) => {}
        Ok(Some(kind)) => {
            *problems += 1;
            let _ = writeln!(
                out,
                "  PROBLEM: {} A Hub refuses to start with it.",
                crate::dashboard::clash_message(host, &kind)
            );
        }
        Err(why) => {
            let _ = writeln!(
                out,
                "  warning: whether a space has `{host}` as an address could not be read from {}: {why}",
                db.name()
            );
        }
    }
    if let Some(cert) = &config.server.tls_cert
        && crate::certs::file_covers(cert, host) == Some(false)
    {
        let _ = writeln!(
            out,
            "  warning: the certificate in server.tls_cert does not name `{host}`; the dashboard is served with it, so browsers will refuse the connection"
        );
    }
}

/// The warning for notifications that go through `server.outbound_proxy`
/// (webhooks, §4): the Hub cannot see where the proxy connects, so the
/// proxy must refuse private addresses itself. `None` when notifications
/// are off or no proxy is set.
pub fn notifications_proxy_warning(config: &HubConfig) -> Option<String> {
    let proxy = config.server.outbound_proxy.as_ref()?;
    config.notifications.enabled.then(|| {
        format!(
            "`notifications.enabled` is true and `server.outbound_proxy` ({proxy}) carries the \
             Hub's notifications: the Hub checks that an address does not resolve to a \
             loopback, link-local or private address with its own resolver, but the proxy \
             resolves the name again and connects where its answer says. Make the proxy refuse \
             such addresses (see docs/notifications.md)"
        )
    })
}

/// What the Hub would do with notifications (webhooks, §4).
fn check_notifications(out: &mut String, config: &HubConfig) {
    let n = &config.notifications;
    let _ = writeln!(out, "notifications:");
    if !n.enabled {
        let _ = writeln!(out, "  off: `notifications.enabled` is false");
        return;
    }
    let _ = writeln!(
        out,
        "  on; an owner may set {}",
        if n.allow_hosts.is_empty() {
            "any public host".to_owned()
        } else {
            format!("only {}", n.allow_hosts.join(", "))
        }
    );
    if !n.allow_private_hosts.is_empty() {
        let _ = writeln!(
            out,
            "  private addresses are reached for: {}",
            n.allow_private_hosts.join(", ")
        );
    }
}

/// What the Hub would do with mail. The server is not contacted: `openseat
/// admin mail test` does that.
async fn check_mail(out: &mut String, config: &HubConfig, db: &DbRead, problems: &mut u32) {
    let _ = writeln!(out, "mail:");
    let email = &config.email;
    let Some(sender) = config::mail_sender(config) else {
        let _ = writeln!(out, "  off: `email.host` is not set");
        return;
    };
    let _ = writeln!(
        out,
        "  server {}:{} with {}{}; from {}",
        email.host.as_deref().unwrap_or_default(),
        email.port(),
        email.encryption.as_str(),
        if email.ca_file.is_some() {
            ", trusting only `email.ca_file`"
        } else {
            ""
        },
        email.from.as_deref().unwrap_or_default()
    );
    let _ = writeln!(
        out,
        "  listed addresses may be in: {}",
        if email.allowed_domains.is_empty() {
            "no domain".to_owned()
        } else {
            email.allowed_domains.join(", ")
        }
    );
    let _ = writeln!(
        out,
        "  at most {} mails per space and {} in all per hour",
        config.limits.mail_per_space_per_hour, config.limits.mail_per_hour
    );
    match db.unverified_addresses().await {
        Ok(0) => {}
        Ok(count) if !email.verified_addresses_only => {
            let _ = writeln!(
                out,
                "  {count} enabled accounts have an address their provider did not say it \
                 verified; they are mailed (`email.verified_addresses_only = false`)"
            );
        }
        Ok(count) => {
            let _ = writeln!(
                out,
                "  NOTE: {count} enabled accounts have an address their provider did not say it \
                 verified, and get no mail (`email.verified_addresses_only = true`) \
                 (see docs/mail.md)"
            );
        }
        Err(e) => {
            let _ = writeln!(
                out,
                "  the accounts whose address is not verified cannot be counted: {} cannot be \
                 read ({e})",
                db.name()
            );
        }
    }
    if let Err(why) = sender {
        *problems += 1;
        let _ = writeln!(
            out,
            "  PROBLEM: no mail is sent until this is fixed, and mail older than 24 hours is given up: {why}"
        );
    }
}

/// Checks a configuration that parsed. Returns the report and whether
/// the Hub would serve deployments with it.
/// With `server.outbound_proxy`, the Hub checks the private-address rule
/// against its own resolution of a name, not the address the proxy then
/// connects to: the proxy must apply the rule itself.
pub fn outbound_proxy_warning(config: &HubConfig) -> Option<String> {
    let proxy = config.server.outbound_proxy.as_ref()?;
    Some(format!(
        "`server.outbound_proxy` ({proxy}) carries the calls of integrations; the Hub checks \
         that a service's name does not resolve to a loopback, link-local or private address \
         with its own resolver, but the proxy resolves the name again and connects where its \
         answer says. Make the proxy refuse such addresses (see docs/integrations.md)"
    ))
}

/// The backends' records `check` makes the kinds over (C125(5)): those
/// of the data directory's database, read-only, copied into memory, so
/// that the kinds see what a start sees and nothing they keep outlives
/// the check; empty records where there is no database. With them, the
/// lines on the stored container-side ids of each `podman` entry, and
/// whether they pass.
pub(crate) async fn records_for_check(
    config: &HubConfig,
) -> (
    std::sync::Arc<dyn openseat_exec::set::Records>,
    String,
    bool,
) {
    use openseat_exec::set::MemoryRecords;
    let records = MemoryRecords::new();
    let database = config::layout(config).database();
    // C132(4): only the database the configuration names, and only the
    // data directory's file when that is SQLite.
    let postgres = config.database.kind == openseat_types::config::DatabaseKind::Postgres;
    let facts = if postgres {
        Ok(None)
    } else {
        openseat_store::sqlite::SqliteStore::read_backend_facts(&database).await
    };
    if let Ok(Some(facts)) = &facts {
        for (space, backend) in &facts.spaces {
            match backend {
                Some(name) => records.set_space(*space, name),
                None => records.add_space(*space),
            }
        }
        for (name, state) in &facts.states {
            records.set_state(name, *state);
        }
        for stored in &facts.container_uids {
            records.set_container_uid(stored);
        }
    }
    let mut out = String::new();
    let mut ok = true;
    let podman: Vec<_> = config
        .backends
        .iter()
        .filter_map(|entry| Some((entry.name.as_str(), entry.podman_settings()?)))
        .collect();
    if !podman.is_empty() {
        let _ = writeln!(out, "container-side ids:");
        match &facts {
            _ if postgres => {
                let _ = writeln!(
                    out,
                    "  stored ids were not checked: `check` does not read the stored ids in the \
                     PostgreSQL database `{}` (schema `{}`); a start checks them there",
                    config.database.name, config.database.schema
                );
            }
            Ok(Some(facts)) if facts.unread.is_some() => {
                let _ = writeln!(
                    out,
                    "  stored ids were not checked: {}",
                    facts.unread.as_deref().unwrap_or_default()
                );
            }
            Err(e) => {
                ok = false;
                let _ = writeln!(
                    out,
                    "  PROBLEM: the database {} cannot be read ({e}), so the stored ids were not \
                     checked against the ranges",
                    database.display()
                );
            }
            Ok(None) => {
                let _ = writeln!(
                    out,
                    "  stored ids were not checked: the data directory has no database ({}); \
                     a start checks them in the database it uses",
                    database.display()
                );
            }
            Ok(Some(facts)) if !facts.has_container_uids => {
                let _ = writeln!(
                    out,
                    "  none stored: the database is of an earlier release, which the Hub \
                     migrates at its start"
                );
            }
            Ok(Some(facts)) => {
                for (name, settings) in &podman {
                    match openseat_types::podman::check_stored_uids(
                        &facts.container_uids,
                        settings.space_uids,
                        settings.build_uids,
                    ) {
                        Ok(()) => {
                            let releasing =
                                facts.container_uids.iter().filter(|s| s.releasing).count();
                            let _ = writeln!(
                                out,
                                "  {name}: {} stored ({releasing} being released), all inside \
                                 space_uids and outside build_uids",
                                facts.container_uids.len()
                            );
                        }
                        Err(problem) => {
                            ok = false;
                            let _ = writeln!(
                                out,
                                "  PROBLEM: {name}: a start refuses this backend: {problem}"
                            );
                        }
                    }
                }
            }
        }
    }
    (std::sync::Arc::new(records), out, ok)
}

pub async fn report(config: &HubConfig) -> (String, bool) {
    report_with_backends(config, Vec::new()).await
}

/// [`report`] as outside every cluster, wherever it runs: an entry
/// whose instances are pods of a cluster is then not examined.
#[cfg(test)]
async fn report_outside_a_cluster(config: &HubConfig) -> (String, bool) {
    let outside = crate::check_cluster::Reach::Outside(
        "KUBERNETES_SERVICE_HOST is not set: the Hub does not run in a cluster".to_owned(),
    );
    report_on(config, Vec::new(), outside).await
}

/// [`report`] with the backends of the `test` kind given, as
/// [`startup::build_with_backends`] takes them.
pub async fn report_with_backends(
    config: &HubConfig,
    given: Vec<(String, std::sync::Arc<dyn openseat_exec::set::KindBackend>)>,
) -> (String, bool) {
    report_on(config, given, crate::check_cluster::Reach::AsAPod).await
}

/// [`report`] with the cluster's API reached as `api` says, for an entry
/// whose instances are pods of a cluster (stage 6, piece 6.1-F): a test
/// gives a stand-in for the API so.
pub async fn report_with_cluster(
    config: &HubConfig,
    api: openseat_exec::kubernetes::ApiConfig,
) -> (String, bool) {
    report_on(
        config,
        Vec::new(),
        crate::check_cluster::Reach::At(Box::new(api), None),
    )
    .await
}

/// [`report_with_cluster`] with a stand-in for what examines the
/// backend: the cluster's facts beside its pods, and the probe pods. A
/// test gives one that answers as a cluster was seen to answer, so that
/// what `check` says where probe pods ran is shown without a cluster.
pub async fn report_with_cluster_examined(
    config: &HubConfig,
    api: openseat_exec::kubernetes::ApiConfig,
    examine: openseat_exec::kinds::Examine,
) -> (String, bool) {
    report_on(
        config,
        Vec::new(),
        crate::check_cluster::Reach::At(Box::new(api), Some(examine)),
    )
    .await
}

async fn report_on(
    config: &HubConfig,
    given: Vec<(String, std::sync::Arc<dyn openseat_exec::set::KindBackend>)>,
    reach: crate::check_cluster::Reach,
) -> (String, bool) {
    let (records, ids, ids_ok) = records_for_check(config).await;
    let (remote, unexamined) = remote_for_check(config, reach).await;
    match startup::make_backends(
        config,
        &config::layout(config),
        given,
        records,
        true,
        remote.as_ref(),
    ) {
        Ok(made) => {
            let (text, ok, _) =
                report_and_identity(config, &made, false, unexamined.as_deref()).await;
            (format!("{text}{ids}"), ok && ids_ok)
        }
        Err(problem) => (format!("backend: INVALID\n  {problem}\n{ids}"), false),
    }
}

/// What a backend whose instances are pods of a cluster is made with for
/// `check` ([`crate::check_cluster::parts`]), or why such a backend is
/// not examined from here: it is then left out of what is made, and the
/// report says the reason and counts it.
async fn remote_for_check(
    config: &HubConfig,
    reach: crate::check_cluster::Reach,
) -> (Option<openseat_exec::kinds::RemoteParts>, Option<String>) {
    match crate::check_cluster::parts(config, reach).await {
        Ok(parts) => (parts, None),
        Err(why) => (None, Some(why)),
    }
}

/// The line that names the namespace of `isolation.namespace` (C156) and
/// the names that follow from it, or `None` without one. The key is for
/// tests; an installation has none.
fn namespace_line(config: &HubConfig) -> Option<String> {
    let prefix = config.isolation.prefix();
    let namespace = prefix.namespace()?;
    Some(format!(
        "namespace: `{namespace}` (`isolation.namespace`, for tests): units `{}-*`, runtime \
         directory {}, helper socket {}",
        prefix.name(),
        prefix.run_dir().display(),
        prefix.helper_socket().display()
    ))
}

/// Why `check` is not run as root, or `None`. The helper answers only the
/// Hub's user and refuses every other caller, root included, so a probe made
/// as root decides nothing; the answer is to run `check` as the Hub's user.
/// Only a configuration with a `systemd` backend, which asks the helper, is
/// refused; one that does not parse is `check`'s to report.
pub fn root_refusal(config: &HubConfig, config_path: &Path, is_root: bool) -> Option<String> {
    if !is_root || !config.backends.iter().any(|b| b.kind.as_str() == "systemd") {
        return None;
    }
    Some(format!(
        "openseat-hub check must be run as the Hub's user, not as root: the helper answers \
         only the Hub's user, so as root it cannot probe the host and every protection \
         would be reported as not probed. Run it as the user that owns the data directory \
         (`openseat` in the package), for example:\n  runuser -u openseat -- openseat-hub \
         check --config {}\n",
        config_path.display()
    ))
}

/// The uid the Hub runs as, for the judgement of who may own a
/// definition: the owner of the Hub's data directory, which only the
/// Hub's user holds. `check` is often run by root, who is not the Hub.
/// Before the directory exists, the user who runs the check.
pub(crate) fn hub_uid(config: &HubConfig) -> u32 {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(&config.server.data_dir)
        .map(|meta| meta.uid())
        .unwrap_or_else(|_| rustix::process::geteuid().as_raw())
}

/// The operator's content types: each file of the directory is loaded as
/// the Hub would load it at start, first in a process of its own. The
/// store is not opened here, so the rule that a type keeps the kind its
/// spaces have is not checked.
pub async fn check_content_types(
    out: &mut String,
    config: &HubConfig,
    checker: &Checker,
    problems: &mut u32,
) {
    use openseat_content::FileOutcome;
    let dir = &config.content_types.dir;
    let _ = writeln!(out, "content types of the operator ({}):", dir.display());
    if !checker.limits_available().await {
        if config.content_types.check_without_limits {
            let _ = writeln!(
                out,
                "  warning: a process of the Hub cannot lower its limits of memory and \
                 processor time here; `content-types check` evaluates definitions without \
                 them, as `content_types.check_without_limits` allows"
            );
        } else {
            let _ = writeln!(
                out,
                "  warning: a process of the Hub cannot lower its limits of memory and \
                 processor time here; `content-types check` is refused \
                 (`content_types.check_without_limits` is false)"
            );
        }
    }
    let files = match crate::content_dir::read_as(dir, hub_uid(config)) {
        Ok(files) => files,
        Err(why) => {
            *problems += 1;
            let _ = writeln!(out, "  PROBLEM: {why}");
            return;
        }
    };
    if files.is_empty() {
        let _ = writeln!(out, "  none");
        return;
    }
    let registry = match config::registry(config) {
        Ok(registry) => registry,
        Err(e) => {
            *problems += 1;
            let _ = writeln!(out, "  PROBLEM: {}", e.message);
            return;
        }
    };
    let files = crate::content_dir::vet(checker, &registry, files).await;
    for file in registry.replace(&files, &std::collections::BTreeMap::new()) {
        let name = file.content_type.as_deref().unwrap_or("?");
        match file.outcome {
            FileOutcome::Skipped => {
                *problems += 1;
                let line = file
                    .line
                    .map(|line| format!("line {line}: "))
                    .unwrap_or_default();
                let _ = writeln!(
                    out,
                    "  PROBLEM: {}: {line}{}",
                    file.file_name,
                    file.error.as_deref().unwrap_or("not loaded")
                );
                // The database is not opened here, so whether spaces of
                // the name exist is not known; say what it would mean.
                if file
                    .error
                    .as_deref()
                    .is_some_and(|e| e.contains("is a built-in type of the Hub"))
                {
                    let _ = writeln!(
                        out,
                        "    if this file defined the type before the Hub was upgraded: spaces \
                         of the type are now deployed with the built-in definition, not with \
                         this file. See docs/upgrade.md"
                    );
                }
            }
            _ => {
                let _ = writeln!(out, "  {}: type `{name}`", file.file_name);
                for part in &file.unstable {
                    let _ = writeln!(
                        out,
                        "    uses {part}, a part of the interface that may change in a later release"
                    );
                }
            }
        }
    }
}

/// `report` for backends that are already made.
#[cfg(test)]
async fn report_with(config: &HubConfig, made: &[startup::Made]) -> (String, bool) {
    let (text, ok, _) = report_and_identity(config, made, false, None).await;
    (text, ok)
}

/// What `check` says of a runtime directory (C93, C112).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RunDirFinding {
    Good,
    Warning(String),
    Problem(String),
}

/// The file systems that keep their files in memory: `tmpfs` and `ramfs`.
fn memory_backed(path: &Path) -> Option<bool> {
    const TMPFS: i64 = 0x0102_1994;
    const RAMFS: i64 = 0x8584_58f6_u32 as i64;
    // The directory may not exist before the first start: its parent
    // says where it will be.
    let found = [Some(path), path.parent()]
        .into_iter()
        .flatten()
        .find_map(|at| rustix::fs::statfs(at).ok())?;
    // The field's type differs between platforms.
    #[allow(clippy::useless_conversion)]
    let kind = i64::from(found.f_type);
    Some(kind == TMPFS || kind == RAMFS)
}

/// The finding for the directory of the member's lock in `layout`: the
/// runtime directory, or what `node.runtime_dir` names. `in_memory` is
/// whether its file system keeps its files in memory; `shared` is whether
/// the database is one that several nodes can share.
pub fn run_dir_finding(layout: &Layout, in_memory: Option<bool>, shared: bool) -> RunDirFinding {
    let run = layout.lock_dir();
    if run.starts_with(layout.data_dir()) {
        // An unprivileged Hub keeps it inside its data directory.
        return if shared {
            RunDirFinding::Warning(format!(
                "the runtime directory {} is inside the data directory. Nodes that share the \
                 data directory would share it, and one Hub at a time holds the lock \
                 `member.lock` in it: only one node can run with this configuration. Give \
                 each node a directory of its own machine with `node.runtime_dir`",
                run.display()
            ))
        } else {
            RunDirFinding::Good
        };
    }
    match in_memory {
        Some(true) => RunDirFinding::Good,
        Some(false) => RunDirFinding::Problem(format!(
            "the runtime directory {} is on a disk or a network file system. It must be \
             local storage in memory (tmpfs), as /run is: the lock `member.lock` in it is what \
             proves that an earlier Hub of this node has ended",
            run.display()
        )),
        None => RunDirFinding::Warning(format!(
            "the file system of the runtime directory {} cannot be read",
            run.display()
        )),
    }
}

/// The warning for a unit whose `RuntimeDirectoryPreserve` is `value`, as
/// `systemctl show` prints it: anything but `yes` removes the directory
/// at a stop (`restart` keeps it only across a restart that the service
/// manager makes itself).
pub fn unit_removes_run_dir(value: &str) -> Option<String> {
    match value.trim() {
        "yes" => None,
        other => Some(format!(
            "the unit openseat-hub.service has RuntimeDirectoryPreserve={}: the service \
             manager removes the runtime directory at a stop. The lock file then has other \
             numbers at the next start, and that start does not take over at once from the \
             Hub before it. Set RuntimeDirectoryPreserve=yes, as the packaged unit does",
            if other.is_empty() { "no" } else { other }
        )),
    }
}

pub use crate::shared::{Finding as FilesystemFinding, Outcome as FilesystemOutcome, Seen};

/// The findings for the data directory of `layout` that need no trial
/// (stage 5, piece 5.2b1; the table of §3): the options of its mount,
/// the place of the instances' sockets, and the runtime directory. A node
/// on PostgreSQL that has a refused one does not become `active`.
/// `seen` is what [`crate::shared::look`] found; `other_member` names a
/// member of another name that is not ended.
pub fn filesystem(
    layout: &Layout,
    seen: &Seen,
    other_member: Option<&str>,
    sockets_at: crate::shared::SocketsAt,
) -> Vec<FilesystemFinding> {
    crate::shared::findings_with(layout, seen, other_member, sockets_at)
}

/// The `filesystem:` lines (stage 5, piece 5.2b1): the checks of the
/// data directory that a node makes before it becomes active, as far as
/// a command can make them, and the Hub's own SQLite database on a
/// network mount (C76). On SQLite the findings that would refuse a node
/// of a cluster are warnings: they stop no start there (C117(6)).
/// `rows` are the members, where the database has them.
async fn check_filesystem(
    out: &mut String,
    layout: &Layout,
    db: &DbRead,
    rows: Option<
        &[(
            openseat_store::model::Member,
            Option<openseat_store::model::Beat>,
        )],
    >,
    name: &str,
    config: &openseat_types::config::HubConfig,
    problems: &mut u32,
) {
    use crate::shared::{self, CALL_LIMIT, SqliteMount};
    let helper = shared::helper_socket(config);
    let helper = helper.as_deref();
    let sockets_at = shared::SocketsAt::of(config);
    let sqlite = matches!(db, DbRead::Sqlite(_));
    let data = layout.data_dir().to_owned();
    let seen = {
        let layout = layout.clone();
        shared::once(move || shared::look(&layout)).await
    };
    let Ok(seen) = seen else {
        *problems += 1;
        let _ = writeln!(
            out,
            "filesystem: PROBLEM: the data directory {} did not answer within {} s",
            data.display(),
            CALL_LIMIT.as_secs()
        );
        return;
    };
    let _ = writeln!(
        out,
        "filesystem: data directory {} on {}",
        data.display(),
        seen.data.as_ref().map_or_else(
            || "a file system the mount table does not name".to_owned(),
            crate::mounts::MountFacts::described
        )
    );
    let other = rows.and_then(|rows| {
        rows.iter()
            .map(|(member, _)| member)
            .find(|member| !member.state.is_ended() && member.name != name)
            .map(|member| member.name.as_str())
    });
    for finding in filesystem(layout, &seen, other, sockets_at) {
        match (finding.outcome, sqlite) {
            (FilesystemOutcome::Refused, false) => {
                *problems += 1;
                let _ = writeln!(
                    out,
                    "  PROBLEM ({}): {}. A Hub started here is refused with node.filesystem",
                    finding.check, finding.text
                );
            }
            (FilesystemOutcome::Refused, true) => {
                let _ = writeln!(
                    out,
                    "  warning ({}): {}. A node of a cluster is refused for this",
                    finding.check, finding.text
                );
            }
            (FilesystemOutcome::Warned, _) => {
                let _ = writeln!(out, "  warning ({}): {}", finding.check, finding.text);
            }
        }
    }
    // The Hub's own SQLite database on a network mount (C76).
    if let DbRead::Sqlite(path) = db {
        let facts = {
            let path = path.clone();
            shared::once(move || crate::mounts::of(&path))
                .await
                .ok()
                .flatten()
        };
        match shared::sqlite_mount(path, facts.as_ref()) {
            SqliteMount::Good => {}
            SqliteMount::Warned(text) => {
                *problems += 1;
                let _ = writeln!(out, "  PROBLEM: {text}. The Hub warns at each start");
            }
            SqliteMount::Refused(text) => {
                *problems += 1;
                let _ = writeln!(
                    out,
                    "  PROBLEM: {text}. The Hub refuses to start \
                     (storage.database_unsupported)"
                );
            }
        }
    }
    // Root is root: the helper's trial. Without a helper backend it is
    // left out (C117(8)).
    match shared::root_trial(&shared::Layer::from_env(), helper).await {
        shared::Trial::Passed => {
            let _ = writeln!(
                out,
                "  root is root: the helper made a directory, gave it to a space's user and \
                 to an id without an account, wrote inside, took it back, and put a tree and \
                 a file in place"
            );
        }
        shared::Trial::Failed(finding) => {
            *problems += 1;
            let _ = writeln!(out, "  PROBLEM ({}): {}", finding.check, finding.text);
        }
        shared::Trial::NotTried(why) => {
            let _ = writeln!(out, "  root is root: not tried: {why}");
        }
    }
    // A file can be written and synced.
    let is_dir = {
        let data = data.clone();
        shared::once(move || data.is_dir()).await.unwrap_or(false)
    };
    if is_dir {
        let tried = {
            let data = data.clone();
            shared::once(move || shared::write_and_sync_trial(&data)).await
        };
        match tried {
            Ok(Ok(())) => {
                let _ = writeln!(out, "  write and sync: a file was written and synced");
            }
            Ok(Err(e)) => {
                *problems += 1;
                let _ = writeln!(
                    out,
                    "  PROBLEM (write and sync): a file could not be written and synced in \
                     {}: {e}",
                    data.display()
                );
            }
            Err(_) => {
                *problems += 1;
                let _ = writeln!(
                    out,
                    "  PROBLEM (write and sync): the data directory did not answer within {} s",
                    CALL_LIMIT.as_secs()
                );
            }
        }
    }
    // The files of the active members: this host sees the directory
    // they see when each file holds the value of its row (C68). Whether
    // they see this host's directory now, only a start shows (C104).
    for (member, _) in rows.unwrap_or_default() {
        if member.state != openseat_store::model::MemberState::Active {
            continue;
        }
        let read = {
            let (layout, id) = (layout.clone(), member.id.as_str().to_owned());
            shared::once(move || shared::read_member_file(&layout, &id)).await
        };
        match read {
            Ok(Ok(content)) if content.trim_end() == member.proof => {
                let _ = writeln!(
                    out,
                    "  member's file of `{}`: read here, and equal to its row",
                    member.name
                );
            }
            Ok(found) => {
                *problems += 1;
                let _ = writeln!(
                    out,
                    "  PROBLEM (member's file): the file members/{} of the active node `{}` {}: \
                     this host's data directory is not the directory that node uses. A Hub \
                     started here is refused with node.filesystem",
                    member.id.as_str(),
                    member.name,
                    match found {
                        Ok(_) => "has other content than its row".to_owned(),
                        Err(e) => format!("cannot be read ({e})"),
                    }
                );
            }
            Err(_) => {
                *problems += 1;
                let _ = writeln!(
                    out,
                    "  PROBLEM (member's file): the data directory did not answer within {} s",
                    CALL_LIMIT.as_secs()
                );
            }
        }
    }
}

/// A Hub pod on SQLite (stage 6, C33 (e)): whether one pod alone can
/// mount its database file. The risk is named whether or not the
/// configuration accepts it.
async fn check_one_pod(out: &mut String, config: &HubConfig, db: &DbRead, problems: &mut u32) {
    use crate::shared::{self, OnePodAccess};
    let DbRead::Sqlite(path) = db else {
        return;
    };
    // Two more tries, not the start's 30 seconds.
    let waits = [
        std::time::Duration::from_secs(1),
        std::time::Duration::from_secs(2),
    ];
    // A Hub outside the cluster is no pod (C89).
    let Some(access) = shared::one_pod_access(config.kubernetes_outside(), path, &waits).await
    else {
        return;
    };
    match shared::one_pod_rule(&access, config.kubernetes.accept_shared_volume_risk) {
        OnePodAccess::Good(what) => {
            let _ = writeln!(out, "  one pod's database: {what}");
        }
        OnePodAccess::Accepted(text) => {
            let _ = writeln!(out, "  warning: {text}. The Hub warns at each start");
        }
        OnePodAccess::Refused(text) => {
            *problems += 1;
            let _ = writeln!(out, "  PROBLEM: {text}. The Hub refuses to start");
        }
    }
}

/// Where the NFS client of this host says whether it takes a lost lock
/// back after the server's lease ran out (C89).
pub const RECOVER_LOST_LOCKS: &str = "/sys/module/nfs/parameters/recover_lost_locks";

/// The `hub.lock` lines (stage 6, piece 6.4-D; C88, C89, C97), for a Hub
/// with a `kubernetes` backend: how it takes the lock; and outside the
/// cluster, the Hub's own mount of the data directory, the client's
/// `recover_lost_locks`, and what `check` cannot see. Reads only: the
/// lock itself is not taken (C112).
fn check_hub_lock(out: &mut String, config: &HubConfig, problems: &mut u32) {
    if !openseat_exec::kinds::entries(config)
        .into_iter()
        .any(openseat_exec::kinds::runs_elsewhere)
    {
        return;
    }
    let layout = config::layout(config);
    let outside = config.kubernetes_outside();
    let (scope, mode) = crate::hub_lock::scope_for(outside, &config.database, "");
    let _ = writeln!(
        out,
        "  hub.lock: {} on the shared volume, taken {} by the Hub at its start and \
         confirmed every 5 s; changes to the installation wait for it (C89)",
        scope.file(layout.data_dir()).display(),
        mode.as_str()
    );
    if let crate::hub_lock::Scope::Copy(_) = &scope {
        let _ = writeln!(
            out,
            "  the Hubs that name the database as this one does ({} port {}, `{}`, schema `{}`) \
             and reach the same server (its `system_identifier`, which a restore under the same \
             name does not keep) are the members of one copy of the state: they share that file, \
             and `{}` records the copy's id. A Hub that names the database otherwise, one on \
             SQLite, a member inside the cluster and a Hub on a restored copy are refused while \
             a member of this copy runs; so are this copy's members while one of those runs. \
             Each Hub takes `{}` while it starts (6.4-J, C96)",
            config.database.host.as_deref().unwrap_or("?"),
            config.database.port,
            config.database.name,
            config.database.schema,
            layout
                .data_dir()
                .join(crate::hub_lock::COPY_RECORD_NAME)
                .display(),
            layout
                .data_dir()
                .join(crate::hub_lock::ADMIT_NAME)
                .display(),
        );
    }
    if !outside {
        return;
    }
    let data = layout.data_dir().to_owned();
    let lines = outside_mount_lines(&data, crate::mounts::of(&data).as_ref());
    let recover = std::fs::read_to_string(RECOVER_LOST_LOCKS).map_err(|e| e.to_string());
    let (line, problem) = recover_lost_locks_line(recover);
    for (text, problem) in lines
        .iter()
        .map(|(t, p)| (t.as_str(), *p))
        .chain([(line.as_str(), problem)])
    {
        let _ = writeln!(out, "  {text}");
        *problems += u32::from(problem);
    }
    for text in NOT_VERIFIED_OUTSIDE {
        let _ = writeln!(out, "  {text}");
    }
}

/// What `check` says of a Hub outside the cluster each time, since it
/// cannot see it (C89, C97).
pub const NOT_VERIFIED_OUTSIDE: [&str; 2] = [
    "not verified: the NFS server's lease time, which this host cannot read. It must be at \
     least 90 s (on a Linux server, `/proc/fs/nfsd/nfsv4leasetime`), so that the lease \
     outlasts the 20 s after a confirmation in which this Hub still begins things; a request \
     already sent when the host is cut off is closed only by fencing the host (C89, C97)",
    "not verified: that no other host runs a Hub with a copy of this state. Before a Hub \
     starts on another host with a copy of the state, the first is stopped or fenced: powered \
     off, its export entry removed, or its token revoked (C97)",
];

/// The client's `recover_lost_locks` (C89): `0` (or `N`) passes, anything
/// else is a problem, and a value that cannot be read is one too. The
/// second value says whether it is a problem.
pub fn recover_lost_locks_line(read: Result<String, String>) -> (String, bool) {
    match read.as_deref().map(str::trim) {
        Ok("0" | "N") => (
            "recover_lost_locks: 0 (the NFS client never takes a lost lock \
             back)"
                .to_owned(),
            false,
        ),
        Ok(value) => (
            format!(
                "PROBLEM: recover_lost_locks is {value}: the NFS client of this host takes a \
                 lost lock back after the server's lease ran out, behind the Hub's back, while \
                 another Hub may have held it. Set the `nfs` module's parameter to 0 \
                 (`options nfs recover_lost_locks=0`, the default) (C89)"
            ),
            true,
        ),
        Err(why) => (
            format!(
                "PROBLEM: recover_lost_locks cannot be read from {RECOVER_LOST_LOCKS} ({why}): \
                 the `nfs` module is not loaded, so the data directory is no NFS mount, or the \
                 parameter is not shown; it must be 0 (C89)"
            ),
            true,
        ),
    }
}

/// The Hub's own mount of the data directory outside the cluster (C88):
/// NFS 4.2 with `hard`, `nosuid` and `nodev` and no local locks, each
/// fault named; and its `sec=`, shown, with the warning of `sys`. Each
/// line with whether it is a problem.
pub fn outside_mount_lines(
    data: &Path,
    facts: Option<&crate::mounts::MountFacts>,
) -> Vec<(String, bool)> {
    use crate::mounts::Kind;
    let Some(facts) = facts else {
        return vec![(
            format!(
                "PROBLEM: the mount of the data directory {} cannot be read from the mount \
                 table: a Hub outside the cluster mounts the content volume's NFS export there \
                 (C88)",
                data.display()
            ),
            true,
        )];
    };
    let mut lines = Vec::new();
    let at = facts.described();
    if facts.kind != Kind::Nfs {
        lines.push((
            format!(
                "PROBLEM: the data directory is on {at}, not on an NFS mount: a Hub outside the \
                 cluster mounts the same NFS export as the content volume, at the same path \
                 (C88)"
            ),
            true,
        ));
        return lines;
    }
    let version = facts
        .option_value("vers")
        .or_else(|| facts.option_value("nfsvers"))
        .unwrap_or("");
    let mut faults = Vec::new();
    if version != "4.2" {
        faults.push(format!(
            "`vers={}` where `vers=4.2` is required",
            if version.is_empty() { "?" } else { version }
        ));
    }
    if !facts.has_option("hard") || facts.has_option("soft") || facts.has_option("softerr") {
        faults.push("not `hard`: a request that times out fails a write half done".to_owned());
    }
    for option in ["nosuid", "nodev"] {
        if !facts.has_option(option) {
            faults.push(format!("without `{option}`"));
        }
    }
    if let Some(option) = facts.keeps_locks_locally() {
        faults.push(format!(
            "`{option}`: locks kept on this host alone, so `hub.lock` would fence nothing"
        ));
    }
    // C89: `hub.lock` is the file at the root of the data directory; it
    // fences only if the Hub inside the cluster and this Hub reach the same
    // file, which is so when this host mounts the same export root that the
    // content volume mounts.
    let export = match (&facts.source, &facts.root) {
        (Some(source), Some(root)) if root != "/" => {
            format!("`{source}` (the part `{root}` of its file system)")
        }
        (Some(source), _) => format!("`{source}`"),
        _ => "(not shown by the mount table)".to_owned(),
    };
    lines.push((
        format!(
            "the data directory is on the export {export}, mounted at {}. The content \
             volume's own export root must be the same: the Hub outside mounts the root the \
             content PVC mounts, so that hub.lock is the same file for both (C89)",
            facts.point.display()
        ),
        false,
    ));
    if facts.point != data {
        lines.push((
            format!(
                "warning: the data directory {} is not the root of its mount ({}): hub.lock \
                 is at {}, which must be the file the content volume's root holds as \
                 hub.lock (C89)",
                data.display(),
                facts.point.display(),
                data.join(crate::hub_lock::LOCK_NAME).display()
            ),
            false,
        ));
    }
    if faults.is_empty() {
        lines.push((
            format!("the Hub's mount: {at}, vers=4.2, hard, nosuid, nodev, locks on the server"),
            false,
        ));
    } else {
        for fault in faults {
            lines.push((
                format!("PROBLEM: the Hub's mount ({at}): {fault} (C88)"),
                true,
            ));
        }
    }
    match facts.option_value("sec") {
        Some("sys") | None => lines.push((
            format!(
                "warning: sec={}: with AUTH_SYS root on this host can read and write every \
                 space's files, whatever the export squashes; the host is as trusted as a node. \
                 Where the network to the server is not the operator's own, mount with \
                 `sec=krb5i` or `sec=krb5p`, or through a tunnel (C88)",
                facts.option_value("sec").unwrap_or("sys (not shown)")
            ),
            false,
        )),
        Some(sec) => lines.push((format!("the Hub's mount: sec={sec}"), false)),
    }
    lines
}

/// The `node:` lines: the name, the runtime directory and its lock, and
/// on PostgreSQL the members and this host's clock beside the
/// database's; then the `filesystem:` lines. Reads only, but for the
/// trial file of `filesystem:`; `check` takes no lock (C112).
async fn check_node(out: &mut String, config: &HubConfig, db: &DbRead, problems: &mut u32) {
    use crate::membership;
    let layout = config::layout(config);
    let name = match membership::node_name(config) {
        Ok(name) => name,
        Err(why) => {
            let _ = writeln!(out, "node: PROBLEM: {why}");
            *problems += 1;
            return;
        }
    };
    let _ = writeln!(out, "node: `{name}`");
    if let Some(text) = namespace_line(config) {
        let _ = writeln!(out, "  {text}");
    }
    let run = layout.lock_dir();
    let shared = matches!(db, DbRead::Postgres(_));
    let _ = writeln!(out, "  runtime directory: {}", run.display());
    match run_dir_finding(&layout, memory_backed(run), shared) {
        RunDirFinding::Good => {}
        RunDirFinding::Warning(text) => {
            let _ = writeln!(out, "  warning: {text}");
        }
        RunDirFinding::Problem(text) => {
            *problems += 1;
            let _ = writeln!(out, "  PROBLEM: {text}");
        }
    }
    // The unit's own runtime directory: not one that `node.runtime_dir`
    // names, which the service manager does not make or remove.
    if config.node.runtime_dir.is_none()
        && !run.starts_with(layout.data_dir())
        && let Ok(shown) = tokio::process::Command::new("systemctl")
            .args([
                "show",
                "--property=RuntimeDirectoryPreserve",
                "--value",
                "openseat-hub.service",
            ])
            .stdin(std::process::Stdio::null())
            .output()
            .await
        && shown.status.success()
        && let Some(text) = unit_removes_run_dir(&String::from_utf8_lossy(&shown.stdout))
    {
        let _ = writeln!(out, "  warning: {text}");
    }
    if let Some(text) = crate::membership::suspended_warning() {
        let _ = writeln!(out, "  warning: {text}");
    }
    // Who noted itself in the lock file. The file is read, not locked.
    let lives = |pid: u32| Path::new(&format!("/proc/{pid}")).exists();
    let holder = membership::lock_holder(&layout.member_lock());
    let held_by = match &holder {
        Some((_, Some(pid))) if lives(*pid) => Some(*pid),
        _ => None,
    };
    match (&holder, held_by) {
        (None, _) => {
            let _ = writeln!(
                out,
                "  lock: no Hub has started with this runtime directory yet"
            );
        }
        (Some(_), Some(pid)) => {
            let _ = writeln!(out, "  lock: last taken by the process {pid}, which lives");
        }
        (Some((_, pid)), None) => {
            let _ = writeln!(
                out,
                "  lock: last taken by {}, which is not seen here",
                pid.map_or_else(
                    || "a process".to_owned(),
                    |pid| format!("the process {pid}")
                )
            );
        }
    }
    check_one_pod(out, config, db, problems).await;
    check_hub_lock(out, config, problems);
    let Ok(store) = db.store() else {
        check_filesystem(out, &layout, db, None, &name, config, problems).await;
        return;
    };
    use openseat_store::repo::MemberRepo;
    let (Ok(rows), Ok(now)) = (store.members().await, store.database_now().await) else {
        let _ = writeln!(
            out,
            "  members: none stored: the database is of an earlier release, or cannot be read"
        );
        check_filesystem(out, &layout, db, None, &name, config, problems).await;
        return;
    };
    let local = crate::state::now_ms();
    let apart = (local - now).abs();
    let _ = writeln!(
        out,
        "  clock: this host is {} ms {} the database",
        apart,
        if local >= now { "ahead of" } else { "behind" }
    );
    if apart > 5_000 {
        let _ = writeln!(
            out,
            "  warning: the clocks of this host and of the database are {} s apart. The \
             cluster's waits are measured by the database's clock, so nothing goes wrong, but \
             times in logs will not agree. Run a time service on both",
            apart / 1000
        );
    }
    let live: Vec<_> = rows
        .iter()
        .filter(|(member, _)| !member.state.is_ended())
        .collect();
    if live.is_empty() {
        let _ = writeln!(out, "  members: none that is not ended");
    }
    for (member, beat) in &live {
        let _ = writeln!(
            out,
            "  member `{}` ({}): {}, process {}, release {}{}",
            member.name,
            member.id.as_str(),
            member.state.as_str(),
            member.host.pid,
            member.release.text,
            beat.as_ref().map_or_else(String::new, |beat| format!(
                ", heartbeat {} s ago",
                (now - beat.beat_at).max(0) / 1000
            ))
        );
    }
    // Whether a Hub started here now could join.
    let same_name = live.iter().any(|(member, _)| member.name == name);
    let answer = if held_by.is_some() {
        "no: a Hub runs with this runtime directory; a second one is refused with \
         node.name_taken"
            .to_owned()
    } else if same_name {
        format!(
            "yes, if the member `{name}` above is an earlier Hub of this host: the start takes \
             over from it. If it is a Hub on another host, the start waits for its heartbeat to \
             stop and is refused with node.name_taken while it lives"
        )
    } else {
        "yes".to_owned()
    };
    let _ = writeln!(out, "  a Hub started here now could join: {answer}");
    // The likeness of the nodes is a matter of a cluster: an
    // installation on SQLite has one node.
    if shared {
        check_likeness(out, config, &rows, problems).await;
        if live.len() > 1 {
            use openseat_store::repo::SpaceRepo;
            if let Ok(spaces) = store.list_spaces().await {
                let pairs: Vec<_> = spaces
                    .iter()
                    .map(|s| (s.name.to_string(), s.settings.capacity.nodes))
                    .collect();
                check_one_node_spaces(out, config, &pairs);
            }
        }
    }
    check_filesystem(out, &layout, db, Some(&rows), &name, config, problems).await;
}

/// Traefik's cookie as the Hub computes it (piece 6.3-C, C63): for each
/// active replica, a request through the ingress with the value computed
/// for it must reach it. Only with `cluster.balancer_cookie_value =
/// "traefik"`; it needs the database and the cluster's API, so it is run
/// in a Hub pod. A replica the cookie does not reach is a problem: the
/// Hub would send browsers where Traefik does not.
async fn check_traefik_cookie(
    out: &mut String,
    config: &HubConfig,
    db: &DbRead,
    problems: &mut u32,
) {
    use openseat_types::config::BalancerCookieValue;
    if config.cluster.balancer_cookie_value != BalancerCookieValue::Traefik {
        return;
    }
    let Some(cookie) = config.cluster.balancer_cookie.as_deref() else {
        return;
    };
    let _ = writeln!(
        out,
        "ingress: Traefik's cookie `{cookie}`, computed by the Hub for each replica \
         (cluster.balancer_cookie_value = \"traefik\")"
    );
    let store = match db.store() {
        Ok(store) => store.clone(),
        Err(why) => {
            *problems += 1;
            let _ = writeln!(out, "  PROBLEM: the replicas could not be read: {why}");
            return;
        }
    };
    let pods = match openseat_exec::remote::succession::KubeHubPods::addresses(
        config.kubernetes_outside(),
    ) {
        Ok(pods) => pods,
        Err(why) => {
            *problems += 1;
            let _ = writeln!(
                out,
                "  PROBLEM: {why}, so no replica's address can be read: the value is for Hub \
                 pods, and `check` of a Hub in the cluster runs in a Hub pod"
            );
            return;
        }
    };
    let replicas = std::sync::Arc::new(crate::sticky::StoreReplicas {
        store,
        pods: Some(pods),
    });
    let ingress = crate::sticky::HttpIngress::new(config::hub_origin(config));
    let (lines, found) =
        crate::sticky::check_lines(replicas, config.server.listen.port(), &ingress, cookie).await;
    for line in lines {
        let _ = writeln!(out, "  {line}");
    }
    *problems += found;
}

/// The spaces that are on one node: by their own `capacity.nodes`, or, for
/// a space that sets none, by the installation's default
/// `defaults.capacity.nodes` (C157). Sorted.
fn one_node_spaces(
    default: openseat_types::settings::Nodes,
    spaces: &[(String, Option<openseat_types::settings::Nodes>)],
) -> Vec<String> {
    use openseat_types::settings::Nodes;
    let mut names: Vec<String> = spaces
        .iter()
        .filter(|(_, nodes)| nodes.unwrap_or(default) == Nodes::One)
        .map(|(name, _)| name.clone())
        .collect();
    names.sort();
    names
}

/// A space on one node cannot be sent to its holder by a path-addressed
/// address: only the subdomain mode lets the Hub redirect a browser
/// there (§5, piece 5.2c3). Says which spaces are such, in a mode that
/// is not `subdomain`.
fn one_node_path_spaces(
    mode: openseat_types::api::meta::ContentMode,
    default: openseat_types::settings::Nodes,
    spaces: &[(String, Option<openseat_types::settings::Nodes>)],
) -> Vec<String> {
    if mode == openseat_types::api::meta::ContentMode::Subdomain {
        return Vec::new();
    }
    one_node_spaces(default, spaces)
}

/// The warning of C162(3): a cluster with a space on one node, which is
/// not supported behind AWS Elastic Load Balancing or Traefik. Their
/// cookie keeps a browser on a node and the Hub cannot move it, so such a
/// space is reached through its holder's address only. `None` when no
/// space is on one node and the default is not `"one"`.
fn balancer_warning(
    default: openseat_types::settings::Nodes,
    spaces: &[(String, Option<openseat_types::settings::Nodes>)],
    balancer_cookie: Option<&str>,
    traefik: bool,
) -> Option<String> {
    let names = one_node_spaces(default, spaces);
    let default_one = default == openseat_types::settings::Nodes::One;
    if names.is_empty() && !default_one {
        return None;
    }
    let mut what = Vec::new();
    if !names.is_empty() {
        what.push(format!(
            "the spaces {} are set to run on one node (`capacity.nodes = \"one\"`)",
            names
                .iter()
                .map(|n| format!("`{n}`"))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    if default_one {
        what.push(
            "`defaults.capacity.nodes` is `\"one\"`, which every space that sets nothing takes"
                .to_owned(),
        );
    }
    let support = match balancer_cookie {
        // Behind Traefik on a cluster the Hub computes Traefik's value for
        // the holder's replica (piece 6.3-C, C63).
        Some(cookie) if traefik => format!(
            "Such spaces are supported behind Traefik, whose cookie `{cookie}` the Hub computes \
             for the holder's replica once a request through the ingress showed that the value \
             reaches it (the `ingress:` lines); behind AWS Elastic Load Balancing they are not \
             supported"
        ),
        Some(cookie) => format!(
            "Such spaces are supported only behind a balancer that routes by the cookie \
             `{cookie}` (`cluster.balancer_cookie`), which the Hub sets; behind AWS Elastic Load \
             Balancing or Traefik, whose cookie the Hub cannot set, they are not supported"
        ),
        None => "Such spaces are not supported behind AWS Elastic Load Balancing or Traefik: \
                 their cookie keeps a browser on one node, and the Hub cannot move it to the \
                 space's holder"
            .to_owned(),
    };
    Some(format!(
        "warning: {}, and several nodes are members. {support}. Interactive content runs on \
         any node, and work that must happen once for the whole cluster belongs in a scheduled \
         job; see \"Sticky sessions and scheduled jobs\" in docs/cluster.md",
        what.join("; ")
    ))
}

fn check_one_node_spaces(
    out: &mut String,
    config: &HubConfig,
    spaces: &[(String, Option<openseat_types::settings::Nodes>)],
) {
    if let Some(text) = balancer_warning(
        config.defaults.capacity.nodes,
        spaces,
        config.cluster.balancer_cookie.as_deref(),
        config.cluster.balancer_cookie_value
            == openseat_types::config::BalancerCookieValue::Traefik,
    ) {
        let _ = writeln!(out, "  {text}");
    }
    let names = one_node_path_spaces(config.content.mode, config.defaults.capacity.nodes, spaces);
    if names.is_empty() {
        return;
    }
    let _ = writeln!(
        out,
        "  warning: the spaces {} are set to run on one node, and content is addressed by \
         path (`content.mode` is not `subdomain`) with several nodes as members. A browser \
         that reaches a node that does not hold such a space is told so (503) and not sent \
         to the holder. Use the subdomain mode, or run one node",
        names
            .iter()
            .map(|n| format!("`{n}`"))
            .collect::<Vec<_>>()
            .join(", ")
    );
}

/// The likeness of the nodes (§6, piece 5.2b3; C136(3)): the member
/// whose values are the cluster's is the active member that has been one
/// longest among those that record fingerprints. Every other member is
/// compared with it, and this host's own configuration is compared with
/// it too. A member that records no fingerprints is said not to be
/// compared. `check` creates nothing: it reads the keys and makes none.
/// A Hub that starts is not the same: it reads the keys with
/// `load_or_create`, which makes them where they are absent, so the first
/// start of a host without keys records the fingerprints of keys it has
/// just made, and `check` on that host says that it cannot read them
/// (C142(4)).
async fn check_likeness(
    out: &mut String,
    config: &HubConfig,
    rows: &[(
        openseat_store::model::Member,
        Option<openseat_store::model::Beat>,
    )],
    problems: &mut u32,
) {
    let Some(other) = crate::membership::reference_of(rows, None) else {
        let _ = writeln!(
            out,
            "  likeness: no active member records fingerprints: this node's values are the \
             cluster's"
        );
        return;
    };
    let (fingerprints, name) = (other.fingerprints.clone(), other.name.clone());
    let _ = writeln!(
        out,
        "  likeness: the node `{name}` is what every other node must match"
    );
    for (member, _) in rows {
        if member.id == other.id || member.state.is_ended() {
            continue;
        }
        if member.fingerprints.is_empty() {
            let _ = writeln!(
                out,
                "  warning: the member `{}` records no fingerprints (a release before this \
                 piece): it is not compared",
                member.name
            );
            continue;
        }
        for difference in crate::likeness::differences(&member.fingerprints, &fingerprints) {
            if difference.enforced {
                *problems += 1;
                let _ = writeln!(
                    out,
                    "  PROBLEM ({}): the member `{}` differs from the node `{name}`'s in this \
                     item. Every node of a cluster must have the same. A Hub with it stays \
                     `joining` and is refused with node.mismatch",
                    difference.item, member.name
                );
            } else {
                let _ = writeln!(
                    out,
                    "  warning ({}): the member `{}` differs from the node `{name}`'s in this \
                     item",
                    difference.item, member.name
                );
            }
        }
    }
    // This host's own configuration, as a Hub started here would have
    // it.
    match own_fingerprints(config).await {
        Ok(ours) => {
            for difference in crate::likeness::differences(&ours, &fingerprints) {
                if difference.enforced {
                    *problems += 1;
                    let _ = writeln!(
                        out,
                        "  PROBLEM ({}): this host's configuration differs from the node \
                         `{name}`'s in this item. Every node of a cluster must have the same. \
                         A Hub started here stays `joining` and is refused with node.mismatch",
                        difference.item
                    );
                } else {
                    let _ = writeln!(
                        out,
                        "  warning ({}): this host's configuration differs from the node \
                         `{name}`'s in this item",
                        difference.item
                    );
                }
            }
        }
        Err(why) => {
            let _ = writeln!(
                out,
                "  warning: the likeness of this host is not read: {why}"
            );
        }
    }
}

/// The fingerprints of this host's own configuration, for the likeness
/// of §6. `check` reads the keys and makes none; a Hub that starts
/// makes them where they are absent.
async fn own_fingerprints(
    config: &HubConfig,
) -> Result<std::collections::BTreeMap<String, String>, String> {
    let config = config.clone();
    crate::shared::once(
        move || -> Result<std::collections::BTreeMap<String, String>, String> {
            let keys = openseat_secrets::Keys::load(&config.server.keys_dir)
                .map_err(|e| format!("the keys cannot be read: {e}"))?;
            let mount = crate::mounts::of(&config.server.data_dir);
            Ok(crate::likeness::fingerprints(
                &config,
                &keys,
                mount.as_ref(),
                &crate::api::admin::platform_text(),
            ))
        },
    )
    .await
    .map_err(|_| "the keys directory and the data directory did not answer".to_owned())?
}

/// [`report_with`], with the backends found missing `distinct_identity`.
async fn report_and_identity(
    config: &HubConfig,
    made: &[startup::Made],
    again: bool,
    unexamined: Option<&str>,
) -> (String, bool, Vec<String>) {
    let mut out = String::new();
    let mut problems = 0u32;
    // Each backend establishes its protections as its kind does: on the
    // systemd backend the helper now attempts each forbidden action in
    // probe units; nothing is taken from a setting.
    let mut established: Vec<(&BackendConfig, Capabilities, Probed)> = Vec::new();
    // What each kind says of its own beside its protections (6.1-F).
    let mut said: Vec<openseat_exec::backend::KindReport> = Vec::new();
    let mut images: Vec<(String, Result<Vec<openseat_exec::FoundImage>, String>)> = Vec::new();
    let mut unreadable: Vec<(String, Vec<String>)> = Vec::new();
    // What C50's start refusal looks at: the declarations before anything
    // is established.
    let declared_unprotected: Vec<String> = made
        .iter()
        .filter(|(_, backend)| backend.capabilities().unprotected())
        .map(|(entry, _)| entry.name.clone())
        .collect();
    // C83: a kind may take what the running Hub recorded, unless
    // `--again` asks for every probe.
    // Only the database the configuration names (C132(4)): on PostgreSQL
    // nothing is taken here, and every kind probes.
    let sqlite = config.database.kind == openseat_types::config::DatabaseKind::Sqlite;
    let records = if again || !sqlite {
        Vec::new()
    } else {
        openseat_store::sqlite::SqliteStore::read_safeguard_facts(
            &config::layout(config).database(),
        )
        .await
        .map(|facts| facts.checks)
        .unwrap_or_default()
    };
    for (entry, backend) in made {
        // A backend of pods is always probed, with or without `--again`:
        // the key of its record leaves out what the network plug-in
        // does, the export, the mount options and the profile on the
        // nodes, so a record could hide a protection that has gone
        // since. No record is looked for.
        let always = openseat_exec::kinds::runs_elsewhere(entry);
        let last = records
            .iter()
            .filter(|_| !always)
            .find(|check| check.backend == entry.name && check.kind == entry.kind.as_str())
            .and_then(|check| {
                let (capabilities, _) = crate::safeguards::read_record(check).ok()?;
                Some(openseat_exec::LastEstablished {
                    hub_version: check.hub_version.clone(),
                    kind_version: check.kind_version.clone(),
                    capabilities,
                })
            });
        let needed = backend.establish_needed(last).await;
        if always {
            let _ = writeln!(
                out,
                "backend `{}`: probed now, with dry runs and probe pods: `check` takes no \
                 record of the Hub for a backend of this kind, with or without `--again`; it \
                 stores nothing, and the Hub keeps its own record",
                entry.name
            );
        } else if !needed {
            let _ = writeln!(
                out,
                "backend `{}`: the protections the Hub recorded for this Hub and runtime are \
                 taken; `openseat-hub check --again` probes each again",
                entry.name
            );
        } else if again {
            // C134(5): what `--again` does with what it found.
            let _ = writeln!(
                out,
                "backend `{}`: probed again; `check` stores nothing: the Hub keeps its own \
                 record until its next start probes (a start probes again whenever an answer \
                 was missing, refused or unknown, or anything the probes depend on changed)",
                entry.name
            );
        }
        let made_it = backend.establish().await;
        let probed = match &made_it {
            Err(e) => Some(Err(e.message.clone())),
            Ok(_) => backend.attempts().map(Ok),
        };
        // C138(6): each listed image resolved, and those not examined
        // self-tested under `check`'s own label; nothing is stored.
        // A kind whose platform is the image has images whether or not
        // one was given an id: an image that no check pod could examine
        // is a finding, not an absence.
        if made_it.is_ok()
            && (!backend.capabilities().platforms.is_empty()
                || openseat_exec::kinds::runs_elsewhere(entry))
        {
            images.push((
                entry.name.clone(),
                backend.images().await.map_err(|e| e.to_string()),
            ));
        }
        // C139(5): a note of the kind's own that cannot be read keeps its
        // run or build undecided; it is said here, with what to do.
        unreadable.push((entry.name.clone(), backend.unreadable_notes().await));
        let mut report = backend.check_report().await;
        if openseat_exec::kinds::runs_elsewhere(entry) {
            // The volume is the data directory: the Hub's own mount of it
            // and the mounts the probe pods reported, judged alike.
            let data_dir = config.server.data_dir.clone();
            let own = crate::mounts::of(&data_dir);
            // The Hub's own rules, read from this process: `check` runs
            // in the Hub's container.
            let own_rules = std::fs::read_to_string("/proc/self/status")
                .map_err(|e| format!("the Hub's own status could not be read: {e}"))
                .and_then(|status| crate::check_cluster::own_rules(&status));
            let lines = crate::check_cluster::volume_lines(
                &data_dir,
                own.as_ref(),
                &report.mounts,
                report.operator_volume.as_ref(),
                &own_rules,
            );
            crate::check_cluster::with_volume(&mut report, lines);
        }
        said.push(report);
        established.push((entry, backend.capabilities(), probed));
    }
    let all: Vec<Capabilities> = established
        .iter()
        .map(|(_, caps, _)| caps.clone())
        .collect();

    // The standing warning of a testing-only backend is the first line.
    for warning in warnings(config, &all) {
        let _ = writeln!(out, "warning: {warning}");
    }
    if let Some(warning) = outbound_proxy_warning(config) {
        let _ = writeln!(out, "warning: {warning}");
    }
    if let Some(warning) = notifications_proxy_warning(config) {
        let _ = writeln!(out, "warning: {warning}");
    }
    let _ = writeln!(out, "configuration: valid");
    let _ = writeln!(
        out,
        "  hub: {}   spaces: {}",
        config::hub_origin(config),
        config::deploy_config(config).address.url(
            "<space>",
            openseat_types::api::addresses::AddressKind::Generated
        )
    );

    let _ = writeln!(
        out,
        "  Posit Connect extension: {}",
        match (config.extensions.connect.enabled, config::HAS_CONNECT) {
            (true, true) => "on, under /__api__",
            (true, false) => "on, but not in this build",
            (false, true) => "off",
            (false, false) => "off, and not in this build",
        }
    );
    if let Some(problem) = config::extension_problem(config) {
        problems += 1;
        let _ = writeln!(out, "  PROBLEM: {problem}");
    }
    // What `startup::build` refuses, said here, so that `check` and a
    // start agree. The user ids and capabilities judged are those of the
    // process that runs `check`, so the line says whose they are.
    let privileges = startup::privileges();
    let uid = privileges.as_ref().map(|p| p.uids[1]).ok();
    if let Err(problem) = startup::refuse_testing_backend(config, privileges, startup::present) {
        problems += 1;
        let _ = writeln!(
            out,
            "  PROBLEM: a Hub started by the user running `check` ({}) refuses to start: \
             {problem} Run `check` as the user the Hub runs as.",
            uid.map_or_else(|| "user id unknown".to_owned(), |u| format!("user id {u}"))
        );
    }

    let _ = writeln!(out, "listener:");
    let listed = std::sync::Arc::new(crate::certs::Certificates::read(config));
    match listener::tls_config(config, &listed) {
        Ok(Some(_)) => {
            let _ = writeln!(out, "  TLS on {}: certificates read", config.server.listen);
        }
        Ok(None) => {
            let _ = writeln!(
                out,
                "  plain HTTP on {}: put a TLS-terminating reverse proxy in front",
                config.server.listen
            );
        }
        Err(e) => {
            problems += 1;
            let _ = writeln!(out, "  PROBLEM: {e}");
        }
    }
    let _ = writeln!(out, "  {}", trusted_proxies_line(config));
    // The Hub starts without a listed certificate it cannot use; only the
    // domains it covered are not served.
    for problem in &listed.problems {
        let _ = writeln!(out, "  warning: {problem}");
    }
    if !config.content.custom_domains.is_off() {
        let names = listed.names();
        let _ = writeln!(
            out,
            "  custom domains: {}",
            if config.content.tls_terminated_upstream {
                "TLS ends at the proxy in front; every attached domain is served".to_owned()
            } else if names.is_empty() {
                "no listed certificate covers any name; no domain is served".to_owned()
            } else {
                format!("certificates for {}", names.join(", "))
            }
        );
    }

    let _ = writeln!(out, "interpreters:");
    check_interpreters(
        &mut out,
        "python",
        &config.interpreters.python,
        &mut problems,
    )
    .await;
    check_interpreters(&mut out, "r", &config.interpreters.r, &mut problems).await;
    check_rust(&mut out, &config.interpreters.rust, &mut problems).await;
    check_cache(&mut out, config);
    let layout = config::layout(config);
    check_elixir(
        &mut out,
        &config.interpreters.elixir,
        &[
            layout.data_dir(),
            layout.run_dir(),
            &layout.volumes_dir(),
            &config.server.keys_dir,
        ],
        &mut problems,
    )
    .await;
    if !config.interpreters.elixir.is_empty() {
        check_elixir_programs(
            &mut out,
            Path::new(openseat_exec::env::MIX_PROGRAM),
            ELIXIR_FETCH_PATH,
            &mut problems,
        );
        // One helper serves every backend of the kind.
        let answered = made
            .iter()
            .zip(&established)
            .find(|((entry, _), (.., probed))| {
                openseat_exec::kinds::served_by_helper(entry.kind) && matches!(probed, Some(Ok(_)))
            });
        if let Some(((_, backend), _)) = answered {
            check_elixir_helper(&mut out, backend.as_ref(), &mut problems).await;
        }
    }
    check_repository_ports(&mut out, config, &mut problems);
    let _ = writeln!(out, "tools:");
    match tool_version(&config.tools.uv).await {
        Some(version) => {
            let _ = writeln!(
                out,
                "  uv: found at {} ({version})",
                config.tools.uv.display()
            );
        }
        None if config.interpreters.python.is_empty() => {
            let _ = writeln!(
                out,
                "  uv: not found; not needed without Python interpreters"
            );
        }
        None => {
            problems += 1;
            let _ = writeln!(
                out,
                "  uv: NOT FOUND: {} does not run; install uv there or set `tools.uv`",
                config.tools.uv.display()
            );
        }
    }

    check_tools(&mut out, config, &mut problems).await;
    check_elixir_tools(&mut out, &config.elixir.tools, &mut problems).await;

    if !config.interpreters.r.is_empty() {
        let _ = writeln!(out, "R packages:");
        for interpreter in &config.interpreters.r {
            let rscript = interpreter.path.with_file_name("Rscript");
            if !rscript.is_file() {
                problems += 1;
                let _ = writeln!(
                    out,
                    "  PROBLEM: {} is missing; the Hub runs `Rscript` from the directory \
                     of the `R` that [[interpreters.r]] lists",
                    rscript.display()
                );
            }
        }
        match r_repository_problem(config) {
            None => {
                let _ = writeln!(
                    out,
                    "  repository: {} (platform `{}`), renv {}",
                    config.repositories.r.as_deref().unwrap_or_default(),
                    config.repositories.r_platform,
                    config.tools.renv_version
                );
            }
            Some(problem) => {
                problems += 1;
                let _ = writeln!(out, "  PROBLEM: {problem}");
            }
        }
    }

    for ((entry, caps, probed), report) in established.iter().zip(&said) {
        protections_of(
            &mut out,
            entry,
            &config.required_protections(entry),
            caps,
            probed.as_ref(),
            report,
            &mut problems,
        );
        crate::check_cluster::write_report(&mut out, &entry.name, report, &mut problems);
    }

    // A backend whose instances are pods of a cluster is examined from
    // inside that cluster, with the Hub's database to read (6.1-F).
    // Where that cannot be, nothing of it was probed: the check is
    // incomplete, and says so as a problem.
    for entry in openseat_exec::kinds::entries(config) {
        if openseat_exec::kinds::runs_elsewhere(entry)
            && !made.iter().any(|(m, _)| m.name == entry.name)
        {
            problems += 1;
            let _ = writeln!(
                out,
                "backend `{}` ({:?}): NOT EXAMINED",
                entry.name, entry.kind
            );
            let _ = writeln!(
                out,
                "  PROBLEM: {}. Its admission rules, its protections, its images and its \
                 volume were not probed, and nothing is said of them",
                unexamined.unwrap_or("this backend was not made for the check")
            );
        }
    }

    for (name, found) in &images {
        images_of(&mut out, name, found, &mut problems);
    }

    for (name, notes) in &unreadable {
        for note in notes {
            problems += 1;
            let _ = writeln!(out, "  PROBLEM: backend `{name}`: {note}");
        }
    }

    let db = DbRead::open(&mut out, config, &mut problems).await;
    check_node(&mut out, config, &db, &mut problems).await;
    check_traefik_cookie(&mut out, config, &db, &mut problems).await;

    let identity_missing = check_safeguards(
        &mut out,
        config,
        &db,
        &established
            .iter()
            .map(|(entry, caps, _)| (entry.name.as_str(), caps))
            .collect::<Vec<_>>(),
        &declared_unprotected,
        &mut problems,
    )
    .await;

    check_content_types(&mut out, config, &Checker::of_this_program(), &mut problems).await;

    check_sign_in(&mut out, config, &db, &mut problems).await;
    check_group_roles(&mut out, config, &db, &mut problems).await;
    check_account_names(&mut out, &db).await;
    check_kept_names(&mut out, &db).await;
    check_galaxies_off(&mut out, config, &db, &mut problems).await;
    crate::check_volumes::check_volumes(
        &mut out,
        config,
        made,
        db.kept_volumes().await,
        &mut problems,
    )
    .await;
    check_uploaded_programs(&mut out, config, &db).await;
    check_environments(&mut out, config, &db, made, &mut problems).await;

    check_mail(&mut out, config, &db, &mut problems).await;
    check_notifications(&mut out, config);

    check_dashboard(&mut out, config, &db, &mut problems).await;

    db.close().await;

    let ok = problems == 0;
    let _ = writeln!(
        out,
        "{}",
        if ok {
            "result: ready".to_owned()
        } else {
            format!("result: {problems} problem(s) to fix")
        }
    );
    (out, ok, identity_missing)
}

/// An image's id as `check` prints it: enough of it to tell two images
/// apart. The first twelve characters of the digest itself, after the
/// name of its algorithm where the id has one (`sha256:`), which every
/// id of a cluster shares.
pub fn short_id(id: &str) -> String {
    let cut = |text: &str| text.chars().take(12).collect::<String>();
    match id.split_once(':') {
        Some((algorithm, digest)) => format!("{algorithm}:{}", cut(digest)),
        None => cut(id),
    }
}

/// The images of a backend whose kind has them (C138(6)): each entry's id,
/// platform and verdict, what its configuration now says otherwise than the
/// record of its id, and as a problem each one a deployment cannot use.
fn images_of(
    out: &mut String,
    backend: &str,
    found: &Result<Vec<openseat_exec::FoundImage>, String>,
    problems: &mut u32,
) {
    use openseat_types::api::images::ImageState;
    let _ = writeln!(out, "images of backend `{backend}`:");
    let found = match found {
        Ok(found) => found,
        Err(why) => {
            *problems += 1;
            let _ = writeln!(out, "  PROBLEM: the images cannot be examined: {why}");
            return;
        }
    };
    for image in found {
        let id = image
            .id
            .as_deref()
            .map_or_else(|| "no id".to_owned(), |id| format!("id {}", short_id(id)));
        match (&image.state, &image.platform) {
            (ImageState::Usable, Some(p)) => {
                let _ = writeln!(
                    out,
                    "  {} ({}): usable, {id}, {} {} {}",
                    image.name, image.reference, p.os, p.os_version, p.arch
                );
            }
            _ => {
                *problems += 1;
                let _ = writeln!(
                    out,
                    "  PROBLEM: {} ({}): {}{id}: {}",
                    image.name,
                    image.reference,
                    if image.undecided {
                        "not decided, "
                    } else if image.id.is_none() {
                        "missing, "
                    } else {
                        "unusable, "
                    },
                    image.reason.as_deref().unwrap_or("no reason given")
                );
            }
        }
        for problem in &image.problems {
            *problems += 1;
            let _ = writeln!(out, "    PROBLEM: {problem}");
        }
        for note in &image.notes {
            let _ = writeln!(out, "    note: {note}");
        }
    }
}

/// The safeguards of stage 4 (C25, C50): for each backend whether it is
/// unprotected and when the running Hub last recorded what it
/// established, and the start refusal over what the database holds or the
/// configuration names, as a start would make it. The database is read
/// read-only, also while a Hub runs on it.
async fn check_safeguards(
    out: &mut String,
    config: &HubConfig,
    db: &DbRead,
    established: &[(&str, &Capabilities)],
    declared_unprotected: &[String],
    problems: &mut u32,
) -> Vec<String> {
    let mut identity_missing = Vec::new();
    let _ = writeln!(out, "safeguards:");
    let facts = db.safeguard_facts().await;
    if let Err(e) = &facts {
        let _ = writeln!(
            out,
            "  {} cannot be read ({e}): what it holds is not checked",
            db.name()
        );
    }
    let unreadable = facts.as_ref().err().map(ToString::to_string);
    let facts = facts.unwrap_or_default();
    let exposure = crate::safeguards::Exposure {
        secret_spaces: facts.secret_spaces.clone(),
        integrations: usize::try_from(facts.integrations).unwrap_or(usize::MAX),
        connections: usize::try_from(facts.connections).unwrap_or(usize::MAX),
    };
    for (name, live) in established {
        use openseat_exec::{Established, Protection as Kept};
        let record = facts.checks.iter().find(|check| check.backend == *name);
        // As the Hub reads it: what this check's probe left pending keeps
        // what the last recorded check decided, when the backend is of the
        // same kind as then.
        let kind = config
            .backends
            .iter()
            .find(|entry| entry.name == *name)
            .map(|entry| entry.kind.as_str().to_owned());
        // A record that cannot be read holds the two protections missing
        // until a probe decides them, as at the Hub's start (C109).
        let read = match &unreadable {
            Some(why) => Some(Err(why.clone())),
            None => record
                .filter(|check| kind.as_deref().is_none_or(|kind| kind == check.kind))
                .map(crate::safeguards::read_record),
        };
        let (last, decided_at) = match read {
            Some(Ok((caps, at))) => (Some(caps), at),
            Some(Err(why)) => {
                let _ = writeln!(
                    out,
                    "  backend `{name}`: {} ({why}): `distinct_identity` and `fs_isolation` are \
                     held missing until a probe decides them",
                    crate::safeguards::UNREADABLE_RECORD
                );
                (
                    Some(crate::safeguards::untrusted(
                        kind.as_deref().unwrap_or(&live.kind),
                    )),
                    Default::default(),
                )
            }
            None => (None, Default::default()),
        };
        let caps = &match &last {
            Some(last) => crate::safeguards::merged(live, last),
            None => (*live).clone(),
        };
        let pending = [Kept::DistinctIdentity, Kept::FsIsolation]
            .into_iter()
            .filter_map(|p| caps.report(p))
            .any(|r| {
                r.columns()
                    .iter()
                    .any(|c| matches!(c, Established::Pending { .. }))
            });
        let state = if caps.unprotected() {
            if config.safeguards.allow_unprotected {
                "UNPROTECTED: content runs as the Hub's user; `allow_unprotected` is set, so \
                 every publisher gets every external token"
            } else {
                "UNPROTECTED: content runs as the Hub's user; no external token is given, and \
                 no secret, integration or connection is stored"
            }
        } else if pending {
            "PENDING: whether content can read what the Hub's user reads is not established \
             yet; the safeguards apply once a probe finds it can"
        } else {
            "not unprotected: content cannot read what the Hub's user reads"
        };
        let _ = writeln!(out, "  backend `{name}`: {state}");
        // This check's probe records nothing: what it finds present the
        // running Hub, which probes again only while a protection is
        // undecided, keeps as recorded (B4).
        if let Some(last) = &last
            && last.unprotected()
            && !caps.unprotected()
        {
            let now = crate::safeguards::missing_or_partial(caps);
            let lifted: Vec<&str> = crate::safeguards::missing_or_partial(last)
                .into_iter()
                .filter(|p| !now.contains(p))
                .map(|p| p.as_str())
                .collect();
            let _ = writeln!(
                out,
                "    this check's probe finds present what the Hub recorded missing ({}): the \
                 running Hub keeps it missing until it is restarted",
                lifted.join(", ")
            );
        }
        if caps
            .report(Kept::DistinctIdentity)
            .is_some_and(|r| r.columns().iter().any(|c| c.is_missing_or_partial()))
        {
            identity_missing.push((*name).to_owned());
        }
        if caps.unprotected() {
            let lacking: Vec<&str> = crate::safeguards::missing_or_partial(caps)
                .iter()
                .map(|p| p.as_str())
                .collect();
            let _ = writeln!(out, "    lacking: {}", lacking.join(", "));
            if !live.unprotected() {
                // When each state kept from before was decided: not the
                // time of the last check, which may have decided nothing.
                let mut when = Vec::new();
                for report in &caps.protections {
                    let Some(now) = live.report(report.protection) else {
                        continue;
                    };
                    for work in openseat_exec::Work::ALL {
                        let (kept, seen) = (report.of(work), now.of(work));
                        let key = crate::safeguards::half(report.protection, work);
                        if kept.is_missing_or_partial()
                            && !seen.is_missing_or_partial()
                            && let Some(at) = decided_at.get(&key)
                        {
                            when.push(format!(
                                "{key} at {}",
                                openseat_types::api::Timestamp::from_millis(*at)
                            ));
                        }
                    }
                }
                if !when.is_empty() {
                    let _ = writeln!(
                        out,
                        "    as decided by an earlier probe ({}): this check's probe did not \
                         decide it again, and the Hub keeps it until a probe does",
                        when.join(", ")
                    );
                }
            }
            let default = &config.default_backend().name;
            let held = exposure.sentence(name, default);
            if !held.is_empty() {
                let _ = writeln!(out, "    {held}");
            }
        }
        match record {
            Some(check) => {
                let by = if check.kind_version.is_empty() {
                    String::new()
                } else {
                    format!(", {}", check.kind_version)
                };
                let _ = writeln!(
                    out,
                    "    protections last established by the Hub at {} (Hub {}{by})",
                    openseat_types::api::Timestamp::from_millis(check.checked_at),
                    check.hub_version
                );
            }
            None => {
                let _ = writeln!(
                    out,
                    "    protections not recorded yet: the Hub records them once a probe has answered"
                );
            }
        }
    }
    let stored = crate::safeguards::Stored {
        integrations: usize::try_from(facts.integrations).unwrap_or(usize::MAX),
        connections: usize::try_from(facts.connections).unwrap_or(usize::MAX),
        secrets: usize::try_from(facts.secrets).unwrap_or(usize::MAX),
        secret_spaces: facts
            .secret_spaces
            .iter()
            .map(|(name, _)| name.clone())
            .collect(),
    };
    if let Err(refusal) = crate::safeguards::start_refusal(config, declared_unprotected, stored) {
        *problems += 1;
        let _ = writeln!(out, "  PROBLEM: {refusal}");
    }
    identity_missing
}

/// What a backend established, with the single attempts of a kind that
/// probes its host: `Err` when it could not be probed.
type Probed = Option<Result<Vec<ProbeCheck>, String>>;

/// The six protections of one backend, and the attempts they were judged
/// from.
fn protections_of(
    out: &mut String,
    entry: &BackendConfig,
    required: &[Protection],
    caps: &Capabilities,
    probed: Option<&Result<Vec<ProbeCheck>, String>>,
    said: &openseat_exec::backend::KindReport,
    problems: &mut u32,
) {
    let _ = writeln!(
        out,
        "backend `{}` ({:?}): the six protections",
        entry.name, entry.kind
    );
    // What the kind tells among what it did not probe, because the
    // cluster cannot be asked it, is no attempt here (6.1-F).
    let kept: Option<Result<Vec<ProbeCheck>, String>> = probed.map(|probed| {
        probed.clone().map(|checks| {
            checks
                .into_iter()
                .filter(|c| !said.set_aside.contains(&c.name))
                .collect()
        })
    });
    let probed = kept.as_ref();
    match probed {
        Some(Ok(checks)) => {
            let count = |outcome| checks.iter().filter(|c| c.outcome == outcome).count();
            let not_attempted = count(ProbeOutcome::NotAttempted);
            let made = checks.len() - not_attempted;
            let attempted = if said.attempts_made_by.is_empty() {
                format!("the helper attempted {made} forbidden actions in probe units")
            } else {
                format!(
                    "{} attempted {made} forbidden actions",
                    said.attempts_made_by
                )
            };
            let _ = writeln!(
                out,
                "  probed now: {attempted}; {} were refused",
                count(ProbeOutcome::Refused)
            );
            if not_attempted > 0 {
                // Neither a protection nor a sign that one is absent.
                *problems += 1;
                let _ = writeln!(
                    out,
                    "  PROBLEM: {not_attempted} more were NOT ATTEMPTED, so this check is \
                     incomplete: nothing is known about them, and none is counted as refused. \
                     They are listed below with the reason; where that is a busy machine, run \
                     `openseat-hub check` again"
                );
            }
        }
        Some(Err(why)) => {
            let _ = writeln!(out, "  NOT PROBED: {why}");
        }
        None => {}
    }
    // Why the runs' column reuses the instances' attempts, said once.
    let mut reused = None;
    for report in &caps.protections {
        let name = report.protection.as_str();
        let protection = Protection::ALL.into_iter().find(|p| p.as_str() == name);
        let is_required = protection.is_some_and(|p| required.contains(&p));
        let present =
            protection.is_some_and(|p| has_protection(caps, p, &openseat_exec::Work::ALL));
        let runs = match &report.runs {
            same if *same == report.instances => "as for instances".to_owned(),
            Established::Derived { from } if from.starts_with(REUSED_FOR_RUNS) => {
                reused = Some(from.clone());
                format!("present ({REUSED_FOR_RUNS})")
            }
            other => established_text(other),
        };
        let _ = writeln!(
            out,
            "  {name}: instances {}; builds {}; runs {runs}{}",
            established_text(&report.instances),
            established_text(&report.builds),
            if is_required { "" } else { " (not required)" }
        );
        if let Some(protection) = protection
            && !present
        {
            let provided = if openseat_exec::kinds::runs_elsewhere(entry) {
                provided_on_a_cluster(protection)
            } else {
                provided_by(protection)
            };
            let _ = writeln!(out, "      provided by {provided}");
            if is_required {
                *problems += 1;
                // Each column gates its own work (C139(2)).
                if !(report.instances.is_present() && report.builds.is_present()) {
                    let _ = writeln!(
                        out,
                        "      REQUIRED by isolation.require: every deployment is refused with \
                         `isolation.protection_missing` until it is present"
                    );
                }
                if !report.runs.is_present() {
                    let _ = writeln!(
                        out,
                        "      REQUIRED by isolation.require: every run of a job is refused with \
                         `isolation.protection_missing` until it is present for runs"
                    );
                }
            }
        }
    }
    if let Some(from) = reused {
        let _ = writeln!(out, "  runs: {from}");
    }
    // C140(3): what holds a run's trees, one line of information, never a
    // refusal.
    let watch = openseat_exec::kinds::runs_disk(entry.kind);
    if let Some(watch) = watch {
        let _ = writeln!(
            out,
            "  runs' disk (information): {watch}; no limit bounds it: give the runs directory a \
             filesystem of its own or a quota (docs/podman.md, \"A run's trees\")"
        );
    }

    // Each attempt that did not end refused, by name: what an operator
    // must look at, and what a protection above was judged from. Those
    // that were made and those that were not are different findings, and
    // are listed apart.
    if let Some(Ok(checks)) = probed {
        let made =
            |c: &&ProbeCheck| matches!(c.outcome, ProbeOutcome::Allowed | ProbeOutcome::Unknown);
        let not_made = |c: &&ProbeCheck| c.outcome == ProbeOutcome::NotAttempted;
        for (title, list) in [
            (
                "attempts that were not refused:",
                checks.iter().filter(made).collect::<Vec<_>>(),
            ),
            (
                "not attempted (nothing is known; not counted as refused):",
                checks.iter().filter(not_made).collect(),
            ),
        ] {
            if !list.is_empty() {
                let _ = writeln!(out, "{title}");
            }
            // A reason many share (a network that could not be made) is
            // given once, at the first of them.
            let mut said: Vec<&str> = Vec::new();
            for check in list {
                let detail = if said.contains(&check.detail.as_str()) {
                    "the same reason as above"
                } else {
                    said.push(&check.detail);
                    &check.detail
                };
                let _ = writeln!(
                    out,
                    "  {} ({}, {:?}): {}",
                    check.name,
                    check.protection.as_str(),
                    check.scope,
                    detail
                );
            }
        }
    }
}

/// Runs the check for a configuration file. The text goes to standard
/// output; `false` means something must be fixed.
pub async fn run(config_path: &Path) -> (String, bool) {
    run_again(config_path, false).await
}

/// [`run`]; with `again` every kind probes, whatever the Hub recorded
/// (`openseat-hub check --again`, C83).
pub async fn run_again(config_path: &Path, again: bool) -> (String, bool) {
    match config::load(config_path) {
        Ok(config) => {
            listener::install_crypto_provider();
            let (records, ids, ids_ok) = records_for_check(&config).await;
            let (remote, unexamined) =
                remote_for_check(&config, crate::check_cluster::Reach::AsAPod).await;
            let made = match startup::make_backends(
                &config,
                &config::layout(&config),
                Vec::new(),
                records,
                true,
                remote.as_ref(),
            ) {
                Ok(made) => made,
                Err(problem) => {
                    return (format!("backend: INVALID\n  {problem}\n{ids}"), false);
                }
            };
            let (mut text, ok, identity_missing) =
                report_and_identity(&config, &made, again, unexamined.as_deref()).await;
            text.push_str(&ids);
            let ok = ok && ids_ok;
            // With the other warnings, after them: the testing line stays
            // the first (C38).
            if let Some(warning) = writable_config_warning(&config, config_path, &identity_missing)
            {
                let at = text
                    .split_inclusive('\n')
                    .take_while(|line| line.starts_with("warning: "))
                    .map(str::len)
                    .sum();
                text.insert_str(at, &format!("warning: {warning}\n"));
            }
            (text, ok)
        }
        Err(problem) => (format!("configuration: INVALID\n  {problem}\n"), false),
    }
}

/// On a Hub with a `process` backend, whose content runs as the Hub's
/// user, or with a backend found missing `distinct_identity`
/// (`identity_missing`): whether the Hub's user can change the
/// configuration file, or replace it, a link on the way to it, or a
/// directory on its way from the root. Content could then set
/// `[safeguards] allow_unprotected` for the next start. The Hub's user is
/// the owner of the data directory ([`hub_uid`]), with its groups. What
/// cannot be told is said, not taken as "not writable". POSIX ACLs are not
/// read. Shown by `check`, in the start log and in `admin status`.
pub fn writable_config_warning(
    config: &HubConfig,
    path: &Path,
    identity_missing: &[String],
) -> Option<String> {
    let process = openseat_exec::kinds::entries(config)
        .into_iter()
        .any(openseat_exec::kinds::runs_as_hub_user);
    let runs = if process {
        "as which content on the `process` backend runs".to_owned()
    } else if identity_missing.is_empty() {
        return None;
    } else {
        let names: Vec<String> = identity_missing.iter().map(|n| format!("`{n}`")).collect();
        format!(
            "whose reach content on backend {}, found missing `distinct_identity`, may share",
            names.join(", ")
        )
    };
    warning_for(path, &HubUser::of(config), &runs)
}

/// The warning for `path` and `who`; `runs` says how content reaches the
/// user.
fn warning_for(path: &Path, who: &HubUser, runs: &str) -> Option<String> {
    match config_writable(path, who) {
        Writable::Found(found, how) => Some(format!(
            "the configuration file {} {how} by the Hub's user (uid {}), {runs}: content could \
             set `[safeguards] allow_unprotected` for the next start ({} is writable by it). \
             Make the file and every directory above it belong to another user (root), \
             writable by that user alone",
            path.display(),
            who.uid,
            found.display(),
        )),
        Writable::Unknown(at, why) => Some(format!(
            "whether the Hub's user (uid {}), {runs}, can change the configuration file {} is \
             not known: {} cannot be read ({why})",
            who.uid,
            path.display(),
            at.display(),
        )),
        Writable::No if !who.groups_known => Some(format!(
            "the Hub's user (uid {}), {runs}, is not in /etc/passwd or /etc/group: its groups \
             from NSS or from its unit are not seen, so whether it can change the configuration \
             file {} was judged by its uid alone",
            who.uid,
            path.display(),
        )),
        Writable::No => None,
    }
}

/// A user and the groups it is in, for [`writable_by`].
struct HubUser {
    uid: u32,
    groups: Vec<u32>,
    /// Whether its supplementary groups were found: it is this process's
    /// user, or it is in `/etc/passwd`.
    groups_known: bool,
}

impl HubUser {
    /// The Hub's user: the owner of the data directory, with its primary
    /// and supplementary groups. When that is the user running this, its
    /// groups are this process's (as at the Hub's start); otherwise they
    /// are read from `/etc/passwd` and `/etc/group`, with the data
    /// directory's group. Groups from NSS or a unit are not seen there.
    fn of(config: &HubConfig) -> Self {
        use std::os::unix::fs::MetadataExt;
        let uid = hub_uid(config);
        let mut groups = Vec::new();
        if let Ok(meta) = std::fs::metadata(&config.server.data_dir) {
            groups.push(meta.gid());
        }
        let groups_known = if uid == rustix::process::geteuid().as_raw() {
            groups.push(rustix::process::getegid().as_raw());
            groups.extend(own_groups());
            true
        } else {
            match groups_of(uid) {
                Some(found) => {
                    groups.extend(found);
                    true
                }
                None => false,
            }
        };
        groups.sort_unstable();
        groups.dedup();
        Self {
            uid,
            groups,
            groups_known,
        }
    }
}

/// This process's supplementary groups, from `/proc/self/status`.
fn own_groups() -> Vec<u32> {
    std::fs::read_to_string("/proc/self/status")
        .unwrap_or_default()
        .lines()
        .find_map(|line| line.strip_prefix("Groups:"))
        .map(|groups| {
            groups
                .split_whitespace()
                .filter_map(|g| g.parse().ok())
                .collect()
        })
        .unwrap_or_default()
}

/// The primary and supplementary groups of `uid`, by `/etc/passwd` and
/// `/etc/group`; `None` when it is not in `/etc/passwd` or the files
/// cannot be read.
fn groups_of(uid: u32) -> Option<Vec<u32>> {
    let passwd = std::fs::read_to_string("/etc/passwd").ok()?;
    let (name, primary) = passwd.lines().find_map(|line| {
        let fields: Vec<&str> = line.split(':').collect();
        (fields.len() > 3 && fields[2].parse() == Ok(uid))
            .then(|| (fields[0].to_owned(), fields[3].parse::<u32>().ok()))
    })?;
    let mut groups: Vec<u32> = primary.into_iter().collect();
    let group = std::fs::read_to_string("/etc/group").ok()?;
    groups.extend(group.lines().filter_map(|line| {
        let fields: Vec<&str> = line.split(':').collect();
        (fields.len() > 3 && fields[3].split(',').any(|member| member == name))
            .then(|| fields[2].parse::<u32>().ok())
            .flatten()
    }));
    Some(groups)
}

/// What [`config_writable`] found.
#[derive(Debug, PartialEq, Eq)]
enum Writable {
    /// This path is writable, and how that reaches the file.
    Found(std::path::PathBuf, &'static str),
    /// This path cannot be read, for this reason.
    Unknown(std::path::PathBuf, String),
    No,
}

/// The first of `path`, each link on the way to the file and what it
/// names, and each directory above any of them up to the root, that `who`
/// can change or replace an entry of.
fn config_writable(path: &Path, who: &HubUser) -> Writable {
    let given = std::path::absolute(path).unwrap_or_else(|_| path.to_owned());
    // Each link of the chain, in turn, up to the file.
    let mut chain = vec![given.clone()];
    let mut at = given.clone();
    for _ in 0..40 {
        let Ok(meta) = std::fs::symlink_metadata(&at) else {
            break;
        };
        if !meta.file_type().is_symlink() {
            break;
        }
        let Ok(target) = std::fs::read_link(&at) else {
            break;
        };
        at = at.parent().unwrap_or(Path::new("/")).join(target);
        chain.push(at.clone());
    }
    let resolved = match std::fs::canonicalize(&given) {
        Ok(resolved) => resolved,
        Err(e) => return Writable::Unknown(given, e.to_string()),
    };
    match writable_by(&resolved, who, false) {
        Ok(true) => return Writable::Found(resolved, "can be changed"),
        Ok(false) => {}
        Err(why) => return Writable::Unknown(resolved, why),
    }
    chain.push(resolved);
    // A link, or a directory on the way, can be replaced by who can write
    // the directory that holds it; a directory named through a link is
    // also looked at where it is.
    let mut dirs: Vec<std::path::PathBuf> = Vec::new();
    for file in &chain {
        for dir in file.ancestors().skip(1) {
            dirs.push(dir.to_owned());
            if let Ok(real) = std::fs::canonicalize(dir) {
                dirs.extend(real.ancestors().map(Path::to_owned));
            }
        }
    }
    let mut seen = std::collections::HashSet::new();
    for dir in dirs {
        if !seen.insert(dir.clone()) {
            continue;
        }
        match writable_by(&dir, who, true) {
            Ok(true) => return Writable::Found(dir, "can be replaced"),
            Ok(false) => {}
            Err(why) => return Writable::Unknown(dir, why),
        }
    }
    Writable::No
}

/// Whether `who` may write `path`, or make it writable: by its owner and
/// mode. A directory with the sticky bit does not let others replace what
/// they do not own. POSIX ACLs are not read. `Err` when it cannot be
/// read.
fn writable_by(path: &Path, who: &HubUser, directory: bool) -> Result<bool, String> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::metadata(path).map_err(|e| e.to_string())?;
    let mode = meta.mode();
    // Its owner can change its mode, so owning it is enough.
    if who.uid == 0 || meta.uid() == who.uid {
        return Ok(true);
    }
    if who.groups.contains(&meta.gid()) && mode & 0o020 != 0 {
        return Ok(!(directory && mode & 0o1000 != 0));
    }
    Ok(mode & 0o002 != 0 && !(directory && mode & 0o1000 != 0))
}

/// The `cache:` line, on a Hub that builds Rust or names a cache: which
/// strategy is in effect, and for what.
fn check_cache(out: &mut String, config: &HubConfig) {
    if config.interpreters.rust.is_empty() && config.cache.is_default() {
        return;
    }
    let strategy = config.cache.strategy.as_str();
    let with: Vec<String> = (config.backends.iter())
        .filter(|backend| backend.kind.caches_rust())
        .map(|backend| format!("`{}`", backend.name))
        .collect();
    let what = match config.cache.strategy {
        CacheStrategy::None => {
            "no build reuses what another one downloaded or compiled, only a finished environment"
                .to_owned()
        }
        CacheStrategy::Curated if with.is_empty() => {
            "it has no effect, because only a backend of the kind `systemd` has a cache and this \
             Hub has none: on `process` every build runs as the Hub's own user, so what one person \
             left could reach another"
                .to_owned()
        }
        CacheStrategy::Curated => format!(
            "Rust builds on {} use the crates that were downloaded before, and what the same \
             person compiled before in the same space; `cache.max_size` is {}",
            with.join(" and "),
            config.cache.max_size
        ),
    };
    let _ = writeln!(
        out,
        "  cache: strategy `{strategy}`: {what}. `[cache]` is for Rust builds alone: those of \
         Python, R and Elixir, and every build on a `process` backend, use `none`"
    );
}

/// The line of `check` about `server.trusted_proxies`.
fn trusted_proxies_line(config: &HubConfig) -> String {
    let ranges: Vec<String> = config
        .server
        .trusted_proxies
        .iter()
        .map(ToString::to_string)
        .collect();
    let host = if config.server.forwarded_host {
        "X-Forwarded-Host is believed from them"
    } else {
        "X-Forwarded-Host is ignored (server.forwarded_host = false)"
    };
    if ranges.is_empty() {
        format!(
            "trusted proxies: none (forwarded headers are ignored); server.forwarded_host: {host}"
        )
    } else {
        format!(
            "trusted proxies: {}; server.forwarded_host: {host}",
            ranges.join(", ")
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn check_names_a_group_that_holds_admin_while_the_key_is_off() {
        assert_eq!(
            group_admin_line("admins"),
            "group admins holds the role admin, which gives nothing while \
             auth.groups_may_hold_admin is false"
        );
    }

    #[test]
    fn check_reports_a_default_role_that_names_no_role() {
        let names = [
            "admin".to_owned(),
            "viewer".to_owned(),
            "log-auditors".to_owned(),
        ];
        let problem =
            |name: &str, names: Option<&[String]>| default_role_problem("corp", name, names);
        assert_eq!(problem("log-auditors", Some(&names)), None);
        assert_eq!(problem("publisher", Some(&names)), None);
        assert_eq!(
            problem("auditors", Some(&names)).as_deref(),
            Some("provider corp: default_role auditors is not a server role")
        );
        // A database with no roles yet is not asked.
        assert_eq!(problem("auditors", None), None);
    }

    /// [6.4-D] `recover_lost_locks = 1` fails `check`; 0 passes, and a
    /// value that cannot be read is a problem too (C89).
    #[test]
    fn recover_lost_locks_must_be_0() {
        let (line, problem) = recover_lost_locks_line(Ok("1\n".to_owned()));
        assert!(
            problem && line.starts_with("PROBLEM: recover_lost_locks is 1"),
            "{line}"
        );
        let (line, problem) = recover_lost_locks_line(Ok("Y\n".to_owned()));
        assert!(problem, "{line}");
        for good in ["0\n", "N\n"] {
            let (line, problem) = recover_lost_locks_line(Ok(good.to_owned()));
            assert!(
                !problem && line.starts_with("recover_lost_locks: 0"),
                "{line}"
            );
        }
        let (line, problem) = recover_lost_locks_line(Err("No such file".to_owned()));
        assert!(problem && line.contains("cannot be read"), "{line}");
        // What `check` cannot read it says each time.
        assert!(NOT_VERIFIED_OUTSIDE[0].contains("at least 90 s"));
        assert!(NOT_VERIFIED_OUTSIDE[1].contains("C97"));
    }

    fn mount(fs_type: &str, options: &str) -> crate::mounts::MountFacts {
        crate::mounts::MountFacts::from_parts(
            std::path::PathBuf::from("/srv/openseat"),
            fs_type,
            options,
            "",
        )
    }

    /// [6.4-D] The Hub's own mount outside the cluster (C88): each fault
    /// is named, `sec=` is shown, and `sys` warns.
    #[test]
    fn each_fault_of_the_hubs_own_mount_is_named_and_its_sec_shown() {
        let data = Path::new("/srv/openseat");
        let good = outside_mount_lines(
            data,
            Some(&mount(
                "nfs4",
                "rw,nosuid,nodev,vers=4.2,hard,proto=tcp,sec=krb5p,local_lock=none",
            )),
        );
        assert!(good.iter().all(|(_, problem)| !problem), "{good:?}");
        assert!(
            good.iter().any(|(t, _)| t == "the Hub's mount: sec=krb5p"),
            "{good:?}"
        );
        let sys = outside_mount_lines(
            data,
            Some(&mount(
                "nfs4",
                "rw,nosuid,nodev,vers=4.2,hard,sec=sys,local_lock=none",
            )),
        );
        assert!(sys.iter().all(|(_, problem)| !problem));
        assert!(
            sys.iter()
                .any(|(t, _)| t.starts_with("warning: sec=sys") && t.contains("krb5i")),
            "{sys:?}"
        );
        let bad = outside_mount_lines(
            data,
            Some(&mount("nfs4", "rw,vers=4.1,soft,sec=sys,local_lock=all")),
        );
        let problems: Vec<&str> = bad
            .iter()
            .filter(|(_, problem)| *problem)
            .map(|(t, _)| t.as_str())
            .collect();
        assert_eq!(problems.len(), 5, "{problems:?}");
        for named in [
            "vers=4.1",
            "not `hard`",
            "without `nosuid`",
            "without `nodev`",
            "local_lock=all",
        ] {
            assert!(
                problems.iter().any(|t| t.contains(named)),
                "{named}: {problems:?}"
            );
        }
        let local = outside_mount_lines(data, Some(&mount("ext4", "rw,relatime")));
        assert!(
            local[0].1 && local[0].0.contains("not on an NFS mount"),
            "{local:?}"
        );
        let none = outside_mount_lines(data, None);
        assert!(
            none[0].1 && none[0].0.contains("cannot be read"),
            "{none:?}"
        );
    }

    /// [6.4-D, C89] The export the data directory's mount comes from is
    /// shown, with the requirement that the Hub outside mounts the root the
    /// content volume mounts; a data directory that is not the root of its
    /// mount is warned about, naming where `hub.lock` is.
    #[test]
    fn the_export_of_the_data_directory_s_mount_is_shown_and_a_data_directory_below_its_root_warns()
    {
        let table = "36 25 0:32 / /srv/openseat rw,nosuid,nodev shared:1 - nfs4 \
                     files.example:/export/openseat rw,vers=4.2,hard,sec=krb5p,local_lock=none\n";
        let facts = crate::mounts::of_in(table.as_bytes(), Path::new("/srv/openseat/data"))
            .expect("a mount");
        assert_eq!(
            facts.source.as_deref(),
            Some("files.example:/export/openseat")
        );
        assert_eq!(facts.root.as_deref(), Some("/"));
        let at_root = outside_mount_lines(Path::new("/srv/openseat"), Some(&facts));
        let shown = at_root
            .iter()
            .find(|(t, _)| t.contains("files.example:/export/openseat"))
            .expect("the export is shown");
        assert!(!shown.1);
        assert!(shown.0.contains("mounted at /srv/openseat"), "{shown:?}");
        assert!(
            shown.0.contains("mounts the root the content PVC mounts"),
            "{shown:?}"
        );
        assert!(
            at_root
                .iter()
                .all(|(t, p)| !p && !t.contains("not the root")),
            "{at_root:?}"
        );
        let below = outside_mount_lines(Path::new("/srv/openseat/data"), Some(&facts));
        let warned = below
            .iter()
            .find(|(t, _)| t.contains("is not the root of its mount"))
            .expect("a warning");
        assert!(!warned.1, "a warning, no problem");
        assert!(
            warned.0.contains("/srv/openseat/data/hub.lock"),
            "{warned:?}"
        );
    }

    /// [C156] `check` names a namespace and its names, and says nothing
    /// without one.
    #[test]
    fn a_namespace_is_named_with_its_prefix_and_socket_and_none_is_not() {
        let mut config = HubConfig::parse(include_str!("../../openseat-types/hub.example.toml"))
            .expect("the example parses");
        assert_eq!(namespace_line(&config), None);
        config.isolation.namespace = Some("t".to_owned());
        let line = namespace_line(&config).expect("a line");
        assert!(line.contains("`t`"), "{line}");
        assert!(line.contains("openseat-ns-t-*"), "{line}");
        assert!(
            line.contains("/run/openseat-ns-t-helper/helper.sock"),
            "{line}"
        );
    }

    /// [5.2c3] `check` names the spaces on one node where content is
    /// addressed by path, and says nothing in the subdomain mode.
    #[test]
    fn spaces_on_one_node_are_named_only_where_content_is_addressed_by_path() {
        use openseat_types::api::meta::ContentMode;
        use openseat_types::settings::Nodes;
        let any = Nodes::Any;
        let spaces = vec![
            ("b".to_owned(), Some(Nodes::One)),
            ("a".to_owned(), Some(Nodes::One)),
            ("c".to_owned(), Some(Nodes::Any)),
            ("d".to_owned(), None),
        ];
        assert_eq!(
            one_node_path_spaces(ContentMode::Host, any, &spaces),
            vec!["a", "b"]
        );
        assert_eq!(
            one_node_path_spaces(ContentMode::SameOrigin, any, &spaces),
            vec!["a", "b"]
        );
        assert!(one_node_path_spaces(ContentMode::Subdomain, any, &spaces).is_empty());
        assert!(one_node_path_spaces(ContentMode::Host, any, &spaces[2..]).is_empty());
        // With the installation's default `"one"` a space that sets
        // none is on one node too (C157).
        assert_eq!(
            one_node_path_spaces(ContentMode::Host, Nodes::One, &spaces),
            vec!["a", "b", "d"]
        );
    }

    /// [5.2e1, C162(3)] The warning of a space on one node in a cluster is
    /// given for a space that is set to `"one"`, or takes it from the
    /// default, and not otherwise; the mode of the content does not matter.
    #[test]
    fn a_cluster_with_a_space_on_one_node_is_warned_of_balancers_and_one_without_is_not() {
        use openseat_types::settings::Nodes;
        let any = Nodes::Any;
        let none: Vec<(String, Option<Nodes>)> = Vec::new();
        assert_eq!(balancer_warning(any, &none, None, false), None);
        let others = vec![("c".to_owned(), Some(any)), ("d".to_owned(), None)];
        assert_eq!(balancer_warning(any, &others, None, false), None);
        let some = vec![
            ("b".to_owned(), Some(Nodes::One)),
            ("a".to_owned(), Some(Nodes::One)),
            ("c".to_owned(), Some(any)),
        ];
        let text = balancer_warning(any, &some, None, false).expect("a warning");
        assert!(text.contains("`a`, `b`"), "{text}");
        assert!(!text.contains("`c`"), "{text}");
        assert!(
            text.contains("not supported behind AWS Elastic Load Balancing or Traefik"),
            "{text}"
        );
        assert!(
            text.contains("Sticky sessions and scheduled jobs"),
            "{text}"
        );
        // The default `"one"`: a space that sets nothing is on one node,
        // and with no space at all the default is named.
        let text = balancer_warning(Nodes::One, &others, None, false).expect("a warning");
        assert!(
            text.contains("`d`") && text.contains("defaults.capacity.nodes"),
            "{text}"
        );
        assert!(!text.contains("`c`"), "{text}");
        let text = balancer_warning(Nodes::One, &none, None, false).expect("a warning");
        assert!(text.contains("defaults.capacity.nodes"), "{text}");
        // With a cookie named, such spaces are for a balancer that routes by it.
        let text = balancer_warning(any, &some, Some("SERVERID"), false).expect("a warning");
        assert!(
            text.contains("supported only behind a balancer that routes by the cookie `SERVERID`"),
            "{text}"
        );
        assert!(
            !text.contains("are not supported behind AWS Elastic Load Balancing or Traefik:"),
            "{text}"
        );
        // Behind Traefik with the cookie the Hub computes (piece 6.3-C),
        // such spaces are supported there, and still not behind ELB.
        let text = balancer_warning(any, &some, Some("openseat_lb"), true).expect("a warning");
        assert!(text.contains("supported behind Traefik"), "{text}");
        assert!(
            text.contains("behind AWS Elastic Load Balancing they are not supported"),
            "{text}"
        );
    }

    /// [5.2a2, C112] `check` fails a runtime directory on a disk, and
    /// warns for a unit that would remove the directory at a stop.
    #[test]
    fn a_runtime_directory_on_a_disk_is_a_problem_and_a_unit_that_removes_it_a_warning() {
        let system = Layout::new("/var/lib/openseat", "/run/openseat");
        assert_eq!(
            run_dir_finding(&system, Some(true), true),
            RunDirFinding::Good
        );
        assert_eq!(
            run_dir_finding(&system, Some(true), false),
            RunDirFinding::Good
        );
        for shared in [false, true] {
            let RunDirFinding::Problem(text) = run_dir_finding(&system, Some(false), shared) else {
                panic!("a runtime directory on a disk is a problem");
            };
            assert!(
                text.contains("/run/openseat") && text.contains("tmpfs"),
                "{text}"
            );
        }
        assert!(matches!(
            run_dir_finding(&system, None, true),
            RunDirFinding::Warning(_)
        ));
        // An unprivileged Hub keeps it inside its data directory: on a
        // disk by its nature, and said only where nodes could share it.
        let inside = Layout::new("/srv/openseat", "/srv/openseat/run");
        assert_eq!(
            run_dir_finding(&inside, Some(false), false),
            RunDirFinding::Good
        );
        assert!(matches!(
            run_dir_finding(&inside, Some(false), true),
            RunDirFinding::Warning(_)
        ));
        // A directory named with `node.runtime_dir` is judged in the
        // runtime directory's place (C116(3)).
        let named = Layout::new("/var/lib/openseat", "/var/lib/openseat/run")
            .with_lock_dir("/var/local/hub-1");
        assert!(matches!(
            run_dir_finding(&named, Some(false), true),
            RunDirFinding::Problem(text) if text.contains("/var/local/hub-1")
        ));
        assert_eq!(
            run_dir_finding(&named, Some(true), true),
            RunDirFinding::Good
        );
        // What this machine says of two places.
        assert_eq!(memory_backed(Path::new("/proc/self")), Some(false));
        if let Some(found) = memory_backed(Path::new("/dev/shm")) {
            assert!(found, "/dev/shm is in memory");
        }

        assert_eq!(unit_removes_run_dir("yes\n"), None);
        // Kept across a restart by the service manager only: a stop and
        // a start have a new file.
        assert!(
            unit_removes_run_dir("restart")
                .expect("a warning")
                .contains("RuntimeDirectoryPreserve=restart")
        );
        for value in ["no\n", ""] {
            let warning = unit_removes_run_dir(value).expect("a warning");
            assert!(
                warning.contains("RuntimeDirectoryPreserve=no")
                    && warning.contains("RuntimeDirectoryPreserve=yes"),
                "{warning}"
            );
        }
        // The packaged unit keeps the directory.
        let unit = include_str!("../../../packaging/openseat-hub.service");
        assert!(unit.contains("\nRuntimeDirectoryPreserve=yes\n"), "{unit}");
    }
    /// `check` as root is refused for a `systemd` backend, whose helper
    /// answers only the Hub's user; as the Hub's user, or for a backend
    /// that does not ask the helper, it runs.
    #[test]
    fn check_as_root_is_refused_where_the_helper_would_refuse_root() {
        let dir = tempfile::tempdir().unwrap();
        let process = process_config(dir.path(), "/usr/bin/python3");
        let systemd = HubConfig::parse(&format!(
            "[server]\nhub_host = \"localhost\"\nlisten = \"127.0.0.1:8080\"\n\
             data_dir = \"{0}/data\"\nkeys_dir = \"{0}/keys\"\nallow_insecure_cookies = true\n\
             [content]\nmode = \"subdomain\"\ndomain = \"apps.test\"\n\
             [[interpreters.python]]\nversion = \"3.1\"\npath = \"/usr/bin/python3\"\n\
             [[backends]]\nname = \"main\"\nkind = \"systemd\"\ndefault = true\n",
            dir.path().display()
        ))
        .unwrap();
        let path = Path::new("/etc/openseat/hub.toml");
        let said = root_refusal(&systemd, path, true).expect("root is refused");
        assert!(
            said.contains(
                "runuser -u openseat -- openseat-hub check --config /etc/openseat/hub.toml"
            ),
            "{said}"
        );
        assert!(said.contains("not as root"), "{said}");
        assert_eq!(root_refusal(&systemd, path, false), None);
        assert_eq!(root_refusal(&process, path, true), None);
    }

    #[tokio::test]
    async fn check_reports_each_rust_toolchain_the_linker_and_the_c_library() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let script = |path: &Path, body: &str| {
            std::fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        let tc = dir.path().join("tc/bin");
        std::fs::create_dir_all(&tc).unwrap();
        script(&tc.join("cargo"), "echo 'cargo 1.97.0 (abc 2026-10-01)'");
        script(
            &tc.join("rustc"),
            "printf 'rustc 1.97.0\\ncommit-hash: abc123def4567890\\nhost: x86_64-unknown-linux-gnu\\nrelease: 1.97.0\\n'",
        );
        let proxy = dir.path().join("proxy");
        std::fs::create_dir_all(&proxy).unwrap();
        script(&proxy.join("rustup"), "echo proxy");
        std::fs::hard_link(proxy.join("rustup"), proxy.join("cargo")).unwrap();
        std::fs::hard_link(proxy.join("rustup"), proxy.join("rustc")).unwrap();

        let base = process_config(dir.path(), "/nonexistent/python3");
        let (plain, _) = report(&base).await;
        assert!(
            !plain
                .lines()
                .any(|l| l.trim_start().starts_with("rust ") || l.contains("C linker")),
            "{plain}"
        );

        let mut with = base.clone();
        with.interpreters.rust.push(Interpreter {
            version: "1.97.0".into(),
            path: tc.join("cargo"),
        });
        let (one, _) = report(&with).await;
        assert!(
            one.contains("rust 1.97.0: 1.97.0 (abc123def), host x86_64-unknown-linux-gnu"),
            "{one}"
        );
        assert!(one.contains("C linker:"), "{one}");
        // What is in effect for the builds of this toolchain, and no promise.
        let cache = |text: &str| -> Vec<String> {
            let lines = text
                .lines()
                .filter(|l| l.trim_start().starts_with("cache:"));
            lines.map(str::to_owned).collect()
        };
        assert_eq!(cache(&plain), Vec::<String>::new());
        let said = cache(&one);
        assert_eq!(said.len(), 1, "{one}");
        for part in [
            "strategy `none`",
            "for Rust builds alone",
            "every build on a `process` backend, use `none`",
        ] {
            assert!(said[0].contains(part), "{said:?}");
        }
        // With `curated`, a Hub without the kind is told why it has none.
        let curated = |kind: &str| {
            let mut config = with.clone();
            config.cache.strategy = CacheStrategy::Curated;
            config.backends = toml::from_str::<HubConfig>(&format!(
                "[server]\nhub_host = \"localhost\"\n[content]\nmode = \"subdomain\"\n\
                 domain = \"apps.test\"\n[[backends]]\nname = \"main\"\nkind = \"{kind}\"\n\
                 default = true\n"
            ))
            .unwrap()
            .backends;
            let mut out = String::new();
            check_cache(&mut out, &config);
            out
        };
        let none = curated("process");
        assert!(none.contains("`curated`: it has no effect"), "{none}");
        assert!(none.contains("the Hub's own user"), "{none}");
        let has = curated("systemd");
        assert!(
            has.contains("Rust builds on `main` use the crates"),
            "{has}"
        );
        assert!(has.contains("`cache.max_size` is 20GiB"), "{has}");
        assert!(one.contains("C library:"), "{one}");

        with.interpreters.rust.push(Interpreter {
            version: "1.96.0".into(),
            path: proxy.join("cargo"),
        });
        let (two, _) = report(&with).await;
        assert!(two.contains("rust 1.96.0: NOT USABLE:"), "{two}");
        assert!(two.contains("rustup proxy"), "{two}");
        let count = |text: &str| text.lines().filter(|l| l.contains("NOT USABLE")).count();
        assert_eq!(count(&two), count(&one) + 1);

        // A toolchain that says another release than the listed one.
        let mut wrong = base.clone();
        wrong.interpreters.rust.push(Interpreter {
            version: "1.95".into(),
            path: tc.join("cargo"),
        });
        // `1.9` is not a prefix of `1.97.0` in the sense of a version.
        wrong.interpreters.rust[0].version = "1.9".into();
        let (text, ok) = report(&wrong).await;
        assert!(!ok);
        assert!(
            text.contains("rust 1.9: rustc reports 1.97.0, which is not this version"),
            "{text}"
        );
        wrong.interpreters.rust[0].version = "1.95".into();
        let (text, ok) = report(&wrong).await;
        assert!(!ok);
        assert!(
            text.contains("rust 1.95: rustc reports 1.97.0, which is not this version"),
            "{text}"
        );
    }

    #[tokio::test]
    async fn check_reports_elixir_erlang_hex_rebar_and_the_compiler() {
        use openseat_types::config::{ElixirInterpreter, ElixirTool, ElixirToolName};
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let script = |path: &str, body: &str| {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        // It says its version, and does what a build asks of it.
        let elixir = "case \"$*\" in --version) printf 'Erlang/OTP 27 [erts-15]\\n\\n\
                      Elixir 1.18.4 (compiled with Erlang/OTP 27)\\n';; *--no-mix-exs*) echo \"rebar=$MIX_HOME/elixir/1-18-otp-27/rebar3\"; echo hex=2.8.0;; \
                      *) test -f mix.exs;; esac";
        script("elixir/bin/elixir", elixir);
        script("elixir/bin/mix", "exit 1");
        script("erlang/bin/erl", "exit 1");
        std::fs::create_dir(root.join("elixir/lib")).unwrap();
        std::fs::create_dir(root.join("erlang/lib")).unwrap();
        script("mix/elixir/1-18-otp-27/rebar3", "exit 1");
        let hex = root.join("mix/archives/hex-2.8.0");
        std::fs::create_dir_all(hex.join("hex-2.8.0/ebin")).unwrap();
        script("tools/esbuild", "echo 0.25.4");
        script("tools/tailwindcss", "echo '= tailwindcss v4.1.0'");

        let base = process_config(&root, "/nonexistent/python3");
        let (plain, _) = report(&base).await;
        assert!(!plain.contains("elixir"), "{plain}");
        assert!(!plain.contains("C compiler"), "{plain}");
        // The python that does not run is a problem of every report here.
        let problems = |text: &str| -> u32 {
            let line = text
                .lines()
                .rfind(|l| l.starts_with("result:"))
                .unwrap_or("");
            line.split_whitespace()
                .find_map(|w| w.parse().ok())
                .unwrap_or(0)
        };

        // `openseat-mix` is where the package puts it, or it is not: one
        // problem more of each report that lists an Elixir.
        let mix = Path::new(openseat_exec::env::MIX_PROGRAM);
        let usual = problems(&plain) + u32::from(!mix.is_file());

        let mut with = base.clone();
        with.interpreters.elixir.push(ElixirInterpreter {
            version: "1.18.4".into(),
            path: root.join("elixir/bin/elixir"),
            erlang: root.join("erlang"),
            mix_home: root.join("mix"),
        });
        let (one, _) = report(&with).await;
        let at = root.display();
        for line in [
            format!("  elixir 1.18.4: 1.18.4 at {at}/elixir"),
            format!("  elixir 1.18.4: Erlang/OTP 27 at {at}/erlang"),
            format!("  elixir 1.18.4: Hex 2.8.0 in {at}/mix"),
            "  elixir 1.18.4: Rebar, sha256 ".to_owned(),
            "  elixir 1.18.4: finds its Hex and Rebar, and compiles a small project offline"
                .to_owned(),
            "  C compiler: ".to_owned(),
            "  openseat-mix: ".to_owned(),
            "  git: ".to_owned(),
        ] {
            let count = one.lines().filter(|l| l.starts_with(&line)).count();
            assert_eq!(count, 1, "`{line}` in {one}");
        }
        assert!(!one.contains("NOT USABLE"), "{one}");
        assert_eq!(problems(&one), usual, "{one}");

        // `1.1` is not a prefix of `1.18.4` in the sense of a version.
        for listed in ["1.17", "1.1"] {
            let mut wrong = with.clone();
            wrong.interpreters.elixir[0].version = listed.into();
            let (text, _) = report(&wrong).await;
            assert!(
                text.contains(&format!(
                    "elixir {listed}: elixir reports 1.18.4, which is not this version"
                )),
                "{text}"
            );
            assert_eq!(problems(&text), usual + 1, "{text}");
        }
        let mut short = with.clone();
        short.interpreters.elixir[0].version = "1.18".into();
        assert!(!report(&short).await.0.contains("not this version"));

        // The asset tools: one that is what it says, one that is not, one
        // that is not there.
        let tool = |name, version: &str, file: &str| ElixirTool {
            name,
            version: version.into(),
            path: root.join(file),
        };
        let mut tools = base.clone();
        tools.elixir.tools = vec![
            tool(ElixirToolName::Esbuild, "0.25.4", "tools/esbuild"),
            tool(ElixirToolName::Tailwind, "4.3.3", "tools/tailwindcss"),
            tool(ElixirToolName::Tailwind, "3.4.17", "tools/absent"),
        ];
        let (text, _) = report(&tools).await;
        assert!(
            text.contains(&format!("  esbuild 0.25.4: found at {at}/tools/esbuild")),
            "{text}"
        );
        assert!(
            text.contains("tailwind 4.3.3: PROBLEM:") && text.contains("reports 4.1.0"),
            "{text}"
        );
        assert!(text.contains("tailwind 3.4.17: NOT FOUND:"), "{text}");
        assert_eq!(problems(&text), problems(&plain) + 2, "{text}");

        // What the helper would refuse: a part that is a link, and a place
        // among the Hub's own.
        std::fs::rename(root.join("mix/archives"), root.join("archives")).unwrap();
        std::os::unix::fs::symlink(root.join("archives"), root.join("mix/archives")).unwrap();
        let (text, _) = report(&with).await;
        assert!(
            text.contains(&format!(
                "elixir 1.18.4: NOT USABLE: `{at}/mix` of the Elixir toolchain has no directory \
                 `archives`, or it is a link"
            )),
            "{text}"
        );
        assert_eq!(problems(&text), usual + 1, "{text}");
        std::fs::remove_file(root.join("mix/archives")).unwrap();
        std::fs::rename(root.join("archives"), root.join("mix/archives")).unwrap();
        let mut inside = with.clone();
        inside.server.keys_dir = root.join("erlang/keys");
        let (text, _) = report(&inside).await;
        assert!(
            text.contains(
                "elixir 1.18.4: NOT USABLE: `erlang_dir` holds or lies inside the Hub's own"
            ),
            "{text}"
        );

        // The same where the configuration names the place by a link.
        std::fs::create_dir(root.join("erlang/state")).unwrap();
        std::os::unix::fs::symlink(root.join("erlang/state"), root.join("state")).unwrap();
        for key in ["data_dir", "keys_dir"] {
            let mut inside = with.clone();
            *(match key {
                "data_dir" => &mut inside.server.data_dir,
                _ => &mut inside.server.keys_dir,
            }) = root.join("state");
            let (text, _) = report(&inside).await;
            assert!(
                text.contains(
                    "elixir 1.18.4: NOT USABLE: `erlang_dir` holds or lies inside the Hub's own"
                ),
                "{key}: {text}"
            );
        }

        // A project that does not compile, with what Elixir said.
        script(
            "elixir/bin/elixir",
            &elixir.replace("test -f mix.exs", "echo 'no crypto' >&2; exit 1"),
        );
        let (text, _) = report(&with).await;
        assert!(
            text.contains("elixir 1.18.4: DOES NOT WORK:") && text.contains("no crypto"),
            "{text}"
        );
        assert_eq!(problems(&text), usual + 1, "{text}");

        // No Hex.
        std::fs::remove_dir_all(&hex).unwrap();
        let (text, _) = report(&with).await;
        assert!(text.contains("elixir 1.18.4: NOT USABLE:"), "{text}");
        assert!(
            text.contains("mix local.hex") && text.contains(&format!("MIX_HOME={at}/mix")),
            "{text}"
        );
        assert_eq!(problems(&text), usual + 1, "{text}");
    }

    #[test]
    fn check_reports_the_programs_that_an_elixir_build_runs() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let program = |name: &str, mode: u32| {
            let path = dir.path().join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, "").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
            path
        };
        let mix = program("openseat-mix", 0o755);
        let git = program("b/git", 0o755);
        // A file of the name that cannot be run is not the program.
        program("a/git", 0o644);
        let at = dir.path().display();
        let both = format!("{at}/a:{at}/b");
        let said = |mix: &Path, path: &str| {
            let (mut out, mut problems) = (String::new(), 0);
            check_elixir_programs(&mut out, mix, path, &mut problems);
            (out, problems)
        };
        let good = format!(
            "  openseat-mix: {}\n  git: {}\n",
            mix.display(),
            git.display()
        );
        assert_eq!(said(&mix, &both), (good, 0));

        // Without git the projects without Git dependencies still build.
        let (text, problems) = said(&mix, &format!("{at}/a"));
        assert_eq!(problems, 0, "{text}");
        assert!(
            text.contains(&format!("  warning: `git` is not in {at}/a"))
                && text.contains("Git dependencies, as Phoenix generates them, do not build"),
            "{text}"
        );

        let not_executable = program("c/openseat-mix", 0o644);
        for mix in [dir.path().join("absent"), not_executable, dir.path().into()] {
            let (text, problems) = said(&mix, &both);
            assert_eq!(problems, 1, "{text}");
            assert!(
                text.contains(&format!("  openseat-mix: NOT FOUND: {} ", mix.display())),
                "{text}"
            );
        }
    }

    /// The helper that runs, asked as a build asks it.
    #[tokio::test]
    async fn check_reports_a_running_helper_that_cannot_build_elixir() {
        use openseat_types::helper_protocol::{
            ELIXIR_PROTOCOL_VERSION, HelperErrorCode, Outcome, Reply,
        };
        let refused = |code| Outcome::Error {
            code,
            message: "said by the test".into(),
        };
        let units = Outcome::Ok {
            reply: Reply::Units { units: Vec::new() },
        };
        for (elixir, answer, line, more) in [
            (
                true,
                Some(units.clone()),
                "openseat-helper: builds Elixir",
                0,
            ),
            (
                true,
                Some(refused(HelperErrorCode::UnsupportedVersion)),
                "openseat-helper: TOO OLD: ",
                1,
            ),
            (
                true,
                Some(refused(HelperErrorCode::Failed)),
                "openseat-helper: PROBLEM: ",
                1,
            ),
            (true, None, "openseat-helper: PROBLEM: ", 1),
            (false, None, "", 0),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let checks = probe_answer(ProbeOutcome::Refused);
            let (mut config, made) =
                backend_with_probe_answer_and(dir.path(), checks, move |request| {
                    // It is asked for a deadline too, in another version.
                    let this = request.version == ELIXIR_PROTOCOL_VERSION;
                    answer.clone().filter(|_| this)
                });
            if elixir {
                config.interpreters.elixir.push(ElixirInterpreter {
                    version: "1.18.4".into(),
                    path: "/nonexistent/elixir".into(),
                    erlang: "/nonexistent/erlang".into(),
                    mix_home: "/nonexistent/mix".into(),
                });
            }
            let (text, _) = report_with(&config, &made).await;
            let lines: Vec<&str> = text
                .lines()
                .filter(|l| l.starts_with("  openseat-helper: "))
                .collect();
            assert_eq!(lines.len(), usize::from(elixir), "{text}");
            assert!(lines.iter().all(|l| l.contains(line)), "{text}");
            assert_eq!(
                lines
                    .iter()
                    .filter(|l| !l.contains("builds Elixir"))
                    .count(),
                more,
                "{text}"
            );
            if line.contains("TOO OLD") {
                assert!(text.contains("restart openseat-helper"), "{text}");
            }
        }

        // One that does not answer at all is reported as before, once.
        let dir = tempfile::tempdir().unwrap();
        let (mut config, _) = backend_with_probe_answer(dir.path(), Vec::new());
        config.interpreters.elixir.push(ElixirInterpreter {
            version: "1.18.4".into(),
            path: "/nonexistent/elixir".into(),
            erlang: "/nonexistent/erlang".into(),
            mix_home: "/nonexistent/mix".into(),
        });
        let silent = openseat_exec::systemd::SystemdBackend::new(
            config::layout(&config),
            openseat_exec::systemd::helper_client::HelperClient::new(dir.path().join("none")),
            config::build_settings(&config),
        );
        let entry = config.default_backend().clone();
        let made: Vec<startup::Made> = vec![(entry, Arc::new(silent) as Arc<dyn KindBackend>)];
        let (text, ok) = report_with(&config, &made).await;
        assert!(!ok);
        assert!(text.contains("  NOT PROBED: "), "{text}");
        assert!(!text.contains("  openseat-helper: "), "{text}");
    }

    #[test]
    fn check_lists_the_trusted_proxies_as_addresses_and_ranges() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = process_config(dir.path(), "/usr/bin/python3");
        assert_eq!(
            trusted_proxies_line(&config),
            "trusted proxies: none (forwarded headers are ignored); server.forwarded_host: \
             X-Forwarded-Host is believed from them"
        );
        config.server.trusted_proxies = vec![
            "192.0.2.7".parse().unwrap(),
            "198.51.100.0/24".parse().unwrap(),
            "2001:db8::/32".parse().unwrap(),
        ];
        assert_eq!(
            trusted_proxies_line(&config),
            "trusted proxies: 192.0.2.7, 198.51.100.0/24, 2001:db8::/32; \
             server.forwarded_host: X-Forwarded-Host is believed from them"
        );
        config.server.forwarded_host = false;
        assert!(
            trusted_proxies_line(&config).ends_with(
                "server.forwarded_host: X-Forwarded-Host is ignored (server.forwarded_host = false)"
            ),
            "{}",
            trusted_proxies_line(&config)
        );
    }

    use openseat_exec::set::KindBackend;
    use std::sync::Arc;

    fn process_config(dir: &Path, python: &str) -> HubConfig {
        HubConfig::parse(&format!(
            "[server]\nhub_host = \"localhost\"\nlisten = \"127.0.0.1:8080\"\n\
             data_dir = \"{0}/data\"\nkeys_dir = \"{0}/keys\"\nallow_insecure_cookies = true\n\
             [content]\nmode = \"subdomain\"\ndomain = \"apps.test\"\n\
             [tools]\nuv = \"{0}/no-uv\"\n\
             [[interpreters.python]]\nversion = \"3.1\"\npath = \"{python}\"\n\
             [[backends]]\nname = \"testing\"\nkind = \"process\"\ndefault = true\n",
            dir.display()
        ))
        .unwrap()
    }

    /// [6.1-F] Two images whose ids are the same in their first five
    /// characters are told apart as `check` prints them: twelve
    /// characters of the digest, after the algorithm's name.
    #[test]
    fn an_image_id_is_printed_with_twelve_characters_of_its_digest() {
        let one = "sha256:b116e1f5a0c9d4e2a7b3c8d6e5f40112233445566778899aabbccddeeff00112";
        let other = "sha256:b116e2f5a0c9d4e2a7b3c8d6e5f40112233445566778899aabbccddeeff00112";
        assert_eq!(one[..12], other[..12]);
        assert_eq!(short_id(one), "sha256:b116e1f5a0c9");
        assert_ne!(short_id(one), short_id(other));
        // An id without an algorithm's name is cut the same way.
        assert_eq!(short_id("0123456789abcdef"), "0123456789ab");
    }

    /// A `kubernetes` entry is examined from inside its cluster, with the
    /// Hub's database to read (6.1-F). Outside a cluster nothing of it
    /// can be probed: the report says so as a problem of its own, which
    /// it counts, so that a deployment that waits for `check` does not
    /// pass on a backend nobody examined. It is no fault of the
    /// configuration (the report is not `INVALID`), the other backends
    /// are examined as without it, and nothing is written.
    #[tokio::test]
    async fn a_kubernetes_entry_outside_a_cluster_is_not_examined_and_counts() {
        // Outside a cluster by what the test says, not by where it runs:
        // in a pod of a cluster the same is shown.
        let report = report_outside_a_cluster;
        let dir = tempfile::tempdir().unwrap();
        let k8s = format!(
            "[[backends]]\nname = \"k8s\"\nkind = \"kubernetes\"\n\
             namespace = \"content\"\nvolume_claim = \"data\"\n\
             agent_image = \"registry.example.com/openseat/agent@sha256:{}\"\n\
             architecture = \"amd64\"\nmax_instances = 5\nmax_memory = \"4GiB\"\n",
            "0".repeat(64)
        );
        // The `process` kind stands alone, so the other backend is of the
        // `systemd` kind.
        let config = |more: &str| {
            HubConfig::parse(&format!(
                "[server]\nhub_host = \"localhost\"\nlisten = \"127.0.0.1:8080\"\n\
                 data_dir = \"{0}/data\"\nkeys_dir = \"{0}/keys\"\nallow_insecure_cookies = true\n\
                 [content]\nmode = \"subdomain\"\ndomain = \"apps.test\"\n\
                 [tools]\nuv = \"{0}/no-uv\"\n\
                 [[interpreters.python]]\nversion = \"3.1\"\npath = \"/nonexistent/python3\"\n\
                 [[backends]]\nname = \"main\"\nkind = \"systemd\"\ndefault = true\n{more}",
                dir.path().display()
            ))
            .unwrap()
        };
        let without = config("");
        let with = config(&k8s);
        let (text, ok) = report(&with).await;
        assert!(!text.contains("INVALID"), "{text}");
        assert!(
            text.contains("backend `k8s` (Kubernetes): NOT EXAMINED"),
            "{text}"
        );
        assert!(text.contains("run it in the Hub's pod"), "{text}");
        assert!(text.contains("were not probed"), "{text}");
        assert!(!ok, "{text}");
        // The other backend is examined as it is without the entry, and
        // the entry adds exactly its one problem.
        assert!(text.contains("backend `main` (Systemd)"), "{text}");
        let (plain, _) = report(&without).await;
        let problems = |text: &str| text.matches("PROBLEM").count();
        assert_eq!(
            problems(&text),
            problems(&plain) + 1,
            "{text}\n---\n{plain}"
        );
        // Nothing of the kind was made: no key of an agent authority, and
        // no database.
        assert!(!with.server.keys_dir.join("agent-authorities.json").exists());
        assert!(!config::layout(&with).database().exists());

        // The same where it is the only backend, and the default.
        let alone = HubConfig::parse(&format!(
            "[server]\nhub_host = \"localhost\"\nlisten = \"127.0.0.1:8080\"\n\
             data_dir = \"{0}/data\"\nkeys_dir = \"{0}/keys\"\nallow_insecure_cookies = true\n\
             [content]\nmode = \"subdomain\"\ndomain = \"apps.test\"\n\
             [tools]\nuv = \"{0}/no-uv\"\n\
             [[interpreters.python]]\nversion = \"3.1\"\npath = \"/nonexistent/python3\"\n\
             [[backends]]\nname = \"k8s\"\nkind = \"kubernetes\"\ndefault = true\n\
             namespace = \"content\"\nvolume_claim = \"data\"\n\
             agent_image = \"registry.example.com/openseat/agent@sha256:{1}\"\n\
             architecture = \"amd64\"\nmax_instances = 5\nmax_memory = \"4GiB\"\n\
             [[images]]\nname = \"py\"\n\
             reference = \"registry.example.com/py@sha256:{2}\"\n",
            dir.path().display(),
            "0".repeat(64),
            "1".repeat(64)
        ))
        .unwrap();
        let (text, ok) = report(&alone).await;
        assert!(!text.contains("INVALID"), "{text}");
        assert!(
            text.contains("backend `k8s` (Kubernetes): NOT EXAMINED"),
            "{text}"
        );
        assert!(!ok, "{text}");
    }

    /// `check` reads the stored container-side ids from the data
    /// directory's database, read-only, and holds them against the ranges
    /// as a start does; without a database it says they were not checked
    /// (C125(5)).
    #[tokio::test]
    async fn stored_container_uids_are_checked_where_there_is_a_database() {
        use openseat_store::repo::{SpaceRepo, UserRepo};
        let dir = tempfile::tempdir().unwrap();
        let config = HubConfig::parse(&format!(
            "[server]\nhub_host = \"localhost\"\nlisten = \"127.0.0.1:8080\"\n\
             data_dir = \"{0}/data\"\nkeys_dir = \"{0}/keys\"\nallow_insecure_cookies = true\n\
             [content]\nmode = \"subdomain\"\ndomain = \"apps.test\"\n\
             [[backends]]\nname = \"containers\"\nkind = \"podman\"\ndefault = true\n\
             [[images]]\nname = \"default\"\nreference = \"localhost/openseat-base:1\"\n",
            dir.path().display()
        ))
        .unwrap();
        let (_, text, ok) = records_for_check(&config).await;
        assert!(ok, "{text}");
        assert!(text.contains("stored ids were not checked"), "{text}");

        let database = config::layout(&config).database();
        std::fs::create_dir_all(database.parent().unwrap()).unwrap();
        let store = openseat_store::sqlite::SqliteStore::open(&database, 1)
            .await
            .unwrap();
        let owner = openseat_store::conformance::user("ada");
        store.insert_user(&owner).await.unwrap();
        let (inside, outside) = (
            openseat_store::conformance::space("inside", &owner),
            openseat_store::conformance::space("outside", &owner),
        );
        store.insert_space(&inside).await.unwrap();
        store.insert_space(&outside).await.unwrap();
        store
            .allocate_container_uid(inside.id, 10_000, 10_000)
            .await
            .unwrap();
        let (records, text, ok) = records_for_check(&config).await;
        assert!(ok, "{text}");
        assert!(
            text.contains("containers: 1 stored (0 being released)"),
            "{text}"
        );
        // The records the kinds are made over answer as the store does.
        assert_eq!(
            records.container_uid(inside.id).await.unwrap(),
            Some(10_000)
        );
        assert_eq!(records.container_uid(outside.id).await.unwrap(), None);

        store
            .allocate_container_uid(outside.id, 9_000, 9_000)
            .await
            .unwrap();
        let (_, text, ok) = records_for_check(&config).await;
        assert!(!ok, "{text}");
        assert!(text.contains("PROBLEM: containers"), "{text}");
        assert!(text.contains(&outside.id.to_string()), "{text}");
        assert!(!text.contains(&inside.id.to_string()), "{text}");
        drop(store);
    }

    /// [4.3-F] C132(4): `check` leaves no file beside the database when it
    /// reads the stored ids: immutable without side files, read-only with
    /// both, and not at all with one of them alone; with PostgreSQL it
    /// opens nothing and says the ids were not checked, naming the
    /// database.
    #[tokio::test]
    async fn reading_the_stored_ids_leaves_no_file_in_the_data_directory() {
        use openseat_store::repo::{SpaceRepo, UserRepo};
        let dir = tempfile::tempdir().unwrap();
        let text = |extra: &str| {
            format!(
                "[server]\nhub_host = \"localhost\"\nlisten = \"127.0.0.1:8080\"\n\
                 data_dir = \"{0}/data\"\nkeys_dir = \"{0}/keys\"\nallow_insecure_cookies = true\n\
                 [content]\nmode = \"subdomain\"\ndomain = \"apps.test\"\n\
                 [[backends]]\nname = \"containers\"\nkind = \"podman\"\ndefault = true\n\
                 [[images]]\nname = \"default\"\nreference = \"localhost/openseat-base:1\"\n{extra}",
                dir.path().display()
            )
        };
        let config = HubConfig::parse(&text("")).unwrap();
        let database = config::layout(&config).database();
        let data = database.parent().unwrap().to_path_buf();
        std::fs::create_dir_all(&data).unwrap();
        let store = openseat_store::sqlite::SqliteStore::open(&database, 1)
            .await
            .unwrap();
        let owner = openseat_store::conformance::user("ada");
        store.insert_user(&owner).await.unwrap();
        let space = openseat_store::conformance::space("inside", &owner);
        store.insert_space(&space).await.unwrap();
        store
            .allocate_container_uid(space.id, 10_000, 10_000)
            .await
            .unwrap();
        let files = || {
            let mut names: Vec<String> = std::fs::read_dir(&data)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        };
        // A Hub has it open: both side files, read read-only.
        let open = files();
        let (_, out, ok) = records_for_check(&config).await;
        assert!(ok && out.contains("containers: 1 stored"), "{out}");
        assert_eq!(files(), open);
        // Stopped: its readers close last and leave both side files; read
        // read-only, and nothing changed.
        store.close().await;
        drop(store);
        let stopped = files();
        let (_, out, ok) = records_for_check(&config).await;
        assert!(ok && out.contains("containers: 1 stored"), "{out}");
        assert_eq!(files(), stopped);
        // No side file (a last writer closed it): read immutable, and none
        // made.
        let last = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(&database))
            .await
            .unwrap();
        sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)")
            .execute(&last)
            .await
            .unwrap();
        openseat_store::sqlite::close_test_pool(&last).await;
        let closed = files();
        assert!(
            !closed
                .iter()
                .any(|n| n.ends_with("-wal") || n.ends_with("-shm")),
            "{closed:?}"
        );
        // Deviation 10 of the review: a read-write open would make both
        // side files and remove them again at its close, which the list
        // of files cannot see. With the directory not writable it cannot
        // make them, and the database's inode and time stay.
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let stamp = || {
            let m = std::fs::metadata(&database).unwrap();
            (m.ino(), m.mtime(), m.mtime_nsec(), m.len())
        };
        let before = stamp();
        std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o555)).unwrap();
        let (_, out, ok) = records_for_check(&config).await;
        std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(ok && out.contains("containers: 1 stored"), "{out}");
        assert_eq!(files(), closed);
        assert_eq!(stamp(), before);
        // One side file alone: nothing read, and said.
        let mut shm = database.as_os_str().to_owned();
        shm.push("-shm");
        std::fs::write(&shm, b"").unwrap();
        let alone = files();
        let (_, out, _) = records_for_check(&config).await;
        assert!(out.contains("stored ids were not checked"), "{out}");
        assert!(out.contains("side files"), "{out}");
        assert_eq!(files(), alone);
        std::fs::remove_file(&shm).unwrap();
        // PostgreSQL: the data directory's file is not the Hub's records.
        let postgres = HubConfig::parse(&text(
            "[database]\nkind = \"postgres\"\nhost = \"db.example.com\"\nname = \"hubrecords\"\n",
        ))
        .unwrap();
        let (_, out, ok) = records_for_check(&postgres).await;
        assert!(ok, "{out}");
        assert!(out.contains("stored ids were not checked"), "{out}");
        assert!(out.contains("`hubrecords`"), "{out}");
        // It says what is true: `check` opens that database for other
        // lines, and does not read the ids in it (C58(6)).
        assert!(out.contains("does not read the stored ids"), "{out}");
        assert!(!out.contains("does not open"), "{out}");
        assert_eq!(files(), closed);
    }

    #[test]
    fn a_process_hubs_configuration_its_own_user_can_change_is_warned_of() {
        let dir = tempfile::tempdir().unwrap();
        let config = process_config(dir.path(), "/nonexistent/python3");
        let path = dir.path().join("hub.toml");
        std::fs::write(&path, "").unwrap();
        // The file is the Hub's user's (the one who runs the test, since
        // the data directory does not exist yet).
        let warning = writable_config_warning(&config, &path, &[]).unwrap();
        assert!(
            warning.contains("can be changed by the Hub's user"),
            "{warning}"
        );
        assert!(warning.contains("allow_unprotected"), "{warning}");
        // A directory of root's, not writable by others, is not.
        let who = HubUser {
            uid: rustix::process::geteuid().as_raw(),
            groups: vec![rustix::process::getegid().as_raw()],
            groups_known: true,
        };
        assert_ne!(who.uid, 0, "the tests do not run as root");
        assert_eq!(writable_by(Path::new("/"), &who, true), Ok(false));
        assert_eq!(writable_by(dir.path(), &who, true), Ok(true));
    }

    /// Someone else's user that is in `groups`.
    fn other_in(groups: Vec<u32>) -> HubUser {
        HubUser {
            uid: rustix::process::geteuid().as_raw() + 1,
            groups,
            groups_known: true,
        }
    }

    fn mode(path: &Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    /// The file and the directory that holds it are not writable by the
    /// Hub's user, but a directory above them is, through a group the user
    /// is in besides its primary one: the directory below it can be
    /// replaced, so the file can.
    #[test]
    fn a_writable_directory_above_the_configuration_or_a_supplementary_group_counts() {
        use std::os::unix::fs::MetadataExt;
        let dir = tempfile::tempdir().unwrap();
        let above = dir.path().join("etc");
        let holds = above.join("openseat");
        std::fs::create_dir_all(&holds).unwrap();
        let path = holds.join("hub.toml");
        std::fs::write(&path, "").unwrap();
        mode(&path, 0o644);
        mode(&holds, 0o755);
        mode(&above, 0o775);
        mode(dir.path(), 0o755);
        let group = std::fs::metadata(&above).unwrap().gid();
        // Its primary group is another; the group of `etc` is a
        // supplementary one.
        let who = other_in(vec![group + 1, group]);
        assert_eq!(
            config_writable(&path, &who),
            Writable::Found(above.clone(), "can be replaced")
        );
        // Without that group, nothing on the way is writable.
        assert_eq!(
            config_writable(&path, &other_in(vec![group + 1])),
            Writable::No
        );
        // A group-writable file counts through a supplementary group too.
        mode(&above, 0o755);
        mode(&path, 0o664);
        assert!(
            matches!(
                config_writable(&path, &who),
                Writable::Found(_, "can be changed")
            ),
            "{:?}",
            config_writable(&path, &who)
        );
    }

    /// A symbolic link to the configuration, in a directory the Hub's user
    /// can write, can be replaced although the file it names cannot.
    #[test]
    fn a_symbolic_link_to_the_configuration_in_a_writable_directory_counts() {
        use std::os::unix::fs::MetadataExt;
        let dir = tempfile::tempdir().unwrap();
        mode(dir.path(), 0o755);
        let real = dir.path().join("real");
        let links = dir.path().join("links");
        std::fs::create_dir_all(&real).unwrap();
        std::fs::create_dir_all(&links).unwrap();
        let file = real.join("hub.toml");
        std::fs::write(&file, "").unwrap();
        mode(&file, 0o644);
        mode(&real, 0o755);
        mode(&links, 0o775);
        let link = links.join("hub.toml");
        std::os::unix::fs::symlink(&file, &link).unwrap();
        let group = std::fs::metadata(&links).unwrap().gid();
        let who = other_in(vec![group]);
        assert_eq!(config_writable(&file, &who), Writable::No);
        assert_eq!(
            config_writable(&link, &who),
            Writable::Found(links, "can be replaced")
        );
    }

    /// A link in the middle of a chain (link, link, file) is walked: the
    /// directory that holds it can replace it (B3).
    #[test]
    fn a_link_in_the_middle_of_a_chain_is_walked() {
        use std::os::unix::fs::MetadataExt;
        let dir = tempfile::tempdir().unwrap();
        mode(dir.path(), 0o755);
        let [first, middle, real] = ["first", "middle", "real"].map(|d| dir.path().join(d));
        for d in [&first, &middle, &real] {
            std::fs::create_dir_all(d).unwrap();
            mode(d, 0o755);
        }
        let file = real.join("hub.toml");
        std::fs::write(&file, "").unwrap();
        mode(&file, 0o644);
        std::os::unix::fs::symlink(&file, middle.join("hub.toml")).unwrap();
        std::os::unix::fs::symlink(middle.join("hub.toml"), first.join("hub.toml")).unwrap();
        mode(&middle, 0o775);
        let group = std::fs::metadata(&middle).unwrap().gid();
        assert_eq!(
            config_writable(&first.join("hub.toml"), &other_in(vec![group])),
            Writable::Found(middle, "can be replaced")
        );
    }

    /// What cannot be read is said, not taken as not writable; and a user
    /// whose groups are not known is said so when nothing was found (B3).
    #[test]
    fn what_cannot_be_told_is_said() {
        let dir = tempfile::tempdir().unwrap();
        mode(dir.path(), 0o755);
        let closed = dir.path().join("closed");
        std::fs::create_dir_all(&closed).unwrap();
        let file = closed.join("hub.toml");
        std::fs::write(&file, "").unwrap();
        mode(&closed, 0o600);
        let found = config_writable(&file, &other_in(vec![]));
        let warning = warning_for(&file, &other_in(vec![]), "as which content runs");
        mode(&closed, 0o755);
        assert!(matches!(found, Writable::Unknown(..)), "{found:?}");
        let warning = warning.unwrap();
        assert!(warning.contains("is not known"), "{warning}");
        let unknown = HubUser {
            groups_known: false,
            ..other_in(vec![])
        };
        let line = warning_for(&file, &unknown, "as which content runs").unwrap();
        assert!(
            line.contains("is not in /etc/passwd or /etc/group"),
            "{line}"
        );
        assert!(warning_for(&file, &other_in(vec![]), "x").is_none());
        // Not in /etc/passwd: not known.
        assert_eq!(groups_of(4_000_000_000), None);
    }

    /// A backend found missing `distinct_identity` gets the warning too,
    /// not only a `process` one (B3).
    #[test]
    fn a_backend_found_missing_distinct_identity_gets_the_warning() {
        let dir = tempfile::tempdir().unwrap();
        let config = HubConfig::parse(&format!(
            "[server]\nhub_host = \"localhost\"\nlisten = \"127.0.0.1:8080\"\n\
             data_dir = \"{0}/data\"\nkeys_dir = \"{0}/keys\"\nallow_insecure_cookies = true\n\
             [content]\nmode = \"subdomain\"\ndomain = \"apps.test\"\n\
             [[interpreters.python]]\nversion = \"3.1\"\npath = \"/nonexistent/python3\"\n\
             [[backends]]\nname = \"default\"\nkind = \"test\"\ndefault = true\n",
            dir.path().display()
        ))
        .unwrap();
        let path = dir.path().join("hub.toml");
        std::fs::write(&path, "").unwrap();
        assert_eq!(writable_config_warning(&config, &path, &[]), None);
        let warning = writable_config_warning(&config, &path, &["default".to_owned()]).unwrap();
        assert!(
            warning.contains("found missing `distinct_identity`"),
            "{warning}"
        );
        assert!(warning.contains("can be changed"), "{warning}");
    }

    #[tokio::test]
    async fn the_testing_backend_is_named_first_with_every_protection_it_lacks() {
        let dir = tempfile::tempdir().unwrap();
        let (text, ok) = report(&process_config(dir.path(), "/nonexistent/python3")).await;
        assert!(
            text.starts_with("warning: TESTING ONLY: content is not isolated"),
            "{text}"
        );
        for protection in Protection::ALL {
            let line = text
                .lines()
                .find(|l| l.trim_start().starts_with(&format!("{protection}:")))
                .unwrap_or_else(|| panic!("{protection} is not reported:\n{text}"));
            assert!(line.contains("MISSING"), "{line}");
        }
        assert!(text.contains("provided by"), "{text}");
        // The interpreter and uv of this configuration do not exist.
        assert!(text.contains("python 3.1: NOT FOUND"), "{text}");
        assert!(text.contains("uv: NOT FOUND"), "{text}");
        assert!(!ok);
        assert!(text.trim_end().ends_with("problem(s) to fix"), "{text}");
    }

    /// [4.3-G, C138(6)] `check` looks at the images of a backend whose
    /// kind has them: each with its verdict, a note of what the
    /// configuration says otherwise, and as a problem each that cannot be
    /// used. Mutation caught: `check` that does not ask for the images.
    #[tokio::test]
    async fn check_looks_at_the_images() {
        use openseat_types::api::images::ImageState;
        let dir = tempfile::tempdir().unwrap();
        let config = process_config(dir.path(), "/nonexistent/python3");
        let fake = openseat_exec::fake::FakeBackend::new();
        let image = |name: &str, state: ImageState, id: Option<&str>| openseat_exec::FoundImage {
            name: name.into(),
            reference: format!("localhost/{name}:1"),
            id: id.map(str::to_owned),
            platform: (state == ImageState::Usable).then(|| openseat_exec::env::Platform {
                os: "debian".into(),
                os_version: "12".into(),
                arch: "x86_64".into(),
                libc: None,
            }),
            state,
            reason: (state != ImageState::Usable).then(|| "its self-test failed".to_owned()),
            interpreters: Default::default(),
            tools: Default::default(),
            r_platform: None,
            undecided: false,
            notes: Vec::new(),
            problems: Vec::new(),
            examined: true,
        };
        let mut good = image("good", ImageState::Usable, Some(&"a".repeat(64)));
        good.notes = vec!["the entry now gives its tools otherwise".into()];
        fake.set_images(vec![
            good,
            image("broken", ImageState::Unusable, Some(&"b".repeat(64))),
            image("absent", ImageState::Unusable, None),
        ]);
        let entry = config.default_backend().clone();
        let made = vec![(entry, Arc::new(fake.clone()) as Arc<dyn KindBackend>)];
        let (text, ok) = report_with(&config, &made).await;
        assert!(!ok);
        assert!(text.contains("images of backend `"), "{text}");
        assert!(
            text.contains("good (localhost/good:1): usable, id aaaaaaaaaaaa, debian 12 x86_64"),
            "{text}"
        );
        assert!(
            text.contains("note: the entry now gives its tools otherwise"),
            "{text}"
        );
        assert!(
            text.contains("PROBLEM: broken (localhost/broken:1): unusable, id bbbbbbbbbbbb"),
            "{text}"
        );
        assert!(
            text.contains("PROBLEM: absent (localhost/absent:1): missing, no id"),
            "{text}"
        );
    }

    /// A toolchain of `[[images]] rust` that cannot be used is a problem of
    /// its own under an image that stays usable.
    #[test]
    fn check_names_a_toolchain_that_cannot_be_used() {
        let image = openseat_exec::FoundImage {
            name: "good".into(),
            reference: "localhost/good:1".into(),
            id: Some("a".repeat(64)),
            platform: Some(openseat_exec::env::Platform::from_os_release(
                "ID=debian",
                "x86_64",
            )),
            state: openseat_types::api::images::ImageState::Usable,
            reason: None,
            interpreters: Default::default(),
            tools: Default::default(),
            r_platform: None,
            undecided: false,
            notes: Vec::new(),
            problems: vec!["the Rust toolchain `1.97` cannot be used: it is a proxy".into()],
            examined: true,
        };
        let (mut out, mut problems) = (String::new(), 0);
        images_of(&mut out, "containers", &Ok(vec![image]), &mut problems);
        assert_eq!(problems, 1, "{out}");
        assert!(out.contains("good (localhost/good:1): usable"), "{out}");
        assert!(
            out.contains("PROBLEM: the Rust toolchain `1.97` cannot be used"),
            "{out}"
        );
    }

    #[tokio::test]
    async fn an_r_interpreter_without_a_repository_is_a_problem_that_names_the_key() {
        let dir = tempfile::tempdir().unwrap();
        let base = process_config(dir.path(), "/nonexistent/python3");
        // Without R, nothing is said about R packages.
        assert!(r_repository_problem(&base).is_some());
        let (text, _) = report(&base).await;
        assert!(!text.contains("R packages:"), "{text}");

        let with_r = |repository: &str| {
            let mut config = base.clone();
            config.interpreters.r.push(Interpreter {
                version: "4.3.3".into(),
                path: "/nonexistent/bin/R".into(),
            });
            config.repositories.r = (!repository.is_empty()).then(|| repository.to_owned());
            config
        };
        let (text, ok) = report(&with_r("")).await;
        assert!(!ok);
        assert!(text.contains("`repositories.r` is not set"), "{text}");
        assert!(
            text.contains("/nonexistent/bin/Rscript is missing"),
            "{text}"
        );

        let problem = r_repository_problem(&with_r("http://cran.example/")).unwrap();
        assert!(problem.contains("is not an https URL"), "{problem}");
        let problem = r_repository_problem(&with_r("https://CRAN.example/cran/latest")).unwrap();
        assert!(problem.contains("`cran.example`"), "{problem}");
        assert!(problem.contains("repositories.allowed_hosts"), "{problem}");

        let mut good = with_r("https://cran.example/cran/latest");
        good.repositories.allowed_hosts.push("Cran.Example".into());
        assert_eq!(r_repository_problem(&good), None);
        let (text, _) = report(&good).await;
        assert!(
            text.contains("repository: https://cran.example/cran/latest (platform `noble`)"),
            "{text}"
        );
    }

    #[tokio::test]
    async fn a_repository_on_a_port_no_build_reaches_is_a_problem_that_names_the_key() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = process_config(dir.path(), "/nonexistent/python3");
        let port = "a build reaches port 443 only";
        config.repositories.hex = "https://hex.example:8443".into();
        config.repositories.cargo = "sparse+https://cargo.example:8443/".into();
        for (name, port) in [("one", ":443"), ("two", ":8443")] {
            config.repositories.cargo_registries.push(
                openseat_types::config::CargoRegistryConfig {
                    name: name.into(),
                    index: format!("sparse+https://{name}.example{port}/"),
                    token_file: None,
                },
            );
        }
        // Without a toolchain, nothing is said about its packages.
        let (text, _) = report(&config).await;
        assert!(!text.contains(port), "{text}");

        config.interpreters.rust.push(Interpreter {
            version: "1.97.0".into(),
            path: "/nonexistent/bin/cargo".into(),
        });
        config.interpreters.elixir.push(ElixirInterpreter {
            version: "1.18.4".into(),
            path: "/nonexistent/elixir".into(),
            erlang: "/nonexistent/erlang".into(),
            mix_home: "/nonexistent/mix".into(),
        });
        let (text, ok) = report(&config).await;
        assert!(!ok);
        let said: Vec<&str> = text.lines().filter(|l| l.contains(port)).collect();
        assert_eq!(said.len(), 3, "{text}");
        for (line, start, vendored) in [
            (
                said[0],
                "`repositories.cargo` is `sparse+https://cargo.example:8443/`",
                true,
            ),
            (
                said[1],
                "`repositories.cargo_registries[1].index` is `sparse+https://two.example:8443/`",
                true,
            ),
            (
                said[2],
                "`repositories.hex` is `https://hex.example:8443`",
                false,
            ),
        ] {
            assert!(line.starts_with(&format!("  PROBLEM: {start}")), "{line}");
            assert!(line.contains("reverse proxy"), "{line}");
            assert_eq!(
                line.contains("vendored packages still builds"),
                vendored,
                "{line}"
            );
        }

        // `repositories.r` says the same.
        config.repositories.r = Some("https://cran.example:8443/cran".into());
        let problem = r_repository_problem(&config).unwrap();
        assert!(problem.contains(port), "{problem}");
        assert!(
            problem.starts_with("`repositories.r` is `https://cran.example:8443/cran`"),
            "{problem}"
        );
    }

    /// A helper that answers one `probe` with `checks`, on a socket in
    /// `dir`, and the systemd backend that asks it.
    fn backend_with_probe_answer(
        dir: &Path,
        checks: Vec<ProbeCheck>,
    ) -> (HubConfig, Vec<startup::Made>) {
        backend_with_probe_answer_and(dir, checks, |_| None)
    }

    /// As [`backend_with_probe_answer`], with the answer to each request
    /// after the probe. `None`: the helper hangs up.
    fn backend_with_probe_answer_and(
        dir: &Path,
        checks: Vec<ProbeCheck>,
        then: impl Fn(
            &openseat_types::helper_protocol::Request,
        ) -> Option<openseat_types::helper_protocol::Outcome>
        + Send
        + 'static,
    ) -> (HubConfig, Vec<startup::Made>) {
        use openseat_types::helper_protocol::{
            Outcome, Reply, Request, Response, read_frame, write_frame,
        };
        let socket = dir.join("helper.sock");
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        std::thread::spawn(move || {
            let (mut connection, _) = listener.accept().unwrap();
            let request: Request = read_frame(&mut connection).unwrap();
            assert_eq!(request.operation.name(), "probe");
            let response = Response {
                version: request.version,
                id: request.id,
                outcome: Outcome::Ok {
                    reply: Reply::Probes { checks },
                },
            };
            write_frame(&mut connection, &response).unwrap();
            for connection in listener.incoming() {
                let mut connection = connection.unwrap();
                let request: Request = read_frame(&mut connection).unwrap();
                if let Some(outcome) = then(&request) {
                    let response = Response {
                        version: request.version,
                        id: request.id,
                        outcome,
                    };
                    write_frame(&mut connection, &response).unwrap();
                }
            }
        });
        let config = HubConfig::parse(&format!(
            "[server]\nhub_host = \"hub.example.com\"\nlisten = \"127.0.0.1:8080\"\n\
             data_dir = \"{0}/data\"\nkeys_dir = \"{0}/keys\"\n\
             [content]\nmode = \"subdomain\"\ndomain = \"apps.test\"\n\
             [isolation]\nuid_range = [61184, 61999]\n\
             [tools]\nuv = \"{0}/no-uv\"\n\
             [[interpreters.python]]\nversion = \"3.1\"\npath = \"/nonexistent/python3\"\n",
            dir.display()
        ))
        .unwrap();
        let backend = openseat_exec::systemd::SystemdBackend::new(
            config::layout(&config),
            openseat_exec::systemd::helper_client::HelperClient::new(socket),
            config::build_settings(&config),
        );
        let entry = config.default_backend().clone();
        (
            config,
            vec![(entry, Arc::new(backend) as Arc<dyn KindBackend>)],
        )
    }

    /// A probe's answer in which every protection is refused for
    /// instances and for builds, except that `memory` has `outcome`.
    fn probe_answer(outcome: ProbeOutcome) -> Vec<ProbeCheck> {
        use openseat_types::helper_protocol::ProbeScope;
        let mut checks = Vec::new();
        for protection in Protection::ALL {
            for scope in [ProbeScope::Instances, ProbeScope::Builds] {
                checks.push(ProbeCheck {
                    name: format!("{protection}-{scope:?}").to_lowercase(),
                    protection,
                    scope,
                    outcome: ProbeOutcome::Refused,
                    detail: "refused".to_owned(),
                });
            }
        }
        checks.push(ProbeCheck {
            name: "memory".to_owned(),
            protection: Protection::ResourceLimits,
            scope: ProbeScope::Instances,
            outcome,
            detail: "not attempted: the probe unit ended before it made this attempt".to_owned(),
        });
        checks
    }

    #[tokio::test]
    async fn an_attempt_that_was_not_made_is_said_so_plainly_and_the_check_does_not_pass() {
        let dir = tempfile::tempdir().unwrap();
        let (config, handle) =
            backend_with_probe_answer(dir.path(), probe_answer(ProbeOutcome::NotAttempted));
        let (text, ok) = report_with(&config, &handle).await;
        assert!(!ok, "{text}");
        // Counted neither as attempted nor as refused.
        assert!(
            text.contains("attempted 12 forbidden actions in probe units; 12 were refused"),
            "{text}"
        );
        assert!(text.contains("1 more were NOT ATTEMPTED"), "{text}");
        let listed = text
            .split("not attempted (nothing is known; not counted as refused):")
            .nth(1)
            .unwrap_or_else(|| panic!("no list of what was not attempted:\n{text}"));
        assert!(
            listed.contains("memory (resource_limits, Instances): not attempted: the probe unit"),
            "{text}"
        );
        // It is not listed as an action that succeeded.
        assert!(!text.contains("attempts that were not refused:"), "{text}");
        // The protection it tests is not called present, and the others are.
        let line = |name: &str| {
            text.lines()
                .find(|l| l.trim_start().starts_with(&format!("{name}:")))
                .unwrap_or_else(|| panic!("{name} is not reported:\n{text}"))
                .to_owned()
        };
        let limits = line("resource_limits");
        // Undecided for want of an attempt: pending, neither present nor
        // missing.
        assert!(limits.contains("instances PENDING"), "{limits}");
        assert!(limits.contains("`memory` was not attempted"), "{limits}");
        assert!(line("fs_isolation").contains("instances present (tested)"));
    }

    #[tokio::test]
    async fn a_reason_many_attempts_share_is_given_once() {
        use openseat_types::helper_protocol::ProbeScope;
        let dir = tempfile::tempdir().unwrap();
        let why = "not attempted: the network namespace of `openseat-p-x-first.service` could \
                   not be made: pasta said: \"Couldn't open network namespace\"";
        let mut answer = probe_answer(ProbeOutcome::Refused);
        for name in ["connect-loopback", "listen-tcp"] {
            answer.push(ProbeCheck {
                name: name.to_owned(),
                protection: Protection::NetworkPolicy,
                scope: ProbeScope::Instances,
                outcome: ProbeOutcome::NotAttempted,
                detail: why.to_owned(),
            });
        }
        let (config, handle) = backend_with_probe_answer(dir.path(), answer);
        let (text, ok) = report_with(&config, &handle).await;
        assert!(!ok, "{text}");
        // Once where the protection is judged, once in the list.
        assert_eq!(text.matches(why).count(), 2, "{text}");
        assert!(
            text.contains(&format!(
                "`connect-loopback`, `listen-tcp` were not attempted: {why}"
            )),
            "{text}"
        );
        assert!(
            text.contains(&format!(
                "connect-loopback (network_policy, Instances): {why}"
            )),
            "{text}"
        );
        assert!(
            text.contains("listen-tcp (network_policy, Instances): the same reason as above"),
            "{text}"
        );
    }

    #[tokio::test]
    async fn a_probe_in_which_every_attempt_was_made_and_refused_has_no_such_problem() {
        let dir = tempfile::tempdir().unwrap();
        let (config, handle) =
            backend_with_probe_answer(dir.path(), probe_answer(ProbeOutcome::Refused));
        let (text, _) = report_with(&config, &handle).await;
        assert!(
            text.contains("attempted 13 forbidden actions in probe units; 13 were refused"),
            "{text}"
        );
        assert!(!text.to_lowercase().contains("not attempted"), "{text}");
        // Nothing of the six protections is a problem; what is left is
        // this test's configuration, whose interpreter and uv do not exist.
        assert!(!text.contains("REQUIRED by isolation.require"), "{text}");
    }

    #[tokio::test]
    async fn a_file_that_does_not_parse_names_the_key() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hub.toml");
        std::fs::write(&path, "[server]\nlisten = \"127.0.0.1:1\"\n").unwrap();
        let (text, ok) = run(&path).await;
        assert!(!ok);
        assert!(text.contains("server.hub_host"), "{text}");
    }

    #[test]
    fn notifications_through_an_outbound_proxy_are_warned_about() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = process_config(dir.path(), "/usr/bin/python3");
        // Off, or without a proxy: nothing to say.
        config.server.outbound_proxy = Some("http://proxy.example.com:3128".into());
        assert_eq!(notifications_proxy_warning(&config), None);
        config.server.outbound_proxy = None;
        config.notifications.enabled = true;
        assert_eq!(notifications_proxy_warning(&config), None);
        config.server.outbound_proxy = Some("http://proxy.example.com:3128".into());
        let warning = notifications_proxy_warning(&config).unwrap();
        assert!(warning.contains("server.outbound_proxy"), "{warning}");
        assert!(warning.contains("private"), "{warning}");
    }

    #[test]
    fn an_outbound_proxy_is_warned_about() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = process_config(dir.path(), "/usr/bin/python3");
        assert_eq!(outbound_proxy_warning(&config), None);
        config.server.outbound_proxy = Some("http://proxy.example.com:3128".into());
        let warning = outbound_proxy_warning(&config).unwrap();
        assert!(warning.contains("server.outbound_proxy"), "{warning}");
        assert!(warning.contains("private address"), "{warning}");
    }

    /// The parts of a report that the probe decides: the warnings above
    /// it, and each backend's section.
    fn probed_parts(text: &str) -> String {
        let mut out = String::new();
        for line in text
            .lines()
            .take_while(|l| !l.starts_with("configuration:"))
        {
            if line.starts_with("warning:") {
                out.push_str(line);
                out.push('\n');
            }
        }
        let mut within = false;
        for line in text.lines() {
            if line.starts_with("backend `") {
                within = true;
            } else if !line.starts_with(' ') {
                within = false;
            }
            if within {
                out.push_str(line);
                out.push('\n');
            }
        }
        out
    }

    /// [4.1-B] C48: on an installation of one `systemd` backend, `check`
    /// says what it said before the set of backends, byte for byte. The
    /// expected text was written by the Hub of stage 4.1-A, for each
    /// outcome of the probe's `memory` attempt; since C139(2) it has the
    /// runs' column on each protection's line, the line of why the runs
    /// reuse the instances' attempts, and the runs' line of a required
    /// protection missing, and nothing else changed.
    #[tokio::test]
    async fn the_report_of_one_systemd_backend_is_as_before_the_set_of_backends() {
        let mut got = String::new();
        for outcome in [
            ProbeOutcome::Refused,
            ProbeOutcome::Allowed,
            ProbeOutcome::Unknown,
            ProbeOutcome::NotAttempted,
        ] {
            let dir = tempfile::tempdir().unwrap();
            let (config, made) = backend_with_probe_answer(dir.path(), probe_answer(outcome));
            let (text, ok) = report_with(&config, &made).await;
            got.push_str(&format!("=== {outcome:?} ok={ok}\n"));
            got.push_str(&probed_parts(&text));
        }
        let expected = include_str!("../tests/fixtures/check-one-systemd-backend.txt");
        assert_eq!(got, expected);
    }

    /// [C136(3)] `check` shows the likeness of the nodes: which member's
    /// values are the cluster's, what another member differs in, that a
    /// member of a release before the piece is not compared, and what
    /// this host's own configuration differs in. The keys of this host
    /// are read, never made.
    #[tokio::test]
    async fn check_shows_the_likeness_of_the_nodes() {
        use openseat_store::model::{HostMark, Member, MemberState, Millis, NodeId, Release};
        let member = |name: &str, created_at: Millis, items: &[(&str, &str)]| Member {
            id: NodeId(name.into()),
            name: name.into(),
            release: Release {
                text: "1".into(),
                serial: 1,
            },
            platform: "p".into(),
            fingerprints: items
                .iter()
                .map(|(item, value)| ((*item).to_owned(), (*value).to_owned()))
                .collect(),
            host: HostMark {
                boot_id: "b".into(),
                lock_dev: 1,
                lock_ino: 1,
                pid: 1,
                process_started: 1,
            },
            proof: "x".into(),
            seen_by: None,
            state: MemberState::Active,
            created_at,
            ended_at: None,
            ended_why: None,
            last_beat_at: None,
            cleaned_at: None,
            drain_deadline: None,
            drained_at: None,
        };
        fn items(found: &std::collections::BTreeMap<String, String>) -> Vec<(&str, &str)> {
            found
                .iter()
                .map(|(item, value)| (item.as_str(), value.as_str()))
                .collect()
        }
        let dir = tempfile::tempdir().unwrap();
        let config = process_config(dir.path(), "/usr/bin/python3");
        // The keys of this host exist, as after a start; `check` reads
        // them and makes nothing.
        openseat_secrets::Keys::load_or_create(&config.server.keys_dir).unwrap();
        let ours = own_fingerprints(&config).await.unwrap();
        assert!(ours.contains_key("data_dir"), "{ours:?}");
        let mut other = ours.clone();
        other.insert("data_dir".to_owned(), "another value".to_owned());
        other.insert("shown.release".to_owned(), "another value".to_owned());
        // The oldest active member is of a release before the piece: it
        // is not the reference, and it is said not to be compared.
        let rows = vec![
            (member("older", 1, &[]), None),
            (member("first", 2, &items(&ours)), None),
            (member("second", 3, &items(&other)), None),
        ];
        let mut out = String::new();
        let mut problems = 0u32;
        check_likeness(&mut out, &config, &rows, &mut problems).await;
        assert!(
            out.contains("likeness: the node `first` is what every other node must match"),
            "{out}"
        );
        assert!(
            out.contains("warning: the member `older` records no fingerprints"),
            "{out}"
        );
        assert!(
            out.contains("PROBLEM (data_dir): the member `second` differs"),
            "{out}"
        );
        assert!(
            out.contains("warning (shown.release): the member `second` differs"),
            "{out}"
        );
        // This host's configuration is the reference's own.
        assert!(!out.contains("this host's configuration differs"), "{out}");
        assert_eq!(problems, 1, "{out}");

        // Where no member records fingerprints, nothing is compared.
        let rows = vec![(member("older", 1, &[]), None)];
        let mut out = String::new();
        let mut problems = 0u32;
        check_likeness(&mut out, &config, &rows, &mut problems).await;
        assert!(
            out.contains("likeness: no active member records fingerprints"),
            "{out}"
        );
        assert_eq!(problems, 0, "{out}");

        // A host whose keys are not there says so, and gets no keys.
        let bare = tempfile::tempdir().unwrap();
        let config = process_config(bare.path(), "/usr/bin/python3");
        let rows = vec![(member("first", 2, &items(&ours)), None)];
        let mut out = String::new();
        let mut problems = 0u32;
        check_likeness(&mut out, &config, &rows, &mut problems).await;
        assert!(
            out.contains("warning: the likeness of this host is not read"),
            "{out}"
        );
        assert_eq!(problems, 0, "{out}");
        assert!(!config.server.keys_dir.exists(), "check made keys");
    }

    /// [FE-37] `check` warns when the certificate of `server.tls_cert` does not
    /// name the dashboard's host, and says nothing when it does.
    #[tokio::test]
    async fn a_certificate_without_the_dashboards_name_is_warned_of() {
        let dir = tempfile::tempdir().unwrap();
        let write = |stem: &str, names: &[&str]| {
            let made = rcgen::generate_simple_self_signed(
                names.iter().map(|n| (*n).to_owned()).collect::<Vec<_>>(),
            )
            .unwrap();
            let cert = dir.path().join(format!("{stem}.pem"));
            std::fs::write(&cert, made.cert.pem()).unwrap();
            cert
        };
        let mut config = HubConfig::parse(include_str!("../../openseat-types/hub.example.toml"))
            .expect("the example parses");
        let host = config.dashboard.served_host().expect("on").to_owned();
        let db = DbRead::Sqlite(dir.path().join("none.db"));
        let lines = |config: &HubConfig| {
            let mut out = String::new();
            let mut problems = 0;
            let config = config.clone();
            let db = &db;
            async move {
                check_dashboard(&mut out, &config, db, &mut problems).await;
                out
            }
        };
        let words = format!("does not name `{host}`");
        config.server.tls_cert = Some(write("hub-only", &["hub.example.com"]));
        assert!(lines(&config).await.contains(&words));
        config.server.tls_cert = Some(write("both", &["hub.example.com", host.as_str()]));
        assert!(!lines(&config).await.contains(&words));
    }
}
