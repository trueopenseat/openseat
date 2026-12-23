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

use crate::http::{CallError, Outbound, Url, same_origin, shown, unreachable};
use openseat_types::api::integrations::DiscoveredIntegration;
use serde_json::Value;
use std::time::Duration;

/// The longest the whole discovery may take.
pub const TIME_LIMIT: Duration = Duration::from_secs(5);
/// The largest metadata document read.
pub const MAX_DOCUMENT: usize = 256 * 1024;
/// The most scopes handed back, and the longest one.
const MAX_SCOPES: usize = 100;
const MAX_SCOPE_LEN: usize = 128;
/// The longest address handed back, in bytes.
const MAX_ADDRESS: usize = 2048;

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
    // A name that resolves to a private address is refused by the
    // connector, as a literal private address is by `check`.
    let mut response = request.send().await.map_err(|e| match unreachable(e) {
        CallError::Refused(why) => DiscoverError::Invalid(why),
        _ => failed("the service could not be reached"),
    })?;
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

/// An address from a document, parsed: ASCII graphic characters only (so
/// no control character and no Unicode, a Unicode host is refused, not
/// converted), at most [`MAX_ADDRESS`] bytes, https with a host and no
/// user name. What is handed back is the parsed form.
fn address(value: &str) -> Option<Url> {
    if value.len() > MAX_ADDRESS || !value.bytes().all(|b| b.is_ascii_graphic()) {
        return None;
    }
    let url = Url::parse(value).ok()?;
    (url.scheme() == "https"
        && url.host_str().is_some()
        && url.username().is_empty()
        && url.password().is_none()
        && url.as_str().len() <= MAX_ADDRESS)
        .then_some(url)
}

/// An address of the document, if it is a usable https address.
fn https_address(doc: &Value, key: &str) -> Option<String> {
    address(text(doc, key)?).map(|url| url.as_str().to_owned())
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
    let named = text(doc, "issuer")
        .ok_or_else(|| failed("the document names no issuer"))
        .and_then(|t| {
            address(t)
                .filter(|u| u.query().is_none() && u.fragment().is_none())
                .ok_or_else(|| failed("the document's issuer is not a usable https address"))
        })?;
    let named_text = named.as_str().trim_end_matches('/').to_owned();
    match issuer {
        Some(wanted) => {
            if named_text != wanted.trim_end_matches('/') {
                return Err(failed("the document names another issuer than the address"));
            }
        }
        // The address given was the document's own: its issuer must be
        // the same service.
        None => {
            if !same_origin(&named, at) {
                return Err(failed(
                    "the document's issuer is not on the host of its address",
                ));
            }
        }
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
        issuer: named_text,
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
    if address.len() > MAX_ADDRESS {
        return Err(DiscoverError::Invalid(
            "the discovery address is too long".to_owned(),
        ));
    }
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

    #[tokio::test]
    async fn a_name_that_resolves_to_a_private_address_is_refused_and_not_retried() {
        let out = Outbound::new(&crate::http::OutboundConfig {
            allow_private_hosts: Vec::new(),
            private_hosts_key: None,
            proxy: None,
            extra_roots: None,
        })
        .unwrap();
        for address in ["https://127.0.0.1:9/x", "https://localhost:9/x"] {
            let found = discover(&out, address).await;
            assert!(
                matches!(found, Err(DiscoverError::Invalid(_))),
                "{address}: {found:?}"
            );
        }
    }

    fn document() -> Value {
        json!({
            "issuer": "https://id.example.com",
            "authorization_endpoint": "https://id.example.com/a",
            "token_endpoint": "https://id.example.com/t",
        })
    }

    #[test]
    fn an_address_that_is_too_long_or_has_odd_characters_is_not_taken() {
        let mut doc = document();
        doc["userinfo_endpoint"] = json!(format!("https://id.example.com/{}", "a".repeat(2048)));
        doc["revocation_endpoint"] = json!("https://id.example.com/r\u{7}x");
        let found = read(&doc, None, &at()).unwrap();
        assert_eq!((found.userinfo_url, found.revoke_url), (None, None));
        for bad in [
            "https://id.example.com/a\nb",
            "https://id.example.com/a b",
            "https://id.example.com/caf\u{e9}",
        ] {
            let mut doc = document();
            doc["token_endpoint"] = json!(bad);
            assert!(read(&doc, None, &at()).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_unicode_host_is_refused_not_converted() {
        let mut doc = document();
        doc["authorization_endpoint"] = json!("https://b\u{fc}cher.example.com/a");
        assert!(read(&doc, None, &at()).is_err());
        let mut doc = document();
        doc["revocation_endpoint"] = json!("https://b\u{fc}cher.example.com/r");
        assert_eq!(read(&doc, None, &at()).unwrap().revoke_url, None);
    }

    #[test]
    fn what_comes_back_is_the_parsed_form() {
        let mut doc = document();
        doc["authorization_endpoint"] = json!("HTTPS://ID.Example.com:443/a/../b");
        let found = read(&doc, None, &at()).unwrap();
        assert_eq!(found.authorize_url, "https://id.example.com/b");
    }

    #[test]
    fn the_issuer_must_be_a_usable_https_address_on_the_documents_host() {
        for bad in [
            "http://id.example.com",
            "https://id.example.com/?a=1",
            "https://other.example.com",
            "https://id.example.com:8443",
            "not a url",
        ] {
            let mut doc = document();
            doc["issuer"] = json!(bad);
            assert!(read(&doc, None, &at()).is_err(), "{bad}");
        }
        // Named by an issuer address, the document still has to match it.
        let mut doc = document();
        doc["issuer"] = json!("https://other.example.com");
        assert!(read(&doc, Some("https://other.example.com/x"), &at()).is_err());
    }

    #[test]
    fn the_scope_list_is_bounded() {
        let mut doc = document();
        let many: Vec<String> = (0..150).map(|n| format!("scope{n}")).collect();
        doc["scopes_supported"] = json!(many);
        assert_eq!(read(&doc, None, &at()).unwrap().scopes_supported.len(), 100);
        let mut doc = document();
        doc["scopes_supported"] = json!(["ok", "a".repeat(129), "has space", "tab\t", "caf\u{e9}"]);
        assert_eq!(read(&doc, None, &at()).unwrap().scopes_supported, ["ok"]);
    }
}
