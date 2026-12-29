//! What every handler shares, and the small implementations other crates
//! expect from the hub: the space resolver and the connector of the proxy.

use openseat_auth::Auth;
use openseat_content::Registry;
use openseat_deploy::spec_builder::effective_settings;
use openseat_deploy::{AddressRule, DeployConfig, Deployer};
use openseat_dispatch::{Dispatcher, Lease, Refusal, Request};
use openseat_exec::set::Backends;
use openseat_exec::{Capabilities, Established, Work};
use openseat_proxy::{
    BoxIo, Connector, DispatcherSlots, Grant, Resolved, Slots, SpaceResolver, SpaceRoute,
};
use openseat_store::HubStore;
use openseat_store::model::Space;
use openseat_store::repo::{AddressRepo, BackendRepo, DeploymentRepo, SpaceRepo};
use openseat_store::sqlite::EventWriter;
use openseat_telemetry::Metrics;
use openseat_types::ErrorCode;
use openseat_types::api::addresses::AddressKind;
use openseat_types::api::backends::BackendState;
use openseat_types::config::{HubConfig, Protection};
use openseat_types::id::SpaceId;
use openseat_types::paths::Layout;
use openseat_types::plan::SlotUnit;
use openseat_types::ports::{PortFuture, Signer};
use openseat_types::settings::Identity;
use std::collections::HashMap;
use std::io;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Milliseconds since the Unix epoch.
pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

/// Everything the handlers use. One per Hub, shared.
pub struct App {
    pub config: HubConfig,
    pub layout: Layout,
    pub store: HubStore,
    pub events: EventWriter,
    pub auth: Auth<HubStore>,
    pub deployer: Deployer<HubStore>,
    pub dispatcher: Dispatcher,
    /// The backends of the Hub. Every call goes to the backend the store
    /// records for what it is about, and to no other.
    pub backends: Arc<Backends>,
    pub registry: Arc<Registry>,
    pub resolver: Arc<StoreResolver>,
    pub metrics: Option<Metrics>,
    pub signer: Arc<dyn Signer>,
    /// The Hub's own origin, as browsers see it.
    pub hub_origin: String,
    /// The dashboard's page and files, when it is on, and the count of
    /// the violations of its policy that browsers reported.
    pub dashboard: crate::dashboard::Dashboard,
    /// The certificates of `content.certificates` that could be read at
    /// start. They decide which custom domains can be served.
    pub certificates: Arc<crate::certs::Certificates>,
    /// The aliases with open WebSockets, which end when their alias is
    /// removed.
    pub open_addresses: Arc<openseat_proxy::OpenAddresses>,
    /// The streams users follow, to bound them.
    pub follows: Arc<crate::api::follow::Follows>,
    /// The uploads of bundles in progress, to bound them.
    pub bundle_uploads: Arc<crate::api::uploads::Uploads>,
    /// The uploads of foreign bundles in progress, to bound them apart
    /// from those of bundles.
    pub held_uploads: Arc<crate::api::uploads::Uploads>,
    /// Who may ask for a detection now.
    pub detects: Arc<crate::api::content_types::DetectGate>,
    /// The places for counting a volume because somebody asked.
    pub measures: Arc<crate::api::volumes::Measures>,
    /// Checks a submitted content type definition in a process of its
    /// own.
    pub checker: crate::eval_child::Checker,
    /// The Hub sockets of the units, and each backend as it makes them,
    /// by the backend's name.
    pub hub_sockets: Arc<crate::hub_socket::HubSockets>,
    pub socket_backends: Vec<(String, Arc<crate::hub_socket::SocketBackend>)>,
    /// The gate of the sweep of pods without a row of each backend whose
    /// instances are pods (stage 6, C35), as its kind has it now.
    pub sweep_gates: openseat_exec::remote::machine::SweepGates,
    /// The Hub's start, over when its recovery is: until then a cluster
    /// that could not be reached once is not asked again.
    pub(crate) starting: Mutex<Option<openseat_exec::remote::machine::HubStart>>,
    /// Integrations with external services, and users' connections.
    pub integrations: Arc<openseat_integrations::Integrations<HubStore>>,
    /// The mail server, when `[email]` sets one that can be used.
    pub mail: Option<Arc<openseat_mail::Smtp>>,
    /// The client and the lists of notifications, when
    /// `notifications.enabled` is set (webhooks, W4).
    pub notifications: Option<Arc<crate::notify::Notifications>>,
    /// The protections each backend's probes last decided (stage 4).
    pub safeguards: Arc<crate::safeguards::Decided>,
    /// What makes the database this Hub's: the `hub` lease on PostgreSQL,
    /// renewed in the background, or the lock on the SQLite file (C44).
    pub holding: Arc<crate::database::Holding>,
    /// `hub.lock` on the shared volume, held for the Hub's life (stage 6,
    /// C89): a Hub with a `kubernetes` backend has it, and its gate is
    /// what every change to the installation asks first.
    pub hub_lock: Option<Arc<crate::hub_lock::HubLock>>,
    /// The reads of `admin status` that were cut off and have not ended
    /// yet, so that asking again leaves no more waiting behind.
    pub status_busy: Arc<crate::api::status_reads::Busy>,
    /// What the poll for spaces below their minimum and the comparison of
    /// places use; set where places are asked for among the nodes of a
    /// cluster.
    pub placing: Option<(HubStore, crate::placement::Respec)>,
    /// Set at start when the Hub's user can change the configuration file
    /// on a Hub whose content runs as that user
    /// ([`crate::check::writable_config_warning`]).
    pub config_file_warning: std::sync::OnceLock<String>,
}

impl App {
    pub fn now(&self) -> i64 {
        now_ms()
    }

    /// The protections the backend `name` requires. None for a name that
    /// is not configured.
    pub fn required_protections(&self, name: &str) -> Vec<Protection> {
        self.backends
            .get(name)
            .map(|named| config_protections(&named.required))
            .unwrap_or_default()
    }

    /// The declarations of the backend `name`, if it is configured.
    pub fn capabilities(&self, name: &str) -> Option<Capabilities> {
        self.backends
            .get(name)
            .map(|named| named.backend.capabilities())
    }

    /// The backend a space is on: the one recorded for it, or for a space
    /// on none yet the default, where its first deployment puts it.
    pub fn backend_of(&self, space: &Space) -> String {
        space
            .backend
            .clone()
            .unwrap_or_else(|| self.backends.default_name().to_owned())
    }

    /// How a protection is established, for an operator.
    pub fn established_text(state: &Established) -> String {
        match state {
            Established::Tested => "present (tested)".to_owned(),
            Established::Derived { from } => format!("present ({from})"),
            Established::Partial { limit } => format!("PARTIAL: {limit}"),
            Established::Missing { reason } => format!("MISSING: {reason}"),
            Established::Pending { reason } => format!("PENDING: {reason}"),
        }
    }

    /// The required protections the backend of `space` lacks. A backend
    /// that is not configured is refused with `backend.missing`: nothing
    /// falls to another.
    pub fn missing_protections(
        &self,
        space: &Space,
        works: &[Work],
    ) -> Result<(String, Vec<Protection>), openseat_types::Error> {
        let name = self.backend_of(space);
        let missing = self.missing_protections_on(&name, works)?;
        Ok((name, missing))
    }

    /// The required protections the backend `name` lacks for any of
    /// `works` (the columns of the work asked for; R2); `backend.missing`
    /// when it is not configured.
    pub fn missing_protections_on(
        &self,
        name: &str,
        works: &[Work],
    ) -> Result<Vec<Protection>, openseat_types::Error> {
        let named = self
            .backends
            .get(name)
            .ok_or_else(|| openseat_exec::error::Error::Missing(name.to_owned()))?;
        Ok(missing_protections(
            &named.backend.capabilities(),
            &config_protections(&named.required),
            works,
        ))
    }

    /// Whether spaces of this Hub may be made `public`. While the
    /// safeguards apply (C50), a Hub whose content could read what the
    /// Hub's user reads shows nothing to the world.
    pub fn public_spaces_allowed(&self) -> bool {
        !self.safeguards_apply()
    }

    /// The declarations of every backend, the default first.
    pub fn all_capabilities(&self) -> Vec<Capabilities> {
        all_capabilities(&self.backends)
    }

    /// What an operator is warned about: the configuration's warnings,
    /// with the backends' own standing warnings first, then each space a
    /// move holds (C119, C122). The rows of what deletions and moves
    /// still have to remove are read from the store by
    /// [`App::all_warnings`] (C126(4)).
    pub fn warnings(&self) -> Vec<String> {
        let mut all = warnings(&self.config, &self.all_capabilities());
        all.extend(self.config_file_warning.get().cloned());
        all.extend(self.deployer.held_moves());
        all.extend(self.deployer.uncancelled_runs());
        all
    }

    /// [`App::warnings`], then each row of remains (C126(4)).
    pub async fn all_warnings(&self) -> Vec<String> {
        let mut all = self.warnings();
        all.extend(self.deployer.remains_warnings().await);
        all
    }

    /// Forgets what is cached about a space after it changed.
    pub fn space_changed(&self, space: &Space) {
        self.resolver.invalidate(space.name.as_str());
        self.resolver.invalidate_space(space.id);
        self.auth.cache().invalidate(space.id);
    }

    /// Forgets what is cached about one address, so that an alias serves
    /// from the moment it is added and no longer once it is removed.
    pub fn address_changed(&self, space: &Space, value: &str) {
        self.resolver.invalidate(value);
        self.space_changed(space);
    }
}

/// The protections of the configuration as the backends name them.
pub fn exec_protections(list: &[Protection]) -> Vec<openseat_exec::Protection> {
    list.iter()
        .filter_map(|p| {
            openseat_exec::Protection::ALL
                .into_iter()
                .find(|e| e.as_str() == p.as_str())
        })
        .collect()
}

/// The protections of a backend as the configuration names them.
pub fn config_protections(list: &[openseat_exec::Protection]) -> Vec<Protection> {
    list.iter()
        .filter_map(|e| {
            Protection::ALL
                .into_iter()
                .find(|p| p.as_str() == e.as_str())
        })
        .collect()
}

/// The columns a deployment or a rebuild needs: its instances' and its
/// builds' (C139(2)).
pub const DEPLOYMENT_WORK: [Work; 2] = [Work::Instances, Work::Builds];

/// The column a run of a job needs: the runs' own (C139(2)).
pub const RUN_WORK: [Work; 1] = [Work::Runs];

/// Whether a backend has a protection, by the name the configuration uses,
/// for each of `works`: each column gates its own work only (C139(2), R2).
pub fn has_protection(caps: &Capabilities, protection: Protection, works: &[Work]) -> bool {
    caps.protections
        .iter()
        .find(|report| report.protection.as_str() == protection.as_str())
        .is_some_and(|report| works.iter().all(|work| report.of(*work).is_present()))
}

/// How a protection is established, for an operator.
pub fn established_text(state: &Established) -> String {
    match state {
        Established::Tested => "present (tested)".to_owned(),
        Established::Derived { from } => format!("present ({from})"),
        Established::Partial { limit } => format!("PARTIAL: {limit}"),
        Established::Missing { reason } => format!("MISSING: {reason}"),
        Established::Pending { reason } => format!("PENDING: {reason}"),
    }
}

/// The required protections a backend lacks for any of `works`.
pub fn missing_protections(
    caps: &Capabilities,
    required: &[Protection],
    works: &[Work],
) -> Vec<Protection> {
    required
        .iter()
        .copied()
        .filter(|p| !has_protection(caps, *p, works))
        .collect()
}

/// The declarations of every backend of the set, the default first.
pub fn all_capabilities(backends: &Backends) -> Vec<Capabilities> {
    let default = backends.default_name();
    let mut names = backends.names();
    names.sort_by_key(|name| *name != default);
    names
        .into_iter()
        .filter_map(|name| backends.get(name))
        .map(|named| named.backend.capabilities())
        .collect()
}

/// The warnings shown at start, in `check` and in `admin status`. The
/// standing warning of a testing-only backend is always the first line;
/// each backend's warning and note come before the configuration's.
pub fn warnings(config: &HubConfig, caps: &[Capabilities]) -> Vec<String> {
    let mut all = Vec::new();
    for caps in caps {
        if let Some(warning) = &caps.warning {
            all.push(warning.clone());
        }
    }
    for caps in caps {
        if let Some(note) = &caps.note {
            all.push(note.clone());
        }
    }
    all.extend(config.warnings());
    all
}

struct Cached {
    route: SpaceRoute,
    at: Instant,
}

/// What the resolver remembers: the addresses it found, and apart from
/// them the names it did not find.
///
/// The two are bounded apart. Anyone can ask for names that do not exist,
/// without signing in; such names fill only their own part, and what is
/// dropped when that is full are other names that do not exist, never the
/// addresses of spaces.
#[derive(Default)]
struct RouteCache {
    found: HashMap<String, Cached>,
    missing: HashMap<String, Instant>,
    /// Counts the invalidations. An answer that was read from the store
    /// while one happened may be older than the change, and is not kept.
    generation: u64,
}

impl RouteCache {
    const FOUND: usize = 10_000;
    const MISSING: usize = 2_000;

    /// The answer for a name, if one no older than `age` is kept.
    fn get(&self, key: &str, age: Duration) -> Option<Option<SpaceRoute>> {
        if let Some(cached) = self.found.get(key) {
            return (cached.at.elapsed() < age).then(|| Some(cached.route.clone()));
        }
        let at = self.missing.get(key)?;
        (at.elapsed() < age).then_some(None)
    }

    /// Keeps an answer read from the store, unless something was
    /// invalidated since `generation` was read: then the answer may show
    /// the state before the change, such as an alias that was removed
    /// meanwhile. Returns whether it was kept.
    fn keep(&mut self, key: &str, route: Option<SpaceRoute>, generation: u64) -> bool {
        if generation != self.generation {
            return false;
        }
        let at = Instant::now();
        match route {
            Some(route) => {
                self.missing.remove(key);
                if self.found.len() >= Self::FOUND && !self.found.contains_key(key) {
                    self.found.clear();
                }
                self.found.insert(key.to_owned(), Cached { route, at });
            }
            None => {
                self.found.remove(key);
                if self.missing.len() >= Self::MISSING && !self.missing.contains_key(key) {
                    self.missing.clear();
                }
                self.missing.insert(key.to_owned(), at);
            }
        }
        true
    }

    fn forget(&mut self, key: &str) {
        self.generation += 1;
        self.found.remove(key);
        self.missing.remove(key);
    }

    fn forget_space(&mut self, space: SpaceId) {
        self.generation += 1;
        self.found
            .retain(|_, cached| cached.route.space_id != space);
        // A name that was not found may be an address of the space now.
        self.missing.clear();
    }

    fn forget_all(&mut self) {
        self.generation += 1;
        self.found.clear();
        self.missing.clear();
    }
}

/// Which custom domains can be served, as worked out at start.
pub struct ServableDomains {
    /// `content.tls_terminated_upstream`: every attached domain is.
    pub upstream: bool,
    pub certificates: Arc<crate::certs::Certificates>,
}

impl ServableDomains {
    /// Whether a custom domain can be served: a proxy in front ends TLS
    /// for it, or a listed certificate covers it.
    pub fn can_serve(&self, domain: &str) -> bool {
        self.upstream || self.certificates.covers(domain)
    }
}

/// The origin of an address's URL: the scheme, the host and the port.
fn origin_of(url: &str) -> String {
    let after_scheme = url.find("://").map_or(0, |at| at + 3);
    match url[after_scheme..].find('/') {
        Some(end) => url[..after_scheme + end].to_owned(),
        None => url.to_owned(),
    }
}

/// The origins of a space's own addresses that can be served: a request
/// from a page of one of them is from the space itself. A domain without
/// a certificate is not one. In `host` mode a space with a domain is not
/// served on the content host, whose origin every space shares, so its
/// addresses there are not among them.
fn own_origins<'a>(
    addresses: impl Iterator<Item = (&'a str, AddressKind)>,
    host_mode: bool,
    can_serve: impl Fn(&str) -> bool,
    url: impl Fn(&str, AddressKind) -> String,
) -> Vec<String> {
    let addresses: Vec<_> = addresses.collect();
    let has_domain = addresses
        .iter()
        .any(|(_, kind)| *kind == AddressKind::Domain);
    let mut origins: Vec<String> = addresses
        .into_iter()
        .filter(|(value, kind)| match kind {
            AddressKind::Domain => can_serve(value),
            _ => !(host_mode && has_domain),
        })
        .map(|(value, kind)| origin_of(&url(value, kind)))
        .collect();
    origins.sort();
    origins.dedup();
    origins
}

/// Finds a space by one of its addresses in the store. Answers are kept
/// for a few seconds, and for `access.max_stale` while the database cannot
/// be reached, so that proxying survives a database outage.
pub struct StoreResolver {
    store: HubStore,
    deploy: DeployConfig,
    pub domains: ServableDomains,
    ttl: Duration,
    max_stale: Duration,
    cache: Mutex<RouteCache>,
}

impl StoreResolver {
    /// How long an answer is used without asking the store again. Changes
    /// made through this Hub's API invalidate at once.
    pub const TTL: Duration = Duration::from_secs(5);

    pub fn new(
        store: HubStore,
        deploy: DeployConfig,
        max_stale: Duration,
        domains: ServableDomains,
    ) -> Self {
        Self {
            store,
            deploy,
            domains,
            ttl: Self::TTL,
            max_stale,
            cache: Mutex::new(RouteCache::default()),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, RouteCache> {
        self.cache.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Forgets the answer for one address.
    pub fn invalidate(&self, address: &str) {
        self.lock().forget(address);
    }

    /// Forgets the answers for every address of a space.
    pub fn invalidate_space(&self, space: SpaceId) {
        self.lock().forget_space(space);
    }

    pub fn invalidate_all(&self) {
        self.lock().forget_all();
    }

    async fn load(&self, value: &str) -> Result<Option<SpaceRoute>, ()> {
        // Every address is a row of one table, the one made from the
        // space's name too, so a name and an alias cannot be confused.
        let Some(address) = self.store.address_by_value(value).await.map_err(drop)? else {
            return Ok(None);
        };
        let Some(space) = self.store.space(address.space_id).await.map_err(drop)? else {
            return Ok(None);
        };
        let addresses = self
            .store
            .addresses_of_space(space.id)
            .await
            .map_err(drop)?;
        let has_domain = addresses.iter().any(|a| a.kind == AddressKind::Domain);
        let host_mode = matches!(self.deploy.address, AddressRule::Host { .. });
        let own_origins = own_origins(
            addresses.iter().map(|a| (a.value.as_str(), a.kind)),
            host_mode,
            |domain| self.domains.can_serve(domain),
            |value, kind| self.deploy.address_url(value, kind),
        );
        let version = match space.active_version_id {
            Some(id) => self.store.version(id).await.map_err(drop)?,
            None => None,
        };
        // A space that was never deployed has no plan; the dispatcher
        // refuses its requests, so these values are never used.
        let mut route = SpaceRoute {
            space_id: space.id,
            address_id: address.id,
            alias: address.kind == AddressKind::Alias,
            domain: address.kind == AddressKind::Domain,
            has_domain,
            own_origins,
            name: space.name.clone(),
            strip_prefix: true,
            base_path_header: None,
            slot_unit: SlotUnit::Request,
            identity: Identity::Header,
            request_timeout: Duration::from_secs(60),
            // Not a space setting in this release.
            allowed_origins: Vec::new(),
            pass_authorization: false,
            connect_identity: false,
            elsewhere: !openseat_deploy::owner_runs_here(&space.owner),
        };
        // A script or a document has no instance to route to: its output
        // is served as files, and these values are not used either.
        // A version this release cannot read has a stand-in plan: nothing
        // is derived from it (C13, §7).
        if let Some(plan) = version
            .as_ref()
            .filter(|version| version.not_understood.is_none())
            .and_then(|version| version.plan.service())
        {
            route.slot_unit = plan.slot_unit;
            route.strip_prefix = plan.routing.strip_prefix;
            route.base_path_header = plan.routing.base_path_header.clone();
            if let Ok(settings) = effective_settings(&space.settings, plan, &self.deploy) {
                route.identity = settings.identity;
                route.request_timeout = settings.request_timeout.as_std();
                route.pass_authorization = settings.pass_authorization;
            }
            route.connect_identity = space.settings.compat.connect_identity.unwrap_or(false);
        }
        Ok(Some(route))
    }
}

impl SpaceResolver for StoreResolver {
    fn resolve<'a>(&'a self, address: &'a str) -> PortFuture<'a, Resolved> {
        Box::pin(async move {
            let key = address;
            let answer = |route: &Option<SpaceRoute>| match route {
                Some(route) => Resolved::Found(route.clone()),
                None => Resolved::NotFound,
            };
            // The generation is read before the store is: a change that
            // is invalidated while the store is read is then noticed.
            let generation = {
                let cache = self.lock();
                if let Some(route) = cache.get(key, self.ttl) {
                    return answer(&route);
                }
                cache.generation
            };
            match self.load(key).await {
                Ok(route) => {
                    let resolved = answer(&route);
                    self.lock().keep(key, route, generation);
                    resolved
                }
                Err(()) => match self.lock().get(key, self.max_stale) {
                    Some(route) => answer(&route),
                    None => Resolved::Unavailable,
                },
            }
        })
    }
}

/// Opens connections to instances through the backend each runs on.
pub struct BackendConnector(pub Arc<Backends>);

impl Connector for BackendConnector {
    fn connect<'a>(&'a self, lease: &'a Lease) -> PortFuture<'a, io::Result<BoxIo>> {
        Box::pin(async move {
            let stream = self
                .0
                .connect(lease.instance())
                .await
                .map_err(|e| io::Error::other(e.message))?;
            Ok(Box::new(stream) as BoxIo)
        })
    }
}

/// The proxy's slots: the dispatcher's, and for a space on a stopped or
/// missing backend, which the dispatcher no longer runs, `503`
/// `backend.stopped` or `backend.missing` on the error page in place of
/// "not deployed" or the starting page (C32, C59). A granted slot is
/// never delayed by the check.
pub struct BackendSlots {
    pub slots: DispatcherSlots,
    pub store: HubStore,
    pub backends: Arc<Backends>,
    /// In a cluster: gives this node the spec of a space it was never told
    /// of, so that it can answer for a space another node holds (C98).
    pub respec: Option<crate::placement::Respec>,
    /// The spaces that were just asked for, and when.
    pub respecced: std::sync::Mutex<std::collections::HashMap<SpaceId, std::time::Instant>>,
}

/// How long a page on a stopped or missing backend waits before it
/// tries again.
const BACKEND_RETRY: Duration = Duration::from_secs(60);

impl BackendSlots {
    /// Why the backend of `space` runs nothing, if it does not.
    pub async fn backend_refusal(&self, space: SpaceId) -> Option<Refusal> {
        let name = self.store.space_backend(space).await.ok()??;
        let (code, message) = match self.backends.state_of(&name).await.ok()? {
            BackendState::Stopped | BackendState::Unknown => (
                ErrorCode::BackendStopped,
                format!(
                    "This space is unavailable: the administrator stopped its backend `{name}`. \
                     It is back when the backend is opened again."
                ),
            ),
            BackendState::Missing => (
                ErrorCode::BackendMissing,
                format!(
                    "This space is unavailable: its backend `{name}` is not in the Hub's \
                     configuration. It is back when the administrator puts the entry back."
                ),
            ),
            BackendState::Open | BackendState::Closed => return None,
        };
        Some(Refusal {
            code,
            message,
            retry_after: BACKEND_RETRY,
            holder: None,
        })
    }
}

impl BackendSlots {
    /// A space this node has no spec of, though the database says it has
    /// an active version: this node is asked to build the spec now, and
    /// the request is told to come again (C98). A space whose owner
    /// is not known gets no spec here: the request is refused as the proxy refuses
    /// it once this node's route of the space is read again. `None` where
    /// the space is really not deployed, or this node is no member of a
    /// cluster.
    async fn told_to_wait(&self, space: SpaceId, refusal: &Refusal) -> Option<Grant> {
        use openseat_store::repo::SpaceRepo;
        let respec = self.respec.as_ref()?;
        if refusal.code != ErrorCode::SpaceNotDeployed || refusal.holder.is_some() {
            return None;
        }
        let row = self.store.space(space).await.ok()??;
        if !openseat_deploy::owner_runs_here(&row.owner) {
            return Some(Grant::Refused(Refusal {
                code: ErrorCode::NodeSpaceElsewhere,
                message: openseat_proxy::OWNER_NOT_KNOWN.to_owned(),
                retry_after: refusal.retry_after,
                holder: None,
            }));
        }
        row.active_version_id?;
        let again = {
            let mut asked = self.respecced.lock().unwrap_or_else(|e| e.into_inner());
            let now = std::time::Instant::now();
            let fresh = asked
                .get(&space)
                .is_some_and(|at| now.duration_since(*at) < Duration::from_secs(2));
            if !fresh {
                asked.insert(space, now);
            }
            !fresh
        };
        if again {
            respec(space);
        }
        Some(Grant::Wait(openseat_dispatch::Wait {
            retry_after: Duration::from_secs(1),
        }))
    }
}

impl Slots for BackendSlots {
    fn acquire(&self, space: SpaceId, request: Request) -> PortFuture<'_, Grant> {
        Box::pin(async move {
            match self.slots.acquire(space, request).await {
                Grant::Granted(slot) => Grant::Granted(slot),
                Grant::Refused(refusal) if self.respec.is_some() => {
                    if let Some(told) = self.told_to_wait(space, &refusal).await {
                        return told;
                    }
                    match self.backend_refusal(space).await {
                        Some(refusal) => Grant::Refused(refusal),
                        None => Grant::Refused(refusal),
                    }
                }
                other => match self.backend_refusal(space).await {
                    Some(refusal) => Grant::Refused(refusal),
                    None => other,
                },
            }
        })
    }
}

#[cfg(test)]
mod route_cache_tests {
    use super::*;
    use openseat_types::id::AddressId;

    fn route(name: &str, space: SpaceId) -> SpaceRoute {
        SpaceRoute {
            base_path_header: None,
            space_id: space,
            address_id: AddressId::new(),
            alias: true,
            domain: false,
            has_domain: false,
            own_origins: Vec::new(),
            name: name.parse().unwrap(),
            strip_prefix: true,
            slot_unit: SlotUnit::Request,
            identity: Identity::Header,
            request_timeout: Duration::from_secs(60),
            allowed_origins: Vec::new(),
            pass_authorization: false,
            connect_identity: false,
            elsewhere: false,
        }
    }

    const LONG: Duration = Duration::from_secs(60);

    #[test]
    fn an_answer_read_while_its_address_was_invalidated_is_not_kept() {
        let space = SpaceId::new();
        let mut cache = RouteCache::default();

        // An alias is removed while a request reads it from the store:
        // the answer of before the removal must not serve afterwards.
        let read_at = cache.generation;
        cache.forget("shop");
        assert!(!cache.keep("shop", Some(route("sales", space)), read_at));
        assert_eq!(cache.get("shop", LONG), None);

        // An alias is added while a request found nothing: the "not
        // found" of before must not hide it.
        let read_at = cache.generation;
        cache.forget_space(space);
        assert!(!cache.keep("shop", None, read_at));
        assert_eq!(cache.get("shop", LONG), None);
        let read_at = cache.generation;
        cache.forget_all();
        assert!(!cache.keep("shop", None, read_at));

        // Without a change in between, the answer is kept, and a later
        // answer replaces an earlier one of the other kind.
        let read_at = cache.generation;
        assert!(cache.keep("shop", None, read_at));
        assert_eq!(cache.get("shop", LONG), Some(None));
        assert!(cache.keep("shop", Some(route("sales", space)), read_at));
        assert!(matches!(cache.get("shop", LONG), Some(Some(_))));
        assert!(cache.missing.is_empty());
        assert_eq!(cache.get("shop", Duration::ZERO), None, "too old");
        cache.forget_space(space);
        assert_eq!(cache.get("shop", LONG), None);
    }

    #[test]
    fn names_that_do_not_exist_never_push_out_the_addresses_of_spaces() {
        let space = SpaceId::new();
        let mut cache = RouteCache::default();
        let generation = cache.generation;
        cache.keep("sales", Some(route("sales", space)), generation);
        for n in 0..3 * RouteCache::MISSING {
            assert!(cache.keep(&format!("no-such-{n}"), None, generation));
            assert!(cache.missing.len() <= RouteCache::MISSING);
        }
        assert!(matches!(cache.get("sales", LONG), Some(Some(_))));
        assert_eq!(cache.found.len(), 1);
    }
}

#[cfg(test)]
mod own_origin_tests {
    use super::*;

    fn origins(host_mode: bool, addresses: &[(&str, AddressKind)]) -> Vec<String> {
        let rule = if host_mode {
            AddressRule::Host {
                origin: "https://content.example-apps.com".into(),
            }
        } else {
            AddressRule::Subdomain {
                scheme: "https".into(),
                domain: "example-apps.com".into(),
            }
        };
        own_origins(
            addresses.iter().copied(),
            host_mode,
            |domain| domain != "bare.example.org",
            |value, kind| rule.url(value, kind),
        )
    }

    #[test]
    fn in_host_mode_the_content_host_is_no_own_origin_of_a_space_with_a_domain() {
        let name = ("sales", AddressKind::Generated);
        let alias = ("shop", AddressKind::Alias);
        let domain = ("sales.example.org", AddressKind::Domain);
        assert_eq!(
            origins(true, &[name, alias]),
            ["https://content.example-apps.com"]
        );
        assert_eq!(
            origins(true, &[name, alias, domain]),
            ["https://sales.example.org"]
        );
        // Also while the domain cannot be served: then the space has none.
        let bare = ("bare.example.org", AddressKind::Domain);
        assert!(origins(true, &[name, alias, bare]).is_empty());
        // In `subdomain` mode every address is a host of its own.
        assert_eq!(
            origins(false, &[name, alias, domain, bare]),
            [
                "https://sales.example-apps.com",
                "https://sales.example.org",
                "https://shop.example-apps.com",
            ]
        );
    }
}
