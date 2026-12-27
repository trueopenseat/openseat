//! `integrations`, `connections` and `sources`, and the source columns of
//! `deployments` (stage 2b).

use super::{
    SqliteStore, execute, fetch_list, fetch_opt, get, json, map_error, parsed, unmatched, word,
};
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
use sqlx::sqlite::SqliteRow;

fn to_json<T: serde::Serialize>(value: &T) -> String {
    serde_json::to_string(value).expect("plain values serialise to JSON")
}

/// Raises the number of every space that has the integration attached, in
/// the caller's transaction: an integration changed (stage 5, piece
/// 5.2c2).
async fn raise_attached(conn: &mut sqlx::SqliteConnection, integration: &str) -> StoreResult<()> {
    let spaces = fetch_list(
        sqlx::query(
            "SELECT space_id FROM space_integrations WHERE integration_id = ? ORDER BY space_id",
        )
        .bind(integration.to_owned()),
        &mut *conn,
        |row| get::<String>(row, "space_id"),
    )
    .await?;
    for space in &spaces {
        super::placement::raise_in(conn, space).await?;
    }
    Ok(())
}

fn integration_from(row: &SqliteRow) -> StoreResult<Integration> {
    let endpoints: Option<String> = get(row, "endpoints")?;
    let endpoints = match endpoints {
        Some(text) => {
            Some(serde_json::from_str(&text).map_err(|_| super::corrupt("endpoints", &text))?)
        }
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

fn connection_from(row: &SqliteRow) -> StoreResult<Connection> {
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

fn source_from(row: &SqliteRow) -> StoreResult<Source> {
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
                Some(text) => Some(
                    FollowStop::parse(&text)
                        .ok_or_else(|| super::corrupt("stopped_reason", &text))?,
                ),
                None => None,
            }
        },
        poll_requested_at: get(row, "poll_requested_at")?,
        early_polled_at: get(row, "early_polled_at")?,
    })
}

pub(super) fn deployment_source_from(row: &SqliteRow) -> StoreResult<Option<DeploymentSource>> {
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

fn secret_from(row: &SqliteRow) -> StoreResult<Secret> {
    Ok(Secret {
        created_at: get(row, "created_at")?,
        updated_at: get(row, "updated_at")?,
        revision: get(row, "revision")?,
        space_id: parsed(row, "space_id")?,
        name: get(row, "name")?,
        key_id: get(row, "key_id")?,
        ciphertext: get(row, "ciphertext")?,
    })
}

impl SqliteStore {
    async fn connection_on<'c, E>(&self, on: E, id: ConnectionId) -> StoreResult<Option<Connection>>
    where
        E: sqlx::Executor<'c, Database = sqlx::Sqlite>,
    {
        fetch_opt(
            sqlx::query("SELECT * FROM connections WHERE id = ?").bind(id.to_string()),
            on,
            connection_from,
        )
        .await
    }
}

impl IntegrationRepo for SqliteStore {
    async fn insert_integration(&self, i: &Integration) -> StoreResult<()> {
        let endpoints = i.endpoints.as_ref().map(to_json);
        execute(
            sqlx::query(
                "INSERT INTO integrations (id, created_at, updated_at, revision, name,
                    display_name, template, kind, base_url, endpoints, client_id,
                    client_secret_key_id, client_secret_ciphertext, scopes)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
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
            .bind(endpoints)
            .bind(&i.client_id)
            .bind(&i.client_secret_key_id)
            .bind(&i.client_secret_ciphertext)
            .bind(to_json(&i.scopes)),
            &self.writer,
        )
        .await?;
        Ok(())
    }

    async fn integration(&self, id: IntegrationId) -> StoreResult<Option<Integration>> {
        fetch_opt(
            sqlx::query("SELECT * FROM integrations WHERE id = ?").bind(id.to_string()),
            &self.readers,
            integration_from,
        )
        .await
    }

    async fn integration_by_name(&self, name: &str) -> StoreResult<Option<Integration>> {
        fetch_opt(
            sqlx::query("SELECT * FROM integrations WHERE name = ?").bind(name),
            &self.readers,
            integration_from,
        )
        .await
    }

    async fn list_integrations(&self) -> StoreResult<Vec<Integration>> {
        fetch_list(
            sqlx::query("SELECT * FROM integrations ORDER BY name"),
            &self.readers,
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
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        let changed = execute(
            sqlx::query(
                "UPDATE integrations SET updated_at = ?, revision = revision + 1,
                    display_name = ?, client_secret_key_id = ?, client_secret_ciphertext = ?,
                    scopes = ?
                 WHERE id = ? AND revision = ?",
            )
            .bind(now)
            .bind(&i.display_name)
            .bind(&i.client_secret_key_id)
            .bind(&i.client_secret_ciphertext)
            .bind(to_json(&i.scopes))
            .bind(i.id.to_string())
            .bind(i.revision),
            &mut *tx,
        )
        .await?;
        let stored = fetch_opt(
            sqlx::query("SELECT * FROM integrations WHERE id = ?").bind(i.id.to_string()),
            &mut *tx,
            integration_from,
        )
        .await?;
        if changed == 0 {
            return Err(unmatched(stored));
        }
        if scopes_changed {
            execute(
                sqlx::query(
                    "UPDATE connections SET state = 'reconnect_needed', updated_at = ?,
                        revision = revision + 1, generation = generation + 1
                     WHERE integration_id = ?",
                )
                .bind(now)
                .bind(i.id.to_string()),
                &mut *tx,
            )
            .await?;
        }
        raise_attached(&mut tx, &i.id.to_string()).await?;
        tx.commit().await.map_err(map_error)?;
        stored.ok_or(StoreError::NotFound)
    }

    async fn delete_integration(&self, id: IntegrationId) -> StoreResult<Vec<Connection>> {
        let id = id.to_string();
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        // The spaces that have it attached now, before they are detached
        // below: their numbers move with the write.
        raise_attached(&mut tx, &id).await?;
        let connections = fetch_list(
            sqlx::query("SELECT * FROM connections WHERE integration_id = ?").bind(&id),
            &mut *tx,
            connection_from,
        )
        .await?;
        for sql in [
            "DELETE FROM grants WHERE integration_id = ?",
            "DELETE FROM space_integrations WHERE integration_id = ?",
            "DELETE FROM sources WHERE integration_id = ?",
            "DELETE FROM connections WHERE integration_id = ?",
            "DELETE FROM integrations WHERE id = ?",
        ] {
            execute(sqlx::query(sql).bind(&id), &mut *tx).await?;
        }
        tx.commit().await.map_err(map_error)?;
        Ok(connections)
    }

    async fn count_connections(&self, integration: IntegrationId) -> StoreResult<u64> {
        let n: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM connections WHERE integration_id = ?")
                .bind(integration.to_string())
                .fetch_one(&self.readers)
                .await
                .map_err(map_error)?;
        Ok(u64::try_from(n).unwrap_or(0))
    }

    async fn connection(
        &self,
        user: UserId,
        integration: IntegrationId,
    ) -> StoreResult<Option<Connection>> {
        fetch_opt(
            sqlx::query("SELECT * FROM connections WHERE user_id = ? AND integration_id = ?")
                .bind(user.to_string())
                .bind(integration.to_string()),
            &self.readers,
            connection_from,
        )
        .await
    }

    async fn connection_by_id(&self, id: ConnectionId) -> StoreResult<Option<Connection>> {
        self.connection_on(&self.readers, id).await
    }

    async fn list_connections_of_user(&self, user: UserId) -> StoreResult<Vec<Connection>> {
        fetch_list(
            sqlx::query("SELECT * FROM connections WHERE user_id = ? ORDER BY created_at, id")
                .bind(user.to_string()),
            &self.readers,
            connection_from,
        )
        .await
    }

    async fn list_connections(&self) -> StoreResult<Vec<Connection>> {
        fetch_list(
            sqlx::query("SELECT * FROM connections ORDER BY id"),
            &self.readers,
            connection_from,
        )
        .await
    }

    async fn put_connection(&self, c: &Connection) -> StoreResult<Connection> {
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        let existing = fetch_opt(
            sqlx::query("SELECT * FROM connections WHERE user_id = ? AND integration_id = ?")
                .bind(c.user_id.to_string())
                .bind(c.integration_id.to_string()),
            &mut *tx,
            connection_from,
        )
        .await?;
        match existing {
            Some(stored) if stored.id != c.id => return Err(StoreError::Conflict),
            Some(_) => {
                execute(
                    sqlx::query(
                        "UPDATE connections SET updated_at = ?, revision = revision + 1,
                            account_id = ?, account_name = ?, key_id = ?, access_ciphertext = ?,
                            refresh_ciphertext = ?, access_expires_at = ?, granted_scopes = ?,
                            state = ?, generation = generation + 1, connected_at = ?
                         WHERE id = ?",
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
                    &mut *tx,
                )
                .await?;
            }
            None => {
                execute(
                    sqlx::query(
                        "INSERT INTO connections (id, created_at, updated_at, revision, user_id,
                            integration_id, account_id, account_name, key_id, access_ciphertext,
                            refresh_ciphertext, access_expires_at, granted_scopes, state,
                            generation, connected_at)
                         VALUES (?, ?, ?, 1, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 1, ?)",
                    )
                    .bind(c.id.to_string())
                    .bind(c.created_at)
                    .bind(c.updated_at)
                    .bind(c.user_id.to_string())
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
                    &mut *tx,
                )
                .await?;
            }
        }
        let stored = self.connection_on(&mut *tx, c.id).await?;
        tx.commit().await.map_err(map_error)?;
        stored.ok_or(StoreError::NotFound)
    }

    async fn replace_connection_tokens(
        &self,
        id: ConnectionId,
        generation: i64,
        tokens: &SealedTokens,
        now: Millis,
    ) -> StoreResult<bool> {
        let changed = execute(
            sqlx::query(
                "UPDATE connections SET updated_at = ?, revision = revision + 1, key_id = ?,
                    access_ciphertext = ?, refresh_ciphertext = ?, access_expires_at = ?,
                    generation = generation + 1
                 WHERE id = ? AND generation = ? AND state = 'ok'",
            )
            .bind(now)
            .bind(&tokens.key_id)
            .bind(&tokens.access_ciphertext)
            .bind(&tokens.refresh_ciphertext)
            .bind(tokens.access_expires_at)
            .bind(id.to_string())
            .bind(generation),
            &self.writer,
        )
        .await?;
        Ok(changed == 1)
    }

    async fn set_connection_state(
        &self,
        id: ConnectionId,
        generation: i64,
        state: ConnectionState,
        now: Millis,
    ) -> StoreResult<bool> {
        let changed = execute(
            sqlx::query(
                "UPDATE connections SET updated_at = ?, revision = revision + 1, state = ?
                 WHERE id = ? AND generation = ?",
            )
            .bind(now)
            .bind(state.as_str())
            .bind(id.to_string())
            .bind(generation),
            &self.writer,
        )
        .await?;
        Ok(changed == 1)
    }

    async fn delete_connection(
        &self,
        user: UserId,
        integration: IntegrationId,
    ) -> StoreResult<Option<Connection>> {
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        let stored = fetch_opt(
            sqlx::query("SELECT * FROM connections WHERE user_id = ? AND integration_id = ?")
                .bind(user.to_string())
                .bind(integration.to_string()),
            &mut *tx,
            connection_from,
        )
        .await?;
        if let Some(stored) = &stored {
            // The user's grants for the integration go with the
            // connection (B10).
            execute(
                sqlx::query("DELETE FROM grants WHERE user_id = ? AND integration_id = ?")
                    .bind(user.to_string())
                    .bind(integration.to_string()),
                &mut *tx,
            )
            .await?;
            execute(
                sqlx::query("DELETE FROM connections WHERE id = ?").bind(stored.id.to_string()),
                &mut *tx,
            )
            .await?;
        }
        tx.commit().await.map_err(map_error)?;
        Ok(stored)
    }

    async fn source(&self, space: SpaceId) -> StoreResult<Option<Source>> {
        fetch_opt(
            sqlx::query("SELECT * FROM sources WHERE space_id = ?").bind(space.to_string()),
            &self.readers,
            source_from,
        )
        .await
    }

    async fn put_source(&self, s: &Source) -> StoreResult<Source> {
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        super::spaces::refuse_elsewhere(&mut tx, &s.space_id.to_string()).await?;
        if s.follow {
            let owner = fetch_opt(
                sqlx::query(
                    "SELECT 1 FROM space_integrations WHERE space_id = ? AND attached_as = ?",
                )
                .bind(s.space_id.to_string())
                .bind(AttachedAs::Owner.as_str()),
                &mut *tx,
                |_| Ok(()),
            )
            .await?;
            if owner.is_some() {
                return Err(StoreError::Conflict);
            }
        }
        execute(
            sqlx::query(
                "INSERT INTO sources (space_id, created_at, updated_at, revision, integration_id,
                    repository, ref, path, set_by, set_at, follow, tried_commit, tries,
                    tried_given_up, stopped_reason)
                 VALUES (?, ?, ?, 1, ?, ?, ?, ?, ?, ?, ?, NULL, 0, 0, NULL)
                 ON CONFLICT (space_id) DO UPDATE SET updated_at = excluded.updated_at,
                    revision = sources.revision + 1, integration_id = excluded.integration_id,
                    repository = excluded.repository, ref = excluded.ref, path = excluded.path,
                    set_by = excluded.set_by, set_at = excluded.set_at,
                    follow = excluded.follow, tried_commit = NULL, tries = 0,
                    tried_given_up = 0, stopped_reason = NULL",
            )
            .bind(s.space_id.to_string())
            .bind(s.created_at)
            .bind(s.updated_at)
            .bind(s.integration_id.to_string())
            .bind(&s.repository)
            .bind(&s.git_ref)
            .bind(&s.path)
            .bind(s.set_by.to_string())
            .bind(s.set_at)
            .bind(s.follow),
            &mut *tx,
        )
        .await?;
        let stored = fetch_opt(
            sqlx::query("SELECT * FROM sources WHERE space_id = ?").bind(s.space_id.to_string()),
            &mut *tx,
            source_from,
        )
        .await?;
        tx.commit().await.map_err(map_error)?;
        stored.ok_or(StoreError::NotFound)
    }

    async fn followed_sources(&self) -> StoreResult<Vec<Source>> {
        fetch_list(
            sqlx::query("SELECT * FROM sources WHERE follow = 1 ORDER BY space_id"),
            &self.readers,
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
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        let changed = execute(
            sqlx::query(
                "UPDATE sources SET
                    tries = CASE WHEN tried_commit = ?1 THEN tries + 1 ELSE 1 END,
                    tried_given_up = CASE WHEN tried_commit = ?1 THEN tried_given_up ELSE 0 END,
                    tried_commit = ?1, updated_at = ?2, revision = revision + 1
                 WHERE space_id = ?3 AND revision = ?4 AND follow = 1",
            )
            .bind(commit)
            .bind(now)
            .bind(space.to_string())
            .bind(revision),
            &mut *tx,
        )
        .await?;
        let stored = if changed == 0 {
            None
        } else {
            fetch_opt(
                sqlx::query("SELECT * FROM sources WHERE space_id = ?").bind(space.to_string()),
                &mut *tx,
                source_from,
            )
            .await?
        };
        tx.commit().await.map_err(map_error)?;
        Ok(stored)
    }

    async fn undo_followed_try(
        &self,
        space: SpaceId,
        tried: &Source,
        before: &Source,
        now: Millis,
    ) -> StoreResult<bool> {
        let changed = execute(
            sqlx::query(
                "UPDATE sources SET
                    tried_commit = CASE WHEN tries = ?1 THEN ?2 ELSE tried_commit END,
                    tried_given_up = CASE WHEN tries = ?1 THEN ?3 ELSE 0 END,
                    tries = CASE WHEN tries = ?1 THEN ?4 ELSE tries - 1 END,
                    updated_at = ?5, revision = revision + 1
                 WHERE space_id = ?6 AND tried_commit = ?7 AND tries >= ?1
                    AND tried_given_up = 0",
            )
            .bind(tried.tries)
            .bind(before.tried_commit.as_deref())
            .bind(before.tried_given_up)
            .bind(before.tries)
            .bind(now)
            .bind(space.to_string())
            .bind(tried.tried_commit.as_deref()),
            &self.writer,
        )
        .await?;
        Ok(changed > 0)
    }

    async fn note_tried_commit(
        &self,
        space: SpaceId,
        commit: &str,
        now: Millis,
    ) -> StoreResult<()> {
        execute(
            sqlx::query(
                "UPDATE sources SET
                    tries = CASE WHEN tried_commit = ?1 THEN tries + 1 ELSE 1 END,
                    tried_given_up = CASE WHEN tried_commit = ?1 THEN tried_given_up ELSE 0 END,
                    tried_commit = ?1, updated_at = ?2, revision = revision + 1
                 WHERE space_id = ?3",
            )
            .bind(commit)
            .bind(now)
            .bind(space.to_string()),
            &self.writer,
        )
        .await?;
        Ok(())
    }

    async fn give_up_tried_commit(
        &self,
        space: SpaceId,
        commit: &str,
        now: Millis,
    ) -> StoreResult<bool> {
        let changed = execute(
            sqlx::query(
                "UPDATE sources SET tried_given_up = 1, updated_at = ?, revision = revision + 1
                 WHERE space_id = ? AND tried_commit = ? AND tried_given_up = 0",
            )
            .bind(now)
            .bind(space.to_string())
            .bind(commit),
            &self.writer,
        )
        .await?;
        Ok(changed > 0)
    }

    async fn stop_following(
        &self,
        space: SpaceId,
        revision: Option<i64>,
        reason: FollowStop,
        now: Millis,
    ) -> StoreResult<Option<Source>> {
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        let changed = execute(
            sqlx::query(
                "UPDATE sources SET follow = 0, stopped_reason = ?, updated_at = ?,
                    revision = revision + 1
                 WHERE space_id = ? AND follow = 1 AND (? IS NULL OR revision = ?)",
            )
            .bind(reason.as_str())
            .bind(now)
            .bind(space.to_string())
            .bind(revision)
            .bind(revision),
            &mut *tx,
        )
        .await?;
        let stored = if changed == 0 {
            None
        } else {
            fetch_opt(
                sqlx::query("SELECT * FROM sources WHERE space_id = ?").bind(space.to_string()),
                &mut *tx,
                source_from,
            )
            .await?
        };
        tx.commit().await.map_err(map_error)?;
        Ok(stored)
    }

    async fn record_sign_in(&self, user: UserId, at: Millis) -> StoreResult<()> {
        execute(
            sqlx::query(
                "UPDATE users SET last_signin_at = ?
                 WHERE id = ? AND (last_signin_at IS NULL OR last_signin_at < ?)",
            )
            .bind(at)
            .bind(user.to_string())
            .bind(at),
            &self.writer,
        )
        .await?;
        Ok(())
    }

    async fn last_sign_in(&self, user: UserId) -> StoreResult<Option<Millis>> {
        let found = fetch_opt(
            sqlx::query("SELECT last_signin_at FROM users WHERE id = ?").bind(user.to_string()),
            &self.readers,
            |row| get::<Option<Millis>>(row, "last_signin_at"),
        )
        .await?;
        Ok(found.flatten())
    }

    async fn delete_source(&self, space: SpaceId) -> StoreResult<bool> {
        self.refuse_elsewhere(space).await?;
        let changed = execute(
            sqlx::query("DELETE FROM sources WHERE space_id = ?").bind(space.to_string()),
            &self.writer,
        )
        .await?;
        Ok(changed > 0)
    }

    async fn set_deployment_source(
        &self,
        deployment: DeploymentId,
        source: &DeploymentSource,
    ) -> StoreResult<()> {
        let changed = execute(
            sqlx::query(
                "UPDATE deployments SET source_repository = ?, source_ref = ?, source_commit = ?
                 WHERE id = ?",
            )
            .bind(&source.repository)
            .bind(&source.git_ref)
            .bind(&source.commit)
            .bind(deployment.to_string()),
            &self.writer,
        )
        .await?;
        if changed == 0 {
            return Err(StoreError::NotFound);
        }
        Ok(())
    }

    async fn deployment_source(
        &self,
        deployment: DeploymentId,
    ) -> StoreResult<Option<DeploymentSource>> {
        let found = fetch_opt(
            sqlx::query(
                "SELECT source_repository, source_ref, source_commit FROM deployments
                 WHERE id = ?",
            )
            .bind(deployment.to_string()),
            &self.readers,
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
        let found = fetch_opt(
            sqlx::query(
                "SELECT trigger FROM deployments WHERE version_id = ? ORDER BY created_at LIMIT 1",
            )
            .bind(version.to_string()),
            &self.readers,
            |row| super::word(row, "trigger", DeploymentTrigger::parse),
        )
        .await?;
        Ok(found.unwrap_or_default())
    }

    async fn version_source(&self, version: VersionId) -> StoreResult<Option<DeploymentSource>> {
        let found = fetch_opt(
            sqlx::query(
                "SELECT source_repository, source_ref, source_commit FROM deployments
                 WHERE version_id = ? ORDER BY created_at LIMIT 1",
            )
            .bind(version.to_string()),
            &self.readers,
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
        fetch_list(
            sqlx::query("SELECT * FROM secrets ORDER BY space_id, name"),
            &self.readers,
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
        let changed = execute(
            sqlx::query(
                "UPDATE secrets SET key_id = ?, ciphertext = ?
                 WHERE space_id = ? AND name = ? AND key_id = ?",
            )
            .bind(key_id)
            .bind(ciphertext)
            .bind(space.to_string())
            .bind(name)
            .bind(old_key_id),
            &self.writer,
        )
        .await?;
        Ok(changed == 1)
    }

    async fn reseal_integration_secret(
        &self,
        id: IntegrationId,
        old_key_id: &str,
        key_id: &str,
        ciphertext: &[u8],
    ) -> StoreResult<bool> {
        let changed = execute(
            sqlx::query(
                "UPDATE integrations SET client_secret_key_id = ?, client_secret_ciphertext = ?
                 WHERE id = ? AND client_secret_key_id = ?",
            )
            .bind(key_id)
            .bind(ciphertext)
            .bind(id.to_string())
            .bind(old_key_id),
            &self.writer,
        )
        .await?;
        Ok(changed == 1)
    }

    async fn reseal_connection(
        &self,
        id: ConnectionId,
        generation: i64,
        tokens: &SealedTokens,
    ) -> StoreResult<bool> {
        let changed = execute(
            sqlx::query(
                "UPDATE connections SET key_id = ?, access_ciphertext = ?, refresh_ciphertext = ?
                 WHERE id = ? AND generation = ?",
            )
            .bind(&tokens.key_id)
            .bind(&tokens.access_ciphertext)
            .bind(&tokens.refresh_ciphertext)
            .bind(id.to_string())
            .bind(generation),
            &self.writer,
        )
        .await?;
        Ok(changed == 1)
    }
}
