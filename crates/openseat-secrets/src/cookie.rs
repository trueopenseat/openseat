//! Values the Hub keeps in a browser's cookie: sealed with the newest
//! secret-encryption key, bound to what they are for, and readable by the
//! Hub only. Sign-in through a provider and connecting an account both
//! keep their flows this way.

use crate::seal::Sealer;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;

/// The longest cookie value read.
pub const MAX_COOKIE_BYTES: usize = 4096;

/// The cookie value of `plaintext`, sealed for `purpose`. `None` if no key
/// could seal it.
pub fn seal_cookie(sealer: &Sealer, purpose: &[u8], plaintext: &[u8]) -> Option<String> {
    let (key_id, sealed) = sealer.seal(plaintext, purpose).ok()?;
    Some(format!("{key_id}.{}", URL_SAFE_NO_PAD.encode(sealed)))
}

/// The plaintext of a cookie value that [`seal_cookie`] made for the same
/// `purpose`. `None` for anything else.
pub fn open_cookie(sealer: &Sealer, purpose: &[u8], value: &str) -> Option<Vec<u8>> {
    if value.len() > MAX_COOKIE_BYTES {
        return None;
    }
    let (key_id, sealed) = value.split_once('.')?;
    let sealed = URL_SAFE_NO_PAD.decode(sealed).ok()?;
    sealer
        .open(key_id, &sealed, purpose)
        .ok()
        .map(|plain| plain.to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Keys;

    #[test]
    fn a_cookie_opens_for_its_purpose_only() {
        let tmp = tempfile::tempdir().unwrap();
        let sealer = Keys::load_or_create(tmp.path()).unwrap().sealer();
        let value = seal_cookie(&sealer, b"one", b"payload").unwrap();
        assert!(!value.contains("payload"));
        assert_eq!(open_cookie(&sealer, b"one", &value).unwrap(), b"payload");
        assert!(open_cookie(&sealer, b"two", &value).is_none());
        for junk in ["", ".", "1.", "x", &"A".repeat(5000)] {
            assert!(open_cookie(&sealer, b"one", junk).is_none());
        }
    }
}
