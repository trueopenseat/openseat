//! The storage conformance suite: the contract every database
//! implementation keeps. An implementation's test calls [`run`] with a way
//! to open a fresh, empty store, and says what it does where databases may
//! differ ([`Expectations`]).
//!
//! Failures are panics, as in any test.

pub mod backends;
pub mod concurrency;
pub mod crud;
pub mod host_accounts;
pub mod images;
pub mod integrations;
pub mod mail;
pub mod members;
pub mod placement;
pub mod races;
pub mod remains;
pub mod runs;
pub mod saml;
pub mod schedules;
pub mod schema;
pub mod types;

use crate::model::{
    Address, AuthCode, AuthCodeId, Bundle, Change, ChangeKind, ChangeState, ContentSession,
    ContentSessionId, Deployment, DeploymentState, DeviceCode, DeviceCodeId, DeviceCodeState,
    Environment, EnvironmentKind, EnvironmentState, Group, LOCAL_SOURCE, ServerRole, Session,
    SessionAddress, Space, SpaceKind, Token, User, Version,
};
use crate::repo::Store;
use openseat_types::api::addresses::AddressKind;
use openseat_types::api::tokens::TokenForm;
use openseat_types::id::{
    AddressId, BundleId, ChangeId, DeploymentId, EnvironmentId, GroupId, SessionId, SpaceId,
    TokenId, UserId, VersionId,
};
use openseat_types::plan::{Plan, VersionPlan};
use openseat_types::project::Visibility;
use openseat_types::settings::SpaceSettings;
use std::future::Future;

/// What a database does with a value that some databases refuse.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Stored, and read back as written.
    Kept,
    /// Refused with [`crate::repo::StoreError::Invalid`]; nothing written.
    Refused,
}

/// Where an implementation may differ from another, it says which way it
/// goes, and the suite holds it to that.
#[derive(Clone, Copy, Debug)]
pub struct Expectations {
    /// A text that holds U+0000.
    pub nul_in_text: Outcome,
    /// A text above C39's cap in an indexed column, that does not
    /// compress ([`types::ABOVE_THE_CAP`] bytes). A text at the cap is
    /// kept by every store.
    pub long_indexed_text: Outcome,
    /// Whether several members can be not ended at once (stage 5, piece
    /// 5.2a1): on a database that several Hubs use. On a database of one
    /// Hub a join ends every other row.
    pub several_members: bool,
}

/// Runs every case, each on a store of its own.
// Each case is boxed: together their futures are larger than a test
// thread's stack in an unoptimised build.
pub async fn run<S, F, Fut>(open: F, expect: Expectations)
where
    S: Store + Clone + 'static,
    F: Fn() -> Fut,
    Fut: Future<Output = S>,
{
    Box::pin(crud::users(&open().await)).await;
    Box::pin(crud::spaces(&open().await)).await;
    Box::pin(crud::addresses(&open().await)).await;
    Box::pin(crud::content_sessions_of_addresses(&open().await)).await;
    Box::pin(crud::leases(&open().await)).await;
    Box::pin(crud::events(&open().await)).await;
    Box::pin(crud::groups_and_identities(&open().await)).await;
    Box::pin(crud::groups_of_a_source(&open().await)).await;
    Box::pin(crud::provider_records(&open().await)).await;
    Box::pin(crud::device_codes(&open().await)).await;
    Box::pin(crud::device_code_starts(&open().await)).await;
    Box::pin(crud::tokens(&open().await)).await;
    Box::pin(crud::login_attempts(&open().await)).await;
    Box::pin(crud::reserved_login_attempts(&open().await)).await;
    Box::pin(crud::sessions(&open().await)).await;
    Box::pin(crud::access_rules(&open().await)).await;
    Box::pin(crud::secrets(&open().await)).await;
    Box::pin(crud::bundles_and_deployments(&open().await)).await;
    Box::pin(crud::changes(&open().await)).await;
    Box::pin(crud::versions(&open().await)).await;
    Box::pin(crud::typeless_spaces_and_external_names(&open().await)).await;
    Box::pin(crud::foreign_bundles(&open().await)).await;
    Box::pin(crud::secrets_changed_together(&open().await)).await;
    Box::pin(runs::runs(&open().await)).await;
    Box::pin(runs::a_runs_values_are_kept(&open().await)).await;
    Box::pin(runs::outputs_and_the_pointer(&open().await)).await;
    Box::pin(runs::an_old_run_never_replaces_newer_output(&open().await)).await;
    Box::pin(runs::a_job_plan_is_stored_as_it_is(&open().await)).await;
    Box::pin(runs::pruning_runs(&open().await)).await;
    Box::pin(runs::a_cancelled_runs_output_is_not_published(
        &open().await,
    ))
    .await;
    Box::pin(runs::stray_units(&open().await)).await;
    Box::pin(runs::a_variant_publishes_only_with_its_present_values(
        &open().await,
    ))
    .await;
    Box::pin(runs::an_activation_refreshes_and_keeps_a_removed_variant(
        &open().await,
    ))
    .await;
    Box::pin(schedules::the_row_follows_the_settings(&open().await)).await;
    Box::pin(runs::a_request_passes_the_gate(&open().await)).await;
    Box::pin(runs::a_waiting_run_is_taken_once(&open().await)).await;
    Box::pin(runs::a_run_is_ended_by_its_holder_only(&open().await)).await;
    Box::pin(runs::a_run_is_changed_by_its_holder_only(&open().await)).await;
    Box::pin(runs::a_living_member_s_run_is_not_moved(&open().await)).await;
    Box::pin(runs::an_output_is_written_by_its_runs_holder_only(
        &open().await,
    ))
    .await;
    Box::pin(schedules::a_firing_moves_the_mark_once(&open().await)).await;
    Box::pin(schedules::a_firing_passes_the_gate(&open().await)).await;
    Box::pin(schedules::a_look_reads_only_the_schedules_that_are_due(
        &open().await,
    ))
    .await;
    Box::pin(schedules::each_variant_has_a_schedule_of_its_own(
        &open().await,
    ))
    .await;
    Box::pin(mail::settings_and_the_outbox_written_with_a_run_s_end(
        &open().await,
    ))
    .await;
    Box::pin(mail::a_follow_mail_has_no_run(&open().await)).await;
    Box::pin(mail::a_space_with_a_full_outbox_gets_no_more_rows(
        &open().await,
    ))
    .await;
    Box::pin(mail::hourly_counts_and_the_switch_of_a_user(&open().await)).await;
    Box::pin(mail::a_variant_has_mail_settings_of_its_own(&open().await)).await;
    Box::pin(crud::environments(&open().await)).await;
    Box::pin(integrations::integrations_and_connections(&open().await)).await;
    Box::pin(integrations::sources_and_removal(&open().await)).await;
    Box::pin(integrations::following_a_source(&open().await)).await;
    Box::pin(integrations::attachments_and_grants(&open().await)).await;
    Box::pin(integrations::what_removes_grants_and_attachments(
        &open().await,
    ))
    .await;
    Box::pin(integrations::self_access_and_approval(&open().await)).await;
    Box::pin(crud::deleting_a_space_with_all_it_owns(&open().await)).await;
    Box::pin(crud::deleting_a_user(&open().await)).await;
    Box::pin(backends::backends_and_their_states(&open().await)).await;
    Box::pin(backends::the_backend_of_a_space_version_run_and_environment(&open().await)).await;
    Box::pin(backends::assigning_what_has_no_backend(&open().await)).await;
    Box::pin(backends::one_running_rebuild(&open().await)).await;
    Box::pin(backends::deleting_what_a_rebuild_names(&open().await)).await;
    Box::pin(backends::a_move_activates_and_changes_the_backend_at_once(
        &open().await,
    ))
    .await;
    Box::pin(backends::queued_runs_follow_a_move(&open().await)).await;
    Box::pin(backends::a_rebuild_locks_a_space_as_a_request_does(
        &open().await,
    ))
    .await;
    Box::pin(backends::ending_a_rebuild_with_its_waiting_spaces(
        &open().await,
    ))
    .await;
    Box::pin(backends::the_next_rebuild_by_creation_time_and_id(
        &open().await,
    ))
    .await;
    Box::pin(crud::user_numbers_token_forms_and_sign_in_times(
        &open().await,
    ))
    .await;
    Box::pin(host_accounts::several_counts_in_one_step(&open().await)).await;
    Box::pin(host_accounts::identities_sharing_a_uid_or_a_name(
        &open().await,
    ))
    .await;
    Box::pin(concurrency::one_lease_two_holders(&open().await)).await;
    Box::pin(concurrency::one_row_two_writers(&open().await)).await;
    Box::pin(concurrency::a_retry_after_a_conflict_succeeds(
        &open().await,
    ))
    .await;
    Box::pin(concurrency::a_write_repeated_after_an_unknown_outcome(
        &open().await,
    ))
    .await;
    Box::pin(concurrency::two_deployments_to_one_space(&open().await)).await;
    Box::pin(concurrency::one_code_used_twice(&open().await)).await;
    Box::pin(concurrency::one_alias_claimed_for_many_spaces(
        &open().await,
    ))
    .await;
    Box::pin(concurrency::aliases_added_at_one_moment_stay_within_the_limit(&open().await)).await;
    Box::pin(concurrency::a_name_claimed_as_a_space_and_as_an_alias(
        &open().await,
    ))
    .await;
    Box::pin(concurrency::one_device_code_decided_and_polled_by_many(
        &open().await,
    ))
    .await;
    Box::pin(concurrency::device_codes_started_at_one_moment_stay_within_the_limit(&open().await))
        .await;
    Box::pin(concurrency::version_numbers_are_distinct_and_consecutive(
        &open().await,
    ))
    .await;
    Box::pin(concurrency::users_created_at_once_get_distinct_numbers(
        &open().await,
    ))
    .await;
    Box::pin(concurrency::no_failed_sign_in_is_lost(&open().await)).await;
    Box::pin(concurrency::attempts_at_one_moment_pass_only_while_free(
        &open().await,
    ))
    .await;
    Box::pin(concurrency::every_secret_change_raises_the_revision(
        &open().await,
    ))
    .await;
    Box::pin(concurrency::two_schedulers_one_firing(&open().await)).await;
    Box::pin(concurrency::one_external_name_claimed_by_many(
        &open().await,
    ))
    .await;
    Box::pin(concurrency::one_held_bundle_under_many_uploads(
        &open().await,
    ))
    .await;
    Box::pin(saml::waiting_requests_and_their_caps(&open().await)).await;
    Box::pin(saml::refusals_of_a_request_are_counted(&open().await)).await;
    Box::pin(saml::a_finished_sign_in_is_one_transaction(&open().await)).await;
    Box::pin(saml::one_request_and_one_assertion_finished_by_many(
        &open().await,
    ))
    .await;
    Box::pin(saml::starts_at_one_moment_stay_within_the_caps(
        &open().await,
    ))
    .await;
    Box::pin(types::values_come_back_as_written(&open().await)).await;
    Box::pin(types::every_flag_both_ways(&open().await)).await;
    Box::pin(types::names_are_ordered_by_bytes(&open().await)).await;
    Box::pin(types::a_text_with_nul(&open().await, expect.nul_in_text)).await;
    Box::pin(types::long_texts_in_indexed_columns(
        &open().await,
        expect.long_indexed_text,
    ))
    .await;
    Box::pin(mail::the_hubs_hourly_count_under_many_writers(
        &open().await,
    ))
    .await;
    Box::pin(concurrency::sign_in_failures_for_one_name_and_for_the_hub(
        &open().await,
    ))
    .await;
    Box::pin(concurrency::a_space_s_foreign_bundles_raced_at_their_limit(
        &open().await,
    ))
    .await;
    Box::pin(concurrency::version_numbers_round_after_round(
        &open().await,
    ))
    .await;
    Box::pin(races::one_deployment_at_a_time_round_after_round(
        &open().await,
    ))
    .await;
    Box::pin(races::a_device_grant_is_given_once_round_after_round(
        &open().await,
    ))
    .await;
    Box::pin(races::device_codes_from_many_networks_stay_within_every_limit(&open().await)).await;
    Box::pin(races::saml_sign_ins_from_many_networks_stay_within_every_cap(&open().await)).await;
    Box::pin(races::an_activation_and_a_change_of_settings_at_once(
        &open().await,
    ))
    .await;
    Box::pin(races::a_space_never_serves_an_output_that_is_gone(
        &open().await,
    ))
    .await;
    Box::pin(races::an_active_version_is_never_deleted(&open().await)).await;
    Box::pin(crud::a_deleted_version_is_never_made_active(&open().await)).await;
    Box::pin(runs::a_stale_activation_writes_nothing(&open().await)).await;
    Box::pin(races::a_purge_and_a_variant_coming_back_at_once(
        &open().await,
    ))
    .await;
    Box::pin(races::following_and_an_owner_attachment_at_once(
        &open().await,
    ))
    .await;
    Box::pin(races::a_grant_and_a_detach_or_a_disconnect_at_once(
        &open().await,
    ))
    .await;
    Box::pin(races::a_delete_and_an_insert_that_refers_to_it(
        &open().await,
    ))
    .await;
    Box::pin(races::replacements_of_members_at_once(&open().await)).await;
    Box::pin(races::a_removal_and_a_content_session_at_once(
        &open().await,
    ))
    .await;
    Box::pin(races::a_pruning_and_a_retry_at_once(&open().await)).await;
    Box::pin(races::a_delete_and_a_deployment_at_once(&open().await)).await;
    Box::pin(races::mail_settings_written_at_once(&open().await)).await;
    Box::pin(races::the_gate_of_a_space_s_runs_holds_among_many(
        &open().await,
    ))
    .await;
    Box::pin(races::an_activation_and_a_publication_at_once(
        &open().await,
    ))
    .await;
    Box::pin(races::one_rebuild_of_many_started_at_once(&open().await)).await;
    Box::pin(races::backends_recorded_at_once(&open().await)).await;
    Box::pin(images::container_uids_are_the_lowest_free(&open().await)).await;
    Box::pin(images::a_deleted_space_s_id_is_held_until_it_is_released(
        &open().await,
    ))
    .await;
    Box::pin(images::container_uids_allocated_at_once_are_distinct(
        &open().await,
    ))
    .await;
    Box::pin(images::one_space_allocated_at_once_gets_one_id(
        &open().await,
    ))
    .await;
    Box::pin(images::images_are_recorded_and_counted(&open().await)).await;
    Box::pin(images::images_gone_and_unused_are_forgotten(&open().await)).await;
    Box::pin(remains::a_deletion_leaves_its_rows_in_one_step(
        &open().await,
    ))
    .await;
    Box::pin(remains::a_move_writes_and_ends_its_rows_with_its_phase(
        &open().await,
    ))
    .await;
    Box::pin(members::one_member_from_join_to_leave(&open().await)).await;
    Box::pin(members::a_host_mark_above_the_signed_range(&open().await)).await;
    Box::pin(members::names_have_a_bound(&open().await)).await;
    Box::pin(members::draining_and_leaving(&open().await)).await;
    Box::pin(members::the_succession(&open().await)).await;
    Box::pin(members::leases_of_members(&open().await)).await;
    if expect.several_members {
        Box::pin(members::a_cleaning_names_the_deployments_it_failed(
            &open().await,
        ))
        .await;
        Box::pin(members::a_member_is_seen_declared_gone_and_cleaned(
            &open().await,
        ))
        .await;
        Box::pin(members::joining_beside_other_members(&open().await)).await;
    } else {
        Box::pin(members::one_hub_on_its_database(&open().await)).await;
    }
    Box::pin(placement::a_claim_adds_one(&open().await)).await;
    Box::pin(placement::the_maximum_and_a_stale_number(&open().await)).await;
    Box::pin(placement::a_new_number_for_the_same_instances(
        &open().await,
    ))
    .await;
    Box::pin(placement::the_minimum(&open().await)).await;
    Box::pin(placement::the_comparison_subtracts_and_adds_nothing(
        &open().await,
    ))
    .await;
    Box::pin(placement::a_user_s_own_instance(&open().await)).await;
    Box::pin(placement::deleting_a_space_removes_its_placement(
        &open().await,
    ))
    .await;
    Box::pin(placement::a_member_that_leaves(&open().await)).await;
    Box::pin(placement::the_succession_moves_the_places(&open().await)).await;
    if expect.several_members {
        Box::pin(placement::one_of_two_scales_down(&open().await)).await;
        Box::pin(placement::the_members_share_one_maximum(&open().await)).await;
        Box::pin(placement::a_draining_member_counts_for_no_minimum(
            &open().await,
        ))
        .await;
        Box::pin(placement::entries_of_ended_members(&open().await)).await;
    }
}

pub(crate) const T0: i64 = 1_800_000_000_000;

pub fn user(name: &str) -> User {
    User {
        id: UserId::new(),
        created_at: T0,
        updated_at: T0,
        revision: 1,
        name: name.to_owned(),
        email: None,
        role: ServerRole::Publisher,
        password_hash: Some("$argon2id$not-a-real-hash".to_owned()),
        must_change_password: false,
        otp_expires_at: None,
        disabled: false,
        mail_off: false,
        email_verified: true,
    }
}

pub fn space(name: &str, owner: &User) -> Space {
    Space {
        id: SpaceId::new(),
        created_at: T0,
        updated_at: T0,
        revision: 1,
        name: name.parse().expect("a valid space name"),
        content_type: "fastapi".to_owned(),
        kind: SpaceKind::Service,
        title: None,
        external: None,
        owner_id: owner.id,
        visibility: Visibility::Private,
        settings: SpaceSettings::default(),
        active_version_id: None,
        secrets_revision: 0,
        node_id: "node-1".to_owned(),
        backend: None,
    }
}

pub fn group(name: &str) -> Group {
    Group {
        id: GroupId::new(),
        created_at: T0,
        updated_at: T0,
        revision: 1,
        name: name.to_owned(),
        source: LOCAL_SOURCE.to_owned(),
    }
}

pub fn device_code(device_hash: &str, user_hash: &str) -> DeviceCode {
    DeviceCode {
        id: DeviceCodeId::new(),
        created_at: T0,
        updated_at: T0,
        revision: 1,
        device_code_hash: device_hash.to_owned(),
        user_code_hash: user_hash.to_owned(),
        label: "ada's laptop".to_owned(),
        client_addr: "192.0.2.7".parse().expect("an address"),
        client_net: "192.0.2.7".to_owned(),
        client_prefix: "192.0.2.0/24".to_owned(),
        scopes: vec!["read".to_owned(), "deploy".to_owned(), "run".to_owned()],
        user_id: None,
        state: DeviceCodeState::Pending,
        last_polled_at: None,
        decided_at: None,
        fresh: false,
        signed_in_at: None,
        expires_at: T0 + 600_000,
    }
}

pub fn token(owner: &User, hash: &str) -> Token {
    Token {
        id: TokenId::new(),
        created_at: T0,
        updated_at: T0,
        revision: 1,
        user_id: owner.id,
        hash: hash.to_owned(),
        scopes: vec!["read".to_owned(), "deploy".to_owned()],
        expires_at: T0 + 1000,
        last_used_at: None,
        label: "laptop".to_owned(),
        interactive: false,
        signed_in_at: None,
        form: TokenForm::Hub,
    }
}

pub fn session(owner: &User, value_hash: &str) -> Session {
    Session {
        id: SessionId::new(),
        created_at: T0,
        updated_at: T0,
        revision: 1,
        user_id: owner.id,
        value_hash: value_hash.to_owned(),
        expires_at: T0 + 1000,
        last_seen_at: T0,
        signed_in_at: Some(T0),
        not_after: None,
    }
}

/// A content session at the generated address of a space, which must be
/// stored.
pub(crate) async fn content_session<S: Store>(
    store: &S,
    from: &Session,
    of: &Space,
    value_hash: &str,
) -> ContentSession {
    let generated = generated_address(store, of).await;
    ContentSession {
        id: ContentSessionId::new(),
        created_at: T0,
        updated_at: T0,
        revision: 1,
        session_id: from.id,
        at: Some(SessionAddress {
            space_id: of.id,
            address_id: generated.id,
        }),
        value_hash: value_hash.to_owned(),
        expires_at: T0 + 1000,
    }
}

/// The address a stored space got from its name.
pub(crate) async fn generated_address<S: Store>(store: &S, of: &Space) -> Address {
    store
        .addresses_of_space(of.id)
        .await
        .expect("the addresses can be read")
        .into_iter()
        .find(|a| a.kind == AddressKind::Generated)
        .expect("a stored space has its generated address")
}

pub fn alias(of: &Space, value: &str) -> Address {
    Address {
        id: AddressId::new(),
        created_at: T0,
        updated_at: T0,
        revision: 1,
        space_id: of.id,
        kind: AddressKind::Alias,
        value: value.to_owned(),
        is_primary: false,
    }
}

pub fn domain(of: &Space, value: &str) -> Address {
    Address {
        kind: AddressKind::Domain,
        ..alias(of, value)
    }
}

pub fn auth_code(from: &Session, of: &Space, code_hash: &str) -> AuthCode {
    AuthCode {
        id: AuthCodeId::new(),
        created_at: T0,
        updated_at: T0,
        revision: 1,
        code_hash: code_hash.to_owned(),
        state_hash: "state".to_owned(),
        session_id: from.id,
        space_id: of.id,
        address_id: None,
        expires_at: T0 + 60_000,
        used_at: None,
    }
}

pub fn bundle(of: &Space, content_hash: &str) -> Bundle {
    Bundle {
        id: BundleId::new(),
        created_at: T0,
        space_id: of.id,
        content_hash: content_hash.to_owned(),
        size: 4096,
        file_count: 3,
    }
}

pub fn deployment(of: &Bundle, by: &User) -> Deployment {
    Deployment {
        id: DeploymentId::new(),
        created_at: T0,
        updated_at: T0,
        revision: 1,
        space_id: of.space_id,
        bundle_id: Some(of.id),
        foreign_bundle_id: None,
        keep_settings: false,
        user_id: by.id,
        state: DeploymentState::Queued,
        error_code: None,
        fault: None,
        version_id: None,
        finished_at: None,
        node_id: "node-1".to_owned(),
        run_id: None,
        source: None,
        trigger: openseat_types::api::deployments::DeploymentTrigger::Request,
    }
}

pub fn change(of: &Space, by: &User, kind: ChangeKind) -> Change {
    Change {
        id: ChangeId::new(),
        created_at: T0,
        updated_at: T0,
        revision: 1,
        space_id: of.id,
        user_id: by.id,
        kind,
        state: ChangeState::Pending,
        error_code: None,
        finished_at: None,
    }
}

pub fn plan() -> Plan {
    serde_json::from_value(serde_json::json!({
        "plan_version": 1,
        "slot_unit": "request",
        "environment": { "kind": "python_uv", "lockfile": "uv.lock" },
        "launch": {
            "command": ["{env}/bin/uvicorn", "app:app", "--uds", "{socket}"],
            "listen": { "kind": "unix_socket" },
            "env": { "NOTE": "żółć '); DROP TABLE versions; --" }
        },
        "readiness": {
            "kind": "http_get", "path": "/", "expect_status": [200], "interval": "1s"
        },
        "routing": { "websocket": true }
    }))
    .expect("a valid plan")
}

pub fn version(of: &Bundle) -> Version {
    Version {
        id: VersionId::new(),
        created_at: T0,
        space_id: of.space_id,
        bundle_id: of.id,
        number: 0,
        plan: VersionPlan::Service(plan()),
        plan_version: 1,
        definition_version: "1.0.0".to_owned(),
        environment_id: None,
        interpreter_version: Some("3.13.1".to_owned()),
        interpreter_path: Some("/opt/python/3.13.1/bin/python3".to_owned()),
        settings: SpaceSettings::default(),
        params: Default::default(),
        backend: None,
        image_id: None,
    }
}

pub fn environment(key: &str) -> Environment {
    Environment {
        id: EnvironmentId::new(),
        created_at: T0,
        updated_at: T0,
        revision: 1,
        key: key.to_owned(),
        kind: EnvironmentKind::PythonUv,
        private_space_id: None,
        state: EnvironmentState::Building,
        size: None,
        last_used_at: T0,
        backend: None,
        image_id: None,
    }
}
