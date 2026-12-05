//! The repositories of the second half of the Postgres store (5.1-B2).
//! Until they are written, each method answers `Unavailable("not in this
//! build")`, so that a case that reaches one fails with that text.

#![allow(clippy::too_many_arguments)]

use super::PgStore;
use crate::model::{
    AccessRule, Activated, Address, AddressAdded, Approved, AtStart, Attachment, BackendRow,
    BackendsAtStart, Bundle, Change, ChangeState, Connection, Deployment, DeploymentSource,
    DeploymentState, EndWrites, EndedRun, Firing, ForeignBundle, GoneVariant, Grant, Integration,
    KindClash, MailCount, Millis, OutboxRow, Output, Principal, ProtectionCheck, PurgedVariant,
    RebuildRow, RebuildSpaceRow, Run, ScheduleRow, SealedTokens, Secret, SecretChange, Source,
    Space, SpaceHub, SpaceMail, StrayUnit, User, Version,
};
use crate::repo::{
    AccessRepo, AddressRepo, BackendRepo, DeploymentRepo, ForeignBundleRepo, IntegrationRepo,
    MailRepo, RebuildRepo, RunRepo, ScheduleRepo, SpaceRepo, StoreError, StoreResult, VariantRepo,
};
use openseat_types::ErrorCode;
use openseat_types::api::backends::BackendState;
use openseat_types::api::integrations::ConnectionState;
use openseat_types::api::rebuilds::{RebuildSpaceState, RebuildState};
use openseat_types::api::runs::RunState;
use openseat_types::id::{
    AddressId, BundleId, ChangeId, ConnectionId, DeploymentId, ForeignBundleId, GrantId,
    IntegrationId, MailId, OutputId, RebuildId, RunId, SpaceId, UserId, VersionId,
};
use std::collections::BTreeMap;

/// The answer of every method not yet written.
fn not_in_this_build() -> StoreError {
    StoreError::Unavailable("not in this build".to_owned())
}

impl SpaceRepo for PgStore {
    async fn insert_space(&self, _space: &Space) -> StoreResult<()> {
        Err(not_in_this_build())
    }

    async fn space(&self, _id: SpaceId) -> StoreResult<Option<Space>> {
        Err(not_in_this_build())
    }

    async fn space_by_name(&self, _name: &str) -> StoreResult<Option<Space>> {
        Err(not_in_this_build())
    }

    async fn list_spaces(&self) -> StoreResult<Vec<Space>> {
        Err(not_in_this_build())
    }

    async fn update_space(&self, _space: &Space) -> StoreResult<Space> {
        Err(not_in_this_build())
    }

    async fn delete_space(&self, _id: SpaceId, _revision: i64) -> StoreResult<()> {
        Err(not_in_this_build())
    }

    async fn delete_space_cascade(&self, _id: SpaceId, _revision: i64) -> StoreResult<()> {
        Err(not_in_this_build())
    }
}

impl ForeignBundleRepo for PgStore {
    async fn put_foreign_bundle(
        &self,
        _bundle: &ForeignBundle,
        _keep: &[ForeignBundleId],
        _max: usize,
    ) -> StoreResult<Vec<ForeignBundle>> {
        Err(not_in_this_build())
    }

    async fn foreign_bundle(&self, _id: ForeignBundleId) -> StoreResult<Option<ForeignBundle>> {
        Err(not_in_this_build())
    }

    async fn held_foreign_bundles(&self, _space: SpaceId) -> StoreResult<Vec<ForeignBundle>> {
        Err(not_in_this_build())
    }

    async fn list_foreign_bundles(&self) -> StoreResult<Vec<ForeignBundle>> {
        Err(not_in_this_build())
    }

    async fn delete_foreign_bundle(&self, _id: ForeignBundleId) -> StoreResult<bool> {
        Err(not_in_this_build())
    }
}

impl AddressRepo for PgStore {
    async fn addresses_of_space(&self, _space: SpaceId) -> StoreResult<Vec<Address>> {
        Err(not_in_this_build())
    }

    async fn address(&self, _id: AddressId) -> StoreResult<Option<Address>> {
        Err(not_in_this_build())
    }

    async fn address_by_value(&self, _value: &str) -> StoreResult<Option<Address>> {
        Err(not_in_this_build())
    }

    async fn insert_address(&self, _alias: &Address, _limit: u32) -> StoreResult<AddressAdded> {
        Err(not_in_this_build())
    }

    async fn delete_address(
        &self,
        _space: SpaceId,
        _value: &str,
        _now: Millis,
    ) -> StoreResult<Option<Address>> {
        Err(not_in_this_build())
    }

    async fn set_primary_address(
        &self,
        _space: SpaceId,
        _value: &str,
        _now: Millis,
    ) -> StoreResult<Option<Address>> {
        Err(not_in_this_build())
    }
}

impl AccessRepo for PgStore {
    async fn list_access_rules(&self, _space: SpaceId) -> StoreResult<Vec<AccessRule>> {
        Err(not_in_this_build())
    }

    async fn list_access_rules_of_user(&self, _user: UserId) -> StoreResult<Vec<AccessRule>> {
        Err(not_in_this_build())
    }

    async fn put_access_rule(&self, _rule: &AccessRule) -> StoreResult<()> {
        Err(not_in_this_build())
    }

    async fn delete_access_rule(&self, _space: SpaceId, _principal: Principal) -> StoreResult<()> {
        Err(not_in_this_build())
    }

    async fn replace_access_rules(
        &self,
        _space: SpaceId,
        _rules: &[AccessRule],
    ) -> StoreResult<()> {
        Err(not_in_this_build())
    }

    async fn secret(&self, _space: SpaceId, _name: &str) -> StoreResult<Option<Secret>> {
        Err(not_in_this_build())
    }

    async fn list_secrets(&self, _space: SpaceId) -> StoreResult<Vec<Secret>> {
        Err(not_in_this_build())
    }

    async fn change_secret(
        &self,
        _space: SpaceId,
        _change: &SecretChange,
        _now: Millis,
    ) -> StoreResult<i64> {
        Err(not_in_this_build())
    }

    async fn change_secrets(
        &self,
        _space: SpaceId,
        _changes: &[SecretChange],
        _now: Millis,
    ) -> StoreResult<i64> {
        Err(not_in_this_build())
    }
}

impl DeploymentRepo for PgStore {
    async fn insert_bundle(&self, _bundle: &Bundle) -> StoreResult<()> {
        Err(not_in_this_build())
    }

    async fn bundle(&self, _id: BundleId) -> StoreResult<Option<Bundle>> {
        Err(not_in_this_build())
    }

    async fn bundle_by_hash(
        &self,
        _space: SpaceId,
        _content_hash: &str,
    ) -> StoreResult<Option<Bundle>> {
        Err(not_in_this_build())
    }

    async fn list_bundles(&self, _space: SpaceId) -> StoreResult<Vec<Bundle>> {
        Err(not_in_this_build())
    }

    async fn delete_bundle(&self, _id: BundleId) -> StoreResult<()> {
        Err(not_in_this_build())
    }

    async fn lock_space(&self, _deployment: &Deployment) -> StoreResult<()> {
        Err(not_in_this_build())
    }

    async fn deployment(&self, _id: DeploymentId) -> StoreResult<Option<Deployment>> {
        Err(not_in_this_build())
    }

    async fn list_deployments(
        &self,
        _space: SpaceId,
        _before: Option<DeploymentId>,
        _limit: u32,
    ) -> StoreResult<Vec<Deployment>> {
        Err(not_in_this_build())
    }

    async fn list_unfinished_deployments(&self) -> StoreResult<Vec<Deployment>> {
        Err(not_in_this_build())
    }

    async fn update_deployment(
        &self,
        _deployment: &Deployment,
        _expected: DeploymentState,
    ) -> StoreResult<Deployment> {
        Err(not_in_this_build())
    }

    async fn insert_change(&self, _change: &Change) -> StoreResult<()> {
        Err(not_in_this_build())
    }

    async fn change(&self, _id: ChangeId) -> StoreResult<Option<Change>> {
        Err(not_in_this_build())
    }

    async fn list_changes(
        &self,
        _space: SpaceId,
        _before: Option<ChangeId>,
        _limit: u32,
    ) -> StoreResult<Vec<Change>> {
        Err(not_in_this_build())
    }

    async fn list_unfinished_changes(&self) -> StoreResult<Vec<Change>> {
        Err(not_in_this_build())
    }

    async fn update_change(&self, _change: &Change, _expected: ChangeState) -> StoreResult<Change> {
        Err(not_in_this_build())
    }

    async fn insert_version(&self, _version: &Version) -> StoreResult<Version> {
        Err(not_in_this_build())
    }

    async fn version(&self, _id: VersionId) -> StoreResult<Option<Version>> {
        Err(not_in_this_build())
    }

    async fn version_by_number(
        &self,
        _space: SpaceId,
        _number: i64,
    ) -> StoreResult<Option<Version>> {
        Err(not_in_this_build())
    }

    async fn list_versions(&self, _space: SpaceId) -> StoreResult<Vec<Version>> {
        Err(not_in_this_build())
    }

    async fn delete_version(&self, _id: VersionId, _now: Millis) -> StoreResult<()> {
        Err(not_in_this_build())
    }
}

impl RunRepo for PgStore {
    async fn insert_run(&self, _run: &Run) -> StoreResult<()> {
        Err(not_in_this_build())
    }

    async fn run(&self, _id: RunId) -> StoreResult<Option<Run>> {
        Err(not_in_this_build())
    }

    async fn list_runs(
        &self,
        _space: SpaceId,
        _before: Option<RunId>,
        _limit: u32,
    ) -> StoreResult<Vec<Run>> {
        Err(not_in_this_build())
    }

    async fn list_unfinished_runs(&self) -> StoreResult<Vec<Run>> {
        Err(not_in_this_build())
    }

    async fn update_run(&self, _run: &Run, _expected: RunState) -> StoreResult<Run> {
        Err(not_in_this_build())
    }

    async fn prune_runs(
        &self,
        _space: SpaceId,
        _keep: u32,
        _now: Millis,
    ) -> StoreResult<Vec<RunId>> {
        Err(not_in_this_build())
    }

    async fn set_deployment_run(&self, _deployment: DeploymentId, _run: RunId) -> StoreResult<()> {
        Err(not_in_this_build())
    }

    async fn insert_output(&self, _output: &Output) -> StoreResult<()> {
        Err(not_in_this_build())
    }

    async fn output(&self, _id: OutputId) -> StoreResult<Option<Output>> {
        Err(not_in_this_build())
    }

    async fn list_outputs(&self, _space: SpaceId) -> StoreResult<Vec<Output>> {
        Err(not_in_this_build())
    }

    async fn current_output(&self, _space: SpaceId, _variant: &str) -> StoreResult<Option<Output>> {
        Err(not_in_this_build())
    }

    async fn publish_output(&self, _output: OutputId, _now: Millis) -> StoreResult<bool> {
        Err(not_in_this_build())
    }

    async fn activate_job_version(
        &self,
        _space: &Space,
        _output: Option<OutputId>,
    ) -> StoreResult<Space> {
        Err(not_in_this_build())
    }

    async fn activate_job_version_with(
        &self,
        _space: &Space,
        _output: Option<OutputId>,
        _refresh: &[Run],
    ) -> StoreResult<Activated> {
        Err(not_in_this_build())
    }

    async fn delete_output(&self, _id: OutputId) -> StoreResult<()> {
        Err(not_in_this_build())
    }

    async fn put_stray_unit(&self, _unit: &StrayUnit, _now: Millis) -> StoreResult<()> {
        Err(not_in_this_build())
    }

    async fn stray_units(&self, _space: SpaceId, _now: Millis) -> StoreResult<Vec<StrayUnit>> {
        Err(not_in_this_build())
    }

    async fn delete_stray_unit(&self, _run: RunId) -> StoreResult<()> {
        Err(not_in_this_build())
    }
}

impl IntegrationRepo for PgStore {
    async fn insert_integration(&self, _integration: &Integration) -> StoreResult<()> {
        Err(not_in_this_build())
    }

    async fn integration(&self, _id: IntegrationId) -> StoreResult<Option<Integration>> {
        Err(not_in_this_build())
    }

    async fn integration_by_name(&self, _name: &str) -> StoreResult<Option<Integration>> {
        Err(not_in_this_build())
    }

    async fn list_integrations(&self) -> StoreResult<Vec<Integration>> {
        Err(not_in_this_build())
    }

    async fn update_integration(
        &self,
        _integration: &Integration,
        _scopes_changed: bool,
        _now: Millis,
    ) -> StoreResult<Integration> {
        Err(not_in_this_build())
    }

    async fn delete_integration(&self, _id: IntegrationId) -> StoreResult<Vec<Connection>> {
        Err(not_in_this_build())
    }

    async fn count_connections(&self, _integration: IntegrationId) -> StoreResult<u64> {
        Err(not_in_this_build())
    }

    async fn connection(
        &self,
        _user: UserId,
        _integration: IntegrationId,
    ) -> StoreResult<Option<Connection>> {
        Err(not_in_this_build())
    }

    async fn connection_by_id(&self, _id: ConnectionId) -> StoreResult<Option<Connection>> {
        Err(not_in_this_build())
    }

    async fn list_connections_of_user(&self, _user: UserId) -> StoreResult<Vec<Connection>> {
        Err(not_in_this_build())
    }

    async fn list_connections(&self) -> StoreResult<Vec<Connection>> {
        Err(not_in_this_build())
    }

    async fn put_connection(&self, _connection: &Connection) -> StoreResult<Connection> {
        Err(not_in_this_build())
    }

    async fn replace_connection_tokens(
        &self,
        _id: ConnectionId,
        _generation: i64,
        _tokens: &SealedTokens,
        _now: Millis,
    ) -> StoreResult<bool> {
        Err(not_in_this_build())
    }

    async fn set_connection_state(
        &self,
        _id: ConnectionId,
        _generation: i64,
        _state: ConnectionState,
        _now: Millis,
    ) -> StoreResult<bool> {
        Err(not_in_this_build())
    }

    async fn delete_connection(
        &self,
        _user: UserId,
        _integration: IntegrationId,
    ) -> StoreResult<Option<Connection>> {
        Err(not_in_this_build())
    }

    async fn source(&self, _space: SpaceId) -> StoreResult<Option<Source>> {
        Err(not_in_this_build())
    }

    async fn put_source(&self, _source: &Source) -> StoreResult<Source> {
        Err(not_in_this_build())
    }

    async fn followed_sources(&self) -> StoreResult<Vec<Source>> {
        Err(not_in_this_build())
    }

    async fn try_followed_commit(
        &self,
        _space: SpaceId,
        _revision: i64,
        _commit: &str,
        _now: Millis,
    ) -> StoreResult<Option<Source>> {
        Err(not_in_this_build())
    }

    async fn undo_followed_try(
        &self,
        _space: SpaceId,
        _tried: &crate::model::Source,
        _before: &crate::model::Source,
        _now: Millis,
    ) -> StoreResult<bool> {
        Err(not_in_this_build())
    }

    async fn note_tried_commit(
        &self,
        _space: SpaceId,
        _commit: &str,
        _now: Millis,
    ) -> StoreResult<()> {
        Err(not_in_this_build())
    }

    async fn give_up_tried_commit(
        &self,
        _space: SpaceId,
        _commit: &str,
        _now: Millis,
    ) -> StoreResult<bool> {
        Err(not_in_this_build())
    }

    async fn stop_following(
        &self,
        _space: SpaceId,
        _revision: Option<i64>,
        _reason: openseat_types::api::sources::FollowStop,
        _now: Millis,
    ) -> StoreResult<Option<Source>> {
        Err(not_in_this_build())
    }

    async fn record_sign_in(&self, _user: UserId, _at: Millis) -> StoreResult<()> {
        Err(not_in_this_build())
    }

    async fn last_sign_in(&self, _user: UserId) -> StoreResult<Option<Millis>> {
        Err(not_in_this_build())
    }

    async fn delete_source(&self, _space: SpaceId) -> StoreResult<bool> {
        Err(not_in_this_build())
    }

    async fn set_deployment_source(
        &self,
        _deployment: DeploymentId,
        _source: &DeploymentSource,
    ) -> StoreResult<()> {
        Err(not_in_this_build())
    }

    async fn deployment_source(
        &self,
        _deployment: DeploymentId,
    ) -> StoreResult<Option<DeploymentSource>> {
        Err(not_in_this_build())
    }

    async fn version_trigger(
        &self,
        _version: VersionId,
    ) -> StoreResult<openseat_types::api::deployments::DeploymentTrigger> {
        Err(not_in_this_build())
    }

    async fn version_source(&self, _version: VersionId) -> StoreResult<Option<DeploymentSource>> {
        Err(not_in_this_build())
    }

    async fn attachments(&self, _space: SpaceId) -> StoreResult<Vec<Attachment>> {
        Err(not_in_this_build())
    }

    async fn attachment(
        &self,
        _space: SpaceId,
        _integration: IntegrationId,
    ) -> StoreResult<Option<Attachment>> {
        Err(not_in_this_build())
    }

    async fn put_attachment(&self, _attachment: &Attachment) -> StoreResult<()> {
        Err(not_in_this_build())
    }

    async fn delete_attachment(
        &self,
        _space: SpaceId,
        _integration: IntegrationId,
    ) -> StoreResult<bool> {
        Err(not_in_this_build())
    }

    async fn owner_changed(&self, _space: SpaceId) -> StoreResult<()> {
        Err(not_in_this_build())
    }

    async fn grant(
        &self,
        _user: UserId,
        _space: SpaceId,
        _integration: IntegrationId,
    ) -> StoreResult<Option<Grant>> {
        Err(not_in_this_build())
    }

    async fn grant_by_id(&self, _id: GrantId) -> StoreResult<Option<Grant>> {
        Err(not_in_this_build())
    }

    async fn grants_of_user(&self, _user: UserId) -> StoreResult<Vec<Grant>> {
        Err(not_in_this_build())
    }

    async fn put_grant(&self, _grant: &Grant) -> StoreResult<()> {
        Err(not_in_this_build())
    }

    async fn delete_grant(&self, _id: GrantId) -> StoreResult<Option<Grant>> {
        Err(not_in_this_build())
    }

    async fn touch_grant(&self, _id: GrantId, _now: Millis) -> StoreResult<()> {
        Err(not_in_this_build())
    }

    async fn space_hub(&self, _space: SpaceId) -> StoreResult<SpaceHub> {
        Err(not_in_this_build())
    }

    async fn set_self_access(&self, _space: SpaceId, _on: bool, _now: Millis) -> StoreResult<()> {
        Err(not_in_this_build())
    }

    async fn update_title_settings_and_self_access(
        &self,
        _space: &Space,
        _self_access: Option<bool>,
    ) -> StoreResult<Space> {
        Err(not_in_this_build())
    }

    async fn set_approved(
        &self,
        _space: SpaceId,
        _approved: &Approved,
        _now: Millis,
    ) -> StoreResult<()> {
        Err(not_in_this_build())
    }

    async fn list_all_secrets(&self) -> StoreResult<Vec<Secret>> {
        Err(not_in_this_build())
    }

    async fn reseal_secret(
        &self,
        _space: SpaceId,
        _name: &str,
        _old_key_id: &str,
        _key_id: &str,
        _ciphertext: &[u8],
    ) -> StoreResult<bool> {
        Err(not_in_this_build())
    }

    async fn reseal_integration_secret(
        &self,
        _id: IntegrationId,
        _old_key_id: &str,
        _key_id: &str,
        _ciphertext: &[u8],
    ) -> StoreResult<bool> {
        Err(not_in_this_build())
    }

    async fn reseal_connection(
        &self,
        _id: ConnectionId,
        _generation: i64,
        _tokens: &SealedTokens,
    ) -> StoreResult<bool> {
        Err(not_in_this_build())
    }
}

impl ScheduleRepo for PgStore {
    async fn variant_schedule(
        &self,
        _space: SpaceId,
        _variant: &str,
    ) -> StoreResult<Option<ScheduleRow>> {
        Err(not_in_this_build())
    }

    async fn space_schedules(&self, _space: SpaceId) -> StoreResult<Vec<ScheduleRow>> {
        Err(not_in_this_build())
    }

    async fn list_schedules(&self) -> StoreResult<Vec<ScheduleRow>> {
        Err(not_in_this_build())
    }

    async fn due_schedules(
        &self,
        _now: Millis,
        _mark_above: Millis,
    ) -> StoreResult<Vec<ScheduleRow>> {
        Err(not_in_this_build())
    }

    async fn set_schedule_next(
        &self,
        _space: SpaceId,
        _variant: &str,
        _revision: i64,
        _next_at: Millis,
    ) -> StoreResult<bool> {
        Err(not_in_this_build())
    }

    async fn forget_schedule_nexts(&self) -> StoreResult<()> {
        Err(not_in_this_build())
    }

    async fn set_schedule_paused(
        &self,
        _space: SpaceId,
        _variant: &str,
        _paused: bool,
        _now: Millis,
    ) -> StoreResult<Option<ScheduleRow>> {
        Err(not_in_this_build())
    }

    async fn fire_schedule(
        &self,
        _space: SpaceId,
        _firing: &Firing,
        _run: Option<&Run>,
        _now: Millis,
    ) -> StoreResult<bool> {
        Err(not_in_this_build())
    }

    async fn reset_schedule_mark(
        &self,
        _space: SpaceId,
        _variant: &str,
        _expected: Millis,
        _now: Millis,
    ) -> StoreResult<bool> {
        Err(not_in_this_build())
    }
}

impl MailRepo for PgStore {
    async fn variant_mail_settings(
        &self,
        _space: SpaceId,
        _variant: &str,
    ) -> StoreResult<Option<SpaceMail>> {
        Err(not_in_this_build())
    }

    async fn put_mail_settings(
        &self,
        _settings: &SpaceMail,
        _expected: i64,
    ) -> StoreResult<Option<SpaceMail>> {
        Err(not_in_this_build())
    }

    async fn end_run(
        &self,
        _run: &Run,
        _expected: RunState,
        _writes: &EndWrites,
    ) -> StoreResult<EndedRun> {
        Err(not_in_this_build())
    }

    async fn enqueue_follow_mail(
        &self,
        _space: SpaceId,
        _owner: UserId,
        _commit: &str,
        _reason: ErrorCode,
        _deployment: Option<DeploymentId>,
        _now: Millis,
    ) -> StoreResult<()> {
        Err(not_in_this_build())
    }

    async fn due_mail(&self, _now: Millis, _limit: u32) -> StoreResult<Vec<OutboxRow>> {
        Err(not_in_this_build())
    }

    async fn mail_of_run(&self, _run: RunId) -> StoreResult<Vec<OutboxRow>> {
        Err(not_in_this_build())
    }

    async fn mark_mail_done(
        &self,
        _run: RunId,
        _done: &[String],
        _given_up: i64,
    ) -> StoreResult<()> {
        Err(not_in_this_build())
    }

    async fn delete_mail(&self, _ids: &[MailId]) -> StoreResult<()> {
        Err(not_in_this_build())
    }

    async fn postpone_mail(
        &self,
        _ids: &[MailId],
        _attempts: i64,
        _next_attempt_at: Millis,
        _done: &[String],
        _given_up: i64,
    ) -> StoreResult<()> {
        Err(not_in_this_build())
    }

    async fn mail_count(&self, _space: Option<SpaceId>, _hour: Millis) -> StoreResult<MailCount> {
        Err(not_in_this_build())
    }

    async fn add_mail_count(
        &self,
        _space: Option<SpaceId>,
        _hour: Millis,
        _add: MailCount,
    ) -> StoreResult<MailCount> {
        Err(not_in_this_build())
    }

    async fn delete_mail_counts_before(&self, _hour: Millis) -> StoreResult<u64> {
        Err(not_in_this_build())
    }

    async fn set_mail_off(&self, _user: UserId, _off: bool, _now: Millis) -> StoreResult<User> {
        Err(not_in_this_build())
    }
}

impl VariantRepo for PgStore {
    async fn gone_variants(&self, _space: SpaceId) -> StoreResult<Vec<GoneVariant>> {
        Err(not_in_this_build())
    }

    async fn purge_gone_variants(&self, _now: Millis) -> StoreResult<Vec<PurgedVariant>> {
        Err(not_in_this_build())
    }
}

impl BackendRepo for PgStore {
    async fn sync_backends(
        &self,
        _configured: &[(String, String)],
        _now: Millis,
    ) -> StoreResult<Vec<KindClash>> {
        Err(not_in_this_build())
    }

    async fn backends(&self) -> StoreResult<Vec<BackendRow>> {
        Err(not_in_this_build())
    }

    async fn backend_state(&self, _name: &str) -> StoreResult<Option<BackendState>> {
        Err(not_in_this_build())
    }

    async fn set_backend_state(
        &self,
        _name: &str,
        _state: BackendState,
        _by: Option<UserId>,
        _now: Millis,
    ) -> StoreResult<BackendRow> {
        Err(not_in_this_build())
    }

    async fn unassigned(&self) -> StoreResult<u64> {
        Err(not_in_this_build())
    }

    async fn record_backends_at_start(&self, _start: BackendsAtStart<'_>) -> StoreResult<AtStart> {
        Err(not_in_this_build())
    }

    async fn assign_before_first_start(
        &self,
        _name: &str,
        _by: Option<&str>,
        _now: Millis,
    ) -> StoreResult<Option<u64>> {
        Err(not_in_this_build())
    }

    async fn assign_unassigned(&self, _name: &str, _now: Millis) -> StoreResult<u64> {
        Err(not_in_this_build())
    }

    async fn space_backend(&self, _space: SpaceId) -> StoreResult<Option<String>> {
        Err(not_in_this_build())
    }

    async fn version_backend(&self, _version: VersionId) -> StoreResult<Option<String>> {
        Err(not_in_this_build())
    }

    async fn run_backend(&self, _run: RunId) -> StoreResult<Option<String>> {
        Err(not_in_this_build())
    }

    async fn environment_backend(&self, _key: &str) -> StoreResult<Option<String>> {
        Err(not_in_this_build())
    }

    async fn record_space_backend(&self, _space: SpaceId, _name: &str) -> StoreResult<String> {
        Err(not_in_this_build())
    }

    async fn set_space_backend(&self, _space: SpaceId, _from: &str, _to: &str) -> StoreResult<()> {
        Err(not_in_this_build())
    }

    async fn update_space_moved(
        &self,
        _space: &Space,
        _from: &str,
        _to: &str,
    ) -> StoreResult<Space> {
        Err(not_in_this_build())
    }

    async fn spaces_on(&self, _name: &str) -> StoreResult<Vec<SpaceId>> {
        Err(not_in_this_build())
    }

    async fn space_counts(&self) -> StoreResult<BTreeMap<String, u64>> {
        Err(not_in_this_build())
    }

    async fn record_protections(&self, _check: &ProtectionCheck) -> StoreResult<()> {
        Err(not_in_this_build())
    }

    async fn protections(&self, _name: &str) -> StoreResult<Option<ProtectionCheck>> {
        Err(not_in_this_build())
    }
}

impl RebuildRepo for PgStore {
    async fn insert_rebuild(
        &self,
        _rebuild: &RebuildRow,
        _spaces: &[RebuildSpaceRow],
    ) -> StoreResult<bool> {
        Err(not_in_this_build())
    }

    async fn rebuild(
        &self,
        _id: RebuildId,
    ) -> StoreResult<Option<(RebuildRow, Vec<RebuildSpaceRow>)>> {
        Err(not_in_this_build())
    }

    async fn running_rebuild(&self) -> StoreResult<Option<(RebuildRow, Vec<RebuildSpaceRow>)>> {
        Err(not_in_this_build())
    }

    async fn update_rebuild_space(&self, _row: &RebuildSpaceRow, _now: Millis) -> StoreResult<()> {
        Err(not_in_this_build())
    }

    async fn finish_rebuild(
        &self,
        _id: RebuildId,
        _state: RebuildState,
        _now: Millis,
    ) -> StoreResult<RebuildRow> {
        Err(not_in_this_build())
    }

    async fn end_rebuild(
        &self,
        _id: RebuildId,
        _state: RebuildState,
        _waiting: RebuildSpaceState,
        _reason: &str,
        _now: Millis,
    ) -> StoreResult<(RebuildRow, Vec<RebuildSpaceRow>)> {
        Err(not_in_this_build())
    }

    async fn unsettled_rebuilds(&self) -> StoreResult<Vec<(RebuildRow, Vec<RebuildSpaceRow>)>> {
        Err(not_in_this_build())
    }

    async fn next_rebuild(&self, _rebuild: &RebuildRow) -> StoreResult<Option<RebuildRow>> {
        Err(not_in_this_build())
    }
}
