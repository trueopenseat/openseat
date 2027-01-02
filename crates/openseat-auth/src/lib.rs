//! Sign-in, sessions, tokens and access decisions.
//!
//! The hub builds one [`Auth`] at start and hands clones of it to the API
//! handlers. The proxy gets [`Auth::decider`], the cached view that keeps
//! working for a while when the database does not.

pub mod access;
pub mod accounts;
pub mod admin;
pub mod cache;
pub mod dashboard;
pub mod device;
mod escalation;
pub mod flow;
pub mod follow;
pub mod galaxies;
mod galaxy_roles;
pub use galaxy_roles::{GalaxyRoleChange, NewGalaxyRole};
pub mod limit;
pub mod local;
pub mod oauth2;
pub mod oidc;
#[cfg(any(test, feature = "testing"))]
pub mod oracle;
pub mod pam;
pub mod permissions;
pub mod proof;
pub mod provider;
pub mod recipients;
pub mod review;
mod roles;
pub use roles::{Moved, NewRole, PlannedChange, PlannedDelete, RoleChange};
pub mod saml;
pub mod saml_flow;
pub mod session;
pub mod token;

// The `testing` feature fixes SAML request ids (`saml::Tracker::for_request_id`).
// It must never reach a release: a build without debug assertions refuses
// it, and the hook compiles in a marker that `scripts/build-release.sh`
// looks for in the released binaries.
#[cfg(all(feature = "testing", not(debug_assertions)))]
compile_error!(
    "the `testing` feature of openseat-auth fixes SAML request ids; it is for tests only \
     and must not be in a build without debug assertions"
);

#[cfg(test)]
mod dashboard_tests;
#[cfg(test)]
mod galaxy_act_tests;
#[cfg(test)]
mod galaxy_tests;
#[cfg(test)]
mod revision_tests;
#[cfg(test)]
mod testing;
#[cfg(test)]
mod tests;

use crate::access::Subject;
use crate::cache::{AccessCache, Decider, StoreSource, TokenLookup};
use crate::local::{HashParams, Hasher};
use crate::permissions::{HeldGalaxies, RoleSnapshot, RoleWatch};
use crate::provider::{External, ProviderSetup};
use openseat_secrets::Sealer;
use openseat_store::model::{Group, Millis, ServerRole, User};
use openseat_store::repo::{Store, StoreError};
use openseat_types::api::addresses::AddressKind;
use openseat_types::api::meta::Addressing;
use openseat_types::api::tokens::{
    Needed, ScopeEntry, TokenForm, TokenScope, is_connect_token_shape,
};
use openseat_types::config::{GalaxiesConfig, LocalSignIn};
use openseat_types::event::{Event, EventSink};
use openseat_types::id::{GalaxyId, SessionId, SpaceName, TokenId, UserId};
use openseat_types::permissions::{Perm, ScopeGrant};
use openseat_types::ports::{AccessDecider, Signer};
use openseat_types::{Error, ErrorCode, Result};
use std::net::IpAddr;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Where the time comes from. Tests supply their own.
pub trait Clock: Send + Sync {
    /// Milliseconds since the Unix epoch, UTC.
    fn now(&self) -> Millis;
}

/// The clock of the host.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Millis {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
    }
}

/// How the addresses of spaces are formed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpaceOrigins {
    /// `https`, or `http` on a development machine.
    pub scheme: String,
    /// The host and the path prefix of an address, by `content.mode`.
    pub addressing: Addressing,
    /// The port, when it is not the default of the scheme.
    pub port: Option<u16>,
    /// The port of a custom domain, when it is not the default of the
    /// scheme: `port`, except behind a proxy that ends TLS for domains,
    /// which is reached at the scheme's own port.
    pub domain_port: Option<u16>,
}

impl SpaceOrigins {
    /// The origin of an address, without a trailing `/`. Under a shared
    /// host it is the same for every space; a custom domain is its own.
    pub fn origin(&self, value: &str, kind: AddressKind) -> String {
        let host = self.addressing.host(value, kind);
        let port = if kind == AddressKind::Domain {
            self.domain_port
        } else {
            self.port
        };
        match port {
            Some(port) => format!("{}://{host}:{port}", self.scheme),
            None => format!("{}://{host}", self.scheme),
        }
    }

    /// An address without a trailing `/`: its origin, and its path prefix
    /// where spaces share a host. The reserved path of the content-session
    /// flow is directly under it.
    pub fn base(&self, value: &str, kind: AddressKind) -> String {
        format!(
            "{}{}",
            self.origin(value, kind),
            self.addressing.base_path(value, kind)
        )
    }

    /// Whether one content session is good at every address of the
    /// content host: `host` mode. A custom domain is never one of them.
    pub const fn host_wide_sessions(&self) -> bool {
        matches!(self.addressing, Addressing::Host { .. })
    }
}

/// What the hub tells this crate about the server.
#[derive(Clone, Debug)]
pub struct AuthConfig {
    /// The Hub's own origin, for example `https://hub.example.com`.
    pub hub_origin: String,
    pub space_origins: SpaceOrigins,
    /// `server.allow_insecure_cookies`.
    pub allow_insecure_cookies: bool,
    /// `access.cache_ttl`.
    pub cache_ttl: Duration,
    /// `access.max_stale`.
    pub max_stale: Duration,
    /// `access.fetch_timeout`, as the Hub decided it: how long a read of
    /// the database for the access cache may take; `None`: no limit.
    pub fetch_timeout: Option<Duration>,
    /// The most entries each part of the access cache holds.
    pub cache_capacity: usize,
    /// The cost of a password hash.
    pub hash: HashParams,
    /// How many passwords are hashed or verified at once. Each takes the
    /// memory of `hash` and a processor.
    pub hash_parallelism: usize,
    /// How long a request waits for its turn to hash before it is turned
    /// away with `auth.throttled`.
    pub hash_wait: Duration,
    /// `auth.local`: who may sign in with a local password.
    pub local: LocalSignIn,
    /// `auth.session_max`: the longest a sign-in session lasts.
    pub session_max: Duration,
    /// The sign-in providers, in the order of the configuration.
    pub providers: Vec<ProviderSetup>,
    /// `auth.token_max_lifetime`: the longest a token created from now on
    /// may live, of either form.
    pub token_max_lifetime: Duration,
    /// `extensions.connect.enabled`: whether tokens of Posit Connect's
    /// form may be created and used (on the extension's routes only).
    pub connect_tokens: bool,
    /// `auth.groups_may_hold_admin`: whether a group's `admin` role counts.
    pub groups_may_hold_admin: bool,
    /// `[galaxies]`: the most galaxies, the names none may take and the
    /// bounds a new one starts with.
    pub galaxies: GalaxiesConfig,
}

/// The most passwords hashed at once, however many processors there are.
const MAX_HASH_PARALLELISM: usize = 4;

/// One hash for each processor, and at most four: with the default cost
/// that is under 80 MiB, whatever number of sign-ins arrive together.
fn default_hash_parallelism() -> usize {
    std::thread::available_parallelism()
        .map_or(1, std::num::NonZero::get)
        .min(MAX_HASH_PARALLELISM)
}

impl AuthConfig {
    /// The defaults of the specification for the given addresses.
    pub fn new(hub_origin: impl Into<String>, space_origins: SpaceOrigins) -> Self {
        Self {
            hub_origin: hub_origin.into(),
            space_origins,
            allow_insecure_cookies: false,
            cache_ttl: Duration::from_secs(30),
            max_stale: Duration::from_secs(300),
            fetch_timeout: None,
            cache_capacity: 10_000,
            hash: HashParams::default(),
            hash_parallelism: default_hash_parallelism(),
            hash_wait: Duration::from_secs(10),
            local: LocalSignIn::All,
            session_max: Duration::from_secs(7 * 24 * 60 * 60),
            providers: Vec::new(),
            token_max_lifetime: Duration::from_secs(365 * 24 * 60 * 60),
            connect_tokens: false,
            groups_may_hold_admin: false,
            galaxies: GalaxiesConfig::default(),
        }
    }
}

/// Who makes a request, once the request is authenticated.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Principal {
    pub user: User,
    /// The server role of the user.
    pub role: ServerRole,
    /// The groups the user is a member of.
    pub groups: Vec<Group>,
    /// The galaxy roles of the user, its own and its groups'.
    pub galaxies: Arc<HeldGalaxies>,
    /// The scopes of the token. `None` for a sign-in session, which may do
    /// whatever its user may.
    pub scopes: Option<Vec<ScopeEntry>>,
    /// The sign-in session, when the request came with its cookie.
    pub session: Option<SessionId>,
    /// The token, when the request came with one.
    pub token: Option<TokenId>,
    /// Whether the token was issued by `openseat login`, to a person. It says
    /// whose work a request is and gives no right: what needs a sign-in in
    /// person asks [`Principal::signed_in_at`]. Not set for a token that an
    /// earlier release issued without a proven sign-in.
    pub login_token: bool,
    /// For a token issued by `openseat login` whose sign-in the Hub saw
    /// proved: when that was. `None` for any other credential.
    pub signed_in_at: Option<Millis>,
    /// For a sign-in session: when its person signed in by proof (the
    /// password checked, or a provider asked to sign them in again). `None`
    /// for a token, and for a session from an ordinary sign-in through a
    /// provider. Read by [`Principal::has_fresh_session_proof`] (the rule
    /// for a token made with a session) and by the approval of a
    /// command-line sign-in, which gives it to the token.
    pub session_signed_in_at: Option<Millis>,
    /// For a sign-in session: when the session began. `None` for a token.
    /// An ordinary sign-in through a provider has this and no
    /// `session_signed_in_at`.
    pub session_started_at: Option<Millis>,
    /// For a token of the `dashboard` form: the sign-in session it is bound
    /// to. Such a principal has no `session`, no `signed_in_at` and no
    /// `session_signed_in_at`: it is never "signed in in person".
    pub dashboard: Option<DashboardSession>,
    /// The address the request came from, for the event log.
    pub source_addr: Option<IpAddr>,
    /// The snapshot of the roles the request started with: every check of
    /// the request evaluates from it.
    pub roles: Arc<RoleSnapshot>,
}

/// The session a dashboard token is bound to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DashboardSession {
    pub session: SessionId,
    /// When that session's person signed in by proof (the password checked,
    /// or a provider asked again); `None` for an ordinary sign-in through a
    /// provider. Read for the reads of administrators (design, C7).
    pub signed_in_at: Option<Millis>,
    /// When the token was replaced by a renewal, if it was: the request came
    /// within the grace after it (DB-27). A followed stream opened so ends
    /// with that grace.
    pub replaced_at: Option<Millis>,
}

impl Principal {
    /// Whether the request came with a token of the `dashboard` form.
    pub fn is_dashboard(&self) -> bool {
        self.dashboard.is_some()
    }

    /// Whether the credential is a sign-in session whose person proved who
    /// they are within fifteen minutes (design, C7): what a dashboard token
    /// bound to it would have.
    pub fn has_fresh_session_sign_in(&self, now: Millis) -> bool {
        self.session.is_some()
            && self
                .session_signed_in_at
                .is_some_and(|at| at <= now + MINUTE && now - at <= dashboard::FRESH_SIGN_IN)
    }

    /// Whether the dashboard's session signed in by proof within fifteen
    /// minutes (design, C7). False for any other credential.
    pub fn has_fresh_dashboard_sign_in(&self, now: Millis) -> bool {
        self.dashboard
            .and_then(|d| d.signed_in_at)
            .is_some_and(|at| at <= now + MINUTE && now - at <= dashboard::FRESH_SIGN_IN)
    }
}

/// How long after a sign-in in person an action that needs one may be
/// taken with its token (B14).
pub const RECENT_SIGN_IN: Millis = 15 * MINUTE;

impl Principal {
    /// Refuses, with `auth.recent_signin_required`, unless the credential
    /// is a token from `openseat login` whose sign-in was within the last
    /// 15 minutes. A sign-in session's cookie, a token made with `tokens
    /// create`, a token of an earlier sign-in and a token approved by a
    /// session without a recent sign-in do not count (B14).
    pub fn require_recent_sign_in(&self, now: Millis) -> Result<()> {
        let recent = self
            .signed_in_at
            .is_some_and(|at| at <= now + MINUTE && now - at <= RECENT_SIGN_IN);
        if recent {
            return Ok(());
        }
        let why = if self.signed_in_at.is_some() {
            "Your sign-in is more than 15 minutes old."
        } else {
            "This token carries no recent sign-in: it was made with `openseat tokens create`, or \
             approved in a browser whose own sign-in was not recent."
        };
        Err(Error::new(
            ErrorCode::AuthRecentSigninRequired,
            format!(
                "{why} This action needs a sign-in in person within the last 15 minutes: run \
                 `openseat login --fresh`, which asks you to prove who you are again, and try \
                 again."
            ),
        ))
    }

    /// Refuses, with `auth.recent_signin_required`, unless the credential
    /// is a sign-in session whose person signed in by proof within the last
    /// 15 minutes (C30). No page uses it now: the pages that make a token
    /// ask for the proof of [`crate::proof`] (DB-17, DB-23).
    pub fn require_recent_session_sign_in(&self, now: Millis) -> Result<()> {
        let recent = self.session.is_some()
            && self
                .session_signed_in_at
                .is_some_and(|at| at <= now + MINUTE && now - at <= RECENT_SIGN_IN);
        if recent {
            Ok(())
        } else {
            Err(Error::new(
                ErrorCode::AuthRecentSigninRequired,
                "This needs a sign-in within the last 15 minutes. Sign in again, then create the \
                 token.",
            ))
        }
    }

    /// The user as the access rules see it.
    pub fn subject(&self) -> Subject {
        Subject::new(
            self.user.id,
            self.role,
            self.groups.iter().map(|g| g.id).collect(),
            Arc::clone(&self.galaxies),
            Arc::clone(&self.roles),
        )
    }

    /// The user as the checks of an object see it: a dashboard token whose
    /// person has no fresh sign-in has no more than the access the account
    /// itself has, without `admin`, its every-space roles and most of its
    /// server permissions (DB-25 (3)).
    pub fn effective_subject(&self, now: Millis) -> Subject {
        let subject = self.subject();
        if self.is_dashboard()
            && access::beyond_limited(&subject)
            && !self.has_fresh_dashboard_sign_in(now)
        {
            access::limited(&subject)
        } else {
            subject
        }
    }

    /// The person behind the dashboard's token, for a check when a review is
    /// prepared: the same account with the same roles and no scope, as the
    /// session that agrees to the review has none. The token's scope says
    /// what the token may do, not what the person may give. Whoever asks has
    /// checked the permission and the fresh sign-in before. It is no more
    /// "signed in in person" than the token is.
    pub fn as_the_person(&self) -> Principal {
        Principal {
            scopes: None,
            ..self.clone()
        }
    }

    /// What the credential's scope covers, with the roles of this request's
    /// snapshot. The one way to ask.
    pub fn grant(&self) -> ScopeGrant {
        ScopeGrant::of_entries(self.scopes.as_deref(), self.roles.as_ref())
    }

    /// Whether the request may use `perm` in the galaxy: the account holds
    /// it there, and the credential's scope covers it (galaxies, GX-55). What
    /// a dashboard token would hold only after a fresh sign-in counts as not
    /// held ([`Principal::effective_subject`]); whoever has to ask for that
    /// sign-in compares with [`Principal::subject`].
    pub fn holds_in_galaxy(&self, galaxy: GalaxyId, perm: Perm, now: Millis) -> bool {
        (access::galaxy_permissions(&self.effective_subject(now), galaxy)
            & self.grant().covers_galaxies())
        .contains(perm)
    }

    /// The legacy question, over the words of the scope alone: whether they
    /// cover a request that needs `needed` on `space`. Only for the Connect
    /// routes and the oracle; every other check asks [`Principal::grant`].
    pub fn allows(&self, needed: Needed, space: Option<&SpaceName>) -> bool {
        let Some(held) = &self.scopes else {
            return true;
        };
        let words: Vec<TokenScope> = held
            .iter()
            .filter_map(|entry| match entry {
                ScopeEntry::Word(word) => Some(word.clone()),
                _ => None,
            })
            .collect();
        TokenScope::allows(&words, needed, space)
    }

    /// Whether the credential may list, create and revoke tokens of its
    /// user through the API: a session may, and a token whose scope gives
    /// `account.tokens`. A token that only starts runs is handed to a
    /// scheduler or a script; it must not be able to make itself a longer
    /// life or revoke its owner's other tokens.
    pub fn may_manage_tokens(&self) -> bool {
        self.grant().covers(None).contains(Perm::AccountTokens)
    }

    /// As [`Principal::may_manage_tokens`], with `auth.forbidden` for a
    /// refusal.
    pub fn require_token_management(&self) -> Result<()> {
        if self.may_manage_tokens() {
            Ok(())
        } else {
            Err(Error::new(
                ErrorCode::AuthForbidden,
                "This token cannot list, create or revoke tokens: it needs the scope `read`, \
                 `deploy` or `admin` for that. Sign in with `openseat login`.",
            ))
        }
    }

    /// As [`Principal::allows`], with `auth.forbidden` for a refusal.
    pub fn require(&self, needed: Needed, space: Option<&SpaceName>) -> Result<()> {
        if self.allows(needed, space) {
            Ok(())
        } else {
            Err(Error::new(
                ErrorCode::AuthForbidden,
                "This token's scopes do not cover the request. Create a token with the scope it \
                 needs, or sign in again with `openseat login`.",
            ))
        }
    }
}

/// The galaxy roles of an account, its own and its groups'.
pub(crate) async fn galaxies_of<S: Store>(store: &S, user: UserId) -> Result<Arc<HeldGalaxies>> {
    let roles = store.galaxy_roles_of_user(user).await.map_err(db)?;
    Ok(permissions::held_galaxies(roles))
}

/// The account as the rules see it, with its groups and its galaxy roles as
/// the store has them now. The way to read a subject from the store, so that
/// none is asked about a space or a galaxy without its galaxy roles.
pub(crate) async fn subject_of<S: Store>(
    store: &S,
    user: &User,
    roles: Arc<RoleSnapshot>,
) -> Result<Subject> {
    let galaxies = galaxies_of(store, user.id).await?;
    Ok(Subject {
        galaxies,
        ..server_side_of(store, user, roles).await?
    })
}

/// The account with its groups and without its galaxy roles, which are not
/// read: only for what its server roles give (`admin`, a server permission).
async fn server_side_of<S: Store>(
    store: &S,
    user: &User,
    roles: Arc<RoleSnapshot>,
) -> Result<Subject> {
    let groups = store.list_groups_of_user(user.id).await.map_err(db)?;
    Ok(Subject::new(
        user.id,
        user.role,
        groups.into_iter().map(|g| g.id).collect(),
        Arc::default(),
        roles,
    ))
}

pub(crate) struct Inner<S> {
    pub(crate) store: S,
    pub(crate) signer: Arc<dyn Signer>,
    pub(crate) events: Arc<dyn EventSink>,
    pub(crate) clock: Arc<dyn Clock>,
    pub(crate) config: AuthConfig,
    pub(crate) hasher: Hasher,
    /// The turns to hash or verify a password.
    pub(crate) hash_slots: Arc<tokio::sync::Semaphore>,
    /// Verified against when the account does not exist, so that an unknown
    /// name takes as long as a wrong password.
    pub(crate) dummy_hash: String,
    pub(crate) cache: AccessCache<StoreSource<S>>,
    /// Seals the cookie of a sign-in through a provider.
    pub(crate) sealer: Sealer,
    pub(crate) providers: Vec<Arc<External>>,
    /// Counts the sign-ins each client address starts at a provider.
    pub(crate) starts: limit::StartLimiter,
    /// Counts the SAML responses each client address posts that are
    /// refused before the browser's cookie is checked.
    pub(crate) acs_posts: limit::StartLimiter,
    /// The turns to check a SAML response.
    pub(crate) saml_checks: Arc<tokio::sync::Semaphore>,
    /// Caps the events of refused SAML responses.
    pub(crate) refusal_events: limit::EventCap,
    /// Caps the events of refusals to give more than one holds.
    pub(crate) denied_events: limit::EventCap,
    /// What the cap on waiting device codes did.
    pub(crate) evictions: device::Evictions,
    /// The provider of host accounts, if one is configured.
    pub(crate) pam: Option<pam::Host>,
    /// The snapshot of the roles every check evaluates from.
    pub(crate) roles: Arc<RoleWatch>,
}

/// What [`Auth::spaces_opened_now`] answers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpacesOpened {
    /// For each space asked: whether the account may open it, or `None`
    /// when the space is gone.
    pub opened: Vec<Option<bool>>,
    /// Whether the account's roles let it open every space.
    pub reaches_all: bool,
}

/// Everything about sign-in and access, over one store.
pub struct Auth<S> {
    pub(crate) inner: Arc<Inner<S>>,
}

impl<S> Clone for Auth<S> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl<S: Store + Clone + 'static> Auth<S> {
    /// Fails only if the operating system gives no random bytes.
    pub fn new(
        store: S,
        signer: Arc<dyn Signer>,
        sealer: Sealer,
        events: Arc<dyn EventSink>,
        clock: Arc<dyn Clock>,
        mut config: AuthConfig,
    ) -> Result<Self> {
        let hasher = Hasher::new(config.hash);
        let dummy_hash = hasher.hash(&random_value()?)?;
        let roles = Arc::new(RoleWatch::new(
            i64::try_from(config.max_stale.max(config.cache_ttl).as_millis()).unwrap_or(i64::MAX),
            config.groups_may_hold_admin,
        ));
        let cache = AccessCache::new(
            StoreSource(store.clone()),
            Arc::clone(&clock),
            config.cache_ttl,
            config.max_stale,
            config.cache_capacity,
        )
        .with_fetch_cap(config.fetch_timeout)
        .with_session_max(config.session_max)
        .with_host_wide_sessions(config.space_origins.host_wide_sessions())
        .with_roles(Arc::clone(&roles));
        let pam = pam::Host::build(config.providers.iter().map(|s| &s.config));
        let providers = External::build(
            std::mem::take(&mut config.providers),
            &config.hub_origin,
            clock.now(),
        );
        Ok(Self {
            inner: Arc::new(Inner {
                store,
                signer,
                events,
                clock,
                hasher,
                hash_slots: Arc::new(tokio::sync::Semaphore::new(config.hash_parallelism.max(1))),
                dummy_hash,
                cache,
                sealer,
                providers,
                starts: limit::StartLimiter::default(),
                acs_posts: limit::StartLimiter::default(),
                saml_checks: Arc::new(tokio::sync::Semaphore::new(saml_flow::CHECKS_AT_ONCE)),
                refusal_events: limit::EventCap::default(),
                denied_events: limit::EventCap::default(),
                evictions: device::Evictions::default(),
                pam,
                roles,
                config,
            }),
        })
    }

    /// The view of access the proxy uses.
    pub fn decider(&self) -> Arc<dyn AccessDecider> {
        Arc::new(Decider::new(self.clone()))
    }

    /// The snapshot of the roles to decide by. Fails with
    /// `storage.database_unavailable` when the database has not answered
    /// for `access.max_stale` and what was read last is too old to use.
    pub fn roles(&self) -> Result<Arc<RoleSnapshot>> {
        self.inner
            .roles
            .current(self.now())
            .ok_or_else(permissions::roles_unavailable)
    }

    /// Whether the account holds `admin`, directly or through a group.
    /// The groups are read only when the snapshot lets a group give `admin`.
    pub async fn user_holds_admin(&self, user: &User) -> Result<bool> {
        if user.disabled {
            return Ok(false);
        }
        if user.role == ServerRole::Admin {
            return Ok(true);
        }
        let roles = self.roles()?;
        if !roles.admin_by_group() {
            return Ok(false);
        }
        let subject = server_side_of(&self.inner.store, user, roles).await?;
        Ok(access::holds_admin(&subject))
    }

    /// Whether a token of this account may have the scope `admin` (AC-33):
    /// the account holds a server permission other than
    /// `server.spaces.create`, by its own role or through a group.
    pub async fn user_may_ask_admin(&self, user: &User) -> Result<bool> {
        use openseat_types::permissions::{Kind, Perm, PermSet};
        if user.disabled {
            return Ok(false);
        }
        if user.role == ServerRole::Admin {
            return Ok(true);
        }
        let subject = server_side_of(&self.inner.store, user, self.roles()?).await?;
        let held = access::server_permissions(&subject) & PermSet::kind(Kind::Server);
        Ok(!held
            .difference(PermSet::of(&[Perm::ServerSpacesCreate]))
            .is_empty())
    }

    /// Whether the enabled account `user` holds the server permission
    /// `perm` now, by its own role or through a group. `Ok(false)` for an
    /// account that is gone or disabled. An error when the database or the
    /// roles cannot be read.
    pub async fn user_holds_server_permission(
        &self,
        user: UserId,
        perm: openseat_types::permissions::Perm,
    ) -> Result<bool> {
        let Some(user) = self.inner.store.user(user).await.map_err(db)? else {
            return Ok(false);
        };
        if user.disabled {
            return Ok(false);
        }
        let roles = self.roles()?;
        let subject = server_side_of(&self.inner.store, &user, roles).await?;
        Ok(access::server_permissions(&subject).contains(perm))
    }

    /// What the enabled account `user` holds now, for work done for an
    /// account that is not at hand, as a rebuild is: its server permissions,
    /// and, when `space` is named, what it holds in that space. The account
    /// is read once, with its groups, and the space with its rules once.
    ///
    /// This is the account's own power: it ignores the scope of any token
    /// and the fresh sign-in of the dashboard, and the callers apply the
    /// scope themselves. `None` when the account is gone or disabled. The
    /// space part is `None` when the space is gone.
    pub async fn user_permissions_now(
        &self,
        user: UserId,
        space: Option<openseat_types::id::SpaceId>,
    ) -> Result<
        Option<(
            openseat_types::permissions::PermSet,
            Option<openseat_types::permissions::PermSet>,
        )>,
    > {
        let store = &self.inner.store;
        let Some(user) = store.user(user).await.map_err(db)?.filter(|u| !u.disabled) else {
            return Ok(None);
        };
        let subject = subject_of(&self.inner.store, &user, self.roles()?).await?;
        let server = access::server_permissions(&subject);
        let in_space = match space {
            None => None,
            Some(id) => match store.space(id).await.map_err(db)? {
                None => None,
                Some(space) => {
                    let rules = store.list_access_rules(space.id).await.map_err(db)?;
                    Some(access::space_permissions(
                        &subject,
                        &access::SpaceAccess::of(&space, &rules),
                    ))
                }
            },
        };
        Ok(Some((server, in_space)))
    }

    /// Which of these spaces the account may open now, by its roles: the
    /// account and its groups are read once, each space with its rules
    /// once. A space that is gone is `None` in its place. `reaches_all` is
    /// whether the roles let the account open every space, those that are
    /// gone too. `None` when the account is gone or disabled. Like
    /// [`Auth::user_permissions_now`], this ignores the scope of any token.
    pub async fn spaces_opened_now(
        &self,
        user: UserId,
        spaces: &[openseat_types::id::SpaceId],
    ) -> Result<Option<SpacesOpened>> {
        let store = &self.inner.store;
        let Some(user) = store.user(user).await.map_err(db)?.filter(|u| !u.disabled) else {
            return Ok(None);
        };
        let subject = subject_of(&self.inner.store, &user, self.roles()?).await?;
        let reaches_all = access::power(&subject)
            .every_space
            .contains(openseat_types::permissions::Perm::SpaceOpen);
        let mut opened = Vec::with_capacity(spaces.len());
        for id in spaces {
            opened.push(match store.space(*id).await.map_err(db)? {
                None => None,
                Some(space) => {
                    let rules = store.list_access_rules(space.id).await.map_err(db)?;
                    Some(
                        access::space_permissions(
                            &subject,
                            &access::SpaceAccess::of(&space, &rules),
                        )
                        .contains(openseat_types::permissions::Perm::SpaceOpen),
                    )
                }
            });
        }
        Ok(Some(SpacesOpened {
            opened,
            reaches_all,
        }))
    }

    /// Whether the account may set the space's visibility to `to` by the
    /// rule `set_access` applies (AC-18): a move between private and open
    /// gives or takes the `viewer` role from everyone, so the account must
    /// hold what that role holds in the space. `None` when the account or
    /// the space is gone, or the account is disabled. Ignores the scope of
    /// any token, like [`Auth::user_permissions_now`].
    pub async fn may_set_visibility_now(
        &self,
        user: UserId,
        space: openseat_types::id::SpaceId,
        to: openseat_types::project::Visibility,
    ) -> Result<Option<bool>> {
        let store = &self.inner.store;
        let Some(user) = store.user(user).await.map_err(db)?.filter(|u| !u.disabled) else {
            return Ok(None);
        };
        let Some(space) = store.space(space).await.map_err(db)? else {
            return Ok(None);
        };
        if !permissions::visibility_moves_open(space.visibility, to) {
            return Ok(Some(true));
        }
        let roles = self.roles()?;
        let subject = subject_of(store, &user, Arc::clone(&roles)).await?;
        let rules = store.list_access_rules(space.id).await.map_err(db)?;
        let here = access::space_permissions(&subject, &access::SpaceAccess::of(&space, &rules));
        let viewer = roles.set_of_rule_role(openseat_store::model::SpaceRole::Viewer);
        Ok(Some(permissions::may_give_space(here, viewer).is_ok()))
    }

    /// The watch the snapshot is held in, for the parts of the Hub that
    /// decide off a request (the mail lists and following).
    pub fn role_view(&self) -> permissions::RoleView {
        permissions::RoleView::new(Arc::clone(&self.inner.roles), Arc::clone(&self.inner.clock))
    }

    /// Reads the roles from the database and swaps the snapshot. Drops the
    /// cached accounts and groups. Answers the access revision now held.
    pub async fn load_roles(&self) -> Result<i64> {
        let revision = self
            .inner
            .roles
            .load(&self.inner.store, self.now())
            .await
            .map_err(db)?;
        self.inner.cache.invalidate_groups();
        Ok(revision)
    }

    /// Call it after a write of a role or a group's role committed, with
    /// the access revision the write answered: it loads the roles when the
    /// snapshot held is older.
    pub async fn roles_changed(&self, access_revision: i64) -> Result<()> {
        if self.inner.roles.held().revision() < access_revision {
            self.load_roles().await?;
            self.inner
                .cache
                .forget_tokens_of_gone_roles(&self.inner.roles.held());
        }
        Ok(())
    }

    /// Reads the access revision every `every`, for ever, and loads the
    /// roles when it changed, as a change made on another member is seen.
    /// Spawn it once.
    pub fn watch_roles(
        &self,
        every: Duration,
    ) -> impl std::future::Future<Output = ()> + Send + 'static {
        let auth = self.clone();
        async move {
            let mut ticker = tokio::time::interval(every);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                ticker.tick().await;
                let was_failing = auth.inner.roles.failing();
                let swapped = auth.inner.roles.poll(&auth.inner.store, auth.now()).await;
                if swapped {
                    auth.inner.cache.invalidate_groups();
                    auth.inner
                        .cache
                        .forget_tokens_of_gone_roles(&auth.inner.roles.held());
                }
                match (was_failing, auth.inner.roles.failing()) {
                    (false, true) => tracing::warn!(
                        "roles.poll_failed: the Hub cannot read the access revision. The roles \
                         it read last are used until access.max_stale."
                    ),
                    (true, false) => tracing::info!(
                        "roles.poll_resumed: the Hub reads the access revision again."
                    ),
                    _ => {}
                }
            }
        }
    }

    /// The access cache, for the API to invalidate after a change it made
    /// by other means than this crate.
    pub fn cache(&self) -> &AccessCache<StoreSource<S>> {
        &self.inner.cache
    }

    /// The principal of the token a followed stream was opened with, when
    /// the stream checks its caller again. As [`Auth::authenticate_bearer`],
    /// but the dashboard's token is good although it was replaced since
    /// (DB-25 (1)), unless the stream was opened with a token that was
    /// already replaced: `opened_replaced` is the time of that replacement,
    /// and the stream ends with the grace after it (DB-27 (2)).
    pub async fn authenticate_bearer_again(
        &self,
        value: &str,
        source_addr: Option<IpAddr>,
        opened_replaced: Option<Millis>,
    ) -> Result<Principal> {
        if dashboard::is_dashboard_token_shape(value) {
            return self
                .authenticate_dashboard_again(value, source_addr, opened_replaced)
                .await;
        }
        self.authenticate_bearer(value, source_addr).await
    }

    /// The principal of a sign-in session, from the value of its cookie.
    /// Fails with `auth.invalid_credentials` when the session is unknown or
    /// over: the caller sends the browser to the sign-in page.
    pub async fn authenticate_session(
        &self,
        value: &str,
        source_addr: Option<IpAddr>,
    ) -> Result<Principal> {
        let Some((session, user)) = self.live_session(value).await? else {
            return Err(Error::new(
                ErrorCode::AuthInvalidCredentials,
                "You are not signed in, or the session has ended. Sign in again.",
            ));
        };
        let groups = self
            .inner
            .store
            .list_groups_of_user(user.id)
            .await
            .map_err(db)?;
        let galaxies = galaxies_of(&self.inner.store, user.id).await?;
        let roles = self.roles()?;
        Ok(Principal {
            role: user.role,
            user,
            groups,
            galaxies,
            scopes: None,
            session: Some(session.id),
            token: None,
            signed_in_at: None,
            login_token: false,
            session_signed_in_at: session.signed_in_at,
            session_started_at: Some(session.created_at),
            dashboard: None,
            source_addr,
            roles,
        })
    }

    /// The principal of a token from the `Authorization` header. Fails with
    /// `auth.invalid_credentials`, `auth.token_expired`, or
    /// `storage.database_unavailable` when the token cannot be vouched for.
    ///
    /// Only a token of the `hub` form is looked up. A value of the shape of
    /// Posit Connect's tokens is refused without a look-up: such a token
    /// works only on the routes of the Connect extension (§7).
    pub async fn authenticate_bearer(
        &self,
        value: &str,
        source_addr: Option<IpAddr>,
    ) -> Result<Principal> {
        if is_connect_token_shape(value) {
            return Err(connect_token_elsewhere());
        }
        if dashboard::is_dashboard_token_shape(value) {
            return self.authenticate_dashboard(value, source_addr).await;
        }
        self.principal_of(self.inner.cache.token_lookup(value).await, source_addr)
    }

    /// The principal of a token presented to the Connect extension, in
    /// `Authorization: Key`, or carried by one of its requests inside the
    /// Hub. `via_extension` is true only for a request that bears the
    /// extension's in-process mark: only then is a value of Connect's form
    /// looked up, and only while the extension is enabled. A `hub` token is
    /// accepted too, since `rsconnect` and `rsconnect-python` take any key.
    pub async fn authenticate_key(
        &self,
        value: &str,
        via_extension: bool,
        source_addr: Option<IpAddr>,
    ) -> Result<Principal> {
        // A dashboard token is accepted by no extension (design, §4).
        if dashboard::is_dashboard_token_shape(value) {
            return Err(Error::new(
                ErrorCode::AuthInvalidCredentials,
                "A dashboard token is not accepted here.",
            ));
        }
        if !is_connect_token_shape(value) {
            return self.authenticate_bearer(value, source_addr).await;
        }
        if !via_extension {
            return Err(connect_token_elsewhere());
        }
        let found = if self.inner.config.connect_tokens {
            self.inner
                .cache
                .token_lookup_of(value, TokenForm::Connect)
                .await
        } else {
            TokenLookup::Unknown
        };
        self.principal_of(found, source_addr)
    }

    fn principal_of(&self, found: TokenLookup, source_addr: Option<IpAddr>) -> Result<Principal> {
        match found {
            TokenLookup::Found(found) => Ok(Principal {
                roles: self.roles()?,
                role: found.user.role,
                user: found.user,
                groups: found.groups,
                galaxies: found.galaxies,
                scopes: Some(found.scopes),
                session: None,
                token: Some(found.token.id),
                login_token: found.token.interactive,
                signed_in_at: found
                    .token
                    .interactive
                    .then_some(found.token.signed_in_at)
                    .flatten(),
                session_signed_in_at: None,
                session_started_at: None,
                dashboard: None,
                source_addr,
            }),
            TokenLookup::Unknown => Err(Error::new(
                ErrorCode::AuthInvalidCredentials,
                "The token is not valid. Sign in again with `openseat login`.",
            )),
            TokenLookup::Expired => Err(Error::new(
                ErrorCode::AuthTokenExpired,
                "The token has expired. Sign in again with `openseat login`.",
            )),
            TokenLookup::Unavailable => Err(Error::new(
                ErrorCode::StorageDatabaseUnavailable,
                "The database is unavailable, so the token cannot be checked. Try again shortly.",
            )),
        }
    }

    /// `auth.token_max_lifetime` in milliseconds.
    pub(crate) fn max_token_life(&self) -> Millis {
        i64::try_from(self.inner.config.token_max_lifetime.as_millis()).unwrap_or(Millis::MAX)
    }

    /// Removes what has expired: sessions, content sessions, codes, tokens,
    /// counts of failed sign-ins, and waiting SAML sign-ins with their
    /// replay records. The hub calls it now and then.
    pub async fn sweep(&self) -> Result<()> {
        let now = self.now();
        let store = &self.inner.store;
        store.delete_expired_auth_codes(now).await.map_err(db)?;
        store.delete_expired_dashboard(now).await.map_err(db)?;
        store.empty_expired_reviews(now).await.map_err(db)?;
        store
            .delete_expired_reviews(now - review::KEPT_AFTER_MS)
            .await
            .map_err(db)?;
        store
            .delete_expired_content_sessions(now)
            .await
            .map_err(db)?;
        store.delete_expired_sessions(now).await.map_err(db)?;
        store.delete_expired_tokens(now).await.map_err(db)?;
        // An expired device code is kept a while, so that a CLI still
        // polling learns that it expired.
        store
            .delete_expired_device_codes(now - HOUR)
            .await
            .map_err(db)?;
        // A count is remembered for a while after its delay has passed, so
        // that the delay keeps growing for someone who keeps guessing.
        store
            .delete_passed_login_attempts(now - local::ATTEMPT_MEMORY)
            .await
            .map_err(db)?;
        store.delete_expired_saml_rows(now).await.map_err(db)?;
        self.record_passed_refusal_counts();
        self.record_passed_denied_counts();
        self.record_passed_host_refusal_counts();
        Ok(())
    }

    /// The time by the clock that sign-in goes by.
    pub fn now(&self) -> Millis {
        self.inner.clock.now()
    }

    pub(crate) fn record(&self, event: Event) {
        self.inner.events.record(event);
    }

    /// An event caused by `actor`.
    pub(crate) fn event_by(&self, kind: &str, actor: &Principal) -> Event {
        Event::new(kind, self.now()).actor(actor.user.id, actor.source_addr)
    }
}

/// The refusal of a value of Posit Connect's form where it is not taken.
/// The value is not looked up, so the answer says nothing about whether it
/// exists.
pub(crate) fn connect_token_elsewhere() -> Error {
    Error::new(
        ErrorCode::AuthInvalidCredentials,
        "This token is for Posit Connect's clients and works only with them. Sign in with \
         `openseat login` for the Hub's own CLI and API.",
    )
}

/// A storage failure as the API reports it.
pub(crate) fn db(e: StoreError) -> Error {
    e.into()
}

/// A failure inside the Hub that the caller can only retry. The error
/// codes have none for it, so it is reported as a service that is
/// unavailable for the moment.
/// The outcome of a sign-in as the metric `openseat.sign_in.attempts`
/// reports it: `succeeded`, `throttled`, `unavailable` or `refused`.
pub fn sign_in_outcome(result: std::result::Result<(), ErrorCode>) -> &'static str {
    match result {
        Ok(()) => "succeeded",
        Err(ErrorCode::AuthThrottled | ErrorCode::AuthBusy) => "throttled",
        Err(ErrorCode::AuthProviderUnavailable | ErrorCode::StorageDatabaseUnavailable) => {
            "unavailable"
        }
        Err(_) => "refused",
    }
}

pub(crate) fn internal(what: impl std::fmt::Display) -> Error {
    Error::new(
        ErrorCode::StorageDatabaseUnavailable,
        format!("The Hub could not complete the request ({what}). Try again."),
    )
}

/// 32 random bytes as text.
pub(crate) fn random_value() -> Result<String> {
    openseat_secrets::random_token().map_err(internal)
}

pub(crate) const SECOND: Millis = 1000;
pub(crate) const MINUTE: Millis = 60 * SECOND;
pub(crate) const HOUR: Millis = 60 * MINUTE;
pub(crate) const DAY: Millis = 24 * HOUR;
