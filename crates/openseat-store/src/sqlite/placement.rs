//! `space_placement`, `placement_entries` and `bound_instances`: where
//! the instances of a space run among the members of a cluster (stage 5,
//! piece 5.2c1; C84, C99, C126).
//!
//! A SQLite database is one process's at a time, and its Hub sets no
//! placement: its dispatcher decides alone, and no entry or bound row is
//! made. A write that changes what a spec is built from still makes the
//! space's placement row and raises its number, as on PostgreSQL, so that
//! one database holds what the other does (C144 L5); the row is small and
//! is removed with the space. The methods are here all the same, with the
//! rules of
//! [`crate::placement`], so that both databases keep one contract. SQLite
//! has one writer: the transaction of a write is the lock under which a
//! decision is made.

use super::{Query, SqliteStore, execute, fetch_list, fetch_opt, get, map_error, parsed, word};
use crate::model::{
    BelowMinimum, Claimed, Dropped, Entry, LeaseHeld, MemberState, NodeId, PlaceClaim,
    PlacementRow, Restamped, RunningPlaces, Unseen,
};
use crate::placement::{self as rules, Facts, Held, HolderWrite, Row, Shrunk, Stamped};
use crate::repo::{PlacementRepo, StoreError, StoreResult};
use openseat_types::id::{SpaceId, UserId, VersionId};
use openseat_types::settings::Nodes;
use sqlx::SqliteConnection;
use sqlx::sqlite::SqliteRow;
use std::collections::BTreeMap;

/// Makes the placement row of a space if it has none.
const PLACE_PLACEMENT: &str = "INSERT INTO space_placement
        (space_id, revision, wanted, minimum)
    VALUES (?1, 1, 0, 0)
    ON CONFLICT (space_id) DO NOTHING";

const ROW: &str = "SELECT wanted, minimum FROM space_placement WHERE space_id = ?1";

const WHOLE_ROW: &str = "SELECT space_id, revision, wanted, minimum, holder
    FROM space_placement WHERE space_id = ?1";

const SETTINGS_OF_SPACE_READ: &str = "SELECT settings FROM spaces WHERE id = ?1";

const HOLDER: &str = "SELECT holder FROM space_placement WHERE space_id = ?1";

const SET_HOLDER: &str = "UPDATE space_placement SET holder = ?2 WHERE space_id = ?1";

const FREE_HOLDER: &str =
    "UPDATE space_placement SET holder = NULL WHERE space_id = ?1 AND holder = ?2";

/// The spaces the earlier member held are the successor's (C83, C100).
const MOVE_HELD: &str = "UPDATE space_placement SET holder = ?2 WHERE holder = ?1";

const CLEAR_HOLDER: &str = "UPDATE space_placement SET holder = NULL WHERE space_id = ?1";

const SPACE_EXISTS: &str = "SELECT 1 AS found FROM spaces WHERE id = ?1";

const STATE_OF: &str = "SELECT state FROM nodes WHERE id = ?1";

/// The counted entries of the space `?1`: of members that are `joining`,
/// `active` or `draining`, or left as `stopped_running` and are not
/// cleaned (C111).
const COUNTED: &str = "SELECT e.owner_id, e.version_id, e.wanted, e.count, n.state
    FROM placement_entries e JOIN nodes n ON n.id = e.owner_id
    WHERE e.space_id = ?1 AND e.owner_kind = 'node'
      AND (n.state IN ('joining', 'active', 'draining')
           OR (n.state = 'left' AND n.ended_why = 'stopped_running'
               AND n.cleaned_at IS NULL))
    ORDER BY e.owner_id, e.version_id, e.wanted";

/// The counted member that has the own instance of the user `?2` in the
/// space `?1`.
const BOUND_COUNTED: &str = "SELECT b.node_id FROM bound_instances b
    JOIN nodes n ON n.id = b.node_id
    WHERE b.space_id = ?1 AND b.user_id = ?2
      AND (n.state IN ('joining', 'active', 'draining')
           OR (n.state = 'left' AND n.ended_why = 'stopped_running'
               AND n.cleaned_at IS NULL))";

/// The members that are active, with what they publish: the claimant of a
/// minimum is compared with those among them that can start the version
/// (C166). A draining member is not `active`. The published texts are read
/// as text and parsed by `rules::can_start`, not in SQL: a text that is not
/// JSON must not fail a claim, and a claim reads them only when the spread
/// may refuse it (`Facts::spread_matters`).
const ACTIVE_PEERS: &str = "SELECT n.id AS node_id, b.published
    FROM nodes n LEFT JOIN node_beats b ON b.node_id = n.id
    WHERE n.state = 'active'
    ORDER BY n.id";

const BOUND: &str = "SELECT node_id FROM bound_instances
    WHERE space_id = ?1 AND user_id = ?2";

/// A claim for the user's own instance adds one to the row's count when
/// the row is the node's, and replaces a row that names another member
/// (one that is not counted, or ended) with a count of one (C131(6)).
const BIND: &str = "INSERT INTO bound_instances (space_id, user_id, node_id, count)
    VALUES (?1, ?2, ?3, 1)
    ON CONFLICT (space_id, user_id) DO UPDATE SET
        count = CASE WHEN bound_instances.node_id = excluded.node_id
                     THEN bound_instances.count + 1 ELSE 1 END,
        node_id = excluded.node_id";

/// Takes one from the count of the node's row of the user.
const UNBIND_ONE: &str = "UPDATE bound_instances SET count = count - 1
    WHERE space_id = ?1 AND user_id = ?2 AND node_id = ?3";

/// Sets the count of the node's row of the user.
const SET_BOUND_COUNT: &str = "UPDATE bound_instances SET count = ?4
    WHERE space_id = ?1 AND user_id = ?2 AND node_id = ?3";

/// Removes the node's row of the user once it has no count left.
const UNBIND_EMPTY: &str = "DELETE FROM bound_instances
    WHERE space_id = ?1 AND user_id = ?2 AND node_id = ?3 AND count <= 0";

/// The rows of the node's users in the space `?1`, with their counts.
const BOUND_OF_NODE_IN_SPACE: &str = "SELECT user_id, count FROM bound_instances
    WHERE space_id = ?1 AND node_id = ?2 ORDER BY user_id";

const SET_MINIMUM: &str = "UPDATE space_placement SET minimum = ?2 WHERE space_id = ?1";

/// How long ago the last heartbeat of the member `?1` was, at `?2`,
/// when it ended while something of it may run: declared gone as silent,
/// or left with work running and cleaned (C100, C111). One that left so
/// and is not cleaned is succeeded instead.
const SILENT_FOR: &str = "SELECT ?2
        - COALESCE(last_beat_at, ended_at) AS silent
    FROM nodes WHERE id = ?1 AND ended_at IS NOT NULL
        AND ((state = 'gone' AND ended_why = 'silent')
            OR (state = 'left' AND ended_why = 'stopped_running'
                AND cleaned_at IS NOT NULL))";

/// The spaces the member `?1` holds are the member `?2`'s, but for those
/// with an instance elsewhere that is a third member's or still `?1`'s.
const TAKE_BACK_HELD: &str = "UPDATE space_placement
    SET holder = ?2, revision = revision + 1
    WHERE holder = ?1 AND NOT EXISTS (SELECT 1 FROM remote_instances r
        WHERE r.space_id = space_placement.space_id AND r.kind = 'instance'
            AND r.state <> 'closed' AND r.member_id <> ?2)
    RETURNING space_id";

/// The spaces a member holds, in the order of their ids.
const SPACES_HELD_BY: &str =
    "SELECT space_id FROM space_placement WHERE holder = ?1 ORDER BY space_id";

/// The name of an ended member: the holder is freed only for one.
const ENDED_NAME: &str = "SELECT name FROM nodes WHERE id = ?1 AND ended_at IS NOT NULL";

const HOLDER_FREED_EVENT: &str = "INSERT INTO events (id, created_at, space_id, actor_id, kind,
        reason, detail, source_addr)
    VALUES (?1, ?2, ?3, NULL, 'space.holder_freed', NULL, ?4, NULL)";

const BUMP: &str = "UPDATE space_placement SET revision = revision + 1 WHERE space_id = ?1";

/// Raises the space's number and writes `?2` as its minimum when it is
/// given; without one the row's minimum stays as it is.
const RAISE: &str = "UPDATE space_placement
    SET wanted = wanted + 1, minimum = COALESCE(?2, minimum), revision = revision + 1
    WHERE space_id = ?1
    RETURNING wanted";

/// The space's own settings.
const SETTINGS_OF_SPACE: &str = "SELECT settings FROM spaces WHERE id = ?1";

/// Adds `?5` to the entry of the member `?2`, made if absent.
const ADD: &str = "INSERT INTO placement_entries
        (space_id, owner_kind, owner_id, version_id, wanted, count)
    VALUES (?1, 'node', ?2, ?3, ?4, ?5)
    ON CONFLICT (space_id, owner_kind, owner_id, version_id, wanted)
    DO UPDATE SET count = placement_entries.count + excluded.count";

/// Sets the count of an entry to `?5`.
const SET_COUNT: &str = "UPDATE placement_entries SET count = ?5
    WHERE space_id = ?1 AND owner_kind = 'node' AND owner_id = ?2
      AND version_id = ?3 AND wanted = ?4";

const REMOVE: &str = "DELETE FROM placement_entries
    WHERE space_id = ?1 AND owner_kind = 'node' AND owner_id = ?2
      AND version_id = ?3 AND wanted = ?4";

/// The count of one entry, whoever its owner is.
const OWN: &str = "SELECT count FROM placement_entries
    WHERE space_id = ?1 AND owner_kind = 'node' AND owner_id = ?2
      AND version_id = ?3 AND wanted = ?4";

/// Whether the member `?2` has a run of the space `?1` going.
const RUNNING_OF_SPACE: &str = "SELECT 1 AS running FROM runs
    WHERE space_id = ?1 AND node_id = ?2 AND state = 'running' LIMIT 1";

/// The entries of the member `?2` in the space `?1`.
const OWN_OF_SPACE: &str = "SELECT space_id, owner_id, version_id, wanted, count
    FROM placement_entries
    WHERE space_id = ?1 AND owner_kind = 'node' AND owner_id = ?2
    ORDER BY version_id, wanted";

/// The spaces in which the member has places or a user's row.
const SPACES_OF_OWNER: &str = "SELECT space_id FROM placement_entries
    WHERE owner_kind = 'node' AND owner_id = ?1
    UNION SELECT space_id FROM bound_instances WHERE node_id = ?1
    ORDER BY space_id";

/// The spaces that may have instances on one of these backends: the space or
/// a version of it is there, or the space is on none yet.
const SPACES_ON: &str = "SELECT id AS space_id FROM spaces
    WHERE backend IS NULL OR backend IN (SELECT value FROM json_each(?1))
    OR EXISTS (SELECT 1 FROM versions
        WHERE versions.space_id = spaces.id AND versions.backend IN (SELECT value FROM json_each(?1)))";

const ENTRIES_OF: &str = "SELECT space_id, owner_id, version_id, wanted, count
    FROM placement_entries WHERE space_id = ?1
    ORDER BY owner_id, version_id, wanted";

const ENTRIES_ALL: &str = "SELECT space_id, owner_id, version_id, wanted, count
    FROM placement_entries
    ORDER BY space_id, owner_id, version_id, wanted";

/// The spaces below their minimum, in one statement (F17): the current
/// entries of members that are `joining` or `active`, or left as
/// `stopped_running` and are not cleaned, against the row's minimum.
const BELOW_MINIMUM: &str = "SELECT p.space_id, p.wanted,
        p.minimum - COALESCE(c.have, 0) AS missing
    FROM space_placement p
    LEFT JOIN (
        SELECT e.space_id, e.wanted, CAST(SUM(e.count) AS INTEGER) AS have
        FROM placement_entries e JOIN nodes n ON n.id = e.owner_id
        WHERE e.owner_kind = 'node'
          AND (n.state IN ('joining', 'active')
               OR (n.state = 'left' AND n.ended_why = 'stopped_running'
                   AND n.cleaned_at IS NULL))
        GROUP BY e.space_id, e.wanted
    ) c ON c.space_id = p.space_id AND c.wanted = p.wanted
    WHERE p.minimum > COALESCE(c.have, 0)
    ORDER BY p.space_id";

/// The numbers of the spaces in the JSON list `?1`.
const WANTED_OF: &str = "SELECT space_id, wanted FROM space_placement
    WHERE space_id IN (SELECT value FROM json_each(?1))";

const DELETE_ENTRIES_OF_SPACE: &str = "DELETE FROM placement_entries WHERE space_id = ?1";
const DELETE_BOUND_OF_SPACE: &str = "DELETE FROM bound_instances WHERE space_id = ?1";
const DELETE_PLACEMENT_OF_SPACE: &str = "DELETE FROM space_placement WHERE space_id = ?1";

const PLACES_OF_OWNER: &str = "SELECT CAST(COALESCE(SUM(count), 0) AS INTEGER) AS places
    FROM placement_entries WHERE owner_kind = 'node' AND owner_id = ?1";
const DELETE_ENTRIES_OF_OWNER: &str = "DELETE FROM placement_entries
    WHERE owner_kind = 'node' AND owner_id = ?1";
const DELETE_BOUND_OF_NODE: &str = "DELETE FROM bound_instances WHERE node_id = ?1";

const MOVE_ENTRIES: &str = "UPDATE placement_entries SET owner_id = ?2
    WHERE owner_kind = 'node' AND owner_id = ?1";
const MOVE_BOUND: &str = "UPDATE bound_instances SET node_id = ?2 WHERE node_id = ?1";

/// The rows of members whose own row is removed.
const DELETE_OWNERLESS_ENTRIES: &str = "DELETE FROM placement_entries
    WHERE owner_kind = 'node'
      AND NOT EXISTS (SELECT 1 FROM nodes n WHERE n.id = placement_entries.owner_id)";
const DELETE_OWNERLESS_BOUND: &str = "DELETE FROM bound_instances
    WHERE NOT EXISTS (SELECT 1 FROM nodes n WHERE n.id = bound_instances.node_id)";

fn q(text: &'static str) -> Query<'static> {
    sqlx::query(text)
}

fn found(_: &SqliteRow) -> StoreResult<()> {
    Ok(())
}

fn count_from(row: &SqliteRow) -> StoreResult<i64> {
    get(row, "count")
}

fn entry_from(row: &SqliteRow) -> StoreResult<Entry> {
    Ok(Entry {
        space: parsed(row, "space_id")?,
        owner: NodeId(get(row, "owner_id")?),
        version: parsed(row, "version_id")?,
        wanted: get(row, "wanted")?,
        count: u32::try_from(get::<i64>(row, "count")?).unwrap_or(u32::MAX),
    })
}

fn peer_from(row: &SqliteRow) -> StoreResult<(String, Option<String>)> {
    Ok((get(row, "node_id")?, get(row, "published")?))
}

fn held_from(row: &SqliteRow) -> StoreResult<Held> {
    Ok(Held {
        owner: get(row, "owner_id")?,
        version: get(row, "version_id")?,
        wanted: get(row, "wanted")?,
        count: get(row, "count")?,
        draining: word(row, "state", MemberState::parse)? == MemberState::Draining,
    })
}

/// Removes everything of placement that a space has, in the transaction
/// that deletes the space.
pub(super) async fn delete_of_space(conn: &mut SqliteConnection, space: &str) -> StoreResult<()> {
    for text in [
        DELETE_ENTRIES_OF_SPACE,
        DELETE_BOUND_OF_SPACE,
        DELETE_PLACEMENT_OF_SPACE,
    ] {
        execute(q(text).bind(space.to_owned()), &mut *conn).await?;
    }
    Ok(())
}

/// Raises the `wanted` number of `space` in the caller's transaction and
/// writes the minimum the space's own settings set, when it sets one
/// (stage 5, piece 5.2c2): every write that changes what a spec is built
/// from calls this, so that the number moves with the write and not
/// after it. The placement row is made when it is absent. The new number;
/// `None` when the space does not exist, and nothing is made for it.
pub(super) async fn raise_in(conn: &mut SqliteConnection, space: &str) -> StoreResult<Option<i64>> {
    let Some(settings) = fetch_opt(
        q(SETTINGS_OF_SPACE).bind(space.to_owned()),
        &mut *conn,
        |row| get::<String>(row, "settings"),
    )
    .await?
    else {
        return Ok(None);
    };
    let minimum = rules::own_minimum(&settings)?;
    execute(q(PLACE_PLACEMENT).bind(space.to_owned()), &mut *conn).await?;
    let wanted = fetch_opt(
        q(RAISE).bind(space.to_owned()).bind(minimum),
        &mut *conn,
        |row| get::<i64>(row, "wanted"),
    )
    .await?;
    // The change names the holder of a space that is kept on one member
    // from the instances there are, and frees one that is not (C75).
    match rules::own_nodes(&settings)? {
        Some(Nodes::One) => {
            let facts = facts(conn, space, "", None).await?;
            if facts.holder.is_none()
                && let Some(named) = rules::named_holder(&facts.held)
            {
                write_holder(conn, space, &HolderWrite::Set(named)).await?;
            }
        }
        Some(Nodes::Any) => execute(q(CLEAR_HOLDER).bind(space.to_owned()), &mut *conn)
            .await
            .map(|_| ())?,
        None => {}
    }
    Ok(wanted)
}

/// Removes the entries of an ended member and the rows of its users'
/// own instances, in the transaction that cleans it. How many places
/// and how many users' rows went.
pub(super) async fn clean_member(
    conn: &mut SqliteConnection,
    node: &str,
) -> StoreResult<(u32, u32)> {
    let places = fetch_opt(
        q(PLACES_OF_OWNER).bind(node.to_owned()),
        &mut *conn,
        |row| get::<i64>(row, "places"),
    )
    .await?
    .unwrap_or(0);
    execute(q(DELETE_ENTRIES_OF_OWNER).bind(node.to_owned()), &mut *conn).await?;
    let bound = execute(q(DELETE_BOUND_OF_NODE).bind(node.to_owned()), &mut *conn).await?;
    Ok((
        u32::try_from(places).unwrap_or(u32::MAX),
        u32::try_from(bound).unwrap_or(u32::MAX),
    ))
}

/// Gives what the member `from` holds to its successor `to`, in the
/// transaction of the succession.
pub(super) async fn move_member(
    conn: &mut SqliteConnection,
    from: &str,
    to: &str,
) -> StoreResult<()> {
    for text in [MOVE_ENTRIES, MOVE_BOUND, MOVE_HELD] {
        execute(
            q(text).bind(from.to_owned()).bind(to.to_owned()),
            &mut *conn,
        )
        .await?;
    }
    Ok(())
}

/// Removes the rows of members whose own row was removed.
pub(super) async fn delete_ownerless(conn: &mut SqliteConnection) -> StoreResult<()> {
    for text in [DELETE_OWNERLESS_ENTRIES, DELETE_OWNERLESS_BOUND] {
        execute(q(text), &mut *conn).await?;
    }
    Ok(())
}

/// What a decision about `space` reads, for the member `node` and, with
/// `user`, that user's own instance. The space's row is made first when
/// the space exists.
async fn facts(
    conn: &mut SqliteConnection,
    space: &str,
    node: &str,
    user: Option<&str>,
) -> StoreResult<Facts> {
    let exists = fetch_opt(q(SPACE_EXISTS).bind(space.to_owned()), &mut *conn, found)
        .await?
        .is_some();
    let row = if exists {
        execute(q(PLACE_PLACEMENT).bind(space.to_owned()), &mut *conn).await?;
        fetch_opt(q(ROW).bind(space.to_owned()), &mut *conn, |row| {
            Ok(Row {
                wanted: get(row, "wanted")?,
                minimum: get(row, "minimum")?,
            })
        })
        .await?
    } else {
        None
    };
    let standing = fetch_opt(q(STATE_OF).bind(node.to_owned()), &mut *conn, |row| {
        word(row, "state", MemberState::parse)
    })
    .await?;
    let held = fetch_list(q(COUNTED).bind(space.to_owned()), &mut *conn, held_from).await?;
    let bound = match user {
        Some(user) => {
            fetch_opt(
                q(BOUND_COUNTED)
                    .bind(space.to_owned())
                    .bind(user.to_owned()),
                &mut *conn,
                |row| get::<String>(row, "node_id"),
            )
            .await?
        }
        None => None,
    };
    let holder = if row.is_some() {
        fetch_opt(q(HOLDER).bind(space.to_owned()), &mut *conn, |row| {
            get::<Option<String>>(row, "holder")
        })
        .await?
        .flatten()
    } else {
        None
    };
    Ok(Facts {
        row,
        standing,
        held,
        bound,
        holder,
        peers: Vec::new(),
    })
}

/// The active members that the spread of a minimum compares the claimant
/// with (C166): whether each can start `version`.
async fn peers(conn: &mut SqliteConnection, version: &str) -> StoreResult<Vec<rules::Peer>> {
    let rows = fetch_list(q(ACTIVE_PEERS), &mut *conn, peer_from).await?;
    Ok(rows
        .into_iter()
        .map(|(id, published)| rules::Peer {
            id,
            can_start: rules::can_start(published.as_deref(), version),
        })
        .collect())
}

/// Writes what a decision called for in the holder column.
async fn write_holder(
    conn: &mut SqliteConnection,
    space: &str,
    write: &HolderWrite,
) -> StoreResult<()> {
    match write {
        HolderWrite::Set(node) => {
            execute(
                q(SET_HOLDER).bind(space.to_owned()).bind(node.clone()),
                &mut *conn,
            )
            .await?;
        }
    }
    Ok(())
}

/// The member that holds `space` for `node`'s call, in the caller's
/// transaction (C75): the one the row names, else the one named by the
/// instances there are, else `node`, written into the row. `None` for a
/// space that does not exist, or when `node` may hold no places.
pub(super) async fn hold_in(
    conn: &mut SqliteConnection,
    space: &str,
    node: &str,
) -> StoreResult<Option<String>> {
    let facts = facts(conn, space, node, None).await?;
    if facts.row.is_none() || !facts.may_hold() {
        return Ok(None);
    }
    if let Some(holder) = facts.holder {
        return Ok(Some(holder));
    }
    let holder = match rules::named_holder(&facts.held) {
        Some(named) => named,
        None if facts.may_be_named() => node.to_owned(),
        None => return Ok(None),
    };
    write_holder(conn, space, &HolderWrite::Set(holder.clone())).await?;
    bump(conn, space).await?;
    Ok(Some(holder))
}

async fn bump(conn: &mut SqliteConnection, space: &str) -> StoreResult<()> {
    execute(q(BUMP).bind(space.to_owned()), &mut *conn).await?;
    Ok(())
}

/// Sets an entry's count, and removes the row at zero.
async fn set_count(
    conn: &mut SqliteConnection,
    key: (&str, &str, &str, i64),
    count: i64,
) -> StoreResult<()> {
    let (space, node, version, wanted) = key;
    let text = if count > 0 { SET_COUNT } else { REMOVE };
    let mut query = q(text)
        .bind(space.to_owned())
        .bind(node.to_owned())
        .bind(version.to_owned())
        .bind(wanted);
    if count > 0 {
        query = query.bind(count);
    }
    execute(query, &mut *conn).await?;
    Ok(())
}

/// Takes one from the count of the node's row of the user, and removes
/// the row at zero. Whether the node had the row.
async fn unbind_one(
    conn: &mut SqliteConnection,
    node: &str,
    space: &str,
    user: &str,
) -> StoreResult<bool> {
    let bind = |text: &'static str| {
        q(text)
            .bind(space.to_owned())
            .bind(user.to_owned())
            .bind(node.to_owned())
    };
    let had = execute(bind(UNBIND_ONE), &mut *conn).await? > 0;
    if had {
        execute(bind(UNBIND_EMPTY), &mut *conn).await?;
    }
    Ok(had)
}

async fn own_count(conn: &mut SqliteConnection, key: (&str, &str, &str, i64)) -> StoreResult<i64> {
    let (space, node, version, wanted) = key;
    Ok(fetch_opt(
        q(OWN)
            .bind(space.to_owned())
            .bind(node.to_owned())
            .bind(version.to_owned())
            .bind(wanted),
        &mut *conn,
        count_from,
    )
    .await?
    .unwrap_or(0))
}

/// What a member runs of one space: its places by version and number,
/// and its users' own instances by user.
#[derive(Default)]
struct Running {
    places: BTreeMap<(VersionId, i64), i64>,
    users: BTreeMap<UserId, i64>,
}

impl PlacementRepo for SqliteStore {
    async fn claim_place(&self, claim: &PlaceClaim) -> StoreResult<Claimed> {
        let space = claim.space.to_string();
        let node = claim.node.as_str();
        let user = claim.user.map(|user| user.to_string());
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        let mut facts = facts(&mut tx, &space, node, user.as_deref()).await?;
        if facts.spread_matters(claim) {
            facts.peers = peers(&mut tx, &claim.version.to_string()).await?;
        }
        let verdict = rules::claim(&facts, claim);
        if verdict.minimum.is_none() && verdict.holder.is_none() && verdict.answer != Claimed::Yes {
            return Ok(verdict.answer);
        }
        if let Some(minimum) = verdict.minimum {
            execute(q(SET_MINIMUM).bind(space.clone()).bind(minimum), &mut *tx).await?;
        }
        if let Some(write) = &verdict.holder {
            write_holder(&mut tx, &space, write).await?;
        }
        if verdict.answer == Claimed::Yes {
            execute(
                q(ADD)
                    .bind(space.clone())
                    .bind(node.to_owned())
                    .bind(claim.version.to_string())
                    .bind(claim.wanted)
                    .bind(1_i64),
                &mut *tx,
            )
            .await?;
            if let Some(user) = user {
                execute(
                    q(BIND).bind(space.clone()).bind(user).bind(node.to_owned()),
                    &mut *tx,
                )
                .await?;
            }
        }
        bump(&mut tx, &space).await?;
        tx.commit().await.map_err(map_error)?;
        Ok(verdict.answer)
    }

    async fn release_place(
        &self,
        node: &NodeId,
        space: SpaceId,
        version: VersionId,
        wanted: i64,
        user: Option<UserId>,
    ) -> StoreResult<()> {
        let (space, version) = (space.to_string(), version.to_string());
        let key = (space.as_str(), node.as_str(), version.as_str(), wanted);
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        let have = own_count(&mut tx, key).await?;
        let mut changed = have > 0;
        if have > 0 {
            set_count(&mut tx, key, have - 1).await?;
        }
        if let Some(user) = user {
            changed |= unbind_one(&mut tx, node.as_str(), &space, &user.to_string()).await?;
        }
        if !changed {
            return Ok(());
        }
        bump(&mut tx, &space).await?;
        tx.commit().await.map_err(map_error)
    }

    async fn shrink_place(
        &self,
        node: &NodeId,
        space: SpaceId,
        version: VersionId,
        wanted: i64,
        min: u32,
        user: Option<UserId>,
    ) -> StoreResult<bool> {
        let (space, version) = (space.to_string(), version.to_string());
        let key = (space.as_str(), node.as_str(), version.as_str(), wanted);
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        let facts = facts(&mut tx, &space, node.as_str(), None).await?;
        let verdict = rules::shrink(&facts, node.as_str(), &version, wanted, min);
        let shrunk = verdict.answer != Shrunk::Refused;
        if verdict.minimum.is_none() && verdict.answer != Shrunk::Subtract {
            return Ok(shrunk);
        }
        if let Some(minimum) = verdict.minimum {
            execute(q(SET_MINIMUM).bind(space.clone()).bind(minimum), &mut *tx).await?;
        }
        if verdict.answer == Shrunk::Subtract {
            let have = facts.own(node.as_str(), &version, wanted);
            set_count(&mut tx, key, have - 1).await?;
            if let Some(user) = user {
                unbind_one(&mut tx, node.as_str(), &space, &user.to_string()).await?;
            }
            // A draining holder's last place frees the holder, in the same
            // transaction (piece 5.2e1).
            if rules::frees_holder(&facts, node.as_str())
                && execute(
                    q(FREE_HOLDER)
                        .bind(space.clone())
                        .bind(node.as_str().to_owned()),
                    &mut *tx,
                )
                .await?
                    > 0
            {
                let detail = serde_json::json!({ "node": node.as_str(), "why": "drained" });
                execute(
                    q(HOLDER_FREED_EVENT)
                        .bind(openseat_types::id::EventId::new().to_string())
                        .bind(super::members::now_ms())
                        .bind(space.clone())
                        .bind(detail.to_string()),
                    &mut *tx,
                )
                .await?;
            }
        }
        bump(&mut tx, &space).await?;
        tx.commit().await.map_err(map_error)?;
        Ok(shrunk)
    }

    async fn restamp_place(
        &self,
        node: &NodeId,
        space: SpaceId,
        version: VersionId,
        from: i64,
        to: i64,
        max: u32,
    ) -> StoreResult<Restamped> {
        let (space, version) = (space.to_string(), version.to_string());
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        let facts = facts(&mut tx, &space, node.as_str(), None).await?;
        let (moved, left) = match rules::restamp(&facts, node.as_str(), &version, from, to, max) {
            Stamped::Stale => return Ok(Restamped::Stale),
            Stamped::Moved { moved, left } => (moved, left),
        };
        let answer = Restamped::Moved {
            left: u32::try_from(left).unwrap_or(u32::MAX),
        };
        if moved < 1 {
            return Ok(answer);
        }
        let key = (space.as_str(), node.as_str(), version.as_str(), from);
        set_count(&mut tx, key, left).await?;
        execute(
            q(ADD)
                .bind(space.clone())
                .bind(node.as_str().to_owned())
                .bind(version.clone())
                .bind(to)
                .bind(moved),
            &mut *tx,
        )
        .await?;
        bump(&mut tx, &space).await?;
        tx.commit().await.map_err(map_error)?;
        Ok(answer)
    }

    async fn declare_place(&self, space: SpaceId, wanted: i64, min: u32) -> StoreResult<i64> {
        let space = space.to_string();
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        let facts = facts(&mut tx, &space, "", None).await?;
        let Some(row) = facts.row else {
            return Ok(0);
        };
        if row.wanted == wanted && row.minimum != i64::from(min) {
            execute(
                q(SET_MINIMUM).bind(space.clone()).bind(i64::from(min)),
                &mut *tx,
            )
            .await?;
            bump(&mut tx, &space).await?;
        }
        // The row may be new: it is kept either way.
        tx.commit().await.map_err(map_error)?;
        Ok(row.wanted)
    }

    async fn make_place(&self, space: SpaceId) -> StoreResult<i64> {
        let space = space.to_string();
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        let facts = facts(&mut tx, &space, "", None).await?;
        let Some(row) = facts.row else {
            return Ok(0);
        };
        // The row may be new: it is kept. One that was there is left as
        // it is, whatever its minimum.
        tx.commit().await.map_err(map_error)?;
        Ok(row.wanted)
    }

    async fn raise_wanted(&self, space: SpaceId, min: u32) -> StoreResult<i64> {
        let space = space.to_string();
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        if facts(&mut tx, &space, "", None).await?.row.is_none() {
            return Err(StoreError::NotFound);
        }
        let wanted = fetch_opt(
            q(RAISE).bind(space.clone()).bind(i64::from(min)),
            &mut *tx,
            |row| get::<i64>(row, "wanted"),
        )
        .await?
        .ok_or(StoreError::NotFound)?;
        tx.commit().await.map_err(map_error)?;
        Ok(wanted)
    }

    async fn set_own_entries(
        &self,
        node: &NodeId,
        running: &[RunningPlaces],
        unseen: &Unseen,
    ) -> StoreResult<Vec<Dropped>> {
        let mut by_space: BTreeMap<SpaceId, Running> = BTreeMap::new();
        for places in running {
            let space = by_space.entry(places.space).or_default();
            *space
                .places
                .entry((places.version, places.wanted))
                .or_default() += i64::from(places.count);
            if let Some(user) = places.user {
                *space.users.entry(user).or_default() +=
                    i64::from(places.count) + i64::from(places.unplaced);
            }
        }
        let held: Vec<SpaceId> = fetch_list(
            q(SPACES_OF_OWNER).bind(node.as_str().to_owned()),
            &self.readers,
            |row| parsed(row, "space_id"),
        )
        .await?;
        for space in held {
            by_space.entry(space).or_default();
        }
        let mut unknown = unseen.spaces.clone();
        if !unseen.backends.is_empty() {
            let on: Vec<SpaceId> = fetch_list(
                q(SPACES_ON).bind(serde_json::json!(unseen.backends).to_string()),
                &self.readers,
                |row| parsed(row, "space_id"),
            )
            .await?;
            unknown.extend(on);
        }
        for space in unknown {
            by_space.remove(&space);
        }
        let mut dropped = Vec::new();
        for (space, running) in by_space {
            let Running {
                places: runs,
                users,
            } = running;
            let text = space.to_string();
            let mut tx = self.writer.begin().await.map_err(map_error)?;
            let own = fetch_list(
                q(OWN_OF_SPACE)
                    .bind(text.clone())
                    .bind(node.as_str().to_owned()),
                &mut *tx,
                entry_from,
            )
            .await?;
            let mut changed = false;
            let mut have: BTreeMap<(VersionId, i64), i64> = BTreeMap::new();
            for entry in own {
                let key = (entry.version, entry.wanted);
                let runs_now = runs.get(&key).copied().unwrap_or(0);
                let count = i64::from(entry.count);
                if count > runs_now {
                    let version = entry.version.to_string();
                    set_count(
                        &mut tx,
                        (&text, node.as_str(), &version, entry.wanted),
                        runs_now,
                    )
                    .await?;
                    changed = true;
                }
                have.insert(key, count.min(runs_now));
            }
            // The rows of the node's users are put right with the entries
            // (C131(6)): a count above what the node runs of the user's
            // own instances is lowered to it, and the row goes at zero.
            let bound = fetch_list(
                q(BOUND_OF_NODE_IN_SPACE)
                    .bind(text.clone())
                    .bind(node.as_str().to_owned()),
                &mut *tx,
                |row| Ok((parsed::<UserId>(row, "user_id")?, get::<i64>(row, "count")?)),
            )
            .await?;
            for (user, count) in bound {
                let runs_now = users.get(&user).copied().unwrap_or(0);
                if count > runs_now {
                    let bind = |text_of: &'static str| {
                        q(text_of)
                            .bind(text.clone())
                            .bind(user.to_string())
                            .bind(node.as_str().to_owned())
                    };
                    execute(bind(SET_BOUND_COUNT).bind(runs_now), &mut *tx).await?;
                    execute(bind(UNBIND_EMPTY), &mut *tx).await?;
                    changed = true;
                }
            }
            for ((version, wanted), runs_now) in runs {
                let lacking = runs_now - have.get(&(version, wanted)).copied().unwrap_or(0);
                if lacking > 0 {
                    dropped.push(Dropped {
                        space,
                        version,
                        wanted,
                        lacking: u32::try_from(lacking).unwrap_or(u32::MAX),
                    });
                }
            }
            if changed {
                bump(&mut tx, &text).await?;
                tx.commit().await.map_err(map_error)?;
            }
        }
        Ok(dropped)
    }

    async fn entries_of(&self, space: SpaceId) -> StoreResult<Vec<Entry>> {
        fetch_list(
            q(ENTRIES_OF).bind(space.to_string()),
            &self.readers,
            entry_from,
        )
        .await
    }

    async fn entries_all(&self) -> StoreResult<Vec<Entry>> {
        fetch_list(q(ENTRIES_ALL), &self.readers, entry_from).await
    }

    async fn below_minimum(&self) -> StoreResult<Vec<BelowMinimum>> {
        fetch_list(q(BELOW_MINIMUM), &self.readers, |row| {
            Ok(BelowMinimum {
                space: parsed(row, "space_id")?,
                wanted: get(row, "wanted")?,
                missing: u32::try_from(get::<i64>(row, "missing")?).unwrap_or(u32::MAX),
            })
        })
        .await
    }

    async fn wanted_of(&self, spaces: &[SpaceId]) -> StoreResult<Vec<(SpaceId, i64)>> {
        let asked: Vec<String> = spaces.iter().map(ToString::to_string).collect();
        let list = serde_json::to_string(&asked)
            .map_err(|_| StoreError::Invalid("the ids cannot be written as JSON"))?;
        let found: BTreeMap<SpaceId, i64> =
            fetch_list(q(WANTED_OF).bind(list), &self.readers, |row| {
                Ok((parsed(row, "space_id")?, get::<i64>(row, "wanted")?))
            })
            .await?
            .into_iter()
            .collect();
        Ok(spaces
            .iter()
            .map(|space| (*space, found.get(space).copied().unwrap_or(0)))
            .collect())
    }

    async fn placement_of(&self, space: SpaceId) -> StoreResult<Option<PlacementRow>> {
        fetch_opt(q(WHOLE_ROW).bind(space.to_string()), &self.readers, |row| {
            Ok(PlacementRow {
                space: parsed(row, "space_id")?,
                revision: get(row, "revision")?,
                wanted: get(row, "wanted")?,
                minimum: u32::try_from(get::<i64>(row, "minimum")?).unwrap_or(u32::MAX),
                holder: get::<Option<String>>(row, "holder")?.map(NodeId),
            })
        })
        .await
    }

    async fn hold_space(&self, space: SpaceId, node: &NodeId) -> StoreResult<Option<NodeId>> {
        let space = space.to_string();
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        let holder = hold_in(&mut tx, &space, node.as_str()).await?;
        tx.commit().await.map_err(map_error)?;
        Ok(holder.map(NodeId))
    }

    async fn free_space(&self, space: SpaceId, node: &NodeId) -> StoreResult<bool> {
        let space = space.to_string();
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        let freed = execute(
            q(FREE_HOLDER)
                .bind(space.clone())
                .bind(node.as_str().to_owned()),
            &mut *tx,
        )
        .await?
            > 0;
        if freed {
            bump(&mut tx, &space).await?;
        }
        tx.commit().await.map_err(map_error)?;
        Ok(freed)
    }

    async fn free_drained_holder(&self, space: SpaceId, node: &NodeId) -> StoreResult<bool> {
        let space = space.to_string();
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        let standing = fetch_opt(
            q(STATE_OF).bind(node.as_str().to_owned()),
            &mut *tx,
            |row| word(row, "state", MemberState::parse),
        )
        .await?;
        if standing != Some(MemberState::Draining) {
            return Ok(false);
        }
        let running = fetch_opt(
            q(RUNNING_OF_SPACE)
                .bind(space.clone())
                .bind(node.as_str().to_owned()),
            &mut *tx,
            |_| Ok(()),
        )
        .await?;
        if running.is_some() {
            return Ok(false);
        }
        let own = fetch_list(
            q(OWN_OF_SPACE)
                .bind(space.clone())
                .bind(node.as_str().to_owned()),
            &mut *tx,
            |_| Ok(()),
        )
        .await?;
        if !own.is_empty() {
            return Ok(false);
        }
        let freed = execute(
            q(FREE_HOLDER)
                .bind(space.clone())
                .bind(node.as_str().to_owned()),
            &mut *tx,
        )
        .await?
            > 0;
        if !freed {
            return Ok(false);
        }
        bump(&mut tx, &space).await?;
        let detail = serde_json::json!({ "node": node.as_str(), "why": "drained" });
        execute(
            q(HOLDER_FREED_EVENT)
                .bind(openseat_types::id::EventId::new().to_string())
                .bind(super::members::now_ms())
                .bind(space.clone())
                .bind(detail.to_string()),
            &mut *tx,
        )
        .await?;
        tx.commit().await.map_err(map_error)?;
        Ok(true)
    }

    async fn holder_of(&self, space: SpaceId) -> StoreResult<Option<NodeId>> {
        Ok(
            fetch_opt(q(HOLDER).bind(space.to_string()), &self.readers, |row| {
                get::<Option<String>>(row, "holder")
            })
            .await?
            .flatten()
            .map(NodeId),
        )
    }

    async fn own_nodes_of(&self, space: SpaceId) -> StoreResult<Option<Nodes>> {
        let settings = fetch_opt(
            q(SETTINGS_OF_SPACE_READ).bind(space.to_string()),
            &self.readers,
            |row| get::<String>(row, "settings"),
        )
        .await?;
        match settings {
            Some(settings) => rules::own_nodes(&settings),
            None => Ok(None),
        }
    }

    async fn spaces_held_by(&self, node: &NodeId) -> StoreResult<Vec<SpaceId>> {
        fetch_list(
            q(SPACES_HELD_BY).bind(node.as_str().to_owned()),
            &self.readers,
            |row| parsed(row, "space_id"),
        )
        .await
    }

    async fn take_back_spaces(
        &self,
        from: &NodeId,
        to: &NodeId,
        within: std::time::Duration,
    ) -> StoreResult<Vec<SpaceId>> {
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        let standing = fetch_opt(q(STATE_OF).bind(to.as_str().to_owned()), &mut *tx, |row| {
            word(row, "state", MemberState::parse)
        })
        .await?;
        if standing.is_none_or(MemberState::is_ended) {
            return Ok(Vec::new());
        }
        let silent = fetch_opt(
            q(SILENT_FOR)
                .bind(from.as_str().to_owned())
                .bind(super::members::now_ms()),
            &mut *tx,
            |row| get::<i64>(row, "silent"),
        )
        .await?;
        if !rules::silent_within(silent, within) {
            return Ok(Vec::new());
        }
        let mut spaces: Vec<SpaceId> = fetch_list(
            q(TAKE_BACK_HELD)
                .bind(from.as_str().to_owned())
                .bind(to.as_str().to_owned()),
            &mut *tx,
            |row| parsed(row, "space_id"),
        )
        .await?;
        tx.commit().await.map_err(map_error)?;
        spaces.sort_unstable();
        Ok(spaces)
    }

    async fn free_ended_holder(
        &self,
        space: SpaceId,
        node: &NodeId,
        lease: &LeaseHeld,
    ) -> StoreResult<bool> {
        let space = space.to_string();
        let now = super::members::now_ms();
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        let name = fetch_opt(
            q(ENDED_NAME).bind(node.as_str().to_owned()),
            &mut *tx,
            |row| get::<String>(row, "name"),
        )
        .await?;
        let freed = match &name {
            Some(_) => {
                execute(
                    q(FREE_HOLDER)
                        .bind(space.clone())
                        .bind(node.as_str().to_owned()),
                    &mut *tx,
                )
                .await?
                    > 0
            }
            None => false,
        };
        if freed {
            bump(&mut tx, &space).await?;
            let detail = serde_json::json!({ "node": node.as_str(), "name": name });
            execute(
                q(HOLDER_FREED_EVENT)
                    .bind(openseat_types::id::EventId::new().to_string())
                    .bind(now)
                    .bind(space.clone())
                    .bind(detail.to_string()),
                &mut *tx,
            )
            .await?;
        }
        if !super::members::lease_held(&mut tx, lease, now).await? {
            return Err(super::members::lease_lost(&lease.name));
        }
        tx.commit().await.map_err(map_error)?;
        Ok(freed)
    }

    async fn bound_instance(&self, space: SpaceId, user: UserId) -> StoreResult<Option<NodeId>> {
        fetch_opt(
            q(BOUND).bind(space.to_string()).bind(user.to_string()),
            &self.readers,
            |row| Ok(NodeId(get(row, "node_id")?)),
        )
        .await
    }
}
