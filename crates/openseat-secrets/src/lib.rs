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
pub use keys::{
    KEY_LEN, Keys, check_keys_dir, read_private_file, secret_file_name, write_private_file,
};
pub use seal::{
    GENERATED_TABLE, HOOK_SECRET_COLUMN, HOOK_TABLE, NOTIFY_SECRET_COLUMN, NOTIFY_TABLE,
    NOTIFY_URL_COLUMN, Sealer, generated_value_binding, hook_secret_binding, notify_secret_binding,
    notify_url_binding, row_binding, secret_binding,
};
pub use sign::HmacSigner;
pub use token::{
    CONNECT_TOKEN_CHARS, TOKEN_BYTES, random_connect_token, random_key_base, random_token,
    token_hash, token_hash_matches,
};
