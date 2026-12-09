//! The certificates listed in `content.certificates`, for custom domains.
//!
//! They are read once, at start. A file that is missing or cannot be used
//! is reported and left out; the Hub starts all the same, and the domains
//! only that file covered are not served.

use openseat_types::config::HubConfig;
use openseat_types::domain::{Match, covers};
use std::path::Path;
use std::sync::Arc;
use tokio_rustls::rustls::crypto::ring;
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer};
use tokio_rustls::rustls::sign::CertifiedKey;

/// One listed certificate that can be used, with the host names it is for.
#[derive(Debug)]
struct Listed {
    /// The DNS names of its subject alternative names, in lower case. A
    /// name may be a wildcard: `*.apps.example.com`.
    names: Vec<String>,
    key: Arc<CertifiedKey>,
}

/// The listed certificates that could be read, and what was wrong with
/// the others.
#[derive(Debug, Default)]
pub struct Certificates {
    listed: Vec<Listed>,
    /// One sentence for each listed certificate that is not used.
    pub problems: Vec<String>,
}

/// A certificate chain and its key, as the listener serves them.
pub fn certified(cert: &Path, key: &Path) -> Result<Arc<CertifiedKey>, String> {
    let chain: Vec<CertificateDer<'static>> = CertificateDer::pem_file_iter(cert)
        .and_then(Iterator::collect)
        .map_err(|e| format!("cannot read the certificate {}: {e}", cert.display()))?;
    if chain.is_empty() {
        return Err(format!(
            "{} holds no certificate; it must be a PEM file with the certificate chain",
            cert.display()
        ));
    }
    let key_der = PrivateKeyDer::from_pem_file(key)
        .map_err(|e| format!("cannot read the private key {}: {e}", key.display()))?;
    let signing = ring::sign::any_supported_type(&key_der)
        .map_err(|e| format!("the private key {} cannot be used: {e}", key.display()))?;
    Ok(Arc::new(CertifiedKey::new(chain, signing)))
}

impl Certificates {
    /// Reads every file of `content.certificates`. It never fails.
    pub fn read(config: &HubConfig) -> Self {
        let mut out = Self::default();
        for files in &config.content.certificates {
            match Self::one(&files.cert, &files.key) {
                Ok(listed) => out.listed.push(listed),
                Err(problem) => out.problems.push(format!(
                    "the certificate {} listed in content.certificates is not used: {problem}",
                    files.cert.display()
                )),
            }
        }
        out
    }

    fn one(cert: &Path, key: &Path) -> Result<Listed, String> {
        let certified = certified(cert, key)?;
        certified
            .keys_match()
            .map_err(|_| format!("the private key {} is not its key", key.display()))?;
        let names = certified
            .end_entity_cert()
            .ok()
            .and_then(|der| dns_names(der.as_ref()))
            .unwrap_or_default();
        if names.is_empty() {
            return Err("it names no host in its subject alternative names".to_owned());
        }
        Ok(Listed {
            names,
            key: certified,
        })
    }

    /// The certificate for a server name: one with the name itself first,
    /// then one with a wildcard that covers it. Among equals, the first
    /// listed.
    pub fn choose(&self, name: &str) -> Option<Arc<CertifiedKey>> {
        let mut best: Option<(Match, &Listed)> = None;
        for listed in &self.listed {
            let Some(found) =
                openseat_types::domain::best_match(listed.names.iter().map(String::as_str), name)
            else {
                continue;
            };
            if best.as_ref().is_none_or(|(b, _)| found < *b) {
                best = Some((found, listed));
            }
        }
        best.map(|(_, listed)| Arc::clone(&listed.key))
    }

    /// Whether a listed certificate covers the name, so that the domain
    /// can be served over TLS.
    pub fn covers(&self, name: &str) -> bool {
        self.listed
            .iter()
            .any(|listed| listed.names.iter().any(|pattern| covers(pattern, name)))
    }

    /// The names of the certificates that are used, for the operator.
    pub fn names(&self) -> Vec<&str> {
        self.listed
            .iter()
            .flat_map(|listed| listed.names.iter().map(String::as_str))
            .collect()
    }
}

/// Whether the certificate in `cert` names `name`: `None` when the file
/// cannot be read that far.
pub fn file_covers(cert: &Path, name: &str) -> Option<bool> {
    let chain: Vec<CertificateDer<'static>> = CertificateDer::pem_file_iter(cert)
        .and_then(Iterator::collect)
        .ok()?;
    let names = dns_names(chain.first()?.as_ref())?;
    Some(names.iter().any(|pattern| covers(pattern, name)))
}

/// One element of DER: its tag, its contents, and what follows it.
fn element(input: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let (&tag, rest) = input.split_first()?;
    let (&first, rest) = rest.split_first()?;
    let (len, rest) = if first < 0x80 {
        (usize::from(first), rest)
    } else {
        let count = usize::from(first & 0x7f);
        if count == 0 || count > 4 || rest.len() < count {
            return None;
        }
        let (bytes, rest) = rest.split_at(count);
        let len = bytes
            .iter()
            .fold(0usize, |len, &b| (len << 8) | usize::from(b));
        (len, rest)
    };
    if rest.len() < len {
        return None;
    }
    let (contents, after) = rest.split_at(len);
    Some((tag, contents, after))
}

/// The elements of a constructed value, in order.
fn elements(mut input: &[u8]) -> impl Iterator<Item = (u8, &[u8])> {
    std::iter::from_fn(move || {
        let (tag, contents, rest) = element(input)?;
        input = rest;
        Some((tag, contents))
    })
}

const SEQUENCE: u8 = 0x30;
const EXTENSIONS: u8 = 0xa3;
const OID: u8 = 0x06;
const OCTET_STRING: u8 = 0x04;
const DNS_NAME: u8 = 0x82;
/// 2.5.29.17, subject alternative name.
const SUBJECT_ALT_NAME: &[u8] = &[0x55, 0x1d, 0x11];

/// The DNS names of an X.509 certificate's subject alternative names, in
/// lower case. `None` when the certificate cannot be read that far.
fn dns_names(der: &[u8]) -> Option<Vec<String>> {
    let (SEQUENCE, certificate, _) = element(der)? else {
        return None;
    };
    let (SEQUENCE, tbs, _) = element(certificate)? else {
        return None;
    };
    let mut names = Vec::new();
    let Some((_, extensions)) = elements(tbs).find(|(tag, _)| *tag == EXTENSIONS) else {
        return Some(names);
    };
    let (SEQUENCE, list, _) = element(extensions)? else {
        return None;
    };
    for (tag, extension) in elements(list) {
        if tag != SEQUENCE {
            continue;
        }
        let mut parts = elements(extension);
        if parts.next() != Some((OID, SUBJECT_ALT_NAME)) {
            continue;
        }
        // An optional `critical` flag comes before the value.
        let Some((_, value)) = parts.find(|(tag, _)| *tag == OCTET_STRING) else {
            continue;
        };
        let (SEQUENCE, general_names, _) = element(value)? else {
            return None;
        };
        for (tag, name) in elements(general_names) {
            if tag == DNS_NAME
                && let Ok(name) = std::str::from_utf8(name)
            {
                names.push(name.to_ascii_lowercase());
            }
        }
    }
    Some(names)
}

#[cfg(test)]
mod tests {
    use super::*;
    use openseat_types::config::CertificateFiles;

    fn write(dir: &Path, stem: &str, names: &[&str]) -> CertificateFiles {
        let made = rcgen::generate_simple_self_signed(
            names.iter().map(|n| (*n).to_owned()).collect::<Vec<_>>(),
        )
        .unwrap();
        let cert = dir.join(format!("{stem}.pem"));
        let key = dir.join(format!("{stem}.key"));
        std::fs::write(&cert, made.cert.pem()).unwrap();
        std::fs::write(&key, made.key_pair.serialize_pem()).unwrap();
        CertificateFiles { cert, key }
    }

    fn config(files: Vec<CertificateFiles>) -> HubConfig {
        let mut config = HubConfig::default();
        config.content.certificates = files;
        config
    }

    #[test]
    fn the_names_of_a_certificate_are_its_subject_alternative_dns_names() {
        let made = rcgen::generate_simple_self_signed(vec![
            "Sales.Example.org".to_owned(),
            "*.apps.example.org".to_owned(),
            "127.0.0.1".to_owned(),
        ])
        .unwrap();
        assert_eq!(
            dns_names(made.cert.der()).unwrap(),
            ["sales.example.org", "*.apps.example.org"]
        );
        assert_eq!(dns_names(b"\x30\x05\x30"), None);
        assert_eq!(dns_names(b""), None);
    }

    #[test]
    fn an_exact_name_is_chosen_before_a_wildcard_and_an_uncovered_name_gets_none() {
        let dir = tempfile::tempdir().unwrap();
        let wild = write(dir.path(), "wild", &["*.apps.example.org"]);
        let exact = write(dir.path(), "exact", &["sales.apps.example.org"]);
        let certs = Certificates::read(&config(vec![wild, exact]));
        assert!(certs.problems.is_empty(), "{:?}", certs.problems);
        let exact_key = Arc::clone(&certs.listed[1].key);
        let wild_key = Arc::clone(&certs.listed[0].key);
        let chosen = certs.choose("sales.apps.example.org").unwrap();
        assert!(Arc::ptr_eq(&chosen, &exact_key));
        let chosen = certs.choose("Other.apps.example.org").unwrap();
        assert!(Arc::ptr_eq(&chosen, &wild_key));
        for none in ["apps.example.org", "a.b.apps.example.org", "example.org"] {
            assert!(certs.choose(none).is_none(), "{none}");
            assert!(!certs.covers(none), "{none}");
        }
        assert!(certs.covers("x.apps.example.org"));
    }

    #[test]
    fn a_missing_or_unfit_certificate_is_reported_and_the_others_are_used() {
        let dir = tempfile::tempdir().unwrap();
        let good = write(dir.path(), "good", &["sales.example.org"]);
        let other = write(dir.path(), "other", &["other.example.org"]);
        let missing = CertificateFiles {
            cert: dir.path().join("missing.pem"),
            key: dir.path().join("missing.key"),
        };
        // A certificate with another certificate's key.
        let mismatched = CertificateFiles {
            cert: good.cert.clone(),
            key: other.key.clone(),
        };
        let certs = Certificates::read(&config(vec![missing, mismatched, good]));
        assert_eq!(certs.problems.len(), 2, "{:?}", certs.problems);
        assert!(certs.problems[0].contains("missing.pem"));
        assert!(certs.problems[1].contains("is not its key"));
        assert!(certs.covers("sales.example.org"));
        assert_eq!(certs.names(), ["sales.example.org"]);
    }
}
