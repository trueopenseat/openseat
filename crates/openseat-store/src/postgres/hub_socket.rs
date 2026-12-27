//! `space_integrations`, `grants` and `space_hub` (stage 2b, milestone
//! 2b.3). They are part of [`crate::repo::IntegrationRepo`]; this file
//! holds their statements. The transactions carry the trait's method
//! names.

use super::accounts::LOCK_USER;
use super::spaces::LOCK_SPACE;
use super::tx::{End, Tx, TxResult};
use super::{PgStore, get, json, parsed, parsed_opt, sql};
use crate::model::{Approved, Attachment, Grant, Millis, Owner, Space, SpaceHub};
use crate::repo::{StoreError, StoreResult};
use openseat_types::api::hub_socket::AttachedAs;
use openseat_types::id::{GrantId, IntegrationId, SpaceId, UserId};
use sqlx::postgres::PgRow;

/// The compare-and-set of `update_title_settings_and_self_access`, under
/// the space's guard (kind S).
pub(crate) const UPDATE_TITLE_AND_SETTINGS: &str =
    "UPDATE spaces SET updated_at = $1, revision = revision + 1, title = $2, settings = $3
     WHERE id = $4 AND revision = $5";

const ATTACHMENT: &str =
    "SELECT * FROM space_integrations WHERE space_id = $1 AND integration_id = $2";
const GRANT: &str = "SELECT * FROM grants WHERE id = $1";
pub(crate) const PUT_SELF_ACCESS: &str =
    "INSERT INTO space_hub (space_id, updated_at, revision, self_access)
     VALUES ($1, $2, 1, $3)
     ON CONFLICT (space_id) DO UPDATE SET self_access = EXCLUDED.self_access,
        updated_at = EXCLUDED.updated_at, revision = space_hub.revision + 1";

fn attachment_from(row: &PgRow) -> StoreResult<Attachment> {
    Ok(Attachment {
        space_id: parsed(row, "space_id")?,
        integration_id: parsed(row, "integration_id")?,
        attached_as: super::word(row, "attached_as", AttachedAs::parse)?,
        attached_by: parsed(row, "attached_by")?,
        attached_at: get(row, "attached_at")?,
    })
}

fn grant_from(row: &PgRow) -> StoreResult<Grant> {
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

fn space_hub_from(row: &PgRow) -> StoreResult<SpaceHub> {
    Ok(SpaceHub {
        self_access: get(row, "self_access")?,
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
pub(super) async fn end_approval(tx: &mut Tx<'_>, space: &str) -> TxResult<()> {
    tx.execute(
        sql(
            "UPDATE space_hub SET approved_version_id = NULL, approved_settings = NULL,
            approved_secrets_revision = NULL, approved_by = NULL,
            approved_version_at = NULL, approved_settings_at = NULL,
            approved_secrets_at = NULL, approved_backend = NULL,
            revision = revision + 1
         WHERE space_id = $1",
        )
        .bind(space.to_owned()),
    )
    .await?;
    Ok(())
}

/// The access of a space to its own state ends when it moves: the new owner
/// has not given it, and what the space starts would count as theirs.
pub(super) async fn end_self_access(tx: &mut Tx<'_>, space: &str) -> TxResult<()> {
    tx.execute(
        sql("UPDATE space_hub SET self_access = false WHERE space_id = $1").bind(space.to_owned()),
    )
    .await?;
    Ok(())
}

impl PgStore {
    pub(super) async fn hub_attachments(&self, space: SpaceId) -> StoreResult<Vec<Attachment>> {
        self.fetch_list(
            sql("SELECT * FROM space_integrations WHERE space_id = $1
                 ORDER BY attached_at, integration_id")
            .bind(space.to_string()),
            attachment_from,
        )
        .await
    }

    pub(super) async fn hub_attachment(
        &self,
        space: SpaceId,
        integration: IntegrationId,
    ) -> StoreResult<Option<Attachment>> {
        self.fetch_opt(
            sql(ATTACHMENT)
                .bind(space.to_string())
                .bind(integration.to_string()),
            attachment_from,
        )
        .await
    }

    pub(super) async fn hub_put_attachment(&self, a: &Attachment, owner: Owner) -> StoreResult<()> {
        let space = a.space_id.to_string();
        let integration = a.integration_id.to_string();
        with_retry!(self, "put_attachment", |tx| {
            // An owner attachment excludes following (stage 2b C14), and a
            // change of role drops the grants: both under the space's guard.
            tx.guard_known(sql(LOCK_SPACE).bind(&space)).await?;
            super::spaces::refuse_another_owner(tx, &space, owner).await?;
            if a.attached_as == AttachedAs::Owner {
                super::spaces::refuse_of_a_galaxy(tx, &space).await?;
                let followed = tx
                    .optional(
                        sql("SELECT space_id FROM sources WHERE space_id = $1 AND follow = true")
                            .bind(&space),
                        |_| Ok(()),
                    )
                    .await?;
                if followed.is_some() {
                    return Err(StoreError::Conflict.into());
                }
            }
            let before = tx
                .optional(
                    sql(ATTACHMENT).bind(&space).bind(&integration),
                    attachment_from,
                )
                .await?;
            if before.is_some_and(|b| b.attached_as != a.attached_as) {
                tx.execute(
                    sql("DELETE FROM grants WHERE space_id = $1 AND integration_id = $2")
                        .bind(&space)
                        .bind(&integration),
                )
                .await?;
            }
            tx.execute(
                sql(
                    "INSERT INTO space_integrations (space_id, integration_id, attached_as,
                        attached_by, attached_at)
                     VALUES ($1, $2, $3, $4, $5)
                     ON CONFLICT (space_id, integration_id) DO UPDATE SET
                        attached_as = EXCLUDED.attached_as, attached_by = EXCLUDED.attached_by,
                        attached_at = EXCLUDED.attached_at",
                )
                .bind(&space)
                .bind(&integration)
                .bind(a.attached_as.as_str())
                .bind(a.attached_by.to_string())
                .bind(a.attached_at),
            )
            .await?;
            // An attachment changed (stage 5, piece 5.2c2).
            super::placement::raise_in(tx, &space).await?;
            Ok(End::Commit(()))
        })
    }

    pub(super) async fn hub_delete_attachment(
        &self,
        space: SpaceId,
        integration: IntegrationId,
        owner: Owner,
    ) -> StoreResult<bool> {
        let space = space.to_string();
        let integration = integration.to_string();
        with_retry!(self, "delete_attachment", |tx| {
            // A grant being put for this attachment waits, and then finds
            // it gone.
            tx.guard_known(sql(LOCK_SPACE).bind(&space)).await?;
            super::spaces::refuse_another_owner(tx, &space, owner).await?;
            tx.execute(
                sql("DELETE FROM grants WHERE space_id = $1 AND integration_id = $2")
                    .bind(&space)
                    .bind(&integration),
            )
            .await?;
            let removed = tx
                .execute(
                    sql("DELETE FROM space_integrations
                         WHERE space_id = $1 AND integration_id = $2")
                    .bind(&space)
                    .bind(&integration),
                )
                .await?;
            if removed > 0 {
                // An attachment changed (stage 5, piece 5.2c2).
                super::placement::raise_in(tx, &space).await?;
            }
            Ok(End::Commit(removed > 0))
        })
    }

    pub(super) async fn hub_owner_changed(&self, space: SpaceId) -> StoreResult<()> {
        let space = space.to_string();
        with_retry!(self, "owner_changed", |tx| {
            tx.guard_known(sql(LOCK_SPACE).bind(&space)).await?;
            tx.execute(sql("DELETE FROM grants WHERE space_id = $1").bind(&space))
                .await?;
            let removed = tx
                .execute(
                    sql("DELETE FROM space_integrations
                         WHERE space_id = $1 AND attached_as = 'owner'")
                    .bind(&space),
                )
                .await?;
            end_approval(tx, &space).await?;
            if removed > 0 {
                // The owner's attachments are gone: an attachment changed
                // (stage 5, piece 5.2c2).
                super::placement::raise_in(tx, &space).await?;
            }
            Ok(End::Commit(()))
        })
    }

    pub(super) async fn hub_grant(
        &self,
        user: UserId,
        space: SpaceId,
        integration: IntegrationId,
    ) -> StoreResult<Option<Grant>> {
        self.fetch_opt(
            sql("SELECT * FROM grants
                 WHERE user_id = $1 AND space_id = $2 AND integration_id = $3")
            .bind(user.to_string())
            .bind(space.to_string())
            .bind(integration.to_string()),
            grant_from,
        )
        .await
    }

    pub(super) async fn hub_grant_by_id(&self, id: GrantId) -> StoreResult<Option<Grant>> {
        self.fetch_opt(sql(GRANT).bind(id.to_string()), grant_from)
            .await
    }

    pub(super) async fn hub_grants_of_user(&self, user: UserId) -> StoreResult<Vec<Grant>> {
        self.fetch_list(
            sql("SELECT * FROM grants WHERE user_id = $1 ORDER BY granted_at, id")
                .bind(user.to_string()),
            grant_from,
        )
        .await
    }

    pub(super) async fn hub_put_grant(&self, g: &Grant) -> StoreResult<()> {
        g.refuse_misplaced_control()?;
        let (owner, galaxy) = g.owner.columns()?;
        let (owner_kind, owner_id) = g.owner.recorded()?;
        let space = g.space_id.to_string();
        let user = g.user_id.to_string();
        let integration = g.integration_id.to_string();
        let scopes = serde_json::to_string(&g.granted_scopes).expect("texts serialise");
        with_retry!(self, "put_grant", |tx| {
            // The attachment and the owner are the space's; the connection
            // is the user's. A detach, an owner change, a disconnect or
            // another account waits for this grant, or this grant for it.
            tx.guard_known(sql(LOCK_SPACE).bind(&space)).await?;
            tx.guard_row(sql(LOCK_USER).bind(&user)).await?;
            // What the viewer agreed to must still hold (B10). The control
            // revision is the galaxy's now; one that moves after this read
            // makes the grant one that gives no token (GX-62).
            let holds = tx
                .one(
                    sql("SELECT EXISTS (SELECT 1 FROM space_integrations si
                         JOIN spaces s ON s.id = si.space_id
                         JOIN connections c ON c.integration_id = si.integration_id
                         WHERE si.space_id = $1 AND si.integration_id = $2
                           AND si.attached_as = 'viewer'
                           AND c.user_id = $3 AND c.state = 'ok'
                           AND c.account_id = $4 AND c.granted_scopes = $5
                           AND (s.owner_id = $6
                                OR EXISTS (SELECT 1 FROM galaxies g
                                    WHERE g.id = s.galaxy_id AND g.id = $7
                                      AND g.control_revision = $8))) AS holds")
                    .bind(&space)
                    .bind(&integration)
                    .bind(&user)
                    .bind(&g.account_id)
                    .bind(&scopes)
                    .bind(&owner)
                    .bind(&galaxy)
                    .bind(g.control_revision),
                    |r| get::<bool, _>(r, "holds"),
                )
                .await?;
            if !holds {
                return Err(StoreError::Conflict.into());
            }
            tx.execute(
                sql("DELETE FROM grants
                     WHERE user_id = $1 AND space_id = $2 AND integration_id = $3")
                .bind(&user)
                .bind(&space)
                .bind(&integration),
            )
            .await?;
            tx.execute(
                sql(
                    "INSERT INTO grants (id, created_at, updated_at, revision, user_id, space_id,
                        integration_id, account_id, granted_scopes, owner_kind, owner_id,
                        control_revision, granted_at, last_used_at)
                     VALUES ($1, $2, $3, 1, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)",
                )
                .bind(g.id.to_string())
                .bind(g.created_at)
                .bind(g.updated_at)
                .bind(&user)
                .bind(&space)
                .bind(&integration)
                .bind(&g.account_id)
                .bind(&scopes)
                .bind(owner_kind)
                .bind(&owner_id)
                .bind(g.control_revision)
                .bind(g.granted_at)
                .bind(g.last_used_at),
            )
            .await?;
            Ok(End::Commit(()))
        })
    }

    pub(super) async fn hub_delete_grant(&self, id: GrantId) -> StoreResult<Option<Grant>> {
        with_retry!(self, "delete_grant", |tx| {
            let stored = tx
                .optional(
                    sql("DELETE FROM grants WHERE id = $1 RETURNING *").bind(id.to_string()),
                    grant_from,
                )
                .await?;
            Ok(End::Commit(stored))
        })
    }

    pub(super) async fn hub_touch_grant(&self, id: GrantId, now: Millis) -> StoreResult<()> {
        with_retry!(self, "touch_grant", |tx| {
            tx.execute(
                sql("UPDATE grants SET last_used_at = $1 WHERE id = $2")
                    .bind(now)
                    .bind(id.to_string()),
            )
            .await?;
            Ok(End::Commit(()))
        })
    }

    pub(super) async fn hub_space(&self, space: SpaceId) -> StoreResult<SpaceHub> {
        Ok(self
            .fetch_opt(
                sql("SELECT * FROM space_hub WHERE space_id = $1").bind(space.to_string()),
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
        with_retry!(self, "set_self_access", |tx| {
            tx.guard_known(sql(LOCK_SPACE).bind(space.to_string()))
                .await?;
            tx.execute(
                sql(PUT_SELF_ACCESS)
                    .bind(space.to_string())
                    .bind(now)
                    .bind(on),
            )
            .await?;
            Ok(End::Commit(()))
        })
    }

    pub(super) async fn hub_update_title_settings_and_self_access(
        &self,
        space: &Space,
        self_access: Option<bool>,
    ) -> StoreResult<Space> {
        let id = space.id.to_string();
        with_retry!(self, "update_title_settings_and_self_access", |tx| {
            // The space's guard first, as every transaction that writes
            // what a spec is built from takes it before the placement row
            // (stage 5, piece 5.2c2).
            tx.guard_known(sql(LOCK_SPACE).bind(&id)).await?;
            let old = super::spaces::stored_settings(tx, &id).await?;
            let changed = tx
                .execute(
                    sql(UPDATE_TITLE_AND_SETTINGS)
                        .bind(space.updated_at)
                        .bind(&space.title)
                        .bind(super::spaces::settings_json(space, old.as_deref()))
                        .bind(&id)
                        .bind(space.revision),
                )
                .await?;
            if changed == 0 {
                return Err(if super::spaces::space_exists(tx, &id).await? {
                    StoreError::Conflict
                } else {
                    StoreError::NotFound
                }
                .into());
            }
            super::schedules::sync_schedule(tx, space).await?;
            if let Some(on) = self_access {
                tx.execute(
                    sql(PUT_SELF_ACCESS)
                        .bind(&id)
                        .bind(space.updated_at)
                        .bind(on),
                )
                .await?;
            }
            let kept = super::spaces::kept_columns(tx, space.id).await?;
            // The space's settings are written: its number moves with the
            // write (stage 5, piece 5.2c2).
            super::placement::raise_in(tx, &id).await?;
            Ok(End::Commit(Space {
                revision: space.revision + 1,
                backend: kept.backend,
                ..space.clone()
            }))
        })
    }

    pub(super) async fn hub_set_approved(
        &self,
        space: SpaceId,
        a: &Approved,
        now: Millis,
    ) -> StoreResult<()> {
        with_retry!(self, "set_approved", |tx| {
            tx.guard_known(sql(LOCK_SPACE).bind(space.to_string()))
                .await?;
            super::spaces::refuse_of_a_galaxy(tx, &space.to_string()).await?;
            tx.execute(
                sql(
                    "INSERT INTO space_hub (space_id, updated_at, revision, approved_version_id,
                        approved_settings, approved_secrets_revision, approved_by,
                        approved_version_at, approved_settings_at, approved_secrets_at,
                        approved_backend)
                     VALUES ($1, $2, 1, $3, $4, $5, $6, $7, $8, $9, $10)
                     ON CONFLICT (space_id) DO UPDATE SET
                        approved_version_id = EXCLUDED.approved_version_id,
                        approved_settings = EXCLUDED.approved_settings,
                        approved_secrets_revision = EXCLUDED.approved_secrets_revision,
                        approved_by = EXCLUDED.approved_by,
                        approved_version_at = EXCLUDED.approved_version_at,
                        approved_settings_at = EXCLUDED.approved_settings_at,
                        approved_secrets_at = EXCLUDED.approved_secrets_at,
                        approved_backend = EXCLUDED.approved_backend,
                        updated_at = EXCLUDED.updated_at,
                        revision = space_hub.revision + 1",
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
            )
            .await?;
            Ok(End::Commit(()))
        })
    }
}
