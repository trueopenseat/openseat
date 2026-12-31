//! What an instance of the type `elixir` leaves on the machine, with the
//! real `process` backend. A shell program stands in for a release whose
//! `mix.exs` sets `reboot_system_after_config`: such a release writes its
//! settings to `RELEASE_TMP`, secrets included, before it starts (EL-24).

mod common;

use openseat_content::{MemoryBundle, Platform, Registry, SpaceInfo};
use openseat_deploy::DeployConfig;
use openseat_deploy::config::PrimaryAddress;
use openseat_deploy::spec_builder::{SpecInputs, build};
use openseat_exec::backend::Backend;
use openseat_exec::process::ProcessBackend;
use openseat_types::config::BackendKind;
use openseat_types::id::{InstanceId, SpaceId, VersionId};
use openseat_types::paths::Layout;
use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// The script `openseat-mix finish` writes beside the release's program.
const OPENSEAT_RELEASE: &str = "#!/bin/sh\n\
    if [ -n \"$RELEASE_TMP\" ]; then mkdir -p -m 0700 \"$RELEASE_TMP\" || exit 1; fi\n\
    exec \"$(dirname \"$0\")/hello\" \"$@\"\n";

/// The release: without `RELEASE_TMP` a real one writes below its own
/// directory, and one told to use the shared `/tmp` writes there.
const RELEASE: &str = "#!/bin/sh\n\
    dir=\"${RELEASE_TMP:-/tmp}\"\n\
    printf '%s' \"$SECRET\" > \"$dir/$MARK.part\"\n\
    mv \"$dir/$MARK.part\" \"$dir/$MARK\"\n\
    exec sleep 300\n";

fn program(path: &Path, text: &str) {
    std::fs::write(path, text).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// Every file below `dir` that `wanted` picks.
fn files(dir: &Path, wanted: &dyn Fn(&Path) -> bool, into: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let meta = std::fs::symlink_metadata(&path).unwrap();
        if meta.is_dir() {
            files(&path, wanted, into);
        } else if meta.is_file() && wanted(&path) {
            into.push(path);
        }
    }
}

/// What of these names is in the shared `/tmp`, where others may write at
/// the same time: only names of this test are looked for.
fn in_shared_tmp(marks: &[String]) -> Vec<PathBuf> {
    ["/tmp", "/tmp/openseat-release"]
        .iter()
        .flat_map(|dir| marks.iter().map(move |mark| Path::new(dir).join(mark)))
        .flat_map(|path| [path.with_extension("part"), path])
        .filter(|path| path.symlink_metadata().is_ok())
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_release_writes_its_settings_only_into_its_own_runtime_directory() {
    let dir = tempfile::Builder::new()
        .prefix("ose")
        .tempdir_in("/tmp")
        .unwrap();
    let root = dir.path().canonicalize().unwrap();
    let layout = Layout::new(root.join("data"), root.join("run"));
    let env_path = root.join("env");
    let bundle_path = root.join("bundle");
    std::fs::create_dir_all(env_path.join("bin")).unwrap();
    std::fs::create_dir_all(&bundle_path).unwrap();
    program(&env_path.join("bin/openseat-release"), OPENSEAT_RELEASE);
    program(&env_path.join("bin/hello"), RELEASE);

    let bundle = MemoryBundle::new()
        .with_file("mix.exs", "defmodule Hello.MixProject do\nend\n")
        .with_file(
            "mix.lock",
            "%{\n  \"phoenix\": {:hex, :phoenix, \"1.8.1\"},\n}\n",
        );
    let plan = Registry::builtin()
        .unwrap()
        .plan(
            "elixir",
            &bundle,
            &Default::default(),
            &SpaceInfo::default(),
            &Platform::default(),
        )
        .unwrap()
        .into_service();
    let config = DeployConfig {
        kinds: [(common::DEFAULT.to_owned(), BackendKind::Process)].into(),
        ..common::config()
    };
    let backend = ProcessBackend::new(layout.clone(), common::build_settings());

    let mut running = Vec::new();
    for space in ["one", "two"] {
        let instance = InstanceId::new();
        let mark = format!("settings-{instance}");
        let secret = format!("secret-of-{space}-{instance}");
        let space_data_path = root.join("data/spaces").join(space);
        std::fs::create_dir_all(&space_data_path).unwrap();
        let inputs = SpecInputs {
            space_id: SpaceId::new(),
            space_name: space.into(),
            galaxy: None,
            address: PrimaryAddress::generated(space),
            content_type: "elixir".into(),
            settings: openseat_types::settings::SpaceSettings::default(),
            version_id: VersionId::new(),
            version_number: 1,
            backend: common::DEFAULT.into(),
            plan: plan.clone(),
            bundle_path: bundle_path.clone(),
            environment_key: "ab".repeat(32),
            env_path: env_path.clone(),
            interpreter_path: "/opt/elixir/1.18.4/bin/elixir".into(),
            space_data_path,
            secrets: BTreeMap::from([
                ("SECRET".to_owned(), secret.clone()),
                ("MARK".to_owned(), mark.clone()),
            ]),
            secrets_revision: 1,
            generated: BTreeMap::new(),
            image: None,
            volumes: Vec::new(),
        };
        let wanted = build(inputs, &config, &layout).unwrap();
        let spec = wanted.template.instance_spec(&instance).unwrap();
        let started = backend.start(spec).await.unwrap();
        running.push((started, instance, mark, secret));
    }
    let marks: Vec<String> = running.iter().map(|(_, _, mark, _)| mark.clone()).collect();
    let is_settings = |path: &Path| {
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        marks.contains(&name)
    };

    // Both have written, wherever that is.
    let deadline = Instant::now() + Duration::from_secs(20);
    let written = loop {
        let mut found = in_shared_tmp(&marks);
        files(&root.join("run"), &is_settings, &mut found);
        if found.len() == 2 || Instant::now() > deadline {
            break found;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    let shared = in_shared_tmp(&marks);
    for path in &shared {
        let _ = std::fs::remove_file(path);
    }
    let mut problems = Vec::new();
    if !shared.is_empty() {
        problems.push(format!("written to the shared directory: {shared:?}"));
    }
    if written.len() != 2 {
        problems.push(format!("not two files: {written:?}"));
    }
    for (_, instance, mark, secret) in &running {
        let own = layout.instance_run_dir(instance).join("release");
        match std::fs::metadata(&own) {
            Ok(meta) if meta.permissions().mode() & 0o7777 == 0o700 => {}
            other => problems.push(format!("{}: {other:?}", own.display())),
        }
        // Each has its own, with its own secret and nobody else's.
        let names: Vec<_> = std::fs::read_dir(&own)
            .map(|dir| dir.map(|e| e.unwrap().file_name()).collect())
            .unwrap_or_default();
        if names != [mark.as_str()]
            || std::fs::read_to_string(own.join(mark)).ok().as_ref() != Some(secret)
        {
            problems.push(format!("{} holds {names:?}", own.display()));
        }
    }

    for (started, ..) in &running {
        backend.stop(started, Duration::from_secs(5)).await.unwrap();
    }
    assert!(problems.is_empty(), "{problems:#?}");

    // With the instances everything went that held a secret.
    for (_, instance, ..) in &running {
        assert!(!layout.instance_run_dir(instance).exists());
    }
    let holds_a_secret = |path: &Path| {
        let text = String::from_utf8_lossy(&std::fs::read(path).unwrap()).into_owned();
        running
            .iter()
            .any(|(_, _, _, secret)| text.contains(secret.as_str()))
    };
    let mut left = in_shared_tmp(&marks);
    files(&root, &is_settings, &mut left);
    files(&root, &holds_a_secret, &mut left);
    assert_eq!(left, Vec::<PathBuf>::new());
}
