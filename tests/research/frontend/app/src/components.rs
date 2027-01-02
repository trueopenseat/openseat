//! One page for each component of FE-13's list, each with foreign text in it
//! and one change after the first draw. The page says `data-done` when the
//! change is drawn.

use crate::ui::ui;
use leptos::prelude::*;

/// A text that would be an element if anything read it as markup.
#[allow(dead_code)]
const FOREIGN: &str = "<img src=x onerror=\"window.__pwned=1\">";

pub fn page(name: &str) -> AnyView {
    match name {
        #[cfg(feature = "c-for")]
        "for" => for_page(),
        #[cfg(feature = "c-show")]
        "show" => show_page(),
        #[cfg(feature = "c-suspense")]
        "suspense" => suspense_page(),
        #[cfg(feature = "c-error")]
        "error" => error_page(),
        _ => ui! { <h1>"No such component"</h1> }.into_any(),
    }
}

/// Runs `change` shortly after the page is drawn.
#[cfg(any(feature = "c-for", feature = "c-show", feature = "c-error"))]
fn later(change: impl FnOnce() + 'static) {
    set_timeout(change, std::time::Duration::from_millis(50));
}

#[cfg(feature = "c-for")]
fn for_page() -> AnyView {
    let rows = RwSignal::new(vec![(1, FOREIGN.to_owned()), (2, "second".to_owned())]);
    later(move || rows.update(|rows| rows.insert(1, (3, format!("added {FOREIGN}")))));
    ui! {
        <h1>"For"</h1>
        <ul>
            <For each=move || rows.get() key=|(id, _)| *id
                children=|(id, text)| ui! { <li data-done=(id == 3).then_some("yes")>{text}</li> } />
        </ul>
    }
    .into_any()
}

#[cfg(feature = "c-show")]
fn show_page() -> AnyView {
    let on = RwSignal::new(false);
    later(move || on.set(true));
    ui! {
        <h1>"Show"</h1>
        <Show when=move || on.get() fallback=|| ui! { <p>"before "{FOREIGN}</p> }>
            <p data-done="yes">"after "{FOREIGN}</p>
        </Show>
    }
    .into_any()
}

#[cfg(feature = "c-suspense")]
fn suspense_page() -> AnyView {
    let text = LocalResource::new(|| async {
        let (tell, told) = futures::channel::oneshot::channel();
        set_timeout(
            move || drop(tell.send(FOREIGN.to_owned())),
            std::time::Duration::from_millis(50),
        );
        told.await.unwrap_or_default()
    });
    ui! {
        <h1>"Suspense"</h1>
        <Suspense fallback=|| ui! { <p>"waiting "{FOREIGN}</p> }>
            {move || text.get().map(|text| ui! { <p data-done="yes">{text}</p> })}
        </Suspense>
    }
    .into_any()
}

#[cfg(feature = "c-error")]
fn error_page() -> AnyView {
    let number = RwSignal::new("1".to_owned());
    later(move || number.set(FOREIGN.to_owned()));
    ui! {
        <h1>"ErrorBoundary"</h1>
        <ErrorBoundary fallback=move |errors| ui! {
            <p data-done="yes">{FOREIGN}": "
                {move || errors.get().into_iter().map(|(_, e)| e.to_string()).collect::<String>()}</p>
        }>
            <p>{move || number.with(|n| n.parse::<i32>())}</p>
        </ErrorBoundary>
    }
    .into_any()
}
