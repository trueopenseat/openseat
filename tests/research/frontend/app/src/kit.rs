//! The small pieces that several screens are made of, as `dashboard/src/dom.ts`
//! and the first part of `screens.ts` have them.

// A build that leaves screens out to weigh them leaves some pieces unused.
#![cfg_attr(
    not(all(feature = "list", feature = "sample-log", feature = "sample-form")),
    allow(dead_code)
)]

use crate::{
    text::{cut, shown, visible, words},
    transport::Failure,
    ui::ui,
    wire,
};
use leptos::prelude::*;

const TROUBLESHOOTING: &str =
    "https://trueopenseat.github.io/openseat/dev/reference/troubleshooting/#";

/// Foreign text with its direction contained.
pub fn bdi(text: &str) -> AnyView {
    ui! { <bdi>{shown(text, 200)}</bdi> }.into_any()
}

/// A command of the command line.
pub fn command(text: &'static str) -> AnyView {
    ui! { <code>{text}</code> }.into_any()
}

/// What a list says when it has nothing, and what to do about it.
pub fn empty_state(why: &'static str, todo: Option<AnyView>) -> AnyView {
    ui! { <div class="empty"><p>{why}</p>{todo.map(|todo| ui! { <p>{todo}</p> })}</div> }.into_any()
}

pub fn state_mark(state: &str) -> AnyView {
    let said = if state == "migrating" {
        "migrating the database".to_owned()
    } else {
        words(state)
    };
    ui! { <span class="state" data-state=state.to_owned()>{said}</span> }.into_any()
}

pub fn loading() -> AnyView {
    ui! { <p aria-busy="true">"Loading."</p> }.into_any()
}

/// A table that scrolls by itself.
pub fn table(head: &[&'static str], rows: Vec<Vec<AnyView>>) -> AnyView {
    let head = head
        .iter()
        .map(|name| ui! { <th scope="col">{*name}</th> })
        .collect_view();
    let rows = rows
        .into_iter()
        .map(|cells| {
            let cells = cells
                .into_iter()
                .map(|cell| ui! { <td>{cell}</td> })
                .collect_view();
            ui! { <tr>{cells}</tr> }
        })
        .collect_view();
    ui! {
        <div class="scroll" role="region" aria-label="Table" tabindex="0">
            <table><thead><tr>{head}</tr></thead><tbody>{rows}</tbody></table>
        </div>
    }
    .into_any()
}

/// An address of elsewhere that the page may link to: `https` with no
/// credentials, and `http` on one machine when the page is there too.
pub fn checked_href(href: &str) -> Option<String> {
    let url = web_sys::Url::new(href).ok()?;
    let local =
        |host: &str| host == "localhost" || host.ends_with(".test") || host.ends_with(".localhost");
    let here = window().location().hostname().unwrap_or_default();
    let fine = match url.protocol().as_str() {
        "https:" => true,
        "http:" => local(&here) && local(&url.hostname()),
        _ => false,
    };
    (fine && url.username().is_empty() && url.password().is_empty()).then(|| url.href())
}

fn hint_for(status: u16, code: &str) -> Option<&'static str> {
    match code {
        "auth.fresh_signin_required" => Some(
            "This needs a sign-in within the last 15 minutes. Sign in again, and you come back to this screen.",
        ),
        "auth.review_required" => {
            Some("This change needs a review, which this screen does not make.")
        }
        "review.object_changed" => Some(
            "Someone changed it meanwhile. Open the screen again and make the change once more.",
        ),
        _ => (status == 401).then_some("Sign in again to go on."),
    }
}

/// A refusal in words: the Hub's message, its code with a link to what the
/// documentation says, and what to do about it (FE-18).
pub fn failure_parts(f: &Failure) -> AnyView {
    const SHORT: usize = 400;
    let first = f.message.lines().next().unwrap_or_default();
    let line = shown(first, SHORT);
    let whole = (f.message.trim_end() != first || cut(first, SHORT) != first).then(|| {
        let text = cut(&f.message, 20_000).lines().map(visible).collect::<Vec<_>>().join("\n");
        ui! {
            <details class="message">
                <summary>"The whole message"</summary>
                <pre class="log" role="region" tabindex="0" aria-label="The whole message">{text}</pre>
            </details>
        }
    });
    let code = (!f.code.is_empty()).then(|| {
        let code = f.code.clone();
        if wire::known_code(&code) {
            let to = format!("{TROUBLESHOOTING}{}", code.replace('.', ""));
            ui! { " ("<a href=to rel="noreferrer noopener">{code}</a>")" }.into_any()
        } else {
            format!(" ({})", shown(&code, 60)).into_any()
        }
    });
    let hint = hint_for(f.status, &f.code).map(|hint| format!(" {hint}"));
    ui! { {line}{code}{hint}{whole} }.into_any()
}

/// A screen, or a part of one, that could not be drawn.
pub fn failed(f: &Failure) -> AnyView {
    ui! { <div class="problem">{failure_parts(f)}</div> }.into_any()
}

/// One choice: its value, its title, and a line of help.
pub type Choice = (String, String, &'static str);

/// The one control of a state that lasts (FE-43): every state, with the one the
/// Hub has chosen and marked, and a button that works only when another is
/// chosen.
pub fn state_control(
    legend: String,
    group: &str,
    states: Vec<Choice>,
    now: String,
    save: impl Fn(String) + Send + 'static,
) -> AnyView {
    let wanted = RwSignal::new(now.clone());
    let rows = states
        .into_iter()
        .map(|(value, title, help)| {
            let id = format!("{group}-{value}");
            let current = value == now;
            let mark = current.then(|| ui! { " "<span class="now">"current"</span> });
            let help = (!help.is_empty()).then(|| ui! { <span class="help">{help}</span> });
            ui! {
                <label class="choice">
                    <input type="radio" name=group.to_owned() id=id checked=current
                        on:input:capture=move |_| wanted.set(value.clone()) />
                    <span><span class="nm">{title}{mark}</span>{help}</span>
                </label>
            }
        })
        .collect_view();
    let label = format!("Save: {legend}");
    ui! {
        <div class="states small">
            <fieldset><legend>{legend}</legend>{rows}</fieldset>
            <button type="button" aria-label=label disabled=move || wanted.with(|w| *w == now)
                on:click:capture=move |_| save(wanted.get_untracked())>"Save"</button>
        </div>
    }
    .into_any()
}

/// A tile for a space: the initials of its name on one of eight colours.
pub fn tile(title: &str, name: &str) -> AnyView {
    let sum = name
        .chars()
        .fold(0, |sum, c| (sum * 31 + u32::from(c)) % 997);
    let mut label = initials(title);
    if label.is_empty() {
        label.push('?');
    }
    ui! { <span class=format!("tile t{}", sum % 8) aria-hidden="true">{label}</span> }.into_any()
}

pub fn initials(text: &str) -> String {
    text.split(|c: char| !c.is_alphanumeric())
        .filter_map(|word| word.chars().next())
        .take(2)
        .flat_map(char::to_uppercase)
        .collect()
}

/// A drawing of the set (FE-4).
#[derive(Clone, Copy)]
pub enum Shape {
    Path(&'static str),
    /// Its middle and its radius.
    Circle(&'static str, &'static str, &'static str),
    /// Its corner, its sides and the radius of its corners.
    Rect(
        &'static str,
        &'static str,
        &'static str,
        &'static str,
        &'static str,
    ),
}
use Shape::{Circle, Path, Rect};

pub type Icon = &'static [Shape];
pub const GRID: Icon = &[
    Rect("3", "3", "7", "7", "1.5"),
    Rect("14", "3", "7", "7", "1.5"),
    Rect("3", "14", "7", "7", "1.5"),
    Rect("14", "14", "7", "7", "1.5"),
];
pub const GALAXY: Icon = &[
    Circle("12", "12", "5"),
    Path("M16.5 9.5c3.5-1.2 5.7-1.3 6-.3.5 1.4-3.7 4-9.5 5.9S2 17.4 1.500 16c-.3-1 1.8-2.6 5-4.2"),
];
pub const USER: Icon = &[
    Circle("12", "8", "4"),
    Path("M4 21c.8-4 3.8-6 8-6s7.2 2 8 6"),
];
pub const GROUP: Icon = &[
    Circle("8", "9", "3"),
    Circle("17", "10", "2.5"),
    Path("M2.5 19c.5-3 2.7-4.5 5.5-4.5s5 1.5 5.5 4.5M15 15c2.8-.5 5.5.5 6.5 4"),
];
pub const KEY: Icon = &[Circle("8", "15", "4"), Path("m11 12 9-9M16 7l3 3")];
pub const PLUG: Icon = &[Path("M9 3v5M15 3v5M6 8h12v3a6 6 0 0 1-12 0zM12 17v4")];
pub const SERVER: Icon = &[
    Rect("3", "4", "18", "7", "2"),
    Rect("3", "13", "18", "7", "2"),
    Path("M7 7.5h.01M7 16.5h.01"),
];
pub const LAYERS: Icon = &[Path("m12 3 9 5-9 5-9-5zM3 13l9 5 9-5")];
pub const GEAR: Icon = &[
    Path("M4 7h10M18 7h2M4 17h2M10 17h10"),
    Circle("16", "7", "2"),
    Circle("8", "17", "2"),
];
pub const FILE: Icon = &[Path("M6 3h8l4 4v14H6zM14 3v4h4M9 13h6M9 17h6")];
pub const LIST: Icon = &[Path(
    "M8 6h13M8 12h13M8 18h13M3.5 6h.01M3.5 12h.01M3.5 18h.01",
)];
pub const PULSE: Icon = &[Path("M3 12h4l3-7 4 14 3-7h4")];
pub const LINK: Icon = &[Path(
    "M10 14a4 4 0 0 0 6 0l3-3a4 4 0 0 0-6-6l-1 1M14 10a4 4 0 0 0-6 0l-3 3a4 4 0 0 0 6 6l1-1",
)];
pub const OUT: Icon = &[Path(
    "M14 4h6v6M20 4l-9 9M18 14v5a1 1 0 0 1-1 1H5a1 1 0 0 1-1-1V7a1 1 0 0 1 1-1h5",
)];
pub const FIND: Icon = &[Circle("11", "11", "7"), Path("m20 20-4-4")];
pub const UP: Icon = &[Path("M12 16V4M7 9l5-5 5 5M4 20h16")];

/// An icon is for the eye only: it stands beside a word.
pub fn icon(shapes: Icon) -> AnyView {
    let shapes = shapes
        .iter()
        .map(|shape| match *shape {
            Path(d) => ui! { <path d=d></path> }.into_any(),
            Circle(x, y, r) => ui! { <circle cx=x cy=y r=r></circle> }.into_any(),
            Rect(x, y, w, h, r) => ui! { <rect x=x y=y width=w height=h rx=r></rect> }.into_any(),
        })
        .collect_view();
    ui! { <svg viewBox="0 0 24 24" aria-hidden="true">{shapes}</svg> }.into_any()
}
