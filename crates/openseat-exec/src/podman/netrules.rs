//! The address rules of an allowed network (C92): the check before each
//! start of a container with an allowed network.
//!
//! The set-up puts `IPAddressDeny=` on the runtime user's manager
//! `user@<uid>.service` (every address of the host but loopback, the
//! link-local and metadata ranges) and [`DENIED_RANGES`] on its slice
//! `user-<uid>.slice`. Before each start the kind reads them with
//! `systemctl show`, which needs no privilege, and refuses the start with
//! `backend.runtime_refused` when an address of the host or a metadata
//! address is not denied, or when an allow list on the way (the manager's
//! unit, and every slice above it up to `-.slice`) opens what the rules
//! deny: systemd lets through what any allow list on the way allows.

use crate::backend::BoxFuture;
use openseat_types::podman::{
    DENIED_RANGES, METADATA_ADDRESSES, allowed_against_rules, uncovered_addresses,
};
use std::net::IpAddr;
use std::sync::Arc;

/// Reads one property of one unit, as `systemctl show --property=<p>
/// --value -- <unit>` prints it. Given, so that tests need no systemd.
pub type Show =
    Arc<dyn Fn(String, &'static str) -> BoxFuture<'static, Result<String, String>> + Send + Sync>;

/// How long one `systemctl show` may take (C134(7)): past it the call is
/// killed and its answer is a failure, which refuses what needed it.
pub const SYSTEMCTL_LIMIT: std::time::Duration = std::time::Duration::from_secs(10);

/// The host's `systemctl`, each call within [`SYSTEMCTL_LIMIT`].
pub fn systemctl() -> Show {
    Arc::new(|unit: String, property: &'static str| {
        Box::pin(async move {
            let run = tokio::process::Command::new("systemctl")
                .arg("show")
                .arg(format!("--property={property}"))
                .arg("--value")
                .arg("--")
                .arg(&unit)
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .kill_on_drop(true)
                .output();
            let out = tokio::time::timeout(SYSTEMCTL_LIMIT, run)
                .await
                .map_err(|_| {
                    format!(
                        "systemctl show --property={property} {unit} did not end within {} s",
                        SYSTEMCTL_LIMIT.as_secs()
                    )
                })?
                .map_err(|e| format!("cannot run systemctl show: {e}"))?;
            if !out.status.success() {
                return Err(format!(
                    "systemctl show --property={property} {unit} failed: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                ));
            }
            Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
        })
    })
}

/// The units whose allow lists apply to the runtime user's processes:
/// its manager, then each slice above it up to `-.slice` (at most 16),
/// then `user-<uid>.slice`, `user.slice` and `-.slice` whatever the walk
/// found.
pub async fn units_on_the_way(show: &Show, uid: u32) -> Result<Vec<String>, String> {
    let mut units = Vec::new();
    let mut unit = format!("user@{uid}.service");
    while !unit.is_empty() && units.len() < 16 {
        units.push(unit.clone());
        if unit == "-.slice" {
            break;
        }
        unit = show(unit, "Slice").await?;
    }
    for fixed in [
        format!("user-{uid}.slice"),
        "user.slice".into(),
        "-.slice".into(),
    ] {
        if !units.contains(&fixed) {
            units.push(fixed);
        }
    }
    Ok(units)
}

/// The check before a start with an allowed network. `addresses` are the
/// host's. Says what is wrong, naming the address or the entry and how to
/// put it right.
pub async fn check_before_allowed_start(
    show: &Show,
    uid: u32,
    addresses: &[IpAddr],
) -> Result<(), String> {
    let manager = format!("user@{uid}.service");
    let denied = show(manager.clone(), "IPAddressDeny").await?;
    let slice = show(format!("user-{uid}.slice"), "IPAddressDeny").await?;
    let slice_entries: Vec<&str> = slice.split_whitespace().collect();
    let missing: Vec<&str> = DENIED_RANGES
        .iter()
        .copied()
        .filter(|r| !slice_entries.contains(r))
        .collect();
    if !missing.is_empty() {
        return Err(format!(
            "user-{uid}.slice does not deny {}: print the rules again with `openseat-hub \
             containers setup --print --network-rules`, run them, then start again",
            missing.join(", ")
        ));
    }
    let mut allowed = Vec::new();
    for unit in units_on_the_way(show, uid).await? {
        allowed.push(show(unit, "IPAddressAllow").await?);
    }
    let allowed = allowed.join(" ");
    // What the manager's unit and its slice deny, together.
    let denied = format!("{denied} {slice}");
    let opened = allowed_against_rules(&denied, &allowed);
    if !opened.is_empty() {
        return Err(format!(
            "an allow list on the way to {manager} opens {}, which the address rules deny; \
             remove that IPAddressAllow= (systemctl cat shows where it is set)",
            opened.join(", ")
        ));
    }
    let mut all: Vec<IpAddr> = addresses.to_vec();
    all.extend(
        METADATA_ADDRESSES
            .iter()
            .filter_map(|a| a.parse::<IpAddr>().ok()),
    );
    let uncovered = uncovered_addresses(&denied, &allowed, &all);
    if !uncovered.is_empty() {
        let shown: Vec<String> = uncovered.iter().map(ToString::to_string).collect();
        return Err(format!(
            "{manager} does not deny {}: an allowed network would reach it. Print the rules \
             with `openseat-hub containers setup --print --network-rules`, run them, then start \
             again",
            shown.join(", ")
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn show(props: BTreeMap<(String, &'static str), String>) -> Show {
        let props = Arc::new(props);
        Arc::new(move |unit, p| {
            let found = props.get(&(unit, p)).cloned().unwrap_or_default();
            Box::pin(async move { Ok(found) })
        })
    }

    fn rules(host: &str) -> BTreeMap<(String, &'static str), String> {
        let mut deny = DENIED_RANGES.join(" ");
        deny.push_str(&format!(" {host}"));
        BTreeMap::from([
            (("user@991.service".into(), "IPAddressDeny"), deny),
            (
                ("user@991.service".into(), "Slice"),
                "user-991.slice".into(),
            ),
            (("user-991.slice".into(), "Slice"), "user.slice".into()),
            (("user.slice".into(), "Slice"), "-.slice".into()),
            (
                ("user-991.slice".into(), "IPAddressDeny"),
                DENIED_RANGES.join(" "),
            ),
            (
                ("user@991.service".into(), "IPAddressAllow"),
                "169.254.1.1/32".into(),
            ),
        ])
    }

    #[tokio::test]
    async fn an_address_missing_from_the_rules_refuses_the_start() {
        let addresses: Vec<IpAddr> =
            vec!["127.0.0.1".parse().unwrap(), "192.0.2.7".parse().unwrap()];
        let show_ok = show(rules("192.0.2.7/32"));
        check_before_allowed_start(&show_ok, 991, &addresses)
            .await
            .unwrap();
        let more: Vec<IpAddr> = vec![
            "192.0.2.7".parse().unwrap(),
            "198.51.100.9".parse().unwrap(),
        ];
        let why = check_before_allowed_start(&show_ok, 991, &more)
            .await
            .unwrap_err();
        assert!(why.contains("198.51.100.9"), "{why}");
        assert!(why.contains("--network-rules"), "{why}");
        let mut opened = rules("192.0.2.7/32");
        opened.insert(
            ("user.slice".into(), "IPAddressAllow"),
            "192.0.2.0/24".into(),
        );
        let why = check_before_allowed_start(&show(opened), 991, &addresses)
            .await
            .unwrap_err();
        assert!(why.contains("192.0.2.0/24"), "{why}");
        let mut no_slice = rules("192.0.2.7/32");
        no_slice.remove(&("user-991.slice".into(), "IPAddressDeny"));
        let why = check_before_allowed_start(&show(no_slice), 991, &addresses)
            .await
            .unwrap_err();
        assert!(why.contains("user-991.slice"), "{why}");
    }
}
