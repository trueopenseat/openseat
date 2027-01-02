//! Key files. The keys directory holds one signing key, `signing.key`, and
//! one or more secret-encryption keys, `secret-<n>.key`, where `n` is the
//! key's id. Each file is 32 random bytes in base64, readable by its owner
//! only. Missing keys are written at first start, so that an installation
//! needs no action from the operator.
//!
//! A secret-encryption key is rotated by adding a file with a higher number:
//! the highest seals new values, and every key present still opens the
//! values it sealed.

use crate::error::{Error, Result};
use crate::seal::Sealer;
use crate::sign::HmacSigner;
use crate::token::fill_random;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use std::collections::BTreeMap;
use std::fmt;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use zeroize::{Zeroize, Zeroizing};

/// The length of every key, in bytes.
pub const KEY_LEN: usize = 32;

const SIGNING_FILE: &str = "signing.key";
const SECRET_PREFIX: &str = "secret-";
const KEY_SUFFIX: &str = ".key";
/// A key file is 45 bytes with its newline. More than this is not a key.
const MAX_FILE_BYTES: u64 = 256;

/// Key material, wiped when dropped.
pub(crate) type KeyBytes = Zeroizing<[u8; KEY_LEN]>;

/// The keys of one Hub, read from its keys directory.
pub struct Keys {
    secret: BTreeMap<u32, KeyBytes>,
    signing: KeyBytes,
}

impl fmt::Debug for Keys {
    /// Shows the ids only, never key material.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Keys")
            .field("secret_key_ids", &self.secret_key_ids())
            .finish_non_exhaustive()
    }
}

impl Keys {
    /// Reads the keys in `dir`. Creates the directory (mode 0700), a first
    /// secret-encryption key and the signing key (mode 0600) where they are
    /// absent. Refuses files that others can read or that do not hold a key.
    pub fn load_or_create(dir: &Path) -> Result<Keys> {
        Self::read(dir, true)
    }

    /// Reads the keys in `dir` and creates nothing. For commands that must
    /// not start a new installation by accident.
    pub fn load(dir: &Path) -> Result<Keys> {
        Self::read(dir, false)
    }

    /// Writes a new secret-encryption key with the next id and returns the
    /// id. A Hub that is running uses it after its next start. Values sealed
    /// with older keys still open as long as their files stay in place.
    pub fn add_secret_key(dir: &Path) -> Result<String> {
        Self::add_secret_key_above(dir, 0)
    }

    /// As [`Keys::add_secret_key`], with an id above `named` too: the
    /// greatest id that a stored value names. Its key file can be missing,
    /// and its name is then left free for it.
    pub fn add_secret_key_above(dir: &Path, named: u32) -> Result<String> {
        let keys = Self::read(dir, false)?;
        let mut id = keys.newest_id().max(named).checked_add(1).ok_or_else(|| {
            Error::key_file(dir, "the key ids are used up; remove keys no value uses")
        })?;
        // Another process may add a key at the same moment: take the next
        // free id rather than share one.
        loop {
            let path = dir.join(secret_file_name(id));
            if write_new_key(&path)? {
                sync_dir(dir);
                return Ok(id.to_string());
            }
            id = id.checked_add(1).ok_or_else(|| {
                Error::key_file(dir, "the key ids are used up; remove keys no value uses")
            })?;
        }
    }

    fn read(dir: &Path, create: bool) -> Result<Keys> {
        match fs::metadata(dir) {
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::NotFound && create => {
                DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(dir)
                    .map_err(|e| {
                        Error::key_file(
                            dir,
                            format!(
                                "the keys directory cannot be created ({e}); create it, owned by \
                                 the Hub's user, with mode 0700"
                            ),
                        )
                    })?;
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {
                return Err(Error::key_file(
                    dir,
                    "the keys directory does not exist; start the Hub once to create its keys, \
                     or correct server.keys_dir",
                ));
            }
            Err(e) => return Err(unreadable(dir, &e)),
        }
        check_dir(dir)?;

        let mut secret = BTreeMap::new();
        let mut has_signing = false;
        let entries = fs::read_dir(dir).map_err(|e| unreadable(dir, &e))?;
        for entry in entries {
            let entry = entry.map_err(|e| unreadable(dir, &e))?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if name == SIGNING_FILE {
                has_signing = true;
            } else if let Some(id) = secret_id_of(name, &entry.path())? {
                secret.insert(id, read_key(&entry.path())?);
            }
        }

        if secret.is_empty() {
            let path = dir.join(secret_file_name(1));
            if !create {
                return Err(missing(&path));
            }
            write_new_key(&path)?;
            secret.insert(1, read_key(&path)?);
        }
        let signing_path = dir.join(SIGNING_FILE);
        if !has_signing {
            if !create {
                return Err(missing(&signing_path));
            }
            write_new_key(&signing_path)?;
        }
        let signing = read_key(&signing_path)?;
        if create {
            sync_dir(dir);
        }
        Ok(Keys { secret, signing })
    }

    /// The ids of the secret-encryption keys, oldest first.
    pub fn secret_key_ids(&self) -> Vec<String> {
        self.secret.keys().map(u32::to_string).collect()
    }

    /// The id of the key that seals new values.
    pub fn newest_secret_key_id(&self) -> String {
        self.newest_id().to_string()
    }

    fn newest_id(&self) -> u32 {
        // `read` never returns a `Keys` without a secret-encryption key.
        self.secret.keys().next_back().copied().unwrap_or(0)
    }

    /// What a node publishes to show that its keys equal another node's
    /// (stage 5, §6): for the signing key and for the key that seals new
    /// values, a hash of a fixed label and the key. The label differs by
    /// use, so the value cannot be used to test a guess of anything but
    /// that key. The newest key's id is part of its label.
    pub fn likeness(&self) -> BTreeMap<String, String> {
        use sha2::{Digest, Sha256};
        let hash = |label: &str, key: &[u8]| {
            let mut sha = Sha256::new();
            sha.update(b"openseat likeness\0");
            sha.update(label.as_bytes());
            sha.update([0u8]);
            sha.update(key);
            sha.finalize()
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
        };
        let mut found = BTreeMap::new();
        found.insert("signing_key".to_owned(), hash("signing", &self.signing[..]));
        if let Some((id, key)) = self.secret.iter().next_back() {
            found.insert(
                "secret_key".to_owned(),
                hash(&format!("secret-{id}"), &key[..]),
            );
        }
        found
    }

    /// What a node publishes for a value that is not a key, to show that
    /// it equals another node's (stage 5, §6; C142(3)): a keyed hash
    /// (HMAC-SHA256) of the item's name and the value under the key that
    /// seals new values, in 64 hex characters. A table of the
    /// configuration can hold a secret inline, and a plain hash of it in
    /// the members' rows could be used to try guesses of it; with the
    /// key, a reader of the rows cannot. The item's name is part of what
    /// is hashed, so one value under two items has two fingerprints.
    /// `None` without a secret-encryption key: nothing is recorded that
    /// could be tried against.
    pub fn likeness_of(&self, item: &str, value: &str) -> Option<String> {
        use hmac::{Hmac, Mac};
        use sha2::Sha256;
        let (_, key) = self.secret.iter().next_back()?;
        // HMAC takes a key of any length, so this cannot fail.
        let mut mac = Hmac::<Sha256>::new_from_slice(&key[..]).ok()?;
        mac.update(b"openseat likeness\0");
        mac.update(item.as_bytes());
        mac.update(&[0u8]);
        mac.update(value.as_bytes());
        Some(
            mac.finalize()
                .into_bytes()
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect(),
        )
    }

    /// Seals and opens secret values with the secret-encryption keys.
    pub fn sealer(&self) -> Sealer {
        Sealer::new(self.secret.clone())
    }

    /// Signs and verifies with the signing key.
    pub fn signer(&self) -> HmacSigner {
        HmacSigner::new(self.signing.clone())
    }
}

/// The name of the file of the secret-encryption key with this id.
pub fn secret_file_name(id: u32) -> String {
    format!("{SECRET_PREFIX}{id}{KEY_SUFFIX}")
}

/// The id in `secret-<n>.key`. `None` for a file that is not a
/// secret-encryption key; an error for one that looks like a key but whose
/// id could not be written back in the same way, since the id is stored
/// with every sealed value.
fn secret_id_of(name: &str, path: &Path) -> Result<Option<u32>> {
    let Some(middle) = name
        .strip_prefix(SECRET_PREFIX)
        .and_then(|rest| rest.strip_suffix(KEY_SUFFIX))
    else {
        return Ok(None);
    };
    let canonical = !middle.is_empty()
        && middle.bytes().all(|b| b.is_ascii_digit())
        && !middle.starts_with('0');
    match middle.parse::<u32>() {
        Ok(id) if canonical => Ok(Some(id)),
        _ => Err(Error::key_file(
            path,
            "the name of a secret-encryption key is secret-<n>.key, where <n> is a number from 1 \
             without leading zeros; rename the file, or move it out of the keys directory",
        )),
    }
}

fn check_dir(dir: &Path) -> Result<()> {
    let meta = fs::metadata(dir).map_err(|e| unreadable(dir, &e))?;
    if !meta.is_dir() {
        return Err(Error::key_file(
            dir,
            "this is not a directory; correct server.keys_dir",
        ));
    }
    let mode = meta.mode() & 0o7777;
    if mode & 0o022 != 0 {
        return Err(Error::key_file(
            dir,
            format!(
                "the keys directory can be written by group or others (mode {mode:04o}), so the \
                 keys in it cannot be trusted; run: chmod 700 {}",
                dir.display()
            ),
        ));
    }
    Ok(())
}

/// Reads a file of the keys directory that only its owner may use, up to
/// one byte more than `max`. The file must be a regular file in the
/// directory itself: a symbolic link could point at a file that other
/// users control.
fn read_private(path: &Path, max: u64) -> Result<Zeroizing<Vec<u8>>> {
    let before = fs::symlink_metadata(path).map_err(|e| unreadable(path, &e))?;
    if before.file_type().is_symlink() {
        return Err(Error::key_file(
            path,
            "a key file must not be a symbolic link; put the key file itself in the keys \
             directory",
        ));
    }
    if !before.is_file() {
        return Err(Error::key_file(
            path,
            "this is not a regular file; move it out of the keys directory",
        ));
    }
    let file = File::open(path).map_err(|e| unreadable(path, &e))?;
    let meta = file.metadata().map_err(|e| unreadable(path, &e))?;
    // The file that was opened must be the one that was examined: a name
    // can be pointed elsewhere between the two steps.
    if !meta.is_file() || meta.dev() != before.dev() || meta.ino() != before.ino() {
        return Err(Error::key_file(
            path,
            "the file changed while it was read; check who can write to the keys directory, \
             then start again",
        ));
    }
    let mode = meta.mode() & 0o7777;
    if mode & 0o077 != 0 {
        return Err(Error::key_file(
            path,
            format!(
                "the key file can be used by group or others (mode {mode:04o}); run: chmod 600 \
                 {}, and replace the key if someone else may have read it",
                path.display()
            ),
        ));
    }

    let mut text = Zeroizing::new(Vec::new());
    file.take(max.saturating_add(1))
        .read_to_end(&mut text)
        .map_err(|e| unreadable(path, &e))?;
    Ok(text)
}

/// Checks the keys directory as the keys are checked: a directory that
/// group and others cannot write to. For what else is kept beside the keys.
pub fn check_keys_dir(dir: &Path) -> Result<()> {
    check_dir(dir)
}

/// Reads a file kept beside the keys, with the checks of a key file: a
/// regular file, no symbolic link, of its owner only, and at most `max`
/// bytes. `None` when there is no such file.
pub fn read_private_file(path: &Path, max: u64) -> Result<Option<Zeroizing<Vec<u8>>>> {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        _ => {}
    }
    let text = read_private(path, max)?;
    if text.len() as u64 > max {
        return Err(Error::key_file(
            path,
            format!("the file is larger than {max} bytes, which is more than it can hold"),
        ));
    }
    Ok(Some(text))
}

/// Writes `content` at `path` with mode 0600, through a file of another
/// name, so that the file appears under its name complete or not at all.
/// With `replace`, a file that is there is replaced; without, it is left
/// alone and `false` is returned: of two writers at once, one wins and
/// the other is told.
pub fn write_private_file(path: &Path, content: &[u8], replace: bool) -> Result<bool> {
    let failed = |e: &std::io::Error| {
        Error::key_file(
            path,
            format!(
                "the file cannot be written ({e}); make the keys directory writable by the \
                 Hub's user"
            ),
        )
    };
    let mut suffix = [0u8; 8];
    fill_random(&mut suffix)?;
    let mut tmp_name = std::ffi::OsString::from(".");
    tmp_name.push(path.file_name().unwrap_or_default());
    tmp_name.push(format!(".{:016x}.tmp", u64::from_le_bytes(suffix)));
    let tmp: PathBuf = path.with_file_name(tmp_name);
    let written = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        file.write_all(content)?;
        file.sync_all()
    })();
    if let Err(e) = written {
        let _ = fs::remove_file(&tmp);
        return Err(failed(&e));
    }
    let placed = if replace {
        fs::rename(&tmp, path)
    } else {
        // A hard link fails if the name exists, so a file written by
        // another process at the same moment is never replaced.
        let linked = fs::hard_link(&tmp, path);
        let _ = fs::remove_file(&tmp);
        linked
    };
    match placed {
        Ok(()) => {
            if let Some(dir) = path.parent() {
                sync_dir(dir);
            }
            Ok(true)
        }
        Err(e) if !replace && e.kind() == ErrorKind::AlreadyExists => Ok(false),
        Err(e) => {
            let _ = fs::remove_file(&tmp);
            Err(failed(&e))
        }
    }
}

/// Reads one key file.
fn read_key(path: &Path) -> Result<KeyBytes> {
    let text = read_private(path, MAX_FILE_BYTES)?;
    let trimmed = text.trim_ascii();
    // Decode into a buffer that is wiped, whatever the outcome.
    let mut decoded = Zeroizing::new([0u8; KEY_LEN + 16]);
    let len = if text.len() as u64 > MAX_FILE_BYTES {
        None
    } else {
        STANDARD.decode_slice(trimmed, decoded.as_mut()).ok()
    };
    if len != Some(KEY_LEN) {
        return Err(Error::key_file(
            path,
            format!(
                "the file does not hold a key ({KEY_LEN} bytes in base64 are expected); restore \
                 it from your backup. Without a backup, remove the file and a new key is written \
                 at the next start, but what the old key protected is lost"
            ),
        ));
    }
    let mut key = Zeroizing::new([0u8; KEY_LEN]);
    key.copy_from_slice(&decoded[..KEY_LEN]);
    Ok(key)
}

/// Writes a new random key at `path` with mode 0600. Returns `false`, and
/// leaves the file alone, if one is already there. The file appears under
/// its name complete or not at all.
fn write_new_key(path: &Path) -> Result<bool> {
    let failed = |e: &std::io::Error| {
        Error::key_file(
            path,
            format!(
                "the key file cannot be written ({e}); make the keys directory writable by the \
                 Hub's user"
            ),
        )
    };
    let mut key = Zeroizing::new([0u8; KEY_LEN]);
    fill_random(key.as_mut())?;
    let mut text = Zeroizing::new(STANDARD.encode(key.as_ref()));
    text.push('\n');

    let mut suffix = [0u8; 8];
    fill_random(&mut suffix)?;
    let mut tmp_name = std::ffi::OsString::from(".");
    tmp_name.push(path.file_name().unwrap_or_default());
    tmp_name.push(format!(".{:016x}.tmp", u64::from_le_bytes(suffix)));
    let tmp: PathBuf = path.with_file_name(tmp_name);

    let written = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()
    })();
    if let Err(e) = written {
        let _ = fs::remove_file(&tmp);
        return Err(failed(&e));
    }
    // A hard link fails if the name exists, so a key written by another
    // process at the same moment is never replaced.
    let linked = fs::hard_link(&tmp, path);
    let _ = fs::remove_file(&tmp);
    text.zeroize();
    match linked {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == ErrorKind::AlreadyExists => Ok(false),
        Err(e) => Err(failed(&e)),
    }
}

/// Makes new directory entries durable. A failure is not an error: the keys
/// are in place, and only a power loss in the next seconds could undo that.
fn sync_dir(dir: &Path) {
    if let Ok(d) = File::open(dir) {
        let _ = d.sync_all();
    }
}

fn unreadable(path: &Path, e: &std::io::Error) -> Error {
    Error::key_file(
        path,
        format!("cannot be read ({e}); make it readable by the Hub's user"),
    )
}

fn missing(path: &Path) -> Error {
    Error::key_file(
        path,
        "the key file is missing; restore it from your backup, or start the Hub once to write \
         a new key",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn mode_of(path: &Path) -> u32 {
        fs::metadata(path).unwrap().mode() & 0o7777
    }

    fn message(e: Error) -> String {
        e.to_string()
    }

    #[test]
    fn the_likeness_of_keys_is_a_hash_that_tells_equal_keys_from_others() {
        let one = tempfile::tempdir().unwrap();
        let two = tempfile::tempdir().unwrap();
        let first = Keys::load_or_create(one.path()).unwrap();
        let again = Keys::load(one.path()).unwrap();
        let other = Keys::load_or_create(two.path()).unwrap();
        assert_eq!(first.likeness(), again.likeness());
        let (a, b) = (first.likeness(), other.likeness());
        assert_ne!(a["signing_key"], b["signing_key"]);
        assert_ne!(a["secret_key"], b["secret_key"]);
        // Each is a hash, and the two labels give two values.
        assert_eq!(a["signing_key"].len(), 64);
        assert_ne!(a["signing_key"], a["secret_key"]);
        // A newer secret key is another fingerprint of the key that seals.
        Keys::add_secret_key(one.path()).unwrap();
        let newer = Keys::load(one.path()).unwrap().likeness();
        assert_eq!(newer["signing_key"], a["signing_key"]);
        assert_ne!(newer["secret_key"], a["secret_key"]);
    }

    /// [C142(3)] The fingerprint of a value that is not a key is keyed
    /// under the key that seals new values: the same value under other
    /// keys has another fingerprint, and without a secret-encryption key
    /// there is none.
    #[test]
    fn the_fingerprint_of_a_value_is_keyed_under_the_secret_key() {
        let one = tempfile::tempdir().unwrap();
        let two = tempfile::tempdir().unwrap();
        let first = Keys::load_or_create(one.path()).unwrap();
        let again = Keys::load(one.path()).unwrap();
        let other = Keys::load_or_create(two.path()).unwrap();
        let a = first.likeness_of("data_dir", "/srv/data").unwrap();
        assert_eq!(
            Some(&a),
            again.likeness_of("data_dir", "/srv/data").as_ref()
        );
        assert_eq!(a.len(), 64);
        assert!(!a.contains("srv"), "{a}");
        // Another value, and another item: two other fingerprints.
        assert_ne!(a, first.likeness_of("data_dir", "/srv/other").unwrap());
        assert_ne!(a, first.likeness_of("platform", "/srv/data").unwrap());
        // Other keys: another fingerprint of the same value.
        assert_ne!(a, other.likeness_of("data_dir", "/srv/data").unwrap());
        // The key that seals new values is the one that keys it.
        Keys::add_secret_key(one.path()).unwrap();
        let newer = Keys::load(one.path()).unwrap();
        assert_ne!(a, newer.likeness_of("data_dir", "/srv/data").unwrap());
        // Without a secret-encryption key there is none.
        let none = Keys {
            secret: BTreeMap::new(),
            signing: first.signing.clone(),
        };
        assert_eq!(none.likeness_of("data_dir", "/srv/data"), None);
    }

    #[test]
    fn the_first_start_writes_both_keys_readable_by_the_owner_only() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("etc").join("keys");
        let keys = Keys::load_or_create(&dir).unwrap();

        assert_eq!(mode_of(&dir), 0o700);
        for name in ["secret-1.key", "signing.key"] {
            let path = dir.join(name);
            assert_eq!(mode_of(&path), 0o600, "{name}");
            let text = fs::read_to_string(&path).unwrap();
            assert_eq!(STANDARD.decode(text.trim()).unwrap().len(), KEY_LEN);
        }
        assert_eq!(keys.secret_key_ids(), ["1"]);
        assert_eq!(keys.newest_secret_key_id(), "1");
        // No temporary file is left behind.
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 2);
    }

    #[test]
    fn the_two_generated_keys_differ() {
        let tmp = tempfile::tempdir().unwrap();
        Keys::load_or_create(tmp.path()).unwrap();
        let a = fs::read_to_string(tmp.path().join("secret-1.key")).unwrap();
        let b = fs::read_to_string(tmp.path().join("signing.key")).unwrap();
        assert_ne!(a, b);
    }

    #[test]
    fn a_new_key_never_takes_the_name_of_one_that_a_value_names() {
        let tmp = tempfile::tempdir().unwrap();
        Keys::load_or_create(tmp.path()).unwrap();
        assert_eq!(Keys::add_secret_key_above(tmp.path(), 5).unwrap(), "6");
        assert_eq!(Keys::add_secret_key_above(tmp.path(), 5).unwrap(), "7");
        assert!(!tmp.path().join("secret-5.key").exists());
        assert!(Keys::add_secret_key_above(tmp.path(), u32::MAX).is_err());
    }

    #[test]
    fn a_second_start_reads_the_same_keys() {
        let tmp = tempfile::tempdir().unwrap();
        let first = Keys::load_or_create(tmp.path()).unwrap();
        let before = fs::read(tmp.path().join("signing.key")).unwrap();
        let second = Keys::load_or_create(tmp.path()).unwrap();
        assert_eq!(fs::read(tmp.path().join("signing.key")).unwrap(), before);
        assert_eq!(*first.signing, *second.signing);
        assert_eq!(first.secret, second.secret);
    }

    #[test]
    fn loading_without_creating_refuses_an_empty_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let text = message(Keys::load(tmp.path()).unwrap_err());
        assert!(text.contains("missing"), "{text}");
        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 0);

        let text = message(Keys::load(&tmp.path().join("absent")).unwrap_err());
        assert!(text.contains("does not exist"), "{text}");
        assert!(!tmp.path().join("absent").exists());
    }

    #[test]
    fn a_key_file_readable_by_others_is_refused_with_the_command_that_fixes_it() {
        for mode in [0o644, 0o640, 0o604, 0o660, 0o610] {
            let tmp = tempfile::tempdir().unwrap();
            Keys::load_or_create(tmp.path()).unwrap();
            for name in ["secret-1.key", "signing.key"] {
                let path = tmp.path().join(name);
                fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
                let text = message(Keys::load_or_create(tmp.path()).unwrap_err());
                assert!(text.contains("chmod 600"), "{text}");
                assert!(text.contains(name), "{text}");
                assert!(text.contains(&format!("{mode:04o}")), "{text}");
                fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
            }
            Keys::load_or_create(tmp.path()).unwrap();
        }
    }

    #[test]
    fn a_keys_directory_others_can_write_to_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        Keys::load_or_create(tmp.path()).unwrap();
        fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o777)).unwrap();
        let text = message(Keys::load_or_create(tmp.path()).unwrap_err());
        assert!(text.contains("chmod 700"), "{text}");
        fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o700)).unwrap();
    }

    #[test]
    fn a_key_file_of_the_wrong_length_is_refused() {
        let cases: [&[u8]; 7] = [
            b"",
            b"\n",
            b"c2hvcnQ=\n",
            // 31 and 33 bytes.
            b"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA==\n",
            b"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA\n",
            b"not base64 at all, but long enough to be a key!!\n",
            &[b'A'; 4096],
        ];
        for content in cases {
            let tmp = tempfile::tempdir().unwrap();
            Keys::load_or_create(tmp.path()).unwrap();
            let path = tmp.path().join("secret-1.key");
            fs::write(&path, content).unwrap();
            let text = message(Keys::load_or_create(tmp.path()).unwrap_err());
            assert!(text.contains("32 bytes in base64"), "{text}");
            assert!(text.contains("backup"), "{text}");
            // The bad file is never replaced: it may be all that is left of
            // the key.
            assert_eq!(fs::read(&path).unwrap(), content);
        }
    }

    #[test]
    fn a_key_file_with_spaces_around_the_key_is_read() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("secret-1.key");
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .unwrap();
        let text = format!("  {}\r\n\n", STANDARD.encode([7u8; KEY_LEN]));
        f.write_all(text.as_bytes()).unwrap();
        let keys = Keys::load_or_create(tmp.path()).unwrap();
        assert_eq!(*keys.secret[&1], [7u8; KEY_LEN]);
    }

    #[test]
    fn a_symbolic_link_to_a_key_outside_the_directory_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        Keys::load_or_create(outside.path()).unwrap();
        Keys::load_or_create(tmp.path()).unwrap();

        for name in ["secret-2.key", "signing.key"] {
            let link = tmp.path().join(name);
            let _ = fs::remove_file(&link);
            std::os::unix::fs::symlink(outside.path().join("secret-1.key"), &link).unwrap();
            let text = message(Keys::load_or_create(tmp.path()).unwrap_err());
            assert!(text.contains("symbolic link"), "{text}");
            fs::remove_file(&link).unwrap();
        }
    }

    #[test]
    fn a_dangling_link_named_like_a_key_is_refused_and_not_written_through() {
        let tmp = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let target = outside.path().join("planted");
        std::os::unix::fs::symlink(&target, tmp.path().join("signing.key")).unwrap();
        assert!(Keys::load_or_create(tmp.path()).is_err());
        assert!(!target.exists());
    }

    #[test]
    fn a_directory_named_like_a_key_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        fs::create_dir(tmp.path().join("secret-1.key")).unwrap();
        let text = message(Keys::load_or_create(tmp.path()).unwrap_err());
        assert!(text.contains("not a regular file"), "{text}");
    }

    #[test]
    fn a_key_file_with_an_id_that_is_not_a_plain_number_is_refused() {
        for name in [
            "secret-.key",
            "secret-0.key",
            "secret-01.key",
            "secret-+1.key",
            "secret-a.key",
            "secret-1 .key",
            "secret-99999999999.key",
        ] {
            let tmp = tempfile::tempdir().unwrap();
            Keys::load_or_create(tmp.path()).unwrap();
            fs::copy(tmp.path().join("secret-1.key"), tmp.path().join(name)).unwrap();
            let text = message(Keys::load_or_create(tmp.path()).unwrap_err());
            assert!(text.contains("secret-<n>.key"), "{name}: {text}");
        }
    }

    #[test]
    fn other_files_in_the_directory_are_left_alone() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("README"), "keys of the Hub").unwrap();
        fs::write(tmp.path().join("secret-1.key.bak"), "x").unwrap();
        let keys = Keys::load_or_create(tmp.path()).unwrap();
        assert_eq!(keys.secret_key_ids(), ["1"]);
    }

    #[test]
    fn adding_a_key_gives_the_next_id_and_it_becomes_the_newest() {
        let tmp = tempfile::tempdir().unwrap();
        Keys::load_or_create(tmp.path()).unwrap();
        assert_eq!(Keys::add_secret_key(tmp.path()).unwrap(), "2");
        assert_eq!(Keys::add_secret_key(tmp.path()).unwrap(), "3");
        assert_eq!(mode_of(&tmp.path().join("secret-3.key")), 0o600);
        let keys = Keys::load(tmp.path()).unwrap();
        assert_eq!(keys.secret_key_ids(), ["1", "2", "3"]);
        assert_eq!(keys.newest_secret_key_id(), "3");
    }

    #[test]
    fn the_newest_key_is_the_highest_number_not_the_last_in_text_order() {
        let tmp = tempfile::tempdir().unwrap();
        Keys::load_or_create(tmp.path()).unwrap();
        for _ in 0..9 {
            Keys::add_secret_key(tmp.path()).unwrap();
        }
        let keys = Keys::load(tmp.path()).unwrap();
        assert_eq!(keys.newest_secret_key_id(), "10");
    }

    #[test]
    fn processes_that_start_together_end_with_the_same_keys() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_path_buf();
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let dir = dir.clone();
                std::thread::spawn(move || {
                    let k = Keys::load_or_create(&dir).unwrap();
                    (*k.signing, *k.secret[&1])
                })
            })
            .collect();
        let all: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        assert!(all.windows(2).all(|w| w[0] == w[1]));
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 2);
    }

    #[test]
    fn the_debug_form_shows_no_key_material() {
        let tmp = tempfile::tempdir().unwrap();
        let keys = Keys::load_or_create(tmp.path()).unwrap();
        let text = format!("{keys:?}");
        let secret = fs::read_to_string(tmp.path().join("secret-1.key")).unwrap();
        assert!(!text.contains(secret.trim()));
        assert!(text.contains("secret_key_ids"));
    }
}
