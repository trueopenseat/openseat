//! Schedules for real: the Hub inside this process behind its real
//! listener, with the `process` backend and a clock the test sets to just
//! before a firing, and the real `openseat` CLI. These are the lines of
//! G-1 that need the API, the CLI and a run; the rules of firing (a Hub
//! stopped across firings, a clock set forward and back, clock changes,
//! two schedulers on one database) are tested with a moved clock in
//! `openseat-deploy/tests/scheduler.rs`.
//!
//! The script needs bash.
//!
//! Part of the neutral suite: with `OPENSEAT_TEST_BACKEND=systemd` it runs
//! on the systemd backend (`scripts/host-tests.sh neutral`).

mod common;

use common::{Reply, cli_command, http};
use openseat_hub::state::App;
use openseat_hub::{listener, startup};
use openseat_store::model::ScheduleRow;
use openseat_store::repo::{ScheduleRepo, SpaceRepo};
use openseat_types::api::Timestamp;
use openseat_types::api::auth::{PasswordChangeRequired, TokenRequest};
use openseat_types::config::HubConfig;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const PASSWORD: &str = "a password of the test";
const SPACE: &str = "sales-report";

fn real_ms() -> i64 {
    i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap()
}

fn ms(text: &str) -> i64 {
    text.parse::<Timestamp>().unwrap().as_millis()
}

/// The host's clock moved by what the test sets. Time passes as on the
/// host; only the wall time is moved.
struct MovedClock {
    origin: Instant,
    offset: AtomicI64,
}

impl MovedClock {
    fn new() -> Self {
        Self {
            origin: Instant::now(),
            offset: AtomicI64::new(0),
        }
    }

    /// Sets the wall time to `at` from now on.
    fn set(&self, at: i64) {
        self.offset.store(at - real_ms(), Ordering::SeqCst);
    }

    fn wall(&self) -> i64 {
        real_ms() + self.offset.load(Ordering::SeqCst)
    }
}

impl openseat_dispatch::Clock for MovedClock {
    fn now(&self) -> u64 {
        u64::try_from(self.origin.elapsed().as_millis()).unwrap()
    }

    fn wall_ms(&self) -> i64 {
        self.wall()
    }

    fn sleep(&self, duration: Duration) -> openseat_dispatch::clock::Sleep {
        Box::pin(tokio::time::sleep(duration))
    }
}

struct World {
    runtime: tokio::runtime::Runtime,
    dir: tempfile::TempDir,
    port: u16,
    app: Arc<App>,
    clock: Arc<MovedClock>,
    stop: tokio::sync::watch::Sender<bool>,
    token: String,
}

async fn token_for(app: &App, user: &str, otp: &str) -> String {
    let client: IpAddr = [127, 0, 0, 1].into();
    let mut request = TokenRequest {
        username: user.to_owned(),
        password: otp.to_owned(),
        label: "test".to_owned(),
        admin: true,
        provider: None,
    };
    let refused = app
        .auth
        .exchange_password(&request, client)
        .await
        .unwrap_err();
    let change: PasswordChangeRequired = serde_json::from_value(refused.detail.unwrap()).unwrap();
    app.auth
        .change_password_with_token(&change.change_token, PASSWORD, Some(client))
        .await
        .unwrap();
    request.password = PASSWORD.to_owned();
    app.auth
        .exchange_password(&request, client)
        .await
        .unwrap()
        .token
}

impl World {
    fn start() -> World {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let dir = tempfile::Builder::new()
            .prefix("oss")
            .tempdir_in("/tmp")
            .unwrap();
        let held = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        held.set_nonblocking(true).unwrap();
        let port = held.local_addr().unwrap().port();
        let text = match common::test_backend() {
            common::TestBackend::Process => format!(
                "[server]\nhub_host = \"localhost\"\nlisten = \"127.0.0.1:{port}\"\n\
                 data_dir = \"{0}/data\"\nkeys_dir = \"{0}/keys\"\n\
                 [content]\nmode = \"subdomain\"\ndomain = \"apps.test\"\n\
                 [[interpreters.python]]\nversion = \"3.13\"\npath = \"/usr/bin/python3\"\n\
                 [[backends]]\nname = \"testing\"\nkind = \"process\"\ndefault = true\n",
                dir.path().display()
            ),
            common::TestBackend::Systemd => {
                common::fresh_systemd_config(port, "mode = \"subdomain\"\ndomain = \"apps.test\"\n")
            }
            common::TestBackend::Podman => {
                common::fresh_podman_config(port, "mode = \"subdomain\"\ndomain = \"apps.test\"\n")
            }
        };
        // On Postgres when `OPENSEAT_TEST_POSTGRES` names a server (5.1-C2).
        // Its `database.password_file` is a credential file, which a Hub on
        // the `process` backend refuses unless the safeguards are lifted
        // (C50): lifted there, as `common` does for every Hub of the tests.
        let database = openseat_store::testing_postgres::database_table_for(dir.path());
        let lifted =
            if database.is_empty() || common::test_backend() != common::TestBackend::Process {
                ""
            } else {
                "\n[safeguards]\nallow_unprotected = true\n"
            };
        let text = format!("{text}{lifted}{database}");
        let config = HubConfig::parse(&text).unwrap_or_else(|e| panic!("{e}\n{text}"));
        listener::install_crypto_provider();
        let clock = Arc::new(MovedClock::new());
        let (app, token) = runtime.block_on(async {
            let app = startup::build_with_clocks(
                config,
                None,
                Arc::new(openseat_auth::SystemClock),
                openseat_hub::eval_child::Checker::new(env!("CARGO_BIN_EXE_openseat-hub")),
                clock.clone(),
            )
            .await
            .unwrap();
            startup::recover(&app).await.unwrap();
            let otp = app.auth.init_admin("admin", None).await.unwrap().password;
            let token = token_for(&app, "admin", &otp).await;
            (app, token)
        });
        let (stop, stopping) = tokio::sync::watch::channel(false);
        let server = startup::server(&app);
        runtime.spawn(async move {
            let tcp = tokio::net::TcpListener::from_std(held).unwrap();
            listener::serve(server, tcp, None, stopping, Duration::from_secs(1)).await;
        });
        for _ in 0..200 {
            if std::net::TcpStream::connect(("127.0.0.1", port)).is_ok() {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        World {
            runtime,
            dir,
            port,
            app,
            clock,
            stop,
            token,
        }
    }

    fn api(&self, method: &str, path: &str, json: Option<&str>) -> Reply {
        self.api_with(method, path, json, &[])
    }

    fn api_with(
        &self,
        method: &str,
        path: &str,
        json: Option<&str>,
        more: &[(&str, &str)],
    ) -> Reply {
        let bearer = format!("Bearer {}", self.token);
        let mut headers = vec![("Authorization", bearer.as_str())];
        headers.extend_from_slice(more);
        if json.is_some() {
            headers.push(("Content-Type", "application/json"));
        }
        http(
            self.port,
            method,
            "localhost",
            path,
            &headers,
            json.map(str::as_bytes),
        )
    }

    /// The stored row of the space's schedule: its mark and its pause.
    fn schedule_row(&self, space: &str) -> Option<ScheduleRow> {
        self.runtime.block_on(async {
            let space = self.app.store.space_by_name(space).await.unwrap().unwrap();
            self.app.store.schedule(space.id).await.unwrap()
        })
    }

    /// The row of the space's schedule once the scheduler has worked out
    /// its next firing (`next_at`), as it does at its first look after
    /// each change of the row, paused or not. Until then a look can write
    /// `next_at` into the row at any moment. Waits up to 30 seconds:
    /// the scheduler looks every five.
    fn settled_schedule_row(&self, space: &str) -> ScheduleRow {
        let until = Instant::now() + Duration::from_secs(30);
        loop {
            let row = self.schedule_row(space).unwrap();
            if row.next_at.is_some() {
                return row;
            }
            assert!(
                Instant::now() < until,
                "the scheduler did not work out the next firing in 30 s: {row:?}"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// `PATCH /spaces/{space}` with the revision just read.
    fn patch_space(&self, space: &str, body: &str) -> Reply {
        let path = format!("/api/v1/spaces/{space}");
        let read = self.api("GET", &path, None);
        assert_eq!(read.status, 200, "{}", read.text());
        let revision = read.json()["revision"].to_string();
        self.api_with(
            "PATCH",
            &path,
            Some(body),
            &[("If-Match", revision.as_str())],
        )
    }

    /// The real CLI with the administrator's token, in `dir`.
    fn cli(&self, dir: &Path, args: &[&str]) -> common::Ran {
        let config = self.dir.path().join("cli");
        std::fs::create_dir_all(&config).unwrap();
        let mut command = cli_command(&config, args);
        command
            .current_dir(dir)
            .env("OPENSEAT_SERVER", format!("http://localhost:{}", self.port))
            .env("OPENSEAT_TOKEN", &self.token);
        common::run(command, None)
    }

    /// A project of one bash script with this `[job]` table.
    fn project(&self, name: &str, job: &str) -> PathBuf {
        let dir = self.dir.path().join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("openseat.toml"),
            format!(
                "schema_version = 1\n\n[space]\nname = \"{name}\"\ntype = \"script-bash\"\n\n[job]\n{job}"
            ),
        )
        .unwrap();
        std::fs::write(dir.join("main.sh"), "#!/bin/bash\necho hello\n").unwrap();
        dir
    }
}

/// On the systemd and podman backends the tests share one data
/// directory, and units and containers outlive the Hub: this test's spaces
/// go.
impl Drop for World {
    fn drop(&mut self) {
        if common::test_backend() != common::TestBackend::Process {
            common::delete_spaces_at(self.port, "localhost", &self.token);
        }
        // The Hub stops as the service does, and its database is closed
        // before the test returns. A pool merely dropped closes its
        // connections on threads of their own, later: the last one to
        // close removes the database's `-wal` and `-shm` files by name,
        // which on the systemd backend may by then be those of the next
        // test's Hub in the same directory.
        let _ = self.stop.send(true);
        self.app.deployer.release_runs();
        self.app.dispatcher.shutdown();
        let app = self.app.clone();
        self.runtime.block_on(async move {
            app.events.flush().await;
            if tokio::time::timeout(Duration::from_secs(60), app.store.close())
                .await
                .is_err()
            {
                eprintln!("NOTE: the database of this test's Hub did not close in a minute");
            }
        });
    }
}

fn code(reply: &Reply) -> String {
    reply.json()["code"]
        .as_str()
        .unwrap_or_else(|| panic!("no code in {}", reply.text()))
        .to_owned()
}

fn schedule_body(fields: &str, zone: Option<&str>) -> String {
    let mut body = serde_json::json!({ "schedule": fields });
    if let Some(zone) = zone {
        body["timezone"] = zone.into();
    }
    body.to_string()
}

#[test]
fn a_schedule_set_through_the_api_shows_its_firings_and_starts_a_run() {
    let w = World::start();
    let path = format!("/api/v1/spaces/{SPACE}/schedule");
    let dir = w.project(SPACE, "");
    let ran = w.cli(&dir, &["deploy"]);
    assert_eq!(ran.code, 0, "{}", ran.all());

    // A space without a schedule.
    for (method, at) in [
        ("GET", path.clone()),
        ("DELETE", path.clone()),
        ("POST", format!("{path}/pause")),
    ] {
        let reply = w.api(method, &at, None);
        assert_eq!(reply.status, 404, "{method} {at}: {}", reply.text());
        assert_eq!(code(&reply), "schedule.not_set");
    }

    // Refusals.
    for (fields, zone, status, expected) in [
        ("0 7 * * 1-5 2026", None, 400, "schedule.invalid"),
        ("60 7 * * *", None, 400, "schedule.invalid"),
        (
            "0 7 * * *",
            Some("Europe/Atlantis"),
            400,
            "schedule.invalid",
        ),
        ("* * * * *", None, 400, "schedule.too_frequent"),
    ] {
        let reply = w.api("PUT", &path, Some(&schedule_body(fields, zone)));
        assert_eq!(reply.status, status, "{fields}: {}", reply.text());
        assert_eq!(code(&reply), expected, "{fields}");
    }
    let reply = w.api("PUT", &path, Some(&schedule_body("*/7 * * * *", None)));
    assert_eq!(reply.status, 200, "{}", reply.text());

    // A service.
    let reply = w.api(
        "POST",
        "/api/v1/spaces",
        Some(r#"{"name": "api-service", "type": "fastapi"}"#),
    );
    assert_eq!(reply.status, 201, "{}", reply.text());
    let reply = w.api(
        "PUT",
        "/api/v1/spaces/api-service/schedule",
        Some(&schedule_body("0 7 * * *", None)),
    );
    assert_eq!(reply.status, 409, "{}", reply.text());
    assert_eq!(code(&reply), "schedule.not_job");

    // Monday 7 December 2026, ten seconds before 07:00 in Warsaw.
    let firing = ms("2026-12-07T06:00:00Z");
    w.clock.set(firing - 10_000);
    let reply = w.api(
        "PUT",
        &path,
        Some(&schedule_body("0 7 * * 1-5", Some("Europe/Warsaw"))),
    );
    assert_eq!(reply.status, 200, "{}", reply.text());
    let shown = reply.json();
    let next: Vec<String> = shown["next"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_owned())
        .collect();
    assert_eq!(
        next,
        [
            "2026-12-07T07:00:00+01:00",
            "2026-12-08T07:00:00+01:00",
            "2026-12-09T07:00:00+01:00",
            "2026-12-10T07:00:00+01:00",
            "2026-12-11T07:00:00+01:00",
        ]
    );
    assert_eq!(shown["state"], "active");
    assert_eq!(shown["timezone"], "Europe/Warsaw");

    // The CLI prints the same five times, and where the schedule lasts.
    let ran = w.cli(&dir, &["schedule"]);
    assert_eq!(ran.code, 0, "{}", ran.all());
    for at in &next {
        assert!(ran.stdout.contains(at.as_str()), "{at}:\n{}", ran.all());
    }
    let ran = w.cli(
        &dir,
        &["schedule", "0 7 * * 1-5", "--timezone", "Europe/Warsaw"],
    );
    assert_eq!(ran.code, 0, "{}", ran.all());
    assert!(ran.stdout.contains("project file"), "{}", ran.all());

    // A run with the trigger `schedule` within 10 seconds of the firing.
    let runs = format!("/api/v1/spaces/{SPACE}/runs");
    let found = loop {
        let reply = w.api("GET", &runs, None);
        assert_eq!(reply.status, 200, "{}", reply.text());
        let page = reply.json();
        let scheduled = page["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|run| run["trigger"] == "schedule")
            .cloned();
        if let Some(run) = scheduled {
            break (run, w.clock.wall());
        }
        assert!(
            w.clock.wall() < firing + 10_000,
            "no scheduled run 10 seconds after the firing: {page}"
        );
        std::thread::sleep(Duration::from_millis(200));
    };
    let (run, seen_at) = found;
    assert!(seen_at <= firing + 10_000);
    assert_eq!(ms(run["scheduled_for"].as_str().unwrap()), firing);
    assert!(run["requested_by"].is_null());

    // The CLI shows the firing of the run and the last firing.
    let id = run["id"].as_str().unwrap();
    let ran = w.cli(&dir, &["runs", "show", id]);
    assert_eq!(ran.code, 0, "{}", ran.all());
    assert!(ran.stdout.contains("schedule"), "{}", ran.all());
    let shown = w.api("GET", &path, None).json();
    assert_eq!(shown["last"]["run_id"], id);
    assert_eq!(shown["last"]["scheduled_for"], "2026-12-07T07:00:00+01:00");
}

#[test]
fn a_deployment_with_a_schedule_that_breaks_a_rule_fails() {
    let w = World::start();
    let dir = w.project("too-often", "schedule = \"* * * * *\"\n");
    let ran = w.cli(&dir, &["deploy"]);
    assert_ne!(ran.code, 0, "{}", ran.all());
    assert!(ran.all().contains("schedule.too_frequent"), "{}", ran.all());
    let dir = w.project(
        "unknown-zone",
        "schedule = \"0 7 * * *\"\ntimezone = \"Mars/Olympus\"\n",
    );
    let ran = w.cli(&dir, &["deploy"]);
    assert_ne!(ran.code, 0, "{}", ran.all());
    assert!(ran.all().contains("schedule.invalid"), "{}", ran.all());
    let dir = w.project("every-seventh", "schedule = \"*/7 * * * *\"\n");
    let ran = w.cli(&dir, &["deploy"]);
    assert_eq!(ran.code, 0, "{}", ran.all());
}

#[test]
fn a_settings_patch_keeps_the_schedule_its_mark_and_its_pause() {
    let w = World::start();
    let path = format!("/api/v1/spaces/{SPACE}/schedule");
    let dir = w.project(SPACE, "");
    let ran = w.cli(&dir, &["deploy"]);
    assert_eq!(ran.code, 0, "{}", ran.all());
    w.clock.set(ms("2026-12-07T05:00:00Z"));
    let reply = w.api(
        "PUT",
        &path,
        Some(&schedule_body("0 7 * * 1-5", Some("Europe/Warsaw"))),
    );
    assert_eq!(reply.status, 200, "{}", reply.text());
    let reply = w.api("POST", &format!("{path}/pause"), None);
    assert_eq!(reply.status, 200, "{}", reply.text());
    let before = w.schedule_row(SPACE).unwrap();
    assert!(before.paused);

    w.clock.set(ms("2026-12-07T05:30:00Z"));
    let reply = w.patch_space(SPACE, r#"{"settings": {"job": {"retries": 2}}}"#);
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert_eq!(reply.json()["settings"]["job"]["retries"], 2);

    let shown = w.api("GET", &path, None);
    assert_eq!(shown.status, 200, "{}", shown.text());
    let shown = shown.json();
    assert_eq!(shown["schedule"], "0 7 * * 1-5");
    assert_eq!(shown["timezone"], "Europe/Warsaw");
    assert_eq!(shown["state"], "paused");
    // The row compared whole below is the one the scheduler has settled:
    // its first look after the schedule was set, at a moment of its own,
    // writes `next_at`, the first firing after the mark, which a paused
    // schedule keeps too.
    let after = w.settled_schedule_row(SPACE);
    assert_eq!(after.mark, before.mark);
    assert_eq!(after.key, before.key);
    assert_eq!(after.revision, before.revision);
    assert!(after.paused);
    assert_eq!(after.next_at, Some(ms("2026-12-07T06:00:00Z")));

    // The schedule is not set or removed through the settings: there it
    // would skip the checks of `PUT .../schedule` and its event.
    for body in [
        r#"{"settings": {"job": {"schedule": "* * * * *"}}}"#,
        r#"{"settings": {"job": {"schedule": "0 0 30 2 *"}}}"#,
        r#"{"settings": {"job": {"timezone": "UTC"}}}"#,
        r#"{"settings": {"job": {"missed": "run_once"}}}"#,
        r#"{"unset": ["job.schedule"]}"#,
        r#"{"unset": ["job.timezone"]}"#,
        r#"{"unset": ["job.missed"]}"#,
    ] {
        let reply = w.patch_space(SPACE, body);
        assert_eq!(reply.status, 400, "{body}: {}", reply.text());
        assert_eq!(code(&reply), "settings.invalid", "{body}");
        assert!(
            reply.text().contains("/schedule"),
            "{body}: {}",
            reply.text()
        );
    }
    assert_eq!(w.schedule_row(SPACE).unwrap(), after);
    let shown = w.api("GET", &path, None).json();
    assert_eq!(shown["schedule"], "0 7 * * 1-5");

    // Pausing and resuming show in `openseat events` with who did it.
    let reply = w.api("POST", &format!("{path}/resume"), None);
    assert_eq!(reply.status, 200, "{}", reply.text());
    let ran = w.cli(&dir, &["events"]);
    assert_eq!(ran.code, 0, "{}", ran.all());
    for kind in ["schedule.paused", "schedule.resumed"] {
        let line = ran
            .stdout
            .lines()
            .find(|line| line.contains(kind))
            .unwrap_or_else(|| panic!("no {kind}:\n{}", ran.all()));
        assert!(line.contains("admin"), "{line}");
    }
}
