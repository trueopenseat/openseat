//! The addresses of a space: the one made from its name, its aliases and
//! its custom domains.

use super::{Method, Route, path};
use crate::id::SpaceName;
use serde::{Deserialize, Serialize};

/// `GET /spaces/{name}/addresses`. `owner`, scope `deploy`. Answers `200`
/// with a list of [`Address`], the generated one first.
pub const LIST: Route = Route::new(Method::Get, "/api/v1/spaces/{name}/addresses");

/// `POST /spaces/{name}/addresses`. `owner`, scope `deploy`. Body
/// [`AddAddress`]; answers `201` with [`Address`], `409`
/// `conflict.address_taken` or `409` `conflict.address_limit`. A custom
/// domain (`kind: "domain"`) needs the `admin` role under
/// `content.custom_domains = "admin"`, and the `owner` role under a list of
/// suffixes; it is refused with `403` `address.domain_not_allowed` or `400`
/// `address.invalid_domain`.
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
    /// A host name of the organisation's choosing (stage 2b). A client
    /// older than this kind cannot read a list that holds one.
    Domain,
    /// A kind this program does not know, from a newer server: a client
    /// reads it instead of failing. The server never stores or sends it,
    /// and refuses to add an address of it. [`Address::kind_word`] keeps
    /// the word the server sent.
    #[serde(other)]
    Unknown,
}

impl AddressKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            AddressKind::Generated => "generated",
            AddressKind::Alias => "alias",
            AddressKind::Domain => "domain",
            AddressKind::Unknown => "unknown",
        }
    }
}

impl std::str::FromStr for AddressKind {
    type Err = ();
    fn from_str(s: &str) -> Result<Self, ()> {
        match s {
            "generated" => Ok(AddressKind::Generated),
            "alias" => Ok(AddressKind::Alias),
            "domain" => Ok(AddressKind::Domain),
            _ => Err(()),
        }
    }
}

/// The body of [`ADD`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AddAddress {
    /// The alias, which follows the rule for space names; or the domain.
    pub value: String,
    /// `domain` for a custom domain. Absent, or `alias`, for an alias.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<AddressKind>,
}

/// One address of a space.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "AddressWire", into = "AddressWire")]
pub struct Address {
    /// The space's name, the alias or the domain.
    pub value: String,
    pub kind: AddressKind,
    /// The word the server sent for a kind this program does not know,
    /// when `kind` is [`AddressKind::Unknown`]; `None` otherwise. It is
    /// written back as it came.
    pub unknown_kind: Option<String>,
    /// Whether this is the address the space is told as `OPENSEAT_URL`
    /// and shown under.
    pub primary: bool,
    /// Where the address is served, ending with `/`.
    pub url: String,
    /// For a custom domain: whether it can be served, because a
    /// certificate the server lists covers it or because TLS ends in front
    /// of the Hub. Absent for the other kinds, which are always served.
    pub certificate: Option<bool>,
}

impl Address {
    /// The kind as the server named it, also one this program does not
    /// know.
    pub fn kind_word(&self) -> &str {
        match (&self.unknown_kind, self.kind) {
            (Some(word), AddressKind::Unknown) => word,
            _ => self.kind.as_str(),
        }
    }
}

/// [`Address`] as it is sent: the kind as a word.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct AddressWire {
    value: String,
    kind: String,
    primary: bool,
    url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    certificate: Option<bool>,
}

impl From<AddressWire> for Address {
    fn from(wire: AddressWire) -> Self {
        let kind = wire.kind.parse().unwrap_or(AddressKind::Unknown);
        Address {
            value: wire.value,
            kind,
            unknown_kind: (kind == AddressKind::Unknown).then_some(wire.kind),
            primary: wire.primary,
            url: wire.url,
            certificate: wire.certificate,
        }
    }
}

impl From<Address> for AddressWire {
    fn from(address: Address) -> Self {
        AddressWire {
            kind: address.kind_word().to_owned(),
            value: address.value,
            primary: address.primary,
            url: address.url,
            certificate: address.certificate,
        }
    }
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
                unknown_kind: None,
                primary: false,
                url: "https://sales.example-apps.com/".into(),
                certificate: None,
            },
            json!({
                "value": "sales", "kind": "alias", "primary": false,
                "url": "https://sales.example-apps.com/"
            }),
        );
        round_trip(
            &Address {
                value: "sales.apps.example.com".into(),
                kind: AddressKind::Domain,
                unknown_kind: None,
                primary: true,
                url: "https://sales.apps.example.com/".into(),
                certificate: Some(true),
            },
            json!({
                "value": "sales.apps.example.com", "kind": "domain", "primary": true,
                "url": "https://sales.apps.example.com/", "certificate": true
            }),
        );
    }

    #[test]
    fn a_kind_this_program_does_not_know_is_read_and_kept() {
        let sent = json!({
            "value": "sales.example.org", "kind": "tunnel", "primary": false,
            "url": "https://sales.example.org/", "certificate": true
        });
        let listed: Vec<Address> = serde_json::from_value(json!([sent.clone()])).unwrap();
        assert_eq!(listed[0].kind, AddressKind::Unknown);
        assert_eq!(listed[0].kind_word(), "tunnel");
        assert_eq!(serde_json::to_value(&listed[0]).unwrap(), sent);
        // A kind in a request is read the same way, and the server refuses
        // it by its kind.
        let asked: AddAddress =
            serde_json::from_value(json!({"value": "a", "kind": "tunnel"})).unwrap();
        assert_eq!(asked.kind, Some(AddressKind::Unknown));
        assert!("unknown".parse::<AddressKind>().is_err());
    }

    #[test]
    fn an_alias_is_asked_for_as_before_and_a_domain_by_its_kind() {
        round_trip(
            &AddAddress {
                value: "shop".into(),
                kind: None,
            },
            json!({ "value": "shop" }),
        );
        round_trip(
            &AddAddress {
                value: "sales.apps.example.com".into(),
                kind: Some(AddressKind::Domain),
            },
            json!({ "value": "sales.apps.example.com", "kind": "domain" }),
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
        assert_eq!("domain".parse::<AddressKind>(), Ok(AddressKind::Domain));
        assert!("other".parse::<AddressKind>().is_err());
    }
}
