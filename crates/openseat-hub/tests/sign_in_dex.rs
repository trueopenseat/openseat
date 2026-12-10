//! Sign-in through a real identity provider: dex, with the configuration
//! in `tests/e2e/idp/dex.yaml` (gates G-1 and G-2 against something the
//! project did not write). The browser's part is played by requests as a
//! browser sends them, at the Hub and at dex's own login and grant pages.
//!
//! dex signs its tokens with RS256, so these tests also cover a second
//! signing algorithm beside the ES256 of the test provider in
//! `sign_in.rs`.
//!
//! The tests need dex running with that file, and its issuer in
//! `OPENSEAT_TEST_DEX` (`http://127.0.0.1:5556/dex`). Without the variable
//! each test prints a line that says so and checks nothing. Each test's Hub
//! listens on a port of its own that the file names as a redirect address.

mod common;

use common::{ADMIN_PASSWORD, CliLogin, Hub, Jar, Reply, cli_command, http, run};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

const VARIABLE: &str = "OPENSEAT_TEST_DEX";
/// The client of the Hub in `dex.yaml`.
const CLIENT_ID: &str = "openseat-dex-test";
/// The client secret in `dex.yaml`: a test value, published on purpose.
const CLIENT_SECRET: &str = "dex test secret, not a real one";
const ADA: (&str, &str) = ("ada@example.com", "ada test password, not a secret");
const EVE: (&str, &str) = ("eve@example.com", "eve test password, not a secret");

/// dex as the tests reach it.
struct Dex {
    /// The issuer, such as `http://127.0.0.1:5556/dex`.
    issuer: String,
    /// `host:port` of the issuer.
    host: String,
    port: u16,
}

impl Dex {
    /// dex, if the variable names it. Fails when it is named but does not
    /// answer, so that a broken set-up is not taken for a skipped test.
    fn find() -> Option<Dex> {
        let Ok(issuer) = std::env::var(VARIABLE) else {
            eprintln!(
                "SKIPPED: the sign-in tests against dex did not run: {VARIABLE} is not set. \
                 Run dex with tests/e2e/idp/dex.yaml and set {VARIABLE} to its issuer, \
                 http://127.0.0.1:5556/dex."
            );
            return None;
        };
        let issuer = issuer.trim_end_matches('/').to_owned();
        let host = issuer
            .strip_prefix("http://")
            .and_then(|rest| rest.split('/').next())
            .unwrap_or_else(|| panic!("{VARIABLE} must be an http:// address: {issuer}"))
            .to_owned();
        let port = host
            .rsplit_once(':')
            .and_then(|(_, port)| port.parse().ok())
            .unwrap_or_else(|| panic!("{VARIABLE} must name a port: {issuer}"));
        let dex = Dex { issuer, host, port };
        let discovery = dex.get("/.well-known/openid-configuration");
        assert_eq!(
            discovery.status,
            200,
            "dex does not answer at {}: {}",
            dex.issuer,
            discovery.text()
        );
        Some(dex)
    }

    /// The path of an address at dex, from the root of its host.
    fn path_of<'a>(&self, address: &'a str) -> &'a str {
        address
            .strip_prefix(&format!("http://{}", self.host))
            .unwrap_or(address)
    }

    /// A request to dex below the issuer, such as `/keys`.
    fn get(&self, below_issuer: &str) -> Reply {
        let path = format!("{}{below_issuer}", self.path_of(&self.issuer));
        http(self.port, "GET", &self.host, &path, &[], None)
    }

    /// What a person does at dex once the Hub sent their browser to
    /// `address`: the login form with `login` and `password`, then the
    /// page that asks them to grant the Hub access. Returns the address
    /// dex sends the browser back to, which must be on `hub_origin`.
    fn sign_in(&self, address: &str, (login, password): (&str, &str), hub_origin: &str) -> String {
        let mut method = "GET";
        let mut path = self.path_of(address).to_owned();
        let mut body: Option<String> = None;
        let mut seen = Vec::new();
        for _ in 0..10 {
            let headers: &[(&str, &str)] = if body.is_some() {
                &[("Content-Type", "application/x-www-form-urlencoded")]
            } else {
                &[]
            };
            let reply = http(
                self.port,
                method,
                &self.host,
                &path,
                headers,
                body.as_deref().map(str::as_bytes),
            );
            seen.push(format!("{method} {path} -> {}", reply.status));
            match reply.status {
                302 | 303 => {
                    let to = reply.header("location").unwrap().to_owned();
                    if to.starts_with(hub_origin) {
                        return to;
                    }
                    method = "GET";
                    path = self.path_of(&to).to_owned();
                    body = None;
                }
                200 => {
                    let page = reply.text();
                    if page.contains("name=\"login\"") {
                        // The login form: posted to its `action`.
                        method = "POST";
                        path = unescape(&attribute(&page, "<form", "action").unwrap());
                        body = Some(form(&[("login", login), ("password", password)]));
                    } else if page.contains("name=\"approval\"") {
                        // The grant page: its form has no `action`, so it
                        // goes to the page's own address.
                        let request = attribute(&page, "name=\"req\"", "value").unwrap();
                        method = "POST";
                        body = Some(form(&[("req", &request), ("approval", "approve")]));
                    } else {
                        panic!("a page of dex the test does not know, at {path}:\n{page}");
                    }
                }
                status => panic!("dex answered {status} after {seen:?}:\n{}", reply.text()),
            }
        }
        panic!("dex did not send the browser back to the Hub: {seen:?}");
    }
}

/// The value of attribute `name` in the first tag at or after `after`.
fn attribute(html: &str, after: &str, name: &str) -> Option<String> {
    let rest = &html[html.find(after)?..];
    let rest = &rest[rest.find(&format!("{name}=\""))? + name.len() + 2..];
    Some(rest[..rest.find('"')?].to_owned())
}

/// An attribute value as the browser reads it.
fn unescape(value: &str) -> String {
    value
        .replace("&amp;", "&")
        .replace("&#43;", "+")
        .replace("&#39;", "'")
        .replace("&quot;", "\"")
}

fn form(pairs: &[(&str, &str)]) -> String {
    pairs
        .iter()
        .map(|(name, value)| format!("{name}={}", openseat_types::api::encode_segment(value)))
        .collect::<Vec<_>>()
        .join("&")
}

/// Writes the client secret where only its owner can read it.
fn write_secret(dir: &Path, secret: &str) -> PathBuf {
    let path = dir.join("dex-client-secret");
    std::fs::write(&path, format!("{secret}\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    path
}

/// The Hub's configuration with dex as the provider `dex`: accounts for
/// members of `data-team`, and two of dex's groups mapped.
fn hub_toml(dir: &Path, port: u16, issuer: &str, secret: &Path) -> String {
    format!(
        "[server]\nhub_host = \"localhost\"\nlisten = \"127.0.0.1:{port}\"\n\
         data_dir = \"{0}/data\"\nkeys_dir = \"{0}/keys\"\nallow_insecure_cookies = true\n\
         [content]\nmode = \"subdomain\"\ndomain = \"apps.test\"\n\
         [[interpreters.python]]\nversion = \"3.13\"\npath = \"/usr/bin/python3\"\n\
         [[backends]]\nname = \"testing\"\nkind = \"process\"\ndefault = true\n\n[safeguards]\nallow_unprotected = true\n\
         [auth]\n\
         [[auth.providers]]\nid = \"dex\"\nname = \"dex\"\ntype = \"oidc\"\nfresh_sign_in = true\n\
         issuer = \"{issuer}\"\nclient_id = \"{CLIENT_ID}\"\nclient_secret_file = \"{1}\"\n\
         scopes = [\"openid\", \"profile\", \"email\", \"groups\"]\n\
         create_accounts = [\"data-team\"]\n\
         [auth.providers.group_map]\n\"data-team\" = \"analysts\"\n\"traders-eu\" = \"traders\"\n",
        dir.display(),
        secret.display(),
    )
}

/// A Hub on `port` with dex under `issuer` and the client secret
/// `secret`, not started yet.
fn hub_with(port: u16, issuer: &str, secret: &str) -> Hub {
    Hub::with_config_at(port, |dir, port| {
        let secret = write_secret(dir, secret);
        hub_toml(dir, port, issuer, &secret)
    })
}

/// Starts the Hub and signs the administrator in with the CLI. Returns the
/// administrator's token.
fn start(hub: &mut Hub) -> String {
    let otp = hub.operator(&["init-admin"]).ok().stdout.trim().to_owned();
    hub.start();
    hub.login("admin", "admin", &otp, Some(ADMIN_PASSWORD), true)
        .ok();
    hub.token("admin")
}

/// A browser: the Hub host's cookies, and dex's pages.
struct Browser<'a> {
    hub: &'a Hub,
    dex: &'a Dex,
    jar: Jar,
}

impl<'a> Browser<'a> {
    fn new(hub: &'a Hub, dex: &'a Dex) -> Self {
        Browser {
            hub,
            dex,
            jar: Jar::default(),
        }
    }

    fn request(&mut self, method: &str, path: &str, body: Option<&str>) -> Reply {
        let cookies = self.jar.header();
        let origin = self.hub.hub_origin();
        let mut headers = vec![("Accept", "text/html")];
        if !cookies.is_empty() {
            headers.push(("Cookie", &cookies));
        }
        if body.is_some() {
            headers.push(("Origin", &origin));
            headers.push(("Content-Type", "application/x-www-form-urlencoded"));
        }
        let reply = http(
            self.hub.port,
            method,
            &self.hub.hub_host(),
            path,
            &headers,
            body.map(str::as_bytes),
        );
        self.jar.take(&reply);
        reply
    }

    fn get(&mut self, path: &str) -> Reply {
        self.request("GET", path, None)
    }

    /// A form of the Hub's own pages.
    fn post(&mut self, path: &str, pairs: &[(&str, &str)]) -> Reply {
        self.request("POST", path, Some(&form(pairs)))
    }

    /// Starts a sign-in through dex and returns the address at dex the Hub
    /// sends the browser to.
    fn send_to_dex(&mut self, return_to: &str) -> String {
        let begun = self.get(&format!(
            "/auth/signin/dex?return={}",
            openseat_types::api::encode_segment(return_to)
        ));
        assert_eq!(begun.status, 302, "{}", begun.text());
        assert!(self.jar.has("openseat_flow"), "{:?}", begun.headers);
        begun.header("location").unwrap().to_owned()
    }

    /// The whole sign-in through dex as `person`. Returns the Hub's answer
    /// to the callback.
    fn sign_in(&mut self, person: (&str, &str), return_to: &str) -> Reply {
        let address = self.send_to_dex(return_to);
        let origin = self.hub.hub_origin();
        let back = self.dex.sign_in(&address, person, &origin);
        let callback = back.strip_prefix(&origin).unwrap().to_owned();
        assert!(
            callback.starts_with("/auth/callback/dex?"),
            "dex sent the browser to {back}"
        );
        let reply = self.get(&callback);
        assert!(!self.jar.has("openseat_flow"), "{:?}", reply.headers);
        reply
    }

    /// The name the front page shows, if someone is signed in.
    fn signed_in_as(&mut self) -> Option<String> {
        let page = self.get("/");
        let text = page.text();
        let (_, rest) = text.split_once("signed in as <strong>")?;
        rest.split_once("</strong>")
            .map(|(name, _)| name.to_owned())
    }
}

/// Asserts that a page refuses with the status and shows the code.
#[track_caller]
fn refused(reply: &Reply, status: u16, code: &str) {
    assert_eq!(reply.status, status, "{}", reply.text());
    assert!(
        reply.text().contains(&format!("<code>{code}</code>")),
        "the page does not show {code}: {}",
        reply.text()
    );
    assert!(
        !reply
            .set_cookies()
            .iter()
            .any(|c| c.starts_with("openseat_session=") && c.len() > "openseat_session=".len()),
        "a refused sign-in sets no session"
    );
}

fn user(hub: &Hub, admin: &str, name: &str) -> Reply {
    hub.api("GET", &format!("/api/v1/users/{name}"), Some(admin), None)
}

#[test]
fn dex_signs_its_tokens_with_rs256_only() {
    let Some(dex) = Dex::find() else { return };
    // What dex says it signs with, and the keys it publishes: so a
    // sign-in through it below shows that the Hub checks RS256.
    let discovery = dex.get("/.well-known/openid-configuration").json();
    assert_eq!(discovery["issuer"], dex.issuer.as_str());
    assert_eq!(
        discovery["id_token_signing_alg_values_supported"],
        serde_json::json!(["RS256"])
    );
    let keys = dex.get("/keys").json();
    let keys = keys["keys"].as_array().unwrap();
    assert!(!keys.is_empty());
    for key in keys {
        assert_eq!(key["kty"], "RSA", "{key}");
        assert_eq!(key["alg"], "RS256", "{key}");
    }
}

#[test]
fn a_person_signs_in_through_dex_and_gets_an_account_with_the_groups_dex_reports() {
    let Some(dex) = Dex::find() else { return };
    let mut hub = hub_with(5581, &dex.issuer, CLIENT_SECRET);
    let checked = hub.operator(&["check"]);
    assert!(
        checked
            .stdout
            .contains("usable: its configuration was read"),
        "{}",
        checked.all()
    );
    let admin = start(&mut hub);

    let mut browser = Browser::new(&hub, &dex);
    let page = browser.get("/auth/signin");
    assert!(
        page.text().contains("href=\"/auth/signin/dex?return=%2F\""),
        "{}",
        page.text()
    );
    // The Hub asks dex for the code flow with PKCE, a nonce, and the
    // scopes of the configuration.
    let address = browser.send_to_dex("/");
    assert!(
        address.starts_with(&format!("{}/auth?", dex.issuer)),
        "{address}"
    );
    for part in [
        "response_type=code",
        &format!("client_id={CLIENT_ID}"),
        "code_challenge_method=S256",
        "code_challenge=",
        "nonce=",
        "scope=openid%20profile%20email%20groups",
    ] {
        assert!(address.contains(part), "{part}: {address}");
    }

    assert_eq!(user(&hub, &admin, "ada").status, 404);
    let mut browser = Browser::new(&hub, &dex);
    let reply = browser.sign_in(ADA, "/");
    assert_eq!(reply.status, 303, "{}\n{}", reply.text(), hub.log());
    assert_eq!(reply.header("location"), Some("/"));
    assert_eq!(browser.signed_in_as().as_deref(), Some("ada"));

    // The account dex's claims made: the name, the address, and the
    // mapped groups; `unmapped` is ignored.
    let ada = user(&hub, &admin, "ada").json();
    assert_eq!(ada["role"], "viewer");
    assert_eq!(ada["email"], "ada@example.com");
    let mut groups: Vec<&str> = ada["groups"]
        .as_array()
        .unwrap()
        .iter()
        .map(|g| g.as_str().unwrap())
        .collect();
    groups.sort_unstable();
    assert_eq!(groups, ["analysts", "traders"]);
    // The identity is dex's subject for ada, not her name or address.
    let listed = hub
        .cli(
            "admin",
            None,
            &["admin", "users", "identities", "ada"],
            None,
        )
        .ok();
    let line = listed
        .stdout
        .lines()
        .find(|l| l.starts_with("dex "))
        .unwrap_or_else(|| panic!("no identity of dex: {}", listed.stdout));
    assert!(!line.contains("ada"), "{line}");

    // The next sign-in finds the same account by that subject.
    let mut again = Browser::new(&hub, &dex);
    assert_eq!(again.sign_in(ADA, "/").status, 303);
    assert_eq!(again.signed_in_as().as_deref(), Some("ada"));

    // Eve is not in `data-team` at dex, so she gets no account.
    let mut eve = Browser::new(&hub, &dex);
    refused(&eve.sign_in(EVE, "/"), 403, "auth.no_account");
    assert_eq!(eve.signed_in_as(), None);
    assert_eq!(user(&hub, &admin, "eve").status, 404);
}

#[test]
fn the_cli_signs_in_through_dex_on_the_device_page() {
    let Some(dex) = Dex::find() else { return };
    let mut hub = hub_with(5582, &dex.issuer, CLIENT_SECRET);
    start(&mut hub);

    // The CLI sees the provider and asks for a code.
    let config_dir = hub.dir.path().join("cli").join("ada");
    let login = CliLogin::start(&config_dir, &hub.hub_origin(), &["--label", "ada's laptop"]);
    let device_page = format!("{}/auth/device", hub.hub_origin());
    assert!(login.printed.contains(&device_page), "{}", login.printed);

    // The person opens the page, is sent to sign in, and signs in at dex.
    let mut browser = Browser::new(&hub, &dex);
    let anonymous = browser.get("/auth/device");
    assert_eq!(anonymous.status, 303);
    assert_eq!(
        anonymous.header("location"),
        Some("/auth/signin?return=%2Fauth%2Fdevice")
    );
    let signed_in = browser.sign_in(ADA, "/auth/device");
    assert_eq!(signed_in.status, 303, "{}", signed_in.text());
    assert_eq!(signed_in.header("location"), Some("/auth/device"));

    // Types the code, sees who asks, approves.
    let page = browser.post("/auth/device", &[("user_code", &login.user_code)]);
    assert_eq!(page.status, 200, "{}", page.text());
    let text = page.text();
    assert!(text.contains("ada&#39;s laptop"), "{text}");
    assert!(text.contains("<dd>ada</dd>"), "{text}");
    let approved = browser.post(
        "/auth/device",
        &[("user_code", &login.user_code), ("action", "approve")],
    );
    assert!(
        approved.text().contains("The sign-in is approved"),
        "{}",
        approved.text()
    );

    let done = login.finish();
    assert_eq!(done.code, 0, "{}", done.all());
    assert!(done.stdout.contains("as ada."), "{}", done.all());
    let whoami = run(cli_command(&config_dir, &["whoami"]), None).ok();
    assert!(whoami.stdout.contains("user:    ada"), "{}", whoami.stdout);
}

#[test]
fn a_wrong_client_secret_is_refused_as_a_misconfigured_provider() {
    let Some(dex) = Dex::find() else { return };
    let mut hub = hub_with(5583, &dex.issuer, "not the secret dex knows, a test value");
    start(&mut hub);
    let mut browser = Browser::new(&hub, &dex);
    // dex shows its pages as usual; the Hub's exchange of the code fails.
    let reply = browser.sign_in(ADA, "/");
    refused(&reply, 503, "auth.provider_misconfigured");
    assert_eq!(browser.signed_in_as(), None);
    // The page and the Hub's log name the cause; `openseat-hub check`
    // cannot see it.
    assert!(
        reply
            .text()
            .contains("does not accept the Hub&#39;s client id and secret"),
        "{}",
        reply.text()
    );
    assert!(
        hub.log()
            .contains("does not accept the Hub's client id and secret"),
        "{}",
        hub.log()
    );
}

#[test]
fn an_issuer_that_differs_from_what_dex_publishes_is_refused() {
    let Some(dex) = Dex::find() else { return };
    // The same dex, named with a closing `/`: dex says its issuer is
    // without it, and the two must be the same exactly.
    let mut hub = Hub::with_config(|dir, port| {
        let secret = write_secret(dir, CLIENT_SECRET);
        hub_toml(dir, port, &format!("{}/", dex.issuer), &secret)
    });
    let checked = hub.operator(&["check"]);
    assert_ne!(checked.code, 0, "{}", checked.all());
    assert!(
        checked
            .stdout
            .contains("NOT USED (auth.provider_misconfigured)")
            && checked.stdout.contains("says its issuer is"),
        "{}",
        checked.all()
    );
    start(&mut hub);
    let mut browser = Browser::new(&hub, &dex);
    refused(
        &browser.get("/auth/signin/dex"),
        503,
        "auth.provider_misconfigured",
    );
}

#[test]
fn another_issuer_under_the_id_dex_had_makes_the_provider_unusable() {
    let Some(dex) = Dex::find() else { return };
    let mut hub = hub_with(5584, &dex.issuer, CLIENT_SECRET);
    start(&mut hub);
    // A sign-in through dex records its issuer for the id `dex`.
    assert_eq!(Browser::new(&hub, &dex).sign_in(ADA, "/").status, 303);
    hub.stop();

    // The id now names another issuer.
    let secret = hub.dir.path().join("dex-client-secret");
    let elsewhere = "http://127.0.0.1:9/another-provider";
    std::fs::write(
        hub.config_path(),
        hub_toml(hub.dir.path(), hub.port, elsewhere, &secret),
    )
    .unwrap();
    let checked = hub.operator(&["check"]);
    assert_ne!(checked.code, 0, "{}", checked.all());
    assert!(
        checked
            .stdout
            .contains("NOT USED (auth.provider_misconfigured)")
            && checked.stdout.contains(&dex.issuer)
            && checked.stdout.contains("never reused"),
        "{}",
        checked.all()
    );
    hub.start();
    let mut browser = Browser::new(&hub, &dex);
    refused(
        &browser.get("/auth/signin/dex"),
        503,
        "auth.provider_misconfigured",
    );

    // With dex's address restored, ada signs in again.
    hub.stop();
    std::fs::write(
        hub.config_path(),
        hub_toml(hub.dir.path(), hub.port, &dex.issuer, &secret),
    )
    .unwrap();
    hub.start();
    let mut browser = Browser::new(&hub, &dex);
    assert_eq!(browser.sign_in(ADA, "/").status, 303);
    assert_eq!(browser.signed_in_as().as_deref(), Some("ada"));
}
