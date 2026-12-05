//! Checking a response (§1.6, §1.7): the library's checks 1 to 8, then the
//! Hub's 9 to 11.

use super::{
    CLOCK_SKEW, FLOW_LIFE, Mapping, Setup, SubjectSource, Tracker, from_millis, to_millis,
};
use crate::provider::{ExternalIdentity, MAX_SUBJECT_BYTES};
use ::saml::{ConsumeResponse, Identity, NameIdFormat, ReplayMode, SsoResponseBinding};
use base64::Engine;
use base64::engine::DecodePaddingMode;
use base64::engine::general_purpose::{GeneralPurpose, GeneralPurposeConfig};
use openseat_store::model::Millis;
use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::time::SystemTime;

/// The largest `SAMLResponse` form value read, in base64: the Hub's body
/// limit for the address (256 KiB). It is checked before anything is
/// decoded or parsed.
pub const MAX_ENCODED_RESPONSE_BYTES: usize = 256 * 1024;
/// The most group values an assertion may carry; more is a refusal.
pub const MAX_GROUPS: usize = 1000;
/// The longest group value; a longer one is a refusal.
pub const MAX_GROUP_BYTES: usize = 256;
/// The longest user name; a longer one is a refusal.
const MAX_USERNAME_BYTES: usize = 255;
/// The longest e-mail address kept; a longer one is left out.
const MAX_EMAIL_BYTES: usize = 254;
/// The longest display name kept; a longer one is left out.
const MAX_DISPLAY_NAME_BYTES: usize = 1024;

/// Why a response was refused: a fixed list, for the log and the
/// `sign_in.provider_refused` event. The person signing in is told only
/// that the sign-in failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Reason {
    /// Larger than [`MAX_ENCODED_RESPONSE_BYTES`].
    TooLarge,
    /// Not base64.
    NotBase64,
    /// The metadata is past its `validUntil`.
    MetadataExpired,
    /// The tracker could not be read, or is older than the flow's life.
    Tracker,
    /// Not well-formed, a document type declaration, beyond the parser's
    /// limits, not UTF-8, two root elements.
    Malformed,
    /// Outside the SAML schema, or not exactly one assertion, or an
    /// encrypted one.
    Structure,
    /// No signature, a signature that does not verify with a certificate
    /// of the metadata, or one in a form that is not allowed.
    Signature,
    /// SHA-1 or another algorithm that is not allowed.
    Algorithm,
    /// The assertion's issuer is not the provider.
    Issuer,
    /// The response's `Destination` or the bearer confirmation's
    /// `Recipient` is not the assertion consumer address.
    Destination,
    /// `InResponseTo` missing or not the tracked request.
    InResponseTo,
    /// The audience restriction does not name the Hub.
    Audience,
    /// Not yet valid, or expired, within the clock difference.
    Time,
    /// No usable bearer subject confirmation.
    Confirmation,
    /// The response's status is not success.
    Status,
    /// The name id does not have the format asked for.
    NameIdFormat,
    /// The assertion asks for `OneTimeUse`, which the library enforces only
    /// with its own replay cache, which the Hub does not pass.
    OneTimeUse,
    /// The subject is missing, has more than one value or is too long.
    Subject,
    /// The user-name attribute has more than one value or is too long.
    Username,
    /// More than [`MAX_GROUPS`] group values, or one longer than
    /// [`MAX_GROUP_BYTES`].
    Groups,
    /// `SessionNotOnOrAfter` has passed.
    SessionEnded,
    /// A fresh sign-in whose `AuthnInstant` is not within five minutes.
    NotFresh,
    /// The library panicked.
    LibraryPanic,
    /// The Hub's checks before the response is read (§1.5): the
    /// `RelayState` is not a key of the Hub's.
    RelayState,
    /// No waiting sign-in of this provider has that key: none, expired,
    /// another provider's, or used already.
    NoRequest,
    /// The browser's cookie of that sign-in is missing or does not match.
    Cookie,
    /// The assertion was used before (check 11).
    Replayed,
    /// A request could not be made: an error of the Hub's.
    Internal,
    /// Another refusal of the library.
    Other,
}

impl Reason {
    /// The reason as the event's `reason` detail.
    pub fn as_str(self) -> &'static str {
        match self {
            Reason::TooLarge => "too_large",
            Reason::NotBase64 => "not_base64",
            Reason::MetadataExpired => "metadata_expired",
            Reason::Tracker => "tracker",
            Reason::Malformed => "malformed",
            Reason::Structure => "structure",
            Reason::Signature => "signature",
            Reason::Algorithm => "algorithm",
            Reason::Issuer => "issuer",
            Reason::Destination => "destination",
            Reason::InResponseTo => "in_response_to",
            Reason::Audience => "audience",
            Reason::Time => "time",
            Reason::Confirmation => "confirmation",
            Reason::Status => "status",
            Reason::NameIdFormat => "name_id_format",
            Reason::OneTimeUse => "one_time_use",
            Reason::Subject => "subject",
            Reason::Username => "username",
            Reason::Groups => "groups",
            Reason::SessionEnded => "session_ended",
            Reason::NotFresh => "not_fresh",
            Reason::LibraryPanic => "library_panic",
            Reason::RelayState => "relay_state",
            Reason::NoRequest => "no_request",
            Reason::Cookie => "cookie",
            Reason::Replayed => "replayed",
            Reason::Internal => "internal",
            Reason::Other => "other",
        }
    }
}

impl fmt::Display for Reason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A refused response. Its text is a fixed reason and, for the log, a fixed
/// detail; never anything from the document.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Refusal {
    pub reason: Reason,
    /// A few fixed words for the log.
    pub detail: &'static str,
}

impl Refusal {
    pub fn new(reason: Reason, detail: &'static str) -> Refusal {
        Refusal { reason, detail }
    }

    pub(super) fn internal(detail: &'static str) -> Refusal {
        Refusal::new(Reason::Internal, detail)
    }

    pub(super) fn metadata_expired() -> Refusal {
        Refusal::new(
            Reason::MetadataExpired,
            "the provider's metadata is past its validUntil",
        )
    }
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "SAML response refused ({}): {}",
            self.reason, self.detail
        )
    }
}

impl std::error::Error for Refusal {}

/// What a checked response says: only values from the signed assertion.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Assertion {
    /// The identity for stage 2a's rules. `auth_time` is `AuthnInstant` in
    /// seconds; it is `None` when the assertion has no authentication
    /// statement.
    pub identity: ExternalIdentity,
    /// The provider's entity id.
    pub issuer: String,
    /// `AuthnInstant`, in milliseconds since the Unix epoch. An assertion
    /// without an authentication statement is refused.
    pub authn_instant: Millis,
    /// `SessionNotOnOrAfter`, if given: the Hub's session ends then at the
    /// latest. Never already passed.
    pub session_not_on_or_after: Option<Millis>,
    /// The assertion's id, to be recorded for the provider (check 11).
    pub assertion_id: String,
    /// The `AuthnRequest` this answers: the tracker's request id, which the
    /// signed bearer confirmation names.
    pub in_response_to: String,
    /// How long the replay record is kept: the earliest of the bearer
    /// confirmation's `NotOnOrAfter`, the conditions' `NotOnOrAfter` and
    /// the sign-in's start plus [`FLOW_LIFE`], plus [`CLOCK_SKEW`]. Neither
    /// the assertion nor the request can be used after that.
    pub replay_until: Millis,
}

/// Base64 as providers send it: with or without padding. Line breaks are
/// taken out before.
const LENIENT: GeneralPurpose = GeneralPurpose::new(
    &base64::alphabet::STANDARD,
    GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent),
);

/// A library error as a reason.
fn refusal_of(e: &::saml::Error) -> Refusal {
    use ::saml::Error as L;
    let detail = super::library_reason(e);
    let reason = match e {
        L::XmlParse(_) | L::Inflate => Reason::Malformed,
        L::SchemaViolation { .. } | L::DecryptFailed { .. } => Reason::Structure,
        L::SignatureVerification { .. }
        | L::SignatureMissing
        | L::DisallowedTransform { .. }
        | L::ReferenceResolution
        | L::IdpTrustRootMismatch
        | L::NoPeerSigningCert => Reason::Signature,
        L::DisallowedAlgorithm { .. } => Reason::Algorithm,
        L::IssuerMismatch { .. } => Reason::Issuer,
        L::DestinationMismatch | L::RecipientMismatch => Reason::Destination,
        L::InResponseToMismatch | L::UnsolicitedNotAllowed => Reason::InResponseTo,
        L::AudienceMismatch => Reason::Audience,
        L::NotYetValid | L::Expired => Reason::Time,
        L::HolderOfKeyConfirmation { .. } => Reason::Confirmation,
        L::StatusNotSuccess { .. } => Reason::Status,
        L::NameIdFormatMismatch { .. } | L::UnsupportedNameIdPolicy { .. } => Reason::NameIdFormat,
        L::OneTimeUseUnenforceable => Reason::OneTimeUse,
        // An encrypted assertion without the `xmlenc` feature, among others.
        L::InvalidConfiguration { .. } => Reason::Structure,
        _ => Reason::Other,
    };
    let detail = match e {
        L::IssuerMismatch { .. } => "the issuer is not the provider",
        L::DestinationMismatch => "the destination is not the assertion consumer address",
        L::RecipientMismatch => "the recipient is not the assertion consumer address",
        L::InResponseToMismatch => "not the answer to the tracked request",
        L::UnsolicitedNotAllowed => "not the answer to a request",
        L::AudienceMismatch => "the audience is not the Hub",
        L::NotYetValid => "not yet valid",
        L::Expired => "expired",
        L::StatusNotSuccess { .. } => "the status is not success",
        L::NameIdFormatMismatch { .. } | L::UnsupportedNameIdPolicy { .. } => {
            "the name id has another format"
        }
        L::OneTimeUseUnenforceable => "OneTimeUse is not supported",
        L::IdpTrustRootMismatch => "the provider's certificates changed since the request",
        _ => detail,
    };
    Refusal::new(reason, detail)
}

impl Setup {
    /// Checks a response received by HTTP-POST: `saml_response` is the
    /// `SAMLResponse` form value (base64), `tracker` the one of the request
    /// it must answer, `now` the Hub's clock.
    ///
    /// The library checks, with the metadata's certificates pinned in the
    /// tracker and a clock difference of [`CLOCK_SKEW`]: the parse (no
    /// document type declaration, a fixed depth), exactly one assertion and
    /// no encrypted one, the signature on the assertion or on the response
    /// (no SHA-1, no key from the document), issuer, `Destination`, bearer
    /// confirmation with `InResponseTo` and `Recipient`, audience, time
    /// bounds and status. Then the Hub: the subject and attributes as
    /// [`Mapping`] says (check 9), `SessionNotOnOrAfter` not passed, and for
    /// a tracker with `ForceAuthn` an `AuthnInstant` within five minutes (check 10).
    /// Check 11, the replay record, is the caller's, with
    /// [`Assertion::assertion_id`], [`Assertion::in_response_to`] and
    /// [`Assertion::replay_until`].
    ///
    /// A panic of the library is a refusal.
    pub fn consume(
        &self,
        saml_response: &[u8],
        tracker: &Tracker,
        now: Millis,
    ) -> Result<Assertion, Refusal> {
        if saml_response.len() > MAX_ENCODED_RESPONSE_BYTES {
            return Err(Refusal::new(Reason::TooLarge, "the response is too large"));
        }
        let compact: Vec<u8> = saml_response
            .iter()
            .copied()
            .filter(|b| !b.is_ascii_whitespace())
            .collect();
        let xml = LENIENT
            .decode(&compact)
            .map_err(|_| Refusal::new(Reason::NotBase64, "the response is not base64"))?;
        if !self.still_valid(now) {
            return Err(Refusal::metadata_expired());
        }
        let at = from_millis(now);
        let login = tracker.open(at).ok_or(Refusal::new(
            Reason::Tracker,
            "the sign-in is unknown or too old",
        ))?;
        let identity = catch_unwind(AssertUnwindSafe(|| {
            super::panics::in_library(|| {
                self.sp.consume_response(ConsumeResponse {
                    idp: &self.idp,
                    peer_crypto_policy: None,
                    saml_response: &xml,
                    binding: SsoResponseBinding::HttpPost,
                    relay_state: None,
                    tracker: Some(&login),
                    expected_destination: &self.acs,
                    now: at,
                    clock_skew: CLOCK_SKEW,
                    // The Hub keeps its own record (check 11).
                    replay_cache: None,
                    replay_mode: ReplayMode::All,
                    holder_of_key_cert: None,
                })
            })
        }))
        .map_err(|_| Refusal::new(Reason::LibraryPanic, "the SAML library panicked"))?
        .map_err(|e| refusal_of(&e))?;

        // A sign-in without its time cannot be judged recent or not, and
        // no provider the Hub serves omits it.
        let Some(authn_instant) = authn_instant(&identity) else {
            return Err(Refusal::new(
                Reason::Structure,
                "the assertion has no authentication statement",
            ));
        };
        let mapped = map_identity(&self.provider, &self.mapping, &identity)?;
        // Text neither database stores (C39), before anything is stored:
        // the assertion id is kept against a replay.
        if mapped.text_problem().is_some() {
            return Err(Refusal::new(
                Reason::Structure,
                "the subject or the email address holds U+0000",
            ));
        }
        if openseat_types::text::indexed_problem(identity.assertion_id()).is_some() {
            return Err(Refusal::new(
                Reason::Structure,
                "the assertion id holds U+0000 or is longer than 1024 bytes",
            ));
        }
        if let Some(end) = identity.session_not_on_or_after()
            && end <= at
        {
            return Err(Refusal::new(
                Reason::SessionEnded,
                "the provider's session has ended",
            ));
        }
        if tracker.force_authn() && !crate::accounts::signed_in_just_now(mapped.auth_time, now) {
            return Err(Refusal::new(
                Reason::NotFresh,
                "a recent sign-in was asked for and the provider's is older",
            ));
        }
        let not_on_or_after = identity
            .not_on_or_after()
            .min(identity.subject_confirmation_not_on_or_after());
        let flow_end = login.issued_at() + FLOW_LIFE;
        Ok(Assertion {
            identity: mapped,
            issuer: self.idp.entity_id.clone(),
            authn_instant: to_millis(authn_instant),
            session_not_on_or_after: identity.session_not_on_or_after().map(to_millis),
            assertion_id: identity.assertion_id().to_owned(),
            in_response_to: login.request_id().to_owned(),
            replay_until: to_millis(not_on_or_after.min(flow_end) + CLOCK_SKEW),
        })
    }
}

/// `AuthnInstant`, if the assertion has an authentication statement. The
/// library gives the assertion's `IssueInstant` when it has none; an
/// authentication statement always has an `AuthnContext`, and the library
/// returns its class or the session index, so with neither the time is not
/// taken as a sign-in time.
fn authn_instant(identity: &Identity) -> Option<SystemTime> {
    (identity.authn_context_class_ref().is_some() || identity.session_index().is_some())
        .then(|| identity.authn_instant())
}

/// Every value of the attributes named `name`, in document order.
fn values<'a>(identity: &'a Identity, name: &str) -> Option<Vec<&'a str>> {
    let mut found = false;
    let mut out = Vec::new();
    for attribute in identity.attributes().iter().filter(|a| a.name == name) {
        found = true;
        out.extend(attribute.values.iter().map(String::as_str));
    }
    found.then_some(out)
}

/// Check 9: the identity the mapping gives, with single values and sizes.
pub(crate) fn map_identity(
    provider: &str,
    mapping: &Mapping,
    identity: &Identity,
) -> Result<ExternalIdentity, Refusal> {
    let subject = match &mapping.subject {
        SubjectSource::NameId => {
            let name_id = identity.name_id();
            if name_id.format != NameIdFormat::Persistent {
                return Err(Refusal::new(
                    Reason::NameIdFormat,
                    "the name id is not persistent",
                ));
            }
            name_id.value.clone()
        }
        SubjectSource::Attribute(name) => match values(identity, name).as_deref() {
            Some([one]) => (*one).to_owned(),
            Some([_, _, ..]) => {
                return Err(Refusal::new(
                    Reason::Subject,
                    "the subject has several values",
                ));
            }
            _ => return Err(Refusal::new(Reason::Subject, "no subject")),
        },
    };
    if subject.is_empty() || subject.len() > MAX_SUBJECT_BYTES {
        return Err(Refusal::new(
            Reason::Subject,
            "the subject is empty or too long",
        ));
    }
    let username = match &mapping.username_attribute {
        None => None,
        Some(name) => match values(identity, name).as_deref() {
            None | Some([]) => None,
            Some([one]) if one.len() > MAX_USERNAME_BYTES => {
                return Err(Refusal::new(Reason::Username, "the user name is too long"));
            }
            Some([one]) => Some((*one).to_owned()).filter(|v| !v.is_empty()),
            Some(_) => {
                return Err(Refusal::new(
                    Reason::Username,
                    "the user name has several values",
                ));
            }
        },
    };
    // E-mail and display name: one value or none.
    let single = |name: &Option<String>, max: usize| {
        let name = name.as_ref()?;
        match values(identity, name).as_deref() {
            Some([one]) if !one.is_empty() && one.len() <= max => Some((*one).to_owned()),
            _ => None,
        }
    };
    let email = single(&mapping.email_attribute, MAX_EMAIL_BYTES);
    let display_name = single(&mapping.display_name_attribute, MAX_DISPLAY_NAME_BYTES);
    let groups = match &mapping.groups_attribute {
        None => None,
        Some(name) => match values(identity, name) {
            None => None,
            Some(all) => {
                if all.len() > MAX_GROUPS {
                    return Err(Refusal::new(Reason::Groups, "too many groups"));
                }
                if all.iter().any(|g| g.len() > MAX_GROUP_BYTES) {
                    return Err(Refusal::new(Reason::Groups, "a group name is too long"));
                }
                Some(
                    all.into_iter()
                        .filter(|g| !g.is_empty())
                        .map(str::to_owned)
                        .collect(),
                )
            }
        },
    };
    let auth_time = authn_instant(identity).map(|at| to_millis(at).div_euclid(1000));
    Ok(ExternalIdentity {
        provider: provider.to_owned(),
        subject,
        display_name,
        username,
        email_verified: mapping.trust_email && email.is_some(),
        email,
        groups,
        auth_time,
    })
}
