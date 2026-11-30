//! Interfaces that one crate implements for another. The `openseat-hub`
//! binary passes the implementation in, so that neither crate depends on the
//! other.

/// One file of a bundle or of a project directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileEntry {
    /// Relative to the root, with `/` as separator.
    pub path: String,
    pub size: u64,
    /// The permission bits.
    pub mode: u32,
}

/// What a content type may learn about a bundle: its file list and the
/// content of small files. Implemented over an unpacked bundle by the
/// deployer, and over the file list `openseat init` sends by the detect
/// request.
pub trait BundleFacts: Send + Sync {
    fn files(&self) -> &[FileEntry];

    /// The content of a file, or `None` if it is absent, larger than
    /// `max_bytes`, or was not sent.
    fn read(&self, path: &str, max_bytes: u64) -> Option<Vec<u8>>;
}

/// Signs and verifies short texts with the Hub's signing key: routing values
/// and identity tokens. Implemented by `openseat-secrets`.
pub trait Signer: Send + Sync {
    /// Returns the payload with its signature, as text safe for a cookie or
    /// a header.
    fn sign(&self, purpose: SignPurpose, payload: &[u8]) -> String;

    /// Returns the payload if `signed` carries a valid signature for the
    /// same purpose. A value signed for one purpose never verifies for
    /// another.
    fn verify(&self, purpose: SignPurpose, signed: &str) -> Option<Vec<u8>>;
}

/// What a signed value is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SignPurpose {
    /// The routing cookie that keeps a session on its instance.
    Routing,
    /// The identity token an instance receives with a request.
    Identity,
}

impl SignPurpose {
    /// The text mixed into the signature.
    pub const fn label(self) -> &'static str {
        match self {
            SignPurpose::Routing => "openseat.routing.v1",
            SignPurpose::Identity => "openseat.identity.v1",
        }
    }
}
