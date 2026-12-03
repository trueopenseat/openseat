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
/// How long it counts as just read, at the start of a sign-in.
pub const DISCOVERY_FRESH: Millis = 5 * SECOND;
/// How long a failure to read it is remembered. For these seconds a
/// sign-in is answered with the failure and the issuer is not asked: a
/// provider that is down is not sent a request for every sign-in that
/// starts, and a sign-in does not wait for an answer that will not come.
pub const DISCOVERY_FAILED_LIFE: Millis = 3 * SECOND;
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

/// What is known of what an issuer publishes, and the one request for
/// it that is under way.
///
/// The lock is never held while the provider is asked, nor while one
/// caller waits for another: it guards a few assignments.
#[derive(Default)]
pub(crate) struct DiscoveryCache {
    state: std::sync::Mutex<DiscoveryState>,
}

#[derive(Default)]
struct DiscoveryState {
    /// What was read last, and when the request for it began.
    known: Option<(Discovery, Millis)>,
    /// The last failure, and when the request that failed began. Unset
    /// by a success.
    failed: Option<(openseat_types::Error, Millis)>,
    /// Where the answer of the request under way will appear. One
    /// request at a time: the others who need an answer wait for it.
    fetching: Option<Answer>,
}

type Answer = tokio::sync::watch::Receiver<Option<Result<Discovery>>>;

/// What a caller does who found nothing usable.
enum Turn {
    Ask(tokio::sync::watch::Sender<Option<Result<Discovery>>>),
    Wait(Answer),
}

/// Held by the caller that asks the provider. If that caller goes away
/// before it has an answer, the request is no longer under way, and one
/// of those who waited asks instead.
struct Asking<'a> {
    cache: &'a DiscoveryCache,
    answered: bool,
}

impl Drop for Asking<'_> {
    fn drop(&mut self) {
        if !self.answered {
            self.cache.lock().fetching = None;
        }
    }
}

impl DiscoveryCache {
    fn lock(&self) -> std::sync::MutexGuard<'_, DiscoveryState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Records the answer to the request that began at `began` and is
    /// now over. An answer never replaces what a later request read.
    fn answered(&self, result: &Result<Discovery>, began: Millis) {
        let mut state = self.lock();
        state.fetching = None;
        match result {
            Ok(discovery) => {
                if state.known.as_ref().is_none_or(|(_, at)| *at <= began) {
                    state.known = Some((discovery.clone(), began));
                }
                if state.failed.as_ref().is_some_and(|(_, at)| *at <= began) {
                    state.failed = None;
                }
            }
            Err(error) => {
                let newer = |at: Millis| at > began;
                if !state.known.as_ref().is_some_and(|(_, at)| newer(*at))
                    && !state.failed.as_ref().is_some_and(|(_, at)| newer(*at))
                {
                    state.failed = Some((error.clone(), began));
                }
            }
        }
    }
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

/// Whether what an issuer publishes can be used. `Err` says why not.
///
/// An address over plain HTTP is accepted only on the loopback interface,
/// and only when the configured issuer is such an address itself: a
/// provider reached over HTTPS must not be able to send the client secret
/// to a port of the Hub's own machine.
pub(crate) fn check_discovery(
    discovery: &Discovery,
    issuer: &str,
) -> std::result::Result<(), String> {
    if discovery.issuer != issuer {
        return Err(format!(
            "the provider at `{issuer}` says its issuer is `{}`; set `issuer` to exactly what \
             the provider publishes",
            discovery.issuer
        ));
    }
    let loopback = is_loopback_http_url(issuer);
    for address in [
        &discovery.authorization_endpoint,
        &discovery.token_endpoint,
        &discovery.jwks_uri,
    ] {
        let allowed =
            address.starts_with("https://") || (loopback && is_loopback_http_url(address));
        if !allowed {
            return Err(format!(
                "the provider publishes the address `{address}`, which is not HTTPS"
            ));
        }
    }
    Ok(())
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
        Some(exp) if exp.saturating_add(leeway) > now_seconds => {}
        _ => return Err(invalid("the ID token has expired")),
    }
    if seconds("nbf").is_some_and(|nbf| nbf > now_seconds.saturating_add(leeway)) {
        return Err(invalid("the ID token is not valid yet"));
    }
    // A token for several audiences must say which one it was issued to,
    // and that must be this client; a token for one audience may say it.
    let several = matches!(claims.get("aud"), Some(Value::Array(all)) if all.len() > 1);
    match claims.get("azp") {
        Some(azp) if azp.as_str() != Some(client_id) => {
            return Err(invalid("the ID token was issued to another client"));
        }
        None if several => {
            return Err(invalid(
                "the ID token is for several clients and does not say it was issued to this one",
            ));
        }
        _ => {}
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
    /// by the Hub, and not by a browser that finds no page; what was read
    /// in the last few seconds counts as fresh, so that many starts cause
    /// few requests. The steps after it use what was read, for at most an
    /// hour.
    ///
    /// One request to the issuer is under way at a time. A caller that
    /// needs an answer while one is under way waits for that answer and
    /// sends no request of its own, so a provider that answers slowly
    /// gets one request, not one for every sign-in that starts meanwhile.
    /// A failure is remembered for [`DISCOVERY_FAILED_LIFE`] and given to
    /// those who would ask in that time.
    ///
    /// No lock is held while the provider is asked or waited for: a
    /// provider that answers slowly must not hold up the callbacks of
    /// other sign-ins, which only need what is known already.
    pub(crate) async fn discovered(&self, now: Millis, fresh: bool) -> Result<Discovery> {
        let life = if fresh {
            DISCOVERY_FRESH
        } else {
            DISCOVERY_LIFE
        };
        let within = |at: Millis, life: Millis| now >= at && now - at < life;
        loop {
            let turn = {
                let mut state = self.discovery.lock();
                if let Some((discovery, at)) = &state.known
                    && within(*at, life)
                {
                    return Ok(discovery.clone());
                }
                if let Some(answer) = &state.fetching {
                    Turn::Wait(answer.clone())
                } else if let Some((error, at)) = &state.failed
                    && within(*at, DISCOVERY_FAILED_LIFE)
                {
                    return Err(error.clone());
                } else {
                    let (answer, waiting) = tokio::sync::watch::channel(None);
                    state.fetching = Some(waiting);
                    Turn::Ask(answer)
                }
            };
            match turn {
                Turn::Ask(answer) => {
                    let mut asking = Asking {
                        cache: &self.discovery,
                        answered: false,
                    };
                    let result = self.discover().await;
                    self.discovery.answered(&result, now);
                    asking.answered = true;
                    // Nobody may be waiting.
                    let _ = answer.send(Some(result.clone()));
                    return result;
                }
                Turn::Wait(mut answer) => {
                    if let Ok(result) = answer.wait_for(Option::is_some).await
                        && let Some(result) = result.clone()
                    {
                        return result;
                    }
                    // Whoever asked went away without an answer: look
                    // again, and ask if nobody else does.
                }
            }
        }
    }

    async fn discover(&self) -> Result<Discovery> {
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
        check_discovery(&discovery, issuer).map_err(|why| self.misconfigured(why))?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use jsonwebtoken::{EncodingKey, Header};
    use serde_json::json;

    const NOW: Millis = 1_767_225_600_000;
    const ISSUER: &str = "https://login.example.com";
    const CLIENT: &str = "openseat";
    const NONCE: &str = "the nonce of this sign-in";

    struct Key {
        signing: EncodingKey,
        jwk: Value,
    }

    fn key(kid: &str) -> Key {
        let pair = rcgen::KeyPair::generate().unwrap();
        let point = pair.public_key_raw();
        Key {
            signing: EncodingKey::from_ec_der(&pair.serialize_der()),
            jwk: json!({
                "kty": "EC", "crv": "P-256", "use": "sig", "alg": "ES256", "kid": kid,
                "x": URL_SAFE_NO_PAD.encode(&point[1..33]),
                "y": URL_SAFE_NO_PAD.encode(&point[33..65]),
            }),
        }
    }

    fn keys(of: &[&Key]) -> Vec<Jwk> {
        let document = json!({ "keys": of.iter().map(|k| k.jwk.clone()).collect::<Vec<_>>() });
        parse_keys(document.as_object().unwrap())
    }

    fn claims() -> Value {
        json!({
            "iss": ISSUER, "aud": CLIENT, "sub": "8f2c", "nonce": NONCE,
            "iat": NOW / 1000, "exp": NOW / 1000 + 300,
        })
    }

    fn token(key: &Key, kid: Option<&str>, claims: &Value) -> String {
        let mut header = Header::new(Algorithm::ES256);
        header.kid = kid.map(str::to_owned);
        jsonwebtoken::encode(&header, claims, &key.signing).unwrap()
    }

    fn check(token: &str, keys: &[Jwk]) -> std::result::Result<Map<String, Value>, IdTokenError> {
        verify_id_token(token, keys, ISSUER, CLIENT, NONCE, NOW)
    }

    #[track_caller]
    fn refused(token: &str, keys: &[Jwk], why: &str) {
        match check(token, keys) {
            Err(IdTokenError::Invalid(said)) => assert!(said.contains(why), "{said}"),
            other => panic!("expected a refusal about {why:?}, got {other:?}"),
        }
    }

    #[test]
    fn a_valid_id_token_gives_its_claims() {
        let key = key("k1");
        let claims = check(&token(&key, Some("k1"), &claims()), &keys(&[&key])).unwrap();
        assert_eq!(claims["sub"], "8f2c");
        // An audience may be a list that holds the client.
        let mut several = self::claims();
        several["aud"] = json!([CLIENT, "another"]);
        several["azp"] = json!(CLIENT);
        check(&token(&key, Some("k1"), &several), &keys(&[&key])).unwrap();
    }

    #[test]
    fn each_wrong_claim_is_refused() {
        let key = key("k1");
        let keys = keys(&[&key]);
        let with = |name: &str, value: Value| {
            let mut claims = claims();
            claims[name] = value;
            token(&key, Some("k1"), &claims)
        };
        let without = |name: &str| {
            let mut claims = claims();
            claims.as_object_mut().unwrap().remove(name);
            token(&key, Some("k1"), &claims)
        };
        refused(
            &with("iss", json!("https://evil.example")),
            &keys,
            "another issuer",
        );
        refused(
            &with("iss", json!(format!("{ISSUER}/"))),
            &keys,
            "another issuer",
        );
        refused(&with("aud", json!("another")), &keys, "another client");
        refused(
            &with("aud", json!(["another", "third"])),
            &keys,
            "another client",
        );
        refused(
            &with("azp", json!("another")),
            &keys,
            "issued to another client",
        );
        // For several clients, and silent about which one it was issued to.
        refused(
            &with("aud", json!([CLIENT, "another"])),
            &keys,
            "several clients",
        );
        // A list of one is one audience.
        check(&with("aud", json!([CLIENT])), &keys).unwrap();
        // Times at the edge of what a number can hold are refused or
        // accepted, and never overflow.
        let _ = check(&with("exp", json!(i64::MAX)), &keys);
        let _ = check(&with("exp", json!(u64::MAX)), &keys);
        check(&with("exp", json!(i64::MIN)), &keys).unwrap_err();
        refused(&with("nbf", json!(i64::MAX)), &keys, "not valid yet");
        check(&with("nbf", json!(i64::MIN)), &keys).unwrap();
        refused(&with("nonce", json!("another nonce")), &keys, "nonce");
        refused(&with("nonce", json!("")), &keys, "nonce");
        refused(&without("nonce"), &keys, "nonce");
        refused(&without("exp"), &keys, "required claim");
        refused(&without("iss"), &keys, "required claim");
        refused(&without("aud"), &keys, "required claim");
        let seconds = NOW / 1000;
        // Expired, beyond what clocks may differ by.
        refused(&with("exp", json!(seconds - 61)), &keys, "expired");
        check(&with("exp", json!(seconds - 30)), &keys).unwrap();
        // Not valid yet.
        refused(&with("nbf", json!(seconds + 120)), &keys, "not valid yet");
        check(&with("nbf", json!(seconds + 30)), &keys).unwrap();
    }

    #[test]
    fn a_signature_of_another_key_is_refused() {
        let ours = key("k1");
        // Another key that claims the id of ours.
        let theirs = key("k1");
        refused(
            &token(&theirs, Some("k1"), &claims()),
            &keys(&[&ours]),
            "signature",
        );
        // A changed payload under a good signature.
        let good = token(&ours, Some("k1"), &claims());
        let mut parts: Vec<&str> = good.split('.').collect();
        let mut other = claims();
        other["sub"] = json!("someone else");
        let payload = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&other).unwrap());
        parts[1] = &payload;
        refused(&parts.join("."), &keys(&[&ours]), "signature");
    }

    #[test]
    fn a_key_the_hub_does_not_know_is_reported_as_such() {
        let known = key("k1");
        let new = key("k2");
        let token_of_new = token(&new, Some("k2"), &claims());
        assert_eq!(
            check(&token_of_new, &keys(&[&known])),
            Err(IdTokenError::UnknownKey)
        );
        check(&token_of_new, &keys(&[&known, &new])).unwrap();
        // A token that names no key is checked only when there is one key.
        let unnamed = token(&known, None, &claims());
        check(&unnamed, &keys(&[&known])).unwrap();
        assert_eq!(
            check(&unnamed, &keys(&[&known, &new])),
            Err(IdTokenError::UnknownKey)
        );
        assert_eq!(check(&unnamed, &[]), Err(IdTokenError::UnknownKey));
    }

    #[test]
    fn a_token_without_a_public_key_signature_is_refused() {
        let key = key("k1");
        let keys = keys(&[&key]);
        let part = |value: &Value| URL_SAFE_NO_PAD.encode(serde_json::to_vec(value).unwrap());
        // No signature at all.
        let unsigned = format!(
            "{}.{}.",
            part(&json!({"alg": "none", "typ": "JWT", "kid": "k1"})),
            part(&claims())
        );
        assert!(check(&unsigned, &keys).is_err());
        // Signed with a shared secret: here the public key's own bytes,
        // which anyone can read.
        let mut header = Header::new(Algorithm::HS256);
        header.kid = Some("k1".to_owned());
        let secret = serde_json::to_vec(&key.jwk).unwrap();
        let forged =
            jsonwebtoken::encode(&header, &claims(), &EncodingKey::from_secret(&secret)).unwrap();
        refused(&forged, &keys, "public-key algorithm");
        refused("not a token", &keys, "not a JWT");
        refused("", &keys, "not a JWT");
    }

    #[test]
    fn keys_this_release_cannot_read_are_left_out() {
        let good = key("k1");
        let document = json!({ "keys": [
            {"kty": "FUTURE", "kid": "k0", "material": "?"},
            good.jwk,
            {"kty": "EC", "crv": "P-256", "use": "enc", "kid": "k9", "x": "AA", "y": "AA"},
            "not a key",
        ]});
        let keys = parse_keys(document.as_object().unwrap());
        assert_eq!(keys.len(), 1);
        assert_eq!(keys[0].common.key_id.as_deref(), Some("k1"));
        assert!(parse_keys(json!({"keys": "none"}).as_object().unwrap()).is_empty());
        assert!(parse_keys(json!({}).as_object().unwrap()).is_empty());
    }

    #[test]
    fn plain_http_addresses_are_accepted_only_from_an_issuer_on_this_machine() {
        let published = |issuer: &str, token: &str| Discovery {
            issuer: issuer.to_owned(),
            authorization_endpoint: format!("{issuer}/authorize"),
            token_endpoint: token.to_owned(),
            jwks_uri: format!("{issuer}/keys"),
        };
        let https = "https://login.example.com";
        let local = "http://127.0.0.1:5556";
        check_discovery(&published(https, "https://login.example.com/token"), https).unwrap();
        check_discovery(&published(local, "http://127.0.0.1:5556/token"), local).unwrap();
        // An issuer over HTTPS that names a port of the Hub's own machine.
        let why = check_discovery(&published(https, "http://127.0.0.1:6379/"), https).unwrap_err();
        assert!(why.contains("not HTTPS"), "{why}");
        let why = check_discovery(&published(https, "http://localhost/token"), https).unwrap_err();
        assert!(why.contains("not HTTPS"), "{why}");
        // Plain HTTP elsewhere, whatever the issuer.
        for issuer in [https, local] {
            check_discovery(&published(issuer, "http://login.example.com/token"), issuer)
                .unwrap_err();
        }
        // Another issuer than the configured one.
        let why = check_discovery(
            &published("https://evil.example", "https://evil.example/t"),
            https,
        )
        .unwrap_err();
        assert!(why.contains("says its issuer is"), "{why}");
    }

    #[test]
    fn a_query_is_added_to_an_address_with_or_without_one() {
        assert_eq!(with_query("https://a/b", "x=1"), "https://a/b?x=1");
        assert_eq!(with_query("https://a/b?t=2", "x=1"), "https://a/b?t=2&x=1");
    }

    // ----- reading what the issuer publishes -----

    use crate::provider::{External, ProviderSetup};
    use std::io::{Read, Write};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
    use std::time::{Duration, Instant};

    /// An issuer on this machine that publishes its configuration, and
    /// nothing else. A test says how long an answer takes and whether it
    /// is a failure.
    struct Issuer {
        provider: Arc<External>,
        asked: Arc<AtomicU32>,
        delay: Arc<AtomicU64>,
        failing: Arc<AtomicBool>,
    }

    fn issuer() -> Issuer {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let asked = Arc::new(AtomicU32::new(0));
        let delay = Arc::new(AtomicU64::new(0));
        let failing = Arc::new(AtomicBool::new(false));
        let (counted, waits, fails, issuer) = (
            Arc::clone(&asked),
            Arc::clone(&delay),
            Arc::clone(&failing),
            url.clone(),
        );
        // The thread ends with the test process.
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let (counted, waits, fails, issuer) = (
                    Arc::clone(&counted),
                    Arc::clone(&waits),
                    Arc::clone(&fails),
                    issuer.clone(),
                );
                std::thread::spawn(move || {
                    let mut request = Vec::new();
                    let mut buffer = [0u8; 1024];
                    while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                        match stream.read(&mut buffer) {
                            Ok(n) if n > 0 => request.extend_from_slice(&buffer[..n]),
                            _ => return,
                        }
                    }
                    counted.fetch_add(1, Ordering::SeqCst);
                    let failing = fails.load(Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(waits.load(Ordering::SeqCst)));
                    let body = json!({
                        "issuer": issuer,
                        "authorization_endpoint": format!("{issuer}/authorize"),
                        "token_endpoint": format!("{issuer}/token"),
                        "jwks_uri": format!("{issuer}/keys"),
                    })
                    .to_string();
                    let status = if failing { "503 Unavailable" } else { "200 OK" };
                    let _ = write!(
                        stream,
                        "HTTP/1.1 {status}\r\ncontent-type: application/json\r\n\
                         content-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                });
            }
        });
        let config = serde_json::from_value(json!({
            "id": "corp", "name": "Example Corp", "type": "oidc", "issuer": url,
            "client_id": CLIENT, "client_secret_file": "/nonexistent",
        }))
        .unwrap();
        let provider = External::build(vec![ProviderSetup {
            config,
            client_secret: Ok("secret".to_owned()),
        }])
        .pop()
        .unwrap();
        Issuer {
            provider,
            asked,
            delay,
            failing,
        }
    }

    impl Issuer {
        fn asked(&self) -> u32 {
            self.asked.load(Ordering::SeqCst)
        }
    }

    #[tokio::test]
    async fn sign_ins_that_start_at_one_moment_ask_the_provider_once() {
        let issuer = issuer();
        issuer.delay.store(300, Ordering::SeqCst);
        let ask = || issuer.provider.discovered(NOW, true);
        let (a, b, c, d, e) = tokio::join!(ask(), ask(), ask(), ask(), ask());
        for found in [a, b, c, d, e] {
            assert!(found.unwrap().token_endpoint.ends_with("/token"));
        }
        assert_eq!(issuer.asked(), 1);
        // Those that start while the answer is fresh ask nothing either.
        ask().await.unwrap();
        issuer
            .provider
            .discovered(NOW + DISCOVERY_FRESH - 1, true)
            .await
            .unwrap();
        assert_eq!(issuer.asked(), 1);
        issuer
            .provider
            .discovered(NOW + DISCOVERY_FRESH, true)
            .await
            .unwrap();
        assert_eq!(issuer.asked(), 2);
    }

    #[tokio::test]
    async fn a_failure_is_remembered_for_a_few_seconds_and_no_longer() {
        let issuer = issuer();
        issuer.failing.store(true, Ordering::SeqCst);
        issuer.delay.store(100, Ordering::SeqCst);
        // Those that wait for the request that fails get its failure.
        let ask = |at| issuer.provider.discovered(at, true);
        let (a, b, c) = tokio::join!(ask(NOW), ask(NOW), ask(NOW));
        for failed in [a, b, c] {
            let error = failed.unwrap_err();
            assert_eq!(
                error.code,
                openseat_types::ErrorCode::AuthProviderUnavailable
            );
        }
        assert_eq!(issuer.asked(), 1);
        // For the next seconds the provider is not asked again, at a
        // start or at a callback, and the answer is the same failure.
        issuer.delay.store(0, Ordering::SeqCst);
        for (at, fresh) in [(NOW + 1, true), (NOW + DISCOVERY_FAILED_LIFE - 1, false)] {
            let error = issuer.provider.discovered(at, fresh).await.unwrap_err();
            assert_eq!(
                error.code,
                openseat_types::ErrorCode::AuthProviderUnavailable
            );
        }
        assert_eq!(issuer.asked(), 1);
        // Then it is asked again; it still fails, and that is remembered
        // from then on.
        ask(NOW + DISCOVERY_FAILED_LIFE).await.unwrap_err();
        assert_eq!(issuer.asked(), 2);
        ask(NOW + DISCOVERY_FAILED_LIFE + 1).await.unwrap_err();
        assert_eq!(issuer.asked(), 2);
        // A provider that is back is found at the next request, and the
        // failure is forgotten.
        issuer.failing.store(false, Ordering::SeqCst);
        ask(NOW + 2 * DISCOVERY_FAILED_LIFE).await.unwrap();
        assert_eq!(issuer.asked(), 3);
        ask(NOW + 2 * DISCOVERY_FAILED_LIFE + 1).await.unwrap();
        assert_eq!(issuer.asked(), 3);
    }

    #[tokio::test]
    async fn a_failure_at_a_start_leaves_callbacks_what_was_read_before() {
        let issuer = issuer();
        let known = issuer.provider.discovered(NOW, true).await.unwrap();
        issuer.failing.store(true, Ordering::SeqCst);
        let later = NOW + DISCOVERY_FRESH;
        issuer.provider.discovered(later, true).await.unwrap_err();
        // A sign-in that is on its way back completes.
        assert_eq!(
            issuer.provider.discovered(later, false).await.unwrap(),
            known
        );
        assert_eq!(issuer.asked(), 2);
    }

    #[tokio::test]
    async fn a_callback_does_not_wait_for_the_request_a_start_is_making() {
        let issuer = issuer();
        issuer.provider.discovered(NOW, true).await.unwrap();
        issuer.delay.store(1_000, Ordering::SeqCst);
        let later = NOW + DISCOVERY_FRESH;
        let start = issuer.provider.discovered(later, true);
        let callback = async {
            // After the start has sent its request.
            tokio::time::sleep(Duration::from_millis(200)).await;
            let began = Instant::now();
            issuer.provider.discovered(later, false).await.unwrap();
            began.elapsed()
        };
        let (started, took) = tokio::join!(start, callback);
        started.unwrap();
        assert!(took < Duration::from_millis(500), "{took:?}");
        assert_eq!(issuer.asked(), 2);
    }

    #[tokio::test]
    async fn when_the_one_who_asks_goes_away_another_who_waits_asks() {
        let issuer = issuer();
        issuer.delay.store(400, Ordering::SeqCst);
        // The first caller's request is dropped before its answer came:
        // its browser went away.
        let gone = tokio::time::timeout(
            Duration::from_millis(100),
            issuer.provider.discovered(NOW, true),
        );
        let waits = async {
            tokio::time::sleep(Duration::from_millis(30)).await;
            issuer.provider.discovered(NOW, true).await
        };
        let (gone, found) = tokio::join!(gone, waits);
        assert!(gone.is_err(), "the first caller was to give up");
        found.unwrap();
        assert_eq!(issuer.asked(), 2);
        // Nothing is left under way.
        assert!(issuer.provider.discovery.lock().fetching.is_none());
    }

    #[test]
    fn the_answer_of_an_older_request_does_not_replace_what_a_newer_one_read() {
        let cache = DiscoveryCache::default();
        let read = |token: &str| Discovery {
            issuer: ISSUER.to_owned(),
            authorization_endpoint: format!("{ISSUER}/authorize"),
            token_endpoint: format!("{ISSUER}/{token}"),
            jwks_uri: format!("{ISSUER}/keys"),
        };
        let failure =
            || openseat_types::Error::new(openseat_types::ErrorCode::AuthProviderUnavailable, "x");
        let known = |cache: &DiscoveryCache| cache.lock().known.clone();
        cache.answered(&Ok(read("newer")), 2_000);
        // A request that began earlier and took longer.
        cache.answered(&Ok(read("older")), 1_000);
        assert_eq!(known(&cache), Some((read("newer"), 2_000)));
        // Nor does its failure count against what is known since.
        cache.answered(&Err(failure()), 1_500);
        assert!(cache.lock().failed.is_none());
        // A later answer replaces it, and a later failure is remembered
        // beside it.
        cache.answered(&Ok(read("latest")), 3_000);
        assert_eq!(known(&cache), Some((read("latest"), 3_000)));
        cache.answered(&Err(failure()), 4_000);
        assert_eq!(known(&cache), Some((read("latest"), 3_000)));
        assert_eq!(cache.lock().failed.as_ref().map(|(_, at)| *at), Some(4_000));
        // An older success does not hide the newer failure; a newer one
        // clears it.
        cache.answered(&Ok(read("late")), 3_500);
        assert!(cache.lock().failed.is_some());
        cache.answered(&Ok(read("last")), 4_000);
        assert!(cache.lock().failed.is_none());
    }
}
