//! Tests of the values `openseat-hub kubernetes outside-values` prints.

use super::*;
use yaml_rust2::{Yaml, YamlLoader};

const DIGEST: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

/// A configuration with the default entry and one `kubernetes` entry, with
/// `more` lines in it.
fn config_text(more: &str) -> String {
    format!(
        "[server]\nhub_host = \"hub.example.com\"\n\n\
         [content]\nmode = \"subdomain\"\ndomain = \"example-apps.com\"\n\n\
         [[interpreters.python]]\nversion = \"3.12\"\npath = \"/usr/bin/python3.12\"\n\n\
         [[backends]]\nname = \"default\"\nkind = \"systemd\"\ndefault = true\n\n\
         [[backends]]\nname = \"k8s\"\nkind = \"kubernetes\"\nnamespace = \"openseat-content\"\n\
         volume_claim = \"openseat-data\"\n\
         agent_image = \"registry.example.com/openseat/agent@sha256:{DIGEST}\"\n\
         architecture = \"amd64\"\nmax_instances = 200\nmax_memory = \"512GiB\"\n{more}\n"
    )
}

const OUTSIDE: &str = "api_server = \"https://192.0.2.20:6443\"\n\
                       api_ca_file = \"kubernetes-ca.crt\"\n\
                       api_token_file = \"kubernetes-token\"";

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
            "{OUTSIDE}\nspace_uids = [200000, 200100]\nbuild_uids = [300000, 300009]\n\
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
        &format!("{OUTSIDE}\nimage_pull_secrets = [\"regcred\"]\nagent_cpu_limit = \"2\""),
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
    assert_eq!(chart["outside"]["route"].as_str(), Some("direct"));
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
    let mut config = HubConfig::parse(&config_text(OUTSIDE)).unwrap();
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
    let none = values(OUTSIDE, &[]).unwrap_err();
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
        let got = values(OUTSIDE, &[input]);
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
    let e = values(OUTSIDE, &["192.0.2.20/24"]).unwrap_err();
    assert!(e.contains("write the network form 192.0.2.0/24"), "{e}");
    // The same address twice is one, and a CIDR keeps its prefix.
    let text = values(OUTSIDE, &["192.0.2.20", "192.0.2.20", "2001:db8::/32"]).unwrap();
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
    let two = config_text(OUTSIDE)
        + "\n[[backends]]\nname = \"k8s2\"\nkind = \"kubernetes\"\nnamespace = \"other\"\n\
           volume_claim = \"openseat-data\"\n\
           agent_image = \"registry.example.com/openseat/agent@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\"\n\
           architecture = \"amd64\"\nmax_instances = 5\nmax_memory = \"8GiB\"\n\
           api_server = \"https://192.0.2.20:6443\"\napi_ca_file = \"kubernetes-ca.crt\"\n\
           api_token_file = \"kubernetes-token\"\n";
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
#[test]
fn the_command_reads_the_configuration_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hub.toml");
    std::fs::write(&path, config_text(OUTSIDE)).unwrap();
    let text = print_outside_values(&path, Some("k8s"), &["192.0.2.20".to_owned()]).unwrap();
    assert_eq!(parsed(&text)["outside"]["enabled"].as_bool(), Some(true));
    let e = print_outside_values(&dir.path().join("none.toml"), None, &[]).unwrap_err();
    assert!(
        e.contains("cannot read the configuration file") && e.contains("--config"),
        "{e}"
    );
}
