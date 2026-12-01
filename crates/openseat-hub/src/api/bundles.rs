//! `POST /spaces/{name}/bundles`: the archive is unpacked as it arrives.

use super::{ApiResult, Caller, Role, invalid, json_response, space_for};
use crate::state::App;
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::Response;
use http_body_util::BodyExt;
use openseat_types::api::bundles::Bundle;
use openseat_types::api::tokens::Needed;
use openseat_types::error::BundleRejection;
use openseat_types::{Error, ErrorCode};
use std::sync::Arc;

fn too_large(limit: u64) -> super::ApiError {
    Error::new(
        ErrorCode::DeployBundleRejected,
        format!(
            "The bundle is larger than this Hub accepts ({limit} bytes packed). Leave files out \
             with .openseatignore, or ask the operator to raise limits.bundle_size."
        ),
    )
    .with_detail(BundleRejection::TooLarge)
    .into()
}

pub async fn upload(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(name): Path<String>,
    headers: HeaderMap,
    body: Body,
) -> ApiResult<Response> {
    let granted = space_for(&app, &caller.p, &name, Role::Collaborator, Needed::Deploy).await?;
    let limit = app.deployer.bundles().limits().archive_bytes;
    // A length that is already too much is refused before a byte is read.
    let declared = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());
    if declared.is_some_and(|length| length > limit) {
        return Err(too_large(limit));
    }
    let mut upload = app.deployer.bundles().begin(granted.space.id);
    let mut body = body;
    let mut received: u64 = 0;
    while let Some(frame) = body.frame().await {
        let frame = frame.map_err(|_| {
            invalid("The upload ended before the whole bundle arrived; send it again.")
        })?;
        let Ok(chunk) = frame.into_data() else {
            continue;
        };
        received += chunk.len() as u64;
        if received > limit {
            return Err(too_large(limit));
        }
        upload.write(&chunk).await?;
    }
    let stored = upload.finish(app.now()).await?;
    let bundle = Bundle {
        id: stored.bundle.id,
        content_hash: stored.bundle.content_hash,
        existing: stored.existing,
    };
    let status = StatusCode::from_u16(bundle.http_status()).unwrap_or(StatusCode::OK);
    Ok(json_response(status, &bundle))
}
