//! `POST /v1/content/{guid}/bundles` (§2): the archive a client uploads,
//! passed as it arrives to the Hub's foreign-bundle API
//! (`POST /spaces/{name}/foreign-bundles?format=connect`), which checks it
//! and holds it for a deployment (§3).
//!
//! The archive is never kept in memory: its bytes go to the Hub's upload
//! as they come, after a look at the first two, which must be gzip's. Its
//! size is bounded by the Hub (`limits.bundle_size`, refused before a byte
//! is read when `Content-Length` says so), its time here by
//! [`MAX_UPLOAD_TIME`] and [`MAX_IDLE`], and the uploads of one user at
//! once by [`MAX_UPLOADS_PER_USER`]. An upload that ends early, or is
//! refused, leaves nothing held: the Hub discards what arrived.

use crate::content::{self, invalid};
use crate::error::{CODE_OTHER, ConnectError};
use crate::inner::{self, Caller};
use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use futures_util::StreamExt;
use openseat_types::api::Timestamp;
use openseat_types::api::foreign_bundles::{ForeignBundle, foreign_bundles_path};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The format of the Hub's converter for Connect bundles.
pub const FORMAT: &str = "connect";

/// The longest an upload may take, whatever its pace.
pub const MAX_UPLOAD_TIME: Duration = Duration::from_secs(30 * 60);

/// The longest wait for the next bytes of an upload.
pub const MAX_IDLE: Duration = Duration::from_secs(60);

/// The most uploads one user sends at once. Every client sends one.
pub const MAX_UPLOADS_PER_USER: usize = 2;

/// The text of the refusal of a `multipart/form-data` upload (C15).
pub const MULTIPART_TEXT: &str = "connect.upload_unsupported: This server takes the bundle as a \
     plain archive. Deploy without --metadata and without CONNECT_SERVER_VERSION, from outside a \
     Git checkout if CONNECT_SERVER_VERSION is set.";

/// The text of the refusal of a body that is not gzip.
pub const NOT_GZIP_TEXT: &str = "request.invalid: The bundle must be a gzip-compressed tar \
     archive (.tar.gz), sent as the body of the request.";

/// The uploads in progress, per user.
#[derive(Debug, Default)]
pub struct Uploads {
    open: Mutex<HashMap<String, usize>>,
}

/// One upload in progress. Dropping it gives the place back.
#[derive(Debug)]
pub struct UploadSlot {
    uploads: Arc<Uploads>,
    user: String,
}

impl Uploads {
    fn open(self: &Arc<Self>, user: &str) -> Result<UploadSlot, ConnectError> {
        let mut open = self.open.lock().unwrap_or_else(|e| e.into_inner());
        let count = open.entry(user.to_owned()).or_insert(0);
        if *count >= MAX_UPLOADS_PER_USER {
            return Err(ConnectError::new(
                StatusCode::TOO_MANY_REQUESTS,
                CODE_OTHER,
                format!(
                    "auth.throttled: You are uploading {MAX_UPLOADS_PER_USER} bundles already, \
                     which is the most one user may at once. Wait for them to end."
                ),
            ));
        }
        *count += 1;
        Ok(UploadSlot {
            uploads: Arc::clone(self),
            user: user.to_owned(),
        })
    }

    /// How many uploads `user` sends now.
    pub fn count(&self, user: &str) -> usize {
        let open = self.open.lock().unwrap_or_else(|e| e.into_inner());
        open.get(user).copied().unwrap_or(0)
    }
}

impl Drop for UploadSlot {
    fn drop(&mut self) {
        let mut open = self.uploads.open.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(count) = open.get_mut(&self.user) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                open.remove(&self.user);
            }
        }
    }
}

/// Whether the body is a form: what `--metadata`, and a Git checkout with
/// a forced newer version, make `rsconnect-python` send.
pub fn is_multipart(headers: &HeaderMap) -> bool {
    headers.get_all(header::CONTENT_TYPE).iter().any(|v| {
        v.as_bytes()
            .trim_ascii_start()
            .to_ascii_lowercase()
            .starts_with(b"multipart/")
    })
}

fn timed_out() -> ConnectError {
    ConnectError::new(
        StatusCode::REQUEST_TIMEOUT,
        CODE_OTHER,
        "request.timeout: The upload was too slow; send the bundle again.",
    )
}

fn broken() -> ConnectError {
    invalid("The upload ended before the whole archive arrived; send it again.")
}

type Chunks = axum::body::BodyDataStream;

/// The next bytes of the body, within the time limits.
async fn next_chunk(
    data: &mut Chunks,
    deadline: tokio::time::Instant,
) -> Result<Option<Bytes>, ConnectError> {
    let limit = (tokio::time::Instant::now() + MAX_IDLE).min(deadline);
    match tokio::time::timeout_at(limit, data.next()).await {
        Ok(Some(Ok(chunk))) => Ok(Some(chunk)),
        Ok(Some(Err(_))) => Err(broken()),
        Ok(None) => Ok(None),
        Err(_) => Err(timed_out()),
    }
}

/// Reads the first bytes of the body, enough to see whether it is gzip,
/// and gives back a body of all of it that the Hub reads as it arrives.
async fn gzip_body(body: Body) -> Result<Body, ConnectError> {
    let deadline = tokio::time::Instant::now() + MAX_UPLOAD_TIME;
    let mut data = body.into_data_stream();
    let mut head = Vec::new();
    while head.len() < 2 {
        match next_chunk(&mut data, deadline).await? {
            Some(chunk) => head.extend_from_slice(&chunk),
            None => break,
        }
    }
    if !head.starts_with(&[0x1f, 0x8b]) {
        return Err(ConnectError::new(
            StatusCode::BAD_REQUEST,
            CODE_OTHER,
            NOT_GZIP_TEXT,
        ));
    }
    // The rest, chunk by chunk; after an error nothing more is read.
    let rest = futures_util::stream::unfold(
        (data, Some(Bytes::from(head)), false),
        move |(mut data, head, done)| async move {
            if done {
                return None;
            }
            if let Some(head) = head {
                return Some((Ok(head), (data, None, false)));
            }
            match next_chunk(&mut data, deadline).await {
                Ok(Some(chunk)) => Some((Ok(chunk), (data, None, false))),
                Ok(None) => None,
                Err(e) => Some((Err(std::io::Error::other(e.error)), (data, None, true))),
            }
        },
    );
    Ok(Body::from_stream(rest))
}

/// `POST /v1/content/{guid}/bundles`: the archive, held by the Hub for the
/// space of the content item.
pub async fn upload(
    caller: &Caller<'_>,
    uploads: &Arc<Uploads>,
    guid: &str,
    headers: &HeaderMap,
    body: Body,
) -> Result<Value, ConnectError> {
    let space = content::find(caller, guid).await?;
    if is_multipart(headers) {
        return Err(ConnectError::new(
            StatusCode::BAD_REQUEST,
            CODE_OTHER,
            MULTIPART_TEXT,
        ));
    }
    let user = crate::users::current(caller, false).await?;
    let user = user
        .get("guid")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let _slot = uploads.open(&user)?;
    let body = gzip_body(body).await?;
    let mut sent = vec![(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/gzip"),
    )];
    // So that the Hub refuses an archive too large before reading it.
    if let Some(length) = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok())
    {
        sent.push((header::CONTENT_LENGTH, HeaderValue::from(length)));
    }
    let path = foreign_bundles_path(&space.name, FORMAT);
    let response = caller.raw(Method::POST, &path, sent, body).await?;
    let answer = inner::answer(response).await?;
    let held: ForeignBundle = serde_json::from_value(answer.body).map_err(|_| {
        ConnectError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            CODE_OTHER,
            "hub.error: The Hub's answer to the upload could not be read. Try again.",
        )
    })?;
    Ok(json!({
        "id": held.id.to_string(),
        "content_guid": space.id.to_string(),
        "size": held.size,
        "created_time": Timestamp::from_millis(now_ms()).to_string(),
    }))
}

/// The time now, in milliseconds since the Unix epoch.
pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_form_is_told_apart_whatever_its_case() {
        let mut headers = HeaderMap::new();
        assert!(!is_multipart(&headers));
        headers.insert(header::CONTENT_TYPE, "application/x-gzip".parse().unwrap());
        assert!(!is_multipart(&headers));
        headers.insert(
            header::CONTENT_TYPE,
            " Multipart/Form-Data; boundary=x".parse().unwrap(),
        );
        assert!(is_multipart(&headers));
    }

    #[test]
    fn a_user_has_at_most_two_uploads_at_once() {
        let uploads = Arc::new(Uploads::default());
        let a = uploads.open("u").unwrap();
        let _b = uploads.open("u").unwrap();
        assert_eq!(uploads.open("u").unwrap_err().status, 429);
        assert!(uploads.open("v").is_ok());
        drop(a);
        assert_eq!(uploads.count("u"), 1);
        assert!(uploads.open("u").is_ok());
    }

    #[tokio::test]
    async fn only_gzip_passes_and_every_byte_is_passed_on() {
        let err = gzip_body(Body::from("PK\x03\x04")).await.unwrap_err();
        assert_eq!(err.error, NOT_GZIP_TEXT);
        assert!(gzip_body(Body::empty()).await.is_err());
        let bytes = [0x1f, 0x8b, 8, 0, 1, 2, 3];
        let body = gzip_body(Body::from(bytes.to_vec())).await.unwrap();
        let all = axum::body::to_bytes(body, 100).await.unwrap();
        assert_eq!(all.as_ref(), bytes);
    }
}
