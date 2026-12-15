//! `openseat-hub rotate-keys --agent-authority STEP` and `--compromised`
//! (stage 6, piece 6.1-B; C27, C51): the steps are allowed by what the
//! database records of each open remote instance, and change the set of
//! authorities among the Hub's keys.

mod common;

use common::*;
use openseat_hub::agent_authority;
use openseat_store::repo::RemoteRepo;
use openseat_types::id::{InstanceId, SpaceId, VersionId};
use openseat_types::remote::{RemoteChange, RemoteInstance, RemoteKind, RemoteState};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

/// A Hub that has not started has no data directory yet: made, as a start
/// makes it.
fn offline() -> Hub {
    let hub = Hub::new();
    for dir in [hub.data_dir(), keys_dir(&hub)] {
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    hub
}

fn keys_dir(hub: &Hub) -> PathBuf {
    hub.data_dir().parent().unwrap().join("keys")
}

fn row(id: &InstanceId) -> RemoteInstance {
    RemoteInstance {
        id: id.clone(),
        backend: "cluster".to_owned(),
        member_id: "m".to_owned(),
        owner_name: "m".to_owned(),
        owner_epoch: 5,
        kind: RemoteKind::Instance,
        space_id: SpaceId::new(),
        version_id: VersionId::new(),
        spec_hash: "h".to_owned(),
        run_id: None,
        bound_user_id: None,
        uid: 1000,
        nonce: "n".to_owned(),
        state: RemoteState::Ready,
        started_at: 1,
        asked_at: Some(1),
        pod_uid: Some("p".to_owned()),
        address: Some("127.0.0.1:1".to_owned()),
        cert_fingerprint: Some("f".to_owned()),
        image_id: None,
        trusted: Vec::new(),
        authority: None,
        exit_code: None,
        exit_reason: None,
        ended_at: None,
        finish: None,
        reason: None,
        reason_detail: None,
        sent_pod: None,
    }
}

/// Whether the command said that the step is refused.
fn refused(out: &str, step: u8) -> bool {
    out.to_lowercase()
        .contains(&format!("step {step} is refused"))
}

fn set_of(hub: &Hub) -> openseat_exec::remote::authority::AuthoritySet {
    agent_authority::load(&keys_dir(hub))
        .unwrap()
        .expect("the file is there")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_three_steps_follow_what_the_database_records() {
    let hub = offline();
    let id = InstanceId::new();
    // No file yet; step 3 and step 2 are refused before step 1.
    let out = hub
        .operator(&["rotate-keys", "--agent-authority", "3"])
        .all();
    assert!(refused(&out, 3), "{out}");
    let out = hub
        .operator(&["rotate-keys", "--agent-authority", "2"])
        .all();
    assert!(refused(&out, 2), "{out}");

    let one = hub
        .operator(&["rotate-keys", "--agent-authority", "1"])
        .ok();
    assert!(one.stdout.contains("Step 1"), "{}", one.all());
    let set = set_of(&hub);
    assert_eq!(set.entries().len(), 2);
    assert_eq!(set.signing_index(), 0);
    let (old, new) = (
        set.entries()[0].fingerprint().to_owned(),
        set.entries()[1].fingerprint().to_owned(),
    );
    let mode = std::fs::metadata(keys_dir(&hub).join(agent_authority::FILE))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
    // Repeating step 1 changes nothing.
    hub.operator(&["rotate-keys", "--agent-authority", "1"])
        .ok();
    assert_eq!(set_of(&hub).entries()[1].fingerprint(), new);

    // An open instance that has not confirmed: step 2 refuses, naming it;
    // `--replace` cannot restart it in this build and says so.
    let store = store_of(&hub.config_path()).await;
    let mut r = row(&id);
    r.trusted = vec![old.clone()];
    assert!(store.insert_remote_instance(&r).await.unwrap());
    drop(store);
    let out = hub
        .operator(&["rotate-keys", "--agent-authority", "2"])
        .all();
    assert!(refused(&out, 2) && out.contains(id.as_str()), "{out}");
    let out = hub
        .operator(&["rotate-keys", "--agent-authority", "2", "--replace"])
        .all();
    assert!(
        out.contains(id.as_str()) && out.contains("no cluster client"),
        "{out}"
    );
    assert_eq!(set_of(&hub).signing_index(), 0, "nothing changed");

    // It confirmed: step 2 signs with the new authority.
    let store = store_of(&hub.config_path()).await;
    let confirmed = RemoteChange::Trusted {
        trusted: vec![old.clone(), new.clone()],
    };
    assert!(
        store
            .change_remote_instance(&id, "m", 5, &confirmed)
            .await
            .unwrap()
    );
    drop(store);
    hub.operator(&["rotate-keys", "--agent-authority", "2"])
        .ok();
    let set = set_of(&hub);
    assert_eq!(set.signing().fingerprint(), new);
    assert_eq!(set.entries().len(), 2);

    // It has no connection under the new authority: step 3 refuses.
    let out = hub
        .operator(&["rotate-keys", "--agent-authority", "3"])
        .all();
    assert!(refused(&out, 3) && out.contains(id.as_str()), "{out}");
    assert_eq!(set_of(&hub).entries().len(), 2);
    let store = store_of(&hub.config_path()).await;
    let accepted = RemoteChange::Accepted {
        fingerprint: "f".to_owned(),
        authority: new.clone(),
        address: "127.0.0.1:1".to_owned(),
    };
    assert!(
        store
            .change_remote_instance(&id, "m", 5, &accepted)
            .await
            .unwrap()
    );
    drop(store);
    hub.operator(&["rotate-keys", "--agent-authority", "3"])
        .ok();
    let set = set_of(&hub);
    assert_eq!(set.entries().len(), 1);
    assert_eq!(set.signing().fingerprint(), new);

    // Step 3 again: the instance has not confirmed that it dropped the
    // old authority, and is named for as long as it has not.
    let again = hub.operator(&["rotate-keys", "--agent-authority", "3"]);
    assert!(again.code != 0, "{}", again.all());
    let out = again.all();
    assert!(
        out.contains("not finished") && out.contains(id.as_str()),
        "{out}"
    );
    let store = store_of(&hub.config_path()).await;
    let dropped = RemoteChange::Trusted {
        trusted: vec![new.clone()],
    };
    assert!(
        store
            .change_remote_instance(&id, "m", 5, &dropped)
            .await
            .unwrap()
    );
    drop(store);
    let out = hub
        .operator(&["rotate-keys", "--agent-authority", "3"])
        .all();
    assert!(!out.contains(id.as_str()), "{out}");
    assert_eq!(set_of(&hub).fingerprints(), vec![new]);
}

/// Whoever holds a stolen key is shut out only by an authority made after
/// it was taken: `--compromised` always makes one and keeps no earlier one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn compromised_makes_a_new_authority_and_keeps_no_earlier_one() {
    let hub = offline();
    hub.operator(&["rotate-keys", "--agent-authority", "1"])
        .ok();
    let before = set_of(&hub).fingerprints();
    assert_eq!(before.len(), 2);
    let out = hub.operator(&["rotate-keys", "--compromised"]).ok();
    let set = set_of(&hub);
    assert_eq!(set.entries().len(), 1);
    let now = set.signing().fingerprint().to_owned();
    assert!(!before.contains(&now), "an earlier authority was kept");
    assert!(out.stdout.contains(&now), "{}", out.all());
    for dropped in &before {
        assert!(out.stdout.contains(dropped), "{}", out.all());
    }
    // `--replace` and `--now` alone mean nothing.
    let out = hub.operator(&["rotate-keys", "--replace"]).all();
    assert!(out.contains("--agent-authority"), "{out}");
}

/// With open instances it is all or nothing, and here all: the one new
/// authority, and every open instance recorded as ending, named, for the
/// Hub that starts to delete its pod. No agent of them can be shown clean
/// with the Hub stopped.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn compromised_with_open_instances_records_every_one_as_ending() {
    let hub = offline();
    hub.operator(&["rotate-keys", "--agent-authority", "1"])
        .ok();
    let before = set_of(&hub).fingerprints();
    let (open, stopping, closed) = (InstanceId::new(), InstanceId::new(), InstanceId::new());
    let store = store_of(&hub.config_path()).await;
    let mut r = row(&open);
    // It trusts both, and even has a connection under the newer one: the
    // newer one may have been taken with the older.
    r.trusted.clone_from(&before);
    r.authority = Some(before[1].clone());
    assert!(store.insert_remote_instance(&r).await.unwrap());
    let mut r = row(&stopping);
    r.state = RemoteState::Stopping;
    // Held by another member, at another epoch.
    r.member_id = "another".to_owned();
    r.owner_epoch = 9;
    assert!(store.insert_remote_instance(&r).await.unwrap());
    let mut r = row(&closed);
    r.state = RemoteState::Closed;
    r.reason = Some("backend.stopped".to_owned());
    assert!(store.insert_remote_instance(&r).await.unwrap());
    drop(store);

    let done = hub.operator(&["rotate-keys", "--compromised"]);
    assert!(done.code == 0, "{}", done.all());
    let out = done.all();
    let set = set_of(&hub);
    assert_eq!(set.entries().len(), 1);
    assert!(!before.contains(&set.signing().fingerprint().to_owned()));
    assert!(
        out.contains(open.as_str()) && out.contains(stopping.as_str()),
        "{out}"
    );
    assert!(!out.contains(closed.as_str()), "{out}");
    assert!(out.contains("backend.authority_rotated"), "{out}");

    let store = store_of(&hub.config_path()).await;
    let row = store.remote_instance(&open).await.unwrap().unwrap();
    assert_eq!(row.state, RemoteState::Stopping);
    assert_eq!(row.reason.as_deref(), Some("backend.authority_rotated"));
    let row = store.remote_instance(&stopping).await.unwrap().unwrap();
    assert_eq!(row.state, RemoteState::Stopping);
    let row = store.remote_instance(&closed).await.unwrap().unwrap();
    assert_eq!(row.state, RemoteState::Closed);
    assert_eq!(row.reason.as_deref(), Some("backend.stopped"));
}

/// A rotation that had reached step 2 does not shorten it: the authority
/// that signs since step 2 is dropped with the old one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn compromised_after_step_2_drops_both_authorities_of_the_rotation() {
    let hub = offline();
    hub.operator(&["rotate-keys", "--agent-authority", "1"])
        .ok();
    hub.operator(&["rotate-keys", "--agent-authority", "2"])
        .ok();
    let before = set_of(&hub).fingerprints();
    hub.operator(&["rotate-keys", "--compromised"]).ok();
    let set = set_of(&hub);
    assert_eq!(set.entries().len(), 1);
    assert!(!before.contains(&set.signing().fingerprint().to_owned()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rotate_keys_without_the_flags_still_adds_a_secret_key() {
    let hub = offline();
    // The keys of a Hub that has started once.
    openseat_secrets::Keys::load_or_create(&keys_dir(&hub)).unwrap();
    let out = hub.operator(&["rotate-keys"]).ok();
    assert!(out.stdout.contains("Added key"), "{}", out.all());
    // And beside the authorities' file, which is not a secret key's.
    hub.operator(&["rotate-keys", "--agent-authority", "1"])
        .ok();
    let out = hub.operator(&["rotate-keys"]).ok();
    assert!(out.stdout.contains("Added key"), "{}", out.all());
    assert_eq!(set_of(&hub).entries().len(), 2);
}

/// The file is read back as it was written: the same authorities, the
/// same one signing, and certificates the earlier ones' agents accept.
#[test]
fn the_authorities_are_read_back_as_they_were_written() {
    use openseat_exec::remote::authority::{AuthorityKey, AuthoritySet};
    let dir = tempfile::tempdir().unwrap();
    assert!(agent_authority::load(dir.path()).unwrap().is_none());
    let first = agent_authority::load_or_create(dir.path()).unwrap();
    let again = agent_authority::load_or_create(dir.path()).unwrap();
    assert_eq!(first.fingerprints(), again.fingerprints());
    let set = first.with(AuthorityKey::generate("a second authority").unwrap());
    let second = set.entries()[1].fingerprint().to_owned();
    let set: AuthoritySet = set.signing_with(&second).unwrap();
    agent_authority::save(dir.path(), &set).unwrap();
    let read = agent_authority::load(dir.path()).unwrap().unwrap();
    assert_eq!(read.fingerprints(), set.fingerprints());
    assert_eq!(read.signing().fingerprint(), second);
    assert_eq!(read.pems(), set.pems());
    // A file that is not understood is an error, not a new authority.
    std::fs::write(dir.path().join(agent_authority::FILE), b"{").unwrap();
    assert!(agent_authority::load_or_create(dir.path()).is_err());
}

/// The file holds keys and is read with the checks of a key file: not when
/// others can read it, not through a symbolic link, and not in a
/// directory that others can write to.
#[test]
fn the_file_is_refused_when_others_can_use_it() {
    let dir = tempfile::tempdir().unwrap();
    let set = agent_authority::load_or_create(dir.path()).unwrap();
    let file = dir.path().join(agent_authority::FILE);
    let mode = |m: u32| std::fs::Permissions::from_mode(m);

    std::fs::set_permissions(&file, mode(0o640)).unwrap();
    let Err(err) = agent_authority::load(dir.path()) else {
        panic!("the file was read");
    };
    assert!(err.contains("0640"), "{err}");
    assert!(agent_authority::load_or_create(dir.path()).is_err());
    std::fs::set_permissions(&file, mode(0o600)).unwrap();

    std::fs::set_permissions(dir.path(), mode(0o770)).unwrap();
    let Err(err) = agent_authority::load(dir.path()) else {
        panic!("the file was read");
    };
    assert!(err.contains("0770"), "{err}");
    assert!(agent_authority::save(dir.path(), &set).is_err());
    std::fs::set_permissions(dir.path(), mode(0o700)).unwrap();
    assert!(agent_authority::load(dir.path()).unwrap().is_some());

    let elsewhere = dir.path().join("elsewhere");
    std::fs::rename(&file, &elsewhere).unwrap();
    std::os::unix::fs::symlink(&elsewhere, &file).unwrap();
    let Err(err) = agent_authority::load(dir.path()) else {
        panic!("the file was read");
    };
    assert!(err.contains("symbolic link"), "{err}");
}

/// Many that find no file at the same moment end with one authority: the
/// file is made only where none is, and read again where one is.
#[test]
fn processes_that_make_the_first_authority_at_once_agree_on_one() {
    let dir = tempfile::tempdir().unwrap();
    for round in 0..8 {
        let _ = std::fs::remove_file(dir.path().join(agent_authority::FILE));
        let start = std::sync::Barrier::new(8);
        let made: Vec<Vec<String>> = std::thread::scope(|s| {
            let handles: Vec<_> = (0..8)
                .map(|_| {
                    s.spawn(|| {
                        start.wait();
                        agent_authority::load_or_create(dir.path())
                            .unwrap()
                            .fingerprints()
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        let stored = agent_authority::load(dir.path())
            .unwrap()
            .unwrap()
            .fingerprints();
        for got in &made {
            assert_eq!(got, &stored, "round {round}");
        }
    }
    // Nothing is left beside the file.
    let names: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(names.len(), 1, "{names:?}");
}
