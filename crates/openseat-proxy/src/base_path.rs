//! The base-path header: a request header of the content type's choosing
//! in which the proxy tells the application the path prefix it is served
//! under. An unstable part of the content-type interface.

use http::header::{HeaderMap, HeaderName, HeaderValue};
use openseat_types::plan::base_path_header_refused;

/// Sets the header `name` of a request that goes to an instance to
/// `prefix`: the path prefix of the space's address without a slash at
/// its end, and empty where the space is served at the root of a host.
///
/// Whatever the browser sent under the name is removed first, so that
/// the application reads the Hub's value and never a client's. A name
/// the plan could not have named (a header of the connection, of the Hub
/// or of the viewer's identity) is not touched at all: the check of the
/// plan is repeated here, because this is where it matters.
pub fn set(headers: &mut HeaderMap, name: &str, prefix: &str) {
    if base_path_header_refused(name).is_some() {
        return;
    }
    let Ok(name) = HeaderName::from_bytes(name.as_bytes()) else {
        return;
    };
    // The client's values go first, whatever becomes of the Hub's: a
    // prefix that cannot be a header value leaves no header, not the
    // client's.
    headers.remove(&name);
    if let Ok(value) = HeaderValue::from_str(prefix) {
        headers.insert(name, value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn values(headers: &HeaderMap, name: &str) -> Vec<String> {
        headers
            .get_all(name)
            .iter()
            .map(|v| v.to_str().unwrap().to_owned())
            .collect()
    }

    #[test]
    fn the_header_replaces_every_value_the_client_sent() {
        let mut headers = HeaderMap::new();
        headers.append("x-script-name", HeaderValue::from_static("/admin"));
        headers.append("X-Script-Name", HeaderValue::from_static("/other"));
        set(&mut headers, "X-Script-Name", "/s/sales");
        assert_eq!(values(&headers, "x-script-name"), ["/s/sales"]);
        // At the root of a host the header is there, and empty.
        set(&mut headers, "X-Script-Name", "");
        assert_eq!(values(&headers, "x-script-name"), [""]);
    }

    #[test]
    fn a_header_with_a_meaning_of_its_own_is_never_written() {
        for name in [
            "Host",
            "Connection",
            "Cookie",
            "Authorization",
            "X-Forwarded-For",
            "X-Openseat-User",
            "X-Remote-User",
            "Transfer-Encoding",
            "not a name",
            "",
        ] {
            let mut headers = HeaderMap::new();
            if let Ok(known) = HeaderName::from_bytes(name.as_bytes()) {
                headers.insert(known, HeaderValue::from_static("kept"));
            }
            let before = headers.clone();
            set(&mut headers, name, "/s/sales");
            assert_eq!(headers, before, "{name}");
        }
    }

    #[test]
    fn a_prefix_that_is_not_a_header_value_is_not_written() {
        let mut headers = HeaderMap::new();
        set(&mut headers, "X-Script-Name", "/s/a\r\nHost: evil");
        assert!(headers.is_empty());
        // And what the client sent under the name does not stay in its
        // place.
        headers.append("x-script-name", HeaderValue::from_static("/admin"));
        headers.append("x-script-name", HeaderValue::from_static("/other"));
        set(&mut headers, "X-Script-Name", "/s/a\r\nHost: evil");
        assert!(headers.is_empty(), "{headers:?}");
    }
}
