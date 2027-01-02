//! The choice of an image (stage 4.3, piece 4.3-G, §4): a deployment to a
//! backend whose kind has images is planned and built in the image the
//! project file names, or else in the first usable image with an
//! interpreter for the bundle; the version records the image's id and its
//! instances' specs carry it.

mod common;

use common::*;
use openseat_exec::FoundImage;
use openseat_exec::env::Platform;
use openseat_store::model::DeploymentState;
use openseat_store::repo::{EnvironmentRepo, ImageRepo};
use openseat_types::api::Phase;
use openseat_types::api::images::ImageState;
use openseat_types::config::{Interpreter, InterpretersConfig};
use openseat_types::error::ErrorCode;
use std::collections::BTreeMap;

fn id(c: char) -> String {
    c.to_string().repeat(64)
}

/// An image the fake declares: usable with these Python versions, and
/// with the uv the tests have as its tool.
fn image(name: &str, c: char, python: &[&str]) -> FoundImage {
    let uv_dir = find_uv().parent().unwrap().to_path_buf();
    FoundImage {
        name: name.into(),
        reference: format!("localhost/{name}:1"),
        id: Some(id(c)),
        platform: Some(Platform {
            os: "debian".into(),
            os_version: "12".into(),
            arch: "x86_64".into(),
            libc: None,
        }),
        state: ImageState::Usable,
        reason: None,
        interpreters: InterpretersConfig {
            python: python
                .iter()
                .map(|v| Interpreter {
                    version: (*v).into(),
                    path: format!("/usr/bin/python{v}").into(),
                })
                .collect(),
            r: Vec::new(),
            rust: Vec::new(),
            elixir: Vec::new(),
        },
        tools: BTreeMap::from([("uv".to_owned(), uv_dir)]),
        r_platform: None,
        undecided: false,
        notes: Vec::new(),
        problems: Vec::new(),
        examined: true,
    }
}

fn unusable(mut found: FoundImage) -> FoundImage {
    found.state = ImageState::Unusable;
    found.reason = Some("its self-test gave no answer: the Hub's shim does not run in it".into());
    found
}

fn files_with(project: &str) -> Vec<(&str, &str)> {
    fastapi_files(project, MAIN_PY)
}

/// [4.3-G] `[backend] image` names the image: the deployment is planned
/// and built in it, the environment's key and row carry its id, the
/// version records it, and the instance's spec carries it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_named_image_is_chosen() {
    let hub = Hub::new().await;
    hub.fake.set_images(vec![
        image("first", 'a', &["3.12"]),
        image("second", 'b', &["3.12"]),
    ]);
    let space = hub.space("sales").await;
    let project = project("sales", "[backend]\nimage = \"second\"\n");
    let deployed = hub.deploy(space.id, &files_with(&project)).await;
    assert_eq!(deployed.state, DeploymentState::Succeeded);
    let version = hub.active_version(space.id).await;
    assert_eq!(version.image_id, Some(id('b')));
    let prepared = hub.fake.prepared();
    assert_eq!(prepared.last().unwrap().image, Some(id('b')));
    let environment = hub
        .store
        .environment(version.environment_id.unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(environment.image_id, Some(id('b')));
    // Each image the backend reported is recorded, in its order.
    let rows = hub.store.images(DEFAULT).await.unwrap();
    let names: Vec<&str> = rows.iter().map(|r| r.name.as_str()).collect();
    assert_eq!(names, ["first", "second"]);
    assert_eq!(rows[1].os, "debian");
    let instance = hub
        .instances(space.id, openseat_dispatch::InstanceState::Ready)
        .pop()
        .unwrap();
    assert_eq!(hub.spec_of(&instance).image, Some(id('b')));
    assert!(hub.fake.asked().contains(&"images"));
}

/// [4.3-G] Without `[backend] image`, the first usable image in the
/// order of the configuration with an interpreter for the lockfile's
/// `requires-python` (`>=3.11`): not the first image, which has 3.10, and
/// not the unusable one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_first_image_with_the_interpreter_is_chosen() {
    let hub = Hub::new().await;
    hub.fake.set_images(vec![
        image("old", 'a', &["3.10"]),
        unusable(image("broken", 'b', &["3.12"])),
        image("new", 'c', &["3.12"]),
        image("newer", 'd', &["3.13"]),
    ]);
    let space = hub.space("sales").await;
    let project = project("sales", "");
    let deployed = hub.deploy(space.id, &files_with(&project)).await;
    assert_eq!(deployed.state, DeploymentState::Succeeded);
    let version = hub.active_version(space.id).await;
    assert_eq!(version.image_id, Some(id('c')));
    assert_eq!(
        version.interpreter_path.as_deref(),
        Some("/usr/bin/python3.12")
    );
    // `[runtime] python` wins over the lockfile.
    let other = hub.space("other").await;
    let project = common::project("other", "[runtime]\npython = \"3.13\"\n");
    let deployed = hub.deploy(other.id, &files_with(&project)).await;
    assert_eq!(deployed.state, DeploymentState::Succeeded);
    assert_eq!(hub.active_version(other.id).await.image_id, Some(id('d')));
}

/// [4.3-G] No usable image has an interpreter for the bundle:
/// `restore.interpreter_unavailable`, and nothing is prepared.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_image_with_the_interpreter_is_interpreter_unavailable() {
    let hub = Hub::new().await;
    hub.fake.set_images(vec![
        image("old", 'a', &["3.9"]),
        image("older", 'b', &["3.10"]),
    ]);
    let space = hub.space("sales").await;
    let project = project("sales", "");
    let begun = hub.begin(space.id, &files_with(&project)).await;
    let ended = hub.finish(begun.id).await;
    let body = hub
        .assert_failed(
            &ended,
            ErrorCode::RestoreInterpreterUnavailable,
            Phase::Plan,
        )
        .await;
    assert!(body.message.contains("3.10"), "{}", body.message);
    assert!(hub.fake.prepared().is_empty());
}

/// [4.3-G] The image named is unusable: `backend.image_unusable`, with
/// its reason; an image the runtime does not hold is
/// `backend.image_missing`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unusable_or_absent_image_is_refused() {
    let hub = Hub::new().await;
    let mut absent = image("absent", 'c', &["3.12"]);
    absent.id = None;
    absent.state = ImageState::Unusable;
    absent.reason = Some("not in the runtime user's image storage".into());
    hub.fake.set_images(vec![
        image("good", 'a', &["3.12"]),
        unusable(image("broken", 'b', &["3.12"])),
        absent,
    ]);
    let space = hub.space("sales").await;
    let project = project("sales", "[backend]\nimage = \"broken\"\n");
    let begun = hub.begin(space.id, &files_with(&project)).await;
    let ended = hub.finish(begun.id).await;
    let body = hub
        .assert_failed(&ended, ErrorCode::BackendImageUnusable, Phase::Plan)
        .await;
    assert!(body.message.contains("shim"), "{}", body.message);
    let project = common::project("sales", "[backend]\nimage = \"absent\"\n");
    let begun = hub.begin(space.id, &files_with(&project)).await;
    let ended = hub.finish(begun.id).await;
    hub.assert_failed(&ended, ErrorCode::BackendImageMissing, Phase::Plan)
        .await;
    assert!(hub.fake.prepared().is_empty());
}

/// [4.3-G] A name no `[[images]]` entry has: `backend.image_unknown`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unknown_image_name_is_image_unknown() {
    let hub = Hub::new().await;
    hub.fake.set_images(vec![image("good", 'a', &["3.12"])]);
    let space = hub.space("sales").await;
    let project = project("sales", "[backend]\nimage = \"nosuch\"\n");
    let begun = hub.begin(space.id, &files_with(&project)).await;
    let ended = hub.finish(begun.id).await;
    let body = hub
        .assert_failed(&ended, ErrorCode::BackendImageUnknown, Phase::Plan)
        .await;
    assert!(body.message.contains("good"), "{}", body.message);
}

/// [4.3-G] A backend without images chooses none: the version has no
/// image, and `[backend] image` has no effect.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_backend_without_images_chooses_none() {
    let hub = Hub::new().await;
    let space = hub.space("sales").await;
    let project = project("sales", "[backend]\nimage = \"any\"\n");
    let deployed = hub.deploy(space.id, &files_with(&project)).await;
    assert_eq!(deployed.state, DeploymentState::Succeeded);
    assert_eq!(hub.active_version(space.id).await.image_id, None);
    assert!(hub.store.images(DEFAULT).await.unwrap().is_empty());
}

/// A new `plumber` space.
async fn plumber_space(hub: &Hub) -> openseat_store::model::Space {
    hub.deployer
        .ensure_space(&"sales".parse().unwrap(), "plumber", None, None, hub.user)
        .await
        .unwrap()
        .0
}

/// A `plumber` bundle: R, with its lockfile naming R 4.4.1.
const PLUMBER_PROJECT: &str =
    "schema_version = 1\n\n[space]\nname = \"sales\"\ntype = \"plumber\"\n";
const PLUMBER_R: &str = "#* @get /\nfunction() \"hello\"\n";
const RENV_LOCK: &str = r#"{
  "R": {"Version": "4.4.1", "Repositories": [{"Name": "CRAN", "URL": "https://cloud.r-project.org"}]},
  "Packages": {"plumber": {"Package": "plumber", "Version": "1.2.1", "Source": "Repository", "Repository": "CRAN"}}
}"#;

/// [4.3-G, C138(10)] An R bundle on a backend with images (the `podman`
/// kind's rule) fails when the deployment is planned, with
/// `backend.image_unusable` and a message that says why, never late at
/// the build; nothing is prepared. Mutation caught: R planned on the
/// image and refused only by the build.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_r_bundle_on_a_backend_with_images_is_refused_at_plan() {
    let hub = Hub::new().await;
    let mut with_r = image("r", 'a', &["3.12"]);
    with_r.interpreters.r = vec![Interpreter {
        version: "4.4".into(),
        path: "/usr/lib/R/bin".into(),
    }];
    hub.fake.set_images(vec![with_r]);
    let space = plumber_space(&hub).await;
    let files = vec![
        ("openseat.toml", PLUMBER_PROJECT),
        ("plumber.R", PLUMBER_R),
        ("renv.lock", RENV_LOCK),
    ];
    let begun = hub.begin(space.id, &files).await;
    let ended = hub.finish(begun.id).await;
    let body = hub
        .assert_failed(&ended, ErrorCode::BackendImageUnusable, Phase::Plan)
        .await;
    assert!(
        body.message
            .contains("R environments are not built on a `podman` backend"),
        "{}",
        body.message
    );
    assert!(hub.fake.prepared().is_empty());
}

/// [4.3-G, C138(10)] A lockfile that names its language without a version
/// needs an image with that language: an R bundle whose `renv.lock` gives
/// no version, on a backend whose images have only Python, is
/// `restore.interpreter_unavailable` at plan.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_language_without_a_version_needs_an_image_with_it() {
    let hub = Hub::new().await;
    hub.fake.set_images(vec![image("py", 'a', &["3.12"])]);
    let space = plumber_space(&hub).await;
    let lock = RENV_LOCK.replace("\"Version\": \"4.4.1\", ", "");
    let files = vec![
        ("openseat.toml", PLUMBER_PROJECT),
        ("plumber.R", PLUMBER_R),
        ("renv.lock", lock.as_str()),
    ];
    let begun = hub.begin(space.id, &files).await;
    let ended = hub.finish(begun.id).await;
    let body = hub
        .assert_failed(
            &ended,
            ErrorCode::RestoreInterpreterUnavailable,
            Phase::Plan,
        )
        .await;
    assert!(body.message.contains("R interpreter"), "{}", body.message);
    assert!(hub.fake.prepared().is_empty());
}

/// [4.3-H] A run of a version on an image carries the image's id, and its
/// tools are those the image's record lists, not the host's `[tools]`
/// (C138(4)).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_on_an_image_runs_in_it_with_the_images_tools() {
    use openseat_exec::fake::RunBehaviour;
    let hub = Hub::new().await;
    let mut found = image("docs", 'a', &["3.12"]);
    found
        .tools
        .insert("quarto".into(), "/image/quarto/bin".into());
    hub.fake.set_images(vec![found]);
    hub.deployer.start_runner();
    let space = hub
        .deployer
        .ensure_space(&"report".parse().unwrap(), "quarto", None, None, hub.user)
        .await
        .unwrap()
        .0;
    let project = "schema_version = 1\n\n[space]\nname = \"report\"\ntype = \"quarto\"\n";
    hub.fake
        .push_run_behaviour(RunBehaviour::succeeds(&[("report.html", "<p>one</p>")]));
    let deployed = hub
        .deploy(
            space.id,
            &[("openseat.toml", project), ("report.qmd", "# One\n")],
        )
        .await;
    assert_eq!(deployed.state, DeploymentState::Succeeded);
    assert_eq!(hub.active_version(space.id).await.image_id, Some(id('a')));
    let spec = hub.fake.run_specs().pop().unwrap();
    assert_eq!(spec.image, Some(id('a')));
    assert_eq!(
        spec.tool_paths,
        [std::path::PathBuf::from("/image/quarto/bin")]
    );
    assert_eq!(spec.command[0], "/image/quarto/bin/quarto");
}

/// [4.3-H, C139(7), H10] A run of a version whose image has no record any
/// more is refused with `backend.image_missing`, naming the image's id,
/// before anything of it is made or started. Mutation caught: the missing
/// record read as an image without tools (the run failed later, as a
/// tool missing, with a wrong message).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_whose_image_has_no_record_is_image_missing() {
    use openseat_exec::fake::RunBehaviour;
    let hub = Hub::new().await;
    let mut found = image("docs", 'a', &["3.12"]);
    found
        .tools
        .insert("quarto".into(), "/image/quarto/bin".into());
    hub.fake.set_images(vec![found]);
    hub.deployer.start_runner();
    let space = hub
        .deployer
        .ensure_space(&"report".parse().unwrap(), "quarto", None, None, hub.user)
        .await
        .unwrap()
        .0;
    let project = "schema_version = 1\n\n[space]\nname = \"report\"\ntype = \"quarto\"\n";
    hub.fake
        .push_run_behaviour(RunBehaviour::succeeds(&[("report.html", "<p>one</p>")]));
    let deployed = hub
        .deploy(
            space.id,
            &[("openseat.toml", project), ("report.qmd", "# One\n")],
        )
        .await;
    assert_eq!(deployed.state, DeploymentState::Succeeded);
    let started = hub.fake.run_specs().len();
    hub.on_the_database("DELETE FROM images").await;
    let run = hub
        .deployer
        .request_run(space.id, Some(hub.user))
        .await
        .unwrap();
    let ended = hub.run_ended(run.id).await;
    assert_eq!(
        ended.reason,
        Some(ErrorCode::BackendImageMissing),
        "{ended:?}"
    );
    let message = ended.message.unwrap_or_default();
    assert!(message.contains(&id('a')), "{message}");
    assert_eq!(hub.fake.run_specs().len(), started, "nothing was started");
}

/// An administrator, who starts the rebuilds.
async fn admin(hub: &Hub) -> openseat_types::id::UserId {
    use openseat_store::model::{ServerRole, User};
    use openseat_store::repo::UserRepo;
    let now = hub.now();
    let user = User {
        id: openseat_types::id::UserId::new(),
        created_at: now,
        updated_at: now,
        revision: 1,
        name: "operator".into(),
        email: None,
        role: ServerRole::Admin,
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

/// Waits until the rebuild is no longer running.
async fn rebuilt(
    hub: &Hub,
    id: openseat_types::id::RebuildId,
) -> openseat_types::api::rebuilds::Rebuild {
    use openseat_types::api::rebuilds::RebuildState;
    for _ in 0..4000 {
        let rebuild = hub.deployer.rebuild(id).await.unwrap().unwrap();
        if rebuild.state != RebuildState::Running {
            return rebuild;
        }
        hub.breathe().await;
    }
    panic!("the rebuild did not end");
}

fn by_image(name: &str) -> openseat_types::api::rebuilds::RebuildRequest {
    openseat_types::api::rebuilds::RebuildRequest {
        image: Some(name.into()),
        ..Default::default()
    }
}

/// [4.3-I] `rebuild --image default` takes only the spaces whose active
/// version runs on an older id of `default`: not a space on its current
/// id, not one on another image, not one without an active version. The
/// space is deployed again onto the current id, by the administrator,
/// with the trigger `rebuild`. An unknown name, a name whose current
/// image is missing, and `image` beside another selection are refused,
/// and nothing is stored.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rebuild_by_image_takes_the_spaces_on_an_older_id_of_it() {
    use openseat_types::api::deployments::DeploymentTrigger;
    use openseat_types::api::rebuilds::{RebuildRequest, RebuildSpaceState};
    let hub = Hub::new().await;
    let admin = admin(&hub).await;
    hub.fake.set_images(vec![
        image("default", 'a', &["3.12"]),
        image("other", 'b', &["3.12"]),
    ]);
    let old = hub.space("old").await;
    let deployed = hub.deploy(old.id, &files_with(&project("old", ""))).await;
    assert_eq!(deployed.state, DeploymentState::Succeeded);
    let elsewhere = hub.space("elsewhere").await;
    let project_b = project("elsewhere", "[backend]\nimage = \"other\"\n");
    hub.deploy(elsewhere.id, &files_with(&project_b)).await;
    let _never = hub.space("never").await;
    // The operator loads a rebuilt `default` under the same reference:
    // a new id.
    hub.fake.set_images(vec![
        image("default", 'c', &["3.12"]),
        image("other", 'b', &["3.12"]),
    ]);
    let current = hub.space("current").await;
    hub.deploy(current.id, &files_with(&project("current", "")))
        .await;
    assert_eq!(hub.active_version(old.id).await.image_id, Some(id('a')));
    assert_eq!(hub.active_version(current.id).await.image_id, Some(id('c')));
    assert_eq!(
        hub.active_version(elsewhere.id).await.image_id,
        Some(id('b'))
    );

    // Refused, nothing stored.
    let mut missing = image("default", 'c', &["3.12"]);
    missing.id = None;
    missing.state = ImageState::Unusable;
    for (request, code) in [
        (by_image("nonesuch"), ErrorCode::BackendImageUnknown),
        (
            RebuildRequest {
                all: true,
                ..by_image("default")
            },
            ErrorCode::RequestInvalid,
        ),
        (
            RebuildRequest {
                to_backend: Some(DEFAULT.into()),
                ..by_image("default")
            },
            ErrorCode::RequestInvalid,
        ),
    ] {
        let e = hub
            .deployer
            .start_rebuild(admin, request.clone(), &|_| true, &|_| true, &|_| true)
            .await
            .unwrap_err();
        assert_eq!(e.code, code, "{request:?}: {e}");
    }
    hub.fake
        .set_images(vec![missing, image("other", 'b', &["3.12"])]);
    let e = hub
        .deployer
        .start_rebuild(admin, by_image("default"), &|_| true, &|_| true, &|_| true)
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::BackendImageMissing, "{e}");
    assert!(hub.events.last("rebuild.started").is_none());

    hub.fake.set_images(vec![
        image("default", 'c', &["3.12"]),
        image("other", 'b', &["3.12"]),
    ]);
    let started = hub
        .deployer
        .start_rebuild(admin, by_image("default"), &|_| true, &|_| true, &|_| true)
        .await
        .unwrap();
    let names: Vec<&str> = started.spaces.iter().map(|s| s.space.as_str()).collect();
    assert_eq!(names, ["old"]);
    assert_eq!(
        hub.events.last("rebuild.started").unwrap().detail["image"],
        "default"
    );
    let ended = rebuilt(&hub, started.id).await;
    assert_eq!(
        ended.spaces[0].state,
        RebuildSpaceState::Succeeded,
        "{ended:?}"
    );
    let version = hub.active_version(old.id).await;
    assert_eq!(version.image_id, Some(id('c')));
    assert_eq!(version.number, 2);
    let row = hub.deployment(ended.spaces[0].deployment_id.unwrap()).await;
    assert_eq!(row.trigger, DeploymentTrigger::Rebuild);
    // Again: no space is left on an older id of `default`.
    let again = hub
        .deployer
        .start_rebuild(admin, by_image("default"), &|_| true, &|_| true, &|_| true)
        .await
        .unwrap();
    assert!(again.spaces.is_empty(), "{again:?}");
    rebuilt(&hub, again.id).await;
}

/// [4.3-I, C141(6)] A rebuild by image looks at each space again before
/// its turn: a space a person deployed onto the current id while the
/// rebuild waited for that deployment is skipped, saying why, and not
/// deployed again. Mutation caught: the selection taken as it was at the
/// start.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_space_moved_onto_the_current_id_before_its_turn_is_skipped() {
    use openseat_types::api::rebuilds::RebuildSpaceState;
    let hub = Hub::new().await;
    let admin = admin(&hub).await;
    hub.fake.set_images(vec![image("default", 'a', &["3.12"])]);
    let space = hub.space("old").await;
    hub.deploy(space.id, &files_with(&project("old", ""))).await;
    assert_eq!(hub.active_version(space.id).await.image_id, Some(id('a')));
    hub.fake.set_images(vec![image("default", 'c', &["3.12"])]);
    // A person's deployment is under way, onto the current id.
    hub.backend.hold_prepare(true);
    let mine = hub.begin(space.id, &files_with(&project("old", ""))).await;
    hub.until("the build to begin", || async {
        hub.backend.prepares_begun() == 1
    })
    .await;
    let started = hub
        .deployer
        .start_rebuild(admin, by_image("default"), &|_| true, &|_| true, &|_| true)
        .await
        .unwrap();
    let names: Vec<&str> = started.spaces.iter().map(|s| s.space.as_str()).collect();
    assert_eq!(names, ["old"]);
    hub.backend.hold_prepare(false);
    assert_eq!(hub.finish(mine.id).await.state, DeploymentState::Succeeded);
    assert_eq!(hub.active_version(space.id).await.image_id, Some(id('c')));
    let ended = rebuilt(&hub, started.id).await;
    assert_eq!(
        ended.spaces[0].state,
        RebuildSpaceState::Skipped,
        "{ended:?}"
    );
    let reason = ended.spaces[0].reason.clone().unwrap_or_default();
    assert!(reason.contains("no longer runs on an older id"), "{reason}");
    assert_eq!(hub.active_version(space.id).await.number, 2);
}

/// A person's deployment that ends between the rebuild's look at the
/// space and the rebuild's own deployment is not put under an older
/// bundle: the rebuild reads the space again once its deployment exists,
/// cancels it, and looks again. Before, the rebuild deployed the bundle of
/// the version it had read, over the person's new version. The look and
/// the deployment are held apart here at the read between them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deployment_that_ends_between_the_rebuild_s_look_and_its_deployment_is_kept() {
    use openseat_types::api::rebuilds::RebuildSpaceState;
    let hub = Hub::new().await;
    let admin = admin(&hub).await;
    hub.fake.set_images(vec![image("default", 'a', &["3.12"])]);
    let space = hub.space("old").await;
    hub.deploy(space.id, &files_with(&project("old", ""))).await;
    hub.fake.set_images(vec![image("default", 'c', &["3.12"])]);
    // The rebuild has looked at the space, and found it on the older id.
    hub.store.hold("version_source", 1);
    let started = hub
        .deployer
        .start_rebuild(admin, by_image("default"), &|_| true, &|_| true, &|_| true)
        .await
        .unwrap();
    hub.until("the rebuild's look at the space", || async {
        hub.store.held("version_source") == 1
    })
    .await;
    // A person deploys meanwhile, onto the current id.
    let mine = hub.deploy(space.id, &files_with(&project("old", ""))).await;
    let active = hub.active_version(space.id).await;
    assert_eq!(Some(active.id), mine.version_id);
    assert_eq!(active.image_id, Some(id('c')));
    hub.store.let_go("version_source");
    let ended = rebuilt(&hub, started.id).await;
    assert_eq!(
        ended.spaces[0].state,
        RebuildSpaceState::Skipped,
        "{ended:?}"
    );
    let reason = ended.spaces[0].reason.clone().unwrap_or_default();
    assert!(reason.contains("no longer runs on an older id"), "{reason}");
    let after = hub.active_version(space.id).await;
    assert_eq!(after.id, active.id, "the person's version stays active");
    assert_eq!(after.number, 2);
}

/// C156(3): the rebuild's second look at the space, once its own
/// deployment exists (C155), can fail at the store. The rebuild then
/// cannot tell whether another version became active, and cancels its
/// deployment on the same path: it waits for the cancelled deployment
/// and looks at the space anew. Here nothing else changed, so the space
/// is then rebuilt by a second deployment. Before, the failed read left
/// the turn with its deployment running, not cancelled and recorded
/// nowhere. The read is held and then failed while the deployment waits
/// in its preparation. Mutation caught: the read's failure returned
/// from the turn (the first deployment is then never cancelled).
#[tokio::test(flavor = "current_thread")]
async fn a_rebuild_that_cannot_take_its_second_look_cancels_and_looks_again() {
    use openseat_store::repo::DeploymentRepo;
    use openseat_types::api::deployments::DeploymentTrigger;
    use openseat_types::api::rebuilds::RebuildSpaceState;
    let hub = Hub::new().await;
    let admin = admin(&hub).await;
    hub.fake.set_images(vec![image("default", 'a', &["3.12"])]);
    let space = hub.space("old").await;
    hub.deploy(space.id, &files_with(&project("old", ""))).await;
    hub.fake.set_images(vec![image("default", 'c', &["3.12"])]);
    // The first read of the space after the rebuild's deployment was
    // queued is the rebuild's second look: it is held. The deployment
    // itself waits in its preparation.
    hub.backend.hold_prepare(true);
    let builds = hub.backend.prepares_begun();
    let once = std::sync::atomic::AtomicBool::new(false);
    let store = hub.store.clone();
    hub.events.on_event(Some(Box::new(move |event| {
        if event.kind == "deployment.queued"
            && !once.swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            store.hold("space", 1);
        }
    })));
    let started = hub
        .deployer
        .start_rebuild(admin, by_image("default"), &|_| true, &|_| true, &|_| true)
        .await
        .unwrap();
    hub.until("the rebuild's second look", || async {
        hub.store.held("space") == 1
    })
    .await;
    let rebuilds = |hub: &Hub| {
        let (store, space) = (hub.store.clone(), space.id);
        async move {
            store
                .list_deployments(space, None, 10)
                .await
                .unwrap()
                .into_iter()
                .filter(|d| d.trigger == DeploymentTrigger::Rebuild)
                .collect::<Vec<_>>()
        }
    };
    let first = rebuilds(&hub).await;
    assert_eq!(first.len(), 1, "{first:?}");
    // The deployment stands in its preparation when it is cancelled.
    hub.until(
        "the rebuild's deployment to wait in its preparation",
        || async { hub.backend.prepares_begun() > builds },
    )
    .await;
    // The read fails: the one that is held, and no other. The
    // deployment's own task reads the space too, and so does this test
    // when it asks for the rebuild; a fault set for the next read that
    // succeeds can be taken by one of those while the held read is still
    // on its way.
    hub.store.let_go_and_lose("space");
    hub.until("the rebuild's deployment to be cancelled", || async {
        hub.store
            .deployment(first[0].id)
            .await
            .unwrap()
            .is_some_and(|d| d.state == DeploymentState::Cancelled)
    })
    .await;
    hub.events.on_event(None);
    hub.backend.hold_prepare(false);
    let ended = rebuilt(&hub, started.id).await;
    assert_eq!(
        ended.spaces[0].state,
        RebuildSpaceState::Succeeded,
        "{ended:?}"
    );
    let all = rebuilds(&hub).await;
    assert_eq!(all.len(), 2, "{all:?}");
    let second = all.iter().find(|d| d.id != first[0].id).unwrap();
    assert_eq!(second.state, DeploymentState::Succeeded, "{all:?}");
    assert_eq!(ended.spaces[0].deployment_id, Some(second.id), "{ended:?}");
    assert_eq!(hub.active_version(space.id).await.image_id, Some(id('c')));
}

/// [4.3-I, §5] A start refused with `backend.image_missing` says the
/// image absent: a space whose active version runs on it is
/// `platform_changed` (`image_missing`); a space on another id is not.
/// The store says which ids versions and environments need.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_start_refused_for_a_missing_image_marks_its_spaces() {
    use openseat_exec::fake::Behaviour;
    let hub = Hub::new().await;
    hub.fake.set_images(vec![
        image("default", 'a', &["3.12"]),
        image("other", 'b', &["3.12"]),
    ]);
    let on_a = hub.space("on-a").await;
    hub.deploy(on_a.id, &files_with(&project("on-a", ""))).await;
    let on_b = hub.space("on-b").await;
    let named = project("on-b", "[backend]\nimage = \"other\"\n");
    hub.deploy(on_b.id, &files_with(&named)).await;
    assert_eq!(hub.store.images_needed().await.unwrap(), [id('a'), id('b')]);
    assert!(!hub.deployer.image_missing(on_a.id).await.unwrap());
    // The next start of an instance on `a` finds the image gone.
    hub.fake
        .push_behaviour(Behaviour::StartFails(openseat_types::error::Error::new(
            ErrorCode::BackendImageMissing,
            "the image is not in the runtime user's storage",
        )));
    let begun = hub.begin(on_a.id, &files_with(&project("on-a", ""))).await;
    let again = hub.finish(begun.id).await;
    assert_eq!(again.state, DeploymentState::Failed);
    assert!(hub.deployer.image_missing(on_a.id).await.unwrap());
    assert!(hub.deployer.platform_changed(on_a.id).await.unwrap());
    assert!(!hub.deployer.image_missing(on_b.id).await.unwrap());
    assert!(!hub.deployer.platform_changed(on_b.id).await.unwrap());
}
