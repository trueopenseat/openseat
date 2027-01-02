//! What the shell and the session read from the Hub: the types of
//! `openseat-types`, or, to weigh them, the few fields of our own.

#[cfg(feature = "types")]
pub use openseat_types::api::{
    auth::DashboardTokenResponse as TokenAnswer, meta::Meta, users::User as Me,
};

#[cfg(not(feature = "types"))]
mod own {
    use serde::Deserialize;

    #[derive(Deserialize)]
    pub struct TokenAnswer {
        pub token: String,
        pub expires_in: Option<u64>,
    }

    #[derive(Clone, Deserialize)]
    pub struct Me {
        pub name: String,
        #[serde(default)]
        pub permissions: Vec<String>,
    }

    #[derive(Deserialize)]
    pub struct Meta {
        #[serde(default = "yes")]
        pub galaxies: bool,
    }

    fn yes() -> bool {
        true
    }
}
#[cfg(not(feature = "types"))]
pub use own::{Me, Meta, TokenAnswer};

/// Whether a code of the Hub is one this release knows (FE-18).
#[cfg(feature = "types")]
pub fn known_code(code: &str) -> bool {
    code.parse::<openseat_types::error::ErrorCode>().is_ok()
}

/// Without the types, the form of a code.
#[cfg(not(feature = "types"))]
pub fn known_code(code: &str) -> bool {
    let part = |p: &str| {
        !p.is_empty()
            && p.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
    };
    code.split_once('.')
        .is_some_and(|(area, reason)| part(area) && part(reason))
}

/// The word of the API for a value of one of its enums.
#[cfg(any(feature = "list", feature = "sample-log"))]
pub fn word<T: serde::Serialize>(value: &T) -> String {
    match serde_json::to_value(value) {
        Ok(serde_json::Value::String(text)) => text,
        _ => String::new(),
    }
}
