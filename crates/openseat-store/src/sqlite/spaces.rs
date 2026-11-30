//! `spaces`.

use super::{SqliteStore, corrupt, get, map_error, parsed, parsed_opt, repeated_insert};
use crate::model::{Space, SpaceKind};
use crate::repo::{SpaceRepo, StoreError, StoreResult};
use openseat_types::id::SpaceId;
use openseat_types::project::Visibility;
use sqlx::sqlite::SqliteRow;

fn visibility_text(v: Visibility) -> &'static str {
    match v {
        Visibility::Private => "private",
        Visibility::AllUsers => "all_users",
        Visibility::Public => "public",
    }
}

fn space_from(row: &SqliteRow) -> StoreResult<Space> {
    let kind: String = get(row, "kind")?;
    let visibility: String = get(row, "visibility")?;
    let settings: String = get(row, "settings")?;
    Ok(Space {
        id: parsed(row, "id")?,
        created_at: get(row, "created_at")?,
        updated_at: get(row, "updated_at")?,
        revision: get(row, "revision")?,
        name: parsed(row, "name")?,
        content_type: get(row, "type")?,
        kind: SpaceKind::parse(&kind).ok_or_else(|| corrupt("kind", &kind))?,
        title: get(row, "title")?,
        owner_id: parsed(row, "owner_id")?,
        visibility: match visibility.as_str() {
            "private" => Visibility::Private,
            "all_users" => Visibility::AllUsers,
            "public" => Visibility::Public,
            _ => return Err(corrupt("visibility", &visibility)),
        },
        settings: serde_json::from_str(&settings).map_err(|_| corrupt("settings", &settings))?,
        active_version_id: parsed_opt(row, "active_version_id")?,
        secrets_revision: get(row, "secrets_revision")?,
        node_id: get(row, "node_id")?,
    })
}

fn settings_json(space: &Space) -> String {
    serde_json::to_string(&space.settings).expect("settings serialise to JSON")
}

impl SpaceRepo for SqliteStore {
    async fn insert_space(&self, space: &Space) -> StoreResult<()> {
        let done = sqlx::query(
            "INSERT INTO spaces (id, created_at, updated_at, revision, name, type, kind, title,
                owner_id, visibility, settings, active_version_id, secrets_revision, node_id)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT (id) DO NOTHING",
        )
        .bind(space.id.to_string())
        .bind(space.created_at)
        .bind(space.updated_at)
        .bind(space.revision)
        .bind(space.name.as_str())
        .bind(&space.content_type)
        .bind(space.kind.as_str())
        .bind(&space.title)
        .bind(space.owner_id.to_string())
        .bind(visibility_text(space.visibility))
        .bind(settings_json(space))
        .bind(space.active_version_id.map(|v| v.to_string()))
        .bind(space.secrets_revision)
        .bind(&space.node_id)
        .execute(&self.writer)
        .await
        .map_err(map_error)?;
        if done.rows_affected() == 0 {
            return repeated_insert(self.space_on(&self.writer, space.id).await?, space);
        }
        Ok(())
    }

    async fn space(&self, id: SpaceId) -> StoreResult<Option<Space>> {
        self.space_on(&self.readers, id).await
    }

    async fn space_by_name(&self, name: &str) -> StoreResult<Option<Space>> {
        sqlx::query("SELECT * FROM spaces WHERE name = ?")
            .bind(name)
            .fetch_optional(&self.readers)
            .await
            .map_err(map_error)?
            .as_ref()
            .map(space_from)
            .transpose()
    }

    async fn list_spaces(&self) -> StoreResult<Vec<Space>> {
        sqlx::query("SELECT * FROM spaces ORDER BY name")
            .fetch_all(&self.readers)
            .await
            .map_err(map_error)?
            .iter()
            .map(space_from)
            .collect()
    }

    async fn update_space(&self, space: &Space) -> StoreResult<Space> {
        let done = sqlx::query(
            "UPDATE spaces SET updated_at = ?, revision = revision + 1, name = ?, type = ?,
                kind = ?, title = ?, owner_id = ?, visibility = ?, settings = ?,
                active_version_id = ?, secrets_revision = ?, node_id = ?
             WHERE id = ? AND revision = ?",
        )
        .bind(space.updated_at)
        .bind(space.name.as_str())
        .bind(&space.content_type)
        .bind(space.kind.as_str())
        .bind(&space.title)
        .bind(space.owner_id.to_string())
        .bind(visibility_text(space.visibility))
        .bind(settings_json(space))
        .bind(space.active_version_id.map(|v| v.to_string()))
        .bind(space.secrets_revision)
        .bind(&space.node_id)
        .bind(space.id.to_string())
        .bind(space.revision)
        .execute(&self.writer)
        .await
        .map_err(map_error)?;
        if done.rows_affected() == 0 {
            return Err(match self.space_on(&self.writer, space.id).await? {
                Some(_) => StoreError::Conflict,
                None => StoreError::NotFound,
            });
        }
        Ok(Space {
            revision: space.revision + 1,
            ..space.clone()
        })
    }

    async fn delete_space(&self, id: SpaceId, revision: i64) -> StoreResult<()> {
        let done = sqlx::query("DELETE FROM spaces WHERE id = ? AND revision = ?")
            .bind(id.to_string())
            .bind(revision)
            .execute(&self.writer)
            .await
            .map_err(map_error)?;
        if done.rows_affected() == 0 && self.space_on(&self.writer, id).await?.is_some() {
            return Err(StoreError::Conflict);
        }
        Ok(())
    }
}

impl SqliteStore {
    async fn space_on(&self, pool: &sqlx::SqlitePool, id: SpaceId) -> StoreResult<Option<Space>> {
        sqlx::query("SELECT * FROM spaces WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(pool)
            .await
            .map_err(map_error)?
            .as_ref()
            .map(space_from)
            .transpose()
    }
}
