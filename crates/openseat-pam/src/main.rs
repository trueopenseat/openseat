//! `openseat-pam`: checks one host-account password through PAM for the
//! Hub, then exits.
//!
//! ```text
//! openseat-pam [--config FILE]
//! ```
//!
//! systemd starts it once per connection (`openseat-pam@.service`), with
//! the connection as standard input and output and standard error in the
//! journal. The order: core dumps off; the configuration; the directory
//! of locks; the caller's user id; PAM's service file; the request; the
//! checks; the account's lock; PAM; the wait; the answer. Anything
//! wrong before the request is read closes the connection without an
//! answer, which the Hub reports as `auth.provider_unavailable`; the
//! reason is in the journal.
//!
//! It reads no environment variable and runs no program. See the
//! library's documentation and §2 of the design of stage 3c.

#[cfg(target_os = "linux")]
fn main() -> std::process::ExitCode {
    linux::main()
}

#[cfg(not(target_os = "linux"))]
fn main() -> std::process::ExitCode {
    eprintln!("openseat-pam: this program runs on Linux only");
    std::process::ExitCode::FAILURE
}

#[cfg(target_os = "linux")]
mod linux {
    use openseat_pam::answer::Timing;
    use openseat_pam::checks::Nss;
    use openseat_pam::config::{Config, DEFAULT_CONFIG};
    use openseat_pam::lock::{LOCK_DIR, Locks};
    use openseat_pam::log::{Event, Log, Record};
    use openseat_pam::pam::LinuxPam;
    use openseat_pam::{Setup, serve};
    use std::os::fd::AsFd;
    use std::os::unix::net::UnixStream;
    use std::path::PathBuf;
    use std::process::ExitCode;

    const USAGE: &str = "usage: openseat-pam [--config FILE]";

    fn config_path(mut args: impl Iterator<Item = std::ffi::OsString>) -> Result<PathBuf, String> {
        let path = match (args.next(), args.next()) {
            (None, _) => PathBuf::from(DEFAULT_CONFIG),
            (Some(flag), Some(path)) if flag == "--config" => PathBuf::from(path),
            _ => return Err(USAGE.to_owned()),
        };
        if args.next().is_some() {
            return Err(USAGE.to_owned());
        }
        Ok(path)
    }

    /// The connection: standard input, which systemd made the socket. A
    /// duplicate of the descriptor, so that no `unsafe` is needed.
    fn connection() -> Result<UnixStream, String> {
        let fd = std::io::stdin()
            .as_fd()
            .try_clone_to_owned()
            .map_err(|e| format!("standard input cannot be used: {e}"))?;
        let stat = rustix::fs::fstat(&fd).map_err(|e| format!("standard input: {e}"))?;
        if rustix::fs::FileType::from_raw_mode(stat.st_mode) != rustix::fs::FileType::Socket {
            return Err("standard input is not a socket; the program is started by \
                 openseat-pam.socket, once per connection"
                .to_owned());
        }
        Ok(UnixStream::from(fd))
    }

    pub fn main() -> ExitCode {
        let log = Log::stderr();
        let fail = |why: String| {
            log.write(&Record::new(Event::Startup, format!("not served: {why}")));
            ExitCode::FAILURE
        };
        // Before anything is read: no core dump may hold a password, and
        // no other process of root's user may read this one's memory
        // through ptrace's rules for undumpable processes.
        if let Err(e) =
            rustix::process::set_dumpable_behavior(rustix::process::DumpableBehavior::NotDumpable)
        {
            return fail(format!("core dumps cannot be turned off: {e}"));
        }
        let path = match config_path(std::env::args_os().skip(1)) {
            Ok(path) => path,
            Err(why) => return fail(why),
        };
        if !rustix::process::geteuid().is_root() {
            return fail("the program must run as root; it is started by its systemd unit".into());
        }
        let config = match Config::read(&path, 0) {
            Ok(config) => config,
            Err(why) => return fail(why),
        };
        let locks = match Locks::open(std::path::Path::new(LOCK_DIR), 0) {
            Ok(locks) => locks,
            Err(why) => return fail(why),
        };
        let stream = match connection() {
            Ok(stream) => stream,
            Err(why) => return fail(why),
        };
        let setup = Setup {
            config: &config,
            pam: &LinuxPam,
            directory: &Nss,
            locks: &locks,
            timing: Timing::default(),
            log: &log,
        };
        serve(stream, &setup);
        ExitCode::SUCCESS
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn args(list: &[&str]) -> impl Iterator<Item = std::ffi::OsString> {
            list.iter()
                .map(std::ffi::OsString::from)
                .collect::<Vec<_>>()
                .into_iter()
        }

        #[test]
        fn the_only_argument_is_the_configuration() {
            assert_eq!(
                config_path(args(&[])).unwrap(),
                PathBuf::from(DEFAULT_CONFIG)
            );
            assert_eq!(
                config_path(args(&["--config", "/x/pam.toml"])).unwrap(),
                PathBuf::from("/x/pam.toml")
            );
            for bad in [
                &["--config"][..],
                &["--other", "x"],
                &["--config", "a", "b"],
                &["x"],
            ] {
                assert!(config_path(args(bad)).is_err(), "{bad:?}");
            }
        }
    }
}
