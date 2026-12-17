//! The agent's certificate, the Hub's authorities and the check of the
//! Hub's certificate (stage 6, §4 "Who connects to whom"; C27, C51).
//!
//! The agent makes a P-256 key in memory and a self-signed certificate with
//! two URI names, `openseat:instance:<id>` and `openseat:binding:<hex>`: the
//! binding of the one-time value to the certificate's own key (C86,
//! [`binding`]). The value itself is never in the certificate, which any
//! party on the path sees during the handshake. An agent built before 6.4-C
//! carried `openseat:nonce:<value>` instead; [`value_name`] tells the two
//! apart, so that the Hub recognises such an agent before it sends anything.
//! It accepts a Hub certificate only if one of the authorities it holds
//! issued it, it is within its validity, it has the extended key use
//! `clientAuth`, and its installation id equals the agent's. The set of
//! authorities is changed while the agent runs ([`Trust`]).

use hmac::{Hmac, Mac};
use rustls::client::danger::HandshakeSignatureValid;
use rustls::crypto::CryptoProvider;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, UnixTime};
use rustls::server::WebPkiClientVerifier;
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{DigitallySignedStruct, DistinguishedName, RootCertStore, SignatureScheme};
use sha2::{Digest, Sha256};
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime};
use subtle::ConstantTimeEq;
use x509_cert::Certificate;
use x509_cert::der::asn1::ObjectIdentifier;
use x509_cert::der::{Decode, Encode};
use x509_cert::ext::pkix::{ExtendedKeyUsage, SubjectAltName, name::GeneralName};

/// The most authorities an agent holds (a rotation holds two).
pub const MAX_AUTHORITIES: usize = 4;

/// The longest life a Hub certificate may have (§4: short-lived; 24 hours
/// by default). A longer one is refused like any other fault.
pub const MAX_HUB_VALIDITY: Duration = Duration::from_secs(7 * 24 * 3600);

const EKU_CLIENT_AUTH: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.3.6.1.5.5.7.3.2");

pub const URI_INSTANCE: &str = "openseat:instance:";
/// The name an agent built before 6.4-C carried: the one-time value
/// itself. No agent of this release writes it; the Hub reads it only to
/// recognise an older agent (C86).
pub const URI_NONCE: &str = "openseat:nonce:";
/// The name of the binding of the one-time value to the certificate's key
/// (C86): 64 lower-case hexadecimal digits, [`binding`].
pub const URI_BINDING: &str = "openseat:binding:";
/// The label that begins the binding's input, so that the HMAC of a
/// one-time value is never the HMAC of any other input of the system.
pub const BINDING_LABEL: &[u8] = b"openseat-agent-binding-v1";
pub const URI_MEMBER: &str = "openseat:member:";
pub const URI_INSTALLATION: &str = "openseat:installation:";

/// The crypto provider: `ring`, named here and never installed as the
/// process's default.
pub fn provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

/// SHA-256 over the DER of a certificate, in lower-case hex.
pub fn fingerprint(der: &[u8]) -> String {
    let d = Sha256::digest(der);
    d.iter().map(|b| format!("{b:02x}")).collect()
}

/// What the agent proves itself with: made at start, never written.
pub struct AgentIdentity {
    pub cert: CertificateDer<'static>,
    key: Vec<u8>,
    pub fingerprint: String,
}

impl AgentIdentity {
    /// A P-256 ECDSA key and a self-signed certificate, valid for ten
    /// years, with the instance's name and the binding of the one-time
    /// value `value` to the key ([`binding`], C86). It starts five minutes
    /// in the past, so that a Hub whose clock is a little ahead of the
    /// node's does not find it not yet valid.
    pub fn generate(instance: &str, value: &str) -> Result<AgentIdentity, String> {
        AgentIdentity::generate_with(instance, |spki| {
            vec![format!("{URI_BINDING}{}", binding(value, instance, spki))]
        })
    }

    /// As [`AgentIdentity::generate`], with the URI names `names` gives for
    /// the new key's SubjectPublicKeyInfo (DER) beside the instance's
    /// name. The tests use it to stand for a party on the path, or for an
    /// agent built before 6.4-C.
    pub fn generate_with(
        instance: &str,
        names: impl FnOnce(&[u8]) -> Vec<String>,
    ) -> Result<AgentIdentity, String> {
        use rcgen::{
            CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose, Ia5String,
            KeyPair, KeyUsagePurpose, PKCS_ECDSA_P256_SHA256, SanType,
        };
        let uri = |s: String| -> Result<SanType, String> {
            Ok(SanType::URI(
                Ia5String::try_from(s).map_err(|e| format!("a name is not a URI: {e}"))?,
            ))
        };
        let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).map_err(|e| e.to_string())?;
        let mut params = CertificateParams::new(Vec::<String>::new()).map_err(|e| e.to_string())?;
        let mut sans = vec![uri(format!("{URI_INSTANCE}{instance}"))?];
        for n in names(&key.public_key_der()) {
            sans.push(uri(n)?);
        }
        params.subject_alt_names = sans;
        let mut dn = DistinguishedName::new();
        dn.push(DnType::CommonName, "openseat-agent");
        params.distinguished_name = dn;
        params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        let now = time::OffsetDateTime::now_utc();
        params.not_before = now - time::Duration::minutes(5);
        params.not_after = now + time::Duration::days(3650);
        let cert = params.self_signed(&key).map_err(|e| e.to_string())?;
        let der = cert.der().clone();
        Ok(AgentIdentity {
            fingerprint: fingerprint(der.as_ref()),
            cert: der,
            key: key.serialize_der(),
        })
    }

    /// The key, for the TLS configuration.
    pub fn private_key(&self) -> PrivateKeyDer<'static> {
        PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(self.key.clone()))
    }
}

impl Drop for AgentIdentity {
    fn drop(&mut self) {
        zeroize::Zeroize::zeroize(&mut self.key);
    }
}

/// What the agent reads from a certificate.
#[derive(Clone, Debug)]
pub struct CertInfo {
    pub uris: Vec<String>,
    /// The certificate's SubjectPublicKeyInfo, as DER: what a binding is
    /// computed over (C86).
    pub spki: Vec<u8>,
    pub client_auth: bool,
    pub not_before: SystemTime,
    pub not_after: SystemTime,
}

impl CertInfo {
    /// The value of the one URI name that starts with `prefix`; `None`
    /// when there is none or more than one.
    pub fn one(&self, prefix: &str) -> Option<&str> {
        let mut it = self.uris.iter().filter_map(|u| u.strip_prefix(prefix));
        let v = it.next()?;
        if it.next().is_some() {
            return None;
        }
        Some(v)
    }
}

/// Reads a certificate's URI names, key use and validity. It reads; it
/// does not verify.
pub fn cert_info(der: &[u8]) -> Result<CertInfo, String> {
    let cert = Certificate::from_der(der).map_err(|e| format!("not a certificate: {e}"))?;
    let tbs = cert.tbs_certificate();
    let mut uris = Vec::new();
    if let Some((_, san)) = tbs
        .get_extension::<SubjectAltName>()
        .map_err(|e| format!("subject alternative name: {e}"))?
    {
        for n in san.0 {
            if let GeneralName::UniformResourceIdentifier(u) = n {
                uris.push(u.as_str().to_owned());
            }
        }
    }
    let client_auth = match tbs
        .get_extension::<ExtendedKeyUsage>()
        .map_err(|e| format!("extended key usage: {e}"))?
    {
        Some((_, eku)) => eku.0.contains(&EKU_CLIENT_AUTH),
        None => false,
    };
    let spki = tbs
        .subject_public_key_info()
        .to_der()
        .map_err(|e| format!("subject public key info: {e}"))?;
    Ok(CertInfo {
        uris,
        spki,
        client_auth,
        not_before: tbs.validity().not_before.to_system_time(),
        not_after: tbs.validity().not_after.to_system_time(),
    })
}

/// The binding of a one-time value to an agent's key (C86): HMAC-SHA-256
/// keyed with the value's bytes (UTF-8, as the agent's `--nonce` argument
/// gives it), in lower-case hexadecimal (64 digits), over
///
/// ```text
/// BINDING_LABEL                  25 bytes, "openseat-agent-binding-v1"
/// 0x00                           1 byte
/// len(instance)                  4 bytes, unsigned, big-endian
/// instance                       the instance's id, UTF-8
/// len(spki)                      4 bytes, unsigned, big-endian
/// spki                           the certificate's SubjectPublicKeyInfo, DER
/// ```
///
/// The label keeps the value's HMAC apart from any other use of it; the
/// lengths make the input one way of reading only; the instance ties the
/// binding to the name beside it in the certificate.
pub fn binding(value: &str, instance: &str, spki: &[u8]) -> String {
    let mac = binding_mac(value, instance, spki);
    mac.iter().map(|b| format!("{b:02x}")).collect()
}

fn binding_mac(value: &str, instance: &str, spki: &[u8]) -> [u8; 32] {
    // HMAC takes a key of any length.
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(value.as_bytes())
        .unwrap_or_else(|_| unreachable!("HMAC takes a key of any length"));
    let len = |n: usize| u32::try_from(n).unwrap_or(u32::MAX).to_be_bytes();
    mac.update(BINDING_LABEL);
    mac.update(&[0]);
    mac.update(&len(instance.len()));
    mac.update(instance.as_bytes());
    mac.update(&len(spki.len()));
    mac.update(spki);
    mac.finalize().into_bytes().into()
}

/// The fewest hexadecimal digits of a one-time value the Hub accepts as
/// one: the Hub makes 32 (128 bits).
pub const MIN_VALUE_DIGITS: usize = 32;

/// Whether `value` can be a one-time value: at least
/// [`MIN_VALUE_DIGITS`] hexadecimal digits and nothing else. An empty or
/// short value binds nothing and matches nothing.
fn usable_value(value: &str) -> bool {
    value.len() >= MIN_VALUE_DIGITS && value.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Whether `claimed` (the hexadecimal of a certificate's binding name) is
/// the binding of `value` to `spki` for `instance`. Compared in constant
/// time; any other form than 64 lower-case hexadecimal digits is not, and
/// neither is any binding of a value that is not [`usable_value`].
pub fn binding_holds(value: &str, instance: &str, spki: &[u8], claimed: &str) -> bool {
    if !usable_value(value) {
        return false;
    }
    let expected = binding(value, instance, spki);
    claimed.len() == expected.len() && bool::from(expected.as_bytes().ct_eq(claimed.as_bytes()))
}

/// Whether two one-time values are the same, compared in constant time:
/// for the certificate of an agent built before 6.4-C, which carries the
/// value itself. A value that is not [`usable_value`] matches nothing.
pub fn same_value(a: &str, b: &str) -> bool {
    usable_value(a) && bool::from(a.as_bytes().ct_eq(b.as_bytes()))
}

/// What an agent's certificate says of its one-time value (C86).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ValueName<'a> {
    /// One `openseat:binding:` name, and no `openseat:nonce:` name.
    Binding(&'a str),
    /// One `openseat:nonce:` name and no binding: an agent built before
    /// 6.4-C.
    Older(&'a str),
    /// Neither name.
    Missing,
    /// More than one of either, or both.
    Ambiguous,
}

/// Reads the name of the one-time value from a certificate's names.
pub fn value_name(info: &CertInfo) -> ValueName<'_> {
    let bindings: Vec<&str> = info
        .uris
        .iter()
        .filter_map(|u| u.strip_prefix(URI_BINDING))
        .collect();
    let older: Vec<&str> = info
        .uris
        .iter()
        .filter_map(|u| u.strip_prefix(URI_NONCE))
        .collect();
    match (bindings.as_slice(), older.as_slice()) {
        ([b], []) => ValueName::Binding(b),
        ([], [n]) => ValueName::Older(n),
        ([], []) => ValueName::Missing,
        _ => ValueName::Ambiguous,
    }
}

/// An authority: its certificate and the check of a Hub certificate under
/// it.
struct Authority {
    fingerprint: String,
    verifier: Arc<dyn ClientCertVerifier>,
}

/// What dropping an authority did.
#[derive(Debug, PartialEq, Eq)]
pub enum DropOutcome {
    /// It was not held.
    Unknown,
    /// It is the last one, and stays.
    Last,
    Dropped,
}

/// The authorities the agent trusts, changed while it runs (C27).
pub struct Trust {
    list: RwLock<Vec<Authority>>,
    provider: Arc<CryptoProvider>,
}

impl Trust {
    pub fn new(provider: Arc<CryptoProvider>) -> Trust {
        Trust {
            list: RwLock::new(Vec::new()),
            provider,
        }
    }

    /// Adds the authority a PEM text holds. Returns its fingerprint.
    pub fn add_pem(&self, pem: &str) -> Result<String, String> {
        let der = CertificateDer::from_pem_slice(pem.as_bytes())
            .map_err(|e| format!("not a PEM certificate: {e}"))?;
        let fp = fingerprint(der.as_ref());
        let mut roots = RootCertStore::empty();
        roots
            .add(der)
            .map_err(|e| format!("not usable as an authority: {e}"))?;
        let verifier =
            WebPkiClientVerifier::builder_with_provider(Arc::new(roots), self.provider.clone())
                .build()
                .map_err(|e| format!("not usable as an authority: {e}"))?;
        let mut l = self.list.write().unwrap_or_else(|e| e.into_inner());
        if l.iter().any(|a| a.fingerprint == fp) {
            return Ok(fp);
        }
        if l.len() >= MAX_AUTHORITIES {
            return Err(format!(
                "the agent holds {MAX_AUTHORITIES} authorities already"
            ));
        }
        l.push(Authority {
            fingerprint: fp.clone(),
            verifier,
        });
        Ok(fp)
    }

    /// Removes an authority, unless it is the last one; the check and the
    /// removal are one step.
    pub fn drop_authority(&self, fp: &str) -> DropOutcome {
        let mut l = self.list.write().unwrap_or_else(|e| e.into_inner());
        let Some(p) = l.iter().position(|a| a.fingerprint == fp) else {
            return DropOutcome::Unknown;
        };
        if l.len() == 1 {
            return DropOutcome::Last;
        }
        l.remove(p);
        DropOutcome::Dropped
    }

    pub fn holds(&self, fp: &str) -> bool {
        self.list
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|a| a.fingerprint == fp)
    }

    pub fn len(&self) -> usize {
        self.list.read().unwrap_or_else(|e| e.into_inner()).len()
    }

    /// The fingerprints of the authorities held, sorted: what the agent
    /// tells the Hub it trusts, so that the Hub sees one it did not give.
    pub fn fingerprints(&self) -> Vec<String> {
        let mut all: Vec<String> = self
            .list
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|a| a.fingerprint.clone())
            .collect();
        all.sort();
        all
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The fingerprint of the authority that issued the certificate, and
    /// that vouches for it now: the chain, the validity and the signature.
    pub fn issuer_of(&self, end_entity: &CertificateDer<'_>, now: UnixTime) -> Option<String> {
        let l = self.list.read().unwrap_or_else(|e| e.into_inner());
        l.iter()
            .find(|a| a.verifier.verify_client_cert(end_entity, &[], now).is_ok())
            .map(|a| a.fingerprint.clone())
    }
}

/// The server side's check of the Hub's certificate (§4): an authority
/// held now issued it, it is valid, it has `clientAuth`, one member name,
/// and its installation id is the agent's.
#[derive(Debug)]
pub struct HubVerifier {
    trust: Arc<Trust>,
    installation: String,
    provider: Arc<CryptoProvider>,
    no_hints: Vec<DistinguishedName>,
}

impl std::fmt::Debug for Trust {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Trust({} authorities)", self.len())
    }
}

impl HubVerifier {
    pub fn new(
        trust: Arc<Trust>,
        installation: String,
        provider: Arc<CryptoProvider>,
    ) -> HubVerifier {
        HubVerifier {
            trust,
            installation,
            provider,
            no_hints: Vec::new(),
        }
    }
}

fn refuse(why: &str) -> rustls::Error {
    rustls::Error::General(why.to_owned())
}

impl ClientCertVerifier for HubVerifier {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &self.no_hints
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        now: UnixTime,
    ) -> Result<ClientCertVerified, rustls::Error> {
        if !intermediates.is_empty() {
            return Err(refuse(
                "a Hub certificate comes directly from the authority",
            ));
        }
        let info = cert_info(end_entity.as_ref()).map_err(|e| refuse(&e))?;
        if !info.client_auth {
            return Err(refuse("the certificate has no clientAuth key use"));
        }
        match info.not_after.duration_since(info.not_before) {
            Ok(life) if life <= MAX_HUB_VALIDITY => {}
            _ => return Err(refuse("the certificate's validity is longer than 7 days")),
        }
        match info.one(URI_INSTALLATION) {
            Some(i) if i == self.installation => {}
            _ => return Err(refuse("the certificate names another installation")),
        }
        match info.one(URI_MEMBER) {
            Some(m) if !m.is_empty() => {}
            _ => return Err(refuse("the certificate names no one member")),
        }
        if self.trust.issuer_of(end_entity, now).is_none() {
            return Err(rustls::Error::InvalidCertificate(
                rustls::CertificateError::UnknownIssuer,
            ));
        }
        Ok(ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// How long until `t`, zero if it has passed.
pub fn until(t: SystemTime) -> Duration {
    t.duration_since(SystemTime::now())
        .unwrap_or(Duration::ZERO)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// [6.4-C] C86: the certificate names the instance and binds the
    /// one-time value to its own key; the value itself is nowhere in it,
    /// in any name or in any byte.
    #[test]
    fn the_agents_certificate_names_its_instance_and_binds_its_value() {
        let value = "0123456789abcdef0123456789abcdef";
        let id = AgentIdentity::generate("inst-1", value).unwrap();
        let info = cert_info(id.cert.as_ref()).unwrap();
        assert_eq!(info.one(URI_INSTANCE), Some("inst-1"));
        assert_eq!(info.one(URI_NONCE), None, "the older name is not written");
        let ValueName::Binding(b) = value_name(&info) else {
            panic!("no binding: {:?}", info.uris);
        };
        assert_eq!(b.len(), 64);
        assert!(binding_holds(value, "inst-1", &info.spki, b));
        assert!(
            !id.cert
                .as_ref()
                .windows(value.len())
                .any(|w| w == value.as_bytes()),
            "the value is not in the certificate"
        );
        assert!(info.uris.iter().all(|u| !u.contains(value)));
        assert!(info.not_after > SystemTime::now() + Duration::from_secs(86400 * 3600));
        assert_eq!(id.fingerprint.len(), 64);
        let other = AgentIdentity::generate("inst-1", value).unwrap();
        assert_ne!(
            other.fingerprint, id.fingerprint,
            "a key is made at every start"
        );
    }

    /// [6.4-C] The input's layout, pinned by a value computed apart from
    /// this code (HMAC-SHA-256 of the documented bytes).
    #[test]
    fn the_binding_is_the_hmac_of_the_documented_input() {
        let spki: Vec<u8> = (0u8..91).collect();
        assert_eq!(
            binding("0123456789abcdef0123456789abcdef", "inst-1", &spki),
            "7238d517134186788c9c554ab76f48c824a23dc60c155cd433325287acb0d626"
        );
    }

    /// [6.4-C] A binding holds for its value, its instance and its key
    /// only, and only in its own form.
    #[test]
    fn a_binding_holds_for_its_value_instance_and_key_only() {
        let a = AgentIdentity::generate("inst-1", "0123456789abcdef0123456789abcdef").unwrap();
        let b = AgentIdentity::generate("inst-1", "0123456789abcdef0123456789abcdef").unwrap();
        let (ia, ib) = (
            cert_info(a.cert.as_ref()).unwrap(),
            cert_info(b.cert.as_ref()).unwrap(),
        );
        let ValueName::Binding(ba) = value_name(&ia) else {
            panic!()
        };
        assert!(binding_holds(
            "0123456789abcdef0123456789abcdef",
            "inst-1",
            &ia.spki,
            ba
        ));
        assert!(
            !binding_holds("fedcba9876543210fedcba9876543210", "inst-1", &ia.spki, ba),
            "another value"
        );
        assert!(
            !binding_holds("0123456789abcdef0123456789abcdef", "inst-2", &ia.spki, ba),
            "another instance"
        );
        assert!(
            !binding_holds("0123456789abcdef0123456789abcdef", "inst-1", &ib.spki, ba),
            "another key"
        );
        assert!(!binding_holds(
            "0123456789abcdef0123456789abcdef",
            "inst-1",
            &ia.spki,
            &ba.to_uppercase()
        ));
        assert!(!binding_holds(
            "0123456789abcdef0123456789abcdef",
            "inst-1",
            &ia.spki,
            &ba[..63]
        ));
        assert!(!binding_holds(
            "0123456789abcdef0123456789abcdef",
            "inst-1",
            &ia.spki,
            ""
        ));
    }

    /// [6.4-C] The two names, as the Hub reads them: an older agent's,
    /// and none, two or both, which no agent writes.
    #[test]
    fn the_name_of_the_value_is_read_as_a_binding_an_older_one_or_neither() {
        let older = AgentIdentity::generate_with("inst-1", |_| vec![format!("{URI_NONCE}value-a")])
            .unwrap();
        let info = cert_info(older.cert.as_ref()).unwrap();
        assert_eq!(value_name(&info), ValueName::Older("value-a"));
        let none = AgentIdentity::generate_with("inst-1", |_| Vec::new()).unwrap();
        let info = cert_info(none.cert.as_ref()).unwrap();
        assert_eq!(value_name(&info), ValueName::Missing);
        for names in [
            vec![
                format!("{URI_NONCE}a"),
                format!("{URI_BINDING}{}", "0".repeat(64)),
            ],
            vec![format!("{URI_NONCE}a"), format!("{URI_NONCE}b")],
            vec![
                format!("{URI_BINDING}{}", "0".repeat(64)),
                format!("{URI_BINDING}{}", "1".repeat(64)),
            ],
        ] {
            let id = AgentIdentity::generate_with("inst-1", |_| names.clone()).unwrap();
            let info = cert_info(id.cert.as_ref()).unwrap();
            assert_eq!(value_name(&info), ValueName::Ambiguous, "{names:?}");
        }
        let a = "0123456789abcdef0123456789abcdef";
        assert!(same_value(a, a));
        assert!(!same_value(a, "fedcba9876543210fedcba9876543210"));
        assert!(!same_value(a, &format!("{a}0")));
    }

    /// From the review of 6.4-C: a value that is empty, shorter than 32
    /// hexadecimal digits or not hexadecimal binds nothing and matches
    /// nothing, also when the agent made its binding with it.
    #[test]
    fn a_short_or_empty_value_neither_binds_nor_matches() {
        let full = "0123456789abcdef0123456789abcdef";
        for weak in [
            "",
            "0",
            "value-a",
            &full[..31],
            "0123456789abcdef0123456789abcdeg",
        ] {
            let id = AgentIdentity::generate("inst-1", weak).unwrap();
            let info = cert_info(id.cert.as_ref()).unwrap();
            let ValueName::Binding(b) = value_name(&info) else {
                panic!()
            };
            assert!(!binding_holds(weak, "inst-1", &info.spki, b), "{weak:?}");
            assert!(!same_value(weak, weak), "{weak:?}");
        }
        let id = AgentIdentity::generate("inst-1", full).unwrap();
        let info = cert_info(id.cert.as_ref()).unwrap();
        let ValueName::Binding(b) = value_name(&info) else {
            panic!()
        };
        assert!(binding_holds(full, "inst-1", &info.spki, b));
        assert!(same_value(full, full));
    }

    #[test]
    fn a_bad_authority_is_refused() {
        let t = Trust::new(provider());
        assert!(t.add_pem("not pem").is_err());
        assert!(t.is_empty());
    }
}
