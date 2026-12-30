//! `space_placement`, `placement_entries` and `bound_instances`: where
//! the instances of a space run among the members of a cluster (stage 5,
//! piece 5.2c1; C84, C99, C115(2), C126).
//!
//! Every write is one transaction that first locks the space's row of
//! `space_placement`, made if absent ([`Tx::guard_placement`], kind C),
//! reads the entries under the lock and decides by the rules of
//! [`crate::placement`]. It raises the row's `revision` when it changed
//! something. There is no retry loop here: the lock lets one decision
//! through at a time.
//!
//! The locks, in their one order: the space's own row where a method has
//! it (only the deletion of a space), the placement row, the rows of the
//! member's entries in the space (locked by the facts a decision reads),
//! then the member's lock, shared, taken before the member's state is read
//! and asked for again at the commit (C94, piece 5.2e1). A
//! succession changes the entries of the member it ends, so it locks them
//! before it takes that member's lock alone (C115(2)).

use super::events::INSERT_EVENTS;
use super::leases::named_lease_lost;
use super::tx::{COUNTER_GONE, End, Tx, TxError, TxResult};
use super::{PgStore, get, parsed, sql, word};
use crate::model::{
    BelowMinimum, Claimed, Dropped, Entry, LeaseHeld, MemberState, NodeId, PlaceClaim,
    PlacementRow, Restamped, RunningPlaces, Unseen,
};
use crate::placement::{self as rules, Facts, Held, HolderWrite, Row, Shrunk, Stamped};
use crate::repo::{PlacementRepo, StoreError, StoreResult};
use openseat_types::id::{SpaceId, UserId, VersionId};
use openseat_types::settings::Nodes;
use sqlx::postgres::PgRow;
use std::collections::BTreeMap;

const ROW: &str = "SELECT wanted, minimum FROM space_placement WHERE space_id = $1";

const WHOLE_ROW: &str = "SELECT space_id, revision, wanted, minimum, holder
    FROM space_placement WHERE space_id = $1";

const HOLDER_OF: &str = "SELECT holder FROM space_placement WHERE space_id = $1";

const SET_HOLDER: &str = "UPDATE space_placement SET holder = $2 WHERE space_id = $1";

const CLEAR_HOLDER: &str = "UPDATE space_placement SET holder = NULL WHERE space_id = $1";

const FREE_HOLDER: &str =
    "UPDATE space_placement SET holder = NULL WHERE space_id = $1 AND holder = $2";

/// How long ago the last heartbeat of the member `$1` was, by the server's clock,
/// when it ended while something of it may run: declared gone as silent,
/// or left with work running and cleaned (C100, C111). One that left so
/// and is not cleaned is succeeded instead.
const SILENT_FOR: &str = "SELECT (extract(epoch FROM clock_timestamp()) * 1000)::bigint
        - COALESCE(last_beat_at, ended_at) AS silent
    FROM nodes WHERE id = $1 AND ended_at IS NOT NULL
        AND ((state = 'gone' AND ended_why = 'silent')
            OR (state = 'left' AND ended_why = 'stopped_running'
                AND cleaned_at IS NOT NULL))";

/// The spaces the member `$1` holds are the member `$2`'s, but for those
/// with an instance elsewhere that is a third member's or still `$1`'s.
const TAKE_BACK_HELD: &str = "UPDATE space_placement
    SET holder = $2, revision = revision + 1
    WHERE holder = $1 AND NOT EXISTS (SELECT 1 FROM remote_instances r
        WHERE r.space_id = space_placement.space_id AND r.kind = 'instance'
            AND r.state <> 'closed' AND r.member_id <> $2)
    RETURNING space_id";

/// The spaces a member holds, in the order of their ids.
const SPACES_HELD_BY: &str =
    "SELECT space_id FROM space_placement WHERE holder = $1 ORDER BY space_id";

/// The name of an ended member: the holder is freed only for one.
const ENDED_NAME: &str = "SELECT name FROM nodes WHERE id = $1 AND ended_at IS NOT NULL";

const FREED_NOW: &str = "SELECT (extract(epoch FROM clock_timestamp()) * 1000)::bigint AS now";

const SPACE_EXISTS: &str = "SELECT 1 AS found FROM spaces WHERE id = $1";

const STATE_OF: &str = "SELECT state FROM nodes WHERE id = $1";

/// The counted entries of the space `$1`: of members that are `joining`,
/// `active` or `draining`, or left as `stopped_running` and are not
/// cleaned (C111).
const COUNTED: &str = "SELECT e.owner_id, e.version_id, e.wanted, e.count, n.state
    FROM placement_entries e JOIN nodes n ON n.id = e.owner_id
    WHERE e.space_id = $1 AND e.owner_kind = 'node'
      AND (n.state IN ('joining', 'active', 'draining')
           OR (n.state = 'left' AND n.ended_why = 'stopped_running'
               AND n.cleaned_at IS NULL))
    ORDER BY e.owner_id, e.version_id, e.wanted";

/// The counted member that has the own instance of the user `$2` in the
/// space `$1`.
const BOUND_COUNTED: &str = "SELECT b.node_id FROM bound_instances b
    JOIN nodes n ON n.id = b.node_id
    WHERE b.space_id = $1 AND b.user_id = $2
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
    WHERE space_id = $1 AND user_id = $2";

/// A claim for the user's own instance adds one to the row's count when
/// the row is the node's, and replaces a row that names another member
/// (one that is not counted, or ended) with a count of one (C131(6)).
const BIND: &str = "INSERT INTO bound_instances (space_id, user_id, node_id, count)
    VALUES ($1, $2, $3, 1)
    ON CONFLICT (space_id, user_id) DO UPDATE SET
        count = CASE WHEN bound_instances.node_id = excluded.node_id
                     THEN bound_instances.count + 1 ELSE 1 END,
        node_id = excluded.node_id";

/// Takes one from the count of the node's row of the user.
const UNBIND_ONE: &str = "UPDATE bound_instances SET count = count - 1
    WHERE space_id = $1 AND user_id = $2 AND node_id = $3";

/// Sets the count of the node's row of the user.
const SET_BOUND_COUNT: &str = "UPDATE bound_instances SET count = $4
    WHERE space_id = $1 AND user_id = $2 AND node_id = $3";

/// Removes the node's row of the user once it has no count left.
const UNBIND_EMPTY: &str = "DELETE FROM bound_instances
    WHERE space_id = $1 AND user_id = $2 AND node_id = $3 AND count <= 0";

/// The rows of the node's users in the space `$1`, with their counts.
const BOUND_OF_NODE_IN_SPACE: &str = "SELECT user_id, count FROM bound_instances
    WHERE space_id = $1 AND node_id = $2 ORDER BY user_id";

const SET_MINIMUM: &str = "UPDATE space_placement SET minimum = $2 WHERE space_id = $1";

const BUMP: &str = "UPDATE space_placement SET revision = revision + 1 WHERE space_id = $1";

/// Raises the space's number and writes `$2` as its minimum when it is
/// given; without one the row's minimum stays as it is.
const RAISE: &str = "UPDATE space_placement
    SET wanted = wanted + 1, minimum = COALESCE($2, minimum), revision = revision + 1
    WHERE space_id = $1
    RETURNING wanted";

/// The space's own settings, read in a transaction that holds its row.
const SETTINGS_OF_SPACE: &str = "SELECT settings FROM spaces WHERE id = $1";

/// Adds `$5` to the entry of the member `$2`, made if absent.
const ADD: &str = "INSERT INTO placement_entries
        (space_id, owner_kind, owner_id, version_id, wanted, count)
    VALUES ($1, 'node', $2, $3, $4, $5)
    ON CONFLICT (space_id, owner_kind, owner_id, version_id, wanted)
    DO UPDATE SET count = placement_entries.count + excluded.count";

/// Sets the count of an entry to `$5`.
const SET_COUNT: &str = "UPDATE placement_entries SET count = $5
    WHERE space_id = $1 AND owner_kind = 'node' AND owner_id = $2
      AND version_id = $3 AND wanted = $4";

const REMOVE: &str = "DELETE FROM placement_entries
    WHERE space_id = $1 AND owner_kind = 'node' AND owner_id = $2
      AND version_id = $3 AND wanted = $4";

/// The count of one entry, whoever its owner is.
const OWN: &str = "SELECT count FROM placement_entries
    WHERE space_id = $1 AND owner_kind = 'node' AND owner_id = $2
      AND version_id = $3 AND wanted = $4";

/// Whether the member `$2` has a run of the space `$1` going.
const RUNNING_OF_SPACE: &str = "SELECT 1 AS running FROM runs
    WHERE space_id = $1 AND node_id = $2 AND state = 'running' LIMIT 1";

/// Locks the entries of the member `$2` in the space `$1`: a claim takes
/// them before it asks for the member's lock, as the succession does
/// (C115(2)).
const LOCK_OWN_OF_SPACE: &str = "SELECT 1 AS locked FROM placement_entries
    WHERE space_id = $1 AND owner_kind = 'node' AND owner_id = $2
    ORDER BY version_id, wanted FOR UPDATE";

/// The entries of the member `$2` in the space `$1`.
const OWN_OF_SPACE: &str = "SELECT space_id, owner_id, version_id, wanted, count
    FROM placement_entries
    WHERE space_id = $1 AND owner_kind = 'node' AND owner_id = $2
    ORDER BY version_id, wanted";

/// The spaces in which the member has places or a user's row.
const SPACES_OF_OWNER: &str = "SELECT space_id FROM placement_entries
    WHERE owner_kind = 'node' AND owner_id = $1
    UNION SELECT space_id FROM bound_instances WHERE node_id = $1
    ORDER BY space_id";

/// The spaces that may have instances on one of these backends: the space or
/// a version of it is there, or the space is on none yet.
const SPACES_ON: &str = "SELECT id AS space_id FROM spaces
    WHERE backend IS NULL OR backend = ANY($1)
    OR EXISTS (SELECT 1 FROM versions
        WHERE versions.space_id = spaces.id AND versions.backend = ANY($1))";

const ENTRIES_OF: &str = "SELECT space_id, owner_id, version_id, wanted, count
    FROM placement_entries WHERE space_id = $1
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
        SELECT e.space_id, e.wanted, SUM(e.count)::bigint AS have
        FROM placement_entries e JOIN nodes n ON n.id = e.owner_id
        WHERE e.owner_kind = 'node'
          AND (n.state IN ('joining', 'active')
               OR (n.state = 'left' AND n.ended_why = 'stopped_running'
                   AND n.cleaned_at IS NULL))
        GROUP BY e.space_id, e.wanted
    ) c ON c.space_id = p.space_id AND c.wanted = p.wanted
    WHERE p.minimum > COALESCE(c.have, 0)
    ORDER BY p.space_id";

const WANTED_OF: &str = "SELECT space_id, wanted FROM space_placement
    WHERE space_id = ANY($1)";

const DELETE_ENTRIES_OF_SPACE: &str = "DELETE FROM placement_entries WHERE space_id = $1";
const DELETE_BOUND_OF_SPACE: &str = "DELETE FROM bound_instances WHERE space_id = $1";
const DELETE_PLACEMENT_OF_SPACE: &str = "DELETE FROM space_placement WHERE space_id = $1";

/// Locks the entries of the member `$1`, in the order of their keys: the
/// rows a succession moves, locked before the member's lock is taken
/// alone. A claim holds its entry's rows before it takes the member's
/// lock; the succession takes the two in that order too, or they would
/// wait for each other (C115(2)).
const LOCK_ENTRIES_OF_OWNER: &str = "SELECT space_id FROM placement_entries
    WHERE owner_kind = 'node' AND owner_id = $1
    ORDER BY space_id, version_id, wanted FOR UPDATE";

/// The placement rows of the spaces `$1` holds, in the order of their ids:
/// a claim takes its space's row before its entry, so a succession takes
/// the rows of the spaces it moves first (C157).
pub(super) const LOCK_HELD_OF_NODE: &str = "SELECT space_id FROM space_placement
    WHERE holder = $1 ORDER BY space_id FOR UPDATE";

/// As [`LOCK_ENTRIES_OF_OWNER`], the rows of its users' own instances.
const LOCK_BOUND_OF_NODE: &str = "SELECT space_id FROM bound_instances
    WHERE node_id = $1 ORDER BY space_id, user_id FOR UPDATE";

const MOVE_ENTRIES: &str = "UPDATE placement_entries SET owner_id = $2
    WHERE owner_kind = 'node' AND owner_id = $1";
const MOVE_BOUND: &str = "UPDATE bound_instances SET node_id = $2 WHERE node_id = $1";

/// The spaces the earlier member held are the successor's (C83, C100);
/// the rows are locked in the order of their ids, as every writer of
/// several placement rows does.
const MOVE_HELD: &str = "UPDATE space_placement SET holder = $2
    WHERE space_id IN (SELECT space_id FROM space_placement WHERE holder = $1
                       ORDER BY space_id FOR UPDATE)";

const PLACES_OF_OWNER: &str = "SELECT COALESCE(SUM(count), 0)::bigint AS places
    FROM placement_entries WHERE owner_kind = 'node' AND owner_id = $1";
const DELETE_ENTRIES_OF_OWNER: &str = "DELETE FROM placement_entries
    WHERE owner_kind = 'node' AND owner_id = $1";
const DELETE_BOUND_OF_NODE: &str = "DELETE FROM bound_instances WHERE node_id = $1";

/// Removes the entries of the member `$1` that no transaction holds. The
/// member's own orderly stop holds the member's lock alone when it runs
/// this, so it must not wait for a row: a claim of the member that holds
/// one waits for that lock, and will find the member ended and write
/// nothing. A row it holds stays as it was and is removed with the
/// member's own row ([`DELETE_OWNERLESS_ENTRIES`]); it is counted for
/// nothing meanwhile, since the member left as `stopped`.
const DELETE_FREE_ENTRIES_OF_OWNER: &str = "DELETE FROM placement_entries
    WHERE ctid IN (SELECT ctid FROM placement_entries
                   WHERE owner_kind = 'node' AND owner_id = $1
                   FOR UPDATE SKIP LOCKED)";
/// As [`DELETE_FREE_ENTRIES_OF_OWNER`], the rows of its users' own
/// instances.
const DELETE_FREE_BOUND_OF_NODE: &str = "DELETE FROM bound_instances
    WHERE ctid IN (SELECT ctid FROM bound_instances
                   WHERE node_id = $1
                   FOR UPDATE SKIP LOCKED)";

/// The entries of members whose own row is removed.
pub(crate) const DELETE_OWNERLESS_ENTRIES: &str = "DELETE FROM placement_entries e
    WHERE e.owner_kind = 'node'
      AND NOT EXISTS (SELECT 1 FROM nodes n WHERE n.id = e.owner_id)";
/// As [`DELETE_OWNERLESS_ENTRIES`], the rows of users' own instances.
pub(crate) const DELETE_OWNERLESS_BOUND: &str = "DELETE FROM bound_instances b
    WHERE NOT EXISTS (SELECT 1 FROM nodes n WHERE n.id = b.node_id)";

fn found(_: &PgRow) -> StoreResult<()> {
    Ok(())
}

fn count_from(row: &PgRow) -> StoreResult<i64> {
    get(row, "count")
}

fn row_from(row: &PgRow) -> StoreResult<Row> {
    Ok(Row {
        wanted: get(row, "wanted")?,
        minimum: get(row, "minimum")?,
    })
}

fn state_from(row: &PgRow) -> StoreResult<MemberState> {
    word(row, "state", MemberState::parse)
}

fn peer_from(row: &PgRow) -> StoreResult<(String, Option<String>)> {
    Ok((get(row, "node_id")?, get(row, "published")?))
}

fn node_from(row: &PgRow) -> StoreResult<String> {
    get(row, "node_id")
}

fn settings_from(row: &PgRow) -> StoreResult<String> {
    get(row, "settings")
}

fn entry_from(row: &PgRow) -> StoreResult<Entry> {
    Ok(Entry {
        space: parsed(row, "space_id")?,
        owner: NodeId(get(row, "owner_id")?),
        version: parsed(row, "version_id")?,
        wanted: get(row, "wanted")?,
        count: u32::try_from(get::<i64, _>(row, "count")?).unwrap_or(u32::MAX),
    })
}

fn held_from(row: &PgRow) -> StoreResult<Held> {
    Ok(Held {
        owner: get(row, "owner_id")?,
        version: get(row, "version_id")?,
        wanted: get(row, "wanted")?,
        count: get(row, "count")?,
        draining: state_from(row)? == MemberState::Draining,
    })
}

fn below_from(row: &PgRow) -> StoreResult<BelowMinimum> {
    Ok(BelowMinimum {
        space: parsed(row, "space_id")?,
        wanted: get(row, "wanted")?,
        missing: u32::try_from(get::<i64, _>(row, "missing")?).unwrap_or(u32::MAX),
    })
}

fn wanted_from(row: &PgRow) -> StoreResult<(SpaceId, i64)> {
    Ok((parsed(row, "space_id")?, get(row, "wanted")?))
}

fn placement_from(row: &PgRow) -> StoreResult<PlacementRow> {
    Ok(PlacementRow {
        space: parsed(row, "space_id")?,
        revision: get(row, "revision")?,
        wanted: get(row, "wanted")?,
        minimum: u32::try_from(get::<i64, _>(row, "minimum")?).unwrap_or(u32::MAX),
        holder: get::<Option<String>, _>(row, "holder")?.map(NodeId),
    })
}

fn limit(count: i64) -> u32 {
    u32::try_from(count).unwrap_or(u32::MAX)
}

/// Removes everything of placement that a space has, in the transaction
/// that deletes the space, which holds the space's own row: the
/// placement row's lock is taken after it (F28), so that a claim decided
/// before is seen and one that comes after finds no space.
pub(crate) async fn delete_of_space_in(tx: &mut Tx<'_>, space: &str) -> TxResult<()> {
    tx.guard_placement(space).await?;
    for text in [
        DELETE_ENTRIES_OF_SPACE,
        DELETE_BOUND_OF_SPACE,
        DELETE_PLACEMENT_OF_SPACE,
    ] {
        tx.execute(sql(text).bind(space)).await?;
    }
    Ok(())
}

/// Raises the `wanted` number of `space` in the caller's transaction,
/// which holds the space's own row, and writes the minimum the space's
/// own settings set, when it sets one (stage 5, piece 5.2c2): every write
/// that changes what a spec is built from calls this, so that the number
/// moves with the write and not after it. The placement row is made when
/// it is absent. The new number; `None` when the space does not exist,
/// and nothing is made for it.
pub(crate) async fn raise_in(tx: &mut Tx<'_>, space: &str) -> TxResult<Option<i64>> {
    let Some(settings) = tx
        .optional(sql(SETTINGS_OF_SPACE).bind(space), settings_from)
        .await?
    else {
        return Ok(None);
    };
    let minimum = rules::own_minimum(&settings)?;
    tx.guard_placement(space).await?;
    let wanted = tx
        .optional(sql(RAISE).bind(space).bind(minimum), |row| {
            get(row, "wanted")
        })
        .await?;
    // The change names the holder of a space that is kept on one member
    // from the instances there are, and frees one that is not (C75).
    match rules::own_nodes(&settings)? {
        Some(Nodes::One) => {
            let facts = facts_in(tx, space, "", None).await?;
            if facts.holder.is_none()
                && let Some(named) = rules::named_holder(&facts.held)
            {
                write_holder(tx, space, &HolderWrite::Set(named)).await?;
            }
        }
        Some(Nodes::Any) => {
            tx.execute(sql(CLEAR_HOLDER).bind(space)).await?;
        }
        None => {}
    }
    Ok(wanted)
}

/// Writes what a decision called for in the holder column.
async fn write_holder(tx: &mut Tx<'_>, space: &str, write: &HolderWrite) -> TxResult<()> {
    match write {
        HolderWrite::Set(node) => {
            tx.execute(sql(SET_HOLDER).bind(space).bind(node.as_str()))
                .await?;
        }
    }
    Ok(())
}

/// The member that holds `space` for `node`'s call, in the caller's
/// transaction, which has the placement row's lock (C75): the one the
/// row names, else the one named by the instances there are, else
/// `node`, written into the row. `None` for a space that does not
/// exist, or when `node` may hold no places.
pub(crate) async fn hold_in(tx: &mut Tx<'_>, space: &str, node: &str) -> TxResult<Option<String>> {
    let facts = facts_in(tx, space, node, None).await?;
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
    write_holder(tx, space, &HolderWrite::Set(holder.clone())).await?;
    tx.execute(sql(BUMP).bind(space)).await?;
    Ok(Some(holder))
}

/// Locks what the member `node` holds, before a succession takes the
/// member's lock alone (C115(2)).
pub(crate) async fn lock_of_member_in(tx: &mut Tx<'_>, node: &str) -> TxResult<()> {
    tx.all(sql(LOCK_HELD_OF_NODE).bind(node), found).await?;
    tx.all(sql(LOCK_ENTRIES_OF_OWNER).bind(node), found).await?;
    tx.all(sql(LOCK_BOUND_OF_NODE).bind(node), found).await?;
    Ok(())
}

/// Gives what the member `from` holds to its successor `to`, in the
/// transaction of the succession.
pub(crate) async fn move_member_in(tx: &mut Tx<'_>, from: &str, to: &str) -> TxResult<()> {
    tx.execute(sql(MOVE_ENTRIES).bind(from).bind(to)).await?;
    tx.execute(sql(MOVE_BOUND).bind(from).bind(to)).await?;
    tx.execute(sql(MOVE_HELD).bind(from).bind(to)).await?;
    Ok(())
}

/// Removes the entries of an ended member and the rows of its users' own
/// instances, in the transaction that cleans it. How many places and how
/// many users' rows went. The member is ended: no writer of it commits,
/// and the cleaning takes no lock of the member that one could wait for.
pub(crate) async fn clean_member_in(tx: &mut Tx<'_>, node: &str) -> TxResult<(u32, u32)> {
    let places = tx
        .one(sql(PLACES_OF_OWNER).bind(node), |row| get(row, "places"))
        .await?;
    tx.execute(sql(DELETE_ENTRIES_OF_OWNER).bind(node)).await?;
    let bound = tx.execute(sql(DELETE_BOUND_OF_NODE).bind(node)).await?;
    Ok((limit(places), u32::try_from(bound).unwrap_or(u32::MAX)))
}

/// Removes what a member that stops everything leaves, in the
/// transaction of its orderly stop, without waiting for a row.
pub(crate) async fn leave_in(tx: &mut Tx<'_>, node: &str) -> TxResult<()> {
    tx.execute(sql(DELETE_FREE_ENTRIES_OF_OWNER).bind(node))
        .await?;
    tx.execute(sql(DELETE_FREE_BOUND_OF_NODE).bind(node))
        .await?;
    Ok(())
}

/// What a decision about `space` reads under the placement row's lock,
/// for the member `node` and, with `user`, that user's own instance.
async fn facts_in(tx: &mut Tx<'_>, space: &str, node: &str, user: Option<&str>) -> TxResult<Facts> {
    let row = match tx.optional(sql(ROW).bind(space), row_from).await? {
        Some(row) => row,
        // A test took the guard out, and with it the statement that
        // makes the row.
        None if tx.unguarded() => Row {
            wanted: 0,
            minimum: 0,
        },
        // The row went between its insert and its lock: a space deleted
        // just now. The transaction is run again and finds no space.
        None => return Err(TxError::Retry(COUNTER_GONE)),
    };
    let exists = tx
        .optional(sql(SPACE_EXISTS).bind(space), found)
        .await?
        .is_some();
    // The member's state is read under its lock, shared, to the commit: a
    // drain cannot commit between the read and the commit (piece 5.2e1).
    // The member's entries in the space come first: the succession locks
    // the entries of the member, then the member's lock alone (C94,
    // C115(2)), and a claim that took the lock first would wait for them.
    tx.all(sql(LOCK_OWN_OF_SPACE).bind(space).bind(node), found)
        .await?;
    tx.lock_member_shared(node).await?;
    let standing = tx.optional(sql(STATE_OF).bind(node), state_from).await?;
    let held = tx.all(sql(COUNTED).bind(space), held_from).await?;
    let bound = match user {
        Some(user) => {
            tx.optional(sql(BOUND_COUNTED).bind(space).bind(user), node_from)
                .await?
        }
        None => None,
    };
    let holder = tx
        .optional(sql(HOLDER_OF).bind(space), |row| {
            get::<Option<String>, _>(row, "holder")
        })
        .await?
        .flatten();
    Ok(Facts {
        row: exists.then_some(row),
        standing,
        held,
        bound,
        holder,
        peers: Vec::new(),
    })
}

/// The active members that the spread of a minimum compares the claimant
/// with (C166), read under the placement row's lock: whether each can
/// start `version`.
async fn peers_in(tx: &mut Tx<'_>, version: &str) -> TxResult<Vec<rules::Peer>> {
    let rows = tx.all(sql(ACTIVE_PEERS), peer_from).await?;
    Ok(rows
        .into_iter()
        .map(|(id, published)| rules::Peer {
            id,
            can_start: rules::can_start(published.as_deref(), version),
        })
        .collect())
}

/// Sets an entry's count, and removes the row at zero.
async fn set_count(tx: &mut Tx<'_>, key: (&str, &str, &str, i64), count: i64) -> TxResult<()> {
    let (space, node, version, wanted) = key;
    if count > 0 {
        tx.execute(
            sql(SET_COUNT)
                .bind(space)
                .bind(node)
                .bind(version)
                .bind(wanted)
                .bind(count),
        )
        .await?;
    } else {
        tx.execute(
            sql(REMOVE)
                .bind(space)
                .bind(node)
                .bind(version)
                .bind(wanted),
        )
        .await?;
    }
    Ok(())
}

async fn own_count(tx: &mut Tx<'_>, key: (&str, &str, &str, i64)) -> TxResult<i64> {
    let (space, node, version, wanted) = key;
    Ok(tx
        .optional(
            sql(OWN).bind(space).bind(node).bind(version).bind(wanted),
            count_from,
        )
        .await?
        .unwrap_or(0))
}

async fn claim_in(tx: &mut Tx<'_>, claim: &PlaceClaim) -> TxResult<End<Claimed>> {
    let space = claim.space.to_string();
    let node = claim.node.as_str();
    let user = claim.user.map(|user| user.to_string());
    tx.guard_placement(&space).await?;
    let mut facts = facts_in(tx, &space, node, user.as_deref()).await?;
    if facts.spread_matters(claim) {
        facts.peers = peers_in(tx, &claim.version.to_string()).await?;
    }
    let verdict = rules::claim(&facts, claim);
    if verdict.minimum.is_none() && verdict.holder.is_none() && verdict.answer != Claimed::Yes {
        return Ok(End::Rollback(verdict.answer));
    }
    if let Some(minimum) = verdict.minimum {
        tx.execute(sql(SET_MINIMUM).bind(&space).bind(minimum))
            .await?;
    }
    if let Some(write) = &verdict.holder {
        write_holder(tx, &space, write).await?;
    }
    if verdict.answer == Claimed::Yes {
        tx.execute(
            sql(ADD)
                .bind(&space)
                .bind(node)
                .bind(claim.version.to_string())
                .bind(claim.wanted)
                .bind(1_i64),
        )
        .await?;
        if let Some(user) = &user {
            tx.execute(sql(BIND).bind(&space).bind(user).bind(node))
                .await?;
        }
    }
    tx.execute(sql(BUMP).bind(&space)).await?;
    Ok(End::Commit(verdict.answer))
}

async fn release_in(
    tx: &mut Tx<'_>,
    node: &str,
    space: &str,
    version: &str,
    wanted: i64,
    user: Option<&str>,
) -> TxResult<End<()>> {
    tx.guard_placement(space).await?;
    let key = (space, node, version, wanted);
    let have = own_count(tx, key).await?;
    let mut changed = have > 0;
    if have > 0 {
        set_count(tx, key, have - 1).await?;
    }
    if let Some(user) = user {
        changed |= unbind_one(tx, node, space, user).await?;
    }
    if !changed {
        return Ok(End::Rollback(()));
    }
    tx.execute(sql(BUMP).bind(space)).await?;
    Ok(End::Commit(()))
}

/// Takes one from the count of the node's row of the user, and removes
/// the row at zero. Whether the node had the row.
async fn unbind_one(tx: &mut Tx<'_>, node: &str, space: &str, user: &str) -> TxResult<bool> {
    let had = tx
        .execute(sql(UNBIND_ONE).bind(space).bind(user).bind(node))
        .await?
        > 0;
    if had {
        tx.execute(sql(UNBIND_EMPTY).bind(space).bind(user).bind(node))
            .await?;
    }
    Ok(had)
}

/// Records `space.holder_freed` in the caller's transaction, which has
/// freed the holder.
async fn holder_freed_event(
    tx: &mut Tx<'_>,
    space: &str,
    detail: serde_json::Value,
) -> TxResult<()> {
    let now = tx
        .one(sql(FREED_NOW), |row| get::<i64, _>(row, "now"))
        .await?;
    tx.execute(
        sql(INSERT_EVENTS)
            .bind(vec![openseat_types::id::EventId::new().to_string()])
            .bind(vec![now])
            .bind(vec![Some(space.to_owned())])
            .bind(vec![None::<String>])
            .bind(vec!["space.holder_freed".to_owned()])
            .bind(vec![None::<String>])
            .bind(vec![detail.to_string()])
            .bind(vec![None::<String>]),
    )
    .await?;
    Ok(())
}

async fn shrink_in(
    tx: &mut Tx<'_>,
    node: &str,
    space: &str,
    version: &str,
    wanted: i64,
    min: u32,
    user: Option<&str>,
) -> TxResult<End<bool>> {
    tx.guard_placement(space).await?;
    let facts = facts_in(tx, space, node, None).await?;
    let verdict = rules::shrink(&facts, node, version, wanted, min);
    let shrunk = verdict.answer != Shrunk::Refused;
    if verdict.minimum.is_none() && verdict.answer != Shrunk::Subtract {
        return Ok(End::Rollback(shrunk));
    }
    if let Some(minimum) = verdict.minimum {
        tx.execute(sql(SET_MINIMUM).bind(space).bind(minimum))
            .await?;
    }
    if verdict.answer == Shrunk::Subtract {
        let have = facts.own(node, version, wanted);
        set_count(tx, (space, node, version, wanted), have - 1).await?;
        if let Some(user) = user {
            unbind_one(tx, node, space, user).await?;
        }
        // A draining holder's last place frees the holder, in the same
        // transaction (piece 5.2e1).
        if rules::frees_holder(&facts, node)
            && tx.execute(sql(FREE_HOLDER).bind(space).bind(node)).await? > 0
        {
            holder_freed_event(
                tx,
                space,
                serde_json::json!({ "node": node, "why": "drained" }),
            )
            .await?;
        }
    }
    tx.execute(sql(BUMP).bind(space)).await?;
    Ok(End::Commit(shrunk))
}

async fn restamp_in(
    tx: &mut Tx<'_>,
    node: &str,
    space: &str,
    version: &str,
    from: i64,
    to: i64,
    max: u32,
) -> TxResult<End<Restamped>> {
    tx.guard_placement(space).await?;
    let facts = facts_in(tx, space, node, None).await?;
    let (moved, left) = match rules::restamp(&facts, node, version, from, to, max) {
        Stamped::Stale => return Ok(End::Rollback(Restamped::Stale)),
        Stamped::Moved { moved, left } => (moved, left),
    };
    let answer = Restamped::Moved { left: limit(left) };
    if moved < 1 {
        return Ok(End::Rollback(answer));
    }
    set_count(tx, (space, node, version, from), left).await?;
    tx.execute(
        sql(ADD)
            .bind(space)
            .bind(node)
            .bind(version)
            .bind(to)
            .bind(moved),
    )
    .await?;
    tx.execute(sql(BUMP).bind(space)).await?;
    Ok(End::Commit(answer))
}

/// The comparison for one space: `runs` is what the member runs of it.
async fn compare_in(
    tx: &mut Tx<'_>,
    node: &str,
    space: SpaceId,
    runs: &BTreeMap<(VersionId, i64), i64>,
    users: &BTreeMap<UserId, i64>,
) -> TxResult<End<Vec<Dropped>>> {
    let text = space.to_string();
    tx.guard_placement(&text).await?;
    let own = tx
        .all(sql(OWN_OF_SPACE).bind(&text).bind(node), entry_from)
        .await?;
    let mut changed = false;
    let mut have: BTreeMap<(VersionId, i64), i64> = BTreeMap::new();
    for entry in own {
        let key = (entry.version, entry.wanted);
        let runs_now = runs.get(&key).copied().unwrap_or(0);
        let count = i64::from(entry.count);
        if count > runs_now {
            let version = entry.version.to_string();
            set_count(tx, (&text, node, &version, entry.wanted), runs_now).await?;
            changed = true;
        }
        have.insert(key, count.min(runs_now));
    }
    // The rows of the node's users are put right with the entries
    // (C131(6)): a count above what the node runs of the user's own
    // instances is lowered to it, and the row goes at zero.
    let bound = tx
        .all(sql(BOUND_OF_NODE_IN_SPACE).bind(&text).bind(node), |row| {
            Ok((
                parsed::<UserId>(row, "user_id")?,
                get::<i64, _>(row, "count")?,
            ))
        })
        .await?;
    for (user, count) in bound {
        let runs_now = users.get(&user).copied().unwrap_or(0);
        if count > runs_now {
            let user = user.to_string();
            tx.execute(
                sql(SET_BOUND_COUNT)
                    .bind(&text)
                    .bind(&user)
                    .bind(node)
                    .bind(runs_now),
            )
            .await?;
            tx.execute(sql(UNBIND_EMPTY).bind(&text).bind(&user).bind(node))
                .await?;
            changed = true;
        }
    }
    let mut dropped = Vec::new();
    for ((version, wanted), runs_now) in runs {
        let lacking = runs_now - have.get(&(*version, *wanted)).copied().unwrap_or(0);
        if lacking > 0 {
            dropped.push(Dropped {
                space,
                version: *version,
                wanted: *wanted,
                lacking: limit(lacking),
            });
        }
    }
    if !changed {
        // Nothing is kept: not the row the guard may have made either.
        return Ok(End::Rollback(dropped));
    }
    tx.execute(sql(BUMP).bind(&text)).await?;
    Ok(End::Commit(dropped))
}

/// What a member runs of one space: its places by version and number,
/// and its users' own instances by user.
#[derive(Default)]
struct Running {
    places: BTreeMap<(VersionId, i64), i64>,
    users: BTreeMap<UserId, i64>,
}

impl PgStore {
    /// A handle that writes as a member writes the places of that member
    /// only (C131 round b): the fence is the handle's member, and a `node`
    /// that is another is refused. The base handle names any.
    fn writes_for(&self, node: &NodeId) -> StoreResult<()> {
        match self.fence.member() {
            Some((own, _)) if own != node.as_str() => Err(StoreError::Invalid(
                "a handle that writes as a member writes the places of that member only",
            )),
            _ => Ok(()),
        }
    }
}

impl PlacementRepo for PgStore {
    async fn claim_place(&self, claim: &PlaceClaim) -> StoreResult<Claimed> {
        self.writes_for(&claim.node)?;
        with_retry!(self, "claim_place", |tx| { claim_in(tx, claim).await })
    }

    async fn release_place(
        &self,
        node: &NodeId,
        space: SpaceId,
        version: VersionId,
        wanted: i64,
        user: Option<UserId>,
    ) -> StoreResult<()> {
        self.writes_for(node)?;
        let (space, version) = (space.to_string(), version.to_string());
        let user = user.map(|user| user.to_string());
        with_retry!(self, "release_place", |tx| {
            release_in(tx, node.as_str(), &space, &version, wanted, user.as_deref()).await
        })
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
        self.writes_for(node)?;
        let (space, version) = (space.to_string(), version.to_string());
        let user = user.map(|user| user.to_string());
        with_retry!(self, "shrink_place", |tx| {
            shrink_in(
                tx,
                node.as_str(),
                &space,
                &version,
                wanted,
                min,
                user.as_deref(),
            )
            .await
        })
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
        self.writes_for(node)?;
        let (space, version) = (space.to_string(), version.to_string());
        with_retry!(self, "restamp_place", |tx| {
            restamp_in(tx, node.as_str(), &space, &version, from, to, max).await
        })
    }

    async fn declare_place(&self, space: SpaceId, wanted: i64, min: u32) -> StoreResult<i64> {
        let space = space.to_string();
        with_retry!(self, "declare_place", |tx| {
            tx.guard_placement(&space).await?;
            let facts = facts_in(tx, &space, "", None).await?;
            let Some(row) = facts.row else {
                return Ok(End::Rollback(0));
            };
            if row.wanted == wanted && row.minimum != i64::from(min) {
                tx.execute(sql(SET_MINIMUM).bind(&space).bind(i64::from(min)))
                    .await?;
                tx.execute(sql(BUMP).bind(&space)).await?;
            }
            // The row may be new: it is kept either way.
            Ok(End::Commit(row.wanted))
        })
    }

    async fn make_place(&self, space: SpaceId) -> StoreResult<i64> {
        let space = space.to_string();
        with_retry!(self, "make_place", |tx| {
            tx.guard_placement(&space).await?;
            let facts = facts_in(tx, &space, "", None).await?;
            let Some(row) = facts.row else {
                return Ok(End::Rollback(0));
            };
            // The row may be new: it is kept. One that was there is left
            // as it is, whatever its minimum.
            Ok(End::Commit(row.wanted))
        })
    }

    async fn raise_wanted(&self, space: SpaceId, min: u32) -> StoreResult<i64> {
        let space = space.to_string();
        with_retry!(self, "raise_wanted", |tx| {
            tx.guard_placement(&space).await?;
            if facts_in(tx, &space, "", None).await?.row.is_none() {
                return Err(StoreError::NotFound.into());
            }
            let wanted = tx
                .optional(sql(RAISE).bind(&space).bind(i64::from(min)), |row| {
                    get(row, "wanted")
                })
                .await?
                .ok_or(StoreError::NotFound)?;
            Ok(End::Commit(wanted))
        })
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
        let held: Vec<SpaceId> = self
            .fetch_list(sql(SPACES_OF_OWNER).bind(node.as_str()), |row| {
                parsed(row, "space_id")
            })
            .await?;
        for space in held {
            by_space.entry(space).or_default();
        }
        let mut unknown = unseen.spaces.clone();
        if !unseen.backends.is_empty() {
            let on: Vec<SpaceId> = self
                .fetch_list(sql(SPACES_ON).bind(unseen.backends.clone()), |row| {
                    parsed(row, "space_id")
                })
                .await?;
            unknown.extend(on);
        }
        for space in unknown {
            by_space.remove(&space);
        }
        let mut dropped = Vec::new();
        for (space, runs) in &by_space {
            let found = with_retry!(self, "set_own_entries", |tx| {
                compare_in(tx, node.as_str(), *space, &runs.places, &runs.users).await
            })?;
            dropped.extend(found);
        }
        Ok(dropped)
    }

    async fn entries_of(&self, space: SpaceId) -> StoreResult<Vec<Entry>> {
        self.fetch_list(sql(ENTRIES_OF).bind(space.to_string()), entry_from)
            .await
    }

    async fn entries_all(&self) -> StoreResult<Vec<Entry>> {
        self.fetch_list(sql(ENTRIES_ALL), entry_from).await
    }

    async fn below_minimum(&self) -> StoreResult<Vec<BelowMinimum>> {
        self.fetch_list(sql(BELOW_MINIMUM), below_from).await
    }

    async fn wanted_of(&self, spaces: &[SpaceId]) -> StoreResult<Vec<(SpaceId, i64)>> {
        let asked: Vec<String> = spaces.iter().map(ToString::to_string).collect();
        let found: BTreeMap<SpaceId, i64> = self
            .fetch_list(sql(WANTED_OF).bind(asked), wanted_from)
            .await?
            .into_iter()
            .collect();
        Ok(spaces
            .iter()
            .map(|space| (*space, found.get(space).copied().unwrap_or(0)))
            .collect())
    }

    async fn placement_of(&self, space: SpaceId) -> StoreResult<Option<PlacementRow>> {
        self.fetch_opt(sql(WHOLE_ROW).bind(space.to_string()), placement_from)
            .await
    }

    async fn hold_space(&self, space: SpaceId, node: &NodeId) -> StoreResult<Option<NodeId>> {
        self.writes_for(node)?;
        let space = space.to_string();
        with_retry!(self, "hold_space", |tx| {
            tx.guard_placement(&space).await?;
            let holder = hold_in(tx, &space, node.as_str()).await?;
            Ok(End::Commit(holder.map(NodeId)))
        })
    }

    async fn free_space(&self, space: SpaceId, node: &NodeId) -> StoreResult<bool> {
        self.writes_for(node)?;
        let space = space.to_string();
        with_retry!(self, "free_space", |tx| {
            tx.guard_placement(&space).await?;
            let freed = tx
                .execute(sql(FREE_HOLDER).bind(&space).bind(node.as_str()))
                .await?
                > 0;
            if freed {
                tx.execute(sql(BUMP).bind(&space)).await?;
            }
            Ok(End::Commit(freed))
        })
    }

    async fn free_drained_holder(&self, space: SpaceId, node: &NodeId) -> StoreResult<bool> {
        self.writes_for(node)?;
        let space = space.to_string();
        with_retry!(self, "free_drained_holder", |tx| {
            tx.guard_placement(&space).await?;
            // Only a member that drains gives up a place, and the state is
            // read under the member's lock (piece 5.2e1).
            tx.lock_member_shared(node.as_str()).await?;
            let standing = tx
                .optional(sql(STATE_OF).bind(node.as_str()), state_from)
                .await?;
            if standing != Some(MemberState::Draining) {
                return Ok(End::Commit(false));
            }
            // A run of the space that goes keeps the place too.
            if tx
                .optional(
                    sql(RUNNING_OF_SPACE).bind(&space).bind(node.as_str()),
                    found,
                )
                .await?
                .is_some()
            {
                return Ok(End::Commit(false));
            }
            // Nothing of the space may be counted at the node: an instance
            // counts until it is retired.
            let own = tx
                .all(sql(OWN_OF_SPACE).bind(&space).bind(node.as_str()), found)
                .await?;
            if !own.is_empty() {
                return Ok(End::Commit(false));
            }
            let freed = tx
                .execute(sql(FREE_HOLDER).bind(&space).bind(node.as_str()))
                .await?
                > 0;
            if !freed {
                return Ok(End::Commit(false));
            }
            tx.execute(sql(BUMP).bind(&space)).await?;
            holder_freed_event(
                tx,
                &space,
                serde_json::json!({ "node": node.as_str(), "why": "drained" }),
            )
            .await?;
            Ok(End::Commit(true))
        })
    }

    async fn holder_of(&self, space: SpaceId) -> StoreResult<Option<NodeId>> {
        Ok(self
            .fetch_opt(sql(HOLDER_OF).bind(space.to_string()), |row| {
                get::<Option<String>, _>(row, "holder")
            })
            .await?
            .flatten()
            .map(NodeId))
    }

    async fn own_nodes_of(&self, space: SpaceId) -> StoreResult<Option<Nodes>> {
        let settings = self
            .fetch_opt(
                sql(SETTINGS_OF_SPACE).bind(space.to_string()),
                settings_from,
            )
            .await?;
        match settings {
            Some(settings) => rules::own_nodes(&settings),
            None => Ok(None),
        }
    }

    async fn spaces_held_by(&self, node: &NodeId) -> StoreResult<Vec<SpaceId>> {
        self.fetch_list(sql(SPACES_HELD_BY).bind(node.as_str()), |row| {
            parsed(row, "space_id")
        })
        .await
    }

    async fn take_back_spaces(
        &self,
        from: &NodeId,
        to: &NodeId,
        within: std::time::Duration,
    ) -> StoreResult<Vec<SpaceId>> {
        self.writes_for(to)?;
        with_retry!(self, "take_back_spaces", |tx| {
            // The rows in the order of their ids, as every writer of
            // several takes them. A row the janitor frees meanwhile is
            // waited for, and then has no such holder.
            tx.guard_row(sql(LOCK_HELD_OF_NODE).bind(from.as_str()))
                .await?;
            tx.lock_member_shared(to.as_str()).await?;
            let standing = tx
                .optional(sql(STATE_OF).bind(to.as_str()), state_from)
                .await?;
            if standing.is_none_or(MemberState::is_ended) {
                return Ok(End::Rollback(Vec::new()));
            }
            // Read under the locks: the time they were waited for counts.
            let silent = tx
                .optional(sql(SILENT_FOR).bind(from.as_str()), |row| {
                    get::<i64, _>(row, "silent")
                })
                .await?;
            if !rules::silent_within(silent, within) {
                return Ok(End::Rollback(Vec::new()));
            }
            let mut spaces: Vec<SpaceId> = tx
                .all(
                    sql(TAKE_BACK_HELD).bind(from.as_str()).bind(to.as_str()),
                    |row| parsed(row, "space_id"),
                )
                .await?;
            spaces.sort_unstable();
            Ok(End::Commit(spaces))
        })
    }

    async fn free_ended_holder(
        &self,
        space: SpaceId,
        node: &NodeId,
        lease: &LeaseHeld,
    ) -> StoreResult<bool> {
        let space = space.to_string();
        with_retry!(self, "free_ended_holder", |tx| {
            tx.guard_placement(&space).await?;
            let name: Option<String> = tx
                .optional(sql(ENDED_NAME).bind(node.as_str()), |row| get(row, "name"))
                .await?;
            let freed = match name {
                Some(_) => {
                    tx.execute(sql(FREE_HOLDER).bind(&space).bind(node.as_str()))
                        .await?
                        > 0
                }
                None => false,
            };
            if freed {
                tx.execute(sql(BUMP).bind(&space)).await?;
                let detail = serde_json::json!({
                    "node": node.as_str(),
                    "name": name,
                });
                holder_freed_event(tx, &space, detail).await?;
            }
            if !tx.lease_held(lease).await? {
                return Err(named_lease_lost(&lease.name).into());
            }
            Ok(End::Commit(freed))
        })
    }

    async fn bound_instance(&self, space: SpaceId, user: UserId) -> StoreResult<Option<NodeId>> {
        self.fetch_opt(
            sql(BOUND).bind(space.to_string()).bind(user.to_string()),
            |row| Ok(NodeId(get(row, "node_id")?)),
        )
        .await
    }
}
