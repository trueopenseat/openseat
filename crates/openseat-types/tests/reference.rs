//! The reference pages written from the code: the HTTP routes, the error
//! codes and the permissions. Each is a committed file in `docs/reference/`,
//! and a test fails when the file is not what the code gives. To refresh the
//! files: `OPENSEAT_UPDATE_DOCS=1 cargo test -p openseat-types --test reference`.

use openseat_types::ErrorCode;
use openseat_types::api::{API_PREFIX, Method, ROUTES};
use openseat_types::permissions::{CATALOGUE, Class, Kind, LegacyWord};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

const REFRESH: &str = "-p openseat-types --test reference";

fn docs(file: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../docs")
        .join(file)
}

/// Compares the committed page with the one the code gives; with
/// `OPENSEAT_UPDATE_DOCS` set, writes it instead.
fn check_page(path: &Path, actual: &str) {
    if std::env::var("OPENSEAT_UPDATE_DOCS").as_deref() == Ok("1") {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, actual).unwrap();
        return;
    }
    let committed = std::fs::read_to_string(path)
        .unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()))
        .replace("\r\n", "\n");
    assert!(
        committed == actual,
        "{} is not what the code gives. Run OPENSEAT_UPDATE_DOCS=1 cargo test {REFRESH} and commit \
         the file. The page should be:\n\n{actual}",
        path.display()
    );
}

/// The top of a generated page.
fn head(title: &str, item: &str, file: &str, test: &str) -> String {
    format!(
        "# {title}\n\n\
         This page is generated from `{item}` in `{file}` by the test `{test}` in \
         `crates/openseat-types/tests/reference.rs`. Do not edit it. To refresh it, run \
         `OPENSEAT_UPDATE_DOCS=1 cargo test {REFRESH}` and commit the file.\n"
    )
}

/// A table cell: a bar would end it.
fn cell(text: &str) -> String {
    text.replace('|', "\\|")
}

fn routes_page() -> String {
    let mut out = head(
        "HTTP routes",
        "ROUTES",
        "crates/openseat-types/src/api/mod.rs",
        "the_http_routes_page_is_current",
    );
    let mut groups: Vec<(&str, Vec<&openseat_types::api::Route>)> = Vec::new();
    for route in ROUTES {
        let rest = route.path.strip_prefix(API_PREFIX).unwrap_or(route.path);
        let first = rest.trim_start_matches('/').split('/').next().unwrap_or("");
        match groups.iter_mut().find(|(g, _)| *g == first) {
            Some((_, list)) => list.push(route),
            None => groups.push((first, vec![route])),
        }
    }
    let _ = write!(
        out,
        "\nEvery path begins with `{API_PREFIX}`. A route that needs `If-Match` takes the expected \
         revision of the resource in that header.\n"
    );
    for (group, list) in groups {
        let _ = write!(
            out,
            "\n## {group}\n\n| Method | Path | If-Match |\n| --- | --- | --- |\n"
        );
        for r in list {
            let _ = writeln!(
                out,
                "| {} | `{}` | {} |",
                method(r.method),
                cell(r.path),
                if r.if_match { "yes" } else { "" }
            );
        }
    }
    out.push_str(
        "\nThe request and response types of these routes are in \
         [the source](../../crates/openseat-types/src/api/). On the documentation \
         website they are also in the Rust API page, made by rustdoc.\n",
    );
    out
}

fn method(m: Method) -> &'static str {
    m.as_str()
}

fn error_codes_page() -> String {
    let mut out = head(
        "Error codes",
        "ErrorCode::ALL",
        "crates/openseat-types/src/error.rs",
        "the_error_codes_page_is_current",
    );
    let mut areas: Vec<(&str, Vec<ErrorCode>)> = Vec::new();
    for code in ErrorCode::ALL {
        let area = code.as_str().split('.').next().unwrap_or("");
        match areas.iter_mut().find(|(a, _)| *a == area) {
            Some((_, list)) => list.push(*code),
            None => areas.push((area, vec![*code])),
        }
    }
    out.push_str(
        "\nEach code has an entry in [Troubleshooting](../troubleshooting.md) that says what it \
         means and what to do. The fault says who has to act.\n",
    );
    for (area, list) in areas {
        let _ = write!(
            out,
            "\n## {area}\n\n| Code | HTTP | Fault |\n| --- | --- | --- |\n"
        );
        for code in list {
            let status = code
                .http_status()
                .map_or_else(|| "none".to_owned(), |s| s.to_string());
            let fault = serde_json::to_value(code.fault()).unwrap();
            let _ = writeln!(
                out,
                "| [`{code}`](../troubleshooting.md#{}) | {status} | {} |",
                anchor(code.as_str()),
                fault.as_str().unwrap()
            );
        }
    }
    out
}

/// GitHub's id of the heading ``### `<code>` ``: the code with each `.` taken out.
fn anchor(code: &str) -> String {
    code.replace('.', "")
}

fn permissions_page() -> String {
    let mut out = head(
        "Permissions",
        "CATALOGUE",
        "crates/openseat-types/src/permissions.rs",
        "the_permissions_page_is_current",
    );
    out.push_str(
        "\nA role is a set of these permissions. The token words are the scopes of today's tokens: \
         a token with one of the words holds the permission. `deploy:<space>` and `run:<space>` \
         are the words limited to one space.\n",
    );
    for kind in [Kind::Space, Kind::Server, Kind::Account, Kind::Galaxy] {
        // Exhaustive: a new kind is a compile error here, not a missing section.
        let title = match kind {
            Kind::Space => "space",
            Kind::Server => "server",
            Kind::Account => "account",
            Kind::Galaxy => "galaxy",
        };
        let _ = write!(
            out,
            "\n## {title}\n\n| Permission | Class | What it allows | Given by the token words | Split from | Reserved |\n\
             | --- | --- | --- | --- | --- | --- |\n"
        );
        for e in CATALOGUE.iter().filter(|e| e.kind == kind) {
            let class = match e.class {
                Class::Read => "read",
                Class::Change => "change",
            };
            let words: Vec<&str> = e.legacy.iter().map(|w| word(*w)).collect();
            let _ = writeln!(
                out,
                "| `{}` | {class} | {} | {} | {} | {} |",
                e.name,
                cell(e.description),
                words
                    .iter()
                    .map(|w| format!("`{w}`"))
                    .collect::<Vec<_>>()
                    .join(", "),
                e.parent
                    .map_or_else(String::new, |p| format!("`{}`", p.name())),
                if e.reserved { "yes" } else { "" }
            );
        }
    }
    out
}

fn word(w: LegacyWord) -> &'static str {
    match w {
        LegacyWord::Read => "read",
        LegacyWord::Deploy => "deploy",
        LegacyWord::DeployIn => "deploy:<space>",
        LegacyWord::Run => "run",
        LegacyWord::RunIn => "run:<space>",
    }
}

#[test]
fn the_http_routes_page_is_current() {
    check_page(&docs("reference/http-routes.md"), &routes_page());
}

#[test]
fn the_error_codes_page_is_current() {
    check_page(&docs("reference/error-codes.md"), &error_codes_page());
}

#[test]
fn the_permissions_page_is_current() {
    check_page(&docs("reference/permissions.md"), &permissions_page());
}

#[test]
fn every_error_code_links_to_its_troubleshooting_entry() {
    let page = error_codes_page();
    let guide = std::fs::read_to_string(docs("troubleshooting.md")).unwrap();
    for code in ErrorCode::ALL {
        let text = code.as_str();
        assert!(
            text.chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_')),
            "{text}: the anchor rule of this page assumes lowercase letters, digits, `.` and `_`"
        );
        let link = format!("](../troubleshooting.md#{})", anchor(text));
        assert!(page.contains(&link), "the page has no link {link}");
        assert!(
            guide.lines().any(|l| l == format!("### `{text}`")),
            "docs/troubleshooting.md has no heading ### `{text}`"
        );
    }
}

#[test]
fn every_route_is_on_the_routes_page_once() {
    let page = routes_page();
    let rows = page
        .lines()
        .filter(|l| l.starts_with("| ") && l.contains(" | `/api/"))
        .count();
    assert_eq!(rows, ROUTES.len());
    for r in ROUTES {
        let row = format!("| {} | `{}` |", r.method.as_str(), r.path);
        assert_eq!(page.matches(&row).count(), 1, "{row}");
    }
}

#[test]
fn every_permission_is_on_the_permissions_page_once() {
    let page = permissions_page();
    let rows = page.lines().filter(|l| l.starts_with("| `")).count();
    assert_eq!(rows, CATALOGUE.len());
    for e in CATALOGUE.iter() {
        let row = format!("| `{}` |", e.name);
        assert_eq!(page.matches(&row).count(), 1, "{row}");
    }
}
