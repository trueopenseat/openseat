//! The agent's certificate, the Hub's authorities and the check of the
//! Hub's certificate (stage 6, §4 "Who connects to whom"; C27, C51).
//!
//! The agent makes a P-256 key in memory and a self-signed certificate with
//! two URI names, `openseat:instance:<id>` and `openseat:nonce:<value>`.
//! It accepts a Hub certificate only if one of the authorities it holds
//! issued it, it is within its validity, it has the extended key use
//! `clientAuth`, and its installation id equals the agent's. The set of
//! authorities is changed while the agent runs ([`Trust`]).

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
use x509_cert::Certificate;
use x509_cert::der::Decode;
use x509_cert::der::asn1::ObjectIdentifier;
use x509_cert::ext::pkix::{ExtendedKeyUsage, SubjectAltName, name::GeneralName};

/// The most authorities an agent holds (a rotation holds two).
pub const MAX_AUTHORITIES: usize = 4;

/// The longest life a Hub certificate may have (§4: short-lived; 24 hours
/// by default). A longer one is refused like any other fault.
pub const MAX_HUB_VALIDITY: Duration = Duration::from_secs(7 * 24 * 3600);

const EKU_CLIENT_AUTH: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.3.6.1.5.5.7.3.2");

pub const URI_INSTANCE: &str = "openseat:instance:";
pub const URI_NONCE: &str = "openseat:nonce:";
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
    /// years, with the two URI names. It starts five minutes in the past,
    /// so that a Hub whose clock is a little ahead of the node's does not
    /// find it not yet valid.
    pub fn generate(instance: &str, nonce: &str) -> Result<AgentIdentity, String> {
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
        params.subject_alt_names = vec![
            uri(format!("{URI_INSTANCE}{instance}"))?,
            uri(format!("{URI_NONCE}{nonce}"))?,
        ];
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
    Ok(CertInfo {
        uris,
        client_auth,
        not_before: tbs.validity().not_before.to_system_time(),
        not_after: tbs.validity().not_after.to_system_time(),
    })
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

    #[test]
    fn the_agents_certificate_names_its_instance_and_value() {
        let id = AgentIdentity::generate("inst-1", "n0nce").unwrap();
        let info = cert_info(id.cert.as_ref()).unwrap();
        assert_eq!(info.one(URI_INSTANCE), Some("inst-1"));
        assert_eq!(info.one(URI_NONCE), Some("n0nce"));
        assert!(info.not_after > SystemTime::now() + Duration::from_secs(86400 * 3600));
        assert_eq!(id.fingerprint.len(), 64);
        let other = AgentIdentity::generate("inst-1", "n0nce").unwrap();
        assert_ne!(
            other.fingerprint, id.fingerprint,
            "a key is made at every start"
        );
    }

    #[test]
    fn a_bad_authority_is_refused() {
        let t = Trust::new(provider());
        assert!(t.add_pem("not pem").is_err());
        assert!(t.is_empty());
    }
}
