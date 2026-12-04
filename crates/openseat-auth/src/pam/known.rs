//! The cookie of a browser known to an account (§2.11): after a sign-in
//! through a `pam` provider the browser holds, sealed with the Hub's key,
//! which identities signed in there and when. A sign-in for one of them
//! from that browser skips the per-name counter and the budget's slowdown.
//! A stranger cannot get the cookie without the password.

use crate::{DAY, internal};
use openseat_secrets::Sealer;
use openseat_store::model::Millis;
use openseat_types::Result;

/// Bound to every sealed cookie, so that nothing else sealed with the same
/// key opens as one.
const BINDING: &[u8] = b"openseat.known.v1";
/// How long an entry, and the cookie, are good for.
pub const KNOWN_LIFE: Millis = 90 * DAY;
/// The most entries one browser holds; a further one replaces the oldest.
pub const MAX_ENTRIES: usize = 8;

/// One identity that signed in from this browser.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub provider: String,
    /// The SHA-256 of the identity's subject, in hexadecimal.
    pub subject_hash: String,
    /// The last success.
    pub at: Millis,
}

/// The SHA-256 of a subject, as an entry holds it.
pub fn subject_hash(subject: &str) -> String {
    openseat_secrets::token_hash(subject)
}

/// The entries of a cookie that are still good. A cookie the Hub did not
/// make, or cannot open, holds none.
pub fn open(sealer: &Sealer, value: &str, now: Millis) -> Vec<Entry> {
    if value.len() > 4096 {
        return Vec::new();
    }
    let Some(plain) = openseat_secrets::open_cookie(sealer, BINDING, value) else {
        return Vec::new();
    };
    let Ok(text) = String::from_utf8(plain) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|line| {
            let mut parts = line.split('\t');
            let provider = parts.next()?.to_owned();
            let subject_hash = parts.next()?.to_owned();
            let at: Millis = parts.next()?.parse().ok()?;
            (parts.next().is_none() && at <= now && now - at < KNOWN_LIFE).then_some(Entry {
                provider,
                subject_hash,
                at,
            })
        })
        .take(MAX_ENTRIES)
        .collect()
}

/// The cookie's new value after a success of `subject` at `provider`:
/// its entry renewed or added, the oldest dropped beyond [`MAX_ENTRIES`].
pub fn renewed(
    sealer: &Sealer,
    mut entries: Vec<Entry>,
    provider: &str,
    subject: &str,
    now: Millis,
) -> Result<String> {
    let hash = subject_hash(subject);
    entries.retain(|e| !(e.provider == provider && e.subject_hash == hash));
    entries.push(Entry {
        provider: provider.to_owned(),
        subject_hash: hash,
        at: now,
    });
    entries.sort_by_key(|e| std::cmp::Reverse(e.at));
    entries.truncate(MAX_ENTRIES);
    let plain: String = entries
        .iter()
        .map(|e| format!("{}\t{}\t{}\n", e.provider, e.subject_hash, e.at))
        .collect();
    openseat_secrets::seal_cookie(sealer, BINDING, plain.as_bytes())
        .ok_or_else(|| internal("the cookie of a known browser could not be sealed"))
}

/// Whether the entries name `subject` at `provider`.
pub fn knows(entries: &[Entry], provider: &str, subject: &str) -> bool {
    let hash = subject_hash(subject);
    entries
        .iter()
        .any(|e| e.provider == provider && e.subject_hash == hash)
}

#[cfg(test)]
mod tests {
    use super::*;
    use openseat_secrets::Keys;

    fn sealer() -> (tempfile::TempDir, Sealer) {
        let dir = tempfile::tempdir().unwrap();
        let sealer = Keys::load_or_create(&dir.path().join("keys"))
            .unwrap()
            .sealer();
        (dir, sealer)
    }

    #[test]
    fn a_browser_knows_up_to_eight_identities_for_ninety_days() {
        let (_dir, sealer) = sealer();
        let mut value = String::new();
        for n in 0..10 {
            let entries = open(&sealer, &value, 1000 + n);
            value = renewed(
                &sealer,
                entries,
                "host",
                &format!("{n}:hostaccount{n}"),
                1000 + n,
            )
            .unwrap();
        }
        let entries = open(&sealer, &value, 2000);
        assert_eq!(entries.len(), MAX_ENTRIES);
        // The oldest two were replaced.
        assert!(!knows(&entries, "host", "0:hostaccount0"));
        assert!(!knows(&entries, "host", "1:hostaccount1"));
        assert!(knows(&entries, "host", "9:hostaccount9"));
        assert!(!knows(&entries, "other", "9:hostaccount9"));
        // The subject is not in the cookie, only its hash.
        assert!(!value.contains("hostaccount9"));
        assert!(open(&sealer, &value, 1009 + KNOWN_LIFE).is_empty());
        // A cookie the Hub did not make holds nothing.
        let (_other_dir, other) = self::sealer();
        assert!(open(&other, &value, 2000).is_empty());
        assert!(open(&sealer, "junk", 2000).is_empty());
    }
}
