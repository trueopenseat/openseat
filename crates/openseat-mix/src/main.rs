//! `openseat-mix`: fetches and unpacks the packages of an Elixir build,
//! and names the release at its end.
//!
//! ```text
//! openseat-mix fetch <plan.json> <project>
//! openseat-mix finish <environment>
//! ```
//!
//! Exit status: 0; 1 with the line `openseat-mix: <code>: <message>` on
//! standard error, where the code is one of the Hub's; 2 for a wrong
//! command line. `fetch` starts the program once more, as
//! `openseat-mix git ...`, to be the leader of `git`'s process group.
//! What it does goes to standard output, the build's log.

#[cfg(unix)]
fn main() -> std::process::ExitCode {
    use std::ffi::OsStr;
    use std::path::Path;

    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let args: Vec<&OsStr> = args.iter().map(|a| a.as_os_str()).collect();
    let result = match args.as_slice() {
        [command, plan, project] if *command == "fetch" => {
            openseat_mix::fetch(Path::new(plan), Path::new(project))
        }
        [command, environment] if *command == "finish" => {
            openseat_mix::finish(Path::new(environment))
        }
        // Started by `fetch` alone.
        [command, args @ ..] if *command == openseat_mix::GIT_COMMAND => {
            return openseat_mix::run_git(args);
        }
        _ => {
            eprintln!(
                "usage: openseat-mix fetch <plan.json> <project> | openseat-mix finish <environment>"
            );
            return std::process::ExitCode::from(2);
        }
    };
    match result {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(failure) => {
            eprintln!("openseat-mix: {failure}");
            std::process::ExitCode::FAILURE
        }
    }
}

#[cfg(not(unix))]
fn main() -> std::process::ExitCode {
    eprintln!("openseat-mix: this program runs on Linux only");
    std::process::ExitCode::FAILURE
}
