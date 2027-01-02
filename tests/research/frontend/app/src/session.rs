//! Getting a token (§3.2): a secret of the page's own, a trip through the Hub
//! with its digest, and back with a code that the API takes with the secret.
//! The trip's record and the count of trips are in session storage under the
//! names of `dashboard/src/session.ts`; the token is not.

use crate::{route::encode, transport};
use leptos::prelude::*;
use serde::{Deserialize, Serialize};
use std::cell::Cell;
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::JsFuture;
use web_sys::{Storage, Window};

const PENDING: &str = "openseat.dashboard.pending";
const ATTEMPTS: &str = "openseat.dashboard.attempts";
const MAX_ATTEMPTS: u32 = 3;
const TRIP_LIMIT_MS: f64 = 5.0 * 60_000.0;
pub const NO_SIGN_IN: &str = "The Hub did not give the dashboard a sign-in. Try again.";

#[derive(Serialize, Deserialize)]
struct Pending {
    secret: String,
    state: String,
    at: String,
    made: f64,
}

#[derive(Serialize, Deserialize)]
struct Attempts {
    n: u32,
    made: f64,
}

thread_local! {
    static TRIP: Cell<bool> = const { Cell::new(false) };
    static PROVEN: Cell<bool> = const { Cell::new(false) };
    static PROBLEM: Cell<Option<WriteSignal<Option<String>>>> = const { Cell::new(None) };
}

/// Where a problem of the session is shown.
pub fn say_problems_to(place: WriteSignal<Option<String>>) {
    PROBLEM.set(Some(place));
}

fn window() -> Option<Window> {
    web_sys::window()
}

/// The session storage, which a browser may refuse.
fn storage() -> Option<Storage> {
    window()?.session_storage().ok()?
}

fn store<T: Serialize>(key: &str, value: &T) -> Option<()> {
    let text = serde_json::to_string(value).ok()?;
    storage()?.set_item(key, &text).ok()
}

fn stored<T: for<'a> Deserialize<'a>>(key: &str) -> Option<T> {
    serde_json::from_str(&storage()?.get_item(key).ok()??).ok()
}

fn unstore(key: &str) {
    if let Some(storage) = storage() {
        let _ = storage.remove_item(key);
    }
}

fn recent(made: f64) -> bool {
    (0.0..=TRIP_LIMIT_MS).contains(&(js_sys::Date::now() - made))
}

fn attempts_made() -> u32 {
    stored::<Attempts>(ATTEMPTS)
        .filter(|a| recent(a.made))
        .map_or(0, |a| a.n)
}

fn base64url(bytes: &[u8]) -> String {
    const LETTERS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::new();
    for three in bytes.chunks(3) {
        let n = three.iter().fold(0u32, |n, b| (n << 8) | u32::from(*b)) << (8 * (3 - three.len()));
        for i in 0..=three.len() {
            out.push(char::from(LETTERS[(n >> (18 - 6 * i)) as usize & 63]));
        }
    }
    out
}

fn random_text() -> Option<String> {
    let mut bytes = [0u8; 32];
    window()?
        .crypto()
        .ok()?
        .get_random_values_with_u8_array(&mut bytes)
        .ok()?;
    Some(base64url(&bytes))
}

async fn digest_of(secret: &str) -> Option<String> {
    let digest = window()?
        .crypto()
        .ok()?
        .subtle()
        .digest_with_str_and_u8_array("SHA-256", secret.as_bytes())
        .ok()?;
    let digest = JsFuture::from(digest).await.ok()?;
    Some(base64url(&js_sys::Uint8Array::new(&digest).to_vec()))
}

/// An address that is kept over a trip: `#/` and a few harmless characters.
fn is_route(at: &str) -> bool {
    at.strip_prefix("#/").is_some_and(|rest| {
        rest.len() <= 300
            && rest
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._~%/-".contains(&b))
    })
}

/// Sends the browser to the Hub for a code, at most three times without a call
/// that worked. Answers whether it goes.
async fn make_trip() -> Option<()> {
    let tried = attempts_made();
    if tried >= MAX_ATTEMPTS {
        return None;
    }
    let secret = random_text()?;
    let state = random_text()?[..22].to_owned();
    let location = window()?.location();
    let at = location.hash().ok().filter(|at| is_route(at));
    let made = js_sys::Date::now();
    store(ATTEMPTS, &Attempts { n: tried + 1, made })?;
    let challenge = digest_of(&secret).await?;
    let to = transport::hub(&format!(
        "/auth/dashboard?challenge={}&state={}",
        encode(&challenge),
        encode(&state)
    ));
    store(
        PENDING,
        &Pending {
            secret,
            state,
            at: at.unwrap_or_else(|| "#/".to_owned()),
            made,
        },
    )?;
    location.assign(&to).ok()
}

/// One trip at a time, however many calls ask for it.
pub async fn go_through_the_hub() {
    if TRIP.replace(true) {
        return;
    }
    if make_trip().await.is_none() {
        TRIP.set(false);
        problem(NO_SIGN_IN);
    }
}

pub fn problem(text: &str) {
    clear_attempts();
    if let Some(place) = PROBLEM.get() {
        place.set(Some(text.to_owned()));
    }
}

fn clear_attempts() {
    unstore(ATTEMPTS);
    unstore(PENDING);
    TRIP.set(false);
}

/// The first call that works ends the count of trips.
pub fn on_call_succeeded() {
    if !PROVEN.replace(true) {
        clear_attempts();
    }
}

pub fn on_unauthenticated() {
    leptos::task::spawn_local(go_through_the_hub());
}

/// The code and the state that the Hub put into the address.
fn code_from_fragment(hash: &str) -> Option<(String, String)> {
    let mut code = None;
    let mut state = None;
    for pair in hash.strip_prefix('#')?.split('&') {
        match pair.split_once('=')? {
            ("code", value) => code = Some(value.to_owned()),
            ("state", value) => state = Some(value.to_owned()),
            _ => {}
        }
    }
    code.zip(state)
}

/// What the page does first. Answers whether there is a token; if not, the
/// browser is on its way to the Hub, or the problem is said.
pub async fn begin() -> bool {
    let Some(window) = window() else {
        return false;
    };
    if !window.is_secure_context() {
        problem("The dashboard needs a secure connection (https) to sign in.");
        return false;
    }
    let hash = window.location().hash().unwrap_or_default();
    let Some((code, state)) = code_from_fragment(&hash) else {
        go_through_the_hub().await;
        return false;
    };
    let pending: Option<Pending> = stored(PENDING);
    unstore(PENDING);
    // Out of the address at once, so that the code is in no history entry.
    let at = pending
        .as_ref()
        .map(|p| p.at.as_str())
        .filter(|at| is_route(at))
        .unwrap_or("#/");
    if let (Ok(history), Ok(path)) = (window.history(), window.location().pathname()) {
        let _ = history.replace_state_with_url(
            &wasm_bindgen::JsValue::NULL,
            "",
            Some(&format!("{path}{at}")),
        );
    }
    let worked = match pending {
        Some(p) if p.secret.len() == 43 && p.state == state && recent(p.made) => {
            transport::exchange(&code, &p.secret).await
        }
        _ => false,
    };
    if !worked {
        problem("The sign-in did not complete.");
    }
    worked
}

/// The Hub's origin, from the page.
pub fn hub_from_page() -> Option<String> {
    let meta = window()?
        .document()?
        .query_selector("meta[name=\"openseat-hub\"]")
        .ok()??;
    let content = meta
        .unchecked_ref::<web_sys::Element>()
        .get_attribute("content")?;
    let url = web_sys::Url::new(&content).ok()?;
    (url.origin() == content).then_some(content)
}

/// Sends the browser to the Hub's page of a prepared review, and keeps what is
/// needed to come back.
#[cfg(feature = "sample-form")]
pub fn go_to_review(id: &str) -> bool {
    #[derive(Serialize)]
    struct Return<'a> {
        id: &'a str,
        at: String,
        made: f64,
    }
    let fine = (1..=100).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    let Some(location) = window().map(|w| w.location()).filter(|_| fine) else {
        return false;
    };
    let at = location.hash().ok().filter(|at| is_route(at));
    let record = Return {
        id,
        at: at.unwrap_or_else(|| "#/".to_owned()),
        made: js_sys::Date::now(),
    };
    store("openseat.dashboard.review", &record).is_some()
        && location
            .assign(&transport::hub(&format!("/auth/review/{id}")))
            .is_ok()
}
