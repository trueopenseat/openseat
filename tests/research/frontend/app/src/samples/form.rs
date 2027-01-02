//! `dashboard/src/settings.ts`: a space's settings and its secrets. Both are
//! changes that need a review, which the page prepares and the Hub's own page
//! asks about.

use crate::{
    kit::{bdi, command, empty_state, failed, failure_parts, loading, state_control, table},
    route::encode,
    session,
    text::{shown, when},
    transport::{self, Failure},
    ui::{set_value, ui},
};
use leptos::{html::Input, prelude::*, task::spawn_local};
use openseat_types::{
    api::{
        reviews::{PrepareReview, Review, ReviewChange},
        secrets::SecretList,
        spaces::Space,
    },
    settings::SpaceSettings,
};
use serde_json::{Map, Value};
use std::collections::BTreeMap;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Count,
    Text,
    Number,
    Flag,
    Pick,
}

struct Key {
    key: &'static str,
    kind: Kind,
    /// What to type; for a flag and a pick, its states.
    hint: &'static str,
    strong: bool,
}

const fn key(key: &'static str, kind: Kind, hint: &'static str, strong: bool) -> Key {
    Key {
        key,
        kind,
        hint,
        strong,
    }
}

const KEYS: [Key; 29] = [
    key("capacity.min_instances", Kind::Count, "a number", false),
    key("capacity.max_instances", Kind::Count, "a number", false),
    key(
        "capacity.slots_per_instance",
        Kind::Count,
        "a number",
        false,
    ),
    key("capacity.spare_slots", Kind::Count, "a number", false),
    key(
        "capacity.startup_timeout",
        Kind::Text,
        "a time, such as 60s",
        false,
    ),
    key(
        "capacity.idle_timeout",
        Kind::Text,
        "a time, such as 15m",
        false,
    ),
    key(
        "capacity.drain_timeout",
        Kind::Text,
        "a time, such as 30s",
        false,
    ),
    key("capacity.wait_limit", Kind::Count, "a number", false),
    key(
        "capacity.wait_timeout",
        Kind::Text,
        "a time, such as 10s",
        false,
    ),
    key(
        "capacity.request_timeout",
        Kind::Text,
        "a time, such as 5m",
        false,
    ),
    key("capacity.health_failures", Kind::Count, "a number", false),
    key(
        "capacity.stop_grace",
        Kind::Text,
        "a time, such as 10s",
        false,
    ),
    key(
        "capacity.max_lifetime",
        Kind::Text,
        "a time, such as 24h",
        false,
    ),
    key(
        "session.session_idle_timeout",
        Kind::Text,
        "a time, such as 30m",
        false,
    ),
    key(
        "session.session_confirm_timeout",
        Kind::Text,
        "a time, such as 30s",
        false,
    ),
    key(
        "session.max_sessions_per_user",
        Kind::Count,
        "a number",
        false,
    ),
    key("resources.cpu", Kind::Number, "cores, such as 0.5", false),
    key(
        "resources.memory",
        Kind::Text,
        "a size, such as 512MiB",
        false,
    ),
    key("resources.pids", Kind::Count, "a number", false),
    key("retention.versions_kept", Kind::Count, "a number", false),
    key("retention.runs_kept", Kind::Count, "a number", false),
    key("retention.outputs_kept", Kind::Count, "a number", false),
    key("job.run_timeout", Kind::Text, "a time, such as 1h", false),
    key("job.concurrency", Kind::Pick, "skip queue allow", false),
    key("job.retries", Kind::Count, "a number", false),
    key("resources.network", Kind::Pick, "allow deny", true),
    key("session.identity", Kind::Pick, "header start", true),
    key("session.pass_authorization", Kind::Flag, "On Off", true),
    key("compat.connect_identity", Kind::Flag, "On Off", true),
];
const ENV_PREFIX: &str = "launch.env.";

/// What the space has set, one entry for each key.
fn flatten(prefix: &str, value: Value, out: &mut BTreeMap<String, Value>) {
    match value {
        Value::Object(inner) => {
            for (name, value) in inner {
                if prefix.is_empty() {
                    if name != "variants" {
                        flatten(&name, value, out);
                    }
                } else {
                    flatten(&format!("{prefix}.{name}"), value, out);
                }
            }
        }
        value => {
            out.insert(prefix.to_owned(), value);
        }
    }
}

/// One key's value in the nested form the Hub's update takes.
fn nested(key: &str, value: Value) -> Result<SpaceSettings, &'static str> {
    // A variable's name may hold no dot, so the path is the key's.
    let nested = key.rsplit('.').fold(value, |inner, part| {
        Value::Object(Map::from_iter([(part.to_owned(), inner)]))
    });
    serde_json::from_value(nested).map_err(|_| "The setting does not take this value.")
}

fn typed_value(kind: Kind, typed: &str) -> Result<Value, &'static str> {
    let text = typed.trim();
    if text.is_empty() {
        return Err("Give a value.");
    }
    match kind {
        Kind::Count => match text.parse::<u32>() {
            Ok(n) if text.len() <= 9 => Ok(Value::from(n)),
            _ => Err("Give a whole number."),
        },
        Kind::Number => match text.parse::<f64>() {
            Ok(n) if n.is_finite() && n > 0.0 => Ok(Value::from(n)),
            _ => Err("Give a number above zero."),
        },
        _ => Ok(Value::from(text)),
    }
}

fn value_text(value: &Value) -> String {
    match value {
        Value::String(text) => shown(text, 200),
        value => shown(&value.to_string(), 200),
    }
}

/// A name that the environment of a process takes.
fn is_variable(name: &str) -> bool {
    name.len() <= 128
        && name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

#[derive(Clone)]
enum Said {
    Nothing,
    Text(String),
    Refused(Failure),
}

/// What the two screens share: the space, and the line that says what became of
/// a change.
#[derive(Clone, Copy)]
struct Form {
    name: StoredValue<String>,
    said: RwSignal<Said>,
}

impl Form {
    fn new(name: String) -> Self {
        Form {
            name: StoredValue::new(name),
            said: RwSignal::new(Said::Nothing),
        }
    }

    fn path(self, rest: &str) -> String {
        self.name
            .with_value(|name| format!("/api/v1/spaces/{}{rest}", encode(name)))
    }

    fn say(self, text: &str) {
        self.said.try_set(Said::Text(text.to_owned()));
    }

    /// Prepares a review of one change, and sends the browser to its page.
    fn review(self, change: ReviewChange) {
        let Ok(space) = self.name.with_value(|name| name.parse()) else {
            return;
        };
        let body = PrepareReview {
            space: Some(space),
            changes: vec![change],
            return_to: "/".to_owned(),
        };
        spawn_local(async move {
            match transport::post::<_, Review>("/api/v1/reviews", &body).await {
                Ok(review) if session::go_to_review(&review.id) => {}
                Ok(_) => {
                    self.say("The Hub's answer was not a review the dashboard can send you to.")
                }
                Err(f) => {
                    self.said.try_set(Said::Refused(f));
                }
            }
        });
    }

    fn set(self, key: &str, value: Value) {
        match nested(key, value) {
            Ok(settings) => self.review(ReviewChange::Settings {
                settings: Some(settings),
                unset: vec![],
            }),
            Err(why) => self.say(why),
        }
    }

    fn unset(self, key: String) {
        self.review(ReviewChange::Settings {
            settings: None,
            unset: vec![key],
        });
    }

    fn message(self) -> AnyView {
        ui! {
            <p aria-live="polite">{move || match self.said.get() {
                Said::Nothing => ().into_any(),
                Said::Text(text) => text.into_any(),
                Said::Refused(f) => failure_parts(&f),
            }}</p>
        }
        .into_any()
    }
}

fn button(text: &'static str, label: String, act: impl Fn() + Send + 'static) -> AnyView {
    ui! { <button type="button" aria-label=label on:click:capture=move |_| act()>{text}</button> }
        .into_any()
}

fn not_let(what: &str) -> AnyView {
    ui! { <p>{format!("Your role in this space does not let you {what}.")}</p> }.into_any()
}

/// Loads `path` and draws it, or what the Hub said.
fn loaded<T: serde::de::DeserializeOwned + Clone + Send + Sync + 'static>(
    path: String,
    draw: impl Fn(T) -> AnyView + Send + 'static,
) -> AnyView {
    let answer = RwSignal::new(None::<Result<T, Failure>>);
    spawn_local(async move {
        let got = transport::get::<T>(&path).await;
        answer.try_set(Some(got));
    });
    ui! {
        <div>{move || match answer.get() {
            None => loading(),
            Some(Ok(answer)) => draw(answer),
            Some(Err(f)) => failed(&f),
        }}</div>
    }
    .into_any()
}

pub fn settings(name: String) -> AnyView {
    let form = Form::new(name);
    ui! {
        <h2>"Settings"</h2>
        {loaded::<Space>(form.path(""), move |space| settings_body(form, &space))}
        {form.message()}
    }
    .into_any()
}

fn settings_body(form: Form, space: &Space) -> AnyView {
    let mut set = BTreeMap::new();
    flatten(
        "",
        serde_json::to_value(&space.settings).unwrap_or_default(),
        &mut set,
    );
    let change = space
        .my_permissions
        .iter()
        .any(|p| p == "space.settings.edit");
    let rows = KEYS
        .iter()
        .map(|k| setting_row(form, k, set.get(k.key), change))
        .collect();
    let env = set
        .iter()
        .filter_map(|(k, v)| {
            let label = shown(k.strip_prefix(ENV_PREFIX)?, 100);
            let key = k.clone();
            let remove = if change {
                let act = button(
                    "Remove",
                    format!("Remove the variable {label}"),
                    move || form.unset(key.clone()),
                );
                ui! { <div class="actions">{act}</div> }.into_any()
            } else {
                ().into_any()
            };
            Some(vec![
                ui! { <code>{label}</code> }.into_any(),
                ui! { <code>{value_text(v)}</code> }.into_any(),
                remove,
            ])
        })
        .collect::<Vec<_>>();
    let env = if env.is_empty() {
        let todo =
            change.then(|| ui! { "Set one with "{command("openseat settings set")}"." }.into_any());
        empty_state("No variable is set for the launch command.", todo)
    } else {
        table(&["Variable", "Value", "Action"], env)
    };
    let others = set
        .iter()
        .filter(|(k, _)| !k.starts_with(ENV_PREFIX) && !KEYS.iter().any(|known| known.key == *k))
        .map(|(k, v)| format!("{} = {}", shown(k, 60), value_text(v)))
        .collect::<Vec<_>>()
        .join(", ");
    let others = (!others.is_empty())
        .then(|| ui! { <p>"Also set, and changed with the command line: "{others}"."</p> });
    ui! {
        <p>"What the space has set; a key that is not listed has its default. A change is agreed to on a page of the Hub; a setting marked with a star needs your password and the name of the space typed there."</p>
        {table(&["Setting", "Value now", "New value", "Action"], rows)}
        <h3>"Environment of the launch command"</h3>
        {env}
        {change.then(|| env_form(form))}
        {others}
        <p>"The launch command, the schedule of a job and the settings of its variants are changed with "
            <code>"openseat settings"</code>", "<code>"openseat deploy"</code>" and the project file. "
            {space.self_access.then_some("The space may read its own state over its Hub socket.")}</p>
        {(!change).then(|| not_let("change the settings"))}
    }
    .into_any()
}

fn setting_row(form: Form, k: &'static Key, now: Option<&Value>, change: bool) -> Vec<AnyView> {
    let star = if k.strong { " *" } else { "" };
    let name = ui! { <code>{k.key}{star}</code> }.into_any();
    let state = match now {
        None => String::new(),
        Some(Value::Bool(on)) => (if *on { "On" } else { "Off" }).to_owned(),
        Some(value) => value_text(value),
    };
    let current = match now {
        None => "Default".into_any(),
        Some(_) => ui! { <code>{state.clone()}</code> }.into_any(),
    };
    if !change {
        return vec![name, current, ().into_any(), ().into_any()];
    }
    let mut buttons = Vec::new();
    let input = if matches!(k.kind, Kind::Flag | Kind::Pick) {
        // What the default comes to is not in the Hub's answer.
        let mut states = Vec::new();
        if now.is_none() {
            states.push((String::new(), "Default".to_owned(), ""));
        }
        states.extend(k.hint.split(' ').map(|v| (v.to_owned(), v.to_owned(), "")));
        state_control(
            format!("Value of {}", k.key),
            &format!("set-{}", k.key),
            states,
            state,
            move |v| {
                let value = if k.kind == Kind::Flag {
                    Value::from(v == "On")
                } else {
                    Value::from(v)
                };
                form.set(k.key, value);
            },
        )
    } else {
        let typed = RwSignal::new(String::new());
        buttons.push(button(
            "Review the change",
            format!("Review the change to {}", k.key),
            move || match typed.with_untracked(|t| typed_value(k.kind, t)) {
                Ok(value) => form.set(k.key, value),
                Err(why) => form.say(&format!("{}: {why}", k.key)),
            },
        ));
        ui! {
            <input type="text" placeholder=k.hint aria-label=format!("New value of {}", k.key)
                on:input:capture=move |e| typed.set(event_target_value(&e)) />
        }
        .into_any()
    };
    if now.is_some() {
        buttons.push(button(
            "Return to default",
            format!("Return to default: {}", k.key),
            move || {
                form.unset(k.key.to_owned());
            },
        ));
    }
    vec![
        name,
        current,
        input,
        ui! { <div class="actions">{buttons}</div> }.into_any(),
    ]
}

/// A variable of the launch command's environment: its name and value.
fn env_form(form: Form) -> AnyView {
    let (variable, value) = (RwSignal::new(String::new()), RwSignal::new(String::new()));
    let review = move |_| {
        let name = variable.get_untracked().trim().to_owned();
        if is_variable(&name) {
            form.set(
                &format!("{ENV_PREFIX}{name}"),
                Value::from(value.get_untracked()),
            );
        } else {
            form.say("Give a name of letters, digits and underscores.");
        }
    };
    ui! {
        <details>
            <summary>"Set a variable"</summary>
            <p>"The process receives it as part of its environment. Do not put a secret here: a secret has its own part, and is never shown again. A change of the launch environment is agreed to with your password and the name of the space typed."</p>
            <div class="field"><label>"Name "
                <input type="text" id="env-name" placeholder="REPORT_DIR" aria-label="Variable name"
                    on:input:capture=move |e| variable.set(event_target_value(&e)) /></label></div>
            <div class="field"><label>"Value "
                <input type="text" id="env-value" aria-label="Variable value"
                    on:input:capture=move |e| value.set(event_target_value(&e)) /></label></div>
            <p><button type="button" on:click:capture=review>"Review the change"</button></p>
        </details>
    }
    .into_any()
}

pub fn secrets(name: String) -> AnyView {
    let form = Form::new(name);
    ui! {
        <h2>"Secrets"</h2>
        {loaded::<Space>(form.path(""), move |space| {
            let change = space.my_permissions.iter().any(|p| p == "space.secrets.edit");
            loaded::<SecretList>(form.path("/secrets"), move |list| secrets_body(form, &list, change))
        })}
        {form.message()}
    }
    .into_any()
}

fn secrets_body(form: Form, list: &SecretList, change: bool) -> AnyView {
    let rows = list
        .items
        .iter()
        .map(|s| {
            let (name, label) = (s.name.clone(), shown(&s.name, 100));
            let delete = if change {
                button("Delete", format!("Delete the secret {label}"), move || {
                    form.review(ReviewChange::SecretDelete {
                        name: name.clone(),
                        force: false,
                    });
                })
            } else {
                ().into_any()
            };
            vec![
                ui! { <code>{label}</code> }.into_any(),
                when(&s.updated_at.to_string()).into_any(),
                delete,
            ]
        })
        .collect::<Vec<_>>();
    let rows = if rows.is_empty() {
        let todo = change.then(|| {
            ui! { "Set one here, or with "{command("openseat secrets set")}"." }.into_any()
        });
        empty_state("The space has no secret.", todo)
    } else {
        table(&["Name", "Changed", "Action"], rows)
    };
    let provided = list
        .provided_by_hub
        .iter()
        .map(|given| ui! { <p class="provided">{bdi(given)}" is provided by the Hub"</p> })
        .collect_view();
    ui! {
        <p>"A secret reaches the space's instances as an environment variable. Its value is never shown, here or anywhere: the names are all the Hub gives back."</p>
        {rows}
        {provided}
        {if change { secret_form(form) } else { not_let("change the secrets") }}
    }
    .into_any()
}

/// The value is read from the field once, which is emptied at the same moment;
/// it is kept nowhere else.
fn secret_form(form: Form) -> AnyView {
    let name = RwSignal::new(String::new());
    let value = NodeRef::<Input>::new();
    let review = move |_| {
        let key = name.get_untracked().trim().to_owned();
        let Some(field) = value.get_untracked() else {
            return;
        };
        let typed = field.value();
        if !is_variable(&key) {
            form.say("Give a name of letters, digits and underscores.");
        } else if typed.is_empty() {
            form.say("Give the value of the secret.");
        } else {
            set_value(&field, "");
            form.review(ReviewChange::SecretSet {
                name: key,
                value: typed,
                force: false,
            });
        }
    };
    ui! {
        <details>
            <summary>"Set a secret"</summary>
            <p>"A secret that has this name is replaced. The change is agreed to on a page of the Hub, with your password and the name of the space typed; the value is sealed there and is never shown again."</p>
            <div class="field"><label>"Name "
                <input type="text" id="secret-name" autocomplete="off" data-1p-ignore="true" data-lpignore="true"
                    placeholder="DATABASE_URL" aria-label="Name of the secret"
                    on:input:capture=move |e| name.set(event_target_value(&e)) /></label></div>
            <div class="field"><label>"Value "
                <input type="password" id="secret-value" autocomplete="off" data-1p-ignore="true" data-lpignore="true"
                    aria-label="Value of the secret" node_ref=value /></label></div>
            <p><button type="button" on:click:capture=review>"Review the change"</button></p>
        </details>
    }
    .into_any()
}
