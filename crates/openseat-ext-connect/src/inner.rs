//! The extension's only way to act: requests to the Hub's own API, made
//! inside the process by a client the Hub hands over (C2).
//!
//! The Hub's client marks each request as the extension's, copies the
//! outer request's address and id into it, and the Hub's API admits marked
//! requests only to a fixed list of routes, whatever their token (§7,
//! "Inner routes"). The extension cannot make the mark itself: it holds
//! no type for it.

use crate::error::ConnectError;
use axum::body::Body;
use axum::http::{self, HeaderValue, Method, Request, Response, StatusCode, header};
use std::future::Future;
use std::pin::Pin;

/// The most bytes of an answer of the Hub's API the extension reads.
const MAX_ANSWER_BYTES: usize = 16 * 1024 * 1024;

/// A future of an inner answer.
pub type InnerFuture<'a> = Pin<Box<dyn Future<Output = Response<Body>> + Send + 'a>>;

/// The Hub's API inside the process.
pub trait InnerApi: Send + Sync + 'static {
    /// Sends `request` to the Hub's API. `outer` are the extensions of the
    /// request the extension is answering, from which the Hub copies the
    /// client's address and the request id.
    fn call<'a>(&'a self, outer: &'a http::Extensions, request: Request<Body>) -> InnerFuture<'a>;
}

/// The Hub's API as one caller, with that caller's key.
pub struct Caller<'a> {
    pub api: &'a dyn InnerApi,
    pub outer: &'a http::Extensions,
    pub key: &'a str,
}

/// A success of the Hub's API: its status and JSON body.
pub struct Answer {
    pub status: StatusCode,
    pub body: serde_json::Value,
}

impl Caller<'_> {
    /// Sends a request with the caller's key as a bearer token, and turns
    /// an error of the Hub into Connect's form.
    pub async fn send(
        &self,
        method: Method,
        path: &str,
        body: Option<serde_json::Value>,
    ) -> Result<Answer, ConnectError> {
        self.send_if_match(method, path, body, None).await
    }

    /// As [`Caller::send`], with `If-Match: <revision>` when one is given.
    pub async fn send_if_match(
        &self,
        method: Method,
        path: &str,
        body: Option<serde_json::Value>,
        if_match: Option<i64>,
    ) -> Result<Answer, ConnectError> {
        let mut headers = Vec::new();
        if let Some(revision) = if_match {
            let value =
                HeaderValue::from_str(&format!("\"{revision}\"")).map_err(|_| internal())?;
            headers.push((header::IF_MATCH, value));
        }
        let payload = match body {
            Some(value) => {
                headers.push((
                    header::CONTENT_TYPE,
                    HeaderValue::from_static("application/json"),
                ));
                Body::from(serde_json::to_vec(&value).unwrap_or_default())
            }
            None => Body::empty(),
        };
        let response = self.raw(method, path, headers, payload).await?;
        answer(response).await
    }

    /// Sends a request with the caller's key and the given headers and
    /// body, and hands back the Hub's answer as it is: its body may be a
    /// stream. Every request of the extension goes through here.
    pub async fn raw(
        &self,
        method: Method,
        path: &str,
        headers: Vec<(header::HeaderName, HeaderValue)>,
        body: Body,
    ) -> Result<Response<Body>, ConnectError> {
        let mut builder = Request::builder().method(method).uri(path);
        let bearer = HeaderValue::from_str(&format!("Bearer {}", self.key))
            .map_err(|_| ConnectError::bad_key())?;
        builder = builder.header(header::AUTHORIZATION, bearer);
        for (name, value) in headers {
            builder = builder.header(name, value);
        }
        let request = builder.body(body).map_err(|_| internal())?;
        Ok(self.api.call(self.outer, request).await)
    }

    pub async fn get(&self, path: &str) -> Result<serde_json::Value, ConnectError> {
        Ok(self.send(Method::GET, path, None).await?.body)
    }
}

/// An answer of the Hub's API read as JSON: a success, or its error in
/// Connect's form.
pub async fn answer(response: Response<Body>) -> Result<Answer, ConnectError> {
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), MAX_ANSWER_BYTES)
        .await
        .map_err(|_| internal())?;
    let value: serde_json::Value = if bytes.is_empty() {
        serde_json::Value::Null
    } else {
        serde_json::from_slice(&bytes).map_err(|_| internal())?
    };
    if status.is_success() {
        return Ok(Answer {
            status,
            body: value,
        });
    }
    let text = |field: &str| {
        value
            .get(field)
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    Err(ConnectError::from_hub(
        status,
        &text("code"),
        &text("message"),
    ))
}

fn internal() -> ConnectError {
    ConnectError::new(
        StatusCode::INTERNAL_SERVER_ERROR,
        crate::error::CODE_OTHER,
        "hub.error: The Hub's answer could not be read. Try again.",
    )
}
