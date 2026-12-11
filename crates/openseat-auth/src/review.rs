//! What reviews need of the authentication crate (D3a3): a secret's value
//! is kept sealed while its review waits, bound to the review it belongs
//! to, so that it opens for that review only.

use crate::Auth;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use openseat_store::repo::Store;
use openseat_types::{Error, ErrorCode, Result};
use zeroize::Zeroizing;

/// How long a finished or expired review stays readable after its time.
pub const KEPT_AFTER_MS: i64 = 60 * 60 * 1000;

fn binding(review: &str) -> Vec<u8> {
    format!("openseat review value v1:{review}").into_bytes()
}

impl<S: Store + Clone + 'static> Auth<S> {
    /// A new, unguessable id for a review.
    pub fn new_review_id(&self) -> Result<String> {
        crate::random_value()
    }

    /// `value` sealed for the review `review`, as text for its row.
    pub fn seal_review_value(&self, review: &str, value: &str) -> Result<String> {
        let (key_id, sealed) = self
            .inner
            .sealer
            .seal(value.as_bytes(), &binding(review))
            .map_err(|e| {
                Error::new(
                    ErrorCode::StorageDatabaseUnavailable,
                    format!("the secret cannot be encrypted ({e}); check the Hub's keys directory"),
                )
            })?;
        Ok(format!("{key_id}.{}", URL_SAFE_NO_PAD.encode(sealed)))
    }

    /// The value [`Auth::seal_review_value`] sealed for `review`; `None` for
    /// anything else.
    pub fn open_review_value(&self, review: &str, sealed: &str) -> Option<Zeroizing<String>> {
        let (key_id, text) = sealed.split_once('.')?;
        let bytes = URL_SAFE_NO_PAD.decode(text).ok()?;
        let plain = self
            .inner
            .sealer
            .open(key_id, &bytes, &binding(review))
            .ok()?;
        String::from_utf8(plain.to_vec()).ok().map(Zeroizing::new)
    }
}
