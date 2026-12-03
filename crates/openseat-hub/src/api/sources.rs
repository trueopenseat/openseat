//! The Git source of a space, and deploying from it (stage 2b).

use super::{ApiResult, Caller};
use crate::state::App;
use openseat_store::model::{DeploymentSource, Space};
use openseat_types::api::sources::{DeployedSource, ExpectedSource};
use openseat_types::id::BundleId;
use openseat_types::{Error, ErrorCode};

pub fn deployed_source_out(source: DeploymentSource) -> DeployedSource {
    DeployedSource {
        repository: source.repository,
        git_ref: source.git_ref,
        commit: source.commit,
    }
}

/// Fetches the space's source with the caller's connection and stores it
/// as a bundle of the space.
pub async fn fetch_for_deployment(
    _app: &App,
    _caller: &Caller,
    _space: &Space,
    _expected: &ExpectedSource,
) -> ApiResult<(BundleId, DeploymentSource)> {
    Err(Error::new(ErrorCode::SourceNotSet, "not yet").into())
}
