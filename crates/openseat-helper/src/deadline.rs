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

use std::process::Command;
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

/// The kind of unit `name` is, if it is one the Hub made: `openseat-r-`,
/// `openseat-b-` or `openseat-i-`, an id of letters and digits, and
/// `.service`. Nothing else may be given a deadline.
pub fn unit_kind(name: &str) -> Option<UnitKind> {
    let stem = name.strip_suffix(".service")?;
    let (prefix, id) = [
        ("openseat-r-", 'r'),
        ("openseat-b-", 'b'),
        ("openseat-i-", 'i'),
    ]
    .iter()
    .find_map(|(prefix, kind)| Some((kind, stem.strip_prefix(prefix)?)))?;
    if id.is_empty() || !id.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return None;
    }
    match prefix {
        'r' => Some(UnitKind::Run(id.parse().ok()?)),
        'b' => Some(UnitKind::Build),
        _ => Some(UnitKind::Instance),
    }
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
pub trait TimerHost {
    /// Now on the clock the base's timer counts on.
    fn timer_now(&self) -> Duration;
    /// A new number for this service's next timer.
    fn generation(&self, service: &str) -> u64;
    /// Starts the timer and returns once it is active.
    fn start_timer(&self, plan: &TimerPlan) -> Result<(), String>;
    /// Stops every earlier timer of `service`, leaving `keep`.
    fn stop_earlier(&self, service: &str, keep: &str) -> Result<(), String>;
}

/// Arms the deadline. This is the one function the trial of C91 changes.
pub fn arm_deadline(
    host: &dyn TimerHost,
    service: &str,
    left: Duration,
    program: Vec<String>,
) -> Result<(), String> {
    let plan = timer_plan(
        service,
        host.timer_now(),
        left,
        host.generation(service),
        program,
    );
    host.start_timer(&plan)?;
    host.stop_earlier(service, &plan.unit)?;
    Ok(())
}

/// The service manager on this host: `systemd-run`, then `systemctl`.
pub struct SystemdTimers;

impl TimerHost for SystemdTimers {
    fn timer_now(&self) -> Duration {
        monotonic_now()
    }

    fn generation(&self, service: &str) -> u64 {
        // The seconds on the timer's clock, so a second arming in the
        // same second still gets a later name.
        monotonic_now()
            .as_secs()
            .saturating_mul(1000)
            .saturating_add(u64::from(service.len() as u16))
    }

    fn start_timer(&self, plan: &TimerPlan) -> Result<(), String> {
        let status = Command::new("systemd-run")
            .args(systemd_run_args(plan))
            .status()
            .map_err(|e| format!("cannot run systemd-run: {e}"))?;
        if !status.success() {
            return Err(format!("systemd-run did not arm the timer `{}`", plan.unit));
        }
        let shown = Command::new("systemctl")
            .args(["show", "--property=ActiveState", "--value", &plan.unit])
            .output()
            .map_err(|e| format!("cannot ask systemd about `{}`: {e}", plan.unit))?;
        let state = String::from_utf8_lossy(&shown.stdout);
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
        let listed = Command::new("systemctl")
            .args([
                "list-units",
                "--all",
                "--type=timer",
                "--no-legend",
                "--plain",
                &format!("{prefix}*"),
            ])
            .output()
            .map_err(|e| format!("cannot list the deadline timers: {e}"))?;
        if !listed.status.success() {
            return Err("systemd did not list the deadline timers".to_owned());
        }
        let text = String::from_utf8_lossy(&listed.stdout);
        for line in text.lines() {
            let Some(name) = line.split_whitespace().next() else {
                continue;
            };
            if name == keep || !name.starts_with(&prefix) {
                continue;
            }
            let stopped = Command::new("systemctl")
                .args(["stop", name])
                .status()
                .map_err(|e| format!("cannot stop the timer `{name}`: {e}"))?;
            if !stopped.success() {
                return Err(format!("systemd did not stop the timer `{name}`"));
            }
        }
        Ok(())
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
        assert_eq!(
            unit_kind("openseat-r-abcdefghijkl.service"),
            Some(UnitKind::Run("abcdefghijkl".parse().unwrap()))
        );
        assert_eq!(
            unit_kind("openseat-b-abcdefghijkl.service"),
            Some(UnitKind::Build)
        );
        assert_eq!(
            unit_kind("openseat-i-abcdefghijkl.service"),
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
            assert_eq!(unit_kind(refused), None, "{refused:?}");
        }
    }
}
