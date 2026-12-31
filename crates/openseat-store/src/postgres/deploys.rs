//! `bundles`, `deployments`, `changes` and `versions`.

use super::environments::LOCK_ENVIRONMENT;
use super::spaces::LOCK_SPACE;
use super::tx::{End, Tx, TxResult};
use super::{PgStore, corrupt, get, parsed, parsed_opt, repeated_insert, sql, unmatched, word};
use crate::model::{
    Bundle, Change, ChangeKind, ChangeState, Deployment, DeploymentEnd, DeploymentState, Millis,
    NotifyFacts, ServedTree, ServesUploaded, Version, brings_checked_upload,
};
use crate::notify_body::{deployment_ended, text, wants_deployment};
use crate::repo::{DeploymentRepo, StoreError, StoreResult};
use openseat_types::Fault;
use openseat_types::api::deployments::DeploymentTrigger;
use openseat_types::api::hooks::{NotifyCap, NotifyEvent};
use openseat_types::id::{BundleId, ChangeId, DeploymentId, SpaceId, VersionId};
use openseat_types::params::ParamDecls;
use openseat_types::plan::VersionPlan;
use openseat_types::settings::SpaceSettings;
use sqlx::postgres::PgRow;

/// The version deleted (kind P).
pub(crate) const LOCK_VERSION_TO_DELETE: &str = "SELECT 1 FROM versions WHERE id = $1 FOR UPDATE";

/// The spaces with their active version, by name, where the text of its plan
/// has the word of an uploaded program: the plan itself is read to be sure.
const SERVING_UPLOADED: &str = "SELECT spaces.id AS space_id, spaces.name AS space,
        versions.id AS version_id, versions.number, versions.created_at, versions.plan
    FROM spaces JOIN versions ON versions.id = spaces.active_version_id
    WHERE versions.plan LIKE '%prebuilt_binary%' ORDER BY spaces.name";

/// The tree is the one [`crate::model::EnvironmentClaim::served_name`]
/// gives.
const SERVED_TREES: &str = "SELECT spaces.name AS space, versions.backend,
        COALESCE(claims.proved_tree, claims.tree, environments.key) AS tree
    FROM spaces JOIN versions ON versions.id = spaces.active_version_id
    JOIN environments ON environments.id = versions.environment_id
    LEFT JOIN environment_claims claims ON claims.environment_id = environments.id
    ORDER BY spaces.name";

const BUNDLE: &str = "SELECT * FROM bundles WHERE id = $1";
const DEPLOYMENT: &str = "SELECT * FROM deployments WHERE id = $1";
const CHANGE: &str = "SELECT * FROM changes WHERE id = $1";
const VERSION: &str = "SELECT * FROM versions WHERE id = $1";

/// Whether the space has a deployment that is not over: one in a state
/// for which [`DeploymentState::is_terminal`] does not hold.
pub(super) const DEPLOYMENT_BUSY: &str = "SELECT EXISTS (SELECT 1 FROM deployments
        WHERE space_id = $1 AND state NOT IN ('succeeded', 'failed', 'cancelled')) AS busy";

pub(crate) fn fault_text(fault: Fault) -> &'static str {
    match fault {
        Fault::Caller => "caller",
        Fault::Bundle => "bundle",
        Fault::Operator => "operator",
        Fault::Hub => "hub",
    }
}

fn fault_from(row: &PgRow) -> StoreResult<Option<Fault>> {
    let text: Option<String> = get(row, "fault")?;
    text.map(|text| match text.as_str() {
        "caller" => Ok(Fault::Caller),
        "bundle" => Ok(Fault::Bundle),
        "operator" => Ok(Fault::Operator),
        "hub" => Ok(Fault::Hub),
        _ => Err(corrupt("fault")),
    })
    .transpose()
}

fn bundle_from(row: &PgRow) -> StoreResult<Bundle> {
    Ok(Bundle {
        id: parsed(row, "id")?,
        created_at: get(row, "created_at")?,
        space_id: parsed(row, "space_id")?,
        content_hash: get(row, "content_hash")?,
        size: get(row, "size")?,
        file_count: get(row, "file_count")?,
    })
}

pub(super) fn deployment_from(row: &PgRow) -> StoreResult<Deployment> {
    Ok(Deployment {
        id: parsed(row, "id")?,
        created_at: get(row, "created_at")?,
        updated_at: get(row, "updated_at")?,
        revision: get(row, "revision")?,
        space_id: parsed(row, "space_id")?,
        bundle_id: parsed_opt(row, "bundle_id")?,
        foreign_bundle_id: parsed_opt(row, "foreign_bundle_id")?,
        keep_settings: get(row, "keep_settings")?,
        user_id: parsed(row, "user_id")?,
        state: word(row, "state", DeploymentState::parse)?,
        error_code: parsed_opt(row, "error_code")?,
        fault: fault_from(row)?,
        version_id: parsed_opt(row, "version_id")?,
        finished_at: get(row, "finished_at")?,
        node_id: get(row, "node_id")?,
        run_id: parsed_opt(row, "run_id")?,
        source: super::integrations::deployment_source_from(row)?,
        trigger: word(row, "trigger", DeploymentTrigger::parse)?,
    })
}

fn change_from(row: &PgRow) -> StoreResult<Change> {
    Ok(Change {
        id: parsed(row, "id")?,
        created_at: get(row, "created_at")?,
        updated_at: get(row, "updated_at")?,
        revision: get(row, "revision")?,
        space_id: parsed(row, "space_id")?,
        user_id: parsed(row, "user_id")?,
        kind: word(row, "kind", ChangeKind::parse)?,
        state: word(row, "state", ChangeState::parse)?,
        error_code: parsed_opt(row, "error_code")?,
        finished_at: get(row, "finished_at")?,
        note: get(row, "note")?,
    })
}

/// Reads a JSON column of a version. One this release cannot read (the
/// next release wrote it) does not fail the row: the stand-in is returned
/// and the first such column is named in `mark`.
fn lenient<T: serde::de::DeserializeOwned>(
    row: &PgRow,
    column: &'static str,
    stand_in: fn() -> T,
    mark: &mut Option<&'static str>,
) -> StoreResult<T> {
    let text: String = get(row, column)?;
    match serde_json::from_str(&text) {
        Ok(value) => Ok(value),
        Err(_) => {
            mark.get_or_insert(column);
            Ok(stand_in())
        }
    }
}

fn version_from(row: &PgRow) -> StoreResult<Version> {
    let plan_version: i64 = get(row, "plan_version")?;
    let mut not_understood = None;
    Ok(Version {
        id: parsed(row, "id")?,
        created_at: get(row, "created_at")?,
        space_id: parsed(row, "space_id")?,
        bundle_id: parsed(row, "bundle_id")?,
        number: get(row, "number")?,
        plan: lenient(row, "plan", VersionPlan::placeholder, &mut not_understood)?,
        plan_version: u32::try_from(plan_version).map_err(|_| corrupt("plan_version"))?,
        definition_version: get(row, "definition_version")?,
        environment_id: parsed_opt(row, "environment_id")?,
        interpreter_version: get(row, "interpreter_version")?,
        interpreter_path: get(row, "interpreter_path")?,
        settings: lenient(row, "settings", SpaceSettings::default, &mut not_understood)?,
        params: lenient(row, "params", ParamDecls::default, &mut not_understood)?,
        backend: get(row, "backend")?,
        image_id: get(row, "image_id")?,
        not_understood,
    })
}

fn served_tree_from(row: &PgRow) -> StoreResult<ServedTree> {
    Ok(ServedTree {
        space: parsed(row, "space")?,
        backend: get(row, "backend")?,
        tree: get(row, "tree")?,
    })
}

/// The space and its active version, when that brings an uploaded program
/// that a Hub checked. A plan that this release cannot read brings none.
fn serves_uploaded_from(row: &PgRow) -> StoreResult<Option<ServesUploaded>> {
    let text: String = get(row, "plan")?;
    let Some(plan) = serde_json::from_str(&text)
        .ok()
        .filter(brings_checked_upload)
    else {
        return Ok(None);
    };
    Ok(Some(ServesUploaded {
        space_id: parsed(row, "space_id")?,
        space: parsed(row, "space")?,
        version_id: parsed(row, "version_id")?,
        number: get(row, "number")?,
        created_at: get(row, "created_at")?,
        plan,
    }))
}

pub(super) fn busy_from(row: &PgRow) -> StoreResult<bool> {
    get(row, "busy")
}

fn text_from(row: &PgRow) -> StoreResult<String> {
    get(row, 0)
}

/// The proof of a deployment that succeeded (C149, C150): in the caller's
/// transaction, which has written the end and holds the environment's lock.
async fn prove_in(
    tx: &mut Tx<'_>,
    deployment: &Deployment,
    proves: &crate::model::Proves<'_>,
) -> TxResult<()> {
    if deployment.state == DeploymentState::Succeeded {
        let environment = proves.environment.to_string();
        let claim: Option<(Option<String>, Option<String>)> = tx
            .optional(
                sql("SELECT tree, proved_tree FROM environment_claims
                     WHERE environment_id = $1 FOR UPDATE")
                .bind(environment.clone()),
                |row| Ok((get(row, "tree")?, get(row, "proved_tree")?)),
            )
            .await?;
        // A proof never goes back: a deployment that ends after a
        // newer tree was proved writes its end alone (C150(1)).
        if let Some((current, proved)) = claim
            && proves.proves_now(current.as_deref(), proved.as_deref())
        {
            tx.execute(
                sql("UPDATE environment_claims SET proved_tree = $2
                     WHERE environment_id = $1")
                .bind(environment.clone())
                .bind(proves.tree),
            )
            .await?;
            if let Some(before) = proved {
                // The tree that stops being the proved one counts
                // its grace from now, not from the rebuild that
                // made it old (C150(3)).
                if current.as_deref() != Some(before.as_str()) {
                    tx.execute(
                        sql("INSERT INTO old_trees (name, environment_id, became_old_at)
                             VALUES ($1, $2, $3)
                             ON CONFLICT (name) DO UPDATE
                             SET became_old_at = EXCLUDED.became_old_at")
                        .bind(before)
                        .bind(environment.clone())
                        .bind(deployment.updated_at),
                    )
                    .await?;
                }
                // The other spaces that use the environment follow
                // the new tree; a space with a deployment under
                // way is not raised, its candidate was numbered
                // with the old minimum (C150(5)).
                tx.execute(
                    sql("UPDATE space_placement
                         SET wanted = wanted + 1, revision = revision + 1
                         WHERE space_id <> $2
                           AND space_id IN (SELECT space_id FROM versions
                                            WHERE environment_id = $1)
                           AND NOT EXISTS (SELECT 1 FROM deployments d
                                           WHERE d.space_id = space_placement.space_id
                                             AND d.state NOT IN
                                                 ('succeeded', 'failed', 'cancelled'))")
                    .bind(environment.clone())
                    .bind(deployment.space_id.to_string()),
                )
                .await?;
            }
        }
    }
    Ok(())
}

/// The notification of a deployment's end (C14): written, in the
/// transaction of the end, for a deployment that succeeded or failed and
/// that the space's notification wants. The caps are counted without a
/// lock of the space, as the mail outbox's are (webhooks, §10).
pub(super) async fn notify_in(
    tx: &mut Tx<'_>,
    stored: &Deployment,
    facts: &NotifyFacts,
    once: bool,
) -> TxResult<Vec<(SpaceId, NotifyCap)>> {
    if !matches!(
        stored.state,
        DeploymentState::Succeeded | DeploymentState::Failed
    ) {
        return Ok(Vec::new());
    }
    // The end is marked as told, in this transaction. A sweep's end is told
    // by whoever writes its log, and only if no one marked it before: the one
    // conditional statement says so, whoever else is writing the same end (a
    // second writer waits for the row, and then finds the mark).
    let marked = tx
        .execute(
            sql(if once {
                "UPDATE deployments SET notify_written = 1 WHERE id = $1 AND notify_written = 0"
            } else {
                "UPDATE deployments SET notify_written = 1 WHERE id = $1"
            })
            .bind(stored.id.to_string()),
        )
        .await?;
    if once && marked == 0 {
        return Ok(Vec::new());
    }
    // The number of the version the deployment made, kept with the body.
    let version: Option<i64> = match stored.version_id {
        Some(version) => {
            tx.optional(
                sql("SELECT number FROM versions WHERE id = $1").bind(version.to_string()),
                |row| get::<i64, _>(row, "number"),
            )
            .await?
        }
        None => None,
    };
    let enqueued = super::notify::enqueue_made_in(
        tx,
        stored.space_id,
        NotifyEvent::DeploymentEnded.as_str(),
        stored.finished_at.unwrap_or(stored.updated_at),
        &facts.caps,
        |notify, delivery| {
            wants_deployment(notify.on, stored.state)
                .then(|| text(&deployment_ended(delivery, facts, stored, version)))
        },
    )
    .await?;
    Ok(enqueued.dropped)
}

/// The compare-and-set of a deployment's end: the row as stored, or the
/// refusal that says why it was not written.
async fn end_row(
    tx: &mut Tx<'_>,
    deployment: &Deployment,
    expected: DeploymentState,
) -> TxResult<Deployment> {
    let written = tx
        .optional(
            sql(
                "UPDATE deployments SET updated_at = $1, revision = revision + 1,
                    state = $2, error_code = $3, fault = $4, version_id = $5,
                    finished_at = $6, bundle_id = $7
                 WHERE id = $8 AND revision = $9 AND state = $10
                 RETURNING *",
            )
            .bind(deployment.updated_at)
            .bind(deployment.state.as_str())
            .bind(deployment.error_code.map(|c| c.as_str()))
            .bind(deployment.fault.map(fault_text))
            .bind(deployment.version_id.map(|v| v.to_string()))
            .bind(deployment.finished_at)
            .bind(deployment.bundle_id.map(|b| b.to_string()))
            .bind(deployment.id.to_string())
            .bind(deployment.revision)
            .bind(expected.as_str()),
            deployment_from,
        )
        .await?;
    match written {
        Some(written) => Ok(written),
        None => {
            let stored = tx
                .optional(
                    sql(DEPLOYMENT).bind(deployment.id.to_string()),
                    deployment_from,
                )
                .await?;
            Err(unmatched(stored).into())
        }
    }
}

/// What [`DeploymentRepo::migration_succeeded`] reads.
const MIGRATION_SUCCEEDED: &str =
    "SELECT EXISTS (SELECT 1 FROM spaces WHERE active_version_id = $1)
    OR EXISTS (SELECT 1 FROM deployments WHERE version_id = $1 AND state = 'succeeded')
    OR EXISTS (SELECT 1 FROM runs
               WHERE space_id = (SELECT space_id FROM versions WHERE id = $1)
                 AND version_id = $1 AND trigger = 'migrate' AND state = 'succeeded')
    AS migrated";

impl DeploymentRepo for PgStore {
    async fn insert_bundle(&self, bundle: &Bundle) -> StoreResult<()> {
        let space = bundle.space_id.to_string();
        with_retry!(self, "insert_bundle", |tx| {
            tx.guard_known(sql(LOCK_SPACE).bind(&space)).await?;
            let changed = tx
                .execute(
                    sql(
                        "INSERT INTO bundles (id, created_at, space_id, content_hash, size,
                            file_count)
                         VALUES ($1, $2, $3, $4, $5, $6)
                         ON CONFLICT (id) DO NOTHING",
                    )
                    .bind(bundle.id.to_string())
                    .bind(bundle.created_at)
                    .bind(bundle.space_id.to_string())
                    .bind(&bundle.content_hash)
                    .bind(bundle.size)
                    .bind(bundle.file_count),
                )
                .await?;
            if changed == 0 {
                let stored = tx
                    .optional(sql(BUNDLE).bind(bundle.id.to_string()), bundle_from)
                    .await?;
                return Ok(End::Rollback(repeated_insert(stored, bundle)));
            }
            Ok(End::Commit(Ok(())))
        })?
    }

    async fn bundle(&self, id: BundleId) -> StoreResult<Option<Bundle>> {
        self.fetch_opt(sql(BUNDLE).bind(id.to_string()), bundle_from)
            .await
    }

    async fn bundle_by_hash(
        &self,
        space: SpaceId,
        content_hash: &str,
    ) -> StoreResult<Option<Bundle>> {
        self.fetch_opt(
            sql("SELECT * FROM bundles WHERE space_id = $1 AND content_hash = $2")
                .bind(space.to_string())
                .bind(content_hash),
            bundle_from,
        )
        .await
    }

    async fn list_bundles(&self, space: SpaceId) -> StoreResult<Vec<Bundle>> {
        self.fetch_list(
            sql("SELECT * FROM bundles WHERE space_id = $1 ORDER BY id DESC")
                .bind(space.to_string()),
            bundle_from,
        )
        .await
    }

    async fn delete_bundle(&self, id: BundleId) -> StoreResult<()> {
        with_retry!(self, "delete_bundle", |tx| {
            tx.execute(sql("DELETE FROM bundles WHERE id = $1").bind(id.to_string()))
                .await?;
            Ok(End::Commit(()))
        })
    }

    async fn lock_space(&self, deployment: &Deployment) -> StoreResult<()> {
        let space = deployment.space_id.to_string();
        with_retry!(self, "lock_space", |tx| {
            // Of two deployments at once, the second waits here and then
            // sees the first (CR-1: a `NOT EXISTS` alone let both in).
            tx.guard_known(sql(LOCK_SPACE).bind(&space)).await?;
            let stored = tx
                .optional(
                    sql(DEPLOYMENT).bind(deployment.id.to_string()),
                    deployment_from,
                )
                .await?;
            if stored.is_some() {
                // A repeat, if it is the same deployment.
                return Ok(End::Rollback(repeated_insert(stored, deployment)));
            }
            let busy = tx.one(sql(DEPLOYMENT_BUSY).bind(&space), busy_from).await?;
            if busy {
                return Err(StoreError::InProgress.into());
            }
            // A deployment that following started is stored only while the
            // space still follows its source with the deployment's user and
            // has this commit as the one tried and not given up.
            if deployment.trigger == DeploymentTrigger::Follow {
                let source = deployment.source.as_ref();
                let follows = tx
                    .one(
                        sql("SELECT EXISTS (SELECT 1 FROM sources
                             WHERE space_id = $1 AND follow = true AND set_by = $2
                                AND tried_commit = $3 AND tried_given_up = false
                                AND repository = $4 AND ref = $5) AS follows")
                        .bind(&space)
                        .bind(deployment.user_id.to_string())
                        .bind(source.map(|s| s.commit.clone()))
                        .bind(source.map(|s| s.repository.clone()))
                        .bind(source.map(|s| s.git_ref.clone())),
                        |r| get::<bool, _>(r, "follows"),
                    )
                    .await?;
                if !follows {
                    return Err(StoreError::Conflict.into());
                }
            }
            let inserted = tx
                .execute(
                    sql(
                        "INSERT INTO deployments (id, created_at, updated_at, revision, space_id,
                        bundle_id, user_id, state, error_code, fault, version_id, finished_at,
                        node_id, source_repository, source_ref, source_commit, trigger,
                        foreign_bundle_id, keep_settings)
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15,
                        $16, $17, $18, $19)
                     ON CONFLICT (id) DO NOTHING",
                    )
                    .bind(deployment.id.to_string())
                    .bind(deployment.created_at)
                    .bind(deployment.updated_at)
                    .bind(deployment.revision)
                    .bind(&space)
                    .bind(deployment.bundle_id.map(|b| b.to_string()))
                    .bind(deployment.user_id.to_string())
                    .bind(deployment.state.as_str())
                    .bind(deployment.error_code.map(|c| c.as_str()))
                    .bind(deployment.fault.map(fault_text))
                    .bind(deployment.version_id.map(|v| v.to_string()))
                    .bind(deployment.finished_at)
                    .bind(&deployment.node_id)
                    .bind(deployment.source.as_ref().map(|s| s.repository.clone()))
                    .bind(deployment.source.as_ref().map(|s| s.git_ref.clone()))
                    .bind(deployment.source.as_ref().map(|s| s.commit.clone()))
                    .bind(deployment.trigger.as_str())
                    .bind(deployment.foreign_bundle_id.map(|b| b.to_string()))
                    .bind(deployment.keep_settings),
                )
                .await?;
            if inserted == 0 {
                // The same id stored meanwhile under another space's guard
                // (B2-4 of the review of 5.1-B2): read back, as SQLite does,
                // rather than answer a refused key.
                let stored = tx
                    .optional(
                        sql(DEPLOYMENT).bind(deployment.id.to_string()),
                        deployment_from,
                    )
                    .await?;
                return Ok(End::Rollback(repeated_insert(stored, deployment)));
            }
            Ok(End::Commit(Ok(())))
        })?
    }

    async fn deployment(&self, id: DeploymentId) -> StoreResult<Option<Deployment>> {
        self.fetch_opt(sql(DEPLOYMENT).bind(id.to_string()), deployment_from)
            .await
    }

    async fn list_deployments(
        &self,
        space: SpaceId,
        before: Option<DeploymentId>,
        limit: u32,
    ) -> StoreResult<Vec<Deployment>> {
        // Ids are UUIDv7 in their canonical text, so their order as text is
        // their order in time.
        self.fetch_list(
            sql("SELECT * FROM deployments
                 WHERE space_id = $1 AND ($2::text IS NULL OR id < $2)
                 ORDER BY id DESC LIMIT $3")
            .bind(space.to_string())
            .bind(before.map(|b| b.to_string()))
            .bind(i64::from(limit)),
            deployment_from,
        )
        .await
    }

    async fn list_unfinished_deployments(&self) -> StoreResult<Vec<Deployment>> {
        self.fetch_list(
            sql("SELECT * FROM deployments
                 WHERE state NOT IN ('succeeded', 'failed', 'cancelled') ORDER BY id"),
            deployment_from,
        )
        .await
    }

    async fn interrupted_deployments_of(
        &self,
        node: &crate::model::NodeId,
    ) -> StoreResult<Vec<Deployment>> {
        self.fetch_list(
            sql("SELECT * FROM deployments
                 WHERE node_id = $1 AND state = 'failed' AND error_code = $2 ORDER BY id")
            .bind(node.as_str().to_owned())
            .bind(openseat_types::ErrorCode::DeployInterrupted.as_str()),
            deployment_from,
        )
        .await
    }

    async fn update_deployment(
        &self,
        deployment: &Deployment,
        expected: DeploymentState,
    ) -> StoreResult<Deployment> {
        with_retry!(self, "update_deployment", |tx| {
            // The row written comes back: the columns this update does not
            // write stay as stored.
            let written = tx
                .optional(
                    sql(
                        "UPDATE deployments SET updated_at = $1, revision = revision + 1,
                            state = $2, error_code = $3, fault = $4, version_id = $5,
                            finished_at = $6, bundle_id = $7
                         WHERE id = $8 AND revision = $9 AND state = $10
                         RETURNING *",
                    )
                    .bind(deployment.updated_at)
                    .bind(deployment.state.as_str())
                    .bind(deployment.error_code.map(|c| c.as_str()))
                    .bind(deployment.fault.map(fault_text))
                    .bind(deployment.version_id.map(|v| v.to_string()))
                    .bind(deployment.finished_at)
                    .bind(deployment.bundle_id.map(|b| b.to_string()))
                    .bind(deployment.id.to_string())
                    .bind(deployment.revision)
                    .bind(expected.as_str()),
                    deployment_from,
                )
                .await?;
            match written {
                Some(written) => Ok(End::Commit(written)),
                None => {
                    let stored = tx
                        .optional(
                            sql(DEPLOYMENT).bind(deployment.id.to_string()),
                            deployment_from,
                        )
                        .await?;
                    Err(unmatched(stored).into())
                }
            }
        })
    }

    async fn update_deployment_proving(
        &self,
        deployment: &Deployment,
        expected: DeploymentState,
        proves: &crate::model::Proves<'_>,
    ) -> StoreResult<Deployment> {
        with_retry!(self, "update_deployment_proving", |tx| {
            // The environment's lock first, as the claims' methods take it:
            // this call reads the claims row and decides on it. There is no
            // cycle with `insert_version`, which holds a space row and needs
            // a key-share lock on the environment: this call takes no space
            // row, so nothing it holds is waited for by a holder of a space
            // row. Two proofs that overlap can meet on the `space_placement`
            // rows they raise; the database then ends one with 40P01 and the
            // call is tried again.
            tx.guard_row(sql(LOCK_ENVIRONMENT).bind(proves.environment.to_string()))
                .await?;
            let written = tx
                .optional(
                    sql(
                        "UPDATE deployments SET updated_at = $1, revision = revision + 1,
                            state = $2, error_code = $3, fault = $4, version_id = $5,
                            finished_at = $6, bundle_id = $7
                         WHERE id = $8 AND revision = $9 AND state = $10
                         RETURNING *",
                    )
                    .bind(deployment.updated_at)
                    .bind(deployment.state.as_str())
                    .bind(deployment.error_code.map(|c| c.as_str()))
                    .bind(deployment.fault.map(fault_text))
                    .bind(deployment.version_id.map(|v| v.to_string()))
                    .bind(deployment.finished_at)
                    .bind(deployment.bundle_id.map(|b| b.to_string()))
                    .bind(deployment.id.to_string())
                    .bind(deployment.revision)
                    .bind(expected.as_str()),
                    deployment_from,
                )
                .await?;
            let Some(written) = written else {
                let stored = tx
                    .optional(
                        sql(DEPLOYMENT).bind(deployment.id.to_string()),
                        deployment_from,
                    )
                    .await?;
                return Err(unmatched(stored).into());
            };
            prove_in(tx, deployment, proves).await?;
            Ok(End::Commit(written))
        })
    }

    async fn end_deployment(
        &self,
        deployment: &Deployment,
        expected: DeploymentState,
        notify: &NotifyFacts,
    ) -> StoreResult<DeploymentEnd> {
        with_retry!(self, "end_deployment", |tx| {
            let end = end_row(tx, deployment, expected).await?;
            let notify_dropped = notify_in(tx, &end, notify, false).await?;
            Ok(End::Commit(DeploymentEnd {
                deployment: end,
                notify_dropped,
            }))
        })
    }

    async fn end_deployment_proving(
        &self,
        deployment: &Deployment,
        expected: DeploymentState,
        proves: &crate::model::Proves<'_>,
        notify: &NotifyFacts,
    ) -> StoreResult<DeploymentEnd> {
        with_retry!(self, "end_deployment_proving", |tx| {
            // The environment's lock first, as `update_deployment_proving`
            // takes it.
            tx.guard_row(sql(LOCK_ENVIRONMENT).bind(proves.environment.to_string()))
                .await?;
            let end = end_row(tx, deployment, expected).await?;
            prove_in(tx, deployment, proves).await?;
            let notify_dropped = notify_in(tx, &end, notify, false).await?;
            Ok(End::Commit(DeploymentEnd {
                deployment: end,
                notify_dropped,
            }))
        })
    }

    async fn insert_change(&self, change: &Change) -> StoreResult<()> {
        let space = change.space_id.to_string();
        with_retry!(self, "insert_change", |tx| {
            // A move of the space to another owner asks for its changes
            // under the same lock.
            tx.guard_known(sql(super::spaces::LOCK_SPACE).bind(&space))
                .await?;
            let changed = tx
                .execute(
                    sql(
                        "INSERT INTO changes (id, created_at, updated_at, revision, space_id,
                            user_id, kind, state, error_code, finished_at, note)
                         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)
                         ON CONFLICT (id) DO NOTHING",
                    )
                    .bind(change.id.to_string())
                    .bind(change.created_at)
                    .bind(change.updated_at)
                    .bind(change.revision)
                    .bind(change.space_id.to_string())
                    .bind(change.user_id.to_string())
                    .bind(change.kind.as_str())
                    .bind(change.state.as_str())
                    .bind(change.error_code.map(|c| c.as_str()))
                    .bind(change.finished_at)
                    .bind(change.note.as_deref()),
                )
                .await?;
            if changed == 0 {
                let stored = tx
                    .optional(sql(CHANGE).bind(change.id.to_string()), change_from)
                    .await?;
                return Ok(End::Rollback(repeated_insert(stored, change)));
            }
            Ok(End::Commit(Ok(())))
        })?
    }

    async fn change(&self, id: ChangeId) -> StoreResult<Option<Change>> {
        self.fetch_opt(sql(CHANGE).bind(id.to_string()), change_from)
            .await
    }

    async fn list_changes(
        &self,
        space: SpaceId,
        before: Option<ChangeId>,
        limit: u32,
    ) -> StoreResult<Vec<Change>> {
        self.fetch_list(
            sql("SELECT * FROM changes
                 WHERE space_id = $1 AND ($2::text IS NULL OR id < $2)
                 ORDER BY id DESC LIMIT $3")
            .bind(space.to_string())
            .bind(before.map(|b| b.to_string()))
            .bind(i64::from(limit)),
            change_from,
        )
        .await
    }

    async fn list_unfinished_changes(&self) -> StoreResult<Vec<Change>> {
        // The states for which `ChangeState::is_terminal` does not hold.
        self.fetch_list(
            sql("SELECT * FROM changes WHERE state NOT IN ('succeeded', 'failed') ORDER BY id"),
            change_from,
        )
        .await
    }

    async fn update_change(&self, change: &Change, expected: ChangeState) -> StoreResult<Change> {
        with_retry!(self, "update_change", |tx| {
            let written = tx
                .optional(
                    sql(
                        "UPDATE changes SET updated_at = $1, revision = revision + 1, state = $2,
                            error_code = $3, finished_at = $4, note = $5
                         WHERE id = $6 AND revision = $7 AND state = $8
                         RETURNING *",
                    )
                    .bind(change.updated_at)
                    .bind(change.state.as_str())
                    .bind(change.error_code.map(|c| c.as_str()))
                    .bind(change.finished_at)
                    .bind(change.note.as_deref())
                    .bind(change.id.to_string())
                    .bind(change.revision)
                    .bind(expected.as_str()),
                    change_from,
                )
                .await?;
            match written {
                Some(written) => Ok(End::Commit(written)),
                None => {
                    let stored = tx
                        .optional(sql(CHANGE).bind(change.id.to_string()), change_from)
                        .await?;
                    Err(unmatched(stored).into())
                }
            }
        })
    }

    async fn insert_version(&self, version: &Version) -> StoreResult<Version> {
        let space = version.space_id.to_string();
        with_retry!(self, "insert_version", |tx| {
            // The number is a decision over the space's versions: of two
            // inserts at once, the second waits here and reads the first's.
            tx.guard_known(sql(LOCK_SPACE).bind(&space)).await?;
            if let Some(stored) = tx
                .optional(sql(VERSION).bind(version.id.to_string()), version_from)
                .await?
            {
                // The id is stored: a repeat, if all but the number is the
                // same.
                let same = Version {
                    number: stored.number,
                    ..version.clone()
                };
                return if stored == same {
                    Ok(End::Rollback(stored))
                } else {
                    Err(StoreError::Conflict.into())
                };
            }
            let number = tx
                .one(
                    sql("SELECT COALESCE(MAX(number), 0) + 1 AS number FROM versions
                         WHERE space_id = $1")
                    .bind(&space),
                    |r| get::<i64, _>(r, "number"),
                )
                .await?;
            tx.execute(
                sql(
                    "INSERT INTO versions (id, created_at, space_id, bundle_id, number, plan,
                        plan_version, definition_version, environment_id, interpreter_version,
                        interpreter_path, settings, params, backend, image_id)
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14,
                        $15)",
                )
                .bind(version.id.to_string())
                .bind(version.created_at)
                .bind(&space)
                .bind(version.bundle_id.to_string())
                .bind(number)
                .bind(serde_json::to_string(&version.plan).expect("a plan serialises to JSON"))
                // The column is `bigint`; the number is bound at that width.
                .bind(i64::from(version.plan_version))
                .bind(&version.definition_version)
                .bind(version.environment_id.map(|e| e.to_string()))
                .bind(&version.interpreter_version)
                .bind(&version.interpreter_path)
                .bind(serde_json::to_string(&version.settings).expect("settings serialise to JSON"))
                .bind(
                    serde_json::to_string(&version.params).expect("declarations serialise to JSON"),
                )
                .bind(&version.backend)
                .bind(&version.image_id),
            )
            .await?;
            Ok(End::Commit(Version {
                number,
                ..version.clone()
            }))
        })
    }

    async fn version(&self, id: VersionId) -> StoreResult<Option<Version>> {
        self.fetch_opt(sql(VERSION).bind(id.to_string()), version_from)
            .await
    }

    async fn version_by_number(&self, space: SpaceId, number: i64) -> StoreResult<Option<Version>> {
        self.fetch_opt(
            sql("SELECT * FROM versions WHERE space_id = $1 AND number = $2")
                .bind(space.to_string())
                .bind(number),
            version_from,
        )
        .await
    }

    async fn list_serving_uploaded(&self) -> StoreResult<Vec<ServesUploaded>> {
        let rows = self
            .fetch_list(sql(SERVING_UPLOADED), serves_uploaded_from)
            .await?;
        Ok(rows.into_iter().flatten().collect())
    }

    async fn list_served_trees(&self) -> StoreResult<Vec<ServedTree>> {
        self.fetch_list(sql(SERVED_TREES), served_tree_from).await
    }

    async fn deployment_of_version(&self, version: VersionId) -> StoreResult<Option<Deployment>> {
        self.fetch_opt(
            sql("SELECT * FROM deployments WHERE version_id = $1 ORDER BY created_at LIMIT 1")
                .bind(version.to_string()),
            deployment_from,
        )
        .await
    }

    async fn migration_succeeded(&self, version: VersionId) -> StoreResult<bool> {
        let found = self
            .fetch_opt(sql(MIGRATION_SUCCEEDED).bind(version.to_string()), |row| {
                get::<bool, _>(row, "migrated")
            })
            .await?;
        Ok(found.unwrap_or(false))
    }

    async fn list_versions(&self, space: SpaceId) -> StoreResult<Vec<Version>> {
        self.fetch_list(
            sql("SELECT * FROM versions WHERE space_id = $1 ORDER BY number DESC")
                .bind(space.to_string()),
            version_from,
        )
        .await
    }

    async fn delete_version(&self, id: VersionId, now: Millis) -> StoreResult<()> {
        let id = id.to_string();
        // A version never moves to another space, so its space is read
        // before the transaction, to name the guard.
        let Some(space) = self
            .fetch_opt(
                sql("SELECT space_id FROM versions WHERE id = $1").bind(&id),
                text_from,
            )
            .await?
        else {
            return Ok(());
        };
        with_retry!(self, "delete_version", |tx| {
            // Every activation holds this guard, so none can make the
            // version active between the check below and the delete.
            if !tx.guard_if_known(sql(LOCK_SPACE).bind(&space)).await? {
                // Kept, as one in use: the clean-up goes on without it.
                return Err(StoreError::InUse.into());
            }
            tx.guard_row(sql(LOCK_VERSION_TO_DELETE).bind(&id)).await?;
            // `spaces.active_version_id` is not a declared reference, so
            // the database would not refuse this by itself.
            let active = tx
                .one(
                    sql(
                        "SELECT EXISTS (SELECT 1 FROM spaces WHERE active_version_id = $1)
                         AS active",
                    )
                    .bind(&id),
                    |r| get::<bool, _>(r, "active"),
                )
                .await?;
            if active {
                return Err(StoreError::InUse.into());
            }
            tx.execute(
                sql("UPDATE deployments SET version_id = NULL, updated_at = $1,
                        revision = revision + 1
                     WHERE version_id = $2")
                .bind(now)
                .bind(&id),
            )
            .await?;
            tx.execute(sql("DELETE FROM versions WHERE id = $1").bind(&id))
                .await?;
            Ok(End::Commit(()))
        })
    }
}
