-- Migration 17 on Postgres: the baseline. The schema of SQLite migrations 1
-- to 17 in one file, in Postgres's types (stage 5, C18, C22, C45). Every
-- later migration is written for both databases under one number.
--
-- Translated by these rules, and compared with SQLite's schema by the test
-- `the_baseline_is_sqlite_s_schema`:
--
-- * Texts are `text COLLATE "C"`, so that they order by their bytes as on
--   SQLite whatever the database's collation; integers are `bigint`; the
--   flags of `model::FLAG_COLUMNS` are `boolean`; bytes are `bytea`; JSON
--   is kept as text, never `jsonb`, which rewrites what it stores.
-- * `only` is a reserved word in Postgres and is always quoted.
-- * `mail_counts` has one row per hour for the Hub (`space_id` NULL):
--   its key treats NULLs as equal (15 or newer).
-- * References are added after the tables, deferrable, so that `db copy`
--   can defer them; they are checked at once otherwise.
-- * The trigger of migration 13 is a PL/pgSQL function that resolves names
--   by the search path it was created with, not by its caller's.
--
-- No schema is named here: the role's own search path chooses it. The
-- table `schema_migrations` is made by the store before this file runs.

CREATE TABLE access_rules (
    id text COLLATE "C" NOT NULL,
    created_at bigint NOT NULL,
    space_id text COLLATE "C" NOT NULL,
    principal_kind text COLLATE "C" NOT NULL,
    principal_id text COLLATE "C" NOT NULL,
    role text COLLATE "C" NOT NULL,
    PRIMARY KEY (id),
    UNIQUE (space_id, principal_kind, principal_id)
);

CREATE TABLE addresses (
    id text COLLATE "C" NOT NULL,
    created_at bigint NOT NULL,
    updated_at bigint NOT NULL,
    revision bigint NOT NULL,
    space_id text COLLATE "C" NOT NULL,
    kind text COLLATE "C" NOT NULL,
    value text COLLATE "C" NOT NULL,
    is_primary boolean NOT NULL,
    PRIMARY KEY (id),
    UNIQUE (value)
);

CREATE TABLE auth_codes (
    id text COLLATE "C" NOT NULL,
    created_at bigint NOT NULL,
    updated_at bigint NOT NULL,
    revision bigint NOT NULL,
    code_hash text COLLATE "C" NOT NULL,
    state_hash text COLLATE "C" NOT NULL,
    session_id text COLLATE "C" NOT NULL,
    space_id text COLLATE "C" NOT NULL,
    expires_at bigint NOT NULL,
    used_at bigint,
    address_id text COLLATE "C",
    PRIMARY KEY (id),
    UNIQUE (code_hash)
);

CREATE TABLE backends (
    name text COLLATE "C" NOT NULL,
    kind text COLLATE "C" NOT NULL,
    state text COLLATE "C" NOT NULL,
    created_at bigint NOT NULL,
    updated_at bigint NOT NULL,
    revision bigint NOT NULL,
    changed_by text COLLATE "C",
    PRIMARY KEY (name)
);

CREATE TABLE bundles (
    id text COLLATE "C" NOT NULL,
    created_at bigint NOT NULL,
    space_id text COLLATE "C" NOT NULL,
    content_hash text COLLATE "C" NOT NULL,
    size bigint NOT NULL,
    file_count bigint NOT NULL,
    PRIMARY KEY (id),
    UNIQUE (space_id, content_hash)
);

CREATE TABLE changes (
    id text COLLATE "C" NOT NULL,
    created_at bigint NOT NULL,
    updated_at bigint NOT NULL,
    revision bigint NOT NULL,
    space_id text COLLATE "C" NOT NULL,
    user_id text COLLATE "C" NOT NULL,
    kind text COLLATE "C" NOT NULL,
    state text COLLATE "C" NOT NULL,
    error_code text COLLATE "C",
    finished_at bigint,
    PRIMARY KEY (id)
);

CREATE TABLE connections (
    id text COLLATE "C" NOT NULL,
    created_at bigint NOT NULL,
    updated_at bigint NOT NULL,
    revision bigint NOT NULL,
    user_id text COLLATE "C" NOT NULL,
    integration_id text COLLATE "C" NOT NULL,
    account_id text COLLATE "C" NOT NULL,
    account_name text COLLATE "C" NOT NULL,
    key_id text COLLATE "C" NOT NULL,
    access_ciphertext bytea NOT NULL,
    refresh_ciphertext bytea,
    access_expires_at bigint,
    granted_scopes text COLLATE "C" NOT NULL,
    state text COLLATE "C" NOT NULL,
    generation bigint NOT NULL,
    connected_at bigint NOT NULL,
    PRIMARY KEY (id),
    UNIQUE (user_id, integration_id)
);

CREATE TABLE content_sessions (
    id text COLLATE "C" NOT NULL,
    created_at bigint NOT NULL,
    updated_at bigint NOT NULL,
    revision bigint NOT NULL,
    session_id text COLLATE "C" NOT NULL,
    space_id text COLLATE "C",
    address_id text COLLATE "C",
    value_hash text COLLATE "C" NOT NULL,
    expires_at bigint NOT NULL,
    PRIMARY KEY (id),
    UNIQUE (value_hash),
    CHECK ((space_id IS NULL) = (address_id IS NULL))
);

CREATE TABLE deployments (
    id text COLLATE "C" NOT NULL,
    created_at bigint NOT NULL,
    updated_at bigint NOT NULL,
    revision bigint NOT NULL,
    space_id text COLLATE "C" NOT NULL,
    bundle_id text COLLATE "C",
    user_id text COLLATE "C" NOT NULL,
    state text COLLATE "C" NOT NULL,
    error_code text COLLATE "C",
    fault text COLLATE "C",
    version_id text COLLATE "C",
    finished_at bigint,
    node_id text COLLATE "C" NOT NULL,
    run_id text COLLATE "C",
    source_repository text COLLATE "C",
    source_ref text COLLATE "C",
    source_commit text COLLATE "C",
    trigger text COLLATE "C" NOT NULL DEFAULT 'request',
    foreign_bundle_id text COLLATE "C",
    keep_settings boolean NOT NULL DEFAULT false,
    PRIMARY KEY (id)
);

CREATE TABLE device_codes (
    id text COLLATE "C" NOT NULL,
    created_at bigint NOT NULL,
    updated_at bigint NOT NULL,
    revision bigint NOT NULL,
    device_code_hash text COLLATE "C" NOT NULL,
    user_code_hash text COLLATE "C" NOT NULL,
    label text COLLATE "C" NOT NULL,
    client_addr text COLLATE "C" NOT NULL,
    client_net text COLLATE "C" NOT NULL,
    scopes text COLLATE "C" NOT NULL,
    user_id text COLLATE "C",
    state text COLLATE "C" NOT NULL,
    last_polled_at bigint,
    expires_at bigint NOT NULL,
    client_prefix text COLLATE "C" NOT NULL DEFAULT '',
    decided_at bigint,
    fresh boolean NOT NULL DEFAULT false,
    signed_in_at bigint,
    PRIMARY KEY (id),
    UNIQUE (device_code_hash),
    UNIQUE (user_code_hash)
);

CREATE TABLE environments (
    id text COLLATE "C" NOT NULL,
    created_at bigint NOT NULL,
    updated_at bigint NOT NULL,
    revision bigint NOT NULL,
    key text COLLATE "C" NOT NULL,
    kind text COLLATE "C" NOT NULL,
    private_space_id text COLLATE "C",
    state text COLLATE "C" NOT NULL,
    size bigint,
    last_used_at bigint NOT NULL,
    backend text COLLATE "C",
    PRIMARY KEY (id),
    UNIQUE (key)
);

CREATE TABLE events (
    id text COLLATE "C" NOT NULL,
    created_at bigint NOT NULL,
    space_id text COLLATE "C",
    actor_id text COLLATE "C",
    kind text COLLATE "C" NOT NULL,
    reason text COLLATE "C",
    detail text COLLATE "C" NOT NULL,
    source_addr text COLLATE "C",
    PRIMARY KEY (id)
);

CREATE TABLE external_ids (
    "only" bigint NOT NULL,
    last bigint NOT NULL,
    PRIMARY KEY ("only"),
    CHECK ("only" = 1)
);

CREATE TABLE foreign_bundles (
    id text COLLATE "C" NOT NULL,
    created_at bigint NOT NULL,
    space_id text COLLATE "C" NOT NULL,
    format text COLLATE "C" NOT NULL,
    size bigint NOT NULL,
    uploaded_by text COLLATE "C" NOT NULL,
    expires_at bigint NOT NULL,
    PRIMARY KEY (id)
);

CREATE TABLE grants (
    id text COLLATE "C" NOT NULL,
    created_at bigint NOT NULL,
    updated_at bigint NOT NULL,
    revision bigint NOT NULL,
    user_id text COLLATE "C" NOT NULL,
    space_id text COLLATE "C" NOT NULL,
    integration_id text COLLATE "C" NOT NULL,
    account_id text COLLATE "C" NOT NULL,
    granted_scopes text COLLATE "C" NOT NULL,
    owner_id text COLLATE "C" NOT NULL,
    granted_at bigint NOT NULL,
    last_used_at bigint,
    PRIMARY KEY (id),
    UNIQUE (user_id, space_id, integration_id)
);

CREATE TABLE group_members (
    id text COLLATE "C" NOT NULL,
    created_at bigint NOT NULL,
    group_id text COLLATE "C" NOT NULL,
    user_id text COLLATE "C" NOT NULL,
    PRIMARY KEY (id),
    UNIQUE (group_id, user_id)
);

CREATE TABLE groups (
    id text COLLATE "C" NOT NULL,
    created_at bigint NOT NULL,
    updated_at bigint NOT NULL,
    revision bigint NOT NULL,
    name text COLLATE "C" NOT NULL,
    source text COLLATE "C" NOT NULL,
    PRIMARY KEY (id),
    UNIQUE (name)
);

CREATE TABLE identities (
    id text COLLATE "C" NOT NULL,
    created_at bigint NOT NULL,
    user_id text COLLATE "C" NOT NULL,
    provider text COLLATE "C" NOT NULL,
    subject text COLLATE "C" NOT NULL,
    PRIMARY KEY (id),
    UNIQUE (provider, subject)
);

CREATE TABLE integrations (
    id text COLLATE "C" NOT NULL,
    created_at bigint NOT NULL,
    updated_at bigint NOT NULL,
    revision bigint NOT NULL,
    name text COLLATE "C" NOT NULL,
    display_name text COLLATE "C" NOT NULL,
    template text COLLATE "C" NOT NULL,
    kind text COLLATE "C" NOT NULL,
    base_url text COLLATE "C",
    endpoints text COLLATE "C",
    client_id text COLLATE "C" NOT NULL,
    client_secret_key_id text COLLATE "C" NOT NULL,
    client_secret_ciphertext bytea NOT NULL,
    scopes text COLLATE "C" NOT NULL,
    PRIMARY KEY (id),
    UNIQUE (name)
);

CREATE TABLE leases (
    id text COLLATE "C" NOT NULL,
    created_at bigint NOT NULL,
    updated_at bigint NOT NULL,
    revision bigint NOT NULL,
    name text COLLATE "C" NOT NULL,
    holder text COLLATE "C" NOT NULL,
    fencing bigint NOT NULL,
    expires_at bigint NOT NULL,
    PRIMARY KEY (id),
    UNIQUE (name)
);

CREATE TABLE login_attempts (
    id text COLLATE "C" NOT NULL,
    created_at bigint NOT NULL,
    updated_at bigint NOT NULL,
    revision bigint NOT NULL,
    user_name text COLLATE "C" NOT NULL,
    client_addr text COLLATE "C" NOT NULL,
    failures bigint NOT NULL,
    next_allowed_at bigint NOT NULL,
    PRIMARY KEY (id),
    UNIQUE (user_name, client_addr)
);

CREATE TABLE mail_counts (
    space_id text COLLATE "C",
    hour bigint NOT NULL,
    sent bigint NOT NULL,
    dropped bigint NOT NULL,
    exempt bigint NOT NULL,
    follow bigint NOT NULL DEFAULT 0,
    UNIQUE NULLS NOT DISTINCT (space_id, hour)
);

CREATE TABLE mail_outbox (
    id text COLLATE "C" NOT NULL,
    created_at bigint NOT NULL,
    space_id text COLLATE "C" NOT NULL,
    run_id text COLLATE "C",
    deployment_id text COLLATE "C",
    entry text COLLATE "C" NOT NULL,
    kind text COLLATE "C" NOT NULL,
    attempts bigint NOT NULL,
    next_attempt_at bigint NOT NULL,
    version_number bigint NOT NULL,
    result text COLLATE "C" NOT NULL,
    reason text COLLATE "C",
    started_at bigint,
    finished_at bigint,
    done text COLLATE "C" NOT NULL,
    given_up bigint NOT NULL,
    commit_id text COLLATE "C",
    variant text COLLATE "C" NOT NULL DEFAULT '',
    PRIMARY KEY (id)
);

CREATE TABLE outputs (
    id text COLLATE "C" NOT NULL,
    created_at bigint NOT NULL,
    space_id text COLLATE "C" NOT NULL,
    run_id text COLLATE "C" NOT NULL,
    version_id text COLLATE "C" NOT NULL,
    version_number bigint NOT NULL,
    size bigint NOT NULL,
    file_count bigint NOT NULL,
    index_file text COLLATE "C" NOT NULL,
    superseded_at bigint,
    variant text COLLATE "C" NOT NULL DEFAULT '',
    PRIMARY KEY (id),
    UNIQUE (run_id)
);

CREATE TABLE protection_checks (
    backend text COLLATE "C" NOT NULL,
    kind text COLLATE "C" NOT NULL,
    checked_at bigint NOT NULL,
    hub_version text COLLATE "C" NOT NULL,
    kind_version text COLLATE "C" NOT NULL,
    result text COLLATE "C" NOT NULL,
    PRIMARY KEY (backend)
);

CREATE TABLE providers (
    id text COLLATE "C" NOT NULL,
    created_at bigint NOT NULL,
    provider_id text COLLATE "C" NOT NULL,
    issuer text COLLATE "C" NOT NULL,
    PRIMARY KEY (id),
    UNIQUE (provider_id)
);

CREATE TABLE rebuild_spaces (
    rebuild_id text COLLATE "C" NOT NULL,
    space_id text COLLATE "C" NOT NULL,
    position bigint NOT NULL,
    state text COLLATE "C" NOT NULL,
    phase text COLLATE "C",
    deployment_id text COLLATE "C",
    reason text COLLATE "C",
    PRIMARY KEY (rebuild_id, space_id)
);

CREATE TABLE rebuilds (
    id text COLLATE "C" NOT NULL,
    created_at bigint NOT NULL,
    updated_at bigint NOT NULL,
    revision bigint NOT NULL,
    requested_by text COLLATE "C",
    state text COLLATE "C" NOT NULL,
    to_backend text COLLATE "C",
    allow_weaker boolean NOT NULL,
    include_owner_integrations boolean NOT NULL,
    PRIMARY KEY (id)
);

CREATE TABLE retired_connect_keys (
    hash text COLLATE "C" NOT NULL,
    PRIMARY KEY (hash)
);

CREATE TABLE runs (
    id text COLLATE "C" NOT NULL,
    created_at bigint NOT NULL,
    updated_at bigint NOT NULL,
    revision bigint NOT NULL,
    space_id text COLLATE "C" NOT NULL,
    version_id text COLLATE "C" NOT NULL,
    version_number bigint NOT NULL,
    trigger text COLLATE "C" NOT NULL,
    retry_of text COLLATE "C",
    attempt bigint NOT NULL,
    requested_by text COLLATE "C",
    state text COLLATE "C" NOT NULL,
    not_before bigint,
    exit_code bigint,
    reason text COLLATE "C",
    message text COLLATE "C",
    started_at bigint,
    finished_at bigint,
    instance_id text COLLATE "C",
    node_id text COLLATE "C" NOT NULL,
    time_limit bigint,
    scheduled_for bigint,
    params text COLLATE "C",
    params_given boolean NOT NULL DEFAULT false,
    variant text COLLATE "C" NOT NULL DEFAULT '',
    PRIMARY KEY (id)
);

CREATE TABLE saml_assertions (
    provider_id text COLLATE "C" NOT NULL,
    assertion_id text COLLATE "C" NOT NULL,
    expires_at bigint NOT NULL,
    PRIMARY KEY (provider_id, assertion_id)
);

CREATE TABLE saml_requests (
    key text COLLATE "C" NOT NULL,
    provider_id text COLLATE "C" NOT NULL,
    nonce_hash text COLLATE "C" NOT NULL,
    request_id text COLLATE "C" NOT NULL,
    tracker bytea NOT NULL,
    return_to text COLLATE "C" NOT NULL,
    fresh boolean NOT NULL,
    reauth_device text COLLATE "C",
    reauth_user text COLLATE "C",
    client_net text COLLATE "C" NOT NULL,
    client_prefix text COLLATE "C" NOT NULL,
    refusals bigint NOT NULL DEFAULT 0,
    created_at bigint NOT NULL,
    expires_at bigint NOT NULL,
    PRIMARY KEY (key)
);

CREATE TABLE schedules (
    space_id text COLLATE "C" NOT NULL,
    variant text COLLATE "C" NOT NULL DEFAULT '',
    created_at bigint NOT NULL,
    updated_at bigint NOT NULL,
    revision bigint NOT NULL,
    key text COLLATE "C" NOT NULL,
    mark bigint NOT NULL,
    paused boolean NOT NULL DEFAULT false,
    last_fired_at bigint,
    last_run_id text COLLATE "C",
    next_at bigint,
    PRIMARY KEY (space_id, variant)
);

CREATE TABLE secrets (
    id text COLLATE "C" NOT NULL,
    created_at bigint NOT NULL,
    updated_at bigint NOT NULL,
    revision bigint NOT NULL,
    space_id text COLLATE "C" NOT NULL,
    name text COLLATE "C" NOT NULL,
    key_id text COLLATE "C" NOT NULL,
    ciphertext bytea NOT NULL,
    PRIMARY KEY (id),
    UNIQUE (space_id, name)
);

CREATE TABLE sessions (
    id text COLLATE "C" NOT NULL,
    created_at bigint NOT NULL,
    updated_at bigint NOT NULL,
    revision bigint NOT NULL,
    user_id text COLLATE "C" NOT NULL,
    value_hash text COLLATE "C" NOT NULL,
    expires_at bigint NOT NULL,
    last_seen_at bigint NOT NULL,
    signed_in_at bigint,
    not_after bigint,
    PRIMARY KEY (id),
    UNIQUE (value_hash)
);

CREATE TABLE sources (
    space_id text COLLATE "C" NOT NULL,
    created_at bigint NOT NULL,
    updated_at bigint NOT NULL,
    revision bigint NOT NULL,
    integration_id text COLLATE "C" NOT NULL,
    repository text COLLATE "C" NOT NULL,
    ref text COLLATE "C" NOT NULL,
    path text COLLATE "C" NOT NULL,
    set_by text COLLATE "C" NOT NULL,
    set_at bigint NOT NULL,
    follow boolean NOT NULL DEFAULT false,
    tried_commit text COLLATE "C",
    tries bigint NOT NULL DEFAULT 0,
    tried_given_up boolean NOT NULL DEFAULT false,
    stopped_reason text COLLATE "C",
    PRIMARY KEY (space_id)
);

CREATE TABLE space_hub (
    space_id text COLLATE "C" NOT NULL,
    updated_at bigint NOT NULL,
    revision bigint NOT NULL,
    self_access boolean NOT NULL DEFAULT false,
    approved_version_id text COLLATE "C",
    approved_settings text COLLATE "C",
    approved_secrets_revision bigint,
    approved_by text COLLATE "C",
    approved_version_at bigint,
    approved_settings_at bigint,
    approved_secrets_at bigint,
    approved_backend text COLLATE "C",
    PRIMARY KEY (space_id)
);

CREATE TABLE space_integrations (
    space_id text COLLATE "C" NOT NULL,
    integration_id text COLLATE "C" NOT NULL,
    attached_as text COLLATE "C" NOT NULL,
    attached_by text COLLATE "C" NOT NULL,
    attached_at bigint NOT NULL,
    PRIMARY KEY (space_id, integration_id)
);

CREATE TABLE space_mail (
    space_id text COLLATE "C" NOT NULL,
    variant text COLLATE "C" NOT NULL DEFAULT '',
    created_at bigint NOT NULL,
    updated_at bigint NOT NULL,
    revision bigint NOT NULL,
    on_success text COLLATE "C" NOT NULL,
    on_failure text COLLATE "C" NOT NULL,
    set_by text COLLATE "C",
    PRIMARY KEY (space_id, variant)
);

CREATE TABLE spaces (
    id text COLLATE "C" NOT NULL,
    created_at bigint NOT NULL,
    updated_at bigint NOT NULL,
    revision bigint NOT NULL,
    name text COLLATE "C" NOT NULL,
    type text COLLATE "C" NOT NULL,
    kind text COLLATE "C" NOT NULL,
    title text COLLATE "C",
    owner_id text COLLATE "C" NOT NULL,
    visibility text COLLATE "C" NOT NULL,
    settings text COLLATE "C" NOT NULL,
    active_version_id text COLLATE "C",
    secrets_revision bigint NOT NULL,
    node_id text COLLATE "C" NOT NULL,
    current_output_id text COLLATE "C",
    external_name text COLLATE "C",
    external_id bigint,
    backend text COLLATE "C",
    PRIMARY KEY (id),
    UNIQUE (name)
);

CREATE TABLE stray_units (
    run_id text COLLATE "C" NOT NULL,
    space_id text COLLATE "C" NOT NULL,
    instance_id text COLLATE "C" NOT NULL,
    until bigint NOT NULL,
    PRIMARY KEY (run_id)
);

CREATE TABLE tokens (
    id text COLLATE "C" NOT NULL,
    created_at bigint NOT NULL,
    updated_at bigint NOT NULL,
    revision bigint NOT NULL,
    user_id text COLLATE "C" NOT NULL,
    hash text COLLATE "C" NOT NULL,
    scopes text COLLATE "C" NOT NULL,
    expires_at bigint NOT NULL,
    last_used_at bigint,
    label text COLLATE "C" NOT NULL,
    interactive boolean NOT NULL DEFAULT false,
    signed_in_at bigint,
    form text COLLATE "C" NOT NULL DEFAULT 'hub',
    PRIMARY KEY (id),
    UNIQUE (hash)
);

CREATE TABLE user_numbers (
    last bigint NOT NULL
);

CREATE TABLE users (
    id text COLLATE "C" NOT NULL,
    created_at bigint NOT NULL,
    updated_at bigint NOT NULL,
    revision bigint NOT NULL,
    name text COLLATE "C" NOT NULL,
    email text COLLATE "C",
    role text COLLATE "C" NOT NULL,
    password_hash text COLLATE "C",
    must_change_password boolean NOT NULL,
    otp_expires_at bigint,
    disabled boolean NOT NULL,
    mail_off boolean NOT NULL DEFAULT false,
    email_verified boolean NOT NULL DEFAULT false,
    last_signin_at bigint,
    number bigint,
    PRIMARY KEY (id),
    UNIQUE (name)
);

CREATE TABLE variant_outputs (
    space_id text COLLATE "C" NOT NULL,
    variant text COLLATE "C" NOT NULL,
    output_id text COLLATE "C" NOT NULL,
    PRIMARY KEY (space_id, variant)
);

CREATE TABLE variants_gone (
    space_id text COLLATE "C" NOT NULL,
    variant text COLLATE "C" NOT NULL,
    params text COLLATE "C" NOT NULL,
    gone_at bigint NOT NULL,
    PRIMARY KEY (space_id, variant)
);

CREATE TABLE versions (
    id text COLLATE "C" NOT NULL,
    created_at bigint NOT NULL,
    space_id text COLLATE "C" NOT NULL,
    bundle_id text COLLATE "C" NOT NULL,
    number bigint NOT NULL,
    plan text COLLATE "C" NOT NULL,
    plan_version bigint NOT NULL,
    definition_version text COLLATE "C" NOT NULL,
    environment_id text COLLATE "C",
    interpreter_version text COLLATE "C",
    interpreter_path text COLLATE "C",
    settings text COLLATE "C" NOT NULL,
    params text COLLATE "C" NOT NULL DEFAULT '{}',
    backend text COLLATE "C",
    PRIMARY KEY (id),
    UNIQUE (space_id, number)
);

CREATE INDEX access_rules_principal_id ON access_rules (principal_id);
CREATE UNIQUE INDEX addresses_one_generated ON addresses (space_id) WHERE kind = 'generated';
CREATE UNIQUE INDEX addresses_one_primary ON addresses (space_id) WHERE is_primary;
CREATE INDEX addresses_space_id ON addresses (space_id);
CREATE INDEX addresses_space_id_kind ON addresses (space_id, kind);
CREATE INDEX auth_codes_address_id ON auth_codes (address_id);
CREATE INDEX auth_codes_session_id ON auth_codes (session_id);
CREATE INDEX auth_codes_space_id ON auth_codes (space_id);
CREATE INDEX changes_space_id ON changes (space_id);
CREATE INDEX changes_user_id ON changes (user_id);
CREATE INDEX connections_integration_id ON connections (integration_id);
CREATE INDEX content_sessions_address_id ON content_sessions (address_id);
CREATE INDEX content_sessions_session_id ON content_sessions (session_id);
CREATE INDEX content_sessions_space_id ON content_sessions (space_id);
CREATE INDEX deployments_bundle_id ON deployments (bundle_id);
CREATE INDEX deployments_run_id ON deployments (run_id);
CREATE INDEX deployments_space_id ON deployments (space_id);
CREATE INDEX deployments_user_id ON deployments (user_id);
CREATE INDEX deployments_version_id ON deployments (version_id);
CREATE INDEX device_codes_client_net ON device_codes (client_net, created_at);
CREATE INDEX device_codes_expires_at ON device_codes (expires_at);
CREATE INDEX device_codes_pending_prefix ON device_codes (client_prefix, created_at, expires_at) WHERE state = 'pending';
CREATE INDEX device_codes_user_id ON device_codes (user_id);
CREATE INDEX environments_private_space_id ON environments (private_space_id);
CREATE INDEX events_created_at ON events (created_at);
CREATE INDEX events_space_id ON events (space_id, id);
CREATE INDEX foreign_bundles_expires_at ON foreign_bundles (expires_at);
CREATE INDEX foreign_bundles_space_id ON foreign_bundles (space_id);
CREATE INDEX foreign_bundles_uploaded_by ON foreign_bundles (uploaded_by);
CREATE INDEX grants_integration_id ON grants (integration_id);
CREATE INDEX grants_space_id ON grants (space_id);
CREATE INDEX group_members_user_id ON group_members (user_id);
CREATE INDEX groups_source ON groups (source);
CREATE INDEX identities_user_id ON identities (user_id);
CREATE INDEX mail_counts_hour ON mail_counts (hour);
CREATE INDEX mail_outbox_next_attempt_at ON mail_outbox (next_attempt_at);
CREATE INDEX mail_outbox_run_id ON mail_outbox (run_id);
CREATE INDEX mail_outbox_space_id ON mail_outbox (space_id);
CREATE INDEX outputs_space_id ON outputs (space_id);
CREATE INDEX rebuild_spaces_space_id ON rebuild_spaces (space_id);
CREATE UNIQUE INDEX rebuilds_running ON rebuilds (state) WHERE state = 'running';
CREATE INDEX runs_requested_by ON runs (requested_by);
CREATE INDEX runs_retry_of ON runs (retry_of);
CREATE INDEX runs_space_id ON runs (space_id);
CREATE INDEX runs_space_id_variant ON runs (space_id, variant);
CREATE INDEX runs_state ON runs (state);
CREATE INDEX saml_requests_client_net ON saml_requests (client_net, created_at, expires_at);
CREATE INDEX saml_requests_client_prefix ON saml_requests (client_prefix, created_at, expires_at);
CREATE INDEX schedules_mark ON schedules (mark);
CREATE INDEX schedules_next_at ON schedules (next_at);
CREATE INDEX sessions_user_id ON sessions (user_id);
CREATE INDEX sources_follow ON sources (follow);
CREATE INDEX sources_integration_id ON sources (integration_id);
CREATE INDEX sources_set_by ON sources (set_by);
CREATE INDEX space_integrations_integration_id ON space_integrations (integration_id);
CREATE INDEX spaces_backend ON spaces (backend);
CREATE UNIQUE INDEX spaces_external_id ON spaces (external_id);
CREATE UNIQUE INDEX spaces_owner_external_name ON spaces (owner_id, external_name) WHERE external_name IS NOT NULL AND external_name <> '';
CREATE INDEX spaces_owner_id ON spaces (owner_id);
CREATE INDEX stray_units_space_id ON stray_units (space_id);
CREATE INDEX tokens_user_id ON tokens (user_id);
CREATE UNIQUE INDEX users_number ON users (number);
CREATE INDEX variant_outputs_output_id ON variant_outputs (output_id);
CREATE INDEX versions_bundle_id ON versions (bundle_id);
CREATE INDEX versions_environment_id ON versions (environment_id);

ALTER TABLE access_rules ADD FOREIGN KEY (space_id) REFERENCES spaces (id)
    DEFERRABLE INITIALLY IMMEDIATE;
ALTER TABLE addresses ADD FOREIGN KEY (space_id) REFERENCES spaces (id)
    DEFERRABLE INITIALLY IMMEDIATE;
ALTER TABLE auth_codes ADD FOREIGN KEY (address_id) REFERENCES addresses (id)
    DEFERRABLE INITIALLY IMMEDIATE;
ALTER TABLE auth_codes ADD FOREIGN KEY (space_id) REFERENCES spaces (id)
    DEFERRABLE INITIALLY IMMEDIATE;
ALTER TABLE auth_codes ADD FOREIGN KEY (session_id) REFERENCES sessions (id)
    DEFERRABLE INITIALLY IMMEDIATE;
ALTER TABLE bundles ADD FOREIGN KEY (space_id) REFERENCES spaces (id)
    DEFERRABLE INITIALLY IMMEDIATE;
ALTER TABLE changes ADD FOREIGN KEY (user_id) REFERENCES users (id)
    DEFERRABLE INITIALLY IMMEDIATE;
ALTER TABLE changes ADD FOREIGN KEY (space_id) REFERENCES spaces (id)
    DEFERRABLE INITIALLY IMMEDIATE;
ALTER TABLE connections ADD FOREIGN KEY (integration_id) REFERENCES integrations (id)
    DEFERRABLE INITIALLY IMMEDIATE;
ALTER TABLE connections ADD FOREIGN KEY (user_id) REFERENCES users (id)
    DEFERRABLE INITIALLY IMMEDIATE;
ALTER TABLE content_sessions ADD FOREIGN KEY (address_id) REFERENCES addresses (id)
    DEFERRABLE INITIALLY IMMEDIATE;
ALTER TABLE content_sessions ADD FOREIGN KEY (space_id) REFERENCES spaces (id)
    DEFERRABLE INITIALLY IMMEDIATE;
ALTER TABLE content_sessions ADD FOREIGN KEY (session_id) REFERENCES sessions (id)
    DEFERRABLE INITIALLY IMMEDIATE;
ALTER TABLE deployments ADD FOREIGN KEY (run_id) REFERENCES runs (id)
    DEFERRABLE INITIALLY IMMEDIATE;
ALTER TABLE deployments ADD FOREIGN KEY (version_id) REFERENCES versions (id)
    DEFERRABLE INITIALLY IMMEDIATE;
ALTER TABLE deployments ADD FOREIGN KEY (user_id) REFERENCES users (id)
    DEFERRABLE INITIALLY IMMEDIATE;
ALTER TABLE deployments ADD FOREIGN KEY (bundle_id) REFERENCES bundles (id)
    DEFERRABLE INITIALLY IMMEDIATE;
ALTER TABLE deployments ADD FOREIGN KEY (space_id) REFERENCES spaces (id)
    DEFERRABLE INITIALLY IMMEDIATE;
ALTER TABLE device_codes ADD FOREIGN KEY (user_id) REFERENCES users (id)
    DEFERRABLE INITIALLY IMMEDIATE;
ALTER TABLE environments ADD FOREIGN KEY (private_space_id) REFERENCES spaces (id)
    DEFERRABLE INITIALLY IMMEDIATE;
ALTER TABLE foreign_bundles ADD FOREIGN KEY (uploaded_by) REFERENCES users (id)
    DEFERRABLE INITIALLY IMMEDIATE;
ALTER TABLE foreign_bundles ADD FOREIGN KEY (space_id) REFERENCES spaces (id)
    DEFERRABLE INITIALLY IMMEDIATE;
ALTER TABLE grants ADD FOREIGN KEY (integration_id) REFERENCES integrations (id)
    DEFERRABLE INITIALLY IMMEDIATE;
ALTER TABLE grants ADD FOREIGN KEY (space_id) REFERENCES spaces (id)
    DEFERRABLE INITIALLY IMMEDIATE;
ALTER TABLE grants ADD FOREIGN KEY (user_id) REFERENCES users (id)
    DEFERRABLE INITIALLY IMMEDIATE;
ALTER TABLE group_members ADD FOREIGN KEY (user_id) REFERENCES users (id)
    DEFERRABLE INITIALLY IMMEDIATE;
ALTER TABLE group_members ADD FOREIGN KEY (group_id) REFERENCES groups (id)
    DEFERRABLE INITIALLY IMMEDIATE;
ALTER TABLE identities ADD FOREIGN KEY (user_id) REFERENCES users (id)
    DEFERRABLE INITIALLY IMMEDIATE;
ALTER TABLE mail_outbox ADD FOREIGN KEY (space_id) REFERENCES spaces (id)
    DEFERRABLE INITIALLY IMMEDIATE;
ALTER TABLE outputs ADD FOREIGN KEY (run_id) REFERENCES runs (id)
    DEFERRABLE INITIALLY IMMEDIATE;
ALTER TABLE outputs ADD FOREIGN KEY (space_id) REFERENCES spaces (id)
    DEFERRABLE INITIALLY IMMEDIATE;
ALTER TABLE rebuild_spaces ADD FOREIGN KEY (deployment_id) REFERENCES deployments (id)
    DEFERRABLE INITIALLY IMMEDIATE;
ALTER TABLE rebuild_spaces ADD FOREIGN KEY (space_id) REFERENCES spaces (id)
    DEFERRABLE INITIALLY IMMEDIATE;
ALTER TABLE rebuild_spaces ADD FOREIGN KEY (rebuild_id) REFERENCES rebuilds (id)
    DEFERRABLE INITIALLY IMMEDIATE;
ALTER TABLE runs ADD FOREIGN KEY (requested_by) REFERENCES users (id)
    DEFERRABLE INITIALLY IMMEDIATE;
ALTER TABLE runs ADD FOREIGN KEY (retry_of) REFERENCES runs (id)
    DEFERRABLE INITIALLY IMMEDIATE;
ALTER TABLE runs ADD FOREIGN KEY (space_id) REFERENCES spaces (id)
    DEFERRABLE INITIALLY IMMEDIATE;
ALTER TABLE schedules ADD FOREIGN KEY (space_id) REFERENCES spaces (id)
    DEFERRABLE INITIALLY IMMEDIATE;
ALTER TABLE secrets ADD FOREIGN KEY (space_id) REFERENCES spaces (id)
    DEFERRABLE INITIALLY IMMEDIATE;
ALTER TABLE sessions ADD FOREIGN KEY (user_id) REFERENCES users (id)
    DEFERRABLE INITIALLY IMMEDIATE;
ALTER TABLE sources ADD FOREIGN KEY (set_by) REFERENCES users (id)
    DEFERRABLE INITIALLY IMMEDIATE;
ALTER TABLE sources ADD FOREIGN KEY (integration_id) REFERENCES integrations (id)
    DEFERRABLE INITIALLY IMMEDIATE;
ALTER TABLE sources ADD FOREIGN KEY (space_id) REFERENCES spaces (id)
    DEFERRABLE INITIALLY IMMEDIATE;
ALTER TABLE space_hub ADD FOREIGN KEY (space_id) REFERENCES spaces (id)
    DEFERRABLE INITIALLY IMMEDIATE;
ALTER TABLE space_integrations ADD FOREIGN KEY (integration_id) REFERENCES integrations (id)
    DEFERRABLE INITIALLY IMMEDIATE;
ALTER TABLE space_integrations ADD FOREIGN KEY (space_id) REFERENCES spaces (id)
    DEFERRABLE INITIALLY IMMEDIATE;
ALTER TABLE space_mail ADD FOREIGN KEY (space_id) REFERENCES spaces (id)
    DEFERRABLE INITIALLY IMMEDIATE;
ALTER TABLE spaces ADD FOREIGN KEY (owner_id) REFERENCES users (id)
    DEFERRABLE INITIALLY IMMEDIATE;
ALTER TABLE tokens ADD FOREIGN KEY (user_id) REFERENCES users (id)
    DEFERRABLE INITIALLY IMMEDIATE;
ALTER TABLE variant_outputs ADD FOREIGN KEY (output_id) REFERENCES outputs (id)
    DEFERRABLE INITIALLY IMMEDIATE;
ALTER TABLE variant_outputs ADD FOREIGN KEY (space_id) REFERENCES spaces (id)
    DEFERRABLE INITIALLY IMMEDIATE;
ALTER TABLE variants_gone ADD FOREIGN KEY (space_id) REFERENCES spaces (id)
    DEFERRABLE INITIALLY IMMEDIATE;
ALTER TABLE versions ADD FOREIGN KEY (environment_id) REFERENCES environments (id)
    DEFERRABLE INITIALLY IMMEDIATE;
ALTER TABLE versions ADD FOREIGN KEY (bundle_id) REFERENCES bundles (id)
    DEFERRABLE INITIALLY IMMEDIATE;
ALTER TABLE versions ADD FOREIGN KEY (space_id) REFERENCES spaces (id)
    DEFERRABLE INITIALLY IMMEDIATE;

-- Migration 13: the hashes of tokens of Posit Connect's form that are
-- deleted are kept.
CREATE FUNCTION tokens_retire_connect() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path FROM CURRENT
AS $$
BEGIN
    INSERT INTO retired_connect_keys (hash) VALUES (OLD.hash)
        ON CONFLICT (hash) DO NOTHING;
    RETURN OLD;
END
$$;
CREATE TRIGGER tokens_retire_connect AFTER DELETE ON tokens
    FOR EACH ROW WHEN (OLD.form = 'connect')
    EXECUTE FUNCTION tokens_retire_connect();

-- The counters, at their first value (migrations 12 and 13).
INSERT INTO external_ids ("only", last) VALUES (1, 0);
INSERT INTO user_numbers (last) VALUES (0);
