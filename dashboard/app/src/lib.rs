//! The dashboard in the browser. So far it says only that it is not finished:
//! it makes no call to the Hub, reads no storage and has no session.

mod ui;

use leptos::{mount::mount_to, prelude::*};
use ui::ui;
use wasm_bindgen::prelude::wasm_bindgen;

/// The one export: draws the page in the place that its HTML gives.
#[wasm_bindgen]
pub fn start() {
    if let Some(view) = ui::emptied("view") {
        mount_to(view, unfinished).forget();
    }
}

fn unfinished() -> AnyView {
    ui! {
        <h1>"OpenSeat dashboard"</h1>
        <p>"The new dashboard is not finished and shows no spaces."</p>
    }
    .into_any()
}
