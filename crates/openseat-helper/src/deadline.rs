//! The moving deadline of a unit (C91).
//!
//! The Hub names a time on the clock that counts from boot and goes on
//! while the host is suspended. This process reads that clock itself and
//! arms a timer for what is left. The timer's own clock may be the one
//! that stops in a suspension: the absolute time is that clock's now plus
//! what is left, so a difference that is already there does not matter.
//!
//! [`arm_deadline`] is the one place the trial of C91 changes. The base
//! arms the timer the research made, on the clock that stops in a
//! suspension. A suspension while the timer is armed is what the trial
//! decides; this function does not.
//!
//! systemd takes no absolute time on that clock, only a time after an event.
//! `OnBootSec=` would do on a host, where the clock starts at zero; in a
//! container systemd counts it from its own start, and the timer would come
//! late by as long as the host had been up by then. So the time is given
//! after systemd's own start (`OnStartupSec=`), which systemd itself names on
//! the same clock, on a host and in a container alike. After each arming
//! systemd is asked when the timer will elapse, and a timer with another time
//! than the one asked for is an error ([`check_armed`]).

use openseat_types::paths::Prefix;
use std::collections::BTreeMap;
use std::process::Command;
use std::sync::{Condvar, Mutex};
use std::time::Duration;

/// How long is left until `deadline_ms` on the boot clock, given that
/// clock's `now_ms`. Nothing, when the deadline has passed.
pub fn time_left(deadline_ms: u64, now_ms: u64) -> Duration {
    Duration::from_millis(deadline_ms.saturating_sub(now_ms))
}

/// Whether `deadline_ms` is within `grace` of `now_ms` on the same clock.
/// A deadline that has passed is within the grace: the timer fires now.
pub fn within_grace(deadline_ms: u64, now_ms: u64, grace: Duration) -> bool {
    deadline_ms.saturating_sub(now_ms) <= u64::try_from(grace.as_millis()).unwrap_or(u64::MAX)
}

/// The absolute time, in whole seconds on the timer's clock, at which the
/// base arms the timer. A fraction of a second rounds up, so the timer
/// does not fire early.
pub fn on_timer_clock(timer_now: Duration, time_left: Duration) -> u64 {
    // The sum is rounded up as one: rounding the two apart could fire the
    // timer up to a second before the deadline.
    let at = timer_now.saturating_add(time_left);
    at.as_secs()
        .saturating_add(u64::from(at.subsec_nanos() > 0))
}

/// The last number [`next_generation`] gave in this process.
static LAST_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// A number for the next timer of a unit: the timer's clock in
/// microseconds, and always more than the last one this process gave, so
/// that two armings of one unit in the same instant still get two names.
/// A name that was taken by an earlier timer would make `systemd-run`
/// fail, and the earlier timer would stay (L1 of the review). Numbers of
/// an earlier process are smaller: the clock does not go back.
pub fn next_generation(now: Duration, last: &std::sync::atomic::AtomicU64) -> u64 {
    use std::sync::atomic::Ordering;
    let clock = u64::try_from(now.as_micros()).unwrap_or(u64::MAX);
    let mut seen = last.load(Ordering::SeqCst);
    loop {
        let next = clock.max(seen.saturating_add(1));
        match last.compare_exchange(seen, next, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(_) => return next,
            Err(now) => seen = now,
        }
    }
}

/// The timer unit for one arming of `service`.
pub fn timer_unit(service: &str, generation: u64) -> String {
    let stem = service.strip_suffix(".service").unwrap_or(service);
    format!("dl-{stem}-{generation}.timer")
}

/// What kind of unit of the Hub a name is.
#[derive(Debug, PartialEq, Eq)]
pub enum UnitKind {
    /// A run's unit; its instance id names its result directory.
    Run(openseat_types::id::InstanceId),
    Build,
    Instance,
}

/// The kind of unit `name` is, if it is one `prefix`'s Hub made. The rule
/// of what a unit of the Hub is stays in one place, `Prefix::is_hub_unit`,
/// which the request is checked with before it gets here: a name that one
/// takes and this refuses would be a deadline that is never armed (L7 of
/// the review). Nothing else may be given a deadline, and no unit of
/// another prefix (C156(3)).
pub fn unit_kind(prefix: &Prefix, name: &str) -> Option<UnitKind> {
    if !prefix.is_hub_unit(name) {
        return None;
    }
    if let Some(id) = prefix.run_of_unit(name) {
        return Some(UnitKind::Run(id));
    }
    if prefix.is_build_unit(name) {
        return Some(UnitKind::Build);
    }
    prefix.is_instance_unit(name).then_some(UnitKind::Instance)
}

/// What the base asks systemd to run. The trial replaces the caller, not
/// these arguments, when it chooses another mechanism.
pub struct TimerPlan {
    pub unit: String,
    /// When it is to elapse, on the timer's clock.
    pub at: Duration,
    /// The same, counted from the start of the service manager.
    pub after_start: Duration,
    pub service: String,
    /// What the timer starts: the helper's program `deadline` (C101), which
    /// makes the mark beside a run's result and then stops the unit.
    pub program: Vec<String>,
}

/// What the timer of `service` starts: this program's `deadline` command,
/// with the run's result directory, or `-` for a unit that is no run's,
/// and the namespace of a helper that has one: the program has no
/// configuration, and names the one prefix it may stop units of. The
/// timer of the default prefix has no such argument, as it never had.
pub fn deadline_program(
    helper: &str,
    prefix: &Prefix,
    service: &str,
    result_dir: Option<&str>,
) -> Vec<String> {
    let mut program = vec![
        helper.to_owned(),
        crate::run::DEADLINE_COMMAND.to_owned(),
        service.to_owned(),
        result_dir.unwrap_or("-").to_owned(),
    ];
    program.extend(prefix.namespace().map(str::to_owned));
    program
}

pub fn timer_plan(
    service: &str,
    manager_start: Duration,
    timer_now: Duration,
    left: Duration,
    generation: u64,
    program: Vec<String>,
) -> TimerPlan {
    let at = Duration::from_secs(on_timer_clock(timer_now, left));
    TimerPlan {
        unit: timer_unit(service, generation),
        at,
        after_start: at.saturating_sub(manager_start),
        service: service.to_owned(),
        program,
    }
}

/// The arguments of `systemd-run` for `plan`.
///
/// The program stops the unit itself, after the mark: a `Conflicts=` on
/// the unit would stop it first, and the end would then be read as a stop
/// that nobody asked for.
pub fn systemd_run_args(plan: &TimerPlan) -> Vec<String> {
    let mut args = vec![
        "--collect".to_owned(),
        format!("--unit={}", plan.unit),
        format!("--on-startup={}us", plan.after_start.as_micros()),
        "--timer-property=AccuracySec=100ms".to_owned(),
        format!("--timer-property=BindsTo={}", plan.service),
        format!("--timer-property=After={}", plan.service),
    ];
    args.extend(plan.program.iter().cloned());
    args
}

/// What the service manager says of a timer that was started.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Armed {
    /// It waits, and elapses at this time on the timer's clock.
    At(Duration),
    /// It does not wait: it elapsed, or it is not there.
    NotWaiting(String),
}

/// How much later than asked a timer may elapse.
const LATE_LIMIT: Duration = Duration::from_secs(1);

/// Whether the timer of `plan` is armed as it was asked to be, `now` being
/// the timer's clock after systemd was asked. One that no longer waits is
/// right only if its time has come: it did its work.
pub fn check_armed(plan: &TimerPlan, now: Duration, armed: &Armed) -> Result<(), String> {
    match armed {
        Armed::At(at) if *at >= plan.at && *at <= plan.at.saturating_add(LATE_LIMIT) => Ok(()),
        Armed::At(at) => Err(format!(
            "systemd would let the timer `{}` elapse at {} s on its clock, not at {} s as it was \
             asked to",
            plan.unit,
            at.as_secs_f64(),
            plan.at.as_secs_f64()
        )),
        Armed::NotWaiting(_) if now >= plan.at => Ok(()),
        Armed::NotWaiting(state) => Err(format!(
            "the timer `{}` is not waiting ({state})",
            plan.unit
        )),
    }
}

/// Reads a time as `systemctl show` prints it: microseconds as a number, or
/// a span such as `22h 58min 27.000345s`. Nothing for zero and `infinity`,
/// which say that there is no time, and for anything else.
pub fn read_span(text: &str) -> Option<Duration> {
    let micros = |number: &str, unit: u64| -> Option<u64> {
        let (whole, part) = number.split_once('.').unwrap_or((number, ""));
        let digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
        if whole.is_empty() || !digits(whole) || !digits(part) || part.len() > 6 {
            return None;
        }
        let part: u64 = format!("{part:0<6}").parse().ok()?;
        whole
            .parse::<u64>()
            .ok()?
            .checked_mul(unit)?
            .checked_add(part.checked_mul(unit)? / 1_000_000)
    };
    let mut total = 0u64;
    for word in text.split_whitespace() {
        let end = word
            .find(|c: char| c.is_ascii_alphabetic())
            .unwrap_or(word.len());
        let (number, unit) = word.split_at(end);
        // As systemd prints them; a month and a year are parts of 365.25 days.
        let unit = match unit {
            "" | "us" => 1,
            "ms" => 1_000,
            "s" => 1_000_000,
            "min" => 60_000_000,
            "h" => 3_600_000_000,
            "d" => 86_400_000_000,
            "w" => 604_800_000_000,
            "month" => 2_629_800_000_000,
            "y" => 31_557_600_000_000,
            _ => return None,
        };
        total = total.checked_add(micros(number, unit)?)?;
    }
    (total > 0).then(|| Duration::from_micros(total))
}

/// What `systemctl show` printed of a timer's `ActiveState` and
/// `NextElapseUSecMonotonic`.
fn read_armed(text: &str) -> Armed {
    let value = |name: &str| {
        text.lines()
            .find_map(|line| line.strip_prefix(name)?.strip_prefix('='))
            .unwrap_or("")
            .trim()
    };
    let (state, next) = (value("ActiveState"), value("NextElapseUSecMonotonic"));
    match read_span(next) {
        Some(at) if state == "active" => Armed::At(at),
        _ => Armed::NotWaiting(format!("state `{state}`, next `{next}`")),
    }
}

/// What [`arm_deadline`] needs from the service manager.
pub trait TimerHost: Send + Sync {
    /// Now on the clock the base's timer counts on.
    fn timer_now(&self) -> Duration;
    /// Now on the clock that counts from boot, on which the Hub records
    /// deadlines.
    fn boot_now(&self) -> Duration {
        boot_now()
    }
    /// A new number for this service's next timer.
    fn generation(&self, service: &str) -> u64;
    /// When the service manager started, on the timer's clock.
    fn manager_start(&self, budget: &Budget) -> Result<Duration, String>;
    /// Starts the timer.
    fn start_timer(&self, plan: &TimerPlan, budget: &Budget) -> Result<(), String>;
    /// What the service manager says of the timer.
    fn armed(&self, plan: &TimerPlan, budget: &Budget) -> Result<Armed, String>;
    /// Stops the timer of an arming that failed, as far as it can be done in
    /// a moment.
    fn discard(&self, unit: &str);
    /// Stops every timer of `service` that is older than `keep` (its
    /// generation is lower), leaving `keep` and any newer one.
    fn stop_earlier(&self, service: &str, keep: &str, budget: &Budget) -> Result<(), String>;
}

/// Why a deadline was not armed.
#[derive(Debug, PartialEq, Eq)]
pub enum ArmError {
    /// Another arming of the unit is at work and a second is waiting: the
    /// same request asked in the next round can succeed (C154(2)).
    Busy(String),
    /// The arming was tried and did not succeed, or the wait for the
    /// unit's lock ran out.
    Failed(String),
}

impl std::fmt::Display for ArmError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ArmError::Busy(m) | ArmError::Failed(m) => f.write_str(m),
        }
    }
}

/// The longest a request waits for the lock of its unit.
pub const WAIT_LIMIT: Duration = Duration::from_secs(10);

/// What one request may use in all, from its arrival: the wait for the
/// unit's lock and every command. The Hub gives up on a request after 30
/// seconds; with the best-effort stop of a timer after a failure
/// ([`CLEANUP_LIMIT`]) the helper has answered before that (C154).
pub const REQUEST_BUDGET: Duration = Duration::from_secs(24);

/// The time one request has left.
pub struct Budget {
    started: std::time::Instant,
    total: Duration,
}

impl Budget {
    pub fn new(total: Duration) -> Self {
        Self {
            started: std::time::Instant::now(),
            total,
        }
    }

    pub fn left(&self) -> Duration {
        self.total.saturating_sub(self.started.elapsed())
    }

    /// `limit`, or what is left if that is less. An error when nothing is
    /// left: the request has spent its time.
    pub fn cap(&self, limit: Duration) -> Result<Duration, String> {
        let left = self.left();
        if left.is_zero() {
            Err(format!(
                "the request spent its {} s",
                self.total.as_secs().max(1)
            ))
        } else {
            Ok(limit.min(left))
        }
    }
}

/// Arms the deadline `deadline_ms`, on the clock that counts from boot.
/// This is the one function the trial of C91 changes.
///
/// One deadline of a unit is armed at a time: the helper serves each
/// connection on a thread of its own, and two armings of a unit that
/// overlapped could each stop the other's timer and leave none (C151(3)).
/// Armings of other units do not wait for it (C153(3)). A unit has one
/// arming at work and one waiting; a third request is refused at once
/// (`Busy`), and a wait is at most [`WAIT_LIMIT`]. A request that arrives
/// while the unit is free but a waiter has not yet taken it is refused too:
/// the older request goes first, since its timer has the lower generation
/// and a newer one must not be stopped by it.
///
/// What is left to the deadline is counted after the lock is held and just
/// before the timer is made, so that a request that waited does not arm
/// later than the deadline the Hub records (C154(1)). A deadline that has
/// passed by then leaves nothing: the timer is armed for this second and
/// stops the unit at once. The whole request has [`REQUEST_BUDGET`].
pub fn arm_deadline(
    host: &dyn TimerHost,
    service: &str,
    deadline_ms: u64,
    program: Vec<String>,
) -> Result<(), ArmError> {
    arm_deadline_waiting(
        host,
        service,
        deadline_ms,
        program,
        WAIT_LIMIT,
        REQUEST_BUDGET,
    )
}

/// [`arm_deadline`] with the limits of the wait and of the whole request
/// named: for tests.
pub fn arm_deadline_waiting(
    host: &dyn TimerHost,
    service: &str,
    deadline_ms: u64,
    program: Vec<String>,
    wait: Duration,
    budget: Duration,
) -> Result<(), ArmError> {
    let budget = Budget::new(budget);
    let wait = wait.min(budget.left());
    let _one_at_a_time = UnitLock::take(service, wait)?;
    let manager_start = host.manager_start(&budget).map_err(ArmError::Failed)?;
    let now_ms = u64::try_from(host.boot_now().as_millis()).unwrap_or(u64::MAX);
    let left = time_left(deadline_ms, now_ms);
    let plan = timer_plan(
        service,
        manager_start,
        host.timer_now(),
        left,
        host.generation(service),
        program,
    );
    let started = host
        .start_timer(&plan, &budget)
        .and_then(|()| host.armed(&plan, &budget))
        .and_then(|armed| check_armed(&plan, host.timer_now(), &armed));
    if started.is_err() {
        // A command that was killed may have left the timer behind, and one
        // with a wrong time is there: a newer timer than the one that stands
        // would take its place at the next arming. The earlier one stands.
        host.discard(&plan.unit);
    }
    started
        .and_then(|()| host.stop_earlier(service, &plan.unit, &budget))
        .map_err(ArmError::Failed)
}

/// Who is at work on a unit's arming, and who waits.
#[derive(Default)]
struct Slot {
    held: bool,
    waiting: bool,
}

/// The slots of the units that have an arming at work or waiting. A unit
/// has an entry only then, so the map does not grow.
static UNIT_SLOTS: Mutex<BTreeMap<String, Slot>> = Mutex::new(BTreeMap::new());
static UNIT_FREED: Condvar = Condvar::new();

/// The right to arm one unit, given back when it is dropped, also by a
/// panic.
struct UnitLock(String);

impl UnitLock {
    fn take(service: &str, wait: Duration) -> Result<Self, ArmError> {
        let started = std::time::Instant::now();
        let mut map = UNIT_SLOTS.lock().unwrap_or_else(|e| e.into_inner());
        let mut i_wait = false;
        loop {
            let slot = map.entry(service.to_owned()).or_default();
            // A newcomer takes a free slot only when nobody waits: the
            // waiter, which came first, goes first.
            if !slot.held && (!slot.waiting || i_wait) {
                slot.held = true;
                if i_wait {
                    slot.waiting = false;
                }
                return Ok(Self(service.to_owned()));
            }
            if slot.waiting && !i_wait {
                return Err(ArmError::Busy(format!(
                    "another deadline of `{service}` is being armed and one is waiting"
                )));
            }
            slot.waiting = true;
            i_wait = true;
            let left = wait.saturating_sub(started.elapsed());
            if left.is_zero() {
                Self::leave_wait(&mut map, service);
                return Err(ArmError::Failed(format!(
                    "the deadline of `{service}` waited {} s for an arming of the unit that did \
                     not end",
                    wait.as_secs().max(1)
                )));
            }
            map = UNIT_FREED
                .wait_timeout(map, left)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }

    fn leave_wait(map: &mut BTreeMap<String, Slot>, service: &str) {
        if let Some(slot) = map.get_mut(service) {
            slot.waiting = false;
            if !slot.held {
                map.remove(service);
            }
        }
    }
}

impl Drop for UnitLock {
    fn drop(&mut self) {
        let mut map = UNIT_SLOTS.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = map.get_mut(&self.0) {
            slot.held = false;
            if !slot.waiting {
                map.remove(&self.0);
            }
        }
        UNIT_FREED.notify_all();
    }
}

/// Whether a request waits for the unit's lock now. For tests.
pub fn unit_waiting(service: &str) -> bool {
    UNIT_SLOTS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(service)
        .is_some_and(|slot| slot.waiting)
}

/// How many units whose name starts with `prefix` have an arming at work
/// or waiting now. For tests.
pub fn unit_locks_kept(prefix: &str) -> usize {
    UNIT_SLOTS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .keys()
        .filter(|name| name.starts_with(prefix))
        .count()
}

/// The longest any command of the arming may take. The timers are
/// started and listed by systemd, which answers in a moment; one that does
/// not answer ends the request with an error, and the earlier timer stands.
pub const COMMAND_LIMIT: Duration = Duration::from_secs(20);

/// The longest the best-effort stop of a timer of a failed arming may take.
const CLEANUP_LIMIT: Duration = Duration::from_secs(5);

/// Runs `command` and returns its status and standard output. After
/// `limit` the child is killed and an error is returned. Its output is
/// read without a thread of its own, so that nothing can stay blocked on
/// a pipe that a grandchild holds.
pub fn run_limited(
    command: &mut Command,
    limit: Duration,
) -> Result<(std::process::ExitStatus, Vec<u8>), String> {
    use std::io::Read;
    let mut child = command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| {
            format!(
                "cannot run `{}`: {e}",
                command.get_program().to_string_lossy()
            )
        })?;
    let mut out = child.stdout.take();
    if let Some(out) = &out {
        let _ = rustix::fs::fcntl_setfl(out, rustix::fs::OFlags::NONBLOCK);
    }
    let mut text = Vec::new();
    let mut drain = |out: &mut Option<std::process::ChildStdout>| {
        let mut buffer = [0u8; 4096];
        while let Some(pipe) = out.as_mut() {
            match pipe.read(&mut buffer) {
                Ok(0) => *out = None,
                Ok(n) => text.extend_from_slice(&buffer[..n]),
                Err(_) => break,
            }
        }
    };
    let started = std::time::Instant::now();
    loop {
        drain(&mut out);
        match child.try_wait() {
            Ok(Some(status)) => {
                drain(&mut out);
                return Ok((status, text));
            }
            Ok(None) if started.elapsed() < limit => {
                // Most end in a moment, and some callers run many.
                let nap = started.elapsed().as_millis().clamp(1, 10);
                std::thread::sleep(Duration::from_millis(nap as u64));
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "`{}` did not answer within {} s",
                    command.get_program().to_string_lossy(),
                    limit.as_secs().max(1)
                ));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("cannot wait for a command: {e}"));
            }
        }
    }
}

/// The service manager on this host: `systemd-run`, then `systemctl`.
pub struct SystemdTimers;

impl SystemdTimers {
    fn show(what: &[&str], budget: &Budget) -> Result<String, String> {
        let (status, shown) = run_limited(
            Command::new("systemctl").arg("show").args(what),
            budget.cap(COMMAND_LIMIT)?,
        )?;
        if !status.success() {
            return Err("systemd did not answer `systemctl show`".to_owned());
        }
        Ok(String::from_utf8_lossy(&shown).into_owned())
    }
}

impl TimerHost for SystemdTimers {
    fn timer_now(&self) -> Duration {
        monotonic_now()
    }

    fn generation(&self, _service: &str) -> u64 {
        next_generation(monotonic_now(), &LAST_GENERATION)
    }

    fn manager_start(&self, budget: &Budget) -> Result<Duration, String> {
        let shown = Self::show(
            &["--property=UserspaceTimestampMonotonic", "--value"],
            budget,
        )?;
        read_span(&shown)
            .ok_or_else(|| format!("systemd does not say when it started (`{}`)", shown.trim()))
    }

    fn start_timer(&self, plan: &TimerPlan, budget: &Budget) -> Result<(), String> {
        let (status, _) = run_limited(
            Command::new("systemd-run").args(systemd_run_args(plan)),
            budget.cap(COMMAND_LIMIT)?,
        )?;
        if status.success() {
            Ok(())
        } else {
            Err(format!("systemd-run did not arm the timer `{}`", plan.unit))
        }
    }

    fn armed(&self, plan: &TimerPlan, budget: &Budget) -> Result<Armed, String> {
        let shown = Self::show(
            &[
                "--property=ActiveState",
                "--property=NextElapseUSecMonotonic",
                &plan.unit,
            ],
            budget,
        )?;
        Ok(read_armed(&shown))
    }

    fn discard(&self, unit: &str) {
        let _ = run_limited(
            Command::new("systemctl").args(["stop", unit]),
            CLEANUP_LIMIT,
        );
    }

    fn stop_earlier(&self, service: &str, keep: &str, budget: &Budget) -> Result<(), String> {
        let stem = service.strip_suffix(".service").unwrap_or(service);
        let prefix = format!("dl-{stem}-");
        let (status, listed) = run_limited(
            Command::new("systemctl").args([
                "list-units",
                "--all",
                "--type=timer",
                "--no-legend",
                "--plain",
                &format!("{prefix}*"),
            ]),
            budget.cap(COMMAND_LIMIT)?,
        )?;
        if !status.success() {
            return Err("systemd did not list the deadline timers".to_owned());
        }
        let text = String::from_utf8_lossy(&listed);
        for line in text.lines() {
            let Some(name) = line.split_whitespace().next() else {
                continue;
            };
            if !is_older_timer(&prefix, name, keep) {
                continue;
            }
            let (stopped, _) = run_limited(
                Command::new("systemctl").args(["stop", name]),
                budget.cap(COMMAND_LIMIT)?,
            )?;
            if !stopped.success() {
                return Err(format!("systemd did not stop the timer `{name}`"));
            }
        }
        Ok(())
    }
}

/// Whether `name` is a timer of the service whose names start with
/// `prefix`, with a generation lower than that of `keep`. A name whose
/// generation cannot be read is left alone: it is not one this code made.
pub fn is_older_timer(prefix: &str, name: &str, keep: &str) -> bool {
    let generation = |timer: &str| -> Option<u64> {
        let number = timer.strip_prefix(prefix)?.strip_suffix(".timer")?;
        // Digits only: not a sign, which `parse` would take.
        number
            .bytes()
            .all(|b| b.is_ascii_digit())
            .then(|| number.parse().ok())
            .flatten()
    };
    match (generation(name), generation(keep)) {
        (Some(this), Some(kept)) => this < kept,
        _ => false,
    }
}

/// Stops `unit` and waits until it is stopped.
pub fn stop_unit(unit: &str) -> Result<(), String> {
    let stopped = Command::new("systemctl")
        .args(["stop", unit])
        .status()
        .map_err(|e| format!("cannot stop `{unit}`: {e}"))?;
    if stopped.success() {
        Ok(())
    } else {
        Err(format!("systemd did not stop `{unit}`"))
    }
}

/// Now on the clock that counts from boot and goes on in a suspension.
pub fn boot_now() -> Duration {
    clock(rustix::time::ClockId::Boottime)
}

/// Now on the clock that stops in a suspension.
pub fn monotonic_now() -> Duration {
    clock(rustix::time::ClockId::Monotonic)
}

fn clock(id: rustix::time::ClockId) -> Duration {
    let at = rustix::time::clock_gettime(id);
    Duration::new(
        u64::try_from(at.tv_sec).unwrap_or(0),
        u32::try_from(at.tv_nsec).unwrap_or(0),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Fake {
        now: Duration,
        /// When its systemd started, and what it adds to a time asked for.
        manager_start: Duration,
        wrong_by: Duration,
        started: std::sync::Mutex<Vec<String>>,
        elapses: std::sync::Mutex<Duration>,
        stopped: std::sync::Mutex<Vec<String>>,
        discarded: std::sync::Mutex<Vec<String>>,
    }

    impl TimerHost for Fake {
        fn timer_now(&self) -> Duration {
            self.now
        }
        fn boot_now(&self) -> Duration {
            self.now
        }
        fn generation(&self, _service: &str) -> u64 {
            7
        }
        fn manager_start(&self, _budget: &Budget) -> Result<Duration, String> {
            Ok(self.manager_start)
        }
        /// As systemd does with `OnStartupSec=`: its own start and the time.
        fn start_timer(&self, plan: &TimerPlan, _budget: &Budget) -> Result<(), String> {
            self.started.lock().unwrap().push(plan.unit.clone());
            *self.elapses.lock().unwrap() = self.manager_start + plan.after_start + self.wrong_by;
            Ok(())
        }
        fn armed(&self, _plan: &TimerPlan, _budget: &Budget) -> Result<Armed, String> {
            Ok(Armed::At(*self.elapses.lock().unwrap()))
        }
        fn discard(&self, unit: &str) {
            self.discarded.lock().unwrap().push(unit.to_owned());
        }
        fn stop_earlier(&self, _service: &str, keep: &str, _budget: &Budget) -> Result<(), String> {
            self.stopped.lock().unwrap().push(keep.to_owned());
            Ok(())
        }
    }

    #[test]
    fn what_is_left_is_on_the_boot_clock_and_a_passed_deadline_is_nothing() {
        assert_eq!(time_left(5_000, 1_000), Duration::from_secs(4));
        assert_eq!(time_left(1_000, 5_000), Duration::ZERO);
        assert!(within_grace(5_000, 1_000, Duration::from_secs(120)));
        assert!(!within_grace(200_000, 1_000, Duration::from_secs(120)));
        assert!(within_grace(1_000, 5_000, Duration::from_secs(120)));
    }

    #[test]
    fn the_base_arms_the_timers_clock_at_now_plus_what_is_left() {
        let now = Duration::from_secs(100);
        assert_eq!(on_timer_clock(now, Duration::from_secs(30)), 130);
        assert_eq!(
            on_timer_clock(now, Duration::from_millis(1500)),
            102,
            "a fraction rounds up"
        );
        let program = deadline_program(
            "/usr/lib/openseat/helper",
            &Prefix::default(),
            "openseat-r-1.service",
            None,
        );
        let plan = timer_plan(
            "openseat-r-1.service",
            Duration::from_micros(7_000_001),
            now,
            Duration::from_secs(30),
            7,
            program,
        );
        assert_eq!(plan.unit, "dl-openseat-r-1-7.timer");
        assert_eq!(plan.at, Duration::from_secs(130));
        let args = systemd_run_args(&plan);
        assert!(args.iter().any(|a| a == "--on-startup=122999999us"));
        // The program makes the mark and stops the unit; nothing else
        // stops it first.
        assert!(!args.iter().any(|a| a.contains("Conflicts")));
        assert_eq!(
            args[args.len() - 4..],
            [
                "/usr/lib/openseat/helper",
                "deadline",
                "openseat-r-1.service",
                "-"
            ]
        );
    }

    #[test]
    fn a_run_unit_has_its_result_directory_in_the_program() {
        let program = deadline_program(
            "/h",
            &Prefix::default(),
            "openseat-r-abc.service",
            Some("/run/x/r/abc/result"),
        );
        assert_eq!(program[3], "/run/x/r/abc/result");
        // The default prefix's timer has no more arguments than it always
        // had; a namespace's names its namespace (C156(3)).
        assert_eq!(program.len(), 4);
        let namespaced = deadline_program(
            "/h",
            &Prefix::new(Some("t")).unwrap(),
            "openseat-ns-t-r-abc.service",
            None,
        );
        assert_eq!(namespaced[2..], ["openseat-ns-t-r-abc.service", "-", "t"]);
    }

    #[test]
    fn arming_starts_the_new_timer_before_it_stops_the_earlier_ones() {
        let host = Fake {
            now: Duration::from_secs(10),
            ..Fake::default()
        };
        arm_deadline(
            &host,
            "openseat-i-1.service",
            15_000,
            deadline_program("/h", &Prefix::default(), "openseat-i-1.service", None),
        )
        .unwrap();
        let started = host.started.lock().unwrap().clone();
        let stopped = host.stopped.lock().unwrap().clone();
        assert_eq!(started, vec!["dl-openseat-i-1-7.timer".to_owned()]);
        assert_eq!(stopped, started);
    }

    /// In a container systemd starts long after the clock did.
    #[test]
    fn a_timer_elapses_at_the_deadline_wherever_systemd_started() {
        for manager_start in [
            Duration::from_micros(3),
            Duration::from_micros(82_277_788_561),
        ] {
            let host = Fake {
                now: Duration::from_secs(82_600),
                manager_start,
                ..Fake::default()
            };
            arm_deadline(&host, "openseat-i-2.service", 82_612_000, vec![]).unwrap();
            assert_eq!(*host.elapses.lock().unwrap(), Duration::from_secs(82_612));
            assert_eq!(host.stopped.lock().unwrap().len(), 1);
            assert!(host.discarded.lock().unwrap().is_empty());
        }
    }

    /// A timer that systemd would let elapse at another time is taken away
    /// again, the arming fails, and the earlier timer stands.
    #[test]
    fn a_timer_with_another_time_than_asked_is_an_error_and_the_earlier_one_stands() {
        let host = Fake {
            now: Duration::from_secs(82_600),
            wrong_by: Duration::from_secs(82_277),
            ..Fake::default()
        };
        let failed = arm_deadline(&host, "openseat-i-3.service", 82_612_000, vec![]).unwrap_err();
        assert!(failed.to_string().contains("164889 s"), "{failed}");
        assert!(host.stopped.lock().unwrap().is_empty());
        assert_eq!(
            *host.discarded.lock().unwrap(),
            *host.started.lock().unwrap()
        );
    }

    #[test]
    fn a_timer_is_armed_right_when_it_elapses_in_the_second_asked_for_or_has() {
        let plan = timer_plan(
            "openseat-r-1.service",
            Duration::ZERO,
            Duration::from_secs(100),
            Duration::from_secs(30),
            7,
            vec![],
        );
        let at = |ms: u64| Armed::At(Duration::from_millis(ms));
        let gone = Armed::NotWaiting("state `inactive`".to_owned());
        let now = Duration::from_secs(100);
        assert!(check_armed(&plan, now, &at(130_000)).is_ok());
        assert!(check_armed(&plan, now, &at(131_000)).is_ok());
        assert!(check_armed(&plan, now, &at(129_999)).is_err(), "early");
        assert!(check_armed(&plan, now, &at(131_001)).is_err(), "late");
        assert!(check_armed(&plan, Duration::from_millis(129_999), &gone).is_err());
        assert!(check_armed(&plan, Duration::from_secs(130), &gone).is_ok());
    }

    #[test]
    fn the_times_systemctl_prints_are_read() {
        for (text, micros) in [
            ("82277788561\n", 82_277_788_561),
            ("22h 58min 27.000345s", 82_707_000_345),
            (
                "1month 2w 3d 1min",
                2_629_800_000_000 + 1_209_600_000_000 + 259_260_000_000,
            ),
            ("1y", 31_557_600_000_000),
            ("5.02s", 5_020_000),
            ("12ms", 12_000),
            ("1.5ms", 1_500),
            ("7us", 7),
        ] {
            assert_eq!(
                read_span(text),
                Some(Duration::from_micros(micros)),
                "{text}"
            );
        }
        for nothing in [
            "",
            "0",
            "infinity",
            "[not set]",
            "-3s",
            "5 parsecs",
            "1.s2",
            ".5s",
        ] {
            assert_eq!(read_span(nothing), None, "{nothing}");
        }
        assert_eq!(
            read_armed("NextElapseUSecMonotonic=2min\nActiveState=active\n"),
            Armed::At(Duration::from_secs(120))
        );
        for not in [
            "NextElapseUSecMonotonic=infinity\nActiveState=active\n",
            "NextElapseUSecMonotonic=2min\nActiveState=inactive\n",
            "",
        ] {
            assert!(matches!(read_armed(not), Armed::NotWaiting(_)), "{not}");
        }
    }

    #[test]
    fn only_a_unit_of_the_hub_is_given_a_deadline() {
        use openseat_types::id::{BuildId, InstanceId};
        let prefix = Prefix::default();
        let id = InstanceId::new();
        assert_eq!(
            unit_kind(&prefix, &prefix.run_unit(&id)),
            Some(UnitKind::Run(id.clone()))
        );
        assert_eq!(
            unit_kind(&prefix, &prefix.build_unit(BuildId::new())),
            Some(UnitKind::Build)
        );
        assert_eq!(
            unit_kind(&prefix, &prefix.instance_unit(&id)),
            Some(UnitKind::Instance)
        );
        for refused in [
            "sshd.service",
            "openseat-r-.service",
            "openseat-r-a/../b.service",
            "openseat-r-abcdefghijkl.timer",
            "openseat-r-ab cd.service",
            "openseat-x-abc.service",
            "",
        ] {
            assert_eq!(unit_kind(&prefix, refused), None, "{refused:?}");
        }
    }

    /// C156(3): a unit of another prefix is given no deadline, whichever
    /// way round.
    #[test]
    fn a_unit_of_another_prefix_is_given_no_deadline() {
        use openseat_types::id::{BuildId, InstanceId};
        let (default, one, two) = (
            Prefix::default(),
            Prefix::new(Some("t")).unwrap(),
            Prefix::new(Some("hostile")).unwrap(),
        );
        let id = InstanceId::new();
        let prefixes = [&default, &one, &two];
        for own in prefixes {
            let names = [
                own.run_unit(&id),
                own.instance_unit(&id),
                own.build_unit(BuildId::new()),
            ];
            for name in &names {
                assert!(unit_kind(own, name).is_some(), "{name}");
                for other in prefixes.into_iter().filter(|other| *other != own) {
                    assert_eq!(unit_kind(other, name), None, "{name} for {}", other.name());
                }
            }
        }
    }

    #[test]
    fn a_command_that_does_not_answer_is_killed_and_the_arming_fails() {
        let started = std::time::Instant::now();
        let hung = run_limited(Command::new("sleep").arg("30"), Duration::from_millis(300));
        assert!(hung.unwrap_err().contains("did not answer"));
        assert!(started.elapsed() < Duration::from_secs(10));
        // One that answers gives its status and output.
        let (status, text) = run_limited(
            Command::new("sh").args(["-c", "echo active"]),
            Duration::from_secs(10),
        )
        .unwrap();
        assert!(status.success());
        assert_eq!(text, b"active\n");
    }

    /// [C154(4)] A grandchild that keeps the pipe open does not hold the
    /// call after its child has ended: the output is read without a thread
    /// that waits for the pipe's end.
    #[test]
    fn a_grandchild_holding_the_pipe_does_not_hold_the_call() {
        let started = std::time::Instant::now();
        let (status, text) = run_limited(
            Command::new("sh").args(["-c", "sleep 30 & echo $!; exit 0"]),
            Duration::from_secs(5),
        )
        .unwrap();
        let took = started.elapsed();
        // Not left behind.
        let pid = String::from_utf8_lossy(&text).trim().to_owned();
        let _ = Command::new("kill").arg(&pid).status();
        assert!(status.success());
        assert!(took < Duration::from_secs(2), "{took:?}");
        assert!(pid.parse::<u32>().is_ok(), "{pid:?}");
    }

    /// [C154(3)] The sum of the clock and what is left is rounded up as
    /// one: a deadline 30.5 s on a clock at 10.9 s is armed for second 31.
    #[test]
    fn the_timer_is_armed_for_the_second_after_the_deadline_never_before() {
        let now = Duration::from_millis(10_900);
        let left = time_left(30_500, 10_900);
        assert_eq!(on_timer_clock(now, left), 31);
        assert_eq!(
            on_timer_clock(Duration::from_secs(10), Duration::from_secs(20)),
            30
        );
    }

    /// A request has one budget: what the wait and each command use comes
    /// out of it, and when it is spent the request fails.
    #[test]
    fn a_request_that_spent_its_budget_fails_and_each_command_gets_what_is_left() {
        let budget = Budget::new(Duration::from_millis(200));
        assert!(budget.cap(Duration::from_secs(20)).unwrap() <= Duration::from_millis(200));
        std::thread::sleep(Duration::from_millis(250));
        assert!(budget.cap(Duration::from_secs(20)).is_err());
    }

    #[test]
    fn the_locks_of_units_are_not_kept_after_their_armings() {
        let host = Fake {
            now: Duration::from_secs(5),
            ..Fake::default()
        };
        for n in 0..50 {
            arm_deadline(&host, &format!("openseat-r-9-{n}.service"), 0, vec![]).unwrap();
        }
        // Other tests may arm at the same time: only those of this test's
        // names are looked for.
        let kept = UNIT_SLOTS
            .lock()
            .unwrap()
            .keys()
            .filter(|k| k.starts_with("openseat-r-9-"))
            .count();
        assert_eq!(kept, 0);
    }

    #[test]
    fn only_a_timer_with_a_lower_generation_is_older() {
        let prefix = "dl-openseat-r-1-7-";
        let keep = "dl-openseat-r-1-7-50.timer";
        assert!(is_older_timer(prefix, "dl-openseat-r-1-7-49.timer", keep));
        assert!(!is_older_timer(prefix, "dl-openseat-r-1-7-50.timer", keep));
        assert!(!is_older_timer(prefix, "dl-openseat-r-1-7-51.timer", keep));
        assert!(!is_older_timer(prefix, "dl-openseat-r-1-7-x.timer", keep));
        // Digits only: `parse` would take a sign.
        assert!(!is_older_timer(prefix, "dl-openseat-r-1-7-+3.timer", keep));
        assert!(!is_older_timer(prefix, "dl-openseat-r-1-7-.timer", keep));
        assert!(!is_older_timer(prefix, "dl-openseat-r-1-8-1.timer", keep));
    }

    /// L1: two armings of one unit in the same instant get two names; the
    /// second timer is not refused for the name of the first.
    #[test]
    fn two_armings_in_the_same_instant_get_two_timer_names() {
        use std::sync::atomic::{AtomicU64, Ordering};
        let last = AtomicU64::new(0);
        let at = Duration::from_secs(1_000);
        let first = next_generation(at, &last);
        let second = next_generation(at, &last);
        let third = next_generation(at, &last);
        assert!(first < second && second < third, "{first} {second} {third}");
        assert_ne!(
            timer_unit("openseat-r-1.service", first),
            timer_unit("openseat-r-1.service", second)
        );
        // A later clock is the number: it follows the clock where it can.
        let later = next_generation(Duration::from_secs(2_000), &last);
        assert_eq!(later, 2_000_000_000);
        assert_eq!(last.load(Ordering::SeqCst), later);
    }

    /// L7: the helper's rule and the protocol's rule of what a unit of the
    /// Hub is are one: every name the protocol takes has a kind, and no
    /// name it refuses has one.
    #[test]
    fn the_helper_and_the_protocol_agree_on_what_a_unit_of_the_hub_is() {
        use openseat_types::id::{BuildId, InstanceId};
        let prefix = Prefix::default();
        let ids = InstanceId::new();
        for taken in [
            prefix.run_unit(&ids),
            prefix.instance_unit(&ids),
            prefix.build_unit(BuildId::new()),
        ] {
            assert!(prefix.is_hub_unit(&taken), "{taken}");
            assert!(unit_kind(&prefix, &taken).is_some(), "{taken}");
        }
        for name in [
            "openseat-r-abcdefghijkl.service",
            "openseat-i-ABCDEFGHIJKL.service",
            "openseat-b-0.service",
            "openseat-i-.service",
            "openseat-r-abcdefghijkl-.service",
            "dl-openseat-r-1-7.timer",
        ] {
            assert_eq!(
                prefix.is_hub_unit(name),
                unit_kind(&prefix, name).is_some(),
                "{name}"
            );
        }
    }
}
