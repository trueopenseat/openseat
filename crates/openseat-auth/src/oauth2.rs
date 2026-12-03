//! The parts of OAuth 2.0 that both provider types use, and a provider
//! without OIDC: the code exchange and the user-info request.

use crate::flow::Flow;
use crate::oidc::with_query;
use crate::provider::{External, ExternalIdentity, url_encode, url_pairs};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use openseat_types::{Error, ErrorCode, Result};
use serde_json::Value;

/// What the token address answered. Neither token is kept.
pub(crate) struct Tokens {
    pub access_token: Option<String>,
    pub id_token: Option<String>,
}

/// An error name from a provider, cut down to what can be shown.
fn error_name(value: Option<&Value>) -> String {
    value
        .and_then(Value::as_str)
        .unwrap_or("")
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
        .take(64)
        .collect()
}

impl External {
    /// Exchanges the authorisation code, with the PKCE verifier and the
    /// client secret. The secret goes in the `Authorization` header, which
    /// every OAuth 2.0 server must accept.
    pub(crate) async fn exchange_code(
        &self,
        token_url: &str,
        code: &str,
        verifier: &str,
        redirect_uri: &str,
    ) -> Result<Tokens> {
        let secret = self.secret()?;
        let client_id = self.config.client_id.as_str();
        let basic = STANDARD.encode(format!("{}:{}", url_encode(client_id), url_encode(secret)));
        let body = url_pairs(&[
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", redirect_uri),
            ("client_id", client_id),
            ("code_verifier", verifier),
        ]);
        let request = self
            .client()?
            .post(token_url)
            .header("authorization", format!("Basic {basic}"))
            .header("content-type", "application/x-www-form-urlencoded")
            .header("accept", "application/json")
            .body(body);
        let (status, body) = self.send(request, "exchanging the code").await?;
        let answer: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
        let error = error_name(answer.get("error"));
        if status == 401 || error == "invalid_client" {
            // `openseat-hub check` cannot find this: only a code shows
            // whether the provider takes the secret.
            return Err(Error::new(
                ErrorCode::AuthProviderMisconfigured,
                format!(
                    "The sign-in provider `{}` does not accept the Hub's client id and secret. \
                     The operator compares `client_id` and the secret in `client_secret_file` \
                     with the provider's registration of the Hub.",
                    self.config.name
                ),
            ));
        }
        if status != 200 || !error.is_empty() {
            let why = if error.is_empty() {
                format!("the provider answered {status} to the code")
            } else {
                format!("the provider answered `{error}` to the code")
            };
            return Err(self.refused(why));
        }
        let text = |name: &str| {
            answer
                .get(name)
                .and_then(Value::as_str)
                .filter(|t| !t.is_empty())
                .map(str::to_owned)
        };
        Ok(Tokens {
            access_token: text("access_token"),
            id_token: text("id_token"),
        })
    }

    /// The address at an `oauth2` provider to send the browser to.
    pub(crate) fn oauth2_authorize_url(&self, flow: &Flow, redirect_uri: &str) -> String {
        let scopes = self.config.scopes.join(" ");
        let challenge = flow.challenge();
        let query = url_pairs(&[
            ("response_type", "code"),
            ("client_id", self.config.client_id.as_str()),
            ("redirect_uri", redirect_uri),
            ("scope", scopes.as_str()),
            ("state", flow.state.as_str()),
            ("code_challenge", challenge.as_str()),
            ("code_challenge_method", "S256"),
        ]);
        with_query(
            self.config.authorize_url.as_deref().unwrap_or_default(),
            &query,
        )
    }

    /// Exchanges the code and asks the user-info address who it is.
    pub(crate) async fn oauth2_identity(
        &self,
        code: &str,
        flow: &Flow,
        redirect_uri: &str,
    ) -> Result<ExternalIdentity> {
        let token_url = self.config.token_url.as_deref().unwrap_or_default();
        let tokens = self
            .exchange_code(token_url, code, &flow.verifier, redirect_uri)
            .await?;
        let Some(access_token) = tokens.access_token else {
            return Err(self.refused("the provider sent no access token"));
        };
        let request = self
            .client()?
            .get(self.config.userinfo_url.as_deref().unwrap_or_default())
            .header("authorization", format!("Bearer {access_token}"))
            .header("accept", "application/json");
        let (status, body) = self.send(request, "asking who signed in").await?;
        if status != 200 {
            return Err(self.refused(format!(
                "the provider answered {status} when asked who signed in"
            )));
        }
        let Ok(Value::Object(claims)) = serde_json::from_slice(&body) else {
            return Err(self.refused("the provider's answer about who signed in is not JSON"));
        };
        // The access token is dropped here; nothing of it is stored.
        self.identity_from(&claims, None)
    }
}
