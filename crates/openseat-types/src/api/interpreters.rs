//! The interpreters and tools the operator has listed (stage 3b).

use super::{Method, Route};
use serde::{Deserialize, Serialize};

/// `GET /interpreters`. Any role, scope `read`. Answers `200` with
/// [`Interpreters`]: versions only, never a path on the host.
pub const LIST: Route = Route::new(Method::Get, "/api/v1/interpreters");

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Interpreters {
    pub python: Vec<InterpreterVersion>,
    pub r: Vec<InterpreterVersion>,
    pub tools: Vec<ToolVersion>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InterpreterVersion {
    pub version: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolVersion {
    pub name: String,
    pub version: String,
}

#[cfg(test)]
mod tests {
    use super::super::testing::*;
    use super::*;
    use serde_json::json;

    #[test]
    fn the_list_has_versions_and_no_paths() {
        round_trip(
            &Interpreters {
                python: vec![InterpreterVersion {
                    version: "3.12.4".into(),
                }],
                r: vec![],
                tools: vec![ToolVersion {
                    name: "quarto".into(),
                    version: "1.5.57".into(),
                }],
            },
            json!({
                "python": [{"version": "3.12.4"}],
                "r": [],
                "tools": [{"name": "quarto", "version": "1.5.57"}]
            }),
        );
        assert_eq!(LIST.path, "/api/v1/interpreters");
    }
}
