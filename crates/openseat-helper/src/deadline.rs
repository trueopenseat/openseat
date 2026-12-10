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

use std::collections::BTreeMap;
use std::process::Command;
use std::sync::{Arc, Mutex};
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
/// base arms the timer. A fraction of a second left rounds up, so the
/// timer does not fire early.
pub fn on_timer_clock(timer_now: Duration, time_left: Duration) -> u64 {
    let extra = u64::from(time_left.subsec_nanos() > 0);
    timer_now
        .as_secs()
        .saturating_add(time_left.as_secs())
        .saturating_add(extra)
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

/// The kind of unit `name` is, if it is one the Hub made. The rule of
/// what a unit of the Hub is stays in one place, `is_hub_unit` of the
/// protocol, which the request is checked with before it gets here: a
/// name that one takes and this refuses would be a deadline that is
/// never armed (L7 of the review). Nothing else may be given a deadline.
pub fn unit_kind(name: &str) -> Option<UnitKind> {
    if !openseat_types::helper_protocol::is_hub_unit(name) {
        return None;
    }
    let stem = name.strip_suffix(".service")?;
    if let Some(id) = stem.strip_prefix("openseat-r-") {
        return Some(UnitKind::Run(id.parse().ok()?));
    }
    if stem.starts_with("openseat-b-") {
        return Some(UnitKind::Build);
    }
    stem.starts_with("openseat-i-")
        .then_some(UnitKind::Instance)
}

/// What the base asks systemd to run. The trial replaces the caller, not
/// these arguments, when it chooses another mechanism.
pub struct TimerPlan {
    pub unit: String,
    pub on_boot_secs: u64,
    pub service: String,
    /// What the timer starts: the helper's program `deadline` (C101), which
    /// makes the mark beside a run's result and then stops the unit.
    pub program: Vec<String>,
}

/// What the timer of `service` starts: this program's `deadline` command,
/// with the run's result directory, or `-` for a unit that is no run's.
pub fn deadline_program(helper: &str, service: &str, result_dir: Option<&str>) -> Vec<String> {
    vec![
        helper.to_owned(),
        crate::run::DEADLINE_COMMAND.to_owned(),
        service.to_owned(),
        result_dir.unwrap_or("-").to_owned(),
    ]
}

pub fn timer_plan(
    service: &str,
    timer_now: Duration,
    left: Duration,
    generation: u64,
    program: Vec<String>,
) -> TimerPlan {
    TimerPlan {
        unit: timer_unit(service, generation),
        on_boot_secs: on_timer_clock(timer_now, left),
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
        format!("--on-boot={}s", plan.on_boot_secs),
        "--timer-property=AccuracySec=100ms".to_owned(),
        format!("--timer-property=BindsTo={}", plan.service),
        format!("--timer-property=After={}", plan.service),
    ];
    args.extend(plan.program.iter().cloned());
    args
}

/// What [`arm_deadline`] needs from the service manager.
pub trait TimerHost: Send + Sync {
    /// Now on the clock the base's timer counts on.
    fn timer_now(&self) -> Duration;
    /// A new number for this service's next timer.
    fn generation(&self, service: &str) -> u64;
    /// Starts the timer and returns once it is active.
    fn start_timer(&self, plan: &TimerPlan) -> Result<(), String>;
    /// Stops every timer of `service` that is older than `keep` (its
    /// generation is lower), leaving `keep` and any newer one.
    fn stop_earlier(&self, service: &str, keep: &str) -> Result<(), String>;
}

/// Arms the deadline. This is the one function the trial of C91 changes.
///
/// One deadline of a unit is armed at a time: the helper serves each
/// connection on a thread of its own, and two armings of a unit that
/// overlapped could each stop the other's timer and leave none (C151(3)).
/// Armings of other units do not wait for it (C153(3)).
pub fn arm_deadline(
    host: &dyn TimerHost,
    service: &str,
    left: Duration,
    program: Vec<String>,
) -> Result<(), String> {
    let lock = UnitLock::of(service);
    let armed = {
        // A panic in an earlier arming leaves nothing half-done that the
        // next one cannot see, so a poisoned lock is taken as it is.
        let _one_at_a_time = lock.0.lock().unwrap_or_else(|e| e.into_inner());
        let plan = timer_plan(
            service,
            host.timer_now(),
            left,
            host.generation(service),
            program,
        );
        host.start_timer(&plan)
            .and_then(|()| host.stop_earlier(service, &plan.unit))
    };
    lock.release(service);
    armed
}

/// The lock of one unit's arming. The map holds a lock only while some
/// arming of its unit holds or waits for it, so it does not grow.
struct UnitLock(Arc<Mutex<()>>);

static UNIT_LOCKS: Mutex<BTreeMap<String, Arc<Mutex<()>>>> = Mutex::new(BTreeMap::new());

impl UnitLock {
    fn of(service: &str) -> Self {
        let mut map = UNIT_LOCKS.lock().unwrap_or_else(|e| e.into_inner());
        Self(Arc::clone(map.entry(service.to_owned()).or_default()))
    }

    /// Takes the unit's entry out of the map when nobody else has it.
    fn release(self, service: &str) {
        let mut map = UNIT_LOCKS.lock().unwrap_or_else(|e| e.into_inner());
        // The map's own and this one.
        if Arc::strong_count(&self.0) == 2 {
            map.remove(service);
        }
    }
}

/// How many unit locks are kept now. For tests.
pub fn unit_locks_kept() -> usize {
    UNIT_LOCKS.lock().unwrap_or_else(|e| e.into_inner()).len()
}

/// The longest any command of the arming may take. The timers are
/// started and listed by systemd, which answers in a moment; one that does
/// not answer ends the request with an error, and the earlier timer stands.
pub const COMMAND_LIMIT: Duration = Duration::from_secs(20);

/// Runs `command` and returns its status and standard output. After
/// `limit` the child is killed and an error is returned.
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
    let reader = std::thread::spawn(move || {
        let mut text = Vec::new();
        if let Some(out) = out.as_mut() {
            let _ = out.read_to_end(&mut text);
        }
        text
    });
    let started = std::time::Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if started.elapsed() < limit => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                // The reader ends with the pipe's last writer; not waited
                // for, in case a grandchild keeps it.
                return Err(format!(
                    "`{}` did not answer within {} s",
                    command.get_program().to_string_lossy(),
                    limit.as_secs().max(1)
                ));
            }
            Err(e) => return Err(format!("cannot wait for a command: {e}")),
        }
    };
    let text = reader.join().unwrap_or_default();
    Ok((status, text))
}

/// The service manager on this host: `systemd-run`, then `systemctl`.
pub struct SystemdTimers;

impl TimerHost for SystemdTimers {
    fn timer_now(&self) -> Duration {
        monotonic_now()
    }

    fn generation(&self, _service: &str) -> u64 {
        next_generation(monotonic_now(), &LAST_GENERATION)
    }

    fn start_timer(&self, plan: &TimerPlan) -> Result<(), String> {
        let (status, _) = run_limited(
            Command::new("systemd-run").args(systemd_run_args(plan)),
            COMMAND_LIMIT,
        )?;
        if !status.success() {
            return Err(format!("systemd-run did not arm the timer `{}`", plan.unit));
        }
        let (_, shown) = run_limited(
            Command::new("systemctl").args([
                "show",
                "--property=ActiveState",
                "--value",
                &plan.unit,
            ]),
            COMMAND_LIMIT,
        )?;
        let state = String::from_utf8_lossy(&shown);
        if state.trim() == "active" {
            Ok(())
        } else {
            Err(format!(
                "the timer `{}` is not active ({})",
                plan.unit,
                state.trim()
            ))
        }
    }

    fn stop_earlier(&self, service: &str, keep: &str) -> Result<(), String> {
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
            COMMAND_LIMIT,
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
                COMMAND_LIMIT,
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

    struct Fake {
        now: Duration,
        started: std::sync::Mutex<Vec<String>>,
        stopped: std::sync::Mutex<Vec<String>>,
    }

    impl TimerHost for Fake {
        fn timer_now(&self) -> Duration {
            self.now
        }
        fn generation(&self, _service: &str) -> u64 {
            7
        }
        fn start_timer(&self, plan: &TimerPlan) -> Result<(), String> {
            self.started.lock().unwrap().push(plan.unit.clone());
            Ok(())
        }
        fn stop_earlier(&self, _service: &str, keep: &str) -> Result<(), String> {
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
        let program = deadline_program("/usr/lib/openseat/helper", "openseat-r-1.service", None);
        let plan = timer_plan(
            "openseat-r-1.service",
            now,
            Duration::from_secs(30),
            7,
            program,
        );
        assert_eq!(plan.unit, "dl-openseat-r-1-7.timer");
        assert_eq!(plan.on_boot_secs, 130);
        let args = systemd_run_args(&plan);
        assert!(args.iter().any(|a| a == "--on-boot=130s"));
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
        let program = deadline_program("/h", "openseat-r-abc.service", Some("/run/x/r/abc/result"));
        assert_eq!(program[3], "/run/x/r/abc/result");
    }

    #[test]
    fn arming_starts_the_new_timer_before_it_stops_the_earlier_ones() {
        let host = Fake {
            now: Duration::from_secs(10),
            started: std::sync::Mutex::new(Vec::new()),
            stopped: std::sync::Mutex::new(Vec::new()),
        };
        arm_deadline(
            &host,
            "openseat-i-1.service",
            Duration::from_secs(5),
            deadline_program("/h", "openseat-i-1.service", None),
        )
        .unwrap();
        let started = host.started.lock().unwrap().clone();
        let stopped = host.stopped.lock().unwrap().clone();
        assert_eq!(started, vec!["dl-openseat-i-1-7.timer".to_owned()]);
        assert_eq!(stopped, started);
    }

    #[test]
    fn only_a_unit_of_the_hub_is_given_a_deadline() {
        use openseat_types::id::{BuildId, InstanceId};
        use openseat_types::paths::{build_unit, instance_unit, run_unit};
        let id = InstanceId::new();
        assert_eq!(unit_kind(&run_unit(&id)), Some(UnitKind::Run(id.clone())));
        assert_eq!(
            unit_kind(&build_unit(BuildId::new())),
            Some(UnitKind::Build)
        );
        assert_eq!(unit_kind(&instance_unit(&id)), Some(UnitKind::Instance));
        for refused in [
            "sshd.service",
            "openseat-r-.service",
            "openseat-r-a/../b.service",
            "openseat-r-abcdefghijkl.timer",
            "openseat-r-ab cd.service",
            "openseat-x-abc.service",
            "",
        ] {
            assert_eq!(unit_kind(refused), None, "{refused:?}");
        }
    }

    /// L1: two armings of one unit in the same instant get two names; the
    /// second timer is not refused for the name of the first.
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

    #[test]
    fn the_locks_of_units_are_not_kept_after_their_armings() {
        let host = Fake {
            now: Duration::from_secs(5),
            started: Default::default(),
            stopped: Default::default(),
        };
        for n in 0..50 {
            arm_deadline(
                &host,
                &format!("openseat-r-9-{n}.service"),
                Duration::from_secs(5),
                vec![],
            )
            .unwrap();
        }
        // Other tests may arm at the same time: only those of this test's
        // names are looked for.
        let kept = UNIT_LOCKS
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
        use openseat_types::helper_protocol::is_hub_unit;
        use openseat_types::id::{BuildId, InstanceId};
        use openseat_types::paths::{build_unit, instance_unit, run_unit};
        let ids = InstanceId::new();
        for taken in [
            run_unit(&ids),
            instance_unit(&ids),
            build_unit(BuildId::new()),
        ] {
            assert!(is_hub_unit(&taken), "{taken}");
            assert!(unit_kind(&taken).is_some(), "{taken}");
        }
        for name in [
            "openseat-r-abcdefghijkl.service",
            "openseat-i-ABCDEFGHIJKL.service",
            "openseat-b-0.service",
            "openseat-i-.service",
            "openseat-r-abcdefghijkl-.service",
            "dl-openseat-r-1-7.timer",
        ] {
            assert_eq!(is_hub_unit(name), unit_kind(name).is_some(), "{name}");
        }
    }
}
