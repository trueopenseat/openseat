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
//! what the pods are, with `openseat-hub backend sweep <name>
//! --stop-unknown` or `--leave-unknown`, run while the Hub is stopped.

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
use std::path::PathBuf;

/// The file of a backend's mark in the data directory: outside the
/// database, so that a database file put in place of another does not
/// bring a mark that matches.
pub fn mark_file(layout: &Layout, backend: &str) -> PathBuf {
    layout.data_dir().join(format!("clean_stop.{backend}"))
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
/// whether the operator allowed the sweep, and which pods the operator
/// left. The mark and the operator's word are used up by this start: both
/// are cleared before anything is made, so that a start after a crash
/// begins with the sweep shut.
pub async fn at_start(
    store: &HubStore,
    layout: &Layout,
    config: &HubConfig,
) -> Result<BTreeMap<String, SweepStart>, String> {
    let mut starts = BTreeMap::new();
    for backend in remote_backends(config) {
        let recorded = store
            .remote_sweep(&backend)
            .await
            .map_err(|e| {
                format!("the record of the backend `{backend}`'s sweep cannot be read: {e}")
            })?
            .unwrap_or_else(|| RemoteSweep {
                backend: backend.clone(),
                ..RemoteSweep::default()
            });
        let file = mark_file(layout, &backend);
        let left_outside = std::fs::read_to_string(&file).ok();
        let clean_stop = match (&recorded.clean_stop, &left_outside) {
            (Some(inside), Some(outside)) => !inside.is_empty() && inside == outside.trim(),
            _ => false,
        };
        // Cleared first, the file before the row: a start that ends here
        // leaves no pair that matches.
        match std::fs::remove_file(&file) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(format!(
                    "the mark of the last stop, {}, cannot be removed: {e}",
                    file.display()
                ));
            }
        }
        if recorded.clean_stop.is_some() || recorded.allowed {
            store
                .set_remote_sweep(&RemoteSweep {
                    backend: backend.clone(),
                    clean_stop: None,
                    allowed: false,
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
                allowed: recorded.allowed,
                left: recorded.left,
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
            allowed: false,
            left,
        };
        if let Err(e) = store.set_remote_sweep(&row).await {
            tracing::warn!(backend, error = %e, "the mark of this stop was not written");
            continue;
        }
        if let Err(e) = std::fs::write(mark_file(layout, &backend), &mark) {
            tracing::warn!(backend, error = %e, "the mark of this stop was not written");
        }
    }
}

/// What the operator says of the pods without a row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unknown {
    /// Delete them: nothing of this installation needs them.
    Stop,
    /// Leave them running, and never delete them for having no row.
    Leave,
}

/// `backend sweep` on an open database and a cluster: lists the pods with
/// the Hub's labels completely, stops or leaves those that no row names,
/// and allows the sweep for the next start. Says what it did, pod by pod.
/// Nothing is changed unless the list was complete and every pod could be
/// dealt with.
pub async fn sweep_in(
    store: &HubStore,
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
    let mut out = String::new();
    let _ = writeln!(
        out,
        "The backend `{backend}` has {} pod(s) with this installation's labels; {} of them \
         have no row in the database.",
        listed.pods.len(),
        pods.len()
    );
    let mut left = recorded.left.clone();
    // Only the pods the cluster still has are remembered as left.
    left.retain(|uid| listed.pods.iter().any(|p| &p.uid == uid));
    let mut failed = 0usize;
    for pod in &pods {
        match unknown {
            Unknown::Stop => match cluster.delete(&pod.name, Some(&pod.uid)).await {
                Ok(()) => {
                    let _ = writeln!(out, "  stopped {} (uid {})", pod.name, pod.uid);
                }
                Err(e) => {
                    failed += 1;
                    let _ = writeln!(out, "  NOT stopped {} (uid {}): {e}", pod.name, pod.uid);
                }
            },
            Unknown::Leave => {
                left.push(pod.uid.clone());
                let _ = writeln!(out, "  left {} (uid {})", pod.name, pod.uid);
            }
        }
    }
    if failed > 0 {
        return Err(format!(
            "{out}{failed} pod(s) could not be stopped, so the sweep stays off; run the \
             command again"
        ));
    }
    store
        .set_remote_sweep(&RemoteSweep {
            backend: backend.to_owned(),
            clean_stop: recorded.clean_stop,
            allowed: true,
            left,
        })
        .await
        .map_err(|e| format!("{out}the sweep could not be turned on: {e}"))?;
    let _ = writeln!(
        out,
        "The sweep of pods without a row is on from the next start of the Hub. Start the Hub."
    );
    Ok(out)
}

/// `openseat-hub backend sweep <name> --stop-unknown|--leave-unknown`
/// (C35), run while the Hub is stopped, where the Hub runs. Returns what
/// to print.
pub async fn sweep_offline(
    config: &HubConfig,
    name: &str,
    unknown: Unknown,
) -> Result<String, String> {
    let flag = match unknown {
        Unknown::Stop => "--stop-unknown",
        Unknown::Leave => "--leave-unknown",
    };
    let command = format!("openseat-hub backend sweep {name} {flag}");
    let entry = kinds::entries(config)
        .into_iter()
        .find(|entry| entry.name == name)
        .ok_or_else(|| format!("`[[backends]]` has no backend `{name}`"))?;
    let layout = crate::config::layout(config);
    crate::listener::install_crypto_provider();
    let Some(cluster) = kinds::remote_cluster(entry, &layout, None)? else {
        return Err(format!(
            "the backend `{name}` is of kind `{}`, which has no pods to sweep: the command is \
             for a backend whose instances are pods of a cluster",
            entry.kind.as_str()
        ));
    };
    let held = crate::backend_records::open_store(config, &command).await?;
    let done = match held.store.installation_id().await {
        Ok(installation) => sweep_in(&held.store, &*cluster, &installation, name, unknown).await,
        Err(e) => Err(format!("the installation's id cannot be read: {e}")),
    };
    held.finish().await;
    done
}
