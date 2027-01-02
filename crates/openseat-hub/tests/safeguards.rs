//! The warnings and safeguards of a backend whose content could read what
//! the Hub's user reads (stage 4, C21, C25, C38, C43, C50, C67), in
//! process: on the `process` backend, on a fake of the `test` kind whose
//! protections change while the Hub runs, and on a `systemd` backend whose
//! probe has not run.

#[path = "common/standin.rs"]
mod standin;
#[path = "common/types_dir.rs"]
#[allow(dead_code)]
mod types_dir;

include!("common/safeguards_hub.rs");

// ------------------------------------------------------------ on process

/// [4.1-D] On `process` without `allow_unprotected`: creating an
/// integration, starting a connection and each kind of token request are
/// refused with `409` `safeguards.backend_unprotected`; making a space
/// public is refused. Setting a secret and changing several are refused,
/// the message saying why and that a testing installation cannot hold
/// them; nothing is stored. The Hub then restarts (C67).
#[test]
fn on_process_nothing_that_holds_a_credential_is_stored_or_released() {
    let dir = temp();
    let si = standin::StandIn::start(dir.path());
    phase(async {
        let f = start(dir.path(), &On::Process, false, &si.hub_config())
            .await
            .unwrap();
        assert!(f.app.safeguards_apply());
        let space = f.space("s1").await;
        // Secrets: one, and several.
        let one = f
            .api(
                "PUT",
                "/api/v1/spaces/s1/secrets/API_KEY",
                Some(serde_json::json!({ "value": "a value" })),
            )
            .await;
        one.refused("testing", "setting a secret");
        assert!(
            one.body
                .contains("cannot hold secrets, integrations or connections"),
            "{}",
            one.body
        );
        assert!(
            one.body.contains("deleting them is allowed"),
            "{}",
            one.body
        );
        f.api(
            "PUT",
            "/api/v1/spaces/s1/secrets",
            Some(serde_json::json!({ "set": { "A": "1", "B": "2" }, "unset": [] })),
        )
        .await
        .refused("testing", "changing several secrets");
        // Removing only is not storing: it is not refused by the safeguards.
        let removing = f
            .api(
                "PUT",
                "/api/v1/spaces/s1/secrets",
                Some(serde_json::json!({ "set": {}, "unset": ["A"] })),
            )
            .await;
        assert_ne!(
            removing.error.as_deref(),
            Some(REFUSED),
            "{}",
            removing.body
        );
        // Integrations.
        f.api(
            "POST",
            "/api/v1/integrations",
            Some(o2_body(&si, "o2", "user")),
        )
        .await
        .refused("testing", "creating an integration");
        // A connection: the page answers with the refusal.
        let session = f.session().await;
        let connecting = f
            .send(
                "POST",
                "/auth/integrations/o2/connect",
                Some(&session),
                None,
            )
            .await;
        assert_eq!(
            connecting.status,
            StatusCode::CONFLICT,
            "{}",
            connecting.body
        );
        assert!(
            connecting
                .body
                .contains("content on backend `testing` runs as the Hub&#39;s user")
                || connecting
                    .body
                    .contains("content on backend `testing` runs as the Hub's user"),
            "{}",
            connecting.body
        );
        // Tokens: whatever the request, before anything else is looked at.
        let socket = f.socket(&space, None, AttachedAs::Owner).await;
        for body in ["", r#"{"identity":"x"}"#, r#"{"return":"/"}"#] {
            let (status, answer) = on_socket(&socket, "/v1/integrations/o2/token", body).await;
            assert_eq!(status, 409, "{answer}");
            assert_eq!(code_of(&answer), REFUSED, "{answer}");
        }
        // A public space.
        let revision = f.app.store.space(space.id).await.unwrap().unwrap().revision;
        let public = f
            .send_with(
                "PUT",
                "/api/v1/spaces/s1/access",
                None,
                Some(serde_json::json!({ "visibility": "public", "rules": [] })),
                &[("if-match", revision.to_string())],
            )
            .await;
        assert_eq!(
            public.error.as_deref(),
            Some("isolation.protection_missing"),
            "{}",
            public.body
        );
        // Nothing was stored.
        assert!(f.app.store.list_all_secrets().await.unwrap().is_empty());
        assert!(f.app.store.list_integrations().await.unwrap().is_empty());
        assert!(f.app.store.list_connections().await.unwrap().is_empty());
        f.stop().await;
    });
    // The Hub starts again: nothing it would refuse was stored.
    phase(async {
        let again = start(dir.path(), &On::Process, false, &si.hub_config())
            .await
            .unwrap();
        again.stop().await;
    });
}

/// [4.1-D] With `allow_unprotected = true`, a secret and an integration
/// are stored, a connection is started and a token is released; with it
/// removed, the start is refused, and the message names a restored or
/// copied database and data stored while `allow_unprotected` was on, and
/// both ways out.
#[test]
fn with_allow_unprotected_they_are_stored_and_without_it_the_start_is_refused() {
    let dir = temp();
    let si = standin::StandIn::start(dir.path());
    phase(async {
        let f = start(dir.path(), &On::Process, true, &si.hub_config())
            .await
            .unwrap();
        assert!(!f.app.safeguards_apply());
        assert_eq!(f.app.unprotected_backends(), vec!["testing".to_owned()]);
        let space = f.space("s1").await;
        let set = f
            .api(
                "PUT",
                "/api/v1/spaces/s1/secrets/API_KEY",
                Some(serde_json::json!({ "value": "a value" })),
            )
            .await;
        assert!(set.status.is_success(), "{}", set.body);
        f.secrets_become(1).await;
        let made = f
            .api(
                "POST",
                "/api/v1/integrations",
                Some(o2_body(&si, "o2", "user")),
            )
            .await;
        assert!(made.status.is_success(), "{}", made.body);
        let session = f.session().await;
        let connecting = f
            .send(
                "POST",
                "/auth/integrations/o2/connect",
                Some(&session),
                None,
            )
            .await;
        assert_eq!(
            connecting.status,
            StatusCode::SEE_OTHER,
            "{}",
            connecting.body
        );
        let o2 = integration(&f, "o2").await;
        connect(&f, &si, &o2).await;
        let socket = f.socket(&space, Some(&o2), AttachedAs::Owner).await;
        let (status, answer) = on_socket(&socket, "/v1/integrations/o2/token", "").await;
        assert_eq!(status, 200, "{answer}");
        f.stop().await;
    });
    // At each start with it, the event, `admin status` and `check` say
    // what the Hub holds and that it must be replaced: counts and space
    // names, never a value.
    let config = phase(async {
        let f = start(dir.path(), &On::Process, true, &si.hub_config())
            .await
            .unwrap();
        let written = f.events("backend.unprotected").await;
        let held = &written.last().unwrap().detail["held"];
        assert_eq!(held["spaces"], serde_json::json!(["s1"]), "{held}");
        assert_eq!(held["integrations"], 1, "{held}");
        assert_eq!(held["connections"], 1, "{held}");
        let status = f.api("GET", "/api/v1/admin/status", None).await.json();
        let line = status["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|w| w.as_str())
            .find(|w| w.starts_with("backend unprotected:"))
            .unwrap_or_else(|| panic!("{status}"))
            .to_owned();
        for part in [
            "the secrets of 1 space (1 of them on `testing`",
            "`s1`",
            "1 integration and 1 user's connection",
            "treated as readable by any content on `testing` and replaced",
        ] {
            assert!(line.contains(part), "{part}: {line}");
        }
        assert!(!line.contains("API_KEY"), "{line}");
        let config = f.app.config.clone();
        f.stop().await;
        (config, line)
    });
    let (report, _) = phase(openseat_hub::check::report(&config.0));
    let sentence = config.1.trim_start_matches("backend unprotected: ");
    assert!(report.contains(sentence), "{sentence}\n{report}");
    // Without it, the Hub does not start over what it holds.
    let refused = phase(start(dir.path(), &On::Process, false, &si.hub_config()))
        .err()
        .expect("the start is refused");
    for part in [
        "backend `testing`",
        "1 integration",
        "1 user's connection",
        "1 space secret",
        "a restored or copied database",
        "stored while `[safeguards] allow_unprotected` was on",
        "Delete them",
        "start from an empty data directory",
        "The secrets are in the spaces `s1`",
        "`openseat secrets unset NAME --space SPACE --force`",
        "`openseat admin integrations delete NAME --yes`",
    ] {
        assert!(refused.contains(part), "{part}: {refused}");
    }
}

/// [4.1-D] On `process` without `allow_unprotected`, the start is refused,
/// naming the cause, over a copied database that holds an integration,
/// one that holds a connection, one that holds a secret, and with each of
/// `email.password_file`, a `client_secret_file` and a TLS key configured.
/// A SAML provider has no key in the configuration to name.
#[test]
fn on_process_the_start_is_refused_over_what_came_from_elsewhere() {
    // A database from elsewhere: made by a Hub that was allowed to store,
    // copied into a new data directory.
    for (what, cause) in [
        ("integration", "the database holds 1 integration"),
        ("connection", "1 user's connection"),
        ("secret", "the database holds 1 space secret"),
    ] {
        let source = temp();
        let si = standin::StandIn::start(source.path());
        phase(async {
            let f = start(source.path(), &On::Process, true, &si.hub_config())
                .await
                .unwrap();
            f.space("s1").await;
            match what {
                "secret" => {
                    let set = f
                        .api(
                            "PUT",
                            "/api/v1/spaces/s1/secrets/API_KEY",
                            Some(serde_json::json!({ "value": "a value" })),
                        )
                        .await;
                    assert!(set.status.is_success(), "{}", set.body);
                    f.secrets_become(1).await;
                }
                _ => {
                    let made = f
                        .api(
                            "POST",
                            "/api/v1/integrations",
                            Some(o2_body(&si, "o2", "user")),
                        )
                        .await;
                    assert!(made.status.is_success(), "{}", made.body);
                    // A connection needs its integration: that copy holds
                    // both, and the refusal names each.
                    if what == "connection" {
                        let o2 = integration(&f, "o2").await;
                        connect(&f, &si, &o2).await;
                    }
                }
            }
            f.stop().await;
        });
        let copy = temp();
        copy_dir(&source.path().join("data"), &copy.path().join("data"));
        copy_dir(&source.path().join("keys"), &copy.path().join("keys"));
        let refused = phase(start(copy.path(), &On::Process, false, &si.hub_config()))
            .err()
            .unwrap_or_else(|| panic!("{what}: the start is refused"));
        assert!(refused.contains(cause), "{what}: {refused}");
        assert!(
            refused.contains("a restored or copied database"),
            "{what}: {refused}"
        );
    }
    // A credential file in the configuration.
    phase(async {
        let dir = temp();
        let file = dir.path().join("credential");
        std::fs::write(&file, "x").unwrap();
        let file = file.display();
        for (key, more) in [
            (
                "email.password_file",
                format!(
                    "[email]\nhost = \"localhost\"\nfrom = \"hub@example.test\"\n\
                 username = \"hub\"\npassword_file = \"{file}\"\n"
                ),
            ),
            (
                "auth.providers.client_secret_file",
                format!(
                    "[[auth.providers]]\nid = \"corp\"\nname = \"Corp\"\ntype = \"oidc\"\n\
                 issuer = \"https://idp.example.test\"\nclient_id = \"c\"\n\
                 client_secret_file = \"{file}\"\n"
                ),
            ),
        ] {
            let text = config_text(dir.path(), &On::Process, false, &more);
            let config = HubConfig::parse(&text).unwrap_or_else(|e| panic!("{e}\n{text}"));
            let refused = build(config, &On::Process)
                .await
                .err()
                .unwrap_or_else(|| panic!("{key}: the start is refused"));
            assert!(refused.contains(&format!("`{key}`")), "{key}: {refused}");
            assert!(refused.contains("credential files"), "{key}: {refused}");
        }
        for key in ["server.tls_key", "content.tls_key"] {
            let text = config_text(dir.path(), &On::Process, false, "");
            let mut config = HubConfig::parse(&text).unwrap();
            let path = PathBuf::from(file.to_string());
            match key {
                "server.tls_key" => config.server.tls_key = Some(path),
                _ => config.content.tls_key = Some(path),
            }
            let refused = build(config, &On::Process)
                .await
                .err()
                .unwrap_or_else(|| panic!("{key}: the start is refused"));
            assert!(refused.contains(&format!("`{key}`")), "{key}: {refused}");
        }
    });
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), &target).unwrap();
            let mode = std::fs::metadata(entry.path()).unwrap().permissions();
            std::fs::set_permissions(&target, mode).unwrap();
        }
    }
    let mode = std::fs::metadata(from).unwrap().permissions();
    std::fs::set_permissions(to, mode).unwrap();
}

/// [4.1-D] On the `process` backend, the testing line begins or is in:
/// `check`, `admin status` (`warnings` and the backend's entry), the
/// sign-in page and the consent page; the space's record lists all six
/// under `unprotected`. The gauge is 6, a `backend.unprotected` event is
/// written at each start, `protection_checks` holds a row for the backend
/// after the start, and `check` shows its time.
#[test]
fn on_process_the_testing_line_is_shown_and_the_lack_is_recorded() {
    let dir = temp();
    let (config, check) = phase(async {
        let f = start(dir.path(), &On::Process, false, "").await.unwrap();
        // The pages: the sign-in page, and the consent page of a Connect
        // client.
        let session = f.session().await;
        for (path, cookie) in [("/auth/signin", "x=y"), ("/auth/connect", session.as_str())] {
            let page = f.send("GET", path, Some(cookie), None).await;
            assert!(page.body.contains(TESTING), "{path}: {}", page.body);
            assert!(page.body.contains(NOTICE), "{path}: {}", page.body);
        }
        // The status.
        let status = f.api("GET", "/api/v1/admin/status", None).await.json();
        assert!(
            status["warnings"][0].as_str().unwrap().starts_with(TESTING),
            "{status}"
        );
        let entry = &status["backends"][0];
        assert_eq!(entry["name"], "testing", "{status}");
        assert_eq!(entry["unprotected"], true, "{status}");
        assert_eq!(entry["testing_only"], true, "{status}");
        assert!(
            entry["warning"].as_str().unwrap().starts_with(TESTING),
            "{status}"
        );
        // The space's record.
        f.space("s1").await;
        let space = f.api("GET", "/api/v1/spaces/s1", None).await.json();
        assert_eq!(
            space["unprotected"].as_array().map(Vec::len),
            Some(6),
            "{space}"
        );
        // The gauge, the event, the record.
        assert_eq!(f.gauge("testing"), Some(6));
        let events = f.events("backend.unprotected").await;
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0].detail["backend"], "testing");
        assert_eq!(events[0].detail["at_start"], true);
        let check = f.app.store.protections("testing").await.unwrap().unwrap();
        assert_eq!(check.kind, "process");
        let config = f.app.config.clone();
        f.stop().await;
        (config, check)
    });
    // `check` shows the time, and the testing line.
    let (report, _) = phase(openseat_hub::check::report(&config));
    assert!(report.contains(TESTING), "{report}");
    assert!(
        report.contains(&format!(
            "protections last established by the Hub at {}",
            openseat_types::api::Timestamp::from_millis(check.checked_at)
        )),
        "{report}"
    );
    assert!(
        report.contains("backend `testing`: UNPROTECTED"),
        "{report}"
    );
    // The event is written at each start.
    phase(async {
        let f = start(dir.path(), &On::Process, false, "").await.unwrap();
        assert_eq!(f.events("backend.unprotected").await.len(), 2);
        f.stop().await;
    });
}

// --------------------------------------------------------- the deployment

/// Plans every environment at once, so that the fake can deploy a
/// service with a lockfile and reuse its environment.
struct Planner;

impl Environments for Planner {
    fn refused_on_image(
        &self,
        _: &openseat_types::plan::EnvironmentPlan,
        _: &[openseat_types::plan::PlanStep],
    ) -> openseat_types::error::Result<()> {
        Ok(())
    }
    fn able_to_build(
        &self,
        _: &openseat_types::plan::EnvironmentPlan,
    ) -> openseat_exec::BoxFuture<'_, openseat_types::error::Result<()>> {
        Box::pin(async { Ok(()) })
    }
    fn plan(
        &self,
        _plan: &EnvironmentPlan,
        bundle_dir: &Path,
        space: SpaceId,
    ) -> openseat_types::error::Result<EnvironmentSpec> {
        let lockfile = bundle_dir.join("uv.lock");
        Ok(EnvironmentSpec {
            key: "a".repeat(64),
            kind: EnvKind::PythonUvLock,
            lockfile,
            interpreter: Interpreter {
                version: "3.13".to_owned(),
                path: "/usr/bin/python3".into(),
            },
            build_id: BuildId::new(),
            space_id: space,
            private_space_id: None,
            steps: Vec::new(),
            bundle: None,
            image: None,
            before_replacing: None,
            taking_up: None,
            rust: None,
            prebuilt: None,
            elixir: None,
        })
    }

    fn platform_changed(&self, _key: &str) -> Option<bool> {
        Some(false)
    }

    fn plan_with_steps(
        &self,
        plan: &EnvironmentPlan,
        bundle_dir: &Path,
        space: SpaceId,
        steps: &[openseat_types::plan::PlanStep],
        bundle: &str,
    ) -> openseat_types::error::Result<EnvironmentSpec> {
        openseat_exec::backend::plan_then_steps(self, plan, bundle_dir, space, steps, bundle)
    }

    fn plan_on_image(
        &self,
        _plan: &EnvironmentPlan,
        _bundle_dir: &Path,
        _space: SpaceId,
        _steps: &[openseat_types::plan::PlanStep],
        _bundle: &str,
        _image: &openseat_exec::ImageUse,
    ) -> openseat_types::error::Result<EnvironmentSpec> {
        Err(openseat_exec::backend::no_images())
    }

    // It builds nothing, so nothing is cut off or removed.
    fn remove(
        &self,
        _key: &str,
        still_unused: Option<openseat_exec::ReplaceCheck>,
    ) -> BoxFuture<'_, openseat_types::error::Result<()>> {
        Box::pin(async move {
            match still_unused {
                Some(check) => check.run().await,
                None => Ok(()),
            }
        })
    }

    fn heal(&self, _key: &str) -> BoxFuture<'_, openseat_types::error::Result<()>> {
        Box::pin(async { Ok(()) })
    }

    fn resolve(
        &self,
        _request: ResolveRequest,
        _log: LogSink,
    ) -> BoxFuture<'_, openseat_types::error::Result<Resolved>> {
        Box::pin(async { unreachable!("nothing is resolved here") })
    }

    fn discard_resolution(&self, _id: BuildId) -> BoxFuture<'_, openseat_types::error::Result<()>> {
        Box::pin(async { Ok(()) })
    }

    fn environment_missing(&self, _path: &Path) -> BoxFuture<'_, std::io::Result<bool>> {
        Box::pin(async { Ok(false) })
    }
}

fn archive(files: &[(&str, &str)]) -> Vec<u8> {
    let mut builder = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
    for (path, text) in files {
        let mut header = tar::Header::new_gnu();
        header.set_size(text.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder
            .append_data(&mut header, path, text.as_bytes())
            .unwrap();
    }
    builder.into_inner().unwrap().finish().unwrap()
}

const UV_LOCK: &str = "version = 1\nrequires-python = \">=3.11\"\n\n[[package]]\nname = \"fastapi\"\nversion = \"0.1.0\"\n\n[[package]]\nname = \"uvicorn\"\nversion = \"0.1.0\"\n";

/// [4.1-D] On a backend that declares what `process` declares, the log of
/// every deployment, one that reuses its environment included, begins
/// its plan phase with the testing line and then each protection lacked;
/// the deployment's `warnings` are the same lines.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_deployment_log_and_record_carry_the_testing_line() {
    let dir = temp();
    let fake = like_process();
    fake.set_environments(Arc::new(Planner));
    let on = On::Fake(fake, "");
    // `allow_unprotected`: what is tested here is the warning, not the
    // refusals.
    let f = start(dir.path(), &on, true, "").await.unwrap();
    let space = f.space_of("svc", "fastapi").await;
    let project = "schema_version = 1\n\n[space]\nname = \"svc\"\ntype = \"fastapi\"\n";
    let files = [
        ("openseat.toml", project),
        ("main.py", "app = None\n"),
        ("uv.lock", UV_LOCK),
    ];
    let mut logs = Vec::new();
    for _ in 0..2 {
        let bundle = f
            .app
            .deployer
            .bundles()
            .store_archive(space.id, &archive(&files), f.app.now())
            .await
            .unwrap()
            .bundle
            .id;
        let begun = f
            .app
            .deployer
            .create_deployment(space.id, bundle, f.admin, false)
            .await
            .unwrap();
        let ended = f.app.deployer.wait_deployment(begun.id).await.unwrap();
        let record = f
            .api("GET", &format!("/api/v1/deployments/{}", ended.id), None)
            .await
            .json();
        let warnings: Vec<String> = record["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|w| w.as_str().unwrap().to_owned())
            .collect();
        assert!(warnings[0].starts_with(TESTING), "{record}");
        assert_eq!(warnings.len(), 7, "{record}");
        assert!(
            warnings[1].starts_with("the backend `default` lacks `"),
            "{record}"
        );
        let log = f
            .api(
                "GET",
                &format!("/api/v1/deployments/{}/log", ended.id),
                None,
            )
            .await;
        logs.push(log.body);
    }
    for log in &logs {
        let first = log
            .lines()
            .position(|line| line.contains(TESTING))
            .unwrap_or_else(|| panic!("{log}"));
        let lacking = log
            .lines()
            .position(|line| line.contains("the backend `default` lacks `"))
            .unwrap_or_else(|| panic!("{log}"));
        assert!(first < lacking, "{log}");
    }
    assert!(
        logs[1].contains("reus") || logs[1].contains("already"),
        "the second deployment reuses its environment: {}",
        logs[1]
    );
    f.stop().await;
}

// ------------------------------------------------- a backend found later

/// [4.1-D] A probe that finds `distinct_identity` missing on a running Hub
/// withholds tokens from then on and writes `backend.unprotected`; the Hub
/// keeps running. Deleting a secret and an integration stays allowed;
/// setting a secret, replacing an integration's secret and completing a
/// connection are refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_backend_found_unprotected_later_withholds_and_the_hub_goes_on() {
    let dir = temp();
    let si = standin::StandIn::start(dir.path());
    let fake = pending();
    let on = On::Fake(fake.clone(), "require = [\"distinct_identity\"]\n");
    let f = start(dir.path(), &on, false, &si.hub_config())
        .await
        .unwrap();
    // Pending is not unprotected (C51): everything works.
    assert!(!f.app.safeguards_apply());
    assert!(f.events("backend.unprotected").await.is_empty());
    let space = f.space("s1").await;
    for name in ["KEEP", "GONE"] {
        let set = f
            .api(
                "PUT",
                &format!("/api/v1/spaces/s1/secrets/{name}"),
                Some(serde_json::json!({ "value": "a value" })),
            )
            .await;
        assert!(set.status.is_success(), "{}", set.body);
    }
    f.secrets_become(2).await;
    for (name, kind) in [("o2", "user"), ("svc", "service"), ("gone", "user")] {
        let made = f
            .api(
                "POST",
                "/api/v1/integrations",
                Some(o2_body(&si, name, kind)),
            )
            .await;
        assert!(made.status.is_success(), "{}", made.body);
    }
    let o2 = integration(&f, "o2").await;
    connect(&f, &si, &o2).await;
    let socket = f.socket(&space, Some(&o2), AttachedAs::Owner).await;
    let (status, answer) = on_socket(&socket, "/v1/integrations/o2/token", "").await;
    assert_eq!(status, 200, "{answer}");
    // A connection begun now, to be completed after the probe.
    let session = f.session().await;
    let begun = f
        .send(
            "POST",
            "/auth/integrations/o2/connect",
            Some(&session),
            None,
        )
        .await;
    assert_eq!(begun.status, StatusCode::SEE_OTHER, "{}", begun.body);
    let back = si.authorize(begun.location.as_deref().unwrap());
    let callback = back
        .find("/auth/integrations/")
        .map(|at| back[at..].to_owned())
        .unwrap();
    // The probe finds it missing.
    fake.set_protection(
        Protection::DistinctIdentity,
        Established::missing("all units run as one user"),
        Established::missing("all units run as one user"),
    );
    assert!(f.app.safeguards_apply());
    let (status, answer) = on_socket(&socket, "/v1/integrations/o2/token", "").await;
    assert_eq!(status, 409, "{answer}");
    assert_eq!(code_of(&answer), REFUSED, "{answer}");
    // A service's token and a viewer's, too.
    let service_space = f.space("s2").await;
    let svc = integration(&f, "svc").await;
    let service_socket = f
        .socket(&service_space, Some(&svc), AttachedAs::Service)
        .await;
    let (status, answer) = on_socket(&service_socket, "/v1/integrations/svc/token", "").await;
    assert_eq!(
        (status, code_of(&answer)),
        (409, REFUSED.to_owned()),
        "{answer}"
    );
    let viewer_space = f.space("s3").await;
    let viewer_socket = f.socket(&viewer_space, Some(&o2), AttachedAs::Viewer).await;
    let (status, answer) = on_socket(
        &viewer_socket,
        "/v1/integrations/o2/token",
        r#"{"identity":"x"}"#,
    )
    .await;
    assert_eq!(
        (status, code_of(&answer)),
        (409, REFUSED.to_owned()),
        "{answer}"
    );
    // Storing is refused; deleting is allowed.
    f.api(
        "PUT",
        "/api/v1/spaces/s1/secrets/KEEP",
        Some(serde_json::json!({ "value": "another" })),
    )
    .await
    .refused("default", "setting a secret");
    f.api(
        "PUT",
        "/api/v1/spaces/s1/secrets",
        Some(serde_json::json!({ "set": { "KEEP": "x" }, "unset": ["GONE"] })),
    )
    .await
    .refused("default", "changing several secrets");
    let deleted = f
        .api("DELETE", "/api/v1/spaces/s1/secrets/GONE", None)
        .await;
    assert!(deleted.status.is_success(), "{}", deleted.body);
    f.secrets_become(1).await;
    f.api(
        "PATCH",
        "/api/v1/integrations/o2",
        Some(serde_json::json!({ "client_secret": "another secret" })),
    )
    .await
    .refused("default", "replacing an integration's secret");
    let renamed = f
        .api(
            "PATCH",
            "/api/v1/integrations/o2",
            Some(serde_json::json!({ "display_name": "Renamed" })),
        )
        .await;
    assert!(renamed.status.is_success(), "{}", renamed.body);
    let removed = f.api("DELETE", "/api/v1/integrations/gone", None).await;
    assert!(removed.status.is_success(), "{}", removed.body);
    f.api(
        "POST",
        "/api/v1/integrations",
        Some(o2_body(&si, "new", "user")),
    )
    .await
    .refused("default", "creating an integration");
    // Completing the connection begun before is refused, and nothing new
    // is stored.
    let connections = f.app.store.list_connections().await.unwrap().len();
    let cookies = std::iter::once(session.clone())
        .chain(begun.cookies.iter().cloned())
        .collect::<Vec<_>>()
        .join("; ");
    let completed = f.send("GET", &callback, Some(&cookies), None).await;
    assert_eq!(completed.status, StatusCode::CONFLICT, "{}", completed.body);
    assert_eq!(
        f.app.store.list_connections().await.unwrap().len(),
        connections
    );
    // The secret kept its value: nothing was stored.
    f.secrets_become(1).await;
    // The probe the Hub runs again writes the event; the Hub goes on.
    let mut written = Vec::new();
    for _ in 0..600 {
        written = f.events("backend.unprotected").await;
        if !written.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(written.len(), 1, "{written:?}");
    assert_eq!(written[0].detail["at_start"], false);
    assert_eq!(written[0].detail["backend"], "default");
    // It says what the Hub holds that content there may have read: the
    // space with secrets by name, and how many integrations and
    // connections; never a value or a secret's name.
    let held = &written[0].detail["held"];
    assert_eq!(held["spaces_with_secrets"], 1, "{held}");
    assert_eq!(held["spaces"], serde_json::json!(["s1"]), "{held}");
    assert_eq!(held["connections"], 1, "{held}");
    assert!(
        (2..=3).contains(&held["integrations"].as_u64().unwrap()),
        "{held}"
    );
    assert!(!written[0].detail.to_string().contains("KEEP"), "{held}");
    assert!(!written[0].detail.to_string().contains("a value"), "{held}");
    let check = f.app.store.protections("default").await.unwrap().unwrap();
    assert!(
        check.result.contains("all units run as one user"),
        "{check:?}"
    );
    assert_eq!(f.gauge("default"), Some(1));
    let meta = f.api("GET", "/api/v1/meta", None).await;
    assert!(meta.status.is_success());
    f.stop().await;
}

// ------------------------------------------------ never counted protected

/// A space whose backend is not recorded is on the default backend; one
/// recorded on a backend the configuration does not name is never
/// counted as protected: it lacks all six, and on a Hub whose own
/// backends are protected nothing is stored or released for it unless
/// `allow_unprotected` is set; a backend whose protections are still
/// pending makes nothing unprotected (C51), and its entry in the status
/// says so.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_space_is_never_counted_protected_by_what_is_not_known() {
    // Not recorded: the default backend's lack is the space's.
    let dir = temp();
    let f = start(dir.path(), &On::Process, true, "").await.unwrap();
    let space = f.space("s1").await;
    assert_eq!(space.backend, None);
    assert_eq!(f.app.unprotected(&space).len(), 6);
    f.stop().await;
    // Recorded on a backend that is not configured, on a Hub whose one
    // backend is protected.
    let dir = temp();
    let f = start(dir.path(), &On::Fake(FakeBackend::new(), ""), false, "")
        .await
        .unwrap();
    assert!(!f.app.safeguards_apply());
    let kept = f.space("kept").await;
    assert!(f.app.unprotected(&kept).is_empty());
    let space = f.space("s1").await;
    f.app
        .store
        .record_space_backend(space.id, "gone")
        .await
        .unwrap();
    let space = f.app.store.space(space.id).await.unwrap().unwrap();
    assert_eq!(space.backend.as_deref(), Some("gone"));
    assert_eq!(f.app.unprotected(&space).len(), 6);
    let set = f
        .api(
            "PUT",
            "/api/v1/spaces/s1/secrets/API_KEY",
            Some(serde_json::json!({ "value": "a value" })),
        )
        .await;
    assert_eq!(set.error.as_deref(), Some(REFUSED), "{}", set.body);
    assert!(set.body.contains("`gone`"), "{}", set.body);
    let socket = f.socket(&space, None, AttachedAs::Owner).await;
    let (status, answer) = on_socket(&socket, "/v1/integrations/o2/token", "").await;
    assert_eq!(
        (status, code_of(&answer)),
        (409, REFUSED.to_owned()),
        "{answer}"
    );
    // The owner's approval and `admin backends` say the same of it.
    let approved = f.app.store.space_hub(space.id).await.unwrap().approved;
    let view = openseat_hub::api::attachments::approval_out(&f.app, &approved, &space)
        .await
        .unwrap();
    assert!(view.backend_unprotected);
    f.app
        .store
        .sync_backends(&[("gone".to_owned(), "test".to_owned())], now())
        .await
        .unwrap();
    let backends = f.api("GET", "/api/v1/admin/backends", None).await.json();
    let gone = backends
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["name"] == "gone")
        .unwrap_or_else(|| panic!("{backends}"));
    assert_eq!(gone["state"], "missing", "{backends}");
    assert_eq!(gone["unprotected"], true, "{backends}");
    let default = backends
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["name"] == "default")
        .unwrap();
    assert_eq!(default["unprotected"], false, "{backends}");
    // The space on the configured backend is not refused.
    let set = f
        .api(
            "PUT",
            "/api/v1/spaces/kept/secrets/API_KEY",
            Some(serde_json::json!({ "value": "a value" })),
        )
        .await;
    assert!(set.status.is_success(), "{}", set.body);
    f.stop().await;
    // Pending: the record lists nothing as lacked, the safeguards do not
    // apply, and `check` says it is pending.
    let dir = temp();
    let fake = pending();
    let f = start(dir.path(), &On::Fake(fake, ""), false, "")
        .await
        .unwrap();
    let space = f.space("s1").await;
    assert!(f.app.unprotected(&space).is_empty());
    assert!(!f.app.safeguards_apply());
    let status = f.api("GET", "/api/v1/admin/status", None).await.json();
    assert_eq!(status["backends"][0]["unprotected"], false, "{status}");
    f.stop().await;
}

// ------------------------------------------------------ systemd, not probed

/// [4.1-D] On a `systemd` backend whose probe has not run (no helper),
/// integrations and tokens work as before, and no page says "TESTING
/// ONLY" (C38, C48, C51).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn on_systemd_before_its_probe_integrations_and_tokens_work_as_before() {
    if Path::new("/run/openseat-helper").exists() {
        eprintln!("skipped: the helper runs on this host, so the probe runs");
        return;
    }
    let dir = temp();
    let si = standin::StandIn::start(dir.path());
    let f = start(dir.path(), &On::Systemd, false, &si.hub_config())
        .await
        .unwrap();
    assert!(!f.app.safeguards_apply());
    assert!(f.app.unprotected_backends().is_empty());
    let session = f.session().await;
    for (path, cookie) in [("/auth/signin", "x=y"), ("/auth/connect", session.as_str())] {
        let page = f.send("GET", path, Some(cookie), None).await;
        assert!(!page.body.contains("TESTING ONLY"), "{path}: {}", page.body);
        assert!(!page.body.contains(NOTICE), "{path}: {}", page.body);
    }
    let made = f
        .api(
            "POST",
            "/api/v1/integrations",
            Some(o2_body(&si, "o2", "user")),
        )
        .await;
    assert!(made.status.is_success(), "{}", made.body);
    let o2 = integration(&f, "o2").await;
    connect(&f, &si, &o2).await;
    let space = f.space("s1").await;
    let socket = f.socket(&space, Some(&o2), AttachedAs::Owner).await;
    let (status, answer) = on_socket(&socket, "/v1/integrations/o2/token", "").await;
    assert_eq!(status, 200, "{answer}");
    let set = f
        .api(
            "PUT",
            "/api/v1/spaces/s1/secrets/API_KEY",
            Some(serde_json::json!({ "value": "a value" })),
        )
        .await;
    assert!(set.status.is_success(), "{}", set.body);
    f.secrets_become(1).await;
    assert!(f.events("backend.unprotected").await.is_empty());
    assert_eq!(f.gauge("default"), Some(0));
    f.stop().await;
}

/// The start log of the Hub program: the testing line, and with
/// `allow_unprotected` that it is set and that every publisher gets every
/// external token.
#[test]
fn the_start_log_says_what_is_lacked_and_what_allow_unprotected_gives_away() {
    for allow in [false, true] {
        let dir = temp();
        let port = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap().port()
        };
        let text = config_text(dir.path(), &On::Process, allow, "")
            .replace("127.0.0.1:8443", &format!("127.0.0.1:{port}"));
        let config = dir.path().join("hub.toml");
        std::fs::write(&config, text).unwrap();
        let log = dir.path().join("hub.log");
        let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_openseat-hub"))
            .arg("serve")
            .arg("--config")
            .arg(&config)
            .stdout(std::fs::File::create(&log).unwrap())
            .stderr(std::fs::File::create(dir.path().join("hub.err")).unwrap())
            .spawn()
            .unwrap();
        let mut text = String::new();
        for _ in 0..300 {
            text = std::fs::read_to_string(&log).unwrap_or_default()
                + &std::fs::read_to_string(dir.path().join("hub.err")).unwrap_or_default();
            if std::net::TcpStream::connect(("127.0.0.1", port)).is_ok() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = child.kill();
        let _ = child.wait();
        let text = std::fs::read_to_string(&log).unwrap_or_default()
            + &std::fs::read_to_string(dir.path().join("hub.err")).unwrap_or(text);
        assert!(text.contains(TESTING), "{text}");
        assert!(text.contains("backend `testing`"), "{text}");
        assert_eq!(
            text.contains("allow_unprotected is set"),
            allow,
            "{allow}: {text}"
        );
        assert_eq!(
            text.contains("every publisher gets every external token"),
            allow,
            "{allow}: {text}"
        );
    }
}

// ------------------------------------------------- a first deployment, public

/// A first deployment whose project file asks for `public` is refused in
/// its plan phase while the safeguards apply, with the answer `PUT /access`
/// gives, before anything is built; the space stays private (C50).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_first_deployment_does_not_make_a_space_public_while_the_safeguards_apply() {
    let dir = temp();
    let fake = like_process();
    fake.set_environments(Arc::new(Planner));
    let f = start(dir.path(), &On::Fake(fake.clone(), ""), false, "")
        .await
        .unwrap();
    assert!(f.app.safeguards_apply());
    let space = f.space_of("svc", "fastapi").await;
    let project = "schema_version = 1\n\n[space]\nname = \"svc\"\ntype = \"fastapi\"\n\n\
                   [access]\nvisibility = \"public\"\n";
    let files = [
        ("openseat.toml", project),
        ("main.py", "app = None\n"),
        ("uv.lock", UV_LOCK),
    ];
    let bundle = f
        .app
        .deployer
        .bundles()
        .store_archive(space.id, &archive(&files), f.app.now())
        .await
        .unwrap()
        .bundle
        .id;
    let begun = f
        .app
        .deployer
        .create_deployment(space.id, bundle, f.admin, false)
        .await
        .unwrap();
    let ended = f.app.deployer.wait_deployment(begun.id).await.unwrap();
    assert_eq!(ended.state, model::DeploymentState::Failed);
    let error = f.app.deployer.deployment_error(&ended).unwrap();
    assert_eq!(
        error.code.as_str(),
        "isolation.protection_missing",
        "{}",
        error.message
    );
    assert!(
        error
            .message
            .contains("Public spaces are not available here"),
        "{}",
        error.message
    );
    assert!(fake.prepared().is_empty());
    let stored = f.app.store.space(space.id).await.unwrap().unwrap();
    assert_eq!(
        stored.visibility,
        openseat_types::project::Visibility::Private
    );
    assert_eq!(stored.active_version_id, None);
    f.stop().await;
}

/// The `warnings` of a first deployment that ended before its backend was
/// chosen and recorded are none: which backend it would have gone to is
/// not known, so no other backend's lines are shown.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_first_deployment_that_ended_before_its_backend_was_chosen_shows_no_warnings() {
    let dir = temp();
    let fake = like_process();
    let f = start(dir.path(), &On::Fake(fake, ""), true, "")
        .await
        .unwrap();
    let space = f.space_of("svc", "fastapi").await;
    let bundle = f
        .app
        .deployer
        .bundles()
        .store_archive(
            space.id,
            &archive(&[("openseat.toml", "not a project ["), ("main.py", "")]),
            f.app.now(),
        )
        .await
        .unwrap()
        .bundle
        .id;
    let begun = f
        .app
        .deployer
        .create_deployment(space.id, bundle, f.admin, false)
        .await
        .unwrap();
    let ended = f.app.deployer.wait_deployment(begun.id).await.unwrap();
    assert_eq!(ended.state, model::DeploymentState::Failed);
    assert_eq!(
        f.app.store.space(space.id).await.unwrap().unwrap().backend,
        None
    );
    let record = f
        .api("GET", &format!("/api/v1/deployments/{}", ended.id), None)
        .await
        .json();
    // Empty, and so left out of the record.
    assert!(
        record["warnings"].as_array().is_none_or(Vec::is_empty),
        "{record}"
    );
    f.stop().await;
}

// ------------------------------------------- what a probe decided, kept

/// A fake whose `distinct_identity` a probe found missing, and whose
/// required `resource_limits` it left undecided, so that the Hub probes it
/// again.
fn missing_and_undecided() -> FakeBackend {
    let fake = FakeBackend::new();
    fake.set_protection(
        Protection::DistinctIdentity,
        Established::missing("all units run as one user"),
        Established::missing("all units run as one user"),
    );
    fake.set_protection(
        Protection::ResourceLimits,
        Established::pending("not attempted"),
        Established::pending("not attempted"),
    );
    fake
}

fn helper_down() -> openseat_types::error::Error {
    openseat_types::error::Error::new(
        openseat_types::error::ErrorCode::IsolationProtectionMissing,
        "the helper does not answer",
    )
}

/// A protection a probe found missing stays missing while later probes
/// fail: within one run, and across a restart while the helper does not
/// answer, since each backend starts from its last recorded check. A
/// failed probe is not recorded. Secrets are refused throughout, the
/// gauge keeps its count, and `check` and `admin status` say why and since
/// when.
#[test]
fn a_protection_found_missing_stays_so_while_probes_fail() {
    let dir = temp();
    let fake = missing_and_undecided();
    let on = On::Fake(fake.clone(), "require = [\"resource_limits\"]\n");
    let recorded = phase(async {
        let f = start(dir.path(), &on, false, "").await.unwrap();
        assert!(f.app.safeguards_apply());
        f.space("s1").await;
        let recorded = f.app.store.protections("default").await.unwrap().unwrap();
        assert!(recorded.result.contains("all units run as one user"));
        // The next probe fails: every protection is pending on the
        // backend, as on a host whose helper stopped.
        let asked = establishes(&fake);
        fake.set_establish_error(Some(helper_down()));
        f.establishes_become(&fake, asked + 1).await;
        assert!(
            openseat_exec::Backend::capabilities(&fake)
                .protections
                .iter()
                .all(|r| matches!(r.instances, Established::Pending { .. })),
            "the probe failed"
        );
        assert!(f.app.safeguards_apply());
        refuses_a_secret(&f).await;
        assert_eq!(f.gauge("default"), Some(1));
        assert_eq!(
            f.app.store.protections("default").await.unwrap().unwrap(),
            recorded,
            "a failed probe is not recorded"
        );
        f.stop().await;
        recorded
    });
    // A restart while the helper still does not answer.
    let config = phase(async {
        let f = start(dir.path(), &on, false, "").await.unwrap();
        assert!(f.app.safeguards_apply());
        refuses_a_secret(&f).await;
        assert_eq!(f.gauge("default"), Some(1));
        let status = f.api("GET", "/api/v1/admin/status", None).await.json();
        let entry = &status["backends"][0];
        assert_eq!(entry["unprotected"], true, "{status}");
        let distinct = entry["protections"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["name"] == "distinct_identity")
            .unwrap();
        assert_ne!(distinct["instances"], "pending", "{status}");
        assert_eq!(
            entry["established_at"],
            serde_json::to_value(openseat_types::api::Timestamp::from_millis(
                recorded.checked_at
            ))
            .unwrap(),
            "{status}"
        );
        let written = f.events("backend.unprotected").await;
        assert_eq!(
            written.last().unwrap().detail["at_start"],
            true,
            "{written:?}"
        );
        let config = f.app.config.clone();
        f.stop().await;
        config
    });
    let given: Vec<(String, Arc<dyn KindBackend>)> =
        vec![("default".to_owned(), Arc::new(fake.clone()))];
    let (report, _) = phase(openseat_hub::check::report_with_backends(&config, given));
    let at = openseat_types::api::Timestamp::from_millis(recorded.checked_at);
    for part in [
        "backend `default`: UNPROTECTED".to_owned(),
        "lacking: distinct_identity".to_owned(),
        format!("as decided by an earlier probe (distinct_identity.instances at {at}"),
        format!("protections last established by the Hub at {at}"),
    ] {
        assert!(report.contains(&part), "{part}: {report}");
    }
}

async fn refuses_a_secret(f: &Fixture) {
    f.api(
        "PUT",
        "/api/v1/spaces/s1/secrets/API_KEY",
        Some(serde_json::json!({ "value": "a value" })),
    )
    .await
    .refused("default", "setting a secret");
}

/// A backend no probe ever decided is not unprotected (C51): a first
/// start whose probe fails refuses nothing and records nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_backend_never_decided_refuses_nothing() {
    let dir = temp();
    let fake = missing_and_undecided();
    fake.set_establish_error(Some(helper_down()));
    let f = start(
        dir.path(),
        &On::Fake(fake, "require = [\"resource_limits\"]\n"),
        false,
        "",
    )
    .await
    .unwrap();
    assert!(!f.app.safeguards_apply());
    assert_eq!(f.app.store.protections("default").await.unwrap(), None);
    f.space("s1").await;
    let set = f
        .api(
            "PUT",
            "/api/v1/spaces/s1/secrets/API_KEY",
            Some(serde_json::json!({ "value": "a value" })),
        )
        .await;
    assert!(set.status.is_success(), "{}", set.body);
    assert_eq!(f.gauge("default"), Some(0));
    f.stop().await;
}

/// `distinct_identity` left undecided is probed again although `require`
/// leaves it out: it decides whether the backend is unprotected (C50).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_undecided_distinct_identity_is_probed_again_whatever_require_says() {
    let dir = temp();
    let fake = pending();
    let f = start(
        dir.path(),
        &On::Fake(fake.clone(), "require = [\"resource_limits\"]\n"),
        false,
        "",
    )
    .await
    .unwrap();
    assert!(!f.app.safeguards_apply());
    let asked = establishes(&fake);
    // What the next probe will find.
    fake.set_protection(
        Protection::DistinctIdentity,
        Established::missing("all units run as one user"),
        Established::missing("all units run as one user"),
    );
    f.establishes_become(&fake, asked + 1).await;
    let mut written = Vec::new();
    for _ in 0..100 {
        written = f.events("backend.unprotected").await;
        if !written.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(written.len(), 1, "{written:?}");
    assert_eq!(written[0].detail["at_start"], false);
    let check = f.app.store.protections("default").await.unwrap().unwrap();
    assert!(
        check.result.contains("all units run as one user"),
        "{check:?}"
    );
    f.stop().await;
}

// ------------------------------------------------------- the status, the store

/// `admin status` lists the backends with what the Hub knows itself while
/// the database cannot be read: only what the store says is left out.
#[test]
fn the_status_keeps_the_backends_when_the_store_cannot_be_read() {
    let dir = temp();
    phase(async {
        let f = start(dir.path(), &On::Process, false, "").await.unwrap();
        f.app.store.close().await;
        let status = openseat_hub::api::admin::status_of(&f.app).await;
        assert_eq!(status.backends.len(), 1, "{:?}", status.backends);
        let entry = &status.backends[0];
        assert_eq!(entry.name, "testing");
        assert!(entry.unprotected);
        assert!(entry.testing_only);
        assert_eq!(entry.protections.len(), 6);
        assert_eq!(entry.established_at, None);
        assert_eq!(entry.spaces, 0);
        // The spaces that serve an uploaded program and the galaxies without
        // an owner are not known, which is not that there is none.
        assert_eq!(
            status.unknown,
            ["uploaded_programs_switched_off", "ownerless"]
        );
        assert!(
            status
                .warnings
                .iter()
                .any(|w| w.contains("reading the database failed")),
            "{:?}",
            status.warnings
        );
        f.app.dispatcher.shutdown();
    });
}

// ----------------------------------------------------- the second check

/// The token refusal holds for an integration that exists, with its
/// connection stored: at the first check, and at the check made again just
/// before the token leaves the Hub, for an owner's token and a service's
/// (C50). The backend is found unprotected in the middle of the request.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_token_is_refused_at_the_second_check_too() {
    let dir = temp();
    let si = standin::StandIn::start(dir.path());
    let fake = FakeBackend::new();
    let protected = openseat_exec::Backend::capabilities(&fake);
    let unprotected = {
        let mut caps = protected.clone();
        for report in &mut caps.protections {
            if report.protection == Protection::DistinctIdentity {
                report.instances = Established::missing("all units run as one user");
                report.builds = Established::missing("all units run as one user");
            }
        }
        caps
    };
    let f = start(
        dir.path(),
        &On::Fake(fake.clone(), ""),
        false,
        &si.hub_config(),
    )
    .await
    .unwrap();
    for (name, kind) in [("o2", "user"), ("svc", "service")] {
        let made = f
            .api(
                "POST",
                "/api/v1/integrations",
                Some(o2_body(&si, name, kind)),
            )
            .await;
        assert!(made.status.is_success(), "{}", made.body);
    }
    let o2 = integration(&f, "o2").await;
    connect(&f, &si, &o2).await;
    assert_eq!(f.app.store.list_connections().await.unwrap().len(), 1);
    let owner = f.space("owner").await;
    let owner_socket = f.socket(&owner, Some(&o2), AttachedAs::Owner).await;
    let svc = integration(&f, "svc").await;
    let service = f.space("service").await;
    let service_socket = f.socket(&service, Some(&svc), AttachedAs::Service).await;
    for (space, name, socket) in [
        ("owner", "o2", &owner_socket),
        ("service", "svc", &service_socket),
    ] {
        let path = format!("/v1/integrations/{name}/token");
        // Found unprotected before the request: the first check refuses,
        // before the integration is looked up.
        fake.set_capabilities(unprotected.clone());
        let (status, answer) = on_socket(socket, &path, "").await;
        assert_eq!(
            (status, code_of(&answer)),
            (409, REFUSED.to_owned()),
            "{answer}"
        );
        assert_eq!(f.token_requests(space, "unknown", REFUSED), 1);
        // Found unprotected later and later in the request: one of the
        // requests is refused after the integration was found, by a check
        // made again.
        let mut later = false;
        for reads in 1..60 {
            fake.set_capabilities(protected.clone());
            fake.flip_after_reads(reads, Some(unprotected.clone()));
            let (status, answer) = on_socket(socket, &path, "").await;
            fake.flip_after_reads(0, None);
            if f.token_requests(space, name, REFUSED) > 0 {
                assert_eq!(
                    (status, code_of(&answer)),
                    (409, REFUSED.to_owned()),
                    "{answer}"
                );
                later = true;
                break;
            }
            // Past every check: the token was given.
            if status == 200 {
                break;
            }
        }
        assert!(
            later,
            "{space}: no check after the integration was found refused"
        );
    }
    fake.set_capabilities(protected);
    f.stop().await;
}

// ------------------------------------------------------- the way out

/// The start refusal's way out works on a database copied without its
/// keys from a Hub whose backend had another name: started once with
/// `allow_unprotected`, an administrator removes each secret with
/// `--force`, which opens no other secret and tries no instance, and
/// removes the integration with its connection; the Hub then starts
/// without the setting.
#[test]
fn the_way_out_of_the_start_refusal_works_on_a_database_without_its_keys() {
    let source = temp();
    let si = standin::StandIn::start(source.path());
    phase(async {
        let f = start(source.path(), &On::Process, true, &si.hub_config())
            .await
            .unwrap();
        // A publisher's space, with secrets and a version, recorded on a
        // backend the new configuration does not name.
        let space = f.space("theirs").await;
        for name in ["ONE", "TWO"] {
            let set = f
                .api(
                    "PUT",
                    &format!("/api/v1/spaces/theirs/secrets/{name}"),
                    Some(serde_json::json!({ "value": "a value" })),
                )
                .await;
            assert!(set.status.is_success(), "{}", set.body);
        }
        f.secrets_become(2).await;
        let space = with_a_version(&f.app, space).await;
        f.app
            .store
            .record_space_backend(space.id, "elsewhere")
            .await
            .unwrap();
        let made = f
            .api(
                "POST",
                "/api/v1/integrations",
                Some(o2_body(&si, "o2", "user")),
            )
            .await;
        assert!(made.status.is_success(), "{}", made.body);
        let o2 = integration(&f, "o2").await;
        connect(&f, &si, &o2).await;
        f.stop().await;
    });
    // The data directory alone, without the keys.
    let copy = temp();
    copy_dir(&source.path().join("data"), &copy.path().join("data"));
    let refused = phase(start(copy.path(), &On::Process, false, &si.hub_config()))
        .err()
        .expect("the start is refused");
    assert!(refused.contains("`theirs`"), "{refused}");
    phase(async {
        let f = start(copy.path(), &On::Process, true, &si.hub_config())
            .await
            .unwrap_or_else(|e| panic!("the Hub does not start without the keys: {e}"));
        // An administrator acts as an owner of every space (the access
        // rules' `space_role`), so a space they did not make is no
        // different here.
        for name in ["ONE", "TWO"] {
            let removed = f
                .api(
                    "DELETE",
                    &format!("/api/v1/spaces/theirs/secrets/{name}?force=true"),
                    None,
                )
                .await;
            assert!(removed.status.is_success(), "{name}: {}", removed.body);
        }
        f.secrets_become(0).await;
        let removed = f.api("DELETE", "/api/v1/integrations/o2", None).await;
        assert!(removed.status.is_success(), "{}", removed.body);
        assert!(f.app.store.list_connections().await.unwrap().is_empty());
        f.stop().await;
    });
    phase(async {
        let again = start(copy.path(), &On::Process, false, &si.hub_config())
            .await
            .unwrap();
        again.stop().await;
    });
}

/// Runs `statement` on the database of the Hub in `dir`, beside it.
async fn on_the_database(dir: &Path, statement: &str) {
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect(&format!(
            "sqlite://{}",
            dir.join("data").join("hub.db").display()
        ))
        .await
        .unwrap();
    sqlx::query(sqlx::AssertSqlSafe(statement))
        .execute(&pool)
        .await
        .unwrap();
    openseat_store::sqlite::close_test_pool(&pool).await;
}

fn timestamp(at: i64) -> serde_json::Value {
    serde_json::to_value(openseat_types::api::Timestamp::from_millis(at)).unwrap()
}

/// A recorded check that cannot be read, after an upgrade or a damaged
/// row, is not read as nothing found: the backend starts with
/// `distinct_identity` and `fs_isolation` held missing, so the safeguards
/// apply while the helper does not answer, and `admin status` and `check`
/// say why (N-D2).
#[test]
fn a_recorded_check_that_cannot_be_read_holds_the_safeguards() {
    let dir = temp();
    let fake = missing_and_undecided();
    let on = On::Fake(fake.clone(), "require = [\"resource_limits\"]\n");
    phase(async {
        let f = start(dir.path(), &on, false, "").await.unwrap();
        assert!(f.app.safeguards_apply());
        f.space("s1").await;
        f.stop().await;
    });
    phase(on_the_database(
        dir.path(),
        "UPDATE protection_checks SET result = '{\"protections\": \"of an older format\"}'",
    ));
    // The helper does not answer at the next start.
    fake.set_establish_error(Some(helper_down()));
    let config = phase(async {
        let f = start(dir.path(), &on, false, "").await.unwrap();
        assert!(f.app.safeguards_apply());
        refuses_a_secret(&f).await;
        let status = f.api("GET", "/api/v1/admin/status", None).await.json();
        let entry = &status["backends"][0];
        assert_eq!(entry["unprotected"], true, "{status}");
        let fs = entry["protections"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["name"] == "fs_isolation")
            .unwrap();
        assert_eq!(fs["instances"]["state"], "missing", "{status}");
        // `backend` shows it held, with the reason (B2).
        let held = status["backend"]["protections"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["name"] == "fs_isolation")
            .unwrap()
            .clone();
        assert_eq!(held["present"], false, "{status}");
        assert!(
            held["held_missing"]
                .as_str()
                .unwrap_or_default()
                .contains("the last recorded check cannot be read"),
            "{status}"
        );
        assert!(
            fs["instances"]["reason"]
                .as_str()
                .unwrap()
                .contains("the last recorded check cannot be read"),
            "{status}"
        );
        let config = f.app.config.clone();
        f.stop().await;
        config
    });
    let given: Vec<(String, Arc<dyn KindBackend>)> =
        vec![("default".to_owned(), Arc::new(fake.clone()))];
    let (report, _) = phase(openseat_hub::check::report_with_backends(&config, given));
    for part in [
        "the last recorded check cannot be read",
        "backend `default`: UNPROTECTED",
    ] {
        assert!(report.contains(part), "{part}: {report}");
    }
}

/// What a probe decided is recorded before the safeguards act on it: a
/// probe that finds present a protection recorded missing, but cannot be
/// recorded, lifts nothing, since the next start would read the older
/// record. Once it can be recorded, the next probe lifts it (N-D2).
#[test]
fn a_probe_that_cannot_be_recorded_lifts_nothing() {
    let dir = temp();
    let fake = missing_and_undecided();
    let on = On::Fake(fake.clone(), "require = [\"resource_limits\"]\n");
    phase(async {
        let f = start(dir.path(), &on, false, "").await.unwrap();
        assert!(f.app.safeguards_apply());
        f.space("s1").await;
        let recorded = f.app.store.protections("default").await.unwrap().unwrap();
        for when in ["INSERT", "UPDATE"] {
            on_the_database(
                dir.path(),
                &format!(
                    "CREATE TRIGGER no_{when} BEFORE {when} ON protection_checks \
                     BEGIN SELECT RAISE(ABORT, 'the disk is full'); END"
                ),
            )
            .await;
        }
        // The next probe finds the protection present, and cannot be
        // recorded.
        let asked = establishes(&fake);
        fake.set_protection(
            Protection::DistinctIdentity,
            Established::Tested,
            Established::Tested,
        );
        f.establishes_become(&fake, asked + 1).await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(
            f.app.store.protections("default").await.unwrap().unwrap(),
            recorded
        );
        assert!(f.app.safeguards_apply());
        refuses_a_secret(&f).await;
        // `admin status` shows what the safeguards hold, not what the
        // backend declares now (B2).
        let status = f.api("GET", "/api/v1/admin/status", None).await.json();
        let held = status["backend"]["protections"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["name"] == "distinct_identity")
            .unwrap()
            .clone();
        assert_eq!(held["present"], false, "{status}");
        assert!(
            held["held_missing"]
                .as_str()
                .unwrap_or_default()
                .contains("all units run as one user"),
            "{status}"
        );
        // Recorded again: the next probe lifts it.
        for when in ["INSERT", "UPDATE"] {
            on_the_database(dir.path(), &format!("DROP TRIGGER no_{when}")).await;
        }
        let asked = establishes(&fake);
        f.establishes_become(&fake, asked + 1).await;
        for _ in 0..100 {
            if !f.app.safeguards_apply() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(!f.app.safeguards_apply());
        let now = f.app.store.protections("default").await.unwrap().unwrap();
        assert!(now.checked_at > recorded.checked_at);
        f.stop().await;
    });
}

/// `admin status` shows what a deployment that requires a protection
/// reads: one a later probe left pending is `pending`, not present, with
/// the time of the probe that decided it, not of the later one (N-D4).
#[test]
fn a_protection_left_pending_is_shown_pending_with_when_it_was_decided() {
    let dir = temp();
    let fake = FakeBackend::new();
    fake.set_protection(
        Protection::ResourceLimits,
        Established::pending("not attempted"),
        Established::pending("not attempted"),
    );
    let on = On::Fake(
        fake.clone(),
        // `resource_limits` undecided keeps the probe going.
        "require = [\"distinct_identity\", \"fs_isolation\", \"resource_limits\"]\n",
    );
    phase(async {
        let f = start(dir.path(), &on, false, "").await.unwrap();
        let decided = f.app.store.protections("default").await.unwrap().unwrap();
        // The next probe answers and leaves `distinct_identity` pending.
        let asked = establishes(&fake);
        fake.set_protection(
            Protection::DistinctIdentity,
            Established::pending("not attempted"),
            Established::pending("not attempted"),
        );
        f.establishes_become(&fake, asked + 1).await;
        let mut later = decided.clone();
        for _ in 0..100 {
            later = f.app.store.protections("default").await.unwrap().unwrap();
            if later.checked_at > decided.checked_at {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(later.checked_at > decided.checked_at);
        let status = f.api("GET", "/api/v1/admin/status", None).await.json();
        let backend = &status["backend"];
        let distinct = backend["protections"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["name"] == "distinct_identity")
            .unwrap();
        assert_eq!(distinct["present"], false, "{status}");
        assert_eq!(distinct["pending"], true, "{status}");
        assert_eq!(
            distinct["decided_at"],
            timestamp(decided.checked_at),
            "{status}"
        );
        assert_eq!(backend["ready"], false, "{status}");
        let entry = &status["backends"][0];
        let shown = entry["protections"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["name"] == "distinct_identity")
            .unwrap();
        assert_eq!(shown["instances"]["state"], "pending", "{status}");
        assert!(
            shown["instances"]["reason"]
                .as_str()
                .unwrap()
                .contains("last decided present"),
            "{status}"
        );
        assert_eq!(
            shown["decided_at"],
            timestamp(decided.checked_at),
            "{status}"
        );
        assert_eq!(
            entry["established_at"],
            timestamp(later.checked_at),
            "{status}"
        );
        f.stop().await;
    });
}

/// `check` says when a protection held missing was decided: the time of
/// the probe that found it missing, not of a later one that answered and
/// left it pending (N-D4).
#[test]
fn check_shows_when_a_held_protection_was_decided() {
    let dir = temp();
    let fake = missing_and_undecided();
    let on = On::Fake(fake.clone(), "require = [\"resource_limits\"]\n");
    let (config, decided, later) = phase(async {
        let f = start(dir.path(), &on, false, "").await.unwrap();
        let decided = f.app.store.protections("default").await.unwrap().unwrap();
        let asked = establishes(&fake);
        fake.set_protection(
            Protection::DistinctIdentity,
            Established::pending("not attempted"),
            Established::pending("not attempted"),
        );
        f.establishes_become(&fake, asked + 1).await;
        let mut later = decided.clone();
        for _ in 0..100 {
            later = f.app.store.protections("default").await.unwrap().unwrap();
            if later.checked_at > decided.checked_at {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(later.checked_at > decided.checked_at);
        assert!(f.app.safeguards_apply());
        let config = f.app.config.clone();
        f.stop().await;
        (config, decided, later)
    });
    let given: Vec<(String, Arc<dyn KindBackend>)> =
        vec![("default".to_owned(), Arc::new(fake.clone()))];
    let (report, _) = phase(openseat_hub::check::report_with_backends(&config, given));
    let at = openseat_types::api::Timestamp::from_millis(decided.checked_at);
    let then = openseat_types::api::Timestamp::from_millis(later.checked_at);
    assert!(
        report.contains(&format!("distinct_identity.instances at {at}")),
        "{report}"
    );
    assert!(
        !report.contains(&format!("distinct_identity.instances at {then}")),
        "{report}"
    );
    assert!(
        report.contains(&format!(
            "protections last established by the Hub at {then}"
        )),
        "{report}"
    );
}

/// On a `process` Hub, a configuration file the Hub's user can change is
/// warned of in the start log and in `admin status`, as by `check`; not on
/// a backend whose content does not run as the Hub's user (F9).
#[test]
fn a_configuration_file_the_hubs_user_can_change_is_in_admin_status() {
    let dir = temp();
    phase(async {
        let f = start(dir.path(), &On::Process, false, "").await.unwrap();
        let path = dir.path().join("hub.toml");
        std::fs::write(&path, "").unwrap();
        let warning = startup::note_config_file(&f.app, &path).expect("warned of");
        assert!(
            warning.contains("can be changed by the Hub's user"),
            "{warning}"
        );
        let status = f.api("GET", "/api/v1/admin/status", None).await.json();
        let warnings: Vec<&str> = status["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|w| w.as_str().unwrap())
            .collect();
        assert!(warnings[0].starts_with(TESTING), "{status}");
        assert!(warnings.contains(&warning.as_str()), "{status}");
        f.stop().await;
    });
    let other = temp();
    let fake = FakeBackend::new();
    phase(async {
        let f = start(other.path(), &On::Fake(fake, ""), false, "")
            .await
            .unwrap();
        let path = other.path().join("hub.toml");
        std::fs::write(&path, "").unwrap();
        assert_eq!(startup::note_config_file(&f.app, &path), None);
        f.stop().await;
    }); // A backend found missing `distinct_identity` gets it too (B3).
    let third = temp();
    let fake = missing_and_undecided();
    phase(async {
        let f = start(
            third.path(),
            &On::Fake(fake, "require = [\"resource_limits\"]\n"),
            false,
            "",
        )
        .await
        .unwrap();
        let path = third.path().join("hub.toml");
        std::fs::write(&path, "").unwrap();
        let warning = startup::note_config_file(&f.app, &path).expect("warned of");
        assert!(
            warning.contains("found missing `distinct_identity`"),
            "{warning}"
        );
        f.stop().await;
    });
}

/// After the host is fixed, `check`'s own probe finds present what the
/// Hub recorded missing; it says that the running Hub keeps it missing
/// until it is restarted (B4).
#[test]
fn check_says_the_running_hub_keeps_what_its_probe_finds_fixed() {
    let dir = temp();
    let fake = missing_and_undecided();
    let on = On::Fake(fake.clone(), "require = [\"resource_limits\"]\n");
    let config = phase(async {
        let f = start(dir.path(), &on, false, "").await.unwrap();
        assert!(f.app.safeguards_apply());
        let config = f.app.config.clone();
        f.stop().await;
        config
    });
    fake.set_protection(
        Protection::DistinctIdentity,
        Established::Tested,
        Established::Tested,
    );
    let given: Vec<(String, Arc<dyn KindBackend>)> =
        vec![("default".to_owned(), Arc::new(fake.clone()))];
    let (report, _) = phase(openseat_hub::check::report_with_backends(&config, given));
    assert!(
        report.contains(
            "finds present what the Hub recorded missing (distinct_identity): the running Hub \
             keeps it missing until it is restarted"
        ),
        "{report}"
    );
}
