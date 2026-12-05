//! Text that one of the two databases would refuse (stage 5, C39).
//!
//! PostgreSQL refuses the character U+0000 (NUL) in text, and cannot index
//! a value of more than about 2700 bytes that does not compress. SQLite
//! stores both. So that the Hub behaves the same on both databases, such
//! text is refused where it comes in, before it reaches either: U+0000 in
//! any text from outside, and more than [`MAX_INDEXED_BYTES`] in a value
//! that lands in an indexed column. What is already stored is read and
//! served as before; only new writes are refused.

use crate::error::{Error, ErrorCode, Result};

/// The most bytes of a value from outside that lands in an indexed text
/// column: names of users, groups, spaces, secrets and integrations,
/// identities, SAML assertion ids, the user names of sign-in attempts,
/// addresses and variant names. Two such values in one index stay under
/// the limit of PostgreSQL's indexes.
pub const MAX_INDEXED_BYTES: usize = 1024;

/// Why `text` cannot be stored anywhere, or `None`: it holds U+0000.
pub fn nul_problem(text: &str) -> Option<&'static str> {
    text.contains('\0')
        .then_some("holds the character U+0000 (NUL), which the Hub does not store; remove it")
}

/// Why `text` cannot be stored in an indexed column, or `None`: it holds
/// U+0000, or is longer than [`MAX_INDEXED_BYTES`].
pub fn indexed_problem(text: &str) -> Option<&'static str> {
    nul_problem(text).or_else(|| {
        (text.len() > MAX_INDEXED_BYTES)
            .then_some("is longer than 1024 bytes, the most the Hub stores in a name; shorten it")
    })
}

/// Refuses a text that holds U+0000, with `request.invalid` naming
/// `field`. The value itself is never part of the message.
pub fn refuse_nul(text: &str, field: &str) -> Result<()> {
    match nul_problem(text) {
        Some(why) => Err(Error::new(
            ErrorCode::RequestInvalid,
            format!("`{field}` {why}."),
        )),
        None => Ok(()),
    }
}

/// Refuses a value for an indexed column that holds U+0000 or is longer
/// than [`MAX_INDEXED_BYTES`], with `request.invalid` naming `field`. The
/// value itself is never part of the message.
pub fn cap_indexed(text: &str, field: &str) -> Result<()> {
    match indexed_problem(text) {
        Some(why) => Err(Error::new(
            ErrorCode::RequestInvalid,
            format!("`{field}` {why}."),
        )),
        None => Ok(()),
    }
}

/// Whether a JSON text holds U+0000 in a string, written as the escape
/// `\u0000`. Raw control characters cannot appear in valid JSON, and a
/// backslash only inside a string, where it starts an escape; so a scan
/// that skips each escape whole finds exactly the strings that would hold
/// U+0000 once parsed. Invalid JSON is the parser's to refuse.
pub fn json_holds_nul(json: &[u8]) -> bool {
    let mut at = 0;
    while at < json.len() {
        if json[at] == b'\\' {
            if json.get(at + 1..at + 6) == Some(b"u0000") {
                return true;
            }
            // The backslash and the character it escapes.
            at += 2;
        } else {
            at += 1;
        }
    }
    false
}

/// Whether a TOML value holds U+0000 in a string or a key, at any depth.
pub fn toml_holds_nul(value: &toml::Value) -> bool {
    match value {
        toml::Value::String(text) => text.contains('\0'),
        toml::Value::Array(items) => items.iter().any(toml_holds_nul),
        toml::Value::Table(table) => table_holds_nul(table),
        _ => false,
    }
}

/// Whether a TOML table holds U+0000 in a string or a key, at any depth.
pub fn table_holds_nul(table: &toml::Table) -> bool {
    table
        .iter()
        .any(|(key, value)| key.contains('\0') || toml_holds_nul(value))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_nul_is_refused_anywhere_and_named_by_its_field() {
        assert!(refuse_nul("plain", "name").is_ok());
        for text in ["\0", "a\0", "\0b", "a\0b"] {
            let e = refuse_nul(text, "name").unwrap_err();
            assert_eq!(e.code, ErrorCode::RequestInvalid);
            assert!(e.message.contains("`name`"), "{}", e.message);
            assert!(e.message.contains("U+0000"), "{}", e.message);
        }
    }

    #[test]
    fn an_indexed_value_has_at_most_1024_bytes() {
        assert!(cap_indexed(&"a".repeat(1024), "name").is_ok());
        // Bytes, not characters: 512 two-byte characters are 1024 bytes.
        assert!(cap_indexed(&"é".repeat(512), "name").is_ok());
        assert!(cap_indexed(&"é".repeat(513), "name").is_err());
        let e = cap_indexed(&"a".repeat(1025), "secret name").unwrap_err();
        assert_eq!(e.code, ErrorCode::RequestInvalid);
        assert!(e.message.contains("`secret name`"), "{}", e.message);
        assert!(!e.message.contains("aaaa"), "{}", e.message);
        assert!(cap_indexed("a\0", "name").is_err());
    }

    #[test]
    fn json_with_an_escaped_nul_is_found_and_nothing_else() {
        assert!(json_holds_nul(br#"{"name":"a\u0000b"}"#));
        assert!(json_holds_nul(br#"["\u0000"]"#));
        assert!(json_holds_nul(br#"{"a\u0000":1}"#));
        // An escaped backslash followed by the letters is no NUL.
        assert!(!json_holds_nul(br#"{"name":"a\\u0000b"}"#));
        assert!(json_holds_nul(br#"{"name":"a\\\u0000b"}"#));
        assert!(!json_holds_nul(br#"{"name":"\u0001"}"#));
        assert!(!json_holds_nul(br#"{"name":"\u0100"}"#));
        assert!(!json_holds_nul(b"{}"));
        assert!(!json_holds_nul(br#"{"a":"\\"}"#));
        // The escape cut off at the end of the input.
        assert!(!json_holds_nul(br#""\u000"#));
        // And the parser agrees on what it reads.
        for (json, nul) in [
            (r#"{"a":"x\u0000"}"#, true),
            (r#"{"a":"x\\u0000"}"#, false),
            (r#"{"a":"x\\\\\u0000"}"#, true),
        ] {
            let parsed: serde_json::Value = serde_json::from_str(json).unwrap();
            assert_eq!(parsed["a"].as_str().unwrap().contains('\0'), nul, "{json}");
            assert_eq!(json_holds_nul(json.as_bytes()), nul, "{json}");
        }
    }

    #[test]
    fn toml_with_a_nul_is_found_at_any_depth() {
        let table: toml::Table = "a = \"x\\u0000\"".parse().unwrap();
        assert!(table_holds_nul(&table));
        let table: toml::Table = "[t]\nb = [\"ok\", \"\\u0000\"]".parse().unwrap();
        assert!(table_holds_nul(&table));
        let table: toml::Table = "\"k\\u0000\" = 1".parse().unwrap();
        assert!(table_holds_nul(&table));
        // A literal string has no escapes.
        let table: toml::Table = "a = '\\u0000'".parse().unwrap();
        assert!(!table_holds_nul(&table));
    }
}
