//! `spaces`, `access_rules` and `secrets`.

use super::{
    SqliteStore, corrupt, execute, fetch_list, fetch_opt, get, map_error, parsed, parsed_opt,
    repeated_insert,
};
use crate::model::{
    AccessRule, BackendFacts, External, Millis, Owner, Principal, Secret, SecretChange, Space,
    SpaceKind, SpaceRole, StoredUid, clock_now, note_unknown_owner,
};
use crate::repo::{AccessRepo, SpaceRepo, StoreError, StoreResult};
use openseat_types::id::{AddressId, EventId, GalaxyId, SpaceId, UserId, VersionId};
use openseat_types::project::Visibility;
use openseat_types::settings::SpaceSettings;
use sqlx::sqlite::SqliteRow;

pub(super) const SPACE: &str = "SELECT * FROM spaces WHERE id = ?";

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
pub(super) fn owner_from(row: &SqliteRow) -> StoreResult<Owner> {
    let owner: Option<String> = get(row, "owner_id")?;
    let galaxy: Option<String> = get(row, "galaxy_id")?;
    Owner::from_columns(owner.as_deref(), galaxy.as_deref())
        .ok_or_else(|| corrupt("owner_id", owner.or(galaxy).as_deref().unwrap_or_default()))
}

pub(super) fn space_from(row: &SqliteRow) -> StoreResult<Space> {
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
            SpaceKind::parse(&kind).ok_or_else(|| corrupt("kind", &kind))?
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
            _ => return Err(corrupt("visibility", &visibility)),
        },
        settings: SpaceSettings::from_stored(&settings)
            .map_err(|_| corrupt("settings", &settings))?,
        active_version_id: parsed_opt(row, "active_version_id")?,
        secrets_revision: get(row, "secrets_revision")?,
        node_id: get(row, "node_id")?,
        backend: get(row, "backend")?,
    })
}

/// A stored container-side id, which is never outside `u32`.
fn container_uid(value: i64) -> StoreResult<u32> {
    u32::try_from(value).map_err(|_| corrupt("container_uids", &value.to_string()))
}

/// What only the store writes on a space's row: its backend. A write of
/// the space's own row never changes it, so the row written is given it
/// back.
pub(super) struct Kept {
    pub backend: Option<String>,
}

/// [`Kept`] as the store records it for a space.
pub(super) async fn kept_columns(
    tx: &mut sqlx::SqliteConnection,
    id: SpaceId,
) -> StoreResult<Kept> {
    let backend: Option<Option<String>> =
        sqlx::query_scalar("SELECT backend FROM spaces WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(&mut *tx)
            .await
            .map_err(map_error)?;
    Ok(Kept {
        backend: backend.flatten(),
    })
}

/// Refuses a write on a space whose stored owner is not known (galaxies,
/// DL-4), in the write's own transaction. A space that is not there is the
/// write's to answer.
pub(super) async fn refuse_elsewhere(
    conn: &mut sqlx::SqliteConnection,
    space: &str,
) -> StoreResult<()> {
    if owned_elsewhere(conn, space).await? {
        Err(StoreError::SpaceElsewhere)
    } else {
        Ok(())
    }
}

/// Whether a space's stored owner is neither an account nor a galaxy, or
/// both; false for a space that is not there.
pub(super) async fn owned_elsewhere(
    conn: &mut sqlx::SqliteConnection,
    space: &str,
) -> StoreResult<bool> {
    let owner = fetch_opt(
        sqlx::query("SELECT * FROM spaces WHERE id = ?").bind(space.to_owned()),
        &mut *conn,
        owner_from,
    )
    .await?;
    Ok(owner == Some(Owner::Unknown))
}

/// The settings to store for `space`: its own, and the fields of the
/// stored text `old` that this release does not know, written by the next
/// release, kept (C13). `None` for a row that is new.
pub(super) fn settings_json(space: &Space, old: Option<&str>) -> String {
    space.settings.to_stored(old)
}

/// The settings text a space's row holds now, as stored.
pub(super) async fn stored_settings(
    conn: &mut sqlx::SqliteConnection,
    id: &str,
) -> StoreResult<Option<String>> {
    sqlx::query_scalar("SELECT settings FROM spaces WHERE id = ?")
        .bind(id)
        .fetch_optional(conn)
        .await
        .map_err(map_error)
}

/// The update of every column a space's own row holds, with the pointer
/// to its output: the caller binds the output, the id and the revision, and
/// has refused a move ([`Owner::refuse_move`]).
pub(super) fn update_query(space: &Space, settings: String) -> StoreResult<super::Query<'static>> {
    let (owner, galaxy) = space.owner.columns()?;
    Ok(sqlx::query(
        "UPDATE spaces SET updated_at = ?, revision = revision + 1, name = ?, type = ?,
            kind = ?, title = ?, owner_id = ?, galaxy_id = ?, visibility = ?, settings = ?,
            active_version_id = ?, secrets_revision = ?, node_id = ?, current_output_id = ?
         WHERE id = ? AND revision = ?",
    )
    .bind(space.updated_at)
    .bind(space.name.to_string())
    .bind(space.content_type.clone())
    .bind(kind_text(space))
    .bind(space.title.clone())
    .bind(owner)
    .bind(galaxy)
    .bind(visibility_text(space.visibility))
    .bind(settings)
    .bind(space.active_version_id.map(|v| v.to_string()))
    .bind(space.secrets_revision)
    .bind(space.node_id.clone()))
}

/// Refuses, with [`StoreError::NotFound`], a write that makes active a
/// version that is not a stored version of the space. `before` is the
/// active version read in the same transaction: a pointer the write does
/// not change is not checked again, as `delete_version` never deletes the
/// active version. `spaces.active_version_id` is not a declared
/// reference, so the database would not refuse it by itself.
pub(super) async fn check_active_version(
    tx: &mut sqlx::SqliteConnection,
    space: &Space,
    before: Option<VersionId>,
) -> StoreResult<()> {
    let Some(version) = space.active_version_id else {
        return Ok(());
    };
    if before == Some(version) {
        return Ok(());
    }
    let of_space: Option<i64> =
        sqlx::query_scalar("SELECT 1 FROM versions WHERE id = ? AND space_id = ?")
            .bind(version.to_string())
            .bind(space.id.to_string())
            .fetch_optional(&mut *tx)
            .await
            .map_err(map_error)?;
    match of_space {
        Some(_) => Ok(()),
        None => Err(StoreError::NotFound),
    }
}

impl SqliteStore {
    /// `update_space` within `tx`: the space as stored, which the caller
    /// commits.
    pub(super) async fn update_space_on(
        &self,
        tx: &mut sqlx::Transaction<'static, sqlx::Sqlite>,
        space: &Space,
    ) -> StoreResult<Space> {
        let (owner, galaxy) = space.owner.columns()?;
        // The space as it was, for the variants that leave its settings.
        let before = fetch_opt(
            sqlx::query("SELECT * FROM spaces WHERE id = ?").bind(space.id.to_string()),
            &mut **tx,
            space_from,
        )
        .await?;
        if let Some(before) = &before
            && before.revision == space.revision
        {
            before.owner.refuse_move(&space.owner)?;
            check_active_version(tx, space, before.active_version_id).await?;
        }
        let old = stored_settings(tx, &space.id.to_string()).await?;
        let done = sqlx::query(
            "UPDATE spaces SET updated_at = ?, revision = revision + 1, name = ?, type = ?,
                kind = ?, title = ?, owner_id = ?, galaxy_id = ?, visibility = ?, settings = ?,
                active_version_id = ?, secrets_revision = ?, node_id = ?
             WHERE id = ? AND revision = ?",
        )
        .bind(space.updated_at)
        .bind(space.name.as_str())
        .bind(&space.content_type)
        .bind(kind_text(space))
        .bind(&space.title)
        .bind(owner)
        .bind(galaxy)
        .bind(visibility_text(space.visibility))
        .bind(settings_json(space, old.as_deref()))
        .bind(space.active_version_id.map(|v| v.to_string()))
        .bind(space.secrets_revision)
        .bind(&space.node_id)
        .bind(space.id.to_string())
        .bind(space.revision)
        .execute(&mut **tx)
        .await
        .map_err(map_error)?;
        if done.rows_affected() == 0 {
            let found: Option<i64> = sqlx::query_scalar("SELECT 1 FROM spaces WHERE id = ?")
                .bind(space.id.to_string())
                .fetch_optional(&mut **tx)
                .await
                .map_err(map_error)?;
            return Err(match found {
                Some(_) => StoreError::Conflict,
                None => StoreError::NotFound,
            });
        }
        super::schedules::sync_schedule(tx, space).await?;
        // A change of owner suspends the space's notification and deletes
        // its waiting rows, in this transaction (webhooks, C30).
        if let Some(before) = &before
            && before.owner != space.owner
        {
            super::notify::suspend_for_owner_change(tx, &space.id.to_string(), space.updated_at)
                .await?;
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
}

/// What a repeated insert of a space answers, `None` when there is no space
/// of its id: read in the transaction of the insert.
pub(super) async fn inserted_before(
    conn: &mut sqlx::SqliteConnection,
    space: &Space,
) -> StoreResult<Option<StoreResult<()>>> {
    let stored = fetch_opt(
        sqlx::query(SPACE).bind(space.id.to_string()),
        &mut *conn,
        space_from,
    )
    .await?;
    let Some(stored) = stored else {
        return Ok(None);
    };
    // The external number is the store's; a repeat cannot know it.
    let mut given = space.clone();
    if let (Some(given), Some(stored)) = (given.external.as_mut(), stored.external.as_ref()) {
        given.id = stored.id;
    }
    Ok(Some(repeated_insert(Some(stored), &given)))
}

/// Whether the owner has a space with this external name. A name that is
/// empty is never taken.
pub(super) async fn refuse_taken_external(
    conn: &mut sqlx::SqliteConnection,
    owner: &Owner,
    external: Option<&External>,
) -> StoreResult<()> {
    let Some(external) = external.filter(|external| !external.name.is_empty()) else {
        return Ok(());
    };
    let (owner, galaxy) = owner.columns()?;
    let taken: Option<i64> = sqlx::query_scalar(
        "SELECT 1 FROM spaces WHERE (owner_id = ? OR galaxy_id = ?) AND external_name = ?",
    )
    .bind(owner)
    .bind(galaxy)
    .bind(&external.name)
    .fetch_optional(&mut *conn)
    .await
    .map_err(map_error)?;
    match taken {
        Some(_) => Err(StoreError::ExternalNameTaken),
        None => Ok(()),
    }
}

/// Inserts a space with its generated address, after [`inserted_before`].
/// The caller commits, or adds what belongs to the space first.
pub(super) async fn insert_on(conn: &mut sqlx::SqliteConnection, space: &Space) -> StoreResult<()> {
    let (owner, galaxy) = space.owner.columns()?;
    super::galaxies::refuse_reserved(&mut *conn, space.name.as_str()).await?;
    refuse_taken_external(&mut *conn, &space.owner, space.external.as_ref()).await?;
    let external = match &space.external {
        None => None,
        Some(external) => {
            let id: i64 = sqlx::query_scalar(
                "UPDATE external_ids SET last = last + 1 WHERE only = 1 RETURNING last",
            )
            .fetch_one(&mut *conn)
            .await
            .map_err(map_error)?;
            Some((external.name.clone(), id))
        }
    };
    execute(
        sqlx::query(
            "INSERT INTO spaces (id, created_at, updated_at, revision, name, type, kind, title,
                owner_id, galaxy_id, visibility, settings, active_version_id, secrets_revision,
                node_id, external_name, external_id, backend)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(space.id.to_string())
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
        .bind(space.active_version_id.map(|v| v.to_string()))
        .bind(space.secrets_revision)
        .bind(&space.node_id)
        .bind(external.as_ref().map(|(name, _)| name.clone()))
        .bind(external.as_ref().map(|(_, id)| *id))
        .bind(&space.backend),
        &mut *conn,
    )
    .await?;
    // The address made from the name. Its value is unique over all
    // addresses, so a name that is an alias of another space fails here, and
    // the space is not inserted either.
    execute(
        sqlx::query(
            "INSERT INTO addresses (id, created_at, updated_at, revision, space_id, kind,
                value, is_primary)
             VALUES (?, ?, ?, 1, ?, 'generated', ?, 1)",
        )
        .bind(AddressId::new().to_string())
        .bind(space.created_at)
        .bind(space.created_at)
        .bind(space.id.to_string())
        .bind(space.name.as_str()),
        &mut *conn,
    )
    .await?;
    super::schedules::sync_schedule(conn, space).await
}

impl SpaceRepo for SqliteStore {
    async fn insert_space(&self, space: &Space) -> StoreResult<()> {
        // A version refers to its space, so none can be stored before it.
        if space.active_version_id.is_some() {
            return Err(StoreError::NotFound);
        }
        space.owner.columns()?;
        if space.owner.user().is_none() {
            return Err(StoreError::Invalid(crate::model::MOVED_BY_A_MOVE));
        }
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        if let Some(answer) = inserted_before(&mut tx, space).await? {
            return answer;
        }
        insert_on(&mut tx, space).await?;
        tx.commit().await.map_err(map_error)
    }

    async fn space(&self, id: SpaceId) -> StoreResult<Option<Space>> {
        self.space_on(&self.readers, id).await
    }

    async fn space_by_name(&self, name: &str) -> StoreResult<Option<Space>> {
        sqlx::query("SELECT * FROM spaces WHERE name = ?")
            .bind(name)
            .fetch_optional(&self.readers)
            .await
            .map_err(map_error)?
            .as_ref()
            .map(space_from)
            .transpose()
    }

    async fn list_spaces(&self) -> StoreResult<Vec<Space>> {
        sqlx::query("SELECT * FROM spaces ORDER BY name")
            .fetch_all(&self.readers)
            .await
            .map_err(map_error)?
            .iter()
            .map(space_from)
            .collect()
    }

    async fn update_space(&self, space: &Space) -> StoreResult<Space> {
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        refuse_elsewhere(&mut tx, &space.id.to_string()).await?;
        let stored = self.update_space_on(&mut tx, space).await?;
        // The row is written from what a spec is built: an activation, a
        // change of settings, a new name or type. Its number moves with
        // the write (stage 5, piece 5.2c2).
        super::placement::raise_in(&mut tx, &space.id.to_string()).await?;
        tx.commit().await.map_err(map_error)?;
        Ok(stored)
    }

    async fn galaxy_name(&self, id: GalaxyId) -> StoreResult<Option<String>> {
        fetch_opt(
            sqlx::query("SELECT name FROM galaxies WHERE id = ?").bind(id.to_string()),
            &self.readers,
            |row| get(row, "name"),
        )
        .await
    }

    async fn delete_space(&self, id: SpaceId, revision: i64) -> StoreResult<()> {
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        refuse_elsewhere(&mut tx, &id.to_string()).await?;
        let stored: Option<i64> = sqlx::query_scalar("SELECT revision FROM spaces WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(&mut *tx)
            .await
            .map_err(map_error)?;
        match stored {
            None => return Ok(()),
            Some(stored) if stored != revision => return Err(StoreError::Conflict),
            Some(_) => {}
        }
        refuse_held_uid(&mut tx, &id.to_string()).await?;
        keep_rebuild_rows(&mut tx, &id.to_string()).await?;
        super::volumes::remember_deleted(&mut tx, &id.to_string(), clock_now()).await?;
        // If anything else still refers to the space, the delete of the
        // space fails and its addresses stay with it.
        for sql in [
            "DELETE FROM addresses WHERE space_id = ?",
            "DELETE FROM sources WHERE space_id = ?",
            "DELETE FROM grants WHERE space_id = ?",
            "DELETE FROM space_integrations WHERE space_id = ?",
            "DELETE FROM space_hub WHERE space_id = ?",
            "DELETE FROM stray_units WHERE space_id = ?",
            "DELETE FROM schedules WHERE space_id = ?",
            "DELETE FROM space_mail WHERE space_id = ?",
            "DELETE FROM mail_outbox WHERE space_id = ?",
            "DELETE FROM space_hooks WHERE space_id = ?",
            "DELETE FROM notify_outbox WHERE space_id = ?",
            "DELETE FROM space_notify WHERE space_id = ?",
            "DELETE FROM mail_counts WHERE space_id = ?",
            "DELETE FROM foreign_bundles WHERE space_id = ?",
            "DELETE FROM variant_outputs WHERE space_id = ?",
            "DELETE FROM variants_gone WHERE space_id = ?",
            "DELETE FROM space_offers WHERE space_id = ?",
            "DELETE FROM volume_mounts WHERE space_id = ?",
            "DELETE FROM space_generated_values WHERE space_id = ?",
            "DELETE FROM cargo_cache_generations WHERE space_id = ?",
            "DELETE FROM spaces WHERE id = ?",
        ] {
            execute(sqlx::query(sql).bind(id.to_string()), &mut *tx).await?;
        }
        super::placement::delete_of_space(&mut tx, &id.to_string()).await?;
        tx.commit().await.map_err(map_error)
    }

    async fn delete_space_cascade(&self, id: SpaceId, revision: i64) -> StoreResult<()> {
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        if delete_cascade_in(&mut tx, &id.to_string(), revision, None).await? {
            tx.commit().await.map_err(map_error)?;
        }
        Ok(())
    }

    async fn container_uid(&self, space: SpaceId) -> StoreResult<Option<u32>> {
        let mut conn = self.readers.acquire().await.map_err(map_error)?;
        let held = held_uid(&mut conn, space).await?;
        let exists = space_exists(&mut conn, space).await?;
        match held {
            // A deleted space's id is read while it is being released.
            Some((uid, _)) => Ok(Some(uid)),
            None if exists => Ok(None),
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
        // One writer: the read of the lowest free id and the write are
        // one step, so two allocations at once give two ids, and two for
        // one space the same id.
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        if !space_exists(&mut tx, space).await? {
            return Err(StoreError::NotFound);
        }
        if let Some((uid, _)) = held_uid(&mut tx, space).await? {
            return crate::repo::own_uid_in_range(space, uid, first, last).map(Some);
        }
        let lowest: Option<i64> = sqlx::query_scalar(LOWEST_FREE_UID)
            .bind(i64::from(first))
            .bind(i64::from(last))
            .fetch_one(&mut *tx)
            .await
            .map_err(map_error)?;
        let Some(uid) = lowest.map(container_uid).transpose()? else {
            return Ok(None);
        };
        execute(
            sqlx::query("INSERT INTO container_uids (uid, space_id, state) VALUES (?, ?, ?)")
                .bind(i64::from(uid))
                .bind(space.to_string())
                .bind(IN_USE),
            &mut *tx,
        )
        .await?;
        tx.commit().await.map_err(map_error)?;
        Ok(Some(uid))
    }

    async fn container_uids(&self) -> StoreResult<Vec<StoredUid>> {
        let rows: Vec<(i64, String, String)> =
            sqlx::query_as("SELECT uid, space_id, state FROM container_uids ORDER BY uid")
                .fetch_all(&self.readers)
                .await
                .map_err(map_error)?;
        rows.into_iter()
            .map(|(uid, space, state)| stored_uid(uid, &space, &state))
            .collect()
    }
}

impl SqliteStore {
    /// The backends' records of the database at `path`, read-only, for
    /// `check` (C125(5)): `None` when there is no database. Tables an
    /// older release left out read as empty.
    pub async fn read_backend_facts(path: &std::path::Path) -> StoreResult<Option<BackendFacts>> {
        if !path.is_file() {
            return Ok(None);
        }
        let options = match super::options_for_check(path) {
            Ok(options) => options,
            Err(why) => {
                return Ok(Some(BackendFacts {
                    unread: Some(why),
                    ..BackendFacts::default()
                }));
            }
        };
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .map_err(map_error)?;
        let read = async {
            let has = |table: &'static str| {
                let pool = &pool;
                async move {
                    let found: i64 = sqlx::query_scalar(
                        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?",
                    )
                    .bind(table)
                    .fetch_one(pool)
                    .await
                    .map_err(map_error)?;
                    StoreResult::Ok(found > 0)
                }
            };
            let mut facts = BackendFacts::default();
            let has_backends = has("backends").await?;
            if has("spaces").await? {
                let rows: Vec<(String, Option<String>)> = if has_backends {
                    sqlx::query_as("SELECT id, backend FROM spaces ORDER BY id")
                        .fetch_all(&pool)
                        .await
                } else {
                    sqlx::query_as("SELECT id, NULL AS backend FROM spaces ORDER BY id")
                        .fetch_all(&pool)
                        .await
                }
                .map_err(map_error)?;
                for (id, backend) in rows {
                    let id = id.parse().map_err(|_| corrupt("spaces.id", &id))?;
                    facts.spaces.push((id, backend));
                }
            }
            if has_backends {
                let rows: Vec<(String, String)> =
                    sqlx::query_as("SELECT name, state FROM backends ORDER BY name")
                        .fetch_all(&pool)
                        .await
                        .map_err(map_error)?;
                for (name, state) in rows {
                    let parsed = openseat_types::api::backends::BackendState::parse(&state)
                        .ok_or_else(|| corrupt("backends.state", &state))?;
                    facts.states.push((name, parsed));
                }
            }
            facts.has_container_uids = has("container_uids").await?;
            if facts.has_container_uids {
                let rows: Vec<(i64, String, String)> =
                    sqlx::query_as("SELECT uid, space_id, state FROM container_uids ORDER BY uid")
                        .fetch_all(&pool)
                        .await
                        .map_err(map_error)?;
                for (uid, space, state) in rows {
                    facts.container_uids.push(stored_uid(uid, &space, &state)?);
                }
            }
            Ok(Some(facts))
        }
        .await;
        super::close_pool(&pool).await;
        read
    }
}

/// The state of an id while its space exists.
pub(super) const IN_USE: &str = "in_use";
/// The state of an id from its space's deletion until its release.
pub(super) const BEING_RELEASED: &str = "releasing";

/// The statement of a space's deletion that moves its id to "being
/// released", in the same transaction (C125(1)).
const RELEASING: &str = "UPDATE container_uids SET state = 'releasing' WHERE space_id = ?";

fn stored_uid(uid: i64, space: &str, state: &str) -> StoreResult<StoredUid> {
    Ok(StoredUid {
        space: space
            .parse()
            .map_err(|_| corrupt("container_uids.space_id", space))?,
        uid: container_uid(uid)?,
        releasing: match state {
            IN_USE => false,
            BEING_RELEASED => true,
            other => return Err(corrupt("container_uids.state", other)),
        },
    })
}

async fn space_exists(conn: &mut sqlx::SqliteConnection, space: SpaceId) -> StoreResult<bool> {
    let found: Option<i64> = sqlx::query_scalar("SELECT 1 FROM spaces WHERE id = ?")
        .bind(space.to_string())
        .fetch_optional(&mut *conn)
        .await
        .map_err(map_error)?;
    Ok(found.is_some())
}

/// Refuses an act of a space's owner as a person on a space that a galaxy
/// owns (galaxies, GX-19), in the act's transaction. The caller read the
/// space before it moved.
pub(super) async fn refuse_of_a_galaxy(
    conn: &mut sqlx::SqliteConnection,
    id: &str,
) -> StoreResult<()> {
    let owned: Option<i64> =
        sqlx::query_scalar("SELECT 1 FROM spaces WHERE id = ? AND galaxy_id IS NOT NULL")
            .bind(id)
            .fetch_optional(&mut *conn)
            .await
            .map_err(map_error)?;
    match owned {
        Some(_) => Err(StoreError::Conflict),
        None => Ok(()),
    }
}

/// Refuses an act that was allowed under another owner than the space has
/// now: it moved after the caller read it.
pub(super) async fn refuse_another_owner(
    conn: &mut sqlx::SqliteConnection,
    id: &str,
    read: Owner,
) -> StoreResult<()> {
    let owner = fetch_opt(
        sqlx::query("SELECT owner_id, galaxy_id FROM spaces WHERE id = ?").bind(id.to_owned()),
        &mut *conn,
        owner_from,
    )
    .await?;
    match owner {
        Some(owner) if owner != read => Err(StoreError::Conflict),
        _ => Ok(()),
    }
}

/// Refuses the plain deletion of a space that holds a container-side id
/// (C132(1)): only a deletion that leaves rows of remains may delete it.
async fn refuse_held_uid(conn: &mut sqlx::SqliteConnection, space: &str) -> StoreResult<()> {
    let held: Option<i64> = sqlx::query_scalar("SELECT 1 FROM container_uids WHERE space_id = ?")
        .bind(space)
        .fetch_optional(&mut *conn)
        .await
        .map_err(map_error)?;
    if held.is_some() {
        return Err(StoreError::Invalid(
            "the space holds a container-side id: it is deleted only with its rows of remains",
        ));
    }
    Ok(())
}

/// The id the space holds, with whether it is being released.
async fn held_uid(
    conn: &mut sqlx::SqliteConnection,
    space: SpaceId,
) -> StoreResult<Option<(u32, bool)>> {
    let row: Option<(i64, String)> =
        sqlx::query_as("SELECT uid, state FROM container_uids WHERE space_id = ?")
            .bind(space.to_string())
            .fetch_optional(&mut *conn)
            .await
            .map_err(map_error)?;
    row.map(|(uid, state)| {
        let stored = stored_uid(uid, &space.to_string(), &state)?;
        Ok((stored.uid, stored.releasing))
    })
    .transpose()
}

/// The lowest id from `?1` to `?2` that is held by no space, in use or
/// being released, or NULL: the first of the range if it is free, else
/// the lowest held id in the range whose next id is free.
const LOWEST_FREE_UID: &str = "SELECT MIN(free) FROM (
        SELECT ?1 AS free WHERE NOT EXISTS (SELECT 1 FROM container_uids WHERE uid = ?1)
        UNION ALL
        SELECT held.uid + 1 FROM container_uids AS held
        WHERE held.uid >= ?1 AND held.uid < ?2
          AND NOT EXISTS (SELECT 1 FROM container_uids AS next WHERE next.uid = held.uid + 1)
    )";

pub(super) fn principal_columns(principal: Principal) -> (&'static str, String) {
    match principal {
        Principal::User(id) => ("user", id.to_string()),
        Principal::Group(id) => ("group", id.to_string()),
    }
}

fn access_rule_from(row: &SqliteRow) -> StoreResult<AccessRule> {
    let kind: String = get(row, "principal_kind")?;
    Ok(AccessRule {
        created_at: get(row, "created_at")?,
        space_id: parsed(row, "space_id")?,
        principal: match kind.as_str() {
            "user" => Principal::User(parsed(row, "principal_id")?),
            "group" => Principal::Group(parsed(row, "principal_id")?),
            _ => return Err(corrupt("principal_kind", &kind)),
        },
        role: SpaceRole::from_stored(&get::<String>(row, "role")?),
        galaxy_bound: get(row, "galaxy_bound")?,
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

const PUT_RULE: &str = "INSERT INTO access_rules (id, created_at, space_id, principal_kind,
        principal_id, role, galaxy_bound)
     VALUES (?, ?, ?, ?, ?, ?, ?)
     ON CONFLICT (space_id, principal_kind, principal_id) DO UPDATE
        SET role = excluded.role, galaxy_bound = excluded.galaxy_bound";
/// The rules that a list of rules replaces: a bound one stays, and is
/// replaced only by one that names its principal (DL-12).
const DELETE_UNBOUND_RULES: &str =
    "DELETE FROM access_rules WHERE space_id = ? AND galaxy_bound = 0";
const DELETE_BOUND_RULE: &str = "DELETE FROM access_rules
     WHERE space_id = ? AND principal_kind = ? AND principal_id = ? AND galaxy_bound = 1";

pub(super) fn put_rule(rule: &AccessRule) -> super::Query<'static> {
    let (kind, principal) = principal_columns(rule.principal);
    sqlx::query(PUT_RULE)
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

impl AccessRepo for SqliteStore {
    async fn list_access_rules(&self, space: SpaceId) -> StoreResult<Vec<AccessRule>> {
        fetch_list(
            sqlx::query(
                "SELECT * FROM access_rules WHERE space_id = ?
                 ORDER BY principal_kind DESC, principal_id",
            )
            .bind(space.to_string()),
            &self.readers,
            access_rule_from,
        )
        .await
    }

    async fn list_access_rules_of_user(&self, user: UserId) -> StoreResult<Vec<AccessRule>> {
        fetch_list(
            sqlx::query(
                "SELECT * FROM access_rules
                 WHERE (principal_kind = 'user' AND principal_id = ?1)
                    OR (principal_kind = 'group' AND principal_id IN
                        (SELECT group_id FROM group_members WHERE user_id = ?1))
                 ORDER BY space_id, principal_kind DESC, principal_id",
            )
            .bind(user.to_string()),
            &self.readers,
            access_rule_from,
        )
        .await
    }

    async fn put_access_rule(&self, rule: &AccessRule) -> StoreResult<()> {
        refuse_unknown_rules(std::slice::from_ref(rule))?;
        let custom = custom_keys(std::slice::from_ref(rule));
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        refuse_elsewhere(&mut tx, &rule.space_id.to_string()).await?;
        super::roles::require_custom_role(&mut tx, "space", &custom).await?;
        execute(put_rule(rule), &mut *tx).await?;
        tx.commit().await.map_err(map_error)
    }

    async fn delete_access_rule(&self, space: SpaceId, principal: Principal) -> StoreResult<()> {
        self.refuse_elsewhere(space).await?;
        let (kind, principal) = principal_columns(principal);
        execute(
            sqlx::query(
                "DELETE FROM access_rules
                 WHERE space_id = ? AND principal_kind = ? AND principal_id = ?",
            )
            .bind(space.to_string())
            .bind(kind)
            .bind(principal),
            &self.writer,
        )
        .await?;
        Ok(())
    }

    async fn replace_access_rules(&self, space: SpaceId, rules: &[AccessRule]) -> StoreResult<()> {
        refuse_unknown_rules(rules)?;
        if rules.iter().any(|rule| rule.space_id != space) {
            return Err(StoreError::Conflict);
        }
        let custom = custom_keys(rules);
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        refuse_elsewhere(&mut tx, &space.to_string()).await?;
        super::roles::require_custom_role(&mut tx, "space", &custom).await?;
        execute(
            sqlx::query(DELETE_UNBOUND_RULES).bind(space.to_string()),
            &mut *tx,
        )
        .await?;
        for rule in rules {
            execute(put_rule(rule), &mut *tx).await?;
        }
        tx.commit().await.map_err(map_error)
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
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        refuse_elsewhere(&mut tx, &id).await?;
        super::roles::require_custom_role(&mut tx, "space", &custom).await?;
        let stored = self.update_space_on(&mut tx, space).await?;
        execute(sqlx::query(DELETE_UNBOUND_RULES).bind(&id), &mut *tx).await?;
        for principal in end_bound {
            let (kind, principal) = principal_columns(*principal);
            execute(
                sqlx::query(DELETE_BOUND_RULE)
                    .bind(&id)
                    .bind(kind)
                    .bind(principal),
                &mut *tx,
            )
            .await?;
        }
        for rule in rules {
            execute(put_rule(rule), &mut *tx).await?;
        }
        execute(
            sqlx::query("DELETE FROM content_sessions WHERE space_id = ?").bind(&id),
            &mut *tx,
        )
        .await?;
        super::placement::raise_in(&mut tx, &id).await?;
        tx.commit().await.map_err(map_error)?;
        Ok(stored)
    }

    async fn secret(&self, space: SpaceId, name: &str) -> StoreResult<Option<Secret>> {
        fetch_opt(
            sqlx::query("SELECT * FROM secrets WHERE space_id = ? AND name = ?")
                .bind(space.to_string())
                .bind(name),
            &self.readers,
            secret_from,
        )
        .await
    }

    async fn list_secrets(&self, space: SpaceId) -> StoreResult<Vec<Secret>> {
        fetch_list(
            sqlx::query("SELECT * FROM secrets WHERE space_id = ? ORDER BY name")
                .bind(space.to_string()),
            &self.readers,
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
        self.secret_changes(space, std::slice::from_ref(change), now, true, None)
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
        self.secret_changes(space, changes, now, false, None).await
    }
}

impl SqliteStore {
    /// [`refuse_elsewhere`] for a write that is one statement on the
    /// writer. One process has the file, and it makes no owner unknown, so
    /// what is asked here holds for the write after it.
    pub(super) async fn refuse_elsewhere(&self, space: SpaceId) -> StoreResult<()> {
        let mut conn = self.writer.acquire().await.map_err(map_error)?;
        refuse_elsewhere(&mut conn, &space.to_string()).await
    }

    /// Applies the changes in one transaction and raises the revisions
    /// once. With `strict`, deleting a secret that is not set undoes all.
    async fn secret_changes(
        &self,
        space: SpaceId,
        changes: &[SecretChange],
        now: Millis,
        strict: bool,
        expect: Option<bool>,
    ) -> StoreResult<i64> {
        let space = space.to_string();
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        refuse_elsewhere(&mut tx, &space).await?;
        // The space's own revision rises too, so that a writer holding the
        // space as it was cannot store the old `secrets_revision` again.
        let secrets_revision: Option<i64> = sqlx::query_scalar(
            "UPDATE spaces SET secrets_revision = secrets_revision + 1,
                revision = revision + 1, updated_at = ?
             WHERE id = ?
             RETURNING secrets_revision",
        )
        .bind(now)
        .bind(&space)
        .fetch_optional(&mut *tx)
        .await
        .map_err(map_error)?;
        let Some(secrets_revision) = secrets_revision else {
            return Err(StoreError::NotFound);
        };
        // What the caller was shown of the secret, checked in this
        // transaction (DB-28 (2)); dropping it rolls the revisions back.
        if let Some(present) = expect {
            let name = match &changes[0] {
                SecretChange::Set { name, .. } | SecretChange::Delete { name } => name,
            };
            let found: Option<i64> =
                sqlx::query_scalar("SELECT 1 FROM secrets WHERE space_id = ? AND name = ?")
                    .bind(&space)
                    .bind(name)
                    .fetch_optional(&mut *tx)
                    .await
                    .map_err(map_error)?;
            if found.is_some() != present {
                return Err(StoreError::Conflict);
            }
        }
        for change in changes {
            match change {
                SecretChange::Set {
                    name,
                    key_id,
                    ciphertext,
                } => {
                    execute(
                        sqlx::query(
                            "INSERT INTO secrets (id, created_at, updated_at, revision, space_id,
                                name, key_id, ciphertext)
                             VALUES (?1, ?2, ?2, 1, ?3, ?4, ?5, ?6)
                             ON CONFLICT (space_id, name) DO UPDATE SET
                                updated_at = excluded.updated_at,
                                revision = secrets.revision + 1,
                                key_id = excluded.key_id,
                                ciphertext = excluded.ciphertext",
                        )
                        // Any unique text serves as the row's id; a secret
                        // is found by its space and name.
                        .bind(EventId::new().to_string())
                        .bind(now)
                        .bind(&space)
                        .bind(name)
                        .bind(key_id)
                        .bind(ciphertext),
                        &mut *tx,
                    )
                    .await?;
                }
                SecretChange::Delete { name } => {
                    let deleted = execute(
                        sqlx::query("DELETE FROM secrets WHERE space_id = ? AND name = ?")
                            .bind(&space)
                            .bind(name),
                        &mut *tx,
                    )
                    .await?;
                    if deleted == 0 && strict {
                        // Dropping the transaction undoes the space's
                        // revisions.
                        return Err(StoreError::NotFound);
                    }
                }
            }
        }
        // A secret set or deleted changes what a spec is built from.
        super::placement::raise_in(&mut tx, &space).await?;
        tx.commit().await.map_err(map_error)?;
        Ok(secrets_revision)
    }

    async fn space_on(&self, pool: &sqlx::SqlitePool, id: SpaceId) -> StoreResult<Option<Space>> {
        sqlx::query("SELECT * FROM spaces WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(pool)
            .await
            .map_err(map_error)?
            .as_ref()
            .map(space_from)
            .transpose()
    }
}

/// Before a space is deleted: its rows of rebuilds keep its name as it is
/// now, and in a running rebuild those still waiting or deploying are
/// skipped, so that the rebuild goes on without it.
async fn keep_rebuild_rows(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    id: &str,
) -> StoreResult<()> {
    execute(
        sqlx::query(
            "UPDATE rebuild_spaces
             SET space_name = (SELECT name FROM spaces WHERE spaces.id = rebuild_spaces.space_id)
             WHERE space_id = ?",
        )
        .bind(id.to_owned()),
        &mut **tx,
    )
    .await?;
    execute(
        sqlx::query(
            "UPDATE rebuild_spaces SET state = 'skipped', reason = ?
             WHERE space_id = ?
               AND state IN ('waiting', 'deploying')
               AND rebuild_id IN (SELECT id FROM rebuilds WHERE state = 'running')",
        )
        .bind(crate::model::REBUILD_SPACE_DELETED)
        .bind(id.to_owned()),
        &mut **tx,
    )
    .await?;
    Ok(())
}

/// [`SpaceRepo::delete_space_cascade`] in the caller's transaction:
/// `false`, and nothing deleted, when the space does not exist.
pub(crate) async fn delete_cascade_in(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    id: &str,
    revision: i64,
    leaving: Option<super::remains::Leaving>,
) -> StoreResult<bool> {
    refuse_elsewhere(tx, id).await?;
    let stored: Option<i64> = sqlx::query_scalar("SELECT revision FROM spaces WHERE id = ?")
        .bind(id)
        .fetch_optional(&mut **tx)
        .await
        .map_err(map_error)?;
    match stored {
        None => return Ok(false),
        Some(stored) if stored != revision => return Err(StoreError::Conflict),
        Some(_) => {}
    }
    // A space that holds a container-side id is deleted only with its rows
    // of remains, which hold the id until what it owns is gone (C132(1)).
    match leaving {
        Some(leaving) => super::remains::remains_of_cascade(tx, id, leaving).await?,
        None => refuse_held_uid(tx, id).await?,
    }
    keep_rebuild_rows(tx, id).await?;
    let now = leaving.map_or_else(clock_now, |leaving| leaving.since);
    super::volumes::remember_deleted(tx, id, now).await?;
    // In the order that leaves no row referring to a deleted one.
    for sql in [
        "DELETE FROM auth_codes WHERE space_id = ?",
        "DELETE FROM content_sessions WHERE space_id = ?",
        "DELETE FROM addresses WHERE space_id = ?",
        "DELETE FROM access_rules WHERE space_id = ?",
        "DELETE FROM secrets WHERE space_id = ?",
        "DELETE FROM sources WHERE space_id = ?",
        "DELETE FROM grants WHERE space_id = ?",
        "DELETE FROM space_integrations WHERE space_id = ?",
        "DELETE FROM space_hub WHERE space_id = ?",
        "DELETE FROM stray_units WHERE space_id = ?",
        "DELETE FROM schedules WHERE space_id = ?",
        "DELETE FROM space_mail WHERE space_id = ?",
        "DELETE FROM mail_outbox WHERE space_id = ?",
        "DELETE FROM space_hooks WHERE space_id = ?",
        "DELETE FROM notify_outbox WHERE space_id = ?",
        "DELETE FROM space_notify WHERE space_id = ?",
        "DELETE FROM mail_counts WHERE space_id = ?",
        "DELETE FROM foreign_bundles WHERE space_id = ?",
        "DELETE FROM changes WHERE space_id = ?",
        "DELETE FROM variant_outputs WHERE space_id = ?",
        "DELETE FROM variants_gone WHERE space_id = ?",
        "DELETE FROM outputs WHERE space_id = ?",
        "DELETE FROM deployments WHERE space_id = ?",
        "DELETE FROM runs WHERE space_id = ?",
        "DELETE FROM versions WHERE space_id = ?",
        "DELETE FROM bundles WHERE space_id = ?",
        "DELETE FROM environments WHERE private_space_id = ?",
        "DELETE FROM space_offers WHERE space_id = ?",
        "DELETE FROM volume_mounts WHERE space_id = ?",
        "DELETE FROM space_generated_values WHERE space_id = ?",
        "DELETE FROM cargo_cache_generations WHERE space_id = ?",
        RELEASING,
        "DELETE FROM spaces WHERE id = ?",
    ] {
        execute(sqlx::query(sql).bind(id), &mut **tx).await?;
    }
    super::placement::delete_of_space(tx, id).await?;
    Ok(true)
}
