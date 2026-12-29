//! The reviews of galaxies on the dashboard (GX5, task F1; design
//! `dashboard.md`, §5): a member, the bounds, and a space that moves, each
//! prepared by the dashboard's token, read and agreed to by the person on the
//! Hub's page, and made by the handler of its route as that person.

#[path = "common/galaxy_world.rs"]
mod galaxy_world;

use galaxy_world::{ANALYTICS, Answer, HERE, Hub, MINUTE, PASSWORD, Prepared, world};
use openseat_store::conformance::integrations::integration;
use openseat_store::model::{Attachment, External, Principal as Member, Space, SpaceOffer};
use openseat_store::repo::{
    AccessRepo, EventRepo, GalaxyRepo, GroupRepo, IntegrationRepo, ReviewRepo, SpaceRepo, UserRepo,
};
use openseat_store::testing_galaxies;
use openseat_types::api::hub_socket::AttachedAs;
use openseat_types::id::{SessionId, SpaceId};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;

const SPACES: &str = "/api/v1/galaxies/analytics/spaces";
/// Longer ago than a fresh sign-in is.
const STALE: i64 = 40 * MINUTE;

fn member(kind: &str, name: &str, role: Option<&str>) -> Value {
    json!({"changes": [{
        "kind": "galaxy_member", "galaxy": "analytics", "principal_kind": kind,
        "principal": name, "role": role,
    }]})
}

fn user(name: &str, role: Option<&str>) -> Value {
    member("user", name, role)
}

fn bounds(bounds: Value) -> Value {
    json!({"changes": [{"kind": "galaxy_bounds", "galaxy": "analytics", "bounds": bounds}]})
}

fn moves(space: &str, to: Value) -> Value {
    json!({"space": space, "changes": [{"kind": "space_move", "to": to}]})
}

async fn space(hub: &Hub, who: &str, path: &str, name: &str) {
    let body = json!({"name": name, "type": "fastapi"});
    let made = hub.post(who, path, body).await;
    assert_eq!(made.outcome(), (201, None), "{}", made.json());
}

/// The world with `board`, a space of `analytics` that `gpub` made.
async fn with_board() -> Hub {
    let hub = world().await;
    space(&hub, "gpub", SPACES, "board").await;
    hub
}

async fn stored(hub: &Hub, name: &str) -> Space {
    let found = hub.app.store.space_by_name(name).await.unwrap();
    found.expect("the space")
}

/// The members of `analytics` as the route lists them, without what moves
/// with a write: kind, name and role.
async fn members(hub: &Hub) -> Vec<(String, String, String)> {
    let listed = hub.get("adm", &format!("{ANALYTICS}/members")).await.json();
    let text = |m: &Value, field: &str| m[field].as_str().unwrap().to_owned();
    let listed = listed.as_array().unwrap().iter();
    listed
        .map(|m| (text(m, "kind"), text(m, "name"), text(m, "role")))
        .collect()
}

async fn role_of(hub: &Hub, name: &str) -> Option<String> {
    let all = members(hub).await;
    all.into_iter().find(|m| m.1 == name).map(|m| m.2)
}

/// Something of `path` changed by its route, on the revision it has now.
async fn changed(hub: &Hub, method: &str, path: &str, body: Option<Value>) {
    let revision = hub.get("adm", path).await.json()["revision"].as_i64();
    let done = hub
        .change("adm", method, path, revision.unwrap(), body)
        .await;
    assert!(
        done.status.is_success(),
        "{method} {path}: {}",
        done.message()
    );
}

async fn member_changed(hub: &Hub, name: &str, role: Option<&str>) {
    let revision = match role_of(hub, name).await {
        Some(_) => hub.member_revision("user", name).await,
        None => 0,
    };
    let path = format!("{ANALYTICS}/members/user/{name}");
    let (method, body) = match role {
        Some(role) => ("PUT", Some(json!({"role": role}))),
        None => ("DELETE", None),
    };
    let done = hub.change("adm", method, &path, revision, body).await;
    assert!(done.status.is_success(), "{name}: {}", done.message());
}

/// The account is deleted and another is made under its name.
async fn made_again(hub: &mut Hub, name: &str) {
    let path = format!("/api/v1/users/{name}");
    let revision = hub.get("adm", &path).await.json()["revision"].as_i64();
    let gone = hub
        .change("adm", "DELETE", &path, revision.unwrap(), None)
        .await;
    assert!(gone.status.is_success(), "{}", gone.message());
    hub.account(name, "publisher").await;
}

/// The person agrees and the Hub refuses, because what the page shows is not
/// so any more.
async fn refused_as_changed(hub: &Hub, review: &Prepared, name: &str, what: &str) {
    let (status, page) = hub.agree(review, name).await;
    assert_eq!(status, 409, "{what}: {page}");
    assert_eq!(hub.ended(review).await, "review.object_changed", "{what}");
}

fn says(words: &[String], what: &str) {
    assert!(words.iter().any(|w| w.contains(what)), "{what}: {words:#?}");
}

fn says_not(words: &[String], what: &str) {
    assert!(
        !words.iter().any(|w| w.contains(what)),
        "{what}: {words:#?}"
    );
}

/// An owner of the galaxy needs no fresh sign-in to prepare: the power is
/// their own. The page asks for the password and the name of the galaxy.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_member_comes_changes_and_goes_by_reviews() {
    let hub = with_board().await;
    let review = hub
        .prepared("gown", STALE, user("pub-plain", Some("publisher")))
        .await;
    assert_eq!(
        review.answer["object"],
        json!({"kind": "galaxy", "name": "analytics"})
    );
    assert!(review.answer.get("space").is_none(), "{}", review.answer);
    assert_eq!(review.answer["strength"], "strong");
    let words = hub.words(&review).await;
    let id = hub.id_of("pub-plain").await.to_string();
    says(
        &words,
        &format!(
            "The user pub-plain (id {id}) becomes a member of the galaxy analytics with the \
             galaxy role publisher."
        ),
    );
    says(&words, "It gives galaxy.spaces.create: Create spaces in");
    says(
        &words,
        "it gives the space role viewer: space.open, space.runs.read",
    );
    says(&words, "The galaxy has 1 space: board");
    says(&words, "made later");

    // Nothing without the proof, and nothing without the name.
    for (password, name) in [("another password", "analytics"), (PASSWORD, "board")] {
        let (status, page) = hub.agree_with(&review, password, name).await;
        assert!((400..500).contains(&status), "{status}: {page}");
        assert_eq!(hub.ended(&review).await, "", "{page}");
        assert_eq!(role_of(&hub, "pub-plain").await, None);
    }
    hub.agreed(&review, "analytics").await;
    hub.still_of(&review, "galaxy", "analytics").await;
    assert_eq!(
        role_of(&hub, "pub-plain").await.as_deref(),
        Some("publisher")
    );
    // Once: the second time it makes nothing.
    let (status, _) = hub.agree(&review, "analytics").await;
    assert_eq!(status, 409);

    let review = hub
        .prepared("gown", STALE, user("pub-plain", Some("member")))
        .await;
    let words = hub.words(&review).await;
    says(&words, "changes from publisher to member");
    says(&words, "They lose galaxy.spaces.create");
    hub.agreed(&review, "analytics").await;
    assert_eq!(role_of(&hub, "pub-plain").await.as_deref(), Some("member"));

    let review = hub.prepared("gown", STALE, user("gpub", None)).await;
    let words = hub.words(&review).await;
    says(&words, "is no longer a member of the galaxy analytics");
    // The rule of the space it made counts only for a member.
    says(&words, "stops counting");
    says(&words, "1 space: board");
    hub.agreed(&review, "analytics").await;
    assert_eq!(role_of(&hub, "gpub").await, None);
    let gone = hub.get("gpub", "/api/v1/spaces/board").await;
    assert_eq!(gone.status, 404);
}

/// A group by the number of its members, who are those of the day the review
/// was prepared.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_group_becomes_a_member_with_those_who_are_in_it() {
    let hub = world().await;
    let body = json!({"name": "crew", "members": ["pub-plain", "mgr"]});
    let made = hub.post("adm", "/api/v1/groups", body).await;
    assert_eq!(made.outcome(), (201, None), "{}", made.json());
    let to_member = || member("group", "crew", Some("member"));
    let review = hub.prepared("gown", STALE, to_member()).await;
    let words = hub.words(&review).await;
    says(&words, "The group crew (id ");
    says(&words, "2 members");
    says_not(&words, "pub-plain");
    let crew = json!({"name": "crew", "members": ["pub-plain", "mgr", "vwr"]});
    changed(&hub, "PUT", "/api/v1/groups/crew", Some(crew)).await;
    refused_as_changed(&hub, &review, "analytics", "another member of the group").await;
    assert_eq!(role_of(&hub, "crew").await, None);
    let review = hub.prepared("gown", STALE, to_member()).await;
    says(&hub.words(&review).await, "3 members");
    hub.agreed(&review, "analytics").await;
    assert_eq!(role_of(&hub, "crew").await.as_deref(), Some("member"));
}

fn refused(answer: &Answer, status: u16, code: &str, what: &str) {
    assert_eq!(
        answer.outcome(),
        (status, Some(code)),
        "{what}: {}",
        answer.message()
    );
}

/// What the route refuses is refused before the page is made, and what
/// changes nothing too.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_review_of_a_member_refuses_what_its_route_refuses() {
    let hub = with_board().await;
    let to = |role| user("pub-plain", Some(role));
    let mut of_no_galaxy = to("member");
    of_no_galaxy["changes"][0]["galaxy"] = json!("nosuch");
    let mut in_a_space = to("member");
    in_a_space["space"] = json!("board");
    let mut two = to("member");
    let one = two["changes"][0].clone();
    two["changes"].as_array_mut().unwrap().push(one);
    let table = [
        ("pub-plain", STALE, to("member"), 404, "galaxy.not_found"),
        ("gown", STALE, of_no_galaxy, 404, "galaxy.not_found"),
        ("gmem", STALE, to("member"), 403, "auth.forbidden"),
        ("gpub", STALE, to("member"), 403, "auth.forbidden"),
        // An administrator's power, which no role in the galaxy gives.
        (
            "adm",
            STALE,
            to("member"),
            403,
            "auth.fresh_signin_required",
        ),
        ("gadm", STALE, to("owner"), 403, "role.not_held"),
        ("gadm", STALE, user("gown", None), 403, "role.not_held"),
        ("gown", STALE, to("nosuch"), 400, "role.not_found"),
        (
            "gown",
            STALE,
            user("nobody", Some("member")),
            404,
            "request.not_found",
        ),
        (
            "gown",
            STALE,
            user("pub-plain", None),
            404,
            "request.not_found",
        ),
        ("gown", STALE, user("gown", None), 409, "galaxy.last_owner"),
        (
            "gown",
            STALE,
            user("gown", Some("admin")),
            409,
            "galaxy.last_owner",
        ),
        (
            "gown",
            STALE,
            user("gmem", Some("member")),
            400,
            "request.invalid",
        ),
        ("gown", STALE, in_a_space, 400, "request.invalid"),
        ("gown", STALE, two, 400, "request.invalid"),
    ];
    for (who, age, body, status, code) in table {
        let what = format!("{who}: {body}");
        let (_, answer) = hub.ask_review(who, age, body).await;
        refused(&answer, status, code, &what);
    }
    let review = hub.prepared("adm", MINUTE, to("member")).await;
    hub.agreed(&review, "analytics").await;
}

/// A review shows one state of the galaxy, and makes nothing in another.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_review_of_a_member_makes_nothing_after_a_change() {
    let mut hub = with_board().await;
    let role = json!({
        "kind": "galaxy", "name": "reader", "description": "", "space_role": "looker",
        "permissions": ["galaxy.open"],
    });
    let looker = json!({
        "kind": "space", "name": "looker", "description": "", "permissions": ["space.open"],
    });
    for body in [looker, role.clone()] {
        let made = hub.post("adm", "/api/v1/roles", body).await;
        assert_eq!(made.outcome(), (201, None), "{}", made.json());
    }
    let reader = "/api/v1/roles/galaxy/reader";

    let what = "the member got another role";
    let review = hub.prepared("gown", STALE, user("gmem", None)).await;
    member_changed(&hub, "gmem", Some("publisher")).await;
    refused_as_changed(&hub, &review, "analytics", what).await;
    assert_eq!(role_of(&hub, "gmem").await.as_deref(), Some("publisher"));

    let what = "the member left";
    let review = hub
        .prepared("gown", STALE, user("gmem", Some("admin")))
        .await;
    member_changed(&hub, "gmem", None).await;
    refused_as_changed(&hub, &review, "analytics", what).await;
    assert_eq!(role_of(&hub, "gmem").await, None);
    let what = "the member left and came back";
    member_changed(&hub, "gmem", Some("member")).await;
    let review = hub.prepared("gown", STALE, user("gmem", None)).await;
    member_changed(&hub, "gmem", None).await;
    member_changed(&hub, "gmem", Some("member")).await;
    refused_as_changed(&hub, &review, "analytics", what).await;
    assert_eq!(role_of(&hub, "gmem").await.as_deref(), Some("member"));

    let what = "somebody else made the account a member";
    let to_reader = || user("pub-plain", Some("reader"));
    let review = hub.prepared("gown", STALE, to_reader()).await;
    member_changed(&hub, "pub-plain", Some("member")).await;
    refused_as_changed(&hub, &review, "analytics", what).await;
    assert_eq!(role_of(&hub, "pub-plain").await.as_deref(), Some("member"));
    member_changed(&hub, "pub-plain", None).await;

    let what = "the role holds more";
    let review = hub.prepared("gown", STALE, to_reader()).await;
    let more = json!({"permissions": ["galaxy.open", "galaxy.events.read"]});
    changed(&hub, "PATCH", reader, Some(more)).await;
    refused_as_changed(&hub, &review, "analytics", what).await;
    assert_eq!(role_of(&hub, "pub-plain").await, None);

    let what = "the role that ends holds more";
    member_changed(&hub, "pub-plain", Some("reader")).await;
    let review = hub.prepared("gown", STALE, user("pub-plain", None)).await;
    let less = json!({"permissions": ["galaxy.open"]});
    changed(&hub, "PATCH", reader, Some(less)).await;
    refused_as_changed(&hub, &review, "analytics", what).await;
    assert_eq!(role_of(&hub, "pub-plain").await.as_deref(), Some("reader"));
    member_changed(&hub, "pub-plain", None).await;

    let what = "another role has the name";
    let review = hub.prepared("gown", STALE, to_reader()).await;
    changed(&hub, "DELETE", reader, None).await;
    let made = hub.post("adm", "/api/v1/roles", role).await;
    assert_eq!(made.outcome(), (201, None), "{}", made.json());
    refused_as_changed(&hub, &review, "analytics", what).await;
    assert_eq!(role_of(&hub, "pub-plain").await, None);

    let what = "the space role it gives holds more";
    let review = hub.prepared("gown", STALE, to_reader()).await;
    let more = json!({"permissions": ["space.open", "space.logs.read"]});
    changed(&hub, "PATCH", "/api/v1/roles/space/looker", Some(more)).await;
    refused_as_changed(&hub, &review, "analytics", what).await;
    assert_eq!(role_of(&hub, "pub-plain").await, None);

    let what = "another account has the name";
    let review = hub.prepared("gown", STALE, to_reader()).await;
    made_again(&mut hub, "pub-plain").await;
    refused_as_changed(&hub, &review, "analytics", what).await;
    assert_eq!(role_of(&hub, "pub-plain").await, None);

    let what = "another galaxy has the name";
    let mut body = to_reader();
    body["changes"][0]["galaxy"] = json!("finance");
    let review = hub.prepared("adm2", MINUTE, body).await;
    changed(&hub, "DELETE", "/api/v1/galaxies/finance", None).await;
    hub.galaxy("finance", "adm2").await;
    refused_as_changed(&hub, &review, "finance", what).await;
    let left = hub.get("adm", "/api/v1/galaxies/finance/members").await;
    let left = left.json();
    assert_eq!(left.as_array().unwrap().len(), 1, "{left}");
    assert_eq!(left[0]["name"], "adm2");
}

/// The permission is asked again when the person agrees.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_review_of_who_lost_the_permission_makes_nothing() {
    let hub = with_board().await;
    let to_member = || user("pub-plain", Some("member"));
    let review = hub.prepared("gadm", STALE, to_member()).await;
    member_changed(&hub, "gadm", Some("publisher")).await;
    let (status, page) = hub.agree(&review, "analytics").await;
    assert_eq!(status, 403, "{page}");
    assert_eq!(hub.ended(&review).await, "auth.forbidden");
    member_changed(&hub, "gadm", Some("admin")).await;
    let review = hub.prepared("gadm", STALE, to_member()).await;
    // Made before a member left: nothing after.
    member_changed(&hub, "gadm", None).await;
    let (status, page) = hub.agree(&review, "analytics").await;
    assert_eq!(status, 404, "{page}");
    assert_eq!(hub.ended(&review).await, "galaxy.not_found");
    assert_eq!(role_of(&hub, "pub-plain").await, None);

    // The bounds and a move the same way.
    member_changed(&hub, "gadm", Some("admin")).await;
    let review = hub
        .prepared("gadm", STALE, moves("board", json!({"account": "gmem"})))
        .await;
    member_changed(&hub, "gadm", None).await;
    let (status, page) = hub.agree(&review, "board").await;
    assert_eq!(status, 404, "{page}");
    let board = stored(&hub, "board").await;
    assert_eq!(hub.app.store.offer(board.id).await.unwrap(), None);

    let review = hub
        .prepared("adm2", MINUTE, bounds(json!({"max_spaces": 7})))
        .await;
    let adm2 = json!({"role": "publisher"});
    changed(&hub, "PATCH", "/api/v1/users/adm2", Some(adm2)).await;
    let (status, page) = hub.agree(&review, "analytics").await;
    assert_eq!(status, 403, "{page}");
    assert_eq!(hub.ended(&review).await, "auth.forbidden");
    let galaxy = hub.get("adm", ANALYTICS).await.json();
    assert_eq!(galaxy["bounds"]["max_spaces"], 100, "{galaxy}");
}

/// Who manages the members and opens no space of the galaxy is told how many
/// spaces there are, and the name of none.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_review_of_a_member_names_no_space_the_person_may_not_open() {
    let hub = with_board().await;
    for (name, permissions) in [
        ("keeper", json!(["galaxy.open", "galaxy.members.manage"])),
        ("guest", json!(["galaxy.open"])),
    ] {
        let body = json!({
            "kind": "galaxy", "name": name, "description": "", "permissions": permissions,
        });
        let made = hub.post("adm", "/api/v1/roles", body).await;
        assert_eq!(made.outcome(), (201, None), "{}", made.json());
    }
    member_changed(&hub, "gmem", Some("keeper")).await;
    member_changed(&hub, "gpub", Some("guest")).await;
    let hidden = hub.get("gmem", "/api/v1/spaces/board").await;
    assert_eq!(hidden.status, 404);
    let review = hub.prepared("gmem", STALE, user("gpub", None)).await;
    let words = hub.words(&review).await;
    says(&words, "stops counting");
    says(&words, "1 space you cannot open");
    says_not(&words, "board");
    let review = hub.prepared("gown", STALE, user("gpub", None)).await;
    says(&hub.words(&review).await, "1 space: board");
    let review = hub
        .prepared("gmem", STALE, user("pub-plain", Some("guest")))
        .await;
    says(&hub.words(&review).await, "It opens no space of the galaxy");
}

/// The bounds are an administrator's act: it needs a fresh sign-in, and
/// shows each bound that changes beside what the galaxy has.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_bounds_of_a_galaxy_change_by_a_review() {
    let hub = with_board().await;
    let asked = bounds(json!({"max_spaces": 0, "volume_quota": 1u64 << 30}));
    for (who, age, body, status, code) in [
        ("gown", MINUTE, asked.clone(), 403, "auth.forbidden"),
        (
            "adm",
            STALE,
            asked.clone(),
            403,
            "auth.fresh_signin_required",
        ),
        ("adm", MINUTE, bounds(json!({})), 400, "request.invalid"),
        (
            "adm",
            MINUTE,
            bounds(json!({"max_spaces": 100})),
            400,
            "request.invalid",
        ),
        (
            "adm",
            MINUTE,
            bounds(json!({"max_volumes": 100_000})),
            400,
            "request.invalid",
        ),
    ] {
        let what = format!("{who}: {body}");
        let (_, answer) = hub.ask_review(who, age, body).await;
        refused(&answer, status, code, &what);
    }
    let review = hub.prepared("adm", MINUTE, asked.clone()).await;
    assert_eq!(review.answer["strength"], "strong");
    assert_eq!(review.answer["object"]["name"], "analytics");
    let words = hub.words(&review).await;
    says(&words, "from 100 to 0");
    says(&words, "It has 1 space now");
    says(&words, "to 1GiB");
    says(&words, "takes nothing away");
    says_not(&words, "max_volumes");
    let titled = json!({"title": "Numbers"});
    changed(&hub, "PATCH", ANALYTICS, Some(titled)).await;
    refused_as_changed(&hub, &review, "analytics", "the galaxy changed").await;
    let review = hub.prepared("adm", MINUTE, asked).await;
    hub.agreed(&review, "analytics").await;
    let now = hub.get("adm", ANALYTICS).await.json();
    assert_eq!(now["bounds"]["max_spaces"], 0, "{now}");
    assert_eq!(now["bounds"]["volume_quota"], 1u64 << 30, "{now}");

    // Another galaxy under the name, at the same revision.
    let mut of_finance = bounds(json!({"max_spaces": 7}));
    of_finance["changes"][0]["galaxy"] = json!("finance");
    let finance = "/api/v1/galaxies/finance";
    let was = hub.get("adm", finance).await.json();
    let review = hub.prepared("adm", MINUTE, of_finance).await;
    changed(&hub, "DELETE", finance, None).await;
    hub.galaxy("finance", "adm2").await;
    let now = hub.get("adm", finance).await.json();
    assert_eq!(now["revision"], was["revision"]);
    refused_as_changed(&hub, &review, "finance", "another galaxy").await;
}

/// A space of an account moves into a galaxy.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_space_moves_into_a_galaxy_by_a_review() {
    let hub = with_board().await;
    let own = "/api/v1/spaces";
    space(&hub, "gpub", own, "desk").await;
    space(&hub, "pub-plain", own, "shelf").await;
    let here = || json!({"galaxy": "analytics"});
    for (who, age, name, status, code) in [
        // It is not told whether there is such a space.
        ("gpub", STALE, "shelf", 404, "galaxy.space_not_in"),
        ("gpub", STALE, "nosuch", 404, "galaxy.space_not_in"),
        ("pub-plain", STALE, "shelf", 404, "galaxy.not_found"),
        ("gown", STALE, "board", 409, "space.galaxy_owned"),
        ("adm", STALE, "desk", 403, "auth.fresh_signin_required"),
    ] {
        let (_, answer) = hub.ask_review(who, age, moves(name, here())).await;
        refused(&answer, status, code, &format!("{who}: {name}"));
    }
    let mut more = moves("desk", here());
    let settings = json!({"kind": "self_access", "enabled": true});
    more["changes"].as_array_mut().unwrap().push(settings);
    let (_, answer) = hub.ask_review("gpub", STALE, more).await;
    refused(&answer, 400, "request.invalid", "two changes");

    let review = hub.prepared("gpub", STALE, moves("desk", here())).await;
    assert_eq!(review.answer["space"], "desk");
    assert_eq!(review.answer["strength"], "strong");
    let words = hub.words(&review).await;
    says(&words, "The space desk moves into the galaxy analytics");
    says(&words, "The account gpub no longer owns it");
    says(&words, "collaborator");
    says(
        &words,
        "by the galaxy role member the space role viewer: space.open, space.runs.read. It is \
         held by 1 account",
    );
    says(&words, "end");
    // The space changed, then the members of the galaxy.
    let titled = json!({"title": "Desk"});
    changed(&hub, "PATCH", "/api/v1/spaces/desk", Some(titled)).await;
    refused_as_changed(&hub, &review, "desk", "the space changed").await;
    let review = hub.prepared("gpub", STALE, moves("desk", here())).await;
    member_changed(&hub, "gmem", None).await;
    refused_as_changed(&hub, &review, "desk", "the members changed").await;
    assert!(stored(&hub, "desk").await.owner.user().is_some());

    let review = hub.prepared("gpub", STALE, moves("desk", here())).await;
    let (_, page) = hub.agree(&review, "analytics").await;
    assert!(stored(&hub, "desk").await.owner.user().is_some(), "{page}");
    hub.agreed(&review, "desk").await;
    let board = stored(&hub, "board").await;
    assert_eq!(stored(&hub, "desk").await.owner, board.owner);

    // Another space under the name, at the same revision.
    space(&hub, "gpub", own, "vase").await;
    let was = stored(&hub, "vase").await;
    let review = hub.prepared("gpub", STALE, moves("vase", here())).await;
    changed(&hub, "DELETE", "/api/v1/spaces/vase", None).await;
    space(&hub, "gpub", own, "vase").await;
    let now = stored(&hub, "vase").await;
    assert_eq!(now.revision, was.revision);
    refused_as_changed(&hub, &review, "vase", "another space").await;
    assert_eq!(stored(&hub, "vase").await.owner, now.owner);

    // Another galaxy under the name.
    let to_finance = moves("shelf", json!({"galaxy": "finance"}));
    let review = hub.prepared("adm2", MINUTE, to_finance).await;
    changed(&hub, "DELETE", "/api/v1/galaxies/finance", None).await;
    hub.galaxy("finance", "adm2").await;
    refused_as_changed(&hub, &review, "shelf", "another galaxy").await;

    // What the store alone refuses is refused before the page too.
    space(&hub, "gpub", own, "lamp").await;
    let store = &hub.app.store;
    let github = integration("github");
    store.insert_integration(&github).await.unwrap();
    let lamp = stored(&hub, "lamp").await;
    let attachment = Attachment {
        space_id: lamp.id,
        integration_id: github.id,
        attached_as: AttachedAs::Owner,
        attached_by: hub.id_of("gpub").await,
        attached_at: hub.app.now(),
    };
    store.put_attachment(&attachment, lamp.owner).await.unwrap();
    let (_, answer) = hub.ask_review("gpub", STALE, moves("lamp", here())).await;
    refused(&answer, 409, "galaxy.owner_attachment", "attached");
    assert!(answer.message().contains("github"), "{}", answer.message());
    let deleted = store.delete_attachment(lamp.id, github.id, lamp.owner);
    deleted.await.unwrap();
    let full = json!({"max_spaces": 2});
    let revision = hub.get("adm", ANALYTICS).await.json()["revision"].as_i64();
    let path = format!("{ANALYTICS}/bounds");
    let set = hub.change("adm", "PUT", &path, revision.unwrap(), Some(full));
    assert_eq!(set.await.outcome(), (200, None));
    let (_, answer) = hub.ask_review("gpub", STALE, moves("lamp", here())).await;
    refused(&answer, 409, "galaxy.at_limit", "full");
}

/// A space of a galaxy is offered to an account, and the account takes it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_space_is_offered_and_taken_by_reviews() {
    let mut hub = with_board().await;
    let galaxy = stored(&hub, "board").await.owner.galaxy().unwrap();
    let board = stored(&hub, "board").await.id;
    let store = hub.app.store.clone();
    let volume = testing_galaxies::insert_raw_volume(&store, galaxy, "crm", "ready", 1 << 30);
    let volume = volume.await.unwrap();
    testing_galaxies::insert_raw_mount(&store, volume, board, "/data/crm")
        .await
        .unwrap();
    let path = "/api/v1/spaces/board/secrets/HIDDEN_KEY";
    let body = json!({"value": "v"});
    let set = hub.send(hub.token("gown"), "PUT", path, None, Some(body));
    let set = set.await;
    assert!(set.status.is_success(), "{}", set.message());

    let to = |name: &str| moves("board", json!({"account": name}));
    for (who, age, body, status, code) in [
        ("gpub", STALE, to("pub-plain"), 403, "auth.forbidden"),
        (
            "pub-plain",
            STALE,
            to("pub-plain"),
            404,
            "request.not_found",
        ),
        ("gown", STALE, to("nobody"), 404, "request.not_found"),
        (
            "adm",
            STALE,
            to("pub-plain"),
            403,
            "auth.fresh_signin_required",
        ),
        (
            "pub-plain",
            STALE,
            moves("board", json!("me")),
            404,
            "offer.not_found",
        ),
    ] {
        let what = format!("{who}: {body}");
        let (_, answer) = hub.ask_review(who, age, body).await;
        refused(&answer, status, code, &what);
    }
    let review = hub.prepared("gown", STALE, to("pub-plain")).await;
    let words = hub.words(&review).await;
    let id = hub.id_of("pub-plain").await.to_string();
    says(&words, &format!("offered to the user pub-plain (id {id})"));
    says(&words, "Nothing moves until");
    says(&words, "the galaxy analytics");
    // What ends when it is taken: rules, mounts, access.
    says(&words, "the user gpub as collaborator");
    says(
        &words,
        "The space no longer mounts 1 volume of its galaxy: crm at /data/crm.",
    );
    says(&words, "1 secret");

    let what = "another account has the name";
    made_again(&mut hub, "pub-plain").await;
    refused_as_changed(&hub, &review, "board", what).await;
    assert_eq!(store.offer(board).await.unwrap(), None);
    let review = hub.prepared("gown", STALE, to("pub-plain")).await;
    let second = hub.prepared("gown", STALE, to("gmem")).await;
    hub.agreed(&review, "board").await;
    let offer = store.offer(board).await.unwrap().expect("the offer");
    assert_eq!(offer.to_user, hub.id_of("pub-plain").await);
    assert_eq!(stored(&hub, "board").await.owner.galaxy(), Some(galaxy));
    // One offer at a time, at the agreement and before the page.
    refused_as_changed(&hub, &second, "board", "offered meanwhile").await;
    let (_, answer) = hub.ask_review("gown", STALE, to("gmem")).await;
    refused(&answer, 409, "conflict.revision", "offered already");

    // Who takes it sees how much comes with it, and no name of it.
    let take = || moves("board", json!("me"));
    let review = hub.prepared("pub-plain", STALE, take()).await;
    let words = hub.words(&review).await;
    says(
        &words,
        "You take the space board out of the galaxy analytics",
    );
    says(&words, "gown offered it");
    says(&words, "1 secret");
    for hidden in ["HIDDEN_KEY", "crm", "gpub"] {
        says_not(&words, hidden);
    }
    // Withdrawn, and offered again: it is another offer.
    let of_the_first = hub.prepared("pub-plain", STALE, take()).await;
    let offered = "/api/v1/galaxies/analytics/spaces/board/offer";
    let withdrawn = hub.send(hub.token("gown"), "DELETE", offered, None, None);
    assert!(withdrawn.await.status.is_success());
    refused_as_changed(&hub, &review, "board", "withdrawn").await;
    let again = json!({"to_user": "pub-plain"});
    let again = hub.send(hub.token("gown"), "PUT", offered, None, Some(again));
    assert_eq!(again.await.outcome(), (200, None));
    refused_as_changed(&hub, &of_the_first, "board", "another offer").await;
    // An attached integration does not move the space's revision.
    let review = hub.prepared("pub-plain", STALE, take()).await;
    let before = stored(&hub, "board").await;
    let github = integration("github");
    store.insert_integration(&github).await.unwrap();
    let attachment = Attachment {
        space_id: board,
        integration_id: github.id,
        attached_as: AttachedAs::Viewer,
        attached_by: hub.id_of("gown").await,
        attached_at: hub.app.now(),
    };
    let attached = store.put_attachment(&attachment, before.owner).await;
    attached.unwrap();
    assert_eq!(stored(&hub, "board").await.revision, before.revision);
    refused_as_changed(&hub, &review, "board", "more comes with it").await;

    let review = hub.prepared("pub-plain", STALE, take()).await;
    hub.agreed(&review, "board").await;
    let taken = stored(&hub, "board").await;
    assert_eq!(taken.owner.user(), Some(hub.id_of("pub-plain").await));
    assert!(
        testing_galaxies::raw_mounts(&store, board)
            .await
            .unwrap()
            .is_empty()
    );
}

/// A rule bound to the galaxy ends in a review by the name the page shows, and
/// that name stands for the same account when the person agrees.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_bound_rule_ends_by_a_review() {
    let mut hub = with_board().await;
    let ending = |rules: Value, names: &[&str]| {
        let end: Vec<Value> = names
            .iter()
            .map(|name| json!({"principal_kind": "user", "principal": name}))
            .collect();
        json!({"space": "board", "changes": [
            {"kind": "access", "visibility": "private", "rules": rules, "end_bound": end},
        ]})
    };
    let rule = json!([{"principal_kind": "user", "principal": "gpub", "role": "viewer"}]);
    for (body, what) in [
        (ending(json!([]), &["gmem"]), "no bound rule"),
        (ending(json!([]), &["nobody"]), "no account"),
        (ending(json!([]), &["gpub", "gpub"]), "twice"),
        (ending(rule, &["gpub"]), "a rule of the list too"),
    ] {
        let (_, answer) = hub.ask_review("gown", STALE, body).await;
        refused(&answer, 400, "request.invalid", what);
    }
    let bound = async |hub: &Hub| {
        let id = stored(hub, "board").await.id;
        let rules = hub.app.store.list_access_rules(id).await.unwrap();
        rules.iter().filter(|rule| rule.galaxy_bound).count()
    };
    let review = hub
        .prepared("gown", STALE, ending(json!([]), &["gpub"]))
        .await;
    let words = hub.words(&review).await;
    let id = hub.id_of("gpub").await;
    says(
        &words,
        &format!("The rule that the user gpub (id {id}) as collaborator has"),
    );
    says(&words, "as a member of the galaxy ends");
    hub.agreed(&review, "board").await;
    assert_eq!(bound(&hub).await, 0);

    // The name now stands for another account. The space has not moved, so
    // that alone refuses the review.
    let id = stored(&hub, "board").await.id;
    let gmem = hub.id_of("gmem").await;
    let rules = json!([{"principal_kind": "user", "principal": "gmem", "role": "viewer"}]);
    let list = json!({"visibility": "private", "rules": rules});
    changed(&hub, "PUT", "/api/v1/spaces/board/access", Some(list)).await;
    let store = hub.app.store.clone();
    testing_galaxies::bind_rule(&store, id, Member::User(gmem))
        .await
        .unwrap();
    let review = hub
        .prepared("gown", STALE, ending(json!([]), &["gmem"]))
        .await;
    let before = stored(&hub, "board").await.revision;
    made_again(&mut hub, "gmem").await;
    assert_eq!(stored(&hub, "board").await.revision, before);
    refused_as_changed(&hub, &review, "board", "another account").await;
}

/// A change of the access that says which revision its person saw is prepared
/// at that revision alone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_of_the_access_as_it_was_before_is_not_prepared() {
    let hub = with_board().await;
    let opening = |revision: Value| {
        json!({"space": "board", "changes": [{
            "kind": "access", "visibility": "all_users", "rules": [], "revision": revision,
        }]})
    };
    let path = "/api/v1/spaces/board/access";
    let seen = hub.get("gown", path).await.json()["revision"].clone();
    // Somebody else gives a rule, which the page of this person does not show.
    let rules = json!([{"principal_kind": "user", "principal": "pub-plain", "role": "viewer"}]);
    let list = json!({"visibility": "private", "rules": rules});
    changed(&hub, "PUT", path, Some(list)).await;
    let (_, answer) = hub.ask_review("gown", STALE, opening(seen)).await;
    refused(&answer, 409, "conflict.revision", "changed since");
    // Read again, it is.
    let now = hub.get("gown", path).await.json()["revision"].clone();
    let review = hub.prepared("gown", STALE, opening(now)).await;
    hub.agreed(&review, "board").await;
    let read = hub.get("gown", path).await.json();
    assert_eq!(read["visibility"], "all_users");
}

/// The dashboard's token makes none of these changes itself.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_token_of_the_dashboard_makes_a_change_of_a_galaxy_itself() {
    let hub = with_board().await;
    space(&hub, "gown", "/api/v1/spaces", "desk").await;
    let one = |path: &str| format!("{ANALYTICS}{path}");
    for who in ["gown", "adm"] {
        let token = hub.dashboard(who, MINUTE).await;
        for (method, path, revision, body) in [
            (
                "PUT",
                one("/members/user/pub-plain"),
                Some(0),
                Some(json!({"role": "member"})),
            ),
            ("DELETE", one("/members/user/gmem"), Some(1), None),
            (
                "PUT",
                one("/bounds"),
                Some(1),
                Some(json!({"max_spaces": 1})),
            ),
            ("POST", one("/spaces/desk/adopt"), None, Some(json!({}))),
            (
                "PUT",
                one("/spaces/board/offer"),
                None,
                Some(json!({"to_user": "gmem"})),
            ),
            (
                "POST",
                "/api/v1/spaces/board/accept".to_owned(),
                None,
                Some(json!({})),
            ),
        ] {
            let answer = hub.send(&token, method, &path, revision, body).await;
            refused(
                &answer,
                403,
                "auth.review_required",
                &format!("{who}: {path}"),
            );
        }
    }
    let team = hub.app.store.group_by_name("team").await.unwrap();
    assert!(team.is_some());
    let galaxy = hub.app.store.galaxy_by_name("analytics").await.unwrap();
    assert_eq!(galaxy.unwrap().bounds.max_spaces, 100);
    assert_eq!(role_of(&hub, "pub-plain").await, None);
    assert!(role_of(&hub, "gmem").await.is_some());
    assert!(stored(&hub, "desk").await.owner.user().is_some());
    assert!(hub.app.store.user_by_name("gmem").await.unwrap().is_some());
}

/// The account's server role changes, or it is disabled.
async fn account_changed(hub: &Hub, name: &str, change: Value) {
    changed(hub, "PATCH", &format!("/api/v1/users/{name}"), Some(change)).await;
}

/// The person agrees, and the Hub refuses with this error.
async fn refused_as(hub: &Hub, review: &Prepared, name: &str, code: &str, what: &str) {
    let (status, page) = hub.agree(review, name).await;
    assert!((400..500).contains(&status), "{what}: {status}: {page}");
    assert_eq!(hub.ended(review).await, code, "{what}");
}

/// A move into a galaxy says whom it reaches: the accounts and the groups of
/// each galaxy role, with those who are in a group now.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_move_into_a_galaxy_names_its_groups_and_notes_who_is_in_them() {
    let hub = with_board().await;
    space(&hub, "gpub", "/api/v1/spaces", "desk").await;
    let into = || moves("desk", json!({"galaxy": "analytics"}));
    let team = hub.app.store.group_by_name("team").await.unwrap().unwrap();
    let review = hub.prepared("gpub", STALE, into()).await;
    says(
        &hub.words(&review).await,
        &format!(
            "by the galaxy role member the space role viewer: space.open, space.runs.read. It is \
             held by 1 account, and the group team (id {}) with 1 account now and whoever is in \
             it later too.",
            team.id
        ),
    );
    // As many as before, and somebody else.
    let other = json!({"name": "team", "members": ["mgr"]});
    changed(&hub, "PUT", "/api/v1/groups/team", Some(other)).await;
    refused_as_changed(&hub, &review, "desk", "somebody else is in the group").await;
    let review = hub.prepared("gpub", STALE, into()).await;
    let more = json!({"name": "team", "members": ["mgr", "vwr"]});
    changed(&hub, "PUT", "/api/v1/groups/team", Some(more)).await;
    refused_as_changed(&hub, &review, "desk", "one more in the group").await;
    let review = hub.prepared("gpub", STALE, into()).await;
    says(&hub.words(&review).await, "with 2 accounts now");

    // What the page says of a role is noted too.
    for body in [
        json!({"kind": "space", "name": "looker", "description": "",
            "permissions": ["space.open"]}),
        json!({"kind": "galaxy", "name": "reader", "description": "", "space_role": "looker",
            "permissions": ["galaxy.open"]}),
    ] {
        let made = hub.post("adm", "/api/v1/roles", body).await;
        assert_eq!(made.outcome(), (201, None), "{}", made.json());
    }
    member_changed(&hub, "gmem", Some("reader")).await;
    for (role, more) in [
        ("space/looker", json!(["space.open", "space.logs.read"])),
        (
            "galaxy/reader",
            json!(["galaxy.open", "galaxy.events.read"]),
        ),
    ] {
        let review = hub.prepared("gpub", STALE, into()).await;
        let more = json!({"permissions": more});
        changed(&hub, "PATCH", &format!("/api/v1/roles/{role}"), Some(more)).await;
        refused_as_changed(&hub, &review, "desk", role).await;
    }
    let review = hub.prepared("gpub", STALE, into()).await;
    hub.agreed(&review, "desk").await;
}

/// The rules that count only for a member are named with their role, and are
/// the noted ones when the person agrees, for who comes and who goes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_review_of_a_member_notes_the_rules_that_count_for_it() {
    let hub = with_board().await;
    let goes = || user("gpub", None);
    let comes = || user("gpub", Some("member"));
    let review = hub.prepared("gown", STALE, goes()).await;
    let words = hub.words(&review).await;
    says(&words, "stops counting");
    says(&words, "the space role collaborator in 1 space: board");
    space(&hub, "gpub", SPACES, "lamp").await;
    refused_as_changed(&hub, &review, "analytics", "one more rule ends").await;
    let review = hub.prepared("gown", STALE, goes()).await;
    let both = "the space role collaborator in 2 spaces: board, lamp";
    says(&hub.words(&review).await, both);
    hub.agreed(&review, "analytics").await;

    let review = hub.prepared("gown", STALE, comes()).await;
    let words = hub.words(&review).await;
    says(&words, "starts counting again");
    says(&words, both);
    // The rule in one of them ends.
    let ended = json!({"visibility": "private", "rules": [], "end_bound": [
        {"principal_kind": "user", "principal": "gpub"},
    ]});
    changed(&hub, "PUT", "/api/v1/spaces/lamp/access", Some(ended)).await;
    refused_as_changed(&hub, &review, "analytics", "a rule less counts").await;
    assert_eq!(role_of(&hub, "gpub").await, None);
    let review = hub.prepared("gown", STALE, comes()).await;
    hub.agreed(&review, "analytics").await;
}

/// The space moved: that it cannot be read afterwards is no refusal of it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_move_that_cannot_be_read_afterwards_was_made() {
    let hub = with_board().await;
    space(&hub, "gpub", "/api/v1/spaces", "desk").await;
    let into = moves("desk", json!({"galaxy": "analytics"}));
    let review = hub.prepared("adm", MINUTE, into).await;
    let desk = stored(&hub, "desk").await;
    let broken = testing_galaxies::break_container_uid(&hub.app.store, desk.id);
    broken.await.unwrap();
    let unread = hub.get("adm", "/api/v1/spaces/desk").await;
    assert!(unread.status.is_server_error(), "{unread:?}");
    hub.agreed(&review, "desk").await;
    let board = stored(&hub, "board").await;
    assert_eq!(stored(&hub, "desk").await.owner, board.owner);
}

/// A name of a Connect item that the new owner has already is refused before
/// the page, for a galaxy and for an account.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_move_is_refused_where_the_connect_name_is_taken() {
    let hub = with_board().await;
    let store = &hub.app.store;
    space(&hub, "gpub", "/api/v1/spaces", "desk").await;
    let desk = stored(&hub, "desk").await;
    let named = async |name: &str| {
        let space = Space {
            id: SpaceId::new(),
            name: name.parse().unwrap(),
            external: Some(External {
                name: "report".to_owned(),
                id: 0,
            }),
            ..desk.clone()
        };
        store.insert_space(&space).await.unwrap();
    };
    let into = |name: &str| moves(name, json!({"galaxy": "analytics"}));
    named("first").await;
    let review = hub.prepared("gpub", STALE, into("first")).await;
    hub.agreed(&review, "first").await;
    named("second").await;
    let taken = "space.external_name_taken";
    let (_, answer) = hub.ask_review("gpub", STALE, into("second")).await;
    refused(&answer, 409, taken, "the galaxy has it");
    let offer = moves("first", json!({"account": "gpub"}));
    let review = hub.prepared("gown", STALE, offer).await;
    hub.agreed(&review, "first").await;
    let take = moves("first", json!("me"));
    let (_, answer) = hub.ask_review("gpub", STALE, take).await;
    refused(&answer, 409, taken, "the account has it");
}

/// Who accepts sees no more of the space than the offer says, and needs no
/// fresh sign-in whatever their server role is.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn who_accepts_sees_what_the_offer_says_and_needs_no_fresh_sign_in() {
    let hub = with_board().await;
    let board = stored(&hub, "board").await;
    let to = |name: &str| moves("board", json!({"account": name}));
    // An owner of the galaxy who holds more by the server role.
    let adm = hub.id_of("adm").await;
    hub.join("analytics", Member::User(adm), "owner").await;
    for body in [to("adm"), user("pub-plain", Some("member"))] {
        let (_, answer) = hub.ask_review("adm", STALE, body).await;
        refused(&answer, 403, "auth.fresh_signin_required", "adm");
    }
    let review = hub.prepared("gown", STALE, to("adm")).await;
    let page = hub.page(&review).await;
    assert!(page.contains(&board.id.to_string()), "{page}");
    hub.agreed(&review, "board").await;
    let review = hub
        .prepared("adm", STALE, moves("board", json!("me")))
        .await;
    let page = hub.page(&review).await;
    assert!(page.contains("You take the space board"), "{page}");
    assert!(!page.contains(&board.id.to_string()), "{page}");
    assert!(!page.contains("kind:"), "{page}");
    says(
        &hub.words(&review).await,
        "A notification, if it has one, is suspended, and its waiting calls are deleted.",
    );
    hub.agreed(&review, "board").await;
    assert_eq!(stored(&hub, "board").await.owner.user(), Some(adm));
}

/// An offer is accepted while it stands: its maker may still make it, it is
/// not past its time, and the account may own a space.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_review_accepts_no_offer_that_no_longer_stands() {
    let hub = with_board().await;
    let store = &hub.app.store;
    let board = stored(&hub, "board").await;
    let to = |name: &str| moves("board", json!({"account": name}));
    let take = || moves("board", json!("me"));
    let review = hub.prepared("gadm", STALE, to("pub-plain")).await;
    hub.agreed(&review, "board").await;

    let taken = hub.prepared("pub-plain", STALE, take()).await;
    account_changed(&hub, "pub-plain", json!({"role": "viewer"})).await;
    let what = "the account may own no space";
    refused_as(&hub, &taken, "board", "auth.forbidden", what).await;
    account_changed(&hub, "pub-plain", json!({"role": "publisher"})).await;

    let taken = hub.prepared("pub-plain", STALE, take()).await;
    account_changed(&hub, "gadm", json!({"disabled": true})).await;
    refused_as_changed(&hub, &taken, "board", "the maker is disabled").await;
    account_changed(&hub, "gadm", json!({"disabled": false})).await;

    let taken = hub.prepared("pub-plain", STALE, take()).await;
    member_changed(&hub, "gadm", Some("publisher")).await;
    refused_as_changed(&hub, &taken, "board", "the maker is demoted").await;
    assert_eq!(stored(&hub, "board").await.owner, board.owner);

    // It sleeps, and a new offer ends it: the page says so.
    let review = hub.prepared("gown", STALE, to("gmem")).await;
    says(
        &hub.words(&review).await,
        "The offer of it to the account pub-plain, whose maker may no longer make it, ends.",
    );
    let withdrawn = store.delete_offer(board.id, None).await.unwrap();
    assert!(withdrawn.is_some());
    let review = hub.prepared("gown", STALE, to("gmem")).await;
    says_not(&hub.words(&review).await, "The offer of it to");

    // Past its time between the page and the button.
    let now = hub.app.now();
    let short = SpaceOffer {
        space_id: board.id,
        created_at: now,
        updated_at: now,
        revision: 1,
        to_user: hub.id_of("pub-plain").await,
        by_user: hub.id_of("gown").await,
        expires_at: now + 5_000,
    };
    store.put_offer(&short).await.unwrap();
    let taken = hub.prepared("pub-plain", STALE, take()).await;
    while hub.app.now() <= short.expires_at {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let what = "the offer expired";
    refused_as(&hub, &taken, "board", "offer.expired", what).await;
    assert_eq!(stored(&hub, "board").await.owner, board.owner);
    let review = hub.prepared("gown", STALE, to("gmem")).await;
    says(
        &hub.words(&review).await,
        "The offer of it to the account pub-plain, which is past its time, ends.",
    );
}

/// A review is its session's own and is used once, whoever presses the
/// button and however often; the event says who made the change.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_review_is_agreed_to_once_by_its_own_session() {
    let hub = with_board().await;
    let review = hub
        .prepared("gown", STALE, user("pub-plain", Some("member")))
        .await;
    for (who, age) in [("gown", 7 * MINUTE), ("gadm", 7 * MINUTE)] {
        hub.dashboard(who, age).await;
        let other = Prepared {
            who: who.to_owned(),
            age,
            id: review.id.clone(),
            answer: Value::Null,
        };
        let (status, page) = hub.agree(&other, "analytics").await;
        assert_eq!(status, 404, "{who}: {page}");
        assert_eq!(hub.ended(&review).await, "", "{who}");
    }
    assert_eq!(role_of(&hub, "pub-plain").await, None);

    let twice = tokio::join!(
        hub.agree(&review, "analytics"),
        hub.agree(&review, "analytics")
    );
    let mut answers = [twice.0.0, twice.1.0];
    answers.sort_unstable();
    assert_eq!(answers, [303, 409], "{twice:?}");
    assert_eq!(hub.ended(&review).await, "done");

    space(&hub, "gpub", "/api/v1/spaces", "desk").await;
    let into = moves("desk", json!({"galaxy": "analytics"}));
    let moved = hub.prepared("gpub", STALE, into).await;
    hub.agreed(&moved, "desk").await;
    // The events are written behind the answer.
    let of_the_reviews = async || {
        let all = hub.app.store.list_events(None, None, 500).await.unwrap();
        let made = all.into_iter().filter(|e| {
            e.kind == "space.owner_changed"
                || e.kind.starts_with("galaxy.member") && e.detail.to_string().contains("pub-plain")
        });
        made.map(|e| (e.kind, e.actor_id, e.source_addr))
            .collect::<Vec<_>>()
    };
    for _ in 0..100 {
        if of_the_reviews().await.len() > 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let made = of_the_reviews().await;
    assert_eq!(made.len(), 2, "{made:?}");
    assert_eq!(made[0].0, "space.owner_changed");
    assert_eq!(made[0].1, Some(hub.id_of("gpub").await));
    assert_eq!(made[1].1, Some(hub.id_of("gown").await));
    assert!(made.iter().all(|e| e.2 == Some(HERE)), "{made:?}");

    // An account that is disabled in between has no session.
    let review = hub.prepared("gown", STALE, user("pub-plain", None)).await;
    account_changed(&hub, "gown", json!({"disabled": true})).await;
    let (_, page) = hub.agree(&review, "analytics").await;
    assert_eq!(role_of(&hub, "pub-plain").await.as_deref(), Some("member"));
    let row = hub.app.store.review(&review.id).await.unwrap();
    assert!(row.is_none_or(|row| row.outcome.is_none()), "{page}");
}

/// A browser that goes away stops neither the change nor the record of how
/// the review ended.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_browser_that_goes_away_leaves_no_review_at_being_made() {
    let hub = Arc::new(with_board().await);
    let board = stored(&hub, "board").await;
    // A change may end before its browser goes away: then with another space.
    for round in 0..20 {
        let name = format!("desk-{round}");
        space(&hub, "gpub", "/api/v1/spaces", &name).await;
        let into = moves(&name, json!({"galaxy": "analytics"}));
        let review = Arc::new(hub.prepared("gpub", STALE, into).await);
        let request = tokio::spawn({
            let (hub, review, name) = (Arc::clone(&hub), Arc::clone(&review), name.clone());
            async move { hub.agree(&review, &name).await }
        });
        let row = async || hub.app.store.review(&review.id).await.unwrap().unwrap();
        while row().await.used_at.is_none() {
            assert!(!request.is_finished(), "it was refused");
            tokio::task::yield_now().await;
        }
        request.abort();
        let went_away = request.await.is_err_and(|e| e.is_cancelled());
        for _ in 0..500 {
            if row().await.outcome.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(hub.ended(&review).await, "done", "round {round}");
        assert_eq!(stored(&hub, &name).await.owner, board.owner);
        if went_away {
            return;
        }
    }
    panic!("no browser went away in time");
}

/// Fifteen minutes after the sign-in no review makes a change of the Hub by
/// a server role, whatever its strength: today each of them asks for the
/// proof, so the strength is given here.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_review_that_asks_for_no_proof_still_needs_the_fresh_sign_in() {
    use openseat_hub::api::{Ctx, reviews};
    use openseat_types::api::reviews::Strength;
    let hub = with_board().await;
    let perform = async |review: &Prepared, session: Option<SessionId>| {
        let store = &hub.app.store;
        let mut row = store.review(&review.id).await.unwrap().unwrap();
        row.session_id = session.unwrap_or(row.session_id);
        let ctx = Ctx {
            request_id: "test-request".to_owned(),
            client: HERE,
            https: false,
        };
        let mut person = hub.principal(&review.who).await.as_the_person();
        person.session = Some(row.session_id);
        let strength = |_: &[reviews::Stored]| Strength::Confirm;
        reviews::perform_at(&hub.app, person, ctx, &row, None, strength).await
    };
    let seven = || bounds(json!({"max_spaces": 7}));
    let review = hub.prepared("adm", MINUTE, seven()).await;
    // As if its session had signed in long ago.
    let token = hub.dashboard("adm", STALE).await;
    let old = hub.app.auth.authenticate_bearer(&token, None).await;
    let old = old.unwrap().dashboard.unwrap().session;
    let refused = perform(&review, Some(old)).await.unwrap_err();
    assert_eq!(refused.error.code.as_str(), "auth.fresh_signin_required");
    let now = hub.get("adm", ANALYTICS).await.json();
    assert_eq!(now["bounds"]["max_spaces"], 100, "{now}");
    // One in time goes on, and so does who has no such role.
    let review = hub.prepared("adm", MINUTE, seven()).await;
    perform(&review, None).await.unwrap();
    let now = hub.get("adm", ANALYTICS).await.json();
    assert_eq!(now["bounds"]["max_spaces"], 7, "{now}");
    let own = user("pub-plain", Some("member"));
    let review = hub.prepared("gown", STALE, own).await;
    perform(&review, None).await.unwrap();
    assert_eq!(role_of(&hub, "pub-plain").await.as_deref(), Some("member"));
}

/// A clock that ends in a panic for the task that makes the changes of a
/// review, and for no other.
struct Stops(std::sync::atomic::AtomicBool);

impl openseat_auth::Clock for Stops {
    fn now(&self) -> i64 {
        if self.0.load(std::sync::atomic::Ordering::SeqCst) {
            let here = std::backtrace::Backtrace::force_capture().to_string();
            assert!(!here.contains("used_and_made"), "the test stops the review");
        }
        openseat_auth::SystemClock.now()
    }
}

/// A review whose task ended in a panic says that it did, and one that never
/// ended says what to do: neither says that a change was refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_review_that_the_hub_stopped_in_says_to_look_first() {
    let clock = Arc::new(Stops(std::sync::atomic::AtomicBool::new(false)));
    let hub = Hub::start_at(clock.clone()).await;
    let hub = galaxy_world::world_on(hub).await;
    let look = "Look at what was made before you prepare it again";
    let own = || user("pub-plain", Some("member"));
    let review = hub.prepared("gown", STALE, own()).await;
    clock.0.store(true, std::sync::atomic::Ordering::SeqCst);
    let (status, page) = hub.agree(&review, "analytics").await;
    clock.0.store(false, std::sync::atomic::Ordering::SeqCst);
    assert!(status >= 400, "{status}: {page}");
    assert!(page.contains("Look at what was made"), "{page}");
    assert_eq!(hub.ended(&review).await, "deploy.interrupted");
    let page = hub.used_page(&review).await;
    assert!(page.contains(look), "{page}");
    assert!(!page.contains("was refused"), "{page}");

    // The Hub stopped before it could say how it ended.
    let review = hub.prepared("gown", STALE, own()).await;
    let store = &hub.app.store;
    let row = store.review(&review.id).await.unwrap().unwrap();
    let used = store.use_review(&row.id, row.session_id, hub.app.now());
    assert!(used.await.unwrap().is_some());
    let page = hub.used_page(&review).await;
    assert!(page.contains(look), "{page}");

    // The database went away in the middle: the same.
    let outcome = "storage.database_unavailable 0+/1";
    store
        .finish_review(&row.id, outcome, hub.app.now())
        .await
        .unwrap();
    let page = hub.used_page(&review).await;
    assert!(page.contains(look), "{page}");
    assert!(!page.contains("was refused"), "{page}");
}

/// The row of a move holds no id of a group's member, and its page names so
/// many groups and no more.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_move_into_a_galaxy_of_many_groups_stays_small() {
    let hub = with_board().await;
    space(&hub, "gpub", "/api/v1/spaces", "desk").await;
    for n in 0..100 {
        let name = format!("many-{n:03}");
        let made = json!({"name": name, "members": ["mgr"]});
        let made = hub.post("adm", "/api/v1/groups", made).await;
        assert_eq!(made.outcome(), (201, None), "{}", made.json());
        let group = hub.app.store.group_by_name(&name).await.unwrap().unwrap();
        hub.join("analytics", Member::Group(group.id), "member")
            .await;
    }
    let into = moves("desk", json!({"galaxy": "analytics"}));
    let review = hub.prepared("gpub", STALE, into).await;
    let words = hub.words(&review).await;
    says(&words, "the group many-099 (id ");
    says(&words, " and 1 more");
    assert!(!words.iter().any(|w| w.contains("the group team")));
    let row = hub.app.store.review(&review.id).await.unwrap().unwrap();
    let member = hub.id_of("mgr").await.to_string();
    assert!(!row.changes.contains(&member), "{}", row.changes);
    // The group that the page does not name is noted all the same.
    let other = json!({"name": "team", "members": ["mgr"]});
    changed(&hub, "PUT", "/api/v1/groups/team", Some(other)).await;
    refused_as_changed(&hub, &review, "desk", "in a group not named").await;
}

/// A change of the galaxy has no page of one space to look at.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_of_a_galaxy_that_was_begun_sends_nobody_to_a_space() {
    let hub = with_board().await;
    let review = hub
        .prepared("adm", MINUTE, bounds(json!({"max_spaces": 7})))
        .await;
    let store = &hub.app.store;
    let row = store.review(&review.id).await.unwrap().unwrap();
    let used = store.use_review(&row.id, row.session_id, hub.app.now());
    assert!(used.await.unwrap().is_some());
    let id = openseat_types::id::ChangeId::new();
    store
        .finish_review(&row.id, &format!("begun {id}"), hub.app.now())
        .await
        .unwrap();
    let page = hub.used_page(&review).await;
    assert!(page.contains(&id.to_string()), "{page}");
    assert!(!page.contains("The space&#39;s page"), "{page}");
    assert!(!page.contains("The space's page"), "{page}");
    assert!(page.contains("the spaces it reaches"), "{page}");
}
