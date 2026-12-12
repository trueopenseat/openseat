//! A real Traefik v3 in front of the harness's nodes, run on the documented
//! files of `tests/cluster/traefik/` (stage 5.2, piece 5.2e1; C161, C162),
//! for the programs that test the nodes behind it.
//!
//! The binary is the file that the variable `OPENSEAT_TRAEFIK` names, or
//! `traefik` on the `PATH` ([`binary_or_skip`]). Without one a test writes
//! the line `skipped: ...` and passes; the job `cluster` of the hosted
//! workflow installs one and sets `OPENSEAT_REQUIRE_TRAEFIK=1`, which makes
//! a missing binary a failure.
//!
//! The configuration is the documented one with the example addresses of
//! the nodes and the entry points' ports replaced. The documented `web`
//! entry point only redirects to `websecure`, and the sticky cookie is
//! `secure`; so the runner adds for a test's own use an entry point,
//! `plain`, with a router, so that browsers that do not speak TLS can reach
//! the nodes, and Traefik's own API on another.

#![allow(dead_code)]

use crate::common;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

pub const STATIC: &str = include_str!("../../../../tests/cluster/traefik/traefik.yml");
pub const DYNAMIC: &str = include_str!("../../../../tests/cluster/traefik/dynamic.yml");

/// The documented health check's address.
pub const SERVING: &str = "/.openseat-hub/serving";

/// The Traefik binary: the variable, else the `PATH`.
pub fn traefik_binary() -> Option<PathBuf> {
    if let Ok(path) = std::env::var("OPENSEAT_TRAEFIK")
        && !path.is_empty()
    {
        return Some(PathBuf::from(path));
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join("traefik"))
        .find(|candidate| candidate.is_file())
}

/// The Traefik binary for the test `test`, or `None` where it is not at
/// hand and the test is to pass without it: the line `skipped: ...` is
/// written. A failure where `OPENSEAT_REQUIRE_TRAEFIK=1`.
pub fn binary_or_skip(test: &str) -> Option<PathBuf> {
    let found = traefik_binary();
    if found.is_none() {
        if require() {
            panic!(
                "{test}: no Traefik: OPENSEAT_TRAEFIK names none and `traefik` is not on the PATH"
            );
        }
        eprintln!(
            "skipped: {test}: no Traefik binary: set OPENSEAT_TRAEFIK to one or put `traefik` \
             on the PATH"
        );
    }
    found
}

/// Whether a missing binary, or a missing check that needs one, fails.
pub fn require() -> bool {
    std::env::var("OPENSEAT_REQUIRE_TRAEFIK").as_deref() == Ok("1")
}

/// A running Traefik, stopped when this goes.
pub struct Traefik {
    child: Child,
    /// The documented plain entry point: it only redirects.
    pub web: u16,
    /// The test's own entry point, with a router, for plain HTTP.
    pub plain: u16,
    pub secure: u16,
    /// Traefik's own API, which the test reads the servers' state from.
    pub api: u16,
    dir: PathBuf,
    nodes: Vec<(String, u16)>,
    health_path: String,
}

/// The documented dynamic file with the nodes' own addresses: the servers
/// named are those of `nodes`, in that order, and the lines of the
/// example servers beyond them go, as an operator's edit takes a node out.
fn dynamic_text(health_path: &str, nodes: &[(String, u16)]) -> String {
    let mut text = DYNAMIC.replace(SERVING, health_path);
    // For the test's own use: a router on its own plain entry point.
    assert!(text.contains("\n  routers:\n"));
    text = text.replace(
        "\n  routers:\n",
        "\n  routers:\n    openseat-plain:\n      rule: \"PathPrefix(`/`)\"\n      entryPoints:\n        \
         - plain\n      service: openseat\n",
    );
    let examples = ["10.0.1.11:8080", "10.0.1.12:8080", "10.0.1.13:8080"];
    for example in examples {
        assert!(text.contains(example), "the file names {example}");
    }
    for (index, example) in examples.iter().enumerate() {
        match nodes.get(index) {
            Some((_, port)) => text = text.replace(example, &format!("127.0.0.1:{port}")),
            None => {
                text = text
                    .lines()
                    .filter(|line| !line.contains(example))
                    .collect::<Vec<_>>()
                    .join("\n")
                    + "\n";
            }
        }
    }
    text
}

/// Written in one step: Traefik watches the file.
fn write_dynamic(dir: &Path, text: &str) {
    let next = dir.join("dynamic.yml.next");
    std::fs::write(&next, text).unwrap();
    std::fs::rename(&next, dir.join("dynamic.yml")).unwrap();
}

impl Traefik {
    /// The documented files with this machine's addresses, written to
    /// `dir`, and Traefik started on them.
    pub fn start(binary: &Path, dir: &Path, nodes: &[(String, u16)], health_path: &str) -> Traefik {
        std::fs::create_dir_all(dir).unwrap();
        let (web, plain, secure, api) = (
            common::free_port(),
            common::free_port(),
            common::free_port(),
            common::free_port(),
        );
        write_dynamic(dir, &dynamic_text(health_path, nodes));
        let fixed = STATIC
            .replace("\":80\"", &format!("\"127.0.0.1:{web}\""))
            .replace("\":443\"", &format!("\"127.0.0.1:{secure}\""))
            .replace(
                "/etc/traefik/dynamic.yml",
                &dir.join("dynamic.yml").display().to_string(),
            );
        assert_ne!(fixed, STATIC, "the documented static file names its ports");
        // Beside the documented entry points, for the test's eyes only: the
        // state of each server on Traefik's own entry point, and no calls
        // out. (A configuration file and flags do not mix, so these go into
        // the file.)
        assert!(fixed.contains("\nentryPoints:\n"));
        let fixed = fixed.replace(
            "\nentryPoints:\n",
            &format!(
                "\nentryPoints:\n  traefik:\n    address: \"127.0.0.1:{api}\"\n  plain:\n    \
                 address: \"127.0.0.1:{plain}\"\n"
            ),
        ) + "\napi:\n  insecure: true\nlog:\n  level: INFO\ncheckNewVersion: false\nglobal:\n  \
              sendAnonymousUsage: false\n";
        std::fs::write(dir.join("traefik.yml"), fixed).unwrap();
        let child = Command::new(binary)
            .arg(format!(
                "--configFile={}",
                dir.join("traefik.yml").display()
            ))
            .env_clear()
            .env("HOME", dir)
            .stdin(Stdio::null())
            .stdout(std::fs::File::create(dir.join("traefik.log")).unwrap())
            .stderr(std::fs::File::create(dir.join("traefik.err")).unwrap())
            .spawn()
            .expect("Traefik starts");
        Traefik {
            child,
            web,
            plain,
            secure,
            api,
            dir: dir.to_owned(),
            nodes: nodes.to_vec(),
            health_path: health_path.to_owned(),
        }
    }

    /// The nodes that stay, by index in the nodes the test started with.
    pub fn keep(&mut self, keep: &[usize]) {
        let all = self.nodes.clone();
        let kept: Vec<(String, u16)> = keep.iter().map(|&i| all[i].clone()).collect();
        write_dynamic(&self.dir, &dynamic_text(&self.health_path, &kept));
    }

    /// What Traefik says of each server of the service: its address and
    /// `UP` or `DOWN`.
    pub fn servers(&self) -> std::collections::BTreeMap<String, String> {
        let reply = common::http(
            self.api,
            "GET",
            "localhost",
            "/api/http/services/openseat@file",
            &[],
            None,
        );
        if reply.status != 200 {
            return Default::default();
        }
        reply.json()["serverStatus"]
            .as_object()
            .map(|status| {
                status
                    .iter()
                    .map(|(url, state)| (url.clone(), state.as_str().unwrap_or("").to_owned()))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Waits until `done` holds of the servers' states.
    pub fn wait_for_servers(
        &self,
        what: &str,
        limit: Duration,
        done: impl Fn(&std::collections::BTreeMap<String, String>) -> bool,
    ) {
        let started = Instant::now();
        loop {
            let servers = self.servers();
            if done(&servers) {
                return;
            }
            assert!(
                started.elapsed() < limit,
                "timed out waiting for {what}: {servers:?}; Traefik's log: {}",
                self.log()
            );
            std::thread::sleep(Duration::from_millis(250));
        }
    }

    /// Waits until Traefik answers for the Hub, which it does when a node
    /// passes its health check.
    pub fn wait_until_up(&mut self) {
        let started = Instant::now();
        loop {
            if let Ok(Some(status)) = self.child.try_wait() {
                panic!(
                    "Traefik ended: {status}; its log: {} {}",
                    self.log(),
                    std::fs::read_to_string(self.dir.join("traefik.err")).unwrap_or_default()
                );
            }
            if std::net::TcpStream::connect(("127.0.0.1", self.plain)).is_ok() {
                let reply = common::http(
                    self.plain,
                    "GET",
                    "localhost",
                    "/.openseat-hub/live",
                    &[],
                    None,
                );
                if reply.status == 200 {
                    return;
                }
            }
            assert!(
                started.elapsed() < Duration::from_secs(60),
                "Traefik is not up: {}",
                self.log()
            );
            std::thread::sleep(Duration::from_millis(250));
        }
    }

    pub fn log(&self) -> String {
        std::fs::read_to_string(self.dir.join("traefik.log")).unwrap_or_default()
    }
}

impl Drop for Traefik {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
