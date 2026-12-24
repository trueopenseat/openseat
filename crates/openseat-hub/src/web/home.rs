//! The front page (D1): the spaces the signed-in user may open.
//!
//! The page is made by the Hub and has no script. Search, filters, sort
//! and paging are all in the address, so a result can be linked, and the
//! form that sets them is a plain `GET` form. The list is the one the API
//! gives at `GET /api/v1/spaces`, asked for the session's user.

use super::account::signed_in;
use super::signin::dashboard_link;
use super::{Note, SIGNIN_PATH, SIGNOUT_PATH, escape, page, redirect, status_of};
use crate::api::Ctx;
use crate::api::spaces::list_for;
use crate::state::App;
use axum::extract::{Query, RawQuery, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use openseat_types::api::encode_segment;
use openseat_types::api::spaces::{SpaceListQuery, SpaceSort, SpaceState, SpaceSummary};
use openseat_types::api::{SpaceRole, Timestamp};
use serde::Deserialize;
use std::sync::Arc;

/// How many spaces one page of the list shows.
pub const PAGE_SIZE: u32 = 50;

/// What the address of the front page may hold. A form sends every field,
/// the empty ones too, and an empty field means no filter.
#[derive(Debug, Default, Deserialize)]
pub struct HomeQuery {
    #[serde(default)]
    q: String,
    #[serde(default, rename = "type")]
    content_type: String,
    #[serde(default)]
    owner: String,
    #[serde(default)]
    sort: String,
    #[serde(default)]
    after: String,
}

impl HomeQuery {
    /// The query of the list this address asks for, or why it cannot be.
    fn list_query(&self) -> Result<SpaceListQuery, String> {
        let some = |text: &str| {
            let text = text.trim();
            (!text.is_empty()).then(|| text.to_owned())
        };
        let sort = match self.sort.as_str() {
            "" => None,
            text => Some(
                text.parse::<SpaceSort>()
                    .map_err(|()| "The sort order is not one of the four this page knows.")?,
            ),
        };
        Ok(SpaceListQuery {
            limit: Some(PAGE_SIZE),
            after: some(&self.after),
            content_type: some(&self.content_type),
            owner: some(&self.owner),
            q: some(&self.q),
            sort,
            ..SpaceListQuery::default()
        })
    }

    /// The address of this page of the list, with `after` as given.
    fn address(&self, after: Option<&str>) -> String {
        self.address_with_sort(after, &self.sort)
    }

    /// The address of the first page of this list. A `sort` that is not
    /// one of the four is left out: the address must not lead to the same
    /// refusal.
    fn restart_address(&self) -> String {
        let sort = if self.sort.parse::<SpaceSort>().is_ok() {
            self.sort.as_str()
        } else {
            ""
        };
        self.address_with_sort(None, sort)
    }

    fn address_with_sort(&self, after: Option<&str>, sort: &str) -> String {
        let mut address = String::from("/");
        let mut add = |name: &str, value: &str| {
            let value = value.trim();
            if !value.is_empty() {
                address.push(if address.len() == 1 { '?' } else { '&' });
                address.push_str(name);
                address.push('=');
                address.push_str(&encode_segment(value));
            }
        };
        add("q", &self.q);
        add("type", &self.content_type);
        add("owner", &self.owner);
        add("sort", sort);
        add("after", after.unwrap_or(""));
        address
    }
}

pub async fn show(
    State(app): State<Arc<App>>,
    ctx: Ctx,
    headers: HeaderMap,
    RawQuery(raw): RawQuery,
    Query(query): Query<HomeQuery>,
) -> Response {
    let Some(principal) = signed_in(&app, &ctx, &headers).await else {
        // Back to this very list after signing in.
        let to = match raw.as_deref().filter(|raw| !raw.is_empty()) {
            Some(raw) => format!(
                "{SIGNIN_PATH}?return={}",
                encode_segment(&format!("/?{raw}"))
            ),
            None => SIGNIN_PATH.to_owned(),
        };
        return redirect(StatusCode::SEE_OTHER, &to);
    };
    let mut body = format!(
        "<div class=\"spaces-page\"><p>You are signed in as <strong>{}</strong>.</p>\
         <form method=\"post\" action=\"{SIGNOUT_PATH}\">\
         <button type=\"submit\">Sign out</button></form>",
        escape(&principal.user.name)
    );
    body.push_str(&dashboard_link(&app, &principal));
    let (status, note, list) = match query.list_query() {
        Err(message) => (StatusCode::BAD_REQUEST, Some(message), None),
        Ok(asked) => match list_for(&app, &principal, &asked).await {
            Ok(list) => (StatusCode::OK, None, Some(list)),
            Err(error) => (status_of(error.0.code), Some(error.0.message), None),
        },
    };
    body.push_str(&filter_form(&app, &query));
    if let Some(list) = list {
        body.push_str(&spaces(&app, &query, &list.items));
        if let Some(next) = &list.next {
            body.push_str(&format!(
                "<p class=\"pager\"><a href=\"{}\">Next page</a></p>",
                escape(&query.address(Some(next)))
            ));
        }
    } else {
        body.push_str(&format!(
            "<p><a href=\"{}\">Start again from the first page</a></p>",
            escape(&query.restart_address())
        ));
    }
    body.push_str("</div>");
    let note = note.as_deref().map_or(Note::None, Note::Error);
    page(&app, &ctx, status, "Spaces", note, &body)
}

fn option(value: &str, text: &str, chosen: bool) -> String {
    format!(
        "<option value=\"{}\"{}>{}</option>",
        escape(value),
        if chosen { " selected" } else { "" },
        escape(text)
    )
}

/// The form that sets search, filters and sort. A plain `GET` form: its
/// fields become the address.
fn filter_form(app: &App, query: &HomeQuery) -> String {
    let mut types: Vec<String> = app.registry.list().into_iter().map(|t| t.name).collect();
    // A type that is asked for stays in the list, whether this Hub has it
    // now or not.
    let asked = query.content_type.trim();
    if !asked.is_empty() && !types.iter().any(|t| t == asked) {
        types.push(asked.to_owned());
    }
    let mut type_options = option("", "Any type", asked.is_empty());
    for name in &types {
        type_options.push_str(&option(name, name, name == asked));
    }
    let sort = query.sort.parse::<SpaceSort>().unwrap_or_default();
    let mut sort_options = String::new();
    for (value, text) in [
        (SpaceSort::Name, "Name, A to Z"),
        (SpaceSort::NameDesc, "Name, Z to A"),
        (SpaceSort::UpdatedDesc, "Changed last, newest first"),
        (SpaceSort::Updated, "Changed last, oldest first"),
    ] {
        sort_options.push_str(&option(value.as_str(), text, value == sort));
    }
    format!(
        "<form class=\"filters\" method=\"get\" action=\"/\">\
         <label for=\"q\">Search by name or title</label>\
         <input id=\"q\" name=\"q\" type=\"search\" value=\"{}\" maxlength=\"200\">\
         <label for=\"type\">Type</label>\
         <select id=\"type\" name=\"type\">{type_options}</select>\
         <label for=\"owner\">Owner (a user name, or <code>me</code>)</label>\
         <input id=\"owner\" name=\"owner\" value=\"{}\" maxlength=\"100\">\
         <label for=\"sort\">Sort</label>\
         <select id=\"sort\" name=\"sort\">{sort_options}</select>\
         <button type=\"submit\">Show spaces</button></form>",
        escape(query.q.trim()),
        escape(query.owner.trim())
    )
}

/// The spaces of one page, as a list.
fn spaces(app: &App, query: &HomeQuery, items: &[SpaceSummary]) -> String {
    if items.is_empty() {
        let filtered = !(query.q.trim().is_empty()
            && query.content_type.trim().is_empty()
            && query.owner.trim().is_empty()
            && query.after.is_empty());
        return if filtered {
            "<p>No space matches. <a href=\"/\">Show all your spaces</a>.</p>".to_owned()
        } else {
            "<p>You may not open any space yet.</p>".to_owned()
        };
    }
    let mut out = String::from("<ul class=\"spaces\">");
    for space in items {
        out.push_str(&row(app, space));
    }
    out.push_str("</ul>");
    out
}

/// A space's link: its primary address, which the Hub made. It is a link
/// only when it is an `https` address, or an `http` one on a Hub that is
/// itself reached over plain `http` (a test installation). It opens in
/// the same tab and tells the space nothing of this page.
fn link_target<'a>(app: &App, url: &'a str) -> Option<&'a str> {
    linkable(url, app.hub_origin.starts_with("http://"))
}

fn linkable(url: &str, plain_hub: bool) -> Option<&str> {
    let scheme_ok = url.starts_with("https://") || (plain_hub && url.starts_with("http://"));
    let clean = !url.chars().any(|c| c.is_control() || c.is_whitespace());
    (scheme_ok && clean).then_some(url)
}

fn row(app: &App, space: &SpaceSummary) -> String {
    let shown = space.title.as_deref().filter(|t| !t.is_empty());
    let heading = escape(shown.unwrap_or(space.name.as_str()));
    let heading = match link_target(app, &space.url) {
        Some(url) => format!(
            "<a href=\"{}\" rel=\"noreferrer noopener\">{heading}</a>",
            escape(url)
        ),
        None => heading,
    };
    let mut facts = Vec::new();
    if shown.is_some() {
        facts.push(format!("<code>{}</code>", escape(space.name.as_str())));
    }
    facts.push(if space.content_type.is_empty() {
        "no type yet".to_owned()
    } else {
        escape(&space.content_type)
    });
    facts.push(format!("owner {}", escape(&space.owner)));
    facts.push(state_text(space.state).to_owned());
    if let Some(role) = space.my_role {
        facts.push(format!("your role: {}", role_text(role)));
    }
    facts.push(format!("changed {}", time(space.updated_at)));
    format!(
        "<li data-name=\"{}\"><h2>{heading}</h2><p class=\"meta\">{}</p></li>",
        escape(space.name.as_str()),
        facts.join(" · ")
    )
}

fn state_text(state: SpaceState) -> &'static str {
    match state {
        SpaceState::NotDeployed => "not deployed",
        SpaceState::Idle => "idle, starts when opened",
        SpaceState::Starting => "starting",
        SpaceState::Serving => "running",
        SpaceState::AtCapacity => "running, at capacity",
        SpaceState::CrashLoop => "failing, keeps stopping",
        SpaceState::PlatformChanged => "needs a new deployment",
        SpaceState::NoOutput => "no output yet",
        SpaceState::Ready => "ready",
        SpaceState::Running => "running a job",
    }
}

fn role_text(role: SpaceRole) -> &'static str {
    match role {
        SpaceRole::Viewer => "viewer",
        SpaceRole::Collaborator => "collaborator",
        SpaceRole::Owner => "owner",
        SpaceRole::Unknown => "unknown",
    }
}

/// `2026-12-01 10:30 UTC`, with the full time in the element.
fn time(at: Timestamp) -> String {
    let full = at.to_string();
    let short = full.get(..16).unwrap_or(&full).replace('T', " ");
    format!("<time datetime=\"{}\">{short} UTC</time>", escape(&full))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_https_address_is_a_link_and_http_only_on_a_plain_hub() {
        let secure = "https://sales.apps.example/";
        assert_eq!(linkable(secure, false), Some(secure));
        assert_eq!(linkable(secure, true), Some(secure));
        let plain = "http://sales.apps.test:8080/";
        assert_eq!(linkable(plain, false), None);
        assert_eq!(linkable(plain, true), Some(plain));
        for bad in [
            "javascript:alert(1)",
            "data:text/html,x",
            "//evil.example/",
            "/s/sales/",
            "https://a b/",
            "https://a.example/\n",
            "ftp://a.example/",
            "",
        ] {
            assert_eq!(linkable(bad, true), None, "{bad:?}");
            assert_eq!(linkable(bad, false), None, "{bad:?}");
        }
    }

    #[test]
    fn the_address_of_a_page_keeps_what_was_asked_and_drops_what_is_empty() {
        let query = HomeQuery {
            q: " sales & more ".into(),
            content_type: String::new(),
            owner: "me".into(),
            sort: "-updated".into(),
            after: String::new(),
        };
        assert_eq!(
            query.address(Some("1700:a b")),
            "/?q=sales%20%26%20more&owner=me&sort=-updated&after=1700%3Aa%20b"
        );
        assert_eq!(HomeQuery::default().address(None), "/");
    }

    #[test]
    fn the_address_to_start_again_drops_a_sort_that_is_not_one_and_keeps_the_rest() {
        let bad = HomeQuery {
            q: "sales".into(),
            owner: "me".into(),
            sort: "newest".into(),
            after: "x".into(),
            ..HomeQuery::default()
        };
        assert_eq!(bad.restart_address(), "/?q=sales&owner=me");
        let good = HomeQuery {
            sort: "-updated".into(),
            after: "x".into(),
            ..HomeQuery::default()
        };
        assert_eq!(good.restart_address(), "/?sort=-updated");
        assert_eq!(HomeQuery::default().restart_address(), "/");
    }

    #[test]
    fn an_empty_field_of_the_form_means_no_filter_and_a_bad_sort_is_refused() {
        let asked = HomeQuery {
            sort: String::new(),
            ..HomeQuery::default()
        }
        .list_query()
        .unwrap();
        assert_eq!(asked.sort, None);
        assert_eq!(asked.limit, Some(PAGE_SIZE));
        assert_eq!(asked.q, None);
        let bad = HomeQuery {
            sort: "newest".into(),
            ..HomeQuery::default()
        };
        assert!(bad.list_query().is_err());
    }
}
