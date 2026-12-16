//! The janitor (stage 5, piece 5.2a3): the task that ends the members of
//! a cluster whose heartbeat stopped, and cleans after every ended
//! member.
//!
//! One node at a time holds the lease `janitor`. Every ten seconds its
//! holder makes one pass, in two steps (C94):
//!
//! 1. **Declare.** A member that is not ended, other than this one, whose
//!    heartbeat is older than `cluster.node_timeout` by the database's
//!    clock, is declared `gone` as `silent`, on the condition that its
//!    heartbeat is still the one that was read. Nothing else is written.
//!    The janitor judges only while its own node can work and its own
//!    heartbeats cover the node timeout: they were written one after
//!    the other, no two further apart than two beats, from the node
//!    timeout ago until now, and are six at least (C4, C118(1),
//!    C125(1), [`OwnBeats`]). A slow database makes every heartbeat
//!    late, and a node that was paused has a hole in its heartbeats:
//!    then it judges nobody.
//! 2. **Clean.** Every ended member that is not cleaned yet is cleaned:
//!    a member declared gone, by this pass or another, by a join or by a
//!    command; and a member that left as `stopped_running` once its last
//!    heartbeat is older than the node timeout (C111). The store fails
//!    the member's unfinished deployments with `deploy.interrupted` and
//!    records `node.gone` once.
//!
//! After the two steps the pass writes the **ends that are owed**
//! (C118(4), C125(2)): each deployment that a cleaning failed gets what
//! any other interrupted deployment gets, from the one writer of such
//! ends ([`Deployer::write_ends_of`]): the failed try of a followed
//! source, the event `deployment.failed`, and the failed phase and the
//! result in its log where this node has that log. The pass asks the
//! rows of every ended, cleaned member, not a list of what it cleaned
//! itself: a janitor killed after its cleaning committed leaves the ends
//! owed, and the next pass of any holder writes them. A holder looks at
//! each member once, and again after [`ENDS_AGAIN`] while an end could
//! not be written.
//!
//! Ended rows are removed a day after they ended, or after the wait of
//! §4 and ten minutes when that is longer, and never while their wait is
//! still being counted (C118(3)).
//!
//! **The second wait** (C95). What a gone member ran is acted on only
//! once both clocks say the wait is over: the database's, since the
//! member's last heartbeat, and the holder's own, since it first saw the
//! row ended. [`Waits`] keeps the second count; [`after_wait`] asks
//! both. A holder that loses the lease, or whose id changes, or whose
//! renewal came late, counts again from its next look. After the wait,
//! the runs that the member left going are recorded `lost` (piece
//! 5.2d1), and the spaces it held alone (`capacity.nodes = "one"`) are
//! freed (piece 5.2d3, C75, C157): the instances of such a space carry the
//! deadline of §4, so after the wait nothing of the member is still
//! writing the space's files, and another node may start it. A member
//! that left with nothing running has nothing to wait for, and its spaces
//! are freed at once. Caches came with 5.2d2.
//!
//! 3. **Runs.** After the cleaning, each run that a member whose wait
//!    is over left going is ended as `lost`, on the condition that its
//!    row still names that member: the run may still be going on its
//!    node, so it is not started again by itself. A waiting run of a
//!    deployment whose member is ended and cleaned is ended too: no
//!    other node has its version (C124(5)).
//!
//! 4. **Holders.** After the runs, each space whose holder is an ended,
//!    cleaned member whose wait is over (or that has none to wait for) is
//!    freed, under the lease, with the event `space.holder_freed`. A
//!    claim of another member may name itself holder from then on.
//!
//! The decision of a pass is [`plan`], a function without a database
//! (C118(10)); the task around it reads, writes and keeps the lease.
//!
//! On SQLite there is no janitor: the one Hub's join cleans every other
//! row (C106).

use crate::Deployer;
use openseat_store::model::{
    Beat, EndedWhy, GoneReport, LeaseHeld, Leased, Member, MemberState, Millis, NodeId, Run,
};
use openseat_store::repo::Store;
use openseat_types::api::runs::{RunState, RunTrigger};
use openseat_types::id::{DeploymentId, InstanceId, RunId, SpaceId};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Weak};
use std::time::Duration;

/// The lease the janitor works under.
pub const LEASE: &str = "janitor";

/// How often the holder makes a pass.
pub const PASS_EVERY: Duration = Duration::from_secs(10);

/// How long the lease is held without a renewal. Each pass renews it.
pub const LEASE_TTL: Duration = Duration::from_secs(30);

/// A holder stops its work once this has passed, on its own clock, since
/// it sent the renewal that last succeeded (§2 Leases).
pub const STOP_AFTER: Duration = openseat_store::MEMBER_WRITES_FOR;

/// How often a member sends its heartbeat.
pub const BEAT_EVERY: Duration = Duration::from_secs(5);

/// The fewest heartbeats in time the janitor asks of its own node before
/// it judges another (C4).
pub const FEWEST_BEATS: usize = 6;

/// How long an ended row is kept at least.
pub const KEEP_ENDED: Duration = Duration::from_secs(24 * 60 * 60);

/// How long after the wait an ended row is kept at least (C118(3)).
pub const KEPT_AFTER_THE_WAIT: Duration = Duration::from_secs(10 * 60);

/// After how long the holder tries again to write the ends owed to a
/// member's deployments, when one could not be written (C125(2)).
pub const ENDS_AGAIN: Duration = Duration::from_secs(60);

/// The stop time of a run (C101).
const RUN_STOP_TIME: Duration = Duration::from_secs(10);

/// The wait of §4 for a run grace (C101): `run_grace`, the stop time of
/// a run (10 s), and a margin of 30 s or a tenth of `run_grace`,
/// whichever is longer. After it, what a node that went silent ran has
/// been stopped by its deadlines.
pub fn wait_of(run_grace: Duration) -> Duration {
    run_grace + RUN_STOP_TIME + Duration::from_secs(30).max(run_grace / 10)
}

/// The longest time between two heartbeats of a node, and between its
/// last one and now, for which they still follow one another: two beats
/// (C125(1)). A node that was paused, or whose heartbeat was late, has
/// a longer gap, and its heartbeats before the gap say nothing of the
/// time after it.
pub const LONGEST_GAP: Duration = Duration::from_secs(2 * BEAT_EVERY.as_secs());

/// The heartbeats of the node itself that were written one after the
/// other without a gap: when the first and the last of them were
/// written, by the database's clock, and how many they are (C118(1),
/// C125(1), C130(1)).
///
/// The times are the database's, which the answer to each accepted
/// heartbeat carries, and `now` is the database's time that the pass
/// read: the clock by which the other node is judged. A clock of the
/// node itself will not do. A guest that its hypervisor pauses has a
/// clock that stands still meanwhile, and a clock that the pause stops
/// cannot measure the pause.
///
/// The janitor judges another node by the age of that node's heartbeat.
/// It may do so only when its own heartbeats were written throughout
/// that time: a node that was paused together with the other one wakes
/// with heartbeats that were each answered in time, and with a hole
/// between them as long as the pause. So the times are remembered, not
/// a count. It holds no clock: the caller says when a heartbeat was
/// written and what time it is, and a test says both.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OwnBeats {
    /// The first and the last heartbeat of the row, and how many.
    row: Option<(Duration, Duration, usize)>,
}

impl OwnBeats {
    /// A heartbeat was written at `at`. It follows the one before
    /// when it was written at most [`LONGEST_GAP`] after it; else the row
    /// begins again with this one.
    pub fn written(&mut self, at: Duration) {
        self.row = Some(match self.row {
            Some((first, last, count)) if at >= last && at - last <= LONGEST_GAP => {
                (first, at, count.saturating_add(1))
            }
            _ => (at, at, 1),
        });
    }

    /// A heartbeat was not written, or the node is a new member: the row
    /// begins again with the next heartbeat.
    pub fn clear(&mut self) {
        self.row = None;
    }

    /// What the answer to a heartbeat does to the row: `at` is the
    /// database's time of a heartbeat that was accepted, and `None`
    /// stands for every other answer. Whether a row that spanned
    /// `node_timeout` begins again by it (C130(1)): the node may not
    /// judge another one for that long again, and the caller logs it.
    pub fn answered(&mut self, at: Option<Duration>, node_timeout: Duration) -> bool {
        let spanned = self.spans(node_timeout);
        match at {
            Some(at) => self.written(at),
            None => self.clear(),
        }
        spanned && !self.row.is_some_and(|(_, _, count)| count > 1)
    }

    /// Whether the row has [`FEWEST_BEATS`] at least and spans
    /// `node_timeout` from its first heartbeat to its last.
    fn spans(&self, node_timeout: Duration) -> bool {
        self.row.is_some_and(|(first, last, count)| {
            count >= FEWEST_BEATS && last.saturating_sub(first) >= node_timeout
        })
    }

    /// Whether the heartbeats cover `node_timeout` at the time `now`:
    /// the row spans `node_timeout` from its first heartbeat to its
    /// last, has [`FEWEST_BEATS`] at least, and its last heartbeat was
    /// written at most [`LONGEST_GAP`] ago. The span is asked, not the
    /// count: six heartbeats five seconds apart span twenty-five
    /// seconds.
    pub fn cover(&self, now: Duration, node_timeout: Duration) -> bool {
        self.spans(node_timeout)
            && self
                .row
                .is_some_and(|(_, last, _)| now.saturating_sub(last) <= LONGEST_GAP)
    }
}

/// What the janitor asks of the member this process is. The Hub's
/// membership answers it.
pub trait MemberView: Send + Sync {
    /// The member's id: a new one after a rejoin.
    fn id(&self) -> NodeId;
    /// Whether the node's own heartbeats cover the node timeout at
    /// `database_now`, the database's time that the pass read
    /// ([`OwnBeats::cover`], C118(1), C125(1), C130(1)).
    fn beats_on_time(&self, database_now: Millis) -> bool;
    /// Whether the node may work now: it is `active` and its last
    /// heartbeat that was answered is young enough.
    fn can_work(&self) -> bool;
}

/// The two times of `[cluster]` that the janitor works with (C118(8)).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Times {
    /// A heartbeat older than this, by the database's clock, is stale.
    pub node_timeout: Duration,
    /// The grace of a run, from which the wait of §4 is made.
    pub run_grace: Duration,
}

impl Times {
    /// The wait of §4 ([`wait_of`]).
    pub fn wait(&self) -> Duration {
        wait_of(self.run_grace)
    }
}

/// A clock that counts the holder's own time: [`openseat_store::lease_clock`]
/// in the product, which goes on while the host sleeps; a test gives its
/// own.
pub type OwnClock = Arc<dyn Fn() -> Duration + Send + Sync>;

/// Whether the wait of §4 is counted for `member`: it was ended as gone
/// while silent, or left while something of it still ran (C95, C111).
/// A member that was succeeded, or that left with nothing running, left
/// nothing to wait for.
pub fn counted(member: &Member) -> bool {
    matches!(
        (member.state, member.ended_why),
        (MemberState::Gone, Some(EndedWhy::Silent))
            | (MemberState::Left, Some(EndedWhy::StoppedRunning))
    )
}

/// Per ended member, when this holder of the lease first saw it ended,
/// on its own clock (C95, C118(2)). A new holder starts with none.
pub struct Waits {
    clock: OwnClock,
    seen: BTreeMap<NodeId, Duration>,
}

impl Default for Waits {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for Waits {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Waits").field("seen", &self.seen).finish()
    }
}

impl Waits {
    /// Counts on [`openseat_store::lease_clock`].
    pub fn new() -> Waits {
        Waits::with_clock(Arc::new(openseat_store::lease_clock))
    }

    /// Counts on `clock`.
    pub fn with_clock(clock: OwnClock) -> Waits {
        Waits {
            clock,
            seen: BTreeMap::new(),
        }
    }

    /// The time on the holder's own clock.
    pub fn now(&self) -> Duration {
        (self.clock)()
    }

    /// Notes that the member `id` is seen ended now, unless it was seen
    /// before.
    pub fn start(&mut self, id: &NodeId) {
        let now = self.now();
        self.seen.entry(id.clone()).or_insert(now);
    }

    /// When the member `id` was first seen ended, if it was.
    pub fn seen_at(&self, id: &NodeId) -> Option<Duration> {
        self.seen.get(id).copied()
    }

    /// How long this holder has seen the member `id` ended.
    pub fn seen_for(&self, id: &NodeId) -> Option<Duration> {
        self.seen_at(id).map(|at| self.now().saturating_sub(at))
    }

    /// Whether the member `id` is counted.
    pub fn counts(&self, id: &NodeId) -> bool {
        self.seen.contains_key(id)
    }

    /// Forgets every count: the lease was lost, the holder's id changed,
    /// or a renewal came late. The next look starts each count again.
    pub fn reset(&mut self) {
        self.seen.clear();
    }

    /// How many members are counted.
    pub fn len(&self) -> usize {
        self.seen.len()
    }

    pub fn is_empty(&self) -> bool {
        self.seen.is_empty()
    }

    /// Keeps the counts of the members `keep` names, and forgets the rest.
    fn keep_only(&mut self, keep: &[&NodeId]) {
        self.seen.retain(|id, _| keep.contains(&id));
    }
}

/// The time a member's wait is counted from by the database's clock: its
/// last heartbeat, or, for a row that has none, its end.
fn last_beat_of(member: &Member) -> Option<Millis> {
    member.last_beat_at.or(member.ended_at)
}

fn millis(d: Duration) -> Millis {
    Millis::try_from(d.as_millis()).unwrap_or(Millis::MAX)
}

/// Whether the wait of §4 is over for `member` (C95): `wait` has passed
/// since its last heartbeat by the database's clock (`database_now`),
/// **and** this holder has itself seen the member ended for `wait` on
/// its own clock. False for a member whose wait is not counted.
pub fn after_wait(member: &Member, waits: &Waits, database_now: Millis, wait: Duration) -> bool {
    if !counted(member) {
        return false;
    }
    let Some(last) = last_beat_of(member) else {
        return false;
    };
    let by_database = database_now.saturating_sub(last) >= millis(wait);
    let by_own_clock = waits.seen_for(&member.id).is_some_and(|seen| seen >= wait);
    by_database && by_own_clock
}

/// What one pass reads: who this is, every member with its heartbeat,
/// the database's time after they were read, and whether this node may
/// judge another now.
#[derive(Clone, Copy, Debug)]
pub struct Look<'a> {
    /// The member this process is.
    pub me: &'a NodeId,
    pub members: &'a [(Member, Option<Beat>)],
    /// The database's time, read after the members.
    pub database_now: Millis,
    /// The node can work and its own heartbeats cover the node timeout
    /// (C118(1)).
    pub judges: bool,
    pub times: Times,
}

/// One thing a pass does, in the order [`plan`] gives them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Act {
    /// Ends the member as `gone` with `silent`, if its heartbeat is still
    /// `seen_beat_at` (the first step).
    Declare { id: NodeId, seen_beat_at: Millis },
    /// Cleans after the ended member (the second step).
    Clean(NodeId),
    /// Removes the ended and cleaned rows that ended before `before`.
    Remove { before: Millis },
}

/// The decision of one pass (C118(10)): what to declare, what to clean
/// and up to when ended rows may be removed, from what the pass read.
/// It notes in `waits` each member it sees ended whose wait is counted,
/// and forgets those it no longer sees so.
///
/// * A member is declared when it is not ended, is not this one, and its
///   heartbeat is older than the node timeout by the database's clock;
///   only when `look.judges`.
/// * A member is cleaned when it is ended and not cleaned, and is `gone`,
///   or left as `stopped_running` with a last heartbeat older than the
///   node timeout; and so is every member declared by this pass.
/// * Rows are removed up to a day ago, or the wait and ten minutes ago
///   when that is longer; earlier still when a row ended before that
///   whose wait this holder has not counted through yet (C118(3)). No
///   act is given while no ended row is old enough.
pub fn plan(look: &Look<'_>, waits: &mut Waits) -> Vec<Act> {
    let timeout = millis(look.times.node_timeout);
    let now = look.database_now;
    let wait = look.times.wait();
    // The counts of the second wait.
    let mut followed: Vec<&NodeId> = Vec::new();
    for (member, _) in look.members {
        if member.state.is_ended() && counted(member) {
            waits.start(&member.id);
            followed.push(&member.id);
        }
    }
    waits.keep_only(&followed);

    let mut acts = Vec::new();
    let mut declared = Vec::new();
    if look.judges {
        for (member, beat) in look.members {
            if member.state.is_ended() || member.id == *look.me {
                continue;
            }
            let Some(beat) = beat else {
                continue;
            };
            if now.saturating_sub(beat.beat_at) > timeout {
                declared.push(member.id.clone());
                acts.push(Act::Declare {
                    id: member.id.clone(),
                    seen_beat_at: beat.beat_at,
                });
            }
        }
    }
    for (member, _) in look.members {
        if !member.state.is_ended() || member.cleaned_at.is_some() {
            continue;
        }
        let left_running_long = member.state == MemberState::Left
            && member.ended_why == Some(EndedWhy::StoppedRunning)
            && last_beat_of(member).is_some_and(|at| at < now.saturating_sub(timeout));
        if member.state == MemberState::Gone || left_running_long {
            acts.push(Act::Clean(member.id.clone()));
        }
    }
    acts.extend(declared.into_iter().map(Act::Clean));

    let kept = millis(KEEP_ENDED.max(wait + KEPT_AFTER_THE_WAIT));
    let mut before = now.saturating_sub(kept);
    for (member, _) in look.members {
        if let Some(ended_at) = member.ended_at
            && ended_at < before
            && counted(member)
            && !after_wait(member, waits, now, wait)
        {
            before = ended_at;
        }
    }
    let old_enough = look
        .members
        .iter()
        .any(|(member, _)| member.ended_at.is_some_and(|at| at < before));
    if old_enough {
        acts.push(Act::Remove { before });
    }
    acts
}

/// What one pass did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PassReport {
    /// Whether this process held the lease for the pass.
    pub held: bool,
    /// Whether it judged other nodes (C118(1)).
    pub judged: bool,
    /// The members it declared gone.
    pub declared: Vec<NodeId>,
    /// The members it cleaned, with what the cleaning changed.
    pub cleaned: Vec<(NodeId, GoneReport)>,
    /// How many ended rows it removed.
    pub removed: u64,
    /// The deployments of ended members whose end it wrote (C125(2)).
    pub ends: Vec<DeploymentId>,
    /// The runs it recorded lost: those that members whose wait is over
    /// left going (C95).
    pub lost: Vec<RunId>,
    /// The runs such members left going that this member took over in
    /// their stead (piece 6.3-A): a run whose pod goes on elsewhere.
    pub taken_over: Vec<RunId>,
    /// The waiting runs of deployments of ended members that it ended
    /// (C124(5)).
    pub stranded: Vec<RunId>,
    /// The spaces whose holder it freed: the member that held each is
    /// ended and its wait is over (C157, piece 5.2d3).
    pub freed: Vec<(SpaceId, NodeId)>,
    /// Whether the pass stopped before its end: a write failed, or its
    /// own clock said that the lease may have been lost.
    pub stopped: bool,
}

/// The janitor of one process: its lease, its counts of the second wait,
/// and what it asks of the member the process is.
pub struct Janitor<S> {
    deployer: Deployer<S>,
    view: Weak<dyn MemberView>,
    times: Times,
    waits: Waits,
    /// The lease, and when the renewal that last succeeded was sent, on
    /// the clock of [`Waits`].
    held: Option<(LeaseHeld, Duration)>,
    /// The ended members whose deployments this holder has looked at
    /// for ends that are owed (C125(2)): `None` when none is left owed,
    /// else when it last tried, on the clock of [`Waits`].
    ends: BTreeMap<NodeId, Option<Duration>>,
    /// The ended members that hold no space any more, as this holder
    /// found: an ended member cannot claim one again, so it is not asked
    /// about again while its row stays.
    freed: BTreeSet<NodeId>,
    /// Told the members a pass cleaned, after the pass.
    after_clean: Option<AfterClean>,
    /// Asked of each run a member left going before it is lost.
    before_lose: Option<BeforeLose>,
}

/// What a pass tells of the members it cleaned, each with the rows of its
/// pods the cleaning gave this member: the Hub takes those up (stage 6,
/// piece 6.3-A, C34).
pub type AfterClean = Arc<dyn Fn(Vec<(NodeId, Vec<InstanceId>)>) + Send + Sync>;

/// What becomes of a run that a member whose wait is over left going.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LeftRun {
    /// It is recorded lost, as before.
    Lose,
    /// This member took it over: its pod goes on elsewhere (a backend
    /// that runs its units as pods), and its end is this member's now.
    TakenOver,
    /// Whether it could be taken over is not known now: it is left as it
    /// is, and a later pass asks again.
    Later,
}

/// Asked of a run a member left going, before a pass records it lost
/// (piece 6.3-A): the Hub takes over a run whose pod outlives its member.
pub type BeforeLose =
    Arc<dyn Fn(Run) -> std::pin::Pin<Box<dyn Future<Output = LeftRun> + Send>> + Send + Sync>;

impl<S: Store + 'static> Janitor<S> {
    /// A janitor that counts on [`openseat_store::lease_clock`]. It keeps
    /// `view` weakly: once the member's last other holder lets it go, the
    /// janitor does nothing more.
    pub fn new(deployer: &Deployer<S>, view: &Arc<dyn MemberView>, times: Times) -> Self {
        Self::with_clock(deployer, view, times, Arc::new(openseat_store::lease_clock))
    }

    /// As [`Janitor::new`], counting on `clock`.
    pub fn with_clock(
        deployer: &Deployer<S>,
        view: &Arc<dyn MemberView>,
        times: Times,
        clock: OwnClock,
    ) -> Self {
        Janitor {
            deployer: deployer.clone(),
            view: Arc::downgrade(view),
            times,
            waits: Waits::with_clock(clock),
            held: None,
            ends: BTreeMap::new(),
            freed: BTreeSet::new(),
            after_clean: None,
            before_lose: None,
        }
    }

    /// Tells `told` the members each pass cleaned, once the pass is over,
    /// when it cleaned any.
    #[must_use]
    pub fn after_clean(mut self, told: AfterClean) -> Self {
        self.after_clean = Some(told);
        self
    }

    /// Asks `ask` of each run a member whose wait is over left going,
    /// before the run is recorded lost.
    #[must_use]
    pub fn before_lose(mut self, ask: BeforeLose) -> Self {
        self.before_lose = Some(ask);
        self
    }

    /// The counts of the second wait.
    pub fn waits(&self) -> &Waits {
        &self.waits
    }

    /// The lease as this janitor last held it.
    pub fn lease(&self) -> Option<&LeaseHeld> {
        self.held.as_ref().map(|(lease, _)| lease)
    }

    /// The lease is not this process's (any more): every count starts
    /// again at the next look.
    fn let_go(&mut self) {
        self.held = None;
        self.waits.reset();
        self.ends.clear();
        self.freed.clear();
    }

    /// Whether the renewal that last succeeded was sent less than
    /// [`STOP_AFTER`] ago on the janitor's own clock.
    fn in_time(&self) -> bool {
        self.held
            .as_ref()
            .is_some_and(|(_, at)| self.waits.now().saturating_sub(*at) < STOP_AFTER)
    }

    /// Takes or renews the lease. A renewal that comes after the lease
    /// moved, under another id of this process, or later than
    /// [`STOP_AFTER`] after the last one, starts every count again
    /// (C118(2)). A renewal that fails keeps what was held: the next one
    /// decides.
    async fn hold(&mut self, me: &NodeId) -> Option<LeaseHeld> {
        let sent = self.waits.now();
        // A lease that is held is renewed and never taken again once it
        // was given up (piece 5.2e1); a free one is taken, by a member
        // that is `active`.
        let store = &self.deployer.inner.store;
        let answer = if self.held.is_some() {
            match store.renew_lease(LEASE, me, LEASE_TTL).await {
                Ok(Some(lease)) => Ok(Leased::Held(lease)),
                Ok(None) => Ok(Leased::NotAMember),
                Err(e) => Err(e),
            }
        } else {
            store.hold_lease(LEASE, me, LEASE_TTL).await
        };
        match answer {
            Ok(Leased::Held(lease)) => {
                let same = self.held.as_ref().is_some_and(|(before, at)| {
                    before.holder == lease.holder
                        && before.fencing == lease.fencing
                        && sent.saturating_sub(*at) < STOP_AFTER
                });
                if !same {
                    self.waits.reset();
                }
                self.held = Some((lease.clone(), sent));
                Some(lease)
            }
            Ok(Leased::Other(_) | Leased::NotAMember) => {
                self.let_go();
                None
            }
            Err(e) => {
                tracing::warn!("the lease `{LEASE}` could not be taken: {e}");
                None
            }
        }
    }

    /// One pass: the lease, then what [`plan`] decides, each step under
    /// the lease and only while the janitor's own clock says it may still
    /// hold it.
    pub async fn pass(&mut self) -> PassReport {
        let mut report = PassReport::default();
        let Some(view) = self.view.upgrade() else {
            self.let_go();
            return report;
        };
        // A node that may not work holds no lease: another takes it. Nor
        // does one that drains (stage 5, piece 5.2e1).
        if !view.can_work() || self.deployer.is_draining() {
            self.let_go();
            return report;
        }
        let me = view.id();
        let Some(lease) = self.hold(&me).await else {
            return report;
        };
        report.held = true;
        let store = &self.deployer.inner.store;
        let members = match store.members().await {
            Ok(members) => members,
            Err(e) => {
                tracing::warn!("the janitor could not read the members: {e}");
                return report;
            }
        };
        // Read after the members: a heartbeat can only look younger.
        let database_now = match store.database_now().await {
            Ok(now) => now,
            Err(e) => {
                tracing::warn!("the janitor could not read the database's time: {e}");
                return report;
            }
        };
        report.judged = view.can_work() && view.beats_on_time(database_now);
        drop(view);
        let acts = plan(
            &Look {
                me: &me,
                members: &members,
                database_now,
                judges: report.judged,
                times: self.times,
            },
            &mut self.waits,
        );
        for act in acts {
            if !self.in_time() {
                report.stopped = true;
                break;
            }
            let store = &self.deployer.inner.store;
            let done = match act {
                Act::Declare { id, seen_beat_at } => {
                    match store.declare_gone(&id, seen_beat_at, &lease).await {
                        Ok(declared) => {
                            if declared {
                                tracing::warn!(
                                    member = %id.as_str(),
                                    "a member whose heartbeat stopped was declared gone"
                                );
                                self.waits.start(&id);
                                report.declared.push(id);
                            }
                            Ok(())
                        }
                        Err(e) => Err(e),
                    }
                }
                Act::Clean(id) => match store.clean_member(&id, &lease).await {
                    Ok(Some(gone)) => {
                        report.cleaned.push((id, gone));
                        Ok(())
                    }
                    Ok(None) => Ok(()),
                    Err(e) => Err(e),
                },
                Act::Remove { before } => match store.delete_ended_members(before, &lease).await {
                    Ok(removed) => {
                        report.removed += removed;
                        Ok(())
                    }
                    Err(e) => Err(e),
                },
            };
            if let Err(e) = done {
                // A lost lease committed nothing; the next renewal says
                // whether it is held.
                tracing::warn!("the janitor stopped its pass: {e}");
                report.stopped = true;
                break;
            }
        }
        if !report.stopped {
            self.write_owed_ends(&me, &members, &lease, &mut report)
                .await;
        }
        // The last step, after the cleaning and its ends: what ended
        // members left of their runs (piece 5.2d1).
        if !report.stopped {
            self.end_runs_left(&members, database_now, &lease, &mut report)
                .await;
        }
        // And last, the spaces they held alone (piece 5.2d3).
        if !report.stopped {
            self.free_holders(&members, database_now, &lease, &mut report)
                .await;
        }
        // What the cleanings gave this member is taken up by the Hub, in
        // a task of its own: a pass does not wait for pods (6.3-A).
        if let Some(told) = &self.after_clean
            && !report.cleaned.is_empty()
        {
            told(
                report
                    .cleaned
                    .iter()
                    .map(|(id, gone)| (id.clone(), gone.given.clone()))
                    .collect(),
            );
        }
        report
    }

    /// Frees the spaces that ended members hold alone (C75, C157). A
    /// member that was gone while silent, or that left while something of
    /// it still ran, is freed once the wait of §4 is over for it on both
    /// clocks (C95): its instances carry the deadline of §4, which has
    /// stopped them by then. A member that left with nothing running, or
    /// that was succeeded, ran nothing: its spaces are freed at once. Only
    /// a member that is cleaned is looked at, so that its entries are
    /// gone when another member may claim.
    ///
    /// Each space is one transaction under the lease, and nothing is
    /// written once the janitor's own clock says the lease may be lost.
    async fn free_holders(
        &mut self,
        members: &[(Member, Option<Beat>)],
        database_now: Millis,
        lease: &LeaseHeld,
        report: &mut PassReport,
    ) {
        let wait = self.times.wait();
        self.freed
            .retain(|id| members.iter().any(|(member, _)| member.id == *id));
        // As the pass read them: a member declared or cleaned in this pass
        // is looked at in the next, its wait is not over anyway.
        let due: Vec<NodeId> = members
            .iter()
            .filter(|(member, _)| {
                member.state.is_ended()
                    && member.cleaned_at.is_some()
                    && !self.freed.contains(&member.id)
                    && (!counted(member) || after_wait(member, &self.waits, database_now, wait))
            })
            .map(|(member, _)| member.id.clone())
            .collect();
        let store = &self.deployer.inner.store;
        for member in due {
            if !self.in_time() {
                report.stopped = true;
                return;
            }
            let held = match store.spaces_held_by(&member).await {
                Ok(held) => held,
                Err(e) => {
                    tracing::warn!("the janitor could not read the spaces of `{member}`: {e}");
                    report.stopped = true;
                    return;
                }
            };
            for space in held {
                if !self.in_time() {
                    report.stopped = true;
                    return;
                }
                let store = &self.deployer.inner.store;
                match store.free_ended_holder(space, &member, lease).await {
                    Ok(true) => {
                        tracing::warn!(
                            space = %space,
                            member = %member.as_str(),
                            "the space was held by a member that is gone: it is free for another \
                             node to start"
                        );
                        report.freed.push((space, member.clone()));
                    }
                    Ok(false) => {}
                    Err(e) => {
                        tracing::warn!("the janitor stopped its pass: {e}");
                        report.stopped = true;
                        return;
                    }
                }
            }
            self.freed.insert(member);
        }
    }

    /// The runs of ended members, as the pass read the members (C95,
    /// C118(6), C124(5)):
    ///
    /// * A run that a member left going is recorded `lost` once the wait
    ///   of §4 is over for that member on both clocks, on the condition
    ///   that its row still names the member. Before that the node may
    ///   come back and take the run back.
    /// * A waiting run of a deployment or rollback that names a member
    ///   that is ended and cleaned is ended: nobody else has its
    ///   version. Other waiting runs are any node's to start.
    ///
    /// Each end is one transaction under the lease, and nothing is
    /// written once the janitor's own clock says the lease may be lost.
    async fn end_runs_left(
        &self,
        members: &[(Member, Option<Beat>)],
        database_now: Millis,
        lease: &LeaseHeld,
        report: &mut PassReport,
    ) {
        let wait = self.times.wait();
        let over: Vec<&NodeId> = members
            .iter()
            .filter(|(member, _)| after_wait(member, &self.waits, database_now, wait))
            .map(|(member, _)| &member.id)
            .collect();
        // A member cleaned in this pass is cleaned, by the same test the
        // writer of owed ends uses (C133(4)). The snapshot was read
        // before the declaration, so that member is not ended in it yet.
        let cleaned_now = |id: &NodeId| report.cleaned.iter().any(|(found, _)| found == id);
        let cleaned: Vec<&NodeId> = members
            .iter()
            .filter(|(member, _)| {
                cleaned_now(&member.id) || (member.state.is_ended() && member.cleaned_at.is_some())
            })
            .map(|(member, _)| &member.id)
            .collect();
        if over.is_empty() && cleaned.is_empty() {
            return;
        }
        let deployer = &self.deployer;
        let runs = match deployer.inner.store.list_unfinished_runs().await {
            Ok(runs) => runs,
            Err(e) => {
                tracing::warn!("the janitor could not read the runs: {e}");
                report.stopped = true;
                return;
            }
        };
        for run in runs {
            let Some(member) = members
                .iter()
                .map(|(member, _)| &member.id)
                .find(|id| id.as_str() == run.node_id)
            else {
                continue;
            };
            let lose = run.state == RunState::Running && over.contains(&member);
            let strand = run.state == RunState::Queued
                && matches!(run.trigger, RunTrigger::Deploy | RunTrigger::Rollback)
                && cleaned.contains(&member);
            if !lose && !strand {
                continue;
            }
            if !self.in_time() {
                report.stopped = true;
                return;
            }
            if lose && let Some(ask) = &self.before_lose {
                match ask(run.clone()).await {
                    LeftRun::Lose => {}
                    LeftRun::TakenOver => {
                        report.taken_over.push(run.id);
                        continue;
                    }
                    LeftRun::Later => continue,
                }
                if !self.in_time() {
                    report.stopped = true;
                    return;
                }
            }
            let ended = openseat_store::under_lease(lease, async {
                if lose {
                    deployer.lose_run(&run, member).await
                } else {
                    deployer.end_stranded_run(&run, member).await
                }
            })
            .await;
            match ended {
                Ok(true) if lose => report.lost.push(run.id),
                Ok(true) => report.stranded.push(run.id),
                Ok(false) => {}
                Err(e) => {
                    tracing::warn!(run = %run.id, "the janitor stopped its pass: {}", e.message);
                    report.stopped = true;
                    return;
                }
            }
        }
    }

    /// Writes the ends that are owed to the deployments of every ended
    /// member that is cleaned, other than this one (C118(4), C125(2)):
    /// those this pass cleaned, and those cleaned before, by this
    /// holder, by another, or by a janitor that was killed before it
    /// wrote them. What is owed is asked of the rows and written by the
    /// one writer of such ends. A member is looked at once by a holder,
    /// and again after [`ENDS_AGAIN`] while an end could not be written.
    /// Under the lease, and only while the janitor's own clock says it
    /// may still hold it.
    async fn write_owed_ends(
        &mut self,
        me: &NodeId,
        members: &[(Member, Option<Beat>)],
        lease: &LeaseHeld,
        report: &mut PassReport,
    ) {
        self.ends
            .retain(|id, _| members.iter().any(|(member, _)| member.id == *id));
        let deployer = self.deployer.clone();
        for (member, _) in members {
            let cleaned = member.cleaned_at.is_some()
                || report.cleaned.iter().any(|(id, _)| *id == member.id);
            if member.id == *me || !cleaned {
                continue;
            }
            let now = self.waits.now();
            match self.ends.get(&member.id) {
                Some(None) => continue,
                Some(Some(tried)) if now.saturating_sub(*tried) < ENDS_AGAIN => continue,
                _ => {}
            }
            if !self.in_time() {
                report.stopped = true;
                return;
            }
            let (written, all) =
                openseat_store::under_lease(lease, deployer.write_ends_of(&member.id)).await;
            for id in &written {
                tracing::info!(
                    deployment = %id,
                    member = %member.id.as_str(),
                    "the end of a deployment of a member that is gone was written"
                );
            }
            report.ends.extend(written);
            self.ends
                .insert(member.id.clone(), if all { None } else { Some(now) });
        }
    }
}

/// Starts the janitor of this process: one task that makes a pass every
/// [`PASS_EVERY`] while it holds the lease `janitor` (C4, C94). `view`
/// is the member this process is; the task keeps it weakly, and ends
/// once nothing else holds it or the runs are let go of at a stop. The
/// Hub calls it once, on PostgreSQL alone: on SQLite there is no janitor
/// (C106). `after_clean` is told the members each pass cleaned, and
/// `before_lose` is asked of each run before it is recorded lost.
pub fn start<S: Store + 'static>(
    deployer: &Deployer<S>,
    view: Arc<dyn MemberView>,
    times: Times,
    after_clean: Option<AfterClean>,
    before_lose: Option<BeforeLose>,
) {
    let mut janitor = Janitor::new(deployer, &view, times);
    if let Some(told) = after_clean {
        janitor = janitor.after_clean(told);
    }
    if let Some(ask) = before_lose {
        janitor = janitor.before_lose(ask);
    }
    drop(view);
    let deployer = deployer.clone();
    tokio::spawn(async move {
        loop {
            if deployer.inner.jobs.released() || janitor.view.strong_count() == 0 {
                return;
            }
            janitor.pass().await;
            deployer.inner.clock.sleep(PASS_EVERY).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use openseat_store::model::{HostMark, Release};
    use std::sync::atomic::{AtomicU64, Ordering};

    const MIN: Millis = 60_000;
    const T: Millis = 1_800_000_000_000;

    fn member(name: &str, state: MemberState, why: Option<EndedWhy>) -> Member {
        Member {
            id: NodeId(format!("{name}-id")),
            name: name.to_owned(),
            release: Release {
                text: "1".to_owned(),
                serial: 1,
            },
            platform: "test".to_owned(),
            fingerprints: BTreeMap::new(),
            host: HostMark {
                boot_id: String::new(),
                lock_dev: 0,
                lock_ino: 0,
                pid: 1,
                process_started: 0,
            },
            proof: String::new(),
            seen_by: None,
            state,
            created_at: T - 60 * MIN,
            ended_at: why.map(|_| T - MIN),
            ended_why: why,
            last_beat_at: why.map(|_| T - MIN),
            cleaned_at: None,
            drain_deadline: None,
            drained_at: None,
        }
    }

    fn beat(member: &Member, at: Millis) -> Option<Beat> {
        Some(Beat {
            node_id: member.id.clone(),
            beat_at: at,
            published: None,
        })
    }

    /// A clock a test moves by hand.
    fn hand_clock() -> (Arc<AtomicU64>, Waits) {
        let at = Arc::new(AtomicU64::new(1_000_000));
        let read = Arc::clone(&at);
        (
            at,
            Waits::with_clock(Arc::new(move || {
                Duration::from_millis(read.load(Ordering::SeqCst))
            })),
        )
    }

    fn times() -> Times {
        Times {
            node_timeout: Duration::from_secs(30),
            run_grace: Duration::from_secs(120),
        }
    }

    #[test]
    fn the_wait_is_the_grace_the_stop_time_and_the_margin() {
        assert_eq!(wait_of(Duration::from_secs(300)), Duration::from_secs(340));
        assert_eq!(wait_of(Duration::from_secs(120)), Duration::from_secs(160));
        // From 300 s up the margin is a tenth of the grace.
        assert_eq!(wait_of(Duration::from_secs(600)), Duration::from_secs(670));
        assert_eq!(
            wait_of(Duration::from_secs(86_400)),
            Duration::from_secs(86_400 + 10 + 8_640)
        );
        assert_eq!(times().wait(), Duration::from_secs(160));
    }

    fn secs(s: u64) -> Duration {
        Duration::from_secs(s)
    }

    /// [C125(1)] The fencepost: the span the heartbeats cover is asked,
    /// not their count. Six heartbeats five seconds apart span 25 s.
    #[test]
    fn own_heartbeats_cover_by_the_span_from_the_first_to_the_last_not_by_their_count() {
        let timeout = secs(30);
        let mut beats = OwnBeats::default();
        assert!(!beats.cover(secs(100), timeout));
        for at in (100..=125).step_by(5) {
            beats.written(secs(at));
        }
        // Six, each on time, and the node timeout has passed since the
        // first: they span 25 s.
        assert!(!beats.cover(secs(125), timeout));
        assert!(!beats.cover(secs(130), timeout));
        beats.written(secs(130));
        assert!(beats.cover(secs(130), timeout));
        assert!(beats.cover(secs(140), timeout));
        // The last one is older than two beats: the next is late.
        assert!(!beats.cover(secs(140) + Duration::from_millis(1), timeout));

        // A short timeout still asks six heartbeats.
        let mut beats = OwnBeats::default();
        for at in (0..=20).step_by(5) {
            beats.written(secs(at));
        }
        assert!(!beats.cover(secs(20), secs(10)));
        beats.written(secs(25));
        assert!(beats.cover(secs(25), secs(10)));

        // An hour's timeout asks an hour of heartbeats.
        let hour = secs(3600);
        let mut beats = OwnBeats::default();
        for at in (0..3600).step_by(5) {
            beats.written(secs(at));
        }
        assert!(!beats.cover(secs(3595), hour));
        beats.written(secs(3600));
        assert!(beats.cover(secs(3600), hour));
    }

    #[test]
    fn a_gap_longer_than_two_beats_or_a_missed_heartbeat_begins_the_row_again() {
        let timeout = secs(30);
        let mut beats = OwnBeats::default();
        for at in (0..=30).step_by(5) {
            beats.written(secs(at));
        }
        assert!(beats.cover(secs(31), timeout));
        // A gap of exactly two beats is none.
        beats.written(secs(40));
        assert!(beats.cover(secs(40), timeout));
        // One of more than two beats is: only the new heartbeat counts.
        beats.written(secs(50) + Duration::from_millis(1));
        assert!(!beats.cover(secs(51), timeout));
        // A heartbeat that was not written.
        let mut beats = OwnBeats::default();
        for at in (0..=30).step_by(5) {
            beats.written(secs(at));
        }
        beats.clear();
        beats.written(secs(31));
        assert!(!beats.cover(secs(31), timeout));
        // A clock that went back does not join two rows.
        let mut beats = OwnBeats::default();
        for at in (100..=130).step_by(5) {
            beats.written(secs(at));
        }
        beats.written(secs(90));
        assert!(!beats.cover(secs(90), timeout));
    }

    /// [C130(1)] The answer to a heartbeat says whether a row that
    /// spanned the node timeout begins again: after a gap, and after a
    /// heartbeat that was not accepted. A row that did not span it yet
    /// begins again without a word.
    #[test]
    fn a_row_that_spanned_the_timeout_and_begins_again_is_told() {
        let timeout = secs(30);
        let mut beats = OwnBeats::default();
        for at in (0..=30).step_by(5) {
            assert!(!beats.answered(Some(secs(at)), timeout));
        }
        assert!(beats.cover(secs(30), timeout));
        // The database's time of the next heartbeat is 100 s later: the
        // node was paused, whatever its own clock says.
        assert!(!beats.cover(secs(135), timeout), "before a heartbeat");
        assert!(beats.answered(Some(secs(135)), timeout));
        assert!(!beats.cover(secs(135), timeout));
        // The new row has one heartbeat: a second gap is not told.
        assert!(!beats.answered(Some(secs(200)), timeout));
        for at in (205..=230).step_by(5) {
            assert!(!beats.answered(Some(secs(at)), timeout));
        }
        assert!(beats.cover(secs(230), timeout));
        // A heartbeat that was not accepted.
        assert!(beats.answered(None, timeout));
        assert!(!beats.answered(None, timeout));
        assert!(!beats.cover(secs(230), timeout));
    }

    /// [C125(1)] Two nodes paused together for longer than the node
    /// timeout wake. The janitor's next heartbeat is answered at once,
    /// and the other node's heartbeat in the database is as old as the
    /// pause. Nobody is declared until the janitor's own heartbeats
    /// cover the node timeout again; a node that is still silent then is
    /// declared.
    #[test]
    fn two_nodes_paused_together_wake_and_nobody_is_declared_until_the_window_is_covered_again() {
        let timeout = times().node_timeout;
        let me = member("me", MemberState::Active, None);
        let other = member("other", MemberState::Active, None);
        let (_, mut waits) = hand_clock();
        // What a pass at the own time `now` plans, with the other node's
        // heartbeat written at `other_at`; both clocks run alike.
        let mut acts_at = |beats: &OwnBeats, now: u64, other_at: u64| {
            let rows = vec![
                (
                    me.clone(),
                    beat(&me, T + 1000 * i64::try_from(now).unwrap()),
                ),
                (
                    other.clone(),
                    beat(&other, T + 1000 * i64::try_from(other_at).unwrap()),
                ),
            ];
            plan(
                &Look {
                    me: &me.id,
                    members: &rows,
                    database_now: T + 1000 * i64::try_from(now).unwrap(),
                    judges: beats.cover(secs(now), timeout),
                    times: times(),
                },
                &mut waits,
            )
        };
        let mut beats = OwnBeats::default();
        for at in (0..=60).step_by(5) {
            beats.written(secs(at));
        }
        assert!(beats.cover(secs(60), timeout));
        assert_eq!(acts_at(&beats, 60, 58), vec![]);

        // Both are paused from 60 s to 160 s. The janitor wakes, and
        // before its next heartbeat it looks.
        assert_eq!(acts_at(&beats, 160, 58), vec![], "before a heartbeat");
        // Its heartbeat is answered at once; the other node's has not
        // arrived yet, and is 102 s old.
        beats.written(secs(160));
        assert_eq!(acts_at(&beats, 160, 58), vec![], "after one heartbeat");
        // The other node's heartbeat arrives a moment later: it lives.
        for at in (165..190).step_by(5) {
            beats.written(secs(at));
            assert_eq!(acts_at(&beats, at, at - 3), vec![]);
        }
        // Had it stayed silent, it is not declared while the janitor's
        // heartbeats since the pause do not span the node timeout,
        assert!(!beats.cover(secs(185), timeout));
        assert_eq!(acts_at(&beats, 185, 58), vec![]);
        // and it is declared once they do.
        beats.written(secs(190));
        assert!(beats.cover(secs(190), timeout));
        assert_eq!(
            acts_at(&beats, 190, 58),
            vec![
                Act::Declare {
                    id: other.id.clone(),
                    seen_beat_at: T + 58_000
                },
                Act::Clean(other.id.clone()),
            ]
        );
    }

    #[test]
    fn a_silent_member_is_declared_and_cleaned_and_a_fresh_one_and_this_one_are_not() {
        let me = member("me", MemberState::Active, None);
        let silent = member("silent", MemberState::Active, None);
        let fresh = member("fresh", MemberState::Draining, None);
        let rows = vec![
            (me.clone(), beat(&me, T - 31_000)),
            (silent.clone(), beat(&silent, T - 30_001)),
            (fresh.clone(), beat(&fresh, T - 30_000)),
        ];
        let (_, mut waits) = hand_clock();
        let look = Look {
            me: &me.id,
            members: &rows,
            database_now: T,
            judges: true,
            times: times(),
        };
        assert_eq!(
            plan(&look, &mut waits),
            vec![
                Act::Declare {
                    id: silent.id.clone(),
                    seen_beat_at: T - 30_001
                },
                Act::Clean(silent.id.clone()),
            ]
        );
        // A node whose own heartbeats were late judges nobody.
        let not_judging = Look {
            judges: false,
            ..look
        };
        assert_eq!(plan(&not_judging, &mut waits), vec![]);
        // A member with no heartbeat row cannot be declared on condition.
        let rows = vec![(silent.clone(), None)];
        assert_eq!(
            plan(
                &Look {
                    members: &rows,
                    ..look
                },
                &mut waits
            ),
            vec![]
        );
    }

    #[test]
    fn every_ended_row_not_cleaned_is_cleaned_and_a_left_one_only_once_its_beat_is_stale() {
        let me = member("me", MemberState::Active, None);
        let declared = member("declared", MemberState::Gone, Some(EndedWhy::Silent));
        let succeeded = member("succeeded", MemberState::Gone, Some(EndedWhy::Succeeded));
        let mut left_young = member("young", MemberState::Left, Some(EndedWhy::StoppedRunning));
        left_young.last_beat_at = Some(T - 29_000);
        let left_old = member("old", MemberState::Left, Some(EndedWhy::StoppedRunning));
        let mut cleaned = member("cleaned", MemberState::Gone, Some(EndedWhy::Silent));
        cleaned.cleaned_at = Some(T - MIN);
        let rows: Vec<_> = [&me, &declared, &succeeded, &left_young, &left_old, &cleaned]
            .into_iter()
            .map(|m| (m.clone(), None))
            .collect();
        let (_, mut waits) = hand_clock();
        let acts = plan(
            &Look {
                me: &me.id,
                members: &rows,
                database_now: T,
                judges: false,
                times: times(),
            },
            &mut waits,
        );
        assert_eq!(
            acts,
            vec![
                Act::Clean(declared.id.clone()),
                Act::Clean(succeeded.id.clone()),
                Act::Clean(left_old.id.clone()),
            ]
        );
        // The second wait is counted for the rows gone silent and left
        // running, and for no other.
        let mut counted: Vec<_> = rows
            .iter()
            .map(|(m, _)| m)
            .filter(|m| waits.counts(&m.id))
            .map(|m| m.name.as_str())
            .collect();
        counted.sort_unstable();
        assert_eq!(counted, ["cleaned", "declared", "old", "young"]);
    }

    /// [5.2a3] `after_wait` with the test's two clocks: false until the
    /// wait has passed on both; a second janitor that takes the lease
    /// after the declaration counts from its own first look; with the
    /// database's time moved two minutes ahead after the declaration,
    /// still false until the janitor's own clock has counted the wait.
    #[test]
    fn after_wait_needs_the_wait_on_both_clocks() {
        let wait = Duration::from_secs(160);
        let gone = member("gone", MemberState::Gone, Some(EndedWhy::Silent));
        let last = gone.last_beat_at.unwrap();
        let (clock, mut first) = hand_clock();
        let tick = |s: u64| clock.fetch_add(s * 1000, Ordering::SeqCst);
        // Not seen yet: false whatever the database says.
        assert!(!after_wait(&gone, &first, last + 10 * MIN, wait));
        first.start(&gone.id);
        assert!(!after_wait(&gone, &first, last + 10 * MIN, wait));
        tick(159);
        assert!(!after_wait(&gone, &first, last + 10 * MIN, wait));
        tick(1);
        // Both clocks.
        assert!(after_wait(&gone, &first, last + 10 * MIN, wait));
        assert!(!after_wait(&gone, &first, last + 159_999, wait));
        assert!(after_wait(&gone, &first, last + 160_000, wait));

        // A second janitor took the lease after the declaration: it
        // counts from its own first look, whatever the first counted.
        let (second_clock, mut second) = hand_clock();
        second_clock.fetch_add(500_000, Ordering::SeqCst);
        second.start(&gone.id);
        assert!(!after_wait(&gone, &second, last + 10 * MIN, wait));
        second_clock.fetch_add(160_000, Ordering::SeqCst);
        assert!(after_wait(&gone, &second, last + 10 * MIN, wait));

        // The database's time moved two minutes ahead after the
        // declaration: by it the wait is over 40 s after the last
        // heartbeat; by the janitor's own clock it is not.
        let (own, mut third) = hand_clock();
        third.start(&gone.id);
        own.fetch_add(40_000, Ordering::SeqCst);
        let shifted = last + 40_000 + 2 * MIN;
        assert!(!after_wait(&gone, &third, shifted, wait));
        own.fetch_add(119_999, Ordering::SeqCst);
        assert!(!after_wait(&gone, &third, shifted + 119_999, wait));
        own.fetch_add(1, Ordering::SeqCst);
        assert!(after_wait(&gone, &third, shifted + 120_000, wait));
    }

    #[test]
    fn a_count_starts_again_after_a_reset_and_is_kept_only_for_the_rows_it_follows() {
        let me = member("me", MemberState::Active, None);
        let gone = member("gone", MemberState::Gone, Some(EndedWhy::Silent));
        let rows = vec![(me.clone(), None), (gone.clone(), None)];
        let (clock, mut waits) = hand_clock();
        let look = Look {
            me: &me.id,
            members: &rows,
            database_now: T + 10 * MIN,
            judges: true,
            times: times(),
        };
        plan(&look, &mut waits);
        let first = waits.seen_at(&gone.id).unwrap();
        clock.fetch_add(200_000, Ordering::SeqCst);
        plan(&look, &mut waits);
        assert_eq!(
            waits.seen_at(&gone.id),
            Some(first),
            "the first look counts"
        );
        assert!(after_wait(&gone, &waits, T + 10 * MIN, times().wait()));
        // The lease was lost: the count starts again at the next look.
        waits.reset();
        assert!(!after_wait(&gone, &waits, T + 10 * MIN, times().wait()));
        plan(&look, &mut waits);
        assert_eq!(waits.seen_for(&gone.id), Some(Duration::ZERO));
        // A row that is gone from the table is forgotten.
        let rows = vec![(me.clone(), None)];
        plan(
            &Look {
                members: &rows,
                ..look
            },
            &mut waits,
        );
        assert!(waits.is_empty());
        // The ended rows of other kinds are not followed.
        let left = member("left", MemberState::Left, Some(EndedWhy::Stopped));
        assert!(!counted(&left));
        assert!(!after_wait(&left, &waits, T + 100 * MIN, Duration::ZERO));
    }

    #[test]
    fn ended_rows_are_removed_after_a_day_or_the_wait_and_never_while_their_wait_is_counted() {
        let me = member("me", MemberState::Active, None);
        let mut old = member("old", MemberState::Gone, Some(EndedWhy::Silent));
        old.ended_at = Some(T - 2 * 1440 * MIN);
        old.last_beat_at = old.ended_at;
        old.cleaned_at = old.ended_at;
        let mut young = member("young", MemberState::Left, Some(EndedWhy::Stopped));
        young.ended_at = Some(T - 1439 * MIN);
        let rows = vec![(me.clone(), None), (young.clone(), None)];
        let (clock, mut waits) = hand_clock();
        let mut look = Look {
            me: &me.id,
            members: &rows,
            database_now: T,
            judges: true,
            times: times(),
        };
        // Nothing ended a day ago: no removal is asked.
        assert_eq!(plan(&look, &mut waits), vec![]);

        // A row two days old whose wait this holder has not counted yet
        // is kept: the removal stops before it.
        let rows = vec![(me.clone(), None), (old.clone(), None)];
        look.members = &rows;
        let acts = plan(&look, &mut waits);
        assert_eq!(acts, vec![], "{acts:?}");
        clock.fetch_add(160_000, Ordering::SeqCst);
        assert_eq!(
            plan(&look, &mut waits),
            vec![Act::Remove {
                before: T - 1440 * MIN
            }]
        );

        // A grace near its bound: the wait and ten minutes are longer
        // than a day.
        let long = Times {
            node_timeout: Duration::from_secs(30),
            run_grace: Duration::from_secs(86_400),
        };
        let kept = millis(wait_of(long.run_grace) + KEPT_AFTER_THE_WAIT);
        let mut ended = member("ended", MemberState::Left, Some(EndedWhy::Stopped));
        ended.ended_at = Some(T - kept + 1);
        let rows = vec![(me.clone(), None), (ended.clone(), None)];
        let look = Look {
            members: &rows,
            times: long,
            ..look
        };
        assert_eq!(plan(&look, &mut waits), vec![]);
        ended.ended_at = Some(T - kept - 1);
        let rows = vec![(me.clone(), None), (ended, None)];
        assert_eq!(
            plan(
                &Look {
                    members: &rows,
                    ..look
                },
                &mut waits
            ),
            vec![Act::Remove { before: T - kept }]
        );
    }
}
