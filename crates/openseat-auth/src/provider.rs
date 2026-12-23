//! The provider interface and account look-up.
//!
//! A provider turns a credential or a callback into an external identity.
//! The Hub then finds the account linked to that identity. The local
//! password is one provider; the configured `oidc`, `oauth2` and `saml`
//! providers are [`External`], which also signs a person in again on
//! request (`prompt=login`, or `ForceAuthn` for SAML), for the `admin`
//! scope of the device flow.

use crate::oidc::{DiscoveryCache, KeyCache};
use crate::saml::{Mapping, ServiceProviderAddresses, Setup as SamlSetup, SubjectSource};
use crate::{Auth, db};
use openseat_store::model::{Identity, IdentityId, Millis, User};
use openseat_store::repo::{Store, StoreResult};
use openseat_types::config::{ProviderConfig, ProviderKind};
use openseat_types::id::UserId;
use openseat_types::ports::PortFuture;
use openseat_types::text;
use openseat_types::{Error, ErrorCode, Result};
use serde_json::{Map, Value};
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The name of the local password provider.
pub const LOCAL_PROVIDER: &str = "local";

/// Who a provider says somebody is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExternalIdentity {
    pub provider: String,
    /// The provider's stable name for the person.
    pub subject: String,
    pub display_name: Option<String>,
    /// The value of the provider's `username_claim`.
    pub username: Option<String>,
    pub email: Option<String>,
    /// Whether the provider says it verified `email`: its `email_verified`
    /// claim is true. False when it sends no such claim.
    pub email_verified: bool,
    /// Group values as the provider reports them at this sign-in. `None`
    /// when the provider sent no groups claim, which is not the same as an
    /// empty list.
    pub groups: Option<Vec<String>>,
    /// When the person last proved who they are to the provider, in
    /// seconds since the Unix epoch, if the provider says.
    pub auth_time: Option<i64>,
}

/// What a person presents to a provider.
#[derive(Clone, Copy)]
pub enum Credential<'a> {
    Password {
        username: &'a str,
        password: &'a str,
    },
    /// The query of a provider's callback request.
    Callback { query: &'a str },
}

// A password must not reach a log.
impl std::fmt::Debug for Credential<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Credential::Password { .. } => "Credential::Password(..)",
            Credential::Callback { .. } => "Credential::Callback(..)",
        })
    }
}

/// A way to sign in.
pub trait Provider: Send + Sync {
    /// The name the provider's identities are stored under.
    fn name(&self) -> &str;

    /// Checks the credential. `client_addr` is the address the request
    /// came from, for throttling.
    fn authenticate<'a>(
        &'a self,
        credential: Credential<'a>,
        client_addr: IpAddr,
    ) -> PortFuture<'a, Result<ExternalIdentity>>;
}

/// The account an identity belongs to. A local identity is the account of
/// that name; any other is looked up among the linked identities. A
/// disabled account is returned too: the caller refuses it.
pub async fn find_account<S: Store>(
    store: &S,
    identity: &ExternalIdentity,
) -> StoreResult<Option<User>> {
    if identity.provider == LOCAL_PROVIDER {
        return store.user_by_name(&identity.subject).await;
    }
    let linked = store
        .identity_by_subject(&identity.provider, &identity.subject)
        .await?;
    match linked {
        Some(linked) => store.user(linked.user_id).await,
        None => Ok(None),
    }
}

/// Links an external identity to an account.
pub async fn link_identity<S: Store>(
    store: &S,
    user: UserId,
    identity: &ExternalIdentity,
    now: Millis,
) -> StoreResult<()> {
    store
        .insert_identity(&Identity {
            id: IdentityId::new(),
            created_at: now,
            user_id: user,
            provider: identity.provider.clone(),
            subject: identity.subject.clone(),
        })
        .await
}

/// The local password provider over an [`Auth`].
pub struct LocalProvider<S> {
    auth: Auth<S>,
}

impl<S> LocalProvider<S> {
    pub fn new(auth: Auth<S>) -> Self {
        Self { auth }
    }
}

impl<S: Store + Clone + 'static> Provider for LocalProvider<S> {
    fn name(&self) -> &str {
        LOCAL_PROVIDER
    }

    fn authenticate<'a>(
        &'a self,
        credential: Credential<'a>,
        client_addr: IpAddr,
    ) -> PortFuture<'a, Result<ExternalIdentity>> {
        Box::pin(async move {
            let Credential::Password { username, password } = credential else {
                return Err(openseat_types::Error::new(
                    openseat_types::ErrorCode::RequestInvalid,
                    "Local accounts sign in with a user name and password.",
                ));
            };
            let user = self
                .auth
                .verified_user(username, password, client_addr)
                .await?;
            let groups = self
                .auth
                .inner
                .store
                .list_groups_of_user(user.id)
                .await
                .map_err(db)?;
            Ok(ExternalIdentity {
                provider: LOCAL_PROVIDER.to_owned(),
                subject: user.name.clone(),
                display_name: None,
                username: Some(user.name.clone()),
                email: user.email,
                email_verified: user.email_verified,
                groups: Some(groups.into_iter().map(|g| g.name).collect()),
                auth_time: None,
            })
        })
    }
}

/// One configured provider and the files it names, as the hub read them.
#[derive(Clone)]
pub struct ProviderSetup {
    pub config: ProviderConfig,
    /// The content of `client_secret_file`, or why it could not be read.
    /// Empty for a `saml` provider, which has none; for a `pam` provider
    /// empty once the host's machine id was read, or why it could not be.
    pub client_secret: std::result::Result<String, String>,
    /// The content of a `saml` provider's `idp_metadata_file`, or why it
    /// could not be read. `None` for any other kind.
    pub metadata: Option<std::result::Result<Vec<u8>, String>>,
}

// The secret must not reach a log.
impl std::fmt::Debug for ProviderSetup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProviderSetup")
            .field("id", &self.config.id)
            .finish_non_exhaustive()
    }
}

/// What the sign-in page and `openseat-hub check` say about a provider.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderStatus {
    pub id: String,
    pub name: String,
    pub kind: ProviderKind,
    /// Why the provider is not used, if it is not.
    pub problem: Option<String>,
}

/// Asks an `oidc` provider for its published configuration, as a sign-in
/// would, and says what was found. For `openseat-hub check`. An `oauth2`
/// provider publishes nothing to ask for; a `saml` provider's metadata is
/// read and checked as at the Hub's start; `openseat-pam` is asked for its
/// versions for a `pam` provider.
pub async fn probe(
    setup: ProviderSetup,
    hub_origin: &str,
    now: Millis,
) -> std::result::Result<String, Error> {
    let kind = setup.config.kind;
    let socket = setup.config.pam_socket().to_path_buf();
    let provider = External::build(vec![setup], hub_origin, now)
        .pop()
        .ok_or_else(|| crate::internal("no provider was built"))?;
    match kind {
        ProviderKind::Saml => {
            let setup = provider.saml_setup()?;
            let mut found = format!(
                "its metadata was read: the identity provider `{}`, {} signing certificate(s)",
                setup.idp_entity_id(),
                setup.signing_certificates()
            );
            if setup.idp_wants_signed_requests() {
                found.push_str(
                    "; its metadata asks for signed requests, which the Hub does not send: \
                     configure the provider to accept unsigned ones",
                );
            }
            Ok(found)
        }
        ProviderKind::Oidc => {
            let found = provider.discovered(now, true).await?;
            Ok(format!(
                "its configuration was read; sign-in at {}",
                found.authorization_endpoint
            ))
        }
        ProviderKind::Oauth2 => Ok("its addresses are given; it was not contacted".to_owned()),
        ProviderKind::Pam => crate::pam::probe(&socket)
            .await
            .map_err(|why| provider.unavailable(why)),
    }
}

/// The longest answer read from a provider.
const MAX_BODY: usize = 1024 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// The Hub's addresses as the service provider of the SAML provider `id`
/// (stage 3c, §1.1): its entity id and its assertion consumer address.
pub fn saml_addresses(hub_origin: &str, id: &str) -> ServiceProviderAddresses {
    ServiceProviderAddresses {
        entity_id: format!("{hub_origin}/auth/saml/{id}/metadata"),
        acs: format!("{hub_origin}/auth/saml/{id}/acs"),
    }
}

/// How a `saml` provider's assertions become identities, from its keys.
pub fn saml_mapping(config: &ProviderConfig) -> Mapping {
    Mapping {
        subject: if config.subject_is_name_id() {
            SubjectSource::NameId
        } else {
            SubjectSource::Attribute(config.subject.clone().unwrap_or_default())
        },
        username_attribute: config.username_attribute.clone(),
        email_attribute: config.email_attribute.clone(),
        display_name_attribute: config.display_name_attribute.clone(),
        groups_attribute: config.groups_attribute.clone(),
        trust_email: config.trust_email,
    }
}

/// A `saml` provider's setup from its metadata, or why it cannot be used.
fn saml_setup(
    config: &ProviderConfig,
    metadata: Option<std::result::Result<Vec<u8>, String>>,
    hub_origin: &str,
    now: Millis,
) -> std::result::Result<Arc<SamlSetup>, String> {
    let bytes = metadata.unwrap_or_else(|| Err("its metadata file was not read".to_owned()))?;
    SamlSetup::from_metadata(
        &config.id,
        &bytes,
        &saml_addresses(hub_origin, &config.id),
        saml_mapping(config),
        now,
    )
    .map(Arc::new)
    .map_err(|e| format!("its `idp_metadata_file` cannot be used: {e}"))
}

/// The issuer a provider's configuration gives now, as the Hub records it
/// at the first sign-in: [`ProviderConfig::recorded_issuer`], or for a
/// `saml` provider the entity id of its metadata. `Err` says why the
/// metadata cannot be used. For `openseat-hub check`.
pub fn configured_issuer(
    setup: &ProviderSetup,
    hub_origin: &str,
    now: Millis,
) -> std::result::Result<String, String> {
    if setup.config.kind != ProviderKind::Saml {
        return Ok(setup.config.recorded_issuer());
    }
    saml_setup(&setup.config, setup.metadata.clone(), hub_origin, now)
        .map(|setup| setup.idp_entity_id().to_owned())
}

/// A configured provider: `oidc`, `oauth2`, `saml` or `pam`.
pub(crate) struct External {
    pub(crate) config: ProviderConfig,
    secret: std::result::Result<String, String>,
    /// A `saml` provider's setup, or why its metadata cannot be used.
    /// `None` for the other kinds.
    saml: Option<std::result::Result<Arc<SamlSetup>, String>>,
    http: std::result::Result<reqwest::Client, String>,
    pub(crate) discovery: DiscoveryCache,
    pub(crate) keys: tokio::sync::Mutex<KeyCache>,
    /// Why the provider must not be used: what the database holds does
    /// not fit the configuration.
    fault: Mutex<Option<String>>,
    /// The default role names already logged as missing.
    default_missing: Mutex<Vec<String>>,
}

impl External {
    /// The providers of the configuration. A `saml` provider's metadata
    /// is read here, with the Hub's origin, at `now`.
    pub(crate) fn build(
        setups: Vec<ProviderSetup>,
        hub_origin: &str,
        now: Millis,
    ) -> Vec<Arc<External>> {
        if setups.is_empty() {
            return Vec::new();
        }
        // The Hub installs the same provider at start; whoever is first
        // wins, and the other call changes nothing.
        let _ = rustls::crypto::ring::default_provider().install_default();
        let http = reqwest::Client::builder()
            // A redirect could lead a request that carries the client
            // secret or a code somewhere else.
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(REQUEST_TIMEOUT)
            .user_agent(concat!("openseat-hub/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|e| format!("the HTTP client could not be set up: {e}"));
        setups
            .into_iter()
            .map(|setup| {
                let saml = (setup.config.kind == ProviderKind::Saml)
                    .then(|| saml_setup(&setup.config, setup.metadata, hub_origin, now));
                Arc::new(External {
                    config: setup.config,
                    secret: setup.client_secret,
                    saml,
                    http: http.clone(),
                    discovery: DiscoveryCache::default(),
                    keys: tokio::sync::Mutex::new(KeyCache::default()),
                    fault: Mutex::new(None),
                    default_missing: Mutex::new(Vec::new()),
                })
            })
            .collect()
    }

    pub(crate) fn id(&self) -> &str {
        &self.config.id
    }

    /// True the first time this provider is seen with this default role
    /// name missing. Remembers at most 16 names.
    pub(crate) fn note_default_missing(&self, name: &str) -> bool {
        let mut seen = self
            .default_missing
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if seen.iter().any(|n| n == name) {
            return false;
        }
        if seen.len() < 16 {
            seen.push(name.to_owned());
        }
        true
    }

    pub(crate) fn set_fault(&self, why: Option<String>) {
        *self.fault.lock().unwrap_or_else(|e| e.into_inner()) = why;
    }

    pub(crate) fn fault(&self) -> Option<String> {
        match &self.saml {
            Some(Err(why)) => return Some(why.clone()),
            Some(Ok(_)) => {}
            None => {
                if let Err(why) = &self.secret {
                    return Some(why.clone());
                }
            }
        }
        self.fault.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// A `saml` provider's setup; `auth.provider_misconfigured` when its
    /// metadata cannot be used or the provider is not of that kind.
    pub(crate) fn saml_setup(&self) -> Result<&Arc<SamlSetup>> {
        match &self.saml {
            Some(Ok(setup)) => Ok(setup),
            Some(Err(why)) => Err(self.misconfigured(why)),
            None => Err(self.misconfigured("it is not a SAML provider")),
        }
    }

    /// The issuer recorded for the provider at its first sign-in: the
    /// configured one for `oidc` and `oauth2`, the entity id of the
    /// metadata for `saml`. `None` when the metadata cannot be read.
    pub(crate) fn recorded_issuer(&self) -> Option<String> {
        match &self.saml {
            Some(setup) => setup
                .as_ref()
                .ok()
                .map(|setup| setup.idp_entity_id().to_owned()),
            None => Some(self.config.recorded_issuer()),
        }
    }

    pub(crate) fn status(&self) -> ProviderStatus {
        ProviderStatus {
            id: self.config.id.clone(),
            name: self.config.name.clone(),
            kind: self.config.kind,
            problem: self.fault(),
        }
    }

    /// `auth.provider_misconfigured` if the provider must not be used.
    pub(crate) fn usable(&self) -> Result<()> {
        match self.fault() {
            Some(why) => Err(self.misconfigured(&why)),
            None => Ok(()),
        }
    }

    /// The `client_id` of an `oidc` or `oauth2` provider, which the
    /// configuration requires of those kinds.
    pub(crate) fn client_id(&self) -> &str {
        self.config.client_id.as_deref().unwrap_or_default()
    }

    pub(crate) fn secret(&self) -> Result<&str> {
        self.secret
            .as_deref()
            .map_err(|why| self.misconfigured(why))
    }

    pub(crate) fn unavailable(&self, why: impl std::fmt::Display) -> Error {
        Error::new(
            ErrorCode::AuthProviderUnavailable,
            format!(
                "The sign-in provider `{}` cannot be used at the moment ({why}). Try again \
                 later. Existing sessions and tokens keep working.",
                self.config.name
            ),
        )
    }

    pub(crate) fn misconfigured(&self, why: impl std::fmt::Display) -> Error {
        Error::new(
            ErrorCode::AuthProviderMisconfigured,
            format!(
                "The sign-in provider `{}` is not used: {why}. The operator finds the reason \
                 with `openseat-hub check`.",
                self.config.name
            ),
        )
    }

    pub(crate) fn refused(&self, why: impl std::fmt::Display) -> Error {
        Error::new(
            ErrorCode::AuthProviderError,
            format!(
                "The sign-in through `{}` was not accepted: {why}. Start again from the \
                 sign-in page.",
                self.config.name
            ),
        )
    }

    pub(crate) fn client(&self) -> Result<&reqwest::Client> {
        self.http.as_ref().map_err(|why| self.unavailable(why))
    }

    /// Sends a request to the provider and reads the answer, of bounded
    /// size. A failure to get any answer is `auth.provider_unavailable`.
    pub(crate) async fn send(
        &self,
        request: reqwest::RequestBuilder,
        what: &str,
    ) -> Result<(u16, Vec<u8>)> {
        let mut response = request
            .send()
            .await
            .map_err(|e| self.unavailable(format!("{what}: {}", plain_cause(&e))))?;
        let status = response.status().as_u16();
        let mut body = Vec::new();
        loop {
            let chunk = response
                .chunk()
                .await
                .map_err(|e| self.unavailable(format!("{what}: {}", plain_cause(&e))))?;
            let Some(chunk) = chunk else { break };
            if body.len() + chunk.len() > MAX_BODY {
                return Err(self.unavailable(format!("{what}: the answer is too large")));
            }
            body.extend_from_slice(&chunk);
        }
        if status >= 500 {
            return Err(self.unavailable(format!("{what}: the provider answered {status}")));
        }
        Ok((status, body))
    }

    /// As [`External::send`], for an answer that must be `200` with a JSON
    /// object.
    pub(crate) async fn send_for_object(
        &self,
        request: reqwest::RequestBuilder,
        what: &str,
    ) -> Result<Map<String, Value>> {
        let (status, body) = self.send(request, what).await?;
        if status != 200 {
            return Err(self.unavailable(format!("{what}: the provider answered {status}")));
        }
        serde_json::from_slice(&body)
            .map_err(|_| self.unavailable(format!("{what}: the answer is not a JSON object")))
    }

    /// What the claims say about the person, by the configured claim
    /// names. Only top-level claims are read.
    pub(crate) fn identity_from(
        &self,
        claims: &Map<String, Value>,
        auth_time: Option<i64>,
    ) -> Result<ExternalIdentity> {
        let config = &self.config;
        let subject = match claims.get(config.subject_claim()) {
            Some(Value::String(text)) => text.clone(),
            // A numeric id, as some services give.
            Some(Value::Number(n)) if n.is_i64() || n.is_u64() => n.to_string(),
            _ => String::new(),
        };
        if subject.is_empty() || subject.len() > MAX_SUBJECT_BYTES {
            return Err(self.refused(format!(
                "the provider sent no usable `{}`, which identifies the person",
                config.subject_claim()
            )));
        }
        let text = |name: &str| match claims.get(name) {
            Some(Value::String(text)) if !text.is_empty() => Some(text.clone()),
            _ => None,
        };
        let groups = match claims.get(&config.groups_claim) {
            None | Some(Value::Null) => None,
            Some(Value::String(one)) => Some(vec![one.clone()]),
            Some(Value::Array(values)) => {
                let mut groups = Vec::with_capacity(values.len());
                for value in values {
                    match value {
                        Value::String(text) => groups.push(text.clone()),
                        Value::Number(n) => groups.push(n.to_string()),
                        _ => {
                            return Err(self.refused(format!(
                                "the claim `{}` is not a list of group names",
                                config.groups_claim
                            )));
                        }
                    }
                }
                Some(groups)
            }
            Some(_) => {
                return Err(self.refused(format!(
                    "the claim `{}` is not a list of group names",
                    config.groups_claim
                )));
            }
        };
        let identity = ExternalIdentity {
            provider: config.id.clone(),
            subject,
            display_name: text("name"),
            username: text(&config.username_claim),
            email: text(&config.email_claim),
            // Some providers send it as text.
            // The claim speaks of the claim `email` only: an address taken
            // from another claim is not verified by it.
            email_verified: config.email_claim == "email"
                && (matches!(claims.get("email_verified"), Some(Value::Bool(true)))
                    || matches!(claims.get("email_verified"), Some(Value::String(t)) if t == "true")),
            groups,
            auth_time,
        };
        if let Some(why) = identity.text_problem() {
            return Err(self.refused(why));
        }
        Ok(identity)
    }
}

impl ExternalIdentity {
    /// Why the values of this identity cannot be taken, or `None` (C39):
    /// U+0000 in a value the Hub stores or looks up as it comes, the
    /// subject and the email address, which neither database stores.
    /// Names what is wrong, never the value.
    ///
    /// The other values are not refused. The user name is only a
    /// suggestion for a new account's name, which is made of letters,
    /// digits and `._-` and cut to 64 characters. The display name is
    /// not kept. Groups are only matched against the names of
    /// `group_map`, so a long one, or one with U+0000, matches none.
    pub fn text_problem(&self) -> Option<String> {
        let values = [
            ("the subject", Some(self.subject.as_str())),
            ("the email address", self.email.as_deref()),
        ];
        for (what, value) in values {
            if let Some(why) = value.and_then(text::nul_problem) {
                return Some(format!("{what} {why}"));
            }
        }
        None
    }
}

/// The longest subject stored.
pub(crate) const MAX_SUBJECT_BYTES: usize = 255;

/// The cause of a failed request in a few words, without the address,
/// which may carry a code.
fn plain_cause(e: &reqwest::Error) -> &'static str {
    if e.is_timeout() {
        "no answer in time"
    } else if e.is_connect() {
        "no connection"
    } else if e.is_redirect() {
        "the provider answered with a redirect"
    } else {
        "the request failed"
    }
}

/// `text` as a query or form value.
pub(crate) fn url_encode(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// `name=value` pairs joined for a query or a form body.
pub(crate) fn url_pairs(pairs: &[(&str, &str)]) -> String {
    pairs
        .iter()
        .map(|(name, value)| format!("{}={}", url_encode(name), url_encode(value)))
        .collect::<Vec<_>>()
        .join("&")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn corp() -> Arc<External> {
        let config = serde_json::from_value(json!({
            "id": "corp", "name": "Example Corp", "type": "oidc",
            "issuer": "https://idp.example.test", "client_id": "hub",
            "client_secret_file": "/nonexistent",
        }))
        .unwrap();
        External::build(
            vec![ProviderSetup {
                config,
                client_secret: Ok("secret".to_owned()),
                metadata: None,
            }],
            "https://hub.example.test",
            0,
        )
        .pop()
        .unwrap()
    }

    fn claims(value: Value) -> Map<String, Value> {
        let Value::Object(map) = value else {
            panic!("an object");
        };
        map
    }

    /// Stage 5 (C39): U+0000 in the subject or the email address, which
    /// are stored, is the provider's sign-in refusal.
    #[test]
    fn claims_neither_database_stores_are_the_providers_refusal() {
        let corp = corp();
        for claims_of in [
            json!({ "sub": "s\u{0}1" }),
            json!({ "sub": "s-1", "email": "a\u{0}@example.org" }),
        ] {
            let e = corp
                .identity_from(&claims(claims_of.clone()), None)
                .unwrap_err();
            assert_eq!(e.code, ErrorCode::AuthProviderError, "{claims_of}");
            assert!(e.message.contains("Example Corp"), "{}", e.message);
        }
    }

    /// A value that is not stored as it comes is taken, however long and
    /// whatever it holds: a long group or one with U+0000 matches no name
    /// of `group_map`, and the user name gives the account's name as
    /// before stage 5.
    #[test]
    fn long_groups_and_names_that_are_not_stored_are_taken() {
        let corp = corp();
        let identity = corp
            .identity_from(
                &claims(json!({
                    "sub": "s-1", "preferred_username": "a".repeat(2000),
                    "email": "ada@example.org", "name": format!("A\u{0}{}", "x".repeat(2000)),
                    "groups": ["staff", "g".repeat(2000), "st\u{0}aff"],
                })),
                None,
            )
            .unwrap();
        assert_eq!(identity.groups.as_ref().unwrap().len(), 3);
        assert_eq!(identity.text_problem(), None);
        assert_eq!(
            crate::accounts::account_name(identity.username.as_deref().unwrap()),
            Some("a".repeat(64))
        );
        assert_eq!(
            crate::accounts::account_name("a\u{0}da").as_deref(),
            Some("a-da")
        );
    }
}
