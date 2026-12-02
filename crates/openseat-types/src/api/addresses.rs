//! The addresses of a space: the one made from its name, and its aliases.

use super::{Method, Route, path};
use crate::id::SpaceName;
use serde::{Deserialize, Serialize};

/// `GET /spaces/{name}/addresses`. `owner`, scope `deploy`. Answers `200`
/// with a list of [`Address`], the generated one first.
pub const LIST: Route = Route::new(Method::Get, "/api/v1/spaces/{name}/addresses");

/// `POST /spaces/{name}/addresses`. `owner`, scope `deploy`. Body
/// [`AddAddress`]; answers `201` with [`Address`], `409`
/// `conflict.address_taken` or `409` `conflict.address_limit`.
pub const ADD: Route = Route::new(Method::Post, "/api/v1/spaces/{name}/addresses");

/// `DELETE /spaces/{name}/addresses/{value}`. `owner`, scope `deploy`.
/// Answers `204`. The generated address and the primary address cannot be
/// removed.
pub const REMOVE: Route = Route::new(Method::Delete, "/api/v1/spaces/{name}/addresses/{value}");

/// `POST /spaces/{name}/addresses/{value}/primary`. `owner`, scope
/// `deploy`. Answers `202` with a [`super::changes::Change`]: the
/// instances are replaced by the usual sequence, so that the new ones are
/// told the new `OPENSEAT_URL`.
pub const SET_PRIMARY: Route = Route::new(
    Method::Post,
    "/api/v1/spaces/{name}/addresses/{value}/primary",
);

pub fn addresses_path(space: &SpaceName) -> String {
    path(&LIST, &[space.as_str()])
}

pub fn address_path(space: &SpaceName, value: &str) -> String {
    path(&REMOVE, &[space.as_str(), value])
}

pub fn primary_path(space: &SpaceName, value: &str) -> String {
    path(&SET_PRIMARY, &[space.as_str(), value])
}

/// What an address is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AddressKind {
    /// Made from the space's name. Every space has exactly one.
    Generated,
    /// A further name the owner gave the space.
    Alias,
}

impl AddressKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            AddressKind::Generated => "generated",
            AddressKind::Alias => "alias",
        }
    }
}

impl std::str::FromStr for AddressKind {
    type Err = ();
    fn from_str(s: &str) -> Result<Self, ()> {
        match s {
            "generated" => Ok(AddressKind::Generated),
            "alias" => Ok(AddressKind::Alias),
            _ => Err(()),
        }
    }
}

/// The body of [`ADD`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AddAddress {
    /// The alias. It follows the rule for space names.
    pub value: String,
}

/// One address of a space.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Address {
    /// The space's name, or the alias.
    pub value: String,
    pub kind: AddressKind,
    /// Whether this is the address the space is told as `OPENSEAT_URL`
    /// and shown under.
    pub primary: bool,
    /// Where the address is served, ending with `/`.
    pub url: String,
}

#[cfg(test)]
mod tests {
    use super::super::testing::*;
    use super::*;
    use serde_json::json;

    #[test]
    fn an_address_has_the_shape_of_the_specification() {
        round_trip(
            &Address {
                value: "sales".into(),
                kind: AddressKind::Alias,
                primary: false,
                url: "https://sales.example-apps.com/".into(),
            },
            json!({
                "value": "sales", "kind": "alias", "primary": false,
                "url": "https://sales.example-apps.com/"
            }),
        );
    }

    #[test]
    fn the_request_refuses_unknown_fields_and_the_paths_are_filled() {
        assert!(serde_json::from_value::<AddAddress>(json!({"value": "a", "x": 1})).is_err());
        let space: SpaceName = "report".parse().unwrap();
        assert_eq!(addresses_path(&space), "/api/v1/spaces/report/addresses");
        assert_eq!(
            address_path(&space, "sales"),
            "/api/v1/spaces/report/addresses/sales"
        );
        assert_eq!(
            primary_path(&space, "sales"),
            "/api/v1/spaces/report/addresses/sales/primary"
        );
        assert_eq!("alias".parse::<AddressKind>(), Ok(AddressKind::Alias));
        assert_eq!(AddressKind::Generated.as_str(), "generated");
        assert!("other".parse::<AddressKind>().is_err());
    }
}
