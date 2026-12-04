//! Key files, sealing of secret values, and signing.
//!
//! The Hub reads its keys once at start with [`Keys::load_or_create`], and
//! takes from them a [`Sealer`] for secret values at rest and an
//! [`HmacSigner`] for routing values and identity tokens.

mod cookie;
mod error;
mod keys;
mod seal;
mod sign;
mod token;

pub use cookie::{MAX_COOKIE_BYTES, open_cookie, seal_cookie};
pub use error::{Error, Result};
pub use keys::{KEY_LEN, Keys};
pub use seal::{Sealer, row_binding, secret_binding};
pub use sign::HmacSigner;
pub use token::{
    CONNECT_TOKEN_CHARS, TOKEN_BYTES, random_connect_token, random_token, token_hash,
    token_hash_matches,
};
