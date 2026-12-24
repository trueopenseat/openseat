//! Sign-in through a SAML provider inside the test process (stage 3c, gate
//! G-1, piece 3c.1-B): the Hub's API behind no listener, a clock fixed at
//! the time the stored responses were made for, and the signed responses
//! of `openseat-auth`'s fixtures.
//!
//! The responses answer one request id. A test therefore stores each
//! waiting sign-in itself, with a tracker of that id (the `testing`
//! feature), and the browser's cookie that goes with it. The start of a
//! sign-in through the Hub's address is tested on its own.

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use http_body_util::BodyExt;
use openseat_auth::Clock;
use openseat_auth::accounts::StartCookie;
use openseat_auth::device::DeviceDecision;
use openseat_auth::saml::{Mapping, ServiceProviderAddresses, Setup, SubjectSource, Tracker};
use openseat_auth::saml_flow::{
    AcsPost, BUSY_RETRY_SECONDS, REFUSALS_PER_REQUEST, REFUSED_POSTS_PER_WINDOW, WAITING_CAPS,
    WAITING_IN_ALL, WAITING_PER_NET, WAITING_PER_PREFIX, refusal_reason,
};
use openseat_hub::api::{self, Ctx};
use openseat_hub::startup;
use openseat_hub::state::App;
use openseat_store::model::{SamlRequest, ServerRole, Session, User};
use openseat_store::repo::{EventRepo, GroupRepo, ProviderRepo, SamlRepo, SessionRepo, UserRepo};
use openseat_types::ErrorCode;
use openseat_types::api::device::DeviceRequest;
use openseat_types::api::tokens::TokenScope;
use openseat_types::config::HubConfig;
use openseat_types::id::{SessionId, UserId};
use std::io::Read;
use std::net::IpAddr;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use tower::ServiceExt;

const PROVIDER: &str = "corp";
const SP: &str = "https://hub.example.test/auth/saml/corp/metadata";
const ACS: &str = "https://hub.example.test/auth/saml/corp/acs";
const IDP_SSO: &str = "https://idp.example.test/sso";
/// The request id the stored responses answer.
const REQUEST: &str = "_req-7f3a9c2e5b1d4a68";
const SECOND: i64 = 1000;
const MINUTE: i64 = 60 * SECOND;
/// 2026-12-04T12:00:00Z, the time the stored responses were made for.
const NOW: i64 = 1_796_385_600_000;
/// The `SessionNotOnOrAfter` of `hub-mapping`: 13:00 that day.
const SESSION_END: i64 = NOW + 60 * MINUTE;
const SESSION_COOKIE: &str = "__Host-openseat_session";
const SAML_COOKIE: &str = "__Host-openseat_saml_";

/// The clock that sign-in goes by, set by the test.
struct SetClock(AtomicI64);

impl Clock for SetClock {
    fn now(&self) -> i64 {
        self.0.load(Ordering::Relaxed)
    }
}

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../openseat-auth/tests/fixtures/saml")
        .join(name)
}

fn read_fixture(name: &str) -> Vec<u8> {
    std::fs::read(fixture(name)).unwrap_or_else(|e| panic!("{name}: {e}"))
}

/// A stored response of `cases/hub/`.
fn hub_case(name: &str) -> Vec<u8> {
    read_fixture(&format!("cases/hub/{name}.xml"))
}

/// A client address of the documentation range.
fn client(n: u8) -> IpAddr {
    IpAddr::from([192, 0, 2, n])
}

/// How the provider's attributes are read: the subject from the
/// persistent name id, or from the attribute `oid`.
#[derive(Clone, Copy, PartialEq)]
enum Subject {
    NameId,
    Oid,
}

fn provider_entry(metadata: &Path, subject: Subject) -> String {
    let subject = match subject {
        Subject::NameId => "name_id",
        Subject::Oid => "oid",
    };
    format!(
        "[[auth.providers]]\nid = \"{PROVIDER}\"\nname = \"Example Corp\"\ntype = \"saml\"\nfresh_sign_in = true\n\
         idp_metadata_file = \"{}\"\nsubject = \"{subject}\"\n\
         username_attribute = \"username\"\nemail_attribute = \"email\"\n\
         display_name_attribute = \"displayName\"\ngroups_attribute = \"groups\"\n\
         create_accounts = [\"staff\"]\n\
         [auth.providers.group_map]\n\"staff\" = \"analysts\"\n",
        metadata.display()
    )
}

fn config_text(dir: &Path, server: &str, auth: &str) -> String {
    format!(
        "[server]\nhub_host = \"hub.example.test\"\nlisten = \"127.0.0.1:8443\"\n\
         data_dir = \"{0}/data\"\nkeys_dir = \"{0}/keys\"\n{server}\n\
         [content]\nmode = \"subdomain\"\ndomain = \"apps.example.test\"\n\
         [[interpreters.python]]\nversion = \"3.13\"\npath = \"/usr/bin/python3\"\n\
         [[backends]]\nname = \"testing\"\nkind = \"process\"\ndefault = true\n{auth}",
        dir.display()
    )
}

/// Writes the provider's metadata where the Hub reads it: a file only its
/// owner may change.
fn write_metadata(dir: &Path, metadata: &[u8]) -> PathBuf {
    let path = dir.join("idp-metadata.xml");
    std::fs::write(&path, metadata).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    path
}

/// A waiting sign-in this test stored, and the browser's cookie of it.
struct Waiting {
    key: String,
    nonce: String,
}

impl Waiting {
    fn cookie(&self) -> String {
        format!("{SAML_COOKIE}{}={}", self.key, self.nonce)
    }
}

/// What a waiting sign-in is for.
#[derive(Clone, Default)]
struct Purpose {
    /// The request asked for a new authentication (`ForceAuthn`).
    force: bool,
    /// The sign-in is for an action that needs a recent one.
    fresh: bool,
    /// The device code and user it approves.
    reauth: Option<(String, String)>,
}

struct Answer {
    status: StatusCode,
    set_cookies: Vec<String>,
    location: Option<String>,
    cache_control: Option<String>,
    content_type: Option<String>,
    retry_after: Option<String>,
    body: String,
}

impl Answer {
    fn session(&self) -> Option<String> {
        self.set_cookies.iter().find_map(|c| {
            let rest = c.strip_prefix(&format!("{SESSION_COOKIE}="))?;
            Some(rest.split(';').next().unwrap_or_default().to_owned())
        })
    }
}

/// Percent-encoding of a form value.
fn form_value(value: &str) -> String {
    let mut out = String::new();
    for b in value.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.".contains(&b) {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn percent_decoded(value: &str) -> Vec<u8> {
    let bytes = value.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap();
            out.push(u8::from_str_radix(hex, 16).unwrap());
            i += 3;
        } else {
            out.push(if bytes[i] == b'+' { b' ' } else { bytes[i] });
            i += 1;
        }
    }
    out
}

/// The `AuthnRequest` of an address at the provider (the redirect
/// binding: deflated, then base64).
fn authn_request(redirect: &str) -> String {
    let query = redirect
        .strip_prefix(&format!("{IDP_SSO}?"))
        .unwrap_or_else(|| panic!("not the provider's address: {redirect}"));
    let encoded = query
        .split('&')
        .find_map(|p| p.strip_prefix("SAMLRequest="))
        .unwrap();
    let deflated = STANDARD.decode(percent_decoded(encoded)).unwrap();
    let mut xml = String::new();
    flate2::read::DeflateDecoder::new(&deflated[..])
        .read_to_string(&mut xml)
        .unwrap();
    xml
}

fn forces_authn(redirect: &str) -> bool {
    authn_request(redirect).contains("ForceAuthn=\"true\"")
}

struct Hub {
    _dir: tempfile::TempDir,
    app: Arc<App>,
    router: axum::Router,
    clock: Arc<SetClock>,
    /// The provider as the test sees it, for the trackers of the stored
    /// request.
    setup: Setup,
}

impl Hub {
    async fn start(subject: Subject) -> Hub {
        Self::start_with(subject, &read_fixture("cases/metadata.xml")).await
    }

    async fn start_with(subject: Subject, metadata: &[u8]) -> Hub {
        Self::start_as(subject, metadata, |provider| provider).await
    }

    /// `edit` changes the provider's entry of the configuration, which is
    /// its end.
    async fn start_as(
        subject: Subject,
        metadata: &[u8],
        edit: impl FnOnce(String) -> String,
    ) -> Hub {
        let dir = tempfile::Builder::new()
            .prefix("osh")
            .tempdir_in("/tmp")
            .unwrap();
        let path = write_metadata(dir.path(), metadata);
        let config = HubConfig::parse(&config_text(
            dir.path(),
            "",
            &edit(provider_entry(&path, subject)),
        ))
        .unwrap();
        let clock = Arc::new(SetClock(AtomicI64::new(NOW)));
        let app = startup::build_with_clock(config, None, clock.clone())
            .await
            .unwrap();
        let addresses = ServiceProviderAddresses {
            entity_id: SP.to_owned(),
            acs: ACS.to_owned(),
        };
        let mapping = Mapping {
            subject: SubjectSource::NameId,
            username_attribute: None,
            email_attribute: None,
            display_name_attribute: None,
            groups_attribute: None,
            trust_email: false,
        };
        let setup = Setup::from_metadata(PROVIDER, metadata, &addresses, mapping, NOW).unwrap();
        Hub {
            router: api::router(Arc::clone(&app)),
            app,
            clock,
            setup,
            _dir: dir,
        }
    }

    fn set_time(&self, at: i64) {
        self.clock.0.store(at, Ordering::Relaxed);
    }

    /// Stores a waiting sign-in of `provider` for the stored responses'
    /// request, started 20 seconds before the fixtures' time.
    async fn waiting_of(&self, provider: &str, purpose: Purpose) -> Waiting {
        let mut bytes = [0u8; 16];
        getrandom::fill(&mut bytes).unwrap();
        let key = URL_SAFE_NO_PAD.encode(bytes);
        let mut bytes = [0u8; 32];
        getrandom::fill(&mut bytes).unwrap();
        let nonce = URL_SAFE_NO_PAD.encode(bytes);
        let started = NOW - 20 * SECOND;
        let tracker = Tracker::for_request_id(&self.setup, REQUEST, started, purpose.force);
        let (reauth_device, reauth_user) = match purpose.reauth {
            Some((device, user)) => (Some(device), Some(user)),
            None => (None, None),
        };
        let row = SamlRequest {
            key: key.clone(),
            provider_id: provider.to_owned(),
            nonce_hash: openseat_secrets::token_hash(&nonce),
            request_id: tracker.request_id().to_owned(),
            tracker: tracker.bytes(),
            return_to: "/".to_owned(),
            fresh: purpose.fresh,
            reauth_device,
            reauth_user,
            client_net: "test".to_owned(),
            client_prefix: "test".to_owned(),
            created_at: started,
            expires_at: started + 10 * MINUTE,
        };
        self.app
            .store
            .insert_saml_request(&row, WAITING_CAPS)
            .await
            .unwrap();
        Waiting { key, nonce }
    }

    async fn waiting(&self) -> Waiting {
        self.waiting_of(PROVIDER, Purpose::default()).await
    }

    async fn send(&self, request: Request<Body>, from: IpAddr, https: bool) -> Answer {
        let mut request = request;
        request.extensions_mut().insert(Ctx {
            request_id: "test-request".to_owned(),
            client: from,
            https,
        });
        let response = self.router.clone().oneshot(request).await.unwrap();
        let (parts, body) = response.into_parts();
        let header = |name: header::HeaderName| {
            parts
                .headers
                .get(name)
                .map(|v| v.to_str().unwrap().to_owned())
        };
        Answer {
            status: parts.status,
            set_cookies: parts
                .headers
                .get_all(header::SET_COOKIE)
                .iter()
                .map(|v| v.to_str().unwrap().to_owned())
                .collect(),
            location: header(header::LOCATION),
            cache_control: header(header::CACHE_CONTROL),
            content_type: header(header::CONTENT_TYPE),
            retry_after: header(header::RETRY_AFTER),
            body: String::from_utf8_lossy(&body.collect().await.unwrap().to_bytes()).into_owned(),
        }
    }

    async fn get(&self, path: &str, from: IpAddr) -> Answer {
        let request = Request::get(path).body(Body::empty()).unwrap();
        self.send(request, from, true).await
    }

    /// Posts a form to the assertion consumer address, as a browser that
    /// sends `cookies`.
    async fn post_form(&self, form: String, cookies: &[String], from: IpAddr) -> Answer {
        let mut request = Request::post("/auth/saml/corp/acs")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
        for cookie in cookies {
            request = request.header(header::COOKIE, cookie);
        }
        self.send(request.body(Body::from(form)).unwrap(), from, true)
            .await
    }

    /// Posts a stored response for a waiting sign-in, with its cookie.
    async fn post(&self, xml: &[u8], waiting: &Waiting, from: IpAddr) -> Answer {
        self.post_form(acs_form(xml, &waiting.key), &[waiting.cookie()], from)
            .await
    }

    /// The reason a post is refused for, from the error's detail, or the
    /// error's code; `None` when it signed someone in.
    async fn refusal(
        &self,
        xml: &[u8],
        relay_state: &str,
        cookie_header: &str,
        https: bool,
        from: IpAddr,
    ) -> Option<String> {
        self.refusal_with(xml, relay_state, cookie_header, None, https, from)
            .await
    }

    /// As [`Hub::refusal`], from a browser that also sends the session
    /// cookie `session`.
    async fn refusal_with(
        &self,
        xml: &[u8],
        relay_state: &str,
        cookie_header: &str,
        session: Option<&str>,
        https: bool,
        from: IpAddr,
    ) -> Option<String> {
        let encoded = STANDARD.encode(xml);
        let got = self
            .app
            .auth
            .finish_saml_sign_in(AcsPost {
                provider_id: PROVIDER,
                saml_response: encoded.as_bytes(),
                relay_state,
                cookie_header,
                https,
                session,
                client_addr: from,
            })
            .await;
        match got {
            Ok(_) => None,
            Err(e) => Some(refusal_reason(&e).unwrap_or(e.code.as_str()).to_owned()),
        }
    }

    /// Starts a sign-in from `from` and gives its key.
    async fn start_from(&self, from: IpAddr) -> String {
        let answer = self.get("/auth/signin/corp", from).await;
        assert_eq!(answer.status, StatusCode::FOUND, "{}", answer.body);
        let [cookie] = &answer.set_cookies[..] else {
            panic!("{:?}", answer.set_cookies);
        };
        let (name, _) = cookie.split_once('=').unwrap();
        name.strip_prefix(SAML_COOKIE).unwrap().to_owned()
    }

    /// Whether a sign-in with this key waits.
    async fn waits(&self, key: &str) -> bool {
        self.app.store.saml_request(key).await.unwrap().is_some()
    }

    /// How many sessions sign-ins made for the user `name`.
    async fn sign_ins_of(&self, name: &str) -> usize {
        self.events("sign_in.succeeded")
            .await
            .iter()
            .filter(|e| e["user"] == name)
            .count()
    }

    async fn groups_of(&self, name: &str) -> Vec<String> {
        let user = self.app.store.user_by_name(name).await.unwrap().unwrap();
        self.app
            .store
            .list_groups_of_user(user.id)
            .await
            .unwrap()
            .into_iter()
            .map(|g| g.name)
            .collect()
    }

    async fn events(&self, kind: &str) -> Vec<serde_json::Value> {
        self.app.events.flush().await;
        self.app
            .store
            .list_events(None, None, 1000)
            .await
            .unwrap()
            .into_iter()
            .filter(|e| e.kind == kind)
            .map(|e| e.detail)
            .collect()
    }

    /// Signs `hub-mapping`'s person in and gives the value of the session
    /// cookie.
    async fn sign_in(&self) -> String {
        let waiting = self.waiting().await;
        let answer = self
            .post(&hub_case("hub-mapping"), &waiting, client(1))
            .await;
        assert_eq!(answer.status, StatusCode::SEE_OTHER, "{}", answer.body);
        answer.session().unwrap()
    }
}

fn acs_form(xml: &[u8], relay_state: &str) -> String {
    format!(
        "SAMLResponse={}&RelayState={}",
        form_value(&STANDARD.encode(xml)),
        form_value(relay_state)
    )
}

#[tokio::test]
async fn a_sign_in_starts_at_the_provider_with_a_cookie_of_its_own() {
    let hub = Hub::start(Subject::NameId).await;
    let answer = hub.get("/auth/signin/corp?return=/spaces", client(1)).await;
    assert_eq!(answer.status, StatusCode::FOUND, "{}", answer.body);
    let redirect = answer.location.unwrap();
    let request = authn_request(&redirect);
    // The address the response goes to is the one of the Hub's metadata.
    assert!(request.contains("bindings:HTTP-POST"), "{request}");
    assert!(request.contains(&format!(">{SP}</saml:Issuer>")));
    assert!(!forces_authn(&redirect), "{request}");
    let [cookie] = &answer.set_cookies[..] else {
        panic!("{:?}", answer.set_cookies);
    };
    let (name, rest) = cookie.split_once('=').unwrap();
    let key = name.strip_prefix(SAML_COOKIE).unwrap();
    assert!(rest.ends_with("; Path=/; Secure; HttpOnly; SameSite=None; Max-Age=600"));
    assert!(redirect.contains(&format!("RelayState={key}")));
    // The row holds the nonce's hash, never the nonce.
    let nonce = rest.split(';').next().unwrap();
    let row = hub.app.store.saml_request(key).await.unwrap().unwrap();
    assert_eq!(row.provider_id, PROVIDER);
    assert_eq!(row.nonce_hash, openseat_secrets::token_hash(nonce));
    assert_ne!(row.nonce_hash, nonce);
    assert_eq!(row.return_to, "/spaces");
    assert!(!row.fresh && row.reauth_device.is_none());
    assert_eq!(row.expires_at, NOW + 10 * MINUTE);
    assert!(request.contains(&format!("ID=\"{}\"", row.request_id)));
    assert!(Tracker::from_bytes(&row.tracker).is_some_and(|t| !t.force_authn()));
}

#[tokio::test]
async fn a_signed_response_signs_in_with_the_mapped_groups() {
    let hub = Hub::start(Subject::NameId).await;
    let waiting = hub.waiting().await;
    let answer = hub
        .post(&hub_case("hub-mapping"), &waiting, client(1))
        .await;
    assert_eq!(answer.status, StatusCode::SEE_OTHER, "{}", answer.body);
    assert_eq!(answer.location.as_deref(), Some("/"));
    assert!(
        answer
            .cache_control
            .as_deref()
            .unwrap()
            .contains("no-store")
    );
    let session = answer.session().unwrap();
    // The waiting sign-in's cookie is cleared with the session's set.
    assert!(answer.set_cookies.iter().any(|c| c.starts_with(&format!(
        "{SAML_COOKIE}{}=; Path=/; Secure; HttpOnly; SameSite=None; Max-Age=0",
        waiting.key
    ))));
    assert!(
        hub.app
            .store
            .saml_request(&waiting.key)
            .await
            .unwrap()
            .is_none()
    );
    let user = hub.app.store.user_by_name("member").await.unwrap().unwrap();
    assert_eq!(hub.groups_of("member").await, ["analysts"]);
    let principal = hub
        .app
        .auth
        .authenticate_session(&session, None)
        .await
        .unwrap();
    assert_eq!(principal.user.id, user.id);
    let stored = hub
        .app
        .store
        .session_by_hash(&openseat_secrets::token_hash(&session))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.not_after, Some(SESSION_END));
    let succeeded = hub.events("sign_in.succeeded").await;
    assert_eq!(succeeded[0]["by"], PROVIDER);
}

/// With the dashboard on, a SAML sign-in ends where one with a password
/// does (FE-37).
#[tokio::test]
async fn a_publisher_who_signs_in_through_saml_lands_on_the_dashboard() {
    for (role, landing) in [
        ("publisher", "https://dashboard.example.test/"),
        ("viewer", "/"),
    ] {
        let hub = Hub::start_as(
            Subject::NameId,
            &read_fixture("cases/metadata.xml"),
            |provider| {
                provider.replace(
                    "create_accounts",
                    &format!("default_role = \"{role}\"\ncreate_accounts"),
                ) + "[dashboard]\nenabled = true\nhost = \"dashboard.example.test\"\n"
            },
        )
        .await;
        let waiting = hub.waiting().await;
        let answer = hub
            .post(&hub_case("hub-mapping"), &waiting, client(1))
            .await;
        assert_eq!(answer.status, StatusCode::SEE_OTHER, "{}", answer.body);
        assert_eq!(answer.location.as_deref(), Some(landing), "{role}");
    }
}

#[tokio::test]
async fn groups_absent_are_kept_and_groups_empty_are_cleared() {
    let hub = Hub::start(Subject::NameId).await;
    hub.sign_in().await;
    assert_eq!(hub.groups_of("member").await, ["analysts"]);
    let waiting = hub.waiting().await;
    let answer = hub
        .post(&hub_case("hub-later-no-groups"), &waiting, client(1))
        .await;
    assert_eq!(answer.status, StatusCode::SEE_OTHER, "{}", answer.body);
    assert_eq!(hub.groups_of("member").await, ["analysts"]);
    let unchanged = hub.events("sign_in.groups_unchanged").await;
    assert_eq!(unchanged.len(), 1, "{unchanged:?}");
    let waiting = hub.waiting().await;
    let answer = hub
        .post(&hub_case("hub-later-empty-groups"), &waiting, client(1))
        .await;
    assert_eq!(answer.status, StatusCode::SEE_OTHER, "{}", answer.body);
    assert!(hub.groups_of("member").await.is_empty());
}

#[tokio::test]
async fn the_metadata_address_gives_the_hubs_metadata() {
    let hub = Hub::start(Subject::NameId).await;
    let answer = hub.get("/auth/saml/corp/metadata", client(1)).await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(
        answer.content_type.as_deref(),
        Some("application/samlmetadata+xml")
    );
    assert!(answer.body.contains(&format!("entityID=\"{SP}\"")));
    assert!(answer.body.contains(&format!("Location=\"{ACS}\"")));
    assert!(answer.body.contains("nameid-format:persistent"));
    let other = hub.get("/auth/saml/other/metadata", client(1)).await;
    assert_eq!(other.status, StatusCode::NOT_FOUND);
    let form = hub.post_form(String::new(), &[], client(1)).await;
    assert_ne!(form.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_hub_without_saml_has_no_saml_addresses() {
    let dir = tempfile::Builder::new()
        .prefix("osh")
        .tempdir_in("/tmp")
        .unwrap();
    let config = HubConfig::parse(&config_text(
        dir.path(),
        "allow_insecure_cookies = true",
        "",
    ))
    .unwrap();
    let app = startup::build(config, None).await.unwrap();
    let router = api::router(app);
    for (method, path) in [
        ("GET", "/auth/saml/corp/metadata"),
        ("POST", "/auth/saml/corp/acs"),
    ] {
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from("SAMLResponse=&RelayState="))
            .unwrap();
        request.extensions_mut().insert(Ctx {
            request_id: "test-request".to_owned(),
            client: client(1),
            https: true,
        });
        let response = router.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{method} {path}");
    }
}

/// A post to the address of an id that is no SAML provider's is answered
/// before its body is read: a body that never ends gets its `404`.
#[tokio::test]
async fn a_post_for_another_id_is_answered_before_its_body_is_read() {
    let hub = Hub::start(Subject::NameId).await;
    let endless = futures_util::stream::pending::<Result<Vec<u8>, std::io::Error>>();
    let request = Request::post("/auth/saml/other/acs")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from_stream(endless))
        .unwrap();
    let answer = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        hub.send(request, client(1), true),
    )
    .await
    .expect("the body was waited for");
    assert_eq!(answer.status, StatusCode::NOT_FOUND, "{}", answer.body);
}

#[tokio::test]
async fn a_post_not_bound_to_this_browser_is_refused_before_it_is_read() {
    let hub = Hub::start(Subject::NameId).await;
    let xml = hub_case("hub-mapping");
    let waiting = hub.waiting().await;
    let cookie = waiting.cookie();
    let from = client(1);
    let refused = |reason: &str| Some(reason.to_owned());
    // No cookie, or the cookie of another sign-in.
    assert_eq!(
        hub.refusal(&xml, &waiting.key, "", true, from).await,
        refused("cookie")
    );
    let other = hub.waiting().await;
    let wrong = format!("{SAML_COOKIE}{}={}", waiting.key, other.nonce);
    assert_eq!(
        hub.refusal(&xml, &waiting.key, &wrong, true, from).await,
        refused("cookie")
    );
    // Cookie tossing: a second cookie of the same name, set by a sibling
    // host, or one without the `__Host-` prefix.
    let tossed = format!("{cookie}; {wrong}");
    assert_eq!(
        hub.refusal(&xml, &waiting.key, &tossed, true, from).await,
        refused("cookie")
    );
    let tossed = format!("{wrong}; {cookie}");
    assert_eq!(
        hub.refusal(&xml, &waiting.key, &tossed, true, from).await,
        refused("cookie")
    );
    let unprefixed = cookie.replacen("__Host-", "", 1);
    assert_eq!(
        hub.refusal(&xml, &waiting.key, &unprefixed, true, from)
            .await,
        refused("cookie")
    );
    // Over plain HTTP no SAML cookie is read.
    assert_eq!(
        hub.refusal(&xml, &waiting.key, &cookie, false, from).await,
        refused("cookie")
    );
    // A RelayState that is not a key, or names no waiting sign-in.
    assert_eq!(
        hub.refusal(&xml, "", &cookie, true, from).await,
        refused("relay_state")
    );
    assert_eq!(
        hub.refusal(&xml, "../../etc", &cookie, true, from).await,
        refused("relay_state")
    );
    let unknown = "A".repeat(22);
    let unknown_cookie = format!("{SAML_COOKIE}{unknown}={}", waiting.nonce);
    assert_eq!(
        hub.refusal(&xml, &unknown, &unknown_cookie, true, from)
            .await,
        refused("no_request")
    );
    // A sign-in of another provider.
    let theirs = hub.waiting_of("other", Purpose::default()).await;
    assert_eq!(
        hub.refusal(&xml, &theirs.key, &theirs.cookie(), true, from)
            .await,
        refused("no_request")
    );
    // None of that ended the sign-in.
    assert_eq!(
        hub.refusal(&xml, &waiting.key, &cookie, true, from).await,
        None
    );
    assert_eq!(hub.sign_ins_of("member").await, 1);
}

#[tokio::test]
async fn a_sign_in_waits_ten_minutes() {
    let hub = Hub::start(Subject::NameId).await;
    let waiting = hub.waiting().await;
    // Started 20 seconds before the fixtures' time: over at 9:40 after it.
    hub.set_time(NOW + 9 * MINUTE + 40 * SECOND);
    let reason = hub
        .refusal(
            &hub_case("hub-mapping"),
            &waiting.key,
            &waiting.cookie(),
            true,
            client(1),
        )
        .await;
    assert_eq!(reason.as_deref(), Some("no_request"));
    hub.app.auth.sweep().await.unwrap();
    assert!(
        hub.app
            .store
            .saml_request(&waiting.key)
            .await
            .unwrap()
            .is_none()
    );
}

/// The attack set of `openseat-auth`'s fixtures through the Hub: every case
/// that must be refused is refused by the library, after the binding to
/// the browser held, and signs no one in.
#[tokio::test]
async fn the_attack_set_is_refused_through_the_hub() {
    let hub = Hub::start(Subject::NameId).await;
    let cases = String::from_utf8(read_fixture("cases/cases.tsv")).unwrap();
    let mut n = 0u8;
    for line in cases.lines().filter(|l| !l.starts_with('#')) {
        let mut fields = line.split('\t');
        let (Some(case), Some("refuse")) = (fields.next(), fields.next()) else {
            continue;
        };
        n += 1;
        // A sign-in of its own: three refused responses end one.
        let waiting = hub.waiting().await;
        let xml = read_fixture(&format!("cases/{case}.xml"));
        let reason = hub
            .refusal(&xml, &waiting.key, &waiting.cookie(), true, client(n))
            .await
            .unwrap_or_else(|| panic!("{case} signed someone in"));
        assert!(
            !["relay_state", "no_request", "cookie", "replayed"].contains(&reason.as_str()),
            "{case}: {reason}"
        );
    }
    assert!(n > 40, "{n}");
    assert!(
        hub.app
            .store
            .user_by_name("member")
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(hub.sign_ins_of("member").await, 0);
    // The binding still holds, and the real response is taken.
    let waiting = hub.waiting().await;
    assert_eq!(
        hub.refusal(
            &hub_case("hub-mapping"),
            &waiting.key,
            &waiting.cookie(),
            true,
            client(n + 1)
        )
        .await,
        None
    );
}

#[tokio::test]
async fn two_subjects_or_too_many_groups_are_refused() {
    let hub = Hub::start(Subject::Oid).await;
    let waiting = hub.waiting().await;
    let cookie = waiting.cookie();
    for (case, reason) in [
        ("hub-two-subjects", "subject"),
        ("hub-1001-groups", "groups"),
    ] {
        assert_eq!(
            hub.refusal(&hub_case(case), &waiting.key, &cookie, true, client(1))
                .await
                .as_deref(),
            Some(reason),
            "{case}"
        );
    }
    assert_eq!(hub.sign_ins_of("member").await, 0);
}

#[tokio::test]
async fn a_junk_post_does_not_end_a_sign_in() {
    let hub = Hub::start(Subject::NameId).await;
    let waiting = hub.waiting().await;
    // From another site: the same RelayState, junk, and no cookie.
    let junk = hub
        .post_form(acs_form(b"<junk/>", &waiting.key), &[], client(2))
        .await;
    assert_eq!(junk.status, StatusCode::BAD_REQUEST, "{}", junk.body);
    assert!(junk.body.contains("auth.provider_error"));
    assert!(junk.set_cookies.is_empty(), "{:?}", junk.set_cookies);
    // With the cookie too.
    let junk = hub
        .post_form(
            acs_form(b"<junk/>", &waiting.key),
            &[waiting.cookie()],
            client(2),
        )
        .await;
    assert!(junk.body.contains("auth.provider_error"));
    assert!(junk.set_cookies.is_empty(), "{:?}", junk.set_cookies);
    // The response that follows still signs in.
    let answer = hub
        .post(&hub_case("hub-mapping"), &waiting, client(1))
        .await;
    assert_eq!(answer.status, StatusCode::SEE_OTHER, "{}", answer.body);
}

#[tokio::test]
async fn an_assertion_and_a_request_are_used_once() {
    let hub = Hub::start(Subject::NameId).await;
    let xml = hub_case("hub-mapping");
    let first = hub.waiting().await;
    let answer = hub.post(&xml, &first, client(1)).await;
    assert_eq!(answer.status, StatusCode::SEE_OTHER, "{}", answer.body);
    // The same response for another waiting sign-in: a replay.
    let second = hub.waiting().await;
    let reason = hub
        .refusal(&xml, &second.key, &second.cookie(), true, client(1))
        .await;
    assert_eq!(reason.as_deref(), Some("replayed"));
    // Another assertion for the request that was used.
    let reason = hub
        .refusal(
            &hub_case("hub-second-assertion-id"),
            &first.key,
            &first.cookie(),
            true,
            client(1),
        )
        .await;
    assert_eq!(reason.as_deref(), Some("no_request"));
    // The replay used up its waiting sign-in too: a request gives one
    // use, whatever comes. Another sign-in takes another assertion.
    let reason = hub
        .refusal(
            &hub_case("hub-second-assertion-id"),
            &second.key,
            &second.cookie(),
            true,
            client(1),
        )
        .await;
    assert_eq!(reason.as_deref(), Some("no_request"));
    let third = hub.waiting().await;
    let reason = hub
        .refusal(
            &hub_case("hub-second-assertion-id"),
            &third.key,
            &third.cookie(),
            true,
            client(1),
        )
        .await;
    assert_eq!(reason, None);
    assert_eq!(hub.sign_ins_of("member").await, 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn of_two_copies_posted_at_once_one_signs_in() {
    let hub = Hub::start(Subject::NameId).await;
    // A first sign-in makes the account, so that both copies race only
    // for the waiting sign-in and the assertion.
    hub.sign_in().await;
    for (round, case) in [(0u8, "hub-second-assertion-id"), (1, "hub-later-no-groups")] {
        let waiting = hub.waiting().await;
        let form = acs_form(&hub_case(case), &waiting.key);
        let cookies = [waiting.cookie()];
        let (a, b) = tokio::join!(
            hub.post_form(form.clone(), &cookies, client(10 + round)),
            hub.post_form(form, &cookies, client(20 + round)),
        );
        let signed_in = [&a, &b]
            .iter()
            .filter(|x| x.status == StatusCode::SEE_OTHER)
            .count();
        assert_eq!(signed_in, 1, "{case}: {} {}", a.status, b.status);
        let refused = if a.status == StatusCode::SEE_OTHER {
            &b
        } else {
            &a
        };
        assert!(
            refused.body.contains("auth.provider_error"),
            "{}",
            refused.body
        );
    }
    assert_eq!(hub.sign_ins_of("member").await, 3);
}

/// Two copies posted at once before the account exists: the sign-in is
/// claimed before the account work, so only one creates the account and
/// the other is refused as a sign-in already used.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn of_two_copies_only_the_one_that_claims_the_sign_in_makes_the_account() {
    let hub = Hub::start(Subject::NameId).await;
    let waiting = hub.waiting().await;
    let xml = hub_case("hub-mapping");
    let cookie = waiting.cookie();
    let (a, b) = tokio::join!(
        hub.refusal(&xml, &waiting.key, &cookie, true, client(10)),
        hub.refusal(&xml, &waiting.key, &cookie, true, client(20)),
    );
    let mut reasons = [a, b];
    reasons.sort();
    assert_eq!(reasons, [None, Some("no_request".to_owned())]);
    assert_eq!(hub.events("user.created").await.len(), 1);
    assert_eq!(hub.sign_ins_of("member").await, 1);
}

#[tokio::test]
async fn two_tabs_both_finish() {
    let hub = Hub::start(Subject::NameId).await;
    let first = hub.waiting().await;
    let second = hub.waiting().await;
    // The second tab's answer comes first.
    let answer = hub
        .post(&hub_case("hub-second-assertion-id"), &second, client(1))
        .await;
    assert_eq!(answer.status, StatusCode::SEE_OTHER, "{}", answer.body);
    let answer = hub.post(&hub_case("hub-mapping"), &first, client(1)).await;
    assert_eq!(answer.status, StatusCode::SEE_OTHER, "{}", answer.body);
    assert_eq!(hub.sign_ins_of("member").await, 2);
}

/// An address at its cap makes room with its own oldest waiting sign-in:
/// an office behind one address, or a page of another site that starts
/// sign-ins in a person's browser, does not keep anyone out.
#[tokio::test]
async fn an_address_at_its_cap_makes_room_with_its_oldest() {
    let hub = Hub::start(Subject::NameId).await;
    let mut keys = Vec::new();
    for n in 0..i64::from(WAITING_PER_NET) {
        hub.set_time(NOW + n);
        keys.push(hub.start_from(client(1)).await);
    }
    hub.set_time(NOW + 1000);
    let latest = hub.start_from(client(1)).await;
    assert!(hub.waits(&latest).await);
    assert!(!hub.waits(&keys[0]).await, "the oldest made room");
    assert!(hub.waits(&keys[1]).await);
    // Another address keeps its own.
    let other = hub.start_from(client(2)).await;
    hub.start_from(client(1)).await;
    assert!(hub.waits(&other).await);
    assert!(!hub.waits(&keys[1]).await);
}

/// The networks of one holder, a /48 of IPv6, share one cap: their 65,536
/// /64s do not get a share each.
#[tokio::test]
async fn the_addresses_of_one_wide_network_share_a_cap() {
    let hub = Hub::start(Subject::NameId).await;
    let in_48 = |n: u16| IpAddr::from([0x2001, 0xdb8, 1, n, 0, 0, 0, 1]);
    let mut keys = Vec::new();
    for n in 0..u16::try_from(WAITING_PER_PREFIX).unwrap() {
        hub.set_time(NOW + i64::from(n));
        keys.push(hub.start_from(in_48(n)).await);
    }
    hub.set_time(NOW + 1000);
    let latest = hub.start_from(in_48(0xffff)).await;
    assert!(hub.waits(&latest).await);
    assert!(!hub.waits(&keys[0]).await, "the network's oldest made room");
    assert!(hub.waits(&keys[1]).await);
    // Another /48 is another holder.
    let other = hub
        .start_from(IpAddr::from([0x2001, 0xdb8, 2, 0, 0, 0, 0, 1]))
        .await;
    assert!(hub.waits(&other).await);
    assert!(hub.waits(&keys[1]).await);
}

/// When every place is taken, the network with the most waiting sign-ins
/// makes room: a flood from a few networks cannot lock others out.
#[tokio::test]
async fn a_full_table_makes_room_from_the_most_crowded_network() {
    let hub = Hub::start(Subject::NameId).await;
    let victim = hub.start_from(client(9)).await;
    // The rest from a few networks, all later than the victim's.
    let row = |i: u32| SamlRequest {
        key: format!("{i:0>22}"),
        provider_id: PROVIDER.to_owned(),
        nonce_hash: openseat_secrets::token_hash("unused"),
        request_id: REQUEST.to_owned(),
        tracker: vec![1],
        return_to: "/".to_owned(),
        fresh: false,
        reauth_device: None,
        reauth_user: None,
        client_net: format!("net-{}", i / 50),
        client_prefix: format!("flood-{}", i / WAITING_PER_PREFIX),
        created_at: NOW + 1,
        expires_at: NOW + 1 + 10 * MINUTE,
    };
    for i in 0..WAITING_IN_ALL - 1 {
        let evicted = hub
            .app
            .store
            .insert_saml_request(&row(i), WAITING_CAPS)
            .await
            .unwrap();
        assert_eq!(evicted, 0, "{i}");
    }
    hub.set_time(NOW + 2);
    let newcomer = hub.start_from(client(3)).await;
    assert!(hub.waits(&newcomer).await);
    assert!(hub.waits(&victim).await, "the oldest, alone in its network");
    assert!(!hub.waits(&row(0).key).await, "the flood made room");
    assert!(hub.waits(&row(1).key).await);
    // Ten minutes later they have all expired.
    hub.set_time(NOW + 10 * MINUTE + SECOND);
    let answer = hub.get("/auth/signin/corp", client(3)).await;
    assert_eq!(answer.status, StatusCode::FOUND, "{}", answer.body);
}

#[tokio::test]
async fn posts_refused_before_the_cookie_are_limited_and_their_refusals_capped_in_the_log() {
    let hub = Hub::start(Subject::NameId).await;
    let form = acs_form(b"<junk/>", "not-a-key");
    // Fifty refusals from two addresses within a minute.
    for i in 0..50u8 {
        let answer = hub.post_form(form.clone(), &[], client(1 + i % 2)).await;
        assert_eq!(answer.status, StatusCode::BAD_REQUEST, "{i}");
    }
    let refused = hub.events("sign_in.provider_refused").await;
    assert_eq!(refused.len(), 10);
    assert_eq!(refused[0]["reason"], "relay_state");
    assert!(
        hub.events("sign_in.provider_refused_suppressed")
            .await
            .is_empty()
    );
    // Of one address the post after its refusals of the minute is turned
    // away unread.
    for _ in 25..REFUSED_POSTS_PER_WINDOW {
        let answer = hub.post_form(form.clone(), &[], client(1)).await;
        assert_eq!(answer.status, StatusCode::BAD_REQUEST);
    }
    let throttled = hub.post_form(form.clone(), &[], client(1)).await;
    assert_eq!(throttled.status, StatusCode::TOO_MANY_REQUESTS);
    assert!(throttled.body.contains("auth.throttled"));
    // A browser that holds the cookie of its sign-in is still served: a
    // page of another site that posts junk cannot keep its response out.
    let waiting = hub.waiting().await;
    let answer = hub
        .post(&hub_case("hub-mapping"), &waiting, client(1))
        .await;
    assert_eq!(answer.status, StatusCode::SEE_OTHER, "{}", answer.body);
    // The count of what was held back is recorded once the minute passed:
    // 145 refusals, ten of them recorded. A post turned away unread is no
    // refusal of the provider's.
    hub.set_time(NOW + MINUTE + SECOND);
    hub.app.auth.sweep().await.unwrap();
    let held = hub.events("sign_in.provider_refused_suppressed").await;
    assert_eq!(held.len(), 1, "{held:?}");
    assert_eq!(held[0]["count"], 135);
    assert_eq!(held[0]["provider"], PROVIDER);
    // A new minute: posts are taken again.
    let answer = hub.post_form(form, &[], client(1)).await;
    assert_eq!(answer.status, StatusCode::BAD_REQUEST);
}

/// Refused responses that came with the browser's cookie count against
/// their sign-in, which goes after a few, and not against the address.
#[tokio::test]
async fn a_sign_in_ends_after_three_refused_responses_with_its_cookie() {
    let hub = Hub::start(Subject::NameId).await;
    let waiting = hub.waiting().await;
    for n in 0..REFUSALS_PER_REQUEST {
        assert!(hub.waits(&waiting.key).await, "{n}");
        let answer = hub.post(b"<junk/>", &waiting, client(5)).await;
        assert_eq!(answer.status, StatusCode::BAD_REQUEST, "{}", answer.body);
    }
    assert!(!hub.waits(&waiting.key).await);
    let reason = hub
        .refusal(
            &hub_case("hub-mapping"),
            &waiting.key,
            &waiting.cookie(),
            true,
            client(5),
        )
        .await;
    assert_eq!(reason.as_deref(), Some("no_request"));
    // More of them than the address may make in a minute before the
    // cookie: still no limit on the address.
    let rounds = REFUSED_POSTS_PER_WINDOW / REFUSALS_PER_REQUEST + 1;
    for _ in 0..rounds {
        let waiting = hub.waiting().await;
        for _ in 0..REFUSALS_PER_REQUEST {
            let answer = hub.post(b"<junk/>", &waiting, client(5)).await;
            assert_eq!(answer.status, StatusCode::BAD_REQUEST, "{}", answer.body);
        }
    }
    let unbound = hub
        .post_form(acs_form(b"<junk/>", "not-a-key"), &[], client(5))
        .await;
    assert_eq!(unbound.status, StatusCode::BAD_REQUEST, "{}", unbound.body);
}

/// Few responses are checked at one time; a post that finds no turn in
/// time is told to come back, and nothing is counted against it.
#[tokio::test]
async fn a_post_that_finds_no_turn_is_answered_503() {
    let hub = Hub::start(Subject::NameId).await;
    let waiting = hub.waiting().await;
    let held = hub.app.auth.hold_saml_checks(8).await;
    for _ in 0..REFUSALS_PER_REQUEST {
        let answer = hub
            .post(&hub_case("hub-mapping"), &waiting, client(1))
            .await;
        assert_eq!(
            answer.status,
            StatusCode::SERVICE_UNAVAILABLE,
            "{}",
            answer.body
        );
        assert!(answer.set_cookies.is_empty());
        let retry = answer.retry_after.as_deref();
        assert_eq!(retry, Some(BUSY_RETRY_SECONDS.to_string().as_str()));
    }
    drop(held);
    let answer = hub
        .post(&hub_case("hub-mapping"), &waiting, client(1))
        .await;
    assert_eq!(answer.status, StatusCode::SEE_OTHER, "{}", answer.body);
}

#[tokio::test]
async fn a_body_too_large_is_refused() {
    let hub = Hub::start(Subject::NameId).await;
    let waiting = hub.waiting().await;
    let large = vec![b' '; 300 * 1024];
    let answer = hub.post(&large, &waiting, client(1)).await;
    assert_eq!(
        answer.status,
        StatusCode::PAYLOAD_TOO_LARGE,
        "{}",
        answer.body
    );
    assert!(answer.set_cookies.is_empty());
}

#[tokio::test]
async fn a_session_ends_at_session_not_on_or_after() {
    let hub = Hub::start(Subject::NameId).await;
    let session = hub.sign_in().await;
    hub.set_time(SESSION_END - SECOND);
    assert!(
        hub.app
            .auth
            .authenticate_session(&session, None)
            .await
            .is_ok()
    );
    hub.set_time(SESSION_END);
    assert!(
        hub.app
            .auth
            .authenticate_session(&session, None)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn a_fresh_sign_in_asks_for_force_authn_and_refuses_a_stale_one() {
    let hub = Hub::start(Subject::NameId).await;
    hub.sign_in().await;
    let user = hub.app.store.user_by_name("member").await.unwrap().unwrap();
    let start = hub
        .app
        .auth
        .begin_fresh_sign_in(&user, "/connect/tokens/new", client(1))
        .await
        .unwrap()
        .unwrap();
    assert!(forces_authn(&start.redirect));
    let StartCookie::Saml { key, .. } = &start.cookie else {
        panic!("not a SAML start");
    };
    let row = hub.app.store.saml_request(key).await.unwrap().unwrap();
    assert!(row.fresh);
    assert!(Tracker::from_bytes(&row.tracker).unwrap().force_authn());
    assert_eq!(row.return_to, "/connect/tokens/new");
    // The provider's sign-in an hour ago: the library refuses it for a
    // request with ForceAuthn...
    let fresh = Purpose {
        force: true,
        fresh: true,
        reauth: None,
    };
    let waiting = hub.waiting_of(PROVIDER, fresh.clone()).await;
    let stale = hub_case("hub-stale-authn");
    let reason = hub
        .refusal(&stale, &waiting.key, &waiting.cookie(), true, client(1))
        .await;
    assert!(
        reason.as_deref().is_some_and(|r| r != "auth.forbidden"),
        "{reason:?}"
    );
    // ...and the Hub for a sign-in that must be fresh, whatever the
    // request asked.
    let unforced = Purpose {
        force: false,
        ..fresh.clone()
    };
    let waiting = hub.waiting_of(PROVIDER, unforced).await;
    let reason = hub
        .refusal(&stale, &waiting.key, &waiting.cookie(), true, client(1))
        .await;
    assert_eq!(reason.as_deref(), Some("auth.forbidden"));
    // A sign-in made just now gives a session that counts as recent.
    let waiting = hub.waiting_of(PROVIDER, fresh).await;
    let answer = hub
        .post(&hub_case("hub-second-assertion-id"), &waiting, client(1))
        .await;
    assert_eq!(answer.status, StatusCode::SEE_OTHER, "{}", answer.body);
    let principal = hub
        .app
        .auth
        .authenticate_session(&answer.session().unwrap(), None)
        .await
        .unwrap();
    assert!(principal.session_signed_in_at.is_some());
}

#[tokio::test]
async fn only_a_sign_in_with_force_authn_counts_as_recent() {
    let hub = Hub::start(Subject::NameId).await;
    // `hub-mapping` says the person signed in ten seconds ago. Without
    // `ForceAuthn` in the request that proves nothing: a provider may say
    // so of every answer from its own session.
    let session = hub.sign_in().await;
    let principal = hub
        .app
        .auth
        .authenticate_session(&session, None)
        .await
        .unwrap();
    assert_eq!(principal.session_signed_in_at, None);
    assert_eq!(
        principal
            .require_recent_session_sign_in(NOW)
            .unwrap_err()
            .code,
        ErrorCode::AuthRecentSigninRequired
    );
    // So the token form sends the person to sign in again, with
    // `ForceAuthn`, and no further.
    let user = hub.app.store.user_by_name("member").await.unwrap().unwrap();
    let start = hub
        .app
        .auth
        .begin_fresh_sign_in(&user, "/connect/tokens/new", client(1))
        .await
        .unwrap()
        .unwrap();
    assert!(forces_authn(&start.redirect));

    // The same answer to a request with `ForceAuthn`, not for an action
    // that needs a recent sign-in: the session counts as recent from its
    // `AuthnInstant`, as for one that needs it.
    let forced = Purpose {
        force: true,
        ..Purpose::default()
    };
    let waiting = hub.waiting_of(PROVIDER, forced.clone()).await;
    let answer = hub
        .post(&hub_case("hub-second-assertion-id"), &waiting, client(1))
        .await;
    assert_eq!(answer.status, StatusCode::SEE_OTHER, "{}", answer.body);
    let principal = hub
        .app
        .auth
        .authenticate_session(&answer.session().unwrap(), None)
        .await
        .unwrap();
    assert_eq!(principal.session_signed_in_at, Some(NOW));
    principal.require_recent_session_sign_in(NOW).unwrap();
    // A forced answer is still used once.
    let again = hub.waiting_of(PROVIDER, forced.clone()).await;
    let reason = hub
        .refusal(
            &hub_case("hub-second-assertion-id"),
            &again.key,
            &again.cookie(),
            true,
            client(1),
        )
        .await;
    assert_eq!(reason.as_deref(), Some("replayed"));
    // And an old sign-in in answer to `ForceAuthn` is still refused.
    let stale = hub.waiting_of(PROVIDER, forced).await;
    let reason = hub
        .refusal(
            &hub_case("hub-stale-authn"),
            &stale.key,
            &stale.cookie(),
            true,
            client(1),
        )
        .await;
    assert_eq!(reason.as_deref(), Some("not_fresh"));
}

#[tokio::test]
async fn the_admin_scope_is_granted_after_a_new_sign_in_as_the_same_person() {
    let hub = Hub::start(Subject::NameId).await;
    let session = hub.sign_in().await;
    let mut user = hub.app.store.user_by_name("member").await.unwrap().unwrap();
    user.role = ServerRole::Admin;
    hub.app.store.update_user(&user).await.unwrap();
    let request = DeviceRequest {
        label: "test".to_owned(),
        scopes: Some(vec![TokenScope::Admin]),
        fresh: false,
    };
    let device = hub
        .app
        .auth
        .device_start(&request, client(1))
        .await
        .unwrap();
    let principal = hub
        .app
        .auth
        .authenticate_session(&session, Some(client(1)))
        .await
        .unwrap();
    let decision = hub
        .app
        .auth
        .device_decide(&principal, &device.user_code, true, None, client(1))
        .await
        .unwrap();
    let DeviceDecision::SignInAgain(start) = decision else {
        panic!("not sent to the provider");
    };
    assert!(forces_authn(&start.redirect));
    let StartCookie::Saml { key, .. } = &start.cookie else {
        panic!("not a SAML start");
    };
    let row = hub.app.store.saml_request(key).await.unwrap().unwrap();
    let reauth = (row.reauth_device.unwrap(), row.reauth_user.unwrap());
    assert_eq!(reauth.1, user.id.to_string());
    let purpose = Purpose {
        force: true,
        fresh: false,
        reauth: Some(reauth),
    };
    // Another person at the provider grants nothing, and the waiting
    // sign-in is used up.
    let waiting = hub.waiting_of(PROVIDER, purpose.clone()).await;
    let answer = hub
        .post(&hub_case("hub-other-subject"), &waiting, client(1))
        .await;
    assert_eq!(answer.status, StatusCode::FORBIDDEN, "{}", answer.body);
    assert!(
        hub.app
            .store
            .saml_request(&waiting.key)
            .await
            .unwrap()
            .is_none()
    );
    // A sign-in at the provider an hour ago grants nothing either.
    let waiting = hub.waiting_of(PROVIDER, purpose.clone()).await;
    let reason = hub
        .refusal(
            &hub_case("hub-stale-authn"),
            &waiting.key,
            &waiting.cookie(),
            true,
            client(1),
        )
        .await;
    assert!(reason.is_some());
    // The same person, just now: approved, without the session cookie,
    // which the provider's post does not carry.
    let answer = hub
        .post(&hub_case("hub-second-assertion-id"), &waiting, client(1))
        .await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
    assert!(answer.session().is_none());
    let approved = hub.events("device.approved").await;
    assert_eq!(approved.len(), 1);
    assert_eq!(approved[0]["scopes"][0], "admin");
}

/// The principal of the token a device code gives, collected by the CLI.
async fn token_of(hub: &Hub, device_code: &str) -> openseat_auth::Principal {
    let token = hub
        .app
        .auth
        .device_poll(device_code, client(2))
        .await
        .unwrap()
        .unwrap();
    hub.app
        .auth
        .authenticate_bearer(&token.token, None)
        .await
        .unwrap()
}

#[tokio::test]
async fn only_a_login_with_fresh_gives_a_recent_token_through_saml() {
    let hub = Hub::start(Subject::NameId).await;
    // An ordinary sign-in: not recent, whatever its `AuthnInstant`.
    let session = hub.sign_in().await;
    let principal = hub
        .app
        .auth
        .authenticate_session(&session, Some(client(1)))
        .await
        .unwrap();
    let mut request = DeviceRequest {
        label: "laptop".to_owned(),
        scopes: None,
        fresh: false,
    };
    // `openseat login`: approved at once, and the token is not recent.
    let device = hub
        .app
        .auth
        .device_start(&request, client(2))
        .await
        .unwrap();
    let decision = hub
        .app
        .auth
        .device_decide(&principal, &device.user_code, true, None, client(1))
        .await
        .unwrap();
    assert!(matches!(decision, DeviceDecision::Approved(_)));
    let token = token_of(&hub, &device.device_code).await;
    assert_eq!(token.signed_in_at, None);
    assert_eq!(
        token.require_recent_sign_in(NOW).unwrap_err().code,
        ErrorCode::AuthRecentSigninRequired
    );

    // `openseat login --fresh`: sent to the provider with `ForceAuthn`,
    // although the account has no `admin` role.
    request.fresh = true;
    let device = hub
        .app
        .auth
        .device_start(&request, client(2))
        .await
        .unwrap();
    let decision = hub
        .app
        .auth
        .device_decide(&principal, &device.user_code, true, None, client(1))
        .await
        .unwrap();
    let DeviceDecision::SignInAgain(start) = decision else {
        panic!("not sent to the provider");
    };
    assert!(forces_authn(&start.redirect));
    let StartCookie::Saml { key, .. } = &start.cookie else {
        panic!("not a SAML start");
    };
    let row = hub.app.store.saml_request(key).await.unwrap().unwrap();
    let purpose = Purpose {
        force: true,
        fresh: false,
        reauth: Some((row.reauth_device.unwrap(), row.reauth_user.unwrap())),
    };
    let waiting = hub.waiting_of(PROVIDER, purpose).await;
    let answer = hub
        .post(&hub_case("hub-second-assertion-id"), &waiting, client(1))
        .await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
    // The token's sign-in is the provider's `AuthnInstant`, ten seconds
    // before now.
    let token = token_of(&hub, &device.device_code).await;
    assert_eq!(token.signed_in_at, Some(NOW - 10 * SECOND));
    token.require_recent_sign_in(NOW).unwrap();
    let recent: Vec<_> = hub
        .events("device.approved")
        .await
        .iter()
        .map(|e| e["recent_sign_in"].clone())
        .collect();
    assert!(recent.contains(&serde_json::json!(true)), "{recent:?}");
    assert!(recent.contains(&serde_json::json!(false)), "{recent:?}");
}

/// A device code for the `admin` scope, approved by the account of
/// `session`, which is sent to sign in again: the waiting sign-in that
/// names the code and the account.
async fn approval_of(hub: &Hub, session: &str) -> Waiting {
    let request = DeviceRequest {
        label: "test".to_owned(),
        scopes: Some(vec![TokenScope::Admin]),
        fresh: false,
    };
    let device = hub
        .app
        .auth
        .device_start(&request, client(1))
        .await
        .unwrap();
    let principal = hub
        .app
        .auth
        .authenticate_session(session, Some(client(1)))
        .await
        .unwrap();
    let decision = hub
        .app
        .auth
        .device_decide(&principal, &device.user_code, true, None, client(1))
        .await
        .unwrap();
    let DeviceDecision::SignInAgain(start) = decision else {
        panic!("not sent to the provider");
    };
    let StartCookie::Saml { key, .. } = &start.cookie else {
        panic!("not a SAML start");
    };
    let row = hub.app.store.saml_request(key).await.unwrap().unwrap();
    let purpose = Purpose {
        force: true,
        fresh: false,
        reauth: Some((row.reauth_device.unwrap(), row.reauth_user.unwrap())),
    };
    hub.waiting_of(PROVIDER, purpose).await
}

/// Stores a session of `user` that ends at `expires_at`, and gives the
/// value of its cookie.
async fn session_of(hub: &Hub, user: &User, expires_at: i64) -> String {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).unwrap();
    let value = URL_SAFE_NO_PAD.encode(bytes);
    let session = Session {
        id: SessionId::new(),
        created_at: NOW - MINUTE,
        updated_at: NOW - MINUTE,
        revision: 1,
        user_id: user.id,
        value_hash: openseat_secrets::token_hash(&value),
        expires_at,
        last_seen_at: NOW - MINUTE,
        signed_in_at: Some(NOW - MINUTE),
        not_after: None,
    };
    hub.app.store.insert_session(&session).await.unwrap();
    value
}

/// A provider of the same site sends the session cookie with its post.
/// The account approving is the one the waiting sign-in names: an expired
/// session cookie does not matter, a live one of another account refuses.
#[tokio::test]
async fn an_admin_approval_takes_the_account_its_sign_in_names() {
    let hub = Hub::start(Subject::NameId).await;
    let session = hub.sign_in().await;
    let mut member = hub.app.store.user_by_name("member").await.unwrap().unwrap();
    member.role = ServerRole::Admin;
    hub.app.store.update_user(&member).await.unwrap();
    let mut other = member.clone();
    other.id = UserId::new();
    other.name = "other".to_owned();
    other.role = ServerRole::Viewer;
    hub.app.store.insert_user(&other).await.unwrap();
    let approved = || async { hub.events("device.approved").await.len() };

    // With an expired session cookie of the same account: approved.
    let expired = session_of(&hub, &member, NOW - SECOND).await;
    let waiting = approval_of(&hub, &session).await;
    let reason = hub
        .refusal_with(
            &hub_case("hub-second-assertion-id"),
            &waiting.key,
            &waiting.cookie(),
            Some(&expired),
            true,
            client(1),
        )
        .await;
    assert_eq!(reason, None);
    assert_eq!(approved().await, 1);

    // With a live session of another account: refused, nothing granted.
    let others = session_of(&hub, &other, NOW + MINUTE).await;
    let waiting = approval_of(&hub, &session).await;
    let reason = hub
        .refusal_with(
            &hub_case("hub-later-no-groups"),
            &waiting.key,
            &waiting.cookie(),
            Some(&others),
            true,
            client(1),
        )
        .await;
    assert_eq!(reason.as_deref(), Some("auth.forbidden"));
    assert_eq!(approved().await, 1);

    // With the live session of the same account: approved.
    let waiting = approval_of(&hub, &session).await;
    let reason = hub
        .refusal_with(
            &hub_case("hub-later-empty-groups"),
            &waiting.key,
            &waiting.cookie(),
            Some(&session),
            true,
            client(1),
        )
        .await;
    assert_eq!(reason, None);
    assert_eq!(approved().await, 2);
}

/// The database recorded another entity id for `corp`: the provider's
/// metadata was replaced by another provider's. It is not used until the
/// operator corrects it, as at a restart.
#[tokio::test]
async fn a_changed_entity_id_puts_the_provider_out_of_use() {
    let hub = Hub::start(Subject::NameId).await;
    hub.app
        .store
        .record_provider(PROVIDER, "https://idp-old.example.test/metadata", NOW)
        .await
        .unwrap();
    let statuses = hub.app.auth.prepare_providers().await.unwrap();
    let problem = statuses[0].problem.as_deref().unwrap();
    assert!(problem.contains("idp-old.example.test"), "{problem}");
    let answer = hub.get("/auth/signin/corp", client(1)).await;
    assert_eq!(
        answer.status,
        StatusCode::SERVICE_UNAVAILABLE,
        "{}",
        answer.body
    );
    assert!(answer.body.contains("auth.provider_misconfigured"));
    // A response that was on its way is refused too.
    let waiting = hub.waiting().await;
    let reason = hub
        .refusal(
            &hub_case("hub-mapping"),
            &waiting.key,
            &waiting.cookie(),
            true,
            client(1),
        )
        .await;
    assert_eq!(reason.as_deref(), Some("auth.provider_misconfigured"));
}

#[tokio::test]
async fn metadata_past_its_valid_until_stops_new_sign_ins() {
    let metadata = String::from_utf8(read_fixture("cases/metadata.xml"))
        .unwrap()
        .replacen(
            "entityID=",
            "validUntil=\"2026-12-04T13:00:00Z\" entityID=",
            1,
        );
    let hub = Hub::start_with(Subject::NameId, metadata.as_bytes()).await;
    let answer = hub.get("/auth/signin/corp", client(1)).await;
    assert_eq!(answer.status, StatusCode::FOUND, "{}", answer.body);
    hub.set_time(SESSION_END + SECOND);
    let answer = hub.get("/auth/signin/corp", client(1)).await;
    assert_eq!(
        answer.status,
        StatusCode::SERVICE_UNAVAILABLE,
        "{}",
        answer.body
    );
    assert!(answer.body.contains("auth.provider_misconfigured"));
    assert!(answer.set_cookies.is_empty());
}

#[test]
fn a_saml_provider_needs_an_https_hub_and_a_fixed_subject() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_metadata(dir.path(), &read_fixture("cases/metadata.xml"));
    let entry = provider_entry(&path, Subject::NameId);
    let plain = config_text(dir.path(), "allow_insecure_cookies = true", &entry);
    let refused = HubConfig::parse(&plain).unwrap_err().to_string();
    assert!(refused.contains("https"), "{refused}");
    let config = HubConfig::parse(&config_text(dir.path(), "", &entry)).unwrap();
    assert!(
        !config.warnings().iter().any(|w| w.contains("subject")),
        "{:?}",
        config.warnings()
    );
    let by_email = entry.replace("subject = \"name_id\"", "subject = \"email\"");
    let config = HubConfig::parse(&config_text(dir.path(), "", &by_email)).unwrap();
    let warnings = config.warnings();
    assert!(
        warnings
            .iter()
            .any(|w| w.contains("`email`") && w.contains("can change")),
        "{warnings:?}"
    );
}

/// The dashboard's fresh sign-in through SAML (D4a): the answer of the
/// provider proves the session the sign-in again was started in, in place,
/// and the browser goes on to the page it was sent from. Another person at
/// the provider proves nothing.
#[tokio::test]
async fn a_sign_in_again_for_the_dashboard_proves_the_session_it_was_started_in() {
    let hub = Hub::start(Subject::NameId).await;
    let cookie = hub.sign_in().await;
    let session = hub
        .app
        .store
        .session_by_hash(&openseat_secrets::token_hash(&cookie))
        .await
        .unwrap()
        .unwrap();
    let user = hub.app.store.user_by_name("member").await.unwrap().unwrap();
    let before = session.signed_in_at;
    let go = "/auth/dashboard?challenge=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa&state=bbbbbbbbbbbbbbbbbbbbbb";
    let start = hub
        .app
        .auth
        .begin_dashboard_reauthentication(&user, session.id, go, client(1))
        .await
        .unwrap();
    assert!(forces_authn(&start.redirect));
    let StartCookie::Saml { key, .. } = &start.cookie else {
        panic!("not a SAML start");
    };
    let row = hub.app.store.saml_request(key).await.unwrap().unwrap();
    assert!(
        row.reauth_device
            .as_deref()
            .unwrap()
            .starts_with("dashboard:")
    );
    let purpose = Purpose {
        force: true,
        fresh: false,
        reauth: Some((
            row.reauth_device.clone().unwrap(),
            row.reauth_user.clone().unwrap(),
        )),
    };
    // Another person at the provider proves nothing.
    let waiting = hub.waiting_of(PROVIDER, purpose.clone()).await;
    let answer = hub
        .post(&hub_case("hub-other-subject"), &waiting, client(1))
        .await;
    assert_eq!(answer.status, StatusCode::FORBIDDEN, "{}", answer.body);
    let same = hub.app.store.session(session.id).await.unwrap().unwrap();
    assert_eq!(same.signed_in_at, before);
    // The same person, just now: the session is proved in place, and the
    // browser is sent on. No session is made.
    let waiting = hub.waiting_of(PROVIDER, purpose).await;
    let answer = hub
        .post(&hub_case("hub-second-assertion-id"), &waiting, client(1))
        .await;
    assert_eq!(answer.status, StatusCode::SEE_OTHER, "{}", answer.body);
    // (The waiting sign-in of this test's helper returns to `/`.)
    assert_eq!(answer.location.as_deref(), Some("/"));
    assert!(answer.session().is_none());
    let proved = hub.app.store.session(session.id).await.unwrap().unwrap();
    assert_eq!(proved.signed_in_at, Some(NOW - 10 * SECOND));
    assert_eq!(proved.id, session.id);
    assert_eq!(hub.events("dashboard.fresh_sign_in").await.len(), 1);
}
