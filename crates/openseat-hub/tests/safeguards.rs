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
        })
    }

    fn platform_changed(&self, _key: &str) -> Option<bool> {
        Some(false)
    }

    fn remove(&self, _key: &str) -> openseat_types::error::Result<()> {
        Ok(())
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
