//! Traefik's sticky cookie, as the Hub computes it for a Hub replica
//! (stage 6, piece 6.3-C; C63, U-E10).
//!
//! Traefik keeps a browser on a replica by a cookie of its own. Its value
//! is not a name the Hub may choose: it is the first 16 hexadecimal digits
//! of `sha256("http://<pod address>:<port>")`, the address and port of the
//! endpoint Traefik balances to. The Hub can compute it from a replica's
//! pod address, which the `get` of a Hub pod answers (C42), and the port
//! the replica listens on. The value changes when the replica's pod is
//! replaced, since the new pod has another address.
//!
//! This is Traefik's internal format, not a promise: an upgrade of Traefik
//! could change it. So the Hub uses a computed value only once a request
//! through the ingress with it reached the replica it names (the check of
//! `openseat_hub::sticky`), and `openseat-hub check` makes the same test.

use sha2::{Digest, Sha256};
use std::net::{IpAddr, SocketAddr};

/// How many hexadecimal digits of the digest Traefik keeps.
const DIGITS: usize = 16;

/// The value of Traefik's sticky cookie for the endpoint at `address` and
/// `port`. An IPv6 address is written in brackets, as Traefik writes the
/// endpoint's address in its URL.
pub fn cookie_value(address: IpAddr, port: u16) -> String {
    let url = format!("http://{}", SocketAddr::new(address, port));
    let digest = Sha256::digest(url.as_bytes());
    let mut text: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    text.truncate(DIGITS);
    text
}

/// The address of a Hub pod, from the API's answer to the `get` of that
/// pod, when the pod is the one recorded with `uid`. `Ok(None)` when the
/// answer is another pod of the name (a replacement has the same name and
/// another UID) or a pod that has no address yet; an error when the
/// answer has no UID or an address that is not one.
pub fn pod_address(pod: &serde_json::Value, uid: &str) -> Result<Option<IpAddr>, String> {
    let Some(found) = pod["metadata"]["uid"].as_str().filter(|u| !u.is_empty()) else {
        return Err("the pod was answered without a UID".to_owned());
    };
    if found != uid {
        return Ok(None);
    }
    match pod["status"]["podIP"].as_str() {
        None | Some("") => Ok(None),
        Some(text) => text
            .parse::<IpAddr>()
            .map(Some)
            .map_err(|_| format!("the pod's address `{text}` is not an address")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_value_is_the_first_sixteen_digits_of_the_digest_of_the_endpoint_url() {
        // sha256("http://192.0.2.10:8080") begins fe7ede2e879baccb.
        assert_eq!(
            cookie_value("192.0.2.10".parse().unwrap(), 8080),
            "fe7ede2e879baccb"
        );
        // sha256("http://[2001:db8::7]:8080") begins 309d4de295fde70e:
        // the brackets are part of what is hashed.
        assert_eq!(
            cookie_value("2001:db8::7".parse().unwrap(), 8080),
            "309d4de295fde70e"
        );
        // Another address or another port is another value.
        assert_ne!(
            cookie_value("192.0.2.11".parse().unwrap(), 8080),
            cookie_value("192.0.2.10".parse().unwrap(), 8080)
        );
        assert_ne!(
            cookie_value("192.0.2.10".parse().unwrap(), 8081),
            cookie_value("192.0.2.10".parse().unwrap(), 8080)
        );
    }

    #[test]
    fn a_pod_has_an_address_only_when_it_is_the_pod_recorded() {
        let pod = |uid: &str, ip: Option<&str>| {
            let mut pod = json!({"metadata": {"uid": uid}, "status": {}});
            if let Some(ip) = ip {
                pod["status"]["podIP"] = json!(ip);
            }
            pod
        };
        assert_eq!(
            pod_address(&pod("u1", Some("192.0.2.10")), "u1"),
            Ok(Some("192.0.2.10".parse().unwrap()))
        );
        // A replacement of the same name: not the replica recorded.
        assert_eq!(pod_address(&pod("u2", Some("192.0.2.10")), "u1"), Ok(None));
        // A pod not yet given an address.
        assert_eq!(pod_address(&pod("u1", None), "u1"), Ok(None));
        assert_eq!(pod_address(&pod("u1", Some("")), "u1"), Ok(None));
        // An answer that cannot be judged.
        assert!(pod_address(&json!({"status": {"podIP": "192.0.2.10"}}), "u1").is_err());
        assert!(pod_address(&pod("u1", Some("not-an-address")), "u1").is_err());
    }
}
