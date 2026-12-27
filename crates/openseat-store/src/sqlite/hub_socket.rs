//! `space_integrations`, `grants` and `space_hub` (stage 2b, milestone
//! 2b.3). They are part of [`IntegrationRepo`]; this file holds their
//! statements.

use super::{
    SqliteStore, execute, fetch_list, fetch_opt, get, json, map_error, parsed, parsed_opt,
};
use crate::model::{Approved, Attachment, Grant, Millis, Owner, Space, SpaceHub};
use crate::repo::{StoreError, StoreResult};
use openseat_types::api::hub_socket::AttachedAs;
use openseat_types::id::{GrantId, IntegrationId, SpaceId, UserId};
use sqlx::sqlite::SqliteRow;

fn attachment_from(row: &SqliteRow) -> StoreResult<Attachment> {
    Ok(Attachment {
        space_id: parsed(row, "space_id")?,
        integration_id: parsed(row, "integration_id")?,
        attached_as: super::word(row, "attached_as", AttachedAs::parse)?,
        attached_by: parsed(row, "attached_by")?,
        attached_at: get(row, "attached_at")?,
    })
}

fn grant_from(row: &SqliteRow) -> StoreResult<Grant> {
    Ok(Grant {
        id: parsed(row, "id")?,
        created_at: get(row, "created_at")?,
        updated_at: get(row, "updated_at")?,
        revision: get(row, "revision")?,
        user_id: parsed(row, "user_id")?,
        space_id: parsed(row, "space_id")?,
        integration_id: parsed(row, "integration_id")?,
        account_id: get(row, "account_id")?,
        granted_scopes: json(row, "granted_scopes")?,
        owner: super::recorded_owner(row)?,
        control_revision: get(row, "control_revision")?,
        granted_at: get(row, "granted_at")?,
        last_used_at: get(row, "last_used_at")?,
    })
}

fn space_hub_from(row: &SqliteRow) -> StoreResult<SpaceHub> {
    let self_access: i64 = get(row, "self_access")?;
    Ok(SpaceHub {
        self_access: self_access != 0,
        approved: Approved {
            version_id: parsed_opt(row, "approved_version_id")?,
            settings: get(row, "approved_settings")?,
            secrets_revision: get(row, "approved_secrets_revision")?,
            by: parsed_opt(row, "approved_by")?,
            version_at: get(row, "approved_version_at")?,
            settings_at: get(row, "approved_settings_at")?,
            secrets_at: get(row, "approved_secrets_at")?,
            backend: get(row, "approved_backend")?,
        },
    })
}

/// The approval of a space's owner ends with its ownership.
pub(super) async fn end_approval(
    conn: &mut sqlx::SqliteConnection,
    space: &str,
) -> StoreResult<()> {
    execute(
        sqlx::query(
            "UPDATE space_hub SET approved_version_id = NULL, approved_settings = NULL,
            approved_secrets_revision = NULL, approved_by = NULL, approved_version_at = NULL,
            approved_settings_at = NULL, approved_secrets_at = NULL, approved_backend = NULL,
            revision = revision + 1
         WHERE space_id = ?",
        )
        .bind(space.to_owned()),
        &mut *conn,
    )
    .await?;
    Ok(())
}

/// The access of a space to its own state ends when it moves: the new owner
/// has not given it, and what the space starts would count as theirs.
pub(super) async fn end_self_access(
    conn: &mut sqlx::SqliteConnection,
    space: &str,
) -> StoreResult<()> {
    execute(
        sqlx::query("UPDATE space_hub SET self_access = 0 WHERE space_id = ?")
            .bind(space.to_owned()),
        &mut *conn,
    )
    .await?;
    Ok(())
}

impl SqliteStore {
    pub(super) async fn hub_attachments(&self, space: SpaceId) -> StoreResult<Vec<Attachment>> {
        fetch_list(
            sqlx::query("SELECT * FROM space_integrations WHERE space_id = ? ORDER BY attached_at")
                .bind(space.to_string()),
            &self.readers,
            attachment_from,
        )
        .await
    }

    pub(super) async fn hub_attachment(
        &self,
        space: SpaceId,
        integration: IntegrationId,
    ) -> StoreResult<Option<Attachment>> {
        fetch_opt(
            sqlx::query(
                "SELECT * FROM space_integrations WHERE space_id = ? AND integration_id = ?",
            )
            .bind(space.to_string())
            .bind(integration.to_string()),
            &self.readers,
            attachment_from,
        )
        .await
    }

    pub(super) async fn hub_put_attachment(&self, a: &Attachment, owner: Owner) -> StoreResult<()> {
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        super::spaces::refuse_elsewhere(&mut tx, &a.space_id.to_string()).await?;
        super::spaces::refuse_another_owner(&mut tx, &a.space_id.to_string(), owner).await?;
        if a.attached_as == AttachedAs::Owner {
            super::spaces::refuse_of_a_galaxy(&mut tx, &a.space_id.to_string()).await?;
            // Following and the owner's token do not go together (C14).
            let followed = fetch_opt(
                sqlx::query("SELECT 1 FROM sources WHERE space_id = ? AND follow = 1")
                    .bind(a.space_id.to_string()),
                &mut *tx,
                |_| Ok(()),
            )
            .await?;
            if followed.is_some() {
                return Err(StoreError::Conflict);
            }
        }
        let before = fetch_opt(
            sqlx::query(
                "SELECT * FROM space_integrations WHERE space_id = ? AND integration_id = ?",
            )
            .bind(a.space_id.to_string())
            .bind(a.integration_id.to_string()),
            &mut *tx,
            attachment_from,
        )
        .await?;
        if before.is_some_and(|b| b.attached_as != a.attached_as) {
            execute(
                sqlx::query("DELETE FROM grants WHERE space_id = ? AND integration_id = ?")
                    .bind(a.space_id.to_string())
                    .bind(a.integration_id.to_string()),
                &mut *tx,
            )
            .await?;
        }
        execute(
            sqlx::query(
                "INSERT INTO space_integrations (space_id, integration_id, attached_as,
                    attached_by, attached_at)
                 VALUES (?, ?, ?, ?, ?)
                 ON CONFLICT (space_id, integration_id) DO UPDATE SET
                    attached_as = excluded.attached_as, attached_by = excluded.attached_by,
                    attached_at = excluded.attached_at",
            )
            .bind(a.space_id.to_string())
            .bind(a.integration_id.to_string())
            .bind(a.attached_as.as_str())
            .bind(a.attached_by.to_string())
            .bind(a.attached_at),
            &mut *tx,
        )
        .await?;
        // An attachment changed (stage 5, piece 5.2c2).
        super::placement::raise_in(&mut tx, &a.space_id.to_string()).await?;
        tx.commit().await.map_err(map_error)
    }

    pub(super) async fn hub_delete_attachment(
        &self,
        space: SpaceId,
        integration: IntegrationId,
        owner: Owner,
    ) -> StoreResult<bool> {
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        super::spaces::refuse_elsewhere(&mut tx, &space.to_string()).await?;
        super::spaces::refuse_another_owner(&mut tx, &space.to_string(), owner).await?;
        execute(
            sqlx::query("DELETE FROM grants WHERE space_id = ? AND integration_id = ?")
                .bind(space.to_string())
                .bind(integration.to_string()),
            &mut *tx,
        )
        .await?;
        let removed = execute(
            sqlx::query("DELETE FROM space_integrations WHERE space_id = ? AND integration_id = ?")
                .bind(space.to_string())
                .bind(integration.to_string()),
            &mut *tx,
        )
        .await?;
        if removed > 0 {
            // An attachment changed (stage 5, piece 5.2c2).
            super::placement::raise_in(&mut tx, &space.to_string()).await?;
        }
        tx.commit().await.map_err(map_error)?;
        Ok(removed > 0)
    }

    pub(super) async fn hub_owner_changed(&self, space: SpaceId) -> StoreResult<()> {
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        super::spaces::refuse_elsewhere(&mut tx, &space.to_string()).await?;
        execute(
            sqlx::query("DELETE FROM grants WHERE space_id = ?").bind(space.to_string()),
            &mut *tx,
        )
        .await?;
        let removed = execute(
            sqlx::query(
                "DELETE FROM space_integrations WHERE space_id = ? AND attached_as = 'owner'",
            )
            .bind(space.to_string()),
            &mut *tx,
        )
        .await?;
        end_approval(&mut tx, &space.to_string()).await?;
        if removed > 0 {
            // The owner's attachments are gone: an attachment changed
            // (stage 5, piece 5.2c2).
            super::placement::raise_in(&mut tx, &space.to_string()).await?;
        }
        tx.commit().await.map_err(map_error)
    }

    pub(super) async fn hub_grant(
        &self,
        user: UserId,
        space: SpaceId,
        integration: IntegrationId,
    ) -> StoreResult<Option<Grant>> {
        fetch_opt(
            sqlx::query(
                "SELECT * FROM grants WHERE user_id = ? AND space_id = ? AND integration_id = ?",
            )
            .bind(user.to_string())
            .bind(space.to_string())
            .bind(integration.to_string()),
            &self.readers,
            grant_from,
        )
        .await
    }

    pub(super) async fn hub_grant_by_id(&self, id: GrantId) -> StoreResult<Option<Grant>> {
        fetch_opt(
            sqlx::query("SELECT * FROM grants WHERE id = ?").bind(id.to_string()),
            &self.readers,
            grant_from,
        )
        .await
    }

    pub(super) async fn hub_grants_of_user(&self, user: UserId) -> StoreResult<Vec<Grant>> {
        fetch_list(
            sqlx::query("SELECT * FROM grants WHERE user_id = ? ORDER BY granted_at, id")
                .bind(user.to_string()),
            &self.readers,
            grant_from,
        )
        .await
    }

    pub(super) async fn hub_put_grant(&self, g: &Grant) -> StoreResult<()> {
        g.refuse_misplaced_control()?;
        let (owner, galaxy) = g.owner.columns()?;
        let (owner_kind, owner_id) = g.owner.recorded()?;
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        super::spaces::refuse_elsewhere(&mut tx, &g.space_id.to_string()).await?;
        // What the viewer agreed to must still hold, in the same
        // transaction: a detach, a disconnect or another account that
        // came in between leaves no grant behind (B10), and neither does a
        // change of who controls the galaxy (GX-62).
        let holds: Option<i64> = sqlx::query_scalar(
            "SELECT 1 FROM space_integrations si
             JOIN spaces s ON s.id = si.space_id
             JOIN connections c ON c.integration_id = si.integration_id
             WHERE si.space_id = ? AND si.integration_id = ? AND si.attached_as = 'viewer'
               AND c.user_id = ? AND c.state = 'ok'
               AND c.account_id = ? AND c.granted_scopes = ?
               AND (s.owner_id = ?
                    OR EXISTS (SELECT 1 FROM galaxies g
                        WHERE g.id = s.galaxy_id AND g.id = ? AND g.control_revision = ?))",
        )
        .bind(g.space_id.to_string())
        .bind(g.integration_id.to_string())
        .bind(g.user_id.to_string())
        .bind(&g.account_id)
        .bind(serde_json::to_string(&g.granted_scopes).expect("texts serialise"))
        .bind(owner)
        .bind(galaxy)
        .bind(g.control_revision)
        .fetch_optional(&mut *tx)
        .await
        .map_err(map_error)?;
        if holds.is_none() {
            return Err(StoreError::Conflict);
        }
        execute(
            sqlx::query(
                "DELETE FROM grants WHERE user_id = ? AND space_id = ? AND integration_id = ?",
            )
            .bind(g.user_id.to_string())
            .bind(g.space_id.to_string())
            .bind(g.integration_id.to_string()),
            &mut *tx,
        )
        .await?;
        execute(
            sqlx::query(
                "INSERT INTO grants (id, created_at, updated_at, revision, user_id, space_id,
                    integration_id, account_id, granted_scopes, owner_kind, owner_id,
                    control_revision, granted_at, last_used_at)
                 VALUES (?, ?, ?, 1, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(g.id.to_string())
            .bind(g.created_at)
            .bind(g.updated_at)
            .bind(g.user_id.to_string())
            .bind(g.space_id.to_string())
            .bind(g.integration_id.to_string())
            .bind(&g.account_id)
            .bind(serde_json::to_string(&g.granted_scopes).expect("texts serialise"))
            .bind(owner_kind)
            .bind(owner_id)
            .bind(g.control_revision)
            .bind(g.granted_at)
            .bind(g.last_used_at),
            &mut *tx,
        )
        .await?;
        tx.commit().await.map_err(map_error)
    }

    pub(super) async fn hub_delete_grant(&self, id: GrantId) -> StoreResult<Option<Grant>> {
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        let stored = fetch_opt(
            sqlx::query("SELECT * FROM grants WHERE id = ?").bind(id.to_string()),
            &mut *tx,
            grant_from,
        )
        .await?;
        execute(
            sqlx::query("DELETE FROM grants WHERE id = ?").bind(id.to_string()),
            &mut *tx,
        )
        .await?;
        tx.commit().await.map_err(map_error)?;
        Ok(stored)
    }

    pub(super) async fn hub_touch_grant(&self, id: GrantId, now: Millis) -> StoreResult<()> {
        execute(
            sqlx::query("UPDATE grants SET last_used_at = ? WHERE id = ?")
                .bind(now)
                .bind(id.to_string()),
            &self.writer,
        )
        .await?;
        Ok(())
    }

    pub(super) async fn hub_space(&self, space: SpaceId) -> StoreResult<SpaceHub> {
        Ok(fetch_opt(
            sqlx::query("SELECT * FROM space_hub WHERE space_id = ?").bind(space.to_string()),
            &self.readers,
            space_hub_from,
        )
        .await?
        .unwrap_or_default())
    }

    pub(super) async fn hub_set_self_access(
        &self,
        space: SpaceId,
        on: bool,
        now: Millis,
    ) -> StoreResult<()> {
        self.refuse_elsewhere(space).await?;
        execute(
            sqlx::query(
                "INSERT INTO space_hub (space_id, updated_at, revision, self_access)
                 VALUES (?, ?, 1, ?)
                 ON CONFLICT (space_id) DO UPDATE SET self_access = excluded.self_access,
                    updated_at = excluded.updated_at, revision = revision + 1",
            )
            .bind(space.to_string())
            .bind(now)
            .bind(i64::from(on)),
            &self.writer,
        )
        .await?;
        Ok(())
    }

    pub(super) async fn hub_update_title_settings_and_self_access(
        &self,
        space: &Space,
        self_access: Option<bool>,
    ) -> StoreResult<Space> {
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        super::spaces::refuse_elsewhere(&mut tx, &space.id.to_string()).await?;
        let old = super::spaces::stored_settings(&mut tx, &space.id.to_string()).await?;
        let changed = execute(
            sqlx::query(
                "UPDATE spaces SET updated_at = ?, revision = revision + 1, title = ?,
                    settings = ?
                 WHERE id = ? AND revision = ?",
            )
            .bind(space.updated_at)
            .bind(&space.title)
            .bind(super::spaces::settings_json(space, old.as_deref()))
            .bind(space.id.to_string())
            .bind(space.revision),
            &mut *tx,
        )
        .await?;
        if changed == 0 {
            let exists: Option<i64> = sqlx::query_scalar("SELECT 1 FROM spaces WHERE id = ?")
                .bind(space.id.to_string())
                .fetch_optional(&mut *tx)
                .await
                .map_err(map_error)?;
            return Err(match exists {
                Some(_) => StoreError::Conflict,
                None => StoreError::NotFound,
            });
        }
        super::schedules::sync_schedule(&mut tx, space).await?;
        if let Some(on) = self_access {
            execute(
                sqlx::query(
                    "INSERT INTO space_hub (space_id, updated_at, revision, self_access)
                     VALUES (?, ?, 1, ?)
                     ON CONFLICT (space_id) DO UPDATE SET self_access = excluded.self_access,
                        updated_at = excluded.updated_at, revision = revision + 1",
                )
                .bind(space.id.to_string())
                .bind(space.updated_at)
                .bind(i64::from(on)),
                &mut *tx,
            )
            .await?;
        }
        let kept = super::spaces::kept_columns(&mut tx, space.id).await?;
        // The space's settings are written: its number moves with the
        // write (stage 5, piece 5.2c2).
        super::placement::raise_in(&mut tx, &space.id.to_string()).await?;
        tx.commit().await.map_err(map_error)?;
        Ok(Space {
            revision: space.revision + 1,
            backend: kept.backend,
            ..space.clone()
        })
    }

    pub(super) async fn hub_set_approved(
        &self,
        space: SpaceId,
        a: &Approved,
        now: Millis,
    ) -> StoreResult<()> {
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        super::spaces::refuse_elsewhere(&mut tx, &space.to_string()).await?;
        super::spaces::refuse_of_a_galaxy(&mut tx, &space.to_string()).await?;
        execute(
            sqlx::query(
                "INSERT INTO space_hub (space_id, updated_at, revision, approved_version_id,
                    approved_settings, approved_secrets_revision, approved_by,
                    approved_version_at, approved_settings_at, approved_secrets_at,
                    approved_backend)
                 VALUES (?, ?, 1, ?, ?, ?, ?, ?, ?, ?, ?)
                 ON CONFLICT (space_id) DO UPDATE SET
                    approved_version_id = excluded.approved_version_id,
                    approved_settings = excluded.approved_settings,
                    approved_secrets_revision = excluded.approved_secrets_revision,
                    approved_by = excluded.approved_by,
                    approved_version_at = excluded.approved_version_at,
                    approved_settings_at = excluded.approved_settings_at,
                    approved_secrets_at = excluded.approved_secrets_at,
                    approved_backend = excluded.approved_backend,
                    updated_at = excluded.updated_at, revision = revision + 1",
            )
            .bind(space.to_string())
            .bind(now)
            .bind(a.version_id.map(|v| v.to_string()))
            .bind(&a.settings)
            .bind(a.secrets_revision)
            .bind(a.by.map(|u| u.to_string()))
            .bind(a.version_at)
            .bind(a.settings_at)
            .bind(a.secrets_at)
            .bind(&a.backend),
            &mut *tx,
        )
        .await?;
        tx.commit().await.map_err(map_error)
    }
}
