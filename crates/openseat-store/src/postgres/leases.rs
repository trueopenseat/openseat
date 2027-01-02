//! `leases`, and the `hub` lease that keeps a second Hub off the database
//! (C44, C56).

use super::tx::End;
use super::{PgStore, get, map_error, sql};
use crate::hold::{LeaseTiming, lease_clock};
use crate::model::{Lease, LeaseHeld, Leased, LeftRunning, Millis, NodeId, RESERVED_LEASES};
use crate::repo::{LeaseRepo, StoreError, StoreResult};
use openseat_types::id::EventId;
use sqlx::postgres::{PgConnection, PgRow};
use sqlx::{Connection, Row};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

/// The statement that decides `acquire_lease` (kind R): it inserts a free
/// lease, renews the holder's own, takes over an expired one, and changes
/// nothing if another holder's lease is still valid. The fencing number
/// rises only when the lease passes to a holder, not on renewal.
pub(crate) const ACQUIRE_LEASE: &str = "INSERT INTO leases (id, created_at, updated_at,
        revision, name, holder, fencing, expires_at)
    VALUES ($1, $2, $2, 1, $3, $4, 1, $5)
    ON CONFLICT (name) DO UPDATE SET
        fencing = CASE WHEN leases.holder = EXCLUDED.holder AND leases.expires_at > $2
                  THEN leases.fencing ELSE leases.fencing + 1 END,
        holder = EXCLUDED.holder,
        expires_at = EXCLUDED.expires_at,
        updated_at = $2,
        revision = leases.revision + 1
    WHERE leases.holder = EXCLUDED.holder OR leases.expires_at <= $2
    RETURNING fencing";

/// The statement of `release_lease` (kind R). Released means expired now.
/// The row stays, so that the fencing number keeps rising across holders.
pub(crate) const RELEASE_LEASE: &str =
    "UPDATE leases SET expires_at = $1, updated_at = $1, revision = revision + 1
     WHERE name = $2 AND holder = $3 AND expires_at > $1";

/// Takes the `hub` lease when it is free or has run out, timed by the
/// database's clock: `$1` the row's id, `$2` the name, `$3` the holder,
/// `$4` the time to live in ms. The fencing number rises with every take
/// from another holder. The holder before is answered, so that its
/// sessions can be ended (C56). A lease is never taken over from another
/// holder whose lease is still valid; each process has an identity of its
/// own, which the holder carries. A take sent again after its answer was
/// lost finds its own lease, valid, and keeps it with its fencing number
/// (C57(2)).
const TAKE: &str = "WITH previous AS (SELECT holder FROM leases WHERE name = $2)
    INSERT INTO leases (id, created_at, updated_at, revision,
        name, holder, fencing, expires_at)
    SELECT $1, t, t, 1, $2, $3, 1, t + $4
    FROM (SELECT (extract(epoch FROM clock_timestamp()) * 1000)::bigint AS t) AS now
    ON CONFLICT (name) DO UPDATE SET
        fencing = CASE WHEN leases.holder = EXCLUDED.holder
                        AND leases.expires_at > EXCLUDED.updated_at
                  THEN leases.fencing ELSE leases.fencing + 1 END,
        holder = EXCLUDED.holder,
        expires_at = EXCLUDED.expires_at,
        updated_at = EXCLUDED.updated_at,
        revision = leases.revision + 1
    WHERE leases.expires_at <= EXCLUDED.updated_at OR leases.holder = EXCLUDED.holder
    RETURNING fencing, expires_at, (SELECT holder FROM previous) AS previous";

/// Renews the holder's own lease, matched by its holder, which carries the
/// process's identity, and by its fencing number (C56): `$1` the name,
/// `$2` the holder, `$3` the fencing number, `$4` the time to live in ms.
/// Also a lease that ran out is renewed while no one else took it.
const RENEW: &str = "UPDATE leases SET expires_at = now.t + $4, updated_at = now.t,
        revision = leases.revision + 1
    FROM (SELECT (extract(epoch FROM clock_timestamp()) * 1000)::bigint AS t) AS now
    WHERE name = $1 AND holder = $2 AND fencing = $3
    RETURNING fencing, expires_at";

/// Ends the sessions of the holder before (C56), named by their
/// `application_name` (`$1`), where the role may: a member of the role of
/// a session may end it, and no one but a superuser ends a superuser's.
/// Answers each session: its process id, its state, its role, whether the
/// role may end it, and whether it ended within 5 s.
const END_SESSIONS: &str = "SELECT pid, state, role, allowed,
        CASE WHEN allowed THEN pg_terminate_backend(pid, 5000) ELSE false END AS ended
    FROM (SELECT a.pid, coalesce(a.state, '') AS state, r.rolname::text AS role,
            (pg_has_role(a.usesysid, 'MEMBER')
             OR pg_has_role('pg_signal_backend'::name, 'MEMBER'))
            AND (NOT r.rolsuper
                 OR coalesce((SELECT rolsuper FROM pg_roles WHERE rolname = current_user),
                             false)) AS allowed
        FROM pg_stat_activity a JOIN pg_roles r ON r.oid = a.usesysid
        WHERE a.application_name = $1
          AND a.pid <> pg_backend_pid()
          AND a.datname = current_database()) AS sessions";

/// Who holds a lease, and until when by the server's clock.
const HOLDER: &str = "SELECT holder, expires_at,
        (extract(epoch FROM clock_timestamp()) * 1000)::bigint AS now
    FROM leases WHERE name = $1";

/// Releases a lease by the server's clock.
const RELEASE_BY_SERVER_CLOCK: &str = "UPDATE leases
    SET expires_at = (extract(epoch FROM clock_timestamp()) * 1000)::bigint,
        updated_at = (extract(epoch FROM clock_timestamp()) * 1000)::bigint,
        revision = revision + 1
    WHERE name = $1 AND holder = $2 AND fencing = $3";

/// The lease that one Hub at a time holds on a database.
pub const HUB_LEASE: &str = "hub";

/// The row that says a database was left (C61(2)): a lease of its own
/// name that never runs out, written by the copy back to SQLite before it
/// puts its SQLite database in place (C62(1)). No one takes it: the Hub and
/// every command refuse a database that has it, and a copy into the schema
/// refuses a lease row other than `hub` (only the schema's removal takes
/// it away).
pub const LEFT_MARK: &str = "database-left";

/// Writes the mark, once (kind R): `$1` the row's id, `$2` the name, `$3`
/// what it says. An existing mark is kept.
pub(crate) const MARK_LEFT: &str = "INSERT INTO leases (id, created_at, updated_at, revision,
        name, holder, fencing, expires_at)
    SELECT $1, t, t, 1, $2, $3, 0, 9223372036854775807
    FROM (SELECT (extract(epoch FROM clock_timestamp()) * 1000)::bigint AS t) AS now
    ON CONFLICT (name) DO NOTHING";

/// What comes before the copy's id in the mark's text.
const MARK_COPY: &str = " [copy ";
/// What stands between the copy's id and the digest, and before the
/// digest in a mark of the build that named a copy by its digest alone.
const MARK_SHA256: &str = "sqlite_sha256 ";

/// What a database's mark says (C61(2), C63(1), C64(1)): the words a
/// refusal prints, and the copy that wrote it, named by a random id of
/// that copy and by the SHA-256 of the SQLite file it made, the same two
/// as in its pending marker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LeftMark {
    /// Which installation went where and when, for the operator.
    pub said: String,
    /// The id of the copy, 32 hex digits. `None` for a mark of a build
    /// that wrote no id: it is no copy's mark.
    pub copy: Option<String>,
    /// The digest of the copy's file, in hex. `None` for a mark of a build
    /// that named no copy.
    pub sha256: Option<String>,
}

impl LeftMark {
    /// The mark's text as it is stored.
    fn stored(said: &str, copy: &str, sha256: &str) -> String {
        format!("{said}{MARK_COPY}{copy} {MARK_SHA256}{sha256}]")
    }

    /// Reads a stored text: the id and the digest at its end, or the
    /// digest alone as the build before the id wrote it, or neither as the
    /// first marks were.
    fn read(stored: &str) -> LeftMark {
        let inner = stored.strip_suffix(']');
        let both = inner
            .and_then(|text| text.rsplit_once(MARK_COPY))
            .and_then(|(said, named)| {
                let (copy, sha256) = named.split_once(' ')?;
                let sha256 = sha256.strip_prefix(MARK_SHA256)?;
                (is_hex(copy, 32) && is_hex(sha256, 64)).then_some((said, copy, sha256))
            });
        if let Some((said, copy, sha256)) = both {
            return LeftMark {
                said: said.to_owned(),
                copy: Some(copy.to_owned()),
                sha256: Some(sha256.to_owned()),
            };
        }
        let digest_only = inner
            .and_then(|text| text.rsplit_once(" ["))
            .and_then(|(said, named)| Some((said, named.strip_prefix(MARK_SHA256)?)))
            .filter(|(_, sha256)| is_hex(sha256, 64));
        match digest_only {
            Some((said, sha256)) => LeftMark {
                said: said.to_owned(),
                copy: None,
                sha256: Some(sha256.to_owned()),
            },
            None => LeftMark {
                said: stored.to_owned(),
                copy: None,
                sha256: None,
            },
        }
    }

    /// Whether the copy with the id `copy`, whose file has the digest
    /// `sha256`, wrote this mark (C63(2), C64(1)): both are the mark's. A
    /// mark without an id is no copy's, and so is every mark for a marker
    /// without one.
    pub fn names(&self, copy: &str, sha256: &str) -> bool {
        self.copy.as_deref() == Some(copy) && self.sha256.as_deref() == Some(sha256)
    }

    /// What the mark says, with the copy it names, for a refusal.
    pub fn described(&self) -> String {
        match (&self.copy, &self.sha256) {
            (Some(copy), Some(sha256)) => format!(
                "{} (that copy has the id {copy}, and its SQLite file the SHA-256 {sha256})",
                self.said
            ),
            (_, Some(sha256)) => format!(
                "{} (the mark names no copy's id; the SQLite file of its copy has the SHA-256 \
                 {sha256})",
                self.said
            ),
            _ => format!("{} (the mark names no copy)", self.said),
        }
    }
}

/// A new id for a copy back: 32 digits of lower-case hex, random (C64(1)).
pub fn new_copy_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

/// Whether `text` is `len` digits of lower-case hex.
fn is_hex(text: &str, len: usize) -> bool {
    text.len() == len
        && text
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// Makes the row of a member's lease if it has none (kind C): `$1` the
/// row's id, `$2` the name. Such a row has no holder and has run out.
pub(crate) const PLACE_LEASE: &str = "INSERT INTO leases (id, created_at, updated_at, revision,
        name, holder, fencing, expires_at)
    SELECT $1, t, t, 1, $2, '', 0, 0
    FROM (SELECT (extract(epoch FROM clock_timestamp()) * 1000)::bigint AS t) AS now
    ON CONFLICT (name) DO NOTHING";

/// Locks a lease's row and reads it with the server's time: whether it
/// has run out, and whether its holder is a member that is not ended.
const LOCK_LEASE: &str = "SELECT l.holder, l.fencing,
        l.expires_at > (extract(epoch FROM clock_timestamp()) * 1000)::bigint AS valid,
        EXISTS (SELECT 1 FROM nodes n WHERE n.id = l.holder AND n.ended_at IS NULL) AS member
    FROM leases l WHERE l.name = $1
    FOR UPDATE OF l";

/// Whether `$1` is a member that is not ended. The row is not locked
/// (C113(2)): every ending of a member takes the member's lock first and
/// its row after, and a lock on the row here would be the reverse order.
/// What keeps the member from being ended before the lease is its own is
/// the member's lock, shared: taken before this read for another node,
/// and by the check at the commit for the handle's own member.
const LIVE_MEMBER: &str = "SELECT 1 AS member FROM nodes
    WHERE id = $1 AND ended_at IS NULL";

/// Whether `$1` is a member that may take a lease: one that is `joining`
/// or `active`, not one that drains (piece 5.2e1). Not locked, as
/// [`LIVE_MEMBER`] is not.
const ACTIVE_MEMBER: &str = "SELECT 1 AS member FROM nodes
    WHERE id = $1 AND ended_at IS NULL AND state IN ('joining', 'active')";

/// Renews a lease its holder has (`$1` its name, `$2` the holder, `$3` the
/// time to live in ms), when it has not run out and the holder is a
/// member that is `active` or `joining`, not one that drains. It takes no lease that is free.
pub(crate) const RENEW_LEASE: &str = "UPDATE leases SET expires_at = now.t + $3,
        updated_at = now.t,
        revision = revision + 1
    FROM (SELECT (extract(epoch FROM clock_timestamp()) * 1000)::bigint AS t) AS now
    WHERE name = $1 AND holder = $2 AND expires_at > now.t
      AND EXISTS (SELECT 1 FROM nodes n WHERE n.id = $2 AND n.ended_at IS NULL
                    AND n.state IN ('active', 'joining'))
    RETURNING fencing";

/// Gives up the lease `$1` when `$2` holds it, whatever its number
/// (piece 5.2e1): it has run out now, by the server's clock.
pub(crate) const DROP_LEASE_OF: &str = "UPDATE leases
    SET expires_at = now.t,
        updated_at = now.t,
        revision = revision + 1
    FROM (SELECT (extract(epoch FROM clock_timestamp()) * 1000)::bigint AS t) AS now
    WHERE name = $1 AND holder = $2
      AND expires_at > now.t";

/// Gives a lease to the holder `$2` for `$3` ms by the server's clock,
/// with the fencing number `$4` (`$1` its name).
pub(crate) const GIVE_LEASE: &str = "UPDATE leases SET holder = $2, fencing = $4,
        expires_at = now.t + $3,
        updated_at = now.t,
        revision = revision + 1
    FROM (SELECT (extract(epoch FROM clock_timestamp()) * 1000)::bigint AS t) AS now
    WHERE name = $1";

/// The statement of `drop_lease` (kind R): the lease has run out now, by
/// the server's clock. The row stays, so that the fencing number keeps
/// rising.
pub(crate) const DROP_LEASE: &str = "UPDATE leases
    SET expires_at = now.t,
        updated_at = now.t,
        revision = revision + 1
    FROM (SELECT (extract(epoch FROM clock_timestamp()) * 1000)::bigint AS t) AS now
    WHERE name = $1 AND holder = $2 AND fencing = $3
      AND expires_at > now.t";

/// Whether the schema has `nodes`: one whose migrations have not reached
/// the members has none, and no member.
const HAS_NODES: &str = "SELECT to_regclass('nodes') IS NOT NULL";

/// The members that are not ended.
const LIVE_MEMBERS: &str = "SELECT id, name FROM nodes
    WHERE ended_at IS NULL ORDER BY created_at, id";

/// The members ended as `silent` whose last heartbeat is younger than
/// `$1` ms by the server's clock, and how long each still keeps a command
/// out (C106).
pub(crate) const SILENT_WAITS: &str = "SELECT name,
        COALESCE(last_beat_at, ended_at) + $1 - now.t AS left_ms
    FROM nodes,
        (SELECT (extract(epoch FROM clock_timestamp()) * 1000)::bigint AS t) AS now
    WHERE ended_why = 'silent'
      AND COALESCE(last_beat_at, ended_at) + $1 > now.t
    ORDER BY name, id";

/// The members that were stopped while something of them ran, and are
/// not cleaned (C111).
const STOPPED_RUNNING: &str = "SELECT n.*, NULL::bigint AS beat_at, NULL::text AS published
    FROM nodes n
    WHERE n.state = 'left' AND n.ended_why = 'stopped_running' AND n.cleaned_at IS NULL
    ORDER BY n.created_at, n.id";

/// The runs that the member `$1` left going. A run that waits is not
/// left running (C124(5)).
const RUNS_LEFT: &str = "SELECT id FROM runs
    WHERE node_id = $1 AND state = 'running' ORDER BY id";

/// Whether the schema has `leases`: one made before it has none, and no
/// mark.
const HAS_LEASES: &str = "SELECT to_regclass('leases') IS NOT NULL";

/// What the mark says, if there is one.
const LEFT: &str = "SELECT holder FROM leases WHERE name = $1";

impl LeaseRepo for PgStore {
    async fn acquire_lease(
        &self,
        name: &str,
        holder: &str,
        ttl: Millis,
        now: Millis,
    ) -> StoreResult<Option<Lease>> {
        let expires_at = now.saturating_add(ttl);
        with_retry!(self, "acquire_lease", |tx| {
            let fencing = tx
                .optional(
                    sql(ACQUIRE_LEASE)
                        // Any unique text serves as the row's id; a lease
                        // is found by name.
                        .bind(EventId::new().to_string())
                        .bind(now)
                        .bind(name)
                        .bind(holder)
                        .bind(expires_at),
                    |row| get::<i64, _>(row, "fencing"),
                )
                .await?;
            Ok(End::Commit(fencing.map(|fencing| Lease {
                name: name.to_owned(),
                holder: holder.to_owned(),
                fencing,
                expires_at,
            })))
        })
    }

    async fn release_lease(&self, name: &str, holder: &str, now: Millis) -> StoreResult<()> {
        with_retry!(self, "release_lease", |tx| {
            tx.execute(sql(RELEASE_LEASE).bind(now).bind(name).bind(holder))
                .await?;
            Ok(End::Commit(()))
        })
    }

    async fn hold_lease(&self, name: &str, node: &NodeId, ttl: Duration) -> StoreResult<Leased> {
        if RESERVED_LEASES.contains(&name) {
            return Err(StoreError::Invalid(
                "this lease is not a member's to hold: it belongs to commands",
            ));
        }
        crate::repo::check_name(name)?;
        crate::repo::check_name(node.as_str())?;
        let ttl = super::members::ms(ttl);
        with_retry!(self, "hold_lease", |tx| {
            tx.guard_row(sql(PLACE_LEASE).bind(EventId::new().to_string()).bind(name))
                .await?;
            let (holder, fencing, valid, holder_lives) = tx
                .one(sql(LOCK_LEASE).bind(name), |row| {
                    Ok((
                        get::<String, _>(row, "holder")?,
                        get::<i64, _>(row, "fencing")?,
                        get::<bool, _>(row, "valid")?,
                        get::<bool, _>(row, "member")?,
                    ))
                })
                .await?;
            // The member's lock is taken here, shared, after the lease's
            // row as a writer "under" a lease takes them, and held to the
            // end: a drain that commits between the read of the member's
            // state and this commit waits for it, and is read by the
            // next take (piece 5.2e1).
            tx.lock_member_shared(node.as_str()).await?;
            if tx
                .optional(sql(ACTIVE_MEMBER).bind(node.as_str()), |_| Ok(()))
                .await?
                .is_none()
            {
                return Ok(End::Rollback(Leased::NotAMember));
            }
            // A renewal keeps the number; a new holder gets the next. A
            // lease that ran out, or whose holder is ended, is free.
            let fencing = if holder == node.as_str() {
                fencing
            } else if valid && holder_lives {
                return Ok(End::Rollback(Leased::Other(NodeId(holder))));
            } else {
                fencing.saturating_add(1)
            };
            tx.execute(
                sql(GIVE_LEASE)
                    .bind(name)
                    .bind(node.as_str())
                    .bind(ttl)
                    .bind(fencing),
            )
            .await?;
            Ok(End::Commit(Leased::Held(LeaseHeld {
                name: name.to_owned(),
                holder: node.clone(),
                fencing,
            })))
        })
    }

    async fn renew_lease(
        &self,
        name: &str,
        node: &NodeId,
        ttl: Duration,
    ) -> StoreResult<Option<LeaseHeld>> {
        crate::repo::check_name(name)?;
        crate::repo::check_name(node.as_str())?;
        let ttl = super::members::ms(ttl);
        with_retry!(self, "renew_lease", |tx| {
            // The state is read under the member's lock, shared.
            tx.lock_member_shared(node.as_str()).await?;
            let fencing = tx
                .optional(
                    sql(RENEW_LEASE).bind(name).bind(node.as_str()).bind(ttl),
                    |row| get::<i64, _>(row, "fencing"),
                )
                .await?;
            Ok(End::Commit(fencing.map(|fencing| LeaseHeld {
                name: name.to_owned(),
                holder: node.clone(),
                fencing,
            })))
        })
    }

    async fn drop_lease_of(&self, name: &str, node: &NodeId) -> StoreResult<bool> {
        with_retry!(self, "drop_lease_of", |tx| {
            let dropped = tx
                .execute(sql(DROP_LEASE_OF).bind(name).bind(node.as_str()))
                .await?;
            Ok(End::Commit(dropped > 0))
        })
    }

    async fn drop_lease(&self, held: &LeaseHeld) -> StoreResult<()> {
        with_retry!(self, "drop_lease", |tx| {
            tx.execute(
                sql(DROP_LEASE)
                    .bind(held.name.as_str())
                    .bind(held.holder.as_str())
                    .bind(held.fencing),
            )
            .await?;
            Ok(End::Commit(()))
        })
    }
}

/// The read that ends every writing transaction while the `hub` lease is
/// held (C57(1)): the lease row, locked for sharing, if it still names
/// this holder and fencing number and runs out later than the server's
/// own clock plus a margin: `$1` the name, `$2` the holder, `$3` the
/// fencing number, `$4` the margin in ms. The `COMMIT` follows it with
/// nothing between. A take or a renewal updates that row, so it waits
/// until such a transaction has ended; every transaction that reads the
/// row after a take finds the new holder and sends no `COMMIT`.
pub(crate) const LEASE_CHECK: &str = "SELECT 1 AS held FROM leases
    WHERE name = $1 AND holder = $2 AND fencing = $3
      AND expires_at > (extract(epoch FROM clock_timestamp()) * 1000)::bigint + $4
    FOR SHARE";

/// The turn a writing transaction takes before [`LEASE_CHECK`]: the lease
/// gate's advisory lock, shared (`$1` its key, [`gate_key`]). Shared
/// holders do not wait for one another; a take or a renewal takes the same
/// lock alone ([`GATE_ALONE`]) and so waits until every transaction that
/// holds it has ended.
///
/// Why a lock beside the row's: a row lock held for sharing lets a new
/// sharer in at once even while an update of the row waits, so under a
/// steady stream of writes a renewal could wait without end. The lock
/// manager's queue is fair: a request that comes after a waiting take or
/// renewal waits behind it, so the renewal waits for no more than the
/// transactions already past this step, each of which has only its
/// [`LEASE_CHECK`] and its `COMMIT` left (C57(1)).
pub(crate) const GATE_SHARED: &str = "SELECT pg_advisory_xact_lock_shared($1)";

/// How long a writer that holds the gate may be idle in its transaction
/// before the server ends it (C58(1)): sent before [`GATE_SHARED`], well
/// inside the `lock_timeout` a take or a renewal waits for the gate.
pub(crate) const STALLED_WRITER: &str = "SET LOCAL idle_in_transaction_session_timeout = '2s'";

/// The lease gate's advisory lock, alone, at the start of the transaction
/// of a take, a renewal or a release (`$1` its key).
const GATE_ALONE: &str = "SELECT pg_advisory_xact_lock($1)";

/// The key of the lease gate's advisory lock: one per schema, as the
/// lease row is.
pub(crate) fn gate_key(schema: &str) -> i64 {
    super::tx::advisory_key(schema, "lease", HUB_LEASE)
}

/// The read that ends every writing transaction of a handle "as" a member
/// (C81): the member's row, locked for sharing, while the member is not
/// ended (`$1` its id). Whoever ends a member changes that row, and so
/// waits until every such transaction has ended; every transaction that
/// reads the row afterwards finds it ended and sends no `COMMIT`. No time
/// is compared: a member stops being one only by a recorded act.
pub const MEMBER_CHECK: &str = "SELECT 1 AS member FROM nodes
    WHERE id = $1 AND state IN ('joining', 'active', 'draining')
    FOR SHARE";

/// The turn a member's writing transaction takes before [`MEMBER_CHECK`]:
/// the member's own advisory lock, shared (`$1` its key, [`member_key`]).
/// A change of the member's state takes the same lock alone
/// ([`MEMBER_GATE_ALONE`]). It is the lease gate of 5.1 with one key per
/// member (C82): the lock manager's fair queue keeps a stream of writers
/// from holding up the change for ever.
pub const MEMBER_GATE_SHARED: &str = "SELECT pg_advisory_xact_lock_shared($1)";

/// The member's advisory lock, alone: taken by whoever changes the
/// member's state, before it touches the member's rows (`$1` its key).
pub const MEMBER_GATE_ALONE: &str = "SELECT pg_advisory_xact_lock($1)";

/// The read that ends, before the member's own check, every writing
/// transaction of a handle "under" a lease (C5): the lease's row, locked
/// for sharing, while it has this name (`$1`), this holder (`$2`) and this
/// fencing number (`$3`), runs out later than the server's clock says now,
/// and its holder is a member that is not ended.
pub const NAMED_LEASE_CHECK: &str = "SELECT 1 AS held FROM leases
    WHERE name = $1 AND holder = $2 AND fencing = $3
      AND expires_at > (extract(epoch FROM clock_timestamp()) * 1000)::bigint
      AND EXISTS (SELECT 1 FROM nodes WHERE nodes.id = leases.holder
                    AND nodes.ended_at IS NULL)
    FOR SHARE OF leases";

/// The key of a member's advisory lock: one per member and schema.
pub(crate) fn member_key(schema: &str, id: &str) -> i64 {
    super::tx::advisory_key(schema, "member", id)
}

/// What the server answered to the check that ends a writing transaction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Checked {
    /// The `hub` lease, in this holder's hands.
    Lease,
    /// The member, not ended.
    Member,
}

/// Reads, on `conn`, inside the transaction that is about to commit, what
/// the handle's fence asks the server for: the `hub` lease's row as
/// [`LEASE_CHECK`] does, or the member's row as [`MEMBER_CHECK`] does.
/// `Ok(None)` when the handle has no fence on the server (no lease is
/// held and it is not "as" a member); `Ok(Some(false))` when the server
/// no longer has this holder's lease, or has it for less than the margin,
/// or the member is ended: the transaction must be rolled back.
pub(crate) async fn read_lease_for_commit(
    fence: &Fence,
    conn: &mut PgConnection,
) -> Result<Option<bool>, sqlx::Error> {
    Ok(check_for_commit(fence, conn)
        .await?
        .map(|checked| checked.is_some()))
}

/// As [`read_lease_for_commit`], saying which check passed.
pub(crate) async fn check_for_commit(
    fence: &Fence,
    conn: &mut PgConnection,
) -> Result<Option<Option<Checked>>, sqlx::Error> {
    if let Some((id, key)) = fence.member() {
        // As below: a client that stalls from here on holds the member's
        // lock and row for no more than this (C58(1), C82).
        sql(STALLED_WRITER).execute(&mut *conn).await?;
        sql(MEMBER_GATE_SHARED)
            .bind(key)
            .execute(&mut *conn)
            .await?;
        let row = sql(MEMBER_CHECK).bind(id).fetch_optional(conn).await?;
        if row.is_none() {
            // Ended is for ever (C96): the handle sends nothing more.
            fence.shut();
        }
        return Ok(Some(row.map(|_| Checked::Member)));
    }
    let Some((holder, fencing, margin, key)) = fence.server_check() else {
        return Ok(None);
    };
    // A client that stalls from here on holds the gate, and the row, for
    // no more than this (C58(1)): the server ends a session idle in its
    // transaction past it, and a take or a renewal waits no longer.
    sql(STALLED_WRITER).execute(&mut *conn).await?;
    sql(GATE_SHARED).bind(key).execute(&mut *conn).await?;
    let row = sql(LEASE_CHECK)
        .bind(HUB_LEASE)
        .bind(holder)
        .bind(fencing)
        .bind(margin)
        .fetch_optional(conn)
        .await?;
    Ok(Some(row.map(|_| Checked::Lease)))
}

/// Reads a named lease's row as [`NAMED_LEASE_CHECK`] does: whether
/// `lease` is held now.
pub(crate) async fn read_named_lease(
    lease: &LeaseHeld,
    conn: &mut PgConnection,
) -> Result<bool, sqlx::Error> {
    let row = sql(NAMED_LEASE_CHECK)
        .bind(lease.name.as_str())
        .bind(lease.holder.as_str())
        .bind(lease.fencing)
        .fetch_optional(conn)
        .await?;
    Ok(row.is_some())
}

/// The answer of a writing transaction that [`LEASE_CHECK`] stopped.
pub(crate) fn not_held_on_the_server() -> StoreError {
    StoreError::Unavailable(format!(
        "the server no longer gives this process the `{HUB_LEASE}` lease, or gives it for too \
         short a time: nothing was committed"
    ))
}

/// The answer of a writing transaction that [`MEMBER_CHECK`] stopped.
pub(crate) fn member_ended_on_the_server() -> StoreError {
    StoreError::Unavailable(
        "the member this handle writes as is ended: nothing was committed".to_owned(),
    )
}

/// The answer of a writing transaction that [`NAMED_LEASE_CHECK`] stopped.
pub(crate) fn named_lease_lost(name: &str) -> StoreError {
    StoreError::Unavailable(format!(
        "the lease `{name}` is no longer held by this member: nothing was committed"
    ))
}

/// What keeps a handle's writes from being sent without what it writes
/// under (C56, C57, C81, C96). It has two forms.
///
/// The form of 5.1, for a handle that is not "as" a member: until the
/// `hub` lease is taken it lets everything through; then it lets writes
/// through until the local deadline, which a renewal moves on, and none
/// once the lease was released or found in another holder's hands. It
/// also names the lease that [`LEASE_CHECK`] asks the server for. Once a
/// member is held on the store, this form refuses every writing
/// transaction but the joining ones (C108).
///
/// The form of a handle "as" a member: it names the member that
/// [`MEMBER_CHECK`] asks the server for, and lets writes through until
/// the local deadline, which only a heartbeat of the member's hold moves
/// on; a handle from `as_member` has no local deadline. Once the member
/// is found ended, or its hold is dropped, it lets nothing through, for
/// ever.
///
/// A fence belongs to a handle: clones of a handle share it, two handles
/// do not.
#[derive(Default)]
pub(crate) struct Fence {
    held: AtomicBool,
    /// On the lease's clock, in ms; 0 once the lease or the member is
    /// gone.
    deadline: AtomicU64,
    /// The holder, fencing number and margin [`LEASE_CHECK`] asks for,
    /// and the key of the lease gate ([`GATE_SHARED`]).
    lease: std::sync::Mutex<Option<(String, i64, Millis, i64)>>,
    /// The member this handle writes as, and the key of its lock.
    member: Option<(String, i64)>,
    /// Set on a store's base fence once a member is held on the store.
    member_held: AtomicBool,
}

fn millis(at: Duration) -> u64 {
    u64::try_from(at.as_millis()).unwrap_or(u64::MAX)
}

/// The one method whose transaction a store's base handle still sends
/// once the store holds a member (C108): the joining one.
pub(crate) const JOINING: &str = "join_member";

impl Fence {
    /// The fence of a handle "as" the member `id`, whose writes are sent
    /// until `deadline` on the lease's clock; `None` for no local
    /// deadline.
    pub(crate) fn of_member(id: &str, key: i64, deadline: Option<Duration>) -> Fence {
        Fence {
            held: AtomicBool::new(true),
            deadline: AtomicU64::new(deadline.map_or(u64::MAX, |at| millis(at).max(1))),
            lease: std::sync::Mutex::new(None),
            member: Some((id.to_owned(), key)),
            member_held: AtomicBool::new(false),
        }
    }

    /// `Unavailable` once no write of `method` may be sent. `now` is the
    /// time on the lease's clock, in ms.
    pub(crate) fn check_at(&self, method: &str, now: u64) -> StoreResult<()> {
        if let Some((id, _)) = &self.member {
            let deadline = self.deadline.load(Ordering::SeqCst);
            if now < deadline {
                return Ok(());
            }
            return Err(StoreError::Unavailable(if deadline == 0 {
                format!(
                    "the member `{id}` is ended, or its hold was given up: no write is sent \
                     through its handle"
                )
            } else {
                format!(
                    "no heartbeat of the member `{id}` succeeded in time: no write is sent \
                     until one does"
                )
            }));
        }
        if self.member_held.load(Ordering::SeqCst) && method != JOINING {
            tracing::warn!(
                method,
                "a write was refused: this process holds a member, and the store's own handle \
                 writes nothing but a join. The caller must use the member's handle"
            );
            return Err(StoreError::Unavailable(
                "this process holds a member: no write is sent through the store's own handle, \
                 only through the member's"
                    .to_owned(),
            ));
        }
        if !self.held.load(Ordering::SeqCst) {
            return Ok(());
        }
        let deadline = self.deadline.load(Ordering::SeqCst);
        if now < deadline {
            return Ok(());
        }
        Err(StoreError::Unavailable(if deadline == 0 {
            format!("this process no longer holds the `{HUB_LEASE}` lease: no write is sent")
        } else {
            format!("the `{HUB_LEASE}` lease was not renewed in time: no write is sent until it is")
        }))
    }

    /// `Unavailable` once no write may be sent, by the lease's clock as
    /// it is: for the callers that have no store at hand.
    pub(crate) fn check(&self) -> StoreResult<()> {
        self.check_at("", millis(lease_clock()))
    }

    /// The holder, fencing number and margin the server is asked for at
    /// the end of a writing transaction; `None` while no lease was taken
    /// (a store that holds none, or the migrations of a new schema, which
    /// run before the lease can exist), and for a handle "as" a member.
    pub(crate) fn server_check(&self) -> Option<(String, i64, Millis, i64)> {
        if self.member.is_some() || !self.held.load(Ordering::SeqCst) {
            return None;
        }
        self.lease
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// The member this handle writes as, and the key of its lock.
    pub(crate) fn member(&self) -> Option<(&str, i64)> {
        self.member.as_ref().map(|(id, key)| (id.as_str(), *key))
    }

    fn open_until(&self, deadline: Duration, holder: &str, fencing: i64, margin: Millis, key: i64) {
        *self
            .lease
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) =
            Some((holder.to_owned(), fencing, margin, key));
        self.deadline
            .store(millis(deadline).max(1), Ordering::SeqCst);
        self.held.store(true, Ordering::SeqCst);
    }

    /// Moves a member's local deadline on: called by the member's hold
    /// alone, for a heartbeat that succeeded. A fence that was shut stays
    /// shut.
    pub(crate) fn member_beat_until(&self, deadline: u64) {
        let _ = self
            .deadline
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |now| {
                (now != 0).then_some(deadline.max(1))
            });
    }

    /// From now on the base handle writes nothing but a join (C108).
    pub(crate) fn member_is_held(&self) {
        self.member_held.store(true, Ordering::SeqCst);
    }

    pub(crate) fn shut(&self) {
        self.held.store(true, Ordering::SeqCst);
        self.deadline.store(0, Ordering::SeqCst);
    }
}

/// The `hub` lease, held on a connection of its own, timed by the
/// database's clock (C44, C56). Renew it well within its time to live.
/// While it is held, the store sends writes only until the local
/// deadline: [`LeaseTiming::writes_for`] after the last renewal that
/// succeeded was sent.
pub struct HubLease {
    conn: Option<PgConnection>,
    store: PgStore,
    holder: String,
    timing: LeaseTiming,
    rule: MembersRule,
    /// What the members that were stopped while something of them ran
    /// left running, as the take found it (C111).
    left_running: Vec<LeftRunning>,
    lease: Lease,
    /// When the last take or renewal that succeeded was sent, on the
    /// lease's clock.
    renewed_at: Duration,
}

/// How a command that takes the `hub` lease treats the members of a
/// cluster (C106).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MembersRule {
    /// A member whose heartbeat is older, by the server's clock, is ended
    /// as `silent` by the take; one with a younger heartbeat keeps the
    /// command out.
    pub node_timeout: Duration,
    /// How long after its last heartbeat a member ended as `silent` still
    /// keeps the command out: until then that node may serve sessions and
    /// run jobs.
    pub members_wait: Duration,
}

impl Default for MembersRule {
    /// The node timeout a cluster has by default, and the wait that goes
    /// with the default grace of a run.
    fn default() -> MembersRule {
        MembersRule {
            node_timeout: Duration::from_secs(30),
            members_wait: Duration::from_secs(340),
        }
    }
}

/// What a take of the `hub` lease answered.
struct Taken {
    row: PgRow,
    /// The members stopped while something ran, each with its unfinished
    /// runs.
    left: Vec<(PgRow, Vec<String>)>,
}

fn held_from(row: &PgRow) -> StoreResult<(i64, Millis)> {
    Ok((get(row, "fencing")?, get(row, "expires_at")?))
}

fn ttl_ms(timing: &LeaseTiming) -> Millis {
    i64::try_from(timing.ttl.as_millis()).unwrap_or(i64::MAX)
}

/// The identity a holder's text carries, in brackets at its end.
fn identity_of(holder: &str) -> Option<&str> {
    holder
        .strip_suffix(']')
        .and_then(|rest| rest.rsplit_once(" ["))
        .map(|(_, identity)| identity)
        .filter(|identity| !identity.is_empty())
}

impl PgStore {
    /// Takes the `hub` lease for `holder` by the database's clock, on a
    /// connection of its own, once it is free or has run out.
    /// [`StoreError::HeldElsewhere`] while another holder's lease is
    /// valid. The lease names `holder` and this store's identity (C56).
    /// From now on the store sends writes only while the lease is renewed.
    ///
    /// Among the members of a cluster the take is a command's (C106): it
    /// is refused, with [`StoreError::HeldElsewhere`] too, by the rule of
    /// [`MembersRule::default`]. See [`PgStore::hold_hub_among`].
    pub async fn hold_hub(&self, holder: &str, timing: LeaseTiming) -> StoreResult<HubLease> {
        self.hold_hub_among(holder, timing, MembersRule::default())
            .await
    }

    /// As [`PgStore::hold_hub`], with the rule for the members given
    /// (C106, C111). In the transaction of the take, which holds the
    /// schema's lock alone as a join does: a member that is not ended and
    /// whose heartbeat is older than `rule.node_timeout` is ended as
    /// `silent`, and that is kept whatever follows. The take is refused
    /// with [`StoreError::HeldElsewhere`], naming the nodes, while a
    /// member is not ended, and, with the time left, while a member ended
    /// as `silent` has a last heartbeat younger than `rule.members_wait`.
    /// A member that left does not hold the take up;
    /// [`HubLease::left_running`] names what such a member left running.
    /// A schema without the members' tables has no member.
    pub async fn hold_hub_among(
        &self,
        holder: &str,
        timing: LeaseTiming,
        rule: MembersRule,
    ) -> StoreResult<HubLease> {
        let holder = format!("{holder} [{}]", self.inner.identity);
        let mut lease = HubLease {
            conn: None,
            store: self.base(),
            holder: holder.clone(),
            timing,
            rule,
            left_running: Vec::new(),
            lease: Lease {
                name: HUB_LEASE.to_owned(),
                holder,
                fencing: 0,
                expires_at: 0,
            },
            renewed_at: Duration::ZERO,
        };
        lease.take().await?;
        Ok(lease)
    }

    /// Marks the database as left by its installation (C61(2), C62(1)), in
    /// a transaction the `hub` lease fences. `said` is what a refusal
    /// prints; `copy` is the random id of the copy back, 32 hex digits,
    /// and `sha256` the digest of the SQLite file it made: together they
    /// name that copy (C63(1), C64(1)). A mark that is there already is
    /// kept, whoever wrote it. Answers the mark the database has now: the
    /// caller's own only when it names both.
    pub async fn mark_left(&self, said: &str, copy: &str, sha256: &str) -> StoreResult<LeftMark> {
        if !is_hex(copy, 32) {
            return Err(StoreError::Invalid(
                "the id that names a copy back is not 32 digits of lower-case hex",
            ));
        }
        if !is_hex(sha256, 64) {
            return Err(StoreError::Invalid(
                "the digest that names a copy back is not a SHA-256 in lower-case hex",
            ));
        }
        let stored = LeftMark::stored(said, copy, sha256);
        let now = with_retry!(self, "mark_left", |tx| {
            tx.execute(
                sql(MARK_LEFT)
                    .bind(EventId::new().to_string())
                    .bind(LEFT_MARK)
                    .bind(stored.as_str()),
            )
            .await?;
            let now = tx
                .optional(sql(LEFT).bind(LEFT_MARK), |row| {
                    Ok(row.get::<String, _>("holder"))
                })
                .await?;
            Ok(End::Commit(now))
        })?;
        match now {
            Some(stored) => Ok(LeftMark::read(&stored)),
            None => Err(StoreError::Unavailable(
                "the mark that the database was left is not there after it was written".to_owned(),
            )),
        }
    }

    /// What the database's mark says, if it was left (C61(2), C63(1)):
    /// read before anything is written, by the Hub, `backup`,
    /// `rotate-keys`, `check` and `db copy`. `None` for a schema without
    /// `leases`.
    pub async fn left(&self) -> StoreResult<Option<LeftMark>> {
        let mut conn = self.connection().await?;
        let has: bool = sqlx::query_scalar(HAS_LEASES)
            .fetch_one(&mut *conn)
            .await
            .map_err(map_error)?;
        if !has {
            return Ok(None);
        }
        let row = sql(LEFT)
            .bind(LEFT_MARK)
            .fetch_optional(&mut *conn)
            .await
            .map_err(map_error)?;
        Ok(row.map(|row| LeftMark::read(row.get("holder"))))
    }

    /// The holder of the `hub` lease while it is valid by the server's
    /// clock; `None` when no one holds it, or its holder's lease ran out
    /// (C59(4)). Only reads: no holder is displaced.
    pub async fn hub_holder(&self) -> StoreResult<Option<String>> {
        let mut conn = self.connection().await?;
        let row = sql(HOLDER)
            .bind(HUB_LEASE)
            .fetch_optional(&mut *conn)
            .await
            .map_err(map_error)?;
        Ok(row.and_then(|row| {
            let holder: String = row.get("holder");
            let until: i64 = row.get("expires_at");
            let now: i64 = row.get("now");
            (until > now).then_some(holder)
        }))
    }

    /// This store's identity (C56).
    pub fn identity(&self) -> &str {
        &self.inner.identity
    }

    /// The lease's own connection, with the check every connection of
    /// the pools gets (C46): its `search_path` gives the schema alone.
    pub(crate) async fn lease_connection(&self) -> StoreResult<PgConnection> {
        let timeout = self.inner.connect_timeout;
        let late = || {
            StoreError::Unavailable(format!(
                "no connection to the database within {} s",
                timeout.as_secs()
            ))
        };
        let options = super::for_a_new_connection(&self.inner.options);
        let mut conn = tokio::time::timeout(timeout, PgConnection::connect_with(&options))
            .await
            .map_err(|_| late())?
            .map_err(map_error)?;
        let checked = tokio::time::timeout(
            timeout,
            super::check_search_path(&mut conn, &self.inner.schema),
        )
        .await
        .map_err(|_| late())
        .and_then(|checked| checked);
        if let Err(e) = checked {
            let _ = conn.close().await;
            return Err(e);
        }
        Ok(conn)
    }

    /// A session opened as the store opens its own, outside any of the
    /// store's transactions: for the test that the server refuses a write
    /// sent on it (C58(4)).
    #[cfg(feature = "testing")]
    pub async fn session_for_tests(&self) -> StoreResult<PgConnection> {
        self.lease_connection().await
    }

    /// Asks the fence whether a write may be sent (C56).
    pub(crate) fn fence(&self) -> StoreResult<()> {
        self.fence_for("")
    }

    /// Asks the handle's fence whether a write of `method` may be sent
    /// (C56, C96, C108).
    pub(crate) fn fence_for(&self, method: &str) -> StoreResult<()> {
        self.fence.check_at(method, self.clock_ms())
    }
}

impl HubLease {
    /// The lease as last taken or renewed.
    pub fn lease(&self) -> &Lease {
        &self.lease
    }

    /// The members that were stopped while runs of them went on, and are
    /// not cleaned, each with its unfinished runs, as the take found them
    /// (C111): what the command says it leaves running.
    pub fn left_running(&self) -> &[LeftRunning] {
        &self.left_running
    }

    /// When the last take or renewal that succeeded was sent, on
    /// [`lease_clock`].
    pub fn renewed_at(&self) -> Duration {
        self.renewed_at
    }

    /// Whether the lease has a connection now: a renewal that its time
    /// limit cut off leaves none (C56).
    pub fn has_connection(&self) -> bool {
        self.conn.is_some()
    }

    /// Renews the lease, also after it ran out while no one else took it.
    /// [`StoreError::HeldElsewhere`] when another holder has it now; the
    /// store then sends no write any more, and the Hub must leave.
    pub async fn renew(&mut self) -> StoreResult<&Lease> {
        let sent = lease_clock();
        let holder = self.holder.clone();
        let fencing = self.lease.fencing;
        let ttl = ttl_ms(&self.timing);
        let key = gate_key(&self.store.inner.schema);
        let renewed = self
            .on_own_connection(self.timing.answer_within, |conn| {
                let holder = holder.clone();
                Box::pin(async move {
                    let row = alone_at_the_gate(
                        conn,
                        key,
                        sql(RENEW)
                            .bind(HUB_LEASE)
                            .bind(holder.clone())
                            .bind(fencing)
                            .bind(ttl),
                    )
                    .await?;
                    match row {
                        Some(row) => Ok(row),
                        None => Err(lost_by(conn, &holder).await),
                    }
                })
            })
            .await;
        match renewed {
            Ok(row) => {
                let (fencing, expires_at) = held_from(&row)?;
                self.lease.fencing = fencing;
                self.lease.expires_at = expires_at;
                self.opened(sent);
                Ok(&self.lease)
            }
            Err(e @ StoreError::HeldElsewhere(_)) => {
                self.store.fence.shut();
                Err(e)
            }
            Err(e) => Err(e),
        }
    }

    /// Gives the lease up, on a clean stop. The store sends no write from
    /// now on.
    pub async fn release(mut self) -> StoreResult<()> {
        self.store.fence.shut();
        let fencing = self.lease.fencing;
        let holder = self.holder.clone();
        let limit = self.store.client_timeout();
        let key = gate_key(&self.store.inner.schema);
        let done = self
            .on_own_connection(limit, |conn| {
                let holder = holder.clone();
                Box::pin(async move {
                    alone_at_the_gate(
                        conn,
                        key,
                        sql(RELEASE_BY_SERVER_CLOCK)
                            .bind(HUB_LEASE)
                            .bind(holder)
                            .bind(fencing),
                    )
                    .await
                    .map(|_| ())
                })
            })
            .await;
        if let Some(conn) = self.conn.take() {
            let _ = conn.close().await;
        }
        done
    }

    fn opened(&mut self, sent: Duration) {
        self.renewed_at = sent;
        // The server refuses a commit once the lease was renewed, by its
        // own clock, longer than `writes_for` ago: the same bound as the
        // local deadline, counted from when the renewal ran rather than
        // from when it was sent, so the local deadline comes first while
        // the clocks agree (C57(1)).
        let margin = ttl_ms(&self.timing)
            .saturating_sub(i64::try_from(self.timing.writes_for.as_millis()).unwrap_or(i64::MAX))
            .max(0);
        self.store.fence.open_until(
            sent.saturating_add(self.timing.writes_for),
            &self.holder,
            self.lease.fencing,
            margin,
            gate_key(&self.store.inner.schema),
        );
    }

    /// Takes the lease, and ends the sessions of the holder before.
    async fn take(&mut self) -> StoreResult<()> {
        let sent = lease_clock();
        let holder = self.holder.clone();
        let ttl = ttl_ms(&self.timing);
        let limit = self.store.client_timeout();
        let key = gate_key(&self.store.inner.schema);
        let schema = self.store.inner.schema.clone();
        let rule = self.rule;
        let taken = self
            .on_own_connection(limit, |conn| {
                let holder = holder.clone();
                let schema = schema.clone();
                Box::pin(async move {
                    take_among_members(
                        conn,
                        key,
                        &schema,
                        rule,
                        sql(TAKE)
                            .bind(EventId::new().to_string())
                            .bind(HUB_LEASE)
                            .bind(holder)
                            .bind(ttl),
                    )
                    .await
                })
            })
            .await?;
        self.left_running = taken
            .left
            .iter()
            .map(|(member, runs)| {
                Ok(LeftRunning {
                    member: super::members::member_from(member)?,
                    runs: runs
                        .iter()
                        .map(|run| run.parse().map_err(|_| super::corrupt("id")))
                        .collect::<StoreResult<Vec<_>>>()?,
                })
            })
            .collect::<StoreResult<Vec<_>>>()?;
        let row = taken.row;
        let (fencing, expires_at) = held_from(&row)?;
        self.lease.fencing = fencing;
        self.lease.expires_at = expires_at;
        self.opened(sent);
        let previous: Option<String> = get(&row, "previous")?;
        if let Some(before) = previous.as_deref().and_then(identity_of)
            && before != &*self.store.inner.identity
        {
            self.end_sessions_of(before.to_owned(), limit).await;
        }
        Ok(())
    }

    /// Ends the server sessions of the holder before (C56). This is help,
    /// not the guarantee: what keeps the holder before from committing is
    /// [`LEASE_CHECK`] (C57(1)). Each session not ended is logged with its
    /// process id, its state and why: the role may not end it, or it did
    /// not end within 5 s.
    async fn end_sessions_of(&mut self, identity: String, limit: Duration) {
        if !self.store.ends_sessions() {
            return;
        }
        let name = super::application_name(&identity);
        let ended = self
            .on_own_connection(limit, |conn| {
                let name = name.clone();
                Box::pin(async move {
                    let rows = sql(END_SESSIONS).bind(name).fetch_all(conn).await?;
                    rows.iter()
                        .map(|row| {
                            Ok(Session {
                                pid: row.try_get("pid")?,
                                state: row.try_get("state")?,
                                role: row.try_get("role")?,
                                allowed: row.try_get("allowed")?,
                                ended: row.try_get("ended")?,
                            })
                        })
                        .collect::<Result<Vec<_>, sqlx::Error>>()
                })
            })
            .await;
        match ended {
            Ok(sessions) => {
                let ended = sessions.iter().filter(|s| s.ended).count();
                if ended > 0 {
                    tracing::info!(
                        ended,
                        "the sessions of the Hub that held the database before were ended"
                    );
                }
                for session in sessions.iter().filter(|s| !s.ended) {
                    let why = if session.allowed {
                        "it did not end within 5 s"
                    } else {
                        "this role may not end it: it may end only sessions of roles it is a \
                         member of, or with pg_signal_backend"
                    };
                    tracing::warn!(
                        pid = session.pid,
                        state = %session.state,
                        role = %session.role,
                        "a session of the Hub that held the database before was not ended: \
                         {why}. It can commit nothing: every writing transaction reads the \
                         lease before it commits"
                    );
                }
            }
            Err(e) => tracing::warn!(
                "the sessions of the Hub that held the database before were not ended: {e}"
            ),
        }
    }

    /// Runs `work` on the lease's own connection, within `limit`,
    /// connecting again once when the connection is gone. A call that
    /// `limit` cuts off drops the connection (C56).
    async fn on_own_connection<T, F>(&mut self, limit: Duration, work: F) -> StoreResult<T>
    where
        F: Fn(
            &mut PgConnection,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<T, sqlx::Error>> + Send + '_>,
        >,
    {
        for attempt in 0..2 {
            if self.conn.is_none() {
                self.conn = Some(self.store.lease_connection().await?);
            }
            let conn = self.conn.as_mut().expect("the connection was just made");
            match tokio::time::timeout(limit, work(conn)).await {
                Ok(Ok(value)) => return Ok(value),
                Ok(Err(sqlx::Error::Configuration(why))) => {
                    return Err(match why.downcast::<HeldBy>() {
                        Ok(held) => held.into_error(),
                        Err(why) => map_error(sqlx::Error::Configuration(why)),
                    });
                }
                Ok(Err(e)) => {
                    let lost = matches!(super::classify(&e), super::Failure::Connection(_));
                    self.conn = None;
                    if !lost || attempt == 1 {
                        return Err(map_error(e));
                    }
                }
                Err(_) => {
                    self.conn = None;
                    return Err(StoreError::Unavailable(format!(
                        "the database did not answer within {} ms",
                        limit.as_millis()
                    )));
                }
            }
        }
        Err(StoreError::Unavailable(
            "the lease's connection failed twice".to_owned(),
        ))
    }
}

/// Runs `statement` in a transaction of its own that first takes the lease
/// gate alone ([`GATE_ALONE`], `key`): it waits for every writing
/// transaction that holds the gate shared, which has read the lease row
/// and is committing, and every such transaction that comes later waits
/// for it (C57(1)). Answers the row the statement returned, after the
/// `COMMIT`.
async fn alone_at_the_gate<'q>(
    conn: &mut PgConnection,
    key: i64,
    statement: super::Query<'q>,
) -> Result<Option<PgRow>, sqlx::Error> {
    let mut tx = conn.begin_with(super::tx::BEGIN_WRITING).await?;
    sql(GATE_ALONE).bind(key).execute(&mut *tx).await?;
    let row = statement.fetch_optional(&mut *tx).await?;
    tx.commit().await?;
    Ok(row)
}

/// The transaction of a take (C106): the lease gate alone, as
/// [`alone_at_the_gate`] takes it; then the members, as
/// [`PgStore::hold_hub_among`] says; then `take`. The members ended here
/// stay ended also when the take is refused.
async fn take_among_members<'q>(
    conn: &mut PgConnection,
    key: i64,
    schema: &str,
    rule: MembersRule,
    take: super::Query<'q>,
) -> Result<Taken, sqlx::Error> {
    use super::members::{EndAs, Ending, end_on, ms};
    let mut tx = conn.begin_with(super::tx::BEGIN_WRITING).await?;
    sql(GATE_ALONE).bind(key).execute(&mut *tx).await?;
    let has_members: bool = sqlx::query_scalar(HAS_NODES).fetch_one(&mut *tx).await?;
    let mut left = Vec::new();
    if has_members {
        let mut fresh: Vec<String> = Vec::new();
        for row in sql(LIVE_MEMBERS).fetch_all(&mut *tx).await? {
            let id: String = row.try_get("id")?;
            sql(MEMBER_GATE_ALONE)
                .bind(member_key(schema, &id))
                .execute(&mut *tx)
                .await?;
            let ended = end_on(
                &mut tx,
                &id,
                Ending::Stale(ms(rule.node_timeout)),
                EndAs::SILENT,
            )
            .await?;
            if !ended
                && sql(LIVE_MEMBER)
                    .bind(id.as_str())
                    .fetch_optional(&mut *tx)
                    .await?
                    .is_some()
            {
                fresh.push(row.try_get("name")?);
            }
        }
        let waits = sql(SILENT_WAITS)
            .bind(ms(rule.members_wait))
            .fetch_all(&mut *tx)
            .await?
            .iter()
            .map(|row| Ok((row.try_get("name")?, row.try_get("left_ms")?)))
            .collect::<Result<Vec<(String, Millis)>, sqlx::Error>>()?;
        if !fresh.is_empty() || !waits.is_empty() {
            // What was ended stays ended.
            tx.commit().await?;
            return Err(sqlx::Error::Configuration(Box::new(HeldBy::Members {
                fresh,
                waits,
            })));
        }
        for member in sql(STOPPED_RUNNING).fetch_all(&mut *tx).await? {
            let id: String = member.try_get("id")?;
            let runs = sql(RUNS_LEFT)
                .bind(id)
                .fetch_all(&mut *tx)
                .await?
                .iter()
                .map(|row| row.try_get("id"))
                .collect::<Result<Vec<String>, sqlx::Error>>()?;
            left.push((member, runs));
        }
    }
    let row = take.fetch_optional(&mut *tx).await?;
    tx.commit().await?;
    match row {
        Some(row) => Ok(Taken { row, left }),
        None => Err(held_by(conn).await),
    }
}

/// Who holds the lease, as the error that says so.
async fn held_by(conn: &mut PgConnection) -> sqlx::Error {
    match sql(HOLDER).bind(HUB_LEASE).fetch_optional(conn).await {
        Ok(other) => sqlx::Error::Configuration(Box::new(HeldBy::Holder(other.map(|row| {
            let holder: String = row.get("holder");
            let until: i64 = row.get("expires_at");
            let now: i64 = row.get("now");
            (holder, until.saturating_sub(now))
        })))),
        Err(e) => e,
    }
}

/// Why a renewal by `holder` matched no row, as the error that says so.
/// A row that still names `holder` was not taken by another: it ran out,
/// and a node that joined ended it (C113(1)).
async fn lost_by(conn: &mut PgConnection, holder: &str) -> sqlx::Error {
    match held_by(conn).await {
        sqlx::Error::Configuration(why)
            if matches!(why.downcast_ref::<HeldBy>(),
                Some(HeldBy::Holder(Some((named, _)))) if named == holder) =>
        {
            sqlx::Error::Configuration(Box::new(HeldBy::RanOut))
        }
        other => other,
    }
}

/// A session of the holder before, as `END_SESSIONS` answers it.
struct Session {
    pid: i32,
    state: String,
    role: String,
    allowed: bool,
    ended: bool,
}

/// Why the lease was not taken.
#[derive(Debug)]
enum HeldBy {
    /// Another holder has it: its name and how long it still holds it.
    Holder(Option<(String, Millis)>),
    /// The holder's own lease ran out, and a node that joined meanwhile
    /// ended it.
    RanOut,
    /// Members of the cluster keep a command out (C106): the names of
    /// those that are not ended, and of those that went silent with the
    /// ms each still keeps it out.
    Members {
        fresh: Vec<String>,
        waits: Vec<(String, Millis)>,
    },
}

impl std::fmt::Display for HeldBy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the lease is held")
    }
}

impl std::error::Error for HeldBy {}

fn seconds(ms: Millis) -> Millis {
    (ms.max(0) + 999) / 1000
}

fn named(names: &[String]) -> String {
    names
        .iter()
        .map(|name| format!("`{name}`"))
        .collect::<Vec<_>>()
        .join(", ")
}

impl HeldBy {
    fn into_error(self) -> StoreError {
        StoreError::HeldElsewhere(match self {
            HeldBy::Holder(Some((holder, left))) => format!(
                "the `{HUB_LEASE}` lease is held by `{holder}` for {} s more: another Hub uses \
                 this database",
                seconds(left)
            ),
            HeldBy::Holder(None) => format!("the `{HUB_LEASE}` lease is held by another Hub"),
            HeldBy::RanOut => format!(
                "the `{HUB_LEASE}` lease ran out before it was renewed, and a node has joined \
                 this database since: the lease is lost"
            ),
            HeldBy::Members { fresh, waits } => {
                let mut said = Vec::new();
                if !fresh.is_empty() {
                    said.push(format!(
                        "the database is in use by the nodes {}: stop their Hubs first",
                        named(&fresh)
                    ));
                }
                if !waits.is_empty() {
                    let longest = waits.iter().map(|(_, left)| *left).max().unwrap_or(0);
                    let names: Vec<String> = waits.into_iter().map(|(name, _)| name).collect();
                    said.push(format!(
                        "the nodes {} went silent and may still serve sessions and run jobs: \
                         {} s more must pass",
                        named(&names),
                        seconds(longest)
                    ));
                }
                said.join("; ")
            }
        })
    }
}
