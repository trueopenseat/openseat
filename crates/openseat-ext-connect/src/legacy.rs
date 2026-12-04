//! The unversioned `applications` requests that R's `rsconnect` and
//! RStudio still send (§2): the lookup of a name before a first deployment,
//! and `applications/{id}` for a record without a guid.

use crate::content::{self, invalid, legacy_item};
use crate::error::ConnectError;
use crate::inner::Caller;
use openseat_types::api::spaces::{OWNER_ME, SpaceListQuery};
use openseat_types::api::users::{ME, User};
use serde_json::{Value, json};

/// The most items one answer holds, whatever `count` asks for.
pub const MAX_COUNT: usize = 1000;

/// The items of an answer when `count` is not given.
const DEFAULT_COUNT: usize = 100;

/// The query of `GET /applications`.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Query {
    /// `filter=account_id:<n>`: only the content of user `n`.
    pub account_id: Option<i64>,
    /// `filter=name:<name>`: only content of this name, exactly.
    pub name: Option<String>,
    pub count: usize,
    pub start: usize,
}

/// One `%xx`-and-`+` decoded component of a query. `None` if it is not
/// UTF-8 or has a broken escape.
pub(crate) fn decode(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' => {
                let hex = text.get(i + 1..i + 3)?;
                out.push(u8::from_str_radix(hex, 16).ok()?);
                i += 2;
            }
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8(out).ok()
}

/// A number of the query, bounded.
fn number(value: &str, what: &str) -> Result<usize, ConnectError> {
    if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
        return Err(invalid(&format!("`{what}` must be a whole number.")));
    }
    value
        .parse::<usize>()
        .map_err(|_| invalid(&format!("`{what}` is too large.")))
}

/// Reads the query of `GET /applications`. An unknown filter is `400`;
/// other unknown parameters, such as `cont`, are ignored.
pub fn parse(query: Option<&str>) -> Result<Query, ConnectError> {
    let mut out = Query {
        count: DEFAULT_COUNT,
        ..Query::default()
    };
    for pair in query
        .unwrap_or_default()
        .split('&')
        .filter(|p| !p.is_empty())
    {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        let (Some(key), Some(value)) = (decode(key), decode(value)) else {
            return Err(invalid("The query could not be read."));
        };
        match key.as_str() {
            "filter" => match value.split_once(':') {
                Some(("account_id", n)) => {
                    let n = n
                        .parse::<i64>()
                        .map_err(|_| invalid("The filter `account_id` takes a number."))?;
                    // Two different accounts match nothing.
                    if out.account_id.is_some_and(|a| a != n) {
                        out.account_id = Some(-1);
                    } else {
                        out.account_id = Some(n);
                    }
                }
                Some(("name", name)) => {
                    if out.name.as_deref().is_some_and(|a| a != name) {
                        return Err(invalid("Only one `name` filter can be given."));
                    }
                    out.name = Some(name.to_owned());
                }
                _ => {
                    return Err(invalid(
                        "This server takes only the filters `account_id:<number>` and \
                         `name:<name>`.",
                    ));
                }
            },
            "count" => out.count = number(&value, "count")?.clamp(1, MAX_COUNT),
            "start" => out.start = number(&value, "start")?,
            _ => {}
        }
    }
    Ok(out)
}

/// `GET /applications?filter=…&count=&start=&cont=`: the caller's own
/// extension-made spaces. A filter of another user's number gives an empty
/// list.
pub async fn list(caller: &Caller<'_>, query: Option<&str>) -> Result<Value, ConnectError> {
    let query = parse(query)?;
    let mut found = Vec::new();
    let mismatched = match query.account_id {
        Some(n) => {
            let me: User = serde_json::from_value(caller.get(ME.path).await?).map_err(|_| {
                ConnectError::new(
                    axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                    crate::error::CODE_OTHER,
                    "hub.error: The Hub's account answer could not be read. Try again.",
                )
            })?;
            me.number != Some(n)
        }
        None => false,
    };
    let name_ok = query
        .name
        .as_deref()
        .is_none_or(crate::names::external_name_ok);
    if !mismatched && name_ok {
        found = content::own(caller, query.name.as_deref()).await?;
    } else if query.account_id.is_none() {
        // Nothing was asked of the Hub yet: the key is still checked.
        crate::users::current(caller, false).await?;
    }
    let total = found.len();
    let items: Vec<Value> = found
        .iter()
        .skip(query.start)
        .take(query.count)
        .map(legacy_item)
        .collect();
    Ok(json!({
        "applications": items,
        "count": items.len(),
        "total": total,
        "continuation": (query.start.saturating_add(query.count)).to_string(),
    }))
}

/// `GET /applications/{id}`: the caller's own content item of that number.
pub async fn get(caller: &Caller<'_>, id: &str) -> Result<Value, ConnectError> {
    let valid = !id.is_empty() && id.len() <= 18 && id.bytes().all(|b| b.is_ascii_digit());
    let Some(id) = valid.then(|| id.parse::<i64>().ok()).flatten() else {
        return Err(ConnectError::not_found());
    };
    let query = SpaceListQuery {
        owner: Some(OWNER_ME.to_owned()),
        external_id: Some(id),
        ..SpaceListQuery::default()
    };
    content::list_spaces(caller, query)
        .await?
        .into_iter()
        .find(|s| s.external.as_ref().is_some_and(|e| e.id == id))
        .map(|s| legacy_item(&s))
        .ok_or_else(ConnectError::not_found)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn r_s_query_is_read() {
        let q = parse(Some(
            "filter=account_id:7&filter=name:rshiny&count=100&start=0&cont=",
        ))
        .unwrap();
        assert_eq!(
            q,
            Query {
                account_id: Some(7),
                name: Some("rshiny".into()),
                count: 100,
                start: 0,
            }
        );
        let q = parse(Some("filter=name%3AMy%20App&count=5000")).unwrap();
        assert_eq!(q.name.as_deref(), Some("My App"));
        assert_eq!(q.count, MAX_COUNT);
        assert_eq!(parse(None).unwrap().count, DEFAULT_COUNT);
        assert_eq!(parse(Some("count=0")).unwrap().count, 1);
        let q = parse(Some("filter=account_id:7&filter=account_id:8")).unwrap();
        assert_eq!(q.account_id, Some(-1));
    }

    #[test]
    fn unknown_filters_and_bad_numbers_are_refused() {
        for bad in [
            "filter=search:x",
            "filter=nothing",
            "filter=account_id:x",
            "count=-1",
            "start=x",
            "filter=name%ZZ",
            "filter=name:a&filter=name:b",
        ] {
            let err = parse(Some(bad)).unwrap_err();
            assert_eq!(err.status.as_u16(), 400, "{bad}");
        }
    }

    #[test]
    fn decoding_is_strict() {
        assert_eq!(decode("a+b%2Fc").as_deref(), Some("a b/c"));
        assert_eq!(decode("%"), None);
        assert_eq!(decode("%ff"), None);
    }
}
