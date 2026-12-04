//! Reading the identity provider's metadata file (§1.3, §1.8).

use super::{
    Mapping, ServiceProviderAddresses, Setup, SubjectSource, from_millis, library_reason,
    service_provider,
};
use ::saml::xml::parse::XmlLimits;
use ::saml::{Binding, EntitiesDescriptor, IdpDescriptor};
use openseat_store::model::Millis;
use std::fmt;
use std::time::SystemTime;

/// The largest metadata file read. One provider's metadata with a few
/// certificates is a few kilobytes; federation aggregates are not read.
pub const MAX_METADATA_BYTES: usize = 1024 * 1024;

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

impl Setup {
    /// Reads a provider's metadata file and configures the Hub as its
    /// service provider. Refused: a file larger than
    /// [`MAX_METADATA_BYTES`]; one the library cannot read; one with more or
    /// fewer than one identity provider (counted by the Hub, since the
    /// library takes the first of several); one without a signing
    /// certificate or a sign-on address with the HTTP-Redirect binding; one
    /// whose `validUntil` is not later than `now`.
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
        if idp.sso_endpoint(Binding::HttpRedirect).is_none() {
            return Err(MetadataError::NoRedirectSignOn);
        }
        let valid_until: Option<SystemTime> = [all.valid_until, idp.valid_until]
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
    use super::idp_start_tags;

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
