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
/// The longest cookie value read.
const MAX_COOKIE_BYTES: usize = 4096;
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
        })
    }

    /// The PKCE challenge of the verifier, method `S256`.
    pub(crate) fn challenge(&self) -> String {
        URL_SAFE_NO_PAD.encode(Sha256::digest(self.verifier.as_bytes()))
    }

    /// The cookie value.
    pub(crate) fn seal(&self, sealer: &Sealer) -> Result<String> {
        let plain = serde_json::to_vec(self).map_err(internal)?;
        let (key_id, sealed) = sealer.seal(&plain, BINDING).map_err(internal)?;
        Ok(format!("{key_id}.{}", URL_SAFE_NO_PAD.encode(sealed)))
    }

    /// The flow in a cookie value. `None` if the Hub did not make the
    /// value, or made it more than ten minutes ago.
    pub(crate) fn open(sealer: &Sealer, value: &str, now: Millis) -> Option<Flow> {
        if value.len() > MAX_COOKIE_BYTES {
            return None;
        }
        let (key_id, sealed) = value.split_once('.')?;
        let sealed = URL_SAFE_NO_PAD.decode(sealed).ok()?;
        let plain = sealer.open(key_id, &sealed, BINDING).ok()?;
        let flow: Flow = serde_json::from_slice(&plain).ok()?;
        (flow.expires_at > now).then_some(flow)
    }
}
