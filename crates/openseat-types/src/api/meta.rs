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
            },
            json!({
                "server_version": "0.1.0", "api_versions": ["v1"],
                "project_schema_versions": [1], "content_mode": "subdomain",
                "content_domain": "example-apps.com", "features": []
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
    }
}
