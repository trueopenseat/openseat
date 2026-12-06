//! The images of the `podman` kind (piece 4.3-G, C81): each configured
//! reference resolved to an id in the runtime user's storage, and each new
//! id examined once by a self-test container.
//!
//! *   **Resolution.** `image_inspect` of the reference. No image there
//!     (404) is an image without id: `backend.image_missing` when it is
//!     chosen. Nothing is ever pulled. Any other failure of the call is
//!     not an absence (C134(1)): the whole answer fails.
//! *   **Admission.** [`api::check_image`]: an image with a label of the
//!     Hub's (`openseat.`) or labels too large is unusable.
//! *   **Self-test.** A container of the role `selftest`, made like a
//!     probe (no network, the probe's id, its own runtime directory and
//!     log), runs `shim selftest --out <log>` with each configured
//!     interpreter and tool. Its answer is judged by [`judge`]. The
//!     verdict is kept in memory by the image's id and what is configured
//!     for it, so that one id is examined once per Hub process.

use crate::env::Platform;
use crate::podman::api::Info;
use crate::podman::drift::ServiceLimits;
use crate::podman::establish::{self, ProbeBook, Undecided};
use crate::podman::spec::{
    ContainerPlan, DATA_ROOT, HUB_LABEL, ImageEnv, Limits, MAKER_LABEL, Mount, Net, RUN_ROOT, Role,
};
use crate::podman::{api, rundir};
use openseat_types::config::ImageConfig;
use openseat_types::podman::Trees;
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

/// The limits of a self-test container: an interpreter's `--version`
/// needs more than a probe.
pub const SELFTEST_LIMITS: Limits = Limits {
    memory_bytes: 256 << 20,
    cpu_quota: 100_000,
    pids: 64,
};

/// The name every self-test container's name begins with. It begins like
/// a probe's, so that what a crash left of it (its runtime directory and
/// its log) is removed by the probes' housekeeping.
pub const SELFTEST_PREFIX: &str = "openseat-probe-selftest-";

/// The name of a tool's program inside the directory `[[images]] tools`
/// names for it.
pub fn tool_program(name: &str, dir: &std::path::Path) -> PathBuf {
    dir.join(name)
}

/// The arguments of the self-test of `image`, `selftest` first.
pub fn selftest_args(out_in: &str, image: &ImageConfig) -> Vec<String> {
    let mut args = vec!["selftest".to_owned(), "--out".to_owned(), out_in.to_owned()];
    for interpreter in image.python.iter().chain(&image.r) {
        args.push("--interpreter".to_owned());
        args.push(interpreter.path.to_string_lossy().into_owned());
    }
    for (name, dir) in &image.tools {
        args.push("--tool".to_owned());
        args.push(tool_program(name, dir).to_string_lossy().into_owned());
    }
    args
}

/// What is configured for an image that its verdict depends on: the same
/// id with other interpreters or tools is examined again.
pub fn fingerprint(id: &str, image: &ImageConfig) -> String {
    format!(
        "{id} {}",
        serde_json::json!({
            "python": image.python,
            "r": image.r,
            "tools": image.tools,
        })
    )
}

/// The version a `--version` printed: the first word that starts with a
/// digit, as far as it is digits and dots (`Python 3.12.3` gives
/// `3.12.3`, `R version 4.4.1 (2024-06-14)` gives `4.4.1`).
pub fn reported_version(output: &str) -> Option<&str> {
    output.split_whitespace().find_map(|word| {
        let end = word
            .find(|c: char| !(c.is_ascii_digit() || c == '.'))
            .unwrap_or(word.len());
        let version = word[..end].trim_end_matches('.');
        (version.starts_with(|c: char| c.is_ascii_digit())).then_some(version)
    })
}

/// Whether `reported` is the configured `version`: each of the configured
/// components equals the reported one at its place (`3.12` is `3.12.3`,
/// not `3.1.2` or `3.120`).
pub fn same_version(configured: &str, reported: &str) -> bool {
    let reported: Vec<&str> = reported.split('.').collect();
    let configured: Vec<&str> = configured.split('.').collect();
    !configured.is_empty()
        && configured.len() <= reported.len()
        && configured.iter().zip(&reported).all(|(a, b)| a == b)
}

/// The verdict on a self-test's answer: the image's platform, or why it
/// is unusable (C81). Unusable: no answer (the shim does not run in the
/// image), an architecture other than the host's `host_arch`, an
/// interpreter that did not run, failed, or reports another version than
/// configured, or a tool that did not run or failed.
pub fn judge(
    answer: Option<&Value>,
    image: &ImageConfig,
    host_arch: &str,
) -> Result<Platform, String> {
    let Some(answer) = answer else {
        return Err(
            "its self-test gave no answer: the Hub's shim does not run in it (the image needs \
             a C library the shim runs with, and no entry point of its own)"
                .to_owned(),
        );
    };
    let arch = answer["arch"].as_str().unwrap_or_default();
    if arch != host_arch {
        return Err(format!(
            "it is built for `{arch}` and this host is `{host_arch}`; build the image for the \
             host's architecture"
        ));
    }
    let results = |key: &str| -> Vec<Value> { answer[key].as_array().cloned().unwrap_or_default() };
    let find = |list: &[Value], path: &str| -> Option<Value> {
        list.iter()
            .find(|r| r["path"].as_str() == Some(path))
            .cloned()
    };
    let failed = |result: &Value| -> Option<String> {
        if result["ran"].as_bool() != Some(true) {
            return Some(format!(
                "does not run there ({})",
                result["error"].as_str().unwrap_or("no reason given")
            ));
        }
        match result["status"].as_i64() {
            Some(0) => None,
            status => Some(format!(
                "ended `--version` with {}",
                status.map_or("no status".to_owned(), |s| s.to_string())
            )),
        }
    };
    let interpreters = results("interpreters");
    for (language, list) in [("Python", &image.python), ("R", &image.r)] {
        for wanted in list {
            let path = wanted.path.to_string_lossy();
            let Some(result) = find(&interpreters, &path) else {
                return Err(format!(
                    "its self-test did not report the {language} interpreter `{path}`"
                ));
            };
            if let Some(why) = failed(&result) {
                return Err(format!("the {language} interpreter `{path}` {why}"));
            }
            let output = result["output"].as_str().unwrap_or_default();
            match reported_version(output) {
                Some(found) if same_version(&wanted.version, found) => {}
                found => {
                    return Err(format!(
                        "the {language} interpreter `{path}` reports version `{}`, and the \
                         configuration says `{}`; correct `[[images]]` or the image",
                        found.unwrap_or("none"),
                        wanted.version
                    ));
                }
            }
        }
    }
    let tools = results("tools");
    for (name, dir) in &image.tools {
        let program = tool_program(name, dir);
        let path = program.to_string_lossy();
        let Some(result) = find(&tools, &path) else {
            return Err(format!("its self-test did not report the tool `{path}`"));
        };
        if let Some(why) = failed(&result) {
            return Err(format!("the tool `{name}` at `{path}` {why}"));
        }
    }
    let release = &answer["os_release"];
    let field = |key: &str| {
        release[key]
            .as_str()
            .filter(|v| !v.is_empty())
            .unwrap_or("unknown")
            .to_owned()
    };
    Ok(Platform {
        os: field("ID"),
        os_version: field("VERSION_ID"),
        arch: arch.to_owned(),
    })
}

/// What the self-test of one image needs.
pub struct SelfTest<'a> {
    pub client: &'a api::Client,
    pub info: &'a Info,
    pub service: ServiceLimits,
    pub setup: bool,
    pub trees: &'a Trees,
    pub hub_label: &'a str,
    pub maker: &'a str,
    pub runtime_uid: u32,
    pub hub_uid: u32,
    /// The container id it runs as: the probes'.
    pub probe_id: u32,
    /// Counted with the probes (C134(6)).
    pub book: &'a Mutex<ProbeBook>,
}

fn hex_name() -> String {
    let mut bytes = [0u8; 8];
    let _ = rustix::rand::getrandom(&mut bytes, rustix::rand::GetRandomFlags::empty());
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The self-test's runtime directory and log, removed when dropped.
struct Place {
    trees: Trees,
    name: String,
}

impl Drop for Place {
    fn drop(&mut self) {
        let _ = rundir::remove(&self.trees.run_i, &self.name);
        let _ = std::fs::remove_file(self.trees.logs.join(format!("{}.log", self.name)));
    }
}

impl SelfTest<'_> {
    /// The plan of the self-test of `image`, of the id `image_id` whose
    /// own `PATH` and `LANG` are `image_env`.
    pub fn plan(
        &self,
        image_id: &str,
        image_env: ImageEnv,
        name: &str,
        image: &ImageConfig,
    ) -> ContainerPlan {
        let log_in = format!("{DATA_ROOT}/logs/{name}.log");
        let run_in = format!("{RUN_ROOT}/i/{name}");
        let same = |path: &str| Mount {
            source: path.into(),
            target: path.into(),
            writable: true,
        };
        ContainerPlan {
            role: Role::SelfTest,
            name: name.to_owned(),
            image_id: image_id.to_owned(),
            user: (self.probe_id, self.probe_id),
            work_dir: PathBuf::from("/"),
            image_env,
            mounts: vec![same(&run_in), same(&log_in)],
            tmp_bytes: 1 << 20,
            limits: SELFTEST_LIMITS,
            network: Net::None,
            labels: BTreeMap::from([
                (HUB_LABEL.to_owned(), self.hub_label.to_owned()),
                (MAKER_LABEL.to_owned(), self.maker.to_owned()),
            ]),
            shim_args: selftest_args(&log_in, image),
            stop_timeout: Duration::from_secs(5),
            capabilities: Vec::new(),
        }
    }

    /// Runs the self-test of `image` in the id `image_id`: its answer
    /// (`None` when it gave none) or why it could not run.
    pub async fn run(
        &self,
        image_id: &str,
        image_env: ImageEnv,
        image: &ImageConfig,
    ) -> Result<Option<Value>, Undecided> {
        let host =
            crate::podman::ids::host_id(&self.info.host.id_mappings.uidmap, self.probe_id)
                .ok_or_else(|| Undecided::Failed("the probe's id is outside the mapping".into()))?;
        let name = format!("{SELFTEST_PREFIX}{}", hex_name());
        let place = Place {
            trees: self.trees.clone(),
            name: name.clone(),
        };
        rundir::make_run_dir(
            &self.trees.run_i,
            &name,
            self.runtime_uid,
            host,
            self.hub_uid,
        )
        .map_err(|e| Undecided::Failed(format!("cannot make the self-test's directory: {e}")))?;
        let log = self.trees.logs.join(format!("{name}.log"));
        establish::make_log(&log)
            .map_err(|e| Undecided::Failed(format!("cannot make the self-test's log: {e}")))?;
        let plan = self.plan(image_id, image_env, &name, image);
        establish::run_once(
            self.client,
            &plan,
            self.info,
            Some(self.service),
            self.setup,
            self.book,
        )
        .await?;
        let text = std::fs::read_to_string(&log)
            .map_err(|e| Undecided::Failed(format!("cannot read the self-test's answer: {e}")))?;
        drop(place);
        Ok(text
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .find(|v| v.get("arch").is_some()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use openseat_types::config::Interpreter;
    use serde_json::json;

    fn image() -> ImageConfig {
        ImageConfig {
            name: "py".into(),
            reference: "localhost/py:1".into(),
            python: vec![Interpreter {
                version: "3.12".into(),
                path: "/usr/bin/python3.12".into(),
            }],
            r: Vec::new(),
            tools: BTreeMap::from([("uv".to_owned(), PathBuf::from("/opt/uv"))]),
            r_platform: None,
        }
    }

    fn answer(python: &str, arch: &str) -> Value {
        json!({
            "os_release": {"ID": "debian", "VERSION_ID": "12"},
            "arch": arch,
            "interpreters": [{"path": "/usr/bin/python3.12", "ran": true, "status": 0, "output": python}],
            "tools": [{"path": "/opt/uv/uv", "ran": true, "status": 0, "output": "uv 0.8.0"}],
        })
    }

    /// [4.3-G] The self-test's arguments name each interpreter and each
    /// tool's program in its directory.
    #[test]
    fn the_selftest_names_each_interpreter_and_tool() {
        assert_eq!(
            selftest_args("/l", &image()),
            [
                "selftest",
                "--out",
                "/l",
                "--interpreter",
                "/usr/bin/python3.12",
                "--tool",
                "/opt/uv/uv"
            ]
        );
    }

    /// [4.3-G] The verdict: the platform from `os-release`; unusable when
    /// the shim gave nothing, the architecture is another, an interpreter
    /// reports another version or does not run, or a tool fails.
    #[test]
    fn the_verdict_follows_the_image_contract() {
        let platform = judge(Some(&answer("Python 3.12.3", "x86_64")), &image(), "x86_64").unwrap();
        assert_eq!(
            platform,
            Platform {
                os: "debian".into(),
                os_version: "12".into(),
                arch: "x86_64".into()
            }
        );
        assert!(
            judge(None, &image(), "x86_64")
                .unwrap_err()
                .contains("shim")
        );
        let other = judge(
            Some(&answer("Python 3.12.3", "aarch64")),
            &image(),
            "x86_64",
        );
        assert!(other.unwrap_err().contains("aarch64"));
        let wrong = judge(Some(&answer("Python 3.11.9", "x86_64")), &image(), "x86_64");
        assert!(wrong.unwrap_err().contains("3.11.9"));
        let mut gone = answer("", "x86_64");
        gone["interpreters"][0] =
            json!({"path": "/usr/bin/python3.12", "ran": false, "error": "No such file"});
        assert!(
            judge(Some(&gone), &image(), "x86_64")
                .unwrap_err()
                .contains("does not run")
        );
        let mut tool = answer("Python 3.12.3", "x86_64");
        tool["tools"][0]["status"] = json!(127);
        assert!(
            judge(Some(&tool), &image(), "x86_64")
                .unwrap_err()
                .contains("uv")
        );
    }

    #[test]
    fn versions_match_by_components() {
        assert_eq!(reported_version("Python 3.12.3"), Some("3.12.3"));
        assert_eq!(
            reported_version("R version 4.4.1 (2024-06-14)"),
            Some("4.4.1")
        );
        assert_eq!(reported_version("nothing"), None);
        assert!(same_version("3.12", "3.12.3"));
        assert!(same_version("3.12.3", "3.12.3"));
        assert!(!same_version("3.12", "3.120.1"));
        assert!(!same_version("3.1", "3.12.0"));
        assert!(!same_version("3.12.3.1", "3.12.3"));
    }
}
