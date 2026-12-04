//! A sign-in provider for tests: OpenID Connect discovery, published keys
//! that can be changed, the authorize, token and user-info addresses, and
//! plain OAuth 2.0 with the same addresses. It runs inside the test
//! process and needs no container.
//!
//! Nobody types a password here. A test says who "signs in" next
//! ([`Idp::next_user`]); the authorize address then answers at once with a
//! code, as a provider does after a person signed in. A test can also ask
//! for an ID token that is wrong in one way ([`Idp::tamper`]).

#![allow(dead_code)]

use axum::Router;
use axum::extract::{Form, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

pub const CLIENT_ID: &str = "openseat-test";
pub const CLIENT_SECRET: &str = "a secret of the test provider";

/// A person at the provider.
#[derive(Clone, Debug)]
pub struct Person {
    /// The unchanging identifier.
    pub sub: String,
    /// A numeric identifier, as services without OIDC give.
    pub id: u64,
    pub username: String,
    pub email: String,
    /// `None`: the provider sends no `email_verified` claim.
    pub email_verified: Option<bool>,
    /// `None`: the provider sends no groups claim.
    pub groups: Option<Vec<String>>,
}

impl Person {
    pub fn new(sub: &str, id: u64, username: &str, groups: &[&str]) -> Person {
        Person {
            sub: sub.to_owned(),
            id,
            username: username.to_owned(),
            email: format!("{username}@example.com"),
            email_verified: None,
            groups: Some(groups.iter().map(|g| (*g).to_owned()).collect()),
        }
    }
}

/// One way in which the next ID token is wrong.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tamper {
    None,
    WrongNonce,
    WrongAudience,
    WrongIssuer,
    Expired,
    /// Signed with a key the provider does not publish.
    UnpublishedKey,
}

struct Key {
    kid: String,
    signing: EncodingKey,
    jwk: Value,
}

fn new_key(kid: &str) -> Key {
    let pair = rcgen::KeyPair::generate().expect("a P-256 key");
    // An uncompressed point: 0x04, then X and Y of 32 bytes each.
    let point = pair.public_key_raw();
    assert_eq!(point.len(), 65);
    Key {
        kid: kid.to_owned(),
        signing: EncodingKey::from_ec_der(&pair.serialize_der()),
        jwk: json!({
            "kty": "EC", "crv": "P-256", "use": "sig", "alg": "ES256", "kid": kid,
            "x": URL_SAFE_NO_PAD.encode(&point[1..33]),
            "y": URL_SAFE_NO_PAD.encode(&point[33..65]),
        }),
    }
}

struct Code {
    person: Person,
    nonce: Option<String>,
    challenge: String,
    redirect_uri: String,
}

struct Inner {
    issuer: String,
    key: Mutex<Key>,
    people: Mutex<HashMap<String, Person>>,
    next: Mutex<Option<String>>,
    tamper: Mutex<Tamper>,
    /// Seconds since the epoch; `None` means now.
    auth_time: Mutex<Option<i64>>,
    codes: Mutex<HashMap<String, Code>>,
    access: Mutex<HashMap<String, Person>>,
    key_fetches: AtomicU32,
    discovery_fetches: AtomicU32,
    /// How long the configuration takes to be answered, in milliseconds.
    discovery_delay: AtomicU32,
    serial: AtomicU32,
    /// The query of the last authorize request.
    last_authorize: Mutex<HashMap<String, String>>,
}

/// The running provider.
pub struct Idp {
    inner: Arc<Inner>,
    pub port: u16,
    serving: tokio::task::JoinHandle<()>,
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

impl Idp {
    /// Starts a provider on a free port of this machine.
    pub fn start(runtime: &tokio::runtime::Runtime) -> Idp {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let inner = Arc::new(Inner {
            issuer: format!("http://127.0.0.1:{port}"),
            key: Mutex::new(new_key("key-1")),
            people: Mutex::new(HashMap::new()),
            next: Mutex::new(None),
            tamper: Mutex::new(Tamper::None),
            auth_time: Mutex::new(None),
            codes: Mutex::new(HashMap::new()),
            access: Mutex::new(HashMap::new()),
            key_fetches: AtomicU32::new(0),
            discovery_fetches: AtomicU32::new(0),
            discovery_delay: AtomicU32::new(0),
            serial: AtomicU32::new(0),
            last_authorize: Mutex::new(HashMap::new()),
        });
        let router = Router::new()
            .route("/.well-known/openid-configuration", get(discovery))
            .route("/keys", get(keys))
            .route("/authorize", get(authorize))
            .route("/token", post(token))
            .route("/userinfo", get(userinfo))
            .with_state(Arc::clone(&inner));
        let serving = runtime.spawn(async move {
            let listener = tokio::net::TcpListener::from_std(listener).unwrap();
            let _ = axum::serve(listener, router).await;
        });
        Idp {
            inner,
            port,
            serving,
        }
    }

    pub fn issuer(&self) -> String {
        self.inner.issuer.clone()
    }

    /// Adds a person, or replaces the one with the same `sub`.
    pub fn person(&self, person: Person) {
        self.inner
            .people
            .lock()
            .unwrap()
            .insert(person.sub.clone(), person);
    }

    /// Who signs in at the next authorize request.
    pub fn next_user(&self, sub: &str) {
        *self.inner.next.lock().unwrap() = Some(sub.to_owned());
    }

    pub fn tamper(&self, how: Tamper) {
        *self.inner.tamper.lock().unwrap() = how;
    }

    /// The `auth_time` of the ID tokens that follow, as seconds before now.
    pub fn signed_in_seconds_ago(&self, seconds: Option<i64>) {
        *self.inner.auth_time.lock().unwrap() = seconds;
    }

    /// Replaces the signing key with a new one under a new key id, as a
    /// provider does from time to time.
    pub fn rotate_key(&self) {
        let n = self.inner.serial.fetch_add(1, Ordering::Relaxed) + 2;
        *self.inner.key.lock().unwrap() = new_key(&format!("key-{n}"));
    }

    /// How often the published configuration was fetched.
    pub fn discovery_fetches(&self) -> u32 {
        self.inner.discovery_fetches.load(Ordering::Relaxed)
    }

    /// Makes the provider take this long to answer with its configuration.
    pub fn slow_discovery(&self, milliseconds: u32) {
        self.inner
            .discovery_delay
            .store(milliseconds, Ordering::Relaxed);
    }

    /// How often the keys were fetched.
    pub fn key_fetches(&self) -> u32 {
        self.inner.key_fetches.load(Ordering::Relaxed)
    }

    /// A parameter of the last authorize request.
    pub fn asked(&self, name: &str) -> Option<String> {
        self.inner.last_authorize.lock().unwrap().get(name).cloned()
    }

    /// Stops answering: connections are refused from now on.
    pub fn stop(&self) {
        self.serving.abort();
    }
}

impl Drop for Idp {
    fn drop(&mut self) {
        self.serving.abort();
    }
}

async fn discovery(State(idp): State<Arc<Inner>>) -> Response {
    idp.discovery_fetches.fetch_add(1, Ordering::Relaxed);
    let delay = idp.discovery_delay.load(Ordering::Relaxed);
    if delay > 0 {
        tokio::time::sleep(std::time::Duration::from_millis(u64::from(delay))).await;
    }
    let issuer = &idp.issuer;
    axum::Json(json!({
        "issuer": issuer,
        "authorization_endpoint": format!("{issuer}/authorize"),
        "token_endpoint": format!("{issuer}/token"),
        "userinfo_endpoint": format!("{issuer}/userinfo"),
        "jwks_uri": format!("{issuer}/keys"),
        "response_types_supported": ["code"],
        "id_token_signing_alg_values_supported": ["ES256"],
    }))
    .into_response()
}

async fn keys(State(idp): State<Arc<Inner>>) -> Response {
    idp.key_fetches.fetch_add(1, Ordering::Relaxed);
    let jwk = idp.key.lock().unwrap().jwk.clone();
    // A key of a kind the Hub cannot read stands beside the usable one: it
    // must be skipped, not make the whole set unreadable.
    axum::Json(json!({ "keys": [ { "kty": "FUTURE", "kid": "other" }, jwk ] })).into_response()
}

fn random() -> String {
    let mut bytes = [0u8; 24];
    getrandom::fill(&mut bytes).unwrap();
    URL_SAFE_NO_PAD.encode(bytes)
}

async fn authorize(
    State(idp): State<Arc<Inner>>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    *idp.last_authorize.lock().unwrap() = query.clone();
    let get = |name: &str| query.get(name).cloned().unwrap_or_default();
    if get("response_type") != "code"
        || get("client_id") != CLIENT_ID
        || get("code_challenge_method") != "S256"
        || get("code_challenge").is_empty()
    {
        return (StatusCode::BAD_REQUEST, "bad authorize request").into_response();
    }
    let who = idp.next.lock().unwrap().clone();
    let person = who.and_then(|sub| idp.people.lock().unwrap().get(&sub).cloned());
    let redirect_uri = get("redirect_uri");
    let state = get("state");
    let Some(person) = person else {
        // Nobody signed in: the person pressed Cancel.
        let to = format!("{redirect_uri}?error=access_denied&state={state}");
        return (StatusCode::FOUND, [(header::LOCATION, to)]).into_response();
    };
    let code = random();
    idp.codes.lock().unwrap().insert(
        code.clone(),
        Code {
            person,
            nonce: query.get("nonce").cloned(),
            challenge: get("code_challenge"),
            redirect_uri: redirect_uri.clone(),
        },
    );
    let to = format!("{redirect_uri}?code={code}&state={state}");
    (StatusCode::FOUND, [(header::LOCATION, to)]).into_response()
}

fn oauth_error(status: StatusCode, error: &str) -> Response {
    (status, axum::Json(json!({ "error": error }))).into_response()
}

async fn token(
    State(idp): State<Arc<Inner>>,
    headers: HeaderMap,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let expected = format!(
        "Basic {}",
        STANDARD.encode(format!("{CLIENT_ID}:{}", CLIENT_SECRET.replace(' ', "%20")))
    );
    let sent = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if sent != expected {
        return oauth_error(StatusCode::UNAUTHORIZED, "invalid_client");
    }
    let get = |name: &str| form.get(name).cloned().unwrap_or_default();
    // A code works once.
    let Some(code) = idp.codes.lock().unwrap().remove(&get("code")) else {
        return oauth_error(StatusCode::BAD_REQUEST, "invalid_grant");
    };
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(get("code_verifier").as_bytes()));
    if get("grant_type") != "authorization_code"
        || get("redirect_uri") != code.redirect_uri
        || challenge != code.challenge
    {
        return oauth_error(StatusCode::BAD_REQUEST, "invalid_grant");
    }
    let tamper = *idp.tamper.lock().unwrap();
    let now = now();
    let auth_time = now - idp.auth_time.lock().unwrap().unwrap_or(0);
    let person = &code.person;
    let mut claims = json!({
        "iss": if tamper == Tamper::WrongIssuer { "http://127.0.0.1:1/other" } else { idp.issuer.as_str() },
        "aud": if tamper == Tamper::WrongAudience { "another-client" } else { CLIENT_ID },
        "sub": person.sub,
        "iat": now,
        "exp": if tamper == Tamper::Expired { now - 3600 } else { now + 300 },
        "auth_time": auth_time,
        "preferred_username": person.username,
        "email": person.email,
        "name": person.username,
    });
    if let Some(verified) = person.email_verified {
        claims["email_verified"] = json!(verified);
    }
    if let Some(nonce) = &code.nonce {
        claims["nonce"] = json!(if tamper == Tamper::WrongNonce {
            "not-the-nonce"
        } else {
            nonce.as_str()
        });
    }
    if let Some(groups) = &person.groups {
        claims["groups"] = json!(groups);
    }
    let id_token = {
        let key = idp.key.lock().unwrap();
        let mut header = Header::new(Algorithm::ES256);
        header.kid = Some(key.kid.clone());
        if tamper == Tamper::UnpublishedKey {
            let other = new_key("never-published");
            header.kid = Some(other.kid.clone());
            jsonwebtoken::encode(&header, &claims, &other.signing).unwrap()
        } else {
            jsonwebtoken::encode(&header, &claims, &key.signing).unwrap()
        }
    };
    let access_token = random();
    idp.access
        .lock()
        .unwrap()
        .insert(access_token.clone(), person.clone());
    axum::Json(json!({
        "access_token": access_token,
        "token_type": "Bearer",
        "expires_in": 300,
        "id_token": id_token,
    }))
    .into_response()
}

async fn userinfo(State(idp): State<Arc<Inner>>, headers: HeaderMap) -> Response {
    let sent = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .unwrap_or("");
    let Some(person) = idp.access.lock().unwrap().get(sent).cloned() else {
        return oauth_error(StatusCode::UNAUTHORIZED, "invalid_token");
    };
    let mut claims = json!({
        "id": person.id,
        "sub": person.sub,
        "login": person.username,
        "preferred_username": person.username,
        "email": person.email,
    });
    if let Some(groups) = &person.groups {
        claims["groups"] = json!(groups);
    }
    axum::Json(claims).into_response()
}
