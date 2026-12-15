//! The authority of the agents among the Hub's keys (stage 6, piece 6.1-B;
//! C27).
//!
//! One file in the keys directory, `agent-authorities.json`, holds the
//! authorities (one, or two while a rotation runs) and which of them
//! signs. It is written whole, to a new file that is then moved into
//! place, with the owner's rights only, and read with the checks of a key
//! file. A Hub that has no such file makes one authority the first time
//! it needs one.

use base64::Engine as _;
use openseat_exec::remote::authority::{AuthorityKey, AuthoritySet};
use openseat_exec::remote::rotation::AuthorityStore;
use serde::{Deserialize, Serialize};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use zeroize::{Zeroize, Zeroizing};

/// The file's name.
pub const FILE: &str = "agent-authorities.json";

#[derive(Serialize, Deserialize)]
struct Stored {
    /// Which entry signs.
    signing: usize,
    entries: Vec<StoredKey>,
}

#[derive(Serialize, Deserialize)]
struct StoredKey {
    name: String,
    certificate: String,
    /// The key, PKCS#8 DER, base64.
    key: String,
}

/// The key does not stay in memory behind the entry that carried it.
impl Drop for StoredKey {
    fn drop(&mut self) {
        self.key.zeroize();
    }
}

/// More than any set of authorities takes.
const MAX_BYTES: u64 = 256 * 1024;

/// Reads the set, or `None` when the file is not there. The file holds
/// keys, and is read with the checks of a key file: a directory that
/// others cannot write to, and a regular file of its owner only.
pub fn load(dir: &Path) -> Result<Option<AuthoritySet>, String> {
    let path = dir.join(FILE);
    if !dir.exists() {
        return Ok(None);
    }
    openseat_secrets::check_keys_dir(dir).map_err(|e| e.to_string())?;
    let Some(text) =
        openseat_secrets::read_private_file(&path, MAX_BYTES).map_err(|e| e.to_string())?
    else {
        return Ok(None);
    };
    let stored: Stored =
        serde_json::from_slice(&text).map_err(|e| format!("{FILE} is not understood: {e}"))?;
    let mut keys = Vec::new();
    for k in &stored.entries {
        // Decoded into a buffer that is wiped, whether the text is base64
        // to its end or not.
        let mut der = Zeroizing::new(vec![0u8; base64::decoded_len_estimate(k.key.len())]);
        let n = base64::engine::general_purpose::STANDARD
            .decode_slice(&k.key, &mut der)
            .map_err(|e| format!("{FILE}: a key is not base64: {e}"))?;
        der.truncate(n);
        keys.push(
            AuthorityKey::restore(&k.name, &k.certificate, &der)
                .map_err(|e| format!("{FILE}: {e}"))?,
        );
    }
    AuthoritySet::new(keys, stored.signing)
        .ok_or_else(|| format!("{FILE} names no authority that signs"))
        .map(Some)
}

/// The file's text, wiped when it is dropped.
fn text_of(set: &AuthoritySet) -> Result<Zeroizing<Vec<u8>>, String> {
    let mut entries = Vec::new();
    for key in set.entries() {
        let (name, certificate, der) = key.parts();
        entries.push(StoredKey {
            name: name.to_owned(),
            certificate: certificate.to_owned(),
            key: base64::engine::general_purpose::STANDARD.encode(der),
        });
    }
    serde_json::to_vec_pretty(&Stored {
        signing: set.signing_index(),
        entries,
    })
    .map(Zeroizing::new)
    .map_err(|e| e.to_string())
}

fn make_dir(dir: &Path) -> Result<(), String> {
    if !dir.exists() {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .map_err(|e| format!("the keys directory cannot be made: {e}"))?;
    }
    openseat_secrets::check_keys_dir(dir).map_err(|e| e.to_string())
}

/// Writes the set in the place of the one that is there.
pub fn save(dir: &Path, set: &AuthoritySet) -> Result<(), String> {
    make_dir(dir)?;
    let text = text_of(set)?;
    openseat_secrets::write_private_file(&dir.join(FILE), &text, true)
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// The set, made with one authority when there is none. Of two processes
/// that find none at the same moment, one writes its authority and the
/// other reads that one: the file is made under its name only if no file
/// is there, and is read again when one is.
pub fn load_or_create(dir: &Path) -> Result<AuthoritySet, String> {
    if let Some(set) = load(dir)? {
        return Ok(set);
    }
    make_dir(dir)?;
    let key = AuthorityKey::generate("openseat agent authority").map_err(|e| e.to_string())?;
    let set = AuthoritySet::single(key);
    let text = text_of(&set)?;
    let made = openseat_secrets::write_private_file(&dir.join(FILE), &text, false)
        .map_err(|e| e.to_string())?;
    if made {
        return Ok(set);
    }
    load(dir)?.ok_or_else(|| format!("{FILE} was removed while it was read; start again"))
}

/// The keys directory's file as the place a rotation keeps its set.
pub struct AuthorityFile(pub PathBuf);

impl AuthorityStore for AuthorityFile {
    fn save(&self, set: &AuthoritySet) -> Result<(), String> {
        save(&self.0, set)
    }
}
