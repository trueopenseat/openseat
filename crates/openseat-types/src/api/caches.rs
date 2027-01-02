//! What Rust builds of a space keep for later ones, and clearing it.

use super::{Method, Route, path};
use crate::id::SpaceName;
use serde::{Deserialize, Serialize};

/// `POST /spaces/{name}/cache/clear`. Needs `space.deploy` in the space. No
/// body; answers `200` with [`CacheCleared`]. What the builds of the space
/// compiled is removed, for everybody, and no later build uses any of it. A
/// build that runs is not stopped and keeps nothing, and its version may still
/// go live ([`CacheCleared::deploying_from_cache`]). Also on a server whose
/// builds have no cache, where there is nothing to remove.
pub const CLEAR: Route = Route::new(Method::Post, "/api/v1/spaces/{name}/cache/clear");

/// The path that clears the cache of a space.
pub fn clear_path(space: &SpaceName) -> String {
    path(&CLEAR, &[space.as_str()])
}

/// What a clearing did.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheCleared {
    /// How often the cache of the space was cleared, this time included.
    pub generation: u64,
    /// What was removed, in bytes on the server's disk.
    pub freed_bytes: u64,
    /// Whether the version that serves now may have been built with the cache.
    /// It goes on serving; a new deployment builds it anew.
    pub serving_from_cache: bool,
    /// Whether a deployment that was under way may have taken something from the
    /// cache before. It goes on, and its version may still go live. False from a
    /// server that does not say it.
    #[serde(default)]
    pub deploying_from_cache: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_answer_as_it_is_sent() {
        let cleared = CacheCleared {
            generation: 2,
            freed_bytes: 3,
            serving_from_cache: true,
            deploying_from_cache: true,
        };
        let sent = serde_json::json!({
            "generation": 2, "freed_bytes": 3,
            "serving_from_cache": true, "deploying_from_cache": true
        });
        assert_eq!(serde_json::to_value(&cleared).unwrap(), sent);
        // A later server may say more.
        let more = r#"{"generation":2,"freed_bytes":3,"serving_from_cache":true,"x":1}"#;
        let read: CacheCleared = serde_json::from_str(more).unwrap();
        assert!(read.serving_from_cache && !read.deploying_from_cache);
        assert_eq!(
            clear_path(&"sales".parse().unwrap()),
            "/api/v1/spaces/sales/cache/clear"
        );
    }
}
