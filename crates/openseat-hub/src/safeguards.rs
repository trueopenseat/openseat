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
use openseat_store::model::ProtectionCheck;
use openseat_store::model::Space;
use openseat_store::repo::BackendRepo;
use openseat_store::sqlite::SqliteStore;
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
        match self.capabilities(&name) {
            Some(caps) => config_protections(&missing_or_partial(&caps)),
            None => Protection::ALL.to_vec(),
        }
    }

    /// Whether the backend `name` is unprotected now (C50), whatever
    /// `allow_unprotected` says. A name that is not configured is not one
    /// of the Hub's backends, and runs nothing here.
    pub fn backend_unprotected(&self, name: &str) -> bool {
        self.capabilities(name)
            .is_some_and(|caps| caps.unprotected())
    }

    /// The backends of the Hub that are unprotected now, the default first.
    pub fn unprotected_backends(&self) -> Vec<String> {
        let default = self.backends.default_name();
        let mut names = self.backends.names();
        names.sort_by_key(|name| *name != default);
        names
            .into_iter()
            .filter(|name| self.backend_unprotected(name))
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
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stored {
    pub integrations: usize,
    pub connections: usize,
    pub secrets: usize,
}

impl Stored {
    /// Counts what the store holds.
    pub async fn of(store: &SqliteStore) -> Result<Self, String> {
        use openseat_store::repo::IntegrationRepo;
        let why = |e: openseat_store::repo::StoreError| {
            format!("what the database holds cannot be read: {e}")
        };
        Ok(Self {
            integrations: store.list_integrations().await.map_err(why)?.len(),
            connections: store.list_connections().await.map_err(why)?.len(),
            secrets: store.list_all_secrets().await.map_err(why)?.len(),
        })
    }

    fn parts(self) -> Vec<String> {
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
             loopback `server.listen` and `server.hub_host = \"localhost\"`, delete the \
             secrets, integrations and connections, and remove the setting again. Or start \
             from an empty data directory.",
        );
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

/// What the Hub learns each time a backend establishes its protections:
/// it records them (`protection_checks`), sets the gauge, and writes
/// `backend.unprotected` at start for each unprotected backend and later
/// when a probe finds one that was not.
pub struct Observer {
    store: SqliteStore,
    events: Arc<dyn EventSink>,
    metrics: Option<Metrics>,
    /// The kind of each backend, as the configuration writes it.
    kinds: HashMap<String, String>,
    /// Whether each backend was unprotected when last observed.
    seen: Mutex<HashMap<String, bool>>,
}

impl Observer {
    pub fn new(
        store: SqliteStore,
        events: Arc<dyn EventSink>,
        metrics: Option<Metrics>,
        kinds: HashMap<String, String>,
    ) -> Self {
        Self {
            store,
            events,
            metrics,
            kinds,
            seen: Mutex::default(),
        }
    }

    /// Takes what the backend `name` established. `at_start` writes the
    /// event for an unprotected backend whatever was seen before.
    pub async fn established(
        &self,
        name: &str,
        caps: &Capabilities,
        kind_version: String,
        at_start: bool,
    ) {
        let now = crate::state::now_ms();
        let missing = missing_or_partial(caps);
        if let Some(metrics) = &self.metrics {
            metrics.set_backend_unprotected(name, missing.len() as u64);
        }
        let check = ProtectionCheck {
            backend: name.to_owned(),
            kind: self
                .kinds
                .get(name)
                .cloned()
                .unwrap_or_else(|| caps.kind.clone()),
            checked_at: now,
            hub_version: openseat_types::VERSION.to_owned(),
            kind_version,
            result: serde_json::to_string(caps).unwrap_or_default(),
        };
        if let Err(e) = self.store.record_protections(&check).await {
            tracing::warn!(backend = %name, "what the backend established cannot be recorded: {e}");
        }
        let unprotected = caps.unprotected();
        let was = self
            .seen
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(name.to_owned(), unprotected);
        if unprotected && (at_start || was != Some(true)) {
            let names: Vec<&str> = missing.iter().map(|p| p.as_str()).collect();
            if !at_start {
                tracing::error!(
                    backend = %name,
                    "the backend is now found unprotected: content there could read what the \
                     Hub's user reads ({}). No external token is given, and no secret, \
                     integration or connection is stored, until it is protected again. The \
                     Hub goes on.",
                    names.join(", ")
                );
            }
            self.events.record(
                Event::new("backend.unprotected", now).detail(serde_json::json!({
                    "backend": name,
                    "missing": names,
                    "at_start": at_start,
                })),
            );
        }
    }
}
