//! What every handler shares, and the small implementations other crates
//! expect from the hub: the space resolver and the connector of the proxy.

use openseat_auth::Auth;
use openseat_content::Registry;
use openseat_deploy::spec_builder::effective_settings;
use openseat_deploy::{DeployConfig, Deployer};
use openseat_dispatch::{Dispatcher, Lease};
use openseat_exec::process::ProcessBackend;
use openseat_exec::systemd::SystemdBackend;
use openseat_exec::{Capabilities, DynBackend, Established};
use openseat_proxy::{BoxIo, Connector, Resolved, SpaceResolver, SpaceRoute};
use openseat_store::model::Space;
use openseat_store::repo::{AddressRepo, DeploymentRepo, SpaceRepo};
use openseat_store::sqlite::{EventWriter, SqliteStore};
use openseat_telemetry::Metrics;
use openseat_types::api::addresses::AddressKind;
use openseat_types::config::{BackendConfig, HubConfig, Protection};
use openseat_types::id::{SpaceId, SpaceName};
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

/// The backend of this Hub, by its kind where the kind matters.
#[derive(Clone)]
pub enum BackendHandle {
    Process(ProcessBackend),
    Systemd(Arc<SystemdBackend>),
}

impl BackendHandle {
    pub fn dynamic(&self) -> Arc<dyn DynBackend> {
        match self {
            BackendHandle::Process(b) => Arc::new(b.clone()),
            BackendHandle::Systemd(b) => Arc::clone(b) as Arc<dyn DynBackend>,
        }
    }

    pub fn environments(&self) -> Arc<dyn openseat_deploy::Environments> {
        match self {
            BackendHandle::Process(b) => Arc::new(b.clone()),
            BackendHandle::Systemd(b) => Arc::clone(b) as Arc<dyn openseat_deploy::Environments>,
        }
    }
}

/// Everything the handlers use. One per Hub, shared.
pub struct App {
    pub config: HubConfig,
    pub layout: Layout,
    pub store: SqliteStore,
    pub events: EventWriter,
    pub auth: Auth<SqliteStore>,
    pub deployer: Deployer<SqliteStore>,
    pub dispatcher: Dispatcher,
    pub backend: Arc<dyn DynBackend>,
    pub backend_handle: BackendHandle,
    pub backend_config: BackendConfig,
    pub registry: Arc<Registry>,
    pub resolver: Arc<StoreResolver>,
    pub metrics: Option<Metrics>,
    pub signer: Arc<dyn Signer>,
    /// The Hub's own origin, as browsers see it.
    pub hub_origin: String,
    /// The streams users follow, to bound them.
    pub follows: Arc<crate::api::follow::Follows>,
    /// Checks a submitted content type definition in a process of its
    /// own.
    pub checker: crate::eval_child::Checker,
}

impl App {
    pub fn now(&self) -> i64 {
        now_ms()
    }

    /// The protections the configuration requires of the backend.
    pub fn required_protections(&self) -> Vec<Protection> {
        self.config.required_protections(&self.backend_config)
    }

    /// The required protections the backend lacks, by name.
    /// How a protection is established, for an operator.
    pub fn established_text(state: &Established) -> String {
        match state {
            Established::Tested => "present (tested)".to_owned(),
            Established::Derived { from } => format!("present ({from})"),
            Established::Partial { limit } => format!("PARTIAL: {limit}"),
            Established::Missing { reason } => format!("MISSING: {reason}"),
        }
    }

    pub fn missing_protections(&self) -> Vec<Protection> {
        missing_protections(&self.backend.capabilities(), &self.required_protections())
    }

    /// Whether spaces of this Hub may be `public`. A backend that does not
    /// separate content from the Hub is not shown to the world.
    pub fn public_spaces_allowed(&self) -> bool {
        !self.backend_config.kind.testing_only()
    }

    /// What an operator is warned about: the configuration's warnings,
    /// with the backend's own standing warning first.
    pub fn warnings(&self) -> Vec<String> {
        warnings(&self.config, &self.backend.capabilities())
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

/// Whether a backend has a protection, by the name the configuration uses.
pub fn has_protection(caps: &Capabilities, protection: Protection) -> bool {
    caps.protections
        .iter()
        .find(|report| report.protection.as_str() == protection.as_str())
        .is_some_and(|report| report.instances.is_present() && report.builds.is_present())
}

/// How a protection is established, for an operator.
pub fn established_text(state: &Established) -> String {
    match state {
        Established::Tested => "present (tested)".to_owned(),
        Established::Derived { from } => format!("present ({from})"),
        Established::Partial { limit } => format!("PARTIAL: {limit}"),
        Established::Missing { reason } => format!("MISSING: {reason}"),
    }
}

pub fn missing_protections(caps: &Capabilities, required: &[Protection]) -> Vec<Protection> {
    required
        .iter()
        .copied()
        .filter(|p| !has_protection(caps, *p))
        .collect()
}

/// The warnings shown at start, in `check` and in `admin status`. The
/// standing warning of a testing-only backend is always the first line.
pub fn warnings(config: &HubConfig, caps: &Capabilities) -> Vec<String> {
    let mut all = Vec::new();
    if let Some(warning) = &caps.warning {
        all.push(warning.clone());
    }
    if let Some(note) = &caps.note {
        all.push(note.clone());
    }
    all.extend(config.warnings());
    all
}

struct Cached {
    route: Option<SpaceRoute>,
    at: Instant,
}

/// Finds a space by one of its addresses in the store. Answers are kept for a few
/// seconds, and for `access.max_stale` while the database cannot be
/// reached, so that proxying survives a database outage.
pub struct StoreResolver {
    store: SqliteStore,
    deploy: DeployConfig,
    ttl: Duration,
    max_stale: Duration,
    cache: Mutex<HashMap<String, Cached>>,
}

impl StoreResolver {
    /// How long an answer is used without asking the store again. Changes
    /// made through this Hub's API invalidate at once.
    pub const TTL: Duration = Duration::from_secs(5);
    const CAPACITY: usize = 10_000;

    pub fn new(store: SqliteStore, deploy: DeployConfig, max_stale: Duration) -> Self {
        Self {
            store,
            deploy,
            ttl: Self::TTL,
            max_stale,
            cache: Mutex::new(HashMap::new()),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Cached>> {
        self.cache.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Forgets the answer for one address.
    pub fn invalidate(&self, address: &str) {
        self.lock().remove(address);
    }

    /// Forgets the answers for every address of a space.
    pub fn invalidate_space(&self, space: SpaceId) {
        self.lock()
            .retain(|_, cached| cached.route.as_ref().is_none_or(|r| r.space_id != space));
    }

    pub fn invalidate_all(&self) {
        self.lock().clear();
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
            name: space.name.clone(),
            strip_prefix: true,
            base_path_header: None,
            slot_unit: SlotUnit::Request,
            identity: Identity::Header,
            request_timeout: Duration::from_secs(60),
            // Not a space setting in this release.
            allowed_origins: Vec::new(),
        };
        // A script or a document has no instance to route to: its output
        // is served as files, and these values are not used either.
        if let Some(plan) = version.as_ref().and_then(|version| version.plan.service()) {
            route.slot_unit = plan.slot_unit;
            route.strip_prefix = plan.routing.strip_prefix;
            route.base_path_header = plan.routing.base_path_header.clone();
            if let Ok(settings) = effective_settings(&space.settings, plan, &self.deploy) {
                route.identity = settings.identity;
                route.request_timeout = settings.request_timeout.as_std();
            }
        }
        Ok(Some(route))
    }
}

impl SpaceResolver for StoreResolver {
    fn resolve<'a>(&'a self, name: &'a SpaceName) -> PortFuture<'a, Resolved> {
        Box::pin(async move {
            let key = name.as_str();
            let answer = |route: &Option<SpaceRoute>| match route {
                Some(route) => Resolved::Found(route.clone()),
                None => Resolved::NotFound,
            };
            if let Some(cached) = self.lock().get(key)
                && cached.at.elapsed() < self.ttl
            {
                return answer(&cached.route);
            }
            match self.load(key).await {
                Ok(route) => {
                    let resolved = answer(&route);
                    let mut cache = self.lock();
                    if cache.len() >= Self::CAPACITY {
                        cache.clear();
                    }
                    cache.insert(
                        key.to_owned(),
                        Cached {
                            route,
                            at: Instant::now(),
                        },
                    );
                    resolved
                }
                Err(()) => match self.lock().get(key) {
                    Some(cached) if cached.at.elapsed() < self.max_stale => answer(&cached.route),
                    _ => Resolved::Unavailable,
                },
            }
        })
    }
}

/// Opens connections to instances through the backend.
pub struct BackendConnector(pub Arc<dyn DynBackend>);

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
