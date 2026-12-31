//! The Phoenix project of `common/phoenix.rs` in `same-origin` mode, under a
//! path of the Hub's host (EL6).

use crate::common::Hub;
use crate::phoenix::{SPACE, Site, Tools, counts};
use serde_json::json;
use std::path::Path;

/// [`Site::deployed`] on a Hub in `same-origin` mode, where the space is under
/// a path of the Hub's host. `change` gets the directory of the project
/// before it is deployed.
pub fn under_a_path(tools: &Tools, more: &str, change: impl FnOnce(&Path)) -> Site {
    let hub = Hub::with_content("mode = \"same-origin\"\nallow_insecure_same_origin = true\n");
    let host = hub.hub_host();
    Site::start(tools, more, hub, host, format!("/s/{SPACE}"), change)
}

/// What a generated project changes to work under a path as well: the file,
/// what the generator wrote, and what replaces it. `docs/content-types.md`
/// shows the new lines.
const LINES_FOR_A_PATH: [(&str, &str, &str); 4] = [
    (
        "config/runtime.exs",
        r#"url: [host: host, port: 443, scheme: "https"],"#,
        r#"url: [host: host, port: 443, scheme: "https", path: System.get_env("OPENSEAT_BASE_PATH", "/")],"#,
    ),
    (
        "lib/hello_web/components/layouts/root.html.heex",
        r#"<meta name="csrf-token" content={get_csrf_token()} />"#,
        r#"<meta name="csrf-token" content={get_csrf_token()} />
    <meta name="live-path" content={HelloWeb.Endpoint.path("/live")} />"#,
    ),
    (
        "assets/js/app.js",
        r#"const liveSocket = new LiveSocket("/live", Socket, {"#,
        r#"const livePath = document.querySelector("meta[name='live-path']").getAttribute("content")
const liveSocket = new LiveSocket(livePath, Socket, {"#,
    ),
    (
        "lib/hello_web/components/layouts.ex",
        r#"<a href="/" "#,
        r#"<a href={~p"/"} "#,
    ),
];

/// Writes [`LINES_FOR_A_PATH`] into the project in `dir`.
pub fn change_for_a_path(dir: &Path) {
    let docs = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/content-types.md");
    let docs = std::fs::read_to_string(docs).unwrap();
    for (file, from, to) in LINES_FOR_A_PATH {
        for line in to.lines().filter(|line| !from.contains(line.trim())) {
            assert!(
                docs.contains(line.trim()),
                "the guide does not show `{line}`"
            );
        }
        let path = dir.join(file);
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text.matches(from).count(), 1, "`{from}` in {file}");
        std::fs::write(&path, text.replace(from, to)).unwrap();
    }
}

/// The project under a path of the Hub's host: its files, its links, its
/// cookies and LiveView stay below the path.
pub fn works_under_a_path(site: &Site) {
    counts(site);
    let seen = site.browse("path");
    assert_eq!(
        seen["home"],
        format!("{}{}/", site.space_origin(), site.base)
    );
    assert_eq!(seen["broken_images"], json!([]), "{seen}");
    assert_eq!(seen["outside"], json!([]), "{seen}");
    // Another space of the same host gets no cookie of the application.
    let cookies = seen["cookies"].as_array().unwrap();
    let session = cookies.iter().find(|c| c["name"] == "_hello_key").unwrap();
    let path = session["path"].as_str().unwrap();
    assert!(path.starts_with(&site.base), "{session}");
}
