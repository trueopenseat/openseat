//! The claim on an environment's build, the name of its tree, the old
//! trees, and the claim on a writable cache (stage 5, piece 5.2b2; C97,
//! C112(3)).

use super::members::{joined, new_member, rule};
use super::{bundle, deployment, environment, space, user, version};
use crate::model::{
    ClaimEnd, DeploymentState, EnvironmentClaimed, EnvironmentState, JoinRule, Joined,
    MemberActivated, NodeId, SpaceKind,
};
use crate::repo::{Store, StoreError};

const NOW: i64 = super::T0 + 1_000;

/// One member at a time builds an environment; the number of a claim is
/// the row's next one and never comes twice; the claim ends with a tree
/// or is let go; only its holder ends it (C97).
pub async fn a_build_is_claimed_by_one_member_at_a_time<S: Store>(store: &S) {
    let env = environment("0123");
    store.insert_environment(&env).await.unwrap();
    assert_eq!(store.environment_claim(env.id).await.unwrap(), None);
    let (a, b) = (NodeId::new(), NodeId::new());
    assert_eq!(
        store.claim_environment(env.id, &a, NOW).await.unwrap(),
        EnvironmentClaimed::Yes(1)
    );
    // Held: the other is told who holds it, the holder too.
    assert_eq!(
        store.claim_environment(env.id, &b, NOW).await.unwrap(),
        EnvironmentClaimed::Held(a.clone(), 1)
    );
    assert_eq!(
        store.claim_environment(env.id, &a, NOW).await.unwrap(),
        EnvironmentClaimed::Held(a.clone(), 1)
    );
    let claim = store.environment_claim(env.id).await.unwrap().unwrap();
    assert_eq!(claim.held_by, Some((a.clone(), 1)));
    assert_eq!(claim.tree_name("0123"), "0123");
    assert_eq!(
        store.recorded_trees().await.unwrap(),
        vec!["0123".to_owned(), "0123.1".to_owned()]
    );
    assert_eq!(store.claims_of(&a).await.unwrap(), vec![(env.id, 1)]);
    assert_eq!(
        store.held_builds().await.unwrap(),
        vec![(env.id, a.clone(), 1)]
    );
    // Only the holder ends it, and only by its number.
    assert!(matches!(
        store
            .finish_environment_claim(
                env.id,
                &ClaimEnd {
                    number: 1,
                    member: &b,
                    tree: "0123.1",
                    replaced: None,
                    size: None
                },
                NOW
            )
            .await,
        Err(StoreError::Conflict)
    ));
    assert!(matches!(
        store
            .finish_environment_claim(
                env.id,
                &ClaimEnd {
                    number: 2,
                    member: &a,
                    tree: "0123.2",
                    replaced: None,
                    size: None
                },
                NOW
            )
            .await,
        Err(StoreError::Conflict)
    ));
    assert!(
        !store
            .release_environment_claim(env.id, 1, &b, &b, EnvironmentState::Failed, NOW)
            .await
            .unwrap()
    );
    let done = store
        .finish_environment_claim(
            env.id,
            &ClaimEnd {
                number: 1,
                member: &a,
                tree: "0123.1",
                replaced: None,
                size: Some(900),
            },
            NOW,
        )
        .await
        .unwrap();
    assert_eq!(done.state, EnvironmentState::Ready);
    assert_eq!(done.size, Some(900));
    let claim = store.environment_claim(env.id).await.unwrap().unwrap();
    assert_eq!(claim.held_by, None);
    assert_eq!(claim.tree_name("0123"), "0123.1");
    assert_eq!(store.recorded_trees().await.unwrap(), vec!["0123.1"]);
    assert!(store.claims_of(&a).await.unwrap().is_empty());
    // The next claim has the next number; a failed build lets go.
    assert_eq!(
        store.claim_environment(env.id, &b, NOW).await.unwrap(),
        EnvironmentClaimed::Yes(2)
    );
    assert!(
        store
            .release_environment_claim(env.id, 2, &b, &b, EnvironmentState::Failed, NOW + 1)
            .await
            .unwrap()
    );
    assert_eq!(
        store.environment(env.id).await.unwrap().unwrap().state,
        EnvironmentState::Failed
    );
    assert_eq!(
        store.claim_environment(env.id, &a, NOW).await.unwrap(),
        EnvironmentClaimed::Yes(3)
    );
    // The tree of the finished claim is still the row's.
    assert_eq!(
        store
            .environment_claim(env.id)
            .await
            .unwrap()
            .unwrap()
            .tree_name("0123"),
        "0123.1"
    );
    // An environment that is not there cannot be claimed.
    assert!(matches!(
        store
            .claim_environment(environment("ffff").id, &a, NOW)
            .await,
        Err(StoreError::NotFound)
    ));
    // Deleting the environment removes its claim row.
    let row = store.environment(env.id).await.unwrap().unwrap();
    store
        .release_environment_claim(env.id, 3, &a, &a, EnvironmentState::Ready, NOW)
        .await
        .unwrap();
    let row = store.environment(row.id).await.unwrap().unwrap();
    store
        .delete_environment(row.id, row.revision)
        .await
        .unwrap();
    assert_eq!(store.environment_claim(env.id).await.unwrap(), None);
}

/// A rebuild is a build under a new claim: the tree it replaces becomes
/// an old tree, removable once the time has passed and nothing holds
/// it, and the `wanted` number of the spaces that use the environment
/// rises (C97, C73).
pub async fn a_rebuild_leaves_an_old_tree_and_raises_wanted<S: Store>(store: &S) {
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    let mut site = space("site", &ada);
    site.kind = SpaceKind::Service;
    store.insert_space(&site).await.unwrap();
    let env = environment("4567");
    store.insert_environment(&env).await.unwrap();
    let files = bundle(&site, "sha256:aaaa");
    store.insert_bundle(&files).await.unwrap();
    let mut one = version(&files);
    one.environment_id = Some(env.id);
    let one = store.insert_version(&one).await.unwrap();
    let before = store.declare_place(site.id, 0, 1).await.unwrap();
    let a = NodeId::new();
    let EnvironmentClaimed::Yes(first) = store.claim_environment(env.id, &a, NOW).await.unwrap()
    else {
        panic!("the first claim");
    };
    // The first tree replaces none: nothing is old, nothing is raised.
    store
        .finish_environment_claim(
            env.id,
            &ClaimEnd {
                number: first,
                member: &a,
                tree: "4567.1",
                replaced: None,
                size: None,
            },
            NOW,
        )
        .await
        .unwrap();
    assert_eq!(
        store.wanted_of(&[site.id]).await.unwrap(),
        vec![(site.id, before)]
    );
    assert!(
        store
            .removable_old_trees(NOW + 10)
            .await
            .unwrap()
            .is_empty()
    );
    // The rebuild.
    let EnvironmentClaimed::Yes(second) = store.claim_environment(env.id, &a, NOW).await.unwrap()
    else {
        panic!("the second claim");
    };
    assert_eq!(second, 2);
    store
        .finish_environment_claim(
            env.id,
            &ClaimEnd {
                number: second,
                member: &a,
                tree: "4567.2",
                replaced: Some("4567.1"),
                size: None,
            },
            NOW + 5,
        )
        .await
        .unwrap();
    // The rebuild raises nothing: the other spaces keep the tree that is
    // proved until a deployment from the new one has succeeded (C149).
    assert_eq!(
        store.wanted_of(&[site.id]).await.unwrap(),
        vec![(site.id, before)]
    );
    let mut names = store.recorded_trees().await.unwrap();
    names.sort();
    assert_eq!(names, vec!["4567.1", "4567.2"]);
    // The tree that is replaced is the proved one: it is not removable.
    assert!(
        store
            .removable_old_trees(NOW + 60)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        store
            .environment_claim(env.id)
            .await
            .unwrap()
            .unwrap()
            .proved,
        Some("4567.1".to_owned())
    );
    // Another space uses the environment; a deployment of `site` from the
    // new tree succeeds. In that one transaction the tree is proved, and the
    // other space (not `site`) has its `wanted` raised.
    let mut other = space("other", &ada);
    other.kind = SpaceKind::Service;
    store.insert_space(&other).await.unwrap();
    let other_files = bundle(&other, "sha256:bbbb");
    store.insert_bundle(&other_files).await.unwrap();
    let mut other_version = version(&other_files);
    other_version.environment_id = Some(env.id);
    store.insert_version(&other_version).await.unwrap();
    let other_before = store.declare_place(other.id, 0, 1).await.unwrap();
    let queued = deployment(&files, &ada);
    store.lock_space(&queued).await.unwrap();
    let mut done = queued.clone();
    done.state = DeploymentState::Succeeded;
    done.finished_at = Some(NOW + 7);
    done.updated_at = NOW + 7;
    store
        .update_deployment_proving(
            &done,
            DeploymentState::Queued,
            &crate::model::Proves {
                environment: env.id,
                tree: "4567.2",
            },
        )
        .await
        .unwrap();
    assert_eq!(
        store.wanted_of(&[site.id]).await.unwrap(),
        vec![(site.id, before)]
    );
    assert_eq!(
        store.wanted_of(&[other.id]).await.unwrap(),
        vec![(other.id, other_before + 1)]
    );
    assert_eq!(
        store
            .environment_claim(env.id)
            .await
            .unwrap()
            .unwrap()
            .proved,
        Some("4567.2".to_owned())
    );
    // The tree that stopped being the proved one counts from the proof
    // (NOW + 7), not from the rebuild (NOW + 5) that made it old (C150(3)).
    assert!(store.removable_old_trees(NOW + 7).await.unwrap().is_empty());
    let old = store.removable_old_trees(NOW + 8).await.unwrap();
    assert_eq!(old.len(), 1);
    assert_eq!(old[0].name, "4567.1");
    assert_eq!(old[0].environment_id, env.id);
    // An entry of a member that is not ended on a version that uses the
    // environment holds it (C73).
    let owner = joined(store, "alpha").await;
    assert_eq!(
        store.activate_member(&owner.id).await.unwrap(),
        MemberActivated::Yes
    );
    let wanted = store.wanted_of(&[site.id]).await.unwrap()[0].1;
    let asked = crate::model::PlaceClaim {
        short_for_ms: 0,
        node: owner.id.clone(),
        space: site.id,
        version: one.id,
        wanted,
        limits: crate::model::PlaceLimits {
            max: 4,
            min: 1,
            one: false,
        },
        reason: crate::model::ClaimReason::Demand,
        user: None,
    };
    assert_eq!(
        store.claim_place(&asked).await.unwrap(),
        crate::model::Claimed::Yes
    );
    assert!(store.removable_old_trees(NOW + 8).await.unwrap().is_empty());
    store
        .release_place(&owner.id, site.id, one.id, wanted, None)
        .await
        .unwrap();
    assert_eq!(store.removable_old_trees(NOW + 8).await.unwrap().len(), 1);
    store.forget_old_tree("4567.1").await.unwrap();
    assert!(store.removable_old_trees(NOW + 8).await.unwrap().is_empty());
    assert_eq!(store.recorded_trees().await.unwrap(), vec!["4567.2"]);
}

/// A tree is proved by the end of a deployment that succeeded from it, in
/// the same transaction (C149). A first proof, the same tree again, a
/// deployment that does not succeed and a stale write raise or prove
/// nothing.
pub async fn a_proof_is_recorded_with_the_end_of_a_deployment<S: Store>(store: &S) {
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    let site = space("site", &ada);
    store.insert_space(&site).await.unwrap();
    let mate = space("mate", &ada);
    store.insert_space(&mate).await.unwrap();
    let env = environment("6789");
    store.insert_environment(&env).await.unwrap();
    let files = bundle(&site, "sha256:aaaa");
    store.insert_bundle(&files).await.unwrap();
    let mut one = version(&files);
    one.environment_id = Some(env.id);
    store.insert_version(&one).await.unwrap();
    let mate_files = bundle(&mate, "sha256:bbbb");
    store.insert_bundle(&mate_files).await.unwrap();
    let mut two = version(&mate_files);
    two.environment_id = Some(env.id);
    store.insert_version(&two).await.unwrap();
    let wanted = store.declare_place(mate.id, 0, 1).await.unwrap();
    let a = NodeId::new();
    let EnvironmentClaimed::Yes(first) = store.claim_environment(env.id, &a, NOW).await.unwrap()
    else {
        panic!("the claim");
    };
    store
        .finish_environment_claim(
            env.id,
            &ClaimEnd {
                number: first,
                member: &a,
                tree: "6789.1",
                replaced: None,
                size: None,
            },
            NOW,
        )
        .await
        .unwrap();
    let proved = async || {
        store
            .environment_claim(env.id)
            .await
            .unwrap()
            .unwrap()
            .proved
    };
    assert_eq!(proved().await, None);
    let proves = |tree| crate::model::Proves {
        environment: env.id,
        tree,
    };
    // A deployment that fails proves nothing.
    let failed_one = deployment(&files, &ada);
    store.lock_space(&failed_one).await.unwrap();
    let mut failed = failed_one.clone();
    failed.state = DeploymentState::Failed;
    failed.updated_at = NOW + 1;
    store
        .update_deployment_proving(&failed, DeploymentState::Queued, &proves("6789.1"))
        .await
        .unwrap();
    assert_eq!(proved().await, None);
    // The first proof records the tree and raises nothing.
    let queued = deployment(&files, &ada);
    store.lock_space(&queued).await.unwrap();
    let mut done = queued.clone();
    done.state = DeploymentState::Succeeded;
    done.updated_at = NOW + 2;
    let stored = store
        .update_deployment_proving(&done, DeploymentState::Queued, &proves("6789.1"))
        .await
        .unwrap();
    assert_eq!(stored.state, DeploymentState::Succeeded);
    assert_eq!(proved().await, Some("6789.1".to_owned()));
    assert_eq!(
        store.wanted_of(&[mate.id]).await.unwrap(),
        vec![(mate.id, wanted)]
    );
    // A stale write is a conflict and changes nothing.
    assert!(matches!(
        store
            .update_deployment_proving(&done, DeploymentState::Queued, &proves("6789.2"))
            .await,
        Err(StoreError::Conflict)
    ));
    assert_eq!(proved().await, Some("6789.1".to_owned()));
    // The same tree proved again raises nothing.
    let again = deployment(&files, &ada);
    store.lock_space(&again).await.unwrap();
    let mut again_done = again.clone();
    again_done.state = DeploymentState::Succeeded;
    again_done.updated_at = NOW + 3;
    store
        .update_deployment_proving(&again_done, DeploymentState::Queued, &proves("6789.1"))
        .await
        .unwrap();
    assert_eq!(
        store.wanted_of(&[mate.id]).await.unwrap(),
        vec![(mate.id, wanted)]
    );
}

/// A proof never goes back (C150(1)): a deployment that ran from an older
/// tree and ends after a newer tree was proved writes its end alone, and
/// raises nobody's minimum. A tree older than the current one but newer
/// than the proved one still proves.
pub async fn a_proof_never_goes_back<S: Store>(store: &S) {
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    let site = space("site", &ada);
    store.insert_space(&site).await.unwrap();
    let mate = space("mate", &ada);
    store.insert_space(&mate).await.unwrap();
    let env = environment("7890");
    store.insert_environment(&env).await.unwrap();
    let files = bundle(&site, "sha256:aaaa");
    store.insert_bundle(&files).await.unwrap();
    let mut one = version(&files);
    one.environment_id = Some(env.id);
    store.insert_version(&one).await.unwrap();
    let mate_files = bundle(&mate, "sha256:bbbb");
    store.insert_bundle(&mate_files).await.unwrap();
    let mut two = version(&mate_files);
    two.environment_id = Some(env.id);
    store.insert_version(&two).await.unwrap();
    let wanted = store.declare_place(mate.id, 0, 1).await.unwrap();
    let a = NodeId::new();
    let build = async |tree: &str, replaced: Option<&str>| {
        let EnvironmentClaimed::Yes(number) =
            store.claim_environment(env.id, &a, NOW).await.unwrap()
        else {
            panic!("the claim");
        };
        store
            .finish_environment_claim(
                env.id,
                &ClaimEnd {
                    number,
                    member: &a,
                    tree,
                    replaced,
                    size: None,
                },
                NOW,
            )
            .await
            .unwrap();
    };
    let proved = async || {
        store
            .environment_claim(env.id)
            .await
            .unwrap()
            .unwrap()
            .proved
    };
    // Each end is of a deployment of `site`; the one before it is over, so
    // none waits for another's end.
    let mut at = NOW + 10;
    let mut end = async |tree: &str| {
        at += 1;
        let owner = deployment(&files, &ada);
        store.lock_space(&owner).await.unwrap();
        let mut done = owner.clone();
        done.state = DeploymentState::Succeeded;
        done.updated_at = at;
        done.finished_at = Some(at);
        store
            .update_deployment_proving(
                &done,
                DeploymentState::Queued,
                &crate::model::Proves {
                    environment: env.id,
                    tree,
                },
            )
            .await
            .unwrap()
    };
    build("7890.1", None).await;
    build("7890.2", Some("7890.1")).await;
    build("7890.3", Some("7890.2")).await;
    assert_eq!(proved().await, Some("7890.1".to_owned()));
    // The deployment from the current tree proves it and raises `mate`.
    end("7890.3").await;
    assert_eq!(proved().await, Some("7890.3".to_owned()));
    assert_eq!(
        store.wanted_of(&[mate.id]).await.unwrap(),
        vec![(mate.id, wanted + 1)]
    );
    // The deployment that ran from `.2` ends later: its end is written, the
    // proof stays and nobody is raised.
    let ended = end("7890.2").await;
    assert_eq!(ended.state, DeploymentState::Succeeded);
    assert_eq!(proved().await, Some("7890.3".to_owned()));
    assert_eq!(
        store.wanted_of(&[mate.id]).await.unwrap(),
        vec![(mate.id, wanted + 1)]
    );
    // A tree that is not the current one but has a greater number than the
    // proved one proves.
    build("7890.4", Some("7890.3")).await;
    build("7890.5", Some("7890.4")).await;
    end("7890.4").await;
    assert_eq!(proved().await, Some("7890.4".to_owned()));
    assert_eq!(
        store.wanted_of(&[mate.id]).await.unwrap(),
        vec![(mate.id, wanted + 2)]
    );
    // The same tree again changes nothing.
    end("7890.4").await;
    assert_eq!(
        store.wanted_of(&[mate.id]).await.unwrap(),
        vec![(mate.id, wanted + 2)]
    );
}

/// The proof raises the minimum of the spaces that use the environment
/// except one that has a deployment under way: the candidate of that
/// deployment was numbered with the old minimum (C150(5)).
pub async fn a_proof_raises_no_space_with_a_deployment_under_way<S: Store>(store: &S) {
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    let env = environment("8901");
    store.insert_environment(&env).await.unwrap();
    let mut spaces = Vec::new();
    for name in ["site", "busy", "idle"] {
        let one = space(name, &ada);
        store.insert_space(&one).await.unwrap();
        let files = bundle(&one, "sha256:aaaa");
        store.insert_bundle(&files).await.unwrap();
        let mut made = version(&files);
        made.environment_id = Some(env.id);
        store.insert_version(&made).await.unwrap();
        let wanted = store.declare_place(one.id, 0, 1).await.unwrap();
        spaces.push((one, files, wanted));
    }
    let a = NodeId::new();
    for (tree, replaced) in [("8901.1", None), ("8901.2", Some("8901.1"))] {
        let EnvironmentClaimed::Yes(number) =
            store.claim_environment(env.id, &a, NOW).await.unwrap()
        else {
            panic!("the claim");
        };
        store
            .finish_environment_claim(
                env.id,
                &ClaimEnd {
                    number,
                    member: &a,
                    tree,
                    replaced,
                    size: None,
                },
                NOW,
            )
            .await
            .unwrap();
    }
    // `busy` has a deployment that is not over.
    let under_way = deployment(&spaces[1].1, &ada);
    store.lock_space(&under_way).await.unwrap();
    let owner = deployment(&spaces[0].1, &ada);
    store.lock_space(&owner).await.unwrap();
    let mut done = owner.clone();
    done.state = DeploymentState::Succeeded;
    done.updated_at = NOW + 3;
    done.finished_at = Some(NOW + 3);
    store
        .update_deployment_proving(
            &done,
            DeploymentState::Queued,
            &crate::model::Proves {
                environment: env.id,
                tree: "8901.2",
            },
        )
        .await
        .unwrap();
    let ids: Vec<_> = spaces.iter().map(|(one, ..)| one.id).collect();
    let after = store.wanted_of(&ids).await.unwrap();
    let wanted_of = |id| after.iter().find(|row| row.0 == id).unwrap().1;
    assert_eq!(wanted_of(spaces[0].0.id), spaces[0].2, "the deployer");
    assert_eq!(wanted_of(spaces[1].0.id), spaces[1].2, "under way");
    assert_eq!(wanted_of(spaces[2].0.id), spaces[2].2 + 1, "idle");
}

/// The tree a build replaces is the one the row records when the claim
/// ends, read by the store and not taken from the caller: a tree another
/// member finished between the caller's read and its claim is not lost
/// (C145). A name an earlier row of the same key left as old is forgotten
/// when a tree of that name is recorded (C145).
pub async fn a_build_replaces_the_tree_the_row_records_when_it_ends<S: Store>(store: &S) {
    let env = environment("5678");
    store.insert_environment(&env).await.unwrap();
    let (a, b) = (NodeId::new(), NodeId::new());
    let finish = async |member: &NodeId, number: i64, tree: &str, replaced: Option<&str>| {
        store
            .finish_environment_claim(
                env.id,
                &ClaimEnd {
                    number,
                    member,
                    tree,
                    replaced,
                    size: None,
                },
                NOW + number,
            )
            .await
            .unwrap();
    };
    let claim =
        async |member: &NodeId| match store.claim_environment(env.id, member, NOW).await.unwrap() {
            EnvironmentClaimed::Yes(number) => number,
            other => panic!("not claimed: {other:?}"),
        };
    let one = claim(&a).await;
    finish(&a, one, "5678.1", None).await;
    // The member that will build next read the row when it recorded
    // "5678.1"; another member rebuilds before its claim.
    let two = claim(&b).await;
    finish(&b, two, "5678.2", Some("5678.1")).await;
    let three = claim(&a).await;
    // The stale name is not what is replaced: the row's tree is.
    finish(&a, three, "5678.3", Some("5678.1")).await;
    let mut old: Vec<String> = store
        .removable_old_trees(NOW + 100)
        .await
        .unwrap()
        .into_iter()
        .map(|tree| tree.name)
        .collect();
    old.sort();
    // "5678.1" is the tree that is proved (nothing was proved after it): it
    // is held, not removable (C149).
    assert_eq!(old, vec!["5678.2"]);
    // A row that is not ready but records a tree: the tree is replaced
    // when the caller names none.
    let four = claim(&b).await;
    assert!(
        store
            .release_environment_claim(env.id, four, &b, &b, EnvironmentState::Failed, NOW)
            .await
            .unwrap()
    );
    let five = claim(&b).await;
    finish(&b, five, "5678.5", None).await;
    let mut old: Vec<String> = store
        .removable_old_trees(NOW + 100)
        .await
        .unwrap()
        .into_iter()
        .map(|tree| tree.name)
        .collect();
    old.sort();
    assert_eq!(old, vec!["5678.2", "5678.3"]);
    // A number that comes again for a new row of the key: its name was
    // old under the earlier row, and is the tree's own now.
    let again = environment("9abc");
    store.insert_environment(&again).await.unwrap();
    let first = match store.claim_environment(again.id, &a, NOW).await.unwrap() {
        EnvironmentClaimed::Yes(number) => number,
        other => panic!("not claimed: {other:?}"),
    };
    store
        .finish_environment_claim(
            again.id,
            &ClaimEnd {
                number: first,
                member: &a,
                tree: "9abc.1",
                replaced: None,
                size: None,
            },
            NOW,
        )
        .await
        .unwrap();
    let second = match store.claim_environment(again.id, &a, NOW).await.unwrap() {
        EnvironmentClaimed::Yes(number) => number,
        other => panic!("not claimed: {other:?}"),
    };
    store
        .finish_environment_claim(
            again.id,
            &ClaimEnd {
                number: second,
                member: &a,
                tree: "9abc.2",
                replaced: Some("9abc.1"),
                size: None,
            },
            NOW,
        )
        .await
        .unwrap();
    // The tree a rebuild replaces is the one that is proved until a newer
    // one is: it is held (C149). A deployment that ran from the new tree
    // and succeeded proves it, and the old name is old after its grace.
    assert!(
        !store
            .removable_old_trees(NOW + 100)
            .await
            .unwrap()
            .iter()
            .any(|tree| tree.name == "9abc.1")
    );
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    let site = space("site", &ada);
    store.insert_space(&site).await.unwrap();
    let files = bundle(&site, "sha256:aaaa");
    store.insert_bundle(&files).await.unwrap();
    let queued = deployment(&files, &ada);
    store.lock_space(&queued).await.unwrap();
    let mut done = queued.clone();
    done.state = DeploymentState::Succeeded;
    done.updated_at = NOW + 20;
    done.finished_at = Some(NOW + 20);
    store
        .update_deployment_proving(
            &done,
            DeploymentState::Queued,
            &crate::model::Proves {
                environment: again.id,
                tree: "9abc.2",
            },
        )
        .await
        .unwrap();
    assert!(
        store
            .removable_old_trees(NOW + 100)
            .await
            .unwrap()
            .iter()
            .any(|tree| tree.name == "9abc.1")
    );
    // The row is deleted and a new row of the same key is claimed: its
    // first tree has the old name again.
    let revision = store.environment(again.id).await.unwrap().unwrap().revision;
    store.delete_environment(again.id, revision).await.unwrap();
    let new_row = environment("9abc");
    store.insert_environment(&new_row).await.unwrap();
    let first = match store.claim_environment(new_row.id, &a, NOW).await.unwrap() {
        EnvironmentClaimed::Yes(number) => number,
        other => panic!("not claimed: {other:?}"),
    };
    assert_eq!(first, 1, "the numbers of a new row start again");
    store
        .finish_environment_claim(
            new_row.id,
            &ClaimEnd {
                number: first,
                member: &a,
                tree: "9abc.1",
                replaced: None,
                size: None,
            },
            NOW,
        )
        .await
        .unwrap();
    assert!(
        !store
            .removable_old_trees(NOW + 100)
            .await
            .unwrap()
            .iter()
            .any(|tree| tree.name == "9abc.1"),
        "the tree the new row records is not an old tree"
    );
}

/// A writable cache has one claim; the claim of a member is its own to
/// let go (C97).
pub async fn a_cache_has_one_claim<S: Store>(store: &S) {
    let (a, b) = (NodeId::new(), NodeId::new());
    let first = store.claim_cache("uv", &a, NOW).await.unwrap().unwrap();
    assert_eq!((first.cache.as_str(), &first.claimed_by), ("uv", &a));
    let held = store
        .claim_cache("uv", &b, NOW + 1)
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(held.claimed_by, a);
    assert_eq!(held.claimed_at, NOW);
    assert_eq!(store.cache_claim("uv").await.unwrap(), Some(held));
    assert!(!store.release_cache("uv", &b).await.unwrap());
    assert!(store.release_cache("uv", &a).await.unwrap());
    assert_eq!(store.cache_claim("uv").await.unwrap(), None);
    assert!(store.claim_cache("uv", &b, NOW + 2).await.unwrap().is_ok());
}

/// The succession gives a member's claims to its successor (C97).
pub async fn the_succession_moves_the_claims<S: Store>(store: &S) {
    let earlier = joined(store, "alpha").await;
    let env = environment("89ab");
    store.insert_environment(&env).await.unwrap();
    assert_eq!(
        store
            .claim_environment(env.id, &earlier.id, NOW)
            .await
            .unwrap(),
        EnvironmentClaimed::Yes(1)
    );
    let mut new = new_member("alpha");
    new.host.pid = 4712;
    let succeeding = JoinRule {
        succeeds: Some(earlier.id.clone()),
        ..rule()
    };
    let Joined::Member(successor) = store.join_member(&new, &succeeding).await.unwrap() else {
        panic!("the successor joins");
    };
    assert_eq!(
        store
            .environment_claim(env.id)
            .await
            .unwrap()
            .unwrap()
            .held_by,
        Some((successor.id.clone(), 1))
    );
    assert_eq!(
        store.claims_of(&successor.id).await.unwrap(),
        vec![(env.id, 1)]
    );
    assert!(store.claims_of(&earlier.id).await.unwrap().is_empty());
    // A cache's claim is never moved or let go by it (C112(3)).
    assert!(
        store
            .claim_cache("uv", &earlier.id, NOW)
            .await
            .unwrap()
            .is_ok()
    );
    assert_eq!(
        store.cache_claim("uv").await.unwrap().unwrap().claimed_by,
        earlier.id
    );
}

/// Where several members are at once: the cleaning of a member lets go
/// of its claims on builds and leaves a cache's claim.
pub async fn a_cleaned_member_lets_go_of_its_claims<S: Store>(store: &S) {
    let alpha = joined(store, "alpha").await;
    store.activate_member(&alpha.id).await.unwrap();
    let beta = joined(store, "beta").await;
    let env = environment("cdef");
    store.insert_environment(&env).await.unwrap();
    assert_eq!(
        store
            .claim_environment(env.id, &beta.id, NOW)
            .await
            .unwrap(),
        EnvironmentClaimed::Yes(1)
    );
    assert!(
        store
            .claim_cache("uv", &beta.id, NOW)
            .await
            .unwrap()
            .is_ok()
    );
    assert!(store.leave_member(&beta.id, true).await.unwrap());
    let janitor = match store
        .hold_lease("janitor", &alpha.id, std::time::Duration::from_secs(60))
        .await
        .unwrap()
    {
        crate::model::Leased::Held(held) => held,
        other => panic!("the janitor's lease was not given: {other:?}"),
    };
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    store
        .clean_member(&beta.id, &janitor)
        .await
        .unwrap()
        .expect("the member is cleaned");
    assert!(store.claims_of(&beta.id).await.unwrap().is_empty());
    // The next claim has the next number.
    assert_eq!(
        store
            .claim_environment(env.id, &alpha.id, NOW)
            .await
            .unwrap(),
        EnvironmentClaimed::Yes(2)
    );
    assert_eq!(
        store.cache_claim("uv").await.unwrap().unwrap().claimed_by,
        beta.id
    );
}

/// A claim is let go by another member only when its holder is ended
/// (C147(3)): a member that joined after a start's snapshot and builds
/// keeps its claim.
pub async fn a_claim_of_a_living_member_is_not_let_go_by_another<S: Store>(store: &S) {
    let alpha = joined(store, "alpha").await;
    store.activate_member(&alpha.id).await.unwrap();
    let beta = joined(store, "beta").await;
    super::members::confirmed(store).await;
    store.activate_member(&beta.id).await.unwrap();
    let env = environment("abab");
    store.insert_environment(&env).await.unwrap();
    assert_eq!(
        store
            .claim_environment(env.id, &beta.id, NOW)
            .await
            .unwrap(),
        EnvironmentClaimed::Yes(1)
    );
    // Beta lives: alpha cannot let its claim go.
    assert!(
        !store
            .release_environment_claim(
                env.id,
                1,
                &beta.id,
                &alpha.id,
                EnvironmentState::Failed,
                NOW
            )
            .await
            .unwrap()
    );
    assert_eq!(store.claims_of(&beta.id).await.unwrap(), vec![(env.id, 1)]);
    // Beta ended: it can.
    assert!(store.leave_member(&beta.id, true).await.unwrap());
    assert!(
        store
            .release_environment_claim(
                env.id,
                1,
                &beta.id,
                &alpha.id,
                EnvironmentState::Failed,
                NOW
            )
            .await
            .unwrap()
    );
    assert!(store.claims_of(&beta.id).await.unwrap().is_empty());
    // The holder lets go of its own claim while it lives.
    assert_eq!(
        store
            .claim_environment(env.id, &alpha.id, NOW)
            .await
            .unwrap(),
        EnvironmentClaimed::Yes(2)
    );
    assert!(
        store
            .release_environment_claim(
                env.id,
                2,
                &alpha.id,
                &alpha.id,
                EnvironmentState::Failed,
                NOW
            )
            .await
            .unwrap()
    );
}
