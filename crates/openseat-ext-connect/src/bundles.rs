//! `POST /v1/content/{guid}/bundles` (§2): the archive a client uploads,
//! passed as it arrives to the Hub's foreign-bundle API
//! (`POST /spaces/{name}/foreign-bundles?format=connect`), which checks it
//! and holds it for a deployment (§3).
//!
//! The archive is never kept in memory: its bytes go to the Hub's upload
//! as they come, after a look at the first two, which must be gzip's. Its
//! size is bounded by the Hub (`limits.bundle_size`, refused before a byte
//! is read when `Content-Length` says so), and so is its time once it
//! reaches the Hub (a stalled or endless upload is `408`
//! `request.timeout`) and the number of uploads of one user and of all.
//! The first bytes are awaited here within [`MAX_IDLE`], and one user
//! sends at most [`MAX_UPLOADS_PER_USER`] through the extension at once.
//! An upload that ends early, or is refused, leaves nothing held: the Hub
//! discards what arrived. A refusal reads on a little of what the client
//! still sends ([`DRAIN_BYTES`], [`DRAIN_TIME`]), so that a client which
//! sends its whole body before it reads sees the answer, not a reset.

use crate::content::{self, invalid};
use crate::error::{CODE_OTHER, ConnectError};
use crate::inner::{self, Caller};
use crate::slots::PerUser;
use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use futures_util::StreamExt;
use openseat_types::api::Timestamp;
use openseat_types::api::foreign_bundles::{ForeignBundle, foreign_bundles_path};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;

/// The format of the Hub's converter for Connect bundles.
pub const FORMAT: &str = "connect";

/// The longest wait for the first bytes of an upload. After them the
/// Hub's limits on time apply.
pub const MAX_IDLE: Duration = Duration::from_secs(60);

/// The most uploads one user sends at once. Every client sends one.
pub const MAX_UPLOADS_PER_USER: usize = 2;

/// What a refusal reads of the rest of the body, at most, before it
/// answers.
pub const DRAIN_BYTES: usize = 1024 * 1024;
/// The longest a refusal reads the rest of the body.
pub const DRAIN_TIME: Duration = Duration::from_secs(2);

/// The text of the refusal of a `multipart/form-data` upload (C15).
pub const MULTIPART_TEXT: &str = "connect.upload_unsupported: This server takes the bundle as a \
     plain archive. Deploy without --metadata and without CONNECT_SERVER_VERSION, from outside a \
     Git checkout if CONNECT_SERVER_VERSION is set.";

/// The text of the refusal of a body that is not gzip.
pub const NOT_GZIP_TEXT: &str = "request.invalid: The bundle must be a gzip-compressed tar \
     archive (.tar.gz), sent as the body of the request.";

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

fn throttled() -> ConnectError {
    ConnectError::new(
        StatusCode::TOO_MANY_REQUESTS,
        CODE_OTHER,
        format!(
            "auth.throttled: You are uploading {MAX_UPLOADS_PER_USER} bundles already, which is \
             the most one user may at once. Wait for them to end."
        ),
    )
}

/// The body of an upload. It is shared, so that what is left of it can
/// still be read after the Hub dropped the part it was given.
type Chunks = Arc<Mutex<futures_util::stream::Fuse<axum::body::BodyDataStream>>>;

/// Reads and drops what is left of the body, at most [`DRAIN_BYTES`] and
/// for at most [`DRAIN_TIME`].
async fn drain(data: &Chunks) {
    let deadline = tokio::time::Instant::now() + DRAIN_TIME;
    let Ok(mut data) = tokio::time::timeout_at(deadline, data.lock()).await else {
        return;
    };
    let mut read = 0usize;
    while read < DRAIN_BYTES {
        match tokio::time::timeout_at(deadline, data.next()).await {
            Ok(Some(Ok(chunk))) => read += chunk.len(),
            _ => return,
        }
    }
}

/// Reads the first bytes of the body, enough to see whether it is gzip,
/// and gives back a body of all of it that the Hub reads as it arrives.
async fn gzip_body(data: &Chunks) -> Result<Body, ConnectError> {
    let mut head = Vec::new();
    {
        let mut stream = data.lock().await;
        while head.len() < 2 {
            match tokio::time::timeout(MAX_IDLE, stream.next()).await {
                Ok(Some(Ok(chunk))) => head.extend_from_slice(&chunk),
                Ok(Some(Err(_))) => return Err(broken()),
                Ok(None) => break,
                Err(_) => return Err(timed_out()),
            }
        }
    }
    if !head.starts_with(&[0x1f, 0x8b]) {
        return Err(ConnectError::new(
            StatusCode::BAD_REQUEST,
            CODE_OTHER,
            NOT_GZIP_TEXT,
        ));
    }
    // The rest, chunk by chunk, as the Hub asks for it; the Hub bounds its
    // time. After an error nothing more is read.
    let rest = futures_util::stream::unfold(
        (Arc::clone(data), Some(Bytes::from(head)), false),
        move |(data, head, done)| async move {
            if done {
                return None;
            }
            if let Some(head) = head {
                return Some((Ok(head), (data, None, false)));
            }
            let next = data.lock().await.next().await;
            match next {
                Some(Ok(chunk)) => Some((Ok(chunk), (data, None, false))),
                None => None,
                Some(Err(e)) => Some((Err(std::io::Error::other(e)), (data, None, true))),
            }
        },
    );
    Ok(Body::from_stream(rest))
}

/// `POST /v1/content/{guid}/bundles`: the archive, held by the Hub for the
/// space of the content item.
pub async fn upload(
    caller: &Caller<'_>,
    uploads: &Arc<PerUser>,
    guid: &str,
    headers: &HeaderMap,
    body: Body,
) -> Result<Value, ConnectError> {
    let data: Chunks = Arc::new(Mutex::new(body.into_data_stream().fuse()));
    let result = send(caller, uploads, guid, headers, &data).await;
    if result.is_err() {
        drain(&data).await;
    }
    result
}

async fn send(
    caller: &Caller<'_>,
    uploads: &Arc<PerUser>,
    guid: &str,
    headers: &HeaderMap,
    data: &Chunks,
) -> Result<Value, ConnectError> {
    let space = content::find(caller, guid).await?;
    if is_multipart(headers) {
        return Err(ConnectError::new(
            StatusCode::BAD_REQUEST,
            CODE_OTHER,
            MULTIPART_TEXT,
        ));
    }
    let user = crate::users::id(caller).await?;
    let _slot = uploads.open(&user).ok_or_else(throttled)?;
    let body = gzip_body(data).await?;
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

    #[tokio::test]
    async fn only_gzip_passes_and_every_byte_is_passed_on() {
        let chunks =
            |body: Body| -> Chunks { Arc::new(Mutex::new(body.into_data_stream().fuse())) };
        let err = gzip_body(&chunks(Body::from("PK\x03\x04")))
            .await
            .unwrap_err();
        assert_eq!(err.error, NOT_GZIP_TEXT);
        assert!(gzip_body(&chunks(Body::empty())).await.is_err());
        let bytes = [0x1f, 0x8b, 8, 0, 1, 2, 3];
        let body = gzip_body(&chunks(Body::from(bytes.to_vec())))
            .await
            .unwrap();
        let all = axum::body::to_bytes(body, 100).await.unwrap();
        assert_eq!(all.as_ref(), bytes);
    }

    #[tokio::test]
    async fn a_refusal_reads_a_bounded_part_of_what_is_left() {
        let pieces = (0..4).map(|_| Ok::<_, std::io::Error>(vec![0u8; DRAIN_BYTES / 2]));
        let data: Chunks = Arc::new(Mutex::new(
            Body::from_stream(futures_util::stream::iter(pieces))
                .into_data_stream()
                .fuse(),
        ));
        drain(&data).await;
        let left = data.lock().await.next().await;
        assert!(left.is_some(), "the rest is not read");
    }
}
