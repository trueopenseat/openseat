//! CUJ-C3 through a running Hub (piece 4.3-L, C141(5)): the operator
//! patches an image. A real Hub on the `podman` backend deploys two spaces
//! on an image; the operator moves the image's reference to a new id and
//! restarts the Hub; the spaces' instances go on, a new instance of an old
//! version starts on the old id, `podman image prune` removes nothing a
//! version needs, `openseat admin rebuild --image` moves both spaces to
//! the new id, `openseat admin images` then shows no space on the old id,
//! and once nothing refers to the old id any more its keep tag is gone and
//! a prune removes it. At each step the store's own list of the ids it
//! needs (`images_needed`) is compared with what `admin images` says.
//!
//! Host test, for a host with the `podman` kind's set-up. The test runs
//! as the Hub's user; Podman's commands are the operator's, run as the
//! runtime user by `tests/research/podman-43f.sh` (section CUJ, the hosted
//! `podman` job), which builds the two images beforehand and takes turns
//! with the test through gate files. Its environment:
//!
//! *   `OPENSEAT_HOST_CONFIG`: the configuration, with a `podman` backend
//!     and one image named `cuj` whose reference resolves to the first id;
//! *   `OPENSEAT_CUJ_GATES`: the directory of the gate files;
//! *   `OPENSEAT_CUJ_OLD_ID`, `OPENSEAT_CUJ_NEW_ID`: the two images' ids.
//!
//! Without them the test FAILS, unless `OPENSEAT_SKIP_HOST_TESTS=1` asks
//! for the skip by name.
//!
//! The gates: the test opens `t-deployed`, `t-idle`, `t-restarted` and
//! `t-unneeded`; the script opens `s-moved`, `s-pruned`, `s-seen` and
//! `s-done`. Each is written whole under another name and renamed. A
//! wait for a gate is bounded by ten minutes.
//!
//! Each check prints one line, `F43-CHECK|<check>|<what was seen>` when it
//! passed and `F43-FAILED|<check>|<what was seen>` when not. A check that
//! fails does not stop the others where they can still run; the test opens
//! every gate it reaches, and fails at the end.

mod common;

use common::{ADMIN_PASSWORD, Hub, project};
use openseat_store::repo::ImageRepo;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const SKIP_VARIABLE: &str = "OPENSEAT_SKIP_HOST_TESTS";
/// The `podman` kind's socket, as its set-up makes it.
const PODMAN_SOCKET: &str = "/run/openseat-podman/podman.sock";
/// The configured image's name.
const IMAGE: &str = "cuj";
const SPACES: [&str; 2] = ["cuj-first", "cuj-second"];
/// The longest a wait for the Hub takes. A bound, not an expectation.
const LONG: Duration = Duration::from_secs(300);
/// The longest a wait for the script's gate takes.
const GATE_WAIT: Duration = Duration::from_secs(600);
/// How long an instance with no request stays: so that every container on
/// the old id is gone before the prune.
const IDLE: &str = "45s";

/// Why this machine cannot run the test, or `None` when it can.
fn missing() -> Option<String> {
    if !Path::new(PODMAN_SOCKET).exists() {
        return Some(format!(
            "the runtime user's Podman is not listening on {PODMAN_SOCKET}"
        ));
    }
    for variable in [
        "OPENSEAT_HOST_CONFIG",
        "OPENSEAT_CUJ_GATES",
        "OPENSEAT_CUJ_OLD_ID",
        "OPENSEAT_CUJ_NEW_ID",
    ] {
        if std::env::var_os(variable).is_none() {
            return Some(format!("{variable} is not set"));
        }
    }
    None
}

/// Decides between running, skipping and failing. Returns whether to run.
fn can_run(missing: Option<String>, skip: Option<&str>) -> Result<bool, String> {
    match (missing, skip) {
        (None, _) => Ok(true),
        (Some(why), Some("1")) => {
            eprintln!("SKIPPED: the end-to-end test of CUJ-C3 did not run: {why}");
            Ok(false)
        }
        (Some(why), _) => Err(format!(
            "the end-to-end test of CUJ-C3 cannot run here: {why}. Run it on a host with the \
             `podman` kind's set-up (`tests/research/podman-43f.sh CUJ`, the hosted `podman` \
             job). Set {SKIP_VARIABLE}=1 only where a skipped test is acceptable and visible"
        )),
    }
}

/// The checks of the run: each says what it saw on its own line.
#[derive(Default)]
struct Checks {
    failed: Vec<String>,
}

impl Checks {
    /// Runs one check: `Ok` with what it saw, or `Err` with why not.
    fn check(&mut self, name: &str, check: impl FnOnce() -> Result<String, String>) -> bool {
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(check));
        let result = match caught {
            Ok(result) => result,
            Err(panic) => Err(format!(
                "it panicked: {}",
                panic
                    .downcast_ref::<String>()
                    .cloned()
                    .or_else(|| panic.downcast_ref::<&str>().map(|s| (*s).to_owned()))
                    .unwrap_or_default()
            )),
        };
        match result {
            Ok(seen) => {
                println!("F43-CHECK|{name}|{}", one_line(&seen));
                true
            }
            Err(why) => {
                println!("F43-FAILED|{name}|{}", one_line(&why));
                self.failed.push(name.to_owned());
                false
            }
        }
    }
}

/// Text on one line, for a check's line: line ends shown as ` / `.
fn one_line(text: &str) -> String {
    text.trim()
        .replace('\r', "")
        .replace('\n', " / ")
        .chars()
        .take(4000)
        .collect()
}

/// The gate files shared with the script.
struct Gates(PathBuf);

impl Gates {
    /// Opens the gate `name` with `text`: written whole, then renamed.
    fn open(&self, name: &str, text: &str) {
        let temporary = self.0.join(format!("{name}.tmp"));
        let written = std::fs::write(&temporary, text)
            .and_then(|()| std::fs::rename(&temporary, self.0.join(name)));
        if let Err(e) = written {
            println!("the gate {name} could not be opened: {e}");
        }
    }

    /// Waits for the script's gate `name`; its text, or why not.
    fn wait(&self, name: &str) -> Result<String, String> {
        let path = self.0.join(name);
        let deadline = Instant::now() + GATE_WAIT;
        while Instant::now() < deadline {
            if let Ok(text) = std::fs::read_to_string(&path) {
                return Ok(text);
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        Err(format!(
            "the script did not open the gate {name} within {} s",
            GATE_WAIT.as_secs()
        ))
    }
}

/// The Hub of the test, from the configuration `OPENSEAT_HOST_CONFIG`
/// names, on this test's port, with unused environments removed at the
/// first clean-up (`retention.env_unused`), so that the end of CUJ-C3 is
/// reached in the test's time. Started, with the administrator signed in.
fn serving_hub() -> Result<Hub, String> {
    let path = PathBuf::from(std::env::var_os("OPENSEAT_HOST_CONFIG").unwrap());
    let text = std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut config: toml::Table = text
        .parse()
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let named = config
        .get("images")
        .and_then(toml::Value::as_array)
        .is_some_and(|images| {
            images
                .iter()
                .any(|i| i.get("name").and_then(|n| n.as_str()) == Some(IMAGE))
        });
    if !named {
        return Err(format!("{} has no image named `{IMAGE}`", path.display()));
    }
    let mut retention = toml::Table::new();
    retention.insert("env_unused".into(), toml::Value::String("1s".into()));
    config.insert("retention".into(), toml::Value::Table(retention));
    common::accept_podman_version(&mut config);
    let mut hub = Hub::with_config(|_, port| {
        if let Some(server) = config.get_mut("server").and_then(toml::Value::as_table_mut) {
            server.insert(
                "listen".into(),
                toml::Value::String(format!("127.0.0.1:{port}")),
            );
        }
        toml::to_string(&config).unwrap()
    });
    let made = hub.operator(&["init-admin"]);
    if made.code != 0 {
        return Err(format!("`init-admin` failed: {}", made.all()));
    }
    let otp = made.stdout.trim().to_owned();
    start(&mut hub)?;
    let signed = hub.login("admin", "admin", &otp, Some(ADMIN_PASSWORD), true);
    if signed.code != 0 {
        return Err(format!(
            "the administrator cannot sign in: {}",
            signed.all()
        ));
    }
    Ok(hub)
}

/// Starts the Hub; a start that fails is an `Err` with the Hub's log.
fn start(hub: &mut Hub) -> Result<(), String> {
    let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| hub.start()));
    caught.map_err(|panic| {
        panic
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| panic.downcast_ref::<&str>().map(|s| (*s).to_owned()))
            .unwrap_or_else(|| "the Hub did not start".to_owned())
    })
}

/// A JSON answer of the API as the administrator; an error names the
/// status and the body.
fn api(hub: &Hub, method: &str, path: &str) -> Result<serde_json::Value, String> {
    let reply = hub.api(method, path, Some(&hub.token("admin")), None);
    if reply.status != 200 {
        return Err(format!(
            "{method} {path} answered {}: {}",
            reply.status,
            reply.text()
        ));
    }
    Ok(reply.json())
}

/// The space's answer on `/`, asked until it is 200 or the time is up.
fn ask(hub: &Hub, space: &str) -> Result<serde_json::Value, String> {
    let bearer = format!("Bearer {}", hub.token("admin"));
    let deadline = Instant::now() + LONG;
    loop {
        let reply = hub.space(space, "GET", "/", &[("Authorization", &bearer)]);
        if reply.status == 200 {
            return Ok(reply.json());
        }
        if Instant::now() > deadline {
            return Err(format!(
                "{space} answered {}: {}",
                reply.status,
                reply.text()
            ));
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// The ids of the space's instances that are not ended.
fn instances(hub: &Hub, space: &str) -> Result<Vec<String>, String> {
    let list = api(hub, "GET", &format!("/api/v1/spaces/{space}/instances"))?;
    Ok(list["items"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter(|i| !matches!(i["state"].as_str(), Some("exited" | "crashed" | "lost")))
                .filter_map(|i| i["id"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default())
}

/// The space's versions, newest first.
fn versions(hub: &Hub, space: &str) -> Result<Vec<serde_json::Value>, String> {
    let list = api(hub, "GET", &format!("/api/v1/spaces/{space}/versions"))?;
    Ok(list["items"].as_array().cloned().unwrap_or_default())
}

/// The image id of the space's active version.
fn active_image(hub: &Hub, space: &str) -> Result<String, String> {
    let all = versions(hub, space)?;
    let active = all
        .iter()
        .find(|v| v["active"] == true)
        .ok_or_else(|| format!("{space} has no active version: {all:?}"))?;
    active["image"]["id"]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| format!("the active version of {space} names no image id: {active}"))
}

/// Whether two ids name one image: Podman's ids, with or without the
/// `sha256:` before them, and a short id as the start of a long one.
fn same_id(a: &str, b: &str) -> bool {
    let a = a.strip_prefix("sha256:").unwrap_or(a);
    let b = b.strip_prefix("sha256:").unwrap_or(b);
    !a.is_empty() && !b.is_empty() && (a.starts_with(b) || b.starts_with(a))
}

/// `admin images`, the entry of the image `cuj`.
fn listed(hub: &Hub) -> Result<serde_json::Value, String> {
    let all = api(hub, "GET", "/api/v1/admin/images")?;
    all.as_array()
        .and_then(|list| list.iter().find(|i| i["name"] == IMAGE).cloned())
        .ok_or_else(|| format!("`admin images` lists no image `{IMAGE}`: {all}"))
}

/// The older id `id` of the listed image, if it is listed.
fn older<'a>(entry: &'a serde_json::Value, id: &str) -> Option<&'a serde_json::Value> {
    entry["older"]
        .as_array()?
        .iter()
        .find(|o| o["id"].as_str().is_some_and(|o| same_id(o, id)))
}

/// What the current id of the listed image says: it is `id`, usable, and
/// examined where the answer says whether it was.
fn current_is(entry: &serde_json::Value, id: &str) -> Result<(), String> {
    let current = &entry["current"];
    if !current["id"].as_str().is_some_and(|c| same_id(c, id)) {
        return Err(format!("the current id is not {id}: {entry}"));
    }
    if current["state"] != "usable" || current["examined"] == false {
        return Err(format!(
            "the current id is not usable and examined: {entry}"
        ));
    }
    Ok(())
}

/// The ids the Hub's store says the kind must keep. The store is the
/// Hub's alone while it runs (its SQLite file is held), so the Hub is
/// stopped for the read and started again; its instances outlive it.
fn needed(hub: &mut Hub) -> Result<Vec<String>, String> {
    hub.stop();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    let path = hub.config_path();
    let read = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        runtime.block_on(async move {
            let store = common::store_of(&path).await;
            let ids = store.images_needed().await.map_err(|e| e.to_string());
            store.close().await;
            ids
        })
    }));
    start(hub)?;
    read.map_err(|_| "the Hub's store could not be read while the Hub was stopped".to_owned())?
}

/// Whether the store's list holds `id`.
fn needs(ids: &[String], id: &str) -> bool {
    ids.iter().any(|n| same_id(n, id))
}

/// A project of the FastAPI fixture for `space`, idle after [`IDLE`],
/// keeping `kept` versions when given.
fn write_project(hub: &Hub, space: &str, kept: Option<u32>) -> PathBuf {
    let dir = hub.dir.path().join("projects").join(space);
    if !dir.exists() {
        project(hub, "fastapi", space);
    }
    let retention = kept.map_or(String::new(), |n| {
        format!("\n[retention]\nversions_kept = {n}\n")
    });
    std::fs::write(
        dir.join("openseat.toml"),
        format!(
            "schema_version = 1\n\n[space]\nname = \"{space}\"\ntype = \"fastapi\"\n\n\
             [backend]\nimage = \"{IMAGE}\"\n\n[capacity]\nidle_timeout = \"{IDLE}\"\n{retention}"
        ),
    )
    .unwrap();
    dir
}

/// A deployment with the CLI; an error says what it said and the Hub's
/// log's end.
fn deploy(hub: &Hub, dir: &Path) -> Result<(), String> {
    let deployed = hub.cli("admin", Some(dir), &["deploy"], None);
    if deployed.code != 0 {
        return Err(format!(
            "the deployment failed: {} / the Hub's log ends: {}",
            deployed.all(),
            log_tail(hub, 40)
        ));
    }
    Ok(())
}

/// The last lines of the Hub's log.
fn log_tail(hub: &Hub, lines: usize) -> String {
    let log = hub.log();
    let all: Vec<&str> = log.lines().collect();
    all[all.len().saturating_sub(lines)..].join("\n")
}

/// Waits until `done` answers `Some`, within `limit`; the answer, or what
/// the last look saw.
fn wait<T>(
    limit: Duration,
    mut done: impl FnMut() -> Result<Option<T>, String>,
) -> Result<T, String> {
    let deadline = Instant::now() + limit;
    let mut last = String::from("nothing was seen yet");
    while Instant::now() < deadline {
        match done() {
            Ok(Some(value)) => return Ok(value),
            Ok(None) => {}
            Err(why) => last = why,
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    Err(format!(
        "not within {} s; the last look: {last}",
        limit.as_secs()
    ))
}

#[test]
fn the_operator_patches_an_image_through_a_running_hub() {
    let skip = std::env::var(SKIP_VARIABLE).ok();
    match can_run(missing(), skip.as_deref()) {
        Ok(true) => {}
        Ok(false) => return,
        Err(why) => panic!("{why}"),
    }
    let old = std::env::var("OPENSEAT_CUJ_OLD_ID").unwrap();
    let new = std::env::var("OPENSEAT_CUJ_NEW_ID").unwrap();
    let gates = Gates(PathBuf::from(
        std::env::var_os("OPENSEAT_CUJ_GATES").unwrap(),
    ));
    let mut checks = Checks::default();

    // CUJ-HUB-START: before anything is deployed, `admin images` names the
    // first id as the image's current one.
    let mut hub = None;
    checks.check("CUJ-HUB-START", || {
        let h = serving_hub()?;
        let entry = listed(&h);
        hub = Some(h);
        let entry = entry?;
        current_is(&entry, &old)?;
        Ok(format!("the Hub serves; `admin images`: {entry}"))
    });
    let Some(mut hub) = hub else {
        // The script waits for the gates; they open with nothing behind.
        for gate in ["t-deployed", "t-idle", "t-restarted", "t-unneeded"] {
            gates.open(gate, "");
        }
        panic!("the checks {:?} failed", checks.failed);
    };

    // CUJ-HUB-DEPLOY: two spaces on the first id.
    let mut dirs = Vec::new();
    for space in SPACES {
        dirs.push(write_project(&hub, space, None));
    }
    checks.check("CUJ-HUB-DEPLOY", || {
        let mut seen = Vec::new();
        for (space, dir) in SPACES.iter().zip(&dirs) {
            deploy(&hub, dir)?;
            let image = active_image(&hub, space)?;
            if !same_id(&image, &old) {
                return Err(format!("{space} was deployed on {image}, not on {old}"));
            }
            let answer = ask(&hub, space)?;
            seen.push(format!("{space} on {image} answers {answer}"));
        }
        Ok(seen.join("; "))
    });
    // CUJ-HUB-NEEDED-OLD: the store needs the first id.
    checks.check("CUJ-HUB-NEEDED-OLD", || {
        let ids = needed(&mut hub)?;
        if !needs(&ids, &old) {
            return Err(format!("the store's ids needed lack {old}: {ids:?}"));
        }
        Ok(format!("the store's ids needed: {ids:?}"))
    });
    // The script sees the keep tag on the first id (it was added when the
    // image was chosen, C141(1)) and moves the reference to the new id.
    gates.open("t-deployed", &old);

    // CUJ-HUB-CONTINUE: the reference moved; the Hub is restarted; the
    // instance of the first space goes on, the same one, and answers.
    let moved = gates.wait("s-moved");
    checks.check("CUJ-HUB-CONTINUE", || {
        moved.clone()?;
        let before = ask(&hub, SPACES[0])?;
        let running = instances(&hub, SPACES[0])?;
        hub.stop();
        start(&mut hub)?;
        let after = ask(&hub, SPACES[0])?;
        let still = instances(&hub, SPACES[0])?;
        if before["instance"] != after["instance"] || running != still {
            return Err(format!(
                "the instance changed at the restart: {before} {running:?}, then {after} {still:?}"
            ));
        }
        Ok(format!(
            "the instance {} served before and after the Hub's restart",
            after["instance"]
        ))
    });
    // CUJ-HUB-LIST-MOVED: the new id is the current one, usable; the
    // first is older, with both spaces on it.
    checks.check("CUJ-HUB-LIST-MOVED", || {
        let entry = wait(LONG, || {
            let entry = listed(&hub)?;
            Ok(current_is(&entry, &new).is_ok().then_some(entry))
        })?;
        let older =
            older(&entry, &old).ok_or_else(|| format!("{old} is not listed as older: {entry}"))?;
        if older["spaces"] != 2 {
            return Err(format!("{old} should have both spaces on it: {entry}"));
        }
        let ids = needed(&mut hub)?;
        if !needs(&ids, &old) {
            return Err(format!("the store's ids needed lack {old}: {ids:?}"));
        }
        Ok(format!(
            "`admin images`: {entry}; the store's ids needed: {ids:?}"
        ))
    });

    // CUJ-HUB-IDLE: no request; both spaces' instances stop, so that no
    // container holds the first id when the script prunes.
    let idle = checks.check("CUJ-HUB-IDLE", || {
        wait(LONG, || {
            let mut left = Vec::new();
            for space in SPACES {
                left.extend(instances(&hub, space)?);
            }
            Ok(left.is_empty().then_some(()))
        })?;
        Ok(format!(
            "no instance of {SPACES:?} is left after {IDLE} without a request"
        ))
    });
    gates.open("t-idle", if idle { "idle" } else { "not idle" });

    // CUJ-HUB-OLD-START: after the prune, a new instance of the first
    // space's version starts on the first id.
    let pruned = gates.wait("s-pruned");
    let mut first_instance = serde_json::Value::Null;
    checks.check("CUJ-HUB-OLD-START", || {
        pruned.clone()?;
        let answer = ask(&hub, SPACES[0])?;
        let image = active_image(&hub, SPACES[0])?;
        if !same_id(&image, &old) {
            return Err(format!("the active version is on {image}, not on {old}"));
        }
        first_instance = answer["instance"].clone();
        Ok(format!(
            "a new instance {} of the version on {old} answers: {answer}",
            answer["instance"]
        ))
    });
    gates.open("t-restarted", &first_instance.to_string());
    let seen = gates.wait("s-seen");

    // CUJ-HUB-REBUILD: `admin rebuild --image` moves both spaces to the
    // new id, one after another.
    checks.check("CUJ-HUB-REBUILD", || {
        seen.clone()?;
        let rebuilt = hub.cli("admin", None, &["admin", "rebuild", "--image", IMAGE], None);
        let said = rebuilt.all();
        if rebuilt.code != 0 || !said.contains("2 succeeded, 0 failed") {
            return Err(format!(
                "the rebuild did not move both spaces (status {}): {said} / the Hub's log ends: {}",
                rebuilt.code,
                log_tail(&hub, 40)
            ));
        }
        let mut on = Vec::new();
        for space in SPACES {
            let image = active_image(&hub, space)?;
            if !same_id(&image, &new) {
                return Err(format!(
                    "{space} is on {image} after the rebuild, not on {new}"
                ));
            }
            ask(&hub, space)?;
            on.push(format!("{space} on {image}"));
        }
        Ok(format!("{}; the CLI said: {said}", on.join(", ")))
    });
    // CUJ-HUB-LIST-REBUILT: step 4 of CUJ-C3: no space on the first id;
    // its retained versions keep it listed and needed (C141(4)).
    checks.check("CUJ-HUB-LIST-REBUILT", || {
        let entry = listed(&hub)?;
        current_is(&entry, &new)?;
        if entry["current"]["spaces"] != 2 {
            return Err(format!("both spaces should be on {new}: {entry}"));
        }
        let older = older(&entry, &old).ok_or_else(|| {
            format!("{old} is not listed while retained versions refer to it: {entry}")
        })?;
        if older["spaces"] != 0 || older["versions"].as_u64().unwrap_or(0) == 0 {
            return Err(format!(
                "{old} should show no space and its retained versions: {entry}"
            ));
        }
        let ids = needed(&mut hub)?;
        if !needs(&ids, &old) || !needs(&ids, &new) {
            return Err(format!(
                "the store's ids needed should hold both ids: {ids:?}; `admin images`: {entry}"
            ));
        }
        Ok(format!(
            "`admin images`: {entry}; the store's ids needed: {ids:?}"
        ))
    });

    // CUJ-HUB-UNNEEDED: each space keeps one version from now on; with no
    // version and no environment left on the first id, the clean-up at the
    // Hub's start removes the environment and the keep tag, and
    // `admin images` and the store agree that nothing needs it.
    checks.check("CUJ-HUB-UNNEEDED", || {
        for (space, dir) in SPACES.iter().zip(&dirs) {
            write_project(&hub, space, Some(1));
            deploy(&hub, dir)?;
            let all = versions(&hub, space)?;
            if all.len() != 1 {
                return Err(format!(
                    "{space} keeps {} versions, not one: {all:?}",
                    all.len()
                ));
            }
        }
        hub.stop();
        start(&mut hub)?;
        let entry = wait(LONG, || {
            let entry = listed(&hub)?;
            Ok(older(&entry, &old).is_none().then_some(entry))
        })
        .map_err(|why| format!("{why} / the Hub's log ends: {}", log_tail(&hub, 40)))?;
        let ids = needed(&mut hub)?;
        if needs(&ids, &old) {
            return Err(format!(
                "`admin images` no longer lists {old}, but the store's ids needed hold it: \
                 {ids:?}; `admin images`: {entry}"
            ));
        }
        Ok(format!(
            "`admin images`: {entry}; the store's ids needed: {ids:?}"
        ))
    });
    gates.open("t-unneeded", &old);

    // CUJ-HUB-AFTER: the operator removed the first image; the spaces
    // serve on the new one.
    let done = gates.wait("s-done");
    checks.check("CUJ-HUB-AFTER", || {
        done.clone()?;
        let mut seen = Vec::new();
        for space in SPACES {
            let answer = ask(&hub, space)?;
            seen.push(format!("{space}: {answer}"));
        }
        Ok(format!(
            "after the first image was removed: {}",
            seen.join("; ")
        ))
    });

    for space in SPACES {
        let deleted = hub.cli("admin", None, &["delete", "--space", space, "--yes"], None);
        if deleted.code != 0 {
            println!("the space {space} could not be deleted: {}", deleted.all());
        }
    }
    if !checks.failed.is_empty() {
        let status = hub.cli("admin", None, &["admin", "status"], None);
        println!("--- `openseat admin status` ---\n{}", status.all());
        println!(
            "--- the Hub's log, its last 200 lines ---\n{}",
            log_tail(&hub, 200)
        );
        panic!("the checks {:?} failed", checks.failed);
    }
}

#[test]
fn without_the_host_the_test_fails_unless_the_skip_is_asked_for_by_name() {
    assert!(can_run(None, None).unwrap());
    let why = can_run(Some("no runtime".into()), None).unwrap_err();
    assert!(why.contains(SKIP_VARIABLE) && why.contains("CUJ"), "{why}");
    assert!(can_run(Some("no runtime".into()), Some("0")).is_err());
    assert!(!can_run(Some("no runtime".into()), Some("1")).unwrap());
}

#[test]
fn ids_are_compared_with_or_without_their_prefix() {
    let long = "a".repeat(64);
    assert!(same_id(&format!("sha256:{long}"), &long));
    assert!(same_id(&long, &long[..12]));
    assert!(!same_id(&long, &"b".repeat(64)));
    assert!(!same_id("", &long));
}
