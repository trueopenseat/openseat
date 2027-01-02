//! `cargo xtask dashboard`: builds the dashboard of `dashboard/` into the
//! files the repository keeps in `crates/openseat-hub/dashboard/rust/`.
//!
//! The bytes of the module depend on the paths of the build and on the
//! processor of the machine. So the files to commit are built in one place,
//! [`place::FIXED`], on x86-64 Linux, with a toolchain, a Cargo home and tools
//! that are there for nothing else. Every user may make that directory.

mod build;
mod glue_exports;
mod place;
#[cfg(test)]
mod tests;
mod tools;

use place::PlaceKind;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

/// The built files, as a path in the repository.
const COMMITTED: &str = "crates/openseat-hub/dashboard/rust";

const USAGE: &str = "usage: cargo xtask dashboard [--check] [--offline] [--here] | --fetch [--here]

  (none)     fetches what is missing, builds, and writes the files to commit
  --check    builds, and fails naming each file that is not the committed one
  --offline  uses only what an earlier --fetch left
  --fetch    fetches the toolchain, the crates and the tools; compiles nothing
  --here     builds in dashboard/target, for a try: the result is not to commit";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Options {
    check: bool,
    offline: bool,
    fetch: bool,
    here: bool,
}

impl Options {
    fn read(args: impl Iterator<Item = String>) -> Result<Options, String> {
        let mut options = Options::default();
        for arg in args {
            let option = match arg.as_str() {
                "--check" => &mut options.check,
                "--offline" => &mut options.offline,
                "--fetch" => &mut options.fetch,
                "--here" => &mut options.here,
                _ => return Err(format!("unknown argument `{arg}`\n{USAGE}")),
            };
            *option = true;
        }
        if options.fetch && (options.check || options.offline) {
            return Err(format!("--fetch goes only with --here\n{USAGE}"));
        }
        if options.check && options.here {
            return Err(
                "--check compares with the committed files, which are never built elsewhere: \
                 leave --here out"
                    .to_owned(),
            );
        }
        Ok(options)
    }
}

fn repository() -> Result<PathBuf, String> {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .map(Path::to_path_buf)
        .ok_or_else(|| "cannot find the repository".to_owned())
}

pub fn main(args: impl Iterator<Item = String>) -> ExitCode {
    let done = Options::read(args).and_then(|options| run(&repository()?, options));
    match done {
        Ok(text) => {
            println!("{text}");
            ExitCode::SUCCESS
        }
        Err(problem) => {
            eprintln!("dashboard: {problem}");
            ExitCode::FAILURE
        }
    }
}

fn run(repo: &Path, options: Options) -> Result<String, String> {
    let pins = tools::pins(repo)?;
    let platform = tools::platform()?;
    let place = if options.here {
        let root = repo.join("dashboard/target");
        std::fs::create_dir_all(&root).map_err(|e| format!("{}: {e}", root.display()))?;
        place::open_elsewhere(&root)?
    } else if platform == tools::COMMITTED_ON {
        place::open_place(Path::new(place::FIXED))?
    } else {
        return Err(format!(
            "the files to commit are built on {} alone, and this machine is {platform}. For a \
             try, use --here. For the files, push the branch and start the workflow `dashboard` \
             on it: it gives the built folder",
            tools::COMMITTED_ON
        ));
    };
    place::copy_inputs(repo, &place)?;
    // A configuration may have come with the copy.
    place::refuse_configuration(&place)?;
    if !options.offline {
        tools::fetch(&place, &pins, platform)?;
        if options.fetch {
            return Ok(format!(
                "the toolchain, the crates and the tools are in {}",
                place.root.display()
            ));
        }
    }
    build::forget_results(&place, options.check)?;
    let built = build::build(&place, &pins, platform)?;
    let committed = repo.join(COMMITTED);
    if options.check {
        build::compare(&built, &committed).map_err(|problems| {
            format!(
                "the files in {COMMITTED} are not what the sources make:\n  {}\nRun `cargo xtask \
                 dashboard` and commit them",
                problems.join("\n  ")
            )
        })?;
        return Ok(format!("{COMMITTED} is what the sources make"));
    }
    build::publish(&built, &committed)?;
    Ok(match place.kind {
        PlaceKind::One => format!("built {COMMITTED}"),
        PlaceKind::Elsewhere => {
            format!("built {COMMITTED} for a try: do not commit it, `check-dashboard` refuses it")
        }
    })
}

/// `cargo xtask check-dashboard`: what can be checked of the dashboard without
/// building it.
pub fn check_main() -> ExitCode {
    let problems = match repository() {
        Ok(repo) => check(&repo),
        Err(problem) => vec![problem],
    };
    for problem in &problems {
        eprintln!("check-dashboard: {problem}");
    }
    if problems.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn check(repo: &Path) -> Vec<String> {
    let mut problems = Vec::new();
    match tools::pins(repo) {
        Ok(pins) => problems.extend(build::check_manifest(&repo.join(COMMITTED), &pins)),
        Err(problem) => problems.push(problem),
    }
    problems.extend(build::check_copies(repo));
    problems
}
