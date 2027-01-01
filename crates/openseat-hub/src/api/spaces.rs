//! Spaces: create, list, read, change settings, delete.

use super::changes::change_out;
use super::route_table::check::{Granted, effective_subject, principal_holds};
use super::route_table::{SELF_ACCESS, SELF_ACCESS_IN_A_GALAXY};
use super::{
    ApiResult, Caller, IfMatch, Json, Query, accepted, created, invalid, no_content, ok, owner_out,
};
use crate::membership::BEAT_EVERY;
use crate::shared::{PUBLISHED_FOR_BEATS, Published};
use crate::state::App;
use axum::extract::{Path, State};
use axum::response::Response;
use openseat_auth::access::{self, SpaceAccess};
use openseat_deploy::change::mixed_with_a_change;
use openseat_deploy::{NewOwner, SettingsOutcome, WithSettings};
use openseat_store::model::{
    self, AccessRule, MemberState, Millis, Owner, SpaceRole as StoredRole,
};
use openseat_store::repo::{
    AccessRepo, DeploymentRepo, GalaxyRepo, IntegrationRepo, MemberRepo, SpaceRepo, StoreError,
    UserRepo, VolumeRepo,
};
use openseat_types::api::galaxies::SpaceMount;
use openseat_types::api::spaces::{
    CreateSpace, CurrentOutput, External, LastRun, OWNER_ME, RoleFilter, Space, SpaceKind,
    SpaceListQuery, SpaceNode, SpaceNodeVersion, SpaceSort, SpaceState, SpaceSummary, StateDetail,
    UpdateSpace,
};
use openseat_types::api::{Page, SpaceRole, Timestamp};
use openseat_types::galaxies::turned_off;
use openseat_types::id::{SpaceId, UserId, VersionId};
use openseat_types::permissions::{Perm, PermSet};
use openseat_types::project::Visibility;
use openseat_types::{Error, ErrorCode};
use std::collections::HashMap;
use std::sync::Arc;

const MAX_TITLE_CHARS: usize = 200;

/// What a space is doing, and when the next probe start is due.
pub(crate) async fn state_of(app: &App, space: &model::Space) -> (SpaceState, Option<Timestamp>) {
    if space.active_version_id.is_none() {
        return (SpaceState::NotDeployed, None);
    }
    if app
        .deployer
        .platform_changed(space.id)
        .await
        .unwrap_or(false)
    {
        return (SpaceState::PlatformChanged, None);
    }
    match app.dispatcher.status(space.id) {
        Some(status) => (
            status.state,
            status.next_probe_at.map(Timestamp::from_millis),
        ),
        // Deployed, and the dispatcher has nothing of it: it starts on
        // the next request.
        None => (SpaceState::Idle, None),
    }
}

/// `backend_missing` for a space on a backend that is no longer
/// configured (C32); `image_missing` for a space whose active version's
/// image id its backend no longer holds (§5, piece 4.3-I).
async fn backend_detail(app: &App, space: &model::Space) -> Option<StateDetail> {
    let missing = app
        .deployer
        .backend_missing(space.id)
        .await
        .unwrap_or(false);
    if missing {
        return Some(StateDetail::BackendMissing);
    }
    let image = app.deployer.image_missing(space.id).await.unwrap_or(false);
    image.then_some(StateDetail::ImageMissing)
}

async fn active_version(app: &App, space: &model::Space) -> ApiResult<Option<u32>> {
    let Some(id) = space.active_version_id else {
        return Ok(None);
    };
    Ok(app
        .store
        .version(id)
        .await?
        .and_then(|v| u32::try_from(v.number).ok()))
}

/// Where the space is shown: its primary address.
async fn url_of(app: &App, space: &model::Space) -> ApiResult<String> {
    Ok(app.deployer.primary_url(space).await?)
}

/// The kind as the API shows it: none while the space has no type.
fn kind_out(space: &model::Space) -> Option<SpaceKind> {
    if !space.has_type() {
        return None;
    }
    Some(match space.kind {
        model::SpaceKind::Service => SpaceKind::Service,
        model::SpaceKind::Job => SpaceKind::Job,
    })
}

fn external_out(space: &model::Space) -> Option<External> {
    space.external.as_ref().map(|e| External {
        name: e.name.clone(),
        id: e.id,
    })
}

/// `space.no_type` for what a space without a type cannot have yet:
/// settings, a schedule, mail (stage 3b).
pub fn refuse_without_type(space: &model::Space) -> ApiResult<()> {
    if space.has_type() {
        return Ok(());
    }
    Err(Error::new(
        ErrorCode::SpaceNoType,
        format!(
            "Space `{}` has no type yet, so only its title can be changed. Deploy to it \
             first; its first deployment gives it a type.",
            space.name
        ),
    )
    .into())
}

/// What a script or a document is doing. `None` for a service.
async fn job_of(app: &App, space: &model::Space) -> ApiResult<Option<openseat_deploy::JobStatus>> {
    Ok(app.deployer.job_status(space).await?)
}

/// The space as `viewer` sees it: its owner also sees whether its state
/// is approved (B13). Without one it is the space itself that looks, and a
/// galaxy owns it. Everyone who sees it sees the protections its
/// backend was established to lack (C42). Only a holder of
/// `server.status.read` (`admin`) sees its container-side id, an internal
/// identifier (C125(8)). The status of each node (`nodes`) is for holders of
/// `space.logs.read` (5.2c2 review, Low 2): `with_nodes` says whether the
/// viewer is one.
pub async fn space_out(
    app: &App,
    space: model::Space,
    viewer: Option<UserId>,
    admin: bool,
    with_nodes: bool,
) -> ApiResult<Space> {
    let unprotected = app.unprotected(&space);
    let container_uid = if admin {
        app.store.container_uid(space.id).await?
    } else {
        None
    };
    let mut out = space_fields(app, space, viewer, with_nodes).await?;
    out.unprotected = unprotected;
    out.container_uid = container_uid;
    Ok(out)
}

/// What the nodes of the cluster publish of the space (stage 5, piece
/// 5.2c2): per node, the instances it runs of each version, its free
/// slots, whether it can start more, and whether it cannot start the
/// space's active version. Only `active` members whose heartbeat is at
/// most three heartbeats old count. It is empty for a Hub that is not a
/// member of a cluster, and for a space no node says anything of.
pub(crate) async fn space_nodes(
    app: &App,
    space: SpaceId,
    active: Option<VersionId>,
) -> Vec<SpaceNode> {
    if app.holding.member().is_none() {
        return Vec::new();
    }
    let (Ok(rows), Ok(now)) = (app.store.members().await, app.store.database_now().await) else {
        return Vec::new();
    };
    let fresh = Millis::try_from((BEAT_EVERY * PUBLISHED_FOR_BEATS).as_millis()).unwrap_or(0);
    rows.into_iter()
        .filter(|(member, beat)| {
            member.state == MemberState::Active
                && beat
                    .as_ref()
                    .is_some_and(|beat| now.saturating_sub(beat.beat_at) <= fresh)
        })
        .filter_map(|(member, beat)| {
            let published =
                Published::read(beat.as_ref().and_then(|beat| beat.published.as_deref()));
            let own = published.spaces.iter().find(|s| s.space == space);
            let versions: Vec<SpaceNodeVersion> = own
                .map(|own| {
                    own.versions
                        .iter()
                        .map(|(version_id, instances)| SpaceNodeVersion {
                            version_id: *version_id,
                            instances: *instances,
                        })
                        .collect()
                })
                .unwrap_or_default();
            let unavailable: Vec<VersionId> = published
                .unavailable
                .iter()
                .copied()
                .filter(|version| Some(*version) == active)
                .collect();
            (!versions.is_empty() || !unavailable.is_empty()).then(|| SpaceNode {
                node: member.name,
                versions,
                free_slots: own.map_or(0, |own| own.free_slots),
                can_start: published.can_start,
                unavailable,
            })
        })
        .collect()
}

/// The fields of [`space_out`] that do not come from the safeguards.
async fn space_fields(
    app: &App,
    space: model::Space,
    viewer: Option<UserId>,
    with_nodes: bool,
) -> ApiResult<Space> {
    let hub = app.store.space_hub(space.id).await?;
    let owner_approval = if viewer.is_some_and(|v| space.owner.is_user(v)) {
        Some(super::attachments::approval_out(app, &hub.approved, &space).await?)
    } else {
        None
    };
    let job = job_of(app, &space).await?;
    let (state, next_probe_at) = match &job {
        Some(job) => (job.state, None),
        None => state_of(app, &space).await,
    };
    let current_output = job
        .as_ref()
        .and_then(|job| job.current_output.as_ref())
        .map(|output| CurrentOutput {
            run_id: output.run_id,
            version: u32::try_from(output.version_number).unwrap_or(u32::MAX),
        });
    let last_run = job
        .as_ref()
        .and_then(|job| job.last_run.as_ref())
        .map(|run| LastRun {
            id: run.id,
            state: run.state,
            reason: run.reason,
        });
    let state_detail = backend_detail(app, &space).await;
    let nodes = if with_nodes {
        space_nodes(app, space.id, space.active_version_id).await
    } else {
        Vec::new()
    };
    let (owner, owner_kind, galaxy) = owner_out(app, space.owner).await?;
    Ok(Space {
        id: space.id,
        // A space without a type misses nothing.
        type_missing: space.has_type() && app.registry.get(&space.content_type).is_none(),
        external: external_out(&space),
        current_output,
        last_run,
        url: url_of(app, &space).await?,
        content_type: space.content_type.clone(),
        kind: kind_out(&space),
        owner,
        owner_kind,
        galaxy,
        visibility: space.visibility,
        state,
        next_probe_at,
        active_version: active_version(app, &space).await?,
        name: space.name,
        title: space.title,
        settings: space.settings,
        self_access: hub.self_access,
        owner_approval,
        revision: space.revision,
        // `space_to` shows them to who may read them.
        mounts: None,
        my_galaxy_permissions: Vec::new(),
        my_permissions: Vec::new(),
        created_at: Timestamp::from_millis(space.created_at),
        updated_at: Timestamp::from_millis(space.updated_at),
        unprotected: Vec::new(),
        state_detail,
        backend: space.backend,
        container_uid: None,
        note: None,
        nodes,
    })
}

async fn summary_out(
    app: &App,
    space: model::Space,
    my_role: Option<SpaceRole>,
    my_permissions: Vec<String>,
) -> ApiResult<SpaceSummary> {
    let state = match job_of(app, &space).await? {
        Some(job) => job.state,
        None => state_of(app, &space).await.0,
    };
    let (owner, owner_kind, galaxy) = owner_out(app, space.owner).await?;
    Ok(SpaceSummary {
        id: space.id,
        external: external_out(&space),
        url: url_of(app, &space).await?,
        content_type: space.content_type.clone(),
        kind: kind_out(&space),
        owner,
        owner_kind,
        galaxy,
        visibility: space.visibility,
        state,
        active_version: active_version(app, &space).await?,
        name: space.name,
        title: space.title,
        updated_at: Timestamp::from_millis(space.updated_at),
        owner_id: space.owner.user(),
        created_at: Some(Timestamp::from_millis(space.created_at)),
        revision: space.revision,
        my_role,
        my_permissions,
    })
}

/// Refuses `public` where the backend does not separate content from the
/// Hub: what such a Hub runs is not shown to the world.
pub fn check_visibility(app: &App, visibility: Visibility) -> ApiResult<()> {
    if visibility == Visibility::Public {
        public_refusal(app)?;
    }
    Ok(())
}

/// `Err` when no space of this Hub may be made `public` now (C50); the
/// same answer for the API and for a first deployment's `[access]`.
pub fn public_refusal(app: &App) -> Result<(), Error> {
    if app.public_spaces_allowed() {
        return Ok(());
    }
    Err(Error::new(
        ErrorCode::IsolationProtectionMissing,
        "This Hub runs content on a backend that does not keep it from the Hub's user, \
         such as the testing-only `process` backend. Public spaces are not available here; \
         use `private` or `all_users`.",
    ))
}

pub async fn list(
    State(app): State<Arc<App>>,
    caller: Caller,
    Query(query): Query<SpaceListQuery>,
) -> ApiResult<Response> {
    Ok(ok(&list_for(&app, &caller.p, &query).await?))
}

/// What a space is in the order of a list: the time of its last change,
/// where the sort uses it, and its name.
fn order_key(sort: SpaceSort, space: &model::Space) -> (i64, &str) {
    let time = match sort {
        SpaceSort::Name | SpaceSort::NameDesc => 0,
        SpaceSort::Updated | SpaceSort::UpdatedDesc => space.updated_at,
    };
    (time, space.name.as_str())
}

/// How two keys of [`order_key`] stand in a list of this sort. The
/// name breaks a tie of time, so the order is total.
fn order(sort: SpaceSort, a: (i64, &str), b: (i64, &str)) -> std::cmp::Ordering {
    let ascending = a.cmp(&b);
    match sort {
        SpaceSort::Name | SpaceSort::Updated => ascending,
        SpaceSort::NameDesc | SpaceSort::UpdatedDesc => ascending.reverse(),
    }
}

/// The text of `next`, and of `after`: the name, or for a sort by time the
/// time in milliseconds, a colon and the name. A space that changes while
/// a person pages through the list does not make the next `after` invalid.
fn page_key(sort: SpaceSort, space: &model::Space) -> String {
    match sort {
        SpaceSort::Name | SpaceSort::NameDesc => space.name.to_string(),
        SpaceSort::Updated | SpaceSort::UpdatedDesc => {
            format!("{}:{}", space.updated_at, space.name)
        }
    }
}

/// The key `after` stands for, or the refusal of a value that is not the
/// `next` of this sort.
fn read_after(sort: SpaceSort, after: &str) -> ApiResult<(i64, String)> {
    let bad = || {
        invalid(
            "`after` is not the `next` of a page of this list; start again without it, and \
             keep `sort` the same for every page.",
        )
    };
    match sort {
        SpaceSort::Name | SpaceSort::NameDesc => Ok((0, after.to_owned())),
        SpaceSort::Updated | SpaceSort::UpdatedDesc => {
            let (time, name) = after.split_once(':').ok_or_else(bad)?;
            Ok((time.parse().map_err(|_| bad())?, name.to_owned()))
        }
    }
}

fn role_out(role: StoredRole) -> SpaceRole {
    match role {
        StoredRole::Owner => SpaceRole::Owner,
        StoredRole::Collaborator => SpaceRole::Collaborator,
        StoredRole::Viewer => SpaceRole::Viewer,
        StoredRole::Unknown | StoredRole::Custom(_) => SpaceRole::Unknown,
    }
}

/// The permissions as `my_permissions` and `my_galaxy_permissions` list
/// them.
pub(super) fn permission_names(held: PermSet) -> Vec<String> {
    let mut names: Vec<String> = held.names().into_iter().map(str::to_owned).collect();
    names.sort();
    names
}

/// The spaces `p` may open, narrowed by `query`, in the order of
/// `query.sort`, as one page. The API's list and the Hub's front page both
/// answer with it.
///
/// The rules of access are read with one query, whatever the number of
/// spaces: those that name the caller or a group of the caller. A space
/// the caller owns, or any space for an administrator, needs none.
pub async fn list_for(
    app: &App,
    p: &openseat_auth::Principal,
    query: &SpaceListQuery,
) -> ApiResult<Page<SpaceSummary>> {
    principal_holds(p, Perm::AccountRead)?;
    if query.galaxy.is_some() && !app.config.galaxies.enabled {
        return Err(turned_off().into());
    }
    let subject = p.subject();
    let effective = effective_subject(app, p);
    let owner = match &query.owner {
        // `me` is the caller, whatever user may have that name.
        Some(name) if name == OWNER_ME => Some(subject.user_id),
        Some(name) => match app.store.user_by_name(name).await? {
            Some(user) => Some(user.id),
            // Nobody of that name owns anything.
            None => return Ok(Page::last(Vec::new())),
        },
        None => None,
    };
    // A galaxy that does not exist has no space, and one that the caller may
    // not open is not told from it: only spaces the caller may open are here.
    let galaxy = match &query.galaxy {
        Some(name) => Some(app.store.galaxy_by_name(name).await?.map(|g| g.id)),
        None => None,
    };
    let sort = query.sort.unwrap_or_default();
    let q = query.q.as_deref().map(str::to_lowercase);
    // An exact name is one space at most: it alone is read.
    let candidates = match &query.name {
        Some(name) => app.store.space_by_name(name).await?.into_iter().collect(),
        None => app.store.list_spaces().await?,
    };
    let mut rules: HashMap<SpaceId, Vec<AccessRule>> = HashMap::new();
    // Always: an account that holds more than its own access, and signed in
    // without a fresh proof, is listed by the rules that name it.
    for rule in app.store.list_access_rules_of_user(subject.user_id).await? {
        rules.entry(rule.space_id).or_default().push(rule);
    }
    let mut visible: Vec<(model::Space, Option<SpaceRole>, Vec<String>)> = Vec::new();
    for space in candidates {
        if query
            .content_type
            .as_ref()
            .is_some_and(|t| *t != space.content_type)
            || owner.is_some_and(|o| !space.owner.is_user(o))
            || galaxy.is_some_and(|g| g.is_none() || space.owner.galaxy() != g)
            || query.id.is_some_and(|id| id != space.id)
        {
            continue;
        }
        // The filters of stage 3b on the external name and number.
        let external = space.external.as_ref();
        if query.external == Some(true) && external.is_none()
            || query.external == Some(false) && external.is_some()
            || query
                .external_name
                .as_ref()
                .is_some_and(|name| external.is_none_or(|e| e.name != *name))
            || query
                .external_id
                .is_some_and(|id| external.is_none_or(|e| e.id != id))
        {
            continue;
        }
        if let Some(q) = &q {
            let in_title = space
                .title
                .as_deref()
                .is_some_and(|t| t.to_lowercase().contains(q));
            if !space.name.as_str().contains(q.as_str()) && !in_title {
                continue;
            }
        }
        // A token limited to one space lists that space only.
        if !p
            .grant()
            .covers(Some(&space.name))
            .contains(Perm::SpaceOpen)
        {
            continue;
        }
        let of_space = rules.get(&space.id).map_or(&[][..], Vec::as_slice);
        let access = SpaceAccess::of(&space, of_space);
        let held = access::space_permissions(&subject, &access);
        if !held.contains(Perm::SpaceOpen) {
            continue;
        }
        // The dashboard's token of an account with more than its limited
        // power, and no fresh sign-in, sees the spaces it has access to by
        // its own account, and the public ones, not the rest (DB-25 (3)).
        if p.is_dashboard()
            && access::beyond_limited(&subject)
            && !p.has_fresh_dashboard_sign_in(app.now())
            && !access::space_permissions(&access::limited(&subject), &access)
                .contains(Perm::SpaceOpen)
        {
            continue;
        }
        // `role=collaborator`: only spaces the caller may deploy to.
        if query.role == Some(RoleFilter::Collaborator) && !held.contains(Perm::SpaceDeploy) {
            continue;
        }
        let role = access::my_role(&subject, &access).map(role_out);
        let mine = permission_names(access::space_permissions(&effective, &access));
        visible.push((space, role, mine));
    }
    visible.sort_by(|(a, _, _), (b, _, _)| order(sort, order_key(sort, a), order_key(sort, b)));
    if let Some(after) = query.after.as_deref() {
        let (time, name) = read_after(sort, after)?;
        visible.retain(|(space, _, _)| {
            order(sort, order_key(sort, space), (time, name.as_str())).is_gt()
        });
    }
    let limit = openseat_types::api::page_limit(query.limit) as usize;
    let more = visible.len() > limit;
    visible.truncate(limit);
    let next = visible
        .last()
        .filter(|_| more)
        .map(|(space, _, _)| page_key(sort, space));
    let mut items = Vec::with_capacity(visible.len());
    for (space, role, mine) in visible {
        items.push(summary_out(app, space, role, mine).await?);
    }
    Ok(Page { items, next })
}

fn check_title(title: Option<&str>) -> ApiResult<()> {
    match title {
        Some(title)
            if title.chars().count() > MAX_TITLE_CHARS || title.chars().any(char::is_control) =>
        {
            Err(invalid(format!(
                "A title has at most {MAX_TITLE_CHARS} characters and no control characters."
            )))
        }
        _ => Ok(()),
    }
}

pub async fn create(
    State(app): State<Arc<App>>,
    caller: Caller,
    Json(body): Json<CreateSpace>,
) -> ApiResult<Response> {
    caller.creates(&body.name)?;
    let owner = NewOwner::User(caller.user_id());
    let space = made(&app, body, owner).await?;
    Ok(created(
        &space_out(
            &app,
            space,
            Some(caller.user_id()),
            caller.holds(Perm::ServerStatusRead),
            true,
        )
        .await?,
    ))
}

/// Makes the space of the body for its owner. Whether the caller may is
/// checked before.
pub(super) async fn made(app: &App, body: CreateSpace, owner: NewOwner) -> ApiResult<model::Space> {
    if body.name.is_reserved() {
        return Err(invalid(format!(
            "`{}` is a reserved name; choose another name for the space.",
            body.name
        )));
    }
    check_title(body.title.as_deref())?;
    if let Some(external) = &body.external {
        external.check()?;
    }
    // Without a type, the space takes the type of its first deployment.
    if !body.content_type.is_empty() && app.registry.get(&body.content_type).is_none() {
        let known: Vec<String> = app.registry.list().into_iter().map(|t| t.name).collect();
        return Err(invalid(format!(
            "This Hub has no content type `{}`. It has: {}.",
            body.content_type,
            known.join(", ")
        )));
    }
    if let Some(visibility) = body.visibility {
        check_visibility(app, visibility)?;
    }
    if app.store.space_by_name(body.name.as_str()).await?.is_some() {
        return Err(StoreError::NameTaken.into());
    }
    let (space, made) = app
        .deployer
        .ensure_space_with(
            &body.name,
            &body.content_type,
            body.title.clone(),
            body.visibility,
            owner,
            body.external.as_ref().map(|e| e.name.clone()),
        )
        .await?;
    if !made {
        // Someone else created it between the check and the insert.
        return Err(StoreError::NameTaken.into());
    }
    app.space_changed(&space);
    Ok(space)
}

pub async fn get(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(name): Path<String>,
) -> ApiResult<Response> {
    let granted = caller.space(&app, &name).await?;
    let in_galaxy = caller.opened_galaxy(&app, &granted.space);
    let mut space = space_to(&app, &caller, granted).await?;
    space.my_galaxy_permissions =
        in_galaxy.map_or_else(Vec::new, |(_, held)| permission_names(held));
    Ok(ok(&space))
}

/// The volumes that a galaxy's space mounts, by name, for a caller who reads
/// its settings. An account's space has none, and says nothing of them.
async fn mounts_for(
    app: &App,
    caller: &Caller,
    granted: &Granted,
) -> ApiResult<Option<Vec<SpaceMount>>> {
    let space = &granted.space;
    if !matches!(space.owner, Owner::Galaxy(_))
        || !caller.holds_in(app, granted, Perm::SpaceSettingsRead)
    {
        return Ok(None);
    }
    let mut mounts = Vec::new();
    for (mount, volume) in app.store.mounts_of_space(space.id).await? {
        let volume = volume.name.parse().map_err(|e| {
            Error::new(
                ErrorCode::DeployInterrupted,
                format!(
                    "the stored name of the volume `{}` is not valid: {e}",
                    volume.id
                ),
            )
        })?;
        mounts.push(SpaceMount {
            volume,
            path: mount.path,
            read_only: mount.read_only,
        });
    }
    mounts.sort_by(|a, b| a.volume.as_str().cmp(b.volume.as_str()));
    Ok(Some(mounts))
}

/// The space as the caller sees it, with what the caller holds there. The
/// row of the request names `server.status.read`, `space.logs.read` and
/// `space.settings.read` in `also`.
pub(super) async fn space_to(app: &App, caller: &Caller, granted: Granted) -> ApiResult<Space> {
    let with_nodes = caller.holds_in(app, &granted, Perm::SpaceLogsRead);
    let mounts = mounts_for(app, caller, &granted).await?;
    // The account's, never the token's scope (D11).
    let mine = permission_names(access::space_permissions(
        &effective_subject(app, &caller.p),
        &SpaceAccess::of(&granted.space, &granted.rules),
    ));
    let mut space = space_out(
        app,
        granted.space,
        Some(caller.user_id()),
        caller.holds(Perm::ServerStatusRead),
        with_nodes,
    )
    .await?;
    space.my_permissions = mine;
    space.mounts = mounts;
    Ok(space)
}

/// `GET /spaces/{name}/params`: the declarations of the active version.
/// Values given with runs are not here; they are shown with each run.
pub async fn params(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(name): Path<String>,
) -> ApiResult<Response> {
    let granted = caller.space(&app, &name).await?;
    let declared = match granted.space.active_version_id {
        Some(id) => match app.store.version(id).await? {
            Some(v) if v.not_understood.is_some() => {
                return Err(openseat_types::Error::new(
                    openseat_types::ErrorCode::RequestInvalid,
                    format!(
                        "version {} was written by a newer release: this release cannot read \
                         its parameters",
                        v.number
                    ),
                )
                .into());
            }
            other => other.map(|v| v.params),
        },
        None => None,
    };
    Ok(ok(&declared.unwrap_or_default()))
}

pub async fn update(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(name): Path<String>,
    IfMatch(revision): IfMatch,
    Json(body): Json<UpdateSpace>,
) -> ApiResult<Response> {
    let granted = caller.space(&app, &name).await?;
    let mut space = granted.space.clone();
    let mut approval_note = None;
    if space.revision != revision {
        return Err(StoreError::Conflict.into());
    }
    if body.settings.is_some() || !body.unset.is_empty() || body.self_access.is_some() {
        refuse_without_type(&space)?;
    }
    // Everything is checked before anything is stored.
    let settings = body.apply(&space.settings)?;
    if let Some(title) = &body.title {
        check_title(title.as_deref())?;
    }
    if body.self_access.is_some() {
        let case = match space.owner {
            Owner::Galaxy(_) => SELF_ACCESS_IN_A_GALAXY,
            Owner::User(_) | Owner::Unknown => SELF_ACCESS,
        };
        caller.case(Some(&granted), case, "switch its access to its own state")?;
        caller.p.require_recent_sign_in(app.now())?;
    }
    // All or nothing (L3 of the second review, L5 of the third, M2 of the
    // fourth): the title and the self-access are stored in the same
    // transaction as the settings, on the revision the caller read, so a
    // refusal of the settings or a conflict stores nothing. Settings that
    // need a change replacing the instances, which can still fail after
    // the answer `202`, are refused while a title or a self-access is
    // given (`request.invalid`), before anything starts; the deployer
    // checks it again where a deployment in between changed the answer.
    let title = body.title.clone().filter(|title| *title != space.title);
    let with = (title.is_some() || body.self_access.is_some()).then_some(WithSettings {
        title,
        self_access: body.self_access,
    });
    let mut outcome = None;
    if settings != space.settings {
        if with.is_some()
            && app
                .deployer
                .settings_need_change(space.id, &settings)
                .await?
        {
            return Err(mixed_with_a_change(&space.name).into());
        }
        let changed = app
            .deployer
            .change_settings_with(
                space.id,
                caller.user_id(),
                settings,
                Some(space.revision),
                false,
                with.as_ref(),
            )
            .await?;
        if let SettingsOutcome::Applied(stored, note) = &changed {
            space = (**stored).clone();
            approval_note.clone_from(note);
        }
        app.space_changed(&space);
        outcome = Some(changed);
    } else if let Some(with) = &with {
        let mut next = space.clone();
        if let Some(title) = &with.title {
            next.title = title.clone();
        }
        next.updated_at = app.now();
        space = app
            .store
            .update_title_settings_and_self_access(&next, with.self_access)
            .await?;
        app.space_changed(&space);
    }
    if let Some(on) = body.self_access {
        super::attachments::self_access_changed(&app, &caller, &space, on);
    }
    match outcome {
        Some(SettingsOutcome::Change(change)) => {
            Ok(accepted(&change_out(&app, change, &space.name)))
        }
        _ => {
            let mut out = space_out(
                &app,
                space,
                Some(caller.user_id()),
                caller.holds(Perm::ServerStatusRead),
                caller.holds_in(&app, &granted, Perm::SpaceLogsRead),
            )
            .await?;
            // Stored at once with a key another person set: the owner's
            // approval was not recorded, and the answer says so (DB-31 (3)).
            out.note = approval_note;
            out.mounts = mounts_for(&app, &caller, &granted).await?;
            Ok(ok(&out))
        }
    }
}

pub async fn delete(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(name): Path<String>,
) -> ApiResult<Response> {
    let granted = caller.space(&app, &name).await?;
    let deleted = app
        .deployer
        .delete_space_as_read(granted.space.clone(), Some(caller.user_id()))
        .await?;
    app.space_changed(&granted.space);
    // Deleted; what could not be removed yet is said (C126(5)): to an
    // administrator with why, to an owner who is not one without the Hub's
    // paths (C131(7)).
    let message = if caller.holds(Perm::ServerStatusRead) {
        deleted.message
    } else {
        deleted.owner_message
    };
    Ok(match message {
        Some(message) => ok(&openseat_types::api::spaces::SpaceDeleted {
            remains: u64::try_from(deleted.waiting).unwrap_or(u64::MAX),
            message,
        }),
        None => no_content(),
    })
}
