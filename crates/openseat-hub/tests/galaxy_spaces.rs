//! The spaces of a galaxy over the API (GX2; design `galaxies.md`, part A
//! §4 and §7): who makes, moves and offers them, what the account that owns a
//! space does in person, and what nobody else learns.

mod common;
#[path = "common/galaxy_world.rs"]
mod galaxy_world;

use galaxy_world::{ANALYTICS, Answer, HERE, Hub, MINUTE, world};
use openseat_hub::api::route_table::table;
use openseat_store::conformance::integrations::{connection, integration};
use openseat_store::model::{
    Attachment, Deployment, DeploymentState, HostMark, JoinRule, NewMember, NodeId, Owner,
    Principal as Member, Release, SecretChange, Source, Space, SpaceKind,
};
use openseat_store::repo::{
    AccessRepo, DeploymentRepo, EventRepo, GalaxyRepo, IntegrationRepo, MemberRepo, ReviewRepo,
    SpaceRepo, UserRepo,
};
use openseat_store::testing_galaxies;
use openseat_types::api::hub_socket::AttachedAs;
use openseat_types::api::integrations::IntegrationKind;
use openseat_types::id::{BundleId, DeploymentId};

use serde_json::{Value, json};
use std::sync::Arc;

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
    // The space is told of in its galaxy.
    hub.app.events.flush().await;
    let first = galaxy_events(&hub).await;
    let made = first.iter().filter(|(kind, _)| kind == "space.created");
    let made: Vec<&str> = made.map(|(_, d)| d["name"].as_str().unwrap()).collect();
    assert!(!made.is_empty() && !made.contains(&"desk"), "{first:?}");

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
    // It was attached as the owner's while an account owned the space: a
    // move refuses such a space, so this is written past it.
    let (board, gown) = (stored(&hub, "board").await, hub.id_of("gown").await);
    let attachment = Attachment {
        space_id: board.id,
        integration_id: github.id,
        attached_as: AttachedAs::Owner,
        attached_by: gown,
        attached_at: hub.app.now(),
    };
    testing_galaxies::write_owners(store, board.id, Some(gown), None)
        .await
        .unwrap();
    store
        .put_attachment(&attachment, Owner::User(gown))
        .await
        .unwrap();
    let analytics = board.owner.galaxy().unwrap();
    testing_galaxies::give_to_galaxy(store, board.id, analytics)
        .await
        .unwrap();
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
            (_, true) => vec![Some(json!({"as": "owner", "state": "x"}))],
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

/// A galaxy has no account to act for it: an integration for the viewers of
/// its space is attached and detached by who may deploy there, signed in in
/// person a moment ago. Of a personal space it stays its owner's own.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn who_deploys_attaches_for_the_viewers_of_a_galaxys_space() {
    let hub = with_board().await;
    let store = &hub.app.store;
    let github = integration("github");
    store.insert_integration(&github).await.unwrap();
    let mut chat = integration("chat");
    chat.kind = IntegrationKind::Service;
    store.insert_integration(&chat).await.unwrap();
    let board = stored(&hub, "board").await.id;
    let attached = async || store.attachment(board, github.id).await.unwrap();
    let act = async |token: &str, method: &str, space: &str, name: &str| {
        let path = format!("/api/v1/spaces/{space}/integrations/{name}");
        let body = (method == "PUT").then(|| json!({"as": "viewer"}));
        hub.send(token, method, &path, None, body).await
    };
    // The first round has nothing attached, the second has.
    for method in ["PUT", "DELETE"] {
        for who in ["gmem", "vwr"] {
            let refused = act(hub.token(who), method, "board", "github").await;
            assert_eq!(refused.outcome().0, 403, "{who}");
            assert!(refused.message().contains("`space.deploy`"), "{who}");
        }
        for who in ["pub-plain", "mgr"] {
            let hidden = act(hub.token(who), method, "board", "github").await;
            let missing = act(hub.token(who), method, "nosuch", "github").await;
            assert_eq!(hidden.status, 404, "{who}");
            assert_eq!(hidden.outcome(), missing.outcome());
            let said = hidden.message().replace("board", "nosuch");
            assert_eq!(said, missing.message());
        }
        // The account may, and the token does not say so.
        let token = narrow(&hub, "gown", &["space.open", "space.settings.edit"]).await;
        let refused = act(&token, method, "board", "github").await;
        assert_eq!(refused.outcome(), (403, Some("auth.forbidden")));
        // A token that was made by a token is no person who signed in.
        let token = narrow(&hub, "gown", &["space.open", "space.deploy"]).await;
        let refused = act(&token, method, "board", "github").await;
        let want = (403, Some("auth.recent_signin_required"));
        assert_eq!(refused.outcome(), want, "{}", refused.message());
        assert_eq!(attached().await.is_some(), method == "DELETE");
        if method == "PUT" {
            let refused = act(hub.token("gown"), "PUT", "board", "chat").await;
            assert_eq!(refused.outcome().1, Some("integration.kind_mismatch"));
            let done = act(hub.token("gpub"), "PUT", "board", "github").await;
            assert_eq!(done.outcome(), (200, None), "{}", done.json());
        }
    }
    for who in ["gpub", "gadm", "gown", "adm"] {
        let done = act(hub.token(who), "PUT", "board", "github").await;
        assert_eq!(done.outcome(), (200, None), "{who}: {}", done.json());
        let now = attached().await.expect("attached");
        let by = hub.id_of(who).await;
        assert_eq!((now.attached_as, now.attached_by), (AttachedAs::Viewer, by));
        let done = act(hub.token(who), "DELETE", "board", "github").await;
        assert_eq!(done.status, 204, "{who}");
        assert!(attached().await.is_none(), "{who}");
        hub.app.events.flush().await;
        let events = store.list_events(Some(board), None, 100).await.unwrap();
        for kind in ["integration.attached", "integration.detached"] {
            let last = events.iter().filter(|e| e.kind == kind);
            let last = last.max_by_key(|e| e.created_at).expect(kind);
            assert_eq!(last.actor_id, Some(by), "{who}: {kind}");
            assert_eq!(last.detail["as"], "viewer", "{who}: {kind}");
        }
    }

    // A personal space: who deploys there by a rule does not, nor does an
    // administrator.
    personal(&hub, "gpub", "desk").await;
    let revision = stored(&hub, "desk").await.revision;
    let rules = json!({"visibility": "private", "rules": [
        {"principal_kind": "user", "principal": "gown", "role": "owner"},
    ]});
    let access = "/api/v1/spaces/desk/access";
    let put = hub
        .change("gpub", "PUT", access, revision, Some(rules))
        .await;
    assert_eq!(put.outcome(), (200, None), "{}", put.json());
    for method in ["PUT", "DELETE"] {
        for who in ["gown", "adm"] {
            let refused = act(hub.token(who), method, "desk", "github").await;
            assert_eq!(refused.outcome(), (403, Some("auth.forbidden")), "{who}");
            assert!(refused.message().contains("owner"), "{}", refused.message());
        }
        let done = act(hub.token("gpub"), method, "desk", "github").await;
        assert!(done.status.is_success(), "{method}");
    }
}

/// The space goes to another owner after the request read it, and before it
/// is written: nothing is attached or detached on the word of before, and
/// who may still open the space is told what happened.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_move_while_an_integration_is_attached_or_detached() {
    let hub = with_board().await;
    let store = &hub.app.store;
    let github = integration("github");
    store.insert_integration(&github).await.unwrap();
    let analytics = stored(&hub, "board").await.owner;
    let (gpub, plain) = (hub.id_of("gpub").await, hub.id_of("pub-plain").await);
    let account = store.user(gpub).await.unwrap().unwrap();
    store
        .put_connection(&connection(&account, &github))
        .await
        .unwrap();
    personal(&hub, "gpub", "desk").await;
    let mut desk = stored(&hub, "desk").await;
    desk.kind = SpaceKind::Job;
    store.update_space(&desk).await.unwrap();
    let state = hub.get("gpub", "/api/v1/spaces/desk").await.json();
    let state = state["owner_approval"]["current_state"].clone();
    let another = (409, Some("conflict.revision"));
    let owned = (409, Some("space.galaxy_owned"));
    let hidden = (404, Some("request.not_found"));
    let (person, other) = (Owner::User(gpub), Owner::User(plain));
    let viewer = json!({"as": "viewer"});
    let owner = json!({"as": "owner", "state": state});
    for (who, space, from, to, body, want) in [
        ("gpub", "desk", person, analytics, Some(&owner), owned),
        ("gpub", "desk", person, analytics, Some(&viewer), another),
        ("gpub", "desk", person, analytics, None, another),
        ("adm", "board", analytics, other, Some(&viewer), another),
        ("adm", "board", analytics, other, None, another),
        // Who may not open it any more learns nothing of it.
        ("gpub", "board", analytics, other, Some(&viewer), hidden),
        ("gpub", "board", analytics, other, None, hidden),
    ] {
        let what = format!("{who}: {space}: {body:?}");
        let id = stored(&hub, space).await.id;
        testing_galaxies::write_owners(store, id, from.user(), from.galaxy())
            .await
            .unwrap();
        let path = format!("/api/v1/spaces/{space}/integrations/github");
        let method = if body.is_some() { "PUT" } else { "DELETE" };
        if body.is_none() {
            let put = hub.send(hub.token(who), "PUT", &path, None, Some(viewer.clone()));
            assert_eq!(put.await.outcome(), (200, None), "{what}");
        }
        let before = store.attachments(id).await.unwrap();
        let act = hub.send(hub.token(who), method, &path, None, body.cloned());
        let refused = testing_galaxies::gone_meanwhile(store, id, to, act)
            .await
            .unwrap();
        assert_eq!(refused.outcome(), want, "{what}: {}", refused.message());
        assert!(!refused.message().contains("follow"), "{what}");
        assert_eq!(store.attachments(id).await.unwrap(), before, "{what}");
        if want == hidden {
            let path = "/api/v1/spaces/nosuch/integrations/github";
            let missing = hub.send(hub.token(who), method, path, None, body.cloned());
            assert_eq!(refused.message(), missing.await.message(), "{what}");
        }
        if body.is_none() {
            store.delete_attachment(id, github.id, to).await.unwrap();
        }
    }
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

/// A space where an integration acts as its owner stays that person's until
/// it is detached: the galaxy has no account to act as (GX-19).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_owner_attachment_stops_a_move_into_a_galaxy() {
    let hub = world().await;
    let store = &hub.app.store;
    personal(&hub, "gpub", "desk").await;
    let github = integration("github");
    store.insert_integration(&github).await.unwrap();
    let desk = stored(&hub, "desk").await;
    let attachment = Attachment {
        space_id: desk.id,
        integration_id: github.id,
        attached_as: AttachedAs::Owner,
        attached_by: hub.id_of("gpub").await,
        attached_at: hub.app.now(),
    };
    store.put_attachment(&attachment, desk.owner).await.unwrap();
    let before = stored(&hub, "desk").await;
    let adopt = async || {
        hub.post("gpub", &format!("{SPACES}/desk/adopt"), json!({}))
            .await
    };
    let refused = adopt().await;
    assert_eq!(refused.outcome(), (409, Some("galaxy.owner_attachment")));
    let said = refused.message();
    assert!(said.contains("github"), "{said}");
    assert_eq!(stored(&hub, "desk").await, before);
    let kept = store.attachment(desk.id, github.id).await.unwrap();
    assert_eq!(kept, Some(attachment));
    assert!(
        galaxy_events(&hub)
            .await
            .iter()
            .all(|(kind, _)| kind != "space.owner_changed")
    );
    store
        .delete_attachment(desk.id, github.id, desk.owner)
        .await
        .unwrap();
    let moved = adopt().await;
    assert_eq!(moved.outcome(), (200, None), "{}", moved.json());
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

/// Why each may use a space, as `GET /access` lists it: whoever reads the
/// access is told of the rules; the members of the galaxy are told only to
/// who may open it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_sources_of_a_spaces_access() {
    let hub = with_board().await;
    let path = format!("{BOARD}/access");
    let revision = stored(&hub, "board").await.revision;
    let body = json!({"visibility": "all_users", "rules": [
        {"principal_kind": "group", "principal": "team", "role": "viewer"},
        {"principal_kind": "user", "principal": "pub-plain", "role": "owner"},
    ]});
    let put = hub.change("gown", "PUT", &path, revision, Some(body)).await;
    assert_eq!(put.outcome(), (200, None), "{}", put.json());
    let rule = |source: &str, kind: &str, name: &str, role: &str| json!({"source": source, "principal_kind": kind, "principal": name, "space_role": role});
    let holders = |role: &str, gives: &str| json!({"source": "galaxy_role", "galaxy_role": role, "holders": 1, "space_role": gives});
    let team = rule("rule", "group", "team", "viewer");
    let plain = rule("rule", "user", "pub-plain", "owner");
    let maker = rule("bound_rule", "user", "gpub", "collaborator");
    let everyone =
        json!({"source": "visibility", "visibility": "all_users", "space_role": "viewer"});
    let all = json!([
        plain,
        team,
        maker,
        holders("admin", "owner"),
        holders("member", "viewer"),
        holders("owner", "owner"),
        holders("publisher", "viewer"),
        {"source": "group", "group": "team", "galaxy_role": "member", "space_role": "viewer"},
        everyone,
    ]);
    assert_eq!(put.json()["sources"], all);
    // An administrator opens every galaxy; a member may open this one.
    for who in ["adm", "gown", "gadm"] {
        let read = hub.get(who, &path).await.json();
        assert_eq!(read["sources"], all, "{who}");
    }

    // The owner by a rule is no member: the rules and the visibility.
    let outside = json!([plain, team, maker, everyone]);
    let read = hub.get("pub-plain", &path).await.json();
    assert_eq!(read["sources"], outside);
    for word in ["gown", "gadm", "gmem", "galaxy_role", "holders"] {
        assert!(!read.to_string().contains(word), "{word}: {read}");
    }
    // Nor does a token that gives nothing in the galaxy.
    let token = narrow(&hub, "gown", &["space.open", "space.access.read"]).await;
    let read = hub.send(&token, "GET", &path, None, None).await.json();
    assert_eq!(read["sources"], outside);
    // The space says what one may do in its galaxy, in the same way.
    let mine = |space: &Value| space["my_galaxy_permissions"].clone();
    let space = hub.get("gmem", BOARD).await.json();
    assert_eq!(mine(&space), json!(["galaxy.open"]), "{space}");
    let space = hub.get("pub-plain", BOARD).await.json();
    assert_eq!(space["galaxy"], "analytics");
    assert!(mine(&space).is_null(), "{space}");
    let space = hub.send(&token, "GET", BOARD, None, None).await.json();
    assert!(mine(&space).is_null(), "{space}");

    // The maker leaves: the rule stays and counts for nobody, which only who
    // may know the members is told.
    let member = format!("{ANALYTICS}/members/user/gpub");
    let revision = hub.member_revision("user", "gpub").await;
    let left = hub.change("gown", "DELETE", &member, revision, None).await;
    assert!(left.status.is_success(), "{}", left.message());
    let mut asleep = maker.clone();
    asleep["asleep"] = json!(true);
    let read = hub.get("gown", &path).await.json();
    assert_eq!(read["sources"][2], asleep, "{read}");
    assert!(!read["sources"].to_string().contains("publisher"), "{read}");
    let read = hub.get("pub-plain", &path).await.json();
    assert_eq!(read["sources"], outside);

    // A personal space has rules alone, and a private one no visibility.
    personal(&hub, "pub-plain", "desk").await;
    let path = "/api/v1/spaces/desk/access";
    let read = hub.get("pub-plain", path).await.json();
    assert!(read.get("sources").is_none(), "{read}");
    let body = json!({"visibility": "private", "rules": [
        {"principal_kind": "user", "principal": "gmem", "role": "viewer"},
    ]});
    let put = hub.change("pub-plain", "PUT", path, 1, Some(body)).await;
    let want = json!([rule("rule", "user", "gmem", "viewer")]);
    assert_eq!(put.json()["sources"], want, "{}", put.json());
    assert!(mine(&hub.get("pub-plain", "/api/v1/spaces/desk").await.json()).is_null());
}

/// The sources say no more than people have: who is disabled, whose galaxy role
/// gives nothing in a space, and a member through a group alone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_sources_say_no_more_than_people_have() {
    let hub = with_board().await;
    let path = format!("{BOARD}/access");
    let revision = stored(&hub, "board").await.revision;
    let owner = |name: &str| json!({"principal_kind": "user", "principal": name, "role": "owner"});
    // A group with the name of an account, which is disabled below.
    let body = json!({"name": "pub-plain", "members": ["gmem"]});
    let made = hub.post("adm", "/api/v1/groups", body).await;
    assert_eq!(made.outcome(), (201, None), "{}", made.json());
    let group = json!({"principal_kind": "group", "principal": "pub-plain", "role": "viewer"});
    let rules = json!([owner("adm"), owner("pub-plain"), owner("vwr"), group]);
    let body = json!({"visibility": "public", "rules": rules});
    let put = hub.change("gown", "PUT", &path, revision, Some(body)).await;
    assert_eq!(put.outcome(), (200, None), "{}", put.json());
    let sources = async |token: &str| {
        let read = hub.send(token, "GET", &path, None, None).await;
        assert_eq!(read.outcome(), (200, None), "{}", read.json());
        read.json()["sources"].as_array().unwrap().clone()
    };
    let gown = hub.token("gown");
    let of = |all: &[Value], field: &str, name: &str| {
        let found = all.iter().find(|s| s[field] == name);
        found.cloned().unwrap_or(Value::Null)
    };
    let all = sources(gown).await;
    let public = json!({"source": "visibility", "visibility": "public", "space_role": "viewer"});
    assert_eq!(all.last(), Some(&public));

    // The rule says `owner`; the server role of the account keeps it from more
    // than a viewer may.
    assert_eq!(of(&all, "principal", "vwr")["space_role"], "owner");
    let mine = hub.get("vwr", BOARD).await.json()["my_permissions"].to_string();
    assert!(mine.contains("space.open"), "{mine}");
    assert!(!mine.contains("space.deploy"), "{mine}");

    // An administrator who is no member opens every galaxy, on the dashboard
    // only after a fresh sign-in.
    let fresh = sources(&hub.dashboard("adm", MINUTE).await).await;
    assert_eq!(of(&fresh, "galaxy_role", "owner")["holders"], 1);
    let stale = sources(&hub.dashboard("adm", 40 * MINUTE).await).await;
    assert_eq!(of(&stale, "principal", "adm")["space_role"], "owner");
    assert_eq!(of(&stale, "galaxy_role", "owner"), Value::Null);

    // A galaxy role of this Hub that gives no role in the spaces.
    let role = json!({"kind": "galaxy", "name": "watcher", "permissions": ["galaxy.open"]});
    let made = hub.post("adm", "/api/v1/roles", role).await;
    assert_eq!(made.outcome(), (201, None), "{}", made.json());
    let member = format!("{ANALYTICS}/members/user/gmem");
    let revision = hub.member_revision("user", "gmem").await;
    let body = Some(json!({"role": "watcher"}));
    let put = hub.change("adm", "PUT", &member, revision, body).await;
    assert_eq!(put.outcome(), (200, None), "{}", put.json());
    let all = sources(gown).await;
    assert_eq!(of(&all, "galaxy_role", "watcher"), Value::Null);
    let member = all.iter().find(|s| s["galaxy_role"] == "member");
    assert_eq!(member.unwrap()["source"], "group", "{all:?}");

    // The maker is a member through a group alone: the rule counts.
    let member = format!("{ANALYTICS}/members/user/gpub");
    let revision = hub.member_revision("user", "gpub").await;
    let left = hub.change("gown", "DELETE", &member, revision, None).await;
    assert!(left.status.is_success(), "{}", left.message());
    let bound = async || {
        let all = sources(gown).await;
        let found = all.iter().find(|s| s["source"] == "bound_rule");
        found.expect("the bound rule").clone()
    };
    assert_eq!(bound().await["asleep"], true);
    let group = "/api/v1/groups/team";
    let revision = hub.get("adm", group).await.json()["revision"].as_i64();
    let body = Some(json!({"name": "team", "members": ["vwr", "gpub"]}));
    let put = hub
        .change("adm", "PUT", group, revision.unwrap(), body)
        .await;
    assert_eq!(put.outcome(), (200, None), "{}", put.json());
    assert!(bound().await["asleep"].is_null());

    // Who is disabled has nothing: their rules say so, and they hold no role.
    for name in ["gadm", "gpub", "pub-plain"] {
        let revision = hub.app.store.user_by_name(name).await.unwrap();
        let revision = revision.unwrap().revision;
        let path = format!("/api/v1/users/{name}");
        let off = Some(json!({"disabled": true}));
        let done = hub.change("adm", "PATCH", &path, revision, off).await;
        assert_eq!(done.outcome(), (200, None), "{}", done.json());
    }
    let all = sources(gown).await;
    assert_eq!(of(&all, "principal", "pub-plain")["disabled"], true);
    assert_eq!(of(&all, "principal", "gpub")["disabled"], true);
    assert!(of(&all, "principal", "vwr")["disabled"].is_null());
    let group = of(&all, "principal_kind", "group");
    assert_eq!(group["principal"], "pub-plain");
    assert!(group["disabled"].is_null(), "{group}");
    assert_eq!(of(&all, "galaxy_role", "admin"), Value::Null);
    assert_eq!(of(&all, "galaxy_role", "owner")["holders"], 1);
}

/// The offers of a galaxy's spaces, to whoever may give its spaces away:
/// those that stand, of the spaces that the caller may open.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_offers_that_a_galaxy_made() {
    let hub = with_board().await;
    let path = format!("{ANALYTICS}/offers");
    let listed = async |who: &str| hub.get(who, &path).await;
    assert_eq!(listed("gown").await.json(), json!([]));
    // A space called `offers` is there beside the list.
    let made = hub.post("gown", SPACES, json!({"name": "offers"})).await;
    assert_eq!(made.outcome(), (201, None), "{}", made.json());
    let first = offer(&hub, "gown", "pub-plain").await.json();
    let body = Some(json!({"to_user": "gmem"}));
    let other = format!("{SPACES}/offers/offer");
    let second = hub.send(hub.token("gadm"), "PUT", &other, None, body).await;
    assert_eq!(second.outcome(), (200, None), "{}", second.json());
    let both = json!([first, second.json()]);
    for who in ["adm", "gown", "gadm"] {
        assert_eq!(listed(who).await.json(), both, "{who}");
    }
    let space = hub.get("gown", "/api/v1/spaces/offers").await;
    assert_eq!(space.json()["name"], "offers");
    // A member without the power is told so, also the one that a space is
    // offered to; for the rest there is no such galaxy.
    for who in ["gpub", "gmem", "vwr"] {
        let answer = listed(who).await;
        assert_eq!(answer.outcome(), (403, Some("auth.forbidden")), "{who}");
    }
    for who in ["mgr", "pub-plain"] {
        let answer = listed(who).await;
        assert_eq!(answer.outcome(), (404, Some("galaxy.not_found")), "{who}");
        let missing = hub.get(who, "/api/v1/galaxies/nosuch/offers").await;
        same(&missing, &answer, who);
    }
    // Of another galaxy, none.
    let finance = hub.get("adm2", "/api/v1/galaxies/finance/offers").await;
    assert_eq!(finance.json(), json!([]));
    // Who may give away and opens no space is told of none.
    let role = json!({
        "kind": "galaxy", "name": "blind",
        "permissions": ["galaxy.open", "galaxy.spaces.transfer"],
    });
    let made = hub.post("adm", "/api/v1/roles", role).await;
    assert_eq!(made.outcome(), (201, None), "{}", made.json());
    let hold = async |who: &str, role: &str| {
        let member = format!("{ANALYTICS}/members/user/{who}");
        let revision = hub.member_revision("user", who).await;
        let body = Some(json!({"role": role}));
        let put = hub.change("adm", "PUT", &member, revision, body).await;
        assert!(put.status.is_success(), "{}", put.json());
    };
    hold("gmem", "blind").await;
    let blind = listed("gmem").await;
    assert_eq!(blind.outcome(), (200, None), "{}", blind.json());
    assert_eq!(blind.json(), json!([]));
    // The word `read` gives no power to change the galaxy, nor what hangs on
    // it.
    let token = narrow(&hub, "gown", &["read"]).await;
    let read = hub.send(&token, "GET", &path, None, None).await;
    assert_eq!(read.outcome(), (403, Some("auth.forbidden")));
    // One whose maker may not make it any more does not stand.
    hold("gadm", "member").await;
    assert_eq!(listed("gown").await.json(), json!([first]));
    hold("gadm", "admin").await;
    assert_eq!(listed("gown").await.json(), both);
    // Nor does one that is withdrawn, or past its time.
    let token = hub.token("gown");
    let gone = hub.send(token, "DELETE", &other, None, None).await;
    assert_eq!(gone.status, 204, "{}", gone.message());
    assert_eq!(listed("gown").await.json(), json!([first]));
    let store = &hub.app.store;
    let board = stored(&hub, "board").await;
    let mut old = store.offer(board.id).await.unwrap().unwrap();
    store.delete_offer(board.id, None).await.unwrap();
    old.created_at -= 8 * 24 * 60 * MINUTE;
    old.expires_at = hub.app.now() - 1;
    store.put_offer(&old).await.unwrap();
    assert_eq!(listed("gown").await.json(), json!([]));
}

/// An offer from its making to its end: who hears of it and what they hear.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_offer_is_seen_by_its_account_alone() {
    let hub = with_board().await;
    let secret = SecretChange::Set {
        name: "API_KEY".to_owned(),
        key_id: "1".to_owned(),
        ciphertext: vec![1],
    };
    let board = stored(&hub, "board").await;
    let changed = hub
        .app
        .store
        .change_secret(board.id, &secret, hub.app.now());
    changed.await.unwrap();
    let made = offer(&hub, "gown", "pub-plain").await;
    assert_eq!(made.outcome(), (200, None), "{}", made.json());
    // Its account is told how much comes with the space; the galaxy's side
    // knows, and is not.
    let mut listed = hub.get("pub-plain", "/api/v1/offers").await.json();
    let shown = listed[0].as_object_mut().unwrap();
    for (count, want) in [
        ("secret_count", json!(1)),
        ("attachment_count", json!(0)),
        // The rule of its maker is bound to the galaxy and ends.
        ("rule_count", json!(0)),
        ("has_source", json!(false)),
    ] {
        assert_eq!(shown.remove(count), Some(want), "{count}");
    }
    assert_eq!(listed, json!([made.json()]));
    let shown = listed[0].as_object().unwrap();
    let keys: Vec<&String> = shown.keys().collect();
    let want = ["by_user", "expires_at", "galaxy", "space", "to_user"];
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
    store
        .put_attachment(&attachment, board.owner)
        .await
        .unwrap();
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
    let listed = hub.get("pub-plain", "/api/v1/offers").await.json();
    let counts = ["secret_count", "attachment_count", "rule_count"];
    assert_eq!(counts.map(|count| listed[0][count].clone()), [1, 1, 1]);
    assert_eq!(listed[0]["has_source"], true);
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

/// Who opens the space, as the proxy decides it for a token of the account.
async fn opens(hub: &Hub, who: &str, space: &Space) -> bool {
    use openseat_store::repo::AddressRepo;
    use openseat_types::ports::{AccessDecision, Place, TokenValue, Visitor};
    let addresses = hub.app.store.addresses_of_space(space.id).await.unwrap();
    let at = Place {
        space_id: space.id,
        address_id: addresses[0].id,
    };
    let decider = hub.app.auth.decider();
    let token = TokenValue::new(hub.token(who));
    let viewer = decider.token(&token).await.expect("the token is known");
    match decider.may_open(Visitor::Viewer(&viewer), at).await {
        AccessDecision::Allow => true,
        AccessDecision::Deny => false,
        AccessDecision::Unavailable => panic!("no decision for {who}"),
    }
}

/// [`with_board`] on a Hub whose cache of who opens a space forgets nothing
/// by itself during the test.
async fn with_board_and_a_slow_cache() -> Hub {
    let hub = Hub::start_with("", |config| {
        config.access.cache_ttl = openseat_types::units::Duration::from_secs(3600);
        config.access.max_stale = config.access.cache_ttl;
    })
    .await;
    let hub = galaxy_world::world_on(hub).await;
    let made = hub.post("gpub", SPACES, json!({"name": "board"})).await;
    assert_eq!(made.outcome(), (201, None), "{}", made.json());
    hub
}

/// The proxy decides on the new owner from the moment a move is answered,
/// in both directions.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_proxy_decides_on_the_new_owner_after_a_move() {
    let hub = with_board_and_a_slow_cache().await;
    let board = stored(&hub, "board").await;
    assert_eq!(offer(&hub, "gown", "pub-plain").await.status, 200);
    let who = ["gmem", "pub-plain"];
    let decided = async |space: &Space| {
        let mut all = Vec::new();
        for who in who {
            all.push(opens(&hub, who, space).await);
        }
        all
    };
    assert_eq!(decided(&board).await, [true, false]);
    let accepted = hub.post("pub-plain", ACCEPT, json!({})).await;
    assert_eq!(accepted.outcome(), (200, None), "{}", accepted.json());
    assert_eq!(decided(&board).await, [false, true]);

    personal(&hub, "gpub", "desk").await;
    let desk = stored(&hub, "desk").await;
    assert_eq!(decided(&desk).await, [false, false]);
    let adopt = format!("{SPACES}/desk/adopt");
    let adopted = hub.post("gpub", &adopt, json!({})).await;
    assert_eq!(adopted.outcome(), (200, None), "{}", adopted.json());
    assert_eq!(decided(&desk).await, [true, false]);
}

/// The client goes away while the move waits for the database. The move goes
/// on, and the proxy decides on the new owner all the same.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_proxy_decides_on_the_new_owner_when_the_client_went_away() {
    use std::time::Duration;
    let hub = Arc::new(with_board_and_a_slow_cache().await);
    let board = stored(&hub, "board").await;
    assert_eq!(offer(&hub, "gown", "pub-plain").await.status, 200);
    let moved = async || stored(&hub, "board").await.owner.user().is_some();
    // A request that did not come as far as the move is made again, with
    // more time.
    for wait in [300, 1_000, 3_000, 10_000] {
        let store = &hub.app.store;
        let held = testing_galaxies::hold_space(store, board.id).await.unwrap();
        let request = tokio::spawn({
            let hub = Arc::clone(&hub);
            async move { hub.post("pub-plain", ACCEPT, json!({})).await }
        });
        tokio::time::sleep(Duration::from_millis(wait)).await;
        assert!(opens(&hub, "gmem", &board).await);
        assert!(!request.is_finished(), "the move did not wait");
        request.abort();
        assert!(request.await.unwrap_err().is_cancelled());
        drop(held);
        for _ in 0..100 {
            if moved().await {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        if moved().await {
            break;
        }
    }
    assert!(moved().await, "the move ended with its request");
    for _ in 0..100 {
        if !opens(&hub, "gmem", &board).await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("the proxy still decides on the galaxy");
}

/// A deployment of the space in progress, as another node drives it.
async fn deploying(hub: &Hub, space: &Space, bundle: Option<BundleId>) -> Deployment {
    let now = hub.app.now();
    let row = Deployment {
        id: DeploymentId::new(),
        created_at: now,
        updated_at: now,
        revision: 1,
        space_id: space.id,
        bundle_id: bundle,
        foreign_bundle_id: None,
        keep_settings: false,
        user_id: hub.id_of("gown").await,
        state: DeploymentState::Restoring,
        error_code: None,
        fault: None,
        version_id: None,
        finished_at: None,
        node_id: hub.app.deployer.config().node_id.clone(),
        run_id: None,
        source: None,
        trigger: Default::default(),
    };
    hub.app.store.lock_space(&row).await.unwrap();
    row
}

/// The Hub does not know what a move that answers an error left: what it
/// kept of the space is read again also then.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_move_that_answers_an_error_leaves_nothing_cached() {
    let hub = with_board_and_a_slow_cache().await;
    let board = stored(&hub, "board").await;
    let access = format!("{BOARD}/access");
    let body = json!({
        "visibility": "private",
        "rules": [{"principal_kind": "user", "principal": "pub-plain", "role": "viewer"}],
    });
    let put = hub
        .change("gown", "PUT", &access, board.revision, Some(body))
        .await;
    assert_eq!(put.outcome(), (200, None), "{}", put.json());
    assert_eq!(offer(&hub, "gown", "pub-plain").await.status, 200);
    deploying(&hub, &board, None).await;
    assert!(opens(&hub, "pub-plain", &board).await);
    // Another writer took the rule away.
    let store = &hub.app.store;
    let gone = testing_galaxies::remove_viewers(store, board.id);
    gone.await.unwrap();
    assert!(opens(&hub, "pub-plain", &board).await, "it is cached");
    let refused = hub.post("pub-plain", ACCEPT, json!({})).await;
    assert_eq!(refused.outcome(), (409, Some("deploy.in_progress")));
    assert!(!opens(&hub, "pub-plain", &board).await);
}

/// The event of a move says where the request came from.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_event_of_a_move_has_the_address_of_the_request() {
    let hub = with_board().await;
    assert_eq!(offer(&hub, "gown", "pub-plain").await.status, 200);
    let accepted = hub.post("pub-plain", ACCEPT, json!({})).await;
    assert_eq!(accepted.outcome(), (200, None), "{}", accepted.json());
    let adopt = format!("{SPACES}/board/adopt");
    let team = json!({"role": "publisher"});
    let path = format!("{ANALYTICS}/members/user/pub-plain");
    let joined = hub.change("gown", "PUT", &path, 0, Some(team)).await;
    assert!(joined.status.is_success(), "{}", joined.json());
    let adopted = hub.post("pub-plain", &adopt, json!({})).await;
    assert_eq!(adopted.outcome(), (200, None), "{}", adopted.json());
    let board = stored(&hub, "board").await;
    let store = &hub.app.store;
    let events = store.list_events(Some(board.id), None, 100).await.unwrap();
    let from: Vec<_> = events
        .iter()
        .filter(|e| e.kind == "space.owner_changed")
        .map(|e| e.source_addr)
        .collect();
    assert_eq!(from, [Some(HERE), Some(HERE)]);
}

/// A token of the account that covers these permissions alone.
async fn narrow(hub: &Hub, who: &str, entries: &[&str]) -> String {
    let body = json!({"label": "narrow", "scopes": entries});
    let made = hub.post(who, "/api/v1/tokens", body).await;
    assert_eq!(made.outcome(), (201, None), "{}", made.json());
    made.json()["value"].as_str().unwrap().to_owned()
}

/// Who gives a new space of a galaxy a visibility other than `private` is
/// who could change it afterwards, and is refused as `PUT /access` refuses.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_space_is_open_only_by_who_manages_its_access() {
    let hub = world().await;
    let body = |name: &str, to: &str| Some(json!({"name": name, "visibility": to}));
    for to in ["all_users", "public"] {
        let refused = hub.post("gpub", SPACES, body("desk", to).unwrap()).await;
        assert_eq!(refused.outcome(), (403, Some("auth.forbidden")), "{to}");
        let found = hub.app.store.space_by_name("desk").await.unwrap();
        assert!(found.is_none(), "{to}");
        let made = hub
            .post("gpub", SPACES, body("desk", "private").unwrap())
            .await;
        assert_eq!(made.outcome(), (201, None), "{}", made.json());
        let put = json!({"visibility": to, "rules": []});
        let path = "/api/v1/spaces/desk/access";
        let after = hub.change("gpub", "PUT", path, 1, Some(put)).await;
        same(&refused, &after, to);
        let revision = stored(&hub, "desk").await.revision;
        let path = "/api/v1/spaces/desk?confirm=desk";
        let gone = hub.change("gown", "DELETE", path, revision, None).await;
        assert!(gone.status.is_success(), "{}", gone.message());
    }
    for who in ["gown", "gadm"] {
        let name = format!("open-{who}");
        let made = hub
            .post(who, SPACES, body(&name, "all_users").unwrap())
            .await;
        assert_eq!(made.outcome(), (201, None), "{who}: {}", made.json());
        assert_eq!(made.json()["visibility"], "all_users", "{who}");
    }
    // No entry of a token gives the making of a galaxy's space without the
    // management of its access: the word `deploy` gives both, of an account
    // that holds both.
    for (who, want) in [
        ("gown", (201, None)),
        ("gpub", (403, Some("auth.forbidden"))),
    ] {
        let token = narrow(&hub, who, &["deploy"]).await;
        let sent = body("narrow", "all_users");
        let sent = hub.send(&token, "POST", SPACES, None, sent).await;
        assert_eq!(sent.outcome(), want, "{who}: {}", sent.json());
    }
}

/// Beside who asks, a space of a galaxy is made `public` only where the Hub
/// offers it at all.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_space_is_public_only_where_the_hub_offers_it() {
    if openseat_store::testing_postgres::server().is_some() {
        // A Hub on PostgreSQL does not start here with its safeguards.
        return;
    }
    let hub = Hub::start_with("", |config| config.safeguards.allow_unprotected = false).await;
    let hub = galaxy_world::world_on(hub).await;
    let body = json!({"name": "shown", "visibility": "public"});
    let refused = hub.post("gown", SPACES, body.clone()).await;
    assert_eq!(
        refused.code.as_deref(),
        Some("isolation.protection_missing")
    );
    // Who may not is told so first.
    let refused = hub.post("gpub", SPACES, body).await;
    assert_eq!(refused.outcome(), (403, Some("auth.forbidden")));
}

/// A bundle of a service that nothing starts here.
fn archive() -> Vec<u8> {
    let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    let mut builder = tar::Builder::new(gz);
    let project = "schema_version = 1\n\n[space]\nname = \"desk\"\ntype = \"fastapi\"\n";
    for (path, text) in [("openseat.toml", project), ("main.py", "app = 1\n")] {
        let mut header = tar::Header::new_gnu();
        header.set_size(text.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        let bytes = text.as_bytes();
        builder.append_data(&mut header, path, bytes).unwrap();
    }
    builder.into_inner().unwrap().finish().unwrap()
}

/// A deployment that waits is asked for again once it has the space's lock:
/// under another owner it ends, and without the right to deploy too.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deployment_that_waited_is_checked_again() {
    use std::time::Duration;
    for moves in [true, false] {
        let hub = with_board().await;
        personal(&hub, "gpub", "desk").await;
        let desk = stored(&hub, "desk").await;
        let access = "/api/v1/spaces/desk/access";
        let body = json!({
            "visibility": "private",
            "rules": [{"principal_kind": "user", "principal": "gown", "role": "collaborator"}],
        });
        let put = hub
            .change("gpub", "PUT", access, desk.revision, Some(body))
            .await;
        assert_eq!(put.outcome(), (200, None), "{}", put.json());
        let now = hub.app.now();
        let bundles = hub.app.deployer.bundles();
        let bundle = bundles.store_archive(desk.id, &archive(), now).await;
        let bundle = bundle.unwrap().bundle.id;
        let going = deploying(&hub, &desk, Some(bundle)).await;
        let hub = Arc::new(hub);
        let waiting = tokio::spawn({
            let hub = Arc::clone(&hub);
            let body = json!({"bundle_id": bundle, "wait": true});
            async move {
                hub.post("gown", "/api/v1/spaces/desk/deployments", body)
                    .await
            }
        });
        tokio::time::sleep(Duration::from_millis(1_500)).await;
        assert!(!waiting.is_finished());
        let store = &hub.app.store;
        let want = if moves {
            let analytics = stored(&hub, "board").await.owner.galaxy().unwrap();
            // As a member of this Hub that this one does not hear.
            testing_galaxies::give_to_galaxy(store, desk.id, analytics)
                .await
                .unwrap();
            (409, Some("conflict.revision"))
        } else {
            let revision = stored(&hub, "desk").await.revision;
            let body = json!({"visibility": "private", "rules": []});
            let put = hub
                .change("gpub", "PUT", access, revision, Some(body))
                .await;
            assert_eq!(put.outcome(), (200, None), "{}", put.json());
            (403, Some("auth.forbidden"))
        };
        let mut over = store.deployment(going.id).await.unwrap().unwrap();
        over.state = DeploymentState::Cancelled;
        over.finished_at = Some(now);
        store
            .update_deployment(&over, DeploymentState::Restoring)
            .await
            .unwrap();
        let answer = waiting.await.unwrap();
        assert_eq!(answer.outcome(), want, "{}", answer.json());
        let rows = store.list_deployments(desk.id, None, 10).await.unwrap();
        assert!(rows.iter().all(|row| row.finished_at.is_some()), "{rows:?}");
        assert_eq!(rows.len(), 2);
        assert_eq!(stored(&hub, "desk").await.active_version_id, None);
    }
}

/// What came with a space is told to a token that reads it, and the counts
/// follow the same rule: one that accepts and reads no settings gets none.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_token_that_reads_no_settings_accepts_and_is_told_none() {
    let all = [
        "attachments",
        "has_source",
        "rules",
        "secret_count",
        "secrets",
    ];
    let accepts = "server.spaces.create";
    let cases: [(&[&str], &[&str]); 4] = [
        (&[accepts], &[]),
        (&[accepts, "space.open", "space.settings.read"], &all),
        (&[accepts, "space.open", "space.access.read"], &["rules"]),
        (&[accepts, "space.settings.read"], &all),
    ];
    for (entries, want) in cases {
        let hub = with_board().await;
        let board = stored(&hub, "board").await;
        let secret = SecretChange::Set {
            name: "API_KEY".to_owned(),
            key_id: "1".to_owned(),
            ciphertext: vec![1],
        };
        let store = &hub.app.store;
        store
            .change_secret(board.id, &secret, hub.app.now())
            .await
            .unwrap();
        assert_eq!(offer(&hub, "gown", "pub-plain").await.status, 200);
        // A token is given only what its maker holds somewhere.
        personal(&hub, "pub-plain", "mine").await;
        let token = narrow(&hub, "pub-plain", entries).await;
        let accepted = hub
            .send(&token, "POST", ACCEPT, None, Some(json!({})))
            .await;
        assert_eq!(accepted.outcome(), (200, None), "{}", accepted.json());
        let stays = accepted.json()["stays"].clone();
        let told: Vec<&String> = stays.as_object().unwrap().keys().collect();
        let mut want: Vec<&str> = want.to_vec();
        if entries.contains(&"space.settings.read") {
            want.retain(|key| *key != "rules");
        }
        assert_eq!(told, want, "{entries:?}");
        assert!(!accepted.json().to_string().contains("API_KEY") || want.contains(&"secrets"));
        assert_eq!(accepted.json()["space"]["owner"], "pub-plain");
    }
}

/// A space that was moved is answered as moved: what could not be read
/// afterwards is left out.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_cannot_be_read_after_a_move_is_left_out() {
    let hub = with_board().await;
    let store = &hub.app.store;
    let mut chat = integration("chat");
    chat.kind = IntegrationKind::Service;
    store.insert_integration(&chat).await.unwrap();
    let board = stored(&hub, "board").await;
    let attachment = Attachment {
        space_id: board.id,
        integration_id: chat.id,
        attached_as: AttachedAs::Service,
        attached_by: hub.id_of("gown").await,
        attached_at: hub.app.now(),
    };
    store
        .put_attachment(&attachment, board.owner)
        .await
        .unwrap();
    assert_eq!(offer(&hub, "gown", "pub-plain").await.status, 200);
    let broken = testing_galaxies::break_attachment(store, board.id);
    broken.await.unwrap();
    let accepted = hub.post("pub-plain", ACCEPT, json!({})).await;
    assert_eq!(accepted.outcome(), (200, None), "{}", accepted.json());
    let stays = accepted.json()["stays"].clone();
    let told: Vec<&String> = stays.as_object().unwrap().keys().collect();
    assert_eq!(told, ["has_source", "rules", "secret_count", "secrets"]);
    assert_eq!(accepted.json()["space"]["owner"], "pub-plain");
    assert_eq!(
        stored(&hub, "board").await.owner.user(),
        Some(hub.id_of("pub-plain").await)
    );
}

/// The maker of an offer is removed from the galaxy at the moment the offer
/// is stored, and at the moment it is accepted. Whichever came first, no
/// offer of an account that was removed can be accepted afterwards.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_maker_is_removed_while_the_offer_is_stored_or_accepted() {
    let hub = world().await;
    let member = format!("{ANALYTICS}/members/user/gadm");
    let mut ends = std::collections::BTreeSet::new();
    for round in 0..24 {
        let accepts = round % 2 == 1;
        let name = format!("board-{round}");
        let made = hub.post("gpub", SPACES, json!({"name": name})).await;
        assert_eq!(made.outcome(), (201, None), "{}", made.json());
        let path = format!("{SPACES}/{name}/offer");
        let accept = format!("/api/v1/spaces/{name}/accept");
        let to = json!({"to_user": "pub-plain"});
        let offers = async || {
            hub.send(hub.token("gadm"), "PUT", &path, None, Some(to.clone()))
                .await
        };
        let revision = hub.member_revision("user", "gadm").await;
        // Now the removal is sent first, now the other, further and further
        // apart.
        let ahead = std::time::Duration::from_millis(round / 4 * 3);
        let (first, second) = match round % 4 < 2 {
            true => (ahead, std::time::Duration::ZERO),
            false => (std::time::Duration::ZERO, ahead),
        };
        let removes = async || {
            tokio::time::sleep(first).await;
            hub.change("gown", "DELETE", &member, revision, None).await
        };
        let removed = if accepts {
            assert_eq!(offers().await.status, 200);
            let accepting = async {
                tokio::time::sleep(second).await;
                hub.post("pub-plain", &accept, json!({})).await
            };
            let (accepted, removed) = tokio::join!(accepting, removes());
            let went = stored(&hub, &name).await.owner.user().is_some();
            assert_eq!(accepted.status == 200, went, "{:?}", accepted.outcome());
            if !went {
                assert_eq!(accepted.outcome(), (404, Some("offer.not_found")));
            }
            ends.insert((accepts, went));
            removed
        } else {
            let offers = async {
                tokio::time::sleep(second).await;
                offers().await
            };
            let (offered, removed) = tokio::join!(offers, removes());
            ends.insert((accepts, offered.status == 200));
            removed
        };
        assert!(removed.status.is_success(), "{}", removed.message());
        let listed = hub.get("pub-plain", "/api/v1/offers").await;
        assert_eq!(listed.json(), json!([]), "round {round}");
        let late = hub.post("pub-plain", &accept, json!({})).await;
        assert_eq!(late.outcome(), (404, Some("offer.not_found")), "{round}");
        let gadm = Member::User(hub.id_of("gadm").await);
        // An offer that was stored after the removal sleeps; it does not
        // reach the next round.
        let gone = hub.send(hub.token("gown"), "DELETE", &path, None, None);
        gone.await;
        hub.join("analytics", gadm, "admin").await;
    }
    eprintln!("outcomes seen: {ends:?}");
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
    let made = format!("{ANALYTICS}/offers");
    for path in [SPACES, "/api/v1/offers", &made] {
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
        json!({"kind": "integration_attach", "integration": "github", "as": "owner", "state": "x"}),
    ] {
        let refused = prepare(&gown, change.clone()).await;
        let want = (409, Some("space.galaxy_owned"));
        assert_eq!(refused.outcome(), want, "{change}: {}", refused.message());
    }
    // For its viewers, by who may deploy in the space.
    let viewers = json!({"kind": "integration_attach", "integration": "github", "as": "viewer"});
    let gmem = hub.dashboard("gmem", MINUTE).await;
    let refused = prepare(&gmem, viewers.clone()).await;
    assert_eq!(refused.outcome(), (403, Some("auth.forbidden")));
    let stranger = hub.dashboard("pub-plain", MINUTE).await;
    let hidden = prepare(&stranger, viewers.clone()).await;
    assert_eq!(hidden.status, 404, "{}", hidden.message());
    let made = prepare(&gpub, viewers).await;
    assert_eq!(made.outcome(), (201, None), "{}", made.json());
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

/// What a review attaches for the viewers of a galaxy's space, and detaches,
/// is done at the agreement, by who may do it then.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_review_attaches_and_detaches_for_a_galaxys_viewers() {
    let hub = with_board().await;
    let store = &hub.app.store;
    let github = integration("github");
    store.insert_integration(&github).await.unwrap();
    let prepare = async |who: &str, space: &str, attach: bool| {
        let change = if attach {
            json!({"kind": "integration_attach", "integration": "github", "as": "viewer"})
        } else {
            json!({"kind": "integration_detach", "integration": "github"})
        };
        let body = json!({"space": space, "changes": [change]});
        hub.prepared(who, MINUTE, body).await
    };
    let attached = async |space: &str| {
        let id = stored(&hub, space).await.id;
        let found = store.attachment(id, github.id).await.unwrap();
        found.map(|a| (a.attached_as, a.attached_by))
    };
    let gpub = hub.id_of("gpub").await;
    let by_gpub = Some((AttachedAs::Viewer, gpub));
    let id = prepare("gpub", "board", true).await;
    let (status, body) = hub.agree(&id, "board").await;
    assert_eq!(status, 303, "{body}");
    assert_eq!(attached("board").await, by_gpub);
    let id = prepare("gown", "board", false).await;
    let (status, body) = hub.agree(&id, "board").await;
    assert_eq!(status, 303, "{body}");
    assert_eq!(attached("board").await, None);

    // Prepared by the owner of a space that then comes to the galaxy: who may
    // deploy there still does it, and a member who may not does not.
    for (who, space, want) in [("gadm", "desk", 303), ("gmem", "shelf", 403)] {
        personal(&hub, who, space).await;
        let by = Some((AttachedAs::Viewer, hub.id_of(who).await));
        let id = stored(&hub, space).await.id;
        let analytics = stored(&hub, "board").await.owner.galaxy().unwrap();
        let to_attach = prepare(who, space, true).await;
        testing_galaxies::give_to_galaxy(store, id, analytics)
            .await
            .unwrap();
        let (status, body) = hub.agree(&to_attach, space).await;
        assert_eq!(status, want, "{who}: {body}");
        let done = want == 303;
        assert_eq!(attached(space).await, by.filter(|_| done), "{who}");
        // The same for what is attached.
        let owner = Owner::User(hub.id_of(who).await);
        testing_galaxies::write_owners(store, id, owner.user(), None)
            .await
            .unwrap();
        let there = Attachment {
            space_id: id,
            integration_id: github.id,
            attached_as: AttachedAs::Viewer,
            attached_by: owner.user().unwrap(),
            attached_at: hub.app.now(),
        };
        store.put_attachment(&there, owner).await.unwrap();
        let to_detach = prepare(who, space, false).await;
        testing_galaxies::give_to_galaxy(store, id, analytics)
            .await
            .unwrap();
        let (status, body) = hub.agree(&to_detach, space).await;
        assert_eq!(status, want, "{who}: {body}");
        assert_eq!(attached(space).await.is_none(), done, "{who}");
    }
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

/// The real Hub binary and the real command line: a space is made in a galaxy
/// with `deploy --galaxy`, one is moved in, and one goes out by an offer.
#[test]
fn the_command_line_makes_moves_and_offers_spaces() {
    let mut hub = common::Hub::new();
    let otp = hub.operator(&["init-admin"]).ok().stdout.trim().to_owned();
    hub.start();
    hub.login("admin", "admin", &otp, Some(common::ADMIN_PASSWORD), true)
        .ok();
    let run = |who: &str, args: &[&str]| hub.cli(who, None, args, None);
    let read = |ran: common::Ran| -> Value { serde_json::from_str(&ran.ok().stdout).unwrap() };
    let refused = |ran: common::Ran, code: i32, why: &str| {
        assert_eq!(ran.code, code, "{}{}", ran.stdout, ran.stderr);
        assert!(ran.stderr.contains(why), "{why}: {}", ran.stderr);
    };
    for name in ["gown", "gpub", "pub-plain"] {
        let made = ["--json", "admin", "users", "create", name, "--role"];
        let user = read(run("admin", &[&made[..], &["publisher"]].concat()));
        let otp = user["one_time_password"].as_str().unwrap();
        hub.login(name, name, otp, Some(galaxy_world::PASSWORD), false)
            .ok();
    }
    run(
        "admin",
        &["galaxy", "create", "analytics", "--owner", "gown"],
    )
    .ok();
    let join = ["galaxy", "members", "add", "analytics", "--user", "gpub"];
    run("gown", &[&join[..], &["--role", "publisher"]].concat()).ok();

    let deploy = |who: &str, name: &str, more: &[&str]| {
        let dir = hub.dir.path().join("projects").join(name);
        std::fs::create_dir_all(&dir).unwrap();
        let file =
            format!("schema_version = 1\n\n[space]\nname = \"{name}\"\ntype = \"script-bash\"\n");
        std::fs::write(dir.join("openseat.toml"), file).unwrap();
        std::fs::write(dir.join("main.sh"), "#!/bin/bash\necho ran\n").unwrap();
        hub.cli(who, Some(&dir), &[&["deploy"], more].concat(), None)
    };
    let space = |who: &str, name: &str| {
        read(run(who, &["--json", "status", "--space", name]))["space"].clone()
    };
    const IN: [&str; 2] = ["--galaxy", "analytics"];

    // Made in the galaxy, and then deployed to as any space.
    let made = deploy("gpub", "board", &IN).ok();
    let said = "Created space `board` in the galaxy `analytics`.";
    assert!(made.stdout.contains(said), "{}", made.stdout);
    deploy("gpub", "board", &IN).ok();
    let board = space("gown", "board");
    assert_eq!(board["galaxy"], "analytics");
    assert_eq!(board["active_version"], 2);

    // A personal space is not taken along by `--galaxy`.
    deploy("gpub", "sales", &[]).ok();
    let next = "openseat spaces move sales --to-galaxy analytics";
    refused(deploy("gpub", "sales", &IN), 2, next);
    assert_eq!(space("gpub", "sales")["active_version"], 1);
    // Who may not see it learns that the name is taken, and nothing else;
    // who is in no galaxy, that there is none.
    let taken = deploy("gown", "sales", &IN);
    assert!(!taken.stderr.contains("gpub"), "{}", taken.stderr);
    refused(taken, 1, "conflict.name_taken");
    refused(deploy("pub-plain", "sales", &IN), 1, "galaxy.not_found");

    // Moved in. Its former owner works on by a rule that is shown apart, until
    // the rule is ended by name.
    let into = ["spaces", "move", "sales", "--to-galaxy", "analytics"];
    refused(run("gpub", &into), 2, "nothing was moved");
    run("gpub", &[&into[..], &["--yes"]].concat()).ok();
    assert_eq!(space("gown", "sales")["owner"], "galaxy:analytics");
    refused(run("gpub", &into), 2, "already");
    let access = |args: &[&str]| {
        let whole = [&["--json", "access"], args, &["--space", "sales"]].concat();
        read(run("gown", &whole))
    };
    let bound = access(&["show"]);
    assert_eq!(bound["rules"], json!([]));
    assert_eq!(bound["galaxy_bound"][0]["principal"], "gpub");
    let ended = access(&["revoke", "--user", "gpub"]);
    assert_eq!(ended.get("galaxy_bound"), None, "{ended}");
    refused(deploy("gpub", "sales", &[]), 3, "auth.forbidden");

    // Out by an offer: declined, withdrawn, and accepted.
    let secret = ["secrets", "set", "API_KEY", "--space", "board", "--no-wait"];
    hub.cli("gown", None, &secret, Some("a value\n")).ok();
    let offer = ["spaces", "offer", "board", "--to", "pub-plain"];
    let offers = || read(run("pub-plain", &["--json", "spaces", "offers"]));
    run("gown", &offer).ok();
    refused(run("gown", &offer), 1, "openseat spaces withdraw board");
    assert_eq!(offers()[0]["secret_count"], 1);
    // The galaxy's side sees what it offered, and to whom.
    let theirs = ["--json", "spaces", "offers", "--galaxy", "analytics"];
    let made = read(run("gown", &theirs));
    assert_eq!(made[0]["to_user"], "pub-plain", "{made}");
    refused(run("gpub", &theirs), 3, "auth.forbidden");
    run("pub-plain", &["spaces", "decline", "board"]).ok();
    assert_eq!(offers(), json!([]));
    run("gown", &offer).ok();
    run("gown", &["spaces", "withdraw", "board"]).ok();
    refused(
        run("pub-plain", &["spaces", "accept", "board", "--yes"]),
        1,
        "offer.not_found",
    );
    run("gown", &offer).ok();
    refused(
        run("pub-plain", &["spaces", "accept", "board"]),
        2,
        "1 secret, 0 integrations, 0 access rules and no Git source",
    );
    let accepted = run("pub-plain", &["spaces", "accept", "board", "--yes"]).ok();
    assert!(accepted.stdout.contains("API_KEY"), "{}", accepted.stdout);
    let board = space("pub-plain", "board");
    assert_eq!(board["owner"], "pub-plain");
    assert_eq!(board["active_version"], 2);
    refused(
        run("gown", &["status", "--space", "board"]),
        1,
        "request.not_found",
    );

    // The galaxy has one space, and may have no more.
    let bounds = ["admin", "galaxies", "bounds", "analytics"];
    let set = [&["--json"], &bounds[..], &["--max-spaces", "1"]].concat();
    refused(run("gown", &set), 3, "auth.forbidden");
    let galaxy = read(run("admin", &set));
    assert_eq!(galaxy["bounds"]["max_spaces"], 1);
    assert_eq!(galaxy["bounds"]["max_volumes"], 10);
    refused(deploy("gpub", "fresh", &IN), 1, "galaxy.at_limit");
}
