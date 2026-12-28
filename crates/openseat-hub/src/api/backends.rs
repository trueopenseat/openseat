//! `GET /admin/backends` and `POST /admin/backends/{name}/state`: the
//! backends of the Hub, and their state (stage 4, C29, C31).

use super::status_reads::{Probe, Reads, Role, Slot, Staging};
use super::{ApiError, ApiResult, Caller, Json, ok};
use crate::state::{App, config_protections};
use axum::extract::{Path, State};
use axum::response::Response;
use openseat_exec::Established;
use openseat_exec::Work;
use openseat_exec::remote::machine::SweepGate;
use openseat_store::repo::BackendRepo;
use openseat_types::api::Timestamp;
use openseat_types::api::backends::{
    ApiTokenInfo, BackendInfo, BackendState, HubLockInfo, KubernetesInfo, KubernetesMode,
    KubernetesRoute, LockGate, ProtectionInfo, ProtectionLevel, SetBackendState, SweepInfo,
    SweepState, VolumesInfo,
};
use openseat_types::api::galaxies::QuotaMethod;
use openseat_types::{Error, ErrorCode};
use std::sync::Arc;

/// `GET /api/v1/admin/backends`.
pub async fn list(State(app): State<Arc<App>>, _caller: Caller) -> ApiResult<Response> {
    Ok(ok(&list_with(&app, &Probe::of(&app)).await?))
}

/// What the list reads from the database: one part, put when its reads
/// end.
struct Listed {
    facts: Slot<Result<StoreFacts, ApiError>>,
}

impl Staging for Listed {
    fn waiting(&self) -> Vec<(&'static str, std::time::Instant)> {
        self.facts.waiting().into_iter().collect()
    }
}

/// The answer of `GET /admin/backends`, made with `probe` (see
/// [`super::status_reads`]): while the gate of `hub.lock` is shut nothing
/// of the volume is read, and while it is open each read of the database
/// and of the credential files is bounded. What was not read is shown as
/// not known and named in the entry's `unknown`, never as absent. An error
/// of the store that answered is the answer's, as before.
pub async fn list_with(app: &Arc<App>, probe: &Probe) -> Result<Vec<BackendInfo>, ApiError> {
    let reads = Reads::new(app, probe);
    let staging = Arc::new(Listed {
        facts: Slot::new(PART_DATABASE),
    });
    let task = {
        let (app, staging) = (Arc::clone(app), staging.clone());
        let slow = reads.slow_hook();
        async move {
            if let Some(delay) = slow.and_then(|slow| slow(Role::Database, PART_DATABASE)) {
                tokio::time::sleep(delay).await;
            }
            let facts = StoreFacts::try_read(&app, || staging.facts.beat()).await;
            staging.facts.put(facts);
        }
    };
    reads.staged(Role::Database, staging.clone(), task).await;
    let facts = match staging.facts.take() {
        Some(Ok(facts)) => Some(facts),
        Some(Err(error)) => return Err(error),
        None => None,
    };
    let source = Source::Status {
        reads: &reads,
        facts: facts.as_ref(),
        credentials: PART_CREDENTIALS,
        volumes: false,
    };
    let mut infos = infos(app, source).await?;
    // What the database did not give is unknown for every entry, and the
    // `missing` entries, known only from the database, may be left out.
    if facts.is_none() {
        let why = reads.reason(Role::Database);
        for info in &mut infos {
            info.unknown.insert(0, PART_DATABASE.to_owned());
            info.unknown_why.splice(0..0, why.clone());
        }
    }
    Ok(infos)
}

/// The part of the answer of `GET /admin/backends` that the database's
/// reads give.
const PART_DATABASE: &str = "database";
/// The part that the credential files give. `admin status` has no part of
/// its own for them: they are of its part `backends`, which is the whole
/// of the list there; here, in a list of entries, the part is the field.
const PART_CREDENTIALS: &str = "api_token";
const PART_VOLUMES: &str = "volumes";

/// `POST /api/v1/admin/backends/{name}/state`.
pub async fn set_state(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(name): Path<String>,
    Json(body): Json<SetBackendState>,
) -> ApiResult<Response> {
    let info = apply_state(&app, &name, body.state, caller.user_id(), None).await?;
    Ok(ok(&info))
}

/// Sets a backend's state as `by`, and forgets what is cached about its
/// spaces: the work of the route, also made for a review.
pub(super) async fn apply_state(
    app: &App,
    name: &str,
    state: BackendState,
    by: openseat_types::id::UserId,
    expect: Option<(i64, BackendState)>,
) -> Result<BackendInfo, ApiError> {
    let made = app
        .deployer
        .set_backend_state_expecting(name, state, by, expect)
        .await;
    // A space's pages answer from its backend's state: forget what is
    // cached about every space on it, also when a step of the change failed
    // after the state was written.
    if let Ok(spaces) = app.store.spaces_on(name).await {
        for space in spaces {
            app.resolver.invalidate_space(space);
            app.auth.cache().invalidate(space);
        }
    }
    app.resolver.invalidate_all();
    made?;
    Ok(backend_infos(app)
        .await?
        .into_iter()
        .find(|info| info.name == name)
        .ok_or_else(|| Error::new(ErrorCode::RequestNotFound, format!("no backend `{name}`")))?)
}

/// Every backend as the API shows it: the configured ones first, in the
/// order of the configuration, then those the database records and the
/// configuration no longer has, as `missing`.
pub async fn backend_infos(app: &App) -> Result<Vec<BackendInfo>, ApiError> {
    infos(app, Source::Strict).await
}

/// [`backend_infos`] for `admin status`, which is shown also while the
/// database cannot be read: what the store would say (the state, the
/// spaces, when the protections were recorded, the backends no longer
/// configured) is taken from `facts`, which is `None` when it was not read,
/// and is left at nothing then; what the Hub knows itself (kind, flags,
/// protections, warning) is shown all the same.
pub async fn status_backend_infos(
    app: &App,
    reads: &Reads,
    facts: Option<&StoreFacts>,
) -> Vec<BackendInfo> {
    infos(
        app,
        Source::Status {
            reads,
            facts,
            credentials: "backends",
            volumes: crate::check_volumes::is_configured(&app.config),
        },
    )
    .await
    .unwrap_or_default()
}

/// What the store says of the backends, for `admin status`: read in one
/// go, on the task of the database's reads of the answer
/// ([`Reads::run`]). An error of the store leaves its part at nothing.
pub struct StoreFacts {
    recorded: Vec<openseat_store::model::BackendRow>,
    counts: std::collections::BTreeMap<String, u64>,
    states: std::collections::HashMap<String, BackendState>,
    checked: std::collections::HashMap<String, Timestamp>,
    instances: std::collections::HashMap<String, u32>,
}

impl StoreFacts {
    /// [`StoreFacts::read`] for the list of backends, whose answer is the
    /// store's error when it gives one.
    pub async fn try_read(app: &App, progress: impl Fn()) -> Result<StoreFacts, ApiError> {
        let recorded = app.store.backends().await?;
        progress();
        let counts = app.store.space_counts().await?;
        progress();
        let mut names: Vec<String> = openseat_exec::kinds::entries(&app.config)
            .into_iter()
            .map(|entry| entry.name.clone())
            .collect();
        names.extend(recorded.iter().map(|row| row.name.clone()));
        let mut facts = StoreFacts {
            recorded,
            counts,
            states: Default::default(),
            checked: Default::default(),
            instances: Default::default(),
        };
        for name in names {
            progress();
            facts
                .states
                .insert(name.clone(), app.backends.state_of(&name).await?);
            progress();
            if let Some(check) = app.store.protections(&name).await? {
                facts
                    .checked
                    .insert(name.clone(), Timestamp::from_millis(check.checked_at));
            }
            progress();
            facts
                .instances
                .insert(name.clone(), instances_on(app, &name).await?);
        }
        Ok(facts)
    }

    pub async fn read(app: &App, progress: impl Fn()) -> StoreFacts {
        let recorded = app.store.backends().await.unwrap_or_default();
        progress();
        let counts = app.store.space_counts().await.unwrap_or_default();
        progress();
        let mut names: Vec<String> = openseat_exec::kinds::entries(&app.config)
            .into_iter()
            .map(|entry| entry.name.clone())
            .collect();
        names.extend(recorded.iter().map(|row| row.name.clone()));
        let mut facts = StoreFacts {
            recorded,
            counts,
            states: Default::default(),
            checked: Default::default(),
            instances: Default::default(),
        };
        progress();
        for name in names {
            progress();
            if let Ok(state) = app.backends.state_of(&name).await {
                facts.states.insert(name.clone(), state);
            }
            progress();
            if let Ok(Some(check)) = app.store.protections(&name).await {
                facts
                    .checked
                    .insert(name.clone(), Timestamp::from_millis(check.checked_at));
            }
            progress();
            if let Ok(count) = instances_on(app, &name).await {
                facts.instances.insert(name, count);
            }
        }
        facts
    }
}

/// How the reads of [`infos`] are made: the store's error is the answer's
/// (`Strict`); or, for `admin status`, what the store says is taken from
/// what was read for it, and an error or a read that was not made leaves
/// its part at nothing.
#[derive(Clone, Copy)]
enum Source<'a> {
    Strict,
    Status {
        reads: &'a Reads,
        facts: Option<&'a StoreFacts>,
        /// What the part of the credential files is called in `unknown`.
        credentials: &'static str,
        /// Whether to ask each backend what it can do for volumes.
        volumes: bool,
    },
}

async fn infos(app: &App, source: Source<'_>) -> Result<Vec<BackendInfo>, ApiError> {
    let (recorded, counts) = match source {
        Source::Strict => (app.store.backends().await?, app.store.space_counts().await?),
        Source::Status { facts, .. } => facts.map_or_else(Default::default, |facts| {
            (facts.recorded.clone(), facts.counts.clone())
        }),
    };
    let mut infos = Vec::new();
    for entry in openseat_exec::kinds::entries(&app.config) {
        let name = entry.name.clone();
        // A state the store cannot give is shown as not known.
        let state = match source {
            Source::Strict => app.backends.state_of(&name).await?,
            Source::Status { facts, .. } => facts
                .and_then(|facts| facts.states.get(&name).copied())
                .unwrap_or(BackendState::Unknown),
        };
        // What the safeguards read: a protection a probe left pending
        // shows what the last probe that decided it found when that was
        // missing or partial, and `pending` otherwise, which is what a
        // deployment that requires it reads (C109).
        let caps = app.protection_caps(&name);
        let live = app.capabilities(&name);
        let required = app.required_protections(&name);
        let protections = caps
            .as_ref()
            .map(|caps| {
                caps.protections
                    .iter()
                    .filter_map(|report| {
                        let name = config_protections(&[report.protection])
                            .into_iter()
                            .next()?;
                        let now = live
                            .as_ref()
                            .and_then(|live| live.report(report.protection));
                        let at = |work| {
                            app.safeguards
                                .decided_at(&entry.name, report.protection, work)
                                .map(Timestamp::from_millis)
                        };
                        let column =
                            |work| shown(report.of(work), now.map(|r| r.of(work)), at(work));
                        Some(ProtectionInfo {
                            name,
                            instances: column(Work::Instances),
                            builds: column(Work::Builds),
                            runs: column(Work::Runs),
                            required: required.contains(&name),
                            decided_at: at(Work::Instances)
                                .or_else(|| at(Work::Builds))
                                .or_else(|| at(Work::Runs)),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        let established_at = match source {
            Source::Strict => app
                .store
                .protections(&name)
                .await?
                .map(|check| Timestamp::from_millis(check.checked_at)),
            Source::Status { facts, .. } => {
                facts.and_then(|facts| facts.checked.get(&name).copied())
            }
        };
        // The token of an entry that has a credential file, read within the
        // limits; a read that was not made leaves this entry's part unknown
        // and no other's.
        let (api_token, unread, unread_why) = match source {
            Source::Status {
                reads, credentials, ..
            } => token_read(reads, entry, &app.config.server.keys_dir, credentials).await,
            Source::Strict => (
                api_token_info_async(entry, &app.config.server.keys_dir).await,
                Vec::new(),
                Vec::new(),
            ),
        };
        let mut unread = unread;
        let mut unread_why = unread_why;
        let volumes = match source {
            Source::Status {
                reads,
                volumes: true,
                ..
            } => {
                let read = volumes_read(app, reads, entry).await;
                if read.is_none() {
                    unread.push(PART_VOLUMES.to_owned());
                    unread_why.extend(reads.reason(Role::Volumes));
                }
                read.flatten()
            }
            _ => None,
        };
        infos.push(BackendInfo {
            kind: entry.kind.as_str().to_owned(),
            state,
            default: name == app.backends.default_name(),
            // What the backend declares (C38), not what its kind is.
            testing_only: caps.as_ref().is_some_and(|caps| caps.testing_only),
            // What the backend is established to lack now (C50).
            unprotected: app.backend_unprotected(&name),
            warning: caps.as_ref().and_then(|caps| caps.warning.clone()),
            protections,
            established_at,
            spaces: counts.get(&name).copied().unwrap_or(0),
            instances: instances_shown(app, source, &name).await?,
            publishers: entry.publishers.clone(),
            sweep: sweep_info(app, &name),
            api_token,
            kubernetes: kubernetes_info(app, entry),
            volumes,
            unknown: unread,
            unknown_why: unread_why,
            name,
        });
    }
    for row in recorded {
        if infos.iter().any(|info| info.name == row.name) {
            continue;
        }
        infos.push(BackendInfo {
            spaces: counts.get(&row.name).copied().unwrap_or(0),
            instances: instances_shown(app, source, &row.name).await?,
            // Nothing is established for a backend that is not
            // configured, so its spaces are never counted as protected:
            // as the refusals and each space's own record say.
            unprotected: app.backend_unprotected(&row.name),
            name: row.name,
            kind: row.kind,
            state: BackendState::Missing,
            default: false,
            testing_only: false,
            warning: Some(
                "not in the configuration: its spaces are unavailable until its entry is put \
                 back in `[[backends]]`"
                    .to_owned(),
            ),
            protections: Vec::new(),
            established_at: None,
            publishers: Vec::new(),
            sweep: None,
            api_token: None,
            kubernetes: None,
            volumes: None,
            unknown: Vec::new(),
            unknown_why: Vec::new(),
        });
    }
    Ok(infos)
}

/// The token of `entry` for a list that is bounded: read when the entry has
/// a credential file, on the task of its own. What was not read is named
/// (`part`) with why, for this entry only.
async fn token_read(
    reads: &Reads,
    entry: &openseat_types::config::BackendConfig,
    keys_dir: &std::path::Path,
    part: &'static str,
) -> (Option<ApiTokenInfo>, Vec<String>, Vec<String>) {
    if entry.kubernetes_api(keys_dir).is_none() && entry.kubernetes_kubeconfig(keys_dir).is_none() {
        return (None, Vec::new(), Vec::new());
    }
    let (own, keys_dir) = (entry.clone(), keys_dir.to_owned());
    match reads
        .run_keyed(Role::Credentials, &entry.name, &[part], async move {
            api_token_info_async(&own, &keys_dir).await
        })
        .await
    {
        Some(read) => (read, Vec::new(), Vec::new()),
        None => (
            None,
            vec![part.to_owned()],
            reads.reason(Role::Credentials).into_iter().collect(),
        ),
    }
}

/// What `entry` can do for volumes, asked of it within the limits; the outer
/// `None` when it did not answer. A kind whose instances run elsewhere has
/// none, and is not asked.
async fn volumes_read(
    app: &App,
    reads: &Reads,
    entry: &openseat_types::config::BackendConfig,
) -> Option<Option<VolumesInfo>> {
    if entry.kind == openseat_types::config::BackendKind::Kubernetes {
        return Some(None);
    }
    let (backends, name) = (app.backends.clone(), entry.name.clone());
    let support = reads
        .run_keyed(Role::Volumes, &entry.name, &["backends"], async move {
            backends.volume_support(&name).await
        })
        .await?
        // A backend that is not open: its state says so.
        .ok();
    Some(support.map(|support| volumes_info(support, app.config.storage.measured_quotas)))
}

fn volumes_info(support: openseat_exec::backend::VolumeSupport, measured: bool) -> VolumesInfo {
    let quota = match (support.volumes, support.hard_quota) {
        (true, true) => Some(QuotaMethod::Hard),
        (true, false) if measured => Some(QuotaMethod::Measured),
        _ => None,
    };
    let reason = if support.volumes && quota.is_none() {
        Some(format!(
            "{}; put that right, or accept quotas that are only measured with \
             `storage.measured_quotas = true`",
            support.reason.unwrap_or_default()
        ))
    } else {
        support.reason
    };
    VolumesInfo { quota, reason }
}

/// What the Hub knows of how it reaches a `kubernetes` entry, as it last
/// found it: from the entry, from `hub.lock` and from the last complete
/// list of pods. Nothing is read from the cluster here; `None` for any
/// other kind.
fn kubernetes_info(
    app: &App,
    entry: &openseat_types::config::BackendConfig,
) -> Option<KubernetesInfo> {
    if !app
        .config
        .kubernetes_entries()
        .iter()
        .any(|kube| kube.name == entry.name)
    {
        return None;
    }
    Some(kubernetes_info_of(
        entry,
        app.hub_lock.as_deref(),
        app.sweep_gates
            .pods(&entry.name)
            .and_then(|seen| seen.at_ms),
        app.sweep_gates.stood_down(&entry.name),
    ))
}

/// [`kubernetes_info`] from its parts: the entry, `hub.lock` if the Hub
/// holds it, when the last complete list of pods was read, and why the
/// machine stood down.
pub(crate) fn kubernetes_info_of(
    entry: &openseat_types::config::BackendConfig,
    lock: Option<&crate::hub_lock::HubLock>,
    listed_at_ms: Option<i64>,
    stood_down: Option<String>,
) -> KubernetesInfo {
    use openseat_types::config::AgentRoute;
    let outside = entry.api_outside();
    let route = outside.then(|| match entry.kubernetes_agent_route() {
        AgentRoute::Direct => KubernetesRoute::Direct,
        AgentRoute::Relay => KubernetesRoute::Relay,
    });
    let hub_lock = lock.map(|lock| {
        let fence = lock.fence();
        let why = fence.check().err().map(|shut| shut.to_string());
        HubLockInfo {
            mode: lock.mode().as_str().to_owned(),
            gate: if why.is_some() {
                LockGate::Shut
            } else {
                LockGate::Open
            },
            confirmed_secs_ago: fence.age().map(|age| age.as_secs()),
            why,
        }
    });
    KubernetesInfo {
        namespace: entry.namespace.clone().unwrap_or_default(),
        mode: if outside {
            KubernetesMode::Outside
        } else {
            KubernetesMode::Inside
        },
        relay_address: entry
            .kubernetes_relay()
            .map(|_| entry.relay_address.clone().unwrap_or_default())
            .filter(|address| !address.is_empty()),
        route,
        api_read_at: listed_at_ms.map(Timestamp::from_millis),
        hub_lock,
        stood_down,
    }
}

/// Now, in seconds since the epoch.
fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

/// [`api_token_info`] off the runtime's workers: it opens and reads the
/// token file or the kubeconfig, which a worker does not wait for while the
/// admin status is answered.
pub async fn api_token_info_async(
    entry: &openseat_types::config::BackendConfig,
    keys_dir: &std::path::Path,
) -> Option<openseat_types::api::backends::ApiTokenInfo> {
    let (entry, keys_dir) = (entry.clone(), keys_dir.to_owned());
    tokio::task::spawn_blocking(move || api_token_info(&entry, &keys_dir, now_secs()))
        .await
        .ok()
        .flatten()
}

/// The token of a `kubernetes` entry with `api_server` (stage 6, C83), as
/// its file holds it at `now` (seconds since the epoch), judged by the
/// thresholds of `check`; `None` for any other entry.
pub fn api_token_info(
    entry: &openseat_types::config::BackendConfig,
    keys_dir: &std::path::Path,
    now: i64,
) -> Option<openseat_types::api::backends::ApiTokenInfo> {
    use openseat_exec::kubernetes::check::{TokenLife, credential_life, token_life};
    use openseat_types::api::backends::TokenLevel;
    let (end, (life, text), seen) = match entry.kubernetes_api(keys_dir) {
        Some(api) => {
            let end = openseat_exec::kubernetes::client::token_file_end(&api.token_file);
            let judged = token_life(&end, now);
            (end, judged, None)
        }
        // A kubeconfig (C98): read and judged now; a plug-in is not run,
        // and its credential's end is the one it last gave this Hub.
        None => {
            let kubeconfig = entry.kubernetes_kubeconfig(keys_dir)?;
            let seen = openseat_exec::kubernetes::kubeconfig::seen_in_file(
                &kubeconfig.file,
                kubeconfig.context.as_deref(),
            );
            let judged = credential_life(&seen, now);
            let end = match &seen {
                Ok(seen) => seen.end.clone(),
                Err(why) => Err(why.clone()),
            };
            (end, judged, seen.ok())
        }
    };
    Some(ApiTokenInfo {
        context: seen.as_ref().map(|s| s.context.clone()),
        server: seen.as_ref().map(|s| s.server.clone()),
        credential: seen.as_ref().map(|s| s.kind.clone()),
        level: match life {
            TokenLife::Good => TokenLevel::Good,
            TokenLife::Warning => TokenLevel::Warning,
            TokenLife::Problem => TokenLevel::Problem,
        },
        ends_at: end
            .ok()
            .flatten()
            .map(|end| Timestamp::from_millis(end.saturating_mul(1000))),
        text,
    })
}

/// The gate of the sweep of pods without a row on the backend `name`
/// (stage 6, C35), as it is now; `None` for a backend that has no pods.
fn sweep_info(app: &App, name: &str) -> Option<SweepInfo> {
    Some(shown_gate(name, app.sweep_gates.get(name)?))
}

/// A gate as the API shows it: shut with the reason, the pods found
/// without a row and what the operator does; open or waiting with
/// nothing more.
pub fn shown_gate(name: &str, gate: SweepGate) -> SweepInfo {
    match gate {
        SweepGate::Waiting => SweepInfo {
            state: SweepState::Waiting,
            why: None,
            unknown_pods: Vec::new(),
            to_open: None,
        },
        SweepGate::Open => SweepInfo {
            state: SweepState::Open,
            why: None,
            unknown_pods: Vec::new(),
            to_open: None,
        },
        SweepGate::Shut { why, unknown } => SweepInfo {
            state: SweepState::Shut,
            why: Some(why),
            unknown_pods: unknown.into_iter().map(|pod| pod.name).collect(),
            to_open: Some(openseat_exec::remote::machine::sweep_commands(name)),
        },
    }
}

/// The token of each backend of a Hub outside that is near its end or
/// cannot be read, as a warning of `admin status` (stage 6, C83).
pub fn token_warnings(infos: &[BackendInfo]) -> Vec<String> {
    use openseat_types::api::backends::TokenLevel;
    infos
        .iter()
        .filter_map(|info| {
            let token = info.api_token.as_ref()?;
            let level = match token.level {
                TokenLevel::Good => return None,
                TokenLevel::Problem => "PROBLEM: ",
                TokenLevel::Warning | TokenLevel::Unknown => "",
            };
            Some(format!("backend `{}`: {level}{}", info.name, token.text))
        })
        .collect()
}

/// What `admin status` says among its warnings of a sweep that is shut:
/// the operator must act, and a list of backends is not where one looks
/// for that.
pub fn sweep_warnings(infos: &[BackendInfo]) -> Vec<String> {
    infos
        .iter()
        .filter_map(|info| {
            let sweep = info.sweep.as_ref()?;
            if sweep.state != SweepState::Shut {
                return None;
            }
            let pods = if sweep.unknown_pods.is_empty() {
                "none was found at the first complete list".to_owned()
            } else {
                format!(
                    "{} found: {}",
                    sweep.unknown_pods.len(),
                    sweep.unknown_pods.join(", ")
                )
            };
            Some(format!(
                "backend `{}`: pods without a row in the database are not deleted ({pods}): \
                 {}. To turn the sweep on, {}",
                info.name,
                sweep.why.as_deref().unwrap_or("the sweep is shut"),
                sweep.to_open.as_deref().unwrap_or("see the documentation"),
            ))
        })
        .collect()
}

/// The instances the dispatcher runs now for the spaces on `name`.
/// The instances of the backend `name`: from the store, or, for `admin
/// status`, as they were read for it.
async fn instances_shown(app: &App, source: Source<'_>, name: &str) -> Result<u32, ApiError> {
    match source {
        Source::Strict => instances_on(app, name).await,
        Source::Status { facts, .. } => Ok(facts
            .and_then(|facts| facts.instances.get(name).copied())
            .unwrap_or(0)),
    }
}

async fn instances_on(app: &App, name: &str) -> Result<u32, ApiError> {
    let mut count = 0u32;
    for space in app.store.spaces_on(name).await? {
        if let Some(status) = app.dispatcher.status(space) {
            count += status
                .instances
                .iter()
                .filter(|i| !i.state.is_terminal())
                .count() as u32;
        }
    }
    Ok(count)
}

/// What is shown of a protection: `decided`, as the safeguards read it,
/// unless `live`, what the backend declares now and deployments read, is
/// `Pending` while `decided` is present. That is shown `Pending`, with
/// what was last decided and when, not as present (C109).
pub(crate) fn shown(
    decided: &Established,
    live: Option<&Established>,
    at: Option<Timestamp>,
) -> ProtectionLevel {
    match live {
        Some(Established::Pending { reason }) if decided.is_present() => {
            let was = crate::state::established_text(decided);
            let when = at.map(|at| format!(" at {at}")).unwrap_or_default();
            ProtectionLevel::Pending {
                reason: format!("{reason}; last decided {was}{when}"),
            }
        }
        _ => level(decided),
    }
}

fn level(state: &Established) -> ProtectionLevel {
    match state {
        Established::Tested => ProtectionLevel::Tested,
        Established::Derived { from } => ProtectionLevel::Derived { from: from.clone() },
        Established::Partial { limit } => ProtectionLevel::Partial {
            limit: limit.clone(),
        },
        Established::Missing { reason } => ProtectionLevel::Missing {
            reason: reason.clone(),
        },
        Established::Pending { reason } => ProtectionLevel::Pending {
            reason: reason.clone(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use openseat_exec::remote::machine::UnknownPod;

    fn info(name: &str, sweep: Option<SweepInfo>) -> BackendInfo {
        BackendInfo {
            name: name.to_owned(),
            kind: "kubernetes".to_owned(),
            state: BackendState::Open,
            default: false,
            testing_only: false,
            unprotected: false,
            warning: None,
            protections: Vec::new(),
            established_at: None,
            spaces: 0,
            instances: 0,
            publishers: Vec::new(),
            sweep,
            api_token: None,
            kubernetes: None,
            volumes: None,
            unknown: Vec::new(),
            unknown_why: Vec::new(),
        }
    }

    /// A configuration with one `kubernetes` entry and `more` keys.
    fn kube_entry(more: &str) -> openseat_types::config::BackendConfig {
        let text = format!(
            "[server]\nhub_host = \"hub.example.com\"\n\n\
             [content]\nmode = \"subdomain\"\ndomain = \"example-apps.com\"\n\n\
             [[interpreters.python]]\nversion = \"3.12\"\npath = \"/usr/bin/python3.12\"\n\n\
             [[backends]]\nname = \"k8s\"\nkind = \"kubernetes\"\ndefault = true\n\
             namespace = \"openseat-content\"\nvolume_claim = \"openseat-data\"\n\
             agent_image = \"registry.example.com/openseat/agent@sha256:{}\"\n\
             architecture = \"amd64\"\nmax_instances = 200\nmax_memory = \"512GiB\"\n{more}\n",
            "0".repeat(64)
        );
        let config = openseat_types::config::HubConfig::parse(&text).unwrap();
        config.backends.into_iter().next().unwrap()
    }

    struct Confirmed;

    impl crate::hub_lock::Confirm for Confirmed {
        fn confirm(&mut self, _: u64) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn lock_in(
        dir: &std::path::Path,
        mode: crate::hub_lock::Mode,
        clock: openseat_types::fence::BootClock,
    ) -> crate::hub_lock::HubLock {
        crate::hub_lock::HubLock::start(
            &dir.join("hub.lock"),
            mode,
            Confirmed,
            clock,
            std::time::Duration::from_secs(3600),
            Box::new(|_| {}),
        )
        .unwrap()
    }

    /// A Hub in the cluster has its namespace and mode and no route.
    #[test]
    fn a_hub_inside_shows_its_namespace_and_no_route() {
        let info = kubernetes_info_of(&kube_entry(""), None, None, None);
        assert_eq!(info.namespace, "openseat-content");
        assert_eq!(info.mode, KubernetesMode::Inside);
        assert_eq!((info.route, info.relay_address), (None, None));
        assert_eq!(
            (info.api_read_at, info.hub_lock, info.stood_down),
            (None, None, None)
        );
    }

    /// A Hub outside shows its route, the relay's address, when it last
    /// read the pods, why its machine stood down and `hub.lock`: open
    /// while confirmed, shut with the reason once the window has passed. It
    /// shows no token, no key and no address of the API; a shut gate's reason
    /// does name the lock's path, as `admin status` does.
    #[test]
    fn a_hub_outside_shows_its_route_its_lock_and_when_it_last_read_the_pods() {
        use std::sync::atomic::{AtomicU64, Ordering};
        let outside = "api_server = \"https://192.0.2.20:6443\"\n\
                       api_ca_file = \"kubernetes-ca.crt\"\n\
                       api_token_file = \"kubernetes-token\"\n";
        let direct = kubernetes_info_of(
            &kube_entry(&format!("{outside}agent_route = \"direct\"\n")),
            None,
            Some(5_000),
            None,
        );
        assert_eq!(direct.mode, KubernetesMode::Outside);
        assert_eq!(direct.route, Some(KubernetesRoute::Direct));
        assert_eq!(direct.relay_address, None);
        assert_eq!(direct.api_read_at, Some(Timestamp::from_millis(5_000)));
        let relay = kube_entry(&format!("{outside}relay_address = \"192.0.2.30:30444\"\n"));
        let now = std::sync::Arc::new(AtomicU64::new(1_000_000));
        let read = std::sync::Arc::clone(&now);
        let dir = tempfile::tempdir().unwrap();
        let lock = lock_in(
            dir.path(),
            crate::hub_lock::Mode::Exclusive,
            std::sync::Arc::new(move || {
                std::time::Duration::from_millis(read.load(Ordering::SeqCst))
            }),
        );
        now.fetch_add(4_000, Ordering::SeqCst);
        let info = kubernetes_info_of(&relay, Some(&lock), None, Some("an epoch above".into()));
        assert_eq!(info.route, Some(KubernetesRoute::Relay));
        assert_eq!(info.relay_address.as_deref(), Some("192.0.2.30:30444"));
        assert_eq!(info.stood_down.as_deref(), Some("an epoch above"));
        let held = info.hub_lock.clone().unwrap();
        assert_eq!(
            (held.mode.as_str(), held.gate),
            ("exclusive", LockGate::Open)
        );
        assert_eq!((held.confirmed_secs_ago, held.why), (Some(4), None));
        // Past the window with no confirmation, the gate is shut.
        now.fetch_add(3_600_000, Ordering::SeqCst);
        let shut = kubernetes_info_of(&relay, Some(&lock), None, None)
            .hub_lock
            .unwrap();
        assert_eq!(shut.gate, LockGate::Shut);
        let why = shut.why.unwrap();
        assert!(
            why.contains("last confirmed") && why.contains("hub.lock"),
            "{why}"
        );
        // What the answer never holds: the token file, the authority file,
        // the API's address.
        let text = serde_json::to_string(&info).unwrap();
        for never in ["kubernetes-token", "kubernetes-ca", "192.0.2.20", "6443"] {
            assert!(!text.contains(never), "{never} in {text}");
        }
    }

    /// A token whose claims end at `end`, as `kubectl create token`
    /// makes one; the signature is not judged.
    fn token_ending(end: Option<i64>) -> String {
        use base64::Engine as _;
        let part = |v: serde_json::Value| {
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(v.to_string())
        };
        let mut claims = serde_json::json!({"sub": "system:serviceaccount:openseat:openseat-hub"});
        if let Some(end) = end {
            claims["exp"] = end.into();
        }
        format!(
            "{}.{}.c2lnbmF0dXJl",
            part(serde_json::json!({"alg": "RS256"})),
            part(claims)
        )
    }

    /// The status handler reads the token's file or the kubeconfig off
    /// the runtime's workers ([`api_token_info_async`]): on a runtime of
    /// one thread it answers as the plain call does, and a file that is a
    /// FIFO with no writer is refused and not waited for.
    #[tokio::test(flavor = "current_thread")]
    async fn the_status_reads_the_token_off_the_workers_and_does_not_wait_on_a_fifo() {
        use std::os::unix::fs::PermissionsExt;
        let keys = tempfile::tempdir().unwrap();
        let entry: openseat_types::config::BackendConfig = toml::from_str(
            "name = \"k8s\"\nkind = \"kubernetes\"\n\
             api_server = \"https://192.0.2.20:6443\"\n\
             api_ca_file = \"kubernetes-ca.crt\"\napi_token_file = \"kubernetes-token\"",
        )
        .unwrap();
        let token = keys.path().join("kubernetes-token");
        let made = std::process::Command::new("mkfifo")
            .arg(&token)
            .status()
            .unwrap();
        assert!(made.success());
        let shown = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            api_token_info_async(&entry, keys.path()),
        )
        .await
        .expect("a FIFO was waited on")
        .unwrap();
        assert_eq!(
            shown.level,
            openseat_types::api::backends::TokenLevel::Problem
        );
        std::fs::remove_file(&token).unwrap();
        std::fs::write(&token, token_ending(Some(now_secs() + 30 * 86_400))).unwrap();
        std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
        let shown = api_token_info_async(&entry, keys.path()).await.unwrap();
        assert_eq!(shown.level, openseat_types::api::backends::TokenLevel::Good);
    }

    /// Stage 6, C83: `admin status` shows the end of the token of a Hub
    /// outside with the thresholds of `check`: a warning below seven days,
    /// a problem below one, and a file that cannot be read a problem.
    /// The end goes among the warnings when it is not good. An entry
    /// without `api_server` shows none.
    #[test]
    fn the_token_of_a_hub_outside_is_shown_with_the_thresholds_of_check() {
        use openseat_types::api::backends::TokenLevel;
        use std::os::unix::fs::PermissionsExt;
        let keys = tempfile::tempdir().unwrap();
        let token = keys.path().join("kubernetes-token");
        let entry: openseat_types::config::BackendConfig = toml::from_str(
            "name = \"k8s\"\nkind = \"kubernetes\"\n\
             api_server = \"https://192.0.2.20:6443\"\n\
             api_ca_file = \"kubernetes-ca.crt\"\napi_token_file = \"kubernetes-token\"",
        )
        .unwrap();
        let now = 1_800_000_000;
        let write = |text: &str, mode: u32| {
            std::fs::write(&token, text).unwrap();
            std::fs::set_permissions(&token, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        for (left, level) in [
            (30 * 86_400, TokenLevel::Good),
            (6 * 86_400, TokenLevel::Warning),
            (12 * 3600, TokenLevel::Problem),
            (-60, TokenLevel::Problem),
        ] {
            write(&token_ending(Some(now + left)), 0o600);
            let shown = api_token_info(&entry, keys.path(), now).unwrap();
            assert_eq!(shown.level, level, "{left}: {shown:?}");
            assert_eq!(
                shown.ends_at,
                Some(Timestamp::from_millis((now + left) * 1000))
            );
            assert!(shown.text.contains("the token ends at"), "{shown:?}");
            let mut listed = info("k8s", None);
            listed.api_token = Some(shown);
            let warned = token_warnings(&[listed]);
            assert_eq!(
                warned.len(),
                usize::from(level != TokenLevel::Good),
                "{warned:?}"
            );
        }
        write(&token_ending(None), 0o600);
        let shown = api_token_info(&entry, keys.path(), now).unwrap();
        assert_eq!(shown.level, TokenLevel::Warning);
        assert_eq!(shown.ends_at, None);
        write(&token_ending(Some(now + 30 * 86_400)), 0o644);
        let shown = api_token_info(&entry, keys.path(), now).unwrap();
        assert_eq!(shown.level, TokenLevel::Problem, "{shown:?}");
        assert!(shown.text.contains("0600"), "{shown:?}");

        let inside: openseat_types::config::BackendConfig =
            toml::from_str("name = \"k8s\"\nkind = \"kubernetes\"").unwrap();
        assert_eq!(api_token_info(&inside, keys.path(), now), None);
    }

    /// [6.4-I] `admin status` shows the credential of a kubeconfig (C98):
    /// the context, the server and the credential's kind, and its end with
    /// the thresholds of `check`; a file it would not use is a problem.
    #[test]
    fn the_credential_of_a_kubeconfig_is_shown_with_its_context_and_server() {
        use openseat_types::api::backends::TokenLevel;
        use std::os::unix::fs::PermissionsExt;
        let keys = tempfile::tempdir().unwrap();
        let file = keys.path().join("kubeconfig");
        let entry: openseat_types::config::BackendConfig = toml::from_str(
            "name = \"k8s\"\nkind = \"kubernetes\"\napi_kubeconfig = \"kubeconfig\"\n\
             api_context = \"hub-outside\"",
        )
        .unwrap();
        let now = 1_800_000_000;
        let write = |token: &str, mode: u32| {
            std::fs::write(
                &file,
                format!(
                    "clusters:\n- name: c\n  cluster:\n    server: https://192.0.2.20:6443\n    \
                     certificate-authority-data: Y2E=\ncontexts:\n- name: hub-outside\n  \
                     context: {{cluster: c, user: u}}\nusers:\n- name: u\n  user: {{token: \"{token}\"}}\n"
                ),
            )
            .unwrap();
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        for (left, level) in [
            (30 * 86_400, TokenLevel::Good),
            (6 * 86_400, TokenLevel::Warning),
            (12 * 3600, TokenLevel::Problem),
        ] {
            write(&token_ending(Some(now + left)), 0o600);
            let shown = api_token_info(&entry, keys.path(), now).unwrap();
            assert_eq!(shown.level, level, "{left}: {shown:?}");
            assert_eq!(shown.context.as_deref(), Some("hub-outside"));
            assert_eq!(shown.server.as_deref(), Some("https://192.0.2.20:6443"));
            assert_eq!(
                shown.credential.as_deref(),
                Some("a token in the kubeconfig")
            );
            assert_eq!(
                shown.ends_at,
                Some(Timestamp::from_millis((now + left) * 1000))
            );
            assert!(
                shown.text.contains("the context `hub-outside`"),
                "{shown:?}"
            );
        }
        write(&token_ending(Some(now + 30 * 86_400)), 0o644);
        let shown = api_token_info(&entry, keys.path(), now).unwrap();
        assert_eq!(shown.level, TokenLevel::Problem, "{shown:?}");
        assert!(shown.text.contains("0600"), "{shown:?}");
        assert_eq!(shown.context, None);
    }

    /// Stage 6, C35 (review M4): the gate of the sweep is shown as it is:
    /// shut with the reason, the pods found without a row and what to
    /// run, the listing first; open and waiting with nothing more. Only
    /// a gate that is shut is among the warnings of `admin status`.
    #[test]
    fn the_gate_of_the_sweep_is_shown_with_its_reason_its_pods_and_the_command() {
        let pod = |name: &str| UnknownPod {
            name: name.to_owned(),
            uid: format!("uid-{name}"),
            created_ms: 1,
            labels: Default::default(),
        };
        let shut = shown_gate(
            "k8s",
            SweepGate::Shut {
                why: "the database does not record the clean stop".to_owned(),
                unknown: vec![pod("openseat-pod-a"), pod("openseat-pod-b")],
            },
        );
        assert_eq!(shut.state, SweepState::Shut);
        assert_eq!(
            shut.why.as_deref(),
            Some("the database does not record the clean stop")
        );
        assert_eq!(shut.unknown_pods, vec!["openseat-pod-a", "openseat-pod-b"]);
        let to_open = shut.to_open.clone().unwrap();
        let (list, stop) = (
            to_open
                .find("openseat-hub backend sweep k8s --list")
                .unwrap(),
            to_open
                .find("openseat-hub backend sweep k8s --stop-unknown")
                .unwrap(),
        );
        assert!(list < stop, "the listing is the first step: {to_open}");
        assert!(to_open.contains("--leave-unknown"), "{to_open}");

        let open = shown_gate("k8s", SweepGate::Open);
        assert_eq!(
            (open.state, open.why.clone(), open.to_open.clone()),
            (SweepState::Open, None, None)
        );
        let waiting = shown_gate("k8s", SweepGate::Waiting);
        assert_eq!(waiting.state, SweepState::Waiting);

        let warnings = sweep_warnings(&[
            info("here", None),
            info("open", Some(open)),
            info("wait", Some(waiting)),
            info("k8s", Some(shut)),
        ]);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        let warning = &warnings[0];
        assert!(warning.starts_with("backend `k8s`: "), "{warning}");
        assert!(
            warning.contains("2 found: openseat-pod-a, openseat-pod-b"),
            "{warning}"
        );
        assert!(
            warning.contains("does not record the clean stop"),
            "{warning}"
        );
        assert!(warning.contains("--list"), "{warning}");
        // A gate shut for the missing mark alone names no pod.
        let bare = shown_gate(
            "k8s",
            SweepGate::Shut {
                why: "no clean stop".to_owned(),
                unknown: Vec::new(),
            },
        );
        let warnings = sweep_warnings(&[info("k8s", Some(bare))]);
        assert!(warnings[0].contains("none was found"), "{warnings:?}");
    }

    /// [C89, C105] The credential file of an entry that is not read marks
    /// that entry and no other: the entry read in time shows its token and
    /// is not marked; an entry without a credential file is never read or
    /// marked; the one whose read never answers is marked, with why.
    /// Mutation caught: the unread part copied onto every entry.
    #[tokio::test]
    async fn only_the_entry_whose_credential_read_is_cut_off_is_marked() {
        use super::super::status_reads::{Probe, Role};
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let keys = dir.path().join("keys");
        std::fs::create_dir_all(&keys).unwrap();
        for n in ["one", "two"] {
            std::fs::write(keys.join(format!("ca-{n}.crt")), "not read here").unwrap();
            let token = keys.join(format!("token-{n}"));
            std::fs::write(&token, "a-token\n").unwrap();
            std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        let entry = |name: &str| {
            let text = format!(
                "[server]\nhub_host = \"localhost\"\nlisten = \"127.0.0.1:8443\"\n\
                 data_dir = \"{0}/data\"\nkeys_dir = \"{0}/keys\"\n\
                 [content]\nmode = \"subdomain\"\ndomain = \"apps.test\"\n\
                 [[interpreters.python]]\nversion = \"3.13\"\npath = \"/usr/bin/python3\"\n\
                 [[backends]]\nname = \"{name}\"\nkind = \"kubernetes\"\ndefault = true\n\
                 namespace = \"content\"\nvolume_claim = \"data\"\n\
                 agent_image = \"registry.example.com/openseat/agent@sha256:{1}\"\n\
                 architecture = \"amd64\"\nmax_instances = 5\nmax_memory = \"4GiB\"\n\
                 api_server = \"https://192.0.2.20:6443\"\n\
                 api_ca_file = \"ca-{name}.crt\"\napi_token_file = \"token-{name}\"\n\
                 agent_route = \"direct\"\n\
                 [[images]]\nname = \"py\"\nreference = \"registry.example.com/py@sha256:{2}\"\n",
                dir.path().display(),
                "0".repeat(64),
                "1".repeat(64)
            );
            let config = openseat_types::config::HubConfig::parse(&text)
                .unwrap_or_else(|e| panic!("{e}\n{text}"));
            config.default_backend().clone()
        };
        let (one, two) = (entry("one"), entry("two"));
        // An entry of a kind that has no credential file.
        let mut plain = one.clone();
        plain.name = "plain".to_owned();
        plain.api_server = None;
        plain.api_ca_file = None;
        plain.api_token_file = None;
        let probe = Probe {
            lock: None,
            limit: std::time::Duration::from_millis(200),
            total: std::time::Duration::from_secs(10),
            slow: Some(std::sync::Arc::new(|role, key| {
                (role == Role::Credentials && key == "two")
                    .then(|| std::time::Duration::from_secs(3600))
            })),
        };
        let reads = Reads::detached(&probe);
        let began = std::time::Instant::now();
        let none = token_read(&reads, &plain, &keys, "api_token").await;
        let first = token_read(&reads, &one, &keys, "api_token").await;
        let cut = token_read(&reads, &two, &keys, "api_token").await;
        assert!(began.elapsed() < std::time::Duration::from_secs(5));
        assert_eq!(
            (none.0.is_none(), none.1.is_empty()),
            (true, true),
            "{none:?}"
        );
        assert!(
            first.0.is_some() && first.1.is_empty() && first.2.is_empty(),
            "{first:?}"
        );
        assert!(cut.0.is_none(), "{cut:?}");
        assert_eq!(cut.1, vec!["api_token".to_owned()]);
        assert!(
            cut.2[0].contains("the credential files of the backends did not answer within 0.2 s"),
            "{cut:?}"
        );
    }
}
