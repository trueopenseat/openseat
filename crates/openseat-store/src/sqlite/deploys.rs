//! `bundles`, `deployments`, `changes` and `versions`.

use super::{
    SqliteStore, built, corrupt, execute, fetch_list, fetch_opt, get, map_error, parsed,
    parsed_opt, repeated_insert, unmatched, word,
};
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
use sqlx::sqlite::SqliteRow;

/// The condition on `deployments` that selects those that are over. It
/// lists the states for which [`DeploymentState::is_terminal`] holds.
pub(super) const DEPLOYMENT_OVER: &str = "state IN ('succeeded', 'failed', 'cancelled')";

/// The same for `changes` and [`ChangeState::is_terminal`].
const CHANGE_OVER: &str = "state IN ('succeeded', 'failed')";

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

fn fault_text(fault: Fault) -> &'static str {
    match fault {
        Fault::Caller => "caller",
        Fault::Bundle => "bundle",
        Fault::Operator => "operator",
        Fault::Hub => "hub",
    }
}

fn fault_from(row: &SqliteRow) -> StoreResult<Option<Fault>> {
    let text: Option<String> = get(row, "fault")?;
    text.map(|text| match text.as_str() {
        "caller" => Ok(Fault::Caller),
        "bundle" => Ok(Fault::Bundle),
        "operator" => Ok(Fault::Operator),
        "hub" => Ok(Fault::Hub),
        _ => Err(corrupt("fault", &text)),
    })
    .transpose()
}

fn bundle_from(row: &SqliteRow) -> StoreResult<Bundle> {
    Ok(Bundle {
        id: parsed(row, "id")?,
        created_at: get(row, "created_at")?,
        space_id: parsed(row, "space_id")?,
        content_hash: get(row, "content_hash")?,
        size: get(row, "size")?,
        file_count: get(row, "file_count")?,
    })
}

pub(super) fn deployment_from(row: &SqliteRow) -> StoreResult<Deployment> {
    Ok(Deployment {
        id: parsed(row, "id")?,
        created_at: get(row, "created_at")?,
        updated_at: get(row, "updated_at")?,
        revision: get(row, "revision")?,
        space_id: parsed(row, "space_id")?,
        bundle_id: parsed_opt(row, "bundle_id")?,
        foreign_bundle_id: parsed_opt(row, "foreign_bundle_id")?,
        keep_settings: get::<i64>(row, "keep_settings")? != 0,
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

fn change_from(row: &SqliteRow) -> StoreResult<Change> {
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
    row: &SqliteRow,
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

fn version_from(row: &SqliteRow) -> StoreResult<Version> {
    let mut not_understood = None;
    Ok(Version {
        id: parsed(row, "id")?,
        created_at: get(row, "created_at")?,
        space_id: parsed(row, "space_id")?,
        bundle_id: parsed(row, "bundle_id")?,
        number: get(row, "number")?,
        plan: lenient(row, "plan", VersionPlan::placeholder, &mut not_understood)?,
        plan_version: get(row, "plan_version")?,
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

fn served_tree_from(row: &SqliteRow) -> StoreResult<ServedTree> {
    Ok(ServedTree {
        space: parsed(row, "space")?,
        backend: get(row, "backend")?,
        tree: get(row, "tree")?,
    })
}

/// The space and its active version, when that brings an uploaded program
/// that a Hub checked. A plan that this release cannot read brings none.
fn serves_uploaded_from(row: &SqliteRow) -> StoreResult<Option<ServesUploaded>> {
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

/// What [`DeploymentRepo::migration_succeeded`] reads.
const MIGRATION_SUCCEEDED: &str =
    "SELECT EXISTS (SELECT 1 FROM spaces WHERE active_version_id = ?1)
    OR EXISTS (SELECT 1 FROM deployments WHERE version_id = ?1 AND state = 'succeeded')
    OR EXISTS (SELECT 1 FROM runs
               WHERE space_id = (SELECT space_id FROM versions WHERE id = ?1)
                 AND version_id = ?1 AND trigger = 'migrate' AND state = 'succeeded')
    AS migrated";

impl SqliteStore {
    /// The names of the spaces of the database at `path` whose active
    /// version is a program that its publisher uploaded and a Hub checked, by
    /// name. Read as [`Self::read_safeguard_facts`] reads; none for a
    /// database that does not exist or has no tables yet.
    pub async fn read_spaces_with_uploaded_program(
        path: &std::path::Path,
    ) -> StoreResult<Vec<String>> {
        if !path.is_file() {
            return Ok(Vec::new());
        }
        let options = super::options_for_check(path).map_err(StoreError::Unavailable)?;
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .map_err(super::map_error)?;
        let read = async {
            let has_table: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'versions'",
            )
            .fetch_one(&pool)
            .await
            .map_err(super::map_error)?;
            if has_table == 0 {
                return Ok(Vec::new());
            }
            fetch_list(sqlx::query(SERVING_UPLOADED), &pool, serves_uploaded_from).await
        }
        .await;
        super::close_pool(&pool).await;
        Ok(read?
            .into_iter()
            .flatten()
            .map(|serves| serves.space.to_string())
            .collect())
    }

    /// [`DeploymentRepo::list_served_trees`] of the database at `path`, read
    /// as [`Self::read_safeguard_facts`] reads; none for a database that does
    /// not exist or that a release of before claims wrote (`migrate` comes
    /// first).
    pub async fn read_served_trees(path: &std::path::Path) -> StoreResult<Vec<ServedTree>> {
        if !path.is_file() {
            return Ok(Vec::new());
        }
        let options = super::options_for_check(path).map_err(StoreError::Unavailable)?;
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .map_err(super::map_error)?;
        let read = async {
            let has_table: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM sqlite_master
                 WHERE type = 'table' AND name = 'environment_claims'",
            )
            .fetch_one(&pool)
            .await
            .map_err(super::map_error)?;
            if has_table == 0 {
                return Ok(Vec::new());
            }
            fetch_list(sqlx::query(SERVED_TREES), &pool, served_tree_from).await
        }
        .await;
        super::close_pool(&pool).await;
        read
    }

    async fn bundle_on(
        &self,
        pool: &sqlx::SqlitePool,
        id: BundleId,
    ) -> StoreResult<Option<Bundle>> {
        fetch_opt(
            sqlx::query("SELECT * FROM bundles WHERE id = ?").bind(id.to_string()),
            pool,
            bundle_from,
        )
        .await
    }

    async fn deployment_on(
        &self,
        pool: &sqlx::SqlitePool,
        id: DeploymentId,
    ) -> StoreResult<Option<Deployment>> {
        fetch_opt(
            sqlx::query("SELECT * FROM deployments WHERE id = ?").bind(id.to_string()),
            pool,
            deployment_from,
        )
        .await
    }

    async fn change_on(
        &self,
        pool: &sqlx::SqlitePool,
        id: ChangeId,
    ) -> StoreResult<Option<Change>> {
        fetch_opt(
            sqlx::query("SELECT * FROM changes WHERE id = ?").bind(id.to_string()),
            pool,
            change_from,
        )
        .await
    }

    async fn version_on(
        &self,
        pool: &sqlx::SqlitePool,
        id: VersionId,
    ) -> StoreResult<Option<Version>> {
        fetch_opt(
            sqlx::query("SELECT * FROM versions WHERE id = ?").bind(id.to_string()),
            pool,
            version_from,
        )
        .await
    }
}

/// The proof of a deployment that succeeded (C149, C150): in the caller's
/// transaction, which has written the end.
async fn prove_in(
    tx: &mut sqlx::SqliteConnection,
    deployment: &Deployment,
    proves: &crate::model::Proves<'_>,
) -> StoreResult<()> {
    if deployment.state == DeploymentState::Succeeded {
        let environment = proves.environment.to_string();
        let claim = fetch_opt(
            sqlx::query(
                "SELECT tree, proved_tree FROM environment_claims WHERE environment_id = ?",
            )
            .bind(&environment),
            &mut *tx,
            |row| {
                Ok((
                    get::<Option<String>>(row, "tree")?,
                    get::<Option<String>>(row, "proved_tree")?,
                ))
            },
        )
        .await?;
        // A proof never goes back: a deployment that ends after a newer
        // tree was proved writes its end alone (C150(1)).
        if let Some((current, proved)) = claim
            && proves.proves_now(current.as_deref(), proved.as_deref())
        {
            execute(
                sqlx::query(
                    "UPDATE environment_claims SET proved_tree = ? WHERE environment_id = ?",
                )
                .bind(proves.tree)
                .bind(&environment),
                &mut *tx,
            )
            .await?;
            if let Some(before) = proved {
                // The tree that stops being the proved one counts its
                // grace from now, not from the rebuild that made it old
                // (C150(3)).
                if current.as_deref() != Some(before.as_str()) {
                    execute(
                        sqlx::query(
                            "INSERT INTO old_trees (name, environment_id, became_old_at)
                             VALUES (?, ?, ?)
                             ON CONFLICT (name) DO UPDATE
                             SET became_old_at = excluded.became_old_at",
                        )
                        .bind(before)
                        .bind(&environment)
                        .bind(deployment.updated_at),
                        &mut *tx,
                    )
                    .await?;
                }
                // The other spaces that use the environment follow the
                // new tree; a space with a deployment under way is not
                // raised, its candidate was numbered with the old minimum
                // (C150(5)).
                execute(
                    sqlx::query(built(
                        "UPDATE space_placement SET wanted = wanted + 1, revision = revision + 1
                         WHERE space_id <> ?
                           AND space_id IN (SELECT space_id FROM versions
                                            WHERE environment_id = ?)
                           AND NOT EXISTS (SELECT 1 FROM deployments d
                                           WHERE d.space_id = space_placement.space_id
                                             AND NOT d.{DEPLOYMENT_OVER})",
                        &[("{DEPLOYMENT_OVER}", DEPLOYMENT_OVER)],
                    ))
                    .bind(deployment.space_id.to_string())
                    .bind(&environment),
                    &mut *tx,
                )
                .await?;
            }
        }
    }
    Ok(())
}

/// The notification of a deployment's end (C14): written, in the
/// transaction of the end, for a deployment that succeeded or failed and
/// that the space's notification wants.
pub(super) async fn notify_in(
    tx: &mut sqlx::SqliteConnection,
    stored: &Deployment,
    facts: &NotifyFacts,
    once: bool,
) -> StoreResult<Vec<(SpaceId, NotifyCap)>> {
    if !matches!(
        stored.state,
        DeploymentState::Succeeded | DeploymentState::Failed
    ) {
        return Ok(Vec::new());
    }
    // The end is marked as told, in this transaction. A sweep's end is told
    // by whoever writes its log, and only if no one marked it before: the one
    // conditional statement says so, whoever else is writing the same end.
    let marked = execute(
        sqlx::query(if once {
            "UPDATE deployments SET notify_written = 1 WHERE id = ? AND notify_written = 0"
        } else {
            "UPDATE deployments SET notify_written = 1 WHERE id = ?"
        })
        .bind(stored.id.to_string()),
        &mut *tx,
    )
    .await?;
    if once && marked == 0 {
        return Ok(Vec::new());
    }
    // The number of the version the deployment made, kept with the body.
    let version: Option<i64> = match stored.version_id {
        Some(version) => sqlx::query_scalar("SELECT number FROM versions WHERE id = ?")
            .bind(version.to_string())
            .fetch_optional(&mut *tx)
            .await
            .map_err(map_error)?,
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

impl DeploymentRepo for SqliteStore {
    async fn insert_bundle(&self, bundle: &Bundle) -> StoreResult<()> {
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        super::spaces::refuse_elsewhere(&mut tx, &bundle.space_id.to_string()).await?;
        let changed = execute(
            sqlx::query(
                "INSERT INTO bundles (id, created_at, space_id, content_hash, size, file_count)
                 VALUES (?, ?, ?, ?, ?, ?)
                 ON CONFLICT (id) DO NOTHING",
            )
            .bind(bundle.id.to_string())
            .bind(bundle.created_at)
            .bind(bundle.space_id.to_string())
            .bind(&bundle.content_hash)
            .bind(bundle.size)
            .bind(bundle.file_count),
            &mut *tx,
        )
        .await?;
        tx.commit().await.map_err(map_error)?;
        if changed == 0 {
            return repeated_insert(self.bundle_on(&self.writer, bundle.id).await?, bundle);
        }
        Ok(())
    }

    async fn bundle(&self, id: BundleId) -> StoreResult<Option<Bundle>> {
        self.bundle_on(&self.readers, id).await
    }

    async fn bundle_by_hash(
        &self,
        space: SpaceId,
        content_hash: &str,
    ) -> StoreResult<Option<Bundle>> {
        fetch_opt(
            sqlx::query("SELECT * FROM bundles WHERE space_id = ? AND content_hash = ?")
                .bind(space.to_string())
                .bind(content_hash),
            &self.readers,
            bundle_from,
        )
        .await
    }

    async fn list_bundles(&self, space: SpaceId) -> StoreResult<Vec<Bundle>> {
        fetch_list(
            sqlx::query("SELECT * FROM bundles WHERE space_id = ? ORDER BY id DESC")
                .bind(space.to_string()),
            &self.readers,
            bundle_from,
        )
        .await
    }

    async fn delete_bundle(&self, id: BundleId) -> StoreResult<()> {
        execute(
            sqlx::query("DELETE FROM bundles WHERE id = ?").bind(id.to_string()),
            &self.writer,
        )
        .await?;
        Ok(())
    }

    async fn lock_space(&self, deployment: &Deployment) -> StoreResult<()> {
        // One statement decides who gets the lock: it stores the deployment
        // only while the space has none that is not over. The database runs
        // one write at a time, so of two callers the second sees the row of
        // the first. A deployment that following started is stored only
        // while the space still follows its source with the deployment's
        // user and has this commit as the one tried and not given up.
        self.refuse_elsewhere(deployment.space_id).await?;
        let sql = built(
            "INSERT INTO deployments (id, created_at, updated_at, revision, space_id, bundle_id,
                user_id, state, error_code, fault, version_id, finished_at, node_id,
                source_repository, source_ref, source_commit, trigger, foreign_bundle_id,
                keep_settings)
             SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17,
                ?18, ?19
             WHERE NOT EXISTS
                (SELECT 1 FROM deployments WHERE space_id = ?5 AND NOT {DEPLOYMENT_OVER})
             AND (?17 <> 'follow' OR EXISTS
                (SELECT 1 FROM sources WHERE space_id = ?5 AND follow = 1 AND set_by = ?7
                    AND tried_commit = ?16 AND tried_given_up = 0
                    AND repository = ?14 AND ref = ?15))
             ON CONFLICT (id) DO NOTHING",
            &[("{DEPLOYMENT_OVER}", DEPLOYMENT_OVER)],
        );
        let changed = execute(
            sqlx::query(sql)
                .bind(deployment.id.to_string())
                .bind(deployment.created_at)
                .bind(deployment.updated_at)
                .bind(deployment.revision)
                .bind(deployment.space_id.to_string())
                .bind(deployment.bundle_id.map(|b| b.to_string()))
                .bind(deployment.user_id.to_string())
                .bind(deployment.state.as_str())
                .bind(deployment.error_code.map(|c| c.as_str()))
                .bind(deployment.fault.map(fault_text))
                .bind(deployment.version_id.map(|v| v.to_string()))
                .bind(deployment.finished_at)
                .bind(&deployment.node_id)
                .bind(deployment.source.as_ref().map(|s| s.repository.as_str()))
                .bind(deployment.source.as_ref().map(|s| s.git_ref.as_str()))
                .bind(deployment.source.as_ref().map(|s| s.commit.as_str()))
                .bind(deployment.trigger.as_str())
                .bind(deployment.foreign_bundle_id.map(|b| b.to_string()))
                .bind(i64::from(deployment.keep_settings)),
            &self.writer,
        )
        .await?;
        if changed == 0 {
            // Either this deployment is stored already, which makes this a
            // repeat, or another one holds the lock, or following changed.
            return match self.deployment_on(&self.writer, deployment.id).await? {
                None if deployment.trigger == DeploymentTrigger::Follow => {
                    let busy = fetch_opt(
                        sqlx::query(built(
                            "SELECT 1 FROM deployments WHERE space_id = ? AND NOT {DEPLOYMENT_OVER}",
                            &[("{DEPLOYMENT_OVER}", DEPLOYMENT_OVER)],
                        ))
                        .bind(deployment.space_id.to_string()),
                        &self.writer,
                        |_| Ok(()),
                    )
                    .await?;
                    Err(if busy.is_some() {
                        StoreError::InProgress
                    } else {
                        StoreError::Conflict
                    })
                }
                None => Err(StoreError::InProgress),
                stored => repeated_insert(stored, deployment),
            };
        }
        Ok(())
    }

    async fn deployment(&self, id: DeploymentId) -> StoreResult<Option<Deployment>> {
        self.deployment_on(&self.readers, id).await
    }

    async fn list_deployments(
        &self,
        space: SpaceId,
        before: Option<DeploymentId>,
        limit: u32,
    ) -> StoreResult<Vec<Deployment>> {
        // Ids are UUIDv7 in their canonical text, so their order as text is
        // their order in time.
        fetch_list(
            sqlx::query(
                "SELECT * FROM deployments
                 WHERE space_id = ?1 AND (?2 IS NULL OR id < ?2)
                 ORDER BY id DESC LIMIT ?3",
            )
            .bind(space.to_string())
            .bind(before.map(|b| b.to_string()))
            .bind(limit),
            &self.readers,
            deployment_from,
        )
        .await
    }

    async fn list_unfinished_deployments(&self) -> StoreResult<Vec<Deployment>> {
        let sql = built(
            "SELECT * FROM deployments WHERE NOT {DEPLOYMENT_OVER} ORDER BY id",
            &[("{DEPLOYMENT_OVER}", DEPLOYMENT_OVER)],
        );
        fetch_list(sqlx::query(sql), &self.readers, deployment_from).await
    }

    async fn interrupted_deployments_of(
        &self,
        node: &crate::model::NodeId,
    ) -> StoreResult<Vec<Deployment>> {
        fetch_list(
            sqlx::query(
                "SELECT * FROM deployments
                 WHERE node_id = ? AND state = 'failed' AND error_code = ? ORDER BY id",
            )
            .bind(node.as_str().to_owned())
            .bind(openseat_types::ErrorCode::DeployInterrupted.as_str()),
            &self.readers,
            deployment_from,
        )
        .await
    }

    async fn update_deployment(
        &self,
        deployment: &Deployment,
        expected: DeploymentState,
    ) -> StoreResult<Deployment> {
        let changed = execute(
            sqlx::query(
                "UPDATE deployments SET updated_at = ?, revision = revision + 1, state = ?,
                    error_code = ?, fault = ?, version_id = ?, finished_at = ?, bundle_id = ?
                 WHERE id = ? AND revision = ? AND state = ?",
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
            &self.writer,
        )
        .await?;
        if changed == 0 {
            return Err(unmatched(
                self.deployment_on(&self.writer, deployment.id).await?,
            ));
        }
        // Read back: the columns this update does not write stay as stored.
        self.deployment_on(&self.writer, deployment.id)
            .await?
            .ok_or(StoreError::NotFound)
    }

    async fn update_deployment_proving(
        &self,
        deployment: &Deployment,
        expected: DeploymentState,
        proves: &crate::model::Proves<'_>,
    ) -> StoreResult<Deployment> {
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        let changed = execute(
            sqlx::query(
                "UPDATE deployments SET updated_at = ?, revision = revision + 1, state = ?,
                    error_code = ?, fault = ?, version_id = ?, finished_at = ?, bundle_id = ?
                 WHERE id = ? AND revision = ? AND state = ?",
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
            &mut *tx,
        )
        .await?;
        let stored = fetch_opt(
            sqlx::query("SELECT * FROM deployments WHERE id = ?").bind(deployment.id.to_string()),
            &mut *tx,
            deployment_from,
        )
        .await?;
        if changed == 0 {
            return Err(unmatched(stored));
        }
        let stored = stored.ok_or(StoreError::NotFound)?;
        prove_in(&mut tx, deployment, proves).await?;
        tx.commit().await.map_err(map_error)?;
        Ok(stored)
    }

    async fn end_deployment(
        &self,
        deployment: &Deployment,
        expected: DeploymentState,
        notify: &NotifyFacts,
    ) -> StoreResult<DeploymentEnd> {
        self.end_in(deployment, expected, None, notify).await
    }

    async fn end_deployment_proving(
        &self,
        deployment: &Deployment,
        expected: DeploymentState,
        proves: &crate::model::Proves<'_>,
        notify: &NotifyFacts,
    ) -> StoreResult<DeploymentEnd> {
        self.end_in(deployment, expected, Some(proves), notify)
            .await
    }

    async fn insert_change(&self, change: &Change) -> StoreResult<()> {
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        super::spaces::refuse_elsewhere(&mut tx, &change.space_id.to_string()).await?;
        let changed = execute(
            sqlx::query(
                "INSERT INTO changes (id, created_at, updated_at, revision, space_id, user_id,
                    kind, state, error_code, finished_at, note)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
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
            &mut *tx,
        )
        .await?;
        if changed == 0 {
            drop(tx);
            return repeated_insert(self.change_on(&self.writer, change.id).await?, change);
        }
        tx.commit().await.map_err(map_error)
    }

    async fn change(&self, id: ChangeId) -> StoreResult<Option<Change>> {
        self.change_on(&self.readers, id).await
    }

    async fn list_changes(
        &self,
        space: SpaceId,
        before: Option<ChangeId>,
        limit: u32,
    ) -> StoreResult<Vec<Change>> {
        fetch_list(
            sqlx::query(
                "SELECT * FROM changes
                 WHERE space_id = ?1 AND (?2 IS NULL OR id < ?2)
                 ORDER BY id DESC LIMIT ?3",
            )
            .bind(space.to_string())
            .bind(before.map(|b| b.to_string()))
            .bind(limit),
            &self.readers,
            change_from,
        )
        .await
    }

    async fn list_unfinished_changes(&self) -> StoreResult<Vec<Change>> {
        let sql = built(
            "SELECT * FROM changes WHERE NOT {CHANGE_OVER} ORDER BY id",
            &[("{CHANGE_OVER}", CHANGE_OVER)],
        );
        fetch_list(sqlx::query(sql), &self.readers, change_from).await
    }

    async fn update_change(&self, change: &Change, expected: ChangeState) -> StoreResult<Change> {
        let changed = execute(
            sqlx::query(
                "UPDATE changes SET updated_at = ?, revision = revision + 1, state = ?,
                    error_code = ?, finished_at = ?, note = ?
                 WHERE id = ? AND revision = ? AND state = ?",
            )
            .bind(change.updated_at)
            .bind(change.state.as_str())
            .bind(change.error_code.map(|c| c.as_str()))
            .bind(change.finished_at)
            .bind(change.note.as_deref())
            .bind(change.id.to_string())
            .bind(change.revision)
            .bind(expected.as_str()),
            &self.writer,
        )
        .await?;
        if changed == 0 {
            return Err(unmatched(self.change_on(&self.writer, change.id).await?));
        }
        self.change_on(&self.writer, change.id)
            .await?
            .ok_or(StoreError::NotFound)
    }

    async fn insert_version(&self, version: &Version) -> StoreResult<Version> {
        // One statement reads the highest number and stores the next, so
        // two inserts cannot take the same one.
        self.refuse_elsewhere(version.space_id).await?;
        let number: Option<i64> = sqlx::query_scalar(
            "INSERT INTO versions (id, created_at, space_id, bundle_id, number, plan,
                plan_version, definition_version, environment_id, interpreter_version,
                interpreter_path, settings, params, backend, image_id)
             SELECT ?1, ?2, ?3, ?4,
                COALESCE((SELECT MAX(number) FROM versions WHERE space_id = ?3), 0) + 1,
                ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14
             WHERE true
             ON CONFLICT (id) DO NOTHING
             RETURNING number",
        )
        .bind(version.id.to_string())
        .bind(version.created_at)
        .bind(version.space_id.to_string())
        .bind(version.bundle_id.to_string())
        .bind(serde_json::to_string(&version.plan).expect("a plan serialises to JSON"))
        .bind(version.plan_version)
        .bind(&version.definition_version)
        .bind(version.environment_id.map(|e| e.to_string()))
        .bind(&version.interpreter_version)
        .bind(&version.interpreter_path)
        .bind(serde_json::to_string(&version.settings).expect("settings serialise to JSON"))
        .bind(serde_json::to_string(&version.params).expect("declarations serialise to JSON"))
        .bind(&version.backend)
        .bind(&version.image_id)
        .fetch_optional(&self.writer)
        .await
        .map_err(map_error)?;
        if let Some(number) = number {
            return Ok(Version {
                number,
                ..version.clone()
            });
        }
        // The id is stored: a repeat, if all but the number is the same.
        match self.version_on(&self.writer, version.id).await? {
            Some(stored) => {
                let same = Version {
                    number: stored.number,
                    ..version.clone()
                };
                if stored == same {
                    Ok(stored)
                } else {
                    Err(StoreError::Conflict)
                }
            }
            None => Err(StoreError::Conflict),
        }
    }

    async fn version(&self, id: VersionId) -> StoreResult<Option<Version>> {
        self.version_on(&self.readers, id).await
    }

    async fn version_by_number(&self, space: SpaceId, number: i64) -> StoreResult<Option<Version>> {
        fetch_opt(
            sqlx::query("SELECT * FROM versions WHERE space_id = ? AND number = ?")
                .bind(space.to_string())
                .bind(number),
            &self.readers,
            version_from,
        )
        .await
    }

    async fn list_serving_uploaded(&self) -> StoreResult<Vec<ServesUploaded>> {
        let rows = fetch_list(
            sqlx::query(SERVING_UPLOADED),
            &self.readers,
            serves_uploaded_from,
        )
        .await?;
        Ok(rows.into_iter().flatten().collect())
    }

    async fn list_served_trees(&self) -> StoreResult<Vec<ServedTree>> {
        fetch_list(sqlx::query(SERVED_TREES), &self.readers, served_tree_from).await
    }

    async fn deployment_of_version(&self, version: VersionId) -> StoreResult<Option<Deployment>> {
        fetch_opt(
            sqlx::query(
                "SELECT * FROM deployments WHERE version_id = ? ORDER BY created_at LIMIT 1",
            )
            .bind(version.to_string()),
            &self.readers,
            deployment_from,
        )
        .await
    }

    async fn migration_succeeded(&self, version: VersionId) -> StoreResult<bool> {
        let found: i64 = sqlx::query_scalar(MIGRATION_SUCCEEDED)
            .bind(version.to_string())
            .fetch_one(&self.readers)
            .await
            .map_err(map_error)?;
        Ok(found != 0)
    }

    async fn list_versions(&self, space: SpaceId) -> StoreResult<Vec<Version>> {
        fetch_list(
            sqlx::query("SELECT * FROM versions WHERE space_id = ? ORDER BY number DESC")
                .bind(space.to_string()),
            &self.readers,
            version_from,
        )
        .await
    }

    async fn delete_version(&self, id: VersionId, now: Millis) -> StoreResult<()> {
        let id = id.to_string();
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        let space: Option<String> =
            sqlx::query_scalar("SELECT space_id FROM versions WHERE id = ?")
                .bind(&id)
                .fetch_optional(&mut *tx)
                .await
                .map_err(map_error)?;
        if let Some(space) = space
            && super::spaces::owned_elsewhere(&mut tx, &space).await?
        {
            // Kept, as one in use: the clean-up goes on without it.
            return Err(StoreError::InUse);
        }
        // `spaces.active_version_id` is not a declared reference, so the
        // database would not refuse this by itself.
        let active: Option<i64> =
            sqlx::query_scalar("SELECT 1 FROM spaces WHERE active_version_id = ?")
                .bind(&id)
                .fetch_optional(&mut *tx)
                .await
                .map_err(map_error)?;
        if active.is_some() {
            return Err(StoreError::InUse);
        }
        execute(
            sqlx::query(
                "UPDATE deployments SET version_id = NULL, updated_at = ?,
                    revision = revision + 1
                 WHERE version_id = ?",
            )
            .bind(now)
            .bind(&id),
            &mut *tx,
        )
        .await?;
        execute(
            sqlx::query("DELETE FROM versions WHERE id = ?").bind(&id),
            &mut *tx,
        )
        .await?;
        tx.commit().await.map_err(map_error)
    }
}

impl SqliteStore {
    /// `update_deployment` or `update_deployment_proving`, and in the same
    /// transaction the notification of the end (C14, C15).
    async fn end_in(
        &self,
        deployment: &Deployment,
        expected: DeploymentState,
        proves: Option<&crate::model::Proves<'_>>,
        notify: &NotifyFacts,
    ) -> StoreResult<DeploymentEnd> {
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        let changed = execute(
            sqlx::query(
                "UPDATE deployments SET updated_at = ?, revision = revision + 1, state = ?,
                    error_code = ?, fault = ?, version_id = ?, finished_at = ?, bundle_id = ?
                 WHERE id = ? AND revision = ? AND state = ?",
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
            &mut *tx,
        )
        .await?;
        let stored = fetch_opt(
            sqlx::query("SELECT * FROM deployments WHERE id = ?").bind(deployment.id.to_string()),
            &mut *tx,
            deployment_from,
        )
        .await?;
        if changed == 0 {
            return Err(unmatched(stored));
        }
        let stored = stored.ok_or(StoreError::NotFound)?;
        if let Some(proves) = proves {
            prove_in(&mut tx, deployment, proves).await?;
        }
        let notify_dropped = notify_in(&mut tx, &stored, notify, false).await?;
        tx.commit().await.map_err(map_error)?;
        Ok(DeploymentEnd {
            deployment: stored,
            notify_dropped,
        })
    }
}
