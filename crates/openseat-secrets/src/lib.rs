//! Key files, sealing of secret values, and signing.
//!
//! The Hub reads its keys once at start with [`Keys::load_or_create`], and
//! takes from them a [`Sealer`] for secret values at rest and an
//! [`HmacSigner`] for routing values and identity tokens.

mod error;
mod keys;
mod seal;
mod sign;
mod token;

pub use error::{Error, Result};
pub use keys::{KEY_LEN, Keys};
pub use seal::{Sealer, secret_binding};
pub use sign::HmacSigner;
pub use token::{TOKEN_BYTES, random_token, token_hash, token_hash_matches};
