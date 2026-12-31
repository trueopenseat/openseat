//! What `openseat-hub check` reads for the safeguards of stage 4 (C25,
//! C50), without opening the store: the counts the start refusal looks
//! at, and what each backend last established. Read as
//! [`SqliteStore::read_provider_facts`] reads, from a running Hub's
//! database too.

use super::{SqliteStore, map_error};
use crate::model::ProtectionCheck;
use crate::repo::StoreError;
use crate::repo::StoreResult;

/// What the database holds that C50's start refusal counts, and what each
/// backend last established.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SafeguardFacts {
    pub integrations: u64,
    pub connections: u64,
    /// The secrets that people set, without the values the Hub made for
    /// spaces.
    pub secrets: u64,
    /// The spaces that hold secrets, by name, with the backend each is on
    /// (`None`: none yet, or a database from before stage 4).
    pub secret_spaces: Vec<(String, Option<String>)>,
    /// One per backend, by name. Empty in a database from before stage 4.
    pub checks: Vec<ProtectionCheck>,
}

impl SqliteStore {
    /// Reads [`SafeguardFacts`] from the database at `path`, read-only.
    /// Nothing for a database that does not exist; no checks for one that
    /// an older release left.
    pub async fn read_safeguard_facts(path: &std::path::Path) -> StoreResult<SafeguardFacts> {
        if !path.is_file() {
            return Ok(SafeguardFacts::default());
        }
        let options = super::options_for_check(path).map_err(StoreError::Unavailable)?;
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .map_err(map_error)?;
        let read = async {
            let tables: Vec<String> = sqlx::query_scalar(
                "SELECT name FROM sqlite_master WHERE type = 'table'
                 AND name IN ('integrations', 'connections', 'secrets', 'protection_checks')",
            )
            .fetch_all(&pool)
            .await
            .map_err(map_error)?;
            let has = |name: &str| tables.iter().any(|t| t == name);
            let mut facts = SafeguardFacts::default();
            for (table, sql, field) in [
                (
                    "integrations",
                    "SELECT COUNT(*) FROM integrations",
                    &mut facts.integrations,
                ),
                (
                    "connections",
                    "SELECT COUNT(*) FROM connections",
                    &mut facts.connections,
                ),
                (
                    "secrets",
                    "SELECT COUNT(*) FROM secrets",
                    &mut facts.secrets,
                ),
            ] {
                if has(table) {
                    let count: i64 = sqlx::query_scalar(sql)
                        .fetch_one(&pool)
                        .await
                        .map_err(map_error)?;
                    *field = u64::try_from(count).unwrap_or(0);
                }
            }
            if has("secrets") {
                // The backend column comes with the same migration as
                // `protection_checks` (0017).
                let sql = if has("protection_checks") {
                    "SELECT DISTINCT spaces.name, spaces.backend FROM secrets
                     JOIN spaces ON spaces.id = secrets.space_id ORDER BY spaces.name"
                } else {
                    "SELECT DISTINCT spaces.name, NULL FROM secrets
                     JOIN spaces ON spaces.id = secrets.space_id ORDER BY spaces.name"
                };
                facts.secret_spaces = sqlx::query_as(sql)
                    .fetch_all(&pool)
                    .await
                    .map_err(map_error)?;
            }
            if has("protection_checks") {
                let rows: Vec<(String, String, i64, String, String, String)> = sqlx::query_as(
                    "SELECT backend, kind, checked_at, hub_version, kind_version, result
                     FROM protection_checks ORDER BY backend",
                )
                .fetch_all(&pool)
                .await
                .map_err(map_error)?;
                facts.checks = rows
                    .into_iter()
                    .map(
                        |(backend, kind, checked_at, hub_version, kind_version, result)| {
                            ProtectionCheck {
                                backend,
                                kind,
                                checked_at,
                                hub_version,
                                kind_version,
                                result,
                            }
                        },
                    )
                    .collect();
            }
            Ok(facts)
        }
        .await;
        super::close_pool(&pool).await;
        read
    }
}
