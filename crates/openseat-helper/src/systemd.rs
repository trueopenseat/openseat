//! Starting, stopping and listing units: the only code that talks to
//! systemd.
//!
//! `Systemd` is the small interface the rest of the helper uses. `Bus`
//! implements it over D-Bus, calling `org.freedesktop.systemd1.Manager`
//! directly. `fake::FakeSystemd` records what it is asked, for tests.
//!
//! `Bus` was run against systemd 255 (Ubuntu 24.04), 252 (Rocky Linux 9)
//! and 257 (Debian 13): every call below is used by
//! `tests/host_systemd.rs`. It reads the version once and starts units
//! with the properties that version knows (`unit::for_systemd`). Found
//! there and fixed here:
//! `StartTransientUnit` only queues a start, so `Bus::start` waits until
//! the unit's first program runs or systemd failed to set the unit up.

use crate::unit::{Handles, Unit, render};
use openseat_types::helper_protocol::{UnitInfo, UnitState, stop_wait};
use openseat_types::paths::Prefix;
use std::collections::HashMap;
use std::time::{Duration, Instant, SystemTime};
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

/// Why systemd did not do what was asked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SystemdError {
    /// There is no such unit.
    NotFound(String),
    Failed(String),
}

impl std::fmt::Display for SystemdError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SystemdError::NotFound(m) | SystemdError::Failed(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for SystemdError {}

pub type Result<T> = std::result::Result<T, SystemdError>;

/// What systemd knows about one unit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnitRecord {
    pub info: UnitInfo,
    /// The numeric user the unit runs as, when it has one.
    pub uid: Option<u32>,
    /// The unit has the mark of one whose programs have the filter of
    /// `project_filter` (`unit::PROJECT_FILTER_MARK`).
    pub keeps_projects: bool,
    /// The unit is stopping or stopped without a failure, and no job is
    /// queued for it: it is on its way out of systemd's list (a stopped
    /// unit stays loaded for a moment while something refers to it).
    pub settling: bool,
    /// systemd's own word for how the unit ended (`Result`: `success`,
    /// `exit-code`, `signal`, `timeout`, `oom-kill`, ...); the first
    /// failure is the one kept. Empty when systemd gave none.
    pub result: String,
    /// How the unit's last `ExecStopPost` step ended, as systemd gives it
    /// for the step's last run: the code (1 exited, 2 killed, 3 dumped
    /// core) and the exit status or signal. `None` when the step has not
    /// run or has not ended.
    pub stop_post: Option<(i32, i32)>,
    /// systemd's own times of the unit, for whether its time limit ended
    /// its program.
    pub times: UnitTimes,
}

/// The times systemd keeps for a unit, in microseconds of the monotonic
/// clock. 0 is what systemd gives for a time it does not have.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UnitTimes {
    /// When the unit last became active (`ActiveEnterTimestampMonotonic`).
    /// systemd counts `RuntimeMaxUSec` from there.
    pub active_enter: u64,
    /// When the main program exited (`ExecMainExitTimestampMonotonic`).
    pub main_exit: u64,
    /// The unit's run-time limit (`RuntimeMaxUSec`), as the helper set it;
    /// `u64::MAX` is none.
    pub runtime_max: u64,
}

impl UnitTimes {
    /// Whether the main program exited at or after the unit's run-time
    /// limit. With systemd's word `timeout`, the limit ended it, whatever
    /// its exit says (`run::from_record`). An error says which time
    /// systemd did not give.
    pub fn ended_at_limit(&self) -> std::result::Result<bool, String> {
        if self.active_enter == 0 {
            return Err("systemd gave no time at which the unit became active".to_owned());
        }
        if self.main_exit == 0 {
            return Err("systemd gave no time at which the program exited".to_owned());
        }
        if self.runtime_max == 0 {
            return Err("systemd gave no run-time limit of the unit".to_owned());
        }
        Ok(self.runtime_max != u64::MAX
            && self.main_exit >= self.active_enter.saturating_add(self.runtime_max))
    }
}

pub const SIGTERM: i32 = 15;

/// What `list` asks systemd for: the instances and builds of `prefix`
/// (C156(3)); a unit of another prefix does not match.
pub fn list_patterns(prefix: &Prefix) -> [String; 2] {
    [prefix.kind_pattern('i'), prefix.kind_pattern('b')]
}

/// What `every_unit` asks systemd for: every service whose name starts as
/// the helper names every unit it starts. A unit of a kind added later is
/// covered without a change here; the test stand-in refuses to start a
/// unit this does not match, so a kind named otherwise fails every test
/// that starts it.
pub const UNITS_PATTERN: &str = "openseat-*.service";

/// Whether `name` matches a systemd unit pattern of the forms used here:
/// text with `*` standing for any run of characters.
pub fn matches_pattern(pattern: &str, name: &str) -> bool {
    let mut parts = pattern.split('*');
    let Some(first) = parts.next() else {
        return pattern == name;
    };
    let Some(mut rest) = name.strip_prefix(first) else {
        return false;
    };
    let parts: Vec<&str> = parts.collect();
    let Some((last, middle)) = parts.split_last() else {
        return rest.is_empty();
    };
    for part in middle {
        match rest.find(part) {
            Some(at) => rest = &rest[at + part.len()..],
            None => return false,
        }
    }
    rest.len() >= last.len() && rest.ends_with(last)
}

/// What the helper needs from systemd.
pub trait Systemd: Send + Sync {
    /// Starts a transient unit. `handles` are the open files its
    /// descriptor properties stand for.
    fn start(&self, unit: &Unit, handles: Handles<'_>) -> Result<()>;
    /// Sends a signal to every process of a unit.
    fn signal(&self, unit: &str, signal: i32) -> Result<()>;
    /// Stops a unit: systemd asks, then kills after the unit's own stop
    /// time-out.
    fn stop(&self, unit: &str) -> Result<()>;
    /// Forgets a failed unit.
    fn reset_failed(&self, unit: &str) -> Result<()>;
    /// One unit, or `None` when systemd does not know it.
    fn status(&self, unit: &str) -> Result<Option<UnitRecord>>;
    /// The Hub's instance and build units ([`list_patterns`]), and no
    /// other: what the Hub is answered when it asks for its units.
    fn list(&self) -> Result<Vec<UnitRecord>>;
    /// Every unit the helper may have started ([`UNITS_PATTERN`]): of any
    /// kind (instance, build, run, probe, network, and any kind added
    /// later) and in any state systemd still knows it in, an exited or
    /// failed one included, each with the user it runs as. What decides
    /// whether a space's user is in use (C117).
    fn every_unit(&self) -> Result<Vec<UnitRecord>>;
    /// The control group of a unit, or `None` when systemd does not know
    /// the unit.
    fn control_group(&self, unit: &str) -> Result<Option<String>>;
    /// The network units systemd knows (see `unit::network`): the name and
    /// the description of each.
    fn networks(&self) -> Result<Vec<(String, String)>>;
    /// The last lines the programs of `unit` wrote to the journal since
    /// `since`, oldest first: what `pasta` said before its unit failed.
    /// Empty where the journal cannot be read.
    fn journal(&self, unit: &str, since: SystemTime) -> Vec<String>;
}

/// The program that reads the journal.
pub const JOURNALCTL: &str = "/usr/bin/journalctl";

/// How many lines of a unit's journal `journal` returns at most, and how
/// long each may be.
pub const JOURNAL_LINES: usize = 20;
const JOURNAL_LINE_BYTES: usize = 500;

/// The lines of `journalctl --output=cat`: the last `JOURNAL_LINES`, each
/// cut to a length that fits in a message. A control character becomes
/// `?`: the lines are shown on an operator's terminal, and a process of
/// the unit wrote them.
pub fn journal_lines(output: &[u8]) -> Vec<String> {
    let text = String::from_utf8_lossy(output);
    let lines: Vec<String> = text
        .lines()
        .map(str::trim_end)
        .filter(|line| !line.is_empty())
        .map(|line| {
            let mut end = line.len().min(JOURNAL_LINE_BYTES);
            while !line.is_char_boundary(end) {
                end -= 1;
            }
            line[..end]
                .chars()
                .map(|c| if c.is_control() { '?' } else { c })
                .collect()
        })
        .collect();
    let skip = lines.len().saturating_sub(JOURNAL_LINES);
    lines.into_iter().skip(skip).collect()
}

/// Reads what the processes of `unit` logged since `since`. The match is
/// `_SYSTEMD_UNIT`, so systemd's own lines about the unit are not among
/// them. The helper runs as root and may read the journal; nothing is
/// written.
fn read_journal(unit: &str, since: SystemTime) -> Vec<String> {
    let seconds = since
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default();
    let child = std::process::Command::new(JOURNALCTL)
        .args([
            "--no-pager".to_owned(),
            "--quiet".to_owned(),
            "--output=cat".to_owned(),
            format!("--lines={JOURNAL_LINES}"),
            format!("--since=@{seconds}"),
            format!("_SYSTEMD_UNIT={unit}"),
        ])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn();
    let Ok(mut child) = child else {
        return Vec::new();
    };
    // A journal that is slow to read must not hold the request: the
    // program is ended after `JOURNAL_WAIT` and nothing is quoted. So it
    // is too when it writes more than the pipe holds, which lines of
    // ordinary length do not.
    let deadline = Instant::now() + JOURNAL_WAIT;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Vec::new();
            }
        }
    }
    match child.wait_with_output() {
        Ok(output) if output.status.success() => journal_lines(&output.stdout),
        _ => Vec::new(),
    }
}

/// How long `journalctl` is given.
const JOURNAL_WAIT: Duration = Duration::from_secs(2);

fn running(state: UnitState) -> bool {
    matches!(state, UnitState::Activating | UnitState::Active)
}

/// Stops a unit: asks its processes to end, waits up to `grace` for them
/// to do so, then has systemd end what is left and forgets the unit.
/// `poll` is how often the unit is looked at while waiting.
pub fn stop_with_grace(
    systemd: &dyn Systemd,
    prefix: &Prefix,
    unit: &str,
    grace: Duration,
    poll: Duration,
) -> Result<()> {
    let Some(record) = systemd.status(unit)? else {
        return Err(SystemdError::NotFound(format!("there is no unit `{unit}`")));
    };
    if running(record.info.state) && !grace.is_zero() {
        // A unit whose processes are already gone has nothing to signal.
        let _ = systemd.signal(unit, SIGTERM);
        let deadline = Instant::now() + grace;
        loop {
            match systemd.status(unit)? {
                Some(record) if running(record.info.state) => {}
                _ => break,
            }
            if Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(poll.min(deadline.saturating_duration_since(Instant::now())));
        }
    }
    match systemd.stop(unit) {
        Ok(()) | Err(SystemdError::NotFound(_)) => {}
        Err(e) => return Err(e),
    }
    // The longest systemd can take to stop the unit, and a margin
    // (`stop_wait` says what systemd does with the unit's stop time). The
    // Hub's client allows this, the grace and the rest of the request.
    let wait = stop_wait(prefix, unit);
    let deadline = Instant::now() + wait;
    loop {
        match systemd.status(unit)? {
            Some(record) if running(record.info.state) => {}
            _ => break,
        }
        if Instant::now() >= deadline {
            return Err(SystemdError::Failed(format!(
                "`{unit}` is still running {wait:?} after systemd was told to stop it"
            )));
        }
        std::thread::sleep(poll);
    }
    // A unit that ended with a failure stays known until it is reset. A
    // run's unit is not reset here: systemd's record of it may be the only
    // record of how the run ended, when its result was not written
    // (C128(3)). `finish_run` resets it once the end is recorded, and
    // `remove_run` in any case.
    if !prefix.is_run_unit(unit) {
        let _ = systemd.reset_failed(unit);
    }
    Ok(())
}

/// The state of a service from systemd's `ActiveState` and `SubState`,
/// and whether systemd holds a job for the unit (its `Job` property).
///
/// `StartTransientUnit` only queues the start, and systemd runs queued
/// jobs when it has nothing else to do. Asked before that, it calls the
/// unit `inactive`, exactly as it calls one that has ended. Only the
/// queued job tells the two apart: a unit that waits for its start has
/// not run yet, and is starting.
pub fn unit_state(active: &str, sub: &str, job_queued: bool) -> UnitState {
    match (active, sub) {
        ("activating", _) => UnitState::Activating,
        ("inactive", _) if job_queued => UnitState::Activating,
        // `RemainAfterExit` keeps a unit active after its program ended.
        ("active", "exited") | ("inactive", _) => UnitState::Exited,
        ("failed", _) => UnitState::Failed,
        // `active`, `reloading`, `deactivating`, and anything a later
        // systemd adds: something may still be running.
        _ => UnitState::Active,
    }
}

/// Whether a unit in `active` state is on its way out of systemd's list:
/// stopping, or stopped without a failure and with no job queued. A unit
/// that is stopping always has a job, its stop job (or a restart), and
/// the job's kind is not among the unit's properties: it counts as
/// settling either way, as "busy" only says to ask again, and a unit
/// that comes back is refused when it is asked again (C121 (5)).
pub fn settling(active: &str, job_queued: bool) -> bool {
    match active {
        "deactivating" => true,
        "inactive" => !job_queued,
        _ => false,
    }
}

/// What the helper reports about a service, from its properties.
/// `main_code` is systemd's `ExecMainCode`: 1 when the program exited, 2
/// or 3 when a signal ended it. `job_queued`: see `unit_state`.
pub fn unit_info(
    unit: &str,
    active: &str,
    sub: &str,
    job_queued: bool,
    result: &str,
    main_code: i32,
    main_status: i32,
) -> UnitInfo {
    let state = unit_state(active, sub, job_queued);
    let ended = matches!(state, UnitState::Exited | UnitState::Failed);
    UnitInfo {
        unit: unit.to_owned(),
        state,
        exit_code: (ended && main_code == 1).then_some(main_status),
        signal: (ended && matches!(main_code, 2 | 3)).then_some(main_status),
        oom_killed: result == "oom-kill",
    }
}

/// The control group of a service. systemd reports none once the unit's
/// last process ended; the group it had then follows from its slice, when
/// that is a top-level slice such as `system.slice`.
pub fn control_group_of(unit: &str, reported: &str, slice: &str) -> String {
    if !reported.is_empty() {
        return reported.to_owned();
    }
    let top_level = slice.ends_with(".slice") && !slice.contains(['-', '/']);
    if top_level {
        format!("/{slice}/{unit}")
    } else {
        String::new()
    }
}

const DESTINATION: &str = "org.freedesktop.systemd1";
const MANAGER_PATH: &str = "/org/freedesktop/systemd1";
const MANAGER: &str = "org.freedesktop.systemd1.Manager";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
const NO_SUCH_UNIT: &str = "org.freedesktop.systemd1.NoSuchUnit";

/// systemd over the system bus.
pub struct Bus {
    connection: zbus::blocking::Connection,
    /// The running systemd's version, read once: units are built for it.
    version: u32,
    /// The one prefix the helper owns: what it lists is its own.
    prefix: Prefix,
}

impl Bus {
    /// Connects, and learns which systemd this is. Fails on one older
    /// than `unit::MINIMUM_SYSTEMD`.
    pub fn connect(prefix: Prefix) -> Result<Self> {
        let connection = zbus::blocking::Connection::system().map_err(|e| {
            SystemdError::Failed(format!(
                "cannot connect to the system bus: {e}. The helper needs systemd as the \
                 host's service manager"
            ))
        })?;
        let reply = connection
            .call_method(
                Some(DESTINATION),
                MANAGER_PATH,
                Some(PROPERTIES),
                "Get",
                &(MANAGER, "Version"),
            )
            .map_err(|e| bus_error("Get", &e))?;
        let text = match reply.body().deserialize::<OwnedValue>().as_deref() {
            Ok(Value::Str(text)) => text.to_string(),
            _ => String::new(),
        };
        if let Some(why) = crate::unit::systemd_too_old(&text) {
            return Err(SystemdError::Failed(why));
        }
        let version = crate::unit::systemd_version(&text).unwrap_or_default();
        Ok(Self {
            connection,
            version,
            prefix,
        })
    }

    /// The running systemd's version: 255 for `255.4-1ubuntu8`.
    pub fn version(&self) -> u32 {
        self.version
    }

    fn call<B>(&self, method: &str, body: &B) -> Result<zbus::Message>
    where
        B: serde::Serialize + zbus::zvariant::DynamicType,
    {
        self.connection
            .call_method(Some(DESTINATION), MANAGER_PATH, Some(MANAGER), method, body)
            .map_err(|e| bus_error(method, &e))
    }

    fn properties(&self, path: &OwnedObjectPath, interface: &str) -> Result<Props> {
        let reply = self
            .connection
            .call_method(
                Some(DESTINATION),
                path.as_str(),
                Some(PROPERTIES),
                "GetAll",
                &(interface,),
            )
            .map_err(|e| bus_error("GetAll", &e))?;
        reply
            .body()
            .deserialize::<HashMap<String, OwnedValue>>()
            .map(Props)
            .map_err(|e| SystemdError::Failed(format!("systemd's answer cannot be read: {e}")))
    }

    fn record(&self, unit: &str, path: &OwnedObjectPath) -> Result<UnitRecord> {
        let general = self.properties(path, "org.freedesktop.systemd1.Unit")?;
        let service = self.properties(path, "org.freedesktop.systemd1.Service")?;
        let active = general.text("ActiveState");
        Ok(UnitRecord {
            settling: settling(&active, general.job_queued()),
            info: unit_info(
                unit,
                &active,
                &general.text("SubState"),
                general.job_queued(),
                &service.text("Result"),
                service.number("ExecMainCode"),
                service.number("ExecMainStatus"),
            ),
            uid: service.text("User").parse().ok(),
            keeps_projects: service.text("SyslogIdentifier") == crate::unit::PROJECT_FILTER_MARK,
            result: service.text("Result"),
            stop_post: service.last_exit("ExecStopPost"),
            times: UnitTimes {
                active_enter: general.unsigned("ActiveEnterTimestampMonotonic"),
                main_exit: service.unsigned("ExecMainExitTimestampMonotonic"),
                runtime_max: service.unsigned("RuntimeMaxUSec"),
            },
        })
    }
}

/// How long systemd is given to set a unit's sandbox up and run its first
/// program.
const START_WAIT: Duration = Duration::from_secs(20);

/// What systemd's exit statuses from 200 on mean: the step of setting the
/// unit up that failed, before any program of the unit ran.
pub fn setup_failure(status: i32) -> Option<&'static str> {
    if !(200..=243).contains(&status) {
        return None;
    }
    Some(match status {
        200 => "changing to the working directory",
        203 => "running the program",
        208 | 209 => "opening standard input or output",
        214 | 216 | 217 => {
            "changing to the unit's user or group; the account of the unit user could not \
             be looked up. Check that `libnss-systemd` is installed (on RHEL the module is \
             part of `systemd`) and that `systemd` is listed for `passwd` and `group` in \
             /etc/nsswitch.conf"
        }
        218 => "dropping capabilities",
        219 => "attaching to the control group",
        225 => "opening the network namespace",
        226 => "making the filesystem view",
        227 => "setting no-new-privileges",
        228 => "installing the system-call filter",
        _ => "setting the unit up",
    })
}

impl Bus {
    /// Waits until a `Type=exec` unit has left `activating`: its first
    /// program runs, or systemd failed to set the unit up. `StartTransientUnit`
    /// only queues the start, so without this a unit whose sandbox cannot
    /// be made would be reported as started.
    fn wait_until_executed(&self, unit: &str) -> Result<()> {
        let deadline = Instant::now() + START_WAIT;
        loop {
            let Some(record) = self.status(unit)? else {
                // Gone already: it ran and was collected.
                return Ok(());
            };
            match record.info.state {
                UnitState::Activating => {}
                UnitState::Failed => {
                    if let Some(step) = record.info.exit_code.and_then(setup_failure) {
                        let _ = self.stop(unit);
                        let _ = self.reset_failed(unit);
                        return Err(SystemdError::Failed(format!(
                            "systemd could not start `{unit}`: it failed at {step} (status {})",
                            record.info.exit_code.unwrap_or_default()
                        )));
                    }
                    return Ok(());
                }
                UnitState::Active | UnitState::Exited => return Ok(()),
            }
            if Instant::now() >= deadline {
                return Err(SystemdError::Failed(format!(
                    "`{unit}` was still being set up after {START_WAIT:?}"
                )));
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Bus {
    /// Waits until a `Type=forking` unit is active: its program went to
    /// the background, which is how it says that it is ready. A unit that
    /// failed or is gone did not become ready.
    fn wait_until_ready(&self, unit: &str) -> Result<()> {
        let deadline = Instant::now() + START_WAIT + Duration::from_secs(5);
        loop {
            let state = self.status(unit)?.map(|record| record.info.state);
            match state {
                Some(UnitState::Active) => return Ok(()),
                Some(UnitState::Activating) => {}
                Some(UnitState::Failed | UnitState::Exited) | None => {
                    let _ = self.stop(unit);
                    let _ = self.reset_failed(unit);
                    return Err(SystemdError::Failed(format!(
                        "`{unit}` did not start; `journalctl -u {unit}` says why"
                    )));
                }
            }
            if Instant::now() >= deadline {
                let _ = self.stop(unit);
                return Err(SystemdError::Failed(format!(
                    "`{unit}` was still starting after {:?}",
                    START_WAIT + Duration::from_secs(5)
                )));
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

struct Props(HashMap<String, OwnedValue>);

impl Props {
    fn text(&self, name: &str) -> String {
        match self.0.get(name).map(|v| &**v) {
            Some(Value::Str(text)) => text.to_string(),
            _ => String::new(),
        }
    }

    /// Whether the unit's `Job` property, a job's number and path, names
    /// a job. systemd gives number 0 when there is none.
    fn job_queued(&self) -> bool {
        match self.0.get("Job").map(|v| &**v) {
            Some(Value::Structure(job)) => {
                matches!(job.fields().first(), Some(Value::U32(id)) if *id != 0)
            }
            _ => false,
        }
    }

    fn number(&self, name: &str) -> i32 {
        match self.0.get(name).map(|v| &**v) {
            Some(Value::I32(n)) => *n,
            _ => 0,
        }
    }

    /// The code and status of the last command of an `Exec*` property,
    /// `a(sasbttttuii)`: path, arguments, ignore failure, start and exit
    /// times (realtime, monotonic), pid, code, status. `None` while that
    /// command has not run (pid 0) or has not exited (code 0).
    /// A `t` property; 0 when systemd gave none.
    fn unsigned(&self, name: &str) -> u64 {
        match self.0.get(name).map(|v| &**v) {
            Some(Value::U64(n)) => *n,
            _ => 0,
        }
    }

    fn last_exit(&self, name: &str) -> Option<(i32, i32)> {
        let Some(Value::Array(commands)) = self.0.get(name).map(|v| &**v) else {
            return None;
        };
        let Some(Value::Structure(command)) = commands.inner().last() else {
            return None;
        };
        match command.fields() {
            [.., Value::U32(pid), Value::I32(code), Value::I32(status)]
                if *pid != 0 && *code != 0 =>
            {
                Some((*code, *status))
            }
            _ => None,
        }
    }
}

fn bus_error(method: &str, error: &zbus::Error) -> SystemdError {
    if let zbus::Error::MethodError(name, detail, _) = error {
        let text = format!(
            "systemd refused `{method}`: {}",
            detail.as_deref().unwrap_or(name.as_str())
        );
        if name.as_str() == NO_SUCH_UNIT {
            return SystemdError::NotFound(text);
        }
        return SystemdError::Failed(text);
    }
    SystemdError::Failed(format!("`{method}` could not be sent to systemd: {error}"))
}

/// The row of `ListUnitsByPatterns`: name, description, load state, active
/// state, sub state, followed unit, object path, job id, job type, job
/// path.
type Listed = (
    String,
    String,
    String,
    String,
    String,
    String,
    OwnedObjectPath,
    u32,
    String,
    OwnedObjectPath,
);

impl Systemd for Bus {
    fn start(&self, unit: &Unit, handles: Handles<'_>) -> Result<()> {
        // Only what this systemd knows: it refuses a whole unit for one
        // property it does not.
        let unit = &crate::unit::for_systemd(unit, self.version);
        let properties = render(unit, handles).map_err(SystemdError::Failed)?;
        // No auxiliary units.
        let aux: Vec<(&str, Vec<(&str, Value<'_>)>)> = Vec::new();
        // `fail`: do not replace a unit of this name that is queued.
        self.call(
            "StartTransientUnit",
            &(unit.name.as_str(), "fail", properties, aux),
        )?;
        let kind = |name: &str| unit.get("Type") == Some(&crate::unit::Value::Str(name.to_owned()));
        if kind("exec") {
            self.wait_until_executed(&unit.name)?;
        } else if kind("forking") {
            self.wait_until_ready(&unit.name)?;
        }
        Ok(())
    }

    fn signal(&self, unit: &str, signal: i32) -> Result<()> {
        self.call("KillUnit", &(unit, "all", signal))?;
        Ok(())
    }

    fn stop(&self, unit: &str) -> Result<()> {
        self.call("StopUnit", &(unit, "replace"))?;
        Ok(())
    }

    fn reset_failed(&self, unit: &str) -> Result<()> {
        self.call("ResetFailedUnit", &(unit,))?;
        Ok(())
    }

    fn status(&self, unit: &str) -> Result<Option<UnitRecord>> {
        let reply = match self.call("GetUnit", &(unit,)) {
            Ok(reply) => reply,
            Err(SystemdError::NotFound(_)) => return Ok(None),
            Err(e) => return Err(e),
        };
        let path: OwnedObjectPath = reply
            .body()
            .deserialize()
            .map_err(|e| SystemdError::Failed(format!("systemd's answer cannot be read: {e}")))?;
        self.record(unit, &path).map(Some)
    }

    fn control_group(&self, unit: &str) -> Result<Option<String>> {
        let reply = match self.call("GetUnit", &(unit,)) {
            Ok(reply) => reply,
            Err(SystemdError::NotFound(_)) => return Ok(None),
            Err(e) => return Err(e),
        };
        let path: OwnedObjectPath = reply
            .body()
            .deserialize()
            .map_err(|e| SystemdError::Failed(format!("systemd's answer cannot be read: {e}")))?;
        let service = self.properties(&path, "org.freedesktop.systemd1.Service")?;
        Ok(Some(control_group_of(
            unit,
            &service.text("ControlGroup"),
            &service.text("Slice"),
        )))
    }

    fn networks(&self) -> Result<Vec<(String, String)>> {
        let states: Vec<&str> = Vec::new();
        let pattern = self.prefix.kind_pattern('n');
        let patterns = vec![pattern.as_str()];
        let reply = self.call("ListUnitsByPatterns", &(states, patterns))?;
        let rows: Vec<Listed> = reply
            .body()
            .deserialize()
            .map_err(|e| SystemdError::Failed(format!("systemd's answer cannot be read: {e}")))?;
        Ok(rows.into_iter().map(|row| (row.0, row.1)).collect())
    }

    fn journal(&self, unit: &str, since: SystemTime) -> Vec<String> {
        read_journal(unit, since)
    }

    fn list(&self) -> Result<Vec<UnitRecord>> {
        let mut records = Vec::new();
        let patterns = list_patterns(&self.prefix);
        for row in self.listed(patterns.iter().map(String::as_str).collect())? {
            // The pattern is systemd's; the exact form is checked here.
            if self.prefix.is_hub_unit(&row.0) {
                records.push(self.record(&row.0, &row.6)?);
            }
        }
        Ok(records)
    }

    fn every_unit(&self) -> Result<Vec<UnitRecord>> {
        let mut records = Vec::new();
        for row in self.listed(vec![UNITS_PATTERN])? {
            match self.record(&row.0, &row.6) {
                Ok(record) => records.push(record),
                // Gone between the two questions: no longer known.
                Err(SystemdError::NotFound(_)) => {}
                Err(e) => return Err(e),
            }
        }
        Ok(records)
    }
}

impl Bus {
    /// The units systemd knows that match `patterns`, in every state.
    fn listed(&self, patterns: Vec<&str>) -> Result<Vec<Listed>> {
        let states: Vec<&str> = Vec::new();
        let reply = self.call("ListUnitsByPatterns", &(states, patterns))?;
        reply
            .body()
            .deserialize()
            .map_err(|e| SystemdError::Failed(format!("systemd's answer cannot be read: {e}")))
    }
}

pub mod fake {
    //! A systemd that records what it is asked and keeps units in memory.

    use super::{
        Result, SIGTERM, Systemd, SystemdError, UNITS_PATTERN, UnitRecord, UnitTimes,
        list_patterns, matches_pattern,
    };
    use crate::unit::{Handles, Unit, Value, render};
    use openseat_types::helper_protocol::{UnitInfo, UnitState};
    use openseat_types::paths::Prefix;
    use std::collections::BTreeMap;
    use std::os::unix::fs::FileExt;
    use std::sync::Mutex;

    /// One call the fake received.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub enum Call {
        Start(String),
        Signal(String, i32),
        Stop(String),
        ResetFailed(String),
    }

    /// A unit the fake was asked to start.
    #[derive(Clone, Debug)]
    pub struct Started {
        pub unit: Unit,
        /// What could be read from the environment descriptor.
        pub environment: Option<Vec<u8>>,
        /// The device and inode of the log descriptor.
        pub log: (u64, u64),
    }

    #[derive(Default)]
    struct State {
        units: BTreeMap<String, UnitRecord>,
        started: Vec<Started>,
        calls: Vec<Call>,
        ignore_sigterm: bool,
        fail_start: Option<String>,
        fail_start_of: Option<(String, String)>,
        journals: BTreeMap<String, Vec<String>>,
        network_fails: Option<NetworkFails>,
        on_status: Option<(String, StatusHook)>,
    }

    /// What a test does when the helper next asks for a unit's status.
    type StatusHook = Box<dyn FnOnce() + Send>;

    /// How the network units of a test fail, and what `pasta` says then.
    #[derive(Clone, Debug)]
    pub struct NetworkFails {
        /// Whether the unit fails while it starts, so that the start
        /// fails, or right after it was reported started, as a `pasta`
        /// that went to the background and then ended.
        pub at_start: bool,
        /// What its programs wrote to the journal.
        pub journal: Vec<String>,
    }

    #[derive(Default)]
    pub struct FakeSystemd {
        state: Mutex<State>,
        prefix: Prefix,
    }

    impl FakeSystemd {
        pub fn new() -> Self {
            Self::default()
        }

        /// A systemd whose helper owns `prefix`: what it lists and
        /// reports as networks is that prefix's, as `Bus`'s is.
        pub fn with_prefix(prefix: Prefix) -> Self {
            Self {
                prefix,
                ..Self::default()
            }
        }

        fn state(&self) -> std::sync::MutexGuard<'_, State> {
            self.state.lock().unwrap_or_else(|e| e.into_inner())
        }

        pub fn calls(&self) -> Vec<Call> {
            self.state().calls.clone()
        }

        pub fn started(&self) -> Vec<Started> {
            self.state().started.clone()
        }

        pub fn units(&self) -> Vec<String> {
            self.state().units.keys().cloned().collect()
        }

        /// Puts a unit there, as if something had started it: without the
        /// mark of the filter, as a helper before it started its units.
        pub fn insert(&self, info: UnitInfo, uid: Option<u32>) {
            self.state().units.insert(
                info.unit.clone(),
                UnitRecord {
                    info,
                    uid,
                    keeps_projects: false,
                    settling: false,
                    result: String::new(),
                    stop_post: None,
                    times: UnitTimes::default(),
                },
            );
        }

        /// The unit as systemd shows it with `ActiveState` `active` and
        /// whether a job is queued: its state and whether it is settling,
        /// both read as from the real systemd (`unit_state`, `settling`).
        /// `inactive` without a job is a unit that is stopped and still
        /// loaded, as one something refers to is for a moment after its
        /// stop; `deactivating` one that is stopping.
        pub fn set_active_state(&self, unit: &str, active: &str, job_queued: bool) {
            if let Some(record) = self.state().units.get_mut(unit) {
                record.info.state = super::unit_state(active, "", job_queued);
                record.settling = super::settling(active, job_queued);
            }
        }

        pub fn set_state(&self, unit: &str, state: UnitState, exit_code: Option<i32>) {
            if let Some(record) = self.state().units.get_mut(unit) {
                record.info.state = state;
                record.info.exit_code = exit_code;
                record.settling = false;
            }
        }

        /// The unit ended as systemd tells it: its program by an exit
        /// status (`main_status`) or a signal (`main_signal`), with systemd's
        /// own `Result` word and the stop-post step's code and status.
        pub fn set_ended(
            &self,
            unit: &str,
            main_status: Option<i32>,
            main_signal: Option<i32>,
            result: &str,
            stop_post: Option<(i32, i32)>,
        ) {
            if let Some(record) = self.state().units.get_mut(unit) {
                record.info.state = UnitState::Failed;
                record.info.exit_code = main_status;
                record.info.signal = main_signal;
                record.result = result.to_owned();
                record.stop_post = stop_post;
                record.settling = false;
            }
        }

        /// systemd's times of the unit: when it became active, when its
        /// program exited, and its run-time limit, in microseconds.
        pub fn set_times(&self, unit: &str, times: UnitTimes) {
            if let Some(record) = self.state().units.get_mut(unit) {
                record.times = times;
            }
        }

        /// The unit failed because the kernel killed it for its memory.
        pub fn set_oom_killed(&self, unit: &str) {
            if let Some(record) = self.state().units.get_mut(unit) {
                record.info.state = UnitState::Failed;
                record.info.oom_killed = true;
            }
        }

        /// Units no longer end when asked to.
        pub fn ignore_sigterm(&self) {
            self.state().ignore_sigterm = true;
        }

        /// The next start fails with this message.
        pub fn fail_next_start(&self, message: &str) {
            self.state().fail_start = Some(message.to_owned());
        }

        /// The next start of the unit `unit` fails with this message.
        pub fn fail_start_of(&self, unit: &str, message: &str) {
            self.state().fail_start_of = Some((unit.to_owned(), message.to_owned()));
        }

        /// What the programs of `unit` wrote to the journal.
        pub fn set_journal(&self, unit: &str, lines: &[&str]) {
            self.state().journals.insert(
                unit.to_owned(),
                lines.iter().map(|l| (*l).to_owned()).collect(),
            );
        }

        /// The next time the helper asks for the status of `unit`, `hook`
        /// runs first: what changes then happens between the helper's
        /// earlier steps and its later ones.
        pub fn on_next_status(&self, unit: &str, hook: impl FnOnce() + Send + 'static) {
            self.state().on_status = Some((unit.to_owned(), Box::new(hook)));
        }

        /// Every network unit (`unit::network`) started from now on fails
        /// as `fails` says.
        pub fn fail_networks(&self, fails: NetworkFails) {
            self.state().network_fails = Some(fails);
        }
    }

    impl Systemd for FakeSystemd {
        fn start(&self, unit: &Unit, handles: Handles<'_>) -> Result<()> {
            // A unit `every_unit` would not find could run as a space's
            // user unseen by a move (C117): no test may start one.
            assert!(
                matches_pattern(UNITS_PATTERN, &unit.name),
                "the unit `{}` is not matched by `UNITS_PATTERN`, so a move would not see it",
                unit.name
            );
            // What cannot be rendered could not be sent to a real systemd.
            render(unit, handles).map_err(SystemdError::Failed)?;
            let mut state = self.state();
            state.calls.push(Call::Start(unit.name.clone()));
            if let Some(message) = state.fail_start.take() {
                return Err(SystemdError::Failed(message));
            }
            if state
                .fail_start_of
                .as_ref()
                .is_some_and(|(name, _)| *name == unit.name)
                && let Some((_, message)) = state.fail_start_of.take()
            {
                return Err(SystemdError::Failed(message));
            }
            if state.units.contains_key(&unit.name) {
                return Err(SystemdError::Failed(format!(
                    "unit `{}` exists already",
                    unit.name
                )));
            }
            let network_fails = state.network_fails.clone().filter(|_| {
                matches!(unit.get("Description"), Some(Value::Str(d))
                        if d.starts_with(crate::unit::NETWORK_DESCRIPTION))
            });
            if let Some(fails) = &network_fails {
                state
                    .journals
                    .insert(unit.name.clone(), fails.journal.clone());
                if fails.at_start {
                    // What `Bus` answers for a forking unit that failed.
                    return Err(SystemdError::Failed(format!(
                        "`{0}` did not start; `journalctl -u {0}` says why",
                        unit.name
                    )));
                }
            }
            let environment = handles.environment.and_then(|fd| {
                let file = std::fs::File::from(fd.try_clone_to_owned().ok()?);
                let mut content = vec![0u8; 1 << 20];
                let n = file.read_at(&mut content, 0).ok()?;
                content.truncate(n);
                Some(content)
            });
            let log = rustix::fs::fstat(handles.log)
                .map(|s| (s.st_dev, s.st_ino))
                .unwrap_or_default();
            let uid = match unit.get("User") {
                Some(Value::Str(user)) => user.parse().ok(),
                _ => None,
            };
            state.started.push(Started {
                unit: unit.clone(),
                environment,
                log,
            });
            // A unit that removes a left namespace does so and is gone.
            if let Some(Value::Str(description)) = unit.get("Description")
                && let Some(path) = description.strip_prefix(crate::unit::REMOVAL_DESCRIPTION)
            {
                let _ = std::fs::remove_file(path);
                return Ok(());
            }
            let ended = network_fails.is_some();
            state.units.insert(
                unit.name.clone(),
                UnitRecord {
                    info: UnitInfo {
                        unit: unit.name.clone(),
                        state: if ended {
                            UnitState::Failed
                        } else {
                            UnitState::Active
                        },
                        exit_code: ended.then_some(1),
                        signal: None,
                        oom_killed: false,
                    },
                    uid,
                    keeps_projects: unit.get("SyslogIdentifier")
                        == Some(&Value::Str(crate::unit::PROJECT_FILTER_MARK.to_owned())),
                    settling: false,
                    result: if ended { "exit-code" } else { "success" }.to_owned(),
                    stop_post: None,
                    times: UnitTimes::default(),
                },
            );
            Ok(())
        }

        fn signal(&self, unit: &str, signal: i32) -> Result<()> {
            let mut state = self.state();
            state.calls.push(Call::Signal(unit.to_owned(), signal));
            let ignore = state.ignore_sigterm;
            match state.units.get_mut(unit) {
                None => Err(SystemdError::NotFound(format!("no unit `{unit}`"))),
                Some(record) => {
                    if signal == SIGTERM && !ignore {
                        record.info.state = UnitState::Failed;
                        record.info.signal = Some(SIGTERM);
                    }
                    Ok(())
                }
            }
        }

        fn stop(&self, unit: &str) -> Result<()> {
            let mut state = self.state();
            state.calls.push(Call::Stop(unit.to_owned()));
            match state.units.get(unit).map(|r| r.info.state) {
                None => Err(SystemdError::NotFound(format!("no unit `{unit}`"))),
                // A failed unit stays known until it is reset.
                Some(UnitState::Failed) => Ok(()),
                Some(_) => {
                    state.units.remove(unit);
                    Ok(())
                }
            }
        }

        fn reset_failed(&self, unit: &str) -> Result<()> {
            let mut state = self.state();
            state.calls.push(Call::ResetFailed(unit.to_owned()));
            state.units.remove(unit);
            Ok(())
        }

        fn status(&self, unit: &str) -> Result<Option<UnitRecord>> {
            let hook = {
                let mut state = self.state();
                match &state.on_status {
                    Some((of, _)) if of == unit => state.on_status.take().map(|(_, hook)| hook),
                    _ => None,
                }
            };
            if let Some(hook) = hook {
                hook();
            }
            Ok(self.state().units.get(unit).cloned())
        }

        fn list(&self) -> Result<Vec<UnitRecord>> {
            // Exactly what the real one asks systemd for, and keeps.
            Ok(self
                .state()
                .units
                .values()
                .filter(|record| {
                    list_patterns(&self.prefix)
                        .iter()
                        .any(|pattern| matches_pattern(pattern, &record.info.unit))
                        && self.prefix.is_hub_unit(&record.info.unit)
                })
                .cloned()
                .collect())
        }

        fn every_unit(&self) -> Result<Vec<UnitRecord>> {
            Ok(self
                .state()
                .units
                .values()
                .filter(|record| matches_pattern(UNITS_PATTERN, &record.info.unit))
                .cloned()
                .collect())
        }

        fn control_group(&self, unit: &str) -> Result<Option<String>> {
            Ok(self
                .state()
                .units
                .contains_key(unit)
                .then(|| format!("/system.slice/{unit}")))
        }

        fn networks(&self) -> Result<Vec<(String, String)>> {
            let state = self.state();
            Ok(state
                .units
                .keys()
                .filter(|name| name.starts_with(self.prefix.kind_start('n').as_str()))
                .map(|name| {
                    let description = state
                        .started
                        .iter()
                        .rev()
                        .find(|started| started.unit.name == *name)
                        .and_then(|started| match started.unit.get("Description") {
                            Some(Value::Str(text)) => Some(text.clone()),
                            _ => None,
                        })
                        .unwrap_or_default();
                    (name.clone(), description)
                })
                .collect())
        }

        fn journal(&self, unit: &str, _since: std::time::SystemTime) -> Vec<String> {
            self.state().journals.get(unit).cloned().unwrap_or_default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fake::{Call, FakeSystemd};
    use super::*;

    const UNIT: &str = "openseat-i-abcdefghijkl.service";

    /// `ActiveState` as the real systemd names it: only a stop on its way,
    /// or done without a failure, with no job queued, is settling.
    #[test]
    fn a_unit_settles_while_it_stops_or_after_it_stopped_without_a_job() {
        assert!(settling("inactive", false));
        assert!(settling("deactivating", false));
        // Stopping, systemd shows the stop job.
        assert!(settling("deactivating", true));
        // Stopped, with a start queued: the unit comes back.
        assert!(!settling("inactive", true));
        for active in [
            "active",
            "activating",
            "reloading",
            "failed",
            "maintenance",
            "",
        ] {
            assert!(!settling(active, false), "{active}");
            assert!(!settling(active, true), "{active}");
        }
    }

    /// systemd's times are `t` properties; one it did not give reads 0.
    #[test]
    fn a_time_of_systemd_is_read_as_an_unsigned_number() {
        let props = Props(HashMap::from([
            ("RuntimeMaxUSec".to_owned(), OwnedValue::from(2_000_000u64)),
            ("ExecMainStatus".to_owned(), OwnedValue::from(3i32)),
        ]));
        assert_eq!(props.unsigned("RuntimeMaxUSec"), 2_000_000);
        assert_eq!(props.unsigned("ExecMainStatus"), 0);
        assert_eq!(props.unsigned("ActiveEnterTimestampMonotonic"), 0);
    }

    /// The stop-post step's code and status are read from the last entry
    /// of systemd's `ExecStopPost`, `a(sasbttttuii)`, and only once that
    /// command ran and ended.
    #[test]
    fn the_stop_post_steps_end_is_read_from_its_last_command() {
        let command = |pid: u32, code: i32, status: i32| {
            (
                "/usr/libexec/x".to_owned(),
                vec!["x".to_owned()],
                false,
                1u64,
                2u64,
                3u64,
                4u64,
                pid,
                code,
                status,
            )
        };
        let props = |commands: Vec<_>| {
            Props(HashMap::from([(
                "ExecStopPost".to_owned(),
                OwnedValue::try_from(Value::from(commands)).unwrap(),
            )]))
        };
        let read = |commands| props(commands).last_exit("ExecStopPost");
        assert_eq!(read(vec![command(7, 1, 0), command(8, 2, 9)]), Some((2, 9)));
        assert_eq!(read(vec![command(8, 1, 3)]), Some((1, 3)));
        assert_eq!(read(vec![command(0, 0, 0)]), None);
        assert_eq!(read(vec![command(8, 0, 0)]), None);
        assert_eq!(read(vec![]), None);
        assert_eq!(Props(HashMap::new()).last_exit("ExecStopPost"), None);
    }

    #[test]
    fn a_pattern_matches_as_systemd_matches_it() {
        assert!(matches_pattern(
            "openseat-*.service",
            "openseat-r-x.service"
        ));
        assert!(matches_pattern("openseat-i-*.service", UNIT));
        assert!(!matches_pattern(
            "openseat-i-*.service",
            "openseat-r-x.service"
        ));
        assert!(!matches_pattern("openseat-*.service", "openseat-x.socket"));
        assert!(!matches_pattern(
            "openseat-*.service",
            "other-openseat-x.service"
        ));
        assert!(matches_pattern("a*b*c", "abc"));
        assert!(!matches_pattern("a*bc", "abc*"));
        assert!(matches_pattern("abc", "abc"));
        assert!(!matches_pattern("abc", "abcd"));
    }

    /// Every kind of unit the helper starts, under any prefix, is among
    /// what `every_unit` asks systemd for; the fake's `start` holds every
    /// other start to the same (C117).
    #[test]
    fn every_kind_of_unit_is_seen_by_every_unit() {
        use openseat_types::id::{BuildId, InstanceId};
        let instance = "abcdefghijkl".parse::<InstanceId>().unwrap();
        for prefix in [Prefix::default(), Prefix::new(Some("t")).unwrap()] {
            let main = prefix.instance_unit(&instance);
            let names = [
                main.clone(),
                prefix.build_unit(BuildId::new()),
                prefix.run_unit(&instance),
                crate::unit::network_unit(&prefix, &main).unwrap(),
                format!("{}0123456789ab-first.service", prefix.kind_start('p')),
            ];
            for name in names {
                assert!(matches_pattern(UNITS_PATTERN, &name), "{name}");
            }
            let patterns = list_patterns(&prefix);
            for name in [
                prefix.instance_unit(&instance),
                prefix.build_unit(BuildId::new()),
            ] {
                assert!(patterns.iter().any(|p| matches_pattern(p, &name)), "{name}");
            }
            // A run is not among what the Hub is listed, and is among
            // every unit.
            assert!(
                !patterns
                    .iter()
                    .any(|p| matches_pattern(p, &prefix.run_unit(&instance)))
            );
        }
    }

    /// C156(3): the patterns of one prefix match no unit of another.
    #[test]
    fn the_patterns_of_one_prefix_match_no_unit_of_another() {
        use openseat_types::id::{BuildId, InstanceId};
        let instance = "abcdefghijkl".parse::<InstanceId>().unwrap();
        let prefixes = [
            Prefix::default(),
            Prefix::new(Some("t")).unwrap(),
            Prefix::new(Some("hostile")).unwrap(),
            Prefix::new(Some("i")).unwrap(),
        ];
        for own in &prefixes {
            let names = [
                own.instance_unit(&instance),
                own.build_unit(BuildId::new()),
                crate::unit::network_unit(own, &own.instance_unit(&instance)).unwrap(),
            ];
            for other in prefixes.iter().filter(|other| *other != own) {
                let mut patterns = list_patterns(other).to_vec();
                patterns.push(other.kind_pattern('n'));
                for name in &names {
                    assert!(
                        !patterns.iter().any(|p| matches_pattern(p, name)),
                        "{name} matches a pattern of {}",
                        other.name()
                    );
                }
            }
        }
    }

    #[test]
    #[should_panic(expected = "UNITS_PATTERN")]
    fn the_fake_refuses_a_unit_every_unit_would_not_see() {
        let fake = FakeSystemd::new();
        let unit = crate::unit::Unit {
            name: "other-x.service".to_owned(),
            properties: Vec::new(),
        };
        let null = std::fs::File::open("/dev/null").unwrap();
        let _ = fake.start(
            &unit,
            crate::unit::Handles {
                environment: None,
                log: std::os::fd::AsFd::as_fd(&null),
                null: std::os::fd::AsFd::as_fd(&null),
            },
        );
    }

    /// The fake lists exactly what the real one asks for: a run is known
    /// to systemd and is not listed to the Hub; every unit has it, an
    /// exited one too.
    #[test]
    fn the_fake_lists_what_the_real_one_asks_for() {
        use openseat_types::id::InstanceId;
        let fake = FakeSystemd::new();
        let instance = "abcdefghijkl".parse::<InstanceId>().unwrap();
        let run = Prefix::default().run_unit(&instance);
        for (name, state) in [
            (UNIT.to_owned(), UnitState::Exited),
            (run.clone(), UnitState::Active),
            ("openseat-zz-unknown.service".to_owned(), UnitState::Failed),
        ] {
            fake.insert(
                UnitInfo {
                    unit: name,
                    state,
                    exit_code: None,
                    signal: None,
                    oom_killed: false,
                },
                Some(61_184),
            );
        }
        let listed: Vec<String> = fake
            .list()
            .unwrap()
            .into_iter()
            .map(|r| r.info.unit)
            .collect();
        assert_eq!(listed, vec![UNIT.to_owned()]);
        let mut every: Vec<String> = fake
            .every_unit()
            .unwrap()
            .into_iter()
            .map(|r| r.info.unit)
            .collect();
        every.sort();
        let mut expected = vec![
            UNIT.to_owned(),
            run,
            "openseat-zz-unknown.service".to_owned(),
        ];
        expected.sort();
        assert_eq!(every, expected);
    }
    const POLL: Duration = Duration::from_millis(1);

    fn active(fake: &FakeSystemd) {
        fake.insert(
            UnitInfo {
                unit: UNIT.to_owned(),
                state: UnitState::Active,
                exit_code: None,
                signal: None,
                oom_killed: false,
            },
            Some(61200),
        );
    }

    #[test]
    fn a_unit_is_asked_first_and_then_stopped_and_forgotten() {
        let fake = FakeSystemd::new();
        active(&fake);
        stop_with_grace(
            &fake,
            &Prefix::default(),
            UNIT,
            Duration::from_secs(5),
            POLL,
        )
        .unwrap();
        assert_eq!(
            fake.calls(),
            [
                Call::Signal(UNIT.into(), SIGTERM),
                Call::Stop(UNIT.into()),
                Call::ResetFailed(UNIT.into()),
            ]
        );
        assert!(fake.units().is_empty());
    }

    #[test]
    fn a_unit_that_does_not_end_when_asked_is_stopped_after_the_grace_period() {
        let fake = FakeSystemd::new();
        active(&fake);
        fake.ignore_sigterm();
        let before = Instant::now();
        stop_with_grace(
            &fake,
            &Prefix::default(),
            UNIT,
            Duration::from_millis(60),
            POLL,
        )
        .unwrap();
        assert!(before.elapsed() >= Duration::from_millis(60));
        assert_eq!(fake.calls()[1], Call::Stop(UNIT.into()));
        assert!(fake.units().is_empty());
    }

    #[test]
    fn no_grace_means_no_asking() {
        let fake = FakeSystemd::new();
        active(&fake);
        stop_with_grace(&fake, &Prefix::default(), UNIT, Duration::ZERO, POLL).unwrap();
        assert_eq!(fake.calls()[0], Call::Stop(UNIT.into()));
    }

    #[test]
    fn a_unit_that_ended_is_released_without_a_signal() {
        let fake = FakeSystemd::new();
        active(&fake);
        fake.set_state(UNIT, UnitState::Failed, Some(3));
        stop_with_grace(
            &fake,
            &Prefix::default(),
            UNIT,
            Duration::from_secs(5),
            POLL,
        )
        .unwrap();
        assert_eq!(
            fake.calls(),
            [Call::Stop(UNIT.into()), Call::ResetFailed(UNIT.into())]
        );
        assert!(fake.units().is_empty());
    }

    /// A run's unit that failed keeps systemd's record of how its program
    /// ended after a stop: when its result was not written, that record
    /// is the only one (C128(3)). The unit of an instance is forgotten.
    #[test]
    fn a_stop_does_not_reset_a_run_unit_that_failed() {
        let fake = FakeSystemd::new();
        let run = Prefix::default().run_unit(&openseat_types::id::InstanceId::new());
        fake.insert(
            UnitInfo {
                unit: run.clone(),
                state: UnitState::Active,
                exit_code: None,
                signal: None,
                oom_killed: false,
            },
            Some(61200),
        );
        fake.set_ended(&run, Some(1), None, "exit-code", Some((2, 9)));
        stop_with_grace(
            &fake,
            &Prefix::default(),
            &run,
            Duration::from_secs(5),
            POLL,
        )
        .unwrap();
        assert_eq!(fake.calls(), [Call::Stop(run.clone())]);
        let kept = fake.status(&run).unwrap().unwrap();
        assert_eq!(kept.info.exit_code, Some(1));
    }

    /// The helper waits for every stage systemd can spend a unit's stop
    /// time on, and a margin: five for a run, whose stop has a step after
    /// it, and four for any other unit.
    #[test]
    fn the_wait_for_a_stop_covers_every_stage_of_it() {
        let run = Prefix::default().run_unit(&openseat_types::id::InstanceId::new());
        assert_eq!(stop_wait(&Prefix::default(), &run), Duration::from_secs(55));
        assert_eq!(stop_wait(&Prefix::default(), UNIT), Duration::from_secs(13));
    }

    #[test]
    fn stopping_an_unknown_unit_is_not_found() {
        let fake = FakeSystemd::new();
        assert!(matches!(
            stop_with_grace(&fake, &Prefix::default(), UNIT, Duration::ZERO, POLL),
            Err(SystemdError::NotFound(_))
        ));
        assert!(fake.calls().is_empty());
    }

    #[test]
    fn the_control_group_of_an_ended_unit_follows_from_a_top_level_slice() {
        assert_eq!(
            control_group_of(UNIT, "/system.slice/x.service", "system.slice"),
            "/system.slice/x.service"
        );
        assert_eq!(
            control_group_of(UNIT, "", "system.slice"),
            format!("/system.slice/{UNIT}")
        );
        // A nested slice has a path this does not guess.
        assert_eq!(control_group_of(UNIT, "", "apps-web.slice"), "");
        assert_eq!(control_group_of(UNIT, "", ""), "");
    }

    #[test]
    fn a_status_from_200_on_is_systemds_own_failure_to_set_the_unit_up() {
        assert!(setup_failure(217).unwrap().contains("libnss-systemd"));
        assert!(setup_failure(226).unwrap().contains("filesystem view"));
        assert!(setup_failure(203).is_some());
        // What a program of the unit itself may return is not such a failure.
        for status in [0, 1, 2, 7, 126, 127, 199, 244, 255] {
            assert_eq!(setup_failure(status), None, "{status}");
        }
    }

    #[test]
    fn the_journal_gives_its_last_lines_each_of_a_bounded_length() {
        let mut text = String::new();
        for n in 0..30 {
            text.push_str(&format!("line {n}\n\n"));
        }
        text.push_str(&"é".repeat(400));
        let lines = journal_lines(text.as_bytes());
        assert_eq!(lines.len(), JOURNAL_LINES);
        assert_eq!(lines[0], "line 11");
        // Cut at a character, not inside one.
        assert_eq!(lines[JOURNAL_LINES - 1], "é".repeat(250));
        assert!(journal_lines(b"").is_empty());
        // What a process of the unit wrote cannot move the cursor of the
        // terminal it is shown on.
        assert_eq!(
            journal_lines(b"plain \x1b[2J\x07 text\ttab"),
            ["plain ?[2J? text?tab"]
        );
    }

    #[test]
    fn states_are_read_from_systemds_words() {
        for (active, sub, state) in [
            ("activating", "start", UnitState::Activating),
            ("active", "running", UnitState::Active),
            ("active", "exited", UnitState::Exited),
            ("deactivating", "stop-sigterm", UnitState::Active),
            ("reloading", "reload", UnitState::Active),
            ("failed", "failed", UnitState::Failed),
            ("inactive", "dead", UnitState::Exited),
            ("maintenance", "", UnitState::Active),
        ] {
            assert_eq!(unit_state(active, sub, false), state, "{active}/{sub}");
        }
    }

    #[test]
    fn a_unit_whose_start_is_still_queued_is_starting_and_has_not_ended() {
        // What systemd answers between `StartTransientUnit` and the
        // moment it runs the job: the words of a unit that has ended.
        assert_eq!(unit_state("inactive", "dead", true), UnitState::Activating);
        let waiting = unit_info(UNIT, "inactive", "dead", true, "success", 0, 0);
        assert_eq!(waiting.state, UnitState::Activating);
        assert_eq!((waiting.exit_code, waiting.signal), (None, None));
        // Without a job the same words mean that it ended.
        assert_eq!(unit_state("inactive", "dead", false), UnitState::Exited);
        // A job does not hide what systemd says outright: a unit that is
        // being stopped runs, and one that failed has failed.
        assert_eq!(
            unit_state("deactivating", "stop-sigterm", true),
            UnitState::Active
        );
        assert_eq!(unit_state("failed", "failed", true), UnitState::Failed);
        assert_eq!(unit_state("active", "exited", true), UnitState::Exited);
    }

    #[test]
    fn the_exit_code_the_signal_and_an_oom_kill_are_reported() {
        let exited = unit_info(UNIT, "failed", "failed", false, "exit-code", 1, 3);
        assert_eq!(
            (exited.exit_code, exited.signal, exited.oom_killed),
            (Some(3), None, false)
        );
        let killed = unit_info(UNIT, "failed", "failed", false, "oom-kill", 2, 9);
        assert_eq!(
            (killed.exit_code, killed.signal, killed.oom_killed),
            (None, Some(9), true)
        );
        let done = unit_info(UNIT, "active", "exited", false, "success", 1, 0);
        assert_eq!((done.state, done.exit_code), (UnitState::Exited, Some(0)));
        // A running unit has no exit code, whatever a property still holds
        // from an earlier command.
        let running = unit_info(UNIT, "active", "running", false, "success", 1, 0);
        assert_eq!((running.exit_code, running.signal), (None, None));
    }
}
