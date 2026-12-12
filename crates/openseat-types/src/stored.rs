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
//!   declarations) are not rewritten, so nothing is lost. They are read
//!   strictly: a version whose column this release cannot read is still
//!   listed, but it is marked as not understood, never run and never made
//!   active, and the node reports `node.version_unavailable` for it (C13,
//!   §7).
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
/// one a release wrote. It is far above what the next release adds to
/// every one of the most variants a space may have (32, each with several
/// new fields).
const LIMIT: usize = 512;

/// One try at reading: either the value and its unknown fields, a field
/// that was taken out and that the type knows (to be left alone in the
/// next try), or a refusal.
enum Try<T> {
    Done(Stored<T>),
    Known(Vec<String>),
    Refused(serde_json::Error),
}

/// Reads `text` as a `T`. A field that `T` refuses as unknown is taken out
/// and returned in `unknown`; any other fault is an error, as for a plain
/// parse.
///
/// Text with no unknown field costs one plain parse. Otherwise the fields
/// are found by the type's own refusals, one by one. Where the same name
/// is held by more than one object (a free-form map, say, that has a key
/// of that name) the first is taken; each field taken out is then put back
/// alone, and one that the type accepts there was known (a key of a
/// free-form value, say): it is left alone and the reading is done again.
pub fn parse<T: DeserializeOwned>(text: &str) -> Result<Stored<T>, serde_json::Error> {
    if let Ok(value) = serde_json::from_str::<T>(text) {
        return Ok(Stored {
            value,
            unknown: Vec::new(),
        });
    }
    let root: Value = serde_json::from_str(text)?;
    let mut known: Vec<Vec<String>> = Vec::new();
    loop {
        match attempt::<T>(&root, &known) {
            Try::Done(stored) => return Ok(stored),
            Try::Refused(e) => return Err(e),
            Try::Known(path) => {
                if known.len() >= LIMIT {
                    return Err(refusal_of_unclear_path(&path));
                }
                known.push(path);
            }
        }
    }
}

fn attempt<T: DeserializeOwned>(root: &Value, known: &[Vec<String>]) -> Try<T> {
    let mut value = root.clone();
    let mut unknown: Vec<Unknown> = Vec::new();
    loop {
        let refusal = match serde_json::from_value::<T>(value.clone()) {
            Ok(parsed) => {
                // Each field taken out must still be one the type refuses,
                // put back alone: one it accepts was known.
                for field in &unknown {
                    let mut again = value.clone();
                    keep(&mut again, std::slice::from_ref(field), |_| true);
                    if serde_json::from_value::<T>(again).is_ok() {
                        return Try::Known(field.path.clone());
                    }
                }
                return Try::Done(Stored {
                    value: parsed,
                    unknown,
                });
            }
            Err(e) => e,
        };
        let message = refusal.to_string();
        let Some(name) = unknown_field_name(&message) else {
            return Try::Refused(refusal);
        };
        if unknown.len() >= LIMIT {
            return Try::Refused(refusal);
        }
        let mut found = None;
        let mut first = None;
        for path in holders(&value, name) {
            let mut full = path.clone();
            full.push(name.to_owned());
            if known.contains(&full) {
                continue;
            }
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
        // Several objects hold the field and taking out one does not
        // change what the type says: the first is taken, and the check at
        // the end tells whether it was a field the type knows.
        let Some((mut path, trial, taken)) = found.or(first) else {
            return Try::Refused(refusal);
        };
        value = trial;
        path.push(name.to_owned());
        unknown.push(Unknown {
            path,
            value: taken.unwrap_or(Value::Null),
        });
    }
}

fn refusal_of_unclear_path(path: &[String]) -> serde_json::Error {
    <serde_json::Error as serde::de::Error>::custom(format!(
        "the field `{}` cannot be told from one the type knows",
        path.join(".")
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

    #[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct WithFree {
        #[serde(default)]
        free: std::collections::BTreeMap<String, serde_json::Value>,
        #[serde(default)]
        named: std::collections::BTreeMap<String, Inner>,
    }

    #[test]
    fn a_key_of_a_free_form_value_is_not_taken_for_an_unknown_field() {
        // `zz` is a key of the free-form map and an unknown field of two
        // objects of a known type: taking out one does not change what the
        // type says, and the free-form one comes first.
        let text = r#"{"free":{"zz":3},"named":{"x":{"zz":1},"y":{"zz":2}}}"#;
        let read = parse::<WithFree>(text).unwrap();
        assert_eq!(read.value.free["zz"], 3);
        let mut paths: Vec<Vec<String>> = read.unknown.iter().map(|u| u.path.clone()).collect();
        paths.sort();
        assert_eq!(paths, [vec!["named", "x", "zz"], vec!["named", "y", "zz"]]);
        let back: Value = serde_json::from_str(&write(&read.value, Some(text), any)).unwrap();
        assert_eq!(back["free"]["zz"], 3);
        assert_eq!(back["named"]["y"]["zz"], 2);
    }

    #[test]
    fn many_unknown_fields_are_read_and_kept() {
        let mut named = serde_json::Map::new();
        for i in 0..32 {
            named.insert(format!("v{i}"), serde_json::json!({"p": 1, "q": 2, "r": 3}));
        }
        let text = serde_json::json!({ "named": named }).to_string();
        let read = parse::<WithFree>(&text).unwrap();
        assert_eq!(read.unknown.len(), 96);
        assert!(write(&read.value, Some(&text), any).contains("\"r\":3"));
    }

    #[test]
    fn text_that_is_not_a_value_of_the_type_is_an_error_as_before() {
        assert!(parse::<Outer>(r#"{"a":"text"}"#).is_err());
        assert!(parse::<Outer>("{").is_err());
    }
}
