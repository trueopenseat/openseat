//! `galaxies`, `galaxy_members` and `space_offers` (migration 40).
//!
//! The order of the locks, for the writes of this file, and for those of an
//! account and of `insert_space`: the guard of the roles (`roles::ROLES`),
//! the row of the account or the group, the rows of the galaxies in the
//! order of their ids, the row of the space, and what is left to each write
//! after them. A space takes a place of its galaxy's `max_spaces` only under
//! the galaxy's lock; it leaves one under its own alone, which can only make
//! room. `GALAXIES` is taken by `insert_galaxy` before the row of the
//! account, and by the writes of a name after the row that is their guard;
//! these two alone never wait on each other, since `insert_galaxy` holds the
//! account's row in a way that goes with theirs.
//!
//! The volumes of a galaxy have a guard of their own, `volumes::VOLUMES`, that
//! comes before the galaxy's row. The row of a volume comes after those of the
//! galaxy and the space, and before the space's placement row.
//!
//! Some writes that are older than galaxies lock the space first: before
//! `ROLES` in `put_access_rule`, `replace_access_rules` and `write_access`,
//! and before the row of an account in `put_grant` and `insert_hook`. With
//! three writers at once these can wait on each other in a cycle. That is
//! rare. The database then ends one of them with `40P01`, having written
//! nothing of it, and `with_retry!` runs it again.
//!
//! A row whose account or group is gone is nobody: every statement that
//! answers or counts members or owners asks for the principal too. `MEMBER`
//! does not. It reads the one row that a write is about: the write of a
//! member holds the principal first, and a removal takes such a row away.

use super::deploys::{DEPLOYMENT_BUSY, busy_from};
use super::roles::{ROLES, stored_role};
use super::spaces::{LOCK_SPACE, SPACE, principal_columns, put_rule, space_from};
use super::tx::{End, Tx, TxResult};
use super::{PgStore, Query, corrupt, get, json, parsed, repeated_insert, sql, unmatched};
use crate::model::{
    CHANGE_RUNS_AT_MOST_MS, Galaxy, GalaxyMember, IN_A_GALAXY, Millis, MountEnd, MoveEvents,
    MoveTo, MovedSpace, OfferEnd, Owner, Principal, Space, SpaceOffer, creators_rule,
    refuse_first_owner, refuse_more_spaces, refuse_no_galaxy, refuse_offer, refuse_second_offer,
};
use crate::repo::{GalaxyRepo, SpaceRepo, StoreError, StoreResult};
use openseat_types::api::galaxies::GalaxyCounts;
use openseat_types::galaxies::{GalaxyName, MAX_GALAXY_MEMBERS, reserved_prefix};
use openseat_types::id::{GalaxyId, GroupId, SpaceId, UserId};
use sqlx::postgres::PgRow;

/// The scope of the advisory guard of `insert_galaxy` (kind K): the set of
/// the galaxies' names, and with it every name of a space and every alias
/// that holds `--` (GX-77). A write of such a name takes it shared, so that
/// a galaxy and a space never take one prefix at once.
pub(crate) const GALAXIES: (&str, &str) = ("galaxies", "");
/// The guard of a decision over a galaxy's members (kind O).
pub(crate) const LOCK_GALAXY: &str = "SELECT id FROM galaxies WHERE id = $1 FOR NO KEY UPDATE";
/// The guard of `delete_galaxy` (kind P): `FOR UPDATE` also holds back
/// every new row that would refer to it.
pub(crate) const LOCK_GALAXY_TO_DELETE: &str = "SELECT id FROM galaxies WHERE id = $1 FOR UPDATE";
/// The account or the group that a write names: it stays until this commits.
/// The guard of the writes that name an account and go on to a galaxy or a
/// space (kind O).
pub(crate) const HOLD_USER: &str = "SELECT id FROM users WHERE id = $1 FOR KEY SHARE";
const HOLD_GROUP: &str = "SELECT id FROM groups WHERE id = $1 FOR KEY SHARE";
/// The galaxies a principal is a member of, in the order of their ids.
const LOCK_GALAXIES_OF_PRINCIPAL: &str = "SELECT id FROM galaxies
     WHERE id IN (SELECT galaxy_id FROM galaxy_members
                  WHERE principal_kind = $1 AND principal_id = $2)
     ORDER BY id FOR NO KEY UPDATE";
/// The galaxies where a role is held, in the order of their ids.
const LOCK_GALAXIES_OF_ROLE: &str = "SELECT id FROM galaxies
     WHERE id IN (SELECT galaxy_id FROM galaxy_members WHERE role = $1)
     ORDER BY id FOR NO KEY UPDATE";

/// The galaxies where a galaxy role that gives a space role is held, locked
/// in the same order.
const LOCK_GALAXIES_OF_SPACE_ROLE: &str = "SELECT id FROM galaxies
     WHERE id IN (SELECT galaxy_id FROM galaxy_members WHERE role IN
        (SELECT key FROM roles WHERE kind = 'galaxy' AND space_role = $1))
     ORDER BY id FOR NO KEY UPDATE";

/// Whether a change of a space or a move of its backend is under way: a
/// change written after `$2` that has not ended, and a move that has a phase
/// stored, which is so until its data is in one place again.
const WORK_UNDER_WAY: &str = "SELECT EXISTS (SELECT 1 FROM changes
         WHERE space_id = $1 AND state NOT IN ('succeeded', 'failed') AND updated_at > $2)
     OR EXISTS (SELECT 1 FROM rebuild_spaces
         WHERE space_id = $1 AND state = 'deploying' AND phase IS NOT NULL) AS busy";

const GALAXY: &str = "SELECT * FROM galaxies WHERE id = $1";
const OFFER: &str = "SELECT * FROM space_offers WHERE space_id = $1";
const DELETE_OFFER: &str = "DELETE FROM space_offers WHERE space_id = $1";
/// The offers that an account made of the spaces of a galaxy, taken away.
const OFFERS_OF_MAKER: &str = "DELETE FROM space_offers
     WHERE by_user = $1 AND space_id IN (SELECT id FROM spaces WHERE galaxy_id = $2)
     RETURNING *, (SELECT s.galaxy_id FROM spaces s WHERE s.id = space_id) AS galaxy_id";
/// The offers that an account made, or that were made to it, taken away.
const OFFERS_OF_ACCOUNT: &str = "DELETE FROM space_offers WHERE by_user = $1 OR to_user = $1
     RETURNING *, (SELECT s.galaxy_id FROM spaces s WHERE s.id = space_id) AS galaxy_id";
const MEMBER: &str = "SELECT * FROM galaxy_members
     WHERE galaxy_id = $1 AND principal_kind = $2 AND principal_id = $3";
/// Who controls the galaxy changed (GX-62).
const RAISE_CONTROL: &str =
    "UPDATE galaxies SET control_revision = control_revision + 1, updated_at = $1 WHERE id = $2";
const INSERT_MEMBER: &str = "INSERT INTO galaxy_members (id, created_at, updated_at, revision,
        galaxy_id, principal_kind, principal_id, role, direct_owner)
     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)";

fn galaxy_from(row: &PgRow) -> StoreResult<Galaxy> {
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

fn member_from(row: &PgRow) -> StoreResult<GalaxyMember> {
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
            _ => return Err(corrupt("principal_kind")),
        },
        role: get(row, "role")?,
        direct_owner: get(row, "direct_owner")?,
    })
}

fn named_from(row: &PgRow) -> StoreResult<(GalaxyId, GalaxyName)> {
    Ok((parsed(row, "id")?, parsed(row, "name")?))
}

fn offer_from(row: &PgRow) -> StoreResult<SpaceOffer> {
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

fn number(row: &PgRow) -> StoreResult<i64> {
    get(row, "n")
}

impl GalaxyRepo for PgStore {
    async fn insert_galaxy(
        &self,
        galaxy: &Galaxy,
        owner: &GalaxyMember,
        max: u32,
    ) -> StoreResult<()> {
        refuse_first_owner(galaxy, owner)?;
        let id = galaxy.id.to_string();
        with_retry!(self, "insert_galaxy", |tx| {
            tx.guard_keys(&[GALAXIES]).await?;
            if let Some(stored) = tx.optional(sql(GALAXY).bind(&id), galaxy_from).await? {
                return Ok(End::Rollback(repeated_insert(Some(stored), galaxy)));
            }
            let held = tx
                .one(sql("SELECT COUNT(*) AS n FROM galaxies"), number)
                .await?;
            if held >= i64::from(max) {
                return Err(StoreError::TooMany.into());
            }
            // A custom domain is no label under the Hub's own domain.
            let taken = tx
                .one(
                    sql(
                        "SELECT (SELECT COUNT(*) FROM spaces WHERE starts_with(name, $1))
                          + (SELECT COUNT(*) FROM addresses
                             WHERE kind = 'alias' AND starts_with(value, $1)) AS n",
                    )
                    .bind(reserved_prefix(&galaxy.name)),
                    number,
                )
                .await?;
            if taken > 0 {
                return Err(StoreError::AddressTaken.into());
            }
            if !hold_principal(tx, owner.principal).await? {
                return Err(StoreError::NotFound.into());
            }
            tx.execute(
                sql(
                    "INSERT INTO galaxies (id, created_at, updated_at, revision, name, title,
                        description, settings, bounds, control_revision)
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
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
            )
            .await?;
            tx.execute(insert_member(owner, galaxy.control_revision))
                .await?;
            Ok(End::Commit(Ok(())))
        })?
    }

    async fn galaxy(&self, id: GalaxyId) -> StoreResult<Option<Galaxy>> {
        self.fetch_opt(sql(GALAXY).bind(id.to_string()), galaxy_from)
            .await
    }

    async fn galaxy_by_name(&self, name: &str) -> StoreResult<Option<Galaxy>> {
        self.fetch_opt(
            sql("SELECT * FROM galaxies WHERE name = $1").bind(name),
            galaxy_from,
        )
        .await
    }

    async fn list_galaxies(&self) -> StoreResult<Vec<Galaxy>> {
        self.fetch_list(sql("SELECT * FROM galaxies ORDER BY name"), galaxy_from)
            .await
    }

    async fn update_galaxy(&self, galaxy: &Galaxy) -> StoreResult<Galaxy> {
        let id = galaxy.id.to_string();
        with_retry!(self, "update_galaxy", |tx| {
            let stored = tx
                .optional(
                    sql(
                        "UPDATE galaxies SET updated_at = $1, revision = revision + 1, title = $2,
                            description = $3, settings = $4, bounds = $5
                         WHERE id = $6 AND revision = $7
                         RETURNING *",
                    )
                    .bind(galaxy.updated_at)
                    .bind(&galaxy.title)
                    .bind(&galaxy.description)
                    .bind(stored_json(&galaxy.settings))
                    .bind(stored_json(&galaxy.bounds))
                    .bind(&id)
                    .bind(galaxy.revision),
                    galaxy_from,
                )
                .await?;
            match stored {
                Some(stored) => Ok(End::Commit(stored)),
                None => {
                    let stored = tx.optional(sql(GALAXY).bind(&id), galaxy_from).await?;
                    Err(unmatched(stored).into())
                }
            }
        })
    }

    async fn delete_galaxy(&self, id: GalaxyId, revision: i64) -> StoreResult<()> {
        let id = id.to_string();
        with_retry!(self, "delete_galaxy", |tx| {
            tx.guard_row(sql(LOCK_GALAXY_TO_DELETE).bind(&id)).await?;
            match tx.optional(sql(GALAXY).bind(&id), galaxy_from).await? {
                None => return Ok(End::Rollback(())),
                Some(stored) if stored.revision != revision => {
                    return Err(StoreError::Conflict.into());
                }
                Some(_) => {}
            }
            for text in [
                "DELETE FROM galaxy_members WHERE galaxy_id = $1",
                // Fails, and undoes the above, while a space or a volume refers
                // to the galaxy.
                "DELETE FROM galaxies WHERE id = $1",
            ] {
                tx.execute(sql(text).bind(&id)).await?;
            }
            Ok(End::Commit(()))
        })
    }

    async fn galaxy_counts(&self, id: GalaxyId) -> StoreResult<GalaxyCounts> {
        let counts = self
            .fetch_opt(
                sql(
                    "SELECT (SELECT COUNT(*) FROM spaces WHERE galaxy_id = $1) AS spaces,
                        COUNT(*) AS volumes,
                        COALESCE(SUM(quota_bytes), 0)::bigint AS quota_used
                     FROM galaxy_volumes WHERE galaxy_id = $1",
                )
                .bind(id.to_string()),
                |row| {
                    let count =
                        |column| Ok(u64::try_from(get::<i64, _>(row, column)?).unwrap_or(0));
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
        self.fetch_list(
            sql("SELECT m.* FROM galaxy_members m
                 LEFT JOIN users u ON m.principal_kind = 'user' AND u.id = m.principal_id
                 LEFT JOIN groups g ON m.principal_kind = 'group' AND g.id = m.principal_id
                 WHERE m.galaxy_id = $1 AND (u.id IS NOT NULL OR g.id IS NOT NULL)
                 ORDER BY m.principal_kind DESC, m.principal_id")
            .bind(id.to_string()),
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
        let (kind, principal) = principal_columns(member.principal);
        let direct_owner = member.principal.owns_directly(&member.role);
        with_retry!(self, "put_galaxy_member", |tx| {
            // The guard of the roles before the galaxy's: a write of a role
            // holds it alone and then locks the galaxies where it is held.
            tx.guard_keys_shared(&[ROLES]).await?;
            if !hold_principal(tx, member.principal).await? {
                return Err(StoreError::NotFound.into());
            }
            tx.lock_ids(sql(LOCK_GALAXY).bind(&id)).await?;
            let galaxy = tx
                .optional(sql(GALAXY).bind(&id), galaxy_from)
                .await?
                .ok_or(StoreError::NotFound)?;
            match stored_role(tx, "galaxy", &member.role).await? {
                None => return Err(StoreError::NotFound.into()),
                Some(role) if role.revision != role_revision => {
                    return Err(StoreError::Conflict.into());
                }
                Some(_) => {}
            }
            let before = tx
                .optional(
                    sql(MEMBER).bind(&id).bind(kind).bind(&principal),
                    member_from,
                )
                .await?;
            if before.as_ref().map_or(0, |row| row.revision) != expected {
                return Err(StoreError::Conflict.into());
            }
            let after = match before {
                Some(before) if before.role == member.role => {
                    return Ok(End::Rollback(before));
                }
                Some(before) => {
                    if !direct_owner {
                        refuse_last_owner(tx, &id, &before).await?;
                    }
                    tx.execute(
                        sql("UPDATE galaxy_members SET role = $1, direct_owner = $2,
                                updated_at = $3, revision = revision + 1
                             WHERE id = $4")
                        .bind(&member.role)
                        .bind(direct_owner)
                        .bind(member.updated_at)
                        .bind(before.id.to_string()),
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
                    let held = tx
                        .one(
                            sql("SELECT COUNT(*) AS n FROM galaxy_members m
                                 LEFT JOIN users u
                                   ON m.principal_kind = 'user' AND u.id = m.principal_id
                                 LEFT JOIN groups g
                                   ON m.principal_kind = 'group' AND g.id = m.principal_id
                                 WHERE m.galaxy_id = $1
                                   AND (u.id IS NOT NULL OR g.id IS NOT NULL)")
                            .bind(&id),
                            number,
                        )
                        .await?;
                    if held >= i64::from(MAX_GALAXY_MEMBERS) {
                        return Err(StoreError::TooMany.into());
                    }
                    // It begins above every revision that a member of the galaxy
                    // ever had, one that was removed too: each write of a member
                    // raises both by one.
                    let revision = galaxy.control_revision + 1;
                    tx.execute(insert_member(member, revision)).await?;
                    GalaxyMember {
                        direct_owner,
                        revision,
                        ..member.clone()
                    }
                }
            };
            tx.execute(sql(RAISE_CONTROL).bind(member.updated_at).bind(&id))
                .await?;
            Ok(End::Commit(after))
        })
    }

    async fn delete_galaxy_member(
        &self,
        galaxy: GalaxyId,
        principal: Principal,
        expected: i64,
        now: Millis,
    ) -> StoreResult<bool> {
        let id = galaxy.to_string();
        let (kind, principal) = principal_columns(principal);
        with_retry!(self, "delete_galaxy_member", |tx| {
            tx.guard_row(sql(LOCK_GALAXY).bind(&id)).await?;
            let Some(member) = tx
                .optional(
                    sql(MEMBER).bind(&id).bind(kind).bind(&principal),
                    member_from,
                )
                .await?
            else {
                return Ok(End::Rollback(false));
            };
            if member.revision != expected {
                return Err(StoreError::Conflict.into());
            }
            refuse_last_owner(tx, &id, &member).await?;
            tx.execute(sql("DELETE FROM galaxy_members WHERE id = $1").bind(member.id.to_string()))
                .await?;
            if kind == "user" {
                let made = sql(OFFERS_OF_MAKER).bind(&principal).bind(&id);
                end_offers(tx, made, OfferEnd::MakerRemoved, now).await?;
            }
            tx.execute(sql(RAISE_CONTROL).bind(now).bind(&id)).await?;
            Ok(End::Commit(true))
        })
    }

    async fn galaxy_roles_of_user(&self, user: UserId) -> StoreResult<Vec<(GalaxyId, String)>> {
        self.fetch_list(
            sql("SELECT DISTINCT m.galaxy_id, m.role FROM galaxy_members m
                 JOIN users u ON u.id = $1
                 WHERE (m.principal_kind = 'user' AND m.principal_id = u.id)
                    OR (m.principal_kind = 'group' AND m.principal_id IN
                        (SELECT group_id FROM group_members WHERE user_id = u.id))
                 ORDER BY m.galaxy_id, m.role")
            .bind(user.to_string()),
            |row| Ok((parsed(row, "galaxy_id")?, get(row, "role")?)),
        )
        .await
    }

    async fn galaxy_roles_of_group(&self, group: GroupId) -> StoreResult<Vec<(GalaxyId, String)>> {
        self.fetch_list(
            sql("SELECT m.galaxy_id, m.role FROM galaxy_members m
                 JOIN groups g ON g.id = m.principal_id
                 WHERE m.principal_kind = 'group' AND m.principal_id = $1
                 ORDER BY m.galaxy_id")
            .bind(group.to_string()),
            |row| Ok((parsed(row, "galaxy_id")?, get(row, "role")?)),
        )
        .await
    }

    async fn ownerless_galaxies(&self) -> StoreResult<Vec<(GalaxyId, GalaxyName)>> {
        self.fetch_list(
            sql("SELECT g.id, g.name FROM galaxies g
                 WHERE NOT EXISTS (SELECT 1 FROM galaxy_members m
                     JOIN users u ON u.id = m.principal_id
                     WHERE m.galaxy_id = g.id AND m.principal_kind = 'user'
                       AND m.direct_owner AND NOT u.disabled)
                 ORDER BY g.name"),
            named_from,
        )
        .await
    }

    async fn names_with_a_galaxys_prefix(&self) -> StoreResult<Vec<String>> {
        self.fetch_list(
            sql("SELECT s.name AS name FROM spaces s
                 JOIN galaxies g ON starts_with(s.name, g.name || '--')
                 UNION
                 SELECT a.value AS name FROM addresses a
                 JOIN galaxies g ON starts_with(a.value, g.name || '--')
                 WHERE a.kind = 'alias'
                 ORDER BY name"),
            |row| get(row, "name"),
        )
        .await
    }

    async fn insert_space_in_galaxy(&self, space: &Space, creator: UserId) -> StoreResult<()> {
        // A version refers to its space, so none can be stored before it.
        if space.active_version_id.is_some() {
            return Err(StoreError::NotFound);
        }
        let galaxy = refuse_no_galaxy(space)?.to_string();
        with_retry!(self, "insert_space_in_galaxy", |tx| {
            // The creator is a principal of a rule, which refers to nothing:
            // its delete waits, and then removes the rule.
            if !hold_principal(tx, Principal::User(creator)).await? {
                return Err(StoreError::NotFound.into());
            }
            let galaxy = lock_galaxy(tx, &galaxy).await?;
            if let Some(answer) = super::spaces::inserted_before(tx, space).await? {
                return Ok(End::Rollback(answer));
            }
            refuse_full(tx, &galaxy).await?;
            let done = super::spaces::insert_in(tx, space).await?;
            if matches!(done, End::Commit(Ok(()))) {
                tx.execute(put_rule(&creators_rule(
                    space.id,
                    creator,
                    space.created_at,
                )))
                .await?;
            }
            Ok(done)
        })?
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
        // The account of a move into a galaxy is the space's owner, and is
        // locked before the space. At this revision the owner is this one;
        // it is read again under the space's lock.
        let read = self.space(space).await?.ok_or(StoreError::NotFound)?;
        read.owner.refuse_unknown()?;
        let account = match (to, read.owner) {
            (MoveTo::Offered(user), _) => user,
            (MoveTo::Galaxy(_), Owner::User(owner)) => owner,
            (MoveTo::Galaxy(_), _) if read.revision != revision => {
                return Err(StoreError::Conflict);
            }
            (MoveTo::Galaxy(_), _) => return Err(StoreError::Invalid(IN_A_GALAXY)),
        };
        with_retry!(self, "move_space", |tx| {
            if !hold_principal(tx, Principal::User(account)).await? {
                return Err(StoreError::NotFound.into());
            }
            let into = match to {
                MoveTo::Galaxy(galaxy) => Some(lock_galaxy(tx, &galaxy.to_string()).await?),
                MoveTo::Offered(_) => None,
            };
            tx.lock_known(sql(LOCK_SPACE).bind(&id)).await?;
            let before = tx
                .optional(sql(SPACE).bind(&id), space_from)
                .await?
                .ok_or(StoreError::NotFound)?;
            let owner = match &into {
                Some(galaxy) => {
                    if before.revision != revision || before.owner != Owner::User(account) {
                        return Err(StoreError::Conflict.into());
                    }
                    refuse_owner_attachments(tx, &id).await?;
                    refuse_full(tx, galaxy).await?;
                    Owner::Galaxy(galaxy.id)
                }
                None => {
                    let offer = tx.optional(sql(OFFER).bind(&id), offer_from).await?;
                    refuse_offer(offer.as_ref(), &before.owner, account, now)?;
                    if before.revision != revision {
                        return Err(StoreError::Conflict.into());
                    }
                    Owner::User(account)
                }
            };
            // `lock_space` stores a deployment under the space's lock and
            // leaves its revision, so only what is read here holds.
            // `insert_change` takes the same lock. The first phase of a move
            // of the backend is stored while its deployment is under way.
            if work_under_way(tx, &id, now).await? {
                return Err(StoreError::InProgress.into());
            }
            super::spaces::refuse_taken_external(tx, &owner, before.external.as_ref()).await?;
            let (owner_id, galaxy_id) = owner.columns()?;
            tx.execute(
                sql(
                    "UPDATE spaces SET owner_id = $1, galaxy_id = $2, updated_at = $3,
                        revision = revision + 1
                     WHERE id = $4",
                )
                .bind(owner_id)
                .bind(galaxy_id)
                .bind(now)
                .bind(&id),
            )
            .await?;
            let ended_grants = tx
                .execute(sql("DELETE FROM grants WHERE space_id = $1").bind(&id))
                .await?;
            // Everyone's access is decided again, as after `write_access`.
            tx.execute(sql("DELETE FROM content_sessions WHERE space_id = $1").bind(&id))
                .await?;
            super::hub_socket::end_approval(tx, &id).await?;
            super::hub_socket::end_self_access(tx, &id).await?;
            let suspended = super::notify::suspend_for_owner_change(tx, &id, now).await?;
            super::events::insert_in(tx, &events.moved).await?;
            if suspended {
                super::events::insert_in(tx, &events.suspended).await?;
            }
            let mut ended_mounts = Vec::new();
            if into.is_some() {
                tx.execute(put_rule(&creators_rule(space, account, now)))
                    .await?;
            } else {
                ended_mounts = tx
                    .all(
                        sql("SELECT volume_id FROM volume_mounts WHERE space_id = $1
                             ORDER BY volume_id")
                        .bind(&id),
                        |row| parsed(row, "volume_id"),
                    )
                    .await?;
                for text in [
                    "DELETE FROM access_rules WHERE space_id = $1 AND galaxy_bound",
                    DELETE_OFFER,
                ] {
                    tx.execute(sql(text).bind(&id)).await?;
                }
            }
            // A spec is built from the owner too (GX-64).
            super::placement::raise_in(tx, &id).await?;
            if !ended_mounts.is_empty() {
                super::volumes::remember(tx, &id, None, now, MountEnd::Left).await?;
                tx.execute(sql("DELETE FROM volume_mounts WHERE space_id = $1").bind(&id))
                    .await?;
            }
            let stored = tx.one(sql(SPACE).bind(&id), space_from).await?;
            Ok(End::Commit(MovedSpace {
                space: stored,
                from: before.owner,
                ended_grants,
                ended_mounts,
                suspended,
            }))
        })
    }

    async fn put_offer(&self, offer: &SpaceOffer) -> StoreResult<()> {
        let id = offer.space_id.to_string();
        with_retry!(self, "put_offer", |tx| {
            if !hold_principal(tx, Principal::User(offer.to_user)).await? {
                return Err(StoreError::NotFound.into());
            }
            tx.lock_known(sql(LOCK_SPACE).bind(&id)).await?;
            let space = tx
                .optional(sql(SPACE).bind(&id), space_from)
                .await?
                .ok_or(StoreError::NotFound)?;
            let stored = tx.optional(sql(OFFER).bind(&id), offer_from).await?;
            if !refuse_second_offer(&space.owner, stored.as_ref(), offer)? {
                return Ok(End::Rollback(()));
            }
            tx.execute(sql(DELETE_OFFER).bind(&id)).await?;
            tx.execute(
                sql(
                    "INSERT INTO space_offers (space_id, created_at, updated_at, revision,
                        to_user, by_user, expires_at)
                     VALUES ($1, $2, $3, $4, $5, $6, $7)",
                )
                .bind(&id)
                .bind(offer.created_at)
                .bind(offer.updated_at)
                .bind(offer.revision)
                .bind(offer.to_user.to_string())
                .bind(offer.by_user.to_string())
                .bind(offer.expires_at),
            )
            .await?;
            Ok(End::Commit(()))
        })
    }

    async fn delete_offer(
        &self,
        space: SpaceId,
        read: Option<&SpaceOffer>,
    ) -> StoreResult<Option<SpaceOffer>> {
        let id = space.to_string();
        with_retry!(self, "delete_offer", |tx| {
            // An acceptance holds this guard from its read of the offer on.
            tx.guard_known(sql(LOCK_SPACE).bind(&id)).await?;
            let stored = tx.optional(sql(OFFER).bind(&id), offer_from).await?;
            if read.is_some_and(|read| stored.as_ref() != Some(read)) {
                return Ok(End::Rollback(None));
            }
            tx.execute(sql(DELETE_OFFER).bind(&id)).await?;
            Ok(End::Commit(stored))
        })
    }

    async fn offer(&self, space: SpaceId) -> StoreResult<Option<SpaceOffer>> {
        self.fetch_opt(sql(OFFER).bind(space.to_string()), offer_from)
            .await
    }

    async fn offers_to(&self, user: UserId, now: Millis) -> StoreResult<Vec<SpaceOffer>> {
        self.fetch_list(
            sql(
                "SELECT * FROM space_offers WHERE to_user = $1 AND expires_at > $2
                 ORDER BY created_at, space_id",
            )
            .bind(user.to_string())
            .bind(now),
            offer_from,
        )
        .await
    }

    async fn offers_in(&self, galaxy: GalaxyId, now: Millis) -> StoreResult<Vec<SpaceOffer>> {
        self.fetch_list(
            sql("SELECT * FROM space_offers WHERE expires_at > $1
                 AND space_id IN (SELECT id FROM spaces WHERE galaxy_id = $2)
                 ORDER BY created_at, space_id")
            .bind(now)
            .bind(galaxy.to_string()),
            offer_from,
        )
        .await
    }
}

/// Whether a deployment, a change or a move of the backend of a space is
/// under way at `now`, asked under the space's lock.
pub(super) async fn work_under_way(tx: &mut Tx<'_>, space: &str, now: Millis) -> TxResult<bool> {
    let working = sql(WORK_UNDER_WAY)
        .bind(space)
        .bind(now - CHANGE_RUNS_AT_MOST_MS);
    Ok(tx.one(sql(DEPLOYMENT_BUSY).bind(space), busy_from).await?
        || tx.one(working, busy_from).await?)
}

/// Locks a galaxy and reads it under the lock: what is decided over its
/// members or its spaces stays so until the transaction ends.
pub(super) async fn lock_galaxy(tx: &mut Tx<'_>, id: &str) -> TxResult<Galaxy> {
    tx.lock_ids(sql(LOCK_GALAXY).bind(id)).await?;
    Ok(tx
        .optional(sql(GALAXY).bind(id), galaxy_from)
        .await?
        .ok_or(StoreError::NotFound)?)
}

/// Refuses one more space in a galaxy whose row is locked (GX-49).
async fn refuse_full(tx: &mut Tx<'_>, galaxy: &Galaxy) -> TxResult<()> {
    let held = tx
        .one(
            sql("SELECT COUNT(*) AS n FROM spaces WHERE galaxy_id = $1")
                .bind(galaxy.id.to_string()),
            number,
        )
        .await?;
    Ok(refuse_more_spaces(galaxy, held)?)
}

/// Refuses to give a galaxy a space with integrations attached as its owner,
/// and names them (GX-17).
async fn refuse_owner_attachments(tx: &mut Tx<'_>, space: &str) -> TxResult<()> {
    let names: Vec<String> = tx
        .all(
            sql("SELECT i.name FROM space_integrations a
                 JOIN integrations i ON i.id = a.integration_id
                 WHERE a.space_id = $1 AND a.attached_as = 'owner' ORDER BY i.name")
            .bind(space),
            |row| get(row, "name"),
        )
        .await?;
    if names.is_empty() {
        Ok(())
    } else {
        Err(StoreError::OwnerAttachments(names).into())
    }
}

/// What a galaxy's row holds as JSON.
fn stored_json<T: serde::Serialize>(value: &T) -> String {
    serde_json::to_string(value).expect("a galaxy's values serialise to JSON")
}

/// The new row of a member. The store says who is a direct owner.
fn insert_member(member: &GalaxyMember, revision: i64) -> super::Query<'static> {
    let (kind, principal) = principal_columns(member.principal);
    sql(INSERT_MEMBER)
        .bind(member.id.to_string())
        .bind(member.created_at)
        .bind(member.updated_at)
        .bind(revision)
        .bind(member.galaxy_id.to_string())
        .bind(kind)
        .bind(principal)
        .bind(member.role.clone())
        .bind(member.principal.owns_directly(&member.role))
}

/// Holds the account or the group in place until the transaction ends, and
/// answers whether it is there: its delete locks the row to delete it, and
/// then removes the rows of its memberships.
async fn hold_principal(tx: &mut Tx<'_>, principal: Principal) -> TxResult<bool> {
    let (hold, read, id) = match principal {
        Principal::User(id) => (
            HOLD_USER,
            "SELECT COUNT(*) AS n FROM users WHERE id = $1",
            id.to_string(),
        ),
        Principal::Group(id) => (
            HOLD_GROUP,
            "SELECT COUNT(*) AS n FROM groups WHERE id = $1",
            id.to_string(),
        ),
    };
    tx.lock_ids(sql(hold).bind(id.clone())).await?;
    Ok(tx.one(sql(read).bind(id), number).await? > 0)
}

/// Refuses to take `owner` from the last enabled account that holds it
/// directly in the galaxy, whose row is locked.
async fn refuse_last_owner(tx: &mut Tx<'_>, galaxy: &str, member: &GalaxyMember) -> TxResult<()> {
    if !member.direct_owner {
        return Ok(());
    }
    let (_, principal) = principal_columns(member.principal);
    let last = tx
        .one(
            sql(
                "SELECT COUNT(*) AS n FROM users u WHERE u.id = $2 AND NOT u.disabled
                   AND NOT EXISTS (SELECT 1 FROM galaxy_members m
                       JOIN users o ON o.id = m.principal_id
                       WHERE m.galaxy_id = $1 AND m.principal_kind = 'user'
                         AND m.direct_owner AND NOT o.disabled AND o.id <> u.id)",
            )
            .bind(galaxy.to_owned())
            .bind(principal),
            number,
        )
        .await?;
    if last > 0 {
        return Err(StoreError::LastOwner.into());
    }
    Ok(())
}

/// Locks the galaxies of an account or a group whose own row is locked:
/// before anything of it is removed when it is deleted, and when an account
/// is disabled. A decision over the owners of one of them (`refuse_last_owner`)
/// has committed then, or it waits and sees what this transaction wrote.
pub(super) async fn lock_galaxies_of(
    tx: &mut Tx<'_>,
    kind: &'static str,
    id: &str,
) -> TxResult<()> {
    tx.lock_ids(
        sql(LOCK_GALAXIES_OF_PRINCIPAL)
            .bind(kind)
            .bind(id.to_owned()),
    )
    .await?;
    Ok(())
}

/// The offers that an account made, or that were made to it, end with it. An
/// offer to it is stored under `KEY SHARE` of its row, one that it made is
/// not: that one is refused where it is accepted.
pub(super) async fn end_offers_of(tx: &mut Tx<'_>, account: &str) -> TxResult<()> {
    let now = crate::sqlite::now_ms();
    let theirs = sql(OFFERS_OF_ACCOUNT).bind(account.to_owned());
    end_offers(tx, theirs, OfferEnd::AccountDeleted, now).await
}

/// Takes the offers away that `taken` answers, and writes the event of each.
async fn end_offers(tx: &mut Tx<'_>, taken: Query<'_>, why: OfferEnd, now: Millis) -> TxResult<()> {
    let ended = tx
        .all(taken, |row| {
            let galaxy: Option<String> = get(row, "galaxy_id")?;
            Ok((offer_from(row)?, galaxy.and_then(|id| id.parse().ok())))
        })
        .await?;
    for (offer, galaxy) in ended {
        super::events::insert_in(tx, &offer.event(galaxy, Some(why), now)).await?;
    }
    Ok(())
}

/// The account or the group leaves its galaxies: their control revisions
/// move. Answers those that have no enabled direct owner now and had this
/// one, by name.
pub(super) async fn leave_galaxies(
    tx: &mut Tx<'_>,
    kind: &'static str,
    id: &str,
) -> TxResult<Vec<(GalaxyId, GalaxyName)>> {
    let lost = tx
        .all(
            sql("SELECT g.id, g.name FROM galaxies g
                 JOIN galaxy_members m ON m.galaxy_id = g.id
                 JOIN users u ON u.id = m.principal_id
                 WHERE m.principal_kind = 'user' AND $1 = 'user' AND m.principal_id = $2
                   AND m.direct_owner AND NOT u.disabled
                   AND NOT EXISTS (SELECT 1 FROM galaxy_members n
                       JOIN users o ON o.id = n.principal_id
                       WHERE n.galaxy_id = g.id AND n.principal_kind = 'user'
                         AND n.direct_owner AND NOT o.disabled AND o.id <> u.id)
                 ORDER BY g.name")
            .bind(kind)
            .bind(id.to_owned()),
            named_from,
        )
        .await?;
    for text in [
        "UPDATE galaxies SET control_revision = control_revision + 1
         WHERE id IN (SELECT galaxy_id FROM galaxy_members
                      WHERE principal_kind = $1 AND principal_id = $2)",
        "DELETE FROM galaxy_members WHERE principal_kind = $1 AND principal_id = $2",
    ] {
        tx.execute(sql(text).bind(kind).bind(id.to_owned())).await?;
    }
    Ok(lost)
}

/// A galaxy role changes: the control revision of every galaxy where it is
/// held moves (GX-62). The guard of the roles is held alone.
pub(super) async fn raise_where_held(tx: &mut Tx<'_>, role: &str, now: Millis) -> TxResult<()> {
    tx.lock_ids(sql(LOCK_GALAXIES_OF_ROLE).bind(role.to_owned()))
        .await?;
    tx.execute(
        sql(
            "UPDATE galaxies SET control_revision = control_revision + 1, updated_at = $1
             WHERE id IN (SELECT galaxy_id FROM galaxy_members WHERE role = $2)",
        )
        .bind(now)
        .bind(role.to_owned()),
    )
    .await?;
    Ok(())
}

/// The permissions of a space role change: the control revision moves of every
/// galaxy where an account or a group holds a galaxy role that gives it, since
/// others may then control the code of the galaxy's spaces (GX-62). The guard of the
/// roles is held alone, and the galaxies are locked as in
/// [`raise_where_held`].
pub(super) async fn raise_where_given(
    tx: &mut Tx<'_>,
    space_role: &str,
    now: Millis,
) -> TxResult<()> {
    tx.lock_ids(sql(LOCK_GALAXIES_OF_SPACE_ROLE).bind(space_role.to_owned()))
        .await?;
    tx.execute(
        sql(
            "UPDATE galaxies SET control_revision = control_revision + 1, updated_at = $1
             WHERE id IN (SELECT galaxy_id FROM galaxy_members WHERE role IN
                (SELECT key FROM roles WHERE kind = 'galaxy' AND space_role = $2))",
        )
        .bind(now)
        .bind(space_role.to_owned()),
    )
    .await?;
    Ok(())
}

/// Refuses a space's name or an alias that begins with a galaxy's name and
/// `--` (GX-77). Under the shared guard of [`GALAXIES`], so that no galaxy
/// of that name is made before this commits.
pub(super) async fn refuse_reserved(tx: &mut Tx<'_>, name: &str) -> TxResult<()> {
    // No galaxy's name holds `--`, so only what stands before the first one
    // can be one.
    let Some((galaxy, _)) = name.split_once("--") else {
        return Ok(());
    };
    tx.lock_keys_shared(&[GALAXIES]).await?;
    let held = tx
        .one(
            sql("SELECT COUNT(*) AS n FROM galaxies WHERE name = $1").bind(galaxy.to_owned()),
            number,
        )
        .await?;
    if held > 0 {
        return Err(StoreError::AddressTaken.into());
    }
    Ok(())
}
