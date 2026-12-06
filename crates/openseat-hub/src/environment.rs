//! What is checked before a command opens the database (stage 5, P1,
//! C40): no `PG*` variable in the Hub's environment, and the files that
//! `[database]` names.
//!
//! The PostgreSQL client reads `PGPASSWORD`, `PGOPTIONS` and the other
//! variables of [`PG_VARIABLES`] even into connection options set by hand,
//! and `PGOPTIONS` changes the session's `search_path` and timeouts. So a
//! Hub configured for PostgreSQL refuses to start while one is set, naming
//! the variable and never its value. A Hub on SQLite never reads them, and
//! starts as before.
//!
//! After these checks the database is opened by [`crate::database::open`].
//! A Hub built without the feature `postgres` refuses PostgreSQL there.

#[cfg(feature = "postgres")]
use openseat_store::postgres::{ClientCertificate, Password, PgSettings, TlsMode};
#[cfg(feature = "postgres")]
use openseat_types::config::{DatabaseConfig, DatabaseTls};
use openseat_types::config::{DatabaseKind, HubConfig};
use openseat_types::{Error, ErrorCode};
#[cfg(feature = "postgres")]
use std::time::Duration;

/// The variables the PostgreSQL client reads (P1).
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

/// Refuses while any variable of [`PG_VARIABLES`] is set in this
/// process's environment (`storage.database_unsupported`).
pub fn refuse_pg_variables() -> Result<(), Error> {
    refuse_pg_variables_in(|name| std::env::var_os(name).is_some())
}

/// As [`refuse_pg_variables`], with `is_set` saying which variables are
/// set. The message names the first one set and never holds a value.
pub fn refuse_pg_variables_in(is_set: impl Fn(&str) -> bool) -> Result<(), Error> {
    match PG_VARIABLES.iter().find(|name| is_set(name)) {
        None => Ok(()),
        Some(name) => Err(Error::new(
            ErrorCode::StorageDatabaseUnsupported,
            format!(
                "the environment variable {name} is set, and the Hub takes no database setting \
                 from the environment: the PostgreSQL client would use it. Unset it in the \
                 Hub's service, and write the setting in [database] of the configuration"
            ),
        )),
    }
}

/// The connection settings of the store from `[database]`: the password
/// read from `database.password_file` and the client key checked, as
/// [`DatabaseConfig::read_password`] says. No other source of a password
/// exists. The message of an error names the key, never a secret.
#[cfg(feature = "postgres")]
pub fn pg_settings(database: &DatabaseConfig, hub_uid: u32) -> Result<PgSettings, String> {
    let password = database
        .read_password(hub_uid)
        .map_err(|e| e.message)?
        .map(|password| Password::new(password.expose().to_owned()));
    database.check_client_key(hub_uid).map_err(|e| e.message)?;
    let millis = |d: openseat_types::units::Duration| Duration::from_millis(d.as_millis());
    Ok(PgSettings {
        host: database.host.clone().unwrap_or_default(),
        port: database.port,
        name: database.name.clone(),
        user: database.user.clone(),
        schema: database.schema.clone(),
        password,
        tls: match database.tls {
            DatabaseTls::VerifyFull => TlsMode::VerifyFull,
            DatabaseTls::VerifyCa => TlsMode::VerifyCa,
            DatabaseTls::Disable => TlsMode::Disable,
        },
        ca: database.tls_ca_file.clone(),
        client: match (&database.tls_client_cert, &database.tls_client_key) {
            (Some(cert), Some(key)) => Some(ClientCertificate {
                cert: cert.clone(),
                key: key.clone(),
            }),
            _ => None,
        },
        pool_size: database.pool_size,
        connect_timeout: millis(database.connect_timeout),
        statement_timeout: millis(database.statement_timeout),
        lock_timeout: millis(database.lock_timeout),
        identity: openseat_store::process_identity().to_owned(),
    })
}

/// What every command that opens the database checks first. On SQLite,
/// nothing. On PostgreSQL: no `PG*` variable is set, and the password
/// file and the client key may be used.
pub fn before_opening(config: &HubConfig) -> Result<(), String> {
    before_opening_as(config, rustix::process::geteuid().as_raw())
}

/// As [`before_opening`], for a Hub that runs as user id `hub_uid`.
pub fn before_opening_as(config: &HubConfig, hub_uid: u32) -> Result<(), String> {
    match config.database.kind {
        DatabaseKind::Sqlite => Ok(()),
        DatabaseKind::Postgres => {
            refuse_pg_variables().map_err(|e| refusal(&e.message))?;
            #[cfg(feature = "postgres")]
            pg_settings(&config.database, hub_uid).map_err(|e| refusal(&e))?;
            #[cfg(not(feature = "postgres"))]
            let _ = hub_uid;
            Ok(())
        }
    }
}

/// A start refused for the database, with its code.
fn refusal(message: &str) -> String {
    format!(
        "{message} ({})",
        ErrorCode::StorageDatabaseUnsupported.as_str()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use openseat_types::config::DatabaseConfig;
    use std::os::unix::fs::MetadataExt;
    #[cfg(feature = "postgres")]
    use std::os::unix::fs::PermissionsExt;

    #[test]
    #[cfg(feature = "postgres")]
    fn the_store_refuses_the_same_variables() {
        assert_eq!(PG_VARIABLES, openseat_store::postgres::PG_VARIABLES);
    }

    #[test]
    fn each_variable_is_refused_alone_by_its_name() {
        refuse_pg_variables_in(|_| false).unwrap();
        for variable in PG_VARIABLES {
            let e = refuse_pg_variables_in(|name| name == variable).unwrap_err();
            assert_eq!(e.code, ErrorCode::StorageDatabaseUnsupported);
            assert!(
                e.message.contains(&format!("variable {variable} is set")),
                "{}",
                e.message
            );
        }
        // The thirteen of the design.
        assert_eq!(PG_VARIABLES.len(), 13);
        for name in [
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
        ] {
            assert!(PG_VARIABLES.contains(&name), "{name}");
        }
    }

    fn postgres(dir: &std::path::Path, password_file: Option<&str>) -> HubConfig {
        let file = password_file
            .map(|f| format!("password_file = \"{}/{f}\"\n", dir.display()))
            .unwrap_or_default();
        HubConfig::parse(&format!(
            "[server]\nhub_host = \"hub.example.com\"\ndata_dir = \"{0}/data\"\n\
             keys_dir = \"{0}/keys\"\n[content]\nmode = \"subdomain\"\n\
             domain = \"example-apps.com\"\n[[interpreters.python]]\nversion = \"3.12\"\n\
             path = \"/usr/bin/python3\"\n[database]\nkind = \"postgres\"\n\
             host = \"db.example.com\"\n{file}",
            dir.display()
        ))
        .unwrap()
    }

    #[test]
    #[cfg(feature = "postgres")]
    fn the_settings_hold_a_password_only_from_the_password_file() {
        let dir = tempfile::tempdir().unwrap();
        let uid = std::fs::metadata(dir.path()).unwrap().uid();
        let config = postgres(dir.path(), None);
        let settings = pg_settings(&config.database, uid).unwrap();
        assert!(settings.password.is_none());
        assert_eq!(settings.host, "db.example.com");
        assert_eq!(settings.port, 5432);
        assert_eq!(settings.tls, TlsMode::VerifyFull);
        assert_eq!(settings.pool_size, 16);
        assert_eq!(settings.statement_timeout, Duration::from_secs(30));
        assert!(!settings.describe().contains("password"));

        let path = dir.path().join("pw");
        std::fs::write(&path, "Pass-Word-1\r\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let config = postgres(dir.path(), Some("pw"));
        let settings = pg_settings(&config.database, uid).unwrap();
        let held = settings.password.as_ref().expect("a password");
        assert!(!format!("{held:?}").contains("Pass-Word"));
        assert!(!settings.describe().contains("Pass-Word"));

        // A file others can read gives no settings at all.
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
        let message = pg_settings(&config.database, uid).err().unwrap();
        assert!(message.contains("database.password_file"), "{message}");
        assert!(!message.contains("Pass-Word"), "{message}");
    }

    #[test]
    fn sqlite_is_opened_as_before_and_postgres_after_its_checks() {
        let dir = tempfile::tempdir().unwrap();
        let uid = std::fs::metadata(dir.path()).unwrap().uid();
        let mut sqlite = postgres(dir.path(), None);
        sqlite.database = DatabaseConfig::default();
        before_opening_as(&sqlite, uid).unwrap();
        // Only when no PG* variable is set does the check reach the rest.
        if PG_VARIABLES.iter().all(|v| std::env::var_os(v).is_none()) {
            before_opening_as(&postgres(dir.path(), None), uid).unwrap();
            // The password file is read only by a build with PostgreSQL;
            // one without it refuses the kind when it opens the database
            // (`database::open`).
            #[cfg(feature = "postgres")]
            {
                let message =
                    before_opening_as(&postgres(dir.path(), Some("absent")), uid).unwrap_err();
                assert!(message.contains("database.password_file"), "{message}");
            }
        }
    }
}
