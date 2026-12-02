//! `POST /auth/device` and `POST /auth/device/token`: the CLI's side of
//! its sign-in through the browser. The browser's side is
//! [`crate::web::device`].

use super::{ApiResult, Ctx, Json, json_response, ok};
use crate::state::App;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use openseat_types::api::device::{
    DevicePollError, DeviceRequest, DeviceTokenError, DeviceTokenRequest,
};
use std::sync::Arc;

pub async fn start(
    State(app): State<Arc<App>>,
    ctx: Ctx,
    Json(request): Json<DeviceRequest>,
) -> ApiResult<Response> {
    Ok(ok(&app.auth.device_start(&request, ctx.client).await?))
}

fn description(error: DevicePollError) -> &'static str {
    match error {
        DevicePollError::AuthorizationPending => {
            "Nobody has approved or denied the sign-in yet. Poll again after the interval."
        }
        DevicePollError::SlowDown => "This poll came sooner than the interval allows. Wait longer.",
        DevicePollError::ExpiredToken => {
            "The code has expired or was used already. Start the sign-in again."
        }
        DevicePollError::AccessDenied => "The sign-in was denied.",
    }
}

pub async fn token(
    State(app): State<Arc<App>>,
    ctx: Ctx,
    Json(request): Json<DeviceTokenRequest>,
) -> ApiResult<Response> {
    match app
        .auth
        .device_poll(&request.device_code, ctx.client)
        .await?
    {
        Ok(issued) => Ok(ok(&issued)),
        // The answers of the grant have a shape of their own (RFC 8628),
        // which a client tells from an error of the Hub by its `error`.
        Err(error) => Ok(json_response(
            StatusCode::BAD_REQUEST,
            &DeviceTokenError {
                error,
                error_description: description(error).to_owned(),
            },
        )),
    }
}
