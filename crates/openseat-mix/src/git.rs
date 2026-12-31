//! Fetches one locked commit with `git`.
//!
//! `git` gets an environment and settings of its own: no file of the
//! machine or its user is read, no hook or helper is run, and only
//! `https://` is spoken, through the build's proxy.

use crate::budget::{Budget, PACKAGE};
use crate::names::https_host;
use crate::{Code, Failure, GitPackage, tether};
use std::ffi::OsString;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

/// How often a download is begun in all.
const TRIES: u32 = 3;
/// The most time for one package, with every try.
const TIME: Duration = Duration::from_secs(600);
/// This program, also when a new release has replaced its file.
const THIS_PROGRAM: &str = "/proc/self/exe";

const SETTINGS: [&str; 10] = [
    "core.hooksPath=/dev/null",
    "core.fsmonitor=false",
    "credential.helper=",
    "protocol.allow=never",
    "protocol.https.allow=always",
    "advice.detachedHead=false",
    // Nothing goes on in the background after `git` ends.
    "gc.auto=0",
    "maintenance.auto=false",
    // A server that sends less than 1000 bytes a second for a minute.
    "http.lowSpeedLimit=1000",
    "http.lowSpeedTime=60",
];

/// Makes `into` a repository with the package's commit checked out. Its
/// `.git` stays: Mix does not accept the dependency without it.
pub fn fetch(
    package: &GitPackage,
    into: &Path,
    proxy: &str,
    budget: &Budget,
) -> Result<(), Failure> {
    let git = Git {
        package,
        into,
        proxy,
        budget,
        until: Instant::now() + TIME,
    };
    std::fs::create_dir(into).map_err(|e| {
        Failure::io(
            &format!("cannot make the directory of `{}`", package.app),
            &e,
        )
    })?;
    let rev = package.rev.as_str();
    let format = if rev.len() == 64 { "sha256" } else { "sha1" };
    git.run(&[
        "init",
        "-q",
        "--template=",
        &format!("--object-format={format}"),
    ])?;
    git.run(&["remote", "add", "origin", &package.url])?;

    // No submodule is ever fetched, whatever `.gitmodules` says.
    let fetch = ["fetch", "-q", "--no-recurse-submodules"];
    let by_id = [&fetch[..], &["--depth", "1", "origin", rev]].concat();
    match git.download(&by_id) {
        Ok(()) => {}
        // The server gives out no commit by its id, or does not have it.
        Err(Failed {
            why: Why::Refused, ..
        }) => {
            let all = [
                &fetch[..],
                &[
                    "origin",
                    "+refs/heads/*:refs/remotes/origin/*",
                    "+refs/tags/*:refs/tags/*",
                ],
            ]
            .concat();
            git.download(&all).map_err(|f| f.failure)?;
        }
        Err(failed) => return Err(failed.failure),
    }
    let commit = format!("{rev}^{{commit}}");
    if git.run(&["cat-file", "-e", &commit]).is_err() {
        return Err(Failure::new(
            Code::PackageBuildFailed,
            format!(
                "`{}`: the commit {rev} is on no branch or tag of its repository. Write the entry again with `mix deps.get`",
                package.app
            ),
        ));
    }

    // The path as a pattern, from the root of the repository.
    let sparse: Option<Vec<&str>> = package
        .sparse
        .as_deref()
        .map(|path| {
            path.split('/')
                .filter(|p| !matches!(*p, "" | "."))
                .collect()
        })
        .filter(|parts: &Vec<&str>| !parts.is_empty());
    if let Some(parts) = &sparse {
        let mut pattern = String::new();
        for part in parts {
            pattern.push('/');
            for c in part.chars() {
                if matches!(c, '*' | '?' | '[' | ' ') {
                    pattern.push('\\');
                }
                pattern.push(c);
            }
        }
        pattern.push('\n');
        git.run(&["config", "core.sparseCheckout", "true"])?;
        let info = into.join(".git/info");
        std::fs::create_dir_all(&info)
            .and_then(|()| std::fs::write(info.join("sparse-checkout"), pattern))
            .map_err(|e| Failure::io(&format!("cannot prepare `{}`", package.app), &e))?;
    }
    git.run(&["checkout", "-q", "--detach", rev])?;
    if let Some(parts) = &sparse {
        let path = parts.join("/");
        if std::fs::symlink_metadata(into.join(&path)).is_err() {
            return Err(Failure::new(
                Code::PackageBuildFailed,
                format!(
                    "`{}`: its repository has no `{path}` at the commit {rev}, which `sparse` names",
                    package.app
                ),
            ));
        }
    }
    let label = format!("`{}`", package.app);
    let (entries, bytes) = tether::within(into, &PACKAGE, &label)?;
    budget.write(entries, bytes)
}

struct Git<'a> {
    package: &'a GitPackage,
    into: &'a Path,
    proxy: &'a str,
    budget: &'a Budget,
    until: Instant,
}

struct Failed {
    why: Why,
    failure: Failure,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Why {
    /// Another try may succeed.
    Network,
    /// `git` itself ended and says that it cannot have what it was asked for.
    Refused,
    /// Anything else: it was stopped for its size, its time or another
    /// package, it did not start, the host is denied, or the disk is full.
    Final,
}

impl Git<'_> {
    fn run(&self, args: &[&str]) -> Result<(), Failure> {
        self.start(args).map_err(|f| f.failure)
    }

    fn download(&self, args: &[&str]) -> Result<(), Failed> {
        let mut tried = 1;
        loop {
            match self.start(args) {
                Err(Failed {
                    why: Why::Network, ..
                }) if tried < TRIES => {
                    crate::fetch::pause(tried);
                    tried += 1;
                }
                result => return result,
            }
        }
    }

    fn start(&self, args: &[&str]) -> Result<(), Failed> {
        let app = &self.package.app;
        let fault = |failure| Failed {
            why: Why::Final,
            failure,
        };
        let mut command = Command::new(THIS_PROGRAM);
        command.arg(tether::COMMAND);
        for setting in SETTINGS {
            command.args(["-c", setting]);
        }
        let path = std::env::var_os("PATH").unwrap_or_else(|| OsString::from("/usr/bin:/bin"));
        command
            .args(args)
            .current_dir(self.into)
            .env_clear()
            .env("PATH", path)
            // Not looked for in the directories above.
            .env("GIT_DIR", ".git")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_ATTR_NOSYSTEM", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            // `.netrc` and the like: there is no home.
            .env("HOME", "/dev/null")
            // Its messages are read below.
            .env("LC_ALL", "C")
            .env("https_proxy", self.proxy);
        // The operator's certificates; `git` does not read the variable.
        if let Some(file) = std::env::var_os("SSL_CERT_FILE").filter(|f| !f.is_empty()) {
            command.env("GIT_SSL_CAINFO", file);
        }
        let (status, said) = tether::watch(
            command,
            &tether::Watch {
                until: self.until,
                dir: self.into,
                limits: &PACKAGE,
                stopped: &|| self.budget.is_stopped(),
                label: &format!("`{app}`"),
            },
        )
        .map_err(fault)?;
        if status.success() {
            return Ok(());
        }
        if status.code() == Some(tether::NOT_STARTED) {
            return Err(fault(Failure::new(
                Code::PackageBuildFailed,
                format!(
                    "`{app}` needs the program `git`: {}. The operator installs it",
                    said.trim()
                ),
            )));
        }
        Err(self.explain(&said))
    }

    /// Why `git` failed, from what it wrote.
    fn explain(&self, said: &str) -> Failed {
        let app = &self.package.app;
        // The server's own words are shown, and choose nothing.
        let lines: Vec<&str> = said
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with("remote:"))
            .collect();
        let has = |text: &str| {
            lines
                .iter()
                .any(|line| !line.starts_with("fatal: remote error:") && line.contains(text))
        };
        let last: String = lines
            .iter()
            .rev()
            .find(|line| line.starts_with("fatal:") || line.starts_with("error:"))
            .or(lines.last())
            .map_or("it said nothing", |line| *line)
            .chars()
            .take(500)
            .collect();
        let host = https_host(&self.package.url).unwrap_or_default();
        let from_proxy = has("CONNECT tunnel failed, response 403")
            || has("Received HTTP code 403 from proxy after CONNECT");
        let network = !from_proxy
            && [
                "unable to access",
                "RPC failed",
                "early EOF",
                "unexpected disconnect",
                "the remote end hung up",
            ]
            .iter()
            .any(|text| has(text));
        let failure = if has("No space left on device") {
            Failure::io(
                &format!("cannot fetch `{app}`"),
                &std::io::ErrorKind::StorageFull.into(),
            )
        } else if has("Disk quota exceeded") {
            Failure::io(
                &format!("cannot fetch `{app}`"),
                &std::io::ErrorKind::QuotaExceeded.into(),
            )
        } else if from_proxy {
            Failure::new(
                Code::RepositoryDenied,
                format!(
                    "`{app}` comes from `{host}`, which is not in `repositories.allowed_hosts`. The operator adds the host there. (A redirect of `{host}` to another host has the same effect; the build's log names each host.)"
                ),
            )
        } else if network {
            Failure::new(
                Code::RepositoryUnreachable,
                format!("cannot fetch `{app}` from `{host}`: {last}"),
            )
        } else {
            Failure::new(
                Code::PackageBuildFailed,
                format!("`git` could not get `{app}`: {last}"),
            )
        };
        let why = match failure.code {
            Code::RepositoryUnreachable => Why::Network,
            Code::PackageBuildFailed => Why::Refused,
            _ => Why::Final,
        };
        Failed { why, failure }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::budget::BUILD;

    /// What the server writes does not choose the code.
    #[test]
    fn the_words_of_a_server_choose_no_code() {
        let package = GitPackage {
            app: "a".into(),
            url: "https://git.example.test/a".into(),
            rev: "a".repeat(40),
            sparse: None,
        };
        let git = Git {
            package: &package,
            into: Path::new("/"),
            proxy: "",
            budget: &Budget::new(BUILD),
            until: Instant::now(),
        };
        let code = |said: &str| git.explain(said).failure.code;
        for words in [
            "CONNECT tunnel failed, response 403",
            "No space left on device",
            "Disk quota exceeded",
            "unable to access",
        ] {
            for start in ["remote:", "fatal: remote error:"] {
                let said = format!("{start} {words}\n");
                assert_eq!(code(&said), Code::PackageBuildFailed, "{said}");
            }
        }
        let unable = "fatal: unable to access 'https://git.example.test/a/'";
        assert_eq!(
            code(&format!("{unable}: CONNECT tunnel failed, response 403")),
            Code::RepositoryDenied
        );
        assert_eq!(code(&format!("{unable}: x")), Code::RepositoryUnreachable);
        assert_eq!(
            code("fatal: write error: No space left on device"),
            Code::DiskLow
        );
        let why = |said: &str| git.explain(said).why;
        assert_eq!(
            why("fatal: remote error: upload-pack: not our ref"),
            Why::Refused
        );
        assert_eq!(why(&format!("{unable}: x")), Why::Network);
        assert_eq!(
            why("fatal: write error: No space left on device"),
            Why::Final
        );
    }
}
