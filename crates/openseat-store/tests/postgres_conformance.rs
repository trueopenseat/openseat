//! The Postgres store (stage 5, pieces 5.1-B1 and 5.1-B2): every
//! conformance case, by name, and what is specific to Postgres: P1 to P5,
//! the start checks, the retry wrapper, the guards and the schema.
//!
//! The server is described by the file that `OPENSEAT_TEST_POSTGRES`
//! names, as `key = value` lines:
//!
//! ```text
//! host = localhost
//! port = 5432
//! admin_user = postgres
//! admin_password_file = /path/to/a/file
//! admin_database = postgres
//! tls = verify-full          # or verify-ca, or disable for a socket
//! tls_ca_file = /path/to/ca.crt
//! other_name = 127.0.0.1     # optional: the server under a name its
//!                            # certificate does not hold
//! ```
//!
//! The administrative role must be a superuser. The tests drop and make
//! the database `openseat_test` and the roles named `openseat_t_…`; each
//! case gets a role and a schema of its own there. Without the variable
//! every test that needs the server writes one line naming it to the
//! terminal, past the harness's capture, and passes; the test
//! `a_server_is_named_unless_the_postgres_tests_are_skipped` fails unless
//! `OPENSEAT_SKIP_POSTGRES=1` says that they are skipped on purpose, as
//! CI's jobs without a server do (L-9 of the review of 5.1-C2).

use openseat_store::conformance::{self, schema::differences};
use openseat_store::model::{
    AttemptPolicy, DeviceCode, DeviceCodeId, DeviceCodeState, DevicePoll, DeviceStart,
    DeviceStartLimit, Environment, EnvironmentKind, EnvironmentState, Group, LOCAL_SOURCE,
    LoginReservation, LoginReservations, SamlCaps, SamlRequest, ServerRole, Session, Token, User,
};
use openseat_store::model::{
    AuthCode, AuthCodeId, ContentSession, ContentSessionId, Identity, IdentityId,
};
use openseat_store::postgres::kinds::{Guard, KINDS};
use openseat_store::postgres::tx::{ADVISORY_LOCK, ADVISORY_LOCK_SHARED};
use openseat_store::postgres::{
    Fault, Migrations, Password, PgSettings, PgStore, Point, TlsMode, UNIQUE_KEYS,
};
use openseat_store::repo::{
    BackendRepo, DashboardRepo, EnvironmentRepo, EventRepo, GalaxyRepo, GroupRepo, HostAccountRepo,
    LeaseRepo, ProviderRepo, RemoteRepo, ReviewRepo, RoleRepo, SamlRepo, SessionRepo, SpaceRepo,
    StoreError, TokenRepo, UserRepo, VariantRepo, VolumeRepo,
};
use openseat_store::sqlite::SqliteStore;
use openseat_store::testing_galaxies::UNDO_ON_POSTGRES;
use openseat_store::{LeaseTiming, lease_clock};
use openseat_types::api::tokens::TokenForm;
use openseat_types::event::Event;
use openseat_types::id::{EventId, GroupId, SessionId, TokenId, UserId};
use openseat_types::permissions::RoleKind;
use sqlx::Connection;
use sqlx::postgres::{PgConnectOptions, PgConnection, PgSslMode};
use std::collections::BTreeSet;
use std::future::Future;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::Duration;

#[path = "postgres_calls/mod.rs"]
mod calls;
#[path = "postgres_members/mod.rs"]
mod members;
#[path = "postgres_placement/mod.rs"]
mod placement;
#[path = "postgres_races/mod.rs"]
mod races;
#[path = "role_keys/mod.rs"]
mod role_keys;

const NOW: i64 = 1_800_000_000_000;
const DATABASE: &str = "openseat_test";

// ---------------------------------------------------------------------
// The server and a schema for each case.

struct Server {
    host: String,
    port: u16,
    admin_user: String,
    admin_password: String,
    admin_database: String,
    tls: TlsMode,
    ca: Option<PathBuf>,
    other_name: Option<String>,
}

fn read_config(path: &std::path::Path) -> Server {
    let text = std::fs::read_to_string(path)
        .unwrap_or_else(|e| panic!("cannot read the file OPENSEAT_TEST_POSTGRES names: {e}"));
    let mut values = std::collections::BTreeMap::new();
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let (key, value) = line
            .split_once('=')
            .unwrap_or_else(|| panic!("a line of the server's file is not `key = value`"));
        values.insert(key.trim().to_owned(), value.trim().to_owned());
    }
    let get = |key: &str| {
        values
            .get(key)
            .cloned()
            .unwrap_or_else(|| panic!("the server's file has no `{key}`"))
    };
    let password_file = get("admin_password_file");
    let admin_password = std::fs::read_to_string(&password_file)
        .unwrap_or_else(|e| panic!("cannot read the administrative password's file: {e}"))
        .trim_end_matches(['\n', '\r'])
        .to_owned();
    Server {
        host: get("host"),
        port: get("port").parse().expect("a port number"),
        admin_user: get("admin_user"),
        admin_password,
        admin_database: values
            .get("admin_database")
            .cloned()
            .unwrap_or_else(|| "postgres".to_owned()),
        tls: match values.get("tls").map(String::as_str) {
            None | Some("verify-full") => TlsMode::VerifyFull,
            Some("verify-ca") => TlsMode::VerifyCa,
            Some("disable") => TlsMode::Disable,
            Some(_) => panic!("`tls` is verify-full, verify-ca or disable"),
        },
        ca: values.get("tls_ca_file").map(PathBuf::from),
        other_name: values.get("other_name").cloned(),
    }
}

/// The server, or `None` with the reason printed when there is none and
/// none is required.
fn server() -> Option<&'static Server> {
    static SERVER: OnceLock<Option<Server>> = OnceLock::new();
    let server = SERVER.get_or_init(|| {
        std::env::var_os("OPENSEAT_TEST_POSTGRES")
            .map(|path| read_config(std::path::Path::new(&path)))
    });
    if server.is_none() {
        say_skipped();
    }
    server.as_ref()
}

/// One line per skipped test, written to the terminal itself: the test
/// harness captures `eprintln!`, so a run without a server would look as
/// if everything passed (B2-7 of the review of 5.1-B2).
fn say_skipped() {
    use std::io::Write;
    let test = std::thread::current().name().unwrap_or("a test").to_owned();
    let _ = writeln!(
        std::io::stderr(),
        "skipped: {test}: OPENSEAT_TEST_POSTGRES names no Postgres server"
    );
}

/// The one test that fails without a server, unless
/// `OPENSEAT_SKIP_POSTGRES=1` says the Postgres tests are skipped on
/// purpose: the others skip with a line each, so a run without a server
/// is never all green by accident.
#[test]
fn a_server_is_named_unless_the_postgres_tests_are_skipped() {
    let skipped = std::env::var("OPENSEAT_SKIP_POSTGRES").as_deref() == Ok("1");
    let named = std::env::var_os("OPENSEAT_TEST_POSTGRES").is_some();
    assert!(
        named || skipped,
        "OPENSEAT_TEST_POSTGRES names no server, and OPENSEAT_SKIP_POSTGRES is not 1: the \
         Postgres tests did not run"
    );
}

fn admin_options(server: &Server, database: &str) -> PgConnectOptions {
    let mut options = PgConnectOptions::new_without_pgpass()
        .host(&server.host)
        .port(server.port)
        .username(&server.admin_user)
        .password(&server.admin_password)
        .database(database)
        .ssl_mode(match server.tls {
            TlsMode::VerifyFull => PgSslMode::VerifyFull,
            TlsMode::VerifyCa => PgSslMode::VerifyCa,
            TlsMode::Disable => PgSslMode::Disable,
        });
    if let Some(ca) = &server.ca {
        options = options.ssl_root_cert(ca);
    }
    options
}

async fn admin(server: &Server, database: &str) -> PgConnection {
    PgConnection::connect_with(&admin_options(server, database))
        .await
        .expect("the administrative role connects")
}

/// Drops what an earlier run left, and makes the database, once.
const DROP_DATABASE: &str = "DROP DATABASE IF EXISTS openseat_test WITH (FORCE)";

const DROP_ROLES: &str = "DO $$ DECLARE r text; BEGIN
        FOR r IN SELECT rolname FROM pg_roles WHERE rolname LIKE 'openseat\\_t\\_%'
        LOOP EXECUTE format('DROP ROLE %I', r); END LOOP;
    END $$";

const CREATE_DATABASE: &str = "CREATE DATABASE openseat_test";

async fn prepared(server: &Server) {
    static PREPARED: tokio::sync::OnceCell<()> = tokio::sync::OnceCell::const_new();
    PREPARED
        .get_or_init(|| async {
            let mut conn = admin(server, &server.admin_database).await;
            sqlx::raw_sql(DROP_DATABASE)
                .execute(&mut conn)
                .await
                .unwrap();
            sqlx::raw_sql(DROP_ROLES).execute(&mut conn).await.unwrap();
            sqlx::raw_sql(CREATE_DATABASE)
                .execute(&mut conn)
                .await
                .unwrap();
            let _ = conn.close().await;
        })
        .await;
}

/// Makes a role, and a schema that `owner` owns, and gives the role the
/// search path `path`. Every name is bound, and quoted by the server.
const MAKE_CASE: &str = "CREATE FUNCTION pg_temp.make_case(role text, password text,
        schema text, owner text, path text[]) RETURNS void LANGUAGE plpgsql AS $$
    BEGIN
        EXECUTE format('CREATE ROLE %I LOGIN PASSWORD %L', role, password);
        EXECUTE format('CREATE SCHEMA %I AUTHORIZATION %I', schema, owner);
        EXECUTE format('GRANT USAGE, CREATE ON SCHEMA %I TO %I', schema, role);
        EXECUTE format('ALTER ROLE %I SET search_path = %s', role,
            (SELECT string_agg(quote_ident(p), ', ') FROM unnest(path) AS p));
    END $$";

/// A role and a schema of one case.
struct Case {
    server: &'static Server,
    role: String,
    schema: String,
    password: String,
}

/// How a case's role and schema are made.
#[derive(Default)]
struct Shape {
    /// The schema is the administrative role's.
    owned_by_admin: bool,
    /// Further schemas on the role's search path.
    also: Vec<String>,
}

fn random_hex() -> String {
    uuid_hex(&EventId::new().to_string())
}

fn uuid_hex(text: &str) -> String {
    text.chars().filter(char::is_ascii_hexdigit).collect()
}

async fn case_shaped(shape: Shape) -> Option<Case> {
    let server = server()?;
    prepared(server).await;
    Some(case_on(server, shape).await)
}

/// A case on `server`, whose test database exists.
async fn case_on(server: &'static Server, shape: Shape) -> Case {
    let id = random_hex();
    let case = Case {
        server,
        role: format!("openseat_t_{id}"),
        schema: format!("s_{id}"),
        password: random_hex(),
    };
    let mut conn = admin(server, DATABASE).await;
    sqlx::raw_sql(MAKE_CASE).execute(&mut conn).await.unwrap();
    let owner = if shape.owned_by_admin {
        server.admin_user.clone()
    } else {
        case.role.clone()
    };
    let mut path = vec![case.schema.clone()];
    path.extend(shape.also);
    sqlx::query("SELECT pg_temp.make_case($1, $2, $3, $4, $5)")
        .bind(&case.role)
        .bind(&case.password)
        .bind(&case.schema)
        .bind(&owner)
        .bind(&path)
        .execute(&mut conn)
        .await
        .unwrap();
    let _ = conn.close().await;
    case
}

async fn case() -> Option<Case> {
    case_shaped(Shape::default()).await
}

impl Case {
    fn settings(&self) -> PgSettings {
        let server = self.server;
        let mut settings = PgSettings::new(server.host.clone());
        settings.port = server.port;
        settings.name = DATABASE.to_owned();
        settings.user = self.role.clone();
        settings.schema = self.schema.clone();
        settings.password = Some(Password::new(self.password.clone()));
        settings.tls = server.tls;
        settings.ca = server.ca.clone();
        settings.connect_timeout = Duration::from_secs(30);
        settings
    }

    async fn open(&self) -> PgStore {
        PgStore::open(&self.settings(), NOW)
            .await
            .expect("the store opens")
    }

    /// The administrative role on the case's schema.
    async fn admin(&self) -> PgConnection {
        let mut conn = admin(self.server, DATABASE).await;
        sqlx::query("SELECT set_config('search_path', $1, false)")
            .bind(&self.schema)
            .execute(&mut conn)
            .await
            .unwrap();
        conn
    }
}

/// A store on a fresh schema; `None` without a server.
async fn fresh() -> Option<PgStore> {
    Some(case().await?.open().await)
}

// ---------------------------------------------------------------------
// The conformance cases, by name: `conformance::run` whole.

macro_rules! cases {
    ($($name:ident => $case:path),* $(,)?) => {
        $(
            #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
            async fn $name() {
                let Some(store) = fresh().await else { return };
                Box::pin($case(&store)).await;
            }
        )*
    };
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn crud_all_events_forward() {
    let Some(store) = fresh().await else { return };
    conformance::crud::all_events_forward(&store.into()).await;
}

// Cases of `conformance::run`, each on a fresh schema; the two that take
// an expectation follow, with Postgres's. The list is kept by hand, and
// some cases of `run` are not in it.
cases! {
    roles_the_six_seeded_roles_read_as_the_seeded_sets =>
        conformance::roles::the_six_seeded_roles_read_as_the_seeded_sets,
    roles_a_role_is_made_changed_and_deleted_and_each_write_moves_the_access_revision_once =>
        conformance::roles::a_role_is_made_changed_and_deleted_and_each_write_moves_the_access_revision_once,
    roles_a_kind_holds_sixty_four_roles_at_most =>
        conformance::roles::a_kind_holds_sixty_four_roles_at_most,
    roles_names_are_unique_within_a_kind => conformance::roles::names_are_unique_within_a_kind,
    roles_a_locked_or_seeded_role_keeps_what_the_design_fixes =>
        conformance::roles::a_locked_or_seeded_role_keeps_what_the_design_fixes,
    roles_references_between_roles_must_exist_and_hold_them_back =>
        conformance::roles::references_between_roles_must_exist_and_hold_them_back,
    roles_a_group_holds_one_server_role_given_on_the_revisions_read =>
        conformance::roles::a_group_holds_one_server_role_given_on_the_revisions_read,
    roles_a_role_has_the_shape_of_the_design =>
        conformance::roles::a_role_has_the_shape_of_the_design,
    roles_a_custom_key_is_given_to_an_account_and_a_rule_and_read_back =>
        conformance::roles::a_custom_key_is_given_to_an_account_and_a_rule_and_read_back,
    roles_a_custom_key_that_names_no_role_is_refused =>
        conformance::roles::a_custom_key_that_names_no_role_is_refused,
    races_two_roles_made_at_once_at_the_limit_leave_sixty_four =>
        conformance::races::two_roles_made_at_once_at_the_limit_leave_sixty_four,
    races_a_role_deleted_while_it_is_given_leaves_nothing_naming_it =>
        conformance::races::a_role_deleted_while_it_is_given_leaves_nothing_naming_it,
    races_a_role_deleted_while_a_group_is_given_it_leaves_no_group_naming_it =>
        conformance::races::a_role_deleted_while_a_group_is_given_it_leaves_no_group_naming_it,
    roles_deleting_a_role_revokes_the_tokens_that_name_it =>
        conformance::roles::deleting_a_role_revokes_the_tokens_that_name_it,
    roles_a_refused_delete_revokes_nothing => conformance::roles::a_refused_delete_revokes_nothing,
    roles_a_delete_with_a_replacement_revokes_too =>
        conformance::roles::a_delete_with_a_replacement_revokes_too,
    roles_the_tokens_of_a_role_are_counted_and_listed_to_a_limit =>
        conformance::roles::the_tokens_of_a_role_are_counted_and_listed_to_a_limit,
    roles_a_token_naming_a_missing_role_is_not_written =>
        conformance::roles::a_token_naming_a_missing_role_is_not_written,
    races_a_role_deleted_while_a_token_naming_it_is_made_leaves_no_such_token =>
        conformance::races::a_role_deleted_while_a_token_naming_it_is_made_leaves_no_such_token,
    races_two_owners_who_remove_each_other_leave_one =>
        conformance::races::two_owners_who_remove_each_other_leave_one,
    races_a_galaxy_and_a_space_that_take_one_prefix_do_not_both_win =>
        conformance::races::a_galaxy_and_a_space_that_take_one_prefix_do_not_both_win,
    races_two_writes_of_one_member_do_not_overwrite_each_other =>
        conformance::races::two_writes_of_one_member_do_not_overwrite_each_other,
    races_a_member_is_not_given_a_role_that_is_being_deleted =>
        conformance::races::a_member_is_not_given_a_role_that_is_being_deleted,
    races_a_member_and_the_delete_of_its_account_leave_no_row =>
        conformance::races::a_member_and_the_delete_of_its_account_leave_no_row,
    races_an_owner_who_leaves_while_the_other_is_disabled_is_noticed =>
        conformance::races::an_owner_who_leaves_while_the_other_is_disabled_is_noticed,
    races_an_owner_who_leaves_while_the_other_is_deleted_is_noticed =>
        conformance::races::an_owner_who_leaves_while_the_other_is_deleted_is_noticed,
    races_a_galaxy_and_the_delete_of_its_owner_are_in_one_order =>
        conformance::races::a_galaxy_and_the_delete_of_its_owner_are_in_one_order,
    races_a_galaxy_is_not_filled_past_its_bound =>
        conformance::races::a_galaxy_is_not_filled_past_its_bound,
    races_a_galaxy_is_not_deleted_under_a_new_space =>
        conformance::races::a_galaxy_is_not_deleted_under_a_new_space,
    races_an_offer_is_accepted_once =>
        conformance::races::an_offer_is_accepted_once,
    races_two_writers_at_once_are_one =>
        conformance::races::two_writers_at_once_are_one,
    races_a_volume_deleted_while_it_is_mounted =>
        conformance::races::a_volume_deleted_while_it_is_mounted,
    races_quotas_together_never_pass_the_bound =>
        conformance::races::quotas_together_never_pass_the_bound,
    races_volumes_made_at_once_share_no_group =>
        conformance::races::volumes_made_at_once_share_no_group,
    volumes_a_volume_goes_only_through_its_states =>
        conformance::volumes::a_volume_goes_only_through_its_states,
    volumes_a_newer_measure_of_a_volume_stays =>
        conformance::volumes::a_newer_measure_of_a_volume_stays,
    volumes_a_volume_is_held_for_its_time =>
        conformance::volumes::a_volume_is_held_for_its_time,
    volumes_a_volume_is_stored_as_it_was_asked =>
        conformance::volumes::a_volume_is_stored_as_it_was_asked,
    volumes_bounds_and_room_hold =>
        conformance::volumes::bounds_and_room_hold,
    volumes_a_group_and_a_project_are_of_one_volume =>
        conformance::volumes::a_group_and_a_project_are_of_one_volume,
    volumes_one_writer_unless_they_are_shared =>
        conformance::volumes::one_writer_unless_they_are_shared,
    volumes_a_mount_needs_its_galaxy_and_its_backend =>
        conformance::volumes::a_mount_needs_its_galaxy_and_its_backend,
    volumes_a_space_has_eight_mounts_at_paths_of_their_own =>
        conformance::volumes::a_space_has_eight_mounts_at_paths_of_their_own,
    volumes_a_volume_in_use_stays =>
        conformance::volumes::a_volume_in_use_stays,
    volumes_a_mount_that_ends_leaves_its_former_user =>
        conformance::volumes::a_mount_that_ends_leaves_its_former_user,
    volumes_a_former_user_is_forgotten_once =>
        conformance::volumes::a_former_user_is_forgotten_once,
    volumes_a_former_writer_keeps_the_next_one_out =>
        conformance::volumes::a_former_writer_keeps_the_next_one_out,
    volumes_every_mount_of_a_space_leaves_its_row =>
        conformance::volumes::every_mount_of_a_space_leaves_its_row,
    volumes_a_hard_quota_is_never_over =>
        conformance::volumes::a_hard_quota_is_never_over,
    races_sharing_turned_off_under_a_second_writer =>
        conformance::races::sharing_turned_off_under_a_second_writer,
    races_a_volume_restored_at_the_end_of_its_hold =>
        conformance::races::a_volume_restored_at_the_end_of_its_hold,
    races_a_mount_under_a_move_of_its_space =>
        conformance::races::a_mount_under_a_move_of_its_space,
    races_a_mount_under_a_change_of_the_backend =>
        conformance::races::a_mount_under_a_change_of_the_backend,
    volumes_a_volume_is_made_with_the_ids_of_its_kind =>
        conformance::volumes::a_volume_is_made_with_the_ids_of_its_kind,
    volumes_a_space_with_work_under_way_gets_no_mount =>
        conformance::volumes::a_space_with_work_under_way_gets_no_mount,
    roles_a_space_s_access_is_written_together =>
        conformance::roles::a_space_s_access_is_written_together,
    crud_users => conformance::crud::users,
    crud_spaces => conformance::crud::spaces,
    crud_a_write_gives_no_space_to_a_galaxy => conformance::crud::a_write_of_a_space_gives_it_to_no_galaxy,
    crud_addresses => conformance::crud::addresses,
    crud_content_sessions_of_addresses => conformance::crud::content_sessions_of_addresses,
    crud_leases => conformance::crud::leases,
    crud_events => conformance::crud::events,
    crud_groups_and_identities => conformance::crud::groups_and_identities,
    crud_groups_of_a_source => conformance::crud::groups_of_a_source,
    crud_the_last_identity_takes_its_groups =>
        conformance::crud::the_last_identity_takes_its_groups,
    crud_provider_records => conformance::crud::provider_records,
    crud_device_codes => conformance::crud::device_codes,
    crud_device_code_starts => conformance::crud::device_code_starts,
    crud_tokens => conformance::crud::tokens,
    crud_login_attempts => conformance::crud::login_attempts,
    crud_reserved_login_attempts => conformance::crud::reserved_login_attempts,
    crud_sessions => conformance::crud::sessions,
    crud_dashboard_tokens => conformance::crud::dashboard_tokens,
    crud_reviews => conformance::crud::reviews,
    crud_access_rules => conformance::crud::access_rules,
    crud_secrets => conformance::crud::secrets,
    crud_bundles_and_deployments => conformance::crud::bundles_and_deployments,
    crud_changes => conformance::crud::changes,
    crud_versions => conformance::crud::versions,
    crud_serving_uploaded => conformance::crud::serving_uploaded,
    crud_served_trees => conformance::crud::served_trees,
    crud_typeless_spaces_and_external_names =>
        conformance::crud::typeless_spaces_and_external_names,
    crud_foreign_bundles => conformance::crud::foreign_bundles,
    crud_secrets_changed_together => conformance::crud::secrets_changed_together,
    generated_a_generated_value_is_stored_once =>
        conformance::generated::a_generated_value_is_stored_once,
    cargo_caches_a_generation_starts_at_zero_and_only_grows =>
        conformance::cargo_caches::a_generation_starts_at_zero_and_only_grows,
    races_two_clearings_at_once_give_two_generations =>
        conformance::races::two_clearings_at_once_give_two_generations,
    generated_a_value_made_at_once_is_one => conformance::generated::a_value_made_at_once_is_one,
    runs_runs => conformance::runs::runs,
    runs_a_runs_values_are_kept => conformance::runs::a_runs_values_are_kept,
    runs_outputs_and_the_pointer => conformance::runs::outputs_and_the_pointer,
    runs_an_old_run_never_replaces_newer_output =>
        conformance::runs::an_old_run_never_replaces_newer_output,
    runs_a_job_plan_is_stored_as_it_is => conformance::runs::a_job_plan_is_stored_as_it_is,
    runs_pruning_runs => conformance::runs::pruning_runs,
    runs_a_cancelled_runs_output_is_not_published =>
        conformance::runs::a_cancelled_runs_output_is_not_published,
    runs_stray_units => conformance::runs::stray_units,
    runs_a_variant_publishes_only_with_its_present_values =>
        conformance::runs::a_variant_publishes_only_with_its_present_values,
    runs_an_activation_refreshes_and_keeps_a_removed_variant =>
        conformance::runs::an_activation_refreshes_and_keeps_a_removed_variant,
    schedules_the_row_follows_the_settings => conformance::schedules::the_row_follows_the_settings,
    schedules_a_firing_moves_the_mark_once => conformance::schedules::a_firing_moves_the_mark_once,
    schedules_a_firing_passes_the_gate => conformance::schedules::a_firing_passes_the_gate,
    runs_a_request_passes_the_gate => conformance::runs::a_request_passes_the_gate,
    runs_a_waiting_run_is_taken_once => conformance::runs::a_waiting_run_is_taken_once,
    runs_a_migration_is_taken_for_its_deployment_and_alone => conformance::runs::a_migration_is_taken_for_its_deployment_and_alone,
    runs_a_version_has_migrated_when_a_row_says_so => conformance::runs::a_version_has_migrated_when_a_row_says_so,
    runs_a_run_s_deadline_is_recorded_by_its_holder_only =>
        conformance::runs::a_run_s_deadline_is_recorded_by_its_holder_only,
    runs_a_run_is_ended_by_its_holder_only => conformance::runs::a_run_is_ended_by_its_holder_only,
    runs_a_run_is_changed_by_its_holder_only =>
        conformance::runs::a_run_is_changed_by_its_holder_only,
    runs_a_living_member_s_run_is_not_moved =>
        conformance::runs::a_living_member_s_run_is_not_moved,
    runs_a_moved_run_takes_its_pods_row => conformance::runs::a_moved_run_takes_its_pods_row,
    runs_an_output_is_written_by_its_runs_holder_only =>
        conformance::runs::an_output_is_written_by_its_runs_holder_only,
    runs_a_lone_member_takes_the_run_of_a_one_node_space =>
        conformance::runs::a_lone_member_takes_the_run_of_a_one_node_space,
    schedules_a_look_reads_only_the_schedules_that_are_due =>
        conformance::schedules::a_look_reads_only_the_schedules_that_are_due,
    schedules_each_variant_has_a_schedule_of_its_own =>
        conformance::schedules::each_variant_has_a_schedule_of_its_own,
    mail_settings_and_the_outbox_written_with_a_run_s_end =>
        conformance::mail::settings_and_the_outbox_written_with_a_run_s_end,
    mail_a_follow_mail_has_no_run => conformance::mail::a_follow_mail_has_no_run,
    mail_a_space_with_a_full_outbox_gets_no_more_rows =>
        conformance::mail::a_space_with_a_full_outbox_gets_no_more_rows,
    mail_hourly_counts_and_the_switch_of_a_user =>
        conformance::mail::hourly_counts_and_the_switch_of_a_user,
    mail_a_variant_has_mail_settings_of_its_own =>
        conformance::mail::a_variant_has_mail_settings_of_its_own,
    crud_environments => conformance::crud::environments,
    crud_rust_environment => conformance::crud::rust_environment,
    members_one_member_from_join_to_leave => conformance::members::one_member_from_join_to_leave,
    members_a_host_mark_above_the_signed_range =>
        conformance::members::a_host_mark_above_the_signed_range,
    members_names_have_a_bound => conformance::members::names_have_a_bound,
    members_draining_and_leaving => conformance::members::draining_and_leaving_among_members,
    members_the_succession => conformance::members::the_succession,
    members_leases_of_members => conformance::members::leases_of_members,
    members_a_member_is_seen_declared_gone_and_cleaned =>
        conformance::members::a_member_is_seen_declared_gone_and_cleaned,
    members_joining_beside_other_members => conformance::members::joining_beside_other_members,
    members_a_cleaning_names_the_deployments_it_failed =>
        conformance::members::a_cleaning_names_the_deployments_it_failed,
    members_a_cleaned_member_s_pods_are_its_cleaners =>
        conformance::members::a_cleaned_member_s_pods_are_its_cleaners,
    integrations_integrations_and_connections =>
        conformance::integrations::integrations_and_connections,
    integrations_sources_and_removal => conformance::integrations::sources_and_removal,
    integrations_following_a_source => conformance::integrations::following_a_source,
    integrations_attachments_and_grants => conformance::integrations::attachments_and_grants,
    integrations_what_removes_grants_and_attachments =>
        conformance::integrations::what_removes_grants_and_attachments,
    integrations_self_access_and_approval => conformance::integrations::self_access_and_approval,
    crud_deleting_a_space_with_all_it_owns => conformance::crud::deleting_a_space_with_all_it_owns,
    crud_deleting_a_user => conformance::crud::deleting_a_user,
    backends_backends_and_their_states => conformance::backends::backends_and_their_states,
    backends_the_backend_of_a_space_version_run_and_environment =>
        conformance::backends::the_backend_of_a_space_version_run_and_environment,
    backends_assigning_what_has_no_backend => conformance::backends::assigning_what_has_no_backend,
    backends_one_running_rebuild => conformance::backends::one_running_rebuild,
    backends_deleting_what_a_rebuild_names => conformance::backends::deleting_what_a_rebuild_names,
    backends_a_move_activates_and_changes_the_backend_at_once =>
        conformance::backends::a_move_activates_and_changes_the_backend_at_once,
    backends_queued_runs_follow_a_move =>
        conformance::backends::queued_runs_follow_a_move,
    backends_a_rebuild_locks_a_space_as_a_request_does =>
        conformance::backends::a_rebuild_locks_a_space_as_a_request_does,
    backends_ending_a_rebuild_with_its_waiting_spaces =>
        conformance::backends::ending_a_rebuild_with_its_waiting_spaces,
    backends_the_next_rebuild_by_creation_time_and_id =>
        conformance::backends::the_next_rebuild_by_creation_time_and_id,
    crud_user_numbers_token_forms_and_sign_in_times =>
        conformance::crud::user_numbers_token_forms_and_sign_in_times,
    host_accounts_several_counts_in_one_step =>
        conformance::host_accounts::several_counts_in_one_step,
    host_accounts_identities_sharing_a_uid_or_a_name =>
        conformance::host_accounts::identities_sharing_a_uid_or_a_name,
    concurrency_one_lease_two_holders => conformance::concurrency::one_lease_two_holders,
    concurrency_one_row_two_writers => conformance::concurrency::one_row_two_writers,
    concurrency_two_administrators => conformance::concurrency::two_administrators_cannot_take_each_other_away,
    concurrency_two_administrators_deleting => conformance::concurrency::two_administrators_cannot_delete_each_other_away,
    concurrency_a_retry_after_a_conflict_succeeds =>
        conformance::concurrency::a_retry_after_a_conflict_succeeds,
    concurrency_a_write_repeated_after_an_unknown_outcome =>
        conformance::concurrency::a_write_repeated_after_an_unknown_outcome,
    concurrency_two_deployments_to_one_space =>
        conformance::concurrency::two_deployments_to_one_space,
    concurrency_one_code_used_twice => conformance::concurrency::one_code_used_twice,
    concurrency_one_alias_claimed_for_many_spaces =>
        conformance::concurrency::one_alias_claimed_for_many_spaces,
    concurrency_aliases_added_at_one_moment_stay_within_the_limit =>
        conformance::concurrency::aliases_added_at_one_moment_stay_within_the_limit,
    concurrency_a_name_claimed_as_a_space_and_as_an_alias =>
        conformance::concurrency::a_name_claimed_as_a_space_and_as_an_alias,
    concurrency_one_device_code_decided_and_polled_by_many =>
        conformance::concurrency::one_device_code_decided_and_polled_by_many,
    concurrency_device_codes_started_at_one_moment_stay_within_the_limit =>
        conformance::concurrency::device_codes_started_at_one_moment_stay_within_the_limit,
    concurrency_version_numbers_are_distinct_and_consecutive =>
        conformance::concurrency::version_numbers_are_distinct_and_consecutive,
    concurrency_users_created_at_once_get_distinct_numbers =>
        conformance::concurrency::users_created_at_once_get_distinct_numbers,
    concurrency_no_failed_sign_in_is_lost => conformance::concurrency::no_failed_sign_in_is_lost,
    concurrency_attempts_at_one_moment_pass_only_while_free =>
        conformance::concurrency::attempts_at_one_moment_pass_only_while_free,
    concurrency_every_secret_change_raises_the_revision =>
        conformance::concurrency::every_secret_change_raises_the_revision,
    concurrency_two_schedulers_one_firing => conformance::concurrency::two_schedulers_one_firing,
    concurrency_one_external_name_claimed_by_many =>
        conformance::concurrency::one_external_name_claimed_by_many,
    concurrency_one_held_bundle_under_many_uploads =>
        conformance::concurrency::one_held_bundle_under_many_uploads,
    saml_waiting_requests_and_their_caps => conformance::saml::waiting_requests_and_their_caps,
    saml_refusals_of_a_request_are_counted => conformance::saml::refusals_of_a_request_are_counted,
    saml_a_finished_sign_in_is_one_transaction =>
        conformance::saml::a_finished_sign_in_is_one_transaction,
    saml_one_request_and_one_assertion_finished_by_many =>
        conformance::saml::one_request_and_one_assertion_finished_by_many,
    saml_starts_at_one_moment_stay_within_the_caps =>
        conformance::saml::starts_at_one_moment_stay_within_the_caps,
    types_values_come_back_as_written => conformance::types::values_come_back_as_written,
    types_every_flag_both_ways => conformance::types::every_flag_both_ways,
    types_names_are_ordered_by_bytes => conformance::types::names_are_ordered_by_bytes,
    mail_the_hubs_hourly_count_under_many_writers =>
        conformance::mail::the_hubs_hourly_count_under_many_writers,
    concurrency_sign_in_failures_for_one_name_and_for_the_hub =>
        conformance::concurrency::sign_in_failures_for_one_name_and_for_the_hub,
    concurrency_a_space_s_foreign_bundles_raced_at_their_limit =>
        conformance::concurrency::a_space_s_foreign_bundles_raced_at_their_limit,
    concurrency_version_numbers_round_after_round =>
        conformance::concurrency::version_numbers_round_after_round,
    races_one_deployment_at_a_time_round_after_round =>
        conformance::races::one_deployment_at_a_time_round_after_round,
    races_a_device_grant_is_given_once_round_after_round =>
        conformance::races::a_device_grant_is_given_once_round_after_round,
    races_device_codes_from_many_networks_stay_within_every_limit =>
        conformance::races::device_codes_from_many_networks_stay_within_every_limit,
    races_saml_sign_ins_from_many_networks_stay_within_every_cap =>
        conformance::races::saml_sign_ins_from_many_networks_stay_within_every_cap,
    races_an_activation_and_a_change_of_settings_at_once =>
        conformance::races::an_activation_and_a_change_of_settings_at_once,
    races_a_space_never_serves_an_output_that_is_gone =>
        conformance::races::a_space_never_serves_an_output_that_is_gone,
    races_an_active_version_is_never_deleted =>
        conformance::races::an_active_version_is_never_deleted,
    crud_a_deleted_version_is_never_made_active =>
        conformance::crud::a_deleted_version_is_never_made_active,
    runs_a_stale_activation_writes_nothing => conformance::runs::a_stale_activation_writes_nothing,
    races_a_purge_and_a_variant_coming_back_at_once =>
        conformance::races::a_purge_and_a_variant_coming_back_at_once,
    races_following_and_an_owner_attachment_at_once =>
        conformance::races::following_and_an_owner_attachment_at_once,
    races_a_grant_and_a_detach_or_a_disconnect_at_once =>
        conformance::races::a_grant_and_a_detach_or_a_disconnect_at_once,
    races_a_delete_and_an_insert_that_refers_to_it =>
        conformance::races::a_delete_and_an_insert_that_refers_to_it,
    races_replacements_of_members_at_once => conformance::races::replacements_of_members_at_once,
    races_a_removal_and_a_content_session_at_once =>
        conformance::races::a_removal_and_a_content_session_at_once,
    races_a_pruning_and_a_retry_at_once => conformance::races::a_pruning_and_a_retry_at_once,
    races_a_delete_and_a_deployment_at_once =>
        conformance::races::a_delete_and_a_deployment_at_once,
    races_mail_settings_written_at_once => conformance::races::mail_settings_written_at_once,
    races_the_gate_of_a_space_s_runs_holds_among_many =>
        conformance::races::the_gate_of_a_space_s_runs_holds_among_many,
    races_an_activation_and_a_publication_at_once =>
        conformance::races::an_activation_and_a_publication_at_once,
    races_one_rebuild_of_many_started_at_once =>
        conformance::races::one_rebuild_of_many_started_at_once,
    races_backends_recorded_at_once => conformance::races::backends_recorded_at_once,
    remote_two_takes_at_once_have_one_winner => conformance::remote::two_takes_at_once_have_one_winner,
    remote_a_close_among_other_changes_at_once_leaves_the_row_closed =>
        conformance::remote::a_close_among_other_changes_at_once_leaves_the_row_closed,
    images_container_uids_are_the_lowest_free =>
        conformance::images::container_uids_are_the_lowest_free,
    images_a_deleted_space_s_id_is_held_until_it_is_released =>
        conformance::images::a_deleted_space_s_id_is_held_until_it_is_released,
    images_container_uids_allocated_at_once_are_distinct =>
        conformance::images::container_uids_allocated_at_once_are_distinct,
    images_one_space_allocated_at_once_gets_one_id =>
        conformance::images::one_space_allocated_at_once_gets_one_id,
    images_images_are_recorded_and_counted => conformance::images::images_are_recorded_and_counted,
    images_images_gone_and_unused_are_forgotten =>
        conformance::images::images_gone_and_unused_are_forgotten,
    remains_a_deletion_leaves_its_rows_in_one_step =>
        conformance::remains::a_deletion_leaves_its_rows_in_one_step,
    remains_a_move_writes_and_ends_its_rows_with_its_phase =>
        conformance::remains::a_move_writes_and_ends_its_rows_with_its_phase,
    remote_a_row_is_recorded_first_and_changes_under_its_holder =>
        conformance::remote::a_row_is_recorded_first_and_changes_under_its_holder,
    remote_each_change_has_its_condition_and_a_closed_row_is_final =>
        conformance::remote::each_change_has_its_condition_and_a_closed_row_is_final,
    remote_a_new_holder_takes_a_row_with_a_higher_epoch =>
        conformance::remote::a_new_holder_takes_a_row_with_a_higher_epoch,
    remote_a_take_names_the_holder_it_takes_from =>
        conformance::remote::a_take_names_the_holder_it_takes_from,
    remote_a_counted_insert_keeps_within_the_backends_limits =>
        conformance::remote::a_counted_insert_keeps_within_the_backends_limits,
    remote_rows_are_listed_and_ended_rows_go_by_age =>
        conformance::remote::rows_are_listed_and_ended_rows_go_by_age,
    remote_a_member_s_pod_is_one_row => conformance::remote::a_member_s_pod_is_one_row,
    remote_a_backend_s_sweep_is_one_row => conformance::remote::a_backend_s_sweep_is_one_row,
}

// Placement (5.2c1).
cases! {
    placement_a_claim_adds_one => conformance::placement::a_claim_adds_one,
    placement_the_first_claim_writes_the_holder =>
        conformance::placement::the_first_claim_writes_the_holder,
    placement_a_change_to_one_names_the_holder_and_a_change_to_any_frees_it =>
        conformance::placement::a_change_to_one_names_the_holder_and_a_change_to_any_frees_it,
    placement_a_claim_that_does_not_ask_for_one_node_keeps_the_holder_and_a_draining_member_is_not_named =>
        conformance::placement::a_claim_that_does_not_ask_for_one_node_keeps_the_holder_and_a_draining_member_is_not_named,
    placement_the_confirmation_counts_a_draining_member_that_runs_instances =>
        conformance::placement::the_confirmation_counts_a_draining_member_that_runs_instances,
    placement_the_confirmation_counts_a_draining_member_that_runs_a_user_s_own_instance =>
        conformance::placement::the_confirmation_counts_a_draining_member_that_runs_a_user_s_own_instance,
    placement_the_confirmation_is_recorded_once =>
        conformance::placement::the_confirmation_is_recorded_once,
    placement_another_member_s_claim_is_refused_with_the_holder =>
        conformance::placement::another_member_s_claim_is_refused_with_the_holder,
    placement_the_holder_named_by_a_change_has_the_most_instances =>
        conformance::placement::the_holder_named_by_a_change_has_the_most_instances,
    runs_the_first_take_of_a_space_kept_on_one_member_makes_its_holder =>
        conformance::runs::the_first_take_of_a_space_kept_on_one_member_makes_its_holder,
    runs_a_draining_member_takes_no_run_of_a_space_without_a_holder =>
        conformance::runs::a_draining_member_takes_no_run_of_a_space_without_a_holder,
    placement_the_second_member_waits_for_the_confirmation =>
        conformance::placement::the_second_member_waits_for_the_confirmation,
    placement_the_maximum_and_a_stale_number =>
        conformance::placement::the_maximum_and_a_stale_number,
    placement_a_new_number_for_the_same_instances =>
        conformance::placement::a_new_number_for_the_same_instances,
    placement_a_place_stamped_anew_stays_under_the_maximum_of_one_member =>
        conformance::placement::a_place_stamped_anew_stays_under_the_maximum_of_one_member,
    placement_two_members_stamping_places_anew_stay_under_the_maximum =>
        conformance::placement::two_members_stamping_places_anew_stay_under_the_maximum,
    placement_the_minimum => conformance::placement::the_minimum,
    placement_the_comparison_subtracts_and_adds_nothing =>
        conformance::placement::the_comparison_subtracts_and_adds_nothing,
    placement_the_comparison_leaves_what_is_unseen =>
        conformance::placement::the_comparison_leaves_what_is_unseen,
    placement_a_user_s_own_instance => conformance::placement::a_user_s_own_instance,
    placement_deleting_a_space_removes_its_placement =>
        conformance::placement::deleting_a_space_removes_its_placement,
    placement_a_member_that_leaves => conformance::placement::a_member_that_leaves,
    placement_the_succession_moves_the_places =>
        conformance::placement::the_succession_moves_the_places,
    placement_the_succession_moves_the_held_spaces =>
        conformance::placement::the_succession_moves_the_held_spaces,
    placement_one_of_two_scales_down => conformance::placement::one_of_two_scales_down,
    placement_the_members_share_one_maximum =>
        conformance::placement::the_members_share_one_maximum,
    placement_a_draining_member_counts_for_no_minimum =>
        conformance::placement::a_draining_member_counts_for_no_minimum,
    placement_a_draining_member_s_entry_of_an_earlier_number_waits_for_another =>
        conformance::placement::a_draining_member_s_entry_of_an_earlier_number_waits_for_another,
    placement_a_full_space_is_replaced_in_a_drain =>
        conformance::placement::a_full_space_is_replaced_in_a_drain,
    placement_a_draining_member_s_place_is_found_at_the_new_number =>
        conformance::placement::a_draining_member_s_place_is_found_at_the_new_number,
    placement_a_draining_holder_gives_up_its_last_place_and_the_holder =>
        conformance::placement::a_draining_holder_gives_up_its_last_place_and_the_holder,
    placement_a_drained_holder_is_freed_only_with_no_place_counted =>
        conformance::placement::a_drained_holder_is_freed_only_with_no_place_counted,
    runs_a_draining_member_takes_neither_a_run_nor_a_lease =>
        conformance::runs::a_draining_member_takes_neither_a_run_nor_a_lease,
    runs_a_drained_holder_is_not_freed_while_its_run_goes =>
        conformance::runs::a_drained_holder_is_not_freed_while_its_run_goes,
    members_a_node_declared_gone_while_draining_comes_back_draining =>
        conformance::members::a_node_declared_gone_while_draining_comes_back_draining,
    members_a_drain_is_carried_through_a_row_that_crashed_and_one_that_was_cleaned =>
        conformance::members::a_drain_is_carried_through_a_row_that_crashed_and_one_that_was_cleaned,
    members_a_drain_is_dropped_when_no_other_member_is_active =>
        conformance::members::a_drain_is_dropped_when_no_other_member_is_active,
    members_an_orderly_stop_with_something_running_ends_a_drain =>
        conformance::members::an_orderly_stop_with_something_running_ends_a_drain,
    members_an_orderly_stop_ends_a_drain_that_was_carried =>
        conformance::members::an_orderly_stop_ends_a_drain_that_was_carried,
    members_a_dropped_drain_does_not_come_back =>
        conformance::members::a_dropped_drain_does_not_come_back,
    members_the_last_active_member_is_not_drained =>
        conformance::members::the_last_active_member_is_not_drained,
    placement_the_minimum_is_spread_one_place_per_node =>
        conformance::placement::the_minimum_is_spread_one_place_per_node,
    placement_entries_of_ended_members => conformance::placement::entries_of_ended_members,
    placement_held_spaces_are_taken_back_within_the_wait_only =>
        conformance::placement::held_spaces_are_taken_back_within_the_wait_only,
    placement_held_spaces_are_taken_back_by_how_the_member_ended =>
        conformance::placement::held_spaces_are_taken_back_by_how_the_member_ended,
    placement_what_is_not_the_gone_member_s_is_not_taken_back =>
        conformance::placement::what_is_not_the_gone_member_s_is_not_taken_back,
    placement_an_ended_holder_is_freed_under_the_janitor_s_lease =>
        conformance::placement::an_ended_holder_is_freed_under_the_janitor_s_lease,
}

// Claims on builds and caches (5.2b2).
cases! {
    claims_a_build_is_claimed_by_one_member_at_a_time =>
        conformance::claims::a_build_is_claimed_by_one_member_at_a_time,
    claims_a_rebuild_leaves_an_old_tree_and_raises_wanted =>
        conformance::claims::a_rebuild_leaves_an_old_tree_and_raises_wanted,
    claims_a_proof_is_recorded_with_the_end_of_a_deployment =>
        conformance::claims::a_proof_is_recorded_with_the_end_of_a_deployment,
    claims_a_proof_never_goes_back => conformance::claims::a_proof_never_goes_back,
    claims_a_proof_raises_no_space_with_a_deployment_under_way =>
        conformance::claims::a_proof_raises_no_space_with_a_deployment_under_way,
    claims_a_build_replaces_the_tree_the_row_records_when_it_ends =>
        conformance::claims::a_build_replaces_the_tree_the_row_records_when_it_ends,
    claims_a_cache_has_one_claim => conformance::claims::a_cache_has_one_claim,
    claims_the_succession_moves_the_claims => conformance::claims::the_succession_moves_the_claims,
    claims_a_cleaned_member_lets_go_of_its_claims =>
        conformance::claims::a_cleaned_member_lets_go_of_its_claims,
    claims_a_claim_of_a_living_member_is_not_let_go_by_another =>
        conformance::claims::a_claim_of_a_living_member_is_not_let_go_by_another,
}

// Run hooks and notifications, whose guards and caps are statements of
// their own on each database.
cases! {
    hooks_hooks_are_made_within_their_limits =>
        conformance::hooks::hooks_are_made_within_their_limits,
    hooks_a_hook_is_rotated_by_its_kind =>
        conformance::hooks::a_hook_is_rotated_by_its_kind,
    hooks_calls_are_counted_by_the_hour =>
        conformance::hooks::calls_are_counted_by_the_hour,
    hooks_the_poll_mark_is_outside_the_sources_revision =>
        conformance::hooks::the_poll_mark_is_outside_the_sources_revision,
    hooks_credentials_of_a_user_go_together =>
        conformance::hooks::credentials_of_a_user_go_together,
    hooks_a_run_keeps_the_hook_it_came_through =>
        conformance::hooks::a_run_keeps_the_hook_it_came_through,
    notify_a_notification_is_set_and_cleared =>
        conformance::notify::a_notification_is_set_and_cleared,
    notify_the_outbox_keeps_its_caps =>
        conformance::notify::the_outbox_keeps_its_caps,
    notify_the_notifications_cap_counts_per_galaxy =>
        conformance::notify::the_notifications_cap_counts_per_galaxy,
    notify_rows_are_delivered_retried_and_given_up =>
        conformance::notify::rows_are_delivered_retried_and_given_up,
    notify_a_change_of_owner_suspends_the_notification =>
        conformance::notify::a_change_of_owner_suspends_the_notification,
    notify_the_rows_of_a_space_go_with_it =>
        conformance::notify::the_rows_of_a_space_go_with_it,
    notify_sealed_values_are_sealed_again =>
        conformance::notify::sealed_values_are_sealed_again,
    notify_a_late_record_does_not_touch_a_new_receiver =>
        conformance::notify::a_late_record_does_not_touch_a_new_receiver,
    notify_a_notification_is_written_for_the_spaces_owner =>
        conformance::notify::a_notification_is_written_for_the_spaces_owner,
    notify_an_activation_that_changes_the_owner_suspends_the_notification =>
        conformance::notify::an_activation_that_changes_the_owner_suspends_the_notification,
    notify_a_run_s_end_writes_its_notification_row =>
        conformance::notify::a_run_s_end_writes_its_notification_row,
    notify_an_end_that_is_not_written_writes_no_row =>
        conformance::notify::an_end_that_is_not_written_writes_no_row,
    notify_an_end_makes_room_by_dropping_the_oldest_row =>
        conformance::notify::an_end_makes_room_by_dropping_the_oldest_row,
    notify_a_deployment_s_end_writes_its_notification_row =>
        conformance::notify::a_deployment_s_end_writes_its_notification_row,
    notify_an_end_written_by_a_sweep_is_told_once =>
        conformance::notify::an_end_written_by_a_sweep_is_told_once,
    notify_a_test_row_is_written_for_a_notification_that_can_be_sent =>
        conformance::notify::a_test_row_is_written_for_a_notification_that_can_be_sent,
    notify_an_event_is_told_once_per_space_kind_and_hour =>
        conformance::notify::an_event_is_told_once_per_space_kind_and_hour,
    notify_an_event_is_told_once_under_many_callers =>
        conformance::notify::an_event_is_told_once_under_many_callers,
    hooks_counting_calls_at_once =>
        conformance::hooks::counting_calls_at_once,
}

/// A trigger that refuses to delete the record of a gone variant of the
/// spaces listed in `fail_spaces`: a space whose purge fails.
const FAIL_SPACES: &str = "CREATE TABLE fail_spaces (space_id text PRIMARY KEY);
    CREATE FUNCTION fail_purge() RETURNS trigger LANGUAGE plpgsql SECURITY DEFINER AS $$
    BEGIN
        IF EXISTS (SELECT 1 FROM fail_spaces WHERE space_id = OLD.space_id) THEN
            RAISE EXCEPTION 'refused by the test';
        END IF;
        RETURN OLD;
    END $$;
    CREATE TRIGGER fail_purge BEFORE DELETE ON variants_gone
        FOR EACH ROW EXECUTE FUNCTION fail_purge();";

/// [5.2d1, C102] The take of a run reads the holder of its space, under
/// the placement row's lock. The rows that the gate's lock made go with
/// their spaces.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_held_space_s_run_is_taken_by_its_holder() {
    let Some(case) = case().await else { return };
    let store = case.open().await;
    let mut admin = case.admin().await;
    conformance::runs::a_held_space_s_run_is_taken_by_its_holder(
        &store,
        async |space: openseat_types::id::SpaceId, holder: &str| {
            sqlx::query(
                "INSERT INTO space_placement (space_id, revision, wanted, minimum, holder)
                 VALUES ($1, 1, 0, 0, $2)",
            )
            .bind(space.to_string())
            .bind(holder)
            .execute(&mut admin)
            .await
            .unwrap();
        },
    )
    .await;
    let left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM space_placement")
        .fetch_one(&mut admin)
        .await
        .unwrap();
    assert_eq!(left, 0, "the placement row went with its space");
}

/// B2-1 of the review of 5.1-B2: the purge commits space by space; a
/// space that fails after another was purged does not lose what that one
/// purged, whose files the caller must still remove.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_purge_returns_what_it_purged_when_a_later_space_fails() {
    let Some(case) = case().await else { return };
    let store = case.open().await;
    let ada = conformance::user("ada");
    store.insert_user(&ada).await.unwrap();
    let first = conformance::space("first", &ada);
    store.insert_space(&first).await.unwrap();
    let later = conformance::space("later", &ada);
    store.insert_space(&later).await.unwrap();
    assert!(first.id.to_string() < later.id.to_string());
    let mut admin = case.admin().await;
    sqlx::raw_sql(FAIL_SPACES)
        .execute(&mut admin)
        .await
        .unwrap();
    for space in [first.id, later.id] {
        sqlx::query(
            "INSERT INTO variants_gone (space_id, variant, params, gone_at)
             VALUES ($1, 'east', '{}', 0)",
        )
        .bind(space.to_string())
        .execute(&mut admin)
        .await
        .unwrap();
    }
    sqlx::query("INSERT INTO fail_spaces (space_id) VALUES ($1)")
        .bind(later.id.to_string())
        .execute(&mut admin)
        .await
        .unwrap();

    let due = NOW + openseat_store::model::VARIANT_KEPT_MS;
    let purged = store.purge_gone_variants(due).await.unwrap();
    let spaces: Vec<_> = purged
        .iter()
        .map(|p| (p.space_id, p.variant.as_str()))
        .collect();
    assert_eq!(spaces, [(first.id, "east")]);

    // The space that failed is purged at the next call.
    sqlx::query("DELETE FROM fail_spaces")
        .execute(&mut admin)
        .await
        .unwrap();
    let purged = store.purge_gone_variants(due).await.unwrap();
    let spaces: Vec<_> = purged
        .iter()
        .map(|p| (p.space_id, p.variant.as_str()))
        .collect();
    assert_eq!(spaces, [(later.id, "east")]);
}

/// B2-2 of the review of 5.1-B2: a retry that the database refuses with
/// an error other than a refused key (here a trigger's exception) leaves the
/// run's end and its mail, as on SQLite, instead of failing the end.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_retry_refused_by_any_error_leaves_the_end_and_its_mail() {
    use openseat_store::model::{EndWrites, MailKind};
    use openseat_store::repo::{MailRepo, RunRepo};
    use openseat_types::api::runs::RunState;
    let Some(case) = case().await else { return };
    let store = case.open().await;
    let ada = conformance::user("ada");
    store.insert_user(&ada).await.unwrap();
    let report = conformance::space("report", &ada);
    store.insert_space(&report).await.unwrap();
    let version = conformance::schedules::stored_version(&store, &report).await;
    let wanted = conformance::mail::settings(report.id, ada.id, &[], &["owner"]);
    store.put_mail_settings(&wanted, 0).await.unwrap();
    let mut admin = case.admin().await;
    sqlx::raw_sql(
        "CREATE FUNCTION refuse_retry() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
             IF NEW.retry_of IS NOT NULL THEN
                 RAISE EXCEPTION 'refused by the test' USING ERRCODE = '23514';
             END IF;
             RETURN NEW;
         END $$;
         CREATE TRIGGER refuse_retry BEFORE INSERT ON runs
             FOR EACH ROW EXECUTE FUNCTION refuse_retry();",
    )
    .execute(&mut admin)
    .await
    .unwrap();

    let first = conformance::runs::run(&version, &ada);
    store.insert_run(&first).await.unwrap();
    let mut retry = conformance::runs::run(&version, &ada);
    retry.retry_of = Some(first.id);
    let mut failed = first.clone();
    failed.state = RunState::Failed;
    failed.started_at = Some(failed.created_at);
    failed.finished_at = Some(failed.created_at + 7);
    failed.updated_at = failed.created_at + 7;
    failed.reason = Some(openseat_types::error::ErrorCode::RunFailed);
    let ended = store
        .end_run(
            &failed,
            RunState::Queued,
            &EndWrites {
                unit: None,
                mail: Some(MailKind::Failure),
                retry: Some(retry.clone()),
                notify: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(ended.retry, None);
    assert_eq!(ended.run.state, RunState::Failed);
    assert_eq!(store.run(retry.id).await.unwrap(), None);
    assert_eq!(
        store.run(first.id).await.unwrap().unwrap().state,
        RunState::Failed
    );
    let rows = store.mail_of_run(first.id).await.unwrap();
    let entries: Vec<&str> = rows.iter().map(|r| r.entry.as_str()).collect();
    assert_eq!(entries, ["owner"]);
}

/// B2-5 of the review of 5.1-B2: a connection put again while its
/// integration is deleted, between the read of the connection and its
/// update, is refused with `InUse`, as on SQLite, not `NotFound`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_connection_put_while_its_integration_goes_is_in_use() {
    use openseat_store::repo::IntegrationRepo;
    let Some(store) = fresh().await else { return };
    let ada = conformance::user("ada");
    store.insert_user(&ada).await.unwrap();
    let github = conformance::integrations::integration("github");
    store.insert_integration(&github).await.unwrap();
    let first = conformance::integrations::connection(&ada, &github);
    store.put_connection(&first).await.unwrap();

    let mut again = first.clone();
    again.updated_at += 1;
    again.account_name = "ada-again".to_owned();
    let mut read = store.pause("put_connection", Point::AfterStatement(1));
    let a = store.clone();
    let putting = tokio::spawn(async move { a.put_connection(&again).await });
    read.reached().await;
    store.delete_integration(github.id).await.unwrap();
    read.release();
    assert_eq!(putting.await.unwrap(), Err(StoreError::InUse));
    assert_eq!(store.count_connections(github.id).await.unwrap(), 0);
}

/// What `check` reads for the safeguards, through `HubStore` (5.1-C2).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn backends_the_facts_of_the_safeguards() {
    let Some(store) = fresh().await else { return };
    conformance::backends::the_facts_of_the_safeguards(&store.into()).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn types_a_text_with_nul() {
    let Some(store) = fresh().await else { return };
    conformance::types::a_text_with_nul(&store, conformance::Outcome::Refused).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn types_long_texts_in_indexed_columns() {
    let Some(store) = fresh().await else { return };
    conformance::types::long_texts_in_indexed_columns(&store, conformance::Outcome::Refused).await;
}

// ---------------------------------------------------------------------
// Values the store refuses (P9, C39).

#[tokio::test]
async fn a_text_with_nul_and_an_incompressible_long_name_are_invalid_and_write_nothing() {
    let Some(store) = fresh().await else { return };
    for name in [
        "nul\u{0}name".to_owned(),
        conformance::types::incompressible("a long name", 3200),
    ] {
        let refused = user(&name);
        match store.insert_user(&refused).await {
            Err(StoreError::Invalid(why)) => assert!(!why.contains("name"), "{why}"),
            other => panic!("expected Invalid, got {other:?}"),
        }
        assert_eq!(store.user(refused.id).await.unwrap(), None);
    }
    assert!(store.list_users().await.unwrap().is_empty());
    // The counter of user numbers did not move either.
    let next = user("next");
    store.insert_user(&next).await.unwrap();
    assert_eq!(store.user_number(next.id).await.unwrap(), Some(1));
}

// ---------------------------------------------------------------------
// The baseline (C45).

#[test]
fn the_baseline_is_at_sqlite_s_newest_migration() {
    assert_eq!(PgStore::SCHEMA_VERSION, SqliteStore::schema_version());
}

/// The statements of a migration's file: comments out, spaces collapsed.
fn statements(text: &str) -> Vec<String> {
    let code: String = text
        .lines()
        .map(|line| line.split("--").next().unwrap_or(""))
        .collect::<Vec<_>>()
        .join(" ");
    code.split(';')
        .map(|s| s.split_whitespace().collect::<Vec<_>>().join(" "))
        .map(|s| s.replace("( ", "(").replace(" )", ")"))
        .filter(|s| !s.is_empty())
        .collect()
}

/// A SQLite statement as the Postgres twins write it (C102): `STRICT`
/// out, integers `bigint`, texts `text COLLATE "C"`.
fn translated(sqlite: &str) -> String {
    // A reference is deferrable on Postgres, as the baseline's are, so that
    // a copy may write the rows in the order of the tables' names.
    sqlite
        .replace(") STRICT", ")")
        .replace(
            "REFERENCES spaces (id)",
            "REFERENCES spaces (id) DEFERRABLE INITIALLY IMMEDIATE",
        )
        .split(' ')
        .map(|word| {
            let (head, tail) = word
                .find(|c: char| !c.is_ascii_alphabetic())
                .map_or((word, ""), |at| word.split_at(at));
            match head {
                "INTEGER" => format!("bigint{tail}"),
                "TEXT" => format!("text COLLATE \"C\"{tail}"),
                "BLOB" => format!("bytea{tail}"),
                _ => word.to_owned(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[test]
fn migration_21_is_sqlite_s_translated() {
    let sqlite = statements(include_str!("../migrations/sqlite/0021_members.sql"));
    let postgres = statements(include_str!("../migrations/postgres/0021_members.sql"));
    assert_eq!(sqlite.len(), 5, "{sqlite:#?}");
    assert_eq!(sqlite.iter().filter(|s| s.ends_with(") STRICT")).count(), 3);
    let want: Vec<String> = sqlite.iter().map(|s| translated(s)).collect();
    assert_eq!(postgres, want);
    assert!(postgres.iter().all(|s| !s.contains("STRICT")));
}

/// Migration 22 adds one flag: `INTEGER ... DEFAULT 0` on SQLite is
/// `boolean ... DEFAULT false` here, as every flag of the baseline.
#[test]
fn migration_22_is_sqlite_s_translated() {
    let sqlite = statements(include_str!("../migrations/sqlite/0022_run_holder.sql"));
    let postgres = statements(include_str!("../migrations/postgres/0022_run_holder.sql"));
    assert_eq!(
        sqlite,
        ["ALTER TABLE runs ADD COLUMN has_deadline INTEGER NOT NULL DEFAULT 0"]
    );
    let want: Vec<String> = sqlite
        .iter()
        .map(|s| {
            s.replace(
                "INTEGER NOT NULL DEFAULT 0",
                "boolean NOT NULL DEFAULT false",
            )
        })
        .collect();
    assert_eq!(postgres, want);
}

/// Migration 35: two tables and two indexes, each statement the SQLite one
/// translated.
#[test]
fn migration_35_is_sqlite_s_translated() {
    let sqlite = statements(include_str!(
        "../migrations/sqlite/0035_remote_instances.sql"
    ));
    let postgres = statements(include_str!(
        "../migrations/postgres/0035_remote_instances.sql"
    ));
    assert_eq!(sqlite.len(), 4, "{sqlite:#?}");
    assert_eq!(sqlite.iter().filter(|s| s.ends_with(") STRICT")).count(), 2);
    let want: Vec<String> = sqlite.iter().map(|s| translated(s)).collect();
    assert_eq!(postgres, want);
    assert!(postgres.iter().all(|s| !s.contains("STRICT")));
}

/// Migration 37: two tables and an index, the SQLite statements translated.
#[test]
fn migration_37_is_sqlite_s_translated() {
    let sqlite = statements(include_str!(
        "../migrations/sqlite/0037_remote_capacity.sql"
    ));
    let postgres = statements(include_str!(
        "../migrations/postgres/0037_remote_capacity.sql"
    ));
    assert_eq!(sqlite.len(), 4, "{sqlite:#?}");
    assert_eq!(postgres.len(), 4, "{postgres:#?}");
    assert_eq!(sqlite.iter().filter(|s| s.ends_with(") STRICT")).count(), 2);
    // The tables and the index translated; the backfill is written in each
    // database's own JSON functions, into the same table.
    for at in [0, 1, 3] {
        assert_eq!(postgres[at], translated(&sqlite[at]));
    }
    assert!(sqlite[2].starts_with("INSERT OR IGNORE INTO remote_room (id, memory)"));
    assert!(postgres[2].starts_with("INSERT INTO remote_room (id, memory)"));
    assert!(postgres.iter().all(|s| !s.contains("STRICT")));
}

/// Migration 36: one table, the SQLite statement translated.
#[test]
fn migration_36_is_sqlite_s_translated() {
    let sqlite = statements(include_str!("../migrations/sqlite/0036_remote_sweeps.sql"));
    let postgres = statements(include_str!(
        "../migrations/postgres/0036_remote_sweeps.sql"
    ));
    assert_eq!(sqlite.len(), 1, "{sqlite:#?}");
    assert!(sqlite[0].ends_with(") STRICT"));
    let want: Vec<String> = sqlite.iter().map(|s| translated(s)).collect();
    assert_eq!(postgres, want);
    assert!(postgres.iter().all(|s| !s.contains("STRICT")));
}

#[test]
fn migration_34_is_sqlite_s_translated() {
    let sqlite = statements(include_str!("../migrations/sqlite/0034_release.sql"));
    let postgres = statements(include_str!("../migrations/postgres/0034_release.sql"));
    assert_eq!(
        sqlite,
        ["ALTER TABLE schema_migrations ADD COLUMN release_serial INTEGER NOT NULL DEFAULT 1"]
    );
    assert_eq!(
        postgres,
        ["ALTER TABLE schema_migrations ADD COLUMN release_serial bigint NOT NULL DEFAULT 1"]
    );
}

#[test]
fn migration_33_is_sqlite_s_translated() {
    let sqlite = statements(include_str!("../migrations/sqlite/0033_drained.sql"));
    let postgres = statements(include_str!("../migrations/postgres/0033_drained.sql"));
    assert_eq!(sqlite, ["ALTER TABLE nodes ADD COLUMN drained_at INTEGER"]);
    assert_eq!(postgres, ["ALTER TABLE nodes ADD COLUMN drained_at bigint"]);
}

#[test]
fn migration_32_is_sqlite_s_translated() {
    let sqlite = statements(include_str!(
        "../migrations/sqlite/0032_deployment_told.sql"
    ));
    let postgres = statements(include_str!(
        "../migrations/postgres/0032_deployment_told.sql"
    ));
    assert_eq!(sqlite.len(), 2, "{sqlite:#?}");
    let want: Vec<String> = sqlite.iter().map(|s| translated(s)).collect();
    assert_eq!(postgres, want);
}

#[test]
fn migration_31_is_sqlite_s_translated() {
    let sqlite = statements(include_str!("../migrations/sqlite/0031_hooks.sql"));
    let postgres = statements(include_str!("../migrations/postgres/0031_hooks.sql"));
    assert_eq!(sqlite.len(), 13, "{sqlite:#?}");
    assert!(sqlite[0].ends_with(") STRICT"));
    let want: Vec<String> = sqlite.iter().map(|s| translated(s)).collect();
    assert_eq!(postgres, want);
    assert!(postgres.iter().all(|s| !s.contains("STRICT")));
}

#[test]
fn migration_29_is_sqlite_s_translated() {
    let sqlite = statements(include_str!("../migrations/sqlite/0029_change_note.sql"));
    let postgres = statements(include_str!("../migrations/postgres/0029_change_note.sql"));
    assert_eq!(sqlite.len(), 1, "{sqlite:#?}");
    let want: Vec<String> = sqlite.iter().map(|s| translated(s)).collect();
    assert_eq!(postgres, want);
}

#[test]
fn migration_28_is_sqlite_s_translated() {
    let sqlite = statements(include_str!("../migrations/sqlite/0028_review_proofs.sql"));
    let postgres = statements(include_str!(
        "../migrations/postgres/0028_review_proofs.sql"
    ));
    assert_eq!(sqlite.len(), 2, "{sqlite:#?}");
    assert!(sqlite[0].ends_with(") STRICT"));
    let want: Vec<String> = sqlite.iter().map(|s| translated(s)).collect();
    assert_eq!(postgres, want);
    assert!(postgres.iter().all(|s| !s.contains("STRICT")));
}

#[test]
fn migration_27_is_sqlite_s_translated() {
    let sqlite = statements(include_str!("../migrations/sqlite/0027_reviews.sql"));
    let postgres = statements(include_str!("../migrations/postgres/0027_reviews.sql"));
    assert_eq!(sqlite.len(), 2, "{sqlite:#?}");
    assert!(sqlite[0].ends_with(") STRICT"));
    let want: Vec<String> = sqlite.iter().map(|s| translated(s)).collect();
    assert_eq!(postgres, want);
    assert!(postgres.iter().all(|s| !s.contains("STRICT")));
}

#[test]
fn migration_26_is_sqlite_s_translated() {
    let sqlite = statements(include_str!(
        "../migrations/sqlite/0026_dashboard_token.sql"
    ));
    let postgres = statements(include_str!(
        "../migrations/postgres/0026_dashboard_token.sql"
    ));
    assert_eq!(sqlite.len(), 4, "{sqlite:#?}");
    assert_eq!(sqlite.iter().filter(|s| s.ends_with(") STRICT")).count(), 2);
    let want: Vec<String> = sqlite.iter().map(|s| translated(s)).collect();
    assert_eq!(postgres, want);
    assert!(postgres.iter().all(|s| !s.contains("STRICT")));
}

#[test]
fn migration_24_is_sqlite_s_translated() {
    let sqlite = statements(include_str!("../migrations/sqlite/0024_claims.sql"));
    let postgres = statements(include_str!("../migrations/postgres/0024_claims.sql"));
    assert_eq!(sqlite.len(), 5, "{sqlite:#?}");
    assert_eq!(sqlite.iter().filter(|s| s.ends_with(") STRICT")).count(), 4);
    let want: Vec<String> = sqlite.iter().map(|s| translated(s)).collect();
    assert_eq!(postgres, want);
    assert!(postgres.iter().all(|s| !s.contains("STRICT")));
}

#[test]
fn migration_23_is_sqlite_s_translated() {
    let sqlite = statements(include_str!("../migrations/sqlite/0023_placement.sql"));
    let postgres = statements(include_str!("../migrations/postgres/0023_placement.sql"));
    assert_eq!(sqlite.len(), 4, "{sqlite:#?}");
    assert_eq!(sqlite.iter().filter(|s| s.ends_with(") STRICT")).count(), 2);
    let want: Vec<String> = sqlite.iter().map(|s| translated(s)).collect();
    assert_eq!(postgres, want);
    assert!(postgres.iter().all(|s| !s.contains("STRICT")));
}

#[test]
fn migration_19_is_sqlite_s_translated() {
    let sqlite = statements(include_str!("../migrations/sqlite/0019_remains.sql"));
    let postgres = statements(include_str!("../migrations/postgres/0019_remains.sql"));
    assert_eq!(sqlite.len(), 4, "{sqlite:#?}");
    assert!(sqlite[2].ends_with(") STRICT"));
    let want: Vec<String> = sqlite.iter().map(|s| translated(s)).collect();
    assert_eq!(postgres, want);
    assert!(postgres.iter().all(|s| !s.contains("STRICT")));
}

#[test]
fn migration_18_is_sqlite_s_translated() {
    let sqlite = statements(include_str!("../migrations/sqlite/0018_podman.sql"));
    let postgres = statements(include_str!("../migrations/postgres/0018_podman.sql"));
    assert_eq!(sqlite.len(), 6, "{sqlite:#?}");
    assert!(sqlite.last().unwrap().ends_with(") STRICT"));
    let want: Vec<String> = sqlite.iter().map(|s| translated(s)).collect();
    assert_eq!(postgres, want);
    assert!(postgres.iter().all(|s| !s.contains("STRICT")));
}

/// Undoes migrations 30 to 20 on Postgres: the confirmation of 5.2c3, the note of a change, the proofs
/// of reviews, the table of reviews, the tables of the dashboard's token,
/// the count of bound instances of 5.2c2, the claims of 5.2b2, then the
/// tables of placement of 5.2c1, then the deadline column and the table of
/// the spaces' rows, then the members' tables of 5.2a1, then the
/// installation's id.
const UNDO_20: &str = "DROP TABLE roles; DROP TABLE access_revision; ALTER TABLE groups DROP COLUMN server_role; DELETE FROM schema_migrations WHERE number = 39; DROP TABLE hub_lock; DELETE FROM schema_migrations WHERE number = 38; DROP INDEX remote_instances_member; DROP TABLE remote_room; DROP TABLE remote_capacity; DELETE FROM schema_migrations WHERE number = 37; DROP TABLE remote_sweeps; DELETE FROM schema_migrations WHERE number = 36; DROP TABLE member_pods;
    DROP INDEX remote_instances_ended;
    DROP INDEX remote_instances_holder;
    DROP TABLE remote_instances;
    DELETE FROM schema_migrations WHERE number = 35;
    ALTER TABLE schema_migrations DROP COLUMN release_serial;
    DELETE FROM schema_migrations WHERE number = 34;
    ALTER TABLE nodes DROP COLUMN drained_at;
    DELETE FROM schema_migrations WHERE number = 33;
    ALTER TABLE deployments DROP COLUMN notify_written;
    DELETE FROM schema_migrations WHERE number = 32;
    DROP TABLE notify_outbox;
    DROP TABLE space_notify;
    ALTER TABLE sources DROP COLUMN early_polled_at;
    ALTER TABLE sources DROP COLUMN poll_requested_at;
    ALTER TABLE runs DROP COLUMN hook_id;
    DROP TABLE space_hooks;
    DELETE FROM schema_migrations WHERE number = 31;
    ALTER TABLE installation DROP COLUMN confirmed_by;
    ALTER TABLE installation DROP COLUMN confirmed_at;
    DELETE FROM schema_migrations WHERE number = 30;
    ALTER TABLE changes DROP COLUMN note;
    DELETE FROM schema_migrations WHERE number = 29;
    DROP TABLE review_proofs;
    DELETE FROM schema_migrations WHERE number = 28;
    DROP TABLE reviews;
    DELETE FROM schema_migrations WHERE number = 27;
    DROP TABLE dashboard_tokens;
    DROP TABLE dashboard_codes;
    DELETE FROM schema_migrations WHERE number = 26;
    DELETE FROM schema_migrations WHERE number = 25;
    DROP TABLE cache_claims;
    DROP TABLE old_trees;
    DROP TABLE environment_builds;
    DROP TABLE environment_claims;
    DELETE FROM schema_migrations WHERE number = 24;
    DROP TABLE bound_instances;
    DROP TABLE placement_entries;
    DELETE FROM schema_migrations WHERE number = 23;
    ALTER TABLE runs DROP COLUMN has_deadline;
    DELETE FROM schema_migrations WHERE number = 22;
    DROP TABLE space_placement;
    DROP TABLE node_beats;
    DROP TABLE nodes;
    DELETE FROM schema_migrations WHERE number = 21;
    DROP TABLE installation;
    DELETE FROM schema_migrations WHERE number = 20;";

/// Undoes migrations 30 to 18 on Postgres, as `UNDO_20`,
/// `UNDO_19` and `UNDO_18` of the SQLite tests do there: what the
/// baseline at 17 had is left.
const UNDO_18: &str = "DROP TABLE roles; DROP TABLE access_revision; ALTER TABLE groups DROP COLUMN server_role; DELETE FROM schema_migrations WHERE number = 39; DROP TABLE hub_lock; DELETE FROM schema_migrations WHERE number = 38; DROP INDEX remote_instances_member; DROP TABLE remote_room; DROP TABLE remote_capacity; DELETE FROM schema_migrations WHERE number = 37; DROP TABLE remote_sweeps; DELETE FROM schema_migrations WHERE number = 36; DROP TABLE member_pods;
    DROP INDEX remote_instances_ended;
    DROP INDEX remote_instances_holder;
    DROP TABLE remote_instances;
    DELETE FROM schema_migrations WHERE number = 35;
    ALTER TABLE schema_migrations DROP COLUMN release_serial;
    DELETE FROM schema_migrations WHERE number = 34;
    ALTER TABLE nodes DROP COLUMN drained_at;
    DELETE FROM schema_migrations WHERE number = 33;
    ALTER TABLE deployments DROP COLUMN notify_written;
    DELETE FROM schema_migrations WHERE number = 32;
    DROP TABLE notify_outbox;
    DROP TABLE space_notify;
    ALTER TABLE sources DROP COLUMN early_polled_at;
    ALTER TABLE sources DROP COLUMN poll_requested_at;
    ALTER TABLE runs DROP COLUMN hook_id;
    DROP TABLE space_hooks;
    DELETE FROM schema_migrations WHERE number = 31;
    ALTER TABLE installation DROP COLUMN confirmed_by;
    ALTER TABLE installation DROP COLUMN confirmed_at;
    DELETE FROM schema_migrations WHERE number = 30;
    ALTER TABLE changes DROP COLUMN note;
    DELETE FROM schema_migrations WHERE number = 29;
    DROP TABLE review_proofs;
    DELETE FROM schema_migrations WHERE number = 28;
    DROP TABLE reviews;
    DELETE FROM schema_migrations WHERE number = 27;
    DROP TABLE dashboard_tokens;
    DROP TABLE dashboard_codes;
    DELETE FROM schema_migrations WHERE number = 26;
    DELETE FROM schema_migrations WHERE number = 25;
    DROP TABLE cache_claims;
    DROP TABLE old_trees;
    DROP TABLE environment_builds;
    DROP TABLE environment_claims;
    DELETE FROM schema_migrations WHERE number = 24;
    DROP TABLE bound_instances;
    DROP TABLE placement_entries;
    DELETE FROM schema_migrations WHERE number = 23;
    ALTER TABLE runs DROP COLUMN has_deadline;
    DELETE FROM schema_migrations WHERE number = 22;
    DROP TABLE space_placement;
    DROP TABLE node_beats;
    DROP TABLE nodes;
    DELETE FROM schema_migrations WHERE number = 21;
    DROP TABLE installation;
    DELETE FROM schema_migrations WHERE number = 20;
    DROP INDEX remains_tried_at;
    DROP TABLE remains;
    ALTER TABLE rebuild_spaces DROP COLUMN from_backend;
    ALTER TABLE rebuild_spaces DROP COLUMN held_since;
    DELETE FROM schema_migrations WHERE number = 19;
    DROP TABLE images;
    DROP INDEX environments_image_id;
    ALTER TABLE environments DROP COLUMN image_id;
    DROP INDEX versions_image_id;
    ALTER TABLE versions DROP COLUMN image_id;
    DROP TABLE container_uids;
    DELETE FROM schema_migrations WHERE number = 18";

/// A database at 17 with rows in it takes migration 18 (review L9): its
/// rows are kept, the new columns are empty, and ids are given from the
/// new table.
#[tokio::test]
async fn a_populated_database_at_17_takes_migration_18() {
    use openseat_store::repo::SpaceRepo;
    let Some(case) = case().await else { return };
    let owner = user("owner");
    let space = conformance::space("kept", &owner);
    {
        let store = case.open().await;
        store.insert_user(&owner).await.unwrap();
        store.insert_space(&space).await.unwrap();
        store
            .insert_environment(&environment(&"e".repeat(64)))
            .await
            .unwrap();
        store.close().await;
    }
    let mut conn = case.admin().await;
    sqlx::raw_sql(UNDO_ON_POSTGRES)
        .execute(&mut conn)
        .await
        .unwrap();
    sqlx::raw_sql(UNDO_18).execute(&mut conn).await.unwrap();
    let at: i64 = sqlx::query_scalar("SELECT max(number) FROM schema_migrations")
        .fetch_one(&mut conn)
        .await
        .unwrap();
    assert_eq!(at, 17);
    let store = case.open().await;
    let applied: Vec<i64> =
        sqlx::query_scalar("SELECT number FROM schema_migrations ORDER BY number")
            .fetch_all(&mut conn)
            .await
            .unwrap();
    assert_eq!(
        applied,
        [
            17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31, 32, 33, 34, 35, 36, 37, 38,
            39, 40, 41, 42, 43
        ]
    );
    assert_eq!(
        store.space(space.id).await.unwrap().unwrap().name,
        space.name
    );
    let kept = store
        .environment_by_key(&"e".repeat(64))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(kept.image_id, None);
    assert_eq!(store.container_uid(space.id).await.unwrap(), None);
    assert_eq!(
        store
            .allocate_container_uid(space.id, 10_000, 10_001)
            .await
            .unwrap(),
        Some(10_000)
    );
    assert_eq!(store.container_uids().await.unwrap().len(), 1);
}

#[tokio::test]
async fn the_baseline_is_sqlite_s_schema() {
    let Some(store) = fresh().await else { return };
    let dir = tempfile::tempdir().unwrap();
    let sqlite = SqliteStore::open(&dir.path().join("hub.db"), NOW)
        .await
        .unwrap();
    let left = sqlite.schema().await.unwrap();
    let right = store.schema().await.unwrap();
    assert!(left.tables.len() > 40, "{} tables", left.tables.len());
    let found = differences(&left, &right);
    assert!(
        found.is_empty(),
        "the schemas differ:\n{}",
        found
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n")
    );
}

#[tokio::test]
async fn the_trigger_retires_a_connect_token_s_hash_in_the_store_s_schema() {
    let Some(case) = case().await else { return };
    let store = case.open().await;
    let owner = user("owner");
    store.insert_user(&owner).await.unwrap();
    let connect = Token {
        form: TokenForm::Connect,
        ..token(&owner, "connect-hash")
    };
    let hub = token(&owner, "hub-hash");
    store.insert_token(&connect).await.unwrap();
    store.insert_token(&hub).await.unwrap();
    store.delete_credentials_of_user(owner.id).await.unwrap();
    assert!(store.connect_key_known("connect-hash").await.unwrap());
    assert!(!store.connect_key_known("hub-hash").await.unwrap());
    let mut conn = case.admin().await;
    let hash: Option<String> =
        sqlx::query_scalar("SELECT hash FROM retired_connect_keys WHERE hash = $1")
            .bind("connect-hash")
            .fetch_optional(&mut conn)
            .await
            .unwrap();
    assert_eq!(hash.as_deref(), Some("connect-hash"));
    // Run by a role whose search path names another schema first, one
    // with a table of the same name, the function still writes into its
    // own (review B1-4).
    let other = format!("o_{}", random_hex());
    sqlx::raw_sql(MAKE_OTHER).execute(&mut conn).await.unwrap();
    sqlx::query("SELECT pg_temp.make_other($1)")
        .bind(&other)
        .execute(&mut conn)
        .await
        .unwrap();
    let late = Token {
        form: TokenForm::Connect,
        ..token(&owner, "late-hash")
    };
    store.insert_token(&late).await.unwrap();
    sqlx::query("SELECT set_config('search_path', $1, false)")
        .bind(format!("{other}, {}", case.schema))
        .execute(&mut conn)
        .await
        .unwrap();
    sqlx::query("DELETE FROM tokens WHERE hash = $1")
        .bind("late-hash")
        .execute(&mut conn)
        .await
        .unwrap();
    let in_other: i64 = sqlx::query_scalar("SELECT count(*) FROM retired_connect_keys")
        .fetch_one(&mut conn)
        .await
        .unwrap();
    assert_eq!(in_other, 0, "the trigger wrote into the other schema");
    assert!(store.connect_key_known("late-hash").await.unwrap());
}

/// Makes a schema with a table named as the store's retired keys.
const MAKE_OTHER: &str = "CREATE FUNCTION pg_temp.make_other(schema text) RETURNS void
    LANGUAGE plpgsql AS $$
    BEGIN
        EXECUTE format('CREATE SCHEMA %I', schema);
        EXECUTE format('CREATE TABLE %I.retired_connect_keys (hash text PRIMARY KEY)', schema);
    END $$";

#[tokio::test]
async fn every_unique_key_is_named_in_the_mapping() {
    let Some(case) = case().await else { return };
    let _store = case.open().await;
    let mut conn = case.admin().await;
    let names: Vec<String> = sqlx::query_scalar(
        "SELECT i.relname::text FROM pg_index ix
         JOIN pg_class i ON i.oid = ix.indexrelid
         JOIN pg_class t ON t.oid = ix.indrelid
         WHERE ix.indisunique AND t.relnamespace = (
             SELECT oid FROM pg_namespace WHERE nspname = current_schema())
         ORDER BY 1",
    )
    .fetch_all(&mut conn)
    .await
    .unwrap();
    let catalogue: BTreeSet<&str> = names.iter().map(String::as_str).collect();
    let mapped: BTreeSet<&str> = UNIQUE_KEYS.iter().map(|(name, _)| *name).collect();
    assert_eq!(
        catalogue.difference(&mapped).collect::<Vec<_>>(),
        Vec::<&&str>::new(),
        "unique keys of the schema that the mapping does not name"
    );
    assert_eq!(
        mapped.difference(&catalogue).collect::<Vec<_>>(),
        Vec::<&&str>::new(),
        "names in the mapping that the schema does not have"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_stores_opened_at_once_migrate_once() {
    let Some(case) = case().await else { return };
    let settings = case.settings();
    let (a, b) = tokio::join!(
        PgStore::open(&settings, NOW),
        PgStore::open(&settings, NOW + 1)
    );
    a.unwrap();
    b.unwrap();
    let mut conn = case.admin().await;
    let applied: Vec<i64> =
        sqlx::query_scalar("SELECT number FROM schema_migrations ORDER BY number")
            .fetch_all(&mut conn)
            .await
            .unwrap();
    // The baseline, 17, and each migration after it, once, with no gap up
    // to the schema's version.
    assert_eq!(applied.first(), Some(&17));
    assert_eq!(
        applied,
        (17..=PgStore::SCHEMA_VERSION).collect::<Vec<i64>>()
    );
    assert_eq!(applied, PgStore::migration_numbers());
}

/// The settings a space of the next release has: fields of the capacity, of
/// the job (which this release leaves out when they are all default) and of
/// the top that this release does not know (C13, piece 5.2e2).
const NEXT_RELEASE_SETTINGS: &str = r#"{"capacity":{"min_instances":2,"next_limit":9},"future_top":{"x":[1,2]},"job":{"next_job_field":"y"}}"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_space_settings_row_of_the_next_release_keeps_its_fields_when_updated() {
    use openseat_store::repo::IntegrationRepo;
    let Some(case) = case().await else { return };
    let store = case.open().await;
    let ada = conformance::user("ada");
    store.insert_user(&ada).await.unwrap();
    let space = conformance::space("report", &ada);
    store.insert_space(&space).await.unwrap();
    let mut admin = case.admin().await;
    sqlx::query("UPDATE spaces SET settings = $1 WHERE id = $2")
        .bind(NEXT_RELEASE_SETTINGS)
        .bind(space.id.to_string())
        .execute(&mut admin)
        .await
        .unwrap();
    let mut stored = store.space(space.id).await.unwrap().unwrap();
    assert_eq!(stored.settings.capacity.min_instances, Some(2));
    stored.settings.capacity.min_instances = Some(3);
    stored.updated_at = NOW + 1;
    store.update_space(&stored).await.unwrap();
    let mut again = store.space(space.id).await.unwrap().unwrap();
    again.title = Some("A title".to_owned());
    again.updated_at = NOW + 2;
    store
        .update_title_settings_and_self_access(&again, None)
        .await
        .unwrap();
    let text: String = sqlx::query_scalar("SELECT settings FROM spaces WHERE id = $1")
        .bind(space.id.to_string())
        .fetch_one(&mut admin)
        .await
        .unwrap();
    let value: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(value["capacity"]["min_instances"], 3, "{text}");
    assert_eq!(value["capacity"]["next_limit"], 9, "{text}");
    assert_eq!(
        value["future_top"]["x"],
        serde_json::json!([1, 2]),
        "{text}"
    );
    assert_eq!(value["job"]["next_job_field"], "y", "{text}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_upgrade_facts_read_a_nodes_table_with_another_shape() {
    // `check --upgrade` reads a schema of another release: an extra column
    // in `nodes` and a state this release does not know do not stop it.
    let Some(case) = case().await else { return };
    let store = case.open().await;
    let mut admin = case.admin().await;
    sqlx::query("ALTER TABLE nodes ADD COLUMN from_the_next_release text")
        .execute(&mut admin)
        .await
        .unwrap();
    for (id, state, ended) in [("a", "hibernating", None), ("b", "active", Some(5_i64))] {
        sqlx::query(
            "INSERT INTO nodes (id, name, state, release, release_serial, platform,
                fingerprints, boot_id, lock_dev, lock_ino, pid, process_started, proof,
                created_at, ended_at, from_the_next_release)
             VALUES ($1, $1, $2, '9.9.9', 12, 'p', '{}', 'b', 'd', 'i', 1, 's', 'x', 1, $3, 'z')",
        )
        .bind(id)
        .bind(state)
        .bind(ended)
        .execute(&mut admin)
        .await
        .unwrap();
    }
    let facts = store.upgrade_facts().await.unwrap();
    assert_eq!(facts.members.len(), 1, "{:?}", facts.members);
    let member = &facts.members[0];
    assert_eq!(
        (member.name.as_str(), member.state.as_str(), member.serial),
        ("a", "hibernating", 12)
    );
    assert_eq!(
        facts.recorded.last().map(|r| r.0),
        Some(PgStore::SCHEMA_VERSION)
    );
}

/// [6.4-D] Migration 38 records that the installation's Hubs take
/// `hub.lock`, and is recorded above every serial, so that a binary that
/// does not know it refuses the schema (C94).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_schema_records_that_its_hubs_take_the_lock_and_no_binary_runs_beside_it_unknown() {
    let Some(case) = case().await else { return };
    let store = case.open().await;
    assert!(store.hub_lock_recorded().await.unwrap());
    store.close().await;
    let mut conn = case.admin().await;
    let serial: i64 =
        sqlx::query_scalar("SELECT release_serial FROM schema_migrations WHERE number = 38")
            .fetch_one(&mut conn)
            .await
            .unwrap();
    assert_eq!(
        serial,
        i64::from(openseat_store::releases::MUST_KNOW_SERIAL)
    );
    sqlx::query("DELETE FROM hub_lock")
        .execute(&mut conn)
        .await
        .unwrap();
    let store = case.open().await;
    assert!(!store.hub_lock_recorded().await.unwrap());
    store.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_record_of_hubs_outside_is_refused_by_a_release_that_does_not_know_it() {
    // 6.4-J: a Hub outside records its use of the database where a Hub of
    // release 6.4-D finds a migration it does not know, of a serial above
    // any binary's: C104 (4) makes it refuse the database. This release
    // knows the record, reads the migrations without it, and goes on.
    let Some(case) = case().await else { return };
    let store = case.open().await;
    let before: i64 = {
        let mut conn = case.admin().await;
        sqlx::query_scalar("SELECT count(*) FROM schema_migrations")
            .fetch_one(&mut conn)
            .await
            .unwrap()
    };
    assert!(!store.outside_recorded().await.unwrap());
    store.record_outside(NOW).await.unwrap();
    store.record_outside(NOW).await.unwrap();
    assert!(store.outside_recorded().await.unwrap());
    store.close().await;
    // What the release before reads (its own queries, as they were).
    let mut conn = case.admin().await;
    let applied: i64 = sqlx::query_scalar("SELECT max(number) FROM schema_migrations")
        .fetch_one(&mut conn)
        .await
        .unwrap();
    assert_eq!(applied, PgStore::OUTSIDE_RECORD);
    let unknown: Vec<(i64, i64)> = sqlx::query_as(
        "SELECT number, release_serial FROM schema_migrations WHERE number > $1 ORDER BY number",
    )
    .bind(PgStore::SCHEMA_VERSION)
    .fetch_all(&mut conn)
    .await
    .unwrap();
    let unknown: Vec<(i64, u32)> = unknown
        .into_iter()
        .map(|(n, s)| (n, u32::try_from(s).unwrap()))
        .collect();
    assert_eq!(unknown.len(), 1);
    for own in [1, 2, 7] {
        assert!(
            openseat_store::releases::too_new(&unknown, own).is_some(),
            "a binary of serial {own} refuses"
        );
    }
    // This release opens it, again and again, and applies nothing.
    case.open().await.close().await;
    case.open().await.close().await;
    let still: i64 = sqlx::query_scalar("SELECT count(*) FROM schema_migrations")
        .fetch_one(&mut conn)
        .await
        .unwrap();
    assert_eq!(still, before + 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_schema_is_served_one_release_ahead_and_refused_two_ahead() {
    // C13: the migration of a release one ahead is unknown and does not
    // stop this release; one of a release two ahead does.
    let Some(case) = case().await else { return };
    case.open().await.close().await;
    let own = i64::from(openseat_types::release::serial());
    let mut conn = case.admin().await;
    let newer = PgStore::SCHEMA_VERSION + 1;
    sqlx::query(
        "INSERT INTO schema_migrations (number, applied_at, release_serial) VALUES ($1, 1, $2)",
    )
    .bind(newer)
    .bind(own + 1)
    .execute(&mut conn)
    .await
    .unwrap();
    case.open().await.close().await;
    sqlx::query("UPDATE schema_migrations SET release_serial = $2 WHERE number = $1")
        .bind(newer)
        .bind(own + 2)
        .execute(&mut conn)
        .await
        .unwrap();
    match PgStore::open(&case.settings(), NOW).await {
        Err(StoreError::Unavailable(why)) => assert!(why.contains("at most one ahead"), "{why}"),
        other => panic!("expected a refusal, got {:?}", other.map(|_| ())),
    }
    let recorded: Vec<i64> = sqlx::query_scalar(
        "SELECT DISTINCT release_serial FROM schema_migrations
         WHERE number < $1 AND NOT number = ANY($2) ORDER BY 1",
    )
    .bind(newer)
    .bind(openseat_store::releases::MUST_KNOW)
    .fetch_all(&mut conn)
    .await
    .unwrap();
    assert_eq!(
        recorded,
        [1, 2],
        "every migration so far but those every binary must know is of serial 1 or 2"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_store_waits_for_a_migration_longer_than_the_lock_timeout() {
    // Review B1-7: the migration lock is held longer than the role's
    // `lock_timeout` (5 s); a store that opens waits for it.
    let Some(case) = case().await else { return };
    let settings = case.settings();
    assert!(settings.lock_timeout < Duration::from_secs(6));
    let mut holder = case.admin().await;
    let key = openseat_store::postgres::tx::advisory_key(&case.schema, "migrations", "");
    sqlx::query("SELECT pg_advisory_lock($1)")
        .bind(key)
        .execute(&mut holder)
        .await
        .unwrap();
    // Not spawned: the future of `open` is not `Send` for every lifetime
    // (a limit of the compiler with sqlx's executors).
    let opened = std::sync::atomic::AtomicBool::new(false);
    let (store, ()) = tokio::join!(
        async {
            let store = PgStore::open(&settings, NOW).await;
            opened.store(true, std::sync::atomic::Ordering::SeqCst);
            store
        },
        async {
            tokio::time::sleep(settings_lock_timeout() + Duration::from_secs(2)).await;
            assert!(
                !opened.load(std::sync::atomic::Ordering::SeqCst),
                "the store did not wait for the lock"
            );
            sqlx::query("SELECT pg_advisory_unlock($1)")
                .bind(key)
                .execute(&mut holder)
                .await
                .unwrap();
        }
    );
    store.unwrap().close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_migration_that_cannot_get_its_lock_is_tried_again() {
    // §7: a migration beside serving members waits a short time for the
    // lock of a table and is tried again; a transaction that holds `nodes`
    // for longer than one wait does not stop it.
    let Some(case) = case().await else { return };
    case.open().await.close().await;
    let mut admin = case.admin().await;
    sqlx::raw_sql(UNDO_ON_POSTGRES)
        .execute(&mut admin)
        .await
        .unwrap();
    sqlx::raw_sql(
        "DROP TABLE roles; DROP TABLE access_revision; ALTER TABLE groups DROP COLUMN server_role; DELETE FROM schema_migrations WHERE number = 39; DROP TABLE hub_lock; DELETE FROM schema_migrations WHERE number = 38; DROP INDEX remote_instances_member; DROP TABLE remote_room; DROP TABLE remote_capacity; DELETE FROM schema_migrations WHERE number = 37; DROP TABLE remote_sweeps; DELETE FROM schema_migrations WHERE number = 36; DROP TABLE member_pods;
         DROP INDEX remote_instances_ended;
         DROP INDEX remote_instances_holder;
         DROP TABLE remote_instances;
         DELETE FROM schema_migrations WHERE number = 35;
         ALTER TABLE schema_migrations DROP COLUMN release_serial;
         DELETE FROM schema_migrations WHERE number = 34;
         ALTER TABLE nodes DROP COLUMN drained_at;
         DELETE FROM schema_migrations WHERE number = 33;",
    )
    .execute(&mut admin)
    .await
    .unwrap();
    let mut holder = case.admin().await;
    sqlx::query("BEGIN").execute(&mut holder).await.unwrap();
    sqlx::query("LOCK TABLE nodes IN ACCESS EXCLUSIVE MODE")
        .execute(&mut holder)
        .await
        .unwrap();
    let settings = case.settings();
    let (store, ()) = tokio::join!(PgStore::open(&settings, NOW), async {
        // Longer than one wait of the migration's statement (5 s).
        tokio::time::sleep(Duration::from_secs(7)).await;
        sqlx::query("COMMIT").execute(&mut holder).await.unwrap();
    });
    store.unwrap().close().await;
    let newest: i64 = sqlx::query_scalar("SELECT max(number) FROM schema_migrations")
        .fetch_one(&mut admin)
        .await
        .unwrap();
    assert_eq!(newest, PgStore::SCHEMA_VERSION);
}

/// Opens a store on a schema at 39, so that migration 40 runs, beside a
/// transaction of a serving member that writes `spaces` once the migration
/// waits for it. The transaction locks a space first, or, with
/// `users_first`, writes `users`. It looks for a deadlock only after a
/// minute, and the migration after a second: of two that wait for each
/// other over two tables, the server then ends the migration.
///
/// Answers how the open and the transaction ended.
async fn migrate_beside_a_writer(
    case: &Case,
    users_first: bool,
) -> (Result<(), StoreError>, Result<(), sqlx::Error>) {
    let owner = user("owner");
    let space = conformance::space("busy", &owner);
    let store = case.open().await;
    store.insert_user(&owner).await.unwrap();
    store.insert_space(&space).await.unwrap();
    store.close().await;
    let mut admin = case.admin().await;
    sqlx::raw_sql(UNDO_ON_POSTGRES)
        .execute(&mut admin)
        .await
        .unwrap();
    let mut member = case.admin().await;
    sqlx::query("SET deadlock_timeout = '60s'")
        .execute(&mut member)
        .await
        .unwrap();
    sqlx::query("BEGIN").execute(&mut member).await.unwrap();
    if users_first {
        sqlx::query("UPDATE users SET updated_at = updated_at")
            .execute(&mut member)
            .await
            .unwrap();
    } else {
        sqlx::query("SELECT id FROM spaces FOR NO KEY UPDATE")
            .execute(&mut member)
            .await
            .unwrap();
    }
    let settings = case.settings();
    tokio::join!(
        async {
            PgStore::open(&settings, NOW).await?.close().await;
            Ok(())
        },
        async {
            let mut waits = false;
            for _ in 0..1000 {
                waits = sqlx::query_scalar(
                    "SELECT EXISTS (SELECT 1 FROM pg_stat_activity
                     WHERE usename = $1 AND wait_event_type = 'Lock')",
                )
                .bind(&case.role)
                .fetch_one(&mut admin)
                .await
                .unwrap();
                if waits {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert!(waits, "the migration did not wait for the transaction");
            let wrote = sqlx::query("UPDATE spaces SET updated_at = updated_at")
                .execute(&mut member)
                .await
                .map(|_| ());
            sqlx::query("COMMIT").execute(&mut member).await.unwrap();
            wrote
        }
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_migration_and_a_member_that_writes_a_space_do_not_stop_each_other() {
    // §7: the migration takes its strongest lock on `spaces` first, so a
    // member that has a space locked still writes it, and then the
    // migration goes on. With a weaker lock before it, the two would wait
    // for each other, and the server would end the member's transaction.
    let Some(case) = case().await else { return };
    let (opened, wrote) = migrate_beside_a_writer(&case, false).await;
    assert!(opened.is_ok(), "the store: {opened:?}");
    assert!(wrote.is_ok(), "the member: {wrote:?}");
    let mut conn = case.admin().await;
    let newest: i64 = sqlx::query_scalar("SELECT max(number) FROM schema_migrations")
        .fetch_one(&mut conn)
        .await
        .unwrap();
    assert_eq!(newest, PgStore::SCHEMA_VERSION);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_migration_that_a_deadlock_ends_is_tried_again() {
    // A member that writes `users` and then `spaces` waits for the
    // migration, which waits for `users`: no order of one migration's
    // statements suits every member. The server ends the migration, and it
    // is tried again.
    let Some(case) = case().await else { return };
    let (opened, wrote) = migrate_beside_a_writer(&case, true).await;
    assert!(opened.is_ok(), "the store: {opened:?}");
    assert!(wrote.is_ok(), "the member: {wrote:?}");
    let mut conn = case.admin().await;
    let newest: i64 = sqlx::query_scalar("SELECT max(number) FROM schema_migrations")
        .fetch_one(&mut conn)
        .await
        .unwrap();
    assert_eq!(newest, PgStore::SCHEMA_VERSION);
}

/// The role's lock timeout the tests' stores send.
fn settings_lock_timeout() -> Duration {
    PgSettings::new("localhost").lock_timeout
}

// ---------------------------------------------------------------------
// The start checks (P3, C24, C46).

fn unsupported(result: Result<PgStore, StoreError>) -> String {
    match result {
        Err(StoreError::Unsupported(why)) => {
            assert_eq!(
                openseat_types::Error::from(StoreError::Unsupported(why.clone())).code,
                openseat_types::ErrorCode::StorageDatabaseUnsupported
            );
            why
        }
        Err(other) => panic!("expected Unsupported, got {other:?}"),
        Ok(_) => panic!("expected Unsupported, the store opened"),
    }
}

#[tokio::test]
async fn a_superuser_is_refused() {
    let Some(case) = case().await else { return };
    let server = case.server;
    let mut settings = case.settings();
    settings.user = server.admin_user.clone();
    settings.password = Some(Password::new(server.admin_password.clone()));
    let why = unsupported(PgStore::open(&settings, NOW).await);
    assert!(why.contains("superuser"), "{why}");
}

#[tokio::test]
async fn a_search_path_with_another_schema_is_refused() {
    let Some(case) = case_shaped(Shape {
        also: vec!["other".to_owned()],
        ..Shape::default()
    })
    .await
    else {
        return;
    };
    let why = unsupported(PgStore::open(&case.settings(), NOW).await);
    assert!(why.contains("search_path"), "{why}");
}

#[tokio::test]
async fn a_schema_the_role_does_not_own_is_refused() {
    let Some(case) = case_shaped(Shape {
        owned_by_admin: true,
        ..Shape::default()
    })
    .await
    else {
        return;
    };
    let why = unsupported(PgStore::open(&case.settings(), NOW).await);
    assert!(why.contains("owned by another role"), "{why}");
}

/// Run in a process of its own, with a variable of P1 set: the test
/// binary runs itself.
#[test]
fn a_pg_variable_in_the_environment_is_refused() {
    const CHILD: &str = "OPENSEAT_TEST_PG_VARIABLE_CHILD";
    const VALUE: &str = "-c search_path=elsewhere";
    if std::env::var_os(CHILD).is_some() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let why = unsupported(runtime.block_on(PgStore::open(&PgSettings::new("db.invalid"), NOW)));
        assert!(why.contains("PGOPTIONS"), "{why}");
        assert!(!why.contains("elsewhere"), "{why}");
        return;
    }
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "a_pg_variable_in_the_environment_is_refused",
            "--exact",
            "--test-threads=1",
        ])
        .env(CHILD, "1")
        .env("PGOPTIONS", VALUE)
        .status()
        .unwrap();
    assert!(status.success(), "the child failed");
}

#[tokio::test]
async fn a_certificate_for_another_name_is_refused() {
    let Some(case) = case().await else { return };
    let required = std::env::var("OPENSEAT_REQUIRE_POSTGRES").as_deref() == Ok("1");
    let other = match (&case.server.other_name, case.server.tls) {
        (Some(other), TlsMode::VerifyFull | TlsMode::VerifyCa) => other.clone(),
        _ => {
            // Review B1-5: a run that must test Postgres must test this.
            assert!(
                !required,
                "OPENSEAT_REQUIRE_POSTGRES=1, and the server's file names no \
                 `other_name` or has `tls = disable`"
            );
            eprintln!("skipped: the server's file names no `other_name`, or no TLS");
            return;
        }
    };
    // The certificate's own name connects in both modes.
    for tls in [TlsMode::VerifyFull, TlsMode::VerifyCa] {
        let mut settings = case.settings();
        settings.tls = tls;
        PgStore::open(&settings, NOW).await.unwrap().close().await;
    }
    // Another name is refused by verify-full, and by verify-ca too, as the
    // documentation says: sqlx 0.8.6 did so in either of its modes, and
    // since sqlx 0.9 the store asks for the name to be checked.
    for tls in [TlsMode::VerifyFull, TlsMode::VerifyCa] {
        let mut settings = case.settings();
        settings.host = other.clone();
        settings.tls = tls;
        match PgStore::open(&settings, NOW).await {
            Err(StoreError::Unavailable(why)) => {
                assert!(why.contains("certificate"), "{why}")
            }
            Err(other) => panic!("expected a certificate failure, got {other:?}"),
            Ok(_) => panic!("a certificate for another name was accepted"),
        }
    }
}

/// A certificate renewed in its file is used from the next connection on,
/// without a restart, by the pools and by the lease's own connection: sqlx
/// 0.9 would read the file once and keep what it read with the options.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_connection_reads_the_certificate_s_file_again() {
    let Some(case) = case().await else { return };
    let Some(ca) = &case.server.ca else {
        eprintln!("skipped: the server's file names no `tls_ca_file`");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("ca.crt");
    let good = std::fs::read(ca).unwrap();
    std::fs::write(&file, &good).unwrap();
    let mut settings = case.settings();
    settings.ca = Some(file.clone());
    settings.connect_timeout = Duration::from_secs(5);
    let store = PgStore::open(&settings, NOW).await.unwrap();
    assert!(store.ping().await);
    assert!(store.background().ping().await);

    // What the file holds now is no certificate: no connection is made.
    std::fs::write(
        &file,
        "-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n",
    )
    .unwrap();
    assert!(store.session_for_tests().await.is_err());
    let mut admin = case.admin().await;
    sqlx::query("SELECT count(pg_terminate_backend(pid)) FROM pg_stat_activity WHERE usename = $1")
        .bind(&case.role)
        .execute(&mut admin)
        .await
        .unwrap();
    assert!(!store.ping().await);
    assert!(!store.background().ping().await);

    // The good one again: both connect, though the last try failed.
    std::fs::write(&file, &good).unwrap();
    assert!(store.ping().await);
    assert!(store.background().ping().await);
    store
        .session_for_tests()
        .await
        .unwrap()
        .close()
        .await
        .unwrap();
    store.close().await;
}

/// Why no connection is had is told apart: a closed store, every
/// connection in use, a refused password, and a server that has no
/// connection left for the role. Each is made to happen.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn why_there_is_no_connection_is_told_apart() {
    let Some(case) = case().await else { return };
    let mut settings = case.settings();
    settings.connect_timeout = Duration::from_secs(2);
    let store = PgStore::open(&settings, NOW).await.unwrap();
    let mut admin = case.admin().await;

    // Every reader waits for the table, until none is left.
    sqlx::raw_sql("BEGIN; LOCK TABLE groups")
        .execute(&mut admin)
        .await
        .unwrap();
    let asked: Vec<_> = (0..settings.pool_size + 1)
        .map(|_| {
            let store = store.clone();
            tokio::spawn(async move { store.group(group("g").id).await })
        })
        .collect();
    tokio::time::sleep(Duration::from_secs(4)).await;
    sqlx::raw_sql("ROLLBACK").execute(&mut admin).await.unwrap();
    let mut in_use = 0;
    for asked in asked {
        if let Err(e) = asked.await.unwrap() {
            assert!(
                e.to_string().contains("no database connection became free"),
                "{e:?}"
            );
            in_use += 1;
        }
    }
    assert!(in_use > 0);

    store.close().await;
    let e = store.group(group("g").id).await.unwrap_err();
    assert!(e.to_string().contains("the store is closed"), "{e:?}");

    let mut wrong = case.settings();
    wrong.password = Some(Password::new("another".to_owned()));
    let e = PgStore::open(&wrong, NOW).await.err().unwrap();
    assert!(e.to_string().contains("(SQLSTATE 28P01)"), "{e:?}");

    sqlx::query("SELECT set_config('openseat.role', $1, false)")
        .bind(&case.role)
        .execute(&mut admin)
        .await
        .unwrap();
    sqlx::raw_sql(
        "DO $$ BEGIN
             EXECUTE format('ALTER ROLE %I CONNECTION LIMIT 0', current_setting('openseat.role'));
         END $$",
    )
    .execute(&mut admin)
    .await
    .unwrap();
    let e = PgStore::open(&settings, NOW).await.err().unwrap();
    assert!(e.to_string().contains("(SQLSTATE 53300)"), "{e:?}");
}

// ---------------------------------------------------------------------
// The password and the values of rows are never in an error (P5).

fn holds_no_secret(what: &str, text: &str, secrets: &[&str]) {
    for secret in secrets {
        assert!(!text.contains(secret), "{what} holds a secret: {text}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn errors_hold_neither_the_password_nor_a_row_s_values() {
    let Some(case) = case().await else { return };
    let password = case.password.clone();
    let secrets = [password.as_str(), "secret-row-name"];

    // The store's own description, for its start-up log.
    let settings = case.settings();
    holds_no_secret("the description", &settings.describe(), &secrets);

    // A refused connection.
    let mut refused = case.settings();
    refused.port = 1;
    let e = PgStore::open(&refused, NOW).await.err().unwrap();
    holds_no_secret("a refused connection", &format!("{e} {e:?}"), &secrets);

    // A wrong password, which is itself not shown.
    let mut wrong = case.settings();
    wrong.password = Some(Password::new(format!("wrong-{password}")));
    let e = PgStore::open(&wrong, NOW).await.err().unwrap();
    assert!(matches!(e, StoreError::Unavailable(_)), "{e:?}");
    holds_no_secret("a wrong password", &format!("{e} {e:?}"), &secrets);

    // A password that cannot be used to sign in: sqlx's error names the
    // character it refuses.
    for (password, character) in [
        ("before\u{e000}after", ["\u{e000}", "e000"]),
        ("before\u{1f600}after", ["\u{1f600}", "1f600"]),
    ] {
        let mut refused = case.settings();
        refused.password = Some(Password::new(password.to_owned()));
        let e = PgStore::open(&refused, NOW).await.err().unwrap();
        let text = format!("{e} {e:?}");
        assert!(text.contains("the password holds a character"), "{text}");
        holds_no_secret("such a password", &text, &character);
        holds_no_secret("such a password", &text, &["before"]);
    }

    // A duplicate key.
    let store = case.open().await;
    let first = user("secret-row-name");
    store.insert_user(&first).await.unwrap();
    let e = store
        .insert_user(&user("secret-row-name"))
        .await
        .unwrap_err();
    assert_eq!(e, StoreError::NameTaken);
    holds_no_secret("a duplicate key", &format!("{e} {e:?}"), &secrets);

    // A lock timeout and a statement timeout: the row is held elsewhere.
    let mut conn = case.admin().await;
    sqlx::raw_sql("BEGIN").execute(&mut conn).await.unwrap();
    sqlx::query("SELECT 1 FROM users WHERE id = $1 FOR UPDATE")
        .bind(first.id.to_string())
        .execute(&mut conn)
        .await
        .unwrap();
    for (lock, statement, code) in [
        (Duration::from_millis(200), Duration::from_secs(30), "55P03"),
        (Duration::from_secs(30), Duration::from_millis(200), "57014"),
    ] {
        let mut settings = case.settings();
        settings.lock_timeout = lock;
        settings.statement_timeout = statement;
        let timed = PgStore::open(&settings, NOW).await.unwrap();
        let mut changed = first.clone();
        changed.email = Some("secret-row-name@example.invalid".to_owned());
        let e = timed.update_user(&changed).await.unwrap_err();
        let text = format!("{e} {e:?}");
        assert!(matches!(e, StoreError::Unavailable(_)), "{text}");
        assert!(text.contains(code), "{text}");
        holds_no_secret("a timeout", &text, &secrets);
        timed.close().await;
    }
    sqlx::raw_sql("ROLLBACK").execute(&mut conn).await.unwrap();
}

// ---------------------------------------------------------------------
// The retry wrapper (C17).

fn begins(store: &PgStore, method: &str) -> usize {
    store
        .recorded()
        .iter()
        .filter(|s| s.method == method && s.sql == "BEGIN")
        .count()
}

#[tokio::test]
async fn a_serialization_failure_runs_the_transaction_again() {
    let Some(store) = fresh().await else { return };
    store.record(true);
    store.inject("insert_group", Fault::Serialization);
    let g = group("again");
    store.insert_group(&g).await.unwrap();
    assert_eq!(begins(&store, "insert_group"), 2);
    assert_eq!(store.group(g.id).await.unwrap(), Some(g));
}

#[tokio::test]
async fn a_connection_lost_before_commit_runs_once_more() {
    let Some(store) = fresh().await else { return };
    store.record(true);
    store.inject("insert_group", Fault::Terminate);
    let g = group("lost");
    store.insert_group(&g).await.unwrap();
    assert_eq!(begins(&store, "insert_group"), 2);
    assert_eq!(store.group(g.id).await.unwrap(), Some(g));
}

#[tokio::test]
async fn an_io_error_during_commit_is_an_unknown_outcome() {
    let Some(store) = fresh().await else { return };
    store.inject("insert_group", Fault::LoseCommitAnswer);
    let g = group("unknown");
    match store.insert_group(&g).await {
        Err(StoreError::Unavailable(why)) => assert!(why.contains("outcome unknown"), "{why}"),
        other => panic!("expected an unknown outcome, got {other:?}"),
    }
    // Here the commit happened: a caller reads again to learn it.
    assert_eq!(store.group(g.id).await.unwrap(), Some(g.clone()));
    // And repeating the insert is safe.
    store.insert_group(&g).await.unwrap();
}

#[tokio::test]
async fn a_deferred_constraint_at_commit_is_that_error() {
    let Some(store) = fresh().await else { return };
    store.inject("insert_token", Fault::DeferConstraints);
    let nobody = user("nobody");
    assert_eq!(
        store.insert_token(&token(&nobody, "orphan")).await,
        Err(StoreError::InUse)
    );
    assert_eq!(store.token_by_hash("orphan").await.unwrap(), None);
}

// ---------------------------------------------------------------------
// The kinds table (C37): the first statement of every write method.

#[tokio::test]
async fn every_write_method_sends_its_guard_first() {
    let Some(store) = fresh().await else { return };
    let mut checked = BTreeSet::new();
    for (method, _kind, guard) in KINDS {
        store.record(true);
        call(&store, method).await;
        store.record(false);
        let sent: Vec<String> = store
            .recorded()
            .into_iter()
            .filter(|s| s.method == *method)
            .map(|s| s.sql)
            .collect();
        assert_eq!(sent.first().map(String::as_str), Some("BEGIN"), "{method}");
        let first = sent.get(1).map(String::as_str);
        match guard {
            Guard::None => assert!(first.is_some(), "{method} sent nothing"),
            Guard::First(text) => assert_eq!(first, Some(*text), "{method}"),
            Guard::Advisory(_) => assert_eq!(first, Some(ADVISORY_LOCK), "{method}"),
            Guard::AdvisoryShared(_) => {
                assert_eq!(first, Some(ADVISORY_LOCK_SHARED), "{method}")
            }
        }
        checked.insert(*method);
    }
    let named: BTreeSet<&str> = WRITE_METHODS.iter().copied().collect();
    assert_eq!(
        named.difference(&checked).collect::<Vec<_>>(),
        Vec::<&&str>::new(),
        "write methods missing from kinds.rs"
    );
}

/// Every write method of the store.
const WRITE_METHODS: &[&str] = &[
    "insert_user",
    "update_user",
    "update_user_keeping_an_admin",
    "delete_user",
    "delete_user_keeping_an_admin",
    "insert_group",
    "update_group",
    "delete_group",
    "insert_role",
    "update_role",
    "delete_role",
    "set_group_server_role",
    "write_group",
    "insert_galaxy",
    "update_galaxy",
    "delete_galaxy",
    "put_galaxy_member",
    "delete_galaxy_member",
    "insert_space_in_galaxy",
    "move_space",
    "put_offer",
    "delete_offer",
    "insert_volume",
    "allocate_volume_group",
    "step_volume",
    "resize_volume",
    "set_shared_writers",
    "delete_volume",
    "restore_volume",
    "put_mount",
    "delete_mount",
    "forget_former_user",
    "add_group_member",
    "remove_group_member",
    "set_group_members",
    "set_groups_of_user_from",
    "insert_identity",
    "delete_identity",
    "insert_token",
    "touch_token",
    "delete_token",
    "delete_credentials_of_user",
    "insert_hook",
    "rotate_hook",
    "delete_hook",
    "count_hook_call",
    "record_hook_outcome",
    "tell_hook_expiring",
    "request_poll",
    "claim_early_poll",
    "reseal_hook",
    "put_notify",
    "clear_notify",
    "enqueue_notify",
    "enqueue_notify_test",
    "tell_notify",
    "notify_delivered",
    "notify_retry",
    "notify_give_up",
    "give_up_old_notify_rows",
    "reseal_notify",
    "delete_expired_tokens",
    "put_login_attempt",
    "reserve_login_attempt",
    "delete_login_attempt",
    "delete_passed_login_attempts",
    "insert_session",
    "touch_session",
    "prove_session",
    "delete_session",
    "delete_sessions_of_user",
    "delete_expired_sessions",
    "insert_content_session",
    "delete_content_sessions_of_space",
    "delete_expired_content_sessions",
    "insert_auth_code",
    "use_auth_code",
    "delete_expired_auth_codes",
    "insert_dashboard_code",
    "use_dashboard_code",
    "issue_dashboard_token",
    "end_dashboard_tokens",
    "delete_expired_dashboard",
    "insert_review",
    "use_review",
    "prove_review",
    "finish_review",
    "empty_expired_reviews",
    "empty_running_reviews",
    "delete_expired_reviews",
    "record_provider",
    "insert_device_code",
    "start_device_code",
    "decide_device_code",
    "poll_device_code",
    "delete_approved_device_codes_of_user",
    "delete_expired_device_codes",
    "insert_saml_request",
    "count_saml_refusal",
    "claim_saml_request",
    "finish_saml_sign_in",
    "delete_expired_saml_rows",
    "reserve_login_attempts",
    "acquire_lease",
    "release_lease",
    "mark_left",
    "hold_lease",
    "drop_lease",
    "renew_lease",
    "drop_lease_of",
    "join_member",
    "activate_member",
    "witness_member",
    "record_member_fingerprints",
    "beat",
    "drain_member",
    "declare_gone",
    "clean_member",
    "leave_member",
    "delete_ended_members",
    "insert_events",
    "delete_events_before",
    "insert_end_event",
    "insert_environment",
    "set_environment_state",
    "touch_environment",
    "claim_environment",
    "finish_environment_claim",
    "release_environment_claim",
    "forget_old_tree",
    "claim_cache",
    "release_cache",
    "delete_environment",
    "insert_space",
    "update_space",
    "delete_space",
    "delete_space_cascade",
    "put_access_rule",
    "delete_access_rule",
    "replace_access_rules",
    "write_access",
    "change_secret",
    "change_secret_if",
    "change_secrets",
    "insert_address",
    "delete_address",
    "set_primary_address",
    "insert_bundle",
    "delete_bundle",
    "lock_space",
    "update_deployment",
    "update_deployment_proving",
    "end_deployment",
    "enqueue_deployment_notify",
    "end_deployment_proving",
    "insert_change",
    "update_change",
    "insert_version",
    "delete_version",
    "put_foreign_bundle",
    "delete_foreign_bundle",
    "put_attachment",
    "delete_attachment",
    "owner_changed",
    "put_grant",
    "delete_grant",
    "touch_grant",
    "set_self_access",
    "update_title_settings_and_self_access",
    "set_approved",
    "insert_integration",
    "update_integration",
    "delete_integration",
    "put_connection",
    "replace_connection_tokens",
    "set_connection_state",
    "delete_connection",
    "put_source",
    "try_followed_commit",
    "undo_followed_try",
    "note_tried_commit",
    "give_up_tried_commit",
    "stop_following",
    "record_sign_in",
    "delete_source",
    "set_deployment_source",
    "insert_generated_value_if_absent",
    "reseal_generated_value",
    "next_cargo_cache_generation",
    "reseal_secret",
    "reseal_integration_secret",
    "reseal_connection",
    "put_mail_settings",
    "end_run",
    "end_run_as",
    "enqueue_follow_mail",
    "mark_mail_done",
    "delete_mail",
    "postpone_mail",
    "add_mail_count",
    "delete_mail_counts_before",
    "set_mail_off",
    "insert_run",
    "update_run",
    "prune_runs",
    "set_deployment_run",
    "request_run",
    "take_run",
    "set_run_deadline",
    "update_run_as",
    "move_run",
    "insert_output",
    "insert_output_as",
    "publish_output",
    "publish_output_as",
    "activate_job_version",
    "activate_job_version_with",
    "delete_output",
    "put_stray_unit",
    "delete_stray_unit",
    "forget_schedule_nexts",
    "set_schedule_next",
    "set_schedule_paused",
    "fire_schedule",
    "fire_run",
    "reset_schedule_mark",
    "purge_gone_variants",
    "sync_backends",
    "set_backend_state",
    "assign_unassigned",
    "record_backends_at_start",
    "assign_before_first_start",
    "record_space_backend",
    "set_space_backend",
    "update_space_moved",
    "move_queued_runs",
    "record_protections",
    "insert_rebuild",
    "update_rebuild_space",
    "finish_rebuild",
    "end_rebuild",
    "allocate_container_uid",
    "record_image",
    "forget_images",
    "delete_space_leaving",
    "insert_remain",
    "insert_remote_instance",
    "insert_counted_remote_instance",
    "change_remote_instance",
    "take_remote_instance",
    "delete_ended_remote_instances",
    "set_member_pod",
    "set_remote_sweep",
    "note_remain_try",
    "delete_remain",
    "update_rebuild_space_remains",
    "claim_place",
    "release_place",
    "shrink_place",
    "restamp_place",
    "declare_place",
    "make_place",
    "raise_wanted",
    "set_own_entries",
    "hold_space",
    "free_space",
    "free_ended_holder",
    "take_back_spaces",
    "free_drained_holder",
    "confirm_several_nodes",
];

const POLICY: AttemptPolicy = AttemptPolicy {
    free_failures: 100,
    first_delay: 1000,
    max_delay: 60_000,
};

const ADDR: &str = "192.0.2.9";

fn addr() -> IpAddr {
    ADDR.parse().unwrap()
}

/// Drops an answer the test does not look at.
fn ignore<T>(_: T) {}

/// The writes that need a galaxy to be there.
const WRITES_OF_A_GALAXY: &[&str] = &[
    "update_galaxy",
    "delete_galaxy",
    "put_galaxy_member",
    "delete_galaxy_member",
    "insert_space_in_galaxy",
    "move_space",
    "put_offer",
    "delete_offer",
];

/// The writes of a galaxy's volume, and of its mount in a space.
const WRITES_OF_A_VOLUME: &[&str] = &[
    "insert_volume",
    "allocate_volume_group",
    "step_volume",
    "resize_volume",
    "set_shared_writers",
    "delete_volume",
    "restore_volume",
    "put_mount",
    "delete_mount",
    "forget_former_user",
];

/// Calls a write of [`WRITES_OF_A_VOLUME`] once, on rows it makes first.
async fn call_of_a_volume(store: &PgStore, method: &str, owner: &User) {
    use openseat_store::model::{QuotaMethod, Volume, VolumeMountRow, VolumeState, VolumeStep};
    let mut gx = conformance::galaxy(&format!("g{}", &random_hex()[..12]));
    gx.bounds.volume_quota = 100;
    let gown = conformance::galaxy_member(
        &gx,
        openseat_store::model::Principal::User(owner.id),
        "owner",
    );
    store.insert_galaxy(&gx, &gown, 1000).await.unwrap();
    let volume = Volume {
        id: openseat_types::id::VolumeId::new(),
        created_at: NOW,
        updated_at: NOW,
        revision: 1,
        galaxy_id: gx.id,
        name: "data".to_owned(),
        kind: "podman".to_owned(),
        backend: Some("gpu".to_owned()),
        quota_bytes: 10,
        method: QuotaMethod::Measured,
        shared_writers: false,
        state: VolumeState::Creating,
        group_id: None,
        project_id: None,
        used_bytes: None,
        unshared_files: None,
        measured_at: None,
        delete_after: None,
    };
    let id = volume.id;
    let made = VolumeStep::Made {
        // One that no volume of an earlier call has.
        group_id: u32::from_str_radix(&random_hex()[26..], 16)
            .ok()
            .map(|n| n + 100),
        project_id: None,
    };
    if method != "insert_volume" {
        store.insert_volume(&volume, None).await.unwrap();
    }
    if !matches!(
        method,
        "insert_volume" | "allocate_volume_group" | "step_volume"
    ) {
        store
            .step_volume(id, VolumeState::Creating, made, NOW)
            .await
            .unwrap();
    }
    if method == "restore_volume" {
        store.delete_volume(id, 2, NOW + 9, NOW).await.unwrap();
    }
    let mut space = conformance::space(&format!("s{}", &random_hex()[..12]), owner);
    space.owner = openseat_store::model::Owner::Galaxy(gx.id);
    let mount = VolumeMountRow {
        volume_id: id,
        space_id: space.id,
        created_at: NOW,
        updated_at: NOW,
        revision: 1,
        path: "/mnt/data".to_owned(),
        read_only: false,
    };
    if matches!(method, "put_mount" | "delete_mount") {
        store
            .insert_space_in_galaxy(&space, owner.id)
            .await
            .unwrap();
        let backends = [("gpu".to_owned(), "podman".to_owned())];
        store.sync_backends(&backends, NOW).await.unwrap();
        store.record_space_backend(space.id, "gpu").await.unwrap();
    }
    if method == "delete_mount" {
        store.put_mount(&mount, 1).await.unwrap();
    }
    store.record(true);
    match method {
        "insert_volume" => store.insert_volume(&volume, None).await.unwrap(),
        "allocate_volume_group" => {
            ignore(store.allocate_volume_group(id, 70, 79).await.unwrap());
        }
        "step_volume" => ignore(
            store
                .step_volume(id, VolumeState::Creating, made, NOW)
                .await
                .unwrap(),
        ),
        "resize_volume" => ignore(store.resize_volume(id, 2, 20, None, NOW).await.unwrap()),
        "set_shared_writers" => ignore(store.set_shared_writers(id, 2, true, NOW).await.unwrap()),
        "delete_volume" => ignore(store.delete_volume(id, 2, NOW + 9, NOW).await.unwrap()),
        "restore_volume" => ignore(store.restore_volume(id, 3, NOW).await.unwrap()),
        "put_mount" => ignore(store.put_mount(&mount, 1).await.unwrap()),
        "delete_mount" => ignore(store.delete_mount(id, space.id, 2, NOW).await.unwrap()),
        "forget_former_user" => {
            let user = openseat_store::model::FormerUser {
                volume_id: id,
                space_id: space.id,
                wrote: true,
                wanted: 1,
                ended_at: NOW,
                why: openseat_store::model::MountEnd::Unmounted,
            };
            ignore(store.forget_former_user(&user).await.unwrap());
        }
        other => panic!("no write of a volume: {other}"),
    }
}

/// Calls `method` once, on rows it makes first.
async fn call(store: &PgStore, method: &str) {
    let owner = user(&format!("owner-{}", random_hex()));
    // The fixtures are written with recording off.
    store.record(false);
    store.insert_user(&owner).await.unwrap();
    if WRITES_OF_A_VOLUME.contains(&method) {
        return Box::pin(call_of_a_volume(store, method, &owner)).await;
    }
    let g = group(&format!("group-{}", random_hex()));
    store.insert_group(&g).await.unwrap();
    let s = session(&owner, &random_hex());
    store.insert_session(&s).await.unwrap();
    let code = device_code(&random_hex(), &random_hex());
    store.insert_device_code(&code).await.unwrap();
    // A kind holds sixty-four roles: only the methods that need one make it.
    let mut role = conformance::roles::custom(
        RoleKind::Space,
        &openseat_types::id::RoleId::new().to_string(),
        &random_hex(),
        &[],
    );
    if matches!(method, "update_role" | "delete_role") {
        store.insert_role(&role).await.unwrap();
        role = store
            .role(RoleKind::Space, &role.key)
            .await
            .unwrap()
            .unwrap();
    }
    let gx = conformance::galaxy(&format!("g{}", &random_hex()[..12]));
    let gown = conformance::galaxy_member(
        &gx,
        openseat_store::model::Principal::User(owner.id),
        "owner",
    );
    let gmem =
        conformance::galaxy_member(&gx, openseat_store::model::Principal::Group(g.id), "member");
    if WRITES_OF_A_GALAXY.contains(&method) {
        store.insert_galaxy(&gx, &gown, 1000).await.unwrap();
    }
    if method == "delete_galaxy_member" {
        store.put_galaxy_member(&gmem, 0, 1).await.unwrap();
    }
    let mut in_gx = conformance::space(&format!("s{}", &random_hex()[..12]), &owner);
    in_gx.owner = openseat_store::model::Owner::Galaxy(gx.id);
    let offered = openseat_store::model::SpaceOffer {
        space_id: in_gx.id,
        created_at: NOW,
        updated_at: NOW,
        revision: 1,
        to_user: owner.id,
        by_user: owner.id,
        expires_at: NOW + openseat_store::model::OFFER_LASTS_MS,
    };
    if matches!(method, "move_space" | "put_offer" | "delete_offer") {
        store
            .insert_space_in_galaxy(&in_gx, owner.id)
            .await
            .unwrap();
    }
    if matches!(method, "move_space" | "delete_offer") {
        store.put_offer(&offered).await.unwrap();
    }
    let by = Identity {
        provider: LOCAL_SOURCE.to_owned(),
        ..identity(&owner)
    };
    if method == "set_groups_of_user_from" {
        store.insert_identity(&by).await.unwrap();
    }
    store.record(true);
    match method {
        "insert_space_in_galaxy" => store
            .insert_space_in_galaxy(&in_gx, owner.id)
            .await
            .unwrap(),
        "move_space" => ignore(
            store
                .move_space(
                    in_gx.id,
                    1,
                    openseat_store::model::MoveTo::Offered(owner.id),
                    NOW,
                    &openseat_store::conformance::galaxies::move_events(in_gx.id),
                )
                .await
                .unwrap(),
        ),
        "put_offer" => store.put_offer(&offered).await.unwrap(),
        "delete_offer" => ignore(store.delete_offer(in_gx.id, None).await.unwrap()),
        "insert_user" => store.insert_user(&user(&random_hex())).await.unwrap(),
        "update_user" => ignore(store.update_user(&owner).await.unwrap()),
        "update_user_keeping_an_admin" => {
            ignore(store.update_user_keeping_an_admin(&owner).await.unwrap())
        }
        "delete_user" => ignore(store.delete_user(owner.id, 1).await.unwrap()),
        "delete_user_keeping_an_admin" => ignore(
            store
                .delete_user_keeping_an_admin(owner.id, 1)
                .await
                .unwrap(),
        ),
        "insert_group" => store.insert_group(&group(&random_hex())).await.unwrap(),
        "update_group" => ignore(store.update_group(&g).await.unwrap()),
        "delete_group" => ignore(store.delete_group(g.id, 1).await.unwrap()),
        "insert_role" => ignore(
            store
                .insert_role(&conformance::roles::custom(
                    RoleKind::Space,
                    &openseat_types::id::RoleId::new().to_string(),
                    &random_hex(),
                    &[],
                ))
                .await
                .unwrap(),
        ),
        "update_role" => ignore(store.update_role(&role).await.unwrap()),
        "delete_role" => ignore(
            store
                .delete_role(RoleKind::Space, &role.key, role.revision, None, NOW)
                .await
                .unwrap(),
        ),
        "set_group_server_role" => ignore(
            store
                .set_group_server_role(g.id, 1, Some(("publisher", 1)), NOW)
                .await
                .unwrap(),
        ),
        "write_group" => ignore(
            store
                .write_group(openseat_store::model::GroupWrite {
                    group: &g,
                    create: false,
                    members: Some(&[owner.id]),
                    role: Some(Some(("publisher", 1))),
                })
                .await
                .unwrap(),
        ),
        "insert_galaxy" => store.insert_galaxy(&gx, &gown, 1000).await.unwrap(),
        "update_galaxy" => ignore(store.update_galaxy(&gx).await.unwrap()),
        "delete_galaxy" => store.delete_galaxy(gx.id, 1).await.unwrap(),
        "put_galaxy_member" => ignore(store.put_galaxy_member(&gmem, 0, 1).await.unwrap()),
        "delete_galaxy_member" => ignore(
            store
                .delete_galaxy_member(gx.id, gmem.principal, 2, NOW)
                .await
                .unwrap(),
        ),
        "add_group_member" => store.add_group_member(g.id, owner.id, NOW).await.unwrap(),
        "remove_group_member" => store.remove_group_member(g.id, owner.id).await.unwrap(),
        "set_group_members" => store
            .set_group_members(g.id, &[owner.id], NOW)
            .await
            .unwrap(),
        "set_groups_of_user_from" => store
            .set_groups_of_user_from(owner.id, LOCAL_SOURCE, by.id, &[g.id], NOW)
            .await
            .unwrap(),
        "insert_identity" => store.insert_identity(&identity(&owner)).await.unwrap(),
        "delete_identity" => ignore(store.delete_identity(IdentityId::new()).await.unwrap()),
        "insert_token" => store
            .insert_token(&token(&owner, &random_hex()))
            .await
            .unwrap(),
        "touch_token" => store.touch_token(TokenId::new(), NOW).await.unwrap(),
        "delete_token" => store.delete_token(TokenId::new()).await.unwrap(),
        "delete_credentials_of_user" => {
            ignore(store.delete_credentials_of_user(owner.id).await.unwrap())
        }
        "delete_expired_tokens" => ignore(store.delete_expired_tokens(NOW).await.unwrap()),
        "put_login_attempt" => ignore(
            store
                .put_login_attempt(&openseat_store::model::LoginAttempt {
                    created_at: NOW,
                    updated_at: NOW,
                    revision: 0,
                    user_name: random_hex(),
                    client_addr: addr(),
                    failures: 1,
                    next_allowed_at: NOW,
                })
                .await
                .unwrap(),
        ),
        "reserve_login_attempt" => ignore(
            store
                .reserve_login_attempt(&random_hex(), addr(), NOW, POLICY)
                .await
                .unwrap(),
        ),
        "delete_login_attempt" => store
            .delete_login_attempt(&random_hex(), addr())
            .await
            .unwrap(),
        "delete_passed_login_attempts" => {
            ignore(store.delete_passed_login_attempts(NOW).await.unwrap())
        }
        "insert_session" => store
            .insert_session(&session(&owner, &random_hex()))
            .await
            .unwrap(),
        "touch_session" => store.touch_session(s.id, NOW + 1, NOW + 2).await.unwrap(),
        "prove_session" => ignore(store.prove_session(s.id, s.user_id, NOW).await.unwrap()),
        "delete_session" => store.delete_session(s.id).await.unwrap(),
        "delete_sessions_of_user" => {
            ignore(store.delete_sessions_of_user(owner.id, None).await.unwrap())
        }
        "delete_expired_sessions" => ignore(store.delete_expired_sessions(NOW).await.unwrap()),
        "insert_content_session" => store
            .insert_content_session(&content_session(&s))
            .await
            .unwrap(),
        "delete_content_sessions_of_space" => ignore(
            store
                .delete_content_sessions_of_space(openseat_types::id::SpaceId::new())
                .await
                .unwrap(),
        ),
        "delete_expired_content_sessions" => {
            ignore(store.delete_expired_content_sessions(NOW).await.unwrap())
        }
        "insert_auth_code" => {
            store.record(false);
            let sp =
                openseat_store::conformance::space(&format!("a{}", &random_hex()[..12]), &owner);
            openseat_store::repo::SpaceRepo::insert_space(store, &sp)
                .await
                .unwrap();
            store.record(true);
            store
                .insert_auth_code(&AuthCode {
                    space_id: sp.id,
                    ..auth_code(&s)
                })
                .await
                .unwrap();
        }
        "use_auth_code" => ignore(store.use_auth_code(&random_hex(), NOW).await.unwrap()),
        "delete_expired_auth_codes" => ignore(store.delete_expired_auth_codes(NOW).await.unwrap()),
        "insert_dashboard_code" => store
            .insert_dashboard_code(&openseat_store::model::DashboardCode {
                id: AuthCodeId::new(),
                created_at: NOW,
                updated_at: NOW,
                revision: 1,
                code_hash: random_hex(),
                challenge_hash: random_hex(),
                session_id: s.id,
                expires_at: NOW + 60_000,
                used_at: None,
            })
            .await
            .unwrap(),
        "use_dashboard_code" => ignore(store.use_dashboard_code(&random_hex(), NOW).await.unwrap()),
        "issue_dashboard_token" => {
            let mut t = token(&owner, &random_hex());
            t.form = TokenForm::Dashboard;
            ignore(
                store
                    .issue_dashboard_token(&t, s.id, None, NOW)
                    .await
                    .unwrap(),
            )
        }
        "end_dashboard_tokens" => ignore(store.end_dashboard_tokens(s.id).await.unwrap()),
        "delete_expired_dashboard" => ignore(store.delete_expired_dashboard(NOW).await.unwrap()),
        "insert_review" => ignore(
            store
                .insert_review(
                    &openseat_store::model::Review {
                        id: random_hex(),
                        created_at: NOW,
                        updated_at: NOW,
                        revision: 1,
                        session_id: s.id,
                        user_id: owner.id,
                        space_id: openseat_types::id::SpaceId::new(),
                        space_name: "x".to_owned(),
                        space_revision: 1,
                        return_to: "/".to_owned(),
                        changes: "[]".to_owned(),
                        from_addr: "192.0.2.1".to_owned(),
                        expires_at: NOW + 1,
                        used_at: None,
                        outcome: None,
                    },
                    5,
                    NOW,
                )
                .await
                .unwrap(),
        ),
        "use_review" => ignore(store.use_review(&random_hex(), s.id, NOW).await.unwrap()),
        "prove_review" => ignore(
            store
                .prove_review(&random_hex(), s.id, s.user_id, NOW)
                .await
                .unwrap(),
        ),
        "finish_review" => store
            .finish_review(&random_hex(), "done", NOW)
            .await
            .unwrap(),
        "empty_expired_reviews" => ignore(store.empty_expired_reviews(NOW).await.unwrap()),
        "empty_running_reviews" => ignore(store.empty_running_reviews().await.unwrap()),
        "delete_expired_reviews" => ignore(store.delete_expired_reviews(NOW).await.unwrap()),
        "record_provider" => ignore(
            store
                .record_provider(&random_hex(), "https://issuer.example", NOW)
                .await
                .unwrap(),
        ),
        "insert_device_code" => store
            .insert_device_code(&device_code(&random_hex(), &random_hex()))
            .await
            .unwrap(),
        "start_device_code" => ignore(
            store
                .start_device_code(&device_code(&random_hex(), &random_hex()), NOW, LIMIT)
                .await
                .unwrap(),
        ),
        "decide_device_code" => ignore(
            store
                .decide_device_code(code.id, owner.id, Some(&["read".to_owned()]), None, NOW)
                .await
                .unwrap(),
        ),
        "poll_device_code" => ignore(
            store
                .poll_device_code(&code.device_code_hash, NOW, 0)
                .await
                .unwrap(),
        ),
        "delete_approved_device_codes_of_user" => ignore(
            store
                .delete_approved_device_codes_of_user(owner.id)
                .await
                .unwrap(),
        ),
        "delete_expired_device_codes" => {
            ignore(store.delete_expired_device_codes(NOW).await.unwrap())
        }
        "insert_saml_request" => ignore(
            store
                .insert_saml_request(&saml_request("192.0.2.1", "192.0.2.0/24"), CAPS)
                .await
                .unwrap(),
        ),
        "count_saml_refusal" => ignore(store.count_saml_refusal(&random_hex(), 3).await.unwrap()),
        "claim_saml_request" => ignore(
            store
                .claim_saml_request(&random_hex(), "provider", NOW)
                .await
                .unwrap(),
        ),
        "finish_saml_sign_in" => ignore(
            store
                .finish_saml_sign_in("provider", &random_hex(), NOW + 1000, None, NOW)
                .await
                .unwrap(),
        ),
        "delete_expired_saml_rows" => ignore(store.delete_expired_saml_rows(NOW).await.unwrap()),
        "reserve_login_attempts" => ignore(
            store
                .reserve_login_attempts(&[(random_hex(), addr(), POLICY)], NOW)
                .await
                .unwrap(),
        ),
        "acquire_lease" => ignore(
            store
                .acquire_lease(&random_hex(), "me", 1000, NOW)
                .await
                .unwrap(),
        ),
        "release_lease" => store.release_lease(&random_hex(), "me", NOW).await.unwrap(),
        "mark_left" => ignore(
            store
                .mark_left("left by a test", &"0".repeat(32), &"0".repeat(64))
                .await
                .unwrap(),
        ),
        "insert_events" => store.insert_events(&[event()]).await.unwrap(),
        "delete_events_before" => ignore(store.delete_events_before(NOW).await.unwrap()),
        "insert_end_event" => ignore(
            store
                .insert_end_event(openseat_types::id::DeploymentId::new(), &event())
                .await
                .unwrap(),
        ),
        "insert_environment" => store
            .insert_environment(&environment(&random_hex()))
            .await
            .unwrap(),
        "set_environment_state" => {
            let e = environment(&random_hex());
            store.record(false);
            store.insert_environment(&e).await.unwrap();
            store.record(true);
            ignore(
                store
                    .set_environment_state(e.id, 1, EnvironmentState::Ready, Some(1), NOW)
                    .await
                    .unwrap(),
            );
        }
        "touch_environment" => store
            .touch_environment(openseat_types::id::EnvironmentId::new(), NOW)
            .await
            .unwrap(),
        "delete_environment" => store
            .delete_environment(openseat_types::id::EnvironmentId::new(), 1)
            .await
            .unwrap(),
        "claim_environment" => {
            let e = environment(&random_hex());
            store.record(false);
            store.insert_environment(&e).await.unwrap();
            store.record(true);
            ignore(
                store
                    .claim_environment(e.id, &openseat_store::model::NodeId::new(), NOW)
                    .await
                    .unwrap(),
            );
        }
        "finish_environment_claim" | "release_environment_claim" => {
            let e = environment(&random_hex());
            let member = openseat_store::model::NodeId::new();
            store.record(false);
            store.insert_environment(&e).await.unwrap();
            store.claim_environment(e.id, &member, NOW).await.unwrap();
            store.record(true);
            if method == "finish_environment_claim" {
                ignore(
                    store
                        .finish_environment_claim(
                            e.id,
                            &openseat_store::model::ClaimEnd {
                                number: 1,
                                member: &member,
                                tree: "t.1",
                                replaced: None,
                                size: None,
                            },
                            NOW,
                        )
                        .await
                        .unwrap(),
                );
            } else {
                ignore(
                    store
                        .release_environment_claim(
                            e.id,
                            1,
                            &member,
                            &member,
                            EnvironmentState::Failed,
                            NOW,
                        )
                        .await
                        .unwrap(),
                );
            }
        }
        "forget_old_tree" => store.forget_old_tree("none").await.unwrap(),
        "claim_cache" => ignore(
            store
                .claim_cache(&random_hex(), &openseat_store::model::NodeId::new(), NOW)
                .await
                .unwrap(),
        ),
        "release_cache" => ignore(
            store
                .release_cache(&random_hex(), &openseat_store::model::NodeId::new())
                .await
                .unwrap(),
        ),
        "insert_remote_instance" => ignore(
            store
                .insert_remote_instance(&conformance::remote::instance("m", 1))
                .await
                .unwrap(),
        ),
        "insert_counted_remote_instance" => ignore(
            store
                .insert_counted_remote_instance(
                    &conformance::remote::instance("m", 1),
                    &openseat_store::model::Room {
                        max_instances: 10,
                        max_memory: None,
                        memory: 0,
                    },
                )
                .await
                .unwrap(),
        ),
        "change_remote_instance" => ignore(
            store
                .change_remote_instance(
                    &openseat_types::id::InstanceId::new(),
                    "m",
                    1,
                    &openseat_store::model::RemoteChange::Ready,
                )
                .await
                .unwrap(),
        ),
        "take_remote_instance" => ignore(
            store
                .take_remote_instance(
                    &openseat_types::id::InstanceId::new(),
                    ("m", 1),
                    "m",
                    "m",
                    2,
                )
                .await
                .unwrap(),
        ),
        "delete_ended_remote_instances" => {
            ignore(store.delete_ended_remote_instances(NOW).await.unwrap());
        }
        "set_member_pod" => store
            .set_member_pod(&openseat_store::model::MemberPod {
                member_id: "m".to_owned(),
                namespace: "n".to_owned(),
                pod_name: "p".to_owned(),
                pod_uid: "u".to_owned(),
            })
            .await
            .unwrap(),
        "set_remote_sweep" => store
            .set_remote_sweep(&openseat_store::model::RemoteSweep {
                backend: "b".to_owned(),
                clean_stop: Some("mark".to_owned()),
                allowed: Some("word".to_owned()),
                left: vec!["u".to_owned()],
            })
            .await
            .unwrap(),
        other => {
            if !calls::call(store, &owner, other).await
                && !members::call(store, other).await
                && !placement::call(store, other).await
            {
                panic!("the test does not call `{other}`: add it")
            }
        }
    }
}

// ---------------------------------------------------------------------
// The guards, raced deterministically (C37): the first transaction is
// held at a point; with its guard the second waits, without it the
// anomaly the guard prevents appears.

tokio::task_local! {
    /// The role of the store a race runs on: its waits are watched.
    static RACE_ROLE: String;
}

/// The type of the lock a connection of `role` waits for, held by a
/// transaction of `role` that is held between statements: the first of a
/// race. B2-6 of the review of 5.1-B2: any lock wait of the role was
/// counted as the wait on the guard before.
const WAITS_FOR_A_LOCK: &str = "SELECT l.locktype FROM pg_stat_activity w
    JOIN pg_locks l ON l.pid = w.pid AND NOT l.granted
    WHERE w.usename = $1 AND w.wait_event_type = 'Lock'
        AND EXISTS (SELECT 1 FROM pg_stat_activity h
            WHERE h.pid = ANY(pg_blocking_pids(w.pid)) AND h.usename = $1
                AND h.state = 'idle in transaction')
    LIMIT 1";

/// The types of lock a wait on the guard of `method` is: an advisory lock
/// for an advisory guard, a row's (its transaction's, or the tuple's) for
/// a guard that is a statement; none for a method without a guard. A
/// method that `KINDS` does not list is a mistake of the test (L-9 of the
/// review of 5.1-C2). A row's wait is not told apart from another row's
/// here: `both_ways` runs each race with the guard taken out as well, and
/// there the second must not wait.
fn guard_locks(method: &str) -> &'static [&'static str] {
    let guard = KINDS
        .iter()
        .find(|(name, _, _)| *name == method)
        .map(|(_, _, guard)| guard)
        .unwrap_or_else(|| panic!("`{method}` is not a write method of `KINDS`"));
    match guard {
        Guard::Advisory(_) | Guard::AdvisoryShared(_) => &["advisory"],
        Guard::First(_) => &["transactionid", "tuple"],
        Guard::None => &[],
    }
}

/// How long a race may take before the test fails: long, since nothing is
/// decided by it.
const RACE_LIMIT: Duration = Duration::from_secs(120);

/// Runs `first` until it is held at `point`, then `second` beside it.
/// Returns both answers, and whether `second` waited, while `first` was
/// held, for a lock of the kind `method`'s guard takes, held by `first`:
/// the server says so (`pg_stat_activity`, `pg_locks`), not a clock. A
/// wait for another lock of `first` also ends the hold, as not waited. A
/// `second` that neither finishes nor waits for a lock of `first` within
/// `RACE_LIMIT` fails the test.
async fn race<A, B>(
    store: &PgStore,
    method: &'static str,
    point: Point,
    first: impl Future<Output = A> + Send + 'static,
    second: impl Future<Output = B> + Send + 'static,
) -> (A, B, bool)
where
    A: Send + 'static,
    B: Send + 'static,
{
    let role = RACE_ROLE
        .try_with(Clone::clone)
        .expect("a race runs inside `both_ways`");
    let mut watcher = admin(server().expect("a server"), DATABASE).await;
    let mut pause = store.pause(method, point);
    let first = tokio::spawn(first);
    pause.reached().await;
    let second = tokio::spawn(second);
    let started = std::time::Instant::now();
    let waited = loop {
        if second.is_finished() {
            break false;
        }
        let waits: Option<String> = sqlx::query_scalar(WAITS_FOR_A_LOCK)
            .bind(&role)
            .fetch_optional(&mut watcher)
            .await
            .unwrap();
        // A wait of another kind (a row the first wrote, without the
        // guard) lets the first go on too, but is not the guard's.
        if let Some(locktype) = waits {
            break guard_locks(method).contains(&locktype.as_str());
        }
        assert!(
            started.elapsed() < RACE_LIMIT,
            "`{method}`: the second neither finished nor waited for a lock of the first"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    };
    pause.release();
    let first = first.await.unwrap();
    let second = second.await.unwrap();
    let _ = watcher.close().await;
    (first, second, waited)
}

/// Both ways: with the guard, and with it taken out.
async fn both_ways<F, Fut>(test: F)
where
    F: Fn(PgStore, bool) -> Fut,
    Fut: Future<Output = ()>,
{
    for guarded in [true, false] {
        let Some(case) = case().await else { return };
        let store = case.open().await;
        RACE_ROLE
            .scope(case.role.clone(), test(store, guarded))
            .await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_group_guards_a_replacement_of_its_members() {
    both_ways(|store, guarded| async move {
        let users = [user("u1"), user("u2"), user("u3")];
        for u in &users {
            store.insert_user(u).await.unwrap();
        }
        let g = group("g");
        store.insert_group(&g).await.unwrap();
        if !guarded {
            store.without_guard("set_group_members");
        }
        let (a, b) = (store.clone(), store.clone());
        let (one, two) = ([users[0].id, users[1].id], [users[2].id]);
        let (x, y, waited) = race(
            &store,
            "set_group_members",
            Point::BeforeCommit,
            async move { a.set_group_members(g.id, &one, NOW).await },
            async move { b.set_group_members(g.id, &two, NOW).await },
        )
        .await;
        x.unwrap();
        y.unwrap();
        let members: BTreeSet<UserId> = store
            .list_group_members(g.id)
            .await
            .unwrap()
            .iter()
            .map(|u| u.id)
            .collect();
        assert_eq!(waited, guarded);
        if guarded {
            assert_eq!(members, BTreeSet::from([users[2].id]));
        } else {
            // A mixture of both replacements.
            assert_eq!(members.len(), 3);
        }
    })
    .await;
}

/// An identity of the user at `ldap`.
fn ldap_identity(u: &User) -> Identity {
    Identity {
        provider: "ldap".to_owned(),
        ..identity(u)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_user_guards_its_groups_from_one_source() {
    both_ways(|store, guarded| async move {
        let u = user("u");
        store.insert_user(&u).await.unwrap();
        let by = ldap_identity(&u);
        store.insert_identity(&by).await.unwrap();
        let groups: Vec<Group> = ["g1", "g2", "g3"]
            .iter()
            .map(|name| Group {
                source: "ldap".to_owned(),
                ..group(name)
            })
            .collect();
        for g in &groups {
            store.insert_group(g).await.unwrap();
        }
        if !guarded {
            store.without_guard("set_groups_of_user_from");
        }
        let (a, b) = (store.clone(), store.clone());
        let (one, two) = ([groups[0].id, groups[1].id], [groups[2].id]);
        let (x, y, waited) = race(
            &store,
            "set_groups_of_user_from",
            Point::BeforeCommit,
            async move {
                a.set_groups_of_user_from(u.id, "ldap", by.id, &one, NOW)
                    .await
            },
            async move {
                b.set_groups_of_user_from(u.id, "ldap", by.id, &two, NOW)
                    .await
            },
        )
        .await;
        x.unwrap();
        y.unwrap();
        let of_user: BTreeSet<GroupId> = store
            .list_groups_of_user(u.id)
            .await
            .unwrap()
            .iter()
            .map(|g| g.id)
            .collect();
        assert_eq!(waited, guarded);
        if guarded {
            assert_eq!(of_user, BTreeSet::from([groups[2].id]));
        } else {
            assert_eq!(of_user.len(), 3);
        }
    })
    .await;
}

/// A sign-in that read its identity, and the unlinking of that identity:
/// whichever writes first, the account is in none of the groups after both.
/// Each of the two is let go without its guard while the other is first.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_user_guards_a_sign_in_against_the_removal_of_its_identity() {
    for unlink_first in [true, false] {
        both_ways(|store, guarded| async move {
            let u = user("u");
            store.insert_user(&u).await.unwrap();
            let g = Group {
                source: "ldap".to_owned(),
                ..group("g")
            };
            store.insert_group(&g).await.unwrap();
            let by = ldap_identity(&u);
            store.insert_identity(&by).await.unwrap();
            let (a, b) = (store.clone(), store.clone());
            let ids = [g.id];
            let unlink = async move { a.delete_identity(by.id).await.map(drop) };
            let sign_in = async move {
                b.set_groups_of_user_from(u.id, "ldap", by.id, &ids, NOW)
                    .await
            };
            let (unlinked, signed_in, waited) = if unlink_first {
                if !guarded {
                    store.without_guard("set_groups_of_user_from");
                }
                race(
                    &store,
                    "delete_identity",
                    Point::BeforeCommit,
                    unlink,
                    sign_in,
                )
                .await
            } else {
                if !guarded {
                    store.without_guard("delete_identity");
                }
                let method = "set_groups_of_user_from";
                let (y, x, waited) =
                    race(&store, method, Point::BeforeCommit, sign_in, unlink).await;
                (x, y, waited)
            };
            unlinked.unwrap();
            assert_eq!(waited, guarded, "{unlink_first}");
            let refused = guarded && unlink_first;
            let answer = if refused {
                Err(StoreError::Conflict)
            } else {
                Ok(())
            };
            assert_eq!(signed_in, answer, "{unlink_first} {guarded}");
            let left = store.list_groups_of_user(u.id).await.unwrap().len();
            assert_eq!(left, usize::from(!guarded), "{unlink_first}");
        })
        .await;
    }
}

/// Two identities of one provider removed at once: the second sees that it
/// is the last.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_user_guards_the_removal_of_its_identities() {
    both_ways(|store, guarded| async move {
        let u = user("u");
        store.insert_user(&u).await.unwrap();
        let g = Group {
            source: "ldap".to_owned(),
            ..group("g")
        };
        store.insert_group(&g).await.unwrap();
        store.add_group_member(g.id, u.id, NOW).await.unwrap();
        let identities = [ldap_identity(&u), ldap_identity(&u)];
        for identity in &identities {
            store.insert_identity(identity).await.unwrap();
        }
        let ids = identities.map(|identity| identity.id);
        if !guarded {
            store.without_guard("delete_identity");
        }
        let (a, b) = (store.clone(), store.clone());
        let (x, y, waited) = race(
            &store,
            "delete_identity",
            Point::BeforeCommit,
            async move { a.delete_identity(ids[0]).await },
            async move { b.delete_identity(ids[1]).await },
        )
        .await;
        x.unwrap();
        y.unwrap();
        assert!(store.list_identities(u.id).await.unwrap().is_empty());
        let left = store.list_groups_of_user(u.id).await.unwrap().len();
        assert_eq!(waited, guarded);
        // Without the guard each saw the other's identity, and the
        // membership stayed.
        assert_eq!(left, usize::from(!guarded));
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_deleted_user_is_locked_before_its_rows_go() {
    both_ways(|store, guarded| async move {
        let u = user("u");
        store.insert_user(&u).await.unwrap();
        if !guarded {
            store.without_guard("delete_user");
        }
        let (a, b) = (store.clone(), store.clone());
        // Held once its tokens are deleted: statement 5, after the read of
        // the revision and the deletes of codes, content sessions and
        // sessions.
        let (deleted, inserted, waited) = race(
            &store,
            "delete_user",
            Point::AfterStatement(5),
            async move { a.delete_user(u.id, 1).await },
            async move { b.insert_token(&token(&u, "late")).await },
        )
        .await;
        assert_eq!(waited, guarded);
        if guarded {
            deleted.unwrap();
            assert_eq!(inserted, Err(StoreError::InUse));
        } else {
            // The token came in after the tokens were deleted: the delete
            // of the user fails, though nothing that stays refers to it.
            inserted.unwrap();
            assert_eq!(deleted, Err(StoreError::InUse));
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_deleted_group_is_locked_before_its_members_go() {
    both_ways(|store, guarded| async move {
        let u = user("u");
        store.insert_user(&u).await.unwrap();
        let g = group("g");
        store.insert_group(&g).await.unwrap();
        if !guarded {
            store.without_guard("delete_group");
        }
        let (a, b) = (store.clone(), store.clone());
        // Held once its members are deleted: statement 2.
        let (deleted, added, waited) = race(
            &store,
            "delete_group",
            Point::AfterStatement(2),
            async move { a.delete_group(g.id, 1).await },
            async move { b.add_group_member(g.id, u.id, NOW).await },
        )
        .await;
        assert_eq!(waited, guarded);
        if guarded {
            deleted.unwrap();
            assert_eq!(added, Err(StoreError::InUse));
        } else {
            added.unwrap();
            assert_eq!(deleted, Err(StoreError::InUse));
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn deleted_sessions_are_locked_before_their_content_sessions_go() {
    both_ways(|store, guarded| async move {
        let u = user("u");
        store.insert_user(&u).await.unwrap();
        let s = session(&u, "s");
        store.insert_session(&s).await.unwrap();
        if !guarded {
            store.without_guard("delete_sessions_of_user");
        }
        let (a, b) = (store.clone(), store.clone());
        // Held once the content sessions are deleted: statement 3, after
        // the list of sessions and the delete of codes.
        let (deleted, inserted, waited) = race(
            &store,
            "delete_sessions_of_user",
            Point::AfterStatement(3),
            async move { a.delete_sessions_of_user(u.id, None).await },
            async move { b.insert_content_session(&content_session(&s)).await },
        )
        .await;
        assert_eq!(waited, guarded);
        if guarded {
            assert_eq!(deleted, Ok(1));
            assert_eq!(inserted, Err(StoreError::InUse));
        } else {
            inserted.unwrap();
            assert_eq!(deleted, Err(StoreError::InUse));
        }
    })
    .await;
}

/// A dashboard code of `of`'s, for the races below.
fn dashboard_code_of(of: &Session, hash: &str) -> openseat_store::model::DashboardCode {
    openseat_store::model::DashboardCode {
        id: AuthCodeId::new(),
        created_at: NOW,
        updated_at: NOW,
        revision: 1,
        code_hash: hash.to_owned(),
        challenge_hash: "challenge".to_owned(),
        session_id: of.id,
        expires_at: NOW + 60_000,
        used_at: None,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_renewal_does_not_outlive_the_end_of_the_session_s_tokens() {
    // DB-25 (2): making a token and ending the tokens take the session's
    // row first, so a renewal either comes before the end (and its
    // successor goes with the rest) or finds nothing to renew.
    both_ways(|store, guarded| async move {
        let u = user("u");
        store.insert_user(&u).await.unwrap();
        let s = session(&u, "s");
        store.insert_session(&s).await.unwrap();
        let mut first = token(&u, "dt-1");
        first.form = TokenForm::Dashboard;
        store
            .issue_dashboard_token(&first, s.id, None, NOW)
            .await
            .unwrap();
        if !guarded {
            store.without_guard("end_dashboard_tokens");
        }
        let (a, b) = (store.clone(), store.clone());
        let mut next = token(&u, "dt-2");
        next.form = TokenForm::Dashboard;
        let (ended, renewed, waited) = race(
            &store,
            "end_dashboard_tokens",
            Point::AfterGuard,
            async move { a.end_dashboard_tokens(s.id).await },
            async move {
                b.issue_dashboard_token(&next, s.id, Some(first.id), NOW)
                    .await
            },
        )
        .await;
        ended.unwrap();
        renewed.unwrap();
        let live = store.token_by_hash("dt-2").await.unwrap().is_some();
        assert_eq!(waited, guarded);
        if guarded {
            assert!(!live, "the renewal came after the end and left a token");
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_end_of_the_tokens_sees_the_successor_of_a_renewal_that_began_before_it() {
    // DB-25 (2): the renewal has replaced the old token (and holds its
    // row) when the ending starts. Without the session's row taken first
    // the ending waits for the old token's row, then goes on with the
    // tokens it saw, and the successor, made meanwhile, stays. With it the
    // ending comes after the renewal and ends the successor too.
    both_ways(|store, guarded| async move {
        let u = user("u");
        store.insert_user(&u).await.unwrap();
        let s = session(&u, "s");
        store.insert_session(&s).await.unwrap();
        let mut first = token(&u, "dt-1");
        first.form = TokenForm::Dashboard;
        store
            .issue_dashboard_token(&first, s.id, None, NOW)
            .await
            .unwrap();
        if !guarded {
            store.without_guard("end_dashboard_tokens");
        }
        let (a, b) = (store.clone(), store.clone());
        let mut next = token(&u, "dt-2");
        next.form = TokenForm::Dashboard;
        let (renewed, ended, _) = race(
            &store,
            "issue_dashboard_token",
            Point::AfterStatement(1),
            async move {
                a.issue_dashboard_token(&next, s.id, Some(first.id), NOW)
                    .await
            },
            async move { b.end_dashboard_tokens(s.id).await },
        )
        .await;
        renewed.unwrap();
        ended.unwrap();
        let live = store.token_by_hash("dt-2").await.unwrap().is_some();
        assert_eq!(
            live, !guarded,
            "the successor of a renewal that began before the ending outlives it only without the lock"
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_session_keeps_ten_unused_codes_under_many_callers_at_once() {
    // DB-27 (4): making a code takes the session's row, so the limit of
    // ten holds when many codes are made at once.
    let Some(case) = case().await else { return };
    let store = case.open().await;
    let u = user("u");
    store.insert_user(&u).await.unwrap();
    let s = session(&u, "s");
    store.insert_session(&s).await.unwrap();
    for round in 0..3 {
        let mut tasks = Vec::new();
        for n in 0..24 {
            let (store, s) = (store.clone(), s.clone());
            tasks.push(tokio::spawn(async move {
                store
                    .insert_dashboard_code(&dashboard_code_of(&s, &format!("dc-{round}-{n}")))
                    .await
                    .unwrap();
            }));
        }
        for task in tasks {
            task.await.unwrap();
        }
        let mut usable = 0;
        for r in 0..=round {
            for n in 0..24 {
                if store
                    .use_dashboard_code(&format!("dc-{r}-{n}"), NOW + 1)
                    .await
                    .unwrap()
                    .is_some()
                {
                    usable += 1;
                }
            }
        }
        assert_eq!(usable, 10, "round {round}: ten codes, no more");
    }
}

/// A review of `of`'s, for the races below.
fn review_of(of: &Session, user: &User, id: &str) -> openseat_store::model::Review {
    openseat_store::model::Review {
        id: id.to_owned(),
        created_at: NOW,
        updated_at: NOW,
        revision: 1,
        session_id: of.id,
        user_id: user.id,
        space_id: openseat_types::id::SpaceId::new(),
        space_name: "report".to_owned(),
        space_revision: 1,
        return_to: "/".to_owned(),
        changes: "[]".to_owned(),
        from_addr: "192.0.2.1".to_owned(),
        expires_at: NOW + 300_000,
        used_at: None,
        outcome: None,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_review_is_used_once_and_five_wait_at_most_under_many_callers() {
    // DB-26 (9) of the order: one statement decides each.
    let Some(case) = case().await else { return };
    let store = case.open().await;
    let u = user("u");
    store.insert_user(&u).await.unwrap();
    let s = session(&u, "s");
    store.insert_session(&s).await.unwrap();
    assert!(
        store
            .insert_review(&review_of(&s, &u, "rv-once"), 5, NOW)
            .await
            .unwrap()
    );
    let mut tasks = Vec::new();
    for _ in 0..8 {
        let store = store.clone();
        let id = s.id;
        tasks.push(tokio::spawn(async move {
            store.use_review("rv-once", id, NOW + 1).await.unwrap()
        }));
    }
    let mut won = 0;
    for task in tasks {
        if task.await.unwrap().is_some() {
            won += 1;
        }
    }
    assert_eq!(won, 1);
    // Twenty callers ask to leave a review waiting: five get one.
    let mut tasks = Vec::new();
    for n in 0..20 {
        let (store, row) = (store.clone(), review_of(&s, &u, &format!("rv-{n}")));
        tasks.push(tokio::spawn(async move {
            store.insert_review(&row, 5, NOW + 2).await.unwrap()
        }));
    }
    let mut stored = 0;
    for task in tasks {
        if task.await.unwrap() {
            stored += 1;
        }
    }
    assert_eq!(stored, 5);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_dashboard_code_is_used_by_one_caller() {
    // DB-25 (2): of two callers with one code exactly one gets it.
    let Some(case) = case().await else { return };
    let store = case.open().await;
    let u = user("u");
    store.insert_user(&u).await.unwrap();
    let s = session(&u, "s");
    store.insert_session(&s).await.unwrap();
    store
        .insert_dashboard_code(&dashboard_code_of(&s, "dc-race"))
        .await
        .unwrap();
    let mut tasks = Vec::new();
    for _ in 0..8 {
        let store = store.clone();
        tasks.push(tokio::spawn(async move {
            store.use_dashboard_code("dc-race", NOW + 1).await.unwrap()
        }));
    }
    let mut won = 0;
    for task in tasks {
        if task.await.unwrap().is_some() {
            won += 1;
        }
    }
    assert_eq!(won, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_session_that_comes_after_the_guard_is_not_deleted() {
    // Review B1-1, probe 1: the guard locks the sessions there are; one
    // inserted after it is listed, but not locked, so a content session
    // can come for it before the delete. Only the locked sessions go.
    both_ways(|store, guarded| async move {
        let u = user("u");
        store.insert_user(&u).await.unwrap();
        store.insert_session(&session(&u, "s1")).await.unwrap();
        if !guarded {
            store.without_guard("delete_sessions_of_user");
        }
        let mut after_guard = store.pause("delete_sessions_of_user", Point::AfterGuard);
        // After the list, the delete of codes and of content sessions.
        let mut after_list = store.pause("delete_sessions_of_user", Point::AfterStatement(3));
        let a = store.clone();
        let deleting = tokio::spawn(async move { a.delete_sessions_of_user(u.id, None).await });
        after_guard.reached().await;
        let late = session(&u, "s2");
        store.insert_session(&late).await.unwrap();
        after_guard.release();
        after_list.reached().await;
        let opened = content_session(&late);
        store.insert_content_session(&opened).await.unwrap();
        after_list.release();
        let deleted = deleting.await.unwrap();
        if guarded {
            assert_eq!(deleted, Ok(1));
            assert!(store.session(late.id).await.unwrap().is_some());
        } else {
            assert_eq!(deleted, Err(StoreError::InUse));
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_deleted_user_s_sessions_are_locked_before_their_content_sessions_go() {
    // Review B1-1, probe 2: a content session refers to a session, not to
    // the user, so the user's lock alone does not hold it back.
    both_ways(|store, guarded| async move {
        let u = user("u");
        store.insert_user(&u).await.unwrap();
        let s = session(&u, "s");
        store.insert_session(&s).await.unwrap();
        if !guarded {
            store.without_guard("delete_user");
        }
        let (a, b) = (store.clone(), store.clone());
        // Held once the content sessions are deleted: statement 3, after
        // the read of the revision and the delete of codes.
        let (deleted, inserted, waited) = race(
            &store,
            "delete_user",
            Point::AfterStatement(3),
            async move { a.delete_user(u.id, 1).await },
            async move { b.insert_content_session(&content_session(&s)).await },
        )
        .await;
        assert_eq!(waited, guarded);
        if guarded {
            deleted.unwrap();
            assert_eq!(inserted, Err(StoreError::InUse));
        } else {
            inserted.unwrap();
            assert_eq!(deleted, Err(StoreError::InUse));
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_counter_deleted_before_its_lock_is_placed_again() {
    // Review B1-2: the counter goes between its placing and its lock; the
    // transaction runs again, and the failure is counted.
    let Some(store) = fresh().await else { return };
    store
        .reserve_login_attempt("ada", addr(), NOW, POLICY)
        .await
        .unwrap();
    let mut placed = store.pause("reserve_login_attempt", Point::AfterStatement(1));
    let a = store.clone();
    let reserving =
        tokio::spawn(async move { a.reserve_login_attempt("ada", addr(), NOW, POLICY).await });
    placed.reached().await;
    store.delete_login_attempt("ada", addr()).await.unwrap();
    placed.release();
    assert!(matches!(
        reserving.await.unwrap().unwrap(),
        LoginReservation::Allowed(_)
    ));
    let failures = store
        .login_attempt("ada", addr())
        .await
        .unwrap()
        .unwrap()
        .failures;
    assert_eq!(failures, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn counters_deleted_before_their_locks_are_placed_again() {
    // Review B1-2, for several names at once.
    let Some(store) = fresh().await else { return };
    let keys = vec![
        ("ada".to_owned(), addr(), POLICY),
        ("hub".to_owned(), addr(), POLICY),
    ];
    store.reserve_login_attempts(&keys, NOW).await.unwrap();
    let mut placed = store.pause("reserve_login_attempts", Point::AfterStatement(2));
    let (a, k) = (store.clone(), keys.clone());
    let reserving = tokio::spawn(async move { a.reserve_login_attempts(&k, NOW).await });
    placed.reached().await;
    store.delete_login_attempt("hub", addr()).await.unwrap();
    placed.release();
    assert!(matches!(
        reserving.await.unwrap().unwrap(),
        LoginReservations::Allowed(_)
    ));
    let hub = store.login_attempt("hub", addr()).await.unwrap().unwrap();
    assert_eq!(hub.failures, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_counter_of_a_name_guards_each_failed_sign_in() {
    both_ways(|store, guarded| async move {
        store
            .reserve_login_attempt("ada", addr(), NOW, POLICY)
            .await
            .unwrap();
        if !guarded {
            store.without_guard("reserve_login_attempt");
        }
        let (a, b) = (store.clone(), store.clone());
        // Held once the count is read: statement 2, after the row's
        // placement.
        let (x, y, waited) = race(
            &store,
            "reserve_login_attempt",
            Point::AfterStatement(2),
            async move { a.reserve_login_attempt("ada", addr(), NOW, POLICY).await },
            async move { b.reserve_login_attempt("ada", addr(), NOW, POLICY).await },
        )
        .await;
        assert!(matches!(x.unwrap(), LoginReservation::Allowed(_)));
        assert!(matches!(y.unwrap(), LoginReservation::Allowed(_)));
        let failures = store
            .login_attempt("ada", addr())
            .await
            .unwrap()
            .unwrap()
            .failures;
        assert_eq!(waited, guarded);
        // Without the guard one failure is lost.
        assert_eq!(failures, if guarded { 3 } else { 2 });
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_counters_of_several_names_guard_each_failed_sign_in() {
    both_ways(|store, guarded| async move {
        let keys = vec![
            ("ada".to_owned(), addr(), POLICY),
            ("hub".to_owned(), addr(), POLICY),
        ];
        store.reserve_login_attempts(&keys, NOW).await.unwrap();
        if !guarded {
            store.without_guard("reserve_login_attempts");
        }
        let (a, b) = (store.clone(), store.clone());
        let (ka, kb) = (keys.clone(), keys.clone());
        // Held once both counts are read: statement 4, after the two
        // placements.
        let (x, y, waited) = race(
            &store,
            "reserve_login_attempts",
            Point::AfterStatement(4),
            async move { a.reserve_login_attempts(&ka, NOW).await },
            async move { b.reserve_login_attempts(&kb, NOW).await },
        )
        .await;
        assert!(matches!(x.unwrap(), LoginReservations::Allowed(_)));
        assert!(matches!(y.unwrap(), LoginReservations::Allowed(_)));
        assert_eq!(waited, guarded);
        for name in ["ada", "hub"] {
            let failures = store
                .login_attempt(name, addr())
                .await
                .unwrap()
                .unwrap()
                .failures;
            assert_eq!(failures, if guarded { 3 } else { 2 }, "{name}");
        }
    })
    .await;
}

const LIMIT: DeviceStartLimit = DeviceStartLimit {
    since: NOW - 3_600_000,
    max_from_net: 100,
    max_pending_from_net: 100,
    max_pending_from_prefix: 100,
    max_pending: 1,
    may_evict: false,
};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_key_of_device_codes_guards_the_cap_on_pending_codes() {
    both_ways(|store, guarded| async move {
        if !guarded {
            store.without_guard("start_device_code");
        }
        let (a, b) = (store.clone(), store.clone());
        let one = device_code("d1", "u1");
        let two = DeviceCode {
            client_net: "198.51.100.7".to_owned(),
            client_prefix: "198.51.100.0/24".to_owned(),
            ..device_code("d2", "u2")
        };
        // Held once the four counts are read.
        let (x, y, waited) = race(
            &store,
            "start_device_code",
            Point::AfterStatement(4),
            async move { a.start_device_code(&one, NOW, LIMIT).await },
            async move { b.start_device_code(&two, NOW, LIMIT).await },
        )
        .await;
        assert_eq!(x.unwrap(), DeviceStart::Stored { evicted: 0 });
        assert_eq!(waited, guarded);
        if guarded {
            assert_eq!(y.unwrap(), DeviceStart::Busy);
        } else {
            // Two pending codes, with room for one.
            assert_eq!(y.unwrap(), DeviceStart::Stored { evicted: 0 });
        }
    })
    .await;
}

const CAPS: SamlCaps = SamlCaps {
    per_net: 100,
    per_prefix: 100,
    total: 1,
};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_key_of_saml_requests_guards_the_cap_on_waiting_sign_ins() {
    both_ways(|store, guarded| async move {
        if !guarded {
            store.without_guard("insert_saml_request");
        }
        let (a, b) = (store.clone(), store.clone());
        let one = saml_request("192.0.2.1", "192.0.2.0/24");
        let two = saml_request("198.51.100.1", "198.51.100.0/24");
        let (k1, k2) = (one.key.clone(), two.key.clone());
        // Held once the three counts are read.
        let (x, y, waited) = race(
            &store,
            "insert_saml_request",
            Point::AfterStatement(3),
            async move { a.insert_saml_request(&one, CAPS).await },
            async move { b.insert_saml_request(&two, CAPS).await },
        )
        .await;
        assert_eq!(x.unwrap(), 0);
        let evicted = y.unwrap();
        assert_eq!(waited, guarded);
        let waiting = [
            store.saml_request(&k1).await.unwrap().is_some(),
            store.saml_request(&k2).await.unwrap().is_some(),
        ];
        if guarded {
            // The second made room by taking the first's place.
            assert_eq!((evicted, waiting), (1, [false, true]));
        } else {
            // Two waiting, with room for one.
            assert_eq!((evicted, waiting), (0, [true, true]));
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_code_guards_its_grant() {
    both_ways(|store, guarded| async move {
        let u = user("u");
        store.insert_user(&u).await.unwrap();
        let code = device_code("device", "user");
        store.insert_device_code(&code).await.unwrap();
        store
            .decide_device_code(code.id, u.id, Some(&["read".to_owned()]), None, NOW)
            .await
            .unwrap()
            .unwrap();
        if !guarded {
            store.without_guard("poll_device_code");
        }
        let (a, b) = (store.clone(), store.clone());
        // Held once the code is read.
        let (x, y, waited) = race(
            &store,
            "poll_device_code",
            Point::AfterStatement(1),
            async move { a.poll_device_code("device", NOW + 1, 0).await },
            async move { b.poll_device_code("device", NOW + 1, 0).await },
        )
        .await;
        let granted = [x.unwrap(), y.unwrap()]
            .iter()
            .filter(|poll| matches!(poll, DevicePoll::Granted(_)))
            .count();
        assert_eq!(waited, guarded);
        // Without the guard the token is given twice.
        assert_eq!(granted, if guarded { 1 } else { 2 });
    })
    .await;
}

/// C58(4), L4: a schema found empty is looked at again under the
/// migration lock. A Hub that found it empty, and that another Hub
/// migrated meanwhile, applies nothing before it holds the lease.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_schema_migrated_after_the_empty_look_is_not_migrated_before_the_lease() {
    let Some(case) = case().await else { return };
    let settings = case.settings();
    let mut holder = case.admin().await;
    let key = openseat_store::postgres::tx::advisory_key(&case.schema, "migrations", "");
    sqlx::query("SELECT pg_advisory_lock($1)")
        .bind(key)
        .execute(&mut holder)
        .await
        .unwrap();
    let (opened, ()) = tokio::join!(
        PgStore::open_with(&settings, NOW, Migrations::IfEmpty),
        async {
            // Once the store found the schema empty and waits for the
            // lock, the schema gets the record of another Hub's first
            // migration, made as the case's role.
            let mut waited = 0;
            loop {
                let waiting: i64 = sqlx::query_scalar(
                    "SELECT count(*) FROM pg_locks WHERE locktype = 'advisory' AND NOT granted
                       AND classid::bigint = (($1::bigint >> 32) & 4294967295)
                       AND objid::bigint = ($1::bigint & 4294967295)",
                )
                .bind(key)
                .fetch_one(&mut holder)
                .await
                .unwrap();
                if waiting > 0 {
                    break;
                }
                waited += 1;
                assert!(
                    waited < 600,
                    "the store did not wait for the migration lock"
                );
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            sqlx::query("SELECT set_config('role', $1, false)")
                .bind(&case.role)
                .execute(&mut holder)
                .await
                .unwrap();
            sqlx::query(
                "CREATE TABLE schema_migrations (
                    number bigint PRIMARY KEY NOT NULL, applied_at bigint NOT NULL)",
            )
            .execute(&mut holder)
            .await
            .unwrap();
            sqlx::query("INSERT INTO schema_migrations VALUES (17, 0)")
                .execute(&mut holder)
                .await
                .unwrap();
            sqlx::query("RESET ROLE")
                .execute(&mut holder)
                .await
                .unwrap();
            sqlx::query("SELECT pg_advisory_unlock($1)")
                .bind(key)
                .execute(&mut holder)
                .await
                .unwrap();
        }
    );
    opened
        .expect("the store opens and leaves the schema to the lease's holder")
        .close()
        .await;
    let applied: Vec<i64> = sqlx::query_scalar("SELECT number FROM schema_migrations")
        .fetch_all(&mut holder)
        .await
        .unwrap();
    assert_eq!(applied, [17], "a migration was applied before the lease");
}

// ---------------------------------------------------------------------
// The `hub` lease (C44).

/// A lease's timing for a test, in milliseconds.
fn timing(ttl: u64, writes_for: u64, answer_within: u64) -> LeaseTiming {
    LeaseTiming {
        ttl: Duration::from_millis(ttl),
        writes_for: Duration::from_millis(writes_for),
        answer_within: Duration::from_millis(answer_within),
    }
}

impl Case {
    /// A store of its own on the case's schema, as another process with
    /// the identity `identity` would open it (C56).
    async fn open_as(&self, identity: &str) -> PgStore {
        let mut settings = self.settings();
        settings.identity = identity.to_owned();
        PgStore::open(&settings, NOW)
            .await
            .expect("the store opens")
    }

    /// As [`Case::open_as`], with a `lock_timeout` of 30 s: for a test
    /// that looks at a wait for a lock, which must not end by the time
    /// limit while the test looks (C58(5)).
    async fn open_patient_as(&self, identity: &str) -> PgStore {
        let mut settings = self.settings();
        settings.identity = identity.to_owned();
        settings.lock_timeout = Duration::from_secs(30);
        PgStore::open(&settings, NOW)
            .await
            .expect("the store opens")
    }
}

/// Waits, for up to 60 s, until the `hub` lease has run out by the
/// server's clock.
async fn until_the_lease_ran_out(admin: &mut PgConnection) {
    for _ in 0..600 {
        let out: bool = sqlx::query_scalar(
            "SELECT expires_at <= (extract(epoch FROM clock_timestamp()) * 1000)::bigint
             FROM leases WHERE name = 'hub'",
        )
        .fetch_one(&mut *admin)
        .await
        .unwrap();
        if out {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("the lease did not run out");
}

/// How many server sessions carry the identity `identity`.
async fn sessions_of(admin: &mut PgConnection, identity: &str) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM pg_stat_activity
         WHERE application_name = $1 AND pid <> pg_backend_pid()",
    )
    .bind(format!("openseat-hub {identity}"))
    .fetch_one(&mut *admin)
    .await
    .unwrap()
}

/// A write of the store, to see whether it is sent: a lease of another
/// name.
async fn a_write(store: &PgStore, name: &str) -> Result<(), StoreError> {
    store
        .acquire_lease(name, "test", 60_000, NOW)
        .await
        .map(|_| ())
}

/// C58(4): every session of the store is read-only by default; only the
/// store's own transactions ask to write, so a write sent outside them is
/// refused by the server, whatever its spelling.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_write_outside_the_store_s_transactions_is_refused_by_the_server() {
    let Some(store) = fresh().await else { return };
    let mut session = store.session_for_tests().await.unwrap();
    let setting: String = sqlx::query_scalar("SHOW default_transaction_read_only")
        .fetch_one(&mut session)
        .await
        .unwrap();
    assert_eq!(setting, "on");
    let refused = |e: sqlx::Error| {
        e.as_database_error()
            .and_then(|db| db.code())
            .map(|code| code.into_owned())
    };
    // Outside any transaction.
    for (what, sent) in [
        (
            "an update",
            sqlx::query("UPDATE installation SET id = id")
                .execute(&mut session)
                .await,
        ),
        (
            "a delete",
            sqlx::query("delete   from leases")
                .execute(&mut session)
                .await,
        ),
        (
            "a table",
            sqlx::query("CREATE TABLE later (id bigint)")
                .execute(&mut session)
                .await,
        ),
        (
            "an emptying",
            sqlx::query("TRUNCATE leases").execute(&mut session).await,
        ),
    ] {
        let e = sent.expect_err(what);
        assert_eq!(refused(e).as_deref(), Some("25006"), "{what}");
    }
    // In a transaction that did not ask to write.
    sqlx::query("BEGIN").execute(&mut session).await.unwrap();
    let e = sqlx::query("DELETE FROM leases")
        .execute(&mut session)
        .await
        .unwrap_err();
    assert_eq!(refused(e).as_deref(), Some("25006"));
    sqlx::query("ROLLBACK").execute(&mut session).await.unwrap();
    session.close().await.unwrap();
    // The store's own transaction writes.
    a_write(&store, "other").await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_hub_lease_has_one_holder_by_the_server_s_clock() {
    let Some(store) = fresh().await else { return };
    let mut first = store
        .hold_hub("hub-a", timing(60_000, 40_000, 5_000))
        .await
        .unwrap();
    let fencing = first.lease().fencing;
    match store.hold_hub("hub-b", timing(60_000, 40_000, 5_000)).await {
        Err(StoreError::HeldElsewhere(why)) => assert!(why.contains("hub-a"), "{why}"),
        Err(other) => panic!("expected HeldElsewhere, got {other:?}"),
        Ok(_) => panic!("two holders"),
    }
    assert_eq!(first.renew().await.unwrap().fencing, fencing);
    first.release().await.unwrap();
    let second = store
        .hold_hub("hub-b", timing(60_000, 40_000, 5_000))
        .await
        .unwrap();
    assert_eq!(second.lease().fencing, fencing + 1);
    assert!(second.lease().expires_at > 0);
}

/// C56(1), H-1: two processes whose pid and host name are the same, as
/// two containers with pid 1 and one host name, are two holders.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_holders_with_the_same_pid_and_host_never_renew_one_another_s_lease() {
    let Some(case) = case().await else { return };
    let a = case.open_as("a0000000000000000000000000000001").await;
    let b = case.open_as("b0000000000000000000000000000002").await;
    let text = "hub pid 1 on hub-0";
    let mut first = a.hold_hub(text, timing(2_000, 1_500, 1_000)).await.unwrap();
    assert!(
        first
            .lease()
            .holder
            .ends_with("[a0000000000000000000000000000001]"),
        "{}",
        first.lease().holder
    );
    // While the first's lease is valid the second neither takes nor renews it.
    match b.hold_hub(text, timing(2_000, 1_500, 1_000)).await {
        Err(StoreError::HeldElsewhere(_)) => {}
        Err(other) => panic!("expected HeldElsewhere, got {other:?}"),
        Ok(_) => panic!("the same pid and host took a valid lease"),
    }
    tokio::time::sleep(Duration::from_millis(2_300)).await;
    let second = b.hold_hub(text, timing(2_000, 1_500, 1_000)).await.unwrap();
    assert_eq!(second.lease().fencing, first.lease().fencing + 1);
    // The first finds another holder, and sends no write any more.
    match first.renew().await {
        Err(StoreError::HeldElsewhere(_)) => {}
        other => panic!("expected HeldElsewhere, got {other:?}"),
    }
    a.record(true);
    assert!(matches!(
        a_write(&a, "after").await,
        Err(StoreError::Unavailable(_))
    ));
    assert!(a.recorded().is_empty(), "a write was sent");
    a_write(&b, "after").await.unwrap();
}

/// C56(2), M-1: a renewal that its limit cut off drops its connection, and
/// the next is tried on a new one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_renewal_cut_off_by_its_limit_drops_its_connection() {
    let Some(case) = case().await else { return };
    let store = case.open_as("c0000000000000000000000000000003").await;
    let mut lease = store
        .hold_hub("hub", timing(30_000, 20_000, 500))
        .await
        .unwrap();
    let fencing = lease.lease().fencing;
    let mut admin = case.admin().await;
    let mut locker = admin.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM leases WHERE name = 'hub' FOR UPDATE")
        .execute(&mut *locker)
        .await
        .unwrap();
    let started = std::time::Instant::now();
    match lease.renew().await {
        Err(StoreError::Unavailable(_)) => {}
        other => panic!("expected Unavailable, got {other:?}"),
    }
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "the renewal waited {:?}",
        started.elapsed()
    );
    assert!(!lease.has_connection(), "the cut-off connection was kept");
    locker.commit().await.unwrap();
    assert_eq!(lease.renew().await.unwrap().fencing, fencing);
}

/// C56(2), H-2: the local deadline is counted from before the renewal was
/// sent, not from its answer.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_local_deadline_is_counted_from_before_the_renewal_was_sent() {
    let Some(case) = case().await else { return };
    let store = case.open_as("d0000000000000000000000000000004").await;
    let mut lease = store
        .hold_hub("hub", timing(30_000, 1_000, 5_000))
        .await
        .unwrap();
    let mut admin = case.admin().await;
    sqlx::query("BEGIN").execute(&mut admin).await.unwrap();
    sqlx::query("SELECT 1 FROM leases WHERE name = 'hub' FOR UPDATE")
        .execute(&mut admin)
        .await
        .unwrap();
    let unlock = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(700)).await;
        sqlx::query("COMMIT").execute(&mut admin).await.unwrap();
        admin
    });
    let before = lease_clock();
    lease.renew().await.unwrap();
    let answered = lease_clock();
    assert!(answered >= before + Duration::from_millis(600));
    assert!(lease.renewed_at() <= before + Duration::from_millis(50));
    let _admin = unlock.await.unwrap();
    // 1 s after it was sent, 0.3 s or less after its answer: no write.
    let due = before + Duration::from_millis(1_050);
    tokio::time::sleep(due.saturating_sub(lease_clock())).await;
    assert!(matches!(
        a_write(&store, "late").await,
        Err(StoreError::Unavailable(_))
    ));
}

/// C56(3): no commit is sent once the local deadline has passed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_commit_is_sent_after_the_local_deadline() {
    let Some(case) = case().await else { return };
    let store = case.open_as("e0000000000000000000000000000005").await;
    let _lease = store
        .hold_hub("hub", timing(30_000, 1_000, 5_000))
        .await
        .unwrap();
    let mut pause = store.pause("acquire_lease", Point::BeforeCommit);
    store.record(true);
    let writer = store.clone();
    let write = tokio::spawn(async move { a_write(&writer, "held").await });
    pause.reached().await;
    tokio::time::sleep(Duration::from_millis(1_100)).await;
    pause.release();
    assert!(matches!(
        write.await.unwrap(),
        Err(StoreError::Unavailable(_))
    ));
    let sent: Vec<String> = store.recorded().into_iter().map(|s| s.sql).collect();
    assert!(!sent.iter().any(|sql| sql == "COMMIT"), "{sent:?}");
    let mut admin = case.admin().await;
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM leases WHERE name = 'held'")
        .fetch_one(&mut admin)
        .await
        .unwrap();
    assert_eq!(rows, 0);
}

/// C56(3), H-3: a holder paused in the middle of a write commits nothing
/// after another took the lease over, and sends no write after it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_paused_holder_commits_nothing_after_the_take_over() {
    let Some(case) = case().await else { return };
    let a_id = "f0000000000000000000000000000006";
    let a = case.open_as(a_id).await;
    let b = case.open_as("f0000000000000000000000000000007").await;
    let _first = a
        .hold_hub("hub", timing(2_000, 1_500, 1_000))
        .await
        .unwrap();
    let mut pause = a.pause("acquire_lease", Point::AfterStatement(1));
    let writer = a.clone();
    let write = tokio::spawn(async move { a_write(&writer, "paused").await });
    pause.reached().await;
    let mut admin = case.admin().await;
    assert!(sessions_of(&mut admin, a_id).await >= 2);
    tokio::time::sleep(Duration::from_millis(2_300)).await;
    let _second = b
        .hold_hub("hub", timing(30_000, 20_000, 5_000))
        .await
        .unwrap();
    // The take-over ended every session of the first.
    assert_eq!(sessions_of(&mut admin, a_id).await, 0);
    pause.release();
    assert!(write.await.unwrap().is_err());
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM leases WHERE name = 'paused'")
        .fetch_one(&mut admin)
        .await
        .unwrap();
    assert_eq!(rows, 0, "the paused write committed after the take-over");
    a.record(true);
    assert!(matches!(
        a_write(&a, "next").await,
        Err(StoreError::Unavailable(_))
    ));
    assert!(
        a.recorded().is_empty(),
        "a write was sent after the deadline"
    );
}

/// Stage 5, C63(1), C64(1): the mark names its copy by a random id and by
/// the digest of the copy's file, and is written once: a second mark is
/// not written, and the answer is the mark the database has, so that a
/// copy does not take another copy's mark for its own. Two copies whose
/// files are equal are two copies: the id tells them apart. A mark of a
/// build that wrote no id, with a digest or without, is no copy's.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_mark_names_its_copy_and_is_written_once() {
    let Some(case) = case().await else { return };
    let store = case.open().await;
    assert_eq!(store.left().await.unwrap(), None);
    let (first, second) = ("1".repeat(32), "2".repeat(32));
    let (file, other_file) = ("a".repeat(64), "b".repeat(64));
    let mark = store
        .mark_left("left by the first", &first, &file)
        .await
        .unwrap();
    assert_eq!(mark.said, "left by the first");
    assert!(mark.names(&first, &file));
    // Another copy with an equal file; this copy with another file.
    assert!(!mark.names(&second, &file));
    assert!(!mark.names(&first, &other_file));
    assert!(!mark.names("", &file));
    assert_eq!(store.left().await.unwrap(), Some(mark.clone()));
    let kept = store
        .mark_left("left by the second", &second, &file)
        .await
        .unwrap();
    assert_eq!(kept, mark);
    assert!(!kept.names(&second, &file));
    assert_eq!(store.left().await.unwrap(), Some(mark));
    // Not an id, not a digest: nothing is written.
    for (copy, sha256) in [("not an id", &*file), (&*first, "not a digest")] {
        assert!(matches!(
            store.mark_left("left", copy, sha256).await,
            Err(StoreError::Invalid(_))
        ));
    }
    // The marks of earlier builds: a digest and no id, and neither.
    let mut admin = case.admin().await;
    for (stored, sha256) in [
        (
            format!("left, said an earlier build [sqlite_sha256 {file}]"),
            Some(file.clone()),
        ),
        ("left, said an earlier build".to_owned(), None),
    ] {
        sqlx::query("UPDATE leases SET holder = $1 WHERE name = 'database-left'")
            .bind(&stored)
            .execute(&mut admin)
            .await
            .unwrap();
        let old = store.left().await.unwrap().unwrap();
        assert_eq!(old.said, "left, said an earlier build");
        assert_eq!((old.copy.clone(), old.sha256.clone()), (None, sha256));
        assert!(!old.names(&first, &file) && !old.names("", &file));
        assert!(old.described().contains("names no copy"), "{old:?}");
    }
}

/// Stage 5, C62(1), C63(7): the mark is refused by the server's own check
/// of the lease, not by the local deadline. The holder's local deadline is
/// far away and nothing renews; the lease row names another holder, as
/// after a take by a Hub while this process stalled. The mark's
/// transaction is begun and its statement sent, and the check before the
/// commit refuses it: no mark is written.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_mark_is_refused_by_the_server_s_lease_check_once_another_holds_the_lease() {
    let Some(case) = case().await else { return };
    let store = case.open().await;
    let _held = store
        .hold_hub("db-copy", timing(60_000, 50_000, 5_000))
        .await
        .unwrap();
    let mut admin = case.admin().await;
    sqlx::query("UPDATE leases SET holder = 'another', fencing = fencing + 1 WHERE name = 'hub'")
        .execute(&mut admin)
        .await
        .unwrap();
    store.record(true);
    let refused = store
        .mark_left("left by a test", &"d".repeat(32), &"c".repeat(64))
        .await;
    match refused {
        Err(StoreError::Unavailable(why)) => {
            assert!(why.contains("the server no longer gives"), "{why}");
        }
        other => panic!("the mark was not refused by the server's check: {other:?}"),
    }
    // The local fence let the transaction begin: the refusal is the
    // server's.
    assert!(
        !store.recorded().is_empty(),
        "no statement was sent: the local fence refused the mark"
    );
    store.record(false);
    assert_eq!(written(&mut admin, "database-left").await, 0);
    assert_eq!(store.left().await.unwrap(), None);
}

/// Moves the server's expiry of the `hub` lease to `ms` from the server's
/// now, as a lost fail-over or a stepped clock on the server would.
async fn expire_in(admin: &mut PgConnection, ms: i64) {
    sqlx::query(
        "UPDATE leases SET expires_at = (extract(epoch FROM clock_timestamp()) * 1000)::bigint + $1
         WHERE name = 'hub'",
    )
    .bind(ms)
    .execute(&mut *admin)
    .await
    .unwrap();
}

/// How many rows the lease of the name `name` has: whether a write of
/// [`a_write`] committed.
async fn written(admin: &mut PgConnection, name: &str) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM leases WHERE name = $1")
        .bind(name)
        .fetch_one(&mut *admin)
        .await
        .unwrap()
}

/// Stage 5, C57(1), (7): a holder whose local deadline is far away, whose
/// lease the server let run out (the test moves its expiry), commits
/// nothing once another took the lease, with the ending of its sessions
/// switched off: the server's own check alone stops it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_server_alone_stops_a_holder_whose_lease_another_took() {
    let Some(case) = case().await else { return };
    let a_id = "a1000000000000000000000000000001";
    let a = case.open_as(a_id).await;
    let b = case.open_as("b1000000000000000000000000000002").await;
    b.keep_sessions_of_the_holder_before();
    let _first = a
        .hold_hub("hub", timing(60_000, 50_000, 5_000))
        .await
        .unwrap();
    a_write(&a, "before").await.unwrap();
    let mut admin = case.admin().await;
    expire_in(&mut admin, -1).await;
    let _second = b
        .hold_hub("hub", timing(60_000, 50_000, 5_000))
        .await
        .unwrap();
    // The first's sessions are still there, and its local deadline is
    // 50 s away.
    assert!(sessions_of(&mut admin, a_id).await >= 1);
    a.record(true);
    match a_write(&a, "after").await {
        Err(StoreError::Unavailable(_)) => {}
        other => panic!("expected Unavailable, got {other:?}"),
    }
    let sent: Vec<String> = a.recorded().into_iter().map(|s| s.sql).collect();
    assert!(!sent.iter().any(|sql| sql == "COMMIT"), "{sent:?}");
    assert!(sent.iter().any(|sql| sql == "ROLLBACK"), "{sent:?}");
    assert_eq!(written(&mut admin, "after").await, 0, "the first committed");
    a_write(&b, "after").await.unwrap();
}

/// Stage 5, C57(1), (7): a take waits for a transaction that already read
/// the lease row; that transaction commits, as the holder it read; once
/// the take has the row, the holder before commits nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_take_waits_for_a_transaction_that_has_read_the_lease() {
    let Some(case) = case().await else { return };
    // Waits for a lock are looked at with a `lock_timeout` of 30 s, and the
    // lease runs out 5 s after the margin, so that a slow runner neither
    // ends the wait nor misses the read (C58(5)). The paused writer keeps
    // its session busy, as a client that is there does: one that stalls
    // is the test after this one.
    let a = case
        .open_patient_as("a2000000000000000000000000000001")
        .await;
    let b_id = "b2000000000000000000000000000002";
    let b = case.open_patient_as(b_id).await;
    b.keep_sessions_of_the_holder_before();
    // A margin of 2 s: the server asks for an expiry 2 s ahead.
    let _first = a
        .hold_hub("hub", timing(10_000, 8_000, 30_000))
        .await
        .unwrap();
    let mut admin = case.admin().await;
    expire_in(&mut admin, 7_000).await;
    let mut pause = a.pause("acquire_lease", Point::AfterLeaseCheck);
    let writer = a.clone();
    let write = tokio::spawn(async move { a_write(&writer, "held").await });
    tokio::time::timeout(Duration::from_secs(30), pause.reached())
        .await
        .expect("the transaction read the lease row");
    // The lease runs out on the server while the transaction holds it.
    until_the_lease_ran_out(&mut admin).await;
    let taker = tokio::spawn(async move {
        b.hold_hub("hub", timing(30_000, 20_000, 30_000))
            .await
            .map(|lease| (lease, b))
    });
    // The take waits for the lock of the row.
    let mut waited = false;
    for _ in 0..1000 {
        let waiting: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity
             WHERE application_name = $1 AND wait_event_type = 'Lock'",
        )
        .bind(format!("openseat-hub {b_id}"))
        .fetch_one(&mut admin)
        .await
        .unwrap();
        if waiting > 0 {
            waited = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(waited, "the take did not wait for the transaction");
    assert!(!taker.is_finished());
    pause.release();
    write.await.unwrap().unwrap();
    let (_second, b) = taker.await.unwrap().unwrap();
    assert_eq!(written(&mut admin, "held").await, 1);
    match a_write(&a, "after").await {
        Err(StoreError::Unavailable(_)) => {}
        other => panic!("expected Unavailable, got {other:?}"),
    }
    assert_eq!(written(&mut admin, "after").await, 0);
    a_write(&b, "after").await.unwrap();
}

/// Stage 5, C58(1): a writer whose client stalls after its lease read
/// holds the lease gate for no more than 2 s: the server ends its session,
/// nothing of it is committed, and neither the holder's renewal nor
/// another Hub's take waits for it past the `lock_timeout` (5 s).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_writer_stalled_after_its_lease_read_stops_no_renewal_and_no_take() {
    let Some(case) = case().await else { return };
    let a = case.open_as("a6000000000000000000000000000001").await;
    let b = case.open_as("b6000000000000000000000000000002").await;
    b.keep_sessions_of_the_holder_before();
    let mut admin = case.admin().await;
    let mut lease = a
        .hold_hub("hub", timing(30_000, 20_000, 30_000))
        .await
        .unwrap();
    let fencing = lease.lease().fencing;

    // The holder renews while a stalled writer has read the lease row.
    let mut stall = a.stall("acquire_lease", Point::AfterLeaseCheck);
    let writer = a.clone();
    let write = tokio::spawn(async move { a_write(&writer, "stalled").await });
    tokio::time::timeout(Duration::from_secs(30), stall.reached())
        .await
        .expect("the write read the lease row");
    assert_eq!(lease.renew().await.unwrap().fencing, fencing);
    stall.release();
    assert!(write.await.unwrap().is_err(), "the stalled write was ended");
    assert_eq!(written(&mut admin, "stalled").await, 0);

    // Another Hub takes the lease once it has run out, while a writer of
    // the holder before is stalled after its read: each take is answered,
    // as held elsewhere until the lease runs out, never left to wait for
    // the gate past its `lock_timeout`.
    lease.release().await.unwrap();
    let _short = a
        .hold_hub("hub", timing(8_000, 7_000, 30_000))
        .await
        .unwrap();
    let mut stall = a.stall("acquire_lease", Point::AfterLeaseCheck);
    let writer = a.clone();
    let write = tokio::spawn(async move { a_write(&writer, "stalled again").await });
    tokio::time::timeout(Duration::from_secs(30), stall.reached())
        .await
        .expect("the write read the lease row");
    let started = std::time::Instant::now();
    let mut unanswered = Vec::new();
    let taken = loop {
        match b.hold_hub("hub", timing(30_000, 20_000, 30_000)).await {
            Ok(taken) => break taken,
            Err(StoreError::HeldElsewhere(_)) => {}
            Err(other) => unanswered.push(other.to_string()),
        }
        assert!(
            started.elapsed() < Duration::from_secs(60),
            "no take succeeded: {unanswered:?}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    assert!(
        unanswered.is_empty(),
        "takes waited for the gate: {unanswered:?}"
    );
    assert!(taken.lease().fencing > fencing);
    stall.release();
    assert!(write.await.unwrap().is_err());
    assert_eq!(written(&mut admin, "stalled again").await, 0);
    a_write(&b, "after").await.unwrap();
}

/// Waits up to 20 s until `n` sessions of the process `identity` wait for
/// a lock; whether they did.
async fn waiting_on_locks(admin: &mut PgConnection, identity: &str, n: i64) -> bool {
    for _ in 0..1000 {
        let waiting: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity
             WHERE application_name = $1 AND wait_event_type = 'Lock'",
        )
        .bind(format!("openseat-hub {identity}"))
        .fetch_one(&mut *admin)
        .await
        .unwrap();
        if waiting >= n {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    false
}

/// Stage 5, C57(1): a renewal cannot wait without end behind a stream of
/// writes. A write that reaches its lease read after a renewal began to
/// wait waits behind the renewal, so the renewal waits only for the
/// transactions already past that read, each with only its `COMMIT` left.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_write_that_comes_after_a_waiting_renewal_waits_behind_it() {
    let Some(case) = case().await else { return };
    let a_id = "a5000000000000000000000000000001";
    // A `lock_timeout` and a time to answer of 30 s: the waits are looked
    // at, and must not end by a limit meanwhile (C58(5)).
    let a = case.open_patient_as(a_id).await;
    let mut lease = a
        .hold_hub("hub", timing(30_000, 20_000, 30_000))
        .await
        .unwrap();
    let fencing = lease.lease().fencing;
    let mut admin = case.admin().await;
    let mut pause = a.pause("acquire_lease", Point::AfterLeaseCheck);
    let writer = a.clone();
    let first = tokio::spawn(async move { a_write(&writer, "first").await });
    tokio::time::timeout(Duration::from_secs(30), pause.reached())
        .await
        .expect("the first write read the lease row");
    let renewal = tokio::spawn(async move {
        let renewed = lease.renew().await.map(|held| held.fencing);
        (renewed, lease)
    });
    assert!(
        waiting_on_locks(&mut admin, a_id, 1).await,
        "the renewal did not wait for the write that read the lease row"
    );
    let writer = a.clone();
    let second = tokio::spawn(async move { a_write(&writer, "second").await });
    assert!(
        waiting_on_locks(&mut admin, a_id, 2).await,
        "the write after the renewal did not wait behind it"
    );
    assert!(!second.is_finished());
    assert!(!renewal.is_finished());
    assert_eq!(written(&mut admin, "second").await, 0);
    pause.release();
    first.await.unwrap().unwrap();
    let (renewed, _lease) = renewal.await.unwrap();
    assert_eq!(renewed.unwrap(), fencing);
    second.await.unwrap().unwrap();
    assert_eq!(written(&mut admin, "first").await, 1);
    assert_eq!(written(&mut admin, "second").await, 1);
}

/// Stage 5, C57(2): a take sent again by the same process finds its own
/// lease, valid, and keeps it with its fencing number, instead of waiting
/// for it or naming itself as another holder.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_take_sent_again_keeps_the_process_s_own_lease() {
    let Some(case) = case().await else { return };
    let a = case.open_as("a3000000000000000000000000000001").await;
    let first = a
        .hold_hub("hub", timing(30_000, 20_000, 5_000))
        .await
        .unwrap();
    let again = a
        .hold_hub("hub", timing(30_000, 20_000, 5_000))
        .await
        .unwrap();
    assert_eq!(again.lease().fencing, first.lease().fencing);
    assert_eq!(again.lease().holder, first.lease().holder);
    a_write(&a, "after").await.unwrap();
    // Another process still waits for it.
    let b = case.open_as("b3000000000000000000000000000002").await;
    assert!(matches!(
        b.hold_hub("hub", timing(30_000, 20_000, 5_000)).await,
        Err(StoreError::HeldElsewhere(_))
    ));
}

/// Stage 5, C57(7): renewals while a migration waits keep its commit: the
/// migration is fenced as every write is, and commits once it may.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_renewal_during_a_migration_lets_it_commit() {
    let Some(upgraded) = case().await else { return };
    let store = upgraded.open().await;
    store.close().await;
    let mut admin = upgraded.admin().await;
    sqlx::raw_sql(UNDO_ON_POSTGRES)
        .execute(&mut admin)
        .await
        .unwrap();
    sqlx::raw_sql(UNDO_20).execute(&mut admin).await.unwrap();
    let mut settings = upgraded.settings();
    settings.identity = "c4000000000000000000000000000003".to_owned();
    let store = PgStore::open_with(&settings, NOW, Migrations::None)
        .await
        .unwrap();
    let mut lease = store
        .hold_hub("hub", timing(10_000, 2_000, 5_000))
        .await
        .unwrap();
    // Another session holds the migration lock for 4 s: longer than
    // the 2 s the store writes for after a renewal.
    let key = openseat_store::postgres::tx::advisory_key(&settings.schema, "migrations", "");
    sqlx::query("SELECT pg_advisory_lock($1)")
        .bind(key)
        .execute(&mut admin)
        .await
        .unwrap();
    let migrating = store.clone();
    let migration = tokio::spawn(async move { migrating.migrate(NOW, None).await });
    let started = std::time::Instant::now();
    while started.elapsed() < Duration::from_millis(4_000) {
        tokio::time::sleep(Duration::from_millis(300)).await;
        lease.renew().await.unwrap();
    }
    sqlx::query("SELECT pg_advisory_unlock($1)")
        .bind(key)
        .execute(&mut admin)
        .await
        .unwrap();
    // Renewed until it has committed, as a Hub does: a slow machine may
    // need longer for that than the store writes for after one renewal.
    while !migration.is_finished() {
        assert!(
            started.elapsed() < Duration::from_secs(60),
            "the migration did not end once it had the lock"
        );
        lease.renew().await.unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    migration.await.unwrap().unwrap();
    assert!(store.peek_installation().await.unwrap().id.is_some());
}

/// C56(6): a schema that had tables before the migration that makes the
/// installation's id takes the id its data directory holds.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_schema_upgraded_takes_the_installation_s_id_it_is_given() {
    let Some(upgraded) = case().await else { return };
    let store = upgraded.open().await;
    store.close().await;
    let mut admin = upgraded.admin().await;
    sqlx::raw_sql(UNDO_ON_POSTGRES)
        .execute(&mut admin)
        .await
        .unwrap();
    sqlx::raw_sql(UNDO_20).execute(&mut admin).await.unwrap();
    let store = PgStore::open_with(&upgraded.settings(), NOW, Migrations::None)
        .await
        .unwrap();
    let peek = store.peek_installation().await.unwrap();
    assert!(peek.tables);
    assert_eq!(peek.id, None);
    store
        .migrate(NOW, Some("kept-in-the-data-directory"))
        .await
        .unwrap();
    assert_eq!(
        store.installation_id().await.unwrap(),
        "kept-in-the-data-directory"
    );
    // A new schema makes an id of its own; nothing is adopted into it.
    let Some(other) = case().await else { return };
    let store = PgStore::open_with(&other.settings(), NOW, Migrations::None)
        .await
        .unwrap();
    let peek = store.peek_installation().await.unwrap();
    assert!(!peek.tables);
    assert_eq!(peek.id, None);
}

// ---------------------------------------------------------------------
// P4: no SQL from outside. Every query of `src/postgres` is a text
// written in the source.

/// Every `.rs` file under `dir`, at any depth.
fn rust_files(dir: &std::path::Path, into: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            rust_files(&path, into);
        } else if path.extension().is_some_and(|x| x == "rs") {
            into.push(path);
        }
    }
}

/// What of the crate the scanner leaves out (P4): `ident.rs`, whose
/// function quotes the identifiers of `db copy`, and the SQLite code,
/// which builds texts at run time today (lists of `?`, statements chosen
/// from arrays).
const NOT_SCANNED: &[&str] = &["src/ident.rs", "src/sqlite/", "tests/sqlite_"];

#[test]
fn no_query_is_built_at_run_time() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    rust_files(&root.join("src"), &mut files);
    rust_files(&root.join("tests"), &mut files);
    files.retain(|f| {
        let relative = f
            .strip_prefix(root)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        !NOT_SCANNED.iter().any(|left| relative.starts_with(left))
    });
    files.sort();
    assert!(files.len() > 40, "{} files", files.len());
    // `sql` takes only a `&'static str`: a text made at run time cannot
    // reach it without being leaked.
    let module = std::fs::read_to_string(root.join("src/postgres/mod.rs")).unwrap();
    // So does `script`, the one way to a migration's text. Their bodies
    // are the only calls with a text that is not written there, but for a
    // query that is made again: its text is the one of a query it was
    // given, which `SqlStr` says.
    const WRAPPERS: [(&str, &str); 3] = [
        (
            "pub(crate) fn sql<'q>(text: &'static str) -> Query<'q> {",
            "sqlx::query(text)",
        ),
        (
            "pub(crate) fn script(text: &'static str) -> sqlx::RawSql {",
            "sqlx::raw_sql(text)",
        ),
        (
            "pub(crate) fn again(text: sqlx::SqlStr, arguments: PgArguments) -> Query<'static> {",
            "sqlx::query_with(text, arguments)",
        ),
    ];
    for (signature, _) in WRAPPERS {
        assert!(module.contains(signature), "{signature}");
    }
    // The functions that take a query's text; a bare name is refused
    // where it is imported, so that each is called by its path.
    const CALLS: [&str; 8] = [
        "query(",
        "query_as(",
        "query_scalar(",
        "query_with(",
        "query_as_with(",
        "query_scalar_with(",
        "raw_sql(",
        "PgConnection::execute(",
    ];
    // Methods of an executor that also take a text: a text made at run
    // time would show as one of these forms of their argument.
    const METHODS: [&str; 7] = [
        ".execute(",
        ".fetch(",
        ".fetch_all(",
        ".fetch_one(",
        ".fetch_optional(",
        ".prepare(",
        ".execute_many(",
    ];
    const MADE: [&str; 5] = ["&*", "format!", "&format!", "&s)", "s.as_str()"];
    for file in files {
        let text = std::fs::read_to_string(&file).unwrap();
        // This scanner names what it looks for; it is not scanned, nor is
        // what follows it: the test that prepares every text of the
        // source, which reads them from the files.
        let text = match text.find("#[test]\nfn no_query_is_built_at_run_time") {
            Some(at) => &text[..at],
            None => &text[..],
        };
        let name = file.display().to_string();
        let lines: Vec<&str> = text.lines().collect();
        for (n, line) in lines.iter().enumerate() {
            if n > 0
                && WRAPPERS
                    .iter()
                    .any(|(sig, body)| lines[n - 1].trim() == *sig && line.trim() == *body)
            {
                continue;
            }
            let code = line.split("//").next().unwrap_or("");
            let at = format!("{name}:{}", n + 1);
            assert!(
                !code.contains(".leak(") && !code.contains("Box::leak"),
                "{at}: a leaked text"
            );
            assert!(!code.contains("concat!("), "{at}: concat!");
            assert!(
                !code.contains("AssertSqlSafe"),
                "{at}: a text asserted to be safe"
            );
            if code.trim_start().starts_with("use sqlx") {
                for bare in ["query", "query_as", "query_scalar", "raw_sql"] {
                    let imported = code
                        .split(|c: char| !(c.is_alphanumeric() || c == '_'))
                        .any(|word| word == bare || word.starts_with("query_"));
                    assert!(!imported, "{at}: `{bare}` imported by its bare name");
                }
            }
            for call in CALLS {
                let mut rest = code;
                while let Some(found) = rest.find(call) {
                    let before = rest[..found].chars().last();
                    let after = &rest[found + call.len()..];
                    rest = after;
                    // `sqlx::query(` and the bare `query(`; not `.query(`
                    // or a longer name that ends so.
                    if before.is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '.') {
                        continue;
                    }
                    let argument = after.trim_start();
                    let literal = argument.is_empty()
                        || argument.starts_with('"')
                        || argument.starts_with("r\"")
                        || argument.starts_with("r#\"")
                        || argument
                            .chars()
                            .take_while(|c| *c != ')' && *c != ',')
                            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_');
                    assert!(literal, "{at}: a query that is not a text of the source");
                }
            }
            for method in METHODS {
                let mut rest = code;
                while let Some(found) = rest.find(method) {
                    let argument = rest[found + method.len()..].trim_start();
                    rest = &rest[found + method.len()..];
                    assert!(
                        !MADE.iter().any(|form| argument.starts_with(form)),
                        "{at}: a text made at run time given to `{method}`"
                    );
                }
            }
            for path in ["Executor::", "sqlx::Executor::"] {
                assert!(
                    !code.contains(path) || code.contains("sqlx::Executor::prepare(&mut"),
                    "{at}: an executor's method called by its path"
                );
            }
        }
    }
}

/// The store's own code says of a text made at run time that it is safe in
/// three places only, each read for what goes into it: the two of
/// `ident.rs`, and `built` of the SQLite code, whose parts are texts of the
/// source.
#[test]
fn a_text_is_asserted_safe_in_the_known_places_only() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    rust_files(&root, &mut files);
    let mut found = Vec::new();
    for file in files {
        let text = std::fs::read_to_string(&file).unwrap();
        let name = file.strip_prefix(&root).unwrap().to_string_lossy();
        for line in text.lines() {
            let code = line.split("//").next().unwrap_or("");
            if code.contains("AssertSqlSafe") {
                found.push(format!("{}: {}", name.replace('\\', "/"), code.trim()));
            }
        }
    }
    found.sort();
    assert_eq!(
        found,
        [
            "ident.rs: sqlx::query(sqlx::AssertSqlSafe(built.0.as_str()))",
            "ident.rs: sqlx::query(sqlx::AssertSqlSafe(built.0.as_str()))",
            "sqlite/mod.rs: ) -> sqlx::AssertSqlSafe<String> {",
            "sqlite/mod.rs: sqlx::AssertSqlSafe(text)",
        ]
    );
}

/// The texts of `src/postgres/` that are statements: every string literal
/// that starts with a statement's first word, as the compiler reads it.
fn statements_of_the_source() -> Vec<(String, String)> {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/postgres");
    let mut files = Vec::new();
    rust_files(&dir, &mut files);
    files.sort();
    let mut found = Vec::new();
    for file in files {
        let text = std::fs::read_to_string(&file).unwrap();
        let name = file.file_name().unwrap().to_string_lossy().into_owned();
        let mut chars = text.chars().peekable();
        let mut in_comment = false;
        let mut previous = ' ';
        while let Some(c) = chars.next() {
            if in_comment {
                in_comment = c != '\n';
                previous = c;
                continue;
            }
            if c == '/' && chars.peek() == Some(&'/') {
                in_comment = true;
                continue;
            }
            // A character literal such as '"' is not a string.
            if c != '"' || previous == '\'' {
                previous = c;
                continue;
            }
            let mut literal = String::new();
            while let Some(c) = chars.next() {
                match c {
                    '"' => break,
                    '\\' => match chars.next() {
                        Some('n') => literal.push('\n'),
                        Some('\n') => {
                            while chars.peek().is_some_and(|c| c.is_whitespace()) {
                                chars.next();
                            }
                        }
                        Some(other) => literal.push(other),
                        None => {}
                    },
                    other => literal.push(other),
                }
            }
            previous = '"';
            let first = literal.split_whitespace().next().unwrap_or("");
            if ["SELECT", "INSERT", "UPDATE", "DELETE", "WITH"].contains(&first) {
                found.push((name.clone(), literal));
            }
        }
    }
    found
}

#[tokio::test]
async fn every_statement_of_the_source_is_prepared_by_the_server() {
    use sqlx::SqlSafeStr as _;
    // L-2: each text is parsed and planned against a migrated schema, with
    // no type given for its parameters, as the server sees it first.
    let Some(case) = case().await else { return };
    let _store = case.open().await;
    let mut conn = case.admin().await;
    let statements = statements_of_the_source();
    assert!(statements.len() > 300, "{} statements", statements.len());
    let mut refused = Vec::new();
    for (file, text) in &statements {
        if let Err(e) =
            sqlx::Executor::prepare(&mut conn, sqlx::AssertSqlSafe(text.as_str()).into_sql_str())
                .await
        {
            refused.push(format!("{file}: {e}: {text}"));
        }
    }
    assert!(refused.is_empty(), "{}", refused.join("\n\n"));
}

// ---------------------------------------------------------------------
// Rows for the tests.

fn user(name: &str) -> User {
    User {
        id: UserId::new(),
        created_at: NOW,
        updated_at: NOW,
        revision: 1,
        name: name.to_owned(),
        email: None,
        role: ServerRole::Publisher,
        password_hash: None,
        must_change_password: false,
        otp_expires_at: None,
        disabled: false,
        mail_off: false,
        email_verified: true,
    }
}

fn group(name: &str) -> Group {
    Group {
        id: GroupId::new(),
        created_at: NOW,
        updated_at: NOW,
        revision: 1,
        name: name.to_owned(),
        source: LOCAL_SOURCE.to_owned(),
    }
}

fn identity(of: &User) -> Identity {
    Identity {
        id: IdentityId::new(),
        created_at: NOW,
        user_id: of.id,
        provider: "provider".to_owned(),
        subject: random_hex(),
    }
}

fn token(owner: &User, hash: &str) -> Token {
    Token {
        id: TokenId::new(),
        created_at: NOW,
        updated_at: NOW,
        revision: 1,
        user_id: owner.id,
        hash: hash.to_owned(),
        scopes: vec!["read".to_owned()],
        expires_at: NOW + 60_000,
        last_used_at: None,
        label: "laptop".to_owned(),
        interactive: false,
        signed_in_at: None,
        form: TokenForm::Hub,
    }
}

fn session(owner: &User, value_hash: &str) -> Session {
    Session {
        id: SessionId::new(),
        created_at: NOW,
        updated_at: NOW,
        revision: 1,
        user_id: owner.id,
        value_hash: value_hash.to_owned(),
        expires_at: NOW + 60_000,
        last_seen_at: NOW,
        signed_in_at: Some(NOW),
        not_after: None,
    }
}

fn content_session(of: &Session) -> ContentSession {
    ContentSession {
        id: ContentSessionId::new(),
        created_at: NOW,
        updated_at: NOW,
        revision: 1,
        session_id: of.id,
        at: None,
        value_hash: random_hex(),
        expires_at: NOW + 60_000,
    }
}

/// An auth code of `of`'s, for a space the caller puts in.
fn auth_code(of: &Session) -> AuthCode {
    AuthCode {
        id: AuthCodeId::new(),
        created_at: NOW,
        updated_at: NOW,
        revision: 1,
        code_hash: random_hex(),
        state_hash: "state".to_owned(),
        session_id: of.id,
        space_id: openseat_types::id::SpaceId::new(),
        address_id: None,
        expires_at: NOW + 60_000,
        used_at: None,
    }
}

fn device_code(device_hash: &str, user_hash: &str) -> DeviceCode {
    DeviceCode {
        id: DeviceCodeId::new(),
        created_at: NOW,
        updated_at: NOW,
        revision: 1,
        device_code_hash: device_hash.to_owned(),
        user_code_hash: user_hash.to_owned(),
        label: "laptop".to_owned(),
        client_addr: "192.0.2.7".parse().unwrap(),
        client_net: "192.0.2.7".to_owned(),
        client_prefix: "192.0.2.0/24".to_owned(),
        scopes: vec!["read".to_owned()],
        user_id: None,
        state: DeviceCodeState::Pending,
        last_polled_at: None,
        decided_at: None,
        fresh: false,
        signed_in_at: None,
        expires_at: NOW + 600_000,
    }
}

fn saml_request(net: &str, prefix: &str) -> SamlRequest {
    SamlRequest {
        key: random_hex(),
        provider_id: "provider".to_owned(),
        nonce_hash: "nonce".to_owned(),
        request_id: random_hex(),
        tracker: vec![1, 2, 3],
        return_to: "/".to_owned(),
        fresh: false,
        reauth_device: None,
        reauth_user: None,
        client_net: net.to_owned(),
        client_prefix: prefix.to_owned(),
        created_at: NOW,
        expires_at: NOW + 600_000,
    }
}

fn environment(key: &str) -> Environment {
    Environment {
        id: openseat_types::id::EnvironmentId::new(),
        created_at: NOW,
        updated_at: NOW,
        revision: 1,
        key: key.to_owned(),
        kind: EnvironmentKind::PythonUv,
        private_space_id: None,
        state: EnvironmentState::Building,
        size: None,
        last_used_at: NOW,
        backend: None,
        image_id: None,
    }
}

fn event() -> Event {
    Event {
        id: EventId::new(),
        created_at: NOW,
        space_id: None,
        actor_id: None,
        kind: "test.event".to_owned(),
        reason: None,
        detail: serde_json::json!({ "n": 1 }),
        source_addr: None,
    }
}

#[test]
fn the_kinds_table_names_every_write_method_once() {
    let mut names: Vec<&str> = KINDS.iter().map(|(name, _, _)| *name).collect();
    names.sort_unstable();
    let mut methods: Vec<&str> = WRITE_METHODS.to_vec();
    methods.sort_unstable();
    assert_eq!(names, methods);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_role_key_this_release_does_not_know_reads_as_no_access_and_is_kept() {
    let Some(case) = case().await else { return };
    let case = &case;
    role_keys::run(|| async move { openseat_store::HubStore::from(case.open().await) }).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_role_this_release_cannot_fully_read_keeps_what_it_knows() {
    let Some(store) = fresh().await else { return };
    let store = openseat_store::HubStore::from(store);
    conformance::roles::a_role_this_release_cannot_fully_read_keeps_what_it_knows(&store).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_update_keeps_the_permissions_this_release_does_not_know() {
    let Some(store) = fresh().await else { return };
    let store = openseat_store::HubStore::from(store);
    conformance::roles::an_update_keeps_the_permissions_this_release_does_not_know(&store).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn other_text_still_reads_as_unknown_and_is_kept() {
    let Some(store) = fresh().await else { return };
    let store = openseat_store::HubStore::from(store);
    conformance::roles::other_text_still_reads_as_unknown_and_is_kept(&store).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_groups_that_hold_a_server_role_are_listed() {
    let Some(store) = fresh().await else { return };
    let store = openseat_store::HubStore::from(store);
    conformance::roles::the_groups_that_hold_a_server_role_are_listed(&store).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_role_in_use_is_moved_to_its_replacement_in_one_step() {
    let Some(store) = fresh().await else { return };
    let store = openseat_store::HubStore::from(store);
    conformance::roles::a_role_in_use_is_moved_to_its_replacement_in_one_step(&store).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_environment_kind_this_release_does_not_know_is_read_listed_and_kept() {
    let Some(store) = fresh().await else { return };
    let store = openseat_store::HubStore::from(store);
    conformance::crud::an_environment_kind_this_release_does_not_know_is_read_listed_and_kept(
        &store,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_rule_writes_at_once_do_not_wait_on_each_other_and_a_role_write_waits_for_them() {
    use openseat_store::conformance::space;
    use openseat_store::model::{AccessRule, Principal, SpaceRole};
    use openseat_store::repo::{AccessRepo, SpaceRepo};
    let Some(store) = fresh().await else { return };
    let owner = user("owner");
    store.insert_user(&owner).await.unwrap();
    let (one, two) = (space("one", &owner), space("two", &owner));
    for s in [&one, &two] {
        store.insert_space(s).await.unwrap();
    }
    let rule = |space: &openseat_store::model::Space| AccessRule {
        created_at: NOW,
        space_id: space.id,
        principal: Principal::User(owner.id),
        role: SpaceRole::Viewer,
        galaxy_bound: false,
    };
    // The first write is held with the shared guard taken.
    let mut held = store.pause("put_access_rule", Point::AfterGuard);
    let a = store.clone();
    let first = rule(&one);
    let writing = tokio::spawn(async move { a.put_access_rule(&first).await });
    tokio::time::timeout(Duration::from_secs(10), held.reached())
        .await
        .expect("the rule write never took the shared guard of the roles");
    // A second rule write does not wait for it.
    let started = std::time::Instant::now();
    tokio::time::timeout(Duration::from_secs(10), store.put_access_rule(&rule(&two)))
        .await
        .expect("the second write waited for the first")
        .unwrap();
    assert!(started.elapsed() < Duration::from_secs(5));
    // A write of a role does: it ends only once the first is let go.
    let role = conformance::roles::custom(
        RoleKind::Space,
        &openseat_types::id::RoleId::new().to_string(),
        "waits",
        &[],
    );
    let b = store.clone();
    let making = tokio::spawn(async move { b.insert_role(&role).await });
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        !making.is_finished(),
        "a role was written under a held guard"
    );
    held.release();
    writing.await.unwrap().unwrap();
    making.await.unwrap().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_newer_schema_is_read_and_never_corrupt() {
    let Some(store) = fresh().await else { return };
    let store = openseat_store::HubStore::from(store);
    Box::pin(conformance::galaxies::the_newer_schema_is_read_and_never_corrupt(&store)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_owner_of_both_kinds_or_none_is_unknown() {
    let Some(store) = fresh().await else { return };
    let store = openseat_store::HubStore::from(store);
    Box::pin(conformance::galaxies::an_owner_of_both_kinds_or_none_is_unknown(&store)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_older_build_deletes_a_space_with_a_value() {
    let Some(store) = fresh().await else { return };
    let store = openseat_store::HubStore::from(store);
    conformance::generated::an_older_build_deletes_a_space_with_a_value(&store).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_older_build_deletes_a_space_with_a_generation() {
    let Some(store) = fresh().await else { return };
    let store = openseat_store::HubStore::from(store);
    conformance::cargo_caches::an_older_build_deletes_a_space_with_a_generation(&store).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_database_without_galaxies_reads_as_before() {
    let Some(store) = fresh().await else { return };
    let store = openseat_store::HubStore::from(store);
    Box::pin(conformance::galaxies::a_database_without_galaxies_reads_as_before(&store)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_handle_open_before_the_change_reads_after_it() {
    let Some(store) = fresh().await else { return };
    let store = openseat_store::HubStore::from(store);
    Box::pin(conformance::galaxies::a_handle_open_before_the_change_reads_after_it(&store)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_write_changes_a_space_of_an_unknown_owner() {
    let Some(store) = fresh().await else { return };
    let store = openseat_store::HubStore::from(store);
    Box::pin(conformance::galaxies::no_write_changes_a_space_of_an_unknown_owner(&store)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hub_wide_deletes_reach_a_galaxys_space() {
    let Some(store) = fresh().await else { return };
    let store = openseat_store::HubStore::from(store);
    Box::pin(conformance::galaxies::hub_wide_deletes_reach_a_galaxys_space(&store)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_bond_or_a_control_revision_out_of_place_is_refused() {
    let Some(store) = fresh().await else { return };
    let store = openseat_store::HubStore::from(store);
    Box::pin(conformance::galaxies::a_bond_or_a_control_revision_out_of_place_is_refused(&store))
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_clean_up_leaves_a_space_of_an_unknown_owner() {
    let Some(store) = fresh().await else { return };
    let store = openseat_store::HubStore::from(store);
    Box::pin(conformance::galaxies::the_clean_up_leaves_a_space_of_an_unknown_owner(&store)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_upgrade_gives_a_galaxys_space_no_backend() {
    let Some(store) = fresh().await else { return };
    let store = openseat_store::HubStore::from(store);
    Box::pin(conformance::galaxies::the_upgrade_gives_a_galaxys_space_no_backend(&store)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_role_a_galaxy_names_is_in_use_and_a_replaced_one_keeps_the_bond() {
    let Some(store) = fresh().await else { return };
    let store = openseat_store::HubStore::from(store);
    Box::pin(
        conformance::galaxies::a_role_a_galaxy_names_is_in_use_and_a_replaced_one_keeps_the_bond(
            &store,
        ),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_notification_recorded_for_an_unknown_owner_is_not_written() {
    let Some(store) = fresh().await else { return };
    let store = openseat_store::HubStore::from(store);
    Box::pin(
        conformance::galaxies::a_notification_recorded_for_an_unknown_owner_is_not_written(&store),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_upgrade_changes_no_space() {
    let Some(case) = case().await else { return };
    let store = openseat_store::HubStore::from(case.open().await);
    Box::pin(conformance::galaxies::the_upgrade_changes_no_space(
        store,
        async || openseat_store::HubStore::from(case.open().await),
    ))
    .await;
}

/// The test support that takes migration 40 out leaves the schema that the
/// files up to migration 39 make.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_fortieth_migration_undone_gives_the_schema_of_39_back() {
    let Some(case) = case().await else { return };
    let store = openseat_store::HubStore::from(case.open().await);
    openseat_store::testing_galaxies::undo(&store)
        .await
        .unwrap();
    let undone = openseat_store::testing_galaxies::schema(&store)
        .await
        .unwrap();
    store.close().await;

    // A schema with the files as they are, and nothing else. The store's
    // role owns what they make.
    let plain = self::case().await.unwrap();
    let mut conn = plain.admin().await;
    sqlx::query("SELECT set_config('role', $1, false)")
        .bind(&plain.role)
        .execute(&mut conn)
        .await
        .unwrap();
    let mut files: Vec<_> =
        std::fs::read_dir(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("migrations/postgres"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                let name = path.file_name().unwrap().to_str().unwrap();
                ("0017".."0040").contains(&&name[..4])
            })
            .collect();
    files.sort();
    assert_eq!(files.len(), 23);
    sqlx::raw_sql(
        "CREATE TABLE schema_migrations (number bigint PRIMARY KEY, applied_at bigint NOT NULL)",
    )
    .execute(&mut conn)
    .await
    .unwrap();
    for file in files {
        let text = std::fs::read_to_string(&file).unwrap();
        sqlx::raw_sql(sqlx::AssertSqlSafe(text))
            .execute(&mut conn)
            .await
            .unwrap();
    }
    let store = PgStore::open_with(&plain.settings(), NOW, Migrations::None)
        .await
        .unwrap();
    let want = store.schema().await.unwrap();
    store.close().await;
    assert!(!want.tables.contains_key("galaxies"));
    let found: Vec<String> = differences(&want, &undone)
        .iter()
        .map(ToString::to_string)
        .collect();
    assert_eq!(found, Vec::<String>::new());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_space_has_exactly_one_owner() {
    let Some(store) = fresh().await else { return };
    let store = openseat_store::HubStore::from(store);
    Box::pin(conformance::galaxies::a_space_has_exactly_one_owner(&store)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_seeded_galaxy_roles_are_the_catalogues() {
    let Some(store) = fresh().await else { return };
    let store = openseat_store::HubStore::from(store);
    Box::pin(conformance::galaxies::the_seeded_galaxy_roles_are_the_catalogues(&store)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_name_of_a_connect_item_is_free_in_another_galaxy() {
    let Some(store) = fresh().await else { return };
    let store = openseat_store::HubStore::from(store);
    Box::pin(conformance::galaxies::a_name_of_a_connect_item_is_free_in_another_galaxy(&store))
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_galaxy_is_made_with_its_first_owner() {
    let Some(store) = fresh().await else { return };
    let store = openseat_store::HubStore::from(store);
    Box::pin(conformance::galaxies::a_galaxy_is_made_with_its_first_owner(&store)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_galaxy_is_changed_and_deleted_at_the_revision_read() {
    let Some(store) = fresh().await else { return };
    let store = openseat_store::HubStore::from(store);
    Box::pin(conformance::galaxies::a_galaxy_is_changed_and_deleted_at_the_revision_read(&store))
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_prefix_of_a_galaxys_addresses_is_kept_free() {
    let Some(store) = fresh().await else { return };
    let store = openseat_store::HubStore::from(store);
    Box::pin(conformance::galaxies::the_prefix_of_a_galaxys_addresses_is_kept_free(&store)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_last_direct_owner_stays() {
    let Some(store) = fresh().await else { return };
    let store = openseat_store::HubStore::from(store);
    Box::pin(conformance::galaxies::the_last_direct_owner_stays(&store)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn members_go_with_their_account_or_group() {
    let Some(store) = fresh().await else { return };
    let store = openseat_store::HubStore::from(store);
    Box::pin(conformance::galaxies::members_go_with_their_account_or_group(&store)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_of_control_moves_the_control_revision() {
    let Some(store) = fresh().await else { return };
    let store = openseat_store::HubStore::from(store);
    Box::pin(conformance::galaxies::a_change_of_control_moves_the_control_revision(&store)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_member_is_a_principal_and_a_role_that_exist() {
    let Some(store) = fresh().await else { return };
    let store = openseat_store::HubStore::from(store);
    Box::pin(conformance::galaxies::a_member_is_a_principal_and_a_role_that_exist(&store)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_galaxy_role_has_the_shape_of_the_design() {
    let Some(store) = fresh().await else { return };
    let store = openseat_store::HubStore::from(store);
    Box::pin(conformance::galaxies::a_galaxy_role_has_the_shape_of_the_design(&store)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_galaxy_role_in_use_is_not_deleted() {
    let Some(store) = fresh().await else { return };
    let store = openseat_store::HubStore::from(store);
    Box::pin(conformance::galaxies::a_galaxy_role_in_use_is_not_deleted(
        &store,
    ))
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_row_of_an_account_that_is_gone_is_nobody() {
    let Some(store) = fresh().await else { return };
    let store = openseat_store::HubStore::from(store);
    Box::pin(conformance::galaxies::the_row_of_an_account_that_is_gone_is_nobody(&store)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_member_changes_at_the_revision_read() {
    let Some(store) = fresh().await else { return };
    let store = openseat_store::HubStore::from(store);
    Box::pin(conformance::galaxies::a_member_changes_at_the_revision_read(&store)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_space_is_made_in_a_galaxy() {
    let Some(store) = fresh().await else { return };
    let store = openseat_store::HubStore::from(store);
    Box::pin(conformance::galaxies::a_space_is_made_in_a_galaxy(&store)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_space_moves_in_and_out() {
    let Some(store) = fresh().await else { return };
    let store = openseat_store::HubStore::from(store);
    Box::pin(conformance::galaxies::a_space_moves_in_and_out(&store)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_move_that_cannot_be_is_refused() {
    let Some(store) = fresh().await else { return };
    let store = openseat_store::HubStore::from(store);
    Box::pin(conformance::galaxies::a_move_that_cannot_be_is_refused(
        &store,
    ))
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_owner_attachment_stops_a_move_in() {
    let Some(store) = fresh().await else { return };
    let store = openseat_store::HubStore::from(store);
    Box::pin(conformance::galaxies::an_owner_attachment_stops_a_move_in(
        &store,
    ))
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_attachment_is_of_the_owner_that_was_read() {
    let Some(store) = fresh().await else { return };
    let store = openseat_store::HubStore::from(store);
    Box::pin(conformance::galaxies::an_attachment_is_of_the_owner_that_was_read(&store)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_galaxys_space_has_no_owners_act() {
    let Some(store) = fresh().await else { return };
    let store = openseat_store::HubStore::from(store);
    Box::pin(conformance::galaxies::a_galaxys_space_has_no_owners_act(
        &store,
    ))
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deployment_under_way_stops_a_move() {
    let Some(store) = fresh().await else { return };
    let store = openseat_store::HubStore::from(store);
    Box::pin(conformance::galaxies::a_deployment_under_way_stops_a_move(
        &store,
    ))
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_or_a_backends_move_under_way_stops_a_move() {
    let Some(store) = fresh().await else { return };
    let store = openseat_store::HubStore::from(store);
    Box::pin(conformance::galaxies::a_change_or_a_backends_move_under_way_stops_a_move(&store))
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_offer_ends() {
    let Some(store) = fresh().await else { return };
    let store = openseat_store::HubStore::from(store);
    Box::pin(conformance::galaxies::an_offer_ends(&store)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn self_access_ends_with_a_move() {
    let Some(store) = fresh().await else { return };
    let store = openseat_store::HubStore::from(store);
    Box::pin(conformance::galaxies::self_access_ends_with_a_move(&store)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_offer_ends_with_its_maker() {
    let Some(store) = fresh().await else { return };
    let store = openseat_store::HubStore::from(store);
    Box::pin(conformance::galaxies::an_offer_ends_with_its_maker(&store)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn offers_and_mounts_go_with_their_account_or_space() {
    let Some(store) = fresh().await else { return };
    let store = openseat_store::HubStore::from(store);
    Box::pin(conformance::galaxies::offers_and_mounts_go_with_their_account_or_space(&store)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn max_spaces_holds() {
    let Some(store) = fresh().await else { return };
    let store = openseat_store::HubStore::from(store);
    Box::pin(conformance::galaxies::max_spaces_holds(&store)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_bound_rule_is_kept_by_a_write_of_the_access_list() {
    let Some(store) = fresh().await else { return };
    let store = openseat_store::HubStore::from(store);
    Box::pin(conformance::galaxies::a_bound_rule_is_kept_by_a_write_of_the_access_list(&store))
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_grant_for_a_galaxys_space_has_its_control_revision() {
    let Some(store) = fresh().await else { return };
    let store = openseat_store::HubStore::from(store);
    Box::pin(conformance::galaxies::a_grant_for_a_galaxys_space_has_its_control_revision(&store))
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_volume_of_a_newer_release_is_left() {
    let Some(store) = fresh().await else { return };
    let store = openseat_store::HubStore::from(store);
    Box::pin(conformance::volumes::a_volume_of_a_newer_release_is_left(
        &store,
    ))
    .await;
}

/// Each of the two changes of an account waits, where it disables the
/// account, for a write that decides over the owners of a galaxy the
/// account is a member of, and no other change does. The race
/// `an_owner_who_leaves_while_the_other_is_disabled_is_noticed` has the
/// consequence; this says of each method that it takes the lock.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_account_is_disabled_after_the_decision_over_its_galaxies() {
    let Some(case) = case().await else { return };
    let store = case.open().await;
    let (gown, gmem) = (user("gown"), user("gmem"));
    store.insert_user(&gown).await.unwrap();
    store.insert_user(&gmem).await.unwrap();
    let gx = conformance::galaxy("analytics");
    let owner = conformance::galaxy_member(
        &gx,
        openseat_store::model::Principal::User(gown.id),
        "owner",
    );
    store.insert_galaxy(&gx, &owner, 9).await.unwrap();
    let member = conformance::galaxy_member(
        &gx,
        openseat_store::model::Principal::User(gmem.id),
        "member",
    );
    store.put_galaxy_member(&member, 0, 1).await.unwrap();
    let (mut holder, mut watcher) = (case.admin().await, case.admin().await);
    for keeping_an_admin in [false, true] {
        let change = |of: User| {
            let store = store.clone();
            async move {
                if keeping_an_admin {
                    store.update_user_keeping_an_admin(&of).await
                } else {
                    store.update_user(&of).await
                }
            }
        };
        sqlx::raw_sql("BEGIN; SELECT id FROM galaxies FOR NO KEY UPDATE")
            .execute(&mut holder)
            .await
            .unwrap();
        // An account that stays enabled does not wait.
        let mut of = store.user(gmem.id).await.unwrap().unwrap();
        of.disabled = false;
        let mut of = change(of).await.unwrap();
        of.disabled = true;
        let disabling = tokio::spawn(change(of));
        let mut waits = false;
        for _ in 0..1000 {
            waits = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM pg_stat_activity
                 WHERE usename = $1 AND wait_event_type = 'Lock')",
            )
            .bind(&case.role)
            .fetch_one(&mut watcher)
            .await
            .unwrap();
            if waits || disabling.is_finished() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        assert!(waits, "keeping an administrator: {keeping_an_admin}");
        sqlx::raw_sql("COMMIT").execute(&mut holder).await.unwrap();
        assert!(disabling.await.unwrap().unwrap().disabled);
    }
}

/// Every writer that names an account, a galaxy and a space takes its locks
/// in that order, and decides under them: it waits for the row that `held`
/// locks while it holds none of the rows of `free`, and answers by what the
/// other transaction (`does`) committed. The races find most of this by
/// chance; this finds it each time.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_writes_of_a_galaxys_space_wait_in_the_order_of_the_locks() {
    use openseat_store::model::DeploymentState;
    use openseat_store::model::{MoveTo, OFFER_LASTS_MS, Owner, Principal, SpaceOffer};
    use openseat_store::repo::DeploymentRepo;
    let account = "SELECT id FROM users WHERE name = 'maker' FOR UPDATE";
    let galaxy = "SELECT id FROM galaxies FOR NO KEY UPDATE";
    let board = "SELECT id FROM spaces WHERE name = 'board' FOR NO KEY UPDATE";
    let mine = "SELECT id FROM spaces WHERE name = 'mine' FOR NO KEY UPDATE";
    let filled = "UPDATE spaces SET owner_id = NULL, galaxy_id = (SELECT id FROM galaxies)
         WHERE name = 'beside'";
    let left = "DELETE FROM space_offers;
         DELETE FROM addresses WHERE value = 'mine';
         DELETE FROM spaces WHERE owner_id = (SELECT id FROM users WHERE name = 'maker');
         DELETE FROM users WHERE name = 'maker'";
    let full = Err(StoreError::AtLimit {
        bound: "max_spaces",
        max: 2,
    });
    let begun = "UPDATE deployments SET state = 'queued'";
    let gone = Err(StoreError::NotFound);
    let cases = [
        // The bound is counted under the galaxy's lock.
        ("create", galaxy, vec![], filled, full.clone()),
        ("move in", galaxy, vec![mine], filled, full),
        // Whose space it is, is read under the space's.
        (
            "move in",
            mine,
            vec![],
            "UPDATE spaces SET revision = revision + 1 WHERE name = 'mine'",
            Err(StoreError::Conflict),
        ),
        // A deployment that begins under the space's lock leaves the
        // space's revision as it is.
        ("move in", mine, vec![], begun, Err(StoreError::InProgress)),
        ("accept", board, vec![], begun, Err(StoreError::InProgress)),
        // The account is held before both.
        ("create", account, vec![galaxy], left, gone.clone()),
        ("move in", account, vec![galaxy, mine], "SELECT 1", Ok(())),
        ("offer", account, vec![board], left, gone.clone()),
        ("accept", account, vec![board], left, gone.clone()),
        // An offer is withdrawn, made and accepted one at a time.
        ("accept", board, vec![], "DELETE FROM space_offers", gone),
        ("offer", board, vec![], "SELECT 1", Ok(())),
        ("withdraw", board, vec![], "SELECT 1", Ok(())),
    ];
    for (write, held, free, does, answer) in cases {
        let name = format!("{write}, held by {held}, which does {does}");
        let Some(case) = case().await else { return };
        let store = case.open().await;
        let (gown, maker) = (user("gown"), user("maker"));
        store.insert_user(&gown).await.unwrap();
        store.insert_user(&maker).await.unwrap();
        let gx = conformance::galaxy("analytics");
        let owner = conformance::galaxy_member(&gx, Principal::User(gown.id), "owner");
        store.insert_galaxy(&gx, &owner, 9).await.unwrap();
        let mut gx = store.galaxy(gx.id).await.unwrap().unwrap();
        gx.bounds.max_spaces = 2;
        store.update_galaxy(&gx).await.unwrap();
        let in_gx = |name: &str| {
            let mut space = conformance::space(name, &gown);
            space.owner = Owner::Galaxy(gx.id);
            space
        };
        let (board, new) = (in_gx("board"), in_gx("new"));
        store.insert_space_in_galaxy(&board, gown.id).await.unwrap();
        let mine = conformance::space("mine", &maker);
        store.insert_space(&mine).await.unwrap();
        if does == begun {
            for (of, by) in [(&mine, &maker), (&board, &gown)] {
                let files = conformance::bundle(of, "sha256:aaaa");
                store.insert_bundle(&files).await.unwrap();
                let mut over = conformance::deployment(&files, by);
                over.state = DeploymentState::Failed;
                store.lock_space(&over).await.unwrap();
            }
        }
        let beside = conformance::space("beside", &gown);
        store.insert_space(&beside).await.unwrap();
        let offer = SpaceOffer {
            space_id: board.id,
            created_at: NOW,
            updated_at: NOW,
            revision: 1,
            to_user: maker.id,
            by_user: gown.id,
            expires_at: NOW + OFFER_LASTS_MS,
        };
        if matches!(write, "accept" | "withdraw") {
            store.put_offer(&offer).await.unwrap();
        }
        let (mut holder, mut watcher) = (case.admin().await, case.admin().await);
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!("BEGIN; {held}")))
            .execute(&mut holder)
            .await
            .unwrap();
        let writing = tokio::spawn({
            let store = store.clone();
            async move {
                match write {
                    "create" => store.insert_space_in_galaxy(&new, maker.id).await,
                    "move in" => {
                        let to = MoveTo::Galaxy(gx.id);
                        store
                            .move_space(
                                mine.id,
                                1,
                                to,
                                NOW,
                                &openseat_store::conformance::galaxies::move_events(mine.id),
                            )
                            .await
                            .map(|_| ())
                    }
                    "accept" => {
                        let to = MoveTo::Offered(maker.id);
                        store
                            .move_space(
                                board.id,
                                1,
                                to,
                                NOW,
                                &openseat_store::conformance::galaxies::move_events(board.id),
                            )
                            .await
                            .map(|_| ())
                    }
                    "offer" => store.put_offer(&offer).await,
                    _ => store.delete_offer(board.id, None).await.map(|_| ()),
                }
            }
        });
        let mut waits = false;
        for _ in 0..1000 {
            waits = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM pg_stat_activity
                 WHERE usename = $1 AND wait_event_type = 'Lock')",
            )
            .bind(&case.role)
            .fetch_one(&mut watcher)
            .await
            .unwrap();
            if waits || writing.is_finished() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        assert!(waits, "{name}: does not wait");
        for row in free {
            let taken = sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
                "BEGIN; {row} NOWAIT; ROLLBACK"
            )))
            .execute(&mut watcher)
            .await;
            assert!(taken.is_ok(), "{name}: holds {row}: {taken:?}");
        }
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!("{does}; COMMIT")))
            .execute(&mut holder)
            .await
            .unwrap();
        assert_eq!(writing.await.unwrap(), answer, "{name}");
    }
}
