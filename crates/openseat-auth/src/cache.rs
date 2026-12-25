//! The access cache and the `AccessDecider` the proxy uses.
//!
//! Core §3 sets the rules. An entry is fresh for `access.cache_ttl`; after
//! that it is read again from the database. While the database does not
//! answer, an entry is still served until it is `access.max_stale` old;
//! after that nothing can be vouched for and the answer is "unavailable".
//! Public spaces keep serving. Changes made through this node's API call
//! the `invalidate` functions, so they apply at once.

use crate::access::{self, SpaceAccess, Subject};
use crate::local::is_change_token;
use crate::permissions::{HeldGalaxies, RoleSnapshot, RoleWatch, held_galaxies};
use crate::session::{TOUCH_INTERVAL, session_expiry};
use crate::{Auth, Clock};
use openseat_store::model::{
    AccessRule, ContentSession, Group, Millis, Session, Space, Token, User,
};
use openseat_store::repo::{Store, StoreResult};
use openseat_types::Result;
use openseat_types::api::auth::TOKEN_PREFIX;
use openseat_types::api::tokens::{ScopeEntry, TokenForm, is_connect_token_shape};
use openseat_types::id::{ContentSessionId, GalaxyId, SessionId, SpaceId, TokenId, UserId};
use openseat_types::permissions::{Perm, RoleKind, ScopeGrant};
use openseat_types::ports::{
    AccessDecider, AccessDecision, AuthCode, ContentSessionGrant, ContentSessionStart,
    ContentSessionValue, Credential, HostSessionGrant, Place, PortFuture, ReturnPath, SessionScope,
    StateValue, TokenValue, Viewer, Visitor,
};
use openseat_types::project::Visibility;
use std::collections::HashMap;
use std::future::Future;
use std::hash::Hash;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

/// What the cache reads from the database. The store provides it through
/// [`StoreSource`]; a test can put a source in front that fails on demand.
pub trait AccessSource: Send + Sync + 'static {
    fn content_session_by_hash(
        &self,
        hash: &str,
    ) -> impl Future<Output = StoreResult<Option<ContentSession>>> + Send;
    fn session(&self, id: SessionId) -> impl Future<Output = StoreResult<Option<Session>>> + Send;
    fn touch_session(
        &self,
        id: SessionId,
        last_seen_at: Millis,
        expires_at: Millis,
    ) -> impl Future<Output = StoreResult<()>> + Send;
    fn token_by_hash(&self, hash: &str) -> impl Future<Output = StoreResult<Option<Token>>> + Send;
    fn touch_token(&self, id: TokenId, now: Millis)
    -> impl Future<Output = StoreResult<()>> + Send;
    fn user(&self, id: UserId) -> impl Future<Output = StoreResult<Option<User>>> + Send;
    fn groups_of_user(&self, id: UserId) -> impl Future<Output = StoreResult<Vec<Group>>> + Send;
    /// The galaxy roles of the account, its own and its groups', as keys.
    fn galaxy_roles_of_user(
        &self,
        id: UserId,
    ) -> impl Future<Output = StoreResult<Vec<(GalaxyId, String)>>> + Send;
    fn space(&self, id: SpaceId) -> impl Future<Output = StoreResult<Option<Space>>> + Send;
    fn access_rules(
        &self,
        space: SpaceId,
    ) -> impl Future<Output = StoreResult<Vec<AccessRule>>> + Send;
}

/// A store as the source of the cache.
#[derive(Clone)]
pub struct StoreSource<S>(pub S);

impl<S: Store + 'static> AccessSource for StoreSource<S> {
    async fn content_session_by_hash(&self, hash: &str) -> StoreResult<Option<ContentSession>> {
        self.0.content_session_by_hash(hash).await
    }
    async fn session(&self, id: SessionId) -> StoreResult<Option<Session>> {
        self.0.session(id).await
    }
    async fn touch_session(&self, id: SessionId, seen: Millis, expires: Millis) -> StoreResult<()> {
        self.0.touch_session(id, seen, expires).await
    }
    async fn token_by_hash(&self, hash: &str) -> StoreResult<Option<Token>> {
        self.0.token_by_hash(hash).await
    }
    async fn touch_token(&self, id: TokenId, now: Millis) -> StoreResult<()> {
        self.0.touch_token(id, now).await
    }
    async fn user(&self, id: UserId) -> StoreResult<Option<User>> {
        self.0.user(id).await
    }
    async fn groups_of_user(&self, id: UserId) -> StoreResult<Vec<Group>> {
        self.0.list_groups_of_user(id).await
    }
    async fn galaxy_roles_of_user(&self, id: UserId) -> StoreResult<Vec<(GalaxyId, String)>> {
        self.0.galaxy_roles_of_user(id).await
    }
    async fn space(&self, id: SpaceId) -> StoreResult<Option<Space>> {
        self.0.space(id).await
    }
    async fn access_rules(&self, space: SpaceId) -> StoreResult<Vec<AccessRule>> {
        self.0.list_access_rules(space).await
    }
}

struct Slot<V> {
    value: V,
    fetched_at: Millis,
}

/// A bounded map of values with the time each was read.
struct Entries<K, V> {
    map: Mutex<HashMap<K, Slot<V>>>,
    capacity: usize,
}

impl<K: Eq + Hash + Clone, V: Clone> Entries<K, V> {
    fn new(capacity: usize) -> Self {
        Self {
            map: Mutex::new(HashMap::new()),
            capacity: capacity.max(1),
        }
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<K, Slot<V>>> {
        // A panic while the lock was held leaves the map usable.
        self.map.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The value and when it was read.
    fn get(&self, key: &K) -> Option<(V, Millis)> {
        self.lock()
            .get(key)
            .map(|slot| (slot.value.clone(), slot.fetched_at))
    }

    fn put(&self, key: K, value: V, now: Millis) {
        let mut map = self.lock();
        if map.len() >= self.capacity && !map.contains_key(&key) {
            // Full: the entry read longest ago makes room.
            let oldest = map
                .iter()
                .min_by_key(|(_, slot)| slot.fetched_at)
                .map(|(k, _)| k.clone());
            if let Some(oldest) = oldest {
                map.remove(&oldest);
            }
        }
        map.insert(
            key,
            Slot {
                value,
                fetched_at: now,
            },
        );
    }

    /// Changes a value in place; it stays as old as it was.
    fn modify(&self, key: &K, change: impl FnOnce(&mut V)) {
        if let Some(slot) = self.lock().get_mut(key) {
            change(&mut slot.value);
        }
    }

    fn remove(&self, key: &K) {
        self.lock().remove(key);
    }

    fn retain(&self, mut keep: impl FnMut(&V) -> bool) {
        self.lock().retain(|_, slot| keep(&slot.value));
    }

    fn clear(&self) {
        self.lock().clear();
    }

    fn len(&self) -> usize {
        self.lock().len()
    }
}

/// The outcome of reading through the cache.
enum Lookup<V> {
    Found(V),
    /// The database says there is no such row.
    Missing,
    /// The database did not answer and there is no entry young enough.
    /// Carries the entry that is too old, if there is one.
    Unavailable(Option<V>),
}

#[derive(Clone)]
struct SessionEntry {
    id: ContentSessionId,
    session_id: SessionId,
    scope: SessionScope,
    user_id: UserId,
    /// The earlier of the content session's end and its sign-in session's.
    expires_at: Millis,
}

#[derive(Clone)]
struct TokenEntry {
    token: Token,
    /// The entries, not what they cover: an edit of a role counts at the
    /// next request.
    scopes: Vec<ScopeEntry>,
}

#[derive(Clone)]
struct UserEntry {
    user: User,
    groups: Vec<Group>,
    galaxies: Arc<HeldGalaxies>,
}

#[derive(Clone)]
struct SpaceEntry {
    space: Space,
    rules: Vec<AccessRule>,
}

/// A token that may be used, with its account.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FoundToken {
    pub token: Token,
    pub scopes: Vec<ScopeEntry>,
    pub user: User,
    pub groups: Vec<Group>,
    pub galaxies: Arc<HeldGalaxies>,
}

/// What [`AccessCache::token_lookup`] found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TokenLookup {
    Found(Box<FoundToken>),
    /// No such token, or its account is gone, disabled, or has a one-time
    /// password it must replace first.
    Unknown,
    Expired,
    /// The database has been unreachable for too long to vouch for it.
    Unavailable,
}

/// How many entries each part of the cache holds, for the status page and
/// for tests.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CacheSizes {
    pub sessions: usize,
    pub tokens: usize,
    pub users: usize,
    pub spaces: usize,
}

/// The cache over the database that answers the proxy's questions.
pub struct AccessCache<D> {
    source: Arc<D>,
    clock: Arc<dyn Clock>,
    ttl: Millis,
    max_stale: Millis,
    /// `auth.session_max`.
    session_max: Millis,
    /// By the hash of the cookie value.
    sessions: Entries<String, SessionEntry>,
    /// By the hash of the token value.
    tokens: Entries<String, TokenEntry>,
    /// The hash a token id is cached under.
    token_hashes: Mutex<HashMap<TokenId, String>>,
    users: Entries<UserId, UserEntry>,
    spaces: Entries<SpaceId, SpaceEntry>,
    /// Whether the last read of the database failed.
    database_down: AtomicBool,
    /// `content.mode = "host"`: a content session that names no address
    /// is good at every address. In the other modes there is no such
    /// session, and one that turns up is good nowhere.
    host_wide_sessions: bool,
    /// How long a read of the database may take before the cache goes on
    /// as it does when the database does not answer.
    fetch_cap: Option<Duration>,
    /// For the tests: how long each read waits before it begins.
    fetch_delay: Mutex<Option<Duration>>,
    /// The tokens whose use is being recorded, one write each at most.
    touching: Arc<Mutex<std::collections::HashSet<TokenId>>>,
    /// The snapshot of the roles. Without one, the seeded roles decide.
    roles: Option<Arc<RoleWatch>>,
}

fn millis(d: Duration) -> Millis {
    Millis::try_from(d.as_millis()).unwrap_or(Millis::MAX)
}

impl<D: AccessSource> AccessCache<D> {
    pub fn new(
        source: D,
        clock: Arc<dyn Clock>,
        ttl: Duration,
        max_stale: Duration,
        capacity: usize,
    ) -> Self {
        let ttl = millis(ttl);
        Self {
            source: Arc::new(source),
            clock,
            ttl,
            // An entry is never trusted for less long without the database
            // than with it.
            max_stale: millis(max_stale).max(ttl),
            session_max: crate::session::SESSION_MAX,
            sessions: Entries::new(capacity),
            tokens: Entries::new(capacity),
            token_hashes: Mutex::new(HashMap::new()),
            users: Entries::new(capacity),
            spaces: Entries::new(capacity),
            database_down: AtomicBool::new(false),
            host_wide_sessions: false,
            fetch_cap: None,
            fetch_delay: Mutex::new(None),
            touching: Arc::default(),
            roles: None,
        }
    }

    /// Gives the cache the watch of the roles it decides by.
    pub fn with_roles(mut self, roles: Arc<RoleWatch>) -> Self {
        self.roles = Some(roles);
        self
    }

    /// The snapshot of the roles to decide by now, or `None` when it is
    /// too old to use (the database has not answered for `access.max_stale`).
    pub fn roles_now(&self) -> Option<Arc<RoleSnapshot>> {
        match &self.roles {
            Some(watch) => watch.current(self.clock.now()),
            None => Some(RoleSnapshot::seeded()),
        }
    }

    /// Says whether the server is in `host` mode, where one content
    /// session is good on the whole content host.
    pub fn with_host_wide_sessions(mut self, host_wide: bool) -> Self {
        self.host_wide_sessions = host_wide;
        self
    }

    /// Sets the longest a sign-in session lasts: `auth.session_max`.
    /// Makes every read of the database wait `delay` first, or no longer
    /// (`None`): a stand-in for a database that answers slowly. For tests.
    #[doc(hidden)]
    pub fn set_fetch_delay_for_tests(&self, delay: Option<Duration>) {
        *self.fetch_delay.lock().unwrap_or_else(|e| e.into_inner()) = delay;
    }

    /// Cuts every read of the database at `cap` (`None`: never): a
    /// database on a volume that does not answer would hold every request.
    pub fn with_fetch_cap(mut self, cap: Option<Duration>) -> Self {
        self.fetch_cap = cap;
        self
    }

    /// A read of the database, cut at the cap if there is one: one that does not
    /// answer in time is as one that failed, so that an entry that was
    /// good a short while ago is served as it is without the database
    /// (`access.max_stale`), and an unknown token is never admitted.
    async fn capped<T>(&self, fetch: impl Future<Output = StoreResult<T>>) -> StoreResult<T> {
        let delay = *self.fetch_delay.lock().unwrap_or_else(|e| e.into_inner());
        let work = async {
            if let Some(delay) = delay {
                tokio::time::sleep(delay).await;
            }
            fetch.await
        };
        let Some(cap) = self.fetch_cap else {
            return work.await;
        };
        match tokio::time::timeout(cap, work).await {
            Ok(done) => done,
            Err(_) => Err(openseat_store::repo::StoreError::Unavailable(
                "the database did not answer in time".to_owned(),
            )),
        }
    }

    pub fn with_session_max(mut self, session_max: Duration) -> Self {
        self.session_max = millis(session_max);
        self
    }

    /// Reads `key` through `entries`: a fresh entry as it is, otherwise
    /// from the database, otherwise an entry that is not too old.
    async fn read<K, V, F>(&self, entries: &Entries<K, V>, key: K, fetch: F) -> Lookup<V>
    where
        K: Eq + Hash + Clone,
        V: Clone,
        F: Future<Output = StoreResult<Option<V>>>,
    {
        let cached = entries.get(&key);
        if let Some((value, fetched_at)) = &cached
            && self.clock.now() - fetched_at < self.ttl
        {
            return Lookup::Found(value.clone());
        }
        self.read_now(entries, key, fetch).await
    }

    /// Reads `key` from the database whatever is cached, and leaves the
    /// answer in `entries` for those who read through them. Only without
    /// the database is an entry that is not too old the answer.
    async fn read_now<K, V, F>(&self, entries: &Entries<K, V>, key: K, fetch: F) -> Lookup<V>
    where
        K: Eq + Hash + Clone,
        V: Clone,
        F: Future<Output = StoreResult<Option<V>>>,
    {
        let now = self.clock.now();
        let cached = entries.get(&key);
        match self.capped(fetch).await {
            Ok(Some(value)) => {
                self.database_down.store(false, Ordering::Relaxed);
                entries.put(key, value.clone(), now);
                Lookup::Found(value)
            }
            Ok(None) => {
                self.database_down.store(false, Ordering::Relaxed);
                entries.remove(&key);
                Lookup::Missing
            }
            Err(_) => {
                self.database_down.store(true, Ordering::Relaxed);
                match cached {
                    Some((value, fetched_at)) if now - fetched_at <= self.max_stale => {
                        Lookup::Found(value)
                    }
                    Some((value, _)) => Lookup::Unavailable(Some(value)),
                    None => Lookup::Unavailable(None),
                }
            }
        }
    }

    async fn fetch_session(&self, hash: &str) -> StoreResult<Option<SessionEntry>> {
        let now = self.clock.now();
        let Some(content) = self.source.content_session_by_hash(hash).await? else {
            return Ok(None);
        };
        let Some(session) = self.source.session(content.session_id).await? else {
            return Ok(None);
        };
        if content.expires_at <= now || session.expires_at <= now {
            return Ok(None);
        }
        // Using a space keeps its sign-in session alive, as using the Hub
        // does. A failed write only means the next read tries again.
        let mut sign_in_ends = session.expires_at;
        if now - session.last_seen_at >= TOUCH_INTERVAL {
            let extended =
                session_expiry(session.created_at, now, self.session_max, session.not_after);
            if self
                .source
                .touch_session(session.id, now, extended)
                .await
                .is_ok()
            {
                sign_in_ends = extended;
            }
        }
        let Ok(id) = content.id.to_string().parse::<ContentSessionId>() else {
            return Ok(None);
        };
        Ok(Some(SessionEntry {
            id,
            session_id: session.id,
            scope: match content.at {
                Some(at) => SessionScope::Address(Place {
                    space_id: at.space_id,
                    address_id: at.address_id,
                }),
                None => SessionScope::Host,
            },
            user_id: session.user_id,
            expires_at: content.expires_at.min(sign_in_ends),
        }))
    }

    async fn fetch_token(&self, hash: &str) -> StoreResult<Option<TokenEntry>> {
        let Some(token) = self.source.token_by_hash(hash).await? else {
            return Ok(None);
        };
        if is_change_token(&token) {
            return Ok(None);
        }
        // An entry this release does not know makes the whole token unusable:
        // guessing what it meant could grant too much.
        let scopes: Option<Vec<ScopeEntry>> = token
            .scopes
            .iter()
            .map(|s| ScopeEntry::parse_stored(s).ok())
            .collect();
        Ok(scopes.map(|scopes| TokenEntry { token, scopes }))
    }

    async fn fetch_user(&self, id: UserId) -> StoreResult<Option<UserEntry>> {
        let Some(user) = self.source.user(id).await? else {
            return Ok(None);
        };
        let groups = self.source.groups_of_user(id).await?;
        let galaxies = held_galaxies(self.source.galaxy_roles_of_user(id).await?);
        Ok(Some(UserEntry {
            user,
            groups,
            galaxies,
        }))
    }

    async fn fetch_space(&self, id: SpaceId) -> StoreResult<Option<SpaceEntry>> {
        let Some(space) = self.source.space(id).await? else {
            return Ok(None);
        };
        let rules = self.source.access_rules(id).await?;
        Ok(Some(SpaceEntry { space, rules }))
    }

    /// The enabled account, or why not.
    async fn enabled_user(&self, id: UserId) -> Lookup<UserEntry> {
        match self.read(&self.users, id, self.fetch_user(id)).await {
            Lookup::Found(entry) if entry.user.disabled => Lookup::Missing,
            other => other,
        }
    }

    fn viewer(entry: UserEntry, credential: Credential, ends_at: Millis) -> Viewer {
        Viewer {
            user_id: entry.user.id,
            name: entry.user.name,
            groups: entry.groups.into_iter().map(|g| g.name).collect(),
            credential,
            ends_at: Some(ends_at),
        }
    }

    /// The viewer of a content session, or `None` if the value is unknown,
    /// expired, or can no longer be vouched for.
    pub async fn session(&self, value: &ContentSessionValue) -> Option<Viewer> {
        if value.expose().len() != 43 {
            return None;
        }
        let hash = openseat_secrets::token_hash(value.expose());
        let fetch = self.fetch_session(&hash);
        let Lookup::Found(entry) = self.read(&self.sessions, hash.clone(), fetch).await else {
            return None;
        };
        if entry.expires_at <= self.clock.now() {
            self.sessions.remove(&hash);
            return None;
        }
        let Lookup::Found(user) = self.enabled_user(entry.user_id).await else {
            return None;
        };
        Some(Self::viewer(
            user,
            Credential::ContentSession {
                id: entry.id,
                scope: entry.scope,
            },
            entry.expires_at,
        ))
    }

    /// The `hub` token with this value, its scopes and its account. Records
    /// the use, at most once a minute.
    pub async fn token_lookup(&self, value: &str) -> TokenLookup {
        self.token_lookup_of(value, TokenForm::Hub).await
    }

    /// The token of `form` with this value. A value that does not have the
    /// shape of `form` is not looked up, and a stored token of another form
    /// is not found: each form is good only where it is taken.
    pub async fn token_lookup_of(&self, value: &str, form: TokenForm) -> TokenLookup {
        self.token_lookup_inner(value, form, false).await
    }

    /// The dashboard's token as a followed stream asks again (DB-25 (1)):
    /// good past its expiry as long as its row is, and its user is enabled.
    pub async fn token_lookup_dashboard_again(&self, value: &str) -> TokenLookup {
        self.token_lookup_inner(value, TokenForm::Dashboard, true)
            .await
    }

    async fn token_lookup_inner(
        &self,
        value: &str,
        form: TokenForm,
        allow_expired: bool,
    ) -> TokenLookup {
        let shaped = match form {
            TokenForm::Hub => value.starts_with(TOKEN_PREFIX) && value.len() <= 128,
            TokenForm::Connect => is_connect_token_shape(value),
            TokenForm::Dashboard => crate::dashboard::is_dashboard_token_shape(value),
        };
        if !shaped {
            return TokenLookup::Unknown;
        }
        let hash = openseat_secrets::token_hash(value);
        let fetch = self.fetch_token(&hash);
        let entry = match self.read(&self.tokens, hash.clone(), fetch).await {
            Lookup::Found(entry) => entry,
            Lookup::Missing => return TokenLookup::Unknown,
            Lookup::Unavailable(_) => return TokenLookup::Unavailable,
        };
        if entry.token.form != form {
            return TokenLookup::Unknown;
        }
        self.remember_token(entry.token.id, &hash);
        let now = self.clock.now();
        if entry.token.expires_at <= now && !allow_expired {
            return TokenLookup::Expired;
        }
        let user = match self.enabled_user(entry.token.user_id).await {
            // An account with a one-time password can do nothing but
            // replace it, with a token as little as with a session.
            Lookup::Found(user) if user.user.must_change_password => return TokenLookup::Unknown,
            Lookup::Found(user) => user,
            Lookup::Missing => return TokenLookup::Unknown,
            Lookup::Unavailable(_) => return TokenLookup::Unavailable,
        };
        let mut token = entry.token;
        if token
            .last_used_at
            .is_none_or(|used| now - used >= TOUCH_INTERVAL)
        {
            // Remember the use first, so that requests arriving together
            // write once. A write that fails is made up for a minute later.
            self.tokens
                .modify(&hash, |e| e.token.last_used_at = Some(now));
            token.last_used_at = Some(now);
            // Recorded on a task of its own, one write for a token at a
            // time: a write that waits on a database that does not answer
            // holds nothing of the request.
            if self
                .touching
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(token.id)
            {
                let (source, touching, id) = (
                    Arc::clone(&self.source),
                    Arc::clone(&self.touching),
                    token.id,
                );
                tokio::spawn(async move {
                    let _ = source.touch_token(id, now).await;
                    touching
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&id);
                });
            }
        }
        TokenLookup::Found(Box::new(FoundToken {
            token,
            scopes: entry.scopes,
            user: user.user,
            groups: user.groups,
            galaxies: user.galaxies,
        }))
    }

    fn remember_token(&self, id: TokenId, hash: &str) {
        let mut hashes = self.token_hashes.lock().unwrap_or_else(|e| e.into_inner());
        if hashes.len() >= self.tokens.capacity * 2 {
            // Keep only the ids of tokens that are still cached.
            let cached = self.tokens.lock();
            hashes.retain(|_, h| cached.contains_key(h));
        }
        hashes.insert(id, hash.to_owned());
    }

    /// The viewer a Hub token belongs to, or `None` if the token is
    /// unknown, expired, or can no longer be vouched for.
    pub async fn token(&self, value: &TokenValue) -> Option<Viewer> {
        match self.token_lookup(value.expose()).await {
            TokenLookup::Found(found) => {
                let (id, ends_at) = (found.token.id, found.token.expires_at);
                let entry = UserEntry {
                    user: found.user,
                    groups: found.groups,
                    galaxies: found.galaxies,
                };
                Some(Self::viewer(entry, Credential::Token { id }, ends_at))
            }
            _ => None,
        }
    }

    /// The scopes of a token the proxy has just looked up.
    fn cached_scopes(&self, id: TokenId) -> Option<Vec<ScopeEntry>> {
        let hash = self
            .token_hashes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&id)
            .cloned()?;
        self.tokens.get(&hash).map(|(entry, _)| entry.scopes)
    }

    /// Whether the visitor may open the space at this address.
    pub async fn may_open(&self, visitor: Visitor<'_>, at: Place) -> AccessDecision {
        let space_id = at.space_id;
        let fetch = self.fetch_space(space_id);
        let entry = match self.read(&self.spaces, space_id, fetch).await {
            Lookup::Found(entry) => entry,
            Lookup::Missing => return AccessDecision::Deny,
            // A public space keeps serving however long the outage lasts.
            Lookup::Unavailable(Some(old)) if old.space.visibility == Visibility::Public => {
                return AccessDecision::Allow;
            }
            Lookup::Unavailable(_) => return AccessDecision::Unavailable,
        };
        if entry.space.visibility == Visibility::Public {
            return AccessDecision::Allow;
        }
        let viewer = match visitor {
            Visitor::Viewer(viewer) => viewer,
            // Without the database nobody can tell a visitor without a
            // session from one whose session is not cached, and nobody
            // could sign in: say so instead of sending them to sign in.
            Visitor::Anonymous if self.database_down.load(Ordering::Relaxed) => {
                return AccessDecision::Unavailable;
            }
            Visitor::Anonymous => return AccessDecision::Deny,
        };
        match viewer.credential {
            Credential::ContentSession { scope, .. } => {
                let good_here = match scope {
                    // Not at another space, and not at another address of
                    // this space.
                    SessionScope::Address(issued_for) => issued_for == at,
                    // Only where the server has one content host.
                    SessionScope::Host => self.host_wide_sessions,
                };
                if !good_here {
                    return AccessDecision::Deny;
                }
            }
            // What a token's entries open is asked below, with the roles.
            Credential::Token { .. } => {}
        }
        let user = match self.enabled_user(viewer.user_id).await {
            Lookup::Found(user) => user,
            Lookup::Missing => return AccessDecision::Deny,
            Lookup::Unavailable(_) => return AccessDecision::Unavailable,
        };
        // A public space is decided above. For the rest, the roles must
        // be young enough to vouch for.
        let Some(roles) = self.roles_now() else {
            return AccessDecision::Unavailable;
        };
        if let Credential::Token { id } = viewer.credential {
            let covered = self.cached_scopes(id).is_some_and(|scopes| {
                ScopeGrant::of_entries(Some(&scopes), roles.as_ref())
                    .covers(Some(&entry.space.name))
                    .contains(Perm::SpaceOpen)
            });
            if !covered {
                return AccessDecision::Deny;
            }
        }
        let subject = Subject::new(
            user.user.id,
            user.user.role,
            user.groups.iter().map(|g| g.id).collect(),
            user.galaxies,
            roles,
        );
        let space = SpaceAccess::of(&entry.space, &entry.rules);
        if access::space_permissions(&subject, &space).contains(Perm::SpaceOpen) {
            AccessDecision::Allow
        } else {
            AccessDecision::Deny
        }
    }

    /// Whether the account exists, is enabled and may open the space: the
    /// question about the user of an instance that runs for one user.
    /// `None` when the database does not answer and nothing young enough
    /// is cached.
    ///
    /// The database is asked each time, and not the cache: the one who
    /// asks does so at an interval, and an entry read just before a change
    /// would otherwise hide the change for up to `ttl` more. What was read
    /// is left in the cache, so that a request of the same user that
    /// comes next is decided on it; a user whose instance was stopped on
    /// this answer does not get another through an older entry.
    pub async fn user_may_open(&self, user: UserId, space_id: SpaceId) -> Option<bool> {
        let fetch = self.fetch_space(space_id);
        let space = self.read_now(&self.spaces, space_id, fetch).await;
        let account = match self
            .read_now(&self.users, user, self.fetch_user(user))
            .await
        {
            Lookup::Found(entry) if entry.user.disabled => Lookup::Missing,
            other => other,
        };
        let entry = match space {
            Lookup::Found(entry) => entry,
            Lookup::Missing => return Some(false),
            Lookup::Unavailable(_) => return None,
        };
        let user = match account {
            Lookup::Found(user) => user,
            Lookup::Missing => return Some(false),
            Lookup::Unavailable(_) => return None,
        };
        let roles = self.roles_now()?;
        let subject = Subject::new(
            user.user.id,
            user.user.role,
            user.groups.iter().map(|g| g.id).collect(),
            user.galaxies,
            roles,
        );
        let space = SpaceAccess::of(&entry.space, &entry.rules);
        Some(access::space_permissions(&subject, &space).contains(Perm::SpaceOpen))
    }

    /// Forgets a space, its rules and the content sessions issued for it.
    /// Call it after the space's access, name or existence changed.
    pub fn invalidate(&self, space: SpaceId) {
        self.spaces.remove(&space);
        self.sessions.retain(|entry| match entry.scope {
            SessionScope::Address(at) => at.space_id != space,
            SessionScope::Host => true,
        });
    }

    /// Forgets an account, its groups, its galaxy roles, its content sessions
    /// and its tokens. Call it after the account, its password, its sessions,
    /// its group memberships or its role in a galaxy changed.
    pub fn invalidate_user(&self, user: UserId) {
        self.users.remove(&user);
        self.sessions.retain(|entry| entry.user_id != user);
        self.tokens.retain(|entry| entry.token.user_id != user);
    }

    /// Forgets the tokens that name a role `roles` does not have. Call it
    /// after the roles were loaded again: a role that another member
    /// deleted revoked those tokens, and they are read again.
    pub(crate) fn forget_tokens_of_gone_roles(&self, roles: &RoleSnapshot) {
        self.tokens.retain(|entry| {
            entry.scopes.iter().all(|scope| match scope.role() {
                None => true,
                Some((RoleKind::Server, key)) => roles.server(key).is_some(),
                Some((RoleKind::Space, key)) => roles.space(key).is_some(),
                Some((RoleKind::Galaxy, _)) => false,
            })
        });
    }

    /// Forgets a token. Call it after the token was revoked.
    pub fn invalidate_token(&self, id: TokenId) {
        self.tokens.retain(|entry| entry.token.id != id);
        self.token_hashes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&id);
    }

    /// Forgets the content sessions made from a sign-in session.
    pub fn invalidate_session(&self, session: SessionId) {
        self.sessions.retain(|entry| entry.session_id != session);
    }

    /// Forgets the accounts, their groups and their galaxy roles. Call it
    /// after a group, or its role in a galaxy, changed: its members' access
    /// may have.
    pub fn invalidate_groups(&self) {
        self.users.clear();
    }

    /// Forgets everything.
    pub fn invalidate_all(&self) {
        self.sessions.clear();
        self.tokens.clear();
        self.users.clear();
        self.spaces.clear();
        self.token_hashes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    pub fn sizes(&self) -> CacheSizes {
        CacheSizes {
            sessions: self.sessions.len(),
            tokens: self.tokens.len(),
            users: self.users.len(),
            spaces: self.spaces.len(),
        }
    }
}

/// The `AccessDecider` of the proxy: the cache for what is asked on every
/// request, and the store for the two steps of the content-session flow.
pub struct Decider<S> {
    auth: Auth<S>,
}

impl<S> Decider<S> {
    pub fn new(auth: Auth<S>) -> Self {
        Self { auth }
    }
}

impl<S: Store + Clone + 'static> AccessDecider for Decider<S> {
    fn session<'a>(&'a self, value: &'a ContentSessionValue) -> PortFuture<'a, Option<Viewer>> {
        Box::pin(self.auth.inner.cache.session(value))
    }

    fn token<'a>(&'a self, value: &'a TokenValue) -> PortFuture<'a, Option<Viewer>> {
        Box::pin(self.auth.inner.cache.token(value))
    }

    fn may_open<'a>(&'a self, visitor: Visitor<'a>, at: Place) -> PortFuture<'a, AccessDecision> {
        Box::pin(self.auth.inner.cache.may_open(visitor, at))
    }

    fn begin_content_session<'a>(
        &'a self,
        at: Place,
        return_path: &'a ReturnPath,
    ) -> PortFuture<'a, ContentSessionStart> {
        Box::pin(async move { self.auth.begin_content_session(at, return_path) })
    }

    fn finish_content_session<'a>(
        &'a self,
        at: Place,
        code: &'a AuthCode,
        state: &'a StateValue,
    ) -> PortFuture<'a, Result<ContentSessionGrant>> {
        Box::pin(self.auth.finish_content_session(at, code, state))
    }

    fn finish_host_session<'a>(
        &'a self,
        code: &'a AuthCode,
        state: &'a StateValue,
    ) -> PortFuture<'a, Result<HostSessionGrant>> {
        Box::pin(self.auth.finish_host_session(code, state))
    }

    fn user_may_open<'a>(
        &'a self,
        user: UserId,
        space_id: SpaceId,
    ) -> PortFuture<'a, Option<bool>> {
        Box::pin(self.auth.inner.cache.user_may_open(user, space_id))
    }

    fn connect_key_known<'a>(&'a self, value: &'a str) -> PortFuture<'a, Option<bool>> {
        Box::pin(async move {
            if !is_connect_token_shape(value) {
                return Some(false);
            }
            let hash = openseat_secrets::token_hash(value);
            self.auth.inner.store.connect_key_known(&hash).await.ok()
        })
    }
}
