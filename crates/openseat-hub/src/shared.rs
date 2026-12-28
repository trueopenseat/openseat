//! The shared data directory (stage 5, piece 5.2b1, first round; C68,
//! C71, C74, C76, C103, C104, C117).
//!
//! Several nodes share one data directory. This module holds what a node
//! does to use it safely:
//!
//! *   **The guarded threads** ([`Guarded`], in `openseat-types`): every
//!     call of the Hub on the directory runs in one of sixteen threads
//!     with a time limit, 5 s on PostgreSQL and none on SQLite.
//!     [`Shared::call`] makes such a call from a task.
//! *   **The state "stuck"** ([`Shared::state`]): once no call was
//!     answered in time for 30 s the node says so in what it publishes
//!     ([`Published`]), takes no new work, and tries one small write
//!     every 10 s. The task is [`start_tasks`].
//! *   **Readiness** ([`readiness`]): a stuck node answers `404` on
//!     `/.openseat-hub/ready` while another active member publishes a
//!     directory that answers, and stays ready when none does (C103).
//! *   **The checks before a node is active** ([`before_active`], the
//!     table of §3): the mount's options, the sockets, the runtime
//!     directory, a file written and synced, the member's file of the
//!     oldest active member. A node that fails one is refused with
//!     `node.filesystem` naming the check. `openseat-hub check` prints
//!     the same findings ([`findings`]).
//! *   **A joining node is seen by another** ([`witness`], C104): each
//!     member writes `members/<its id>` holding the value `proof` of its
//!     row. Every active member looks every 5 s for joining rows that
//!     nobody has seen, reads their files through its own mount, and
//!     records itself in `seen_by` when the content is equal.
//! *   **The Hub's own SQLite database on a network mount**
//!     ([`sqlite_start`], C76).
//!
//! On SQLite, with one node, the calls go through the same threads; no
//! check stops a start except the one of C76, and no task of this module
//! runs.
//!
//! A build with the feature `test-hooks`, which no release has, has
//! a stand-in for a file system that misbehaves ([`Layer`], C117(9)).
//!
//! Left to the second round of the piece (5.2b1b): the work of the
//! executor, the deployer and the proxy through the guarded threads; the
//! syncing of logs; the helper's trial as root and its putting in place
//! without the no-replace rename.

use crate::membership::{BEAT_EVERY, Membership, Refusal};
use crate::mounts::{self, MountFacts};
use openseat_dispatch::SpacePublished;
use openseat_store::model::{Beat, Member, MemberState, Millis, NodeId};
use openseat_store::repo::MemberRepo;
use openseat_store::{DatabaseKind, HubStore, lease_clock};
use openseat_types::ErrorCode;
use openseat_types::id::VersionId;
use openseat_types::paths::Layout;
use serde::{Deserialize, Serialize};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub use openseat_types::shared::{
    CALL_LIMIT, Guarded, PROBE_EVERY, Probing, STUCK_AFTER, StorageState, Stuck, THREADS,
    open_named, open_named_with,
};

/// How many heartbeats old a published value may be before readers
/// ignore it.
pub const PUBLISHED_FOR_BEATS: u32 = 3;
/// The most a published value may weigh, in bytes (piece 5.2c2).
pub const PUBLISHED_MAX_BYTES: usize = 256 * 1024;
/// After how long without a witness a joining node says that no member
/// has seen it.
pub const NOT_SEEN_AFTER: Duration = Duration::from_secs(15);
/// After how long without a witness a start ends, when an active member
/// whose directory answers exists (C123(1)).
pub const UNSEEN_LIMIT: Duration = Duration::from_secs(60);

/// Whether a member that has been unseen for `unseen_for` stops asking
/// (C123(1)). A node on a copy of the directory is never seen. If it
/// went on asking, it would become active in the moment the one active
/// member restarts, and the node on the real directory would be kept
/// out. So a start ends once it was unseen for [`UNSEEN_LIMIT`] while
/// `another_answers`: an active member with a fresh heartbeat whose
/// directory answers, which would have seen it. Without such a member,
/// and at a rejoin, the wait keeps its longer bound.
pub fn unseen_ends(unseen_for: Duration, rejoin: bool, another_answers: bool) -> bool {
    !rejoin && unseen_for >= UNSEEN_LIMIT && another_answers
}

/// The longest a member's file is.
const FILE_LIMIT: u64 = 256;

// ---------------------------------------------------------------------
// The stand-in for a file system that misbehaves.

/// Names the control file of the stand-in. Read only by a build with the
/// feature `test-hooks`.
pub const LAYER_VARIABLE: &str = "OPENSEAT_TEST_STORAGE_LAYER";

/// A layer in front of the Hub's calls on the data directory, for the
/// tests of several nodes (C117(9)). It exists only in a build with the
/// feature `test-hooks`; in every other build it is nothing.
///
/// Its control file holds one word per line, and is read again at each
/// call, so a test changes it while the Hub runs:
///
/// *   `stand_still`: a call does not return while the word is there, as
///     on a mount whose server does not answer;
/// *   `slow_ms=N`: each call takes N ms longer;
/// *   `refuse_chown`: a change of owner is refused, as on a storage that
///     squashes root;
/// *   `no_noreplace`: the no-replace rename answers "invalid" (for the
///     second round of the piece);
/// *   `data_dir_as=PATH`: the path that the likeness of the nodes (§6)
///     takes the data directory to be at. Only that item uses it; every
///     call on the directory still goes to the node's real directory.
///     It lets a test put a copy of the directory where the cluster's
///     paths are equal, as on two hosts.
#[derive(Clone, Debug, Default)]
pub struct Layer {
    #[cfg(feature = "test-hooks")]
    control: Option<Arc<std::path::PathBuf>>,
}

impl Layer {
    /// No layer.
    pub fn none() -> Layer {
        Layer::default()
    }

    /// The layer whose control file is at `path`.
    #[cfg(feature = "test-hooks")]
    pub fn at(path: impl Into<std::path::PathBuf>) -> Layer {
        Layer {
            control: Some(Arc::new(path.into())),
        }
    }

    /// The layer that the environment names; none in a build without the
    /// feature.
    pub fn from_env() -> Layer {
        #[cfg(feature = "test-hooks")]
        if let Some(path) = std::env::var_os(LAYER_VARIABLE) {
            tracing::warn!(
                "the calls on the data directory pass a stand-in layer for tests, controlled \
                 by the file {}",
                Path::new(&path).display()
            );
            return Layer::at(std::path::PathBuf::from(path));
        }
        Layer::default()
    }

    #[cfg(feature = "test-hooks")]
    fn words(&self) -> Vec<String> {
        self.control
            .as_ref()
            .and_then(|path| std::fs::read_to_string(path.as_path()).ok())
            .map(|text| text.lines().map(|line| line.trim().to_owned()).collect())
            .unwrap_or_default()
    }

    #[cfg(feature = "test-hooks")]
    fn says(&self, word: &str) -> bool {
        self.words().iter().any(|found| found == word)
    }

    #[cfg(not(feature = "test-hooks"))]
    fn says(&self, _word: &str) -> bool {
        false
    }

    /// Runs at the start of each guarded call, in the guarded thread.
    fn before_call(&self) {
        #[cfg(feature = "test-hooks")]
        {
            if self.control.is_none() {
                return;
            }
            let slow = self
                .words()
                .iter()
                .find_map(|word| word.strip_prefix("slow_ms=")?.parse::<u64>().ok());
            if let Some(ms) = slow {
                std::thread::sleep(Duration::from_millis(ms));
            }
            while self.says("stand_still") {
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }

    /// Whether a change of owner is refused.
    pub fn refuses_chown(&self) -> bool {
        self.says("refuse_chown")
    }

    /// The path that the fingerprint of `data_dir` is made from, when the
    /// layer names one. Always `None` in a build without the feature.
    pub fn data_dir_as(&self) -> Option<std::path::PathBuf> {
        #[cfg(feature = "test-hooks")]
        {
            self.words()
                .iter()
                .find_map(|word| word.strip_prefix("data_dir_as="))
                .filter(|path| !path.is_empty())
                .map(std::path::PathBuf::from)
        }
        #[cfg(not(feature = "test-hooks"))]
        {
            None
        }
    }

    /// Whether the no-replace rename answers "invalid".
    pub fn lacks_noreplace(&self) -> bool {
        self.says("no_noreplace")
    }
}

// ---------------------------------------------------------------------
// What a member publishes.

/// What a member publishes with its heartbeat (C117(7)): the state of its
/// data directory, and its warnings. Piece 5.2c2 adds to it; a reader
/// ignores the fields it does not know, and takes a field that is absent
/// as its default.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Published {
    #[serde(default)]
    pub storage: PublishedStorage,
    /// What the node warns about: shown by `openseat admin nodes`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    /// What the node publishes of the spaces it has instances of (piece
    /// 5.2c2): the instances counted per version, and the free slots. It
    /// is used for `spare_slots` and for display, and by nothing that
    /// must be exact.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub spaces: Vec<SpacePublished>,
    /// Whether the node can still start instances within its host
    /// limits.
    #[serde(default)]
    pub can_start: bool,
    /// The versions the node cannot start.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unavailable: Vec<VersionId>,
    /// Set by a node that drains (piece 5.2e1): whether it has no
    /// instance, run or build left. `None` for a node that does not
    /// drain.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub empty: Option<bool>,
    /// Whether the node may run instances which none of its places shows:
    /// those of a backend that has not answered since its start, or ones
    /// that run without a place. Absent means no. The deployer reads it
    /// ([`openseat_store::model::Beat::may_run_unseen`]).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unseen: bool,
}

/// The state of a member's data directory, as it publishes it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PublishedStorage {
    Answers,
    Stuck,
    /// Nothing is known: also a value this release does not know.
    #[default]
    #[serde(other)]
    Unknown,
}

impl Published {
    /// What `text` publishes; nothing known for a text that is absent or
    /// cannot be read.
    ///
    /// Each part is read by itself: one that does not parse, as a later
    /// form of it would not, is left out and does not take the others with
    /// it (C144 L8). Of the spaces, each one that parses is kept.
    pub fn read(text: Option<&str>) -> Published {
        let Some(serde_json::Value::Object(fields)) =
            text.and_then(|text| serde_json::from_str(text).ok())
        else {
            return Published::default();
        };
        let part = |name: &str| fields.get(name).cloned();
        Published {
            storage: part("storage")
                .and_then(|v| serde_json::from_value(v).ok())
                .unwrap_or_default(),
            warnings: part("warnings")
                .and_then(|v| serde_json::from_value(v).ok())
                .unwrap_or_default(),
            spaces: match part("spaces") {
                Some(serde_json::Value::Array(items)) => items
                    .into_iter()
                    .filter_map(|v| serde_json::from_value(v).ok())
                    .collect(),
                _ => Vec::new(),
            },
            can_start: part("can_start")
                .and_then(|v| serde_json::from_value(v).ok())
                .unwrap_or_default(),
            unavailable: part("unavailable")
                .and_then(|v| serde_json::from_value(v).ok())
                .unwrap_or_default(),
            empty: part("empty").and_then(|v| serde_json::from_value(v).ok()),
            unseen: part("unseen") == Some(serde_json::Value::Bool(true)),
        }
    }

    /// Whether `text` is of a node that publishes what it runs: it names
    /// whether the node can start instances, which every such node does.
    pub fn publishes_spaces(text: &str) -> bool {
        matches!(
            serde_json::from_str::<serde_json::Value>(text),
            Ok(serde_json::Value::Object(fields)) if fields.contains_key("can_start")
        )
    }

    /// The published value as it is stored with a heartbeat: at most
    /// 256 KB. A node with more to say leaves its spaces out; what it can
    /// start and what it cannot start stay.
    pub fn text(&self) -> String {
        let write = |published: &Published| {
            serde_json::to_string(published).unwrap_or_else(|_| "{}".to_owned())
        };
        let text = write(self);
        if text.len() <= PUBLISHED_MAX_BYTES {
            return text;
        }
        write(&Published {
            spaces: Vec::new(),
            ..self.clone()
        })
    }
}

// ---------------------------------------------------------------------
// Readiness.

/// What `/.openseat-hub/ready` answers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ready {
    /// `200`.
    Yes,
    /// `404`: the node keeps its browsers and gets no new ones.
    KeepOnly,
    /// `503`.
    No,
}

/// The answer of `/ready` for a node (C103). `serves`: it is an active
/// member. `stuck`: its data directory is stuck. `another_answers`:
/// another active member publishes a directory that answers. With the
/// storage down for every node, each stays ready.
pub fn readiness(serves: bool, stuck: bool, another_answers: bool) -> Ready {
    if !serves {
        Ready::No
    } else if stuck && another_answers {
        Ready::KeepOnly
    } else {
        Ready::Yes
    }
}

/// How long after this node found its directory stuck another member's
/// heartbeat must have been written to count for `404`: two heartbeats.
/// An outage that reaches every node is found by each within one small
/// read of the others (5 s), so a member that still publishes "answers"
/// after this time has a directory that answers.
pub const ANOTHER_AFTER: Duration = Duration::from_secs(10);

/// Whether a member other than `me` is `active` and publishes a
/// directory that answers, in a heartbeat at most three heartbeats old at
/// `now`, the database's time, and not written before `since`.
pub fn another_answers(
    rows: &[(Member, Option<Beat>)],
    me: &NodeId,
    now: Millis,
    since: Millis,
) -> bool {
    let fresh = Millis::try_from((BEAT_EVERY * PUBLISHED_FOR_BEATS).as_millis()).unwrap_or(0);
    rows.iter().any(|(member, beat)| {
        member.id != *me
            && member.state == MemberState::Active
            && beat.as_ref().is_some_and(|beat| {
                now.saturating_sub(beat.beat_at) <= fresh
                    && beat.beat_at >= since
                    && Published::read(beat.published.as_deref()).storage
                        == PublishedStorage::Answers
            })
    })
}

/// The earliest time, in the database's, of a heartbeat that counts for
/// a node that has been stuck for `stuck_for` at `now`.
pub fn counts_since(now: Millis, stuck_for: Duration) -> Millis {
    let stuck_for = Millis::try_from(stuck_for.as_millis()).unwrap_or(Millis::MAX);
    let after = Millis::try_from(ANOTHER_AFTER.as_millis()).unwrap_or(0);
    now.saturating_sub(stuck_for).saturating_add(after)
}

// ---------------------------------------------------------------------
// The findings of the checks.

/// What a check of the data directory found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Finding {
    /// The check, as `node.filesystem` names it.
    pub check: &'static str,
    pub outcome: Outcome,
    pub text: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The node does not become `active`.
    Refused,
    /// Shown in `check`, in `openseat admin nodes` and at each start.
    Warned,
}

/// The names of the checks.
pub mod checks {
    pub const MOUNT_OPTIONS: &str = "mount options";
    pub const SOCKETS: &str = "sockets";
    pub const RUNTIME_DIR: &str = "runtime directory";
    pub const WRITE_AND_SYNC: &str = "write and sync";
    pub const ROOT_IS_ROOT: &str = "root is root";
    pub const MEMBERS_FILE: &str = "member's file";
    pub const SEEN: &str = "not seen by another member";
}

impl Finding {
    fn refused(check: &'static str, text: impl Into<String>) -> Finding {
        Finding {
            check,
            outcome: Outcome::Refused,
            text: text.into(),
        }
    }

    fn warned(check: &'static str, text: impl Into<String>) -> Finding {
        Finding {
            check,
            outcome: Outcome::Warned,
            text: text.into(),
        }
    }

    /// The refusal of a node for this finding.
    pub fn refusal(&self) -> Refusal {
        Refusal::new(
            ErrorCode::NodeFilesystem,
            format!(
                "the data directory failed the check `{}`: {}",
                self.check, self.text
            ),
        )
    }
}

/// What a look at the system says of a Hub's directories.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Seen {
    /// The mount of the data directory.
    pub data: Option<MountFacts>,
    /// The mount of the directory of the instances' sockets.
    pub sockets: Option<MountFacts>,
    /// Whether the two are on one device.
    pub same_device: bool,
}

/// The device of `path`, or of its nearest directory that exists.
fn device_of(path: &Path) -> Option<u64> {
    path.ancestors()
        .find_map(|at| std::fs::metadata(at).ok())
        .map(|meta| meta.dev())
}

/// Looks at the directories of `layout`. This touches the data
/// directory: a caller on PostgreSQL makes it in a guarded thread.
pub fn look(layout: &Layout) -> Seen {
    let data = device_of(layout.data_dir());
    Seen {
        data: mounts::of(layout.data_dir()),
        sockets: mounts::of(layout.run_dir()),
        same_device: data.is_some() && data == device_of(layout.run_dir()),
    }
}

/// Where the instances' sockets of the runtime directory are made and
/// used.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SocketsAt {
    /// By this Hub's own backends, on the Hub's machine: such a socket
    /// cannot be on a network file system (C117(2)).
    Hub,
    /// Only inside pods, each by the processes of one pod (every backend
    /// is of the kind `kubernetes`): the check `sockets` does not apply.
    Pods,
}

impl SocketsAt {
    /// Where the backends of `config` make their sockets.
    pub fn of(config: &openseat_types::config::HubConfig) -> SocketsAt {
        if openseat_exec::kinds::sockets_only_in_pods(
            config.backends.iter().map(|backend| backend.kind),
        ) {
            SocketsAt::Pods
        } else {
            SocketsAt::Hub
        }
    }
}

/// The findings that need no trial (the table of §3, and C117(2) and
/// (3)): the mount's options, the sockets, and the runtime directory.
/// `other_member` names a member of another name that is not ended.
/// The sockets as a Hub's own backends make them: [`findings_with`].
pub fn findings(layout: &Layout, seen: &Seen, other_member: Option<&str>) -> Vec<Finding> {
    findings_with(layout, seen, other_member, SocketsAt::Hub)
}

/// [`findings`], with the sockets where `sockets_at` says they are made: a
/// Hub whose sockets are made only inside pods has no finding `sockets`.
pub fn findings_with(
    layout: &Layout,
    seen: &Seen,
    other_member: Option<&str>,
    sockets_at: SocketsAt,
) -> Vec<Finding> {
    let mut out = Vec::new();
    let Some(data) = &seen.data else {
        out.push(Finding::warned(
            checks::MOUNT_OPTIONS,
            format!(
                "the system's mount table names no mount for {}: its options were not looked at",
                layout.data_dir().display()
            ),
        ));
        return out;
    };
    for text in data.refusals() {
        out.push(Finding::refused(checks::MOUNT_OPTIONS, text));
    }
    for text in data.warnings() {
        out.push(Finding::warned(checks::MOUNT_OPTIONS, text));
    }
    // Sockets on the shared file system: refused only where that file
    // system is a network one (C117(2)), and where the Hub's own backends
    // make them.
    if sockets_at == SocketsAt::Hub
        && let Some(sockets) = &seen.sockets
        && sockets.is_network()
        && (sockets.point == data.point || seen.same_device)
    {
        out.push(Finding::refused(
            checks::SOCKETS,
            format!(
                "the instances' sockets would be in {}, which is on the data directory's file \
                 system ({}): a socket is of one machine and cannot be on a network file \
                 system. Keep the runtime directory on the node's own machine",
                layout.run_dir().display(),
                sockets.described()
            ),
        ));
    }
    // The runtime directory on a shared data directory (C116(3),
    // C117(3)).
    let lock_dir = layout.lock_dir();
    if lock_dir.starts_with(layout.data_dir()) {
        let why = if data.is_network() {
            Some(format!("which is on {}", data.described()))
        } else {
            other_member.map(|name| format!("which the node `{name}` uses too"))
        };
        if let Some(why) = why {
            out.push(Finding::refused(
                checks::RUNTIME_DIR,
                format!(
                    "the runtime directory {} is inside the data directory, {why}: the \
                     runtime directory is on the shared directory. Nodes that share the data \
                     directory would share the lock `member.lock` in it. Set `node.runtime_dir` \
                     to a directory on this node's own machine",
                    lock_dir.display()
                ),
            ));
        }
    }
    out
}

/// The finding "root is root" that the stand-in layer of the tests
/// gives: it refuses a change of owner as a storage that squashes root
/// does (C117(9)). No change of owner is tried for it.
pub fn layer_trial(layer: &Layer) -> Option<Finding> {
    layer.refuses_chown().then(|| {
        Finding::refused(
            checks::ROOT_IS_ROOT,
            "a change of owner was refused: root on this node is not root on the data \
             directory. A storage that squashes root cannot be used; export the directory to \
             the nodes alone, without root squashing",
        )
    })
}

/// The socket of the helper, where a backend that works with it is
/// configured.
pub fn helper_socket(config: &openseat_types::config::HubConfig) -> Option<std::path::PathBuf> {
    openseat_exec::kinds::helper_socket(
        config.backends.iter().map(|backend| backend.kind),
        &config.isolation.prefix(),
    )
}

/// What the trial "root is root" came to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Trial {
    /// The helper did every step.
    Passed,
    /// A step failed: the node is refused.
    Failed(Finding),
    /// The trial was not made, and why. It refuses nothing.
    NotTried(String),
}

/// A name for the helper's directory of one trial.
fn scratch_name() -> String {
    let at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_nanos());
    let mut name = format!("{:x}x{at:x}", std::process::id());
    name.truncate(32);
    name
}

/// What the helper's answer to the trial means.
fn trial_of(answer: Result<(), openseat_exec::systemd::helper_client::HelperError>) -> Trial {
    use openseat_exec::systemd::helper_client::HelperError;
    use openseat_types::helper_protocol::HelperErrorCode;
    match answer {
        Ok(()) => Trial::Passed,
        // A step of the trial did not do what root does: only this
        // refuses the node (C128(5)).
        Err(HelperError::Refused {
            code: HelperErrorCode::Refused,
            message,
        }) => Trial::Failed(Finding::refused(checks::ROOT_IS_ROOT, message)),
        Err(
            e @ HelperError::Refused {
                code: HelperErrorCode::Busy,
                ..
            },
        ) => Trial::NotTried(format!(
            "openseat-helper was busy each of the {TRIAL_TRIES} times it was asked ({e}); the \
             trial is made at the next start"
        )),
        // A fault of the helper or of the node itself, not an answer
        // of the data directory.
        Err(e @ HelperError::Refused { .. }) => Trial::NotTried(format!(
            "openseat-helper could not make the trial ({e}); the trial is made at the next start"
        )),
        Err(HelperError::OlderHelper(why)) => Trial::NotTried(format!(
            "openseat-helper is of an earlier release and does not know the trial ({why}). \
             Upgrade the helper together with the Hub, and restart it"
        )),
        Err(e) => Trial::NotTried(e.to_string()),
    }
}

/// The trial "root is root, and the helper can do its work" (C68): the
/// helper, as root, makes a directory under the data directory, gives it
/// to a space's user and to an id without an account, writes inside,
/// takes it back, and puts a tree and a file in place. `helper` is the
/// helper's socket; without one, no backend works as root on the data
/// directory, and the trial is left out (C117(8)).
pub async fn root_trial(layer: &Layer, helper: Option<&Path>) -> Trial {
    if let Some(finding) = layer_trial(layer) {
        return Trial::Failed(finding);
    }
    let Some(socket) = helper else {
        return Trial::NotTried(
            "no backend that works with the helper is configured, so nothing here works as \
             root on the data directory"
                .to_owned(),
        );
    };
    let client = openseat_exec::systemd::helper_client::HelperClient::new(socket);
    ask_trial(
        || async { client.probe_shared(&scratch_name()).await },
        TRIAL_PAUSE,
    )
    .await
}

/// How often the helper is asked for the trial while it answers that it
/// is busy, and how long between two times. The helper is busy while the
/// unit that puts the accounts back at boot holds its lock.
const TRIAL_TRIES: u32 = 5;
const TRIAL_PAUSE: Duration = Duration::from_secs(2);

/// Asks for the trial, again while the helper answers that it is busy
/// (C128(5)), and says what the last answer means.
async fn ask_trial<F, Asked>(mut ask: F, pause: Duration) -> Trial
where
    F: FnMut() -> Asked,
    Asked: Future<Output = Result<(), openseat_exec::systemd::helper_client::HelperError>>,
{
    let mut tries = 1;
    loop {
        let answer = ask().await;
        if tries < TRIAL_TRIES && answer.as_ref().is_err_and(|e| e.is_busy()) {
            tries += 1;
            tokio::time::sleep(pause).await;
            continue;
        }
        return trial_of(answer);
    }
}

// ---------------------------------------------------------------------
// The Hub's own SQLite database on a network mount (C76).

/// What the mount of the Hub's SQLite database means.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SqliteMount {
    /// A local file system.
    Good,
    /// A network mount with working locks: a warning at each start, a
    /// failure in `check`.
    Warned(String),
    /// A network mount that keeps locks locally: the Hub refuses to
    /// start.
    Refused(String),
}

/// The decision of C76 for the mount of the database file.
pub fn sqlite_mount(database: &Path, facts: Option<&MountFacts>) -> SqliteMount {
    let Some(facts) = facts.filter(|facts| facts.is_network()) else {
        return SqliteMount::Good;
    };
    let at = facts.described();
    match facts.keeps_locks_locally() {
        Some(option) => SqliteMount::Refused(format!(
            "the Hub's SQLite database {} is on a network file system ({at}) that is mounted \
             with `{option}`: locks are kept on each machine alone, so a second Hub on another \
             machine would open the same file, and the database would be destroyed. Keep the \
             data directory on a local disk, or mount it with working locks, or use PostgreSQL",
            database.display()
        )),
        None => SqliteMount::Warned(format!(
            "the Hub's SQLite database {} is on a network file system ({at}). What keeps a \
             second Hub off the file is a lock, which such a mount may not keep. Also with \
             working locks, a Hub that is cut off from the file server loses its lock without \
             being told, and another Hub can then open the file. Keep the data directory on a \
             local disk, or use PostgreSQL",
            database.display()
        )),
    }
}

/// The start of a Hub on SQLite (C76): refused where the mount of the
/// database keeps locks locally, a warning on every other network mount.
pub fn sqlite_start(database: &Path) -> Result<(), String> {
    match sqlite_mount(database, mounts::of(database).as_ref()) {
        SqliteMount::Good => Ok(()),
        SqliteMount::Warned(text) => {
            tracing::warn!("{text}");
            Ok(())
        }
        SqliteMount::Refused(text) => Err(format!(
            "{text} ({})",
            ErrorCode::StorageDatabaseUnsupported.as_str()
        )),
    }
}

/// What a Hub on SQLite in a pod of a cluster stands on (stage 6, C33
/// (e), C81): whether one pod alone can mount its database file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OnePodAccess {
    /// One pod alone: what keeps it so.
    Good(String),
    /// Another pod could, or it was not shown, and the configuration
    /// accepts the risk: a warning at each start and in `check`.
    Accepted(String),
    /// Another pod could, or it was not shown: the Hub refuses to start.
    Refused(String),
}

/// The risk a Hub pod on SQLite runs without one pod's access.
const SHARED_VOLUME_RISK: &str = "two Hub pods could open one SQLite file: the epoch keeps \
     the agents from a former Hub, not the file, and keeping a second Hub off the file is the \
     operator's";

/// The decision of C33 (e) for the volume of the database file.
pub fn one_pod_rule(
    access: &openseat_exec::remote::succession::StateAccess,
    accept_risk: bool,
) -> OnePodAccess {
    use openseat_exec::remote::succession::StateAccess;
    let why = match access {
        StateAccess::OnePod(what) => return OnePodAccess::Good(what.clone()),
        StateAccess::Shared(what) => what.clone(),
        StateAccess::Unknown(why) => {
            format!("one pod's access to the database is not shown: {why}")
        }
        StateAccess::Unreached(why) => format!(
            "one pod's access to the database is not shown: the cluster's API was not \
             reachable ({why})"
        ),
    };
    if accept_risk {
        OnePodAccess::Accepted(format!(
            "{why}. `kubernetes.accept_shared_volume_risk = true` accepts that {SHARED_VOLUME_RISK}"
        ))
    } else {
        OnePodAccess::Refused(format!(
            "{why}. A Hub pod on SQLite starts only where one pod alone can mount its database \
             (a claim of `ReadWriteOncePod`), or with `kubernetes.accept_shared_volume_risk = \
             true`: {SHARED_VOLUME_RISK} ({})",
            ErrorCode::StorageDatabaseUnsupported.as_str()
        ))
    }
}

/// Where this Hub runs, for the rule of C33 (e).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HubPlace {
    /// On a host, or in a container outside a cluster: no rule.
    NoPod,
    /// The pod the variables of the downward API name.
    Pod(openseat_exec::remote::succession::PodPlace),
    /// In a cluster, but which pod is not known: why.
    Unknown(String),
}

/// Where the Hub runs, from the variables of its pod (`place`) and the
/// mark of a cluster that a pod carries whatever its manifest (`cluster`:
/// the variable or the file that shows it, if any).
pub fn hub_place(
    place: Result<Option<openseat_exec::remote::succession::PodPlace>, String>,
    cluster: Option<String>,
) -> HubPlace {
    use openseat_exec::remote::succession::{
        POD_NAME_VARIABLE, POD_NAMESPACE_VARIABLE, POD_UID_VARIABLE,
    };
    match (place, cluster) {
        (Ok(Some(own)), _) => HubPlace::Pod(own),
        (Ok(None), None) => HubPlace::NoPod,
        (Ok(None), Some(mark)) => HubPlace::Unknown(format!(
            "this Hub runs in a pod of a Kubernetes cluster ({mark} is there), but \
             {POD_NAMESPACE_VARIABLE}, {POD_NAME_VARIABLE} and {POD_UID_VARIABLE} are not set \
             from the downward API, as the chart sets them: its pod and volume are not known"
        )),
        (Err(why), _) => HubPlace::Unknown(why),
    }
}

/// The mark of a cluster on this process: its service's variable, or the
/// token of a service account that the kubelet mounts.
fn cluster_mark() -> Option<String> {
    if std::env::var_os("KUBERNETES_SERVICE_HOST").is_some_and(|v| !v.is_empty()) {
        return Some("KUBERNETES_SERVICE_HOST".to_owned());
    }
    service_account_token()
        .exists()
        .then(|| "the service account's token".to_owned())
}

/// The variable that puts the service account's token elsewhere, for the
/// tests: a test runner that is itself a pod has the token, and the Hubs
/// it starts must not take it for their own. Read only in builds for
/// development and tests (`debug_assertions`, as `cargo test` builds the
/// binary, or the feature `test-hooks`), never in a release build.
pub const TOKEN_VARIABLE: &str = "OPENSEAT_TEST_SERVICE_ACCOUNT_TOKEN";

/// Where the kubelet mounts a service account's token.
fn service_account_token() -> std::path::PathBuf {
    #[cfg(any(feature = "test-hooks", debug_assertions))]
    if let Some(path) = std::env::var_os(TOKEN_VARIABLE) {
        return path.into();
    }
    "/var/run/secrets/kubernetes.io/serviceaccount/token".into()
}

/// The database's path with its directory's symbolic links, `.` and `..`
/// resolved, as the kernel opens it: what the mounts of the pod are
/// matched against. The directory exists by the time a Hub opens it.
pub fn canonical_database(database: &Path) -> Result<std::path::PathBuf, String> {
    let (Some(dir), Some(name)) = (database.parent(), database.file_name()) else {
        return Err(format!("{} names no file", database.display()));
    };
    let dir = dir.canonicalize().map_err(|e| {
        format!(
            "the directory of {} was not resolved: {e}",
            database.display()
        )
    })?;
    Ok(dir.join(name))
}

/// How the database file of this Hub, a pod of a cluster, is kept to its
/// pod: `None` for a Hub that runs in no cluster, and for a Hub outside
/// the cluster of its `kubernetes` entries (`outside`, C89): it is no pod,
/// whatever variables of a pod its environment holds, and C33 (e) and C81
/// do not apply. The cluster's API is asked again after each of `waits`
/// while it does not answer.
pub async fn one_pod_access(
    outside: bool,
    database: &Path,
    waits: &[Duration],
) -> Option<openseat_exec::remote::succession::StateAccess> {
    use openseat_exec::remote::succession::{
        KubeHubPods, PodPlace, StateAccess, state_access_tried,
    };
    if outside {
        return None;
    }
    let own = match hub_place(PodPlace::from_environment(), cluster_mark()) {
        HubPlace::NoPod => return None,
        HubPlace::Pod(own) => own,
        HubPlace::Unknown(why) => return Some(StateAccess::Unknown(why)),
    };
    let database = match canonical_database(database) {
        Ok(path) => path,
        Err(why) => return Some(StateAccess::Unknown(why)),
    };
    let Some(objects) = KubeHubPods::objects_in_cluster() else {
        return Some(StateAccess::Unreached(
            "no address or token of the API in this pod".to_owned(),
        ));
    };
    Some(state_access_tried(objects.as_ref(), &own, &database, waits).await)
}

/// The start of a Hub on SQLite as a pod of a cluster (C33 (e)): refused
/// where another pod could mount the database file, unless the
/// configuration accepts the risk; a warning then. Nothing for a Hub
/// outside the cluster (`outside`, C89).
pub async fn sqlite_pod_start(
    outside: bool,
    database: &Path,
    accept_risk: bool,
) -> Result<(), String> {
    let waits = openseat_exec::remote::succession::STATE_ACCESS_WAITS;
    let Some(access) = one_pod_access(outside, database, &waits).await else {
        return Ok(());
    };
    match one_pod_rule(&access, accept_risk) {
        OnePodAccess::Good(what) => {
            tracing::info!("the database is kept to this pod: {what}");
            Ok(())
        }
        OnePodAccess::Accepted(text) => {
            tracing::warn!("{text}");
            Ok(())
        }
        OnePodAccess::Refused(text) => Err(text),
    }
}

// ---------------------------------------------------------------------
// One Hub's use of the directory.

/// One Hub's use of its data directory: the guarded threads, the state
/// of the directory, and what the node publishes of it.
pub struct Shared {
    kind: DatabaseKind,
    guarded: Guarded,
    layer: Layer,
    layout: Layout,
    warnings: Mutex<Vec<String>>,
    /// Set while a joining node waits to be seen for longer than
    /// [`NOT_SEEN_AFTER`].
    not_seen: AtomicBool,
    /// Whether the node waits for the confirmation of C98.
    unconfirmed: AtomicBool,
    /// One more than the time on [`lease_clock`], in ms, of the last
    /// look that found another active member whose directory answers; 0
    /// before any.
    another_at: AtomicU64,
    was_stuck: AtomicBool,
    /// Whether the last run of the checks before a member is active
    /// failed because the directory did not answer in time, and for no
    /// other reason (C123(2)).
    unanswered: AtomicBool,
    /// The joining members whose file could not be read for a reason
    /// other than "not there", and that was said.
    unreadable: Mutex<std::collections::HashSet<String>>,
    /// How the trial as root is made (C68).
    helper: Mutex<Option<std::path::PathBuf>>,
    sockets_at: Mutex<SocketsAt>,
    tasks: Mutex<Vec<(&'static str, tokio::task::AbortHandle)>>,
}

fn locked<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

impl Shared {
    /// The use of the directories of `layout` by a Hub on a database of
    /// `kind`: a call takes [`CALL_LIMIT`] at most on PostgreSQL, and has
    /// no limit on SQLite (C103).
    pub fn new(kind: DatabaseKind, layout: Layout) -> Arc<Shared> {
        Shared::with_layer(kind, layout, Layer::from_env())
    }

    pub fn with_layer(kind: DatabaseKind, layout: Layout, layer: Layer) -> Arc<Shared> {
        let limit = match kind {
            DatabaseKind::Postgres => Some(CALL_LIMIT),
            DatabaseKind::Sqlite => None,
        };
        let guarded = Guarded::new(limit);
        // The pool of this process: the executor, the deployer and the
        // proxy make their calls on the data directory with it
        // (C117(1)).
        openseat_types::shared::install(guarded.clone());
        Shared::with_pool(kind, layout, layer, guarded)
    }

    /// With a pool of the caller's: for tests.
    pub fn with_pool(
        kind: DatabaseKind,
        layout: Layout,
        layer: Layer,
        guarded: Guarded,
    ) -> Arc<Shared> {
        // Every call of the pool passes the layer, whoever makes it: the
        // executor, the deployer and the proxy use the same pool.
        guarded.set_before({
            let layer = layer.clone();
            move || layer.before_call()
        });
        Arc::new(Shared {
            kind,
            guarded,
            layer,
            layout,
            warnings: Mutex::new(Vec::new()),
            not_seen: AtomicBool::new(false),
            unconfirmed: AtomicBool::new(false),
            another_at: AtomicU64::new(0),
            was_stuck: AtomicBool::new(false),
            unanswered: AtomicBool::new(false),
            unreadable: Mutex::new(std::collections::HashSet::new()),
            helper: Mutex::new(None),
            sockets_at: Mutex::new(SocketsAt::Hub),
            tasks: Mutex::new(Vec::new()),
        })
    }

    /// The guarded threads, for the parts of the Hub that work on the
    /// data directory.
    pub fn guarded(&self) -> &Guarded {
        &self.guarded
    }

    pub fn layout(&self) -> &Layout {
        &self.layout
    }

    pub fn layer(&self) -> &Layer {
        &self.layer
    }

    /// Whether the checks before a member is active failed, the last
    /// time, only because the directory did not answer in time.
    pub fn check_was_unanswered(&self) -> bool {
        self.unanswered.load(Ordering::SeqCst)
    }

    /// Names the socket of the helper, where a backend that works with
    /// it is configured: the trial as root is then made by the helper
    /// (C68). Without it the trial is left out (C117(8)).
    pub fn set_helper(&self, socket: Option<std::path::PathBuf>) {
        *locked(&self.helper) = socket;
    }

    /// Where the backends make the instances' sockets: the check
    /// `sockets` applies only to those the Hub's own backends make.
    pub fn set_sockets_at(&self, at: SocketsAt) {
        *locked(&self.sockets_at) = at;
    }

    /// The socket of the helper, if the trial as root is made.
    pub fn helper(&self) -> Option<std::path::PathBuf> {
        locked(&self.helper).clone()
    }

    /// Whether the data directory answers. Reads memory only.
    pub fn state(&self) -> StorageState {
        self.guarded.state()
    }

    /// Whether the state of the data directory keeps this node from
    /// new work: stuck, on PostgreSQL. Never on SQLite (C117, C128(1)).
    pub fn stops_work(&self) -> bool {
        stops_work(self.kind, self.state())
    }

    /// Makes one call on the data directory in a guarded thread, and
    /// waits for it without holding a thread of the runtime's own
    /// workers. `work` is one small operation. The caller holds no lock
    /// of the Hub's while it calls.
    pub async fn call<T, F>(&self, work: F) -> Result<T, Stuck>
    where
        T: Send + 'static,
        F: FnOnce() -> T + Send + 'static,
    {
        // The answer comes from the guarded threads alone (C123(3)): no
        // thread of the runtime's blocking pool is taken, so work that
        // hangs there cannot keep this call from running or ending.
        self.guarded.answer(work).await
    }

    /// What the node warns about.
    pub fn warnings(&self) -> Vec<String> {
        let mut warnings = locked(&self.warnings).clone();
        if self.not_seen.load(Ordering::SeqCst) {
            warnings.push(not_seen_text());
        }
        if self.unconfirmed.load(Ordering::SeqCst) {
            warnings.push(unconfirmed_text());
        }
        warnings
    }

    /// Adds to what the node warns about.
    pub fn add_warning(&self, warning: String) {
        locked(&self.warnings).push(warning);
    }

    fn set_warnings(&self, warnings: Vec<String>) {
        *locked(&self.warnings) = warnings;
    }

    /// Says whether this node waits to be seen for longer than
    /// [`NOT_SEEN_AFTER`].
    pub fn set_not_seen(&self, not_seen: bool) {
        self.not_seen.store(not_seen, Ordering::SeqCst);
    }

    /// Says whether this node waits for the confirmation of C98.
    pub fn set_unconfirmed(&self, unconfirmed: bool) {
        self.unconfirmed.store(unconfirmed, Ordering::SeqCst);
    }

    /// What the node publishes with its next heartbeat. Reads memory
    /// only: the heartbeat touches nothing on the directory (C74).
    pub fn published(&self) -> Published {
        Published {
            storage: match self.state() {
                StorageState::Answers => PublishedStorage::Answers,
                StorageState::Stuck => PublishedStorage::Stuck,
            },
            warnings: self.warnings(),
            ..Published::default()
        }
    }

    /// Whether a look within the last three heartbeats found another
    /// active member whose directory answers.
    pub fn another_answers(&self) -> bool {
        let at = self.another_at.load(Ordering::SeqCst);
        at != 0
            && lease_clock().saturating_sub(Duration::from_millis(at - 1))
                <= BEAT_EVERY * PUBLISHED_FOR_BEATS
    }

    /// Notes what a look at the members found.
    pub fn note_another(&self, answers: bool) {
        let at = if answers {
            u64::try_from(lease_clock().as_millis())
                .unwrap_or(u64::MAX - 1)
                .saturating_add(1)
        } else {
            0
        };
        self.another_at.store(at, Ordering::SeqCst);
    }

    /// The answer of `/ready` for a member that `serves`. Reads memory
    /// only.
    pub fn readiness(&self, serves: bool) -> Ready {
        readiness(
            serves,
            self.state() == StorageState::Stuck,
            self.another_answers(),
        )
    }

    /// The names of the tasks of this module that run.
    pub fn tasks(&self) -> Vec<&'static str> {
        locked(&self.tasks).iter().map(|(name, _)| *name).collect()
    }

    fn started(&self, name: &'static str, task: tokio::task::AbortHandle) {
        locked(&self.tasks).push((name, task));
    }

    /// Stops the tasks of this module.
    pub fn stop(&self) {
        for (_, task) in locked(&self.tasks).drain(..) {
            task.abort();
        }
    }
}

impl Drop for Shared {
    fn drop(&mut self) {
        self.stop();
    }
}

/// What a second node says while nobody has confirmed (C98).
pub fn unconfirmed_text() -> String {
    format!(
        "this node is the second of the installation and stays `joining`: an administrator has \
         not yet confirmed that its spaces may run on several nodes. Run `openseat admin nodes \
         confirm` on a node that serves, read the spaces it lists, and run it again with `--yes` \
         ({})",
        ErrorCode::NodeUnconfirmed.as_str()
    )
}

/// What a joining node says while no member has seen it.
pub fn not_seen_text() -> String {
    format!(
        "the data directory failed the check `{}`: no active member has read this node's file \
         under `members/` through its own mount. The node stays `joining`. Its data directory \
         is not the directory the other members use (a copy, or another export), or no active \
         member's data directory answers ({})",
        checks::SEEN,
        ErrorCode::NodeFilesystem.as_str()
    )
}

// ---------------------------------------------------------------------
// For a command.

/// One call on the data directory for a command such as `check`, which
/// has no Hub's pool: in a guarded thread of its own, [`CALL_LIMIT`] at
/// most.
pub async fn once<T, F>(work: F) -> Result<T, Stuck>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    let guarded = Guarded::new(Some(CALL_LIMIT));
    let layer = Layer::from_env();
    guarded.set_before(move || layer.before_call());
    guarded.answer(work).await
}

/// The trial "a file can be written and synced" as `check` makes it: a
/// file of its own in `dir`, written, synced and removed.
pub fn write_and_sync_trial(dir: &Path) -> std::io::Result<()> {
    let name = format!(".openseat-check-{}", std::process::id());
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true).mode(0o600);
    let mut file = open_named_with(dir, &name, &options)?;
    let written = file
        .write_all(b"openseat-hub check\n")
        .and_then(|()| file.sync_all());
    let removed = std::fs::remove_file(dir.join(&name));
    written.and(removed)
}

/// The content of the file of the member `id` under `members/`, read as
/// a witness reads it.
pub fn read_member_file(layout: &Layout, id: &str) -> std::io::Result<String> {
    read_small(&layout.members_dir(), id)
}

// ---------------------------------------------------------------------
// The member's file.

/// The content of the file `name` in `dir`, the parent opened first.
fn read_small(dir: &Path, name: &str) -> std::io::Result<String> {
    let file = open_named(dir, name)?;
    let mut text = String::new();
    file.take(FILE_LIMIT).read_to_string(&mut text)?;
    Ok(text)
}

/// The name of the file a node writes to, to find out whether its
/// data directory answers: beside its member's file.
pub fn try_file(id: &str) -> String {
    format!("{id}.try")
}

/// The small try (C74, C123(4)): a few bytes written to the node's own
/// file `members/<id>.try` and synced. A read could be answered by the
/// client from what it remembers while the file server is away; a write
/// that is synced must reach the server. The member's file itself is
/// not touched: a witness compares its content.
pub fn small_write(dir: &Path, id: &str) -> std::io::Result<()> {
    use std::os::unix::fs::FileExt;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(false).mode(0o600);
    let file = open_named_with(dir, &try_file(id), &options)?;
    let at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_millis());
    file.write_all_at(format!("{at:020}\n").as_bytes(), 0)?;
    file.sync_all()
}

fn stuck_as_io<T>(answer: Result<std::io::Result<T>, Stuck>) -> std::io::Result<T> {
    answer.unwrap_or_else(|stuck| Err(stuck.into()))
}

/// Writes `members/<id>` holding `proof`, and syncs it and its
/// directory: each step one guarded call. A file that is there with the
/// same content is left.
async fn write_member_file(shared: &Shared, id: &str, proof: &str) -> std::io::Result<()> {
    let dir = shared.layout.members_dir();
    let made = {
        let dir = dir.clone();
        shared
            .call(
                move || match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
                    Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => Err(e),
                    _ => Ok(()),
                },
            )
            .await
    };
    stuck_as_io(made)?;
    let opened = {
        let (dir, name) = (dir.clone(), id.to_owned());
        shared
            .call(move || {
                let mut options = std::fs::OpenOptions::new();
                options.write(true).create_new(true).mode(0o600);
                open_named_with(&dir, &name, &options)
            })
            .await
    };
    // Closed by a guarded thread, whatever becomes of this task
    // (C123(5)).
    let file = match stuck_as_io(opened) {
        Ok(file) => openseat_types::shared::files::Handle::new(file),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            // A check made again for the same member.
            let (dir, name) = (dir.clone(), id.to_owned());
            let found = stuck_as_io(shared.call(move || read_small(&dir, &name)).await)?;
            return if found.trim_end() == proof {
                Ok(())
            } else {
                Err(std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    "the file exists with other content",
                ))
            };
        }
        Err(e) => return Err(e),
    };
    let content = format!("{proof}\n");
    let written = {
        let file = file.clone();
        shared
            .call(move || (&mut file.file()).write_all(content.as_bytes()))
            .await
    };
    stuck_as_io(written)?;
    stuck_as_io(shared.call(move || file.file().sync_all()).await)?;
    stuck_as_io(
        shared
            .call(move || std::fs::File::open(&dir)?.sync_all())
            .await,
    )
}

/// The checks of the shared directory for a node that is `joining`,
/// before it becomes `active` (§3): the mount's options, the sockets and
/// the runtime directory; the trial as root; the member's file written
/// and synced; the file of the active member that has been one longest
/// read and compared. `store` reads the members. Nothing is checked on
/// SQLite, where the checks are lines in `check` (C117(6)).
///
/// The warnings found are logged, and published from now on.
pub async fn before_active(
    shared: &Shared,
    store: &HubStore,
    me: &NodeId,
    name: &str,
    proof: &str,
) -> Result<(), Refusal> {
    if shared.kind == DatabaseKind::Sqlite {
        return Ok(());
    }
    shared.unanswered.store(false, Ordering::SeqCst);
    let unanswered = |check: &'static str, what: &str| {
        shared.unanswered.store(true, Ordering::SeqCst);
        Finding::refused(
            check,
            format!(
                "{what}: the data directory {} did not answer within {} s",
                shared.layout.data_dir().display(),
                CALL_LIMIT.as_secs()
            ),
        )
        .refusal()
    };
    let rows = store.members().await.map_err(|e| {
        Refusal::new(
            ErrorCode::StorageDatabaseUnavailable,
            format!(
                "the members could not be read for the checks of the data directory: {}",
                openseat_store::repo::composed_cause(&e.to_string())
            ),
        )
    })?;
    let other = rows
        .iter()
        .map(|(member, _)| member)
        .find(|member| !member.state.is_ended() && member.name != name)
        .map(|member| member.name.clone());
    let seen = {
        let layout = shared.layout.clone();
        shared
            .call(move || look(&layout))
            .await
            .map_err(|_| unanswered(checks::MOUNT_OPTIONS, "the directories were not looked at"))?
    };
    let sockets_at = *locked(&shared.sockets_at);
    let mut found = findings_with(&shared.layout, &seen, other.as_deref(), sockets_at);
    let helper = shared.helper();
    match root_trial(&shared.layer, helper.as_deref()).await {
        Trial::Passed => {}
        Trial::Failed(finding) => found.push(finding),
        // Without a helper nothing is to be said at a start. With one,
        // a trial that could not be made is a warning.
        Trial::NotTried(why) if helper.is_some() => found.push(Finding::warned(
            checks::ROOT_IS_ROOT,
            format!("the trial as root on the data directory was not made: {why}"),
        )),
        Trial::NotTried(_) => {}
    }
    if let Some(refused) = found
        .iter()
        .find(|finding| finding.outcome == Outcome::Refused)
    {
        return Err(refused.refusal());
    }
    let warnings: Vec<String> = found.into_iter().map(|finding| finding.text).collect();
    for warning in &warnings {
        tracing::warn!("{warning}");
    }
    shared.set_warnings(warnings);
    // A file can be written and synced: the member's own file.
    write_member_file(shared, me.as_str(), proof)
        .await
        .map_err(|e| {
            if openseat_types::shared::files::is_stuck(&e) {
                shared.unanswered.store(true, Ordering::SeqCst);
            }
            Finding::refused(
                checks::WRITE_AND_SYNC,
                format!(
                    "the file {} could not be written and synced: {e}",
                    shared.layout.members_dir().join(me.as_str()).display()
                ),
            )
            .refusal()
        })?;
    // The file of the active member that has been one longest: the
    // active one with the oldest row (C117(10)). The rows are oldest
    // first.
    let oldest = rows
        .iter()
        .map(|(member, _)| member)
        .find(|member| member.state == MemberState::Active && member.id != *me);
    if let Some(oldest) = oldest {
        let (dir, file) = (shared.layout.members_dir(), oldest.id.as_str().to_owned());
        let read = shared.call(move || read_small(&dir, &file)).await;
        let differs = |what: String| {
            Finding::refused(
                checks::MEMBERS_FILE,
                format!(
                    "{what}. This node's data directory {} is not the directory that the node \
                     `{}` uses: every node must mount the same directory",
                    shared.layout.data_dir().display(),
                    oldest.name
                ),
            )
            .refusal()
        };
        let at = format!("members/{}", oldest.id.as_str());
        match read {
            Ok(Ok(content)) if !oldest.proof.is_empty() && content.trim_end() == oldest.proof => {}
            Ok(Ok(_)) => {
                return Err(differs(format!(
                    "the file {at} of the node `{}` has other content than its row",
                    oldest.name
                )));
            }
            Ok(Err(e)) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(differs(format!(
                    "the file {at} of the node `{}` is not there",
                    oldest.name
                )));
            }
            Ok(Err(e)) => {
                return Err(differs(format!(
                    "the file {at} of the node `{}` could not be read: {e}",
                    oldest.name
                )));
            }
            Err(_) => {
                return Err(unanswered(
                    checks::MEMBERS_FILE,
                    &format!("the file {at} was not read"),
                ));
            }
        }
    }
    Ok(())
}

/// [`before_active`] for a rejoin (C123(2)), for the member `who`: its
/// id, its node's name and the value `proof` of its row. After a cut the
/// directory often answers later than the database. A run of the checks
/// that failed only because the directory did not answer in time is made
/// again, every `again`, until `patience` is over or `stop` says so; any
/// other finding is a refusal at once.
pub async fn before_active_patiently(
    shared: &Shared,
    store: &HubStore,
    who: (&NodeId, &str, &str),
    patience: Duration,
    again: Duration,
    stop: impl Fn() -> bool,
) -> Result<(), Refusal> {
    let began = tokio::time::Instant::now();
    let mut said = false;
    loop {
        let refusal = match before_active(shared, store, who.0, who.1, who.2).await {
            Ok(()) => return Ok(()),
            Err(refusal) => refusal,
        };
        if !shared.check_was_unanswered() || began.elapsed() >= patience || stop() {
            return Err(refusal);
        }
        if !said {
            tracing::warn!(
                node = %who.1,
                "the data directory does not answer yet, so the checks before this node is \
                 active again wait: {}. They are made again every {} s for up to {} s",
                refusal.message,
                again.as_secs(),
                patience.as_secs()
            );
            said = true;
        }
        tokio::time::sleep(again).await;
    }
}

// ---------------------------------------------------------------------
// The witness.

/// The witness of joining nodes (C104).
pub mod witness {
    use super::*;

    /// How often an active member looks for joining rows that nobody has
    /// seen.
    pub const EVERY: Duration = Duration::from_secs(5);

    /// One look: for each `joining` member that nobody has seen, reads
    /// `members/<its id>` through the guarded threads, and records `me`
    /// in the row's `seen_by` when the content is the row's `proof`. How
    /// many were recorded. The store records only while `me` is
    /// `active`.
    pub async fn pass(shared: &Shared, store: &HubStore, me: &NodeId) -> usize {
        // A node whose own directory is stuck reads nothing there: its
        // looks would only take the guarded threads.
        if shared.state() == StorageState::Stuck {
            return 0;
        }
        let Ok(unseen) = store.unseen_members().await else {
            return 0;
        };
        let mut recorded = 0;
        for member in unseen {
            if member.id == *me || member.proof.is_empty() {
                continue;
            }
            let (dir, name) = (shared.layout.members_dir(), member.id.as_str().to_owned());
            let read = shared.call(move || read_small(&dir, &name)).await;
            let equal = matches!(&read, Ok(Ok(content)) if content.trim_end() == member.proof);
            if !equal {
                // "Not there yet" is the usual case. Anything else is
                // said once for each member: the joining node itself can
                // only say that nobody saw it (C123(7)).
                let why = match &read {
                    Ok(Ok(_)) => None,
                    Ok(Err(e)) if e.kind() == std::io::ErrorKind::NotFound => None,
                    Ok(Err(e)) => Some(e.to_string()),
                    Err(stuck) => Some(stuck.to_string()),
                };
                match why {
                    Some(why)
                        if locked(&shared.unreadable).insert(member.id.as_str().to_owned()) =>
                    {
                        tracing::warn!(
                            member = %member.id,
                            "the file members/{} of the joining node `{}` could not be read \
                             here: {why}. Until it can be read, this node does not record that \
                             it saw the joining node. Every node must run the Hub as the same \
                             user, and mount the same directory",
                            member.id.as_str(),
                            member.name
                        );
                    }
                    _ => tracing::debug!(
                        member = %member.id,
                        "the file of a joining member is not there or not equal yet: {read:?}"
                    ),
                }
                continue;
            }
            match store.witness_member(&member.id, me).await {
                Ok(true) => {
                    tracing::info!(
                        "this node saw the file of the joining node `{}` (member {})",
                        member.name,
                        member.id
                    );
                    recorded += 1;
                }
                Ok(false) => {}
                Err(e) => tracing::debug!("a joining member's witness was not recorded: {e}"),
            }
        }
        recorded
    }

    /// Starts the witness of `membership`: every [`EVERY`], outside the
    /// heartbeat, while the member is `active`. Not on SQLite, where no
    /// second node joins.
    pub fn start(membership: &Arc<Membership>) {
        let shared = membership.shared();
        if shared.kind == DatabaseKind::Sqlite {
            return;
        }
        let weak = Arc::downgrade(membership);
        let task = tokio::spawn(async move {
            loop {
                tokio::time::sleep(EVERY).await;
                let Some(membership) = weak.upgrade() else {
                    return;
                };
                if membership.is_lost() {
                    return;
                }
                if membership.is_active() {
                    let shared = membership.shared();
                    pass(&shared, &membership.following(), &membership.id()).await;
                }
            }
        });
        shared.started("witness", task.abort_handle());
    }
}

/// See [`Shared::stops_work`].
pub fn stops_work(kind: DatabaseKind, state: StorageState) -> bool {
    kind != DatabaseKind::Sqlite && state == StorageState::Stuck
}

// ---------------------------------------------------------------------
// The logs that this node writes, synced for readers on other nodes.

/// How often the logs of builds and runs are looked for.
const WRITTEN_LOOK: Duration = Duration::from_secs(5);

/// A log of a build or a run counts as open while it was written within
/// this time.
const WRITTEN_WITHIN: Duration = Duration::from_secs(30);

/// The most names of a directory that one look reads (C128(6)). A
/// directory with more is read over several looks.
const LOOK_NAMES: usize = 4096;

/// Whether the logs of this node are synced each second (C128(6)): only
/// for a reader on another node. That is where the data directory is on
/// a network file system, or another member exists. A one-node
/// installation on a local disk has no such reader.
pub fn syncs_logs(network: bool, another_member: bool) -> bool {
    network || another_member
}

/// Starts the syncing of the logs that this node writes (C72): each
/// second, every open log is synced, so that a node that reads it finds
/// the lines. Not on SQLite, where one node reads its own files, and not
/// while [`syncs_logs`] says that nobody reads from another node.
///
/// `instances` gives the logs of the instances of this node, from
/// memory. The logs of builds and runs are those in `written` that were
/// written in the last [`WRITTEN_WITHIN`]: nothing in memory names the
/// builds and runs of this node in one place, and a sync of a file that
/// another node writes sends nothing. They are looked for every
/// [`WRITTEN_LOOK`], in one guarded call for each directory that reads
/// [`LOOK_NAMES`] names at most, never while the look before has not
/// returned ([`Looking`]), and not while the data directory does not
/// answer.
pub fn start_log_syncer(
    membership: &Arc<Membership>,
    instances: impl Fn() -> Vec<std::path::PathBuf> + Send + 'static,
    written: Vec<std::path::PathBuf>,
) {
    let shared = membership.shared();
    if shared.kind == DatabaseKind::Sqlite || shared.tasks().contains(&"log syncer") {
        return;
    }
    let weak = Arc::downgrade(membership);
    let (tx, rx) = tokio::sync::watch::channel(Vec::new());
    let task = tokio::spawn(async move {
        // The syncer ends with this task: it is stopped when dropped.
        let _syncer = openseat_exec::logs::Syncer::start(rx);
        let looking: Vec<Looking> = written.into_iter().map(Looking::new).collect();
        let mut lately: Vec<Vec<std::path::PathBuf>> = vec![Vec::new(); looking.len()];
        let mut looked: Option<std::time::Instant> = None;
        // Whether the directory is a network one: asked once. Not known
        // counts as a network one.
        let mut network: Option<bool> = None;
        let mut another = true;
        let mut syncing: Option<bool> = None;
        let mut tick = tokio::time::interval(openseat_exec::logs::SYNC_EVERY);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            let Some(membership) = weak.upgrade() else {
                return;
            };
            if membership.is_lost() {
                return;
            }
            let shared = membership.shared();
            let stuck = shared.state() == StorageState::Stuck;
            let due = looked.is_none_or(|at| at.elapsed() >= WRITTEN_LOOK);
            if due {
                // Another member that is not ended: asked as often as
                // the logs are looked for. Not known leaves it as it was.
                let (store, own) = (membership.following(), membership.id());
                if let Ok(rows) = store.members().await {
                    another = rows
                        .iter()
                        .any(|(row, _)| row.id != own && row.ended_at.is_none());
                }
            }
            drop(membership);
            if network.is_none() && !stuck {
                let data = shared.layout.data_dir().to_owned();
                network = shared
                    .guarded
                    .answer(move || mounts::of(&data).is_none_or(|facts| facts.is_network()))
                    .await
                    .ok();
            }
            let syncs = syncs_logs(network.unwrap_or(true), another);
            if syncing != Some(syncs) {
                // Said when it changes, not at each round.
                syncing = Some(syncs);
                if syncs {
                    tracing::info!(
                        "this node syncs its open logs each second, for readers on other nodes"
                    );
                } else {
                    tracing::info!(
                        "this node does not sync its open logs: no other member is there, and \
                         the data directory is on a local file system"
                    );
                }
            }
            if !syncs {
                if due {
                    looked = Some(std::time::Instant::now());
                }
                tx.send_if_modified(|now| {
                    let changed = !now.is_empty();
                    now.clear();
                    changed
                });
                continue;
            }
            if !stuck && due {
                looked = Some(std::time::Instant::now());
                for (looking, lately) in looking.iter().zip(&mut lately) {
                    // A look that was not made leaves what is known.
                    if let Some(found) = looking.look(&shared.guarded, WRITTEN_WITHIN).await {
                        *lately = found;
                    }
                }
            }
            let mut open = instances();
            open.extend(lately.iter().flatten().cloned());
            open.sort();
            open.dedup();
            // Only a changed list is sent.
            tx.send_if_modified(|now| {
                let changed = *now != open;
                if changed {
                    *now = open;
                }
                changed
            });
        }
    });
    shared.started("log syncer", task.abort_handle());
}

/// The look for the logs of one directory that were written lately
/// (C128(6)). One look is one guarded call that reads [`LOOK_NAMES`]
/// names at most; a directory with more names is read on over the next
/// looks, and what a whole pass found stays known until the next pass
/// has ended. No look is begun while the one before has not returned:
/// a look that the directory does not answer in time goes on in its
/// thread, and a second one beside it would take one more thread at
/// each try.
struct Looking {
    dir: std::path::PathBuf,
    pass: Arc<Mutex<Pass>>,
    /// Set while a look is in a guarded thread or waits for one.
    busy: Arc<AtomicBool>,
    names: usize,
}

#[derive(Default)]
struct Pass {
    /// Where the pass under way is in the directory.
    rest: Option<std::fs::ReadDir>,
    /// What the pass under way has found.
    found: Vec<std::path::PathBuf>,
    /// What the last whole pass found.
    last: Vec<std::path::PathBuf>,
}

/// Says that a look has returned, also when it is dropped unrun.
struct Looked(Arc<AtomicBool>);

impl Drop for Looked {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

impl Looking {
    fn new(dir: std::path::PathBuf) -> Looking {
        Looking {
            dir,
            pass: Arc::new(Mutex::new(Pass::default())),
            busy: Arc::new(AtomicBool::new(false)),
            names: LOOK_NAMES,
        }
    }

    /// One look. The files whose name ends in `.log` and that were
    /// written within `within`, as far as known. `None` when the look
    /// was not made: the one before has not returned, or the directory
    /// did not answer. A directory that is not there has none.
    async fn look(&self, guarded: &Guarded, within: Duration) -> Option<Vec<std::path::PathBuf>> {
        if self.busy.swap(true, Ordering::SeqCst) {
            return None;
        }
        let looked = Looked(Arc::clone(&self.busy));
        let (dir, pass, names) = (self.dir.clone(), Arc::clone(&self.pass), self.names);
        guarded
            .answer(move || {
                let _looked = looked;
                let mut pass = locked(&pass);
                let now = std::time::SystemTime::now();
                if pass.rest.is_none() {
                    pass.found.clear();
                    pass.rest = std::fs::read_dir(&dir).ok();
                }
                let mut read = 0;
                let mut ended = true;
                while let Some(rest) = pass.rest.as_mut() {
                    if read == names {
                        ended = false;
                        break;
                    }
                    let Some(entry) = rest.next() else {
                        break;
                    };
                    read += 1;
                    let Ok(entry) = entry else {
                        continue;
                    };
                    let path = entry.path();
                    if path.extension().is_none_or(|e| e != "log") {
                        continue;
                    }
                    let Ok(written) = entry.metadata().and_then(|meta| meta.modified()) else {
                        continue;
                    };
                    // A time in the future is a clock that differs:
                    // written now.
                    if now.duration_since(written).is_ok_and(|age| age > within) {
                        continue;
                    }
                    pass.found.push(path);
                }
                if ended {
                    pass.rest = None;
                    pass.last = std::mem::take(&mut pass.found);
                }
                let mut known = pass.last.clone();
                known.extend(pass.found.iter().cloned());
                known.sort();
                known.dedup();
                known
            })
            .await
            .ok()
    }
}

// ---------------------------------------------------------------------
// The state "stuck".

/// Starts the task that watches the data directory of `membership`'s
/// node (C74, C103). Each second it reads the state from memory; it
/// starts a small write when one is due, never while the one before has
/// not returned; on entering the state "stuck" it says so and records
/// the event `node.storage_stuck`; and while stuck it reads, every
/// heartbeat's time, what the other members publish, for `/ready`. Not on SQLite.
pub fn start_tasks(membership: &Arc<Membership>) {
    let shared = membership.shared();
    if shared.kind == DatabaseKind::Sqlite || shared.tasks().contains(&"storage") {
        return;
    }
    let weak = Arc::downgrade(membership);
    let task = tokio::spawn(async move {
        let mut probing = Probing::new();
        let mut looked: Option<std::time::Instant> = None;
        let mut stuck_at: Option<std::time::Instant> = None;
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            let Some(membership) = weak.upgrade() else {
                return;
            };
            if membership.is_lost() {
                return;
            }
            let shared = membership.shared();
            let state = shared.state();
            let stuck = state == StorageState::Stuck;
            if stuck != shared.was_stuck.swap(stuck, Ordering::SeqCst) {
                // What was read of the others before counts no more.
                stuck_at = stuck.then(std::time::Instant::now);
                shared.note_another(false);
                if stuck {
                    tracing::error!(
                        node = %membership.name(),
                        "the data directory {} has not answered for {} s: this node takes no \
                         new instance, run or build, and tries a small write every {} s. While \
                         another node's directory answers, this node answers 404 on \
                         /.openseat-hub/ready",
                        shared.layout.data_dir().display(),
                        STUCK_AFTER.as_secs(),
                        PROBE_EVERY.as_secs()
                    );
                    let store = membership.following();
                    let (id, name) = (membership.id(), membership.name().to_owned());
                    let recorded = tokio::time::timeout(
                        CALL_LIMIT,
                        crate::membership::record_node_event(
                            &store,
                            "node.storage_stuck",
                            id.as_str(),
                            &name,
                        ),
                    )
                    .await;
                    if !matches!(recorded, Ok(Ok(()))) {
                        tracing::debug!("the event `node.storage_stuck` was not recorded");
                    }
                } else {
                    tracing::info!(
                        node = %membership.name(),
                        "the data directory answers again: this node takes work again"
                    );
                }
            }
            if let Some(attempt) = probing.due(std::time::Instant::now(), state) {
                let shared = Arc::clone(&shared);
                let (dir, name) = (
                    shared.layout.members_dir(),
                    membership.id().as_str().to_owned(),
                );
                // Not waited for here: the try takes up to its limit.
                tokio::spawn(async move {
                    let _answer = shared
                        .call(move || {
                            // Dropped when the try has returned.
                            let _attempt = attempt;
                            small_write(&dir, &name).is_ok()
                        })
                        .await;
                });
            }
            let Some(stuck_at) = stuck_at else {
                continue;
            };
            if looked.is_none_or(|at| at.elapsed() >= BEAT_EVERY) {
                looked = Some(std::time::Instant::now());
                let store = membership.following();
                let me = membership.id();
                let read = tokio::time::timeout(CALL_LIMIT, async {
                    let rows = store.members().await?;
                    let now = store.database_now().await?;
                    let since = counts_since(now, stuck_at.elapsed());
                    Ok::<_, openseat_store::repo::StoreError>(another_answers(
                        &rows, &me, now, since,
                    ))
                })
                .await;
                // A look that failed changes nothing: the last one that
                // found a member counts for three heartbeats.
                if let Ok(Ok(answers)) = read {
                    shared.note_another(answers);
                }
            }
        }
    });
    shared.started("storage", task.abort_handle());
}

#[cfg(test)]
mod tests {
    use super::*;
    use openseat_store::model::{HostMark, Release};
    use openseat_types::id::SpaceId;
    use std::collections::BTreeMap;

    /// [C33 (e)] A Hub in a cluster without the variables of its pod is
    /// not passed over: its volume is not known.
    #[test]
    fn a_hub_in_a_cluster_without_its_pods_variables_is_not_known() {
        use openseat_exec::remote::succession::PodPlace;
        let place = PodPlace {
            namespace: "hub".into(),
            name: "openseat-0".into(),
            uid: "u1".into(),
        };
        // No pod, no cluster: a Hub on a host.
        assert_eq!(hub_place(Ok(None), None), HubPlace::NoPod);
        // The variables: the pod they name.
        assert_eq!(
            hub_place(
                Ok(Some(place.clone())),
                Some("KUBERNETES_SERVICE_HOST".into())
            ),
            HubPlace::Pod(place)
        );
        // A cluster's marks without the variables: a manifest outside the
        // chart. Not known, and named.
        for mark in ["KUBERNETES_SERVICE_HOST", "the service account's token"] {
            let HubPlace::Unknown(why) = hub_place(Ok(None), Some(mark.into())) else {
                panic!("{mark}: a Hub in a cluster is not passed over");
            };
            assert!(
                why.contains(mark) && why.contains("OPENSEAT_POD_UID"),
                "{why}"
            );
        }
        // Variables set in part.
        assert!(matches!(
            hub_place(Err("OPENSEAT_POD_UID not set".into()), None),
            HubPlace::Unknown(_)
        ));
    }

    /// [C33 (e)] The database's path is judged as the kernel resolves it:
    /// a symbolic link or `..` of its directory is resolved first.
    #[test]
    fn the_database_is_judged_by_its_canonical_path() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().canonicalize().unwrap().join("state");
        std::fs::create_dir(&real).unwrap();
        std::os::unix::fs::symlink(&real, dir.path().join("link")).unwrap();
        let want = real.join("hub.db");
        assert_eq!(
            canonical_database(&dir.path().join("link/hub.db")).unwrap(),
            want
        );
        assert_eq!(
            canonical_database(&dir.path().join("state/../state/hub.db")).unwrap(),
            want
        );
        assert_eq!(
            canonical_database(&dir.path().join("state/./hub.db")).unwrap(),
            want
        );
        // A directory that is not there is not judged.
        assert!(canonical_database(&dir.path().join("none/hub.db")).is_err());
    }

    /// [C33 (e), C81] A Hub pod on SQLite starts on a volume one pod
    /// alone can mount; on any other, or one not shown, only with the
    /// risk accepted, and the risk is named either way.
    #[test]
    fn a_hub_pod_on_sqlite_needs_one_pod_access_or_the_risk_accepted() {
        use openseat_exec::remote::succession::StateAccess;
        let one = StateAccess::OnePod("on a claim of `ReadWriteOncePod`".into());
        for accept in [false, true] {
            assert!(
                matches!(one_pod_rule(&one, accept), OnePodAccess::Good(text) if text.contains("ReadWriteOncePod")),
            );
        }
        for access in [
            StateAccess::Shared("the claim `hub/state` of access `ReadWriteOnce`".into()),
            StateAccess::Unknown("the claim `hub/state` was not read".into()),
            StateAccess::Unreached("the claim `hub/state` was not read: timed out".into()),
        ] {
            let OnePodAccess::Refused(text) = one_pod_rule(&access, false) else {
                panic!("{access:?} is refused without the flag");
            };
            assert!(text.contains("hub/state"), "{text}");
            assert!(
                text.contains("kubernetes.accept_shared_volume_risk = true"),
                "{text}"
            );
            assert!(text.contains("two Hub pods"), "{text}");
            assert!(text.contains("storage.database_unsupported"), "{text}");
            if matches!(access, StateAccess::Unreached(_)) {
                assert!(
                    text.contains("the cluster's API was not reachable"),
                    "{text}"
                );
            }
            let OnePodAccess::Accepted(text) = one_pod_rule(&access, true) else {
                panic!("{access:?} is accepted with the flag");
            };
            assert!(text.contains("hub/state"), "{text}");
            assert!(text.contains("two Hub pods"), "{text}");
        }
    }

    /// [C144 L8] A part of the published value that does not parse is left
    /// out; the others are kept.
    /// The log line of a second node that waits for the confirmation is
    /// one sentence with single spaces, as the cluster run read it.
    #[test]
    fn the_unconfirmed_text_has_single_spaces() {
        let text = unconfirmed_text();
        assert!(!text.contains("  "), "{text}");
        assert!(
            text.contains("an administrator has not yet confirmed"),
            "{text}"
        );
    }

    #[test]
    fn a_part_that_does_not_parse_does_not_take_the_others_with_it() {
        let space = openseat_types::id::SpaceId::new();
        let version = openseat_types::id::VersionId::new();
        let text = serde_json::json!({
            "storage": "answers",
            "can_start": true,
            "warnings": ["w"],
            "unavailable": "not a list",
            "spaces": [
                {"space": space, "versions": [[version, 2]], "free_slots": 3},
                {"space": 7, "future": true},
            ],
        })
        .to_string();
        let read = Published::read(Some(&text));
        assert_eq!(read.storage, PublishedStorage::Answers);
        assert!(read.can_start);
        assert_eq!(read.warnings, vec!["w".to_owned()]);
        assert!(read.unavailable.is_empty());
        assert_eq!(read.spaces.len(), 1);
        assert_eq!(read.spaces[0].free_slots, 3);
        assert_eq!(Published::read(Some("[1]")), Published::default());
        assert_eq!(Published::read(None), Published::default());
    }

    fn member(name: &str, state: MemberState, proof: &str) -> Member {
        Member {
            id: NodeId::new(),
            name: name.to_owned(),
            release: Release {
                text: "1".into(),
                serial: 1,
            },
            platform: "test".into(),
            fingerprints: BTreeMap::new(),
            host: HostMark {
                boot_id: "b".into(),
                lock_dev: 1,
                lock_ino: 1,
                pid: 1,
                process_started: 1,
            },
            proof: proof.to_owned(),
            seen_by: None,
            state,
            created_at: 0,
            ended_at: None,
            ended_why: None,
            last_beat_at: None,
            cleaned_at: None,
            drain_deadline: None,
            drained_at: None,
        }
    }

    fn beat(of: &Member, at: Millis, published: Option<&str>) -> Option<Beat> {
        Some(Beat {
            node_id: of.id.clone(),
            beat_at: at,
            published: published.map(str::to_owned),
        })
    }

    const ANSWERS: &str = r#"{"storage":"answers"}"#;
    const STUCK: &str = r#"{"storage":"stuck"}"#;

    /// C103: `200`, `404` or `503` for each combination.
    #[test]
    fn readiness_has_three_answers() {
        // (serves, stuck, another answers)
        assert_eq!(readiness(true, false, false), Ready::Yes);
        assert_eq!(readiness(true, false, true), Ready::Yes);
        // This node stuck, another member's directory answers.
        assert_eq!(readiness(true, true, true), Ready::KeepOnly);
        // Stuck for every node: each stays ready.
        assert_eq!(readiness(true, true, false), Ready::Yes);
        // Not an active member: 503 whatever the directory does.
        for stuck in [false, true] {
            for another in [false, true] {
                assert_eq!(readiness(false, stuck, another), Ready::No);
            }
        }
    }

    #[test]
    fn another_member_answers_only_when_active_fresh_and_answering() {
        let me = member("n0", MemberState::Active, "p");
        let other = member("n1", MemberState::Active, "q");
        let now = 1_000_000;
        let rows = |state: MemberState, at: Millis, published: Option<&str>| {
            let mut other = other.clone();
            other.state = state;
            let beat_of_other = beat(&other, at, published);
            vec![
                (me.clone(), beat(&me, now, Some(ANSWERS))),
                (other, beat_of_other),
            ]
        };
        let answers = |rows: &[(Member, Option<Beat>)]| another_answers(rows, &me.id, now, 0);
        assert!(answers(&rows(
            MemberState::Active,
            now - 1_000,
            Some(ANSWERS)
        )));
        // Three heartbeats old still counts; older is ignored.
        assert!(answers(&rows(
            MemberState::Active,
            now - 15_000,
            Some(ANSWERS)
        )));
        assert!(!answers(&rows(
            MemberState::Active,
            now - 15_001,
            Some(ANSWERS)
        )));
        // Stuck too: the storage is down for every node.
        assert!(!answers(&rows(MemberState::Active, now, Some(STUCK))));
        // Nothing published, or something this release cannot read.
        assert!(!answers(&rows(MemberState::Active, now, None)));
        assert!(!answers(&rows(MemberState::Active, now, Some("not json"))));
        assert!(!answers(&rows(
            MemberState::Active,
            now,
            Some(r#"{"storage":"new"}"#)
        )));
        // Not active.
        for state in [
            MemberState::Joining,
            MemberState::Draining,
            MemberState::Gone,
            MemberState::Left,
        ] {
            assert!(!answers(&rows(state, now, Some(ANSWERS))), "{state:?}");
        }
        // This node's own value is not another's.
        assert!(!answers(&[(me.clone(), beat(&me, now, Some(ANSWERS)))]));
        // No heartbeat row.
        assert!(!answers(&[(other.clone(), None)]));
        // A heartbeat written before the time that counts: the other
        // member may not have found the same outage yet.
        let written = rows(MemberState::Active, now - 3_000, Some(ANSWERS));
        assert!(another_answers(&written, &me.id, now, now - 3_000));
        assert!(!another_answers(&written, &me.id, now, now - 2_999));
        // Stuck for 4 s: a heartbeat counts from 6 s after now on. Stuck
        // for 60 s: from 50 s ago on.
        assert_eq!(counts_since(100_000, Duration::from_secs(4)), 106_000);
        assert_eq!(counts_since(100_000, Duration::from_secs(60)), 50_000);
    }

    #[test]
    fn what_is_published_is_read_with_fields_it_does_not_know() {
        let published = Published {
            storage: PublishedStorage::Stuck,
            warnings: vec!["slow".into()],
            ..Published::default()
        };
        assert_eq!(
            published.text(),
            r#"{"storage":"stuck","warnings":["slow"],"can_start":false}"#
        );
        assert_eq!(Published::read(Some(&published.text())), published);
        // What the deployer of another node reads of it.
        for unseen in [false, true] {
            let published = Published {
                unseen,
                ..Published::default()
            };
            let text = published.text();
            assert_eq!(Published::read(Some(&text)), published);
            let mut beat = openseat_store::model::Beat {
                node_id: NodeId("n".into()),
                beat_at: 1,
                published: Some(text),
            };
            assert_eq!(beat.may_run_unseen(), unseen);
            beat.published = None;
            assert!(!beat.may_run_unseen());
        }
        // Fields of a later release are ignored; absent ones are default.
        let later = r#"{"storage":"answers","later_field":1,"can_start":true}"#;
        assert_eq!(
            Published::read(Some(later)),
            Published {
                storage: PublishedStorage::Answers,
                can_start: true,
                ..Published::default()
            }
        );
        assert_eq!(Published::read(Some("{}")), Published::default());
        assert_eq!(Published::read(None).storage, PublishedStorage::Unknown);
        assert_eq!(
            Published::read(Some(r#"{"storage":"later-state"}"#)).storage,
            PublishedStorage::Unknown
        );
    }

    #[test]
    fn a_published_value_of_more_than_256_kb_leaves_its_spaces_out() {
        let space = SpaceId::new();
        let version = VersionId::new();
        let spaces = |n: usize| {
            (0..n)
                .map(|_| SpacePublished {
                    space,
                    versions: vec![(version, 1)],
                    free_slots: 0,
                })
                .collect::<Vec<_>>()
        };
        let big = Published {
            spaces: spaces(8_000),
            can_start: true,
            unavailable: vec![version],
            ..Published::default()
        };
        assert!(serde_json::to_string(&big).unwrap().len() > PUBLISHED_MAX_BYTES);
        let text = big.text();
        assert!(text.len() <= PUBLISHED_MAX_BYTES, "{} bytes", text.len());
        let read = Published::read(Some(&text));
        assert!(read.spaces.is_empty());
        assert!(read.can_start);
        assert_eq!(read.unavailable, vec![version]);
        // A value that fits is kept whole.
        let small = Published {
            spaces: spaces(2),
            ..Published::default()
        };
        assert_eq!(Published::read(Some(&small.text())), small);
    }

    fn nfs(point: &str, options: &str) -> MountFacts {
        let table = format!("1 1 0:1 / {point} rw - nfs4 server:/x {options}\n");
        mounts::of_in(table.as_bytes(), Path::new(point)).unwrap()
    }

    fn local(point: &str) -> MountFacts {
        let table = format!("1 1 0:1 / {point} rw - ext4 /dev/x rw\n");
        mounts::of_in(table.as_bytes(), Path::new(point)).unwrap()
    }

    fn names(found: &[Finding], outcome: Outcome) -> Vec<&'static str> {
        found
            .iter()
            .filter(|finding| finding.outcome == outcome)
            .map(|finding| finding.check)
            .collect()
    }

    #[test]
    fn the_mounts_options_are_refused_or_warned_about() {
        let layout = Layout::new("/srv/data", "/run/openseat");
        let seen = |options: &str| Seen {
            data: Some(nfs("/srv/data", options)),
            sockets: Some(local("/run")),
            same_device: false,
        };
        let good = findings(&layout, &seen("rw,vers=4.2,hard,local_lock=none"), None);
        assert!(good.is_empty(), "{good:?}");
        for options in [
            "rw,vers=4.2,soft",
            "rw,vers=3,hard,nolock",
            "rw,vers=3,hard,local_lock=all",
            "ro,vers=4.2,hard",
        ] {
            let found = findings(&layout, &seen(options), None);
            assert_eq!(
                names(&found, Outcome::Refused),
                [checks::MOUNT_OPTIONS],
                "{options}: {found:?}"
            );
        }
        let found = findings(&layout, &seen("rw,vers=4.2,hard,actimeo=0"), None);
        assert!(names(&found, Outcome::Refused).is_empty(), "{found:?}");
        assert_eq!(names(&found, Outcome::Warned), [checks::MOUNT_OPTIONS]);
        assert!(found[0].text.contains("actimeo=0"));
        // No mount found: said, and nothing is refused.
        let found = findings(&layout, &Seen::default(), None);
        assert_eq!(names(&found, Outcome::Warned), [checks::MOUNT_OPTIONS]);
        assert!(names(&found, Outcome::Refused).is_empty());
    }

    /// C117(2): refused only where the file system is a network one.
    #[test]
    fn sockets_on_the_shared_file_system_are_refused_on_a_network_one() {
        let layout = Layout::new("/srv/data", "/srv/data/run").with_lock_dir("/run/own");
        // The sockets in the data directory, on NFS.
        let on_nfs = Seen {
            data: Some(nfs("/srv/data", "rw,hard")),
            sockets: Some(nfs("/srv/data", "rw,hard")),
            same_device: true,
        };
        let found = findings(&layout, &on_nfs, None);
        assert_eq!(
            names(&found, Outcome::Refused),
            [checks::SOCKETS],
            "{found:?}"
        );
        // The same file system mounted at a second place.
        let bound = Seen {
            sockets: Some(nfs("/srv/other", "rw,hard")),
            ..on_nfs.clone()
        };
        assert_eq!(
            names(&findings(&layout, &bound, None), Outcome::Refused),
            [checks::SOCKETS]
        );
        // On a local disk: several nodes on one host share it.
        let on_disk = Seen {
            data: Some(local("/srv/data")),
            sockets: Some(local("/srv/data")),
            same_device: true,
        };
        assert!(findings(&layout, &on_disk, Some("n1")).is_empty());
        // A local file system mounted inside the shared directory.
        let inside = Seen {
            data: Some(nfs("/srv/data", "rw,hard")),
            sockets: Some(local("/srv/data/run")),
            same_device: false,
        };
        assert!(findings(&layout, &inside, None).is_empty());
    }

    /// The cluster run of 6.3-A: a Hub whose backends make the instances'
    /// sockets only inside pods (the kind `kubernetes`: an application's
    /// socket is in its pod's shared directory, made and used in that
    /// pod) is not refused for them on a network file system, as the
    /// chart's Hub on PostgreSQL was.
    #[test]
    fn sockets_made_only_inside_pods_are_not_refused_on_a_network_file_system() {
        let layout = Layout::new("/srv/data", "/srv/data/run").with_lock_dir("/run/own");
        let on_nfs = Seen {
            data: Some(nfs("/srv/data", "rw,hard")),
            sockets: Some(nfs("/srv/data", "rw,hard")),
            same_device: true,
        };
        let found = findings_with(&layout, &on_nfs, None, SocketsAt::Pods);
        assert!(found.is_empty(), "{found:?}");
        assert_eq!(
            names(
                &findings_with(&layout, &on_nfs, None, SocketsAt::Hub),
                Outcome::Refused
            ),
            [checks::SOCKETS]
        );
        // The other checks still hold for such a Hub.
        let inside = Layout::new("/srv/data", "/srv/data/run");
        assert_eq!(
            names(
                &findings_with(&inside, &on_nfs, None, SocketsAt::Pods),
                Outcome::Refused
            ),
            [checks::RUNTIME_DIR]
        );
    }

    /// C116(3), C117(3): the lock's directory inside a data directory
    /// that is shared.
    #[test]
    fn a_runtime_directory_inside_a_shared_data_directory_is_refused() {
        let inside = Layout::new("/srv/data", "/srv/data/run");
        let on_disk = Seen {
            data: Some(local("/srv")),
            sockets: Some(local("/srv")),
            same_device: true,
        };
        // One node on a local disk: as before.
        assert!(findings(&inside, &on_disk, None).is_empty());
        // A member of another name that is not ended.
        let found = findings(&inside, &on_disk, Some("n1"));
        assert_eq!(names(&found, Outcome::Refused), [checks::RUNTIME_DIR]);
        assert!(found[0].text.contains("node.runtime_dir"), "{found:?}");
        assert!(
            found[0]
                .text
                .contains("the runtime directory is on the shared directory")
        );
        assert!(found[0].text.contains("`n1`"));
        assert!(found[0].refusal().text().ends_with("(node.filesystem)"));
        // A network mount, also with no other member.
        let on_nfs = Seen {
            data: Some(nfs("/srv/data", "rw,hard")),
            sockets: Some(local("/srv/data/run")),
            same_device: false,
        };
        let found = findings(&inside, &on_nfs, None);
        assert_eq!(names(&found, Outcome::Refused), [checks::RUNTIME_DIR]);
        // With `node.runtime_dir` on the node's own machine: accepted.
        let own = inside.clone().with_lock_dir("/run/openseat-n0");
        assert!(findings(&own, &on_nfs, Some("n1")).is_empty());
        assert!(findings(&own, &on_disk, Some("n1")).is_empty());
    }

    /// C76: the decision for the Hub's own SQLite database.
    #[test]
    fn a_sqlite_database_on_a_network_mount_is_warned_about_or_refused() {
        let database = Path::new("/srv/data/hub.db");
        assert_eq!(sqlite_mount(database, None), SqliteMount::Good);
        assert_eq!(
            sqlite_mount(database, Some(&local("/srv/data"))),
            SqliteMount::Good
        );
        // Local locks: refused.
        for options in ["rw,vers=3,nolock", "rw,vers=3,local_lock=flock"] {
            let SqliteMount::Refused(text) =
                sqlite_mount(database, Some(&nfs("/srv/data", options)))
            else {
                panic!("{options} is refused");
            };
            assert!(text.contains("/srv/data/hub.db"), "{text}");
        }
        // Working locks: a warning, which also says what a cut does.
        let SqliteMount::Warned(text) = sqlite_mount(
            database,
            Some(&nfs("/srv/data", "rw,vers=4.2,local_lock=none")),
        ) else {
            panic!("a network mount with locks is warned about");
        };
        assert!(text.contains("loses its lock without being told"), "{text}");
    }

    /// C76 at a start: a Hub on SQLite whose database is on a mount shown
    /// with `nolock` is refused before the database is opened; on a
    /// network mount with locks it starts.
    #[tokio::test]
    async fn a_hub_on_sqlite_is_refused_on_a_mount_with_local_locks() {
        let dir = tempfile::tempdir().unwrap();
        let real = std::fs::canonicalize(dir.path()).unwrap();
        let config_at = |data: &str| {
            let text = format!(
                "[server]\nhub_host = \"localhost\"\nlisten = \"127.0.0.1:8080\"\n\
                 data_dir = \"{0}/{data}\"\nkeys_dir = \"{0}/keys\"\n\
                 allow_insecure_cookies = true\n\
                 [content]\nmode = \"subdomain\"\ndomain = \"apps.test\"\n\
                 [[interpreters.python]]\nversion = \"3.1\"\npath = \"/nonexistent/python3\"\n\
                 [[backends]]\nname = \"testing\"\nkind = \"process\"\ndefault = true\n",
                real.display()
            );
            openseat_types::config::HubConfig::parse(&text).unwrap()
        };
        let line = |data: &str, options: &str| {
            format!(
                "1 1 0:1 / {}/{data} rw - nfs server:/x {options}",
                real.display()
            )
        };
        mounts::give(&line("nolock", "rw,vers=3,hard,nolock,local_lock=all"));
        mounts::give(&line("locks", "rw,vers=3,hard,local_lock=none"));
        // Refused, and no database is made or opened.
        let config = config_at("nolock");
        let layout = crate::config::layout(&config);
        crate::startup::ensure_layout_for(&layout, false).unwrap();
        let refused = match crate::database::open(&config, &layout, "a test", Duration::ZERO).await
        {
            Ok(_) => panic!("a Hub on a mount with `nolock` is refused"),
            Err(why) => why,
        };
        assert!(refused.contains("`nolock`"), "{refused}");
        assert!(
            refused.ends_with("(storage.database_unsupported)"),
            "{refused}"
        );
        assert!(!layout.database().exists(), "no database was made");
        // With locks: it starts (and warns).
        let config = config_at("locks");
        let layout = crate::config::layout(&config);
        crate::startup::ensure_layout_for(&layout, true).unwrap();
        assert!(matches!(
            sqlite_mount(&layout.database(), mounts::of(&layout.database()).as_ref()),
            SqliteMount::Warned(_)
        ));
        let opened = crate::database::open(&config, &layout, "a test", Duration::ZERO)
            .await
            .expect("a Hub on a network mount with locks starts");
        // On SQLite: no witness, no task of the data directory, and no
        // member's file (C117(6)).
        let member = opened.holding.member().expect("a Hub is a member");
        start_tasks(member);
        assert!(member.shared().tasks().is_empty());
        assert_eq!(member.shared().guarded().limit(), None);
        assert!(!layout.members_dir().exists());
        opened.finish().await;
    }

    /// [C128(6)] One look reads a bounded number of names, a directory
    /// with more is read over several looks, and what a whole pass found
    /// stays known while the next pass is under way.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_look_for_logs_reads_a_bounded_number_of_names() {
        let dir = tempfile::tempdir().unwrap();
        for n in 0..25 {
            std::fs::write(dir.path().join(format!("{n:02}.log")), b"x").unwrap();
        }
        std::fs::write(dir.path().join("other.txt"), b"x").unwrap();
        let guarded = pool(2000, 30_000);
        let mut looking = Looking::new(dir.path().to_owned());
        looking.names = 10;
        let within = Duration::from_secs(30);
        let first = looking.look(&guarded, within).await.unwrap();
        assert!(first.len() <= 10, "{}", first.len());
        let second = looking.look(&guarded, within).await.unwrap();
        assert!(second.len() <= 20 && second.len() >= first.len());
        let third = looking.look(&guarded, within).await.unwrap();
        assert_eq!(third.len(), 25, "the pass has ended: every log is known");
        assert!(third.iter().all(|path| path.extension().unwrap() == "log"));
        // The next pass begins; what the last one found stays known.
        std::fs::write(dir.path().join("new.log"), b"x").unwrap();
        let fourth = looking.look(&guarded, within).await.unwrap();
        assert!(fourth.len() >= 25, "{}", fourth.len());
        let _ = looking.look(&guarded, within).await.unwrap();
        let sixth = looking.look(&guarded, within).await.unwrap();
        assert_eq!(sixth.len(), 26);
        // A log that was not written lately is not one.
        assert_eq!(
            Looking::new(dir.path().to_owned())
                .look(&guarded, Duration::ZERO)
                .await
                .unwrap()
                .len(),
            0
        );
        // A directory that is not there has none.
        let none = Looking::new(dir.path().join("none"));
        assert_eq!(none.look(&guarded, within).await, Some(Vec::new()));
    }

    /// [C128(6)] No look is begun while the one before has not returned.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_look_for_logs_does_not_overlap_itself() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.log"), b"x").unwrap();
        let guarded = pool(100, 30_000);
        let still = Arc::new(AtomicBool::new(true));
        let begun = Arc::new(AtomicU64::new(0));
        let (held, counted) = (Arc::clone(&still), Arc::clone(&begun));
        guarded.set_before(move || {
            counted.fetch_add(1, Ordering::SeqCst);
            while held.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        let looking = Looking::new(dir.path().to_owned());
        let within = Duration::from_secs(30);
        assert_eq!(looking.look(&guarded, within).await, None, "not answered");
        for _ in 0..5 {
            assert_eq!(looking.look(&guarded, within).await, None);
        }
        assert_eq!(begun.load(Ordering::SeqCst), 1, "one look, in one thread");
        assert_eq!(guarded.stuck_threads(), 1);
        still.store(false, Ordering::SeqCst);
        let began = std::time::Instant::now();
        loop {
            if let Some(found) = looking.look(&guarded, within).await {
                assert_eq!(found.len(), 1);
                break;
            }
            assert!(began.elapsed() < Duration::from_secs(5));
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// [C128(6)] The logs are synced for a reader on another node: not
    /// on a one-node installation whose directory is a local one.
    #[test]
    fn logs_are_synced_only_where_another_node_can_read_them() {
        assert!(!syncs_logs(false, false));
        assert!(syncs_logs(true, false));
        assert!(syncs_logs(false, true));
        let source = include_str!("shared.rs");
        let from = source.find("pub fn start_log_syncer(").unwrap();
        let body = &source[from..];
        let body = &body[..body.find("\n}\n").unwrap()];
        assert!(body.contains("let syncs = syncs_logs(network.unwrap_or(true), another);"));
        assert!(body.contains("if !syncs {"));
        assert!(
            body.contains("looking.look(&shared.guarded"),
            "the bounded look"
        );
    }

    fn pool(limit_ms: u64, stuck_after_ms: u64) -> Guarded {
        Guarded::tuned(
            Some(Duration::from_millis(limit_ms)),
            openseat_types::shared::Tuning {
                threads: 4,
                long: 2,
                stuck_after: Duration::from_millis(stuck_after_ms),
                idle_for: Duration::from_secs(30),
            },
        )
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn what_is_published_follows_the_state_and_reads_memory() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path(), dir.path().join("run"));
        let shared =
            Shared::with_pool(DatabaseKind::Postgres, layout, Layer::none(), pool(50, 200));
        assert_eq!(shared.published().storage, PublishedStorage::Answers);
        assert_eq!(shared.readiness(true), Ready::Yes);
        let (release, held) = std::sync::mpsc::channel::<()>();
        assert!(shared.call(move || held.recv().is_ok()).await.is_err());
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(shared.state(), StorageState::Stuck);
        assert_eq!(shared.published().storage, PublishedStorage::Stuck);
        // Stuck, and nothing known of another member: ready.
        assert_eq!(shared.readiness(true), Ready::Yes);
        shared.note_another(true);
        assert_eq!(shared.readiness(true), Ready::KeepOnly);
        assert_eq!(shared.readiness(false), Ready::No);
        shared.note_another(false);
        assert_eq!(shared.readiness(true), Ready::Yes);
        // It answers again.
        drop(release);
        assert_eq!(shared.call(|| 1).await, Ok(1));
        assert_eq!(shared.published().storage, PublishedStorage::Answers);
        shared.note_another(true);
        assert_eq!(shared.readiness(true), Ready::Yes);
        // The warnings are published, with the one of a node not seen.
        shared.set_warnings(vec!["slow".into()]);
        shared.set_not_seen(true);
        let warnings = shared.published().warnings;
        assert_eq!(warnings.len(), 2);
        assert!(warnings[1].contains("not seen by another member"));
        assert!(warnings[1].ends_with("(node.filesystem)"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_members_file_is_written_once_and_read_back() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path(), dir.path().join("run"));
        let shared = Shared::with_layer(DatabaseKind::Postgres, layout.clone(), Layer::none());
        write_member_file(&shared, "member-a", "proof-a")
            .await
            .unwrap();
        let at = layout.members_dir().join("member-a");
        assert_eq!(std::fs::read_to_string(&at).unwrap(), "proof-a\n");
        let mode = std::fs::metadata(&at).unwrap().mode() & 0o777;
        assert_eq!(mode, 0o600);
        // Again with the same value: left. With another: refused.
        write_member_file(&shared, "member-a", "proof-a")
            .await
            .unwrap();
        let refused = write_member_file(&shared, "member-a", "proof-b").await;
        assert_eq!(
            refused.unwrap_err().kind(),
            std::io::ErrorKind::AlreadyExists
        );
        assert_eq!(std::fs::read_to_string(&at).unwrap(), "proof-a\n");
        assert_eq!(
            read_small(&layout.members_dir(), "member-a").unwrap(),
            "proof-a\n"
        );
    }

    /// C123(1): a start that is unseen ends after a minute where it would
    /// have been seen, and only there.
    #[test]
    fn a_start_that_is_unseen_ends_only_where_it_would_have_been_seen() {
        let (short, long) = (Duration::from_secs(59), UNSEEN_LIMIT);
        assert!(unseen_ends(long, false, true));
        assert!(unseen_ends(Duration::from_secs(3000), false, true));
        // Not yet a minute; nobody who would have seen it; a rejoin.
        assert!(!unseen_ends(short, false, true));
        assert!(!unseen_ends(long, false, false));
        assert!(!unseen_ends(long, true, true));
        assert!(UNSEEN_LIMIT > NOT_SEEN_AFTER);
    }

    /// C123(4): the small try is a write to a file of the node's own and
    /// a sync, and leaves the member's file as it is.
    #[test]
    fn the_small_try_writes_and_syncs_a_file_of_the_nodes_own() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("member-a"), "proof-a\n").unwrap();
        small_write(dir.path(), "member-a").unwrap();
        let at = dir.path().join(try_file("member-a"));
        let first = std::fs::read_to_string(&at).unwrap();
        assert_eq!(first.len(), 21, "{first:?}");
        assert_eq!(std::fs::metadata(&at).unwrap().mode() & 0o777, 0o600);
        std::thread::sleep(Duration::from_millis(5));
        small_write(dir.path(), "member-a").unwrap();
        let second = std::fs::read_to_string(&at).unwrap();
        assert_eq!(second.len(), 21, "written in place, not appended");
        assert_ne!(first, second);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("member-a")).unwrap(),
            "proof-a\n"
        );
        // A directory that is not there is an error, not a wait.
        assert!(small_write(&dir.path().join("none"), "member-a").is_err());
    }

    /// C123(2): at a rejoin, checks that failed only because the
    /// directory did not answer are made again until it does; a real
    /// finding refuses at once; and the wait has its bound.
    #[cfg(feature = "test-hooks")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_rejoin_waits_for_a_directory_that_does_not_answer_yet() {
        let dir = tempfile::tempdir().unwrap();
        let control = dir.path().join("layer");
        let layout = Layout::new(dir.path().join("data"), dir.path().join("run"));
        std::fs::create_dir_all(layout.data_dir()).unwrap();
        let store: HubStore =
            openseat_store::sqlite::SqliteStore::open(&dir.path().join("hub.db"), 0)
                .await
                .unwrap()
                .into();
        let on = || {
            Shared::with_pool(
                DatabaseKind::Postgres,
                layout.clone(),
                Layer::at(&control),
                pool(100, 60_000),
            )
        };
        let me = NodeId::new();
        let who = (&me, "n0", "proof-a");
        let again = Duration::from_millis(100);

        // One run of the checks: refused, and only for the wait.
        std::fs::write(&control, "stand_still\n").unwrap();
        let shared = on();
        let refused = before_active(&shared, &store, &me, "n0", "proof-a")
            .await
            .unwrap_err();
        assert_eq!(refused.code, ErrorCode::NodeFilesystem);
        assert!(refused.message.contains("did not answer"), "{refused:?}");
        assert!(shared.check_was_unanswered());

        // The directory answers after a while: the rejoin goes on.
        let shared = on();
        let release = {
            let control = control.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(700)).await;
                std::fs::write(&control, "").unwrap();
            })
        };
        let began = std::time::Instant::now();
        before_active_patiently(&shared, &store, who, Duration::from_secs(30), again, || {
            false
        })
        .await
        .expect("the checks pass once the directory answers");
        assert!(began.elapsed() >= Duration::from_millis(600));
        assert!(!shared.check_was_unanswered());
        release.await.unwrap();
        assert_eq!(
            std::fs::read_to_string(layout.members_dir().join(me.as_str())).unwrap(),
            "proof-a\n"
        );

        // It never answers: refused when the patience is over, or when
        // the Hub leaves.
        std::fs::write(&control, "stand_still\n").unwrap();
        let shared = on();
        let began = std::time::Instant::now();
        let refused = before_active_patiently(
            &shared,
            &store,
            who,
            Duration::from_millis(800),
            again,
            || false,
        )
        .await
        .unwrap_err();
        assert!(began.elapsed() >= Duration::from_millis(800));
        assert!(refused.message.contains("did not answer"), "{refused:?}");
        let shared = on();
        let began = std::time::Instant::now();
        before_active_patiently(&shared, &store, who, Duration::from_secs(30), again, || {
            true
        })
        .await
        .unwrap_err();
        assert!(began.elapsed() < Duration::from_secs(5));

        // A real finding is no wait: the file holds another value.
        std::fs::write(&control, "").unwrap();
        let shared = on();
        let began = std::time::Instant::now();
        let refused = before_active_patiently(
            &shared,
            &store,
            (&me, "n0", "another-proof"),
            Duration::from_secs(30),
            again,
            || false,
        )
        .await
        .unwrap_err();
        assert!(began.elapsed() < Duration::from_secs(5), "{refused:?}");
        assert!(!shared.check_was_unanswered());
        assert!(refused.message.contains("write and sync"), "{refused:?}");
    }

    /// C123(3): a guarded call needs no thread of the runtime's blocking
    /// pool. Here that pool has one thread, and it is taken.
    #[test]
    fn a_guarded_call_is_answered_while_the_runtimes_blocking_threads_are_taken() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path(), dir.path().join("run"));
        runtime.block_on(async {
            let shared = Shared::with_pool(
                DatabaseKind::Postgres,
                layout,
                Layer::none(),
                pool(200, 60_000),
            );
            let (release, held) = std::sync::mpsc::channel::<()>();
            let (entered_tx, entered) = tokio::sync::oneshot::channel::<()>();
            let taken = tokio::task::spawn_blocking(move || {
                let _ = entered_tx.send(());
                let _ = held.recv();
            });
            entered.await.unwrap();
            let answer = tokio::time::timeout(Duration::from_secs(10), shared.call(|| 7)).await;
            assert_eq!(answer, Ok(Ok(7)), "the call waited for a blocking thread");
            // A call that does not return is given up at its limit, too.
            let (free, stuck) = std::sync::mpsc::channel::<()>();
            let given_up = tokio::time::timeout(
                Duration::from_secs(10),
                shared.call(move || stuck.recv().is_ok()),
            )
            .await;
            assert_eq!(given_up, Ok(Err(Stuck { at_once: false })));
            drop(free);
            drop(release);
            taken.await.unwrap();
        });
    }

    /// A Hub on PostgreSQL in a directory of its own, as a start opens
    /// it; `None` where no server is given.
    #[cfg(feature = "postgres")]
    async fn hub_on_postgres(test: &str, dir: &Path) -> Option<(crate::database::Opened, Layout)> {
        let server = openseat_store::testing_postgres::server_or_skip(test)?;
        let db = server.fresh().await;
        let text = format!(
            "[server]\nhub_host = \"localhost\"\nlisten = \"127.0.0.1:8080\"\n\
             data_dir = \"{0}/data\"\nkeys_dir = \"{0}/keys\"\nallow_insecure_cookies = true\n\
             [node]\nname = \"n0\"\n\
             [content]\nmode = \"subdomain\"\ndomain = \"apps.test\"\n\
             [[interpreters.python]]\nversion = \"3.1\"\npath = \"/nonexistent/python3\"\n\
             [[backends]]\nname = \"testing\"\nkind = \"process\"\ndefault = true\n{1}",
            dir.display(),
            db.database_table(&dir.join("pg-password")),
        );
        let config = openseat_types::config::HubConfig::parse(&text).unwrap();
        let layout = crate::config::layout(&config);
        crate::startup::ensure_layout_for(&layout, false).unwrap();
        let opened = crate::database::open(&config, &layout, "a test", crate::database::START_WAIT)
            .await
            .expect("the Hub joins and becomes active");
        Some((opened, layout))
    }

    /// A member of another node, `joining`, made through the store as a
    /// second Hub's join makes it.
    #[cfg(feature = "postgres")]
    async fn joining(store: &HubStore, name: &str, proof: &str) -> Member {
        use openseat_store::model::{JoinRule, Joined, NewMember};
        let new = NewMember {
            id: NodeId::new(),
            name: name.to_owned(),
            release: Release {
                text: openseat_types::VERSION.to_owned(),
                serial: openseat_types::release::serial(),
            },
            platform: "test".into(),
            fingerprints: BTreeMap::new(),
            host: HostMark {
                boot_id: "another-host".into(),
                lock_dev: 1,
                lock_ino: 2,
                pid: 3,
                process_started: 4,
            },
            proof: proof.to_owned(),
        };
        let rule = JoinRule {
            node_timeout: Duration::from_secs(30),
            succeeds: None,
        };
        match store.join_member(&new, &rule).await.unwrap() {
            Joined::Member(member) => *member,
            Joined::Refused(why) => panic!("the member was refused: {why:?}"),
        }
    }

    /// C104, against a real store: an active member records itself for a
    /// joining member only when the file under `members/` holds the
    /// row's `proof`; a member that is not active records nothing; and
    /// the joining member becomes `active` only with that record.
    #[cfg(feature = "postgres")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_witness_records_a_file_equal_to_the_proof_and_nothing_else() {
        use openseat_store::model::MemberActivated;
        let dir = tempfile::tempdir().unwrap();
        let Some((opened, layout)) = hub_on_postgres(
            "the_witness_records_a_file_equal_to_the_proof_and_nothing_else",
            dir.path(),
        )
        .await
        else {
            return;
        };
        let member = opened.holding.member().expect("a Hub is a member");
        let (shared, store, me) = (member.shared(), member.following(), member.id());
        // The Hub wrote its own file when it joined: its row's `proof`.
        let mine = store.member(&me).await.unwrap().unwrap();
        assert!(!mine.proof.is_empty());
        assert_eq!(
            read_member_file(&layout, me.as_str()).unwrap(),
            format!("{}\n", mine.proof)
        );
        // The witness and nothing more runs before the start's tasks.
        assert_eq!(shared.tasks(), ["witness"]);
        assert_eq!(shared.guarded().limit(), Some(CALL_LIMIT));

        // The second member waits for the installation's confirmation
        // first (C98); confirmed, it waits only for a witness.
        store
            .confirm_several_nodes(openseat_types::id::UserId::new())
            .await
            .unwrap();
        let other = joining(&store, "n1", "the-proof-of-n1").await;
        let seen_by = |id: NodeId| {
            let store = store.clone();
            async move { store.member(&id).await.unwrap().unwrap().seen_by }
        };
        // Another member is active and has not seen it: not active.
        assert_eq!(
            store.activate_member(&other.id).await.unwrap(),
            MemberActivated::NotSeen
        );
        // No file: nothing is recorded.
        assert_eq!(witness::pass(&shared, &store, &me).await, 0);
        assert_eq!(seen_by(other.id.clone()).await, None);
        // A file with other content, as a copy of another directory or a
        // file of an earlier start would have: nothing is recorded.
        let at = layout.members_dir().join(other.id.as_str());
        std::fs::write(&at, "another-proof\n").unwrap();
        assert_eq!(witness::pass(&shared, &store, &me).await, 0);
        assert_eq!(seen_by(other.id.clone()).await, None);
        assert_eq!(
            store.activate_member(&other.id).await.unwrap(),
            MemberActivated::NotSeen
        );
        // The file holds the row's proof, but the one that looks is not
        // an active member: nothing is recorded.
        std::fs::write(&at, "the-proof-of-n1\n").unwrap();
        let third = joining(&store, "n2", "the-proof-of-n2").await;
        assert_eq!(witness::pass(&shared, &store, &third.id).await, 0);
        assert_eq!(seen_by(other.id.clone()).await, None);
        // An active member looks: recorded, once.
        assert_eq!(witness::pass(&shared, &store, &me).await, 1);
        assert_eq!(seen_by(other.id.clone()).await, Some(me.clone()));
        assert_eq!(seen_by(third.id.clone()).await, None);
        assert_eq!(witness::pass(&shared, &store, &me).await, 0);
        // Seen: it becomes active. The one not seen does not.
        assert_eq!(
            store.activate_member(&other.id).await.unwrap(),
            MemberActivated::Yes
        );
        assert_eq!(
            store.activate_member(&third.id).await.unwrap(),
            MemberActivated::NotSeen
        );
        opened.finish().await;
    }

    /// The checks before a node is active, against a real store (§3,
    /// C68, C116(3)): the file of the oldest active member must be in
    /// this node's directory with the content of its row, and the
    /// runtime directory must not be inside a shared data directory.
    #[cfg(feature = "postgres")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_joining_node_reads_the_oldest_members_file_in_its_own_directory() {
        let dir = tempfile::tempdir().unwrap();
        let Some((opened, layout)) = hub_on_postgres(
            "a_joining_node_reads_the_oldest_members_file_in_its_own_directory",
            dir.path(),
        )
        .await
        else {
            return;
        };
        let member = opened.holding.member().expect("a Hub is a member");
        let (store, first) = (member.following(), member.id());
        let other = joining(&store, "n1", "the-proof-of-n1").await;
        let check = |layout: Layout| {
            let (store, other) = (store.clone(), other.clone());
            async move {
                let shared = Shared::with_layer(DatabaseKind::Postgres, layout, Layer::none());
                before_active(&shared, &store, &other.id, "n1", &other.proof)
                    .await
                    .map_err(|refusal| refusal.text())
            }
        };
        // Another directory, with a runtime directory of the node's own:
        // the first member's file is not there.
        let copy = dir.path().join("copy");
        std::fs::create_dir_all(&copy).unwrap();
        let elsewhere = Layout::new(&copy, copy.join("run")).with_lock_dir(dir.path().join("own"));
        let refused = check(elsewhere.clone()).await.unwrap_err();
        assert!(refused.contains("the check `member's file`"), "{refused}");
        assert!(refused.contains("is not there"), "{refused}");
        assert!(refused.contains("the node `n0`"), "{refused}");
        assert!(refused.ends_with("(node.filesystem)"), "{refused}");
        // The node wrote its own file before it read the other's.
        assert_eq!(
            read_member_file(&elsewhere, other.id.as_str()).unwrap(),
            "the-proof-of-n1\n"
        );
        // A file of that name with other content.
        let theirs = elsewhere.members_dir().join(first.as_str());
        std::fs::write(&theirs, "not the proof\n").unwrap();
        let refused = check(elsewhere.clone()).await.unwrap_err();
        assert!(
            refused.contains("has other content than its row"),
            "{refused}"
        );
        // A copy made after the first member joined holds its file: this
        // half passes, and the witness decides (C104).
        std::fs::copy(layout.members_dir().join(first.as_str()), &theirs).unwrap();
        check(elsewhere.clone())
            .await
            .expect("the copy passes the first half");
        // The real directory, the runtime directory inside it, and a
        // member of another name that is not ended: refused (C117(3)).
        let refused = check(layout.clone()).await.unwrap_err();
        assert!(
            refused.contains("the check `runtime directory`"),
            "{refused}"
        );
        assert!(refused.contains("node.runtime_dir"), "{refused}");
        assert!(refused.ends_with("(node.filesystem)"), "{refused}");
        // With a runtime directory of its own: accepted.
        check(layout.clone().with_lock_dir(dir.path().join("own")))
            .await
            .expect("the real directory passes");
        opened.finish().await;
    }

    /// The stand-in of a storage that squashes root (C68, C117(9)).
    #[cfg(feature = "test-hooks")]
    #[test]
    fn the_stand_in_s_word_becomes_the_finding_root_is_root() {
        // No change of owner is tried here: the layer's word alone
        // gives the finding. The helper's own trial is tested with the
        // helper, as root.
        let dir = tempfile::tempdir().unwrap();
        let control = dir.path().join("layer");
        let layer = Layer::at(&control);
        assert_eq!(layer_trial(&layer), None, "no control file: no layer");
        std::fs::write(&control, "refuse_chown\n").unwrap();
        let finding = layer_trial(&layer).expect("the trial fails");
        assert_eq!(finding.check, checks::ROOT_IS_ROOT);
        assert_eq!(finding.outcome, Outcome::Refused);
        assert!(
            finding
                .refusal()
                .text()
                .contains("the check `root is root`")
        );
        assert!(layer.refuses_chown() && !layer.lacks_noreplace());
        std::fs::write(&control, "no_noreplace\n").unwrap();
        assert!(!layer.refuses_chown() && layer.lacks_noreplace());
        assert_eq!(layer_trial(&Layer::none()), None);
    }

    /// The word `data_dir_as=` names the path of the likeness; without
    /// the layer, or without the word, there is none.
    #[cfg(feature = "test-hooks")]
    #[test]
    fn the_stand_in_may_name_the_path_the_likeness_uses() {
        let dir = tempfile::tempdir().unwrap();
        let control = dir.path().join("layer");
        let layer = Layer::at(&control);
        assert_eq!(layer.data_dir_as(), None);
        std::fs::write(&control, "refuse_chown\ndata_dir_as=/srv/data\n").unwrap();
        assert_eq!(layer.data_dir_as(), Some("/srv/data".into()));
        assert_eq!(Layer::none().data_dir_as(), None);
    }

    /// A build without the feature has no layer: no word is read.
    #[cfg(not(feature = "test-hooks"))]
    #[test]
    fn a_build_without_the_feature_ignores_the_path_word() {
        assert_eq!(Layer::from_env().data_dir_as(), None);
    }

    /// What the helper answers to the trial, and what a node makes of
    /// it: a failed step refuses the node, and a trial that could not
    /// be made refuses nothing.
    #[tokio::test]
    async fn the_helper_s_answer_to_the_trial_is_passed_failed_or_not_tried() {
        use openseat_exec::systemd::helper_client::HelperError;
        use openseat_types::helper_protocol::HelperErrorCode;
        assert_eq!(trial_of(Ok(())), Trial::Passed);
        let failed = trial_of(Err(HelperError::Refused {
            code: HelperErrorCode::Refused,
            message: "the helper could not give a directory to a space's user".into(),
        }));
        let Trial::Failed(finding) = failed else {
            panic!("{failed:?}");
        };
        assert_eq!(
            (finding.check, finding.outcome),
            (checks::ROOT_IS_ROOT, Outcome::Refused)
        );
        let refusal = finding.refusal();
        assert_eq!(refusal.code, ErrorCode::NodeFilesystem);
        assert!(refusal.message.contains("space's user"), "{refusal:?}");
        // [C128(5)] Only a step of the trial refuses the node. A fault
        // of the helper itself, and a helper that is busy, do not.
        for code in [HelperErrorCode::Failed, HelperErrorCode::Busy] {
            let own = trial_of(Err(HelperError::Refused {
                code,
                message: "every id of the range is in use".into(),
            }));
            let Trial::NotTried(why) = own else {
                panic!("{own:?}");
            };
            assert!(why.contains("every id of the range is in use"), "{why}");
        }
        // A busy helper is asked again, a few times.
        let busy = || HelperError::Refused {
            code: HelperErrorCode::Busy,
            message: "the accounts are locked".into(),
        };
        let asked = std::sync::atomic::AtomicU32::new(0);
        let pause = Duration::from_millis(1);
        let then_free = ask_trial(
            || {
                let n = asked.fetch_add(1, Ordering::SeqCst);
                let busy = busy();
                async move { if n < 2 { Err(busy) } else { Ok(()) } }
            },
            pause,
        )
        .await;
        assert_eq!(then_free, Trial::Passed);
        assert_eq!(asked.load(Ordering::SeqCst), 3);
        asked.store(0, Ordering::SeqCst);
        let always = ask_trial(
            || {
                asked.fetch_add(1, Ordering::SeqCst);
                let busy = busy();
                async move { Err(busy) }
            },
            pause,
        )
        .await;
        assert!(matches!(always, Trial::NotTried(_)), "{always:?}");
        assert_eq!(asked.load(Ordering::SeqCst), TRIAL_TRIES);
        // A step that failed is not asked again.
        asked.store(0, Ordering::SeqCst);
        let step = ask_trial(
            || {
                asked.fetch_add(1, Ordering::SeqCst);
                async {
                    Err(HelperError::Refused {
                        code: HelperErrorCode::Refused,
                        message: "root squashing".into(),
                    })
                }
            },
            pause,
        )
        .await;
        assert!(matches!(step, Trial::Failed(_)), "{step:?}");
        assert_eq!(asked.load(Ordering::SeqCst), 1);
        let older = trial_of(Err(HelperError::OlderHelper("version 4".into())));
        let Trial::NotTried(why) = older else {
            panic!("{older:?}");
        };
        assert!(
            why.contains("Upgrade the helper together with the Hub"),
            "{why}"
        );
        assert!(matches!(
            trial_of(Err(HelperError::Unavailable("no socket".into()))),
            Trial::NotTried(_)
        ));
        // Without a helper the trial is left out; no socket is asked.
        assert!(matches!(
            root_trial(&Layer::none(), None).await,
            Trial::NotTried(_)
        ));
        // A helper that is not there: not tried, and said.
        let dir = tempfile::tempdir().unwrap();
        let none = root_trial(&Layer::none(), Some(&dir.path().join("no.sock"))).await;
        assert!(matches!(none, Trial::NotTried(_)), "{none:?}");
        let name = scratch_name();
        assert!(
            openseat_types::helper_protocol::is_scratch_name(&name),
            "{name}"
        );
    }

    /// The source of the Hub, read (C103): no guarded call is made while
    /// a lock of the Hub's own is held. A line that makes a guarded call
    /// must not follow, in the same block, a `let` that keeps the guard
    /// of a lock, unless the guard was dropped before.
    ///
    /// A guard held in the value that an `if let`, a `while let`, a
    /// `match` or a `for` looks at counts for the block of that
    /// statement (C123(6)).
    ///
    /// What this reading cannot see: a guard that a caller holds while
    /// it calls a function that makes a guarded call, and a guard kept
    /// in a field or handed over as an argument. Those are for a review.
    #[test]
    fn no_guarded_call_is_made_while_a_lock_is_held() {
        fn files(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
            for entry in std::fs::read_dir(dir).unwrap().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    files(&path, out);
                } else if path.extension().is_some_and(|e| e == "rs") {
                    out.push(path);
                }
            }
        }
        let mut sources = Vec::new();
        files(
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
            &mut sources,
        );
        assert!(sources.len() > 20, "the sources are read");
        let mut calls = 0;
        let mut faults = Vec::new();
        for path in sources {
            let text = std::fs::read_to_string(&path).unwrap();
            let (found, bad) = guarded_calls_under_a_lock(&text);
            calls += found;
            for line in bad {
                faults.push(format!("{}:{line}", path.display()));
            }
        }
        assert!(
            calls >= 5,
            "the guarded calls of the Hub are found: {calls}"
        );
        assert!(
            faults.is_empty(),
            "a guarded call is made while a lock is held: {faults:?}"
        );
    }

    /// How many lines of `source` make a guarded call, and the numbers of
    /// those made while the guard of a lock is in scope.
    fn guarded_calls_under_a_lock(source: &str) -> (usize, Vec<usize>) {
        const CALLS: [&str; 9] = [
            ".call(move ||",
            ".call(||",
            "guarded.run(",
            "guarded().run(",
            "guarded().call(",
            ".answer(",
            "files::",
            "shared::once(",
            ".start(None, ",
        ];
        const LOCKS: [&str; 5] = [".lock()", ".read()", ".write()", "locked(", ".lock_owned()"];
        let indent = |line: &str| line.len() - line.trim_start().len();
        // The guards in scope: the indentation of their `let`, and their
        // names.
        let mut guards: Vec<(usize, String)> = Vec::new();
        let mut calls = 0;
        let mut faults = Vec::new();
        for (number, line) in source.lines().enumerate() {
            let code = line.trim_start();
            if code.is_empty() || code.starts_with("//") {
                continue;
            }
            // A line further out than a guard's `let` ends its block.
            guards.retain(|(at, _)| indent(line) >= *at);
            if let Some(rest) = code.strip_prefix("let ")
                && let Some((name, value)) = rest.split_once('=')
            {
                let value = value.trim().trim_end_matches(';');
                let keeps_guard = [".lock()", ".lock().await", ".read()", ".write()"]
                    .iter()
                    .any(|end| value.ends_with(end))
                    || value.strip_prefix("locked(").is_some_and(|rest| {
                        // The call's own closing bracket ends the value.
                        let mut depth = 1;
                        let end = rest.char_indices().find_map(|(at, c)| {
                            match c {
                                '(' => depth += 1,
                                ')' => depth -= 1,
                                _ => {}
                            }
                            (depth == 0).then_some(at)
                        });
                        end == Some(rest.len() - 1)
                    });
                if keeps_guard {
                    let name = name.trim().trim_start_matches("mut ").to_owned();
                    guards.push((indent(line), name));
                }
            }
            // A guard held in a temporary (C123(6)): the value that an
            // `if let`, a `while let`, a `match` or a `for` looks at
            // lives until the end of its block, and a guard in it with
            // it.
            let header = code.strip_prefix("} else ").unwrap_or(code);
            if ["if let ", "while let ", "match ", "for "]
                .iter()
                .any(|start| header.starts_with(start))
                && code.ends_with('{')
                && LOCKS.iter().any(|lock| code.contains(lock))
            {
                guards.push((indent(line) + 1, "(a temporary)".to_owned()));
            }
            if let Some(name) = code
                .strip_prefix("drop(")
                .and_then(|rest| rest.strip_suffix(");"))
            {
                guards.retain(|(_, held)| held != name);
            }
            if CALLS.iter().any(|call| code.contains(call)) {
                calls += 1;
                if !guards.is_empty() {
                    faults.push(number + 1);
                }
            }
        }
        (calls, faults)
    }

    /// The source, read (C69, C74): in the files that work on the data
    /// directory for a request, a log or an output, nothing opens,
    /// reads, lists, renames or removes a name outside a guarded call.
    /// A call on a file must stand inside the brackets of a guarded
    /// call, or in a function that is only ever the work of one (named
    /// here, file by file).
    ///
    /// The calls themselves are made in `openseat-types`
    /// (`shared::files`), which opens a name from its parent directory:
    /// the test `open_named_opens_the_parent_first` there shows that.
    ///
    /// Not covered, and why:
    /// - `openseat-exec`: `env/mod.rs` but for the record of an
    ///   environment, `runs.rs`, `process.rs`, `hub_dir.rs`,
    ///   `build_proxy.rs` and `connect.rs`: the trees of builds, runs
    ///   and instances, which the claims of piece 5.2b2 name anew;
    ///   `podman/` and `systemd/`: work as root or through the helper;
    ///   `fake.rs`, `conformance/`: tests.
    /// - `openseat-deploy`: the thread of `bundle.rs` that unpacks an
    ///   upload, which waits for the client's bytes; `deployment.rs`,
    ///   `foreign.rs`, `runner.rs`, `images.rs`, `remains.rs`: steps of
    ///   a deployment or a run on trees, as above; `retention.rs`:
    ///   piece 5.2a3's.
    /// - `openseat-hub`: what reads the configuration, the keys, the
    ///   host and the runtime directory, none of which is under the
    ///   shared data directory's rule; `api/sources.rs` and
    ///   `api/content_types.rs`, which work in a temporary directory
    ///   of an upload.
    #[test]
    fn no_file_of_the_data_directory_is_touched_outside_a_guarded_call() {
        // (file, the functions that are only the work of a guarded call)
        const COVERED: [(&str, &[&str]); 7] = [
            ("openseat-exec/src/logs.rs", &[]),
            (
                "openseat-deploy/src/deploy_log.rs",
                &[
                    "reopen",
                    "end_with_newline",
                    "read_file_bounded",
                    "count_file",
                    "read_tail",
                    "try_read_tail",
                ],
            ),
            (
                "openseat-deploy/src/output.rs",
                &["choose_index", "measure"],
            ),
            ("openseat-proxy/src/static_output.rs", &["lookup", "found"]),
            ("openseat-hub/src/api/logs.rs", &[]),
            ("openseat-hub/src/api/runs.rs", &[]),
            ("openseat-hub/src/api/deployments.rs", &[]),
        ];
        let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        let mut guarded = 0;
        let mut faults = Vec::new();
        for (file, work) in COVERED {
            let text = std::fs::read_to_string(crates.join(file)).unwrap();
            for name in work {
                assert!(
                    text.contains(&format!("\nfn {name}("))
                        || text.contains(&format!("\nfn {name}<"))
                        || text.contains(&format!("\npub fn {name}(")),
                    "{file} has no function `{name}`"
                );
            }
            let (calls, bad) = file_calls_outside_a_guarded_call(&text, work);
            guarded += calls;
            for line in bad {
                faults.push(format!("{file}:{line}"));
            }
        }
        assert!(guarded >= 10, "the guarded calls are found: {guarded}");
        assert!(
            faults.is_empty(),
            "a file is touched outside a guarded call: {faults:?}"
        );
    }

    /// How many guarded calls `source` makes outside its tests, and the
    /// lines of the calls on files that stand neither in the brackets
    /// of one nor in a function of `work`.
    fn file_calls_outside_a_guarded_call(source: &str, work: &[&str]) -> (usize, Vec<usize>) {
        const GUARDS: [&str; 5] = [
            "guarded(",
            "files::call(",
            "files::call_blocking(",
            "files::long(",
            ".answer(",
        ];
        // The last five (C128(7)): the looks that a path makes itself.
        // What is asked of the facts of a file that were read before
        // (`meta.is_dir()`), and the awaited look of an open file
        // (`file.metadata().await`, a guarded call), are not such.
        const PLAIN: [&str; 14] = [
            "tokio::fs::",
            "File::open(",
            "File::create(",
            "spawn_blocking(",
            "rustix::fs::open(",
            "openat(",
            "beneath::hold(",
            "beneath::open_",
            "read_dir(",
            ".is_dir()",
            ".is_file()",
            ".exists()",
            ".symlink_metadata()",
            ".metadata()",
        ];
        let source = match source.find("\n#[cfg(test)]\nmod tests") {
            Some(end) => &source[..end],
            None => source,
        };
        let bytes = source.as_bytes();
        // Where code is: not in a comment, a string or a character.
        let mut code = vec![true; bytes.len()];
        let mut at = 0;
        while at < bytes.len() {
            let rest = &bytes[at..];
            let skip = if rest.starts_with(b"//") {
                rest.iter().position(|b| *b == b'\n').unwrap_or(rest.len())
            } else if rest[0] == b'"' {
                let mut end = 1;
                while end < rest.len() && rest[end] != b'"' {
                    end += if rest[end] == b'\\' { 2 } else { 1 };
                }
                (end + 1).min(rest.len())
            } else if rest[0] == b'\'' && rest.len() > 2 && rest[2] == b'\'' {
                3
            } else if rest.starts_with(b"'\\") && rest.len() > 3 && rest[3] == b'\'' {
                4
            } else {
                at += 1;
                continue;
            };
            code[at..at + skip].fill(false);
            at += skip;
        }
        // The brackets of each guarded call.
        let mut inside = vec![false; bytes.len()];
        let mut calls = 0;
        for guard in GUARDS {
            for (start, _) in source.match_indices(guard) {
                if !code[start] || source[..start].ends_with("fn ") {
                    continue;
                }
                calls += 1;
                let open = start + guard.len() - 1;
                let mut depth = 0usize;
                for (offset, byte) in bytes[open..].iter().enumerate() {
                    if !code[open + offset] {
                        continue;
                    }
                    match byte {
                        b'(' => depth += 1,
                        b')' => depth -= 1,
                        _ => {}
                    }
                    if depth == 0 {
                        inside[open..=open + offset].fill(true);
                        break;
                    }
                }
            }
        }
        // The functions that are the work of a guarded call.
        for name in work {
            for head in [format!("\nfn {name}"), format!("\npub fn {name}")] {
                if let Some(start) = source.find(&head) {
                    let end = source[start..]
                        .find("\n}\n")
                        .map_or(source.len(), |end| start + end);
                    inside[start..end].fill(true);
                }
            }
        }
        let mut found: Vec<usize> = PLAIN
            .iter()
            .flat_map(|token| source.match_indices(token).map(|(at, _)| at))
            .collect();
        // A function of `std::fs`, not a type of it.
        found.extend(source.match_indices("std::fs::").filter_map(|(at, token)| {
            let next = bytes.get(at + token.len())?;
            next.is_ascii_lowercase().then_some(at)
        }));
        found.retain(|at| {
            let rest = &source[*at..];
            let of_facts = source[..*at].ends_with("meta")
                && (rest.starts_with(".is_dir()") || rest.starts_with(".is_file()"));
            !of_facts && !rest.starts_with(".metadata().await")
        });
        // A file opened with options (C128(7)): the options, where the
        // same statement opens the file with them.
        found.extend(
            source
                .match_indices("OpenOptions::new(")
                .filter(|(at, _)| {
                    let rest = &source[*at..];
                    rest[..rest.find(';').unwrap_or(rest.len())].contains(".open(")
                })
                .map(|(at, _)| at),
        );
        let mut faults: Vec<usize> = found
            .into_iter()
            .filter(|at| code[*at] && !inside[*at])
            .map(|at| source[..at].matches('\n').count() + 1)
            .collect();
        faults.sort_unstable();
        faults.dedup();
        (calls, faults)
    }

    #[test]
    fn the_reader_of_the_source_finds_a_file_touched_outside_a_guarded_call() {
        let check = |source: &str| file_calls_outside_a_guarded_call(source, &["work"]);
        // In the brackets of a guarded call, also over several lines
        // and behind a bracket in a string.
        let good = "fn f() {\n    guarded(move || {\n        let _ = \")\";\n        \
                    std::fs::rename(a, b)\n    });\n}\n";
        assert_eq!(check(good), (1, vec![]));
        let awaited = "async fn f() {\n    files::call(move || std::fs::metadata(p)).await;\n}\n";
        assert_eq!(check(awaited), (1, vec![]));
        // Outside one.
        let bare = "fn f() {\n    guarded(move || 1);\n    std::fs::rename(a, b);\n}\n";
        assert_eq!(check(bare), (1, vec![3]));
        let runtime = "async fn f() {\n    tokio::fs::File::open(p).await;\n    \
                       tokio::task::spawn_blocking(move || 1).await;\n}\n";
        assert_eq!(check(runtime), (0, vec![2, 3]));
        let opened =
            "fn f() {\n    let f = File::open(p);\n    for e in std::fs::read_dir(d) {}\n}\n";
        assert_eq!(check(opened), (0, vec![2, 3]));
        // [C128(7)] A file opened with options, and the looks that a
        // path makes itself.
        let options = "fn f() {\n    let f = OpenOptions::new()\n        .append(true)\n        \
                       .open(p);\n    let g = std::fs::OpenOptions::new().read(true).open(p);\n}\n";
        assert_eq!(check(options), (0, vec![2, 5]));
        let looks = "fn f(p: &Path) {\n    if p.is_dir() {}\n    if p.exists() {}\n    \
                     let _ = p.symlink_metadata();\n    let _ = p.metadata();\n    \
                     let _ = p.is_file();\n    guarded(move || p.exists());\n}\n";
        assert_eq!(check(looks), (1, vec![2, 3, 4, 5, 6]));
        // Options that are handed on, the facts of a file that were
        // read, and the awaited look of an open file are no calls here.
        let handed = "fn f() {\n    let o = std::fs::OpenOptions::new().read(true).clone();\n    \
                      if meta.is_dir() || meta.is_file() {}\n    \
                      let len = file.metadata().await?.len();\n}\n";
        assert_eq!(check(handed), (0, vec![]));
        // A function that is the work of a guarded call, and one that
        // is not.
        let work = "use x;\nfn work(p: &Path) {\n    std::fs::read(p);\n}\n\nfn other(p: &Path) {\n    \
                    std::fs::read(p);\n}\n";
        assert_eq!(check(work), (0, vec![7]));
        // A type of `std::fs`, a comment and the tests are not calls.
        let quiet = "// std::fs::read(p)\nfn f(o: std::fs::OpenOptions) {}\n\n#[cfg(test)]\nmod tests {\n    \
                     fn t() { std::fs::read(p); }\n}\n";
        assert_eq!(check(quiet), (0, vec![]));
    }

    #[test]
    fn on_sqlite_the_state_of_the_directory_never_stops_work() {
        // C128(1).
        assert!(stops_work(DatabaseKind::Postgres, StorageState::Stuck));
        assert!(!stops_work(DatabaseKind::Postgres, StorageState::Answers));
        assert!(!stops_work(DatabaseKind::Sqlite, StorageState::Stuck));
        assert!(!stops_work(DatabaseKind::Sqlite, StorageState::Answers));
        // And the one place that gates work asks this, not the state.
        let source = include_str!("membership.rs");
        let from = source.find("pub fn can_work(").unwrap();
        let body = &source[from..from + 300];
        assert!(body.contains("!self.shared.stops_work()"), "{body}");
        assert!(!body.contains("shared.state()"), "{body}");
    }

    #[test]
    fn the_reader_of_the_source_finds_a_call_under_a_lock() {
        let bad = "fn f() {\n    let held = self.state.lock();\n    shared.call(move || 1);\n}\n";
        assert_eq!(guarded_calls_under_a_lock(bad), (1, vec![3]));
        let awaited = "fn f() {\n    let hold = self.hold.lock().await;\n    \
                       let x = shared\n        .call(|| 1)\n        .await;\n}\n";
        assert_eq!(guarded_calls_under_a_lock(awaited), (1, vec![4]));
        let helper =
            "fn f() {\n    let mut all = locked(&HELD);\n    guarded.run(None, || 1);\n}\n";
        assert_eq!(guarded_calls_under_a_lock(helper), (1, vec![3]));
        // Dropped before, in a block that has ended, or a value taken
        // out of the lock in one statement: no guard is held.
        let dropped = "fn f() {\n    let held = self.state.lock();\n    drop(held);\n    \
                       shared.call(move || 1);\n}\n";
        assert_eq!(guarded_calls_under_a_lock(dropped), (1, vec![]));
        let block = "fn f() {\n    let id = {\n        let held = locked(&self.id);\n        \
                     held.clone()\n    };\n    shared.call(move || 1);\n}\n";
        assert_eq!(guarded_calls_under_a_lock(block), (1, vec![]));
        let taken = "fn f() {\n    let id = locked(&self.id).clone();\n    \
                     shared.call(move || 1);\n}\n";
        assert_eq!(guarded_calls_under_a_lock(taken), (1, vec![]));
        // A guard held in a temporary is seen (C123(6)): it lives as
        // long as the block of the `if let` or the `match`, and no
        // longer.
        let temporary = "fn f() {\n    if let Some(hold) = self.hold.lock().await.take() {\n        \
                         shared.call(move || 1);\n    }\n    shared.call(move || 2);\n}\n";
        assert_eq!(guarded_calls_under_a_lock(temporary), (2, vec![3]));
        let matched = "fn f() {\n    match locked(&self.state).kind {\n        Kind::A => {\n            \
                       files::open(&path).await;\n        }\n    }\n}\n";
        assert_eq!(guarded_calls_under_a_lock(matched), (1, vec![4]));
        let looped = "fn f() {\n    for name in self.names.read().iter() {\n        \
                      guarded.run(None, || 1);\n    }\n}\n";
        assert_eq!(guarded_calls_under_a_lock(looped), (1, vec![3]));
    }
}
