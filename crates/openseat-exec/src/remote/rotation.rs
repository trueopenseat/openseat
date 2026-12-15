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
//!     agent, which closes the connections it issued.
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
    /// A step that has nothing to act on: the set says which.
    NotAllowed(String),
    Authority(AuthorityError),
    Store(String),
    Records(Error),
}

impl std::fmt::Display for RotationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RotationError::Unconfirmed { step, instances } => {
                let names: Vec<String> = instances.iter().map(ToString::to_string).collect();
                let what = if *step == 2 {
                    "has not confirmed the new authority"
                } else {
                    "has not confirmed a connection under the new authority"
                };
                write!(
                    f,
                    "step {step} is refused: {} instance(s) {what}: {}; run the step again \
                     when they have, or give --replace to restart them (which ends their sessions)",
                    instances.len(),
                    names.join(", ")
                )
            }
            RotationError::ExchangesOpen(n) => write!(
                f,
                "{n} exchange(s) on connections of the old authority would end; give --now to end them"
            ),
            RotationError::NotAllowed(m) => f.write_str(m),
            RotationError::Authority(e) => write!(f, "{e}"),
            RotationError::Store(m) => write!(f, "the authorities could not be kept: {m}"),
            RotationError::Records(e) => write!(f, "{e}"),
        }
    }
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

fn open<'a>(rows: &'a [RemoteInstance]) -> impl Iterator<Item = &'a RemoteInstance> {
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
}

/// The steps on a running machine.
pub struct Rotation<'a> {
    pub remote: &'a Remote,
    pub store: &'a dyn AuthorityStore,
    /// How long a step waits for the agents and the connections to follow.
    pub wait: Duration,
}

impl Rotation<'_> {
    async fn rows(&self) -> Result<Vec<RemoteInstance>, RotationError> {
        Ok(self
            .remote
            .records()
            .list(Some(&self.remote.config().backend), true)
            .await?)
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
            self.remote.nudge();
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// Replaces the instances this Hub holds among `ids`; returns those it
    /// replaced.
    async fn replace(
        &self,
        ids: &[InstanceId],
        rows: &[RemoteInstance],
    ) -> Result<Vec<InstanceId>, RotationError> {
        let mut done = Vec::new();
        for id in ids {
            let mine = rows
                .iter()
                .any(|r| r.id == *id && r.member_id == self.remote.config().member_id);
            if mine {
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
            let key = AuthorityKey::generate(&format!("openseat agent authority {}", unix_secs()))?;
            let fp = key.fingerprint().to_owned();
            (set.with(key), fp)
        };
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
            .filter(|r| r.trusted.iter().any(|f| *f == fp))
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
        let next = set.signing_with(&new).ok_or_else(|| {
            RotationError::NotAllowed("the new authority is not in the set".into())
        })?;
        self.save(next)?;
        self.remote.nudge();
        Ok(Report {
            authority: new,
            replaced,
            ..Report::default()
        })
    }

    /// Step 3: the old authority is dropped from the Hub's set and from
    /// every agent, once every open instance has a connection under the new
    /// one.
    pub async fn step3(&self, opts: Options) -> Result<Report, RotationError> {
        let set = self.remote.authorities().get();
        if set.entries().len() < 2 || set.signing_index() == 0 {
            return Err(RotationError::NotAllowed(
                "step 3 is refused: the new authority does not sign yet; run step 2".into(),
            ));
        }
        let new = set.signing().fingerprint().to_owned();
        let olds: Vec<String> = set
            .fingerprints()
            .into_iter()
            .filter(|f| *f != new)
            .collect();
        let mut rows = self
            .until(|r| unconfirmed_connection(r, &new).is_empty())
            .await?;
        let missing = unconfirmed_connection(&rows, &new);
        let mut replaced = Vec::new();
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
            rows = self.rows().await?;
        }
        let exchanges: usize = olds.iter().map(|f| self.remote.open_exchanges_on(f)).sum();
        if exchanges > 0 && !(opts.now || opts.compromised) {
            return Err(RotationError::ExchangesOpen(exchanges));
        }
        self.save(set.only_signing())?;
        self.remote.nudge();
        // The agents are told to drop what the set no longer has; the rows
        // show it when they have.
        let _ = self
            .until(|r| open(r).all(|row| row.trusted.iter().all(|f| *f == new)))
            .await?;
        let _ = rows;
        Ok(Report {
            authority: new,
            replaced,
            ended_exchanges: exchanges,
            ..Report::default()
        })
    }

    /// After a compromise: the three steps at once, with `replace` and
    /// `now` implied (C51).
    pub async fn compromised(&self) -> Result<Vec<Report>, RotationError> {
        let opts = Options {
            replace: true,
            now: true,
            compromised: true,
        };
        let set = self.remote.authorities().get();
        let mut done = Vec::new();
        // A rotation that was under way goes on from where it stood, so
        // that the authority that is dropped is the old one.
        if set.entries().len() < 2 || set.signing_index() == 0 {
            done.push(self.step1().await?);
            done.push(self.step2(opts).await?);
        }
        // Connections are renewed under the new authority; those that are
        // not within the wait are replaced by step 3.
        done.push(self.step3(opts).await?);
        Ok(done)
    }
}

fn unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}
