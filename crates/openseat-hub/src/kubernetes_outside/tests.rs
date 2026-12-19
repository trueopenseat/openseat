//! Tests of the values `openseat-hub kubernetes outside-values` prints.

use super::*;
use yaml_rust2::{Yaml, YamlLoader};

const DIGEST: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

/// A configuration with one `kubernetes` entry, the default, with
/// `more` lines in it.
fn config_text(more: &str) -> String {
    format!(
        "[server]\nhub_host = \"hub.example.com\"\n\n\
         [content]\nmode = \"subdomain\"\ndomain = \"example-apps.com\"\n\n\
         [[interpreters.python]]\nversion = \"3.12\"\npath = \"/usr/bin/python3.12\"\n\n\
         [[backends]]\nname = \"k8s\"\nkind = \"kubernetes\"\ndefault = true\nnamespace = \"openseat-content\"\n\
         volume_claim = \"openseat-data\"\n\
         agent_image = \"registry.example.com/openseat/agent@sha256:{DIGEST}\"\n\
         architecture = \"amd64\"\nmax_instances = 200\nmax_memory = \"512GiB\"\n{more}\n"
    )
}

const OUTSIDE: &str = "api_server = \"https://192.0.2.20:6443\"\n\
                       api_ca_file = \"kubernetes-ca.crt\"\n\
                       api_token_file = \"kubernetes-token\"";

/// The same, on the earlier way: the pods' own addresses.
const DIRECT: &str = "api_server = \"https://192.0.2.20:6443\"\n\
                      api_ca_file = \"kubernetes-ca.crt\"\n\
                      api_token_file = \"kubernetes-token\"\nagent_route = \"direct\"";

fn values(more: &str, addresses: &[&str]) -> Result<String, String> {
    let config = HubConfig::parse(&config_text(more)).unwrap();
    let addresses: Vec<String> = addresses.iter().map(|a| (*a).to_owned()).collect();
    outside_values(&config, None, &addresses)
}

fn parsed(text: &str) -> Yaml {
    YamlLoader::load_from_str(text).unwrap().remove(0)
}

/// The entry's values are the chart's keys, with the Hub's workload off and
/// the mode on, and the addresses as the chart takes them.
#[test]
fn the_values_are_the_entry_s_and_the_addresses_given() {
    let text = values(
        &format!(
            "{DIRECT}\nspace_uids = [200000, 200100]\nbuild_uids = [300000, 300009]\n\
             image_pull_secrets = [\"regcred\"]\nagent_cpu_limit = \"2\""
        ),
        &["192.0.2.20", "198.51.100.0/28", "2001:DB8::20"],
    )
    .unwrap();
    let y = parsed(&text);
    assert_eq!(y["hub"]["enabled"].as_bool(), Some(false));
    assert_eq!(y["outside"]["enabled"].as_bool(), Some(true));
    assert_eq!(y["outside"]["route"].as_str(), Some("direct"));
    let addresses: Vec<&str> = y["outside"]["hubAddresses"]
        .as_vec()
        .unwrap()
        .iter()
        .filter_map(Yaml::as_str)
        .collect();
    assert_eq!(addresses, ["192.0.2.20", "198.51.100.0/28", "2001:db8::20"]);
    let content = &y["content"];
    assert_eq!(content["namespace"].as_str(), Some("openseat-content"));
    assert_eq!(content["backendName"].as_str(), Some("k8s"));
    assert_eq!(content["volumeClaim"].as_str(), Some("openseat-data"));
    assert_eq!(
        content["agentImage"].as_str(),
        Some(format!("registry.example.com/openseat/agent@sha256:{DIGEST}").as_str())
    );
    assert_eq!(content["architecture"].as_str(), Some("amd64"));
    assert_eq!(content["maxInstances"].as_i64(), Some(200));
    assert_eq!(content["maxMemory"].as_str(), Some("512GiB"));
    assert_eq!(content["spaceUids"][0].as_i64(), Some(200_000));
    assert_eq!(content["spaceUids"][1].as_i64(), Some(200_100));
    assert_eq!(content["buildUids"][0].as_i64(), Some(300_000));
    assert_eq!(content["buildUids"][1].as_i64(), Some(300_009));
    assert_eq!(
        content["apparmorProfile"].as_str(),
        Some("openseat-content-1")
    );
    assert_eq!(content["agentCpuLimit"].as_str(), Some("2"));
    assert_eq!(content["imagePullSecrets"][0].as_str(), Some("regcred"));
    // What the entry cannot know is said, not guessed.
    assert!(content["volumeGroup"].is_badvalue());
    assert!(text.contains("# volumeGroup:"), "{text}");
    assert!(text.contains("storage.nfs.server"), "{text}");
    // The entry names the API: no note that it runs inside.
    assert!(!text.contains("NOTE:"), "{text}");
}

/// Every key the printout sets is a key of the chart's `values.yaml`, so
/// that a rename on either side shows here and not at an operator's install.
#[test]
fn every_key_printed_is_a_key_of_the_charts_values() {
    let chart = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../packaging/kubernetes/openseat-hub/values.yaml"),
    )
    .unwrap();
    let chart = parsed(&chart);
    let text = values(
        &format!("{DIRECT}\nimage_pull_secrets = [\"regcred\"]\nagent_cpu_limit = \"2\""),
        &["192.0.2.20"],
    )
    .unwrap();
    let printed = parsed(&text);
    let mut checked = 0;
    for (table, keys) in printed.as_hash().unwrap() {
        let table = table.as_str().unwrap();
        let known = &chart[table];
        assert!(!known.is_badvalue(), "the chart has no `{table}`");
        for (key, _) in keys.as_hash().unwrap() {
            let key = key.as_str().unwrap();
            assert!(
                !known[key].is_badvalue(),
                "the chart's values have no `{table}.{key}`"
            );
            checked += 1;
        }
    }
    assert!(checked >= 15, "{checked}");
    assert_eq!(chart["hub"]["enabled"].as_bool(), Some(true));
    assert_eq!(chart["outside"]["enabled"].as_bool(), Some(false));
    assert_eq!(chart["outside"]["route"].as_str(), Some("relay"));
}

/// An entry that is not outside gets the values with a note, and a size or a
/// budget the entry lacks is a comment the chart will insist on.
#[test]
fn an_entry_inside_the_cluster_is_noted_and_what_is_missing_is_said() {
    let text = values("", &["192.0.2.20"]).unwrap();
    assert!(
        text.contains("# NOTE: the entry `k8s` names no `api_server`"),
        "{text}"
    );
    let y = parsed(&text);
    assert_eq!(y["outside"]["hubAddresses"][0].as_str(), Some("192.0.2.20"));
    let mut config = HubConfig::parse(&config_text(DIRECT)).unwrap();
    for entry in &mut config.backends {
        entry.max_instances = None;
        entry.max_memory = None;
    }
    let text = outside_values(&config, None, &["192.0.2.20".to_owned()]).unwrap();
    assert!(
        text.contains("# maxInstances: required by the chart"),
        "{text}"
    );
    assert!(
        text.contains("# maxMemory: required by the chart"),
        "{text}"
    );
    let y = parsed(&text);
    assert!(y["content"]["maxInstances"].is_badvalue());
}

/// The Hub cannot know the source its connections have at the pods: an
/// address is required, and each is checked as the chart checks it: both
/// read the cases of `tests/cluster/kubernetes/hub-address-cases.txt`
/// (chart-outside-tests.sh runs the same file through `helm template`).
#[test]
fn the_addresses_are_required_and_checked_as_the_chart_checks_them() {
    let none = values(DIRECT, &[]).unwrap_err();
    assert!(none.contains("`--hub-address` is required"), "{none}");
    let cases = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/cluster/kubernetes/hub-address-cases.txt"),
    )
    .unwrap();
    let mut seen = std::collections::BTreeMap::new();
    for line in cases
        .lines()
        .filter(|l| !l.starts_with('#') && !l.is_empty())
    {
        let (class, input) = line.split_once('|').expect("CLASS|INPUT");
        *seen.entry(class).or_insert(0) += 1;
        let got = values(DIRECT, &[input]);
        let want = match class {
            "ok" => {
                got.as_ref().unwrap_or_else(|e| panic!("{input}: {e}"));
                continue;
            }
            "bad" => "is not an IPv4 or IPv6 address or CIDR",
            "whole" => "is the whole address space",
            "mapped" => "IPv4-mapped",
            "hostbits" => "host bits set",
            other => panic!("unknown class {other}"),
        };
        let e = got.expect_err(input);
        assert!(e.contains(want), "{input}: {e}");
    }
    for class in ["ok", "bad", "whole", "mapped", "hostbits"] {
        assert!(seen.get(class).copied().unwrap_or(0) > 0, "no {class} case");
    }
    // The network form is named.
    let e = values(DIRECT, &["192.0.2.20/24"]).unwrap_err();
    assert!(e.contains("write the network form 192.0.2.0/24"), "{e}");
    // The same address twice is one, and a CIDR keeps its prefix.
    let text = values(DIRECT, &["192.0.2.20", "192.0.2.20", "2001:db8::/32"]).unwrap();
    let y = parsed(&text);
    assert_eq!(y["outside"]["hubAddresses"].as_vec().unwrap().len(), 2);
    assert_eq!(
        y["outside"]["hubAddresses"][1].as_str(),
        Some("2001:db8::/32")
    );
}

/// Which entry: the only one, the one named, and a refusal otherwise.
#[test]
fn the_entry_is_the_only_one_or_the_one_named() {
    let two = config_text(DIRECT)
        + "\n[[backends]]\nname = \"k8s2\"\nkind = \"kubernetes\"\nnamespace = \"other\"\n\
           volume_claim = \"openseat-data\"\n\
           agent_image = \"registry.example.com/openseat/agent@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\"\n\
           architecture = \"amd64\"\nmax_instances = 5\nmax_memory = \"8GiB\"\n\
           api_server = \"https://192.0.2.20:6443\"\napi_ca_file = \"kubernetes-ca.crt\"\n\
           api_token_file = \"kubernetes-token\"\nagent_route = \"direct\"\n";
    let config = HubConfig::parse(&two).unwrap();
    let addresses = ["192.0.2.20".to_owned()];
    let e = outside_values(&config, None, &addresses).unwrap_err();
    assert!(
        e.contains("2 `kubernetes` entries (k8s, k8s2)") && e.contains("--backend"),
        "{e}"
    );
    let named = outside_values(&config, Some("k8s2"), &addresses).unwrap();
    assert_eq!(
        parsed(&named)["content"]["namespace"].as_str(),
        Some("other")
    );
    let e = outside_values(&config, Some("default"), &addresses).unwrap_err();
    assert!(e.contains("is not a `kubernetes` entry"), "{e}");
    let text = config_text("");
    let host = HubConfig::parse(
        text.split("[[backends]]\nname = \"k8s\"")
            .next()
            .unwrap()
            .trim_end(),
    )
    .unwrap();
    let e = outside_values(&host, None, &addresses).unwrap_err();
    assert!(
        e.contains("no `[[backends]]` entry of kind `kubernetes`"),
        "{e}"
    );
}

/// The command reads the file it is given, and says where it is when it
/// cannot.
#[tokio::test]
async fn the_command_reads_the_configuration_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hub.toml");
    std::fs::write(&path, config_text(DIRECT)).unwrap();
    let text = print_outside_values(
        &path,
        Some("k8s"),
        &["192.0.2.20".to_owned()],
        RelayFacts::default(),
    )
    .await
    .unwrap();
    assert_eq!(parsed(&text)["outside"]["enabled"].as_bool(), Some(true));
    let e = print_outside_values(
        &dir.path().join("none.toml"),
        None,
        &[],
        RelayFacts::default(),
    )
    .await
    .unwrap_err();
    assert!(
        e.contains("cannot read the configuration file") && e.contains("--config"),
        "{e}"
    );
}

const RELAY: &str = "agent_route = \"relay\"\nrelay_address = \"192.0.2.30:30444\"";

fn relay_values_with(facts: &RelayFacts) -> Result<String, String> {
    let config = HubConfig::parse(&config_text(&format!("{OUTSIDE}\n{RELAY}"))).unwrap();
    outside_values_with(&config, None, &["192.0.2.20".to_owned()], facts)
}

const PEM: &str = "-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n";

/// [6.4-E] An entry that goes by the relay gets the relay's keys: the route,
/// the installation, the three ranges and the authorities.
#[test]
fn an_entry_that_goes_by_the_relay_gets_the_relay_s_values() {
    let facts = RelayFacts {
        installation: Some("inst-1".to_owned()),
        authorities: vec![PEM.to_owned()],
        unread: Vec::new(),
        pod_ranges: vec!["10.42.0.0/16".to_owned()],
        service_ranges: vec!["10.43.0.0/16".to_owned()],
        node_ranges: vec!["192.0.2.0/24".to_owned(), "198.51.100.7".to_owned()],
        route: None,
    };
    let text = relay_values_with(&facts).unwrap();
    let y = parsed(&text);
    let o = &y["outside"];
    assert_eq!(o["route"].as_str(), Some("relay"));
    assert_eq!(o["installation"].as_str(), Some("inst-1"));
    assert_eq!(o["podRanges"][0].as_str(), Some("10.42.0.0/16"));
    assert_eq!(o["serviceRanges"][0].as_str(), Some("10.43.0.0/16"));
    assert_eq!(o["nodeRanges"][1].as_str(), Some("198.51.100.7"));
    assert_eq!(o["relay"]["hubAuthorities"].as_str(), Some(PEM));
    assert_eq!(o["hubAddresses"][0].as_str(), Some("192.0.2.20"));
    assert!(text.contains("outside.route: relay"), "{text}");
    // Every key it sets is one of the chart's.
    let chart = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../packaging/kubernetes/openseat-hub/values.yaml"),
    )
    .unwrap();
    let chart = parsed(&chart);
    for (key, _) in o.as_hash().unwrap() {
        let key = key.as_str().unwrap();
        assert!(!chart["outside"][key].is_badvalue(), "outside.{key}");
    }
    assert!(!chart["outside"]["relay"]["hubAuthorities"].is_badvalue());
}

/// [6.4-E] What the Hub cannot read, or the operator did not give, is a
/// comment that says it is required; a bad range is refused as the chart
/// refuses it.
#[test]
fn what_the_relay_lacks_is_said_and_a_bad_range_is_refused() {
    let facts = RelayFacts {
        unread: vec!["the Hub has made no authority for its agents yet: start it once".to_owned()],
        ..RelayFacts::default()
    };
    let text = relay_values_with(&facts).unwrap();
    for key in [
        "installation",
        "podRanges",
        "serviceRanges",
        "nodeRanges",
        "hubAuthorities",
    ] {
        assert!(
            text.contains(&format!("# {key}: required")),
            "{key}: {text}"
        );
    }
    assert!(
        text.contains("# Not read: the Hub has made no authority"),
        "{text}"
    );
    let o = &parsed(&text)["outside"];
    assert!(o["podRanges"].is_badvalue() && o["installation"].is_badvalue());
    let bad = RelayFacts {
        pod_ranges: vec!["10.0.0.1/8".to_owned()],
        ..RelayFacts::default()
    };
    let e = relay_values_with(&bad).unwrap_err();
    assert!(
        e.contains("`--podRanges`") && e.contains("host bits set"),
        "{e}"
    );
    // A direct entry has none of it.
    let direct = values(DIRECT, &["192.0.2.20"]).unwrap();
    assert!(
        !direct.contains("podRanges") && !direct.contains("relay"),
        "{direct}"
    );
    assert_eq!(parsed(&direct)["outside"]["route"].as_str(), Some("direct"));
}

/// [6.4-J] An entry with `epoch_floor` gets the chart's `epochFence` block
/// naming the same ConfigMap, and its keys are keys of the chart's values;
/// an entry without one gets a note and no block.
#[test]
fn an_epoch_floor_in_the_entry_becomes_the_charts_fence_block() {
    let chart = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../packaging/kubernetes/openseat-hub/values.yaml"),
    )
    .unwrap();
    let chart = parsed(&chart);
    let text = values(
        &format!("{DIRECT}\nepoch_floor = \"openseat-epoch-floor\""),
        &["192.0.2.20"],
    )
    .unwrap();
    let y = parsed(&text);
    assert_eq!(y["epochFence"]["enabled"].as_bool(), Some(true));
    assert_eq!(
        y["epochFence"]["configMapName"].as_str(),
        Some("openseat-epoch-floor")
    );
    assert!(!chart["epochFence"]["enabled"].is_badvalue());
    assert!(!chart["epochFence"]["configMapName"].is_badvalue());
    assert_eq!(chart["epochFence"]["enabled"].as_bool(), Some(false));
    let text = values(DIRECT, &["192.0.2.20"]).unwrap();
    assert!(parsed(&text)["epochFence"].is_badvalue(), "{text}");
    assert!(text.contains("No `epoch_floor` in the entry"), "{text}");
}

/// [6.4-E] The default of a Hub outside is the relay: values made from an
/// entry that names only the relay's address are the relay's; `--route
/// direct` makes the direct ones of the same entry, and an entry that says
/// `direct` gets them without the flag.
#[test]
fn the_values_are_the_relay_s_by_default_and_the_direct_ones_by_choice() {
    let by_default = HubConfig::parse(&config_text(&format!(
        "{OUTSIDE}\nrelay_address = \"192.0.2.30:30444\""
    )))
    .unwrap();
    let addresses = ["192.0.2.20".to_owned()];
    let text = outside_values(&by_default, None, &addresses).unwrap();
    assert!(text.contains("`outside.route: relay`"), "{text}");
    assert_eq!(parsed(&text)["outside"]["route"].as_str(), Some("relay"));
    let facts = RelayFacts {
        route: Some(AgentRoute::Direct),
        ..RelayFacts::default()
    };
    let text = outside_values_with(&by_default, None, &addresses, &facts).unwrap();
    assert_eq!(parsed(&text)["outside"]["route"].as_str(), Some("direct"));
    assert!(parsed(&text)["outside"]["installation"].is_badvalue());
    let direct = HubConfig::parse(&config_text(DIRECT)).unwrap();
    let text = outside_values(&direct, None, &addresses).unwrap();
    assert_eq!(parsed(&text)["outside"]["route"].as_str(), Some("direct"));
    let facts = RelayFacts {
        route: Some(AgentRoute::Relay),
        ..RelayFacts::default()
    };
    let text = outside_values_with(&direct, None, &addresses, &facts).unwrap();
    assert_eq!(parsed(&text)["outside"]["route"].as_str(), Some("relay"));
}
