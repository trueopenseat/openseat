//! Sign-in through SAML (stage 3c, §1): the library wrapper and the Hub's
//! own checks, without HTTP and without the database.
//!
//! The `saml` crate does the XML: parsing, the signature, the issuer,
//! audience, recipient, destination, `InResponseTo` and time checks (checks
//! 1 to 8 of the design). This module configures it as the design's profile
//! says (§1.3, §1.8), and adds what the library leaves to its caller: one
//! identity provider per metadata file, single values and sizes (check 9),
//! the recent sign-in of a request with `ForceAuthn` (check 10, which the
//! Hub's flow code makes as well), and what the replay record needs
//! (check 11, made by the caller in its database: [`Assertion::assertion_id`],
//! [`Assertion::in_response_to`], [`Assertion::replay_until`]).
//!
//! The caller sees no XML: [`Setup::from_metadata`] reads the provider's
//! metadata, [`Setup::start`] gives the redirect address and the
//! [`Tracker`] to keep in a row until the response comes, and
//! [`Setup::consume`] checks the response and gives the [`Assertion`].
//!
//! Nothing here logs. A [`Refusal`] carries a reason from a fixed list and
//! never text from the document: an attacker writes the document.

mod consume;
mod metadata;
mod panics;

// A panic of the library is caught and is a refusal (§1.6). Under
// `panic = "abort"` it would end the Hub instead.
#[cfg(panic = "abort")]
compile_error!(
    "openseat-auth catches a panic of the SAML library as a refusal; it must be built with \
     `panic = \"unwind\"`"
);

#[cfg(any(test, feature = "testing"))]
pub use panics::inside_library;
pub use panics::{PANIC_LINE, install_panic_hook, panic_hook};

pub use consume::{
    Assertion, MAX_ENCODED_RESPONSE_BYTES, MAX_GROUP_BYTES, MAX_GROUPS, Reason, Refusal,
};
pub use metadata::{MAX_METADATA_BYTES, MetadataError};

use ::saml::{
    Binding, DigestAlgorithm, IdpDescriptor, LoginTracker, NameIdFormat, PeerCryptoPolicy,
    ServiceProvider, ServiceProviderConfig, SignatureAlgorithm, SpWantSigned, SsoResponseEndpoint,
    StartLogin,
};
use openseat_store::model::Millis;
use std::fmt;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// The allowed difference between the Hub's clock and the provider's: the
/// Hub's `CLOCK_LEEWAY` for OIDC.
pub const CLOCK_SKEW: Duration = Duration::from_secs(60);
/// How long a sign-in may take, from the request to the response: the
/// flow's life.
pub const FLOW_LIFE: Duration = Duration::from_secs(600);
/// The length of the `RelayState` the Hub sends: 16 random bytes in
/// base64url.
pub const RELAY_STATE_CHARS: usize = 22;

/// Where the user's fixed identifier is found (§1.1 `subject`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SubjectSource {
    /// The name id, which then must have the persistent format. The request
    /// asks for that format.
    NameId,
    /// A single-valued attribute of this name.
    Attribute(String),
}

/// How an assertion becomes an external identity (§1.1, §1.7).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mapping {
    pub subject: SubjectSource,
    pub username_attribute: Option<String>,
    pub email_attribute: Option<String>,
    pub display_name_attribute: Option<String>,
    pub groups_attribute: Option<String>,
    /// Whether the e-mail attribute counts as verified.
    pub trust_email: bool,
}

impl Default for Mapping {
    fn default() -> Self {
        Mapping {
            subject: SubjectSource::NameId,
            username_attribute: None,
            email_attribute: None,
            display_name_attribute: None,
            groups_attribute: None,
            trust_email: false,
        }
    }
}

/// The Hub as a service provider: its entity id
/// (`<hub origin>/auth/saml/<id>/metadata`) and its assertion consumer
/// address (`<hub origin>/auth/saml/<id>/acs`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServiceProviderAddresses {
    pub entity_id: String,
    pub acs: String,
}

/// A configured SAML provider, read from its metadata.
pub struct Setup {
    provider: String,
    sp: ServiceProvider,
    idp: IdpDescriptor,
    acs: String,
    mapping: Mapping,
    /// The earliest `validUntil` of the metadata file.
    valid_until: Option<SystemTime>,
}

impl fmt::Debug for Setup {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Setup")
            .field("provider", &self.provider)
            .field("idp", &self.idp.entity_id)
            .field("sp", &self.sp.entity_id())
            .finish_non_exhaustive()
    }
}

/// The provider's sign-on address with the deflated `AuthnRequest` and the
/// `RelayState` in its query (HTTP-Redirect binding): where the browser is
/// sent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RedirectUrl(String);

impl RedirectUrl {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for RedirectUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// What ties a response to the request it answers: the library's login
/// tracker, with the request id, the time the sign-in started, the provider
/// and its signing certificates of that moment, the assertion consumer
/// address and the name-id format asked for; and whether the request asked
/// for a new authentication (`ForceAuthn`).
///
/// The Hub keeps it in a database row ([`Tracker::bytes`],
/// [`Tracker::from_bytes`]), not in the browser. The library rebuilds a
/// tracker only from its own sealed form, so the bytes hold that form and
/// the random key it was sealed with: the seal is a format here, not a
/// protection, and whoever can write the row can change what it holds.
#[derive(Clone, PartialEq, Eq)]
pub struct Tracker {
    request_id: String,
    key: [u8; 32],
    sealed: String,
    force_authn: bool,
}

impl fmt::Debug for Tracker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Tracker")
            .field("request_id", &self.request_id)
            .field("force_authn", &self.force_authn)
            .finish_non_exhaustive()
    }
}

/// The first byte of [`Tracker::bytes`].
const TRACKER_VERSION: u8 = 1;
/// A tracker's bytes are far below this; more is not one.
const MAX_TRACKER_BYTES: usize = 4096;
/// The library's request ids are `_` and 40 hexadecimal digits.
const MAX_REQUEST_ID_BYTES: usize = 64;

/// Compiled in with the `testing` feature, so that a release check can
/// find it in a binary (`scripts/build-release.sh`).
#[cfg(any(test, feature = "testing"))]
static TESTING_MARKER: [u8; 30] = *b"OPENSEAT-TESTING-HOOKS-PRESENT";

fn is_base64url(text: &str) -> bool {
    text.bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

impl Tracker {
    /// The `AuthnRequest`'s id, which the response's `InResponseTo` must
    /// name.
    pub fn request_id(&self) -> &str {
        &self.request_id
    }

    /// Whether the request asked for a new authentication (`ForceAuthn`).
    /// [`Setup::consume`] then accepts only an `AuthnInstant` within five
    /// minutes.
    pub fn force_authn(&self) -> bool {
        self.force_authn
    }

    /// The form to store: a version byte, a flag byte, the key, the length
    /// of the request id and the id, and the library's sealed tracker.
    pub fn bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(3 + 32 + self.request_id.len() + self.sealed.len());
        out.push(TRACKER_VERSION);
        out.push(u8::from(self.force_authn));
        out.extend_from_slice(&self.key);
        // At most MAX_REQUEST_ID_BYTES, checked where a tracker is made.
        out.push(u8::try_from(self.request_id.len()).unwrap_or(u8::MAX));
        out.extend_from_slice(self.request_id.as_bytes());
        out.extend_from_slice(self.sealed.as_bytes());
        out
    }

    /// The tracker of [`Tracker::bytes`]. `None` for anything else.
    pub fn from_bytes(bytes: &[u8]) -> Option<Tracker> {
        if bytes.len() > MAX_TRACKER_BYTES {
            return None;
        }
        let (&[version, flag], rest) = bytes.split_first_chunk::<2>()?;
        if version != TRACKER_VERSION || flag > 1 {
            return None;
        }
        let (key, rest) = rest.split_first_chunk::<32>()?;
        let (&[id_len], rest) = rest.split_first_chunk::<1>()?;
        let id_len = usize::from(id_len);
        if id_len == 0 || id_len > MAX_REQUEST_ID_BYTES {
            return None;
        }
        let request_id = std::str::from_utf8(rest.get(..id_len)?).ok()?;
        let sealed = std::str::from_utf8(rest.get(id_len..)?).ok()?;
        if sealed.is_empty() || !is_base64url(sealed) {
            return None;
        }
        Some(Tracker {
            request_id: request_id.to_owned(),
            key: *key,
            sealed: sealed.to_owned(),
            force_authn: flag == 1,
        })
    }

    /// The library's tracker, if it was made at most [`FLOW_LIFE`] before
    /// `now` and is the one of this request id.
    fn open(&self, now: SystemTime) -> Option<LoginTracker> {
        LoginTracker::open(&self.sealed, &self.key, now, FLOW_LIFE)
            .ok()
            .filter(|t| t.request_id() == self.request_id)
    }

    /// For tests: the tracker of a request with the given id, started at
    /// `issued_at`, so that the stored responses of `tests/fixtures/saml/`
    /// answer it. Not in a release build (`compile_error!` in `lib.rs`).
    #[cfg(any(test, feature = "testing"))]
    pub fn for_request_id(
        setup: &Setup,
        request_id: &str,
        issued_at: Millis,
        force_authn: bool,
    ) -> Tracker {
        std::hint::black_box(&TESTING_MARKER);
        let (_, tracker) = setup
            .make(force_authn, None, issued_at, Some(request_id))
            .expect("a test tracker");
        tracker
    }
}

/// Whether `value` has the form of the Hub's `RelayState`: 22 base64url
/// characters (128 random bits).
pub fn is_relay_state(value: &str) -> bool {
    value.len() == RELAY_STATE_CHARS && is_base64url(value)
}

/// The library's service-provider role, configured as §1.8 says.
fn service_provider(
    sp: &ServiceProviderAddresses,
    name_id_persistent: bool,
    want_assertions_signed: bool,
) -> Result<ServiceProvider, ::saml::Error> {
    ServiceProvider::new(ServiceProviderConfig {
        entity_id: sp.entity_id.clone(),
        acs: vec![SsoResponseEndpoint::post(sp.acs.clone(), 0, true)],
        slo: Vec::new(),
        name_id_formats: if name_id_persistent {
            vec![NameIdFormat::Persistent]
        } else {
            Vec::new()
        },
        signing_key: None,
        decryption_key: None,
        sign_authn_requests: false,
        // A signature on the assertion or on the response (C3). The
        // metadata the Hub publishes asks for signed assertions; see
        // `sp_metadata_xml`.
        want_signed: SpWantSigned {
            response: false,
            assertions: want_assertions_signed,
        },
        allow_unsolicited: false,
        default_peer_crypto_policy: PeerCryptoPolicy::strong_defaults(),
        verifier: None,
        outbound_signature_algorithm: SignatureAlgorithm::RsaSha256,
        outbound_digest_algorithm: DigestAlgorithm::Sha256,
    })
}

/// The Hub's metadata for the operator to register at the provider
/// (§1.3): its entity id, the assertion consumer address with the POST
/// binding, `WantAssertionsSigned="true"`, `AuthnRequestsSigned="false"`,
/// the persistent name-id format when the subject is the name id, no key.
pub fn sp_metadata_xml(
    sp: &ServiceProviderAddresses,
    subject: &SubjectSource,
) -> Result<String, MetadataError> {
    let persistent = *subject == SubjectSource::NameId;
    // Only for the metadata: the provider is asked to sign the assertion.
    // Responses are consumed by an SP that also accepts a signed response
    // alone (C3).
    service_provider(sp, persistent, true)
        .and_then(|sp| sp.metadata_xml(false))
        .map_err(|e| MetadataError::ServiceProvider(library_reason(&e)))
}

impl Setup {
    /// The id of the provider in the Hub's configuration.
    pub fn provider(&self) -> &str {
        &self.provider
    }

    /// The provider's entity id: what stage 2a calls the issuer.
    pub fn idp_entity_id(&self) -> &str {
        &self.idp.entity_id
    }

    /// The earliest `validUntil` of the metadata, in milliseconds since the
    /// Unix epoch.
    pub fn valid_until(&self) -> Option<Millis> {
        self.valid_until.map(to_millis)
    }

    /// Whether the metadata may still be used at `now`: no `validUntil`, or
    /// one later than `now`. [`Setup::start`] and [`Setup::consume`] check
    /// it too.
    pub fn still_valid(&self, now: Millis) -> bool {
        self.valid_until.is_none_or(|end| from_millis(now) < end)
    }

    /// Whether the provider's metadata says it wants signed requests. The
    /// Hub does not sign them (§1.3); `check` may say so.
    pub fn idp_wants_signed_requests(&self) -> bool {
        self.idp.want_authn_requests_signed
    }

    /// How many signing certificates the metadata gives.
    pub fn signing_certificates(&self) -> usize {
        self.idp.signing_certs.len()
    }

    /// The Hub's own metadata for this provider.
    pub fn sp_metadata_xml(&self) -> Result<String, MetadataError> {
        sp_metadata_xml(
            &ServiceProviderAddresses {
                entity_id: self.sp.entity_id().to_owned(),
                acs: self.acs.clone(),
            },
            &self.mapping.subject,
        )
    }

    /// Makes an `AuthnRequest` for the HTTP-Redirect binding: a random id,
    /// unsigned, not passive, with `ForceAuthn` when `force_authn`, and the
    /// persistent name-id format with `AllowCreate` when the subject is the
    /// name id. `relay_state` is the Hub's key of the sign-in
    /// ([`is_relay_state`]). `now` is the Hub's clock: the sign-in's start,
    /// from which the response has [`FLOW_LIFE`]. Refused when the
    /// metadata's `validUntil` has passed.
    pub fn start(
        &self,
        force_authn: bool,
        relay_state: &str,
        now: Millis,
    ) -> Result<(RedirectUrl, Tracker), Refusal> {
        if !is_relay_state(relay_state) {
            return Err(Refusal::internal(
                "the RelayState is not a key of the Hub's",
            ));
        }
        self.make(force_authn, Some(relay_state), now, None)
    }

    fn make(
        &self,
        force_authn: bool,
        relay_state: Option<&str>,
        now: Millis,
        #[cfg_attr(not(any(test, feature = "testing")), expect(unused_variables))]
        request_id: Option<&str>,
    ) -> Result<(RedirectUrl, Tracker), Refusal> {
        if !self.still_valid(now) {
            return Err(Refusal::metadata_expired());
        }
        let started = self
            .sp
            .start_login(
                &self.idp,
                StartLogin {
                    relay_state,
                    binding: Binding::HttpRedirect,
                    force_authn,
                    is_passive: false,
                    requested_name_id_format: (self.mapping.subject == SubjectSource::NameId)
                        .then_some(NameIdFormat::Persistent),
                    requested_authn_context: None,
                    acs_index: None,
                    acs_url: None,
                    response_binding: None,
                },
            )
            .map_err(|e| Refusal::internal(library_reason(&e)))?;
        let redirect = match started.dispatch {
            ::saml::Dispatch::Redirect(url) => RedirectUrl(url.to_string()),
            ::saml::Dispatch::Post(_) => return Err(Refusal::internal("not a redirect")),
        };
        let mut payload = started.tracker.to_payload();
        // The Hub's clock, which `consume` is given, not the host's.
        payload.issued_at = from_millis(now);
        #[cfg(any(test, feature = "testing"))]
        if let Some(id) = request_id {
            id.clone_into(&mut payload.request_id);
        }
        if payload.request_id.is_empty() || payload.request_id.len() > MAX_REQUEST_ID_BYTES {
            return Err(Refusal::internal("the request id has an unexpected length"));
        }
        let mut key = [0u8; 32];
        getrandom::fill(&mut key).map_err(|_| Refusal::internal("no random key"))?;
        let sealed = payload
            .seal(&key)
            .map_err(|e| Refusal::internal(library_reason(&e)))?;
        Ok((
            redirect,
            Tracker {
                request_id: payload.request_id,
                key,
                sealed,
                force_authn,
            },
        ))
    }
}

/// A fixed text for a library error, without anything the error carries
/// from a document.
pub(crate) fn library_reason(e: &::saml::Error) -> &'static str {
    use ::saml::Error as L;
    match e {
        L::XmlParse(_) | L::Inflate => "not well-formed XML within the limits",
        L::XmlEmit(_) => "XML could not be written",
        L::SchemaViolation { .. } => "the document does not fit the SAML schema",
        L::SignatureVerification { reason } | L::DecryptFailed { reason } => reason,
        L::SignatureMissing => "not signed",
        L::DisallowedAlgorithm { .. } => "an algorithm that is not allowed",
        L::DisallowedTransform { .. } => "a transform that is not allowed",
        L::ReferenceResolution => "the signature's reference names no single element",
        L::InvalidConfiguration { reason } => reason,
        L::NoPeerSigningCert => "no signing certificate",
        L::UnsupportedByPeer { .. } => "the provider offers no such binding",
        _ => "refused by the SAML library",
    }
}

pub(crate) fn from_millis(at: Millis) -> SystemTime {
    if at >= 0 {
        UNIX_EPOCH + Duration::from_millis(at.unsigned_abs())
    } else {
        UNIX_EPOCH - Duration::from_millis(at.unsigned_abs())
    }
}

pub(crate) fn to_millis(at: SystemTime) -> Millis {
    match at.duration_since(UNIX_EPOCH) {
        Ok(d) => Millis::try_from(d.as_millis()).unwrap_or(Millis::MAX),
        Err(before) => Millis::try_from(before.duration().as_millis()).map_or(Millis::MIN, |m| -m),
    }
}

#[cfg(test)]
mod tests;
