//! The addresses of a space: the one made from its name, its aliases, and
//! its custom domains.

use super::changes::change_out;
use super::{ApiResult, Caller, Json, Role, accepted, created, invalid, no_content, ok, space_for};
use crate::state::App;
use axum::extract::{Path, State};
use axum::response::Response;
use openseat_store::model;
use openseat_store::repo::AddressRepo;
use openseat_types::api::addresses::{AddAddress, Address, AddressKind};
use openseat_types::api::meta::ContentMode;
use openseat_types::api::tokens::Needed;
use openseat_types::domain::{DomainName, Policy};
use openseat_types::id::SpaceName;
use std::sync::Arc;

fn address_out(app: &App, address: &model::Address) -> Address {
    Address {
        value: address.value.to_string(),
        kind: address.kind,
        unknown_kind: None,
        primary: address.is_primary,
        url: app.deployer.address_url(address),
        // Worked out from the certificates read at start; not stored.
        certificate: (address.kind == AddressKind::Domain)
            .then(|| app.resolver.domains.can_serve(&address.value)),
    }
}

/// The value of an address in a path: a name by the rule for space names,
/// or a custom domain, which has a dot.
fn any_value_of(text: &str) -> ApiResult<String> {
    if text.contains('.') {
        return text
            .parse::<DomainName>()
            .map(|name| name.to_string())
            .map_err(|e| invalid(e.0));
    }
    value_of(text).map(|name| name.to_string())
}

/// The rules a custom domain is checked against, from the configuration.
fn policy(app: &App) -> Policy<'_> {
    let content = &app.config.content;
    Policy {
        setting: &content.custom_domains,
        reserved_labels: &content.reserved_labels,
        hub_host: &app.config.server.hub_host,
        content_domain: content
            .domain
            .as_deref()
            .filter(|_| content.mode == ContentMode::Subdomain),
        content_host: content
            .host
            .as_deref()
            .filter(|_| content.mode == ContentMode::Host),
    }
}

/// An address is a name by the rule for space names. Anything else in
/// its place is refused before it is looked up or stored.
fn value_of(text: &str) -> ApiResult<SpaceName> {
    text.parse().map_err(|_| {
        invalid(format!(
            "`{}` cannot be an address: an address follows the rule for space names (lower-case \
             letters, digits and `-`, beginning with a letter).",
            text.chars().take(80).collect::<String>()
        ))
    })
}

pub async fn list(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(name): Path<String>,
) -> ApiResult<Response> {
    // A read: the scope `read` is enough, so that the dashboard's token, which
    // answers every read the person's role allows (design §4), can show them.
    let granted = space_for(&app, &caller.p, &name, Role::Owner, Needed::Read).await?;
    let mut listed = app.deployer.addresses(granted.space.id).await?;
    // The one made from the name first, then the aliases, then the
    // domains, each by value.
    let rank = |kind: AddressKind| match kind {
        AddressKind::Generated => 0,
        AddressKind::Alias => 1,
        AddressKind::Domain => 2,
        AddressKind::Unknown => 3,
    };
    listed.sort_by(|a, b| (rank(a.kind), a.value.as_str()).cmp(&(rank(b.kind), b.value.as_str())));
    let out: Vec<Address> = listed.iter().map(|a| address_out(&app, a)).collect();
    Ok(ok(&out))
}

pub async fn add(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(name): Path<String>,
    Json(body): Json<AddAddress>,
) -> ApiResult<Response> {
    let granted = space_for(&app, &caller.p, &name, Role::Owner, Needed::Deploy).await?;
    if body.kind == Some(AddressKind::Domain) {
        return add_domain(&app, &caller, &granted.space, &body.value).await;
    }
    if let Some(kind) = body.kind.filter(|kind| *kind != AddressKind::Alias) {
        return Err(invalid(format!(
            "an address of kind `{}` cannot be added; add an `alias` or a `domain`",
            kind.as_str()
        )));
    }
    let value = value_of(&body.value)?;
    let added = app
        .deployer
        .add_alias(granted.space.id, caller.user_id(), &value)
        .await?;
    // It serves from this moment, not after the resolver's few seconds.
    app.address_changed(&granted.space, value.as_str());
    Ok(created(&address_out(&app, &added)))
}

/// Attaches a custom domain. In `host` mode the space is no longer served
/// on the content host once it has one, so the first domain becomes its
/// primary address; the answer comes when that change has ended.
async fn add_domain(
    app: &App,
    caller: &Caller,
    space: &model::Space,
    text: &str,
) -> ApiResult<Response> {
    let is_admin = caller.require_admin().is_ok();
    let domain = policy(app).check(text, is_admin)?;
    // The dashboard's host is reserved: a Hub that holds it as an address
    // refuses to start.
    if app.config.dashboard.served_host() == Some(domain.as_str()) {
        return Err(invalid(format!(
            "`{domain}` is the dashboard's host (`dashboard.host`) and cannot be attached to a space."
        )));
    }
    let before = app.deployer.addresses(space.id).await?;
    let first_in_host_mode = app.config.content.mode == ContentMode::Host
        && !before.iter().any(|a| a.kind == AddressKind::Domain);
    let (added, change) = app
        .deployer
        .add_domain(space.id, caller.user_id(), &domain, first_in_host_mode)
        .await?;
    app.address_changed(space, domain.as_str());
    // From now on the content host does not serve the space: what is open
    // through its addresses there ends, as for a removed address.
    if first_in_host_mode {
        for address in before.iter().filter(|a| a.kind != AddressKind::Domain) {
            app.open_addresses.close(address.id);
        }
    }
    let Some(change) = change else {
        return Ok(created(&address_out(app, &added)));
    };
    // The change stores the primary address once an instance that was
    // told it is ready; a failed change leaves the domain attached.
    let _ = app.deployer.wait_change(change.id).await;
    app.address_changed(space, domain.as_str());
    let now = app
        .store
        .address_by_value(domain.as_str())
        .await?
        .unwrap_or(added);
    Ok(created(&address_out(app, &now)))
}

pub async fn remove(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path((name, value)): Path<(String, String)>,
) -> ApiResult<Response> {
    let granted = space_for(&app, &caller.p, &name, Role::Owner, Needed::Deploy).await?;
    let value = any_value_of(&value)?;
    let before = app
        .store
        .address_by_value(&value)
        .await?
        .filter(|address| address.space_id == granted.space.id);
    let removed = app
        .deployer
        .remove_address(granted.space.id, caller.user_id(), &value)
        .await;
    // In `host` mode, once the last domain is gone the space is served on
    // the content host again. Its addresses there are opened before what
    // is cached is dropped: until then the proxy still refuses them, so
    // nothing that arrives in between meets a closed address.
    if removed.is_ok()
        && let Some(address) = &before
        && address.kind == AddressKind::Domain
        && app.config.content.mode == ContentMode::Host
    {
        let left = app
            .deployer
            .addresses(granted.space.id)
            .await
            .unwrap_or_default();
        if !left.is_empty() && !left.iter().any(|a| a.kind == AddressKind::Domain) {
            for address in &left {
                app.open_addresses.reopen(address.id);
            }
        }
    }
    // Whatever the answer, what is cached about the address is dropped:
    // a removed alias or domain stops serving at once.
    app.address_changed(&granted.space, &value);
    removed?;
    // What is open through the alias ends with it: from now on the
    // address is not this space's, and may be another's tomorrow.
    if let Some(address) = before {
        app.open_addresses.close(address.id);
    }
    Ok(no_content())
}

pub async fn set_primary(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path((name, value)): Path<(String, String)>,
) -> ApiResult<Response> {
    let granted = space_for(&app, &caller.p, &name, Role::Owner, Needed::Deploy).await?;
    let value = any_value_of(&value)?;
    let change = app
        .deployer
        .set_primary_address(granted.space.id, caller.user_id(), &value)
        .await?;
    Ok(accepted(&change_out(&app, change, &granted.space.name)))
}
