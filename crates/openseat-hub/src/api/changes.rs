//! `GET /changes/{id}`, and a change as the API shows it.

use super::{ApiResult, Caller, not_found, ok};
use crate::state::App;
use axum::extract::{Path, State};
use axum::response::Response;
use openseat_store::model;
use openseat_store::repo::DeploymentRepo;
use openseat_types::api::Timestamp;
use openseat_types::api::changes::{Change, ChangeKind, ChangeState};
use openseat_types::id::{ChangeId, SpaceName};
use std::sync::Arc;

pub fn change_out(app: &App, change: model::Change, space: &SpaceName) -> Change {
    Change {
        id: change.id,
        space: space.clone(),
        kind: match change.kind {
            model::ChangeKind::Settings => ChangeKind::Settings,
            model::ChangeKind::Secrets => ChangeKind::Secrets,
            model::ChangeKind::Rollback => ChangeKind::Rollback,
            model::ChangeKind::Restart => ChangeKind::Restart,
            model::ChangeKind::Address => ChangeKind::Address,
        },
        state: match change.state {
            model::ChangeState::Pending => ChangeState::Queued,
            model::ChangeState::Applying => ChangeState::Starting,
            model::ChangeState::Succeeded => ChangeState::Succeeded,
            model::ChangeState::Failed => ChangeState::Failed,
        },
        error: app.deployer.change_error(&change),
        note: app.deployer.change_note(&change),
        created_at: Timestamp::from_millis(change.created_at),
        finished_at: change.finished_at.map(Timestamp::from_millis),
    }
}

pub async fn get(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(id): Path<String>,
) -> ApiResult<Response> {
    let what = "change with this id";
    let id: ChangeId = id.parse().map_err(|_| not_found(what))?;
    let Some(change) = app.store.change(id).await? else {
        return Err(not_found(what));
    };
    let granted = caller.space_of(&app, change.space_id, what).await?;
    Ok(ok(&change_out(&app, change, &granted.space.name)))
}
