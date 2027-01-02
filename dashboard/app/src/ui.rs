//! The one way to make a view, and the one place that touches an element of
//! the page's own HTML.

use leptos::prelude::document;
use wasm_bindgen::JsCast;
use web_sys::HtmlElement;

/// A view. The scope class turns off the markup that Leptos would otherwise
/// make from strings, which Trusted Types refuse. No other file calls `view!`.
macro_rules! ui {
    ($($view:tt)*) => {
        ::leptos::prelude::view! { class = "os", $($view)* }
    };
}
pub(crate) use ui;

/// The element `id` of the page, without what stood in it.
pub fn emptied(id: &str) -> Option<HtmlElement> {
    let element: HtmlElement = document().get_element_by_id(id)?.dyn_into().ok()?;
    element.set_text_content(None);
    Some(element)
}
