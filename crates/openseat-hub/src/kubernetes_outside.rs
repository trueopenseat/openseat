//! `openseat-hub kubernetes outside-values`: the values of the chart's
//! content-only install for a Hub outside the cluster (stage 6, §10.9,
//! C93, piece 6.4-F), from this Hub's own configuration and the addresses
//! the pods' network sees the Hub at.
//!
//! The chart makes the content namespace, its rules and the Hub's account;
//! it needs the namespace, the claim, the agent's image, the ranges of user
//! ids and the other values the `kubernetes` entry already holds, so that
//! the entry and the chart cannot drift apart by being typed twice. What
//! the entry cannot know it leaves as a comment for the operator to fill:
//! the export's address and path, and the volume's group. Nothing is read
//! from the cluster and nothing is changed.

use openseat_types::config::{BackendConfig, HubConfig};
use std::fmt::Write as _;
use std::net::IpAddr;
use std::path::Path;

/// `openseat-hub kubernetes outside-values [--backend <name>]
/// --hub-address <address>...`.
pub fn print_outside_values(
    config_path: &Path,
    backend: Option<&str>,
    addresses: &[String],
) -> Result<String, String> {
    let config = crate::config::load(config_path)?;
    outside_values(&config, backend, addresses)
}

/// The values, as the text of a values file.
pub fn outside_values(
    config: &HubConfig,
    backend: Option<&str>,
    addresses: &[String],
) -> Result<String, String> {
    let entry = pick_entry(config, backend)?;
    let hub_addresses = normalize_addresses(addresses)?;
    let mut out = String::new();
    out.push_str(
        "# Values of the chart `openseat-hub` for a Hub outside the cluster (the content-only\n\
         # install, `outside.route: direct`), from this Hub's configuration. Install with\n\
         #   helm upgrade --install openseat ./openseat-hub --namespace openseat -f outside-values.yaml\n\
         # and read docs/kubernetes.md, \"A Hub outside the cluster\", first.\n",
    );
    if !entry.api_outside() {
        let _ = writeln!(
            out,
            "#\n# NOTE: the entry `{}` names no `api_server` or `api_kubeconfig`, so this \
             Hub runs inside\n# the cluster as configured. These values are for the host's \
             configuration you write\n# when the Hub moves out (docs/kubernetes.md, \"Moving \
             between the modes\").",
            entry.name
        );
    }
    out.push_str("hub:\n  enabled: false\n");
    out.push_str("content:\n");
    let namespace = entry.namespace.as_deref().unwrap_or_default();
    let _ = writeln!(out, "  namespace: {}", quote(namespace));
    let _ = writeln!(out, "  backendName: {}", quote(&entry.name));
    let _ = writeln!(
        out,
        "  volumeClaim: {}",
        quote(entry.volume_claim.as_deref().unwrap_or_default())
    );
    let _ = writeln!(
        out,
        "  agentImage: {}",
        quote(entry.agent_image.as_deref().unwrap_or_default())
    );
    let _ = writeln!(
        out,
        "  architecture: {}",
        quote(entry.architecture.as_deref().unwrap_or_default())
    );
    match entry.max_instances {
        Some(n) => {
            let _ = writeln!(out, "  maxInstances: {n}");
        }
        None => out.push_str(
            "  # maxInstances: required by the chart (at least 1); the entry sets none.\n",
        ),
    }
    match entry.max_memory {
        Some(size) => {
            let _ = writeln!(out, "  maxMemory: {}", quote(&size.to_string()));
        }
        None => {
            out.push_str("  # maxMemory: required by the chart, for example \"512GiB\"; the entry sets none.\n");
        }
    }
    let (first, last) = entry.kubernetes_space_uids();
    let _ = writeln!(out, "  spaceUids: [{first}, {last}]");
    let (first, last) = entry.kubernetes_build_uids();
    let _ = writeln!(out, "  buildUids: [{first}, {last}]");
    let _ = writeln!(
        out,
        "  apparmorProfile: {}",
        quote(entry.kubernetes_apparmor_profile())
    );
    if let Some(limit) = &entry.agent_cpu_limit {
        let _ = writeln!(out, "  agentCpuLimit: {}", quote(limit));
    }
    if !entry.image_pull_secrets.is_empty() {
        let secrets: Vec<String> = entry.image_pull_secrets.iter().map(|s| quote(s)).collect();
        let _ = writeln!(out, "  imagePullSecrets: [{}]", secrets.join(", "));
    }
    out.push_str(
        "  # volumeGroup: the group the shared volume is set up for, which the entry does not\n\
         \x20 # know: the Hub's user is a member of it on this host (the chart's default is 99000).\n",
    );
    let mut unmapped = Vec::new();
    if entry.pod_template_file.is_some() {
        unmapped.push("pod_template_file (content.podTemplate takes the file's text)");
    }
    if entry.require.is_some() || entry.start_timeout_floor.is_some() {
        unmapped.push("require and start_timeout_floor (they are the Hub's, not the chart's)");
    }
    for key in unmapped {
        let _ = writeln!(out, "  # Not carried over: {key}.");
    }
    out.push_str(
        "# storage.nfs.server and storage.nfs.path: the export the Hub's host mounts at\n\
         # `server.data_dir` and the nodes mount too (docs/kubernetes.md, \"Storage\"). With\n\
         # `storage.mode: existing` you make the content namespace's claim yourself.\n\
         outside:\n  enabled: true\n  route: direct\n  hubAddresses:\n",
    );
    for address in &hub_addresses {
        let _ = writeln!(out, "    - {}", quote(address));
    }
    out.push_str(
        "# The addresses are the Hub's as the pods' network sees them: the rule admits them on\n\
         # the agent's port and open pods may not reach them. Where a node masquerades the\n\
         # route, name the node's address and read \"What the rules do not cover\".\n",
    );
    Ok(out)
}

/// The `kubernetes` entry the values are made from: the one named, or the
/// only one.
fn pick_entry<'a>(config: &'a HubConfig, name: Option<&str>) -> Result<&'a BackendConfig, String> {
    let entries = config.kubernetes_entries();
    match (name, entries.as_slice()) {
        (Some(name), _) => entries
            .iter()
            .copied()
            .find(|b| b.name == name)
            .ok_or_else(|| {
                format!(
                    "`{name}` is not a `kubernetes` entry of `[[backends]]` in this configuration"
                )
            }),
        (None, [only]) => Ok(only),
        (None, []) => Err("this configuration has no `[[backends]]` entry of kind \
                           `kubernetes`: the chart's content-only install is for one"
            .to_owned()),
        (None, _) => Err(format!(
            "this configuration has {} `kubernetes` entries ({}): name the one to make values \
             for with `--backend`",
            entries.len(),
            entries
                .iter()
                .map(|b| b.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

/// Each address as the chart takes it: an address, or a network with its
/// prefix length, of either version. Never the whole address space, an
/// IPv4-mapped IPv6 address or a network with host bits set, and no leading
/// zero in an octet or a prefix length. The chart's own check
/// (`openseat.hubAddressError`) holds the same rules, and the cases of
/// `tests/cluster/kubernetes/hub-address-cases.txt` hold both to them. At
/// least one is required: the Hub cannot know the source the pods' network
/// sees, which depends on the route.
fn normalize_addresses(addresses: &[String]) -> Result<Vec<String>, String> {
    if addresses.is_empty() {
        return Err(
            "`--hub-address` is required: the Hub's address as the cluster's pods \
                    see it (the source of its connections to them), which the configuration \
                    cannot tell; repeat it for each address or CIDR"
                .to_owned(),
        );
    }
    let mut out: Vec<String> = Vec::new();
    for text in addresses {
        let normal = normalize_address(text)?;
        if !out.contains(&normal) {
            out.push(normal);
        }
    }
    Ok(out)
}

fn normalize_address(text: &str) -> Result<String, String> {
    let bad = || {
        format!(
            "`{text}` is not an IPv4 or IPv6 address or CIDR (for example 192.0.2.20, \
             198.51.100.0/28 or 2001:db8::20)"
        )
    };
    let (address, prefix) = match text.split_once('/') {
        Some((address, prefix)) => (address, Some(prefix)),
        None => (text, None),
    };
    let ip: IpAddr = address.parse().map_err(|_| bad())?;
    let bits: Option<u8> = match prefix {
        None => None,
        Some(prefix) => {
            let digits = !prefix.is_empty()
                && prefix.len() <= 3
                && prefix.bytes().all(|b| b.is_ascii_digit())
                && (prefix == "0" || !prefix.starts_with('0'));
            let bits: u8 = if digits {
                prefix.parse().map_err(|_| bad())?
            } else {
                return Err(bad());
            };
            if bits > if ip.is_ipv4() { 32 } else { 128 } {
                return Err(bad());
            }
            Some(bits)
        }
    };
    if let IpAddr::V6(v6) = ip {
        if v6.to_ipv4_mapped().is_some() {
            return Err(format!(
                "`{text}` is an IPv4-mapped IPv6 address: name the IPv4 address instead"
            ));
        }
        // The chart takes IPv6 in hexadecimal groups only.
        if address.contains('.') {
            return Err(bad());
        }
    }
    let Some(bits) = bits else {
        return Ok(ip.to_string());
    };
    if bits == 0 {
        return Err(format!(
            "`{text}` is the whole address space: name the Hub's own addresses"
        ));
    }
    let network = match ip {
        IpAddr::V4(v4) => {
            let mask = u32::MAX << (32 - u32::from(bits));
            IpAddr::V4((u32::from(v4) & mask).into())
        }
        IpAddr::V6(v6) => {
            let mask = u128::MAX << (128 - u32::from(bits));
            IpAddr::V6((u128::from(v6) & mask).into())
        }
    };
    if network != ip {
        return Err(format!(
            "`{text}` has host bits set: write the network form {network}/{bits}"
        ));
    }
    Ok(format!("{ip}/{bits}"))
}

/// A string as a YAML scalar in double quotes (JSON's strings are YAML's).
fn quote(text: &str) -> String {
    serde_json::to_string(text).unwrap_or_else(|_| "\"\"".to_owned())
}

#[cfg(test)]
mod tests;
