//! Galaxies over the API (GX1; design `galaxies.md`, part A §7): who may do
//! what on the nine routes, what a dashboard's token may, the revisions, the
//! events of one galaxy, and what an account leaves behind.

#[path = "common/galaxy_world.rs"]
mod galaxy_world;

use axum::http::StatusCode;
use galaxy_world::{ANALYTICS, Hub, MINUTE, world};
use openseat_store::model::Principal as Member;
use openseat_store::repo::{EventRepo, GalaxyRepo, UserRepo};
use serde_json::{Value, json};

/// The nine requests, each of which a caller who may make it is refused only
/// after the check: the changes at a revision that nothing has, the new
/// galaxy under a name that is taken.
fn nine() -> [(&'static str, &'static str, Option<i64>, Option<Value>); 9] {
    [
        ("GET", "/api/v1/galaxies", None, None),
        (
            "POST",
            "/api/v1/galaxies",
            None,
            Some(json!({"name": "finance"})),
        ),
        ("GET", ANALYTICS, None, None),
        ("PATCH", ANALYTICS, Some(999), Some(json!({"title": "x"}))),
        ("DELETE", ANALYTICS, Some(999), None),
        ("GET", "/api/v1/galaxies/analytics/members", None, None),
        (
            "PUT",
            "/api/v1/galaxies/analytics/members/user/pub-plain",
            Some(999),
            Some(json!({"role": "member"})),
        ),
        (
            "DELETE",
            "/api/v1/galaxies/analytics/members/user/gmem",
            Some(999),
            None,
        ),
        ("GET", "/api/v1/galaxies/analytics/events", None, None),
    ]
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_route_of_a_galaxy_by_every_account() {
    let hub = world().await;
    let table: [(&str, [u16; 9]); 8] = [
        ("adm", [200, 409, 200, 409, 409, 200, 409, 409, 200]),
        ("mgr", [200, 403, 404, 404, 404, 404, 404, 404, 404]),
        ("gown", [200, 403, 200, 409, 409, 200, 409, 409, 200]),
        ("gadm", [200, 403, 200, 409, 403, 200, 409, 409, 200]),
        ("gpub", [200, 403, 200, 403, 403, 200, 403, 403, 403]),
        ("gmem", [200, 403, 200, 403, 403, 200, 403, 403, 403]),
        ("pub-plain", [200, 403, 404, 404, 404, 404, 404, 404, 404]),
        ("vwr", [200, 403, 200, 403, 403, 200, 403, 403, 403]),
    ];
    for (who, want) in table {
        for ((method, path, revision, body), want) in nine().into_iter().zip(want) {
            let token = hub.token(who);
            let answer = hub.send(token, method, path, revision, body.clone()).await;
            let said = String::from_utf8_lossy(&answer.body).into_owned();
            assert_eq!(answer.status, want, "{who}: {method} {path}: {said}");
            let code = match (want, method) {
                (200, _) => None,
                (403, _) => Some("auth.forbidden"),
                (404, _) => Some("galaxy.not_found"),
                (_, "POST") => Some("conflict.name_taken"),
                _ => Some("conflict.revision"),
            };
            assert_eq!(answer.code.as_deref(), code, "{who}: {method} {path}");
            // Who may not open the galaxy is told what is told of a name
            // that no galaxy has, and of one that none could have.
            if want == 404 {
                for other in ["nosuch", "No_Such"] {
                    let path = path.replace("analytics", other);
                    let missing = hub.send(token, method, &path, revision, body.clone()).await;
                    assert_eq!(missing.outcome(), answer.outcome(), "{who}: {path}");
                    assert_eq!(missing.message(), answer.message(), "{who}: {path}");
                }
            }
        }
    }
    // Nor whether an account or a role is there.
    for name in ["gmem", "nobody"] {
        let path = format!("{ANALYTICS}/members/user/{name}");
        let body = json!({"role": "nosuch"});
        let answer = hub.change("pub-plain", "PUT", &path, 0, Some(body)).await;
        assert_eq!(answer.outcome(), (404, Some("galaxy.not_found")), "{name}");
    }
    // The refusal of a member names the permission.
    let refused = hub.get("gmem", &format!("{ANALYTICS}/events")).await;
    assert!(refused.message().contains("`galaxy.events.read`"));
    // Nothing was changed.
    let galaxy = hub.get("adm", ANALYTICS).await.json();
    assert_eq!(
        (&galaxy["revision"], &galaxy["title"]),
        (&json!(1), &json!(""))
    );
}

/// A galaxy from its first owner to its end, over the routes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_galaxy_is_made_changed_and_deleted() {
    let hub = world().await;
    let body = json!({
        "name": "orbit", "title": "Orbit", "description": "What goes round.", "owner": "gpub"
    });
    let made = hub.post("adm", "/api/v1/galaxies", body).await;
    assert_eq!(made.outcome(), (201, None), "{}", made.json());
    let galaxy = made.json();
    assert_eq!(galaxy["name"], "orbit");
    assert_eq!(galaxy["title"], "Orbit");
    assert_eq!(galaxy["description"], "What goes round.");
    assert_eq!(galaxy["revision"], 1);
    assert_eq!(galaxy["bounds"]["max_spaces"], 100);
    assert_eq!(
        galaxy["counts"],
        json!({"spaces": 0, "volumes": 0, "quota_used": 0})
    );
    // The maker is no member: what it may do comes from its server role.
    let may = |answer: &Value| answer["my_galaxy_permissions"].as_array().unwrap().len();
    assert_eq!(may(&galaxy), 8);
    let path = "/api/v1/galaxies/orbit";
    let members = hub.get("gpub", &format!("{path}/members")).await.json();
    let members = members.as_array().unwrap();
    assert_eq!(members.len(), 1);
    assert_eq!(members[0]["name"], "gpub");
    assert_eq!(members[0]["role"], "owner");

    let edited = hub
        .change("gpub", "PATCH", path, 1, Some(json!({"title": "Round"})))
        .await;
    assert_eq!(edited.outcome(), (200, None), "{}", edited.json());
    let edited = edited.json();
    assert_eq!(edited["title"], "Round");
    assert_eq!(edited["description"], "What goes round.");
    assert_eq!(edited["revision"], 2);
    let named = hub
        .change("gpub", "PATCH", path, 2, Some(json!({"name": "other"})))
        .await;
    assert_eq!(named.outcome(), (400, Some("request.invalid")));

    // An account that is not there is no first owner.
    let body = json!({"name": "comet", "owner": "nobody"});
    let refused = hub.post("adm", "/api/v1/galaxies", body).await;
    assert_eq!(refused.outcome(), (400, Some("request.invalid")));
    assert!(refused.message().contains("first owner"));

    let gone = hub.change("gpub", "DELETE", path, 2, None).await;
    assert_eq!(gone.status, StatusCode::NO_CONTENT);
    assert!(gone.body.is_empty());
    let after = hub.get("gpub", path).await;
    assert_eq!(after.outcome(), (404, Some("galaxy.not_found")));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn members_come_change_and_go() {
    let hub = world().await;
    let members = async |who: &str| hub.get(who, &format!("{ANALYTICS}/members")).await.json();
    let listed = members("gmem").await;
    let seen: Vec<(&str, &str, &str)> = listed
        .as_array()
        .unwrap()
        .iter()
        .map(|m| {
            (
                m["kind"].as_str().unwrap(),
                m["name"].as_str().unwrap(),
                m["role"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        seen,
        [
            ("user", "gadm", "admin"),
            ("user", "gmem", "member"),
            ("user", "gown", "owner"),
            ("user", "gpub", "publisher"),
            ("group", "team", "member"),
        ]
    );
    let path = format!("{ANALYTICS}/members/user/pub-plain");
    let role = |name: &str| Some(json!({ "role": name }));
    let put = hub.change("gadm", "PUT", &path, 0, role("member")).await;
    assert_eq!(put.outcome(), (200, None), "{}", put.json());
    let member = put.json();
    assert_eq!(
        (&member["kind"], &member["name"]),
        (&json!("user"), &json!("pub-plain"))
    );
    assert_eq!(member["role"], "member");
    let first = member["revision"].as_i64().unwrap();
    assert!(first > 0);
    // The new member opens the galaxy at once.
    assert_eq!(hub.get("pub-plain", ANALYTICS).await.status, 200);
    let put = hub
        .change("gadm", "PUT", &path, first, role("publisher"))
        .await;
    assert_eq!(put.outcome(), (200, None), "{}", put.json());
    let second = put.json()["revision"].as_i64().unwrap();
    assert!(second > first);
    // An administrator of the galaxy does not give what it does not hold.
    let refused = hub
        .change("gadm", "PUT", &path, second, role("owner"))
        .await;
    assert_eq!(refused.outcome(), (403, Some("role.not_held")));
    let refused = hub
        .change("gadm", "PUT", &path, second, role("nosuch"))
        .await;
    assert_eq!(refused.outcome(), (400, Some("role.not_found")));

    let gone = hub.change("gadm", "DELETE", &path, second, None).await;
    assert_eq!(gone.status, StatusCode::NO_CONTENT, "{:?}", gone.code);
    assert!(gone.body.is_empty());
    let after = hub.get("pub-plain", ANALYTICS).await;
    assert_eq!(after.outcome(), (404, Some("galaxy.not_found")));
    // One who is no member, an account that is not there and a kind that is
    // none are not found.
    for name in [
        "user/pub-plain",
        "user/nobody",
        "group/nobody",
        "robot/gmem",
    ] {
        let path = format!("{ANALYTICS}/members/{name}");
        let refused = hub.change("gadm", "DELETE", &path, second, None).await;
        assert_eq!(
            refused.outcome(),
            (404, Some("request.not_found")),
            "{name}"
        );
    }

    // A group, and the last owner.
    let team = format!("{ANALYTICS}/members/group/team");
    let revision = hub.member_revision("group", "team").await;
    let gone = hub.change("gown", "DELETE", &team, revision, None).await;
    assert_eq!(gone.status, StatusCode::NO_CONTENT);
    assert_eq!(hub.get("vwr", ANALYTICS).await.status, 404);
    let own = format!("{ANALYTICS}/members/user/gown");
    let revision = hub.member_revision("user", "gown").await;
    let refused = hub.change("gown", "DELETE", &own, revision, None).await;
    assert_eq!(refused.outcome(), (409, Some("galaxy.last_owner")));

    // A disabled account is listed all the same.
    let mut gmem = hub.app.store.user_by_name("gmem").await.unwrap().unwrap();
    gmem.disabled = true;
    hub.app.store.update_user(&gmem).await.unwrap();
    let listed = members("gown").await;
    assert!(
        listed
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["name"] == "gmem"),
        "{listed}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dashboard_token_reads_a_galaxy_and_changes_nothing() {
    let hub = world().await;
    // A member's token needs no fresh sign-in; the owner's reads the events.
    for (who, age) in [("gown", 40 * MINUTE), ("gown", MINUTE)] {
        let token = hub.dashboard(who, age).await;
        for (method, path, revision, body) in nine() {
            let answer = hub.send(&token, method, path, revision, body).await;
            let want = if method == "GET" {
                (200, None)
            } else {
                (403, Some("auth.review_required"))
            };
            assert_eq!(answer.outcome(), want, "{who}, {age}: {method} {path}");
        }
    }
    let token = hub.dashboard("gmem", MINUTE).await;
    let events = format!("{ANALYTICS}/events");
    let refused = hub.send(&token, "GET", &events, None, None).await;
    assert_eq!(refused.outcome(), (403, Some("auth.forbidden")));
    // Nothing about a galaxy is told to whom may not open it.
    let token = hub.dashboard("pub-plain", MINUTE).await;
    let refused = hub.send(&token, "GET", ANALYTICS, None, None).await;
    assert_eq!(refused.outcome(), (404, Some("galaxy.not_found")));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admin_power_over_a_galaxy_needs_a_fresh_dashboard_sign_in() {
    let hub = world().await;
    let stale = hub.dashboard("adm", 20 * MINUTE).await;
    let fresh = hub.dashboard("adm", MINUTE).await;
    for path in ["", "/members", "/events"] {
        let path = format!("{ANALYTICS}{path}");
        let refused = hub.send(&stale, "GET", &path, None, None).await;
        assert_eq!(
            refused.outcome(),
            (403, Some("auth.fresh_signin_required")),
            "{path}"
        );
        let read = hub.send(&fresh, "GET", &path, None, None).await;
        assert_eq!(read.outcome(), (200, None), "{path}");
    }
    // A name that no galaxy has is not found, as it is for everyone.
    let missing = hub
        .send(&stale, "GET", "/api/v1/galaxies/nosuch", None, None)
        .await;
    assert_eq!(missing.outcome(), (404, Some("galaxy.not_found")));
    // The list has what the account reaches by itself, and refuses nothing.
    let listed = hub
        .send(&stale, "GET", "/api/v1/galaxies", None, None)
        .await;
    assert_eq!(listed.names(), Vec::<String>::new());
    let listed = hub
        .send(&fresh, "GET", "/api/v1/galaxies", None, None)
        .await;
    assert_eq!(listed.names(), ["analytics", "finance"]);
    // As a member, the administrator reads what the member's role gives, and
    // is asked to sign in for the rest.
    let adm = Member::User(hub.id_of("adm").await);
    hub.join("analytics", adm, "member").await;
    let read = hub.send(&stale, "GET", ANALYTICS, None, None).await;
    assert_eq!(read.outcome(), (200, None));
    assert_eq!(read.json()["my_galaxy_permissions"], json!(["galaxy.open"]));
    let events = format!("{ANALYTICS}/events");
    let refused = hub.send(&stale, "GET", &events, None, None).await;
    assert_eq!(refused.outcome(), (403, Some("auth.fresh_signin_required")));
    let listed = hub
        .send(&stale, "GET", "/api/v1/galaxies", None, None)
        .await;
    assert_eq!(listed.names(), ["analytics"]);
}

/// What a token's scope covers in a galaxy (GX-55).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_narrow_token_does_what_its_scope_covers() {
    let hub = world().await;
    let token = async |scopes: &[&str]| {
        let body = json!({"label": "narrow", "scopes": scopes});
        let made = hub.post("gown", "/api/v1/tokens", body).await;
        assert_eq!(made.outcome(), (201, None), "{}", made.json());
        made.json()["value"].as_str().unwrap().to_owned()
    };
    let read = token(&["read"]).await;
    assert_eq!(
        hub.send(&read, "GET", ANALYTICS, None, None).await.status,
        200
    );
    let title = Some(json!({"title": "x"}));
    let refused = hub
        .send(&read, "PATCH", ANALYTICS, Some(1), title.clone())
        .await;
    assert_eq!(refused.outcome(), (403, Some("auth.forbidden")));
    assert!(refused.message().contains("scope"), "{}", refused.message());
    // A token that reads no galaxy is told so where its account opens this
    // one: it learns nothing about any other.
    let account = token(&["account.read"]).await;
    let refused = hub.send(&account, "GET", ANALYTICS, None, None).await;
    assert_eq!(refused.outcome(), (403, Some("auth.forbidden")));
    let other = "/api/v1/galaxies/finance";
    let missing = hub.send(&account, "GET", other, None, None).await;
    assert_eq!(missing.outcome(), (404, Some("galaxy.not_found")));
    let listed = hub
        .send(&account, "GET", "/api/v1/galaxies", None, None)
        .await;
    assert_eq!(listed.names(), Vec::<String>::new());
    // Of the words that deploy, only the one without a space reaches the
    // members.
    let member = format!("{ANALYTICS}/members/user/pub-plain");
    let body = Some(json!({"role": "member"}));
    for (scope, want) in [
        ("run", (403, Some("auth.forbidden"))),
        ("deploy:ingest", (403, Some("auth.forbidden"))),
        ("deploy", (200, None)),
    ] {
        let narrow = token(&[scope]).await;
        let put = hub
            .send(&narrow, "PUT", &member, Some(0), body.clone())
            .await;
        assert_eq!(put.outcome(), want, "{scope}: {}", put.json());
    }
    // No entry names a permission of galaxies, and the refusal says which
    // one was asked.
    let asked = json!({"label": "narrow", "scopes": ["galaxy.open"]});
    let refused = hub.post("gown", "/api/v1/tokens", asked).await;
    assert_eq!(refused.outcome(), (400, Some("token.scope_invalid")));
    let said = refused.message();
    assert!(said.contains("`galaxy.open`"), "{said}");
    assert!(said.contains("permission of galaxies"), "{said}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_at_an_old_revision_is_a_conflict() {
    let hub = world().await;
    let title = |text: &str| Some(json!({ "title": text }));
    let first = hub.change("gown", "PATCH", ANALYTICS, 1, title("A")).await;
    assert_eq!(first.outcome(), (200, None), "{}", first.json());
    let late = hub.change("gadm", "PATCH", ANALYTICS, 1, title("B")).await;
    assert_eq!(late.outcome(), (409, Some("conflict.revision")));
    assert_eq!(hub.get("gown", ANALYTICS).await.json()["title"], "A");
    let late = hub.change("gown", "DELETE", ANALYTICS, 1, None).await;
    assert_eq!(late.outcome(), (409, Some("conflict.revision")));
    // A change with no revision is asked for one.
    let token = hub.token("gown");
    let without = hub.send(token, "PATCH", ANALYTICS, None, title("C")).await;
    assert_eq!(without.status, StatusCode::BAD_REQUEST);

    let path = format!("{ANALYTICS}/members/user/gmem");
    let role = |name: &str| Some(json!({ "role": name }));
    let revision = hub.member_revision("user", "gmem").await;
    // `0` is for who is no member.
    let as_new = hub.change("gown", "PUT", &path, 0, role("publisher")).await;
    assert_eq!(as_new.outcome(), (409, Some("conflict.revision")));
    let put = hub
        .change("gown", "PUT", &path, revision, role("publisher"))
        .await;
    assert_eq!(put.outcome(), (200, None), "{}", put.json());
    for (method, body) in [("PUT", role("member")), ("DELETE", None)] {
        let late = hub.change("gadm", method, &path, revision, body).await;
        assert_eq!(late.outcome(), (409, Some("conflict.revision")), "{method}");
    }
    let listed = hub
        .get("gown", &format!("{ANALYTICS}/members"))
        .await
        .json();
    assert!(
        listed
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["name"] == "gmem" && m["role"] == "publisher"),
        "{listed}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_events_of_one_galaxy() {
    let hub = world().await;
    let path = format!("{ANALYTICS}/events");
    // One in the other galaxy between those of this one.
    let gmem = Member::User(hub.id_of("gmem").await);
    hub.join("finance", gmem, "member").await;
    let title = Some(json!({"title": "Analytics"}));
    let edited = hub.change("gown", "PATCH", ANALYTICS, 1, title).await;
    assert_eq!(edited.outcome(), (200, None), "{}", edited.json());
    // Events of the other galaxy are there to be left out.
    hub.app.events.flush().await;
    let all = hub.app.store.list_events(None, None, 1000).await.unwrap();
    let of = |name: &str| all.iter().filter(|e| e.detail["galaxy"] == name).count();
    assert_eq!((of("analytics"), of("finance")), (6, 2));

    let read = hub.get("gadm", &path).await;
    assert_eq!(read.outcome(), (200, None), "{}", read.json());
    let read = read.json();
    assert_eq!(read["next"], Value::Null);
    let items = read["items"].as_array().unwrap();
    let kinds: Vec<&str> = items.iter().map(|e| e["kind"].as_str().unwrap()).collect();
    assert_eq!(
        kinds,
        [
            "galaxy.created",
            "galaxy.member_changed",
            "galaxy.member_changed",
            "galaxy.member_changed",
            "galaxy.member_changed",
            "galaxy.updated",
        ]
    );
    assert!(items.iter().all(|e| e["detail"]["galaxy"] == "analytics"));
    assert_eq!(items[5]["actor"], "gown");
    assert_eq!(items[5]["space"], Value::Null);
    // Pages join without a gap.
    let mut paged = Vec::new();
    let mut after = String::new();
    loop {
        let page = hub.get("gadm", &format!("{path}?limit=2{after}")).await;
        assert_eq!(page.outcome(), (200, None), "{}", page.json());
        let page = page.json();
        let some = page["items"].as_array().unwrap().clone();
        assert!(some.len() <= 2);
        paged.extend(some);
        match page["next"].as_str() {
            Some(next) => after = format!("&after={next}"),
            None => break,
        }
    }
    assert_eq!(&paged, items);

    let refused = hub.get("gmem", &path).await;
    assert_eq!(refused.outcome(), (403, Some("auth.forbidden")));
    // The galaxy is the one of the path: whoever asks for another gets no
    // row of it.
    let finance = hub.app.store.galaxy_by_name("finance").await.unwrap();
    let id = finance.unwrap().id;
    for query in [
        "galaxy=finance".to_owned(),
        format!("galaxy_id={id}"),
        format!("galaxy={id}"),
    ] {
        let asked = hub.get("gadm", &format!("{path}?{query}")).await;
        let said = String::from_utf8_lossy(&asked.body);
        assert!(!said.contains("finance"), "{query}: {said}");
        assert_eq!(asked.outcome(), (400, Some("request.invalid")), "{query}");
    }
    let other = hub.get("gadm", "/api/v1/galaxies/finance/events").await;
    assert_eq!(other.outcome(), (404, Some("galaxy.not_found")));
}

/// A galaxy that takes the name of one that was deleted does not show what
/// happened to the first.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_galaxy_of_an_old_name_has_its_own_events() {
    let hub = world().await;
    let gone = hub.change("gown", "DELETE", ANALYTICS, 1, None).await;
    assert_eq!(gone.status, StatusCode::NO_CONTENT);
    hub.galaxy("analytics", "pub-plain").await;
    let path = format!("{ANALYTICS}/events");
    let read = hub.get("pub-plain", &path).await.json();
    let items = read["items"].as_array().unwrap();
    assert_eq!(items.len(), 1, "{read}");
    assert_eq!(items[0]["kind"], "galaxy.created");
    assert_eq!(items[0]["detail"]["owner"], "pub-plain");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_list_shows_what_one_may_open() {
    let hub = world().await;
    for (who, want) in [
        ("gmem", vec!["analytics"]),
        ("vwr", vec!["analytics"]),
        ("adm", vec!["analytics", "finance"]),
        ("adm2", vec!["analytics", "finance"]),
        ("mgr", vec![]),
        ("pub-plain", vec![]),
    ] {
        let listed = hub.get(who, "/api/v1/galaxies").await;
        assert_eq!(listed.outcome(), (200, None), "{who}");
        assert_eq!(listed.names(), want, "{who}");
    }
    let listed = hub.get("gmem", "/api/v1/galaxies").await.json();
    assert_eq!(
        listed["items"][0]["my_galaxy_permissions"],
        json!(["galaxy.open"])
    );
    assert_eq!(listed["items"][0], hub.get("gmem", ANALYTICS).await.json());
    // By pages.
    let page = hub.get("adm", "/api/v1/galaxies?limit=1").await;
    assert_eq!(page.names(), ["analytics"]);
    assert_eq!(page.json()["next"], "analytics");
    let rest = hub
        .get("adm", "/api/v1/galaxies?limit=1&after=analytics")
        .await;
    assert_eq!(rest.names(), ["finance"]);
    assert_eq!(rest.json()["next"], Value::Null);
    // `after` tells nobody that there is a galaxy.
    for after in ["finance", "nosuch"] {
        let path = format!("/api/v1/galaxies?after={after}");
        let refused = hub.get("gmem", &path).await;
        assert_eq!(refused.outcome(), (400, Some("request.invalid")), "{after}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_ownerless_galaxy_is_in_the_status() {
    let hub = world().await;
    let status = async |who: &str| {
        let answer = hub.get(who, "/api/v1/admin/status").await;
        assert_eq!(answer.outcome(), (200, None), "{who}");
        answer.json()
    };
    assert!(status("adm").await.get("ownerless").is_none());
    let gown = hub.app.store.user_by_name("gown").await.unwrap().unwrap();
    let path = "/api/v1/users/gown";
    let off = Some(json!({"disabled": true}));
    let disabled = hub.change("adm", "PATCH", path, gown.revision, off).await;
    assert_eq!(disabled.outcome(), (200, None), "{}", disabled.json());
    assert_eq!(
        disabled.json()["ownerless"],
        json!({"named": ["analytics"], "others": 0})
    );
    assert_eq!(status("adm").await["ownerless"], json!(["analytics"]));
    // Another change of the account says nothing of it.
    let revision = disabled.json()["revision"].as_i64().unwrap();
    let mail = Some(json!({"email": "gown@example.test"}));
    let other = hub.change("adm", "PATCH", path, revision, mail).await;
    assert_eq!(other.outcome(), (200, None), "{}", other.json());
    assert!(other.json().get("ownerless").is_none());
    // A new owner, and the status is quiet again.
    let gadm = format!("{ANALYTICS}/members/user/gadm");
    let revision = hub.member_revision("user", "gadm").await;
    let owner = Some(json!({"role": "owner"}));
    let put = hub.change("adm", "PUT", &gadm, revision, owner).await;
    assert_eq!(put.outcome(), (200, None), "{}", put.json());
    assert!(status("adm").await.get("ownerless").is_none());
}

/// The status names to its reader the galaxies it may open, as it does with
/// spaces: `server.status.read` alone opens none.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_status_names_no_galaxy_its_reader_may_not_open() {
    let mut hub = world().await;
    let role = json!({
        "kind": "server", "name": "watcher", "permissions": ["server.status.read"],
    });
    let made = hub.post("adm", "/api/v1/roles", role).await;
    assert_eq!(made.outcome(), (201, None), "{}", made.json());
    hub.account("wat", "watcher").await;
    let mut gown = hub.app.store.user_by_name("gown").await.unwrap().unwrap();
    gown.disabled = true;
    hub.app.store.update_user(&gown).await.unwrap();
    let seen = hub.get("wat", "/api/v1/admin/status").await;
    assert_eq!(seen.outcome(), (200, None));
    assert!(seen.json().get("ownerless").is_none(), "{}", seen.json());
    let wat = Member::User(hub.id_of("wat").await);
    hub.join("analytics", wat, "member").await;
    let seen = hub.get("wat", "/api/v1/admin/status").await;
    assert_eq!(seen.json()["ownerless"], json!(["analytics"]));
}

/// Who may change accounts and opens no galaxy is told how many lost their
/// last owner, and no name.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_act_on_an_account_says_which_galaxies_it_left_without_an_owner() {
    let mut hub = world().await;
    // `mgr` manages accounts and opens no galaxy.
    let quiet = hub.account("quiet", "viewer").await;
    let analytics = hub.app.store.galaxy_by_name("analytics").await;
    hub.join("analytics", Member::User(quiet), "owner").await;
    let adm = hub.principal("adm").await;
    let auth = &hub.app.auth;
    let gown = Member::User(hub.id_of("gown").await);
    let galaxy = analytics.unwrap().unwrap().id;
    let revision = hub.member_revision("user", "gown").await;
    auth.remove_galaxy_member(&adm, galaxy, gown, revision)
        .await
        .unwrap();
    let store = &hub.app.store;
    let at = store.user_by_name("quiet").await.unwrap().unwrap().revision;
    let off = Some(json!({"disabled": true}));
    let disabled = hub
        .change("mgr", "PATCH", "/api/v1/users/quiet", at, off)
        .await;
    assert_eq!(disabled.outcome(), (200, None), "{}", disabled.json());
    assert_eq!(
        disabled.json()["ownerless"],
        json!({"named": [], "others": 1})
    );
    let said = String::from_utf8_lossy(&disabled.body).into_owned();
    assert!(!said.contains("analytics"), "{said}");

    // A deletion answers as before when it leaves no galaxy behind.
    hub.galaxy("orbit", "gpub").await;
    let adm = hub.token("adm");
    let gone = hub
        .send(adm, "DELETE", "/api/v1/users/gmem", None, None)
        .await;
    assert_eq!(gone.status, StatusCode::NO_CONTENT, "{:?}", gone.code);
    assert!(gone.body.is_empty());
    let gone = hub
        .send(adm, "DELETE", "/api/v1/users/gpub", None, None)
        .await;
    assert_eq!(gone.outcome(), (200, None));
    assert_eq!(gone.json(), json!({"named": ["orbit"], "others": 0}));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_name_reserved_in_the_configuration_is_refused() {
    let hub = Hub::start("[galaxies]\nmax = 1\nreserved_names = [\"orbit\"]\n").await;
    let make = async |name: &str| {
        let body = json!({ "name": name });
        hub.post("adm", "/api/v1/galaxies", body).await
    };
    let refused = make("orbit").await;
    assert_eq!(refused.outcome(), (400, Some("request.invalid")));
    assert!(refused.message().contains("reserved name"));
    assert_eq!(make("comet").await.outcome(), (201, None));
    // The limit of the file counts too.
    let refused = make("meteor").await;
    assert_eq!(refused.outcome(), (409, Some("galaxy.at_limit")));
}

/// A space's name or an alias that begins with a galaxy's name and `--` is
/// the galaxy's, also in a review when it is prepared (GX-77).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_space_and_no_alias_takes_an_address_of_a_galaxy() {
    let hub = world().await;
    let spaces = "/api/v1/spaces";
    let taken = (409, Some("conflict.address_taken"));
    let body = json!({"name": "analytics--sales"});
    let refused = hub.post("pub-plain", spaces, body).await;
    assert_eq!(refused.outcome(), taken, "{}", refused.json());
    let made = hub
        .post("pub-plain", spaces, json!({"name": "sales"}))
        .await;
    assert_eq!(made.outcome(), (201, None), "{}", made.json());
    let addresses = "/api/v1/spaces/sales/addresses";
    let body = json!({"value": "analytics--sales"});
    let refused = hub.post("pub-plain", addresses, body).await;
    assert_eq!(refused.outcome(), taken, "{}", refused.json());
    let review = |value: &str| {
        json!({"space": "sales", "return_to": "/", "changes": [
            {"kind": "address_add", "value": value}
        ]})
    };
    let token = hub.dashboard("pub-plain", MINUTE).await;
    let prepare = async |value: &str| {
        hub.send(&token, "POST", "/api/v1/reviews", None, Some(review(value)))
            .await
    };
    let refused = prepare("analytics--sales").await;
    assert_eq!(refused.outcome(), taken, "{}", refused.json());
    let ready = prepare("orbits--sales").await;
    assert_eq!(ready.outcome(), (201, None), "{}", ready.json());
    // And a galaxy does not take a name that an address begins with.
    let made = hub
        .post("pub-plain", addresses, json!({"value": "comet--one"}))
        .await;
    assert_eq!(made.outcome(), (201, None), "{}", made.json());
    let refused = hub
        .post("adm", "/api/v1/galaxies", json!({"name": "comet"}))
        .await;
    assert_eq!(refused.outcome(), taken, "{}", refused.json());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_galaxy_role_is_listed_made_changed_and_deleted() {
    let hub = world().await;
    let roles = "/api/v1/roles";
    let listed = hub.get("adm", roles).await;
    let kinds: Vec<(String, String)> = listed.json()["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            let text = |field: &str| r[field].as_str().unwrap().to_owned();
            (text("kind"), text("name"))
        })
        .collect();
    let kinds: Vec<(&str, &str)> = kinds
        .iter()
        .map(|(k, n)| (k.as_str(), n.as_str()))
        .collect();
    assert_eq!(
        kinds,
        [
            ("server", "account-manager"),
            ("server", "admin"),
            ("server", "publisher"),
            ("server", "viewer"),
            ("space", "collaborator"),
            ("space", "owner"),
            ("space", "viewer"),
            ("galaxy", "admin"),
            ("galaxy", "member"),
            ("galaxy", "owner"),
            ("galaxy", "publisher"),
        ]
    );
    let member = hub.get("adm", "/api/v1/roles/galaxy/member").await;
    assert_eq!(member.outcome(), (200, None));
    let member = member.json();
    assert_eq!(member["space_role"], "viewer");
    assert_eq!(member["permissions"], json!(["galaxy.open"]));
    assert!(member.get("reach").is_none() && member.get("every_space").is_none());
    assert_eq!(member["holders"]["members"], 2, "{member}");
    assert_eq!(member["holders"]["galaxies"], 1);
    // Any account reads them, without their holders.
    let plain = hub.get("vwr", "/api/v1/roles?kind=galaxy").await;
    assert_eq!(plain.names(), ["admin", "member", "owner", "publisher"]);
    assert!(plain.json()["items"][0].get("holders").is_none());

    let body = json!({
        "kind": "galaxy", "name": "reader", "description": "Reads.",
        "permissions": ["galaxy.open", "galaxy.events.read"], "space_role": "viewer",
    });
    let refused = hub.post("gown", roles, body.clone()).await;
    assert_eq!(refused.outcome(), (403, Some("auth.forbidden")));
    let made = hub.post("adm", roles, body.clone()).await;
    assert_eq!(made.outcome(), (201, None), "{}", made.json());
    let made = made.json();
    assert_eq!(
        (&made["kind"], &made["space_role"]),
        (&json!("galaxy"), &json!("viewer"))
    );
    assert_eq!(
        made["permissions"],
        json!(["galaxy.events.read", "galaxy.open"])
    );
    // What a server role has, a galaxy role does not take.
    for (field, value) in [("reach", "viewer"), ("every_space", "viewer")] {
        let mut wrong = body.clone();
        wrong["name"] = json!("wrong");
        wrong[field] = json!(value);
        let refused = hub.post("adm", roles, wrong).await;
        assert_eq!(refused.outcome(), (400, Some("role.invalid")), "{field}");
        assert!(refused.message().contains(field), "{}", refused.message());
    }
    let one = "/api/v1/roles/galaxy/reader";
    for change in [json!({"reach": "viewer"}), json!({"every_space": null})] {
        let refused = hub.change("adm", "PATCH", one, 1, Some(change)).await;
        assert_eq!(refused.outcome(), (400, Some("role.invalid")));
    }
    let clear = Some(json!({"space_role": null, "name": "auditor"}));
    let changed = hub.change("adm", "PATCH", one, 1, clear).await;
    assert_eq!(changed.outcome(), (200, None), "{}", changed.json());
    let changed = changed.json();
    assert_eq!(changed["name"], "auditor");
    assert!(changed.get("space_role").is_none(), "{changed}");
    assert_eq!(changed["revision"], 2);

    // A member holds it: the delete says so, and moves it.
    let gmem = format!("{ANALYTICS}/members/user/gmem");
    let revision = hub.member_revision("user", "gmem").await;
    let role = Some(json!({"role": "auditor"}));
    let put = hub.change("adm", "PUT", &gmem, revision, role).await;
    assert_eq!(put.outcome(), (200, None), "{}", put.json());
    assert_eq!(put.json()["role"], "auditor");
    let events = format!("{ANALYTICS}/events");
    assert_eq!(hub.get("gmem", &events).await.status, 200);
    let one = "/api/v1/roles/galaxy/auditor";
    let adm = hub.token("adm");
    let refused = hub.send(adm, "DELETE", one, None, None).await;
    assert_eq!(refused.outcome(), (409, Some("role.in_use")));
    let moving = format!("{one}?replace_with=member");
    let moved = hub.send(adm, "DELETE", &moving, None, None).await;
    assert_eq!(moved.outcome(), (200, None), "{}", moved.json());
    let moved = moved.json();
    assert_eq!(
        (
            &moved["members"],
            &moved["users"],
            &moved["groups"],
            &moved["rules"]
        ),
        (&json!(1), &json!(0), &json!(0), &json!(0))
    );
    assert_eq!(hub.get("adm", one).await.status, 404);
    assert_eq!(hub.get("gmem", &events).await.status, 403);

    // A dashboard's token changes no role, however fresh its sign-in.
    let fresh = hub.dashboard("adm", MINUTE).await;
    let refused = hub.send(&fresh, "POST", roles, None, Some(body)).await;
    assert_eq!(refused.outcome(), (403, Some("auth.review_required")));
}
