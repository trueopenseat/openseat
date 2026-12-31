//! The projects that the tests of Elixir builds build, their packages in the
//! stand-in repository, and a started release. A test program that takes
//! this file has the module `stand_in` as well.

#![allow(dead_code)]

use crate::stand_in::Package;
use openseat_types::plan::EnvironmentPlan;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

pub fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures")
        .join(name)
}

pub fn copy(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), &target).unwrap();
        }
    }
}

pub fn put(root: &Path, path: &str, text: &str) {
    let file = root.join(path);
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(file, text).unwrap();
}

/// The files beneath `dir` with their text, sorted by path.
fn files(dir: &Path) -> Vec<(String, String)> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<(String, String)>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(root, &path, out);
            } else {
                let name = path.strip_prefix(root).unwrap().to_string_lossy();
                out.push((name.into_owned(), std::fs::read_to_string(&path).unwrap()));
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, dir, &mut out);
    out.sort();
    out
}

/// A package of `elixir-packages`.
fn package(name: &str) -> Package {
    files(&fixture("elixir-packages").join(name))
        .iter()
        .fold(Package::new(name, "1.0.0"), |package, (path, text)| {
            package.file(path, text)
        })
}

/// The packages of the fixtures, each with its application.
pub fn packages() -> Vec<(&'static str, Package)> {
    vec![
        ("greeting", package("greeting")),
        ("tiny_erl", package("tiny_erl")),
        ("tiny_http", package("tiny_http_ex")),
    ]
}

fn hex_entry(app: &str, package: &Package) -> String {
    let (name, version, sum) = (&package.name, &package.version, package.sha256());
    // Mix takes the tool that builds a package from here.
    let tool = if package.files.iter().any(|(path, _)| path == "mix.exs") {
        "mix"
    } else {
        "rebar3"
    };
    // The inner checksum is of Hex's own; nothing of a build reads it.
    format!(
        "  \"{app}\": {{:hex, :{name}, \"{version}\", \"{}\", [:{tool}], [], \"hexpm\", \"{sum}\"}},\n",
        "0".repeat(64)
    )
}

pub fn plan(release: Option<&str>, assets: Option<&str>) -> EnvironmentPlan {
    EnvironmentPlan::ElixirMix {
        lockfile: "mix.lock".into(),
        elixir: None,
        tool_versions: None,
        release: release.map(str::to_owned),
        assets: assets.map(str::to_owned),
    }
}

/// A started release, as an instance is started: `openseat-release start`
/// with a socket and only the variables given.
pub struct Started {
    dir: tempfile::TempDir,
    child: std::process::Child,
}

impl Started {
    pub fn start(environment: &Path, variables: &[(&str, &str)]) -> Started {
        let dir = tempfile::tempdir().unwrap();
        let log = std::fs::File::create(dir.path().join("log")).unwrap();
        let child = Command::new(environment.join("bin/openseat-release"))
            .arg("start")
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("LANG", "C.UTF-8")
            .env("HOME", dir.path())
            .env("RELEASE_TMP", dir.path().join("release"))
            .env("RELEASE_DISTRIBUTION", "none")
            .env("OPENSEAT_SOCKET", dir.path().join("socket"))
            .envs(variables.iter().copied())
            .stdin(std::process::Stdio::null())
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .process_group(0)
            .spawn()
            .unwrap();
        Started { dir, child }
    }

    /// The body of `GET <path>`, with the first answer waited for.
    pub fn get(&mut self, path: &str) -> String {
        let socket = self.dir.path().join("socket");
        let since = Instant::now();
        let mut stream = loop {
            match UnixStream::connect(&socket) {
                Ok(stream) => break stream,
                Err(e) => {
                    let ended = self.child.try_wait().unwrap();
                    assert!(
                        ended.is_none() && since.elapsed() < Duration::from_secs(60),
                        "the release does not answer ({e}, {ended:?}):\n{}",
                        std::fs::read_to_string(self.dir.path().join("log")).unwrap()
                    );
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
        };
        write!(stream, "GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n").unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).unwrap();
        let (head, body) = answer.split_once("\r\n\r\n").unwrap();
        assert!(head.starts_with("HTTP/1.1 200"), "{path}: {answer}");
        body.to_owned()
    }
}

impl Drop for Started {
    fn drop(&mut self) {
        let _ = Command::new("kill")
            .args(["-9", "--", &format!("-{}", self.child.id())])
            .status();
        let _ = self.child.wait();
    }
}

pub fn names(dir: &Path, prefix: &str) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with(prefix))
        .collect();
    names.sort();
    names
}

/// `mix.exs` of a project of one file, with these entries of its `project`.
pub fn small_project(entries: &str) -> String {
    format!(
        "defmodule Small.MixProject do\n  use Mix.Project\n  def project, do: \
         [app: :small, version: \"0.1.0\"{entries}]\nend\n"
    )
}

/// A `mix.lock` of these applications of `packages`, and `more` entries.
pub fn lockfile(packages: &[(&'static str, Package)], apps: &[&str], more: &str) -> String {
    let entries: String = packages
        .iter()
        .filter(|(app, _)| apps.contains(app))
        .map(|(app, package)| hex_entry(app, package))
        .collect();
    format!("%{{\n{entries}{more}}}\n")
}
