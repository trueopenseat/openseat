//! The `Signer` of `openseat-types`: HMAC-SHA-256 with the signing key.
//!
//! A signed value is `<payload>.<tag>`, both parts in base64url without
//! padding, which is safe in a cookie and in a header. The tag covers a
//! format label, the purpose label and the payload.

use crate::keys::KeyBytes;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hmac::{Hmac, Mac};
use openseat_types::ports::{SignPurpose, Signer};
use sha2::Sha256;
use std::fmt;

/// The version of the layout of what is signed. The purpose labels carry a
/// version of their own for the meaning of the payload.
const FORMAT: &[u8] = b"openseat.signed.v1";
const TAG_LEN: usize = 32;
/// The tag in base64url without padding.
const TAG_TEXT_LEN: usize = 43;
/// Longer inputs are refused before any work is done. Signed values travel
/// in cookies and headers, which are far shorter.
const MAX_SIGNED_LEN: usize = 16 * 1024;

/// Signs and verifies with the Hub's signing key.
#[derive(Clone)]
pub struct HmacSigner {
    key: KeyBytes,
}

impl fmt::Debug for HmacSigner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HmacSigner").finish_non_exhaustive()
    }
}

impl HmacSigner {
    pub(crate) fn new(key: KeyBytes) -> Self {
        Self { key }
    }

    fn mac(&self, purpose: SignPurpose, payload: &[u8]) -> Hmac<Sha256> {
        // HMAC takes a key of any length, so this cannot fail.
        let mut mac = Hmac::<Sha256>::new_from_slice(self.key.as_ref())
            .unwrap_or_else(|_| unreachable!("HMAC accepts every key length"));
        // Neither label contains a zero byte, so the three parts cannot run
        // into each other.
        mac.update(FORMAT);
        mac.update(&[0]);
        mac.update(purpose.label().as_bytes());
        mac.update(&[0]);
        mac.update(payload);
        mac
    }
}

impl Signer for HmacSigner {
    fn sign(&self, purpose: SignPurpose, payload: &[u8]) -> String {
        let tag = self.mac(purpose, payload).finalize().into_bytes();
        let mut out = String::with_capacity(payload.len() * 4 / 3 + 4 + TAG_TEXT_LEN);
        URL_SAFE_NO_PAD.encode_string(payload, &mut out);
        out.push('.');
        URL_SAFE_NO_PAD.encode_string(tag, &mut out);
        out
    }

    fn verify(&self, purpose: SignPurpose, signed: &str) -> Option<Vec<u8>> {
        if signed.len() > MAX_SIGNED_LEN {
            return None;
        }
        let (payload_text, tag_text) = signed.split_once('.')?;
        if tag_text.len() != TAG_TEXT_LEN {
            return None;
        }
        // The decoder refuses padding, other alphabets and spare bits, so
        // each value has one text only.
        let payload = URL_SAFE_NO_PAD.decode(payload_text).ok()?;
        let mut tag = [0u8; TAG_LEN];
        if URL_SAFE_NO_PAD.decode_slice(tag_text, &mut tag).ok()? != TAG_LEN {
            return None;
        }
        // Compares in constant time.
        self.mac(purpose, &payload).verify_slice(&tag).ok()?;
        Some(payload)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Keys;

    const PURPOSES: [SignPurpose; 3] = [
        SignPurpose::Routing,
        SignPurpose::Identity,
        SignPurpose::State,
    ];

    fn signer() -> (tempfile::TempDir, HmacSigner) {
        let tmp = tempfile::tempdir().unwrap();
        let s = Keys::load_or_create(tmp.path()).unwrap().signer();
        (tmp, s)
    }

    #[test]
    fn a_signed_value_verifies_and_gives_back_the_payload() {
        let (_tmp, s) = signer();
        for purpose in PURPOSES {
            for payload in [&b""[..], b"a", b"instance=42;exp=1700000000", &[0xff; 1000]] {
                let signed = s.sign(purpose, payload);
                assert_eq!(s.verify(purpose, &signed).as_deref(), Some(payload));
            }
        }
    }

    #[test]
    fn the_text_is_safe_in_a_cookie_and_a_header() {
        let (_tmp, s) = signer();
        let signed = s.sign(SignPurpose::Routing, &(0u8..=255).collect::<Vec<_>>());
        assert!(
            signed
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        );
        assert_eq!(signed.matches('.').count(), 1);
    }

    #[test]
    fn signing_the_same_payload_twice_gives_the_same_text() {
        let (_tmp, s) = signer();
        assert_eq!(
            s.sign(SignPurpose::Identity, b"x"),
            s.sign(SignPurpose::Identity, b"x")
        );
    }

    #[test]
    fn a_value_signed_for_one_purpose_does_not_verify_for_another() {
        let (_tmp, s) = signer();
        let routing = s.sign(SignPurpose::Routing, b"payload");
        let identity = s.sign(SignPurpose::Identity, b"payload");
        assert_ne!(routing, identity);
        assert_eq!(s.verify(SignPurpose::Identity, &routing), None);
        assert_eq!(s.verify(SignPurpose::Routing, &identity), None);
    }

    #[test]
    fn a_change_to_any_character_is_refused() {
        let (_tmp, s) = signer();
        let signed = s.sign(SignPurpose::Routing, b"instance=42");
        for i in 0..signed.len() {
            for replacement in ['A', 'B', '-', '.', '=', ' '] {
                let mut chars: Vec<char> = signed.chars().collect();
                if chars[i] == replacement {
                    continue;
                }
                chars[i] = replacement;
                let bad: String = chars.into_iter().collect();
                assert_eq!(s.verify(SignPurpose::Routing, &bad), None, "{i}: {bad}");
            }
        }
    }

    #[test]
    fn a_truncated_or_extended_value_is_refused() {
        let (_tmp, s) = signer();
        let signed = s.sign(SignPurpose::Routing, b"instance=42");
        for len in 0..signed.len() {
            assert_eq!(s.verify(SignPurpose::Routing, &signed[..len]), None);
            assert_eq!(s.verify(SignPurpose::Routing, &signed[len + 1..]), None);
        }
        for extra in ["A", "=", ".", " ", "\n", ".AAAA", "\0"] {
            assert_eq!(
                s.verify(SignPurpose::Routing, &format!("{signed}{extra}")),
                None
            );
            assert_eq!(
                s.verify(SignPurpose::Routing, &format!("{extra}{signed}")),
                None
            );
        }
    }

    #[test]
    fn another_encoding_of_the_same_bytes_is_refused() {
        let (_tmp, s) = signer();
        // Payloads of 1 and 2 bytes leave spare bits in the last character,
        // and all-ones bytes use the characters that differ between the
        // two base64 alphabets.
        for payload in [&[0xffu8][..], &[0xff, 0xff], &[0xfb, 0xff, 0xbf]] {
            let signed = s.sign(SignPurpose::Identity, payload);
            let (p, t) = signed.split_once('.').unwrap();

            let padded = format!("{p}{}.{t}", "=".repeat((4 - p.len() % 4) % 4));
            if padded != signed {
                assert_eq!(s.verify(SignPurpose::Identity, &padded), None);
            }
            assert_eq!(s.verify(SignPurpose::Identity, &format!("{p}.{t}=")), None);

            let standard = signed.replace('-', "+").replace('_', "/");
            if standard != signed {
                assert_eq!(s.verify(SignPurpose::Identity, &standard), None);
            }

            // Set a spare bit in the last character of the payload.
            if payload.len() % 3 != 0 {
                let mut chars: Vec<u8> = p.bytes().collect();
                let last = chars.last_mut().unwrap();
                const ALPHABET: &[u8] =
                    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
                let at = ALPHABET.iter().position(|c| c == last).unwrap();
                *last = ALPHABET[at | 1];
                let sloppy = format!("{}.{t}", String::from_utf8(chars).unwrap());
                if sloppy != signed {
                    assert_eq!(s.verify(SignPurpose::Identity, &sloppy), None);
                }
            }
        }
        // The tag's last character has spare bits too.
        let signed = s.sign(SignPurpose::Identity, b"x");
        let mut bytes = signed.into_bytes();
        let last = bytes.last_mut().unwrap();
        *last = if *last == b'A' { b'B' } else { *last ^ 0x01 };
        let changed = String::from_utf8(bytes).unwrap();
        assert_eq!(s.verify(SignPurpose::Identity, &changed), None);
    }

    #[test]
    fn the_payload_and_tag_cannot_be_moved_across_the_separator() {
        let (_tmp, s) = signer();
        let signed = s.sign(SignPurpose::Routing, b"abcdef");
        let (p, t) = signed.split_once('.').unwrap();
        assert_eq!(s.verify(SignPurpose::Routing, &format!("{t}.{p}")), None);
        assert_eq!(s.verify(SignPurpose::Routing, &format!("{p}{t}")), None);
        assert_eq!(s.verify(SignPurpose::Routing, &format!("{p}..{t}")), None);
        assert_eq!(s.verify(SignPurpose::Routing, &format!(".{t}")), None);
        assert_eq!(s.verify(SignPurpose::Routing, &format!("{p}.")), None);
    }

    #[test]
    fn a_tag_for_one_payload_does_not_fit_another() {
        let (_tmp, s) = signer();
        let a = s.sign(SignPurpose::Routing, b"instance=1");
        let b = s.sign(SignPurpose::Routing, b"instance=2");
        let forged = format!(
            "{}.{}",
            b.split_once('.').unwrap().0,
            a.split_once('.').unwrap().1
        );
        assert_eq!(s.verify(SignPurpose::Routing, &forged), None);
    }

    #[test]
    fn a_value_signed_with_another_key_is_refused() {
        let (_a, a) = signer();
        let (_b, b) = signer();
        let signed = a.sign(SignPurpose::Routing, b"x");
        assert_eq!(b.verify(SignPurpose::Routing, &signed), None);
    }

    #[test]
    fn a_value_still_verifies_after_the_hub_restarts() {
        let tmp = tempfile::tempdir().unwrap();
        let signed = Keys::load_or_create(tmp.path())
            .unwrap()
            .signer()
            .sign(SignPurpose::Routing, b"x");
        let again = Keys::load_or_create(tmp.path()).unwrap().signer();
        assert_eq!(
            again.verify(SignPurpose::Routing, &signed).as_deref(),
            Some(&b"x"[..])
        );
    }

    #[test]
    fn garbage_and_very_long_input_are_refused() {
        let (_tmp, s) = signer();
        for bad in ["", ".", "..", "a", "a.b", "é.é", "\0.\0", "%2E"] {
            assert_eq!(s.verify(SignPurpose::Routing, bad), None, "{bad:?}");
        }
        let long = s.sign(SignPurpose::Routing, &vec![0u8; MAX_SIGNED_LEN]);
        assert_eq!(s.verify(SignPurpose::Routing, &long), None);
    }

    #[test]
    fn the_signer_can_be_shared_as_the_trait_object_other_crates_take() {
        let (_tmp, s) = signer();
        let shared: std::sync::Arc<dyn Signer> = std::sync::Arc::new(s);
        let signed = shared.sign(SignPurpose::Routing, b"x");
        assert!(shared.verify(SignPurpose::Routing, &signed).is_some());
    }
}
