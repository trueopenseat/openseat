//! The addresses of a space: the one made from its name, and its aliases.

use super::changes::change_out;
use super::{ApiResult, Caller, Json, Role, accepted, created, invalid, no_content, ok, space_for};
use crate::state::App;
use axum::extract::{Path, State};
use axum::response::Response;
use openseat_store::model;
use openseat_store::repo::AddressRepo;
use openseat_types::api::addresses::{AddAddress, Address, AddressKind};
use openseat_types::api::tokens::Needed;
use openseat_types::id::SpaceName;
use std::sync::Arc;

fn address_out(app: &App, address: &model::Address) -> Address {
    Address {
        value: address.value.to_string(),
        kind: address.kind,
        primary: address.is_primary,
        url: app.deployer.address_url(address),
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
    let granted = space_for(&app, &caller.p, &name, Role::Owner, Needed::Deploy).await?;
    let mut listed = app.deployer.addresses(granted.space.id).await?;
    // The one made from the name first, then the aliases by value.
    listed.sort_by(|a, b| {
        (a.kind != AddressKind::Generated, a.value.as_str())
            .cmp(&(b.kind != AddressKind::Generated, b.value.as_str()))
    });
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
    let value = value_of(&body.value)?;
    let added = app
        .deployer
        .add_alias(granted.space.id, caller.user_id(), &value)
        .await?;
    // It serves from this moment, not after the resolver's few seconds.
    app.address_changed(&granted.space, value.as_str());
    Ok(created(&address_out(&app, &added)))
}

pub async fn remove(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path((name, value)): Path<(String, String)>,
) -> ApiResult<Response> {
    let granted = space_for(&app, &caller.p, &name, Role::Owner, Needed::Deploy).await?;
    let value = value_of(&value)?;
    let before = app
        .store
        .address_by_value(value.as_str())
        .await?
        .filter(|address| address.space_id == granted.space.id);
    let removed = app
        .deployer
        .remove_alias(granted.space.id, caller.user_id(), &value)
        .await;
    // Whatever the answer, what is cached about the address is dropped:
    // a removed alias stops serving at once.
    app.address_changed(&granted.space, value.as_str());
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
    let value = value_of(&value)?;
    let change = app
        .deployer
        .set_primary_address(granted.space.id, caller.user_id(), &value)
        .await?;
    Ok(accepted(&change_out(&app, change, &granted.space.name)))
}
