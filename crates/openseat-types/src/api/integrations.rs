//! Integrations and the connections users make to them (stage 2b).
//!
//! An integration is an OAuth 2.0 client of one external service that an
//! administrator registers. A connection ties a user's account on that
//! service to the integration. Connecting is done in a browser, on the Hub
//! host's pages; the API lists, changes and removes.

use super::{Method, Route, Timestamp, path};
use serde::{Deserialize, Serialize};
use std::fmt;

/// `GET /integrations`. Any user, scope `read`. Answers `200` with a list
/// of [`Integration`], by name. `connections` is shown to administrators.
pub const LIST: Route = Route::new(Method::Get, "/api/v1/integrations");

/// `POST /integrations`. `admin`, scope `admin`. Body
/// [`CreateIntegration`]; answers `201` with [`Integration`], `400`
/// `integration.invalid`, or `409` `conflict.name_taken`.
pub const CREATE: Route = Route::new(Method::Post, "/api/v1/integrations");

/// `GET /integration-discovery?url=`. `admin`, scope `admin`. Query
/// [`DiscoverIntegration`]; answers `200` with [`DiscoveredIntegration`],
/// `400` `integration.invalid` for an address that is not usable, or `502`
/// `integration.discovery_failed` when the service cannot be read or its
/// document is not usable. Reads the service's metadata and stores nothing.
/// It is a `GET` because it only reads, and the dashboard's token may read
/// with `GET` alone. It lies beside `/integrations/{name}`, not under it,
/// so that no integration name can collide with it.
pub const DISCOVER: Route = Route::new(Method::Get, "/api/v1/integration-discovery");

/// `GET /integrations/{name}`. Any user, scope `read`. Answers `200` with
/// [`Integration`] or `404` `integration.not_found`.
pub const GET: Route = Route::new(Method::Get, "/api/v1/integrations/{name}");

/// `PATCH /integrations/{name}`. `admin`, scope `admin`. Body
/// [`UpdateIntegration`]; answers `200` with [`Integration`]. Changing the
/// scopes makes every connection `reconnect_needed`.
pub const UPDATE: Route = Route::new(Method::Patch, "/api/v1/integrations/{name}");

/// `DELETE /integrations/{name}`. `admin`, scope `admin`. Answers `204`.
/// Removes the integration's connections and sources, and asks the
/// service to revoke each connection's tokens.
pub const DELETE: Route = Route::new(Method::Delete, "/api/v1/integrations/{name}");

/// `GET /users/me/connections`. Any user, scope `read`. Answers `200` with
/// a list of [`Connection`].
pub const MY_CONNECTIONS: Route = Route::new(Method::Get, "/api/v1/users/me/connections");

/// `DELETE /users/me/connections/{integration}`. Any user, scope `deploy`.
/// Answers `204`; the service is asked to revoke the tokens.
pub const DISCONNECT_MINE: Route =
    Route::new(Method::Delete, "/api/v1/users/me/connections/{integration}");

/// `DELETE /users/{name}/connections/{integration}`. `admin`, scope
/// `admin`. Answers `204`.
pub const DISCONNECT_USER: Route = Route::new(
    Method::Delete,
    "/api/v1/users/{name}/connections/{integration}",
);

pub fn integration_path(name: &str) -> String {
    path(&GET, &[name])
}

pub fn disconnect_mine_path(integration: &str) -> String {
    path(&DISCONNECT_MINE, &[integration])
}

pub fn disconnect_user_path(user: &str, integration: &str) -> String {
    path(&DISCONNECT_USER, &[user, integration])
}

/// The path of the Hub host's page where a browser starts connecting.
pub fn connect_page_path(integration: &str) -> String {
    format!(
        "/auth/integrations/{}/connect",
        super::encode_segment(integration)
    )
}

/// The path of the account page.
pub const ACCOUNT_PAGE_PATH: &str = "/auth/account";

/// The redirect address registered at the service for an integration.
pub fn redirect_uri(hub_origin: &str, integration: &str) -> String {
    format!(
        "{}/auth/integrations/{}/callback",
        hub_origin.trim_end_matches('/'),
        super::encode_segment(integration)
    )
}

/// A text that must not be shown: a client secret or a token. Its `Debug`
/// shows nothing of it, and it has no `Display`.
#[derive(Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Sensitive(String);

impl Sensitive {
    pub fn new(text: impl Into<String>) -> Self {
        Self(text.into())
    }

    /// The text itself, for the one place that sends it on.
    pub fn expose(&self) -> &str {
        &self.0
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl fmt::Debug for Sensitive {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Sensitive(..)")
    }
}

impl From<String> for Sensitive {
    fn from(text: String) -> Self {
        Self(text)
    }
}

/// How the Hub speaks to the service.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Template {
    /// A GitHub OAuth App at github.com.
    Github,
    /// GitLab.com, or a self-managed GitLab at `base_url`.
    Gitlab,
    /// Any OAuth 2.0 server, with its addresses given.
    Oauth2,
}

impl Template {
    pub const fn as_str(self) -> &'static str {
        match self {
            Template::Github => "github",
            Template::Gitlab => "gitlab",
            Template::Oauth2 => "oauth2",
        }
    }

    pub fn parse(text: &str) -> Option<Template> {
        match text {
            "github" => Some(Template::Github),
            "gitlab" => Some(Template::Gitlab),
            "oauth2" => Some(Template::Oauth2),
            _ => None,
        }
    }

    /// Whether a space can be deployed from a repository at this service.
    pub const fn offers_sources(self) -> bool {
        matches!(self, Template::Github | Template::Gitlab)
    }
}

impl fmt::Display for Template {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Whose identity a token of the integration carries.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IntegrationKind {
    /// Each user connects their own account.
    #[default]
    User,
    /// The integration has one identity of its own (client credentials).
    /// Offered for the `oauth2` template only.
    Service,
}

impl IntegrationKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            IntegrationKind::User => "user",
            IntegrationKind::Service => "service",
        }
    }

    pub fn parse(text: &str) -> Option<IntegrationKind> {
        match text {
            "user" => Some(IntegrationKind::User),
            "service" => Some(IntegrationKind::Service),
            _ => None,
        }
    }
}

/// The addresses of an `oauth2` integration, and where its user-info answer
/// holds the account.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Endpoints {
    pub authorize_url: String,
    pub token_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub userinfo_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revoke_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_id_field: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_name_field: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Integration {
    pub name: String,
    pub display_name: String,
    pub template: Template,
    pub kind: IntegrationKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoints: Option<Endpoints>,
    pub client_id: String,
    pub scopes: Vec<String>,
    /// The address to register at the service.
    pub redirect_uri: String,
    /// How many users are connected. Administrators only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connections: Option<u64>,
    pub created_at: Timestamp,
}

/// The query of [`DISCOVER`]: the service's issuer, or the full address of
/// its metadata document (a path that holds `/.well-known/`). https only.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiscoverIntegration {
    pub url: String,
}

impl DiscoverIntegration {
    pub fn to_query(&self) -> String {
        super::QueryBuilder::new()
            .opt("url", Some(&self.url))
            .finish()
    }
}

/// What the Hub read from a service's metadata, to fill the form of an
/// integration. Nothing of it is stored; the raw document is never shown.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveredIntegration {
    pub issuer: String,
    pub authorize_url: String,
    pub token_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub userinfo_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revoke_url: Option<String>,
    /// `sub`, when there is a user-info address.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_id_field: Option<String>,
    /// `preferred_username` or `email`, when the service lists the claim.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_name_field: Option<String>,
    pub scopes_supported: Vec<String>,
    /// Whether the service offers the `client_credentials` grant.
    pub client_credentials: bool,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateIntegration {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    pub template: Template,
    #[serde(default)]
    pub kind: IntegrationKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authorize_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub userinfo_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revoke_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_id_field: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_name_field: Option<String>,
    pub client_id: String,
    pub client_secret: Sensitive,
    #[serde(default)]
    pub scopes: Vec<String>,
}

impl fmt::Debug for CreateIntegration {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CreateIntegration")
            .field("name", &self.name)
            .field("template", &self.template)
            .field("kind", &self.kind)
            .field("client_id", &self.client_id)
            .field("scopes", &self.scopes)
            .finish_non_exhaustive()
    }
}

/// What an administrator may change (B1). Any other field is refused with
/// `request.invalid`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateIntegration {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_secret: Option<Sensitive>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scopes: Option<Vec<String>>,
}

/// The state of a connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConnectionState {
    Ok,
    /// The integration's scopes changed; the user must connect again.
    ReconnectNeeded,
    /// The service refused a refresh; the user must connect again.
    Broken,
}

impl ConnectionState {
    pub const fn as_str(self) -> &'static str {
        match self {
            ConnectionState::Ok => "ok",
            ConnectionState::ReconnectNeeded => "reconnect_needed",
            ConnectionState::Broken => "broken",
        }
    }

    pub fn parse(text: &str) -> Option<ConnectionState> {
        match text {
            "ok" => Some(ConnectionState::Ok),
            "reconnect_needed" => Some(ConnectionState::ReconnectNeeded),
            "broken" => Some(ConnectionState::Broken),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Connection {
    pub integration: String,
    /// The external account's name, for display.
    pub account: String,
    pub granted_scopes: Vec<String>,
    pub state: ConnectionState,
    pub connected_at: Timestamp,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_secret_is_not_shown_by_debug() {
        let create = CreateIntegration {
            name: "github".into(),
            display_name: None,
            template: Template::Github,
            kind: IntegrationKind::User,
            base_url: None,
            authorize_url: None,
            token_url: None,
            userinfo_url: None,
            revoke_url: None,
            account_id_field: None,
            account_name_field: None,
            client_id: "client".into(),
            client_secret: Sensitive::new("very-secret-value"),
            scopes: vec!["repo".into()],
        };
        let shown = format!("{create:?} {:?}", create.client_secret);
        assert!(!shown.contains("very-secret-value"), "{shown}");
        // It still travels in a request body.
        let json = serde_json::to_string(&create).unwrap();
        assert!(json.contains("\"client_secret\":\"very-secret-value\""));
    }

    #[test]
    fn an_update_refuses_the_fields_that_cannot_change() {
        let err = serde_json::from_str::<UpdateIntegration>(r#"{"client_id":"x"}"#).unwrap_err();
        assert!(err.to_string().contains("unknown field"), "{err}");
        let ok: UpdateIntegration = serde_json::from_str(r#"{"scopes":["a"]}"#).unwrap();
        assert_eq!(ok.scopes, Some(vec!["a".to_owned()]));
    }

    #[test]
    fn a_discovery_request_refuses_an_unknown_field() {
        let ok: DiscoverIntegration =
            serde_json::from_str(r#"{"url":"https://id.example.com/realms/x"}"#).unwrap();
        assert_eq!(ok.url, "https://id.example.com/realms/x");
        assert_eq!(
            ok.to_query(),
            "?url=https%3A%2F%2Fid.example.com%2Frealms%2Fx"
        );
        let err =
            serde_json::from_str::<DiscoverIntegration>(r#"{"url":"https://a.example.com","x":1}"#)
                .unwrap_err();
        assert!(err.to_string().contains("unknown field"), "{err}");
    }

    #[test]
    fn a_discovery_answer_leaves_out_what_is_absent() {
        let found = DiscoveredIntegration {
            issuer: "https://id.example.com".into(),
            authorize_url: "https://id.example.com/a".into(),
            token_url: "https://id.example.com/t".into(),
            scopes_supported: vec!["openid".into()],
            ..Default::default()
        };
        let json = serde_json::to_value(&found).unwrap();
        assert_eq!(
            json,
            serde_json::json!({"issuer":"https://id.example.com","authorize_url":"https://id.example.com/a","token_url":"https://id.example.com/t","scopes_supported":["openid"],"client_credentials":false})
        );
    }

    #[test]
    fn the_redirect_address_encodes_the_name() {
        assert_eq!(
            redirect_uri("https://hub.example.com/", "github"),
            "https://hub.example.com/auth/integrations/github/callback"
        );
    }
}
