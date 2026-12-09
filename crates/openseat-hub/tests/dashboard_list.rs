//! The list of spaces (dashboard D1): the front page of the Hub and the
//! API's list under it. The Hub is the real one behind its real listener;
//! the tests speak HTTP to it as a browser and as a client of the API do.

mod common;
#[path = "common/plain_hub.rs"]
mod plain_hub;

use common::Reply;
use openseat_store::model::SpaceRole;
use openseat_types::project::Visibility;
use plain_hub::{PlainHub, T0};
use std::time::{Duration, Instant};

const TESTING_ONLY: &str = openseat_exec::process::TESTING_ONLY_WARNING;

/// The names of the spaces a page of the front page lists, in order.
fn names_on(page: &Reply) -> Vec<String> {
    let text = page.text();
    text.split("<li data-name=\"")
        .skip(1)
        .map(|part| part.split('"').next().unwrap().to_owned())
        .collect()
}

/// The names of a page of the API's list, in order.
fn api_names(answer: &Reply) -> Vec<String> {
    answer.json()["items"]
        .as_array()
        .unwrap_or_else(|| panic!("{}", answer.text()))
        .iter()
        .map(|s| s["name"].as_str().unwrap().to_owned())
        .collect()
}

/// The address behind the "Next page" link of a page, as the browser would
/// request it.
fn next_link(page: &Reply) -> Option<String> {
    let text = page.text();
    let (_, rest) = text.split_once("<p class=\"pager\"><a href=\"")?;
    let (href, _) = rest.split_once('"')?;
    Some(href.replace("&amp;", "&"))
}

/// Every name of the API's list in pages of `limit`, with the number of
/// pages it took.
fn api_walk(hub: &PlainHub, token: &str, sort: &str, limit: usize) -> (Vec<String>, usize) {
    let mut names = Vec::new();
    let mut pages = 0;
    let mut after = String::new();
    loop {
        let path = format!("/api/v1/spaces?limit={limit}&sort={sort}{after}");
        let answer = hub.api("GET", &path, Some(token), None);
        assert_eq!(answer.status, 200, "{path}: {}", answer.text());
        let got = api_names(&answer);
        assert!(got.len() <= limit, "{path}");
        names.extend(got);
        pages += 1;
        match answer.json()["next"].as_str() {
            Some(next) => {
                after = format!("&after={}", openseat_types::api::encode_segment(next));
            }
            None => return (names, pages),
        }
        assert!(pages < 1000, "the list does not end");
    }
}

/// The spaces a user sees, each with the role shown for it.
type Shown<'a> = &'a [(&'a str, Option<&'a str>)];

// ----------------------------------------------------------- the page ----

#[test]
fn the_page_has_no_script_carries_its_policy_and_escapes_what_users_wrote() {
    let hub = PlainHub::start("");
    let alice = hub.person("alice", "publisher");
    let evil = "<script>alert(1)</script>";
    hub.add_space(
        "plain-one",
        "alice",
        Visibility::Private,
        Some(evil),
        "fastapi",
        T0,
    );
    hub.add_space(
        "quote-two",
        "alice",
        Visibility::Private,
        Some("\"><img src=x onerror=alert(1)> & 'q'"),
        "fastapi",
        T0 + 1,
    );
    hub.add_space("no-title", "alice", Visibility::Private, None, "", T0 + 2);

    // Signed out: to the sign-in page, and back to this very list.
    let out = hub.page(None, "/");
    assert_eq!(out.status, 303);
    assert_eq!(out.header("location"), Some("/auth/signin"));
    let out = hub.page(None, "/?q=a%20b&sort=-name");
    assert_eq!(out.status, 303);
    assert_eq!(
        out.header("location"),
        Some("/auth/signin?return=%2F%3Fq%3Da%2520b%26sort%3D-name")
    );
    // A token is no way into a page.
    let bearer = common::http(
        hub.port,
        "GET",
        &hub.host(),
        "/",
        &[("Authorization", &format!("Bearer {}", alice.token))],
        None,
    );
    assert_eq!(bearer.status, 303);

    // Values of the address that come back in the page.
    let nasty = "/?q=%22%3E%3Cscript%3Ealert(1)%3C/script%3E&type=%22%3E%3Cscript%3E\
                 &owner=%3Cscript%3E&sort=name&after=%3Cscript%3E";
    for path in ["/", nasty, "/?sort=-updated", "/?q=zzz-no-match"] {
        let page = hub.page(Some(&alice.cookie), path);
        let text = page.text();
        assert!(
            page.status == 200 || page.status == 400,
            "{path}: {} {text}",
            page.status
        );
        assert_eq!(
            page.header("content-type"),
            Some("text/html; charset=utf-8"),
            "{path}"
        );
        let lower = text.to_lowercase();
        assert!(!lower.contains("<script"), "{path}: {text}");
        assert!(!lower.contains("<img"), "{path}: {text}");
        assert!(!lower.contains("javascript:"), "{path}");
        // No inline style or handler either: the policy forbids them.
        assert!(!lower.contains(" style="), "{path}");
        assert!(!lower.contains(" onclick="), "{path}");
        let policy = page.header("content-security-policy").unwrap();
        // The whole policy: the page's own rules, and the hosts of spaces
        // that a sign-in may return to (`form-action` follows redirects).
        let content_domain = hub.app.config.content.domain.clone().unwrap();
        assert_eq!(
            policy,
            format!(
                "default-src 'none'; style-src 'self'; frame-ancestors 'none'; \
                 form-action 'self' http://*.{content_domain}:{}",
                hub.port
            ),
            "{path}"
        );
        assert!(!policy.contains("script-src"), "{policy}");
        assert!(!policy.contains("unsafe"), "{policy}");
        assert_eq!(page.header("x-content-type-options"), Some("nosniff"));
        assert_eq!(page.header("x-frame-options"), Some("DENY"));
        assert_eq!(page.header("cache-control"), Some("no-store"));
        assert_eq!(page.header("referrer-policy"), Some("same-origin"));
    }

    // What the page lists, escaped; and the old text of the page stays.
    let page = hub.page(Some(&alice.cookie), "/?sort=name");
    assert_eq!(page.status, 200);
    let text = page.text();
    assert!(text.contains("You are signed in as <strong>alice</strong>"));
    assert!(
        text.contains("&lt;script&gt;alert(1)&lt;/script&gt;"),
        "{text}"
    );
    assert!(
        text.contains("&quot;&gt;&lt;img src=x onerror=alert(1)&gt; &amp; &#39;q&#39;"),
        "{text}"
    );
    assert_eq!(names_on(&page), ["no-title", "plain-one", "quote-two"]);
    // The searched text is shown escaped in its own box.
    let page = hub.page(Some(&alice.cookie), nasty);
    assert!(
        page.text()
            .contains("value=\"&quot;&gt;&lt;script&gt;alert(1)")
    );
    // A test installation says so on this page too (DB-15).
    assert!(text.contains(TESTING_ONLY), "{text}");
    assert!(text.contains("This is a test installation"), "{text}");

    // The way it is searched: a plain GET form to the page itself.
    assert!(text.contains("<form class=\"filters\" method=\"get\" action=\"/\">"));
    assert!(text.contains("name=\"q\"") && text.contains("name=\"type\""));
    assert!(text.contains("name=\"owner\"") && text.contains("name=\"sort\""));
}

#[test]
fn each_space_is_a_plain_link_to_its_primary_address_in_the_same_tab() {
    let hub = PlainHub::start("");
    let alice = hub.person("alice", "publisher");
    hub.add_space("sales", "alice", Visibility::Private, None, "fastapi", T0);
    let api = hub.api("GET", "/api/v1/spaces", Some(&alice.token), None);
    let url = api.json()["items"][0]["url"].as_str().unwrap().to_owned();
    assert!(url.starts_with("http"), "{url}");
    let page = hub.page(Some(&alice.cookie), "/");
    let text = page.text();
    // This Hub is reached over plain http, so its plain address is a link.
    let link = format!("<a href=\"{url}\" rel=\"noreferrer noopener\">sales</a>");
    assert!(text.contains(&link), "{text}");
    assert!(!text.contains("target="), "{text}");
    assert!(
        !text.contains("<form method=\"post\" action=\"/s"),
        "{text}"
    );
}

#[test]
fn the_page_filters_by_search_type_and_owner_and_says_when_nothing_matches() {
    let hub = PlainHub::start("");
    hub.person("alice", "publisher");
    hub.person("bob", "publisher");
    let admin = hub.admin_person();
    hub.add_space(
        "sales-board",
        "alice",
        Visibility::AllUsers,
        Some("Quarterly figures"),
        "fastapi",
        T0,
    );
    hub.add_space("sales-app", "bob", Visibility::AllUsers, None, "static", T0);
    hub.add_space(
        "tools",
        "bob",
        Visibility::AllUsers,
        Some("Sales helper"),
        "static",
        T0,
    );
    let get = |path: &str| names_on(&hub.page(Some(&admin.cookie), path));
    assert_eq!(get("/"), ["sales-app", "sales-board", "tools"]);
    // Name or title, whatever the case.
    assert_eq!(get("/?q=SALES"), ["sales-app", "sales-board", "tools"]);
    assert_eq!(get("/?q=quarterly"), ["sales-board"]);
    assert_eq!(get("/?type=static"), ["sales-app", "tools"]);
    assert_eq!(get("/?owner=alice"), ["sales-board"]);
    assert_eq!(get("/?owner=bob&type=static&q=helper"), ["tools"]);
    // What a form sends when its boxes are empty.
    assert_eq!(
        get("/?q=&type=&owner=&sort="),
        ["sales-app", "sales-board", "tools"]
    );
    let page = hub.page(Some(&admin.cookie), "/?owner=nobody-of-that-name");
    assert_eq!(page.status, 200);
    assert!(page.text().contains("No space matches."), "{}", page.text());
    // A sort that is not one of the four is said so, and nothing is shown.
    let page = hub.page(Some(&admin.cookie), "/?sort=newest");
    assert_eq!(page.status, 400);
    assert!(page.text().contains("sort order"), "{}", page.text());
    // The way out of that refusal does not lead to it again: the link
    // keeps the search and leaves the bad sort out.
    let page = hub.page(Some(&admin.cookie), "/?q=sales&sort=newest&after=x");
    assert_eq!(page.status, 400);
    let text = page.text();
    assert!(
        text.contains("<a href=\"/?q=sales\">Start again from the first page</a>"),
        "{text}"
    );
    let again = hub.page(Some(&admin.cookie), "/?q=sales");
    assert_eq!(again.status, 200);
    assert_eq!(names_on(&again), ["sales-app", "sales-board", "tools"]);
    // The last-changed sorts.
    hub.add_space("newest", "bob", Visibility::AllUsers, None, "", T0 + 5000);
    assert_eq!(get("/?sort=-updated")[0], "newest");
    assert_eq!(get("/?sort=updated").last().unwrap(), "newest");
}

// ------------------------------------------- who may open what ----

#[test]
fn a_viewer_sees_only_what_it_may_open_and_not_that_the_rest_exists() {
    let hub = PlainHub::start("");
    let alice = hub.person("alice", "publisher");
    let bob = hub.person("bob", "viewer");
    let carol = hub.person("carol", "publisher");
    let dave = hub.person("dave", "publisher");
    let erin = hub.person("erin", "viewer");
    hub.group("team", &["dave"]);
    let secret = "Secret merger plan";
    let private = hub.add_space(
        "alice-private",
        "alice",
        Visibility::Private,
        Some(secret),
        "fastapi",
        T0,
    );
    let shared = hub.add_space(
        "shared-with-bob",
        "alice",
        Visibility::Private,
        None,
        "fastapi",
        T0 + 1,
    );
    hub.grant_user(shared, "bob", SpaceRole::Collaborator);
    let team = hub.add_space(
        "for-the-team",
        "carol",
        Visibility::Private,
        None,
        "fastapi",
        T0 + 2,
    );
    hub.grant_group(team, "team", SpaceRole::Collaborator);
    hub.add_space(
        "for-all-users",
        "carol",
        Visibility::AllUsers,
        None,
        "static",
        T0 + 3,
    );
    hub.add_space(
        "for-everyone",
        "carol",
        Visibility::Public,
        None,
        "static",
        T0 + 4,
    );
    hub.add_space(
        "carol-private",
        "carol",
        Visibility::Private,
        Some("Carol's notes"),
        "fastapi",
        T0 + 5,
    );
    let _ = private;

    // (who, what the page and the API list, the roles shown)
    let cases: [(&plain_hub::Person, Shown); 5] = [
        (
            &alice,
            &[
                ("alice-private", Some("owner")),
                ("shared-with-bob", Some("owner")),
                ("for-all-users", None),
                ("for-everyone", None),
            ],
        ),
        // A viewer is never more than a viewer, whatever a rule says.
        (
            &bob,
            &[
                ("shared-with-bob", Some("viewer")),
                ("for-all-users", None),
                ("for-everyone", None),
            ],
        ),
        (
            &carol,
            &[
                ("for-the-team", Some("owner")),
                ("for-all-users", Some("owner")),
                ("for-everyone", Some("owner")),
                ("carol-private", Some("owner")),
            ],
        ),
        // Through a group.
        (
            &dave,
            &[
                ("for-the-team", Some("collaborator")),
                ("for-all-users", None),
                ("for-everyone", None),
            ],
        ),
        (&erin, &[("for-all-users", None), ("for-everyone", None)]),
    ];
    for (who, expected) in cases {
        let api = hub.api("GET", "/api/v1/spaces", Some(&who.token), None);
        assert_eq!(api.status, 200, "{}", api.text());
        let rows = api.json()["items"].as_array().unwrap().clone();
        let got: Vec<(String, Option<String>)> = rows
            .iter()
            .map(|r| {
                (
                    r["name"].as_str().unwrap().to_owned(),
                    r.get("my_role").and_then(|v| v.as_str()).map(str::to_owned),
                )
            })
            .collect();
        let mut want: Vec<(String, Option<String>)> = expected
            .iter()
            .map(|(n, r)| ((*n).to_owned(), r.map(str::to_owned)))
            .collect();
        want.sort();
        assert_eq!(got, want, "the API for {}", who.name);

        let page = hub.page(Some(&who.cookie), "/");
        assert_eq!(page.status, 200);
        let mut on_page = names_on(&page);
        on_page.sort();
        let want_names: Vec<String> = want.iter().map(|(n, _)| n.clone()).collect();
        assert_eq!(on_page, want_names, "the page for {}", who.name);
        let text = page.text();
        // What a user may not open is not on the page in any way: not its
        // name, not its title.
        for (name, title) in [
            ("alice-private", secret),
            ("carol-private", "Carol&#39;s notes"),
        ] {
            if !want_names.iter().any(|n| n == name) {
                for hidden in [name, title] {
                    assert!(
                        !text.contains(hidden),
                        "{} sees `{hidden}`: {text}",
                        who.name
                    );
                }
            }
        }
        // `role=collaborator` keeps what the caller may deploy to.
        let deployable = hub.api(
            "GET",
            "/api/v1/spaces?role=collaborator",
            Some(&who.token),
            None,
        );
        let mut deploy_names = api_names(&deployable);
        deploy_names.sort();
        let want_deploy: Vec<String> = want
            .iter()
            .filter(|(_, r)| matches!(r.as_deref(), Some("collaborator" | "owner")))
            .map(|(n, _)| n.clone())
            .collect();
        assert_eq!(deploy_names, want_deploy, "deployable for {}", who.name);
    }
    // The page's role text.
    let page = hub.page(Some(&dave.cookie), "/");
    assert!(page.text().contains("your role: collaborator"));

    // Searching for what is hidden finds nothing, and exact reads say so
    // the same way as for a name that does not exist.
    let hunt = hub.page(Some(&bob.cookie), "/?q=alice-private");
    assert!(hunt.text().contains("No space matches."));
    assert!(names_on(&hunt).is_empty());
    let by_title = hub.api("GET", "/api/v1/spaces?q=merger", Some(&bob.token), None);
    assert!(api_names(&by_title).is_empty());
    let by_name = hub.api(
        "GET",
        "/api/v1/spaces?name=alice-private",
        Some(&bob.token),
        None,
    );
    assert!(api_names(&by_name).is_empty());
    // An owner filter does not reveal either.
    let by_owner = hub.page(Some(&erin.cookie), "/?owner=carol");
    assert_eq!(names_on(&by_owner), ["for-all-users", "for-everyone"]);
    // `owner=me`.
    let mine = hub.page(Some(&alice.cookie), "/?owner=me");
    assert_eq!(names_on(&mine), ["alice-private", "shared-with-bob"]);
    // An administrator is an owner everywhere.
    let admin = hub.admin_person();
    let all = hub.api("GET", "/api/v1/spaces", Some(&admin.token), None);
    assert_eq!(api_names(&all).len(), 6);
    assert!(
        all.json()["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["my_role"] == "owner")
    );
}

/// A token of `who` with these scopes, made through the API.
fn token_with(hub: &PlainHub, who: &plain_hub::Person, scopes: &[&str]) -> String {
    let body = serde_json::json!({"label": "scoped", "scopes": scopes}).to_string();
    let made = hub.api("POST", "/api/v1/tokens", Some(&who.token), Some(&body));
    assert_eq!(made.status, 201, "{scopes:?}: {}", made.text());
    made.json()["value"].as_str().unwrap().to_owned()
}

#[test]
fn a_token_sees_the_list_its_scopes_cover_and_one_limited_to_a_space_is_refused() {
    let hub = PlainHub::start("");
    let alice = hub.person("alice", "publisher");
    hub.add_space("alpha", "alice", Visibility::Private, None, "fastapi", T0);
    hub.add_space(
        "beta",
        "alice",
        Visibility::Private,
        None,
        "fastapi",
        T0 + 1,
    );
    hub.add_space(
        "gamma",
        "alice",
        Visibility::AllUsers,
        None,
        "static",
        T0 + 2,
    );

    // The scopes that cover reading everywhere list what the user may open.
    for scopes in [
        &["read"][..],
        &["deploy"],
        &["run"],
        &["read", "deploy:alpha"],
    ] {
        let token = token_with(&hub, &alice, scopes);
        let answer = hub.api("GET", "/api/v1/spaces", Some(&token), None);
        assert_eq!(answer.status, 200, "{scopes:?}: {}", answer.text());
        assert_eq!(api_names(&answer), ["alpha", "beta", "gamma"], "{scopes:?}");
    }

    // A token limited to one space has no scope that reads the list. It is
    // refused outright, as the code does for a token without `read`; it
    // does not see that one space.
    for scopes in [
        &["deploy:alpha"][..],
        &["run:alpha"],
        &["deploy:alpha", "run:beta"],
    ] {
        let token = token_with(&hub, &alice, scopes);
        let answer = hub.api("GET", "/api/v1/spaces", Some(&token), None);
        assert_eq!(answer.status, 403, "{scopes:?}: {}", answer.text());
        assert_eq!(answer.json()["code"], "auth.forbidden", "{scopes:?}");
        assert!(!answer.text().contains("alpha"), "{}", answer.text());
        // The same with a filter that names the space, and with `role`.
        for path in [
            "/api/v1/spaces?name=alpha",
            "/api/v1/spaces?role=collaborator",
        ] {
            let answer = hub.api("GET", path, Some(&token), None);
            assert_eq!(answer.status, 403, "{scopes:?} {path}: {}", answer.text());
        }
        // Reading that one space itself is still allowed: the limit works
        // on the space it names.
        let one = hub.api("GET", "/api/v1/spaces/alpha", Some(&token), None);
        let wanted = if scopes.contains(&"deploy:alpha") || scopes.contains(&"run:alpha") {
            200
        } else {
            403
        };
        assert_eq!(one.status, wanted, "{scopes:?}: {}", one.text());
    }

    // No token at all, and a token that is not one.
    assert_eq!(hub.api("GET", "/api/v1/spaces", None, None).status, 401);
    assert_eq!(
        hub.api("GET", "/api/v1/spaces", Some("ost_not-a-token"), None)
            .status,
        401
    );
}

// --------------------------------------------- the order and the paging ----

/// 120 spaces whose names, times and insertion order disagree, with
/// several sharing one time.
fn many(hub: &PlainHub) -> Vec<(String, i64)> {
    hub.person("alice", "publisher");
    let mut all = Vec::new();
    for i in 0..120_i64 {
        let name = format!("sp-{:03}", (i * 37) % 120);
        let updated = T0 + ((i * 7) % 25) * 1000;
        hub.add_space(
            &name,
            "alice",
            Visibility::AllUsers,
            None,
            "fastapi",
            updated,
        );
        all.push((name, updated));
    }
    all
}

fn expected_order(all: &[(String, i64)], sort: &str) -> Vec<String> {
    let mut rows: Vec<(i64, String)> = all.iter().map(|(n, t)| (*t, n.clone())).collect();
    match sort {
        "name" | "-name" => rows.sort_by(|a, b| a.1.cmp(&b.1)),
        _ => rows.sort(),
    }
    if sort.starts_with('-') {
        rows.reverse();
    }
    rows.into_iter().map(|(_, n)| n).collect()
}

#[test]
fn each_sort_pages_through_the_whole_list_without_a_gap_or_a_repeat() {
    let hub = PlainHub::start("");
    let all = many(&hub);
    let admin = hub.admin_person();
    for sort in ["name", "-name", "updated", "-updated"] {
        let want = expected_order(&all, sort);
        for limit in [1_usize, 17, 50, 119, 120, 200] {
            let (got, pages) = api_walk(&hub, &admin.token, sort, limit);
            assert_eq!(got, want, "sort {sort}, pages of {limit}");
            assert_eq!(
                pages,
                120_usize.div_ceil(limit.min(120)).max(1),
                "{sort} {limit}"
            );
        }
        // The page of the Hub: fifty to a page, linked from page to page.
        let mut on_pages = Vec::new();
        let mut sizes = Vec::new();
        let mut at = Some(format!("/?sort={sort}"));
        while let Some(path) = at {
            let page = hub.page(Some(&admin.cookie), &path);
            assert_eq!(page.status, 200, "{path}: {}", page.text());
            let names = names_on(&page);
            sizes.push(names.len());
            on_pages.extend(names);
            at = next_link(&page);
        }
        assert_eq!(sizes, [50, 50, 20], "{sort}");
        assert_eq!(on_pages, want, "the page, sort {sort}");
    }
    // No sort is the sort by name.
    let (none, _) = {
        let answer = hub.api("GET", "/api/v1/spaces?limit=200", Some(&admin.token), None);
        (api_names(&answer), 1)
    };
    assert_eq!(none, expected_order(&all, "name"));
}

#[test]
fn a_page_of_a_sort_by_time_goes_on_after_a_space_changed_in_between() {
    let hub = PlainHub::start("");
    let all = many(&hub);
    let admin = hub.admin_person();
    let want = expected_order(&all, "-updated");
    let first = hub.api(
        "GET",
        "/api/v1/spaces?limit=10&sort=-updated",
        Some(&admin.token),
        None,
    );
    assert_eq!(api_names(&first), want[..10]);
    let next = first.json()["next"].as_str().unwrap().to_owned();
    // The last space of the page was just changed: it moves to the front.
    let last = want[9].clone();
    hub.runtime.block_on(async {
        use openseat_store::repo::SpaceRepo;
        let mut space = hub.app.store.space_by_name(&last).await.unwrap().unwrap();
        space.updated_at = T0 + 999_000;
        hub.app.store.update_space(&space).await.unwrap();
    });
    let second = hub.api(
        "GET",
        &format!(
            "/api/v1/spaces?limit=10&sort=-updated&after={}",
            openseat_types::api::encode_segment(&next)
        ),
        Some(&admin.token),
        None,
    );
    assert_eq!(second.status, 200, "{}", second.text());
    assert_eq!(api_names(&second), want[10..20]);
    // A space that was deleted in between does not break a name sort.
    let first = hub.api("GET", "/api/v1/spaces?limit=5", Some(&admin.token), None);
    let names = api_names(&first);
    let next = first.json()["next"].as_str().unwrap().to_owned();
    assert_eq!(&next, names.last().unwrap());
    let gone = hub.api(
        "DELETE",
        &format!("/api/v1/spaces/{next}"),
        Some(&admin.token),
        None,
    );
    assert!(gone.status == 204 || gone.status == 200, "{}", gone.status);
    let second = hub.api(
        "GET",
        &format!("/api/v1/spaces?limit=5&after={next}"),
        Some(&admin.token),
        None,
    );
    assert_eq!(second.status, 200, "{}", second.text());
    assert_eq!(api_names(&second).len(), 5);
}

#[test]
fn a_cursor_that_is_not_one_and_an_unknown_sort_are_refused() {
    let hub = PlainHub::start("");
    many(&hub);
    let admin = hub.admin_person();
    for path in [
        "/api/v1/spaces?sort=-updated&after=nonsense",
        "/api/v1/spaces?sort=updated&after=12x:a",
        // A cursor of one sort is not one of another.
        "/api/v1/spaces?sort=-updated&after=sp-001",
        "/api/v1/spaces?sort=newest",
        "/api/v1/spaces?sort=role",
    ] {
        let answer = hub.api("GET", path, Some(&admin.token), None);
        assert_eq!(answer.status, 400, "{path}: {}", answer.text());
        assert_eq!(answer.json()["code"], "request.invalid", "{path}");
    }
    let page = hub.page(Some(&admin.cookie), "/?sort=-updated&after=nonsense");
    assert_eq!(page.status, 400);
    assert!(page.text().contains("start again"), "{}", page.text());
    assert!(page.text().contains("Start again from the first page"));
}

// ------------------------------------------------------------- timing ----

fn median(mut times: Vec<Duration>) -> Duration {
    times.sort();
    times[times.len() / 2]
}

fn timed(runs: usize, mut work: impl FnMut()) -> Duration {
    median(
        (0..runs)
            .map(|_| {
                let start = Instant::now();
                work();
                start.elapsed()
            })
            .collect(),
    )
}

/// The measure behind `docs/performance.md`: a Hub with 4,000 spaces and
/// a caller who may open 3,000 of them, 1,400 of them by a rule of its own
/// or of its group.
#[test]
fn a_list_of_4000_spaces_answers_in_well_under_a_second() {
    let hub = PlainHub::start("");
    hub.person("bob", "publisher");
    let carol = hub.person("carol", "publisher");
    hub.group("team", &["carol"]);
    let mut n = 0_i64;
    let mut make = |count: usize, visibility: Visibility, owner: &str| -> Vec<_> {
        (0..count)
            .map(|_| {
                n += 1;
                hub.add_space(
                    &format!("space-{n:04}"),
                    owner,
                    visibility,
                    Some(&format!("A title for space {n}")),
                    "fastapi",
                    T0 + (n * 37) % 100_000,
                )
            })
            .collect()
    };
    let owned = make(400, Visibility::Private, "carol");
    let by_group = make(600, Visibility::Private, "bob");
    let by_user = make(200, Visibility::Private, "bob");
    make(1000, Visibility::AllUsers, "bob");
    make(800, Visibility::Public, "bob");
    make(1000, Visibility::Private, "bob");
    assert_eq!(n, 4000);
    let _ = owned;
    for id in by_group {
        hub.grant_group(id, "team", SpaceRole::Collaborator);
    }
    for id in by_user {
        hub.grant_user(id, "carol", SpaceRole::Viewer);
    }
    let me = &carol;
    let me_cookie = hub.cookie_of("carol");

    // What she may open: 400 + 600 + 200 + 1000 + 800.
    let (all, pages) = api_walk(&hub, &me.token, "name", 200);
    assert_eq!(all.len(), 3000);
    assert_eq!(pages, 15);
    let (all, _) = api_walk(&hub, &me.token, "-updated", 200);
    assert_eq!(all.len(), 3000);

    let first_page = timed(7, || {
        let answer = hub.api("GET", "/api/v1/spaces?limit=50", Some(&me.token), None);
        assert_eq!(answer.status, 200);
        assert_eq!(api_names(&answer).len(), 50);
    });
    let by_time = timed(7, || {
        let answer = hub.api(
            "GET",
            "/api/v1/spaces?limit=50&sort=-updated",
            Some(&me.token),
            None,
        );
        assert_eq!(api_names(&answer).len(), 50);
    });
    let front_page = timed(7, || {
        let page = hub.page(Some(&me_cookie), "/");
        assert_eq!(page.status, 200);
        assert_eq!(names_on(&page).len(), 50);
    });
    let admin = hub.admin_person();
    let admin_page = timed(7, || {
        let answer = hub.api("GET", "/api/v1/spaces?limit=50", Some(&admin.token), None);
        assert_eq!(api_names(&answer).len(), 50);
    });
    let walk = timed(3, || {
        let (all, _) = api_walk(&hub, &me.token, "name", 200);
        assert_eq!(all.len(), 3000);
    });
    eprintln!(
        "TIMING 4000 spaces, 3000 open to the caller, median of the runs:\n  \
         GET /api/v1/spaces?limit=50              {first_page:?}\n  \
         GET /api/v1/spaces?limit=50&sort=-updated {by_time:?}\n  \
         GET / (the front page)                   {front_page:?}\n  \
         the same list as an administrator        {admin_page:?}\n  \
         all 15 pages of 200, one after the other {walk:?}"
    );
    // A bound for a slow machine, far above what is measured: the list
    // used to take one query to the database for each space.
    for (what, took) in [
        ("first page", first_page),
        ("by time", by_time),
        ("front page", front_page),
        ("admin", admin_page),
    ] {
        assert!(took < Duration::from_secs(3), "{what} took {took:?}");
    }
}
