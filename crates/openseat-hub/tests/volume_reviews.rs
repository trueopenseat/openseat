//! The reviews of a galaxy's volumes (GX5, task F1; design `dashboard.md`,
//! §5): a volume that is made, changed, deleted and restored, and mounted in
//! a space, each prepared by the dashboard's token, agreed to by the person
//! on the Hub's page and made by the handler of its route.

mod common;
#[path = "common/galaxy_world.rs"]
mod galaxy_world;

use galaxy_world::{ANALYTICS, Answer, HERE, Hub, MINUTE, Prepared, world_on, world_with};
use openseat_dispatch::SystemClock;
use openseat_exec::fake::FakeBackend;
use openseat_exec::set::KindBackend;
use openseat_store::conformance;
use openseat_store::model::{Principal as Member, Space, Volume, VolumeState, VolumeStep};
use openseat_store::repo::{
    BackendRepo, DeploymentRepo, EventRepo, GalaxyRepo, ReviewRepo, SpaceRepo, VolumeRepo,
};
use openseat_types::{Error, ErrorCode};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;

const VOLUMES: &str = "/api/v1/galaxies/analytics/volumes";
const SHARED: &str = "/api/v1/galaxies/analytics/volumes/shared";
const MIB: u64 = 1024 * 1024;
/// Longer ago than a fresh sign-in is.
const STALE: i64 = 40 * MINUTE;
const MEASURED: &str = "[storage]\nmeasured_quotas = true\n\
    [galaxies.default_bounds]\nvolume_quota = \"1GiB\"\n";

/// The world with two spaces of `analytics` and the volume `shared`.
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

async fn placed_space(hub: &Hub, name: &str) {
    let path = format!("{ANALYTICS}/spaces");
    let body = json!({"name": name, "type": "fastapi"});
    let made = hub.post("gpub", &path, body).await;
    assert_eq!(made.outcome(), (201, None), "{}", made.json());
    let id = space(hub, name).await.id;
    hub.app
        .store
        .record_space_backend(id, "testing")
        .await
        .unwrap();
}

fn body_of(name: &str) -> Value {
    json!({"name": name, "kind": "process", "quota": 50 * MIB})
}

async fn volume(hub: &Hub, name: &str) {
    let made = hub.post("gown", VOLUMES, body_of(name)).await;
    assert_eq!(made.outcome(), (201, None), "{}", made.json());
}

async fn stored(hub: &Hub, name: &str) -> Option<Volume> {
    let galaxy = hub.app.store.galaxy_by_name("analytics").await.unwrap();
    let galaxy = galaxy.unwrap().id;
    hub.app.store.volume_by_name(galaxy, name).await.unwrap()
}

/// A mount, or its end, by the route.
async fn mounted(hub: &Hub, space: &str, read_only: Option<bool>) {
    let path = format!("{SHARED}/mounts/{space}");
    let token = hub.token("gown");
    let done = match read_only {
        Some(read_only) => {
            let body = json!({"path": "/mnt/shared", "read_only": read_only});
            hub.send(token, "PUT", &path, None, Some(body)).await
        }
        None => hub.send(token, "DELETE", &path, None, None).await,
    };
    assert_eq!(done.outcome(), (200, None), "{}", done.json());
}

/// A change of the volume by its route, on the revision it has now.
async fn changed(hub: &Hub, method: &str, body: Option<Value>) {
    let revision = stored(hub, "shared").await.unwrap().revision;
    let done = hub.change("gown", method, SHARED, revision, body).await;
    assert_eq!(done.outcome(), (200, None), "{}", done.json());
}

fn create(volume: Value) -> Value {
    json!({"changes": [{"kind": "volume_create", "galaxy": "analytics", "volume": volume}]})
}

fn act(kind: &str, volume: &str) -> Value {
    json!({"changes": [{"kind": kind, "galaxy": "analytics", "volume": volume}]})
}

fn update(update: Value) -> Value {
    let mut body = act("volume_update", "shared");
    body["changes"][0]["update"] = update;
    body
}

fn mount(space: &str, volume: &str, mount: Value) -> Value {
    let mut body = act("volume_mount", volume);
    body["space"] = json!(space);
    body["changes"][0]["mount"] = mount;
    body
}

fn at(path: &str, read_only: bool) -> Value {
    json!({"path": path, "read_only": read_only})
}

fn says(words: &[String], what: &str) {
    assert!(words.iter().any(|w| w.contains(what)), "{what}: {words:#?}");
}

fn says_not(words: &[String], what: &str) {
    let said = words.iter().any(|w| w.contains(what));
    assert!(!said, "{what}: {words:#?}");
}

/// The review is refused when it is prepared, as the route refuses.
async fn refused(hub: &Hub, who: &str, age: i64, body: Value, want: (u16, &str)) -> String {
    let (_, answer) = hub.ask_review(who, age, body.clone()).await;
    let Answer { status, code, .. } = &answer;
    let said = answer.message();
    assert_eq!(
        (status.as_u16(), code.as_deref()),
        (want.0, Some(want.1)),
        "{who}: {body}: {said}"
    );
    said
}

async fn refused_as(hub: &Hub, review: &Prepared, name: &str, code: &str, what: &str) {
    let (status, page) = hub.agree(review, name).await;
    assert!((400..500).contains(&status), "{what}: {status}: {page}");
    assert_eq!(hub.ended(review).await, code, "{what}: {page}");
}

const CHANGED: &str = "review.object_changed";

/// A volume from its creation to its restoration, each by a review whose page
/// names the volume and asks for its name.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_volume_is_made_changed_deleted_and_restored_by_reviews() {
    let hub = world_with(MEASURED).await;
    let review = hub.prepared("gown", STALE, create(body_of("shared"))).await;
    assert_eq!(review.answer["strength"], "strong", "{}", review.answer);
    assert_eq!(
        review.answer["object"],
        json!({"kind": "volume", "name": "shared"})
    );
    let words = hub.words(&review).await;
    says(
        &words,
        "The galaxy analytics gets the volume shared with a quota of 50MiB",
    );
    says(&words, "a write above the quota is not stopped");
    says(&words, "Only one space at a time may mount it to write.");
    says(&words, "Agree once");
    assert!(stored(&hub, "shared").await.is_none());
    // The name to type is the volume's, not the galaxy's.
    let (status, page) = hub.agree(&review, "analytics").await;
    assert_eq!(status, 400, "{page}");
    assert!(page.contains("not the name of the volume"), "{page}");
    hub.agreed(&review, "shared").await;
    hub.still_of(&review, "volume", "shared").await;
    let made = stored(&hub, "shared").await.unwrap();
    assert_eq!(made.quota_bytes, 50 * 1024 * 1024);

    let wide = json!({"quota": 70 * MIB, "shared_writers": true});
    let review = hub.prepared("gown", STALE, update(wide)).await;
    let words = hub.words(&review).await;
    says(&words, "Its quota changes from 50MiB to 70MiB.");
    says(&words, "Several spaces may write to it at once");
    says(&words, "SQLite");
    says(&words, "No space mounts it.");
    hub.agreed(&review, "shared").await;
    hub.still_of(&review, "volume", "shared").await;
    let now = stored(&hub, "shared").await.unwrap();
    assert!(now.shared_writers);
    assert_eq!(now.quota_bytes, 70 * 1024 * 1024);

    let review = hub
        .prepared("gown", STALE, act("volume_delete", "shared"))
        .await;
    let words = hub.words(&review).await;
    says(
        &words,
        "The volume shared of the galaxy analytics is deleted",
    );
    says(&words, "Its files stay for 1d");
    refused_name(&hub, &review).await;
    hub.agreed(&review, "shared").await;
    hub.still_of(&review, "volume", "shared").await;
    let gone = stored(&hub, "shared").await.unwrap();
    assert!(gone.delete_after.is_some());

    // The restoration is for who manages the galaxies of the server, signed
    // in a moment ago.
    let restore = || act("volume_restore", "shared");
    refused(&hub, "gown", MINUTE, restore(), (403, "auth.forbidden")).await;
    let fresh = "auth.fresh_signin_required";
    refused(&hub, "adm", STALE, restore(), (403, fresh)).await;
    let review = hub.prepared("adm", MINUTE, restore()).await;
    let words = hub.words(&review).await;
    says(&words, "is restored with its files");
    says(&words, "Without this its files are removed after");
    hub.agreed(&review, "shared").await;
    hub.still_of(&review, "volume", "shared").await;
    let back = stored(&hub, "shared").await.unwrap();
    assert_eq!((back.id, back.delete_after), (made.id, None));

    hub.app.events.flush().await;
    let all = hub.app.store.list_events(None, None, 500).await.unwrap();
    for (kind, by) in [
        ("volume.created", "gown"),
        ("volume.resized", "gown"),
        ("volume.deleted", "gown"),
        ("volume.restored", "adm"),
    ] {
        let of: Vec<_> = all.iter().filter(|e| e.kind == kind).collect();
        assert_eq!(of.len(), 1, "{kind}: {of:?}");
        assert_eq!(of[0].actor_id, Some(hub.id_of(by).await), "{kind}");
        assert_eq!(of[0].source_addr, Some(HERE), "{kind}");
    }
}

/// Another name than the volume's agrees to nothing.
async fn refused_name(hub: &Hub, review: &Prepared) {
    let (status, page) = hub.agree(review, "analytics").await;
    assert_eq!(status, 400, "{page}");
    assert_eq!(hub.ended(review).await, "");
}

/// What the route refuses is refused before the page, and so is what would
/// change nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_review_of_a_volume_refuses_what_its_route_refuses() {
    let mut hub = world().await;
    mounted(&hub, "ingest", Some(false)).await;
    let invalid = (400, "request.invalid");
    let missing = (404, "volume.not_found");
    let with = |field: &str, value: Value| {
        let mut body = body_of("new");
        body[field] = value;
        create(body)
    };
    for (body, want) in [
        (create(body_of("shared")), (409, "conflict.name_taken")),
        (with("quota", json!(2048 * MIB)), (409, "galaxy.at_limit")),
        (with("quota", json!(0)), invalid),
        (with("kind", json!("systemd")), (409, "volume.unsupported")),
        (update(json!({})), invalid),
        (update(json!({"quota": 50 * MIB})), invalid),
        (
            update(json!({"quota": 2048 * MIB})),
            (409, "galaxy.at_limit"),
        ),
        (act("volume_delete", "shared"), (409, "volume.in_use")),
        (act("volume_delete", "nosuch"), missing),
        (mount("board", "nosuch", at("/mnt/x", true)), missing),
        (mount("board", "shared", Value::Null), missing),
        (
            mount("board", "shared", at("/etc", true)),
            (400, "volume.path_invalid"),
        ),
        (
            mount("board", "shared", at("/mnt/x", false)),
            (409, "volume.writer_taken"),
        ),
        (mount("ingest", "shared", at("/mnt/shared", false)), invalid),
        (
            mount("nosuch", "shared", at("/mnt/x", true)),
            (404, "galaxy.space_not_in"),
        ),
    ] {
        refused(&hub, "gown", STALE, body, want).await;
    }
    // One change alone.
    let mut two = mount("board", "shared", at("/mnt/x", true));
    let again = two["changes"][0].clone();
    two["changes"].as_array_mut().unwrap().push(again);
    refused(&hub, "gown", STALE, two, invalid).await;
    let mut two = act("volume_delete", "shared");
    let again = two["changes"][0].clone();
    two["changes"].as_array_mut().unwrap().push(again);
    refused(&hub, "gown", STALE, two, invalid).await;
    // A space without a backend has no volume.
    let path = format!("{ANALYTICS}/spaces");
    let fresh = json!({"name": "new", "type": "fastapi"});
    let made = hub.post("gpub", &path, fresh).await;
    assert_eq!(made.outcome(), (201, None));
    let body = mount("new", "shared", at("/mnt/x", true));
    let want = (409, "volume.backend_mismatch");
    refused(&hub, "gown", STALE, body, want).await;
    // A volume that is there is not restored.
    let body = act("volume_restore", "shared");
    refused(&hub, "adm", MINUTE, body, (409, "conflict.revision")).await;

    // Who may not. The mount needs a permission in the galaxy and one in the
    // space; an administrator has both by a fresh sign-in alone.
    let role = json!({
        "kind": "galaxy", "name": "keeper", "space_role": "viewer",
        "permissions": ["galaxy.open", "galaxy.volumes.manage"],
    });
    let made = hub.post("adm", "/api/v1/roles", role).await;
    assert_eq!(made.outcome(), (201, None), "{}", made.json());
    let id = hub.account("keeper", "publisher").await;
    hub.join("analytics", Member::User(id), "keeper").await;
    let forbidden = (403, "auth.forbidden");
    let onto = || mount("board", "shared", at("/mnt/x", true));
    let off = || mount("ingest", "shared", Value::Null);
    for body in [onto(), off()] {
        let said = refused(&hub, "keeper", STALE, body.clone(), forbidden).await;
        assert!(said.contains("`space.settings.edit`"), "{said}");
        let said = refused(&hub, "gpub", STALE, body.clone(), forbidden).await;
        assert!(said.contains("`galaxy.volumes.manage`"), "{said}");
        let fresh = (403, "auth.fresh_signin_required");
        refused(&hub, "adm", STALE, body.clone(), fresh).await;
        let hidden = (404, "galaxy.not_found");
        refused(&hub, "pub-plain", STALE, body, hidden).await;
    }
    for body in [
        create(body_of("new")),
        update(json!({"quota": MIB})),
        act("volume_delete", "shared"),
    ] {
        refused(&hub, "gmem", STALE, body.clone(), forbidden).await;
        refused(&hub, "pub-plain", STALE, body, (404, "galaxy.not_found")).await;
    }
}

/// A review of a volume makes nothing of what it shows when the volume, its
/// mounts or the space are not as they were.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_review_of_a_volume_makes_nothing_after_a_change() {
    let hub = world().await;
    let quota = || update(json!({"quota": 60 * MIB}));
    let delete = || act("volume_delete", "shared");

    let (resize, end) = (
        hub.prepared("gown", STALE, quota()).await,
        hub.prepared("gown", STALE, delete()).await,
    );
    changed(&hub, "PATCH", Some(json!({"quota": 55 * MIB}))).await;
    refused_as(&hub, &resize, "shared", CHANGED, "another quota").await;
    refused_as(&hub, &end, "shared", CHANGED, "another quota").await;

    // A mount moves no revision of the volume.
    let resize = hub.prepared("gown", STALE, quota()).await;
    let end = hub.prepared("gown", STALE, delete()).await;
    let onto = || mount("board", "shared", at("/mnt/shared", true));
    let mounts = hub.prepared("gown", STALE, onto()).await;
    mounted(&hub, "ingest", Some(true)).await;
    refused_as(&hub, &resize, "shared", CHANGED, "a new mount").await;
    refused_as(&hub, &end, "shared", CHANGED, "a new mount").await;
    refused_as(&hub, &mounts, "board", CHANGED, "a new mount").await;
    let mounts = hub.prepared("gown", STALE, onto()).await;
    mounted(&hub, "ingest", Some(false)).await;
    refused_as(&hub, &mounts, "board", CHANGED, "it writes now").await;

    // The space changed, for a mount and for its end.
    let titled = async |name: &str| {
        let path = format!("/api/v1/spaces/{name}");
        let revision = space(&hub, name).await.revision;
        let body = Some(json!({"title": "Another"}));
        let done = hub.change("gown", "PATCH", &path, revision, body).await;
        assert!(done.status.is_success(), "{}", done.message());
    };
    let mounts = hub.prepared("gown", STALE, onto()).await;
    titled("board").await;
    refused_as(&hub, &mounts, "board", CHANGED, "the space changed").await;
    let ends = mount("ingest", "shared", Value::Null);
    let ends = hub.prepared("gown", STALE, ends).await;
    titled("ingest").await;
    refused_as(&hub, &ends, "ingest", CHANGED, "the space changed").await;
    let id = stored(&hub, "shared").await.unwrap().id;
    let kept = hub.app.store.mounts_of_volume(id).await.unwrap();
    assert_eq!(kept.len(), 1, "{kept:?}");

    // Deleted, restored and deleted again: another deletion.
    mounted(&hub, "ingest", None).await;
    changed(&hub, "DELETE", None).await;
    let restore = || act("volume_restore", "shared");
    let back = hub.prepared("adm", MINUTE, restore()).await;
    let path = format!("{SHARED}/restore");
    let restored = hub.post("adm", &path, json!({})).await;
    assert_eq!(restored.outcome(), (200, None));
    refused_as(&hub, &back, "shared", CHANGED, "it is restored").await;
    changed(&hub, "DELETE", None).await;
    let back = hub.prepared("adm", MINUTE, restore()).await;
    assert_eq!(hub.post("adm", &path, json!({})).await.status, 200);
    tokio::time::sleep(Duration::from_millis(5)).await;
    changed(&hub, "DELETE", None).await;
    refused_as(&hub, &back, "shared", CHANGED, "deleted again").await;
    assert_eq!(hub.post("adm", &path, json!({})).await.status, 200);

    // Who lost the permission makes nothing.
    let review = hub.prepared("gadm", STALE, quota()).await;
    let creation = hub.prepared("gadm", STALE, create(body_of("new"))).await;
    let onto = hub.prepared("gadm", STALE, onto()).await;
    let member = format!("{ANALYTICS}/members/user/gadm");
    let revision = hub.member_revision("user", "gadm").await;
    let lower = Some(json!({"role": "member"}));
    let done = hub.change("adm", "PUT", &member, revision, lower).await;
    assert!(done.status.is_success(), "{}", done.message());
    let gone = "auth.forbidden";
    refused_as(&hub, &review, "shared", gone, "a member").await;
    refused_as(&hub, &creation, "new", gone, "a member").await;
    refused_as(&hub, &onto, "board", gone, "a member").await;
    assert!(stored(&hub, "new").await.is_none());
    let same = stored(&hub, "shared").await.unwrap();
    assert_eq!(same.quota_bytes, 55 * 1024 * 1024);
}

/// Another volume, or another galaxy, that has the name now is not the one of
/// the page.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_review_of_a_volume_is_of_the_one_it_showed() {
    let hub = world().await;
    let first = stored(&hub, "shared").await.unwrap();
    let quota = update(json!({"quota": 60 * MIB}));
    let resize = hub.prepared("gown", STALE, quota).await;
    let end = hub
        .prepared("gown", STALE, act("volume_delete", "shared"))
        .await;
    let onto = mount("board", "shared", at("/mnt/x", true));
    let onto = hub.prepared("gown", STALE, onto).await;
    // Its time is over, and its files are gone.
    let (store, now) = (&hub.app.store, hub.app.now());
    let gone = store.delete_volume(first.id, first.revision, now - 1, now);
    gone.await.unwrap();
    for (from, step) in [
        (VolumeState::Deleting, VolumeStep::Remove),
        (VolumeState::Removing, VolumeStep::Removed),
    ] {
        store.step_volume(first.id, from, step, now).await.unwrap();
    }
    volume(&hub, "shared").await;
    let second = stored(&hub, "shared").await.unwrap();
    assert_ne!(second.id, first.id);
    assert_eq!(
        second.revision, first.revision,
        "the revision tells nothing"
    );
    refused_as(&hub, &resize, "shared", CHANGED, "another volume").await;
    refused_as(&hub, &end, "shared", CHANGED, "another volume").await;
    refused_as(&hub, &onto, "board", CHANGED, "another volume").await;
    // The Hub may have measured it since, which changes no revision.
    let of = |v: &Volume| (v.id, v.revision, v.state, v.quota_bytes);
    let now = stored(&hub, "shared").await.unwrap();
    assert_eq!(of(&now), of(&second));

    let mut new = create(body_of("new"));
    new["changes"][0]["galaxy"] = json!("finance");
    let review = hub.prepared("adm2", MINUTE, new).await;
    let finance = async || store.galaxy_by_name("finance").await.unwrap().unwrap();
    let old = finance().await;
    let path = "/api/v1/galaxies/finance";
    let done = hub.change("adm2", "DELETE", path, old.revision, None).await;
    assert!(done.status.is_success(), "{}", done.message());
    hub.galaxy("finance", "adm2").await;
    refused_as(&hub, &review, "new", CHANGED, "another galaxy").await;
    let made = store.volumes_of(finance().await.id).await.unwrap();
    assert!(made.is_empty(), "{made:?}");
}

/// The page of a mount says who else has the volume and what the space may
/// do with it, and asks for the name of the space.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_volume_is_mounted_and_unmounted_by_reviews() {
    let hub = world().await;
    changed(&hub, "PATCH", Some(json!({"shared_writers": true}))).await;
    mounted(&hub, "ingest", Some(false)).await;
    let reads = mount("board", "shared", at("/mnt/data", true));
    let review = hub.prepared("gown", STALE, reads).await;
    assert_eq!(review.answer["space"], "board", "{}", review.answer);
    let words = hub.words(&review).await;
    says(
        &words,
        "The space board mounts the volume shared of the galaxy analytics at /mnt/data to read.",
    );
    says(
        &words,
        "Other spaces mount the volume too: ingest (writes).",
    );
    says(&words, "can read every file in the volume.");
    says(&words, "does not keep a program from writing");
    says(&words, "The instances of the space that run are replaced.");
    let (status, page) = hub.agree(&review, "shared").await;
    assert_eq!(status, 400, "{page}");
    hub.agreed(&review, "board").await;

    let writes = mount("board", "shared", at("/mnt/data", false));
    let review = hub.prepared("gown", STALE, writes).await;
    let words = hub.words(&review).await;
    says(&words, "at /mnt/data to read and write.");
    says(&words, "Now it has it at /mnt/data to read.");
    says(&words, "change it and delete it");
    says(&words, "SQLite");
    hub.agreed(&review, "board").await;
    let volume = stored(&hub, "shared").await.unwrap();
    let board = space(&hub, "board").await.id;
    let of = async || hub.app.store.mounts_of_volume(volume.id).await.unwrap();
    let now = of().await;
    let now = now.iter().find(|m| m.space_id == board).unwrap();
    assert_eq!((now.path.as_str(), now.read_only), ("/mnt/data", false));

    let off = mount("board", "shared", Value::Null);
    let review = hub.prepared("gown", STALE, off).await;
    let words = hub.words(&review).await;
    says(&words, "The space board no longer mounts the volume shared");
    says(&words, "The files stay in the volume.");
    says_not(&words, "SQLite");
    hub.agreed(&review, "board").await;
    assert!(of().await.iter().all(|m| m.space_id != board));
}

/// The fake as the backend `testing`, whose volumes the store takes for those
/// of the kind `process`.
async fn world_of(fake: &FakeBackend) -> Hub {
    world_at(fake, Arc::new(SystemClock::new())).await
}

async fn world_at(fake: &FakeBackend, clock: Arc<dyn openseat_dispatch::Clock>) -> Hub {
    let given: Arc<dyn KindBackend> = Arc::new(fake.clone());
    let given = vec![("testing".to_owned(), given)];
    let extra = "[galaxies.default_bounds]\nvolume_quota = \"1GiB\"\n";
    let hub = Hub::start_on(extra, given, clock).await;
    let hub = world_on(hub).await;
    openseat_store::testing_galaxies::write_backend_kind(&hub.app.store, "testing", "process")
        .await
        .unwrap();
    hub
}

/// The creation goes on without the browser and is made once; what the Hub
/// warns of afterwards is kept with the review, without a path of the host.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_creation_is_made_once_and_a_late_warning_is_kept() {
    let fake = FakeBackend::new();
    let hub = Arc::new(world_of(&fake).await);
    let review = hub.prepared("gown", STALE, create(body_of("shared"))).await;
    says(&hub.words(&review).await, "The file system stops a write");
    fake.hold_volume_creations(true);
    let review = Arc::new(review);
    let request = tokio::spawn({
        let (hub, review) = (Arc::clone(&hub), Arc::clone(&review));
        async move { hub.agree(&review, "shared").await }
    });
    until("it is being made", async || {
        stored(&hub, "shared").await.is_some()
    })
    .await;
    let (status, page) = hub.agree(&review, "shared").await;
    assert_eq!(status, 409, "{page}");
    request.abort();
    assert!(request.await.unwrap_err().is_cancelled());
    assert_eq!(hub.ended(&review).await, "");
    fake.hold_volume_creations(false);
    until("it is made", async || hub.ended(&review).await == "done").await;
    let galaxy = hub.app.store.galaxy_by_name("analytics").await.unwrap();
    let all = hub.app.store.volumes_of(galaxy.unwrap().id).await.unwrap();
    assert_eq!(all.len(), 1, "{all:?}");

    let said = "cannot open `/mnt/pool/volumes`: denied";
    let error = Error::new(ErrorCode::InstanceLost, said);
    fake.set_volume_error("resize_volume", Some(error));
    let wide = update(json!({"quota": 60 * MIB}));
    let review = hub.prepared("gown", STALE, wide).await;
    let (status, page) = hub.agree(&review, "shared").await;
    assert_eq!(status, 200, "{page}");
    assert!(page.contains("not in force yet"), "{page}");
    assert!(!page.contains("/mnt/pool"), "{page}");
    let row = hub.app.store.review(&review.id).await.unwrap().unwrap();
    let shown = openseat_hub::api::reviews::to_api(&row, hub.app.now()).unwrap();
    let shown = serde_json::to_value(shown).unwrap();
    assert_eq!(shown["state"], "done", "{shown}");
    assert!(shown.get("error").is_none(), "{shown}");
    let note = shown["note"].as_str().unwrap();
    assert!(note.contains("is tried again"), "{note}");
    assert!(!note.contains("/mnt/pool"), "{note}");
}

async fn until(what: &str, done: impl AsyncFn() -> bool) {
    for _ in 0..1000 {
        if done().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("never: {what}");
}

/// Where instances run the mount is begun, and the review names the change
/// that replaces them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_mount_that_replaces_instances_names_its_change() {
    let hub = world().await;
    let store = &hub.app.store;
    let board = space(&hub, "board").await;
    let bundle = conformance::bundle(&board, "a-hash");
    store.insert_bundle(&bundle).await.unwrap();
    let version = conformance::version(&bundle);
    let version = store.insert_version(&version).await.unwrap();
    openseat_store::testing_galaxies::write_running(store, board.id, version.id)
        .await
        .unwrap();
    let reads = mount("board", "shared", at("/mnt/data", true));
    let review = hub.prepared("gown", STALE, reads).await;
    let (status, page) = hub.agree(&review, "board").await;
    assert_eq!(status, 303, "{page}");
    assert_eq!(hub.ended(&review).await, "begun");
    let row = store.review(&review.id).await.unwrap().unwrap();
    let shown = openseat_hub::api::reviews::to_api(&row, hub.app.now()).unwrap();
    assert_eq!(shown.change_ids.len(), 1, "{shown:?}");
    let change = store.change(shown.change_ids[0]).await.unwrap().unwrap();
    assert_eq!(change.space_id, board.id);
}

/// Fifteen minutes after the sign-in no mount is made by a server role,
/// whatever the strength of its review: today each asks for the proof, so the
/// strength is given here.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_mount_that_asks_for_no_proof_still_needs_the_fresh_sign_in() {
    use openseat_hub::api::{Ctx, reviews};
    use openseat_types::api::reviews::Strength;
    let hub = world().await;
    let token = hub.dashboard("adm", STALE).await;
    let old = hub.app.auth.authenticate_bearer(&token, None).await;
    let old = old.unwrap().dashboard.unwrap().session;
    let perform_row = async |review: &Prepared, row: openseat_store::model::Review| {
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
    let perform = async |review: &Prepared, lapsed: bool| {
        let row = hub.app.store.review(&review.id).await.unwrap();
        let mut row = row.unwrap();
        if lapsed {
            row.session_id = old;
        }
        perform_row(review, row).await
    };
    let id = stored(&hub, "shared").await.unwrap().id;
    let mounts = async || hub.app.store.mounts_of_volume(id).await.unwrap().len();
    for (mount_of, before) in [(at("/mnt/x", true), 0), (Value::Null, 1)] {
        let body = mount("board", "shared", mount_of);
        let review = hub.prepared("adm", MINUTE, body).await;
        let refused = perform(&review, true).await.unwrap_err();
        assert_eq!(refused.error.code.as_str(), "auth.fresh_signin_required");
        assert_eq!(mounts().await, before, "nothing is made");
        // Nor for a space that is not as the page showed it.
        let mut as_shown = hub.app.store.review(&review.id).await.unwrap().unwrap();
        as_shown.space_revision -= 1;
        let refused = perform_row(&review, as_shown).await.unwrap_err();
        assert_eq!(refused.error.code.as_str(), CHANGED);
        assert_eq!(mounts().await, before, "nothing is made");
        perform(&review, false).await.unwrap();
        assert_eq!(mounts().await, 1 - before);
    }
    // Who has no such role goes on.
    let body = mount("board", "shared", at("/mnt/x", true));
    let review = hub.prepared("gown", STALE, body).await;
    perform(&review, false).await.unwrap();
    assert_eq!(mounts().await, 1);
}

const SEPARATES_NOTHING: &str = "This kind is for testing: it separates nothing, and the programs \
     of every space on it can read and write the files.";

/// Sets who may open the space, with rules for these accounts.
async fn opened(hub: &Hub, name: &str, visibility: &str, who: &[&str]) {
    let rules = who
        .iter()
        .map(|name| json!({"principal_kind": "user", "principal": name, "role": "viewer"}));
    let list = json!({"visibility": visibility, "rules": rules.collect::<Vec<_>>()});
    let path = format!("/api/v1/spaces/{name}/access");
    let revision = space(hub, name).await.revision;
    let done = hub.change("gown", "PUT", &path, revision, Some(list)).await;
    assert!(done.status.is_success(), "{}", done.message());
}

/// Whoever may open a space sees what its program shows of a volume: the page
/// of a mount says who that is.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_mount_says_who_sees_the_files() {
    let hub = world().await;
    let onto = || mount("board", "shared", at("/mnt/x", true));
    let shows = "What the program shows of the files, everyone sees who may open the space: now";
    for (visibility, who) in [
        ("private", "the people its rules name"),
        ("all_users", "everyone with an account"),
        ("public", "the public"),
    ] {
        if visibility != "private" {
            opened(&hub, "board", visibility, &[]).await;
        }
        let words = hub.words(&hub.prepared("gown", STALE, onto()).await).await;
        says(&words, &format!("{shows} {who}"));
        says_not(&words, "What one space writes");
    }
    mounted(&hub, "ingest", Some(false)).await;
    let words = hub.words(&hub.prepared("gown", STALE, onto()).await).await;
    says(
        &words,
        "What one space writes, the programs of the others can read.",
    );
    let off = mount("ingest", "shared", Value::Null);
    let words = hub.words(&hub.prepared("gown", STALE, off).await).await;
    says_not(&words, "What the program shows");
    says_not(&words, SEPARATES_NOTHING);
}

/// The same from the other side: a space that more people may open says which
/// volumes it mounts.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_space_opened_to_more_people_names_its_volumes() {
    let hub = world().await;
    let access = |visibility: &str, who: &[(&str, &str)]| {
        let rules = who
            .iter()
            .map(|(name, role)| json!({"principal_kind": "user", "principal": name, "role": role}));
        json!({"space": "board", "changes": [{"kind": "access", "visibility": visibility,
            "rules": rules.collect::<Vec<_>>()}]})
    };
    let words = async |body: Value| hub.words(&hub.prepared("gown", STALE, body).await).await;
    let says_what = "What its program shows of their files, everyone sees who may open it";
    says_not(&words(access("public", &[])).await, says_what);
    mounted(&hub, "board", Some(true)).await;
    let public = words(access("public", &[])).await;
    says(
        &public,
        "The space mounts 1 volume of its galaxy: shared at /mnt/shared.",
    );
    says(&public, &format!("{says_what}: from then on the public."));
    let all = words(access("all_users", &[])).await;
    says(&all, "from then on everyone with an account.");
    // One more account.
    let one = words(access("private", &[("pub-plain", "viewer")])).await;
    says(&one, "from then on the people its rules name");
    // To fewer people, or to as many.
    opened(&hub, "board", "public", &["pub-plain"]).await;
    says_not(
        &words(access("private", &[("pub-plain", "viewer")])).await,
        says_what,
    );
    says_not(&words(access("public", &[])).await, says_what);
}

/// Who may change the access of a space and not read its settings is told
/// that it mounts volumes, and not which.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn volumes_are_named_only_to_who_reads_the_settings() {
    let mut hub = world().await;
    mounted(&hub, "board", Some(true)).await;
    let role = json!({"kind": "space", "name": "access-clerk",
        "permissions": ["space.open", "space.access.read", "space.access.manage"]});
    let made = hub.post("adm", "/api/v1/roles", role).await;
    assert_eq!(made.outcome(), (201, None), "{}", made.json());
    hub.account("clerk", "publisher").await;
    let rules = json!([{"principal_kind": "user", "principal": "clerk", "role": "access-clerk"}]);
    let list = json!({"visibility": "private", "rules": rules});
    let path = "/api/v1/spaces/board/access";
    let revision = space(&hub, "board").await.revision;
    let done = hub.change("gown", "PUT", path, revision, Some(list)).await;
    assert!(done.status.is_success(), "{}", done.message());
    let more = json!([rules[0],
        {"principal_kind": "user", "principal": "pub-plain", "role": "access-clerk"}]);
    let body = json!({"space": "board", "changes": [
        {"kind": "access", "visibility": "private", "rules": more}]});
    let words = hub.words(&hub.prepared("clerk", STALE, body).await).await;
    says(&words, "The space mounts 1 volume of its galaxy.");
    says_not(&words, "shared");
    says_not(&words, "/mnt/");
}

/// The kind `process` separates nothing, and each page that could be taken
/// for a promise says so.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_volume_of_the_kind_process_says_that_it_separates_nothing() {
    let hub = world().await;
    let words = async |body: Value| hub.words(&hub.prepared("gown", STALE, body).await).await;
    let made = words(create(body_of("new"))).await;
    says(&made, SEPARATES_NOTHING);
    says_not(&made, "No space has it until one mounts it");
    for read_only in [true, false] {
        let onto = mount("board", "shared", at("/mnt/x", read_only));
        says(&words(onto).await, SEPARATES_NOTHING);
    }
    says_not(
        &words(update(json!({"shared_writers": true}))).await,
        SEPARATES_NOTHING,
    );
    changed(&hub, "PATCH", Some(json!({"shared_writers": true}))).await;
    says(
        &words(update(json!({"shared_writers": false}))).await,
        SEPARATES_NOTHING,
    );
}

/// The clock of the machine, on which a creation of a volume is late soon.
struct Hurried(SystemClock);

impl openseat_dispatch::Clock for Hurried {
    fn now(&self) -> u64 {
        self.0.now()
    }

    fn wall_ms(&self) -> i64 {
        self.0.wall_ms()
    }

    fn sleep(&self, duration: Duration) -> openseat_dispatch::clock::Sleep {
        let creation = duration == Duration::from_secs(10 * 60);
        self.0.sleep(if creation {
            Duration::from_millis(200)
        } else {
            duration
        })
    }
}

async fn api_of(hub: &Hub, review: &Prepared) -> Value {
    let row = hub.app.store.review(&review.id).await.unwrap().unwrap();
    let shown = openseat_hub::api::reviews::to_api(&row, hub.app.now()).unwrap();
    serde_json::to_value(shown).unwrap()
}

/// A backend that was too slow made no volume, and nothing says that it is
/// not known.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_backend_that_was_too_slow_made_no_volume() {
    let fake = FakeBackend::new();
    let hub = world_at(&fake, Arc::new(Hurried(SystemClock::new()))).await;
    let review = hub.prepared("gown", STALE, create(body_of("shared"))).await;
    fake.hold_volume_creations(true);
    let (status, page) = hub.agree(&review, "shared").await;
    fake.hold_volume_creations(false);
    assert!(status >= 400, "{status}: {page}");
    assert!(page.contains("in time"), "{page}");
    assert!(page.contains("The volume was not made"), "{page}");
    assert!(page.contains("Not made: "), "{page}");
    assert!(!page.contains("not known"), "{page}");
    let later = hub.used_page(&review).await;
    assert!(!later.contains("Look at what was made"), "{later}");
    let shown = api_of(&hub, &review).await;
    assert_eq!(shown["changes_made"], 0, "{shown}");
}

/// Of a review whose end is not known, neither the page nor the API counts
/// what was made as if they knew.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unknown_end_is_not_counted_as_nothing() {
    let hub = world().await;
    for (made, known) in [("0+/3", None), ("1+/3", Some(1))] {
        let quota = update(json!({"quota": 60 * MIB}));
        let review = hub.prepared("gown", STALE, quota).await;
        let store = &hub.app.store;
        let row = store.review(&review.id).await.unwrap().unwrap();
        let used = store.use_review(&row.id, row.session_id, hub.app.now());
        assert!(used.await.unwrap().is_some());
        let outcome = format!("deploy.interrupted {made}");
        let ended = store.finish_review(&row.id, &outcome, hub.app.now());
        ended.await.unwrap();
        let shown = api_of(&hub, &review).await;
        assert_eq!(shown["changes_made"].as_u64(), known, "{shown}");
        assert_eq!(shown["error"], "deploy.interrupted", "{shown}");
        let page = hub.used_page(&review).await;
        assert!(page.contains("Look at what was made"), "{page}");
        assert!(!page.contains("0 of the 3"), "{page}");
        let at_least = page.contains("At least 1 of the 3 lines");
        assert_eq!(at_least, known.is_some(), "{page}");
    }
}

/// The quota is stored and then the writers are refused: the quota is said to
/// be made.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_of_a_volume_made_in_part_says_which() {
    let hub = world().await;
    let both = json!({"quota": 60 * MIB, "shared_writers": true});
    let review = hub.prepared("gown", STALE, update(both)).await;
    openseat_store::testing_galaxies::change_after_each_quota(&hub.app.store)
        .await
        .unwrap();
    let (status, page) = hub.agree(&review, "shared").await;
    assert!((400..500).contains(&status), "{status}: {page}");
    let now = stored(&hub, "shared").await.unwrap();
    assert_eq!((now.quota_bytes, now.shared_writers), (60 << 20, false));
    assert!(page.contains("Made before it stopped: The quota"), "{page}");
    assert!(page.contains("Not made: How many spaces"), "{page}");
    assert!(!page.contains("makes nothing of what"), "{page}");
    let shown = api_of(&hub, &review).await;
    assert_eq!(shown["changes_made"], 1, "{shown}");
    assert_eq!(shown["changes_total"], 2, "{shown}");
}

/// A mount is of the volume and of the space as the page showed them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_mount_is_of_the_volume_and_the_space_it_showed() {
    let mut hub = world().await;
    let onto = |space: &str| mount(space, "shared", at("/mnt/x", true));
    // The volume changed: from now on several may write to it.
    let review = hub.prepared("gown", STALE, onto("board")).await;
    changed(&hub, "PATCH", Some(json!({"shared_writers": true}))).await;
    refused_as(&hub, &review, "board", CHANGED, "the volume changed").await;
    // That is no matter to who ends a mount.
    mounted(&hub, "ingest", Some(true)).await;
    let off = mount("ingest", "shared", Value::Null);
    let review = hub.prepared("gown", STALE, off).await;
    changed(&hub, "PATCH", Some(json!({"quota": 55 * MIB}))).await;
    hub.agreed(&review, "ingest").await;

    // Another space has the name.
    let review = hub.prepared("gown", STALE, onto("ingest")).await;
    let old = space(&hub, "ingest").await;
    let path = "/api/v1/spaces/ingest";
    let done = hub.change("gown", "DELETE", path, old.revision, None).await;
    assert!(done.status.is_success(), "{}", done.message());
    placed_space(&hub, "ingest").await;
    assert_ne!(space(&hub, "ingest").await.id, old.id);
    refused_as(&hub, &review, "ingest", CHANGED, "another space").await;

    // The space left the galaxy.
    let review = hub.prepared("gown", STALE, onto("board")).await;
    let offer = format!("{ANALYTICS}/spaces/board/offer");
    let to = json!({"to_user": "gown"});
    let token = hub.token("gown");
    let done = hub.send(token, "PUT", &offer, None, Some(to)).await;
    assert!(done.status.is_success(), "{}", done.message());
    let taken = hub.post("gown", "/api/v1/spaces/board/accept", json!({}));
    let taken = taken.await;
    assert!(taken.status.is_success(), "{}", taken.message());
    refused_as(&hub, &review, "board", CHANGED, "it left the galaxy").await;

    // Only the permission in the space is lost, and the space is as it was.
    let role = json!({
        "kind": "galaxy", "name": "keeper", "space_role": "viewer",
        "permissions": ["galaxy.open", "galaxy.volumes.manage"],
    });
    let made = hub.post("adm", "/api/v1/roles", role).await;
    assert_eq!(made.outcome(), (201, None), "{}", made.json());
    let id = hub.account("keeper", "publisher").await;
    hub.join("analytics", Member::User(id), "keeper").await;
    let editors = |who: &[&str]| json!({"name": "editors", "members": who});
    let made = hub
        .post("adm", "/api/v1/groups", editors(&["keeper"]))
        .await;
    assert_eq!(made.outcome(), (201, None), "{}", made.json());
    let rules = json!([{"principal_kind": "group", "principal": "editors",
        "role": "collaborator"}]);
    let list = Some(json!({"visibility": "private", "rules": rules}));
    let path = "/api/v1/spaces/ingest/access";
    let revision = space(&hub, "ingest").await.revision;
    let done = hub.change("gown", "PUT", path, revision, list).await;
    assert!(done.status.is_success(), "{}", done.message());
    let review = hub.prepared("keeper", STALE, onto("ingest")).await;
    let before = space(&hub, "ingest").await.revision;
    let group = hub.get("adm", "/api/v1/groups/editors").await.json();
    let revision = group["revision"].as_i64().unwrap();
    let path = "/api/v1/groups/editors";
    let done = hub.change("adm", "PUT", path, revision, Some(editors(&[])));
    let done = done.await;
    assert!(done.status.is_success(), "{}", done.message());
    assert_eq!(space(&hub, "ingest").await.revision, before);
    let gone = "auth.forbidden";
    refused_as(&hub, &review, "ingest", gone, "no editor any more").await;
    let id = stored(&hub, "shared").await.unwrap().id;
    let mounts = hub.app.store.mounts_of_volume(id).await.unwrap();
    assert!(mounts.is_empty(), "{mounts:?}");
}
