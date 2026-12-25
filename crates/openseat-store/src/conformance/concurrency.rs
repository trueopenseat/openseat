//! Cases with more than one writer.

use super::{T0, alias, auth_code, bundle, deployment, device_code, session, space, user, version};
use crate::model::{
    AddressAdded, AttemptPolicy, DeploymentState, DevicePoll, LoginAttempt, LoginReservation,
    LoginReservations, SecretChange,
};
use crate::repo::{ForeignBundleRepo, Store, StoreError};
use openseat_types::event::Event;
use openseat_types::id::{DeploymentId, SpaceId, UserId};
use std::future::Future;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

const WRITERS: usize = 16;

/// The most rounds a race runs.
const ROUNDS: usize = 200;
/// The fewest rounds a race runs, however slow the database.
const MIN_ROUNDS: usize = 50;
/// After this long a race starts no more rounds, once it has run
/// [`MIN_ROUNDS`].
const RACE_TIME: Duration = Duration::from_millis(1500);
/// The same for the races added in stage 5 after the first review, so
/// that the suite stays short: they still run [`MIN_ROUNDS`] at least.
const SHORT_RACE_TIME: Duration = Duration::from_millis(500);
/// The longest [`at_once`] waits for its racers. A store that deadlocks,
/// or waits for a connection for ever, then fails the case.
const RACERS_TIME: Duration = Duration::from_secs(60);

/// The rounds of a race: [`ROUNDS`] of them, or fewer when they take
/// longer than [`RACE_TIME`], but never fewer than [`MIN_ROUNDS`].
pub(crate) struct Rounds {
    started: Instant,
    done: usize,
    time: Duration,
}

impl Rounds {
    pub(crate) fn new() -> Rounds {
        Rounds {
            started: Instant::now(),
            done: 0,
            time: RACE_TIME,
        }
    }

    /// As [`Rounds::new`], within [`SHORT_RACE_TIME`].
    pub(crate) fn short() -> Rounds {
        Rounds {
            time: SHORT_RACE_TIME,
            ..Rounds::new()
        }
    }
}

impl Iterator for Rounds {
    type Item = usize;

    fn next(&mut self) -> Option<usize> {
        let late = self.done >= MIN_ROUNDS && self.started.elapsed() > self.time;
        if self.done >= ROUNDS || late {
            return None;
        }
        self.done += 1;
        Some(self.done - 1)
    }
}

/// Runs `racer(n)` for every `n` below `tasks`, each on a task of its own,
/// all let go at the same moment. Returns the results in the order of `n`.
/// A racer's panic is the caller's, with its message. Racers that have
/// not finished after [`RACERS_TIME`] fail the case.
pub(crate) async fn at_once<T, F, Fut>(tasks: usize, racer: F) -> Vec<T>
where
    F: Fn(usize) -> Fut,
    Fut: Future<Output = T> + Send + 'static,
    T: Send + 'static,
{
    let gate = Arc::new(tokio::sync::Barrier::new(tasks));
    let mut running = Vec::with_capacity(tasks);
    for n in 0..tasks {
        let gate = Arc::clone(&gate);
        let race = racer(n);
        running.push(tokio::spawn(async move {
            gate.wait().await;
            race.await
        }));
    }
    let aborts: Vec<_> = running.iter().map(|task| task.abort_handle()).collect();
    let finished = tokio::time::timeout(RACERS_TIME, async move {
        let mut results = Vec::with_capacity(tasks);
        for task in running {
            match task.await {
                Ok(result) => results.push(result),
                Err(e) if e.is_panic() => std::panic::resume_unwind(e.into_panic()),
                Err(e) => panic!("a racer did not finish: {e}"),
            }
        }
        results
    })
    .await;
    match finished {
        Ok(results) => results,
        Err(_) => {
            for abort in aborts {
                abort.abort();
            }
            panic!(
                "racers still running after {} s: a deadlock, or a wait without end",
                RACERS_TIME.as_secs()
            )
        }
    }
}

/// Many holders claim one free lease at once. Exactly one gets it.
pub async fn one_lease_two_holders<S: Store + Clone + 'static>(store: &S) {
    let mut claims = Vec::new();
    for n in 0..WRITERS {
        let store = store.clone();
        claims.push(tokio::spawn(async move {
            store
                .acquire_lease("deploy", &format!("node-{n}"), 60_000, T0)
                .await
                .unwrap()
        }));
    }
    let mut granted = Vec::new();
    for claim in claims {
        if let Some(lease) = claim.await.unwrap() {
            granted.push(lease);
        }
    }
    assert_eq!(granted.len(), 1, "exactly one holder gets the lease");
    assert_eq!(granted[0].fencing, 1);
}

/// Many writers update one row from the same revision. Exactly one succeeds
/// and the others get a conflict.
pub async fn one_row_two_writers<S: Store + Clone + 'static>(store: &S) {
    let row = user("shared");
    store.insert_user(&row).await.unwrap();
    let mut writes = Vec::new();
    for n in 0..WRITERS {
        let store = store.clone();
        let mut mine = row.clone();
        mine.email = Some(format!("writer-{n}@example.org"));
        writes.push(tokio::spawn(async move { store.update_user(&mine).await }));
    }
    let mut won = Vec::new();
    for write in writes {
        match write.await.unwrap() {
            Ok(stored) => won.push(stored),
            Err(e) => assert_eq!(e, StoreError::Conflict),
        }
    }
    assert_eq!(won.len(), 1, "exactly one writer succeeds");
    assert_eq!(store.user(row.id).await.unwrap(), Some(won.remove(0)));
}

/// Many writers each read, change and write one row, retrying on conflict.
/// No change is lost.
pub async fn a_retry_after_a_conflict_succeeds<S: Store + Clone + 'static>(store: &S) {
    let mut row = user("counter");
    row.otp_expires_at = Some(0);
    store.insert_user(&row).await.unwrap();
    let mut writers = Vec::new();
    for _ in 0..WRITERS {
        let store = store.clone();
        let id = row.id;
        writers.push(tokio::spawn(async move {
            loop {
                let mut current = store.user(id).await.unwrap().unwrap();
                current.otp_expires_at = Some(current.otp_expires_at.unwrap() + 1);
                match store.update_user(&current).await {
                    Ok(_) => return,
                    Err(StoreError::Conflict) => tokio::task::yield_now().await,
                    Err(other) => panic!("unexpected error: {other}"),
                }
            }
        }));
    }
    for writer in writers {
        writer.await.unwrap();
    }
    let end = store.user(row.id).await.unwrap().unwrap();
    assert_eq!(end.otp_expires_at, Some(WRITERS as i64));
    assert_eq!(end.revision, 1 + WRITERS as i64);
}

/// A caller that does not know whether its write arrived sends it again.
pub async fn a_write_repeated_after_an_unknown_outcome<S: Store>(store: &S) {
    let row = user("repeat");
    store.insert_user(&row).await.unwrap();
    // The same insert again succeeds and stores nothing new.
    store.insert_user(&row).await.unwrap();
    assert_eq!(store.list_users().await.unwrap().len(), 1);

    // The same id with other content is not the same write.
    let mut other = row.clone();
    other.email = Some("other@example.org".to_owned());
    assert_eq!(store.insert_user(&other).await, Err(StoreError::Conflict));

    // An update that arrived is not applied twice: the second gets a
    // conflict, and the caller reads the row to see that its change is in.
    let mut change = row.clone();
    change.disabled = true;
    let stored = store.update_user(&change).await.unwrap();
    assert_eq!(store.update_user(&change).await, Err(StoreError::Conflict));
    assert_eq!(store.user(row.id).await.unwrap(), Some(stored));
}

/// Many deployments to one space start at once. Exactly one gets the
/// space's lock, and the others are told that one is in progress.
pub async fn two_deployments_to_one_space<S: Store + Clone + 'static>(store: &S) {
    let owner = user("owner");
    store.insert_user(&owner).await.unwrap();
    let sales = space("sales", &owner);
    store.insert_space(&sales).await.unwrap();
    let files = bundle(&sales, "sha256:aaaa");
    store.insert_bundle(&files).await.unwrap();

    for round in 0..3 {
        let mut attempts = Vec::new();
        for _ in 0..WRITERS {
            let store = store.clone();
            let mine = deployment(&files, &owner);
            attempts.push(tokio::spawn(async move {
                store.lock_space(&mine).await.map(|()| mine)
            }));
        }
        let mut won = Vec::new();
        for attempt in attempts {
            match attempt.await.unwrap() {
                Ok(deployment) => won.push(deployment),
                Err(e) => assert_eq!(e, StoreError::InProgress),
            }
        }
        assert_eq!(won.len(), 1, "exactly one deployment starts");
        let unfinished = store.list_unfinished_deployments().await.unwrap();
        assert_eq!(unfinished, won);
        assert_eq!(
            store
                .list_deployments(sales.id, None, 100)
                .await
                .unwrap()
                .len(),
            round + 1,
            "the refused deployments are not stored"
        );
        // Ending it frees the lock for the next round.
        let mut over = won.remove(0);
        over.state = DeploymentState::Failed;
        store
            .update_deployment(&over, DeploymentState::Queued)
            .await
            .unwrap();

        // The event of its end is stored once, whoever writes it and
        // however many at once (stage 5, C130(2)): the deployment is the
        // key, and each writer's event has an id of its own.
        assert!(!failure_stored(store, over.id).await);
        // A text that names the deployment is not the key, and neither
        // is an event of another kind or of another space.
        let named = serde_json::json!({ "deployment": over.id.to_string() });
        let quoted = format!("\"deployment\":\"{}\"", over.id);
        store
            .insert_events(&[
                Event::new("deployment.failed", T0)
                    .space(sales.id)
                    .detail(serde_json::json!({ "message": quoted })),
                Event::new("deployment.queued", T0)
                    .space(sales.id)
                    .detail(named.clone()),
                Event::new("deployment.failed", T0)
                    .space(SpaceId::new())
                    .detail(named.clone()),
            ])
            .await
            .unwrap();
        assert!(!failure_stored(store, over.id).await);
        let mut writers = Vec::new();
        for n in 0..WRITERS {
            let store = store.clone();
            let detail = serde_json::json!({ "deployment": over.id.to_string(), "n": n });
            writers.push(tokio::spawn(async move {
                let event = Event::new("deployment.failed", T0).detail(detail);
                (
                    store.insert_end_event(over.id, &event).await.unwrap(),
                    event,
                )
            }));
        }
        let mut stored = Vec::new();
        for writer in writers {
            let (took, event) = writer.await.unwrap();
            if took {
                stored.push(event);
            }
        }
        assert_eq!(stored.len(), 1, "exactly one event of the end is stored");
        assert!(failure_stored(store, over.id).await);
        // It is stored under its own id, with the space of the row.
        let newest = store.list_events(Some(sales.id), None, 1).await.unwrap();
        assert_eq!(newest[0].id, stored[0].id);
        assert_eq!(newest[0].detail, stored[0].detail);
        // The kind is part of the key: an end of another kind is
        // another event, and is stored once as well.
        let late = Event::new("deployment.succeeded", T0).detail(named);
        assert!(
            !store
                .end_event_stored(over.id, "deployment.succeeded")
                .await
                .unwrap()
        );
        assert!(store.insert_end_event(over.id, &late).await.unwrap());
        assert!(!store.insert_end_event(over.id, &late).await.unwrap());
    }
    // A deployment that has no row gets no event.
    let nobody = DeploymentId::new();
    let event = Event::new("deployment.failed", T0)
        .detail(serde_json::json!({ "deployment": nobody.to_string() }));
    assert!(!store.insert_end_event(nobody, &event).await.unwrap());
    assert!(!failure_stored(store, nobody).await);
}

/// Whether the event `deployment.failed` of the deployment is stored.
async fn failure_stored<S: Store>(store: &S, deployment: DeploymentId) -> bool {
    store
        .end_event_stored(deployment, "deployment.failed")
        .await
        .unwrap()
}

/// Many callers present one code at once. Exactly one gets it.
pub async fn one_code_used_twice<S: Store + Clone + 'static>(store: &S) {
    let owner = user("owner");
    store.insert_user(&owner).await.unwrap();
    let sales = space("sales", &owner);
    store.insert_space(&sales).await.unwrap();
    let signed_in = session(&owner, "s-1");
    store.insert_session(&signed_in).await.unwrap();
    let code = auth_code(&signed_in, &sales, "code-1");
    store.insert_auth_code(&code).await.unwrap();

    let mut uses = Vec::new();
    for n in 0..WRITERS {
        let store = store.clone();
        uses.push(tokio::spawn(async move {
            store.use_auth_code("code-1", T0 + n as i64).await.unwrap()
        }));
    }
    let mut given = Vec::new();
    for use_ in uses {
        if let Some(code) = use_.await.unwrap() {
            given.push(code);
        }
    }
    assert_eq!(given.len(), 1, "exactly one caller gets the code");
    assert_eq!(given[0].id, code.id);
    assert_eq!(
        store.auth_code_by_hash("code-1").await.unwrap(),
        Some(given.remove(0))
    );
}

/// Many starts of a device code at one moment: no more are stored than
/// the limit allows.
pub async fn device_codes_started_at_one_moment_stay_within_the_limit<
    S: Store + Clone + 'static,
>(
    store: &S,
) {
    use crate::model::{DeviceCode, DeviceStart, DeviceStartLimit};
    let limit = DeviceStartLimit {
        since: T0,
        max_from_net: 3,
        max_pending_from_net: 1000,
        max_pending_from_prefix: 1000,
        max_pending: 1000,
        may_evict: true,
    };
    let mut starters = Vec::new();
    for n in 0..WRITERS * 4 {
        let store = store.clone();
        starters.push(tokio::spawn(async move {
            let code = DeviceCode {
                client_net: "2001:db8:1:2::/64".to_owned(),
                client_prefix: "2001:db8:1::/48".to_owned(),
                ..device_code(&format!("device-{n}"), &format!("user-{n}"))
            };
            store.start_device_code(&code, T0, limit).await.unwrap()
        }));
    }
    let mut stored = 0;
    for starter in starters {
        match starter.await.unwrap() {
            DeviceStart::Stored { evicted } => {
                assert_eq!(evicted, 0, "the limit on pending codes was not reached");
                stored += 1;
            }
            DeviceStart::TooManyFromNet => {}
            DeviceStart::Busy => panic!("the limit on pending codes was not reached"),
        }
    }
    assert_eq!(stored, 3);
}

/// Many callers decide one device code at once, and then many poll with
/// it at once. Exactly one decides and exactly one gets the grant.
pub async fn one_device_code_decided_and_polled_by_many<S: Store + Clone + 'static>(store: &S) {
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    let code = device_code("device-1", "user-1");
    store.insert_device_code(&code).await.unwrap();

    let mut deciders = Vec::new();
    for n in 0..WRITERS {
        let store = store.clone();
        let scopes = vec!["read".to_owned()];
        deciders.push(tokio::spawn(async move {
            let scopes = (n % 2 == 0).then_some(scopes);
            store
                .decide_device_code(code.id, ada.id, scopes.as_deref(), None, T0 + 1)
                .await
                .unwrap()
        }));
    }
    let mut decided = 0;
    for decider in deciders {
        decided += usize::from(decider.await.unwrap().is_some());
    }
    assert_eq!(decided, 1, "exactly one caller decides");
    // Whatever was decided, make it an approval for the second half.
    let fresh = device_code("device-2", "user-2");
    store.insert_device_code(&fresh).await.unwrap();
    store
        .decide_device_code(fresh.id, ada.id, Some(&["read".to_owned()]), None, T0 + 1)
        .await
        .unwrap()
        .unwrap();

    let mut polls = Vec::new();
    for _ in 0..WRITERS {
        let store = store.clone();
        polls.push(tokio::spawn(async move {
            // No interval, so that only the single use decides.
            store.poll_device_code("device-2", T0 + 2, 0).await.unwrap()
        }));
    }
    let mut granted = 0;
    for poll in polls {
        match poll.await.unwrap() {
            DevicePoll::Granted(row) => {
                assert_eq!(row.id, fresh.id);
                granted += 1;
            }
            DevicePoll::Unknown => {}
            other => panic!("unexpected answer: {other:?}"),
        }
    }
    assert_eq!(granted, 1, "exactly one caller gets the grant");
}

/// Many versions of one space are stored at once. Their numbers are
/// distinct and have no gap.
pub async fn version_numbers_are_distinct_and_consecutive<S: Store + Clone + 'static>(store: &S) {
    let owner = user("owner");
    store.insert_user(&owner).await.unwrap();
    let sales = space("sales", &owner);
    let other = space("other", &owner);
    store.insert_space(&sales).await.unwrap();
    store.insert_space(&other).await.unwrap();
    let files = bundle(&sales, "sha256:aaaa");
    let other_files = bundle(&other, "sha256:aaaa");
    store.insert_bundle(&files).await.unwrap();
    store.insert_bundle(&other_files).await.unwrap();

    let mut inserts = Vec::new();
    for n in 0..2 * WRITERS {
        let store = store.clone();
        // Two spaces at once: each counts for itself.
        let mine = version(if n % 2 == 0 { &files } else { &other_files });
        inserts.push(tokio::spawn(async move {
            let stored = store.insert_version(&mine).await.unwrap();
            // A repeat by the same caller gets the same number.
            assert_eq!(store.insert_version(&mine).await.unwrap(), stored);
            stored
        }));
    }
    let mut numbers = (Vec::new(), Vec::new());
    for insert in inserts {
        let stored = insert.await.unwrap();
        if stored.space_id == sales.id {
            numbers.0.push(stored.number);
        } else {
            numbers.1.push(stored.number);
        }
    }
    let expected: Vec<i64> = (1..=WRITERS as i64).collect();
    for mut of_space in [numbers.0, numbers.1] {
        of_space.sort_unstable();
        assert_eq!(of_space, expected);
    }
    let stored: Vec<i64> = store
        .list_versions(sales.id)
        .await
        .unwrap()
        .iter()
        .map(|v| v.number)
        .collect();
    assert_eq!(stored, expected.iter().rev().copied().collect::<Vec<_>>());
}

/// Many users are created at once. Each gets a number of its own.
pub async fn users_created_at_once_get_distinct_numbers<S: Store + Clone + 'static>(store: &S) {
    let mut inserts = Vec::new();
    for n in 0..WRITERS {
        let store = store.clone();
        inserts.push(tokio::spawn(async move {
            let mine = user(&format!("user{n}"));
            store.insert_user(&mine).await.unwrap();
            store.user_number(mine.id).await.unwrap().unwrap()
        }));
    }
    let mut numbers = Vec::new();
    for insert in inserts {
        numbers.push(insert.await.unwrap());
    }
    numbers.sort_unstable();
    numbers.dedup();
    assert_eq!(numbers.len(), WRITERS, "{numbers:?}");
}

/// Many failed sign-ins for one name from one address are counted at once,
/// each reading the count and writing one more. None is lost.
pub async fn no_failed_sign_in_is_lost<S: Store + Clone + 'static>(store: &S) {
    let addr: IpAddr = "192.0.2.1".parse().unwrap();
    let mut counters = Vec::new();
    for _ in 0..WRITERS {
        let store = store.clone();
        counters.push(tokio::spawn(async move {
            loop {
                let mut row =
                    store
                        .login_attempt("ada", addr)
                        .await
                        .unwrap()
                        .unwrap_or(LoginAttempt {
                            created_at: T0,
                            updated_at: T0,
                            revision: 0,
                            user_name: "ada".to_owned(),
                            client_addr: addr,
                            failures: 0,
                            next_allowed_at: T0,
                        });
                row.failures += 1;
                match store.put_login_attempt(&row).await {
                    Ok(_) => return,
                    Err(StoreError::Conflict) => tokio::task::yield_now().await,
                    Err(other) => panic!("unexpected error: {other}"),
                }
            }
        }));
    }
    for counter in counters {
        counter.await.unwrap();
    }
    let end = store.login_attempt("ada", addr).await.unwrap().unwrap();
    assert_eq!(end.failures, WRITERS as i64);
    assert_eq!(end.revision, WRITERS as i64);
}

/// Many sign-in attempts for one name from one address ask to be counted
/// at once. Only the free ones pass; the others are refused.
pub async fn attempts_at_one_moment_pass_only_while_free<S: Store + Clone + 'static>(store: &S) {
    let addr: IpAddr = "192.0.2.1".parse().unwrap();
    let policy = AttemptPolicy {
        free_failures: 5,
        first_delay: 1000,
        max_delay: 300_000,
    };
    let mut attempts = Vec::new();
    for _ in 0..WRITERS * 4 {
        let store = store.clone();
        attempts.push(tokio::spawn(async move {
            store
                .reserve_login_attempt("ada", addr, T0, policy)
                .await
                .unwrap()
        }));
    }
    let mut counts = Vec::new();
    let mut refused = 0;
    for attempt in attempts {
        match attempt.await.unwrap() {
            LoginReservation::Allowed(row) => counts.push(row.failures),
            LoginReservation::Refused(_) => refused += 1,
        }
    }
    counts.sort_unstable();
    assert_eq!(counts, vec![1, 2, 3, 4, 5], "each free attempt passes once");
    assert_eq!(refused, WRITERS * 4 - 5);
    let end = store.login_attempt("ada", addr).await.unwrap().unwrap();
    assert_eq!((end.failures, end.next_allowed_at), (5, T0 + 1000));
}

/// Many secrets of one space change at once. The secrets revision counts
/// every change, and every caller is given a different one.
pub async fn every_secret_change_raises_the_revision<S: Store + Clone + 'static>(store: &S) {
    let owner = user("owner");
    store.insert_user(&owner).await.unwrap();
    let sales = space("sales", &owner);
    store.insert_space(&sales).await.unwrap();

    let mut changes = Vec::new();
    for n in 0..WRITERS {
        let store = store.clone();
        let space_id = sales.id;
        changes.push(tokio::spawn(async move {
            let change = SecretChange::Set {
                // Half the writers set the same name.
                name: format!("NAME_{}", n % (WRITERS / 2)),
                key_id: "key-1".to_owned(),
                ciphertext: vec![n as u8],
            };
            store.change_secret(space_id, &change, T0).await.unwrap()
        }));
    }
    let mut revisions = Vec::new();
    for change in changes {
        revisions.push(change.await.unwrap());
    }
    revisions.sort_unstable();
    assert_eq!(revisions, (1..=WRITERS as i64).collect::<Vec<_>>());
    let end = store.space(sales.id).await.unwrap().unwrap();
    assert_eq!(end.secrets_revision, WRITERS as i64);
    assert_eq!(end.revision, 1 + WRITERS as i64);
    assert_eq!(
        store.list_secrets(sales.id).await.unwrap().len(),
        WRITERS / 2
    );
}

/// Many spaces claim one alias at once. Exactly one gets it.
pub async fn one_alias_claimed_for_many_spaces<S: Store + Clone + 'static>(store: &S) {
    let owner = user("owner");
    store.insert_user(&owner).await.unwrap();
    let mut claims = Vec::new();
    for n in 0..WRITERS {
        let of = space(&format!("space-{n}"), &owner);
        store.insert_space(&of).await.unwrap();
        let store = store.clone();
        claims.push(tokio::spawn(async move {
            (of.id, store.insert_address(&alias(&of, "shop"), 5).await)
        }));
    }
    let mut winners = Vec::new();
    for claim in claims {
        match claim.await.unwrap() {
            (id, Ok(AddressAdded::Added)) => winners.push(id),
            (_, Err(StoreError::NameTaken)) => {}
            (_, other) => panic!("neither added nor taken: {other:?}"),
        }
    }
    assert_eq!(winners.len(), 1, "exactly one space gets the alias");
    let stored = store.address_by_value("shop").await.unwrap().unwrap();
    assert_eq!(stored.space_id, winners[0]);
}

/// Many aliases are added to one space at once. No more are stored than
/// the limit allows.
pub async fn aliases_added_at_one_moment_stay_within_the_limit<S: Store + Clone + 'static>(
    store: &S,
) {
    let owner = user("owner");
    store.insert_user(&owner).await.unwrap();
    let sales = space("sales", &owner);
    store.insert_space(&sales).await.unwrap();
    let mut adds = Vec::new();
    for n in 0..WRITERS {
        let store = store.clone();
        let one = alias(&sales, &format!("alias-{n}"));
        adds.push(tokio::spawn(async move {
            store.insert_address(&one, 5).await.unwrap()
        }));
    }
    let mut added = 0;
    for add in adds {
        if add.await.unwrap() == AddressAdded::Added {
            added += 1;
        }
    }
    assert_eq!(added, 5);
    // The generated address and five aliases.
    assert_eq!(store.addresses_of_space(sales.id).await.unwrap().len(), 6);
}

/// One name is claimed as a new space and as an alias of another space at
/// once. Exactly one of the two gets it.
pub async fn a_name_claimed_as_a_space_and_as_an_alias<S: Store + Clone + 'static>(store: &S) {
    let owner = user("owner");
    store.insert_user(&owner).await.unwrap();
    let sales = space("sales", &owner);
    store.insert_space(&sales).await.unwrap();
    for n in 0..WRITERS {
        let name = format!("name-{n}");
        let new_space = space(&name, &owner);
        let as_alias = alias(&sales, &name);
        let (a, b) = (store.clone(), store.clone());
        let insert = tokio::spawn(async move { a.insert_space(&new_space).await });
        let add = tokio::spawn(async move { b.insert_address(&as_alias, 100).await });
        let (inserted, added) = (insert.await.unwrap(), add.await.unwrap());
        match (&inserted, &added) {
            (Ok(()), Err(StoreError::NameTaken)) => {
                assert!(store.space_by_name(&name).await.unwrap().is_some());
            }
            (Err(StoreError::NameTaken), Ok(AddressAdded::Added)) => {
                // The space was not stored without its address.
                assert_eq!(store.space_by_name(&name).await.unwrap(), None);
            }
            other => panic!("both or neither got {name}: {other:?}"),
        }
        let holder = store.address_by_value(&name).await.unwrap().unwrap();
        assert_eq!(inserted.is_err(), holder.space_id == sales.id);
    }
}

/// Many schedulers deal with one firing of one schedule at once, each
/// with a run of its own. Exactly one moves the mark, and only its run is
/// stored.
pub async fn two_schedulers_one_firing<S: Store + Clone + 'static>(store: &S) {
    use crate::model::SpaceKind;
    let alice = user("alice");
    store.insert_user(&alice).await.unwrap();
    let mut nightly = space("nightly", &alice);
    nightly.kind = SpaceKind::Job;
    nightly.settings.job.schedule = Some("0 7 * * *".to_owned());
    store.insert_space(&nightly).await.unwrap();
    let v1 = super::schedules::stored_version(store, &nightly).await;
    let firing = T0 + 3_600_000;
    let mut tries = Vec::new();
    for _ in 0..WRITERS {
        let store = store.clone();
        let run = super::schedules::fired(&v1, firing);
        tries.push(tokio::spawn(async move {
            let moved = store
                .fire_schedule(
                    run.space_id,
                    &super::schedules::firing("0 7 * * * UTC", firing),
                    Some(&run),
                    firing,
                )
                .await
                .unwrap();
            (moved, run.id)
        }));
    }
    let mut winners = Vec::new();
    for t in tries {
        let (moved, id) = t.await.unwrap();
        if moved {
            winners.push(id);
        }
    }
    assert_eq!(winners.len(), 1, "{winners:?}");
    let runs = store.list_runs(nightly.id, None, 100).await.unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].id, winners[0]);
    let row = store.schedule(nightly.id).await.unwrap().unwrap();
    assert_eq!((row.mark, row.last_run_id), (firing, Some(winners[0])));
}

/// Many creates with one external name for one owner at once: exactly one
/// space is made, and every number given is distinct (stage 3b).
pub async fn one_external_name_claimed_by_many<S: Store + Clone + 'static>(store: &S) {
    let owner = user("owner");
    store.insert_user(&owner).await.unwrap();
    let mut attempts = Vec::new();
    for n in 0..WRITERS {
        let store = store.clone();
        let mut mine = space(&format!("report-{n}"), &owner);
        mine.external = Some(crate::model::External {
            name: if n % 2 == 0 { "Report" } else { "" }.to_owned(),
            id: 0,
        });
        attempts.push(tokio::spawn(async move {
            store.insert_space(&mine).await.map(|()| mine.id)
        }));
    }
    let mut named = 0;
    let mut made = Vec::new();
    for (n, attempt) in attempts.into_iter().enumerate() {
        match attempt.await.unwrap() {
            Ok(id) => {
                named += usize::from(n % 2 == 0);
                made.push(id);
            }
            Err(e) => {
                assert_eq!(e, StoreError::ExternalNameTaken);
                assert_eq!(n % 2, 0);
            }
        }
    }
    assert_eq!(named, 1, "exactly one space has the name");
    assert_eq!(made.len(), 1 + WRITERS / 2);
    let mut ids = Vec::new();
    for id in made {
        ids.push(store.space(id).await.unwrap().unwrap().external.unwrap().id);
    }
    ids.sort_unstable();
    ids.dedup();
    assert_eq!(ids.len(), 1 + WRITERS / 2, "the numbers are distinct");
}

/// Many uploads to one space at once by two people: it holds exactly one
/// of each, and each replaced one is reported once (stage 3b).
pub async fn one_held_bundle_under_many_uploads<S: Store + Clone + 'static>(store: &S) {
    use crate::model::ForeignBundle;
    use openseat_types::id::ForeignBundleId;
    let owner = user("owner");
    store.insert_user(&owner).await.unwrap();
    let other = user("other");
    store.insert_user(&other).await.unwrap();
    let sales = space("sales", &owner);
    store.insert_space(&sales).await.unwrap();
    let mut uploads = Vec::new();
    for n in 0..WRITERS {
        let store = store.clone();
        let held = ForeignBundle {
            id: ForeignBundleId::new(),
            created_at: T0 + n as i64,
            space_id: sales.id,
            format: "connect".to_owned(),
            size: 1,
            uploaded_by: if n % 2 == 0 { owner.id } else { other.id },
            expires_at: T0 + 3_600_000,
        };
        uploads.push(tokio::spawn(async move {
            store
                .put_foreign_bundle(&held, &[], 8)
                .await
                .map(|old| (held.id, old))
        }));
    }
    let mut put = Vec::new();
    let mut replaced = Vec::new();
    for upload in uploads {
        let (id, old) = upload.await.unwrap().unwrap();
        put.push(id);
        replaced.extend(old.into_iter().map(|o| o.id));
    }
    let held = store.list_foreign_bundles().await.unwrap();
    assert_eq!(held.len(), 2);
    assert_ne!(held[0].uploaded_by, held[1].uploaded_by);
    // Every upload but the ones held was replaced, once.
    replaced.extend(held.iter().map(|h| h.id));
    replaced.sort_unstable();
    put.sort_unstable();
    assert_eq!(replaced, put);
}

/// Round after round, sign-in attempts for one name and the Hub's own
/// count of attempts are taken at once, each attempt counted under its
/// name and under the Hub in one step. Every round passes exactly the
/// free attempts of the name, and the Hub counts exactly the attempts that
/// passed. The single count of a name and an address is raced beside
/// them.
pub async fn sign_in_failures_for_one_name_and_for_the_hub<S: Store + Clone + 'static>(store: &S) {
    let any: IpAddr = "0.0.0.0".parse().unwrap();
    let addr: IpAddr = "192.0.2.1".parse().unwrap();
    let five = AttemptPolicy {
        free_failures: 5,
        first_delay: 1000,
        max_delay: 300_000,
    };
    let count_only = AttemptPolicy {
        free_failures: i64::MAX,
        first_delay: 0,
        max_delay: 0,
    };
    // Per round: a third ask for the one name with the Hub, a third for
    // names of their own with the Hub, a third for one name and address.
    const ASKERS: usize = WRITERS / 2;
    for round in Rounds::new() {
        let name = format!("host-name:h:ada:{round}");
        let hub = format!("host-budget:h:{round}");
        let single = format!("ada:{round}");
        let answers = at_once(ASKERS * 3, |n| {
            let store = store.clone();
            let keys = match n % 3 {
                0 => vec![(name.clone(), any, five), (hub.clone(), any, count_only)],
                _ => vec![
                    (format!("host-name:h:user{n}:{round}"), any, five),
                    (hub.clone(), any, count_only),
                ],
            };
            let single = single.clone();
            async move {
                if n % 3 == 2 {
                    let one = store
                        .reserve_login_attempt(&single, addr, T0, five)
                        .await
                        .unwrap();
                    (n, matches!(one, LoginReservation::Allowed(_)))
                } else {
                    let all = store.reserve_login_attempts(&keys, T0).await.unwrap();
                    (n, matches!(all, LoginReservations::Allowed(_)))
                }
            }
        })
        .await;
        let passed = |kind: usize| {
            answers
                .iter()
                .filter(|(n, allowed)| n % 3 == kind && *allowed)
                .count()
        };
        assert_eq!(passed(0), 5, "round {round}: the free attempts of one name");
        assert_eq!(passed(1), ASKERS, "round {round}: names of their own");
        assert_eq!(passed(2), 5, "round {round}: one name and address");
        let failures = |row: Option<LoginAttempt>| row.map(|r| (r.failures, r.next_allowed_at));
        assert_eq!(
            failures(store.login_attempt(&name, any).await.unwrap()),
            Some((5, T0 + 1000)),
            "round {round}: the name's count"
        );
        assert_eq!(
            failures(store.login_attempt(&hub, any).await.unwrap()).map(|(f, _)| f),
            Some(5 + ASKERS as i64),
            "round {round}: the Hub counts every attempt that passed, once"
        );
        assert_eq!(
            failures(store.login_attempt(&single, addr).await.unwrap()),
            Some((5, T0 + 1000)),
            "round {round}: the count of one name and address"
        );
    }
}

/// Round after round, people upload to one space at once, more than it
/// may hold. A space's foreign bundles never pass their limit: exactly the
/// limit is stored, and every other upload is refused.
pub async fn a_space_s_foreign_bundles_raced_at_their_limit<S: Store + Clone + 'static>(store: &S) {
    let owner = user("owner");
    store.insert_user(&owner).await.unwrap();
    let sales = space("sales", &owner);
    store.insert_space(&sales).await.unwrap();
    let mut uploaders = Vec::new();
    for n in 0..WRITERS {
        let one = user(&format!("uploader-{n}"));
        store.insert_user(&one).await.unwrap();
        uploaders.push(one.id);
    }
    foreign_bundles_raced(store, sales.id, &uploaders).await;
}

/// The race of [`a_space_s_foreign_bundles_raced_at_their_limit`] on a
/// space and its uploaders that are stored already. Apart, so that a test
/// can run it on a method of its own.
pub async fn foreign_bundles_raced<F: ForeignBundleRepo + Clone + 'static>(
    store: &F,
    space: SpaceId,
    uploaders: &[UserId],
) {
    use crate::model::ForeignBundle;
    use openseat_types::id::ForeignBundleId;
    const MAX: usize = 3;
    for round in Rounds::new() {
        let at = T0 + round as i64;
        let answers = at_once(uploaders.len(), |n| {
            let store = store.clone();
            let held = ForeignBundle {
                id: ForeignBundleId::new(),
                created_at: at,
                space_id: space,
                format: "connect".to_owned(),
                size: 1,
                uploaded_by: uploaders[n],
                expires_at: at + 3_600_000,
            };
            async move { (held.id, store.put_foreign_bundle(&held, &[], MAX).await) }
        })
        .await;
        let mut stored = Vec::new();
        for (id, answer) in answers {
            match answer {
                Ok(replaced) => {
                    assert!(replaced.is_empty(), "round {round}: nothing to replace");
                    stored.push(id);
                }
                Err(StoreError::InProgress) => {}
                Err(other) => panic!("round {round}: neither stored nor refused: {other}"),
            }
        }
        let mut held: Vec<ForeignBundleId> = store
            .held_foreign_bundles(space)
            .await
            .unwrap()
            .into_iter()
            .map(|b| b.id)
            .collect();
        held.sort_unstable();
        stored.sort_unstable();
        assert_eq!(
            held.len(),
            MAX,
            "round {round}: the space holds more or fewer than its limit"
        );
        assert_eq!(
            held, stored,
            "round {round}: what is held is what was stored"
        );
        for id in held {
            assert!(store.delete_foreign_bundle(id).await.unwrap());
        }
    }
}

/// Round after round, versions of one space are stored at once. The
/// numbers of each round follow those before without a gap or a repeat.
pub async fn version_numbers_round_after_round<S: Store + Clone + 'static>(store: &S) {
    let owner = user("owner");
    store.insert_user(&owner).await.unwrap();
    let sales = space("sales", &owner);
    store.insert_space(&sales).await.unwrap();
    let files = bundle(&sales, "sha256:aaaa");
    store.insert_bundle(&files).await.unwrap();
    let mut highest = 0;
    for round in Rounds::new() {
        let mut numbers = at_once(WRITERS, |_| {
            let store = store.clone();
            let mine = version(&files);
            async move { store.insert_version(&mine).await.unwrap().number }
        })
        .await;
        numbers.sort_unstable();
        let expected: Vec<i64> = (highest + 1..=highest + WRITERS as i64).collect();
        assert_eq!(numbers, expected, "round {round}");
        highest += WRITERS as i64;
    }
    let newest = store.list_versions(sales.id).await.unwrap();
    assert_eq!(newest.len() as i64, highest);
    assert_eq!(newest[0].number, highest);
}

/// Two administrators, the only ones, each disable the other at the same
/// time: exactly one write is made, the other is refused with `InUse`, and an
/// enabled administrator is left. Run again with a demotion for a disabling.
pub async fn two_administrators_cannot_take_each_other_away<S: Store + Clone + 'static>(store: &S) {
    for round in 0..6 {
        // Only these two are enabled administrators.
        for mut other in store.list_users().await.unwrap() {
            if other.role == crate::model::ServerRole::Admin && !other.disabled {
                other.disabled = true;
                store.update_user(&other).await.unwrap();
            }
        }
        let mut a = user(&format!("admin-a-{round}"));
        let mut b = user(&format!("admin-b-{round}"));
        a.role = crate::model::ServerRole::Admin;
        b.role = crate::model::ServerRole::Admin;
        store.insert_user(&a).await.unwrap();
        store.insert_user(&b).await.unwrap();
        let (mut a_out, mut b_out) = (a.clone(), b.clone());
        if round % 2 == 0 {
            a_out.disabled = true;
            b_out.disabled = true;
        } else {
            a_out.role = crate::model::ServerRole::Viewer;
            b_out.role = crate::model::ServerRole::Viewer;
        }
        let first = {
            let store = store.clone();
            tokio::spawn(async move { store.update_user_keeping_an_admin(&a_out).await })
        };
        let second = {
            let store = store.clone();
            tokio::spawn(async move { store.update_user_keeping_an_admin(&b_out).await })
        };
        let results = [first.await.unwrap(), second.await.unwrap()];
        let won = results.iter().filter(|r| r.is_ok()).count();
        assert_eq!(won, 1, "exactly one succeeds: {results:?}");
        assert!(
            results.contains(&Err(StoreError::InUse)),
            "the other is refused: {results:?}"
        );
        let left = store
            .list_users()
            .await
            .unwrap()
            .into_iter()
            .filter(|u| u.role == crate::model::ServerRole::Admin && !u.disabled)
            .count();
        assert_eq!(left, 1, "an enabled administrator is left");
    }
    // A change that does not take an administrator away is not held up.
    let mut c = user("admin-c");
    c.role = crate::model::ServerRole::Admin;
    store.insert_user(&c).await.unwrap();
    c.email = Some("c@example.org".to_owned());
    assert!(store.update_user_keeping_an_admin(&c).await.is_ok());
}

/// Two administrators, the only ones, delete each other at the same time, or
/// one deletes the other while that one is disabled: exactly one write is
/// made, the other is refused with `LastAdministrator`, and an enabled
/// administrator is left. An administrator who is not the last, and a user
/// who is not an administrator, are deleted all the same.
pub async fn two_administrators_cannot_delete_each_other_away<S: Store + Clone + 'static>(
    store: &S,
) {
    for round in 0..6 {
        // Only these two are enabled administrators.
        for mut other in store.list_users().await.unwrap() {
            if other.role == crate::model::ServerRole::Admin && !other.disabled {
                other.disabled = true;
                store.update_user(&other).await.unwrap();
            }
        }
        let mut a = user(&format!("del-admin-a-{round}"));
        let mut b = user(&format!("del-admin-b-{round}"));
        a.role = crate::model::ServerRole::Admin;
        b.role = crate::model::ServerRole::Admin;
        store.insert_user(&a).await.unwrap();
        store.insert_user(&b).await.unwrap();
        let first = {
            let store = store.clone();
            let (id, revision) = (a.id, a.revision);
            tokio::spawn(async move {
                store
                    .delete_user_keeping_an_admin(id, revision)
                    .await
                    .map(|_| ())
            })
        };
        let second = {
            let store = store.clone();
            if round % 2 == 0 {
                let (id, revision) = (b.id, b.revision);
                tokio::spawn(async move {
                    store
                        .delete_user_keeping_an_admin(id, revision)
                        .await
                        .map(|_| ())
                })
            } else {
                // The other way of taking an administrator away: disabling.
                let mut b_out = b.clone();
                b_out.disabled = true;
                tokio::spawn(
                    async move { store.update_user_keeping_an_admin(&b_out).await.map(|_| ()) },
                )
            }
        };
        let results = [first.await.unwrap(), second.await.unwrap()];
        let won = results.iter().filter(|r| r.is_ok()).count();
        assert_eq!(won, 1, "round {round}: exactly one succeeds: {results:?}");
        assert!(
            results.iter().any(|r| matches!(
                r,
                Err(StoreError::LastAdministrator) | Err(StoreError::InUse)
            )),
            "round {round}: the other is refused: {results:?}"
        );
        let left = store
            .list_users()
            .await
            .unwrap()
            .into_iter()
            .filter(|u| u.role == crate::model::ServerRole::Admin && !u.disabled)
            .count();
        assert_eq!(left, 1, "round {round}: an enabled administrator is left");
    }
    // The last one alone is refused, and nothing is written.
    let mut only = user("del-admin-only");
    only.role = crate::model::ServerRole::Admin;
    store.insert_user(&only).await.unwrap();
    for mut other in store.list_users().await.unwrap() {
        if other.id != only.id && other.role == crate::model::ServerRole::Admin && !other.disabled {
            other.disabled = true;
            store.update_user(&other).await.unwrap();
        }
    }
    assert_eq!(
        store
            .delete_user_keeping_an_admin(only.id, only.revision)
            .await,
        Err(StoreError::LastAdministrator)
    );
    assert!(store.user(only.id).await.unwrap().is_some());
    // A stale revision is a conflict, as for `delete_user`.
    let spare = user("del-spare");
    store.insert_user(&spare).await.unwrap();
    assert_eq!(
        store.delete_user_keeping_an_admin(spare.id, 99).await,
        Err(StoreError::Conflict)
    );
    // Not an administrator, or not the last: deleted.
    store
        .delete_user_keeping_an_admin(spare.id, spare.revision)
        .await
        .unwrap();
    assert!(store.user(spare.id).await.unwrap().is_none());
    let mut second_admin = user("del-admin-second");
    second_admin.role = crate::model::ServerRole::Admin;
    store.insert_user(&second_admin).await.unwrap();
    store
        .delete_user_keeping_an_admin(second_admin.id, second_admin.revision)
        .await
        .unwrap();
    // Gone already: success, as for `delete_user`.
    store
        .delete_user_keeping_an_admin(second_admin.id, second_admin.revision)
        .await
        .unwrap();
}
