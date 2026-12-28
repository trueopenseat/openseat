//! Runs: a unit that runs a job to completion.
//!
//! How a run ended is not asked of systemd, which forgets a unit that
//! ended (experiment E13 of stage 2a). The unit itself leaves a result
//! file when it ends, whatever ended it: `ExecStopPost` runs this program
//! as root with the command `run-ended`, and it writes what systemd says
//! about the end into a directory that belongs to root. The run's own
//! processes cannot write there, so a run cannot forge its result.
//!
//! `run_status` has four answers: the result file; no file and a unit
//! that is there (running); no file and a failed unit, answered from
//! systemd's record of the unit and written as the result ([`from_record`]);
//! neither (lost, for example to a restart of the host).

use crate::files::{self, FileError, Modes, Owner};
use crate::launch;
use crate::log::{Event, Record};
use crate::mounted;
use crate::output::{self, OutputError};
use crate::request::{Done, Helper, Refusal};
use crate::systemd::UnitRecord;
use crate::unit::{self, Handles, RunParams};
use openseat_types::helper_protocol::{
    ENV_FILE_NAME, HelperErrorCode, Operation, Reply, UnitState,
};
use openseat_types::id::{BundleId, InstanceId, RunId};
use openseat_types::paths::{
    RUN_OUTPUT_NAME, RUN_RESULT_DIR_NAME, RUN_RESULT_FILE_NAME, RUN_STARTED_FILE_NAME,
    RUN_STARTED_MAX_BYTES, RUN_WORK_NAME, parse_run_started, run_started_text,
};
use openseat_types::settings::Network;
use openseat_types::spec::{OutputTree, RunEnd, RunFinished, RunStatus};
use rustix::fs::{AtFlags, Mode, OFlags};
use rustix::io::Errno;
use std::ffi::OsStr;
use std::io::Write;
use std::os::fd::{AsFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// The command of the unit's `ExecStopPost` program.
pub const ENDED_COMMAND: &str = "run-ended";

/// The command of the program the deadline's timer starts (C101).
pub const DEADLINE_COMMAND: &str = "deadline";

/// The mark the deadline's program makes beside a run's result, by an
/// exclusive create, before it stops the unit. The end is `deadline` only
/// with the mark and a unit that did not end by itself (C101).
pub const DEADLINE_MARK: &str = "deadline";

/// The largest result file read.
const MAX_RESULT: u64 = 4096;

/// The file in a run's result directory that names the run. The
/// directory is root's, so only the helper writes it.
const RUN_ID_FILE_NAME: &str = "run";
/// The file of the result directory that says why the run's output was
/// refused, written before the output is removed.
const RUN_REFUSED_FILE_NAME: &str = "output-refused";
/// More than any refusal is long: its reason names one path, cut short.
const RUN_REFUSED_MAX_BYTES: u64 = 64 * 1024;

/// The name the record of a run's start is written under before it is
/// renamed into place.
const STARTED_TEMPORARY: &str = "started.tmp";

/// What the record of a run's start in the run's directory says.
#[derive(Debug, PartialEq, Eq)]
enum Started {
    /// There is no record: the run was never started, or its record was
    /// removed with the rest.
    Never,
    /// There is a file, and it says nothing about this run: it is empty
    /// or cut off, has another form, is not a plain file of root, or
    /// names another run. A power failure could leave such a file before
    /// records were written under another name and renamed; the Hub's
    /// user, who owns the directory around it, can put one there, also
    /// the record of another run.
    Unreadable,
    /// The instance id this run was started under.
    As(InstanceId),
}

/// A run that a request is working on. Dropped when the request is done.
pub(crate) struct Busy<'a> {
    helper: &'a Helper,
    run: RunId,
}

impl Drop for Busy<'_> {
    fn drop(&mut self) {
        self.helper
            .busy_runs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.run);
    }
}

/// How long `finish_run` waits for a unit that is on its way out.
const FINISH_WAIT: Duration = Duration::from_secs(20);

/// The text of a result file from what systemd passes to `ExecStopPost`.
/// Only a short word of letters, digits and `-` is taken from each value.
pub fn result_text(service_result: &str, exit_code: &str, exit_status: &str) -> String {
    let word = |text: &str| -> String {
        text.chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
            .take(32)
            .collect()
    };
    format!(
        "SERVICE_RESULT={}\nEXIT_CODE={}\nEXIT_STATUS={}\n",
        word(service_result),
        word(exit_code),
        word(exit_status)
    )
}

/// The result word the helper writes for a run whose unit failed before
/// its program ran. systemd has no such word, so `run-ended` never
/// writes it.
const SETUP_FAILED: &str = "setup-failed";

/// "Not set up": the unit failed at one of systemd's own set-up steps,
/// named by its exit status when there is one.
fn setup_failed(status: Option<i32>) -> RunStatus {
    let step =
        status.and_then(|status| crate::systemd::setup_failure(status).map(|step| (step, status)));
    RunStatus::SetupFailed {
        message: match step {
            Some((step, status)) => format!(
                "the run's unit failed before it left a result, at {step} (exit status \
                 {status}); see the run's log"
            ),
            None => "the run's unit failed before it left a result; see the run's log".to_owned(),
        },
    }
}

/// The result file of a run that was not set up: read back, it gives
/// [`setup_failed`] of the same status.
fn setup_result(status: Option<i32>) -> String {
    match status {
        Some(status) => result_text(SETUP_FAILED, "exited", &status.to_string()),
        None => result_text(SETUP_FAILED, "", ""),
    }
}

/// What a result file says.
pub fn parse_result(text: &str) -> RunStatus {
    let value = |key: &str| {
        text.lines()
            .find_map(|line| line.strip_prefix(key)?.strip_prefix('='))
            .unwrap_or("")
    };
    let (result, code, status) = (
        value("SERVICE_RESULT"),
        value("EXIT_CODE"),
        value("EXIT_STATUS"),
    );
    let exited = (code == "exited")
        .then(|| status.parse::<i32>().ok())
        .flatten();
    let ended = |end, exit_code| RunStatus::Ended { end, exit_code };
    match result {
        // Written by the helper only, never by systemd: a unit that failed
        // at one of systemd's own set-up steps, the step's status kept.
        SETUP_FAILED => setup_failed(exited),
        "success" if exited == Some(0) => ended(RunEnd::Success, Some(0)),
        // A stop request: systemd counts the stop's signal as a clean end
        // of a unit of `Type=exec`, so the unit ends with `success` and a
        // killed process. That is neither a success nor a failure of the
        // program (C136(3)).
        "success" if code == "killed" => ended(RunEnd::Stopped, None),
        // An exit with a status of systemd's own set-up range is a unit
        // that was not set up, as systemd's record answers it
        // ([`from_record`]): one answer, whichever is read (C136(6)).
        "exit-code"
            if exited.is_some_and(|status| crate::systemd::setup_failure(status).is_some()) =>
        {
            setup_failed(exited)
        }
        "success" | "exit-code" | "signal" | "core-dump" => ended(RunEnd::Failed, exited),
        "timeout" => ended(RunEnd::TimedOut, None),
        "oom-kill" => ended(RunEnd::OomKilled, None),
        other => RunStatus::SetupFailed {
            message: format!(
                "the run's unit ended with the result `{}`",
                other.escape_debug()
            ),
        },
    }
}

/// The program of a run unit's `ExecStopPost`: writes the result file
/// into `dir`. Runs as root. The directory must be root's own and closed
/// to everyone else; no link is followed on the way to it.
pub fn ended(dir: &Path) -> Result<(), String> {
    if !rustix::process::getuid().is_root() {
        return Err("`run-ended` is run by systemd, as root".to_owned());
    }
    let relative = dir
        .strip_prefix("/")
        .map_err(|_| "the result directory is not an absolute path".to_owned())?;
    let root = files::open_root(Path::new("/")).map_err(|e| e.to_string())?;
    let dir = files::open_beneath(&root, relative).map_err(|e| e.to_string())?;
    let stat = files::stat_fd(&dir).map_err(|e| e.to_string())?;
    if stat.st_uid != 0 || stat.st_mode & 0o077 != 0 {
        return Err("the result directory is not root's own".to_owned());
    }
    let variable = |name: &str| std::env::var(name).unwrap_or_default();
    let text = result_text(
        &variable("SERVICE_RESULT"),
        &variable("EXIT_CODE"),
        &variable("EXIT_STATUS"),
    );
    write_result(&dir, &text, Writer::RunEnded).map(|_| ())
}

/// What a run's result says once the deadline's mark is taken into
/// account (C101). With the mark, an end that the stop explains is the
/// deadline's: the unit was stopped, killed by the signal that follows a
/// stop, or killed after it ignored the stop signal for the whole stop
/// time (systemd calls that end `timeout`). A unit that ended by itself, by
/// its own exit status or a lack of memory, keeps that end whether or not
/// the mark is there: it finished in the moment its deadline came. A run
/// that reached its own time limit in the same seconds as its deadline,
/// and ignored the stop signal, cannot be told from the stop's timeout and
/// is the deadline's too. Both are stopped.
pub fn with_deadline(status: RunStatus, marked: bool) -> RunStatus {
    match status {
        RunStatus::Ended {
            end: RunEnd::Stopped | RunEnd::Failed | RunEnd::TimedOut,
            exit_code: None,
        } if marked => RunStatus::Ended {
            end: RunEnd::Deadline,
            exit_code: None,
        },
        other => other,
    }
}

/// The program the deadline's timer starts, as root: makes the mark in
/// `dir`, the run's result directory, by an exclusive create (a mark that
/// is there already is left), and only then stops `unit`. `dir` is `None`
/// for a unit that is no run's: it is stopped with no mark. A failure to
/// make the mark is a failure of the program: the unit is not stopped
/// without it, as the end would then be read as a stop nobody asked for.
pub fn deadline_reached(
    dir: Option<&Path>,
    unit: &str,
    stop: &dyn Fn(&str) -> Result<(), String>,
) -> Result<(), String> {
    if !rustix::process::getuid().is_root() {
        return Err("`deadline` is run by systemd, as root".to_owned());
    }
    if let Some(dir) = dir {
        let relative = dir
            .strip_prefix("/")
            .map_err(|_| "the result directory is not an absolute path".to_owned())?;
        let root = files::open_root(Path::new("/")).map_err(|e| e.to_string())?;
        let dir = files::open_beneath(&root, relative).map_err(|e| e.to_string())?;
        let stat = files::stat_fd(&dir).map_err(|e| e.to_string())?;
        if stat.st_uid != 0 || stat.st_mode & 0o077 != 0 {
            return Err("the result directory is not root's own".to_owned());
        }
        make_mark(&dir)?;
    }
    stop(unit)
}

/// Makes the mark in `dir`; a mark that is there already is as good.
pub fn make_mark(dir: impl AsFd) -> Result<(), String> {
    match rustix::fs::openat(
        dir.as_fd(),
        DEADLINE_MARK,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::from_bits_truncate(0o600),
    ) {
        Ok(_) | Err(Errno::EXIST) => Ok(()),
        Err(e) => Err(format!("cannot make the deadline's mark: {e}")),
    }
}

/// Who writes a run's result, and so under which temporary name and
/// whether over a result that is there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Writer {
    /// `run-ended`, the unit's own last step: it knows how the unit
    /// ended, and its record replaces any other.
    RunEnded,
    /// The helper, from systemd's record of a unit that left no result:
    /// never over a result that is there.
    Helper,
}

/// What became of a result written with [`write_result`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Written {
    Written,
    /// A result was there already and was left as it was.
    WasThere,
}

/// Gives each result the helper writes a temporary name of its own.
static NEXT_TEMPORARY: AtomicU64 = AtomicU64::new(0);

/// Writes the result under a temporary name and renames it, so that a
/// reader sees the whole file or none. The temporary file is made new
/// (no link is followed, nothing there is opened) in `dir` itself, root's
/// and with mode 0600, and the rename stays in `dir`.
///
/// `run-ended` runs once for a unit and reuses its one name, so that a
/// step cut off and run again leaves nothing behind. The helper can be
/// asked about one run by two requests at once: each call writes under a
/// name of its own (C128(4)), so neither can remove or fill the other's
/// file, and the first rename wins.
pub fn write_result(dir: impl AsFd, text: &str, writer: Writer) -> Result<Written, String> {
    let dir = dir.as_fd();
    let create = |name: &str| {
        rustix::fs::openat(
            dir,
            name,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::from_bits_truncate(0o600),
        )
    };
    let cannot_create = |e: Errno| format!("cannot create the result file: {e}");
    let (temporary, file) = match writer {
        Writer::RunEnded => {
            let temporary = "result.tmp".to_owned();
            let _ = rustix::fs::unlinkat(dir, temporary.as_str(), rustix::fs::AtFlags::empty());
            let file = create(&temporary).map_err(cannot_create)?;
            (temporary, file)
        }
        Writer::Helper => {
            let mut tries = 0;
            loop {
                let temporary = format!(
                    "result.helper.{}.{}.tmp",
                    std::process::id(),
                    NEXT_TEMPORARY.fetch_add(1, Ordering::Relaxed)
                );
                match create(&temporary) {
                    Ok(file) => break (temporary, file),
                    // Left by an earlier helper with the same process id.
                    Err(Errno::EXIST) if tries < 16 => tries += 1,
                    Err(e) => return Err(cannot_create(e)),
                }
            }
        }
    };
    let temporary = temporary.as_str();
    let mut file = std::fs::File::from(file);
    let written = file
        .write_all(text.as_bytes())
        .and_then(|()| file.sync_all())
        .map_err(|e| format!("cannot write the result file: {e}"));
    drop(file);
    if let Err(e) = written {
        let _ = rustix::fs::unlinkat(dir, temporary, rustix::fs::AtFlags::empty());
        return Err(e);
    }
    let placed = match writer {
        Writer::RunEnded => rustix::fs::renameat(dir, temporary, dir, RUN_RESULT_FILE_NAME),
        Writer::Helper => rustix::fs::renameat_with(
            dir,
            temporary,
            dir,
            RUN_RESULT_FILE_NAME,
            rustix::fs::RenameFlags::NOREPLACE,
        ),
    };
    match placed {
        Ok(()) => Ok(Written::Written),
        Err(Errno::EXIST) if writer == Writer::Helper => {
            let _ = rustix::fs::unlinkat(dir, temporary, rustix::fs::AtFlags::empty());
            Ok(Written::WasThere)
        }
        Err(e) => {
            let _ = rustix::fs::unlinkat(dir, temporary, rustix::fs::AtFlags::empty());
            Err(format!("cannot put the result file in place: {e}"))
        }
    }
}

/// The text of the result file that says `status`, for a run whose unit
/// left none; `None` for an answer that is not an end.
fn result_of(status: &RunStatus) -> Option<String> {
    let RunStatus::Ended { end, exit_code } = status else {
        return None;
    };
    let text = match (end, exit_code) {
        (RunEnd::Success, _) => result_text("success", "exited", "0"),
        (RunEnd::Failed, Some(n)) => result_text("exit-code", "exited", &n.to_string()),
        (RunEnd::Failed, None) => result_text("signal", "", ""),
        (RunEnd::TimedOut, _) => result_text("timeout", "", ""),
        (RunEnd::OomKilled, _) => result_text("oom-kill", "", ""),
        // The file is the stop's; the deadline's mark beside it makes the
        // end the deadline's when it is read (C101).
        (RunEnd::Stopped | RunEnd::Deadline, _) => result_text("success", "killed", "TERM"),
        // No unit of this kind watches its trees (C140(2)).
        (RunEnd::TreeLimit, _) => return None,
    };
    // The file must say what was answered.
    let read = parse_result(&text);
    let read = with_deadline(read, matches!(end, RunEnd::Deadline));
    (read == *status).then_some(text)
}

fn running(state: UnitState) -> bool {
    matches!(state, UnitState::Activating | UnitState::Active)
}

/// An answer about a run.
struct Look {
    status: RunStatus,
    /// The answer is the same after the run's unit is reset: it was read
    /// from or written as the run's result, or nothing is left to read.
    lasting: bool,
}

/// An answer read from systemd's record of a run unit that failed and
/// left no result.
#[derive(Debug, PartialEq, Eq)]
struct FromRecord {
    status: RunStatus,
    /// For the log: what was answered, and why.
    what: String,
    /// The result file that says `status`.
    text: String,
}

/// How a run whose unit failed with no result ended, from systemd's own
/// record of the unit (C123(2), C128(1)):
///
/// 1. killed for its memory: the result is written by a process in the
///    unit's own control group, which a unit at its memory limit may not
///    get to run;
/// 2. no exit status and no signal: not set up;
/// 3. an exit, whatever its status (a status of systemd's set-up range
///    included), or a signal, at or after the unit's run-time limit by
///    systemd's own times, with systemd's word `timeout`: the limit ended
///    it, `timed_out`. A program may catch the limit's signal and exit
///    with any status; systemd keeps the first failure, so its word stays
///    `timeout`, and `run-ended` writes that word;
/// 4. otherwise, or when the times cannot tell: a status of systemd's
///    set-up range (200 to 243) is a unit that was not set up, 0 a success
///    (also when the times cannot tell, C139(6)), any other status a failure with
///    it, a signal a failure.
///
/// Both are needed for the limit (C136(4)). The word alone is not enough:
/// `timeout` is also what a stop-post step that ran out of time leaves, for
/// a program that ended before the limit. The times alone are not enough:
/// a program that ends by itself, or by a stop, just after the limit and
/// before systemd's timer fires, has another word, and `run-ended` writes
/// that word. With both, an end systemd made for the limit is `timed_out`,
/// and any other end is what `run-ended` would have written, whichever of
/// the two is read.
fn from_record(record: &UnitRecord) -> FromRecord {
    let ended = |end, exit_code| RunStatus::Ended { end, exit_code };
    let answer = |status: RunStatus, what: String, text: String| FromRecord { status, what, text };
    let end = |status: RunStatus, what: String| {
        let text = result_of(&status).unwrap_or_default();
        FromRecord { status, what, text }
    };
    if record.info.oom_killed {
        return end(
            ended(RunEnd::OomKilled, None),
            "that it was killed for its memory".to_owned(),
        );
    }
    let times = record.times.ended_at_limit();
    // The limit's own end: systemd's word, and its times agree.
    let by_limit = record.result == "timeout" && times == Ok(true);
    // Not the limit's end, for the note: before the limit, or after it
    // with another word than systemd's for the limit.
    let not_limit = match times {
        Ok(true) => format!(
            "after its time limit, with systemd's word `{}`, so not by the limit",
            record.result.escape_debug()
        ),
        _ => "before its time limit".to_owned(),
    };
    match (record.info.exit_code, record.info.signal) {
        (None, None) => answer(
            setup_failed(None),
            "that it was not set up (no exit status, no signal)".to_owned(),
            setup_result(None),
        ),
        (Some(status), _) if by_limit => end(
            ended(RunEnd::TimedOut, None),
            format!("that its time limit ended it (exit status {status} at the limit)"),
        ),
        (None, Some(signal)) if by_limit => end(
            ended(RunEnd::TimedOut, None),
            format!("that its time limit ended it (signal {signal} at the limit)"),
        ),
        (Some(status), _) if crate::systemd::setup_failure(status).is_some() => answer(
            setup_failed(Some(status)),
            format!("that it was not set up (exit status {status})"),
            setup_result(Some(status)),
        ),
        // Status 0 is a success on every kind (C139(6)): where the times
        // cannot tell, a word of the limit is not believed and the status
        // alone decides.
        (Some(0), _) => match times {
            Err(why) => end(
                ended(RunEnd::Success, Some(0)),
                format!(
                    "that it succeeded (exit status 0); whether its time limit ended it cannot \
                     be told, so the status decides: {why}"
                ),
            ),
            Ok(_) => end(
                ended(RunEnd::Success, Some(0)),
                format!("that it succeeded (exit status 0 {not_limit})"),
            ),
        },
        (Some(status), _) => end(
            ended(RunEnd::Failed, Some(status)),
            match times {
                Err(why) => format!(
                    "that it failed with exit status {status}; whether its time limit ended \
                     it cannot be told: {why}"
                ),
                Ok(_) => format!("that it failed with exit status {status} {not_limit}"),
            },
        ),
        // A stop: systemd counts the end by the signal of a stop as a
        // clean one, and so does the result file (C137(9)).
        (None, Some(signal)) if record.result == "success" => end(
            ended(RunEnd::Stopped, None),
            format!("that it was stopped, ended by signal {signal}, which systemd counts as clean"),
        ),
        (None, Some(signal)) => end(
            ended(RunEnd::Failed, None),
            match times {
                Err(why) => format!(
                    "that it failed, ended by signal {signal}; whether its time limit ended \
                     it cannot be told: {why}"
                ),
                Ok(_) => format!("that it failed, ended by signal {signal} {not_limit}"),
            },
        ),
    }
}

impl Helper {
    pub(crate) fn run_relative(instance: &InstanceId) -> PathBuf {
        Path::new("r").join(instance.as_str())
    }

    /// Takes the run for one request. The walks of a run's directories
    /// can take long and are made without the lock every request needs;
    /// this keeps two requests off the same run instead.
    fn busy(&self, run: RunId) -> Done<Busy<'_>> {
        let mut busy = self.busy_runs.lock().unwrap_or_else(|e| e.into_inner());
        if !busy.insert(run) {
            return Err(Refusal::refused(
                "another request is working on this run; ask again when it is done",
            ));
        }
        Ok(Busy { helper: self, run })
    }

    /// The result directory of an instance id, if there is one. It must
    /// be root's.
    fn result_dir(&self, instance: &InstanceId) -> Done<Option<OwnedFd>> {
        let run_root = files::open_root(&self.policy.run_dir)?;
        let relative = Self::run_relative(instance).join(RUN_RESULT_DIR_NAME);
        let dir = match files::open_beneath(&run_root, &relative) {
            Ok(dir) => dir,
            Err(FileError::NotFound(_)) => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        if files::stat_fd(&dir)?.st_uid != 0 {
            return Err(Refusal::refused(
                "the run's result directory does not belong to root; it was not made by the \
                 helper",
            ));
        }
        Ok(Some(dir))
    }

    /// Whether the unit of `instance` was started for `run`: the helper
    /// wrote the run's id into the result directory when it started the
    /// unit. `false` when there is no result directory, so no unit was
    /// started under this instance id. A request that names a run and the
    /// instance id of another run is refused.
    ///
    /// The result directory is in `/run` and is gone after a restart of
    /// the host. Then the file the helper wrote into the run's own
    /// directory at the start says which instance id the run has. A file
    /// that says nothing counts as no file: `false`, and not a refusal,
    /// which would be the answer for ever and leave the run's directory
    /// where nothing could remove it. That is safe because of what the
    /// callers do with `false`: `run_status` then looks for the unit of
    /// this instance id only, and finds none; `finish_run` and
    /// `remove_run` touch the directory only when nothing in it is in the
    /// hands of a space's user ([`Helper::nothing_given`]). Where
    /// something is, it was given under an instance id nobody can name
    /// any more, and its unit may still write there: that stays refused.
    fn bound(&self, run: RunId, instance: &InstanceId) -> Done<bool> {
        let other_run = || {
            Refusal::new(
                HelperErrorCode::OtherRun,
                "this instance id was not started for this run; a run is named by the ids it \
                 was started with",
            )
        };
        let Some(dir) = self.result_dir(instance)? else {
            let Some(scratch) = self.open_scratch(run)? else {
                return Ok(false);
            };
            return match Self::start_record(&scratch, run)? {
                Started::Never | Started::Unreadable => Ok(false),
                Started::As(started) if &started == instance => Ok(true),
                Started::As(_) => Err(other_run()),
            };
        };
        let name = OsStr::new(RUN_ID_FILE_NAME);
        let written = match files::stat_at(&dir, name)? {
            Some(_) => {
                let (_, content) = files::read_owned_file(&dir, name, 0, 64)?;
                String::from_utf8_lossy(&content).trim().to_owned()
            }
            None => String::new(),
        };
        if written != run.to_string() {
            return Err(other_run());
        }
        Ok(true)
    }

    /// What the record of a start in `scratch`, the directory of `run`,
    /// says.
    fn start_record(scratch: &OwnedFd, run: RunId) -> Done<Started> {
        let name = OsStr::new(RUN_STARTED_FILE_NAME);
        if files::stat_at(scratch, name)?.is_none() {
            return Ok(Started::Never);
        }
        let content = match files::read_owned_file(scratch, name, 0, RUN_STARTED_MAX_BYTES) {
            Ok((_, content)) => content,
            // Not a plain file of root's, or too large: not the helper's.
            Err(FileError::Refused(_)) => return Ok(Started::Unreadable),
            // Gone since the look above.
            Err(FileError::NotFound(_)) => return Ok(Started::Never),
            Err(e) => return Err(e.into()),
        };
        Ok(match parse_run_started(&content) {
            Some((of_run, instance)) if of_run == run => Started::As(instance),
            _ => Started::Unreadable,
        })
    }

    /// Writes the file that says under which instance id a run was
    /// started. A file that is there must say the same.
    ///
    /// The file appears whole or not at all: it is written under another
    /// name, synced, renamed, and the directory is synced, so that a
    /// power failure leaves the old state or the new one. A file that is
    /// there and says nothing is replaced while nothing in the directory
    /// is in the hands of a space's user: then no unit was started for
    /// this run. Where something is, the run was started and nobody can
    /// say under which id; it is not started again.
    fn record_start(&self, scratch: &OwnedFd, run: RunId, instance: &InstanceId) -> Done<()> {
        match Self::start_record(scratch, run)? {
            Started::As(started) => {
                return if &started == instance {
                    Ok(())
                } else {
                    Err(Refusal::refused(
                        "this run was started under another instance id; a run is started once",
                    ))
                };
            }
            Started::Unreadable => self.nothing_given(scratch)?,
            Started::Never => {}
        }
        let failed = |e: &dyn std::fmt::Display| {
            Refusal::failed(format!("cannot record the run's instance id: {e}"))
        };
        let temporary = OsStr::new(STARTED_TEMPORARY);
        let none = rustix::fs::AtFlags::empty();
        match rustix::fs::unlinkat(scratch, temporary, none) {
            Ok(()) | Err(Errno::NOENT) => {}
            Err(e) => return Err(failed(&e)),
        }
        let flags =
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let file = rustix::fs::openat(scratch, temporary, flags, Mode::from_bits_truncate(0o644))
            .map_err(|e| failed(&e))?;
        // The Hub reads it when it looks for directories that were left
        // behind; only root writes it.
        rustix::fs::fchmod(&file, Mode::from_bits_truncate(0o644)).map_err(|e| failed(&e))?;
        let mut file = std::fs::File::from(file);
        file.write_all(run_started_text(run, instance).as_bytes())
            .and_then(|()| file.sync_all())
            .map_err(|e| failed(&e))?;
        drop(file);
        rustix::fs::renameat(scratch, temporary, scratch, RUN_STARTED_FILE_NAME)
            .map_err(|e| failed(&e))?;
        // The new name is on the disk only when the directory is.
        rustix::fs::fsync(scratch).map_err(|e| failed(&e))
    }

    /// Refuses when a directory of the run's is in the hands of a run's
    /// user although no unit was started under this instance id: the run
    /// was started under another one.
    fn nothing_given(&self, scratch: &OwnedFd) -> Done<()> {
        for name in [RUN_WORK_NAME, RUN_OUTPUT_NAME] {
            if let Ok(dir) = files::open_dir(scratch, OsStr::new(name))
                && self.run_user(&dir)?.is_some()
            {
                return Err(Refusal::refused(
                    "this run was started under another instance id; a run is named by the \
                     ids it was started with",
                ));
            }
        }
        Ok(())
    }

    /// The result file of a run, if there is one.
    fn read_result(&self, instance: &InstanceId) -> Done<Option<RunStatus>> {
        let Some(dir) = self.result_dir(instance)? else {
            return Ok(None);
        };
        if files::stat_at(&dir, OsStr::new(RUN_RESULT_FILE_NAME))?.is_none() {
            return Ok(None);
        }
        let (_, content) =
            files::read_owned_file(&dir, OsStr::new(RUN_RESULT_FILE_NAME), 0, MAX_RESULT)?;
        let marked = files::stat_at(&dir, OsStr::new(DEADLINE_MARK))?.is_some();
        Ok(Some(with_deadline(
            parse_result(&String::from_utf8_lossy(&content)),
            marked,
        )))
    }

    pub(crate) fn run_status(&self, run: RunId, instance: &InstanceId) -> Done<RunStatus> {
        self.bound(run, instance)?;
        Ok(self.look(run, instance)?.status)
    }

    /// How the run is doing, and whether that answer holds after its unit
    /// is reset.
    fn look(&self, run: RunId, instance: &InstanceId) -> Done<Look> {
        let lasting = |status| Look {
            status,
            lasting: true,
        };
        if let Some(status) = self.read_result(instance)? {
            return Ok(lasting(status));
        }
        let unit = self.policy.layout.prefix().run_unit(instance);
        let record = self.systemd.status(&unit)?;
        // The unit may have ended between the two looks.
        if let Some(status) = self.read_result(instance)? {
            return Ok(lasting(status));
        }
        // A run that ended with no result is answered from systemd's own
        // record of its unit (C123(2), C128). What systemd said of the
        // unit is logged, so that the cause can be read afterwards.
        let note = |what: &str| {
            let said = match &record {
                Some(record) => format!(
                    "systemd: state {:?}, result {:?}, exit status {:?}, signal {:?}, \
                     killed for memory {}, stop-post step {}, active since {} us, program \
                     exited at {} us, run-time limit {} us (monotonic)",
                    record.info.state,
                    record.result,
                    record.info.exit_code,
                    record.info.signal,
                    record.info.oom_killed,
                    match record.stop_post {
                        Some((1, status)) => format!("exited with {status}"),
                        Some((2 | 3, signal)) => format!("killed by signal {signal}"),
                        Some((code, status)) => format!("ended with code {code}, status {status}"),
                        None => "not ended".to_owned(),
                    },
                    record.times.active_enter,
                    record.times.main_exit,
                    record.times.runtime_max,
                ),
                None => "systemd knows no such unit".to_owned(),
            };
            self.log.write(&Record {
                subject: Some(unit.clone()),
                ..Record::new(
                    Event::Done,
                    format!("the run's unit left no result; answered {what}. {said}"),
                )
            });
        };
        let answer = match &record {
            Some(record) if running(record.info.state) => {
                return Ok(Look {
                    status: RunStatus::Running,
                    lasting: false,
                });
            }
            Some(record) if record.info.state == UnitState::Failed => from_record(record),
            // Nothing is left of the unit to read again.
            _ => {
                note("lost");
                return Ok(lasting(RunStatus::Lost));
            }
        };
        // The answer is written as the run's result before it is given,
        // so that it outlives the unit, which `finish_run` resets: a Hub
        // that asks again, after a restart or for an answer it did not
        // hear, gets the same end. A result that is there wins. An answer
        // that could not be written is given all the same, and the unit is
        // not reset (C128(3)): the next look reads systemd's record again.
        let what = answer.what;
        let recorded = if parse_result(&answer.text) == answer.status {
            self.record_result(run, instance, &answer.text)
        } else {
            Err("the answer cannot be written as a result".to_owned())
        };
        match recorded {
            Ok(Written::Written) => {
                note(&format!("{what}; recorded as the run's result"));
                // Read back, so that the deadline's mark beside it counts.
                Ok(lasting(
                    self.read_result(instance)?.unwrap_or(answer.status),
                ))
            }
            Ok(Written::WasThere) => match self.read_result(instance)? {
                Some(there) => {
                    note(&format!(
                        "{what}; a result appeared meanwhile and is the answer"
                    ));
                    Ok(lasting(there))
                }
                None => {
                    note(&what);
                    Ok(Look {
                        status: answer.status,
                        lasting: false,
                    })
                }
            },
            Err(why) => {
                note(&format!(
                    "{what}; the result could not be recorded, so the unit is kept for the \
                     next look to read again: {why}"
                ));
                Ok(Look {
                    status: answer.status,
                    lasting: false,
                })
            }
        }
    }

    /// Writes `text` as the result of `run`, whose unit left none, into
    /// the run's result directory: root's own (checked by `result_dir` on
    /// this very descriptor), closed to everyone else, and holding this
    /// run's id. The id is read again here, on the directory written into:
    /// the Hub's user owns the directory around it and can put another
    /// run's result directory in its place after the run was checked.
    fn record_result(
        &self,
        run: RunId,
        instance: &InstanceId,
        text: &str,
    ) -> Result<Written, String> {
        let dir = self
            .result_dir(instance)
            .map_err(|refusal| refusal.message)?
            .ok_or("the run has no result directory")?;
        let stat = files::stat_fd(&dir).map_err(|e| e.to_string())?;
        if stat.st_mode & 0o077 != 0 {
            return Err("the result directory is not root's own".to_owned());
        }
        let (_, id) = files::read_owned_file(&dir, OsStr::new(RUN_ID_FILE_NAME), 0, 64)
            .map_err(|e| e.to_string())?;
        if String::from_utf8_lossy(&id).trim() != run.to_string() {
            return Err("the result directory is not this run's".to_owned());
        }
        write_result(&dir, text, Writer::Helper)
    }

    pub(crate) fn start_run(&self, operation: &Operation) -> Done<Reply> {
        let Operation::StartRun {
            run_id,
            instance_id,
            space_id,
            bundle_path,
            env_path,
            interpreter_path,
            tool_paths,
            command,
            workdir,
            limits,
            network,
            loopback,
            timeout_ms,
            copy,
            output,
            env_file: _,
            hub_socket_dir,
            volumes,
        } = operation
        else {
            unreachable!("called for `start_run` only");
        };
        // Held until the unit is started: a move of the space waits for
        // it, and sees the unit.
        let _starting = self.starting(*space_id)?;
        let policy = &self.policy;
        let layout = &policy.layout;
        let data = self.data_root()?;
        let name = self.policy.layout.prefix().run_unit(instance_id);
        let _alone = self.starting_unit(&name)?;
        if self.systemd.status(&name)?.is_some() {
            return Err(Refusal::refused(format!(
                "the unit `{name}` exists already; a run is started once"
            )));
        }

        // The bundle: exactly `bundles/<space>/<bundle id>`.
        let bundles = PathBuf::from("bundles").join(space_id.to_string());
        let bundle_name = bundle_path
            .strip_prefix(layout.data_dir().join(&bundles))
            .ok()
            .and_then(|rest| rest.to_str())
            .filter(|name| name.parse::<BundleId>().is_ok())
            .ok_or_else(|| Refusal::invalid("the bundle path does not end in a bundle id"))?;
        let bundle = files::open_beneath(&data, &bundles.join(bundle_name))?;
        self.hub_owned(&bundle, "the bundle")?;

        let environment = match env_path {
            Some(env_path) => {
                let key = env_path
                    .file_name()
                    .ok_or_else(|| Refusal::invalid("the environment path has no key"))?;
                let environment = files::open_beneath(&data, &Path::new("envs").join(key))?;
                self.hub_owned(&environment, "the environment")
                    .map_err(|_| {
                        Refusal::refused(
                            "the environment does not belong to the Hub's user: it is not \
                             finished",
                        )
                    })?;
                Some((env_path.as_path(), environment))
            }
            None => None,
        };

        // The space's user is the owner of its data directory.
        let space_data = Path::new("spaces").join(space_id.to_string()).join("data");
        let space = files::open_beneath(&data, &space_data).map_err(|e| match e {
            FileError::NotFound(_) => {
                Refusal::refused("the space has no data directory; ask for `prepare_space` first")
            }
            e => e.into(),
        })?;
        let user = self.user_of(&space, "the space's data directory")?;
        self.account(user)?;
        // Taken until this returns: the unit's process exists by then.
        let volumes = self.volumes_of_start(user, volumes)?;
        let unit_volumes = volumes
            .iter()
            .map(|volume| volume.as_unit())
            .collect::<Done<Vec<_>>>()?;

        // The runtime directory, the environment file in it, and the
        // result directory, which is root's.
        let run_root = files::open_root(&policy.run_dir)?;
        let run = files::open_beneath(&run_root, &Self::run_relative(instance_id))?;
        self.hub_owned(&run, "the run's runtime directory")?;
        let (env_file, content) = files::read_owned_file(
            &run,
            OsStr::new(ENV_FILE_NAME),
            policy.hub.uid,
            launch::MAX_ENVIRONMENT,
        )?;
        launch::parse_environment(&content).map_err(Refusal::invalid)?;

        let _busy = self.busy(*run_id)?;
        // The record of the start comes first: before the result
        // directory, which later requests take as proof that this
        // instance id is the run's, and before anything is given away,
        // so that what is given can always be traced to the instance id
        // it was given under.
        let scratch = files::open_beneath(&data, &Path::new("runs").join(run_id.to_string()))?;
        self.hub_owned(&scratch, "the run's directory")?;
        self.record_start(&scratch, *run_id, instance_id)?;
        let guard = self.lock()?;
        let root = Owner { uid: 0, gid: 0 };
        let result = files::create_dir(&run, OsStr::new(RUN_RESULT_DIR_NAME), root, 0o700)
            .map_err(|e| {
                Refusal::refused(format!("the run's result directory cannot be made: {e}"))
            })?;
        // Which run this instance id is for. Later requests must name both.
        let id_file = rustix::fs::openat(
            &result,
            RUN_ID_FILE_NAME,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::from_bits_truncate(0o600),
        )
        .map_err(|e| Refusal::failed(format!("cannot record the run's id: {e}")))?;
        std::fs::File::from(id_file)
            .write_all(run_id.to_string().as_bytes())
            .map_err(|e| Refusal::failed(format!("cannot record the run's id: {e}")))?;
        drop(guard);

        // The run's own directories: the Hub made them, the run's user
        // gets them. One that was given away already is not given twice.
        // Giving a working copy away is a walk of every file in it. It is
        // made without the lock: nothing else touches this run's
        // directories while the run is taken.
        let give = |name: &str, wanted: bool| -> Done<Option<OwnedFd>> {
            if !wanted {
                return Ok(None);
            }
            let dir = files::open_dir(&scratch, OsStr::new(name))?;
            self.hub_owned(&dir, &format!("the run's `{name}` directory"))?;
            drop(dir);
            files::hand_over(&scratch, OsStr::new(name), user, Modes::OwnerWritable)?;
            Ok(Some(files::open_dir(&scratch, OsStr::new(name))?))
        };
        let work = give(RUN_WORK_NAME, *copy)?;
        let out = give(RUN_OUTPUT_NAME, *output)?;
        if let Some(out) = &out
            && !files::entries(out)?.is_empty()
        {
            return Err(Refusal::refused("the run's output directory is not empty"));
        }

        // The working directory: a real directory, with no link on the
        // way, in the working copy or in the bundle.
        let work_path = layout.run_work(*run_id);
        let output_path = layout.run_output(*run_id);
        match &work {
            Some(work) => {
                let inside = workdir.strip_prefix(&work_path).map_err(|_| {
                    Refusal::invalid("the working directory is not inside the working copy")
                })?;
                files::open_beneath(work, inside)?;
            }
            None => {
                let inside = workdir.strip_prefix(bundle_path).map_err(|_| {
                    Refusal::invalid("the working directory is not inside the bundle")
                })?;
                files::open_beneath(&bundle, inside)?;
            }
        }

        let hub_socket = self.hub_socket(&run_root, instance_id, hub_socket_dir.is_some(), user)?;
        let hub_socket_path = layout.hub_socket_dir(instance_id);
        let log = self.open_log(&data, "logs/runs", format!("{run_id}.log"))?;
        let with_network = *network == Network::Allow;
        if with_network {
            self.network_up(&name)?;
        }
        let data_dir = layout.space_data(*space_id);
        let result_dir = layout.run_result_dir(instance_id);
        let checked_work = match &work {
            Some(work) => Some(mounted::checked(&work_path, work)?),
            None => None,
        };
        let checked_output = match &out {
            Some(out) => Some(mounted::checked(&output_path, out)?),
            None => None,
        };
        let checked_environment = match &environment {
            Some((path, fd)) => Some(mounted::checked(path, fd)?),
            None => None,
        };
        let unit = unit::run(
            &policy.host,
            &RunParams {
                instance_id,
                user,
                bundle: mounted::checked(bundle_path, &bundle)?,
                environment: checked_environment,
                interpreter: interpreter_path.as_deref(),
                data: mounted::checked(&data_dir, &space)?,
                work: checked_work,
                output: checked_output,
                tools: tool_paths,
                result_dir: &result_dir,
                hub_socket: match &hub_socket {
                    Some(dir) => Some(mounted::checked(&hub_socket_path, dir)?),
                    None => None,
                },
                workdir,
                command,
                limits,
                network: *network,
                loopback: *loopback,
                timeout: Duration::from_millis(*timeout_ms),
                volumes: &unit_volumes,
            },
        );
        let started = Self::null().and_then(|null| {
            Ok(self.systemd.start(
                &unit,
                Handles {
                    environment: Some(env_file.as_fd()),
                    log: log.as_fd(),
                    null: null.as_fd(),
                },
            )?)
        });
        if started.is_err() {
            if !volumes.is_empty() {
                self.end_failed_start(&name);
            }
            let _ = self.systemd.stop(&name);
            let _ = self.systemd.reset_failed(&name);
            if with_network {
                self.network_down(&name);
            }
        }
        started?;
        Ok(Reply::Done)
    }

    /// The user a run's directory was given to, if it was given to one.
    fn run_user(&self, dir: &OwnedFd) -> Done<Option<u32>> {
        let stat = files::stat_fd(dir)?;
        Ok(
            (self.policy.in_range(stat.st_uid) && stat.st_gid == stat.st_uid)
                .then_some(stat.st_uid),
        )
    }

    fn open_scratch(&self, run: RunId) -> Done<Option<OwnedFd>> {
        let data = self.data_root()?;
        match files::open_beneath(&data, &Path::new("runs").join(run.to_string())) {
            Ok(dir) => Ok(Some(dir)),
            Err(FileError::NotFound(_)) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    fn remove_in(&self, scratch: &OwnedFd, name: &str, subject: &str) -> Done<()> {
        if let Some(removal) = files::remove_tree(scratch, OsStr::new(name))? {
            self.note_removal(subject, &removal);
        }
        Ok(())
    }

    pub(crate) fn finish_run(
        &self,
        run: RunId,
        instance: &InstanceId,
        keep_output: bool,
    ) -> Done<Reply> {
        let unit = self.policy.layout.prefix().run_unit(instance);
        // The check looks at every file once: nothing may still write.
        let deadline = Instant::now() + FINISH_WAIT;
        while self
            .systemd
            .status(&unit)?
            .is_some_and(|r| running(r.info.state))
        {
            if Instant::now() >= deadline {
                return Err(Refusal::refused(
                    "the run's unit is still running; a run is finished after it ended",
                ));
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let _busy = self.busy(run)?;
        let bound = self.bound(run, instance)?;
        let look = self.look(run, instance)?;
        let status = look.status;
        // A unit whose end was not recorded keeps systemd's record of it,
        // the only one there is, for the next look (C128(3)); `remove_run`
        // resets it in any case.
        if look.lasting {
            let _ = self.systemd.reset_failed(&unit);
        }
        self.release(&unit);
        if !self.is_known(&unit) {
            self.network_down(&unit);
        }

        // The lock is held for the look at the run's directory only. What
        // follows walks, copies and removes this run's own trees, which
        // can take minutes, and must not hold up every other request.
        let scratch = {
            let _guard = self.lock()?;
            let Some(scratch) = self.open_scratch(run)? else {
                return Ok(Reply::RunFinished {
                    finished: RunFinished {
                        status,
                        output: OutputTree::None,
                    },
                });
            };
            self.hub_owned(&scratch, "the run's directory")?;
            if !bound {
                self.nothing_given(&scratch)?;
            }
            scratch
        };
        self.remove_in(&scratch, RUN_WORK_NAME, &unit)?;
        let succeeded = matches!(
            status,
            RunStatus::Ended {
                end: RunEnd::Success,
                ..
            }
        );
        let name = OsStr::new(RUN_OUTPUT_NAME);
        let hub = self.policy.hub;
        // A call that was cut off after its copy was complete: the copy
        // takes its place now.
        if keep_output
            && succeeded
            && output::finished_copy_waits(&scratch, name, hub)
                .map_err(|e| Refusal::failed(e.to_string()))?
        {
            let top_is_hubs = match files::open_dir(&scratch, name) {
                Ok(top) => files::stat_fd(&top)?.st_uid == hub.uid,
                Err(_) => false,
            };
            if !top_is_hubs {
                output::put_in_place(&scratch, name).map_err(|e| Refusal::failed(e.to_string()))?;
            }
        }
        let output = match files::stat_at(&scratch, name)? {
            // Refused by an earlier call whose answer the Hub did not hear:
            // the same refusal again.
            None if keep_output && succeeded => {
                self.refused_before(instance)?.unwrap_or(OutputTree::None)
            }
            None => OutputTree::None,
            Some(_) if !(keep_output && succeeded) => {
                self.remove_in(&scratch, RUN_OUTPUT_NAME, &unit)?;
                OutputTree::None
            }
            Some(_) => {
                let top = files::open_dir(&scratch, name)?;
                let path = self.policy.layout.run_output(run);
                let limits = self.policy.output_limits;
                let handed = if files::stat_fd(&top)?.st_uid == hub.uid {
                    // Handed over by an earlier call that the Hub did not
                    // hear the answer of: counted again, changed no more.
                    output::check(&scratch, name, hub.uid, limits)
                } else {
                    match self.run_user(&top)? {
                        Some(from) => output::hand_over(&scratch, name, from, hub, limits),
                        None => Err(OutputError::Refused(
                            "the output directory does not belong to a user of \
                             `isolation.uid_range`"
                                .to_owned(),
                        )),
                    }
                };
                drop(top);
                match handed {
                    Ok(counted) => OutputTree::Accepted {
                        path,
                        size: counted.bytes,
                        files: counted.files,
                    },
                    Err(error) => {
                        let verdict = match error {
                            OutputError::Refused(reason) => OutputTree::Refused { reason },
                            OutputError::TooLarge(reason) => OutputTree::TooLarge { reason },
                            // The copy is removed below with the run's
                            // tree, which gives the room back.
                            OutputError::NoSpace(reason) => OutputTree::NoSpace { reason },
                            // This says nothing about the output. It all
                            // stays where it is, and the next call takes
                            // it over: from the run's tree, or from a
                            // finished copy.
                            OutputError::Failed(reason) => return Err(Refusal::failed(reason)),
                        };
                        // Kept first: once the tree is gone, nothing else
                        // could tell a next call why.
                        self.keep_refusal(instance, &verdict)?;
                        // A tree that was refused is not trusted: it goes.
                        // It is moved aside first, which cannot fail
                        // because of what is in it: a process of the
                        // space's user that still adds to the tree can
                        // hold up its removal, and `remove_run` removes
                        // what is left then.
                        let aside = output::replaced_name(name);
                        let _ = files::remove_tree(&scratch, &aside);
                        if rustix::fs::renameat(&scratch, name, &scratch, &aside).is_err() {
                            self.remove_in(&scratch, RUN_OUTPUT_NAME, &unit)?;
                        }
                        verdict
                    }
                }
            }
        };
        // The run's own tree, moved aside, and a copy that was not
        // finished. A process of the space's user that still adds to the
        // run's tree can keep it from being removed now; `remove_run`
        // removes it then.
        self.remove_leftovers(&scratch, &unit);
        Ok(Reply::RunFinished {
            finished: RunFinished { status, output },
        })
    }

    /// Writes into the run's result directory, which is root's, why its
    /// output was refused. The file appears whole or not at all.
    fn keep_refusal(&self, instance: &InstanceId, verdict: &OutputTree) -> Done<()> {
        let cannot =
            |e: &dyn std::fmt::Display| Refusal::failed(format!("cannot record a refusal: {e}"));
        let Some(dir) = self.result_dir(instance)? else {
            return Err(cannot(&"the run has no result directory"));
        };
        let text = serde_json::to_vec(verdict).map_err(|e| cannot(&e))?;
        let unfinished = format!("{RUN_REFUSED_FILE_NAME}.tmp");
        match rustix::fs::unlinkat(&dir, &unfinished, AtFlags::empty()) {
            Ok(()) | Err(Errno::NOENT) => {}
            Err(e) => return Err(cannot(&e)),
        }
        let file = rustix::fs::openat(
            &dir,
            &unfinished,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::from_bits_truncate(0o600),
        )
        .map_err(|e| cannot(&e))?;
        std::fs::File::from(file)
            .write_all(&text)
            .map_err(|e| cannot(&e))?;
        rustix::fs::renameat(&dir, &unfinished, &dir, RUN_REFUSED_FILE_NAME).map_err(|e| cannot(&e))
    }

    /// What [`Self::keep_refusal`] wrote, if it did.
    fn refused_before(&self, instance: &InstanceId) -> Done<Option<OutputTree>> {
        let Some(dir) = self.result_dir(instance)? else {
            return Ok(None);
        };
        let name = OsStr::new(RUN_REFUSED_FILE_NAME);
        if files::stat_at(&dir, name)?.is_none() {
            return Ok(None);
        }
        let (_, text) = files::read_owned_file(&dir, name, 0, RUN_REFUSED_MAX_BYTES)?;
        serde_json::from_slice(&text)
            .map(Some)
            .map_err(|e| Refusal::failed(format!("cannot read why the output was refused: {e}")))
    }

    /// Removes what a hand-over leaves beside the output. Not being able
    /// to is not an error here: `remove_run` tries again.
    fn remove_leftovers(&self, scratch: &OwnedFd, unit: &str) {
        let name = OsStr::new(RUN_OUTPUT_NAME);
        for leftover in [output::staging_name(name), output::replaced_name(name)] {
            if let Ok(Some(removal)) = files::remove_tree(scratch, &leftover) {
                self.note_removal(unit, &removal);
            }
        }
    }

    pub(crate) fn remove_run(&self, run: RunId, instance: &InstanceId) -> Done<Reply> {
        let unit = self.policy.layout.prefix().run_unit(instance);
        if self
            .systemd
            .status(&unit)?
            .is_some_and(|r| running(r.info.state))
        {
            return Err(Refusal::refused(
                "the run's unit is still running; stop it first",
            ));
        }
        let _ = self.systemd.reset_failed(&unit);
        self.release(&unit);
        if !self.is_known(&unit) {
            self.network_down(&unit);
        }
        let _busy = self.busy(run)?;
        let bound = self.bound(run, instance)?;
        let scratch = {
            let _guard = self.lock()?;
            match self.open_scratch(run)? {
                Some(scratch) => {
                    self.hub_owned(&scratch, "the run's directory")?;
                    if !bound {
                        self.nothing_given(&scratch)?;
                    }
                    Some(scratch)
                }
                None => None,
            }
        };
        // The removals are made without the lock, as in `finish_run`.
        if let Some(scratch) = scratch {
            let name = OsStr::new(RUN_OUTPUT_NAME);
            for leftover in [output::staging_name(name), output::replaced_name(name)] {
                if let Some(removal) = files::remove_tree(&scratch, &leftover)? {
                    self.note_removal(&unit, &removal);
                }
            }
            // What the Hub's user owns it removes itself; what was given
            // to the run's user, and never taken back, goes here.
            for name in [RUN_WORK_NAME, RUN_OUTPUT_NAME] {
                if let Ok(dir) = files::open_dir(&scratch, OsStr::new(name))
                    && self.run_user(&dir)?.is_some()
                {
                    drop(dir);
                    self.remove_in(&scratch, name, &unit)?;
                }
            }
            // What a start that was cut off left.
            let _ = rustix::fs::unlinkat(&scratch, STARTED_TEMPORARY, rustix::fs::AtFlags::empty());
            // Last: until here a request that is repeated finds the run
            // under its instance id.
            match rustix::fs::unlinkat(
                &scratch,
                RUN_STARTED_FILE_NAME,
                rustix::fs::AtFlags::empty(),
            ) {
                Ok(()) | Err(Errno::NOENT) => {}
                Err(e) => {
                    return Err(Refusal::failed(format!(
                        "cannot remove the record of the run's start: {e}"
                    )));
                }
            }
        }
        let run_root = files::open_root(&self.policy.run_dir)?;
        match files::open_beneath(&run_root, &Self::run_relative(instance)) {
            Ok(dir) => {
                self.hub_owned(&dir, "the run's runtime directory")?;
                if let Some(removal) = files::remove_tree(&dir, OsStr::new(RUN_RESULT_DIR_NAME))? {
                    self.note_removal(&unit, &removal);
                }
            }
            Err(FileError::NotFound(_)) => {}
            Err(e) => return Err(e.into()),
        }
        Ok(Reply::Done)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_result_file_says_how_the_run_ended() {
        let ended = |end, exit_code| RunStatus::Ended { end, exit_code };
        let cases = [
            (("success", "exited", "0"), ended(RunEnd::Success, Some(0))),
            (("exit-code", "exited", "3"), ended(RunEnd::Failed, Some(3))),
            (("signal", "killed", "KILL"), ended(RunEnd::Failed, None)),
            (("core-dump", "dumped", "SEGV"), ended(RunEnd::Failed, None)),
            (("timeout", "killed", "TERM"), ended(RunEnd::TimedOut, None)),
            (
                ("oom-kill", "killed", "KILL"),
                ended(RunEnd::OomKilled, None),
            ),
            // A stop request: systemd calls that a success. It is a stop,
            // not the program's failure (C136(3)).
            (("success", "killed", "TERM"), ended(RunEnd::Stopped, None)),
            (("success", "killed", "INT"), ended(RunEnd::Stopped, None)),
            // A status of systemd's set-up range is a unit that was not
            // set up, as systemd's record answers it (C136(6)).
            (("exit-code", "exited", "226"), setup_failed(Some(226))),
            (("exit-code", "exited", "200"), setup_failed(Some(200))),
            (("exit-code", "exited", "243"), setup_failed(Some(243))),
            (
                ("exit-code", "exited", "199"),
                ended(RunEnd::Failed, Some(199)),
            ),
            (
                ("exit-code", "exited", "244"),
                ended(RunEnd::Failed, Some(244)),
            ),
        ];
        for ((result, code, status), expected) in cases {
            let text = result_text(result, code, status);
            assert_eq!(parse_result(&text), expected, "{text}");
        }
        assert!(matches!(
            parse_result(&result_text("resources", "", "")),
            RunStatus::SetupFailed { .. }
        ));
        // An empty or damaged file is not a success.
        for text in ["", "garbage", "SERVICE_RESULT=success\n", "EXIT_STATUS=0\n"] {
            assert!(
                !matches!(
                    parse_result(text),
                    RunStatus::Ended {
                        end: RunEnd::Success,
                        ..
                    }
                ),
                "{text}"
            );
        }
    }

    #[test]
    fn nothing_but_short_words_reaches_the_result_file() {
        let text = result_text("success\nEXIT_CODE=exited", "a b/../c", &"9".repeat(500));
        assert_eq!(text.lines().count(), 3);
        assert!(text.len() < 200);
        assert!(!text.contains('/'));
    }

    #[test]
    fn the_result_appears_whole() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = files::open_root(tmp.path()).unwrap();
        write_result(
            &dir,
            &result_text("exit-code", "exited", "2"),
            Writer::RunEnded,
        )
        .unwrap();
        // A second end overwrites, and a stale temporary file is no
        // obstacle.
        std::fs::write(tmp.path().join("result.tmp"), "old").unwrap();
        write_result(
            &dir,
            &result_text("success", "exited", "0"),
            Writer::RunEnded,
        )
        .unwrap();
        let text = std::fs::read_to_string(tmp.path().join(RUN_RESULT_FILE_NAME)).unwrap();
        assert_eq!(
            parse_result(&text),
            RunStatus::Ended {
                end: RunEnd::Success,
                exit_code: Some(0)
            }
        );
        assert!(!tmp.path().join("result.tmp").exists());
        // The helper never writes over a result that is there.
        assert_eq!(
            write_result(&dir, &result_text("timeout", "", ""), Writer::Helper),
            Ok(Written::WasThere)
        );
        let again = std::fs::read_to_string(tmp.path().join(RUN_RESULT_FILE_NAME)).unwrap();
        assert_eq!(again, text);
        assert!(!tmp.path().join("result.helper.tmp").exists());
    }

    /// Two looks at one run that write its result at the same moment: each
    /// writes under a name of its own, so neither takes the other's file
    /// away or puts an empty one in place. One result is written, whole,
    /// and the other call finds it there (C128(4)).
    #[test]
    fn two_writers_at_once_leave_one_whole_result() {
        let texts = [
            result_text("exit-code", "exited", "1"),
            result_text("timeout", "", ""),
            result_text("success", "exited", "0"),
            result_text("oom-kill", "", ""),
        ];
        for round in 0..300 {
            let tmp = tempfile::tempdir().unwrap();
            let dir = files::open_root(tmp.path()).unwrap();
            let start = std::sync::Barrier::new(texts.len());
            let outcomes: Vec<(usize, Result<Written, String>)> = std::thread::scope(|scope| {
                let writers: Vec<_> = texts
                    .iter()
                    .enumerate()
                    .map(|(i, text)| {
                        let (dir, start) = (&dir, &start);
                        scope.spawn(move || {
                            start.wait();
                            (i, write_result(dir, text, Writer::Helper))
                        })
                    })
                    .collect();
                writers.into_iter().map(|w| w.join().unwrap()).collect()
            });
            let written: Vec<usize> = outcomes
                .iter()
                .filter_map(|(i, outcome)| match outcome {
                    Ok(Written::Written) => Some(*i),
                    Ok(Written::WasThere) => None,
                    Err(e) => panic!("round {round}: writer {i}: {e}"),
                })
                .collect();
            assert_eq!(written.len(), 1, "round {round}: {outcomes:?}");
            let there = std::fs::read_to_string(tmp.path().join(RUN_RESULT_FILE_NAME)).unwrap();
            assert_eq!(there, texts[written[0]], "round {round}");
            // Nothing is left under a temporary name.
            let names: Vec<String> = std::fs::read_dir(tmp.path())
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            assert_eq!(names, [RUN_RESULT_FILE_NAME], "round {round}");
        }
    }

    fn unit_record(
        result: &str,
        status: Option<i32>,
        signal: Option<i32>,
        main_exit: u64,
    ) -> UnitRecord {
        use crate::systemd::UnitTimes;
        use openseat_types::helper_protocol::UnitInfo;
        UnitRecord {
            info: UnitInfo {
                unit: "openseat-r-abcdefghijkl.service".to_owned(),
                state: UnitState::Failed,
                exit_code: status,
                signal,
                oom_killed: false,
            },
            uid: None,
            keeps_projects: true,
            settling: false,
            result: result.to_owned(),
            stop_post: None,
            // Active at 1 s, a limit of 2 s: the limit is at 3 s.
            times: UnitTimes {
                active_enter: 1_000_000,
                main_exit,
                runtime_max: 2_000_000,
            },
        }
    }

    const BEFORE: u64 = 2_999_999;
    const AT: u64 = 3_000_000;

    /// Every answer read from systemd's record, with the result written for
    /// it reading back as the same answer: "not set up" included, with its
    /// step (C128(2)). The limit's end is systemd's word `timeout` with an
    /// exit at or after the limit (C136(4)).
    #[test]
    fn each_answer_from_systemds_record_is_written_as_itself() {
        let record = unit_record;
        let ended = |end, exit_code| RunStatus::Ended { end, exit_code };
        let timed_out = ended(RunEnd::TimedOut, None);
        let cases = [
            // The limit's end, whatever the status or signal.
            (record("timeout", Some(0), None, AT), timed_out.clone()),
            (record("timeout", Some(1), None, AT), timed_out.clone()),
            (record("timeout", Some(143), None, AT), timed_out.clone()),
            (record("timeout", Some(203), None, AT), timed_out.clone()),
            (
                record("timeout", Some(226), None, AT + 1),
                timed_out.clone(),
            ),
            (record("timeout", None, Some(9), AT), timed_out.clone()),
            // An end after the limit that systemd did not make for it: the
            // program ended before systemd's timer fired.
            (
                record("success", Some(0), None, AT),
                ended(RunEnd::Success, Some(0)),
            ),
            (
                record("exit-code", Some(1), None, AT + 5),
                ended(RunEnd::Failed, Some(1)),
            ),
            (
                record("signal", None, Some(9), AT),
                ended(RunEnd::Failed, None),
            ),
            // Before it, also with the word `timeout`, which a stop-post
            // step that ran out of time leaves.
            (
                record("exit-code", Some(0), None, BEFORE),
                ended(RunEnd::Success, Some(0)),
            ),
            (
                record("timeout", Some(0), None, BEFORE),
                ended(RunEnd::Success, Some(0)),
            ),
            (
                record("exit-code", Some(1), None, BEFORE),
                ended(RunEnd::Failed, Some(1)),
            ),
            (
                record("exit-code", Some(244), None, BEFORE),
                ended(RunEnd::Failed, Some(244)),
            ),
            (
                record("signal", None, Some(15), BEFORE),
                ended(RunEnd::Failed, None),
            ),
            (
                record("exit-code", Some(226), None, BEFORE),
                setup_failed(Some(226)),
            ),
            // Times that cannot tell: the word of the limit is not
            // believed, and the status decides (C139(6)).
            (
                record("timeout", Some(0), None, 0),
                ended(RunEnd::Success, Some(0)),
            ),
            (
                record("exit-code", Some(1), None, 0),
                ended(RunEnd::Failed, Some(1)),
            ),
            (
                record("exit-code", Some(203), None, 0),
                setup_failed(Some(203)),
            ),
            // No status and no signal, even at the limit.
            (record("timeout", None, None, AT), setup_failed(None)),
        ];
        for (record, expected) in cases {
            let answer = from_record(&record);
            assert_eq!(answer.status, expected, "{record:?}");
            assert_eq!(parse_result(&answer.text), expected, "{record:?}");
        }
        let RunStatus::SetupFailed { message } = setup_failed(Some(226)) else {
            panic!()
        };
        assert!(
            message.contains("making the filesystem view") && message.contains("exit status 226"),
            "{message}"
        );
        // Killed for its memory, also at the limit.
        let mut killed = record("timeout", None, Some(9), AT);
        killed.info.oom_killed = true;
        assert_eq!(from_record(&killed).status, ended(RunEnd::OomKilled, None));
    }

    /// One end, two readers (C136(4)): what `run-ended` writes from the
    /// variables systemd gives it, and what the helper answers from
    /// systemd's record when that step was cut off, are the same answer,
    /// whichever is read first. Each case is one end as systemd records
    /// it: its word, the code and status `run-ended` is given, and the
    /// record's status or signal and time.
    /// One end as systemd records it, for the test below: its word, the
    /// code and status `run-ended` is given, the record's status and
    /// signal, and the time it ended.
    type OneEnd = (
        &'static str,
        &'static str,
        &'static str,
        Option<i32>,
        Option<i32>,
        u64,
    );

    #[test]
    fn the_result_file_and_systemds_record_give_one_answer() {
        let cases: [OneEnd; 19] = [
            // The limit ended it: before or at systemd's timer, whatever
            // the program did with the signal.
            ("timeout", "killed", "TERM", None, Some(15), AT),
            ("timeout", "killed", "KILL", None, Some(9), AT + 9_000_000),
            ("timeout", "exited", "143", Some(143), None, AT),
            ("timeout", "exited", "0", Some(0), None, AT + 1),
            ("timeout", "exited", "1", Some(1), None, AT),
            ("timeout", "exited", "203", Some(203), None, AT),
            // The program ended by itself after the limit, before the
            // timer fired.
            ("success", "exited", "0", Some(0), None, AT + 1),
            ("exit-code", "exited", "1", Some(1), None, AT + 1),
            ("exit-code", "exited", "226", Some(226), None, AT + 1),
            ("signal", "killed", "SEGV", None, Some(11), AT + 1),
            // Before the limit.
            ("success", "exited", "0", Some(0), None, BEFORE),
            ("exit-code", "exited", "3", Some(3), None, BEFORE),
            ("exit-code", "exited", "226", Some(226), None, BEFORE),
            ("exit-code", "exited", "244", Some(244), None, BEFORE),
            ("signal", "killed", "KILL", None, Some(9), BEFORE),
            ("core-dump", "dumped", "SEGV", None, Some(11), BEFORE),
            // A stop, before the limit or after it: systemd's word is
            // `success`, with the signal that ended the unit (C137(9)).
            ("success", "killed", "TERM", None, Some(15), BEFORE),
            ("success", "killed", "INT", None, Some(2), BEFORE),
            ("success", "killed", "TERM", None, Some(15), AT + 1),
        ];
        for (word, code, status, exit, signal, main_exit) in cases {
            let file = parse_result(&result_text(word, code, status));
            let record = unit_record(word, exit, signal, main_exit);
            let answered = from_record(&record);
            assert_eq!(file, answered.status, "{word} {code} {status}: {record:?}");
            // And what the helper writes for it reads back the same.
            assert_eq!(parse_result(&answered.text), file, "{record:?}");
        }
    }

    /// Every end the helper answers from systemd's record is written as
    /// a result that reads back as that end.
    #[test]
    fn each_end_answered_without_a_result_is_written_as_itself() {
        let ended = |end, exit_code| RunStatus::Ended { end, exit_code };
        for status in [
            ended(RunEnd::Success, Some(0)),
            ended(RunEnd::Failed, Some(1)),
            ended(RunEnd::Failed, Some(0)),
            ended(RunEnd::Failed, None),
            ended(RunEnd::TimedOut, None),
            ended(RunEnd::OomKilled, None),
            ended(RunEnd::Stopped, None),
        ] {
            let text = result_of(&status).unwrap_or_else(|| panic!("{status:?}"));
            assert_eq!(parse_result(&text), status);
        }
        assert_eq!(result_of(&RunStatus::Lost), None);
        assert_eq!(result_of(&RunStatus::Running), None);
    }

    /// C101: with the deadline's mark, a stop, a kill by the signal that
    /// follows it, or the stop's own timeout (a run that ignored the stop
    /// signal) is the deadline's end; a unit that ended by itself keeps its
    /// own end, mark or no mark.
    #[test]
    fn the_mark_makes_a_stop_the_deadlines_and_leaves_an_end_of_the_unit_s_own() {
        let ended = |end, exit_code| RunStatus::Ended { end, exit_code };
        let deadline = ended(RunEnd::Deadline, None);
        for stopped in [
            ended(RunEnd::Stopped, None),
            ended(RunEnd::Failed, None),
            ended(RunEnd::TimedOut, None),
        ] {
            assert_eq!(with_deadline(stopped.clone(), true), deadline);
            assert_eq!(with_deadline(stopped.clone(), false), stopped);
        }
        for own in [
            ended(RunEnd::Success, Some(0)),
            ended(RunEnd::Failed, Some(3)),
            ended(RunEnd::OomKilled, None),
            RunStatus::Lost,
            RunStatus::Running,
        ] {
            assert_eq!(with_deadline(own.clone(), true), own, "{own:?}");
        }
        // Written for a unit that left no result, it reads back as itself
        // beside the mark.
        let text = result_of(&deadline).unwrap();
        assert_eq!(with_deadline(parse_result(&text), true), deadline);
    }

    /// C101: the mark is made by an exclusive create, once; a second
    /// program finds it there and leaves it.
    #[test]
    fn the_mark_is_made_once() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = std::fs::File::open(tmp.path()).unwrap();
        make_mark(&dir).unwrap();
        make_mark(&dir).unwrap();
        let names: Vec<_> = std::fs::read_dir(tmp.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, [DEADLINE_MARK]);
    }
}
