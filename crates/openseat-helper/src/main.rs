//! `openseat-helper`: the root program of the systemd backend. Socket,
//! caller check, request loop.
//!
//! ```text
//! openseat-helper [--config FILE] [--socket PATH] [--hub-user NAME]
//! openseat-helper [mounted DIRECTORY... --] launch -- COMMAND [ARGUMENT]...
//! openseat-helper [mounted DIRECTORY... --] relay PORT SOCKET -- COMMAND [ARGUMENT]...
//! openseat-helper [mounted DIRECTORY... --] watch-disk [KIND] BYTES DIRECTORY... -- COMMAND [ARGUMENT]...
//! openseat-helper [mounted DIRECTORY... --] probe-inside ROLE [KEY=VALUE]...
//! openseat-helper restore-accounts [--config FILE] [--hub-user NAME]
//! openseat-helper volume-step JSON
//! ```
//!
//! `volume-step` does the one step of a volume that the helper's own unit
//! may not; the helper starts it itself, in a unit of its own; see
//! `volumes`.
//!
//! `restore-accounts` writes the account of every id the helper's data
//! holds and exits; `openseat-helper-accounts.service` runs it early in the
//! boot, before any service with a dynamic user (C121(1)).
//!
//! The first form serves the Hub's requests. The socket comes from
//! `openseat-helper.socket` (socket activation); `--socket` binds a path
//! instead, for tests. Either way it must be the path of the helper's own
//! prefix, `/run/P-helper/helper.sock`, which the configuration's
//! `isolation.namespace` decides (C156(3)); the runtime directory is the
//! prefix's too. The second form is the first program of an
//! instance's unit; see `launch`. The third wraps each command of a build
//! unit; see `relay`. The fourth is the program of a probe unit; see
//! `probe`. The helper starts all three itself, never a user, and puts
//! `mounted` in front: the directories the unit must find mounted, each as
//! `DEVICE:INODE:PATH`. They are compared with the unit's view before
//! anything else is done; see `mounted`. Then all of them lose the calls
//! that change the project of a file; before all of it they put themselves
//! out of reach of other processes of their user. See `project_filter`.

use openseat_helper::host::{self, Accounts};
use openseat_helper::launch;
use openseat_helper::log::{Event, Log, Record};
use openseat_helper::mounted;
use openseat_helper::network;
use openseat_helper::request::{Helper, Policy};
use openseat_helper::server::{self, ServerLimits};
use openseat_helper::systemd::Bus;
use openseat_helper::unit::Host;
use openseat_types::config::HubConfig;
use openseat_types::paths::{DEFAULT_CONFIG_FILE, Prefix};
use std::ffi::OsString;
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

/// Printed at every start. It claims nothing about this host: what a
/// host provides is what the probe establishes there. What was verified
/// where is in `packaging/README.md`.
const NOTICE: &str = "openseat-helper: what the sandbox provides on this host is established \
     by the probe, not assumed: `openseat-hub check` runs it, the helper logs its result, and \
     the Hub refuses every deployment that requires a protection the probe did not establish. \
     Needs systemd 252 or later. Verified on a normally booted Ubuntu 24.04 with systemd 255; \
     run with the userlands of Debian 13 (systemd 257) and Rocky Linux 9 (systemd 252) in \
     containers on another kernel, without resource limits (docs/platforms.md). Not verified \
     anywhere: an installation on Debian or RHEL, SELinux in enforcing mode, hosts with \
     AppArmor profiles for instances, a host with public IPv6 (the IPv6 of instances was tested on a test network only), \
     other distributions, a reading of this helper and the build proxy by a second person, \
     and a 24-hour run.";

/// What can be seen at start to be missing on this host, without a probe:
/// each is a warning of its own.
fn host_warnings(pasta: &std::path::Path) -> Vec<String> {
    let mut warnings = Vec::new();
    let controllers = openseat_helper::host::controllers(std::path::Path::new("/sys/fs/cgroup"));
    let missing = openseat_helper::host::missing_controllers(&controllers);
    if !missing.is_empty() {
        warnings.push(format!(
            "NOT FIT FOR UNTRUSTED CODE ON THIS HOST: its control groups have no {} \
             controller, so the kernel does not enforce the corresponding limits of a unit",
            missing.join(", ")
        ));
    }
    if let Some(why) = network::pasta_missing(pasta) {
        warnings.push(why);
    }
    let nsswitch = std::fs::read_to_string("/etc/nsswitch.conf").unwrap_or_default();
    let unlisted = openseat_helper::host::nsswitch_without_systemd(&nsswitch);
    if !unlisted.is_empty() {
        warnings.push(format!(
            "/etc/nsswitch.conf does not list `systemd` for {}, so systemd cannot look up the \
             users of units and no unit will start (status 217). Install the module (package \
             `libnss-systemd` on Debian and Ubuntu; part of `systemd` on RHEL) and add \
             `systemd` to those lines",
            unlisted.join(" and ")
        ));
    }
    warnings
}

const USAGE: &str = "usage: openseat-helper [--config FILE] [--socket PATH] [--hub-user NAME]\n       \
     openseat-helper [mounted DIRECTORY... --] launch -- COMMAND \
     [ARGUMENT]...\n       openseat-helper [mounted DIRECTORY... --] relay PORT SOCKET -- \
     COMMAND [ARGUMENT]...\n       openseat-helper [mounted DIRECTORY... --] probe-inside ROLE \
     [KEY=VALUE]...\n       openseat-helper [mounted DIRECTORY... --] watch-disk [KIND] BYTES DIRECTORY... -- \
     COMMAND [ARGUMENT]...\n       openseat-helper restore-accounts [--config FILE] [--hub-user NAME]\n       \
     openseat-helper volume-step JSON";

struct Options {
    config: PathBuf,
    socket: Option<PathBuf>,
    hub_user: String,
}

fn options(mut args: impl Iterator<Item = OsString>) -> Result<Options, String> {
    let mut options = Options {
        config: DEFAULT_CONFIG_FILE.into(),
        socket: None,
        hub_user: "openseat".to_owned(),
    };
    while let Some(arg) = args.next() {
        let mut value = |name: &str| {
            args.next()
                .ok_or_else(|| format!("`{name}` needs a value\n{USAGE}"))
        };
        match arg.to_str() {
            Some("--config") => options.config = value("--config")?.into(),
            Some("--socket") => options.socket = Some(value("--socket")?.into()),
            Some("--hub-user") => {
                options.hub_user = value("--hub-user")?
                    .into_string()
                    .map_err(|_| "the user name is not valid text".to_owned())?;
            }
            _ => {
                return Err(format!(
                    "unknown argument `{}`\n{USAGE}",
                    arg.to_string_lossy()
                ));
            }
        }
    }
    Ok(options)
}

/// The socket to serve: the one systemd passed, or the path given. It
/// must be the path of the helper's own prefix and no other (C156(3)):
/// the Hub of that prefix looks there, and a helper on another path would
/// serve a Hub that is not meant for it.
fn listener(
    options: &Options,
    prefix: &Prefix,
    hub: openseat_helper::files::Owner,
) -> Result<UnixListener, String> {
    let own = prefix.helper_socket();
    let Some(path) = &options.socket else {
        let mut passed = listenfd::ListenFd::from_env();
        return match passed.take_unix_listener(0) {
            Ok(Some(listener)) => {
                let bound = listener.local_addr().ok();
                let bound = bound.as_ref().and_then(|a| a.as_pathname());
                if bound == Some(own.as_path()) {
                    Ok(listener)
                } else {
                    Err(wrong_socket(prefix, bound))
                }
            }
            Ok(None) => Err("no socket was passed by systemd. Start the helper through \
                 `openseat-helper.socket`, or give `--socket PATH` for an experiment"
                .to_owned()),
            Err(e) => Err(format!("the socket passed by systemd cannot be used: {e}")),
        };
    };
    if path != &own {
        return Err(wrong_socket(prefix, Some(path)));
    }
    // Its directory, when nothing made it: root's, and the Hub's group may
    // enter it, as the package's tmpfiles.d makes `/run/openseat-helper`.
    if let Some(dir) = path.parent()
        && std::fs::symlink_metadata(dir).is_err()
    {
        std::fs::create_dir(dir)
            .and_then(|()| std::os::unix::fs::chown(dir, Some(0), Some(hub.gid)))
            .and_then(|()| std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o750)))
            .map_err(|e| format!("cannot make `{}`: {e}", dir.display()))?;
    }
    // A socket left by an earlier run. Only a socket is removed.
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        use std::os::unix::fs::FileTypeExt;
        if !meta.file_type().is_socket() {
            return Err(format!("`{}` exists and is not a socket", path.display()));
        }
        std::fs::remove_file(path).map_err(|e| format!("cannot remove the old socket: {e}"))?;
    }
    let listener = UnixListener::bind(path)
        .map_err(|e| format!("cannot listen on `{}`: {e}", path.display()))?;
    // Only the Hub's user may connect. The caller's id is checked again
    // for every connection.
    std::os::unix::fs::chown(path, Some(hub.uid), Some(hub.gid))
        .and_then(|()| std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)))
        .map_err(|e| format!("cannot restrict `{}`: {e}", path.display()))?;
    Ok(listener)
}

/// Why a socket that is not the prefix's is refused.
fn wrong_socket(prefix: &Prefix, got: Option<&std::path::Path>) -> String {
    format!(
        "the socket to serve is {} and the helper of the prefix `{}` serves `{}` only (the \
         configuration's `isolation.namespace` decides it; the packaged `openseat-helper.socket` \
         is the default prefix's)",
        got.map_or_else(
            || "not a path".to_owned(),
            |path| format!("`{}`", path.display())
        ),
        prefix.name(),
        prefix.helper_socket().display()
    )
}

/// The policy of the configuration, as the helper serves it: the same
/// checks, the same accounts.
fn policy(options: &Options, addresses: Vec<openseat_helper::unit::Net>) -> Result<Policy, String> {
    let text = std::fs::read_to_string(&options.config)
        .map_err(|e| format!("cannot read `{}`: {e}", options.config.display()))?;
    let config = HubConfig::parse(&text)
        .map_err(|e| format!("`{}`: {}", options.config.display(), e.message))?;
    let prefix = config.isolation.prefix();
    // Before any socket is bound, whichever: systemd's or `--socket`'s.
    openseat_helper::request::refuse_testing_backend(&config)
        .map_err(|e| format!("`{}`: {e}", options.config.display()))?;
    let accounts = Accounts::read().map_err(|e| format!("cannot read the host's accounts: {e}"))?;
    let launcher =
        std::env::current_exe().map_err(|e| format!("cannot find the helper's own path: {e}"))?;
    Policy::from_config(
        &config,
        &prefix.run_dir(),
        &accounts,
        &options.hub_user,
        Host {
            launcher,
            addresses,
            build_env: openseat_helper::unit::build_variables(std::env::vars()),
            netns_dir: prefix.netns_dir(),
            pasta: openseat_helper::unit::PASTA.into(),
            prefix: prefix.clone(),
        },
    )
}

/// `restore-accounts`: the accounts of the ids the helper's data holds,
/// early in the boot. Neither the bus nor the network is needed. A
/// collision with a dynamic user is reported and holds the space back; it
/// does not fail the boot.
fn restore_accounts(options: &Options, log: &Log) -> Result<(), String> {
    if !rustix::process::getuid().is_root() {
        return Err("restoring the accounts needs root".to_owned());
    }
    let policy = policy(options, Vec::new())?;
    for problem in openseat_helper::request::restore_accounts(&policy) {
        log.write(&Record::new(Event::Startup, format!("WARNING: {problem}")));
    }
    Ok(())
}

fn serve(options: &Options, log: &Log) -> Result<(), String> {
    if !rustix::process::getuid().is_root() {
        return Err("the helper must run as root; start it through its systemd unit".to_owned());
    }
    let addresses =
        host::addresses().map_err(|e| format!("cannot read the host's addresses: {e}"))?;
    let policy = policy(options, addresses)?;
    // Before anything is served: instances with network access need the
    // directory and the resolver file.
    network::prepare_dir(&policy.host.netns_dir)?;
    let listener = listener(options, policy.layout.prefix(), policy.hub)?;
    let bus = Bus::connect(policy.layout.prefix().clone()).map_err(|e| e.to_string())?;
    let systemd = bus.version();
    log.write(&Record::new(
        Event::Startup,
        format!(
            "serving the Hub's user, id {}; unit users from {} to {}",
            policy.hub.uid, policy.uid_range.0, policy.uid_range.1
        ),
    ));
    let helper = Arc::new(Helper::new(policy, Box::new(bus), log.clone()));
    // Network units whose instance is gone, from before this start.
    helper.sweep_networks();
    // Steps of volumes too, before a record is taken for a left one.
    helper.sweep_volume_steps();
    // The accounts of the ids the helper's data holds are in `/run`; after
    // a reboot they are written again before anything is served.
    for problem in helper.restore_accounts() {
        log.write(&Record::new(Event::Startup, format!("WARNING: {problem}")));
    }
    for warning in helper.units_without_the_project_filter() {
        log.write(&Record::new(Event::Startup, format!("WARNING: {warning}")));
    }
    log.write(&Record::new(Event::Startup, format!("systemd {systemd}")));
    for (property, protection) in openseat_helper::unit::protections_missing(systemd) {
        log.write(&Record::new(
            Event::Startup,
            format!(
                "WARNING: systemd {systemd} does not know `{property}`, so units run without \
                 it: {protection}. Run `openseat-hub check`: the probe says what that opens"
            ),
        ));
    }
    for warning in host_warnings(&helper.policy().host.pasta) {
        log.write(&Record::new(Event::Startup, format!("WARNING: {warning}")));
    }
    let error = server::serve(helper, listener, ServerLimits::default());
    Err(format!("the socket failed: {error}"))
}

/// Runs the application of an instance with the environment read from
/// standard input. Returns only when that failed.
fn launch_application(argv: &[OsString]) -> String {
    if let Err(why) = launch::check_user(rustix::process::getuid().as_raw()) {
        return why;
    }
    let mut environment = Vec::new();
    let read = std::io::stdin()
        .lock()
        .take(launch::MAX_ENVIRONMENT + 1)
        .read_to_end(&mut environment);
    if let Err(e) = read {
        return format!("cannot read the environment from standard input: {e}");
    }
    match launch::command(&environment, argv) {
        Ok(mut command) => {
            let error = command.exec();
            format!(
                "cannot run `{}`: {error}",
                argv.first()
                    .map(|a| a.to_string_lossy().into_owned())
                    .unwrap_or_default()
            )
        }
        Err(why) => why,
    }
}

/// `watch-disk [KIND] BYTES DIRECTORY... -- COMMAND [ARGUMENT]...`, the part
/// of a Rust or Elixir build's units that measures what the build writes.
fn watch_disk_command(mut args: Vec<OsString>) -> u8 {
    if let Err(why) = launch::check_user(rustix::process::getuid().as_raw()) {
        eprintln!("openseat-helper: {why}");
        return 126;
    }
    let kind = args
        .first()
        .and_then(|a| a.to_str())
        .and_then(openseat_helper::watch::Kind::parse);
    if kind.is_some() {
        args.remove(0);
    }
    let limit = args
        .first()
        .and_then(|a| a.to_str())
        .and_then(|a| a.parse::<u64>().ok());
    let split = args.iter().position(|a| a == "--");
    match (limit, split) {
        (Some(limit), Some(at)) if at >= 2 && at + 1 < args.len() => {
            let dirs: Vec<std::path::PathBuf> =
                args[1..at].iter().map(std::path::PathBuf::from).collect();
            let reserve = openseat_helper::watch::default_reserve(&dirs[0]);
            openseat_helper::watch::watch_disk(
                kind.unwrap_or(openseat_helper::watch::Kind::Rust),
                &dirs,
                limit,
                reserve,
                openseat_helper::watch::INTERVAL,
                &args[at + 1..],
            )
        }
        _ => {
            eprintln!(
                "openseat-helper: `watch-disk` takes a number of bytes, directories, `--` and a \
                 command\n{USAGE}"
            );
            2
        }
    }
}

/// The first programs of the units that run content, or try what content
/// can do.
fn is_unit_program(word: &OsString) -> bool {
    ["launch", "relay", "probe-inside", "watch-disk"]
        .iter()
        .any(|program| word == program)
}

fn main() -> ExitCode {
    let mut args = std::env::args_os().skip(1).peekable();
    // First of all in a unit: content of the same user may run beside it.
    if args
        .peek()
        .is_some_and(|a| a == mounted::COMMAND || is_unit_program(a))
        && let Err(why) = openseat_helper::project_filter::out_of_reach()
    {
        eprintln!("openseat-helper: {why}");
        return ExitCode::from(126);
    }
    if args.peek().is_some_and(|a| a == mounted::COMMAND) {
        args.next();
        // Inside a unit, before anything else: is every directory here the
        // one the helper checked? The message goes to the unit's log file.
        if let Err(why) = mounted::take(&mut args).and_then(|expected| mounted::verify(&expected)) {
            eprintln!("openseat-helper: {why}");
            return ExitCode::from(126);
        }
        // Only a program of a unit follows, never the serving of requests.
        if !args.peek().is_some_and(is_unit_program) {
            eprintln!(
                "openseat-helper: `mounted` is followed by `launch`, `relay`, `watch-disk` or \
                 `probe-inside`\n{USAGE}"
            );
            return ExitCode::from(2);
        }
    }
    // Before a thread is started and before anything of the space is read.
    if args.peek().is_some_and(is_unit_program)
        && let Err(why) = openseat_helper::project_filter::install()
    {
        eprintln!("openseat-helper: {why}");
        return ExitCode::from(126);
    }
    if args.peek().is_some_and(|a| a == "launch") {
        args.next();
        if args.next().is_none_or(|a| a != "--") {
            eprintln!("openseat-helper: `launch` is followed by `--` and a command\n{USAGE}");
            return ExitCode::from(2);
        }
        let argv: Vec<OsString> = args.collect();
        // The message goes to the instance's log file.
        eprintln!("openseat-helper: {}", launch_application(&argv));
        return ExitCode::from(126);
    }
    if args.peek().is_some_and(|a| a == "watch-disk") {
        args.next();
        return ExitCode::from(watch_disk_command(args.collect()));
    }
    if args.peek().is_some_and(|a| a == "relay") {
        args.next();
        let arguments: Vec<OsString> = args.collect();
        return ExitCode::from(openseat_helper::relay::run(&arguments));
    }
    if args
        .peek()
        .is_some_and(|a| a == openseat_helper::run::ENDED_COMMAND)
    {
        args.next();
        // The last program of a run's unit: systemd runs it, as root.
        let (Some(dir), None) = (args.next(), args.next()) else {
            eprintln!("openseat-helper: `run-ended` takes the result directory\n{USAGE}");
            return ExitCode::from(2);
        };
        return match openseat_helper::run::ended(std::path::Path::new(&dir)) {
            Ok(()) => ExitCode::SUCCESS,
            Err(why) => {
                eprintln!("openseat-helper: {why}");
                ExitCode::FAILURE
            }
        };
    }
    if args
        .peek()
        .is_some_and(|a| a == openseat_helper::run::DEADLINE_COMMAND)
    {
        args.next();
        // The program of a deadline's timer: systemd runs it, as root. It
        // makes the mark beside the run's result, and stops the unit.
        let (Some(unit), Some(dir)) = (args.next(), args.next()) else {
            eprintln!(
                "openseat-helper: `deadline` takes the unit and the result directory, or -, \
                 and the namespace of a helper that has one\n{USAGE}"
            );
            return ExitCode::from(2);
        };
        // The namespace of the helper that armed the timer: a helper owns
        // one prefix and this program stops units of that one only.
        let namespace = args.next().map(|n| n.to_string_lossy().into_owned());
        let prefix = match Prefix::new(namespace.as_deref()) {
            Ok(prefix) => prefix,
            Err(why) => {
                eprintln!(
                    "openseat-helper: the namespace given to `deadline` is invalid: {why}\n{USAGE}"
                );
                return ExitCode::from(2);
            }
        };
        if args.next().is_some() {
            eprintln!("openseat-helper: `deadline` is given too many arguments\n{USAGE}");
            return ExitCode::from(2);
        }
        let unit = unit.to_string_lossy().into_owned();
        if openseat_helper::deadline::unit_kind(&prefix, &unit).is_none() {
            eprintln!("openseat-helper: `{unit}` is not a unit of the Hub");
            return ExitCode::from(2);
        }
        let dir = (dir != "-").then(|| std::path::PathBuf::from(dir));
        return match openseat_helper::run::deadline_reached(
            dir.as_deref(),
            &unit,
            &openseat_helper::deadline::stop_unit,
        ) {
            Ok(()) => ExitCode::SUCCESS,
            Err(why) => {
                eprintln!("openseat-helper: {why}");
                ExitCode::FAILURE
            }
        };
    }
    if args.peek().is_some_and(|a| a == "probe-inside") {
        args.next();
        let mut arguments: Vec<String> = args.map(|a| a.to_string_lossy().into_owned()).collect();
        // The tokens of the run come on standard input. The children of
        // the process-limit attempt (`sleep`) read nothing.
        if arguments.first().is_some_and(|role| role != "sleep") {
            arguments.extend(openseat_helper::probe::token_arguments(
                std::io::stdin().lock(),
            ));
        }
        return ExitCode::from(openseat_helper::probe::run_inside(&arguments));
    }
    if args
        .peek()
        .is_some_and(|a| a == openseat_helper::volumes::STEP_COMMAND)
    {
        args.next();
        let (Some(json), None) = (args.next(), args.next()) else {
            eprintln!("openseat-helper: `volume-step` takes one JSON text\n{USAGE}");
            return ExitCode::from(2);
        };
        return match openseat_helper::volumes::run_step(
            &json.to_string_lossy(),
            &openseat_helper::volumes::QuotaTools::default(),
        ) {
            Ok(()) => ExitCode::SUCCESS,
            Err((status, why)) => {
                eprintln!("openseat-helper: {why}");
                ExitCode::from(status)
            }
        };
    }
    if args.peek().is_some_and(|a| a == "restore-accounts") {
        args.next();
        let log = Log::stderr();
        return match options(args).and_then(|options| {
            if options.socket.is_some() {
                return Err(format!("`restore-accounts` serves no socket\n{USAGE}"));
            }
            restore_accounts(&options, &log)
        }) {
            Ok(()) => ExitCode::SUCCESS,
            Err(why) => {
                log.write(&Record::new(
                    Event::Startup,
                    format!("accounts not restored: {why}"),
                ));
                ExitCode::FAILURE
            }
        };
    }
    eprintln!("{NOTICE}");
    let log = Log::stderr();
    let result = options(args).and_then(|options| serve(&options, &log));
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(why) => {
            log.write(&Record::new(Event::Startup, format!("not started: {why}")));
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options(socket: &std::path::Path) -> Options {
        Options {
            config: DEFAULT_CONFIG_FILE.into(),
            socket: Some(socket.to_path_buf()),
            hub_user: "openseat".to_owned(),
        }
    }

    /// C156(3): the helper refuses to serve a socket that is not its own
    /// prefix's, and binds nothing when it does.
    #[test]
    fn a_socket_that_is_not_the_prefix_s_is_refused_and_not_bound() {
        let dir = tempfile::tempdir().unwrap();
        let hub = openseat_helper::files::Owner { uid: 1, gid: 1 };
        let elsewhere = dir.path().join("helper.sock");
        let prefixes = [Prefix::default(), Prefix::new(Some("t")).unwrap()];
        for prefix in &prefixes {
            let err = listener(&options(&elsewhere), prefix, hub).unwrap_err();
            assert!(
                err.contains(&format!(
                    "serves `{}` only",
                    prefix.helper_socket().display()
                )),
                "{err}"
            );
            assert!(!elsewhere.exists(), "the socket was bound");
        }
        // Another prefix's own path is no better.
        for (prefix, other) in [(&prefixes[0], &prefixes[1]), (&prefixes[1], &prefixes[0])] {
            let err = listener(&options(&other.helper_socket()), prefix, hub).unwrap_err();
            assert!(err.contains(&prefix.name()), "{err}");
            assert!(err.contains("isolation.namespace"), "{err}");
        }
    }

    #[test]
    fn the_run_dir_option_is_gone() {
        let args = ["--run-dir", "/run/x"].map(OsString::from);
        let err = options_of(args).err().unwrap();
        assert!(err.contains("unknown argument `--run-dir`"), "{err}");
    }

    fn options_of(args: [OsString; 2]) -> Result<Options, String> {
        super::options(args.into_iter())
    }
}
