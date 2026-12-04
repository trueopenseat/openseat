//! The parameters a job-kind space declares (stage 3d), as the API shows
//! them.

use super::{Method, Route, path};
use crate::id::SpaceName;
use serde::{Deserialize, Serialize};
use serde_json::Value as Json;
use std::collections::BTreeMap;

/// `GET /spaces/{name}/params`. `collaborator`, scope `read`. Answers
/// `200` with [`Params`]: the declarations of the active version, `{}` for
/// none or for a space with no active version.
pub const GET: Route = Route::new(Method::Get, "/api/v1/spaces/{name}/params");

pub fn params_path(space: &SpaceName) -> String {
    path(&GET, &[space.as_str()])
}

/// One declared parameter, as the API shows it. The Hub writes it from
/// [`crate::params::ParamDecl`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Param {
    /// `string`, `integer`, `number`, `boolean` or `date`.
    #[serde(rename = "type")]
    pub kind: String,
    pub default: Json,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub choices: Option<Vec<Json>>,
}

/// The declarations of a space, by name.
pub type Params = BTreeMap<String, Param>;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::params::ParamDecls;
    use serde_json::json;

    #[test]
    fn the_stored_declarations_read_as_the_api_shape() {
        let shown = json!({
            "region": { "type": "string", "default": "EMEA", "choices": ["EMEA", "APAC"] },
            "year": { "type": "integer", "default": 2026 },
            "rate": { "type": "number", "default": 2.0 },
        });
        let decls: ParamDecls = serde_json::from_value(shown.clone()).unwrap();
        let written = serde_json::to_value(&decls).unwrap();
        assert_eq!(written, shown);
        let read: Params = serde_json::from_value(written).unwrap();
        assert_eq!(read["region"].kind, "string");
        assert_eq!(read["year"].default, 2026);
        assert_eq!(read["year"].choices, None);
        assert_eq!(
            params_path(&"sales".parse().unwrap()),
            "/api/v1/spaces/sales/params"
        );
    }
}
