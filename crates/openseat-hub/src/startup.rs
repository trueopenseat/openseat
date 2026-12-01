//! Starting the Hub, in a fixed order: configuration, layout version,
//! migrations, keys, content types, backend and capability check,
//! clean-up of what a stopped Hub left, adoption, listeners.

use crate::listener::{self, Server};
use crate::state::{
    App, BackendConnector, BackendHandle, StoreResolver, established_text, now_ms, warnings,
};
use crate::{api, config, shutdown};
use openseat_auth::Auth;
use openseat_deploy::{Deployer, Parts};
use openseat_dispatch::{DispatchOptions, Dispatcher, SystemClock, WantedSpec};
use openseat_exec::DynBackend;
use openseat_exec::logs::instance_log;
use openseat_exec::process::{DEFAULT_MAX_LOG_BYTES, ProcessBackend};
use openseat_exec::systemd::SystemdBackend;
use openseat_exec::systemd::helper_client::HelperClient;
use openseat_proxy::{ProxyConfig, ProxyService};
use openseat_secrets::Keys;
use openseat_store::repo::SpaceRepo;
use openseat_store::sqlite::{EventWriter, SqliteStore};
use openseat_telemetry::{LineAttributes, LogTail, LogTailConfig, Metrics, StartAt};
use openseat_types::config::{BackendKind, HubConfig};
use openseat_types::event::EventSink;
use openseat_types::helper_protocol::HELPER_SOCKET;
use openseat_types::id::{InstanceId, SpaceId};
use openseat_types::paths::{LAYOUT_VERSION, Layout};
use openseat_types::ports::Signer;
use std::collections::{HashMap, HashSet};
use std::os::unix::fs::DirBuilderExt;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;

/// How often the clean-up runs.
const HOUSEKEEPING: Duration = Duration::from_secs(60 * 60);
/// How long to wait before adoption is tried again after it failed.
const ADOPT_RETRY: Duration = Duration::from_secs(10);
/// How often the instances are looked at for log files to export.
const LOG_EXPORT_POLL: Duration = Duration::from_secs(2);
/// How many rotated generations of an instance log are kept.
const LOG_GENERATIONS: u32 = 3;

fn private_dir(path: &Path) -> Result<(), String> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .map_err(|e| {
            format!(
                "cannot create the directory {}: {e}. Create it and give it to the Hub's user.",
                path.display()
            )
        })
}

/// Creates the data directory where it is absent, and checks that what is
/// there was written for this release's layout.
pub fn ensure_layout(layout: &Layout) -> Result<(), String> {
    private_dir(layout.data_dir())?;
    let file = layout.layout_version_file();
    match std::fs::read_to_string(&file) {
        Ok(text) => match text.trim().parse::<u32>() {
            Ok(LAYOUT_VERSION) => Ok(()),
            Ok(found) if found > LAYOUT_VERSION => Err(format!(
                "the data directory {} has layout version {found}, and this release knows \
                 {LAYOUT_VERSION}: it was written by a newer release. Install that release, or \
                 restore the backup taken before the upgrade.",
                layout.data_dir().display()
            )),
            _ => Err(format!(
                "{} does not hold a layout version this release can use (`{}`). Restore it \
                 from a backup; the first release writes `{LAYOUT_VERSION}`.",
                file.display(),
                text.trim()
            )),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // A new data directory. The database is made here, empty, so
            // that it is the Hub's alone whatever umask the operator's
            // shell has: SQLite would create it readable by others, and
            // gives its side files the mode of the database.
            private_file(&layout.database(), b"")?;
            private_file(&file, format!("{LAYOUT_VERSION}\n").as_bytes())
        }
        Err(e) => Err(format!("cannot read {}: {e}", file.display())),
    }
}

/// Creates a file with mode 0600 where none exists, and writes `content`
/// to it. An existing file is left as it is.
fn private_file(path: &Path, content: &[u8]) -> Result<(), String> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let made = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path);
    match made {
        Ok(mut file) => file
            .write_all(content)
            .map_err(|e| format!("cannot write {}: {e}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(format!("cannot create {}: {e}", path.display())),
    }
}

/// Has the systemd backend test, through the helper's probe units, which
/// protections this host really provides. Until that has succeeded the
/// backend declares every protection missing. Returns the single attempts,
/// or why the host could not be probed. A `process` backend has nothing
/// to establish.
pub async fn establish(
    handle: &BackendHandle,
) -> Option<Result<Vec<openseat_types::helper_protocol::ProbeCheck>, String>> {
    match handle {
        BackendHandle::Systemd(backend) => Some(backend.establish().await.map_err(|e| e.message)),
        BackendHandle::Process(_) => None,
    }
}

/// How often the probe is tried again while the helper does not answer.
const ESTABLISH_RETRY: std::time::Duration = std::time::Duration::from_secs(30);

/// Probes the host as the Hub starts. A helper that is not running yet
/// does not keep the Hub from serving its API: deployments are refused
/// meanwhile, and the probe is tried again until it has run once.
async fn establish_at_start(handle: &BackendHandle) {
    let Some(Err(why)) = establish(handle).await else {
        return;
    };
    tracing::error!(
        "the host's protections could not be established: {why}. Every deployment is refused \
         until they are; trying again every {} seconds.",
        ESTABLISH_RETRY.as_secs()
    );
    if let BackendHandle::Systemd(backend) = handle {
        let backend = Arc::clone(backend);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(ESTABLISH_RETRY).await;
                if backend.establish().await.is_ok() {
                    tracing::info!("the host's protections have been established");
                    return;
                }
            }
        });
    }
}

/// The backend the configuration names.
pub fn backend(config: &HubConfig, layout: &Layout) -> BackendHandle {
    let builds = config::build_settings(config);
    match config.default_backend().kind {
        BackendKind::Process => BackendHandle::Process(ProcessBackend::new(layout.clone(), builds)),
        BackendKind::Systemd => BackendHandle::Systemd(Arc::new(SystemdBackend::new(
            layout.clone(),
            HelperClient::new(HELPER_SOCKET),
            builds,
        ))),
    }
}

/// Opens the database and the keys and wires every crate together. Must
/// be called inside a tokio runtime. Nothing listens yet, and nothing
/// that a stopped Hub left is touched: see [`recover`].
pub async fn build(config: HubConfig, metrics: Option<Metrics>) -> Result<Arc<App>, String> {
    let layout = config::layout(&config);
    ensure_layout(&layout)?;
    let store = SqliteStore::open(&layout.database(), now_ms())
        .await
        .map_err(|e| format!("{e}. If a Hub is running on this data directory, stop it first."))?;
    let keys = Keys::load_or_create(&config.server.keys_dir).map_err(|e| {
        format!(
            "the keys in {} cannot be used: {e}",
            config.server.keys_dir.display()
        )
    })?;
    let registry = Arc::new(
        config::registry(&config)
            .map_err(|e| format!("the content types cannot be loaded: {}", e.message))?,
    );
    let backend_handle = backend(&config, &layout);
    establish_at_start(&backend_handle).await;
    let backend: Arc<dyn DynBackend> = backend_handle.dynamic();
    let events = EventWriter::start(store.clone());
    let sink: Arc<dyn EventSink> = Arc::new(events.clone());
    let signer: Arc<dyn Signer> = Arc::new(keys.signer());
    let clock = Arc::new(SystemClock::new());
    let dispatcher = Dispatcher::new(
        Arc::clone(&backend),
        clock.clone(),
        Arc::clone(&sink),
        Arc::clone(&signer),
        metrics.clone(),
        DispatchOptions::from_config(&config.dispatch, &config.limits),
    );
    let auth = Auth::new(
        store.clone(),
        Arc::clone(&signer),
        Arc::clone(&sink),
        Arc::new(openseat_auth::SystemClock),
        config::auth_config(&config),
    )
    .map_err(|e| format!("sign-in cannot be set up: {}", e.message))?;
    let deploy_config = config::deploy_config(&config);
    let deployer = Deployer::new(Parts {
        store: Arc::new(store.clone()),
        backend: Arc::clone(&backend),
        environments: backend_handle.environments(),
        dispatcher: dispatcher.clone(),
        registry: Arc::clone(&registry),
        sealer: keys.sealer(),
        events: sink,
        clock,
        metrics: metrics.clone(),
        layout: layout.clone(),
        config: deploy_config.clone(),
    });
    let resolver = Arc::new(StoreResolver::new(
        store.clone(),
        deploy_config,
        config.access.max_stale.as_std(),
    ));
    Ok(Arc::new(App {
        hub_origin: config::hub_origin(&config),
        backend_config: config.default_backend().clone(),
        config,
        layout,
        store,
        events,
        auth,
        deployer,
        dispatcher,
        backend,
        backend_handle,
        registry,
        resolver,
        metrics,
        signer,
        follows: Arc::default(),
    }))
}

/// What answers requests: the API and pages of the Hub host, and the
/// proxy for the hosts of spaces.
pub fn server(app: &Arc<App>) -> Arc<Server> {
    let proxy = ProxyService::new(
        Arc::new(app.dispatcher.clone()),
        Arc::new(BackendConnector(Arc::clone(&app.backend))),
        app.auth.decider(),
        Arc::clone(&app.signer),
        app.resolver.clone(),
        ProxyConfig::from_config(&app.config),
        app.metrics.clone(),
    );
    Arc::new(Server {
        router: api::router(Arc::clone(app)),
        proxy,
        app: Arc::clone(app),
    })
}

/// Puts right what a Hub that stopped half-way left, and takes the
/// instances that kept running back into service.
pub async fn recover(app: &App) -> Result<(), String> {
    let report = app
        .deployer
        .recover()
        .await
        .map_err(|e| format!("cleaning up after the last run failed: {}", e.message))?;
    if !report.deployments.is_empty() || report.changes > 0 || report.environments > 0 {
        tracing::warn!(
            deployments = report.deployments.len(),
            changes = report.changes,
            environments = report.environments,
            temp_dirs = report.temp_dirs,
            "the Hub stopped while work was in progress; it is marked `deploy.interrupted`"
        );
    }
    let specs = app
        .deployer
        .wanted_specs()
        .await
        .map_err(|e| format!("reading what the spaces should run failed: {}", e.message))?;
    for space in &specs.platform_changed {
        tracing::warn!(%space, "the space's environment was built for another platform; deploy it again");
    }
    // A backend that cannot be reached now (the helper is not running)
    // does not keep the Hub from serving its API: adoption is tried
    // again until it succeeds, and deployments fail meanwhile.
    if let Err(e) = adopt(app, specs.wanted.clone()).await {
        tracing::error!(
            "the running instances could not be adopted: {}. Spaces do not serve until the \
             backend answers; trying again every {} seconds.",
            e.message,
            ADOPT_RETRY.as_secs()
        );
        let dispatcher = app.dispatcher.clone();
        let wanted = specs.wanted;
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(ADOPT_RETRY).await;
                match dispatcher.adopt(wanted.clone()).await {
                    Ok(adopted) => {
                        tracing::info!(spaces = adopted.spaces, "instances adopted");
                        return;
                    }
                    Err(e) => tracing::warn!("adoption failed again: {}", e.message),
                }
            }
        });
    }
    Ok(())
}

async fn adopt(app: &App, wanted: Vec<(SpaceId, WantedSpec)>) -> openseat_types::Result<()> {
    let adopted = app.dispatcher.adopt(wanted).await?;
    tracing::info!(
        spaces = adopted.spaces,
        ready = adopted.ready.len(),
        starting = adopted.starting.len(),
        draining = adopted.draining.len(),
        stopped = adopted.stopped.len(),
        "instances adopted"
    );
    Ok(())
}

/// One round of the hourly clean-up.
pub async fn housekeeping(app: &App) {
    let report = app.deployer.run_once(now_ms()).await;
    tracing::info!(?report, "clean-up done");
    if let Err(e) = app.auth.sweep().await {
        tracing::warn!("removing expired sessions failed: {}", e.message);
    }
    if let BackendHandle::Process(process) = &app.backend_handle {
        let process = process.clone();
        let rotated = tokio::task::spawn_blocking(move || {
            process.rotate_logs(DEFAULT_MAX_LOG_BYTES, LOG_GENERATIONS)
        })
        .await;
        if let Ok(Err(e)) = rotated {
            tracing::warn!("rotating instance logs failed: {}", e.message);
        }
    }
}

/// Follows the log file of every running instance and hands its lines to
/// telemetry, with the space, version and instance they belong to. Runs
/// only when a collector is configured.
async fn export_instance_logs(app: Arc<App>, tail: Arc<LogTail>) {
    let mut followed: HashMap<InstanceId, PathBuf> = HashMap::new();
    let mut names: HashMap<SpaceId, String> = HashMap::new();
    // Instances met at start were exported by the Hub that ran before.
    let mut start = StartAt::End;
    loop {
        let mut live = HashSet::new();
        for space in app.dispatcher.spaces() {
            let Some(status) = app.dispatcher.status(space) else {
                continue;
            };
            for instance in status.instances {
                if instance.state.is_terminal() {
                    continue;
                }
                live.insert(instance.id.clone());
                if followed.contains_key(&instance.id) {
                    continue;
                }
                let name = match names.get(&space) {
                    Some(name) => name.clone(),
                    None => {
                        let Ok(Some(found)) = app.store.space(space).await else {
                            continue;
                        };
                        names.insert(space, found.name.to_string());
                        found.name.to_string()
                    }
                };
                let path = instance_log(&app.layout, &instance.id);
                tail.follow(
                    path.clone(),
                    LineAttributes {
                        space: name,
                        version: instance.version.map(|v| v.to_string()),
                        instance: Some(instance.id.to_string()),
                        // Both streams of an instance go to one file.
                        stream: "stdout".to_owned(),
                    },
                    start,
                );
                followed.insert(instance.id, path);
            }
        }
        followed.retain(|id, path| {
            let keep = live.contains(id);
            if !keep {
                // Reads the last lines of an instance that has ended.
                tail.unfollow(path.clone());
            }
            keep
        });
        start = StartAt::Beginning;
        tokio::time::sleep(LOG_EXPORT_POLL).await;
    }
}

/// Says at start what an operator must know: the standing warning of a
/// testing-only backend first, then each missing protection by name.
fn announce(app: &App) {
    for warning in warnings(&app.config, &app.backend.capabilities()) {
        tracing::warn!("{warning}");
    }
    let caps = app.backend.capabilities();
    for missing in app.missing_protections() {
        let reason = caps
            .protections
            .iter()
            .find(|r| r.protection.as_str() == missing.as_str())
            .map(|r| {
                if r.instances.is_present() {
                    format!("for builds: {}", established_text(&r.builds))
                } else {
                    established_text(&r.instances)
                }
            })
            .unwrap_or_default();
        tracing::error!(
            "the required protection `{missing}` is missing ({reason}). The Hub serves its API, \
             and refuses every deployment with `isolation.protection_missing` until it is \
             present. Run `openseat-hub check`."
        );
    }
}

/// Runs the server until it is asked to stop.
pub async fn serve(config_path: &Path) -> Result<(), String> {
    let config = config::load(config_path)?;
    let telemetry = openseat_telemetry::init(&config::telemetry_config(&config))
        .map_err(|e| format!("telemetry cannot be set up: {e:?}"))?;
    listener::install_crypto_provider();
    let tls = listener::tls_config(&config)?;
    let app = build(config, Some(telemetry.metrics().clone())).await?;
    announce(&app);
    recover(&app).await?;

    let address = app.config.server.listen;
    let tcp = tokio::net::TcpListener::bind(address).await.map_err(|e| {
        format!("cannot listen on {address}: {e}. Change `server.listen`, or free the port.")
    })?;
    let server = server(&app);
    let (stop, stopping) = watch::channel(false);
    let cleaner = {
        let app = Arc::clone(&app);
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(HOUSEKEEPING);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tick.tick().await;
                housekeeping(&app).await;
            }
        })
    };
    let log_export = match telemetry.line_sink() {
        Some(sink) => LogTail::start(
            LogTailConfig::default(),
            Some(sink),
            Arc::clone(telemetry.dropped()),
        )
        .ok()
        .map(|tail| {
            let tail = Arc::new(tail);
            let task = tokio::spawn(export_instance_logs(Arc::clone(&app), Arc::clone(&tail)));
            (tail, task)
        }),
        None => None,
    };
    tracing::info!(
        "listening on {address} ({}), Hub at {}",
        if tls.is_some() { "TLS" } else { "plain HTTP" },
        app.hub_origin
    );
    let serving = tokio::spawn(listener::serve(
        server,
        tcp,
        tls,
        stopping,
        shutdown::REQUEST_LIMIT,
    ));

    let signal = shutdown::requested().await;
    tracing::info!("{signal} received: finishing open requests; instances keep running");
    let _ = stop.send(true);
    let _ = serving.await;
    cleaner.abort();
    if let Some((tail, task)) = log_export {
        task.abort();
        let _ = tokio::task::spawn_blocking(move || {
            tail.sync(shutdown::TELEMETRY_LIMIT);
            tail.shutdown();
        })
        .await;
    }
    // Dispatching ends; the instances stay for the next Hub to adopt.
    app.dispatcher.shutdown();
    app.events.flush().await;
    let limit = shutdown::TELEMETRY_LIMIT;
    let _ = tokio::task::spawn_blocking(move || telemetry.shutdown(limit)).await;
    app.store.close().await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_data_directory_gets_the_layout_version_and_keeps_it() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path().join("data"), dir.path().join("run"));
        ensure_layout(&layout).unwrap();
        assert_eq!(
            std::fs::read_to_string(layout.layout_version_file()).unwrap(),
            "1\n"
        );
        ensure_layout(&layout).unwrap();
    }

    #[test]
    fn the_database_and_the_layout_version_are_created_for_the_hubs_user_alone() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path().join("data"), dir.path().join("run"));
        ensure_layout(&layout).unwrap();
        for file in [layout.database(), layout.layout_version_file()] {
            let mode = std::fs::metadata(&file).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "{}", file.display());
        }
        // A database that exists is not emptied by a second start.
        std::fs::write(layout.database(), b"kept").unwrap();
        ensure_layout(&layout).unwrap();
        assert_eq!(std::fs::read(layout.database()).unwrap(), b"kept");
    }

    #[test]
    fn a_data_directory_of_a_newer_release_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path(), dir.path().join("run"));
        std::fs::write(layout.layout_version_file(), "2\n").unwrap();
        let err = ensure_layout(&layout).unwrap_err();
        assert!(err.contains("newer release"), "{err}");
        std::fs::write(layout.layout_version_file(), "soon\n").unwrap();
        assert!(ensure_layout(&layout).is_err());
    }
}
