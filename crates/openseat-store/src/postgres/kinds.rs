//! The kind and the guard of every write method of the Postgres store:
//! the table of §1 of the design, as the contract a test checks (C37).
//!
//! A test runs each method with the recording executor and fails unless
//! the first statement of its transaction is the guard named here, and
//! fails for a write method that this table leaves out.

use super::{
    accounts, backends, dashboard, environments, events, galaxies, hooks, images, integrations,
    leases, members, placement, providers, rebuilds, remains, remote, reviews, roles, runs, saml,
    schedules, sessions, spaces, volumes,
};

/// How a transaction keeps its decision at READ COMMITTED (§1, P8).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// The row decides: one statement whose condition is on the row it
    /// changes, or an insert on a unique key. No guard.
    R,
    /// The space row `FOR NO KEY UPDATE` first.
    S,
    /// Another row that owns the decision, first.
    O,
    /// A parent deleted: the parent `FOR UPDATE` first.
    P,
    /// No row owns it: advisory keys, in ascending order, first.
    K,
    /// A counter that may not exist: inserted if absent, then locked.
    C,
    /// Several rows and no decision read: atomicity only.
    N,
    /// Batches over many owners: one transaction each.
    B,
}

/// What the first statement after `BEGIN` must be.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Guard {
    /// No guard: the method only has to run as itself.
    None,
    /// This statement, as written in the source.
    First(&'static str),
    /// `pg_advisory_xact_lock` on the key of this scope.
    Advisory(&'static str),
    /// `pg_advisory_xact_lock_shared` on the key of this scope.
    AdvisoryShared(&'static str),
}

/// Every write method of the store.
pub const KINDS: &[(&str, Kind, Guard)] = &[
    // accounts.rs
    (
        "insert_user",
        Kind::R,
        Guard::First(accounts::NEXT_USER_NUMBER),
    ),
    (
        "update_user",
        Kind::R,
        Guard::AdvisoryShared(roles::ROLES.0),
    ),
    (
        "update_user_keeping_an_admin",
        Kind::K,
        Guard::Advisory(accounts::ADMINISTRATORS.0),
    ),
    (
        "delete_user",
        Kind::P,
        Guard::First(accounts::LOCK_USER_TO_DELETE),
    ),
    (
        "delete_user_keeping_an_admin",
        Kind::K,
        Guard::Advisory(accounts::ADMINISTRATORS.0),
    ),
    ("insert_group", Kind::R, Guard::None),
    ("update_group", Kind::R, Guard::None),
    (
        "delete_group",
        Kind::P,
        Guard::First(accounts::LOCK_GROUP_TO_DELETE),
    ),
    ("insert_role", Kind::K, Guard::Advisory(roles::ROLES.0)),
    ("update_role", Kind::K, Guard::Advisory(roles::ROLES.0)),
    ("delete_role", Kind::K, Guard::Advisory(roles::ROLES.0)),
    (
        "set_group_server_role",
        Kind::K,
        Guard::Advisory(roles::ROLES.0),
    ),
    ("write_group", Kind::K, Guard::Advisory(roles::ROLES.0)),
    // galaxies.rs
    (
        "insert_galaxy",
        Kind::K,
        Guard::Advisory(galaxies::GALAXIES.0),
    ),
    ("update_galaxy", Kind::R, Guard::None),
    (
        "delete_galaxy",
        Kind::P,
        Guard::First(galaxies::LOCK_GALAXY_TO_DELETE),
    ),
    // The galaxy's row owns the decision; it is locked after the shared
    // guard of the roles, whose writers lock galaxies' rows under theirs.
    (
        "put_galaxy_member",
        Kind::R,
        Guard::AdvisoryShared(roles::ROLES.0),
    ),
    (
        "delete_galaxy_member",
        Kind::O,
        Guard::First(galaxies::LOCK_GALAXY),
    ),
    // The account, then the galaxy, whose row owns the decision over its
    // bound, then the space.
    (
        "insert_space_in_galaxy",
        Kind::O,
        Guard::First(galaxies::HOLD_USER),
    ),
    ("move_space", Kind::O, Guard::First(galaxies::HOLD_USER)),
    ("put_offer", Kind::O, Guard::First(galaxies::HOLD_USER)),
    ("delete_offer", Kind::S, Guard::First(spaces::LOCK_SPACE)),
    // volumes.rs: the sums of quotas, the groups and the projects are of all
    // volumes, and no row owns them.
    (
        "insert_volume",
        Kind::K,
        Guard::Advisory(volumes::VOLUMES.0),
    ),
    (
        "allocate_volume_group",
        Kind::K,
        Guard::Advisory(volumes::VOLUMES.0),
    ),
    ("step_volume", Kind::K, Guard::Advisory(volumes::VOLUMES.0)),
    (
        "resize_volume",
        Kind::K,
        Guard::Advisory(volumes::VOLUMES.0),
    ),
    (
        "set_shared_writers",
        Kind::O,
        Guard::First(volumes::LOCK_VOLUME),
    ),
    ("delete_volume", Kind::O, Guard::First(volumes::LOCK_VOLUME)),
    (
        "restore_volume",
        Kind::O,
        Guard::First(volumes::LOCK_VOLUME),
    ),
    // The space, then the volume, whose row owns the decision over who
    // writes.
    ("put_mount", Kind::S, Guard::First(spaces::LOCK_SPACE)),
    ("delete_mount", Kind::S, Guard::First(spaces::LOCK_SPACE)),
    ("forget_former_user", Kind::R, Guard::None),
    ("add_group_member", Kind::R, Guard::None),
    ("remove_group_member", Kind::R, Guard::None),
    (
        "set_group_members",
        Kind::O,
        Guard::First(accounts::LOCK_GROUP),
    ),
    (
        "set_groups_of_user_from",
        Kind::O,
        Guard::First(accounts::LOCK_USER),
    ),
    ("insert_identity", Kind::R, Guard::None),
    (
        "delete_identity",
        Kind::O,
        Guard::First(accounts::LOCK_USER_OF_IDENTITY),
    ),
    (
        "insert_token",
        Kind::R,
        Guard::AdvisoryShared(roles::ROLES.0),
    ),
    ("touch_token", Kind::R, Guard::None),
    ("delete_token", Kind::R, Guard::None),
    ("delete_credentials_of_user", Kind::N, Guard::None),
    ("delete_expired_tokens", Kind::R, Guard::None),
    ("put_login_attempt", Kind::R, Guard::None),
    (
        "reserve_login_attempt",
        Kind::C,
        Guard::First(accounts::PLACE_LOGIN_ATTEMPT),
    ),
    ("delete_login_attempt", Kind::R, Guard::None),
    ("delete_passed_login_attempts", Kind::R, Guard::None),
    // sessions.rs
    ("insert_session", Kind::R, Guard::None),
    ("touch_session", Kind::R, Guard::None),
    ("prove_session", Kind::R, Guard::None),
    (
        "delete_session",
        Kind::P,
        Guard::First(sessions::LOCK_SESSION),
    ),
    (
        "delete_sessions_of_user",
        Kind::P,
        Guard::First(sessions::LOCK_SESSIONS_OF_USER),
    ),
    (
        "delete_expired_sessions",
        Kind::P,
        Guard::First(sessions::LOCK_EXPIRED_SESSIONS),
    ),
    ("insert_content_session", Kind::R, Guard::None),
    ("delete_content_sessions_of_space", Kind::R, Guard::None),
    ("delete_expired_content_sessions", Kind::R, Guard::None),
    ("insert_auth_code", Kind::R, Guard::None),
    (
        "use_auth_code",
        Kind::R,
        Guard::First(sessions::USE_AUTH_CODE),
    ),
    ("delete_expired_auth_codes", Kind::R, Guard::None),
    // dashboard.rs. Making a code, making a token and ending the tokens lock
    // the session's row first. The user's row is locked before the session's
    // by `delete_user`, and a token's insert takes a share of the user's
    // row after it: the two orders can meet, and the database ends one of
    // them with 40P01, which `with_retry` runs again.
    (
        "insert_dashboard_code",
        Kind::O,
        Guard::First(sessions::LOCK_SESSION),
    ),
    (
        "use_dashboard_code",
        Kind::R,
        Guard::First(dashboard::USE_DASHBOARD_CODE),
    ),
    (
        "issue_dashboard_token",
        Kind::O,
        Guard::First(sessions::LOCK_SESSION),
    ),
    (
        "end_dashboard_tokens",
        Kind::O,
        Guard::First(sessions::LOCK_SESSION),
    ),
    ("delete_expired_dashboard", Kind::R, Guard::None),
    // reviews.rs
    ("insert_review", Kind::R, Guard::None),
    ("use_review", Kind::R, Guard::First(reviews::USE_REVIEW)),
    ("finish_review", Kind::R, Guard::None),
    ("prove_review", Kind::R, Guard::None),
    ("empty_expired_reviews", Kind::R, Guard::None),
    ("empty_running_reviews", Kind::R, Guard::None),
    ("delete_expired_reviews", Kind::R, Guard::None),
    // providers.rs
    (
        "record_provider",
        Kind::R,
        Guard::First(providers::RECORD_PROVIDER),
    ),
    ("insert_device_code", Kind::R, Guard::None),
    (
        "start_device_code",
        Kind::K,
        Guard::Advisory(providers::DEVICE_CODES.0),
    ),
    (
        "decide_device_code",
        Kind::R,
        Guard::First(providers::DECIDE_DEVICE_CODE),
    ),
    (
        "poll_device_code",
        Kind::O,
        Guard::First(providers::LOCK_DEVICE_CODE),
    ),
    ("delete_approved_device_codes_of_user", Kind::R, Guard::None),
    ("delete_expired_device_codes", Kind::R, Guard::None),
    // saml.rs
    (
        "insert_saml_request",
        Kind::K,
        Guard::Advisory(saml::SAML_REQUESTS.0),
    ),
    (
        "count_saml_refusal",
        Kind::R,
        Guard::First(saml::COUNT_REFUSAL),
    ),
    ("claim_saml_request", Kind::R, Guard::None),
    (
        "finish_saml_sign_in",
        Kind::R,
        Guard::First(saml::RECORD_ASSERTION),
    ),
    ("delete_expired_saml_rows", Kind::B, Guard::None),
    // host_accounts.rs
    (
        "reserve_login_attempts",
        Kind::C,
        Guard::First(accounts::PLACE_LOGIN_ATTEMPT),
    ),
    // leases.rs
    (
        "acquire_lease",
        Kind::R,
        Guard::First(leases::ACQUIRE_LEASE),
    ),
    (
        "release_lease",
        Kind::R,
        Guard::First(leases::RELEASE_LEASE),
    ),
    ("mark_left", Kind::R, Guard::First(leases::MARK_LEFT)),
    ("hold_lease", Kind::C, Guard::First(leases::PLACE_LEASE)),
    ("drop_lease", Kind::R, Guard::First(leases::DROP_LEASE)),
    ("renew_lease", Kind::R, Guard::First(leases::STALLED_WRITER)),
    (
        "drop_lease_of",
        Kind::R,
        Guard::First(leases::DROP_LEASE_OF),
    ),
    // members.rs: a member's state is changed under the member's lock
    // alone; a join and an activation under the schema's first (C81,
    // C82, C104).
    ("join_member", Kind::K, Guard::Advisory("schema")),
    ("activate_member", Kind::K, Guard::Advisory("schema")),
    ("witness_member", Kind::K, Guard::Advisory("member")),
    (
        "record_member_fingerprints",
        Kind::K,
        Guard::Advisory("member"),
    ),
    ("beat", Kind::R, Guard::First(members::BEAT)),
    ("drain_member", Kind::K, Guard::Advisory("schema")),
    ("declare_gone", Kind::K, Guard::Advisory("member")),
    (
        "clean_member",
        Kind::O,
        Guard::First(members::LOCK_UNFINISHED),
    ),
    ("leave_member", Kind::K, Guard::Advisory("member")),
    (
        "delete_ended_members",
        Kind::N,
        Guard::First(members::DELETE_ENDED),
    ),
    // events.rs
    (
        "insert_events",
        Kind::N,
        Guard::First(events::INSERT_EVENTS),
    ),
    ("delete_events_before", Kind::R, Guard::None),
    (
        "insert_end_event",
        Kind::O,
        Guard::First(events::LOCK_DEPLOYMENT_OF_END),
    ),
    // environments.rs
    ("insert_environment", Kind::R, Guard::None),
    ("set_environment_state", Kind::R, Guard::None),
    ("touch_environment", Kind::R, Guard::None),
    ("delete_environment", Kind::R, Guard::None),
    (
        "claim_environment",
        Kind::O,
        Guard::First(environments::LOCK_ENVIRONMENT),
    ),
    (
        "finish_environment_claim",
        Kind::O,
        Guard::First(environments::LOCK_ENVIRONMENT),
    ),
    (
        "release_environment_claim",
        Kind::O,
        Guard::First(environments::LOCK_ENVIRONMENT),
    ),
    ("forget_old_tree", Kind::R, Guard::None),
    ("claim_cache", Kind::R, Guard::None),
    ("release_cache", Kind::R, Guard::None),
    // spaces.rs
    ("insert_space", Kind::O, Guard::First(accounts::LOCK_USER)),
    ("update_space", Kind::S, Guard::First(spaces::LOCK_SPACE)),
    (
        "delete_space",
        Kind::P,
        Guard::First(spaces::LOCK_SPACE_TO_DELETE),
    ),
    (
        "delete_space_cascade",
        Kind::P,
        Guard::First(spaces::LOCK_SPACE_TO_DELETE),
    ),
    ("put_access_rule", Kind::S, Guard::First(spaces::LOCK_SPACE)),
    (
        "delete_access_rule",
        Kind::S,
        Guard::First(spaces::LOCK_SPACE),
    ),
    (
        "replace_access_rules",
        Kind::S,
        Guard::First(spaces::LOCK_SPACE),
    ),
    // The space's row, its rules and its content sessions at once.
    ("write_access", Kind::S, Guard::First(spaces::LOCK_SPACE)),
    // A change of secrets writes the space's number too: the space's row
    // is locked before the placement row (stage 5, piece 5.2c2).
    ("change_secret", Kind::S, Guard::First(spaces::LOCK_SPACE)),
    (
        "change_secret_if",
        Kind::S,
        Guard::First(spaces::LOCK_SPACE),
    ),
    ("change_secrets", Kind::S, Guard::First(spaces::LOCK_SPACE)),
    (
        "allocate_container_uid",
        Kind::K,
        Guard::Advisory(spaces::CONTAINER_UIDS.0),
    ),
    // images.rs
    ("record_image", Kind::R, Guard::None),
    (
        "forget_images",
        Kind::R,
        Guard::First(images::FORGET_IMAGES),
    ),
    // addresses.rs
    ("insert_address", Kind::S, Guard::First(spaces::LOCK_SPACE)),
    ("delete_address", Kind::S, Guard::First(spaces::LOCK_SPACE)),
    (
        "set_primary_address",
        Kind::S,
        Guard::First(spaces::LOCK_SPACE),
    ),
    // deploys.rs
    ("insert_bundle", Kind::S, Guard::First(spaces::LOCK_SPACE)),
    ("delete_bundle", Kind::R, Guard::None),
    ("lock_space", Kind::S, Guard::First(spaces::LOCK_SPACE)),
    ("update_deployment", Kind::R, Guard::None),
    // The end of a deployment and its notification row (webhooks, C14).
    ("end_deployment", Kind::R, Guard::None),
    ("enqueue_deployment_notify", Kind::R, Guard::None),
    (
        "end_deployment_proving",
        Kind::O,
        Guard::First(environments::LOCK_ENVIRONMENT),
    ),
    (
        "update_deployment_proving",
        Kind::O,
        Guard::First(environments::LOCK_ENVIRONMENT),
    ),
    ("insert_change", Kind::S, Guard::First(spaces::LOCK_SPACE)),
    ("update_change", Kind::R, Guard::None),
    ("insert_version", Kind::S, Guard::First(spaces::LOCK_SPACE)),
    ("delete_version", Kind::S, Guard::First(spaces::LOCK_SPACE)),
    // foreign.rs
    (
        "put_foreign_bundle",
        Kind::S,
        Guard::First(spaces::LOCK_SPACE),
    ),
    ("delete_foreign_bundle", Kind::R, Guard::None),
    // generated.rs
    (
        "insert_generated_value_if_absent",
        Kind::S,
        Guard::First(spaces::LOCK_SPACE),
    ),
    ("reseal_generated_value", Kind::R, Guard::None),
    // cargo_caches.rs
    (
        "next_cargo_cache_generation",
        Kind::S,
        Guard::First(spaces::LOCK_SPACE),
    ),
    // hub_socket.rs
    ("put_attachment", Kind::S, Guard::First(spaces::LOCK_SPACE)),
    (
        "delete_attachment",
        Kind::S,
        Guard::First(spaces::LOCK_SPACE),
    ),
    ("owner_changed", Kind::S, Guard::First(spaces::LOCK_SPACE)),
    ("put_grant", Kind::S, Guard::First(spaces::LOCK_SPACE)),
    ("delete_grant", Kind::R, Guard::None),
    ("touch_grant", Kind::R, Guard::None),
    ("set_self_access", Kind::S, Guard::First(spaces::LOCK_SPACE)),
    (
        "update_title_settings_and_self_access",
        Kind::S,
        Guard::First(spaces::LOCK_SPACE),
    ),
    ("set_approved", Kind::S, Guard::First(spaces::LOCK_SPACE)),
    // integrations.rs
    ("insert_integration", Kind::R, Guard::None),
    // The spaces that have it attached are locked first, in the order of
    // their ids, then the integration's own row (stage 5, piece 5.2c2).
    (
        "update_integration",
        Kind::P,
        Guard::First(integrations::LOCK_ATTACHED_SPACES),
    ),
    (
        "delete_integration",
        Kind::P,
        Guard::First(integrations::LOCK_ATTACHED_SPACES),
    ),
    ("put_connection", Kind::O, Guard::First(accounts::LOCK_USER)),
    (
        "replace_connection_tokens",
        Kind::O,
        Guard::First(accounts::LOCK_USER),
    ),
    ("set_connection_state", Kind::R, Guard::None),
    (
        "delete_connection",
        Kind::O,
        Guard::First(accounts::LOCK_USER),
    ),
    ("put_source", Kind::S, Guard::First(spaces::LOCK_SPACE)),
    ("try_followed_commit", Kind::R, Guard::None),
    ("undo_followed_try", Kind::R, Guard::None),
    ("note_tried_commit", Kind::R, Guard::None),
    ("give_up_tried_commit", Kind::R, Guard::None),
    ("stop_following", Kind::R, Guard::None),
    ("record_sign_in", Kind::R, Guard::None),
    ("delete_source", Kind::S, Guard::First(spaces::LOCK_SPACE)),
    ("set_deployment_source", Kind::R, Guard::None),
    ("reseal_secret", Kind::R, Guard::None),
    ("reseal_integration_secret", Kind::R, Guard::None),
    ("reseal_connection", Kind::R, Guard::None),
    // mail.rs
    (
        "put_mail_settings",
        Kind::S,
        Guard::First(spaces::LOCK_SPACE),
    ),
    ("end_run", Kind::R, Guard::First(runs::UPDATE_RUN)),
    ("end_run_as", Kind::R, Guard::First(runs::UPDATE_RUN_AS)),
    ("enqueue_follow_mail", Kind::R, Guard::None),
    ("mark_mail_done", Kind::R, Guard::None),
    ("delete_mail", Kind::R, Guard::None),
    ("postpone_mail", Kind::R, Guard::None),
    ("add_mail_count", Kind::R, Guard::None),
    ("delete_mail_counts_before", Kind::R, Guard::None),
    ("set_mail_off", Kind::R, Guard::None),
    // hooks.rs. A hook is made under its space's guard: the room is
    // counted there. What a person or a caller asks of it is under that
    // guard too, which says whether an account owns the space. Everything
    // else is a statement on the row it changes.
    ("insert_hook", Kind::S, Guard::First(spaces::LOCK_SPACE)),
    (
        "rotate_hook",
        Kind::S,
        Guard::First(hooks::LOCK_SPACE_OF_HOOK),
    ),
    (
        "delete_hook",
        Kind::S,
        Guard::First(hooks::LOCK_SPACE_OF_HOOK),
    ),
    (
        "count_hook_call",
        Kind::S,
        Guard::First(hooks::LOCK_SPACE_OF_HOOK),
    ),
    ("record_hook_outcome", Kind::R, Guard::None),
    ("tell_hook_expiring", Kind::R, Guard::None),
    ("request_poll", Kind::S, Guard::First(spaces::LOCK_SPACE)),
    ("claim_early_poll", Kind::R, Guard::None),
    ("reseal_hook", Kind::R, Guard::None),
    // notify.rs. The settings, the clearing and a row's writing are
    // decisions over rows of the space: under its guard. What the sender
    // records is several rows with no decision read.
    ("put_notify", Kind::S, Guard::First(spaces::LOCK_SPACE)),
    ("clear_notify", Kind::S, Guard::First(spaces::LOCK_SPACE)),
    ("enqueue_notify", Kind::S, Guard::First(spaces::LOCK_SPACE)),
    (
        "enqueue_notify_test",
        Kind::S,
        Guard::First(spaces::LOCK_SPACE),
    ),
    // One conditional statement on the row.
    ("tell_notify", Kind::R, Guard::None),
    ("notify_delivered", Kind::N, Guard::None),
    ("notify_retry", Kind::N, Guard::None),
    ("notify_give_up", Kind::N, Guard::None),
    ("give_up_old_notify_rows", Kind::N, Guard::None),
    ("reseal_notify", Kind::R, Guard::None),
    // runs.rs
    ("insert_run", Kind::R, Guard::None),
    ("update_run", Kind::R, Guard::First(runs::UPDATE_RUN)),
    ("prune_runs", Kind::S, Guard::First(spaces::LOCK_SPACE)),
    ("set_deployment_run", Kind::R, Guard::None),
    // The gate of a space's runs over several nodes (C84).
    (
        "request_run",
        Kind::C,
        Guard::First(members::PLACE_PLACEMENT),
    ),
    ("take_run", Kind::C, Guard::First(members::PLACE_PLACEMENT)),
    ("update_run_as", Kind::R, Guard::First(runs::UPDATE_RUN_AS)),
    ("set_run_deadline", Kind::R, Guard::None),
    ("move_run", Kind::R, Guard::None),
    ("insert_output", Kind::R, Guard::None),
    (
        "insert_output_as",
        Kind::O,
        Guard::First(runs::LOCK_HELD_RUN),
    ),
    ("publish_output", Kind::S, Guard::First(spaces::LOCK_SPACE)),
    (
        "publish_output_as",
        Kind::S,
        Guard::First(spaces::LOCK_SPACE),
    ),
    (
        "activate_job_version",
        Kind::S,
        Guard::First(spaces::LOCK_SPACE),
    ),
    (
        "activate_job_version_with",
        Kind::S,
        Guard::First(spaces::LOCK_SPACE),
    ),
    ("delete_output", Kind::S, Guard::First(spaces::LOCK_SPACE)),
    ("put_stray_unit", Kind::N, Guard::None),
    ("delete_stray_unit", Kind::R, Guard::None),
    // schedules.rs
    ("forget_schedule_nexts", Kind::R, Guard::None),
    ("set_schedule_next", Kind::R, Guard::None),
    (
        "set_schedule_paused",
        Kind::S,
        Guard::First(spaces::LOCK_SPACE),
    ),
    ("fire_schedule", Kind::R, Guard::First(schedules::FIRE)),
    ("fire_run", Kind::C, Guard::First(members::PLACE_PLACEMENT)),
    ("reset_schedule_mark", Kind::R, Guard::None),
    // variants.rs: one transaction per space, each under its guard.
    (
        "purge_gone_variants",
        Kind::B,
        Guard::First(spaces::LOCK_SPACE),
    ),
    // backends.rs
    (
        "record_backends_at_start",
        Kind::K,
        Guard::Advisory(backends::FIRST_START.0),
    ),
    (
        "assign_before_first_start",
        Kind::K,
        Guard::Advisory(backends::FIRST_START.0),
    ),
    (
        "sync_backends",
        Kind::R,
        Guard::First(backends::ADD_BACKEND),
    ),
    ("set_backend_state", Kind::R, Guard::None),
    (
        "update_space_moved",
        Kind::S,
        Guard::First(spaces::LOCK_SPACE),
    ),
    ("assign_unassigned", Kind::N, Guard::None),
    // A backend assigned writes the space's number too: the space's row
    // is locked before the placement row (stage 5, piece 5.2c2).
    (
        "record_space_backend",
        Kind::S,
        Guard::First(spaces::LOCK_SPACE),
    ),
    (
        "set_space_backend",
        Kind::S,
        Guard::First(spaces::LOCK_SPACE),
    ),
    ("move_queued_runs", Kind::R, Guard::None),
    ("record_protections", Kind::R, Guard::None),
    // rebuilds.rs
    (
        "insert_rebuild",
        Kind::R,
        Guard::First(rebuilds::INSERT_REBUILD),
    ),
    ("update_rebuild_space", Kind::R, Guard::None),
    ("finish_rebuild", Kind::R, Guard::None),
    ("end_rebuild", Kind::R, Guard::None),
    // remains.rs
    (
        "delete_space_leaving",
        Kind::P,
        Guard::First(spaces::LOCK_SPACE_TO_DELETE),
    ),
    ("insert_remain", Kind::R, Guard::None),
    ("note_remain_try", Kind::R, Guard::None),
    (
        "delete_remain",
        Kind::O,
        Guard::First(remains::LOCK_UID_OF_REMAINS),
    ),
    ("update_rebuild_space_remains", Kind::R, Guard::None),
    // remote.rs
    ("insert_remote_instance", Kind::R, Guard::None),
    // The count of a backend's open rows decides: the locks of C37 in
    // their order, the space's row first.
    (
        "insert_counted_remote_instance",
        Kind::O,
        Guard::First(remote::SHARE_SPACE),
    ),
    ("change_remote_instance", Kind::R, Guard::None),
    ("take_remote_instance", Kind::R, Guard::None),
    ("delete_ended_remote_instances", Kind::R, Guard::None),
    ("set_member_pod", Kind::R, Guard::None),
    ("set_remote_sweep", Kind::R, Guard::None),
    // placement.rs: every decision about a space's entries is made under
    // the lock of the space's placement row, made if absent (C84, C99).
    (
        "claim_place",
        Kind::C,
        Guard::First(members::PLACE_PLACEMENT),
    ),
    (
        "release_place",
        Kind::C,
        Guard::First(members::PLACE_PLACEMENT),
    ),
    (
        "shrink_place",
        Kind::C,
        Guard::First(members::PLACE_PLACEMENT),
    ),
    (
        "restamp_place",
        Kind::C,
        Guard::First(members::PLACE_PLACEMENT),
    ),
    (
        "declare_place",
        Kind::C,
        Guard::First(members::PLACE_PLACEMENT),
    ),
    (
        "make_place",
        Kind::C,
        Guard::First(members::PLACE_PLACEMENT),
    ),
    (
        "raise_wanted",
        Kind::C,
        Guard::First(members::PLACE_PLACEMENT),
    ),
    (
        "set_own_entries",
        Kind::C,
        Guard::First(members::PLACE_PLACEMENT),
    ),
    // The holder of a space is written under the placement row's lock
    // (piece 5.2c3).
    (
        "hold_space",
        Kind::C,
        Guard::First(members::PLACE_PLACEMENT),
    ),
    (
        "free_space",
        Kind::C,
        Guard::First(members::PLACE_PLACEMENT),
    ),
    // The janitor frees the holder of an ended member under its lease and
    // the placement row's lock (piece 5.2d3).
    (
        "free_ended_holder",
        Kind::C,
        Guard::First(members::PLACE_PLACEMENT),
    ),
    // A later process of a node takes back the spaces its earlier member
    // holds, under the locks of their placement rows (C100).
    (
        "take_back_spaces",
        Kind::C,
        Guard::First(placement::LOCK_HELD_OF_NODE),
    ),
    // A draining member's departure from a space it holds (piece 5.2e1).
    (
        "free_drained_holder",
        Kind::C,
        Guard::First(members::PLACE_PLACEMENT),
    ),
    // One statement, conditional on the row: the confirmation is recorded
    // once (C98).
    ("confirm_several_nodes", Kind::R, Guard::None),
];

/// The kind and guard of a method; `None` for one the table leaves out.
pub fn of(method: &str) -> Option<(Kind, Guard)> {
    KINDS
        .iter()
        .find(|(name, _, _)| *name == method)
        .map(|(_, kind, guard)| (*kind, *guard))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_method_is_named_once_and_its_guard_fits_its_kind() {
        let mut names: Vec<&str> = KINDS.iter().map(|(name, _, _)| *name).collect();
        names.sort_unstable();
        let count = names.len();
        names.dedup();
        assert_eq!(names.len(), count, "a method is named twice");
        for (name, kind, guard) in KINDS {
            match kind {
                Kind::S | Kind::O | Kind::P | Kind::C => {
                    assert!(
                        matches!(guard, Guard::First(_)),
                        "{name}: {kind:?} needs a row"
                    )
                }
                Kind::K => assert!(matches!(guard, Guard::Advisory(_)), "{name}"),
                Kind::R | Kind::N | Kind::B => {
                    assert!(!matches!(guard, Guard::Advisory(_)), "{name}")
                }
            }
            if let Guard::First(text) = guard
                && matches!(kind, Kind::O | Kind::P)
            {
                assert!(text.contains(" FOR "), "{name}: {text}");
            }
        }
    }
}
