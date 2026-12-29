//! `/auth/review/<id>`: the page where a person reads a review and agrees
//! to it (design `dashboard.md`, §5, steps 3 to 6).
//!
//! The page states each change in the words the Hub wrote from what it
//! stored when the review was prepared, with no script.
//!
//! A review of the first strength (*Confirm*) is agreed to by one button.
//! A **strong** review (D3a4) asks for the proof of who the person is, for
//! this review alone, and for the deliberate act of typing the name of the
//! space (DB-26 (9)): the password again, or a sign-in again at a provider
//! that asks again (DB-24); an account that can do neither is told the
//! command that makes the change (W-9). The proof is checked **before** the
//! review is used, so a wrong password burns nothing. Pressing the button
//! uses the review (once, by the session that prepared it, in its five
//! minutes) and makes the changes as the person, by their session (DB-5:
//! nothing here makes the session or a token "recently signed in"). The
//! page is the Hub's own and answers a `POST` only to a request from the
//! Hub's own origin, as the other pages that change something do.

use super::account::signed_in;
use super::{Note, SIGNIN_PATH, add_cookie, escape, page_with_targets, redirect, status_of};
use crate::api::reviews::{self, failure, page_path, stored_of, visible, words};
use crate::api::{Ctx, HostTransport};
use crate::state::App;
use axum::extract::{Form, Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use openseat_auth::Principal;
use openseat_auth::proof::{FreshWay, ReviewProof};
use openseat_store::model::Review;
use openseat_store::repo::{ReviewRepo, SpaceRepo};
use openseat_types::api::encode_segment;
use openseat_types::api::galaxies::OwnerlessGalaxies;
use openseat_types::api::reviews::Strength;
use openseat_types::galaxies::GalaxyName;
use openseat_types::id::SessionId;
use openseat_types::{Error, ErrorCode};
use serde::Deserialize;
use std::sync::Arc;
use zeroize::Zeroize;

/// The route of the page, for the router.
pub const REVIEW_ROUTE: &str = "/auth/review/{id}";

/// The route that starts the sign-in again at the provider, for a strong
/// review.
pub const PROVE_ROUTE: &str = "/auth/review/{id}/prove";

/// Said where nobody knows whether a change was made.
const LOOK_FIRST: &str = "Look at what was made before you prepare it again.";

/// What the page of a strong review sends.
#[derive(Deserialize, Default)]
pub struct DecideForm {
    #[serde(default)]
    password: String,
    /// The name of the space, typed.
    #[serde(default)]
    confirm: String,
}

impl Drop for DecideForm {
    fn drop(&mut self) {
        self.password.zeroize();
    }
}

fn to_sign_in(id: &str) -> Response {
    redirect(
        StatusCode::SEE_OTHER,
        &format!("{SIGNIN_PATH}?return={}", encode_segment(&page_path(id))),
    )
}

/// Where the browser goes back to: the dashboard's address and the path the
/// review was prepared with (a simple path, checked then).
fn return_target(app: &App, row: &Review) -> Option<String> {
    crate::dashboard::origin(&app.config).map(|origin| format!("{origin}{}", row.return_to))
}

fn plain(app: &App, ctx: &Ctx, status: StatusCode, note: Note<'_>, body: &str) -> Response {
    // After the button the browser is sent to the dashboard: its address
    // is a target the page's forms may lead to.
    let targets: Vec<String> = crate::dashboard::origin(&app.config).into_iter().collect();
    page_with_targets(app, ctx, status, "Review a change", note, body, &targets)
}

/// A page that must not be kept by the browser or a cache.
fn no_store(mut response: Response) -> Response {
    response.headers_mut().insert(
        axum::http::header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-store"),
    );
    response
}

fn back_link(app: &App, row: &Review, text: &str) -> String {
    match return_target(app, row) {
        Some(target) => format!(
            "<p><a class=\"choice\" href=\"{}\">{}</a></p>",
            escape(&target),
            escape(text)
        ),
        None => String::new(),
    }
}

fn gone(app: &App, ctx: &Ctx) -> Response {
    plain(
        app,
        ctx,
        StatusCode::NOT_FOUND,
        Note::Error("This review is not here. It may be another person's, or it ran out."),
        "",
    )
}

/// The changes, in words, for the page. The space is named by its name,
/// its kind and its id, so that two spaces are not taken for one another
/// (DB-26 (8)).
async fn changes_html(app: &App, row: &Review) -> Result<String, Error> {
    let stored = stored_of(row)?;
    let lines = words(&stored);
    // A review of an account or a group names it, and no space.
    if let Some(object) = stored.first().and_then(reviews::Stored::object) {
        let mut out = format!(
            "<p>The dashboard asks the Hub to change the {} <strong>{}</strong>:</p><ul>",
            object_word(object.kind),
            escape(&visible(&object.name)),
        );
        for line in lines {
            out.push_str(&format!("<li>{}</li>", escape(&line)));
        }
        out.push_str("</ul>");
        return Ok(out);
    }
    // Who accepts an offer is told no more of the space than the offer says.
    let offered = stored.iter().any(reviews::Stored::accepts_an_offer);
    let kind = match app.store.space_by_name(&row.space_name).await? {
        Some(space) if space.id == row.space_id => format!("{:?}", space.kind).to_lowercase(),
        _ => "no longer existing".to_owned(),
    };
    let which = if offered {
        String::new()
    } else {
        let id = row.space_id.to_string();
        format!(" (kind: {}; id: {})", escape(&visible(&kind)), escape(&id))
    };
    let mut out = format!(
        "<p>The dashboard asks the Hub to change the space <strong>{}</strong>{which}:</p><ul>",
        escape(&visible(&row.space_name)),
    );
    for line in lines {
        out.push_str(&format!("<li>{}</li>", escape(&line)));
    }
    out.push_str("</ul>");
    Ok(out)
}

fn object_word(kind: openseat_types::api::reviews::ObjectKind) -> &'static str {
    match kind {
        openseat_types::api::reviews::ObjectKind::User => "account",
        openseat_types::api::reviews::ObjectKind::Group => "group",
        openseat_types::api::reviews::ObjectKind::Integration => "integration",
        openseat_types::api::reviews::ObjectKind::Backend => "backend",
        openseat_types::api::reviews::ObjectKind::Node => "node",
        openseat_types::api::reviews::ObjectKind::Role => "role",
        openseat_types::api::reviews::ObjectKind::Galaxy => "galaxy",
        openseat_types::api::reviews::ObjectKind::Volume => "volume",
    }
}

/// What the typed name is the name of: the space, or the account or group.
fn named_thing(row: &Review) -> &'static str {
    match stored_of(row)
        .ok()
        .and_then(|stored| stored.first().and_then(reviews::Stored::object))
    {
        Some(object) => object_word(object.kind),
        None => "space",
    }
}

fn shown_time(millis: i64) -> String {
    openseat_types::api::Timestamp::from_millis(millis).to_string()
}

pub async fn show(
    State(app): State<Arc<App>>,
    ctx: Ctx,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    // With the dashboard off no review is shown (DB-26 (7)).
    if crate::dashboard::origin(&app.config).is_none() {
        return gone(&app, &ctx);
    }
    let Some(p) = signed_in(&app, &ctx, &headers).await else {
        return to_sign_in(&id);
    };
    let Some(session) = p.session else {
        return to_sign_in(&id);
    };
    let row = match app.store.review(&id).await {
        Ok(Some(row)) if row.session_id == session => row,
        Ok(_) => return gone(&app, &ctx),
        Err(e) => {
            let e = Error::from(e);
            return plain(&app, &ctx, status_of(e.code), Note::Error(&e.message), "");
        }
    };
    let now = app.now();
    if row.used_at.is_some() {
        let counts = failure(&row)
            .and_then(|(_, made, total)| Some((made?, total?)))
            .map(|(made, total)| {
                let known = if reviews::is_unknown(&row) {
                    format!("At least {made}")
                } else {
                    made.to_string()
                };
                format!(" {known} of the {total} lines above were made before it stopped.")
            })
            .unwrap_or_default();
        // A review of an account or a group has no space and no secret. Its
        // changes are gone once it ended; the row still names no space.
        let administration = row.space_id == reviews::no_space();
        let unknown = reviews::is_unknown(&row);
        let note = match &row.outcome {
            Some(outcome) if let Some(Some(warned)) = reviews::made(outcome) => {
                format!("This review was agreed to and its changes were made in the Hub. {warned}")
            }
            Some(outcome) if reviews::made(outcome).is_some() && administration => {
                "This review was agreed to and its changes were made in the Hub. A one-time \
                 password, if it made one, was shown once and is not kept."
                    .to_owned()
            }
            Some(outcome) if let Some(ids) = reviews::begun(outcome) => {
                let ids: Vec<String> = ids.iter().map(ToString::to_string).collect();
                let which = match ids.as_slice() {
                    [] => String::new(),
                    [id] => format!(" (change {id})"),
                    ids => format!(" (changes {})", ids.join(", ")),
                };
                let shows = if administration {
                    "The pages of the spaces it reaches show how it ends."
                } else {
                    "The space's page shows how it ends."
                };
                format!(
                    "This review was agreed to. The Hub took its changes and is making \
                     them{which}: one that replaces the instances can still fail. {shows}"
                )
            }
            Some(outcome) if reviews::made(outcome).is_some() => {
                "This review was agreed to and its changes were made in the Hub. A secret's new \
                 value reaches an instance as the deployer replaces it."
                    .to_owned()
            }
            Some(_) if unknown => format!(
                "This review was agreed to, but the Hub or its database stopped while its changes \
                 were made.{counts} {LOOK_FIRST}"
            ),
            Some(_) => format!(
                "This review was agreed to, and a change was refused. Nothing more is done.{counts}"
            ),
            None => format!(
                "This review was agreed to and its changes are being made. If this stays, the \
                 Hub stopped before it ended. {LOOK_FIRST}"
            ),
        };
        let note = note.as_str();
        return plain(
            &app,
            &ctx,
            StatusCode::CONFLICT,
            Note::Info(note),
            &back_link(&app, &row, "Back to the dashboard"),
        );
    }
    if row.expires_at <= now {
        // A sealed value does not wait for a sweep (DB-26 (6)).
        let _ = app.store.empty_expired_reviews(now).await;
        return plain(
            &app,
            &ctx,
            StatusCode::GONE,
            Note::Error("This review ran out before it was agreed to. Nothing was changed."),
            &back_link(&app, &row, "Back to the dashboard"),
        );
    }
    let words = match changes_html(&app, &row).await {
        Ok(html) => html,
        Err(e) => return plain(&app, &ctx, status_of(e.code), Note::Error(&e.message), ""),
    };
    let strength = match stored_of(&row) {
        Ok(stored) => reviews::strength_of(&stored),
        Err(e) => return plain(&app, &ctx, status_of(e.code), Note::Error(&e.message), ""),
    };
    let asks = match strength {
        Strength::Confirm => {
            String::from("<button type=\"submit\">Make these changes</button></form>")
        }
        Strength::Strong => match strong_asks(&app, &p, &row).await {
            Ok(html) => html,
            Err(e) => {
                return plain(
                    &app,
                    &ctx,
                    status_of(e.code),
                    Note::Error(&e.message),
                    &back_link(&app, &row, "Back to the dashboard"),
                );
            }
        },
    };
    let body = format!(
        "{words}<p>Prepared {} from the address {}. It waits until {}.</p>\
         <form method=\"post\" action=\"{}\">{asks}{}",
        escape(&shown_time(row.created_at)),
        escape(&visible(&row.from_addr)),
        escape(&shown_time(row.expires_at)),
        escape(&page_path(&row.id)),
        back_link(&app, &row, "Change nothing, and go back"),
    );
    plain(&app, &ctx, StatusCode::OK, Note::None, &body)
}

/// What a strong review asks of the person, as form fields and the button:
/// the proof by the way the account has, and the name of the space.
async fn strong_asks(app: &App, p: &Principal, row: &Review) -> Result<String, Error> {
    let name_field = format!(
        "<p>This is a strong change. To agree, type the name of the {}, <strong>{}</strong>, \
         here:</p><p><input name=\"confirm\" autocomplete=\"off\" required></p>",
        named_thing(row),
        escape(&visible(&row.space_name))
    );
    let button = "<button type=\"submit\">Make these changes</button></form>";
    Ok(match app.auth.fresh_way(&p.user).await? {
        FreshWay::Password => format!(
            "<p>Type your password again:</p><p><input type=\"password\" name=\"password\" \
             autocomplete=\"current-password\" required></p>{name_field}{button}"
        ),
        FreshWay::HostPassword(_) => format!(
            "<p>Type the password of your host account again:</p><p><input type=\"password\" \
             name=\"password\" autocomplete=\"current-password\" required></p>{name_field}{button}"
        ),
        FreshWay::Provider(_) => {
            if app.auth.has_review_proof(p, &row.id).await {
                format!(
                    "<p>You signed in again at your provider for this change.</p>\
                     {name_field}{button}"
                )
            } else {
                // The proof is made at the provider, then the page is shown
                // again with the name field.
                format!(
                    "</form><form method=\"post\" action=\"{}/prove\"><p>This is a strong \
                     change: sign in again at your provider first. You come back to this page, \
                     and can agree to it for five minutes after that.</p>\
                     <button type=\"submit\">Sign in again at my provider</button></form><form>",
                    escape(&page_path(&row.id))
                )
            }
        }
        FreshWay::Cannot => {
            let e = openseat_auth::proof::cannot_prove_words();
            format!("<p>{}</p></form><form>", escape(&e.message))
        }
    })
}

/// `POST /auth/review/{id}/prove`: sends the person to their provider to
/// sign in again for this review.
pub async fn prove(
    State(app): State<Arc<App>>,
    ctx: Ctx,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if crate::dashboard::origin(&app.config).is_none() {
        return gone(&app, &ctx);
    }
    let Some(p) = signed_in(&app, &ctx, &headers).await else {
        return to_sign_in(&id);
    };
    let Some(session) = p.session else {
        return to_sign_in(&id);
    };
    let row = match app.store.review(&id).await {
        Ok(Some(row))
            if row.session_id == session
                && row.user_id == p.user.id
                && row.used_at.is_none()
                && row.expires_at > app.now() =>
        {
            row
        }
        Ok(_) => return gone(&app, &ctx),
        Err(e) => {
            let e = Error::from(e);
            return plain(&app, &ctx, status_of(e.code), Note::Error(&e.message), "");
        }
    };
    let start = match app
        .auth
        .begin_review_reauthentication(&p.user, &row.id, &page_path(&row.id), ctx.client)
        .await
    {
        Ok(start) => start,
        Err(e) => return plain(&app, &ctx, status_of(e.code), Note::Error(&e.message), ""),
    };
    let Some(cookie) = app.auth.cookies().start(&start, ctx.https) else {
        let e = Error::new(
            ErrorCode::RequestInvalid,
            "This Hub was reached over plain HTTP, where it sets no cookies. Use its https \
             address.",
        );
        return plain(&app, &ctx, status_of(e.code), Note::Error(&e.message), "");
    };
    let body = format!(
        "<p>Sign in again at your provider; you come back to this review.</p>\
         <a class=\"choice\" href=\"{}\">Continue to sign in again</a>",
        escape(&start.redirect)
    );
    let mut response = plain(&app, &ctx, StatusCode::OK, Note::None, &body);
    add_cookie(&mut response, Some(cookie));
    response
}

pub async fn decide(
    State(app): State<Arc<App>>,
    ctx: Ctx,
    headers: HeaderMap,
    HostTransport(transport): HostTransport,
    Path(id): Path<String>,
    Form(form): Form<DecideForm>,
) -> Response {
    // With the dashboard off no review is confirmed (DB-26 (7)).
    if crate::dashboard::origin(&app.config).is_none() {
        return gone(&app, &ctx);
    }
    let Some(p) = signed_in(&app, &ctx, &headers).await else {
        return to_sign_in(&id);
    };
    let Some(session) = p.session else {
        return to_sign_in(&id);
    };
    // A strong review: the proof and the name come first, and a refusal
    // leaves the review as it was, so that a mistyped password burns nothing.
    let proof = match strong_proof(&app, &ctx, &p, &id, &form, transport).await {
        Ok(proof) => proof,
        Err(response) => return response,
    };
    // The proof takes its time (a password, the host's PAM): what the person
    // holds is read again after it, by the same session.
    let Some(p) = signed_in(&app, &ctx, &headers)
        .await
        .filter(|now| now.session == Some(session))
    else {
        return to_sign_in(&id);
    };
    // To use the review, to make its changes and to record how it ended are
    // one task: a browser that goes away stops none of them.
    let task = tokio::spawn({
        let (app, ctx, id) = (Arc::clone(&app), ctx.clone(), id.clone());
        async move { used_and_made(&app, p, ctx, &id, session, proof).await }
    });
    let used = match task.await {
        Ok(Ok(used)) => used,
        Ok(Err(e)) => return plain(&app, &ctx, status_of(e.code), Note::Error(&e.message), ""),
        Err(e) => {
            tracing::error!(error = %e, "the changes of a review stopped");
            let outcome = ErrorCode::DeployInterrupted.as_str();
            if let Err(e) = app.store.finish_review(&id, outcome, app.now()).await {
                tracing::warn!(error = %e, "a review's outcome could not be recorded");
            }
            let e = Error::new(
                ErrorCode::DeployInterrupted,
                "The Hub stopped while it made these changes. Look at what was made before you \
                 prepare them again.",
            );
            return plain(&app, &ctx, status_of(e.code), Note::Error(&e.message), "");
        }
    };
    let Some((row, result)) = used else {
        // Why it was not given out: not here, used, or expired.
        let (status, note) = match app.store.review(&id).await {
            Ok(Some(row)) if row.session_id == session && row.used_at.is_some() => (
                StatusCode::CONFLICT,
                "This review was agreed to once already. A review is used once.",
            ),
            Ok(Some(row)) if row.session_id == session => {
                let _ = app.store.empty_expired_reviews(app.now()).await;
                (
                    StatusCode::GONE,
                    "This review ran out before it was agreed to. Nothing was changed.",
                )
            }
            _ => return gone(&app, &ctx),
        };
        return plain(&app, &ctx, status, Note::Error(note), "");
    };
    match result {
        // The one-time password is shown here once, on the Hub's own page,
        // and is in no redirect, no stored row and no log.
        Ok(reviews::Done::Password { user, password }) => no_store(plain(
            &app,
            &ctx,
            StatusCode::OK,
            Note::Info("The changes were made."),
            &format!(
                "<p>The one-time password of the account <strong>{}</strong> is shown here once. \
                 Give it to the person, who must change it when they sign in. The Hub keeps no \
                 copy.</p><p><code>{}</code></p>{}",
                escape(&visible(&user)),
                escape(&password),
                back_link(&app, &row, "Back to the dashboard")
            ),
        )),
        // Said on the page: the redirect has no room for it.
        Ok(reviews::Done::Ownerless(left)) => plain(
            &app,
            &ctx,
            StatusCode::OK,
            Note::Info("The changes were made."),
            &format!(
                "<p>{}</p>{}",
                escape(&ownerless_words(&left)),
                back_link(&app, &row, "Back to the dashboard")
            ),
        ),
        Ok(reviews::Done::Warned(warnings)) => plain(
            &app,
            &ctx,
            StatusCode::OK,
            Note::Info("The changes were made."),
            &format!(
                "<p>{}</p>{}",
                escape(&warnings.join(" ")),
                back_link(&app, &row, "Back to the dashboard")
            ),
        ),
        Ok(_) => match return_target(&app, &row) {
            Some(target) => redirect(StatusCode::SEE_OTHER, &target),
            None => plain(
                &app,
                &ctx,
                StatusCode::OK,
                Note::Info("The changes were made."),
                "",
            ),
        },
        Err(failed) => plain(
            &app,
            &ctx,
            status_of(failed.error.code),
            Note::Error(&failed.error.message),
            &format!(
                "<p>{}.</p>{}",
                escape(&failed.lines()),
                back_link(&app, &row, "Back to the dashboard")
            ),
        ),
    }
}

/// What the page says of galaxies that lost their last owner: the names the
/// person may read, and how many more there are.
fn ownerless_words(left: &OwnerlessGalaxies) -> String {
    let names: Vec<&str> = left.named.iter().map(GalaxyName::as_str).collect();
    let total = left.named.len() as u64 + left.others;
    let which = match (names.is_empty(), left.others) {
        (false, 0) => format!(": {}", names.join(", ")),
        (false, others) => format!(": {}, and {others} more", names.join(", ")),
        (true, _) => String::new(),
    };
    format!(
        "{total} {} now {} no owner{which}. An administrator can make another member the owner.",
        if total == 1 { "galaxy" } else { "galaxies" },
        if total == 1 { "has" } else { "have" },
    )
}

/// Uses the review, makes its changes and records how it ended; `None` when
/// it is not there to be used.
async fn used_and_made(
    app: &Arc<App>,
    person: Principal,
    ctx: Ctx,
    id: &str,
    session: SessionId,
    proof: Option<ReviewProof>,
) -> Result<Option<(Review, Result<reviews::Done, reviews::Failed>)>, Error> {
    let Some(row) = app.store.use_review(id, session, app.now()).await? else {
        return Ok(None);
    };
    let result = reviews::perform(app, person, ctx, &row, proof.as_ref()).await;
    let outcome = match &result {
        Ok(done) => done.outcome(),
        Err(failed) => failed.outcome(),
    };
    if let Err(e) = app.store.finish_review(&row.id, &outcome, app.now()).await {
        tracing::warn!(error = %e, "a review's outcome could not be recorded");
    }
    Ok(Some((row, result)))
}

/// For a strong review, the proof of the person and the name of the space as
/// the form gave them; `None` for a review of the first strength. A review
/// that is not the person's, or is gone, is for `decide` to say.
async fn strong_proof(
    app: &Arc<App>,
    ctx: &Ctx,
    p: &Principal,
    id: &str,
    form: &DecideForm,
    transport: openseat_auth::pam::Transport,
) -> Result<Option<ReviewProof>, Response> {
    let refuse = |e: Error| {
        plain(
            app,
            ctx,
            status_of(e.code),
            Note::Error(&e.message),
            &format!(
                "<p><a class=\"choice\" href=\"{}\">Back to the review</a></p>",
                escape(&page_path(id))
            ),
        )
    };
    let Ok(Some(row)) = app.store.review(id).await else {
        return Ok(None);
    };
    if Some(row.session_id) != p.session || row.used_at.is_some() {
        return Ok(None);
    }
    let strength = match stored_of(&row) {
        Ok(stored) => reviews::strength_of(&stored),
        Err(e) => return Err(refuse(e)),
    };
    if strength == Strength::Confirm {
        return Ok(None);
    }
    // The deliberate act: the name of the space, as it is, typed.
    if form.confirm != row.space_name {
        return Err(refuse(Error::new(
            ErrorCode::RequestInvalid,
            format!(
                "The name typed is not the name of the {}. Type it as the page shows it.",
                named_thing(&row)
            ),
        )));
    }
    let password = (!form.password.is_empty()).then_some(form.password.as_str());
    match app
        .auth
        .prove_for_review(p, id, password, ctx.client, transport)
        .await
    {
        Ok(proof) => Ok(Some(proof)),
        Err(e) => Err(refuse(e)),
    }
}
