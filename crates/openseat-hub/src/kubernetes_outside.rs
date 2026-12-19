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

use openseat_types::config::{AgentRoute, BackendConfig, HubConfig};
use std::fmt::Write as _;
use std::net::IpAddr;
use std::path::Path;

/// What the values of `outside.route: relay` hold that the entry cannot
/// say (C87): the cluster's ranges the operator names, and the Hub's own
/// installation id and authority certificates when they could be read.
#[derive(Debug, Default, Clone)]
pub struct RelayFacts {
    /// `--route`: the values' route in place of the entry's own (which, for
    /// a Hub outside, is the relay unless the entry says `direct`).
    pub route: Option<AgentRoute>,
    pub installation: Option<String>,
    pub authorities: Vec<String>,
    /// Why one of the two above is missing, for the comment that says so.
    pub unread: Vec<String>,
    pub pod_ranges: Vec<String>,
    pub service_ranges: Vec<String>,
    pub node_ranges: Vec<String>,
}

/// `openseat-hub kubernetes outside-values [--backend <name>]
/// [--route direct|relay] --hub-address <address>...`. For a relay route (the
/// default of an entry outside)
/// the Hub's installation id is read from its database and its authorities
/// from its keys, as `rotate-keys` reads them (the Hub stopped, or its
/// database open to a second process); what cannot be read is a comment.
pub async fn print_outside_values(
    config_path: &Path,
    backend: Option<&str>,
    addresses: &[String],
    ranges: RelayFacts,
) -> Result<String, String> {
    let config = crate::config::load(config_path)?;
    let mut facts = ranges;
    let entry = pick_entry(&config, backend)?;
    if facts.route == Some(AgentRoute::Relay) && !entry.api_outside() {
        eprintln!(
            "warning: `--route relay` for the entry `{}`, which runs inside the cluster: a Hub \
             inside dials the pods itself and has no relay; the values are for the host's \
             configuration you write when the Hub moves out",
            entry.name
        );
    }
    if facts
        .route
        .unwrap_or_else(|| entry.kubernetes_agent_route())
        == AgentRoute::Relay
    {
        match crate::agent_authority::load(&config.server.keys_dir) {
            Ok(Some(set)) => facts.authorities = set.pems(),
            Ok(None) => facts
                .unread
                .push("the Hub has made no authority for its agents yet: start it once".to_owned()),
            Err(e) => facts
                .unread
                .push(format!("the Hub's authorities cannot be read: {e}")),
        }
        match crate::database::open_for_command(&config, "openseat-hub kubernetes outside-values")
            .await
        {
            Ok(opened) => {
                match opened.store.installation_id().await {
                    Ok(id) => facts.installation = Some(id),
                    Err(e) => facts
                        .unread
                        .push(format!("the installation's id cannot be read: {e}")),
                }
                opened.finish().await;
            }
            Err(e) => facts.unread.push(format!(
                "the installation's id cannot be read, the database is not open to this command: {e}"
            )),
        }
    }
    outside_values_with(&config, backend, addresses, &facts)
}

/// The values, as the text of a values file, for a direct route (a relay
/// entry gets its keys as comments to fill).
pub fn outside_values(
    config: &HubConfig,
    backend: Option<&str>,
    addresses: &[String],
) -> Result<String, String> {
    outside_values_with(config, backend, addresses, &RelayFacts::default())
}

/// The values, as the text of a values file.
pub fn outside_values_with(
    config: &HubConfig,
    backend: Option<&str>,
    addresses: &[String],
    facts: &RelayFacts,
) -> Result<String, String> {
    let entry = pick_entry(config, backend)?;
    let hub_addresses = normalize_addresses(addresses)?;
    let relay = facts
        .route
        .unwrap_or_else(|| entry.kubernetes_agent_route())
        == AgentRoute::Relay;
    let mut out = String::new();
    let _ = write!(
        out,
        "# Values of the chart `openseat-hub` for a Hub outside the cluster (the content-only\n\
         # install, `outside.route: {}`), from this Hub's configuration. Install with\n",
        if relay { "relay" } else { "direct" }
    );
    out.push_str(
        "#   helm upgrade --install openseat ./openseat-hub --namespace openseat -f outside-values.yaml\n\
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
         outside:\n  enabled: true\n",
    );
    let _ = writeln!(out, "  route: {}", if relay { "relay" } else { "direct" });
    out.push_str("  hubAddresses:\n");
    for address in &hub_addresses {
        let _ = writeln!(out, "    - {}", quote(address));
    }
    if relay {
        relay_values(&mut out, facts)?;
        out.push_str(
            "# The addresses are the Hub's as the relay's network rule sees them: it admits them on\n\
             # the relay's port (`network.relayPort`, 7444) and open pods may not reach them. The pods\n\
             # admit the relay's pods, not these. Set the entry's `relay_address` to the address of\n\
             # the relay's Service as the Hub's host reaches it (docs/kubernetes.md).\n",
        );
    } else {
        out.push_str(
            "# The addresses are the Hub's as the pods' network sees them: the rule admits them on\n\
             # the agent's port and open pods may not reach them. Where a node masquerades the\n\
             # route, name the node's address and read \"What the rules do not cover\".\n",
        );
    }
    match &entry.epoch_floor {
        Some(name) => {
            // The fence at the API (6.4-J, C96 (3)): the chart makes the
            // ConfigMap the entry names, and its two policies.
            let _ = write!(
                out,
                "# The fence at the API: the entry's `epoch_floor` names the ConfigMap of the epoch\n\
                 # floor, which the chart makes with its two policies (docs/kubernetes.md, \"Several\n\
                 # Hubs outside the cluster\").\nepochFence:\n  enabled: true\n  configMapName: {}\n",
                quote(name)
            );
        }
        None => out.push_str(
            "# No `epoch_floor` in the entry: no fence at the API. A Hub outside on PostgreSQL, which\n\
             # several Hubs may share, refuses to start without it.\n",
        ),
    }
    Ok(out)
}

/// The keys of `outside.route: relay`: what the relay is started with.
fn relay_values(out: &mut String, facts: &RelayFacts) -> Result<(), String> {
    match &facts.installation {
        Some(id) => {
            let _ = writeln!(out, "  installation: {}", quote(id));
        }
        None => out.push_str(
            "  # installation: required: the Hub's installation id (the database holds it).\n",
        ),
    }
    for (key, given, what) in [
        (
            "podRanges",
            &facts.pod_ranges,
            "the cluster's pod ranges (`--pod-range`)",
        ),
        (
            "serviceRanges",
            &facts.service_ranges,
            "the cluster's service ranges (`--service-range`)",
        ),
        (
            "nodeRanges",
            &facts.node_ranges,
            "the cluster's node ranges (`--node-range`)",
        ),
    ] {
        if given.is_empty() {
            let _ = writeln!(
                out,
                "  # {key}: required: {what}; the relay refuses without."
            );
            continue;
        }
        let mut list: Vec<String> = Vec::new();
        for text in given {
            let normal = normalize_address(text).map_err(|e| format!("`--{key}`: {e}"))?;
            if !list.contains(&normal) {
                list.push(normal);
            }
        }
        let _ = writeln!(out, "  {key}:");
        for one in &list {
            let _ = writeln!(out, "    - {}", quote(one));
        }
    }
    out.push_str("  relay:\n");
    if facts.authorities.is_empty() {
        out.push_str(
            "    # hubAuthorities: required: the certificates of the Hub's authorities, in PEM.\n",
        );
    } else {
        out.push_str("    hubAuthorities: |\n");
        for pem in &facts.authorities {
            for line in pem.trim().lines() {
                let _ = writeln!(out, "      {line}");
            }
        }
    }
    for why in &facts.unread {
        let _ = writeln!(out, "    # Not read: {why}.");
    }
    Ok(())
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
