//! Uploading a bundle.

use super::{Method, Route, path};
use crate::id::{BundleId, SpaceName};
use serde::{Deserialize, Serialize};

/// `POST /spaces/{name}/bundles`. `collaborator`, scope `deploy`. The body
/// is the `tar.gz` archive itself, with the content type
/// [`super::BUNDLE_CONTENT_TYPE`]. Answers `201` with a new [`Bundle`], or
/// `200` with the existing one when the space already has this content.
pub const UPLOAD: Route = Route::new(Method::Post, "/api/v1/spaces/{name}/bundles");

/// The path bundles of a space are uploaded to.
pub fn bundles_path(space: &SpaceName) -> String {
    path(&UPLOAD, &[space.as_str()])
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bundle {
    pub id: BundleId,
    /// The SHA-256 of the archive's content, in lower-case hexadecimal.
    pub content_hash: String,
    /// Whether the space had this bundle before the upload.
    pub existing: bool,
}

impl Bundle {
    /// The status the upload answers with.
    pub const fn http_status(&self) -> u16 {
        if self.existing { 200 } else { 201 }
    }
}

#[cfg(test)]
mod tests {
    use super::super::testing::*;
    use super::*;
    use serde_json::json;

    #[test]
    fn a_bundle_round_trips_and_knows_its_status() {
        let bundle = Bundle {
            id: "0193a5b0-0000-7000-8000-000000000030".parse().unwrap(),
            content_hash: "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08"
                .into(),
            existing: false,
        };
        round_trip(
            &bundle,
            json!({
                "id": "0193a5b0-0000-7000-8000-000000000030",
                "content_hash": "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08",
                "existing": false
            }),
        );
        assert_eq!(bundle.http_status(), 201);
        let again = Bundle {
            existing: true,
            ..bundle
        };
        assert_eq!(again.http_status(), 200);
    }

    #[test]
    fn the_upload_path_names_the_space() {
        assert_eq!(
            bundles_path(&"sales".parse().unwrap()),
            "/api/v1/spaces/sales/bundles"
        );
        assert_eq!(UPLOAD.method, Method::Post);
    }
}
