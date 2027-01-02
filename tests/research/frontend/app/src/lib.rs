//! The frontend probe (FE-P0): a page in Leptos under the dashboard's policy.
//! It measures; the Hub does not serve it. See ../README.md.

mod kit;
mod route;
mod session;
mod shell;
mod text;
mod transport;
mod ui;
mod wire;

#[cfg(feature = "components")]
mod components;
#[cfg(any(feature = "sample-log", feature = "sample-form"))]
mod samples;
#[cfg(feature = "list")]
mod spaces;

use leptos::{ev, mount::mount_to, prelude::*, task::spawn_local};
use route::Route;
use ui::ui;
use wasm_bindgen::{JsCast, prelude::wasm_bindgen};
use wire::{Me, Meta};

/// The one export.
#[wasm_bindgen]
pub fn start() {
    let place = |id| {
        document()
            .get_element_by_id(id)
            .map(JsCast::unchecked_into::<web_sys::HtmlElement>)
    };
    let (Some(view), Some(side)) = (place("view"), place("top")) else {
        return;
    };
    view.set_text_content(None);
    let route = RwSignal::new(Route::parse(&hash()));
    let problem = RwSignal::new(None::<String>);
    let me = RwSignal::new(None::<(Me, bool)>);
    session::say_problems_to(problem.write_only());
    let follow = window_event_listener(ev::hashchange, move |_| route.set(Route::parse(&hash())));
    std::mem::forget(follow);
    mount_to(side, move || {
        move || {
            me.with(|me| {
                me.as_ref()
                    .map(|(me, galaxies)| shell::sidebar(me, *galaxies, route))
            })
        }
    })
    .forget();
    mount_to(view, move || {
        move || {
            #[cfg(feature = "components")]
            if let Route::Component(name) = route.get() {
                return components::page(&name);
            }
            match (problem.get(), me.get()) {
                (Some(text), _) => stopped(text, problem),
                (None, Some((me, _))) => screen(route.get(), me),
                (None, None) => first(),
            }
        }
    })
    .forget();
    #[cfg(feature = "components")]
    if matches!(route.get_untracked(), Route::Component(_)) {
        return;
    }
    spawn_local(async move {
        let Some(hub) = session::hub_from_page() else {
            session::problem("The page does not say where the Hub is.");
            return;
        };
        transport::set_hub(hub);
        if !session::begin().await {
            return;
        }
        // The session put the address of the screen back.
        route.set(Route::parse(&hash()));
        #[cfg(any(feature = "cron", feature = "zone", feature = "zone-only"))]
        schedule_checks();
        let who = match transport::get::<Me>("/api/v1/users/me").await {
            Ok(who) => who,
            Err(f) if f.status == 401 => return,
            Err(f) => return session::problem(&text::shown(&f.message, 400)),
        };
        let galaxies = transport::get::<Meta>("/api/v1/meta")
            .await
            .is_ok_and(|m| m.galaxies);
        me.set(Some((who, galaxies)));
    });
}

fn hash() -> String {
    window().location().hash().unwrap_or_default()
}

/// What stands on the page until there is a token.
fn first() -> AnyView {
    ui! { <h1>"OpenSeat dashboard"</h1><p aria-busy="true">"Signing in."</p> }.into_any()
}

fn stopped(text: String, problem: RwSignal<Option<String>>) -> AnyView {
    let again = move |_| {
        problem.set(None);
        spawn_local(session::go_through_the_hub());
    };
    ui! {
        <h1>"OpenSeat dashboard"</h1>
        <p class="problem">{text}</p>
        <button type="button" on:click:capture=again>"Sign in again"</button>
    }
    .into_any()
}

fn screen(route: Route, me: Me) -> AnyView {
    let _ = &me;
    match route {
        #[cfg(feature = "list")]
        Route::Spaces => spaces::screen(me),
        #[cfg(feature = "sample-log")]
        Route::Space { name, tab, id } if tab == "logs" => samples::log::screen(name, id),
        #[cfg(feature = "sample-form")]
        Route::Space { name, tab, .. } if tab == "settings" => samples::form::settings(name),
        #[cfg(feature = "sample-form")]
        Route::Space { name, tab, .. } if tab == "secrets" => samples::form::secrets(name),
        Route::NotFound => {
            ui! { <h1>"Not found"</h1><p>"There is no such screen. "</p><a href="#/">"All spaces"</a> }
                .into_any()
        }
        _ => ui! { <h1>"OpenSeat dashboard"</h1><p>"The probe does not have this screen."</p> }
            .into_any(),
    }
}

/// Links what a check of a schedule needs, with a text of the page's address so
/// that the compiler cannot work the answer out.
#[cfg(any(feature = "cron", feature = "zone", feature = "zone-only"))]
fn schedule_checks() {
    let typed = hash();
    #[cfg(feature = "cron")]
    let fine = openseat_types::schedule::Schedule::parse(&typed, None).is_ok();
    #[cfg(all(feature = "zone", not(feature = "cron")))]
    let fine = openseat_types::schedule::Schedule::parse(&typed, Some(&typed)).is_ok();
    #[cfg(all(feature = "zone-only", not(any(feature = "cron", feature = "zone"))))]
    let fine = jiff::tz::TimeZone::get(&typed).is_ok();
    if fine {
        document().set_title("OpenSeat dashboard: a schedule");
    }
}
