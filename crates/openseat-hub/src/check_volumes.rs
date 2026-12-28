//! What `openseat-hub check` says of the volumes of galaxies (galaxies,
//! part A §9, GX-27, GX-29, GX-33, GX-66, GX-67): the directory that holds
//! them, the quotas each backend can keep, and the groups they get. It says
//! nothing where no volume is configured and none is stored.
//!
//! It only looks. What it asks of the file system is one bounded call, and
//! what it asks of a backend has a limit too: a file system that does not
//! answer costs a line and not the check.

use crate::mounts::MountFacts;
use crate::startup::Made;
use openseat_store::model::{QuotaMethod, Volume};
use openseat_types::config::{BackendKind, HubConfig, IdRange};
use openseat_types::shared::volumes::Looks;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// How long a backend has to say what it can do for volumes.
const SUPPORT_LIMIT: Duration = Duration::from_secs(10);

/// Writes the `volumes:` lines. `stored` are the volumes of the database
/// that are not being removed, or why they could not be read.
pub(crate) async fn check_volumes(
    out: &mut String,
    config: &HubConfig,
    made: &[Made],
    stored: Result<Vec<Volume>, String>,
    problems: &mut u32,
) {
    let by = (&Looks::of_process(), SUPPORT_LIMIT);
    check_volumes_by(by, out, config, made, stored, problems).await;
}

/// [`check_volumes`] with these threads for the directory, and this limit
/// for each backend.
async fn check_volumes_by(
    (looks, support_limit): (&Looks, Duration),
    out: &mut String,
    config: &HubConfig,
    made: &[Made],
    stored: Result<Vec<Volume>, String>,
    problems: &mut u32,
) {
    let known = stored.as_deref().unwrap_or_default();
    if known.is_empty() && !is_configured(config) {
        return;
    }
    let _ = writeln!(out, "volumes:");
    let mut problem = |out: &mut String, text: &str| {
        *problems += 1;
        let _ = writeln!(out, "  PROBLEM: {text}");
    };
    if let Err(why) = &stored {
        let text = format!(
            "the volumes in the database cannot be read ({why}), so they are not compared with \
             the configuration; put the database right, and run `check` again"
        );
        problem(out, &text);
    }

    let dir = config.volumes_dir();
    let _ = writeln!(out, "  directory: {}", dir.display());
    let (data, database) = (
        config.server.data_dir.clone(),
        crate::config::layout(config).database(),
    );
    let sqlite = config.database.kind == openseat_types::config::DatabaseKind::Sqlite;
    // Each file system in its own threads: one that stands still says
    // nothing of the other.
    let on_data = crate::shared::once({
        let data = data.clone();
        move || look_at_data(&data, sqlite.then_some(database.as_path()))
    });
    let at_volumes = looks.look(move || Ok(look(&dir, &data)));
    let (on_data, at_volumes) = tokio::join!(on_data, at_volumes);
    // The report says elsewhere when the data directory does not answer.
    let looked = at_volumes.map(|found| found.beside(on_data.unwrap_or_default()));
    match looked {
        Err(_) => problem(
            out,
            "the file system of the volumes' directory does not answer, so nothing on it was \
             looked at; bring its server or its disk back, and run `check` again",
        ),
        Ok(found) => {
            for (is_problem, text) in directory_lines(config, &found, known.len()) {
                if is_problem {
                    problem(out, &text);
                } else {
                    let _ = writeln!(out, "  {text}");
                }
            }
        }
    }

    for (entry, backend) in made {
        let asked = tokio::time::timeout(support_limit, backend.volume_support()).await;
        let line = match &asked {
            Err(_) => format!(
                "not known: it did not answer within {} seconds; look at its service, and run \
                 `check` again",
                support_limit.as_secs()
            ),
            Ok(support) => support_text(support, config.storage.measured_quotas),
        };
        let _ = writeln!(out, "  backend `{}`: {line}", entry.name);
        let of_it: Vec<&Volume> = known
            .iter()
            .filter(|v| is_of(v, &entry.name, entry.kind))
            .collect();
        let why = match &asked {
            Err(_) => Some("does not answer"),
            Ok(support) if !support.volumes => Some("has no volumes now"),
            Ok(_) => None,
        };
        if let (Some(why), [first, ..]) = (why, &of_it[..]) {
            let text = format!(
                "backend `{}` {why}, and keeps {} volume(s) of the database, such as {}: no space \
                 with one of them starts. Put right what the line above names",
                entry.name,
                of_it.len(),
                named(first)
            );
            problem(out, &text);
        }
        if let Ok(support) = &asked
            && support.volumes
            && !support.hard_quota
        {
            let hard = of_it.iter().filter(|v| v.method == QuotaMethod::Hard);
            for volume in hard {
                let text = format!(
                    "the volume {} was made with a quota that the file system keeps, and backend \
                     `{}` has none now: put back what the line above names, or a program can \
                     fill the disk",
                    named(volume),
                    entry.name
                );
                problem(out, &text);
            }
        }
    }

    for text in without_backend(config, known) {
        problem(out, &text);
    }

    if let Some(range) = config.isolation.volume_gids {
        match Host::read(podman_users(config)).await {
            Err(why) => problem(out, &why),
            Ok(host) => {
                let met = host.meets(range);
                if met.is_empty() {
                    let _ = writeln!(
                        out,
                        "  groups: {} to {}, which nothing else in the files of this host has",
                        range[0], range[1]
                    );
                }
                for what in met {
                    let text = format!(
                        "`isolation.volume_gids` ({} to {}) meets {what}, which could then read \
                         and write volumes; choose a range that nothing on this host uses",
                        range[0], range[1]
                    );
                    problem(out, &text);
                }
            }
        }
    }
    for text in groups_outside(config, known) {
        problem(out, &text);
    }
}

/// Whether the configuration says something of volumes.
pub(crate) fn is_configured(config: &HubConfig) -> bool {
    !config.storage.is_default()
        || config.isolation.volume_gids.is_some()
        || config.backends.iter().any(|entry| {
            let podman = entry.podman_settings();
            podman.is_some_and(|podman| podman.volume_gids.is_some())
        })
}

/// What one look at the directory found.
#[derive(Clone, Debug, Default)]
struct Looked {
    there: bool,
    is_dir: bool,
    /// Why it could not be looked at, when it could not.
    failed: Option<String>,
    /// The first part of its path that is a symbolic link.
    link: Option<PathBuf>,
    /// The mount it is on, or will be on once it is made.
    mount: Option<MountFacts>,
    /// The mount of the data directory.
    data_mount: Option<MountFacts>,
    /// Whether it shares the file system of the data directory, or of the
    /// database's file.
    with_data: bool,
    with_database: bool,
    /// The device of the directory, or of where it will be.
    device: Option<u64>,
}

/// What the volumes' directory is compared with.
#[derive(Clone, Debug, Default)]
struct DataLooked {
    mount: Option<MountFacts>,
    device: Option<u64>,
    database_device: Option<u64>,
}

impl Looked {
    fn beside(self, data: DataLooked) -> Self {
        let same = |device: Option<u64>| device.is_some() && device == self.device;
        Self {
            with_data: same(data.device),
            with_database: same(data.database_device),
            data_mount: data.mount,
            ..self
        }
    }
}

fn look_at_data(data: &Path, database: Option<&Path>) -> DataLooked {
    DataLooked {
        mount: crate::mounts::of(data),
        device: device_of(data),
        database_device: database.and_then(device_of),
    }
}

/// The device of the path, or of the nearest directory above it that is
/// there.
fn device_of(path: &Path) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    path.ancestors()
        .find_map(|at| std::fs::metadata(at).ok())
        .map(|meta| meta.dev())
}

/// The first part of `path` that is a link, of those the helper opens one by
/// one: below the data directory for a directory inside it, whose own path
/// it takes as it is, and every part otherwise.
fn first_link(path: &Path, data: &Path) -> Option<PathBuf> {
    let from = if path.starts_with(data) {
        data
    } else {
        Path::new("/")
    };
    let mut parts: Vec<&Path> = path
        .ancestors()
        .take_while(|at| at.starts_with(from) && *at != from)
        .collect();
    parts.reverse();
    parts
        .into_iter()
        .find(|at| std::fs::symlink_metadata(at).is_ok_and(|meta| meta.file_type().is_symlink()))
        .map(Path::to_owned)
}

fn look(dir: &Path, data: &Path) -> Looked {
    let mut found = Looked {
        link: first_link(dir, data),
        mount: crate::mounts::of(dir),
        device: device_of(dir),
        ..Looked::default()
    };
    match std::fs::metadata(dir) {
        Ok(meta) => {
            found.there = true;
            found.is_dir = meta.is_dir();
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => found.failed = Some(e.to_string()),
    }
    found
}

/// The lines about the directory, each with whether it is a problem.
fn directory_lines(config: &HubConfig, found: &Looked, stored: usize) -> Vec<(bool, String)> {
    let mut lines = Vec::new();
    let set = config.storage.volumes_dir.is_some();
    if let Some(mount) = &found.mount {
        lines.push((
            false,
            format!(
                "file system: {}, mounted at {}",
                mount.fs_type,
                mount.point.display()
            ),
        ));
    }
    if let Some(why) = &found.failed {
        lines.push((
            true,
            format!(
                "the volumes' directory cannot be looked at ({why}); run `check` as the user the \
                 Hub runs as, and let that user into each directory above it"
            ),
        ));
    } else if !found.there && stored > 0 {
        lines.push((
            true,
            format!(
                "the volumes' directory is not there, and the database has {stored} volume(s) in it: \
                 mount its file system, or restore the directory from a copy"
            ),
        ));
    } else if !found.there && set {
        lines.push((
            true,
            "`storage.volumes_dir` is not there: make the directory, owned by the Hub's user, or \
             mount its file system"
                .to_owned(),
        ));
    } else if !found.there {
        lines.push((
            false,
            "it is not there yet, and is made with the first volume".to_owned(),
        ));
    } else if !found.is_dir {
        lines.push((
            true,
            "the volumes' directory is not a directory; set `storage.volumes_dir` to one"
                .to_owned(),
        ));
    }
    if let Some(link) = &found.link {
        lines.push((
            true,
            format!(
                "`{}`, in the path of the volumes' directory, is a symbolic link, which \
                 openseat-helper does not follow; set `storage.volumes_dir` to the path without a \
                 link",
                link.display()
            ),
        ));
    }
    if found.failed.is_none() && (found.with_data || found.with_database) {
        let what = if found.with_data {
            "the data directory"
        } else {
            "the Hub's database"
        };
        lines.push((
            false,
            format!(
                "warning: the volumes are on the same file system as {what}: when they fill it, \
                 every space and the Hub stop. Give them a file system of their own, and name its \
                 directory in `storage.volumes_dir`"
            ),
        ));
    }
    let shared = |mount: &Option<MountFacts>| mount.as_ref().is_some_and(MountFacts::is_network);
    if shared(&found.data_mount) && found.mount.is_some() && !shared(&found.mount) {
        lines.push((
            false,
            "warning: the data directory is on a shared file system and the volumes are on a disk \
             of this host: in a cluster every node needs the same volumes. With more than one \
             node, put `storage.volumes_dir` on the shared file system too"
                .to_owned(),
        ));
    }
    lines
}

/// What the backend can do for volumes, for `check`.
fn support_text(support: &openseat_exec::backend::VolumeSupport, measured: bool) -> String {
    let why = support.reason.as_deref().unwrap_or("it gives no reason");
    match (support.volumes, support.hard_quota) {
        (false, _) => format!("no volumes now: {why}"),
        (true, true) => "volumes, with quotas that the file system enforces".to_owned(),
        (true, false) if measured => format!(
            "volumes, with quotas that are only measured, so a program can write more than its \
             quota: {why}"
        ),
        (true, false) => format!(
            "warning: no volume can be made, for its quota cannot be enforced: {why}. Put that \
             right, or accept quotas that are only measured with `storage.measured_quotas = true`"
        ),
    }
}

fn named(volume: &Volume) -> String {
    format!("`{}` ({})", volume.name.escape_debug(), volume.id)
}

fn is_of(volume: &Volume, entry: &str, kind: BackendKind) -> bool {
    volume.kind == kind.as_str() && volume.backend.as_deref().is_none_or(|name| name == entry)
}

/// The stored volumes that no entry of the configuration keeps, by the kind
/// and the entry that kept them.
fn without_backend(config: &HubConfig, stored: &[Volume]) -> Vec<String> {
    let mut left: BTreeMap<(&str, Option<&str>), Vec<&Volume>> = BTreeMap::new();
    for volume in stored {
        let mut entries = config.backends.iter();
        if !entries.any(|entry| is_of(volume, &entry.name, entry.kind)) {
            let kept_by = (volume.kind.as_str(), volume.backend.as_deref());
            left.entry(kept_by).or_default().push(volume);
        }
    }
    left.into_iter()
        .map(|((kind, name), volumes)| {
            let entry = match name {
                Some(name) => format!("backend `{name}` of the kind `{kind}`"),
                None => format!("backend of the kind `{kind}`"),
            };
            format!(
                "the database has {} volume(s), such as {}, of a {entry}, and the configuration \
                 has none: they are neither mounted nor removed. Put its `[[backends]]` entry \
                 back, or delete the volumes while it is there",
                volumes.len(),
                named(volumes[0])
            )
        })
        .collect()
}

/// The stored volumes whose group lies outside the range that the
/// configuration has now. The helper gives such a volume to nobody.
fn groups_outside(config: &HubConfig, stored: &[Volume]) -> Vec<String> {
    let mut lines = Vec::new();
    for volume in stored {
        let Some(group) = volume.group_id else {
            continue;
        };
        // Only a volume of a `podman` entry names its backend.
        let (key, range): (String, Option<IdRange>) = if let Some(name) = &volume.backend {
            let entry = config.backends.iter().find(|entry| entry.name == *name);
            // Of an entry that is gone nothing is known; the volume is kept.
            let Some(podman) = entry.and_then(|entry| entry.podman_settings()) else {
                continue;
            };
            let range = podman.volume_group_ids().ok();
            (
                format!("`volume_gids` of backend `{name}`"),
                range.map(|(first, last)| [first, last]),
            )
        } else {
            (
                "`isolation.volume_gids`".to_owned(),
                config.isolation.volume_gids,
            )
        };
        if range.is_some_and(|[first, last]| (i64::from(first)..=i64::from(last)).contains(&group))
        {
            continue;
        }
        let now = range.map_or_else(
            || "is not set".to_owned(),
            |[first, last]| format!("is {first} to {last}"),
        );
        lines.push(format!(
            "the volume {} has the group {group}, and {key} {now}: no space can mount it. Set a \
             range that holds {group} again",
            named(volume)
        ));
    }
    lines
}

/// The runtime user of each `podman` entry, by the entry's name.
fn podman_users(config: &HubConfig) -> BTreeMap<String, String> {
    config
        .backends
        .iter()
        .filter_map(|entry| {
            let user = entry.podman_settings()?.runtime_user.clone();
            Some((entry.name.clone(), user))
        })
        .collect()
}

/// The files of this host that say which group ids are in use, and the
/// runtime user of each `podman` entry.
struct Host {
    group: String,
    passwd: String,
    subgid: String,
    podman: BTreeMap<String, String>,
}

impl Host {
    async fn read(podman: BTreeMap<String, String>) -> Result<Host, String> {
        let read = |path: &'static str| async move {
            match tokio::fs::read_to_string(path).await {
                Ok(text) => Ok(text),
                // A host without subordinate ids need not have the file.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
                Err(e) => Err(format!(
                    "{path} cannot be read ({e}), so `isolation.volume_gids` was not compared \
                     with it; let the user who runs `check` read it"
                )),
            }
        };
        Ok(Host {
            group: read("/etc/group").await?,
            passwd: read("/etc/passwd").await?,
            subgid: read("/etc/subgid").await?,
            podman,
        })
    }

    /// What the range meets, each as the middle of a sentence.
    fn meets(&self, [first, last]: IdRange) -> Vec<String> {
        let within = |id: u32| (first..=last).contains(&id);
        let mut met = Vec::new();
        let mut groups = BTreeSet::new();
        for line in self.group.lines() {
            let mut fields = line.split(':');
            let (Some(name), Some(id)) = (fields.next(), fields.nth(1)) else {
                continue;
            };
            if let Some(id) = id.parse().ok().filter(|id| within(*id)) {
                groups.insert(id);
                met.push(format!("the group `{}` ({id}) of this host", shown(name)));
            }
        }
        let mut uids = BTreeMap::new();
        for line in self.passwd.lines() {
            let fields: Vec<&str> = line.split(':').collect();
            let [name, _, uid, gid, ..] = fields[..] else {
                continue;
            };
            uids.insert(name, uid);
            // One that has a line in /etc/group is said already.
            if let Some(id) = gid.parse().ok().filter(|id| within(*id))
                && groups.insert(id)
            {
                met.push(format!(
                    "the first group ({id}) of the account `{}`",
                    shown(name)
                ));
            }
        }
        for line in self.subgid.lines() {
            let fields: Vec<&str> = line.trim().split(':').collect();
            let [who, start, count] = fields[..] else {
                continue;
            };
            let (Ok(start), Ok(count)) = (start.parse::<u64>(), count.parse::<u64>()) else {
                continue;
            };
            let end = start.saturating_add(count);
            if count == 0 || start > u64::from(last) || end <= u64::from(first) {
                continue;
            }
            // The ids of a rootless container are those of its user here.
            let entries: Vec<String> = self
                .podman
                .iter()
                .filter(|(_, user)| {
                    user.as_str() == who || uids.get(user.as_str()).is_some_and(|uid| *uid == who)
                })
                .map(|(entry, _)| format!("`{entry}`"))
                .collect();
            let whose = if entries.is_empty() {
                String::new()
            } else {
                format!(
                    ", the ids of the containers of backend {}",
                    entries.join(", ")
                )
            };
            met.push(format!(
                "the ids {start} to {} that /etc/subgid gives to `{}`{whose}",
                end - 1,
                shown(who)
            ));
        }
        met
    }
}

fn shown(text: &str) -> String {
    text.escape_debug().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use openseat_exec::backend::VolumeSupport;
    use openseat_store::model::VolumeState;
    use openseat_types::id::{GalaxyId, VolumeId};

    fn config(root: &Path, extra: &str) -> HubConfig {
        HubConfig::parse(&format!(
            "[server]\nhub_host = \"localhost\"\nlisten = \"127.0.0.1:8080\"\n\
             data_dir = \"{0}/data\"\nkeys_dir = \"{0}/keys\"\nallow_insecure_cookies = true\n\
             [content]\nmode = \"subdomain\"\ndomain = \"apps.test\"\n\
             [[interpreters.python]]\nversion = \"3.1\"\npath = \"/nonexistent/python3\"\n\
             {extra}",
            root.display()
        ))
        .unwrap()
    }

    const PROCESS: &str = "[[backends]]\nname = \"testing\"\nkind = \"process\"\ndefault = true\n";
    const UNITS: &str = "[[backends]]\nname = \"units\"\nkind = \"systemd\"\ndefault = true\n";

    fn stored(kind: &str, group: Option<i64>) -> Volume {
        Volume {
            id: VolumeId::new(),
            created_at: 1,
            updated_at: 1,
            revision: 2,
            galaxy_id: GalaxyId::new(),
            name: "shared".into(),
            kind: kind.into(),
            backend: None,
            quota_bytes: 1,
            method: QuotaMethod::Hard,
            shared_writers: false,
            state: VolumeState::Ready,
            group_id: group,
            project_id: None,
            used_bytes: None,
            unshared_files: None,
            measured_at: None,
            delete_after: None,
        }
    }

    async fn said(config: &HubConfig, volumes: Vec<Volume>) -> (String, u32) {
        let (mut out, mut problems) = (String::new(), 0);
        check_volumes(&mut out, config, &[], Ok(volumes), &mut problems).await;
        (out, problems)
    }

    /// The range of the volumes' groups beside everything that has ids on
    /// this host: each that it meets is a problem of its own.
    #[test]
    fn check_finds_a_group_range_that_meets_another() {
        let host = Host {
            group: "root:x:0:\nstaff:x:70010:a,b\nnot a line\nusers:x:100:\n".into(),
            passwd: "root:x:0:0:root:/:/bin/sh\nctr:x:990:70020::/:/bin/false\n\
                     b:x:1001:70010::/:/bin/sh\n"
                .into(),
            subgid: "ctr:100000:65536\nsomeone:200000:65536\n990:300000:65536\nbad:1\n".into(),
            podman: BTreeMap::from([("containers".to_owned(), "ctr".to_owned())]),
        };
        let one = |range: IdRange| {
            let met = host.meets(range);
            assert_eq!(met.len(), 1, "{met:?}");
            met[0].clone()
        };
        assert_eq!(
            one([70_010, 70_019]),
            "the group `staff` (70010) of this host"
        );
        assert_eq!(
            one([70_020, 70_020]),
            "the first group (70020) of the account `ctr`"
        );
        assert_eq!(
            one([265_535, 270_000]),
            "the ids 200000 to 265535 that /etc/subgid gives to `someone`"
        );
        // A container's ids, by the name and by the number of its user.
        for (range, ids) in [
            ([90_000, 100_000], "100000 to 165535"),
            ([310_000, 310_999], "300000 to 365535"),
        ] {
            let met = one(range);
            assert!(met.contains(ids), "{met}");
            assert!(
                met.contains("the containers of backend `containers`"),
                "{met}"
            );
        }
        assert_eq!(host.meets([80_000, 80_999]), Vec::<String>::new());
        assert_eq!(host.meets([165_536, 199_999]), Vec::<String>::new());
        assert_eq!(host.meets([70_000, 100_000]).len(), 3);
    }

    #[tokio::test]
    async fn a_range_that_meets_a_group_of_this_host_is_a_problem_line() {
        // A group that every host has.
        let nogroup = std::fs::read_to_string("/etc/group").unwrap();
        let id = nogroup
            .lines()
            .filter_map(|line| line.split(':').nth(2)?.parse::<u32>().ok())
            .find(|id| *id >= 1000);
        let Some(id) = id else {
            eprintln!("no group of this host has an id above 999: not tried");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let mut config = config(dir.path(), UNITS);
        config.isolation.volume_gids = Some([id, id]);
        let (out, problems) = said(&config, vec![]).await;
        assert!(out.contains("PROBLEM: `isolation.volume_gids`"), "{out}");
        assert!(out.contains("choose a range that nothing"), "{out}");
        assert_eq!(problems, 1, "{out}");
    }

    #[tokio::test]
    async fn an_installation_without_volumes_has_no_line() {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path(), PROCESS);
        assert_eq!(said(&config, vec![]).await, (String::new(), 0));
    }

    /// E1's note: the range was changed under a volume that has a group of
    /// the former one.
    #[tokio::test]
    async fn a_stored_volume_outside_the_range_is_a_problem() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("data/volumes")).unwrap();
        let mut config = config(dir.path(), UNITS);
        config.isolation.volume_gids = Some([3_000_000_000, 3_000_000_999]);
        let inside = stored("systemd", Some(3_000_000_000));
        let (out, problems) = said(&config, vec![inside.clone()]).await;
        assert_eq!(problems, 0, "{out}");
        let outside = stored("systemd", Some(3_000_001_000));
        let (out, problems) = said(&config, vec![inside.clone(), outside.clone()]).await;
        assert_eq!(problems, 1, "{out}");
        assert!(out.contains(&outside.id.to_string()), "{out}");
        assert!(out.contains("range that holds 3000001000"), "{out}");
        config.isolation.volume_gids = None;
        let (out, problems) = said(&config, vec![inside, stored("process", None)]).await;
        assert_eq!(problems, 2, "{out}");
        assert!(out.contains("of the kind `process`, and the conf"), "{out}");
        assert!(out.contains("is not set"), "{out}");
        // Of a `podman` entry, its own range counts.
        config.backends[0].kind = BackendKind::Podman;
        config.backends[0].name = "containers".into();
        let mut volume = stored("podman", Some(61_000));
        volume.backend = Some("containers".into());
        assert_eq!(groups_outside(&config, &[volume.clone()]), [""; 0]);
        volume.group_id = Some(62_000);
        let lines = groups_outside(&config, &[volume]);
        assert!(
            lines[0].contains("`volume_gids` of backend `containers`"),
            "{lines:?}"
        );
    }

    #[tokio::test]
    async fn the_directory_of_the_volumes_is_looked_at() {
        let dir = tempfile::tempdir().unwrap();
        // Links in the path of the test's own directory are none of its.
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("data")).unwrap();
        let mut config = config(&root, PROCESS);
        config.storage.volumes_dir = Some(root.join("volumes"));
        let (out, problems) = said(&config, vec![]).await;
        assert!(
            out.contains("PROBLEM: `storage.volumes_dir` is not there: make"),
            "{out}"
        );
        assert_eq!(problems, 1, "{out}");
        let (out, problems) = said(&config, vec![stored("process", None)]).await;
        assert!(
            out.contains("has 1 volume(s) in it: mount its file system"),
            "{out}"
        );
        assert_eq!(problems, 1, "{out}");

        std::fs::write(root.join("volumes"), "x").unwrap();
        let (out, problems) = said(&config, vec![]).await;
        assert!(
            out.contains("PROBLEM: the volumes' directory is not a directory"),
            "{out}"
        );
        assert_eq!(problems, 1, "{out}");

        std::fs::remove_file(root.join("volumes")).unwrap();
        std::fs::create_dir(root.join("volumes")).unwrap();
        let (out, problems) = said(&config, vec![]).await;
        assert_eq!(problems, 0, "{out}");
        assert!(out.contains("warning: the volumes are on the same file system as the data"));
        assert!(out.contains("  file system: "), "{out}");

        std::os::unix::fs::symlink(root.join("volumes"), root.join("link")).unwrap();
        config.storage.volumes_dir = Some(root.join("link"));
        let (out, problems) = said(&config, vec![]).await;
        assert!(out.contains("is a symbolic link"), "{out}");
        assert_eq!(problems, 1, "{out}");

        // The default is made with the first volume.
        config.storage.volumes_dir = None;
        config.storage.measured_quotas = true;
        let (out, problems) = said(&config, vec![]).await;
        assert!(out.contains("is made with the first volume"), "{out}");
        assert_eq!(problems, 0, "{out}");
    }

    /// Volumes that are stored, with a backend that keeps none now, does not
    /// answer or is not configured any more; and without any that is stored.
    #[tokio::test]
    async fn stored_volumes_without_a_backend_that_keeps_them_are_a_problem() {
        use openseat_exec::fake::FakeBackend;
        use std::sync::Arc;
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("data/volumes")).unwrap();
        let mut config = config(dir.path(), UNITS);
        config.storage.measured_quotas = true;
        let fake = FakeBackend::new();
        let made: Vec<Made> = vec![(config.backends[0].clone(), Arc::new(fake.clone()))];
        let ask = async |config: &HubConfig, stored: Vec<Volume>| {
            let (mut out, mut problems) = (String::new(), 0);
            let by = (&Looks::of_process(), Duration::from_millis(300));
            check_volumes_by(by, &mut out, config, &made, Ok(stored), &mut problems).await;
            (out, problems)
        };
        let one = || vec![stored("systemd", Some(5))];
        config.isolation.volume_gids = None;
        // Its group is a problem of its own.
        let (out, problems) = ask(&config, one()).await;
        assert_eq!(problems, 1, "{out}");

        fake.set_volume_support(VolumeSupport::none("no helper"));
        let (out, problems) = ask(&config, one()).await;
        assert_eq!(problems, 2, "{out}");
        let says = "PROBLEM: backend `units` has no volumes now, and keeps 1 volume(s)";
        assert!(out.contains(says), "{out}");
        assert_eq!(ask(&config, vec![]).await.1, 0);

        fake.hold_volume_call("volume_support", true);
        let (out, problems) = ask(&config, one()).await;
        assert_eq!(problems, 2, "{out}");
        assert!(
            out.contains("PROBLEM: backend `units` does not answer"),
            "{out}"
        );
        assert_eq!(ask(&config, vec![]).await.1, 0);
        fake.hold_volume_call("volume_support", false);

        let mut gone = stored("podman", Some(61_000));
        gone.backend = Some("containers".into());
        fake.set_volume_support(VolumeSupport {
            volumes: true,
            hard_quota: true,
            reason: None,
        });
        let (out, problems) = ask(&config, vec![gone]).await;
        assert_eq!(problems, 1, "{out}");
        assert!(
            out.contains("of a backend `containers` of the kind `podman`"),
            "{out}"
        );
        assert!(out.contains("`[[backends]]` entry back"), "{out}");
    }

    #[tokio::test]
    async fn a_file_system_that_hangs_costs_a_line() {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path(), PROCESS);
        let looks = Looks::new(Duration::from_millis(200));
        looks
            .threads()
            .set_before(|| std::thread::sleep(Duration::from_secs(3)));
        let (mut out, mut problems) = (String::new(), 0);
        let stored = Ok(vec![stored("process", None)]);
        let began = std::time::Instant::now();
        let by = (&looks, SUPPORT_LIMIT);
        check_volumes_by(by, &mut out, &config, &[], stored, &mut problems).await;
        assert!(began.elapsed() < Duration::from_secs(3), "it waited");
        assert_eq!(problems, 1, "{out}");
        assert!(out.contains("directory does not answer"), "{out}");
    }

    #[test]
    fn a_link_is_looked_for_where_the_helper_follows_none() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("real/inner")).unwrap();
        std::os::unix::fs::symlink(root.join("real"), root.join("data")).unwrap();
        // The data directory itself may be reached through a link.
        let data = root.join("data");
        assert_eq!(first_link(&data.join("inner/volumes"), &data), None);
        assert_eq!(
            first_link(&data.join("inner"), Path::new("/elsewhere")),
            Some(data.clone())
        );
        std::os::unix::fs::symlink(root.join("real/inner"), root.join("real/volumes")).unwrap();
        assert_eq!(
            first_link(&data.join("volumes"), &data),
            Some(data.join("volumes"))
        );
    }

    #[test]
    fn a_disk_of_one_host_beside_a_shared_data_directory_is_warned_of() {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path(), PROCESS);
        let mount = |kind: &str| Some(MountFacts::from_parts("/m".into(), kind, "rw", "rw"));
        let looked = |data: &str, volumes: &str| Looked {
            there: true,
            is_dir: true,
            mount: mount(volumes),
            data_mount: mount(data),
            ..Looked::default()
        };
        let warned = |found: &Looked| {
            directory_lines(&config, found, 0)
                .iter()
                .any(|(problem, text)| !problem && text.contains("put `storage.volumes_dir` on"))
        };
        assert!(warned(&looked("nfs4", "xfs")));
        assert!(!warned(&looked("nfs4", "nfs4")));
        assert!(!warned(&looked("xfs", "xfs")));
    }

    #[test]
    fn a_backend_says_which_quotas_it_keeps_and_what_to_change() {
        let hard = VolumeSupport {
            volumes: true,
            hard_quota: true,
            reason: None,
        };
        let measured = VolumeSupport {
            hard_quota: false,
            reason: Some("mount it with `prjquota`".into()),
            ..hard.clone()
        };
        assert!(support_text(&hard, false).contains("enforces"));
        let accepted = support_text(&measured, true);
        assert!(accepted.contains("only measured") && accepted.contains("prjquota"));
        let refused = support_text(&measured, false);
        assert!(refused.contains("no volume can be made"), "{refused}");
        assert!(refused.contains("storage.measured_quotas = true") && refused.contains("prjquota"));
        let none = support_text(&VolumeSupport::none("the helper does not answer"), true);
        assert_eq!(none, "no volumes now: the helper does not answer");
    }
}
