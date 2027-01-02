//! `logsTab` of `dashboard/src/screens.ts` with its log view: the lines of a
//! space's instances as they arrive, a search, two boxes for the streams, a
//! chooser of instances and what one instance is.

use crate::{
    kit::{FIND, bdi, empty_state, failure_parts, icon, loading, state_mark},
    route::{Route, encode},
    text::{shown, when, words},
    transport::{self, Failure},
    ui::ui,
    wire::word,
};
use leptos::{prelude::*, task::spawn_local};
use openseat_types::api::{LogStream, Page, instances::Instance, logs::LogLine};
use std::collections::VecDeque;

const MAX_LINES: usize = 2000;
const LINE_CUT: usize = 1000;

#[derive(Clone)]
struct Kept {
    /// Counts the lines, so that each keeps its place in the page.
    number: u64,
    stream: LogStream,
    text: String,
}

/// The lines that are shown, and those that wait for the next frame: however
/// many arrive, the page is drawn once for each.
#[derive(Clone, Copy)]
struct Log {
    lines: RwSignal<VecDeque<Kept>>,
    waiting: StoredValue<Vec<Kept>>,
    count: StoredValue<u64>,
}

impl Log {
    fn push(self, stream: LogStream, text: String) {
        let number = self.count.try_update_value(|n| {
            *n += 1;
            *n
        });
        let kept = Kept {
            number: number.unwrap_or(0),
            stream,
            text,
        };
        let first = self.waiting.try_update_value(|waiting| {
            waiting.push(kept);
            waiting.len() == 1
        });
        if first == Some(true) {
            request_animation_frame(move || self.flush());
        }
    }

    fn flush(self) {
        let Some(batch) = self.waiting.try_update_value(std::mem::take) else {
            return;
        };
        self.lines.try_update(|lines| {
            lines.extend(batch);
            let over = lines.len().saturating_sub(MAX_LINES);
            lines.drain(..over);
        });
    }
}

/// One line: its text with each hit of the search marked.
fn line(kept: Kept, needle: &str) -> AnyView {
    let class = if kept.stream == LogStream::Stderr {
        "err"
    } else {
        ""
    };
    if needle.is_empty() {
        return ui! { <span class=class>{kept.text}"\n"</span> }.into_any();
    }
    let parts = kept
        .text
        .split(needle)
        .enumerate()
        .map(|(i, part)| {
            let hit = (i > 0).then(|| ui! { <span class="hit">{needle.to_owned()}</span> });
            ui! { {hit}{part.to_owned()} }
        })
        .collect_view();
    ui! { <span class=class>{parts}"\n"</span> }.into_any()
}

/// The first characters of an instance's id.
fn short_id(id: &str) -> String {
    shown(id, 200).chars().take(8).collect()
}

/// What one instance is, at the moment the screen opened.
fn header(i: &Instance) -> AnyView {
    let id = i.id.to_string();
    let settings = if i.spec_current {
        "Runs the current settings"
    } else {
        "Runs older settings; it is replaced when it ends"
    };
    let pod = i.pod.as_ref().map(|pod| {
        let node = pod
            .node
            .as_ref()
            .map(|node| ui! { <dt>"Node"</dt><dd>{bdi(node)}</dd> });
        ui! { <dt>"Pod"</dt><dd>{bdi(&pod.name)}</dd>{node} }
    });
    ui! {
        <section aria-label=format!("Instance {}", short_id(&id)) class="instance">
            <dl>
                <dt>"Instance"</dt><dd>{bdi(&id)}</dd>
                <dt>"Version"</dt><dd>{i.version.to_string()}</dd>
                <dt>"State"</dt><dd>{state_mark(&word(&i.state))}</dd>
                <dt>"Slots in use"</dt><dd>{format!("{} of {}", i.slots_in_use, i.slots)}</dd>
                <dt>"Started"</dt><dd>{when(&i.started_at.to_string())}</dd>
                <dt>"Settings"</dt><dd>{settings}</dd>
                {pod}
            </dl>
        </section>
    }
    .into_any()
}

async fn instances_of(name: &str) -> Option<Vec<Instance>> {
    let path = format!("/api/v1/spaces/{}/instances", encode(name));
    transport::get::<Page<Instance>>(&path)
        .await
        .ok()
        .map(|page| page.items)
}

pub fn screen(name: String, instance: Option<String>) -> AnyView {
    let rows = RwSignal::new(None::<Vec<Instance>>);
    {
        let name = name.clone();
        spawn_local(async move {
            let found = instances_of(&name).await.unwrap_or_default();
            rows.try_set(Some(found));
        });
    }
    ui! {
        <h2>"Logs"</h2>
        {move || match rows.get() {
            None => loading(),
            Some(rows) => opened(name.clone(), instance.clone(), rows),
        }}
    }
    .into_any()
}

fn chooser(name: &str, instance: Option<&str>, rows: &[Instance]) -> AnyView {
    let choice = |id: Option<&str>, text: String| {
        let to = Route::Space {
            name: name.to_owned(),
            tab: "logs".to_owned(),
            id: id.map(str::to_owned),
        };
        let current = (id == instance).then_some("true");
        ui! { <li><a href=to.href() aria-current=current title=id.map(str::to_owned)>{text}</a></li> }
            .into_any()
    };
    let mut options = vec![choice(None, "All instances".to_owned())];
    options.extend(rows.iter().map(|i| {
        let id = i.id.to_string();
        let text = format!(
            "{} \u{b7} version {} \u{b7} {}",
            short_id(&id),
            i.version,
            words(&word(&i.state))
        );
        choice(Some(&id), text)
    }));
    if let Some(id) = instance
        && !rows.iter().any(|i| i.id.to_string() == id)
    {
        options.push(choice(Some(id), short_id(id)));
    }
    ui! { <nav aria-label="Instance to read the log of"><ul class="seg">{options}</ul></nav> }
        .into_any()
}

fn opened(name: String, instance: Option<String>, rows: Vec<Instance>) -> AnyView {
    let log = Log {
        lines: RwSignal::new(VecDeque::new()),
        waiting: StoredValue::new(Vec::new()),
        count: StoredValue::new(0),
    };
    let needle = RwSignal::new(String::new());
    let (out, err) = (RwSignal::new(true), RwSignal::new(true));
    let note = RwSignal::new(Ok::<String, Failure>("Connecting.".to_owned()));
    let Ok(controller) = web_sys::AbortController::new() else {
        return loading();
    };
    let controller = StoredValue::new_local(controller);
    on_cleanup(move || {
        controller.try_with_value(web_sys::AbortController::abort);
    });

    let label = match &instance {
        None => "Log of all instances".to_owned(),
        Some(id) => format!("Log of instance {}", short_id(id)),
    };
    let chooser = chooser(&name, instance.as_deref(), &rows);
    let header = instance
        .as_ref()
        .and_then(|id| rows.iter().find(|i| i.id.to_string() == *id))
        .map(header);
    let all = Route::Space {
        name: name.clone(),
        tab: "logs".to_owned(),
        id: None,
    }
    .href();
    spawn_local(follow(name, instance, log, note, controller));

    let shown_lines = move || {
        let (needle, out, err) = (needle.get(), out.get(), err.get());
        log.lines.with(|lines| {
            lines
                .iter()
                .filter(|l| {
                    l.text.contains(&needle)
                        && match l.stream {
                            LogStream::Stdout => out,
                            LogStream::Stderr => err,
                            #[allow(unreachable_patterns)]
                            _ => true,
                        }
                })
                .cloned()
                .collect::<Vec<_>>()
        })
    };
    let none = Memo::new(move |_| shown_lines().is_empty());
    let stream_box = |id: &'static str, label: &'static str, on: RwSignal<bool>| {
        ui! {
            <label><input type="checkbox" id=id checked=true
                on:input:capture=move |e| on.set(event_target_checked(&e)) />" "{label}</label>
        }
    };
    ui! {
        {chooser}
        {header}
        <div class="bar">
            <label class="find">{icon(FIND)}
                <span class="visually-hidden">"Find in the lines loaded "</span>
                <input type="text" id="search" placeholder="Text to find" aria-label="Find in the loaded lines"
                    on:input:capture=move |e| needle.set(event_target_value(&e)) />
            </label>
            <div class="seg" role="group" aria-label="Streams to show">
                {stream_box("stream-stdout", "Standard output", out)}" "
                {stream_box("stream-stderr", "Standard error", err)}
            </div>
            <button type="button" on:click:capture=move |_| {
                controller.try_with_value(web_sys::AbortController::abort);
            }>"Stop following"</button>
        </div>
        <p aria-live="polite">{move || match note.get() {
            Ok(text) => text.into_any(),
            Err(f) => ui! { {failure_parts(&f)}" "<a href=all.clone()>"All instances"</a> }.into_any(),
        }}</p>
        <div hidden=move || !none.get()>
            {empty_state("Nothing to show.", Some("Lines appear here when an instance writes them.".into_any()))}
        </div>
        <pre class="log tall" role="region" tabindex="0" aria-label=label>
            {move || {
                let needle = needle.get();
                ui! { <For each=shown_lines key=|l| l.number children=move |l| line(l, &needle) /> }
            }}
        </pre>
    }
    .into_any()
}

async fn follow(
    name: String,
    instance: Option<String>,
    log: Log,
    note: RwSignal<Result<String, Failure>>,
    controller: StoredValue<web_sys::AbortController, LocalStorage>,
) {
    let Some(signal) = controller.try_with_value(web_sys::AbortController::signal) else {
        return;
    };
    let mut path = format!(
        "/api/v1/spaces/{}/logs?follow=true&limit=200",
        encode(&name)
    );
    let mut said = "Following.".to_owned();
    if let Some(id) = &instance {
        path += &format!("&instance={}", encode(id));
        said = format!("Following the log of instance {}.", short_id(id));
    }
    note.try_set(Ok(format!("{said} The newest {MAX_LINES} lines are kept.")));
    let all = instance.is_none();
    let ended = transport::follow(&path, &signal, |frame| {
        let Ok(Some(data)) = LogLine::from_frame(&frame) else {
            return;
        };
        let mut text = String::new();
        if all {
            text = short_id(&data.instance.to_string()) + " ";
        }
        text += &format!(
            "{} {} {}",
            when(&data.at.to_string()),
            words(&word(&data.stream)),
            shown(&data.text, LINE_CUT)
        );
        log.push(data.stream, text);
    })
    .await;
    let last = match (ended, instance) {
        _ if signal.aborted() => Ok("Stopped following."),
        (Err(f), _) => Err(f),
        (Ok(()), None) => Ok("The stream ended."),
        (Ok(()), Some(id)) => {
            let now = instances_of(&name).await;
            let gone = now.is_some_and(|now| {
                !now.iter()
                    .any(|i| i.id.to_string() == id && !i.state.is_terminal())
            });
            Ok(if gone {
                "This instance has ended."
            } else {
                "The stream ended."
            })
        }
    };
    note.try_set(last.map(str::to_owned));
}
