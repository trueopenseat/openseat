//! `nodes`, `node_beats` and `space_placement`: the members of a cluster
//! (stage 5, piece 5.2a1; C81, C82, C94, C96, C108, C111).
//!
//! A member is ended by one function, [`end_on`], whatever ends it: the
//! janitor's declaration, a successor, a join or a command that finds a
//! stale row, or the member's own orderly stop. Its caller holds the
//! member's lock alone. It deletes the heartbeat's row, sets the state
//! and copies the heartbeat's time into `last_beat_at`; it writes to no
//! other table. The succession alone goes on, in the same transaction, to
//! move and end what the earlier member left in other tables: the earlier
//! process has ended (C93), so no writer of it is left to hold those rows
//! (C108).
//!
//! The times of a member are the server's own (`clock_timestamp()`), read
//! by the statement that writes them.

use super::deploys::fault_text;
use super::events::INSERT_EVENTS;
use super::leases::{Fence, HUB_LEASE, member_key, named_lease_lost};
use super::tx::{End, Tx, TxResult};
use super::{PgStore, corrupt, get, map_error, parsed, sql, word};
use crate::hold::{MEMBER_BEAT_LIMIT, MEMBER_WRITES_FOR, lease_clock};
use crate::model::{
    Beat, Beaten, EndedWhy, GoneReport, HostMark, JoinRefused, JoinRule, Joined, LeaseHeld, Member,
    MemberActivated, MemberState, Millis, NewMember, NodeId, Release,
};
use crate::model::{DeploymentState, EndedDeployment};
use crate::repo::{MemberRepo, StoreError, StoreResult};
use openseat_types::id::{DeploymentId, EventId, UserId};
use openseat_types::{ErrorCode, Fault};
use sqlx::Connection;
use sqlx::postgres::{PgConnection, PgRow};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// The server's time now, in ms.
const NOW: &str = "SELECT (extract(epoch FROM clock_timestamp()) * 1000)::bigint AS now";

const MEMBER: &str = "SELECT n.*, b.beat_at, b.published
    FROM nodes n LEFT JOIN node_beats b ON b.node_id = n.id
    WHERE n.id = $1";

const MEMBERS: &str = "SELECT n.*, b.beat_at, b.published
    FROM nodes n LEFT JOIN node_beats b ON b.node_id = n.id
    ORDER BY n.created_at, n.id";

const MEMBERS_NAMED: &str = "SELECT n.*, b.beat_at, b.published
    FROM nodes n LEFT JOIN node_beats b ON b.node_id = n.id
    WHERE n.name = $1
    ORDER BY n.created_at, n.id";

/// The members that are not ended, those of the name `$1` first.
const NOT_ENDED: &str = "SELECT n.*, b.beat_at, b.published
    FROM nodes n LEFT JOIN node_beats b ON b.node_id = n.id
    WHERE n.ended_at IS NULL
    ORDER BY (n.name <> $1), n.created_at, n.id";

const UNSEEN: &str = "SELECT n.*, NULL::bigint AS beat_at, NULL::text AS published
    FROM nodes n
    WHERE n.state = 'joining' AND n.seen_by IS NULL
    ORDER BY n.created_at, n.id";

/// The ended members that still have to be cleaned (C94, C111): `$1` the
/// node timeout in ms.
const UNCLEANED: &str = "SELECT id FROM nodes
    WHERE cleaned_at IS NULL AND ended_at IS NOT NULL
      AND (state = 'gone'
           OR (ended_why = 'stopped_running'
               AND COALESCE(last_beat_at, ended_at)
                   < (extract(epoch FROM clock_timestamp()) * 1000)::bigint - $1))
    ORDER BY ended_at, id";

/// Locks the `hub` lease's row and reads it once (C115(1)): who holds it,
/// and whether it is valid by the server's clock (`$1` its name). The
/// join decides on this one reading: a second reading of the clock would
/// be a second decision, and a lease that ran out between the two would
/// be neither refused nor ended.
pub(crate) const LOCK_COMMAND: &str = "SELECT holder,
        expires_at > (extract(epoch FROM clock_timestamp()) * 1000)::bigint AS valid
    FROM leases WHERE name = $1 FOR UPDATE";

/// Makes the `hub` lease unrenewable (C113(1)), whatever the clock says
/// now: the join read it as run out, under its row's lock. Its fencing
/// number rises, as at a take by another holder, so that the renewal of a
/// command that stalled past its lease's time matches no row once a
/// member has joined (`$1` the lease's name).
pub(crate) const END_RUN_OUT_COMMAND: &str = "UPDATE leases
    SET fencing = fencing + 1,
        updated_at = (extract(epoch FROM clock_timestamp()) * 1000)::bigint,
        revision = revision + 1
    WHERE name = $1";

/// The serials of the members that are not ended.
const SERIALS: &str = "SELECT release_serial FROM nodes WHERE ended_at IS NULL";

const INSERT_MEMBER: &str = "INSERT INTO nodes (id, name, state, release, release_serial,
        platform, fingerprints, boot_id, lock_dev, lock_ino, pid, process_started, proof,
        created_at)
    VALUES ($1, $2, 'joining', $3, $4, $5, $6, $7, $8, $9, $10, $11, $12,
        (extract(epoch FROM clock_timestamp()) * 1000)::bigint)";

/// The heartbeat row of a new member, with the server's time (C82).
const INSERT_BEAT: &str = "INSERT INTO node_beats (node_id, beat_at)
    VALUES ($1, (extract(epoch FROM clock_timestamp()) * 1000)::bigint)";

/// Deletes a member's heartbeat row, whatever it holds.
const DELETE_BEAT: &str = "DELETE FROM node_beats WHERE node_id = $1 RETURNING beat_at";

/// Deletes it only while it is the heartbeat the caller saw (`$2`).
const DELETE_BEAT_SEEN: &str = "DELETE FROM node_beats
    WHERE node_id = $1 AND beat_at = $2
    RETURNING beat_at";

/// Deletes it only while it is older than `$2` ms by the server's clock.
const DELETE_STALE_BEAT: &str = "DELETE FROM node_beats
    WHERE node_id = $1
      AND beat_at < (extract(epoch FROM clock_timestamp()) * 1000)::bigint - $2
    RETURNING beat_at";

const HAS_BEAT: &str = "SELECT 1 AS beats FROM node_beats WHERE node_id = $1";

/// Ends a member that is not ended: `$2` the state, `$3` why, `$4` its
/// last heartbeat, `$5` whether it is cleaned with this. The server's
/// clock is read once: a member that is cleaned with its ending has one
/// time in `ended_at` and `cleaned_at`, not two readings a millisecond
/// apart.
const END_MEMBER: &str = "UPDATE nodes SET state = $2, ended_why = $3,
        ended_at = now.t,
        last_beat_at = COALESCE($4, last_beat_at),
        cleaned_at = CASE WHEN $5 THEN now.t ELSE cleaned_at END
    FROM (SELECT (extract(epoch FROM clock_timestamp()) * 1000)::bigint AS t) AS now
    WHERE id = $1 AND ended_at IS NULL";

/// As [`END_MEMBER`], for the succession: also a member that left as
/// `stopped_running` and is not cleaned yet can be succeeded (C111).
const END_SUCCEEDED: &str = "UPDATE nodes SET state = $2, ended_why = $3,
        ended_at = now.t,
        last_beat_at = COALESCE($4, last_beat_at),
        cleaned_at = CASE WHEN $5 THEN now.t ELSE cleaned_at END
    FROM (SELECT (extract(epoch FROM clock_timestamp()) * 1000)::bigint AS t) AS now
    WHERE id = $1
      AND (ended_at IS NULL
           OR (state = 'left' AND ended_why = 'stopped_running' AND cleaned_at IS NULL))";

/// Moves the running runs of the member `$1` to the member `$2`.
const MOVE_RUNNING_RUNS: &str = "UPDATE runs SET node_id = $2,
        updated_at = (extract(epoch FROM clock_timestamp()) * 1000)::bigint,
        revision = revision + 1
    WHERE node_id = $1 AND state = 'running'";

/// Locks the running runs of the member `$1`, in the order of their ids:
/// the rows the succession changes, locked before the member's lock is
/// taken alone. A writer of the member locks the rows that name the member
/// first (a space's placement row, the member's entries in it, a lease's
/// row), then takes the member's lock shared, reads the member's state
/// and writes (piece 5.2e1); the commit asks for the lock again (C94). The
/// succession, which goes on to other tables, must take its rows before
/// the member's lock too, or the two wait for each other.
///
/// `FOR NO KEY UPDATE`, which is what the change of `node_id` needs
/// (C116(7)): `deployments.run_id` refers to these rows, and a
/// deployment that records its run holds the deployment's row and then
/// asks for the run's key to be shared. `FOR UPDATE` would refuse that,
/// and the two would wait for each other.
const LOCK_RUNNING_RUNS: &str = "SELECT id FROM runs
    WHERE node_id = $1 AND state = 'running' ORDER BY id FOR NO KEY UPDATE";

/// As [`LOCK_RUNNING_RUNS`], the unfinished deployments of the member
/// `$1`. Also the first statement of `clean_member` (kind O), which ends
/// them.
pub(crate) const LOCK_UNFINISHED: &str = "SELECT id FROM deployments
    WHERE node_id = $1 AND state NOT IN ('succeeded', 'failed', 'cancelled')
    ORDER BY id FOR UPDATE";

/// Records as succeeded the unfinished deployments of the member `$1`
/// whose version is their space's active version: such a deployment did
/// activate it, and is never recorded as failed (C57(4)).
const SUCCEED_ACTIVATED: &str = "UPDATE deployments d SET state = 'succeeded',
        error_code = NULL, fault = NULL,
        finished_at = now.t,
        updated_at = now.t,
        revision = revision + 1
    FROM (SELECT (extract(epoch FROM clock_timestamp()) * 1000)::bigint AS t) AS now
    WHERE d.node_id = $1 AND d.state NOT IN ('succeeded', 'failed', 'cancelled')
      AND d.version_id IS NOT NULL
      AND EXISTS (SELECT 1 FROM spaces s
                  WHERE s.id = d.space_id AND s.active_version_id = d.version_id)";

/// Fails the other unfinished deployments of the member `$1`: `$2` the
/// code, `$3` whose fault.
const FAIL_UNFINISHED: &str = "UPDATE deployments SET state = 'failed',
        error_code = $2, fault = $3,
        finished_at = now.t,
        updated_at = now.t,
        revision = revision + 1
    FROM (SELECT (extract(epoch FROM clock_timestamp()) * 1000)::bigint AS t) AS now
    WHERE node_id = $1 AND state NOT IN ('succeeded', 'failed', 'cancelled')
    RETURNING deployments.id";

/// The unfinished deployments of the member `$1`, read before the join
/// ends them (C120(3)). The join holds their rows and the member's lock.
const DEPLOYMENTS_TO_END: &str = "SELECT id, state FROM deployments
    WHERE node_id = $1 AND state NOT IN ('succeeded', 'failed', 'cancelled')
    ORDER BY id";

/// Whether a run that is going or an unfinished deployment names the
/// member `$1`. A run that waits is not left running: any node starts it
/// (C124(5)).
const UNFINISHED_OF: &str = "SELECT 1 AS named
    WHERE EXISTS (SELECT 1 FROM runs WHERE node_id = $1 AND state = 'running')
       OR EXISTS (SELECT 1 FROM deployments
                  WHERE node_id = $1 AND state NOT IN ('succeeded', 'failed', 'cancelled'))";

const STATE_OF: &str = "SELECT state, seen_by FROM nodes WHERE id = $1";

const DEADLINE_OF: &str = "SELECT drain_deadline FROM nodes WHERE id = $1";

/// A member that is active, or that drains and still runs instances
/// (C157, C158(4)): the confirmation of a second node counts both, and
/// users' own instances are instances.
/// The clause on `bound_instances` is defensive: a user's own instance
/// has a placement entry too, and a row without one (an instance that runs
/// without a place) is counted all the same.
const OTHER_ACTIVE: &str = "SELECT 1 AS active FROM nodes
    WHERE id <> $1
      AND (state = 'active'
           OR (state = 'draining'
               AND (EXISTS (SELECT 1 FROM placement_entries e
                            WHERE e.owner_kind = 'node' AND e.owner_id = nodes.id
                              AND e.count > 0)
                    OR EXISTS (SELECT 1 FROM bound_instances b
                               WHERE b.node_id = nodes.id))))
    LIMIT 1";

const CONFIRMED: &str = "SELECT confirmed_at FROM installation LIMIT 1";

const CONFIRM: &str = "UPDATE installation
    SET confirmed_at = (extract(epoch FROM clock_timestamp()) * 1000)::bigint,
        confirmed_by = $1
    WHERE confirmed_at IS NULL";

const ACTIVATE: &str = "UPDATE nodes SET state = 'active' WHERE id = $1 AND state = 'joining'";

/// Records the witness `$2` of the joining member `$1` (C104).
const WITNESS: &str = "UPDATE nodes SET seen_by = $2
    WHERE id = $1 AND state = 'joining' AND seen_by IS NULL
      AND EXISTS (SELECT 1 FROM nodes w WHERE w.id = $2 AND w.state = 'active')";

/// What a member says of its likeness, after its join: `$1` the member,
/// `$2` the fingerprints as JSON.
const RECORD_FINGERPRINTS: &str = "UPDATE nodes SET fingerprints = $2
    WHERE id = $1 AND ended_at IS NULL";

/// The heartbeat (kind R): `$1` the member, `$2` what it publishes. Every
/// ending deletes the heartbeat's row under the member's lock, so a row
/// that is there belongs to a member that is not ended; the member's row
/// is read for its state.
pub(crate) const BEAT: &str = "UPDATE node_beats b
    SET beat_at = (extract(epoch FROM clock_timestamp()) * 1000)::bigint,
        published = COALESCE($2, b.published)
    FROM nodes n
    WHERE b.node_id = $1 AND n.id = b.node_id AND n.ended_at IS NULL
    RETURNING n.state, b.beat_at";

const DRAIN: &str = "UPDATE nodes SET state = 'draining', drain_deadline = $2,
        drained_at = (extract(epoch FROM clock_timestamp()) * 1000)::bigint
    WHERE id = $1 AND state = 'active'";

/// Another member that is active: a node is not drained when it is the
/// last one that works (stage 5, piece 5.2e1). Read under the schema's
/// guard, as the drain's write is made.
const ANOTHER_ACTIVE: &str = "SELECT 1 AS active FROM nodes
    WHERE id <> $1 AND state = 'active' LIMIT 1";

/// The migrations that added what a join touches beside the members' own
/// tables of migration 21: the entries and users' own instances, the claims
/// on builds, and the drain's time. A Hub joins a schema that has the
/// members before it migrates it, so a join leaves out what the schema does
/// not have yet: there is nothing of it to hand on.
const PLACEMENT_SINCE: i64 = 23;
const CLAIMS_SINCE: i64 = 24;
const DRAINED_SINCE: i64 = 33;

/// Copies the drain of the newest row of the node's name that was drained,
/// unless that row ended `left`, onto the new member `$1` (`$2` its name): at the
/// join, so that the chain of a node's drain is not broken by a row that
/// crashed while joining, or by a row that was cleaned (piece 5.2e1). A row
/// that ends `left` has no drain ([`CLEAR_DRAIN`]), but for one that an
/// earlier build wrote.
const COPY_DRAIN: &str = "UPDATE nodes SET drained_at = s.drained_at,
        drain_deadline = s.drain_deadline
    FROM (SELECT drained_at, drain_deadline, state FROM nodes
          WHERE name = $2 AND id <> $1 AND drained_at IS NOT NULL
          ORDER BY id DESC LIMIT 1) s
    WHERE nodes.id = $1 AND s.state <> 'left'";

/// Clears the drain on every row of the name of the member `$1`, in the
/// transaction that ends the drain: an orderly stop, or an activation that
/// drops it. A row that kept it would bring it back at a later join
/// ([`COPY_DRAIN`]), and would never be removed ([`DELETE_ENDED`]).
///
/// It writes older rows while the member's lock is held, which is not the
/// order of C115(2). A member that cleans an older row of its own name
/// while it stops can therefore meet a deadlock; the server ends one of
/// the two, and the transaction is tried again.
const CLEAR_DRAIN: &str = "UPDATE nodes SET drained_at = NULL, drain_deadline = NULL
    WHERE name = (SELECT name FROM nodes WHERE id = $1) AND drained_at IS NOT NULL";

/// What the member `$1` carries of a drain.
const OWN_DRAIN: &str = "SELECT drained_at, drain_deadline FROM nodes WHERE id = $1";

/// Activates the member `$1` into the drain it carries.
const ACTIVATE_DRAINING: &str = "UPDATE nodes SET state = 'draining'
    WHERE id = $1 AND state = 'joining'";

/// Activates the member `$1` as `active`, and drops the drain it carried.
const ACTIVATE_DROPPING: &str = "UPDATE nodes
    SET state = 'active', drained_at = NULL, drain_deadline = NULL
    WHERE id = $1 AND state = 'joining'";

/// The ended row that is not cleaned, locked, so that of two cleanings,
/// or a cleaning and a succession, one goes first. Both take it after the
/// rows of the member's work ([`LOCK_UNFINISHED`]) and before anything
/// else of the member (C115(2)).
pub(crate) const LOCK_UNCLEANED: &str = "SELECT id FROM nodes
    WHERE id = $1 AND ended_at IS NOT NULL AND cleaned_at IS NULL
    FOR UPDATE";

const UNCLEANED_NAME: &str = "SELECT name FROM nodes
    WHERE id = $1 AND ended_at IS NOT NULL AND cleaned_at IS NULL";

const SET_CLEANED: &str = "UPDATE nodes
    SET cleaned_at = (extract(epoch FROM clock_timestamp()) * 1000)::bigint
    WHERE id = $1 AND cleaned_at IS NULL";

/// Removes the ended, cleaned members that ended before `$1` and that no
/// run that is going and no unfinished deployment names. No writer of an
/// ended member commits, so no such run or deployment can come after the
/// look. A run that waits keeps no row: any node starts it (C124(5)).
pub(crate) const DELETE_ENDED: &str = "DELETE FROM nodes
    WHERE ended_at IS NOT NULL AND ended_at < $1 AND cleaned_at IS NOT NULL
      AND NOT EXISTS (SELECT 1 FROM runs
                      WHERE runs.node_id = nodes.id AND runs.state = 'running')
      AND NOT EXISTS (SELECT 1 FROM deployments
                      WHERE deployments.node_id = nodes.id
                        AND deployments.state NOT IN ('succeeded', 'failed', 'cancelled'))
      AND NOT (nodes.drained_at IS NOT NULL AND nodes.state <> 'left'
               AND NOT EXISTS (SELECT 1 FROM nodes n2
                               WHERE n2.name = nodes.name AND n2.id > nodes.id
                                 AND n2.drained_at IS NOT NULL))";

/// Lets go of the claims on environments' builds of the member `$1`
/// that was cleaned (5.2b2, C97).
const RELEASE_CLAIMS_OF: &str = "DELETE FROM environment_builds WHERE claimed_by = $1";

/// The claims of the member `$1` are the successor `$2`'s.
const MOVE_CLAIMS: &str = "UPDATE environment_builds SET claimed_by = $2 WHERE claimed_by = $1";

/// Makes the placement row of a space if it has none (kind C; C84).
pub(crate) const PLACE_PLACEMENT: &str = "INSERT INTO space_placement
        (space_id, revision, wanted, minimum)
    VALUES ($1, 1, 0, 0)
    ON CONFLICT (space_id) DO NOTHING";

/// Locks the placement row of a space: the lock under which the
/// decisions of a space over several nodes are made (C84, C99).
pub const LOCK_PLACEMENT: &str = "SELECT space_id FROM space_placement
    WHERE space_id = $1 FOR UPDATE";

/// A node timeout, or another wait, in ms.
pub(crate) fn ms(wait: Duration) -> Millis {
    crate::repo::wait_ms(wait)
}

fn number(row: &PgRow, column: &str) -> StoreResult<u64> {
    let text: String = get(row, column)?;
    text.parse().map_err(|_| corrupt(column))
}

fn node_opt(row: &PgRow, column: &str) -> StoreResult<Option<NodeId>> {
    Ok(get::<Option<String>, _>(row, column)?.map(NodeId))
}

pub(crate) fn member_from(row: &PgRow) -> StoreResult<Member> {
    let fingerprints: String = get(row, "fingerprints")?;
    let fingerprints: BTreeMap<String, String> =
        serde_json::from_str(&fingerprints).map_err(|_| corrupt("fingerprints"))?;
    let why: Option<String> = get(row, "ended_why")?;
    Ok(Member {
        id: NodeId(get(row, "id")?),
        name: get(row, "name")?,
        release: Release {
            text: get(row, "release")?,
            serial: u32::try_from(get::<i64, _>(row, "release_serial")?)
                .map_err(|_| corrupt("release_serial"))?,
        },
        platform: get(row, "platform")?,
        fingerprints,
        host: HostMark {
            boot_id: get(row, "boot_id")?,
            lock_dev: number(row, "lock_dev")?,
            lock_ino: number(row, "lock_ino")?,
            pid: u32::try_from(get::<i64, _>(row, "pid")?).map_err(|_| corrupt("pid"))?,
            process_started: number(row, "process_started")?,
        },
        proof: get(row, "proof")?,
        seen_by: node_opt(row, "seen_by")?,
        state: word(row, "state", MemberState::parse)?,
        created_at: get(row, "created_at")?,
        ended_at: get(row, "ended_at")?,
        ended_why: why
            .map(|why| EndedWhy::parse(&why).ok_or_else(|| corrupt("ended_why")))
            .transpose()?,
        last_beat_at: get(row, "last_beat_at")?,
        cleaned_at: get(row, "cleaned_at")?,
        drain_deadline: get(row, "drain_deadline")?,
        drained_at: match get(row, "drained_at") {
            // A schema from before migration 33, which a Hub joins before it
            // migrates it: no drain is recorded there.
            Err(_) if !has_column(row, "drained_at") => None,
            found => found?,
        },
    })
}

fn has_column(row: &PgRow, name: &str) -> bool {
    use sqlx::Row;
    row.try_column(name).is_ok()
}

pub(crate) fn member_and_beat_from(row: &PgRow) -> StoreResult<(Member, Option<Beat>)> {
    let member = member_from(row)?;
    let beat = get::<Option<Millis>, _>(row, "beat_at")?
        .map(|beat_at| {
            Ok::<_, StoreError>(Beat {
                node_id: member.id.clone(),
                beat_at,
                published: get(row, "published")?,
            })
        })
        .transpose()?;
    Ok((member, beat))
}

fn id_from(row: &PgRow) -> StoreResult<NodeId> {
    Ok(NodeId(get(row, "id")?))
}

fn now_from(row: &PgRow) -> StoreResult<Millis> {
    get(row, "now")
}

fn beaten_from(row: &PgRow) -> StoreResult<Beaten> {
    Ok(Beaten::Is(
        word(row, "state", MemberState::parse)?,
        get(row, "beat_at")?,
    ))
}

/// On which condition a member is ended.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Ending {
    /// Whatever its heartbeat.
    Always,
    /// Only while its heartbeat is the one seen.
    Seen(Millis),
    /// Only while its heartbeat is older than this many ms by the
    /// server's clock, or it has none.
    Stale(Millis),
}

/// As what a member is ended.
#[derive(Clone, Copy, Debug)]
pub(crate) struct EndAs {
    pub state: MemberState,
    pub why: EndedWhy,
    /// Whether nothing is left to clean after it (`cleaned_at` is set).
    pub cleaned: bool,
    /// The succession: also a row that left as `stopped_running`.
    pub succession: bool,
}

impl EndAs {
    /// A member whose heartbeat went stale: cleaned later, by a janitor.
    pub(crate) const SILENT: EndAs = EndAs {
        state: MemberState::Gone,
        why: EndedWhy::Silent,
        cleaned: false,
        succession: false,
    };
    /// A member whose successor takes over what it left, in the same
    /// transaction.
    pub(crate) const SUCCEEDED: EndAs = EndAs {
        state: MemberState::Gone,
        why: EndedWhy::Succeeded,
        cleaned: true,
        succession: true,
    };
}

/// Ends the member `id` on `conn`, inside a transaction whose caller
/// holds the member's lock alone ([`super::leases::MEMBER_GATE_ALONE`]):
/// the one function that ends a member. It deletes the heartbeat's row,
/// sets the state and copies the heartbeat's time into `last_beat_at`,
/// and touches no other table (C94, C108). Whether it ended the member:
/// false when the condition of `ending` does not hold, or the member is
/// ended already or does not exist; nothing was written then.
pub(crate) async fn end_on(
    conn: &mut PgConnection,
    id: &str,
    ending: Ending,
    end_as: EndAs,
) -> Result<bool, sqlx::Error> {
    use sqlx::Row;
    let deleted = match ending {
        Ending::Always => sql(DELETE_BEAT).bind(id).fetch_optional(&mut *conn).await?,
        Ending::Seen(at) => {
            let row = sql(DELETE_BEAT_SEEN)
                .bind(id)
                .bind(at)
                .fetch_optional(&mut *conn)
                .await?;
            if row.is_none() {
                return Ok(false);
            }
            row
        }
        Ending::Stale(older_than) => {
            let row = sql(DELETE_STALE_BEAT)
                .bind(id)
                .bind(older_than)
                .fetch_optional(&mut *conn)
                .await?;
            if row.is_none()
                && sql(HAS_BEAT)
                    .bind(id)
                    .fetch_optional(&mut *conn)
                    .await?
                    .is_some()
            {
                // Its heartbeat is fresh.
                return Ok(false);
            }
            row
        }
    };
    let beat_at: Option<Millis> = deleted.map(|row| row.try_get("beat_at")).transpose()?;
    let statement = if end_as.succession {
        END_SUCCEEDED
    } else {
        END_MEMBER
    };
    let changed = sql(statement)
        .bind(id)
        .bind(end_as.state.as_str())
        .bind(end_as.why.as_str())
        .bind(beat_at)
        .bind(end_as.cleaned)
        .execute(&mut *conn)
        .await?
        .rows_affected();
    Ok(changed == 1)
}

/// Ends the unfinished deployments of the member `node`: one whose
/// version is its space's active version did activate it, and is recorded
/// as succeeded (C57(4)); every other is failed with `deploy.interrupted`.
/// The ids of those that were failed, in order.
async fn end_deployments(tx: &mut Tx<'_>, node: &str) -> TxResult<Vec<DeploymentId>> {
    tx.execute(sql(SUCCEED_ACTIVATED).bind(node)).await?;
    let mut failed = tx
        .all(
            sql(FAIL_UNFINISHED)
                .bind(node)
                .bind(ErrorCode::DeployInterrupted.as_str())
                .bind(fault_text(Fault::Hub)),
            |row| parsed(row, "id"),
        )
        .await?;
    failed.sort();
    Ok(failed)
}

/// The transaction of `join_member`, in the order the trait gives.
/// `ended` gets the deployments it ends (C120(3)); they are ended only if
/// the transaction commits. A try that finds its own row, which an
/// earlier try of the same call committed, leaves `ended` as that try
/// filled it.
async fn join_in(
    tx: &mut Tx<'_>,
    new: &NewMember,
    rule: &JoinRule,
    ended: &mut Vec<EndedDeployment>,
) -> TxResult<End<Joined>> {
    let refused = |why: JoinRefused| Ok(End::Rollback(Joined::Refused(why)));
    tx.guard_schema().await?;
    // A join sent again after its answer was lost finds its own row.
    if let Some((existing, _)) = tx
        .optional(sql(MEMBER).bind(new.id.as_str()), member_and_beat_from)
        .await?
    {
        return if existing.state.is_ended() {
            refused(JoinRefused::Changed)
        } else {
            Ok(End::Rollback(Joined::Member(Box::new(existing))))
        };
    }
    // A try before this one that did not commit ended nothing. One that
    // did commit is the row found above, and what it ended is kept.
    ended.clear();
    // 1. A command has the database alone. One whose lease ran out has it
    // no longer, and cannot renew it from here on (C113(1)). The row is
    // locked and read once (C115(1)): valid refuses the join, anything
    // else is ended, whatever a later reading of the clock would say. The
    // join holds the gate alone, so a renewal comes wholly before this
    // reading or wholly after the join. A join that is refused rolls the
    // raise back with the rest.
    let command: Option<(String, bool)> = tx
        .optional(sql(LOCK_COMMAND).bind(HUB_LEASE), |row| {
            Ok((get(row, "holder")?, get(row, "valid")?))
        })
        .await?;
    match command {
        Some((holder, true)) => return refused(JoinRefused::CommandHolds(holder)),
        Some((_, false)) => {
            tx.execute(sql(END_RUN_OUT_COMMAND).bind(HUB_LEASE)).await?;
        }
        None => {}
    }
    let schema: i64 = tx
        .one(sql(super::migrate::NEWEST), |row| get(row, "max"))
        .await?;
    // 2 and 3. The succession: an ending that goes on to other tables
    // (C108). Its locks are taken in the one order of every transaction
    // that ends or cleans a member and changes its work (C115(2)): the
    // rows of runs and deployments first, by id, as a writer of the member
    // holds them before it reaches its commit; then the member's row,
    // where it is ended and not cleaned, which is the cleaning's lock (a
    // row that is not ended is locked by no one before the member's lock,
    // C94); then the member's lock.
    //
    // A row that becomes the member's by a commit after this look and
    // before the member's lock is changed below without having been
    // locked here. A writer that holds such a row and stands before its
    // commit then waits for the member's lock while this waits for the
    // row: the server ends one, and the retry sees the row.
    if let Some(earlier) = &rule.succeeds {
        tx.all(sql(LOCK_RUNNING_RUNS).bind(earlier.as_str()), |_| Ok(()))
            .await?;
        tx.all(sql(LOCK_UNFINISHED).bind(earlier.as_str()), |_| Ok(()))
            .await?;
        tx.all(sql(LOCK_UNCLEANED).bind(earlier.as_str()), |_| Ok(()))
            .await?;
        // Its entries, which a claim of it holds before the claim's
        // commit asks for the member's lock (5.2c1).
        if schema >= PLACEMENT_SINCE {
            super::placement::lock_of_member_in(tx, earlier.as_str()).await?;
        }
        tx.lock_member_alone(earlier.as_str()).await?;
        if !end_on(
            tx.conn(),
            earlier.as_str(),
            Ending::Always,
            EndAs::SUCCEEDED,
        )
        .await?
        {
            return refused(JoinRefused::Changed);
        }
        tx.execute(
            sql(MOVE_RUNNING_RUNS)
                .bind(earlier.as_str())
                .bind(new.id.as_str()),
        )
        .await?;
        *ended = tx
            .all(sql(DEPLOYMENTS_TO_END).bind(earlier.as_str()), |row| {
                Ok(EndedDeployment {
                    id: super::parsed(row, "id")?,
                    was: word(row, "state", DeploymentState::parse)?,
                })
            })
            .await?;
        end_deployments(tx, earlier.as_str()).await?;
        // Its entries and the rows of its users' own instances are the
        // successor's (5.2c1).
        if schema >= PLACEMENT_SINCE {
            super::placement::move_member_in(tx, earlier.as_str(), new.id.as_str()).await?;
        }
        // Its claims on environments' builds are the successor's.
        if schema >= CLAIMS_SINCE {
            tx.execute(
                sql(MOVE_CLAIMS)
                    .bind(earlier.as_str())
                    .bind(new.id.as_str()),
            )
            .await?;
        }
    }
    // 4 and 5. The other members of this name that are not ended. A stale
    // one is ended; a fresh one keeps this node out.
    let others = tx
        .all(sql(NOT_ENDED).bind(new.name.as_str()), member_and_beat_from)
        .await?;
    let timeout = ms(rule.node_timeout);
    for (other, _) in others {
        if other.name != new.name {
            continue;
        }
        tx.lock_member_alone(other.id.as_str()).await?;
        if end_on(
            tx.conn(),
            other.id.as_str(),
            Ending::Stale(timeout),
            EndAs::SILENT,
        )
        .await?
        {
            continue;
        }
        // Not ended by this transaction: fresh, or ended by another since
        // the look.
        match tx
            .optional(sql(MEMBER).bind(other.id.as_str()), member_and_beat_from)
            .await?
        {
            Some((member, Some(beat))) if !member.state.is_ended() => {
                return refused(JoinRefused::NameHeld(Box::new(member), beat));
            }
            _ => {}
        }
    }
    // 6. No member more than one release away.
    let serials = tx
        .all(sql(SERIALS), |row| get::<i64, _>(row, "release_serial"))
        .await?;
    let serial = |serial: i64| u32::try_from(serial).unwrap_or(u32::MAX);
    let own = new.release.serial;
    let away = |theirs: &i64| openseat_types::release::away(own, serial(*theirs));
    if let Some(behind) = serials
        .iter()
        .filter(|s| away(s) == Some(openseat_types::release::Away::Behind))
        .copied()
        .min()
    {
        return refused(JoinRefused::Behind {
            serial: serial(behind),
        });
    }
    if let Some(ahead) = serials
        .iter()
        .filter(|s| away(s) == Some(openseat_types::release::Away::Ahead))
        .copied()
        .max()
    {
        return refused(JoinRefused::Ahead {
            serial: serial(ahead),
        });
    }
    // 7. The member, and its heartbeat with the server's time.
    let fingerprints = serde_json::to_string(&new.fingerprints)
        .map_err(|_| StoreError::Invalid("the fingerprints cannot be written as JSON"))?;
    tx.execute(
        sql(INSERT_MEMBER)
            .bind(new.id.as_str())
            .bind(new.name.as_str())
            .bind(new.release.text.as_str())
            .bind(i64::from(new.release.serial))
            .bind(new.platform.as_str())
            .bind(fingerprints)
            .bind(new.host.boot_id.as_str())
            .bind(new.host.lock_dev.to_string())
            .bind(new.host.lock_ino.to_string())
            .bind(i64::from(new.host.pid))
            .bind(new.host.process_started.to_string())
            .bind(new.proof.as_str()),
    )
    .await?;
    tx.execute(sql(INSERT_BEAT).bind(new.id.as_str())).await?;
    if schema >= DRAINED_SINCE {
        tx.execute(
            sql(COPY_DRAIN)
                .bind(new.id.as_str())
                .bind(new.name.as_str()),
        )
        .await?;
    }
    let (member, _) = tx
        .one(sql(MEMBER).bind(new.id.as_str()), member_and_beat_from)
        .await?;
    Ok(End::Commit(Joined::Member(Box::new(member))))
}

async fn activate_in(tx: &mut Tx<'_>, id: &str) -> TxResult<End<MemberActivated>> {
    tx.guard_schema().await?;
    tx.lock_member_alone(id).await?;
    let found: Option<(String, Option<String>)> = tx
        .optional(sql(STATE_OF).bind(id), |row| {
            Ok((get(row, "state")?, get(row, "seen_by")?))
        })
        .await?;
    let Some((state, seen_by)) = found else {
        return Ok(End::Rollback(MemberActivated::Ended));
    };
    match MemberState::parse(&state) {
        Some(MemberState::Joining) => {}
        Some(MemberState::Active) => return Ok(End::Rollback(MemberActivated::Yes)),
        Some(MemberState::Draining) => {
            let deadline = tx
                .optional(sql(DEADLINE_OF).bind(id), |row| {
                    get::<Option<Millis>, _>(row, "drain_deadline")
                })
                .await?
                .flatten();
            return Ok(End::Rollback(MemberActivated::Draining(deadline)));
        }
        Some(MemberState::Gone | MemberState::Left) => {
            return Ok(End::Rollback(MemberActivated::Ended));
        }
        None => return Err(corrupt("state").into()),
    }
    let other_active = tx
        .optional(sql(OTHER_ACTIVE).bind(id), |_| Ok(()))
        .await?
        .is_some();
    // The second member of an installation waits for the one
    // confirmation (C98).
    if other_active
        && tx
            .optional(sql(CONFIRMED), |row| {
                get::<Option<i64>, _>(row, "confirmed_at")
            })
            .await?
            .flatten()
            .is_none()
    {
        return Ok(End::Rollback(MemberActivated::Unconfirmed));
    }
    if seen_by.is_none() && other_active {
        return Ok(End::Rollback(MemberActivated::NotSeen));
    }
    // A node whose earlier member was draining and was declared gone comes
    // back draining, with the deadline it had: the join copied the drain
    // onto this row, and the row is never `active` in between (C109,
    // piece 5.2e1). It does so only while another member is active: the
    // drain of the only member that works is dropped.
    let carried: Option<(Option<Millis>, Option<Millis>)> = tx
        .optional(sql(OWN_DRAIN).bind(id), |row| {
            Ok((get(row, "drained_at")?, get(row, "drain_deadline")?))
        })
        .await?;
    if let Some((Some(_), deadline)) = carried {
        let others = tx
            .optional(sql(ANOTHER_ACTIVE).bind(id), |_| Ok(()))
            .await?
            .is_some();
        let (statement, answer) = if others {
            (ACTIVATE_DRAINING, MemberActivated::Draining(deadline))
        } else {
            (ACTIVATE_DROPPING, MemberActivated::DrainDropped)
        };
        if tx.execute(sql(statement).bind(id)).await? != 1 {
            return Ok(End::Rollback(MemberActivated::Ended));
        }
        if !others {
            tx.execute(sql(CLEAR_DRAIN).bind(id)).await?;
        }
        return Ok(End::Commit(answer));
    }
    if tx.execute(sql(ACTIVATE).bind(id)).await? != 1 {
        return Ok(End::Rollback(MemberActivated::Ended));
    }
    Ok(End::Commit(MemberActivated::Yes))
}

/// The open rows of the pods of the member `$1` that are not runs' are
/// the member `$2`'s, under its node's name (C34): a later member of that
/// node takes them too, should the cleaner go before it took them.
const REOWN_PODS: &str = "UPDATE remote_instances SET member_id = $2,
        owner_name = COALESCE((SELECT name FROM nodes WHERE id = $2), owner_name)
    WHERE member_id = $1 AND state <> 'closed' AND kind <> 'run'
    RETURNING id";

async fn clean_in(
    tx: &mut Tx<'_>,
    id: &str,
    lease: &LeaseHeld,
) -> TxResult<End<Option<GoneReport>>> {
    // The one order (C115(2)): the deployments the cleaning ends, by id,
    // then the member's row. The member is ended: nobody asks for its
    // lock, and the cleaning takes none.
    tx.guard_row(sql(LOCK_UNFINISHED).bind(id)).await?;
    tx.all(sql(LOCK_UNCLEANED).bind(id), |_| Ok(())).await?;
    let name: Option<String> = tx
        .optional(sql(UNCLEANED_NAME).bind(id), |row| get(row, "name"))
        .await?;
    let Some(name) = name else {
        return Ok(End::Rollback(None));
    };
    let deployments = end_deployments(tx, id).await?;
    let failed = u32::try_from(deployments.len()).unwrap_or(u32::MAX);
    tx.execute(sql(SET_CLEANED).bind(id)).await?;
    // Its entries and the rows of its users' own instances go (5.2c1).
    let (places, bound) = super::placement::clean_member_in(tx, id).await?;
    // Its pods are the cleaner's, each with the epoch it had: the cleaner
    // takes it above that at its first use and keeps or stops it by the
    // placement rules (piece 6.3-A, C34). A run's row passes with its
    // run, not here.
    let given = tx
        .all(
            sql(REOWN_PODS).bind(id).bind(lease.holder.as_str()),
            |row| parsed(row, "id"),
        )
        .await?;
    // Its claims on environments' builds are let go: the next claimant
    // gets a number of its own. A cache's claim stays (C112(3)).
    tx.execute(sql(RELEASE_CLAIMS_OF).bind(id)).await?;
    let now = tx.one(sql(NOW), now_from).await?;
    // The event `node.gone`, here and so once (C108(3)).
    let detail = serde_json::json!({
        "node": id,
        "name": name,
        "deployments_failed": failed,
    });
    tx.execute(
        sql(INSERT_EVENTS)
            .bind(vec![EventId::new().to_string()])
            .bind(vec![now])
            .bind(vec![None::<String>])
            .bind(vec![None::<String>])
            .bind(vec!["node.gone".to_owned()])
            .bind(vec![None::<String>])
            .bind(vec![detail.to_string()])
            .bind(vec![None::<String>]),
    )
    .await?;
    if !tx.lease_held(lease).await? {
        return Err(named_lease_lost(&lease.name).into());
    }
    Ok(End::Commit(Some(GoneReport {
        deployments_failed: failed,
        deployments,
        places,
        bound,
        given,
    })))
}

impl PgStore {
    /// The join, in the one transaction named `join_member`, with the
    /// deployments it ended.
    async fn join_ending(
        &self,
        member: &NewMember,
        rule: &JoinRule,
    ) -> StoreResult<(Joined, Vec<EndedDeployment>)> {
        crate::repo::check_name(member.id.as_str())?;
        crate::repo::check_name(&member.name)?;
        let mut ended = Vec::new();
        let joined = with_retry!(self, "join_member", |tx| {
            join_in(tx, member, rule, &mut ended).await
        })?;
        if !matches!(joined, Joined::Member(_)) {
            ended.clear();
        }
        Ok((joined, ended))
    }
}

impl MemberRepo for PgStore {
    async fn members_named(&self, name: &str) -> StoreResult<Vec<(Member, Option<Beat>)>> {
        self.fetch_list(sql(MEMBERS_NAMED).bind(name), member_and_beat_from)
            .await
    }

    async fn join_member(&self, member: &NewMember, rule: &JoinRule) -> StoreResult<Joined> {
        Ok(self.join_ending(member, rule).await?.0)
    }

    async fn join_member_ending(
        &self,
        member: &NewMember,
        rule: &JoinRule,
    ) -> StoreResult<(Joined, Vec<EndedDeployment>)> {
        self.join_ending(member, rule).await
    }

    async fn activate_member(&self, id: &NodeId) -> StoreResult<MemberActivated> {
        with_retry!(self, "activate_member", |tx| {
            activate_in(tx, id.as_str()).await
        })
    }

    async fn confirmation(&self) -> StoreResult<Option<Millis>> {
        Ok(self
            .fetch_opt(sql(CONFIRMED), |row| {
                get::<Option<i64>, _>(row, "confirmed_at")
            })
            .await?
            .flatten())
    }

    async fn confirm_several_nodes(&self, by: UserId) -> StoreResult<bool> {
        let by = by.to_string();
        with_retry!(self, "confirm_several_nodes", |tx| {
            let changed = tx.execute(sql(CONFIRM).bind(&by)).await?;
            Ok(End::Commit(changed > 0))
        })
    }

    async fn unseen_members(&self) -> StoreResult<Vec<Member>> {
        self.fetch_list(sql(UNSEEN), member_from).await
    }

    async fn witness_member(&self, joining: &NodeId, by: &NodeId) -> StoreResult<bool> {
        with_retry!(self, "witness_member", |tx| {
            tx.guard_member_alone(joining.as_str()).await?;
            let seen = tx
                .execute(sql(WITNESS).bind(joining.as_str()).bind(by.as_str()))
                .await?;
            Ok(End::Commit(seen == 1))
        })
    }

    async fn record_member_fingerprints(
        &self,
        id: &NodeId,
        fingerprints: &BTreeMap<String, String>,
    ) -> StoreResult<bool> {
        let fingerprints = serde_json::to_string(fingerprints)
            .map_err(|_| StoreError::Invalid("the fingerprints cannot be written as JSON"))?;
        with_retry!(self, "record_member_fingerprints", |tx| {
            tx.guard_member_alone(id.as_str()).await?;
            let written = tx
                .execute(
                    sql(RECORD_FINGERPRINTS)
                        .bind(id.as_str())
                        .bind(fingerprints.as_str()),
                )
                .await?;
            Ok(End::Commit(written == 1))
        })
    }

    async fn beat(&self, id: &NodeId, published: Option<&str>) -> StoreResult<Beaten> {
        with_retry!(self, "beat", |tx| {
            let beaten = tx
                .optional(sql(BEAT).bind(id.as_str()).bind(published), beaten_from)
                .await?;
            Ok(End::Commit(beaten.unwrap_or(Beaten::Gone)))
        })
    }

    async fn drain_member(&self, id: &NodeId, deadline: Option<Millis>) -> StoreResult<bool> {
        with_retry!(self, "drain_member", |tx| {
            // The schema's guard first, as the join and the activation
            // take it: of two drains of the last two active members, one
            // sees the other's (stage 5, piece 5.2e1).
            tx.guard_schema().await?;
            tx.lock_member_alone(id.as_str()).await?;
            if tx
                .optional(sql(ANOTHER_ACTIVE).bind(id.as_str()), |_| Ok(()))
                .await?
                .is_none()
            {
                return Ok(End::Rollback(false));
            }
            let drained = tx
                .execute(sql(DRAIN).bind(id.as_str()).bind(deadline))
                .await?;
            Ok(End::Commit(drained == 1))
        })
    }

    async fn declare_gone(
        &self,
        id: &NodeId,
        seen_beat_at: Millis,
        lease: &LeaseHeld,
    ) -> StoreResult<bool> {
        with_retry!(self, "declare_gone", |tx| {
            tx.guard_member_alone(id.as_str()).await?;
            if !end_on(
                tx.conn(),
                id.as_str(),
                Ending::Seen(seen_beat_at),
                EndAs::SILENT,
            )
            .await?
            {
                return Ok(End::Rollback(false));
            }
            // The lease's row, read after the member's two rows were
            // written and before the caller's own check: nothing else is
            // read or written (C94).
            if !tx.lease_held(lease).await? {
                return Ok(End::Rollback(false));
            }
            Ok(End::Commit(true))
        })
    }

    async fn uncleaned_members(&self, node_timeout: Duration) -> StoreResult<Vec<NodeId>> {
        self.fetch_list(sql(UNCLEANED).bind(ms(node_timeout)), id_from)
            .await
    }

    async fn clean_member(
        &self,
        id: &NodeId,
        lease: &LeaseHeld,
    ) -> StoreResult<Option<GoneReport>> {
        with_retry!(self, "clean_member", |tx| {
            clean_in(tx, id.as_str(), lease).await
        })
    }

    async fn leave_member(&self, id: &NodeId, running: bool) -> StoreResult<bool> {
        let end_as = EndAs {
            state: MemberState::Left,
            why: if running {
                EndedWhy::StoppedRunning
            } else {
                EndedWhy::Stopped
            },
            cleaned: !running,
            succession: false,
        };
        with_retry!(self, "leave_member", |tx| {
            tx.guard_member_alone(id.as_str()).await?;
            if !running
                && tx
                    .optional(sql(UNFINISHED_OF).bind(id.as_str()), |_| Ok(()))
                    .await?
                    .is_some()
            {
                return Ok(End::Rollback(false));
            }
            if !end_on(tx.conn(), id.as_str(), Ending::Always, end_as).await? {
                return Ok(End::Rollback(false));
            }
            // An orderly stop ends the node's drain, whatever runs on.
            tx.execute(sql(CLEAR_DRAIN).bind(id.as_str())).await?;
            if !running {
                // A member that stopped everything leaves no entry
                // behind (5.2c1).
                super::placement::leave_in(tx, id.as_str()).await?;
            }
            tx.ended_member(id.as_str());
            Ok(End::Commit(true))
        })
    }

    async fn members(&self) -> StoreResult<Vec<(Member, Option<Beat>)>> {
        self.fetch_list(sql(MEMBERS), member_and_beat_from).await
    }

    async fn member(&self, id: &NodeId) -> StoreResult<Option<Member>> {
        Ok(self
            .fetch_opt(sql(MEMBER).bind(id.as_str()), member_and_beat_from)
            .await?
            .map(|(member, _)| member))
    }

    async fn delete_ended_members(&self, before: Millis, lease: &LeaseHeld) -> StoreResult<u64> {
        with_retry!(self, "delete_ended_members", |tx| {
            let removed = tx.execute(sql(DELETE_ENDED).bind(before)).await?;
            // What a member left that has no row any more (5.2c1).
            tx.execute(sql(super::placement::DELETE_OWNERLESS_ENTRIES))
                .await?;
            tx.execute(sql(super::placement::DELETE_OWNERLESS_BOUND))
                .await?;
            if !tx.lease_held(lease).await? {
                return Err(named_lease_lost(&lease.name).into());
            }
            Ok(End::Commit(removed))
        })
    }

    async fn database_now(&self) -> StoreResult<Millis> {
        self.fetch_one(sql(NOW), now_from).await
    }
}

/// The statement timeout of a heartbeat sent through a hold.
const BEAT_TIMEOUT: &str = "SET LOCAL statement_timeout = '5s'";

/// A member's hold on Postgres (C96): it owns one connection that is in
/// no pool, on which the heartbeat is sent, so that a heartbeat never
/// queues behind the node's own writers; and the fence of the handle "as"
/// the member, whose local deadline only a heartbeat that succeeded moves
/// on.
pub struct PgMemberHold {
    conn: tokio::sync::Mutex<Option<PgConnection>>,
    /// The store's own handle: to connect again, and for its clock.
    store: PgStore,
    /// The handle as this member.
    handle: PgStore,
    fence: Arc<Fence>,
    id: NodeId,
    /// When the last heartbeat that succeeded was sent, on
    /// [`lease_clock`], in ms.
    beat_sent_at: AtomicU64,
    /// The deployments the join ended (C120(3)).
    ended: Vec<EndedDeployment>,
}

fn millis(at: Duration) -> u64 {
    u64::try_from(at.as_millis()).unwrap_or(u64::MAX)
}

/// One heartbeat on the hold's own connection, in a transaction of its
/// own with a statement timeout of 5 s. It takes no lock but the
/// heartbeat row's.
async fn beat_on(
    conn: &mut PgConnection,
    id: &str,
    published: Option<&str>,
) -> Result<Option<PgRow>, sqlx::Error> {
    let mut tx = conn.begin_with(super::tx::BEGIN_WRITING).await?;
    sql(BEAT_TIMEOUT).execute(&mut *tx).await?;
    let row = sql(BEAT)
        .bind(id)
        .bind(published)
        .fetch_optional(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(row)
}

impl PgStore {
    /// Joins as `member` by `rule` and, when the join made a member,
    /// holds it: the hold owns a connection of its own for the
    /// heartbeat, and the handle "as" the member. From then on this
    /// store's own handle, and its clones, send no writing transaction
    /// but a join, for the life of the process (C108). The refusals are
    /// those of [`MemberRepo::join_member`].
    ///
    /// When the join committed and the hold's connection then failed,
    /// the member's row stays and nobody holds it. Call again with the
    /// same `member`, id included: the join then answers that row. A new
    /// id would be refused as `NameHeld` until the row's heartbeat is
    /// stale.
    pub async fn hold_member(
        &self,
        member: &NewMember,
        rule: &JoinRule,
    ) -> StoreResult<Result<(Member, PgMemberHold), JoinRefused>> {
        let base = self.base();
        // The local deadline is counted from before the join was sent: the
        // new member's first heartbeat is the row the join inserts.
        let sent = lease_clock();
        let sent_ms = base.clock_ms();
        let (member, ended) = match base.join_member_ending(member, rule).await? {
            (Joined::Member(member), ended) => (*member, ended),
            (Joined::Refused(why), _) => return Ok(Err(why)),
        };
        let conn = base.lease_connection().await?;
        let key = member_key(&base.inner.schema, member.id.as_str());
        let fence = Arc::new(Fence::of_member(
            member.id.as_str(),
            key,
            Some(Duration::from_millis(
                sent_ms.saturating_add(millis(MEMBER_WRITES_FOR)),
            )),
        ));
        base.inner.base.member_is_held();
        let handle = PgStore {
            fence: Arc::clone(&fence),
            ..base.clone()
        };
        let hold = PgMemberHold {
            conn: tokio::sync::Mutex::new(Some(conn)),
            store: base,
            handle,
            fence,
            id: member.id.clone(),
            beat_sent_at: AtomicU64::new(millis(sent)),
            ended,
        };
        Ok(Ok((member, hold)))
    }

    /// For tests: locks the placement row of `space` after the space's
    /// own guard, as a method that has both guards does (C99), and writes
    /// nothing else.
    #[cfg(feature = "race-hooks")]
    pub async fn guard_space_then_placement_for_tests(&self, space: &str) -> StoreResult<()> {
        with_retry!(self, "guard_space_then_placement_for_tests", |tx| {
            tx.guard_row(sql(super::spaces::LOCK_SPACE).bind(space))
                .await?;
            tx.guard_placement(space).await?;
            Ok(End::Commit(()))
        })
    }
}

impl PgMemberHold {
    pub fn id(&self) -> &NodeId {
        &self.id
    }

    /// The deployments that the join of this member ended with the
    /// member it succeeded (C120(3)).
    pub fn ended_deployments(&self) -> &[EndedDeployment] {
        &self.ended
    }

    /// The handle as this member: its writes are fenced by the member's
    /// row on the server, and are sent only until 20 s after the last
    /// heartbeat that succeeded was sent.
    pub fn store(&self) -> PgStore {
        self.handle.clone()
    }

    /// When the last heartbeat that succeeded was sent, on
    /// [`lease_clock`].
    pub fn beat_sent_at(&self) -> Duration {
        Duration::from_millis(self.beat_sent_at.load(Ordering::SeqCst))
    }

    /// Sends a heartbeat on the hold's own connection. The moment it is
    /// sent is recorded first; when the answer says the member is not
    /// ended, the local deadline of the hold's handles moves to that
    /// moment and 20 s. When it says the member is ended, they are shut
    /// at once. A heartbeat that fails moves nothing.
    pub async fn beat(&self, published: Option<&str>) -> StoreResult<Beaten> {
        let sent = lease_clock();
        let sent_ms = self.store.clock_ms();
        let limit = MEMBER_BEAT_LIMIT + Duration::from_secs(1);
        let mut conn = self.conn.lock().await;
        let mut answered = None;
        for attempt in 0..2 {
            if conn.is_none() {
                *conn = Some(self.store.lease_connection().await?);
            }
            let own = conn.as_mut().expect("the connection was just made");
            match tokio::time::timeout(limit, beat_on(own, self.id.as_str(), published)).await {
                Ok(Ok(row)) => {
                    answered = Some(row);
                    break;
                }
                Ok(Err(e)) => {
                    let lost = matches!(super::classify(&e), super::Failure::Connection(_));
                    *conn = None;
                    if !lost || attempt == 1 {
                        return Err(map_error(e));
                    }
                }
                Err(_) => {
                    *conn = None;
                    return Err(StoreError::Unavailable(format!(
                        "the database did not answer the heartbeat within {} s",
                        limit.as_secs()
                    )));
                }
            }
        }
        match answered.flatten() {
            Some(row) => {
                let beaten = beaten_from(&row)?;
                self.beat_sent_at.store(millis(sent), Ordering::SeqCst);
                self.fence
                    .member_beat_until(sent_ms.saturating_add(millis(MEMBER_WRITES_FOR)));
                Ok(beaten)
            }
            None => {
                self.fence.shut();
                Ok(Beaten::Gone)
            }
        }
    }

    pub async fn activate(&self) -> StoreResult<MemberActivated> {
        self.handle.activate_member(&self.id).await
    }

    /// Ends the member at an orderly stop, as
    /// [`MemberRepo::leave_member`] says, and gives the hold up: its
    /// handles send nothing from now on, whatever the answer.
    pub async fn leave(self, running: bool) -> StoreResult<bool> {
        let left = self.handle.leave_member(&self.id, running).await;
        self.fence.shut();
        if let Some(conn) = self.conn.lock().await.take() {
            let _ = conn.close().await;
        }
        left
    }
}

impl Drop for PgMemberHold {
    /// A hold that is dropped shuts its handles; it does not change the
    /// member's row. Its connection closes with it.
    fn drop(&mut self) {
        self.fence.shut();
    }
}

#[cfg(test)]
mod one_reading {
    //! A statement that stores or compares the server's time in more than
    //! one place reads the clock once. Two readings can lie a
    //! millisecond apart, and then a row holds two times where one is
    //! meant: a member cleaned with its ending had `cleaned_at` one
    //! millisecond after `ended_at`.

    use super::{END_MEMBER, END_SUCCEEDED, FAIL_UNFINISHED, SUCCEED_ACTIVATED};

    #[test]
    fn a_statement_that_uses_the_time_twice_reads_the_clock_once() {
        for (name, text) in [
            ("END_MEMBER", END_MEMBER),
            ("END_SUCCEEDED", END_SUCCEEDED),
            ("SUCCEED_ACTIVATED", SUCCEED_ACTIVATED),
            ("FAIL_UNFINISHED", FAIL_UNFINISHED),
            ("GIVE_LEASE", crate::postgres::leases::GIVE_LEASE),
            ("DROP_LEASE", crate::postgres::leases::DROP_LEASE),
            ("SILENT_WAITS", crate::postgres::leases::SILENT_WAITS),
        ] {
            assert_eq!(
                text.matches("clock_timestamp()").count(),
                1,
                "{name} reads the server's clock more than once"
            );
            assert!(text.matches("now.t").count() >= 2, "{name}");
        }
    }
}
