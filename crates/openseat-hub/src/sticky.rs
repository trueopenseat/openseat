//! Sticky routing behind Traefik with several Hub replicas (stage 6,
//! piece 6.3-C; C38, C63, [Q112]).
//!
//! Traefik keeps a browser on a replica by a cookie whose value the Hub
//! cannot choose but can compute: the first 16 hexadecimal digits of
//! `sha256("http://<pod address>:<port>")`
//! ([`openseat_exec::kubernetes::traefik`]). With
//! `cluster.balancer_cookie_value = "traefik"` the Hub computes that value
//! for a replica from the pod its member recorded (`member_pods`) and a
//! fresh `get` of that pod, and the proxy ([`TraefikRoute`]) uses it:
//!
//! * **the redirect of a space on one node** (stage 5, C98) sets the
//!   cookie to the value computed for the holder's replica, in place of
//!   its name. A value that is not known (no pod recorded, the API not
//!   reached) refuses the request with `503` and the holder's name, as
//!   without a cookie;
//! * **a draining replica** keeps the browsers that carry its own value
//!   and sends a browser that does not, by its page request, to an active
//!   replica. Traefik knows only up and down: the readiness probe reads
//!   `/serving` (C38), so a draining replica stays in the endpoints and
//!   Traefik still sends it new browsers; this is the Hub's half of
//!   "keep my browsers, send no new ones" (S5 C80).
//!
//! The value is Traefik's internal format, not a promise. So the route
//! answers no value until a request through the ingress with the value
//! computed for this replica reached this replica ([`keep_verified`]):
//! a Traefik whose format changed is caught before routing depends on it,
//! and until then the Hub answers as it does without a cookie. The test is
//! made again every ten minutes, and a failure goes back to that. `check`
//! makes the same test for every active replica ([`check_lines`]).
//!
//! What a replica is comes from the members' rows and the pods they
//! recorded, read only, behind [`Replicas`]: nothing here writes a
//! member, a claim or a placement.

use openseat_exec::backend::BoxFuture;
use openseat_exec::kubernetes::traefik;
use openseat_exec::remote::succession::HubPodAddresses;
use openseat_proxy::elsewhere::{BalancerRoute, Moving};
use openseat_types::id::SpaceId;
use openseat_types::ports::PortFuture;
use openseat_types::remote::MemberPod;
use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The address that answers the name of the node that answered it, on
/// any host: what a request through the ingress reached.
pub const NODE_PATH: &str = "/.openseat-hub/node";

/// How often the test through the ingress is made again at start, until
/// it passes.
pub const VERIFY_EVERY: Duration = Duration::from_secs(5);

/// How often a test that passed is made again.
pub const VERIFY_AGAIN: Duration = Duration::from_secs(600);

/// How often a test that keeps failing is logged again.
const WARN_EVERY: u32 = 12;

/// How long one request through the ingress may take.
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// How many requests through the ingress one test sends; each must reach
/// the replica named.
pub const TRIES: usize = 3;

/// What the Hub knows of its replicas, read from the members' rows and
/// the pods they recorded, and the cluster's answer for a pod.
pub trait Replicas: Send + Sync + 'static {
    /// The pod of the node `name` now: the one of its member that is
    /// active or draining, as that member recorded it. `Ok(None)` when no
    /// such member is there or it recorded no pod.
    fn named<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<Option<MemberPod>, String>>;

    /// The active members (not draining) that recorded a pod, by name.
    fn active(&self) -> BoxFuture<'_, Result<Vec<(String, MemberPod)>, String>>;

    /// The address of the pod `pod` now, by a fresh `get`: `Ok(None)`
    /// when no pod of its name has its UID, or it has no address yet.
    fn address<'a>(&'a self, pod: &'a MemberPod) -> BoxFuture<'a, Result<Option<IpAddr>, String>>;
}

/// The replicas as the store and the cluster's API show them.
pub struct StoreReplicas {
    pub store: openseat_store::HubStore,
    /// What reads a Hub pod's address; `None` where the cluster's API is
    /// not reachable from this process.
    pub pods: Option<Arc<dyn HubPodAddresses>>,
}

impl Replicas for StoreReplicas {
    fn named<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<Option<MemberPod>, String>> {
        Box::pin(async move {
            use openseat_store::model::MemberState;
            use openseat_store::repo::{MemberRepo, RemoteRepo};
            let rows = self
                .store
                .members_named(name)
                .await
                .map_err(|e| format!("the members of `{name}` could not be read: {e}"))?;
            // The newest row of the name that serves.
            let Some((member, _)) = rows.iter().rev().find(|(member, _)| {
                matches!(member.state, MemberState::Active | MemberState::Draining)
            }) else {
                return Ok(None);
            };
            self.store
                .member_pod(member.id.as_str())
                .await
                .map_err(|e| format!("the pod of `{name}` could not be read: {e}"))
        })
    }

    fn active(&self) -> BoxFuture<'_, Result<Vec<(String, MemberPod)>, String>> {
        Box::pin(async move {
            use openseat_store::model::MemberState;
            use openseat_store::repo::{MemberRepo, RemoteRepo};
            let rows = self
                .store
                .members()
                .await
                .map_err(|e| format!("the members could not be read: {e}"))?;
            let mut found = Vec::new();
            for (member, _) in rows {
                if member.state != MemberState::Active {
                    continue;
                }
                let pod = self
                    .store
                    .member_pod(member.id.as_str())
                    .await
                    .map_err(|e| format!("the pod of `{}` could not be read: {e}", member.name))?;
                if let Some(pod) = pod {
                    found.push((member.name, pod));
                }
            }
            found.sort_by(|a, b| a.0.cmp(&b.0));
            Ok(found)
        })
    }

    fn address<'a>(&'a self, pod: &'a MemberPod) -> BoxFuture<'a, Result<Option<IpAddr>, String>> {
        Box::pin(async move {
            match &self.pods {
                Some(pods) => pods.address_of(pod).await,
                None => Err("the cluster's API is not reachable from this process".to_owned()),
            }
        })
    }
}

/// The route of the proxy behind Traefik: the value computed for each
/// replica, used once the test through the ingress passed.
pub struct TraefikRoute {
    replicas: Arc<dyn Replicas>,
    /// The port the replicas listen on: Traefik's endpoint port, the same
    /// for every replica of the StatefulSet.
    port: u16,
    /// This node's name.
    own: String,
    /// Whether this node drains now.
    draining: Arc<dyn Fn() -> bool + Send + Sync>,
    /// Set once a request through the ingress with the value computed for
    /// this replica reached it.
    verified: AtomicBool,
    /// The values computed, by member and pod UID: a pod's address does
    /// not change while it lives, and a replaced pod has another UID.
    values: Mutex<HashMap<(String, String), String>>,
    /// Which active replica gets the next browser a draining node sends.
    turn: AtomicUsize,
    /// Whether a space is kept on one node, as this node's spec of it
    /// says; `None` when it has none. Only a space known to be on any
    /// node is moved by a draining node.
    one_node: Arc<dyn Fn(SpaceId) -> Option<bool> + Send + Sync>,
    /// What a draining node moves to, read at most every
    /// [`TARGETS_FOR`]: its own value and the active replicas' values, so
    /// that a page request asks the database nothing.
    targets: Mutex<Option<(Instant, Targets)>>,
}

/// A draining node's own value and the values of the active replicas.
#[derive(Clone, Debug, Default)]
struct Targets {
    own: Option<String>,
    others: Vec<String>,
}

/// How long a draining node keeps what it moves to.
const TARGETS_FOR: Duration = Duration::from_secs(5);

impl TraefikRoute {
    pub fn new(
        replicas: Arc<dyn Replicas>,
        port: u16,
        own: impl Into<String>,
        draining: Arc<dyn Fn() -> bool + Send + Sync>,
        one_node: Arc<dyn Fn(SpaceId) -> Option<bool> + Send + Sync>,
    ) -> TraefikRoute {
        TraefikRoute {
            replicas,
            port,
            own: own.into(),
            draining,
            verified: AtomicBool::new(false),
            values: Mutex::new(HashMap::new()),
            turn: AtomicUsize::new(0),
            one_node,
            targets: Mutex::new(None),
        }
    }

    /// Whether the test through the ingress passed.
    pub fn is_verified(&self) -> bool {
        self.verified.load(Ordering::SeqCst)
    }

    fn set_verified(&self) {
        self.verified.store(true, Ordering::SeqCst);
    }

    /// Back to before the test passed: no value is used (fail-closed).
    fn clear_verified(&self) {
        self.verified.store(false, Ordering::SeqCst);
        if let Ok(mut targets) = self.targets.lock() {
            *targets = None;
        }
    }

    /// The value for the pod `pod`. `Ok(None)` when it has no address now.
    async fn value_of_pod(&self, pod: &MemberPod) -> Result<Option<String>, String> {
        let key = (pod.member_id.clone(), pod.pod_uid.clone());
        if let Some(value) = self.values.lock().ok().and_then(|v| v.get(&key).cloned()) {
            return Ok(Some(value));
        }
        let Some(address) = self.replicas.address(pod).await? else {
            return Ok(None);
        };
        let value = traefik::cookie_value(address, self.port);
        if let Ok(mut values) = self.values.lock() {
            // Members come and go; the map is kept small.
            if values.len() >= 256 {
                values.clear();
            }
            values.insert(key, value.clone());
        }
        Ok(Some(value))
    }

    /// The value for the node `name`, whether or not the test passed.
    pub async fn value_of(&self, name: &str) -> Result<Option<String>, String> {
        match self.replicas.named(name).await? {
            Some(pod) => self.value_of_pod(&pod).await,
            None => Ok(None),
        }
    }

    /// What a draining node moves to: kept for [`TARGETS_FOR`].
    async fn targets(&self) -> Targets {
        if let Ok(held) = self.targets.lock()
            && let Some((at, targets)) = held.as_ref()
            && at.elapsed() < TARGETS_FOR
        {
            return targets.clone();
        }
        let own = self.value_of(&self.own).await.ok().flatten();
        let mut others = Vec::new();
        if let Ok(active) = self.replicas.active().await {
            for (name, pod) in active {
                if name == self.own {
                    continue;
                }
                if let Ok(Some(value)) = self.value_of_pod(&pod).await
                    && Some(&value) != own.as_ref()
                {
                    others.push(value);
                }
            }
        }
        let targets = Targets { own, others };
        if let Ok(mut held) = self.targets.lock() {
            *held = Some((Instant::now(), targets.clone()));
        }
        targets
    }

    async fn moving(&self, space: SpaceId) -> Option<Moving> {
        if !self.is_verified() || !(self.draining)() || (self.one_node)(space) != Some(false) {
            return None;
        }
        let Targets { own, others } = self.targets().await;
        let own = own?;
        if others.is_empty() {
            return None;
        }
        let turn = self.turn.fetch_add(1, Ordering::Relaxed);
        let to = others[turn % others.len()].clone();
        Some(Moving { own, to })
    }
}

impl BalancerRoute for TraefikRoute {
    fn value_for<'a>(&'a self, holder: &'a str) -> PortFuture<'a, Option<String>> {
        Box::pin(async move {
            if !self.is_verified() {
                return None;
            }
            match self.value_of(holder).await {
                Ok(value) => value,
                Err(why) => {
                    tracing::warn!(
                        holder,
                        "the value of Traefik's cookie for the holder is not known ({why}): the \
                         request is answered with 503"
                    );
                    None
                }
            }
        })
    }

    fn moving_new(&self, space: SpaceId) -> PortFuture<'_, Option<Moving>> {
        Box::pin(self.moving(space))
    }
}

/// What sends a request through the ingress.
pub trait Ingress: Send + Sync + 'static {
    /// What answered [`NODE_PATH`] to a request through the ingress with
    /// the cookie `cookie=value`.
    fn reached<'a>(
        &'a self,
        cookie: &'a str,
        value: &'a str,
    ) -> BoxFuture<'a, Result<Reached, String>>;
}

/// What a request through the ingress reached.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reached {
    /// The name of the node that answered.
    pub node: String,
    /// Whether the answer set the cookie again. Traefik sets its cookie
    /// when the request's value named no replica and it chose one: the
    /// request was then balanced as without a cookie, and may have
    /// reached the replica named by chance. Such a request never counts.
    pub reassigned: bool,
}

/// The ingress at the Hub's own address (`server.hub_host`), as browsers
/// reach it.
pub struct HttpIngress {
    origin: String,
    client: Result<reqwest::Client, String>,
}

impl HttpIngress {
    pub fn new(origin: impl Into<String>) -> HttpIngress {
        crate::listener::install_crypto_provider();
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(PROBE_TIMEOUT)
            // Straight to the ingress, as a browser in the cluster would
            // reach it: an outbound proxy is for services outside, and one
            // that answered from elsewhere would test nothing.
            .no_proxy()
            .user_agent(concat!("openseat-hub/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|e| format!("the HTTP client could not be set up: {e}"));
        HttpIngress {
            origin: origin.into(),
            client,
        }
    }
}

impl Ingress for HttpIngress {
    fn reached<'a>(
        &'a self,
        cookie: &'a str,
        value: &'a str,
    ) -> BoxFuture<'a, Result<Reached, String>> {
        Box::pin(async move {
            let client = self.client.as_ref().map_err(Clone::clone)?;
            let url = format!("{}{NODE_PATH}", self.origin);
            let answer = client
                .get(&url)
                .header(http::header::COOKIE, format!("{cookie}={value}"))
                .send()
                .await
                .map_err(|e| format!("{url} could not be reached: {e}"))?;
            let status = answer.status();
            let reassigned = answer
                .headers()
                .get_all(http::header::SET_COOKIE)
                .iter()
                .any(|set| {
                    set.to_str().is_ok_and(|set| {
                        set.split_once('=')
                            .is_some_and(|(name, _)| name.trim() == cookie)
                    })
                });
            let text = answer
                .text()
                .await
                .map_err(|e| format!("{url} answered without a body: {e}"))?;
            if !status.is_success() {
                return Err(format!("{url} answered {status}"));
            }
            Ok(Reached {
                node: text.trim().to_owned(),
                reassigned,
            })
        })
    }
}

/// A value of Traefik's cookie that names no replica: it is not
/// hexadecimal, so no computed value is ever equal to it.
pub const NO_REPLICA: &str = "openseat-no-replica";

/// Whether the value computed for the node `name` reaches it through the
/// ingress: `Ok` with the value when it does.
///
/// First a request with [`NO_REPLICA`] must be answered with a new cookie
/// of that name: Traefik reads that cookie, and sets it when the value
/// names no replica. Without that, an ingress that ignores the cookie
/// (stickiness off, or another cookie's name in its annotations) would
/// reach the replica named by chance. Then [`TRIES`] requests with the
/// computed value must each reach `name` and set no new cookie.
pub async fn reaches(
    route: &TraefikRoute,
    ingress: &dyn Ingress,
    cookie: &str,
    name: &str,
) -> Result<String, String> {
    let control = ingress.reached(cookie, NO_REPLICA).await?;
    if !control.reassigned {
        return Err(format!(
            "a request with a value of `{cookie}` that names no replica was answered without a \
             new cookie `{cookie}`: the ingress does not keep browsers by that cookie \
             (stickiness is off, the cookie in its annotations has another name than \
             cluster.balancer_cookie, or it is no Traefik)"
        ));
    }
    let value = route
        .value_of(name)
        .await?
        .ok_or_else(|| format!("no address is known for the pod of `{name}`"))?;
    for _ in 0..TRIES {
        let reached = ingress.reached(cookie, &value).await?;
        if reached.reassigned {
            return Err(format!(
                "the cookie computed for `{name}` ({value}) names no replica Traefik knows: it \
                 set its cookie again and balanced the request as without one (to `{}`). \
                 Traefik's value is not what the Hub computes: another Traefik version, a \
                 service whose servers Traefik reaches by another scheme, port or address \
                 (https, the service's own address), or another ingress controller",
                reached.node
            ));
        }
        if reached.node != name {
            return Err(format!(
                "the cookie computed for `{name}` ({value}) reached `{}`: Traefik's cookie is \
                 not what the Hub computes (another Traefik version, or another ingress \
                 controller)",
                reached.node
            ));
        }
    }
    Ok(value)
}

/// Keeps the route's test through the ingress: until it passes, every
/// `every`; once it has passed, again every `again`, and a failure then
/// clears it, so that the Hub goes back to setting no computed cookie
/// (an upgrade of Traefik that changed its format is caught so). Tests
/// only while `serving` says the replica is in the endpoints; says why it
/// fails at the first failure and then every minute or so. Ends when the
/// route is gone.
pub async fn keep_verified(
    route: std::sync::Weak<TraefikRoute>,
    ingress: Arc<dyn Ingress>,
    cookie: String,
    serving: Arc<dyn Fn() -> bool + Send + Sync>,
    every: Duration,
    again: Duration,
) {
    let mut failures: u32 = 0;
    loop {
        let Some(held) = route.upgrade() else {
            return;
        };
        let mut wait = every;
        if serving() {
            match reaches(&held, ingress.as_ref(), &cookie, &held.own).await {
                Ok(value) => {
                    if !held.is_verified() {
                        tracing::info!(
                            value = value.as_str(),
                            "a request through the ingress with Traefik's cookie computed for \
                             this replica reached it: the Hub now sets that cookie"
                        );
                    }
                    held.set_verified();
                    failures = 0;
                    wait = again;
                }
                Err(why) => {
                    if held.is_verified() {
                        held.clear_verified();
                        tracing::warn!(
                            "Traefik's cookie computed for this replica no longer reaches it \
                             through the ingress ({why}). The Hub sets no such cookie until it \
                             does again"
                        );
                        failures = 1;
                    } else {
                        if failures.is_multiple_of(WARN_EVERY) {
                            tracing::warn!(
                                "Traefik's cookie computed for this replica did not reach it \
                                 through the ingress ({why}). Until it does, the Hub sets no \
                                 such cookie: a space on one node is answered with 503 at \
                                 another replica, and a draining replica sends no browser \
                                 elsewhere"
                            );
                        }
                        failures = failures.saturating_add(1);
                    }
                }
            }
        }
        drop(held);
        tokio::time::sleep(wait).await;
    }
}

/// What `check` says of Traefik's cookie: one line for each active
/// replica, and the number of problems. Each replica's computed value is
/// sent through the ingress, and must reach that replica.
pub async fn check_lines(
    replicas: Arc<dyn Replicas>,
    port: u16,
    ingress: &dyn Ingress,
    cookie: &str,
) -> (Vec<String>, u32) {
    let mut lines = Vec::new();
    let mut problems = 0;
    let active = match replicas.active().await {
        Ok(active) => active,
        Err(why) => {
            lines.push(format!("PROBLEM: the replicas could not be read: {why}"));
            return (lines, 1);
        }
    };
    if active.is_empty() {
        lines.push(
            "PROBLEM: no active replica recorded its pod, so no cookie can be computed and none \
             was tested"
                .to_owned(),
        );
        return (lines, 1);
    }
    let route = TraefikRoute::new(replicas, port, "", Arc::new(|| false), Arc::new(|_| None));
    for (name, _) in &active {
        match reaches(&route, ingress, cookie, name).await {
            Ok(value) => lines.push(format!(
                "replica `{name}`: a request with the cookie `{cookie}={value}` reached it"
            )),
            Err(why) => {
                problems += 1;
                lines.push(format!("PROBLEM: replica `{name}`: {why}"));
            }
        }
    }
    (lines, problems)
}

/// The route of a serving Hub, when `cluster.balancer_cookie_value` is
/// `"traefik"`, with its test through the ingress started in the
/// background. `None` for any other value.
pub fn start(app: &Arc<crate::state::App>) -> Option<Arc<TraefikRoute>> {
    use openseat_types::config::BalancerCookieValue;
    let config = &app.config;
    if config.cluster.balancer_cookie_value != BalancerCookieValue::Traefik {
        return None;
    }
    let cookie = config.cluster.balancer_cookie.clone()?;
    let own = match app.holding.member() {
        Some(member) => member.name().to_owned(),
        None => crate::membership::node_name(config).ok()?,
    };
    let pods = match openseat_exec::remote::succession::KubeHubPods::addresses(
        config.kubernetes_outside(),
    ) {
        Ok(pods) => Some(pods),
        Err(why) => {
            tracing::warn!(
                "cluster.balancer_cookie_value is \"traefik\", and {why}: no value can be \
                 computed, and the Hub sets no such cookie"
            );
            None
        }
    };
    let replicas: Arc<dyn Replicas> = Arc::new(StoreReplicas {
        store: app.store.clone(),
        pods,
    });
    let holding = Arc::clone(&app.holding);
    let draining: Arc<dyn Fn() -> bool + Send + Sync> =
        Arc::new(move || holding.member().is_some_and(|m| m.is_draining()));
    let dispatcher = app.dispatcher.clone();
    let one_node: Arc<dyn Fn(SpaceId) -> Option<bool> + Send + Sync> =
        Arc::new(move |space| dispatcher.on_one_node(space));
    let route = Arc::new(TraefikRoute::new(
        replicas,
        config.server.listen.port(),
        own,
        draining,
        one_node,
    ));
    let holding = Arc::clone(&app.holding);
    let serving: Arc<dyn Fn() -> bool + Send + Sync> =
        Arc::new(move || holding.member().is_some_and(|m| m.serving()));
    let ingress: Arc<dyn Ingress> = Arc::new(HttpIngress::new(crate::config::hub_origin(config)));
    if let Ok(runtime) = tokio::runtime::Handle::try_current() {
        runtime.spawn(keep_verified(
            Arc::downgrade(&route),
            ingress,
            cookie,
            serving,
            VERIFY_EVERY,
            VERIFY_AGAIN,
        ));
    }
    Some(route)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Replicas as a stand-in shows them: by name, the pod and whether
    /// the member is active; by pod UID, its address.
    #[derive(Default)]
    struct Stand {
        pods: Mutex<Vec<(String, MemberPod, bool)>>,
        addresses: Mutex<HashMap<String, IpAddr>>,
        gets: AtomicUsize,
        /// How often the members' rows were read.
        reads: AtomicUsize,
    }

    fn pod(member: &str, uid: &str) -> MemberPod {
        MemberPod {
            member_id: member.to_owned(),
            namespace: "hub".to_owned(),
            pod_name: format!("openseat-{member}"),
            pod_uid: uid.to_owned(),
        }
    }

    impl Stand {
        fn with(replicas: &[(&str, &str, &str, bool)]) -> Arc<Stand> {
            let stand = Stand::default();
            for (name, uid, address, active) in replicas {
                stand
                    .pods
                    .lock()
                    .unwrap()
                    .push(((*name).to_owned(), pod(name, uid), *active));
                stand
                    .addresses
                    .lock()
                    .unwrap()
                    .insert((*uid).to_owned(), address.parse().unwrap());
            }
            Arc::new(stand)
        }
    }

    impl Replicas for Stand {
        fn named<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<Option<MemberPod>, String>> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            let found = self
                .pods
                .lock()
                .unwrap()
                .iter()
                .rev()
                .find(|(n, _, _)| n == name)
                .map(|(_, pod, _)| pod.clone());
            Box::pin(async move { Ok(found) })
        }

        fn active(&self) -> BoxFuture<'_, Result<Vec<(String, MemberPod)>, String>> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            let found = self
                .pods
                .lock()
                .unwrap()
                .iter()
                .filter(|(_, _, active)| *active)
                .map(|(n, pod, _)| (n.clone(), pod.clone()))
                .collect();
            Box::pin(async move { Ok(found) })
        }

        fn address<'a>(
            &'a self,
            pod: &'a MemberPod,
        ) -> BoxFuture<'a, Result<Option<IpAddr>, String>> {
            self.gets.fetch_add(1, Ordering::SeqCst);
            let found = self.addresses.lock().unwrap().get(&pod.pod_uid).copied();
            Box::pin(async move { Ok(found) })
        }
    }

    /// Traefik as U-E10 saw it: a cookie whose value is the one computed
    /// for a replica's address reaches that replica; any other value is
    /// balanced as no cookie, here to `fallback`, and Traefik sets its
    /// cookie. `format_changed` is a Traefik whose format is not the one
    /// the Hub computes; `ignores` one that does not read the cookie at
    /// all (stickiness off, or another cookie's name): it sets none.
    struct Traefik {
        replicas: Vec<(String, IpAddr)>,
        port: u16,
        fallback: String,
        format_changed: AtomicBool,
        ignores: bool,
        asked: AtomicUsize,
    }

    impl Traefik {
        fn new(replicas: &[(&str, &str)], fallback: &str) -> Traefik {
            Traefik {
                replicas: replicas
                    .iter()
                    .map(|(n, a)| ((*n).to_owned(), a.parse().unwrap()))
                    .collect(),
                port: 8080,
                fallback: fallback.to_owned(),
                format_changed: AtomicBool::new(false),
                ignores: false,
                asked: AtomicUsize::new(0),
            }
        }
    }

    impl Ingress for Traefik {
        fn reached<'a>(
            &'a self,
            cookie: &'a str,
            value: &'a str,
        ) -> BoxFuture<'a, Result<Reached, String>> {
            self.asked.fetch_add(1, Ordering::SeqCst);
            assert_eq!(cookie, "openseat_lb");
            if self.ignores {
                let found = Reached {
                    node: self.fallback.clone(),
                    reassigned: false,
                };
                return Box::pin(async move { Ok(found) });
            }
            let changed = self.format_changed.load(Ordering::SeqCst);
            let matched = self
                .replicas
                .iter()
                .find(|(_, address)| {
                    let theirs = if changed {
                        traefik::cookie_value(*address, self.port + 1)
                    } else {
                        traefik::cookie_value(*address, self.port)
                    };
                    theirs == value
                })
                .map(|(name, _)| name.clone());
            // A value that names no replica is balanced as no cookie,
            // and Traefik sets its cookie for the replica it chose.
            let found = match matched {
                Some(node) => Reached {
                    node,
                    reassigned: false,
                },
                None => Reached {
                    node: self.fallback.clone(),
                    reassigned: true,
                },
            };
            Box::pin(async move { Ok(found) })
        }
    }

    fn route(stand: &Arc<Stand>, own: &str, draining: bool) -> Arc<TraefikRoute> {
        route_with(stand, own, draining, Arc::new(|_| Some(false)))
    }

    fn route_with(
        stand: &Arc<Stand>,
        own: &str,
        draining: bool,
        one_node: Arc<dyn Fn(SpaceId) -> Option<bool> + Send + Sync>,
    ) -> Arc<TraefikRoute> {
        Arc::new(TraefikRoute::new(
            stand.clone(),
            8080,
            own,
            Arc::new(move || draining),
            one_node,
        ))
    }

    fn keep(
        route: &Arc<TraefikRoute>,
        traefik: Arc<Traefik>,
        serving: bool,
        again: Duration,
    ) -> tokio::task::JoinHandle<()> {
        tokio::spawn(keep_verified(
            Arc::downgrade(route),
            traefik,
            "openseat_lb".to_owned(),
            Arc::new(move || serving),
            Duration::from_millis(1),
            again,
        ))
    }

    async fn until(what: &str, check: impl Fn() -> bool) {
        tokio::time::timeout(Duration::from_secs(30), async {
            while !check() {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{what}"));
    }

    fn value(address: &str) -> String {
        traefik::cookie_value(address.parse().unwrap(), 8080)
    }

    async fn verified(route: &Arc<TraefikRoute>, traefik: Arc<Traefik>) {
        let task = keep(route, traefik, true, Duration::from_secs(3600));
        until("the test passes", || route.is_verified()).await;
        task.abort();
    }

    #[tokio::test]
    async fn the_holder_s_value_is_computed_from_its_pod_once_the_ingress_test_passed() {
        let stand = Stand::with(&[
            ("hub-0", "u0", "192.0.2.10", true),
            ("hub-1", "u1", "192.0.2.11", true),
        ]);
        let route = route(&stand, "hub-0", false);
        // Before the test through the ingress: no value, so the redirect
        // is not made.
        assert_eq!(route.value_for("hub-1").await, None);
        let traefik = Arc::new(Traefik::new(
            &[("hub-0", "192.0.2.10"), ("hub-1", "192.0.2.11")],
            "hub-1",
        ));
        verified(&route, traefik).await;
        assert!(route.is_verified());
        assert_eq!(route.value_for("hub-1").await, Some(value("192.0.2.11")));
        // A node with no pod recorded has no value.
        assert_eq!(route.value_for("hub-9").await, None);
        // The value of a pod is kept: its address does not change.
        let gets = stand.gets.load(Ordering::SeqCst);
        route.value_for("hub-1").await;
        assert_eq!(stand.gets.load(Ordering::SeqCst), gets);
    }

    #[tokio::test]
    async fn a_replaced_replica_gets_the_value_of_its_new_pod() {
        let stand = Stand::with(&[
            ("hub-0", "u0", "192.0.2.10", true),
            ("hub-1", "u1", "192.0.2.11", true),
        ]);
        let route = route(&stand, "hub-0", false);
        verified(
            &route,
            Arc::new(Traefik::new(&[("hub-0", "192.0.2.10")], "hub-1")),
        )
        .await;
        let before = route.value_for("hub-1").await.unwrap();
        // The StatefulSet replaces hub-1's pod: a new member, a new pod
        // UID and another address.
        stand
            .pods
            .lock()
            .unwrap()
            .push(("hub-1".to_owned(), pod("hub-1b", "u1b"), true));
        stand
            .addresses
            .lock()
            .unwrap()
            .insert("u1b".to_owned(), "192.0.2.21".parse().unwrap());
        let after = route.value_for("hub-1").await.unwrap();
        assert_ne!(before, after);
        assert_eq!(after, value("192.0.2.21"));
    }

    #[tokio::test]
    async fn the_test_at_start_waits_until_the_computed_cookie_reaches_this_replica() {
        let stand = Stand::with(&[
            ("hub-0", "u0", "192.0.2.10", true),
            ("hub-1", "u1", "192.0.2.11", true),
        ]);
        let route = route(&stand, "hub-0", false);
        // A Traefik whose format is not the Hub's: every computed cookie
        // is balanced as none, to hub-1. The test never passes, and no
        // value is used.
        let changed = Traefik::new(&[("hub-0", "192.0.2.10")], "hub-1");
        changed.format_changed.store(true, Ordering::SeqCst);
        let changed = Arc::new(changed);
        let task = keep(&route, changed.clone(), true, Duration::from_secs(3600));
        tokio::time::timeout(Duration::from_secs(30), async {
            while changed.asked.load(Ordering::SeqCst) < 5 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("the test through the ingress is made again");
        assert!(!route.is_verified());
        assert_eq!(route.value_for("hub-1").await, None);
        task.abort();

        // A replica that is not in the endpoints yet is not tested.
        let quiet = Arc::new(Traefik::new(&[("hub-0", "192.0.2.10")], "hub-1"));
        let task = keep(&route, quiet.clone(), false, Duration::from_secs(3600));
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(quiet.asked.load(Ordering::SeqCst), 0);
        task.abort();
    }

    #[tokio::test]
    async fn a_request_balanced_as_without_a_cookie_never_counts_though_it_reached_the_replica() {
        let stand = Stand::with(&[
            ("hub-0", "u0", "192.0.2.10", true),
            ("hub-1", "u1", "192.0.2.11", true),
        ]);
        let route = route(&stand, "hub-0", false);
        // Traefik's format changed, and it happens to balance the request
        // to hub-0: the answer names hub-0, and sets the cookie again.
        let lucky = Traefik::new(&[("hub-0", "192.0.2.10")], "hub-0");
        lucky.format_changed.store(true, Ordering::SeqCst);
        let why = reaches(&route, &lucky, "openseat_lb", "hub-0")
            .await
            .unwrap_err();
        assert!(why.contains("set its cookie again"), "{why}");

        /// An ingress that reads the cookie (its control request is
        /// answered with a new cookie), then answers one replica, then
        /// another: balanced.
        struct Alternate(AtomicUsize);
        impl Ingress for Alternate {
            fn reached<'a>(
                &'a self,
                _: &'a str,
                _: &'a str,
            ) -> BoxFuture<'a, Result<Reached, String>> {
                let n = self.0.fetch_add(1, Ordering::SeqCst);
                let node = if n <= 1 { "hub-0" } else { "hub-1" }.to_owned();
                Box::pin(async move {
                    Ok(Reached {
                        node,
                        reassigned: n == 0,
                    })
                })
            }
        }
        let alternate = Alternate(AtomicUsize::new(0));
        let why = reaches(&route, &alternate, "openseat_lb", "hub-0")
            .await
            .unwrap_err();
        assert!(why.contains("reached `hub-1`"), "{why}");
        assert_eq!(alternate.0.load(Ordering::SeqCst), 3);

        // Each of the requests of one test must reach the replica.
        let good = Traefik::new(&[("hub-0", "192.0.2.10")], "hub-1");
        reaches(&route, &good, "openseat_lb", "hub-0")
            .await
            .unwrap();
        // The control request, then each try.
        assert_eq!(good.asked.load(Ordering::SeqCst), TRIES + 1);
    }

    #[tokio::test]
    async fn an_ingress_that_ignores_the_cookie_never_passes_though_every_request_reaches_the_replica()
     {
        let stand = Stand::with(&[
            ("hub-0", "u0", "192.0.2.10", true),
            ("hub-1", "u1", "192.0.2.11", true),
        ]);
        let route = route(&stand, "hub-0", false);
        // Stickiness off: every request is balanced, and this time each
        // one reaches hub-0, and no cookie is set.
        let mut ignoring = Traefik::new(&[("hub-0", "192.0.2.10")], "hub-0");
        ignoring.ignores = true;
        let why = reaches(&route, &ignoring, "openseat_lb", "hub-0")
            .await
            .unwrap_err();
        assert!(
            why.contains("names no replica") && why.contains("stickiness"),
            "{why}"
        );
        // Only the control request was sent.
        assert_eq!(ignoring.asked.load(Ordering::SeqCst), 1);
        let (lines, problems) = check_lines(stand, 8080, &ignoring, "openseat_lb").await;
        assert_eq!(problems, 2, "{lines:?}");
    }

    #[tokio::test]
    async fn the_test_is_made_again_and_a_failure_goes_back_to_no_value() {
        let stand = Stand::with(&[
            ("hub-0", "u0", "192.0.2.10", true),
            ("hub-1", "u1", "192.0.2.11", true),
        ]);
        let route = route(&stand, "hub-0", false);
        let traefik = Arc::new(Traefik::new(
            &[("hub-0", "192.0.2.10"), ("hub-1", "192.0.2.11")],
            "hub-1",
        ));
        let task = keep(&route, traefik.clone(), true, Duration::from_millis(5));
        until("the test passes", || route.is_verified()).await;
        assert!(route.value_for("hub-1").await.is_some());
        // Traefik is upgraded and its format changes: the next test fails,
        // and no value is used any more.
        traefik.format_changed.store(true, Ordering::SeqCst);
        until("the failed test clears the route", || !route.is_verified()).await;
        assert_eq!(route.value_for("hub-1").await, None);
        // It passes again once the format is back.
        traefik.format_changed.store(false, Ordering::SeqCst);
        until("the test passes again", || route.is_verified()).await;
        task.abort();
    }

    #[tokio::test]
    async fn a_draining_replica_moves_new_browsers_to_active_replicas_in_turn() {
        let stand = Stand::with(&[
            ("hub-0", "u0", "192.0.2.10", false),
            ("hub-1", "u1", "192.0.2.11", true),
            ("hub-2", "u2", "192.0.2.12", true),
        ]);
        let traefik = || {
            Arc::new(Traefik::new(
                &[
                    ("hub-0", "192.0.2.10"),
                    ("hub-1", "192.0.2.11"),
                    ("hub-2", "192.0.2.12"),
                ],
                "hub-1",
            ))
        };
        let space = SpaceId::new();
        let active = route(&stand, "hub-0", false);
        verified(&active, traefik()).await;
        // A replica that does not drain moves nothing.
        assert_eq!(active.moving_new(space).await, None);

        let draining = route(&stand, "hub-0", true);
        // Not before the test through the ingress.
        assert_eq!(draining.moving_new(space).await, None);
        verified(&draining, traefik()).await;
        let reads = stand.reads.load(Ordering::SeqCst);
        let first = draining.moving_new(space).await.unwrap();
        let second = draining.moving_new(space).await.unwrap();
        // Many page requests read the members' rows once.
        for _ in 0..20 {
            draining.moving_new(space).await.unwrap();
        }
        assert_eq!(stand.reads.load(Ordering::SeqCst), reads + 2);
        assert_eq!(first.own, value("192.0.2.10"));
        let mut to = vec![first.to, second.to];
        to.sort();
        let mut want = vec![value("192.0.2.11"), value("192.0.2.12")];
        want.sort();
        assert_eq!(to, want);

        // With no other active replica there is nowhere to send a browser.
        let alone = Stand::with(&[("hub-0", "u0", "192.0.2.10", false)]);
        let route = route(&alone, "hub-0", true);
        verified(
            &route,
            Arc::new(Traefik::new(&[("hub-0", "192.0.2.10")], "hub-0")),
        )
        .await;
        assert_eq!(route.moving_new(space).await, None);

        // A space kept on one node, or one this node has no spec of, is
        // left to the slot: the holder serves it or sends the browser to
        // itself.
        let one = SpaceId::new();
        let draining = route_with(
            &stand,
            "hub-0",
            true,
            Arc::new(move |asked| (asked != one).then_some(false).or(Some(true))),
        );
        verified(&draining, traefik()).await;
        assert_eq!(draining.moving_new(one).await, None);
        assert!(draining.moving_new(space).await.is_some());
        let unknown = route_with(&stand, "hub-0", true, Arc::new(|_| None));
        verified(&unknown, traefik()).await;
        assert_eq!(unknown.moving_new(space).await, None);
    }

    #[tokio::test]
    async fn check_fails_when_a_computed_cookie_does_not_reach_the_replica_named() {
        let stand = Stand::with(&[
            ("hub-0", "u0", "192.0.2.10", true),
            ("hub-1", "u1", "192.0.2.11", true),
        ]);
        let good = Traefik::new(&[("hub-0", "192.0.2.10"), ("hub-1", "192.0.2.11")], "hub-0");
        let (lines, problems) = check_lines(stand.clone(), 8080, &good, "openseat_lb").await;
        assert_eq!(problems, 0, "{lines:?}");
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(lines[1].contains("`hub-1`") && lines[1].contains("reached it"));

        // A Traefik whose format is not the Hub's balances every computed
        // cookie as none, here to hub-0, and sets its own: both fail, also
        // hub-0, which the request reached by chance.
        let changed = Traefik::new(&[("hub-0", "192.0.2.10")], "hub-0");
        changed.format_changed.store(true, Ordering::SeqCst);
        let (lines, problems) = check_lines(stand.clone(), 8080, &changed, "openseat_lb").await;
        assert_eq!(problems, 2, "{lines:?}");
        assert!(
            lines[0].starts_with("PROBLEM: replica `hub-0`"),
            "{lines:?}"
        );
        assert!(
            lines[1].starts_with("PROBLEM: replica `hub-1`") && lines[1].contains("(to `hub-0`)"),
            "{lines:?}"
        );

        // No replica with a pod: nothing can be tested, which is a problem.
        let none = Stand::with(&[]);
        let (lines, problems) = check_lines(none, 8080, &good, "openseat_lb").await;
        assert_eq!(problems, 1, "{lines:?}");
    }
}
