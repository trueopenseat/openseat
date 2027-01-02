//! The storage conformance suite: the contract every database
//! implementation keeps. An implementation's test calls [`run`] with a way
//! to open a fresh, empty store, and says what it does where databases may
//! differ ([`Expectations`]).
//!
//! Failures are panics, as in any test.

pub mod backends;
pub mod cargo_caches;
pub mod claims;
pub mod concurrency;
pub mod crud;
#[cfg(feature = "testing")]
pub mod galaxies;
pub mod generated;
pub mod hooks;
pub mod host_accounts;
pub mod images;
pub mod integrations;
pub mod mail;
pub mod members;
pub mod notify;
pub mod placement;
pub mod races;
pub mod remains;
pub mod remote;
pub mod roles;
pub mod runs;
pub mod saml;
pub mod schedules;
pub mod schema;
pub mod types;
pub mod volumes;

use crate::model::{
    Address, AuthCode, AuthCodeId, Bundle, Change, ChangeKind, ChangeState, ContentSession,
    ContentSessionId, Deployment, DeploymentState, DeviceCode, DeviceCodeId, DeviceCodeState,
    Environment, EnvironmentKind, EnvironmentState, Galaxy, GalaxyMember, Group, LOCAL_SOURCE,
    Owner, Principal, ServerRole, Session, SessionAddress, Space, SpaceKind, Token, User, Version,
};
use crate::repo::Store;
use openseat_types::api::addresses::AddressKind;
use openseat_types::api::tokens::TokenForm;
use openseat_types::id::{
    AddressId, BundleId, ChangeId, DeploymentId, EnvironmentId, GalaxyId, GalaxyMemberId, GroupId,
    SessionId, SpaceId, TokenId, UserId, VersionId,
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

/// The events of a move of the space.
pub fn move_events(space: SpaceId) -> crate::model::MoveEvents {
    let of = |kind: &str| openseat_types::event::Event::new(kind, T0).space(space);
    crate::model::MoveEvents {
        moved: of("space.owner_changed"),
        suspended: of("notify.suspended"),
    }
}

/// Boxes a case's future, made in this function's frame.
#[inline(never)]
fn boxed<'a, S, C, Fut>(case: C, store: &'a S) -> std::pin::Pin<Box<Fut>>
where
    C: FnOnce(&'a S) -> Fut,
    Fut: Future<Output = ()> + 'a,
{
    Box::pin(case(store))
}

/// The cases of volumes and mounts, for [`run`]. They have a function of
/// their own, because `run`'s frame grows with every case it names and has
/// little left of a test thread's stack.
async fn run_volumes<S, F, Fut>(open: &F)
where
    S: Store + Clone + 'static,
    F: Fn() -> Fut,
    Fut: Future<Output = S>,
{
    boxed(races::two_writers_at_once_are_one, &open().await).await;
    boxed(races::a_volume_deleted_while_it_is_mounted, &open().await).await;
    boxed(races::quotas_together_never_pass_the_bound, &open().await).await;
    boxed(races::volumes_made_at_once_share_no_group, &open().await).await;
    boxed(
        volumes::a_volume_goes_only_through_its_states,
        &open().await,
    )
    .await;
    boxed(volumes::a_newer_measure_of_a_volume_stays, &open().await).await;
    boxed(volumes::a_volume_is_held_for_its_time, &open().await).await;
    boxed(volumes::a_volume_is_stored_as_it_was_asked, &open().await).await;
    boxed(volumes::bounds_and_room_hold, &open().await).await;
    boxed(
        volumes::a_group_and_a_project_are_of_one_volume,
        &open().await,
    )
    .await;
    boxed(volumes::one_writer_unless_they_are_shared, &open().await).await;
    boxed(
        volumes::a_mount_needs_its_galaxy_and_its_backend,
        &open().await,
    )
    .await;
    boxed(
        volumes::a_space_has_eight_mounts_at_paths_of_their_own,
        &open().await,
    )
    .await;
    boxed(volumes::a_volume_in_use_stays, &open().await).await;
    boxed(
        volumes::a_mount_that_ends_leaves_its_former_user,
        &open().await,
    )
    .await;
    boxed(volumes::a_former_user_is_forgotten_once, &open().await).await;
    boxed(
        volumes::a_former_writer_keeps_the_next_one_out,
        &open().await,
    )
    .await;
    boxed(
        volumes::every_mount_of_a_space_leaves_its_row,
        &open().await,
    )
    .await;
    boxed(volumes::a_hard_quota_is_never_over, &open().await).await;
    boxed(
        races::sharing_turned_off_under_a_second_writer,
        &open().await,
    )
    .await;
    boxed(
        races::a_volume_restored_at_the_end_of_its_hold,
        &open().await,
    )
    .await;
    boxed(races::a_mount_under_a_move_of_its_space, &open().await).await;
    boxed(races::a_mount_under_a_change_of_the_backend, &open().await).await;
    boxed(
        volumes::a_volume_is_made_with_the_ids_of_its_kind,
        &open().await,
    )
    .await;
    boxed(
        volumes::a_space_with_work_under_way_gets_no_mount,
        &open().await,
    )
    .await;
}

/// The cases of reading and writing most kinds of row, for [`run`]: apart
/// for the reason of [`run_volumes`].
async fn run_rows<S, F, Fut>(open: &F)
where
    S: Store + Clone + 'static,
    F: Fn() -> Fut,
    Fut: Future<Output = S>,
{
    boxed(crud::groups_and_identities, &open().await).await;
    boxed(crud::groups_of_a_source, &open().await).await;
    boxed(crud::the_last_identity_takes_its_groups, &open().await).await;
    boxed(crud::provider_records, &open().await).await;
    boxed(crud::device_codes, &open().await).await;
    boxed(crud::device_code_starts, &open().await).await;
    boxed(crud::tokens, &open().await).await;
    boxed(crud::login_attempts, &open().await).await;
    boxed(crud::reserved_login_attempts, &open().await).await;
    boxed(crud::sessions, &open().await).await;
    boxed(crud::dashboard_tokens, &open().await).await;
    boxed(crud::reviews, &open().await).await;
    boxed(crud::access_rules, &open().await).await;
    boxed(crud::secrets, &open().await).await;
    boxed(crud::bundles_and_deployments, &open().await).await;
    boxed(crud::changes, &open().await).await;
    boxed(crud::versions, &open().await).await;
    boxed(crud::serving_uploaded, &open().await).await;
    boxed(crud::served_trees, &open().await).await;
    boxed(crud::typeless_spaces_and_external_names, &open().await).await;
    boxed(crud::foreign_bundles, &open().await).await;
    boxed(crud::secrets_changed_together, &open().await).await;
    boxed(generated::a_generated_value_is_stored_once, &open().await).await;
    boxed(generated::a_value_made_at_once_is_one, &open().await).await;
    boxed(
        cargo_caches::a_generation_starts_at_zero_and_only_grows,
        &open().await,
    )
    .await;
    boxed(
        races::two_clearings_at_once_give_two_generations,
        &open().await,
    )
    .await;
}

/// Runs every case, each on a store of its own.
// Each case is boxed: together their futures are larger than a test
// thread's stack in an unoptimised build. `boxed` makes the future in a
// frame of its own: made here, each would keep its place in this
// function's frame, and the frame alone was 1.6 MiB of a test thread's
// 2 MiB.
pub async fn run<S, F, Fut>(open: F, expect: Expectations)
where
    S: Store + Clone + 'static,
    F: Fn() -> Fut,
    Fut: Future<Output = S>,
{
    boxed(crud::users, &open().await).await;
    boxed(crud::spaces, &open().await).await;
    boxed(
        crud::a_write_of_a_space_gives_it_to_no_galaxy,
        &open().await,
    )
    .await;
    boxed(crud::addresses, &open().await).await;
    boxed(crud::content_sessions_of_addresses, &open().await).await;
    boxed(crud::leases, &open().await).await;
    boxed(crud::events, &open().await).await;
    boxed(
        roles::the_six_seeded_roles_read_as_the_seeded_sets,
        &open().await,
    )
    .await;
    boxed(
        roles::a_role_is_made_changed_and_deleted_and_each_write_moves_the_access_revision_once,
        &open().await,
    )
    .await;
    boxed(roles::a_kind_holds_sixty_four_roles_at_most, &open().await).await;
    boxed(roles::names_are_unique_within_a_kind, &open().await).await;
    boxed(
        roles::a_locked_or_seeded_role_keeps_what_the_design_fixes,
        &open().await,
    )
    .await;
    boxed(
        roles::references_between_roles_must_exist_and_hold_them_back,
        &open().await,
    )
    .await;
    boxed(roles::a_role_has_the_shape_of_the_design, &open().await).await;
    boxed(
        roles::a_custom_key_is_given_to_an_account_and_a_rule_and_read_back,
        &open().await,
    )
    .await;
    boxed(
        roles::a_custom_key_that_names_no_role_is_refused,
        &open().await,
    )
    .await;
    boxed(
        roles::a_group_holds_one_server_role_given_on_the_revisions_read,
        &open().await,
    )
    .await;
    boxed(
        roles::a_group_s_row_members_and_role_are_written_together,
        &open().await,
    )
    .await;
    boxed(
        races::two_roles_made_at_once_at_the_limit_leave_sixty_four,
        &open().await,
    )
    .await;
    boxed(
        races::a_role_deleted_while_a_group_is_given_it_leaves_no_group_naming_it,
        &open().await,
    )
    .await;
    boxed(
        races::a_role_deleted_while_it_is_given_leaves_nothing_naming_it,
        &open().await,
    )
    .await;
    boxed(
        roles::deleting_a_role_revokes_the_tokens_that_name_it,
        &open().await,
    )
    .await;
    boxed(roles::a_refused_delete_revokes_nothing, &open().await).await;
    boxed(
        roles::a_delete_with_a_replacement_revokes_too,
        &open().await,
    )
    .await;
    boxed(
        roles::the_tokens_of_a_role_are_counted_and_listed_to_a_limit,
        &open().await,
    )
    .await;
    boxed(
        roles::a_token_naming_a_missing_role_is_not_written,
        &open().await,
    )
    .await;
    boxed(
        races::a_role_deleted_while_a_token_naming_it_is_made_leaves_no_such_token,
        &open().await,
    )
    .await;
    boxed(
        races::two_owners_who_remove_each_other_leave_one,
        &open().await,
    )
    .await;
    boxed(
        races::a_galaxy_and_a_space_that_take_one_prefix_do_not_both_win,
        &open().await,
    )
    .await;
    boxed(
        races::two_writes_of_one_member_do_not_overwrite_each_other,
        &open().await,
    )
    .await;
    boxed(
        races::a_member_is_not_given_a_role_that_is_being_deleted,
        &open().await,
    )
    .await;
    boxed(
        races::a_member_and_the_delete_of_its_account_leave_no_row,
        &open().await,
    )
    .await;
    boxed(
        races::an_owner_who_leaves_while_the_other_is_disabled_is_noticed,
        &open().await,
    )
    .await;
    boxed(
        races::an_owner_who_leaves_while_the_other_is_deleted_is_noticed,
        &open().await,
    )
    .await;
    boxed(
        races::a_galaxy_and_the_delete_of_its_owner_are_in_one_order,
        &open().await,
    )
    .await;
    boxed(races::a_galaxy_is_not_filled_past_its_bound, &open().await).await;
    boxed(
        races::a_galaxy_is_not_deleted_under_a_new_space,
        &open().await,
    )
    .await;
    boxed(races::an_offer_is_accepted_once, &open().await).await;
    Box::pin(run_volumes(&open)).await;
    boxed(roles::a_space_s_access_is_written_together, &open().await).await;
    Box::pin(run_rows(&open)).await;
    boxed(runs::runs, &open().await).await;
    boxed(runs::a_runs_values_are_kept, &open().await).await;
    boxed(runs::outputs_and_the_pointer, &open().await).await;
    boxed(runs::an_old_run_never_replaces_newer_output, &open().await).await;
    boxed(runs::a_job_plan_is_stored_as_it_is, &open().await).await;
    boxed(runs::pruning_runs, &open().await).await;
    boxed(
        runs::a_cancelled_runs_output_is_not_published,
        &open().await,
    )
    .await;
    boxed(runs::stray_units, &open().await).await;
    boxed(
        runs::a_variant_publishes_only_with_its_present_values,
        &open().await,
    )
    .await;
    boxed(
        runs::an_activation_refreshes_and_keeps_a_removed_variant,
        &open().await,
    )
    .await;
    boxed(schedules::the_row_follows_the_settings, &open().await).await;
    boxed(runs::a_request_passes_the_gate, &open().await).await;
    boxed(runs::a_waiting_run_is_taken_once, &open().await).await;
    boxed(
        runs::a_migration_is_taken_for_its_deployment_and_alone,
        &open().await,
    )
    .await;
    boxed(
        runs::a_version_has_migrated_when_a_row_says_so,
        &open().await,
    )
    .await;
    boxed(
        runs::a_run_s_deadline_is_recorded_by_its_holder_only,
        &open().await,
    )
    .await;
    boxed(runs::a_run_is_ended_by_its_holder_only, &open().await).await;
    boxed(runs::a_run_is_changed_by_its_holder_only, &open().await).await;
    boxed(runs::a_living_member_s_run_is_not_moved, &open().await).await;
    boxed(runs::a_moved_run_takes_its_pods_row, &open().await).await;
    boxed(
        runs::an_output_is_written_by_its_runs_holder_only,
        &open().await,
    )
    .await;
    boxed(
        runs::a_lone_member_takes_the_run_of_a_one_node_space,
        &open().await,
    )
    .await;
    boxed(schedules::a_firing_moves_the_mark_once, &open().await).await;
    boxed(schedules::a_firing_passes_the_gate, &open().await).await;
    boxed(
        schedules::a_look_reads_only_the_schedules_that_are_due,
        &open().await,
    )
    .await;
    boxed(
        schedules::each_variant_has_a_schedule_of_its_own,
        &open().await,
    )
    .await;
    boxed(
        mail::settings_and_the_outbox_written_with_a_run_s_end,
        &open().await,
    )
    .await;
    boxed(mail::a_follow_mail_has_no_run, &open().await).await;
    boxed(
        mail::a_space_with_a_full_outbox_gets_no_more_rows,
        &open().await,
    )
    .await;
    boxed(mail::hourly_counts_and_the_switch_of_a_user, &open().await).await;
    boxed(mail::a_variant_has_mail_settings_of_its_own, &open().await).await;
    boxed(hooks::hooks_are_made_within_their_limits, &open().await).await;
    boxed(hooks::a_hook_is_rotated_by_its_kind, &open().await).await;
    boxed(hooks::calls_are_counted_by_the_hour, &open().await).await;
    boxed(
        hooks::the_poll_mark_is_outside_the_sources_revision,
        &open().await,
    )
    .await;
    boxed(hooks::credentials_of_a_user_go_together, &open().await).await;
    boxed(hooks::a_run_keeps_the_hook_it_came_through, &open().await).await;
    boxed(notify::a_notification_is_set_and_cleared, &open().await).await;
    boxed(notify::the_outbox_keeps_its_caps, &open().await).await;
    boxed(
        notify::the_notifications_cap_counts_per_galaxy,
        &open().await,
    )
    .await;
    boxed(
        notify::rows_are_delivered_retried_and_given_up,
        &open().await,
    )
    .await;
    boxed(
        notify::a_change_of_owner_suspends_the_notification,
        &open().await,
    )
    .await;
    boxed(notify::the_rows_of_a_space_go_with_it, &open().await).await;
    boxed(notify::sealed_values_are_sealed_again, &open().await).await;
    boxed(
        notify::a_late_record_does_not_touch_a_new_receiver,
        &open().await,
    )
    .await;
    boxed(
        notify::a_notification_is_written_for_the_spaces_owner,
        &open().await,
    )
    .await;
    boxed(
        notify::an_activation_that_changes_the_owner_suspends_the_notification,
        &open().await,
    )
    .await;
    boxed(
        notify::a_run_s_end_writes_its_notification_row,
        &open().await,
    )
    .await;
    boxed(
        notify::an_end_that_is_not_written_writes_no_row,
        &open().await,
    )
    .await;
    boxed(
        notify::an_end_makes_room_by_dropping_the_oldest_row,
        &open().await,
    )
    .await;
    boxed(
        notify::a_deployment_s_end_writes_its_notification_row,
        &open().await,
    )
    .await;
    boxed(
        notify::an_end_written_by_a_sweep_is_told_once,
        &open().await,
    )
    .await;
    boxed(
        notify::a_test_row_is_written_for_a_notification_that_can_be_sent,
        &open().await,
    )
    .await;
    boxed(
        notify::an_event_is_told_once_per_space_kind_and_hour,
        &open().await,
    )
    .await;
    boxed(
        notify::an_event_is_told_once_under_many_callers,
        &open().await,
    )
    .await;
    boxed(crud::environments, &open().await).await;
    boxed(crud::rust_environment, &open().await).await;
    boxed(integrations::integrations_and_connections, &open().await).await;
    boxed(integrations::sources_and_removal, &open().await).await;
    boxed(integrations::following_a_source, &open().await).await;
    boxed(integrations::attachments_and_grants, &open().await).await;
    boxed(
        integrations::what_removes_grants_and_attachments,
        &open().await,
    )
    .await;
    boxed(integrations::self_access_and_approval, &open().await).await;
    boxed(crud::deleting_a_space_with_all_it_owns, &open().await).await;
    boxed(crud::deleting_a_user, &open().await).await;
    boxed(backends::backends_and_their_states, &open().await).await;
    boxed(
        backends::the_backend_of_a_space_version_run_and_environment,
        &open().await,
    )
    .await;
    boxed(backends::assigning_what_has_no_backend, &open().await).await;
    boxed(backends::one_running_rebuild, &open().await).await;
    boxed(backends::deleting_what_a_rebuild_names, &open().await).await;
    boxed(
        backends::a_move_activates_and_changes_the_backend_at_once,
        &open().await,
    )
    .await;
    boxed(backends::queued_runs_follow_a_move, &open().await).await;
    boxed(
        backends::a_rebuild_locks_a_space_as_a_request_does,
        &open().await,
    )
    .await;
    boxed(
        backends::ending_a_rebuild_with_its_waiting_spaces,
        &open().await,
    )
    .await;
    boxed(
        backends::the_next_rebuild_by_creation_time_and_id,
        &open().await,
    )
    .await;
    boxed(
        crud::user_numbers_token_forms_and_sign_in_times,
        &open().await,
    )
    .await;
    boxed(host_accounts::several_counts_in_one_step, &open().await).await;
    boxed(
        host_accounts::identities_sharing_a_uid_or_a_name,
        &open().await,
    )
    .await;
    boxed(concurrency::one_lease_two_holders, &open().await).await;
    boxed(concurrency::one_row_two_writers, &open().await).await;
    boxed(
        concurrency::two_administrators_cannot_take_each_other_away,
        &open().await,
    )
    .await;
    boxed(
        concurrency::two_administrators_cannot_delete_each_other_away,
        &open().await,
    )
    .await;
    boxed(
        concurrency::a_retry_after_a_conflict_succeeds,
        &open().await,
    )
    .await;
    boxed(
        concurrency::a_write_repeated_after_an_unknown_outcome,
        &open().await,
    )
    .await;
    boxed(concurrency::two_deployments_to_one_space, &open().await).await;
    boxed(concurrency::one_code_used_twice, &open().await).await;
    boxed(
        concurrency::one_alias_claimed_for_many_spaces,
        &open().await,
    )
    .await;
    boxed(
        concurrency::aliases_added_at_one_moment_stay_within_the_limit,
        &open().await,
    )
    .await;
    boxed(
        concurrency::a_name_claimed_as_a_space_and_as_an_alias,
        &open().await,
    )
    .await;
    boxed(
        concurrency::one_device_code_decided_and_polled_by_many,
        &open().await,
    )
    .await;
    boxed(
        concurrency::device_codes_started_at_one_moment_stay_within_the_limit,
        &open().await,
    )
    .await;
    boxed(
        concurrency::version_numbers_are_distinct_and_consecutive,
        &open().await,
    )
    .await;
    boxed(
        concurrency::users_created_at_once_get_distinct_numbers,
        &open().await,
    )
    .await;
    boxed(concurrency::no_failed_sign_in_is_lost, &open().await).await;
    boxed(
        concurrency::attempts_at_one_moment_pass_only_while_free,
        &open().await,
    )
    .await;
    boxed(
        concurrency::every_secret_change_raises_the_revision,
        &open().await,
    )
    .await;
    boxed(concurrency::two_schedulers_one_firing, &open().await).await;
    boxed(
        concurrency::one_external_name_claimed_by_many,
        &open().await,
    )
    .await;
    boxed(
        concurrency::one_held_bundle_under_many_uploads,
        &open().await,
    )
    .await;
    boxed(saml::waiting_requests_and_their_caps, &open().await).await;
    boxed(saml::refusals_of_a_request_are_counted, &open().await).await;
    boxed(saml::a_finished_sign_in_is_one_transaction, &open().await).await;
    boxed(
        saml::one_request_and_one_assertion_finished_by_many,
        &open().await,
    )
    .await;
    boxed(
        saml::starts_at_one_moment_stay_within_the_caps,
        &open().await,
    )
    .await;
    boxed(types::values_come_back_as_written, &open().await).await;
    boxed(types::every_flag_both_ways, &open().await).await;
    boxed(types::names_are_ordered_by_bytes, &open().await).await;
    Box::pin(types::a_text_with_nul(&open().await, expect.nul_in_text)).await;
    Box::pin(types::long_texts_in_indexed_columns(
        &open().await,
        expect.long_indexed_text,
    ))
    .await;
    boxed(
        mail::the_hubs_hourly_count_under_many_writers,
        &open().await,
    )
    .await;
    boxed(hooks::counting_calls_at_once, &open().await).await;
    boxed(
        concurrency::sign_in_failures_for_one_name_and_for_the_hub,
        &open().await,
    )
    .await;
    boxed(
        concurrency::a_space_s_foreign_bundles_raced_at_their_limit,
        &open().await,
    )
    .await;
    boxed(
        concurrency::version_numbers_round_after_round,
        &open().await,
    )
    .await;
    boxed(
        races::one_deployment_at_a_time_round_after_round,
        &open().await,
    )
    .await;
    boxed(
        races::a_device_grant_is_given_once_round_after_round,
        &open().await,
    )
    .await;
    boxed(
        races::device_codes_from_many_networks_stay_within_every_limit,
        &open().await,
    )
    .await;
    boxed(
        races::saml_sign_ins_from_many_networks_stay_within_every_cap,
        &open().await,
    )
    .await;
    boxed(
        races::an_activation_and_a_change_of_settings_at_once,
        &open().await,
    )
    .await;
    boxed(
        races::a_space_never_serves_an_output_that_is_gone,
        &open().await,
    )
    .await;
    boxed(races::an_active_version_is_never_deleted, &open().await).await;
    boxed(crud::a_deleted_version_is_never_made_active, &open().await).await;
    boxed(runs::a_stale_activation_writes_nothing, &open().await).await;
    boxed(
        races::a_purge_and_a_variant_coming_back_at_once,
        &open().await,
    )
    .await;
    boxed(
        races::following_and_an_owner_attachment_at_once,
        &open().await,
    )
    .await;
    boxed(
        races::a_grant_and_a_detach_or_a_disconnect_at_once,
        &open().await,
    )
    .await;
    boxed(
        races::a_delete_and_an_insert_that_refers_to_it,
        &open().await,
    )
    .await;
    boxed(races::replacements_of_members_at_once, &open().await).await;
    boxed(
        races::a_removal_and_a_content_session_at_once,
        &open().await,
    )
    .await;
    boxed(races::a_pruning_and_a_retry_at_once, &open().await).await;
    boxed(races::a_delete_and_a_deployment_at_once, &open().await).await;
    boxed(races::mail_settings_written_at_once, &open().await).await;
    boxed(
        races::the_gate_of_a_space_s_runs_holds_among_many,
        &open().await,
    )
    .await;
    boxed(
        races::an_activation_and_a_publication_at_once,
        &open().await,
    )
    .await;
    boxed(races::one_rebuild_of_many_started_at_once, &open().await).await;
    boxed(races::backends_recorded_at_once, &open().await).await;
    boxed(remote::two_takes_at_once_have_one_winner, &open().await).await;
    boxed(
        remote::a_close_among_other_changes_at_once_leaves_the_row_closed,
        &open().await,
    )
    .await;
    boxed(images::container_uids_are_the_lowest_free, &open().await).await;
    boxed(
        images::a_deleted_space_s_id_is_held_until_it_is_released,
        &open().await,
    )
    .await;
    boxed(
        images::container_uids_allocated_at_once_are_distinct,
        &open().await,
    )
    .await;
    boxed(
        images::one_space_allocated_at_once_gets_one_id,
        &open().await,
    )
    .await;
    boxed(images::images_are_recorded_and_counted, &open().await).await;
    boxed(images::images_gone_and_unused_are_forgotten, &open().await).await;
    boxed(
        remains::a_deletion_leaves_its_rows_in_one_step,
        &open().await,
    )
    .await;
    boxed(
        remains::a_move_writes_and_ends_its_rows_with_its_phase,
        &open().await,
    )
    .await;
    boxed(
        remote::a_row_is_recorded_first_and_changes_under_its_holder,
        &open().await,
    )
    .await;
    boxed(
        remote::a_new_holder_takes_a_row_with_a_higher_epoch,
        &open().await,
    )
    .await;
    boxed(remote::a_take_names_the_holder_it_takes_from, &open().await).await;
    boxed(
        remote::a_counted_insert_keeps_within_the_backends_limits,
        &open().await,
    )
    .await;
    boxed(
        remote::rows_are_listed_and_ended_rows_go_by_age,
        &open().await,
    )
    .await;
    boxed(remote::a_member_s_pod_is_one_row, &open().await).await;
    boxed(remote::a_backend_s_sweep_is_one_row, &open().await).await;
    boxed(
        remote::each_change_has_its_condition_and_a_closed_row_is_final,
        &open().await,
    )
    .await;
    boxed(members::one_member_from_join_to_leave, &open().await).await;
    boxed(
        members::fingerprints_are_recorded_after_the_join,
        &open().await,
    )
    .await;
    boxed(members::a_host_mark_above_the_signed_range, &open().await).await;
    boxed(members::names_have_a_bound, &open().await).await;
    boxed(members::the_succession, &open().await).await;
    boxed(members::leases_of_members, &open().await).await;
    if expect.several_members {
        boxed(
            members::a_cleaning_names_the_deployments_it_failed,
            &open().await,
        )
        .await;
        boxed(
            members::a_cleaned_member_s_pods_are_its_cleaners,
            &open().await,
        )
        .await;
        boxed(
            members::a_member_is_seen_declared_gone_and_cleaned,
            &open().await,
        )
        .await;
        boxed(members::joining_beside_other_members, &open().await).await;
        boxed(members::draining_and_leaving_among_members, &open().await).await;
    } else {
        boxed(members::one_hub_on_its_database, &open().await).await;
        boxed(members::draining_and_leaving, &open().await).await;
        boxed(
            placement::a_draining_member_s_entry_of_an_earlier_number_waits,
            &open().await,
        )
        .await;
    }
    boxed(placement::a_claim_adds_one, &open().await).await;
    boxed(placement::the_first_claim_writes_the_holder, &open().await).await;
    boxed(
        placement::a_change_to_one_names_the_holder_and_a_change_to_any_frees_it,
        &open().await,
    )
    .await;
    boxed(placement::the_confirmation_is_recorded_once, &open().await).await;
    boxed(placement::the_maximum_and_a_stale_number, &open().await).await;
    boxed(
        placement::a_new_number_for_the_same_instances,
        &open().await,
    )
    .await;
    boxed(
        placement::a_place_stamped_anew_stays_under_the_maximum_of_one_member,
        &open().await,
    )
    .await;
    boxed(placement::the_minimum, &open().await).await;
    boxed(
        placement::the_comparison_subtracts_and_adds_nothing,
        &open().await,
    )
    .await;
    boxed(
        placement::the_comparison_leaves_what_is_unseen,
        &open().await,
    )
    .await;
    boxed(placement::a_user_s_own_instance, &open().await).await;
    boxed(
        placement::deleting_a_space_removes_its_placement,
        &open().await,
    )
    .await;
    boxed(placement::a_member_that_leaves, &open().await).await;
    boxed(placement::the_succession_moves_the_places, &open().await).await;
    boxed(placement::a_row_is_made_and_left_alone, &open().await).await;
    boxed(
        placement::a_raise_writes_the_minimum_of_the_space,
        &open().await,
    )
    .await;
    boxed(placement::update_space_raises_the_number, &open().await).await;
    boxed(
        placement::update_title_settings_and_self_access_raises_the_number,
        &open().await,
    )
    .await;
    boxed(placement::change_secret_raises_the_number, &open().await).await;
    boxed(placement::change_secrets_raises_the_number, &open().await).await;
    boxed(
        placement::activate_job_version_raises_the_number,
        &open().await,
    )
    .await;
    boxed(
        placement::activate_job_version_with_raises_the_number,
        &open().await,
    )
    .await;
    boxed(placement::put_attachment_raises_the_number, &open().await).await;
    boxed(
        placement::delete_attachment_raises_the_number,
        &open().await,
    )
    .await;
    boxed(placement::owner_changed_raises_the_number, &open().await).await;
    boxed(
        placement::update_integration_raises_the_number,
        &open().await,
    )
    .await;
    boxed(
        placement::delete_integration_raises_the_number,
        &open().await,
    )
    .await;
    boxed(
        placement::record_space_backend_raises_the_number,
        &open().await,
    )
    .await;
    boxed(
        placement::set_space_backend_raises_the_number,
        &open().await,
    )
    .await;
    boxed(
        placement::update_space_moved_raises_the_number,
        &open().await,
    )
    .await;
    boxed(
        placement::set_primary_address_raises_the_number,
        &open().await,
    )
    .await;
    boxed(placement::delete_address_raises_the_number, &open().await).await;
    boxed(
        claims::a_build_is_claimed_by_one_member_at_a_time,
        &open().await,
    )
    .await;
    boxed(
        claims::a_rebuild_leaves_an_old_tree_and_raises_wanted,
        &open().await,
    )
    .await;
    boxed(
        claims::a_proof_is_recorded_with_the_end_of_a_deployment,
        &open().await,
    )
    .await;
    boxed(claims::a_proof_never_goes_back, &open().await).await;
    boxed(
        claims::a_proof_raises_no_space_with_a_deployment_under_way,
        &open().await,
    )
    .await;
    boxed(
        claims::a_build_replaces_the_tree_the_row_records_when_it_ends,
        &open().await,
    )
    .await;
    boxed(claims::a_cache_has_one_claim, &open().await).await;
    boxed(claims::the_succession_moves_the_claims, &open().await).await;
    if expect.several_members {
        boxed(placement::one_of_two_scales_down, &open().await).await;
        boxed(
            placement::another_member_s_claim_is_refused_with_the_holder,
            &open().await,
        )
        .await;
        boxed(
            placement::the_holder_named_by_a_change_has_the_most_instances,
            &open().await,
        )
        .await;
        boxed(
            runs::the_first_take_of_a_space_kept_on_one_member_makes_its_holder,
            &open().await,
        )
        .await;
        boxed(
            runs::a_draining_member_takes_no_run_of_a_space_without_a_holder,
            &open().await,
        )
        .await;
        boxed(
            placement::the_second_member_waits_for_the_confirmation,
            &open().await,
        )
        .await;
        boxed(
            placement::a_claim_that_does_not_ask_for_one_node_keeps_the_holder_and_a_draining_member_is_not_named,
            &open().await,
        )
        .await;
        boxed(
            placement::the_confirmation_counts_a_draining_member_that_runs_instances,
            &open().await,
        )
        .await;
        boxed(
            placement::the_confirmation_counts_a_draining_member_that_runs_a_user_s_own_instance,
            &open().await,
        )
        .await;
        boxed(
            placement::two_members_stamping_places_anew_stay_under_the_maximum,
            &open().await,
        )
        .await;
        boxed(placement::the_members_share_one_maximum, &open().await).await;
        boxed(
            placement::the_succession_moves_the_held_spaces,
            &open().await,
        )
        .await;
        boxed(
            placement::a_draining_member_counts_for_no_minimum,
            &open().await,
        )
        .await;
        boxed(
            placement::a_draining_member_s_entry_of_an_earlier_number_waits_for_another,
            &open().await,
        )
        .await;
        boxed(
            placement::a_full_space_is_replaced_in_a_drain,
            &open().await,
        )
        .await;
        boxed(
            placement::a_draining_member_s_place_is_found_at_the_new_number,
            &open().await,
        )
        .await;
        boxed(
            placement::a_draining_holder_gives_up_its_last_place_and_the_holder,
            &open().await,
        )
        .await;
        boxed(
            placement::a_drained_holder_is_freed_only_with_no_place_counted,
            &open().await,
        )
        .await;
        boxed(
            runs::a_draining_member_takes_neither_a_run_nor_a_lease,
            &open().await,
        )
        .await;
        boxed(
            runs::a_drained_holder_is_not_freed_while_its_run_goes,
            &open().await,
        )
        .await;
        boxed(
            members::the_last_active_member_is_not_drained,
            &open().await,
        )
        .await;
        boxed(
            members::a_node_declared_gone_while_draining_comes_back_draining,
            &open().await,
        )
        .await;
        boxed(
            members::a_drain_is_carried_through_a_row_that_crashed_and_one_that_was_cleaned,
            &open().await,
        )
        .await;
        boxed(
            members::a_drain_is_dropped_when_no_other_member_is_active,
            &open().await,
        )
        .await;
        boxed(
            members::an_orderly_stop_with_something_running_ends_a_drain,
            &open().await,
        )
        .await;
        boxed(
            members::an_orderly_stop_ends_a_drain_that_was_carried,
            &open().await,
        )
        .await;
        boxed(members::a_dropped_drain_does_not_come_back, &open().await).await;
        boxed(
            placement::the_minimum_is_spread_one_place_per_node,
            &open().await,
        )
        .await;
        boxed(placement::entries_of_ended_members, &open().await).await;
        boxed(
            placement::an_ended_holder_is_freed_under_the_janitor_s_lease,
            &open().await,
        )
        .await;
        boxed(
            placement::held_spaces_are_taken_back_within_the_wait_only,
            &open().await,
        )
        .await;
        boxed(
            placement::held_spaces_are_taken_back_by_how_the_member_ended,
            &open().await,
        )
        .await;
        boxed(
            placement::what_is_not_the_gone_member_s_is_not_taken_back,
            &open().await,
        )
        .await;
        boxed(
            claims::a_cleaned_member_lets_go_of_its_claims,
            &open().await,
        )
        .await;
        boxed(
            claims::a_claim_of_a_living_member_is_not_let_go_by_another,
            &open().await,
        )
        .await;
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
        owner: Owner::User(owner.id),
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

pub fn galaxy(name: &str) -> Galaxy {
    Galaxy {
        id: GalaxyId::new(),
        created_at: T0,
        updated_at: T0,
        revision: 1,
        name: name.parse().expect("a valid galaxy name"),
        title: String::new(),
        description: String::new(),
        settings: Default::default(),
        bounds: Default::default(),
        control_revision: 1,
    }
}

/// The principal as a member of the galaxy with this role, as a new row.
pub fn galaxy_member(of: &Galaxy, principal: Principal, role: &str) -> GalaxyMember {
    GalaxyMember {
        id: GalaxyMemberId::new(),
        created_at: T0,
        updated_at: T0,
        revision: 1,
        galaxy_id: of.id,
        principal,
        role: role.to_owned(),
        direct_owner: matches!(principal, Principal::User(_)) && role == "owner",
    }
}

/// The revision of the principal's row in the galaxy, 0 for none.
pub async fn member_revision<S: Store>(store: &S, galaxy: GalaxyId, principal: Principal) -> i64 {
    let members = store.galaxy_members(galaxy).await.unwrap();
    let found = members.iter().find(|m| m.principal == principal);
    found.map_or(0, |m| m.revision)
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
        note: None,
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
        not_understood: None,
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
