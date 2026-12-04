//! `POST /spaces/{name}/foreign-bundles?format=`: an archive in another
//! program's format, held for a deployment to convert (stage 3b).

use super::{ApiResult, Caller, Query, Role, created, space_for};
use crate::state::App;
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, header};
use axum::response::Response;
use http_body_util::BodyExt;
use openseat_types::api::Timestamp;
use openseat_types::api::foreign_bundles::{ForeignBundle, ForeignBundleQuery};
use openseat_types::api::tokens::Needed;
use openseat_types::error::BundleRejection;
use openseat_types::{Error, ErrorCode};
use std::sync::Arc;

fn too_large(limit: u64) -> super::ApiError {
    Error::new(
        ErrorCode::DeployBundleRejected,
        format!(
            "The archive is larger than this Hub accepts ({limit} bytes packed). Ask the \
             operator to raise limits.bundle_size."
        ),
    )
    .with_detail(BundleRejection::TooLarge)
    .into()
}

pub async fn upload(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(name): Path<String>,
    Query(query): Query<ForeignBundleQuery>,
    headers: HeaderMap,
    body: Body,
) -> ApiResult<Response> {
    let granted = space_for(&app, &caller.p, &name, Role::Collaborator, Needed::Deploy).await?;
    if !app.deployer.knows_format(&query.format) {
        return Err(Error::new(
            ErrorCode::ForeignFormatUnknown,
            format!(
                "This Hub has no converter for the format `{}`.",
                query.format.escape_default()
            ),
        )
        .into());
    }
    let limit = app.deployer.config().bundle_limits.archive_bytes;
    // A length that is already too much is refused before a byte is read.
    let declared = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());
    if declared.is_some_and(|length| length > limit) {
        return Err(too_large(limit));
    }
    let mut upload = app.deployer.begin_held(granted.space.id);
    let mut body = body;
    let mut received: u64 = 0;
    while let Some(frame) = body.frame().await {
        let frame = frame.map_err(|_| {
            super::invalid("The upload ended before the whole archive arrived; send it again.")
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
    let held = upload
        .finish(&query.format, caller.user_id(), app.now())
        .await?;
    Ok(created(&ForeignBundle {
        id: held.id,
        size: u64::try_from(held.size).unwrap_or(0),
        expires_at: Timestamp::from_millis(held.expires_at),
    }))
}
