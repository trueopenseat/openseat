//! Sign-in with the accounts of the Hub's own host (stage 3c, §2): the
//! provider of type `pam`. The Hub never checks a host password itself;
//! it asks `openseat-pam`, a small root program, over its socket.
//!
//! Before the program is asked, the Hub answers what it already knows to
//! refuse: a request that did not come over HTTPS, a name the program
//! would refuse, an empty password, and every attempt its throttles hold
//! back. A password is never logged, never stored, and never part of an
//! error or an event.

pub mod client;
pub mod known;
#[cfg(test)]
mod tests;

use crate::local::POLICY;
use crate::provider::{External, ExternalIdentity};
use crate::session::SignIn;
use crate::token::{DEFAULT_TOKEN_LIFE, token_detail};
use crate::{Auth, HOUR, MINUTE, SECOND, db};
use client::{Client, Failure, Priority};
use openseat_store::model::{
    AttemptPolicy, Identity, LoginAttempt, LoginReservations, Millis, ServerRole, User,
};
use openseat_store::repo::{Store, StoreError};
use openseat_telemetry::Metrics;
use openseat_types::api::Timestamp;
use openseat_types::api::auth::{TokenRequest, TokenResponse};
use openseat_types::api::tokens::TokenScope;
use openseat_types::config::{ProviderConfig, ProviderKind};
use openseat_types::event::Event;
use openseat_types::pam_protocol::{self, Account, limits};
use openseat_types::{Error, ErrorCode, Result};
use serde_json::json;
use std::collections::HashSet;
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
/// Beyond the budget, one attempt every this long for the whole provider.
pub const BUDGET_PACE: Millis = 10 * SECOND;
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
    metrics: OnceLock<Metrics>,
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
            metrics: OnceLock::new(),
        })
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

    fn budget_policy(&self) -> AttemptPolicy {
        AttemptPolicy {
            free_failures: i64::from(self.budget),
            first_delay: BUDGET_PACE,
            max_delay: BUDGET_PACE,
        }
    }

    /// Notes an attempt from an unknown browser for the budget's event.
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

/// Who asks the program, and how the throttles treat them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Asker {
    /// A sign-in from a browser not known to the account.
    Unknown,
    /// A sign-in from a browser known to the account, or the password
    /// typed again by a signed-in person for the `admin` scope.
    Known,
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

fn plain_http() -> Error {
    Error::new(
        ErrorCode::RequestInvalid,
        "Host passwords are accepted over HTTPS only. Use the Hub's https address.",
    )
}

fn busy() -> Error {
    Error::new(
        ErrorCode::AuthThrottled,
        "Too many sign-ins with host accounts are being checked at the moment. Wait a few \
         seconds and try again.",
    )
    .with_detail(json!({ "retry_after_seconds": 5 }))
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
    /// `https` whether the request came over HTTPS, as the hub worked it
    /// out. The answer carries the cookie's new value.
    #[allow(clippy::too_many_arguments)]
    pub async fn sign_in_with_host_password(
        &self,
        provider_id: &str,
        username: &str,
        password: &str,
        client_addr: IpAddr,
        https: bool,
        known: Option<&str>,
    ) -> Result<HostSignIn> {
        let (provider, host) = self.host_provider(provider_id)?;
        let result = async {
            let now = self.now();
            let entries = known
                .map(|value| known::open(&self.inner.sealer, value, now))
                .unwrap_or_default();
            let (user, subject) = self
                .host_sign_in(
                    provider,
                    host,
                    username,
                    password,
                    client_addr,
                    https,
                    &entries,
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
    /// has no cookie of a known browser.
    pub async fn exchange_host_password(
        &self,
        request: &TokenRequest,
        client_addr: IpAddr,
        https: bool,
    ) -> Result<TokenResponse> {
        let provider_id = request.provider.as_deref().unwrap_or_default();
        let (provider, host) = self.host_provider(provider_id)?;
        let result = async {
            let (user, _) = self
                .host_sign_in(
                    provider,
                    host,
                    &request.username,
                    &request.password,
                    client_addr,
                    https,
                    &[],
                )
                .await?;
            let mut scopes = vec![TokenScope::Read, TokenScope::DEPLOY, TokenScope::RUN];
            if request.admin {
                // The password was typed just now.
                if user.role != ServerRole::Admin {
                    return Err(Error::new(
                        ErrorCode::AuthForbidden,
                        "Only a user with the `admin` role may ask for the `admin` scope. Sign in \
                         without `--admin`.",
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

    /// The host password typed again by a signed-in person, for the
    /// `admin` scope: the program must accept it for the name of the
    /// account's linked identity, and answer with that identity's subject.
    /// It takes a reserved place and is not held back by the per-name
    /// counter, as for a known browser.
    pub(crate) async fn check_host_password_again(
        &self,
        user: &User,
        password: &str,
        client_addr: IpAddr,
    ) -> Result<()> {
        let refused = |why: &str| Error::new(ErrorCode::AuthForbidden, why.to_owned());
        let Some((identity, name)) = self.host_identity_of(user).await? else {
            return Err(refused(
                "This account has no host account to sign in again with.",
            ));
        };
        let (provider, host) = self.host_provider(&identity.provider)?;
        // The page is reached only with a session cookie, which is set
        // over HTTPS, or on a Hub that serves this machine alone.
        let account = self
            .ask_host(
                provider,
                host,
                &name,
                password,
                client_addr,
                true,
                Asker::Known,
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
        https: bool,
        entries: &[known::Entry],
    ) -> Result<(User, String)> {
        provider.usable()?;
        let asker = if self.is_known(provider, typed, entries).await? {
            Asker::Known
        } else {
            Asker::Unknown
        };
        let account = self
            .ask_host(provider, host, typed, password, client_addr, https, asker)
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
        https: bool,
        asker: Asker,
    ) -> Result<Account> {
        // Before anything is looked at: a host password never crosses the
        // network in clear.
        if !https && !client_addr.is_loopback() {
            return Err(plain_http());
        }
        // What the program would refuse is refused here, without a place
        // at the program and without a count.
        if !pam_protocol::valid_user_name(typed)
            || pam_protocol::reserved_user_name(typed)
            || password.is_empty()
            || password.len() > limits::MAX_PASSWORD
        {
            self.host_event("sign_in.failed", provider, typed, client_addr)
                .await;
            return Err(wrong());
        }
        let store = &self.inner.store;
        let now = self.now();
        let id = provider.id();
        let lower = typed.to_ascii_lowercase();
        let counted = crate::limit::counted_addr(client_addr);
        let mut keys = vec![
            (format!("host:{id}:{lower}"), counted, POLICY),
            (format!("host-addr:{id}"), counted, ADDRESS_POLICY),
        ];
        if asker == Asker::Unknown {
            keys.push((format!("host-name:{id}:{lower}"), ANY_ADDR, NAME_POLICY));
            keys.push((
                format!("host-budget:{id}:{}", now / HOUR),
                ANY_ADDR,
                host.budget_policy(),
            ));
        }
        let rows = match store.reserve_login_attempts(&keys, now).await.map_err(db)? {
            LoginReservations::Allowed(rows) => rows,
            LoginReservations::Refused(row) => {
                self.host_event("sign_in.throttled", provider, typed, client_addr)
                    .await;
                return Err(throttled(row.next_allowed_at - now));
            }
        };
        if asker == Asker::Unknown
            && let Some(budget) = rows.get(3)
            && let Some((names, addresses)) = host.note(now, &lower, counted, budget.failures)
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
        let priority = match asker {
            Asker::Known => Priority::Known,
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
                // A success clears the counts of the name, never those of
                // the address or the budget: one valid account must not
                // reset them between guesses.
                store
                    .delete_login_attempt(&keys[0].0, counted)
                    .await
                    .map_err(db)?;
                store
                    .delete_login_attempt(&format!("host-name:{id}:{lower}"), ANY_ADDR)
                    .await
                    .map_err(db)?;
                Ok(account)
            }
            Err(Failure::Refused) => {
                self.host_event("sign_in.failed", provider, typed, client_addr)
                    .await;
                // A failure beyond a counter's free ones is answered as
                // throttled, with the wait it started.
                let delayed = rows
                    .iter()
                    .zip(&keys)
                    .filter(|(row, (_, _, policy))| row.failures > policy.free_failures)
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
                match failure {
                    Failure::Busy => Err(busy()),
                    Failure::Versions { oldest, newest } => {
                        Err(provider.unavailable(client::versions_differ(oldest, newest)))
                    }
                    Failure::Unavailable(why) => {
                        Err(provider.unavailable(format!("openseat-pam did not answer: {why}")))
                    }
                    Failure::Refused => Err(wrong()),
                }
            }
        }
    }

    /// Takes one attempt off a count. If another attempt changed the row
    /// meanwhile, it stays counted: that errs on the side of the delay.
    async fn give_back(&self, row: &LoginAttempt, now: Millis) -> Result<()> {
        let back = LoginAttempt {
            failures: row.failures.saturating_sub(1),
            next_allowed_at: row.next_allowed_at.min(now.max(row.updated_at)),
            updated_at: now,
            ..row.clone()
        };
        match self.inner.store.put_login_attempt(&back).await {
            Ok(_) | Err(StoreError::Conflict) => Ok(()),
            Err(other) => Err(db(other)),
        }
    }

    /// `sign_in.failed` or `sign_in.throttled`. The typed name is recorded
    /// only when it is the name of a linked identity, and then as the
    /// account's name: what was typed into the name field may be a
    /// password.
    async fn host_event(&self, kind: &str, provider: &External, typed: &str, addr: IpAddr) {
        let mut event = Event::new(kind, self.now());
        event.source_addr = Some(addr);
        let mut detail = json!({ "by": provider.id() });
        if pam_protocol::valid_user_name(typed)
            && let Ok(linked) = self
                .inner
                .store
                .identities_conflicting(provider.id(), "", &format!(":{typed}"))
                .await
            && let Some(identity) = linked.first()
            && let Ok(Some(user)) = self.inner.store.user(identity.user_id).await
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
