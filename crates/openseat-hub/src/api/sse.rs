//! Server-sent event streams: a response body fed by a task.

use axum::body::Body;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::Response;
use bytes::Bytes;
use openseat_types::api::{EVENT_STREAM, SSE_KEEP_ALIVE, SseFrame};
use std::convert::Infallible;
use std::future::Future;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;

/// How often an idle stream sends a comment, so that proxies keep it open
/// and a client that went away is noticed.
pub const KEEP_ALIVE: Duration = Duration::from_secs(15);

/// The id of the last event a reconnecting client has.
pub fn last_event_id(headers: &HeaderMap) -> Option<&str> {
    headers
        .get("last-event-id")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|v| !v.is_empty())
}

fn response(body: Body) -> Response {
    let mut response = Response::new(body);
    *response.status_mut() = StatusCode::OK;
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(EVENT_STREAM));
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    // Tells a buffering reverse proxy to pass events on as they come.
    headers.insert("x-accel-buffering", HeaderValue::from_static("no"));
    response
}

/// A stream that holds exactly these frames and ends.
pub fn finished(frames: Vec<SseFrame>) -> Response {
    let text: String = frames.iter().map(SseFrame::encode).collect();
    response(Body::from(text))
}

/// The writing end of a stream.
#[derive(Clone)]
pub struct Sender {
    tx: mpsc::Sender<Result<Bytes, Infallible>>,
}

impl Sender {
    /// Sends one frame. `false` when the client has gone: stop producing.
    pub async fn send(&self, frame: &SseFrame) -> bool {
        self.tx.send(Ok(Bytes::from(frame.encode()))).await.is_ok()
    }

    /// Waits for `next`, sending keep-alive comments meanwhile. `None`
    /// when the client went away first.
    pub async fn until_closed<T>(&self, next: impl Future<Output = T>) -> Option<T> {
        tokio::pin!(next);
        loop {
            tokio::select! {
                value = &mut next => return Some(value),
                () = tokio::time::sleep(KEEP_ALIVE) => {
                    let alive = Bytes::from_static(SSE_KEEP_ALIVE.as_bytes());
                    if self.tx.send(Ok(alive)).await.is_err() {
                        return None;
                    }
                }
                () = self.tx.closed() => return None,
            }
        }
    }
}

/// A stream fed by `produce`, which runs until it returns or the client
/// goes away.
pub fn stream<F, Fut>(produce: F) -> Response
where
    F: FnOnce(Sender) -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let (tx, rx) = mpsc::channel(64);
    tokio::spawn(produce(Sender { tx }));
    response(Body::from_stream(ReceiverStream::new(rx)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use http_body_util::BodyExt;
    use openseat_types::api::SseDecoder;

    #[tokio::test]
    async fn frames_arrive_in_order_and_the_stream_ends_with_its_producer() {
        let response = stream(|sender| async move {
            for n in 0..3 {
                let mut frame = SseFrame::json("line", &n);
                frame.id = Some(n.to_string());
                assert!(sender.send(&frame).await);
            }
        });
        assert_eq!(response.headers()[header::CONTENT_TYPE], EVENT_STREAM);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let frames = SseDecoder::new().push(&bytes).unwrap();
        let ids: Vec<_> = frames.iter().map(|f| f.id.clone().unwrap()).collect();
        assert_eq!(ids, ["0", "1", "2"]);
    }

    #[tokio::test]
    async fn a_producer_learns_that_the_client_went_away() {
        let (told, heard) = tokio::sync::oneshot::channel();
        let response = stream(|sender| async move {
            let gone = sender.until_closed(std::future::pending::<()>()).await;
            let _ = told.send(gone.is_none());
        });
        drop(response);
        assert!(heard.await.unwrap());
    }

    #[test]
    fn the_last_event_id_is_read_when_it_is_there() {
        let mut headers = HeaderMap::new();
        assert_eq!(last_event_id(&headers), None);
        headers.insert("Last-Event-ID", " 17 ".parse().unwrap());
        assert_eq!(last_event_id(&headers), Some("17"));
    }
}
