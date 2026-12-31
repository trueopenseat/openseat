//! The Phoenix project of `common/phoenix.rs` from Git: deployed from its
//! source, and then by the Hub itself when the branch moves. GitHub is a
//! stand-in of the test's; the packages come from the internet.
//!
//! This Hub serves plain HTTP behind a proxy that ends TLS, which the test
//! plays: it says `X-Forwarded-Proto: https`, as such a proxy must for a
//! Phoenix project.

use crate::common::{CONTENT_DOMAIN, Reply};
use crate::phoenix::{SPACE, Tools, with_version};
use crate::standin::{sha, tarball};
use crate::world::{ALICE_PASSWORD, World, create_integrations, start_with};
use std::path::Path;
use std::time::Duration;

const REPOSITORY: &str = "acme/web";
const PATH: &str = "apps/hello";

fn files_below(dir: &Path, name: &str, into: &mut Vec<(String, Vec<u8>)>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let name = format!("{name}/{}", entry.file_name().to_string_lossy());
        if entry.file_type().unwrap().is_dir() {
            files_below(&entry.path(), &name, into);
        } else {
            into.push((name, std::fs::read(entry.path()).unwrap()));
        }
    }
}

/// The archive of a commit whose project has this version.
fn archive(commit: &str, version: &str) -> Vec<u8> {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/elixir-phoenix");
    let mut files = vec![(
        format!("{PATH}/openseat.toml"),
        format!("schema_version = 1\n\n[space]\nname = \"{SPACE}\"\ntype = \"elixir\"\n")
            .into_bytes(),
    )];
    files_below(&fixture, PATH, &mut files);
    for (name, content) in &mut files {
        if name.ends_with("/mix.exs") {
            let text = String::from_utf8(std::mem::take(content)).unwrap();
            *content = with_version(&text, version).into_bytes();
        }
    }
    let files: Vec<(&str, &[u8])> = files
        .iter()
        .map(|(name, content)| (name.as_str(), content.as_slice()))
        .collect();
    tarball(&format!("acme-web-{commit}"), &files)
}

fn push(w: &World, commit: &str, version: &str) {
    let archive = archive(commit, version);
    w.si.with(|s| {
        s.archives.insert(commit.to_owned(), archive);
        s.branches
            .insert((REPOSITORY.into(), "main".into()), commit.to_owned());
    });
}

fn counter(w: &World, forwarded: &[(&str, &str)]) -> Reply {
    let bearer = format!("Bearer {}", w.hub.token("alice"));
    let mut headers = vec![("Authorization", bearer.as_str())];
    headers.extend_from_slice(forwarded);
    w.hub.space(SPACE, "GET", "/counter", &headers)
}

const HTTPS: [(&str, &str); 1] = [("X-Forwarded-Proto", "https")];

pub fn deploys_and_follows(tools: &Tools) {
    let w = start_with(|config| {
        let config = config.replacen(
            "[server]\n",
            "[server]\ntrusted_proxies = [\"127.0.0.1\"]\n",
            1,
        );
        format!(
            "{}\n[sources]\nfollow = true\npoll_interval = \"1m\"\n",
            tools.configure(&config)
        )
    });
    create_integrations(&w);
    let alice = w.hub.token("alice");
    let created = w.api(
        "POST",
        "/api/v1/spaces",
        &alice,
        Some(&format!(r#"{{"name":"{SPACE}","type":"elixir"}}"#)),
    );
    assert_eq!(created.status, 201, "{}", created.text());
    let mut jar = w.hub.browser_sign_in("alice", ALICE_PASSWORD);
    w.connect(&mut jar, "gh");
    let confirmed = w.page("POST", "/auth/integrations/gh/confirm", &jar, None);
    assert_eq!(confirmed.status, 303, "{}", confirmed.text());

    let first = sha("the first commit");
    push(&w, &first, "0.1.0");
    let set = [
        "source",
        "set",
        "--space",
        SPACE,
        "--integration",
        "gh",
        "--repository",
        REPOSITORY,
        "--ref",
        "main",
        "--path",
        PATH,
        "--follow",
    ];
    w.cli("alice", &set, None).ok();
    let deploy = [
        "deploy",
        "--from-source",
        "--space",
        SPACE,
        "--accept-source",
    ];
    // Following may have begun with this commit already: then this waits for
    // that deployment and finds nothing to do, or deploys it again.
    let deployed = w.cli("alice", &deploy, None).ok();
    eprintln!("{}", deployed.all());
    let page = counter(&w, &HTTPS);
    assert_eq!(page.status, 200, "{}", page.text());
    assert!(page.text().contains("0.1.0"), "{}", page.text());
    // Without the proxy's word Phoenix sends the visitor to `https`, at the
    // address that the Hub told it.
    let plain = counter(&w, &[]);
    assert_eq!(plain.status, 301, "{}", plain.text());
    let to = plain.header("location").unwrap();
    assert!(
        to.starts_with(&format!("https://{SPACE}.{CONTENT_DOMAIN}")),
        "{to}"
    );

    let second = sha("the second commit");
    push(&w, &second, "0.2.0");
    w.hub
        .wait_for("the followed commit", Duration::from_secs(1200), || {
            counter(&w, &HTTPS).text().contains("0.2.0").then_some(())
        });
    let versions = w.api(
        "GET",
        &format!("/api/v1/spaces/{SPACE}/versions"),
        &alice,
        None,
    );
    assert!(versions.text().contains(&second), "{}", versions.text());
}
