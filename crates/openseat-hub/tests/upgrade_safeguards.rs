//! The upgrade to stage 4 of a Hub whose `require` leaves out protections
//! (C48, and C50's exception to it): what the probe finds after the
//! upgrade, not `require`, decides whether integrations survive.

// The helpers are shared with `safeguards.rs`; not all are used here.
#![allow(dead_code, unused_imports)]

#[path = "common/standin.rs"]
mod standin;
#[path = "common/types_dir.rs"]
mod types_dir;

include!("common/safeguards_hub.rs");

/// Undoes the migrations from the fortieth (galaxies) down to
/// the thirty-second (the mark of a told end), and the
/// thirty-first (webhooks W1): the hooks and the notification go; then
/// [`UNDO_30`].
const UNDO_31: [&str; 31] = [
    openseat_store::testing_galaxies::UNDO_ON_SQLITE,
    "DROP TABLE roles",
    "DROP TABLE access_revision",
    "ALTER TABLE groups DROP COLUMN server_role",
    "DELETE FROM schema_migrations WHERE number = 39",
    "DROP TABLE hub_lock",
    "DELETE FROM schema_migrations WHERE number = 38",
    "DROP INDEX remote_instances_member",
    "DROP TABLE remote_room",
    "DROP TABLE remote_capacity",
    "DELETE FROM schema_migrations WHERE number = 37",
    "DROP TABLE remote_sweeps",
    "DELETE FROM schema_migrations WHERE number = 36",
    "DROP TABLE member_pods",
    "DROP INDEX remote_instances_ended",
    "DROP INDEX remote_instances_holder",
    "DROP TABLE remote_instances",
    "DELETE FROM schema_migrations WHERE number = 35",
    "ALTER TABLE schema_migrations DROP COLUMN release_serial",
    "DELETE FROM schema_migrations WHERE number = 34",
    "ALTER TABLE nodes DROP COLUMN drained_at",
    "DELETE FROM schema_migrations WHERE number = 33",
    "ALTER TABLE deployments DROP COLUMN notify_written",
    "DELETE FROM schema_migrations WHERE number = 32",
    "DROP TABLE notify_outbox",
    "DROP TABLE space_notify",
    "ALTER TABLE sources DROP COLUMN early_polled_at",
    "ALTER TABLE sources DROP COLUMN poll_requested_at",
    "ALTER TABLE runs DROP COLUMN hook_id",
    "DROP TABLE space_hooks",
    "DELETE FROM schema_migrations WHERE number = 31",
];

/// Undoes the thirtieth migration (the confirmation of C98); then
/// [`UNDO_29`].
const UNDO_30: [&str; 3] = [
    "ALTER TABLE installation DROP COLUMN confirmed_by",
    "ALTER TABLE installation DROP COLUMN confirmed_at",
    "DELETE FROM schema_migrations WHERE number = 30",
];

/// Undoes the twenty-ninth migration (DB-31): the note of a change goes;
/// then [`UNDO_28`].
const UNDO_29: [&str; 2] = [
    "ALTER TABLE changes DROP COLUMN note",
    "DELETE FROM schema_migrations WHERE number = 29",
];

/// Undoes the twenty-eighth migration (D3a4): the proofs of reviews go,
/// the index before its table; then [`UNDO_27`].
const UNDO_28: [&str; 3] = [
    "DROP INDEX review_proofs_session_id",
    "DROP TABLE review_proofs",
    "DELETE FROM schema_migrations WHERE number = 28",
];

/// Undoes the twenty-seventh migration (D3a3): the table of reviews goes;
/// then [`UNDO_26`].
const UNDO_27: [&str; 2] = [
    "DROP TABLE reviews",
    "DELETE FROM schema_migrations WHERE number = 27",
];

/// Undoes the twenty-sixth migration (D3a2): the dashboard's tables go;
/// then [`UNDO_25`].
const UNDO_26: [&str; 3] = [
    "DROP TABLE dashboard_tokens",
    "DROP TABLE dashboard_codes",
    "DELETE FROM schema_migrations WHERE number = 26",
];

/// Undoes the twenty-fifth migration (the per-claim count of bound
/// instances); then [`UNDO_24`].
const UNDO_25: [&str; 1] = ["DELETE FROM schema_migrations WHERE number = 25"];

/// Undoes the twenty-fourth migration (stage 5, 5.2b2): the claims, the old
/// trees and the cache claims go; then [`UNDO_23`].
const UNDO_24: [&str; 5] = [
    "DROP TABLE cache_claims",
    "DROP TABLE old_trees",
    "DROP TABLE environment_builds",
    "DROP TABLE environment_claims",
    "DELETE FROM schema_migrations WHERE number = 24",
];

/// Undoes the twenty-third migration (stage 5, 5.2c1): the tables of
/// placement go; then [`UNDO_22`].
const UNDO_23: [&str; 3] = [
    "DROP TABLE bound_instances",
    "DROP TABLE placement_entries",
    "DELETE FROM schema_migrations WHERE number = 23",
];

/// Undoes the twenty-second migration (stage 5, 5.2d1): the flag of a
/// run's deadline goes; then [`UNDO_21`].
const UNDO_22: [&str; 2] = [
    "ALTER TABLE runs DROP COLUMN has_deadline",
    "DELETE FROM schema_migrations WHERE number = 22",
];

/// Undoes the twenty-first migration (stage 5, 5.2a1): the members'
/// tables go, and their indexes with them; then [`UNDO_20`].
const UNDO_21: [&str; 4] = [
    "DROP TABLE space_placement",
    "DROP TABLE node_beats",
    "DROP TABLE nodes",
    "DELETE FROM schema_migrations WHERE number = 21",
];

/// Undoes the twentieth migration (stage 5, 5.1-C2): the installation's
/// id goes; then [`UNDO_19`].
const UNDO_20: [&str; 2] = [
    "DROP TABLE installation",
    "DELETE FROM schema_migrations WHERE number = 20",
];

/// Undoes the nineteenth migration (C126, C131), the index before its table;
/// then [`UNDO_18`].
const UNDO_19: [&str; 5] = [
    "DROP INDEX remains_tried_at",
    "DROP TABLE remains",
    "ALTER TABLE rebuild_spaces DROP COLUMN from_backend",
    "ALTER TABLE rebuild_spaces DROP COLUMN held_since",
    "DELETE FROM schema_migrations WHERE number = 19",
];

/// Undoes the eighteenth migration (stage 4.3), the index before its
/// column; then [`UNDO_17`].
const UNDO_18: [&str; 7] = [
    "DROP TABLE images",
    "DROP INDEX environments_image_id",
    "ALTER TABLE environments DROP COLUMN image_id",
    "DROP INDEX versions_image_id",
    "ALTER TABLE versions DROP COLUMN image_id",
    "DROP TABLE container_uids",
    "DELETE FROM schema_migrations WHERE number = 18",
];

/// Undoes the seventeenth migration (stage 4): the database is as a Hub
/// of stage 3 left it.
const UNDO_17: [&str; 12] = [
    "DROP INDEX rebuild_spaces_space_id",
    "DROP TABLE rebuild_spaces",
    "DROP INDEX rebuilds_running",
    "DROP TABLE rebuilds",
    "DROP TABLE protection_checks",
    "ALTER TABLE space_hub DROP COLUMN approved_backend",
    "ALTER TABLE environments DROP COLUMN backend",
    "ALTER TABLE versions DROP COLUMN backend",
    "DROP INDEX spaces_backend",
    "ALTER TABLE spaces DROP COLUMN backend",
    "DROP TABLE backends",
    "DELETE FROM schema_migrations WHERE number = 17",
];

async fn at_migration_16(database: &Path) {
    use sqlx::{ConnectOptions, Connection};
    let mut connection = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(database)
        .connect()
        .await
        .unwrap();
    for sql in UNDO_31
        .into_iter()
        .chain(UNDO_30)
        .chain(UNDO_29)
        .chain(UNDO_28)
        .chain(UNDO_27)
        .chain(UNDO_26)
        .chain(UNDO_25)
        .chain(UNDO_24)
        .chain(UNDO_23)
        .chain(UNDO_22)
        .chain(UNDO_21)
        .chain(UNDO_20)
        .chain(UNDO_19)
        .chain(UNDO_18)
        .chain(UNDO_17)
    {
        sqlx::query(sql)
            .execute(&mut connection)
            .await
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    let highest: i64 = sqlx::query_scalar("SELECT MAX(number) FROM schema_migrations")
        .fetch_one(&mut connection)
        .await
        .unwrap();
    assert_eq!(highest, 16);
    connection.close().await.unwrap();
    // The data directory keeps the installation id the Hub wrote: the
    // database, taken back to before the twentieth migration, takes it
    // again at the upgrade (C56(6)), as a restored backup of the previous
    // release does.
}

/// What the host's probe finds: `fs_isolation` partial (a path the
/// sandbox could not hide), and `distinct_identity` tested or, with
/// `identity_partial`, partial too.
fn probed(fake: &FakeBackend, identity_partial: bool) {
    fake.set_protection(
        Protection::FsIsolation,
        Established::Partial {
            limit: "one path of the host stays readable".to_owned(),
        },
        Established::Partial {
            limit: "one path of the host stays readable".to_owned(),
        },
    );
    let identity = if identity_partial {
        Established::Partial {
            limit: "builds run as one shared user".to_owned(),
        }
    } else {
        Established::Tested
    };
    fake.set_protection(Protection::DistinctIdentity, identity.clone(), identity);
}

/// The `require` of the installation: `fs_isolation` and
/// `resource_limits` left out.
const REQUIRE: &str = "require = [\"distinct_identity\", \"peer_isolation\", \
                       \"network_policy\", \"survives_hub_restart\"]\n";

/// [4.1-D] The upgrade of a database at migration 16 with an approved
/// owner integration, under a configuration whose `require` leaves out
/// `fs_isolation` and `resource_limits`, with a probe that finds
/// `fs_isolation` `Partial` and `distinct_identity` tested: the owner's
/// token is still released and integrations can be created (C48). With
/// `distinct_identity` `Partial` instead, they are refused, as
/// `docs/upgrade.md` says.
///
/// The backend is a fake of the `test` kind declaring what the
/// `systemd` kind declares before and after its probe: every protection
/// pending at the start, then what the probe found. No host is needed.
#[test]
fn an_upgrade_keeps_integrations_unless_the_probe_finds_identity_shared() {
    let dir = temp();
    let si = standin::StandIn::start(dir.path());
    // Before the upgrade: an owner's integration, connected, attached to
    // a job and approved.
    let fake = FakeBackend::new();
    for protection in Protection::ALL {
        fake.set_protection(
            protection,
            Established::pending("not probed yet"),
            Established::pending("not probed yet"),
        );
    }
    let on = On::Fake(fake.clone(), REQUIRE);
    let space = phase(async {
        let f = start(dir.path(), &on, false, &si.hub_config())
            .await
            .unwrap();
        let made = f
            .api(
                "POST",
                "/api/v1/integrations",
                Some(o2_body(&si, "o2", "user")),
            )
            .await;
        assert!(made.status.is_success(), "{}", made.body);
        let o2 = integration(&f, "o2").await;
        connect(&f, &si, &o2).await;
        let space = f.space("nightly").await;
        f.socket(&space, Some(&o2), AttachedAs::Owner).await;
        f.stop().await;
        space
    });
    phase(at_migration_16(&dir.path().join("data/hub.db")));
    // The upgrade: the Hub starts, as a `systemd` Hub does, before its
    // probe has run.
    phase(async {
        let f = start(dir.path(), &on, false, &si.hub_config())
            .await
            .unwrap();
        let space = f.app.store.space(space.id).await.unwrap().unwrap();
        let socket = f.bind_unit(&space).await;
        // The probe finds `fs_isolation` partial: C48 holds.
        probed(&fake, false);
        assert!(!f.app.safeguards_apply());
        let (status, answer) = on_socket(&socket, "/v1/integrations/o2/token", "").await;
        assert_eq!(status, 200, "{answer}");
        let made = f
            .api(
                "POST",
                "/api/v1/integrations",
                Some(o2_body(&si, "o3", "user")),
            )
            .await;
        assert!(made.status.is_success(), "{}", made.body);
        // The probe finds `distinct_identity` partial: C50's exception.
        probed(&fake, true);
        assert!(f.app.safeguards_apply());
        let (status, answer) = on_socket(&socket, "/v1/integrations/o2/token", "").await;
        assert_eq!(
            (status, code_of(&answer)),
            (409, REFUSED.to_owned()),
            "{answer}"
        );
        f.api(
            "POST",
            "/api/v1/integrations",
            Some(o2_body(&si, "o4", "user")),
        )
        .await
        .refused("default", "creating an integration");
        f.stop().await;
    });
}
