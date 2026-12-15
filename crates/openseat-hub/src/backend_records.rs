//! What the database records of backends, at each start and in the
//! offline commands (stage 4, C32, C59, C60).
//!
//! At start, before anything reads the backend of a space, a version, a
//! run or an environment:
//!
//! - a default backend that the database records as `closed` refuses the
//!   start, naming both ways out (C59);
//! - at the first start after migration 17, the rows of before are given
//!   to the default backend when it is of the kind earlier stages ran on;
//!   otherwise the start is refused, naming `openseat-hub backend assign`
//!   (C60);
//! - spaces on a backend that is no longer configured are named in the
//!   log, and so is a recorded name that looks renamed (C32).
//!
//! `openseat-hub backend open <name>` and `assign <name>` are the ways
//! out. They open the database themselves, which a running Hub holds, so
//! they run only while the Hub is stopped, as `init-admin` does.

use crate::state::now_ms;
use openseat_store::HubStore;
use openseat_store::model::{AtStart, BackendRow, BackendsAtStart};
use openseat_store::repo::{BackendRepo, EventRepo};
use openseat_types::api::backends::BackendState;
use openseat_types::config::HubConfig;
use openseat_types::event::Event;
use serde_json::json;

/// The offline commands' note for a database that a running Hub holds.
const STOP_FIRST: &str =
    "Run it while the Hub service is stopped on every node of this database, then start the Hubs.";

/// Records the configured backends, as (name, kind), and puts right what
/// the database records about them, before anything else of the Hub
/// reads a backend. Returns the lines to log.
///
/// Refuses the start for a default backend recorded as `closed`, for a
/// name recorded with another kind, and at the first start after the
/// upgrade for rows of before when the default is of another kind than
/// the one earlier stages ran on.
pub async fn at_start(
    store: &HubStore,
    config: &HubConfig,
    configured: &[(String, String)],
    now: i64,
) -> Result<Vec<String>, String> {
    // What was recorded before this start, for the notes on missing
    // backends. Read only: the decisions are made in the store's
    // transaction below.
    let recorded = store
        .backends()
        .await
        .map_err(|e| format!("the backends cannot be read: {e}"))?;
    let default = config.default_backend();
    // The check of a closed default, the assignment of the rows of before
    // the upgrade with its event, and the recording of the backends are
    // one transaction: a start that fails or is cut off at any point
    // changes nothing, and the next start decides again (C59, C60).
    let outcome = store
        .record_backends_at_start(BackendsAtStart {
            configured,
            default: &default.name,
            default_takes_spaces: default.kind.ran_earlier_stages(),
            now,
        })
        .await
        .map_err(|e| format!("the backends cannot be recorded: {e}"))?;
    let (assigned, environments) = match outcome {
        AtStart::Recorded {
            assigned,
            environments,
        } => (assigned, environments),
        AtStart::DefaultClosed => {
            return Err(format!(
                "the default backend `{0}` is closed in the database: it takes no new spaces, \
                 and the default must. Either move `default = true` back to the backend that \
                 had it, or open `{0}` with `openseat-hub backend open {0}` while the Hub is \
                 stopped, then start the Hub",
                default.name
            ));
        }
        AtStart::SpacesWait(spaces) => {
            return Err(format!(
                "{spaces} space(s) of this database were deployed before backends could be \
                 chosen, and the default backend `{0}` is of the kind `{1}`, where they never \
                 ran. Choose their backend with `openseat-hub backend assign <name>` while the \
                 Hub is stopped (for example `openseat-hub backend assign {0}`), then start \
                 the Hub",
                default.name,
                default.kind.as_str()
            ));
        }
        AtStart::Clash(clash) => {
            return Err(format!(
                "the backend `{}` is of kind `{}` in `[[backends]]`, and the database records \
                 it as `{}`. A backend keeps its kind: give the new one another name",
                clash.name, clash.configured, clash.recorded
            ));
        }
    };
    let mut lines = Vec::new();
    if let Some(spaces) = assigned {
        lines.push(format!(
            "the {spaces} deployed space(s) of before the upgrade, with every version and \
             environment of before, are on the default backend `{}`",
            default.name
        ));
    }
    // Given at this start because they had none (C129(4)); the event
    // `backend.assigned` says so too.
    if environments > 0 {
        lines.push(format!(
            "{environments} environment(s) recorded on no backend were given the default \
             backend `{}`",
            default.name
        ));
    }
    let counts = store
        .space_counts()
        .await
        .map_err(|e| format!("the spaces of each backend cannot be read: {e}"))?;
    lines.extend(missing_notes(&recorded, configured, &counts));
    Ok(lines)
}

/// What the log says of backends the database records and the
/// configuration no longer has: the spaces still on each, which are
/// unavailable until its entry is back (C32), and, when a name of the same
/// kind is new, that it may be the same backend renamed.
pub fn missing_notes(
    recorded: &[BackendRow],
    configured: &[(String, String)],
    counts: &std::collections::BTreeMap<String, u64>,
) -> Vec<String> {
    let mut notes = Vec::new();
    for row in recorded {
        if configured.iter().any(|(name, _)| *name == row.name) {
            continue;
        }
        let spaces = counts.get(&row.name).copied().unwrap_or(0);
        if spaces == 0 {
            continue;
        }
        let mut note = format!(
            "the backend `{}` is not in `[[backends]]`, and {spaces} space(s) are on it: they \
             are unavailable (`backend.missing`) and cannot be deployed or deleted until its \
             entry is put back",
            row.name
        );
        let renamed: Vec<&str> = configured
            .iter()
            .filter(|(name, kind)| *kind == row.kind && !recorded.iter().any(|r| r.name == *name))
            .map(|(name, _)| name.as_str())
            .collect();
        if let Some(new) = renamed.first() {
            note.push_str(&format!(
                ". If `{new}` is `{}` renamed, give the entry its old name back: a backend \
                 keeps its name, and instances it ran under the old name are drained",
                row.name
            ));
        }
        notes.push(note);
    }
    notes
}

/// Opens the database for an offline command. A running Hub holds it:
/// the lock on the SQLite file, or the `hub` lease on PostgreSQL (C44).
pub(crate) async fn open_store(
    config: &HubConfig,
    command: &str,
) -> Result<crate::database::Opened, String> {
    crate::database::open_for_command(config, command)
        .await
        .map_err(|e| format!("the database cannot be opened: {e}\n{STOP_FIRST}"))
}

/// `openseat-hub backend open <name>`: the way out of C59's refusal of a
/// closed default. Returns what to print.
pub async fn open_offline(config: &HubConfig, name: &str) -> Result<String, String> {
    let command = format!("openseat-hub backend open {name}");
    let held = open_store(config, &command).await?;
    let opened = open_in(&held.store, name).await;
    held.finish().await;
    opened
}

async fn open_in(store: &HubStore, name: &str) -> Result<String, String> {
    let row = store
        .backends()
        .await
        .map_err(|e| format!("the backends cannot be read: {e}"))?
        .into_iter()
        .find(|r| r.name == name)
        .ok_or_else(|| {
            format!(
                "the database records no backend `{name}`; a backend is recorded at the first \
                 start that configures it, and is open then"
            )
        })?;
    if row.state == BackendState::Open {
        return Ok(format!("The backend `{name}` is open already.\n"));
    }
    let now = now_ms();
    store
        .set_backend_state(name, BackendState::Open, None, now)
        .await
        .map_err(|e| format!("the backend `{name}` cannot be opened: {e}"))?;
    store
        .insert_events(&[Event::new("backend.state_changed", now).detail(json!({
            "backend": name,
            "from": row.state.as_str(),
            "to": "open",
            "by": "openseat-hub backend open",
        }))])
        .await
        .map_err(|e| format!("the change cannot be recorded: {e}"))?;
    Ok(format!(
        "The backend `{name}` is open (it was {}). Start the Hub.\n",
        row.state
    ))
}

/// `openseat-hub backend assign <name>`: the way out of C60's refusal.
/// Gives every space deployed before the upgrade, and every version and
/// environment of before, to the configured backend `name`. Only before
/// the first start after the upgrade: afterwards a space without a
/// backend has not chosen one yet, and its first deployment chooses.
pub async fn assign_offline(config: &HubConfig, name: &str) -> Result<String, String> {
    if !openseat_exec::kinds::entries(config)
        .iter()
        .any(|entry| entry.name == name)
    {
        return Err(format!(
            "`{name}` is not a backend of the configuration; name an entry of `[[backends]]`"
        ));
    }
    let command = format!("openseat-hub backend assign {name}");
    let held = open_store(config, &command).await?;
    let assigned = assign_in(&held.store, name, &command).await;
    held.finish().await;
    assigned
}

async fn assign_in(store: &HubStore, name: &str, command: &str) -> Result<String, String> {
    let assigned = store
        .assign_before_first_start(name, Some(command), now_ms())
        .await
        .map_err(|e| format!("the spaces cannot be assigned to `{name}`: {e}"))?;
    match assigned {
        None => Err(
            "the database records backends already: the upgrade's assignment was made at an \
             earlier start, and a space on no backend now chooses its own at its first \
             deployment. Nothing is assigned"
                .to_owned(),
        ),
        Some(0) => Ok(
            "No space, version or environment waits for a backend; nothing is \
                       assigned.\n"
                .to_owned(),
        ),
        Some(spaces) => Ok(format!(
            "{spaces} space(s), with every version and environment of before, are on the \
             backend `{name}`. Start the Hub.\n"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn row(name: &str, kind: &str) -> BackendRow {
        BackendRow {
            name: name.into(),
            kind: kind.into(),
            state: BackendState::Open,
            created_at: 0,
            updated_at: 0,
            revision: 1,
            changed_by: None,
        }
    }

    fn pair(name: &str, kind: &str) -> (String, String) {
        (name.into(), kind.into())
    }

    #[test]
    fn a_missing_backend_with_spaces_is_noted_and_a_rename_is_named() {
        let recorded = [row("default", "systemd"), row("old", "process")];
        let counts = BTreeMap::from([("default".to_owned(), 3), ("old".to_owned(), 0)]);
        // The single entry renamed: its spaces are named, and so is the
        // way back.
        let notes = missing_notes(&recorded, &[pair("main", "systemd")], &counts);
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(notes[0].contains("`default` is not in `[[backends]]`, and 3 space(s)"));
        assert!(
            notes[0].contains("If `main` is `default` renamed"),
            "{}",
            notes[0]
        );
        // Removed with no name of its kind beside: no word of a rename.
        let notes = missing_notes(&recorded, &[pair("t", "process")], &counts);
        assert_eq!(notes.len(), 1);
        assert!(!notes[0].contains("renamed"), "{}", notes[0]);
        // Configured, or with no space: nothing to say.
        assert!(missing_notes(&recorded, &[pair("default", "systemd")], &counts).is_empty());
    }
}
