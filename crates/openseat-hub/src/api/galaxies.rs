//! Galaxies, their members and their events (galaxies design, part A §7).
//!
//! The row of a route says what the caller needs in the galaxy it names, and
//! [`Caller::galaxy`] checks it before anything else is looked up: whoever may
//! not open the galaxy learns neither that it exists nor whether an account is
//! there. The acts themselves are made, and checked once more, by the
//! authentication layer.

use super::logs::{after_of, hub_event_items};
use super::reviews::another_object;
use super::route_table::check::GrantedGalaxy;
use super::spaces::permission_names;
use super::{
    ApiResult, Caller, IfMatch, Json, Query, created, invalid, no_content, not_found, ok, page,
};
use crate::state::App;
use axum::extract::{Path, State};
use axum::response::Response;
use openseat_auth::galaxies::NewGalaxy;
use openseat_auth::{Principal, access, permissions};
use openseat_store::HubStore;
use openseat_store::model::{self, Millis, Principal as Member};
use openseat_store::repo::{GalaxyRepo, GroupRepo, StoreResult, UserRepo};
use openseat_types::api::galaxies::{
    CreateGalaxy, Galaxy, GalaxyCounts, GalaxyMember, PutMember, UpdateGalaxy,
};
use openseat_types::api::logs::HubEventsQuery;
use openseat_types::api::{Page, PageQuery, PrincipalKind, Timestamp, page_limit};
use openseat_types::event::Event;
use openseat_types::id::{EventId, GalaxyId, GroupId, UserId};
use openseat_types::permissions::{Perm, PermSet};
use std::collections::HashMap;
use std::sync::Arc;

/// The galaxy as the API shows it to who holds `held` there.
pub(super) async fn galaxy_out(
    app: &App,
    galaxy: model::Galaxy,
    held: PermSet,
) -> ApiResult<Galaxy> {
    let counts = app.store.galaxy_counts(galaxy.id).await?;
    Ok(Galaxy {
        id: galaxy.id,
        name: galaxy.name,
        title: galaxy.title,
        description: galaxy.description,
        revision: galaxy.revision,
        created_at: Timestamp::from_millis(galaxy.created_at),
        bounds: galaxy.bounds,
        counts: GalaxyCounts {
            spaces: counts.spaces,
            volumes: counts.volumes,
            quota_used: counts.quota_used,
        },
        my_galaxy_permissions: permission_names(held),
    })
}

/// `GET /galaxies`: those the caller may open, with this credential.
pub async fn list(
    State(app): State<Arc<App>>,
    caller: Caller,
    Query(query): Query<PageQuery>,
) -> ApiResult<Response> {
    let mut opened = Vec::new();
    // What the credential covers and what the server roles give are the same
    // for every galaxy.
    if caller
        .p
        .grant()
        .covers_galaxies()
        .contains(Perm::GalaxyOpen)
    {
        let subject = caller.p.effective_subject(app.now());
        let power = access::power(&subject);
        for galaxy in app.store.list_galaxies().await? {
            let held = access::galaxy_permissions_with(&power, &subject, galaxy.id);
            if held.contains(Perm::GalaxyOpen) {
                opened.push((galaxy, held));
            }
        }
    }
    let page = page(
        opened,
        |(galaxy, _)| galaxy.name.to_string(),
        query.after.as_deref(),
        query.limit,
    )?;
    let mut items = Vec::with_capacity(page.items.len());
    for (galaxy, held) in page.items {
        items.push(galaxy_out(&app, galaxy, held).await?);
    }
    Ok(ok(&Page {
        items,
        next: page.next,
    }))
}

/// What the person holds in a galaxy made by this request: as its first
/// owner, if it is, which the caller was not yet when it was read.
async fn held_in_new(app: &App, p: &Principal, id: GalaxyId) -> PermSet {
    let mut p = p.clone();
    match app.store.galaxy_roles_of_user(p.user.id).await {
        Ok(roles) => p.galaxies = permissions::held_galaxies(roles),
        // The galaxy is made all the same, and the next read says it.
        Err(e) => tracing::warn!("the galaxy roles of an account could not be read: {e}"),
    }
    access::galaxy_permissions(&p.effective_subject(app.now()), id)
}

pub async fn create(
    State(app): State<Arc<App>>,
    caller: Caller,
    Json(body): Json<CreateGalaxy>,
) -> ApiResult<Response> {
    let owner = match &body.owner {
        None => None,
        // The same words as for a disabled account.
        Some(name) => Some(
            app.store
                .user_by_name(name)
                .await?
                .map(|u| u.id)
                .ok_or_else(|| {
                    invalid("The first owner of the galaxy does not exist or is disabled.")
                })?,
        ),
    };
    let new = NewGalaxy {
        name: body.name,
        title: body.title,
        description: body.description,
        owner,
    };
    let made = app.auth.create_galaxy(&caller.p, new).await?;
    let held = held_in_new(&app, &caller.p, made.id).await;
    Ok(created(&galaxy_out(&app, made, held).await?))
}

pub async fn get(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(name): Path<String>,
) -> ApiResult<Response> {
    let GrantedGalaxy { galaxy, held } = caller.galaxy(&app, &name).await?;
    Ok(ok(&galaxy_out(&app, galaxy, held).await?))
}

pub async fn update(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(name): Path<String>,
    IfMatch(revision): IfMatch,
    Json(body): Json<UpdateGalaxy>,
) -> ApiResult<Response> {
    let GrantedGalaxy { galaxy, held } = caller.galaxy(&app, &name).await?;
    let changed = app
        .auth
        .edit_galaxy(&caller.p, galaxy.id, revision, body.title, body.description)
        .await?;
    Ok(ok(&galaxy_out(&app, changed, held).await?))
}

pub async fn delete(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(name): Path<String>,
    IfMatch(revision): IfMatch,
) -> ApiResult<Response> {
    let GrantedGalaxy { galaxy, .. } = caller.galaxy(&app, &name).await?;
    app.auth
        .delete_galaxy(&caller.p, galaxy.id, revision)
        .await?;
    Ok(no_content())
}

/// The name of a galaxy role by its key; the key where this node knows no
/// role of it.
fn role_name(app: &App, key: &str) -> ApiResult<String> {
    let roles = app.auth.roles()?;
    Ok(roles
        .galaxy(key)
        .map_or_else(|| key.to_owned(), |role| role.name.clone()))
}

fn member_out(
    app: &App,
    member: &model::GalaxyMember,
    kind: PrincipalKind,
    name: String,
) -> ApiResult<GalaxyMember> {
    Ok(GalaxyMember {
        kind: kind.into(),
        name,
        role: role_name(app, &member.role)?,
        revision: member.revision,
    })
}

/// `GET /galaxies/{galaxy}/members`: the accounts, then the groups, each by
/// name. An account that is disabled is one of them, and holds nothing.
pub async fn members(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(name): Path<String>,
) -> ApiResult<Response> {
    let GrantedGalaxy { galaxy, .. } = caller.galaxy(&app, &name).await?;
    let members = app.store.galaxy_members(galaxy.id).await?;
    // Read once, not for each of up to a thousand members.
    let users: HashMap<UserId, String> = app
        .store
        .list_users()
        .await?
        .into_iter()
        .map(|user| (user.id, user.name))
        .collect();
    let groups: HashMap<GroupId, String> = app
        .store
        .list_groups()
        .await?
        .into_iter()
        .map(|group| (group.id, group.name))
        .collect();
    let (mut people, mut teams) = (Vec::new(), Vec::new());
    for member in &members {
        // One that was deleted since the members were read is none any more.
        match member.principal {
            Member::User(id) => {
                if let Some(name) = users.get(&id) {
                    people.push(member_out(&app, member, PrincipalKind::User, name.clone())?);
                }
            }
            Member::Group(id) => {
                if let Some(name) = groups.get(&id) {
                    teams.push(member_out(
                        &app,
                        member,
                        PrincipalKind::Group,
                        name.clone(),
                    )?);
                }
            }
        }
    }
    people.sort_by(|a, b| a.name.cmp(&b.name));
    teams.sort_by(|a, b| a.name.cmp(&b.name));
    people.extend(teams);
    Ok(ok(&people))
}

/// The account or group that the path of a member names.
pub(super) async fn principal_of(
    app: &App,
    kind: &str,
    name: &str,
) -> ApiResult<(Member, PrincipalKind)> {
    let found = match kind {
        "user" => {
            let user = app.store.user_by_name(name).await?;
            user.map(|user| (Member::User(user.id), PrincipalKind::User))
        }
        "group" => {
            let group = app.store.group_by_name(name).await?;
            group.map(|group| (Member::Group(group.id), PrincipalKind::Group))
        }
        _ => return Err(not_found("member of this kind")),
    };
    found.ok_or_else(|| not_found(&format!("{kind} with this name")))
}

pub async fn put_member(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path((galaxy, kind, name)): Path<(String, String, String)>,
    IfMatch(revision): IfMatch,
    Json(body): Json<PutMember>,
) -> ApiResult<Response> {
    let member = (galaxy.as_str(), kind.as_str(), name.as_str());
    put_member_noting(&app, &caller, member, revision, &body.role, None).await
}

/// What a review noted of the member it shows, each as its name stood for it
/// then.
pub(super) struct NotedMember<'a> {
    pub galaxy: &'a str,
    pub principal: &'a str,
    /// The key and the revision of the role it gets.
    pub role: Option<(&'a str, i64)>,
}

/// The galaxy and the member that a path names, if they are those that a
/// review noted: a name that stands for another is `review.object_changed`.
async fn noted_member(
    app: &App,
    caller: &Caller,
    (galaxy, kind, name): (&str, &str, &str),
    noted: Option<&NotedMember<'_>>,
) -> ApiResult<(GrantedGalaxy, Member, PrincipalKind)> {
    let granted = caller.galaxy(app, galaxy).await?;
    let (principal, kind) = principal_of(app, kind, name).await?;
    if let Some(noted) = noted {
        let id = match principal {
            Member::User(id) => id.to_string(),
            Member::Group(id) => id.to_string(),
        };
        if granted.galaxy.id.to_string() != noted.galaxy || id != noted.principal {
            return Err(another_object().into());
        }
    }
    Ok((granted, principal, kind))
}

/// [`put_member`], and for a review on what it noted: each name is resolved
/// once, compared with the noted id, and that id is written.
pub(super) async fn put_member_noting(
    app: &App,
    caller: &Caller,
    member: (&str, &str, &str),
    revision: i64,
    role: &str,
    noted: Option<&NotedMember<'_>>,
) -> ApiResult<Response> {
    let (GrantedGalaxy { galaxy, .. }, principal, kind) =
        noted_member(app, caller, member, noted).await?;
    let role = (role, noted.and_then(|noted| noted.role));
    let stored = app
        .auth
        .put_galaxy_member_as(&caller.p, galaxy.id, principal, role, revision)
        .await?;
    if noted.is_some() {
        // A review answers with no member: it was written.
        return Ok(no_content());
    }
    Ok(ok(&member_out(app, &stored, kind, member.2.to_owned())?))
}

pub async fn delete_member(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path((galaxy, kind, name)): Path<(String, String, String)>,
    IfMatch(revision): IfMatch,
) -> ApiResult<Response> {
    let member = (galaxy.as_str(), kind.as_str(), name.as_str());
    delete_member_noting(&app, &caller, member, revision, None).await
}

/// [`delete_member`], and for a review on what it noted.
pub(super) async fn delete_member_noting(
    app: &App,
    caller: &Caller,
    member: (&str, &str, &str),
    revision: i64,
    noted: Option<&NotedMember<'_>>,
) -> ApiResult<Response> {
    let (GrantedGalaxy { galaxy, .. }, principal, _) =
        noted_member(app, caller, member, noted).await?;
    app.auth
        .remove_galaxy_member(&caller.p, galaxy.id, principal, revision)
        .await?;
    Ok(no_content())
}

/// How many events one read of the log takes, and how many reads one answer
/// makes at most: the log has no column for the galaxy, so its events are
/// picked out here.
const BATCH: u32 = 500;
const BATCHES: usize = 20;

/// How far the clocks of two nodes may be apart: events of the galaxy are
/// looked for from this long before it was made.
const CLOCKS_APART: Millis = 5 * 60 * 1000;

/// The smallest id of an event of this time: ids are UUIDv7 values, which
/// begin with their milliseconds.
fn first_id_at(at: Millis) -> Option<EventId> {
    let (high, low) = (at.max(0) >> 16, at.max(0) & 0xffff);
    format!("{high:08x}-{low:04x}-7000-8000-000000000000")
        .parse()
        .ok()
}

/// Whether the event is of the galaxy: its own, or that a space moved in or
/// out. It is asked of the galaxy's id, which no other ever has, and not of
/// its name.
fn is_of(event: &Event, galaxy: &str) -> bool {
    let detail = &event.detail;
    let moved = event.kind == "space.owner_changed";
    let named = [
        Some(&detail["galaxy_id"]),
        moved.then(|| &detail["from"]["id"]),
        moved.then(|| &detail["to"]["id"]),
    ];
    named
        .into_iter()
        .flatten()
        .any(|id| id.as_str() == Some(galaxy))
}

/// `GET /galaxies/{galaxy}/events`: the events of this galaxy, which the path
/// alone names. The filters are those of the server-wide log.
pub async fn events(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(name): Path<String>,
    Query(query): Query<HubEventsQuery>,
) -> ApiResult<Response> {
    let GrantedGalaxy { galaxy, .. } = caller.galaxy(&app, &name).await?;
    let after = after_of(&query)?;
    let made = galaxy.created_at - CLOCKS_APART;
    let since = query.since.map_or(made, |s| s.as_millis().max(made));
    let limit = page_limit(query.limit) as usize;
    let id = galaxy.id.to_string();
    // Events on their way to the database are written first.
    app.events.flush().await;
    let (mut found, next) = scan(&app.store, &id, after, since, limit, (BATCH, BATCHES)).await?;
    if !caller.holds(Perm::ServerStatusRead) {
        found.iter_mut().for_each(hide_paths);
    }
    let items = hub_event_items(&app, found).await?;
    Ok(ok(&Page {
        items,
        next: next.map(|id| id.to_string()),
    }))
}

/// Leaves out of an event of a volume what a backend said that names a path
/// of the host, as the answer to the request did.
fn hide_paths(event: &mut Event) {
    if !event.kind.starts_with("volume.") {
        return;
    }
    if let Some(serde_json::Value::String(said)) = event.detail.get_mut("message")
        && let Some(shown) = super::volumes::without_paths(said)
    {
        *said = shown;
    }
}

/// Reads the log on from `after` and picks out at most `limit` events of the
/// galaxy, in at most `batches` reads of `batch` events. The id, if any, is
/// where the next page goes on: the last event shown, or the last one read
/// where the reads were used up. Such a page may show nothing.
async fn scan(
    store: &HubStore,
    galaxy: &str,
    mut after: Option<EventId>,
    since: Millis,
    limit: usize,
    (batch, batches): (u32, usize),
) -> StoreResult<(Vec<Event>, Option<EventId>)> {
    // Every event of the time asked for has an id from a little before it
    // on, so the older part of the log is not read.
    after = after.max(first_id_at(since - CLOCKS_APART));
    let mut found: Vec<Event> = Vec::new();
    for _ in 0..batches {
        let rows = store
            .list_all_events_after(after, Some(since), batch)
            .await?;
        let ended = rows.len() < batch as usize;
        let last = rows.last().map(|event| event.id);
        found.extend(rows.into_iter().filter(|event| is_of(event, galaxy)));
        if found.len() > limit {
            found.truncate(limit);
            let next = found.last().map(|event| event.id);
            return Ok((found, next));
        }
        if ended {
            return Ok((found, None));
        }
        after = last;
    }
    // The rest is for the next page.
    Ok((found, after))
}

#[cfg(test)]
mod tests {
    use super::*;
    use openseat_store::repo::EventRepo;
    use openseat_store::sqlite::SqliteStore;

    const START: Millis = 1_790_000_000_000;

    /// A log of 14 events, one a second, of which those at `ours` are of the
    /// galaxy `g` and the others of another.
    async fn log(ours: &[Millis]) -> (tempfile::TempDir, HubStore, Vec<Event>) {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteStore::open(&dir.path().join("hub.db"), 1)
            .await
            .unwrap();
        let store = HubStore::from(store);
        let events: Vec<Event> = (0..14)
            .map(|n| {
                let at = START + n * 1000;
                let galaxy = if ours.contains(&n) { "g" } else { "other" };
                let detail = serde_json::json!({ "galaxy_id": galaxy, "n": n });
                let mut event = Event::new("galaxy.updated", at).detail(detail);
                event.id = first_id_at(at).unwrap();
                event
            })
            .collect();
        store.insert_events(&events).await.unwrap();
        (dir, store, events)
    }

    /// The numbers of the events of each page, and the number `next` names.
    async fn pages(
        store: &HubStore,
        events: &[Event],
        limit: usize,
        bounds: (u32, usize),
    ) -> Vec<(Vec<i64>, Option<usize>)> {
        let mut pages = Vec::new();
        let mut after = None;
        loop {
            let (found, next) = scan(store, "g", after, START, limit, bounds).await.unwrap();
            let shown = found.iter().map(|e| e.detail["n"].as_i64().unwrap());
            let at = next.and_then(|id| events.iter().position(|e| e.id == id));
            pages.push((shown.collect(), at));
            assert!(pages.len() < 20, "the pages do not end: {pages:?}");
            if next.is_none() {
                return pages;
            }
            after = next;
        }
    }

    #[tokio::test]
    async fn a_page_ends_after_its_reads_and_the_next_goes_on_from_there() {
        let (_dir, store, events) = log(&[0, 3, 8, 11, 13]).await;
        // Two reads of two events a page: the second goes on from the first.
        // Events 4 to 7 are another galaxy's: that page is empty and not the
        // last.
        assert_eq!(
            pages(&store, &events, 10, (2, 2)).await,
            [
                (vec![0, 3], Some(3)),
                (vec![], Some(7)),
                (vec![8, 11], Some(11)),
                (vec![13], None),
            ]
        );
    }

    #[tokio::test]
    async fn no_event_is_left_out_or_shown_twice_whatever_the_bounds() {
        let ours = [0, 3, 4, 5, 8, 11, 13];
        let (_dir, store, events) = log(&ours).await;
        for limit in 1..=8 {
            for batch in 1..=15 {
                for batches in 1..=4 {
                    let pages = pages(&store, &events, limit, (batch, batches)).await;
                    assert!(pages.iter().all(|(shown, _)| shown.len() <= limit));
                    let shown: Vec<i64> = pages.into_iter().flat_map(|(shown, _)| shown).collect();
                    assert_eq!(shown, ours, "{limit} {batch} {batches}");
                }
            }
        }
    }

    /// The first read starts at the ids of the time asked for, with the slack
    /// for clocks, and not at the oldest event of the log.
    #[tokio::test]
    async fn the_first_read_starts_at_the_ids_of_its_time() {
        let made = START + CLOCKS_APART + 5000;
        let start = first_id_at(made - CLOCKS_APART).unwrap();
        assert!(first_id_at(made - CLOCKS_APART - 1).unwrap() < start);
        assert!(EventId::new() > start);
        // An event whose id is older than that is not read, whatever its
        // time says.
        let (_dir, store, mut events) = log(&[]).await;
        let mut of = |at: Millis| {
            let mut event = events.remove(0);
            event.id = format!("{}1", &first_id_at(at).unwrap().to_string()[..35])
                .parse()
                .unwrap();
            event.created_at = made + 1000;
            event.detail = serde_json::json!({ "galaxy_id": "g", "n": at - START });
            event
        };
        let log = [of(START + 4000), of(START + 6000)];
        store.insert_events(&log).await.unwrap();
        let read = scan(&store, "g", None, made, 10, (100, 1)).await.unwrap();
        assert_eq!(read, (vec![log[1].clone()], None));
    }
}
