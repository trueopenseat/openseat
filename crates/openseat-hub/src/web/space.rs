//! The space's page (stage 3b, C21): `/auth/spaces/<id>` and every path
//! below it. Read-only. It needs a sign-in session, like the account page.
//! The owner and collaborators see the space's state and its newest
//! deployments with the last lines of the newest log; a viewer sees the
//! name, title and address; anyone else the Hub's not-found page.

use super::account::signed_in;
use super::{Note, SIGNIN_PATH, escape, page_with_targets, redirect};
use crate::api::Ctx;
use crate::state::App;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::Response;
use openseat_auth::access::{self as rules, SpaceAccess};
use openseat_store::model;
use openseat_store::repo::{AccessRepo, DeploymentRepo, SpaceRepo};
use openseat_types::api::deployments::DeploymentLogEvent;
use openseat_types::api::encode_segment;
use openseat_types::id::SpaceId;
use openseat_types::permissions::Perm;
use std::sync::Arc;

pub const PAGE_ROUTE: &str = "/auth/spaces/{id}";
pub const BELOW_ROUTE: &str = "/auth/spaces/{id}/{*rest}";

/// How many deployments the page lists, and how many lines of the newest
/// one's log it shows.
const DEPLOYMENTS_SHOWN: u32 = 3;
const LOG_LINES_SHOWN: usize = 200;

/// The address of a space's page.
pub fn page_path(id: SpaceId) -> String {
    format!("/auth/spaces/{id}")
}

pub async fn show(
    State(app): State<Arc<App>>,
    ctx: Ctx,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    render(&app, &ctx, &headers, &id).await
}

pub async fn show_below(
    State(app): State<Arc<App>>,
    ctx: Ctx,
    headers: HeaderMap,
    Path((id, _rest)): Path<(String, String)>,
) -> Response {
    render(&app, &ctx, &headers, &id).await
}

/// Every other method: the page is read-only.
pub async fn not_allowed() -> Response {
    let mut response = Response::new(axum::body::Body::from("This page is read-only.\n"));
    *response.status_mut() = StatusCode::METHOD_NOT_ALLOWED;
    response
        .headers_mut()
        .insert(header::ALLOW, header::HeaderValue::from_static("GET, HEAD"));
    response
}

fn plain(
    app: &App,
    ctx: &Ctx,
    status: StatusCode,
    title: &str,
    note: Note<'_>,
    body: &str,
) -> Response {
    page_with_targets(app, ctx, status, title, note, body, &[])
}

/// The same page for a space that does not exist and for one the person
/// may not open.
fn not_found(app: &App, ctx: &Ctx) -> Response {
    plain(
        app,
        ctx,
        StatusCode::NOT_FOUND,
        "Not found",
        Note::Error("There is no such page."),
        "",
    )
}

async fn render(app: &App, ctx: &Ctx, headers: &HeaderMap, id: &str) -> Response {
    let Some(p) = signed_in(app, ctx, headers).await else {
        // Sent back to the page itself, never to a path below it.
        let back = match id.parse::<SpaceId>() {
            Ok(id) => page_path(id),
            Err(_) => "/".to_owned(),
        };
        return redirect(
            StatusCode::SEE_OTHER,
            &format!("{SIGNIN_PATH}?return={}", encode_segment(&back)),
        );
    };
    let Ok(id) = id.parse::<SpaceId>() else {
        return not_found(app, ctx);
    };
    let Ok(Some(space)) = app.store.space(id).await else {
        return not_found(app, ctx);
    };
    let Ok(stored) = app.store.list_access_rules(space.id).await else {
        return not_found(app, ctx);
    };
    let subject = p.subject();
    let access = SpaceAccess::of(&space, &stored);
    let held = rules::space_permissions(&subject, &access);
    if !held.contains(Perm::SpaceOpen) {
        return not_found(app, ctx);
    }
    let collaborator = held.contains(Perm::SpaceDeploy);
    let address = app.deployer.primary_url(&space).await.unwrap_or_default();
    let mut body = String::from("<dl>");
    body.push_str(&format!(
        "<dt>Name</dt><dd>{}</dd>",
        escape(space.name.as_str())
    ));
    if let Some(title) = space.title.as_deref().filter(|t| !t.is_empty()) {
        body.push_str(&format!("<dt>Title</dt><dd>{}</dd>", escape(title)));
    }
    body.push_str(&format!(
        "<dt>Address</dt><dd><a href=\"{0}\">{0}</a></dd>",
        escape(&address)
    ));
    if collaborator {
        body.push_str(&details(app, &space).await);
    } else {
        body.push_str("</dl>");
    }
    plain(
        app,
        ctx,
        StatusCode::OK,
        space.name.as_str(),
        Note::None,
        &body,
    )
}

/// What the owner and collaborators see besides the name and address.
async fn details(app: &App, space: &model::Space) -> String {
    let mut out = String::new();
    let content_type = if space.has_type() {
        space.content_type.as_str()
    } else {
        "none yet"
    };
    out.push_str(&format!("<dt>Type</dt><dd>{}</dd>", escape(content_type)));
    let (state, _) = crate::api::spaces::state_of(app, space).await;
    let state = serde_json::to_value(state)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_default();
    out.push_str(&format!("<dt>State</dt><dd>{}</dd>", escape(&state)));
    let active = match space.active_version_id {
        Some(id) => match app.store.version(id).await {
            Ok(Some(v)) if v.not_understood.is_some() => {
                format!("{} (not understood by this release)", v.number)
            }
            Ok(Some(v)) => v.number.to_string(),
            _ => "none".to_owned(),
        },
        None => "none".to_owned(),
    };
    out.push_str(&format!(
        "<dt>Active version</dt><dd>{}</dd></dl>",
        escape(&active)
    ));
    // Where the instances of the space run among the nodes of a cluster
    // (stage 5, piece 5.2c2).
    let nodes = crate::api::spaces::space_nodes(app, space.id, space.active_version_id).await;
    if !nodes.is_empty() {
        out.push_str("<section><h2>On the nodes</h2><ul>");
        for node in &nodes {
            let versions = if node.versions.is_empty() {
                "no instance".to_owned()
            } else {
                node.versions
                    .iter()
                    .map(|v| format!("{} of version {}", v.instances, v.version_id))
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            let mut line = format!("{}: {}", escape(&node.node), escape(&versions));
            if !node.unavailable.is_empty() {
                line.push_str("; cannot start the active version here");
            }
            if !node.can_start {
                line.push_str("; at its limit of instances");
            }
            out.push_str(&format!("<li>{line}</li>"));
        }
        out.push_str("</ul></section>");
    }
    let deployments = app
        .store
        .list_deployments(space.id, None, DEPLOYMENTS_SHOWN)
        .await
        .unwrap_or_default();
    out.push_str("<section><h2>Deployments</h2>");
    if deployments.is_empty() {
        out.push_str("<p>None yet.</p>");
    } else {
        out.push_str("<ul>");
        for d in &deployments {
            out.push_str(&format!(
                "<li>{} &middot; {}</li>",
                escape(&d.id.to_string()),
                escape(d.state.as_str())
            ));
        }
        out.push_str("</ul>");
    }
    if let Some(newest) = deployments.first() {
        let lines: Vec<String> = app
            .deployer
            .logs()
            // Phases and the result are a few records more than the lines
            // shown; only the end of the file is read.
            .tail_of(newest.id, LOG_LINES_SHOWN + 64)
            .await
            .unwrap_or_default()
            .into_iter()
            .filter_map(|record| match record.event {
                DeploymentLogEvent::Line(line) => Some(line.text),
                DeploymentLogEvent::Result(result) => {
                    result.error.map(|e| format!("{}: {}", e.code, e.message))
                }
                DeploymentLogEvent::Phase(_) => None,
            })
            .collect();
        let start = lines.len().saturating_sub(LOG_LINES_SHOWN);
        out.push_str(&format!(
            "<h3>Log of the newest deployment</h3><pre>{}</pre>",
            escape(&lines[start..].join("\n"))
        ));
    }
    out.push_str("</section>");
    let name = escape(space.name.as_str());
    out.push_str(&format!(
        "<section><h2>From the command line</h2>\
         <pre>openseat logs -s {name}\nopenseat events -s {name}\nopenseat access show -s {name}</pre>\
         </section>"
    ));
    out
}
