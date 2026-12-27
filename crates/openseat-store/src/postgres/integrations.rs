//! `integrations`, `connections` and `sources`, and the source columns of
//! `deployments` (stage 2b).

use super::accounts::LOCK_USER;
use super::spaces::{LOCK_SPACE, secret_from};
use super::tx::{End, Tx, TxResult};
use super::{PgStore, corrupt, get, json, parsed, sql, unmatched, word};
use crate::model::{
    Approved, Attachment, Connection, DeploymentSource, Grant, Integration, Millis, Owner,
    SealedTokens, Secret, Source, Space, SpaceHub,
};
use crate::repo::{IntegrationRepo, StoreError, StoreResult};
use openseat_types::api::hub_socket::AttachedAs;
use openseat_types::api::integrations::{ConnectionState, IntegrationKind, Template};
use openseat_types::api::sources::FollowStop;
use openseat_types::id::{
    ConnectionId, DeploymentId, GrantId, IntegrationId, SpaceId, UserId, VersionId,
};
use sqlx::postgres::PgRow;

/// The integration deleted (kind P): a connection, an attachment or a
/// grant that would refer to it waits, and then finds it gone.
pub(crate) const LOCK_INTEGRATION_TO_DELETE: &str =
    "SELECT 1 FROM integrations WHERE id = $1 FOR UPDATE";

const INTEGRATION: &str = "SELECT * FROM integrations WHERE id = $1";
const CONNECTION: &str = "SELECT * FROM connections WHERE id = $1";
const CONNECTION_OF: &str = "SELECT * FROM connections WHERE user_id = $1 AND integration_id = $2";
const SOURCE: &str = "SELECT * FROM sources WHERE space_id = $1";

/// The spaces that have the integration `$1` attached, in the order of
/// their ids, with their rows locked: the first statement of a
/// transaction that changes an integration (stage 5, piece 5.2c2).
pub(crate) const LOCK_ATTACHED_SPACES: &str = "SELECT s.id FROM spaces s
    JOIN space_integrations si ON si.space_id = s.id
    WHERE si.integration_id = $1 ORDER BY s.id FOR NO KEY UPDATE OF s";

fn to_json<T: serde::Serialize>(value: &T) -> String {
    serde_json::to_string(value).expect("plain values serialise to JSON")
}

fn integration_from(row: &PgRow) -> StoreResult<Integration> {
    let endpoints: Option<String> = get(row, "endpoints")?;
    let endpoints = match endpoints {
        Some(text) => Some(serde_json::from_str(&text).map_err(|_| corrupt("endpoints"))?),
        None => None,
    };
    Ok(Integration {
        id: parsed(row, "id")?,
        created_at: get(row, "created_at")?,
        updated_at: get(row, "updated_at")?,
        revision: get(row, "revision")?,
        name: get(row, "name")?,
        display_name: get(row, "display_name")?,
        template: word(row, "template", Template::parse)?,
        kind: word(row, "kind", IntegrationKind::parse)?,
        base_url: get(row, "base_url")?,
        endpoints,
        client_id: get(row, "client_id")?,
        client_secret_key_id: get(row, "client_secret_key_id")?,
        client_secret_ciphertext: get(row, "client_secret_ciphertext")?,
        scopes: json(row, "scopes")?,
    })
}

fn connection_from(row: &PgRow) -> StoreResult<Connection> {
    Ok(Connection {
        id: parsed(row, "id")?,
        created_at: get(row, "created_at")?,
        updated_at: get(row, "updated_at")?,
        revision: get(row, "revision")?,
        user_id: parsed(row, "user_id")?,
        integration_id: parsed(row, "integration_id")?,
        account_id: get(row, "account_id")?,
        account_name: get(row, "account_name")?,
        tokens: SealedTokens {
            key_id: get(row, "key_id")?,
            access_ciphertext: get(row, "access_ciphertext")?,
            refresh_ciphertext: get(row, "refresh_ciphertext")?,
            access_expires_at: get(row, "access_expires_at")?,
        },
        granted_scopes: json(row, "granted_scopes")?,
        state: word(row, "state", ConnectionState::parse)?,
        generation: get(row, "generation")?,
        connected_at: get(row, "connected_at")?,
    })
}

fn source_from(row: &PgRow) -> StoreResult<Source> {
    Ok(Source {
        space_id: parsed(row, "space_id")?,
        created_at: get(row, "created_at")?,
        updated_at: get(row, "updated_at")?,
        revision: get(row, "revision")?,
        integration_id: parsed(row, "integration_id")?,
        repository: get(row, "repository")?,
        git_ref: get(row, "ref")?,
        path: get(row, "path")?,
        set_by: parsed(row, "set_by")?,
        set_at: get(row, "set_at")?,
        follow: get(row, "follow")?,
        tried_commit: get(row, "tried_commit")?,
        tries: get(row, "tries")?,
        tried_given_up: get(row, "tried_given_up")?,
        stopped_reason: {
            let text: Option<String> = get(row, "stopped_reason")?;
            match text {
                Some(text) => {
                    Some(FollowStop::parse(&text).ok_or_else(|| corrupt("stopped_reason"))?)
                }
                None => None,
            }
        },
        poll_requested_at: get(row, "poll_requested_at")?,
        early_polled_at: get(row, "early_polled_at")?,
    })
}

pub(super) fn deployment_source_from(row: &PgRow) -> StoreResult<Option<DeploymentSource>> {
    let repository: Option<String> = get(row, "source_repository")?;
    let git_ref: Option<String> = get(row, "source_ref")?;
    let commit: Option<String> = get(row, "source_commit")?;
    Ok(match (repository, git_ref, commit) {
        (Some(repository), Some(git_ref), Some(commit)) => Some(DeploymentSource {
            repository,
            git_ref,
            commit,
        }),
        _ => None,
    })
}

fn user_of_connection_from(row: &PgRow) -> StoreResult<String> {
    get(row, "user_id")
}

/// The ids of the spaces that have the integration attached, with their
/// rows locked in the order of their ids, before the integration's own
/// row: one order of locks for both methods that change an integration,
/// and the space's row before its placement row. A transaction whose
/// guard a test took out locks nothing and gets none.
async fn attached_spaces(tx: &mut Tx<'_>, integration: &str) -> TxResult<Vec<String>> {
    Ok(tx
        .lock_ids(sql(LOCK_ATTACHED_SPACES).bind(integration))
        .await?
        .unwrap_or_default())
}

/// Raises the number of each of the spaces, in the caller's transaction:
/// an integration changed (stage 5, piece 5.2c2). Their rows are locked
/// already, in the order of their ids; their placement rows are taken in
/// the same order.
async fn raise_spaces_in(tx: &mut Tx<'_>, spaces: &[String]) -> TxResult<()> {
    for space in spaces {
        super::placement::raise_in(tx, space).await?;
    }
    Ok(())
}

/// The spaces that got the integration attached between the first read of
/// them and the lock of its row (C144 L4, `attached` was read before the
/// lock): they are locked now, in the order of their ids, and their
/// numbers are raised with the others. The row of the integration is
/// locked, so no further attachment can come. A deadlock with an
/// attachment that holds the space and waits for the integration is
/// retried by the caller. A transaction whose guard a test took out locks
/// nothing and finds none.
async fn attached_late(
    tx: &mut Tx<'_>,
    integration: &str,
    earlier: &[String],
) -> TxResult<Vec<String>> {
    let now = attached_spaces(tx, integration).await?;
    Ok(now
        .into_iter()
        .filter(|space| !earlier.contains(space))
        .collect())
}

impl IntegrationRepo for PgStore {
    async fn insert_integration(&self, i: &Integration) -> StoreResult<()> {
        let endpoints = i.endpoints.as_ref().map(to_json);
        with_retry!(self, "insert_integration", |tx| {
            tx.execute(
                sql(
                    "INSERT INTO integrations (id, created_at, updated_at, revision, name,
                        display_name, template, kind, base_url, endpoints, client_id,
                        client_secret_key_id, client_secret_ciphertext, scopes)
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)",
                )
                .bind(i.id.to_string())
                .bind(i.created_at)
                .bind(i.updated_at)
                .bind(i.revision)
                .bind(&i.name)
                .bind(&i.display_name)
                .bind(i.template.as_str())
                .bind(i.kind.as_str())
                .bind(&i.base_url)
                .bind(&endpoints)
                .bind(&i.client_id)
                .bind(&i.client_secret_key_id)
                .bind(&i.client_secret_ciphertext)
                .bind(to_json(&i.scopes)),
            )
            .await?;
            Ok(End::Commit(()))
        })
    }

    async fn integration(&self, id: IntegrationId) -> StoreResult<Option<Integration>> {
        self.fetch_opt(sql(INTEGRATION).bind(id.to_string()), integration_from)
            .await
    }

    async fn integration_by_name(&self, name: &str) -> StoreResult<Option<Integration>> {
        self.fetch_opt(
            sql("SELECT * FROM integrations WHERE name = $1").bind(name),
            integration_from,
        )
        .await
    }

    async fn list_integrations(&self) -> StoreResult<Vec<Integration>> {
        self.fetch_list(
            sql("SELECT * FROM integrations ORDER BY name"),
            integration_from,
        )
        .await
    }

    async fn update_integration(
        &self,
        i: &Integration,
        scopes_changed: bool,
        now: Millis,
    ) -> StoreResult<Integration> {
        with_retry!(self, "update_integration", |tx| {
            // The spaces that have it attached first, in the order of
            // their ids, then the integration's compare-and-set, which
            // locks its row (stage 5, piece 5.2c2).
            let attached = attached_spaces(tx, &i.id.to_string()).await?;
            let written = tx
                .optional(
                    sql(
                        "UPDATE integrations SET updated_at = $1, revision = revision + 1,
                            display_name = $2, client_secret_key_id = $3,
                            client_secret_ciphertext = $4, scopes = $5
                         WHERE id = $6 AND revision = $7
                         RETURNING *",
                    )
                    .bind(now)
                    .bind(&i.display_name)
                    .bind(&i.client_secret_key_id)
                    .bind(&i.client_secret_ciphertext)
                    .bind(to_json(&i.scopes))
                    .bind(i.id.to_string())
                    .bind(i.revision),
                    integration_from,
                )
                .await?;
            let Some(written) = written else {
                let stored = tx
                    .optional(sql(INTEGRATION).bind(i.id.to_string()), integration_from)
                    .await?;
                return Err(unmatched(stored).into());
            };
            if scopes_changed {
                tx.execute(
                    sql(
                        "UPDATE connections SET state = 'reconnect_needed', updated_at = $1,
                            revision = revision + 1, generation = generation + 1
                         WHERE integration_id = $2",
                    )
                    .bind(now)
                    .bind(i.id.to_string()),
                )
                .await?;
            }
            // An integration changed: the numbers of the spaces that
            // have it attached move with the write, those attached
            // since the first read included.
            raise_spaces_in(tx, &attached).await?;
            let late = attached_late(tx, &i.id.to_string(), &attached).await?;
            raise_spaces_in(tx, &late).await?;
            Ok(End::Commit(written))
        })
    }

    async fn delete_integration(&self, id: IntegrationId) -> StoreResult<Vec<Connection>> {
        let id = id.to_string();
        with_retry!(self, "delete_integration", |tx| {
            // The spaces that have it attached first, in the order of
            // their ids, then the integration's own row: the same order
            // of locks as `update_integration` (stage 5, piece 5.2c2).
            let attached = attached_spaces(tx, &id).await?;
            tx.guard_row(sql(LOCK_INTEGRATION_TO_DELETE).bind(&id))
                .await?;
            let late = attached_late(tx, &id, &attached).await?;
            let connections = tx
                .all(
                    sql("SELECT * FROM connections WHERE integration_id = $1 ORDER BY id")
                        .bind(&id),
                    connection_from,
                )
                .await?;
            for text in [
                "DELETE FROM grants WHERE integration_id = $1",
                "DELETE FROM space_integrations WHERE integration_id = $1",
                "DELETE FROM sources WHERE integration_id = $1",
                "DELETE FROM connections WHERE integration_id = $1",
                "DELETE FROM integrations WHERE id = $1",
            ] {
                tx.execute(sql(text).bind(&id)).await?;
            }
            // An integration deleted: the numbers of the spaces that had
            // it attached move with the write that detached them. The
            // spaces that got it attached after the first read are found
            // before the rows go (C144 L4).
            raise_spaces_in(tx, &attached).await?;
            raise_spaces_in(tx, &late).await?;
            Ok(End::Commit(connections))
        })
    }

    async fn count_connections(&self, integration: IntegrationId) -> StoreResult<u64> {
        let n = self
            .fetch_one(
                sql("SELECT COUNT(*) AS n FROM connections WHERE integration_id = $1")
                    .bind(integration.to_string()),
                |r| get::<i64, _>(r, "n"),
            )
            .await?;
        Ok(u64::try_from(n).unwrap_or(0))
    }

    async fn connection(
        &self,
        user: UserId,
        integration: IntegrationId,
    ) -> StoreResult<Option<Connection>> {
        self.fetch_opt(
            sql(CONNECTION_OF)
                .bind(user.to_string())
                .bind(integration.to_string()),
            connection_from,
        )
        .await
    }

    async fn connection_by_id(&self, id: ConnectionId) -> StoreResult<Option<Connection>> {
        self.fetch_opt(sql(CONNECTION).bind(id.to_string()), connection_from)
            .await
    }

    async fn list_connections_of_user(&self, user: UserId) -> StoreResult<Vec<Connection>> {
        self.fetch_list(
            sql("SELECT * FROM connections WHERE user_id = $1 ORDER BY created_at, id")
                .bind(user.to_string()),
            connection_from,
        )
        .await
    }

    async fn list_connections(&self) -> StoreResult<Vec<Connection>> {
        self.fetch_list(
            sql("SELECT * FROM connections ORDER BY id"),
            connection_from,
        )
        .await
    }

    async fn put_connection(&self, c: &Connection) -> StoreResult<Connection> {
        let user = c.user_id.to_string();
        with_retry!(self, "put_connection", |tx| {
            // The user owns their connections and the grants that rest on
            // them: a grant checked against the account replaced here
            // waits, or is checked again after.
            tx.guard_row(sql(LOCK_USER).bind(&user)).await?;
            let existing = tx
                .optional(
                    sql(CONNECTION_OF)
                        .bind(&user)
                        .bind(c.integration_id.to_string()),
                    connection_from,
                )
                .await?;
            let updated = match existing {
                Some(stored) if stored.id != c.id => return Err(StoreError::Conflict.into()),
                Some(_) => {
                    tx.optional(
                        sql(
                            "UPDATE connections SET updated_at = $1, revision = revision + 1,
                                account_id = $2, account_name = $3, key_id = $4,
                                access_ciphertext = $5, refresh_ciphertext = $6,
                                access_expires_at = $7, granted_scopes = $8, state = $9,
                                generation = generation + 1, connected_at = $10
                             WHERE id = $11
                             RETURNING *",
                        )
                        .bind(c.updated_at)
                        .bind(&c.account_id)
                        .bind(&c.account_name)
                        .bind(&c.tokens.key_id)
                        .bind(&c.tokens.access_ciphertext)
                        .bind(&c.tokens.refresh_ciphertext)
                        .bind(c.tokens.access_expires_at)
                        .bind(to_json(&c.granted_scopes))
                        .bind(c.state.as_str())
                        .bind(c.connected_at)
                        .bind(c.id.to_string()),
                        connection_from,
                    )
                    .await?
                }
                None => None,
            };
            // A connection read above and deleted since with its integration
            // (which takes the integration's guard, not the user's) is
            // inserted again: the integration's key then refuses it with
            // `InUse`, as on SQLite (B2-5 of the review of 5.1-B2).
            let stored = match updated {
                Some(stored) => Some(stored),
                None => {
                    tx.optional(
                        sql(
                            "INSERT INTO connections (id, created_at, updated_at, revision,
                                user_id, integration_id, account_id, account_name, key_id,
                                access_ciphertext, refresh_ciphertext, access_expires_at,
                                granted_scopes, state, generation, connected_at)
                             VALUES ($1, $2, $3, 1, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13,
                                1, $14)
                             RETURNING *",
                        )
                        .bind(c.id.to_string())
                        .bind(c.created_at)
                        .bind(c.updated_at)
                        .bind(&user)
                        .bind(c.integration_id.to_string())
                        .bind(&c.account_id)
                        .bind(&c.account_name)
                        .bind(&c.tokens.key_id)
                        .bind(&c.tokens.access_ciphertext)
                        .bind(&c.tokens.refresh_ciphertext)
                        .bind(c.tokens.access_expires_at)
                        .bind(to_json(&c.granted_scopes))
                        .bind(c.state.as_str())
                        .bind(c.connected_at),
                        connection_from,
                    )
                    .await?
                }
            };
            match stored {
                Some(stored) => Ok(End::Commit(stored)),
                None => Err(StoreError::NotFound.into()),
            }
        })
    }

    async fn replace_connection_tokens(
        &self,
        id: ConnectionId,
        generation: i64,
        tokens: &SealedTokens,
        now: Millis,
    ) -> StoreResult<bool> {
        let id = id.to_string();
        // A connection never moves to another user, so its user is read
        // before the transaction, to name the guard.
        let Some(user) = self
            .fetch_opt(
                sql("SELECT user_id FROM connections WHERE id = $1").bind(&id),
                user_of_connection_from,
            )
            .await?
        else {
            return Ok(false);
        };
        with_retry!(self, "replace_connection_tokens", |tx| {
            tx.guard_row(sql(LOCK_USER).bind(&user)).await?;
            let changed = tx
                .execute(
                    sql(
                        "UPDATE connections SET updated_at = $1, revision = revision + 1,
                            key_id = $2, access_ciphertext = $3, refresh_ciphertext = $4,
                            access_expires_at = $5, generation = generation + 1
                         WHERE id = $6 AND generation = $7 AND state = 'ok'",
                    )
                    .bind(now)
                    .bind(&tokens.key_id)
                    .bind(&tokens.access_ciphertext)
                    .bind(&tokens.refresh_ciphertext)
                    .bind(tokens.access_expires_at)
                    .bind(&id)
                    .bind(generation),
                )
                .await?;
            Ok(End::Commit(changed == 1))
        })
    }

    async fn set_connection_state(
        &self,
        id: ConnectionId,
        generation: i64,
        state: ConnectionState,
        now: Millis,
    ) -> StoreResult<bool> {
        with_retry!(self, "set_connection_state", |tx| {
            let changed = tx
                .execute(
                    sql(
                        "UPDATE connections SET updated_at = $1, revision = revision + 1,
                            state = $2
                         WHERE id = $3 AND generation = $4",
                    )
                    .bind(now)
                    .bind(state.as_str())
                    .bind(id.to_string())
                    .bind(generation),
                )
                .await?;
            Ok(End::Commit(changed == 1))
        })
    }

    async fn delete_connection(
        &self,
        user: UserId,
        integration: IntegrationId,
    ) -> StoreResult<Option<Connection>> {
        let user = user.to_string();
        let integration = integration.to_string();
        with_retry!(self, "delete_connection", |tx| {
            // A grant being put for this user waits, and then finds no
            // connection to rest on.
            tx.guard_row(sql(LOCK_USER).bind(&user)).await?;
            let stored = tx
                .optional(
                    sql(CONNECTION_OF).bind(&user).bind(&integration),
                    connection_from,
                )
                .await?;
            if let Some(stored) = &stored {
                // The user's grants for the integration go with the
                // connection (B10).
                tx.execute(
                    sql("DELETE FROM grants WHERE user_id = $1 AND integration_id = $2")
                        .bind(&user)
                        .bind(&integration),
                )
                .await?;
                tx.execute(
                    sql("DELETE FROM connections WHERE id = $1").bind(stored.id.to_string()),
                )
                .await?;
            }
            Ok(End::Commit(stored))
        })
    }

    async fn source(&self, space: SpaceId) -> StoreResult<Option<Source>> {
        self.fetch_opt(sql(SOURCE).bind(space.to_string()), source_from)
            .await
    }

    async fn put_source(&self, s: &Source) -> StoreResult<Source> {
        let space = s.space_id.to_string();
        with_retry!(self, "put_source", |tx| {
            // Following excludes an owner attachment (stage 2b C14): both
            // are decided under the space's guard.
            tx.guard_known(sql(LOCK_SPACE).bind(&space)).await?;
            if s.follow {
                let owner = tx
                    .optional(
                        sql("SELECT space_id FROM space_integrations
                             WHERE space_id = $1 AND attached_as = $2")
                        .bind(&space)
                        .bind(AttachedAs::Owner.as_str()),
                        |_| Ok(()),
                    )
                    .await?;
                if owner.is_some() {
                    return Err(StoreError::Conflict.into());
                }
            }
            let stored = tx
                .one(
                    sql(
                        "INSERT INTO sources (space_id, created_at, updated_at, revision,
                            integration_id, repository, ref, path, set_by, set_at, follow,
                            tried_commit, tries, tried_given_up, stopped_reason)
                         VALUES ($1, $2, $3, 1, $4, $5, $6, $7, $8, $9, $10, NULL, 0, false,
                            NULL)
                         ON CONFLICT (space_id) DO UPDATE SET updated_at = EXCLUDED.updated_at,
                            revision = sources.revision + 1,
                            integration_id = EXCLUDED.integration_id,
                            repository = EXCLUDED.repository, ref = EXCLUDED.ref,
                            path = EXCLUDED.path, set_by = EXCLUDED.set_by,
                            set_at = EXCLUDED.set_at, follow = EXCLUDED.follow,
                            tried_commit = NULL, tries = 0, tried_given_up = false,
                            stopped_reason = NULL
                         RETURNING *",
                    )
                    .bind(&space)
                    .bind(s.created_at)
                    .bind(s.updated_at)
                    .bind(s.integration_id.to_string())
                    .bind(&s.repository)
                    .bind(&s.git_ref)
                    .bind(&s.path)
                    .bind(s.set_by.to_string())
                    .bind(s.set_at)
                    .bind(s.follow),
                    source_from,
                )
                .await?;
            Ok(End::Commit(stored))
        })
    }

    async fn followed_sources(&self) -> StoreResult<Vec<Source>> {
        self.fetch_list(
            sql("SELECT * FROM sources WHERE follow = true ORDER BY space_id"),
            source_from,
        )
        .await
    }

    async fn try_followed_commit(
        &self,
        space: SpaceId,
        revision: i64,
        commit: &str,
        now: Millis,
    ) -> StoreResult<Option<Source>> {
        with_retry!(self, "try_followed_commit", |tx| {
            let stored = tx
                .optional(
                    sql("UPDATE sources SET
                            tries = CASE WHEN tried_commit = $1 THEN tries + 1 ELSE 1 END,
                            tried_given_up = CASE WHEN tried_commit = $1 THEN tried_given_up
                                ELSE false END,
                            tried_commit = $1, updated_at = $2, revision = revision + 1
                         WHERE space_id = $3 AND revision = $4 AND follow = true
                         RETURNING *")
                    .bind(commit)
                    .bind(now)
                    .bind(space.to_string())
                    .bind(revision),
                    source_from,
                )
                .await?;
            Ok(End::Commit(stored))
        })
    }

    async fn undo_followed_try(
        &self,
        space: SpaceId,
        tried: &Source,
        before: &Source,
        now: Millis,
    ) -> StoreResult<bool> {
        with_retry!(self, "undo_followed_try", |tx| {
            let changed = tx
                .execute(
                    sql("UPDATE sources SET
                            tried_commit = CASE WHEN tries = $1 THEN $2::text
                                ELSE tried_commit END,
                            tried_given_up = CASE WHEN tries = $1 THEN $3::boolean
                                ELSE false END,
                            tries = CASE WHEN tries = $1 THEN $4 ELSE tries - 1 END,
                            updated_at = $5, revision = revision + 1
                         WHERE space_id = $6 AND tried_commit = $7 AND tries >= $1
                            AND tried_given_up = false")
                    .bind(tried.tries)
                    .bind(before.tried_commit.as_deref())
                    .bind(before.tried_given_up)
                    .bind(before.tries)
                    .bind(now)
                    .bind(space.to_string())
                    .bind(tried.tried_commit.as_deref()),
                )
                .await?;
            Ok(End::Commit(changed > 0))
        })
    }

    async fn note_tried_commit(
        &self,
        space: SpaceId,
        commit: &str,
        now: Millis,
    ) -> StoreResult<()> {
        with_retry!(self, "note_tried_commit", |tx| {
            tx.execute(
                sql("UPDATE sources SET
                        tries = CASE WHEN tried_commit = $1 THEN tries + 1 ELSE 1 END,
                        tried_given_up = CASE WHEN tried_commit = $1 THEN tried_given_up
                            ELSE false END,
                        tried_commit = $1, updated_at = $2, revision = revision + 1
                     WHERE space_id = $3")
                .bind(commit)
                .bind(now)
                .bind(space.to_string()),
            )
            .await?;
            Ok(End::Commit(()))
        })
    }

    async fn give_up_tried_commit(
        &self,
        space: SpaceId,
        commit: &str,
        now: Millis,
    ) -> StoreResult<bool> {
        with_retry!(self, "give_up_tried_commit", |tx| {
            let changed = tx
                .execute(
                    sql("UPDATE sources SET tried_given_up = true, updated_at = $1,
                            revision = revision + 1
                         WHERE space_id = $2 AND tried_commit = $3 AND tried_given_up = false")
                    .bind(now)
                    .bind(space.to_string())
                    .bind(commit),
                )
                .await?;
            Ok(End::Commit(changed > 0))
        })
    }

    async fn stop_following(
        &self,
        space: SpaceId,
        revision: Option<i64>,
        reason: FollowStop,
        now: Millis,
    ) -> StoreResult<Option<Source>> {
        with_retry!(self, "stop_following", |tx| {
            let stored = tx
                .optional(
                    sql(
                        "UPDATE sources SET follow = false, stopped_reason = $1, updated_at = $2,
                            revision = revision + 1
                         WHERE space_id = $3 AND follow = true
                            AND ($4::bigint IS NULL OR revision = $4)
                         RETURNING *",
                    )
                    .bind(reason.as_str())
                    .bind(now)
                    .bind(space.to_string())
                    .bind(revision),
                    source_from,
                )
                .await?;
            Ok(End::Commit(stored))
        })
    }

    async fn record_sign_in(&self, user: UserId, at: Millis) -> StoreResult<()> {
        with_retry!(self, "record_sign_in", |tx| {
            tx.execute(
                sql("UPDATE users SET last_signin_at = $1
                     WHERE id = $2 AND (last_signin_at IS NULL OR last_signin_at < $1)")
                .bind(at)
                .bind(user.to_string()),
            )
            .await?;
            Ok(End::Commit(()))
        })
    }

    async fn last_sign_in(&self, user: UserId) -> StoreResult<Option<Millis>> {
        let found = self
            .fetch_opt(
                sql("SELECT last_signin_at FROM users WHERE id = $1").bind(user.to_string()),
                |row| get::<Option<Millis>, _>(row, "last_signin_at"),
            )
            .await?;
        Ok(found.flatten())
    }

    async fn delete_source(&self, space: SpaceId) -> StoreResult<bool> {
        with_retry!(self, "delete_source", |tx| {
            tx.guard_known(sql(LOCK_SPACE).bind(space.to_string()))
                .await?;
            let changed = tx
                .execute(sql("DELETE FROM sources WHERE space_id = $1").bind(space.to_string()))
                .await?;
            Ok(End::Commit(changed > 0))
        })
    }

    async fn set_deployment_source(
        &self,
        deployment: DeploymentId,
        source: &DeploymentSource,
    ) -> StoreResult<()> {
        with_retry!(self, "set_deployment_source", |tx| {
            let changed = tx
                .execute(
                    sql(
                        "UPDATE deployments SET source_repository = $1, source_ref = $2,
                            source_commit = $3
                         WHERE id = $4",
                    )
                    .bind(&source.repository)
                    .bind(&source.git_ref)
                    .bind(&source.commit)
                    .bind(deployment.to_string()),
                )
                .await?;
            if changed == 0 {
                return Err(StoreError::NotFound.into());
            }
            Ok(End::Commit(()))
        })
    }

    async fn deployment_source(
        &self,
        deployment: DeploymentId,
    ) -> StoreResult<Option<DeploymentSource>> {
        let found = self
            .fetch_opt(
                sql(
                    "SELECT source_repository, source_ref, source_commit FROM deployments
                     WHERE id = $1",
                )
                .bind(deployment.to_string()),
                deployment_source_from,
            )
            .await?;
        Ok(found.flatten())
    }

    async fn version_trigger(
        &self,
        version: VersionId,
    ) -> StoreResult<openseat_types::api::deployments::DeploymentTrigger> {
        use openseat_types::api::deployments::DeploymentTrigger;
        let found = self
            .fetch_opt(
                sql("SELECT trigger FROM deployments WHERE version_id = $1
                     ORDER BY created_at LIMIT 1")
                .bind(version.to_string()),
                |row| word(row, "trigger", DeploymentTrigger::parse),
            )
            .await?;
        Ok(found.unwrap_or_default())
    }

    async fn version_source(&self, version: VersionId) -> StoreResult<Option<DeploymentSource>> {
        let found = self
            .fetch_opt(
                sql(
                    "SELECT source_repository, source_ref, source_commit FROM deployments
                     WHERE version_id = $1 ORDER BY created_at LIMIT 1",
                )
                .bind(version.to_string()),
                deployment_source_from,
            )
            .await?;
        Ok(found.flatten())
    }

    async fn attachments(&self, space: SpaceId) -> StoreResult<Vec<Attachment>> {
        self.hub_attachments(space).await
    }
    async fn attachment(
        &self,
        space: SpaceId,
        integration: IntegrationId,
    ) -> StoreResult<Option<Attachment>> {
        self.hub_attachment(space, integration).await
    }
    async fn put_attachment(&self, attachment: &Attachment, owner: Owner) -> StoreResult<()> {
        self.hub_put_attachment(attachment, owner).await
    }
    async fn delete_attachment(
        &self,
        space: SpaceId,
        integration: IntegrationId,
        owner: Owner,
    ) -> StoreResult<bool> {
        self.hub_delete_attachment(space, integration, owner).await
    }
    async fn owner_changed(&self, space: SpaceId) -> StoreResult<()> {
        self.hub_owner_changed(space).await
    }
    async fn grant(
        &self,
        user: UserId,
        space: SpaceId,
        integration: IntegrationId,
    ) -> StoreResult<Option<Grant>> {
        self.hub_grant(user, space, integration).await
    }
    async fn grant_by_id(&self, id: GrantId) -> StoreResult<Option<Grant>> {
        self.hub_grant_by_id(id).await
    }
    async fn grants_of_user(&self, user: UserId) -> StoreResult<Vec<Grant>> {
        self.hub_grants_of_user(user).await
    }
    async fn put_grant(&self, grant: &Grant) -> StoreResult<()> {
        self.hub_put_grant(grant).await
    }
    async fn delete_grant(&self, id: GrantId) -> StoreResult<Option<Grant>> {
        self.hub_delete_grant(id).await
    }
    async fn touch_grant(&self, id: GrantId, now: Millis) -> StoreResult<()> {
        self.hub_touch_grant(id, now).await
    }
    async fn space_hub(&self, space: SpaceId) -> StoreResult<SpaceHub> {
        self.hub_space(space).await
    }
    async fn set_self_access(&self, space: SpaceId, on: bool, now: Millis) -> StoreResult<()> {
        self.hub_set_self_access(space, on, now).await
    }
    async fn update_title_settings_and_self_access(
        &self,
        space: &Space,
        self_access: Option<bool>,
    ) -> StoreResult<Space> {
        self.hub_update_title_settings_and_self_access(space, self_access)
            .await
    }
    async fn set_approved(
        &self,
        space: SpaceId,
        approved: &Approved,
        now: Millis,
    ) -> StoreResult<()> {
        self.hub_set_approved(space, approved, now).await
    }

    async fn list_all_secrets(&self) -> StoreResult<Vec<Secret>> {
        self.fetch_list(
            sql("SELECT * FROM secrets ORDER BY space_id, name"),
            secret_from,
        )
        .await
    }

    async fn reseal_secret(
        &self,
        space: SpaceId,
        name: &str,
        old_key_id: &str,
        key_id: &str,
        ciphertext: &[u8],
    ) -> StoreResult<bool> {
        with_retry!(self, "reseal_secret", |tx| {
            let changed = tx
                .execute(
                    sql("UPDATE secrets SET key_id = $1, ciphertext = $2
                         WHERE space_id = $3 AND name = $4 AND key_id = $5")
                    .bind(key_id)
                    .bind(ciphertext)
                    .bind(space.to_string())
                    .bind(name)
                    .bind(old_key_id),
                )
                .await?;
            Ok(End::Commit(changed == 1))
        })
    }

    async fn reseal_integration_secret(
        &self,
        id: IntegrationId,
        old_key_id: &str,
        key_id: &str,
        ciphertext: &[u8],
    ) -> StoreResult<bool> {
        with_retry!(self, "reseal_integration_secret", |tx| {
            let changed = tx
                .execute(
                    sql("UPDATE integrations SET client_secret_key_id = $1,
                            client_secret_ciphertext = $2
                         WHERE id = $3 AND client_secret_key_id = $4")
                    .bind(key_id)
                    .bind(ciphertext)
                    .bind(id.to_string())
                    .bind(old_key_id),
                )
                .await?;
            Ok(End::Commit(changed == 1))
        })
    }

    async fn reseal_connection(
        &self,
        id: ConnectionId,
        generation: i64,
        tokens: &SealedTokens,
    ) -> StoreResult<bool> {
        with_retry!(self, "reseal_connection", |tx| {
            let changed = tx
                .execute(
                    sql("UPDATE connections SET key_id = $1, access_ciphertext = $2,
                            refresh_ciphertext = $3
                         WHERE id = $4 AND generation = $5")
                    .bind(&tokens.key_id)
                    .bind(&tokens.access_ciphertext)
                    .bind(&tokens.refresh_ciphertext)
                    .bind(id.to_string())
                    .bind(generation),
                )
                .await?;
            Ok(End::Commit(changed == 1))
        })
    }
}
