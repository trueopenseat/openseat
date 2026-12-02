//! An OpenID Connect provider: discovery from the issuer, the provider's
//! published keys, and the validation of an ID token.

use crate::flow::Flow;
use crate::provider::{External, ExternalIdentity, url_pairs};
use crate::{HOUR, MINUTE, SECOND};
use jsonwebtoken::jwk::{Jwk, PublicKeyUse};
use jsonwebtoken::{Algorithm, DecodingKey, Validation};
use openseat_store::model::Millis;
use openseat_types::Result;
use openseat_types::config::is_loopback_http_url;
use serde::Deserialize;
use serde_json::{Map, Value};

/// How long what was discovered from the issuer is used.
const DISCOVERY_LIFE: Millis = HOUR;
/// Keys are fetched again for a token that names an unknown key at most
/// this often.
pub const KEY_REFETCH_INTERVAL: Millis = MINUTE;
/// How far the provider's clock and the Hub's may differ.
pub const CLOCK_LEEWAY: Millis = MINUTE;

/// The signature algorithms accepted: those with a public key. A token
/// that names a shared-secret algorithm, or none, is refused.
const ALGORITHMS: &[Algorithm] = &[
    Algorithm::RS256,
    Algorithm::RS384,
    Algorithm::RS512,
    Algorithm::PS256,
    Algorithm::PS384,
    Algorithm::PS512,
    Algorithm::ES256,
    Algorithm::ES384,
    Algorithm::EdDSA,
];

/// What the issuer publishes about itself.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub(crate) struct Discovery {
    pub issuer: String,
    pub authorization_endpoint: String,
    pub token_endpoint: String,
    pub jwks_uri: String,
}

/// The provider's published keys.
#[derive(Default)]
pub(crate) struct KeyCache {
    keys: Vec<Jwk>,
    loaded: bool,
    /// When keys were last fetched again because of an unknown key.
    refetched_at: Option<Millis>,
}

/// Why an ID token was not accepted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum IdTokenError {
    /// None of the known keys is the one the token names.
    UnknownKey,
    Invalid(String),
}

fn invalid(why: &str) -> IdTokenError {
    IdTokenError::Invalid(why.to_owned())
}

/// The keys of a JWKS document. A key this release cannot read is left
/// out; the others are used.
pub(crate) fn parse_keys(document: &Map<String, Value>) -> Vec<Jwk> {
    let Some(Value::Array(keys)) = document.get("keys") else {
        return Vec::new();
    };
    keys.iter()
        .filter_map(|key| serde_json::from_value::<Jwk>(key.clone()).ok())
        .filter(|key| key.common.public_key_use != Some(PublicKeyUse::Encryption))
        .collect()
}

/// Validates an ID token: its signature against `keys`, the issuer, the
/// audience, the expiry and the nonce. Returns its claims.
pub(crate) fn verify_id_token(
    token: &str,
    keys: &[Jwk],
    issuer: &str,
    client_id: &str,
    nonce: &str,
    now: Millis,
) -> std::result::Result<Map<String, Value>, IdTokenError> {
    let header =
        jsonwebtoken::decode_header(token).map_err(|_| invalid("the ID token is not a JWT"))?;
    if !ALGORITHMS.contains(&header.alg) {
        return Err(invalid(
            "the ID token is not signed with a public-key algorithm",
        ));
    }
    let key = match &header.kid {
        Some(kid) => keys
            .iter()
            .find(|key| key.common.key_id.as_deref() == Some(kid)),
        // A token that names no key can only be checked when there is no
        // choice.
        None if keys.len() == 1 => keys.first(),
        None => None,
    };
    let Some(key) = key else {
        return Err(IdTokenError::UnknownKey);
    };
    let key = DecodingKey::from_jwk(key)
        .map_err(|_| invalid("the provider's key for the ID token cannot be used"))?;
    let mut validation = Validation::new(header.alg);
    validation.set_audience(&[client_id]);
    validation.set_issuer(&[issuer]);
    validation.set_required_spec_claims(&["exp", "iss", "aud"]);
    // The times are checked below, against the Hub's clock.
    validation.validate_exp = false;
    validation.validate_nbf = false;
    let data =
        jsonwebtoken::decode::<Map<String, Value>>(token, &key, &validation).map_err(|e| {
            use jsonwebtoken::errors::ErrorKind;
            invalid(match e.kind() {
                ErrorKind::InvalidIssuer => "the ID token is from another issuer",
                ErrorKind::InvalidAudience => "the ID token is for another client",
                ErrorKind::InvalidSignature => "the signature of the ID token is wrong",
                ErrorKind::MissingRequiredClaim(_) => "the ID token lacks a required claim",
                ErrorKind::InvalidAlgorithm => "the ID token's algorithm does not fit its key",
                _ => "the ID token is not valid",
            })
        })?;
    let claims = data.claims;
    let seconds = |name: &str| claims.get(name).and_then(Value::as_i64);
    let now_seconds = now / SECOND;
    let leeway = CLOCK_LEEWAY / SECOND;
    match seconds("exp") {
        Some(exp) if exp + leeway > now_seconds => {}
        _ => return Err(invalid("the ID token has expired")),
    }
    if seconds("nbf").is_some_and(|nbf| nbf > now_seconds + leeway) {
        return Err(invalid("the ID token is not valid yet"));
    }
    // A token for several audiences says which one it was issued to.
    if let Some(azp) = claims.get("azp")
        && azp.as_str() != Some(client_id)
    {
        return Err(invalid("the ID token was issued to another client"));
    }
    let sent = claims.get("nonce").and_then(Value::as_str).unwrap_or("");
    if sent.is_empty()
        || !openseat_secrets::token_hash_matches(sent, &openseat_secrets::token_hash(nonce))
    {
        return Err(invalid(
            "the ID token does not belong to this sign-in (its nonce is wrong)",
        ));
    }
    Ok(claims)
}

impl External {
    fn issuer(&self) -> &str {
        self.config.issuer.as_deref().unwrap_or_default()
    }

    /// What the issuer publishes. At the start of a sign-in (`fresh`) it
    /// is read again, so that a provider that is down is reported here,
    /// by the Hub, and not by a browser that finds no page. The steps
    /// after it use what was read, for at most an hour.
    pub(crate) async fn discovered(&self, now: Millis, fresh: bool) -> Result<Discovery> {
        let mut cached = self.discovery.lock().await;
        if let Some((discovery, at)) = cached.as_ref()
            && !fresh
            && now - at < DISCOVERY_LIFE
            && now >= *at
        {
            return Ok(discovery.clone());
        }
        let issuer = self.issuer();
        let address = format!(
            "{}/.well-known/openid-configuration",
            issuer.trim_end_matches('/')
        );
        let document = self
            .send_for_object(self.client()?.get(address), "reading its configuration")
            .await?;
        let discovery: Discovery = serde_json::from_value(Value::Object(document))
            .map_err(|_| self.unavailable("its published configuration is incomplete"))?;
        if discovery.issuer != issuer {
            return Err(self.misconfigured(format!(
                "the provider at `{issuer}` says its issuer is `{}`; set `issuer` to exactly \
                 what the provider publishes",
                discovery.issuer
            )));
        }
        for address in [
            &discovery.authorization_endpoint,
            &discovery.token_endpoint,
            &discovery.jwks_uri,
        ] {
            if !address.starts_with("https://") && !is_loopback_http_url(address) {
                return Err(self.misconfigured(format!(
                    "the provider publishes the address `{address}`, which is not HTTPS"
                )));
            }
        }
        *cached = Some((discovery.clone(), now));
        Ok(discovery)
    }

    async fn fetch_keys(&self, jwks_uri: &str) -> Result<Vec<Jwk>> {
        let document = self
            .send_for_object(self.client()?.get(jwks_uri), "reading its keys")
            .await?;
        Ok(parse_keys(&document))
    }

    /// The address at the provider to send the browser to.
    pub(crate) async fn oidc_authorize_url(
        &self,
        flow: &Flow,
        redirect_uri: &str,
        sign_in_again: bool,
        now: Millis,
    ) -> Result<String> {
        let discovery = self.discovered(now, true).await?;
        let scopes = self.config.scopes.join(" ");
        let challenge = flow.challenge();
        let mut pairs = vec![
            ("response_type", "code"),
            ("client_id", self.config.client_id.as_str()),
            ("redirect_uri", redirect_uri),
            ("scope", scopes.as_str()),
            ("state", flow.state.as_str()),
            ("nonce", flow.nonce.as_str()),
            ("code_challenge", challenge.as_str()),
            ("code_challenge_method", "S256"),
        ];
        if sign_in_again {
            pairs.push(("prompt", "login"));
            pairs.push(("max_age", "0"));
        }
        Ok(with_query(
            &discovery.authorization_endpoint,
            &url_pairs(&pairs),
        ))
    }

    /// Exchanges the code and validates the ID token.
    pub(crate) async fn oidc_identity(
        &self,
        code: &str,
        flow: &Flow,
        redirect_uri: &str,
        now: Millis,
    ) -> Result<ExternalIdentity> {
        let discovery = self.discovered(now, false).await?;
        let tokens = self
            .exchange_code(
                &discovery.token_endpoint,
                code,
                &flow.verifier,
                redirect_uri,
            )
            .await?;
        // The access token is not used and not kept.
        let Some(id_token) = tokens.id_token else {
            return Err(self.refused("the provider sent no ID token"));
        };
        let claims = self
            .id_token_claims(&id_token, &discovery, &flow.nonce, now)
            .await?;
        let auth_time = claims.get("auth_time").and_then(Value::as_i64);
        self.identity_from(&claims, auth_time)
    }

    async fn id_token_claims(
        &self,
        id_token: &str,
        discovery: &Discovery,
        nonce: &str,
        now: Millis,
    ) -> Result<Map<String, Value>> {
        let mut cache = self.keys.lock().await;
        if !cache.loaded {
            cache.keys = self.fetch_keys(&discovery.jwks_uri).await?;
            cache.loaded = true;
        }
        let verify = |keys: &[Jwk]| {
            verify_id_token(
                id_token,
                keys,
                self.issuer(),
                &self.config.client_id,
                nonce,
                now,
            )
        };
        let mut verified = verify(&cache.keys);
        if verified == Err(IdTokenError::UnknownKey) {
            let recently = cache
                .refetched_at
                .is_some_and(|at| now >= at && now - at < KEY_REFETCH_INTERVAL);
            if !recently {
                // The provider may have changed its keys.
                cache.refetched_at = Some(now);
                cache.keys = self.fetch_keys(&discovery.jwks_uri).await?;
                verified = verify(&cache.keys);
            }
        }
        verified.map_err(|e| match e {
            IdTokenError::UnknownKey => {
                self.refused("the ID token is signed with a key the provider does not publish")
            }
            IdTokenError::Invalid(why) => self.refused(why),
        })
    }
}

/// `address` with `query` added to it.
pub(crate) fn with_query(address: &str, query: &str) -> String {
    let joiner = if address.contains('?') { '&' } else { '?' };
    format!("{address}{joiner}{query}")
}
