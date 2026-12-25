//! `nodes`, `node_beats` and `space_placement`, and the leases of members
//! (stage 5, piece 5.2a1; C106, C108).
//!
//! A SQLite database is one process's at a time: the lock on its file
//! says so. A row that is not ended when a Hub joins therefore belongs to
//! a process that has ended, whatever its name and whatever heartbeat it
//! has (C108(5)). There is no janitor here, so the join that ends such a
//! row also cleans it. Times are the host's clock.

use super::{
    Query, SqliteStore, corrupt, execute, fetch_list, fetch_opt, get, map_error, parsed, word,
};
use crate::model::{
    Beat, Beaten, EndedWhy, GoneReport, HostMark, JoinRefused, JoinRule, Joined, LeaseHeld, Leased,
    Member, MemberActivated, MemberState, Millis, NewMember, NodeId, RESERVED_LEASES, Release,
};
use crate::model::{DeploymentState, EndedDeployment};
use crate::repo::{MemberRepo, StoreError, StoreResult};
use openseat_types::ErrorCode;
use openseat_types::id::{DeploymentId, EventId, UserId};
use sqlx::SqliteConnection;
use sqlx::sqlite::SqliteRow;
use std::collections::BTreeMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// An ended row is removed by a join once it ended this long ago.
const ENDED_ROWS_KEPT: Millis = 24 * 60 * 60 * 1000;

/// Whose fault an interrupted deployment is, as `deployments.fault` has
/// it.
const FAULT_HUB: &str = "hub";

const MEMBER: &str = "SELECT n.*, b.beat_at, b.published
    FROM nodes n LEFT JOIN node_beats b ON b.node_id = n.id
    WHERE n.id = ?1";

const MEMBERS: &str = "SELECT n.*, b.beat_at, b.published
    FROM nodes n LEFT JOIN node_beats b ON b.node_id = n.id
    ORDER BY n.created_at, n.id";

const MEMBERS_NAMED: &str = "SELECT n.*, b.beat_at, b.published
    FROM nodes n LEFT JOIN node_beats b ON b.node_id = n.id
    WHERE n.name = ?1
    ORDER BY n.created_at, n.id";

const UNSEEN: &str = "SELECT n.*, NULL AS beat_at, NULL AS published
    FROM nodes n
    WHERE n.state = 'joining' AND n.seen_by IS NULL
    ORDER BY n.created_at, n.id";

/// The ended members that still have to be cleaned: `?1` now, `?2` the
/// node timeout in ms.
const UNCLEANED: &str = "SELECT id FROM nodes
    WHERE cleaned_at IS NULL AND ended_at IS NOT NULL
      AND (state = 'gone'
           OR (ended_why = 'stopped_running'
               AND COALESCE(last_beat_at, ended_at) < ?1 - ?2))
    ORDER BY ended_at, id";

/// The rows a join ends or cleans: every row but the joining one that is
/// not ended, or is ended and not cleaned.
const LEFT_BEHIND: &str = "SELECT id, name, ended_at FROM nodes
    WHERE id <> ?1 AND (ended_at IS NULL OR cleaned_at IS NULL)
    ORDER BY created_at, id";

/// The unfinished deployments of the member `?1`, read before the join
/// ends them (C120(3)).
const DEPLOYMENTS_TO_END: &str = "SELECT id, state FROM deployments
    WHERE node_id = ?1 AND state NOT IN ('succeeded', 'failed', 'cancelled')
    ORDER BY id";

const INSERT_MEMBER: &str = "INSERT INTO nodes (id, name, state, release, release_serial,
        platform, fingerprints, boot_id, lock_dev, lock_ino, pid, process_started, proof,
        created_at)
    VALUES (?1, ?2, 'joining', ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)";

const DELETE_BEAT: &str = "DELETE FROM node_beats WHERE node_id = ?1 RETURNING beat_at";

const DELETE_BEAT_SEEN: &str = "DELETE FROM node_beats
    WHERE node_id = ?1 AND beat_at = ?2
    RETURNING beat_at";

/// Ends a member that is not ended: `?2` the state, `?3` why, `?4` its
/// last heartbeat, `?5` whether it is cleaned with this, `?6` now.
const END_MEMBER: &str = "UPDATE nodes SET state = ?2, ended_why = ?3, ended_at = ?6,
        last_beat_at = COALESCE(?4, last_beat_at),
        cleaned_at = CASE WHEN ?5 THEN ?6 ELSE cleaned_at END
    WHERE id = ?1 AND ended_at IS NULL";

/// As [`END_MEMBER`], for the succession: also a member that left as
/// `stopped_running` and is not cleaned yet can be succeeded (C111).
const END_SUCCEEDED: &str = "UPDATE nodes SET state = ?2, ended_why = ?3, ended_at = ?6,
        last_beat_at = COALESCE(?4, last_beat_at),
        cleaned_at = CASE WHEN ?5 THEN ?6 ELSE cleaned_at END
    WHERE id = ?1
      AND (ended_at IS NULL
           OR (state = 'left' AND ended_why = 'stopped_running' AND cleaned_at IS NULL))";

const MOVE_RUNNING_RUNS: &str = "UPDATE runs SET node_id = ?2, updated_at = ?3,
        revision = revision + 1
    WHERE node_id = ?1 AND state = 'running'";

/// Records as succeeded the unfinished deployments of the member `?1`
/// whose version is their space's active version (C57(4)).
const SUCCEED_ACTIVATED: &str = "UPDATE deployments SET state = 'succeeded',
        error_code = NULL, fault = NULL, finished_at = ?2, updated_at = ?2,
        revision = revision + 1
    WHERE node_id = ?1 AND state NOT IN ('succeeded', 'failed', 'cancelled')
      AND version_id IS NOT NULL
      AND EXISTS (SELECT 1 FROM spaces s
                  WHERE s.id = deployments.space_id
                    AND s.active_version_id = deployments.version_id)";

const FAIL_UNFINISHED: &str = "UPDATE deployments SET state = 'failed',
        error_code = ?3, fault = ?4, finished_at = ?2, updated_at = ?2,
        revision = revision + 1
    WHERE node_id = ?1 AND state NOT IN ('succeeded', 'failed', 'cancelled')
    RETURNING id";

const UNFINISHED_OF: &str = "SELECT 1 AS named
    WHERE EXISTS (SELECT 1 FROM runs WHERE node_id = ?1 AND state = 'running')
       OR EXISTS (SELECT 1 FROM deployments
                  WHERE node_id = ?1 AND state NOT IN ('succeeded', 'failed', 'cancelled'))";

const STATE_OF: &str = "SELECT state, seen_by FROM nodes WHERE id = ?1";

/// A member that is active, or that drains and still runs instances
/// (C157, C158(4)): the confirmation of a second node counts both, and
/// users' own instances are instances.
/// The clause on `bound_instances` is defensive: a user's own instance
/// has a placement entry too, and a row without one (an instance that runs
/// without a place) is counted all the same.
const OTHER_ACTIVE: &str = "SELECT 1 AS active FROM nodes
    WHERE id <> ?1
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
    SET confirmed_at = ?1, confirmed_by = ?2 WHERE confirmed_at IS NULL";

const ACTIVATE: &str = "UPDATE nodes SET state = 'active' WHERE id = ?1 AND state = 'joining'";

const WITNESS: &str = "UPDATE nodes SET seen_by = ?2
    WHERE id = ?1 AND state = 'joining' AND seen_by IS NULL
      AND EXISTS (SELECT 1 FROM nodes w WHERE w.id = ?2 AND w.state = 'active')";

const LIVE_STATE: &str = "SELECT state FROM nodes WHERE id = ?1 AND ended_at IS NULL";

/// What a member says of its likeness, after its join: `$1` the member,
/// `$2` the fingerprints as JSON.
const RECORD_FINGERPRINTS: &str = "UPDATE nodes SET fingerprints = ?2
    WHERE id = ?1 AND ended_at IS NULL";

/// The heartbeat: the row is made if the member has none.
const BEAT: &str = "INSERT INTO node_beats (node_id, beat_at, published)
    VALUES (?1, ?2, ?3)
    ON CONFLICT (node_id) DO UPDATE SET
        beat_at = excluded.beat_at,
        published = COALESCE(excluded.published, node_beats.published)";

/// No check that another member is active is made here: a SQLite database
/// has the one member that holds its file, and a drain there is its own.
const DRAIN: &str = "UPDATE nodes SET state = 'draining', drain_deadline = ?2, drained_at = ?3
    WHERE id = ?1 AND state = 'active'";

/// Copies the drain of the newest row of the node's name that was drained
/// and did not end `left` onto the new member `?1` (`?2` its name), as the
/// PostgreSQL store does at the join. A row that ends `left` has no drain
/// ([`CLEAR_DRAIN`]), but for one that an earlier build wrote.
const COPY_DRAIN: &str = "UPDATE nodes SET
        drained_at = (SELECT s.drained_at FROM
                        (SELECT drained_at, state FROM nodes
                          WHERE name = ?2 AND id <> ?1 AND drained_at IS NOT NULL
                          ORDER BY id DESC LIMIT 1) s
                      WHERE s.state <> 'left'),
        drain_deadline = (SELECT s.drain_deadline FROM
                        (SELECT drain_deadline, state FROM nodes
                          WHERE name = ?2 AND id <> ?1 AND drained_at IS NOT NULL
                          ORDER BY id DESC LIMIT 1) s
                      WHERE s.state <> 'left')
    WHERE id = ?1";

/// Clears the drain on every row of the name of the member `?1`, in the
/// transaction that ends the drain: an orderly stop, or an activation that
/// drops it. A row that kept it would bring it back at a later join
/// ([`COPY_DRAIN`]), and would never be removed ([`DELETE_ENDED`]).
const CLEAR_DRAIN: &str = "UPDATE nodes SET drained_at = NULL, drain_deadline = NULL
    WHERE name = (SELECT name FROM nodes WHERE id = ?1) AND drained_at IS NOT NULL";

/// What the member `?1` carries of a drain.
const OWN_DRAIN: &str = "SELECT drained_at, drain_deadline FROM nodes WHERE id = ?1";

/// Another member that is active (as the PostgreSQL store reads it).
const ANOTHER_ACTIVE: &str = "SELECT 1 AS active FROM nodes
    WHERE id <> ?1 AND state = 'active' LIMIT 1";

/// Activates the member `?1` into the drain it carries.
const ACTIVATE_DRAINING: &str = "UPDATE nodes SET state = 'draining'
    WHERE id = ?1 AND state = 'joining'";

/// Activates the member `?1` as `active`, and drops the drain it carried.
const ACTIVATE_DROPPING: &str = "UPDATE nodes
    SET state = 'active', drained_at = NULL, drain_deadline = NULL
    WHERE id = ?1 AND state = 'joining'";

const DEADLINE_OF: &str = "SELECT drain_deadline FROM nodes WHERE id = ?1";

const UNCLEANED_NAME: &str = "SELECT name FROM nodes
    WHERE id = ?1 AND ended_at IS NOT NULL AND cleaned_at IS NULL";

/// The open rows of the pods of the member `?1` that are not runs' are
/// the member `?2`'s (C34).
const REOWN_PODS: &str = "UPDATE remote_instances SET member_id = ?2,
        owner_name = COALESCE((SELECT name FROM nodes WHERE id = ?2), owner_name)
    WHERE member_id = ?1 AND state <> 'closed' AND kind <> 'run'
    RETURNING id";

const SET_CLEANED: &str = "UPDATE nodes SET cleaned_at = ?2
    WHERE id = ?1 AND cleaned_at IS NULL";

const INSERT_EVENT: &str = "INSERT INTO events (id, created_at, space_id, actor_id, kind,
        reason, detail, source_addr)
    VALUES (?1, ?2, NULL, NULL, 'node.gone', NULL, ?3, NULL)";

/// Removes the ended, cleaned members that ended before `?1` and that no
/// run that is going and no unfinished deployment names (C124(5)).
const DELETE_ENDED: &str = "DELETE FROM nodes
    WHERE ended_at IS NOT NULL AND ended_at < ?1 AND cleaned_at IS NOT NULL
      AND NOT EXISTS (SELECT 1 FROM runs
                      WHERE runs.node_id = nodes.id AND runs.state = 'running')
      AND NOT EXISTS (SELECT 1 FROM deployments
                      WHERE deployments.node_id = nodes.id
                        AND deployments.state NOT IN ('succeeded', 'failed', 'cancelled'))
      AND NOT (nodes.drained_at IS NOT NULL AND nodes.state <> 'left'
               AND NOT EXISTS (SELECT 1 FROM nodes n2
                               WHERE n2.name = nodes.name AND n2.id > nodes.id
                                 AND n2.drained_at IS NOT NULL))";

/// Whether a lease is held: `?1` its name, `?2` the holder, `?3` the
/// fencing number, `?4` now.
const LEASE_HELD: &str = "SELECT 1 AS held FROM leases
    WHERE name = ?1 AND holder = ?2 AND fencing = ?3 AND expires_at > ?4
      AND EXISTS (SELECT 1 FROM nodes WHERE nodes.id = leases.holder
                    AND nodes.ended_at IS NULL)";

/// A lease's row: `?1` its name, `?2` now.
const LEASE: &str = "SELECT l.holder, l.fencing, l.expires_at > ?2 AS valid,
        EXISTS (SELECT 1 FROM nodes n WHERE n.id = l.holder AND n.ended_at IS NULL) AS member
    FROM leases l WHERE l.name = ?1";

const INSERT_LEASE: &str = "INSERT INTO leases (id, created_at, updated_at, revision, name,
        holder, fencing, expires_at)
    VALUES (?1, ?2, ?2, 1, ?3, ?4, 1, ?5)";

const GIVE_LEASE: &str = "UPDATE leases SET holder = ?2, fencing = ?4, expires_at = ?3,
        updated_at = ?5, revision = revision + 1
    WHERE name = ?1";

/// Whether `?1` is a member that may take a lease: one that is `joining`
/// or `active`, not one that drains (piece 5.2e1).
const ACTIVE_STATE: &str = "SELECT state FROM nodes
    WHERE id = ?1 AND ended_at IS NULL AND state IN ('joining', 'active')";

const RENEW_LEASE: &str = "UPDATE leases SET expires_at = ?4 + ?3, updated_at = ?4,
        revision = revision + 1
    WHERE name = ?1 AND holder = ?2 AND expires_at > ?4
      AND EXISTS (SELECT 1 FROM nodes n WHERE n.id = ?2 AND n.ended_at IS NULL
                    AND n.state IN ('active', 'joining'))
    RETURNING fencing";

const DROP_LEASE_OF: &str = "UPDATE leases SET expires_at = ?3, updated_at = ?3,
        revision = revision + 1
    WHERE name = ?1 AND holder = ?2 AND expires_at > ?3";

const DROP_LEASE: &str = "UPDATE leases SET expires_at = ?4, updated_at = ?4,
        revision = revision + 1
    WHERE name = ?1 AND holder = ?2 AND fencing = ?3 AND expires_at > ?4";

/// The host's clock, in ms.
pub(super) fn now_ms() -> Millis {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| {
            i64::try_from(since.as_millis()).unwrap_or(i64::MAX)
        })
}

/// A node timeout, or another wait, in ms.
fn ms(wait: Duration) -> Millis {
    crate::repo::wait_ms(wait)
}

fn number(row: &SqliteRow, column: &str) -> StoreResult<u64> {
    let text: String = get(row, column)?;
    text.parse().map_err(|_| corrupt(column, &text))
}

fn member_from(row: &SqliteRow) -> StoreResult<Member> {
    let fingerprints: String = get(row, "fingerprints")?;
    let fingerprints: BTreeMap<String, String> =
        serde_json::from_str(&fingerprints).map_err(|_| corrupt("fingerprints", &fingerprints))?;
    let why: Option<String> = get(row, "ended_why")?;
    Ok(Member {
        id: NodeId(get(row, "id")?),
        name: get(row, "name")?,
        release: Release {
            text: get(row, "release")?,
            serial: u32::try_from(get::<i64>(row, "release_serial")?)
                .map_err(|_| corrupt("release_serial", ""))?,
        },
        platform: get(row, "platform")?,
        fingerprints,
        host: HostMark {
            boot_id: get(row, "boot_id")?,
            lock_dev: number(row, "lock_dev")?,
            lock_ino: number(row, "lock_ino")?,
            pid: u32::try_from(get::<i64>(row, "pid")?).map_err(|_| corrupt("pid", ""))?,
            process_started: number(row, "process_started")?,
        },
        proof: get(row, "proof")?,
        seen_by: get::<Option<String>>(row, "seen_by")?.map(NodeId),
        state: word(row, "state", MemberState::parse)?,
        created_at: get(row, "created_at")?,
        ended_at: get(row, "ended_at")?,
        ended_why: why
            .map(|why| EndedWhy::parse(&why).ok_or_else(|| corrupt("ended_why", &why)))
            .transpose()?,
        last_beat_at: get(row, "last_beat_at")?,
        cleaned_at: get(row, "cleaned_at")?,
        drain_deadline: get(row, "drain_deadline")?,
        drained_at: get(row, "drained_at")?,
    })
}

fn member_and_beat_from(row: &SqliteRow) -> StoreResult<(Member, Option<Beat>)> {
    let member = member_from(row)?;
    let beat = get::<Option<Millis>>(row, "beat_at")?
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

fn id_from(row: &SqliteRow) -> StoreResult<NodeId> {
    Ok(NodeId(get(row, "id")?))
}

fn found(_: &SqliteRow) -> StoreResult<()> {
    Ok(())
}

fn q(text: &'static str) -> Query<'static> {
    sqlx::query(text)
}

/// As what a member is ended.
#[derive(Clone, Copy)]
struct EndAs {
    state: MemberState,
    why: EndedWhy,
    cleaned: bool,
    succession: bool,
}

const SILENT: EndAs = EndAs {
    state: MemberState::Gone,
    why: EndedWhy::Silent,
    cleaned: false,
    succession: false,
};

/// Ends the member `id`: the one function that ends a member. It deletes
/// the heartbeat's row (only the one `seen`, when that is given), sets
/// the state and copies the heartbeat's time into `last_beat_at`, and
/// touches no other table. Whether it ended the member.
async fn end_on(
    conn: &mut SqliteConnection,
    id: &str,
    seen: Option<Millis>,
    end_as: EndAs,
    now: Millis,
) -> StoreResult<bool> {
    let beat = |row: &SqliteRow| get::<Millis>(row, "beat_at");
    let beat_at = match seen {
        None => fetch_opt(q(DELETE_BEAT).bind(id.to_owned()), &mut *conn, beat).await?,
        Some(at) => {
            let deleted = fetch_opt(
                q(DELETE_BEAT_SEEN).bind(id.to_owned()).bind(at),
                &mut *conn,
                beat,
            )
            .await?;
            if deleted.is_none() {
                return Ok(false);
            }
            deleted
        }
    };
    let statement = if end_as.succession {
        END_SUCCEEDED
    } else {
        END_MEMBER
    };
    let changed = execute(
        q(statement)
            .bind(id.to_owned())
            .bind(end_as.state.as_str())
            .bind(end_as.why.as_str())
            .bind(beat_at)
            .bind(end_as.cleaned)
            .bind(now),
        &mut *conn,
    )
    .await?;
    Ok(changed == 1)
}

/// Ends the unfinished deployments of the member `node`, as on Postgres:
/// the ids of those that were failed, in order.
async fn end_deployments(
    conn: &mut SqliteConnection,
    node: &str,
    now: Millis,
) -> StoreResult<Vec<DeploymentId>> {
    execute(
        q(SUCCEED_ACTIVATED).bind(node.to_owned()).bind(now),
        &mut *conn,
    )
    .await?;
    let mut failed = fetch_list(
        q(FAIL_UNFINISHED)
            .bind(node.to_owned())
            .bind(now)
            .bind(ErrorCode::DeployInterrupted.as_str())
            .bind(FAULT_HUB),
        &mut *conn,
        |row| parsed(row, "id"),
    )
    .await?;
    failed.sort();
    Ok(failed)
}

/// Cleans the ended member `id`, named `name`: its deployments are ended,
/// `cleaned_at` is set, its pods are the member `to`'s (C34), and the
/// event `node.gone` is recorded.
async fn clean_on(
    conn: &mut SqliteConnection,
    id: &str,
    name: &str,
    to: &str,
    now: Millis,
) -> StoreResult<GoneReport> {
    let deployments = end_deployments(conn, id, now).await?;
    let failed = u32::try_from(deployments.len()).unwrap_or(u32::MAX);
    execute(q(SET_CLEANED).bind(id.to_owned()).bind(now), &mut *conn).await?;
    // Its entries and the rows of its users' own instances go (5.2c1).
    let (places, bound) = super::placement::clean_member(conn, id).await?;
    // Its pods are the cleaner's, each with the epoch it had: the cleaner
    // takes it above that at its first use and keeps or stops it by the
    // placement rules (piece 6.3-A, C34). A run's row passes with its
    // run, not here.
    let given = q(REOWN_PODS)
        .bind(id.to_owned())
        .bind(to.to_owned())
        .fetch_all(&mut *conn)
        .await
        .map_err(super::map_error)?
        .iter()
        .map(|row| super::parsed(row, "id"))
        .collect::<StoreResult<Vec<_>>>()?;
    // Its claims on environments' builds are let go (5.2b2, C97).
    execute(
        q("DELETE FROM environment_builds WHERE claimed_by = ?1").bind(id.to_owned()),
        &mut *conn,
    )
    .await?;
    let detail = serde_json::json!({
        "node": id,
        "name": name,
        "deployments_failed": failed,
    });
    execute(
        q(INSERT_EVENT)
            .bind(EventId::new().to_string())
            .bind(now)
            .bind(detail.to_string()),
        &mut *conn,
    )
    .await?;
    Ok(GoneReport {
        deployments_failed: failed,
        deployments,
        places,
        bound,
        given,
    })
}

pub(super) async fn lease_held(
    conn: &mut SqliteConnection,
    lease: &LeaseHeld,
    now: Millis,
) -> StoreResult<bool> {
    Ok(fetch_opt(
        q(LEASE_HELD)
            .bind(lease.name.clone())
            .bind(lease.holder.as_str().to_owned())
            .bind(lease.fencing)
            .bind(now),
        &mut *conn,
        found,
    )
    .await?
    .is_some())
}

pub(super) fn lease_lost(name: &str) -> StoreError {
    StoreError::Unavailable(format!(
        "the lease `{name}` is no longer held by this member: nothing was committed"
    ))
}

impl SqliteStore {
    /// `LeaseRepo::hold_lease`, by the host's clock.
    pub(super) async fn hold_member_lease(
        &self,
        name: &str,
        node: &NodeId,
        ttl: Duration,
    ) -> StoreResult<Leased> {
        if RESERVED_LEASES.contains(&name) {
            return Err(StoreError::Invalid(
                "this lease is not a member's to hold: it belongs to commands",
            ));
        }
        crate::repo::check_name(name)?;
        crate::repo::check_name(node.as_str())?;
        let now = now_ms();
        let expires_at = now.saturating_add(ms(ttl));
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        if fetch_opt(
            q(ACTIVE_STATE).bind(node.as_str().to_owned()),
            &mut *tx,
            found,
        )
        .await?
        .is_none()
        {
            return Ok(Leased::NotAMember);
        }
        let stored = fetch_opt(q(LEASE).bind(name.to_owned()).bind(now), &mut *tx, |row| {
            Ok((
                get::<String>(row, "holder")?,
                get::<i64>(row, "fencing")?,
                get::<bool>(row, "valid")?,
                get::<bool>(row, "member")?,
            ))
        })
        .await?;
        let fencing = match stored {
            None => {
                execute(
                    q(INSERT_LEASE)
                        .bind(EventId::new().to_string())
                        .bind(now)
                        .bind(name.to_owned())
                        .bind(node.as_str().to_owned())
                        .bind(expires_at),
                    &mut *tx,
                )
                .await?;
                1
            }
            Some((holder, fencing, valid, holder_lives)) => {
                let fencing = if holder == node.as_str() {
                    fencing
                } else if valid && holder_lives {
                    return Ok(Leased::Other(NodeId(holder)));
                } else {
                    fencing.saturating_add(1)
                };
                execute(
                    q(GIVE_LEASE)
                        .bind(name.to_owned())
                        .bind(node.as_str().to_owned())
                        .bind(expires_at)
                        .bind(fencing)
                        .bind(now),
                    &mut *tx,
                )
                .await?;
                fencing
            }
        };
        tx.commit().await.map_err(map_error)?;
        Ok(Leased::Held(LeaseHeld {
            name: name.to_owned(),
            holder: node.clone(),
            fencing,
        }))
    }

    /// `LeaseRepo::renew_lease`, by the host's clock.
    pub(super) async fn renew_member_lease(
        &self,
        name: &str,
        node: &NodeId,
        ttl: Duration,
    ) -> StoreResult<Option<LeaseHeld>> {
        crate::repo::check_name(name)?;
        crate::repo::check_name(node.as_str())?;
        let fencing = fetch_opt(
            q(RENEW_LEASE)
                .bind(name.to_owned())
                .bind(node.as_str().to_owned())
                .bind(ms(ttl))
                .bind(now_ms()),
            &self.writer,
            |row| get::<i64>(row, "fencing"),
        )
        .await?;
        Ok(fencing.map(|fencing| LeaseHeld {
            name: name.to_owned(),
            holder: node.clone(),
            fencing,
        }))
    }

    /// `LeaseRepo::drop_lease_of`, by the host's clock.
    pub(super) async fn drop_member_lease_of(
        &self,
        name: &str,
        node: &NodeId,
    ) -> StoreResult<bool> {
        Ok(execute(
            q(DROP_LEASE_OF)
                .bind(name.to_owned())
                .bind(node.as_str().to_owned())
                .bind(now_ms()),
            &self.writer,
        )
        .await?
            > 0)
    }

    /// `LeaseRepo::drop_lease`, by the host's clock.
    pub(super) async fn drop_member_lease(&self, held: &LeaseHeld) -> StoreResult<()> {
        execute(
            q(DROP_LEASE)
                .bind(held.name.clone())
                .bind(held.holder.as_str().to_owned())
                .bind(held.fencing)
                .bind(now_ms()),
            &self.writer,
        )
        .await?;
        Ok(())
    }

    /// A handle as the member `id`. A SQLite database has one process and
    /// one member that is not ended: the lock on the file is its fence,
    /// so this is the same store.
    pub fn as_member(&self, _id: &NodeId) -> SqliteStore {
        self.clone()
    }

    /// A handle under `lease`: the same store, for the reason
    /// [`SqliteStore::as_member`] gives.
    pub fn under(&self, _lease: &LeaseHeld) -> SqliteStore {
        self.clone()
    }
}

/// The unfinished deployments of the member `node`, as they are before
/// the join ends them.
async fn deployments_to_end(
    conn: &mut SqliteConnection,
    node: &str,
) -> StoreResult<Vec<EndedDeployment>> {
    fetch_list(q(DEPLOYMENTS_TO_END).bind(node.to_owned()), conn, |row| {
        Ok(EndedDeployment {
            id: super::parsed(row, "id")?,
            was: word(row, "state", DeploymentState::parse)?,
        })
    })
    .await
}

impl SqliteStore {
    /// The transaction of `join_member`. `ended` gets the deployments
    /// it ends; they are ended only if the join commits.
    async fn join_in(
        &self,
        new: &NewMember,
        rule: &JoinRule,
        ended: &mut Vec<EndedDeployment>,
    ) -> StoreResult<Joined> {
        crate::repo::check_name(new.id.as_str())?;
        crate::repo::check_name(&new.name)?;
        let now = now_ms();
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        // A join sent again after its answer was lost finds its own row.
        if let Some((existing, _)) = fetch_opt(
            q(MEMBER).bind(new.id.as_str().to_owned()),
            &mut *tx,
            member_and_beat_from,
        )
        .await?
        {
            return Ok(if existing.state.is_ended() {
                Joined::Refused(JoinRefused::Changed)
            } else {
                Joined::Member(Box::new(existing))
            });
        }
        // The succession.
        if let Some(earlier) = &rule.succeeds {
            let succeeded = EndAs {
                state: MemberState::Gone,
                why: EndedWhy::Succeeded,
                cleaned: true,
                succession: true,
            };
            if !end_on(&mut tx, earlier.as_str(), None, succeeded, now).await? {
                return Ok(Joined::Refused(JoinRefused::Changed));
            }
            execute(
                q(MOVE_RUNNING_RUNS)
                    .bind(earlier.as_str().to_owned())
                    .bind(new.id.as_str().to_owned())
                    .bind(now),
                &mut *tx,
            )
            .await?;
            ended.extend(deployments_to_end(&mut tx, earlier.as_str()).await?);
            end_deployments(&mut tx, earlier.as_str(), now).await?;
            // Its entries and the rows of its users' own instances are
            // the successor's (5.2c1).
            super::placement::move_member(&mut tx, earlier.as_str(), new.id.as_str()).await?;
            execute(
                q("UPDATE environment_builds SET claimed_by = ?2 WHERE claimed_by = ?1")
                    .bind(earlier.as_str().to_owned())
                    .bind(new.id.as_str().to_owned()),
                &mut *tx,
            )
            .await?;
        }
        // Every other row that is not ended is stale here, whatever its
        // name: it is ended as silent, and cleaned, as is a row that was
        // ended and not cleaned. No row keeps this node out.
        let behind = fetch_list(
            q(LEFT_BEHIND).bind(new.id.as_str().to_owned()),
            &mut *tx,
            |row| {
                Ok((
                    get::<String>(row, "id")?,
                    get::<String>(row, "name")?,
                    get::<Option<Millis>>(row, "ended_at")?,
                ))
            },
        )
        .await?;
        for (id, name, ended_at) in behind {
            if ended_at.is_none() {
                end_on(&mut tx, &id, None, SILENT, now).await?;
            }
            ended.extend(deployments_to_end(&mut tx, &id).await?);
            clean_on(&mut tx, &id, &name, new.id.as_str(), now).await?;
        }
        execute(
            q(DELETE_ENDED).bind(now.saturating_sub(ENDED_ROWS_KEPT)),
            &mut *tx,
        )
        .await?;
        let fingerprints = serde_json::to_string(&new.fingerprints)
            .map_err(|_| StoreError::Invalid("the fingerprints cannot be written as JSON"))?;
        execute(
            q(INSERT_MEMBER)
                .bind(new.id.as_str().to_owned())
                .bind(new.name.clone())
                .bind(new.release.text.clone())
                .bind(i64::from(new.release.serial))
                .bind(new.platform.clone())
                .bind(fingerprints)
                .bind(new.host.boot_id.clone())
                .bind(new.host.lock_dev.to_string())
                .bind(new.host.lock_ino.to_string())
                .bind(i64::from(new.host.pid))
                .bind(new.host.process_started.to_string())
                .bind(new.proof.clone())
                .bind(now),
            &mut *tx,
        )
        .await?;
        execute(
            q(COPY_DRAIN)
                .bind(new.id.as_str().to_owned())
                .bind(new.name.clone()),
            &mut *tx,
        )
        .await?;
        // After the new row is written: what a succession moved is the
        // new member's, and is kept (5.2c1).
        super::placement::delete_ownerless(&mut tx).await?;
        let member = fetch_opt(
            q(MEMBER).bind(new.id.as_str().to_owned()),
            &mut *tx,
            member_and_beat_from,
        )
        .await?
        .map(|(member, _)| member)
        .ok_or_else(|| corrupt("id", ""))?;
        tx.commit().await.map_err(map_error)?;
        Ok(Joined::Member(Box::new(member)))
    }
}

impl MemberRepo for SqliteStore {
    async fn members_named(&self, name: &str) -> StoreResult<Vec<(Member, Option<Beat>)>> {
        fetch_list(
            q(MEMBERS_NAMED).bind(name.to_owned()),
            &self.readers,
            member_and_beat_from,
        )
        .await
    }

    async fn join_member(&self, new: &NewMember, rule: &JoinRule) -> StoreResult<Joined> {
        Ok(self.join_member_ending(new, rule).await?.0)
    }

    async fn join_member_ending(
        &self,
        new: &NewMember,
        rule: &JoinRule,
    ) -> StoreResult<(Joined, Vec<EndedDeployment>)> {
        let mut ended = Vec::new();
        let joined = self.join_in(new, rule, &mut ended).await?;
        if !matches!(joined, Joined::Member(_)) {
            ended.clear();
        }
        Ok((joined, ended))
    }

    async fn activate_member(&self, id: &NodeId) -> StoreResult<MemberActivated> {
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        let stored = fetch_opt(q(STATE_OF).bind(id.as_str().to_owned()), &mut *tx, |row| {
            Ok((
                word(row, "state", MemberState::parse)?,
                get::<Option<String>>(row, "seen_by")?,
            ))
        })
        .await?;
        let Some((state, seen_by)) = stored else {
            return Ok(MemberActivated::Ended);
        };
        match state {
            MemberState::Joining => {}
            MemberState::Active => return Ok(MemberActivated::Yes),
            MemberState::Draining => {
                let deadline = fetch_opt(
                    q(DEADLINE_OF).bind(id.as_str().to_owned()),
                    &mut *tx,
                    |row| get::<Option<Millis>>(row, "drain_deadline"),
                )
                .await?
                .flatten();
                return Ok(MemberActivated::Draining(deadline));
            }
            MemberState::Gone | MemberState::Left => return Ok(MemberActivated::Ended),
        }
        let other_active = fetch_opt(
            q(OTHER_ACTIVE).bind(id.as_str().to_owned()),
            &mut *tx,
            found,
        )
        .await?
        .is_some();
        // The second member of an installation waits for the one
        // confirmation (C98).
        if other_active
            && fetch_opt(q(CONFIRMED), &mut *tx, |row| {
                get::<Option<i64>>(row, "confirmed_at")
            })
            .await?
            .flatten()
            .is_none()
        {
            return Ok(MemberActivated::Unconfirmed);
        }
        if seen_by.is_none() && other_active {
            return Ok(MemberActivated::NotSeen);
        }
        let carried = fetch_opt(q(OWN_DRAIN).bind(id.as_str().to_owned()), &mut *tx, |row| {
            Ok((
                get::<Option<Millis>>(row, "drained_at")?,
                get::<Option<Millis>>(row, "drain_deadline")?,
            ))
        })
        .await?;
        if let Some((Some(_), deadline)) = carried {
            let others = fetch_opt(
                q(ANOTHER_ACTIVE).bind(id.as_str().to_owned()),
                &mut *tx,
                found,
            )
            .await?
            .is_some();
            let (statement, answer) = if others {
                (ACTIVATE_DRAINING, MemberActivated::Draining(deadline))
            } else {
                (ACTIVATE_DROPPING, MemberActivated::DrainDropped)
            };
            let changed = execute(q(statement).bind(id.as_str().to_owned()), &mut *tx).await?;
            if changed == 1 && !others {
                execute(q(CLEAR_DRAIN).bind(id.as_str().to_owned()), &mut *tx).await?;
            }
            tx.commit().await.map_err(map_error)?;
            return Ok(if changed == 1 {
                answer
            } else {
                MemberActivated::Ended
            });
        }
        let changed = execute(q(ACTIVATE).bind(id.as_str().to_owned()), &mut *tx).await?;
        tx.commit().await.map_err(map_error)?;
        Ok(if changed == 1 {
            MemberActivated::Yes
        } else {
            MemberActivated::Ended
        })
    }

    async fn confirmation(&self) -> StoreResult<Option<Millis>> {
        Ok(fetch_opt(q(CONFIRMED), &self.readers, |row| {
            get::<Option<i64>>(row, "confirmed_at")
        })
        .await?
        .flatten())
    }

    async fn confirm_several_nodes(&self, by: UserId) -> StoreResult<bool> {
        let now = now_ms();
        Ok(execute(q(CONFIRM).bind(now).bind(by.to_string()), &self.writer).await? > 0)
    }

    async fn unseen_members(&self) -> StoreResult<Vec<Member>> {
        fetch_list(q(UNSEEN), &self.readers, member_from).await
    }

    async fn witness_member(&self, joining: &NodeId, by: &NodeId) -> StoreResult<bool> {
        let seen = execute(
            q(WITNESS)
                .bind(joining.as_str().to_owned())
                .bind(by.as_str().to_owned()),
            &self.writer,
        )
        .await?;
        Ok(seen == 1)
    }

    async fn record_member_fingerprints(
        &self,
        id: &NodeId,
        fingerprints: &BTreeMap<String, String>,
    ) -> StoreResult<bool> {
        let fingerprints = serde_json::to_string(fingerprints)
            .map_err(|_| StoreError::Invalid("the fingerprints cannot be written as JSON"))?;
        let written = execute(
            q(RECORD_FINGERPRINTS)
                .bind(id.as_str().to_owned())
                .bind(fingerprints),
            &self.writer,
        )
        .await?;
        Ok(written == 1)
    }

    async fn beat(&self, id: &NodeId, published: Option<&str>) -> StoreResult<Beaten> {
        let now = now_ms();
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        let state = fetch_opt(
            q(LIVE_STATE).bind(id.as_str().to_owned()),
            &mut *tx,
            |row| word(row, "state", MemberState::parse),
        )
        .await?;
        let Some(state) = state else {
            return Ok(Beaten::Gone);
        };
        execute(
            q(BEAT)
                .bind(id.as_str().to_owned())
                .bind(now)
                .bind(published.map(str::to_owned)),
            &mut *tx,
        )
        .await?;
        tx.commit().await.map_err(map_error)?;
        Ok(Beaten::Is(state, now))
    }

    async fn drain_member(&self, id: &NodeId, deadline: Option<Millis>) -> StoreResult<bool> {
        let drained = execute(
            q(DRAIN)
                .bind(id.as_str().to_owned())
                .bind(deadline)
                .bind(now_ms()),
            &self.writer,
        )
        .await?;
        Ok(drained == 1)
    }

    async fn declare_gone(
        &self,
        id: &NodeId,
        seen_beat_at: Millis,
        lease: &LeaseHeld,
    ) -> StoreResult<bool> {
        let now = now_ms();
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        if !lease_held(&mut tx, lease, now).await? {
            return Ok(false);
        }
        if !end_on(&mut tx, id.as_str(), Some(seen_beat_at), SILENT, now).await? {
            return Ok(false);
        }
        tx.commit().await.map_err(map_error)?;
        Ok(true)
    }

    async fn uncleaned_members(&self, node_timeout: Duration) -> StoreResult<Vec<NodeId>> {
        fetch_list(
            q(UNCLEANED).bind(now_ms()).bind(ms(node_timeout)),
            &self.readers,
            id_from,
        )
        .await
    }

    async fn clean_member(
        &self,
        id: &NodeId,
        lease: &LeaseHeld,
    ) -> StoreResult<Option<GoneReport>> {
        let now = now_ms();
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        let name = fetch_opt(
            q(UNCLEANED_NAME).bind(id.as_str().to_owned()),
            &mut *tx,
            |row| get::<String>(row, "name"),
        )
        .await?;
        let Some(name) = name else {
            return Ok(None);
        };
        if !lease_held(&mut tx, lease, now).await? {
            return Err(lease_lost(&lease.name));
        }
        let report = clean_on(&mut tx, id.as_str(), &name, lease.holder.as_str(), now).await?;
        tx.commit().await.map_err(map_error)?;
        Ok(Some(report))
    }

    async fn leave_member(&self, id: &NodeId, running: bool) -> StoreResult<bool> {
        let now = now_ms();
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
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        if !running
            && fetch_opt(
                q(UNFINISHED_OF).bind(id.as_str().to_owned()),
                &mut *tx,
                found,
            )
            .await?
            .is_some()
        {
            return Ok(false);
        }
        if !end_on(&mut tx, id.as_str(), None, end_as, now).await? {
            return Ok(false);
        }
        // An orderly stop ends the node's drain, whatever runs on.
        execute(q(CLEAR_DRAIN).bind(id.as_str().to_owned()), &mut *tx).await?;
        if !running {
            // A member that stopped everything leaves no entry behind
            // (5.2c1).
            super::placement::clean_member(&mut tx, id.as_str()).await?;
        }
        tx.commit().await.map_err(map_error)?;
        Ok(true)
    }

    async fn members(&self) -> StoreResult<Vec<(Member, Option<Beat>)>> {
        fetch_list(q(MEMBERS), &self.readers, member_and_beat_from).await
    }

    async fn member(&self, id: &NodeId) -> StoreResult<Option<Member>> {
        Ok(fetch_opt(
            q(MEMBER).bind(id.as_str().to_owned()),
            &self.readers,
            member_and_beat_from,
        )
        .await?
        .map(|(member, _)| member))
    }

    async fn delete_ended_members(&self, before: Millis, lease: &LeaseHeld) -> StoreResult<u64> {
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        if !lease_held(&mut tx, lease, now_ms()).await? {
            return Err(lease_lost(&lease.name));
        }
        let removed = execute(q(DELETE_ENDED).bind(before), &mut *tx).await?;
        super::placement::delete_ownerless(&mut tx).await?;
        tx.commit().await.map_err(map_error)?;
        Ok(removed)
    }

    async fn database_now(&self) -> StoreResult<Millis> {
        Ok(now_ms())
    }
}

#[cfg(test)]
mod other_active_tests {
    use super::OTHER_ACTIVE;
    use sqlx::Connection;

    /// [C159] The statement counts a draining member that has a row of a
    /// user's own instance and no placement entry, and not one that has
    /// neither.
    #[tokio::test]
    async fn a_draining_member_with_a_bound_instance_and_no_entry_is_counted() {
        let mut conn = sqlx::SqliteConnection::connect("sqlite::memory:")
            .await
            .unwrap();
        for statement in [
            "CREATE TABLE nodes (id TEXT, state TEXT)",
            "CREATE TABLE placement_entries (owner_kind TEXT, owner_id TEXT, count INTEGER)",
            "CREATE TABLE bound_instances (space_id TEXT, user_id TEXT, node_id TEXT)",
            "INSERT INTO nodes VALUES ('me', 'joining'), ('other', 'draining')",
        ] {
            sqlx::query(statement).execute(&mut conn).await.unwrap();
        }
        async fn count(conn: &mut sqlx::SqliteConnection) -> bool {
            sqlx::query_scalar::<_, i64>(OTHER_ACTIVE)
                .bind("me")
                .fetch_optional(conn)
                .await
                .unwrap()
                .is_some()
        }
        assert!(
            !count(&mut conn).await,
            "a draining member that runs nothing"
        );
        sqlx::query("INSERT INTO bound_instances VALUES ('s', 'u', 'other')")
            .execute(&mut conn)
            .await
            .unwrap();
        assert!(count(&mut conn).await, "a draining member with a bound row");
        sqlx::query("DELETE FROM bound_instances")
            .execute(&mut conn)
            .await
            .unwrap();
        sqlx::query("INSERT INTO placement_entries VALUES ('user', 'other', 1)")
            .execute(&mut conn)
            .await
            .unwrap();
        assert!(!count(&mut conn).await, "an entry of another owner kind");
        sqlx::query("UPDATE placement_entries SET owner_kind = 'node'")
            .execute(&mut conn)
            .await
            .unwrap();
        assert!(count(&mut conn).await, "an entry of the node");
    }
}
