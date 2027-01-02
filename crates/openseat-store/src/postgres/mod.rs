//! The Postgres implementation (stage 5, milestone 5.1): one schema in a
//! database that the operator runs, used by one Hub at a time.
//!
//! What it keeps that SQLite keeps by having one writer, it keeps with a
//! guard taken first in each transaction that reads, decides and writes,
//! as [`kinds::KINDS`] lists per method. Every write runs in the retry
//! wrapper of [`tx`]. Every statement is a text written in the source, and
//! every value a bound parameter.
//!
//! Connecting follows P1 to P5 of the design: options are built field by
//! field and never from the environment, `~/.pgpass` is never read, the
//! password is never formatted, and a database error becomes the store's
//! own text with its SQLSTATE, without the server's detail, which can hold
//! a row's values.

#[macro_use]
pub mod tx;

mod accounts;
mod addresses;
mod backends;
mod cargo_caches;
pub mod copy;
mod dashboard;
mod deploys;
mod environments;
mod events;
mod foreign;
mod galaxies;
mod generated;
mod hooks;
mod host_accounts;
mod hub_socket;
mod images;
mod installation;
mod integrations;
pub mod kinds;
mod leases;
mod mail;
mod members;
mod migrate;
mod notify;
mod placement;
mod providers;
mod rebuilds;
mod remains;
mod remote;
mod report;
mod reviews;
pub(crate) mod roles;
mod runs;
mod saml;
mod schedules;
mod schema;
mod sessions;
mod spaces;
mod variants;
mod volumes;

pub use copy::PgImport;
pub use leases::{
    HubLease, LeftMark, MEMBER_CHECK, MEMBER_GATE_ALONE, MEMBER_GATE_SHARED, MembersRule,
    NAMED_LEASE_CHECK, new_copy_id,
};
pub use members::{LOCK_PLACEMENT, PgMemberHold};
pub use report::ServerReport;
#[cfg(feature = "race-hooks")]
pub use tx::{Fault, Pause, Point, Statement};

use crate::model::Millis;
use crate::repo::{StoreError, StoreResult};
use sqlx::postgres::{
    PgArguments, PgConnectOptions, PgConnection, PgPool, PgPoolOptions, PgRow, PgSslMode,
};
use sqlx::{ConnectOptions, Connection, Row};
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

/// The environment variables sqlx reads into connection options even when
/// every option is set by hand (E-4). The store refuses to open while one
/// is set, so that none of them reaches a connection.
pub const PG_VARIABLES: [&str; 13] = [
    "PGHOST",
    "PGHOSTADDR",
    "PGPORT",
    "PGUSER",
    "PGPASSWORD",
    "PGPASSFILE",
    "PGDATABASE",
    "PGSSLMODE",
    "PGSSLROOTCERT",
    "PGSSLCERT",
    "PGSSLKEY",
    "PGAPPNAME",
    "PGOPTIONS",
];

/// The oldest server the schema runs on: 15, for `NULLS NOT DISTINCT`.
pub const OLDEST_SERVER: i32 = 150_000;

/// A password, held for the life of the pool, which may connect again at
/// any time. It is never formatted: its `Debug` names no character of it.
pub struct Password(String);

impl Password {
    pub fn new(password: String) -> Password {
        Password(password)
    }
}

impl std::fmt::Debug for Password {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Password(hidden)")
    }
}

/// How the connection is protected (P2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TlsMode {
    /// The server's certificate chains to a trusted CA and names the host.
    VerifyFull,
    /// The certificate chains to a trusted CA. Its names are checked too:
    /// with sqlx 0.8.6 and rustls 0.23 a certificate for another name is
    /// refused, as by `VerifyFull`. sqlx lets through only rustls's older
    /// name error, and this rustls reports a newer one. A test pins this.
    VerifyCa,
    /// No TLS: only for a Unix socket directory.
    Disable,
}

impl TlsMode {
    pub fn as_str(self) -> &'static str {
        match self {
            TlsMode::VerifyFull => "verify-full",
            TlsMode::VerifyCa => "verify-ca",
            TlsMode::Disable => "disable",
        }
    }
}

/// A client certificate and its key, as PEM files.
pub struct ClientCertificate {
    pub cert: PathBuf,
    pub key: PathBuf,
}

/// Where the database is and how to use it. Filled from the Hub's
/// `[database]` table; it has no `Debug`, since it holds the password.
pub struct PgSettings {
    /// A host name or address, or the absolute path of a Unix socket
    /// directory.
    pub host: String,
    pub port: u16,
    /// The database.
    pub name: String,
    /// The role.
    pub user: String,
    /// The schema the role's `search_path` must name, alone. Never written
    /// into SQL.
    pub schema: String,
    /// The password, read from its file by the caller; none for
    /// certificate or socket sign-in.
    pub password: Option<Password>,
    pub tls: TlsMode,
    /// The trusted CAs, added to the system's. The system's are read
    /// from its store, or, as OpenSSL does, from `SSL_CERT_FILE` and
    /// `SSL_CERT_DIR` alone when either is set in the Hub's environment.
    pub ca: Option<PathBuf>,
    pub client: Option<ClientCertificate>,
    /// Connections in all, at least 3: one for the `hub` lease, and of the
    /// rest a fifth for background work and the others for requests (12,
    /// 3 and 1 of the default 16).
    pub pool_size: u32,
    /// To connect, and to wait for a free connection.
    pub connect_timeout: Duration,
    /// Sent at connection; the store's own limit on a call is this and 5 s.
    pub statement_timeout: Duration,
    /// Sent at connection: how long a guard waits.
    pub lock_timeout: Duration,
    /// Names this process (C56): every connection carries it in
    /// `application_name`, and the `hub` lease beside its holder. The
    /// process's own, [`crate::process_identity`], unless a test gives each
    /// of its stores one of their own.
    pub identity: String,
}

impl PgSettings {
    /// The settings with the defaults of the design (§1, Configuration)
    /// for a server at `host`.
    pub fn new(host: impl Into<String>) -> PgSettings {
        PgSettings {
            host: host.into(),
            port: 5432,
            name: "openseat".to_owned(),
            user: "openseat_hub".to_owned(),
            schema: "openseat".to_owned(),
            password: None,
            tls: TlsMode::VerifyFull,
            ca: None,
            client: None,
            pool_size: 16,
            connect_timeout: Duration::from_secs(5),
            statement_timeout: Duration::from_secs(30),
            lock_timeout: Duration::from_secs(5),
            identity: crate::process_identity().to_owned(),
        }
    }

    /// What may be logged about the connection: host, port, database,
    /// role and TLS mode (P5).
    pub fn describe(&self) -> String {
        format!(
            "postgres host {} port {} database {} role {} schema {} tls {}",
            self.host,
            self.port,
            self.name,
            self.user,
            self.schema,
            self.tls.as_str()
        )
    }
}

/// Which pool a store's calls use (C42).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Lane {
    Requests,
    Background,
}

struct Inner {
    requests: PgPool,
    background: PgPool,
    /// For the `hub` lease's own connection. Never formatted.
    options: PgConnectOptions,
    /// The limit on one call: the statement timeout and 5 s (C42).
    client_timeout: Duration,
    connect_timeout: Duration,
    /// What advisory keys are computed from (C36): the installation's id,
    /// read once migration 20 has made it; the schema's name before.
    installation: std::sync::OnceLock<String>,
    /// The schema, which every connection's `search_path` gives alone.
    schema: Arc<str>,
    /// This process's identity (C56).
    identity: Arc<str>,
    /// The fence of the store's own handle, the one it was opened with:
    /// what keeps its writes from being sent without the `hub` lease
    /// (C56), and what refuses them once the store holds a member (C108).
    base: Arc<leases::Fence>,
    /// For tests: how far the clock of the local deadlines is ahead of
    /// [`crate::lease_clock`], in ms.
    #[cfg(feature = "race-hooks")]
    clock_ahead: std::sync::atomic::AtomicI64,
    /// Set by a test that shows the server-side fence alone (C57(7)): a
    /// take then leaves the sessions of the holder before as they are.
    keeps_sessions: std::sync::atomic::AtomicBool,
    #[cfg(feature = "race-hooks")]
    hooks: tx::Hooks,
}

/// A store over one schema of a Postgres database: a handle. The handle
/// a store is opened with writes as in 5.1, under the `hub` lease if one
/// is taken. [`PgStore::as_member`] gives a handle that writes "as" a
/// member, and [`PgStore::under`] one whose writes are also checked
/// against a named lease (C96, C5). Clones of a handle share its fence;
/// two handles do not.
#[derive(Clone)]
pub struct PgStore {
    inner: Arc<Inner>,
    lane: Lane,
    /// What this handle's writes are fenced by.
    fence: Arc<leases::Fence>,
    /// The leases this handle writes under.
    under: Arc<Vec<crate::model::LeaseHeld>>,
}

/// Refuses settings that the store does not use from the environment.
fn refuse_environment() -> StoreResult<()> {
    match PG_VARIABLES
        .iter()
        .find(|name| std::env::var_os(name).is_some())
    {
        None => Ok(()),
        Some(name) => Err(StoreError::Unsupported(format!(
            "the environment variable {name} is set; the Hub takes no database setting from \
             the environment: unset it"
        ))),
    }
}

/// The `application_name` of every connection of the process `identity`
/// names (C56): a Hub that takes the `hub` lease from another ends the
/// other's sessions by it.
pub(crate) fn application_name(identity: &str) -> String {
    format!("openseat-hub {identity}")
}

/// The connection options: every field set from `settings`, none from the
/// environment or `~/.pgpass`; statements never logged.
fn options(settings: &PgSettings) -> StoreResult<PgConnectOptions> {
    refuse_environment()?;
    let socket = settings.host.starts_with('/');
    if settings.tls == TlsMode::Disable && !socket {
        return Err(StoreError::Unsupported(
            "TLS may be disabled only for a Unix socket directory; the host is not one".to_owned(),
        ));
    }
    let millis = |d: Duration| d.as_millis().to_string();
    let mut options = PgConnectOptions::new_without_pgpass()
        .host(&settings.host)
        .port(settings.port)
        .username(&settings.user)
        .database(&settings.name)
        .application_name(&application_name(&settings.identity))
        .ssl_mode(match settings.tls {
            // `verify-ca` checks the certificate's name too, as it always
            // did: sqlx before 0.9 did so whatever its mode, and the
            // documentation says it. sqlx's own `VerifyCa` takes a
            // certificate for any name now.
            TlsMode::VerifyFull | TlsMode::VerifyCa => PgSslMode::VerifyFull,
            TlsMode::Disable => PgSslMode::Disable,
        })
        .options([
            ("statement_timeout", millis(settings.statement_timeout)),
            ("lock_timeout", millis(settings.lock_timeout)),
            ("idle_in_transaction_session_timeout", "60000".to_owned()),
            // Every session is read-only by default (C58(4)): only the
            // store's fenced transaction (`Tx`), the migrations, the
            // lease's own transactions and the copy begin `READ WRITE`,
            // so the server itself refuses a write sent outside them.
            ("default_transaction_read_only", "on".to_owned()),
            ("default_transaction_isolation", "read committed".to_owned()),
        ])
        .log_statements(log::LevelFilter::Off)
        .log_slow_statements(log::LevelFilter::Off, Duration::from_secs(1));
    if let Some(password) = &settings.password {
        options = options.password(&password.0);
    }
    if let Some(ca) = &settings.ca {
        options = options.ssl_root_cert(ca);
    }
    if let Some(client) = &settings.client {
        options = options
            .ssl_client_cert(&client.cert)
            .ssl_client_key(&client.key);
    }
    Ok(options)
}

/// `options` for a connection that is made now. sqlx 0.9 reads the trusted
/// CAs and the client's certificate and key once and keeps them with the
/// options; every connection is to read them again, as with sqlx 0.8, so
/// that a certificate renewed in its file is used, and a CA taken out of
/// its file is no longer trusted, without a restart of the Hub.
pub(crate) fn for_a_new_connection(options: &PgConnectOptions) -> PgConnectOptions {
    // Setting a TLS option, even to what it was, drops what was kept.
    options.clone().ssl_mode(options.get_ssl_mode())
}

/// What the start checks read, in one statement (`$1` the schema).
const START_CHECKS: &str = "SELECT current_setting('server_version_num')::integer AS version,
        current_setting('server_version') AS version_text,
        current_setting('server_encoding') AS encoding,
        current_setting('default_transaction_isolation') AS isolation,
        (SELECT rolsuper FROM pg_roles WHERE rolname = current_user) AS superuser,
        current_user::text AS role,
        current_schemas(false)::text[] AS schemas,
        current_setting('search_path') AS search_path,
        (SELECT pg_get_userbyid(nspowner)::text FROM pg_namespace WHERE nspname = $1) AS owner,
        EXISTS (SELECT 1 FROM pg_collation WHERE collname = 'C') AS byte_order";

/// The schemas a new connection's `search_path` gives.
const SEARCH_PATH: &str = "SELECT current_schemas(false)::text[] AS schemas, current_setting('search_path') AS search_path";

/// The connections of the requests' pool and of the background pool for
/// `pool_size` in all: the `hub` lease's own connection is one of them;
/// of the rest, a fifth is kept for background work: 12, 3 and 1 of 16.
pub(crate) fn split_pool(pool_size: u32) -> (u32, u32) {
    let pooled = pool_size.max(3) - 1;
    let background = (pooled / 5).max(1);
    (pooled - background, background)
}

/// Refuses a server older than 15.
pub(crate) fn supported_version(number: i32, text: &str) -> StoreResult<()> {
    if number < OLDEST_SERVER {
        return Err(StoreError::Unsupported(format!(
            "the server is PostgreSQL {text}; the Hub needs 15 or newer"
        )));
    }
    Ok(())
}

/// The names of a `search_path` setting, without their quotes.
fn path_names(setting: &str) -> Vec<String> {
    setting
        .split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(
            |name| match name.strip_prefix('"').and_then(|n| n.strip_suffix('"')) {
                Some(quoted) => quoted.replace("\"\"", "\""),
                None => name.to_owned(),
            },
        )
        .collect()
}

/// Refuses a `search_path` that names anything but the schema, or gives
/// anything but it (C46). Both are read: `current_schemas` leaves out a
/// schema that does not exist yet, which could be made later.
fn only_the_schema(schemas: &[String], setting: &str, schema: &str) -> StoreResult<()> {
    let names = path_names(setting);
    if schemas.len() == 1 && schemas[0] == schema && names.len() == 1 && names[0] == schema {
        return Ok(());
    }
    Err(StoreError::Unsupported(format!(
        "the role's search_path is `{setting}` and gives the schemas {schemas:?}; it must name \
         `{schema}` alone: ALTER ROLE <role> SET search_path = {schema}"
    )))
}

/// Refuses a connection whose `search_path` gives anything but the
/// schema (C46).
pub(crate) async fn check_search_path(conn: &mut PgConnection, schema: &str) -> StoreResult<()> {
    let (schemas, setting): (Vec<String>, String) = sqlx::query_as(SEARCH_PATH)
        .fetch_one(&mut *conn)
        .await
        .map_err(map_error)?;
    only_the_schema(&schemas, &setting, schema)
}

/// The checks of a new store (P3, C24, C46): the server's version and
/// encoding, a role that is not a superuser and owns the schema, which its
/// search path gives alone.
async fn start_checks(conn: &mut PgConnection, schema: &str) -> StoreResult<()> {
    let row = sqlx::query(START_CHECKS)
        .bind(schema)
        .fetch_one(&mut *conn)
        .await
        .map_err(map_error)?;
    let version: i32 = get(&row, "version")?;
    let version_text: String = get(&row, "version_text")?;
    supported_version(version, &version_text)?;
    if get::<Option<bool>, _>(&row, "superuser")?.unwrap_or(false) {
        return Err(StoreError::Unsupported(
            "the role is a superuser; the Hub uses a role that only owns its schema".to_owned(),
        ));
    }
    let encoding: String = get(&row, "encoding")?;
    if encoding != "UTF8" {
        return Err(StoreError::Unsupported(format!(
            "the database's encoding is {encoding}; the Hub needs UTF8"
        )));
    }
    if !get::<bool, _>(&row, "byte_order")? {
        return Err(StoreError::Unsupported(
            "the database has no collation \"C\", which orders text by its bytes".to_owned(),
        ));
    }
    let isolation: String = get(&row, "isolation")?;
    if isolation != "read committed" {
        return Err(StoreError::Unsupported(format!(
            "transactions start at {isolation}; the store needs read committed"
        )));
    }
    let role: String = get(&row, "role")?;
    match get::<Option<String>, _>(&row, "owner")? {
        None => {
            return Err(StoreError::Unsupported(format!(
                "there is no schema `{schema}` in the database; create it, owned by the role"
            )));
        }
        Some(owner) if owner != role => {
            return Err(StoreError::Unsupported(format!(
                "the schema `{schema}` is owned by another role; the role `{role}` must own it"
            )));
        }
        Some(_) => {}
    }
    only_the_schema(
        &get::<Vec<String>, _>(&row, "schemas")?,
        &get::<String, _>(&row, "search_path")?,
        schema,
    )
}

/// Why a new connection was refused, carried through sqlx's error.
#[derive(Debug)]
struct Refused(String);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Refused {}

/// Which migrations [`PgStore::open_with`] applies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Migrations {
    /// Every pending one.
    All,
    /// Every one when the schema has no table, and none otherwise: what a
    /// Hub does before it takes the `hub` lease (C44).
    IfEmpty,
    /// None: for `check`, which reads only.
    None,
    /// None, and a schema that a release more than one ahead migrated is
    /// not refused: for `check --upgrade`, which says what a start would
    /// do (piece 5.2e2).
    Inspect,
}

/// The migrations, under the client's limit on all of them (C42).
async fn migrate_within_limit(
    conn: &mut PgConnection,
    schema: &str,
    now: Millis,
    fence: Option<&leases::Fence>,
    adopt: Option<&str>,
    only_new: bool,
) -> StoreResult<()> {
    tokio::time::timeout(
        migrate::MIGRATION_LIMIT,
        migrate::migrate(conn, schema, now, fence, adopt, only_new),
    )
    .await
    .map_err(|_| {
        StoreError::Unavailable(format!(
            "the migration did not end within {} minutes",
            migrate::MIGRATION_LIMIT.as_secs() / 60
        ))
    })?
}

impl PgStore {
    /// The number of the newest migration this release knows; the same as
    /// SQLite's.
    pub const SCHEMA_VERSION: i64 = migrate::SCHEMA_VERSION;
    /// The number of the record that a Hub outside the cluster uses the
    /// database (stage 6, 6.4-J).
    pub const OUTSIDE_RECORD: i64 = migrate::OUTSIDE_RECORD;

    /// The numbers of the migrations this release applies, in order.
    pub fn migration_numbers() -> Vec<i64> {
        migrate::MIGRATIONS.iter().map(|(n, _)| *n).collect()
    }

    /// What `check --upgrade` reads: the migrations the schema records,
    /// with the release of each, and the members that are not ended.
    pub async fn upgrade_facts(&self) -> StoreResult<crate::releases::DatabaseFacts> {
        use sqlx::Row;
        let mut conn = self.connection().await?;
        let recorded = migrate::recorded_with_releases(&mut conn).await?;
        let has_members: bool = sqlx::query_scalar("SELECT to_regclass('nodes') IS NOT NULL")
            .fetch_one(&mut *conn)
            .await
            .map_err(map_error)?;
        // A narrow read: a schema older or newer than this release's has
        // other columns in `nodes` and, from a newer release, states this
        // one does not know; neither stops the read.
        let mut members = Vec::new();
        if has_members {
            let rows = sqlx::query(
                "SELECT name, release, release_serial, state FROM nodes
                 WHERE ended_at IS NULL ORDER BY created_at, id",
            )
            .fetch_all(&mut *conn)
            .await
            .map_err(map_error)?;
            for row in rows {
                let serial: i64 = row.try_get("release_serial").map_err(map_error)?;
                members.push(crate::releases::MemberFact {
                    name: row.try_get("name").map_err(map_error)?,
                    release: row.try_get("release").map_err(map_error)?,
                    serial: u32::try_from(serial).unwrap_or(u32::MAX),
                    state: row.try_get("state").map_err(map_error)?,
                });
            }
        }
        drop(conn);
        Ok(crate::releases::DatabaseFacts { recorded, members })
    }

    /// Opens the store: connects as `settings` say, checks the server and
    /// the role, and applies pending migrations under the migration lock.
    ///
    /// [`StoreError::Unsupported`] for a server, role, schema or
    /// environment the store does not use; [`StoreError::Unavailable`]
    /// when the server cannot be reached or was migrated by a newer
    /// release.
    pub async fn open(settings: &PgSettings, now: Millis) -> StoreResult<PgStore> {
        Self::open_with(settings, now, Migrations::All).await
    }

    /// As [`PgStore::open`], applying the migrations `migrations` says:
    /// a Hub opens with [`Migrations::IfEmpty`], takes the `hub` lease,
    /// and then calls [`PgStore::migrate`] (C44), so that a newer release
    /// started beside a running Hub never migrates under it.
    pub async fn open_with(
        settings: &PgSettings,
        now: Millis,
        migrations: Migrations,
    ) -> StoreResult<PgStore> {
        let options = options(settings)?;
        let schema: Arc<str> = Arc::from(settings.schema.as_str());
        let mut conn = tokio::time::timeout(
            settings.connect_timeout,
            PgConnection::connect_with(&options),
        )
        .await
        .map_err(|_| {
            StoreError::Unavailable(format!(
                "no connection to the database within {} s",
                settings.connect_timeout.as_secs()
            ))
        })?
        .map_err(map_error)?;
        // Each under a limit of the client's (C42): a server that stops
        // answering after the connection does not hang the start.
        let client_timeout = settings.statement_timeout + Duration::from_secs(5);
        let checked = async {
            tokio::time::timeout(client_timeout, start_checks(&mut conn, &schema))
                .await
                .map_err(|_| {
                    StoreError::Unavailable(format!(
                        "the database did not answer the start checks within {} s",
                        client_timeout.as_secs()
                    ))
                })??;
            let migrate_now = match migrations {
                Migrations::All => true,
                Migrations::IfEmpty => migrate::is_empty(&mut conn, &schema).await?,
                Migrations::None | Migrations::Inspect => false,
            };
            if migrate_now {
                let only_new = migrations == Migrations::IfEmpty;
                migrate_within_limit(&mut conn, &schema, now, None, None, only_new).await?;
            } else if migrations != Migrations::Inspect {
                migrate::refuse_newer(&mut conn).await?;
            }
            migrate::installation_id(&mut conn).await
        }
        .await;
        let _ = conn.close().await;
        let installation = checked?;
        let pool = |size: u32| {
            let schema = Arc::clone(&schema);
            PgPoolOptions::new()
                .max_connections(size.max(1))
                .acquire_timeout(settings.connect_timeout)
                .after_connect(move |conn, _| {
                    let schema = Arc::clone(&schema);
                    Box::pin(async move {
                        let (schemas, setting): (Vec<String>, String) =
                            sqlx::query_as(SEARCH_PATH).fetch_one(&mut *conn).await?;
                        only_the_schema(&schemas, &setting, &schema).map_err(|e| {
                            let why = match e {
                                StoreError::Unsupported(why) => why,
                                other => other.to_string(),
                            };
                            sqlx::Error::Configuration(Box::new(Refused(why)))
                        })
                    })
                })
                .connect_lazy_with(options.clone())
        };
        let (requests, background) = split_pool(settings.pool_size);
        let base = Arc::new(leases::Fence::default());
        let store = PgStore {
            fence: Arc::clone(&base),
            under: Arc::new(Vec::new()),
            inner: Arc::new(Inner {
                requests: pool(requests),
                background: pool(background),
                options,
                client_timeout,
                connect_timeout: settings.connect_timeout,
                installation: std::sync::OnceLock::new(),
                schema: Arc::clone(&schema),
                identity: Arc::from(settings.identity.as_str()),
                base,
                #[cfg(feature = "race-hooks")]
                clock_ahead: std::sync::atomic::AtomicI64::new(0),
                keeps_sessions: std::sync::atomic::AtomicBool::new(false),
                #[cfg(feature = "race-hooks")]
                hooks: tx::Hooks::default(),
            }),
            lane: Lane::Requests,
        };
        if let Some(id) = installation {
            let _ = store.inner.installation.set(id);
        }
        Ok(store)
    }

    /// Applies the pending migrations, each in one transaction under the
    /// migration lock, on a connection of its own. A Hub calls it once it
    /// holds the `hub` lease (C44), and no commit is sent once the lease's
    /// local deadline has passed (C56). `adopt` is the installation's id
    /// the data directory holds, which a schema that had tables before the
    /// migration that makes the id takes (C56).
    pub async fn migrate(&self, now: Millis, adopt: Option<&str>) -> StoreResult<()> {
        let mut conn = self.lease_connection().await?;
        let done = async {
            migrate_within_limit(
                &mut conn,
                &self.inner.schema,
                now,
                Some(&self.fence),
                adopt,
                false,
            )
            .await?;
            migrate::installation_id(&mut conn).await
        }
        .await;
        let _ = conn.close().await;
        if let Some(id) = done? {
            let _ = self.inner.installation.set(id);
        }
        Ok(())
    }

    /// The number of the newest migration the schema has; `None` for a
    /// schema with none.
    pub async fn schema_version_in_database(&self) -> StoreResult<Option<i64>> {
        let mut conn = self.connection().await?;
        tokio::time::timeout(self.client_timeout(), migrate::applied(&mut conn))
            .await
            .map_err(|_| {
                StoreError::Unavailable(format!(
                    "the database did not answer within {} s",
                    self.client_timeout().as_secs()
                ))
            })?
    }

    /// What advisory keys are computed from (C36).
    pub(crate) fn installation_key(&self) -> &str {
        self.inner
            .installation
            .get()
            .map_or(&*self.inner.schema, String::as_str)
    }

    /// The same store on the pool kept for background work and readiness
    /// (C42), so that requests cannot take every connection from it.
    pub fn background(&self) -> PgStore {
        PgStore {
            lane: Lane::Background,
            ..self.clone()
        }
    }

    /// A handle "as" the member `id` (C96): each of its writing
    /// transactions ends with the member's lock, shared, and a read of
    /// the member's row, and commits only while the member is not ended.
    /// Once the member is ended the handle is refused for ever. It has
    /// the server's check only, no local deadline: for tests and the
    /// conformance cases. A Hub uses the handle of its member's hold.
    pub fn as_member(&self, id: &crate::model::NodeId) -> PgStore {
        let key = leases::member_key(&self.inner.schema, id.as_str());
        PgStore {
            fence: Arc::new(leases::Fence::of_member(id.as_str(), key, None)),
            ..self.clone()
        }
    }

    /// The same handle, whose writing transactions also end with a read
    /// of the row of `lease`, before the member's own check, and commit
    /// only while the lease is held as `lease` says (C5).
    pub fn under(&self, lease: &crate::model::LeaseHeld) -> PgStore {
        let mut under = (*self.under).clone();
        under.push(lease.clone());
        PgStore {
            under: Arc::new(under),
            ..self.clone()
        }
    }

    /// The handle the store was opened with, whatever handle this is.
    pub(crate) fn base(&self) -> PgStore {
        PgStore {
            fence: Arc::clone(&self.inner.base),
            under: Arc::new(Vec::new()),
            ..self.clone()
        }
    }

    /// The time on the clock that local deadlines are counted by, in ms:
    /// [`crate::lease_clock`], and in a test as far ahead of it as the
    /// test moved it.
    pub(crate) fn clock_ms(&self) -> u64 {
        let now = u64::try_from(crate::lease_clock().as_millis()).unwrap_or(u64::MAX);
        #[cfg(feature = "race-hooks")]
        let now = now.saturating_add_signed(
            self.inner
                .clock_ahead
                .load(std::sync::atomic::Ordering::SeqCst),
        );
        now
    }

    /// For tests: moves the clock of this store's local deadlines ahead
    /// by `by`, as if that time had passed without a heartbeat or a
    /// renewal.
    #[cfg(feature = "race-hooks")]
    pub fn move_clock_ahead(&self, by: Duration) {
        self.inner.clock_ahead.fetch_add(
            i64::try_from(by.as_millis()).unwrap_or(i64::MAX),
            std::sync::atomic::Ordering::SeqCst,
        );
    }

    /// Whether the database answers a query now.
    pub async fn ping(&self) -> bool {
        self.fetch_one(sql("SELECT 1 AS one"), |row| get::<i32, _>(row, "one"))
            .await
            .is_ok()
    }

    /// Whether [`PgStore::close`] was called, on this handle or on
    /// another of the same store.
    pub fn is_closed(&self) -> bool {
        self.inner.requests.is_closed()
    }

    /// Closes the connections. Outstanding clones stop working.
    pub async fn close(&self) {
        self.inner.requests.close().await;
        self.inner.background.close().await;
    }

    /// The pool, for the test support that makes the database as a newer
    /// release would.
    #[cfg(feature = "testing")]
    pub(crate) fn pool_for_tests(&self) -> &PgPool {
        self.pool()
    }

    fn pool(&self) -> &PgPool {
        match self.lane {
            Lane::Requests => &self.inner.requests,
            Lane::Background => &self.inner.background,
        }
    }

    pub(crate) fn client_timeout(&self) -> Duration {
        self.inner.client_timeout
    }

    /// Whether a take ends the sessions of the holder before (C56): always,
    /// but in a test that shows the server-side fence alone.
    pub(crate) fn ends_sessions(&self) -> bool {
        !self
            .inner
            .keeps_sessions
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// For tests: a take by this store leaves the sessions of the holder
    /// before as they are, so that a test sees what the server-side fence
    /// does alone (C57(7)).
    #[cfg(feature = "race-hooks")]
    pub fn keep_sessions_of_the_holder_before(&self) {
        self.inner
            .keeps_sessions
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// A connection of the store's pool, within the pool's wait.
    pub(crate) async fn connection(
        &self,
    ) -> StoreResult<sqlx::pool::PoolConnection<sqlx::Postgres>> {
        let pool = self.pool();
        // The pool opens a connection when none is idle.
        pool.set_connect_options(for_a_new_connection(&self.inner.options));
        // Boxed: sqlx 0.9 no longer boxes the making of a connection, and
        // every method of the store would hold its state, 3 KiB, in its own.
        Box::pin(pool.acquire()).await.map_err(map_error)
    }

    /// Runs a read on a connection of the pool, under the client-side
    /// timeout; a connection that does not answer in time is dropped.
    /// A statement kept from before the schema changed is made anew, once.
    async fn rows(&self, mut query: Query<'_>) -> StoreResult<Vec<PgRow>> {
        use sqlx::Execute;
        // One limit over the wait for a connection and the read (C58(5)).
        let started = tokio::time::Instant::now();
        let late = || {
            StoreError::Unavailable(format!(
                "the database did not answer within {} s",
                self.client_timeout().as_secs()
            ))
        };
        let mut conn = tokio::time::timeout(self.client_timeout(), self.connection())
            .await
            .map_err(|_| late())??;
        let left = self.client_timeout().saturating_sub(started.elapsed());
        let arguments = query
            .take_arguments()
            .map_err(|e| map_error(sqlx::Error::Encode(e)))?
            .unwrap_or_default();
        let text = query.sql();
        let same = |arguments: PgArguments| again(text.clone(), arguments);
        let answered = tokio::time::timeout(left, async {
            let first = same(arguments.clone()).fetch_all(&mut *conn).await;
            match first {
                Err(e) if matches!(classify(&e), Failure::Retry(sqlstate::CHANGED_PLAN)) => {
                    sqlx::Connection::clear_cached_statements(&mut *conn).await?;
                    same(arguments).fetch_all(&mut *conn).await
                }
                read => read,
            }
        })
        .await;
        match answered {
            Ok(rows) => rows.map_err(map_error),
            Err(_) => {
                drop(conn.detach());
                Err(late())
            }
        }
    }

    pub(crate) async fn fetch_opt<T>(
        &self,
        query: Query<'_>,
        from: fn(&PgRow) -> StoreResult<T>,
    ) -> StoreResult<Option<T>> {
        self.rows(query).await?.first().map(from).transpose()
    }

    pub(crate) async fn fetch_list<T>(
        &self,
        query: Query<'_>,
        from: fn(&PgRow) -> StoreResult<T>,
    ) -> StoreResult<Vec<T>> {
        self.rows(query).await?.iter().map(from).collect()
    }

    pub(crate) async fn fetch_one<T>(
        &self,
        query: Query<'_>,
        from: fn(&PgRow) -> StoreResult<T>,
    ) -> StoreResult<T> {
        match self.rows(query).await?.first() {
            Some(row) => from(row),
            None => Err(map_error(sqlx::Error::RowNotFound)),
        }
    }
}

pub(crate) type Query<'q> = sqlx::query::Query<'q, sqlx::Postgres, PgArguments>;

/// A script of several statements, as a migration: a text written in the
/// source (P4).
pub(crate) fn script(text: &'static str) -> sqlx::RawSql {
    sqlx::raw_sql(text)
}

/// A statement: always a text written in the source (P4).
pub(crate) fn sql<'q>(text: &'static str) -> Query<'q> {
    sqlx::query(text)
}

/// The query that had this text and these arguments, once more. A
/// [`sqlx::SqlStr`] comes from a query that was made already.
pub(crate) fn again(text: sqlx::SqlStr, arguments: PgArguments) -> Query<'static> {
    sqlx::query_with(text, arguments)
}

/// SQLSTATEs the store gives a meaning of its own (C17, C39, P5).
pub(crate) mod sqlstate {
    pub const SERIALIZATION_FAILURE: &str = "40001";
    pub const DEADLOCK: &str = "40P01";
    /// A statement kept on a connection whose columns a change of the
    /// schema changed, as `SELECT *` (galaxies, GX0): "cached plan must
    /// not change result type". No statement of the store meets the
    /// code's other meanings.
    pub const CHANGED_PLAN: &str = "0A000";
    pub const UNIQUE: &str = "23505";
    pub const FOREIGN_KEY: &str = "23503";
    pub const NUL_IN_TEXT: &str = "22021";
    pub const UNSUPPORTED_ESCAPE: &str = "22P05";
    pub const TOO_LONG_TO_INDEX: &str = "54000";
    pub const DISK_FULL: &str = "53100";
    pub const TOO_MANY_CONNECTIONS: &str = "53300";
    pub const CANCELED: &str = "57014";
    pub const LOCK_NOT_AVAILABLE: &str = "55P03";
}

/// What a unique key that refuses a row means, by its name: the error the
/// SQLite store gives for the same key. Every unique key of the baseline
/// is listed; the test `every_unique_key_is_named` keeps it so.
pub const UNIQUE_KEYS: &[(&str, UniqueMeans)] = &[
    ("access_revision_pkey", UniqueMeans::NameTaken),
    ("access_rules_pkey", UniqueMeans::NameTaken),
    (
        "access_rules_space_id_principal_kind_principal_id_key",
        UniqueMeans::NameTaken,
    ),
    ("addresses_pkey", UniqueMeans::NameTaken),
    ("addresses_value_key", UniqueMeans::NameTaken),
    ("addresses_one_generated", UniqueMeans::NameTaken),
    ("addresses_one_primary", UniqueMeans::NameTaken),
    ("auth_codes_pkey", UniqueMeans::NameTaken),
    ("auth_codes_code_hash_key", UniqueMeans::NameTaken),
    ("backends_pkey", UniqueMeans::NameTaken),
    ("bundles_pkey", UniqueMeans::NameTaken),
    ("bundles_space_id_content_hash_key", UniqueMeans::NameTaken),
    ("changes_pkey", UniqueMeans::NameTaken),
    ("connections_pkey", UniqueMeans::NameTaken),
    (
        "connections_user_id_integration_id_key",
        UniqueMeans::NameTaken,
    ),
    ("container_uids_pkey", UniqueMeans::NameTaken),
    ("container_uids_space_id_key", UniqueMeans::NameTaken),
    ("content_sessions_pkey", UniqueMeans::NameTaken),
    ("content_sessions_value_hash_key", UniqueMeans::NameTaken),
    ("dashboard_codes_pkey", UniqueMeans::NameTaken),
    ("dashboard_codes_code_hash_key", UniqueMeans::NameTaken),
    ("dashboard_tokens_pkey", UniqueMeans::NameTaken),
    ("reviews_pkey", UniqueMeans::NameTaken),
    ("review_proofs_pkey", UniqueMeans::NameTaken),
    ("deployments_pkey", UniqueMeans::NameTaken),
    ("device_codes_pkey", UniqueMeans::NameTaken),
    ("device_codes_device_code_hash_key", UniqueMeans::NameTaken),
    ("device_codes_user_code_hash_key", UniqueMeans::NameTaken),
    ("environments_pkey", UniqueMeans::NameTaken),
    ("environments_key_key", UniqueMeans::NameTaken),
    ("events_pkey", UniqueMeans::NameTaken),
    ("external_ids_pkey", UniqueMeans::NameTaken),
    ("foreign_bundles_pkey", UniqueMeans::NameTaken),
    ("galaxies_pkey", UniqueMeans::NameTaken),
    ("galaxies_name_key", UniqueMeans::NameTaken),
    ("galaxy_members_pkey", UniqueMeans::NameTaken),
    (
        "galaxy_members_galaxy_id_principal_kind_principal_id_key",
        UniqueMeans::NameTaken,
    ),
    ("galaxy_volumes_pkey", UniqueMeans::NameTaken),
    ("galaxy_volumes_galaxy_id_name_key", UniqueMeans::NameTaken),
    ("grants_pkey", UniqueMeans::NameTaken),
    (
        "grants_user_id_space_id_integration_id_key",
        UniqueMeans::NameTaken,
    ),
    ("group_members_pkey", UniqueMeans::NameTaken),
    ("group_members_group_id_user_id_key", UniqueMeans::NameTaken),
    ("groups_pkey", UniqueMeans::NameTaken),
    ("groups_name_key", UniqueMeans::NameTaken),
    ("identities_pkey", UniqueMeans::NameTaken),
    ("images_pkey", UniqueMeans::NameTaken),
    ("identities_provider_subject_key", UniqueMeans::NameTaken),
    // One row, made by its migration; nothing inserts another.
    ("installation_pkey", UniqueMeans::NameTaken),
    ("integrations_pkey", UniqueMeans::NameTaken),
    ("integrations_name_key", UniqueMeans::NameTaken),
    ("leases_pkey", UniqueMeans::NameTaken),
    ("leases_name_key", UniqueMeans::NameTaken),
    ("login_attempts_pkey", UniqueMeans::NameTaken),
    (
        "login_attempts_user_name_client_addr_key",
        UniqueMeans::NameTaken,
    ),
    ("mail_counts_space_id_hour_key", UniqueMeans::NameTaken),
    ("node_beats_pkey", UniqueMeans::NameTaken),
    ("nodes_pkey", UniqueMeans::NameTaken),
    ("nodes_name_not_ended", UniqueMeans::NameTaken),
    ("mail_outbox_pkey", UniqueMeans::NameTaken),
    ("notify_outbox_pkey", UniqueMeans::NameTaken),
    ("space_hooks_pkey", UniqueMeans::NameTaken),
    ("space_hooks_secret_hash", UniqueMeans::NameTaken),
    ("space_hooks_one_git", UniqueMeans::NameTaken),
    ("space_notify_pkey", UniqueMeans::NameTaken),
    ("outputs_pkey", UniqueMeans::NameTaken),
    ("outputs_run_id_key", UniqueMeans::NameTaken),
    ("protection_checks_pkey", UniqueMeans::NameTaken),
    ("providers_pkey", UniqueMeans::NameTaken),
    ("providers_provider_id_key", UniqueMeans::NameTaken),
    ("rebuild_spaces_pkey", UniqueMeans::NameTaken),
    (
        "rebuild_spaces_rebuild_id_position_key",
        UniqueMeans::NameTaken,
    ),
    ("rebuilds_pkey", UniqueMeans::NameTaken),
    ("rebuilds_running", UniqueMeans::NameTaken),
    ("remains_pkey", UniqueMeans::NameTaken),
    ("retired_connect_keys_pkey", UniqueMeans::NameTaken),
    ("roles_kind_name_key", UniqueMeans::NameTaken),
    ("roles_pkey", UniqueMeans::Conflict),
    ("runs_pkey", UniqueMeans::NameTaken),
    ("saml_assertions_pkey", UniqueMeans::NameTaken),
    ("saml_requests_pkey", UniqueMeans::NameTaken),
    ("schedules_pkey", UniqueMeans::NameTaken),
    ("schema_migrations_pkey", UniqueMeans::NameTaken),
    ("secrets_pkey", UniqueMeans::NameTaken),
    ("secrets_space_id_name_key", UniqueMeans::NameTaken),
    ("sessions_pkey", UniqueMeans::NameTaken),
    ("sessions_value_hash_key", UniqueMeans::NameTaken),
    ("sources_pkey", UniqueMeans::NameTaken),
    ("space_generated_values_pkey", UniqueMeans::NameTaken),
    ("cargo_cache_generations_pkey", UniqueMeans::NameTaken),
    ("space_hub_pkey", UniqueMeans::NameTaken),
    ("space_integrations_pkey", UniqueMeans::NameTaken),
    ("space_mail_pkey", UniqueMeans::NameTaken),
    ("space_offers_pkey", UniqueMeans::NameTaken),
    ("space_placement_pkey", UniqueMeans::NameTaken),
    ("placement_entries_pkey", UniqueMeans::NameTaken),
    ("bound_instances_pkey", UniqueMeans::NameTaken),
    ("environment_claims_pkey", UniqueMeans::NameTaken),
    ("environment_builds_pkey", UniqueMeans::NameTaken),
    ("old_trees_pkey", UniqueMeans::NameTaken),
    ("cache_claims_pkey", UniqueMeans::NameTaken),
    ("remote_instances_pkey", UniqueMeans::NameTaken),
    ("member_pods_pkey", UniqueMeans::NameTaken),
    ("remote_sweeps_pkey", UniqueMeans::NameTaken),
    ("remote_capacity_pkey", UniqueMeans::NameTaken),
    ("remote_room_pkey", UniqueMeans::NameTaken),
    ("hub_lock_pkey", UniqueMeans::NameTaken),
    ("spaces_pkey", UniqueMeans::NameTaken),
    ("spaces_name_key", UniqueMeans::NameTaken),
    ("spaces_external_id", UniqueMeans::NameTaken),
    ("spaces_owner_external_name", UniqueMeans::ExternalNameTaken),
    (
        "spaces_galaxy_external_name",
        UniqueMeans::ExternalNameTaken,
    ),
    ("stray_units_pkey", UniqueMeans::NameTaken),
    ("tokens_pkey", UniqueMeans::NameTaken),
    ("tokens_hash_key", UniqueMeans::NameTaken),
    ("users_pkey", UniqueMeans::NameTaken),
    ("users_name_key", UniqueMeans::NameTaken),
    ("users_number", UniqueMeans::NameTaken),
    ("variant_outputs_pkey", UniqueMeans::NameTaken),
    ("variants_gone_pkey", UniqueMeans::NameTaken),
    ("versions_pkey", UniqueMeans::NameTaken),
    ("versions_space_id_number_key", UniqueMeans::NameTaken),
    ("volume_former_users_pkey", UniqueMeans::NameTaken),
    ("volume_mounts_pkey", UniqueMeans::NameTaken),
    ("volume_mounts_space_id_path_key", UniqueMeans::NameTaken),
];

/// What a refused unique key means.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UniqueMeans {
    NameTaken,
    ExternalNameTaken,
    /// The key of a record is taken: the store's own check answers
    /// `Conflict` for it.
    Conflict,
}

/// The error of a refused unique key, by the key's name. A key the list
/// does not name is a name taken, as SQLite reports every one.
fn unique_error(constraint: Option<&str>) -> StoreError {
    match UNIQUE_KEYS
        .iter()
        .find(|(name, _)| Some(*name) == constraint)
        .map(|(_, means)| *means)
    {
        Some(UniqueMeans::ExternalNameTaken) => StoreError::ExternalNameTaken,
        Some(UniqueMeans::Conflict) => StoreError::Conflict,
        Some(UniqueMeans::NameTaken) | None => StoreError::NameTaken,
    }
}

/// How a database error is handled.
pub(crate) enum Failure {
    /// The store's answer.
    Store(StoreError),
    /// The transaction may be run again: `40001` or `40P01` (C17), or
    /// `0A000` once the connection's kept statements are gone.
    Retry(&'static str),
    /// The connection failed; nothing more is known.
    Connection(String),
}

/// Whether an error says the connection is gone.
fn connection_lost(code: &str) -> bool {
    code.starts_with("08") || matches!(code, "57P01" | "57P02" | "57P03")
}

/// Sorts a database error. The server's message and detail are not kept:
/// they can hold a value of a row (P5). The store's text names the
/// SQLSTATE, and the table or the key where the server names them.
pub(crate) fn classify(e: &sqlx::Error) -> Failure {
    use sqlstate::*;
    match e {
        sqlx::Error::Database(db) => {
            let code = db.code().map(|c| c.into_owned()).unwrap_or_default();
            let named = match (db.table(), db.constraint()) {
                (_, Some(key)) => format!(" (key {key})"),
                (Some(table), None) => format!(" (table {table})"),
                (None, None) => String::new(),
            };
            match code.as_str() {
                SERIALIZATION_FAILURE => Failure::Retry(SERIALIZATION_FAILURE),
                DEADLOCK => Failure::Retry(DEADLOCK),
                CHANGED_PLAN => Failure::Retry(CHANGED_PLAN),
                UNIQUE => Failure::Store(unique_error(db.constraint())),
                FOREIGN_KEY => Failure::Store(StoreError::InUse),
                NUL_IN_TEXT => {
                    Failure::Store(StoreError::Invalid("a text holds the character U+0000"))
                }
                UNSUPPORTED_ESCAPE => Failure::Store(StoreError::Invalid(
                    "a text holds an escape the database cannot store",
                )),
                TOO_LONG_TO_INDEX => {
                    Failure::Store(StoreError::Invalid("a value is too long for its index"))
                }
                DISK_FULL => Failure::Store(StoreError::NoSpace),
                c if connection_lost(c) => {
                    Failure::Connection(format!("the connection was ended (SQLSTATE {c})"))
                }
                CANCELED => Failure::Store(StoreError::Unavailable(
                    "a statement ran longer than the statement timeout (SQLSTATE 57014)".to_owned(),
                )),
                LOCK_NOT_AVAILABLE => Failure::Store(StoreError::Unavailable(
                    "a lock was not granted within the lock timeout (SQLSTATE 55P03)".to_owned(),
                )),
                TOO_MANY_CONNECTIONS => Failure::Store(StoreError::Unavailable(
                    "the server has no connection left (SQLSTATE 53300)".to_owned(),
                )),
                "28P01" | "28000" => Failure::Store(StoreError::Unavailable(format!(
                    "{} (SQLSTATE {code})",
                    crate::repo::SIGN_IN_REFUSED
                ))),
                _ => Failure::Store(StoreError::Unavailable(format!(
                    "the database refused a statement (SQLSTATE {code}){named}"
                ))),
            }
        }
        sqlx::Error::Configuration(why) => match why.downcast_ref::<Refused>() {
            Some(refused) => Failure::Store(StoreError::Unsupported(refused.0.clone())),
            // sqlx names the character of the password it refuses (P5).
            None if why.to_string().starts_with("Failed to saslprep password") => {
                Failure::Store(StoreError::Unsupported(
                    "the password holds a character that cannot be used to sign in, such as a \
                     control character or an emoji"
                        .to_owned(),
                ))
            }
            None => Failure::Store(StoreError::Unsupported(format!(
                "the connection settings were refused: {why}"
            ))),
        },
        sqlx::Error::Io(io) => Failure::Connection(format!("the connection failed: {io}")),
        sqlx::Error::Tls(why) => Failure::Store(StoreError::Unavailable(format!(
            "{}: {why}",
            crate::repo::TLS_FAILED
        ))),
        sqlx::Error::Protocol(_) => {
            Failure::Connection("the connection broke the protocol".to_owned())
        }
        sqlx::Error::PoolTimedOut => Failure::Store(StoreError::Unavailable(
            "no database connection became free or could be made in time".to_owned(),
        )),
        sqlx::Error::PoolClosed => {
            Failure::Store(StoreError::Unavailable("the store is closed".to_owned()))
        }
        sqlx::Error::WorkerCrashed => {
            Failure::Connection("the connection's worker stopped".to_owned())
        }
        other => Failure::Store(StoreError::Unavailable(format!(
            "the database could not be used: {}",
            other_kind(other)
        ))),
    }
}

/// A short name for an error the store does not expect, without values.
fn other_kind(e: &sqlx::Error) -> &'static str {
    match e {
        sqlx::Error::RowNotFound => "a row was expected and none came",
        sqlx::Error::ColumnNotFound(_) => "a column was not found",
        sqlx::Error::ColumnIndexOutOfBounds { .. } => "a column index was out of bounds",
        sqlx::Error::ColumnDecode { .. } => "a column held a value of another type",
        sqlx::Error::Decode(_) => "a value could not be decoded",
        sqlx::Error::Encode(_) => "a value could not be encoded",
        sqlx::Error::TypeNotFound { .. } => "a type was not found",
        _ => "an unexpected error",
    }
}

/// The store's error for a database error outside a transaction.
pub(crate) fn map_error(e: sqlx::Error) -> StoreError {
    match classify(&e) {
        Failure::Store(e) => e,
        Failure::Retry(sqlstate::CHANGED_PLAN) => StoreError::Unavailable(
            "a statement does not fit the schema, which changed since it was prepared (SQLSTATE \
             0A000)"
                .to_owned(),
        ),
        Failure::Retry(code) => StoreError::Unavailable(format!(
            "the database could not serialise a statement (SQLSTATE {code})"
        )),
        Failure::Connection(why) => StoreError::Unavailable(why),
    }
}

/// A stored value that does not have the form its column must have. The
/// value is not named (P5).
pub(crate) fn corrupt(column: &str) -> StoreError {
    StoreError::Unavailable(format!("{} `{column}`", crate::repo::CORRUPT))
}

pub(crate) fn get<'r, T, I>(row: &'r PgRow, column: I) -> StoreResult<T>
where
    T: sqlx::Decode<'r, sqlx::Postgres> + sqlx::Type<sqlx::Postgres>,
    I: sqlx::ColumnIndex<PgRow>,
{
    row.try_get(column).map_err(map_error)
}

/// The owner recorded in a row of a space (a grant, its notification): the
/// columns `owner_kind` and `owner_id`.
pub(crate) fn recorded_owner(row: &PgRow) -> StoreResult<crate::model::Owner> {
    use crate::model::{Owner, note_unknown_owner};
    let kind: String = get(row, "owner_kind")?;
    let id: String = get(row, "owner_id")?;
    let owner = Owner::from_kind(&kind, &id).ok_or_else(|| corrupt("owner_id"))?;
    if owner == Owner::Unknown {
        note_unknown_owner(parsed(row, "space_id")?);
    }
    Ok(owner)
}

/// Reads a text column and parses it.
pub(crate) fn parsed<T: FromStr>(row: &PgRow, column: &str) -> StoreResult<T> {
    let text: String = get(row, column)?;
    text.parse().map_err(|_| corrupt(column))
}

/// Reads a nullable text column and parses it.
pub(crate) fn parsed_opt<T: FromStr>(row: &PgRow, column: &str) -> StoreResult<Option<T>> {
    let text: Option<String> = get(row, column)?;
    text.map(|t| t.parse().map_err(|_| corrupt(column)))
        .transpose()
}

/// Reads a text column that holds one of a fixed set of words.
pub(crate) fn word<T>(row: &PgRow, column: &str, parse: fn(&str) -> Option<T>) -> StoreResult<T> {
    let text: String = get(row, column)?;
    parse(&text).ok_or_else(|| corrupt(column))
}

/// Reads a text column that holds JSON.
pub(crate) fn json<T: serde::de::DeserializeOwned>(row: &PgRow, column: &str) -> StoreResult<T> {
    let text: String = get(row, column)?;
    serde_json::from_str(&text).map_err(|_| corrupt(column))
}

/// What an insert that changed no row means: the id is already stored.
/// That is success if the stored row is the one being inserted, and a
/// conflict otherwise.
pub(crate) fn repeated_insert<T: PartialEq>(stored: Option<T>, inserted: &T) -> StoreResult<()> {
    match stored {
        Some(row) if row == *inserted => Ok(()),
        _ => Err(StoreError::Conflict),
    }
}

/// What a write that matched no row means, for a write that compares
/// revisions.
pub(crate) fn unmatched<T>(stored: Option<T>) -> StoreError {
    match stored {
        Some(_) => StoreError::Conflict,
        None => StoreError::NotFound,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_server_older_than_15_is_refused_and_15_is_not() {
        let refused = supported_version(140_025, "14.25").unwrap_err();
        assert!(
            matches!(&refused, StoreError::Unsupported(why) if why.contains("14.25")
                && why.contains("15 or newer")),
            "{refused:?}"
        );
        assert_eq!(
            openseat_types::Error::from(refused).code,
            openseat_types::ErrorCode::StorageDatabaseUnsupported
        );
        supported_version(150_020, "15.20").unwrap();
        supported_version(190_000, "19.0").unwrap();
    }

    #[test]
    fn the_pools_and_the_lease_take_pool_size_connections_in_all() {
        // Review B1-9: 12 for requests, 3 for background work, 1 for the
        // lease, of 16.
        assert_eq!(split_pool(16), (12, 3));
        for size in 3..=64 {
            let (requests, background) = split_pool(size);
            assert_eq!(requests + background + 1, size, "{size}");
            assert!(requests >= 1 && background >= 1, "{size}");
        }
        assert_eq!(split_pool(0), (1, 1));
    }

    #[test]
    fn no_statement_is_logged() {
        // sqlx logs a statement slower than its limit with its text; the
        // store logs none, so that no value of a row reaches a log.
        let mut settings = PgSettings::new("/run/postgresql");
        settings.tls = TlsMode::Disable;
        let described = format!("{:?}", options(&settings).unwrap());
        assert!(described.contains("statements_level: Off"), "{described}");
        assert!(
            described.contains("slow_statements_level: Off"),
            "{described}"
        );
    }

    #[test]
    fn the_search_path_must_give_the_schema_alone() {
        let one = ["openseat".to_owned()];
        only_the_schema(&one, "openseat", "openseat").unwrap();
        only_the_schema(&one, "\"openseat\"", "openseat").unwrap();
        for (wrong, setting) in [
            (vec![], "openseat"),
            (vec!["public".to_owned()], "public"),
            (
                vec!["openseat".to_owned(), "other".to_owned()],
                "openseat, other",
            ),
            (
                vec!["other".to_owned(), "openseat".to_owned()],
                "other, openseat",
            ),
            // A schema on the path that does not exist yet.
            (vec!["openseat".to_owned()], "openseat, other"),
            (vec!["openseat".to_owned()], "\"$user\", openseat"),
        ] {
            assert!(
                matches!(
                    only_the_schema(&wrong, setting, "openseat"),
                    Err(StoreError::Unsupported(_))
                ),
                "{wrong:?} {setting}"
            );
        }
    }

    #[test]
    fn the_password_is_never_formatted() {
        let password = Password::new("s3cret-Value".to_owned());
        assert!(!format!("{password:?}").contains("s3cret"));
        let mut settings = PgSettings::new("db.example");
        settings.password = Some(password);
        assert!(!settings.describe().contains("s3cret"));
    }

    #[test]
    fn tls_is_disabled_only_for_a_socket() {
        let mut settings = PgSettings::new("db.example");
        settings.tls = TlsMode::Disable;
        // Only when no PG* variable is set does the check reach TLS.
        if PG_VARIABLES.iter().all(|v| std::env::var_os(v).is_none()) {
            assert!(matches!(
                options(&settings),
                Err(StoreError::Unsupported(why)) if why.contains("Unix socket")
            ));
            settings.host = "/run/postgresql".to_owned();
            assert!(options(&settings).is_ok());
        }
    }

    #[test]
    fn a_key_is_mapped_by_its_name() {
        assert_eq!(unique_error(Some("users_name_key")), StoreError::NameTaken);
        assert_eq!(
            unique_error(Some("spaces_owner_external_name")),
            StoreError::ExternalNameTaken
        );
        assert_eq!(unique_error(None), StoreError::NameTaken);
    }

    /// The futures a Hub may spawn are `Send`: opening the store with each
    /// kind of migration, migrating it, taking the `hub` lease and reading the
    /// server's report. A compile check: it fails to build otherwise.
    #[allow(dead_code)]
    fn open_is_send(store: PgStore) {
        fn spawnable<F: std::future::Future + Send + 'static>(_: F) {}
        for migrations in [Migrations::All, Migrations::IfEmpty, Migrations::None] {
            let settings = PgSettings::new("localhost");
            spawnable(async move {
                PgStore::open_with(&settings, 0, migrations)
                    .await
                    .map(|_| ())
            });
        }
        let settings = PgSettings::new("localhost");
        spawnable(async move { PgStore::open(&settings, 0).await.map(|_| ()) });
        let migrated = store.clone();
        spawnable(async move { migrated.migrate(0, None).await });
        let held = store.clone();
        spawnable(async move {
            let timing = crate::LeaseTiming {
                ttl: Duration::from_secs(1),
                writes_for: Duration::from_secs(1),
                answer_within: Duration::from_secs(1),
            };
            held.hold_hub("h", timing).await.map(|_| ())
        });
        spawnable(async move { store.server_report().await.map(|_| ()) });
    }
}
