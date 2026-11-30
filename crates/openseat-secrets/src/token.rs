//! Random tokens and their stored form. A token is shown once to its owner;
//! the database keeps only its SHA-256.

use crate::error::{Error, Result};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use zeroize::Zeroizing;

/// The random bytes in a token.
pub const TOKEN_BYTES: usize = 32;

/// Fills `buf` with random bytes from the operating system.
pub(crate) fn fill_random(buf: &mut [u8]) -> Result<()> {
    getrandom::fill(buf).map_err(|_| Error::Random)
}

/// A new random value for a token, a session or a state parameter: 32 random
/// bytes as 43 characters of base64url.
pub fn random_token() -> Result<String> {
    let mut bytes = Zeroizing::new([0u8; TOKEN_BYTES]);
    fill_random(bytes.as_mut())?;
    Ok(URL_SAFE_NO_PAD.encode(bytes.as_ref()))
}

/// The form of a token that is stored: its SHA-256 in lower-case hex.
/// A plain hash is enough because a token has 256 random bits.
pub fn token_hash(token: &str) -> String {
    hex(&Sha256::digest(token.as_bytes()))
}

/// Whether `token` is the one whose hash was stored. The time taken does not
/// depend on where the two differ.
pub fn token_hash_matches(token: &str, stored_hash: &str) -> bool {
    let computed = token_hash(token);
    computed.as_bytes().ct_eq(stored_hash.as_bytes()).into()
}

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(DIGITS[usize::from(b >> 4)] as char);
        out.push(DIGITS[usize::from(b & 0x0f)] as char);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn a_token_is_43_characters_safe_in_a_url() {
        let t = random_token().unwrap();
        assert_eq!(t.len(), 43);
        assert!(
            t.chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        );
        assert_eq!(URL_SAFE_NO_PAD.decode(&t).unwrap().len(), TOKEN_BYTES);
    }

    #[test]
    fn tokens_do_not_repeat() {
        let all: HashSet<String> = (0..2000).map(|_| random_token().unwrap()).collect();
        assert_eq!(all.len(), 2000);
    }

    #[test]
    fn the_hash_is_the_sha256_in_lower_case_hex() {
        assert_eq!(
            token_hash("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn only_the_same_token_matches_its_hash() {
        let t = random_token().unwrap();
        let h = token_hash(&t);
        assert!(token_hash_matches(&t, &h));
        assert!(!token_hash_matches(&random_token().unwrap(), &h));
        assert!(!token_hash_matches(&t, &h[..63]));
        assert!(!token_hash_matches(&t, &h.to_uppercase().replace('0', "o")));
        assert!(!token_hash_matches(&t, ""));
        assert!(!token_hash_matches("", &h));
    }
}
