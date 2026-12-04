//! The cookie of a sign-in through a provider in progress.
//!
//! `state`, `nonce` and the PKCE verifier are kept in the browser, in one
//! cookie on the Hub host that only the Hub can read or make: it is sealed
//! with the Hub's secret-encryption key. The cookie names its provider, so
//! a callback on another provider's address does not accept it.

use crate::{MINUTE, internal, random_value};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use openseat_secrets::Sealer;
use openseat_store::model::Millis;
use openseat_types::Result;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// How long a sign-in through a provider may take.
pub const FLOW_LIFE: Millis = 10 * MINUTE;
/// Bound to every sealed flow, so that nothing else sealed with the same
/// key opens as one.
const BINDING: &[u8] = b"openseat.flow.v1";
/// The longest address to return to that is kept. A longer one becomes `/`.
pub(crate) const MAX_RETURN_BYTES: usize = 1024;

/// A sign-in again, asked for by the approval of a device code that wants
/// the `admin` scope.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Reauthentication {
    /// The id of the device code to approve.
    pub device: String,
    /// The id of the user who is approving.
    pub user: String,
}

/// What the cookie holds.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Flow {
    /// The id of the provider the browser was sent to.
    pub provider: String,
    pub state: String,
    pub nonce: String,
    /// The PKCE verifier.
    pub verifier: String,
    /// Where the browser goes after sign-in. The hub checked it.
    pub return_to: String,
    pub expires_at: Millis,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reauth: Option<Reauthentication>,
    /// A sign-in again for an action that needs a recent one: the provider
    /// was asked with `prompt=login` and `max_age=0`, and its answer must
    /// show a sign-in made just now.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fresh: bool,
}

impl Flow {
    /// A flow with fresh random values.
    pub(crate) fn new(
        provider: &str,
        return_to: &str,
        reauth: Option<Reauthentication>,
        now: Millis,
    ) -> Result<Flow> {
        let return_to = if return_to.len() > MAX_RETURN_BYTES {
            "/"
        } else {
            return_to
        };
        Ok(Flow {
            provider: provider.to_owned(),
            state: random_value()?,
            nonce: random_value()?,
            verifier: random_value()?,
            return_to: return_to.to_owned(),
            expires_at: now + FLOW_LIFE,
            reauth,
            fresh: false,
        })
    }

    /// The PKCE challenge of the verifier, method `S256`.
    pub(crate) fn challenge(&self) -> String {
        URL_SAFE_NO_PAD.encode(Sha256::digest(self.verifier.as_bytes()))
    }

    /// The cookie value.
    pub(crate) fn seal(&self, sealer: &Sealer) -> Result<String> {
        let plain = serde_json::to_vec(self).map_err(internal)?;
        openseat_secrets::seal_cookie(sealer, BINDING, &plain)
            .ok_or_else(|| internal("the flow could not be sealed"))
    }

    /// The flow in a cookie value. `None` if the Hub did not make the
    /// value, or made it more than ten minutes ago.
    pub(crate) fn open(sealer: &Sealer, value: &str, now: Millis) -> Option<Flow> {
        let plain = openseat_secrets::open_cookie(sealer, BINDING, value)?;
        let flow: Flow = serde_json::from_slice(&plain).ok()?;
        (flow.expires_at > now).then_some(flow)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use openseat_secrets::Keys;

    const NOW: Millis = 1_767_225_600_000;

    fn sealer() -> (tempfile::TempDir, Sealer) {
        let dir = tempfile::tempdir().unwrap();
        let sealer = Keys::load_or_create(&dir.path().join("keys"))
            .unwrap()
            .sealer();
        (dir, sealer)
    }

    #[test]
    fn a_flow_is_read_back_from_its_cookie_until_it_expires() {
        let (_dir, sealer) = sealer();
        let flow = Flow::new("corp", "/auth/device", None, NOW).unwrap();
        let value = flow.seal(&sealer).unwrap();
        // The cookie shows none of what it holds.
        for secret in [&flow.state, &flow.nonce, &flow.verifier] {
            assert!(!value.contains(secret.as_str()));
        }
        assert!(Flow::open(&sealer, &value, NOW) == Some(flow.clone()));
        assert!(Flow::open(&sealer, &value, NOW + FLOW_LIFE - 1) == Some(flow));
        assert!(Flow::open(&sealer, &value, NOW + FLOW_LIFE).is_none());
    }

    #[test]
    fn a_cookie_the_hub_did_not_make_is_no_flow() {
        let (_dir, sealer) = sealer();
        let flow = Flow::new("corp", "/", None, NOW).unwrap();
        let value = flow.seal(&sealer).unwrap();
        // Changed in one place.
        let mut changed = value.clone().into_bytes();
        let last = changed.len() - 1;
        changed[last] = if changed[last] == b'A' { b'B' } else { b'A' };
        assert!(Flow::open(&sealer, &String::from_utf8(changed).unwrap(), NOW).is_none());
        // Sealed with the keys of another Hub.
        let (_other_dir, other) = self::sealer();
        assert!(Flow::open(&other, &value, NOW).is_none());
        // Not a cookie of this kind at all.
        for junk in ["", ".", "1.", "1.AAAA", "x", &"A".repeat(5000)] {
            assert!(Flow::open(&sealer, junk, NOW).is_none(), "{junk}");
        }
    }

    #[test]
    fn two_flows_share_no_random_value() {
        let a = Flow::new("corp", "/", None, NOW).unwrap();
        let b = Flow::new("corp", "/", None, NOW).unwrap();
        let mut values = vec![a.state, a.nonce, a.verifier, b.state, b.nonce, b.verifier];
        assert!(values.iter().all(|v| v.len() >= 43), "{values:?}");
        values.sort();
        values.dedup();
        assert_eq!(values.len(), 6);
    }

    #[test]
    fn the_challenge_is_the_one_of_the_pkce_specification() {
        // RFC 7636, appendix B.
        let mut flow = Flow::new("corp", "/", None, NOW).unwrap();
        flow.verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk".to_owned();
        assert_eq!(
            flow.challenge(),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn a_return_address_that_is_too_long_is_dropped() {
        let long = format!("/{}", "a".repeat(MAX_RETURN_BYTES));
        assert_eq!(Flow::new("corp", &long, None, NOW).unwrap().return_to, "/");
    }
}
