//! Reading a service's metadata (OpenID Connect discovery, or RFC 8414) to
//! fill the form of an `oauth2` integration.
//!
//! Nothing read here is stored. The call goes through the Hub's own
//! outbound client, so it has the same rules as every other call to a
//! service: https only, no private address unless the operator listed the
//! host, the operator's proxy if any, and no redirect followed. On top of
//! that it ends within [`TIME_LIMIT`] as a whole and reads at most
//! [`MAX_DOCUMENT`] bytes. What goes back is the few fields the form needs;
//! the document itself is never shown, and no error repeats what the remote
//! side said.

use crate::http::{CallError, Outbound, Url, shown};
use openseat_types::api::integrations::DiscoveredIntegration;
use serde_json::Value;
use std::time::Duration;

/// The longest the whole discovery may take.
pub const TIME_LIMIT: Duration = Duration::from_secs(5);
/// The largest metadata document read.
pub const MAX_DOCUMENT: usize = 256 * 1024;
/// The most scopes handed back, and the longest one.
const MAX_SCOPES: usize = 100;
const MAX_SCOPE_LEN: usize = 255;

/// Why discovery gave nothing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DiscoverError {
    /// The address is not one the Hub may use.
    Invalid(String),
    /// The service could not be read, or its document is not usable.
    Failed(String),
}

/// The addresses to try for `url`, in order, and whether `url` is an
/// issuer (so the document must name it).
fn candidates(url: &Url) -> Result<(Vec<Url>, Option<String>), DiscoverError> {
    if url.query().is_some() || url.fragment().is_some() {
        return Err(DiscoverError::Invalid(
            "the discovery address must not have a query or a fragment".to_owned(),
        ));
    }
    if url.path().contains("/.well-known/") {
        return Ok((vec![url.clone()], None));
    }
    let issuer = url.as_str().trim_end_matches('/').to_owned();
    let path = url.path().trim_end_matches('/');
    let origin = shown(url);
    let first = format!("{issuer}/.well-known/openid-configuration");
    let second = format!("{origin}/.well-known/oauth-authorization-server{path}");
    let parse = |text: String| {
        Url::parse(&text)
            .map_err(|_| DiscoverError::Invalid("the discovery address is not a URL".to_owned()))
    };
    Ok((vec![parse(first)?, parse(second)?], Some(issuer)))
}

/// One address: the document, or why not. Reasons are fixed texts.
async fn fetch(out: &Outbound, url: &Url) -> Result<Value, DiscoverError> {
    let failed = |why: &str| DiscoverError::Failed(format!("{}: {why}", shown(url)));
    let request = out
        .request(reqwest::Method::GET, url.clone())
        .header(reqwest::header::ACCEPT, "application/json");
    out.check(url).await.map_err(|e| match e {
        CallError::Refused(why) => DiscoverError::Invalid(why),
        _ => failed("the service could not be reached"),
    })?;
    let mut response = request
        .send()
        .await
        .map_err(|_| failed("the service could not be reached"))?;
    let status = response.status().as_u16();
    if status != 200 {
        return Err(failed(&format!("it answered {status}")));
    }
    if response
        .content_length()
        .is_some_and(|n| n > MAX_DOCUMENT as u64)
    {
        return Err(failed("the document is larger than allowed"));
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| failed("the answer could not be read"))?
    {
        if body.len() + chunk.len() > MAX_DOCUMENT {
            return Err(failed("the document is larger than allowed"));
        }
        body.extend_from_slice(&chunk);
    }
    serde_json::from_slice::<Value>(&body)
        .ok()
        .filter(Value::is_object)
        .ok_or_else(|| failed("the answer is not a JSON document"))
}

fn text<'a>(doc: &'a Value, key: &str) -> Option<&'a str> {
    doc.get(key)?.as_str().filter(|s| !s.is_empty())
}

/// An address of the document, if it is https with a host.
fn https_address(doc: &Value, key: &str) -> Option<String> {
    let value = text(doc, key)?;
    let url = Url::parse(value).ok()?;
    (url.scheme() == "https"
        && url.host_str().is_some()
        && url.username().is_empty()
        && url.password().is_none())
    .then(|| value.to_owned())
}

fn list<'a>(doc: &'a Value, key: &str) -> Vec<&'a str> {
    doc.get(key)
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default()
}

/// What the form takes from a document. `issuer` is the address the
/// administrator gave when it was an issuer.
fn read(
    doc: &Value,
    issuer: Option<&str>,
    at: &Url,
) -> Result<DiscoveredIntegration, DiscoverError> {
    let failed = |why: &str| DiscoverError::Failed(format!("{}: {why}", shown(at)));
    let named = text(doc, "issuer").ok_or_else(|| failed("the document names no issuer"))?;
    if let Some(wanted) = issuer
        && named.trim_end_matches('/') != wanted.trim_end_matches('/')
    {
        return Err(failed("the document names another issuer than the address"));
    }
    let authorize_url = https_address(doc, "authorization_endpoint")
        .ok_or_else(|| failed("the document has no https authorization_endpoint"))?;
    let token_url = https_address(doc, "token_endpoint")
        .ok_or_else(|| failed("the document has no https token_endpoint"))?;
    let userinfo_url = https_address(doc, "userinfo_endpoint");
    let revoke_url = https_address(doc, "revocation_endpoint");
    let claims = list(doc, "claims_supported");
    let account_name_field = ["preferred_username", "email"]
        .into_iter()
        .find(|c| claims.contains(c))
        .map(str::to_owned);
    let mut scopes_supported: Vec<String> = Vec::new();
    for scope in list(doc, "scopes_supported") {
        let usable = !scope.is_empty()
            && scope.len() <= MAX_SCOPE_LEN
            && scope
                .bytes()
                .all(|b| b.is_ascii_graphic() && b != b'"' && b != b'\\');
        if usable
            && !scopes_supported.iter().any(|s| s == scope)
            && scopes_supported.len() < MAX_SCOPES
        {
            scopes_supported.push(scope.to_owned());
        }
    }
    Ok(DiscoveredIntegration {
        issuer: named.to_owned(),
        account_id_field: userinfo_url.as_ref().map(|_| "sub".to_owned()),
        authorize_url,
        token_url,
        userinfo_url,
        revoke_url,
        account_name_field,
        scopes_supported,
        client_credentials: list(doc, "grant_types_supported").contains(&"client_credentials"),
    })
}

/// Reads the metadata of the service at `address`: its issuer, or the full
/// address of its metadata document.
pub async fn discover(
    out: &Outbound,
    address: &str,
) -> Result<DiscoveredIntegration, DiscoverError> {
    let url = Url::parse(address.trim())
        .map_err(|_| DiscoverError::Invalid("the discovery address is not a URL".to_owned()))?;
    if url.scheme() != "https" {
        return Err(DiscoverError::Invalid(format!(
            "the discovery address `{}` must begin with https://",
            shown(&url)
        )));
    }
    let (tries, issuer) = candidates(&url)?;
    let run = async {
        let mut reasons = Vec::new();
        for (n, at) in tries.iter().enumerate() {
            let outcome = match fetch(out, at).await {
                Ok(doc) => read(&doc, issuer.as_deref(), at),
                Err(e) => Err(e),
            };
            match outcome {
                Ok(found) => return Ok(found),
                // A refused address is refused for the next one too.
                Err(DiscoverError::Invalid(why)) if n == 0 => {
                    return Err(DiscoverError::Invalid(why));
                }
                Err(DiscoverError::Invalid(why) | DiscoverError::Failed(why)) => reasons.push(why),
            }
        }
        Err(DiscoverError::Failed(format!(
            "no usable metadata was found ({})",
            reasons.join("; ")
        )))
    };
    match tokio::time::timeout(TIME_LIMIT, run).await {
        Ok(result) => result,
        Err(_) => Err(DiscoverError::Failed(format!(
            "the service at {} did not answer within {} seconds",
            shown(&url),
            TIME_LIMIT.as_secs()
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn at() -> Url {
        Url::parse("https://id.example.com/.well-known/openid-configuration").unwrap()
    }

    #[test]
    fn an_issuer_is_tried_two_ways_and_a_document_address_one() {
        let (tries, issuer) =
            candidates(&Url::parse("https://id.example.com/realms/x/").unwrap()).unwrap();
        assert_eq!(issuer.as_deref(), Some("https://id.example.com/realms/x"));
        assert_eq!(
            tries.iter().map(Url::as_str).collect::<Vec<_>>(),
            [
                "https://id.example.com/realms/x/.well-known/openid-configuration",
                "https://id.example.com/.well-known/oauth-authorization-server/realms/x",
            ]
        );
        let (tries, issuer) = candidates(&at()).unwrap();
        assert_eq!((tries.len(), issuer), (1, None));
        assert!(candidates(&Url::parse("https://id.example.com/?a=1").unwrap()).is_err());
    }

    #[test]
    fn the_form_takes_only_what_it_needs() {
        let doc = json!({
            "issuer": "https://id.example.com/",
            "authorization_endpoint": "https://id.example.com/a",
            "token_endpoint": "https://id.example.com/t",
            "userinfo_endpoint": "https://id.example.com/u",
            "revocation_endpoint": "http://id.example.com/r",
            "claims_supported": ["sub", "email"],
            "scopes_supported": ["openid", "email", "openid", "bad\"one"],
            "grant_types_supported": ["authorization_code", "client_credentials"],
            "secret_thing": "x"
        });
        let found = read(&doc, Some("https://id.example.com"), &at()).unwrap();
        assert_eq!(found.revoke_url, None);
        assert_eq!(found.account_id_field.as_deref(), Some("sub"));
        assert_eq!(found.account_name_field.as_deref(), Some("email"));
        assert_eq!(found.scopes_supported, ["openid", "email"]);
        assert!(found.client_credentials);
        let mut other = doc.clone();
        other["issuer"] = json!("https://evil.example.com");
        assert!(read(&other, Some("https://id.example.com"), &at()).is_err());
        let mut plain = doc.clone();
        plain["token_endpoint"] = json!("http://id.example.com/t");
        assert!(read(&plain, None, &at()).is_err());
        let mut no_userinfo = doc;
        no_userinfo
            .as_object_mut()
            .unwrap()
            .remove("userinfo_endpoint");
        no_userinfo["claims_supported"] = json!(["preferred_username", "email"]);
        let found = read(&no_userinfo, None, &at()).unwrap();
        assert_eq!(found.account_id_field, None);
        assert_eq!(
            found.account_name_field.as_deref(),
            Some("preferred_username")
        );
    }
}
