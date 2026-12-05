//! A content item's environment variables (§2, C22). They are the space's
//! secrets: set and removed through the Hub's batch request, as one change
//! of the space, and listed by name only. A value never leaves the Hub,
//! and never appears in an answer or an error of the extension.

use crate::content::{self, invalid};
use crate::error::{CODE_OTHER, ConnectError};
use crate::inner::Caller;
use axum::http::{Method, StatusCode};
use openseat_types::api::secrets::{self, SecretBatch, SecretSummary};
use openseat_types::api::{MAX_LIMIT, Page, PageQuery};
use openseat_types::id::SpaceId;
use openseat_types::settings::check_env_name;
use serde_json::Value;
use std::collections::BTreeMap;

/// The most variables one request may name: the most names of the Hub's
/// batch request.
pub const MAX_VARIABLES: usize = 100;

/// The most bytes of the body of a `PATCH`: [`MAX_VARIABLES`] values of a
/// generous size.
pub const MAX_BODY_BYTES: usize = 1024 * 1024;

/// The most names listed.
const MAX_LISTED: usize = 1000;
/// The longest name looked at; the Hub's own rule is far shorter.
const MAX_NAME: usize = 256;

/// What one `PATCH` sets (`Some`) and removes (`None`).
type Wanted = BTreeMap<String, Option<String>>;

/// Reads `[{"name": …, "value": …}]`; a `value` of `null` removes the
/// variable. The last mention of a name wins. Names are checked as the
/// Hub checks secret names. Nothing of a value is ever put in an error.
fn parse(body: &[u8]) -> Result<Wanted, ConnectError> {
    crate::content::refuse_nul(body)?;
    let Ok(Value::Array(entries)) = serde_json::from_slice::<Value>(body) else {
        return Err(invalid(
            "The body must be a JSON list of {\"name\": …, \"value\": …}.",
        ));
    };
    if entries.len() > MAX_VARIABLES {
        return Err(invalid(&format!(
            "At most {MAX_VARIABLES} variables can be set in one request."
        )));
    }
    let mut wanted = Wanted::new();
    for entry in entries {
        let Value::Object(mut entry) = entry else {
            return Err(invalid(
                "Each variable must be an object {\"name\": …, \"value\": …}.",
            ));
        };
        let Some(Value::String(name)) = entry.remove("name") else {
            return Err(invalid("Each variable needs a `name`, a text."));
        };
        if name.len() > MAX_NAME {
            return Err(invalid("A variable's name is too long."));
        }
        check_env_name(&name).map_err(|e| {
            let status = e
                .code
                .http_status()
                .and_then(|s| StatusCode::from_u16(s).ok())
                .unwrap_or(StatusCode::BAD_REQUEST);
            ConnectError::new(status, CODE_OTHER, e.to_string())
        })?;
        let value = match entry.remove("value") {
            Some(Value::String(value)) => Some(value),
            Some(Value::Null) => None,
            None => {
                return Err(invalid(&format!(
                    "`{name}` needs a `value`: a text, or null to remove it."
                )));
            }
            Some(_) => {
                return Err(invalid(&format!(
                    "The value of `{name}` must be a text, or null to remove it."
                )));
            }
        };
        wanted.insert(name, value);
    }
    Ok(wanted)
}

fn unreadable() -> ConnectError {
    ConnectError::new(
        StatusCode::INTERNAL_SERVER_ERROR,
        CODE_OTHER,
        "hub.error: The Hub's list of secrets could not be read. Try again.",
    )
}

/// The names of the space's secrets.
async fn names_of(
    caller: &Caller<'_>,
    path: &str,
) -> Result<std::collections::BTreeSet<String>, ConnectError> {
    let mut query = PageQuery {
        limit: Some(MAX_LIMIT),
        after: None,
    };
    let mut names = std::collections::BTreeSet::new();
    loop {
        let page: Page<SecretSummary> =
            serde_json::from_value(caller.get(&format!("{path}{}", query.to_query())).await?)
                .map_err(|_| unreadable())?;
        names.extend(page.items.into_iter().map(|s| s.name));
        match page.next {
            Some(next) if names.len() < MAX_LISTED => query.after = Some(next),
            _ => break,
        }
    }
    Ok(names)
}

fn listed(names: std::collections::BTreeSet<String>) -> Value {
    Value::Array(names.into_iter().map(Value::String).collect())
}

/// `GET /v1/content/{guid}/environment`: the names, never the values.
pub async fn get(caller: &Caller<'_>, guid: &str) -> Result<Value, ConnectError> {
    let space = content::find(caller, guid).await?;
    Ok(listed(
        names_of(caller, &secrets::secrets_path(&space.name)).await?,
    ))
}

/// `PATCH /v1/content/{guid}/environment`: all of the request become one
/// `PUT /spaces/{name}/secrets`, a change of the space that the Hub applies
/// after answering. The answer is the names as they are once that change
/// is done.
pub async fn update(caller: &Caller<'_>, guid: &str, body: &[u8]) -> Result<Value, ConnectError> {
    let id: SpaceId = guid.parse().map_err(|_| ConnectError::not_found())?;
    let wanted = parse(body)?;
    let space = content::find_id(caller, id).await?;
    let path = secrets::secrets_path(&space.name);
    let mut names = names_of(caller, &path).await?;
    if wanted.is_empty() {
        return Ok(listed(names));
    }
    let mut batch = SecretBatch::default();
    for (name, value) in wanted {
        match value {
            Some(value) => {
                names.insert(name.clone());
                batch.set.insert(name, value);
            }
            None => {
                names.remove(&name);
                batch.unset.push(name);
            }
        }
    }
    let body = serde_json::to_value(&batch).map_err(|_| unreadable())?;
    caller.send(Method::PUT, &path, Some(body)).await?;
    Ok(listed(names))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn variables_are_read_and_a_value_never_shows_in_an_error() {
        let wanted =
            parse(br#"[{"name": "A", "value": "one"}, {"name": "B", "value": null}, {"name": "A", "value": "two"}]"#)
                .unwrap();
        assert_eq!(wanted["A"].as_deref(), Some("two"));
        assert_eq!(wanted["B"], None);
        assert!(parse(b"[]").unwrap().is_empty());
        let secret = "hunter2-very-secret";
        for body in [
            format!(r#"[{{"name": "CONNECT_X", "value": "{secret}"}}]"#),
            format!(r#"[{{"name": "OPENSEAT_X", "value": "{secret}"}}]"#),
            format!(r#"[{{"name": "1BAD", "value": "{secret}"}}]"#),
            format!(r#"[{{"name": "OK", "value": ["{secret}"]}}]"#),
            format!(r#"[{{"value": "{secret}"}}]"#),
            format!(r#"{{"name": "OK", "value": "{secret}"}}"#),
            format!(r#"[{{"name": "OK", "value": "{secret}""#),
        ] {
            let err = parse(body.as_bytes()).unwrap_err();
            assert_eq!(err.status, StatusCode::BAD_REQUEST, "{body}");
            assert!(!err.error.contains(secret), "{}", err.error);
        }
        let err = parse(br#"[{"name": "CONNECT_SERVER", "value": "x"}]"#).unwrap_err();
        assert!(
            err.error.starts_with("settings.reserved_name:"),
            "{}",
            err.error
        );
        let many: Vec<_> = (0..=MAX_VARIABLES)
            .map(|n| serde_json::json!({"name": format!("V{n}"), "value": "x"}))
            .collect();
        assert!(parse(&serde_json::to_vec(&many).unwrap()).is_err());
    }
}
