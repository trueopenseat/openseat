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
//! that is there (running); no file and a failed unit (it never got to
//! run the program); neither (lost, for example to a restart of the
//! host).

use crate::files::{self, FileError, Modes, Owner};
use crate::launch;
use crate::mounted;
use crate::output::{self, OutputError};
use crate::request::{Done, Helper, Refusal};
use crate::unit::{self, Handles, RunParams};
use openseat_types::helper_protocol::{ENV_FILE_NAME, Operation, Reply, UnitState};
use openseat_types::id::{BundleId, InstanceId, RunId};
use openseat_types::paths::{
    RUN_OUTPUT_NAME, RUN_RESULT_DIR_NAME, RUN_RESULT_FILE_NAME, RUN_WORK_NAME, run_unit,
};
use openseat_types::settings::Network;
use openseat_types::spec::{OutputTree, RunEnd, RunFinished, RunStatus};
use rustix::fs::{Mode, OFlags};
use std::ffi::OsStr;
use std::io::Write;
use std::os::fd::{AsFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// The command of the unit's `ExecStopPost` program.
pub const ENDED_COMMAND: &str = "run-ended";

/// The largest result file read.
const MAX_RESULT: u64 = 4096;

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
        "success" if exited == Some(0) => ended(RunEnd::Success, Some(0)),
        // A unit that was stopped ends with `success` and a killed
        // process: that is not a success of the run.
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
    write_result(&dir, &text)
}

/// Writes the result under a temporary name and renames it, so that a
/// reader sees the whole file or none.
pub fn write_result(dir: impl AsFd, text: &str) -> Result<(), String> {
    let dir = dir.as_fd();
    let temporary = "result.tmp";
    let _ = rustix::fs::unlinkat(dir, temporary, rustix::fs::AtFlags::empty());
    let file = rustix::fs::openat(
        dir,
        temporary,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::from_bits_truncate(0o600),
    )
    .map_err(|e| format!("cannot create the result file: {e}"))?;
    let mut file = std::fs::File::from(file);
    file.write_all(text.as_bytes())
        .and_then(|()| file.sync_all())
        .map_err(|e| format!("cannot write the result file: {e}"))?;
    rustix::fs::renameat(dir, temporary, dir, RUN_RESULT_FILE_NAME)
        .map_err(|e| format!("cannot put the result file in place: {e}"))
}

fn running(state: UnitState) -> bool {
    matches!(state, UnitState::Activating | UnitState::Active)
}

impl Helper {
    fn run_relative(instance: &InstanceId) -> PathBuf {
        Path::new("r").join(instance.as_str())
    }

    /// The result file of a run, if there is one.
    fn read_result(&self, instance: &InstanceId) -> Done<Option<RunStatus>> {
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
        if files::stat_at(&dir, OsStr::new(RUN_RESULT_FILE_NAME))?.is_none() {
            return Ok(None);
        }
        let (_, content) =
            files::read_owned_file(&dir, OsStr::new(RUN_RESULT_FILE_NAME), 0, MAX_RESULT)?;
        Ok(Some(parse_result(&String::from_utf8_lossy(&content))))
    }

    pub(crate) fn run_status(&self, instance: &InstanceId) -> Done<RunStatus> {
        if let Some(status) = self.read_result(instance)? {
            return Ok(status);
        }
        let unit = run_unit(instance);
        let record = self.systemd.status(&unit)?;
        // The unit may have ended between the two looks.
        if let Some(status) = self.read_result(instance)? {
            return Ok(status);
        }
        Ok(match record {
            Some(record) if running(record.info.state) => RunStatus::Running,
            Some(record) if record.info.state == UnitState::Failed => RunStatus::SetupFailed {
                message: "the run's unit failed before it left a result; see the run's log"
                    .to_owned(),
            },
            _ => RunStatus::Lost,
        })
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
        } = operation
        else {
            unreachable!("called for `start_run` only");
        };
        let policy = &self.policy;
        let layout = &policy.layout;
        let data = self.data_root()?;
        let name = run_unit(instance_id);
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

        let guard = self.lock();
        let root = Owner { uid: 0, gid: 0 };
        files::create_dir(&run, OsStr::new(RUN_RESULT_DIR_NAME), root, 0o700).map_err(|e| {
            Refusal::refused(format!("the run's result directory cannot be made: {e}"))
        })?;

        // The run's own directories: the Hub made them, the run's user
        // gets them. One that was given away already is not given twice.
        let scratch = files::open_beneath(&data, &Path::new("runs").join(run_id.to_string()))?;
        self.hub_owned(&scratch, "the run's directory")?;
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
        drop(guard);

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
                workdir,
                command,
                limits,
                network: *network,
                loopback: *loopback,
                timeout: Duration::from_millis(*timeout_ms),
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
        let unit = run_unit(instance);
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
        let status = self.run_status(instance)?;
        let _ = self.systemd.reset_failed(&unit);
        self.release(&unit);
        if !self.is_known(&unit) {
            self.network_down(&unit);
        }

        let _guard = self.lock();
        let Some(scratch) = self.open_scratch(run)? else {
            return Ok(Reply::RunFinished {
                finished: RunFinished {
                    status,
                    output: OutputTree::None,
                },
            });
        };
        self.hub_owned(&scratch, "the run's directory")?;
        self.remove_in(&scratch, RUN_WORK_NAME, &unit)?;
        let succeeded = matches!(
            status,
            RunStatus::Ended {
                end: RunEnd::Success,
                ..
            }
        );
        let name = OsStr::new(RUN_OUTPUT_NAME);
        let output = match files::stat_at(&scratch, name)? {
            None => OutputTree::None,
            Some(_) if !(keep_output && succeeded) => {
                self.remove_in(&scratch, RUN_OUTPUT_NAME, &unit)?;
                OutputTree::None
            }
            Some(_) => {
                let top = files::open_dir(&scratch, name)?;
                let path = self.policy.layout.run_output(run);
                let limits = self.policy.output_limits;
                let hub = self.policy.hub;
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
                        // A tree that was refused is not trusted: it goes.
                        self.remove_in(&scratch, RUN_OUTPUT_NAME, &unit)?;
                        match error {
                            OutputError::Refused(reason) => OutputTree::Refused { reason },
                            OutputError::TooLarge(reason) => OutputTree::TooLarge { reason },
                            OutputError::Failed(reason) => return Err(Refusal::failed(reason)),
                        }
                    }
                }
            }
        };
        Ok(Reply::RunFinished {
            finished: RunFinished { status, output },
        })
    }

    pub(crate) fn remove_run(&self, run: RunId, instance: &InstanceId) -> Done<Reply> {
        let unit = run_unit(instance);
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
        let _guard = self.lock();
        if let Some(scratch) = self.open_scratch(run)? {
            self.hub_owned(&scratch, "the run's directory")?;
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
            // Stopped from outside: systemd calls that a success.
            (("success", "killed", "TERM"), ended(RunEnd::Failed, None)),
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
        write_result(&dir, &result_text("exit-code", "exited", "2")).unwrap();
        // A second end overwrites, and a stale temporary file is no
        // obstacle.
        std::fs::write(tmp.path().join("result.tmp"), "old").unwrap();
        write_result(&dir, &result_text("success", "exited", "0")).unwrap();
        let text = std::fs::read_to_string(tmp.path().join(RUN_RESULT_FILE_NAME)).unwrap();
        assert_eq!(
            parse_result(&text),
            RunStatus::Ended {
                end: RunEnd::Success,
                exit_code: Some(0)
            }
        );
        assert!(!tmp.path().join("result.tmp").exists());
    }
}
