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
        },
        tools: BTreeMap::from([("uv".to_owned(), uv_dir)]),
        r_platform: None,
        undecided: false,
        notes: Vec::new(),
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
    let mut ended = None;
    for _ in 0..4000 {
        let now = hub.deployer.run(run.id).await.unwrap();
        if now.state.is_terminal() {
            ended = Some(now);
            break;
        }
        hub.clock.advance(std::time::Duration::from_millis(500));
        hub.breathe().await;
    }
    let ended = ended.expect("the run ended");
    assert_eq!(
        ended.reason,
        Some(ErrorCode::BackendImageMissing),
        "{ended:?}"
    );
    let message = ended.message.unwrap_or_default();
    assert!(message.contains(&id('a')), "{message}");
    assert_eq!(hub.fake.run_specs().len(), started, "nothing was started");
}
