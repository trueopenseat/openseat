//! The OAuth calls: code exchange with PKCE, refresh, client credentials,
//! reading the account, revocation.

use crate::http::{Answer, CallError, Outbound};
use crate::template::{ClientAuth, Service};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use openseat_types::api::integrations::{Sensitive, Template};
use reqwest::Method;
use sha2::{Digest, Sha256};

/// Tokens a service gave.
#[derive(Clone, Debug)]
pub struct Granted {
    pub access: Sensitive,
    pub refresh: Option<Sensitive>,
    /// Seconds until the access token ends, if the service said.
    pub expires_in: Option<i64>,
    /// The scopes the service says it granted, if it said.
    pub scopes: Option<Vec<String>>,
}

/// Why a token call did not give tokens.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TokenError {
    /// The service refused: the grant is no longer good.
    Refused(String),
    /// The service could not be asked, or answered something else.
    Failed(String),
}

impl std::fmt::Display for TokenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TokenError::Refused(why) => write!(f, "the service refused: {why}"),
            TokenError::Failed(why) => write!(f, "{why}"),
        }
    }
}

impl From<CallError> for TokenError {
    fn from(e: CallError) -> Self {
        TokenError::Failed(e.to_string())
    }
}

/// `application/x-www-form-urlencoded` text of the pairs.
/// The longest token lifetime taken from a service: ten years.
pub const MAX_EXPIRES_IN: i64 = 10 * 365 * 24 * 3600;

pub fn form_body(pairs: &[(&str, &str)]) -> String {
    let mut url = reqwest::Url::parse("https://form.invalid/").unwrap_or_else(|_| unreachable!());
    url.query_pairs_mut().extend_pairs(pairs);
    url.query().unwrap_or("").to_owned()
}

trait Bodies {
    fn form(self, pairs: &[(&str, &str)]) -> Self;
    fn json_body(self, value: &serde_json::Value) -> Self;
}

impl Bodies for reqwest::RequestBuilder {
    fn form(self, pairs: &[(&str, &str)]) -> Self {
        self.header(
            reqwest::header::CONTENT_TYPE,
            "application/x-www-form-urlencoded",
        )
        .body(form_body(pairs))
    }

    fn json_body(self, value: &serde_json::Value) -> Self {
        self.header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(value.to_string())
    }
}

/// The external account a token belongs to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Account {
    pub id: String,
    pub name: String,
}

/// A random value of 32 bytes, URL-safe base64.
pub fn random_token() -> String {
    // The system's random source failing is not something to carry on
    // from with a guessable value.
    openseat_secrets::random_token().expect("the system's random source works")
}

/// The S256 challenge of a PKCE verifier.
pub fn challenge(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

/// Splits a scope answer: GitHub writes a comma list, others a space list.
pub fn split_scopes(text: &str) -> Vec<String> {
    let mut out: Vec<String> = text
        .split([',', ' '])
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect();
    out.sort();
    out.dedup();
    out
}

async fn token_call(
    out: &Outbound,
    service: &Service,
    client_id: &str,
    client_secret: &Sensitive,
    mut form: Vec<(&str, String)>,
) -> Result<Granted, TokenError> {
    let mut request = out
        .request(Method::POST, service.token.clone())
        .header(reqwest::header::ACCEPT, "application/json");
    match service.client_auth {
        ClientAuth::Body => {
            form.push(("client_id", client_id.to_owned()));
            form.push(("client_secret", client_secret.expose().to_owned()));
        }
        ClientAuth::Basic => {
            request = request.basic_auth(client_id, Some(client_secret.expose()));
        }
    }
    let answer = out
        .send(
            &service.token,
            request.form(
                &form
                    .iter()
                    .map(|(k, v)| (*k, v.as_str()))
                    .collect::<Vec<_>>(),
            ),
        )
        .await?;
    granted(&answer)
}

fn granted(answer: &Answer) -> Result<Granted, TokenError> {
    let json = answer.json();
    if let Some(error) = json.get("error").and_then(|e| e.as_str()) {
        // Only the code: a description may echo what was sent.
        let why = error
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
            .take(64)
            .collect::<String>();
        return Err(if answer.status >= 500 {
            TokenError::Failed(format!("the service answered {}", answer.status))
        } else {
            TokenError::Refused(why)
        });
    }
    if answer.status >= 500 || answer.status == 429 {
        return Err(TokenError::Failed(format!(
            "the service answered {}",
            answer.status
        )));
    }
    if !(200..300).contains(&answer.status) {
        return Err(TokenError::Refused(format!("status {}", answer.status)));
    }
    let access = json
        .get("access_token")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| TokenError::Failed("the service gave no access token".to_owned()))?;
    Ok(Granted {
        access: Sensitive::new(access),
        refresh: json
            .get("refresh_token")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(Sensitive::new),
        // A negative or absurd lifetime from a hostile service is kept in
        // range, so that nothing computed from it overflows.
        expires_in: json
            .get("expires_in")
            .and_then(|v| {
                v.as_i64()
                    .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
            })
            .map(|n| n.clamp(0, MAX_EXPIRES_IN)),
        scopes: json.get("scope").and_then(|v| v.as_str()).map(split_scopes),
    })
}

/// Exchanges an authorization code, with its PKCE verifier.
pub async fn exchange_code(
    out: &Outbound,
    service: &Service,
    client_id: &str,
    client_secret: &Sensitive,
    code: &str,
    verifier: &str,
    redirect_uri: &str,
) -> Result<Granted, TokenError> {
    token_call(
        out,
        service,
        client_id,
        client_secret,
        vec![
            ("grant_type", "authorization_code".to_owned()),
            ("code", code.to_owned()),
            ("redirect_uri", redirect_uri.to_owned()),
            ("code_verifier", verifier.to_owned()),
        ],
    )
    .await
}

pub async fn refresh(
    out: &Outbound,
    service: &Service,
    client_id: &str,
    client_secret: &Sensitive,
    refresh_token: &Sensitive,
) -> Result<Granted, TokenError> {
    token_call(
        out,
        service,
        client_id,
        client_secret,
        vec![
            ("grant_type", "refresh_token".to_owned()),
            ("refresh_token", refresh_token.expose().to_owned()),
        ],
    )
    .await
}

pub async fn client_credentials(
    out: &Outbound,
    service: &Service,
    client_id: &str,
    client_secret: &Sensitive,
    scopes: &[String],
) -> Result<Granted, TokenError> {
    let mut form = vec![("grant_type", "client_credentials".to_owned())];
    if !scopes.is_empty() {
        form.push(("scope", scopes.join(" ")));
    }
    token_call(out, service, client_id, client_secret, form).await
}

/// The headers of an API call with a user's token.
pub fn api_headers(service: &Service, access: &Sensitive) -> reqwest::header::HeaderMap {
    let mut headers = reqwest::header::HeaderMap::new();
    if let Ok(mut value) =
        reqwest::header::HeaderValue::from_str(&format!("Bearer {}", access.expose()))
    {
        value.set_sensitive(true);
        headers.insert(reqwest::header::AUTHORIZATION, value);
    }
    let accept = match service.template {
        Template::Github => "application/vnd.github+json",
        _ => "application/json",
    };
    headers.insert(
        reqwest::header::ACCEPT,
        reqwest::header::HeaderValue::from_static(accept),
    );
    headers
}

/// Reads the account a token belongs to.
pub async fn account(
    out: &Outbound,
    service: &Service,
    access: &Sensitive,
) -> Result<Account, TokenError> {
    let Some(url) = &service.userinfo else {
        return Err(TokenError::Failed(
            "the integration has no address to read the account from".to_owned(),
        ));
    };
    let request = out
        .request(Method::GET, url.clone())
        .headers(api_headers(service, access));
    let answer = out.send(url, request).await?;
    if answer.status == 401 || answer.status == 403 {
        return Err(TokenError::Refused(format!("status {}", answer.status)));
    }
    if !(200..300).contains(&answer.status) {
        return Err(TokenError::Failed(format!(
            "the service answered {} when asked for the account",
            answer.status
        )));
    }
    let json = answer.json();
    let text = |field: &str| {
        json.get(field).and_then(|v| match v {
            serde_json::Value::String(s) if !s.is_empty() => Some(s.clone()),
            serde_json::Value::Number(n) => Some(n.to_string()),
            _ => None,
        })
    };
    let id = text(&service.account_id_field).ok_or_else(|| {
        TokenError::Failed(format!("the account has no `{}`", service.account_id_field))
    })?;
    let name = text(&service.account_name_field).unwrap_or_else(|| id.clone());
    Ok(Account {
        id: id.chars().take(255).collect(),
        name: name.chars().take(255).collect(),
    })
}

/// Asks the service to revoke a token, where it offers that. Returns
/// whether it said it did.
/// How a request to revoke a token ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Revocation {
    Done,
    /// The service has no way to revoke a token.
    NotOffered,
    /// The service answered with this status.
    Refused(u16),
    /// The service could not be asked.
    Failed(String),
}

impl Revocation {
    pub fn done(&self) -> bool {
        *self == Revocation::Done
    }
}

pub async fn revoke(
    out: &Outbound,
    service: &Service,
    client_id: &str,
    client_secret: &Sensitive,
    token: &Sensitive,
) -> Revocation {
    let Some(url) = &service.revoke else {
        return Revocation::NotOffered;
    };
    let request = match service.template {
        Template::Github => out
            .request(Method::DELETE, url.clone())
            .basic_auth(client_id, Some(client_secret.expose()))
            .header(reqwest::header::ACCEPT, "application/vnd.github+json")
            .json_body(&serde_json::json!({ "access_token": token.expose() })),
        Template::Gitlab => out.request(Method::POST, url.clone()).form(&[
            ("client_id", client_id),
            ("client_secret", client_secret.expose()),
            ("token", token.expose()),
        ]),
        Template::Oauth2 => out
            .request(Method::POST, url.clone())
            .basic_auth(client_id, Some(client_secret.expose()))
            .form(&[("token", token.expose())]),
    };
    match out.send(url, request).await {
        Ok(answer) if (200..300).contains(&answer.status) => Revocation::Done,
        Ok(answer) => Revocation::Refused(answer.status),
        Err(e) => Revocation::Failed(e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_challenge_is_rfc_7636s() {
        // RFC 7636, appendix B.
        assert_eq!(
            challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
        assert_ne!(random_token(), random_token());
        assert_eq!(random_token().len(), 43);
    }

    #[test]
    fn scopes_split_on_commas_and_spaces() {
        assert_eq!(split_scopes("repo,read:user"), vec!["read:user", "repo"]);
        assert_eq!(split_scopes("a b  a"), vec!["a", "b"]);
        assert!(split_scopes("").is_empty());
    }

    #[test]
    fn a_lifetime_out_of_range_is_kept_in_range() {
        let answer = |expires: &str| Answer {
            status: 200,
            headers: Default::default(),
            body: format!(r#"{{"access_token":"a","expires_in":{expires}}}"#).into_bytes(),
        };
        let lifetime = |expires: &str| granted(&answer(expires)).unwrap().expires_in;
        assert_eq!(lifetime("3600"), Some(3600));
        assert_eq!(lifetime("\"60\""), Some(60));
        assert_eq!(lifetime("-5"), Some(0));
        assert_eq!(lifetime("9223372036854775807"), Some(MAX_EXPIRES_IN));
        assert_eq!(lifetime("1e300"), None);
        let none = Answer {
            status: 200,
            headers: Default::default(),
            body: br#"{"access_token":"a"}"#.to_vec(),
        };
        let g = granted(&none).unwrap();
        assert_eq!((g.expires_in, g.refresh.is_none()), (None, true));
    }

    #[test]
    fn an_answer_shows_no_body_in_debug() {
        let answer = Answer {
            status: 200,
            headers: Default::default(),
            body: br#"{"access_token":"sbxtok-secret"}"#.to_vec(),
        };
        let shown = format!("{answer:?}");
        assert!(!shown.contains("sbxtok"), "{shown}");
        assert!(shown.contains("200"), "{shown}");
    }

    #[test]
    fn an_error_answer_is_a_refusal_without_its_description() {
        let answer = Answer {
            status: 400,
            headers: Default::default(),
            body: br#"{"error":"invalid_grant","error_description":"token abc"}"#.to_vec(),
        };
        assert_eq!(
            granted(&answer).unwrap_err(),
            TokenError::Refused("invalid_grant".into())
        );
        let ok = Answer {
            status: 200,
            headers: Default::default(),
            body: br#"{"access_token":"t","refresh_token":"r","expires_in":"60","scope":"a,b"}"#
                .to_vec(),
        };
        let g = granted(&ok).unwrap();
        assert_eq!(g.access.expose(), "t");
        assert_eq!(g.expires_in, Some(60));
        assert_eq!(g.scopes, Some(vec!["a".into(), "b".into()]));
        assert!(!format!("{g:?}").contains("\"t\""));
    }
}
