//! What `openseat-hub check` reports about a Postgres server (C33, P3):
//! read in one statement, never with the password, a file's content or the
//! connection options.

use super::{PgStore, get, sql};
use crate::repo::StoreResult;

const REPORT: &str = "SELECT current_setting('server_version') AS version,
        COALESCE((SELECT ssl FROM pg_stat_ssl WHERE pid = pg_backend_pid()), false) AS ssl,
        (SELECT version FROM pg_stat_ssl WHERE pid = pg_backend_pid()) AS ssl_version,
        r.rolsuper AS superuser,
        r.rolcreatedb AS create_db,
        r.rolcreaterole AS create_role,
        COALESCE((SELECT nspowner = r.oid FROM pg_namespace WHERE nspname = $1), false)
            AS owns_schema,
        COALESCE((SELECT datdba = r.oid FROM pg_database WHERE datname = current_database()),
            false) AS owns_database,
        current_schemas(false)::text[] AS schemas,
        current_setting('statement_timeout') AS statement_timeout,
        current_setting('lock_timeout') AS lock_timeout,
        current_setting('idle_in_transaction_session_timeout') AS idle_timeout,
        current_setting('synchronous_commit', true) AS synchronous_commit,
        current_setting('synchronous_standby_names', true) AS synchronous_standby_names,
        current_setting('session_replication_role') AS replication_role,
        ARRAY(SELECT DISTINCT CASE WHEN a.grantee = 0 THEN 'PUBLIC'
                                   ELSE pg_get_userbyid(a.grantee)::text END
              FROM pg_namespace n, aclexplode(n.nspacl) a
              WHERE n.nspname = $1 AND a.privilege_type = 'CREATE'
                AND a.grantee <> n.nspowner
              ORDER BY 1) AS others_create
    FROM pg_roles r WHERE r.rolname = current_user";

/// The `hub` lease as it stands: holder and how long ago it was taken or
/// renewed, by the database's clock.
const LEASE: &str = "SELECT holder,
        (extract(epoch FROM clock_timestamp()) * 1000)::bigint - updated_at AS age,
        expires_at > (extract(epoch FROM clock_timestamp()) * 1000)::bigint AS valid
    FROM leases WHERE name = 'hub'";

/// What the server and the role are, as `check` reports them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServerReport {
    pub version: String,
    /// The TLS version of this connection; `None` without TLS.
    pub tls: Option<String>,
    pub superuser: bool,
    pub create_db: bool,
    pub create_role: bool,
    pub owns_schema: bool,
    pub owns_database: bool,
    /// `current_schemas(false)`.
    pub schemas: Vec<String>,
    pub statement_timeout: String,
    pub lock_timeout: String,
    pub idle_in_transaction_timeout: String,
    /// `None` where the role may not read it.
    pub synchronous_commit: Option<String>,
    pub synchronous_standby_names: Option<String>,
    /// `origin` unless an administrator set it otherwise for the role:
    /// `replica` turns off every foreign key and the trigger.
    pub replication_role: String,
    /// The roles, other than the schema's owner, that may create objects
    /// in the schema (`PUBLIC` for all).
    pub others_may_create: Vec<String>,
    /// The `hub` lease: holder, milliseconds since it was taken or
    /// renewed, and whether it is still valid.
    pub lease: Option<(String, i64, bool)>,
}

impl PgStore {
    /// Reads the [`ServerReport`].
    pub async fn server_report(&self) -> StoreResult<ServerReport> {
        let schema = self.inner.schema.to_string();
        let mut report = self
            .fetch_one(sql(REPORT).bind(schema), |row| {
                let ssl: bool = get(row, "ssl")?;
                let ssl_version: Option<String> = get(row, "ssl_version")?;
                Ok(ServerReport {
                    version: get(row, "version")?,
                    tls: if ssl {
                        Some(ssl_version.unwrap_or_else(|| "in use".to_owned()))
                    } else {
                        None
                    },
                    superuser: get(row, "superuser")?,
                    create_db: get(row, "create_db")?,
                    create_role: get(row, "create_role")?,
                    owns_schema: get(row, "owns_schema")?,
                    owns_database: get(row, "owns_database")?,
                    schemas: get(row, "schemas")?,
                    statement_timeout: get(row, "statement_timeout")?,
                    lock_timeout: get(row, "lock_timeout")?,
                    idle_in_transaction_timeout: get(row, "idle_timeout")?,
                    synchronous_commit: get(row, "synchronous_commit")?,
                    synchronous_standby_names: get(row, "synchronous_standby_names")?,
                    replication_role: get(row, "replication_role")?,
                    others_may_create: get(row, "others_create")?,
                    lease: None,
                })
            })
            .await?;
        if self.schema_version_in_database().await?.is_some() {
            report.lease = self
                .fetch_opt(sql(LEASE), |row| {
                    Ok((get(row, "holder")?, get(row, "age")?, get(row, "valid")?))
                })
                .await?;
        }
        Ok(report)
    }
}
