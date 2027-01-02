//! The volumes of a galaxy over the API (GX3; design `galaxies.md`, part A §5
//! and §7): who makes, counts, mounts and deletes them, what each refusal is
//! called, and what nobody learns.

mod common;
#[path = "common/galaxy_world.rs"]
mod galaxy_world;

use galaxy_world::{ANALYTICS, Answer, Hub, MINUTE, world_on, world_with};
use http_body_util::BodyExt;
use openseat_dispatch::{Clock, SystemClock};
use openseat_exec::backend::VolumeSupport;
use openseat_exec::fake::FakeBackend;
use openseat_exec::set::KindBackend;
use openseat_hub::startup;
use openseat_store::conformance;
use openseat_store::model::{
    ClaimReason, Claimed, EndedWhy, HostMark, JoinRule, NewMember, NodeId, PlaceClaim, PlaceLimits,
    Principal as Member, Release, Space,
};
use openseat_store::repo::{
    BackendRepo, DeploymentRepo, GalaxyRepo, MemberRepo, PlacementRepo, SpaceRepo, VolumeRepo,
};
use openseat_types::id::GalaxyId;
use openseat_types::{Error, ErrorCode};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tower::ServiceExt;

const VOLUMES: &str = "/api/v1/galaxies/analytics/volumes";
const SHARED: &str = "/api/v1/galaxies/analytics/volumes/shared";
const MIB: u64 = 1024 * 1024;

/// Quotas that are only counted, which is all the backend of these tests
/// has, and room for the volumes of the galaxies.
const MEASURED: &str = "[storage]\nmeasured_quotas = true\n\
    [galaxies.default_bounds]\nvolume_quota = \"1GiB\"\n";

/// The two spaces of `analytics`, on the backend of the tests, and the volume
/// `shared` in no space.
async fn world() -> Hub {
    let hub = world_with(MEASURED).await;
    for name in ["ingest", "board"] {
        placed_space(&hub, name).await;
    }
    volume(&hub, "shared").await;
    hub
}

async fn space(hub: &Hub, name: &str) -> Space {
    let found = hub.app.store.space_by_name(name).await.unwrap();
    found.expect("the space")
}

/// A space of the galaxy that `gpub` made, as after its first deployment.
async fn placed_space(hub: &Hub, name: &str) {
    let made = hub
        .post(
            "gpub",
            &format!("{ANALYTICS}/spaces"),
            json!({"name": name, "type": "fastapi"}),
        )
        .await;
    assert_eq!(made.outcome(), (201, None), "{}", made.json());
    let id = space(hub, name).await.id;
    let on = hub.app.store.record_space_backend(id, "testing").await;
    assert_eq!(on.unwrap(), "testing");
}

fn body_of(name: &str) -> Value {
    json!({"name": name, "kind": "process", "quota": 50 * MIB})
}

async fn volume(hub: &Hub, name: &str) -> Value {
    let made = hub.post("gown", VOLUMES, body_of(name)).await;
    assert_eq!(made.outcome(), (201, None), "{}", made.json());
    made.json()
}

fn mount_path(volume: &str, space: &str) -> String {
    format!("{VOLUMES}/{volume}/mounts/{space}")
}

async fn mount(hub: &Hub, who: &str, volume: &str, space: &str, read_only: bool) -> Answer {
    let body = json!({"path": format!("/mnt/{volume}"), "read_only": read_only});
    let path = mount_path(volume, space);
    hub.send(hub.token(who), "PUT", &path, None, Some(body))
        .await
}

async fn unmount(hub: &Hub, who: &str, volume: &str, space: &str) -> Answer {
    let path = mount_path(volume, space);
    hub.send(hub.token(who), "DELETE", &path, None, None).await
}

/// Where the backend of the tests keeps the volume.
async fn tree(hub: &Hub, name: &str) -> PathBuf {
    let galaxy = hub.app.store.galaxy_by_name("analytics").await.unwrap();
    let galaxy = galaxy.unwrap().id;
    let volume = hub.app.store.volume_by_name(galaxy, name).await.unwrap();
    hub.app.layout.process_volume(volume.unwrap().id)
}

/// The nine requests: the eight routes, and the volume that is counted now.
/// Those that change are refused after the check of who asks: at a revision
/// that nothing has, under a name that is taken, for a volume that is not
/// deleted, at a path that is no volume's, for a mount that is not there.
fn nine() -> [(&'static str, String, Option<i64>, Option<Value>); 9] {
    let at = mount_path("shared", "board");
    let quota = json!({"quota": 60 * MIB});
    [
        ("GET", VOLUMES.into(), None, None),
        ("GET", SHARED.into(), None, None),
        ("GET", format!("{SHARED}?measure=true"), None, None),
        ("POST", VOLUMES.into(), None, Some(body_of("shared"))),
        ("PATCH", SHARED.into(), Some(999), Some(quota)),
        ("DELETE", SHARED.into(), Some(999), None),
        ("POST", format!("{SHARED}/restore"), None, Some(json!({}))),
        (
            "PUT",
            at.clone(),
            None,
            Some(json!({"path": "/etc", "read_only": true})),
        ),
        ("DELETE", at, None, None),
    ]
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_route_of_volumes_by_every_account() {
    let hub = world().await;
    const OK: (u16, Option<&str>) = (200, None);
    const NO: (u16, Option<&str>) = (403, Some("auth.forbidden"));
    const NONE: (u16, Option<&str>) = (404, Some("galaxy.not_found"));
    const STALE: (u16, Option<&str>) = (409, Some("conflict.revision"));
    const TAKEN: (u16, Option<&str>) = (409, Some("conflict.name_taken"));
    const PATH: (u16, Option<&str>) = (400, Some("volume.path_invalid"));
    const NO_MOUNT: (u16, Option<&str>) = (404, Some("volume.not_found"));
    let manages = |restore| [OK, OK, OK, TAKEN, STALE, STALE, restore, PATH, NO_MOUNT];
    let sees = [OK, OK, NO, NO, NO, NO, NO, NO, NO];
    // The restore needs a server's permission, which is asked first.
    let hidden = [NONE, NONE, NONE, NONE, NONE, NONE, NO, NONE, NONE];
    let table = [
        ("adm", manages(STALE)),
        ("mgr", hidden),
        ("gown", manages(NO)),
        ("gadm", manages(NO)),
        ("gpub", sees),
        ("gmem", sees),
        ("pub-plain", hidden),
        ("vwr", sees),
    ];
    for (who, want) in table {
        for ((method, path, revision, body), want) in nine().into_iter().zip(want) {
            let token = hub.token(who);
            let ask = |path: String| {
                let body = body.clone();
                let hub = &hub;
                async move { hub.send(token, method, &path, revision, body).await }
            };
            let answer = ask(path.clone()).await;
            let said = String::from_utf8_lossy(&answer.body).into_owned();
            assert_eq!(answer.outcome(), want, "{who}: {method} {path}: {said}");
            // A volume that is not there, and a text that is no volume's
            // name, are told apart by nobody who may not see the galaxy.
            if answer.code.as_deref() == Some("galaxy.not_found") {
                for (from, to) in [
                    ("shared", "nosuch"),
                    ("shared", "No_Such"),
                    ("analytics", "nosuch"),
                    ("analytics", "No_Such"),
                ] {
                    let other = path.replace(from, to);
                    let missing = ask(other.clone()).await;
                    assert_eq!(missing.outcome(), answer.outcome(), "{who}: {other}");
                    assert_eq!(missing.message(), answer.message(), "{who}: {other}");
                }
            }
        }
    }
    // Whoever may ask is told so of a volume that is not there; a name that
    // is no name has the same answer.
    for (method, path, revision, body) in nine() {
        if !path.contains("shared") {
            continue;
        }
        let body = body.map(|b| match path.contains("mounts") {
            true => json!({"path": "/mnt/x", "read_only": true}),
            false => b,
        });
        for name in ["nosuch", "No_Such"] {
            let path = path.replace("shared", name);
            let answer = hub
                .send(hub.token("adm"), method, &path, revision, body.clone())
                .await;
            assert_eq!(answer.outcome(), NO_MOUNT, "{method} {path}");
        }
    }
    // Nothing was changed.
    let shown = hub.get("gmem", SHARED).await.json();
    assert_eq!(shown["revision"], 2, "{shown}");
    assert_eq!(shown["mounts"], json!([]));
}

/// A volume from its creation to its end: what each answer holds, and what
/// is recorded.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_volume_is_made_mounted_deleted_and_restored() {
    let hub = world().await;
    let shown = hub.get("gmem", SHARED).await.json();
    assert_eq!(shown["name"], "shared");
    assert_eq!(shown["kind"], "process");
    assert_eq!(shown["method"], "measured");
    assert_eq!(shown["state"], "ready");
    assert_eq!(shown["quota"], 50 * MIB);
    for absent in ["delete_after", "warnings"] {
        assert!(shown.get(absent).is_none(), "{shown}");
    }
    // What it holds is counted when it is asked.
    let file = tree(&hub, "shared").await.join("a file");
    std::fs::write(file, vec![1_u8; 100_000]).unwrap();
    let measured = hub.get("gadm", &format!("{SHARED}?measure=true")).await;
    assert_eq!(measured.outcome(), (200, None), "{}", measured.json());
    let measured = measured.json();
    assert!(measured["used"].as_u64().unwrap() >= 100_000, "{measured}");
    assert!(measured["measured_at"].is_string(), "{measured}");
    let unknown = hub.get("gadm", &format!("{SHARED}?measured=true")).await;
    assert_eq!(unknown.outcome(), (400, Some("request.invalid")));

    // No instance runs, so the answer to a mount is the volume, with what to
    // beware of.
    let mounted = mount(&hub, "gown", "shared", "ingest", false).await;
    assert_eq!(mounted.outcome(), (200, None), "{}", mounted.json());
    let mounted = mount(&hub, "gown", "shared", "board", true).await;
    assert_eq!(mounted.outcome(), (200, None), "{}", mounted.json());
    let mounted = mounted.json();
    let warned = mounted["warnings"][0].as_str().unwrap();
    assert!(warned.contains("read-only"), "{mounted}");
    let mounts = json!([
        {"space": "board", "path": "/mnt/shared", "read_only": true},
        {"space": "ingest", "path": "/mnt/shared", "read_only": false},
    ]);
    assert_eq!(mounted["mounts"], mounts);
    let listed = hub.get("vwr", VOLUMES).await.json();
    assert_eq!(listed[0]["mounts"], mounts, "{listed}");
    assert!(listed[0].get("warnings").is_none(), "{listed}");
    // The space lists the mount for who reads its settings, and says to the
    // others that it does not tell.
    let of_space = json!([{"volume": "shared", "path": "/mnt/shared", "read_only": true}]);
    let board = hub.get("gpub", "/api/v1/spaces/board").await.json();
    assert_eq!(board["mounts"], of_space, "{board}");
    let board = hub.get("gmem", "/api/v1/spaces/board").await.json();
    assert!(board.get("mounts").is_none(), "{board}");

    let revision = listed[0]["revision"].as_i64().unwrap();
    let wide = json!({"quota": 70 * MIB, "shared_writers": true});
    let changed = hub.change("gown", "PATCH", SHARED, revision, Some(wide));
    let changed = changed.await;
    assert_eq!(changed.outcome(), (200, None), "{}", changed.json());
    let changed = changed.json();
    assert_eq!(changed["quota"], 70 * MIB);
    assert_eq!(changed["shared_writers"], true);
    let warned = changed["warnings"][0].as_str().unwrap();
    assert!(warned.contains("SQLite"), "{changed}");
    let revision = changed["revision"].as_i64().unwrap();
    let nothing = hub.change("gown", "PATCH", SHARED, revision, Some(json!({})));
    assert_eq!(nothing.await.outcome(), (400, Some("request.invalid")));
    let absent = hub
        .send(hub.token("gown"), "DELETE", SHARED, None, None)
        .await;
    assert_eq!(absent.outcome(), (400, Some("request.invalid")));

    for space in ["ingest", "board"] {
        let ended = unmount(&hub, "gown", "shared", space).await;
        assert_eq!(ended.outcome(), (200, None), "{}", ended.json());
    }
    let before = hub.app.now();
    let deleted = hub.change("gown", "DELETE", SHARED, revision, None).await;
    assert_eq!(deleted.outcome(), (200, None), "{}", deleted.json());
    let deleted = deleted.json();
    assert_eq!(deleted["state"], "deleting");
    let until: openseat_types::api::Timestamp =
        deleted["delete_after"].as_str().unwrap().parse().unwrap();
    let held = until.as_millis() - before;
    assert!((24 * 60 * MINUTE..24 * 60 * MINUTE + 10 * MINUTE).contains(&held));
    // It is listed while it can be restored, and restored by who manages the
    // galaxies of the server.
    let listed = hub.get("gmem", VOLUMES).await.json();
    assert_eq!(listed[0]["delete_after"], deleted["delete_after"]);
    let restore = format!("{SHARED}/restore");
    let refused = hub.post("gown", &restore, json!({})).await;
    assert_eq!(refused.outcome(), (403, Some("auth.forbidden")));
    assert!(refused.message().contains("`server.galaxies.manage`"));
    let restored = hub.post("adm", &restore, json!({})).await;
    assert_eq!(restored.outcome(), (200, None), "{}", restored.json());
    let restored = restored.json();
    assert_eq!(restored["state"], "ready");
    assert!(restored.get("delete_after").is_none(), "{restored}");

    // The events tell who, and from where.
    hub.app.events.flush().await;
    let events = hub.get("gown", &format!("{ANALYTICS}/events")).await.json();
    let events = events["items"].as_array().unwrap();
    for (kind, by) in [
        ("volume.created", "gown"),
        ("volume.mounted", "gown"),
        ("volume.resized", "gown"),
        ("volume.unmounted", "gown"),
        ("volume.deleted", "gown"),
        ("volume.restored", "adm"),
    ] {
        let event = events.iter().find(|e| e["kind"] == kind);
        let event = event.unwrap_or_else(|| panic!("no {kind}: {events:?}"));
        assert_eq!(event["actor"], by, "{event}");
    }
}

/// The two permissions of a mount: each alone is refused, and names the
/// other.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_mount_needs_both_permissions() {
    let mut hub = world().await;
    let role = |name: &str, space_role: Value| {
        json!({
            "kind": "galaxy", "name": name, "space_role": space_role,
            "permissions": ["galaxy.open", "galaxy.volumes.manage"],
        })
    };
    for role in [role("keeper", json!("viewer")), role("blind", Value::Null)] {
        let made = hub.post("adm", "/api/v1/roles", role).await;
        assert_eq!(made.outcome(), (201, None), "{}", made.json());
    }
    for (name, role) in [("keeper", "keeper"), ("blind", "blind")] {
        let id = hub.account(name, "publisher").await;
        hub.join("analytics", Member::User(id), role).await;
    }
    let both = async |who: &str, space: &str| {
        [
            mount(&hub, who, "shared", space, true).await,
            unmount(&hub, who, "shared", space).await,
        ]
    };
    for (who, missing) in [
        ("keeper", "`space.settings.edit`"),
        ("gpub", "`galaxy.volumes.manage`"),
    ] {
        for refused in both(who, "board").await {
            let said = refused.message();
            assert_eq!(refused.outcome(), (403, Some("auth.forbidden")), "{said}");
            assert!(said.contains(missing), "{who}: {said}");
        }
    }
    // Of a space that they may not open, that is another's, or that is not
    // there, all are told the same.
    let personal = json!({"name": "sales", "type": "fastapi"});
    let made = hub.post("pub-plain", "/api/v1/spaces", personal).await;
    assert_eq!(made.outcome(), (201, None));
    for (who, spaces) in [
        ("blind", &["board", "sales", "nosuch", "No_Such"][..]),
        ("gown", &["sales", "nosuch", "No_Such"]),
        ("adm", &["sales", "nosuch"]),
    ] {
        for space in spaces {
            for refused in both(who, space).await {
                let want = (404, Some("galaxy.space_not_in"));
                assert_eq!(refused.outcome(), want, "{who}: {space}");
                let first = both(who, "nosuch").await;
                assert_eq!(refused.message(), first[0].message(), "{who}: {space}");
            }
        }
    }
    let shown = hub.get("gown", SHARED).await.json();
    assert_eq!(shown["mounts"], json!([]));
    for done in both("gadm", "board").await {
        assert_eq!(done.outcome(), (200, None), "{}", done.json());
    }
}

/// Whoever sees the galaxy sees the names of the spaces that mount its
/// volumes, also of one they may not open: `galaxy.open` gives the volumes
/// and their mounts (design, §3).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_mounts_are_shown_with_the_galaxy() {
    let mut hub = world().await;
    let role = json!({"kind": "galaxy", "name": "blind", "permissions": ["galaxy.open"]});
    let made = hub.post("adm", "/api/v1/roles", role).await;
    assert_eq!(made.outcome(), (201, None), "{}", made.json());
    let id = hub.account("blind", "publisher").await;
    hub.join("analytics", Member::User(id), "blind").await;
    let mounted = mount(&hub, "gown", "shared", "ingest", false).await;
    assert_eq!(mounted.outcome(), (200, None));
    let missing = hub.get("blind", "/api/v1/spaces/ingest").await;
    assert_eq!(missing.outcome(), (404, Some("request.not_found")));
    let shown = hub.get("blind", SHARED).await.json();
    assert_eq!(shown["mounts"][0]["space"], "ingest", "{shown}");
}

fn has(answer: &Answer, code: &str, says: &[&str]) {
    let said = answer.message();
    assert_eq!(answer.code.as_deref(), Some(code), "{said}");
    for part in says {
        assert!(said.contains(part), "{code}: `{part}` is not in: {said}");
    }
}

/// The ten refusals of volumes over the API, each with its status and with
/// what to change.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_refusal_has_its_code() {
    let hub = world().await;
    let missing = hub.get("gown", &format!("{VOLUMES}/nosuch")).await;
    has(&missing, "volume.not_found", &["volume list"]);
    assert_eq!(missing.status, 404);

    let relative = hub
        .send(
            hub.token("gown"),
            "PUT",
            &mount_path("shared", "board"),
            None,
            Some(json!({"path": "/srv/data", "read_only": true})),
        )
        .await;
    has(&relative, "volume.path_invalid", &["/mnt"]);
    assert_eq!(relative.status, 400);

    // A space that was never deployed has no backend yet.
    let made = hub
        .post(
            "gpub",
            &format!("{ANALYTICS}/spaces"),
            json!({"name": "new", "type": "fastapi"}),
        )
        .await;
    assert_eq!(made.outcome(), (201, None));
    let refused = mount(&hub, "gown", "shared", "new", true).await;
    has(&refused, "volume.backend_mismatch", &["deploy"]);
    assert_eq!(refused.status, 409);

    let first = mount(&hub, "gown", "shared", "ingest", false).await;
    assert_eq!(first.outcome(), (200, None), "{}", first.json());
    let second = mount(&hub, "gown", "shared", "board", false).await;
    has(&second, "volume.writer_taken", &["ingest", "read-only"]);
    assert_eq!(second.status, 409);
    let shown = hub.get("gown", SHARED).await.json();
    let revision = shown["revision"].as_i64().unwrap();
    let used = hub.change("gown", "DELETE", SHARED, revision, None).await;
    has(&used, "volume.in_use", &["ingest"]);
    assert_eq!(used.status, 409);
    assert_eq!(used.json()["detail"]["spaces"], json!(["ingest"]));

    let other = json!({"name": "units", "kind": "systemd", "quota": MIB});
    let refused = hub.post("gown", VOLUMES, other).await;
    has(&refused, "volume.unsupported", &["no backend", "`systemd`"]);
    assert_eq!(refused.status, 409);

    // Over the quota: only the one who writes already goes on.
    let small = json!({"name": "small", "kind": "process", "quota": 4096});
    let made = hub.post("gown", VOLUMES, small).await;
    assert_eq!(made.outcome(), (201, None), "{}", made.json());
    let file = tree(&hub, "small").await.join("large");
    std::fs::write(file, vec![1_u8; 100_000]).unwrap();
    let path = format!("{VOLUMES}/small");
    let counted = hub.get("gown", &format!("{path}?measure=true")).await;
    let counted = counted.json();
    assert_eq!(counted["state"], "over_quota", "{counted}");
    let refused = mount(&hub, "gown", "small", "board", false).await;
    has(&refused, "volume.over_quota", &["quota"]);
    assert_eq!(refused.status, 409);
    let revision = counted["revision"].as_i64().unwrap();
    let lower = json!({"quota": 1024});
    let refused = hub.change("gown", "PATCH", &path, revision, Some(lower));
    has(&refused.await, "volume.over_quota", &["quota"]);

    // Eight volumes in one space.
    let mut names = vec!["shared".to_owned()];
    for n in 1..=8 {
        let name = format!("more-{n}");
        volume(&hub, &name).await;
        names.push(name);
        if names.len() < 9 {
            let name = &names[names.len() - 1];
            let done = mount(&hub, "gown", name, "board", true).await;
            assert_eq!(done.outcome(), (200, None), "{}", done.json());
        }
    }
    let done = mount(&hub, "gown", "shared", "board", true).await;
    assert_eq!(done.outcome(), (200, None), "{}", done.json());
    let refused = mount(&hub, "gown", &names[8], "board", true).await;
    has(&refused, "volume.too_many", &["8"]);
    assert_eq!(refused.status, 400);
    // The bound of the galaxy: ten volumes.
    let refused = hub.post("gown", VOLUMES, body_of("eleventh")).await;
    has(&refused, "galaxy.at_limit", &[]);

    // More than the file system holds.
    let bounds = format!("{ANALYTICS}/bounds");
    let galaxy = hub.get("adm", ANALYTICS).await.json();
    let revision = galaxy["revision"].as_i64().unwrap();
    let wide = json!({"max_volumes": 100, "volume_quota": 1_u64 << 60});
    let set = hub.change("adm", "PUT", &bounds, revision, Some(wide));
    let set = set.await;
    assert_eq!(set.outcome(), (200, None), "{}", set.json());
    let huge = json!({"name": "huge", "kind": "process", "quota": 1_u64 << 59});
    let refused = hub.post("gown", VOLUMES, huge).await;
    has(&refused, "volume.no_room", &[]);
    assert_eq!(refused.status, 409);
}

/// Without the switch, a backend that only counts makes no volume.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_quota_that_cannot_be_kept_is_refused_with_the_switch() {
    let hub = world_with("[galaxies.default_bounds]\nvolume_quota = \"1GiB\"\n").await;
    let refused = hub.post("gown", VOLUMES, body_of("shared")).await;
    has(
        &refused,
        "volume.quota_unavailable",
        &["storage.measured_quotas"],
    );
    assert_eq!(refused.status, 409);
    assert_eq!(hub.get("gown", VOLUMES).await.json(), json!([]));
    // And without storage given to the galaxy, none either.
    let hub = world_with("[storage]\nmeasured_quotas = true\n").await;
    let refused = hub.post("gown", VOLUMES, body_of("shared")).await;
    has(&refused, "galaxy.at_limit", &[]);
}

/// A node of a release without galaxies would run a space without its
/// volumes: nothing is made or mounted while one is alive, and what is there
/// can still be taken away.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_mixed_cluster_makes_no_volume() {
    let hub = world().await;
    let mounted = mount(&hub, "gown", "shared", "ingest", true).await;
    assert_eq!(mounted.outcome(), (200, None));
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
        node_timeout: Duration::from_secs(30),
        succeeds: None,
    };
    hub.app.store.join_member(&node, &rule).await.unwrap();
    for who in ["gown", "adm"] {
        for refused in [
            hub.post(who, VOLUMES, body_of("new")).await,
            mount(&hub, who, "shared", "board", true).await,
        ] {
            let want = (409, Some("galaxy.cluster_mixed"));
            assert_eq!(refused.outcome(), want, "{who}");
        }
    }
    let ended = unmount(&hub, "gown", "shared", "ingest").await;
    assert_eq!(ended.outcome(), (200, None), "{}", ended.json());
}

/// A count can take minutes: one of a galaxy and two of a backend at once,
/// and what holds the places holds back nothing else.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn few_volumes_are_counted_at_once() {
    let hub = world().await;
    let measures = &hub.app.measures;
    let path = format!("{SHARED}?measure=true");
    let galaxy = hub.app.store.galaxy_by_name("analytics").await.unwrap();
    let own = measures.begin(galaxy.unwrap().id, "another").unwrap();
    let refused = hub.get("gown", &path).await;
    has(
        &refused,
        "deploy.in_progress",
        &["of this galaxy", "Try again"],
    );
    drop(own);
    let taken = [(); 2].map(|()| measures.begin(GalaxyId::new(), "process").unwrap());
    let refused = hub.get("gown", &path).await;
    has(
        &refused,
        "deploy.in_progress",
        &["same backend", "Try again"],
    );
    assert_eq!(refused.status, 409);
    for path in [SHARED, VOLUMES] {
        assert_eq!(hub.get("gown", path).await.outcome(), (200, None));
    }
    drop(taken);
    let counted = hub.get("gown", &path).await;
    assert_eq!(counted.outcome(), (200, None), "{}", counted.json());
    // Each place is given back.
    assert_eq!(measures.going(), 0);
}

/// The dashboard reads the volumes, and changes nothing but by a review; a
/// count is a change of the galaxy's storage for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dashboard_token_reads_the_volumes_and_changes_nothing() {
    let hub = world().await;
    let token = hub.dashboard("gown", MINUTE).await;
    for (method, path, revision, body) in nine() {
        let answer = hub.send(&token, method, &path, revision, body).await;
        let want = match (method, path.contains("measure")) {
            ("GET", false) => (200, None),
            ("GET", true) => (403, Some("auth.forbidden")),
            _ => (403, Some("auth.review_required")),
        };
        assert_eq!(answer.outcome(), want, "{method} {path}");
    }
}

/// A connection of the test's own to the database of this Hub.
enum Direct {
    Postgres(sqlx::PgConnection),
    Sqlite(sqlx::SqliteConnection),
}

impl Direct {
    async fn to(hub: &Hub) -> Direct {
        use sqlx::Connection;
        let config = &hub.app.config.database;
        if config.kind == openseat_types::config::DatabaseKind::Sqlite {
            let file = hub.app.layout.database();
            let options = sqlx::sqlite::SqliteConnectOptions::new()
                .filename(file)
                .busy_timeout(Duration::from_secs(10));
            let made = sqlx::SqliteConnection::connect_with(&options).await;
            return Direct::Sqlite(made.unwrap());
        }
        let mut options = sqlx::postgres::PgConnectOptions::new_without_pgpass()
            .host(config.host.as_deref().unwrap())
            .port(config.port)
            .username(&config.user)
            .database(&config.name)
            .options([("search_path", &config.schema)]);
        options = match &config.tls_ca_file {
            Some(ca) => options
                .ssl_mode(sqlx::postgres::PgSslMode::VerifyCa)
                .ssl_root_cert(ca),
            None => options.ssl_mode(sqlx::postgres::PgSslMode::Disable),
        };
        if let Some(file) = &config.password_file {
            options = options.password(std::fs::read_to_string(file).unwrap().trim());
        }
        let made = sqlx::PgConnection::connect_with(&options).await;
        Direct::Postgres(made.unwrap())
    }

    async fn run(&mut self, sql: &str) {
        use sqlx::Executor;
        match self {
            Direct::Postgres(at) => drop(
                at.execute(sqlx::raw_sql(sqlx::AssertSqlSafe(sql)))
                    .await
                    .unwrap(),
            ),
            Direct::Sqlite(at) => drop(
                at.execute(sqlx::raw_sql(sqlx::AssertSqlSafe(sql)))
                    .await
                    .unwrap(),
            ),
        }
    }
}

/// The fake as the backend `testing`, whose volumes the store takes for those
/// of the kind `process`: it stores none of the kind `test`.
async fn world_of(fake: &FakeBackend, extra: &str) -> Hub {
    let given: Arc<dyn KindBackend> = Arc::new(fake.clone());
    let given = vec![("testing".to_owned(), given)];
    let hub = Hub::start_on(extra, given, Arc::new(SystemClock::new())).await;
    let hub = world_on(hub).await;
    as_process(&hub).await;
    hub
}

async fn as_process(hub: &Hub) {
    let mut direct = Direct::to(hub).await;
    direct
        .run("UPDATE backends SET kind = 'process' WHERE name = 'testing'")
        .await;
}

async fn until(what: &str, seconds: u64, done: impl AsyncFn() -> bool) {
    let began = std::time::Instant::now();
    while !done().await {
        let waited = began.elapsed();
        assert!(waited < Duration::from_secs(seconds), "never: {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

const STORAGE: &str = "[galaxies.default_bounds]\nvolume_quota = \"1GiB\"\n";

fn fails_at(path: &str) -> Option<Error> {
    let said = format!("cannot open `{path}`: denied");
    Some(Error::new(ErrorCode::InstanceLost, said))
}

/// What a backend says of the host's directories is for administrators: in
/// the refusals, in the warnings and in the events, also where the host keeps
/// volumes below `/mnt`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_an_administrator_is_told_a_path_of_the_host() {
    const HOST: &str = "/mnt/pool/volumes";
    let fake = FakeBackend::new();
    let extra = format!("[storage]\nvolumes_dir = \"{HOST}\"\n{STORAGE}");
    let hub = world_of(&fake, &extra).await;

    fake.set_volume_error("create_volume", fails_at(HOST));
    let told = hub.post("adm", VOLUMES, body_of("lost-1")).await;
    has(&told, "instance.lost", &[HOST]);
    let owner = hub.post("gown", VOLUMES, body_of("lost-2")).await;
    has(&owner, "instance.lost", &["ask an administrator"]);
    assert!(!owner.message().contains("/mnt"), "{}", owner.message());
    fake.set_volume_error("create_volume", None);
    volume(&hub, "shared").await;

    // The new quota is stored, and that is said to both.
    fake.set_volume_error("resize_volume", fails_at(HOST));
    for (who, quota, sees) in [("adm", 40, true), ("gown", 41, false)] {
        let revision = hub.get(who, SHARED).await.json()["revision"].as_i64();
        let body = json!({"quota": quota * MIB});
        let changed = hub
            .change(who, "PATCH", SHARED, revision.unwrap(), Some(body))
            .await;
        assert_eq!(changed.outcome(), (200, None), "{}", changed.json());
        let warnings = changed.json()["warnings"].to_string();
        assert!(warnings.contains("quota is stored"), "{warnings}");
        assert!(warnings.contains("is tried again"), "{warnings}");
        assert_eq!(warnings.contains(HOST), sees, "{who}: {warnings}");
        assert_eq!(warnings.contains("ask an administrator"), !sees);
    }

    // The volume of each was not counted a moment ago.
    for (who, name, sees) in [("adm", "one", true), ("gown", "two", false)] {
        volume(&hub, name).await;
        fake.set_volume_error("measure_volume", fails_at(HOST));
        let count = format!("{VOLUMES}/{name}?measure=true");
        let counted = hub.get(who, &count).await;
        assert_eq!(counted.code.as_deref(), Some("instance.lost"));
        assert_eq!(counted.message().contains(HOST), sees, "{who}");
        fake.set_volume_error("measure_volume", None);
    }

    // A mount that meets the directory: the path that was asked for is the
    // caller's own word, and the directory is not.
    placed_space(&hub, "ingest").await;
    for (who, sees) in [("adm", true), ("gown", false)] {
        let body = json!({"path": "/mnt/pool", "read_only": true});
        let path = mount_path("shared", "ingest");
        let token = hub.token(who);
        let refused = hub.send(token, "PUT", &path, None, Some(body)).await;
        let says = ["`/mnt/pool`", "choose another path"];
        has(&refused, "volume.path_invalid", &says);
        assert_eq!(refused.message().contains(HOST), sees, "{who}");
    }

    let events = format!("{ANALYTICS}/events");
    for (who, sees) in [("adm", true), ("gown", false)] {
        let shown = hub.get(who, &events).await.json();
        let items = shown["items"].as_array().unwrap();
        let failed: Vec<_> = items
            .iter()
            .filter(|e| e["kind"] == "volume.create_failed")
            .collect();
        assert_eq!(failed.len(), 2, "{shown}");
        for event in failed {
            let said = event["detail"]["message"].as_str().unwrap();
            assert_eq!(said.contains(HOST), sees, "{who}: {said}");
            assert_eq!(said.contains("ask an administrator"), !sees, "{said}");
        }
    }
}

/// A count goes on without the client that asked for it, and keeps its place
/// until it ends: so does one that takes longer than the request waits. One
/// that finds the backend at work stores nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_count_outlives_the_request_and_a_busy_backend_is_asked_later() {
    let fake = FakeBackend::new();
    let hub = world_of(&fake, STORAGE).await;
    volume(&hub, "shared").await;
    let count = format!("{SHARED}?measure=true");
    let measured_at = async || hub.get("gown", SHARED).await.json()["measured_at"].clone();

    fake.busy_volume("measure_volume", 1);
    let busy = hub.get("gown", &count).await;
    assert_eq!(busy.outcome(), (409, Some("deploy.in_progress")));
    assert_eq!(measured_at().await, Value::Null);

    fake.hold_volume_call("measure_volume", true);
    let asked = tokio::time::timeout(Duration::from_secs(1), hub.get("gown", &count));
    assert!(asked.await.is_err(), "the client went away");
    assert_eq!(hub.app.measures.going(), 1);
    let refused = hub.get("gown", &count).await;
    has(&refused, "deploy.in_progress", &["of this galaxy"]);
    fake.hold_volume_call("measure_volume", false);
    until("the count is stored", 10, async || {
        measured_at().await != Value::Null && hub.app.measures.going() == 0
    })
    .await;

    volume(&hub, "slow").await;
    fake.hold_volume_call("measure_volume", true);
    hub.app.measures.set_limit(Duration::from_millis(200));
    let slow = format!("{VOLUMES}/slow");
    let late = format!("{slow}?measure=true");
    let late = tokio::time::timeout(Duration::from_secs(10), hub.get("gown", &late));
    let late = late
        .await
        .expect("the request waits no longer than its limit");
    has(
        &late,
        "deploy.in_progress",
        &["still being counted", "later"],
    );
    assert_eq!(hub.app.measures.going(), 1);
    fake.hold_volume_call("measure_volume", false);
    until("the late count is stored", 10, async || {
        hub.get("gown", &slow).await.json()["measured_at"] != Value::Null
    })
    .await;
}

/// The mount is made to its end without the client, and what the Hub kept of
/// the space is forgotten then. What holds its write back is a writer of this
/// Hub: on SQLite that is its one connection for writes. A second process
/// that writes is no stand-in there, because the Hub keeps others off its
/// database, and SQLite refuses the write at once instead of waiting.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_mount_outlives_its_request() {
    use openseat_proxy::{Resolved, SpaceResolver};
    let hub = world().await;
    let ingest = space(&hub, "ingest").await.id;
    let held = openseat_store::testing_galaxies::hold_space(&hub.app.store, ingest);
    let held = held.await.unwrap();
    let kept = hub.app.resolver.resolve("ingest").await;
    assert!(matches!(kept, Resolved::Found(_)));
    let asked = mount(&hub, "gown", "shared", "ingest", false);
    let asked = tokio::time::timeout(Duration::from_secs(1), asked).await;
    assert!(asked.is_err(), "the client went away");
    // What the Hub keeps of the address is now of before.
    let mut direct = Direct::to(&hub).await;
    direct
        .run("UPDATE addresses SET value = 'moved' WHERE value = 'ingest'")
        .await;
    let before = hub.app.store.mounts_of_space(ingest).await.unwrap();
    assert!(before.is_empty(), "the write waits");
    drop(held);
    until("the mount is stored", 10, async || {
        let mounts = hub.app.store.mounts_of_space(ingest).await.unwrap();
        !mounts.is_empty()
    })
    .await;
    until("the space is forgotten", 2, async || {
        let now = hub.app.resolver.resolve("ingest").await;
        matches!(now, Resolved::NotFound)
    })
    .await;
}

/// The clock of the machine, on which the next look after the volumes comes
/// at once.
struct NoWait(SystemClock);

impl Clock for NoWait {
    fn now(&self) -> u64 {
        self.0.now()
    }

    fn wall_ms(&self) -> i64 {
        self.0.wall_ms()
    }

    fn sleep(&self, duration: Duration) -> openseat_dispatch::clock::Sleep {
        let look = duration == openseat_deploy::volumes::LOOK_EVERY;
        self.0.sleep(if look {
            Duration::from_millis(50)
        } else {
            duration
        })
    }
}

/// A backend that does not list what it runs keeps no volume of another one
/// from being looked after, but what may run on it keeps the volumes it had.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn volumes_are_looked_after_while_another_backend_is_held() {
    let (fake, held) = (FakeBackend::new(), FakeBackend::new());
    fake.set_volume_support(VolumeSupport {
        volumes: true,
        hard_quota: false,
        reason: None,
    });
    held.fail_list(fails_at("/run/runtime"));
    let given: Vec<(String, Arc<dyn KindBackend>)> = vec![
        ("testing".to_owned(), Arc::new(fake.clone())),
        ("held".to_owned(), Arc::new(held.clone())),
    ];
    let extra = format!("[[backends]]\nname = \"held\"\nkind = \"test\"\n{MEASURED}");
    let clock = Arc::new(NoWait(SystemClock::new()));
    let hub = world_on(Hub::start_on(&extra, given, clock).await).await;
    as_process(&hub).await;
    assert_eq!(hub.app.dispatcher.held_backends(), ["held"]);

    volume(&hub, "shared").await;
    until("the volume is measured", 20, async || {
        hub.get("gown", SHARED).await.json()["measured_at"] != Value::Null
    })
    .await;

    // Two that are deleted: a space had the one, and none the other.
    placed_space(&hub, "ingest").await;
    volume(&hub, "used").await;
    volume(&hub, "unused").await;
    let mounted = mount(&hub, "gown", "used", "ingest", false).await;
    assert_eq!(mounted.outcome(), (200, None), "{}", mounted.json());
    let ended = unmount(&hub, "gown", "used", "ingest").await;
    assert_eq!(ended.outcome(), (200, None), "{}", ended.json());
    for name in ["used", "unused"] {
        let path = format!("{VOLUMES}/{name}");
        let revision = hub.get("gown", &path).await.json()["revision"].as_i64();
        let deleted = hub.change("gown", "DELETE", &path, revision.unwrap(), None);
        let deleted = deleted.await;
        assert_eq!(deleted.outcome(), (200, None), "{}", deleted.json());
    }
    let mut direct = Direct::to(&hub).await;
    direct
        .run("UPDATE galaxy_volumes SET delete_after = 1 WHERE state = 'deleting'")
        .await;
    let is_there = async |name: &str| {
        let shown = hub.get("gown", &format!("{VOLUMES}/{name}")).await;
        shown.status == 200
    };
    until("the unused one is removed", 20, async || {
        !is_there("unused").await
    })
    .await;
    // Some looks more.
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(is_there("used").await, "something may still run with it");
    assert_eq!(hub.app.dispatcher.held_backends(), ["held"]);
    held.fail_list(None);
    until("the used one is removed", 60, async || {
        !is_there("used").await
    })
    .await;
}

/// `admin status` says how each backend keeps quotas, and `check` reads the
/// volumes of the database. A look at a backend that does not answer costs
/// its part and not the answer. An installation without volumes sees none of
/// it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_status_and_the_check_say_how_volumes_are_kept() {
    use openseat_hub::api::admin::status_with;
    use openseat_hub::api::status_reads::{Probe, Role};
    const STATUS: &str = "/api/v1/admin/status";
    let plain = world_with("").await;
    let status = plain.get("adm", STATUS).await.json();
    assert!(status["backends"][0].get("volumes").is_none(), "{status}");
    let (text, _) = openseat_hub::check::report(&plain.app.config).await;
    assert!(!text.contains("volumes:"), "{text}");

    let refusing = world_with("[storage]\nmeasured_quotas = false\nproject_ids = [5, 9]\n").await;
    let status = refusing.get("adm", STATUS).await.json();
    let volumes = &status["backends"][0]["volumes"];
    assert_eq!(volumes["quota"], Value::Null, "{status}");
    let reason = volumes["reason"].as_str().unwrap();
    assert!(
        reason.contains("storage.measured_quotas = true"),
        "{reason}"
    );

    let hub = world().await;
    let status = hub.get("adm", STATUS).await.json();
    assert_eq!(
        status["backends"][0]["volumes"]["quota"], "measured",
        "{status}"
    );
    let probe = Probe {
        limit: Duration::from_millis(200),
        slow: Some(Arc::new(|role, _| {
            (role == Role::Volumes).then(|| Duration::from_secs(3600))
        })),
        ..Probe::of(&hub.app)
    };
    let status = tokio::time::timeout(Duration::from_secs(20), status_with(&hub.app, &probe));
    let status = status.await.expect("the answer waits for no backend");
    assert_eq!(status.backends[0].volumes, None);
    assert_eq!(status.backends[0].unknown, ["volumes"]);
    assert!(status.unknown.contains(&"backends".to_owned()));
    assert!(status.database.available, "the rest is read");

    let (text, _) = openseat_hub::check::report(&hub.app.config).await;
    assert!(
        text.contains("backend `testing`: volumes, with quotas that are only"),
        "{text}"
    );
    assert!(!text.contains("PROBLEM: the volumes' directory"), "{text}");
    std::fs::remove_dir_all(hub.app.config.volumes_dir()).unwrap();
    let (text, ok) = openseat_hub::check::report(&hub.app.config).await;
    assert!(!ok);
    assert!(
        text.contains("the database has 1 volume(s) in it"),
        "{text}"
    );
}

/// How the member that joined last ended, and the spaces it has a place of.
async fn as_it_left(hub: &Hub) -> (Option<EndedWhy>, usize) {
    let mut direct = Direct::to(hub).await;
    let Direct::Postgres(at) = &mut direct else {
        panic!("the members of a cluster are on PostgreSQL");
    };
    let why: Option<String> =
        sqlx::query_scalar("SELECT ended_why FROM nodes ORDER BY created_at DESC, id DESC LIMIT 1")
            .fetch_one(&mut *at)
            .await
            .unwrap();
    let entries: i64 = sqlx::query_scalar("SELECT count(*) FROM placement_entries")
        .fetch_one(&mut *at)
        .await
        .unwrap();
    let why = why.map(|why| match why.as_str() {
        "stopped" => EndedWhy::Stopped,
        "stopped_running" => EndedWhy::StoppedRunning,
        other => panic!("ended as {other}"),
    });
    (why, usize::try_from(entries).unwrap())
}

fn is_a_cluster(hub: &Hub) -> bool {
    hub.app.holding.member().is_some()
        && hub.app.config.database.kind == openseat_types::config::DatabaseKind::Postgres
}

/// The end of an orderly stop.
async fn stops(hub: &Hub) {
    hub.app.dispatcher.shutdown();
    hub.app.events.flush().await;
    startup::leave(&hub.app).await;
}

#[derive(PartialEq, Debug)]
enum Holds {
    Nothing,
    Backend,
    Space,
}

/// A Hub that holds this, its backend `held`, and its space `ingest`; none
/// where it is no member of a cluster.
async fn that_holds(holds: &Holds) -> Option<(Hub, FakeBackend, openseat_types::id::SpaceId)> {
    let (fake, other) = (FakeBackend::new(), FakeBackend::new());
    if *holds == Holds::Backend {
        other.fail_list(fails_at("/run/runtime"));
    }
    let given: Vec<(String, Arc<dyn KindBackend>)> = vec![
        ("testing".to_owned(), Arc::new(fake)),
        ("held".to_owned(), Arc::new(other.clone())),
    ];
    let extra = "[[backends]]\nname = \"held\"\nkind = \"test\"\n";
    let hub = Hub::start_on(extra, given, Arc::new(SystemClock::new())).await;
    if !is_a_cluster(&hub) {
        return None;
    }
    let hub = world_on(hub).await;
    as_process(&hub).await;
    placed_space(&hub, "ingest").await;
    let id = space(&hub, "ingest").await.id;
    let app = &hub.app;
    if *holds == Holds::Space {
        use openseat_exec::InstanceRef;
        let instance = InstanceRef::new(openseat_types::id::InstanceId::new());
        let metadata = openseat_types::spec::InstanceMetadata {
            instance_id: instance.instance_id.clone(),
            space_id: id,
            version_id: openseat_types::id::VersionId::new(),
            spec_hash: "h".to_owned(),
            started_at: 1_700_000_000_000,
            user_id: None,
        };
        other.insert_existing(&instance, Some(metadata));
        app.dispatcher
            .adopt_with(Vec::new(), vec![id])
            .await
            .unwrap();
    }
    Some((hub, other, id))
}

/// A Hub that stops while a backend, or the instances of a space, are held
/// says that something of it goes on, and keeps its places.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stop_with_something_held_leaves_it_running() {
    for holds in [Holds::Nothing, Holds::Backend, Holds::Space] {
        let Some((hub, _, id)) = that_holds(&holds).await else {
            return;
        };
        let app = &hub.app;
        let claim = PlaceClaim {
            node: app.holding.member().unwrap().id(),
            space: id,
            version: openseat_types::id::VersionId::new(),
            wanted: app.store.make_place(id).await.unwrap(),
            limits: PlaceLimits {
                min: 0,
                max: 5,
                one: false,
            },
            reason: ClaimReason::Demand,
            user: None,
            short_for_ms: 0,
        };
        assert_eq!(app.store.claim_place(&claim).await.unwrap(), Claimed::Yes);
        stops(&hub).await;
        let expected = match holds {
            Holds::Nothing => (Some(EndedWhy::Stopped), 0),
            _ => (Some(EndedWhy::StoppedRunning), 1),
        };
        assert_eq!(as_it_left(&hub).await, expected, "{holds:?}");
    }
}

/// Drains the node, as `admin nodes drain` writes it, with the deadline.
async fn drained(hub: &Hub, deadline: Option<i64>) {
    let deadline = deadline.map_or("NULL".to_owned(), |at| at.to_string());
    let mut direct = Direct::to(hub).await;
    direct
        .run(&format!(
            "UPDATE nodes SET state = 'draining', drained_at = created_at, \
             drain_deadline = {deadline} WHERE state = 'active'"
        ))
        .await;
}

/// Whether the one node says that it is empty, and its warnings of a drain.
async fn says(hub: &Hub) -> (Option<bool>, String) {
    let nodes = hub.get("adm", "/api/v1/admin/nodes").await.json();
    let node = &nodes["nodes"][0];
    let all = node["warnings"].as_array().cloned().unwrap_or_default();
    let all = all.iter().filter_map(Value::as_str);
    let waits: Vec<&str> = all.filter(|text| text.contains("the drain")).collect();
    (node["empty"].as_bool(), waits.join("\n"))
}

/// A node that may run something it cannot see is not empty, says why, and is
/// empty once the backend has answered.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_drain_waits_for_what_is_held_and_says_so() {
    for holds in [Holds::Nothing, Holds::Backend, Holds::Space] {
        let Some((hub, other, _)) = that_holds(&holds).await else {
            return;
        };
        let task = openseat_hub::drain::start(&hub.app).expect("a member");
        drained(&hub, None).await;
        until("the node says it", 30, async || {
            says(&hub).await.0.is_some()
        })
        .await;
        let expected = match holds {
            Holds::Nothing => {
                // And it stays so.
                for _ in 0..12 {
                    assert_eq!(says(&hub).await, (Some(true), String::new()));
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
                task.abort();
                continue;
            }
            Holds::Backend => "the backend `held` has not answered",
            Holds::Space => "whose space this Hub cannot read: `ingest`. Deploy",
        };
        for _ in 0..8 {
            let (empty, waits) = says(&hub).await;
            assert_eq!(empty, Some(false), "{holds:?}: {waits}");
            assert!(waits.contains(expected), "{waits}");
            assert!(!waits.contains("deadline"), "{waits}");
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        if holds == Holds::Backend {
            other.fail_list(None);
            until("the node is empty", 90, async || {
                says(&hub).await == (Some(true), String::new())
            })
            .await;
        }
        task.abort();
    }
}

/// The deadline ends the wait and not what the node cannot stop: the node
/// says so, and leaves it running.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_drain_at_its_deadline_leaves_what_is_held_running() {
    for holds in [Holds::Nothing, Holds::Backend] {
        let Some((hub, _, _)) = that_holds(&holds).await else {
            return;
        };
        let task = openseat_hub::drain::start(&hub.app).expect("a member");
        let now = hub.app.store.database_now().await.unwrap();
        drained(&hub, Some(now + 12_000)).await;
        let held = holds == Holds::Backend;
        until("the deadline", 40, async || {
            let (empty, waits) = says(&hub).await;
            assert!(!held || empty != Some(true), "{waits}");
            let over = hub.app.store.database_now().await.unwrap() > now + 12_000;
            over && (!held || waits.contains("The deadline of the drain is over"))
        })
        .await;
        assert_eq!(says(&hub).await.0, Some(!held));
        task.abort();
        stops(&hub).await;
        let ended = if held {
            EndedWhy::StoppedRunning
        } else {
            EndedWhy::Stopped
        };
        assert_eq!(as_it_left(&hub).await.0, Some(ended));
    }
}

/// A start that fails after its member joined has adopted nothing: what the
/// member before it left may still run.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_start_that_fails_after_its_join_leaves_what_ran_before() {
    let hub = Hub::start("").await;
    if !is_a_cluster(&hub) {
        return;
    }
    stops(&hub).await;
    assert_eq!(as_it_left(&hub).await.0, Some(EndedWhy::Stopped));
    hub.app.store.close().await;
    let mut direct = Direct::to(&hub).await;
    let members = async |direct: &mut Direct| -> i64 {
        let Direct::Postgres(at) = direct else {
            unreachable!()
        };
        let all = sqlx::query_scalar("SELECT count(*) FROM nodes");
        all.fetch_one(at).await.unwrap()
    };
    for (breaks, mends) in [
        // The fingerprints are not taken.
        (
            "CREATE FUNCTION not_taken() RETURNS trigger LANGUAGE plpgsql AS \
             $$ BEGIN RETURN NULL; END $$; \
             CREATE TRIGGER not_taken BEFORE UPDATE OF fingerprints ON nodes \
             FOR EACH ROW EXECUTE FUNCTION not_taken()",
            "DROP TRIGGER not_taken ON nodes; DROP FUNCTION not_taken()",
        ),
        // The last migration is made again, and its tables are there.
        (
            "CREATE TABLE kept_record AS SELECT * FROM schema_migrations WHERE number = 42; \
             DELETE FROM schema_migrations WHERE number = 42",
            "INSERT INTO schema_migrations SELECT * FROM kept_record; DROP TABLE kept_record",
        ),
    ] {
        let before = members(&mut direct).await;
        direct.run(breaks).await;
        let refused = startup::build(hub.app.config.clone(), None).await;
        let refused = refused.err().expect("the start is refused");
        direct.run(mends).await;
        assert_eq!(members(&mut direct).await, before + 1, "{refused}");
        assert_eq!(
            as_it_left(&hub).await.0,
            Some(EndedWhy::StoppedRunning),
            "{refused}"
        );
    }
}

/// The events of the space that this token reads, by kind.
async fn detail_of(hub: &Hub, token: &str, kind: &str) -> Value {
    let path = "/api/v1/spaces/board/events";
    let read = hub.send(token, "GET", path, None, None).await;
    assert_eq!(read.outcome(), (200, None), "{}", read.json());
    let read = read.json();
    let mut of = read["items"].as_array().unwrap().iter();
    let found = of.find(|event| event["kind"] == kind);
    found.unwrap_or_else(|| panic!("no {kind}: {read}"))["detail"].clone()
}

/// A space role with these permissions, made by the administrator.
async fn space_role(hub: &Hub, name: &str, permissions: &[&str]) {
    let role = json!({"kind": "space", "name": name, "permissions": permissions});
    let made = hub.post("adm", "/api/v1/roles", role).await;
    assert_eq!(made.outcome(), (201, None), "{}", made.json());
}

async fn rules_of_board(hub: &Hub, rules: Value) {
    let revision = space(hub, "board").await.revision;
    let list = json!({"visibility": "private", "rules": rules});
    let path = "/api/v1/spaces/board/access";
    let done = hub.change("gown", "PUT", path, revision, Some(list)).await;
    assert!(done.status.is_success(), "{}", done.message());
}

/// Who reads the log of a space and not its settings learns that a volume
/// was mounted, and neither which nor where; so does a token that covers no
/// more, and a stream that is open when the permission goes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_events_of_a_space_name_its_volumes_to_who_reads_its_settings() {
    let mut hub = world().await;
    let done = mount(&hub, "gown", "shared", "board", true).await;
    assert_eq!(done.outcome(), (200, None), "{}", done.json());
    let logs = ["space.open", "space.logs.read"];
    let more = ["space.open", "space.logs.read", "space.settings.read"];
    space_role(&hub, "log-reader", &logs).await;
    space_role(&hub, "reader", &more).await;
    hub.account("logger", "publisher").await;
    hub.account("seer", "publisher").await;
    let rule =
        |who: &str, role: &str| json!({"principal_kind": "user", "principal": who, "role": role});
    let rules = json!([rule("logger", "log-reader"), rule("seer", "reader")]);
    rules_of_board(&hub, rules).await;
    let label = json!({"label": "narrow", "scopes": logs});
    let narrow = hub.post("seer", "/api/v1/tokens", label).await;
    assert_eq!(narrow.outcome(), (201, None), "{}", narrow.json());
    let narrow = narrow.json()["value"].as_str().unwrap().to_owned();

    for (who, token) in [("logger", hub.token("logger")), ("narrow", &narrow)] {
        let detail = detail_of(&hub, token, "volume.mounted").await;
        assert_eq!(detail["read_only"], true, "{who}: {detail}");
        assert_eq!(detail["space"], "board", "{who}: {detail}");
        for hidden in ["volume", "path"] {
            assert!(detail.get(hidden).is_none(), "{who}: {detail}");
        }
    }
    for who in ["seer", "gown"] {
        let detail = detail_of(&hub, hub.token(who), "volume.mounted").await;
        assert_eq!(detail["volume"]["name"], "shared", "{who}: {detail}");
        assert_eq!(detail["path"], "/mnt/shared", "{who}: {detail}");
    }

    // The stream of who may read the settings when it is opened.
    let request = axum::http::Request::builder()
        .uri("/api/v1/spaces/board/events?follow=true")
        .header("authorization", format!("Bearer {}", hub.token("seer")))
        .extension(openseat_hub::api::Ctx {
            request_id: "test-request".to_owned(),
            client: galaxy_world::HERE,
            https: false,
        })
        .body(axum::body::Body::empty())
        .unwrap();
    let stream = hub.router.clone().oneshot(request).await.unwrap();
    assert_eq!(stream.status(), 200);
    let mut stream = stream.into_body();
    let mut read_until = async |what: &str| {
        let mut read = String::new();
        let reading = async {
            // Up to the end of the event.
            while !read
                .split_once(what)
                .is_some_and(|(_, rest)| rest.contains("\n\n"))
            {
                let frame = stream.frame().await.expect("the stream goes on");
                let data = frame.unwrap().into_data().unwrap();
                read.push_str(&String::from_utf8_lossy(&data));
            }
        };
        let read_in_time = tokio::time::timeout(Duration::from_secs(20), reading).await;
        assert!(read_in_time.is_ok(), "no {what}: {read}");
        read
    };
    let before = read_until("volume.mounted").await;
    assert!(before.contains("/mnt/shared"), "{before}");
    let rules = json!([rule("logger", "log-reader"), rule("seer", "log-reader")]);
    rules_of_board(&hub, rules).await;
    let done = unmount(&hub, "gown", "shared", "board").await;
    assert_eq!(done.outcome(), (200, None), "{}", done.json());
    let after = read_until("volume.unmounted").await;
    let after = &after[after.find("volume.unmounted").unwrap()..];
    assert!(!after.contains("shared"), "{after}");
}

/// A space with volumes does not move. Who asks for it is told how many it
/// mounts, and which only where they read its settings.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_move_names_the_volumes_to_who_reads_the_settings() {
    let (fake, other) = (FakeBackend::new(), FakeBackend::new());
    let given: Vec<(String, Arc<dyn KindBackend>)> = vec![
        ("testing".to_owned(), Arc::new(fake)),
        ("other".to_owned(), Arc::new(other)),
    ];
    let extra = format!("[[backends]]\nname = \"other\"\nkind = \"test\"\n{MEASURED}");
    let clock = Arc::new(SystemClock::new());
    let mut hub = world_on(Hub::start_on(&extra, given, clock).await).await;
    as_process(&hub).await;
    placed_space(&hub, "board").await;
    volume(&hub, "shared").await;
    let done = mount(&hub, "gown", "shared", "board", true).await;
    assert_eq!(done.outcome(), (200, None), "{}", done.json());
    let store = &hub.app.store;
    let board = space(&hub, "board").await;
    let bundle = conformance::bundle(&board, "a-hash");
    store.insert_bundle(&bundle).await.unwrap();
    let version = store.insert_version(&conformance::version(&bundle)).await;
    let version = version.unwrap().id;
    openseat_store::testing_galaxies::write_running(store, board.id, version)
        .await
        .unwrap();
    space_role(&hub, "deployer", &["space.open", "space.deploy"]).await;
    let role = json!({"kind": "server", "name": "rebuilder", "reach": "deployer",
        "permissions": ["server.rebuilds.manage"]});
    let made = hub.post("adm", "/api/v1/roles", role).await;
    assert_eq!(made.outcome(), (201, None), "{}", made.json());
    hub.account("mover", "rebuilder").await;
    let rule = json!({"principal_kind": "user", "principal": "mover", "role": "deployer"});
    rules_of_board(&hub, json!([rule])).await;
    for (who, names) in [("mover", false), ("adm", true)] {
        let body = json!({"spaces": ["board"], "to_backend": "other"});
        let refused = hub.post(who, "/api/v1/admin/rebuilds", body).await;
        let said = refused.json().to_string();
        let want = (409, Some("volume.backend_mismatch"));
        assert_eq!(refused.outcome(), want, "{who}: {said}");
        assert!(said.contains("mounts 1 volume, which"), "{who}: {said}");
        assert_eq!(said.contains("`shared`"), names, "{who}: {said}");
    }
}
