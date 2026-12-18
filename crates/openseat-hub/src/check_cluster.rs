//! What `openseat-hub check` needs to examine a backend whose instances
//! are pods of a cluster (stage 6, piece 6.1-F): the kind is made as a
//! running Hub makes it, with a reader in the place of the database and
//! nothing that is written.
//!
//! * **The rows** are read once, read-only, also while a Hub runs on the
//!   database: `check` needs the installation's id, which its probe pods
//!   carry as a label (so that the running Hub's housekeeping finds one
//!   that `check` abandoned), and the user ids the open rows hold, which
//!   no probe pod may take. Every write is refused: `check` stores
//!   nothing.
//! * **The agent authority** is read from the keys directory. Where there
//!   is none yet (no Hub has started with such a backend), one is made in
//!   memory for this run and written nowhere: the probe pods are started
//!   with it and end with the run.
//! * **The cluster's API** is reached as the Hub reaches it: as a pod of
//!   the cluster, from the Hub's pod (CUJ-U1); or, for a Hub outside the
//!   cluster (stage 6, §10.1, C82, C84), by the `api_server` and the keys
//!   of its entries, wherever `check` runs. A Hub in the cluster whose
//!   `check` runs outside it does not have its entry examined, and the
//!   report says so and counts it.

use openseat_exec::backend::BoxFuture;
use openseat_exec::kinds;
use openseat_exec::kubernetes::ApiConfig;
use openseat_exec::remote::authority::{Authorities, AuthorityKey, AuthoritySet};
use openseat_exec::remote::records::{OnlyMember, RemoteRecords};
use openseat_types::config::{DatabaseKind, HubConfig};
use openseat_types::error::{Error, ErrorCode, Result};
use openseat_types::id::InstanceId;
use openseat_types::remote::{MemberPod, RemoteChange, RemoteInstance};
use std::sync::Arc;

/// The open rows as they were read at the start of the check. Nothing is
/// written through it.
pub struct ReadRows(pub Vec<RemoteInstance>);

fn stores_nothing<T>() -> Result<T> {
    Err(Error::new(
        ErrorCode::StorageDatabaseUnavailable,
        "`openseat-hub check` stores nothing: it has no row to write",
    ))
}

impl RemoteRecords for ReadRows {
    fn insert<'a>(&'a self, _row: &'a RemoteInstance) -> BoxFuture<'a, Result<bool>> {
        Box::pin(async { stores_nothing() })
    }
    fn get<'a>(&'a self, id: &'a InstanceId) -> BoxFuture<'a, Result<Option<RemoteInstance>>> {
        Box::pin(async move { Ok(self.0.iter().find(|row| &row.id == id).cloned()) })
    }
    fn list<'a>(
        &'a self,
        backend: Option<&'a str>,
        _open_only: bool,
    ) -> BoxFuture<'a, Result<Vec<RemoteInstance>>> {
        Box::pin(async move {
            Ok(self
                .0
                .iter()
                .filter(|row| backend.is_none_or(|b| row.backend == b))
                .cloned()
                .collect())
        })
    }
    fn change<'a>(
        &'a self,
        _id: &'a InstanceId,
        _member_id: &'a str,
        _epoch: i64,
        _change: &'a RemoteChange,
    ) -> BoxFuture<'a, Result<bool>> {
        Box::pin(async { stores_nothing() })
    }
    fn take<'a>(
        &'a self,
        _id: &'a InstanceId,
        _from: (&'a str, i64),
        _member_id: &'a str,
        _owner_name: &'a str,
        _epoch: i64,
    ) -> BoxFuture<'a, Result<Option<RemoteInstance>>> {
        Box::pin(async { stores_nothing() })
    }
    fn highest_epoch(&self) -> BoxFuture<'_, Result<i64>> {
        // A read: the epoch `check` would stamp its probe pods with when the
        // fence at the API is on (6.4-J) comes from the rows it was given.
        Box::pin(async move { Ok(self.0.iter().map(|r| r.owner_epoch).max().unwrap_or(0)) })
    }
    fn delete_ended(&self, _ended_before: i64) -> BoxFuture<'_, Result<u64>> {
        Box::pin(async { stores_nothing() })
    }
    fn set_member_pod<'a>(&'a self, _row: &'a MemberPod) -> BoxFuture<'a, Result<()>> {
        Box::pin(async { stores_nothing() })
    }
    fn member_pod<'a>(&'a self, _member_id: &'a str) -> BoxFuture<'a, Result<Option<MemberPod>>> {
        Box::pin(async { Ok(None) })
    }
}

/// The installation's id and the open rows of the database the
/// configuration names, read without changing it.
async fn read_rows(
    config: &HubConfig,
) -> std::result::Result<(String, Vec<RemoteInstance>), String> {
    match config.database.kind {
        DatabaseKind::Sqlite => {
            let path = crate::config::layout(config).database();
            let facts = openseat_store::sqlite::SqliteStore::read_remote_facts(&path)
                .await
                .map_err(|e| format!("the database {} cannot be read: {e}", path.display()))?;
            let Some(facts) = facts else {
                return Err(format!(
                    "there is no database at {} yet: the installation's id, which the probe \
                     pods carry, is made when the Hub first starts. Start the Hub, then run \
                     `openseat-hub check` in its pod",
                    path.display()
                ));
            };
            let Some(installation) = facts.installation else {
                return Err(format!(
                    "the database {} is of an earlier release and holds no installation's \
                     id: the Hub migrates it at its start",
                    path.display()
                ));
            };
            Ok((installation, facts.open))
        }
        DatabaseKind::Postgres => read_rows_postgres(config).await,
    }
}

#[cfg(feature = "postgres")]
async fn read_rows_postgres(
    config: &HubConfig,
) -> std::result::Result<(String, Vec<RemoteInstance>), String> {
    use openseat_store::postgres::{Migrations, PgStore};
    use openseat_store::repo::RemoteRepo;
    let settings =
        crate::environment::pg_settings(&config.database, crate::check::hub_uid(config))?;
    // Neither migrated nor leased: a running Hub is not disturbed.
    let store = PgStore::open_with(&settings, crate::state::now_ms(), Migrations::None)
        .await
        .map_err(|e| crate::database::store_refusal(&e))?;
    let store = openseat_store::HubStore::from(store);
    let read = async {
        let installation = store
            .installation_id()
            .await
            .map_err(|e| format!("the installation's id cannot be read: {e}"))?;
        let rows = store
            .remote_instances(None, true)
            .await
            .map_err(|e| format!("the rows of the pods cannot be read: {e}"))?;
        Ok((installation, rows))
    }
    .await;
    store.close().await;
    read
}

#[cfg(not(feature = "postgres"))]
async fn read_rows_postgres(
    _config: &HubConfig,
) -> std::result::Result<(String, Vec<RemoteInstance>), String> {
    Err("this build of the Hub was made without PostgreSQL".to_owned())
}

/// How `check` reaches the cluster of a backend of pods.
pub enum Reach {
    /// As the Hub reaches it: what the command does. For a Hub in the
    /// cluster, as a pod of the cluster reaches it, where `check` runs in
    /// one; for a Hub outside (its entries name `api_server`), by the
    /// entries' own keys, wherever it runs.
    AsAPod,
    /// As this says, examined by the cluster itself or by a stand-in:
    /// for a test.
    At(Box<ApiConfig>, Option<kinds::Examine>),
    /// Not at all: `check` does not run in a cluster, for this reason.
    /// For a test, wherever the test runs.
    Outside(String),
}

/// What the kinds whose instances run elsewhere need of `check`: `None`
/// when the configuration has no such backend, `Err` with the reason when
/// such a backend cannot be examined from here.
pub async fn parts(
    config: &HubConfig,
    reach: Reach,
) -> std::result::Result<Option<kinds::RemoteParts>, String> {
    if !kinds::entries(config)
        .into_iter()
        .any(kinds::runs_elsewhere)
    {
        return Ok(None);
    }
    let outside = |why: &str| {
        format!(
            "`openseat-hub check` examines a backend of pods from inside its cluster, as the \
             Hub reaches it: run it in the Hub's pod ({why})"
        )
    };
    let (api, examine) = match reach {
        Reach::At(api, examine) => (Some(*api), examine),
        // A Hub outside: each entry is made with its own API.
        Reach::AsAPod if config.kubernetes_outside() => (None, None),
        Reach::AsAPod => {
            ApiConfig::in_cluster("").map_err(|e| outside(&e.to_string()))?;
            (None, None)
        }
        Reach::Outside(why) => return Err(outside(&why)),
    };
    let (installation, rows) = read_rows(config).await?;
    let set = match crate::agent_authority::load(&config.server.keys_dir)? {
        Some(set) => set,
        // For this run only, and written nowhere.
        None => AuthoritySet::single(
            AuthorityKey::generate("openseat check authority").map_err(|e| e.to_string())?,
        ),
    };
    // The holder and the owner of what this run makes, probe pods only,
    // which have no row: its own name, so that two runs at once do not
    // take each other's pods for ones an earlier run left.
    let owner = openseat_exec::kubernetes::probes::check_run_owner();
    Ok(Some(kinds::RemoteParts {
        records: Arc::new(ReadRows(rows)),
        holders: Arc::new(OnlyMember),
        authorities: Authorities::new(set),
        installation,
        member_id: owner.clone(),
        owner_name: owner,
        sweeps: std::collections::BTreeMap::new(),
        gates: openseat_exec::remote::machine::SweepGates::default(),
        api,
        rooms: openseat_exec::kubernetes::tasks::PodRooms::default(),
        hub_sockets: openseat_exec::remote::hub_socket::HubSocketEntry::default(),
        examine,
        // `check` holds no lock and changes nothing (C112).
        fence: None,
        stand_down: false,
        alone: false,
    }))
}

use crate::mounts::{Kind, MountFacts};
use openseat_exec::backend::{
    KindReport, OperatorVolume, PersistentVolumeSeen, ReportLevel, ReportLine, ReportSection,
    SeenMount,
};
use std::fmt::Write as _;

fn line(level: ReportLevel, text: String) -> ReportLine {
    ReportLine { level, text }
}

/// Why a mount without `nosuid` and `nodev` may be no problem: what the
/// operator set for the volume, and whether the process that has the
/// mount was shown to have the rules that make a set-id file and a device
/// node of no use to it (C72 (9)).
struct Excuse<'a> {
    volume: &'a std::result::Result<PersistentVolumeSeen, String>,
    rules: &'a std::result::Result<(), String>,
    /// Who has the mount, and how its rules were shown.
    whose: &'a str,
    shown: &'a str,
}

/// What the options of one mount of the shared volume mean for a backend
/// of pods (design §5, C29, C54 (3)). `in_pod` is a mount a probe pod
/// reported: it is read-only by the probe's own plan.
fn judge_mount(
    out: &mut Vec<ReportLine>,
    who: &str,
    facts: &MountFacts,
    in_pod: bool,
    excuse: Option<&Excuse<'_>>,
) {
    use ReportLevel::{Problem, Warning};
    match facts.kind {
        Kind::Nfs => {
            if let Some(option) = ["soft", "softerr"]
                .into_iter()
                .find(|o| facts.has_option(o))
            {
                out.push(line(
                    Problem,
                    format!(
                        "{who} is NFS mounted with `{option}`: a request that times out is \
                         answered as an error or a short write, and a tree is left half \
                         written with nothing said. The volume's mount options must be \
                         `vers=4.2,hard,nosuid,nodev`"
                    ),
                ));
            }
            if let Some(option) = facts.keeps_locks_locally() {
                out.push(line(
                    Problem,
                    format!(
                        "{who} is NFS mounted with `{option}`: locks are kept on each \
                         machine alone, so two pods on two nodes both get an exclusive lock"
                    ),
                ));
            }
            let missing: Vec<&str> = ["nosuid", "nodev"]
                .into_iter()
                .filter(|o| !facts.has_option(o))
                .collect();
            if !missing.is_empty() {
                out.push(judge_missing(who, &missing.join("` and `"), excuse));
            }
            let version = facts
                .option_value("vers")
                .or_else(|| facts.option_value("nfsvers"));
            if version != Some("4.2") {
                out.push(line(
                    Warning,
                    format!(
                        "{who} is NFS {}: only NFS 4.2 was tried with this kind",
                        version.map_or("of a version the mount does not name".to_owned(), |v| {
                            format!("version {v}")
                        })
                    ),
                ));
            }
        }
        Kind::Local if !facts.fs_type.starts_with("fuse.") => out.push(line(
            Warning,
            format!(
                "{who} is a file system of one machine (`{}`): supported on a cluster of \
                 one node only, for trials and tests; a pod on another node would mount \
                 another disk",
                facts.fs_type
            ),
        )),
        _ => out.push(line(
            Warning,
            format!(
                "{who} is of a type this kind was not tried with (`{}`): tried are NFS 4.2 \
                 and a local volume on a cluster of one node. Nothing is promised of it",
                facts.fs_type
            ),
        )),
    }
    if !in_pod && facts.is_read_only() {
        out.push(line(Problem, format!("{who} is mounted read-only")));
    }
}

/// A mount of the shared volume on NFS without `nosuid` or `nodev` (C72
/// (9)). What the operator controls is the persistent volume's mount
/// options; a container runtime may leave them out of the mount it makes
/// in a container (runc 1.5.3 did), and no option the operator sets
/// changes that. What the two options guard against is a set-id file and
/// a device node on the export; a process with `no_new_privs` gains no
/// rights by a set-id file, and one without `CAP_MKNOD` makes no device
/// node. So a mount that lacks them is a warning where the persistent
/// volume names both and those rules were shown for whoever has the
/// mount, and a problem otherwise.
fn judge_missing(who: &str, missing: &str, excuse: Option<&Excuse<'_>>) -> ReportLine {
    use ReportLevel::{Problem, Warning};
    let risk = "with an export that gives root to the nodes, a file made on the export \
                could then give root in a pod";
    let advice = "Set the volume's mount options to `vers=4.2,hard,nosuid,nodev`";
    let Some(excuse) = excuse else {
        return line(
            Problem,
            format!("{who} is NFS mounted without `{missing}`: {risk}. {advice}"),
        );
    };
    let pv = match excuse.volume {
        Err(why) => {
            return line(
                Problem,
                format!(
                    "{who} is NFS mounted without `{missing}`: {risk}. What the persistent \
                     volume names was not read, so nothing shows that the operator set them: \
                     {why}. {advice}"
                ),
            );
        }
        Ok(pv) => pv,
    };
    let lacks: Vec<&str> = ["nosuid", "nodev"]
        .into_iter()
        .filter(|o| !pv.options.iter().any(|x| x == o))
        .collect();
    if !lacks.is_empty() {
        return line(
            Problem,
            format!(
                "{who} is NFS mounted without `{missing}`, and the persistent volume `{}` (of \
                 the claim `{}`) does not name `{}` among its mount options ({}): {risk}. Set \
                 its mount options to `vers=4.2,hard,nosuid,nodev`",
                pv.volume,
                pv.claim,
                lacks.join("` and `"),
                if pv.options.is_empty() {
                    "it names none".to_owned()
                } else {
                    format!("`{}`", pv.options.join(","))
                }
            ),
        );
    }
    let carried = format!(
        "{who} is NFS mounted without `{missing}`, though the persistent volume `{}` names \
         them: the container runtime did not carry them into the container's mount, and no \
         mount option changes that",
        pv.volume
    );
    match excuse.rules {
        Err(why) => line(
            Problem,
            format!(
                "{carried}. That is harmless only where {} can gain no privilege and has no \
                 capability, and this was not shown: {why}",
                excuse.whose
            ),
        ),
        Ok(()) => line(
            Warning,
            format!(
                "{carried}. Not a problem here: {} runs with `no_new_privs` \
                 (`allowPrivilegeEscalation: false`), so a set-user-id or set-group-id file \
                 on the volume gives it no rights, and without `CAP_MKNOD` it makes no \
                 device node ({}). A device node made on the export from outside the \
                 cluster is left to the runtime's device rules, which `check` does not probe",
                excuse.whose, excuse.shown
            ),
        ),
    }
}

/// Whether the process that reads `status` (the text of
/// `/proc/self/status`) gains no privilege and cannot make a device node:
/// `NoNewPrivs` is 1 and `CAP_MKNOD` is not in its bounding set. `check`
/// runs in the Hub's container, as the Hub does, so its own status shows
/// the container's rules.
pub fn own_rules(status: &str) -> std::result::Result<(), String> {
    const CAP_MKNOD: u32 = 27;
    let field = |name: &str| {
        status.lines().find_map(|l| {
            l.strip_prefix(name)?
                .strip_prefix(':')
                .map(str::trim)
                .map(str::to_owned)
        })
    };
    if field("NoNewPrivs").as_deref() != Some("1") {
        return Err(
            "the Hub's container runs without `no_new_privs` (`NoNewPrivs` of its process is \
             not 1): set `allowPrivilegeEscalation: false` on it, as the chart does"
                .to_owned(),
        );
    }
    let bounding = field("CapBnd")
        .and_then(|hex| u64::from_str_radix(&hex, 16).ok())
        .ok_or_else(|| "the capabilities of the Hub's process could not be read".to_owned())?;
    if bounding & (1 << CAP_MKNOD) != 0 {
        return Err(
            "the Hub's container keeps `CAP_MKNOD` in its bounding set: drop every capability \
             of it, as the chart does"
                .to_owned(),
        );
    }
    Ok(())
}

/// The lines on the shared volume's mounts: the Hub's own mount of the
/// data directory, read from its mount table, and the mounts the probe
/// pods' agents reported, each judged, and compared with the Hub's own
/// (C29).
///
/// `operator` is what the kind read of the persistent volumes and of the
/// content pods' rules, and `own_rules` the Hub's own ([`own_rules`]):
/// with them a mount the container runtime made without `nosuid` and
/// `nodev` is judged by what the operator set ([`judge_missing`]).
pub fn volume_lines(
    data_dir: &std::path::Path,
    own: Option<&MountFacts>,
    seen: &[SeenMount],
    operator: Option<&OperatorVolume>,
    own_rules: &std::result::Result<(), String>,
) -> Vec<ReportLine> {
    use ReportLevel::{NotProbed, Problem, Shown};
    let mut out = Vec::new();
    let hub_excuse = operator.map(|o| Excuse {
        volume: &o.hub,
        rules: own_rules,
        whose: "the Hub's process",
        shown: "as its own status shows: `NoNewPrivs` is 1 and its bounding set has no \
                capability `CAP_MKNOD`",
    });
    let pod_excuse = operator.map(|o| Excuse {
        volume: &o.content,
        rules: &o.pod_rules,
        whose: "a content pod",
        shown: "the admission rules \"no gain of privilege\" and \"no added capability\", which \
                this run's dry runs showed in force; the pod drops every capability",
    });
    match own {
        Some(facts) => {
            out.push(line(
                Shown,
                format!(
                    "the Hub's own mount of the data directory {}: `{}` at {}, options {}",
                    data_dir.display(),
                    facts.fs_type,
                    facts.point.display(),
                    facts.options.join(",")
                ),
            ));
            judge_mount(
                &mut out,
                "the Hub's own mount",
                facts,
                false,
                hub_excuse.as_ref(),
            );
        }
        None => out.push(line(
            NotProbed,
            format!(
                "the Hub's own mount of the data directory {}: the mount table names none \
                 for it",
                data_dir.display()
            ),
        )),
    }
    // Mounts that read the same are said once, with who saw them.
    let mut groups: Vec<(&SeenMount, Vec<&str>)> = Vec::new();
    for mount in seen {
        let same = groups.iter_mut().find(|(first, _)| {
            first.fs_type == mount.fs_type
                && first.options == mount.options
                && first.super_options == mount.super_options
        });
        match same {
            Some((_, by)) => {
                if !by.contains(&mount.seen_by.as_str()) {
                    by.push(&mount.seen_by);
                }
            }
            None => groups.push((mount, vec![&mount.seen_by])),
        }
    }
    for (mount, by) in groups {
        let facts = MountFacts::from_parts(
            std::path::PathBuf::new(),
            &mount.fs_type,
            &mount.options,
            &mount.super_options,
        );
        out.push(line(
            Shown,
            format!(
                "the volume as mounted in a pod: `{}`, options {} (reported by {})",
                mount.fs_type,
                facts.options.join(","),
                by.join("; ")
            ),
        ));
        judge_mount(
            &mut out,
            "the volume as mounted in a pod",
            &facts,
            true,
            pod_excuse.as_ref(),
        );
        if let Some(own) = own
            && (own.kind != facts.kind || own.nfs_major != facts.nfs_major)
        {
            out.push(line(
                Problem,
                format!(
                    "the volume as mounted in a pod is `{}`, and the Hub's own mount is \
                     `{}`: the pods do not mount the volume the Hub writes to, or not in \
                     the same way (`backend.volume_mismatch`)",
                    mount.fs_type, own.fs_type
                ),
            ));
        }
    }
    out
}

/// The title of the section that the lines of [`volume_lines`] go to.
pub const VOLUME_SECTION: &str = "the shared volume";

/// Puts the lines on the volume's mounts first in the report's section
/// on the volume.
pub fn with_volume(report: &mut KindReport, lines: Vec<ReportLine>) {
    let found = report
        .sections
        .iter()
        .position(|s| s.title == VOLUME_SECTION);
    let at = found.unwrap_or_else(|| {
        report.sections.push(ReportSection::new(VOLUME_SECTION));
        report.sections.len() - 1
    });
    report.sections[at].lines.splice(0..0, lines);
}

/// Writes a kind's own report: each section under the backend's name,
/// each line with what it is. A problem counts as one; what was not
/// probed is said and counts nothing.
pub fn write_report(out: &mut String, name: &str, report: &KindReport, problems: &mut u32) {
    for section in &report.sections {
        let _ = writeln!(out, "backend `{name}`: {}", section.title);
        for line in &section.lines {
            let mark = match line.level {
                ReportLevel::Shown => "",
                ReportLevel::NotProbed => "not probed: ",
                ReportLevel::Warning => "warning: ",
                ReportLevel::Problem => {
                    *problems += 1;
                    "PROBLEM: "
                }
            };
            let _ = writeln!(out, "  {mark}{}", line.text);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nfs(options: &str) -> MountFacts {
        MountFacts::from_parts("/var/lib/openseat".into(), "nfs4", "rw,relatime", options)
    }

    fn seen(by: &str, fs_type: &str, options: &str) -> SeenMount {
        SeenMount {
            seen_by: by.to_owned(),
            fs_type: fs_type.to_owned(),
            options: "ro,relatime".to_owned(),
            super_options: options.to_owned(),
        }
    }

    fn problems(lines: &[ReportLine]) -> Vec<&str> {
        lines
            .iter()
            .filter(|l| l.level == ReportLevel::Problem)
            .map(|l| l.text.as_str())
            .collect()
    }

    const GOOD: &str = "rw,vers=4.2,hard,nosuid,nodev,proto=tcp";

    /// The mount the design asks for (`vers=4.2,hard,nosuid,nodev`) is
    /// shown and is no problem and no warning, for the Hub's own mount
    /// and for a pod's; a pod's mount is read-only by the probe's plan
    /// and that is no problem either.
    #[test]
    fn the_mount_the_design_asks_for_is_shown_and_nothing_more() {
        let own = nfs(GOOD);
        let lines = volume_lines(
            std::path::Path::new("/var/lib/openseat"),
            Some(&own),
            &[
                seen("pod a on node n1", "nfs4", GOOD),
                seen("pod b on node n1", "nfs4", GOOD),
            ],
            None,
            &Ok(()),
        );
        assert!(
            lines.iter().all(|l| l.level == ReportLevel::Shown),
            "{lines:?}"
        );
        // Two pods that saw the same mount are one line, with both named.
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(lines[1].text.contains("pod a on node n1; pod b on node n1"));
        assert!(lines[0].text.contains("vers=4.2"), "{lines:?}");
    }

    /// `soft`, a lock kept locally and a mount without `nosuid` or
    /// `nodev` are each a problem that names the option (C54 (3), §5).
    #[test]
    fn a_mount_option_that_breaks_the_volume_is_a_problem_by_name() {
        let own = nfs("rw,vers=4.2,soft,nosuid,nodev");
        let lines = volume_lines(std::path::Path::new("/d"), Some(&own), &[], None, &Ok(()));
        let found = problems(&lines);
        assert_eq!(found.len(), 1, "{lines:?}");
        assert!(found[0].contains("`soft`"), "{lines:?}");

        let own = nfs("rw,vers=4.2,hard,nodev");
        let lines = volume_lines(std::path::Path::new("/d"), Some(&own), &[], None, &Ok(()));
        let found = problems(&lines);
        assert_eq!(found.len(), 1, "{lines:?}");
        assert!(found[0].contains("without `nosuid`"), "{lines:?}");
        assert!(!found[0].contains("`nodev`"), "{lines:?}");

        let own = nfs("rw,vers=4.2,hard,nosuid,nodev,local_lock=all");
        let lines = volume_lines(std::path::Path::new("/d"), Some(&own), &[], None, &Ok(()));
        let found = problems(&lines);
        assert_eq!(found.len(), 1, "{lines:?}");
        assert!(found[0].contains("local_lock"), "{lines:?}");

        // In a pod as well: the pod's own mount is judged, not only the
        // Hub's.
        let own = nfs(GOOD);
        let lines = volume_lines(
            std::path::Path::new("/d"),
            Some(&own),
            &[seen("pod a", "nfs4", "rw,vers=4.2,soft,nosuid,nodev")],
            None,
            &Ok(()),
        );
        let found = problems(&lines);
        assert_eq!(found.len(), 1, "{lines:?}");
        assert!(
            found[0].starts_with("the volume as mounted in a pod is NFS mounted with `soft`"),
            "{lines:?}"
        );
    }

    /// What a cluster showed (runc 1.5.3): the persistent volumes name
    /// `nosuid` and `nodev`, the node's mount has them, and the mount the
    /// runtime makes in each container has neither. Where the persistent
    /// volume names both and whoever has the mount gains no privilege and
    /// has no `CAP_MKNOD`, as this run showed, that is a warning that says
    /// why; it stays a problem where the persistent volume lacks one, was
    /// not read, or the rules were not shown (C72 (9)).
    #[test]
    fn a_mount_the_runtime_made_without_nosuid_is_judged_by_the_persistent_volume() {
        let sound = |volume: &str, options: &str| {
            Ok(PersistentVolumeSeen {
                claim: format!("ns/{volume}-claim"),
                volume: volume.to_owned(),
                options: options.split(',').map(str::to_owned).collect(),
            })
        };
        let operator = |content, hub, pod_rules| OperatorVolume {
            content,
            hub,
            pod_rules,
        };
        let pv = "vers=4.2,hard,nosuid,nodev";
        // As the cluster showed it: `rw,relatime` in the container.
        let own = MountFacts::from_parts(
            "/var/lib/openseat".into(),
            "nfs4",
            "rw,relatime",
            "rw,vers=4.2,hard,proto=tcp",
        );
        let pods = [SeenMount {
            seen_by: "pod a".to_owned(),
            fs_type: "nfs4".to_owned(),
            options: "ro,relatime".to_owned(),
            super_options: "rw,vers=4.2,hard,proto=tcp".to_owned(),
        }];
        let judge = |operator: Option<&OperatorVolume>,
                     own_rules: std::result::Result<(), String>| {
            volume_lines(
                std::path::Path::new("/var/lib/openseat"),
                Some(&own),
                &pods,
                operator,
                &own_rules,
            )
        };
        let warnings = |lines: &[ReportLine]| -> Vec<String> {
            lines
                .iter()
                .filter(|l| l.level == ReportLevel::Warning)
                .map(|l| l.text.clone())
                .collect()
        };

        // The sound install: two warnings, no problem.
        let good = operator(sound("pv-content", pv), sound("pv-hub", pv), Ok(()));
        let lines = judge(Some(&good), Ok(()));
        assert!(problems(&lines).is_empty(), "{lines:?}");
        let said = warnings(&lines);
        assert_eq!(said.len(), 2, "{lines:?}");
        assert!(
            said[0].starts_with("the Hub's own mount is NFS mounted without `nosuid` and `nodev`")
                && said[0].contains("persistent volume `pv-hub` names them")
                && said[0].contains("no_new_privs")
                && said[0].contains("`NoNewPrivs` is 1"),
            "{}",
            said[0]
        );
        assert!(
            said[1].starts_with("the volume as mounted in a pod is NFS mounted without")
                && said[1].contains("`pv-content`")
                && said[1].contains("CAP_MKNOD")
                && said[1].contains("dry runs showed in force"),
            "{}",
            said[1]
        );

        // Without what the kind read: a problem, as before.
        let lines = judge(None, Ok(()));
        assert_eq!(problems(&lines).len(), 2, "{lines:?}");

        // A persistent volume that lacks `nodev`: a problem that names it.
        let lacking = operator(
            sound("pv-content", "vers=4.2,hard,nosuid"),
            sound("pv-hub", pv),
            Ok(()),
        );
        let lines = judge(Some(&lacking), Ok(()));
        let found = problems(&lines);
        assert_eq!(found.len(), 1, "{lines:?}");
        assert!(
            found[0].contains("`pv-content`") && found[0].contains("does not name `nodev`"),
            "{}",
            found[0]
        );

        // One that could not be read: a problem that says why.
        let unread = operator(
            Err("the Hub's account may not read the claim `ns/x`".to_owned()),
            sound("pv-hub", pv),
            Ok(()),
        );
        let found_lines = judge(Some(&unread), Ok(()));
        let found = problems(&found_lines);
        assert_eq!(found.len(), 1, "{found_lines:?}");
        assert!(found[0].contains("may not read the claim"), "{}", found[0]);

        // The rules not shown: for the pods by this run's probes, for the
        // Hub by its own status.
        let ruleless = operator(
            sound("pv-content", pv),
            sound("pv-hub", pv),
            Err("the admission rule \"no gain of privilege\" was not probed in this run".into()),
        );
        let lines = judge(Some(&ruleless), Err("no no_new_privs".to_owned()));
        let found = problems(&lines);
        assert_eq!(found.len(), 2, "{lines:?}");
        assert!(found[0].contains("no no_new_privs"), "{}", found[0]);
        assert!(
            found[1].contains("was not probed in this run"),
            "{}",
            found[1]
        );
    }

    /// The Hub's own rules are read from its status: `NoNewPrivs` and
    /// the bounding set without `CAP_MKNOD` (bit 27).
    #[test]
    fn the_hubs_own_rules_are_read_from_its_status() {
        let status = |nnp: &str, bounding: &str| {
            format!("Name:\topenseat-hub\nCapBnd:\t{bounding}\nNoNewPrivs:\t{nnp}\n")
        };
        assert_eq!(own_rules(&status("1", "0000000000000000")), Ok(()));
        // A container's default set has `CAP_MKNOD`.
        let err = own_rules(&status("1", "00000000a80425fb")).unwrap_err();
        assert!(err.contains("CAP_MKNOD"), "{err}");
        let err = own_rules(&status("0", "0000000000000000")).unwrap_err();
        assert!(err.contains("allowPrivilegeEscalation"), "{err}");
        assert!(own_rules("Name:\tx\nNoNewPrivs:\t1\n").is_err());
    }

    /// What was not tried is a warning, not a problem: another NFS
    /// version, a disk of one machine, a type nobody tried.
    #[test]
    fn what_was_not_tried_is_a_warning() {
        let warnings = |own: &MountFacts| -> Vec<String> {
            let lines = volume_lines(std::path::Path::new("/d"), Some(own), &[], None, &Ok(()));
            assert!(problems(&lines).is_empty(), "{lines:?}");
            lines
                .into_iter()
                .filter(|l| l.level == ReportLevel::Warning)
                .map(|l| l.text)
                .collect()
        };
        let found = warnings(&nfs("rw,vers=4.1,hard,nosuid,nodev"));
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].contains("version 4.1"), "{found:?}");

        let local = MountFacts::from_parts("/d".into(), "ext4", "rw,relatime", "rw");
        let found = warnings(&local);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].contains("one node only"), "{found:?}");

        let other = MountFacts::from_parts("/d".into(), "ceph", "rw", "rw");
        let found = warnings(&other);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].contains("not tried with (`ceph`)"), "{found:?}");
    }

    /// A pod that mounts another kind of file system than the Hub does
    /// not mount the Hub's volume (C29).
    #[test]
    fn a_pod_that_mounts_another_volume_than_the_hub_is_a_problem() {
        let own = nfs(GOOD);
        let lines = volume_lines(
            std::path::Path::new("/d"),
            Some(&own),
            &[seen("pod a", "ext4", "rw")],
            None,
            &Ok(()),
        );
        let found = problems(&lines);
        assert_eq!(found.len(), 1, "{lines:?}");
        assert!(found[0].contains("backend.volume_mismatch"), "{lines:?}");

        // Without a mount of the Hub's own in the table, that is said and
        // nothing is compared.
        let lines = volume_lines(
            std::path::Path::new("/d"),
            None,
            &[seen("pod a", "nfs4", GOOD)],
            None,
            &Ok(()),
        );
        assert_eq!(lines[0].level, ReportLevel::NotProbed, "{lines:?}");
        assert!(problems(&lines).is_empty(), "{lines:?}");
    }

    /// Each problem of a kind's report counts as one; what was not probed
    /// and what is a warning is said and counts nothing. The lines on the
    /// volume go first in the kind's section on it.
    #[test]
    fn the_report_is_written_with_what_each_line_is_and_problems_are_counted() {
        let mut volume = ReportSection::new(VOLUME_SECTION);
        volume.shown("the root marker is there");
        let mut other = ReportSection::new("admission");
        other.problem("a rule is not in force");
        other.not_probed("ephemeral containers");
        other.warning("a namespace label");
        let mut report = KindReport {
            sections: vec![other, volume],
            ..KindReport::default()
        };
        with_volume(
            &mut report,
            vec![line(ReportLevel::Problem, "mounted with `soft`".to_owned())],
        );
        let mut out = String::new();
        let mut count = 3;
        write_report(&mut out, "k8s", &report, &mut count);
        assert_eq!(count, 5, "{out}");
        assert_eq!(
            out,
            "backend `k8s`: admission\n\
             \x20 PROBLEM: a rule is not in force\n\
             \x20 not probed: ephemeral containers\n\
             \x20 warning: a namespace label\n\
             backend `k8s`: the shared volume\n\
             \x20 PROBLEM: mounted with `soft`\n\
             \x20 the root marker is there\n"
        );

        // A report without the section gets one.
        let mut empty = KindReport::default();
        with_volume(&mut empty, vec![line(ReportLevel::Shown, "x".to_owned())]);
        assert_eq!(empty.sections.len(), 1);
        assert_eq!(empty.sections[0].title, VOLUME_SECTION);
    }

    /// Nothing is written through the rows `check` reads.
    #[tokio::test]
    async fn the_rows_of_check_refuse_every_write() {
        let rows = ReadRows(Vec::new());
        // A read, not a write: the epoch the fence's probes carry (6.4-J).
        assert_eq!(rows.highest_epoch().await.unwrap(), 0);
        assert!(rows.delete_ended(0).await.is_err());
        assert!(rows.list(None, true).await.unwrap().is_empty());
    }
}
