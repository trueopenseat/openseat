//! Holding a foreign bundle: an archive made for another program, which a
//! deployment converts into a bundle of this Hub (stage 3b).

use super::{Method, QueryBuilder, Route, Timestamp, path};
use crate::id::{ForeignBundleId, SpaceName};
use serde::{Deserialize, Serialize};

/// `POST /spaces/{name}/foreign-bundles?format=`. `collaborator`, scope
/// `deploy`. The body is the archive itself, with any content type. The
/// space holds one foreign bundle at a time; an upload replaces the one
/// before. Answers `201` with [`ForeignBundle`]; `400`
/// `foreign.format_unknown` when no converter takes the format.
pub const UPLOAD: Route = Route::new(Method::Post, "/api/v1/spaces/{name}/foreign-bundles");

/// The path foreign bundles of a space are uploaded to, with the format.
pub fn foreign_bundles_path(space: &SpaceName, format: &str) -> String {
    let query = ForeignBundleQuery {
        format: format.to_owned(),
    };
    path(&UPLOAD, &[space.as_str()]) + &query.to_query()
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForeignBundleQuery {
    /// The format of the archive, for example `connect`.
    pub format: String,
}

impl ForeignBundleQuery {
    pub fn to_query(&self) -> String {
        QueryBuilder::new()
            .opt("format", Some(&self.format))
            .finish()
    }
}

/// A held archive.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForeignBundle {
    pub id: ForeignBundleId,
    /// The archive's size in bytes, as uploaded.
    pub size: u64,
    /// When the clean-up deletes it, if no deployment has used it by then.
    pub expires_at: Timestamp,
}

#[cfg(test)]
mod tests {
    use super::super::testing::*;
    use super::*;
    use serde_json::json;

    #[test]
    fn a_held_bundle_round_trips_and_the_path_names_the_format() {
        round_trip(
            &ForeignBundle {
                id: "0193a5b0-0000-7000-8000-000000000031".parse().unwrap(),
                size: 1234,
                expires_at: ts("2026-12-01T13:00:00Z"),
            },
            json!({
                "id": "0193a5b0-0000-7000-8000-000000000031",
                "size": 1234,
                "expires_at": "2026-12-01T13:00:00.000Z"
            }),
        );
        assert_eq!(
            foreign_bundles_path(&"sales".parse().unwrap(), "connect"),
            "/api/v1/spaces/sales/foreign-bundles?format=connect"
        );
        refuses_unknown::<ForeignBundleQuery>(json!({"format": "connect"}));
    }
}
