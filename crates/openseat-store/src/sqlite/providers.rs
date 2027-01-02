//! `providers` and `device_codes`.

use super::{
    SqliteStore, execute, fetch_list, fetch_opt, get, json, map_error, parsed, parsed_opt,
    repeated_insert, word,
};
use crate::model::{
    DeviceCode, DeviceCodeId, DeviceCodeState, DevicePoll, DeviceStart, DeviceStartLimit,
    IdentityId, Millis, ProviderRecord,
};
use crate::repo::{ProviderRepo, StoreError, StoreResult};
use openseat_types::id::UserId;
use sqlx::sqlite::SqliteRow;

fn record_from(row: &SqliteRow) -> StoreResult<ProviderRecord> {
    Ok(ProviderRecord {
        created_at: get(row, "created_at")?,
        provider_id: get(row, "provider_id")?,
        issuer: get(row, "issuer")?,
    })
}

/// The pending codes of one `client_prefix`: `?1` the prefix, `?2` now.
const PENDING_FROM_PREFIX: &str = "SELECT COUNT(*) FROM device_codes
     WHERE client_prefix = ?1 AND state = 'pending' AND expires_at > ?2";

/// The pending codes of everyone: `?1` now.
const PENDING: &str =
    "SELECT COUNT(*) FROM device_codes WHERE state = 'pending' AND expires_at > ?1";

/// Expires the oldest pending code of the `client_prefix` with the most
/// pending codes, and of those the one with the oldest code: `?1` now.
/// Both reads are of the index `device_codes_pending_prefix` alone, which
/// holds only pending codes, so the cost is one pass over at most the
/// codes that wait.
const EVICT: &str = "UPDATE device_codes
     SET updated_at = ?1, revision = revision + 1, expires_at = ?1
     WHERE id = (
        SELECT id FROM device_codes INDEXED BY device_codes_pending_prefix
        WHERE state = 'pending' AND expires_at > ?1 AND client_prefix = (
            SELECT client_prefix FROM device_codes INDEXED BY device_codes_pending_prefix
            WHERE state = 'pending' AND expires_at > ?1
            GROUP BY client_prefix
            ORDER BY COUNT(*) DESC, MIN(created_at), client_prefix
            LIMIT 1)
        ORDER BY created_at, id
        LIMIT 1)";

fn device_code_from(row: &SqliteRow) -> StoreResult<DeviceCode> {
    Ok(DeviceCode {
        id: parsed(row, "id")?,
        created_at: get(row, "created_at")?,
        updated_at: get(row, "updated_at")?,
        revision: get(row, "revision")?,
        device_code_hash: get(row, "device_code_hash")?,
        user_code_hash: get(row, "user_code_hash")?,
        label: get(row, "label")?,
        client_addr: parsed(row, "client_addr")?,
        client_net: get(row, "client_net")?,
        client_prefix: get(row, "client_prefix")?,
        scopes: json(row, "scopes")?,
        user_id: parsed_opt(row, "user_id")?,
        state: word(row, "state", DeviceCodeState::parse)?,
        last_polled_at: get(row, "last_polled_at")?,
        expires_at: get(row, "expires_at")?,
        decided_at: get(row, "decided_at")?,
        fresh: get::<i64>(row, "fresh")? != 0,
        signed_in_at: get(row, "signed_in_at")?,
    })
}

fn insert_device_code_query(
    code: &DeviceCode,
) -> sqlx::query::Query<'static, sqlx::Sqlite, sqlx::sqlite::SqliteArguments> {
    sqlx::query(
        "INSERT INTO device_codes (id, created_at, updated_at, revision,
            device_code_hash, user_code_hash, label, client_addr, client_net, client_prefix,
            scopes, user_id, state, last_polled_at, expires_at, decided_at, fresh, signed_in_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT (id) DO NOTHING",
    )
    .bind(code.id.to_string())
    .bind(code.created_at)
    .bind(code.updated_at)
    .bind(code.revision)
    .bind(code.device_code_hash.clone())
    .bind(code.user_code_hash.clone())
    .bind(code.label.clone())
    .bind(code.client_addr.to_string())
    .bind(code.client_net.clone())
    .bind(code.client_prefix.clone())
    .bind(scopes_text(&code.scopes))
    .bind(code.user_id.map(|u| u.to_string()))
    .bind(code.state.as_str())
    .bind(code.last_polled_at)
    .bind(code.expires_at)
    .bind(code.decided_at)
    .bind(i64::from(code.fresh))
    .bind(code.signed_in_at)
}

fn scopes_text(scopes: &[String]) -> String {
    serde_json::to_string(scopes).expect("scopes serialise to JSON")
}

impl SqliteStore {
    async fn device_code_on<'c, E>(
        &self,
        on: E,
        id: DeviceCodeId,
    ) -> StoreResult<Option<DeviceCode>>
    where
        E: sqlx::Executor<'c, Database = sqlx::Sqlite>,
    {
        fetch_opt(
            sqlx::query("SELECT * FROM device_codes WHERE id = ?").bind(id.to_string()),
            on,
            device_code_from,
        )
        .await
    }
}

impl SqliteStore {
    /// What the database at `path` holds about providers: the recorded
    /// issuers and all groups. Over a connection of its own that only
    /// reads, so it does not take the lock that keeps a second Hub away
    /// and works while the Hub runs. For the operator's check command. A
    /// database that does not exist, or that an older release left, holds
    /// nothing about providers.
    pub async fn read_provider_facts(
        path: &std::path::Path,
    ) -> StoreResult<(Vec<ProviderRecord>, Vec<crate::model::Group>)> {
        use sqlx::Row;
        if !path.is_file() {
            return Ok((Vec::new(), Vec::new()));
        }
        let options = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(path)
            .read_only(true)
            .busy_timeout(std::time::Duration::from_secs(5));
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .map_err(map_error)?;
        let read = async {
            let has_providers: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'providers'",
            )
            .fetch_one(&pool)
            .await
            .map_err(map_error)?;
            if has_providers == 0 {
                return Ok((Vec::new(), Vec::new()));
            }
            let records = fetch_list(
                sqlx::query("SELECT * FROM providers ORDER BY provider_id"),
                &pool,
                record_from,
            )
            .await?;
            let rows = sqlx::query("SELECT * FROM groups ORDER BY name")
                .fetch_all(&pool)
                .await
                .map_err(map_error)?;
            let mut groups = Vec::with_capacity(rows.len());
            for row in &rows {
                groups.push(crate::model::Group {
                    id: parsed(row, "id")?,
                    created_at: get(row, "created_at")?,
                    updated_at: get(row, "updated_at")?,
                    revision: get(row, "revision")?,
                    name: row.try_get("name").map_err(map_error)?,
                    source: get(row, "source")?,
                });
            }
            Ok((records, groups))
        }
        .await;
        super::close_pool(&pool).await;
        read
    }

    /// The names of the groups that hold the server role `key`, read as
    /// [`Self::read_provider_facts`] reads. Empty for a database that does
    /// not exist or has no such column yet.
    pub async fn read_groups_holding_role(
        path: &std::path::Path,
        key: &str,
    ) -> StoreResult<Vec<String>> {
        if !path.is_file() {
            return Ok(Vec::new());
        }
        let options = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(path)
            .read_only(true)
            .busy_timeout(std::time::Duration::from_secs(5));
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .map_err(map_error)?;
        let read = async {
            let has_column: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM pragma_table_info('groups') WHERE name = 'server_role'",
            )
            .fetch_one(&pool)
            .await
            .map_err(map_error)?;
            if has_column == 0 {
                return Ok(Vec::new());
            }
            sqlx::query_scalar("SELECT name FROM groups WHERE server_role = ? ORDER BY name")
                .bind(key)
                .fetch_all(&pool)
                .await
                .map_err(map_error)
        }
        .await;
        super::close_pool(&pool).await;
        read
    }

    /// The names of the server roles, read as [`Self::read_provider_facts`]
    /// reads. `None` for a database that does not exist or that has no
    /// roles yet: the Hub makes the seeded roles at its start.
    pub async fn read_server_role_names(
        path: &std::path::Path,
    ) -> StoreResult<Option<Vec<String>>> {
        if !path.is_file() {
            return Ok(None);
        }
        let options = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(path)
            .read_only(true)
            .busy_timeout(std::time::Duration::from_secs(5));
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .map_err(map_error)?;
        let read = async {
            let has_roles: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'roles'",
            )
            .fetch_one(&pool)
            .await
            .map_err(map_error)?;
            if has_roles == 0 {
                return Ok(None);
            }
            let names: Vec<String> =
                sqlx::query_scalar("SELECT name FROM roles WHERE kind = 'server' ORDER BY name")
                    .fetch_all(&pool)
                    .await
                    .map_err(map_error)?;
            Ok(Some(names))
        }
        .await;
        super::close_pool(&pool).await;
        read
    }

    /// The names of the accounts of the database at `path` that start with
    /// `prefix`, in order. Read as [`Self::read_provider_facts`] reads; none
    /// for a database that does not exist.
    pub async fn read_accounts_named(
        path: &std::path::Path,
        prefix: &str,
    ) -> StoreResult<Vec<String>> {
        if !path.is_file() {
            return Ok(Vec::new());
        }
        let options = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(path)
            .read_only(true)
            .busy_timeout(std::time::Duration::from_secs(5));
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .map_err(map_error)?;
        let read = async {
            let has_table: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'users'",
            )
            .fetch_one(&pool)
            .await
            .map_err(map_error)?;
            if has_table == 0 {
                return Ok(Vec::new());
            }
            sqlx::query_scalar(
                "SELECT name FROM users WHERE substr(name, 1, length(?1)) = ?1 ORDER BY name",
            )
            .bind(prefix)
            .fetch_all(&pool)
            .await
            .map_err(map_error)
        }
        .await;
        super::close_pool(&pool).await;
        read
    }

    /// How many enabled accounts of the database at `path` have an email
    /// address that is not verified, and so get no mail unless the
    /// operator allows it. Read as [`Self::read_provider_facts`] reads; 0
    /// for a database that does not exist or that an older release left.
    pub async fn count_unverified_addresses(path: &std::path::Path) -> StoreResult<u64> {
        if !path.is_file() {
            return Ok(0);
        }
        let options = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(path)
            .read_only(true)
            .busy_timeout(std::time::Duration::from_secs(5));
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .map_err(map_error)?;
        let read = async {
            let has_column: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM pragma_table_info('users') WHERE name = 'email_verified'",
            )
            .fetch_one(&pool)
            .await
            .map_err(map_error)?;
            if has_column == 0 {
                return Ok(0);
            }
            let count: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM users
                 WHERE email IS NOT NULL AND email_verified = 0 AND disabled = 0",
            )
            .fetch_one(&pool)
            .await
            .map_err(map_error)?;
            Ok(u64::try_from(count).unwrap_or(0))
        }
        .await;
        super::close_pool(&pool).await;
        read
    }
}

impl ProviderRepo for SqliteStore {
    async fn provider_record(&self, provider_id: &str) -> StoreResult<Option<ProviderRecord>> {
        fetch_opt(
            sqlx::query("SELECT * FROM providers WHERE provider_id = ?").bind(provider_id),
            &self.readers,
            record_from,
        )
        .await
    }

    async fn record_provider(
        &self,
        provider_id: &str,
        issuer: &str,
        now: Millis,
    ) -> StoreResult<ProviderRecord> {
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        execute(
            sqlx::query(
                "INSERT INTO providers (id, created_at, provider_id, issuer)
                 VALUES (?, ?, ?, ?)
                 ON CONFLICT (provider_id) DO NOTHING",
            )
            // Any unique text serves as the row's id; a record is found by
            // its provider id.
            .bind(IdentityId::new().to_string())
            .bind(now)
            .bind(provider_id)
            .bind(issuer),
            &mut *tx,
        )
        .await?;
        let stored = sqlx::query("SELECT * FROM providers WHERE provider_id = ?")
            .bind(provider_id)
            .fetch_one(&mut *tx)
            .await
            .map_err(map_error)?;
        let record = record_from(&stored)?;
        tx.commit().await.map_err(map_error)?;
        Ok(record)
    }

    async fn list_provider_records(&self) -> StoreResult<Vec<ProviderRecord>> {
        fetch_list(
            sqlx::query("SELECT * FROM providers ORDER BY provider_id"),
            &self.readers,
            record_from,
        )
        .await
    }

    async fn insert_device_code(&self, code: &DeviceCode) -> StoreResult<()> {
        let changed = execute(insert_device_code_query(code), &self.writer).await?;
        if changed == 0 {
            return repeated_insert(self.device_code_on(&self.writer, code.id).await?, code);
        }
        Ok(())
    }

    async fn start_device_code(
        &self,
        code: &DeviceCode,
        now: Millis,
        limit: DeviceStartLimit,
    ) -> StoreResult<DeviceStart> {
        // The writer has one connection, so the counts and the insert of
        // this transaction are one step for every other start.
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        let from_net: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM device_codes WHERE client_net = ? AND created_at >= ?",
        )
        .bind(&code.client_net)
        .bind(limit.since)
        .fetch_one(&mut *tx)
        .await
        .map_err(map_error)?;
        if u64::try_from(from_net).unwrap_or(u64::MAX) >= limit.max_from_net {
            return Ok(DeviceStart::TooManyFromNet);
        }
        let pending_from_net: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM device_codes
             WHERE client_net = ? AND state = 'pending' AND expires_at > ?",
        )
        .bind(&code.client_net)
        .bind(now)
        .fetch_one(&mut *tx)
        .await
        .map_err(map_error)?;
        if u64::try_from(pending_from_net).unwrap_or(u64::MAX) >= limit.max_pending_from_net {
            return Ok(DeviceStart::TooManyFromNet);
        }
        let pending_from_prefix: i64 = sqlx::query_scalar(PENDING_FROM_PREFIX)
            .bind(&code.client_prefix)
            .bind(now)
            .fetch_one(&mut *tx)
            .await
            .map_err(map_error)?;
        if u64::try_from(pending_from_prefix).unwrap_or(u64::MAX) >= limit.max_pending_from_prefix {
            return Ok(DeviceStart::TooManyFromNet);
        }
        let pending: i64 = sqlx::query_scalar(PENDING)
            .bind(now)
            .fetch_one(&mut *tx)
            .await
            .map_err(map_error)?;
        // Room for one more. Normally one code goes; more only when the
        // limit was lowered.
        let over = u64::try_from(pending)
            .unwrap_or(u64::MAX)
            .saturating_add(1)
            .saturating_sub(limit.max_pending);
        if over > 0 && !limit.may_evict {
            return Ok(DeviceStart::Busy);
        }
        let mut evicted = 0;
        for _ in 0..over {
            let changed = execute(sqlx::query(EVICT).bind(now), &mut *tx).await?;
            if changed == 0 {
                break;
            }
            evicted += changed;
        }
        let changed = execute(insert_device_code_query(code), &mut *tx).await?;
        if changed == 0 {
            // The id is new for every start; a row under it is not this one.
            return Err(StoreError::NameTaken);
        }
        tx.commit().await.map_err(map_error)?;
        Ok(DeviceStart::Stored { evicted })
    }

    async fn device_code(&self, id: DeviceCodeId) -> StoreResult<Option<DeviceCode>> {
        self.device_code_on(&self.readers, id).await
    }

    async fn device_code_by_user_code(
        &self,
        user_code_hash: &str,
    ) -> StoreResult<Option<DeviceCode>> {
        fetch_opt(
            sqlx::query("SELECT * FROM device_codes WHERE user_code_hash = ?").bind(user_code_hash),
            &self.readers,
            device_code_from,
        )
        .await
    }

    async fn decide_device_code(
        &self,
        id: DeviceCodeId,
        user: UserId,
        approved_scopes: Option<&[String]>,
        signed_in_at: Option<Millis>,
        now: Millis,
    ) -> StoreResult<Option<DeviceCode>> {
        let state = match approved_scopes {
            Some(_) => DeviceCodeState::Approved,
            None => DeviceCodeState::Denied,
        };
        // One statement on the one writer: of several callers, one finds
        // the row pending.
        let row = sqlx::query(
            "UPDATE device_codes
             SET updated_at = ?, revision = revision + 1, state = ?, user_id = ?,
                 scopes = COALESCE(?, scopes), decided_at = ?, signed_in_at = ?
             WHERE id = ? AND state = 'pending' AND expires_at > ?
             RETURNING *",
        )
        .bind(now)
        .bind(state.as_str())
        .bind(user.to_string())
        .bind(approved_scopes.map(scopes_text))
        .bind(now)
        .bind(approved_scopes.and(signed_in_at))
        .bind(id.to_string())
        .bind(now)
        .fetch_optional(&self.writer)
        .await
        .map_err(map_error)?;
        row.as_ref().map(device_code_from).transpose()
    }

    async fn poll_device_code(
        &self,
        device_code_hash: &str,
        now: Millis,
        min_interval: Millis,
    ) -> StoreResult<DevicePoll> {
        // Anyone can poll with any text. A poll that changes nothing must
        // not take the one writer: only a code that exists, is not used up
        // and has not expired is polled in earnest.
        let seen = fetch_opt(
            sqlx::query("SELECT * FROM device_codes WHERE device_code_hash = ?")
                .bind(device_code_hash),
            &self.readers,
            device_code_from,
        )
        .await?;
        match seen {
            None => return Ok(DevicePoll::Unknown),
            Some(code) if code.state == DeviceCodeState::Used => return Ok(DevicePoll::Unknown),
            Some(code) if code.expires_at <= now => return Ok(DevicePoll::Expired),
            Some(_) => {}
        }
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        let Some(code) = fetch_opt(
            sqlx::query("SELECT * FROM device_codes WHERE device_code_hash = ?")
                .bind(device_code_hash),
            &mut *tx,
            device_code_from,
        )
        .await?
        else {
            return Ok(DevicePoll::Unknown);
        };
        if code.state == DeviceCodeState::Used {
            return Ok(DevicePoll::Unknown);
        }
        if code.expires_at <= now {
            return Ok(DevicePoll::Expired);
        }
        let too_soon = code
            .last_polled_at
            .is_some_and(|last| now.saturating_sub(last) < min_interval);
        let granted = !too_soon && code.state == DeviceCodeState::Approved;
        let state = if granted {
            DeviceCodeState::Used
        } else {
            code.state
        };
        execute(
            sqlx::query(
                "UPDATE device_codes
                 SET updated_at = ?, revision = revision + 1, state = ?, last_polled_at = ?
                 WHERE id = ?",
            )
            .bind(now)
            .bind(state.as_str())
            .bind(now)
            .bind(code.id.to_string()),
            &mut *tx,
        )
        .await?;
        tx.commit().await.map_err(map_error)?;
        Ok(if too_soon {
            DevicePoll::TooSoon
        } else {
            match code.state {
                DeviceCodeState::Pending => DevicePoll::Pending,
                DeviceCodeState::Denied => DevicePoll::Denied,
                DeviceCodeState::Approved => DevicePoll::Granted(Box::new(DeviceCode {
                    updated_at: now,
                    revision: code.revision + 1,
                    state: DeviceCodeState::Used,
                    last_polled_at: Some(now),
                    ..code
                })),
                DeviceCodeState::Used => DevicePoll::Unknown,
            }
        })
    }

    async fn delete_approved_device_codes_of_user(&self, user: UserId) -> StoreResult<u64> {
        execute(
            sqlx::query("DELETE FROM device_codes WHERE user_id = ? AND state = 'approved'")
                .bind(user.to_string()),
            &self.writer,
        )
        .await
    }

    async fn delete_expired_device_codes(&self, now: Millis) -> StoreResult<u64> {
        execute(
            sqlx::query("DELETE FROM device_codes WHERE expires_at <= ?").bind(now),
            &self.writer,
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sqlite::SqliteStore;
    use sqlx::Row;

    /// What SQLite will do for `sql`, one step per line.
    async fn plan(store: &SqliteStore, sql: &'static str) -> String {
        let rows = sqlx::query(crate::sqlite::built(
            "EXPLAIN QUERY PLAN {sql}",
            &[("{sql}", sql)],
        ))
        .bind(0_i64)
        .bind(0_i64)
        .fetch_all(&store.writer)
        .await
        .unwrap();
        rows.iter()
            .map(|row| row.get::<String, _>("detail"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[tokio::test]
    async fn the_counts_and_the_choice_of_a_code_to_make_room_read_the_index_of_pending_codes() {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteStore::open(&dir.path().join("hub.db"), 0)
            .await
            .unwrap();
        for sql in [PENDING_FROM_PREFIX, PENDING] {
            let plan = plan(&store, sql).await;
            assert!(
                plan.contains("USING COVERING INDEX device_codes_pending_prefix"),
                "{sql}:\n{plan}"
            );
        }
        // The choice of the network reads the index alone; the code of that
        // network is found by the index too, and only its rows are read.
        let plan = plan(&store, EVICT).await;
        assert!(
            plan.contains("USING COVERING INDEX device_codes_pending_prefix"),
            "{plan}"
        );
        assert!(
            plan.contains("USING INDEX device_codes_pending_prefix (client_prefix=?)"),
            "{plan}"
        );
        assert!(!plan.contains("SCAN device_codes\n"), "{plan}");
        assert!(!plan.ends_with("SCAN device_codes"), "{plan}");
    }
}
