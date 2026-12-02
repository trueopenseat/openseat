//! R content for real: Shiny for R and Plumber, restored by renv and
//! started on the instance's Unix socket by the Hub's launch scripts.
//!
//! Needs R with `Rscript` beside it, the compilers R packages are built
//! with, and an R package repository that holds the versions in the
//! fixtures' `renv.lock` files:
//!
//! *   `OPENSEAT_TEST_R_REPOSITORY`: the https URL of the repository.
//!     Without it the tests use Posit Public Package Manager.
//! *   `OPENSEAT_TEST_RENV_VERSION`: the renv version that repository
//!     holds, where it is not the Hub's default.
//!
//! A machine without R fails these tests. `OPENSEAT_SKIP_R_TESTS=1` skips
//! them and says so, so that a skipped test is visible where it is set.

mod common;

use common::{ADMIN_PASSWORD, Hub, hub_binary, project};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

const SKIP_VARIABLE: &str = "OPENSEAT_SKIP_R_TESTS";
const REPOSITORY_VARIABLE: &str = "OPENSEAT_TEST_R_REPOSITORY";
const RENV_VARIABLE: &str = "OPENSEAT_TEST_RENV_VERSION";
const DEFAULT_REPOSITORY: &str = "https://packagemanager.posit.co/cran/latest";
const SHINY: &str = "shiny-r-fixture";
const PLUMBER: &str = "plumber-fixture";

/// An R installation, as `openseat-hub detect-interpreters` reports it.
struct R {
    version: String,
    path: PathBuf,
}

/// The first R the Hub's own detection finds, or why there is none.
fn find_r() -> Result<R, String> {
    let output = Command::new(hub_binary())
        .arg("detect-interpreters")
        .output()
        .expect("the Hub binary runs");
    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    let found: toml::Table = text.parse().expect("the output is configuration");
    let Some(first) = found
        .get("interpreters")
        .and_then(|i| i.get("r"))
        .and_then(|r| r.get(0))
    else {
        return Err("`openseat-hub detect-interpreters` found no R".to_owned());
    };
    assert!(
        text.contains("repositories"),
        "the operator is told that R needs a repository:\n{text}"
    );
    let r = R {
        version: first["version"].as_str().unwrap().to_owned(),
        path: first["path"].as_str().unwrap().into(),
    };
    if !r.path.with_file_name("Rscript").is_file() {
        return Err(format!("there is no Rscript beside {}", r.path.display()));
    }
    Ok(r)
}

/// Whether the tests run: yes with R, no with the skip variable, and
/// otherwise a failure that names the variable.
fn r_tests_can_run(found: Result<R, String>, skip: Option<&str>) -> Result<Option<R>, String> {
    match (found, skip) {
        (Ok(r), _) => Ok(Some(r)),
        (Err(why), Some("1")) => {
            eprintln!("SKIPPED: the R end-to-end tests did not run: {why} ({SKIP_VARIABLE}=1)");
            Ok(None)
        }
        (Err(why), _) => Err(format!(
            "the R end-to-end tests cannot run here: {why}. Install R (on Ubuntu: \
             `apt-get install r-base-core r-base-dev`), or set {SKIP_VARIABLE}=1 where it \
             is acceptable and visible that R content is not tested"
        )),
    }
}

fn r_or_skip() -> Option<R> {
    let skip = std::env::var(SKIP_VARIABLE).ok();
    r_tests_can_run(find_r(), skip.as_deref()).unwrap_or_else(|why| panic!("{why}"))
}

/// The distribution's code name, which names the pre-built packages of a
/// Package Manager repository: `noble` on Ubuntu 24.04.
fn platform() -> String {
    std::fs::read_to_string("/etc/os-release")
        .unwrap_or_default()
        .lines()
        .find_map(|line| line.strip_prefix("VERSION_CODENAME="))
        .map(|name| name.trim_matches('"').to_owned())
        .unwrap_or_else(|| "noble".to_owned())
}

fn append_config(hub: &Hub, text: &str) {
    let mut config = std::fs::read_to_string(hub.config_path()).unwrap();
    config.push_str(text);
    std::fs::write(hub.config_path(), config).unwrap();
}

/// Lists the R interpreter. The repository is not set yet.
fn configure_r(hub: &Hub, r: &R) {
    if let Ok(version) = std::env::var(RENV_VARIABLE) {
        let config = std::fs::read_to_string(hub.config_path()).unwrap();
        assert!(config.contains("[tools]\n"));
        let config = config.replace(
            "[tools]\n",
            &format!("[tools]\nrenv_version = \"{version}\"\n"),
        );
        std::fs::write(hub.config_path(), config).unwrap();
    }
    append_config(
        hub,
        &format!(
            "\n[[interpreters.r]]\nversion = \"{}\"\npath = \"{}\"\n",
            r.version,
            r.path.display()
        ),
    );
}

/// Names the repository and allows its host.
fn configure_repository(hub: &Hub) {
    let repository =
        std::env::var(REPOSITORY_VARIABLE).unwrap_or_else(|_| DEFAULT_REPOSITORY.to_owned());
    let host = repository
        .strip_prefix("https://")
        .unwrap_or_else(|| panic!("{REPOSITORY_VARIABLE} must be an https URL: {repository}"))
        .split('/')
        .next()
        .unwrap()
        .to_owned();
    // Posit Package Manager answers some downloads with a redirect to this
    // second host; a build may reach only hosts that are listed.
    let also = if host == "packagemanager.posit.co" {
        ", \"rspm-sync.rstudio.com\""
    } else {
        ""
    };
    append_config(
        hub,
        &format!(
            "\n[repositories]\nr = \"{repository}\"\nr_platform = \"{}\"\n\
             allowed_hosts = [\"pypi.org\", \"files.pythonhosted.org\", \"{host}\"{also}]\n",
            platform()
        ),
    );
}

/// A Hub with R and its repository, started, with the administrator
/// signed in.
fn hub_with_r(r: &R) -> Hub {
    hub_with_r_in(r, Hub::new())
}

fn hub_with_r_in(r: &R, mut hub: Hub) -> Hub {
    configure_r(&hub, r);
    configure_repository(&hub);
    let check = hub.operator(&["check"]);
    assert!(
        check.stdout.contains(&format!("r {}: found at", r.version)),
        "{}",
        check.all()
    );
    assert!(
        check.stdout.contains("  repository: https://"),
        "{}",
        check.all()
    );
    let otp = hub.operator(&["init-admin"]).ok().stdout.trim().to_owned();
    hub.start();
    hub.login("admin", "admin", &otp, Some(ADMIN_PASSWORD), true)
        .ok();
    hub
}

/// `openseat init` in a copy of the fixture. The project asks for the R
/// that is installed, whatever version the lockfile was written with.
fn init(hub: &Hub, r: &R, fixture: &str, space: &str) -> PathBuf {
    let dir = project(hub, fixture, space);
    assert!(dir.join(".Rprofile").is_file(), "the fixture has a profile");
    let ran = hub.cli("admin", Some(&dir), &["init"], None).ok();
    let path = dir.join("openseat.toml");
    let mut file: toml::Table = std::fs::read_to_string(&path).unwrap().parse().unwrap();
    assert_eq!(
        file["space"]["type"].as_str(),
        Some(fixture),
        "{}",
        ran.all()
    );
    // The lockfile's R version is what `init` proposes.
    assert_eq!(file["runtime"]["r"].as_str(), Some("4.3"), "{}", ran.all());
    file["runtime"]
        .as_table_mut()
        .unwrap()
        .insert("r".to_owned(), r.version.clone().into());
    std::fs::write(&path, file.to_string()).unwrap();
    dir
}

/// The deployment that builds the environment. When it fails, the reason
/// is most often the repository, so the message says how to choose one.
fn first_deploy(hub: &Hub, dir: &Path) -> common::Ran {
    let deployed = hub.cli("admin", Some(dir), &["deploy"], None);
    assert_eq!(
        deployed.code,
        0,
        "the deployment failed. R packages come from {}; set {REPOSITORY_VARIABLE} to an \
         https repository that holds the versions in the fixture's renv.lock, and \
         {RENV_VARIABLE} to the renv version it holds, where that is another one:\n{}",
        std::env::var(REPOSITORY_VARIABLE).unwrap_or_else(|_| DEFAULT_REPOSITORY.to_owned()),
        deployed.all()
    );
    deployed
}

/// Every environment the Hub has built.
fn environments(hub: &Hub) -> Vec<PathBuf> {
    std::fs::read_dir(hub.data_dir().join("envs"))
        .map(|entries| entries.flatten().map(|e| e.path()).collect())
        .unwrap_or_default()
}

/// The symbolic links below a directory, and the files that can be
/// written.
fn links_and_writable(dir: &Path, found: &mut (Vec<PathBuf>, Vec<PathBuf>)) {
    use std::os::unix::fs::PermissionsExt;
    for entry in std::fs::read_dir(dir).unwrap().flatten() {
        let path = entry.path();
        let meta = std::fs::symlink_metadata(&path).unwrap();
        if meta.file_type().is_symlink() {
            found.0.push(path);
        } else if meta.is_dir() {
            links_and_writable(&path, found);
        } else if meta.permissions().mode() & 0o222 != 0 {
            found.1.push(path);
        }
    }
}

/// What a restored R environment must be: a complete library of real
/// files with both launch scripts, read-only.
fn assert_environment(env: &Path, packages: &[&str]) {
    for package in packages {
        assert!(
            env.join("library")
                .join(package)
                .join("DESCRIPTION")
                .is_file(),
            "{package} is not in {}",
            env.display()
        );
    }
    for script in [openseat_content::RUN_SHINY_R, openseat_content::RUN_PLUMBER] {
        let path = env.join("openseat").join(script.file_name);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), script.text);
    }
    let mut found = (Vec::new(), Vec::new());
    links_and_writable(env, &mut found);
    assert!(
        found.0.is_empty(),
        "links in the environment: {:?}",
        found.0
    );
    assert!(found.1.is_empty(), "writable files: {:?}", found.1);
}

#[test]
fn a_machine_without_r_fails_the_r_tests_unless_the_skip_is_said_aloud() {
    let r = || R {
        version: "4.3.3".into(),
        path: "/usr/bin/R".into(),
    };
    // With R the tests run, whatever the variable says.
    assert!(r_tests_can_run(Ok(r()), None).unwrap().is_some());
    assert!(r_tests_can_run(Ok(r()), Some("1")).unwrap().is_some());
    let none = || Err("no R".to_owned());
    assert!(r_tests_can_run(none(), Some("1")).unwrap().is_none());
    for skip in [None, Some("0"), Some("")] {
        let why = r_tests_can_run(none(), skip).err().unwrap();
        assert!(why.contains("no R"), "{why}");
        assert!(why.contains("OPENSEAT_SKIP_R_TESTS=1"), "{why}");
    }
}

#[test]
fn a_shiny_for_r_project_is_detected_deployed_and_served_with_its_websocket() {
    let Some(r) = r_or_skip() else { return };
    let hub = hub_with_r(&r);
    let hub_jar = hub.browser_sign_in("admin", ADMIN_PASSWORD);

    // --- init detects the type; the first deployment builds and serves ---
    let dir = init(&hub, &r, "shiny-r", SHINY);
    let started = Instant::now();
    let deployed = first_deploy(&hub, &dir);
    eprintln!(
        "shiny-r: the first deployment took {:.1}s",
        started.elapsed().as_secs_f64()
    );
    let url = format!("http://{}/", hub.space_host(SHINY));
    assert!(deployed.all().contains(&url), "{}", deployed.all());
    assert!(
        deployed.all().contains("building environment"),
        "{}",
        deployed.all()
    );

    // --- the page, then a computed value over the WebSocket ---
    let (page, jar) = hub.open_space(SHINY, "/", &hub_jar);
    assert_eq!(page.status, 200, "{}", page.text());
    assert!(page.text().contains("shiny"), "{}", page.text());
    assert!(jar.has("openseat_route"), "{:?}", page.headers);
    let cookie = jar.header();
    let script = hub.space(SHINY, "GET", "/shared/shiny.min.js", &[("Cookie", &cookie)]);
    assert_eq!(script.status, 200);
    // The bundle carries a `.Rprofile`. It did not run when R started.
    assert_eq!(
        common::computed_by_shiny(&hub, SHINY, &jar, 6),
        "computed:42 profile:not run"
    );
    assert_eq!(
        common::computed_by_shiny(&hub, SHINY, &jar, 3),
        "computed:21 profile:not run"
    );
    // A WebSocket from another site's page is refused.
    let foreign = hub.space(
        SHINY,
        "GET",
        "/websocket/",
        &[
            ("Cookie", &cookie),
            ("Origin", "https://evil.example.com"),
            ("Connection", "Upgrade"),
            ("Upgrade", "websocket"),
            ("Sec-WebSocket-Version", "13"),
            ("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ=="),
        ],
    );
    assert_eq!(foreign.status, 403, "{}", foreign.text());

    // --- the environment is complete, real files, read-only ---
    let built = environments(&hub);
    assert_eq!(built.len(), 1, "{built:?}");
    assert_environment(&built[0], &["shiny", "httpuv", "later", "Rcpp"]);

    // --- a second deployment reuses the environment ---
    let app = std::fs::read_to_string(dir.join("app.R")).unwrap();
    std::fs::write(dir.join("app.R"), app.replace("* 7", "* 8")).unwrap();
    let second = hub.cli("admin", Some(&dir), &["deploy"], None).ok();
    assert!(
        second
            .all()
            .contains("the environment exists already; nothing is built"),
        "{}",
        second.all()
    );
    assert!(
        !second.all().contains("building environment"),
        "{}",
        second.all()
    );
    assert!(second.all().contains("version 2"), "{}", second.all());
    assert_eq!(environments(&hub), built);
    let (page, jar) = hub.open_space(SHINY, "/", &hub_jar);
    assert_eq!(page.status, 200, "{}", page.text());
    assert_eq!(
        common::computed_by_shiny(&hub, SHINY, &jar, 6),
        "computed:48 profile:not run"
    );
}

#[test]
fn a_plumber_project_is_detected_deployed_and_answers_with_json() {
    let Some(r) = r_or_skip() else { return };
    let hub = hub_with_r(&r);
    let bearer = format!("Bearer {}", hub.token("admin"));
    let get = |path: &str| hub.space(PLUMBER, "GET", path, &[("Authorization", &bearer)]);

    let dir = init(&hub, &r, "plumber", PLUMBER);
    let started = Instant::now();
    let deployed = first_deploy(&hub, &dir);
    eprintln!(
        "plumber: the first deployment took {:.1}s",
        started.elapsed().as_secs_f64()
    );
    assert!(
        deployed.all().contains("building environment"),
        "{}",
        deployed.all()
    );

    let root = get("/");
    assert_eq!(root.status, 200, "{}", root.text());
    assert_eq!(
        root.json(),
        serde_json::json!({"fixture": "plumber", "answer": 42, "profile": "not run"})
    );
    let sum = get("/sum?a=2&b=40");
    assert_eq!(sum.json(), serde_json::json!({"sum": 42}), "{}", sum.text());
    // The router's own answer for a path it does not have.
    assert_eq!(get("/nothing-here").status, 404);

    let built = environments(&hub);
    assert_eq!(built.len(), 1, "{built:?}");
    assert_environment(&built[0], &["plumber", "httpuv", "jsonlite"]);

    // --- a second deployment reuses the environment ---
    let api = std::fs::read_to_string(dir.join("plumber.R")).unwrap();
    std::fs::write(dir.join("plumber.R"), api.replace("6 * 7", "6 * 9")).unwrap();
    let second = hub.cli("admin", Some(&dir), &["deploy"], None).ok();
    assert!(
        second
            .all()
            .contains("the environment exists already; nothing is built"),
        "{}",
        second.all()
    );
    assert!(second.all().contains("version 2"), "{}", second.all());
    assert_eq!(environments(&hub), built);
    assert_eq!(get("/").json()["answer"], 54);
}

/// `content.mode = "host"`: both R types under `/s/<space>/` of the one
/// content host, where the application is asked without the prefix.
#[test]
fn the_r_types_are_served_under_a_prefix_on_the_one_content_host() {
    let Some(r) = r_or_skip() else { return };
    let hub = hub_with_r_in(
        &r,
        Hub::with_content("mode = \"host\"\nhost = \"content.test\"\n"),
    );
    let host = format!("content.test:{}", hub.port);
    let hub_jar = hub.browser_sign_in("admin", ADMIN_PASSWORD);

    // --- Shiny for R: the page, its script, and the WebSocket ---
    let dir = init(&hub, &r, "shiny-r", SHINY);
    let deployed = first_deploy(&hub, &dir);
    let base = format!("/s/{SHINY}");
    let url = format!("http://{host}{base}/");
    assert!(deployed.all().contains(&url), "{}", deployed.all());
    let mut jar = common::Jar::default();
    let page = hub.open_at(&host, &format!("{base}/"), &hub_jar, &mut jar);
    assert_eq!(page.status, 200, "{}", page.text());
    assert!(page.text().contains("shiny"), "{}", page.text());
    // Nothing in the page names a path from the root of the host.
    assert!(!page.text().contains("=\"/shared"), "{}", page.text());
    let cookie = jar.header();
    let script = common::http(
        hub.port,
        "GET",
        &host,
        &format!("{base}/shared/shiny.min.js"),
        &[("Cookie", &cookie)],
        None,
    );
    assert_eq!(script.status, 200);
    assert_eq!(
        common::computed_by_shiny_at(&hub, &host, &base, &jar, 6),
        "computed:42 profile:not run"
    );

    // --- Plumber: answers under its prefix ---
    let bearer = format!("Bearer {}", hub.token("admin"));
    let dir = init(&hub, &r, "plumber", PLUMBER);
    first_deploy(&hub, &dir);
    let get = |path: &str| {
        common::http(
            hub.port,
            "GET",
            &host,
            &format!("/s/{PLUMBER}{path}"),
            &[("Authorization", &bearer)],
            None,
        )
    };
    let root = get("/");
    assert_eq!(root.status, 200, "{}", root.text());
    assert_eq!(root.json()["fixture"], "plumber");
    let sum = get("/sum?a=2&b=40");
    assert_eq!(sum.json(), serde_json::json!({"sum": 42}), "{}", sum.text());
    assert_eq!(get("/nothing-here").status, 404);
    // Without its closing stroke the address redirects to the one with it.
    let bare = common::http(
        hub.port,
        "GET",
        &host,
        &format!("/s/{PLUMBER}"),
        &[("Authorization", &bearer)],
        None,
    );
    assert!(
        matches!(bare.status, 301 | 302 | 307 | 308),
        "{}",
        bare.status
    );
}

#[test]
fn an_r_deployment_without_a_repository_fails_and_names_the_setting() {
    let Some(r) = r_or_skip() else { return };
    let mut hub = Hub::new();
    configure_r(&hub, &r);
    // The operator's check says it before any publisher meets it.
    let check = hub.operator(&["check"]);
    assert_ne!(check.code, 0, "{}", check.all());
    assert!(
        check.stdout.contains("`repositories.r` is not set"),
        "{}",
        check.all()
    );
    let otp = hub.operator(&["init-admin"]).ok().stdout.trim().to_owned();
    hub.start();
    hub.login("admin", "admin", &otp, Some(ADMIN_PASSWORD), true)
        .ok();

    let dir = init(&hub, &r, "plumber", PLUMBER);
    let refused = hub.cli("admin", Some(&dir), &["deploy"], None);
    assert_ne!(refused.code, 0, "{}", refused.all());
    assert!(
        refused.all().contains("`repositories.r` is not set"),
        "{}",
        refused.all()
    );
    assert!(
        refused.all().contains("restore.repository_denied"),
        "{}",
        refused.all()
    );
    assert!(environments(&hub).is_empty());
}
