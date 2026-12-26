//! `GET /admin/status`: what an operator checks first.

use super::meta::meta_of;
use super::status_reads::{Probe, Reads, Role, Slot, Slow, Staging};
use super::versions::uploaded_of;
use super::{ApiResult, Caller, Query, ok, page};
use crate::state::{App, has_protection};
use axum::extract::State;
use axum::response::Response;
use openseat_auth::access;
use openseat_exec::env::Platform;
use openseat_exec::{Capabilities, Established};
use openseat_store::HubStore;
use openseat_store::model::ServesUploaded;
use openseat_store::repo::{DeploymentRepo, GalaxyRepo, UserRepo};
use openseat_types::api::admin::{
    AdminStatus, BackendStatus, DatabaseStatus, HeldEnvironment, HostBudget, NodeStatus,
    ProtectionStatus, UploadedProgram, VersionsStatus,
};
use openseat_types::api::{Page, PageQuery, Timestamp};
use openseat_types::config::Protection;
use openseat_types::galaxies::GalaxyName;
use openseat_types::id::{SpaceName, UserId, VersionId};
use openseat_types::permissions::{Perm, ScopeGrant};
use openseat_types::plan::PLAN_VERSION;
use openseat_types::units::ByteSize;
use std::path::Path;
use std::sync::Arc;

/// The first line a tool prints for `--version`, without the tool's name.
///
/// The tool is started on a thread of the blocking pool: starting a program
/// on a hard mount that does not answer waits, and no worker of the runtime
/// does.
pub async fn tool_version(tool: &Path) -> Option<String> {
    let tool = tool.to_owned();
    let output = tokio::task::spawn_blocking(move || {
        std::process::Command::new(tool)
            .arg("--version")
            .stdin(std::process::Stdio::null())
            .output()
    })
    .await
    .ok()?
    .ok()?;
    let text = String::from_utf8_lossy(&output.stdout);
    let line = text.lines().next()?.trim();
    let version = line.split_whitespace().nth(1).unwrap_or(line);
    (!version.is_empty()).then(|| version.to_owned())
}

pub fn host_name() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .or_else(|_| std::fs::read_to_string("/etc/hostname"))
        .map(|name| name.trim().to_owned())
        .unwrap_or_default()
}

pub fn platform_text() -> String {
    let platform = Platform::detect();
    format!("{} {} {}", platform.os, platform.os_version, platform.arch)
}

pub async fn status_of(app: &Arc<App>) -> AdminStatus {
    status_with(app, &Probe::of(app)).await
}

/// The answer of `admin status`, made with `probe`: which lock's gate
/// decides what is read, how long a read may take, and, for the tests,
/// which reads are slow. A part that was not read is named in `unknown`
/// and said among the warnings ([`Reads`]). It is the operator's: it names
/// every space there is to name.
pub async fn status_with(app: &Arc<App>, probe: &Probe) -> AdminStatus {
    status_for(app, probe, None).await
}

/// [`status_with`] as `reader` is answered.
async fn status_for(app: &Arc<App>, probe: &Probe, reader: Option<Reader>) -> AdminStatus {
    let reads = Reads::new(app, probe);
    // The default backend, by its name; the others are shown by
    // `GET /api/v1/admin/backends`.
    let default = app.backends.default_name().to_owned();
    let entry = openseat_exec::kinds::entries(&app.config)
        .into_iter()
        .find(|entry| entry.name == default)
        .cloned()
        .unwrap_or_else(|| app.config.default_backend().clone());
    // What the backend declares now, which is what a deployment that
    // requires a protection reads: one a probe left pending is shown
    // pending, not as what an earlier probe decided (C109).
    let caps = app.capabilities(&default).unwrap_or_else(|| {
        Capabilities::uniform(&default, &Established::missing("not configured"))
    });
    // What the safeguards hold (B2).
    let held = app.protection_caps(&default);
    let required = app.required_protections(&default);
    let protections: Vec<ProtectionStatus> = Protection::ALL
        .into_iter()
        .map(|name| {
            let kept = crate::state::exec_protections(&[name]).into_iter().next();
            let pending = kept.and_then(|p| caps.report(p)).is_some_and(|r| {
                r.columns()
                    .iter()
                    .any(|c| matches!(c, Established::Pending { .. }))
            });
            let held_missing = kept.and_then(|p| held.as_ref()?.report(p)).and_then(|r| {
                r.columns()
                    .into_iter()
                    .find(|s| s.is_missing_or_partial())
                    .map(crate::state::established_text)
            });
            ProtectionStatus {
                name,
                present: has_protection(&caps, name, &openseat_exec::Work::ALL)
                    && held_missing.is_none(),
                required: required.contains(&name),
                pending,
                decided_at: kept
                    .and_then(|p| {
                        openseat_exec::Work::ALL
                            .into_iter()
                            .filter_map(|work| app.safeguards.decided_at(&default, p, work))
                            .max()
                    })
                    .map(openseat_types::api::Timestamp::from_millis),
                held_missing,
            }
        })
        .collect();
    // What a deployment reads: the declarations, of the instances' and the
    // builds' columns (R2); runs are gated by their own.
    let ready = protections
        .iter()
        .all(|p| has_protection(&caps, p.name, &crate::state::DEPLOYMENT_WORK) || !p.required);
    // What the dispatcher runs now, and the memory its instances are
    // limited to (from the specs it holds: nothing is read for it).
    let mut instances = 0u32;
    let mut memory = 0u64;
    for space in app.dispatcher.spaces() {
        let Some(status) = app.dispatcher.status(space) else {
            continue;
        };
        for instance in status.instances.iter().filter(|i| !i.state.is_terminal()) {
            instances += 1;
            // An adopted instance of a spec the space no longer wants has
            // none of its own: the space's current one stands for it.
            if let Some(each) = instance.memory.or(status.memory) {
                memory += each.as_bytes();
            }
        }
    }
    // What the answer reads from the database, on one task, each read
    // within 2 s of the one before and all of them within 10 s (C89,
    // C105): what is not read is unknown, what answered is shown.
    let db = Arc::new(Db::new());
    reads
        .staged(
            Role::Database,
            db.clone(),
            read_db(Arc::clone(app), db.clone(), reads.slow_hook(), reader),
        )
        .await;
    let (ping, remains, held, facts) = (
        db.ping.take(),
        db.remains.take(),
        db.held.take(),
        db.facts.take(),
    );
    let meta = meta_of(app);
    // What the store cannot say is left at nothing: the status is shown
    // also while the database is not reachable.
    let backends = super::backends::status_backend_infos(app, &reads, facts.as_ref()).await;
    AdminStatus {
        node: NodeStatus {
            // The node's name: `local` on SQLite unless `node.name` is set.
            id: app
                .holding
                .member()
                .map_or(openseat_types::config::SQLITE_NODE_NAME, |member| {
                    member.name()
                })
                .to_owned(),
            host: host_name(),
            platform: platform_text(),
        },
        backend: BackendStatus {
            name: entry.name,
            kind: entry.kind,
            protections,
            ready,
        },
        database: DatabaseStatus {
            kind: app.store.kind().as_str().to_owned(),
            // Not known is shown as not available, and named in `unknown`.
            available: ping.unwrap_or(false),
            schema_version: u32::try_from(HubStore::schema_version()).unwrap_or(0),
        },
        versions: VersionsStatus {
            hub: meta.server_version,
            api: meta.api_versions,
            project_schema: meta.project_schema_versions,
            plan: PLAN_VERSION,
            uv: {
                let uv = app.config.tools.uv.clone();
                reads
                    .run(Role::Tools, &["versions.uv"], async move {
                        tool_version(&uv).await
                    })
                    .await
                    .flatten()
            },
            renv: (!app.config.interpreters.r.is_empty())
                .then(|| app.config.tools.renv_version.clone()),
        },
        host_budget: HostBudget {
            instances,
            max_instances: app.config.limits.host_instances,
            memory: ByteSize::from_bytes(memory),
            max_memory: app.config.limits.host_memory,
        },
        content_mode: app.config.content.mode,
        warnings: {
            // What the store and the data directory say; what is not read
            // is left out and named.
            let mut warnings = app.warnings();
            warnings.extend(remains.unwrap_or_default());
            warnings.extend(held.unwrap_or_default());
            let backends_set = Arc::clone(&app.backends);
            warnings.extend(
                reads
                    .run(Role::Notes, &["warnings"], async move {
                        backends_set.unreadable_notes().await
                    })
                    .await
                    .unwrap_or_default(),
            );
            // C35: a sweep that is shut waits for the operator.
            warnings.extend(super::backends::sweep_warnings(&backends));
            // C83: the token of a Hub outside near its end.
            warnings.extend(super::backends::token_warnings(&backends));
            // C89: `hub.lock` not confirmed in its window, or lost.
            warnings.extend(
                probe
                    .lock
                    .as_ref()
                    .and_then(|lock| lock.warning())
                    .map(|text| format!("hub.lock: {text}")),
            );
            // C96 (2): a backend whose machine stood down waits for the
            // operator.
            warnings.extend(
                app.sweep_gates
                    .all_stood_down()
                    .into_iter()
                    .map(|(name, why)| format!("backend `{name}`: PROBLEM: {why}")),
            );
            // What was not read, and why (C89, C105).
            warnings.extend(reads.warnings());
            warnings
        },
        backends,
        environments_held: app
            .backends
            .held_environments()
            .into_iter()
            .map(|(key, failure)| HeldEnvironment {
                key,
                backend: failure.backend,
                code: failure.error.code,
                message: failure.error.message,
                since: openseat_types::api::Timestamp::from_millis(failure.since),
                tries: failure.tries,
            })
            .collect(),
        uploaded_programs_switched_off: db.programs.take().unwrap_or_default(),
        ownerless: db.ownerless.take().unwrap_or_default(),
        unknown: reads.unknown(),
    }
}

/// The part of the answer that names the spaces with an uploaded program.
const PROGRAMS: &str = "uploaded_programs_switched_off";

/// The part of the answer that names the galaxies without an owner.
const OWNERLESS: &str = "ownerless";

/// What `admin status` reads from the database: each part is put as its
/// read ends.
struct Db {
    ping: Slot<bool>,
    remains: Slot<Vec<String>>,
    held: Slot<Vec<String>>,
    facts: Slot<super::backends::StoreFacts>,
    programs: Slot<Vec<SpaceName>>,
    ownerless: Slot<Vec<GalaxyName>>,
}

impl Db {
    fn new() -> Db {
        Db {
            ping: Slot::new("database"),
            remains: Slot::new("warnings"),
            held: Slot::new("warnings"),
            facts: Slot::new("backends"),
            programs: Slot::new(PROGRAMS),
            ownerless: Slot::new(OWNERLESS),
        }
    }
}

impl Staging for Db {
    fn waiting(&self) -> Vec<(&'static str, std::time::Instant)> {
        [
            self.ping.waiting(),
            self.remains.waiting(),
            self.held.waiting(),
            self.facts.waiting(),
            self.programs.waiting(),
            self.ownerless.waiting(),
        ]
        .into_iter()
        .flatten()
        .collect()
    }
}

/// The reads, side by side: one that does not answer holds back none of
/// the others.
async fn read_db(app: Arc<App>, db: Arc<Db>, slow: Option<Slow>, reader: Option<Reader>) {
    // The stand-in for a slow read of a part, for the tests.
    let wait = |part: &'static str| {
        let delay = slow.as_ref().and_then(|slow| slow(Role::Database, part));
        async move {
            if let Some(delay) = delay {
                tokio::time::sleep(delay).await;
            }
        }
    };
    tokio::join!(
        async {
            wait("database").await;
            db.ping.put(app.store.background().ping().await)
        },
        async {
            wait("remains").await;
            db.remains.put(app.deployer.remains_warnings().await)
        },
        async {
            wait("held").await;
            db.held.put(held_warnings(&app).await)
        },
        async {
            wait("backends").await;
            let facts = super::backends::StoreFacts::read(&app, || db.facts.beat()).await;
            db.facts.put(facts);
        },
        async {
            wait(PROGRAMS).await;
            let beat = || db.programs.beat();
            // Left unanswered when it could not be read: nothing is not
            // what was found.
            if let Some(names) = switched_off(&app, reader.as_ref(), beat).await {
                db.programs.put(names);
            }
        },
        async {
            wait(OWNERLESS).await;
            if let Some(names) = without_owner(&app, reader.as_ref()).await {
                db.ownerless.put(names);
            }
        },
    );
}

/// For each unprotected backend, what the Hub holds that content there
/// may have read, as `check` and the start log say it: counts and space
/// names, never a value.
async fn held_warnings(app: &App) -> Vec<String> {
    let unprotected = app.unprotected_backends();
    if unprotected.is_empty() {
        return Vec::new();
    }
    let Ok(exposure) = crate::safeguards::Exposure::of(&app.store).await else {
        return Vec::new();
    };
    let default = app.backends.default_name();
    unprotected
        .iter()
        .map(|name| exposure.sentence(name, default))
        .filter(|sentence| !sentence.is_empty())
        .map(|sentence| format!("backend unprotected: {sentence}"))
        .collect()
}

pub async fn status(State(app): State<Arc<App>>, caller: Caller) -> ApiResult<Response> {
    let reader = Reader::of(&app, &caller);
    Ok(ok(&status_for(&app, &Probe::of(&app), Some(reader)).await))
}

/// The spaces whose active version is an uploaded program, by name, of
/// those the caller may open.
pub async fn binaries(
    State(app): State<Arc<App>>,
    caller: Caller,
    Query(query): Query<PageQuery>,
) -> ApiResult<Response> {
    let serve = app.store.list_serving_uploaded().await?;
    let serve = Reader::of(&app, &caller).opens(&app, serve).await?;
    let found = page(
        serve,
        |s| s.space.to_string(),
        query.after.as_deref(),
        query.limit,
    )?;
    let mut items = Vec::with_capacity(found.items.len());
    for serves in found.items {
        // The store lists no other.
        let Some(program) = uploaded_of(&serves.plan) else {
            continue;
        };
        items.push(UploadedProgram {
            version: u32::try_from(serves.number).unwrap_or(u32::MAX),
            deployed_by: deployed_by(&app, serves.version_id).await?,
            deployed_at: Timestamp::from_millis(serves.created_at),
            space: serves.space,
            program,
        });
    }
    Ok(ok(&Page {
        items,
        next: found.next,
    }))
}

/// The name of the account whose deployment made the version. `None` when
/// the deployment is no longer kept, or the account is gone.
async fn deployed_by(app: &App, version: VersionId) -> ApiResult<Option<String>> {
    let Some(made) = app.store.deployment_of_version(version).await? else {
        return Ok(None);
    };
    Ok(app.store.user(made.user_id).await?.map(|user| user.name))
}

/// Whose answer it is, where it names spaces: the account, and what its
/// credential covers.
struct Reader {
    user: UserId,
    grant: ScopeGrant,
    /// What the account holds, as this request was authenticated.
    subject: access::Subject,
}

impl Reader {
    fn of(app: &App, caller: &Caller) -> Reader {
        Reader {
            user: caller.user_id(),
            grant: caller.p.grant(),
            subject: caller.p.effective_subject(app.now()),
        }
    }

    /// Those of the spaces that the reader may open now.
    async fn opens(
        &self,
        app: &App,
        serve: Vec<ServesUploaded>,
    ) -> Result<Vec<ServesUploaded>, openseat_types::Error> {
        let ids: Vec<_> = serve.iter().map(|s| s.space_id).collect();
        let Some(reader) = app.auth.spaces_opened_now(self.user, &ids).await? else {
            return Ok(Vec::new());
        };
        Ok(serve
            .into_iter()
            .zip(reader.opened)
            .filter(|(serves, opened)| {
                *opened == Some(true)
                    && self
                        .grant
                        .covers(Some(&serves.space))
                        .contains(Perm::SpaceOpen)
            })
            .map(|(serves, _)| serves)
            .collect())
    }
}

/// The galaxies with no enabled account that is an owner itself, by name: all
/// for the operator, for a reader those it may open. `None` when they could
/// not be read.
async fn without_owner(app: &App, reader: Option<&Reader>) -> Option<Vec<GalaxyName>> {
    let mut left = app.store.background().ownerless_galaxies().await.ok()?;
    if let Some(reader) = reader {
        let covered = reader.grant.covers_galaxies().contains(Perm::GalaxyOpen);
        left.retain(|(id, _)| {
            covered && access::galaxy_permissions(&reader.subject, *id).contains(Perm::GalaxyOpen)
        });
    }
    Some(left.into_iter().map(|(_, name)| name).collect())
}

/// The names of the spaces that serve an uploaded program while the switch
/// is off, for the reader or, without one, for the operator. `None` when
/// they could not be read.
async fn switched_off(
    app: &App,
    reader: Option<&Reader>,
    progress: impl Fn(),
) -> Option<Vec<SpaceName>> {
    if app.config.rust.allow_binary {
        return Some(Vec::new());
    }
    let store = app.store.background();
    let mut serve = store.list_serving_uploaded().await.ok()?;
    progress();
    if let Some(reader) = reader {
        serve = reader.opens(app, serve).await.ok()?;
    }
    Some(serve.into_iter().map(|s| s.space).collect())
}
