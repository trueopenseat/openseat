//! Names of entries: which are accepted, and how one is shown.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;

/// How many bytes of a name a message shows. A longer name is cut.
const SHOWN: usize = 512;

/// A name of one entry: not empty, not `.` or `..`, no `/`, no NUL.
pub(crate) fn is_single(name: &[u8]) -> bool {
    !name.is_empty() && name != b"." && name != b".." && !name.contains(&b'/') && !name.contains(&0)
}

/// Whether the bytes hold a control character (a newline among them),
/// which no accepted name or link target may hold: such a name could
/// forge a line of a log or of a record that names it.
pub(crate) fn has_control(bytes: &[u8]) -> bool {
    bytes.iter().any(|b| *b < 0x20 || *b == 0x7f)
}

/// The bytes as printable text: every byte that is not printable ASCII
/// is escaped (`\n`, `\x01`, `\xc3`), and a long name is cut.
pub(crate) fn show(bytes: &[u8]) -> String {
    let mut out = String::new();
    for b in bytes.iter().take(SHOWN) {
        out.extend(std::ascii::escape_default(*b).map(char::from));
    }
    if bytes.len() > SHOWN {
        out.push_str("...");
    }
    out
}

/// A path of names, shown.
pub(crate) fn show_path(parts: &[&[u8]]) -> String {
    let mut joined = Vec::new();
    for (n, part) in parts.iter().enumerate() {
        if n > 0 {
            joined.push(b'/');
        }
        joined.extend_from_slice(part);
        if joined.len() > SHOWN {
            break;
        }
    }
    show(&joined)
}

pub(crate) fn os(name: &OsStr) -> &[u8] {
    name.as_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_is_one_plain_part() {
        for good in [&b"a"[..], b"a b", b".hidden", b"..x", b"\xff"] {
            assert!(is_single(good), "{good:?}");
        }
        for bad in [&b""[..], b".", b"..", b"a/b", b"/", b"a\0b"] {
            assert!(!is_single(bad), "{bad:?}");
        }
    }

    #[test]
    fn a_name_is_shown_as_printable_text() {
        assert_eq!(show(b"a\nb"), "a\\nb");
        assert_eq!(show(b"\x01\xc3"), "\\x01\\xc3");
        assert_eq!(show(b"plain name"), "plain name");
        let long = vec![b'x'; 2000];
        assert_eq!(show(&long).len(), SHOWN + 3);
        assert_eq!(show_path(&[b"a", b"b\n"]), "a/b\\n");
        assert!(has_control(b"a\nb"));
        assert!(has_control(b"\x7f"));
        assert!(!has_control("é".as_bytes()));
    }
}
