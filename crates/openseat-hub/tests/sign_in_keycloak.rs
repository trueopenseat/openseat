//! Sign-in through a real SAML identity provider: Keycloak, with the
//! realms in `tests/e2e/idp/keycloak/` (stage 3c, gate G-1, piece 3c.1-C).
//! The Hub and the CLI are the real programs; a headless browser (Chromium; Firefox with `OPENSEAT_TEST_BROWSER`) plays
//! the person, through the Hub's pages and Keycloak's own login form
//! (`tests/browser/saml_keycloak.cjs`).
//!
//! What the in-process tests of `sign_in_saml.rs` cannot show is shown
//! here: Keycloak's responses pass the library and the Hub's checks; the
//! `SameSite=None` cookie `__Host-openseat_saml_<key>` arrives on
//! Keycloak's cross-site post, through the Hub's real TLS listener, and the
//! session cookie on the redirect after it; Keycloak honours `ForceAuthn`;
//! the Hub's metadata can be imported into Keycloak; a changed entity id
//! puts the provider out of use; and the session ends at
//! `SessionNotOnOrAfter`.
//!
//! The Hub serves TLS with a certificate for `localhost`, signed by a test
//! CA made at run time. The CLI trusts the CA; the browser trusts the
//! certificate by its public key. Keycloak is `idp.test` to the browser,
//! which maps the name to this machine, so that its post to the Hub is
//! cross-site, as in production.
//!
//! The tests need Keycloak 26.8.2 started with both realm files and
//! `--hostname=http://idp.test:<port>`, and its address in
//! `OPENSEAT_TEST_KEYCLOAK` (`http://127.0.0.1:8180`). Without the variable
//! each test says it was skipped and checks nothing, unless
//! `OPENSEAT_REQUIRE_KEYCLOAK=1`, which the CI job sets: then a missing
//! Keycloak fails the tests. They also need Node with Playwright and its
//! Chromium; `OPENSEAT_SKIP_BROWSER_TESTS=1` skips them.
//!
//! Every password here is a test value of the realm files, published on
//! purpose; none protects anything.

#[path = "common/browser.rs"]
mod browser;
mod common;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use common::{ADMIN_PASSWORD, CliLogin, Hub, Ran, Reply, cli_command, exchange, http, run};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, ServerName};
use serde_json::{Value, json};
use std::io::Read;
use std::net::TcpStream;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const VARIABLE: &str = "OPENSEAT_TEST_KEYCLOAK";
const REQUIRED: &str = "OPENSEAT_REQUIRE_KEYCLOAK";
/// Keycloak's name as the browser and its own addresses know it.
const IDP_NAME: &str = "idp.test";
/// The realm with the Hub's client, for the Hub on [`STATIC_PORT`].
const REALM: &str = "openseat";
/// A realm whose sessions last 60 seconds, so that
/// `SessionNotOnOrAfter` comes within a test. Its client is made from the
/// Hub's metadata by the test.
const SHORT_REALM: &str = "openseat-short";
/// The port of the Hub that `openseat-realm.json` names: its entity id
/// and assertion consumer address are fixed there.
const STATIC_PORT: u16 = 5590;
/// The id of the provider in the Hub's configuration.
const PROVIDER: &str = "keycloak";
const PROVIDER_NAME: &str = "Keycloak";
/// People of the realms: one in `data-team`, `traders-eu` and `unmapped`,
/// one in no group.
const ANALYST_ONE: (&str, &str) = ("analyst-one", "analyst-one test password, not a secret");
const ANALYST_TWO: (&str, &str) = ("analyst-two", "analyst-two test password, not a secret");
/// The realms' account for the tests' own changes, through Keycloak's
/// administration API.
const OPERATOR: (&str, &str) = ("test-operator", "test-operator test password, not a secret");
const SAML_COOKIE: &str = "__Host-openseat_saml_";
const SESSION_COOKIE: &str = "__Host-openseat_session";

// ------------------------------------------------------------- Keycloak

/// Keycloak as the tests reach it.
struct Keycloak {
    port: u16,
}

impl Keycloak {
    /// Keycloak, if the variable names it, and the browser. Fails when it
    /// is named but does not answer as the realm files make it, so that a
    /// broken set-up is not taken for a skipped test.
    fn find() -> Option<Keycloak> {
        let required = std::env::var(REQUIRED).is_ok_and(|v| v == "1");
        let Ok(address) = std::env::var(VARIABLE) else {
            assert!(
                !required,
                "{REQUIRED}=1, but {VARIABLE} is not set: Keycloak must run for these tests."
            );
            eprintln!(
                "SKIPPED: the sign-in tests against Keycloak did not run: {VARIABLE} is not set. \
                 Run Keycloak with the realms of tests/e2e/idp/keycloak/ and \
                 --hostname=http://{IDP_NAME}:8180, and set {VARIABLE} to \
                 http://127.0.0.1:8180."
            );
            return None;
        };
        if browser::skipped() {
            assert!(
                !required,
                "{REQUIRED}=1, but the browser tests are switched off"
            );
            return None;
        }
        // Keycloak is `idp.test`, a name that resolves to this machine.
        if browser::skipped_without_names("the sign-in tests against Keycloak") {
            return None;
        }
        browser::require_playwright();
        let port = address
            .trim_end_matches('/')
            .strip_prefix("http://127.0.0.1:")
            .and_then(|p| p.parse().ok())
            .unwrap_or_else(|| panic!("{VARIABLE} must be http://127.0.0.1:<port>, not {address}"));
        let keycloak = Keycloak { port };
        for realm in [REALM, SHORT_REALM] {
            let descriptor = keycloak.descriptor(realm);
            assert!(
                descriptor.contains(&format!("entityID=\"{}\"", keycloak.issuer(realm))),
                "Keycloak at {address} does not name itself {}: start it with \
                 --hostname={} and the realm files of tests/e2e/idp/keycloak/.\n{descriptor}",
                keycloak.issuer(realm),
                keycloak.origin(),
            );
        }
        Some(keycloak)
    }

    fn host(&self) -> String {
        format!("{IDP_NAME}:{}", self.port)
    }

    /// Keycloak's origin as the browser sees it.
    fn origin(&self) -> String {
        format!("http://{}", self.host())
    }

    /// The realm's entity id: what the Hub records as the issuer.
    fn issuer(&self, realm: &str) -> String {
        format!("{}/realms/{realm}", self.origin())
    }

    fn request(
        &self,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
    ) -> Reply {
        http(self.port, method, &self.host(), path, headers, body)
    }

    /// The realm's metadata as an identity provider, which the Hub reads.
    fn descriptor(&self, realm: &str) -> String {
        let reply = self.request(
            "GET",
            &format!("/realms/{realm}/protocol/saml/descriptor"),
            &[],
            None,
        );
        assert_eq!(
            reply.status,
            200,
            "Keycloak has no realm {realm}: {}",
            reply.text()
        );
        reply.text()
    }

    /// A token of the realm's operator for the administration API.
    fn admin_token(&self, realm: &str) -> String {
        let body = form(&[
            ("grant_type", "password"),
            ("client_id", "admin-cli"),
            ("username", OPERATOR.0),
            ("password", OPERATOR.1),
        ]);
        let reply = self.request(
            "POST",
            &format!("/realms/{realm}/protocol/openid-connect/token"),
            &[("Content-Type", "application/x-www-form-urlencoded")],
            Some(body.as_bytes()),
        );
        assert_eq!(reply.status, 200, "{}", reply.text());
        reply.json()["access_token"].as_str().unwrap().to_owned()
    }

    /// A request to the realm's administration API.
    fn admin(&self, realm: &str, method: &str, path: &str, body: Option<(&str, &[u8])>) -> Reply {
        let bearer = format!("Bearer {}", self.admin_token(realm));
        let mut headers = vec![("Authorization", bearer.as_str())];
        if let Some((content_type, _)) = body {
            headers.push(("Content-Type", content_type));
        }
        self.request(
            method,
            &format!("/admin/realms/{realm}{path}"),
            &headers,
            body.map(|(_, b)| b),
        )
    }

    fn user_id(&self, realm: &str, name: &str) -> String {
        let reply = self.admin(
            realm,
            "GET",
            &format!("/users?username={name}&exact=true"),
            None,
        );
        assert_eq!(reply.status, 200, "{}", reply.text());
        reply.json()[0]["id"].as_str().unwrap().to_owned()
    }

    fn group_id(&self, realm: &str, name: &str) -> String {
        let reply = self.admin(realm, "GET", "/groups", None);
        assert_eq!(reply.status, 200, "{}", reply.text());
        reply
            .json()
            .as_array()
            .unwrap()
            .iter()
            .find(|g| g["name"] == name)
            .unwrap_or_else(|| panic!("no group {name} in {realm}"))["id"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    /// Puts `user` into `group`, or takes them out of it.
    fn membership(&self, realm: &str, user: &str, group: &str, member: bool) {
        let path = format!(
            "/users/{}/groups/{}",
            self.user_id(realm, user),
            self.group_id(realm, group)
        );
        let reply = self.admin(realm, if member { "PUT" } else { "DELETE" }, &path, None);
        assert_eq!(reply.status, 204, "{}", reply.text());
    }

    /// Makes a client of the realm from the Hub's metadata, as an operator
    /// does with Keycloak's "Import client", and adds what the metadata
    /// cannot say: the attributes the Hub reads. Removed when the guard
    /// is dropped.
    fn import_client(&self, realm: &str, metadata: &str) -> ImportedClient<'_> {
        let converted = self.admin(
            realm,
            "POST",
            "/client-description-converter",
            Some(("application/xml", metadata.as_bytes())),
        );
        assert_eq!(converted.status, 200, "{}", converted.text());
        let mut client = converted.json();
        let client_id = client["clientId"].as_str().unwrap().to_owned();
        // A client of an earlier, interrupted run.
        self.delete_clients(realm, &client_id);
        client["frontchannelLogout"] = json!(false);
        // The metadata says `AuthnRequestsSigned="false"`, but Keycloak
        // makes a client that requires signed requests unless told.
        client["attributes"]["saml.client.signature"] = json!("false");
        client["protocolMappers"] = json!([
            mapper(
                "username",
                "saml-user-property-mapper",
                &[
                    ("user.attribute", "username"),
                    ("attribute.name", "username"),
                ]
            ),
            // All groups in one attribute: Keycloak's other form, one
            // attribute per group, is the one of `openseat-realm.json`.
            mapper(
                "groups",
                "saml-group-membership-mapper",
                &[
                    ("attribute.name", "groups"),
                    ("full.path", "false"),
                    ("single", "true"),
                ]
            ),
        ]);
        let body = client.to_string();
        let created = self.admin(
            realm,
            "POST",
            "/clients",
            Some(("application/json", body.as_bytes())),
        );
        assert_eq!(created.status, 201, "{}", created.text());
        ImportedClient {
            keycloak: self,
            realm: realm.to_owned(),
            client_id,
            converted: client,
        }
    }

    fn delete_clients(&self, realm: &str, client_id: &str) {
        let listed = self.admin(
            realm,
            "GET",
            &format!("/clients?clientId={}", encode(client_id)),
            None,
        );
        for client in listed.json().as_array().into_iter().flatten() {
            let id = client["id"].as_str().unwrap();
            self.admin(realm, "DELETE", &format!("/clients/{id}"), None);
        }
    }
}

/// A protocol mapper of a SAML client.
fn mapper(name: &str, kind: &str, config: &[(&str, &str)]) -> Value {
    let mut config: serde_json::Map<String, Value> = config
        .iter()
        .map(|(k, v)| ((*k).to_owned(), json!(v)))
        .collect();
    config.insert("attribute.nameformat".to_owned(), json!("Basic"));
    json!({ "name": name, "protocol": "saml", "protocolMapper": kind, "config": config })
}

/// A client the test made at Keycloak.
struct ImportedClient<'a> {
    keycloak: &'a Keycloak,
    realm: String,
    client_id: String,
    /// What Keycloak made of the Hub's metadata.
    converted: Value,
}

impl Drop for ImportedClient<'_> {
    fn drop(&mut self) {
        self.keycloak.delete_clients(&self.realm, &self.client_id);
    }
}

// ---------------------------------------------------------- the Hub

/// A Hub that serves TLS with a certificate of a test CA, with Keycloak's
/// realm as the provider `keycloak`.
struct TlsHub {
    hub: Hub,
    /// The test CA's certificate, which the CLI and these tests trust.
    ca: PathBuf,
    /// The Hub's certificate, which the browser trusts.
    cert: PathBuf,
}

/// A CA made for one test, and a certificate for `localhost` it signed.
/// Writes `ca.pem`, `leaf.pem`, `tls.pem` (the chain) and `tls.key`.
fn certificates(dir: &Path) {
    use rcgen::{
        BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, KeyPair,
        KeyUsagePurpose,
    };
    let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca_params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    ca_params.distinguished_name.push(
        DnType::CommonName,
        "Open Seat test CA, made for one test run",
    );
    let ca_key = KeyPair::generate().unwrap();
    let ca = ca_params.self_signed(&ca_key).unwrap();
    let mut leaf_params = CertificateParams::new(vec!["localhost".to_owned()]).unwrap();
    leaf_params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    let leaf_key = KeyPair::generate().unwrap();
    let leaf = leaf_params.signed_by(&leaf_key, &ca, &ca_key).unwrap();
    std::fs::write(dir.join("ca.pem"), ca.pem()).unwrap();
    std::fs::write(dir.join("leaf.pem"), leaf.pem()).unwrap();
    std::fs::write(dir.join("tls.pem"), format!("{}{}", leaf.pem(), ca.pem())).unwrap();
    let key = dir.join("tls.key");
    std::fs::write(&key, leaf_key.serialize_pem()).unwrap();
    std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600)).unwrap();
}

/// The Hub's configuration: TLS, and the provider with the metadata in
/// `idp.xml`. `create_accounts` is the key's value as TOML.
fn hub_toml(dir: &Path, port: u16, create_accounts: &str) -> String {
    let root = dir.display();
    format!(
        "[server]\nhub_host = \"localhost\"\nlisten = \"127.0.0.1:{port}\"\n\
         data_dir = \"{root}/data\"\nkeys_dir = \"{root}/keys\"\n\
         tls_cert = \"{root}/tls.pem\"\ntls_key = \"{root}/tls.key\"\n\
         [content]\nmode = \"subdomain\"\ndomain = \"apps.test\"\n\
         [[interpreters.python]]\nversion = \"3.13\"\npath = \"/usr/bin/python3\"\n\
         [[backends]]\nname = \"testing\"\nkind = \"process\"\ndefault = true\n\n[safeguards]\nallow_unprotected = true\n\
         [extensions.connect]\nenabled = true\n\
         [[auth.providers]]\nid = \"{PROVIDER}\"\nname = \"{PROVIDER_NAME}\"\ntype = \"saml\"\nfresh_sign_in = true\n\
         idp_metadata_file = \"{root}/idp.xml\"\nsubject = \"name_id\"\n\
         username_attribute = \"username\"\nemail_attribute = \"email\"\n\
         groups_attribute = \"groups\"\ncreate_accounts = {create_accounts}\n\
         [auth.providers.group_map]\n\"data-team\" = \"analysts\"\n\"traders-eu\" = \"traders\"\n"
    )
}

impl TlsHub {
    /// A Hub on `port` with `metadata` as the provider's, not started.
    fn new(port: u16, metadata: &str, create_accounts: &str) -> TlsHub {
        let hub = Hub::with_config_at(port, |dir, port| {
            certificates(dir);
            write_metadata(dir, metadata);
            hub_toml(dir, port, create_accounts)
        });
        let ca = hub.dir.path().join("ca.pem");
        let cert = hub.dir.path().join("leaf.pem");
        TlsHub { hub, ca, cert }
    }

    fn origin(&self) -> String {
        format!("https://localhost:{}", self.hub.port)
    }

    fn entity_id(&self) -> String {
        format!("{}/auth/saml/{PROVIDER}/metadata", self.origin())
    }

    fn acs(&self) -> String {
        format!("{}/auth/saml/{PROVIDER}/acs", self.origin())
    }

    /// Starts the Hub and signs its local administrator in with the CLI.
    fn start(&mut self) {
        let otp = self
            .hub
            .operator(&["init-admin"])
            .ok()
            .stdout
            .trim()
            .to_owned();
        self.start_again();
        self.cli(
            "admin",
            &[
                "login",
                "--server",
                &self.origin(),
                "--username",
                "admin",
                "--password-stdin",
                "--admin",
            ],
            Some(&format!("{otp}\n{ADMIN_PASSWORD}\n")),
        )
        .ok();
    }

    /// Starts the Hub; plain HTTP cannot ask a TLS listener, so the log
    /// says when it listens.
    fn start_again(&mut self) {
        self.hub
            .start_until(|hub| hub.log().contains("listening on"));
        assert!(
            self.hub
                .log()
                .contains(&format!("Hub at {}", self.origin())),
            "{}",
            self.hub.log()
        );
    }

    /// The real CLI, trusting the test CA.
    fn command(&self, profile: &str, args: &[&str]) -> std::process::Command {
        let mut command = cli_command(&self.hub.dir.path().join("cli").join(profile), args);
        command
            .env("SSL_CERT_FILE", &self.ca)
            .env_remove("SSL_CERT_DIR");
        command
    }

    fn cli(&self, profile: &str, args: &[&str], stdin: Option<&str>) -> Ran {
        run(self.command(profile, args), stdin)
    }

    /// One request to the Hub over TLS, trusting only the test CA.
    fn request(&self, method: &str, path: &str, headers: &[(&str, &str)]) -> Reply {
        let mut roots = rustls::RootCertStore::empty();
        for cert in CertificateDer::pem_file_iter(&self.ca).unwrap() {
            roots.add(cert.unwrap()).unwrap();
        }
        let config = rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
        let name = ServerName::try_from("localhost").unwrap();
        let conn = rustls::ClientConnection::new(Arc::new(config), name).unwrap();
        let tcp = TcpStream::connect(("127.0.0.1", self.hub.port)).unwrap();
        tcp.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
        let mut stream = rustls::StreamOwned::new(conn, tcp);
        exchange(
            &mut stream,
            method,
            &format!("localhost:{}", self.hub.port),
            path,
            headers,
            None,
        )
    }

    /// An account as the administrator sees it through the API.
    fn user(&self, name: &str) -> Reply {
        let bearer = format!("Bearer {}", self.hub.token("admin"));
        self.request(
            "GET",
            &format!("/api/v1/users/{name}"),
            &[("Authorization", &bearer)],
        )
    }

    fn groups_of(&self, name: &str) -> Vec<String> {
        let user = self.user(name);
        assert_eq!(user.status, 200, "{}", user.text());
        let mut groups: Vec<String> = user.json()["groups"]
            .as_array()
            .unwrap()
            .iter()
            .map(|g| g.as_str().unwrap().to_owned())
            .collect();
        groups.sort_unstable();
        groups
    }

    /// Runs a part of the browser's script with the browser's cookies of
    /// the earlier parts, and keeps its cookies for the next.
    fn browse(&self, keycloak: &Keycloak, part: &str, person: (&str, &str), more: Value) -> Value {
        let state = self.hub.dir.path().join("browser-state.json");
        let mut input = json!({
            "part": part,
            "hub": self.origin(),
            "provider": PROVIDER,
            "name": PROVIDER_NAME,
            "idp": keycloak.origin(),
            "cert": self.cert,
            "user": person.0,
            "password": person.1,
            "state_in": state,
            "state_out": state,
        });
        for (key, value) in more.as_object().into_iter().flatten() {
            input[key] = value.clone();
        }
        let seen = browser::drive("saml_keycloak.cjs", &input, || self.hub.log());
        eprintln!(
            "browser: {} {}, {part}: {}",
            seen["browser_name"], seen["browser"], seen["steps"]
        );
        seen
    }

    /// The reasons of the refused responses in the Hub's log, in order.
    fn refusal_reasons(&self) -> Vec<String> {
        plain(&self.hub.log())
            .lines()
            .filter(|l| l.contains("a SAML response was refused"))
            .filter_map(|l| {
                let rest = &l[l.find("reason=\"")? + 8..];
                Some(rest[..rest.find('"')?].to_owned())
            })
            .collect()
    }
}

fn write_metadata(dir: &Path, metadata: &str) {
    let path = dir.join("idp.xml");
    std::fs::write(&path, metadata).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
}

// ------------------------------------------------------------ helpers

/// The text without the colours of a terminal.
fn plain(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            for c in chars.by_ref() {
                if c.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn encode(value: &str) -> String {
    openseat_types::api::encode_segment(value)
}

fn form(pairs: &[(&str, &str)]) -> String {
    pairs
        .iter()
        .map(|(name, value)| format!("{name}={}", encode(value)))
        .collect::<Vec<_>>()
        .join("&")
}

fn percent_decoded(value: &str) -> Vec<u8> {
    let bytes = value.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 3 <= bytes.len() {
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

/// The `AuthnRequest` the Hub sent, from the address at Keycloak it sent
/// the browser to (the redirect binding: deflated, base64, in the query).
fn authn_request(address: &str) -> String {
    let query = &address[address.find('?').unwrap() + 1..];
    let value = query
        .split('&')
        .find_map(|p| p.strip_prefix("SAMLRequest="))
        .unwrap_or_else(|| panic!("no SAMLRequest in {address}"));
    let deflated = STANDARD.decode(percent_decoded(value)).unwrap();
    let mut xml = String::new();
    flate2::read::DeflateDecoder::new(&deflated[..])
        .read_to_string(&mut xml)
        .unwrap();
    xml
}

/// The document of a response as the browser posted it.
fn response_xml(posted: &Value) -> String {
    let encoded = posted["saml_response"]
        .as_str()
        .unwrap_or_else(|| panic!("nothing was posted: {posted}"));
    String::from_utf8(STANDARD.decode(encoded).unwrap()).unwrap()
}

/// The value of the first attribute `name` in `xml`.
fn xml_attribute(xml: &str, name: &str) -> String {
    let needle = format!(" {name}=\"");
    let rest = &xml[xml
        .find(&needle)
        .unwrap_or_else(|| panic!("no {name} in {xml}"))
        + needle.len()..];
    rest[..rest.find('"').unwrap()].to_owned()
}

/// Seconds since 1970 of a SAML time such as `2026-12-04T23:10:25.804Z`.
fn seconds_of(time: &str) -> i64 {
    let digits = |range: std::ops::Range<usize>| -> i64 { time[range].parse().unwrap() };
    let (y, m, d) = (digits(0..4), digits(5..7), digits(8..10));
    let (hh, mm, ss) = (digits(11..13), digits(14..16), digits(17..19));
    // Days from the civil date (the proleptic Gregorian calendar).
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * ((m + 9) % 12) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    days * 86_400 + hh * 3600 + mm * 60 + ss
}

fn now_seconds() -> i64 {
    i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs(),
    )
    .unwrap()
}

fn cookie<'a>(cookies: &'a Value, name: &str) -> Option<&'a Value> {
    cookies
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == name)
}

fn has_cookie_starting(cookies: &Value, prefix: &str) -> bool {
    cookies
        .as_array()
        .unwrap()
        .iter()
        .any(|c| c["name"].as_str().unwrap().starts_with(prefix))
}

/// What must hold of every sign-in that came back from Keycloak: the post
/// was cross-site, carried the waiting sign-in's `__Host-` cookie, and was
/// answered with the session cookie and the end of that cookie.
fn assert_came_back(seen: &Value, hub: &TlsHub) {
    let acs = &seen["acs"];
    let relay = acs["relay_state"].as_str().unwrap();
    assert_eq!(acs["sec_fetch_site"], "cross-site", "{acs}");
    let sent: Vec<&str> = acs["cookie_names"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c.as_str().unwrap())
        .collect();
    assert!(
        sent.contains(&format!("{SAML_COOKIE}{relay}").as_str()),
        "the cookie of the sign-in did not arrive on Keycloak's post: {sent:?}\n{}",
        hub.hub.log()
    );
    assert!(!sent.contains(&SESSION_COOKIE), "{sent:?}");
    assert_eq!(acs["status"], 303, "{acs}\n{}", hub.hub.log());
    let set = acs["set_cookie"].as_str().unwrap();
    assert!(
        set.contains(&format!("{SESSION_COOKIE}="))
            && set.contains("SameSite=Lax")
            && set.contains(&format!("{SAML_COOKIE}{relay}=;"))
            && set.contains("Max-Age=0"),
        "{set}"
    );
    // The session cookie arrived with the redirect after the post.
    let session = cookie(&seen["cookies"], SESSION_COOKIE)
        .unwrap_or_else(|| panic!("no session cookie: {}", seen["cookies"]));
    assert_eq!(session["sameSite"], "Lax", "{session}");
    assert_eq!(session["secure"], true, "{session}");
    assert_eq!(session["httpOnly"], true, "{session}");
    assert!(
        !has_cookie_starting(&seen["cookies"], SAML_COOKIE),
        "{}",
        seen["cookies"]
    );
    assert_eq!(seen["script_visible_cookies"], "", "{seen}");
}

// -------------------------------------------------------------- tests

/// CUJ-A1 with Keycloak's own form, the second sign-in from Keycloak's
/// session with changed groups, the `admin` scope of a device request
/// through `ForceAuthn`, a changed response and replays, and a changed
/// entity id. One Hub, one browser, in order.
#[test]
fn a_person_signs_in_through_keycloak_in_a_browser() {
    let Some(keycloak) = Keycloak::find() else {
        return;
    };
    let (one, _) = ANALYST_ONE;
    // The groups the realm file gives, whatever an earlier run changed.
    keycloak.membership(REALM, one, "data-team", true);
    keycloak.membership(REALM, one, "traders-eu", true);
    let mut hub = TlsHub::new(STATIC_PORT, &keycloak.descriptor(REALM), "[\"data-team\"]");
    // `check` reads Keycloak's real metadata.
    let checked = plain(&hub.hub.operator(&["check"]).all());
    assert!(
        checked.contains(&format!(
            "usable: its metadata was read: the identity provider `{}`",
            keycloak.issuer(REALM)
        )),
        "{checked}"
    );
    assert!(checked.contains(&hub.entity_id()), "{checked}");
    hub.start();

    // --- the first sign-in, with Keycloak's form ---
    let first = hub.browse(&keycloak, "sign_in", ANALYST_ONE, json!({ "state_in": "" }));
    let forms = first["keycloak_forms"].as_array().unwrap();
    assert_eq!(forms.len(), 1, "{first}");
    assert_eq!(forms[0]["username_asked"], true, "{first}");
    assert_eq!(first["landed_url"], format!("{}/", hub.origin()));
    assert!(
        first["landed_text"]
            .as_str()
            .unwrap()
            .contains(&format!("signed in as {one}")),
        "{first}"
    );
    // The waiting sign-in's cookie, as the browser held it while Keycloak
    // was asked: `__Host-`, `SameSite=None`, for the whole Hub host.
    let relay = first["acs"]["relay_state"].as_str().unwrap();
    let held = &first["saml_cookies_at_keycloak"];
    let held = cookie(held, &format!("{SAML_COOKIE}{relay}"))
        .unwrap_or_else(|| panic!("no cookie of the sign-in at Keycloak: {held}"));
    assert_eq!(held["sameSite"], "None", "{held}");
    assert_eq!(held["secure"], true, "{held}");
    assert_eq!(held["httpOnly"], true, "{held}");
    assert_eq!(held["path"], "/", "{held}");
    assert_eq!(held["domain"], "localhost", "{held}");
    assert_came_back(&first, &hub);
    // Keycloak's page posts without saying where it is (its referrer
    // policy): the Hub's origin rule must and does let that post in.
    assert_eq!(first["acs"]["origin"], "null", "{}", first["acs"]);

    // The request: no `ForceAuthn`, the persistent name id, the Hub as
    // its issuer.
    let request = authn_request(first["request_address"].as_str().unwrap());
    assert!(!request.contains("ForceAuthn=\"true\""), "{request}");
    assert!(
        request.contains("Format=\"urn:oasis:names:tc:SAML:2.0:nameid-format:persistent\""),
        "{request}"
    );
    assert!(request.contains(&hub.entity_id()), "{request}");
    // The response: an assertion signed by Keycloak, the persistent name
    // id, the Hub as audience and Keycloak's groups one attribute each.
    let response = response_xml(&first["acs"]);
    assert!(response.contains("<dsig:Signature"), "{response}");
    assert!(
        response.contains("nameid-format:persistent\">G-"),
        "{response}"
    );
    assert!(
        response.contains(&format!(
            "<saml:Audience>{}</saml:Audience>",
            hub.entity_id()
        )),
        "{response}"
    );
    assert!(
        response.matches("<saml:Attribute Name=\"groups\"").count() >= 3,
        "{response}"
    );
    let first_instant = xml_attribute(&response, "AuthnInstant");

    // The account: its name and address from the attributes, the groups
    // mapped; `unmapped` is ignored. The identity is the name id.
    let user = hub.user(one);
    assert_eq!(user.status, 200, "{}", user.text());
    let user = user.json();
    assert_eq!(user["role"], "viewer");
    assert_eq!(user["email"], format!("{one}@example.test"));
    assert_eq!(hub.groups_of(one), ["analysts", "traders"]);
    let identities = hub
        .cli("admin", &["admin", "users", "identities", one], None)
        .ok();
    let line = identities
        .stdout
        .lines()
        .find(|l| l.starts_with(&format!("{PROVIDER} ")))
        .unwrap_or_else(|| panic!("no identity of Keycloak: {}", identities.stdout));
    assert!(line.contains("G-") && !line.contains(one), "{line}");

    // --- out of the Hub and in again, from Keycloak's session ---
    keycloak.membership(REALM, one, "traders-eu", false);
    let again = hub.browse(&keycloak, "again", ANALYST_ONE, json!({}));
    assert!(
        again["after_sign_out_text"]
            .as_str()
            .unwrap()
            .contains(&format!("Sign in with {PROVIDER_NAME}")),
        "{again}"
    );
    // Keycloak signed the person in from its own session: no form.
    assert_eq!(again["keycloak_forms"], json!([]), "{again}");
    assert_came_back(&again, &hub);
    // The groups follow Keycloak's.
    assert_eq!(hub.groups_of(one), ["analysts"]);
    // What Keycloak says of the time of that sign-in: not the time the
    // person typed the password, but the time of the response. So the
    // Hub takes no sign-in for a recent one unless its request asked for
    // `ForceAuthn`, which makes Keycloak ask for the password (below).
    let again_response = response_xml(&again["acs"]);
    let again_instant = xml_attribute(&again_response, "AuthnInstant");
    assert!(
        seconds_of(&again_instant) > seconds_of(&first_instant),
        "{first_instant} {again_instant}"
    );
    assert!(
        (seconds_of(&again_instant) - seconds_of(&xml_attribute(&again_response, "IssueInstant")))
            .abs()
            <= 1,
        "{again_response}"
    );

    // --- the `admin` scope of `openseat login`, through `ForceAuthn` ---
    hub.cli(
        "admin",
        &["admin", "users", "update", one, "--role", "admin"],
        None,
    )
    .ok();
    let login = CliLogin::start_command(hub.command(
        one,
        &[
            "login",
            "--server",
            &hub.origin(),
            "--admin",
            "--label",
            "analyst laptop",
        ],
    ));
    assert!(
        login.printed.contains("ask you to sign in again"),
        "{}",
        login.printed
    );
    let device = hub.browse(
        &keycloak,
        "device",
        ANALYST_ONE,
        json!({ "user_code": login.user_code }),
    );
    let asked = device["approval_page_text"].as_str().unwrap();
    assert!(
        asked.contains("analyst laptop") && asked.contains("admin"),
        "{asked}"
    );
    // `ForceAuthn` in the request, and Keycloak asks for the password
    // although its session is live; it knows who, so not for the name.
    let request = authn_request(device["request_address"].as_str().unwrap());
    assert!(request.contains("ForceAuthn=\"true\""), "{request}");
    let forms = device["keycloak_forms"].as_array().unwrap();
    assert_eq!(forms.len(), 1, "Keycloak did not ask again: {device}");
    assert_eq!(forms[0]["username_asked"], false, "{device}");
    let device_response = response_xml(&device["acs"]);
    let device_instant = xml_attribute(&device_response, "AuthnInstant");
    assert!(
        seconds_of(&device_instant) >= seconds_of(&again_instant),
        "{again_instant} {device_instant}"
    );
    assert_eq!(device["acs"]["status"], 200, "{}", device["acs"]);
    assert!(
        device["approved_text"]
            .as_str()
            .unwrap()
            .contains("with the scopes read deploy run admin"),
        "{device}"
    );
    let done = login.finish();
    assert_eq!(done.code, 0, "{}", done.all());
    assert!(
        done.stdout.contains(&format!("as {one}.")),
        "{}",
        done.all()
    );
    let tokens = hub.cli(one, &["--json", "tokens", "list"], None).ok();
    assert!(tokens.stdout.contains("\"admin\""), "{}", tokens.stdout);

    // --- the Connect token form, from the session Keycloak gave without
    // asking for the password ---
    let form = hub.browse(&keycloak, "token_form", ANALYST_ONE, json!({}));
    let first = form["first_text"].as_str().unwrap();
    assert!(
        first.contains("needs a sign-in at") && first.contains("Sign in again at"),
        "the form opened without a new sign-in: {form}"
    );
    // The button posted, and the answer is the page with the link.
    assert!(
        form["link_text"]
            .as_str()
            .is_some_and(|t| t.contains("Continue to sign in again")),
        "{form}"
    );
    let request = authn_request(form["request_address"].as_str().unwrap());
    assert!(request.contains("ForceAuthn=\"true\""), "{request}");
    let forms = form["keycloak_forms"].as_array().unwrap();
    assert_eq!(forms.len(), 1, "Keycloak did not ask again: {form}");
    assert_eq!(forms[0]["username_asked"], false, "{form}");
    assert_eq!(form["acs"]["status"], 303, "{}", form["acs"]);
    // The session of that sign-in is recent: the form, and no loop.
    let shown = form["form_text"].as_str().unwrap();
    assert!(
        shown.contains("Expires after") && !shown.contains("Continue to sign in again"),
        "{form}"
    );

    // --- `openseat login --fresh`, without the `admin` scope ---
    let login = CliLogin::start_command(hub.command(
        one,
        &[
            "login",
            "--server",
            &hub.origin(),
            "--fresh",
            "--label",
            "fresh laptop",
        ],
    ));
    let device = hub.browse(
        &keycloak,
        "device",
        ANALYST_ONE,
        json!({ "user_code": login.user_code }),
    );
    let asked = device["approval_page_text"].as_str().unwrap();
    assert!(asked.contains("A recent sign-in"), "{asked}");
    let request = authn_request(device["request_address"].as_str().unwrap());
    assert!(request.contains("ForceAuthn=\"true\""), "{request}");
    let forms = device["keycloak_forms"].as_array().unwrap();
    assert_eq!(forms.len(), 1, "Keycloak did not ask again: {device}");
    let done = login.finish();
    assert_eq!(done.code, 0, "{}", done.all());
    // Its token makes what needs a recent sign-in.
    let made = hub.cli(
        one,
        &["tokens", "create", "--connect", "--label", "rstudio"],
        None,
    );
    assert_eq!(made.code, 0, "{}", made.all());

    // --- a changed response, and replays ---
    let refused_before = hub.refusal_reasons().len();
    let attacks = hub.browse(
        &keycloak,
        "attacks",
        ANALYST_ONE,
        json!({ "replay": {
            "saml_response": device["acs"]["saml_response"],
            "relay_state": device["acs"]["relay_state"],
        }}),
    );
    for (what, reason) in [
        ("tampered", "signature"),
        ("replayed", "no_request"),
        ("replayed_into_new", "in_response_to"),
    ] {
        let seen = &attacks[what];
        assert_eq!(seen["status"], 400, "{what}: {seen}");
        let text = seen["page_text"].as_str().unwrap();
        assert!(
            text.contains("Sign-in failed") && text.contains("auth.provider_error"),
            "{what}: {text}"
        );
        // Nothing says which check failed.
        assert!(!text.contains(reason), "{what}: {text}");
        assert!(
            seen["set_cookie"].as_str().unwrap().is_empty(),
            "{what}: {seen}"
        );
    }
    assert_eq!(attacks["tampered"]["changed"], true);
    // The changed response came with the cookie of its waiting sign-in:
    // only the signature refused it.
    for what in ["tampered", "replayed_into_new"] {
        let seen = &attacks[what];
        let relay = seen["relay_state"].as_str().unwrap();
        assert!(
            seen["cookie_names"]
                .as_array()
                .unwrap()
                .contains(&json!(format!("{SAML_COOKIE}{relay}"))),
            "{what}: {seen}"
        );
    }
    let reasons = hub.refusal_reasons();
    assert_eq!(
        reasons[refused_before..],
        ["signature", "no_request", "in_response_to"],
        "{}",
        hub.hub.log()
    );
    // No session came of any of them.
    assert!(
        cookie(&attacks["cookies"], SESSION_COOKIE).is_none(),
        "{}",
        attacks["cookies"]
    );
    // Every other address that changes state still refuses a post from
    // Keycloak's site.
    assert_eq!(attacks["foreign_sign_out"]["status"], 403, "{attacks}");

    // --- another entity id under the same provider id ---
    hub.hub.stop();
    let moved = keycloak.descriptor(REALM).replace(
        &keycloak.issuer(REALM),
        &format!("{}-moved", keycloak.issuer(REALM)),
    );
    write_metadata(hub.hub.dir.path(), &moved);
    let checked = plain(&hub.hub.operator(&["check"]).all());
    assert!(
        checked.contains("NOT USED (auth.provider_misconfigured)")
            && checked.contains(&keycloak.issuer(REALM)),
        "{checked}"
    );
    hub.start_again();
    let start = hub.request("GET", &format!("/auth/signin/{PROVIDER}"), &[]);
    assert_eq!(start.status, 503, "{}", start.text());
    assert!(
        start.text().contains("auth.provider_misconfigured"),
        "{}",
        start.text()
    );
    // G-3: the local administrator signs in whatever the provider does.
    hub.cli(
        "admin-again",
        &[
            "login",
            "--server",
            &hub.origin(),
            "--username",
            "admin",
            "--password-stdin",
        ],
        Some(&format!("{ADMIN_PASSWORD}\n")),
    )
    .ok();
}

/// The Hub's metadata imported into Keycloak makes a working client; a
/// person without groups gets an account without groups; and the Hub's
/// session ends at the assertion's `SessionNotOnOrAfter`, which the
/// short realm puts 60 seconds after the sign-in.
#[test]
fn the_hub_s_metadata_imported_into_keycloak_signs_in_until_session_not_on_or_after() {
    let Some(keycloak) = Keycloak::find() else {
        return;
    };
    let (two, _) = ANALYST_TWO;
    let mut hub = TlsHub::new(
        common::free_port(),
        &keycloak.descriptor(SHORT_REALM),
        "\"always\"",
    );
    hub.start();

    // The Hub's metadata, as an operator downloads it.
    let metadata = hub.request("GET", &format!("/auth/saml/{PROVIDER}/metadata"), &[]);
    assert_eq!(metadata.status, 200, "{}", metadata.text());
    assert_eq!(
        metadata.header("content-type"),
        Some("application/samlmetadata+xml")
    );
    let metadata = metadata.text();
    assert!(
        metadata.contains(&format!("entityID=\"{}\"", hub.entity_id())),
        "{metadata}"
    );
    let client = keycloak.import_client(SHORT_REALM, &metadata);
    // What Keycloak read from it: the entity id as the client's id, the
    // assertion consumer address, signed assertions.
    let converted = &client.converted;
    assert_eq!(converted["clientId"], hub.entity_id(), "{converted}");
    assert_eq!(converted["protocol"], "saml", "{converted}");
    let attributes = &converted["attributes"];
    assert_eq!(
        attributes["saml_assertion_consumer_url_post"],
        hub.acs(),
        "{converted}"
    );
    assert_eq!(
        attributes["saml.assertion.signature"], "true",
        "{converted}"
    );
    assert_eq!(
        attributes["saml_name_id_format"], "persistent",
        "{converted}"
    );

    let seen = hub.browse(&keycloak, "sign_in", ANALYST_TWO, json!({ "state_in": "" }));
    assert_came_back(&seen, &hub);
    assert!(
        seen["landed_text"]
            .as_str()
            .unwrap()
            .contains(&format!("signed in as {two}")),
        "{seen}"
    );
    assert!(hub.groups_of(two).is_empty());

    // Keycloak's session, and so the Hub's, ends 60 seconds after the
    // response.
    let response = response_xml(&seen["acs"]);
    let instant = seconds_of(&xml_attribute(&response, "AuthnInstant"));
    let end = seconds_of(&xml_attribute(&response, "SessionNotOnOrAfter"));
    assert!((55..=65).contains(&(end - instant)), "{response}");
    let still = hub.browse(&keycloak, "visit", ANALYST_TWO, json!({}));
    assert!(
        still["landed_text"]
            .as_str()
            .unwrap()
            .contains(&format!("signed in as {two}")),
        "{still}"
    );
    let wait = end + 2 - now_seconds();
    if wait > 0 {
        std::thread::sleep(Duration::from_secs(u64::try_from(wait).unwrap()));
    }
    let after = hub.browse(&keycloak, "visit", ANALYST_TWO, json!({}));
    let text = after["landed_text"].as_str().unwrap();
    assert!(
        !text.contains("signed in as") && text.contains(&format!("Sign in with {PROVIDER_NAME}")),
        "the session outlived SessionNotOnOrAfter: {text}"
    );
    drop(client);
}
