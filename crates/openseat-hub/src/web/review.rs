//! `/auth/review/<id>`: the page where a person reads a review and agrees
//! to it (design `dashboard.md`, §5, steps 3 to 6).
//!
//! The page states each change in the words the Hub wrote from what it
//! stored when the review was prepared, with no script. The button asks for
//! nothing more than the deliberate act: this strength is *Confirm* only
//! (the stronger kind is D3a4). Pressing it uses the review (once, by the
//! session that prepared it, in its five minutes) and makes the changes as
//! the person, by their session (DB-5: nothing here makes the session or a
//! token "recently signed in"). The page is the Hub's own and answers a
//! `POST` only to a request from the Hub's own origin, as the other pages
//! that change something do.

use super::account::signed_in;
use super::{Note, SIGNIN_PATH, escape, page_with_targets, redirect, status_of};
use crate::api::Ctx;
use crate::api::reviews::{self, failure, page_path, stored_of, visible, words};
use crate::state::App;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use openseat_auth::Principal;
use openseat_store::model::Review;
use openseat_store::repo::{ReviewRepo, SpaceRepo};
use openseat_types::Error;
use openseat_types::api::encode_segment;
use std::sync::Arc;

/// The route of the page, for the router.
pub const REVIEW_ROUTE: &str = "/auth/review/{id}";

fn to_sign_in(id: &str) -> Response {
    redirect(
        StatusCode::SEE_OTHER,
        &format!("{SIGNIN_PATH}?return={}", encode_segment(&page_path(id))),
    )
}

/// Where the browser goes back to: the dashboard's address and the path the
/// review was prepared with (a simple path, checked then).
fn return_target(app: &App, row: &Review) -> Option<String> {
    crate::dashboard::origin(&app.config).map(|origin| format!("{origin}{}", row.return_to))
}

fn plain(app: &App, ctx: &Ctx, status: StatusCode, note: Note<'_>, body: &str) -> Response {
    // After the button the browser is sent to the dashboard: its address
    // is a target the page's forms may lead to.
    let targets: Vec<String> = crate::dashboard::origin(&app.config).into_iter().collect();
    page_with_targets(app, ctx, status, "Review a change", note, body, &targets)
}

fn back_link(app: &App, row: &Review, text: &str) -> String {
    match return_target(app, row) {
        Some(target) => format!(
            "<p><a class=\"choice\" href=\"{}\">{}</a></p>",
            escape(&target),
            escape(text)
        ),
        None => String::new(),
    }
}

fn gone(app: &App, ctx: &Ctx) -> Response {
    plain(
        app,
        ctx,
        StatusCode::NOT_FOUND,
        Note::Error("This review is not here. It may be another person's, or it ran out."),
        "",
    )
}

/// The changes, in words, for the page. The space is named by its name,
/// its kind and its id, so that two spaces are not taken for one another
/// (DB-26 (8)).
async fn changes_html(app: &App, row: &Review) -> Result<String, Error> {
    let lines = words(&stored_of(row)?);
    let kind = match app.store.space_by_name(&row.space_name).await? {
        Some(space) if space.id == row.space_id => format!("{:?}", space.kind).to_lowercase(),
        _ => "no longer existing".to_owned(),
    };
    let mut out = format!(
        "<p>The dashboard asks the Hub to change the space <strong>{}</strong> (kind: {}; id: {}):</p><ul>",
        escape(&visible(&row.space_name)),
        escape(&visible(&kind)),
        escape(&row.space_id.to_string())
    );
    for line in lines {
        out.push_str(&format!("<li>{}</li>", escape(&line)));
    }
    out.push_str("</ul>");
    Ok(out)
}

fn shown_time(millis: i64) -> String {
    openseat_types::api::Timestamp::from_millis(millis).to_string()
}

pub async fn show(
    State(app): State<Arc<App>>,
    ctx: Ctx,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    // With the dashboard off no review is shown (DB-26 (7)).
    if crate::dashboard::origin(&app.config).is_none() {
        return gone(&app, &ctx);
    }
    let Some(p) = signed_in(&app, &ctx, &headers).await else {
        return to_sign_in(&id);
    };
    let Some(session) = p.session else {
        return to_sign_in(&id);
    };
    let row = match app.store.review(&id).await {
        Ok(Some(row)) if row.session_id == session => row,
        Ok(_) => return gone(&app, &ctx),
        Err(e) => {
            let e = Error::from(e);
            return plain(&app, &ctx, status_of(e.code), Note::Error(&e.message), "");
        }
    };
    let now = app.now();
    if row.used_at.is_some() {
        let counts = failure(&row)
            .and_then(|(_, made, total)| Some((made?, total?)))
            .map(|(made, total)| format!(" {made} of {total} changes were made before it stopped."))
            .unwrap_or_default();
        let note = match &row.outcome {
            Some(begun) if begun == "begun" => {
                "This review was agreed to. The Hub took its changes and is making them: one \
                 that replaces the instances can still fail. The space's page shows how it ends."
                    .to_owned()
            }
            Some(done) if done == "done" => {
                "This review was agreed to and its changes were made in the Hub. A secret's new \
                 value reaches an instance as the deployer replaces it."
                    .to_owned()
            }
            Some(_) => format!(
                "This review was agreed to, and a change was refused. Nothing more is done.{counts}"
            ),
            None => "This review was agreed to and its changes are being made. If this stays, \
                     the Hub stopped before it ended; prepare the change again."
                .to_owned(),
        };
        let note = note.as_str();
        return plain(
            &app,
            &ctx,
            StatusCode::CONFLICT,
            Note::Info(note),
            &back_link(&app, &row, "Back to the dashboard"),
        );
    }
    if row.expires_at <= now {
        // A sealed value does not wait for a sweep (DB-26 (6)).
        let _ = app.store.empty_expired_reviews(now).await;
        return plain(
            &app,
            &ctx,
            StatusCode::GONE,
            Note::Error("This review ran out before it was agreed to. Nothing was changed."),
            &back_link(&app, &row, "Back to the dashboard"),
        );
    }
    let words = match changes_html(&app, &row).await {
        Ok(html) => html,
        Err(e) => return plain(&app, &ctx, status_of(e.code), Note::Error(&e.message), ""),
    };
    let body = format!(
        "{words}<p>Prepared {} from the address {}. It waits until {}.</p>\
         <form method=\"post\" action=\"{}\">\
         <button type=\"submit\">Make these changes</button></form>{}",
        escape(&shown_time(row.created_at)),
        escape(&visible(&row.from_addr)),
        escape(&shown_time(row.expires_at)),
        escape(&page_path(&row.id)),
        back_link(&app, &row, "Change nothing, and go back"),
    );
    plain(&app, &ctx, StatusCode::OK, Note::None, &body)
}

pub async fn decide(
    State(app): State<Arc<App>>,
    ctx: Ctx,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    // With the dashboard off no review is confirmed (DB-26 (7)).
    if crate::dashboard::origin(&app.config).is_none() {
        return gone(&app, &ctx);
    }
    let Some(p) = signed_in(&app, &ctx, &headers).await else {
        return to_sign_in(&id);
    };
    let Some(session) = p.session else {
        return to_sign_in(&id);
    };
    let used = match app.store.use_review(&id, session, app.now()).await {
        Ok(used) => used,
        Err(e) => {
            let e = Error::from(e);
            return plain(&app, &ctx, status_of(e.code), Note::Error(&e.message), "");
        }
    };
    let Some(row) = used else {
        // Why it was not given out: not here, used, or expired.
        let (status, note) = match app.store.review(&id).await {
            Ok(Some(row)) if row.session_id == session && row.used_at.is_some() => (
                StatusCode::CONFLICT,
                "This review was agreed to once already. A review is used once.",
            ),
            Ok(Some(row)) if row.session_id == session => {
                let _ = app.store.empty_expired_reviews(app.now()).await;
                (
                    StatusCode::GONE,
                    "This review ran out before it was agreed to. Nothing was changed.",
                )
            }
            _ => return gone(&app, &ctx),
        };
        return plain(&app, &ctx, status, Note::Error(note), "");
    };
    let result = make(&app, p, ctx.clone(), &row).await;
    let outcome = match &result {
        Ok(reviews::Done::Made) => "done".to_owned(),
        Ok(reviews::Done::Begun) => "begun".to_owned(),
        Err(failed) => failed.outcome(),
    };
    if let Err(e) = app.store.finish_review(&row.id, &outcome, app.now()).await {
        tracing::warn!(error = %e, "a review's outcome could not be recorded");
    }
    match result {
        Ok(_) => match return_target(&app, &row) {
            Some(target) => redirect(StatusCode::SEE_OTHER, &target),
            None => plain(
                &app,
                &ctx,
                StatusCode::OK,
                Note::Info("The changes were made."),
                "",
            ),
        },
        Err(failed) => plain(
            &app,
            &ctx,
            status_of(failed.error.code),
            Note::Error(&failed.error.message),
            &format!(
                "<p>{}.</p>{}",
                escape(&failed.lines()),
                back_link(&app, &row, "Back to the dashboard")
            ),
        ),
    }
}

async fn make(
    app: &Arc<App>,
    person: Principal,
    ctx: Ctx,
    row: &Review,
) -> Result<reviews::Done, reviews::Failed> {
    reviews::perform(app, person, ctx, row).await
}
