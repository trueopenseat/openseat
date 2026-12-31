//! Secret values at rest: XChaCha20-Poly1305 with a random nonce. The store
//! keeps the id of the key next to the sealed bytes, so that a key can be
//! replaced by adding a new one.

use crate::error::{Error, Result};
use crate::keys::KeyBytes;
use crate::token::fill_random;
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{Key, XChaCha20Poly1305, XNonce};
use std::collections::BTreeMap;
use std::fmt;
use zeroize::Zeroizing;

/// The first byte of every sealed value. A change of cipher or layout takes
/// a new number.
const FORMAT: u8 = 1;
const NONCE_LEN: usize = 24;
const TAG_LEN: usize = 16;
/// Mixed into what is authenticated, so that a value sealed here opens
/// nowhere else the same keys might be used.
const CONTEXT: &[u8] = b"openseat.secret.v1";

/// Seals with the newest secret-encryption key and opens with any present.
#[derive(Clone)]
pub struct Sealer {
    keys: BTreeMap<u32, KeyBytes>,
}

impl fmt::Debug for Sealer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Sealer")
            .field("key_ids", &self.keys.keys().collect::<Vec<_>>())
            .finish_non_exhaustive()
    }
}

impl Sealer {
    pub(crate) fn new(keys: BTreeMap<u32, KeyBytes>) -> Self {
        Self { keys }
    }

    /// Seals `plaintext` with the newest key. Returns the key's id and the
    /// sealed bytes, for the columns `key_id` and `ciphertext`.
    ///
    /// `associated_data` says where the value belongs (see
    /// [`secret_binding`]); the value opens only with the same bytes.
    pub fn seal(&self, plaintext: &[u8], associated_data: &[u8]) -> Result<(String, Vec<u8>)> {
        let (id, key) = self
            .keys
            .iter()
            .next_back()
            .ok_or(Error::UnknownKey { key_id: "1".into() })?;
        let key_id = id.to_string();
        let mut nonce = [0u8; NONCE_LEN];
        fill_random(&mut nonce)?;
        let aad = authenticated(&key_id, associated_data);
        let sealed = cipher(key)
            .encrypt(
                XNonce::from_slice(&nonce),
                Payload {
                    msg: plaintext,
                    aad: &aad,
                },
            )
            .map_err(|_| Error::NotOpened)?;
        let mut out = Vec::with_capacity(1 + NONCE_LEN + sealed.len());
        out.push(FORMAT);
        out.extend_from_slice(&nonce);
        out.extend_from_slice(&sealed);
        Ok((key_id, out))
    }

    /// Opens a value sealed by [`Sealer::seal`]. Fails if the key is not
    /// present, if any byte was changed, or if `associated_data` is not what
    /// the value was sealed with. The plaintext is wiped when dropped.
    pub fn open(
        &self,
        key_id: &str,
        ciphertext: &[u8],
        associated_data: &[u8],
    ) -> Result<Zeroizing<Vec<u8>>> {
        let unknown = || Error::UnknownKey {
            key_id: key_id.chars().take(16).collect(),
        };
        let id: u32 = key_id.parse().map_err(|_| unknown())?;
        // "01" and "+1" parse too, but are not ids this crate writes.
        if id.to_string() != key_id {
            return Err(unknown());
        }
        let key = self.keys.get(&id).ok_or_else(unknown)?;
        if ciphertext.len() < 1 + NONCE_LEN + TAG_LEN || ciphertext[0] != FORMAT {
            return Err(Error::NotOpened);
        }
        let (nonce, sealed) = ciphertext[1..].split_at(NONCE_LEN);
        let aad = authenticated(key_id, associated_data);
        cipher(key)
            .decrypt(
                XNonce::from_slice(nonce),
                Payload {
                    msg: sealed,
                    aad: &aad,
                },
            )
            .map(Zeroizing::new)
            .map_err(|_| Error::NotOpened)
    }

    /// The id of the key that seals new values. A stored value with another
    /// id is due for sealing again.
    pub fn current_key_id(&self) -> String {
        self.keys
            .keys()
            .next_back()
            .map(u32::to_string)
            .unwrap_or_default()
    }
}

fn cipher(key: &KeyBytes) -> XChaCha20Poly1305 {
    XChaCha20Poly1305::new(Key::from_slice(key.as_ref()))
}

/// What is authenticated with a value: the context, the key id and the
/// caller's bytes. The first two cannot contain a zero byte, so the three
/// parts cannot run into each other.
fn authenticated(key_id: &str, associated_data: &[u8]) -> Vec<u8> {
    let mut aad = Vec::with_capacity(CONTEXT.len() + key_id.len() + associated_data.len() + 2);
    aad.extend_from_slice(CONTEXT);
    aad.push(0);
    aad.extend_from_slice(key_id.as_bytes());
    aad.push(0);
    aad.extend_from_slice(associated_data);
    aad
}

/// The associated data of a space's secret: the space id and the secret's
/// name, each with its length, so that ("ab", "c") and ("a", "bc") differ.
/// A sealed value copied to another space or another name does not open.
pub fn secret_binding(space_id: &str, name: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(space_id.len() + name.len() + 16);
    for part in [space_id, name] {
        out.extend_from_slice(&(part.len() as u64).to_be_bytes());
        out.extend_from_slice(part.as_bytes());
    }
    out
}

/// The table of the values the Hub makes for spaces, as their binding names
/// it.
pub const GENERATED_TABLE: &str = "space_generated_values";

/// The associated data of a value the Hub made for a space: the
/// [`row_binding`] of its table, with the space's id for the row and the
/// value's name for the column. A sealed value copied to another space,
/// another name or into the table of secrets does not open, nor does a
/// secret copied here: [`secret_binding`] begins with a length, which is
/// never the text that begins a [`row_binding`].
pub fn generated_value_binding(space_id: &str, name: &str) -> Vec<u8> {
    row_binding(GENERATED_TABLE, space_id, name)
}

/// The associated data of a value sealed into a column of a row: the
/// table, the row's id and the column, each with its length. A ciphertext
/// copied to another row, another column or another table does not open,
/// so someone able to write to the database cannot have one user's token
/// delivered as another's.
pub fn row_binding(table: &str, row_id: &str, column: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(table.len() + row_id.len() + column.len() + 32);
    out.extend_from_slice(b"row\0");
    for part in [table, row_id, column] {
        out.extend_from_slice(&(part.len() as u64).to_be_bytes());
        out.extend_from_slice(part.as_bytes());
    }
    out
}

/// The table and columns of the sealed values of webhooks, named once for
/// every place that seals or opens them (rotate-keys, and the sealers of
/// the push hook and of the notification).
pub const HOOK_TABLE: &str = "space_hooks";
pub const HOOK_SECRET_COLUMN: &str = "secret";
pub const NOTIFY_TABLE: &str = "space_notify";
pub const NOTIFY_URL_COLUMN: &str = "url";
pub const NOTIFY_SECRET_COLUMN: &str = "secret";

/// The binding of a push hook's secret, by the hook's id.
pub fn hook_secret_binding(hook_id: &str) -> Vec<u8> {
    row_binding(HOOK_TABLE, hook_id, HOOK_SECRET_COLUMN)
}

/// The binding of a notification's address, by its space's id.
pub fn notify_url_binding(space_id: &str) -> Vec<u8> {
    row_binding(NOTIFY_TABLE, space_id, NOTIFY_URL_COLUMN)
}

/// The binding of a notification's signing secret, by its space's id.
pub fn notify_secret_binding(space_id: &str) -> Vec<u8> {
    row_binding(NOTIFY_TABLE, space_id, NOTIFY_SECRET_COLUMN)
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_bindings_of_webhooks_are_those_of_their_row_and_column() {
        assert_eq!(
            hook_secret_binding("h"),
            row_binding("space_hooks", "h", "secret")
        );
        assert_eq!(
            notify_url_binding("s"),
            row_binding("space_notify", "s", "url")
        );
        assert_eq!(
            notify_secret_binding("s"),
            row_binding("space_notify", "s", "secret")
        );
        assert_ne!(notify_url_binding("s"), notify_secret_binding("s"));
    }

    use super::*;
    use crate::Keys;
    use std::collections::HashSet;

    fn sealer() -> (tempfile::TempDir, Sealer) {
        let tmp = tempfile::tempdir().unwrap();
        let s = Keys::load_or_create(tmp.path()).unwrap().sealer();
        (tmp, s)
    }

    #[test]
    fn a_sealed_value_opens_to_what_was_sealed() {
        let (_tmp, s) = sealer();
        let ad = secret_binding("space-1", "DATABASE_URL");
        for plain in [&b""[..], b"x", b"postgres://u:p@h/db", &[0u8; 100_000]] {
            let (key_id, sealed) = s.seal(plain, &ad).unwrap();
            assert_eq!(key_id, "1");
            assert_eq!(sealed.len(), plain.len() + 1 + NONCE_LEN + TAG_LEN);
            assert_eq!(s.open(&key_id, &sealed, &ad).unwrap().as_slice(), plain);
        }
    }

    #[test]
    fn the_sealed_form_does_not_contain_the_plaintext() {
        let (_tmp, s) = sealer();
        let plain = b"a-very-recognisable-password";
        let (_, sealed) = s.seal(plain, b"").unwrap();
        assert!(!sealed.windows(plain.len()).any(|w| w == plain));
    }

    #[test]
    fn a_change_to_any_byte_makes_the_value_fail_to_open() {
        let (_tmp, s) = sealer();
        let (key_id, sealed) = s.seal(b"secret value", b"place").unwrap();
        for i in 0..sealed.len() {
            for bit in [0x01, 0x80] {
                let mut bad = sealed.clone();
                bad[i] ^= bit;
                assert!(
                    matches!(s.open(&key_id, &bad, b"place"), Err(Error::NotOpened)),
                    "byte {i}"
                );
            }
        }
    }

    #[test]
    fn a_truncated_or_extended_value_fails_to_open() {
        let (_tmp, s) = sealer();
        let (key_id, sealed) = s.seal(b"secret value", b"place").unwrap();
        for len in 0..sealed.len() {
            assert!(s.open(&key_id, &sealed[..len], b"place").is_err(), "{len}");
        }
        let mut longer = sealed.clone();
        longer.push(0);
        assert!(s.open(&key_id, &longer, b"place").is_err());
        assert!(s.open(&key_id, &[], b"place").is_err());
    }

    #[test]
    fn a_value_copied_to_another_row_fails_to_open() {
        let (_tmp, s) = sealer();
        let here = secret_binding("space-a", "TOKEN");
        let (key_id, sealed) = s.seal(b"v", &here).unwrap();
        for other in [
            secret_binding("space-b", "TOKEN"),
            secret_binding("space-a", "TOKEN2"),
            secret_binding("space-", "aTOKEN"),
            secret_binding("", ""),
            Vec::new(),
        ] {
            assert!(matches!(
                s.open(&key_id, &sealed, &other),
                Err(Error::NotOpened)
            ));
        }
        assert!(s.open(&key_id, &sealed, &here).is_ok());
    }

    #[test]
    fn a_value_the_hub_made_does_not_open_as_a_secret_nor_a_secret_as_one() {
        let (_tmp, s) = sealer();
        let made = generated_value_binding("space-a", "SECRET_KEY_BASE");
        let secret = secret_binding("space-a", "SECRET_KEY_BASE");
        assert_eq!(
            made,
            row_binding("space_generated_values", "space-a", "SECRET_KEY_BASE")
        );
        for (own, others) in [
            (
                &made,
                [
                    secret.clone(),
                    generated_value_binding("space-b", "SECRET_KEY_BASE"),
                    generated_value_binding("space-a", "ANOTHER"),
                    generated_value_binding("space-aS", "ECRET_KEY_BASE"),
                ],
            ),
            (
                &secret,
                [
                    made.clone(),
                    notify_secret_binding("space-a"),
                    hook_secret_binding("space-a"),
                    Vec::new(),
                ],
            ),
        ] {
            let (key_id, sealed) = s.seal(b"v", own).unwrap();
            for other in others {
                assert!(matches!(
                    s.open(&key_id, &sealed, &other),
                    Err(Error::NotOpened)
                ));
            }
            assert!(s.open(&key_id, &sealed, own).is_ok());
        }
    }

    #[test]
    fn the_binding_keeps_the_two_parts_apart() {
        assert_ne!(secret_binding("ab", "c"), secret_binding("a", "bc"));
        assert_ne!(secret_binding("a", ""), secret_binding("", "a"));
        assert_eq!(secret_binding("a", "b"), secret_binding("a", "b"));
    }

    #[test]
    fn after_a_rotation_old_values_open_and_new_ones_use_the_new_key() {
        let tmp = tempfile::tempdir().unwrap();
        let before = Keys::load_or_create(tmp.path()).unwrap().sealer();
        let (old_id, old) = before.seal(b"old value", b"row").unwrap();
        assert_eq!(old_id, "1");

        assert_eq!(Keys::add_secret_key(tmp.path()).unwrap(), "2");
        let after = Keys::load_or_create(tmp.path()).unwrap().sealer();
        assert_eq!(after.current_key_id(), "2");
        assert_eq!(
            after.open(&old_id, &old, b"row").unwrap().as_slice(),
            b"old value"
        );
        let (new_id, new) = after.seal(b"new value", b"row").unwrap();
        assert_eq!(new_id, "2");
        assert_eq!(
            after.open(&new_id, &new, b"row").unwrap().as_slice(),
            b"new value"
        );

        // A Hub that has not read the new key says which file it lacks.
        let e = before.open(&new_id, &new, b"row").unwrap_err();
        assert!(matches!(&e, Error::UnknownKey { key_id } if key_id == "2"));
        assert!(e.to_string().contains("secret-2.key"));
    }

    #[test]
    fn a_value_does_not_open_under_the_id_of_another_key() {
        let tmp = tempfile::tempdir().unwrap();
        Keys::load_or_create(tmp.path()).unwrap();
        Keys::add_secret_key(tmp.path()).unwrap();
        let s = Keys::load(tmp.path()).unwrap().sealer();
        let (id, sealed) = s.seal(b"v", b"row").unwrap();
        assert_eq!(id, "2");
        assert!(matches!(
            s.open("1", &sealed, b"row"),
            Err(Error::NotOpened)
        ));
    }

    #[test]
    fn a_key_id_this_crate_would_not_write_is_refused() {
        let (_tmp, s) = sealer();
        let (_, sealed) = s.seal(b"v", b"").unwrap();
        for id in ["", "01", "+1", " 1", "1 ", "one", "0", "2", "../1", "1\0"] {
            assert!(
                matches!(s.open(id, &sealed, b""), Err(Error::UnknownKey { .. })),
                "{id:?}"
            );
        }
    }

    #[test]
    fn values_sealed_under_other_keys_do_not_open() {
        let (_a, a) = sealer();
        let (_b, b) = sealer();
        let (id, sealed) = a.seal(b"v", b"row").unwrap();
        assert!(matches!(
            b.open(&id, &sealed, b"row"),
            Err(Error::NotOpened)
        ));
    }

    #[test]
    fn no_nonce_repeats_over_many_seals_of_the_same_value() {
        let (_tmp, s) = sealer();
        let mut nonces = HashSet::new();
        let mut bodies = HashSet::new();
        for _ in 0..20_000 {
            let (_, sealed) = s.seal(b"same", b"same").unwrap();
            assert!(nonces.insert(sealed[1..1 + NONCE_LEN].to_vec()));
            assert!(bodies.insert(sealed[1 + NONCE_LEN..].to_vec()));
        }
    }

    #[test]
    fn a_value_bound_to_a_row_opens_in_that_row_and_column_only() {
        let (_tmp, s) = sealer();
        let ad = row_binding("connections", "row-1", "access_ciphertext");
        let (key_id, sealed) = s.seal(b"token-of-row-1", &ad).unwrap();
        assert_eq!(
            s.open(&key_id, &sealed, &ad).unwrap().as_slice(),
            b"token-of-row-1"
        );
        for other in [
            row_binding("connections", "row-2", "access_ciphertext"),
            row_binding("connections", "row-1", "refresh_ciphertext"),
            row_binding("integrations", "row-1", "access_ciphertext"),
            row_binding("connections", "row-1a", "ccess_ciphertext"),
            secret_binding("connections", "row-1"),
        ] {
            assert!(matches!(
                s.open(&key_id, &sealed, &other),
                Err(Error::NotOpened)
            ));
        }
    }
}
