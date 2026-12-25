//! The members of galaxies (galaxies, section 11).

use super::{PgStore, get, parsed, sql};
use crate::repo::{GalaxyRepo, StoreResult};
use openseat_types::id::{GalaxyId, GroupId, UserId};
use sqlx::postgres::PgRow;

fn held_from(row: &PgRow) -> StoreResult<(GalaxyId, String)> {
    Ok((parsed(row, "galaxy_id")?, get(row, "role")?))
}

impl GalaxyRepo for PgStore {
    async fn galaxy_roles_of_user(&self, user: UserId) -> StoreResult<Vec<(GalaxyId, String)>> {
        self.fetch_list(
            sql("SELECT galaxy_id, role FROM galaxy_members
                 WHERE (principal_kind = 'user' AND principal_id = $1)
                    OR (principal_kind = 'group' AND principal_id IN
                        (SELECT group_id FROM group_members WHERE user_id = $1))
                 ORDER BY galaxy_id, role")
            .bind(user.to_string()),
            held_from,
        )
        .await
    }

    async fn galaxy_roles_of_group(&self, group: GroupId) -> StoreResult<Vec<(GalaxyId, String)>> {
        self.fetch_list(
            sql("SELECT galaxy_id, role FROM galaxy_members
                 WHERE principal_kind = 'group' AND principal_id = $1
                 ORDER BY galaxy_id")
            .bind(group.to_string()),
            held_from,
        )
        .await
    }
}
