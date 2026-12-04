//! Reading the identity provider's metadata file (§1.3, §1.8).

use super::{
    Mapping, ServiceProviderAddresses, Setup, SubjectSource, from_millis, library_reason,
    service_provider,
};
use ::saml::xml::parse::XmlLimits;
use ::saml::{Binding, EntitiesDescriptor, IdpDescriptor, PublicKeyAlgorithm, X509Certificate};
use openseat_store::model::Millis;
use std::fmt;
use std::time::SystemTime;

/// The largest metadata file read. One provider's metadata with a few
/// certificates is a few kilobytes; federation aggregates are not read.
pub const MAX_METADATA_BYTES: usize = 1024 * 1024;
/// The smallest RSA signing key accepted, in bits.
pub const MIN_RSA_BITS: usize = 2048;

/// Why a metadata file does not configure a provider. For the operator:
/// the provider is disabled with this message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MetadataError {
    /// More than [`MAX_METADATA_BYTES`].
    TooLarge,
    /// Not UTF-8, not well-formed, a document type declaration, beyond the
    /// parser's limits, or not SAML metadata. The library's fixed text.
    Malformed(&'static str),
    /// Not exactly one identity provider (`IDPSSODescriptor`); the number
    /// found.
    IdentityProviders(usize),
    /// No certificate with use `signing` or without a use.
    NoSigningCertificate,
    /// No single sign-on address with the HTTP-Redirect binding.
    NoRedirectSignOn,
    /// `validUntil` is not later than now.
    Expired,
    /// A `validUntil` that is not a date and time.
    BadValidUntil,
    /// An RSA signing key shorter than [`MIN_RSA_BITS`]; its length, or 0
    /// when it could not be read.
    WeakKey(usize),
    /// The Hub's own addresses are not usable as the service provider's.
    ServiceProvider(&'static str),
}

impl fmt::Display for MetadataError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MetadataError::TooLarge => write!(
                f,
                "the metadata file is larger than {MAX_METADATA_BYTES} bytes"
            ),
            MetadataError::Malformed(why) => write!(f, "the metadata file cannot be read: {why}"),
            MetadataError::IdentityProviders(n) => write!(
                f,
                "the metadata file must describe exactly one identity provider \
                 (one IDPSSODescriptor); it has {n}"
            ),
            MetadataError::NoSigningCertificate => {
                f.write_str("the identity provider's metadata has no signing certificate")
            }
            MetadataError::NoRedirectSignOn => f.write_str(
                "the identity provider's metadata has no SingleSignOnService with the \
                 HTTP-Redirect binding",
            ),
            MetadataError::Expired => {
                f.write_str("the identity provider's metadata is past its validUntil")
            }
            MetadataError::BadValidUntil => {
                f.write_str("the metadata file has a validUntil that is not a date and time")
            }
            MetadataError::WeakKey(0) => f.write_str(
                "a signing certificate of the metadata has an RSA key that cannot be read",
            ),
            MetadataError::WeakKey(bits) => write!(
                f,
                "a signing certificate of the metadata has an RSA key of {bits} bits; at least \
                 {MIN_RSA_BITS} are needed"
            ),
            MetadataError::ServiceProvider(why) => {
                write!(f, "the Hub's SAML addresses are not usable: {why}")
            }
        }
    }
}

impl std::error::Error for MetadataError {}

/// How many start tags named `IDPSSODescriptor`, with or without a prefix,
/// the text has. Counted on the bytes, not through a parser: a count that is
/// too high refuses a file, which is the safe side, and no XML construct the
/// library accepts can hide a start tag from it (the library refuses
/// document type declarations, so no entity can make one).
fn idp_start_tags(xml: &[u8]) -> usize {
    const NAME: &[u8] = b"IDPSSODescriptor";
    let mut count = 0;
    for (at, _) in xml.iter().enumerate().filter(|&(_, &b)| b == b'<') {
        let Some(tag) = xml.get(at + 1..) else { break };
        // The qualified name runs to whitespace, `>` or `/`.
        let end = tag
            .iter()
            .position(|b| b.is_ascii_whitespace() || *b == b'>' || *b == b'/')
            .unwrap_or(tag.len());
        let Some(name) = tag.get(..end) else { continue };
        let local = name
            .iter()
            .rposition(|b| *b == b':')
            .and_then(|colon| name.get(colon + 1..))
            .unwrap_or(name);
        if local == NAME {
            count += 1;
        }
    }
    count
}

/// The earliest of every `validUntil` attribute in the text: of the root,
/// of every `EntitiesDescriptor` and `EntityDescriptor` around the
/// identity provider, and of its role. Read on the bytes, as
/// [`idp_start_tags`] counts: an attribute elsewhere, even in a comment,
/// only makes the end earlier, which is the safe side.
fn earliest_valid_until(xml: &[u8]) -> Result<Option<SystemTime>, MetadataError> {
    const NAME: &[u8] = b"validUntil";
    let mut earliest: Option<SystemTime> = None;
    let mut at = 0;
    while let Some(found) = xml
        .get(at..)
        .and_then(|rest| rest.windows(NAME.len()).position(|w| w == NAME))
    {
        let start = at + found;
        at = start + NAME.len();
        // An attribute name stands after whitespace or a prefix's `:`.
        let before = start.checked_sub(1).and_then(|i| xml.get(i));
        if !before.is_some_and(|b| b.is_ascii_whitespace() || *b == b':') {
            continue;
        }
        let mut rest = xml.get(at..).unwrap_or_default();
        while let [b, tail @ ..] = rest
            && b.is_ascii_whitespace()
        {
            rest = tail;
        }
        let [b'=', tail @ ..] = rest else { continue };
        rest = tail;
        while let [b, tail @ ..] = rest
            && b.is_ascii_whitespace()
        {
            rest = tail;
        }
        let [quote @ (b'"' | b'\''), tail @ ..] = rest else {
            return Err(MetadataError::BadValidUntil);
        };
        let end = tail
            .iter()
            .position(|b| b == quote)
            .ok_or(MetadataError::BadValidUntil)?;
        let value = std::str::from_utf8(tail.get(..end).unwrap_or_default())
            .map_err(|_| MetadataError::BadValidUntil)?;
        let when = ::saml::time::parse_xs_datetime(value.trim())
            .map_err(|_| MetadataError::BadValidUntil)?;
        earliest = Some(earliest.map_or(when, |e| e.min(when)));
    }
    Ok(earliest)
}

/// The length in bits of the modulus of an RSA `SubjectPublicKeyInfo`, read
/// from its DER: `SEQUENCE { AlgorithmIdentifier, BIT STRING { SEQUENCE {
/// INTEGER modulus, INTEGER exponent } } }`. `None` for anything else.
fn rsa_modulus_bits(spki: &[u8]) -> Option<usize> {
    /// One element: its tag, its content, and what follows it.
    fn element(der: &[u8]) -> Option<(u8, &[u8], &[u8])> {
        let (&tag, rest) = der.split_first()?;
        let (&first, rest) = rest.split_first()?;
        let (len, rest) = if first < 0x80 {
            (usize::from(first), rest)
        } else {
            let count = usize::from(first & 0x7f);
            if count == 0 || count > 4 {
                return None;
            }
            let (bytes, rest) = rest.split_at_checked(count)?;
            let len = bytes
                .iter()
                .fold(0usize, |len, b| (len << 8) | usize::from(*b));
            (len, rest)
        };
        let (content, after) = rest.split_at_checked(len)?;
        Some((tag, content, after))
    }
    let (0x30, info, _) = element(spki)? else {
        return None;
    };
    let (0x30, _, after_algorithm) = element(info)? else {
        return None;
    };
    let (0x03, bits, _) = element(after_algorithm)? else {
        return None;
    };
    let (&0, key) = bits.split_first()? else {
        return None;
    };
    let (0x30, key, _) = element(key)? else {
        return None;
    };
    let (0x02, modulus, _) = element(key)? else {
        return None;
    };
    let first = modulus.iter().position(|b| *b != 0)?;
    let significant = modulus.get(first..)?;
    let top = significant.first()?;
    Some((significant.len() - 1) * 8 + (8 - top.leading_zeros() as usize))
}

/// Refuses an RSA signing key shorter than [`MIN_RSA_BITS`]. ECDSA keys
/// are of the curves the library accepts, all strong enough.
fn check_key_sizes(certificates: &[X509Certificate]) -> Result<(), MetadataError> {
    for certificate in certificates {
        if certificate.public_key().algorithm_family() != PublicKeyAlgorithm::Rsa {
            continue;
        }
        match rsa_modulus_bits(certificate.subject_public_key_info_der()) {
            Some(bits) if bits >= MIN_RSA_BITS => {}
            Some(bits) => return Err(MetadataError::WeakKey(bits)),
            None => return Err(MetadataError::WeakKey(0)),
        }
    }
    Ok(())
}

impl Setup {
    /// Reads a provider's metadata file and configures the Hub as its
    /// service provider. Refused: a file larger than
    /// [`MAX_METADATA_BYTES`]; one the library cannot read; one with more or
    /// fewer than one identity provider (counted by the Hub, since the
    /// library takes the first of several); one without a signing
    /// certificate or a sign-on address with the HTTP-Redirect binding; one
    /// whose earliest `validUntil`, anywhere in the file, is not later than
    /// `now`; one with an RSA signing key shorter than [`MIN_RSA_BITS`].
    ///
    /// Every certificate with use `signing` or without a use may sign, for
    /// rollover; their validity dates are not read, as SAML providers sign
    /// with self-signed certificates whatever their dates.
    pub fn from_metadata(
        provider: &str,
        metadata: &[u8],
        sp: &ServiceProviderAddresses,
        mapping: Mapping,
        now: Millis,
    ) -> Result<Setup, MetadataError> {
        if metadata.len() > MAX_METADATA_BYTES {
            return Err(MetadataError::TooLarge);
        }
        let tags = idp_start_tags(metadata);
        if tags != 1 {
            return Err(MetadataError::IdentityProviders(tags));
        }
        let all = EntitiesDescriptor::from_metadata_xml_with_limits(metadata, XmlLimits::default())
            .map_err(|e| MetadataError::Malformed(library_reason(&e)))?;
        let idps: Vec<&IdpDescriptor> = all.iter_idps().collect();
        let [listed] = idps.as_slice() else {
            return Err(MetadataError::IdentityProviders(idps.len()));
        };
        let idp = IdpDescriptor::from_metadata_xml(metadata)
            .map_err(|e| MetadataError::Malformed(library_reason(&e)))?;
        if idp.entity_id != listed.entity_id {
            return Err(MetadataError::IdentityProviders(2));
        }
        if idp.signing_certs.is_empty() {
            return Err(MetadataError::NoSigningCertificate);
        }
        check_key_sizes(&idp.signing_certs)?;
        if idp.sso_endpoint(Binding::HttpRedirect).is_none() {
            return Err(MetadataError::NoRedirectSignOn);
        }
        // The library reads the root's and the role's; the Hub takes every
        // one in the file, those of the descriptors around the role too.
        let valid_until: Option<SystemTime> = [
            all.valid_until,
            idp.valid_until,
            earliest_valid_until(metadata)?,
        ]
        .into_iter()
        .flatten()
        .min();
        if valid_until.is_some_and(|end| end <= from_millis(now)) {
            return Err(MetadataError::Expired);
        }
        let persistent = mapping.subject == SubjectSource::NameId;
        let consumer = service_provider(sp, persistent, false)
            .map_err(|e| MetadataError::ServiceProvider(library_reason(&e)))?;
        Ok(Setup {
            provider: provider.to_owned(),
            sp: consumer,
            idp,
            acs: sp.acs.clone(),
            mapping,
            valid_until,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{earliest_valid_until, idp_start_tags, rsa_modulus_bits};
    use std::time::{Duration, UNIX_EPOCH};

    #[test]
    fn every_valid_until_in_the_text_counts() {
        let at = |s: u64| Some(UNIX_EPOCH + Duration::from_secs(s));
        assert_eq!(earliest_valid_until(b"<a b='1'/>").unwrap(), None);
        assert_eq!(
            earliest_valid_until(
                b"<md:EntitiesDescriptor validUntil=\"2030-01-01T00:00:00Z\">\
                  <md:EntityDescriptor  validUntil = '2029-01-01T00:00:00Z'>\
                  <md:IDPSSODescriptor validUntil=\"2031-01-01T00:00:00Z\"/>"
            )
            .unwrap(),
            at(1_861_920_000)
        );
        // A prefixed attribute counts; a longer name does not.
        assert_eq!(
            earliest_valid_until(b"<a x:validUntil=\"2029-01-01T00:00:00Z\" notvalidUntil='x'/>")
                .unwrap(),
            at(1_861_920_000)
        );
        assert!(earliest_valid_until(b"<a validUntil=\"tomorrow\"/>").is_err());
        assert!(earliest_valid_until(b"<a validUntil=2029/>").is_err());
        assert!(earliest_valid_until(b"<a validUntil=\"2029").is_err());
    }

    #[test]
    fn the_length_of_an_rsa_key_is_read_from_its_der() {
        // SEQUENCE { SEQUENCE {}, BIT STRING { 0, SEQUENCE { INTEGER, INTEGER } } }
        let spki = |modulus: &[u8]| {
            let mut key = vec![0x02, u8::try_from(modulus.len()).unwrap()];
            key.extend_from_slice(modulus);
            key.extend_from_slice(&[0x02, 0x01, 0x03]);
            let mut rsa = vec![0x30, u8::try_from(key.len()).unwrap()];
            rsa.extend(key);
            let mut bits = vec![0x03, u8::try_from(rsa.len() + 1).unwrap(), 0];
            bits.extend(rsa);
            let mut info = vec![0x30, 0x00];
            info.extend(bits);
            let mut out = vec![0x30, u8::try_from(info.len()).unwrap()];
            out.extend(info);
            out
        };
        assert_eq!(rsa_modulus_bits(&spki(&[0x00, 0x80, 0x01])), Some(16));
        assert_eq!(rsa_modulus_bits(&spki(&[0x01, 0xff])), Some(9));
        assert_eq!(rsa_modulus_bits(&spki(&[0x00])), None);
        assert_eq!(rsa_modulus_bits(&[0x30, 0x05, 0x00]), None);
        assert_eq!(rsa_modulus_bits(&[]), None);
    }

    #[test]
    fn start_tags_are_counted_with_and_without_a_prefix() {
        assert_eq!(idp_start_tags(b"<a><md:IDPSSODescriptor x='1'>"), 1);
        assert_eq!(idp_start_tags(b"<IDPSSODescriptor/><IDPSSODescriptor>"), 2);
        assert_eq!(
            idp_start_tags(b"<x:IDPSSODescriptor\n/></x:IDPSSODescriptor>"),
            1
        );
        assert_eq!(idp_start_tags(b"<IDPSSODescriptorX/><SPSSODescriptor/>"), 0);
        // A comment is counted as well: the safe side.
        assert_eq!(idp_start_tags(b"<!-- <md:IDPSSODescriptor> -->"), 1);
        assert_eq!(idp_start_tags(b"<"), 0);
    }
}
