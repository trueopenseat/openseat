//! Sets `innerHTML` of an element through `js_sys::Reflect`, which our own code
//! may not do. Each engine shows whether Trusted Types stop it. What happened is
//! written into the page as text.

use js_sys::Reflect;
use wasm_bindgen::prelude::*;

const MARKUP: &str = "<b id=\"made-by-reflect\">markup</b>";

/// The one export.
#[wasm_bindgen]
pub fn start() {
    let Some(document) = web_sys::window().and_then(|w| w.document()) else {
        return;
    };
    let Ok(el) = document.create_element("div") else {
        return;
    };
    let allowed = Reflect::set(&el, &"innerHTML".into(), &MARKUP.into()).is_ok()
        && el.first_element_child().is_some();
    let words = if allowed { "allowed" } else { "refused" };
    if let (Ok(out), Some(view)) = (
        document.create_element("h1"),
        document.get_element_by_id("view"),
    ) {
        let _ = out.set_attribute("data-reflect", words);
        out.append_with_str_1(words).ok();
        view.append_child(&out).ok();
    }
}
