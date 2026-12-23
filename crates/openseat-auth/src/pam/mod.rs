//! Sign-in with the accounts of the Hub's own host (stage 3c, §2): the
//! provider of type `pam`. The Hub never checks a host password itself;
//! it asks `openseat-pam`, a small root program, over its socket.
//!
//! Before the program is asked, the Hub answers what it already knows to
//! refuse: a request that did not come over HTTPS, a name the program
//! would refuse, an empty password, a second check of a name or too many
//! of an address while others are being checked, and every attempt its
//! throttles hold back. A password is never logged, never stored, and
//! never part of an error or an event.

pub mod client;
pub mod known;
#[cfg(test)]
mod tests;

use crate::limit::EventCap;
use crate::local::POLICY;
use crate::provider::{External, ExternalIdentity};
use crate::session::SignIn;
use crate::token::{DEFAULT_TOKEN_LIFE, token_detail};
use crate::{Auth, HOUR, MINUTE, SECOND, db};
use client::{Client, Failure, Priority};
use openseat_store::model::{
    AttemptPolicy, Identity, LoginAttempt, LoginReservations, Millis, User,
};
use openseat_store::repo::{Store, StoreError};
use openseat_telemetry::Metrics;
use openseat_types::api::Timestamp;
use openseat_types::api::auth::{TokenRequest, TokenResponse};
use openseat_types::api::tokens::TokenScope;
use openseat_types::config::{ProviderConfig, ProviderKind};
use openseat_types::event::Event;
use openseat_types::id::{SessionId, UserId};
use openseat_types::pam_protocol::{self, Account, limits};
use openseat_types::{Error, ErrorCode, Result};
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr};
use std::sync::{Mutex, OnceLock};

/// The counter of one name across addresses: free failures, then the
/// growing delay of failed sign-ins.
pub const NAME_POLICY: AttemptPolicy = AttemptPolicy {
    free_failures: 10,
    first_delay: SECOND,
    max_delay: 5 * MINUTE,
};
/// The counter of one address across names.
pub const ADDRESS_POLICY: AttemptPolicy = AttemptPolicy {
    free_failures: 20,
    first_delay: SECOND,
    max_delay: 5 * MINUTE,
};
/// Beyond the budget, attempts from browsers not known to the account are
/// admitted through a token bucket for the whole provider: one more every
/// this long...
pub const BUDGET_PACE: Millis = 10 * SECOND;
/// ...and at most this many at once.
pub const BUDGET_BURST: i64 = 5;
/// Failed attempts an hour, for one name, by browsers known to the
/// account and by the password typed again for the `admin` scope. Beyond
/// them the per-name counter applies to those too, until the hour ends.
pub const KNOWN_FREE_FAILURES: i64 = 30;
/// Wrong host passwords typed again for the `admin` scope within one
/// sign-in session; the last of them ends the session.
pub const AGAIN_FAILURES: i64 = 5;
/// Sign-ins from one address (IPv6 by /64) the Hub checks at once. Of one
/// name, it checks one at a time.
pub const IN_FLIGHT_PER_ADDRESS: usize = 4;
/// What a busy answer asks the client to wait.
pub const BUSY_RETRY_SECONDS: i64 = 5;
/// At most this many events of refusals the Hub answers without the
/// program (a name it would refuse, a throttled attempt), per provider and
/// minute; the others are counted in one `sign_in.refused_suppressed`.
pub const REFUSAL_EVENTS_PER_MINUTE: u32 = 10;
/// A count that never delays: the budget and the counts of known askers
/// and of the password typed again, which other rules read.
const COUNT_ONLY: AttemptPolicy = AttemptPolicy {
    free_failures: i64::MAX,
    first_delay: 0,
    max_delay: 0,
};
/// The most distinct names and addresses the budget's event counts.
const MAX_DISTINCT: usize = 100_000;
/// The address of the counters that are not of one address.
const ANY_ADDR: IpAddr = IpAddr::V4(Ipv4Addr::UNSPECIFIED);

/// The provider of type `pam`, if one is configured: its client and the
/// state of its budget.
pub(crate) struct Host {
    pub(crate) id: String,
    pub(crate) client: Client,
    budget: u32,
    hour: Mutex<BudgetHour>,
    /// Admits attempts beyond the budget.
    bucket: Mutex<Bucket>,
    /// The names and addresses whose sign-ins are being checked.
    flight: Mutex<Flight>,
    /// Caps the events of refusals answered without the program.
    events: EventCap,
    metrics: OnceLock<Metrics>,
}

/// How the request that carries a host password reached the Hub, as the
/// hub works it out (S3C-22).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Transport {
    /// Over HTTPS: the listener's TLS, or a trusted proxy that says so.
    Https,
    /// Over plain HTTP straight from this machine: the connection's peer
    /// is a loopback address, the request carries no forwarding header,
    /// and the Hub's host name is a loopback name.
    Local,
    /// Over plain HTTP from anywhere else, or through a proxy.
    Plain,
}

impl Transport {
    fn carries_passwords(self) -> bool {
        self != Transport::Plain
    }
}

/// The token bucket beyond the budget, in milliseconds of
/// [`BUDGET_PACE`]: one attempt takes a whole pace. Kept in memory: after
/// a restart the bucket is full.
#[derive(Default)]
struct Bucket {
    level: Millis,
    at: Option<Millis>,
}

impl Bucket {
    /// Takes one attempt, or says how long until one is there.
    fn take(&mut self, now: Millis) -> std::result::Result<(), Millis> {
        let full = BUDGET_BURST * BUDGET_PACE;
        let level = match self.at {
            None => full,
            Some(at) => (self.level + (now - at).max(0)).min(full),
        };
        self.at = Some(now.max(self.at.unwrap_or(now)));
        if level >= BUDGET_PACE {
            self.level = level - BUDGET_PACE;
            Ok(())
        } else {
            self.level = level;
            Err(BUDGET_PACE - level)
        }
    }
}

/// What is being checked at the program.
#[derive(Default)]
struct Flight {
    /// Names in lower case.
    names: HashSet<String>,
    /// Counted addresses, with how many of their sign-ins.
    addresses: HashMap<IpAddr, usize>,
}

/// A place in [`Flight`], given up when it is dropped: when the answer is
/// in, or the request was abandoned.
struct InFlight<'a> {
    host: &'a Host,
    name: String,
    addr: IpAddr,
}

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        let mut flight = self.host.flight.lock().unwrap_or_else(|e| e.into_inner());
        flight.names.remove(&self.name);
        if let Some(count) = flight.addresses.get_mut(&self.addr) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                flight.addresses.remove(&self.addr);
            }
        }
    }
}

/// What the event of an exceeded budget reports, for the current hour.
/// Kept in memory: after a restart the counts of names and addresses start
/// again; the count of failures is in the database.
#[derive(Default)]
struct BudgetHour {
    hour: Millis,
    names: HashSet<String>,
    addresses: HashSet<IpAddr>,
    reported: bool,
}

impl Host {
    /// The `pam` provider among the configured ones. The configuration
    /// allows at most one.
    pub(crate) fn build<'a>(
        mut providers: impl Iterator<Item = &'a ProviderConfig>,
    ) -> Option<Host> {
        let config = providers.find(|p| p.kind == ProviderKind::Pam)?;
        Some(Host {
            id: config.id.clone(),
            client: Client::new(config.pam_socket()),
            budget: config.failure_budget(),
            hour: Mutex::new(BudgetHour::default()),
            bucket: Mutex::new(Bucket::default()),
            flight: Mutex::new(Flight::default()),
            events: EventCap::default(),
            metrics: OnceLock::new(),
        })
    }

    /// A place for a sign-in of `name` (in lower case) from `addr`, if
    /// neither is busy.
    fn enter(&self, name: &str, addr: IpAddr) -> Option<InFlight<'_>> {
        let mut flight = self.flight.lock().unwrap_or_else(|e| e.into_inner());
        let of_addr = flight.addresses.get(&addr).copied().unwrap_or(0);
        if flight.names.contains(name) || of_addr >= IN_FLIGHT_PER_ADDRESS {
            return None;
        }
        flight.names.insert(name.to_owned());
        *flight.addresses.entry(addr).or_insert(0) += 1;
        Some(InFlight {
            host: self,
            name: name.to_owned(),
            addr,
        })
    }

    /// Takes an attempt from the bucket beyond the budget.
    fn take(&self, now: Millis) -> std::result::Result<(), Millis> {
        self.bucket
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take(now)
    }

    /// Counts a sign-in with a host account in `openseat.sign_in.attempts`,
    /// with the outcomes of the other providers: the form, the password
    /// exchange and the password typed again for the `admin` scope.
    fn record_attempt<T>(&self, result: &Result<T>) {
        if let Some(metrics) = self.metrics.get() {
            let result = result.as_ref().map(|_| ()).map_err(|e| e.code);
            metrics.sign_in_attempt(&self.id, crate::sign_in_outcome(result));
        }
    }

    /// Notes a failure from an unknown browser for the budget's event.
    /// Returns the counts to report when the budget has just been used up
    /// for the first time this hour.
    fn note(&self, now: Millis, name: &str, addr: IpAddr, failures: i64) -> Option<(usize, usize)> {
        let mut hour = self.hour.lock().unwrap_or_else(|e| e.into_inner());
        let this = now / HOUR;
        if hour.hour != this {
            *hour = BudgetHour {
                hour: this,
                ..BudgetHour::default()
            };
        }
        if hour.names.len() < MAX_DISTINCT {
            hour.names.insert(name.to_owned());
        }
        if hour.addresses.len() < MAX_DISTINCT {
            hour.addresses.insert(addr);
        }
        if failures >= i64::from(self.budget) && !hour.reported {
            hour.reported = true;
            return Some((hour.names.len(), hour.addresses.len()));
        }
        None
    }
}

/// What a sign-in with a host account gave the browser.
#[derive(Debug)]
pub struct HostSignIn {
    pub sign_in: SignIn,
    /// The new value of the cookie of a known browser
    /// ([`crate::session::CookieKind::Known`]).
    pub known_cookie: String,
}

/// What becomes of the cookie of a known browser at sign-out.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KnownCookie {
    /// It names none of the account's host identities: left as it is.
    Keep,
    /// It named only the account's: removed.
    Clear,
    /// The other entries, sealed again.
    Set(String),
}

/// Who asks the program, and how the throttles treat them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Asker {
    /// A sign-in from a browser not known to the account.
    Unknown,
    /// A sign-in from a browser known to the account, or a password
    /// exchange that carries a valid token of the account.
    Known,
    /// The password typed again by a signed-in person for the `admin`
    /// scope, in this session.
    Again(Option<SessionId>),
}

impl Asker {
    fn is_known(self) -> bool {
        self != Asker::Unknown
    }
}

/// What a counter in `login_attempts` is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Counter {
    /// A name from one address.
    NameAddress,
    /// An address with any name.
    Address,
    /// A name from any address.
    Name,
    /// The provider's failures in the current hour.
    Budget,
}

/// The subject of a host identity: the uid and the name together
/// (S3C-20). Neither alone: a name can be given to someone else, and two
/// names can share a uid.
pub fn subject_of(account: &Account) -> String {
    format!("{}:{}", account.uid, account.name)
}

/// The name in a host identity's subject.
fn name_in(subject: &str) -> Option<&str> {
    subject.split_once(':').map(|(_, name)| name)
}

fn wrong() -> Error {
    Error::new(
        ErrorCode::AuthInvalidCredentials,
        "The user name or password is wrong.",
    )
}

/// A wait before the next attempt. It does not say which counter holds
/// the attempt back: a guesser learns nothing from it.
fn throttled(wait: Millis) -> Error {
    let seconds = (wait.max(0) + SECOND - 1) / SECOND;
    Error::new(
        ErrorCode::AuthThrottled,
        format!(
            "Too many failed sign-ins with host accounts. Wait {seconds} seconds and try again."
        ),
    )
    .with_detail(json!({ "retry_after_seconds": seconds }))
}

/// A wait beyond the provider's budget.
fn slowed(wait: Millis) -> Error {
    let seconds = (wait.max(0) + SECOND - 1) / SECOND;
    Error::new(
        ErrorCode::AuthThrottled,
        format!(
            "Sign-in with host accounts is being slowed down because of many failed attempts. \
             Wait {seconds} seconds and try again."
        ),
    )
    .with_detail(json!({ "retry_after_seconds": seconds }))
}

fn plain_http() -> Error {
    Error::new(
        ErrorCode::RequestInvalid,
        "Host passwords are accepted over HTTPS only. Use the Hub's https address.",
    )
}

fn busy() -> Error {
    Error::new(
        ErrorCode::AuthBusy,
        "Too many sign-ins with host accounts are being checked at the moment. Wait a few \
         seconds and try again.",
    )
    .with_detail(json!({ "retry_after_seconds": BUSY_RETRY_SECONDS }))
}

/// A second check of a name, or one too many of an address, while others
/// are being checked. Nothing is counted.
fn checking() -> Error {
    Error::new(
        ErrorCode::AuthBusy,
        "A sign-in with this host account, or several from your address, are being checked at \
         the moment. Wait a few seconds and try again.",
    )
    .with_detail(json!({ "retry_after_seconds": BUSY_RETRY_SECONDS }))
}

/// What a visitor and an API caller are told when the program cannot be
/// used. The reason goes to the Hub's log only: it names the socket.
fn unavailable() -> Error {
    Error::new(
        ErrorCode::AuthProviderUnavailable,
        "Sign-in with host accounts is not available at the moment. Try again later. Existing \
         sessions and tokens keep working.",
    )
}

/// The session in which the host password was typed wrong again too
/// often.
fn session_ended() -> Error {
    Error::new(
        ErrorCode::AuthInvalidCredentials,
        format!(
            "The host password was wrong {AGAIN_FAILURES} times. This sign-in session has \
             ended; sign in again."
        ),
    )
}

/// A group name the Hub takes from the program: the program's answer is
/// data from outside the Hub, and a name with a control character is
/// left out (S3C-20).
fn usable_group(name: &str) -> bool {
    !name.is_empty() && !name.chars().any(char::is_control)
}

impl<S: Store + Clone + 'static> Auth<S> {
    /// Gives the metrics of host-account sign-in somewhere to go, the
    /// sign-ins counted in `openseat.sign_in.attempts` among them. The hub
    /// calls it once at start; without it nothing is measured.
    pub fn set_host_metrics(&self, metrics: Metrics) {
        if let Some(host) = &self.inner.pam {
            let _ = host.metrics.set(metrics);
        }
    }

    /// The `pam` provider of this id, and its host state.
    fn host_provider(&self, provider_id: &str) -> Result<(&External, &Host)> {
        let provider = self.provider(provider_id)?;
        match &self.inner.pam {
            Some(host) if host.id == provider_id => Ok((&**provider, host)),
            _ => Err(Error::new(
                ErrorCode::RequestNotFound,
                "This Hub has no provider of host accounts with that id.",
            )),
        }
    }

    /// `POST /auth/signin/<id>`: signs in with a host account. `known` is
    /// the value of the browser's cookie of a known browser, if any;
    /// `transport` how the request reached the Hub, as the hub worked it
    /// out. The answer carries the cookie's new value.
    pub async fn sign_in_with_host_password(
        &self,
        provider_id: &str,
        username: &str,
        password: &str,
        client_addr: IpAddr,
        transport: Transport,
        known: Option<&str>,
    ) -> Result<HostSignIn> {
        let (provider, host) = self.host_provider(provider_id)?;
        let result = async {
            let now = self.now();
            let entries = known
                .map(|value| known::open(&self.inner.sealer, value, now))
                .unwrap_or_default();
            let asker = if self.is_known(provider, username, &entries).await? {
                Asker::Known
            } else {
                Asker::Unknown
            };
            let (user, subject) = self
                .host_sign_in(
                    provider,
                    host,
                    username,
                    password,
                    client_addr,
                    transport,
                    asker,
                )
                .await?;
            // A host account's session ends by `auth.session_max` alone:
            // the program sets no end of its own.
            let sign_in = self.create_session(user, true).await?;
            let mut event = Event::new("sign_in.succeeded", self.now())
                .actor(sign_in.user.id, Some(client_addr));
            event.detail = json!({ "user": sign_in.user.name, "by": provider.id() });
            self.record(event);
            let known_cookie =
                known::renewed(&self.inner.sealer, entries, provider.id(), &subject, now)?;
            Ok(HostSignIn {
                sign_in,
                known_cookie,
            })
        }
        .await;
        host.record_attempt(&result);
        result
    }

    /// `POST /auth/token` with `provider`: a token for a host account, as
    /// [`Auth::exchange_password`] gives one for a local account. The CLI
    /// has no cookie of a known browser: `bearer`, the token the request
    /// came with, stands for it when it is a valid token of an account
    /// linked to the typed name.
    pub async fn exchange_host_password(
        &self,
        request: &TokenRequest,
        client_addr: IpAddr,
        transport: Transport,
        bearer: Option<&str>,
    ) -> Result<TokenResponse> {
        let provider_id = request.provider.as_deref().unwrap_or_default();
        let (provider, host) = self.host_provider(provider_id)?;
        let result = async {
            let asker = if self.token_knows(provider, &request.username, bearer).await {
                Asker::Known
            } else {
                Asker::Unknown
            };
            let (user, _) = self
                .host_sign_in(
                    provider,
                    host,
                    &request.username,
                    &request.password,
                    client_addr,
                    transport,
                    asker,
                )
                .await
                .map_err(|mut e| {
                    if e.code == ErrorCode::AuthThrottled {
                        e.message.push_str(
                            " Signing in through the browser still works: run `openseat login` \
                             without `--password`.",
                        );
                    }
                    e
                })?;
            let mut scopes = vec![TokenScope::Read, TokenScope::DEPLOY, TokenScope::RUN];
            if request.admin {
                // The password was typed just now.
                if !self.user_may_ask_admin(&user).await? {
                    return Err(Error::new(
                        ErrorCode::AuthForbidden,
                        format!(
                            "{} Sign in without `--admin`.",
                            crate::token::ADMIN_SCOPE_REFUSED
                        ),
                    ));
                }
                scopes.push(TokenScope::Admin);
            }
            let label = crate::token::clean_label(&request.label, "openseat login");
            let now = self.now();
            let expires_at = now + DEFAULT_TOKEN_LIFE.min(self.max_token_life());
            let issued = self
                .insert_token(&user, &label, scopes, expires_at, Some(now))
                .await?;
            let event = Event::new("token.created", self.now())
                .actor(user.id, Some(client_addr))
                .detail(token_detail(&issued.token, &user.name));
            self.record(event);
            Ok(TokenResponse {
                id: Some(issued.token.id),
                token: issued.value,
                expires_at: Timestamp::from_millis(expires_at),
            })
        }
        .await;
        host.record_attempt(&result);
        result
    }

    /// The host identity of an account whose way to sign in again is its
    /// host password, and the account name in it: for the `admin` scope of
    /// the device flow (`AdminGrant::HostPassword`).
    pub(crate) async fn host_identity_of(&self, user: &User) -> Result<Option<(Identity, String)>> {
        let Some(host) = &self.inner.pam else {
            return Ok(None);
        };
        let Ok(provider) = self.provider(&host.id) else {
            return Ok(None);
        };
        if provider.fault().is_some() {
            return Ok(None);
        }
        let identities = self
            .inner
            .store
            .list_identities(user.id)
            .await
            .map_err(db)?;
        Ok(identities.into_iter().find_map(|identity| {
            let name = name_in(&identity.subject)?.to_owned();
            (identity.provider == host.id).then_some((identity, name))
        }))
    }

    /// Whether a host password could be checked now, for the account of
    /// `user`, from a request that came by `transport`: the host provider
    /// works and the connection may carry a password. Asks no program and
    /// counts nothing.
    pub(crate) async fn check_host_proof_possible(
        &self,
        user: &User,
        transport: Transport,
    ) -> Result<()> {
        let Some((identity, _)) = self.host_identity_of(user).await? else {
            return Err(Error::new(
                ErrorCode::AuthForbidden,
                "This account has no host account to prove it with.",
            ));
        };
        let (provider, _) = self.host_provider(&identity.provider)?;
        provider.usable()?;
        if !transport.carries_passwords() {
            return Err(plain_http());
        }
        Ok(())
    }

    /// The host password typed again by a signed-in person, for the
    /// `admin` scope: the program must accept it for the name of the
    /// account's linked identity, and answer with that identity's subject.
    /// It takes a reserved place and is not held back by the per-name
    /// counter, as for a known browser, until the name's failures by known
    /// askers pass [`KNOWN_FREE_FAILURES`]. The [`AGAIN_FAILURES`]th wrong
    /// password in `session` ends it.
    pub(crate) async fn check_host_password_again(
        &self,
        user: &User,
        password: &str,
        client_addr: IpAddr,
        transport: Transport,
        session: Option<SessionId>,
    ) -> Result<()> {
        let refused = |why: &str| Error::new(ErrorCode::AuthForbidden, why.to_owned());
        let Some((identity, name)) = self.host_identity_of(user).await? else {
            return Err(refused(
                "This account has no host account to sign in again with.",
            ));
        };
        let (provider, host) = self.host_provider(&identity.provider)?;
        let account = self
            .ask_host(
                provider,
                host,
                &name,
                password,
                client_addr,
                transport,
                Asker::Again(session),
            )
            .await;
        let result = account.and_then(|account| {
            if subject_of(&account) == identity.subject {
                Ok(())
            } else {
                Err(refused(
                    "The host account that answered is not the one linked to your account. \
                     Nothing was granted.",
                ))
            }
        });
        host.record_attempt(&result);
        result
    }

    /// Checks a host password and finds the account it signs in as. Returns
    /// the account and the identity's subject.
    #[allow(clippy::too_many_arguments)]
    async fn host_sign_in(
        &self,
        provider: &External,
        host: &Host,
        typed: &str,
        password: &str,
        client_addr: IpAddr,
        transport: Transport,
        asker: Asker,
    ) -> Result<(User, String)> {
        provider.usable()?;
        let account = self
            .ask_host(
                provider,
                host,
                typed,
                password,
                client_addr,
                transport,
                asker,
            )
            .await?;
        let groups: Vec<String> = account
            .groups
            .iter()
            .map(|g| g.name.clone())
            .filter(|name| usable_group(name))
            .collect();
        let subject = subject_of(&account);
        let identity = ExternalIdentity {
            provider: provider.id().to_owned(),
            subject: subject.clone(),
            display_name: None,
            username: Some(account.name.clone()),
            email: None,
            email_verified: false,
            groups: Some(groups),
            // The person typed the password just now.
            auth_time: Some(crate::accounts::seconds(self.now())),
        };
        self.refuse_mismatch(provider, &account, &subject, client_addr)
            .await?;
        self.check_issuer(provider).await?;
        let user = self.account_of(provider, &identity, client_addr).await?;
        Ok((user, subject))
    }

    /// Whether the browser's cookie names an identity of this provider
    /// with the typed name.
    async fn is_known(
        &self,
        provider: &External,
        typed: &str,
        entries: &[known::Entry],
    ) -> Result<bool> {
        if entries.is_empty() || !pam_protocol::valid_user_name(typed) {
            return Ok(false);
        }
        let linked = self
            .inner
            .store
            .identities_conflicting(provider.id(), "", &format!(":{typed}"))
            .await
            .map_err(db)?;
        Ok(linked
            .iter()
            .any(|identity| known::knows(entries, provider.id(), &identity.subject)))
    }

    /// Whether `token` is a valid token of an account linked under this
    /// provider to the typed name: the CLI's stand-in for the cookie of a
    /// known browser. Any failure means no.
    async fn token_knows(&self, provider: &External, typed: &str, token: Option<&str>) -> bool {
        let Some(token) = token else {
            return false;
        };
        if !pam_protocol::valid_user_name(typed) {
            return false;
        }
        let Ok(principal) = self.authenticate_bearer(token, None).await else {
            return false;
        };
        // The dashboard's token is no command line: it does not stand for
        // a known browser (DB-25 (8)).
        if principal.dashboard.is_some() {
            return false;
        }
        let Ok(identities) = self.inner.store.list_identities(principal.user.id).await else {
            return false;
        };
        identities
            .iter()
            .any(|i| i.provider == provider.id() && name_in(&i.subject) == Some(typed))
    }

    /// The cookie of a known browser after `user` signs out: the entries
    /// of the user's host identities are taken out of it.
    pub async fn known_after_sign_out(&self, user: UserId, value: &str) -> Result<KnownCookie> {
        let Some(host) = &self.inner.pam else {
            return Ok(KnownCookie::Keep);
        };
        let entries = known::open(&self.inner.sealer, value, self.now());
        let identities = self.inner.store.list_identities(user).await.map_err(db)?;
        let subjects: Vec<&str> = identities
            .iter()
            .filter(|i| i.provider == host.id)
            .map(|i| i.subject.as_str())
            .collect();
        let before = entries.len();
        let left = known::without(entries, &host.id, &subjects);
        if left.len() == before {
            return Ok(KnownCookie::Keep);
        }
        if left.is_empty() {
            return Ok(KnownCookie::Clear);
        }
        known::sealed(&self.inner.sealer, &left).map(KnownCookie::Set)
    }

    /// Refuses with `auth.account_mismatch` an account whose uid or name
    /// is linked under this provider in another pairing (S3C-20).
    async fn refuse_mismatch(
        &self,
        provider: &External,
        account: &Account,
        subject: &str,
        client_addr: IpAddr,
    ) -> Result<()> {
        let store = &self.inner.store;
        if store
            .identity_by_subject(provider.id(), subject)
            .await
            .map_err(db)?
            .is_some()
        {
            return Ok(());
        }
        let others = store
            .identities_conflicting(
                provider.id(),
                &format!("{}:", account.uid),
                &format!(":{}", account.name),
            )
            .await
            .map_err(db)?;
        let Some(other) = others.first() else {
            return Ok(());
        };
        let mut event = Event::new("sign_in.account_mismatch", self.now());
        event.source_addr = Some(client_addr);
        event.actor_id = Some(other.user_id);
        event.detail = json!({
            "provider": provider.id(), "subject": subject, "linked": other.subject,
        });
        self.record(event);
        Err(Error::new(
            ErrorCode::AuthAccountMismatch,
            format!(
                "The host account `{}` (uid {}) does not match the host account linked to a Hub \
                 account before: the name or the numeric id was used for another account. An \
                 administrator decides: unlink the old identity, or disable the Hub account.",
                account.name, account.uid
            ),
        ))
    }

    /// The throttles, the queue and the program. Returns the account the
    /// program accepted.
    #[allow(clippy::too_many_arguments)]
    async fn ask_host(
        &self,
        provider: &External,
        host: &Host,
        typed: &str,
        password: &str,
        client_addr: IpAddr,
        transport: Transport,
        asker: Asker,
    ) -> Result<Account> {
        // Before anything is looked at: a host password never crosses the
        // network in clear.
        if !transport.carries_passwords() {
            return Err(plain_http());
        }
        // What the program would refuse is refused here, without a place
        // at the program and without a count.
        if !pam_protocol::valid_user_name(typed)
            || pam_protocol::reserved_user_name(typed)
            || password.is_empty()
            || password.len() > limits::MAX_PASSWORD
        {
            self.host_event("sign_in.failed", provider, typed, client_addr, true)
                .await;
            return Err(wrong());
        }
        let store = &self.inner.store;
        let now = self.now();
        let id = provider.id();
        let lower = typed.to_ascii_lowercase();
        let counted = crate::limit::counted_addr(client_addr);
        // One check of a name at a time, and a few of an address: a second
        // is answered at once and not counted.
        let Some(_flight) = host.enter(&lower, counted) else {
            return Err(checking());
        };
        let hour = now / HOUR;
        let known_key = format!("host-known:{id}:{lower}:{hour}");
        let budget_key = format!("host-budget:{id}:{hour}");
        // A known asker passes the per-name counter until the name's
        // failures by known askers this hour are used up.
        let name_counted = match asker {
            Asker::Unknown => true,
            Asker::Known | Asker::Again(_) => {
                self.failures(&known_key, ANY_ADDR).await? >= KNOWN_FREE_FAILURES
            }
        };
        // Beyond the budget, an unknown asker needs a place in the bucket.
        if asker == Asker::Unknown
            && self.failures(&budget_key, ANY_ADDR).await? >= i64::from(host.budget)
            && let Err(wait) = host.take(now)
        {
            self.host_event("sign_in.throttled", provider, typed, client_addr, true)
                .await;
            return Err(slowed(wait));
        }
        let mut keys = vec![
            (
                Counter::NameAddress,
                format!("host:{id}:{lower}"),
                counted,
                POLICY,
            ),
            (
                Counter::Address,
                format!("host-addr:{id}"),
                counted,
                ADDRESS_POLICY,
            ),
        ];
        if name_counted {
            keys.push((
                Counter::Name,
                format!("host-name:{id}:{lower}"),
                ANY_ADDR,
                NAME_POLICY,
            ));
        }
        if asker == Asker::Unknown {
            keys.push((Counter::Budget, budget_key, ANY_ADDR, COUNT_ONLY));
        }
        let asked: Vec<_> = keys
            .iter()
            .map(|(_, key, addr, policy)| (key.clone(), *addr, *policy))
            .collect();
        let rows = match store
            .reserve_login_attempts(&asked, now)
            .await
            .map_err(db)?
        {
            LoginReservations::Allowed(rows) => rows,
            LoginReservations::Refused(row) => {
                self.host_event("sign_in.throttled", provider, typed, client_addr, true)
                    .await;
                return Err(throttled(row.next_allowed_at - now));
            }
        };
        let row_of = |counter: Counter| {
            keys.iter()
                .zip(&rows)
                .find(|((c, ..), _)| *c == counter)
                .map(|(_, row)| row)
        };
        let priority = match asker {
            Asker::Known | Asker::Again(_) => Priority::Known,
            Asker::Unknown => Priority::Ordinary,
        };
        let (answer, waited) = host
            .client
            .authenticate(typed, password, client_addr, priority)
            .await;
        if let Some(metrics) = host.metrics.get() {
            metrics.pam_wait(waited);
        }
        match answer {
            Ok(account) => {
                // The program may accept a name for an account of another
                // name (an alias): that account's own counters of a name
                // hold it back too.
                let account_lower = account.name.to_ascii_lowercase();
                if account_lower != lower
                    && let Some(wait) = self
                        .name_delay(id, &account_lower, counted, name_counted, now)
                        .await?
                {
                    self.host_event("sign_in.throttled", provider, typed, client_addr, true)
                        .await;
                    return Err(throttled(wait));
                }
                // A success clears the counts of the name. Of the address
                // and the budget it gives back its own attempt and no more:
                // one valid account must not reset them between guesses.
                let names = if account_lower == lower {
                    vec![&lower]
                } else {
                    vec![&lower, &account_lower]
                };
                for name in names {
                    store
                        .delete_login_attempt(&format!("host:{id}:{name}"), counted)
                        .await
                        .map_err(db)?;
                    store
                        .delete_login_attempt(&format!("host-name:{id}:{name}"), ANY_ADDR)
                        .await
                        .map_err(db)?;
                }
                for counter in [Counter::Address, Counter::Budget] {
                    if let Some(row) = row_of(counter) {
                        self.give_back(row, now).await?;
                    }
                }
                Ok(account)
            }
            Err(Failure::Refused) => {
                self.host_event("sign_in.failed", provider, typed, client_addr, false)
                    .await;
                // The budget counts failures: its event names the names
                // and addresses that failed.
                if let Some(budget) = row_of(Counter::Budget)
                    && let Some((names, addresses)) =
                        host.note(now, &lower, counted, budget.failures)
                {
                    let mut event = Event::new("sign_in.failure_budget_exceeded", now);
                    event.detail = json!({
                        "provider": id, "count": budget.failures, "names": names,
                        "addresses": addresses,
                    });
                    self.record(event);
                    if let Some(metrics) = host.metrics.get() {
                        metrics.budget_exceeded(id);
                    }
                }
                if asker.is_known() {
                    store
                        .reserve_login_attempt(&known_key, ANY_ADDR, now, COUNT_ONLY)
                        .await
                        .map_err(db)?;
                }
                if let Asker::Again(Some(session)) = asker {
                    let again = store
                        .reserve_login_attempt(
                            &format!("host-again:{session}"),
                            ANY_ADDR,
                            now,
                            COUNT_ONLY,
                        )
                        .await
                        .map_err(db)?;
                    if let openseat_store::model::LoginReservation::Allowed(row) = again
                        && row.failures >= AGAIN_FAILURES
                    {
                        self.sign_out(session).await?;
                        return Err(session_ended());
                    }
                }
                // A failure that started a counter's delay is answered as
                // throttled, with the wait: the delay starts once a count
                // reaches its free failures (`AttemptPolicy::delay_after`).
                let delayed = rows
                    .iter()
                    .zip(&asked)
                    .filter(|(row, (_, _, policy))| row.failures >= policy.free_failures)
                    .map(|(row, _)| row.next_allowed_at)
                    .max();
                match delayed {
                    Some(until) if until > now => Err(throttled(until - now)),
                    _ => Err(wrong()),
                }
            }
            Err(failure) => {
                // Not a guess: what was counted is given back.
                for row in &rows {
                    self.give_back(row, now).await?;
                }
                let why = match failure {
                    Failure::Busy => return Err(busy()),
                    Failure::Refused => return Err(wrong()),
                    Failure::Versions { oldest, newest } => client::versions_differ(oldest, newest),
                    Failure::Unavailable(why) => format!("openseat-pam did not answer: {why}"),
                };
                // The reason names the socket: it is for the operator.
                tracing::warn!(
                    provider = id,
                    "a sign-in with a host account could not be checked: {why}"
                );
                Err(unavailable())
            }
        }
    }

    /// The failures counted under a key, 0 when there is no row.
    async fn failures(&self, key: &str, addr: IpAddr) -> Result<i64> {
        Ok(self
            .inner
            .store
            .login_attempt(key, addr)
            .await
            .map_err(db)?
            .map_or(0, |row| row.failures))
    }

    /// The wait of a delay that runs on the counters of a name, if one
    /// does: the name from this address, and from any address when that
    /// counter applies.
    async fn name_delay(
        &self,
        id: &str,
        name: &str,
        counted: IpAddr,
        name_counted: bool,
        now: Millis,
    ) -> Result<Option<Millis>> {
        let mut keys = vec![(format!("host:{id}:{name}"), counted, POLICY)];
        if name_counted {
            keys.push((format!("host-name:{id}:{name}"), ANY_ADDR, NAME_POLICY));
        }
        let mut wait = None;
        for (key, addr, policy) in keys {
            if let Some(row) = self
                .inner
                .store
                .login_attempt(&key, addr)
                .await
                .map_err(db)?
                && row.failures >= policy.free_failures
                && now < row.next_allowed_at
            {
                wait = wait.max(Some(row.next_allowed_at - now));
            }
        }
        Ok(wait)
    }

    /// Takes this request's own attempt off a count, and the delay it
    /// started. If another attempt changed the row meanwhile, the count
    /// is read again and one is taken off it, and the other attempt's
    /// delay stays.
    async fn give_back(&self, row: &LoginAttempt, now: Millis) -> Result<()> {
        let store = &self.inner.store;
        let mut back = LoginAttempt {
            failures: row.failures.saturating_sub(1),
            next_allowed_at: row.next_allowed_at.min(now.max(row.updated_at)),
            updated_at: now,
            ..row.clone()
        };
        for _ in 0..3 {
            match store.put_login_attempt(&back).await {
                Ok(_) => return Ok(()),
                Err(StoreError::Conflict) => {}
                Err(other) => return Err(db(other)),
            }
            let Some(current) = store
                .login_attempt(&row.user_name, row.client_addr)
                .await
                .map_err(db)?
            else {
                return Ok(());
            };
            back = LoginAttempt {
                failures: current.failures.saturating_sub(1).max(0),
                updated_at: now,
                ..current
            };
        }
        // Still changing: it stays counted, which errs on the side of the
        // delay.
        Ok(())
    }

    /// Records the counts of refusal events held back in windows that
    /// have passed. Part of [`Auth::sweep`].
    pub(crate) fn record_passed_host_refusal_counts(&self) {
        let Some(host) = &self.inner.pam else {
            return;
        };
        let now = self.now();
        for (provider, count) in host.events.passed(now, MINUTE) {
            self.record_suppressed(&provider, count, now);
        }
    }

    fn record_suppressed(&self, provider: &str, count: u64, now: Millis) {
        self.record(
            Event::new("sign_in.refused_suppressed", now)
                .detail(json!({ "provider": provider, "count": count })),
        );
    }

    /// `sign_in.failed` or `sign_in.throttled`. The typed name is recorded
    /// only when it is the name of a linked identity, and then as the
    /// account's name: what was typed into the name field may be a
    /// password. The same look-ups are made for every name, so that the
    /// time of a refusal does not tell a linked name. A `capped` event, of
    /// a refusal the Hub answers without the program, is one of at most
    /// [`REFUSAL_EVENTS_PER_MINUTE`] of the provider a minute.
    async fn host_event(
        &self,
        kind: &str,
        provider: &External,
        typed: &str,
        addr: IpAddr,
        capped: bool,
    ) {
        let store = &self.inner.store;
        let valid = pam_protocol::valid_user_name(typed);
        let linked = store
            .identities_conflicting(provider.id(), "", &format!(":{typed}"))
            .await
            .ok()
            .and_then(|linked| linked.into_iter().next());
        let user_id = linked.as_ref().map_or_else(UserId::new, |i| i.user_id);
        let user = store.user(user_id).await.ok().flatten();
        let now = self.now();
        if capped {
            let host = self.inner.pam.as_ref();
            let allowed = host.map(|host| {
                host.events
                    .note(provider.id(), now, MINUTE, REFUSAL_EVENTS_PER_MINUTE)
            });
            if let Some(count) = allowed.and_then(|a| a.held_back) {
                self.record_suppressed(provider.id(), count, now);
            }
            if allowed.is_some_and(|a| !a.record) {
                return;
            }
        }
        let mut event = Event::new(kind, now);
        event.source_addr = Some(addr);
        let mut detail = json!({ "by": provider.id() });
        if valid
            && linked.is_some()
            && let Some(user) = user
        {
            event.actor_id = Some(user.id);
            detail["user"] = json!(user.name);
        }
        event.detail = detail;
        self.record(event);
    }
}

/// Asks the program at `socket` for its versions, as `openseat-hub check`
/// does, and says what was found.
pub async fn probe(socket: &std::path::Path) -> std::result::Result<String, String> {
    let client = Client::with_times(
        socket,
        client::QUEUE_WAIT,
        std::time::Duration::from_secs(10),
    );
    match client.version().await {
        Ok((oldest, newest)) if (oldest..=newest).contains(&pam_protocol::VERSION) => Ok(format!(
            "openseat-pam answered on {} and speaks this Hub's version {}",
            socket.display(),
            pam_protocol::VERSION
        )),
        Ok((oldest, newest)) => Err(client::versions_differ(oldest, newest)),
        Err(Failure::Unavailable(why)) => Err(format!("openseat-pam did not answer: {why}")),
        Err(_) => Err("openseat-pam did not answer".to_owned()),
    }
}
