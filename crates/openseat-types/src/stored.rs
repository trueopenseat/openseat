//! Stored JSON that keeps the fields this release does not know (stage 5,
//! C13, piece 5.2e2).
//!
//! During a rolling upgrade a row may have been written by the next
//! release, with a field this release has no name for. This release must
//! read the row, and when it writes the row again it must not drop the
//! field.
//!
//! Which is which:
//!
//! * **Input stays strict.** The project file, the requests of the API and
//!   the Hub's own configuration refuse a field they do not know, by
//!   `deny_unknown_fields` on the types themselves: a typing mistake is
//!   an error, not a setting that does nothing. Nothing here changes that.
//! * **What is stored and written again keeps what it does not know.** The
//!   settings of a space are the one stored type that is read, changed and
//!   written again and refuses unknown fields. [`parse`] reads stored text
//!   with the type's own strictness, takes out each unknown field it
//!   names, and returns them; [`keep`] puts them back into the value this
//!   release writes. A row's JSON that holds only maps, lists and
//!   free-form values (an event's detail, a run's values, a node's
//!   fingerprints) keeps everything by construction. Rows that are
//!   written once and never again (a version's plan, settings and
//!   declarations) stay as they are and are read strictly: a version this
//!   release does not understand is not run (C13).
//!
//! The unknown fields are found by the type itself, not by a list that
//! could drift from it: the strict parse names the first field it
//! refuses, the field is taken out, and the parse goes on.

use serde::de::DeserializeOwned;
use serde_json::Value;

/// A field that the type did not know, with where it was.
#[derive(Clone, Debug, PartialEq)]
pub struct Unknown {
    /// The keys of the objects that hold it, from the root; the last is
    /// the field's own name. Lists are not entered.
    pub path: Vec<String>,
    pub value: Value,
}

/// A stored value read with the type's strictness, and the fields the type
/// refused.
#[derive(Debug)]
pub struct Stored<T> {
    pub value: T,
    pub unknown: Vec<Unknown>,
}

/// The most unknown fields one value may hold; a value beyond this is not
/// one a release wrote.
const LIMIT: usize = 64;

/// Reads `text` as a `T`. A field that `T` refuses as unknown is taken out
/// and returned in `unknown`; any other fault is an error, as for a plain
/// parse.
///
/// Two objects of one type that both hold an unknown field of one name are
/// read in the order the type meets them; the result is checked, and a
/// field taken out that the type knows makes it an error.
pub fn parse<T: DeserializeOwned>(text: &str) -> Result<Stored<T>, serde_json::Error> {
    let mut value: Value = serde_json::from_str(text)?;
    let mut unknown = Vec::new();
    loop {
        let refusal = match serde_json::from_value::<T>(value.clone()) {
            Ok(parsed) => {
                // Each field taken out must still be one the type refuses,
                // put back alone: one it accepts was known, and taken out
                // by mistake.
                for field in &unknown {
                    let mut again = value.clone();
                    keep(&mut again, std::slice::from_ref(field), |_| true);
                    if serde_json::from_value::<T>(again).is_ok() {
                        return Err(refusal_of_unclear_field(field));
                    }
                }
                return Ok(Stored {
                    value: parsed,
                    unknown,
                });
            }
            Err(e) => e,
        };
        let message = refusal.to_string();
        let Some(name) = unknown_field_name(&message) else {
            return Err(refusal);
        };
        if unknown.len() >= LIMIT {
            return Err(refusal);
        }
        let mut found = None;
        let mut first = None;
        for path in holders(&value, name) {
            let mut trial = value.clone();
            let taken = take(&mut trial, &path, name);
            let same = match serde_json::from_value::<T>(trial.clone()) {
                Ok(_) => false,
                Err(e) => e.to_string() == message,
            };
            if first.is_none() {
                first = Some((path.clone(), trial.clone(), taken.clone()));
            }
            if !same {
                found = Some((path, trial, taken));
                break;
            }
        }
        // Two objects of one type that both hold the field: taking out one
        // does not change what the type says. The first, which is the one
        // the type met first, is taken, and the check at the end refuses
        // the value if that was a field the type knows.
        let Some((mut path, trial, taken)) = found.or(first) else {
            return Err(refusal);
        };
        value = trial;
        path.push(name.to_owned());
        unknown.push(Unknown {
            path,
            value: taken.unwrap_or(Value::Null),
        });
    }
}

fn refusal_of_unclear_field(field: &Unknown) -> serde_json::Error {
    <serde_json::Error as serde::de::Error>::custom(format!(
        "the field `{}` cannot be told from one the type knows",
        field.path.join(".")
    ))
}

/// The name that serde's refusal of an unknown field gives.
fn unknown_field_name(message: &str) -> Option<&str> {
    let rest = message.strip_prefix("unknown field `")?;
    rest.split('`').next()
}

/// The paths of the objects that hold a key `name`, from the root, with
/// the keys on the way.
fn holders(value: &Value, name: &str) -> Vec<Vec<String>> {
    fn walk(value: &Value, name: &str, at: &mut Vec<String>, out: &mut Vec<Vec<String>>) {
        if let Value::Object(map) = value {
            if map.contains_key(name) {
                out.push(at.clone());
            }
            for (key, inner) in map {
                at.push(key.clone());
                walk(inner, name, at, out);
                at.pop();
            }
        }
    }
    let mut out = Vec::new();
    walk(value, name, &mut Vec::new(), &mut out);
    out
}

fn object_at<'a>(value: &'a mut Value, path: &[String]) -> Option<&'a mut Value> {
    let mut at = value;
    for key in path {
        at = at.as_object_mut()?.get_mut(key)?;
    }
    Some(at)
}

fn take(value: &mut Value, path: &[String], name: &str) -> Option<Value> {
    object_at(value, path)?.as_object_mut()?.remove(name)
}

/// Puts the unknown fields into `new`, the value this release writes: a
/// field goes back unless this release wrote one of that name there. An
/// object that this release left out (it writes nothing for settings that
/// are all default) is made again to hold them, except where `may_make`
/// says no.
pub fn keep(new: &mut Value, unknown: &[Unknown], may_make: impl Fn(&[String]) -> bool) {
    for field in unknown {
        put(new, &field.path, 0, &field.value, &may_make);
    }
}

/// Puts `value` at `path[at..]` below `object`.
fn put(
    object: &mut Value,
    path: &[String],
    at: usize,
    value: &Value,
    may_make: &impl Fn(&[String]) -> bool,
) {
    let Some(map) = object.as_object_mut() else {
        return;
    };
    let key = &path[at];
    if at + 1 == path.len() {
        map.entry(key.clone()).or_insert_with(|| value.clone());
        return;
    }
    if !map.contains_key(key) {
        if !may_make(&path[..=at]) {
            return;
        }
        map.insert(key.clone(), Value::Object(serde_json::Map::new()));
    }
    if let Some(inner) = map.get_mut(key) {
        put(inner, path, at + 1, value, may_make);
    }
}

/// The text to write for `new`, with the unknown fields of `old`, the text
/// the row has now, put back. `old` that cannot be read leaves `new` as
/// it is; so does `old` with no unknown field.
pub fn write<T: DeserializeOwned + serde::Serialize>(
    new: &T,
    old: Option<&str>,
    may_make: impl Fn(&[String]) -> bool,
) -> String {
    let unknown = old
        .and_then(|text| parse::<T>(text).ok())
        .map(|stored| stored.unknown)
        .unwrap_or_default();
    if unknown.is_empty() {
        return serde_json::to_string(new).expect("stored values serialise to JSON");
    }
    let mut value = serde_json::to_value(new).expect("stored values serialise to JSON");
    keep(&mut value, &unknown, may_make);
    value.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::{Deserialize, Serialize};

    #[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Inner {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        a: Option<u32>,
    }

    #[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Outer {
        #[serde(default)]
        inner: Inner,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        a: Option<u32>,
        #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
        named: std::collections::BTreeMap<String, Inner>,
    }

    fn any(_: &[String]) -> bool {
        true
    }

    #[test]
    fn unknown_fields_are_found_where_they_are() {
        let read =
            parse::<Outer>(r#"{"inner":{"a":1,"b":2},"c":{"d":3},"named":{"x":{"e":4}}}"#).unwrap();
        assert_eq!(read.value.inner.a, Some(1));
        let mut paths: Vec<Vec<String>> = read.unknown.iter().map(|u| u.path.clone()).collect();
        paths.sort();
        assert_eq!(
            paths,
            [vec!["c"], vec!["inner", "b"], vec!["named", "x", "e"]]
        );
    }

    #[test]
    fn a_name_that_is_known_elsewhere_is_not_taken() {
        // `a` is known at the root and in `inner`; it is unknown in `named.x`
        // only if the type says so, and here it is known there too.
        let read = parse::<Outer>(r#"{"a":1,"inner":{"a":2,"zz":9}}"#).unwrap();
        assert_eq!(read.value.a, Some(1));
        assert_eq!(read.value.inner.a, Some(2));
        assert_eq!(read.unknown.len(), 1);
        assert_eq!(read.unknown[0].path, ["inner", "zz"]);
        // The same unknown name at the root and in `inner` is told apart by
        // the types' own refusals.
        let both = parse::<Outer>(r#"{"zz":1,"inner":{"zz":2}}"#).unwrap();
        assert_eq!(both.unknown.len(), 2);
        // The same unknown name in two objects of one type: both are taken.
        let two = parse::<Outer>(r#"{"named":{"x":{"zz":1},"y":{"zz":2}}}"#).unwrap();
        assert_eq!(two.unknown.len(), 2);
        assert_eq!(two.value.named.len(), 2);
    }

    #[test]
    fn what_this_release_writes_keeps_what_it_did_not_know() {
        let old = r#"{"inner":{"a":1,"b":2},"c":{"d":3}}"#;
        let mut new = Outer::default();
        new.inner.a = Some(7);
        let text = write(&new, Some(old), any);
        let value: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["inner"]["a"], 7, "this release's own value wins");
        assert_eq!(value["inner"]["b"], 2);
        assert_eq!(value["c"]["d"], 3);
    }

    #[test]
    fn a_field_this_release_writes_is_not_put_back_over_it() {
        // An unknown field of the old text whose name this release now
        // writes, because the value it has now is its own.
        let old = r#"{"inner":{"a":1,"b":2}}"#;
        let mut new = Outer::default();
        new.inner.a = None;
        let text = write(&new, Some(old), any);
        let value: Value = serde_json::from_str(&text).unwrap();
        assert!(value["inner"].get("a").is_none());
        assert_eq!(value["inner"]["b"], 2);
    }

    #[test]
    fn nothing_is_made_where_the_caller_says_no() {
        let old = r#"{"named":{"x":{"e":4}}}"#;
        let new = Outer::default();
        let text = write(&new, Some(old), |path| {
            path.first().map(String::as_str) != Some("named")
        });
        let value: Value = serde_json::from_str(&text).unwrap();
        assert!(value.get("named").is_none(), "{text}");
    }

    #[test]
    fn text_that_is_not_a_value_of_the_type_is_an_error_as_before() {
        assert!(parse::<Outer>(r#"{"a":"text"}"#).is_err());
        assert!(parse::<Outer>("{").is_err());
    }
}
