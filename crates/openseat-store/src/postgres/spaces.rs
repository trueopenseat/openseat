//! `spaces`, `access_rules` and `secrets`.

use super::accounts::LOCK_USER;
use super::tx::{End, Tx, TxResult};
use super::{PgStore, corrupt, get, parsed, parsed_opt, repeated_insert, sql};
use crate::model::{
    AccessRule, External, Millis, Owner, Principal, Secret, SecretChange, Space, SpaceKind,
    SpaceRole, StoredUid, clock_now, note_unknown_owner,
};
use crate::repo::{AccessRepo, SpaceRepo, StoreError, StoreResult};
use openseat_types::id::{AddressId, EventId, GalaxyId, SpaceId, UserId, VersionId};
use openseat_types::project::Visibility;
use openseat_types::settings::SpaceSettings;
use sqlx::postgres::PgRow;

/// The guard of every transaction that reads or writes what a space owns
/// (kind S): its row, `FOR NO KEY UPDATE`, which does not hold back rows
/// that refer to it. It answers whether an account or a galaxy owns the
/// space, for the writes that refuse any other owner (`Tx::guard_known`).
pub(crate) const LOCK_SPACE: &str = "SELECT (owner_id IS NULL) <> (galaxy_id IS NULL) AS known
     FROM spaces WHERE id = $1 FOR NO KEY UPDATE";
/// The guard of a space deleted (kind P): `FOR UPDATE` also holds back
/// every new row that would refer to it.
pub(crate) const LOCK_SPACE_TO_DELETE: &str =
    "SELECT (owner_id IS NULL) <> (galaxy_id IS NULL) AS known
     FROM spaces WHERE id = $1 FOR UPDATE";
/// The compare-and-set of a change of secrets: it raises the space's
/// revisions and locks its row, which the transaction's guard holds
/// already (kind S).
pub(crate) const RAISE_SECRETS_REVISION: &str =
    "UPDATE spaces SET secrets_revision = secrets_revision + 1, revision = revision + 1,
        updated_at = $1
     WHERE id = $2
     RETURNING secrets_revision";

pub(super) const SPACE: &str = "SELECT * FROM spaces WHERE id = $1";
const SPACE_EXISTS: &str = "SELECT id FROM spaces WHERE id = $1";
const REVISION_OF_SPACE: &str = "SELECT revision FROM spaces WHERE id = $1";
const KEPT_OF_SPACE: &str = "SELECT backend FROM spaces WHERE id = $1";
const UID_OF_SPACE: &str = "SELECT uid, space_id, state FROM container_uids WHERE space_id = $1";

/// The scope of the advisory guard of container-side ids (C76): no row
/// owns "this id is free", so every allocation takes this key first and
/// two spaces allocated at once get two ids.
pub(crate) const CONTAINER_UIDS: (&str, &str) = ("spaces", "container uids");

/// The state of an id while its space exists.
const IN_USE: &str = "in_use";
/// The state of an id from its space's deletion until its release.
const BEING_RELEASED: &str = "releasing";

/// The statement of a space's deletion that moves its id to "being
/// released", in the same transaction (C125(1)).
const RELEASING: &str = "UPDATE container_uids SET state = 'releasing' WHERE space_id = $1";

/// The lowest id from `$1` to `$2` that is held by no space, in use or
/// being released, or NULL: the first of the range if it is free, else
/// the lowest held id in the range whose next id is free. The same as
/// SQLite's.
const LOWEST_FREE_UID: &str = "SELECT MIN(free) AS free FROM (
        SELECT $1::bigint AS free
        WHERE NOT EXISTS (SELECT 1 FROM container_uids WHERE uid = $1)
        UNION ALL
        SELECT held.uid + 1 FROM container_uids AS held
        WHERE held.uid >= $1 AND held.uid < $2
          AND NOT EXISTS (SELECT 1 FROM container_uids AS next WHERE next.uid = held.uid + 1)
    ) AS candidates";
const VERSION_OF_SPACE: &str = "SELECT id FROM versions WHERE id = $1 AND space_id = $2";

/// Every column a space's own row holds, with the pointer to its output.
const UPDATE_SPACE_AND_OUTPUT: &str = "UPDATE spaces SET updated_at = $1, revision = revision + 1,
        name = $2, type = $3, kind = $4, title = $5, owner_id = $6, galaxy_id = $7,
        visibility = $8, settings = $9, active_version_id = $10, secrets_revision = $11,
        node_id = $12, current_output_id = $13
     WHERE id = $14 AND revision = $15";

const UPDATE_SPACE: &str = "UPDATE spaces SET updated_at = $1, revision = revision + 1,
        name = $2, type = $3, kind = $4, title = $5, owner_id = $6, galaxy_id = $7,
        visibility = $8, settings = $9, active_version_id = $10, secrets_revision = $11,
        node_id = $12
     WHERE id = $13 AND revision = $14";

fn visibility_text(v: Visibility) -> &'static str {
    match v {
        Visibility::Private => "private",
        Visibility::AllUsers => "all_users",
        Visibility::Public => "public",
    }
}

/// The stored kind: the empty text while the space has no type.
pub(super) fn kind_text(space: &Space) -> &'static str {
    if space.has_type() {
        space.kind.as_str()
    } else {
        ""
    }
}

/// The owner a space's row holds: its account or its galaxy.
pub(super) fn owner_from(row: &PgRow) -> StoreResult<Owner> {
    let owner: Option<String> = get(row, "owner_id")?;
    let galaxy: Option<String> = get(row, "galaxy_id")?;
    Owner::from_columns(owner.as_deref(), galaxy.as_deref()).ok_or_else(|| corrupt("owner_id"))
}

pub(super) fn space_from(row: &PgRow) -> StoreResult<Space> {
    let id: SpaceId = parsed(row, "id")?;
    let owner = owner_from(row)?;
    if owner == Owner::Unknown {
        note_unknown_owner(id);
    }
    let kind: String = get(row, "kind")?;
    let external_name: Option<String> = get(row, "external_name")?;
    let external_id: Option<i64> = get(row, "external_id")?;
    let visibility: String = get(row, "visibility")?;
    let settings: String = get(row, "settings")?;
    Ok(Space {
        id,
        created_at: get(row, "created_at")?,
        updated_at: get(row, "updated_at")?,
        revision: get(row, "revision")?,
        name: parsed(row, "name")?,
        content_type: get(row, "type")?,
        kind: if kind.is_empty() {
            SpaceKind::Service
        } else {
            SpaceKind::parse(&kind).ok_or_else(|| corrupt("kind"))?
        },
        title: get(row, "title")?,
        external: match (external_name, external_id) {
            (Some(name), Some(id)) => Some(External { name, id }),
            _ => None,
        },
        owner,
        visibility: match visibility.as_str() {
            "private" => Visibility::Private,
            "all_users" => Visibility::AllUsers,
            "public" => Visibility::Public,
            _ => return Err(corrupt("visibility")),
        },
        settings: SpaceSettings::from_stored(&settings).map_err(|_| corrupt("settings"))?,
        active_version_id: parsed_opt(row, "active_version_id")?,
        secrets_revision: get(row, "secrets_revision")?,
        node_id: get(row, "node_id")?,
        backend: get(row, "backend")?,
    })
}

/// A stored container-side id, which is never outside `u32`.
fn container_uid(value: i64) -> StoreResult<u32> {
    u32::try_from(value).map_err(|_| corrupt("container_uids"))
}

fn stored_uid_from(row: &PgRow) -> StoreResult<StoredUid> {
    let state: String = get(row, "state")?;
    Ok(StoredUid {
        space: parsed(row, "space_id")?,
        uid: container_uid(get(row, "uid")?)?,
        releasing: match state.as_str() {
            IN_USE => false,
            BEING_RELEASED => true,
            _ => return Err(corrupt("container_uids.state")),
        },
    })
}

/// The settings to store for `space`: its own, and the fields of the
/// stored text `old` that this release does not know, written by the next
/// release, kept (C13). `None` for a row that is new.
pub(super) fn settings_json(space: &Space, old: Option<&str>) -> String {
    space.settings.to_stored(old)
}

const STORED_SETTINGS: &str = "SELECT settings FROM spaces WHERE id = $1";

/// The settings text a space's row holds now, as stored.
pub(super) async fn stored_settings(tx: &mut Tx<'_>, id: &str) -> TxResult<Option<String>> {
    tx.optional(sql(STORED_SETTINGS).bind(id.to_owned()), |row| {
        get::<String, _>(row, "settings")
    })
    .await
}

fn revision_from(row: &PgRow) -> StoreResult<i64> {
    get(row, "revision")
}

/// What only the store writes on a space's row: its backend. A write of
/// the space's own row never changes it, so the row written is given it
/// back.
#[derive(Default)]
pub(super) struct Kept {
    pub backend: Option<String>,
}

/// [`Kept`] as the store records it for a space.
pub(super) async fn kept_columns(tx: &mut Tx<'_>, id: SpaceId) -> TxResult<Kept> {
    let kept = tx
        .optional(sql(KEPT_OF_SPACE).bind(id.to_string()), |row| {
            Ok(Kept {
                backend: get(row, "backend")?,
            })
        })
        .await?;
    Ok(kept.unwrap_or_default())
}

/// The compare-and-set of a space's own row and its output pointer, as
/// an activation writes it. The caller checks the row count, and has
/// refused a move ([`Owner::refuse_move`]).
pub(super) async fn update_with_output(
    tx: &mut Tx<'_>,
    space: &Space,
    output: Option<String>,
) -> TxResult<u64> {
    let (owner, galaxy) = space.owner.columns()?;
    let old = stored_settings(tx, &space.id.to_string()).await?;
    tx.execute(
        sql(UPDATE_SPACE_AND_OUTPUT)
            .bind(space.updated_at)
            .bind(space.name.to_string())
            .bind(space.content_type.clone())
            .bind(kind_text(space))
            .bind(space.title.clone())
            .bind(owner)
            .bind(galaxy)
            .bind(visibility_text(space.visibility))
            .bind(settings_json(space, old.as_deref()))
            .bind(space.active_version_id.map(|v| v.to_string()))
            .bind(space.secrets_revision)
            .bind(space.node_id.clone())
            .bind(output)
            .bind(space.id.to_string())
            .bind(space.revision),
    )
    .await
}

/// Refuses, with [`StoreError::NotFound`], a write that makes active a
/// version that is not a stored version of the space. `before` is the
/// active version read under the space's guard: a pointer the write does
/// not change is not checked again, as `delete_version` never deletes the
/// active version. `spaces.active_version_id` is not a declared
/// reference, so the database would not refuse it by itself.
pub(super) async fn check_active_version(
    tx: &mut Tx<'_>,
    space: &Space,
    before: Option<VersionId>,
) -> TxResult<()> {
    let Some(version) = space.active_version_id else {
        return Ok(());
    };
    if before == Some(version) {
        return Ok(());
    }
    let of_space = tx
        .optional(
            sql(VERSION_OF_SPACE)
                .bind(version.to_string())
                .bind(space.id.to_string()),
            |_| Ok(()),
        )
        .await?;
    match of_space {
        Some(()) => Ok(()),
        None => Err(StoreError::NotFound.into()),
    }
}

/// Before a space is deleted: its rows of rebuilds keep its name as it is
/// now, and in a running rebuild those still waiting or deploying are
/// skipped, so that the rebuild goes on without it.
async fn keep_rebuild_rows(tx: &mut Tx<'_>, id: &str) -> TxResult<()> {
    tx.execute(
        sql("UPDATE rebuild_spaces
             SET space_name = (SELECT name FROM spaces WHERE spaces.id = rebuild_spaces.space_id)
             WHERE space_id = $1")
        .bind(id.to_owned()),
    )
    .await?;
    tx.execute(
        sql("UPDATE rebuild_spaces SET state = 'skipped', reason = $1
             WHERE space_id = $2
               AND state IN ('waiting', 'deploying')
               AND rebuild_id IN (SELECT id FROM rebuilds WHERE state = 'running')")
        .bind(crate::model::REBUILD_SPACE_DELETED)
        .bind(id.to_owned()),
    )
    .await?;
    Ok(())
}

/// The revision of a space to be deleted, read under its guard: `None`
/// when it is gone, a conflict when it moved on.
async fn revision_to_delete(tx: &mut Tx<'_>, id: &str, revision: i64) -> TxResult<Option<()>> {
    match tx
        .optional(sql(REVISION_OF_SPACE).bind(id.to_owned()), revision_from)
        .await?
    {
        None => Ok(None),
        Some(stored) if stored != revision => Err(StoreError::Conflict.into()),
        Some(_) => Ok(Some(())),
    }
}

/// `update_space` in the caller's transaction, which holds the space's
/// guard: the space as stored, which the caller commits. Shared with
/// `update_space_moved`, as SQLite's `update_space_on`.
pub(super) async fn update_space_in(tx: &mut Tx<'_>, space: &Space) -> TxResult<Space> {
    let id = space.id.to_string();
    let (owner, galaxy) = space.owner.columns()?;
    // The space as it was, for the variants that leave its settings.
    let before = tx.optional(sql(SPACE).bind(&id), space_from).await?;
    if let Some(before) = &before
        && before.revision == space.revision
    {
        before.owner.refuse_move(&space.owner)?;
        check_active_version(tx, space, before.active_version_id).await?;
    }
    let old = stored_settings(tx, &id).await?;
    let changed = tx
        .execute(
            sql(UPDATE_SPACE)
                .bind(space.updated_at)
                .bind(space.name.as_str())
                .bind(&space.content_type)
                .bind(kind_text(space))
                .bind(&space.title)
                .bind(&owner)
                .bind(&galaxy)
                .bind(visibility_text(space.visibility))
                .bind(settings_json(space, old.as_deref()))
                .bind(space.active_version_id.map(|v| v.to_string()))
                .bind(space.secrets_revision)
                .bind(&space.node_id)
                .bind(&id)
                .bind(space.revision),
        )
        .await?;
    if changed == 0 {
        return Err(match before {
            Some(_) => StoreError::Conflict,
            None => StoreError::NotFound,
        }
        .into());
    }
    super::schedules::sync_schedule(tx, space).await?;
    // A change of owner suspends the space's notification and deletes its
    // waiting rows, in this transaction, under the space's guard
    // (webhooks, C30).
    if let Some(before) = &before
        && before.owner != space.owner
    {
        super::notify::suspend_for_owner_change(tx, &id, space.updated_at).await?;
    }
    // A variant that leaves by this write is kept for seven days, as
    // one that leaves by an activation (C9, C30).
    if let Some(before) = &before {
        super::variants::record_gone(tx, before, space).await?;
    }
    super::runs::drop_changed_variants(tx, space, space.updated_at).await?;
    let kept = kept_columns(tx, space.id).await?;
    Ok(Space {
        revision: space.revision + 1,
        backend: kept.backend,
        ..space.clone()
    })
}

/// What a repeated insert of a space answers, `None` when there is no space
/// of its id: read after the guard.
pub(super) async fn inserted_before(
    tx: &mut Tx<'_>,
    space: &Space,
) -> TxResult<Option<StoreResult<()>>> {
    let id = space.id.to_string();
    let Some(stored) = tx.optional(sql(SPACE).bind(&id), space_from).await? else {
        return Ok(None);
    };
    // The external number is the store's; a repeat cannot know it.
    let mut given = space.clone();
    if let (Some(given), Some(stored)) = (given.external.as_mut(), stored.external.as_ref()) {
        given.id = stored.id;
    }
    Ok(Some(repeated_insert(Some(stored), &given)))
}

/// Whether the owner has a space with this external name, read under the
/// owner's guard. A name that is empty is never taken.
pub(super) async fn refuse_taken_external(
    tx: &mut Tx<'_>,
    owner: &Owner,
    external: Option<&External>,
) -> TxResult<()> {
    let Some(external) = external.filter(|external| !external.name.is_empty()) else {
        return Ok(());
    };
    let (owner, galaxy) = owner.columns()?;
    let taken = tx
        .optional(
            sql("SELECT id FROM spaces
                 WHERE (owner_id = $1 OR galaxy_id = $2) AND external_name = $3")
            .bind(owner)
            .bind(galaxy)
            .bind(external.name.clone()),
            |_| Ok(()),
        )
        .await?;
    if taken.is_some() {
        return Err(StoreError::ExternalNameTaken.into());
    }
    Ok(())
}

/// Inserts a space with its generated address, under the guard of its
/// owner and after [`inserted_before`]. The caller commits, or adds what
/// belongs to the space first.
pub(super) async fn insert_in(tx: &mut Tx<'_>, space: &Space) -> TxResult<End<StoreResult<()>>> {
    let id = space.id.to_string();
    let (owner, galaxy) = space.owner.columns()?;
    super::galaxies::refuse_reserved(tx, space.name.as_str()).await?;
    refuse_taken_external(tx, &space.owner, space.external.as_ref()).await?;
    let external = match &space.external {
        None => None,
        Some(external) => {
            let number: i64 = tx
                .one(
                    sql("UPDATE external_ids SET last = last + 1 WHERE \"only\" = 1
                         RETURNING last"),
                    |r| get(r, "last"),
                )
                .await?;
            Some((external.name.clone(), number))
        }
    };
    let changed = tx
        .execute(
            sql(
                "INSERT INTO spaces (id, created_at, updated_at, revision, name, type, kind,
                    title, owner_id, galaxy_id, visibility, settings, active_version_id,
                    secrets_revision, node_id, external_name, external_id, backend)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, NULL, $13, $14, $15,
                    $16, $17)
                 ON CONFLICT (id) DO NOTHING",
            )
            .bind(&id)
            .bind(space.created_at)
            .bind(space.updated_at)
            .bind(space.revision)
            .bind(space.name.as_str())
            .bind(&space.content_type)
            .bind(kind_text(space))
            .bind(&space.title)
            .bind(owner)
            .bind(galaxy)
            .bind(visibility_text(space.visibility))
            .bind(settings_json(space, None))
            .bind(space.secrets_revision)
            .bind(&space.node_id)
            .bind(external.as_ref().map(|(name, _)| name.clone()))
            .bind(external.as_ref().map(|(_, number)| *number))
            .bind(&space.backend),
        )
        .await?;
    if changed == 0 {
        // Stored by another writer since it was read.
        let stored = tx.optional(sql(SPACE).bind(&id), space_from).await?;
        return Ok(End::Rollback(repeated_insert(stored, space)));
    }
    // The address made from the name. Its value is unique over all
    // addresses, so a name that is an alias of another space fails here, and
    // the space is not inserted either.
    tx.execute(
        sql(
            "INSERT INTO addresses (id, created_at, updated_at, revision, space_id, kind, value,
                is_primary)
             VALUES ($1, $2, $2, 1, $3, 'generated', $4, true)",
        )
        .bind(AddressId::new().to_string())
        .bind(space.created_at)
        .bind(&id)
        .bind(space.name.as_str()),
    )
    .await?;
    super::schedules::sync_schedule(tx, space).await?;
    Ok(End::Commit(Ok(())))
}

impl SpaceRepo for PgStore {
    async fn insert_space(&self, space: &Space) -> StoreResult<()> {
        // A version refers to its space, so none can be stored before it.
        if space.active_version_id.is_some() {
            return Err(StoreError::NotFound);
        }
        space.owner.columns()?;
        let Some(owner) = space.owner.user() else {
            return Err(StoreError::Invalid(crate::model::MOVED_BY_A_MOVE));
        };
        let owner = owner.to_string();
        with_retry!(self, "insert_space", |tx| {
            // The owner owns its external names: of two spaces claiming one
            // at once, the second finds the first's (and takes no number).
            tx.guard_row(sql(LOCK_USER).bind(&owner)).await?;
            if let Some(answer) = inserted_before(tx, space).await? {
                return Ok(End::Rollback(answer));
            }
            insert_in(tx, space).await
        })?
    }

    async fn space(&self, id: SpaceId) -> StoreResult<Option<Space>> {
        self.fetch_opt(sql(SPACE).bind(id.to_string()), space_from)
            .await
    }

    async fn space_by_name(&self, name: &str) -> StoreResult<Option<Space>> {
        self.fetch_opt(
            sql("SELECT * FROM spaces WHERE name = $1").bind(name),
            space_from,
        )
        .await
    }

    async fn list_spaces(&self) -> StoreResult<Vec<Space>> {
        self.fetch_list(sql("SELECT * FROM spaces ORDER BY name"), space_from)
            .await
    }

    async fn update_space(&self, space: &Space) -> StoreResult<Space> {
        let id = space.id.to_string();
        with_retry!(self, "update_space", |tx| {
            // Every write of the active version is under the space's guard,
            // so that the version checked here is not deleted meanwhile.
            tx.guard_known(sql(LOCK_SPACE).bind(&id)).await?;
            let stored = update_space_in(tx, space).await?;
            // The row is written from what a spec is built: an activation,
            // a change of settings, a new name or type. Its number moves
            // with the write (stage 5, piece 5.2c2).
            super::placement::raise_in(tx, &id).await?;
            Ok(End::Commit(stored))
        })
    }

    async fn galaxy_name(&self, id: GalaxyId) -> StoreResult<Option<String>> {
        self.fetch_opt(
            sql("SELECT name FROM galaxies WHERE id = $1").bind(id.to_string()),
            |row| get(row, "name"),
        )
        .await
    }

    async fn delete_space(&self, id: SpaceId, revision: i64) -> StoreResult<()> {
        let id = id.to_string();
        with_retry!(self, "delete_space", |tx| {
            // The space locked to be deleted: no row that refers to it can
            // be inserted meanwhile.
            tx.guard_known(sql(LOCK_SPACE_TO_DELETE).bind(&id)).await?;
            if revision_to_delete(tx, &id, revision).await?.is_none() {
                return Ok(End::Rollback(()));
            }
            refuse_held_uid(tx, &id).await?;
            keep_rebuild_rows(tx, &id).await?;
            super::volumes::remember_deleted(tx, &id, clock_now()).await?;
            // If anything else still refers to the space, the delete of the
            // space fails and its addresses stay with it.
            for text in [
                "DELETE FROM addresses WHERE space_id = $1",
                "DELETE FROM sources WHERE space_id = $1",
                "DELETE FROM grants WHERE space_id = $1",
                "DELETE FROM space_integrations WHERE space_id = $1",
                "DELETE FROM space_hub WHERE space_id = $1",
                "DELETE FROM stray_units WHERE space_id = $1",
                "DELETE FROM schedules WHERE space_id = $1",
                "DELETE FROM space_mail WHERE space_id = $1",
                "DELETE FROM mail_outbox WHERE space_id = $1",
                "DELETE FROM space_hooks WHERE space_id = $1",
                "DELETE FROM notify_outbox WHERE space_id = $1",
                "DELETE FROM space_notify WHERE space_id = $1",
                "DELETE FROM mail_counts WHERE space_id = $1",
                "DELETE FROM foreign_bundles WHERE space_id = $1",
                "DELETE FROM variant_outputs WHERE space_id = $1",
                "DELETE FROM variants_gone WHERE space_id = $1",
                "DELETE FROM space_offers WHERE space_id = $1",
                "DELETE FROM volume_mounts WHERE space_id = $1",
                "DELETE FROM space_generated_values WHERE space_id = $1",
                "DELETE FROM cargo_cache_generations WHERE space_id = $1",
                "DELETE FROM spaces WHERE id = $1",
            ] {
                tx.execute(sql(text).bind(&id)).await?;
            }
            super::placement::delete_of_space_in(tx, &id).await?;
            Ok(End::Commit(()))
        })
    }

    async fn delete_space_cascade(&self, id: SpaceId, revision: i64) -> StoreResult<()> {
        let id = id.to_string();
        with_retry!(self, "delete_space_cascade", |tx| {
            if !delete_cascade_in(tx, &id, revision, None).await? {
                return Ok(End::Rollback(()));
            }
            Ok(End::Commit(()))
        })
    }

    async fn container_uid(&self, space: SpaceId) -> StoreResult<Option<u32>> {
        let id = space.to_string();
        let held = self
            .fetch_opt(sql(UID_OF_SPACE).bind(&id), stored_uid_from)
            .await?;
        if let Some(held) = held {
            // A deleted space's id is read while it is being released.
            return Ok(Some(held.uid));
        }
        let exists = self
            .fetch_opt(sql(SPACE_EXISTS).bind(&id), |_| Ok(()))
            .await?;
        match exists {
            Some(()) => Ok(None),
            None => Err(StoreError::NotFound),
        }
    }

    async fn allocate_container_uid(
        &self,
        space: SpaceId,
        first: u32,
        last: u32,
    ) -> StoreResult<Option<u32>> {
        if first > last {
            return Err(StoreError::Invalid(
                "the first id of the range is greater than its last",
            ));
        }
        let id = space.to_string();
        with_retry!(self, "allocate_container_uid", |tx| {
            // Kind K: no row owns the free ids, so the key does.
            tx.guard_keys(&[CONTAINER_UIDS]).await?;
            // The space's row, locked as every write of what a space owns
            // locks it: a deletion of it waits, or has happened and the
            // space is gone. An id is never given to a deleted space.
            if tx
                .optional(sql(LOCK_SPACE).bind(&id), |_| Ok(()))
                .await?
                .is_none()
            {
                return Err(StoreError::NotFound.into());
            }
            if let Some(own) = tx
                .optional(sql(UID_OF_SPACE).bind(&id), stored_uid_from)
                .await?
            {
                return match crate::repo::own_uid_in_range(space, own.uid, first, last) {
                    Ok(uid) => Ok(End::Rollback(Some(uid))),
                    Err(e) => Err(e.into()),
                };
            }
            let lowest = tx
                .one(
                    sql(LOWEST_FREE_UID)
                        .bind(i64::from(first))
                        .bind(i64::from(last)),
                    |row| {
                        let free: Option<i64> = get(row, "free")?;
                        free.map(container_uid).transpose()
                    },
                )
                .await?;
            let Some(uid) = lowest else {
                return Ok(End::Rollback(None));
            };
            tx.execute(
                sql("INSERT INTO container_uids (uid, space_id, state) VALUES ($1, $2, $3)")
                    .bind(i64::from(uid))
                    .bind(&id)
                    .bind(IN_USE),
            )
            .await?;
            Ok(End::Commit(Some(uid)))
        })
    }

    async fn container_uids(&self) -> StoreResult<Vec<StoredUid>> {
        self.fetch_list(
            sql("SELECT uid, space_id, state FROM container_uids ORDER BY uid"),
            stored_uid_from,
        )
        .await
    }
}

pub(super) fn principal_columns(principal: Principal) -> (&'static str, String) {
    match principal {
        Principal::User(id) => ("user", id.to_string()),
        Principal::Group(id) => ("group", id.to_string()),
    }
}

fn access_rule_from(row: &PgRow) -> StoreResult<AccessRule> {
    let kind: String = get(row, "principal_kind")?;
    Ok(AccessRule {
        created_at: get(row, "created_at")?,
        space_id: parsed(row, "space_id")?,
        principal: match kind.as_str() {
            "user" => Principal::User(parsed(row, "principal_id")?),
            "group" => Principal::Group(parsed(row, "principal_id")?),
            _ => return Err(corrupt("principal_kind")),
        },
        role: SpaceRole::from_stored(&get::<String, _>(row, "role")?),
        galaxy_bound: get(row, "galaxy_bound")?,
    })
}

pub(super) fn secret_from(row: &PgRow) -> StoreResult<Secret> {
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

const PUT_RULE: &str = "INSERT INTO access_rules (id, created_at, space_id, principal_kind,
        principal_id, role, galaxy_bound)
     VALUES ($1, $2, $3, $4, $5, $6, $7)
     ON CONFLICT (space_id, principal_kind, principal_id) DO UPDATE
        SET role = EXCLUDED.role, galaxy_bound = EXCLUDED.galaxy_bound";
/// The rules that a list of rules replaces: a bound one stays, and is
/// replaced only by one that names its principal (DL-12).
const DELETE_UNBOUND_RULES: &str =
    "DELETE FROM access_rules WHERE space_id = $1 AND NOT galaxy_bound";
const DELETE_BOUND_RULE: &str = "DELETE FROM access_rules
     WHERE space_id = $1 AND principal_kind = $2 AND principal_id = $3 AND galaxy_bound";

pub(super) fn put_rule(rule: &AccessRule) -> super::Query<'static> {
    let (kind, principal) = principal_columns(rule.principal);
    sql(PUT_RULE)
        // Any unique text serves as the row's id; a rule is found by its
        // space and principal.
        .bind(EventId::new().to_string())
        .bind(rule.created_at)
        .bind(rule.space_id.to_string())
        .bind(kind)
        .bind(principal)
        .bind(rule.role.key().map(std::borrow::Cow::into_owned))
        .bind(rule.galaxy_bound)
}

/// The keys of the roles an administrator made among these rules.
fn custom_keys(rules: &[AccessRule]) -> Vec<String> {
    let mut keys: Vec<String> = rules
        .iter()
        .filter_map(|rule| match rule.role {
            SpaceRole::Custom(id) => Some(id.to_string()),
            _ => None,
        })
        .collect();
    keys.sort();
    keys.dedup();
    keys
}

/// A rule whose role this release does not know is never written, and one
/// that is bound to a galaxy not in a list of rules: the store alone binds a
/// rule, when a space is made in a galaxy or moves into one.
fn refuse_unknown_rules(rules: &[AccessRule]) -> StoreResult<()> {
    if rules.iter().any(|rule| rule.galaxy_bound) {
        return Err(StoreError::Invalid(crate::model::BOUND_NOT_WRITTEN));
    }
    if rules.iter().any(|rule| rule.role == SpaceRole::Unknown) {
        return Err(StoreError::Invalid(crate::model::UNKNOWN_NOT_WRITTEN));
    }
    Ok(())
}

impl AccessRepo for PgStore {
    async fn list_access_rules(&self, space: SpaceId) -> StoreResult<Vec<AccessRule>> {
        self.fetch_list(
            sql("SELECT * FROM access_rules WHERE space_id = $1
                 ORDER BY principal_kind DESC, principal_id")
            .bind(space.to_string()),
            access_rule_from,
        )
        .await
    }

    async fn list_access_rules_of_user(&self, user: UserId) -> StoreResult<Vec<AccessRule>> {
        self.fetch_list(
            sql("SELECT * FROM access_rules
                 WHERE (principal_kind = 'user' AND principal_id = $1)
                    OR (principal_kind = 'group' AND principal_id IN
                        (SELECT group_id FROM group_members WHERE user_id = $1))
                 ORDER BY space_id, principal_kind DESC, principal_id")
            .bind(user.to_string()),
            access_rule_from,
        )
        .await
    }

    async fn put_access_rule(&self, rule: &AccessRule) -> StoreResult<()> {
        refuse_unknown_rules(std::slice::from_ref(rule))?;
        let custom = custom_keys(std::slice::from_ref(rule));
        with_retry!(self, "put_access_rule", |tx| {
            // The space's guard first, as every write of its rules takes it
            // before the one of the roles.
            tx.lock_known(sql(LOCK_SPACE).bind(rule.space_id.to_string()))
                .await?;
            tx.guard_keys_shared(&[super::roles::ROLES]).await?;
            super::roles::require_custom_role(tx, "space", &custom).await?;
            tx.execute(put_rule(rule)).await?;
            Ok(End::Commit(()))
        })
    }

    async fn delete_access_rule(&self, space: SpaceId, principal: Principal) -> StoreResult<()> {
        let (kind, principal) = principal_columns(principal);
        with_retry!(self, "delete_access_rule", |tx| {
            tx.guard_known(sql(LOCK_SPACE).bind(space.to_string()))
                .await?;
            tx.execute(
                sql("DELETE FROM access_rules
                     WHERE space_id = $1 AND principal_kind = $2 AND principal_id = $3")
                .bind(space.to_string())
                .bind(kind)
                .bind(&principal),
            )
            .await?;
            Ok(End::Commit(()))
        })
    }

    async fn replace_access_rules(&self, space: SpaceId, rules: &[AccessRule]) -> StoreResult<()> {
        refuse_unknown_rules(rules)?;
        if rules.iter().any(|rule| rule.space_id != space) {
            return Err(StoreError::Conflict);
        }
        let id = space.to_string();
        let custom = custom_keys(rules);
        with_retry!(self, "replace_access_rules", |tx| {
            // Two replacements at once end as one of them, never as a
            // mixture.
            tx.guard_known(sql(LOCK_SPACE).bind(&id)).await?;
            tx.lock_keys_shared(&[super::roles::ROLES]).await?;
            super::roles::require_custom_role(tx, "space", &custom).await?;
            tx.execute(sql(DELETE_UNBOUND_RULES).bind(&id)).await?;
            for rule in rules {
                tx.execute(put_rule(rule)).await?;
            }
            Ok(End::Commit(()))
        })
    }

    async fn write_access(
        &self,
        space: &Space,
        rules: &[AccessRule],
        end_bound: &[Principal],
    ) -> StoreResult<Space> {
        refuse_unknown_rules(rules)?;
        if rules.iter().any(|rule| rule.space_id != space.id) {
            return Err(StoreError::Conflict);
        }
        let id = space.id.to_string();
        let custom = custom_keys(rules);
        with_retry!(self, "write_access", |tx| {
            tx.guard_known(sql(LOCK_SPACE).bind(&id)).await?;
            tx.lock_keys_shared(&[super::roles::ROLES]).await?;
            super::roles::require_custom_role(tx, "space", &custom).await?;
            let stored = update_space_in(tx, space).await?;
            tx.execute(sql(DELETE_UNBOUND_RULES).bind(&id)).await?;
            for principal in end_bound {
                let (kind, principal) = principal_columns(*principal);
                tx.execute(sql(DELETE_BOUND_RULE).bind(&id).bind(kind).bind(principal))
                    .await?;
            }
            for rule in rules {
                tx.execute(put_rule(rule)).await?;
            }
            tx.execute(sql("DELETE FROM content_sessions WHERE space_id = $1").bind(&id))
                .await?;
            super::placement::raise_in(tx, &id).await?;
            Ok(End::Commit(stored))
        })
    }

    async fn secret(&self, space: SpaceId, name: &str) -> StoreResult<Option<Secret>> {
        self.fetch_opt(
            sql("SELECT * FROM secrets WHERE space_id = $1 AND name = $2")
                .bind(space.to_string())
                .bind(name),
            secret_from,
        )
        .await
    }

    async fn list_secrets(&self, space: SpaceId) -> StoreResult<Vec<Secret>> {
        self.fetch_list(
            sql("SELECT * FROM secrets WHERE space_id = $1 ORDER BY name").bind(space.to_string()),
            secret_from,
        )
        .await
    }

    async fn change_secret(
        &self,
        space: SpaceId,
        change: &SecretChange,
        now: Millis,
    ) -> StoreResult<i64> {
        self.secret_changes(
            "change_secret",
            space,
            std::slice::from_ref(change),
            now,
            true,
            None,
        )
        .await
    }

    async fn change_secret_if(
        &self,
        space: SpaceId,
        change: &SecretChange,
        present: bool,
        now: Millis,
    ) -> StoreResult<i64> {
        self.secret_changes(
            "change_secret_if",
            space,
            std::slice::from_ref(change),
            now,
            true,
            Some(present),
        )
        .await
    }

    async fn change_secrets(
        &self,
        space: SpaceId,
        changes: &[SecretChange],
        now: Millis,
    ) -> StoreResult<i64> {
        self.secret_changes("change_secrets", space, changes, now, false, None)
            .await
    }
}

impl PgStore {
    /// Applies the changes in one transaction and raises the revisions
    /// once. With `strict`, deleting a secret that is not set undoes all.
    async fn secret_changes(
        &self,
        method: &'static str,
        space: SpaceId,
        changes: &[SecretChange],
        now: Millis,
        strict: bool,
        expect: Option<bool>,
    ) -> StoreResult<i64> {
        let space = space.to_string();
        with_retry!(self, method, |tx| {
            // The space's guard first, as every transaction that writes
            // what a spec is built from takes it before the placement row
            // (stage 5, piece 5.2c2).
            tx.guard_known(sql(LOCK_SPACE).bind(&space)).await?;
            // The space's own revision rises too, so that a writer holding
            // the space as it was cannot store the old `secrets_revision`
            // again.
            let Some(secrets_revision) = tx
                .optional(sql(RAISE_SECRETS_REVISION).bind(now).bind(&space), |r| {
                    get::<i64, _>(r, "secrets_revision")
                })
                .await?
            else {
                return Err(StoreError::NotFound.into());
            };
            // What the caller was shown of the secret, checked after the
            // space's row is locked, in this transaction (DB-28 (2)).
            if let Some(present) = expect {
                let name = match &changes[0] {
                    SecretChange::Set { name, .. } | SecretChange::Delete { name } => name,
                };
                let found = tx
                    .optional(
                        sql("SELECT 1 AS one FROM secrets WHERE space_id = $1 AND name = $2")
                            .bind(&space)
                            .bind(name),
                        |_| Ok(()),
                    )
                    .await?
                    .is_some();
                if found != present {
                    return Err(StoreError::Conflict.into());
                }
            }
            for change in changes {
                match change {
                    SecretChange::Set {
                        name,
                        key_id,
                        ciphertext,
                    } => {
                        tx.execute(
                            sql("INSERT INTO secrets (id, created_at, updated_at, revision,
                                    space_id, name, key_id, ciphertext)
                                 VALUES ($1, $2, $2, 1, $3, $4, $5, $6)
                                 ON CONFLICT (space_id, name) DO UPDATE SET
                                    updated_at = EXCLUDED.updated_at,
                                    revision = secrets.revision + 1,
                                    key_id = EXCLUDED.key_id,
                                    ciphertext = EXCLUDED.ciphertext")
                            // Any unique text serves as the row's id; a
                            // secret is found by its space and name.
                            .bind(EventId::new().to_string())
                            .bind(now)
                            .bind(&space)
                            .bind(name)
                            .bind(key_id)
                            .bind(ciphertext),
                        )
                        .await?;
                    }
                    SecretChange::Delete { name } => {
                        let deleted = tx
                            .execute(
                                sql("DELETE FROM secrets WHERE space_id = $1 AND name = $2")
                                    .bind(&space)
                                    .bind(name),
                            )
                            .await?;
                        if deleted == 0 && strict {
                            // The transaction is rolled back, with the
                            // space's revisions.
                            return Err(StoreError::NotFound.into());
                        }
                    }
                }
            }
            // A secret set or deleted changes what a spec is built from.
            super::placement::raise_in(tx, &space).await?;
            Ok(End::Commit(secrets_revision))
        })
    }
}

/// Whether the space exists, read in a transaction after its guard.
pub(super) async fn space_exists(tx: &mut Tx<'_>, id: &str) -> TxResult<bool> {
    Ok(tx
        .optional(sql(SPACE_EXISTS).bind(id.to_owned()), |_| Ok(()))
        .await?
        .is_some())
}

/// Refuses an act of a space's owner as a person on a space that a galaxy
/// owns (galaxies, GX-19), under the space's guard. The caller read the
/// space before it moved.
pub(super) async fn refuse_of_a_galaxy(tx: &mut Tx<'_>, id: &str) -> TxResult<()> {
    let owned = tx
        .optional(
            sql("SELECT id FROM spaces WHERE id = $1 AND galaxy_id IS NOT NULL").bind(id),
            |_| Ok(()),
        )
        .await?;
    if owned.is_some() {
        return Err(StoreError::Conflict.into());
    }
    Ok(())
}

/// Refuses an act that was allowed under another owner than the space has
/// now: it moved after the caller read it. Under the space's guard.
pub(super) async fn refuse_another_owner(tx: &mut Tx<'_>, id: &str, read: Owner) -> TxResult<()> {
    let owner = tx
        .optional(
            sql("SELECT owner_id, galaxy_id FROM spaces WHERE id = $1").bind(id),
            owner_from,
        )
        .await?;
    match owner {
        Some(owner) if owner != read => Err(StoreError::Conflict.into()),
        _ => Ok(()),
    }
}

/// Refuses the plain deletion of a space that holds a container-side id
/// (C132(1)): only a deletion that leaves rows of remains may delete it.
/// The space's row is held `FOR UPDATE`, and an id is given only under a
/// lock of that row: none is given meanwhile.
async fn refuse_held_uid(tx: &mut Tx<'_>, id: &str) -> TxResult<()> {
    let held = tx
        .optional(
            sql("SELECT space_id FROM container_uids WHERE space_id = $1").bind(id),
            |_| Ok(()),
        )
        .await?;
    if held.is_some() {
        return Err(StoreError::Invalid(
            "the space holds a container-side id: it is deleted only with its rows of remains",
        )
        .into());
    }
    Ok(())
}

/// `delete_space_cascade` in the caller's transaction, from its guard on:
/// `false`, and nothing deleted, when the space does not exist. Shared
/// with `delete_space_leaving` (C126).
pub(crate) async fn delete_cascade_in(
    tx: &mut Tx<'_>,
    id: &str,
    revision: i64,
    leaving: Option<super::remains::Leaving>,
) -> TxResult<bool> {
    tx.guard_known(sql(LOCK_SPACE_TO_DELETE).bind(id)).await?;
    if revision_to_delete(tx, id, revision).await?.is_none() {
        return Ok(false);
    }
    // The rows of remains made from the rows deleted here (C131(1)). The
    // space's row is held `FOR UPDATE`: no row that names it can be
    // stored meanwhile. A space that holds a container-side id is deleted
    // only with them (C132(1)).
    match leaving {
        Some(leaving) => super::remains::remains_of_cascade(tx, id, leaving).await?,
        None => refuse_held_uid(tx, id).await?,
    }
    keep_rebuild_rows(tx, id).await?;
    let now = leaving.map_or_else(clock_now, |leaving| leaving.since);
    super::volumes::remember_deleted(tx, id, now).await?;
    // In the order that leaves no row referring to a deleted one.
    for text in [
        "DELETE FROM auth_codes WHERE space_id = $1",
        "DELETE FROM content_sessions WHERE space_id = $1",
        "DELETE FROM addresses WHERE space_id = $1",
        "DELETE FROM access_rules WHERE space_id = $1",
        "DELETE FROM secrets WHERE space_id = $1",
        "DELETE FROM sources WHERE space_id = $1",
        "DELETE FROM grants WHERE space_id = $1",
        "DELETE FROM space_integrations WHERE space_id = $1",
        "DELETE FROM space_hub WHERE space_id = $1",
        "DELETE FROM stray_units WHERE space_id = $1",
        "DELETE FROM schedules WHERE space_id = $1",
        "DELETE FROM space_mail WHERE space_id = $1",
        "DELETE FROM mail_outbox WHERE space_id = $1",
        "DELETE FROM space_hooks WHERE space_id = $1",
        "DELETE FROM notify_outbox WHERE space_id = $1",
        "DELETE FROM space_notify WHERE space_id = $1",
        "DELETE FROM mail_counts WHERE space_id = $1",
        "DELETE FROM foreign_bundles WHERE space_id = $1",
        "DELETE FROM changes WHERE space_id = $1",
        "DELETE FROM variant_outputs WHERE space_id = $1",
        "DELETE FROM variants_gone WHERE space_id = $1",
        "DELETE FROM outputs WHERE space_id = $1",
        "DELETE FROM deployments WHERE space_id = $1",
        "DELETE FROM runs WHERE space_id = $1",
        "DELETE FROM versions WHERE space_id = $1",
        "DELETE FROM bundles WHERE space_id = $1",
        "DELETE FROM environments WHERE private_space_id = $1",
        "DELETE FROM space_offers WHERE space_id = $1",
        "DELETE FROM volume_mounts WHERE space_id = $1",
        "DELETE FROM space_generated_values WHERE space_id = $1",
        "DELETE FROM cargo_cache_generations WHERE space_id = $1",
        RELEASING,
        "DELETE FROM spaces WHERE id = $1",
    ] {
        tx.execute(sql(text).bind(id)).await?;
    }
    super::placement::delete_of_space_in(tx, id).await?;
    Ok(true)
}
