//! What the end-to-end tests of integrations share: a Hub with the
//! stand-ins of `standin.rs`, users, the integrations, and a record of
//! everything the Hub answered for the scan of G-8.

#![allow(dead_code)]

use super::common::{self, ADMIN_PASSWORD, Hub, Jar, Reply, http};
use super::standin::{CLIENT_SECRET, StandIn};
use std::cell::RefCell;

pub const ALICE_PASSWORD: &str = "alice has a long password";
pub const BOB_PASSWORD: &str = "bob has a long password too";
pub const POLICY: &str =
    "default-src 'none'; style-src 'self'; frame-ancestors 'none'; form-action 'self'";

/// Everything the Hub answered, for the scan of G-8.
pub struct Seen(pub RefCell<String>);

impl Seen {
    pub fn keep(&self, reply: &Reply) {
        let mut seen = self.0.borrow_mut();
        for (name, value) in &reply.headers {
            seen.push_str(&format!("{name}: {value}\n"));
        }
        seen.push_str(&reply.text());
        seen.push('\n');
    }

    pub fn text(&self, text: &str) {
        self.0.borrow_mut().push_str(text);
    }
}

pub struct World {
    pub hub: Hub,
    pub si: StandIn,
    pub seen: Seen,
    pub admin: String,
}

impl World {
    pub fn api(&self, method: &str, path: &str, token: &str, json: Option<&str>) -> Reply {
        let reply = self.hub.api(method, path, Some(token), json);
        self.seen.keep(&reply);
        reply
    }

    pub fn page(&self, method: &str, path: &str, jar: &Jar, origin: Option<&str>) -> Reply {
        let cookie = jar.header();
        let mut headers = vec![("Cookie", cookie.as_str())];
        let own = self.hub.hub_origin();
        if method == "POST" {
            headers.push(("Origin", origin.unwrap_or(&own)));
            headers.push(("Content-Type", "application/x-www-form-urlencoded"));
        }
        let body: Option<&[u8]> = (method == "POST").then_some(b"");
        let reply = http(
            self.hub.port,
            method,
            &self.hub.hub_host(),
            path,
            &headers,
            body,
        );
        self.seen.keep(&reply);
        reply
    }

    pub fn cli(&self, profile: &str, args: &[&str], stdin: Option<&str>) -> common::Ran {
        let ran = self.hub.cli(profile, None, args, stdin);
        self.seen.text(&ran.stdout);
        self.seen.text(&ran.stderr);
        ran
    }

    /// Starts connecting and comes back from the service: the callback's
    /// answer, with the cookies taken into `jar`.
    pub fn connect(&self, jar: &mut Jar, integration: &str) -> Reply {
        let started = self.page(
            "POST",
            &format!("/auth/integrations/{integration}/connect"),
            jar,
            None,
        );
        assert_eq!(started.status, 303, "{}", started.text());
        jar.take(&started);
        let location = started.header("location").unwrap().to_owned();
        let back = self.si.authorize(&location);
        let path = back
            .strip_prefix(&self.hub.hub_origin())
            .unwrap()
            .to_owned();
        let page = self.page("GET", &path, jar, None);
        jar.take(&page);
        page
    }

    pub fn connections(&self, token: &str) -> Vec<serde_json::Value> {
        let reply = self.api("GET", "/api/v1/users/me/connections", token, None);
        assert_eq!(reply.status, 200, "{}", reply.text());
        reply.json().as_array().unwrap().clone()
    }
}

pub fn code(reply: &Reply) -> String {
    reply.json()["code"]
        .as_str()
        .unwrap_or_else(|| panic!("no code in {}", reply.text()))
        .to_owned()
}

pub fn add_user(w: &World, name: &str, role: &str, password: &str) {
    let made = w
        .cli(
            "admin",
            &["--json", "admin", "users", "create", name, "--role", role],
            None,
        )
        .ok();
    let user: serde_json::Value = serde_json::from_str(&made.stdout).unwrap();
    let otp = user["one_time_password"].as_str().unwrap();
    w.hub.login(name, name, otp, Some(password), false).ok();
}

pub fn start(extra: &str) -> World {
    start_with(|config| config + extra)
}

/// As [`start`], with the whole configuration changed by `edit`.
pub fn start_with(edit: impl FnOnce(String) -> String) -> World {
    let mut hub = Hub::new();
    let si = StandIn::start(hub.dir.path());
    let mut config = std::fs::read_to_string(hub.config_path()).unwrap();
    config.push_str(&si.hub_config());
    std::fs::write(hub.config_path(), edit(config)).unwrap();
    let otp = hub.operator(&["init-admin"]).ok().stdout.trim().to_owned();
    hub.start();
    hub.login("admin", "admin", &otp, Some(ADMIN_PASSWORD), true)
        .ok();
    let admin = hub.token("admin");
    let w = World {
        hub,
        si,
        seen: Seen(RefCell::new(String::new())),
        admin,
    };
    add_user(&w, "alice", "publisher", ALICE_PASSWORD);
    add_user(&w, "bob", "publisher", BOB_PASSWORD);
    w
}

pub fn secret_file(w: &World) -> String {
    let path = w.hub.dir.path().join("client-secret");
    std::fs::write(&path, format!("{CLIENT_SECRET}\n")).unwrap();
    path.display().to_string()
}

pub fn create_integrations(w: &World) {
    let base = w.si.base();
    let secret = secret_file(w);
    // github through the CLI, which prints the redirect address.
    let made = w
        .cli(
            "admin",
            &[
                "admin",
                "integrations",
                "create",
                "gh",
                "--template",
                "github",
                "--display-name",
                "GitHub",
                "--client-id",
                "gh-client",
                "--client-secret-file",
                &secret,
                "--scope",
                "repo",
                "--scope",
                "read:user",
            ],
            None,
        )
        .ok();
    let redirect = format!("{}/auth/integrations/gh/callback", w.hub.hub_origin());
    assert!(made.stdout.contains(&redirect), "{}", made.stdout);
    assert!(!made.stdout.contains(CLIENT_SECRET) && !made.stderr.contains(CLIENT_SECRET));
    let gl = w.api(
        "POST",
        "/api/v1/integrations",
        &w.admin,
        Some(&format!(
            r#"{{"name":"gl","template":"gitlab","display_name":"GitLab","base_url":"{base}/gl","client_id":"gl-client","client_secret":"{CLIENT_SECRET}","scopes":["read_api"]}}"#
        )),
    );
    assert_eq!(gl.status, 201, "{}", gl.text());
    assert!(!gl.text().contains(CLIENT_SECRET));
    let o2 = w.api(
        "POST",
        "/api/v1/integrations",
        &w.admin,
        Some(&format!(
            r#"{{"name":"o2","template":"oauth2","display_name":"Generic","authorize_url":"{base}/o2/authorize","token_url":"{base}/o2/token","userinfo_url":"{base}/o2/userinfo","revoke_url":"{base}/o2/revoke","client_id":"o2-client","client_secret":"{CLIENT_SECRET}","scopes":["files"]}}"#
        )),
    );
    assert_eq!(o2.status, 201, "{}", o2.text());
}
