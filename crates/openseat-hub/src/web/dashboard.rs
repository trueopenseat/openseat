//! `/auth/dashboard`: the Hub host's step of the dashboard's token
//! exchange (design `dashboard.md`, §4, step 2).
//!
//! The dashboard sends the browser here with the digest of a secret it
//! keeps in memory and a `state` of its own. For a browser that holds a
//! sign-in session the Hub answers with a redirect back to the dashboard's
//! address and a one-time code, good for a minute; for any other it sends
//! the browser to sign in and back here. The code travels in the
//! fragment of the address, which no server sees and no referrer carries.
//! The Hub redirects to the dashboard's configured address and to no other:
//! nothing in the request names where the code goes.

use super::{Note, SIGNIN_PATH, page, redirect};
use crate::api::{Ctx, session_cookie};
use crate::state::App;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::Response;
use openseat_auth::dashboard::DashboardAuthorized;
use openseat_types::api::encode_segment;
use serde::Deserialize;
use std::sync::Arc;

pub const DASHBOARD_PATH: &str = "/auth/dashboard";

/// The most bytes of the dashboard's `state`.
const STATE_MAX: usize = 128;

#[derive(Debug, Deserialize)]
pub struct DashboardQuery {
    #[serde(default)]
    challenge: String,
    #[serde(default)]
    state: String,
}

/// A `state` is passed back unchanged: letters, digits and `-._~` only.
fn is_state(state: &str) -> bool {
    state.len() <= STATE_MAX
        && state
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~'))
}

pub async fn authorize(
    State(app): State<Arc<App>>,
    ctx: Ctx,
    headers: HeaderMap,
    Query(query): Query<DashboardQuery>,
) -> Response {
    let refuse = |status: StatusCode, message: &str| {
        page(
            &app,
            &ctx,
            status,
            "This link does not work",
            Note::Error(message),
            "",
        )
    };
    let Some(target) = crate::dashboard::origin(&app.config) else {
        return refuse(
            StatusCode::NOT_FOUND,
            "This Hub has no dashboard. Ask its operator.",
        );
    };
    if !is_state(&query.state) {
        return refuse(
            StatusCode::BAD_REQUEST,
            "The link is not valid. Open the dashboard again.",
        );
    }
    let session = session_cookie(&app, &headers, ctx.https);
    match app
        .auth
        .authorize_dashboard(session, &query.challenge)
        .await
    {
        Ok(DashboardAuthorized::Code(code)) => {
            let mut response = redirect(
                StatusCode::FOUND,
                &format!("{target}/#code={code}&state={}", query.state),
            );
            response.headers_mut().insert(
                header::REFERRER_POLICY,
                HeaderValue::from_static("no-referrer"),
            );
            response
                .headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            response
        }
        Ok(DashboardAuthorized::SignInRequired) => {
            // Back here after signing in, with the same challenge and state.
            let back = format!(
                "{DASHBOARD_PATH}?challenge={}&state={}",
                encode_segment(&query.challenge),
                encode_segment(&query.state)
            );
            redirect(
                StatusCode::FOUND,
                &format!("{SIGNIN_PATH}?return={}", encode_segment(&back)),
            )
        }
        Err(error) => refuse(
            error
                .code
                .http_status()
                .and_then(|s| StatusCode::from_u16(s).ok())
                .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            &error.message,
        ),
    }
}
