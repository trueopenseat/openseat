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

use crate::config;
use crate::state::now_ms;
use openseat_store::model::BackendRow;
use openseat_store::repo::{BackendRepo, EventRepo};
use openseat_store::sqlite::SqliteStore;
use openseat_types::api::backends::BackendState;
use openseat_types::config::HubConfig;
use openseat_types::event::Event;
use serde_json::json;

/// The offline commands' note for a database that a running Hub holds.
const STOP_FIRST: &str = "Run it while the Hub service is stopped, then start the Hub.";

/// Records the configured backends, as (name, kind), and puts right what
/// the database records about them, before anything else of the Hub
/// reads a backend. Returns the lines to log.
///
/// Refuses the start for a default backend recorded as `closed`, for a
/// name recorded with another kind, and at the first start after the
/// upgrade for rows of before when the default is of another kind than
/// the one earlier stages ran on.
pub async fn at_start(
    store: &SqliteStore,
    config: &HubConfig,
    configured: &[(String, String)],
    now: i64,
) -> Result<Vec<String>, String> {
    let recorded = store
        .backends()
        .await
        .map_err(|e| format!("the backends cannot be read: {e}"))?;
    let default = config.default_backend();
    if let Some(row) = recorded.iter().find(|r| r.name == default.name)
        && row.state == BackendState::Closed
    {
        return Err(format!(
            "the default backend `{0}` is closed in the database: it takes no new spaces, and \
             the default must. Either move `default = true` back to the backend that had it, \
             or open `{0}` with `openseat-hub backend open {0}` while the Hub is stopped, then \
             start the Hub",
            default.name
        ));
    }
    // No backend recorded yet: the first start after migration 17, or of
    // a new installation, which has nothing to assign.
    let first = recorded.is_empty();
    let unassigned = if first {
        store
            .unassigned()
            .await
            .map_err(|e| format!("the spaces cannot be read: {e}"))?
    } else {
        0
    };
    if unassigned > 0 && !default.kind.ran_earlier_stages() {
        return Err(format!(
            "{unassigned} space(s) of this database were deployed before backends could be \
             chosen, and the default backend `{0}` is of the kind `{1}`, where they never ran. \
             Choose their backend with `openseat-hub backend assign <name>` while the Hub is \
             stopped (for example `openseat-hub backend assign {0}`), then start the Hub",
            default.name,
            default.kind.as_str()
        ));
    }
    let clashes = store
        .sync_backends(configured, now)
        .await
        .map_err(|e| format!("the backends cannot be recorded: {e}"))?;
    if let Some(clash) = clashes.first() {
        return Err(format!(
            "the backend `{}` is of kind `{}` in `[[backends]]`, and the database records it \
             as `{}`. A backend keeps its kind: give the new one another name",
            clash.name, clash.configured, clash.recorded
        ));
    }
    let mut lines = Vec::new();
    if unassigned > 0 {
        let spaces = assign(store, &default.name, None).await?;
        lines.push(format!(
            "the {spaces} deployed space(s) of before the upgrade are on the default backend \
             `{}`",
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

/// Gives the rows of before the upgrade to `name` and records it once, as
/// `backend.assigned`. Returns how many spaces it assigned.
async fn assign(store: &SqliteStore, name: &str, by: Option<&str>) -> Result<u64, String> {
    let now = now_ms();
    let spaces = store
        .assign_unassigned(name, now)
        .await
        .map_err(|e| format!("the spaces cannot be assigned to `{name}`: {e}"))?;
    let mut detail = json!({ "backend": name, "spaces": spaces });
    if let Some(by) = by {
        detail["by"] = json!(by);
    }
    store
        .insert_events(&[Event::new("backend.assigned", now).detail(detail)])
        .await
        .map_err(|e| format!("the assignment cannot be recorded: {e}"))?;
    Ok(spaces)
}

/// Opens the database for an offline command. A running Hub holds it.
async fn open_store(config: &HubConfig, command: &str) -> Result<SqliteStore, String> {
    let layout = config::layout(config);
    SqliteStore::open(&layout.database(), now_ms())
        .await
        .map_err(|e| format!("the database cannot be opened: {e}\n`{command}`: {STOP_FIRST}"))
}

/// `openseat-hub backend open <name>`: the way out of C59's refusal of a
/// closed default. Returns what to print.
pub async fn open_offline(config: &HubConfig, name: &str) -> Result<String, String> {
    let command = format!("openseat-hub backend open {name}");
    let store = open_store(config, &command).await?;
    let opened = open_in(&store, name).await;
    store.close().await;
    opened
}

async fn open_in(store: &SqliteStore, name: &str) -> Result<String, String> {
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
    let store = open_store(config, &command).await?;
    let assigned = assign_in(&store, name, &command).await;
    store.close().await;
    assigned
}

async fn assign_in(store: &SqliteStore, name: &str, command: &str) -> Result<String, String> {
    let recorded = store
        .backends()
        .await
        .map_err(|e| format!("the backends cannot be read: {e}"))?;
    if !recorded.is_empty() {
        return Err(
            "the database records backends already: the upgrade's assignment was made at an \
             earlier start, and a space on no backend now chooses its own at its first \
             deployment. Nothing is assigned"
                .to_owned(),
        );
    }
    let unassigned = store
        .unassigned()
        .await
        .map_err(|e| format!("the spaces cannot be read: {e}"))?;
    if unassigned == 0 {
        return Ok("No space waits for a backend; nothing is assigned.\n".to_owned());
    }
    let spaces = assign(store, name, Some(command)).await?;
    Ok(format!(
        "{spaces} space(s), with their versions and environments, are on the backend `{name}`. \
         Start the Hub.\n"
    ))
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
