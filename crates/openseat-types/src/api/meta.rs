//! `GET /meta`: what the server is, asked before anything else.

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
    /// Names of optional features that are enabled. Empty in stage 1.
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
}

/// A sign-in provider as the sign-in page lists it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderInfo {
    /// The fixed identifier of the configuration.
    pub id: String,
    /// The name shown to people.
    pub name: String,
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
                features: vec![],
                limits: Some(Limits {
                    bundle_bytes: 1 << 30,
                    bundle_files: 50_000,
                }),
                providers: vec![ProviderInfo {
                    id: "corp".into(),
                    name: "Example Corp".into(),
                }],
            },
            json!({
                "server_version": "0.1.0", "api_versions": ["v1"],
                "project_schema_versions": [1], "content_mode": "subdomain",
                "content_domain": "example-apps.com", "features": [],
                "limits": { "bundle_bytes": 1_073_741_824u64, "bundle_files": 50_000 },
                "providers": [ { "id": "corp", "name": "Example Corp" } ]
            }),
        );
        round_trip(&ContentMode::SameOrigin, json!("same-origin"));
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
    }
}
