//! `POST /spaces/{name}/foreign-bundles?format=`: an archive in another
//! program's format, held for a deployment to convert (stage 3b).
//!
//! Each upload in progress holds a thread that checks the archive as it
//! arrives, so the uploads are bounded: [`MAX_PER_USER`] of one user and
//! [`MAX_UPLOADS`] in all at once, each at most [`MAX_UPLOAD_TIME`] long
//! and never idle for more than [`MAX_IDLE`]. A refusal reads on a little
//! of what the client still sends ([`drain`]), so that a client which
//! sends the whole body before it reads gets the answer and not a reset.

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
use openseat_types::id::UserId;
use openseat_types::{Error, ErrorCode};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The most uploads one user sends at once.
pub const MAX_PER_USER: usize = 2;

/// The most uploads the Hub takes at once, of everyone.
pub const MAX_UPLOADS: usize = 16;

/// The longest an upload may take, whatever its pace.
pub const MAX_UPLOAD_TIME: Duration = Duration::from_secs(30 * 60);

/// The longest wait for the next bytes of an upload.
pub const MAX_IDLE: Duration = Duration::from_secs(60);

/// What a refusal reads of the rest of the body, at most, before it
/// answers.
pub const DRAIN_BYTES: usize = 1024 * 1024;
/// The longest a refusal reads the rest of the body.
pub const DRAIN_TIME: Duration = Duration::from_secs(2);

/// The uploads in progress: of each user, and in all.
#[derive(Debug, Default)]
pub struct HeldUploads {
    open: Mutex<(HashMap<UserId, usize>, usize)>,
}

/// One upload in progress. Dropping it gives the place back.
#[derive(Debug)]
pub struct HeldSlot {
    uploads: Arc<HeldUploads>,
    user: UserId,
}

impl HeldUploads {
    /// Takes a place for one more upload of `user`, or refuses with
    /// `auth.throttled`.
    pub fn open(self: &Arc<Self>, user: UserId) -> Result<HeldSlot, Error> {
        let mut guard = self.open.lock().unwrap_or_else(|e| e.into_inner());
        let (users, total) = &mut *guard;
        let count = users.get(&user).copied().unwrap_or(0);
        if count >= MAX_PER_USER {
            return Err(Error::new(
                ErrorCode::AuthThrottled,
                format!(
                    "You are uploading {MAX_PER_USER} archives already, which is the most one \
                     user may at once. Wait for them to end."
                ),
            ));
        }
        if *total >= MAX_UPLOADS {
            return Err(Error::new(
                ErrorCode::AuthThrottled,
                format!(
                    "The Hub is taking {MAX_UPLOADS} uploads already, which is the most it takes \
                     at once. Try again in a minute."
                ),
            ));
        }
        *users.entry(user).or_insert(0) += 1;
        *total += 1;
        Ok(HeldSlot {
            uploads: Arc::clone(self),
            user,
        })
    }

    /// How many uploads `user` sends now, and how many there are in all.
    pub fn count(&self, user: UserId) -> (usize, usize) {
        let guard = self.open.lock().unwrap_or_else(|e| e.into_inner());
        (guard.0.get(&user).copied().unwrap_or(0), guard.1)
    }
}

impl Drop for HeldSlot {
    fn drop(&mut self) {
        let mut guard = self.uploads.open.lock().unwrap_or_else(|e| e.into_inner());
        let (users, total) = &mut *guard;
        *total = total.saturating_sub(1);
        if let Some(count) = users.get_mut(&self.user) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                users.remove(&self.user);
            }
        }
    }
}

fn too_large(limit: u64) -> Error {
    Error::new(
        ErrorCode::DeployBundleRejected,
        format!(
            "The archive is larger than this Hub accepts ({limit} bytes packed). Ask the \
             operator to raise limits.bundle_size."
        ),
    )
    .with_detail(BundleRejection::TooLarge)
}

fn timed_out() -> Error {
    Error::new(
        ErrorCode::RequestTimeout,
        format!(
            "The upload was too slow: no bytes for {} seconds, or longer than {} minutes in all. \
             Send the archive again.",
            MAX_IDLE.as_secs(),
            MAX_UPLOAD_TIME.as_secs() / 60
        ),
    )
}

fn broken() -> super::ApiError {
    super::invalid("The upload ended before the whole archive arrived; send it again.")
}

/// Reads and drops what is left of `body`, which has not ended, at most
/// [`DRAIN_BYTES`] and for at most [`DRAIN_TIME`]: a client that sends its whole body before it
/// reads the answer then reads the answer, where the connection would
/// otherwise be reset under it.
pub async fn drain(body: &mut Body) {
    let deadline = tokio::time::Instant::now() + DRAIN_TIME;
    let mut read = 0usize;
    while read < DRAIN_BYTES {
        match tokio::time::timeout_at(deadline, body.frame()).await {
            Ok(Some(Ok(frame))) => {
                read += frame.data_ref().map_or(0, |d| d.len());
            }
            _ => return,
        }
    }
}

pub async fn upload(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(name): Path<String>,
    Query(query): Query<ForeignBundleQuery>,
    headers: HeaderMap,
    body: Body,
) -> ApiResult<Response> {
    let mut body = body;
    let mut ended = false;
    let result = receive(
        &app, &caller, &name, &query, &headers, &mut body, &mut ended,
    )
    .await;
    if result.is_err() && !ended {
        drain(&mut body).await;
    }
    result
}

async fn receive(
    app: &Arc<App>,
    caller: &Caller,
    name: &str,
    query: &ForeignBundleQuery,
    headers: &HeaderMap,
    body: &mut Body,
    ended: &mut bool,
) -> ApiResult<Response> {
    let granted = space_for(app, &caller.p, name, Role::Collaborator, Needed::Deploy).await?;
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
        return Err(too_large(limit).into());
    }
    let _slot = app.held_uploads.open(caller.user_id())?;
    let deadline = tokio::time::Instant::now() + MAX_UPLOAD_TIME;
    let mut upload = app.deployer.begin_held(granted.space.id);
    let mut received: u64 = 0;
    loop {
        let idle = (tokio::time::Instant::now() + MAX_IDLE).min(deadline);
        let frame = match tokio::time::timeout_at(idle, body.frame()).await {
            Ok(Some(frame)) => frame.map_err(|_| broken())?,
            Ok(None) => {
                *ended = true;
                break;
            }
            Err(_) => return Err(timed_out().into()),
        };
        let Ok(chunk) = frame.into_data() else {
            continue;
        };
        received += chunk.len() as u64;
        if received > limit {
            return Err(too_large(limit).into());
        }
        upload.write(&chunk).await?;
    }
    let held = upload.finish(&query.format, caller.user_id()).await?;
    Ok(created(&ForeignBundle {
        id: held.id,
        size: u64::try_from(held.size).unwrap_or(0),
        expires_at: Timestamp::from_millis(held.expires_at),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_user_has_two_uploads_at_once_and_everyone_sixteen() {
        let uploads = Arc::new(HeldUploads::default());
        let (u, v) = (UserId::new(), UserId::new());
        let a = uploads.open(u).unwrap();
        let _b = uploads.open(u).unwrap();
        assert_eq!(uploads.open(u).unwrap_err().code, ErrorCode::AuthThrottled);
        drop(a);
        assert_eq!(uploads.count(u), (1, 1));
        let _c = uploads.open(u).unwrap();
        let mut others = Vec::new();
        for _ in 0..MAX_UPLOADS - 2 {
            others.push(uploads.open(UserId::new()).unwrap());
        }
        assert!(uploads.open(v).is_err(), "the Hub is full");
        others.pop();
        assert!(uploads.open(v).is_ok());
    }

    #[tokio::test]
    async fn a_refusal_reads_a_bounded_part_of_the_rest() {
        let mut small = Body::from(vec![1u8; 1000]);
        drain(&mut small).await;
        assert!(small.frame().await.is_none(), "all of a small body is read");
        let chunks = (0..4).map(|_| Ok::<_, std::io::Error>(vec![0u8; DRAIN_BYTES / 2]));
        let mut large = Body::from_stream(futures_util::stream::iter(chunks));
        drain(&mut large).await;
        assert!(
            large.frame().await.is_some(),
            "a large body is read in part"
        );
        // A body that sends nothing is given up after the time.
        let mut stalled = Body::from_stream(futures_util::stream::pending::<
            Result<Vec<u8>, std::io::Error>,
        >());
        let started = std::time::Instant::now();
        drain(&mut stalled).await;
        assert!(started.elapsed() < DRAIN_TIME + Duration::from_secs(1));
    }
}
