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
//!     log), runs `shim selftest --out <log>` with each interpreter and
//!     tool of the id's record. Its answer is judged by [`judge`]: the
//!     architecture and the system are those the runtime's inspect of the
//!     id reports, never what a program inside the image says (C138(3)).
//! *   **The record of an id (C138(4)).** The Hub keeps one file for each
//!     id it examined, in `<data dir>/podman-images/<id>.json`
//!     ([`ImageRecord`]): the entry as it was configured when the id was
//!     first seen (its interpreters, tools and `r_platform`, which builds
//!     and starts take, C81), the inputs of the verdict and the verdict.
//!     An id is examined once per verdict: again only when the inputs
//!     changed, at `check --again`, or when the record cannot be read. A
//!     configuration that now says otherwise for a recorded id is said;
//!     the record is kept. `check` examines but stores nothing (C138(6)).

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
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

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

/// The Hub's directory of the records of image ids, in its data
/// directory: never mounted in a container.
pub const IMAGES_DIR: &str = "podman-images";

/// The version of what the self-test asks and how its answer is judged:
/// a change examines every id again.
pub const SELFTEST_VERSION: u32 = 2;

/// The most of a self-test's answer the Hub reads.
pub const MAX_ANSWER_BYTES: u64 = 256 * 1024;

/// What a verdict depends on: the interpreters and tools of the id's
/// record, the host's architecture and system, and the self-test's
/// version. The same inputs give the same verdict.
pub fn inputs(image: &ImageConfig, host: (&str, &str)) -> String {
    serde_json::json!({
        "python": image.python,
        "r": image.r,
        "tools": image.tools,
        "r_platform": image.r_platform,
        "host": [host.0, host.1],
        "selftest": SELFTEST_VERSION,
    })
    .to_string()
}

/// The verdict on an id, as recorded.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Verdict {
    Usable { platform: Platform },
    Unusable { reason: String },
}

impl Verdict {
    pub fn result(&self) -> Result<Platform, String> {
        match self {
            Verdict::Usable { platform } => Ok(platform.clone()),
            Verdict::Unusable { reason } => Err(reason.clone()),
        }
    }
}

/// Why something of an image cannot be used.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Failure {
    pub why: String,
    /// Whether this is no fact of the image: a program did not answer in
    /// time, was ended by a signal or could not be started for want of
    /// something of the host. It may be otherwise the next time, and is
    /// never written down.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub undecided: bool,
}

impl Failure {
    pub fn undecided(why: impl Into<String>) -> Failure {
        Failure {
            why: why.into(),
            undecided: true,
        }
    }
}

/// What is the image's own.
impl From<String> for Failure {
    fn from(why: String) -> Failure {
        Failure {
            why,
            undecided: false,
        }
    }
}

/// How long an examination that decided nothing is remembered. A self-test
/// takes minutes when a program of the image hangs, and the deployments of a
/// backend wait for one another meanwhile.
pub const REMEMBERED_FOR: Duration = Duration::from_secs(5 * 60);

/// What examinations that decided nothing said, by the image's id and the
/// inputs. It is in this process alone: a restart asks again.
#[derive(Debug)]
pub struct Remembered<T>(BTreeMap<(String, String), (Instant, T)>);

impl<T> Default for Remembered<T> {
    fn default() -> Self {
        Remembered(BTreeMap::new())
    }
}

impl<T: Clone> Remembered<T> {
    /// What was said at most [`REMEMBERED_FOR`] before `now`.
    pub fn get(&mut self, id: &str, inputs: &str, now: Instant) -> Option<T> {
        self.0
            .retain(|_, (at, _)| now.saturating_duration_since(*at) < REMEMBERED_FOR);
        self.0
            .get(&(id.to_owned(), inputs.to_owned()))
            .map(|(_, said)| said.clone())
    }

    /// What was said of the image `id` last, whatever the inputs.
    pub fn of_id(&self, id: &str, now: Instant) -> Option<T> {
        self.0
            .iter()
            .filter(|((of, _), (at, _))| {
                of == id && now.saturating_duration_since(*at) < REMEMBERED_FOR
            })
            .max_by_key(|(_, (at, _))| *at)
            .map(|(_, (_, said))| said.clone())
    }

    pub fn put(&mut self, id: &str, inputs: &str, now: Instant, said: T) {
        self.0
            .insert((id.to_owned(), inputs.to_owned()), (now, said));
    }
}

/// The Hub's record of an image id (C138(4)).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageRecord {
    pub id: String,
    /// The `[[images]]` entry as it was when the id was first seen: its
    /// interpreters, tools and `r_platform` are the id's (C81).
    pub entry: ImageConfig,
    /// [`inputs`] of the verdict.
    pub inputs: String,
    pub verdict: Verdict,
}

/// The path of the record of `id` in `dir`.
pub fn record_path(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("{id}.json"))
}

/// Whether `id` may name a record: 64 lower-case hexadecimal digits.
pub fn is_image_id(id: &str) -> bool {
    id.len() == 64
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// The record of `id`: `None` when there is none; an error when it is
/// there and cannot be read or is not the id's.
pub fn read_record(dir: &Path, id: &str) -> Result<Option<ImageRecord>, String> {
    if !is_image_id(id) {
        return Err(format!("`{}` is not an image id", cut(id, 80)));
    }
    let mut text = String::new();
    match std::fs::File::open(record_path(dir, id)) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("the record of the image {id} cannot be read: {e}")),
        Ok(file) => {
            file.take(MAX_ANSWER_BYTES)
                .read_to_string(&mut text)
                .map_err(|e| format!("the record of the image {id} cannot be read: {e}"))?;
        }
    }
    let record: ImageRecord = serde_json::from_str(&text)
        .map_err(|e| format!("the record of the image {id} cannot be read: {e}"))?;
    if record.id != id {
        return Err(format!("the record of the image {id} names another id"));
    }
    Ok(Some(record))
}

/// Writes the record whole, and to the disk. The entry goes without its
/// `rust`, which has a file of its own ([`super::programs`]): an older release
/// refuses a key it does not know, and would examine the image again.
pub fn write_record(dir: &Path, record: &ImageRecord) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let mut record = record.clone();
    record.entry.rust = Vec::new();
    crate::podman::kind::build::write_whole(
        &record_path(dir, &record.id),
        &serde_json::to_vec(&record).map_err(std::io::Error::other)?,
    )
}

/// What the configuration now says otherwise than the record of its id
/// (C138(4)): said, never taken.
pub fn differs(record: &ImageRecord, now: &ImageConfig) -> Option<String> {
    let mut parts = Vec::new();
    if record.entry.python != now.python || record.entry.r != now.r {
        parts.push("its interpreters");
    }
    if record.entry.tools != now.tools {
        parts.push("its tools");
    }
    if record.entry.r_platform != now.r_platform {
        parts.push("its `r_platform`");
    }
    (!parts.is_empty()).then(|| {
        format!(
            "the `[[images]]` entry `{}` now gives {} other than the Hub recorded when it first \
             saw the image {}; the record is kept. To use the new values, build an image with \
             them (it has a new id) and rebuild the spaces onto it",
            now.name,
            parts.join(" and "),
            &record.id[..12.min(record.id.len())]
        )
    })
}

/// The architecture as the host names it, for the name the runtime's
/// inspect gives (Go's: `amd64`, `arm64`).
pub fn runtime_arch(goarch: &str) -> String {
    match goarch {
        "amd64" => "x86_64".to_owned(),
        "arm64" => "aarch64".to_owned(),
        "386" => "x86".to_owned(),
        "ppc64le" => "powerpc64le".to_owned(),
        other => clean_word(other),
    }
}

/// Text an image supplies, as the Hub records and logs it (C138(11)):
/// at most 64 characters of letters, digits and `.`, `_`, `-`, `+`, `~`;
/// anything else is `unknown`.
pub fn clean_word(text: &str) -> String {
    let fine = !text.is_empty()
        && text.len() <= 64
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-+~".contains(&b));
    if fine {
        text.to_owned()
    } else {
        "unknown".to_owned()
    }
}

/// At most `most` characters of `text`, control characters escaped.
pub fn cut(text: &str, most: usize) -> String {
    let escaped: Vec<char> = text
        .chars()
        .flat_map(|c| {
            if c.is_control() {
                c.escape_default().collect::<Vec<_>>()
            } else {
                vec![c]
            }
        })
        .collect();
    let mut shown: String = escaped.iter().take(most).collect();
    if escaped.len() > most {
        shown.push('…');
    }
    shown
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
/// is unusable (C81). `found` is the architecture and the system the
/// runtime's inspect of the id reports (`Architecture`, `Os`) and `host`
/// the host's (C138(3)); what the shim inside says of itself is not
/// evidence. Unusable: another architecture or system than the host's, no
/// answer (the shim does not run in the image), an interpreter that did
/// not run, failed, or reports another version than its record, or a
/// tool that did not run or failed. What is not decided ([`Failure`]) is
/// never recorded.
pub fn judge(
    answer: Option<&Value>,
    image: &ImageConfig,
    found: (&str, &str),
    host: (&str, &str),
) -> Result<Platform, Failure> {
    let arch = runtime_arch(found.0);
    if arch != host.0 {
        return Err(format!(
            "the runtime reports it built for `{arch}`, and this host is `{}`; build the image \
             for the host's architecture",
            host.0
        )
        .into());
    }
    if found.1 != host.1 {
        return Err(format!(
            "the runtime reports it built for the system `{}`, and this host runs `{}`",
            clean_word(found.1),
            host.1
        )
        .into());
    }
    let Some(answer) = answer else {
        return Err(
            "its self-test gave no answer: the Hub's shim does not run in it (the image needs \
             a C library the shim runs with, and no entry point of its own)"
                .to_owned()
                .into(),
        );
    };
    let results = |key: &str| -> Vec<Value> { answer[key].as_array().cloned().unwrap_or_default() };
    let find = |list: &[Value], path: &str| -> Option<Value> {
        list.iter()
            .find(|r| r["path"].as_str() == Some(path))
            .cloned()
    };
    let failed = |what: String, result: &Value| -> Option<Failure> {
        let ran = result["ran"].as_bool() == Some(true);
        let status = result["status"].as_i64();
        let why = match status {
            Some(0) if ran => return None,
            Some(status) if ran => format!("ended `--version` with {status}"),
            None if ran => "was ended by a signal at `--version`".to_owned(),
            _ => format!(
                "does not run there ({})",
                cut(result["error"].as_str().unwrap_or("no reason given"), 200)
            ),
        };
        Some(Failure {
            why: format!("{what} {why}"),
            undecided: result["undecided"].as_bool() == Some(true) || (ran && status.is_none()),
        })
    };
    let interpreters = results("interpreters");
    for (language, list) in [("Python", &image.python), ("R", &image.r)] {
        for wanted in list {
            let path = wanted.path.to_string_lossy();
            let Some(result) = find(&interpreters, &path) else {
                return Err(format!(
                    "its self-test did not report the {language} interpreter `{path}`"
                )
                .into());
            };
            if let Some(failure) = failed(format!("the {language} interpreter `{path}`"), &result) {
                return Err(failure);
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
                    )
                    .into());
                }
            }
        }
    }
    let tools = results("tools");
    for (name, dir) in &image.tools {
        let program = tool_program(name, dir);
        let path = program.to_string_lossy();
        let Some(result) = find(&tools, &path) else {
            return Err(format!("its self-test did not report the tool `{path}`").into());
        };
        if let Some(failure) = failed(format!("the tool `{name}` at `{path}`"), &result) {
            return Err(failure);
        }
    }
    let release = &answer["os_release"];
    let field = |key: &str| clean_word(release[key].as_str().unwrap_or_default());
    Ok(Platform {
        os: field("ID"),
        os_version: field("VERSION_ID"),
        arch,
        libc: None,
    })
}

/// The root of the keep tags' repositories (§5, C81, C144(2)). Each
/// installation keeps an image id `<id>` that a stored version or
/// environment needs with the tag `localhost/openseat/keep/<installation>:<id>`
/// (its own repository, [`keep_repo`]), so that the operator's
/// `podman image prune`, which removes only images without a tag and
/// without a container, leaves it. Two installations that share a runtime
/// user each keep and remove only their own tag, also for the same id.
///
/// `localhost/openseat/keep:<id>` itself is the old form, from before
/// C144: an installation replaces each one it recorded (see
/// [`KEEP_RECORD`]) by its own form, adding the new tag before it removes
/// the old one.
pub const KEEP_REPO: &str = "localhost/openseat/keep";

/// The repository of the keep tags of the installation `installation`
/// (its label, `hub-<32 hexadecimal digits>`).
pub fn keep_repo(installation: &str) -> String {
    format!("{KEEP_REPO}/{installation}")
}

/// The keep tag of `id` for `installation`, as Podman lists it among an
/// image's names.
pub fn keep_tag(installation: &str, id: &str) -> String {
    format!("{}:{id}", keep_repo(installation))
}

/// The keep tag of `id` in the old form, from before C144(2).
pub fn old_keep_tag(id: &str) -> String {
    format!("{KEEP_REPO}:{id}")
}

/// The file, in the images' directory of the backend, that lists the ids
/// this installation gave a keep tag of the old form (C141(2)), before
/// the tags carried the installation (C144(2)). Only those old tags are
/// ever removed, each once its id has the new tag or is no longer needed:
/// an old tag of another installation, or of an earlier database, is
/// left. Nothing is added to it any more.
pub const KEEP_RECORD: &str = "keep-tags.json";

/// The record of the keep tags of the old form this installation added.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeepRecord {
    /// The ids, each once, in order.
    pub ids: BTreeSet<String>,
}

/// The record in `dir`: empty when there is none; an error when it is
/// there and cannot be read. An id that is not an image id is left out.
pub fn read_keep_record(dir: &Path) -> Result<KeepRecord, String> {
    let path = dir.join(KEEP_RECORD);
    let mut text = String::new();
    match std::fs::File::open(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(KeepRecord::default()),
        Err(e) => return Err(format!("{} cannot be read: {e}", path.display())),
        Ok(file) => {
            // 64 digits and some punctuation per id: far more ids than any
            // host holds.
            file.take(64 * 1024 * 1024)
                .read_to_string(&mut text)
                .map_err(|e| format!("{} cannot be read: {e}", path.display()))?;
        }
    }
    let mut record: KeepRecord = serde_json::from_str(&text)
        .map_err(|e| format!("{} cannot be read: {e}", path.display()))?;
    record.ids.retain(|id| is_image_id(id));
    Ok(record)
}

/// Writes the record whole (a new file renamed over the old), and to the
/// disk.
pub fn write_keep_record(dir: &Path, record: &KeepRecord) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    crate::podman::kind::build::write_whole(
        &dir.join(KEEP_RECORD),
        &serde_json::to_vec(record).map_err(std::io::Error::other)?,
    )
}

/// One keep tag to remove: the image it is on, its repository and its
/// tag (an image id).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Untag {
    pub image: String,
    pub repo: String,
    pub tag: String,
}

/// What one pass of the keep tags does (piece 4.3-I, C141, C144), from
/// the ids the records say are needed, the ids this installation tagged
/// in the old form, and the runtime's list of images.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct KeepPass {
    /// Needed ids in the list without this installation's keep tag:
    /// tagged (a repair: the tag is added when the id is chosen).
    pub tag: Vec<String>,
    /// Needed ids whose recorded old-form tag is replaced: removed only
    /// once the id has this installation's tag (C144(2)).
    pub migrate: Vec<String>,
    /// Keep tags of this installation (and recorded old-form ones) that
    /// name an id no longer needed, or another id than the image's own:
    /// removed. Never while the records need no id at all (IF4).
    pub untag: Vec<Untag>,
    /// `(image id, tag)` of each old-form keep tag this installation did
    /// not record: left as it is, and named. Tags of other installations'
    /// own repositories are theirs and not looked at.
    pub foreign: Vec<(String, String)>,
    /// Needed ids in the list.
    pub present: Vec<String>,
    /// Needed ids the list does not show: looked up one by one before
    /// they are said absent (the list leaves out some images).
    pub unlisted: Vec<String>,
}

/// The pass for `needed` ids, the ids `recorded` with an old-form tag,
/// the runtime's `listed` images and the `installation`'s label. `needed`
/// is `None` when the records cannot tell: then nothing is removed, and
/// nothing is tagged. An empty `needed` removes nothing either: a Hub
/// opened on an empty or another database must not remove the tags its
/// data directory's installation added (IF4). Ids that are not image ids
/// are left out: they cannot name a tag.
pub fn keep_pass(
    needed: Option<&[String]>,
    recorded: &BTreeSet<String>,
    listed: &[api::ImageSummary],
    installation: &str,
) -> KeepPass {
    let told = needed.is_some();
    let needed: BTreeSet<&str> = needed
        .unwrap_or_default()
        .iter()
        .map(String::as_str)
        .filter(|id| is_image_id(id))
        .collect();
    let removes = told && !needed.is_empty();
    let own_repo = keep_repo(installation);
    let own = format!("{own_repo}:");
    let old = format!("{KEEP_REPO}:");
    let mut pass = KeepPass::default();
    let mut seen = BTreeSet::new();
    for image in listed {
        let names: BTreeSet<&str> = image
            .repo_tags
            .iter()
            .chain(&image.names)
            .map(String::as_str)
            .collect();
        let wanted = needed.contains(image.id.as_str());
        for name in &names {
            if let Some(kept) = name.strip_prefix(&own) {
                if kept == image.id && wanted {
                    continue;
                }
                if removes {
                    pass.untag.push(Untag {
                        image: image.id.clone(),
                        repo: own_repo.clone(),
                        tag: kept.to_owned(),
                    });
                }
            } else if let Some(kept) = name.strip_prefix(&old) {
                if !recorded.contains(kept) {
                    if !wanted || kept != image.id {
                        pass.foreign.push((image.id.clone(), kept.to_owned()));
                    }
                } else if kept == image.id && wanted {
                    if told {
                        pass.migrate.push(image.id.clone());
                    }
                } else if removes {
                    pass.untag.push(Untag {
                        image: image.id.clone(),
                        repo: KEEP_REPO.to_owned(),
                        tag: kept.to_owned(),
                    });
                }
            }
        }
        if wanted && seen.insert(image.id.clone()) {
            pass.present.push(image.id.clone());
            if !names.contains(keep_tag(installation, &image.id).as_str()) {
                pass.tag.push(image.id.clone());
            }
        }
    }
    pass.unlisted = needed
        .into_iter()
        .filter(|id| !seen.contains(*id))
        .map(str::to_owned)
        .collect();
    pass
}

/// Where `openseat-hub detect-interpreters --image` looks inside an image
/// (§4, piece 4.3-I): the usual directories of a system and of the
/// official Python and R images.
pub const DETECT_DIRS: [&str; 5] = [
    "/usr/local/bin",
    "/usr/bin",
    "/opt/python/bin",
    "/opt/conda/bin",
    "/opt/R/bin",
];

/// The tools it looks for, each as `(name, directory)`.
pub const DETECT_TOOLS: [(&str, &str); 4] = [
    ("uv", "/opt/uv"),
    ("uv", "/usr/local/bin"),
    ("uv", "/usr/bin"),
    ("uv", "/root/.local/bin"),
];

/// The interpreters' programs it tries: `python3.8` to `python3.15`,
/// then `python3`, and `R`, in each of [`DETECT_DIRS`]: a name with its
/// version is listed before `python3` of the same version.
pub fn detect_candidates() -> (Vec<String>, Vec<String>) {
    let mut python = Vec::new();
    let mut r = Vec::new();
    for dir in DETECT_DIRS {
        for minor in 8..=15 {
            python.push(format!("{dir}/python3.{minor}"));
        }
        python.push(format!("{dir}/python3"));
        r.push(format!("{dir}/R"));
    }
    (python, r)
}

/// The arguments of the self-test that detects (`selftest --out <log>`,
/// each candidate as an interpreter or a tool).
pub fn detect_args(out_in: &str) -> Vec<String> {
    let (python, r) = detect_candidates();
    let mut args = vec!["selftest".to_owned(), "--out".to_owned(), out_in.to_owned()];
    for path in python.iter().chain(&r) {
        args.push("--interpreter".to_owned());
        args.push(path.clone());
    }
    for (name, dir) in DETECT_TOOLS {
        args.push("--tool".to_owned());
        args.push(format!("{dir}/{name}"));
    }
    args
}

/// What `detect-interpreters --image` found in an image.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Detected {
    /// `(version, path)`, one per version (`major.minor`), the first found.
    pub python: Vec<(String, String)>,
    pub r: Vec<(String, String)>,
    /// Each tool's directory, the first found.
    pub tools: BTreeMap<String, PathBuf>,
    /// The Rust toolchains, as `(release, path of cargo)`, one per release.
    pub rust: Vec<(String, String)>,
    /// The places that have rustup's `cargo`, which is no toolchain's own.
    pub rustups: Vec<String>,
    /// Why it is not known which toolchains there are.
    pub rust_unknown: Option<String>,
}

/// What a detecting self-test's answer shows: each candidate that ran and
/// ended with status 0, with the version it reported.
pub fn detected(answer: &Value) -> Detected {
    let ran = |result: &Value| {
        result["ran"].as_bool() == Some(true) && result["status"].as_i64() == Some(0)
    };
    let mut out = Detected::default();
    let (python, r) = detect_candidates();
    let interpreters = answer["interpreters"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    for (list, candidates) in [(&mut out.python, &python), (&mut out.r, &r)] {
        for candidate in candidates {
            let Some(result) = interpreters
                .iter()
                .find(|i| i["path"].as_str() == Some(candidate.as_str()))
            else {
                continue;
            };
            if !ran(result) {
                continue;
            }
            let Some(version) = reported_version(result["output"].as_str().unwrap_or_default())
            else {
                continue;
            };
            let short: String = version.split('.').take(2).collect::<Vec<_>>().join(".");
            if !list.iter().any(|(v, _)| *v == short) {
                list.push((short, candidate.clone()));
            }
        }
    }
    let tools = answer["tools"].as_array().cloned().unwrap_or_default();
    for (name, dir) in DETECT_TOOLS {
        let program = format!("{dir}/{name}");
        if out.tools.contains_key(name) {
            continue;
        }
        if tools
            .iter()
            .any(|t| t["path"].as_str() == Some(program.as_str()) && ran(t))
        {
            out.tools.insert(name.to_owned(), PathBuf::from(dir));
        }
    }
    out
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
        self.plan_with(image_id, image_env, name, selftest_args(&log_in, image))
    }

    /// The plan of a self-test container whose shim takes `shim_args`
    /// (`selftest --out <log> …`, the log at `<data root>/logs/<name>.log`).
    pub fn plan_with(
        &self,
        image_id: &str,
        image_env: ImageEnv,
        name: &str,
        shim_args: Vec<String>,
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
            volumes: Default::default(),
            tmp_bytes: 1 << 20,
            limits: SELFTEST_LIMITS,
            network: Net::None,
            labels: BTreeMap::from([
                (HUB_LABEL.to_owned(), self.hub_label.to_owned()),
                (MAKER_LABEL.to_owned(), self.maker.to_owned()),
            ]),
            shim_args,
            stop_timeout: Duration::from_secs(5),
            capabilities: Vec::new(),
        }
    }

    /// Runs the self-test of `image` in the id `image_id`: its answer
    /// (`None` when it gave none) or why it could not run. A shim that was
    /// killed before it answered, or could not write its answer, says nothing
    /// of the image: that is [`Undecided::Failed`].
    pub async fn run(
        &self,
        image_id: &str,
        image_env: ImageEnv,
        image: &ImageConfig,
    ) -> Result<Option<Value>, Undecided> {
        self.run_with(image_id, image_env, |log_in| selftest_args(log_in, image))
            .await
    }

    /// Runs a self-test container in the id `image_id` whose shim takes
    /// the arguments `args` makes of the log's path inside: its answer, or
    /// why it could not run. Waited for [`establish::PROBE_LIMIT`], its
    /// answer read up to [`MAX_ANSWER_BYTES`]; an answer beyond is none.
    pub async fn run_with(
        &self,
        image_id: &str,
        image_env: ImageEnv,
        args: impl FnOnce(&str) -> Vec<String>,
    ) -> Result<Option<Value>, Undecided> {
        let bounds = Bounds {
            wait: establish::PROBE_LIMIT,
            answer_bytes: MAX_ANSWER_BYTES,
        };
        match self.run_bounded(image_id, image_env, args, bounds).await? {
            Bounded::Answer((None, status)) if status == 1 || status > 128 => {
                Err(Undecided::Failed(format!(
                    "the shim ended with the status {status} before it answered: it was killed, \
                     perhaps for want of memory, or the disk of the backend's data directory is \
                     full"
                )))
            }
            Bounded::Answer((answer, _)) => Ok(answer),
            Bounded::TooLarge => Ok(None),
            Bounded::WaitEnded => Err(Undecided::Unavailable(format!(
                "the self-test did not end within {} s",
                bounds.wait.as_secs()
            ))),
        }
    }

    /// [`Self::run_with`] within `bounds`, saying which bound was met
    /// (C141(6)).
    pub async fn run_bounded(
        &self,
        image_id: &str,
        image_env: ImageEnv,
        args: impl FnOnce(&str) -> Vec<String>,
        bounds: Bounds,
    ) -> Result<Bounded<(Option<Value>, i32)>, Undecided> {
        let found = self.run_raw(image_id, image_env, args, bounds).await?;
        Ok(match found {
            Bounded::Answer(ended) => Bounded::Answer((
                String::from_utf8_lossy(&ended.answer)
                    .lines()
                    .filter_map(|l| serde_json::from_str::<Value>(l).ok())
                    .find(|v| v.get("arch").is_some()),
                ended.status,
            )),
            Bounded::TooLarge => Bounded::TooLarge,
            Bounded::WaitEnded => Bounded::WaitEnded,
        })
    }

    /// [`Self::run_bounded`], giving the bytes of the answer as they are and
    /// the status the container ended with.
    pub async fn run_raw(
        &self,
        image_id: &str,
        image_env: ImageEnv,
        args: impl FnOnce(&str) -> Vec<String>,
        bounds: Bounds,
    ) -> Result<Bounded<Ended>, Undecided> {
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
        let log_in = format!("{DATA_ROOT}/logs/{name}.log");
        let plan = self.plan_with(image_id, image_env, &name, args(&log_in));
        let (_, status, _) = establish::run_once_within(
            self.client,
            &plan,
            self.info,
            Some(self.service),
            self.setup,
            self.book,
            bounds.wait,
        )
        .await?;
        let Some(status) = status else {
            return Ok(Bounded::WaitEnded);
        };
        // Read with a bound: the image is the operator's, still its
        // answer is never read whole (C138(1)). One byte more than the
        // bound says whether it was met.
        let mut bytes = Vec::new();
        std::fs::File::open(&log)
            .and_then(|f| f.take(bounds.answer_bytes + 1).read_to_end(&mut bytes))
            .map_err(|e| Undecided::Failed(format!("cannot read the self-test's answer: {e}")))?;
        drop(place);
        if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > bounds.answer_bytes {
            return Ok(Bounded::TooLarge);
        }
        Ok(Bounded::Answer(Ended {
            answer: bytes,
            status,
        }))
    }
}

/// The bounds of a self-test container (C141(6)): how long it is waited
/// for, and how much of its answer is read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bounds {
    pub wait: Duration,
    pub answer_bytes: u64,
}

/// A self-test container that ended: what it wrote, and its status.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ended {
    pub answer: Vec<u8>,
    pub status: i32,
}

/// What a self-test container within [`Bounds`] gave.
#[derive(Clone, Debug, PartialEq)]
pub enum Bounded<T> {
    /// It ended within the wait and its answer within the bound.
    Answer(T),
    /// Its answer is longer than the bound.
    TooLarge,
    /// The wait ended before the container did.
    WaitEnded,
}

/// How long the shim gives one `--version` of a self-test, with the
/// second it takes to read what was left and end what it started.
pub const VERSION_SECONDS: u64 = 11;

/// How much one `--version` result of a self-test can take in its answer:
/// 4 KiB of output, each byte escaped in JSON as at most six, with its
/// path and fields.
pub const VERSION_ANSWER_BYTES: u64 = 6 * 4096 + 1024;

/// The bounds of `detect-interpreters --image` (C141(6)): every candidate
/// may take its whole time and print its whole output. The wait is each
/// candidate's time and a minute for the rest; the answer each
/// candidate's share and [`MAX_ANSWER_BYTES`] for the rest. A container
/// that meets either is said to have met it, never as an image without
/// the shim.
pub fn detect_bounds() -> Bounds {
    let (python, r) = detect_candidates();
    let candidates = u64::try_from(python.len() + r.len() + DETECT_TOOLS.len()).unwrap_or(64);
    Bounds {
        wait: Duration::from_secs(candidates * VERSION_SECONDS + 60),
        answer_bytes: candidates * VERSION_ANSWER_BYTES + MAX_ANSWER_BYTES,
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
            rust: Vec::new(),
            tools: BTreeMap::from([("uv".to_owned(), PathBuf::from("/opt/uv"))]),
            r_platform: None,
        }
    }

    fn answer(python: &str, arch: &str) -> Value {
        json!({
            "os_release": {"ID": "debian", "VERSION_ID": "12"},
            // What the shim says of itself: never taken (C138(3)).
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

    /// What decided nothing is said again for some minutes, for the same id
    /// and the same inputs alone.
    #[test]
    fn what_was_not_decided_is_remembered_for_some_minutes() {
        let mut said = Remembered::default();
        let start = Instant::now();
        said.put("a", "1", start, "slow");
        let almost = start + REMEMBERED_FOR - Duration::from_secs(1);
        assert_eq!(said.get("a", "1", almost), Some("slow"));
        assert_eq!(said.get("a", "2", almost), None);
        assert_eq!(said.get("b", "1", almost), None);
        said.put("a", "2", almost, "later");
        assert_eq!(said.of_id("a", almost), Some("later"));
        assert_eq!(said.of_id("b", almost), None);
        assert_eq!(said.of_id("a", almost + REMEMBERED_FOR), None);
        assert_eq!(said.get("a", "1", start + REMEMBERED_FOR), None);
        assert_eq!(said.0.len(), 1);
    }

    const HOST: (&str, &str) = ("x86_64", "linux");
    const AMD64: (&str, &str) = ("amd64", "linux");

    /// [4.3-G] The verdict: the platform from `os-release`; unusable when
    /// the shim gave nothing, the architecture is another, an interpreter
    /// reports another version or does not run, or a tool fails.
    #[test]
    fn the_verdict_follows_the_image_contract() {
        let platform = judge(
            Some(&answer("Python 3.12.3", "x86_64")),
            &image(),
            AMD64,
            HOST,
        )
        .unwrap();
        assert_eq!(
            platform,
            Platform {
                os: "debian".into(),
                os_version: "12".into(),
                arch: "x86_64".into(),
                libc: None,
            }
        );
        assert!(
            judge(None, &image(), AMD64, HOST)
                .unwrap_err()
                .why
                .contains("shim")
        );
        let wrong = judge(
            Some(&answer("Python 3.11.9", "x86_64")),
            &image(),
            AMD64,
            HOST,
        );
        assert!(wrong.unwrap_err().why.contains("3.11.9"));
        let mut gone = answer("", "x86_64");
        gone["interpreters"][0] =
            json!({"path": "/usr/bin/python3.12", "ran": false, "error": "No such file"});
        assert!(
            judge(Some(&gone), &image(), AMD64, HOST)
                .unwrap_err()
                .why
                .contains("does not run")
        );
        let mut tool = answer("Python 3.12.3", "x86_64");
        tool["tools"][0]["status"] = json!(127);
        assert!(
            judge(Some(&tool), &image(), AMD64, HOST)
                .unwrap_err()
                .why
                .contains("uv")
        );
    }

    /// A `--version` that did not answer in time or was ended by a signal
    /// says nothing of the image; one that fails, or a file that is not
    /// there, does.
    #[test]
    fn a_program_that_was_slow_once_decides_nothing() {
        let undecided = |list: &str, result: Value| {
            let mut said = answer("Python 3.12.3", "x86_64");
            let path = said[list][0]["path"].clone();
            said[list][0] = result;
            said[list][0]["path"] = path;
            judge(Some(&said), &image(), AMD64, HOST)
                .unwrap_err()
                .undecided
        };
        for list in ["interpreters", "tools"] {
            let slow = json!({"ran": false, "error": "10 s", "undecided": true});
            assert!(undecided(list, slow));
            assert!(undecided(list, json!({"ran": true, "status": null})));
            assert!(!undecided(list, json!({"ran": true, "status": 1})));
            assert!(!undecided(
                list,
                json!({"ran": false, "error": "No such file"})
            ));
        }
    }

    /// [C138(3)] The architecture and the system are the runtime's
    /// word: an arm64 image on an x86_64 host is unusable whatever the
    /// shim inside says of itself (an emulated interpreter answers too),
    /// and an image whose shim claims another architecture is judged by
    /// the runtime's. Mutation caught: the shim's `arch` compared again.
    #[test]
    fn the_architecture_is_the_runtimes_word() {
        let said_host = answer("Python 3.12.3", "x86_64");
        let other = judge(Some(&said_host), &image(), ("arm64", "linux"), HOST);
        assert!(other.unwrap_err().why.contains("aarch64"));
        let windows = judge(Some(&said_host), &image(), ("amd64", "windows"), HOST);
        assert!(windows.unwrap_err().why.contains("windows"));
        let said_other = answer("Python 3.12.3", "riscv64");
        let platform = judge(Some(&said_other), &image(), AMD64, HOST).unwrap();
        assert_eq!(platform.arch, "x86_64");
        assert_eq!(runtime_arch("arm64"), "aarch64");
    }

    /// [C138(11)] Text of the image's `os-release` is recorded only when
    /// short and plain; otherwise `unknown`.
    #[test]
    fn the_images_own_text_is_bounded() {
        let mut said = answer("Python 3.12.3", "x86_64");
        said["os_release"]["ID"] = json!("debian\u{1b}[31m");
        said["os_release"]["VERSION_ID"] = json!("1".repeat(65));
        let platform = judge(Some(&said), &image(), AMD64, HOST).unwrap();
        assert_eq!(platform.os, "unknown");
        assert_eq!(platform.os_version, "unknown");
        assert_eq!(clean_word("12.4~rc1+x"), "12.4~rc1+x");
        assert_eq!(cut("a\u{7}b", 10), "a\\u{7}b");
    }

    /// [C138(4)] A record is read back as written; one that does not parse
    /// or names another id is an error, never "none"; the configuration
    /// that now differs is said.
    #[test]
    fn a_record_is_read_back_and_an_unreadable_one_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let id = "a".repeat(64);
        assert_eq!(read_record(dir.path(), &id), Ok(None));
        let record = ImageRecord {
            id: id.clone(),
            entry: image(),
            inputs: inputs(&image(), HOST),
            verdict: Verdict::Unusable { reason: "x".into() },
        };
        write_record(dir.path(), &record).unwrap();
        assert_eq!(read_record(dir.path(), &id), Ok(Some(record.clone())));
        std::fs::write(record_path(dir.path(), &id), b"{").unwrap();
        assert!(read_record(dir.path(), &id).is_err());
        let mut other = record.clone();
        other.id = "b".repeat(64);
        std::fs::write(
            record_path(dir.path(), &id),
            serde_json::to_vec(&other).unwrap(),
        )
        .unwrap();
        assert!(read_record(dir.path(), &id).is_err());
        assert_eq!(differs(&record, &image()), None);
        let mut now = image();
        now.tools.insert("uv".into(), "/elsewhere".into());
        assert!(differs(&record, &now).unwrap().contains("tools"));
    }

    /// [4.3-I, C144(2)] The keep tags' pass: a needed id without this
    /// installation's tag is tagged; its tag of an id no longer needed, or
    /// naming another id than its image's, is removed; another
    /// installation's tag on the same id is not looked at; a recorded tag
    /// of the old form is replaced (tagged anew, then removed) or removed;
    /// an old-form tag not recorded is left and named; a needed id the list
    /// does not show is looked up by itself; what is not an image id names
    /// no tag; an empty list of ids removes nothing (IF4).
    #[test]
    fn the_keep_tags_follow_the_ids_needed() {
        let (a, b, c, d) = (
            "a".repeat(64),
            "b".repeat(64),
            "c".repeat(64),
            "d".repeat(64),
        );
        let me = "hub-0123456789abcdef0123456789abcdef";
        let other = "hub-fedcba9876543210fedcba9876543210";
        let image = |id: &str, names: &[String]| api::ImageSummary {
            id: id.to_owned(),
            repo_tags: names.to_vec(),
            ..api::ImageSummary::default()
        };
        let listed = vec![
            image(&a, &["localhost/py:1".to_owned(), keep_tag(other, &a)]),
            image(&b, &[keep_tag(me, &b), keep_tag(other, &b)]),
            image(
                &c,
                &[keep_tag(me, &c), keep_tag(me, &a), keep_tag(other, &c)],
            ),
        ];
        let needed = vec![
            a.clone(),
            b.clone(),
            d.clone(),
            "sha256:nonsense".to_owned(),
        ];
        let none = BTreeSet::new();
        let pass = keep_pass(Some(&needed), &none, &listed, me);
        assert_eq!(pass.tag, std::slice::from_ref(&a));
        assert_eq!(pass.present, [a.clone(), b.clone()]);
        assert_eq!(pass.unlisted, std::slice::from_ref(&d));
        let untag = |image: &str, tag: &str| Untag {
            image: image.to_owned(),
            repo: keep_repo(me),
            tag: tag.to_owned(),
        };
        assert_eq!(pass.untag, [untag(&c, &a), untag(&c, &c)]);
        assert!(pass.foreign.is_empty() && pass.migrate.is_empty());
        // The other installation's pass, with the same ids: its own tags
        // only.
        let theirs = keep_pass(Some(std::slice::from_ref(&b)), &none, &listed, other);
        assert!(theirs.untag.iter().all(|u| u.repo == keep_repo(other)));
        assert_eq!(theirs.untag.len(), 2, "{theirs:?}");
        // Nothing needed, or records that cannot tell: nothing is removed
        // or added.
        for unsure in [
            keep_pass(Some(&[]), &none, &listed, me),
            keep_pass(None, &none, &listed, me),
        ] {
            assert!(
                unsure.untag.is_empty() && unsure.tag.is_empty() && unsure.migrate.is_empty(),
                "{unsure:?}"
            );
        }
        // The old form: recorded and needed, replaced; recorded and not
        // needed, removed; not recorded, left and named.
        let old = vec![
            image(&a, &[old_keep_tag(&a)]),
            image(&b, &[old_keep_tag(&b)]),
            image(&c, &[old_keep_tag(&c)]),
        ];
        let recorded: BTreeSet<String> = [a.clone(), b.clone()].into();
        let pass = keep_pass(Some(std::slice::from_ref(&a)), &recorded, &old, me);
        assert_eq!(pass.migrate, std::slice::from_ref(&a));
        assert_eq!(pass.tag, std::slice::from_ref(&a));
        assert_eq!(
            pass.untag,
            [Untag {
                image: b.clone(),
                repo: KEEP_REPO.to_owned(),
                tag: b.clone()
            }]
        );
        assert_eq!(pass.foreign, [(c.clone(), c.clone())]);
        assert_eq!(
            keep_tag(me, &a),
            format!("localhost/openseat/keep/{me}:{a}")
        );
        assert_eq!(old_keep_tag(&a), format!("localhost/openseat/keep:{a}"));
    }

    /// [4.3-I] `detect-interpreters --image`: each interpreter that ran,
    /// one per `major.minor`, the first found; R is found too (the Hub
    /// then says it does not run it on this kind); a tool by its
    /// directory; what did not run is left out.
    /// C141(6): the bounds of detection hold every candidate's whole
    /// time and whole output, as the shim gives them (10 s and 4 KiB each).
    #[test]
    fn the_bounds_of_detection_hold_every_candidate() {
        let candidates = u64::try_from(detect_args("/l").len() - 3).unwrap() / 2;
        assert_eq!(candidates, 54, "45 Pythons, 5 Rs and 4 tools");
        let bounds = detect_bounds();
        assert!(bounds.wait >= Duration::from_secs(candidates * 10 + 30));
        assert!(bounds.answer_bytes >= candidates * 6 * 4096);
        assert!(bounds.wait > establish::PROBE_LIMIT);
    }

    #[test]
    fn detection_lists_what_ran_in_the_image() {
        let args = detect_args("/l");
        assert!(args.contains(&"/usr/local/bin/python3.12".to_owned()));
        assert!(args.contains(&"/opt/uv/uv".to_owned()));
        let answer = json!({
            "arch": "x86_64",
            "interpreters": [
                {"path": "/usr/local/bin/python3", "ran": true, "status": 0, "output": "Python 3.12.3"},
                {"path": "/usr/local/bin/python3.12", "ran": true, "status": 0, "output": "Python 3.12.3"},
                {"path": "/usr/bin/python3.11", "ran": true, "status": 0, "output": "Python 3.11.2"},
                {"path": "/usr/bin/python3.13", "ran": true, "status": 1, "output": ""},
                {"path": "/usr/bin/python3.9", "ran": false, "error": "No such file"},
                {"path": "/usr/bin/R", "ran": true, "status": 0, "output": "R version 4.4.1 (2024-06-14)"}
            ],
            "tools": [
                {"path": "/opt/uv/uv", "ran": false, "error": "No such file"},
                {"path": "/usr/local/bin/uv", "ran": true, "status": 0, "output": "uv 0.8.0"}
            ]
        });
        let found = detected(&answer);
        assert_eq!(
            found.python,
            [
                ("3.12".to_owned(), "/usr/local/bin/python3.12".to_owned()),
                ("3.11".to_owned(), "/usr/bin/python3.11".to_owned())
            ]
        );
        assert_eq!(found.r, [("4.4".to_owned(), "/usr/bin/R".to_owned())]);
        assert_eq!(
            found.tools,
            BTreeMap::from([("uv".to_owned(), PathBuf::from("/usr/local/bin"))])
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
