//! Moving an installation from one database to another (stage 5, piece
//! 5.1-D1; C30, C48, C50).
//!
//! [`TABLES`] is the compiled-in list of what is copied: every table but
//! [`NOT_COPIED`], each with its columns by name, in the order of the
//! table, their kinds, and the columns the rows are ordered by (the
//! primary key, or for a table without one its unique key). A copy reads
//! and writes by these names, never by position, and only after the
//! catalogue of each side was found to hold exactly these tables and
//! columns ([`differences`]). A test compares the list with the schema
//! the migrations make, so that a migration that adds a table or a
//! column fails it until the list knows it.
//!
//! [`copy`] streams every table from a [`Source`] into a [`Target`], and
//! then compares, per table, the count of rows and a SHA-256 over their
//! values ([`Digester`]), read back from both sides. A source value that
//! the target cannot store is refused by [`refusal`], naming the table,
//! the column and the row.

use crate::conformance::schema::{EXPRESSION, Kind, Schema};
use crate::model::Millis;
use crate::repo::StoreError;
use sha2::{Digest as _, Sha256};
use std::collections::BTreeSet;
use std::fmt;
use std::future::Future;
use tokio::sync::mpsc;

/// What a column holds, as the copy reads and writes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColumnKind {
    /// A 64-bit integer: times, counts, revisions.
    Integer,
    /// 0 or 1 on SQLite, a boolean on Postgres.
    Flag,
    Real,
    /// UTF-8 text.
    Text,
    /// Bytes: sealed values, hashes.
    Bytes,
}

impl ColumnKind {
    /// The kind a schema's description gives such a column.
    fn described(self) -> Kind {
        match self {
            ColumnKind::Integer => Kind::Integer,
            ColumnKind::Flag => Kind::Flag,
            ColumnKind::Real => Kind::Real,
            ColumnKind::Text => Kind::Text,
            ColumnKind::Bytes => Kind::Bytes,
        }
    }

    /// The type of an array of such values on Postgres.
    pub fn pg_array(self) -> &'static str {
        match self {
            ColumnKind::Integer => "bigint[]",
            ColumnKind::Flag => "boolean[]",
            ColumnKind::Real => "double precision[]",
            ColumnKind::Text => "text[]",
            ColumnKind::Bytes => "bytea[]",
        }
    }
}

/// One column of a copied table.
#[derive(Clone, Copy, Debug)]
pub struct ColumnSpec {
    pub name: &'static str,
    pub kind: ColumnKind,
    /// Whether an index, a uniqueness rule or the primary key covers it:
    /// a text there longer than [`MAX_INDEXED_BYTES`] is refused (C39).
    pub indexed: bool,
}

/// One copied table.
#[derive(Clone, Copy, Debug)]
pub struct TableSpec {
    pub name: &'static str,
    /// The columns the rows are ordered by: the primary key, or the
    /// unique key of a table that has none.
    pub key: &'static [&'static str],
    /// Every column, in the order of the table.
    pub columns: &'static [ColumnSpec],
}

impl TableSpec {
    /// The column names, in the order of the table.
    pub fn column_names(&self) -> Vec<&'static str> {
        self.columns.iter().map(|c| c.name).collect()
    }
}

/// The tables that are not copied: the target's migrations make its own
/// record of them, and a lease belongs to the database it was taken in
/// (C50). So do the members of a cluster, their heartbeats and where the
/// instances of a space are placed, the builds and the caches they claim: the Hubs that start on the target
/// join it anew. So do the pods of a remote kind and where each member
/// runs (stage 6, 6.1-B): a row names a member of the source. Without their
/// rows, the pods that still run are pods with no row for the Hub that
/// starts on the target: it does not find them again, and none is deleted
/// until the operator decides (C35: the sweep of such pods is off after a
/// move). For the same reason what a backend records of that sweep stays
/// behind (6.1-D1): the mark of a clean stop and the operator's word are
/// about the source's rows. And what a remote backend counts against its
/// limits (6.3-A, C37): its record and each row's memory go with the rows
/// they count. The record that the Hubs take `hub.lock` (6.4-D, C94) is
/// made by the target's own migration.
pub const NOT_COPIED: [&str; 15] = [
    "bound_instances",
    "cache_claims",
    "environment_builds",
    "hub_lock",
    "leases",
    "member_pods",
    "node_beats",
    "nodes",
    "placement_entries",
    "remote_capacity",
    "remote_instances",
    "remote_room",
    "remote_sweeps",
    "schema_migrations",
    "space_placement",
];

/// The longest text a copy takes in an indexed column (C39).
pub const MAX_INDEXED_BYTES: usize = openseat_types::text::MAX_INDEXED_BYTES;

use ColumnKind::{Bytes, Flag, Integer, Text};

const fn col(name: &'static str, kind: ColumnKind, indexed: bool) -> ColumnSpec {
    ColumnSpec {
        name,
        kind,
        indexed,
    }
}

/// Every copied table, by name in ascending order.
pub const TABLES: &[TableSpec] = &[
    TableSpec {
        name: "access_revision",
        key: &["id"],
        columns: &[col("id", Integer, true), col("value", Integer, false)],
    },
    TableSpec {
        name: "access_rules",
        key: &["id"],
        columns: &[
            col("id", Text, true),
            col("created_at", Integer, false),
            col("space_id", Text, true),
            col("principal_kind", Text, true),
            col("principal_id", Text, true),
            col("role", Text, false),
            col("galaxy_bound", Flag, false),
        ],
    },
    TableSpec {
        name: "addresses",
        key: &["id"],
        columns: &[
            col("id", Text, true),
            col("created_at", Integer, false),
            col("updated_at", Integer, false),
            col("revision", Integer, false),
            col("space_id", Text, true),
            col("kind", Text, true),
            col("value", Text, true),
            col("is_primary", Flag, false),
        ],
    },
    TableSpec {
        name: "auth_codes",
        key: &["id"],
        columns: &[
            col("id", Text, true),
            col("created_at", Integer, false),
            col("updated_at", Integer, false),
            col("revision", Integer, false),
            col("code_hash", Text, true),
            col("state_hash", Text, false),
            col("session_id", Text, true),
            col("space_id", Text, true),
            col("expires_at", Integer, false),
            col("used_at", Integer, false),
            col("address_id", Text, true),
        ],
    },
    TableSpec {
        name: "backends",
        key: &["name"],
        columns: &[
            col("name", Text, true),
            col("kind", Text, false),
            col("state", Text, false),
            col("created_at", Integer, false),
            col("updated_at", Integer, false),
            col("revision", Integer, false),
            col("changed_by", Text, false),
        ],
    },
    TableSpec {
        name: "bundles",
        key: &["id"],
        columns: &[
            col("id", Text, true),
            col("created_at", Integer, false),
            col("space_id", Text, true),
            col("content_hash", Text, true),
            col("size", Integer, false),
            col("file_count", Integer, false),
        ],
    },
    TableSpec {
        name: "cargo_cache_generations",
        key: &["space_id"],
        columns: &[
            col("space_id", Text, true),
            col("generation", Integer, false),
        ],
    },
    TableSpec {
        name: "changes",
        key: &["id"],
        columns: &[
            col("id", Text, true),
            col("created_at", Integer, false),
            col("updated_at", Integer, false),
            col("revision", Integer, false),
            col("space_id", Text, true),
            col("user_id", Text, true),
            col("kind", Text, false),
            col("state", Text, false),
            col("error_code", Text, false),
            col("finished_at", Integer, false),
            col("note", Text, false),
        ],
    },
    TableSpec {
        name: "connections",
        key: &["id"],
        columns: &[
            col("id", Text, true),
            col("created_at", Integer, false),
            col("updated_at", Integer, false),
            col("revision", Integer, false),
            col("user_id", Text, true),
            col("integration_id", Text, true),
            col("account_id", Text, false),
            col("account_name", Text, false),
            col("key_id", Text, false),
            col("access_ciphertext", Bytes, false),
            col("refresh_ciphertext", Bytes, false),
            col("access_expires_at", Integer, false),
            col("granted_scopes", Text, false),
            col("state", Text, false),
            col("generation", Integer, false),
            col("connected_at", Integer, false),
        ],
    },
    TableSpec {
        name: "container_uids",
        key: &["uid"],
        columns: &[
            col("uid", Integer, true),
            col("space_id", Text, true),
            col("state", Text, false),
        ],
    },
    TableSpec {
        name: "content_sessions",
        key: &["id"],
        columns: &[
            col("id", Text, true),
            col("created_at", Integer, false),
            col("updated_at", Integer, false),
            col("revision", Integer, false),
            col("session_id", Text, true),
            col("space_id", Text, true),
            col("address_id", Text, true),
            col("value_hash", Text, true),
            col("expires_at", Integer, false),
        ],
    },
    TableSpec {
        name: "dashboard_codes",
        key: &["id"],
        columns: &[
            col("id", Text, true),
            col("created_at", Integer, false),
            col("updated_at", Integer, false),
            col("revision", Integer, false),
            col("code_hash", Text, true),
            col("challenge_hash", Text, false),
            col("session_id", Text, true),
            col("expires_at", Integer, false),
            col("used_at", Integer, false),
        ],
    },
    TableSpec {
        name: "dashboard_tokens",
        key: &["token_id"],
        columns: &[
            col("token_id", Text, true),
            col("session_id", Text, true),
            col("created_at", Integer, false),
            col("replaced_at", Integer, false),
        ],
    },
    TableSpec {
        name: "deployments",
        key: &["id"],
        columns: &[
            col("id", Text, true),
            col("created_at", Integer, false),
            col("updated_at", Integer, false),
            col("revision", Integer, false),
            col("space_id", Text, true),
            col("bundle_id", Text, true),
            col("user_id", Text, true),
            col("state", Text, false),
            col("error_code", Text, false),
            col("fault", Text, false),
            col("version_id", Text, true),
            col("finished_at", Integer, false),
            col("node_id", Text, false),
            col("run_id", Text, true),
            col("source_repository", Text, false),
            col("source_ref", Text, false),
            col("source_commit", Text, false),
            col("trigger", Text, false),
            col("foreign_bundle_id", Text, false),
            col("keep_settings", Flag, false),
            col("notify_written", Integer, false),
        ],
    },
    TableSpec {
        name: "device_codes",
        key: &["id"],
        columns: &[
            col("id", Text, true),
            col("created_at", Integer, true),
            col("updated_at", Integer, false),
            col("revision", Integer, false),
            col("device_code_hash", Text, true),
            col("user_code_hash", Text, true),
            col("label", Text, false),
            col("client_addr", Text, false),
            col("client_net", Text, true),
            col("scopes", Text, false),
            col("user_id", Text, true),
            col("state", Text, false),
            col("last_polled_at", Integer, false),
            col("expires_at", Integer, true),
            col("client_prefix", Text, true),
            col("decided_at", Integer, false),
            col("fresh", Flag, false),
            col("signed_in_at", Integer, false),
        ],
    },
    TableSpec {
        name: "environment_claims",
        key: &["environment_id"],
        columns: &[
            col("environment_id", Text, true),
            col("last_number", Integer, false),
            col("tree", Text, false),
            col("proved_tree", Text, false),
        ],
    },
    TableSpec {
        name: "environments",
        key: &["id"],
        columns: &[
            col("id", Text, true),
            col("created_at", Integer, false),
            col("updated_at", Integer, false),
            col("revision", Integer, false),
            col("key", Text, true),
            col("kind", Text, false),
            col("private_space_id", Text, true),
            col("state", Text, false),
            col("size", Integer, false),
            col("last_used_at", Integer, false),
            col("backend", Text, false),
            col("image_id", Text, true),
        ],
    },
    TableSpec {
        name: "events",
        key: &["id"],
        columns: &[
            col("id", Text, true),
            col("created_at", Integer, true),
            col("space_id", Text, true),
            col("actor_id", Text, false),
            col("kind", Text, false),
            col("reason", Text, false),
            col("detail", Text, false),
            col("source_addr", Text, false),
        ],
    },
    TableSpec {
        name: "external_ids",
        key: &["only"],
        columns: &[col("only", Integer, true), col("last", Integer, false)],
    },
    TableSpec {
        name: "foreign_bundles",
        key: &["id"],
        columns: &[
            col("id", Text, true),
            col("created_at", Integer, false),
            col("space_id", Text, true),
            col("format", Text, false),
            col("size", Integer, false),
            col("uploaded_by", Text, true),
            col("expires_at", Integer, true),
        ],
    },
    TableSpec {
        name: "galaxies",
        key: &["id"],
        columns: &[
            col("id", Text, true),
            col("created_at", Integer, false),
            col("updated_at", Integer, false),
            col("revision", Integer, false),
            col("name", Text, true),
            col("title", Text, false),
            col("description", Text, false),
            col("settings", Text, false),
            col("bounds", Text, false),
            col("control_revision", Integer, false),
        ],
    },
    TableSpec {
        name: "galaxy_members",
        key: &["id"],
        columns: &[
            col("id", Text, true),
            col("created_at", Integer, false),
            col("updated_at", Integer, false),
            col("revision", Integer, false),
            col("galaxy_id", Text, true),
            col("principal_kind", Text, true),
            col("principal_id", Text, true),
            col("role", Text, false),
            col("direct_owner", Flag, false),
        ],
    },
    TableSpec {
        name: "galaxy_volumes",
        key: &["id"],
        columns: &[
            col("id", Text, true),
            col("created_at", Integer, false),
            col("updated_at", Integer, false),
            col("revision", Integer, false),
            col("galaxy_id", Text, true),
            col("name", Text, true),
            col("kind", Text, false),
            col("backend", Text, false),
            col("quota_bytes", Integer, false),
            col("method", Text, false),
            col("shared_writers", Flag, false),
            col("state", Text, true),
            col("group_id", Integer, false),
            col("project_id", Integer, false),
            col("used_bytes", Integer, false),
            col("unshared_files", Integer, false),
            col("measured_at", Integer, false),
            col("delete_after", Integer, false),
        ],
    },
    TableSpec {
        name: "grants",
        key: &["id"],
        columns: &[
            col("id", Text, true),
            col("created_at", Integer, false),
            col("updated_at", Integer, false),
            col("revision", Integer, false),
            col("user_id", Text, true),
            col("space_id", Text, true),
            col("integration_id", Text, true),
            col("account_id", Text, false),
            col("granted_scopes", Text, false),
            col("owner_id", Text, false),
            col("granted_at", Integer, false),
            col("last_used_at", Integer, false),
            col("owner_kind", Text, false),
            col("control_revision", Integer, false),
        ],
    },
    TableSpec {
        name: "group_members",
        key: &["id"],
        columns: &[
            col("id", Text, true),
            col("created_at", Integer, false),
            col("group_id", Text, true),
            col("user_id", Text, true),
        ],
    },
    TableSpec {
        name: "groups",
        key: &["id"],
        columns: &[
            col("id", Text, true),
            col("created_at", Integer, false),
            col("updated_at", Integer, false),
            col("revision", Integer, false),
            col("name", Text, true),
            col("source", Text, true),
            col("server_role", Text, false),
        ],
    },
    TableSpec {
        name: "identities",
        key: &["id"],
        columns: &[
            col("id", Text, true),
            col("created_at", Integer, false),
            col("user_id", Text, true),
            col("provider", Text, true),
            col("subject", Text, true),
        ],
    },
    TableSpec {
        name: "images",
        key: &["backend", "image_id"],
        columns: &[
            col("backend", Text, true),
            col("image_id", Text, true),
            col("name", Text, false),
            col("first_seen_at", Integer, false),
            col("checked_at", Integer, false),
            col("os", Text, false),
            col("os_version", Text, false),
            col("arch", Text, false),
            col("interpreters", Text, false),
            col("tools", Text, false),
            col("r_platform", Text, false),
            col("state", Text, false),
            col("reason", Text, false),
        ],
    },
    TableSpec {
        name: "installation",
        key: &["id"],
        columns: &[
            col("id", Text, true),
            col("created_at", Integer, false),
            col("confirmed_at", Integer, false),
            col("confirmed_by", Text, false),
        ],
    },
    TableSpec {
        name: "integrations",
        key: &["id"],
        columns: &[
            col("id", Text, true),
            col("created_at", Integer, false),
            col("updated_at", Integer, false),
            col("revision", Integer, false),
            col("name", Text, true),
            col("display_name", Text, false),
            col("template", Text, false),
            col("kind", Text, false),
            col("base_url", Text, false),
            col("endpoints", Text, false),
            col("client_id", Text, false),
            col("client_secret_key_id", Text, false),
            col("client_secret_ciphertext", Bytes, false),
            col("scopes", Text, false),
        ],
    },
    TableSpec {
        name: "login_attempts",
        key: &["id"],
        columns: &[
            col("id", Text, true),
            col("created_at", Integer, false),
            col("updated_at", Integer, false),
            col("revision", Integer, false),
            col("user_name", Text, true),
            col("client_addr", Text, true),
            col("failures", Integer, false),
            col("next_allowed_at", Integer, false),
        ],
    },
    TableSpec {
        name: "mail_counts",
        key: &["space_id", "hour"],
        columns: &[
            col("space_id", Text, true),
            col("hour", Integer, true),
            col("sent", Integer, false),
            col("dropped", Integer, false),
            col("exempt", Integer, false),
            col("follow", Integer, false),
        ],
    },
    TableSpec {
        name: "mail_outbox",
        key: &["id"],
        columns: &[
            col("id", Text, true),
            col("created_at", Integer, false),
            col("space_id", Text, true),
            col("run_id", Text, true),
            col("deployment_id", Text, false),
            col("entry", Text, false),
            col("kind", Text, false),
            col("attempts", Integer, false),
            col("next_attempt_at", Integer, true),
            col("version_number", Integer, false),
            col("result", Text, false),
            col("reason", Text, false),
            col("started_at", Integer, false),
            col("finished_at", Integer, false),
            col("done", Text, false),
            col("given_up", Integer, false),
            col("commit_id", Text, false),
            col("variant", Text, false),
        ],
    },
    TableSpec {
        name: "notify_outbox",
        key: &["id"],
        columns: &[
            col("id", Text, true),
            col("created_at", Integer, true),
            col("space_id", Text, true),
            col("event", Text, false),
            col("payload", Text, false),
            col("attempts", Integer, false),
        ],
    },
    TableSpec {
        name: "old_trees",
        key: &["name"],
        columns: &[
            col("name", Text, true),
            col("environment_id", Text, false),
            col("became_old_at", Integer, false),
        ],
    },
    TableSpec {
        name: "outputs",
        key: &["id"],
        columns: &[
            col("id", Text, true),
            col("created_at", Integer, false),
            col("space_id", Text, true),
            col("run_id", Text, true),
            col("version_id", Text, false),
            col("version_number", Integer, false),
            col("size", Integer, false),
            col("file_count", Integer, false),
            col("index_file", Text, false),
            col("superseded_at", Integer, false),
            col("variant", Text, false),
        ],
    },
    TableSpec {
        name: "protection_checks",
        key: &["backend"],
        columns: &[
            col("backend", Text, true),
            col("kind", Text, false),
            col("checked_at", Integer, false),
            col("hub_version", Text, false),
            col("kind_version", Text, false),
            col("result", Text, false),
        ],
    },
    TableSpec {
        name: "providers",
        key: &["id"],
        columns: &[
            col("id", Text, true),
            col("created_at", Integer, false),
            col("provider_id", Text, true),
            col("issuer", Text, false),
        ],
    },
    TableSpec {
        name: "rebuild_spaces",
        key: &["rebuild_id", "space_id"],
        columns: &[
            col("rebuild_id", Text, true),
            col("space_id", Text, true),
            col("space_name", Text, false),
            col("position", Integer, true),
            col("state", Text, false),
            col("phase", Text, false),
            col("deployment_id", Text, false),
            col("reason", Text, false),
            col("held_since", Integer, false),
            col("from_backend", Text, false),
        ],
    },
    TableSpec {
        name: "rebuilds",
        key: &["id"],
        columns: &[
            col("id", Text, true),
            col("created_at", Integer, false),
            col("updated_at", Integer, false),
            col("revision", Integer, false),
            col("requested_by", Text, false),
            col("state", Text, true),
            col("to_backend", Text, false),
            col("allow_weaker", Flag, false),
            col("include_owner_integrations", Flag, false),
        ],
    },
    TableSpec {
        name: "remains",
        key: &["space_id", "backend", "kind", "item"],
        columns: &[
            col("space_id", Text, true),
            col("space_name", Text, false),
            col("backend", Text, true),
            col("kind", Text, true),
            col("item", Text, true),
            col("since", Integer, false),
            col("tries", Integer, false),
            col("tried_at", Integer, true),
            col("last_error", Text, false),
            col("logs", Text, false),
        ],
    },
    TableSpec {
        name: "retired_connect_keys",
        key: &["hash"],
        columns: &[col("hash", Text, true)],
    },
    TableSpec {
        name: "review_proofs",
        key: &["review_id"],
        columns: &[
            col("review_id", Text, true),
            col("session_id", Text, true),
            col("user_id", Text, false),
            col("proved_at", Integer, false),
        ],
    },
    TableSpec {
        name: "reviews",
        key: &["id"],
        columns: &[
            col("id", Text, true),
            col("created_at", Integer, false),
            col("updated_at", Integer, false),
            col("revision", Integer, false),
            col("session_id", Text, true),
            col("user_id", Text, false),
            col("space_id", Text, false),
            col("space_name", Text, false),
            col("space_revision", Integer, false),
            col("return_to", Text, false),
            col("changes", Text, false),
            col("from_addr", Text, false),
            col("expires_at", Integer, false),
            col("used_at", Integer, false),
            col("outcome", Text, false),
        ],
    },
    TableSpec {
        name: "roles",
        key: &["kind", "key"],
        columns: &[
            col("kind", Text, true),
            col("key", Text, true),
            col("name", Text, true),
            col("description", Text, false),
            col("permissions", Text, false),
            col("reach", Text, false),
            col("every_space", Text, false),
            col("locked", Flag, false),
            col("seeded", Flag, false),
            col("revision", Integer, false),
            col("created_at", Integer, false),
            col("updated_at", Integer, false),
            col("space_role", Text, false),
        ],
    },
    TableSpec {
        name: "runs",
        key: &["id"],
        columns: &[
            col("id", Text, true),
            col("created_at", Integer, false),
            col("updated_at", Integer, false),
            col("revision", Integer, false),
            col("space_id", Text, true),
            col("version_id", Text, false),
            col("version_number", Integer, false),
            col("trigger", Text, false),
            col("retry_of", Text, true),
            col("attempt", Integer, false),
            col("requested_by", Text, true),
            col("state", Text, true),
            col("not_before", Integer, false),
            col("exit_code", Integer, false),
            col("reason", Text, false),
            col("message", Text, false),
            col("started_at", Integer, false),
            col("finished_at", Integer, false),
            col("instance_id", Text, false),
            col("node_id", Text, false),
            col("time_limit", Integer, false),
            col("scheduled_for", Integer, false),
            col("params", Text, false),
            col("params_given", Flag, false),
            col("variant", Text, true),
            col("has_deadline", Flag, false),
            col("hook_id", Text, false),
        ],
    },
    TableSpec {
        name: "saml_assertions",
        key: &["provider_id", "assertion_id"],
        columns: &[
            col("provider_id", Text, true),
            col("assertion_id", Text, true),
            col("expires_at", Integer, false),
        ],
    },
    TableSpec {
        name: "saml_requests",
        key: &["key"],
        columns: &[
            col("key", Text, true),
            col("provider_id", Text, false),
            col("nonce_hash", Text, false),
            col("request_id", Text, false),
            col("tracker", Bytes, false),
            col("return_to", Text, false),
            col("fresh", Flag, false),
            col("reauth_device", Text, false),
            col("reauth_user", Text, false),
            col("client_net", Text, true),
            col("client_prefix", Text, true),
            col("refusals", Integer, false),
            col("created_at", Integer, true),
            col("expires_at", Integer, true),
        ],
    },
    TableSpec {
        name: "schedules",
        key: &["space_id", "variant"],
        columns: &[
            col("space_id", Text, true),
            col("variant", Text, true),
            col("created_at", Integer, false),
            col("updated_at", Integer, false),
            col("revision", Integer, false),
            col("key", Text, false),
            col("mark", Integer, true),
            col("paused", Flag, false),
            col("last_fired_at", Integer, false),
            col("last_run_id", Text, false),
            col("next_at", Integer, true),
        ],
    },
    TableSpec {
        name: "secrets",
        key: &["id"],
        columns: &[
            col("id", Text, true),
            col("created_at", Integer, false),
            col("updated_at", Integer, false),
            col("revision", Integer, false),
            col("space_id", Text, true),
            col("name", Text, true),
            col("key_id", Text, false),
            col("ciphertext", Bytes, false),
        ],
    },
    TableSpec {
        name: "sessions",
        key: &["id"],
        columns: &[
            col("id", Text, true),
            col("created_at", Integer, false),
            col("updated_at", Integer, false),
            col("revision", Integer, false),
            col("user_id", Text, true),
            col("value_hash", Text, true),
            col("expires_at", Integer, false),
            col("last_seen_at", Integer, false),
            col("signed_in_at", Integer, false),
            col("not_after", Integer, false),
        ],
    },
    TableSpec {
        name: "sources",
        key: &["space_id"],
        columns: &[
            col("space_id", Text, true),
            col("created_at", Integer, false),
            col("updated_at", Integer, false),
            col("revision", Integer, false),
            col("integration_id", Text, true),
            col("repository", Text, false),
            col("ref", Text, false),
            col("path", Text, false),
            col("set_by", Text, true),
            col("set_at", Integer, false),
            col("follow", Flag, true),
            col("tried_commit", Text, false),
            col("tries", Integer, false),
            col("tried_given_up", Flag, false),
            col("stopped_reason", Text, false),
            col("poll_requested_at", Integer, false),
            col("early_polled_at", Integer, false),
        ],
    },
    TableSpec {
        name: "space_generated_values",
        key: &["space_id", "name"],
        columns: &[
            col("space_id", Text, true),
            col("name", Text, true),
            col("created_at", Integer, false),
            col("key_id", Text, false),
            col("ciphertext", Bytes, false),
        ],
    },
    TableSpec {
        name: "space_hooks",
        key: &["id"],
        columns: &[
            col("id", Text, true),
            col("space_id", Text, true),
            col("kind", Text, false),
            col("label", Text, false),
            col("created_at", Integer, false),
            col("created_by", Text, false),
            col("expires_at", Integer, false),
            col("secret_hash", Text, true),
            col("secret_key_id", Text, false),
            col("secret_ciphertext", Bytes, false),
            col("params", Text, false),
            col("variant", Text, false),
            col("window_hour", Integer, false),
            col("window_count", Integer, false),
            col("last_called_at", Integer, false),
            col("last_outcome", Text, false),
            col("expiring_told", Integer, false),
        ],
    },
    TableSpec {
        name: "space_hub",
        key: &["space_id"],
        columns: &[
            col("space_id", Text, true),
            col("updated_at", Integer, false),
            col("revision", Integer, false),
            col("self_access", Flag, false),
            col("approved_version_id", Text, false),
            col("approved_settings", Text, false),
            col("approved_secrets_revision", Integer, false),
            col("approved_by", Text, false),
            col("approved_version_at", Integer, false),
            col("approved_settings_at", Integer, false),
            col("approved_secrets_at", Integer, false),
            col("approved_backend", Text, false),
        ],
    },
    TableSpec {
        name: "space_integrations",
        key: &["space_id", "integration_id"],
        columns: &[
            col("space_id", Text, true),
            col("integration_id", Text, true),
            col("attached_as", Text, false),
            col("attached_by", Text, false),
            col("attached_at", Integer, false),
        ],
    },
    TableSpec {
        name: "space_mail",
        key: &["space_id", "variant"],
        columns: &[
            col("space_id", Text, true),
            col("variant", Text, true),
            col("created_at", Integer, false),
            col("updated_at", Integer, false),
            col("revision", Integer, false),
            col("on_success", Text, false),
            col("on_failure", Text, false),
            col("set_by", Text, false),
        ],
    },
    TableSpec {
        name: "space_notify",
        key: &["space_id"],
        columns: &[
            col("space_id", Text, true),
            col("created_at", Integer, false),
            col("updated_at", Integer, false),
            col("revision", Integer, false),
            col("host", Text, false),
            col("url_key_id", Text, false),
            col("url_ciphertext", Bytes, false),
            col("secret_key_id", Text, false),
            col("secret_ciphertext", Bytes, false),
            col("on_what", Text, false),
            col("set_by", Text, false),
            col("owner_id", Text, true),
            col("suspended", Text, false),
            col("failures", Integer, false),
            col("next_attempt_at", Integer, true),
            col("dead", Integer, false),
            col("delivered_once", Integer, false),
            col("last_outcome", Text, false),
            col("last_outcome_at", Integer, false),
            col("given_up", Integer, false),
            col("dropped", Integer, false),
            col("told_hour", Integer, false),
            col("owner_kind", Text, true),
        ],
    },
    TableSpec {
        name: "space_offers",
        key: &["space_id"],
        columns: &[
            col("space_id", Text, true),
            col("created_at", Integer, false),
            col("updated_at", Integer, false),
            col("revision", Integer, false),
            col("to_user", Text, true),
            col("by_user", Text, false),
            col("expires_at", Integer, false),
        ],
    },
    TableSpec {
        name: "spaces",
        key: &["id"],
        columns: &[
            col("id", Text, true),
            col("created_at", Integer, false),
            col("updated_at", Integer, false),
            col("revision", Integer, false),
            col("name", Text, true),
            col("type", Text, false),
            col("kind", Text, false),
            col("title", Text, false),
            col("owner_id", Text, true),
            col("visibility", Text, false),
            col("settings", Text, false),
            col("active_version_id", Text, false),
            col("secrets_revision", Integer, false),
            col("node_id", Text, false),
            col("current_output_id", Text, false),
            col("external_name", Text, true),
            col("external_id", Integer, true),
            col("backend", Text, true),
            col("galaxy_id", Text, true),
        ],
    },
    TableSpec {
        name: "stray_units",
        key: &["run_id"],
        columns: &[
            col("run_id", Text, true),
            col("space_id", Text, true),
            col("instance_id", Text, false),
            col("until", Integer, false),
        ],
    },
    TableSpec {
        name: "tokens",
        key: &["id"],
        columns: &[
            col("id", Text, true),
            col("created_at", Integer, false),
            col("updated_at", Integer, false),
            col("revision", Integer, false),
            col("user_id", Text, true),
            col("hash", Text, true),
            col("scopes", Text, false),
            col("expires_at", Integer, false),
            col("last_used_at", Integer, false),
            col("label", Text, false),
            col("interactive", Flag, false),
            col("signed_in_at", Integer, false),
            col("form", Text, false),
        ],
    },
    TableSpec {
        name: "user_numbers",
        key: &["last"],
        columns: &[col("last", Integer, false)],
    },
    TableSpec {
        name: "users",
        key: &["id"],
        columns: &[
            col("id", Text, true),
            col("created_at", Integer, false),
            col("updated_at", Integer, false),
            col("revision", Integer, false),
            col("name", Text, true),
            col("email", Text, false),
            col("role", Text, false),
            col("password_hash", Text, false),
            col("must_change_password", Flag, false),
            col("otp_expires_at", Integer, false),
            col("disabled", Flag, false),
            col("mail_off", Flag, false),
            col("email_verified", Flag, false),
            col("last_signin_at", Integer, false),
            col("number", Integer, true),
        ],
    },
    TableSpec {
        name: "variant_outputs",
        key: &["space_id", "variant"],
        columns: &[
            col("space_id", Text, true),
            col("variant", Text, true),
            col("output_id", Text, true),
        ],
    },
    TableSpec {
        name: "variants_gone",
        key: &["space_id", "variant"],
        columns: &[
            col("space_id", Text, true),
            col("variant", Text, true),
            col("params", Text, false),
            col("gone_at", Integer, false),
        ],
    },
    TableSpec {
        name: "versions",
        key: &["id"],
        columns: &[
            col("id", Text, true),
            col("created_at", Integer, false),
            col("space_id", Text, true),
            col("bundle_id", Text, true),
            col("number", Integer, true),
            col("plan", Text, false),
            col("plan_version", Integer, false),
            col("definition_version", Text, false),
            col("environment_id", Text, true),
            col("interpreter_version", Text, false),
            col("interpreter_path", Text, false),
            col("settings", Text, false),
            col("params", Text, false),
            col("backend", Text, false),
            col("image_id", Text, true),
        ],
    },
    TableSpec {
        name: "volume_former_users",
        key: &["volume_id", "space_id", "wrote"],
        columns: &[
            col("volume_id", Text, true),
            col("space_id", Text, true),
            col("wrote", Flag, true),
            col("wanted", Integer, false),
            col("ended_at", Integer, false),
            col("why", Text, false),
        ],
    },
    TableSpec {
        name: "volume_mounts",
        key: &["volume_id", "space_id"],
        columns: &[
            col("volume_id", Text, true),
            col("space_id", Text, true),
            col("created_at", Integer, false),
            col("updated_at", Integer, false),
            col("revision", Integer, false),
            col("path", Text, true),
            col("read_only", Flag, false),
        ],
    },
];

/// The copied table named `name`.
pub fn table(name: &str) -> Option<&'static TableSpec> {
    TABLES.iter().find(|t| t.name == name)
}

/// One value of a row.
#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Null,
    Integer(i64),
    Flag(bool),
    Real(f64),
    Text(String),
    Bytes(Vec<u8>),
}

/// The values of one row, in the order of [`TableSpec::columns`].
pub type Row = Vec<Value>;

/// The count of a table's rows and a SHA-256 over their values, in the
/// order of the table's key: each value tagged by its kind, and a text's
/// or bytes' length before them, so that no two rows hash alike by
/// accident of where one value ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Digest {
    pub rows: u64,
    pub sha256: [u8; 32],
}

impl fmt::Display for Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} rows, sha256 ", self.rows)?;
        for byte in &self.sha256[..8] {
            write!(f, "{byte:02x}")?;
        }
        f.write_str("…")
    }
}

/// Makes a [`Digest`] from rows given in order.
pub struct Digester {
    hash: Sha256,
    rows: u64,
}

impl Default for Digester {
    fn default() -> Digester {
        Digester::new()
    }
}

impl Digester {
    pub fn new() -> Digester {
        Digester {
            hash: Sha256::new(),
            rows: 0,
        }
    }

    pub fn add(&mut self, row: &[Value]) {
        self.rows += 1;
        for value in row {
            let length = |n: usize| u64::try_from(n).unwrap_or(u64::MAX).to_be_bytes();
            match value {
                Value::Null => self.hash.update([0]),
                Value::Integer(n) => {
                    self.hash.update([1]);
                    self.hash.update(n.to_be_bytes());
                }
                Value::Flag(b) => self.hash.update([2, u8::from(*b)]),
                Value::Real(x) => {
                    self.hash.update([3]);
                    self.hash.update(x.to_bits().to_be_bytes());
                }
                Value::Text(text) => {
                    self.hash.update([4]);
                    self.hash.update(length(text.len()));
                    self.hash.update(text.as_bytes());
                }
                Value::Bytes(bytes) => {
                    self.hash.update([5]);
                    self.hash.update(length(bytes.len()));
                    self.hash.update(bytes);
                }
            }
        }
    }

    pub fn finish(self) -> Digest {
        Digest {
            rows: self.rows,
            sha256: self.hash.finalize().into(),
        }
    }
}

/// How the row is named in a refusal: the values of its key, each cut to
/// 64 characters, with control characters escaped.
pub fn row_name(table: &TableSpec, row: &[Value]) -> String {
    let mut parts = Vec::new();
    for key in table.key {
        let Some(at) = table.columns.iter().position(|c| c.name == *key) else {
            continue;
        };
        let shown = match row.get(at) {
            None | Some(Value::Null) => "NULL".to_owned(),
            Some(Value::Integer(n)) => n.to_string(),
            Some(Value::Flag(b)) => u8::from(*b).to_string(),
            Some(Value::Real(x)) => x.to_string(),
            Some(Value::Text(text)) => {
                let cut: String = text.chars().take(64).collect();
                let more = if cut.len() < text.len() { "…" } else { "" };
                format!("`{}{more}`", cut.escape_debug())
            }
            Some(Value::Bytes(bytes)) => format!("{} bytes", bytes.len()),
        };
        parts.push(format!("{key} {shown}"));
    }
    parts.join(", ")
}

/// Why a source row cannot be copied to Postgres, naming the table, the
/// column and the row (C39, §1 "Moving from SQLite" 5): a text that holds
/// U+0000, a text over [`MAX_INDEXED_BYTES`] in an indexed column. A flag
/// that is not 0 or 1 is found where it is read ([`flag_refusal`]).
pub fn refusal(table: &TableSpec, row: &[Value]) -> Option<String> {
    for (column, value) in table.columns.iter().zip(row) {
        let Value::Text(text) = value else { continue };
        let why = if text.contains('\0') {
            "holds the character U+0000, which PostgreSQL does not store"
        } else if column.indexed && text.len() > MAX_INDEXED_BYTES {
            "holds a text longer than 1024 bytes in an indexed column, which PostgreSQL may not \
             index"
        } else {
            continue;
        };
        return Some(source_refusal(table, column.name, row, why));
    }
    None
}

/// The refusal of a flag that holds `value`, neither 0 nor 1.
pub fn flag_refusal(table: &TableSpec, column: &str, row: &[Value], value: i64) -> String {
    source_refusal(
        table,
        column,
        row,
        &format!("holds {value}, and a flag holds 0 or 1"),
    )
}

fn source_refusal(table: &TableSpec, column: &str, row: &[Value], why: &str) -> String {
    format!(
        "the source cannot be copied: table `{}`, column `{column}`, row {}: the value {why}. \
         Change the value with the Hub (or in the SQLite file, with the Hub stopped), then copy \
         again; nothing was written to the target",
        table.name,
        row_name(table, row)
    )
}

/// Where the tables and columns of a schema differ from [`TABLES`]: the
/// same tables but [`NOT_COPIED`], the same columns in the same order and
/// of the same kinds, the same key, and the same indexed columns. Empty
/// when the copy may read or write it.
pub fn differences(schema: &Schema) -> Vec<String> {
    let mut found = Vec::new();
    for name in schema.tables.keys() {
        if table(name).is_none() && !NOT_COPIED.contains(&name.as_str()) {
            found.push(format!(
                "table `{name}`: the copy of this release does not know it"
            ));
        }
    }
    for spec in TABLES {
        let Some(described) = schema.tables.get(spec.name) else {
            found.push(format!("table `{}`: missing", spec.name));
            continue;
        };
        let names: Vec<&str> = described.columns.iter().map(|c| c.name.as_str()).collect();
        if names != spec.column_names() {
            found.push(format!(
                "table `{}`: columns {names:?}, and the copy knows {:?}",
                spec.name,
                spec.column_names()
            ));
            continue;
        }
        for (column, spec_column) in described.columns.iter().zip(spec.columns) {
            if column.kind != spec_column.kind.described() {
                found.push(format!(
                    "table `{}`, column `{}`: of kind {:?}, and the copy knows {:?}",
                    spec.name, column.name, column.kind, spec_column.kind
                ));
            }
        }
        let key: Vec<String> = spec.key.iter().map(|k| (*k).to_owned()).collect();
        let keyed = if described.primary_key.is_empty() {
            described.unique.contains(&key)
                || described
                    .indexes
                    .values()
                    .any(|i| i.unique && i.predicate.is_none() && i.columns == key)
                // A table of one row, the counter `user_numbers`: all its
                // columns.
                || key == names
        } else {
            described.primary_key == key
        };
        if !keyed {
            found.push(format!(
                "table `{}`: the copy orders it by {key:?}, which is not its key",
                spec.name
            ));
        }
        let mut indexed: BTreeSet<&str> = described
            .primary_key
            .iter()
            .chain(described.unique.iter().flatten())
            .chain(described.indexes.values().flat_map(|i| i.columns.iter()))
            .map(String::as_str)
            .filter(|c| *c != EXPRESSION)
            .collect();
        indexed.retain(|c| names.contains(c));
        let known: BTreeSet<&str> = spec
            .columns
            .iter()
            .filter(|c| c.indexed)
            .map(|c| c.name)
            .collect();
        if indexed != known {
            found.push(format!(
                "table `{}`: indexed columns {indexed:?}, and the copy knows {known:?}",
                spec.name
            ));
        }
    }
    found
}

/// Why a copy did not happen.
#[derive(Debug)]
pub enum CopyError {
    /// A source or target the copy does not take, said for the operator:
    /// a target with rows, at another schema version, a value the target
    /// cannot store, a digest that differs. Nothing was committed.
    Refused(String),
    /// Another process holds the source or the target.
    InUse(String),
    /// The database failed.
    Store(StoreError),
    /// The commit was sent and its answer was lost (stage 5, C59(2)): the
    /// copy may have committed, or not. Only a read of the target tells.
    Unknown(String),
    /// A copy back's file cannot be put at its place without the risk of
    /// replacing a file there (stage 5, C63(4), C64(3)): the file system
    /// makes no rename that replaces nothing, and the hard link in its
    /// stead could not be made. The file stays beside its place. The text
    /// gives the system's error and what it can mean.
    NoSafeRename(String),
}

impl From<StoreError> for CopyError {
    fn from(e: StoreError) -> CopyError {
        CopyError::Store(e)
    }
}

impl fmt::Display for CopyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CopyError::Refused(why)
            | CopyError::InUse(why)
            | CopyError::Unknown(why)
            | CopyError::NoSafeRename(why) => f.write_str(why),
            CopyError::Store(e) => e.fmt(f),
        }
    }
}

/// The side a copy reads: its rows in the order of each table's key.
pub trait Source {
    /// Sends every row of `table` into `to`, refusing a value the target
    /// cannot store ([`refusal`]). The number of rows sent.
    fn export(
        &mut self,
        table: &'static TableSpec,
        to: mpsc::Sender<Row>,
    ) -> impl Future<Output = Result<u64, CopyError>>;

    /// The table's rows, read again, as a [`Digest`].
    fn digest(
        &mut self,
        table: &'static TableSpec,
    ) -> impl Future<Output = Result<Digest, CopyError>>;
}

/// The side a copy writes, in one transaction that [`copy`] does not end.
pub trait Target {
    /// Writes every row that arrives on `from` into `table`, as it is: ids,
    /// revisions and times are kept. The number of rows written.
    fn import(
        &mut self,
        table: &'static TableSpec,
        from: mpsc::Receiver<Row>,
    ) -> impl Future<Output = Result<u64, CopyError>>;

    /// The table's rows, read back inside the transaction, as a [`Digest`].
    fn digest(
        &mut self,
        table: &'static TableSpec,
    ) -> impl Future<Output = Result<Digest, CopyError>>;

    /// The former users of the volumes count from `now` on, with every
    /// number of a place ([`FORMER_USERS_COPIED`]).
    fn restart_former_users(&mut self, now: Millis) -> impl Future<Output = Result<(), CopyError>>;
}

/// The target numbers the places of a space from the start, and the places
/// of the source stay behind ([`NOT_COPIED`]). So a number of the source says
/// nothing there, and whose units may still have a volume is told by the
/// time of the copy alone.
pub(crate) const FORMER_USERS_COPIED: &str =
    "UPDATE volume_former_users SET wanted = 9223372036854775807, ended_at = $1";

/// The rows a table's reader sends ahead of its writer: rows are streamed,
/// never collected.
const IN_FLIGHT: usize = 1024;

/// What a copy found, per table.
#[derive(Clone, Debug)]
pub struct Copied {
    pub tables: Vec<(&'static str, Digest)>,
}

/// Copies every table of [`TABLES`] from `source` into `target`, then
/// reads each back from both sides and compares the count and the digest.
/// Last, the former users of the volumes get the time of the copy.
/// The caller commits the target's transaction only after this answered.
pub async fn copy(source: &mut impl Source, target: &mut impl Target) -> Result<Copied, CopyError> {
    for table in TABLES {
        let (to, from) = mpsc::channel(IN_FLIGHT);
        let (sent, written) = tokio::join!(source.export(table, to), target.import(table, from));
        // A refusal of the source comes first: the target stopped only
        // because no more rows came.
        let (sent, written) = match (sent, written) {
            (Err(refused @ CopyError::Refused(_)), _) => return Err(refused),
            (_, Err(e)) => return Err(e),
            (Err(e), _) => return Err(e),
            (Ok(sent), Ok(written)) => (sent, written),
        };
        if sent != written {
            return Err(CopyError::Refused(format!(
                "table `{}`: {sent} rows were read and {written} written; nothing was committed",
                table.name
            )));
        }
    }
    let mut tables = Vec::with_capacity(TABLES.len());
    for table in TABLES {
        let read = source.digest(table).await?;
        let written = target.digest(table).await?;
        if read != written {
            return Err(CopyError::Refused(format!(
                "table `{}` differs after the copy: {read} in the source, {written} in the \
                 target; nothing was committed",
                table.name
            )));
        }
        tables.push((table.name, written));
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_millis());
    let now = Millis::try_from(now).unwrap_or(Millis::MAX);
    target.restart_former_users(now).await?;
    Ok(Copied { tables })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_list_is_in_order_and_every_name_can_be_quoted() {
        assert!(TABLES.windows(2).all(|w| w[0].name < w[1].name));
        for table in TABLES {
            assert!(crate::ident::quoted(table.name).is_some(), "{}", table.name);
            assert!(!table.key.is_empty(), "{} has no key", table.name);
            for column in table.columns {
                assert!(
                    crate::ident::quoted(column.name).is_some(),
                    "{}",
                    column.name
                );
            }
            for key in table.key {
                assert!(table.columns.iter().any(|c| c.name == *key), "{key}");
            }
            assert!(!NOT_COPIED.contains(&table.name));
        }
    }

    #[test]
    fn a_digest_tells_where_one_value_ends() {
        let digest = |rows: &[Row]| {
            let mut d = Digester::new();
            for row in rows {
                d.add(row);
            }
            d.finish()
        };
        let text = |t: &str| Value::Text(t.to_owned());
        assert_ne!(
            digest(&[vec![text("ab"), text("c")]]),
            digest(&[vec![text("a"), text("bc")]])
        );
        assert_ne!(digest(&[vec![Value::Null]]), digest(&[vec![text("")]]));
        assert_ne!(
            digest(&[vec![Value::Integer(1)]]),
            digest(&[vec![Value::Flag(true)]])
        );
        assert_ne!(
            digest(&[vec![text("a")], vec![text("b")]]),
            digest(&[vec![text("b")], vec![text("a")]])
        );
        assert_eq!(digest(&[]).rows, 0);
    }

    #[test]
    fn a_refusal_names_the_table_the_column_and_the_row() {
        let users = table("users").unwrap();
        let mut row: Row = users
            .columns
            .iter()
            .map(|c| match c.kind {
                ColumnKind::Text => Value::Text("x".to_owned()),
                ColumnKind::Flag => Value::Flag(false),
                _ => Value::Integer(1),
            })
            .collect();
        assert_eq!(refusal(users, &row), None);
        let email = users
            .columns
            .iter()
            .position(|c| c.name == "email")
            .unwrap();
        row[email] = Value::Text("a\0b".to_owned());
        let why = refusal(users, &row).unwrap();
        assert!(
            why.contains("table `users`, column `email`, row id `x`"),
            "{why}"
        );
        assert!(why.contains("U+0000"), "{why}");
        row[email] = Value::Text("a".repeat(2000));
        assert_eq!(refusal(users, &row), None, "email is not indexed");
        let name = users.columns.iter().position(|c| c.name == "name").unwrap();
        row[name] = Value::Text("a".repeat(MAX_INDEXED_BYTES + 1));
        let why = refusal(users, &row).unwrap();
        assert!(why.contains("column `name`"), "{why}");
        row[name] = Value::Text("a".repeat(MAX_INDEXED_BYTES));
        assert_eq!(refusal(users, &row), None);
    }
}
