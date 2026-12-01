//! `/auth/authorize`: the Hub host's step of the content-session flow.

use super::{Note, SIGNIN_PATH, page, redirect};
use crate::api::{Ctx, session_cookie};
use crate::state::App;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::Response;
use openseat_auth::session::{AUTHORIZE_PATH, Authorized};
use openseat_types::api::encode_segment;
use openseat_types::id::SpaceId;
use openseat_types::ports::StateValue;
use serde::Deserialize;
use std::sync::Arc;

#[derive(Debug, Deserialize)]
pub struct AuthorizeQuery {
    #[serde(default)]
    space: String,
    #[serde(default)]
    state: String,
}

pub async fn authorize(
    State(app): State<Arc<App>>,
    ctx: Ctx,
    headers: HeaderMap,
    Query(query): Query<AuthorizeQuery>,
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
    let Ok(space_id) = query.space.parse::<SpaceId>() else {
        return refuse(
            StatusCode::BAD_REQUEST,
            "The link is not valid or has expired. Open the space again.",
        );
    };
    let session = session_cookie(&app, &headers, ctx.https);
    let state = StateValue::new(query.state.clone());
    match app.auth.authorize(session, space_id, &state).await {
        Ok(Authorized::Redirect(url)) => {
            let mut response = redirect(StatusCode::FOUND, url.as_str());
            // The code in the address must not travel on in a referrer.
            response.headers_mut().insert(
                header::REFERRER_POLICY,
                HeaderValue::from_static("no-referrer"),
            );
            response
        }
        Ok(Authorized::SignInRequired) => {
            // Back here after signing in, with the same space and state.
            let back = format!(
                "{AUTHORIZE_PATH}?space={}&state={}",
                encode_segment(&query.space),
                encode_segment(&query.state)
            );
            redirect(
                StatusCode::FOUND,
                &format!("{SIGNIN_PATH}?return={}", encode_segment(&back)),
            )
        }
        Ok(Authorized::Denied) => page(
            &app,
            &ctx,
            StatusCode::FORBIDDEN,
            "Access denied",
            Note::Error(
                "Your account may not open this space. Ask an owner of the space to give you \
                 access.",
            ),
            "",
        ),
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
