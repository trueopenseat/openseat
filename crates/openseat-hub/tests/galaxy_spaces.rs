//! The spaces of a galaxy over the API (GX2; design `galaxies.md`, part A
//! §4 and §7): who makes, moves and offers them, what the account that owns a
//! space does in person, and what nobody else learns.

#[path = "common/galaxy_world.rs"]
mod galaxy_world;

use galaxy_world::{ANALYTICS, Answer, Hub, MINUTE, world};
use openseat_hub::api::route_table::table;
use openseat_store::conformance::integrations::integration;
use openseat_store::model::{
    Attachment, HostMark, JoinRule, NewMember, NodeId, Principal as Member, Release, SecretChange,
    Source, Space,
};
use openseat_store::repo::{
    AccessRepo, GalaxyRepo, IntegrationRepo, MemberRepo, ReviewRepo, SpaceRepo, UserRepo,
};
use openseat_types::api::hub_socket::AttachedAs;
use openseat_types::api::integrations::IntegrationKind;
use serde_json::{Value, json};

const SPACES: &str = "/api/v1/galaxies/analytics/spaces";
const BOARD: &str = "/api/v1/spaces/board";
const OFFER: &str = "/api/v1/galaxies/analytics/spaces/board/offer";
const ACCEPT: &str = "/api/v1/spaces/board/accept";
const DECLINE: &str = "/api/v1/spaces/board/decline";
/// Every account of the world.
const EVERYBODY: [&str; 8] = [
    "adm",
    "mgr",
    "gown",
    "gadm",
    "gpub",
    "gmem",
    "pub-plain",
    "vwr",
];

/// The world with `board`, a space of `analytics` that `gpub` made.
async fn with_board() -> Hub {
    let hub = world().await;
    let made = hub
        .post("gpub", SPACES, json!({"name": "board", "type": "fastapi"}))
        .await;
    assert_eq!(made.outcome(), (201, None), "{}", made.json());
    hub
}

async fn stored(hub: &Hub, name: &str) -> Space {
    let found = hub.app.store.space_by_name(name).await.unwrap();
    found.expect("the space")
}

/// A personal space of the account.
async fn personal(hub: &Hub, owner: &str, name: &str) {
    let made = hub
        .post(
            owner,
            "/api/v1/spaces",
            json!({"name": name, "type": "fastapi"}),
        )
        .await;
    assert_eq!(made.outcome(), (201, None), "{}", made.json());
}

async fn offer(hub: &Hub, by: &str, to: &str) -> Answer {
    let body = json!({"to_user": to});
    hub.send(hub.token(by), "PUT", OFFER, None, Some(body))
        .await
}

/// The kinds and details of the events of the galaxy, the newest first.
async fn galaxy_events(hub: &Hub) -> Vec<(String, Value)> {
    let page = hub.get("gown", &format!("{ANALYTICS}/events")).await.json();
    page["items"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .map(|e| (e["kind"].as_str().unwrap().to_owned(), e["detail"].clone()))
        .collect()
}

/// What only the account that owns the space may see is told apart from
/// nothing by nobody else: the whole answer is compared.
fn same(one: &Answer, other: &Answer, what: &str) {
    assert_eq!(one.status, other.status, "{what}");
    assert_eq!(one.code, other.code, "{what}");
    assert_eq!(one.message(), other.message(), "{what}");
    assert_eq!(one.json()["detail"], other.json()["detail"], "{what}");
}

/// Each request is refused after the check of who makes it: a revision that
/// nothing has, a name that is taken, a space that is in the galaxy, an
/// account that is not there, an offer that is not there.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_route_of_a_galaxys_spaces_by_every_account() {
    let hub = with_board().await;
    const NO: (u16, &str) = (403, "auth.forbidden");
    const NONE: (u16, &str) = (404, "galaxy.not_found");
    const NOT_IN: (u16, &str) = (404, "galaxy.space_not_in");
    const OK: (u16, &str) = (200, "");
    const STALE: (u16, &str) = (409, "conflict.revision");
    const TAKEN: (u16, &str) = (409, "conflict.name_taken");
    const OWNED: (u16, &str) = (409, "space.galaxy_owned");
    const NOBODY: (u16, &str) = (404, "request.not_found");
    const NO_OFFER: (u16, &str) = (404, "offer.not_found");
    // Every member opens `board`, so each is told what they lack.
    let table = [
        ("adm", [STALE, OK, TAKEN, OWNED, NOBODY, NO_OFFER]),
        ("mgr", [NO, NONE, NONE, NONE, NONE, NONE]),
        ("gown", [NO, OK, TAKEN, OWNED, NOBODY, NO_OFFER]),
        ("gadm", [NO, OK, TAKEN, OWNED, NOBODY, NO_OFFER]),
        ("gpub", [NO, OK, TAKEN, NO, NO, NO]),
        ("gmem", [NO, OK, NO, NO, NO, NO]),
        ("pub-plain", [NO, NONE, NONE, NONE, NONE, NONE]),
        ("vwr", [NO, OK, NO, NO, NO, NO]),
    ];
    assert_eq!(table.map(|(who, _)| who), EVERYBODY);
    let bounds = format!("{ANALYTICS}/bounds");
    let adopt = format!("{SPACES}/board/adopt");
    let of_a_galaxy = [
        (
            "PUT",
            bounds.as_str(),
            Some(999),
            Some(json!({"max_spaces": 1})),
        ),
        ("GET", SPACES, None, None),
        ("POST", SPACES, None, Some(json!({"name": "board"}))),
        ("POST", &adopt, None, Some(json!({}))),
        ("PUT", OFFER, None, Some(json!({"to_user": "nobody"}))),
        ("DELETE", OFFER, None, None),
    ];
    for (who, want) in table {
        for ((method, path, revision, body), want) in of_a_galaxy.iter().zip(want) {
            let token = hub.token(who);
            let answer = hub.send(token, method, path, *revision, body.clone()).await;
            let got = (answer.status.as_u16(), answer.code.as_deref().unwrap_or(""));
            let said = String::from_utf8_lossy(&answer.body);
            assert_eq!(got, want, "{who}: {method} {path}: {said}");
            // A galaxy that is hidden is told as one that is not there.
            if want == NONE {
                for other in ["nosuch", "No_Such"] {
                    let path = path.replace("analytics", other);
                    let missing = hub
                        .send(token, method, &path, *revision, body.clone())
                        .await;
                    same(&missing, &answer, &format!("{who}: {method} {path}"));
                }
            }
        }
        // The three of the account: nothing is offered to anybody.
        let offers = hub.get(who, "/api/v1/offers").await;
        assert_eq!(offers.outcome(), (200, None), "{who}");
        assert_eq!(offers.json(), json!([]), "{who}");
        for path in [ACCEPT, DECLINE] {
            let answer = hub.post(who, path, json!({})).await;
            assert_eq!(answer.outcome(), (404, Some("offer.not_found")), "{who}");
        }
    }
    // Who holds the act in the galaxy and may not open the space is told as
    // of a name that no space has.
    personal(&hub, "pub-plain", "hidden").await;
    for who in ["gmem", "gpub", "gadm", "gown"] {
        let answers = [
            hub.post(who, &format!("{SPACES}/hidden/adopt"), json!({}))
                .await,
            hub.post(who, &format!("{SPACES}/nosuch/adopt"), json!({}))
                .await,
            hub.post(who, &format!("{SPACES}/No_Such/adopt"), json!({}))
                .await,
        ];
        let got = answers[0].outcome();
        assert_eq!(got, (NOT_IN.0, Some(NOT_IN.1)), "{who}");
        same(&answers[0], &answers[1], who);
        same(&answers[0], &answers[2], who);
    }
    // Nothing was changed.
    let galaxy = hub.get("adm", ANALYTICS).await.json();
    assert_eq!(galaxy["revision"], 1);
    assert_eq!(galaxy["counts"]["spaces"], 1);
}

/// A space made in a galaxy: the galaxy owns it, its maker works in it, and
/// the bounds hold.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_space_is_made_in_a_galaxy_within_its_bounds() {
    let hub = world().await;
    let made = hub
        .post(
            "gpub",
            SPACES,
            json!({"name": "board", "title": "The board"}),
        )
        .await;
    assert_eq!(made.outcome(), (201, None), "{}", made.json());
    let space = made.json();
    assert_eq!(space["owner_kind"], "galaxy", "{space}");
    assert_eq!(space["galaxy"], "analytics", "{space}");
    assert_eq!(space["title"], "The board");
    let mine = space["my_permissions"].as_array().unwrap();
    assert!(mine.contains(&json!("space.deploy")), "{space}");
    assert!(!mine.contains(&json!("space.delete")), "{space}");
    let access = hub.get("gown", &format!("{BOARD}/access")).await.json();
    assert_eq!(access["rules"], json!([]), "{access}");
    assert_eq!(access["galaxy_bound"][0]["principal"], "gpub", "{access}");

    // Who may open it sees it in the galaxy, by the path and by the filter.
    personal(&hub, "gpub", "desk").await;
    let filter = "/api/v1/spaces?galaxy=analytics";
    for (who, want) in [
        ("gown", vec!["board"]),
        ("gpub", vec!["board"]),
        // Each member opens the spaces of the galaxy.
        ("gmem", vec!["board"]),
        ("vwr", vec!["board"]),
    ] {
        for path in [SPACES, filter] {
            let listed = hub.get(who, path).await;
            assert_eq!(listed.outcome(), (200, None), "{who}: {path}");
            assert_eq!(listed.names(), want, "{who}: {path}");
        }
    }
    // The filter does not tell a galaxy that is hidden from one that is not
    // there; the name of an account matches what the account owns.
    for galaxy in ["analytics", "finance", "nosuch", "No_Such"] {
        let path = format!("/api/v1/spaces?galaxy={galaxy}");
        let listed = hub.get("pub-plain", &path).await;
        assert_eq!(listed.outcome(), (200, None), "{galaxy}");
        assert!(listed.names().is_empty(), "{galaxy}");
    }
    for galaxy in ["finance", "nosuch"] {
        let listed = hub
            .get("gpub", &format!("/api/v1/spaces?galaxy={galaxy}"))
            .await;
        assert!(listed.names().is_empty(), "{galaxy}");
    }
    let listed = hub.get("gpub", "/api/v1/spaces?owner=gpub").await;
    assert_eq!(listed.names(), ["desk"]);
    let twice = hub.get("gown", &format!("{SPACES}?galaxy=finance")).await;
    assert_eq!(twice.outcome(), (400, Some("request.invalid")));

    // The bounds are set on a revision, by the administrators alone, and a
    // bound below what there is refuses what is new.
    let bounds = format!("{ANALYTICS}/bounds");
    let set = hub
        .change("adm", "PUT", &bounds, 1, Some(json!({"max_spaces": 1})))
        .await;
    assert_eq!(set.outcome(), (200, None), "{}", set.json());
    assert_eq!(set.json()["bounds"]["max_spaces"], 1);
    assert_eq!(set.json()["revision"], 2);
    let absent = hub
        .send(hub.token("adm"), "PUT", &bounds, None, Some(json!({})))
        .await;
    assert_eq!(absent.outcome(), (400, Some("request.invalid")));
    let full = hub.post("gpub", SPACES, json!({"name": "second"})).await;
    assert_eq!(full.outcome(), (409, Some("galaxy.at_limit")));
    let found = hub.app.store.space_by_name("second").await.unwrap();
    assert!(found.is_none());
    assert_eq!(galaxy_events(&hub).await[0].0, "galaxy.bounds_changed");
}

/// Every route that only the account that owns a space answers: told of a
/// galaxy's space to who may open it, whatever they hold, and to nobody else.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_owners_personal_acts_on_a_galaxys_space() {
    use openseat_hub::api::route_table::Need;
    let hub = with_board().await;
    let store = &hub.app.store;
    let github = integration("github");
    store.insert_integration(&github).await.unwrap();
    // It was attached for viewers while the space had another owner.
    let attachment = Attachment {
        space_id: stored(&hub, "board").await.id,
        integration_id: github.id,
        attached_as: AttachedAs::Viewer,
        attached_by: hub.id_of("gown").await,
        attached_at: hub.app.now(),
    };
    store.put_attachment(&attachment).await.unwrap();
    let mut asked = Vec::new();
    for row in table() {
        let person = |need: &Need| matches!(need, Need::OwnerPerson { .. });
        let personal = person(&row.need) || row.cases.iter().any(|c| !c.beside && person(&c.need));
        if !personal {
            continue;
        }
        let method = row.route.method.as_str();
        let path = row.route.path.replace("{integration}", "github");
        let bodies = match (method, row.route.path.contains("integrations")) {
            ("DELETE", _) => vec![None],
            (_, true) => vec![
                Some(json!({"as": "viewer"})),
                Some(json!({"as": "owner", "state": "x"})),
            ],
            _ => vec![Some(json!({"state": "x"}))],
        };
        for body in bodies {
            let at = |space: &str| {
                let path = path.replace("{name}", space).replace("{space}", space);
                assert!(
                    !path.contains('{'),
                    "{path}: a name this test does not give"
                );
                path
            };
            for who in ["gown", "adm", "gpub"] {
                let path = at("board");
                let token = hub.token(who);
                let answer = hub.send(token, method, &path, None, body.clone()).await;
                let said = String::from_utf8_lossy(&answer.body);
                let want = (409, Some("space.galaxy_owned"));
                assert_eq!(answer.outcome(), want, "{who}: {method} {path}: {said}");
            }
            let hidden = hub
                .send(
                    hub.token("pub-plain"),
                    method,
                    &at("board"),
                    None,
                    body.clone(),
                )
                .await;
            assert_eq!(hidden.status, 404, "{method} {path}");
            let missing = hub
                .send(
                    hub.token("pub-plain"),
                    method,
                    &at("nosuch"),
                    None,
                    body.clone(),
                )
                .await;
            assert_eq!(hidden.outcome(), missing.outcome());
            assert_eq!(
                hidden.message().replace("board", "nosuch"),
                missing.message()
            );
        }
        asked.push(row.route);
    }
    assert!(asked.len() >= 3, "{asked:?}");
    let kept = store.attachment(attachment.space_id, github.id).await;
    assert!(kept.unwrap().is_some());

    // A service integration is attached by who manages the integrations,
    // and taken away by them alone: no account is the owner.
    let mut chat = integration("chat");
    chat.kind = IntegrationKind::Service;
    store.insert_integration(&chat).await.unwrap();
    let path = format!("{BOARD}/integrations/chat");
    let body = || Some(json!({"as": "service"}));
    let send = async |who: &str, method: &str, body: Option<Value>| {
        hub.send(hub.token(who), method, &path, None, body).await
    };
    let refused = send("gown", "PUT", body()).await;
    assert_eq!(refused.outcome(), (403, Some("auth.forbidden")));
    let done = send("adm", "PUT", body()).await;
    assert!(done.status.is_success(), "{}", done.json());
    let refused = send("gown", "DELETE", None).await;
    assert_eq!(refused.outcome(), (403, Some("auth.forbidden")));
    let done = send("adm", "DELETE", None).await;
    assert!(done.status.is_success(), "{}", done.message());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn self_access_is_set_by_who_manages_access() {
    let hub = with_board().await;
    // A collaborator by a rule of its own, as `gpub` is by the bound one.
    let revision = stored(&hub, "board").await.revision;
    let body = json!({
        "visibility": "private",
        "rules": [{"principal_kind": "user", "principal": "pub-plain", "role": "collaborator"}],
    });
    let access = format!("{BOARD}/access");
    let put = hub
        .change("gown", "PUT", &access, revision, Some(body))
        .await;
    assert_eq!(put.outcome(), (200, None), "{}", put.json());
    for who in ["gpub", "pub-plain"] {
        let revision = stored(&hub, "board").await.revision;
        let body = Some(json!({"self_access": true}));
        let refused = hub.change(who, "PATCH", BOARD, revision, body).await;
        assert_eq!(refused.outcome(), (403, Some("auth.forbidden")), "{who}");
        assert!(refused.message().contains("`space.access.manage`"), "{who}");
        // The rest of the settings is theirs.
        let body = Some(json!({"title": who}));
        let changed = hub.change(who, "PATCH", BOARD, revision, body).await;
        assert_eq!(changed.outcome(), (200, None), "{who}: {}", changed.json());
    }
    for (who, on) in [("gown", true), ("gadm", false), ("adm", true)] {
        let revision = stored(&hub, "board").await.revision;
        let body = Some(json!({"self_access": on}));
        let changed = hub.change(who, "PATCH", BOARD, revision, body).await;
        assert_eq!(changed.outcome(), (200, None), "{who}: {}", changed.json());
        assert_eq!(changed.json()["self_access"], on, "{who}");
    }
    // Of a personal space it stays the owner's own.
    personal(&hub, "gpub", "desk").await;
    let desk = "/api/v1/spaces/desk";
    let revision = stored(&hub, "desk").await.revision;
    let body = || Some(json!({"self_access": true}));
    let refused = hub.change("adm", "PATCH", desk, revision, body()).await;
    assert_eq!(refused.outcome(), (403, Some("auth.forbidden")));
    let changed = hub.change("gpub", "PATCH", desk, revision, body()).await;
    assert_eq!(changed.outcome(), (200, None), "{}", changed.json());
    // No field of a space moves it.
    let revision = stored(&hub, "desk").await.revision;
    for field in ["galaxy", "owner"] {
        let body = Some(json!({field: "analytics"}));
        let refused = hub.change("gpub", "PATCH", desk, revision, body).await;
        assert_eq!(refused.outcome(), (400, Some("request.invalid")), "{field}");
    }
}

/// A space is looked for in the galaxy the path names, and nowhere else.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_space_of_another_galaxy_is_not_in_this_one() {
    let hub = with_board().await;
    let finance = "/api/v1/galaxies/finance/spaces";
    let made = hub.post("adm2", finance, json!({"name": "ingest"})).await;
    assert_eq!(made.outcome(), (201, None), "{}", made.json());
    personal(&hub, "gown", "sales").await;
    personal(&hub, "pub-plain", "hidden").await;
    let send = async |who: &str, method: &str, at: &str, space: &str| {
        let body = (method == "PUT").then(|| json!({"to_user": "gmem"}));
        let path = format!("{at}/{space}/offer");
        hub.send(hub.token(who), method, &path, None, body).await
    };
    let not_in = (404, Some("galaxy.space_not_in"));
    for method in ["PUT", "DELETE"] {
        // The administrator opens each of them.
        for (at, space) in [(finance, "board"), (SPACES, "ingest"), (SPACES, "sales")] {
            let elsewhere = send("adm", method, at, space).await;
            assert_eq!(elsewhere.outcome(), not_in, "{method} {at}/{space}");
            let missing = send("adm", method, at, "nosuch").await;
            same(&elsewhere, &missing, space);
        }
        // `gown` opens `sales` alone.
        let missing = send("gown", method, SPACES, "nosuch").await;
        assert_eq!(missing.outcome(), not_in);
        for space in ["ingest", "sales", "hidden", "No_Such"] {
            let answer = send("gown", method, SPACES, space).await;
            same(&answer, &missing, space);
        }
    }
    // A space of another galaxy is not taken out of it by moving it in, and
    // one the caller may not open is told as one that is not there.
    let adopt = async |who: &str, space: &str| {
        hub.post(who, &format!("{SPACES}/{space}/adopt"), json!({}))
            .await
    };
    let taken = adopt("adm", "ingest").await;
    assert_eq!(taken.outcome(), (409, Some("space.galaxy_owned")));
    let missing = adopt("gown", "nosuch").await;
    assert_eq!(missing.outcome(), not_in);
    for space in ["ingest", "hidden"] {
        same(&adopt("gown", space).await, &missing, space);
    }
    let galaxy = stored(&hub, "ingest").await.owner.galaxy();
    let finance = hub.app.store.galaxy_by_name("finance").await.unwrap();
    assert_eq!(galaxy, finance.map(|g| g.id));
}

/// A personal space goes into a galaxy by its owner or an administrator, and
/// what a body adds is refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_space_moves_into_a_galaxy() {
    let hub = world().await;
    personal(&hub, "gpub", "desk").await;
    personal(&hub, "pub-plain", "shelf").await;
    let adopt = async |who: &str, space: &str, body: Value| {
        hub.post(who, &format!("{SPACES}/{space}/adopt"), body)
            .await
    };
    let more = adopt("gpub", "desk", json!({"by": "gown"})).await;
    assert_eq!(more.outcome(), (400, Some("request.invalid")));
    let moved = adopt("gpub", "desk", json!({})).await;
    assert_eq!(moved.outcome(), (200, None), "{}", moved.json());
    let space = moved.json();
    assert_eq!(space["galaxy"], "analytics", "{space}");
    // The answer says what its mover holds now.
    let mine = space["my_permissions"].as_array().unwrap();
    assert!(mine.contains(&json!("space.deploy")), "{space}");
    assert!(!mine.contains(&json!("space.delete")), "{space}");
    let seen = hub.get("gown", "/api/v1/spaces/desk").await.json();
    assert_eq!(seen["owner"], space["owner"]);
    // Its galaxy tells of it; the old owner is named by the space's event.
    let events = galaxy_events(&hub).await;
    assert_eq!(events[0].0, "space.owner_changed", "{events:?}");
    assert_eq!(events[0].1["to"]["name"], "analytics", "{events:?}");
    let other = hub.get("adm2", "/api/v1/galaxies/finance/events").await;
    let other = other.json().to_string();
    assert!(!other.contains("space.owner_changed"), "{other}");

    // An owner who is no member keeps nothing; an administrator may do it.
    let moved = adopt("adm", "shelf", json!({})).await;
    assert_eq!(moved.outcome(), (200, None), "{}", moved.json());
    let gone = hub.get("pub-plain", "/api/v1/spaces/shelf").await;
    assert_eq!(gone.status, 404);
}

/// `PUT /access` turns a bound rule into one that counts outside the galaxy
/// only where the list says so.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_bound_rule_ends_by_name() {
    let hub = with_board().await;
    let path = format!("{BOARD}/access");
    let put = async |end_bound: Value| {
        let revision = stored(&hub, "board").await.revision;
        let body = json!({"visibility": "private", "rules": [], "end_bound": end_bound});
        hub.change("gown", "PUT", &path, revision, Some(body)).await
    };
    let of = |name: &str| json!([{"principal_kind": "user", "principal": name}]);
    let kept = put(json!([])).await;
    assert_eq!(kept.outcome(), (200, None), "{}", kept.json());
    assert_eq!(kept.json()["galaxy_bound"][0]["principal"], "gpub");
    let unknown = put(of("nobody")).await;
    assert_eq!(unknown.outcome(), (400, Some("request.invalid")));
    assert!(unknown.message().contains("`nobody`"));
    let ended = put(of("gpub")).await;
    assert_eq!(ended.outcome(), (200, None), "{}", ended.json());
    assert!(ended.json()["galaxy_bound"].is_null(), "{}", ended.json());
    let left = hub.get("gpub", BOARD).await.json();
    let may = left["my_permissions"].as_array().unwrap();
    assert!(!may.contains(&json!("space.deploy")), "{left}");
}

/// An offer from its making to its end: who hears of it and what they hear.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_offer_is_seen_by_its_account_alone() {
    let hub = with_board().await;
    let made = offer(&hub, "gown", "pub-plain").await;
    assert_eq!(made.outcome(), (200, None), "{}", made.json());
    let listed = hub.get("pub-plain", "/api/v1/offers").await.json();
    assert_eq!(listed, json!([made.json()]));
    let shown = listed[0].as_object().unwrap();
    let keys: Vec<&str> = shown.keys().map(String::as_str).collect();
    let mut want = ["space", "galaxy", "to_user", "by_user", "expires_at"];
    want.sort_unstable();
    let mut keys = keys;
    keys.sort_unstable();
    assert_eq!(keys, want);
    assert_eq!(shown["space"], "board");
    assert_eq!(shown["galaxy"], "analytics");
    assert_eq!(shown["by_user"], "gown");
    // It shows neither the space nor the galaxy.
    for path in [BOARD, ANALYTICS] {
        assert_eq!(hub.get("pub-plain", path).await.status, 404, "{path}");
    }

    // To every other account it is as where there is none, also to those who
    // may open the space and to the one who made the offer.
    for who in EVERYBODY.into_iter().filter(|who| *who != "pub-plain") {
        assert_eq!(hub.get(who, "/api/v1/offers").await.json(), json!([]));
        for act in ["accept", "decline"] {
            let at = |space: &str| format!("/api/v1/spaces/{space}/{act}");
            let answer = hub.post(who, &at("board"), json!({})).await;
            assert_eq!(answer.outcome(), (404, Some("offer.not_found")), "{who}");
            for space in ["nosuch", "No_Such"] {
                let missing = hub.post(who, &at(space), json!({})).await;
                same(&answer, &missing, &format!("{who}: {act} {space}"));
            }
        }
    }
    // One at a time; declined and withdrawn.
    let second = offer(&hub, "gown", "gmem").await;
    assert_eq!(second.outcome(), (409, Some("conflict.revision")));
    let declined = hub.post("pub-plain", DECLINE, json!({})).await;
    assert_eq!(declined.status, 204, "{}", declined.message());
    let after = hub.post("pub-plain", ACCEPT, json!({})).await;
    assert_eq!(after.outcome(), (404, Some("offer.not_found")));
    assert_eq!(offer(&hub, "gown", "gmem").await.status, 200);
    let token = hub.token("gown");
    let gone = hub.send(token, "DELETE", OFFER, None, None).await;
    assert_eq!(gone.status, 204, "{}", gone.message());
    let gone = hub.send(token, "DELETE", OFFER, None, None).await;
    assert_eq!(gone.outcome(), (404, Some("offer.not_found")));
    let kinds: Vec<String> = galaxy_events(&hub)
        .await
        .into_iter()
        .map(|(kind, _)| kind)
        .take(4)
        .collect();
    let want = [
        "space.offer_ended",
        "space.offered",
        "space.offer_ended",
        "space.offered",
    ];
    assert_eq!(kinds, want);

    // `offers` is no reserved word: a space of that name is offered as any
    // other.
    let made = hub.post("gown", SPACES, json!({"name": "offers"})).await;
    assert_eq!(made.outcome(), (201, None), "{}", made.json());
    let body = Some(json!({"to_user": "pub-plain"}));
    let path = format!("{SPACES}/offers/offer");
    let made = hub.send(token, "PUT", &path, None, body).await;
    assert_eq!(made.outcome(), (200, None), "{}", made.json());
    let taken = hub
        .post("pub-plain", "/api/v1/spaces/offers/accept", json!({}))
        .await;
    assert_eq!(taken.outcome(), (200, None), "{}", taken.json());
    assert_eq!(taken.json()["space"]["owner"], "pub-plain");
}

/// The new owner is told what came with the space, as far as the token reads
/// it: people of the galaxy set it up.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn who_accepts_a_space_is_told_what_stays() {
    let hub = with_board().await;
    let store = &hub.app.store;
    let board = stored(&hub, "board").await;
    let now = hub.app.now();
    let secret = SecretChange::Set {
        name: "API_KEY".to_owned(),
        key_id: "1".to_owned(),
        ciphertext: vec![1],
    };
    store.change_secret(board.id, &secret, now).await.unwrap();
    let mut chat = integration("chat");
    chat.kind = IntegrationKind::Service;
    store.insert_integration(&chat).await.unwrap();
    let gown = hub.id_of("gown").await;
    let attachment = Attachment {
        space_id: board.id,
        integration_id: chat.id,
        attached_as: AttachedAs::Service,
        attached_by: gown,
        attached_at: now,
    };
    store.put_attachment(&attachment).await.unwrap();
    let source = Source {
        space_id: board.id,
        created_at: now,
        updated_at: now,
        revision: 0,
        integration_id: chat.id,
        repository: "example/board".to_owned(),
        git_ref: "main".to_owned(),
        path: String::new(),
        set_by: gown,
        set_at: now,
        follow: false,
        tried_commit: None,
        tries: 0,
        tried_given_up: false,
        stopped_reason: None,
        poll_requested_at: None,
        early_polled_at: None,
    };
    store.put_source(&source).await.unwrap();
    let body = json!({
        "visibility": "private",
        "rules": [{"principal_kind": "user", "principal": "gmem", "role": "viewer"}],
    });
    let revision = stored(&hub, "board").await.revision;
    let access = format!("{BOARD}/access");
    let put = hub
        .change("gown", "PUT", &access, revision, Some(body))
        .await;
    assert_eq!(put.outcome(), (200, None), "{}", put.json());

    assert_eq!(offer(&hub, "gown", "pub-plain").await.status, 200);
    let accepted = hub.post("pub-plain", ACCEPT, json!({})).await;
    assert_eq!(accepted.outcome(), (200, None), "{}", accepted.json());
    let accepted = accepted.json();
    assert_eq!(accepted["space"]["owner"], "pub-plain");
    let stays = &accepted["stays"];
    assert_eq!(stays["secret_count"], 1, "{stays}");
    assert_eq!(stays["secrets"], json!(["API_KEY"]), "{stays}");
    assert_eq!(stays["attachments"].as_array().unwrap().len(), 1);
    assert_eq!(stays["has_source"], true);
    assert_eq!(stays["source"]["repository"], "example/board", "{stays}");
    // The rule of `gpub` was bound to the galaxy: it is gone.
    let rules = stays["rules"].as_array().unwrap();
    assert_eq!(rules.len(), 1, "{stays}");
    assert_eq!(rules[0]["principal"], "gmem");
    for (who, status) in [("gown", 404), ("gpub", 404), ("gmem", 200), ("adm", 200)] {
        assert_eq!(hub.get(who, BOARD).await.status, status, "{who}");
    }
    assert!(store.offer(board.id).await.unwrap().is_none());
    assert_eq!(galaxy_events(&hub).await[0].0, "space.owner_changed");
}

/// The offer ends with the right of who made it, and in time.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_offer_ends_with_its_time_and_its_maker() {
    let hub = with_board().await;
    let store = &hub.app.store;
    assert_eq!(offer(&hub, "gown", "pub-plain").await.status, 200);
    // Past its time: its account alone is told so.
    let board = stored(&hub, "board").await;
    let live = store.offer(board.id).await.unwrap().unwrap();
    store.delete_offer(board.id, None).await.unwrap();
    let mut old = live.clone();
    old.created_at -= 8 * 24 * 60 * MINUTE;
    old.expires_at = hub.app.now() - 1;
    store.put_offer(&old).await.unwrap();
    assert_eq!(
        hub.get("pub-plain", "/api/v1/offers").await.json(),
        json!([])
    );
    let late = hub.post("pub-plain", ACCEPT, json!({})).await;
    assert_eq!(late.outcome(), (409, Some("offer.expired")));
    let other = hub.post("gmem", ACCEPT, json!({})).await;
    assert_eq!(other.outcome(), (404, Some("offer.not_found")));
    // A new one takes its place, until its maker is no owner any more.
    assert_eq!(offer(&hub, "gown", "pub-plain").await.status, 200);
    let gpub = hub.id_of("gpub").await;
    hub.app
        .auth
        .put_galaxy_member(
            &hub.principal("adm").await,
            stored(&hub, "board").await.owner.galaxy().unwrap(),
            Member::User(gpub),
            "owner",
            hub.member_revision("user", "gpub").await,
        )
        .await
        .unwrap();
    let path = format!("{ANALYTICS}/members/user/gown");
    let revision = hub.member_revision("user", "gown").await;
    let left = hub.change("adm", "DELETE", &path, revision, None).await;
    assert!(left.status.is_success(), "{}", left.message());
    let answer = hub.post("pub-plain", ACCEPT, json!({})).await;
    assert_eq!(answer.outcome(), (404, Some("offer.not_found")));
    // Who may offer and holds little in the space is told that, and not
    // whether an account is there.
    let role = json!({
        "kind": "galaxy", "name": "mover", "space_role": "viewer",
        "permissions": ["galaxy.open", "galaxy.spaces.transfer"],
    });
    let made = hub.post("adm", "/api/v1/roles", role).await;
    assert_eq!(made.outcome(), (201, None), "{}", made.json());
    let path = format!("{ANALYTICS}/members/user/gmem");
    let revision = hub.member_revision("user", "gmem").await;
    let body = Some(json!({"role": "mover"}));
    let put = hub.change("adm", "PUT", &path, revision, body).await;
    assert!(put.status.is_success(), "{}", put.json());
    let there = offer(&hub, "gmem", "pub-plain").await;
    assert_eq!(there.outcome(), (403, Some("role.not_held")));
    same(&there, &offer(&hub, "gmem", "nobody").await, "the mover");
    // An account that is disabled is offered nothing.
    let id = hub.id_of("gmem").await;
    let mut user = store.user(id).await.unwrap().unwrap();
    user.disabled = true;
    store.update_user(&user).await.unwrap();
    let nobody = offer(&hub, "adm", "nobody").await;
    let disabled = offer(&hub, "adm", "gmem").await;
    assert_eq!(nobody.outcome(), (404, Some("request.not_found")));
    same(&nobody, &disabled, "a disabled account");
}

/// The token of the dashboard reads the spaces of a galaxy and the offers;
/// what it changes waits for its page.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_token_of_the_dashboard_moves_no_space() {
    let hub = with_board().await;
    let token = hub.dashboard("gown", MINUTE).await;
    for path in [SPACES, "/api/v1/offers"] {
        let answer = hub.send(&token, "GET", path, None, None).await;
        assert_eq!(answer.outcome(), (200, None), "{path}");
    }
    for (method, path, body) in [
        ("POST", SPACES, Some(json!({"name": "other"}))),
        ("PUT", OFFER, Some(json!({"to_user": "gmem"}))),
        ("DELETE", OFFER, None),
        ("POST", ACCEPT, Some(json!({}))),
    ] {
        let answer = hub.send(&token, method, path, None, body).await;
        assert_eq!(answer.status, 403, "{method} {path}: {}", answer.message());
    }
}

/// A review of a galaxy's space: what no account does there in person is
/// refused when it is prepared, and the words say that a bond ends.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_review_of_a_galaxys_space_says_what_ends() {
    let hub = with_board().await;
    let github = integration("github");
    hub.app.store.insert_integration(&github).await.unwrap();
    let gown = hub.dashboard("gown", MINUTE).await;
    let gpub = hub.dashboard("gpub", MINUTE).await;
    let prepare = async |token: &str, change: Value| {
        let body = json!({"space": "board", "return_to": "/", "changes": [change]});
        hub.send(token, "POST", "/api/v1/reviews", None, Some(body))
            .await
    };
    for change in [
        json!({"kind": "owner_approve", "state": "x"}),
        json!({"kind": "integration_attach", "integration": "github", "as": "viewer"}),
        json!({"kind": "integration_attach", "integration": "github", "as": "owner", "state": "x"}),
    ] {
        let refused = prepare(&gown, change.clone()).await;
        let want = (409, Some("space.galaxy_owned"));
        assert_eq!(refused.outcome(), want, "{change}: {}", refused.message());
    }
    let on = json!({"kind": "self_access", "enabled": true});
    let refused = prepare(&gpub, on.clone()).await;
    assert_eq!(refused.outcome(), (403, Some("auth.forbidden")));
    let made = prepare(&gown, on).await;
    assert_eq!(made.outcome(), (201, None), "{}", made.json());

    // What the person is shown is stored with the review.
    let words = async |made: Value| {
        let id = made["id"].as_str().unwrap();
        let review = hub.app.store.review(id).await.unwrap();
        format!("{:?}", review.unwrap())
    };
    let access = |who: &str| {
        json!({"kind": "access", "visibility": "private", "rules": [
            {"principal_kind": "user", "principal": who, "role": "viewer"},
        ]})
    };
    let made = prepare(&gown, access("gpub")).await;
    assert_eq!(made.outcome(), (201, None), "{}", made.json());
    let said = words(made.json()).await;
    assert!(said.contains("as a member of the galaxy ends"), "{said}");
    let made = prepare(&gown, access("gmem")).await;
    assert_eq!(made.outcome(), (201, None), "{}", made.json());
    let said = words(made.json()).await;
    assert!(!said.contains("as a member of the galaxy ends"), "{said}");
}

/// A node of the release before galaxies would serve a galaxy's space
/// wrongly: none is made or moved in while one is alive.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_mixed_cluster_takes_no_space_in() {
    let hub = with_board().await;
    personal(&hub, "gpub", "desk").await;
    let node = NewMember {
        id: NodeId("old-node-id".to_owned()),
        name: "old-node".to_owned(),
        release: Release {
            text: "test".to_owned(),
            serial: 1,
        },
        platform: "test".to_owned(),
        fingerprints: std::collections::BTreeMap::new(),
        host: HostMark {
            boot_id: "test".to_owned(),
            lock_dev: 0,
            lock_ino: 0,
            pid: std::process::id(),
            process_started: 0,
        },
        proof: "test".to_owned(),
    };
    let rule = JoinRule {
        node_timeout: std::time::Duration::from_secs(30),
        succeeds: None,
    };
    hub.app.store.join_member(&node, &rule).await.unwrap();
    let adopt = format!("{SPACES}/desk/adopt");
    for who in ["gpub", "adm"] {
        for (path, body) in [(SPACES, json!({"name": "new"})), (&adopt, json!({}))] {
            let refused = hub.post(who, path, body).await;
            let want = (409, Some("galaxy.cluster_mixed"));
            assert_eq!(refused.outcome(), want, "{who}: {path}");
            // The names of the nodes are for who reads the server's state.
            let named = refused.message().contains("old-node");
            assert_eq!(named, who == "adm", "{}", refused.message());
        }
    }
    let found = hub.app.store.space_by_name("new").await.unwrap();
    assert!(found.is_none());
    assert!(stored(&hub, "desk").await.owner.galaxy().is_none());
    // Out of the galaxy a space may go.
    assert_eq!(offer(&hub, "gown", "pub-plain").await.status, 200);
}
