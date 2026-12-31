//! The safeguards of a backend whose content could read what the Hub's
//! user reads (stage 4, C50 and C67).
//!
//! A backend is *unprotected* when, for instances or for builds,
//! `distinct_identity` is established `Missing` or `Partial`, or
//! `fs_isolation` is established `Missing` ([`Capabilities::unprotected`]).
//! What is required plays no part, and a protection still `Pending` never
//! makes a backend unprotected. The answer is read from each backend's
//! declarations at the moment it is asked, so a probe that finds a
//! protection missing on a running Hub counts from then on.
//!
//! A protection a probe has decided stays decided until a probe decides
//! it again ([`Decided`]): a probe that fails, or that does not get to a
//! protection's attempts, leaves what an earlier one found, and is not
//! recorded. What a probe decided is recorded before the safeguards act
//! on it; one found missing or partial stays so until a probe that finds
//! otherwise is recorded, and a record that cannot be read holds
//! `distinct_identity` and `fs_isolation` missing until a probe decides. At start each backend begins from its last recorded check, so
//! a restart while the helper is down keeps a protection found missing
//! before; a protection is `Pending` only where no probe ever decided it.
//! Stage 3d recorded no check (the table comes with stage 4), so nothing
//! a stage 3d Hub left starts a backend unprotected (C48).
//!
//! While a backend of the Hub is unprotected and `[safeguards]
//! allow_unprotected` is not set ([`App::safeguards_apply`]):
//!
//! *   nothing that would hold a credential is stored: a space secret, an
//!     integration or its client secret, a user's connection; deleting
//!     any of them stays allowed (C67);
//! *   no external token is released at a Hub socket (C50);
//! *   no space is made `public`.
//!
//! The rule is the Hub's, not the space's: content on an unprotected
//! backend runs as, or can act as, the Hub's user, which reads the
//! database, the keys and every unit's Hub socket. A token or a secret
//! meant for a space on another backend is within its reach all the same.
//!
//! A backend unprotected by its declarations at start (the `process` kind)
//! also refuses the start while the store holds something the refusals
//! above would not have stored, or while the configuration names a
//! credential file ([`start_refusal`]).

use crate::state::{App, config_protections};
use openseat_exec::Capabilities;
use openseat_store::HubStore;
use openseat_store::model::ProtectionCheck;
use openseat_store::model::Space;
use openseat_store::repo::BackendRepo;
use openseat_telemetry::Metrics;
use openseat_types::config::{HubConfig, Protection};
use openseat_types::event::{Event, EventSink};
use openseat_types::{Error, ErrorCode};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

pub use openseat_deploy::deploy_log::missing_or_partial;

/// What a caller asked to store or to have released.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Asked {
    /// Setting a space secret, alone or in a batch.
    Secret,
    /// Creating an integration, or replacing its client secret.
    Integration,
    /// Starting, completing or confirming a user's connection.
    Connection,
    /// An external token at a Hub socket.
    Token,
}

impl Asked {
    fn what(self) -> &'static str {
        match self {
            Asked::Secret => "a space secret",
            Asked::Integration => "an integration's client secret",
            Asked::Connection => "a connected account's tokens",
            Asked::Token => "an external token given to a space",
        }
    }
}

impl App {
    /// The protections the space's backend was established to lack, by
    /// the names of the configuration: `Missing` or `Partial` for
    /// instances or for builds. A space on no backend yet is shown with
    /// the default backend, where its first deployment puts it. A backend
    /// that is not configured establishes nothing, so a space recorded on
    /// one is shown lacking all six: it is never counted as protected.
    pub fn unprotected(&self, space: &Space) -> Vec<Protection> {
        let name = self.backend_of(space);
        match self.protection_caps(&name) {
            Some(caps) => config_protections(&missing_or_partial(&caps)),
            None => Protection::ALL.to_vec(),
        }
    }

    /// The declarations of the backend `name` as the safeguards read
    /// them: what it declares now, with each protection it declares
    /// `Pending` taken from the last probe that decided it ([`Decided`]).
    /// `None` when the name is not configured.
    pub fn protection_caps(&self, name: &str) -> Option<Capabilities> {
        self.capabilities(name)
            .map(|live| self.safeguards.effective(name, &live))
    }

    /// Whether the backend `name` is unprotected now (C50), whatever
    /// `allow_unprotected` says. A name the configuration does not name
    /// establishes nothing, so a space recorded on it is never counted as
    /// protected: it is unprotected here too, as in [`App::unprotected`]
    /// and in the refusals. Such a backend runs nothing, so it does not
    /// make the safeguards apply ([`App::unprotected_backends`]).
    pub fn backend_unprotected(&self, name: &str) -> bool {
        self.protection_caps(name)
            .is_none_or(|caps| caps.unprotected())
    }

    /// The backends of the Hub that are unprotected now, the default first.
    pub fn unprotected_backends(&self) -> Vec<String> {
        let default = self.backends.default_name();
        let mut names = self.backends.names();
        names.sort_by_key(|name| *name != default);
        names
            .into_iter()
            .filter(|name| {
                self.protection_caps(name)
                    .is_some_and(|caps| caps.unprotected())
            })
            .map(str::to_owned)
            .collect()
    }

    /// Whether the safeguards apply now: a backend of the Hub is
    /// unprotected, and `[safeguards] allow_unprotected` is not set.
    pub fn safeguards_apply(&self) -> bool {
        !self.config.safeguards.allow_unprotected && !self.unprotected_backends().is_empty()
    }

    /// Refuses, with `409` `safeguards.backend_unprotected`, to store or
    /// release what `asked` names while the safeguards apply. The message
    /// names the space's own backend when it is one of the unprotected
    /// ones, and otherwise the first of them.
    ///
    /// A space recorded on a backend the configuration does not name is
    /// counted as on an unprotected backend: nothing is known of what its
    /// content can read. `allow_unprotected` lifts that too.
    pub fn refuse_unprotected(&self, space: Option<&Space>, asked: Asked) -> Result<(), Error> {
        if self.config.safeguards.allow_unprotected {
            return Ok(());
        }
        let own = space.map(|space| self.backend_of(space));
        if let Some(own) = own.as_deref()
            && self.capabilities(own).is_none()
        {
            return Err(not_configured(own, asked));
        }
        let unprotected = self.unprotected_backends();
        let Some(name) = own
            .filter(|own| unprotected.contains(own))
            .or_else(|| unprotected.first().cloned())
        else {
            return Ok(());
        };
        Err(refusal(&name, asked))
    }
}

/// The answer for a space whose recorded backend is not configured.
fn not_configured(name: &str, asked: Asked) -> Error {
    Error::new(
        ErrorCode::SafeguardsBackendUnprotected,
        format!(
            "{} is not stored or given for this space: it is recorded on backend `{name}`, \
             which the configuration does not name, so nothing is known of what its content \
             can read. Configure the backend again, or move the space; deleting stays allowed.",
            capitalized(asked.what())
        ),
    )
    .with_detail(serde_json::json!({ "backend": name }))
}

/// The answer to a request the safeguards refuse (C67).
pub fn refusal(name: &str, asked: Asked) -> Error {
    let message = match asked {
        Asked::Token => format!(
            "no external token is given while content on backend `{name}` runs as the Hub's user \
             and could read it: that content could take any token the Hub hands out. A testing \
             installation, the container image included, cannot use integrations. The operator \
             can lift this on this machine alone with `[safeguards] allow_unprotected = true`."
        ),
        _ => format!(
            "{} is not stored here: content on backend `{name}` runs as the Hub's user and \
             could read it. A testing installation, the container image included, cannot hold \
             secrets, integrations or connections; deleting them is allowed. To try them on \
             this machine alone, the operator sets `[safeguards] allow_unprotected = true` with \
             a loopback `server.listen` and `server.hub_host = \"localhost\"`; every publisher \
             then gets every external token.",
            capitalized(asked.what())
        ),
    };
    Error::new(ErrorCode::SafeguardsBackendUnprotected, message)
        .with_detail(serde_json::json!({ "backend": name }))
}

fn capitalized(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// What the start refusal counts in the store.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Stored {
    pub integrations: usize,
    pub connections: usize,
    /// The secrets that people set. The values the Hub made for spaces are
    /// not counted: a Hub on an unprotected backend may make one, and must
    /// start again afterwards.
    pub secrets: usize,
    /// The names of the spaces that hold the secrets.
    pub secret_spaces: Vec<String>,
}

impl Stored {
    /// Counts what the store holds.
    pub async fn of(store: &HubStore) -> Result<Self, String> {
        use openseat_store::repo::IntegrationRepo;
        let why = |e: openseat_store::repo::StoreError| {
            format!("what the database holds cannot be read: {e}")
        };
        let secrets = store.list_all_secrets().await.map_err(why)?.len();
        let exposure = if secrets == 0 {
            Exposure::default()
        } else {
            Exposure::of(store).await?
        };
        Ok(Self {
            integrations: store.list_integrations().await.map_err(why)?.len(),
            connections: store.list_connections().await.map_err(why)?.len(),
            secrets,
            secret_spaces: exposure
                .secret_spaces
                .into_iter()
                .map(|(name, _)| name)
                .collect(),
        })
    }

    fn parts(&self) -> Vec<String> {
        let count = |n: usize, one: &str, many: &str| match n {
            0 => None,
            1 => Some(format!("1 {one}")),
            n => Some(format!("{n} {many}")),
        };
        [
            count(self.integrations, "integration", "integrations"),
            count(self.connections, "user's connection", "users' connections"),
            count(self.secrets, "space secret", "space secrets"),
        ]
        .into_iter()
        .flatten()
        .collect()
    }
}

/// C50's start refusal, for the backends `unprotected` names: those
/// unprotected by their declarations at start, before anything is
/// established (the `process` kind; a kind that probes its host declares
/// its protections pending until it has). Such a Hub does not start while
/// the store holds an integration, a connection or a secret, or while the
/// configuration names a credential file, unless `allow_unprotected` is
/// set. Storing them is refused while the safeguards apply (C67), so the
/// message says where they came from and the two ways out.
pub fn start_refusal(
    config: &HubConfig,
    unprotected: &[String],
    stored: Stored,
) -> Result<(), String> {
    let Some(name) = unprotected.first() else {
        return Ok(());
    };
    if config.safeguards.allow_unprotected {
        return Ok(());
    }
    let parts = stored.parts();
    let files = config.credential_files();
    if parts.is_empty() && files.is_empty() {
        return Ok(());
    }
    let mut causes = Vec::new();
    if !parts.is_empty() {
        causes.push(format!("the database holds {}", parts.join(", ")));
    }
    if !files.is_empty() {
        let named: Vec<String> = files
            .iter()
            .map(|(key, path)| format!("`{key}` ({})", path.display()))
            .collect();
        causes.push(format!(
            "the configuration names the credential files {}",
            named.join(", ")
        ));
    }
    let mut message = format!(
        "the Hub does not start: content on backend `{name}` runs as the Hub's user and could \
         read what the Hub holds, and {}.",
        causes.join("; and ")
    );
    if !parts.is_empty() {
        message.push_str(
            " Such a Hub refuses to store secrets, integrations and connections, so they came \
             from elsewhere: from a restored or copied database, or they were stored while \
             `[safeguards] allow_unprotected` was on. There are two ways out. Delete them: \
             start the Hub once with `[safeguards] allow_unprotected = true`, which needs a \
             loopback `server.listen` and `server.hub_host = \"localhost\"`, and delete them \
             as an administrator, who may do so in every space.",
        );
        if !stored.secret_spaces.is_empty() {
            const SHOWN: usize = 20;
            let mut names: Vec<String> = stored
                .secret_spaces
                .iter()
                .take(SHOWN)
                .map(|name| format!("`{name}`"))
                .collect();
            if stored.secret_spaces.len() > SHOWN {
                names.push(format!("{} more", stored.secret_spaces.len() - SHOWN));
            }
            message.push_str(&format!(
                " The secrets are in the spaces {}: `openseat secrets list --space SPACE` \
                 names them, and `openseat secrets unset NAME --space SPACE --force` removes \
                 each without opening the others or trying an instance first, so it works on \
                 a database whose keys are not there.",
                names.join(", ")
            ));
        }
        if stored.integrations > 0 || stored.connections > 0 {
            message.push_str(
                " `openseat admin integrations delete NAME --yes` removes an integration with \
                 its users' connections.",
            );
        }
        message.push_str(" Then remove the setting again. Or start from an empty data directory.");
    }
    if !files.is_empty() {
        message.push_str(
            " Remove the credential files from the configuration: a testing installation holds \
             no TLS key, mail password or client secret of value.",
        );
    }
    message.push_str(
        " To keep them, use a backend that keeps content from the Hub's user, such as `systemd`.",
    );
    Err(message)
}

/// The last decided state of each protection, per backend, for instances
/// and for builds: what the safeguards keep while a later probe leaves a
/// protection `Pending`, with when each was decided. Shared by the
/// [`Observer`], which updates it from each probe that answered once that
/// probe is recorded, and the [`App`], which reads it.
#[derive(Default)]
pub struct Decided {
    by_backend: Mutex<HashMap<String, Last>>,
}

/// What [`Decided`] keeps of one backend.
#[derive(Clone)]
struct Last {
    caps: Capabilities,
    /// When each decided state was decided, by [`half`].
    at: DecidedAt,
}

/// When each protection was last decided, for instances and for builds,
/// keyed by [`half`]: also the `decided_at` of a recorded check.
pub type DecidedAt = std::collections::BTreeMap<String, i64>;

/// The key of a protection's state for one work: instances, builds or
/// runs (C139(2)).
pub fn half(protection: openseat_exec::Protection, work: openseat_exec::Work) -> String {
    format!("{}.{}", protection.as_str(), work.as_str())
}

/// The reason a protection is held missing when the last recorded check
/// of its backend exists but cannot be read (C109).
pub const UNREADABLE_RECORD: &str = "the last recorded check cannot be read";

/// How short of its protection a decided state falls: `Missing` most,
/// then `Partial`, then present. `None` for `Pending`, which decides
/// nothing.
fn shortfall(state: &openseat_exec::Established) -> Option<u8> {
    use openseat_exec::Established;
    match state {
        Established::Pending { .. } => None,
        Established::Missing { .. } => Some(2),
        Established::Partial { .. } => Some(1),
        Established::Tested | Established::Derived { .. } => Some(0),
    }
}

/// Whether `state` falls less short than `was`, a decided missing or
/// partial: a lift, which waits until it is recorded. `fs_isolation`
/// going from `Missing` to `Partial` is one, since only `Missing` makes a
/// backend unprotected there (B1).
fn weaker(state: &openseat_exec::Established, was: &openseat_exec::Established) -> bool {
    was.is_missing_or_partial()
        && match (shortfall(state), shortfall(was)) {
            (Some(now), Some(before)) => now < before,
            _ => true,
        }
}

impl Decided {
    /// What the safeguards read for `name`: `live`, with each protection
    /// it declares `Pending` taken from the last decided state, and each
    /// one last decided missing or partial kept so, or kept missing,
    /// until a probe that finds it less short is recorded
    /// ([`Observer::established`]).
    pub fn effective(&self, name: &str, live: &Capabilities) -> Capabilities {
        let decided = self.by_backend.lock().unwrap_or_else(|e| e.into_inner());
        let Some(last) = decided.get(name) else {
            return live.clone();
        };
        let mut caps = merged(live, &last.caps);
        for report in &mut caps.protections {
            let Some(before) = last.caps.report(report.protection) else {
                continue;
            };
            for work in openseat_exec::Work::ALL {
                let was = before.of(work);
                let state = report.of_mut(work);
                if weaker(state, was) {
                    *state = was.clone();
                }
            }
        }
        caps
    }

    /// When the state the safeguards read for `protection` of `name` was
    /// decided, for instances or for builds; `None` when never.
    pub fn decided_at(
        &self,
        name: &str,
        protection: openseat_exec::Protection,
        work: openseat_exec::Work,
    ) -> Option<i64> {
        let decided = self.by_backend.lock().unwrap_or_else(|e| e.into_inner());
        decided
            .get(name)
            .and_then(|last| last.at.get(&half(protection, work)).copied())
    }

    /// The last decided state of `name` as it would be after a probe that
    /// answered with `live` at `now`, with when each was decided; not
    /// taken until [`Decided::take`].
    fn next(&self, name: &str, live: &Capabilities, now: i64) -> (Capabilities, DecidedAt) {
        let decided = self.by_backend.lock().unwrap_or_else(|e| e.into_inner());
        let last = decided.get(name);
        let caps = match last {
            Some(last) => merged(live, &last.caps),
            None => live.clone(),
        };
        let mut at = last.map(|last| last.at.clone()).unwrap_or_default();
        for report in &live.protections {
            for work in openseat_exec::Work::ALL {
                if !matches!(report.of(work), openseat_exec::Established::Pending { .. }) {
                    at.insert(half(report.protection, work), now);
                }
            }
        }
        (caps, at)
    }

    /// Takes a decided state that was recorded.
    fn take(&self, name: &str, caps: Capabilities, at: DecidedAt) {
        self.by_backend
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(name.to_owned(), Last { caps, at });
    }

    /// Takes, of a decided state that could not be recorded, only what
    /// is stricter than before: a protection decided missing or partial
    /// stays so though the probe found it present, as the next start,
    /// which reads the older record, would hold it. Returns what is kept.
    fn take_stricter(&self, name: &str, caps: Capabilities, at: DecidedAt) -> Capabilities {
        let mut decided = self.by_backend.lock().unwrap_or_else(|e| e.into_inner());
        let Some(before) = decided.get(name).cloned() else {
            decided.insert(
                name.to_owned(),
                Last {
                    caps: caps.clone(),
                    at,
                },
            );
            return caps;
        };
        let mut kept = Last { caps, at };
        for report in &mut kept.caps.protections {
            let Some(old) = before.caps.report(report.protection) else {
                continue;
            };
            for work in openseat_exec::Work::ALL {
                let was = old.of(work);
                let protection = report.protection;
                let state = report.of_mut(work);
                if weaker(state, was) {
                    *state = was.clone();
                    let key = half(protection, work);
                    match before.at.get(&key) {
                        Some(at) => kept.at.insert(key, *at),
                        None => kept.at.remove(&key),
                    };
                }
            }
        }
        let caps = kept.caps.clone();
        decided.insert(name.to_owned(), kept);
        caps
    }

    /// Starts `name` from a recorded check, before anything is probed.
    fn seed(&self, name: &str, recorded: Capabilities, at: DecidedAt) {
        self.take(name, recorded, at);
    }
}

/// The protections the record of a check holds, and when each was
/// decided: its `decided_at`, or, in a record from before it was kept,
/// the time of the check for each decided state.
pub fn read_record(check: &ProtectionCheck) -> Result<(Capabilities, DecidedAt), String> {
    let value: serde_json::Value =
        serde_json::from_str(&check.result).map_err(|e| e.to_string())?;
    let kept = value.get("decided_at").cloned();
    let caps: Capabilities = serde_json::from_value(value).map_err(|e| e.to_string())?;
    let mut at = DecidedAt::new();
    if let Some(kept) = kept {
        at = serde_json::from_value(kept).map_err(|e| e.to_string())?;
    } else {
        for report in &caps.protections {
            for work in openseat_exec::Work::ALL {
                if !matches!(report.of(work), openseat_exec::Established::Pending { .. }) {
                    at.insert(half(report.protection, work), check.checked_at);
                }
            }
        }
    }
    Ok((caps, at))
}

/// The record of a decided state: the protections, and `decided_at`.
fn record_of(caps: &Capabilities, at: &DecidedAt) -> String {
    let mut value = serde_json::to_value(caps).unwrap_or_default();
    if let Some(object) = value.as_object_mut() {
        object.insert(
            "decided_at".to_owned(),
            serde_json::to_value(at).unwrap_or_default(),
        );
    }
    value.to_string()
}

/// What a backend whose last recorded check exists but cannot be read
/// starts from: `distinct_identity` and `fs_isolation` held missing for
/// instances and for builds until a probe decides them (C109), so that
/// a record of a protection found missing is never read as nothing found.
pub fn untrusted(kind: &str) -> Capabilities {
    use openseat_exec::{Established, ProtectionReport};
    let missing = Established::missing(UNREADABLE_RECORD);
    Capabilities {
        protections: [
            openseat_exec::Protection::DistinctIdentity,
            openseat_exec::Protection::FsIsolation,
        ]
        .into_iter()
        .map(|protection| ProtectionReport {
            protection,
            instances: missing.clone(),
            builds: missing.clone(),
            runs: missing.clone(),
        })
        .collect(),
        ..Capabilities::uniform(kind, &Established::pending(UNREADABLE_RECORD))
    }
}

/// `live`, with each state it declares `Pending` replaced by the one
/// `last` decided for the same protection, for instances and for builds.
pub fn merged(live: &Capabilities, last: &Capabilities) -> Capabilities {
    use openseat_exec::Established;
    let decided = |state: &Established| !matches!(state, Established::Pending { .. });
    let mut caps = live.clone();
    for report in &mut caps.protections {
        let Some(before) = last.report(report.protection) else {
            continue;
        };
        for work in openseat_exec::Work::ALL {
            if !decided(report.of(work)) && decided(before.of(work)) {
                *report.of_mut(work) = before.of(work).clone();
            }
        }
    }
    caps
}

/// What content on an unprotected backend may have read already: the
/// spaces whose secrets the Hub holds, and how many integrations and
/// users' connections. Names and counts only, never a value or a key's
/// name.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Exposure {
    /// The spaces that hold secrets, by name, with the backend each is on
    /// (`None`: none yet).
    pub secret_spaces: Vec<(String, Option<String>)>,
    pub integrations: usize,
    pub connections: usize,
}

impl Exposure {
    /// Reads it from the store.
    pub async fn of(store: &HubStore) -> Result<Self, String> {
        use openseat_store::repo::{IntegrationRepo, SpaceRepo};
        let why = |e: openseat_store::repo::StoreError| {
            format!("what the database holds cannot be read: {e}")
        };
        let secrets = store.list_all_secrets().await.map_err(why)?;
        let mut secret_spaces: Vec<(String, Option<String>)> = store
            .list_spaces()
            .await
            .map_err(why)?
            .into_iter()
            .filter(|space| secrets.iter().any(|secret| secret.space_id == space.id))
            .map(|space| (space.name.as_str().to_owned(), space.backend.clone()))
            .collect();
        secret_spaces.sort();
        Ok(Self {
            secret_spaces,
            integrations: store.list_integrations().await.map_err(why)?.len(),
            connections: store.list_connections().await.map_err(why)?.len(),
        })
    }

    /// Whether nothing is held.
    pub fn is_empty(&self) -> bool {
        self.secret_spaces.is_empty() && self.integrations == 0 && self.connections == 0
    }

    /// The spaces holding secrets on `backend`, a space on none yet
    /// counting as on `default`.
    pub fn spaces_on<'a>(&'a self, backend: &'a str, default: &'a str) -> Vec<&'a str> {
        self.secret_spaces
            .iter()
            .filter(|(_, on)| on.as_deref().unwrap_or(default) == backend)
            .map(|(name, _)| name.as_str())
            .collect()
    }

    /// One sentence for the log, `check` and `admin status`: what is held
    /// and that it must be replaced. Empty when nothing is held.
    pub fn sentence(&self, backend: &str, default: &str) -> String {
        if self.is_empty() {
            return String::new();
        }
        let on = self.spaces_on(backend, default);
        let names = |names: &[&str]| -> String {
            const SHOWN: usize = 20;
            let mut shown: Vec<String> =
                names.iter().take(SHOWN).map(|n| format!("`{n}`")).collect();
            if names.len() > SHOWN {
                shown.push(format!("{} more", names.len() - SHOWN));
            }
            shown.join(", ")
        };
        let all: Vec<&str> = self.secret_spaces.iter().map(|(n, _)| n.as_str()).collect();
        let count = |n: usize, one: &str, many: &str| {
            if n == 1 {
                format!("1 {one}")
            } else {
                format!("{n} {many}")
            }
        };
        let spaces = if all.is_empty() {
            "no space secrets".to_owned()
        } else {
            format!(
                "the secrets of {} ({} of them on `{backend}`{}): {}",
                count(all.len(), "space", "spaces"),
                on.len(),
                if on.is_empty() {
                    ""
                } else {
                    ", where other content runs beside them"
                },
                names(&all)
            )
        };
        format!(
            "The Hub holds {spaces}, {} and {}. These must be treated as readable by any \
             content on `{backend}` and replaced: new values for the secrets, a new client \
             secret at each provider, and each user connecting again.",
            count(self.integrations, "integration", "integrations"),
            count(self.connections, "user's connection", "users' connections"),
        )
    }
}

/// What the Hub learns each time a backend establishes its protections:
/// it records them (`protection_checks`), sets the gauge, and writes
/// `backend.unprotected` at start for each unprotected backend and later
/// when a probe finds one that was not. A probe that did not answer is
/// not recorded and changes nothing the safeguards read ([`Decided`]).
pub struct Observer {
    store: HubStore,
    events: Arc<dyn EventSink>,
    metrics: Option<Metrics>,
    /// The kind of each backend, as the configuration writes it.
    kinds: HashMap<String, String>,
    /// Whether each backend was unprotected when last observed.
    seen: Mutex<HashMap<String, bool>>,
    decided: Arc<Decided>,
    /// `[safeguards] allow_unprotected`.
    allow_unprotected: bool,
    /// The default backend's name, where a space on none yet goes.
    default: String,
}

impl Observer {
    pub fn new(
        store: HubStore,
        events: Arc<dyn EventSink>,
        metrics: Option<Metrics>,
        kinds: HashMap<String, String>,
        config: &HubConfig,
    ) -> Self {
        Self {
            store,
            events,
            metrics,
            kinds,
            seen: Mutex::default(),
            decided: Arc::default(),
            allow_unprotected: config.safeguards.allow_unprotected,
            default: config.default_backend().name.clone(),
        }
    }

    /// The last decided protections, for the [`App`] to read.
    pub fn decided(&self) -> Arc<Decided> {
        Arc::clone(&self.decided)
    }

    /// Starts `name` from its last recorded check, when the backend of
    /// that name is of the same kind as then. Called once, at start,
    /// before the backend establishes anything. A check that exists but
    /// cannot be read starts it [`untrusted`], and says so in the log.
    pub async fn start_from_record(&self, name: &str) {
        let kind = self.kinds.get(name).cloned().unwrap_or_default();
        let check = match self.store.protections(name).await {
            Ok(Some(check)) => check,
            Ok(None) => return,
            Err(e) => {
                self.start_untrusted(name, &kind, &e.to_string());
                return;
            }
        };
        if self.kinds.get(name).is_some_and(|kind| *kind != check.kind) {
            return;
        }
        match read_record(&check) {
            Ok((caps, at)) => self.decided.seed(name, caps, at),
            Err(e) => self.start_untrusted(name, &kind, &e),
        }
    }

    /// What the backend `name` recorded at its last establishment, for
    /// its kind to compare (C83): `None` without a record, with one that
    /// cannot be read, or with one of another kind.
    pub async fn last_established(&self, name: &str) -> Option<openseat_exec::LastEstablished> {
        let check = self.store.protections(name).await.ok()??;
        if self.kinds.get(name).is_some_and(|kind| *kind != check.kind) {
            return None;
        }
        let (capabilities, _) = read_record(&check).ok()?;
        Some(openseat_exec::LastEstablished {
            hub_version: check.hub_version,
            kind_version: check.kind_version,
            capabilities,
        })
    }

    fn start_untrusted(&self, name: &str, kind: &str, why: &str) {
        tracing::error!(
            backend = %name,
            "{UNREADABLE_RECORD} ({why}): `distinct_identity` and `fs_isolation` are held \
             missing until a probe decides them, so the safeguards apply until then"
        );
        self.decided.seed(name, untrusted(kind), DecidedAt::new());
    }

    /// Takes what the backend `name` declares after a probe. `probed`:
    /// whether the probe answered; one that did not changes nothing and
    /// is not recorded. `at_start` writes the event for an unprotected
    /// backend whatever was seen before.
    ///
    /// What a probe decided is recorded before the safeguards read it, so
    /// that the next start never begins from an older record than what
    /// was acted on. When it cannot be recorded, only what is stricter
    /// than before is taken.
    pub async fn established(
        &self,
        name: &str,
        caps: &Capabilities,
        kind_version: String,
        at_start: bool,
        probed: bool,
    ) {
        let now = crate::state::now_ms();
        let caps = if probed {
            let (next, at) = self.decided.next(name, caps, now);
            let check = ProtectionCheck {
                backend: name.to_owned(),
                kind: self
                    .kinds
                    .get(name)
                    .cloned()
                    .unwrap_or_else(|| next.kind.clone()),
                checked_at: now,
                hub_version: openseat_types::VERSION.to_owned(),
                kind_version,
                result: record_of(&next, &at),
            };
            match self.store.record_protections(&check).await {
                Ok(()) => {
                    self.decided.take(name, next.clone(), at);
                    next
                }
                Err(e) => {
                    tracing::error!(
                        backend = %name,
                        "what the backend established cannot be recorded: {e}; only what is \
                         stricter than before is taken"
                    );
                    self.decided.take_stricter(name, next, at)
                }
            }
        } else {
            self.decided.effective(name, caps)
        };
        let missing = missing_or_partial(&caps);
        // The count of protections last decided missing or partial: kept
        // while a probe leaves them pending, 0 only when none was ever
        // found so.
        if let Some(metrics) = &self.metrics {
            metrics.set_backend_unprotected(name, missing.len() as u64);
        }
        let unprotected = caps.unprotected();
        let was = self
            .seen
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(name.to_owned(), unprotected);
        if unprotected && (at_start || was != Some(true)) {
            let names: Vec<&str> = missing.iter().map(|p| p.as_str()).collect();
            let exposure = match Exposure::of(&self.store).await {
                Ok(exposure) => Some(exposure),
                Err(e) => {
                    tracing::warn!(backend = %name, "{e}");
                    None
                }
            };
            let held = exposure
                .as_ref()
                .map(|exposure| exposure.sentence(name, &self.default))
                .unwrap_or_default();
            if !at_start {
                tracing::error!(
                    backend = %name,
                    "{}",
                    found_unprotected(&names, self.allow_unprotected, &held)
                );
            } else if !held.is_empty() {
                tracing::error!(backend = %name, "the backend is unprotected. {held}");
            }
            let mut detail = serde_json::json!({
                "backend": name,
                "missing": names,
                "at_start": at_start,
            });
            if let Some(exposure) = &exposure {
                detail["held"] = serde_json::json!({
                    "spaces_with_secrets": exposure.secret_spaces.len(),
                    "spaces_with_secrets_here": exposure.spaces_on(name, &self.default).len(),
                    "spaces": exposure
                        .secret_spaces
                        .iter()
                        .map(|(space, _)| space.as_str())
                        .collect::<Vec<_>>(),
                    "integrations": exposure.integrations,
                    "connections": exposure.connections,
                });
            }
            self.events
                .record(Event::new("backend.unprotected", now).detail(detail));
        }
    }
}

/// The error logged when a probe finds a backend unprotected on a running
/// Hub: what it lacks, what the Hub does now, which depends on
/// `allow_unprotected`, and what it holds (`held`, from [`Exposure`]).
pub fn found_unprotected(lacking: &[&str], allow_unprotected: bool, held: &str) -> String {
    let then = if allow_unprotected {
        "`[safeguards] allow_unprotected` is set, so external tokens are still given and \
         secrets, integrations and connections still stored: every publisher gets every \
         external token. The Hub goes on."
    } else {
        "No external token is given, and no secret, integration or connection is stored, until \
         it is protected again. The Hub goes on."
    };
    let mut line = format!(
        "the backend is now found unprotected: content there could read what the Hub's user \
         reads ({}). {then}",
        lacking.join(", ")
    );
    if !held.is_empty() {
        line.push(' ');
        line.push_str(held);
    }
    line
}

/// Lets the Hub's deployer ask, before a first deployment makes its space
/// `public` from the project file, whether spaces may be public here
/// (C50): the same answer as `PUT /access` gives.
///
/// Also lets it ask, before a space moves, whether the target is
/// unprotected while the safeguards apply (C114).
pub fn connect_deployer(app: &Arc<App>) {
    let weak = Arc::downgrade(app);
    app.deployer
        .set_public_check(Arc::new(move || match weak.upgrade() {
            Some(app) => crate::api::spaces::public_refusal(&app),
            // A Hub that is going away makes no space public.
            None => Err(Error::new(
                ErrorCode::IsolationProtectionMissing,
                "the Hub is stopping; no space is made public",
            )),
        }));
    let weak = Arc::downgrade(app);
    app.deployer
        .set_unprotected_check(Arc::new(move |name| match weak.upgrade() {
            Some(app) => !app.config.safeguards.allow_unprotected && app.backend_unprotected(name),
            // A Hub that is going away moves nothing onto a backend it
            // can no longer judge.
            None => true,
        }));
    app.deployer.set_may_rebuild(Arc::new(RebuildCheck {
        app: Arc::downgrade(app),
    }));
    app.deployer
        .set_may_set_visibility(Arc::new(VisibilityCheck {
            app: Arc::downgrade(app),
        }));
    app.deployer.set_may_deploy_binary(Arc::new(BinaryCheck {
        app: Arc::downgrade(app),
    }));
    app.deployer.set_may_deploy(Arc::new(DeployCheck {
        app: Arc::downgrade(app),
    }));
}

/// Whether the account that deploys may set the space's visibility, by the
/// check `PUT /access` makes (AC-18): `Auth::may_set_visibility_now`.
struct VisibilityCheck {
    app: std::sync::Weak<App>,
}

impl openseat_deploy::MaySetVisibility for VisibilityCheck {
    fn may_set_visibility(
        &self,
        user: openseat_types::id::UserId,
        space: openseat_types::id::SpaceId,
        to: openseat_types::project::Visibility,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + '_>> {
        Box::pin(async move {
            // A Hub that is going away, or an answer that cannot be had,
            // is a refusal.
            let Some(app) = self.app.upgrade() else {
                return false;
            };
            matches!(
                app.auth.may_set_visibility_now(user, space, to).await,
                Ok(Some(true))
            )
        })
    }
}

/// Whether the account that started a rebuild may still rebuild: it is
/// enabled and holds `server.rebuilds.manage` by a role, directly or
/// through a group.
struct RebuildCheck {
    app: std::sync::Weak<App>,
}

impl openseat_deploy::rebuild::MayRebuild for RebuildCheck {
    fn may_rebuild(
        &self,
        user: openseat_types::id::UserId,
        space: Option<openseat_types::id::SpaceId>,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Option<openseat_deploy::rebuild::RebuildMay>>
                + Send
                + '_,
        >,
    > {
        use openseat_deploy::rebuild::RebuildMay;
        use openseat_types::permissions::Perm;
        Box::pin(async move {
            // A Hub that is going away cannot say.
            let app = self.app.upgrade()?;
            let Some((server, in_space)) = app.auth.user_permissions_now(user, space).await.ok()?
            else {
                return Some(RebuildMay::NotAtAll);
            };
            if !server.contains(Perm::ServerRebuildsManage) {
                return Some(RebuildMay::NotAtAll);
            }
            if space.is_none() {
                return Some(RebuildMay::Yes);
            }
            // A space that is gone (deleted during a rebuild) is one the
            // account cannot open.
            let held = in_space.unwrap_or(openseat_types::permissions::PermSet::EMPTY);
            Some(if !held.contains(Perm::SpaceOpen) {
                RebuildMay::CannotOpen
            } else if !held.contains(Perm::SpaceDeploy) {
                RebuildMay::NoDeploy
            } else {
                RebuildMay::Yes
            })
        })
    }
}

/// Whether an account may put an uploaded program into service in a space:
/// it is enabled and its roles give it both permissions there now, directly
/// or through a group.
struct BinaryCheck {
    app: std::sync::Weak<App>,
}

impl openseat_deploy::MayDeployBinary for BinaryCheck {
    fn may_deploy_binary(
        &self,
        user: openseat_types::id::UserId,
        space: openseat_types::id::SpaceId,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Option<openseat_deploy::BinaryMay>> + Send + '_>,
    > {
        Box::pin(async move {
            // A Hub that is going away cannot say.
            let app = self.app.upgrade()?;
            binary_may(app.auth.user_permissions_now(user, Some(space)).await)
        })
    }
}

/// Whether an account may still deploy to a space: it is enabled and its
/// roles give it `space.deploy` there now, directly or through a group.
struct DeployCheck {
    app: std::sync::Weak<App>,
}

impl openseat_deploy::MayDeploy for DeployCheck {
    fn may_still_deploy(
        &self,
        user: openseat_types::id::UserId,
        space: openseat_types::id::SpaceId,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Option<bool>> + Send + '_>> {
        Box::pin(async move {
            // A Hub that is going away cannot say.
            let app = self.app.upgrade()?;
            let held = app.auth.user_permissions_now(user, Some(space)).await;
            Some(binary_may(held)? != openseat_deploy::BinaryMay::NoDeploy)
        })
    }
}

/// What the account's permissions now (`Auth::user_permissions_now`) answer.
/// `None` when they could not be read, which refuses.
fn binary_may(
    held: Result<
        Option<(
            openseat_types::permissions::PermSet,
            Option<openseat_types::permissions::PermSet>,
        )>,
        Error,
    >,
) -> Option<openseat_deploy::BinaryMay> {
    use openseat_deploy::BinaryMay;
    use openseat_types::permissions::{Perm, PermSet};
    // An account that is gone or disabled, or a space that is gone, gives
    // nothing.
    let in_space = held
        .ok()?
        .and_then(|(_, in_space)| in_space)
        .unwrap_or(PermSet::EMPTY);
    Some(if !in_space.contains(Perm::SpaceDeploy) {
        BinaryMay::NoDeploy
    } else if !in_space.contains(Perm::SpaceDeployBinary) {
        BinaryMay::NoDeployBinary
    } else {
        BinaryMay::Yes
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// RS-38: both permissions of the space, held by the account now; an
    /// answer that cannot be had is not one that lets it through.
    #[tokio::test]
    async fn an_account_brings_a_program_only_by_both_permissions_and_a_failed_read_refuses() {
        use openseat_deploy::{BinaryMay, MayDeployBinary};
        use openseat_types::permissions::{Perm, PermSet};
        let none = PermSet::EMPTY;
        let deploy = none.with(Perm::SpaceDeploy);
        let binary = none.with(Perm::SpaceDeployBinary);
        for (in_space, says) in [
            (deploy | binary, BinaryMay::Yes),
            (deploy, BinaryMay::NoDeployBinary),
            (binary, BinaryMay::NoDeploy),
            (none, BinaryMay::NoDeploy),
        ] {
            // What it holds of the server's says nothing of the space.
            for server in [none, deploy | binary] {
                assert_eq!(
                    binary_may(Ok(Some((server, Some(in_space))))),
                    Some(says),
                    "{in_space:?}"
                );
            }
        }
        // The space is gone; the account is gone or disabled.
        assert_eq!(
            binary_may(Ok(Some((deploy | binary, None)))),
            Some(BinaryMay::NoDeploy)
        );
        assert_eq!(binary_may(Ok(None)), Some(BinaryMay::NoDeploy));
        // The roles or the database cannot be read; the Hub is going away.
        let unread = Error::new(
            ErrorCode::StorageDatabaseUnavailable,
            "the database is closed",
        );
        assert_eq!(binary_may(Err(unread)), None);
        let gone = BinaryCheck {
            app: std::sync::Weak::new(),
        };
        let (user, space) = (
            openseat_types::id::UserId::new(),
            openseat_types::id::SpaceId::new(),
        );
        assert_eq!(gone.may_deploy_binary(user, space).await, None);
    }

    #[test]
    fn the_line_of_a_backend_found_unprotected_says_what_allow_unprotected_changes() {
        let without = found_unprotected(&["distinct_identity"], false, "");
        assert!(without.contains("(distinct_identity)"), "{without}");
        assert!(without.contains("No external token is given"), "{without}");
        assert!(!without.contains("allow_unprotected"), "{without}");
        let with = found_unprotected(&["distinct_identity"], true, "");
        assert!(!with.contains("No external token is given"), "{with}");
        assert!(with.contains("allow_unprotected` is set"), "{with}");
        assert!(
            with.contains("every publisher gets every external token"),
            "{with}"
        );
    }

    #[test]
    fn what_is_held_is_counted_and_named_never_shown() {
        let exposure = Exposure {
            secret_spaces: vec![
                ("a".to_owned(), Some("default".to_owned())),
                ("b".to_owned(), None),
                ("c".to_owned(), Some("other".to_owned())),
            ],
            integrations: 1,
            connections: 2,
        };
        let line = exposure.sentence("default", "default");
        assert!(
            line.contains("the secrets of 3 spaces (2 of them on `default`"),
            "{line}"
        );
        assert!(line.contains("`a`, `b`, `c`"), "{line}");
        assert!(
            line.contains("1 integration and 2 users' connections"),
            "{line}"
        );
        assert!(
            line.contains("treated as readable by any content on `default` and replaced"),
            "{line}"
        );
        assert_eq!(Exposure::default().sentence("default", "default"), "");
    }

    #[test]
    fn a_pending_protection_keeps_what_was_decided_and_a_decided_one_replaces_it() {
        use openseat_exec::{Established, Protection};
        let set = |state: Established| {
            let mut caps = Capabilities::uniform("k", &Established::Tested);
            let report = caps
                .protections
                .iter_mut()
                .find(|r| r.protection == Protection::DistinctIdentity)
                .unwrap();
            report.instances = state.clone();
            report.builds = state;
            caps
        };
        let decided = Decided::default();
        // A probe that answered and was recorded.
        let probe = |live: &Capabilities, now: i64| {
            let (caps, at) = decided.next("b", live, now);
            decided.take("b", caps.clone(), at);
            caps
        };
        // Never decided: pending stays pending.
        let pending = Capabilities::uniform("k", &Established::pending("no helper"));
        assert!(!decided.effective("b", &pending).unprotected());
        // Found missing, then a probe that leaves it pending.
        let missing = set(Established::missing("one user"));
        assert!(probe(&missing, 1).unprotected());
        assert!(decided.effective("b", &pending).unprotected());
        assert!(probe(&pending, 2).unprotected());
        // Decided again: present.
        assert!(!probe(&set(Established::Tested), 3).unprotected());
        assert!(!decided.effective("b", &pending).unprotected());
    }

    /// The time kept for a protection is that of the probe that decided
    /// it, not of a later one that left it pending (N-D4).
    #[test]
    fn a_protection_is_decided_at_the_time_of_the_probe_that_decided_it() {
        use openseat_exec::{Established, Protection};
        let decided = Decided::default();
        let missing = Capabilities::uniform("k", &Established::missing("one user"));
        let pending = Capabilities::uniform("k", &Established::pending("no helper"));
        let (caps, at) = decided.next("b", &missing, 100);
        decided.take("b", caps, at);
        let (caps, at) = decided.next("b", &pending, 200);
        assert_eq!(
            at.get(&half(
                Protection::DistinctIdentity,
                openseat_exec::Work::Instances
            )),
            Some(&100)
        );
        decided.take("b", caps.clone(), at.clone());
        assert_eq!(
            decided.decided_at(
                "b",
                Protection::DistinctIdentity,
                openseat_exec::Work::Builds
            ),
            Some(100)
        );
        // As recorded at 200 and read at the next start.
        let check = ProtectionCheck {
            backend: "b".into(),
            kind: "k".into(),
            checked_at: 200,
            hub_version: String::new(),
            kind_version: String::new(),
            result: record_of(&caps, &at),
        };
        let (read, read_at) = read_record(&check).unwrap();
        assert_eq!(read, caps);
        assert_eq!(read_at, at);
        // A record from before `decided_at` was kept: the check's time.
        let older = ProtectionCheck {
            result: serde_json::to_string(&missing).unwrap(),
            ..check
        };
        let (_, read_at) = read_record(&older).unwrap();
        assert_eq!(
            read_at.get(&half(Protection::FsIsolation, openseat_exec::Work::Builds)),
            Some(&200)
        );
    }

    /// What a probe decided that could not be recorded is taken only where
    /// it is stricter: a protection decided missing stays missing though
    /// the probe found it present, as the next start would read it
    /// (N-D2).
    #[test]
    fn what_cannot_be_recorded_is_taken_only_where_it_is_stricter() {
        use openseat_exec::Established;
        let decided = Decided::default();
        let missing = Capabilities::uniform("k", &Established::missing("one user"));
        let present = Capabilities::uniform("k", &Established::Tested);
        let (caps, at) = decided.next("b", &missing, 1);
        decided.take("b", caps, at);
        let (caps, at) = decided.next("b", &present, 2);
        assert!(decided.take_stricter("b", caps, at).unprotected());
        // Held although the backend declares it present now.
        assert!(decided.effective("b", &present).unprotected());
        let pending = Capabilities::uniform("k", &Established::pending("no helper"));
        assert!(decided.effective("b", &pending).unprotected());
        // Found missing again and not recorded: taken.
        let (caps, at) = decided.next("b", &present, 3);
        decided.take("b", caps, at);
        let (caps, at) = decided.next("b", &missing, 4);
        assert!(decided.take_stricter("b", caps, at).unprotected());
        assert!(decided.effective("b", &pending).unprotected());
    }

    /// `fs_isolation` found `Partial` after it was recorded `Missing`
    /// lifts the safeguards only once recorded: not while the backend
    /// already declares it, and not when the write fails (B1).
    #[test]
    fn fs_isolation_from_missing_to_partial_lifts_nothing_until_recorded() {
        use openseat_exec::{Established, Protection};
        let with_fs = |state: Established| {
            let mut caps = Capabilities::uniform("k", &Established::Tested);
            let report = caps
                .protections
                .iter_mut()
                .find(|r| r.protection == Protection::FsIsolation)
                .unwrap();
            report.instances = state.clone();
            report.builds = state;
            caps
        };
        let missing = with_fs(Established::missing("one tree"));
        let partial = with_fs(Established::Partial {
            limit: "the data directory only".into(),
        });
        assert!(missing.unprotected());
        assert!(!partial.unprotected());
        let decided = Decided::default();
        let (caps, at) = decided.next("b", &missing, 1);
        decided.take("b", caps, at);
        // Declared, not recorded yet.
        assert!(decided.effective("b", &partial).unprotected());
        // The write fails.
        let (caps, at) = decided.next("b", &partial, 2);
        assert!(decided.take_stricter("b", caps, at).unprotected());
        assert!(decided.effective("b", &partial).unprotected());
        // Recorded: lifted.
        let (caps, at) = decided.next("b", &partial, 3);
        decided.take("b", caps, at);
        assert!(!decided.effective("b", &partial).unprotected());
    }

    /// A record that cannot be read holds `distinct_identity` and
    /// `fs_isolation` missing until a probe decides them (N-D2).
    #[test]
    fn an_unreadable_record_holds_the_two_protections_missing() {
        use openseat_exec::{Established, Protection};
        let decided = Decided::default();
        decided.seed("b", untrusted("k"), DecidedAt::new());
        let pending = Capabilities::uniform("k", &Established::pending("no helper"));
        let held = decided.effective("b", &pending);
        assert!(held.unprotected());
        assert_eq!(
            missing_or_partial(&held),
            vec![Protection::FsIsolation, Protection::DistinctIdentity]
        );
        let present = Capabilities::uniform("k", &Established::Tested);
        let (caps, at) = decided.next("b", &present, 1);
        decided.take("b", caps, at);
        assert!(!decided.effective("b", &pending).unprotected());
    }
}
