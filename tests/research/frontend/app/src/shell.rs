//! The frame of the page (FE-38): the sidebar with the wordmark, the places the
//! person may go to, and the account.

use crate::{
    kit::{self, Icon, bdi, icon, initials},
    route::Route,
    transport,
    ui::ui,
    wire::Me,
};
use leptos::prelude::*;

const ADMIN: [(&str, Icon, &str, &str); 10] = [
    ("users", kit::USER, "Users", "server.users.read"),
    ("groups", kit::GROUP, "Groups", "server.groups.read"),
    ("roles", kit::KEY, "Roles", "server.roles.manage"),
    (
        "integrations",
        kit::PLUG,
        "Integrations",
        "server.integrations.manage",
    ),
    ("backends", kit::SERVER, "Backends", "server.status.read"),
    ("nodes", kit::LAYERS, "Nodes", "server.status.read"),
    ("images", kit::GEAR, "Images", "server.status.read"),
    ("types", kit::FILE, "Content types", "server.status.read"),
    ("events", kit::LIST, "Event log", "server.events.read"),
    ("status", kit::PULSE, "Server status", "server.status.read"),
];

/// Whether the person has a permission of the server.
pub fn may(me: &Me, permission: &str) -> bool {
    me.permissions.iter().any(|p| p == permission)
}

/// The address whose entry is marked for a route; `NotFound` marks none.
fn place(route: &Route) -> Option<String> {
    match route {
        Route::Spaces | Route::Space { .. } => Some(Route::Spaces.href()),
        Route::Galaxies(_) => Some(Route::Galaxies(vec![]).href()),
        Route::Tokens => Some(Route::Tokens.href()),
        Route::Admin(rest) => {
            let part = rest.first().map_or(ADMIN[0].0, String::as_str);
            Some(Route::Admin(vec![part.to_owned()]).href())
        }
        #[allow(unreachable_patterns)]
        _ => None,
    }
}

fn side_link(route: RwSignal<Route>, to: String, shapes: Icon, text: &'static str) -> AnyView {
    let here = to.clone();
    let current = move || (route.with(place).as_ref() == Some(&here)).then_some("true");
    ui! {
        <a href=to class="n" aria-label=text aria-current=current>{icon(shapes)}<span>{text}</span></a>
    }
    .into_any()
}

pub fn sidebar(me: &Me, galaxies: bool, route: RwSignal<Route>) -> AnyView {
    let parts = ADMIN
        .iter()
        .filter(|(.., permission)| may(me, permission))
        .map(|(key, shapes, text, _)| {
            side_link(
                route,
                Route::Admin(vec![(*key).to_owned()]).href(),
                shapes,
                text,
            )
        })
        .collect::<Vec<_>>();
    let label = (!parts.is_empty()).then(|| ui! { <p class="label">"Administration"</p> });
    let first = initials(&me.name).chars().next().unwrap_or('?').to_string();
    ui! {
        <a href="#/" class="wordmark">
            <span class="wordmark-name">"OpenSeat"</span>
            <span class="wordmark-ipa" role="img" aria-label="pronounced open seat">"/\u{259}u.p\u{259}n'si:t/"</span>
            <span class="product">"Dashboard"</span>
        </a>
        <nav aria-label="The dashboard">
            {side_link(route, Route::Spaces.href(), kit::GRID, "Spaces")}
            {galaxies.then(|| side_link(route, Route::Galaxies(vec![]).href(), kit::GALAXY, "Galaxies"))}
            {side_link(route, Route::Tokens.href(), kit::LINK, "Tokens")}
            {label}
            {parts}
        </nav>
        <div class="me">
            <div class="who">
                <span class="av" aria-hidden="true">{first}</span>
                <span class="name">"Signed in as "{bdi(&me.name)}</span>
            </div>
            <nav aria-label="Your account">
                {side_link(route, transport::hub("/auth/account"), kit::USER, "Account pages")}
                {side_link(route, transport::hub("/"), kit::OUT, "Sign out at the Hub")}
            </nav>
        </div>
    }
    .into_any()
}
