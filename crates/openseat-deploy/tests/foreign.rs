//! Foreign bundles (stage 3b): a held archive, the `convert` phase with a
//! converter of the test, a restart during it, who may deploy a held
//! archive and for how long, and the clean-up of spaces without a type.

mod common;

use common::*;
use openseat_deploy::deployment::DeployFrom;
use openseat_store::model::{DeploymentState, ServerRole, Space, User};
use openseat_store::repo::{DeploymentRepo, ForeignBundleRepo, SpaceRepo, UserRepo};
use openseat_types::api::Phase;
use openseat_types::api::deployments::{DeploymentLogEvent, PhaseStatus};
use openseat_types::error::ErrorCode;
use openseat_types::foreign::{Conversion, ForeignConverter, Lock, ReadFile, Refusal};
use openseat_types::id::{DeploymentId, UserId};
use openseat_types::ports::FileEntry;
use std::collections::BTreeMap;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

const FORMAT: &str = "test";
const HOUR: Duration = Duration::from_secs(3600);

/// While closed, a conversion waits in the converter.
#[derive(Default)]
struct Door {
    open: Mutex<bool>,
    opened: Condvar,
    entered: Mutex<usize>,
}

impl Door {
    fn closed() -> Arc<Self> {
        Arc::new(Self::default())
    }

    fn open(&self) {
        *self.open.lock().unwrap() = true;
        self.opened.notify_all();
    }

    fn entered(&self) -> usize {
        *self.entered.lock().unwrap()
    }
}

/// Converts an archive with `manifest.json` to a `fastapi` bundle of its
/// other files. An archive with a file `refuse` is refused.
struct TestConverter {
    door: Option<Arc<Door>>,
}

impl ForeignConverter for TestConverter {
    fn format(&self) -> &str {
        FORMAT
    }

    fn describe(&self, files: &[FileEntry], read: ReadFile<'_>) -> Result<Conversion, Refusal> {
        if let Some(door) = &self.door {
            *door.entered.lock().unwrap() += 1;
            // A test that fails before it opens the door must still end.
            let open = door.open.lock().unwrap();
            let _ = door
                .opened
                .wait_timeout_while(open, Duration::from_secs(60), |open| !*open)
                .unwrap();
        }
        if files.iter().any(|f| f.path == "refuse") {
            return Err(Refusal::new(
                ErrorCode::ConnectManifestInvalid,
                "the manifest says no",
            ));
        }
        if read("manifest.json", 1024).is_none() {
            return Err(Refusal::new(
                ErrorCode::ConnectManifestInvalid,
                "there is no manifest.json",
            ));
        }
        // An archive with a file `identity` asks for the viewer's identity
        // in the project file the converter writes.
        let add_files = if files.iter().any(|f| f.path == "public") {
            // An archive with a file `public` asks for a public space.
            vec![(
                "openseat.toml".to_owned(),
                b"schema_version = 1\n[space]\nname = \"x\"\ntype = \"fastapi\"\n\
                  [access]\nvisibility = \"public\"\n"
                    .to_vec(),
            )]
        } else if files.iter().any(|f| f.path == "identity") {
            vec![(
                "openseat.toml".to_owned(),
                b"schema_version = 1\n[space]\nname = \"x\"\ntype = \"fastapi\"\n\
                  [compat]\nconnect_identity = true\n"
                    .to_vec(),
            )]
        } else {
            Vec::new()
        };
        Ok(Conversion {
            content_type: "fastapi".into(),
            type_settings: BTreeMap::new(),
            interpreter: None,
            add_files,
            keep_files: files
                .iter()
                .map(|f| f.path.clone())
                .filter(|p| p != "manifest.json")
                .collect(),
            lock: Lock::InBundle("uv.lock".into()),
            notes: vec!["converted by the test converter".into()],
        })
    }
}

/// An archive as a Connect client writes it: members begin with `./`, and
/// directories are members too. It holds a project file of its own.
fn connect_archive(more: &[(&str, &str)]) -> Vec<u8> {
    use flate2::Compression;
    use flate2::write::GzEncoder;
    let mut builder = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
    let mut dir = tar::Header::new_gnu();
    dir.set_entry_type(tar::EntryType::Directory);
    dir.set_size(0);
    dir.set_mode(0o755);
    dir.set_cksum();
    builder
        .append_data(&mut dir.clone(), "./", std::io::empty())
        .unwrap();
    let project = "schema_version = 1\n[space]\nname = \"elsewhere\"\ntype = \"bash\"\n";
    let mut files = vec![
        ("./manifest.json", "{\"version\": 1}"),
        ("./openseat.toml", project),
        ("./main.py", MAIN_PY),
        ("./uv.lock", UV_LOCK),
    ];
    files.extend_from_slice(more);
    for (path, text) in files {
        let mut header = tar::Header::new_gnu();
        header.set_size(text.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder
            .append_data(&mut header, path, text.as_bytes())
            .unwrap();
    }
    builder
        .append_data(&mut dir, "./static/", std::io::empty())
        .unwrap();
    builder.into_inner().unwrap().finish().unwrap()
}

async fn with_converter(door: Option<Arc<Door>>) -> Hub {
    let hub = Hub::new().await;
    hub.deployer.add_converter(Arc::new(TestConverter { door }));
    hub
}

/// A space without a type, as a Connect client makes it.
async fn typeless(hub: &Hub, name: &str, external: Option<&str>) -> Space {
    hub.deployer
        .ensure_space_with(
            &name.parse().unwrap(),
            "",
            None,
            None,
            hub.user,
            external.map(str::to_owned),
        )
        .await
        .unwrap()
        .0
}

fn phases(hub: &Hub, id: DeploymentId) -> Vec<Phase> {
    hub.deployer
        .logs()
        .read(id, 0)
        .into_iter()
        .filter_map(|record| match record.event {
            DeploymentLogEvent::Phase(p) if p.status == PhaseStatus::Started => Some(p.name),
            _ => None,
        })
        .collect()
}

async fn other_user(hub: &Hub) -> UserId {
    named_user(hub, "bob").await
}

async fn named_user(hub: &Hub, name: &str) -> UserId {
    let now = hub.now();
    let user = User {
        id: UserId::new(),
        created_at: now,
        updated_at: now,
        revision: 1,
        name: name.into(),
        email: None,
        role: ServerRole::Publisher,
        password_hash: Some("x".into()),
        must_change_password: false,
        otp_expires_at: None,
        disabled: false,
        mail_off: false,
        email_verified: true,
    };
    hub.store.insert_user(&user).await.unwrap();
    user.id
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_foreign_bundle_is_converted_before_the_plan_and_gives_the_space_its_type() {
    let hub = with_converter(None).await;
    let space = typeless(&hub, "sales", Some("Sales report")).await;
    assert!(!space.has_type());
    let held = hub
        .deployer
        .hold_archive(space.id, FORMAT, &connect_archive(&[]), hub.user)
        .await
        .unwrap();
    let begun = hub
        .deployer
        .create_deployment_of(
            space.id,
            DeployFrom::Foreign(held.id),
            hub.user,
            false,
            false,
            openseat_deploy::Asked::by_the_hub(),
        )
        .await
        .unwrap();
    assert_eq!(begun.bundle_id, None);
    let ended = hub.finish(begun.id).await;
    assert_eq!(
        ended.state,
        DeploymentState::Succeeded,
        "{:?}",
        hub.deployer.deployment_error(&ended)
    );
    let shown = phases(&hub, begun.id);
    assert_eq!(&shown[..2], [Phase::Convert, Phase::Plan], "{shown:?}");
    let lines = hub.log_lines(begun.id).join("\n");
    assert!(lines.contains("converted by the test converter"), "{lines}");
    assert!(
        lines.contains("the archive's `openseat.toml` was replaced by a generated one"),
        "{lines}"
    );

    // The space has the type of its first deployment.
    let space = hub.reload(space.id).await;
    assert!(space.has_type());
    assert_eq!(space.content_type, "fastapi");
    // The held archive is gone once used.
    assert_eq!(hub.store.foreign_bundle(held.id).await.unwrap(), None);
    assert!(!hub.layout.held(space.id, held.id).exists());

    // The stored bundle is an ordinary one: it deploys again as it is.
    let bundle = ended.bundle_id.expect("the converted bundle");
    let again = hub
        .deployer
        .create_deployment_of(
            space.id,
            DeployFrom::Bundle(bundle),
            hub.user,
            false,
            false,
            openseat_deploy::Asked::by_the_hub(),
        )
        .await
        .unwrap();
    let again = hub.finish(again.id).await;
    assert_eq!(again.state, DeploymentState::Succeeded);
    assert_eq!(hub.active_version(space.id).await.number, 2);
    assert_eq!(phases(&hub, again.id)[0], Phase::Plan);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_conversion_that_is_refused_fails_and_keeps_the_archive() {
    let hub = with_converter(None).await;
    let space = typeless(&hub, "sales", None).await;
    let held = hub
        .deployer
        .hold_archive(
            space.id,
            FORMAT,
            &connect_archive(&[("./refuse", "")]),
            hub.user,
        )
        .await
        .unwrap();
    let begun = hub
        .deployer
        .create_deployment_of(
            space.id,
            DeployFrom::Foreign(held.id),
            hub.user,
            false,
            false,
            openseat_deploy::Asked::by_the_hub(),
        )
        .await
        .unwrap();
    let ended = hub.finish(begun.id).await;
    assert_eq!(ended.state, DeploymentState::Failed);
    let error = hub.deployer.deployment_error(&ended).unwrap();
    assert_eq!(error.code, ErrorCode::ConnectManifestInvalid);
    assert_eq!(error.phase, Some(Phase::Convert));
    assert!(!hub.reload(space.id).await.has_type());
    // The client may try again without uploading.
    hub.deployer
        .held_for(space.id, held.id, hub.user)
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restart_during_convert_interrupts_the_deployment_and_keeps_the_archive() {
    let door = Door::closed();
    let hub = with_converter(Some(door.clone())).await;
    let space = typeless(&hub, "sales", Some("Sales")).await;
    let held = hub
        .deployer
        .hold_archive(space.id, FORMAT, &connect_archive(&[]), hub.user)
        .await
        .unwrap();
    let begun = hub
        .deployer
        .create_deployment_of(
            space.id,
            DeployFrom::Foreign(held.id),
            hub.user,
            false,
            false,
            openseat_deploy::Asked::by_the_hub(),
        )
        .await
        .unwrap();
    hub.until("the conversion to begin", || async { door.entered() == 1 })
        .await;
    assert_eq!(
        hub.deployment(begun.id).await.state,
        DeploymentState::Converting
    );

    // The Hub stops while the converter works; the next one recovers.
    let next = Hub::on(hub.host.clone(), config());
    next.deployer
        .add_converter(Arc::new(TestConverter { door: None }));
    let report = next.deployer.recover().await.unwrap();
    assert_eq!(report.deployments, vec![begun.id]);
    let ended = next.deployment(begun.id).await;
    assert_eq!(ended.state, DeploymentState::Failed);
    assert_eq!(ended.error_code, Some(ErrorCode::DeployInterrupted));
    let kept = next
        .deployer
        .held_for(space.id, held.id, next.user)
        .await
        .unwrap();
    assert_eq!(kept.id, held.id);

    // The client deploys again without uploading.
    let again = next
        .deployer
        .create_deployment_of(
            space.id,
            DeployFrom::Foreign(held.id),
            next.user,
            false,
            false,
            openseat_deploy::Asked::by_the_hub(),
        )
        .await
        .unwrap();
    let again = next.finish(again.id).await;
    assert_eq!(
        again.state,
        DeploymentState::Succeeded,
        "{:?}",
        next.deployer.deployment_error(&again)
    );
    door.open();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_held_archive_is_for_its_uploader_for_an_hour_and_a_new_upload_replaces_it() {
    let hub = with_converter(None).await;
    let space = typeless(&hub, "sales", None).await;
    let first = hub
        .deployer
        .hold_archive(space.id, FORMAT, &connect_archive(&[]), hub.user)
        .await
        .unwrap();
    let second = hub
        .deployer
        .hold_archive(space.id, FORMAT, &connect_archive(&[]), hub.user)
        .await
        .unwrap();
    assert!(!hub.layout.held(space.id, first.id).exists());
    let gone = hub
        .deployer
        .create_deployment_of(
            space.id,
            DeployFrom::Foreign(first.id),
            hub.user,
            false,
            false,
            openseat_deploy::Asked::by_the_hub(),
        )
        .await
        .unwrap_err();
    assert_eq!(gone.code, ErrorCode::ForeignNotHeld);

    // Someone else, even one who may deploy, cannot use it.
    let bob = other_user(&hub).await;
    let refused = hub
        .deployer
        .held_for(space.id, second.id, bob)
        .await
        .unwrap_err();
    assert_eq!(refused.code, ErrorCode::ForeignNotHeld);

    // An hour later it is not held, and the clean-up deletes it.
    hub.clock.advance(HOUR);
    let late = hub
        .deployer
        .create_deployment_of(
            space.id,
            DeployFrom::Foreign(second.id),
            hub.user,
            false,
            false,
            openseat_deploy::Asked::by_the_hub(),
        )
        .await
        .unwrap_err();
    assert_eq!(late.code, ErrorCode::ForeignNotHeld);
    let report = hub.deployer.run_once(hub.now()).await;
    assert_eq!(report.held, 1, "{report:?}");
    assert!(!hub.layout.held(space.id, second.id).exists());
    assert_eq!(hub.store.list_foreign_bundles().await.unwrap(), []);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_typeless_space_of_a_client_is_deleted_a_day_after_its_last_upload() {
    let hub = with_converter(None).await;
    let early = typeless(&hub, "early", Some("Early")).await;
    let uploaded = typeless(&hub, "uploaded", Some("Uploaded")).await;
    let own = typeless(&hub, "own", None).await;
    let typed = hub.space("typed").await;

    hub.clock.advance(HOUR * 23);
    hub.deployer
        .hold_archive(uploaded.id, FORMAT, &connect_archive(&[]), hub.user)
        .await
        .unwrap();
    hub.clock.advance(HOUR * 2);
    let report = hub.deployer.run_once(hub.now()).await;
    assert!(report.errors.is_empty(), "{report:?}");
    assert_eq!(report.typeless_spaces, 1);
    let left = |names: &[&str]| {
        let names: Vec<String> = names.iter().map(|n| (*n).to_owned()).collect();
        names
    };
    let names = async || -> Vec<String> {
        hub.store
            .list_spaces()
            .await
            .unwrap()
            .into_iter()
            .map(|s| s.name.to_string())
            .collect()
    };
    // At 25 hours: the one uploaded to at 23 hours is still there.
    assert_eq!(names().await, left(&["own", "typed", "uploaded"]));
    assert!(hub.store.space(early.id).await.unwrap().is_none());

    // A day after its upload it is gone; one the person made is kept.
    hub.clock.advance(HOUR * 23);
    let report = hub.deployer.run_once(hub.now()).await;
    assert_eq!(report.typeless_spaces, 1);
    assert_eq!(names().await, left(&["own", "typed"]));
    assert!(!hub.layout.held_dir(uploaded.id).exists());
    assert!(hub.store.space(own.id).await.unwrap().is_some());
    assert!(hub.store.space(typed.id).await.unwrap().is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_typeless_space_with_a_deployment_in_progress_is_kept() {
    let door = Door::closed();
    let hub = with_converter(Some(door.clone())).await;
    let space = typeless(&hub, "sales", Some("Sales")).await;
    let held = hub
        .deployer
        .hold_archive(space.id, FORMAT, &connect_archive(&[]), hub.user)
        .await
        .unwrap();
    let begun = hub
        .deployer
        .create_deployment_of(
            space.id,
            DeployFrom::Foreign(held.id),
            hub.user,
            false,
            false,
            openseat_deploy::Asked::by_the_hub(),
        )
        .await
        .unwrap();
    hub.until("the conversion to begin", || async { door.entered() == 1 })
        .await;
    // The clean-up runs 30 hours on; the clock stays, so that the
    // conversion does not time out.
    let later = hub.now() + 30 * 3_600_000;
    let report = hub.deployer.run_once(later).await;
    assert_eq!(report.typeless_spaces, 0, "{report:?}");
    // Its archive outlives its hour while it is converted.
    assert_eq!(report.held, 0, "{report:?}");
    door.open();
    let ended = hub.finish(begun.id).await;
    assert_eq!(ended.state, DeploymentState::Succeeded);
    assert!(hub.store.space(space.id).await.unwrap().is_some());
    let deployments = hub.store.list_deployments(space.id, None, 5).await.unwrap();
    assert_eq!(deployments.len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_foreign_bundle_brings_its_compat_table_even_with_kept_settings() {
    let hub = with_converter(None).await;
    let space = hub.space("sales").await;
    // First deployed with the Hub's own CLI, without `[compat]`, and a
    // setting changed since.
    let first = project("sales", "[capacity]\nmax_instances = 2\n");
    hub.deploy(space.id, &fastapi_files(&first, MAIN_PY)).await;
    let mut space = hub.reload(space.id).await;
    assert_eq!(space.settings.compat.connect_identity, None);
    space.settings.capacity.max_instances = Some(3);
    hub.store.update_space(&space).await.unwrap();

    // A Connect publish keeps the settings and takes `[compat]`.
    let held = hub
        .deployer
        .hold_archive(
            space.id,
            FORMAT,
            &connect_archive(&[("./identity", "")]),
            hub.user,
        )
        .await
        .unwrap();
    let begun = hub
        .deployer
        .create_deployment_of(
            space.id,
            DeployFrom::Foreign(held.id),
            hub.user,
            false,
            true,
            openseat_deploy::Asked::by_the_hub(),
        )
        .await
        .unwrap();
    let ended = hub.finish(begun.id).await;
    assert_eq!(
        ended.state,
        DeploymentState::Succeeded,
        "{:?}",
        hub.deployer.deployment_error(&ended)
    );
    let space = hub.reload(space.id).await;
    assert_eq!(space.settings.compat.connect_identity, Some(true));
    assert_eq!(space.settings.capacity.max_instances, Some(3));

    // An ordinary deployment with kept settings keeps `[compat]` as well.
    let bundle = hub.upload(space.id, &fastapi_files(&first, MAIN_PY)).await;
    let begun = hub
        .deployer
        .create_deployment_of(
            space.id,
            DeployFrom::Bundle(bundle),
            hub.user,
            false,
            true,
            openseat_deploy::Asked::by_the_hub(),
        )
        .await
        .unwrap();
    assert_eq!(hub.finish(begun.id).await.state, DeploymentState::Succeeded);
    let space = hub.reload(space.id).await;
    assert_eq!(space.settings.compat.connect_identity, Some(true));
    assert_eq!(space.settings.capacity.max_instances, Some(3));

    // Without kept settings the project file's tables win, `[compat]`
    // among them.
    hub.deploy(space.id, &fastapi_files(&first, MAIN_PY)).await;
    let space = hub.reload(space.id).await;
    assert_eq!(space.settings.compat.connect_identity, None);
    assert_eq!(space.settings.capacity.max_instances, Some(2));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_uploader_holds_one_archive_and_one_a_deployment_needs_is_kept() {
    let door = Door::closed();
    let hub = with_converter(Some(door.clone())).await;
    let space = typeless(&hub, "sales", Some("Sales")).await;
    let archive = connect_archive(&[]);
    let mine = hub
        .deployer
        .hold_archive(space.id, FORMAT, &archive, hub.user)
        .await
        .unwrap();
    // A collaborator's upload replaces only their own.
    let bob = other_user(&hub).await;
    let theirs = hub
        .deployer
        .hold_archive(space.id, FORMAT, &archive, bob)
        .await
        .unwrap();
    hub.deployer
        .held_for(space.id, mine.id, hub.user)
        .await
        .unwrap();
    let begun = hub
        .deployer
        .create_deployment_of(
            space.id,
            DeployFrom::Foreign(mine.id),
            hub.user,
            false,
            false,
            openseat_deploy::Asked::by_the_hub(),
        )
        .await
        .unwrap();
    hub.until("the conversion to begin", || async { door.entered() == 1 })
        .await;
    // While it is converted, its uploader's next upload keeps it.
    let next = hub
        .deployer
        .hold_archive(space.id, FORMAT, &archive, hub.user)
        .await
        .unwrap();
    assert!(hub.layout.held(space.id, mine.id).exists());
    assert_eq!(
        hub.store
            .held_foreign_bundles(space.id)
            .await
            .unwrap()
            .len(),
        3
    );

    // The space holds at most eight; the ninth person is told so.
    for n in 0..5 {
        let user = named_user(&hub, &format!("user{n}")).await;
        hub.deployer
            .hold_archive(space.id, FORMAT, &archive, user)
            .await
            .unwrap();
    }
    let late = named_user(&hub, "late").await;
    let full = hub
        .deployer
        .hold_archive(space.id, FORMAT, &archive, late)
        .await
        .unwrap_err();
    assert_eq!(full.code, ErrorCode::DeployInProgress, "{full:?}");
    assert!(full.message.contains("8"), "{full:?}");
    // An uploader with one already replaces it even then.
    hub.deployer
        .hold_archive(space.id, FORMAT, &archive, bob)
        .await
        .unwrap();
    assert!(!hub.layout.held(space.id, theirs.id).exists());

    door.open();
    let ended = hub.finish(begun.id).await;
    assert_eq!(
        ended.state,
        DeploymentState::Succeeded,
        "{:?}",
        hub.deployer.deployment_error(&ended)
    );
    // Used, the archive is gone; the next one is still held.
    assert!(!hub.layout.held(space.id, mine.id).exists());
    hub.deployer
        .held_for(space.id, next.id, hub.user)
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deployment_waiting_for_the_space_keeps_its_archive_past_its_hour() {
    let door = Door::closed();
    let hub = with_converter(Some(door.clone())).await;
    let space = typeless(&hub, "sales", Some("Sales")).await;
    let first = hub
        .deployer
        .hold_archive(space.id, FORMAT, &connect_archive(&[]), hub.user)
        .await
        .unwrap();
    let begun = hub
        .deployer
        .create_deployment_of(
            space.id,
            DeployFrom::Foreign(first.id),
            hub.user,
            false,
            false,
            openseat_deploy::Asked::by_the_hub(),
        )
        .await
        .unwrap();
    hub.until("the conversion to begin", || async { door.entered() == 1 })
        .await;
    let bob = other_user(&hub).await;
    let second = hub
        .deployer
        .hold_archive(space.id, FORMAT, &connect_archive(&[]), bob)
        .await
        .unwrap();
    let waiting = {
        let deployer = hub.deployer.clone();
        let space = space.id;
        let id = second.id;
        tokio::spawn(async move {
            deployer
                .create_deployment_of(
                    space,
                    DeployFrom::Foreign(id),
                    bob,
                    true,
                    false,
                    openseat_deploy::Asked::by_the_hub(),
                )
                .await
        })
    };
    hub.until("the second deployment to wait", || async {
        hub.deployer.held_claimed(second.id)
    })
    .await;
    // Two hours on, the clean-up keeps both archives: one is converted,
    // the other is waited for.
    let later = hub.now() + 2 * 3_600_000;
    let report = hub.deployer.run_once(later).await;
    assert_eq!(report.held, 0, "{report:?}");
    assert!(hub.layout.held(space.id, second.id).exists());

    door.open();
    assert_eq!(hub.finish(begun.id).await.state, DeploymentState::Succeeded);
    let second_run = waiting.await.unwrap().unwrap();
    let ended = hub.finish(second_run.id).await;
    assert_eq!(
        ended.state,
        DeploymentState::Succeeded,
        "{:?}",
        hub.deployer.deployment_error(&ended)
    );
    assert!(!hub.deployer.held_claimed(second.id));
    assert!(ended.bundle_id.is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn held_files_that_no_row_names_are_swept() {
    let hub = with_converter(None).await;
    let space = typeless(&hub, "sales", None).await;
    let held = hub
        .deployer
        .hold_archive(space.id, FORMAT, &connect_archive(&[]), hub.user)
        .await
        .unwrap();
    let dir = hub.layout.held_dir(space.id);
    let orphan = hub
        .layout
        .held(space.id, openseat_types::id::ForeignBundleId::new());
    std::fs::write(&orphan, b"left by a crash").unwrap();
    // The clean-up leaves a fresh one: an upload names its file a moment
    // after writing it.
    let report = hub.deployer.run_once(hub.now()).await;
    assert_eq!(report.held_files, 0, "{report:?}");
    assert!(orphan.exists());
    let old = std::time::SystemTime::now() - Duration::from_secs(600);
    std::fs::File::options()
        .write(true)
        .open(&orphan)
        .unwrap()
        .set_modified(old)
        .unwrap();
    let report = hub.deployer.run_once(hub.now()).await;
    assert_eq!(report.held_files, 1, "{report:?}");
    assert!(!orphan.exists());
    assert!(hub.layout.held(space.id, held.id).exists());

    // At start, any file no row names goes, however new; so does an
    // unfinished upload.
    std::fs::write(&orphan, b"left by a crash").unwrap();
    let unfinished = dir.join(".tmp-left");
    std::fs::write(&unfinished, b"half").unwrap();
    let next = Hub::on(hub.host.clone(), config());
    let report = next.deployer.recover().await.unwrap();
    assert_eq!(report.held_files, 1, "{report:?}");
    assert!(!orphan.exists());
    assert!(!unfinished.exists());
    assert!(next.layout.held(space.id, held.id).exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_typeless_space_with_an_upload_under_way_is_kept() {
    let hub = with_converter(None).await;
    let space = typeless(&hub, "sales", Some("Sales")).await;
    let mut upload = hub.deployer.begin_held(space.id);
    upload.write(&connect_archive(&[])[..10]).await.unwrap();
    let later = hub.now() + 30 * 3_600_000;
    let report = hub.deployer.run_once(later).await;
    assert!(report.errors.is_empty(), "{report:?}");
    assert_eq!(report.typeless_spaces, 0, "{report:?}");
    drop(upload);
    // The upload counts as under way until the thread that checks its
    // archive has ended, which may be a moment after the upload is
    // dropped: the clean-up is asked again until that thread is over.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let report = loop {
        let report = hub.deployer.run_once(later).await;
        assert!(report.errors.is_empty(), "{report:?}");
        if report.typeless_spaces > 0 || std::time::Instant::now() >= deadline {
            break report;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    assert_eq!(report.typeless_spaces, 1, "{report:?}");
    assert!(hub.store.space(space.id).await.unwrap().is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_space_without_a_type_becomes_a_service_by_an_ordinary_bundle() {
    let hub = with_converter(None).await;
    let space = typeless(&hub, "sales", Some("Sales")).await;
    let project = project("sales", "");
    hub.deploy(space.id, &fastapi_files(&project, MAIN_PY))
        .await;
    let space = hub.reload(space.id).await;
    assert_eq!(space.content_type, "fastapi");
    assert_eq!(space.kind, openseat_store::model::SpaceKind::Service);
    let version = hub.active_version(space.id).await;
    hub.assert_serving(space.id, &version).await;
}

/// A foreign bundle whose project file asks for `public`, as one deployed
/// through the Connect extension, asks the Hub as an upload does (C50):
/// where the Hub refuses, its first deployment fails in the plan phase and
/// the space stays private.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_foreign_bundle_makes_its_space_public_only_where_the_hub_allows_it() {
    let hub = with_converter(None).await;
    hub.deployer.set_public_check(std::sync::Arc::new(|| {
        Err(openseat_types::error::Error::new(
            ErrorCode::IsolationProtectionMissing,
            "public spaces are not available here",
        ))
    }));
    let space = typeless(&hub, "sales", Some("Sales report")).await;
    let held = hub
        .deployer
        .hold_archive(
            space.id,
            FORMAT,
            &connect_archive(&[("./public", "")]),
            hub.user,
        )
        .await
        .unwrap();
    let begun = hub
        .deployer
        .create_deployment_of(
            space.id,
            DeployFrom::Foreign(held.id),
            hub.user,
            false,
            false,
            openseat_deploy::Asked::by_the_hub(),
        )
        .await
        .unwrap();
    let ended = hub.finish(begun.id).await;
    hub.assert_failed(&ended, ErrorCode::IsolationProtectionMissing, Phase::Plan)
        .await;
    let space = hub.reload(space.id).await;
    assert_eq!(
        space.visibility,
        openseat_types::project::Visibility::Private
    );
    assert_eq!(space.active_version_id, None);
}

/// GX0: the clean-up takes no held archive of a space that no account
/// owns, and does not delete such a space for being without a type; of
/// the other spaces it does both.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_held_archives_of_a_galaxys_space_are_kept() {
    let hub = with_converter(None).await;
    let mut kept = Vec::new();
    for name in ["ingest", "sales"] {
        let space = typeless(&hub, name, Some(name)).await;
        let held = hub
            .deployer
            .hold_archive(space.id, FORMAT, &connect_archive(&[]), hub.user)
            .await
            .unwrap();
        // A file no row names, old enough to be swept.
        let orphan = hub
            .layout
            .held(space.id, openseat_types::id::ForeignBundleId::new());
        std::fs::write(&orphan, b"left by a crash").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&orphan)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - Duration::from_secs(600))
            .unwrap();
        kept.push((space.id, held.id, orphan));
    }
    let analytics = hub.newer_galaxy("analytics").await;
    hub.give(kept[0].0, analytics).await;
    // The hour of an archive is over.
    hub.clock.advance(HOUR * 2);
    let report = hub.deployer.run_once(hub.now()).await;
    assert!(report.errors.is_empty(), "{report:?}");
    assert_eq!((report.held, report.held_files), (1, 1), "{report:?}");
    for (at, (space, held, orphan)) in kept.iter().enumerate() {
        let there = at == 0;
        assert_eq!(hub.layout.held(*space, *held).exists(), there);
        assert_eq!(orphan.exists(), there);
        assert_eq!(
            hub.store.foreign_bundle(*held).await.unwrap().is_some(),
            there
        );
    }
    // And so is the day of a space without a type.
    hub.clock.advance(HOUR * 48);
    let report = hub.deployer.run_once(hub.now()).await;
    assert!(report.errors.is_empty(), "{report:?}");
    assert_eq!(report.typeless_spaces, 1, "{report:?}");
    assert!(hub.store.space(kept[0].0).await.unwrap().is_some());
    assert!(hub.store.space(kept[1].0).await.unwrap().is_none());
    // Nor does the next start sweep them.
    let next = Hub::on(hub.host.clone(), config());
    next.deployer.recover().await.unwrap();
    assert!(hub.layout.held(kept[0].0, kept[0].1).exists() && kept[0].2.exists());
}
