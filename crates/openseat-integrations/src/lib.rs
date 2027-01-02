//! Integrations with external services (stage 2b): the templates, the
//! Hub's calls to the services, users' connections and their tokens, and
//! fetching a space's Git source.
//!
//! No token or client secret leaves this crate except as a
//! [`Sensitive`], whose `Debug` shows nothing, and none is put in a
//! message, a log line or an error.

pub mod archive;
pub mod discovery;
pub mod http;
pub mod oauth;
pub mod template;

use http::{DownloadError, Outbound, OutboundConfig};
use oauth::{Account, Granted, TokenError};
use openseat_secrets::{Sealer, row_binding};
use openseat_store::model::{Connection, Integration, Millis, SealedTokens};
use openseat_store::repo::{IntegrationRepo, UserRepo};
use openseat_types::api::integrations::{ConnectionState, IntegrationKind, Sensitive, Template};
use openseat_types::event::{Event, EventSink};
use openseat_types::id::{ConnectionId, IntegrationId, UserId};
use openseat_types::ports::PollError;
use openseat_types::{Error, ErrorCode, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use template::{Places, Service};

/// How long a connection flow, and a pending connection, lasts.
pub const FLOW_LIFE: Millis = 10 * 60 * 1000;
/// How many pending connections a user may have.
pub const MAX_PENDING: usize = 3;
/// A token that ends within this is refreshed before it is handed out.
pub const REFRESH_MARGIN: Millis = 60 * 1000;
/// The external account's name is cut to this on pages.
pub const SHOWN_NAME_LEN: usize = 200;

/// What the integrations need from the Hub's configuration.
#[derive(Clone, Debug)]
pub struct Settings {
    pub places: Places,
    pub outbound: OutboundConfig,
    /// The Hub's own origin, for redirect addresses.
    pub hub_origin: String,
    /// `limits.source_download`.
    pub source_download: u64,
    /// `limits.source_download_time`.
    pub source_download_time: std::time::Duration,
}

/// The state of a connection flow, kept in the browser in a sealed
/// cookie.
#[derive(Clone, Serialize, Deserialize)]
pub struct Flow {
    pub integration: String,
    pub state: String,
    pub verifier: String,
    /// The sign-in session that started it.
    pub session: String,
    pub started: Millis,
    /// A page of the Hub to return to once the connection is confirmed
    /// or declined: the connect page of a space (stage 2b §5). Checked
    /// again when it is used.
    #[serde(default)]
    pub next: Option<String>,
}

impl std::fmt::Debug for Flow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Flow")
            .field("integration", &self.integration)
            .finish_non_exhaustive()
    }
}

/// Tokens waiting for the user to confirm, in memory only.
struct Pending {
    user: UserId,
    session: String,
    integration: IntegrationId,
    account: Account,
    granted: Granted,
    scopes: Vec<String>,
    created: Millis,
}

/// What the confirmation page shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingView {
    pub integration: String,
    pub display_name: String,
    /// The external account's name, cut to [`SHOWN_NAME_LEN`].
    pub account_name: String,
    /// The account of the connection this one replaces, if another.
    pub replaces: Option<String>,
    pub scopes: Vec<String>,
}

/// Why no token could be handed out for a connection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TokenProblem {
    /// The user has no connection, or must connect again.
    Reconnect(ConnectionState),
    /// The service could not be reached and the stored token has ended.
    Unavailable(String),
}

/// A work directory for one fetch, under the Hub's data directory.
///
/// It is removed when the last holder lets go: the request that made it
/// and, while it runs, the blocking repack. Dropping the request's
/// handle, also when the request is cancelled because its client went
/// away, tells the repack to stop at its next entry, so nothing is
/// written after the directory is gone.
pub struct WorkDir {
    inner: Arc<WorkInner>,
}

struct WorkInner {
    path: PathBuf,
    cancelled: AtomicBool,
}

impl Drop for WorkInner {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

impl Drop for WorkDir {
    fn drop(&mut self) {
        self.inner.cancelled.store(true, Ordering::Relaxed);
    }
}

impl WorkDir {
    /// The prefix of every work directory's name, by which the Hub finds
    /// those left over by a stop and removes them at start.
    pub const PREFIX: &'static str = "source-";

    /// Makes `<parent>/source-<unique>`.
    pub fn create(parent: &Path) -> std::io::Result<WorkDir> {
        let path = parent.join(format!(
            "{}{}",
            Self::PREFIX,
            openseat_types::id::BundleId::new()
        ));
        std::fs::create_dir_all(&path)?;
        Ok(WorkDir {
            inner: Arc::new(WorkInner {
                path,
                cancelled: AtomicBool::new(false),
            }),
        })
    }

    pub fn path(&self) -> &Path {
        &self.inner.path
    }

    /// Removes the work directories under `parent` that a Hub stopped
    /// while fetching left behind. Returns how many.
    pub fn sweep(parent: &Path) -> usize {
        let Ok(entries) = std::fs::read_dir(parent) else {
            return 0;
        };
        let mut removed = 0;
        for entry in entries.flatten() {
            let name = entry.file_name();
            let is_work = name.to_str().is_some_and(|n| n.starts_with(Self::PREFIX));
            let is_dir = entry.file_type().is_ok_and(|t| t.is_dir());
            if is_work && is_dir && std::fs::remove_dir_all(entry.path()).is_ok() {
                removed += 1;
            }
        }
        removed
    }
}

/// What a fetch of a source gave: the commit and a bundle archive.
#[derive(Debug)]
pub struct Fetched {
    pub commit: String,
    /// A gzip tar archive in `work`, for the bundle intake.
    pub archive: PathBuf,
}

/// Integrations, connections and their tokens.
pub struct Integrations<S> {
    store: S,
    sealer: Sealer,
    out: Outbound,
    settings: Settings,
    locks: Mutex<HashMap<ConnectionId, Arc<tokio::sync::Mutex<()>>>>,
    pending: Mutex<HashMap<String, Pending>>,
    /// Callbacks of each user whose code is being exchanged: they count
    /// towards [`MAX_PENDING`] before their tokens are held.
    exchanging: Mutex<HashMap<UserId, usize>>,
    service_tokens: Mutex<HashMap<IntegrationId, (Sensitive, Millis)>>,
    events: Option<Arc<dyn EventSink>>,
}

/// A place among a user's pending connections, held while the code is
/// exchanged; given back when dropped.
struct Slot<'a> {
    exchanging: &'a Mutex<HashMap<UserId, usize>>,
    user: UserId,
}

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        let mut exchanging = self.exchanging.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(n) = exchanging.get_mut(&self.user) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                exchanging.remove(&self.user);
            }
        }
    }
}

/// Why the Hub asked a service to revoke a token, for the event that
/// records a revocation that did not happen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RevokeReason {
    /// The user declined the connection.
    Declined,
    /// The pending connection waited more than ten minutes.
    Expired,
    /// A connection flow failed after the tokens were obtained.
    FlowFailed,
    /// The connection was replaced by a new one.
    Replaced,
    /// The connection was removed.
    Disconnected,
    /// The integration was removed.
    IntegrationRemoved,
    /// The user was deleted.
    UserDeleted,
    /// A refresh finished after the connection changed.
    RefreshDiscarded,
}

impl RevokeReason {
    pub fn as_str(self) -> &'static str {
        match self {
            RevokeReason::Declined => "declined",
            RevokeReason::Expired => "expired",
            RevokeReason::FlowFailed => "flow_failed",
            RevokeReason::Replaced => "replaced",
            RevokeReason::Disconnected => "disconnected",
            RevokeReason::IntegrationRemoved => "integration_removed",
            RevokeReason::UserDeleted => "user_deleted",
            RevokeReason::RefreshDiscarded => "refresh_discarded",
        }
    }
}

const FLOW_PURPOSE: &[u8] = b"openseat integration connect flow";
const CLIENT_SECRET: (&str, &str) = ("integrations", "client_secret");
const ACCESS: (&str, &str) = ("connections", "access_token");
const REFRESH: (&str, &str) = ("connections", "refresh_token");

fn binding(which: (&str, &str), id: &str) -> Vec<u8> {
    row_binding(which.0, id, which.1)
}

fn sealing(e: openseat_secrets::Error) -> Error {
    Error::new(
        ErrorCode::StorageDatabaseUnavailable,
        format!("a stored value cannot be used: {e}"),
    )
}

fn invalid(message: impl Into<String>) -> Error {
    Error::new(ErrorCode::RequestInvalid, message)
}

fn cut(text: &str, len: usize) -> String {
    text.chars().take(len).collect()
}

impl<S: IntegrationRepo + UserRepo + Clone + Send + Sync + 'static> Integrations<S> {
    pub fn new(store: S, sealer: Sealer, settings: Settings) -> std::result::Result<Self, String> {
        Ok(Integrations {
            out: Outbound::new(&settings.outbound)?,
            store,
            sealer,
            settings,
            locks: Mutex::new(HashMap::new()),
            pending: Mutex::new(HashMap::new()),
            exchanging: Mutex::new(HashMap::new()),
            service_tokens: Mutex::new(HashMap::new()),
            events: None,
        })
    }

    /// Where the events of revocations that did not happen go.
    #[must_use]
    pub fn with_events(mut self, events: Arc<dyn EventSink>) -> Self {
        self.events = Some(events);
        self
    }

    pub fn outbound(&self) -> &Outbound {
        &self.out
    }

    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    /// How an integration's service is reached.
    pub fn service(&self, integration: &Integration) -> Result<Service> {
        Service::of(integration, &self.settings.places)
            .map_err(|why| Error::new(ErrorCode::IntegrationInvalid, why))
    }

    /// The address to register at the service.
    pub fn redirect_uri(&self, integration: &str) -> String {
        openseat_types::api::integrations::redirect_uri(&self.settings.hub_origin, integration)
    }

    /// Seals a client secret into the integration's row.
    pub fn seal_client_secret(
        &self,
        integration: &mut Integration,
        secret: &Sensitive,
    ) -> Result<()> {
        let (key_id, ciphertext) = self
            .sealer
            .seal(
                secret.expose().as_bytes(),
                &binding(CLIENT_SECRET, &integration.id.to_string()),
            )
            .map_err(sealing)?;
        integration.client_secret_key_id = key_id;
        integration.client_secret_ciphertext = ciphertext;
        Ok(())
    }

    pub fn client_secret(&self, integration: &Integration) -> Result<Sensitive> {
        let plain = self
            .sealer
            .open(
                &integration.client_secret_key_id,
                &integration.client_secret_ciphertext,
                &binding(CLIENT_SECRET, &integration.id.to_string()),
            )
            .map_err(sealing)?;
        Ok(Sensitive::new(String::from_utf8_lossy(&plain).into_owned()))
    }

    fn seal_tokens(
        &self,
        id: ConnectionId,
        granted: &Granted,
        now: Millis,
    ) -> Result<SealedTokens> {
        let id = id.to_string();
        let (key_id, access) = self
            .sealer
            .seal(granted.access.expose().as_bytes(), &binding(ACCESS, &id))
            .map_err(sealing)?;
        let refresh = match &granted.refresh {
            Some(r) => {
                let (refresh_key, sealed) = self
                    .sealer
                    .seal(r.expose().as_bytes(), &binding(REFRESH, &id))
                    .map_err(sealing)?;
                // Both are sealed with the newest key.
                debug_assert_eq!(refresh_key, key_id);
                Some(sealed)
            }
            None => None,
        };
        Ok(SealedTokens {
            key_id,
            access_ciphertext: access,
            refresh_ciphertext: refresh,
            access_expires_at: granted
                .expires_in
                .map(|s| now.saturating_add(s.saturating_mul(1000))),
        })
    }

    fn open_token(&self, connection: &Connection, refresh: bool) -> Result<Option<Sensitive>> {
        let (which, ciphertext) = if refresh {
            match &connection.tokens.refresh_ciphertext {
                Some(c) => (REFRESH, c),
                None => return Ok(None),
            }
        } else {
            (ACCESS, &connection.tokens.access_ciphertext)
        };
        let plain = self
            .sealer
            .open(
                &connection.tokens.key_id,
                ciphertext,
                &binding(which, &connection.id.to_string()),
            )
            .map_err(sealing)?;
        Ok(Some(Sensitive::new(
            String::from_utf8_lossy(&plain).into_owned(),
        )))
    }

    /// The flow as the value of its cookie: sealed, so that the browser
    /// can neither read the verifier nor change any part.
    pub fn seal_flow(&self, flow: &Flow) -> Option<String> {
        openseat_secrets::seal_cookie(&self.sealer, FLOW_PURPOSE, &serde_json::to_vec(flow).ok()?)
    }

    pub fn open_flow(&self, value: &str) -> Option<Flow> {
        serde_json::from_slice(&openseat_secrets::open_cookie(
            &self.sealer,
            FLOW_PURPOSE,
            value,
        )?)
        .ok()
    }

    /// Starts connecting: the address of the service's page and the flow
    /// to keep in the browser.
    pub fn start(
        &self,
        integration: &Integration,
        session: &str,
        now: Millis,
    ) -> Result<(String, Flow)> {
        if integration.kind != IntegrationKind::User {
            return Err(Error::new(
                ErrorCode::IntegrationKindMismatch,
                format!(
                    "`{}` is a service integration: users do not connect to it",
                    integration.name
                ),
            ));
        }
        let service = self.service(integration)?;
        let flow = Flow {
            integration: integration.name.clone(),
            state: oauth::random_token(),
            verifier: oauth::random_token(),
            session: session.to_owned(),
            started: now,
            next: None,
        };
        let url = service.authorize_url(
            &integration.client_id,
            &self.redirect_uri(&integration.name),
            &integration.scopes,
            &flow.state,
            &oauth::challenge(&flow.verifier),
        );
        Ok((url.to_string(), flow))
    }

    /// The service sent the browser back. Checks the flow, exchanges the
    /// code and reads the account; the tokens wait for the user's
    /// confirmation under the returned reference.
    #[allow(clippy::too_many_arguments)]
    pub async fn callback(
        &self,
        integration: &Integration,
        flow: Option<&Flow>,
        session: &str,
        user: UserId,
        code: Option<&str>,
        state: Option<&str>,
        now: Millis,
    ) -> Result<(String, PendingView)> {
        let flow = flow.ok_or_else(|| {
            invalid("no connection was started in this browser, or it took more than ten minutes; start again from the account page")
        })?;
        if flow.integration != integration.name {
            return Err(invalid(
                "this answer is for another integration than the one being connected; start again",
            ));
        }
        if flow.session != session {
            return Err(invalid(
                "the connection was started in another sign-in session; start again",
            ));
        }
        if state != Some(flow.state.as_str()) {
            return Err(invalid(
                "the answer does not belong to the connection that was started; start again",
            ));
        }
        if now.saturating_sub(flow.started) > FLOW_LIFE {
            return Err(invalid(
                "the connection took more than ten minutes; start again",
            ));
        }
        let code = code.filter(|c| !c.is_empty()).ok_or_else(|| {
            Error::new(
                ErrorCode::AuthProviderError,
                format!("{} did not give access", integration.display_name),
            )
        })?;
        // The place is taken before the code is exchanged, so that
        // callbacks arriving together cannot pass the limit between them.
        let _slot = {
            let pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            let mut exchanging = self.exchanging.lock().unwrap_or_else(|e| e.into_inner());
            let held = pending
                .values()
                .filter(|p| p.user == user && now.saturating_sub(p.created) <= FLOW_LIFE)
                .count();
            let busy = exchanging.get(&user).copied().unwrap_or(0);
            if held + busy >= MAX_PENDING {
                return Err(Error::new(
                    ErrorCode::AuthThrottled,
                    format!(
                        "you have {MAX_PENDING} connections waiting for confirmation; confirm or decline one, or wait ten minutes"
                    ),
                ));
            }
            *exchanging.entry(user).or_default() += 1;
            Slot {
                exchanging: &self.exchanging,
                user,
            }
        };
        let service = self.service(integration)?;
        let secret = self.client_secret(integration)?;
        let granted = oauth::exchange_code(
            &self.out,
            &service,
            &integration.client_id,
            &secret,
            code,
            &flow.verifier,
            &self.redirect_uri(&integration.name),
        )
        .await
        .map_err(|e| token_error(&integration.display_name, e))?;
        let account = match oauth::account(&self.out, &service, &granted.access).await {
            Ok(account) => account,
            Err(e) => {
                self.revoke_granted(integration, &granted, user, RevokeReason::FlowFailed)
                    .await;
                return Err(token_error(&integration.display_name, e));
            }
        };
        let scopes = granted
            .scopes
            .clone()
            .unwrap_or_else(|| integration.scopes.clone());
        let replaces = match self.store.connection(user, integration.id).await {
            Ok(found) => found
                .filter(|c| c.account_id != account.id)
                .map(|c| cut(&c.account_name, SHOWN_NAME_LEN)),
            Err(e) => {
                self.revoke_granted(integration, &granted, user, RevokeReason::FlowFailed)
                    .await;
                return Err(e.into());
            }
        };
        let view = PendingView {
            integration: integration.name.clone(),
            display_name: integration.display_name.clone(),
            account_name: cut(&account.name, SHOWN_NAME_LEN),
            replaces,
            scopes: scopes.clone(),
        };
        let reference = oauth::random_token();
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                reference.clone(),
                Pending {
                    user,
                    session: session.to_owned(),
                    integration: integration.id,
                    account,
                    granted,
                    scopes,
                    created: now,
                },
            );
        Ok((reference, view))
    }

    fn take_pending(
        &self,
        reference: &str,
        user: UserId,
        session: &str,
        integration: &Integration,
    ) -> Result<Pending> {
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        let found = pending.get(reference).is_some_and(|p| {
            p.user == user && p.session == session && p.integration == integration.id
        });
        if !found {
            return Err(invalid(
                "there is no connection waiting for confirmation here; start again from the account page",
            ));
        }
        pending.remove(reference).ok_or_else(|| invalid("gone"))
    }

    /// A pending connection that waited too long is discarded as the sweep
    /// discards it: the service is asked to revoke its tokens.
    async fn not_expired(
        &self,
        p: Pending,
        user: UserId,
        integration: &Integration,
        now: Millis,
    ) -> Result<Pending> {
        if now.saturating_sub(p.created) > FLOW_LIFE {
            self.revoke_granted(integration, &p.granted, user, RevokeReason::Expired)
                .await;
            return Err(invalid(
                "the connection waited more than ten minutes; start again",
            ));
        }
        Ok(p)
    }

    /// The user confirmed: the connection is stored, replacing any other.
    pub async fn confirm(
        &self,
        reference: &str,
        user: UserId,
        session: &str,
        integration: &Integration,
        now: Millis,
    ) -> Result<Connection> {
        let p = self.take_pending(reference, user, session, integration)?;
        let p = self.not_expired(p, user, integration, now).await?;
        match self.store_pending(&p, user, integration, now).await {
            Ok((stored, existing)) => {
                if let Some(old) = existing {
                    self.revoke_connection(integration, &old, RevokeReason::Replaced)
                        .await;
                }
                Ok(stored)
            }
            Err(e) => {
                // Not stored, by an error or a confirmation of another
                // flow at the same moment: these tokens are nobody's.
                self.revoke_granted(integration, &p.granted, user, RevokeReason::FlowFailed)
                    .await;
                Err(e)
            }
        }
    }

    async fn store_pending(
        &self,
        p: &Pending,
        user: UserId,
        integration: &Integration,
        now: Millis,
    ) -> Result<(Connection, Option<Connection>)> {
        let existing = self.store.connection(user, integration.id).await?;
        let id = existing.as_ref().map_or_else(ConnectionId::new, |c| c.id);
        let connection = Connection {
            id,
            created_at: existing.as_ref().map_or(now, |c| c.created_at),
            updated_at: now,
            revision: existing.as_ref().map_or(1, |c| c.revision),
            user_id: user,
            integration_id: integration.id,
            account_id: p.account.id.clone(),
            account_name: p.account.name.clone(),
            tokens: self.seal_tokens(id, &p.granted, now)?,
            granted_scopes: p.scopes.clone(),
            state: ConnectionState::Ok,
            generation: existing.as_ref().map_or(1, |c| c.generation),
            connected_at: now,
        };
        let stored = self.store.put_connection(&connection).await?;
        Ok((stored, existing))
    }

    /// The user declined: the tokens are discarded and revoked.
    pub async fn decline(
        &self,
        reference: &str,
        user: UserId,
        session: &str,
        integration: &Integration,
        now: Millis,
    ) -> Result<()> {
        let p = self.take_pending(reference, user, session, integration)?;
        // One that waited too long is discarded the same way, under its
        // own reason.
        let reason = if now.saturating_sub(p.created) > FLOW_LIFE {
            RevokeReason::Expired
        } else {
            RevokeReason::Declined
        };
        self.revoke_granted(integration, &p.granted, user, reason)
            .await;
        Ok(())
    }

    /// Discards the pending connections older than ten minutes and asks the
    /// services to revoke their tokens. Returns how many.
    pub async fn sweep(&self, now: Millis) -> usize {
        let old: Vec<Pending> = {
            let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            let keys: Vec<String> = pending
                .iter()
                .filter(|(_, p)| now.saturating_sub(p.created) > FLOW_LIFE)
                .map(|(k, _)| k.clone())
                .collect();
            keys.iter().filter_map(|k| pending.remove(k)).collect()
        };
        let count = old.len();
        for p in old {
            if let Ok(Some(integration)) = self.store.integration(p.integration).await {
                self.revoke_granted(&integration, &p.granted, p.user, RevokeReason::Expired)
                    .await;
            }
        }
        count
    }

    /// How many pending connections the Hub holds.
    pub fn pending_count(&self) -> usize {
        self.pending.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    /// Asks the service to revoke the tokens: the access token, and the
    /// refresh token if that did not succeed. A revocation the service
    /// refused, or that could not be asked, is recorded as the event
    /// `connection.revoke_failed` (G-2); one the service does not offer is
    /// not an event.
    async fn revoke_granted(
        &self,
        integration: &Integration,
        granted: &Granted,
        user: UserId,
        reason: RevokeReason,
    ) -> oauth::Revocation {
        let (service, secret) = match (self.service(integration), self.client_secret(integration)) {
            (Ok(service), Ok(secret)) => (service, secret),
            (Err(e), _) | (_, Err(e)) => {
                let outcome = oauth::Revocation::Failed(e.message);
                self.revoke_failed(integration, user, reason, &outcome);
                return outcome;
            }
        };
        let mut outcome = oauth::revoke(
            &self.out,
            &service,
            &integration.client_id,
            &secret,
            &granted.access,
        )
        .await;
        if !outcome.done()
            && outcome != oauth::Revocation::NotOffered
            && let Some(refresh) = &granted.refresh
        {
            outcome = oauth::revoke(
                &self.out,
                &service,
                &integration.client_id,
                &secret,
                refresh,
            )
            .await;
        }
        self.revoke_failed(integration, user, reason, &outcome);
        outcome
    }

    fn revoke_failed(
        &self,
        integration: &Integration,
        user: UserId,
        reason: RevokeReason,
        outcome: &oauth::Revocation,
    ) {
        let why = match outcome {
            oauth::Revocation::Done | oauth::Revocation::NotOffered => return,
            oauth::Revocation::Refused(status) => format!("the service answered {status}"),
            oauth::Revocation::Failed(why) => why.clone(),
        };
        tracing::warn!(
            integration = %integration.name,
            user = %user,
            reason = reason.as_str(),
            "a token could not be revoked: {why}"
        );
        if let Some(events) = &self.events {
            events.record(Event::new("connection.revoke_failed", now_millis()).detail(
                serde_json::json!({
                    "integration": integration.name,
                    "user_id": user.to_string(),
                    "reason": reason.as_str(),
                    "why": why,
                }),
            ));
        }
    }

    async fn revoke_connection(
        &self,
        integration: &Integration,
        connection: &Connection,
        reason: RevokeReason,
    ) {
        let (Ok(Some(access)), Ok(refresh)) = (
            self.open_token(connection, false),
            self.open_token(connection, true),
        ) else {
            self.revoke_failed(
                integration,
                connection.user_id,
                reason,
                &oauth::Revocation::Failed("the stored tokens do not open".to_owned()),
            );
            return;
        };
        self.revoke_granted(
            integration,
            &Granted {
                access,
                refresh,
                expires_in: None,
                scopes: None,
            },
            connection.user_id,
            reason,
        )
        .await;
    }

    /// Asks the services to revoke the tokens of a deleted user's
    /// connections, which the deletion removed.
    pub async fn revoke_deleted(&self, connections: &[Connection]) {
        for connection in connections {
            if let Ok(Some(integration)) = self.store.integration(connection.integration_id).await {
                self.revoke_connection(&integration, connection, RevokeReason::UserDeleted)
                    .await;
            }
        }
    }

    /// Removes the user's connection and asks the service to revoke its
    /// tokens. Returns whether there was one.
    pub async fn disconnect(&self, user: UserId, integration: &Integration) -> Result<bool> {
        match self.store.delete_connection(user, integration.id).await? {
            Some(connection) => {
                self.revoke_connection(integration, &connection, RevokeReason::Disconnected)
                    .await;
                Ok(true)
            }
            None => Ok(false),
        }
    }

    /// Removes an integration with its connections and sources, and asks
    /// the service to revoke each token. Returns how many connections.
    pub async fn remove(&self, integration: &Integration) -> Result<usize> {
        let removed = self.store.delete_integration(integration.id).await?;
        self.service_tokens
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&integration.id);
        for connection in &removed {
            self.revoke_connection(integration, connection, RevokeReason::IntegrationRemoved)
                .await;
        }
        Ok(removed.len())
    }

    fn lock_of(&self, id: ConnectionId) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self.locks.lock().unwrap_or_else(|e| e.into_inner());
        Arc::clone(locks.entry(id).or_default())
    }

    fn due(connection: &Connection, now: Millis) -> bool {
        connection.tokens.refresh_ciphertext.is_some()
            && connection
                .tokens
                .access_expires_at
                .is_some_and(|end| end.saturating_sub(REFRESH_MARGIN) <= now)
    }

    /// The user's access token for the integration, refreshed first if it
    /// ends within a minute. One refresh at a time per connection; its
    /// result is stored only if the connection was not replaced meanwhile.
    pub async fn access_token(
        &self,
        user: UserId,
        integration: &Integration,
        now: Millis,
    ) -> Result<std::result::Result<Sensitive, TokenProblem>> {
        let Some(connection) = self.store.connection(user, integration.id).await? else {
            return Ok(Err(TokenProblem::Reconnect(ConnectionState::Broken)));
        };
        if connection.state != ConnectionState::Ok {
            return Ok(Err(TokenProblem::Reconnect(connection.state)));
        }
        if !Self::due(&connection, now) {
            return Ok(Ok(self.open_token(&connection, false)?.unwrap_or_default()));
        }
        let lock = self.lock_of(connection.id);
        let _held = lock.lock().await;
        // Another request may have refreshed while this one waited.
        let Some(connection) = self.store.connection_by_id(connection.id).await? else {
            return Ok(Err(TokenProblem::Reconnect(ConnectionState::Broken)));
        };
        if connection.state != ConnectionState::Ok {
            return Ok(Err(TokenProblem::Reconnect(connection.state)));
        }
        let access = self.open_token(&connection, false)?.unwrap_or_default();
        if !Self::due(&connection, now) {
            return Ok(Ok(access));
        }
        let refresh_token = self.open_token(&connection, true)?.unwrap_or_default();
        let service = self.service(integration)?;
        let secret = self.client_secret(integration)?;
        match oauth::refresh(
            &self.out,
            &service,
            &integration.client_id,
            &secret,
            &refresh_token,
        )
        .await
        {
            Ok(mut granted) => {
                // A service that does not send a new refresh token means
                // the old one to be used again.
                if granted.refresh.is_none() {
                    granted.refresh = Some(refresh_token.clone());
                }
                let tokens = self.seal_tokens(connection.id, &granted, now)?;
                let stored = self
                    .store
                    .replace_connection_tokens(connection.id, connection.generation, &tokens, now)
                    .await?;
                if !stored {
                    // Replaced, removed or marked for reconnecting
                    // meanwhile: these tokens are not the connection's.
                    // Only the new access token is revoked: the refresh
                    // token may be the one the connection keeps.
                    let access_only = Granted {
                        refresh: None,
                        ..granted
                    };
                    self.revoke_granted(
                        integration,
                        &access_only,
                        user,
                        RevokeReason::RefreshDiscarded,
                    )
                    .await;
                    return Ok(Err(TokenProblem::Reconnect(ConnectionState::Broken)));
                }
                Ok(Ok(granted.access))
            }
            Err(TokenError::Refused(why)) => {
                tracing::warn!(
                    integration = %integration.name,
                    connection = %connection.id,
                    "the service refused to refresh a connection's token ({why}); the user must connect again"
                );
                self.store
                    .set_connection_state(
                        connection.id,
                        connection.generation,
                        ConnectionState::Broken,
                        now,
                    )
                    .await?;
                Ok(Err(TokenProblem::Reconnect(ConnectionState::Broken)))
            }
            Err(TokenError::Failed(why)) => {
                let ended = connection
                    .tokens
                    .access_expires_at
                    .is_some_and(|end| end <= now);
                if ended {
                    Ok(Err(TokenProblem::Unavailable(why)))
                } else {
                    Ok(Ok(access))
                }
            }
        }
    }

    /// A service integration's token, from the client-credentials flow.
    /// Kept in memory until a minute before it ends; never stored.
    pub async fn service_token(&self, integration: &Integration, now: Millis) -> Result<Sensitive> {
        if integration.kind != IntegrationKind::Service {
            return Err(Error::new(
                ErrorCode::IntegrationKindMismatch,
                format!("`{}` is not a service integration", integration.name),
            ));
        }
        if let Some((token, until)) = self
            .service_tokens
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&integration.id)
            && *until > now
        {
            return Ok(token.clone());
        }
        let service = self.service(integration)?;
        let secret = self.client_secret(integration)?;
        let granted = oauth::client_credentials(
            &self.out,
            &service,
            &integration.client_id,
            &secret,
            &integration.scopes,
        )
        .await
        .map_err(|e| token_error(&integration.display_name, e))?;
        let until = granted
            .expires_in
            .map_or(now.saturating_add(5 * 60 * 1000), |s| {
                now.saturating_add(s.saturating_mul(1000))
                    .saturating_sub(REFRESH_MARGIN)
            });
        self.service_tokens
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(integration.id, (granted.access.clone(), until));
        Ok(granted.access)
    }

    /// The commit a branch, or else a tag, points to.
    pub async fn resolve(
        &self,
        integration: &Integration,
        access: &Sensitive,
        repository: &str,
        git_ref: &str,
    ) -> Result<String> {
        self.resolve_ref(integration, access, repository, git_ref)
            .await
            .map_err(|e| match e {
                ResolveError::Limited { status: 403, .. } => Error::new(
                    ErrorCode::SourceNotFound,
                    format!("the connected account may not read `{repository}`"),
                ),
                ResolveError::Limited { status, .. } => Error::new(
                    ErrorCode::SourceUnavailable,
                    format!("{} answered {status}", integration.display_name),
                ),
                ResolveError::Other(e) => e,
            })
    }

    /// Where a followed ref points, for polling (stage 3a). As
    /// [`Integrations::resolve`], but an answer `403` or `429` is a
    /// refusal to wait for, as long as its `Retry-After` header says, and
    /// a `401` says that the connection can no longer be used.
    pub async fn head(
        &self,
        integration: &Integration,
        access: &Sensitive,
        repository: &str,
        git_ref: &str,
    ) -> std::result::Result<String, PollError> {
        self.resolve_ref(integration, access, repository, git_ref)
            .await
            .map_err(|e| match e {
                ResolveError::Limited {
                    status,
                    retry_after,
                } => PollError::Refused {
                    wait_ms: retry_after
                        .map(|s| i64::try_from(s.saturating_mul(1000)).unwrap_or(i64::MAX)),
                    message: format!("{} answered {status}", integration.display_name),
                },
                ResolveError::Other(e) if e.code == ErrorCode::SourceNotFound => {
                    PollError::NotFound(e.message)
                }
                // The token was refused: revoked, or the app uninstalled.
                ResolveError::Other(e) if e.code == ErrorCode::SourceConnectionMissing => {
                    PollError::ConnectionMissing
                }
                ResolveError::Other(e) => PollError::Unreachable(e.message),
            })
    }

    async fn resolve_ref(
        &self,
        integration: &Integration,
        access: &Sensitive,
        repository: &str,
        git_ref: &str,
    ) -> std::result::Result<String, ResolveError> {
        let service = self.service(integration)?;
        let get = |url: reqwest::Url| {
            let request = self
                .out
                .request(reqwest::Method::GET, url.clone())
                .headers(oauth::api_headers(&service, access));
            async move { self.out.send(&url, request).await }
        };
        let unavailable = |e: http::CallError| match e {
            http::CallError::Refused(why) => Error::new(ErrorCode::SourceUnavailable, why),
            other => Error::new(
                ErrorCode::SourceUnavailable,
                format!(
                    "{} could not be asked for `{git_ref}`: {other}",
                    integration.display_name
                ),
            ),
        };
        let answer_problem = |answer: &http::Answer| -> Option<ResolveError> {
            match answer.status {
                200..=299 | 404 => None,
                401 => Some(ResolveError::Other(Error::new(
                    ErrorCode::SourceConnectionMissing,
                    format!(
                        "{} refused the connection's token; connect again on the account page",
                        integration.display_name
                    ),
                ))),
                status @ (403 | 429) => Some(ResolveError::Limited {
                    status,
                    retry_after: retry_after(&answer.headers),
                }),
                other => Some(ResolveError::Other(Error::new(
                    ErrorCode::SourceUnavailable,
                    format!("{} answered {other}", integration.display_name),
                ))),
            }
        };
        let branch = get(service.branch_url(repository, git_ref))
            .await
            .map_err(unavailable)?;
        if let Some(e) = answer_problem(&branch) {
            return Err(e);
        }
        let (answer, tag) = if branch.status == 404 {
            let tag = get(service.tag_url(repository, git_ref))
                .await
                .map_err(unavailable)?;
            if let Some(e) = answer_problem(&tag) {
                return Err(e);
            }
            (tag, true)
        } else {
            (branch, false)
        };
        if answer.status == 404 {
            return Err(Error::new(
                ErrorCode::SourceNotFound,
                format!(
                    "`{repository}` has no branch or tag `{git_ref}`, or the connected account cannot see the repository"
                ),
            )
            .into());
        }
        let malformed = || {
            Error::new(
                ErrorCode::SourceUnavailable,
                format!(
                    "{} gave an answer about `{git_ref}` that the Hub does not understand",
                    integration.display_name
                ),
            )
        };
        let commit = match service.template {
            Template::Gitlab => answer.json()["commit"]["id"].as_str().map(str::to_owned),
            _ => {
                let json = answer.json();
                let mut kind = json["object"]["type"].as_str().map(str::to_owned);
                let mut sha = json["object"]["sha"].as_str().map(str::to_owned);
                // An annotated tag points to a tag object.
                let mut hops = 0;
                while tag && kind.as_deref() == Some("tag") && hops < 4 {
                    let object = sha.clone().ok_or_else(malformed)?;
                    if !is_commit_id(&object) {
                        return Err(malformed().into());
                    }
                    let a = get(service.tag_object_url(repository, &object))
                        .await
                        .map_err(unavailable)?;
                    if let Some(e) = answer_problem(&a) {
                        return Err(e);
                    }
                    let json = a.json();
                    kind = json["object"]["type"].as_str().map(str::to_owned);
                    sha = json["object"]["sha"].as_str().map(str::to_owned);
                    hops += 1;
                }
                if kind.as_deref() != Some("commit") {
                    return Err(malformed().into());
                }
                sha
            }
        };
        let commit = commit.filter(|c| is_commit_id(c)).ok_or_else(malformed)?;
        Ok(commit.to_ascii_lowercase())
    }

    /// Resolves the ref, downloads the archive of the commit into `work`,
    /// and makes from it a bundle archive of `path`.
    pub async fn fetch(
        &self,
        integration: &Integration,
        access: &Sensitive,
        repository: &str,
        git_ref: &str,
        path: &str,
        work: &WorkDir,
    ) -> Result<Fetched> {
        let commit = self
            .resolve(integration, access, repository, git_ref)
            .await?;
        self.fetch_commit(integration, access, repository, &commit, path, work)
            .await
    }

    /// Downloads the archive of `commit`, a commit id the Hub resolved
    /// earlier, into `work`, and makes from it a bundle archive of `path`.
    /// Following fetches the commit it polled this way, so that what it
    /// deploys is the commit it recorded.
    pub async fn fetch_commit(
        &self,
        integration: &Integration,
        access: &Sensitive,
        repository: &str,
        commit: &str,
        path: &str,
        work: &WorkDir,
    ) -> Result<Fetched> {
        if !is_commit_id(commit) {
            return Err(Error::new(
                ErrorCode::SourceUnavailable,
                "the commit to fetch is not a commit id",
            ));
        }
        let commit = commit.to_ascii_lowercase();
        let service = self.service(integration)?;
        let limit = self.settings.source_download;
        let downloaded = work.path().join("download.tar.gz");
        let archive = work.path().join("bundle.tar.gz");
        self.out
            .download(
                service.archive_url(repository, &commit, path),
                &service.api,
                oauth::api_headers(&service, access),
                &service.download_hosts,
                limit,
                self.settings.source_download_time,
                &downloaded,
            )
            .await
            .map_err(|e| match e {
                DownloadError::NotFound => Error::new(
                    ErrorCode::SourceNotFound,
                    format!(
                        "{} has no archive of `{repository}` at {commit}",
                        integration.display_name
                    ),
                ),
                DownloadError::TooLarge => too_large(limit),
                DownloadError::Unavailable(why) => Error::new(ErrorCode::SourceUnavailable, why),
            })?;
        let (from, to, keep) = (downloaded.clone(), archive.clone(), path.to_owned());
        // The part of the archive outside `path` is read too, up to four
        // times the download limit unpacked.
        let unpacked = limit.saturating_mul(4);
        // The blocking work holds the directory too, so that it is removed
        // only after the work stopped writing to it.
        let held = Arc::clone(&work.inner);
        let repacked = tokio::task::spawn_blocking(move || {
            archive::repack_until(&from, &to, &keep, unpacked, &held.cancelled)
        })
        .await
        .map_err(|_| Error::new(ErrorCode::SourceRejected, "the archive could not be read"))?;
        let _ = tokio::fs::remove_file(&downloaded).await;
        match repacked {
            Ok(_) => Ok(Fetched { commit, archive }),
            Err(archive::RepackError::TooLarge) => Err(Error::new(
                ErrorCode::SourceRejected,
                format!(
                    "the repository's archive unpacks to more than {unpacked} bytes, four times \
                     `limits.source_download`"
                ),
            )),
            Err(archive::RepackError::Rejected(why)) => {
                Err(Error::new(ErrorCode::SourceRejected, why))
            }
            Err(archive::RepackError::Cancelled) => Err(Error::new(
                ErrorCode::SourceUnavailable,
                "the fetch was given up",
            )),
            Err(archive::RepackError::PathMissing) => Err(Error::new(
                ErrorCode::SourceNotFound,
                format!("`{repository}` has no directory `{path}` at {commit}"),
            )),
        }
    }

    /// The key each client secret and each connection's tokens say they are
    /// sealed under, and whether they open.
    pub async fn sealed_under(&self) -> Result<Vec<(String, bool)>> {
        let mut under = Vec::new();
        for integration in self.store.list_integrations().await? {
            let opens = self.client_secret(&integration).is_ok();
            under.push((integration.client_secret_key_id, opens));
        }
        for connection in self.store.list_connections().await? {
            let opens = self.open_token(&connection, false).is_ok()
                && self.open_token(&connection, true).is_ok();
            under.push((connection.tokens.key_id, opens));
        }
        Ok(under)
    }

    /// Seals every integration's client secret and connection's tokens
    /// again under the newest key. What does not open (sealed with a key that
    /// is not here, copied from another row, or damaged) is left as it is and
    /// named, also when it says it is sealed under the newest key. A client
    /// secret is then set again, and a connection's user connects again.
    pub async fn reseal_all(&self) -> Result<Resealed> {
        let current = self.sealer.current_key_id();
        let mut count = 0;
        let mut left = Vec::new();
        let mut names = HashMap::new();
        for mut integration in self.store.list_integrations().await? {
            names.insert(integration.id, integration.name.clone());
            let Ok(secret) = self.client_secret(&integration) else {
                left.push(Left {
                    what: format!("the client secret of the integration {}", integration.name),
                    key_id: integration.client_secret_key_id,
                });
                continue;
            };
            if integration.client_secret_key_id == current {
                continue;
            }
            let old = integration.client_secret_key_id.clone();
            self.seal_client_secret(&mut integration, &secret)?;
            if self
                .store
                .reseal_integration_secret(
                    integration.id,
                    &old,
                    &integration.client_secret_key_id,
                    &integration.client_secret_ciphertext,
                )
                .await?
            {
                count += 1;
            }
        }
        for connection in self.store.list_connections().await? {
            let (Ok(access), Ok(refresh)) = (
                self.open_token(&connection, false),
                self.open_token(&connection, true),
            ) else {
                let user = self.store.user(connection.user_id).await?.map_or_else(
                    || connection.user_id.to_string(),
                    |user| user.name.to_string(),
                );
                let integration = names
                    .get(&connection.integration_id)
                    .cloned()
                    .unwrap_or_else(|| connection.integration_id.to_string());
                left.push(Left {
                    what: format!(
                        "the tokens of the connection of the user {user} to the integration \
                         {integration}"
                    ),
                    key_id: connection.tokens.key_id,
                });
                continue;
            };
            if connection.tokens.key_id == current {
                continue;
            }
            let access = access.unwrap_or_default();
            let id = connection.id.to_string();
            let (key_id, access_ciphertext) = self
                .sealer
                .seal(access.expose().as_bytes(), &binding(ACCESS, &id))
                .map_err(sealing)?;
            let refresh_ciphertext = match refresh {
                Some(r) => Some(
                    self.sealer
                        .seal(r.expose().as_bytes(), &binding(REFRESH, &id))
                        .map_err(sealing)?
                        .1,
                ),
                None => None,
            };
            let tokens = SealedTokens {
                key_id,
                access_ciphertext,
                refresh_ciphertext,
                access_expires_at: connection.tokens.access_expires_at,
            };
            if self
                .store
                .reseal_connection(connection.id, connection.generation, &tokens)
                .await?
            {
                count += 1;
            }
        }
        Ok(Resealed { count, left })
    }
}

/// What [`Integrations::reseal_all`] did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Resealed {
    /// How many rows were sealed again.
    pub count: usize,
    pub left: Vec<Left>,
}

/// A stored value that does not open.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Left {
    /// Its kind and place, never the value.
    pub what: String,
    /// The key it says it is sealed under.
    pub key_id: String,
}

fn now_millis() -> Millis {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

fn too_large(limit: u64) -> Error {
    Error::new(
        ErrorCode::SourceTooLarge,
        format!("the repository's archive is larger than `limits.source_download` ({limit} bytes)"),
    )
}

fn token_error(service: &str, e: TokenError) -> Error {
    match e {
        TokenError::Refused(why) => Error::new(
            ErrorCode::AuthProviderError,
            format!("{service} refused to give a token ({why}); start again"),
        ),
        TokenError::Failed(why) => Error::new(
            ErrorCode::AuthProviderUnavailable,
            format!("{service} could not be asked for a token: {why}"),
        ),
    }
}

/// A full commit id: 40 or 64 hexadecimal digits.
/// Why a ref was not resolved: a refusal to wait for, or any other error.
enum ResolveError {
    Limited {
        status: u16,
        retry_after: Option<u64>,
    },
    Other(Error),
}

impl From<Error> for ResolveError {
    fn from(e: Error) -> Self {
        ResolveError::Other(e)
    }
}

/// The longest wait a `Retry-After` header is taken for: a day. A service
/// cannot stop the polling of a connection for longer.
pub const MAX_RETRY_AFTER_SECS: u64 = 24 * 60 * 60;

/// The seconds a `Retry-After` header asks for, if it gives a number of
/// seconds; at most [`MAX_RETRY_AFTER_SECS`]. A date, or anything else, is
/// taken as no header.
pub fn retry_after(headers: &reqwest::header::HeaderMap) -> Option<u64> {
    let text = headers.get(reqwest::header::RETRY_AFTER)?.to_str().ok()?;
    let text = text.trim();
    if text.is_empty() || text.len() > 12 || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some(text.parse::<u64>().ok()?.min(MAX_RETRY_AFTER_SECS))
}

pub fn is_commit_id(text: &str) -> bool {
    (text.len() == 40 || text.len() == 64) && text.bytes().all(|b| b.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_after_is_a_number_of_seconds_and_at_most_a_day() {
        let with = |value: &str| {
            let mut headers = reqwest::header::HeaderMap::new();
            headers.insert(
                reqwest::header::RETRY_AFTER,
                reqwest::header::HeaderValue::from_str(value).unwrap(),
            );
            retry_after(&headers)
        };
        assert_eq!(retry_after(&reqwest::header::HeaderMap::new()), None);
        assert_eq!(with("600"), Some(600));
        assert_eq!(with(" 0 "), Some(0));
        assert_eq!(with("999999999"), Some(MAX_RETRY_AFTER_SECS));
        assert_eq!(with("99999999999999999999"), None);
        for odd in ["-5", "1.5", "Wed, 21 Oct 2015 07:28:00 GMT", ""] {
            assert_eq!(with(odd), None, "{odd:?}");
        }
    }

    #[test]
    fn a_work_directory_goes_with_its_last_holder_and_leftovers_are_swept() {
        let parent = tempfile::tempdir().unwrap();
        let work = WorkDir::create(parent.path()).unwrap();
        let path = work.path().to_owned();
        std::fs::write(path.join("download.tar.gz"), b"x").unwrap();
        // The blocking repack holds it too: dropping the request's handle
        // asks it to stop, and the directory stays until it lets go.
        let held = Arc::clone(&work.inner);
        drop(work);
        assert!(held.cancelled.load(Ordering::Relaxed));
        assert!(path.is_dir());
        drop(held);
        assert!(!path.exists());

        // What a stop left behind is removed at start; nothing else is.
        std::fs::create_dir_all(parent.path().join("source-left/sub")).unwrap();
        std::fs::create_dir_all(parent.path().join("other")).unwrap();
        std::fs::write(parent.path().join("source-file"), b"x").unwrap();
        assert_eq!(WorkDir::sweep(parent.path()), 1);
        assert!(!parent.path().join("source-left").exists());
        assert!(parent.path().join("other").is_dir());
        assert!(parent.path().join("source-file").is_file());
        assert_eq!(WorkDir::sweep(&parent.path().join("missing")), 0);
    }
}
