//! The browser's own session list and session ending forms.
use super::account::signed_in;
use super::connect_tokens::shown_time;
use super::{Note, escape, page_with_targets, redirect, status_of};
use crate::api::Ctx;
use crate::state::App;
use axum::extract::{Form, Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use openseat_auth::Principal;
use openseat_types::id::SessionId;
use serde::Deserialize;
use std::sync::Arc;

pub const SESSIONS_ROUTE: &str = "/auth/account/sessions";
pub const END_ROUTE: &str = "/auth/account/sessions/{id}/end";
pub const END_OTHERS_ROUTE: &str = "/auth/account/sessions/end-others";

fn signin() -> Response {
    redirect(
        StatusCode::SEE_OTHER,
        "/auth/signin?return=%2Fauth%2Faccount%2Fsessions",
    )
}

async fn render(
    app: &App,
    ctx: &Ctx,
    p: &Principal,
    status: StatusCode,
    note: Note<'_>,
) -> Response {
    let mut body = String::new();
    match (
        app.auth.own_sessions(p).await,
        app.auth.sessions_form_token(p),
    ) {
        (Ok(rows), Ok(token)) => {
            let token = escape(&token);
            for row in rows {
                let current = if Some(row.id) == p.session {
                    " (this session)"
                } else {
                    ""
                };
                body.push_str(&format!(
                    "<section><h2>Browser session{current}</h2><dl>                     <dt>Began</dt><dd>{}</dd><dt>Last used</dt><dd>{}</dd></dl>                     <form method=\"post\" action=\"/auth/account/sessions/{}/end\">                     <input type=\"hidden\" name=\"form_token\" value=\"{token}\">                     <button type=\"submit\">End this session</button></form></section>",
                    shown_time(row.created_at), shown_time(row.last_seen_at), row.id,
                ));
            }
            body.push_str(&format!(
                "<form method=\"post\" action=\"{END_OTHERS_ROUTE}\">                 <input type=\"hidden\" name=\"form_token\" value=\"{token}\">                 <button type=\"submit\">End all other sessions</button></form>"
            ));
        }
        (Err(e), _) | (_, Err(e)) => body.push_str(&format!(
            "<p class=\"state\">Your sessions could not be read. {}</p>",
            escape(&e.message)
        )),
    }
    body.push_str("<p><a href=\"/auth/account\">Back to your account</a></p>");
    page_with_targets(app, ctx, status, "Your sessions", note, &body, &[])
}

pub async fn show(State(app): State<Arc<App>>, ctx: Ctx, headers: HeaderMap) -> Response {
    let Some(p) = signed_in(&app, &ctx, &headers).await else {
        return signin();
    };
    render(&app, &ctx, &p, StatusCode::OK, Note::None).await
}

#[derive(Deserialize)]
pub struct EndForm {
    form_token: String,
}

pub async fn end(
    State(app): State<Arc<App>>,
    ctx: Ctx,
    headers: HeaderMap,
    Path(id): Path<SessionId>,
    Form(form): Form<EndForm>,
) -> Response {
    let Some(p) = signed_in(&app, &ctx, &headers).await else {
        return signin();
    };
    let result = match app.auth.check_sessions_form(&p, &form.form_token) {
        Ok(()) => app.auth.sign_out_own_session(&p, id).await,
        Err(e) => Err(e),
    };
    match result {
        Ok(()) if Some(id) == p.session => signin(),
        Ok(()) => redirect(StatusCode::SEE_OTHER, SESSIONS_ROUTE),
        Err(e) => render(&app, &ctx, &p, status_of(e.code), Note::Error(&e.message)).await,
    }
}

pub async fn end_others(
    State(app): State<Arc<App>>,
    ctx: Ctx,
    headers: HeaderMap,
    Form(form): Form<EndForm>,
) -> Response {
    let Some(p) = signed_in(&app, &ctx, &headers).await else {
        return signin();
    };
    let result = match app.auth.check_sessions_form(&p, &form.form_token) {
        Ok(()) => app.auth.sign_out_other_sessions(&p).await,
        Err(e) => Err(e),
    };
    match result {
        Ok(()) => redirect(StatusCode::SEE_OTHER, SESSIONS_ROUTE),
        Err(e) => render(&app, &ctx, &p, status_of(e.code), Note::Error(&e.message)).await,
    }
}
