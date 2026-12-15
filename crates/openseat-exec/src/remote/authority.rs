//! The Hub's authority for the agents, and the certificates it issues
//! (stage 6, piece 6.1-B; §4 "Messages", C27, C51).
//!
//! The authority is a P-256 ECDSA certificate authority among the Hub's
//! keys, shared by its replicas as the other keys are. The Hub's certificate
//! for a connection is issued from it: URI names for the member and the
//! installation, `clientAuth`, and a short life (C51, Q111). An agent trusts
//! one or two authorities; the set below has one that signs and, during a
//! rotation, another that is trusted beside it.

use openseat_agent::pki::{URI_INSTALLATION, URI_MEMBER, fingerprint};
use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose,
    Ia5String, IsCa, KeyPair, KeyUsagePurpose, PKCS_ECDSA_P256_SHA256, SanType,
};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime};
use zeroize::Zeroizing;

/// The life of a Hub certificate by default (Q111).
pub const DEFAULT_CERT_LIFE: Duration = Duration::from_secs(24 * 3600);

/// A Hub certificate starts this long before it is made, so that a clock a
/// little behind the Hub's does not refuse it. The agent refuses a validity
/// longer than 7 days, so [`MAX_CERT_LIFE`] leaves this out of the count.
const SKEW: Duration = Duration::from_secs(60);

/// The longest life [`AuthorityKey::issue`] gives a certificate: 7 days, as
/// the agent allows, less the skew and a margin.
pub const MAX_CERT_LIFE: Duration = Duration::from_secs(7 * 24 * 3600 - 300);

/// What went wrong with a key or a certificate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthorityError(pub String);

impl std::fmt::Display for AuthorityError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for AuthorityError {}

fn err(what: &str, e: impl std::fmt::Display) -> AuthorityError {
    AuthorityError(format!("{what}: {e}"))
}

fn dn(cn: &str) -> DistinguishedName {
    let mut d = DistinguishedName::new();
    d.push(DnType::CommonName, cn);
    d
}

fn uri(s: &str) -> Result<SanType, AuthorityError> {
    Ia5String::try_from(s.to_owned())
        .map(SanType::URI)
        .map_err(|e| err("a name is not ASCII", e))
}

fn authority_params(name: &str) -> Result<CertificateParams, AuthorityError> {
    let mut p = CertificateParams::new(Vec::<String>::new()).map_err(|e| err("params", e))?;
    p.distinguished_name = dn(name);
    p.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    p.key_usages = vec![
        KeyUsagePurpose::KeyCertSign,
        KeyUsagePurpose::CrlSign,
        KeyUsagePurpose::DigitalSignature,
    ];
    Ok(p)
}

/// One authority: its certificate, which agents are given, and its key.
pub struct AuthorityKey {
    name: String,
    cert_pem: String,
    fingerprint: String,
    key_der: Zeroizing<Vec<u8>>,
    key: KeyPair,
    /// The certificate as rcgen wants an issuer: the same name and key. The
    /// agents hold `cert_pem`; this one only names the issuer in what is
    /// signed.
    issuer: rcgen::Certificate,
}

impl std::fmt::Debug for AuthorityKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuthorityKey")
            .field("name", &self.name)
            .field("fingerprint", &self.fingerprint)
            .finish_non_exhaustive()
    }
}

impl AuthorityKey {
    /// Makes an authority with a new key, valid for five years.
    pub fn generate(name: &str) -> Result<AuthorityKey, AuthorityError> {
        let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).map_err(|e| err("a key", e))?;
        let mut p = authority_params(name)?;
        let now = time::OffsetDateTime::now_utc();
        p.not_before = now - time::Duration::hours(1);
        p.not_after = now + time::Duration::days(5 * 365);
        let cert = p
            .self_signed(&key)
            .map_err(|e| err("the authority's certificate", e))?;
        let cert_pem = cert.pem();
        let fingerprint = fingerprint(cert.der().as_ref());
        let key_der = Zeroizing::new(key.serialize_der());
        Ok(AuthorityKey {
            name: name.to_owned(),
            cert_pem,
            fingerprint,
            key_der,
            key,
            issuer: cert,
        })
    }

    /// Takes an authority back from what [`AuthorityKey::parts`] gave: the
    /// name, the certificate as PEM and the key as PKCS#8 DER.
    pub fn restore(
        name: &str,
        cert_pem: &str,
        key_der: &[u8],
    ) -> Result<AuthorityKey, AuthorityError> {
        let key = KeyPair::try_from(key_der).map_err(|e| err("the authority's key", e))?;
        let der = pem_to_der(cert_pem)?;
        let now = time::OffsetDateTime::now_utc();
        let mut p = authority_params(name)?;
        p.not_before = now - time::Duration::hours(1);
        p.not_after = now + time::Duration::days(5 * 365);
        let issuer = p
            .self_signed(&key)
            .map_err(|e| err("the authority's certificate", e))?;
        Ok(AuthorityKey {
            name: name.to_owned(),
            cert_pem: cert_pem.to_owned(),
            fingerprint: fingerprint(&der),
            key_der: Zeroizing::new(key_der.to_vec()),
            key,
            issuer,
        })
    }

    /// What to keep: the name, the certificate as PEM, the key's DER.
    pub fn parts(&self) -> (&str, &str, &[u8]) {
        (&self.name, &self.cert_pem, &self.key_der)
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// The certificate agents are started with and told of.
    pub fn pem(&self) -> &str {
        &self.cert_pem
    }

    /// SHA-256 over the DER certificate, as the agent counts it.
    pub fn fingerprint(&self) -> &str {
        &self.fingerprint
    }

    /// Issues a Hub certificate for a member and the installation.
    pub fn issue(&self, spec: &HubCertSpec) -> Result<HubIdentity, AuthorityError> {
        let life = spec.life.min(MAX_CERT_LIFE);
        let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).map_err(|e| err("a key", e))?;
        let mut p = CertificateParams::new(Vec::<String>::new()).map_err(|e| err("params", e))?;
        p.distinguished_name = dn("openseat-hub");
        p.subject_alt_names = vec![
            uri(&format!("{URI_MEMBER}{}", spec.member))?,
            uri(&format!("{URI_INSTALLATION}{}", spec.installation))?,
        ];
        p.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        p.extended_key_usages = vec![ExtendedKeyUsagePurpose::ClientAuth];
        let now = SystemTime::now();
        let odt = time::OffsetDateTime::now_utc();
        p.not_before = odt - time::Duration::seconds_f64(SKEW.as_secs_f64());
        p.not_after = odt + time::Duration::seconds_f64(life.as_secs_f64());
        let cert = p
            .signed_by(&key, &self.issuer, &self.key)
            .map_err(|e| err("a Hub certificate", e))?;
        Ok(HubIdentity {
            cert: cert.der().clone(),
            key: Zeroizing::new(key.serialize_der()),
            member: spec.member.clone(),
            issued_at: now,
            not_after: now + life,
            authority: self.fingerprint.clone(),
        })
    }
}

fn pem_to_der(pem: &str) -> Result<Vec<u8>, AuthorityError> {
    use base64::Engine;
    let body: String = pem
        .lines()
        .filter(|l| !l.starts_with("-----") && !l.trim().is_empty())
        .collect();
    base64::engine::general_purpose::STANDARD
        .decode(body.trim())
        .map_err(|e| err("a certificate is not PEM", e))
}

/// What a Hub certificate is made for.
#[derive(Clone, Debug)]
pub struct HubCertSpec {
    pub member: String,
    pub installation: String,
    pub life: Duration,
}

/// A Hub certificate and its key, for one connection.
#[derive(Clone)]
pub struct HubIdentity {
    pub cert: CertificateDer<'static>,
    key: Zeroizing<Vec<u8>>,
    pub member: String,
    pub issued_at: SystemTime,
    pub not_after: SystemTime,
    /// The fingerprint of the authority that issued it.
    pub authority: String,
}

impl std::fmt::Debug for HubIdentity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HubIdentity")
            .field("member", &self.member)
            .field("authority", &self.authority)
            .finish_non_exhaustive()
    }
}

impl HubIdentity {
    pub fn private_key(&self) -> PrivateKeyDer<'static> {
        PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(self.key.to_vec()))
    }

    /// The life the certificate had when it was issued.
    pub fn life(&self) -> Duration {
        self.not_after
            .duration_since(self.issued_at)
            .unwrap_or_default()
    }

    /// The moment at which a connection made with it is renewed: two thirds
    /// of its life (C51).
    pub fn renew_at(&self) -> SystemTime {
        self.issued_at + self.life().mul_f64(2.0 / 3.0)
    }
}

/// The authorities the Hub has: one signs, all are trusted by the agents it
/// starts and told (C27).
#[derive(Clone, Debug, Default)]
pub struct AuthoritySet {
    entries: Vec<Arc<AuthorityKey>>,
    signing: usize,
}

impl AuthoritySet {
    /// A set of one authority, which signs.
    pub fn single(key: AuthorityKey) -> AuthoritySet {
        AuthoritySet {
            entries: vec![Arc::new(key)],
            signing: 0,
        }
    }

    /// A set of authorities (oldest first) of which `signing` signs. Empty
    /// or out of range gives `None`.
    pub fn new(entries: Vec<AuthorityKey>, signing: usize) -> Option<AuthoritySet> {
        (signing < entries.len()).then(|| AuthoritySet {
            entries: entries.into_iter().map(Arc::new).collect(),
            signing,
        })
    }

    pub fn signing(&self) -> &Arc<AuthorityKey> {
        &self.entries[self.signing]
    }

    pub fn entries(&self) -> &[Arc<AuthorityKey>] {
        &self.entries
    }

    pub fn signing_index(&self) -> usize {
        self.signing
    }

    /// The certificates of every authority, as PEM: what a new pod is
    /// started with.
    pub fn pems(&self) -> Vec<String> {
        self.entries.iter().map(|a| a.pem().to_owned()).collect()
    }

    pub fn fingerprints(&self) -> Vec<String> {
        self.entries
            .iter()
            .map(|a| a.fingerprint().to_owned())
            .collect()
    }

    /// The fingerprint of the authority whose certificate is this PEM.
    pub fn fingerprint_of_pem(&self, pem: &str) -> Option<String> {
        self.entries
            .iter()
            .find(|k| k.pem() == pem)
            .map(|k| k.fingerprint().to_owned())
    }

    pub fn find(&self, fingerprint: &str) -> Option<&Arc<AuthorityKey>> {
        self.entries.iter().find(|a| a.fingerprint() == fingerprint)
    }

    /// The set with `key` added, not signing.
    #[must_use]
    pub fn with(&self, key: AuthorityKey) -> AuthoritySet {
        let mut next = self.clone();
        next.entries.push(Arc::new(key));
        next
    }

    /// The set in which the authority `fingerprint` signs, if it is here.
    pub fn signing_with(&self, fingerprint: &str) -> Option<AuthoritySet> {
        let at = self
            .entries
            .iter()
            .position(|a| a.fingerprint() == fingerprint)?;
        Some(AuthoritySet {
            entries: self.entries.clone(),
            signing: at,
        })
    }

    /// The set without every authority but the signing one.
    #[must_use]
    pub fn only_signing(&self) -> AuthoritySet {
        AuthoritySet::single_arc(self.signing().clone())
    }

    fn single_arc(key: Arc<AuthorityKey>) -> AuthoritySet {
        AuthoritySet {
            entries: vec![key],
            signing: 0,
        }
    }
}

/// The authorities, shared by the Hub's parts and changed by a rotation.
#[derive(Clone, Debug)]
pub struct Authorities(Arc<RwLock<AuthoritySet>>);

impl Authorities {
    pub fn new(set: AuthoritySet) -> Authorities {
        Authorities(Arc::new(RwLock::new(set)))
    }

    pub fn get(&self) -> AuthoritySet {
        self.0.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn set(&self, set: AuthoritySet) {
        *self.0.write().unwrap_or_else(|e| e.into_inner()) = set;
    }
}

/// Issues the Hub's certificates: for one member of one installation, from
/// the signing authority, with a life.
#[derive(Clone, Debug)]
pub struct HubCredentials {
    authorities: Authorities,
    member: String,
    installation: String,
    life: Duration,
}

impl HubCredentials {
    pub fn new(
        authorities: Authorities,
        member: &str,
        installation: &str,
        life: Duration,
    ) -> HubCredentials {
        HubCredentials {
            authorities,
            member: member.to_owned(),
            installation: installation.to_owned(),
            life,
        }
    }

    pub fn member(&self) -> &str {
        &self.member
    }

    pub fn installation(&self) -> &str {
        &self.installation
    }

    pub fn authorities(&self) -> &Authorities {
        &self.authorities
    }

    /// A new certificate from the signing authority, for a new connection.
    pub fn issue(&self) -> Result<Arc<HubIdentity>, AuthorityError> {
        let set = self.authorities.get();
        set.signing()
            .issue(&HubCertSpec {
                member: self.member.clone(),
                installation: self.installation.clone(),
                life: self.life,
            })
            .map(Arc::new)
    }
}
