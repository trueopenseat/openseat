//! `openseat-hub rotate-keys --agent-authority STEP` and `--compromised`
//! (stage 6, piece 6.1-B; C27, C51): the steps are allowed by what the
//! database records of each open remote instance, and change the set of
//! authorities among the Hub's keys.

mod common;

use common::*;
use openseat_hub::agent_authority;
use openseat_store::repo::RemoteRepo;
use openseat_types::id::{InstanceId, SpaceId, VersionId};
use openseat_types::remote::{RemoteInstance, RemoteKind, RemoteState};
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
    r.trusted = vec![old.clone(), new.clone()];
    r.owner_epoch = 5;
    assert!(store.update_remote_instance(&r).await.unwrap());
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
    r.authority = Some(new.clone());
    assert!(store.update_remote_instance(&r).await.unwrap());
    drop(store);
    hub.operator(&["rotate-keys", "--agent-authority", "3"])
        .ok();
    let set = set_of(&hub);
    assert_eq!(set.entries().len(), 1);
    assert_eq!(set.signing().fingerprint(), new);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn compromised_makes_a_new_authority_and_drops_the_old_when_nothing_is_open() {
    let hub = offline();
    hub.operator(&["rotate-keys", "--agent-authority", "1"])
        .ok();
    let before = set_of(&hub).entries()[0].fingerprint().to_owned();
    let out = hub.operator(&["rotate-keys", "--compromised"]).ok();
    assert!(out.stdout.contains("Step 3"), "{}", out.all());
    let set = set_of(&hub);
    assert_eq!(set.entries().len(), 1);
    assert_ne!(set.signing().fingerprint(), before);
    // `--replace` and `--now` alone mean nothing.
    let out = hub.operator(&["rotate-keys", "--replace"]).all();
    assert!(out.contains("--agent-authority"), "{out}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn compromised_with_open_instances_needs_the_cluster_to_restart_them() {
    let hub = offline();
    hub.operator(&["rotate-keys", "--agent-authority", "1"])
        .ok();
    let id = InstanceId::new();
    let store = store_of(&hub.config_path()).await;
    assert!(store.insert_remote_instance(&row(&id)).await.unwrap());
    drop(store);
    let before = set_of(&hub);
    let out = hub.operator(&["rotate-keys", "--compromised"]).all();
    assert!(
        out.contains(id.as_str()) && out.contains("no cluster client"),
        "{out}"
    );
    // The steps that were allowed are kept, as a step run again would
    // find them.
    assert!(set_of(&hub).entries().len() >= before.entries().len());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn compromised_after_step_2_drops_the_old_authority_and_keeps_the_new_one() {
    let hub = offline();
    hub.operator(&["rotate-keys", "--agent-authority", "1"])
        .ok();
    hub.operator(&["rotate-keys", "--agent-authority", "2"])
        .ok();
    let new = set_of(&hub).signing().fingerprint().to_owned();
    let out = hub.operator(&["rotate-keys", "--compromised"]).ok();
    assert!(!out.stdout.contains("Step 1"), "{}", out.all());
    let set = set_of(&hub);
    assert_eq!(set.entries().len(), 1);
    assert_eq!(set.signing().fingerprint(), new);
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
