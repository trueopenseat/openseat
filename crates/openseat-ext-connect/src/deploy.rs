//! `POST /v1/content/{guid}/deploy` (§2): a deployment of the Hub from the
//! foreign bundle the client uploaded, keeping the space's settings (C5).
//! The deployment's id is the task's.

use crate::content::{self, invalid, object};
use crate::error::{CODE_OTHER, ConnectError};
use axum::http::{Method, StatusCode};
use openseat_types::api::deployments::{CreateDeployment, Deployment, deployments_path};
use openseat_types::id::ForeignBundleId;
use serde_json::{Value, json};

use crate::inner::Caller;

/// The most bytes of the body of a deploy request.
pub const MAX_BODY_BYTES: usize = 64 * 1024;

/// The text of the refusal of a draft deployment (C15).
pub const DRAFT_TEXT: &str = "connect.draft_unsupported: This server does not keep drafts. Deploy \
     without --draft and without CONNECT_SERVER_VERSION.";

/// The bundle a deploy request names: a text or a number. `None` when it
/// names none.
fn bundle_id(body: &serde_json::Map<String, Value>) -> Result<Option<String>, ConnectError> {
    match body.get("bundle_id") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(id)) => Ok(Some(id.clone())),
        Some(Value::Number(n)) => Ok(Some(n.to_string())),
        Some(_) => Err(invalid("`bundle_id` must be a text.")),
    }
}

/// `POST /v1/content/{guid}/deploy` `{bundle_id, activate?}`.
pub async fn deploy(caller: &Caller<'_>, guid: &str, body: &[u8]) -> Result<Value, ConnectError> {
    let space = content::find(caller, guid).await?;
    let body = object(body)?;
    match body.get("activate") {
        None | Some(Value::Null | Value::Bool(true)) => {}
        Some(Value::Bool(false)) => {
            return Err(ConnectError::new(
                StatusCode::BAD_REQUEST,
                CODE_OTHER,
                DRAFT_TEXT,
            ));
        }
        Some(_) => return Err(invalid("`activate` must be true or false.")),
    }
    let Some(id) = bundle_id(&body)? else {
        return Err(invalid(
            "Name the uploaded bundle in `bundle_id`. Upload the bundle first: this server \
             deploys only a bundle uploaded for this content.",
        ));
    };
    // A bundle id this server never gave is one that is not held.
    let id: ForeignBundleId = id.parse().map_err(|_| ConnectError::not_found())?;
    let request = CreateDeployment {
        bundle_id: None,
        foreign_bundle_id: Some(id),
        keep_settings: true,
        clean_build: false,
        from_source: None,
        wait: false,
    };
    let request = serde_json::to_value(&request).map_err(|_| unreadable())?;
    let answer = caller
        .send(Method::POST, &deployments_path(&space.name), Some(request))
        .await?;
    let deployment: Deployment = serde_json::from_value(answer.body).map_err(|_| unreadable())?;
    Ok(json!({ "task_id": deployment.id.to_string() }))
}

fn unreadable() -> ConnectError {
    ConnectError::new(
        StatusCode::INTERNAL_SERVER_ERROR,
        CODE_OTHER,
        "hub.error: The Hub's answer to the deployment could not be read. Try again.",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bundle_id_is_a_text_or_a_number() {
        let o = object(br#"{"bundle_id": "abc"}"#).unwrap();
        assert_eq!(bundle_id(&o).unwrap().as_deref(), Some("abc"));
        let o = object(br#"{"bundle_id": 2}"#).unwrap();
        assert_eq!(bundle_id(&o).unwrap().as_deref(), Some("2"));
        let o = object(br#"{"bundle_id": null}"#).unwrap();
        assert_eq!(bundle_id(&o).unwrap(), None);
        let o = object(br#"{"bundle_id": [1]}"#).unwrap();
        assert!(bundle_id(&o).is_err());
    }
}
