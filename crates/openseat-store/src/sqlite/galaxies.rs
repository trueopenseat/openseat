//! `galaxies`, `galaxy_members` and `space_offers` (migration 40).
//!
//! Every write runs in one transaction of the one writer, so what it reads
//! is what it decides on. A row whose account or group is gone is nobody:
//! every statement that answers or counts members or owners asks for the
//! principal too. `MEMBER` does not. It reads the one row that a write is
//! about: the write of a member asks for the principal first, and a removal
//! takes such a row away.

use super::deploys::DEPLOYMENT_OVER;
use super::roles::{scalar, stored_role};
use super::spaces::{SPACE, principal_columns, put_rule, space_from};
use super::{
    Query, SqliteStore, corrupt, execute, fetch_list, fetch_opt, get, json, map_error, parsed,
    repeated_insert, unmatched,
};
use crate::model::{
    CHANGE_RUNS_AT_MOST_MS, Galaxy, GalaxyMember, IN_A_GALAXY, Millis, MountEnd, MoveEvents,
    MoveTo, MovedSpace, OfferEnd, Owner, Principal, Space, SpaceOffer, creators_rule,
    refuse_first_owner, refuse_more_spaces, refuse_no_galaxy, refuse_offer, refuse_second_offer,
};
use crate::repo::{GalaxyRepo, StoreError, StoreResult};
use openseat_types::api::galaxies::GalaxyCounts;
use openseat_types::galaxies::{GalaxyName, MAX_GALAXY_MEMBERS, reserved_prefix};
use openseat_types::id::{GalaxyId, GroupId, SpaceId, UserId};
use openseat_types::permissions::RoleKind;
use sqlx::SqliteConnection;
use sqlx::sqlite::SqliteRow;

const GALAXY: &str = "SELECT * FROM galaxies WHERE id = ?";
const OFFER: &str = "SELECT * FROM space_offers WHERE space_id = ?";
const DELETE_OFFER: &str = "DELETE FROM space_offers WHERE space_id = ?";
/// The offers that an account made of the spaces of a galaxy, taken away.
const OFFERS_OF_MAKER: &str = "DELETE FROM space_offers
     WHERE by_user = ?1 AND space_id IN (SELECT id FROM spaces WHERE galaxy_id = ?2)
     RETURNING *, (SELECT s.galaxy_id FROM spaces s WHERE s.id = space_id) AS galaxy_id";
/// The offers that an account made, or that were made to it, taken away.
const OFFERS_OF_ACCOUNT: &str = "DELETE FROM space_offers WHERE by_user = ?1 OR to_user = ?1
     RETURNING *, (SELECT s.galaxy_id FROM spaces s WHERE s.id = space_id) AS galaxy_id";
const MEMBER: &str = "SELECT * FROM galaxy_members
     WHERE galaxy_id = ? AND principal_kind = ? AND principal_id = ?";
/// Who controls the galaxy changed (GX-62).
const RAISE_CONTROL: &str =
    "UPDATE galaxies SET control_revision = control_revision + 1, updated_at = ? WHERE id = ?";

fn galaxy_from(row: &SqliteRow) -> StoreResult<Galaxy> {
    Ok(Galaxy {
        id: parsed(row, "id")?,
        created_at: get(row, "created_at")?,
        updated_at: get(row, "updated_at")?,
        revision: get(row, "revision")?,
        name: parsed(row, "name")?,
        title: get(row, "title")?,
        description: get(row, "description")?,
        settings: json(row, "settings")?,
        bounds: json(row, "bounds")?,
        control_revision: get(row, "control_revision")?,
    })
}

fn member_from(row: &SqliteRow) -> StoreResult<GalaxyMember> {
    let kind: String = get(row, "principal_kind")?;
    Ok(GalaxyMember {
        id: parsed(row, "id")?,
        created_at: get(row, "created_at")?,
        updated_at: get(row, "updated_at")?,
        revision: get(row, "revision")?,
        galaxy_id: parsed(row, "galaxy_id")?,
        principal: match kind.as_str() {
            "user" => Principal::User(parsed(row, "principal_id")?),
            "group" => Principal::Group(parsed(row, "principal_id")?),
            other => return Err(corrupt("principal_kind", other)),
        },
        role: get(row, "role")?,
        direct_owner: get(row, "direct_owner")?,
    })
}

fn named_from(row: &SqliteRow) -> StoreResult<(GalaxyId, GalaxyName)> {
    Ok((parsed(row, "id")?, parsed(row, "name")?))
}

fn offer_from(row: &SqliteRow) -> StoreResult<SpaceOffer> {
    Ok(SpaceOffer {
        space_id: parsed(row, "space_id")?,
        created_at: get(row, "created_at")?,
        updated_at: get(row, "updated_at")?,
        revision: get(row, "revision")?,
        to_user: parsed(row, "to_user")?,
        by_user: parsed(row, "by_user")?,
        expires_at: get(row, "expires_at")?,
    })
}

/// The names of [`GalaxyRepo::names_with_a_galaxys_prefix`].
const NAMES_WITH_A_PREFIX: &str = "SELECT s.name AS name FROM spaces s
     JOIN galaxies g ON substr(s.name, 1, length(g.name) + 2) = g.name || '--'
     UNION
     SELECT a.value AS name FROM addresses a
     JOIN galaxies g ON substr(a.value, 1, length(g.name) + 2) = g.name || '--'
     WHERE a.kind = 'alias'
     ORDER BY name";

impl SqliteStore {
    /// [`GalaxyRepo::names_with_a_galaxys_prefix`] of the database at
    /// `path`, which is only read: none for a database that does not exist
    /// or that has no galaxies yet.
    pub async fn read_names_with_a_galaxys_prefix(
        path: &std::path::Path,
    ) -> StoreResult<Vec<String>> {
        read_names(path, NAMES_WITH_A_PREFIX).await
    }

    /// The names of all galaxies of the database at `path`, in order, which
    /// is only read: none for a database that does not exist or that has no
    /// galaxies yet.
    pub async fn read_galaxy_names(path: &std::path::Path) -> StoreResult<Vec<String>> {
        read_names(path, "SELECT name FROM galaxies ORDER BY name").await
    }
}

/// The texts that `query` reads in the database at `path`, where that is one
/// that has galaxies.
async fn read_names(path: &std::path::Path, query: &'static str) -> StoreResult<Vec<String>> {
        if !path.is_file() {
            return Ok(Vec::new());
        }
        let options = super::options_for_check(path).map_err(StoreError::Unavailable)?;
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .map_err(map_error)?;
        let read = async {
            let has_table: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'galaxies'",
            )
            .fetch_one(&pool)
            .await
            .map_err(map_error)?;
            if has_table == 0 {
                return Ok(Vec::new());
            }
            sqlx::query_scalar(query)
                .fetch_all(&pool)
                .await
                .map_err(map_error)
        }
        .await;
        super::close_pool(&pool).await;
        read
}

impl GalaxyRepo for SqliteStore {
    async fn insert_galaxy(
        &self,
        galaxy: &Galaxy,
        owner: &GalaxyMember,
        max: u32,
    ) -> StoreResult<()> {
        refuse_first_owner(galaxy, owner)?;
        let id = galaxy.id.to_string();
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        let stored = fetch_opt(sqlx::query(GALAXY).bind(&id), &mut *tx, galaxy_from).await?;
        if stored.is_some() {
            return repeated_insert(stored, galaxy);
        }
        let held = scalar(&mut tx, sqlx::query("SELECT COUNT(*) AS n FROM galaxies")).await?;
        if held >= i64::from(max) {
            return Err(StoreError::TooMany);
        }
        // A custom domain is no label under the Hub's own domain.
        let taken = scalar(
            &mut tx,
            sqlx::query(
                "SELECT (SELECT COUNT(*) FROM spaces WHERE substr(name, 1, length(?1)) = ?1)
                  + (SELECT COUNT(*) FROM addresses
                     WHERE kind = 'alias' AND substr(value, 1, length(?1)) = ?1) AS n",
            )
            .bind(reserved_prefix(&galaxy.name)),
        )
        .await?;
        if taken > 0 {
            return Err(StoreError::AddressTaken);
        }
        if !principal_exists(&mut tx, owner.principal).await? {
            return Err(StoreError::NotFound);
        }
        execute(
            sqlx::query(
                "INSERT INTO galaxies (id, created_at, updated_at, revision, name, title,
                    description, settings, bounds, control_revision)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(&id)
            .bind(galaxy.created_at)
            .bind(galaxy.updated_at)
            .bind(galaxy.revision)
            .bind(galaxy.name.as_str())
            .bind(&galaxy.title)
            .bind(&galaxy.description)
            .bind(stored_json(&galaxy.settings))
            .bind(stored_json(&galaxy.bounds))
            .bind(galaxy.control_revision),
            &mut *tx,
        )
        .await?;
        insert_member(&mut tx, owner, galaxy.control_revision).await?;
        tx.commit().await.map_err(map_error)
    }

    async fn galaxy(&self, id: GalaxyId) -> StoreResult<Option<Galaxy>> {
        fetch_opt(
            sqlx::query(GALAXY).bind(id.to_string()),
            &self.readers,
            galaxy_from,
        )
        .await
    }

    async fn galaxy_by_name(&self, name: &str) -> StoreResult<Option<Galaxy>> {
        fetch_opt(
            sqlx::query("SELECT * FROM galaxies WHERE name = ?").bind(name),
            &self.readers,
            galaxy_from,
        )
        .await
    }

    async fn list_galaxies(&self) -> StoreResult<Vec<Galaxy>> {
        fetch_list(
            sqlx::query("SELECT * FROM galaxies ORDER BY name"),
            &self.readers,
            galaxy_from,
        )
        .await
    }

    async fn update_galaxy(&self, galaxy: &Galaxy) -> StoreResult<Galaxy> {
        let id = galaxy.id.to_string();
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        let changed = execute(
            sqlx::query(
                "UPDATE galaxies SET updated_at = ?, revision = revision + 1, title = ?,
                    description = ?, settings = ?, bounds = ?
                 WHERE id = ? AND revision = ?",
            )
            .bind(galaxy.updated_at)
            .bind(&galaxy.title)
            .bind(&galaxy.description)
            .bind(stored_json(&galaxy.settings))
            .bind(stored_json(&galaxy.bounds))
            .bind(&id)
            .bind(galaxy.revision),
            &mut *tx,
        )
        .await?;
        let stored = fetch_opt(sqlx::query(GALAXY).bind(&id), &mut *tx, galaxy_from).await?;
        match stored {
            Some(stored) if changed > 0 => {
                tx.commit().await.map_err(map_error)?;
                Ok(stored)
            }
            stored => Err(unmatched(stored)),
        }
    }

    async fn delete_galaxy(&self, id: GalaxyId, revision: i64) -> StoreResult<()> {
        let id = id.to_string();
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        match fetch_opt(sqlx::query(GALAXY).bind(&id), &mut *tx, galaxy_from).await? {
            None => return Ok(()),
            Some(stored) if stored.revision != revision => return Err(StoreError::Conflict),
            Some(_) => {}
        }
        for sql in [
            "DELETE FROM galaxy_members WHERE galaxy_id = ?",
            // Fails, and undoes the above, while a space or a volume refers
            // to the galaxy.
            "DELETE FROM galaxies WHERE id = ?",
        ] {
            execute(sqlx::query(sql).bind(&id), &mut *tx).await?;
        }
        tx.commit().await.map_err(map_error)
    }

    async fn galaxy_counts(&self, id: GalaxyId) -> StoreResult<GalaxyCounts> {
        let counts = fetch_opt(
            sqlx::query(
                "SELECT (SELECT COUNT(*) FROM spaces WHERE galaxy_id = ?1) AS spaces,
                    COUNT(*) AS volumes, COALESCE(SUM(quota_bytes), 0) AS quota_used
                 FROM galaxy_volumes WHERE galaxy_id = ?1",
            )
            .bind(id.to_string()),
            &self.readers,
            |row| {
                let count = |column| Ok(u64::try_from(get::<i64>(row, column)?).unwrap_or(0));
                Ok(GalaxyCounts {
                    spaces: count("spaces")?,
                    volumes: count("volumes")?,
                    quota_used: count("quota_used")?,
                })
            },
        )
        .await?;
        Ok(counts.unwrap_or_default())
    }

    async fn galaxy_members(&self, id: GalaxyId) -> StoreResult<Vec<GalaxyMember>> {
        fetch_list(
            sqlx::query(
                "SELECT m.* FROM galaxy_members m
                 LEFT JOIN users u ON m.principal_kind = 'user' AND u.id = m.principal_id
                 LEFT JOIN groups g ON m.principal_kind = 'group' AND g.id = m.principal_id
                 WHERE m.galaxy_id = ? AND (u.id IS NOT NULL OR g.id IS NOT NULL)
                 ORDER BY m.principal_kind DESC, m.principal_id",
            )
            .bind(id.to_string()),
            &self.readers,
            member_from,
        )
        .await
    }

    async fn put_galaxy_member(
        &self,
        member: &GalaxyMember,
        expected: i64,
        role_revision: i64,
    ) -> StoreResult<GalaxyMember> {
        let id = member.galaxy_id.to_string();
        let direct_owner = member.principal.owns_directly(&member.role);
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        if !principal_exists(&mut tx, member.principal).await? {
            return Err(StoreError::NotFound);
        }
        let galaxy = fetch_opt(sqlx::query(GALAXY).bind(&id), &mut *tx, galaxy_from)
            .await?
            .ok_or(StoreError::NotFound)?;
        match stored_role(&mut tx, RoleKind::Galaxy, &member.role).await? {
            None => return Err(StoreError::NotFound),
            Some(role) if role.revision != role_revision => return Err(StoreError::Conflict),
            Some(_) => {}
        }
        let before = stored_member(&mut tx, &id, member.principal).await?;
        if before.as_ref().map_or(0, |row| row.revision) != expected {
            return Err(StoreError::Conflict);
        }
        let after = match before {
            Some(before) if before.role == member.role => return Ok(before),
            Some(before) => {
                if !direct_owner {
                    refuse_last_owner(&mut tx, &id, &before).await?;
                }
                execute(
                    sqlx::query(
                        "UPDATE galaxy_members SET role = ?, direct_owner = ?, updated_at = ?,
                            revision = revision + 1 WHERE id = ?",
                    )
                    .bind(&member.role)
                    .bind(direct_owner)
                    .bind(member.updated_at)
                    .bind(before.id.to_string()),
                    &mut *tx,
                )
                .await?;
                GalaxyMember {
                    role: member.role.clone(),
                    direct_owner,
                    updated_at: member.updated_at,
                    revision: before.revision + 1,
                    ..before
                }
            }
            None => {
                let held = scalar(
                    &mut tx,
                    sqlx::query(
                        "SELECT COUNT(*) AS n FROM galaxy_members m
                         LEFT JOIN users u ON m.principal_kind = 'user' AND u.id = m.principal_id
                         LEFT JOIN groups g
                           ON m.principal_kind = 'group' AND g.id = m.principal_id
                         WHERE m.galaxy_id = ? AND (u.id IS NOT NULL OR g.id IS NOT NULL)",
                    )
                    .bind(&id),
                )
                .await?;
                if held >= i64::from(MAX_GALAXY_MEMBERS) {
                    return Err(StoreError::TooMany);
                }
                // It begins above every revision that a member of the galaxy
                // ever had, one that was removed too: each write of a member
                // raises both by one.
                let revision = galaxy.control_revision + 1;
                insert_member(&mut tx, member, revision).await?;
                GalaxyMember {
                    direct_owner,
                    revision,
                    ..member.clone()
                }
            }
        };
        execute(
            sqlx::query(RAISE_CONTROL).bind(member.updated_at).bind(&id),
            &mut *tx,
        )
        .await?;
        tx.commit().await.map_err(map_error)?;
        Ok(after)
    }

    async fn delete_galaxy_member(
        &self,
        galaxy: GalaxyId,
        principal: Principal,
        expected: i64,
        now: Millis,
    ) -> StoreResult<bool> {
        let id = galaxy.to_string();
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        let Some(member) = stored_member(&mut tx, &id, principal).await? else {
            return Ok(false);
        };
        if member.revision != expected {
            return Err(StoreError::Conflict);
        }
        refuse_last_owner(&mut tx, &id, &member).await?;
        execute(
            sqlx::query("DELETE FROM galaxy_members WHERE id = ?").bind(member.id.to_string()),
            &mut *tx,
        )
        .await?;
        if let Principal::User(maker) = principal {
            let made = sqlx::query(OFFERS_OF_MAKER)
                .bind(maker.to_string())
                .bind(&id);
            end_offers(&mut tx, made, OfferEnd::MakerRemoved, now).await?;
        }
        execute(sqlx::query(RAISE_CONTROL).bind(now).bind(&id), &mut *tx).await?;
        tx.commit().await.map_err(map_error)?;
        Ok(true)
    }

    async fn galaxy_roles_of_user(&self, user: UserId) -> StoreResult<Vec<(GalaxyId, String)>> {
        fetch_list(
            sqlx::query(
                "SELECT DISTINCT m.galaxy_id, m.role FROM galaxy_members m
                 JOIN users u ON u.id = ?
                 WHERE (m.principal_kind = 'user' AND m.principal_id = u.id)
                    OR (m.principal_kind = 'group' AND m.principal_id IN
                        (SELECT group_id FROM group_members WHERE user_id = u.id))
                 ORDER BY m.galaxy_id, m.role",
            )
            .bind(user.to_string()),
            &self.readers,
            |row| Ok((parsed(row, "galaxy_id")?, get(row, "role")?)),
        )
        .await
    }

    async fn galaxy_roles_of_group(&self, group: GroupId) -> StoreResult<Vec<(GalaxyId, String)>> {
        fetch_list(
            sqlx::query(
                "SELECT m.galaxy_id, m.role FROM galaxy_members m
                 JOIN groups g ON g.id = m.principal_id
                 WHERE m.principal_kind = 'group' AND m.principal_id = ?
                 ORDER BY m.galaxy_id",
            )
            .bind(group.to_string()),
            &self.readers,
            |row| Ok((parsed(row, "galaxy_id")?, get(row, "role")?)),
        )
        .await
    }

    async fn ownerless_galaxies(&self) -> StoreResult<Vec<(GalaxyId, GalaxyName)>> {
        fetch_list(
            sqlx::query(
                "SELECT g.id, g.name FROM galaxies g
                 WHERE NOT EXISTS (SELECT 1 FROM galaxy_members m
                     JOIN users u ON u.id = m.principal_id
                     WHERE m.galaxy_id = g.id AND m.principal_kind = 'user'
                       AND m.direct_owner = 1 AND u.disabled = 0)
                 ORDER BY g.name",
            ),
            &self.readers,
            named_from,
        )
        .await
    }

    async fn names_with_a_galaxys_prefix(&self) -> StoreResult<Vec<String>> {
        sqlx::query_scalar(NAMES_WITH_A_PREFIX)
            .fetch_all(&self.readers)
            .await
            .map_err(map_error)
    }

    async fn insert_space_in_galaxy(&self, space: &Space, creator: UserId) -> StoreResult<()> {
        // A version refers to its space, so none can be stored before it.
        if space.active_version_id.is_some() {
            return Err(StoreError::NotFound);
        }
        let galaxy = refuse_no_galaxy(space)?;
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        if !principal_exists(&mut tx, Principal::User(creator)).await? {
            return Err(StoreError::NotFound);
        }
        let galaxy = galaxy_in(&mut tx, galaxy).await?;
        if let Some(answer) = super::spaces::inserted_before(&mut tx, space).await? {
            return answer;
        }
        refuse_full(&mut tx, &galaxy).await?;
        super::spaces::insert_on(&mut tx, space).await?;
        let rule = creators_rule(space.id, creator, space.created_at);
        execute(put_rule(&rule), &mut *tx).await?;
        tx.commit().await.map_err(map_error)
    }

    async fn move_space(
        &self,
        space: SpaceId,
        revision: i64,
        to: MoveTo,
        now: Millis,
        events: &MoveEvents,
    ) -> StoreResult<MovedSpace> {
        let id = space.to_string();
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        let before = fetch_opt(sqlx::query(SPACE).bind(&id), &mut *tx, space_from)
            .await?
            .ok_or(StoreError::NotFound)?;
        before.owner.refuse_unknown()?;
        let owner = match to {
            MoveTo::Galaxy(galaxy) => {
                if before.owner.user().is_none() {
                    return Err(if before.revision == revision {
                        StoreError::Invalid(IN_A_GALAXY)
                    } else {
                        StoreError::Conflict
                    });
                }
                let galaxy = galaxy_in(&mut tx, galaxy).await?;
                if before.revision != revision {
                    return Err(StoreError::Conflict);
                }
                refuse_owner_attachments(&mut tx, &id).await?;
                refuse_full(&mut tx, &galaxy).await?;
                Owner::Galaxy(galaxy.id)
            }
            MoveTo::Offered(account) => {
                let offer = fetch_opt(sqlx::query(OFFER).bind(&id), &mut *tx, offer_from).await?;
                refuse_offer(offer.as_ref(), &before.owner, account, now)?;
                if before.revision != revision {
                    return Err(StoreError::Conflict);
                }
                Owner::User(account)
            }
        };
        if work_under_way(&mut tx, &id, now).await? {
            return Err(StoreError::InProgress);
        }
        super::spaces::refuse_taken_external(&mut tx, &owner, before.external.as_ref()).await?;
        let (owner_id, galaxy_id) = owner.columns()?;
        execute(
            sqlx::query(
                "UPDATE spaces SET owner_id = ?, galaxy_id = ?, updated_at = ?,
                    revision = revision + 1
                 WHERE id = ?",
            )
            .bind(owner_id)
            .bind(galaxy_id)
            .bind(now)
            .bind(&id),
            &mut *tx,
        )
        .await?;
        let ended_grants = execute(
            sqlx::query("DELETE FROM grants WHERE space_id = ?").bind(&id),
            &mut *tx,
        )
        .await?;
        // Everyone's access is decided again, as after `write_access`.
        execute(
            sqlx::query("DELETE FROM content_sessions WHERE space_id = ?").bind(&id),
            &mut *tx,
        )
        .await?;
        super::hub_socket::end_approval(&mut tx, &id).await?;
        super::hub_socket::end_self_access(&mut tx, &id).await?;
        let suspended = super::notify::suspend_for_owner_change(&mut tx, &id, now).await?;
        super::events::insert_in(&mut tx, &events.moved).await?;
        if suspended {
            super::events::insert_in(&mut tx, &events.suspended).await?;
        }
        let mut ended_mounts = Vec::new();
        if let (MoveTo::Galaxy(_), Some(former)) = (to, before.owner.user()) {
            execute(put_rule(&creators_rule(space, former, now)), &mut *tx).await?;
        } else {
            ended_mounts = fetch_list(
                sqlx::query(
                    "SELECT volume_id FROM volume_mounts WHERE space_id = ? ORDER BY volume_id",
                )
                .bind(&id),
                &mut *tx,
                |row| parsed(row, "volume_id"),
            )
            .await?;
            for sql in [
                "DELETE FROM access_rules WHERE space_id = ? AND galaxy_bound = 1",
                DELETE_OFFER,
            ] {
                execute(sqlx::query(sql).bind(&id), &mut *tx).await?;
            }
        }
        // A spec is built from the owner too (GX-64).
        super::placement::raise_in(&mut tx, &id).await?;
        if !ended_mounts.is_empty() {
            super::volumes::remember(&mut tx, &id, None, now, MountEnd::Left).await?;
            execute(
                sqlx::query("DELETE FROM volume_mounts WHERE space_id = ?").bind(&id),
                &mut *tx,
            )
            .await?;
        }
        let stored = fetch_opt(sqlx::query(SPACE).bind(&id), &mut *tx, space_from)
            .await?
            .ok_or(StoreError::NotFound)?;
        tx.commit().await.map_err(map_error)?;
        Ok(MovedSpace {
            space: stored,
            from: before.owner,
            ended_grants,
            ended_mounts,
            suspended,
        })
    }

    async fn put_offer(&self, offer: &SpaceOffer) -> StoreResult<()> {
        let id = offer.space_id.to_string();
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        if !principal_exists(&mut tx, Principal::User(offer.to_user)).await? {
            return Err(StoreError::NotFound);
        }
        let space = fetch_opt(sqlx::query(SPACE).bind(&id), &mut *tx, space_from)
            .await?
            .ok_or(StoreError::NotFound)?;
        space.owner.refuse_unknown()?;
        let stored = fetch_opt(sqlx::query(OFFER).bind(&id), &mut *tx, offer_from).await?;
        if !refuse_second_offer(&space.owner, stored.as_ref(), offer)? {
            return Ok(());
        }
        execute(sqlx::query(DELETE_OFFER).bind(&id), &mut *tx).await?;
        execute(
            sqlx::query(
                "INSERT INTO space_offers (space_id, created_at, updated_at, revision, to_user,
                    by_user, expires_at)
                 VALUES (?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(&id)
            .bind(offer.created_at)
            .bind(offer.updated_at)
            .bind(offer.revision)
            .bind(offer.to_user.to_string())
            .bind(offer.by_user.to_string())
            .bind(offer.expires_at),
            &mut *tx,
        )
        .await?;
        tx.commit().await.map_err(map_error)
    }

    async fn delete_offer(
        &self,
        space: SpaceId,
        read: Option<&SpaceOffer>,
    ) -> StoreResult<Option<SpaceOffer>> {
        let id = space.to_string();
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        super::spaces::refuse_elsewhere(&mut tx, &id).await?;
        let stored = fetch_opt(sqlx::query(OFFER).bind(&id), &mut *tx, offer_from).await?;
        if read.is_some_and(|read| stored.as_ref() != Some(read)) {
            return Ok(None);
        }
        execute(sqlx::query(DELETE_OFFER).bind(&id), &mut *tx).await?;
        tx.commit().await.map_err(map_error)?;
        Ok(stored)
    }

    async fn offer(&self, space: SpaceId) -> StoreResult<Option<SpaceOffer>> {
        fetch_opt(
            sqlx::query(OFFER).bind(space.to_string()),
            &self.readers,
            offer_from,
        )
        .await
    }

    async fn offers_to(&self, user: UserId, now: Millis) -> StoreResult<Vec<SpaceOffer>> {
        fetch_list(
            sqlx::query(
                "SELECT * FROM space_offers WHERE to_user = ? AND expires_at > ?
                 ORDER BY created_at, space_id",
            )
            .bind(user.to_string())
            .bind(now),
            &self.readers,
            offer_from,
        )
        .await
    }

    async fn offers_in(&self, galaxy: GalaxyId, now: Millis) -> StoreResult<Vec<SpaceOffer>> {
        fetch_list(
            sqlx::query(
                "SELECT * FROM space_offers WHERE expires_at > ?
                 AND space_id IN (SELECT id FROM spaces WHERE galaxy_id = ?)
                 ORDER BY created_at, space_id",
            )
            .bind(now)
            .bind(galaxy.to_string()),
            &self.readers,
            offer_from,
        )
        .await
    }
}

/// Whether a deployment, a change or a move of the backend of a space is
/// under way at `now`.
pub(super) async fn work_under_way(
    conn: &mut SqliteConnection,
    space: &str,
    now: Millis,
) -> StoreResult<bool> {
    let busy = fetch_opt(
        sqlx::query(&format!(
            "SELECT 1 WHERE EXISTS (SELECT 1 FROM deployments
                     WHERE space_id = ?1 AND NOT {DEPLOYMENT_OVER})
                    OR EXISTS (SELECT 1 FROM changes
                     WHERE space_id = ?1 AND state NOT IN ('succeeded', 'failed')
                       AND updated_at > ?2)
                    OR EXISTS (SELECT 1 FROM rebuild_spaces
                     WHERE space_id = ?1 AND state = 'deploying' AND phase IS NOT NULL)"
        ))
        .bind(space)
        .bind(now - CHANGE_RUNS_AT_MOST_MS),
        &mut *conn,
        |_| Ok(()),
    )
    .await?;
    Ok(busy.is_some())
}

pub(super) async fn galaxy_in(conn: &mut SqliteConnection, id: GalaxyId) -> StoreResult<Galaxy> {
    fetch_opt(
        sqlx::query(GALAXY).bind(id.to_string()),
        &mut *conn,
        galaxy_from,
    )
    .await?
    .ok_or(StoreError::NotFound)
}

/// Refuses one more space in the galaxy (GX-49).
async fn refuse_full(conn: &mut SqliteConnection, galaxy: &Galaxy) -> StoreResult<()> {
    let held = scalar(
        conn,
        sqlx::query("SELECT COUNT(*) AS n FROM spaces WHERE galaxy_id = ?")
            .bind(galaxy.id.to_string()),
    )
    .await?;
    refuse_more_spaces(galaxy, held)
}

/// Refuses to give a galaxy a space with integrations attached as its owner,
/// and names them (GX-17).
async fn refuse_owner_attachments(conn: &mut SqliteConnection, space: &str) -> StoreResult<()> {
    let names: Vec<String> = sqlx::query_scalar(
        "SELECT i.name FROM space_integrations a
         JOIN integrations i ON i.id = a.integration_id
         WHERE a.space_id = ? AND a.attached_as = 'owner' ORDER BY i.name",
    )
    .bind(space)
    .fetch_all(&mut *conn)
    .await
    .map_err(map_error)?;
    if names.is_empty() {
        Ok(())
    } else {
        Err(StoreError::OwnerAttachments(names))
    }
}

/// What a galaxy's row holds as JSON.
fn stored_json<T: serde::Serialize>(value: &T) -> String {
    serde_json::to_string(value).expect("a galaxy's values serialise to JSON")
}

/// Stores the new row of a member. The store says who is a direct owner.
async fn insert_member(
    conn: &mut SqliteConnection,
    member: &GalaxyMember,
    revision: i64,
) -> StoreResult<u64> {
    let (kind, principal) = principal_columns(member.principal);
    execute(
        sqlx::query(
            "INSERT INTO galaxy_members (id, created_at, updated_at, revision, galaxy_id,
                principal_kind, principal_id, role, direct_owner)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(member.id.to_string())
        .bind(member.created_at)
        .bind(member.updated_at)
        .bind(revision)
        .bind(member.galaxy_id.to_string())
        .bind(kind)
        .bind(principal)
        .bind(&member.role)
        .bind(member.principal.owns_directly(&member.role)),
        &mut *conn,
    )
    .await
}

async fn stored_member(
    conn: &mut SqliteConnection,
    galaxy: &str,
    principal: Principal,
) -> StoreResult<Option<GalaxyMember>> {
    let (kind, principal) = principal_columns(principal);
    fetch_opt(
        sqlx::query(MEMBER).bind(galaxy).bind(kind).bind(principal),
        &mut *conn,
        member_from,
    )
    .await
}

async fn principal_exists(conn: &mut SqliteConnection, principal: Principal) -> StoreResult<bool> {
    let (sql, id) = match principal {
        Principal::User(id) => (
            "SELECT COUNT(*) AS n FROM users WHERE id = ?",
            id.to_string(),
        ),
        Principal::Group(id) => (
            "SELECT COUNT(*) AS n FROM groups WHERE id = ?",
            id.to_string(),
        ),
    };
    Ok(scalar(conn, sqlx::query(sql).bind(id)).await? > 0)
}

/// Refuses to take `owner` from the last enabled account that holds it
/// directly in the galaxy.
async fn refuse_last_owner(
    conn: &mut SqliteConnection,
    galaxy: &str,
    member: &GalaxyMember,
) -> StoreResult<()> {
    if !member.direct_owner {
        return Ok(());
    }
    let (_, principal) = principal_columns(member.principal);
    let last = scalar(
        conn,
        sqlx::query(
            "SELECT COUNT(*) AS n FROM users u WHERE u.id = ?2 AND u.disabled = 0
               AND NOT EXISTS (SELECT 1 FROM galaxy_members m
                   JOIN users o ON o.id = m.principal_id
                   WHERE m.galaxy_id = ?1 AND m.principal_kind = 'user'
                     AND m.direct_owner = 1 AND o.disabled = 0 AND o.id <> u.id)",
        )
        .bind(galaxy)
        .bind(principal),
    )
    .await?;
    if last > 0 {
        return Err(StoreError::LastOwner);
    }
    Ok(())
}

/// The offers that an account made, or that were made to it, end with it.
pub(super) async fn end_offers_of(conn: &mut SqliteConnection, account: &str) -> StoreResult<()> {
    let now = super::members::now_ms();
    let theirs = sqlx::query(OFFERS_OF_ACCOUNT).bind(account);
    end_offers(conn, theirs, OfferEnd::AccountDeleted, now).await
}

/// Takes the offers away that `taken` answers, and writes the event of each.
async fn end_offers(
    conn: &mut SqliteConnection,
    taken: Query<'_>,
    why: OfferEnd,
    now: Millis,
) -> StoreResult<()> {
    let ended = fetch_list(taken, &mut *conn, |row| {
        let galaxy: Option<String> = get(row, "galaxy_id")?;
        Ok((offer_from(row)?, galaxy.and_then(|id| id.parse().ok())))
    })
    .await?;
    for (offer, galaxy) in ended {
        super::events::insert_in(conn, &offer.event(galaxy, Some(why), now)).await?;
    }
    Ok(())
}

/// The account or the group leaves its galaxies: their control revisions
/// move. Answers those that have no enabled direct owner now and had this
/// one, by name. The row of the principal is still there.
pub(super) async fn leave_galaxies(
    conn: &mut SqliteConnection,
    kind: &'static str,
    id: &str,
) -> StoreResult<Vec<(GalaxyId, GalaxyName)>> {
    let lost = fetch_list(
        sqlx::query(
            "SELECT g.id, g.name FROM galaxies g
             JOIN galaxy_members m ON m.galaxy_id = g.id
             JOIN users u ON u.id = m.principal_id
             WHERE m.principal_kind = 'user' AND ?1 = 'user' AND m.principal_id = ?2
               AND m.direct_owner = 1 AND u.disabled = 0
               AND NOT EXISTS (SELECT 1 FROM galaxy_members n
                   JOIN users o ON o.id = n.principal_id
                   WHERE n.galaxy_id = g.id AND n.principal_kind = 'user'
                     AND n.direct_owner = 1 AND o.disabled = 0 AND o.id <> u.id)
             ORDER BY g.name",
        )
        .bind(kind)
        .bind(id),
        &mut *conn,
        named_from,
    )
    .await?;
    for sql in [
        "UPDATE galaxies SET control_revision = control_revision + 1
         WHERE id IN (SELECT galaxy_id FROM galaxy_members
                      WHERE principal_kind = ? AND principal_id = ?)",
        "DELETE FROM galaxy_members WHERE principal_kind = ? AND principal_id = ?",
    ] {
        execute(sqlx::query(sql).bind(kind).bind(id), &mut *conn).await?;
    }
    Ok(lost)
}

/// A galaxy role changes: the control revision of every galaxy where it is
/// held moves (GX-62).
pub(super) async fn raise_where_held(
    conn: &mut SqliteConnection,
    role: &str,
    now: Millis,
) -> StoreResult<()> {
    execute(
        sqlx::query(
            "UPDATE galaxies SET control_revision = control_revision + 1, updated_at = ?
             WHERE id IN (SELECT galaxy_id FROM galaxy_members WHERE role = ?)",
        )
        .bind(now)
        .bind(role),
        &mut *conn,
    )
    .await?;
    Ok(())
}

/// The permissions of a space role change: the control revision moves of every
/// galaxy where an account or a group holds a galaxy role that gives it, since
/// others may then control the code of the galaxy's spaces (GX-62).
pub(super) async fn raise_where_given(
    conn: &mut SqliteConnection,
    space_role: &str,
    now: Millis,
) -> StoreResult<()> {
    execute(
        sqlx::query(
            "UPDATE galaxies SET control_revision = control_revision + 1, updated_at = ?
             WHERE id IN (SELECT galaxy_id FROM galaxy_members WHERE role IN
                (SELECT key FROM roles WHERE kind = 'galaxy' AND space_role = ?))",
        )
        .bind(now)
        .bind(space_role),
        &mut *conn,
    )
    .await?;
    Ok(())
}

/// Refuses a space's name or an alias that begins with a galaxy's name and
/// `--` (GX-77).
pub(super) async fn refuse_reserved(conn: &mut SqliteConnection, name: &str) -> StoreResult<()> {
    // No galaxy's name holds `--`, so only what stands before the first one
    // can be one.
    let Some((galaxy, _)) = name.split_once("--") else {
        return Ok(());
    };
    let held = scalar(
        conn,
        sqlx::query("SELECT COUNT(*) AS n FROM galaxies WHERE name = ?").bind(galaxy),
    )
    .await?;
    if held > 0 {
        return Err(StoreError::AddressTaken);
    }
    Ok(())
}
