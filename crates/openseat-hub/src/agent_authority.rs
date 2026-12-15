//! The authority of the agents among the Hub's keys (stage 6, piece 6.1-B;
//! C27).
//!
//! One file in the keys directory, `agent-authorities.json`, holds the
//! authorities (one, or two while a rotation runs) and which of them
//! signs. It is written whole, to a new file that is then moved into
//! place, with the owner's rights only. A Hub that has no such file makes
//! one authority the first time it needs one.

use base64::Engine as _;
use openseat_exec::remote::authority::{AuthorityKey, AuthoritySet};
use openseat_exec::remote::rotation::AuthorityStore;
use serde::{Deserialize, Serialize};
use std::io::Write as _;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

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

/// Reads the set, or `None` when the file is not there.
pub fn load(dir: &Path) -> Result<Option<AuthoritySet>, String> {
    let path = dir.join(FILE);
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{FILE} cannot be read: {e}")),
    };
    let stored: Stored =
        serde_json::from_str(&text).map_err(|e| format!("{FILE} is not understood: {e}"))?;
    let mut keys = Vec::new();
    for k in &stored.entries {
        let der = base64::engine::general_purpose::STANDARD
            .decode(&k.key)
            .map_err(|e| format!("{FILE}: a key is not base64: {e}"))?;
        keys.push(
            AuthorityKey::restore(&k.name, &k.certificate, &der)
                .map_err(|e| format!("{FILE}: {e}"))?,
        );
    }
    AuthoritySet::new(keys, stored.signing)
        .ok_or_else(|| format!("{FILE} names no authority that signs"))
        .map(Some)
}

/// Writes the set.
pub fn save(dir: &Path, set: &AuthoritySet) -> Result<(), String> {
    let mut entries = Vec::new();
    for key in set.entries() {
        let (name, certificate, der) = key.parts();
        entries.push(StoredKey {
            name: name.to_owned(),
            certificate: certificate.to_owned(),
            key: base64::engine::general_purpose::STANDARD.encode(der),
        });
    }
    let mut text = serde_json::to_vec_pretty(&Stored {
        signing: set.signing_index(),
        entries,
    })
    .map_err(|e| e.to_string())?;
    if !dir.exists() {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .map_err(|e| format!("the keys directory cannot be made: {e}"))?;
    }
    let target = dir.join(FILE);
    let temp: PathBuf = dir.join(format!("{FILE}.new"));
    let _ = std::fs::remove_file(&temp);
    let written = (|| -> std::io::Result<()> {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temp)?;
        f.write_all(&text)?;
        f.sync_all()?;
        std::fs::set_permissions(&temp, std::fs::Permissions::from_mode(0o600))?;
        std::fs::rename(&temp, &target)?;
        if let Ok(d) = std::fs::File::open(dir) {
            let _ = d.sync_all();
        }
        Ok(())
    })();
    zeroize::Zeroize::zeroize(&mut text);
    written.map_err(|e| format!("{FILE} cannot be written: {e}"))
}

/// The set, made with one authority when there is none.
pub fn load_or_create(dir: &Path) -> Result<AuthoritySet, String> {
    if let Some(set) = load(dir)? {
        return Ok(set);
    }
    let key = AuthorityKey::generate("openseat agent authority").map_err(|e| e.to_string())?;
    let set = AuthoritySet::single(key);
    save(dir, &set)?;
    Ok(set)
}

/// The keys directory's file as the place a rotation keeps its set.
pub struct AuthorityFile(pub PathBuf);

impl AuthorityStore for AuthorityFile {
    fn save(&self, set: &AuthoritySet) -> Result<(), String> {
        save(&self.0, set)
    }
}
