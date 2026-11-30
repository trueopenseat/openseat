//! Request ids. Every response carries one, and the same id is in the log
//! record and the trace of the request, so that a person who reports a
//! problem can name the request.

/// The header that carries the id, in lower case as HTTP/2 wants it.
pub const HEADER: &str = "x-openseat-request-id";

/// The longest incoming id that is kept.
pub const MAX_LEN: usize = 64;

/// A new id: a version 7 UUID, so that ids sort by time.
pub fn generate() -> String {
    uuid::Uuid::now_v7().to_string()
}

/// Whether an id from outside may be used as it is: 1 to 64 characters of
/// letters, digits, `-`, `_` and `.`. Anything else could break a log line
/// or a header, or fill the logs.
pub fn is_acceptable(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_LEN
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

/// The id of a request: the incoming one if it is acceptable, a new one
/// otherwise.
pub fn accept_or_generate(incoming: Option<&str>) -> String {
    match incoming {
        Some(id) if is_acceptable(id) => id.to_owned(),
        _ => generate(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn a_generated_id_is_acceptable_and_does_not_repeat() {
        let ids: HashSet<String> = (0..5000).map(|_| generate()).collect();
        assert_eq!(ids.len(), 5000);
        assert!(ids.iter().all(|id| is_acceptable(id) && id.len() == 36));
    }

    #[test]
    fn generated_ids_sort_by_time() {
        let first = generate();
        std::thread::sleep(std::time::Duration::from_millis(3));
        let second = generate();
        assert!(first < second, "{first} {second}");
    }

    #[test]
    fn a_short_incoming_id_of_safe_characters_is_kept() {
        for id in [
            "a",
            "abc-123",
            "0193a5b2-7c1e-7000-8000-000000000000",
            "A_b.9",
        ] {
            assert_eq!(accept_or_generate(Some(id)), id);
        }
        let longest = "x".repeat(MAX_LEN);
        assert_eq!(accept_or_generate(Some(&longest)), longest);
    }

    #[test]
    fn an_unsafe_or_long_incoming_id_is_replaced() {
        let too_long = "x".repeat(MAX_LEN + 1);
        for id in [
            "",
            " ",
            "a b",
            "a\r\nSet-Cookie: x=1",
            "a\nb",
            "a\0b",
            "a;b",
            "a\"b",
            "<script>",
            "a/b",
            "a%0d",
            "naïve",
            "a\tb",
            too_long.as_str(),
        ] {
            let got = accept_or_generate(Some(id));
            assert_ne!(got, id);
            assert!(is_acceptable(&got), "{got}");
        }
    }

    #[test]
    fn a_request_without_an_id_gets_one() {
        assert!(is_acceptable(&accept_or_generate(None)));
    }
}
