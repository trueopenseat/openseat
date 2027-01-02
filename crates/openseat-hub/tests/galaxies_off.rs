//! `galaxies.enabled = false` (galaxies, GX-78): every way to a galaxy is
//! refused with one answer once the caller is known, everything else works as
//! before, and a Hub that still has a galaxy does not start so.

mod common;
#[path = "common/galaxy_world.rs"]
mod galaxy_world;

use axum::http::StatusCode;
use galaxy_world::{Answer, Hub, MINUTE, config};
use openseat_hub::api::route_table::table;
use openseat_hub::state::App;
use openseat_hub::{check, startup};
use openseat_store::conformance;
use openseat_store::model::{Principal, QuotaMethod, Volume, VolumeState, VolumeStep};
use openseat_store::repo::{GalaxyRepo, UserRepo, VolumeRepo};
use serde_json::{Value, json};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

const OFF: &str = "[galaxies]\nenabled = false\n";
/// When the deleted volume of the test may be removed: 2100-01-01.
const HOLD_ENDS: i64 = 4_102_444_800_000;
const SAID: &str =
    "Galaxies are turned off on this Hub. An operator turns them on with `galaxies.enabled`.";

/// A Hub without galaxies, its administrator `adm`, the publisher `pub` and
/// the viewer `eye`, and the space `board` of `pub`.
async fn world() -> Hub {
    let mut hub = Hub::start(OFF).await;
    hub.account("pub", "publisher").await;
    hub.account("eye", "viewer").await;
    let body = json!({"name": "board", "type": "fastapi"});
    let made = hub.post("pub", "/api/v1/spaces", body).await;
    assert_eq!(made.outcome(), (201, None), "{}", made.json());
    hub
}

fn is_refused(answer: &Answer, what: &str) {
    let outcome = answer.outcome();
    assert_eq!(outcome, (403, Some("galaxy.turned_off")), "{what}");
    assert_eq!(answer.message(), SAID, "{what}");
}

/// The path of a route, with these for its space and for what else it names.
fn path_of(path: &str, space: &str) -> String {
    let parts: Vec<&str> = path
        .split('/')
        .map(|part| match part {
            _ if !part.starts_with('{') => part,
            _ if path.starts_with("/api/v1/spaces/{name}") && part == "{name}" => space,
            "{space}" => space,
            "{kind}" => "user",
            _ => "nosuch",
        })
        .collect();
    parts.join("/")
}

/// Each row that the table says is of galaxies, and each whose path or name
/// says so, with no body, whoever asks and whatever it names.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_route_of_galaxies_is_refused_once_the_caller_is_known() {
    let hub = world().await;
    let fresh = hub.dashboard("adm", 0).await;
    let stale = hub.dashboard("adm", 40 * MINUTE).await;
    let mut walked = 0;
    for row in table() {
        let path = row.route.path;
        let says = ["galax", "volume", "offer", "accept", "decline", "/mounts"]
            .iter()
            .any(|word| path.contains(word));
        // Every row that is of galaxies by what it is called is one for the
        // table too: a later route of galaxies cannot be forgotten.
        assert_eq!(row.of_galaxies(), says, "{} {path}", row.route.method);
        if !says {
            continue;
        }
        walked += 1;
        let method = row.route.method.to_string();
        for space in ["board", "nosuch"] {
            let path = path_of(path, space);
            let what = format!("{method} {path}");
            for token in ["adm", "pub", "eye"].map(|who| hub.token(who)) {
                let answer = hub.send(token, &method, &path, None, None).await;
                is_refused(&answer, &what);
            }
            for token in [&fresh, &stale] {
                let answer = hub.send(token, &method, &path, None, None).await;
                is_refused(&answer, &format!("{what} by the dashboard"));
            }
            for token in ["", "ost_nobody"] {
                let answer = hub.send(token, &method, &path, None, None).await;
                assert_eq!(answer.status, StatusCode::UNAUTHORIZED, "{what}");
            }
        }
    }
    assert!(walked >= 27, "{walked}");
    // A whole request is refused as an empty one is.
    let body = json!({"name": "analytics"});
    for who in ["adm", "pub"] {
        let answer = hub.post(who, "/api/v1/galaxies", body.clone()).await;
        is_refused(&answer, "a galaxy made");
    }
    let list = "/api/v1/spaces?galaxy=analytics";
    is_refused(&hub.get("adm", list).await, list);
    is_refused(&hub.get("eye", list).await, list);
    let nobody = hub.send("", "GET", list, None, None).await;
    assert_eq!(nobody.status, StatusCode::UNAUTHORIZED);
    assert!(hub.app.store.list_galaxies().await.unwrap().is_empty());
}

/// The dashboard changes a galaxy only by a review: none is made, whoever
/// asks, however long ago they signed in, and whether or not there is such a
/// space.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_review_of_a_galaxy_is_prepared() {
    let hub = world().await;
    let volume = json!({"name": "models", "kind": "process", "quota": 1 << 20});
    let changes: Vec<(&str, Value)> = vec![
        (
            "member",
            json!({"kind": "galaxy_member", "galaxy": "nosuch", "principal_kind": "user", "principal": "pub", "role": "member"}),
        ),
        (
            "no member",
            json!({"kind": "galaxy_member", "galaxy": "nosuch", "principal_kind": "user", "principal": "pub", "role": null}),
        ),
        (
            "bounds",
            json!({"kind": "galaxy_bounds", "galaxy": "nosuch", "bounds": {"max_spaces": 5}}),
        ),
        (
            "make",
            json!({"kind": "volume_create", "galaxy": "nosuch", "volume": volume}),
        ),
        (
            "change",
            json!({"kind": "volume_update", "galaxy": "nosuch", "volume": "models", "update": {"quota": 1 << 21}}),
        ),
        (
            "delete",
            json!({"kind": "volume_delete", "galaxy": "nosuch", "volume": "models"}),
        ),
        (
            "restore",
            json!({"kind": "volume_restore", "galaxy": "nosuch", "volume": "models"}),
        ),
    ];
    for (what, change) in changes {
        for (who, age) in [("adm", 0), ("adm", 40 * MINUTE), ("pub", 0)] {
            let body = json!({"changes": [change]});
            let (_, answer) = hub.ask_review(who, age, body).await;
            is_refused(&answer, what);
        }
    }
    let of_a_space = [
        json!({"kind": "space_move", "to": {"galaxy": "nosuch"}}),
        json!({"kind": "space_move", "to": {"account": "eye"}}),
        json!({"kind": "space_move", "to": "me"}),
        json!({"kind": "volume_mount", "galaxy": "nosuch", "volume": "models", "mount": {"path": "/mnt/models", "read_only": false}}),
        json!({"kind": "volume_mount", "galaxy": "nosuch", "volume": "models"}),
    ];
    for change in of_a_space {
        for space in ["board", "nosuch"] {
            let body = json!({"space": space, "changes": [change]});
            let (_, answer) = hub.ask_review("pub", 0, body).await;
            is_refused(&answer, &change.to_string());
        }
    }
    let settings = json!({"space": "board", "changes": [{"kind": "access", "visibility": "internal", "rules": []}]});
    let (_, other) = hub.ask_review("pub", 0, settings).await;
    assert_ne!(other.code.as_deref(), Some("galaxy.turned_off"));
}

/// Spaces, their access, the roles and the list of spaces are as on any Hub.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn everything_else_works_as_before() {
    let hub = world().await;
    let meta = hub.get("pub", "/api/v1/meta").await;
    assert_eq!(meta.json()["galaxies"], false);
    assert_eq!(hub.get("adm", "/api/v1/spaces").await.names(), ["board"]);
    let shown = hub.get("pub", "/api/v1/spaces/board").await.json();
    assert_eq!(shown["owner"], "pub", "{shown}");
    let access = hub.get("pub", "/api/v1/spaces/board/access").await;
    assert_eq!(access.outcome(), (200, None));
    let body = json!({"visibility": "private", "rules": [
        {"principal_kind": "user", "principal": "pub", "role": "owner"},
        {"principal_kind": "user", "principal": "eye", "role": "viewer"},
    ]});
    let revision = access.json()["revision"].as_i64().unwrap();
    let path = "/api/v1/spaces/board/access";
    let put = hub.change("pub", "PUT", path, revision, Some(body)).await;
    assert_eq!(put.outcome(), (200, None), "{}", put.json());
    assert_eq!(hub.get("eye", "/api/v1/spaces").await.names(), ["board"]);
    // The roles of galaxies stay: they are rows of this Hub's database.
    let roles = hub.get("adm", "/api/v1/roles?kind=galaxy").await;
    assert_eq!(roles.status, StatusCode::OK);
    let space = hub.get("adm", "/api/v1/spaces/nosuch").await;
    assert_eq!(space.outcome(), (404, Some("request.not_found")));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hub_has_galaxies_unless_it_is_told_otherwise() {
    let hub = Hub::start("").await;
    let meta = hub.get("adm", "/api/v1/meta").await;
    assert_eq!(meta.json()["galaxies"], true);
    let body = json!({"name": "analytics"});
    let made = hub.post("adm", "/api/v1/galaxies", body).await;
    assert_eq!(made.outcome(), (201, None), "{}", made.json());
    let list = hub.get("adm", "/api/v1/galaxies").await;
    assert_eq!(list.names(), ["analytics"]);
}

/// The Hub of `dir`, or why it does not start. The value keeps it a member.
async fn started(dir: &Path, extra: &str) -> Result<Arc<App>, String> {
    let app = startup::build(config(dir, extra), None).await;
    app.map_err(|why| why.to_string())
}

async fn stopped(app: Arc<App>) {
    app.events.flush().await;
    let end = async {
        app.holding.release(false).await;
        app.store.close().await;
    };
    let ended = tokio::time::timeout(Duration::from_secs(20), end).await;
    ended.expect("the Hub stops");
}

/// A Hub that has a galaxy, and one that has a deleted volume, neither starts
/// with galaxies turned off nor passes `check`; once the last is gone it does.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hub_with_a_galaxy_does_not_start_without_galaxies() {
    let dir = tempfile::Builder::new()
        .prefix("osh")
        .tempdir_in("/tmp")
        .unwrap();
    let refused = async |words: &[&str]| {
        let Err(why) = started(dir.path(), OFF).await else {
            panic!("the Hub started")
        };
        let (text, ok) = check::report(&config(dir.path(), OFF)).await;
        assert!(!ok, "{text}");
        assert!(text.contains("galaxies: turned off\n  PROBLEM: "), "{text}");
        for word in words {
            assert!(why.contains(word), "{word}: {why}");
            assert!(text.contains(word), "{word}: {text}");
        }
    };
    let passes = async |extra: &str| {
        let (text, _) = check::report(&config(dir.path(), extra)).await;
        assert!(!text.contains("galaxies.enabled"), "{text}");
        assert!(!text.contains("there is a galaxy"), "{text}");
        text
    };
    // Before the first start there is no database, and no galaxy.
    assert!(passes(OFF).await.contains("galaxies: turned off\n"));
    let app = started(dir.path(), "").await.unwrap();
    let store = &app.store;
    let owner = conformance::user("gown");
    store.insert_user(&owner).await.unwrap();
    let mut galaxies = Vec::new();
    for n in 1..=12 {
        let mut galaxy = conformance::galaxy(&format!("team-{n:02}"));
        galaxy.bounds.volume_quota = 1 << 30;
        let member = conformance::galaxy_member(&galaxy, Principal::User(owner.id), "owner");
        store.insert_galaxy(&galaxy, &member, 100).await.unwrap();
        galaxies.push(galaxy);
    }
    stopped(app).await;
    assert!(!passes("").await.contains("galaxies: turned off"));
    refused(&[
        "12 galaxies: `team-01`, ",
        "`team-10` and 2 others",
        "`openseat galaxy delete`",
    ])
    .await;

    // One galaxy is left, with nothing but a deleted volume.
    let app = started(dir.path(), "").await.unwrap();
    let store = &app.store;
    for galaxy in &galaxies[1..] {
        store
            .delete_galaxy(galaxy.id, galaxy.revision)
            .await
            .unwrap();
    }
    let volume = Volume {
        id: openseat_types::id::VolumeId::new(),
        created_at: 1,
        updated_at: 1,
        revision: 1,
        galaxy_id: galaxies[0].id,
        name: "models".into(),
        kind: "process".into(),
        backend: None,
        quota_bytes: 1 << 20,
        method: QuotaMethod::Measured,
        shared_writers: false,
        state: VolumeState::Creating,
        group_id: None,
        project_id: None,
        used_bytes: None,
        unshared_files: None,
        measured_at: None,
        delete_after: None,
    };
    store.insert_volume(&volume, None).await.unwrap();
    let made = VolumeStep::Made {
        group_id: None,
        project_id: None,
    };
    let volume = store
        .step_volume(volume.id, volume.state, made, 1)
        .await
        .unwrap();
    store
        .delete_volume(volume.id, volume.revision, HOLD_ENDS, 2)
        .await
        .unwrap();
    stopped(app).await;
    refused(&["the galaxy `team-01`", "one is now: `models`", "2100-01-01"]).await;

    let app = started(dir.path(), "").await.unwrap();
    let store = &app.store;
    for (from, step) in [
        (VolumeState::Deleting, VolumeStep::Remove),
        (VolumeState::Removing, VolumeStep::Removed),
    ] {
        store
            .step_volume(volume.id, from, step, HOLD_ENDS)
            .await
            .unwrap();
    }
    let galaxy = store.galaxy_by_name("team-01").await.unwrap().unwrap();
    store
        .delete_galaxy(galaxy.id, galaxy.revision)
        .await
        .unwrap();
    stopped(app).await;
    assert!(passes(OFF).await.contains("galaxies: turned off\n"));
    stopped(started(dir.path(), OFF).await.unwrap()).await;
}
