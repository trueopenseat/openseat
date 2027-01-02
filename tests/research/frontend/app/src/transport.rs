//! The calls to the Hub's API over the browser's `fetch`, and the token, which
//! is held in this module's memory and nowhere else. The rules are those of
//! `dashboard/src/api.ts`: renewal on the next call, two minutes before the
//! end; the life counted from the arrival of the answer; a token is sent for
//! renewal once.

use crate::{session, wire::TokenAnswer};
use futures::lock::Mutex;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::cell::RefCell;
use std::rc::Rc;
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::JsFuture;
use web_sys::{Headers, RequestCredentials, RequestInit, Response};

const RENEW_BEFORE_MS: f64 = 120_000.0;
/// A token's life when the Hub does not say: half of what it is.
const ASSUMED_LIFE_MS: f64 = 300_000.0;

/// A refusal of the Hub, or no answer (`status` 0).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Failure {
    pub status: u16,
    pub code: String,
    pub message: String,
}

impl Failure {
    fn new(status: u16, message: &str) -> Self {
        Failure {
            status,
            code: String::new(),
            message: message.to_owned(),
        }
    }

    fn of(status: u16, body: &str) -> Self {
        #[derive(Default, Deserialize)]
        #[serde(default)]
        struct Refusal {
            code: String,
            message: Option<String>,
        }
        let said: Refusal = serde_json::from_str(body).unwrap_or_default();
        Failure {
            status,
            code: said.code,
            message: said
                .message
                .unwrap_or_else(|| "The request failed.".to_owned()),
        }
    }
}

struct Token {
    value: String,
    ends_at: f64,
    sent_for_renewal: bool,
}

thread_local! {
    static HUB: RefCell<String> = const { RefCell::new(String::new()) };
    // Whoever holds the lock may renew: the other calls wait for it.
    static TOKEN: Rc<Mutex<Option<Token>>> = Rc::new(Mutex::new(None));
}

pub fn set_hub(origin: String) {
    HUB.set(origin);
}

/// An address of the Hub.
pub fn hub(path: &str) -> String {
    HUB.with_borrow(|hub| format!("{hub}{path}"))
}

fn token() -> Rc<Mutex<Option<Token>>> {
    TOKEN.with(Rc::clone)
}

pub async fn forget_token() {
    *token().lock().await = None;
}

/// The page's own clock.
fn now() -> f64 {
    web_sys::window()
        .and_then(|w| w.performance())
        .map_or(0.0, |p| p.now())
}

fn no_answer(_: JsValue) -> Failure {
    Failure::new(
        0,
        "The Hub did not answer. Check your connection and try again.",
    )
}

async fn ask(
    method: &str,
    path: &str,
    bearer: Option<&str>,
    body: Option<&str>,
    signal: Option<&web_sys::AbortSignal>,
) -> Result<Response, JsValue> {
    let headers = Headers::new()?;
    if let Some(bearer) = bearer {
        headers.set("Authorization", &format!("Bearer {bearer}"))?;
    }
    let init = RequestInit::new();
    init.set_method(method);
    init.set_credentials(RequestCredentials::Omit);
    if let Some(body) = body {
        headers.set("Content-Type", "application/json")?;
        init.set_body(&JsValue::from_str(body));
    }
    init.set_headers(&headers);
    init.set_signal(signal);
    let window = web_sys::window().ok_or(JsValue::NULL)?;
    let answer = JsFuture::from(window.fetch_with_str_and_init(&hub(path), &init)).await?;
    Ok(answer.unchecked_into())
}

async fn text(response: &Response) -> String {
    match response.text() {
        Ok(body) => JsFuture::from(body)
            .await
            .ok()
            .and_then(|t| t.as_string())
            .unwrap_or_default(),
        Err(_) => String::new(),
    }
}

/// Asks for a token, which starts to live when the answer arrives.
async fn take_token(
    path: &str,
    bearer: Option<&str>,
    body: Option<&str>,
) -> Result<Token, Failure> {
    let response = ask("POST", path, bearer, body, None)
        .await
        .map_err(no_answer)?;
    let arrived = now();
    let said = text(&response).await;
    if !response.ok() {
        return Err(Failure::of(response.status(), &said));
    }
    let answer: TokenAnswer =
        serde_json::from_str(&said).map_err(|_| Failure::of(response.status(), ""))?;
    #[allow(clippy::cast_precision_loss)] // seconds
    let life = answer
        .expires_in
        .map_or(ASSUMED_LIFE_MS, |secs| secs as f64 * 1000.0);
    Ok(Token {
        value: answer.token,
        ends_at: arrived + life,
        sent_for_renewal: false,
    })
}

/// The exchange: the code and the secret for a token.
pub async fn exchange(code: &str, secret: &str) -> bool {
    #[derive(Serialize)]
    struct Request<'a> {
        code: &'a str,
        secret: &'a str,
    }
    let Ok(body) = serde_json::to_string(&Request { code, secret }) else {
        return false;
    };
    let given = take_token("/api/v1/auth/dashboard-token", None, Some(&body)).await;
    let worked = given.is_ok();
    *token().lock().await = given.ok();
    worked
}

/// A token that is good for the next call.
async fn fresh() -> Result<String, Failure> {
    let token = token();
    let mut held = token.lock().await;
    if let Some(current) = held.as_mut()
        && now() > current.ends_at - RENEW_BEFORE_MS
    {
        if std::mem::replace(&mut current.sent_for_renewal, true) {
            *held = None;
        } else {
            let bearer = current.value.clone();
            *held = take_token("/api/v1/auth/dashboard-token/renew", Some(&bearer), None)
                .await
                .ok();
        }
    }
    held.as_ref()
        .map(|t| t.value.clone())
        .ok_or_else(|| Failure::of(401, ""))
}

async fn signed_out(failure: Failure) -> Failure {
    forget_token().await;
    session::on_unauthenticated();
    failure
}

async fn request(method: &str, path: &str, body: Option<&str>) -> Result<String, Failure> {
    let bearer = match fresh().await {
        Ok(bearer) => bearer,
        Err(failure) => return Err(signed_out(failure).await),
    };
    let response = ask(method, path, Some(&bearer), body, None)
        .await
        .map_err(no_answer)?;
    let said = text(&response).await;
    match response.status() {
        401 => Err(signed_out(Failure::of(401, &said)).await),
        status if !response.ok() => Err(Failure::of(status, &said)),
        _ => {
            session::on_call_succeeded();
            Ok(said)
        }
    }
}

fn read<T: DeserializeOwned>(said: &str) -> Result<T, Failure> {
    serde_json::from_str(said).map_err(|_| {
        Failure::new(
            200,
            "The Hub's answer was not what this dashboard expects. Load the page again.",
        )
    })
}

pub async fn get<T: DeserializeOwned>(path: &str) -> Result<T, Failure> {
    read(&request("GET", path, None).await?)
}

#[cfg(feature = "sample-form")]
pub async fn post<B: Serialize, T: DeserializeOwned>(path: &str, body: &B) -> Result<T, Failure> {
    let body = serde_json::to_string(body).map_err(|_| Failure::new(0, "Something went wrong."))?;
    read(&request("POST", path, Some(&body)).await?)
}

/// Follows a stream of events, read from the body because an `EventSource`
/// cannot send a header, until it ends or `signal` ends it.
#[cfg(feature = "sample-log")]
pub async fn follow(
    path: &str,
    signal: &web_sys::AbortSignal,
    mut on_frame: impl FnMut(openseat_types::api::SseFrame),
) -> Result<(), Failure> {
    let bearer = match fresh().await {
        Ok(bearer) => bearer,
        Err(failure) => return Err(signed_out(failure).await),
    };
    let response = ask("GET", path, Some(&bearer), None, Some(signal))
        .await
        .map_err(no_answer)?;
    let body = match response.body() {
        Some(body) if response.ok() => body,
        _ => {
            let failure = Failure::of(response.status(), &text(&response).await);
            return Err(if failure.status == 401 {
                signed_out(failure).await
            } else {
                failure
            });
        }
    };
    let reader: web_sys::ReadableStreamDefaultReader = body.get_reader().unchecked_into();
    let mut decoder = openseat_types::api::SseDecoder::new();
    loop {
        let chunk = JsFuture::from(reader.read()).await.map_err(no_answer)?;
        let chunk: web_sys::ReadableStreamReadResult = chunk.unchecked_into();
        if chunk.get_done().unwrap_or(true) {
            return Ok(());
        }
        let bytes = js_sys::Uint8Array::new(&chunk.get_value()).to_vec();
        let frames = decoder
            .push(&bytes)
            .map_err(|_| Failure::new(0, "The request failed."))?;
        frames.into_iter().for_each(&mut on_frame);
    }
}
