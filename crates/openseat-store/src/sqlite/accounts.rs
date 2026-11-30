//! `users`.

use super::{SqliteStore, corrupt, get, map_error, parsed, repeated_insert};
use crate::model::{ServerRole, User};
use crate::repo::{StoreError, StoreResult, UserRepo};
use openseat_types::id::UserId;
use sqlx::sqlite::SqliteRow;

fn user_from(row: &SqliteRow) -> StoreResult<User> {
    let role: String = get(row, "role")?;
    Ok(User {
        id: parsed(row, "id")?,
        created_at: get(row, "created_at")?,
        updated_at: get(row, "updated_at")?,
        revision: get(row, "revision")?,
        name: get(row, "name")?,
        email: get(row, "email")?,
        role: ServerRole::parse(&role).ok_or_else(|| corrupt("role", &role))?,
        password_hash: get(row, "password_hash")?,
        must_change_password: get(row, "must_change_password")?,
        otp_expires_at: get(row, "otp_expires_at")?,
        disabled: get(row, "disabled")?,
    })
}

impl UserRepo for SqliteStore {
    async fn insert_user(&self, user: &User) -> StoreResult<()> {
        let done = sqlx::query(
            "INSERT INTO users (id, created_at, updated_at, revision, name, email, role,
                password_hash, must_change_password, otp_expires_at, disabled)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT (id) DO NOTHING",
        )
        .bind(user.id.to_string())
        .bind(user.created_at)
        .bind(user.updated_at)
        .bind(user.revision)
        .bind(&user.name)
        .bind(&user.email)
        .bind(user.role.as_str())
        .bind(&user.password_hash)
        .bind(user.must_change_password)
        .bind(user.otp_expires_at)
        .bind(user.disabled)
        .execute(&self.writer)
        .await
        .map_err(map_error)?;
        if done.rows_affected() == 0 {
            return repeated_insert(self.user_on(&self.writer, user.id).await?, user);
        }
        Ok(())
    }

    async fn user(&self, id: UserId) -> StoreResult<Option<User>> {
        self.user_on(&self.readers, id).await
    }

    async fn user_by_name(&self, name: &str) -> StoreResult<Option<User>> {
        sqlx::query("SELECT * FROM users WHERE name = ?")
            .bind(name)
            .fetch_optional(&self.readers)
            .await
            .map_err(map_error)?
            .as_ref()
            .map(user_from)
            .transpose()
    }

    async fn list_users(&self) -> StoreResult<Vec<User>> {
        sqlx::query("SELECT * FROM users ORDER BY name")
            .fetch_all(&self.readers)
            .await
            .map_err(map_error)?
            .iter()
            .map(user_from)
            .collect()
    }

    async fn update_user(&self, user: &User) -> StoreResult<User> {
        let done = sqlx::query(
            "UPDATE users SET updated_at = ?, revision = revision + 1, name = ?, email = ?,
                role = ?, password_hash = ?, must_change_password = ?, otp_expires_at = ?,
                disabled = ?
             WHERE id = ? AND revision = ?",
        )
        .bind(user.updated_at)
        .bind(&user.name)
        .bind(&user.email)
        .bind(user.role.as_str())
        .bind(&user.password_hash)
        .bind(user.must_change_password)
        .bind(user.otp_expires_at)
        .bind(user.disabled)
        .bind(user.id.to_string())
        .bind(user.revision)
        .execute(&self.writer)
        .await
        .map_err(map_error)?;
        if done.rows_affected() == 0 {
            return Err(match self.user_on(&self.writer, user.id).await? {
                Some(_) => StoreError::Conflict,
                None => StoreError::NotFound,
            });
        }
        Ok(User {
            revision: user.revision + 1,
            ..user.clone()
        })
    }
}

impl SqliteStore {
    /// Reads a user on a given pool. After a write, the read uses the
    /// writer, so that it cannot run before the write is visible.
    async fn user_on(&self, pool: &sqlx::SqlitePool, id: UserId) -> StoreResult<Option<User>> {
        sqlx::query("SELECT * FROM users WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(pool)
            .await
            .map_err(map_error)?
            .as_ref()
            .map(user_from)
            .transpose()
    }
}
