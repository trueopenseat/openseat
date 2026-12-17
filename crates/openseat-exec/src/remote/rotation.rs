//! Rotating the agent's authority while agents run (C27, C51).
//!
//! The authority is one of the Hub's keys. A rotation has three steps, each
//! of which can be repeated:
//!
//! 1.  a new authority is made and kept beside the old; every agent that
//!     answers is sent its certificate over its pinned connection and
//!     confirms;
//! 2.  when every open instance has confirmed, the Hub signs with the new
//!     authority and keeps the old one trusted; connections are renewed
//!     under the new one;
//! 3.  when every open instance has confirmed a connection under the new
//!     authority, the old one is dropped from the Hub's set and from every
//!     agent, which closes the connections it issued. An agent that does
//!     not confirm the drop is named, and replaced with `--replace`.
//!
//! "Every open instance" is every open row of the installation, whichever
//! backend and member holds it (C51): each holder answers for its own
//! rows, so a row of another backend or member that has not confirmed
//! refuses the step, and is never replaced from here.
//!
//! After a compromise ([`Rotation::compromised`]) every authority the Hub
//! had may be in the thief's hands, the second one of a rotation that was
//! under way too: a new one is always made, every earlier one is dropped,
//! and an instance whose agent does not itself say that it trusts the new
//! authority and no other is replaced.
//!
//! The checks that a step is allowed are pure functions of the rows
//! ([`unconfirmed_trust`], [`unconfirmed_connection`]): the offline command
//! uses them over the database. The steps themselves act on a running
//! machine ([`Rotation`]).

use super::authority::{AuthorityError, AuthorityKey, AuthoritySet};
use super::machine::{Remote, reason};
use openseat_types::error::Error;
use openseat_types::id::InstanceId;
use openseat_types::remote::{RemoteInstance, RemoteState};
use std::time::{Duration, Instant};

/// What a step is asked with.
#[derive(Clone, Copy, Debug, Default)]
pub struct Options {
    /// Instances that have not confirmed are replaced like a
    /// redeployment, which ends their sessions.
    pub replace: bool,
    /// Exchanges still open on connections that end are ended.
    pub now: bool,
    /// The old key is compromised: the three steps at once, with `replace`
    /// and `now`.
    pub compromised: bool,
    /// Step 2 goes on though the relay does not list the new authority
    /// (C87): that list is the relay's own word, which the Hub does not
    /// authenticate, so the gate on it only saves a Hub that can reach no
    /// agent, and `--force` passes it.
    pub force: bool,
}

/// Where the set of authorities is kept: with the Hub's other keys.
pub trait AuthorityStore: Send + Sync {
    fn save(&self, set: &AuthoritySet) -> Result<(), String>;
}

#[derive(Debug)]
pub enum RotationError {
    /// Instances that have not confirmed what the step needs, named.
    Unconfirmed {
        step: u8,
        instances: Vec<InstanceId>,
    },
    /// Exchanges that would end, and `--now` was not given.
    ExchangesOpen(usize),
    /// The old authority is out of the Hub's keys, and these instances'
    /// agents have not confirmed that they dropped it.
    NotDropped {
        instances: Vec<InstanceId>,
    },
    /// After a compromise: instances of another backend or member whose
    /// rows do not say that their agent trusts the new authority alone.
    NotClean {
        instances: Vec<InstanceId>,
    },
    /// A step that has nothing to act on: the set says which.
    NotAllowed(String),
    /// Through the relay (C87): the relay does not list the new authority
    /// (or could not be asked), so the Hub would reach no agent after
    /// step 2. Advisory: the list is the relay's own word, and `--force`
    /// goes on. Add the authority to the chart's `outside.relay.hubAuthorities`
    /// and upgrade, then run step 2 again.
    RelayLags {
        new: String,
        why: String,
    },
    Authority(AuthorityError),
    Store(String),
    Records(Error),
}

impl std::fmt::Display for RotationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RotationError::Unconfirmed { step, instances } => {
                let what = if *step == 2 {
                    "has not confirmed the new authority"
                } else {
                    "has not confirmed a connection under the new authority"
                };
                write!(
                    f,
                    "step {step} is refused: {} instance(s) {what}: {}; run the step again \
                     when they have, or give --replace to restart those this backend holds \
                     (which ends their sessions)",
                    instances.len(),
                    names(instances)
                )
            }
            RotationError::NotDropped { instances } => write!(
                f,
                "the old authority is dropped from the Hub's keys, but {} instance(s) have \
                 not confirmed that their agent dropped it: {}; run step 3 again when they \
                 answer, or give --replace to restart those this backend holds (which ends \
                 their sessions)",
                instances.len(),
                names(instances)
            ),
            RotationError::NotClean { instances } => write!(
                f,
                "{} instance(s) held by another backend or member are not recorded as \
                 trusting the new authority alone: {}; run the command for their backend, \
                 or delete their pods",
                instances.len(),
                names(instances)
            ),
            RotationError::ExchangesOpen(n) => write!(
                f,
                "{n} exchange(s) on connections of the old authority would end; give --now to end them"
            ),
            RotationError::NotAllowed(m) => f.write_str(m),
            RotationError::RelayLags { new, why } => write!(
                f,
                "step 2 is refused: {why}. Add the new authority ({new}) to the chart's \
                 `outside.relay.hubAuthorities` and upgrade the release so that the relay \
                 carries connections of certificates issued under it, then run step 2 \
                 again. The relay's list is its own word, which the Hub does not \
                 authenticate: this check only saves a Hub that could reach no agent, and \
                 --force goes on without it"
            ),
            RotationError::Authority(e) => write!(f, "{e}"),
            RotationError::Store(m) => write!(f, "the authorities could not be kept: {m}"),
            RotationError::Records(e) => write!(f, "{e}"),
        }
    }
}

fn names(instances: &[InstanceId]) -> String {
    instances
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

impl std::error::Error for RotationError {}

impl From<Error> for RotationError {
    fn from(e: Error) -> Self {
        RotationError::Records(e)
    }
}

impl From<AuthorityError> for RotationError {
    fn from(e: AuthorityError) -> Self {
        RotationError::Authority(e)
    }
}

fn open(rows: &[RemoteInstance]) -> impl Iterator<Item = &RemoteInstance> {
    rows.iter().filter(|r| r.state != RemoteState::Closed)
}

/// The open instances whose agent has not confirmed the authority
/// `fingerprint` (the condition of step 2), whichever member holds them.
pub fn unconfirmed_trust(rows: &[RemoteInstance], fingerprint: &str) -> Vec<InstanceId> {
    open(rows)
        .filter(|r| !r.trusted.iter().any(|f| f == fingerprint))
        .map(|r| r.id.clone())
        .collect()
}

/// The open instances whose last accepted connection was not made under the
/// authority `fingerprint` (the condition of step 3).
pub fn unconfirmed_connection(rows: &[RemoteInstance], fingerprint: &str) -> Vec<InstanceId> {
    open(rows)
        .filter(|r| r.authority.as_deref() != Some(fingerprint))
        .map(|r| r.id.clone())
        .collect()
}

/// The open instances whose agent is recorded as trusting anything but the
/// authority `fingerprint`, or not that one: those that have not confirmed
/// the drop of every other (the end of step 3).
pub fn not_only(rows: &[RemoteInstance], fingerprint: &str) -> Vec<InstanceId> {
    open(rows)
        .filter(|r| r.trusted.len() != 1 || r.trusted[0] != fingerprint)
        .map(|r| r.id.clone())
        .collect()
}

/// What a step did.
#[derive(Clone, Debug, Default)]
pub struct Report {
    /// The authority the step concerns, by fingerprint.
    pub authority: String,
    /// Instances that answered (step 1), or were replaced.
    pub confirmed: Vec<InstanceId>,
    pub unanswered: Vec<InstanceId>,
    pub replaced: Vec<InstanceId>,
    /// Exchanges that were ended (step 3).
    pub ended_exchanges: usize,
    /// What step 2 saw of the relay's list of authorities when it went on
    /// in spite of it (`--force`), or could not read (C87).
    pub relay_note: Option<String>,
}

/// What step 2 makes of the relay's list of authorities (C87): `new` among
/// them lets it go on silently; anything else (a list without it, or no
/// list for the relay refused or could not be asked) refuses the step
/// unless `opts.force` (or a compromise) goes on, naming what was seen.
pub fn judge_relay_list(
    listed: Result<Vec<String>, String>,
    new: &str,
    opts: Options,
) -> Result<Option<String>, RotationError> {
    let why = match listed {
        Ok(list) if list.iter().any(|f| f == new) => return Ok(None),
        Ok(list) => format!(
            "the relay holds {} authorit{} and the new one is not among them",
            list.len(),
            if list.len() == 1 { "y" } else { "ies" }
        ),
        Err(e) => format!("the relay could not be asked what it holds: {e}"),
    };
    if opts.force || opts.compromised {
        return Ok(Some(format!("went on with --force: {why}")));
    }
    Err(RotationError::RelayLags {
        new: new.to_owned(),
        why,
    })
}

/// Step 2 and the relay (C87), for `rotate-keys` and for the running
/// machine alike: asks the relay for its list of authorities (a `list`
/// frame: no pod, so no instance is needed) and judges it. A relay that
/// cannot be asked refuses the step as a lagging one does, unless forced.
pub async fn gate_by_relay(
    creds: &super::authority::HubCredentials,
    route: &super::relay::RelayRoute,
    new: &str,
    opts: Options,
) -> Result<Option<String>, RotationError> {
    judge_relay_list(super::relay::authorities_of(creds, route).await, new, opts)
}

/// The steps on a running machine.
pub struct Rotation<'a> {
    pub remote: &'a Remote,
    pub store: &'a dyn AuthorityStore,
    /// How long a step waits for the agents and the connections to follow.
    pub wait: Duration,
}

impl Rotation<'_> {
    /// Every open row of the installation, whichever backend and member
    /// holds it (C51): the authority is the installation's.
    async fn rows(&self) -> Result<Vec<RemoteInstance>, RotationError> {
        Ok(self.remote.records().list(None, true).await?)
    }

    /// Whether this backend may replace the row's instance: its own
    /// backend's, held by its own member.
    fn mine(&self, row: &RemoteInstance) -> bool {
        let cfg = self.remote.config();
        row.backend == cfg.backend && row.member_id == cfg.member_id
    }

    fn save(&self, set: AuthoritySet) -> Result<(), RotationError> {
        self.store.save(&set).map_err(RotationError::Store)?;
        self.remote.authorities().set(set);
        Ok(())
    }

    async fn until<F>(&self, mut done: F) -> Result<Vec<RemoteInstance>, RotationError>
    where
        F: FnMut(&[RemoteInstance]) -> bool,
    {
        let end = Instant::now() + self.wait;
        loop {
            let rows = self.rows().await?;
            if done(&rows) || Instant::now() >= end {
                return Ok(rows);
            }
            // Wakes the connections that have nothing to do; one that
            // waits after a refusal keeps its wait (C52).
            self.remote.nudge();
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// Replaces the instances this backend holds among `ids`; returns those
    /// it replaced. A row of another backend or member is never replaced
    /// from here.
    async fn replace(
        &self,
        ids: &[InstanceId],
        rows: &[RemoteInstance],
    ) -> Result<Vec<InstanceId>, RotationError> {
        let mut done = Vec::new();
        for id in ids {
            if rows.iter().any(|r| r.id == *id && self.mine(r)) {
                self.remote.replace(id, reason::AUTHORITY_ROTATED).await?;
                done.push(id.clone());
            }
        }
        Ok(done)
    }

    /// Step 1: makes the new authority and pushes it to every agent that
    /// answers. Repeating it pushes again to those that did not.
    pub async fn step1(&self) -> Result<Report, RotationError> {
        let set = self.remote.authorities().get();
        let pending = set.entries().len() > 1 && set.signing_index() == 0;
        let (next, fp) = if pending {
            let fp = set.entries()[1].fingerprint().to_owned();
            (set, fp)
        } else if set.entries().len() > 1 {
            return Err(RotationError::NotAllowed(
                "step 1 is refused: the new authority already signs; run step 3".into(),
            ));
        } else {
            let key = new_authority()?;
            let fp = key.fingerprint().to_owned();
            (set.with(key), fp)
        };
        self.push(next, fp).await
    }

    async fn push(&self, next: AuthoritySet, fp: String) -> Result<Report, RotationError> {
        self.save(next)?;
        let unanswered = self.remote.sync_authorities().await?;
        let rows = self
            .until(|r| {
                unconfirmed_trust(r, &fp)
                    .iter()
                    .all(|i| unanswered.contains(i))
            })
            .await?;
        let confirmed = rows
            .iter()
            .filter(|r| r.trusted.contains(&fp))
            .map(|r| r.id.clone())
            .collect();
        Ok(Report {
            authority: fp,
            confirmed,
            unanswered,
            ..Report::default()
        })
    }

    /// Step 2: the Hub signs with the new authority, once every open
    /// instance has confirmed it.
    pub async fn step2(&self, opts: Options) -> Result<Report, RotationError> {
        let set = self.remote.authorities().get();
        if set.entries().len() < 2 {
            return Err(RotationError::NotAllowed(
                "step 2 is refused: there is no new authority; run step 1".into(),
            ));
        }
        let new = set.entries()[set.entries().len() - 1]
            .fingerprint()
            .to_owned();
        let mut rows = self.rows().await?;
        let mut missing = unconfirmed_trust(&rows, &new);
        let mut replaced = Vec::new();
        if !missing.is_empty() {
            // Those that can answer are asked once more first.
            let _ = self.remote.sync_authorities().await;
            rows = self
                .until(|r| unconfirmed_trust(r, &new).is_empty())
                .await?;
            missing = unconfirmed_trust(&rows, &new);
        }
        if !missing.is_empty() {
            if !(opts.replace || opts.compromised) {
                return Err(RotationError::Unconfirmed {
                    step: 2,
                    instances: missing,
                });
            }
            replaced = self.replace(&missing, &rows).await?;
            let left: Vec<InstanceId> = missing
                .into_iter()
                .filter(|i| !replaced.contains(i))
                .collect();
            if !left.is_empty() {
                return Err(RotationError::Unconfirmed {
                    step: 2,
                    instances: left,
                });
            }
        }
        // C87: through the relay, the relay must carry connections of the
        // certificates the new authority issues. Advisory.
        let relay_note = self.relay_lists(&new, opts).await?;
        let next = set.signing_with(&new).ok_or_else(|| {
            RotationError::NotAllowed("the new authority is not in the set".into())
        })?;
        self.save(next)?;
        self.remote.nudge();
        Ok(Report {
            authority: new,
            replaced,
            relay_note,
            ..Report::default()
        })
    }

    /// With `agent_route = "relay"` (C87): asks the relay, by a `list`
    /// frame, which authorities it holds. Refused unless `new` is among
    /// them or `opts.force`; a relay that cannot be asked refuses the step
    /// as well. The list is the relay's own word and proves nothing: a
    /// connection it admits under an old authority still meets an agent
    /// that refuses it after step 3. A direct route asks nothing; no
    /// instance is needed.
    async fn relay_lists(&self, new: &str, opts: Options) -> Result<Option<String>, RotationError> {
        match self.remote.relay_authorities().await {
            None => Ok(None),
            Some(listed) => judge_relay_list(listed, new, opts),
        }
    }

    /// Step 3: the old authority is dropped from the Hub's set and from
    /// every agent, once every open instance has a connection under the new
    /// one. An agent that does not confirm the drop is named, and replaced
    /// with `--replace`; the step can be run again for those.
    pub async fn step3(&self, opts: Options) -> Result<Report, RotationError> {
        let set = self.remote.authorities().get();
        let new = set.signing().fingerprint().to_owned();
        let mut replaced = Vec::new();
        let mut exchanges = 0;
        if set.entries().len() >= 2 {
            if set.signing_index() == 0 {
                return Err(RotationError::NotAllowed(
                    "step 3 is refused: the new authority does not sign yet; run step 2".into(),
                ));
            }
            let olds: Vec<String> = set
                .fingerprints()
                .into_iter()
                .filter(|f| *f != new)
                .collect();
            let rows = self
                .until(|r| unconfirmed_connection(r, &new).is_empty())
                .await?;
            let missing = unconfirmed_connection(&rows, &new);
            if !missing.is_empty() {
                if !(opts.replace || opts.compromised) {
                    return Err(RotationError::Unconfirmed {
                        step: 3,
                        instances: missing,
                    });
                }
                replaced = self.replace(&missing, &rows).await?;
                let left: Vec<InstanceId> = missing
                    .into_iter()
                    .filter(|i| !replaced.contains(i))
                    .collect();
                if !left.is_empty() {
                    return Err(RotationError::Unconfirmed {
                        step: 3,
                        instances: left,
                    });
                }
            }
            exchanges = olds.iter().map(|f| self.remote.open_exchanges_on(f)).sum();
            if exchanges > 0 && !(opts.now || opts.compromised) {
                return Err(RotationError::ExchangesOpen(exchanges));
            }
            self.save(set.only_signing())?;
        } else if not_only(&self.rows().await?, &new).is_empty() {
            // One authority, and no agent recorded as trusting another:
            // there is nothing to drop.
            return Err(RotationError::NotAllowed(
                "step 3 is refused: the new authority does not sign yet; run step 2".into(),
            ));
        }
        // The agents are told to drop what the set no longer has. Each
        // answers for itself: the row says so when it has, and one that
        // has not is not passed over.
        let _ = self.remote.sync_authorities().await;
        let rows = self.until(|r| not_only(r, &new).is_empty()).await?;
        let mut still = not_only(&rows, &new);
        // The answer to the drop says what the agent held when it dropped.
        // What it holds now is asked over a connection made for it: an
        // authority added since is seen, and an agent that cannot be
        // asked has not confirmed. One that does not say is taken at its
        // row's word.
        let only_new = vec![new.clone()];
        for row in open(&rows) {
            let asked = self.mine(row)
                && row.state != RemoteState::Stopping
                && row.cert_fingerprint.is_some()
                && !still.contains(&row.id);
            if asked {
                match self.remote.attest(&row.id).await {
                    Ok(None) => {}
                    Ok(Some(held)) if held == only_new => {}
                    _ => still.push(row.id.clone()),
                }
            }
        }
        if !still.is_empty() {
            let mut left = still.clone();
            if opts.replace || opts.compromised {
                let gone = self.replace(&still, &rows).await?;
                left.retain(|i| !gone.contains(i));
                replaced.extend(gone);
            }
            if !left.is_empty() {
                return Err(RotationError::NotDropped { instances: left });
            }
        }
        Ok(Report {
            authority: new,
            replaced,
            ended_exchanges: exchanges,
            ..Report::default()
        })
    }

    /// After a compromise: the three steps at once, with `replace` and
    /// `now` implied (C51).
    ///
    /// Whoever has the Hub's keys has every authority in them, the second
    /// one of a rotation that was under way too. So a new authority is
    /// always made, and every earlier one is dropped: the one that does
    /// not sign at once, the one that signs when the agents have the new
    /// one. And an agent that held a stolen authority may have been given
    /// another by the thief, also after it answered the drop: an instance
    /// is kept only when its agent itself says, over a connection made
    /// under the new authority when everything else is done, that it
    /// trusts that one and no other. Every other instance this backend
    /// holds is replaced.
    pub async fn compromised(&self) -> Result<Vec<Report>, RotationError> {
        let opts = Options {
            replace: true,
            now: true,
            compromised: true,
            // After a compromise the relay is no guard of anything: the
            // step is not held back by what a relay says it lists.
            force: true,
        };
        let key = new_authority()?;
        let new = key.fingerprint().to_owned();
        let next = self.remote.authorities().get().only_signing().with(key);
        let mut done = vec![self.push(next, new.clone()).await?];
        done.push(self.step2(opts).await?);
        // Connections are renewed under the new authority; those that are
        // not within the wait are replaced by step 3.
        let mut three = self.step3(opts).await?;
        let rows = self.rows().await?;
        let only_new = vec![new.clone()];
        let mut others = Vec::new();
        for row in rows.iter().filter(|r| r.state != RemoteState::Closed) {
            if !self.mine(row) {
                // Its holder answers for it, by what it recorded.
                if row.trusted != only_new || row.authority.as_deref() != Some(new.as_str()) {
                    others.push(row.id.clone());
                }
            } else if self.remote.attest(&row.id).await.ok().flatten().as_ref() != Some(&only_new) {
                self.remote
                    .replace(&row.id, reason::AUTHORITY_ROTATED)
                    .await?;
                three.replaced.push(row.id.clone());
            }
        }
        done.push(three);
        if !others.is_empty() {
            return Err(RotationError::NotClean { instances: others });
        }
        Ok(done)
    }
}

fn new_authority() -> Result<AuthorityKey, RotationError> {
    Ok(AuthorityKey::generate(&format!(
        "openseat agent authority {}",
        unix_secs()
    ))?)
}

fn unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// [6.4-E] C87: step 2 goes on when the relay lists the new authority;
    /// it is refused when the relay lists others only or cannot be asked,
    /// and `--force` (or a compromise) goes on, saying what it passed.
    #[test]
    fn step_2_is_held_by_the_relays_list_and_force_goes_on() {
        let opts = Options::default();
        let forced = Options {
            force: true,
            ..Options::default()
        };
        let listed = |l: &[&str]| Ok(l.iter().map(|f| (*f).to_owned()).collect::<Vec<_>>());
        assert!(matches!(
            judge_relay_list(listed(&["aa", "bb"]), "bb", opts),
            Ok(None)
        ));
        for seen in [listed(&["aa"]), listed(&[]), Err("it refused".to_owned())] {
            match judge_relay_list(seen.clone(), "bb", opts) {
                Err(RotationError::RelayLags { new, why }) => {
                    assert_eq!(new, "bb");
                    assert!(!why.is_empty());
                }
                other => panic!("{other:?}"),
            }
            let note = judge_relay_list(seen, "bb", forced).unwrap().unwrap();
            assert!(note.starts_with("went on with --force: "), "{note}");
        }
        let compromised = Options {
            compromised: true,
            ..Options::default()
        };
        assert!(
            judge_relay_list(listed(&["aa"]), "bb", compromised)
                .unwrap()
                .is_some()
        );
        let text = judge_relay_list(listed(&["aa"]), "bb", opts)
            .unwrap_err()
            .to_string();
        assert!(
            text.contains("outside.relay.hubAuthorities") && text.contains("--force"),
            "{text}"
        );
    }
}
