//! `GET /meta`: what the server is, asked before anything else.

use super::addresses::AddressKind;
use super::{Method, Route};
use serde::{Deserialize, Serialize};

/// `GET /meta`. Needs no token. Answers `200` with [`Meta`].
pub const GET: Route = Route::new(Method::Get, "/api/v1/meta");

/// How spaces are addressed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ContentMode {
    /// `https://<space>.<content-domain>/`.
    #[serde(rename = "subdomain")]
    Subdomain,
    /// Spaces on the Hub's own host. For development only.
    #[serde(rename = "same-origin")]
    SameOrigin,
    /// `https://<content-host>/s/<space>/`: every space on one content
    /// host, which is not the Hub's. Spaces are not protected from each
    /// other in the browser.
    #[serde(rename = "host")]
    Host,
}

impl ContentMode {
    /// Whether spaces are served under a path prefix on a host they
    /// share.
    pub const fn under_prefix(self) -> bool {
        matches!(self, ContentMode::SameOrigin | ContentMode::Host)
    }
}

/// How an address of a space is written in a URL: the host and the path
/// prefix. One function, so that the proxy, the deployer, the sign-in
/// flow and the API cannot disagree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Addressing {
    /// `<value>.<domain>`, at the root.
    Subdomain { domain: String },
    /// The Hub's own host, under `/s/<value>`.
    SameOrigin { hub_host: String },
    /// The content host: the generated address under `/s/<value>`, an
    /// alias under `/<value>`.
    Host { content_host: String },
}

impl Addressing {
    /// The host an address is served on, without a port. A custom domain
    /// is its own host.
    pub fn host(&self, value: &str, kind: AddressKind) -> String {
        if kind == AddressKind::Domain {
            return value.to_owned();
        }
        match self {
            Addressing::Subdomain { domain } => format!("{value}.{domain}"),
            Addressing::SameOrigin { hub_host } => hub_host.clone(),
            Addressing::Host { content_host } => content_host.clone(),
        }
    }

    /// The path prefix of an address, without a trailing `/`; empty at
    /// the root of a host, as for a custom domain.
    pub fn base_path(&self, value: &str, kind: AddressKind) -> String {
        match (self, kind) {
            (_, AddressKind::Domain) | (Addressing::Subdomain { .. }, _) => String::new(),
            (Addressing::Host { .. }, AddressKind::Alias) => format!("/{value}"),
            _ => same_origin_base_path(value),
        }
    }

    /// Whether one content session is good at every address of this kind:
    /// those on the content host of `host` mode. A custom domain is a host
    /// of its own in every mode.
    pub fn host_wide(&self, kind: AddressKind) -> bool {
        matches!(self, Addressing::Host { .. }) && kind != AddressKind::Domain
    }

    pub const fn mode(&self) -> ContentMode {
        match self {
            Addressing::Subdomain { .. } => ContentMode::Subdomain,
            Addressing::SameOrigin { .. } => ContentMode::SameOrigin,
            Addressing::Host { .. } => ContentMode::Host,
        }
    }
}

/// In `same-origin` mode a space is served under this path of the Hub's
/// own host, followed by `/<space>/`. The same form as the `host` mode of
/// the core specification, so that an application sees one kind of prefix.
pub const SAME_ORIGIN_PREFIX: &str = "/s";

/// The path prefix of a space in `same-origin` mode, without a trailing
/// `/`: `/s/<space>`.
pub fn same_origin_base_path(space: &str) -> String {
    format!("{SAME_ORIGIN_PREFIX}/{space}")
}

/// The answer of `GET /meta`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Meta {
    pub server_version: String,
    /// The API versions served, for example `["v1"]`.
    pub api_versions: Vec<String>,
    /// The `schema_version` values of `openseat.toml` accepted.
    pub project_schema_versions: Vec<u32>,
    pub content_mode: ContentMode,
    /// The content domain; `null` in `same-origin` mode.
    pub content_domain: Option<String>,
    /// The content host, in `host` mode. A server older than this field,
    /// or in another mode, sends none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_host: Option<String>,
    /// Names of optional features that are enabled: `notifications` when
    /// `notifications.enabled` is set. Empty when none is.
    pub features: Vec<String>,
    /// What the server accepts, so that a client can refuse a bundle
    /// before uploading it. A server older than this field sends none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limits: Option<Limits>,
    /// The sign-in providers the server offers besides local passwords.
    /// When there is one, `openseat login` signs in through the browser.
    /// A server older than this field sends none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub providers: Vec<ProviderInfo>,
    /// Whether the server has galaxies: `galaxies.enabled` (GX-78). A server
    /// older than this field sends none, and has them.
    #[serde(default = "on")]
    pub galaxies: bool,
}

const fn on() -> bool {
    true
}

/// A sign-in provider as the sign-in page lists it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderInfo {
    /// The fixed identifier of the configuration.
    pub id: String,
    /// The name shown to people.
    pub name: String,
    /// The kind of provider (stage 3c). Absent from a Hub of an earlier
    /// stage; a client that does not know a kind ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<crate::config::ProviderKind>,
}

/// The limits a client can check for itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Limits {
    /// The largest bundle archive, in bytes: `limits.bundle_size`.
    pub bundle_bytes: u64,
    /// The most files a bundle may hold: `limits.bundle_files`.
    pub bundle_files: u64,
}

#[cfg(test)]
mod tests {
    use super::super::testing::*;
    use super::*;
    use serde_json::json;

    #[test]
    fn meta_round_trips() {
        round_trip(
            &Meta {
                server_version: "0.1.0".into(),
                api_versions: vec!["v1".into()],
                project_schema_versions: vec![1],
                content_mode: ContentMode::Subdomain,
                content_domain: Some("example-apps.com".into()),
                content_host: None,
                features: vec![],
                limits: Some(Limits {
                    bundle_bytes: 1 << 30,
                    bundle_files: 50_000,
                }),
                providers: vec![ProviderInfo {
                    id: "corp".into(),
                    name: "Example Corp".into(),
                    kind: Some(crate::config::ProviderKind::Saml),
                }],
                galaxies: false,
            },
            json!({
                "server_version": "0.1.0", "api_versions": ["v1"],
                "project_schema_versions": [1], "content_mode": "subdomain",
                "content_domain": "example-apps.com", "features": [],
                "limits": { "bundle_bytes": 1_073_741_824u64, "bundle_files": 50_000 },
                "providers": [ { "id": "corp", "name": "Example Corp", "kind": "saml" } ],
                "galaxies": false
            }),
        );
        round_trip(&ContentMode::SameOrigin, json!("same-origin"));
        round_trip(&ContentMode::Host, json!("host"));
        assert_eq!(GET.fill(&[]).unwrap(), "/api/v1/meta");
    }

    #[test]
    fn an_older_client_reads_the_meta_of_a_newer_server() {
        let meta: Meta = serde_json::from_value(json!({
            "server_version": "9.0.0", "api_versions": ["v1", "v2"],
            "project_schema_versions": [1, 2], "content_mode": "subdomain",
            "content_domain": null, "features": ["runs"], "nodes": 3
        }))
        .unwrap();
        assert_eq!(meta.api_versions, ["v1", "v2"]);
        // An older server names no limits; the client then checks none.
        assert_eq!(meta.limits, None);
        // An older server lists no providers; the client then signs in
        // with a password.
        assert!(meta.providers.is_empty());
        // One that does not say whether it has galaxies has them.
        assert!(meta.galaxies);
    }
}
