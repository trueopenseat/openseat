//! The gate of the sweep of pods without a row, on the Hub's side (stage
//! 6, piece 6.1-D1; C35).
//!
//! A backend whose instances are pods deletes a pod that carries the
//! Hub's labels and has no row. After a restore, a move or a hand-copied
//! database file, rows are missing for pods that run, so that deletion is
//! off after every start until two things hold. The first is here: the
//! database is the one the Hub that stopped last wrote. That Hub leaves a
//! mark at its orderly stop, in the database and in a file of the data
//! directory, and a start compares the two and clears both. The second is
//! the kind's: its first complete list finds a row for every pod.
//!
//! Where a pod has no row, nothing is deleted until the operator says
//! what the pods are, with `openseat-hub backend sweep <name>`, run while
//! the Hub is stopped: `--list` shows them and changes nothing, and
//! `--stop-unknown` or `--leave-unknown` decides. The command's word
//! stands in for the mark of a clean stop at the next start, and is kept
//! as the mark is: one value in the database and in a file of the data
//! directory, compared and cleared by the start. A database restored
//! from a backup taken after the command has no file that matches, so it
//! does not carry the word; and a pod without a row at the first complete
//! list keeps the sweep off whatever the word says.

use openseat_exec::kinds;
use openseat_exec::remote::cluster::Cluster;
use openseat_exec::remote::machine::{SweepStart, UnknownPod, unknown_pods};
use openseat_store::HubStore;
use openseat_store::repo::RemoteRepo;
use openseat_types::config::HubConfig;
use openseat_types::paths::Layout;
use openseat_types::remote::RemoteSweep;
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

/// The file of a backend's mark in the data directory: outside the
/// database, so that a database file put in place of another does not
/// bring a mark that matches.
pub fn mark_file(layout: &Layout, backend: &str) -> PathBuf {
    layout.data_dir().join(format!("clean_stop.{backend}"))
}

/// The file of the operator's word for a backend, beside the mark's and
/// for the same reason.
pub fn allowed_file(layout: &Layout, backend: &str) -> PathBuf {
    layout.data_dir().join(format!("sweep_allowed.{backend}"))
}

/// Writes `value` as the whole content of `file` so that the file holds
/// either what it held or `value`, and holds it after a loss of power: a
/// temporary name in the same directory, synchronized, renamed over the
/// file, and the directory synchronized.
fn write_whole(file: &Path, value: &str) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let dir = file
        .parent()
        .ok_or_else(|| std::io::Error::other("the file has no directory"))?;
    let name = file
        .file_name()
        .ok_or_else(|| std::io::Error::other("the file has no name"))?;
    let mut temporary = name.to_owned();
    temporary.push(format!(".{}.tmp", std::process::id()));
    let temporary = dir.join(temporary);
    let _ = std::fs::remove_file(&temporary);
    let written = (|| {
        let mut out = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temporary)?;
        out.write_all(value.as_bytes())?;
        out.sync_all()?;
        std::fs::rename(&temporary, file)?;
        std::fs::File::open(dir)?.sync_all()
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    written
}

/// Whether the value in the database is the one in the file: both there,
/// not empty, and equal.
fn matches(inside: Option<&str>, file: &Path) -> bool {
    let outside = std::fs::read_to_string(file).ok();
    match (inside, &outside) {
        (Some(inside), Some(outside)) => !inside.is_empty() && inside == outside.trim(),
        _ => false,
    }
}

fn remove(file: &Path, what: &str) -> Result<(), String> {
    match std::fs::remove_file(file) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!(
            "{what}, {}, cannot be removed: {e}",
            file.display()
        )),
    }
}

/// A new mark, or none where the system gives no random bytes: a stop
/// without a mark keeps the next start's sweep shut.
fn random_mark() -> Option<String> {
    use std::io::Read;
    let mut bytes = [0u8; 16];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut file| file.read_exact(&mut bytes))
        .ok()?;
    Some(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

fn remote_backends(config: &HubConfig) -> Vec<String> {
    kinds::entries(config)
        .into_iter()
        .filter(|entry| kinds::runs_elsewhere(entry))
        .map(|entry| entry.name.clone())
        .collect()
}

/// What a start knows of each remote backend's sweep, read once: whether
/// the last stop's mark in the database is the one in the data directory,
/// whether the operator's word in the database is the one in the data
/// directory, and which pods the operator left. The mark and the word are
/// used up by this start: both are cleared, in both places, before
/// anything is made, so that a start after a crash begins with the sweep
/// shut.
pub async fn at_start(
    store: &HubStore,
    layout: &Layout,
    config: &HubConfig,
) -> Result<BTreeMap<String, SweepStart>, String> {
    let mut starts = BTreeMap::new();
    for backend in remote_backends(config) {
        let recorded = store.remote_sweep(&backend).await.map_err(|e| {
            format!("the record of the backend `{backend}`'s sweep cannot be read: {e}")
        })?;
        // New to the backend: no mark or word was ever recorded for it
        // (a stop and the operator's command each leave its row), and no
        // row of it, closed ones included, is held.
        let fresh = recorded.is_none()
            && store
                .remote_instances(Some(&backend), false)
                .await
                .map_err(|e| format!("the rows of the backend `{backend}` cannot be read: {e}"))?
                .is_empty();
        let recorded = recorded.unwrap_or_else(|| RemoteSweep {
            backend: backend.clone(),
            ..RemoteSweep::default()
        });
        let file = mark_file(layout, &backend);
        let word = allowed_file(layout, &backend);
        let clean_stop = matches(recorded.clean_stop.as_deref(), &file);
        let allowed = matches(recorded.allowed.as_deref(), &word);
        // Cleared first, the files before the row: a start that ends here
        // leaves no pair that matches.
        remove(&file, "the mark of the last stop")?;
        remove(&word, "the operator's word for the sweep")?;
        if recorded.clean_stop.is_some() || recorded.allowed.is_some() {
            store
                .set_remote_sweep(&RemoteSweep {
                    backend: backend.clone(),
                    clean_stop: None,
                    allowed: None,
                    left: recorded.left.clone(),
                })
                .await
                .map_err(|e| {
                    format!("the record of the backend `{backend}`'s sweep cannot be written: {e}")
                })?;
        }
        starts.insert(
            backend,
            SweepStart {
                clean_stop,
                allowed,
                left: recorded.left,
                fresh,
            },
        );
    }
    Ok(starts)
}

/// The mark of an orderly stop, for every remote backend: one new value,
/// in the database and in the data directory. Called when nothing starts
/// an instance any more. A stop that cannot write it is a stop without a
/// mark, and the next start keeps the sweep shut.
pub async fn at_stop(store: &HubStore, layout: &Layout, config: &HubConfig) {
    for backend in remote_backends(config) {
        let Some(mark) = random_mark() else {
            tracing::warn!(backend, "the mark of this stop was not written");
            continue;
        };
        let left = match store.remote_sweep(&backend).await {
            Ok(row) => row.map(|r| r.left).unwrap_or_default(),
            Err(e) => {
                tracing::warn!(backend, error = %e, "the mark of this stop was not written");
                continue;
            }
        };
        let row = RemoteSweep {
            backend: backend.clone(),
            clean_stop: Some(mark.clone()),
            allowed: None,
            left,
        };
        if let Err(e) = store.set_remote_sweep(&row).await {
            tracing::warn!(backend, error = %e, "the mark of this stop was not written");
            continue;
        }
        if let Err(e) = write_whole(&mark_file(layout, &backend), &mark) {
            tracing::warn!(backend, error = %e, "the mark of this stop was not written");
        }
    }
}

/// What the operator says of the pods without a row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unknown {
    /// Show them, and change nothing: the first step.
    List,
    /// Delete them: nothing of this installation needs them.
    Stop,
    /// Leave them running, and never delete them for having no row.
    Leave,
}

impl Unknown {
    fn flag(self) -> &'static str {
        match self {
            Unknown::List => "--list",
            Unknown::Stop => "--stop-unknown",
            Unknown::Leave => "--leave-unknown",
        }
    }
}

/// How long ago `created_ms` was, as an operator reads it.
fn age(created_ms: i64, now_ms: i64) -> String {
    if created_ms <= 0 {
        return "of unknown age".to_owned();
    }
    let seconds = (now_ms - created_ms).max(0) / 1000;
    let (days, hours, minutes) = (seconds / 86_400, seconds / 3600 % 24, seconds / 60 % 60);
    if days > 0 {
        format!("{days}d{hours}h old")
    } else if hours > 0 {
        format!("{hours}h{minutes}m old")
    } else if minutes > 0 {
        format!("{minutes}m old")
    } else {
        format!("{seconds}s old")
    }
}

/// A pod without a row, as the command names it: its name, its UID, its
/// age and its labels, which say what it was made for.
fn described(pod: &UnknownPod, now_ms: i64) -> String {
    let labels: Vec<String> = pod.labels.iter().map(|(k, v)| format!("{k}={v}")).collect();
    format!(
        "{} (uid {}), {}, labels: {}",
        pod.name,
        pod.uid,
        age(pod.created_ms, now_ms),
        if labels.is_empty() {
            "none".to_owned()
        } else {
            labels.join(", ")
        }
    )
}

/// `backend sweep` on an open database and a cluster: lists the pods with
/// the Hub's labels completely and names those that no row names, each
/// with its age and its labels. `Unknown::List` ends there. Otherwise it
/// stops or leaves them and gives the operator's word for the next start,
/// in the database and in the data directory. Says what it did, pod by
/// pod. Nothing is changed unless the list was complete, and the word is
/// given only when every pod could be dealt with.
pub async fn sweep_in(
    store: &HubStore,
    layout: &Layout,
    cluster: &dyn Cluster,
    installation: &str,
    backend: &str,
    unknown: Unknown,
) -> Result<String, String> {
    let listed = cluster
        .list(installation, backend)
        .await
        .map_err(|e| format!("the pods of the backend `{backend}` cannot be listed: {e}"))?;
    if !listed.complete {
        return Err(format!(
            "the list of the backend `{backend}`'s pods was not complete, so nothing was \
             changed; run the command again"
        ));
    }
    let rows = store
        .remote_instances(Some(backend), false)
        .await
        .map_err(|e| format!("the rows of the backend `{backend}` cannot be read: {e}"))?;
    let recorded = store
        .remote_sweep(backend)
        .await
        .map_err(|e| format!("the record of the backend `{backend}`'s sweep cannot be read: {e}"))?
        .unwrap_or_else(|| RemoteSweep {
            backend: backend.to_owned(),
            ..RemoteSweep::default()
        });
    let pods: Vec<UnknownPod> = unknown_pods(&listed.pods, &rows, &recorded.left);
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64);
    let mut out = String::new();
    let _ = writeln!(
        out,
        "The backend `{backend}` has {} pod(s) with this installation's labels; {} of them \
         have no row in the database.",
        listed.pods.len(),
        pods.len()
    );
    if unknown == Unknown::List {
        for pod in &pods {
            let _ = writeln!(out, "  {}", described(pod, now_ms));
        }
        let kept = listed
            .pods
            .iter()
            .filter(|p| recorded.left.contains(&p.uid))
            .count();
        if kept > 0 {
            let _ = writeln!(
                out,
                "{kept} more pod(s) without a row were left by an earlier `--leave-unknown` \
                 and are never deleted for having none."
            );
        }
        let _ = writeln!(
            out,
            "Nothing was changed. `openseat-hub backend sweep {backend} --stop-unknown` \
             deletes the pods named above; `--leave-unknown` leaves them running for good. \
             Either turns the sweep of pods without a row on for the next start of the Hub."
        );
        return Ok(out);
    }
    let mut left = recorded.left.clone();
    // Only the pods the cluster still has are remembered as left.
    left.retain(|uid| listed.pods.iter().any(|p| &p.uid == uid));
    let mut failed = 0usize;
    for pod in &pods {
        let named = described(pod, now_ms);
        match unknown {
            Unknown::Stop => match cluster.delete(&pod.name, Some(&pod.uid)).await {
                Ok(()) => {
                    let _ = writeln!(out, "  stopped {named}");
                }
                Err(e) => {
                    failed += 1;
                    let _ = writeln!(out, "  NOT stopped {named}: {e}");
                }
            },
            Unknown::Leave | Unknown::List => {
                left.push(pod.uid.clone());
                let _ = writeln!(out, "  left {named}");
            }
        }
    }
    if failed > 0 {
        return Err(format!(
            "{out}{failed} pod(s) could not be stopped, so the sweep stays off; run the \
             command again"
        ));
    }
    // The word, as the mark of a stop is kept: the row first, then the
    // file. A command that ends between the two has given no word.
    let Some(word) = random_mark() else {
        return Err(format!(
            "{out}the system gave no random bytes, so the sweep stays off; run the command \
             again"
        ));
    };
    // The record and the word are changes of the installation too: they
    // wait for the gate of `hub.lock` as the stops did.
    openseat_types::fence::check_installed().map_err(|shut| {
        format!("{out}the sweep could not be turned on: {shut}; run the command again")
    })?;
    store
        .set_remote_sweep(&RemoteSweep {
            backend: backend.to_owned(),
            clean_stop: recorded.clean_stop,
            allowed: Some(word.clone()),
            left,
        })
        .await
        .map_err(|e| format!("{out}the sweep could not be turned on: {e}"))?;
    let file = allowed_file(layout, backend);
    openseat_types::fence::check_installed().map_err(|shut| {
        format!("{out}the sweep could not be turned on: {shut}; run the command again")
    })?;
    write_whole(&file, &word).map_err(|e| {
        format!(
            "{out}the sweep could not be turned on: {} cannot be written: {e}",
            file.display()
        )
    })?;
    let _ = writeln!(
        out,
        "The sweep of pods without a row is on from the next start of the Hub, unless that \
         start finds a pod without a row again. Start the Hub."
    );
    Ok(out)
}

/// `openseat-hub backend sweep <name> --list|--stop-unknown|--leave-unknown`
/// (C35), run while the Hub is stopped, where the Hub runs. Returns what
/// to print.
pub async fn sweep_offline(
    config: &HubConfig,
    name: &str,
    unknown: Unknown,
) -> Result<String, String> {
    sweep_offline_with(config, name, unknown, |_| {}).await
}

/// [`sweep_offline`] with a hook that is given the gate of `hub.lock` once
/// the lock is taken and before anything is asked of the cluster: a test
/// shuts the gate there (`Fence::lose`). A sweep that only lists takes no
/// lock and never calls it.
pub async fn sweep_offline_with(
    config: &HubConfig,
    name: &str,
    unknown: Unknown,
    after_lock: impl FnOnce(&openseat_types::fence::Fence),
) -> Result<String, String> {
    let command = format!("openseat-hub backend sweep {name} {}", unknown.flag());
    let entry = kinds::entries(config)
        .into_iter()
        .find(|entry| entry.name == name)
        .ok_or_else(|| format!("`[[backends]]` has no backend `{name}`"))?;
    let layout = crate::config::layout(config);
    crate::listener::install_crypto_provider();
    if !kinds::runs_elsewhere(entry) {
        return Err(format!(
            "the backend `{name}` is of kind `{}`, which has no pods to sweep: the command is \
             for a backend whose instances are pods of a cluster",
            entry.kind.as_str()
        ));
    }
    // C89: a sweep that can change something (stop pods, or write the word
    // that leaves them) is done by no process beside a Hub: it takes
    // `hub.lock` exclusive, without waiting, and is refused with the
    // holder's words while another Hub holds it. `--list` only reads.
    let lock = match unknown {
        Unknown::List => None,
        Unknown::Stop | Unknown::Leave => {
            let lock = crate::hub_lock::HubLock::take(
                layout.data_dir(),
                &crate::hub_lock::Scope::Installation,
                crate::hub_lock::Mode::Exclusive,
                &crate::database::holder(&command),
                crate::startup::end_on_lost_lock(),
            )
            .map_err(|why| format!("{command} changes things and is refused: {why}"))?;
            openseat_types::fence::install(lock.fence());
            after_lock(lock.fence());
            Some(lock)
        }
    };
    // The client of the cluster carries the lock's gate, as the Hub's does:
    // a change it sends begins only within 20 s of the lock's last
    // confirmation and is cut to end inside them.
    let fence = lock.as_ref().map(|lock| lock.fence().clone());
    let Some(cluster) =
        kinds::remote_cluster(entry, &layout, &config.server.keys_dir, None, fence)?
    else {
        return Err(format!(
            "the backend `{name}` has no pods to sweep: the command is for a backend whose \
             instances are pods of a cluster"
        ));
    };
    let held = crate::backend_records::open_store(config, &command).await?;
    let done = match held.store.installation_id().await {
        Ok(installation) => {
            sweep_in(
                &held.store,
                &layout,
                &*cluster,
                &installation,
                name,
                unknown,
            )
            .await
        }
        Err(e) => Err(format!("the installation's id cannot be read: {e}")),
    };
    held.finish().await;
    drop(lock);
    done
}
