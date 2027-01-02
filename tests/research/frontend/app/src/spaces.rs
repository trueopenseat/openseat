//! The list of spaces: `listScreen` and `spacesList` of
//! `dashboard/src/screens.ts`, in Leptos.

use crate::{
    kit::{FIND, UP, bdi, checked_href, command, empty_state, failed, icon, state_mark, tile},
    route::{Route, encode},
    shell::may,
    text::{shown, words},
    transport::{self, Failure},
    ui::ui,
    wire::{Me, word},
};
use leptos::{prelude::*, task::spawn_local};
use openseat_types::api::{
    Page,
    spaces::{SpaceState, SpaceSummary},
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Filter {
    All,
    Running,
    Attention,
    Mine,
}

const FILTERS: [(Filter, &str); 4] = [
    (Filter::All, "All"),
    (Filter::Running, "Running"),
    (Filter::Attention, "Needs attention"),
    (Filter::Mine, "Mine"),
];

fn needs_attention(row: &SpaceSummary) -> bool {
    matches!(
        row.state,
        SpaceState::CrashLoop | SpaceState::PlatformChanged | SpaceState::AtCapacity
    )
}

fn fits(row: &SpaceSummary, filter: Filter) -> bool {
    match filter {
        Filter::Running => matches!(
            row.state,
            SpaceState::Starting
                | SpaceState::Serving
                | SpaceState::AtCapacity
                | SpaceState::Ready
                | SpaceState::Running
        ),
        Filter::Attention => needs_attention(row),
        Filter::All | Filter::Mine => true,
    }
}

/// What the list says about itself: how many rows are here, and that more wait.
fn summary(rows: &[SpaceSummary], filter: Filter, more: bool) -> String {
    let noun = |n: usize| format!("{n}{}", if n == 1 { " space" } else { " spaces" });
    let attention = rows.iter().filter(|r| needs_attention(r)).count();
    let mut text = if matches!(filter, Filter::Running | Filter::Attention) {
        let shown = rows.iter().filter(|r| fits(r, filter)).count();
        let end = if more { " (on this page so far)." } else { "." };
        format!("{shown} of {} loaded{end}", noun(rows.len()))
    } else {
        noun(rows.len()) + if more { " on this page so far." } else { "." }
    };
    if attention > 0 && filter != Filter::Attention {
        let verb = if attention == 1 { "needs" } else { "need" };
        text += &format!(" {attention} {verb} attention.");
    }
    text
}

fn row(space: SpaceSummary) -> AnyView {
    let name = space.name.to_string();
    let title = space
        .title
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| name.clone());
    let href = Route::Space {
        name: name.clone(),
        tab: "status".to_owned(),
        id: None,
    }
    .href();
    let version = space
        .active_version
        .map_or_else(|| "Nothing deployed".to_owned(), |v| format!("Version {v}"));
    let changed = space.updated_at.to_string();
    let open = checked_href(&space.url).map(|to| {
        let label = format!("Open {}", shown(&title, 100));
        ui! { <a href=to class="btn s" rel="noreferrer noopener" aria-label=label>"Open"</a> }
    });
    ui! {
        <li class="row">
            {tile(&title, &name)}
            <div>
                <a href=href class="nm-link"><span class="nm">{bdi(&title)}</span></a>
                <span class="mt">{words(&space.content_type)}" \u{b7} "{bdi(&name)}</span>
            </div>
            <div>{state_mark(&word(&space.state))}</div>
            <div class="h">
                <span class="nm">{version}</span>
                <span class="mt">"Changed "{changed[..10].to_owned()}</span>
            </div>
            <div>{open}</div>
        </li>
    }
    .into_any()
}

pub fn screen(me: Me) -> AnyView {
    let publishes = may(&me, "server.spaces.create");
    let rows = RwSignal::new(Vec::<SpaceSummary>::new());
    let next = RwSignal::new(None::<String>);
    let filter = RwSignal::new(Filter::All);
    let query = RwSignal::new(String::new());
    let failure = RwSignal::new(None::<Failure>);
    let loaded = RwSignal::new(false);
    // Counts the lists that were begun: an answer for an earlier one is late.
    let generation = RwSignal::new(0_u32);

    let fetch_page = move || {
        let mine = generation.get_untracked();
        let mut path = "/api/v1/spaces?limit=50".to_owned();
        if let Some(after) = next.get_untracked() {
            path += &format!("&after={}", encode(&after));
        }
        query.with_untracked(|q| {
            if !q.is_empty() {
                path += &format!("&q={}", encode(q));
            }
        });
        if filter.get_untracked() == Filter::Mine {
            path += &format!("&owner={}", encode(&me.name));
        }
        spawn_local(async move {
            let answer = transport::get::<Page<SpaceSummary>>(&path).await;
            if generation.try_get_untracked() != Some(mine) {
                return;
            }
            match answer {
                Ok(page) => {
                    rows.update(|rows| rows.extend(page.items));
                    next.set(page.next);
                    loaded.set(true);
                }
                Err(f) => failure.set(Some(f)),
            }
        });
    };
    // A new search or a new owner starts the list again; the other filters
    // only choose among the rows that are here.
    let begin = {
        let fetch_page = fetch_page.clone();
        move || {
            generation.update(|g| *g += 1);
            rows.set(Vec::new());
            next.set(None);
            failure.set(None);
            loaded.set(false);
            fetch_page();
        }
    };
    begin();

    let choose = {
        let begin = begin.clone();
        move |to: Filter| {
            let before = filter.get_untracked();
            filter.set(to);
            if (before == Filter::Mine) != (to == Filter::Mine) {
                begin();
            }
        }
    };
    let filters = FILTERS
        .iter()
        .map(|(key, label)| {
            let (key, choose) = (*key, choose.clone());
            ui! {
                <button type="button" aria-current=move || (filter.get() == key).then_some("true")
                    on:click:capture=move |_| choose(key)>{*label}</button>
            }
        })
        .collect_view();
    let search = move |event| {
        query.set(event_target_value(&event).trim().to_owned());
        begin();
    };
    let sub = move || {
        if loaded.get() {
            rows.with(|rows| summary(rows, filter.get(), next.with(Option::is_some)))
        } else {
            String::new()
        }
    };
    let chosen = move || {
        rows.with(|rows| {
            rows.iter()
                .filter(|r| fits(r, filter.get()))
                .cloned()
                .collect::<Vec<_>>()
        })
    };
    let body = move || {
        if let Some(f) = failure.get() {
            return failed(&f);
        }
        if !loaded.get() {
            return crate::kit::loading();
        }
        if rows.with(Vec::is_empty) && query.with(String::is_empty) && filter.get() != Filter::Mine
        {
            let todo = if publishes {
                ui! { "Deploy one with "{command("openseat deploy")}" from the project's folder." }
                    .into_any()
            } else {
                "Ask the owner of a space to give you access.".into_any()
            };
            return empty_state("You have no spaces.", Some(todo));
        }
        if chosen().is_empty() {
            let todo = if next.with(Option::is_none) {
                "Change the search or the filter."
            } else {
                "More spaces are on the next page: load more to look further."
            };
            return empty_state("No space matches.", Some(todo.into_any()));
        }
        ui! {
            <ul class="card"><For each=chosen key=|s| s.name.to_string() children=row /></ul>
        }
        .into_any()
    };
    let publish = publishes.then(|| {
        ui! {
            <details class="deploy">
                <summary class="btn p">{icon(UP)}"Deploy an app"</summary>
                <div class="card">
                    <p>"Deploy from the folder of the project:"</p>
                    <p>{command("openseat deploy")}</p>
                    <p class="sub">"The command line signs in once, and then deploys the folder."</p>
                </div>
            </details>
        }
    });
    ui! {
        <div class="top">
            <div><h1>"Spaces"</h1><p class="sub" aria-live="polite">{sub}</p></div>
            {publish}
        </div>
        <div class="bar">
            <div class="find">{icon(FIND)}
                <input type="text" id="find" placeholder="Search spaces" aria-label="Search spaces"
                    autocomplete="off" on:input:capture=search />
            </div>
            <div class="seg" role="group" aria-label="Show">{filters}</div>
        </div>
        <div>{body}</div>
        <button type="button" hidden=move || next.with(Option::is_none)
            on:click:capture=move |_| fetch_page()>"Load more"</button>
    }
    .into_any()
}
