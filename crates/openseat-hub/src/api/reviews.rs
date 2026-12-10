//! Reviews (dashboard, piece D3a3; design `dashboard.md`, §5, DB-5).
//!
//! The dashboard's token may not change settings or secrets. It prepares a
//! review of the change instead (`POST /reviews`); the person reads it in
//! words the Hub wrote and agrees to it on a page of the Hub's own
//! ([`crate::web::review`]); the Hub then makes the changes **as the
//! person, by their session**, each as the handler of the ordinary route
//! would make it, on the condition that the space still has the revision
//! the review noted. Nothing here makes a session or a token "recently
//! signed in" (DB-5): a review reads the session and never writes it.
//!
//! Only two kinds of change have words yet: settings of the first strength
//! (*Confirm*: capacity, retention, the session limits, resources other
//! than the network, a job's timeout, concurrency and retries) and
//! secrets. Every other change has no words and so no review: the token
//! gets `auth.review_required` as before (D3a4 adds the rest).

use super::{ApiResult, Caller, Ctx, IfMatch, Json, Query, Role, created, invalid, ok, space_for};
use crate::safeguards::Asked;
use crate::state::App;
use axum::extract::{Path, State};
use axum::response::Response;
use openseat_auth::Principal;
use openseat_store::model::Review as Row;
use openseat_store::repo::{AccessRepo, ReviewRepo, SpaceRepo};
use openseat_types::api::Timestamp;
use openseat_types::api::reviews::{
    MAX_CHANGES, MAX_WAITING, PrepareReview, REVIEW_SECS, Review, ReviewChange, ReviewState,
    is_simple_return,
};
use openseat_types::api::secrets::{DeleteSecretQuery, PutSecret};
use openseat_types::api::spaces::UpdateSpace;
use openseat_types::api::tokens::Needed;
use openseat_types::id::SpaceName;
use openseat_types::settings::SpaceSettings;
use openseat_types::{Error, ErrorCode};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::Arc;

/// The page of a review, on the Hub's own host.
pub fn page_path(id: &str) -> String {
    format!("/auth/review/{id}")
}

/// What the Hub keeps of one change: what it needs to words it again and to
/// make it. A secret's value is sealed.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[allow(clippy::large_enum_variant)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Stored {
    Settings {
        #[serde(default)]
        settings: Option<SpaceSettings>,
        #[serde(default)]
        unset: Vec<String>,
        /// Each setting that changes, from what the space held.
        shown: Vec<Shown>,
    },
    SecretSet {
        name: String,
        sealed: String,
        force: bool,
        /// Whether the space has a secret of this name now.
        replaces: bool,
    },
    SecretDelete {
        name: String,
        force: bool,
        exists: bool,
    },
}

/// One setting that changes: its key, and its old and new values as text
/// that shows odd characters.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Shown {
    pub key: String,
    pub old: String,
    pub new: String,
}

/// The longest value shown whole.
const SHOWN_MAX: usize = 200;

/// `text` with every character that is not plain printable ASCII written
/// out (`\u{202e}`), so that nothing can hide in a name or a value; long
/// text is cut, with its length.
pub fn visible(text: &str) -> String {
    let mut out = String::new();
    for (i, c) in text.chars().enumerate() {
        if i >= SHOWN_MAX {
            out.push_str(&format!("… ({} characters)", text.chars().count()));
            return out;
        }
        if c == '\\' {
            out.push_str("\\\\");
        } else if c.is_ascii_graphic() || c == ' ' {
            out.push(c);
        } else {
            out.push_str(&format!("\\u{{{:04x}}}", c as u32));
        }
    }
    out
}

fn error_of(error: super::ApiError) -> Error {
    Error::new(error.0.code, error.0.message)
}

fn review_required(message: impl Into<String>) -> Error {
    Error::new(ErrorCode::AuthReviewRequired, message)
}

/// The keys of settings of the first strength: nothing in them gives lasting
/// access, runs code of someone's choosing, or reaches beyond the Hub.
fn is_confirm_key(key: &str) -> bool {
    key.starts_with("capacity.")
        || key.starts_with("retention.")
        || matches!(
            key,
            "session.session_idle_timeout"
                | "session.session_confirm_timeout"
                | "session.max_sessions_per_user"
                | "resources.cpu"
                | "resources.memory"
                | "resources.pids"
                | "job.run_timeout"
                | "job.concurrency"
                | "job.retries"
        )
}

fn flatten(prefix: &str, value: &serde_json::Value, out: &mut BTreeMap<String, serde_json::Value>) {
    match value {
        serde_json::Value::Object(map) => {
            for (key, inner) in map {
                let path = if prefix.is_empty() {
                    key.clone()
                } else {
                    format!("{prefix}.{key}")
                };
                flatten(&path, inner, out);
            }
        }
        other => {
            out.insert(prefix.to_owned(), other.clone());
        }
    }
}

fn leaves(settings: &SpaceSettings) -> BTreeMap<String, serde_json::Value> {
    let mut out = BTreeMap::new();
    let value = serde_json::to_value(settings).unwrap_or_default();
    flatten("", &value, &mut out);
    out
}

fn shown_value(value: Option<&serde_json::Value>) -> String {
    match value {
        None | Some(serde_json::Value::Null) => "the default".to_owned(),
        Some(serde_json::Value::String(text)) => visible(text),
        Some(other) => visible(&other.to_string()),
    }
}

/// The settings that change when `update` is applied, if every one is of
/// the first strength; otherwise the refusal.
fn settings_words(current: &SpaceSettings, update: &UpdateSpace) -> Result<Vec<Shown>, Error> {
    let next = update.apply(current)?;
    let (before, after) = (leaves(current), leaves(&next));
    let mut keys: Vec<&String> = before.keys().chain(after.keys()).collect();
    keys.sort();
    keys.dedup();
    let mut shown = Vec::new();
    for key in keys {
        let (old, new) = (before.get(key), after.get(key));
        let same = match (old, new) {
            (None | Some(serde_json::Value::Null), None | Some(serde_json::Value::Null)) => true,
            (a, b) => a == b,
        };
        if same {
            continue;
        }
        if !is_confirm_key(key) {
            return Err(review_required(format!(
                "The Hub has no review for a change of `{}`; make it with the `openseat` client \
                 or on the Hub's own pages.",
                visible(key)
            )));
        }
        shown.push(Shown {
            key: key.clone(),
            old: shown_value(old),
            new: shown_value(new),
        });
    }
    if shown.is_empty() {
        return Err(Error::new(
            ErrorCode::RequestInvalid,
            "The settings in this change are those the space has.",
        ));
    }
    Ok(shown)
}

fn check_secret_name(name: &str) -> Result<(), Error> {
    let mut chars = name.chars();
    let ok = chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
        && name.len() <= 200;
    if ok {
        Ok(())
    } else {
        Err(Error::new(
            ErrorCode::SettingsInvalid,
            "a secret's name is letters, digits and underscores, and does not begin with a digit",
        ))
    }
}

fn state_of(row: &Row, now: i64) -> ReviewState {
    match (&row.outcome, row.used_at) {
        (Some(done), _) if done == "done" => ReviewState::Done,
        (Some(_), _) => ReviewState::Failed,
        (None, Some(_)) => ReviewState::Waiting,
        (None, None) if row.expires_at <= now => ReviewState::Expired,
        (None, None) => ReviewState::Waiting,
    }
}

pub fn to_api(row: &Row, now: i64) -> Result<Review, Error> {
    let space = row.space_name.parse::<SpaceName>().map_err(|_| {
        Error::new(
            ErrorCode::StorageDatabaseUnavailable,
            "a review names a space that cannot be",
        )
    })?;
    Ok(Review {
        id: row.id.clone(),
        space,
        state: state_of(row, now),
        created_at: Timestamp::from_millis(row.created_at),
        expires_at: Timestamp::from_millis(row.expires_at),
        page: page_path(&row.id),
        error: row.outcome.clone().filter(|outcome| outcome != "done"),
    })
}

/// `POST /reviews`.
pub async fn create(
    State(app): State<Arc<App>>,
    caller: Caller,
    Json(body): Json<PrepareReview>,
) -> ApiResult<Response> {
    // Only the dashboard's token prepares a review (design §5): a person
    // with a token of their own makes the change with it.
    let Some(dashboard) = caller.p.dashboard else {
        return Err(review_required("only the dashboard's token prepares a review").into());
    };
    if body.changes.is_empty() || body.changes.len() > MAX_CHANGES {
        return Err(invalid(format!(
            "a review holds from one to {MAX_CHANGES} changes"
        )));
    }
    if !is_simple_return(&body.return_to) {
        return Err(invalid(
            "`return_to` is a path of the dashboard's own address: `/`, then letters, digits \
             and `-._~/`, with no `..` and no `//`",
        ));
    }
    // The person could make each change.
    let granted = space_for(
        &app,
        &caller.p,
        body.space.as_str(),
        Role::Collaborator,
        Needed::Deploy,
    )
    .await?;
    let space = granted.space;
    let id = app.auth.new_review_id()?;
    let existing: Vec<String> = app
        .store
        .list_secrets(space.id)
        .await?
        .into_iter()
        .map(|s| s.name)
        .collect();
    let mut stored = Vec::new();
    for change in &body.changes {
        stored.push(match change {
            ReviewChange::Settings { settings, unset } => {
                let update = UpdateSpace {
                    settings: settings.clone(),
                    unset: unset.clone(),
                    ..UpdateSpace::default()
                };
                let shown = settings_words(&space.settings, &update)?;
                Stored::Settings {
                    settings: settings.clone(),
                    unset: unset.clone(),
                    shown,
                }
            }
            ReviewChange::SecretSet { name, value, force } => {
                check_secret_name(name)?;
                app.refuse_unprotected(Some(&space), Asked::Secret)?;
                Stored::SecretSet {
                    name: name.clone(),
                    sealed: app.auth.seal_review_value(&id, value)?,
                    force: *force,
                    replaces: existing.contains(name),
                }
            }
            ReviewChange::SecretDelete { name, force } => {
                check_secret_name(name)?;
                Stored::SecretDelete {
                    name: name.clone(),
                    force: *force,
                    exists: existing.contains(name),
                }
            }
        });
    }
    let now = app.now();
    let row = Row {
        id,
        created_at: now,
        updated_at: now,
        revision: 1,
        session_id: dashboard.session,
        user_id: caller.user_id(),
        space_id: space.id,
        space_name: space.name.to_string(),
        space_revision: space.revision,
        return_to: body.return_to.clone(),
        changes: serde_json::to_string(&stored).expect("changes serialise to JSON"),
        from_addr: caller.ctx.client.to_string(),
        expires_at: now + REVIEW_SECS * 1000,
        used_at: None,
        outcome: None,
    };
    if !app
        .store
        .insert_review(&row, MAX_WAITING as i64, now)
        .await?
    {
        return Err(Error::new(
            ErrorCode::ReviewTooMany,
            format!(
                "this session already has {MAX_WAITING} reviews waiting; agree to one or let one \
                 run out"
            ),
        )
        .into());
    }
    Ok(created(&to_api(&row, now)?))
}

/// `GET /reviews/{id}`: only for the session that prepared it.
pub async fn get(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(id): Path<String>,
) -> ApiResult<Response> {
    let Some(dashboard) = caller.p.dashboard else {
        return Err(review_required("only the dashboard's token reads a review").into());
    };
    let row = app
        .store
        .review(&id)
        .await?
        .filter(|row| row.session_id == dashboard.session)
        .ok_or_else(|| super::not_found("review"))?;
    Ok(ok(&to_api(&row, app.now())?))
}

/// The changes of a stored review.
pub fn stored_of(row: &Row) -> Result<Vec<Stored>, Error> {
    serde_json::from_str(&row.changes).map_err(|_| {
        Error::new(
            ErrorCode::StorageDatabaseUnavailable,
            "a review's changes cannot be read",
        )
    })
}

/// The words of each change, as plain text: the page escapes them.
pub fn words(stored: &[Stored]) -> Vec<String> {
    let mut lines = Vec::new();
    for change in stored {
        match change {
            Stored::Settings { shown, .. } => {
                for s in shown {
                    lines.push(format!(
                        "The setting {} changes from {} to {}.",
                        s.key, s.old, s.new
                    ));
                }
            }
            Stored::SecretSet {
                name,
                force,
                replaces,
                ..
            } => {
                lines.push(format!(
                    "The secret {name} is {}. Its value is not shown here.{}",
                    if *replaces {
                        "given a new value, replacing the one it has"
                    } else {
                        "added, with a value"
                    },
                    instances(*force)
                ));
            }
            Stored::SecretDelete {
                name,
                force,
                exists,
            } => {
                lines.push(format!(
                    "The secret {name} is deleted{}.{}",
                    if *exists {
                        ""
                    } else {
                        " (the space has none of this name now)"
                    },
                    instances(*force)
                ));
            }
        }
    }
    lines
}

fn instances(force: bool) -> &'static str {
    if force {
        " The instances are replaced at once, without waiting for new ones to be ready."
    } else {
        ""
    }
}

/// Makes the changes of a review that was used, as `person`, by their
/// session. First the space must still have the revision the review noted
/// and be the same space; if not, nothing is done. Then each change is made
/// by the handler of its ordinary route, in order, and the first refusal
/// ends the review (the changes before it were made).
pub async fn perform(app: &Arc<App>, person: Principal, ctx: Ctx, row: &Row) -> Result<(), Error> {
    let stored = stored_of(row)?;
    let current = app.store.space_by_name(&row.space_name).await?;
    let current = current
        .filter(|space| space.id == row.space_id && space.revision == row.space_revision)
        .ok_or_else(|| {
            Error::new(
                ErrorCode::ReviewObjectChanged,
                format!(
                    "The space {} changed after this review was prepared, so none of its \
                     changes was made. Prepare the change again.",
                    visible(&row.space_name)
                ),
            )
        })?;
    let _ = current;
    for change in stored {
        let caller = || Caller::of_person(person.clone(), ctx.clone());
        let name = || Path(row.space_name.clone());
        let done = match change {
            Stored::Settings {
                settings, unset, ..
            } => {
                // Each on the revision the space has now: the first has the
                // one noted, and a later one follows an earlier of this review.
                let Some(now) = app.store.space_by_name(&row.space_name).await? else {
                    return Err(error_of(super::not_found("space with this name")));
                };
                super::spaces::update(
                    State(app.clone()),
                    caller(),
                    name(),
                    IfMatch(now.revision),
                    Json(UpdateSpace {
                        settings,
                        unset,
                        ..UpdateSpace::default()
                    }),
                )
                .await
            }
            Stored::SecretSet {
                name: secret,
                sealed,
                force,
                ..
            } => {
                let Some(value) = app.auth.open_review_value(&row.id, &sealed) else {
                    return Err(Error::new(
                        ErrorCode::StorageDatabaseUnavailable,
                        "a secret of this review cannot be opened",
                    ));
                };
                super::secrets::put(
                    State(app.clone()),
                    caller(),
                    Path((row.space_name.clone(), secret)),
                    Json(PutSecret {
                        value: value.to_string(),
                        force,
                    }),
                )
                .await
            }
            Stored::SecretDelete {
                name: secret,
                force,
                ..
            } => {
                super::secrets::delete(
                    State(app.clone()),
                    caller(),
                    Path((row.space_name.clone(), secret)),
                    Query(DeleteSecretQuery { force: Some(force) }),
                )
                .await
            }
        };
        if let Err(error) = done {
            return Err(error_of(error));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::dashboard_table::{Rule, table};
    use openseat_types::api::{secrets as t_secrets, spaces as t_spaces};

    /// The routes whose changes a review can make, by what `perform` calls.
    const REVIEWED: [(&str, &str); 3] = [
        ("PATCH", "/api/v1/spaces/{name}"),
        ("PUT", "/api/v1/spaces/{name}/secrets/{secret}"),
        ("DELETE", "/api/v1/spaces/{name}/secrets/{secret}"),
    ];

    #[test]
    fn a_review_reaches_three_routes_and_the_token_still_may_not_use_them() {
        assert_eq!(
            [
                (t_spaces::UPDATE.method.as_str(), t_spaces::UPDATE.path),
                (t_secrets::PUT.method.as_str(), t_secrets::PUT.path),
                (t_secrets::DELETE.method.as_str(), t_secrets::DELETE.path),
            ],
            REVIEWED
        );
        // Each is refused to the token itself.
        for (method, path) in REVIEWED {
            let row = table()
                .iter()
                .find(|e| e.route.method.as_str() == method && e.route.path == path)
                .expect("a row");
            assert_eq!(row.rule, Rule::Refuse, "{method} {path}");
        }
        // Every other refused route stays without a review: the kinds of
        // change a review holds are these three, and `ReviewChange` has no
        // fourth (a match that names them all stops compiling if it does).
        let kinds = |c: &ReviewChange| match c {
            ReviewChange::Settings { .. } => 0,
            ReviewChange::SecretSet { .. } => 1,
            ReviewChange::SecretDelete { .. } => 2,
        };
        assert_eq!(
            kinds(&ReviewChange::SecretDelete {
                name: String::new(),
                force: false
            }),
            2
        );
        // The batch of secrets is not reviewed (it is one change of many
        // in the API; a review holds up to twenty).
        let batch = table()
            .iter()
            .find(|e| {
                e.route.path == t_secrets::BATCH.path && e.route.method == t_secrets::BATCH.method
            })
            .expect("a row");
        assert_eq!(batch.rule, Rule::Refuse);
    }

    #[test]
    fn the_keys_of_the_first_strength_are_the_ones_with_no_lasting_access() {
        for key in [
            "capacity.max_instances",
            "capacity.idle_timeout",
            "retention.versions_kept",
            "session.max_sessions_per_user",
            "resources.memory",
            "job.retries",
        ] {
            assert!(is_confirm_key(key), "{key}");
        }
        for key in [
            "launch.command",
            "launch.env.A",
            "resources.network",
            "session.identity",
            "session.pass_authorization",
            "compat.connect_identity",
            "job.schedule",
            "variants.x.params",
            "capacity",
            "",
        ] {
            assert!(!is_confirm_key(key), "{key}");
        }
    }
}
