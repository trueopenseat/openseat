//! The one way to make a view (FE-13), and the one place that sets a property
//! of an element.

/// A view. The scope class turns off the markup that Leptos would otherwise
/// make from strings, which Trusted Types refuse. No other file calls `view!`.
macro_rules! ui {
    ($($view:tt)*) => {
        ::leptos::prelude::view! { class = "os", $($view)* }
    };
}
pub(crate) use ui;

/// Empties or fills a field.
#[cfg(feature = "sample-form")]
pub fn set_value(field: &web_sys::HtmlInputElement, value: &str) {
    field.set_value(value);
}
