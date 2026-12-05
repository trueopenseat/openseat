//! The one place where a name is put into SQL text (stage 5, P4).
//!
//! Every value the store sends is a bound parameter, and every statement
//! is a text written in the source. Only a few tools must name a table or
//! a column that is known only at run time (`db copy` and the comparison of
//! schemas); they quote it here, and only a name that cannot need quoting
//! is accepted.

/// `name` in double quotes, if it is a name of the store's own kind:
/// lower-case ASCII letters, digits and `_`, not starting with a digit.
/// `None` for anything else, the empty text included.
pub fn quoted(name: &str) -> Option<String> {
    let mut chars = name.chars();
    let first = chars.next()?;
    let plain = |c: char| c.is_ascii_lowercase() || c == '_';
    if !plain(first) || !chars.all(|c| plain(c) || c.is_ascii_digit()) {
        return None;
    }
    Some(format!("\"{name}\""))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_plain_names_are_quoted() {
        assert_eq!(quoted("users").as_deref(), Some("\"users\""));
        assert_eq!(quoted("only").as_deref(), Some("\"only\""));
        assert_eq!(quoted("_x9").as_deref(), Some("\"_x9\""));
        for refused in [
            "a\"b", "A", "a b", "a;b", "", "9a", "a-b", "é", "a.b", "users\0",
        ] {
            assert_eq!(quoted(refused), None, "{refused:?}");
        }
    }
}
